//! A plugin's saved settings, and the blob that carries them.

use bytes::Bytes;

use super::protocol::Standard;
use crate::Error;

/// The largest state any plugin may save, counted as the whole blob with its
/// header and stream lengths, which bounds what crosses the host's pipe.
pub(crate) const MAX_STATE: usize = 16 << 20;

/// Marks a blob as a plugin state, so an unrelated file is refused rather than loaded.
const MAGIC: &[u8; 4] = b"moqp";

/// The blob's layout, which a later version would bump.
const VERSION: u8 = 1;

/// The magic, the version, and the standard.
const HEADER: usize = MAGIC.len() + 2;

/// The little-endian `u32` length before each stream.
const LENGTH: usize = 4;

/// A plugin's settings as the plugin saved them, to keep in a scene file.
///
/// Opaque: store [`as_bytes`](Self::as_bytes) and read it back with
/// [`from_bytes`](Self::from_bytes). It records which standard saved it, so a
/// CLAP plugin's state never loads into a VST3 plugin. Cheap to clone.
///
/// The bytes are `moqp`, a version byte (1), the standard (0 for CLAP, 1 for
/// VST3), then each of the plugin's streams (CLAP's one, or the VST3
/// component's and edit controller's) after its little-endian `u32` length,
/// with nothing after the last. [`from_bytes`](Self::from_bytes) checks that
/// framing; only the plugin can check what its streams say, when it loads.
/// Version 1 blobs stay readable.
#[derive(Clone, PartialEq, Eq)]
pub struct State {
	bytes: Bytes,
}

/// What a state holds for its standard.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parts<'a> {
	/// The plugin's `state` extension stream.
	Clap(&'a [u8]),
	/// The component's and the edit controller's streams.
	Vst3 { component: &'a [u8], controller: &'a [u8] },
}

impl State {
	/// A state read back from storage, as [`as_bytes`](Self::as_bytes) gave it.
	///
	/// Fails on anything else. The plugin itself may still refuse it when it
	/// loads, which shows as a failed filter.
	pub fn from_bytes(bytes: impl Into<Bytes>) -> Result<Self, Error> {
		let state = Self { bytes: bytes.into() };
		state.check().map_err(Error::Unsupported)?;
		Ok(state)
	}

	/// The bytes to store.
	pub fn as_bytes(&self) -> &[u8] {
		&self.bytes
	}

	/// A CLAP plugin's `state` stream, or why it cannot be kept.
	#[cfg(any(test, feature = "plugin-host"))]
	pub(crate) fn clap(stream: &[u8]) -> Result<Self, String> {
		Self::encode(Standard::Clap, &[stream])
	}

	/// A VST3 component's and edit controller's streams, or why they cannot be kept.
	#[cfg(any(test, feature = "plugin-host"))]
	pub(crate) fn vst3(component: &[u8], controller: &[u8]) -> Result<Self, String> {
		Self::encode(Standard::Vst3, &[component, controller])
	}

	#[cfg(any(test, feature = "plugin-host"))]
	fn encode(standard: Standard, streams: &[&[u8]]) -> Result<Self, String> {
		let length = HEADER + streams.iter().map(|stream| LENGTH + stream.len()).sum::<usize>();
		if length > MAX_STATE {
			return Err(format!(
				"the plugin's settings take {length} bytes, more than {MAX_STATE}"
			));
		}
		let mut bytes = Vec::with_capacity(length);
		bytes.extend_from_slice(MAGIC);
		bytes.push(VERSION);
		bytes.push(standard.tag());
		for stream in streams {
			// Under MAX_STATE, so it fits.
			bytes.extend_from_slice(&(stream.len() as u32).to_le_bytes());
			bytes.extend_from_slice(stream);
		}
		Ok(Self { bytes: bytes.into() })
	}

	/// The standard that saved it.
	pub(crate) fn standard(&self) -> Standard {
		match self.parts() {
			Parts::Clap(_) => Standard::Clap,
			Parts::Vst3 { .. } => Standard::Vst3,
		}
	}

	pub(crate) fn parts(&self) -> Parts<'_> {
		Self::split(&self.bytes).expect("checked when built")
	}

	fn check(&self) -> Result<(), String> {
		if self.bytes.len() > MAX_STATE {
			return Err(format!(
				"a plugin state of {} bytes is larger than {MAX_STATE}",
				self.bytes.len()
			));
		}
		Self::split(&self.bytes).map(|_| ())
	}

	fn split(bytes: &[u8]) -> Result<Parts<'_>, String> {
		let Some((header, body)) = bytes.split_first_chunk::<HEADER>() else {
			return Err("too short to be a plugin state".into());
		};
		if &header[..MAGIC.len()] != MAGIC {
			return Err("not a plugin state".into());
		}
		if header[MAGIC.len()] != VERSION {
			return Err(format!("a plugin state of unknown version {}", header[MAGIC.len()]));
		}
		let standard = Standard::from_tag(header[MAGIC.len() + 1]).ok_or("a plugin state of an unknown standard")?;
		let mut streams: [&[u8]; 2] = [&[], &[]];
		let count = match standard {
			Standard::Clap => 1,
			Standard::Vst3 => 2,
		};
		let mut rest = body;
		for stream in &mut streams[..count] {
			let Some((length, after)) = rest.split_first_chunk::<LENGTH>() else {
				return Err("a plugin state cut short".into());
			};
			let length = u32::from_le_bytes(*length) as usize;
			if length > after.len() {
				return Err("a plugin state cut short".into());
			}
			(*stream, rest) = after.split_at(length);
		}
		if !rest.is_empty() {
			return Err(format!(
				"a plugin state with {} bytes after its last stream",
				rest.len()
			));
		}
		Ok(match standard {
			Standard::Clap => Parts::Clap(streams[0]),
			Standard::Vst3 => Parts::Vst3 {
				component: streams[0],
				controller: streams[1],
			},
		})
	}
}

impl std::fmt::Debug for State {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("State")
			.field("standard", &self.standard())
			.field("bytes", &self.bytes.len())
			.finish()
	}
}

#[cfg(test)]
mod test;
