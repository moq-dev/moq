//! The keys and objects of the store layout a [`Producer`](crate::Producer) writes.
//!
//! See the [crate docs](crate#layout) for the layout itself.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moq_net::track::Position;
use moq_net::varint;
use object_store::path::Path;
use serde::{Deserialize, Serialize};

use crate::path::{check_id, decode_track, encode_track, push};
use crate::{Error, ID_MAX, ID_WIDTH, Result, VERSION};

/// The object version a producer writes. Readers decode up to [`VERSION`] first, so a release
/// that reads a new version ships before one that writes it.
pub(crate) const WRITE_VERSION: u64 = 2;

/// The broadcast's completion marker, beside its track segments.
pub(crate) const BROADCAST_END: &str = ".end";
/// A track's properties, which sort before every object key.
pub(crate) const TRACK_INFO: &str = ".info";
/// A track's completion marker, which sorts after every object key.
pub(crate) const TRACK_END: &str = "end";

/// A track's directory under a broadcast prefix: its name as one canonical segment.
pub(crate) fn track_dir(prefix: &Path, track: &str) -> Result<Path> {
	push(prefix, &encode_track(track)?)
}

/// What one entry under a track's directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Name {
	/// `.info`
	Info,
	/// `end`
	End,
	/// An object, named by where its content starts.
	Object(Start),
}

impl Name {
	/// Parse the last segment of a key under a track's directory, refusing anything else.
	pub(crate) fn parse(name: &str) -> Result<Self> {
		match name {
			TRACK_INFO => Ok(Self::Info),
			TRACK_END => Ok(Self::End),
			name => Ok(Self::Object(Start::parse(name)?)),
		}
	}
}

/// Decode a track directory's segment back into its name, refusing a non-canonical one.
pub(crate) fn parse_track(segment: &str) -> Result<String> {
	decode_track(segment)
}

/// Where an object's content starts: its first group and frame index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Start {
	pub group: u64,
	pub frame: u64,
}

impl Start {
	/// `<group>-<frame>`, zero-padded so keys sort in content order.
	pub(crate) fn name(&self) -> Result<String> {
		Ok(format!("{}-{}", id(self.group)?, id(self.frame)?))
	}

	fn parse(name: &str) -> Result<Self> {
		let invalid = || Error::Path(name.to_string());
		let (group, frame) = name.split_once('-').ok_or_else(invalid)?;
		Ok(Self {
			group: parse_id(group).ok_or_else(invalid)??,
			frame: parse_id(frame).ok_or_else(invalid)??,
		})
	}
}

fn id(value: u64) -> Result<String> {
	Ok(format!("{:0width$}", check_id(value)?, width = ID_WIDTH))
}

/// `None` when the field is not exactly [`ID_WIDTH`] digits.
fn parse_id(field: &str) -> Option<Result<u64>> {
	if field.len() != ID_WIDTH || !field.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	Some(
		field
			.parse()
			.map_err(|_| Error::Path(field.to_string()))
			.and_then(check_id),
	)
}

/// A track's clean end, stored in its `end` once the broadcast ended. A track that stopped
/// without finishing stores none. An unknown kind is refused, since skipping it would misreport
/// how the track ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum End {
	/// A clean end at this exclusive position.
	Finish(At),
}

/// A [`Position`] as stored, ignoring members it does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct At {
	pub group: u64,
	pub frame: u64,
}

impl From<Position> for At {
	fn from(position: Position) -> Self {
		Self {
			group: position.group,
			frame: position.frame,
		}
	}
}

impl End {
	/// Refused when its position is one the archive can't replay, so a producer fails writing it
	/// rather than leaving a marker every later read refuses.
	pub(crate) fn encode(&self) -> Result<Bytes> {
		self.validate()?;
		Ok(Bytes::from(serde_json::to_vec(self)?))
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
		let end: Self = serde_json::from_slice(bytes)?;
		end.validate()?;
		Ok(end)
	}

	/// A finish within the IDs, or just past the last group an ID names.
	fn validate(&self) -> Result<()> {
		match *self {
			Self::Finish(At { group, frame: 0 }) if group == ID_MAX + 1 => Ok(()),
			Self::Finish(At { group, frame }) => check_id(group).and(check_id(frame)).map(drop),
		}
	}
}

/// One frame's timestamp and original payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
	/// Absolute timestamp in the track's timescale, or `None` on an untimed track.
	pub timestamp: Option<u64>,
	/// Original frame payload, including any group-scoped compression.
	pub payload: Bytes,
}

/// One group's stored run of frames and optional declared end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
	pub sequence: u64,
	/// How many keys just below `sequence` the source declared it never produces: the run
	/// `sequence - skipped..sequence`. Any other key between it and the entry before is one the
	/// archive can't account for. Zero when an object version 2 stored it, which can't say.
	pub skipped: u64,
	pub frames: Vec<Frame>,
	pub end: Option<u64>,
}

/// One object: entries in ascending sequence order, the first starting at `frame_start`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Object {
	/// The first entry's first frame index, or the next index for an end-only object.
	pub frame_start: u64,
	pub entries: Vec<Entry>,
}

impl Object {
	/// The key this object is stored under.
	pub(crate) fn start(&self) -> Result<Start> {
		let first = self.entries.first().ok_or(Error::Empty)?;
		Ok(Start {
			group: first.sequence,
			frame: self.frame_start,
		})
	}

	/// The first stored frame's timestamp, `None` when empty or untimed.
	pub(crate) fn timestamp(&self) -> Option<u64> {
		self.entries.first()?.frames.first()?.timestamp
	}

	/// Whether this object closes a previously stored run without adding frames.
	pub(crate) fn is_end_only(&self) -> bool {
		self.entries.first().is_some_and(|entry| entry.frames.is_empty())
	}

	/// Its payload bytes plus a small per-frame overhead, for a byte-bounded cache.
	pub(crate) fn weight(&self) -> u64 {
		let frames = self.entries.iter().flat_map(|entry| &entry.frames);
		frames.map(|frame| frame.payload.len() as u64 + 32).sum::<u64>() + 64
	}

	/// Where recording resumes: after the last frame or, if its end is known, after its group.
	pub(crate) fn next(&self) -> Result<Position> {
		let last = self.entries.last().ok_or(Error::Empty)?;
		if last.end.is_some() {
			return Ok(Position::group(last.sequence + 1));
		}
		let first = match self.entries.len() {
			1 => self.frame_start,
			_ => 0,
		};
		Ok(Position::new(
			last.sequence,
			first.checked_add(last.frames.len() as u64).ok_or(Error::Overflow)?,
		))
	}

	/// The version, first frame index, and entry tables, followed by every payload in order.
	/// Version 2 can't carry skip runs, so it leaves them out, and they read as unaccounted keys.
	pub(crate) fn encode(&self, timed: bool, version: u64) -> Result<Bytes> {
		if !(2..=VERSION).contains(&version) {
			return Err(Error::Version(version));
		}
		self.validate(timed)?;

		let mut table = BytesMut::new();
		write(&mut table, version)?;
		write(&mut table, self.frame_start)?;
		write(&mut table, self.entries.len() as u64)?;

		let mut payload = BytesMut::new();
		let mut prev: Option<u64> = None;
		for entry in &self.entries {
			let delta = match prev {
				None => entry.sequence,
				Some(prev) => entry.sequence - prev - 1,
			};
			prev = Some(entry.sequence);
			write(&mut table, delta)?;
			if version >= 3 {
				write(&mut table, entry.skipped)?;
			}
			write(&mut table, u64::from(entry.end.is_some()))?;
			if let Some(end) = entry.end {
				table.put_u64(end);
			}
			write(&mut table, entry.frames.len() as u64)?;
			for frame in &entry.frames {
				if let Some(timestamp) = frame.timestamp {
					write(&mut table, timestamp)?;
				}
				write(&mut table, frame.payload.len() as u64)?;
				payload.extend_from_slice(&frame.payload);
			}
		}

		table.extend_from_slice(&payload);
		Ok(table.freeze())
	}

	/// Decode a whole table before slicing any payload; `timed` is whether the track's `.info`
	/// declares a timescale, which says whether each frame stores a timestamp.
	pub(crate) fn decode(mut buf: impl Buf, timed: bool) -> Result<Self> {
		let version = read(&mut buf)?;
		if !(2..=VERSION).contains(&version) {
			return Err(Error::Version(version));
		}
		let frame_start = read(&mut buf)?;
		// Each entry has at least a sequence, skip run from version 3, end presence, and frame count.
		let count = read_count(&mut buf, if version >= 3 { 4 } else { 3 })?;

		let per_frame = if timed { 2 } else { 1 };
		let mut lengths = Vec::new();
		let mut raw = Vec::with_capacity(count);
		let mut prev: Option<u64> = None;
		for _ in 0..count {
			let delta = read(&mut buf)?;
			let sequence = match prev {
				None => delta,
				Some(prev) => prev
					.checked_add(1)
					.and_then(|next| next.checked_add(delta))
					.ok_or(Error::Overflow)?,
			};
			check_id(sequence)?;
			prev = Some(sequence);
			let skipped = match version {
				2 => 0,
				_ => read(&mut buf)?,
			};
			let end = match read(&mut buf)? {
				0 => None,
				1 => Some(buf.try_get_u64().map_err(|_| Error::Table)?),
				_ => return Err(Error::Table),
			};
			let frames = read_count(&mut buf, per_frame)?;
			let mut timestamps = Vec::with_capacity(frames);
			for _ in 0..frames {
				timestamps.push(match timed {
					true => Some(check_id(read(&mut buf)?)?),
					false => None,
				});
				lengths.push(read(&mut buf)?);
			}
			raw.push((sequence, skipped, end, timestamps));
		}

		let mut payload = buf.copy_to_bytes(buf.remaining());
		let total = lengths
			.iter()
			.try_fold(0u64, |sum, len| sum.checked_add(*len))
			.ok_or(Error::Overflow)?;
		if total != payload.len() as u64 {
			return Err(Error::Table);
		}

		let mut lengths = lengths.into_iter();
		let entries = raw
			.into_iter()
			.map(|(sequence, skipped, end, timestamps)| Entry {
				sequence,
				skipped,
				end,
				frames: timestamps
					.into_iter()
					.map(|timestamp| {
						let len = lengths.next().expect("one length per frame") as usize;
						Frame {
							timestamp,
							payload: payload.split_to(len),
						}
					})
					.collect(),
			})
			.collect();

		let object = Self { frame_start, entries };
		object.validate(timed)?;
		Ok(object)
	}

	fn validate(&self, timed: bool) -> Result<()> {
		if self.entries.is_empty() {
			return Err(Error::Empty);
		}
		check_id(self.frame_start)?;
		let mut prev: Option<u64> = None;
		for entry in &self.entries {
			let sequence = check_id(entry.sequence)?;
			if prev.is_some_and(|prev| sequence <= prev) {
				return Err(Error::Sequence);
			}
			// A skip run lies in the hole below the entry, and belongs to the object holding the
			// group's start, so a continuation carries none.
			let hole = match prev {
				Some(prev) => sequence - prev - 1,
				None if self.frame_start > 0 => 0,
				None => sequence,
			};
			if entry.skipped > hole {
				return Err(Error::Table);
			}
			prev = Some(sequence);
			if entry.frames.is_empty() && (entry.end.is_none() || self.entries.len() != 1 || self.frame_start == 0) {
				return Err(Error::Table);
			}
			if entry.end.is_some_and(|end| end < sequence) {
				return Err(Error::Table);
			}
			for frame in &entry.frames {
				match frame.timestamp {
					Some(timestamp) if timed => {
						check_id(timestamp)?;
						if entry.end.is_some_and(|end| timestamp > end) {
							return Err(Error::Table);
						}
					}
					None if !timed => {}
					_ => return Err(Error::Timing),
				}
			}
		}
		Ok(())
	}
}

fn write(buf: &mut impl BufMut, value: u64) -> Result<()> {
	varint::encode_quic(value, buf).map_err(|_| Error::Overflow)
}

fn read(mut buf: &mut (impl Buf + ?Sized)) -> Result<u64> {
	varint::decode_quic(&mut buf).map_err(|_| Error::Table)
}

/// A count of entries at least `min` bytes each, refused when the rest of the buffer can't hold it.
fn read_count(buf: &mut impl Buf, min: usize) -> Result<usize> {
	let count = usize::try_from(read(buf)?).map_err(|_| Error::Overflow)?;
	if count > buf.remaining() / min {
		return Err(Error::Table);
	}
	Ok(count)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::ID_MAX;

	fn frame(timestamp: Option<u64>, payload: &'static [u8]) -> Frame {
		Frame {
			timestamp,
			payload: Bytes::from_static(payload),
		}
	}

	#[test]
	fn keys_sort_in_content_order() {
		let names: Vec<String> = [(0, 0), (0, 3), (1, 0), (10, 0), (10, 11)]
			.into_iter()
			.map(|(group, frame)| Start { group, frame }.name().unwrap())
			.collect();
		let mut sorted = names.clone();
		sorted.sort();
		assert_eq!(names, sorted);
		assert_eq!(names[1], "0000000000000000000-0000000000000000003");
		assert!(
			names
				.iter()
				.all(|name| name.as_str() < TRACK_END && name.as_str() > TRACK_INFO)
		);
	}

	#[test]
	fn names_roundtrip() {
		let start = Start {
			group: ID_MAX,
			frame: 2,
		};
		let name = start.name().unwrap();
		assert_eq!(Name::parse(&name).unwrap(), Name::Object(start));

		assert_eq!(Name::parse(".info").unwrap(), Name::Info);
		assert_eq!(Name::parse("end").unwrap(), Name::End);
		for bad in [
			"7",
			"segments",
			"0000000000000000007",
			"0000000000000000007-x",
			"0009007199254740992-0000000000000000000",
			// Main builds before the format shipped added the first frame's timestamp.
			"0000000000000000007-0000000000000000002-0000000000000000009",
		] {
			assert!(
				matches!(Name::parse(bad), Err(Error::Path(_)) | Err(Error::Id(_))),
				"{bad}"
			);
		}
	}

	#[test]
	fn end_markers_are_json() {
		let finish = End::Finish(At { group: 5, frame: 3 });
		assert_eq!(
			finish.encode().unwrap().as_ref(),
			br#"{"finish":{"group":5,"frame":3}}"#
		);
		assert_eq!(End::decode(&finish.encode().unwrap()).unwrap(), finish);
		assert!(End::decode(br#"{"finish":{"group":5}}"#).is_err());
		assert!(End::decode(br#"{"pause":{"group":5,"frame":3}}"#).is_err());
		// A member a later writer adds to the position is skipped.
		assert_eq!(
			End::decode(br#"{"finish":{"group":5,"frame":3,"at":1}}"#).unwrap(),
			finish
		);
	}

	#[test]
	fn groups_roundtrip() {
		let object = Object {
			frame_start: 4,
			entries: vec![
				Entry {
					sequence: 3,
					skipped: 0,
					end: Some(10),
					frames: vec![frame(Some(10), b"a"), frame(Some(9), b"bb")],
				},
				Entry {
					sequence: 7,
					skipped: 0,
					end: None,
					frames: vec![frame(Some(12), b"ccc")],
				},
			],
		};
		let bytes = object.encode(true, WRITE_VERSION).unwrap();
		assert_eq!(Object::decode(bytes.clone(), true).unwrap(), object);
		assert!(Object::decode(bytes, false).is_err());
		assert_eq!(object.start().unwrap(), Start { group: 3, frame: 4 });
		assert_eq!(object.timestamp(), Some(10));
		assert_eq!(object.next().unwrap(), Position::new(7, 1));

		let split = Object {
			frame_start: 4,
			entries: vec![object.entries[0].clone()],
		};
		assert_eq!(split.next().unwrap(), Position::group(4));
	}

	#[test]
	fn version_3_stores_skip_runs() {
		let object = Object {
			frame_start: 0,
			entries: vec![
				Entry {
					sequence: 5,
					skipped: 2,
					end: None,
					frames: vec![frame(None, b"a")],
				},
				Entry {
					sequence: 9,
					skipped: 3,
					end: None,
					frames: vec![frame(None, b"b")],
				},
			],
		};
		let bytes = object.encode(false, 3).unwrap();
		// Version, frame start, two entries: each a sequence delta then its skip run.
		assert_eq!(&bytes[..6], &[3, 0, 2, 5, 2, 0]);
		assert_eq!(Object::decode(bytes, false).unwrap(), object);

		// Version 2 can't say, so its holes are all unaccounted.
		let v2 = Object::decode(object.encode(false, 2).unwrap(), false).unwrap();
		assert!(v2.entries.iter().all(|entry| entry.skipped == 0));
		assert!(matches!(object.encode(false, 4), Err(Error::Version(4))));
	}

	#[test]
	fn a_skip_run_stays_in_its_hole() {
		let entry = |sequence, skipped| Entry {
			sequence,
			skipped,
			end: None,
			frames: vec![frame(None, b"a")],
		};
		let object = |frame_start, entries| Object { frame_start, entries };
		// Down to key 0 below the first entry, and to just past the entry before.
		assert!(object(0, vec![entry(5, 5), entry(9, 3)]).encode(false, 3).is_ok());
		assert!(matches!(
			object(0, vec![entry(5, 6)]).encode(false, 3),
			Err(Error::Table)
		));
		assert!(matches!(
			object(0, vec![entry(5, 0), entry(9, 4)]).encode(false, 3),
			Err(Error::Table)
		));
		// A continuation's run belongs to the object holding its group's start.
		assert!(matches!(
			object(2, vec![entry(5, 1)]).encode(false, 3),
			Err(Error::Table)
		));
		// Refused on decode too.
		assert!(matches!(
			Object::decode(&[3, 0, 1, 5, 6, 0, 1, 1, b'a'][..], false),
			Err(Error::Table)
		));
	}

	#[test]
	fn an_untimed_object_stores_no_timestamps() {
		let object = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 2,
				skipped: 0,
				end: None,
				frames: vec![frame(None, b"x"), frame(None, b"yz")],
			}],
		};
		let bytes = object.encode(false, WRITE_VERSION).unwrap();
		// Version, frame start, one entry: sequence 2, no end, two frame lengths, then payloads.
		assert_eq!(
			bytes.as_ref(),
			&[WRITE_VERSION as u8, 0, 1, 2, 0, 2, 1, 2, b'x', b'y', b'z']
		);
		assert_eq!(Object::decode(bytes.clone(), false).unwrap(), object);
		assert!(matches!(object.encode(true, WRITE_VERSION), Err(Error::Timing)));
	}

	#[test]
	fn an_end_only_object_uses_the_next_frame_key() {
		let mut object = Object {
			frame_start: 3,
			entries: vec![Entry {
				sequence: 7,
				skipped: 0,
				frames: Vec::new(),
				end: Some(12),
			}],
		};
		for timed in [false, true] {
			let bytes = object.encode(timed, WRITE_VERSION).unwrap();
			assert_eq!(bytes.as_ref(), &[2, 3, 1, 7, 1, 0, 0, 0, 0, 0, 0, 0, 12, 0]);
			assert_eq!(Object::decode(bytes, timed).unwrap(), object);
		}
		assert_eq!(object.start().unwrap(), Start { group: 7, frame: 3 });
		assert_eq!(object.next().unwrap(), Position::group(8));
		object.entries[0].end = Some(u64::MAX);
		assert_eq!(
			Object::decode(object.encode(true, WRITE_VERSION).unwrap(), true).unwrap(),
			object
		);
		object.entries[0].end = Some(6);
		assert!(object.encode(true, WRITE_VERSION).is_err());
		assert!(Object::decode(&[2, 3, 1, 7, 2, 12, 0][..], true).is_err());
		assert!(Object::decode(&[2, 0, 1, 7, 1, 0, 0, 0, 0, 0, 0, 0, 12, 0][..], true).is_err());
	}

	#[test]
	fn malformed_objects_are_refused() {
		let empty = Object::default();
		assert!(matches!(empty.encode(true, WRITE_VERSION), Err(Error::Empty)));

		let descending = Object {
			frame_start: 0,
			entries: vec![
				Entry {
					sequence: 5,
					skipped: 0,
					end: None,
					frames: vec![frame(None, b"a")],
				},
				Entry {
					sequence: 5,
					skipped: 0,
					end: None,
					frames: vec![frame(None, b"b")],
				},
			],
		};
		assert!(matches!(descending.encode(false, WRITE_VERSION), Err(Error::Sequence)));

		let no_frames = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 5,
				skipped: 0,
				end: None,
				frames: Vec::new(),
			}],
		};
		assert!(matches!(no_frames.encode(false, WRITE_VERSION), Err(Error::Table)));

		let good = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 1,
				skipped: 0,
				end: None,
				frames: vec![frame(None, b"abc")],
			}],
		}
		.encode(false, WRITE_VERSION)
		.unwrap();
		// Truncated payload, trailing bytes, and an absurd count.
		assert!(Object::decode(&good[..good.len() - 1], false).is_err());
		let mut trailing = good.to_vec();
		trailing.push(0);
		assert!(Object::decode(&trailing[..], false).is_err());
		assert!(matches!(
			Object::decode(&[VERSION as u8, 0, 0x7f][..], false),
			Err(Error::Table)
		));
		// Release wrote version 1, and main builds before the format shipped wrote 4.
		for version in [1, 4] {
			assert!(matches!(
				Object::decode(&[version, 0, 0][..], false),
				Err(Error::Version(v)) if v == version as u64
			));
		}

		// A first frame index past the format's IDs.
		let mut past = Object {
			frame_start: ID_MAX,
			entries: vec![Entry {
				sequence: 1,
				skipped: 0,
				end: None,
				frames: vec![frame(None, b"abc")],
			}],
		};
		let at_max = past.encode(false, WRITE_VERSION).unwrap();
		assert_eq!(Object::decode(at_max, false).unwrap(), past);
		past.frame_start = ID_MAX + 1;
		assert!(matches!(past.encode(false, WRITE_VERSION), Err(Error::Id(_))));
		let mut table = BytesMut::new();
		for value in [WRITE_VERSION, ID_MAX + 1, 1, 1, 0, 1, 3] {
			write(&mut table, value).unwrap();
		}
		table.extend_from_slice(b"abc");
		assert!(matches!(Object::decode(table.freeze(), false), Err(Error::Id(_))));
	}

	/// An end position past the format's IDs is refused, so replaying it can't overflow.
	#[test]
	fn end_positions_are_ids() {
		let at = |group: u64, frame: u64| format!(r#"{{"finish":{{"group":{group},"frame":{frame}}}}}"#);
		// Within the IDs, and the clean end just past a last group at `ID_MAX`.
		for (group, frame) in [(ID_MAX, ID_MAX), (ID_MAX + 1, 0)] {
			let end = End::decode(at(group, frame).as_bytes()).unwrap();
			assert_eq!(End::decode(&end.encode().unwrap()).unwrap(), end);
		}
		// Refused both ways, so a producer never writes a marker a replay refuses.
		for (group, frame) in [(ID_MAX + 1, 1), (ID_MAX + 2, 0), (0, ID_MAX + 1), (u64::MAX, 1)] {
			assert!(matches!(End::decode(at(group, frame).as_bytes()), Err(Error::Id(_))));
			let end = End::Finish(At { group, frame });
			assert!(matches!(end.encode(), Err(Error::Id(_))), "{end:?}");
		}
	}
}
