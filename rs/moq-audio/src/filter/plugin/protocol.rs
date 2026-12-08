//! The pipe protocol between a chain and its plugin host process.
//!
//! Little-endian, one tagged message after another: the chain writes requests
//! to the host's stdin and reads responses from its stdout. The host runs third
//! party code, so the chain bounds and checks everything it reads.

use std::io::{self, Read, Write};
use std::path::PathBuf;

/// Longest string either side accepts: a path, a plugin id or name, or an error.
const MAX_STRING: usize = 64 * 1024;

/// Most frames one block may carry, which bounds what a response can allocate.
pub(crate) const MAX_FRAMES: u32 = 48_000;

/// Most channels a block may carry.
pub(crate) const MAX_CHANNELS: u32 = 64;

/// Which plugin standard a file implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standard {
	Clap,
	Vst3,
}

/// What the chain asks of the host.
#[derive(Debug, PartialEq)]
pub(crate) enum Request {
	/// Load one plugin and prepare it for this format. Always the first message.
	Open {
		standard: Standard,
		path: PathBuf,
		id: Option<String>,
		sample_rate: u32,
		channels: u32,
		max_frames: u32,
	},
	/// Process one block of interleaved samples.
	Process { seq: u64, samples: Vec<f32> },
}

/// What the host answers.
#[derive(Debug, PartialEq)]
pub(crate) enum Response {
	/// The plugin loaded and is ready to process, delaying its output by `latency` frames.
	Opened { name: String, latency: u32 },
	/// The plugin could not load or failed while processing. The host exits after this.
	Failed { message: String },
	/// One processed block, in the same layout and length as its request.
	Processed { seq: u64, samples: Vec<f32> },
}

const OPEN: u8 = 1;
const PROCESS: u8 = 2;
const OPENED: u8 = 3;
const FAILED: u8 = 4;
const PROCESSED: u8 = 5;

impl Request {
	pub(crate) fn write(&self, out: &mut impl Write) -> io::Result<()> {
		match self {
			Self::Open {
				standard,
				path,
				id,
				sample_rate,
				channels,
				max_frames,
			} => {
				out.write_all(&[OPEN])?;
				out.write_all(&[match standard {
					Standard::Clap => 0,
					Standard::Vst3 => 1,
				}])?;
				write_bytes(out, &path_bytes(path))?;
				match id {
					Some(id) => {
						out.write_all(&[1])?;
						write_bytes(out, id.as_bytes())?;
					}
					None => out.write_all(&[0])?,
				}
				out.write_all(&sample_rate.to_le_bytes())?;
				out.write_all(&channels.to_le_bytes())?;
				out.write_all(&max_frames.to_le_bytes())
			}
			Self::Process { seq, samples } => {
				out.write_all(&[PROCESS])?;
				out.write_all(&seq.to_le_bytes())?;
				write_samples(out, samples)
			}
		}
	}

	/// The next request, or `None` at a clean end of input.
	#[cfg_attr(
		not(any(test, feature = "plugin-host")),
		expect(dead_code, reason = "the host side, built with `plugin-host`")
	)]
	pub(crate) fn read(input: &mut impl Read) -> io::Result<Option<Self>> {
		let Some(tag) = read_tag(input)? else { return Ok(None) };
		Ok(Some(match tag {
			OPEN => {
				let standard = match read_u8(input)? {
					0 => Standard::Clap,
					1 => Standard::Vst3,
					other => return Err(invalid(format!("unknown plugin standard {other}"))),
				};
				let path = bytes_path(read_bytes(input)?)?;
				let id = match read_u8(input)? {
					0 => None,
					1 => Some(read_string(input)?),
					other => return Err(invalid(format!("bad id marker {other}"))),
				};
				Self::Open {
					standard,
					path,
					id,
					sample_rate: read_u32(input)?,
					channels: read_u32(input)?,
					max_frames: read_u32(input)?,
				}
			}
			PROCESS => Self::Process {
				seq: read_u64(input)?,
				samples: read_samples(input)?,
			},
			other => return Err(invalid(format!("unknown request {other}"))),
		}))
	}
}

impl Response {
	#[cfg_attr(
		not(any(test, feature = "plugin-host")),
		expect(dead_code, reason = "the host side, built with `plugin-host`")
	)]
	pub(crate) fn write(&self, out: &mut impl Write) -> io::Result<()> {
		match self {
			Self::Opened { name, latency } => {
				out.write_all(&[OPENED])?;
				write_bytes(out, name.as_bytes())?;
				out.write_all(&latency.to_le_bytes())
			}
			Self::Failed { message } => {
				out.write_all(&[FAILED])?;
				write_bytes(out, truncate(message).as_bytes())
			}
			Self::Processed { seq, samples } => {
				out.write_all(&[PROCESSED])?;
				out.write_all(&seq.to_le_bytes())?;
				write_samples(out, samples)
			}
		}
	}

	/// The next response, or `None` once the host closed its output.
	pub(crate) fn read(input: &mut impl Read) -> io::Result<Option<Self>> {
		let Some(tag) = read_tag(input)? else { return Ok(None) };
		Ok(Some(match tag {
			OPENED => Self::Opened {
				name: read_string(input)?,
				latency: read_u32(input)?,
			},
			FAILED => Self::Failed {
				message: read_string(input)?,
			},
			PROCESSED => Self::Processed {
				seq: read_u64(input)?,
				samples: read_samples(input)?,
			},
			other => return Err(invalid(format!("unknown response {other}"))),
		}))
	}
}

/// Cut a message to what the reader accepts, on a character boundary.
#[cfg_attr(
	not(any(test, feature = "plugin-host")),
	expect(dead_code, reason = "the host side, built with `plugin-host`")
)]
fn truncate(message: &str) -> &str {
	if message.len() <= MAX_STRING {
		return message;
	}
	let mut end = MAX_STRING;
	while !message.is_char_boundary(end) {
		end -= 1;
	}
	&message[..end]
}

fn invalid(message: String) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A path's native form: its bytes on Unix, its UTF-16 code units (little-endian) on Windows.
#[cfg(unix)]
fn path_bytes(path: &std::path::Path) -> Vec<u8> {
	use std::os::unix::ffi::OsStrExt;
	path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &std::path::Path) -> Vec<u8> {
	use std::os::windows::ffi::OsStrExt;
	path.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect()
}

/// The inverse of [`path_bytes`].
#[cfg(unix)]
#[cfg_attr(
	not(any(test, feature = "plugin-host")),
	expect(dead_code, reason = "the host side, built with `plugin-host`")
)]
fn bytes_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
	use std::os::unix::ffi::OsStringExt;
	Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(windows)]
#[cfg_attr(
	not(any(test, feature = "plugin-host")),
	expect(dead_code, reason = "the host side, built with `plugin-host`")
)]
fn bytes_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
	use std::os::windows::ffi::OsStringExt;
	let (pairs, odd) = bytes.as_chunks::<2>();
	if !odd.is_empty() {
		return Err(invalid("a path of an odd number of bytes".into()));
	}
	let wide: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
	Ok(PathBuf::from(std::ffi::OsString::from_wide(&wide)))
}

fn write_bytes(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
	if bytes.len() > MAX_STRING {
		return Err(invalid(format!("{} bytes is longer than {MAX_STRING}", bytes.len())));
	}
	out.write_all(&(bytes.len() as u32).to_le_bytes())?;
	out.write_all(bytes)
}

fn write_samples(out: &mut impl Write, samples: &[f32]) -> io::Result<()> {
	let max = MAX_FRAMES as usize * MAX_CHANNELS as usize;
	if samples.len() > max {
		return Err(invalid(format!("{} samples is more than {max}", samples.len())));
	}
	out.write_all(&(samples.len() as u32).to_le_bytes())?;
	let mut bytes = Vec::with_capacity(samples.len() * 4);
	for sample in samples {
		bytes.extend_from_slice(&sample.to_le_bytes());
	}
	out.write_all(&bytes)
}

/// A message tag, or `None` at a clean end of input between messages.
fn read_tag(input: &mut impl Read) -> io::Result<Option<u8>> {
	let mut tag = [0u8];
	loop {
		match input.read(&mut tag) {
			Ok(0) => return Ok(None),
			Ok(_) => return Ok(Some(tag[0])),
			Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
			Err(error) => return Err(error),
		}
	}
}

#[cfg_attr(
	not(any(test, feature = "plugin-host")),
	expect(dead_code, reason = "the host side, built with `plugin-host`")
)]
fn read_u8(input: &mut impl Read) -> io::Result<u8> {
	let mut buf = [0u8; 1];
	input.read_exact(&mut buf)?;
	Ok(buf[0])
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
	let mut buf = [0u8; 4];
	input.read_exact(&mut buf)?;
	Ok(u32::from_le_bytes(buf))
}

fn read_u64(input: &mut impl Read) -> io::Result<u64> {
	let mut buf = [0u8; 8];
	input.read_exact(&mut buf)?;
	Ok(u64::from_le_bytes(buf))
}

fn read_bytes(input: &mut impl Read) -> io::Result<Vec<u8>> {
	let len = read_u32(input)? as usize;
	if len > MAX_STRING {
		return Err(invalid(format!("{len} bytes is longer than {MAX_STRING}")));
	}
	let mut bytes = vec![0; len];
	input.read_exact(&mut bytes)?;
	Ok(bytes)
}

fn read_string(input: &mut impl Read) -> io::Result<String> {
	String::from_utf8(read_bytes(input)?).map_err(|error| invalid(error.to_string()))
}

fn read_samples(input: &mut impl Read) -> io::Result<Vec<f32>> {
	let len = read_u32(input)? as usize;
	let max = MAX_FRAMES as usize * MAX_CHANNELS as usize;
	if len > max {
		return Err(invalid(format!("{len} samples is more than {max}")));
	}
	let mut bytes = vec![0u8; len * 4];
	input.read_exact(&mut bytes)?;
	Ok(bytes
		.as_chunks::<4>()
		.0
		.iter()
		.map(|chunk| f32::from_le_bytes(*chunk))
		.collect())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn messages_round_trip() {
		let requests = [
			Request::Open {
				standard: Standard::Vst3,
				path: PathBuf::from("/plugins/Gain.vst3"),
				id: Some("ABCD".into()),
				sample_rate: 48_000,
				channels: 2,
				max_frames: 4800,
			},
			Request::Open {
				standard: Standard::Clap,
				path: PathBuf::from("gain.clap"),
				id: None,
				sample_rate: 44_100,
				channels: 1,
				max_frames: 441,
			},
			Request::Process {
				seq: 7,
				samples: vec![0.5, -0.25, 1.0],
			},
		];
		let mut bytes = Vec::new();
		for request in &requests {
			request.write(&mut bytes).unwrap();
		}
		let mut input = bytes.as_slice();
		for request in requests {
			assert_eq!(Request::read(&mut input).unwrap(), Some(request));
		}
		assert_eq!(Request::read(&mut input).unwrap(), None);

		let responses = [
			Response::Opened {
				name: "Gain".into(),
				latency: 64,
			},
			Response::Processed {
				seq: 3,
				samples: vec![0.0; 960],
			},
			Response::Failed {
				message: "no audio ports".into(),
			},
		];
		let mut bytes = Vec::new();
		for response in &responses {
			response.write(&mut bytes).unwrap();
		}
		let mut input = bytes.as_slice();
		for response in responses {
			assert_eq!(Response::read(&mut input).unwrap(), Some(response));
		}
		assert_eq!(Response::read(&mut input).unwrap(), None);
	}

	#[test]
	fn hostile_lengths_are_refused_before_allocating() {
		let mut bytes = vec![PROCESSED];
		bytes.extend_from_slice(&1u64.to_le_bytes());
		bytes.extend_from_slice(&u32::MAX.to_le_bytes());
		assert!(Response::read(&mut bytes.as_slice()).is_err());

		let mut bytes = vec![FAILED];
		bytes.extend_from_slice(&u32::MAX.to_le_bytes());
		assert!(Response::read(&mut bytes.as_slice()).is_err());

		assert!(Response::read(&mut [99u8].as_slice()).is_err());
		// A message cut off midway is an error, not a clean end.
		assert!(Response::read(&mut [PROCESSED, 1, 2].as_slice()).is_err());
	}

	#[test]
	fn long_failures_are_truncated_to_what_the_reader_accepts() {
		let message = "é".repeat(MAX_STRING);
		let mut bytes = Vec::new();
		Response::Failed { message }.write(&mut bytes).unwrap();
		let Some(Response::Failed { message }) = Response::read(&mut bytes.as_slice()).unwrap() else {
			panic!("a failure");
		};
		assert!(message.len() <= MAX_STRING);
	}
}
