//! The pipe protocol between a chain and its plugin host process.
//!
//! Little-endian, one tagged message after another: the chain writes requests
//! to the host's stdin and reads responses from its stdout. The host runs third
//! party code, so the chain bounds and checks everything it reads.

use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;

use super::state::State;

/// Longest string either side accepts: a path, a plugin id or name, or an error.
const MAX_STRING: usize = 64 * 1024;

/// Most frames one block may carry, which bounds what a response can allocate.
pub(crate) const MAX_FRAMES: u32 = 48_000;

/// Most channels a block may carry.
pub(crate) const MAX_CHANNELS: u32 = 64;

/// Most bytes of a state one response carries, so a large state goes out in
/// parts between the audio thread's answers rather than holding them up.
#[cfg(feature = "plugin-host")]
pub(crate) const STATE_PART: usize = MAX_STRING;

/// Which plugin standard a file implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standard {
	Clap,
	Vst3,
}

impl Standard {
	pub(crate) fn tag(self) -> u8 {
		match self {
			Self::Clap => 0,
			Self::Vst3 => 1,
		}
	}

	pub(crate) fn from_tag(tag: u8) -> Option<Self> {
		match tag {
			0 => Some(Self::Clap),
			1 => Some(Self::Vst3),
			_ => None,
		}
	}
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
		/// Settings to load the plugin with, of `standard`.
		state: Option<State>,
	},
	/// Process one block of interleaved samples.
	Process { seq: u64, samples: Vec<f32> },
	/// Open the plugin's editor window, answered by `EditorOpened` with the
	/// same id, and by `EditorClosed` once a window that opened closes.
	OpenEditor { id: u64 },
	/// Close editor `id`, if it is still open.
	CloseEditor { id: u64 },
	/// Read the plugin's settings once it has every edit made so far, answered
	/// by any number of `State` parts and then `StateEnd`, all with this id.
	Save { id: u64 },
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
	/// The next part of save `id`'s [`State`] bytes, at most [`STATE_PART`] long.
	State { id: u64, part: Vec<u8> },
	/// Save `id` is done: its parts make a [`State`], none means the plugin
	/// keeps no settings, and `error` says why it failed.
	StateEnd { id: u64, error: Option<String> },
	/// Editor `id` opened, or failed to with `error`.
	EditorOpened { id: u64, error: Option<String> },
	/// Editor `id`, which opened, closed without the chain asking.
	EditorClosed { id: u64 },
}

const OPEN: u8 = 1;
const PROCESS: u8 = 2;
const OPENED: u8 = 3;
const FAILED: u8 = 4;
const PROCESSED: u8 = 5;
const OPEN_EDITOR: u8 = 6;
const CLOSE_EDITOR: u8 = 7;
const STATE: u8 = 8;
const EDITOR_CLOSED: u8 = 9;
const SAVE: u8 = 10;
const STATE_END: u8 = 11;
const EDITOR_OPENED: u8 = 12;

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
				state,
			} => {
				out.write_all(&[OPEN, standard.tag()])?;
				write_bytes(out, &path_bytes(path))?;
				write_option(out, id.as_ref(), |out, id| write_bytes(out, id.as_bytes()))?;
				out.write_all(&sample_rate.to_le_bytes())?;
				out.write_all(&channels.to_le_bytes())?;
				out.write_all(&max_frames.to_le_bytes())?;
				write_option(out, state.as_ref(), write_state)
			}
			Self::Process { seq, samples } => {
				out.write_all(&[PROCESS])?;
				out.write_all(&seq.to_le_bytes())?;
				write_samples(out, samples)
			}
			Self::OpenEditor { id } => {
				out.write_all(&[OPEN_EDITOR])?;
				out.write_all(&id.to_le_bytes())
			}
			Self::CloseEditor { id } => {
				out.write_all(&[CLOSE_EDITOR])?;
				out.write_all(&id.to_le_bytes())
			}
			Self::Save { id } => {
				out.write_all(&[SAVE])?;
				out.write_all(&id.to_le_bytes())
			}
		}
	}

	/// The next request, or `None` at a clean end of input.
	#[cfg(any(test, feature = "plugin-host"))]
	pub(crate) fn read(input: &mut impl BufRead) -> io::Result<Option<Self>> {
		let Some(tag) = read_tag(input)? else { return Ok(None) };
		Ok(Some(match tag {
			OPEN => {
				let tag = read_u8(input)?;
				let standard =
					Standard::from_tag(tag).ok_or_else(|| invalid(format!("unknown plugin standard {tag}")))?;
				Self::Open {
					standard,
					path: bytes_path(read_bytes(input)?)?,
					id: read_option(input, read_string)?,
					sample_rate: read_u32(input)?,
					channels: read_u32(input)?,
					max_frames: read_u32(input)?,
					state: read_option(input, read_state)?,
				}
			}
			PROCESS => Self::Process {
				seq: read_u64(input)?,
				samples: read_samples(input)?,
			},
			OPEN_EDITOR => Self::OpenEditor { id: read_u64(input)? },
			CLOSE_EDITOR => Self::CloseEditor { id: read_u64(input)? },
			SAVE => Self::Save { id: read_u64(input)? },
			other => return Err(invalid(format!("unknown request {other}"))),
		}))
	}
}

impl Response {
	#[cfg(any(test, feature = "plugin-host"))]
	pub(crate) fn write(&self, out: &mut impl Write) -> io::Result<()> {
		match self {
			Self::Opened { name, latency } => {
				out.write_all(&[OPENED])?;
				write_bytes(out, truncate(name).as_bytes())?;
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
			Self::State { id, part } => {
				out.write_all(&[STATE])?;
				out.write_all(&id.to_le_bytes())?;
				write_bytes(out, part)
			}
			Self::StateEnd { id, error } => {
				out.write_all(&[STATE_END])?;
				out.write_all(&id.to_le_bytes())?;
				write_option(out, error.as_ref(), |out, error| {
					write_bytes(out, truncate(error).as_bytes())
				})
			}
			Self::EditorOpened { id, error } => {
				out.write_all(&[EDITOR_OPENED])?;
				out.write_all(&id.to_le_bytes())?;
				write_option(out, error.as_ref(), |out, error| {
					write_bytes(out, truncate(error).as_bytes())
				})
			}
			Self::EditorClosed { id } => {
				out.write_all(&[EDITOR_CLOSED])?;
				out.write_all(&id.to_le_bytes())
			}
		}
	}

	/// The next response, or `None` once the host closed its output.
	pub(crate) fn read(input: &mut impl BufRead) -> io::Result<Option<Self>> {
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
			STATE => Self::State {
				id: read_u64(input)?,
				part: read_bytes(input)?,
			},
			STATE_END => Self::StateEnd {
				id: read_u64(input)?,
				error: read_option(input, read_string)?,
			},
			EDITOR_OPENED => Self::EditorOpened {
				id: read_u64(input)?,
				error: read_option(input, read_string)?,
			},
			EDITOR_CLOSED => Self::EditorClosed { id: read_u64(input)? },
			other => return Err(invalid(format!("unknown response {other}"))),
		}))
	}
}

/// Cut a message to what the reader accepts, on a character boundary.
#[cfg(any(test, feature = "plugin-host"))]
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
#[cfg(all(unix, any(test, feature = "plugin-host")))]
fn bytes_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
	use std::os::unix::ffi::OsStringExt;
	Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(all(windows, any(test, feature = "plugin-host")))]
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
fn read_tag(input: &mut impl BufRead) -> io::Result<Option<u8>> {
	// `bytes` retries an interrupted read itself.
	input.bytes().next().transpose()
}

fn read_u8(input: &mut impl Read) -> io::Result<u8> {
	let mut buf = [0u8; 1];
	input.read_exact(&mut buf)?;
	Ok(buf[0])
}

fn read_bool(input: &mut impl Read) -> io::Result<bool> {
	match read_u8(input)? {
		0 => Ok(false),
		1 => Ok(true),
		other => Err(invalid(format!("bad flag {other}"))),
	}
}

fn write_option<W: Write, T>(
	out: &mut W,
	value: Option<T>,
	write: impl FnOnce(&mut W, T) -> io::Result<()>,
) -> io::Result<()> {
	match value {
		Some(value) => {
			out.write_all(&[1])?;
			write(out, value)
		}
		None => out.write_all(&[0]),
	}
}

fn read_option<R: Read, T>(input: &mut R, read: impl FnOnce(&mut R) -> io::Result<T>) -> io::Result<Option<T>> {
	match read_bool(input)? {
		true => read(input).map(Some),
		false => Ok(None),
	}
}

fn write_state(out: &mut impl Write, state: &State) -> io::Result<()> {
	let bytes = state.as_bytes();
	out.write_all(&(bytes.len() as u32).to_le_bytes())?;
	out.write_all(bytes)
}

/// A state, bounded by [`MAX_STATE`](super::state::MAX_STATE) before allocating and checked like any stored one.
#[cfg(any(test, feature = "plugin-host"))]
fn read_state(input: &mut impl Read) -> io::Result<State> {
	let len = read_u32(input)? as usize;
	if len > super::state::MAX_STATE {
		return Err(invalid(format!(
			"a state of {len} bytes is larger than {}",
			super::state::MAX_STATE
		)));
	}
	let mut bytes = vec![0; len];
	input.read_exact(&mut bytes)?;
	State::from_bytes(bytes).map_err(|error| invalid(error.to_string()))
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
mod test;
