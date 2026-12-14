//! The plugin host process: loads one plugin and processes blocks from stdin.

use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;

use super::protocol::{MAX_CHANNELS, MAX_FRAMES, Request, Response, Standard};

mod clap;
#[cfg(unix)]
mod crash;
mod vst3;

/// The format a host was opened for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Setup {
	pub sample_rate: u32,
	/// The source's interleaved channel count, which every block carries.
	pub channels: u32,
	pub max_frames: u32,
}

/// One loaded, active plugin.
pub(crate) trait Instance {
	/// Process `input`, interleaved in the source's channels, into `output` of the same length.
	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String>;
}

/// A loaded plugin and how to describe it.
pub(crate) struct Opened {
	pub instance: Box<dyn Instance>,
	pub name: String,
	/// Frames the plugin delays its output by, as it reports once active.
	pub latency: u32,
}

/// Serve one plugin over stdin and stdout until the chain closes its end.
///
/// The `moq-audio-plugin-host` binary is just this. An application that ships
/// one executable can call it instead, from its `main` when it is started as a
/// [`Host`](super::Host), before doing anything else.
///
/// On Unix this installs process-wide fatal signal handlers for the rest of
/// the host process. A plugin can replace them. A crash on another thread
/// during a response larger than `PIPE_BUF` can interleave the two writes,
/// so the chain may report a read error instead of the signal.
pub fn serve() -> Result<(), crate::Error> {
	let output = protocol_output().map_err(|error| crate::Error::Plugin(format!("taking stdout: {error}")))?;
	#[cfg(unix)]
	let output =
		crash::install(output).map_err(|error| crate::Error::Plugin(format!("installing crash handlers: {error}")))?;
	let mut input = BufReader::new(io::stdin().lock());
	let mut output = BufWriter::new(output);
	let result = run(&mut input, &mut output);
	if let Err(message) = &result {
		// Best effort: the chain may already be gone, which is why we are failing.
		let _ = Response::Failed {
			message: message.clone(),
		}
		.write(&mut output)
		.and_then(|()| output.flush());
	}
	result.map_err(crate::Error::Plugin)
}

/// Take this process's stdout for the protocol, and point the standard output
/// descriptor at stderr, so a plugin that prints cannot corrupt the protocol.
fn protocol_output() -> io::Result<std::fs::File> {
	#[cfg(unix)]
	let owned = {
		// SAFETY: the standard output descriptor stays open until `dup2` below replaces it.
		let stdout = unsafe { std::os::fd::BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
		stdout.try_clone_to_owned()?
	};
	#[cfg(windows)]
	let owned = {
		// SAFETY: descriptor 1 is the C runtime's standard output.
		let handle = unsafe { libc::get_osfhandle(1) };
		if handle == -1 {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: the handle stays open until `dup2` below replaces it.
		let stdout = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(handle as _) };
		stdout.try_clone_to_owned()?
	};
	// SAFETY: both are the process's standard descriptors, and the protocol now
	// writes through its own copy of the original.
	if unsafe { libc::dup2(2, 1) } < 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(owned.into())
}

fn run(input: &mut impl io::BufRead, output: &mut impl Write) -> Result<(), String> {
	let Some(request) = Request::read(input).map_err(|error| format!("reading the open request: {error}"))? else {
		return Ok(());
	};
	let Request::Open {
		standard,
		path,
		id,
		sample_rate,
		channels,
		max_frames,
	} = request
	else {
		return Err("the first request must open a plugin".into());
	};
	if channels == 0 || channels > MAX_CHANNELS || max_frames == 0 || max_frames > MAX_FRAMES || sample_rate == 0 {
		return Err(format!(
			"unsupported format: {sample_rate} Hz, {channels} channels, {max_frames} frames"
		));
	}
	let setup = Setup {
		sample_rate,
		channels,
		max_frames,
	};
	let Opened {
		mut instance,
		name,
		latency,
	} = open(standard, &path, id.as_deref(), &setup)?;
	let write_error = |error: io::Error| format!("writing to the chain: {error}");
	Response::Opened { name, latency }.write(output).map_err(write_error)?;
	output.flush().map_err(write_error)?;

	let mut processed = Vec::new();
	loop {
		let request = match Request::read(input) {
			Ok(Some(request)) => request,
			Ok(None) => return Ok(()),
			Err(error) => return Err(format!("reading a request: {error}")),
		};
		let Request::Process { seq, samples } = request else {
			return Err("a plugin is opened only once".into());
		};
		if samples.len() % channels as usize != 0 || samples.len() / channels as usize > max_frames as usize {
			return Err(format!("a block of {} samples does not fit the format", samples.len()));
		}
		processed.clear();
		processed.resize(samples.len(), 0.0);
		instance.process(&samples, &mut processed)?;
		Response::Processed {
			seq,
			samples: std::mem::take(&mut processed),
		}
		.write(output)
		.map_err(write_error)?;
		output.flush().map_err(write_error)?;
	}
}

fn open(standard: Standard, path: &Path, id: Option<&str>, setup: &Setup) -> Result<Opened, String> {
	match standard {
		Standard::Clap => clap::open(path, id, setup),
		Standard::Vst3 => vst3::open(path, id, setup),
	}
}

/// Split interleaved source channels into a plugin's planar channels.
///
/// A mono source feeds every channel of a wider plugin, and a wider source is
/// averaged into a mono plugin; anything else must match exactly, which
/// [`check_channels`] enforces at open.
pub(crate) fn deinterleave(input: &[f32], channels: usize, planar: &mut [Vec<f32>]) {
	let frames = input.len() / channels;
	let mono = planar.len() == 1;
	for (index, plane) in planar.iter_mut().enumerate() {
		plane.clear();
		plane.extend(input.chunks_exact(channels).take(frames).map(|source| {
			if channels == 1 {
				source[0]
			} else if mono {
				source.iter().sum::<f32>() / channels as f32
			} else {
				source[index]
			}
		}));
	}
}

/// Interleave a plugin's planar output back into the source's channels, the
/// inverse of [`deinterleave`]: a wider plugin is averaged into a mono source,
/// and a mono plugin feeds every source channel.
pub(crate) fn interleave(planar: &[Vec<f32>], channels: usize, output: &mut [f32]) {
	let frames = output.len() / channels;
	for frame in 0..frames {
		for channel in 0..channels {
			output[frame * channels + channel] = if planar.len() == 1 {
				planar[0][frame]
			} else if channels == 1 {
				planar.iter().map(|plane| plane[frame]).sum::<f32>() / planar.len() as f32
			} else {
				planar[channel][frame]
			};
		}
	}
}

/// Refuse a plugin whose main bus cannot be mapped onto the source's channels.
pub(crate) fn check_channels(source: u32, plugin: u32) -> Result<(), String> {
	if source == plugin || source == 1 || plugin == 1 {
		Ok(())
	} else {
		Err(format!(
			"the plugin's main bus has {plugin} channels, which do not map onto a {source} channel source"
		))
	}
}

/// The `test_plugins` example library, which `cargo build --example test_plugins`
/// (or any `--all-targets` build) puts beside the test binaries' `deps` directory.
#[cfg(test)]
pub(crate) fn test_plugins() -> std::path::PathBuf {
	let exe = std::env::current_exe().expect("the test binary's path");
	// target/<profile>/deps/<test> -> target/<profile>/examples/
	let dir = exe
		.parent()
		.and_then(Path::parent)
		.expect("a target directory")
		.join("examples");
	let name = format!(
		"{}test_plugins{}",
		std::env::consts::DLL_PREFIX,
		std::env::consts::DLL_SUFFIX
	);
	let path = dir.join(name);
	assert!(
		path.exists(),
		"{} is missing: build it with `cargo build -p moq-audio --example test_plugins`",
		path.display()
	);
	path
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn channels_map_both_ways() {
		// Same width round-trips exactly.
		let stereo = [0.1, 0.2, 0.3, 0.4];
		let mut planes = vec![Vec::new(), Vec::new()];
		deinterleave(&stereo, 2, &mut planes);
		assert_eq!(planes, vec![vec![0.1, 0.3], vec![0.2, 0.4]]);
		let mut out = [0.0; 4];
		interleave(&planes, 2, &mut out);
		assert_eq!(out, stereo);

		// Mono into a stereo plugin feeds both sides and averages back.
		let mono = [0.5, -0.5];
		deinterleave(&mono, 1, &mut planes);
		assert_eq!(planes, vec![vec![0.5, -0.5], vec![0.5, -0.5]]);
		let mut out = [0.0; 2];
		interleave(&planes, 1, &mut out);
		assert_eq!(out, mono);

		// Stereo into a mono plugin averages and feeds both sides back.
		let mut plane = vec![Vec::new()];
		deinterleave(&stereo, 2, &mut plane);
		assert_eq!(plane[0].len(), 2);
		assert!((plane[0][0] - 0.15).abs() < 1e-6);
		let mut out = [0.0; 4];
		interleave(&plane, 2, &mut out);
		assert_eq!(out[0], out[1]);

		assert!(check_channels(2, 2).is_ok());
		assert!(check_channels(1, 2).is_ok());
		assert!(check_channels(2, 1).is_ok());
		assert!(check_channels(6, 2).is_err());
	}
}
