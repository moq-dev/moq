use std::collections::BTreeMap;

use bytes::Bytes;

use crate::{Message, MessageKind, flv};

/// The most tracks whose headers are kept, audio and video together, and likewise their configs.
const MAX_TRACKS: usize = 32;

/// The largest codec configuration or script message kept: moq-mux refuses larger H.264 and H.265
/// parameter sets too, and real ones take under a few kilobytes.
const MAX_SIZE: usize = 64 * 1024;

/// The messages a sink joining a live publish needs first: the latest `onMetaData`, and each track's
/// latest sequence header and enhanced-RTMP video metadata (HDR color) or audio channel layout.
///
/// [`observe`](Self::observe) every message of the publish, then send a new sink the
/// [`snapshot`](Self::snapshot) before the keyframe it starts on. A track's new header replaces its
/// old one, whatever codec either is for, and drops what else configured another codec.
///
/// It holds at most 32 tracks of each, ignoring further ones, and nothing over 64 KiB: a larger
/// message only clears the one it replaces.
#[derive(Clone, Debug, Default)]
pub struct HeaderCache {
	metadata: Option<Message>,
	headers: BTreeMap<(Media, u8), Message>,
	/// Each with the codec it is for.
	configs: BTreeMap<(Media, u8), ([u8; 4], Message)>,
}

/// The media a track id belongs to, ordered as [`HeaderCache::snapshot`] replays them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Media {
	Video,
	Audio,
}

impl HeaderCache {
	/// Keep what `message` states about the stream, if anything.
	pub fn observe(&mut self, message: &Message) {
		let (media, packet) = match message.kind {
			MessageKind::Video => (Media::Video, flv::Packet::video(&message.data)),
			MessageKind::Audio => (Media::Audio, flv::Packet::audio(&message.data)),
			MessageKind::Data => {
				if crate::metadata::is_on_metadata(&message.data) {
					self.metadata = (message.data.len() <= MAX_SIZE).then(|| copy(message));
				}
				return;
			}
		};
		let (header, tracks) = match packet {
			Some(flv::Packet::SequenceHeader(tracks)) => (true, tracks),
			Some(flv::Packet::Config(tracks)) => (false, tracks),
			Some(flv::Packet::Keyframe) | None => return,
		};

		// Tracks sharing a message are kept apart, so replacing one leaves the others.
		let shared = tracks.clone().nth(1).is_some();
		for track in tracks {
			let key = (media, track.id);
			let alone = (track.payload.len() <= MAX_SIZE).then(|| match shared {
				true => Message::new(
					message.kind,
					track.alone(message.data[0], message.data[1]),
					message.timestamp,
				),
				false => copy(message),
			});
			if header {
				if self.configs.get(&key).is_some_and(|(codec, _)| *codec != track.fourcc) {
					self.configs.remove(&key);
				}
				replace(&mut self.headers, key, alone);
			} else {
				replace(&mut self.configs, key, alone.map(|alone| (track.fourcc, alone)));
			}
		}
	}

	/// The messages to replay, in order: metadata, then video and audio sequence headers by track
	/// id, then what else configures those tracks.
	///
	/// Each keeps the timestamp it arrived with. One that shared a multitrack message with other
	/// tracks comes back in a message of its own.
	pub fn snapshot(&self) -> Vec<Message> {
		let tracks = self
			.headers
			.values()
			.chain(self.configs.values().map(|(_, config)| config));
		self.metadata.iter().chain(tracks).cloned().collect()
	}

	/// Whether a video sequence header is held.
	pub fn has_video_header(&self) -> bool {
		self.has(Media::Video)
	}

	/// Whether an audio sequence header is held.
	pub fn has_audio_header(&self) -> bool {
		self.has(Media::Audio)
	}

	/// Whether an `onMetaData` is held.
	pub fn has_metadata(&self) -> bool {
		self.metadata.is_some()
	}

	fn has(&self, media: Media) -> bool {
		self.headers.keys().any(|(held, _)| *held == media)
	}
}

/// Replace what a track holds, clearing it for `None`, unless that adds a track past the bound.
fn replace<T>(held: &mut BTreeMap<(Media, u8), T>, key: (Media, u8), value: Option<T>) {
	match value {
		Some(value) if held.len() < MAX_TRACKS || held.contains_key(&key) => drop(held.insert(key, value)),
		Some(_) => {}
		None => drop(held.remove(&key)),
	}
}

/// Copy a message, whose payload can share a much larger receive buffer.
fn copy(message: &Message) -> Message {
	Message::new(message.kind, Bytes::copy_from_slice(&message.data), message.timestamp)
}

#[cfg(test)]
mod test;
