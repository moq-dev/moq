//! The keys and objects of the store layout a [`Producer`](crate::Producer) writes.
//!
//! See the [crate docs](crate#layout) for the layout itself.

use std::collections::BTreeMap;
use std::mem::size_of;
use std::ops;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moq_net::track::Position;
use moq_net::varint;
use object_store::path::Path;
use serde::{Deserialize, Serialize};

use crate::path::{check_id, decode_track, encode_track, push};
use crate::{Error, ID_MAX, ID_WIDTH, Result};

mod summary;

pub(crate) use summary::Summary;

/// The oldest binary object version readers decode.
pub(crate) const MIN_VERSION: u64 = 2;
/// The newest binary object version readers decode.
pub(crate) const MAX_VERSION: u64 = 3;

/// The broadcast's completion marker, beside its track segments.
pub(crate) const BROADCAST_END: &str = ".end";
/// Sibling directory under the broadcast prefix holding per-track skip-only records.
pub(crate) const SKIPS_DIR: &str = ".skips";
/// A track's properties, which sort before every object key.
pub(crate) const TRACK_INFO: &str = ".info";
/// A track's completion marker, which sorts after every object key.
pub(crate) const TRACK_END: &str = "end";

/// A track's directory under a broadcast prefix: its name as one canonical segment.
pub(crate) fn track_dir(prefix: &Path, track: &str) -> Result<Path> {
	push(prefix, &encode_track(track)?)
}

/// The broadcast's sibling skip-record directory (`<prefix>/.skips`).
pub(crate) fn skips_root(prefix: &Path) -> Result<Path> {
	push(prefix, SKIPS_DIR)
}

/// A track's skip-only record directory (`<prefix>/.skips/<track>`).
pub(crate) fn track_skips_dir(prefix: &Path, track: &str) -> Result<Path> {
	push(&skips_root(prefix)?, &encode_track(track)?)
}

/// What one entry under a track's media directory is.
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
	/// Parse the last segment of a key under a track's media directory, refusing anything else.
	pub(crate) fn parse(name: &str) -> Result<Self> {
		match name {
			TRACK_INFO => Ok(Self::Info),
			TRACK_END => Ok(Self::End),
			name => Ok(Self::Object(Start::parse(name)?)),
		}
	}
}

/// `<seq>`, 19-digit zero-padded so skip-only records under `.skips/<track>/` sort in write order.
pub(crate) fn skip_name(seq: u64) -> Result<String> {
	id(seq)
}

/// Parse one skip-only record filename under `.skips/<track>/`, refusing anything else.
pub(crate) fn parse_skip(name: &str) -> Result<u64> {
	parse_id(name).ok_or_else(|| Error::Path(name.to_string()))?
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

	/// The exclusive position the track ended at.
	pub(crate) fn position(self) -> Position {
		match self {
			Self::Finish(At { group, frame }) => Position::new(group, frame),
		}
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
	pub frames: Vec<Frame>,
	pub end: Option<u64>,
}

/// One object: entries in ascending sequence order, the first starting at `frame_start`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Object {
	/// The first entry's first frame index, or the next index for an end-only object.
	pub frame_start: u64,
	pub entries: Vec<Entry>,
	/// Disjoint, non-adjacent upstream skip runs carried by a v3 object, or `None` for v2.
	pub skips: Option<Vec<ops::Range<u64>>>,
}

/// Maximum encoded object size accepted by both producers and consumers.
///
/// The payload ceiling is 32 MiB. The additional slots cover the in-memory
/// representation and its bounded table overhead.
pub(crate) const OBJECT_CEILING: usize =
	32 * 1024 * 1024 + size_of::<Object>() + size_of::<Entry>() + size_of::<Frame>();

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

	/// As [`Table::next`].
	pub(crate) fn next(&self) -> Result<Position> {
		self.table().next()
	}

	/// The version, first frame index, entry table, optional v3 skip table, and payloads in order.
	pub(crate) fn encode(&self, version: u64, timed: bool) -> Result<Bytes> {
		if !(MIN_VERSION..=MAX_VERSION).contains(&version) {
			return Err(Error::Version(version));
		}
		match (version, &self.skips) {
			(2, None) | (3, Some(_)) => {}
			_ => return Err(Error::Version(version)),
		}
		self.table().validate(timed)?;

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

		if let Some(skips) = &self.skips {
			encode_skips(&mut table, skips)?;
		}

		table.extend_from_slice(&payload);
		Ok(table.freeze())
	}

	/// Decode a whole object, its table before slicing any payload; `timed` is whether the track's
	/// `.info` declares a timescale, which says whether each frame stores a timestamp.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn decode(mut buf: impl Buf, timed: bool) -> Result<Self> {
		let bytes = buf.copy_to_bytes(buf.remaining());
		let table = Table::decode(&bytes, bytes.len() as u64, timed)?.ok_or(Error::Table)?;
		let entries = table
			.entries
			.iter()
			.map(|entry| {
				let mut payload = bytes.slice(entry.payload.start as usize..entry.payload.end as usize);
				let frames = entry.frames.iter().map(|header| Frame {
					timestamp: header.timestamp,
					payload: payload.split_to(header.size as usize),
				});
				Entry {
					sequence: entry.sequence,
					end: entry.end,
					frames: frames.collect(),
				}
			})
			.collect();
		Ok(Self {
			frame_start: table.frame_start,
			entries,
			skips: table.skips,
		})
	}

	/// Its table, with payloads placed from offset 0.
	fn table(&self) -> Table {
		let mut at = 0;
		let entries = self
			.entries
			.iter()
			.map(|entry| {
				let from = at;
				let frames = entry.frames.iter().map(|frame| {
					at += frame.payload.len() as u64;
					Header {
						timestamp: frame.timestamp,
						size: frame.payload.len() as u64,
					}
				});
				let frames = frames.collect();
				TableEntry {
					sequence: entry.sequence,
					frames,
					end: entry.end,
					payload: from..at,
				}
			})
			.collect();
		Table {
			frame_start: self.frame_start,
			entries,
			skips: self.skips.clone(),
		}
	}
}

/// One frame's timestamp and payload size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
	/// As [`Frame::timestamp`].
	pub timestamp: Option<u64>,
	pub size: u64,
}

/// One group's stored run of frame headers, and where its payloads lie in the object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableEntry {
	pub sequence: u64,
	pub frames: Vec<Header>,
	pub end: Option<u64>,
	/// The object's bytes holding its frames' payloads, back to back.
	pub payload: ops::Range<u64>,
}

/// An object without its payloads: the table it leads with, which a reader of the frame headers
/// alone fetches as a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
	/// As [`Object::frame_start`].
	pub frame_start: u64,
	pub entries: Vec<TableEntry>,
	/// As [`Object::skips`].
	pub skips: Option<Vec<ops::Range<u64>>>,
}

impl Table {
	/// Check the summary reader's one blind spot independently of validation.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn skips_only_interior_entries(prefix: &[u8], timed: bool) -> bool {
		let mut reader = Reader {
			prefix,
			at: 0,
			size: prefix.len() as u64,
		};
		let Ok(table) = Self::parse(&mut reader, timed) else {
			return false;
		};
		let [first, middle @ .., last] = table.entries.as_slice() else {
			return false;
		};
		let mut overlap = false;
		for run in table.skips.into_iter().flatten() {
			if run.contains(&first.sequence)
				|| run.end > last.sequence
				|| (table.frame_start > 0 && run.start <= first.sequence)
			{
				return false;
			}
			let index = middle.partition_point(|entry| entry.sequence < run.start);
			overlap |= middle.get(index).is_some_and(|entry| run.contains(&entry.sequence));
		}
		overlap
	}

	/// Decode the table an object of `size` bytes leads with from `prefix`, its first bytes, or
	/// `None` when the table goes on past them. `timed` is as for [`Object::decode`].
	pub(crate) fn decode(prefix: &[u8], size: u64, timed: bool) -> Result<Option<Self>> {
		let mut reader = Reader { prefix, at: 0, size };
		match Self::parse(&mut reader, timed) {
			Ok(table) => {
				table.validate(timed)?;
				Ok(Some(table))
			}
			Err(Stop::Short) => Ok(None),
			Err(Stop::Invalid(err)) => Err(err),
		}
	}

	fn parse(reader: &mut Reader, timed: bool) -> std::result::Result<Self, Stop> {
		let version = reader.read()?;
		if !(MIN_VERSION..=MAX_VERSION).contains(&version) {
			return Err(Error::Version(version).into());
		}
		let frame_start = reader.read()?;
		// Each entry has at least a sequence, end presence, and frame count.
		let count = reader.read_count(3)?;

		let per_frame = if timed { 2 } else { 1 };
		let mut entries: Vec<TableEntry> = Vec::with_capacity(reader.fits(count, 3));
		let mut total = 0u64;
		for _ in 0..count {
			let delta = reader.read()?;
			let sequence = match entries.last() {
				None => delta,
				Some(prev) => prev
					.sequence
					.checked_add(1)
					.and_then(|next| next.checked_add(delta))
					.ok_or(Error::Overflow)?,
			};
			check_id(sequence)?;
			let end = match reader.read()? {
				0 => None,
				1 => Some(reader.read_u64()?),
				_ => return Err(Error::Table.into()),
			};
			let count = reader.read_count(per_frame)?;
			let mut frames = Vec::with_capacity(reader.fits(count, per_frame));
			let from = total;
			for _ in 0..count {
				let timestamp = match timed {
					true => Some(check_id(reader.read()?)?),
					false => None,
				};
				let size = reader.read()?;
				total = total.checked_add(size).ok_or(Error::Overflow)?;
				frames.push(Header { timestamp, size });
			}
			entries.push(TableEntry {
				sequence,
				frames,
				end,
				payload: from..total,
			});
		}

		let skips = match version >= 3 {
			true => Some(reader.read_skips()?),
			false => None,
		};

		// The payloads fill the rest of the object exactly.
		if reader.at.checked_add(total) != Some(reader.size) {
			return Err(Error::Table.into());
		}
		for entry in &mut entries {
			entry.payload = entry.payload.start + reader.at..entry.payload.end + reader.at;
		}
		Ok(Self {
			frame_start,
			entries,
			skips,
		})
	}

	/// The key its object is stored under.
	pub(crate) fn start(&self) -> Result<Start> {
		let first = self.entries.first().ok_or(Error::Empty)?;
		Ok(Start {
			group: first.sequence,
			frame: self.frame_start,
		})
	}

	/// Where recording resumes: after the last frame or, if its end is known, after its group.
	pub(crate) fn next(&self) -> Result<Position> {
		let last = self.entries.last().ok_or(Error::Empty)?;
		if last.end.is_some() {
			return Ok(Position::group(last.sequence + 1));
		}
		let first = self.first(self.entries.len() - 1);
		Ok(Position::new(
			last.sequence,
			first.checked_add(last.frames.len() as u64).ok_or(Error::Overflow)?,
		))
	}

	/// The index within its group of the first frame of the entry at `position`.
	pub(crate) fn first(&self, position: usize) -> u64 {
		match position {
			0 => self.frame_start,
			_ => 0,
		}
	}

	/// Roughly the memory it takes, for a byte-bounded cache.
	pub(crate) fn weight(&self) -> u64 {
		let frames: u64 = self
			.entries
			.iter()
			.map(|entry| entry.frames.len() as u64 * 32 + 64)
			.sum();
		let skips = self.skips.as_ref().map_or(0, |skips| skips.len() as u64 * 16);
		frames + skips + 64
	}

	fn validate(&self, timed: bool) -> Result<()> {
		if self.entries.is_empty() {
			return Err(Error::Empty);
		}
		check_id(self.frame_start)?;
		let mut prev = None;
		for entry in &self.entries {
			let sequence = check_id(entry.sequence)?;
			if prev.is_some_and(|prev| sequence <= prev) {
				return Err(Error::Sequence);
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
		if let Some(skips) = &self.skips {
			validate_skips(skips)?;
			let first = self.entries[0].sequence;
			let last = self.entries.last().expect("entries is non-empty").sequence;
			let mut entry_idx = 0;
			for run in skips {
				if run.end > last {
					return Err(Error::Sequence);
				}
				if self.frame_start > 0 && run.start <= first {
					return Err(Error::Sequence);
				}
				while entry_idx < self.entries.len() && self.entries[entry_idx].sequence < run.start {
					entry_idx += 1;
				}
				if entry_idx < self.entries.len() && self.entries[entry_idx].sequence < run.end {
					return Err(Error::Sequence);
				}
			}
		}
		Ok(())
	}
}

/// One skip-only record: upstream skip runs that could not ride on a media object.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SkipRecord {
	pub skips: Vec<ops::Range<u64>>,
}

impl SkipRecord {
	pub(crate) fn encode(&self, version: u64) -> Result<Bytes> {
		if !(3..=MAX_VERSION).contains(&version) {
			return Err(Error::Version(version));
		}
		self.validate()?;
		let mut buf = BytesMut::new();
		write(&mut buf, version)?;
		encode_skips(&mut buf, &self.skips)?;
		Ok(buf.freeze())
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
		let mut reader = Reader {
			prefix: bytes,
			at: 0,
			size: bytes.len() as u64,
		};
		let record = Self::parse(&mut reader).map_err(|stop| match stop {
			Stop::Short => Error::Table,
			Stop::Invalid(err) => err,
		})?;
		if !reader.rest().is_empty() {
			return Err(Error::Table);
		}
		record.validate()?;
		Ok(record)
	}

	fn parse(reader: &mut Reader) -> std::result::Result<Self, Stop> {
		Self::parse_version(reader)?;
		Ok(Self {
			skips: reader.read_skips()?,
		})
	}

	fn parse_version(reader: &mut Reader) -> std::result::Result<(), Stop> {
		let version = reader.read()?;
		match (3..=MAX_VERSION).contains(&version) {
			true => Ok(()),
			false => Err(Error::Version(version).into()),
		}
	}

	/// The highest sequence skipped by a record that [`decode`](Self::decode)s, which this checks as
	/// strictly without allocating for its runs.
	pub(crate) fn decode_high(bytes: &[u8]) -> Result<u64> {
		let mut reader = Reader {
			prefix: bytes,
			at: 0,
			size: bytes.len() as u64,
		};
		let runs = Self::parse_high(&mut reader).map_err(|stop| match stop {
			Stop::Short => Error::Table,
			Stop::Invalid(err) => err,
		})?;
		if !reader.rest().is_empty() {
			return Err(Error::Table);
		}
		Ok(runs.end.ok_or(Error::Empty)? - 1)
	}

	fn parse_high(reader: &mut Reader) -> std::result::Result<SkipRuns, Stop> {
		Self::parse_version(reader)?;
		let mut runs = SkipRuns::default();
		for _ in 0..reader.read_count(2)? {
			runs.next(reader.read()?, reader.read()?)?;
		}
		Ok(runs)
	}

	fn validate(&self) -> Result<()> {
		if self.skips.is_empty() {
			return Err(Error::Empty);
		}
		validate_skips(&self.skips)
	}
}

/// Disjoint, non-adjacent half-open skip runs, coalesced on insert.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub(crate) struct SkipSet {
	runs: BTreeMap<u64, u64>,
}

impl SkipSet {
	pub(crate) fn len(&self) -> usize {
		self.runs.len()
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.runs.is_empty()
	}

	pub(crate) fn insert(&mut self, run: ops::Range<u64>) {
		if run.start >= run.end {
			return;
		}
		let mut start = run.start;
		let mut end = run.end;
		if let Some((&prev_start, &prev_end)) = self.runs.range(..=start).next_back()
			&& prev_end >= start
		{
			self.runs.remove(&prev_start);
			start = prev_start;
			end = end.max(prev_end);
		}
		let keys: Vec<u64> = self.runs.range(start..=end).map(|(&s, _)| s).collect();
		for key in keys {
			let existing_end = self.runs.remove(&key).expect("key came from map");
			end = end.max(existing_end);
		}
		self.runs.insert(start, end);
	}

	pub(crate) fn remove(&mut self, run: ops::Range<u64>) {
		if run.start >= run.end {
			return;
		}
		if let Some((&start, &end)) = self.runs.range(..run.start).next_back()
			&& end > run.start
		{
			self.runs.remove(&start);
			self.runs.insert(start, run.start);
			if end > run.end {
				self.runs.insert(run.end, end);
				return;
			}
		}
		let keys: Vec<u64> = self.runs.range(run.start..run.end).map(|(&s, _)| s).collect();
		for start in keys {
			let end = self.runs.remove(&start).expect("key came from map");
			if end > run.end {
				self.runs.insert(run.end, end);
			}
		}
	}

	pub(crate) fn take_range(&mut self, range: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		if range.start >= range.end {
			return Vec::new();
		}
		let mut taken = Vec::new();
		if let Some((&start, &end)) = self.runs.range(..range.start).next_back()
			&& end > range.start
		{
			self.runs.remove(&start);
			self.runs.insert(start, range.start);
			if end > range.end {
				taken.push(range.start..range.end);
				self.runs.insert(range.end, end);
				return taken;
			}
			taken.push(range.start..end);
		}
		let keys: Vec<u64> = self
			.runs
			.range(range.start..range.end)
			.map(|(&start, _)| start)
			.collect();
		for start in keys {
			let end = self.runs.remove(&start).expect("key came from map");
			if end <= range.end {
				taken.push(start..end);
			} else {
				taken.push(start..range.end);
				self.runs.insert(range.end, end);
			}
		}
		taken
	}

	/// The runs' keys within `range`, in order.
	pub(crate) fn within(&self, range: ops::Range<u64>) -> impl Iterator<Item = ops::Range<u64>> + '_ {
		let from = self
			.runs
			.range(..=range.start)
			.next_back()
			.map_or(range.start, |(&start, _)| start);
		self.runs.range(from..range.end).filter_map(move |(&start, &end)| {
			let run = start.max(range.start)..end.min(range.end);
			(run.start < run.end).then_some(run)
		})
	}

	pub(crate) fn into_vec(self) -> Vec<ops::Range<u64>> {
		self.runs.into_iter().map(|(start, end)| start..end).collect()
	}
}

fn encode_skips(table: &mut BytesMut, skips: &[ops::Range<u64>]) -> Result<()> {
	write(table, skips.len() as u64)?;
	let mut prev_end: Option<u64> = None;
	for run in skips {
		let start = match prev_end {
			None => run.start,
			Some(prev) => run.start - prev - 1,
		};
		let count = run.end - run.start - 1;
		write(table, start)?;
		write(table, count)?;
		prev_end = Some(run.end);
	}
	Ok(())
}

/// Decodes the runs of a skip table one at a time, holding only where the last one ended.
#[derive(Default)]
struct SkipRuns {
	end: Option<u64>,
}

impl SkipRuns {
	/// The next run from its two fields: the gap past the smallest start that leaves it apart from
	/// the run before, and how many sequences follow its first.
	fn next(&mut self, gap: u64, more: u64) -> Result<ops::Range<u64>> {
		let floor = match self.end {
			None => 0,
			Some(end) => end + 1,
		};
		let start = check_id(floor.checked_add(gap).ok_or(Error::Overflow)?)?;
		let last = check_id(start.checked_add(more).ok_or(Error::Overflow)?)?;
		self.end = Some(last + 1);
		Ok(start..last + 1)
	}
}

fn validate_skips(skips: &[ops::Range<u64>]) -> Result<()> {
	let mut prev_end: Option<u64> = None;
	for run in skips {
		if run.start >= run.end {
			return Err(Error::Table);
		}
		check_id(run.start)?;
		check_id(run.end - 1)?;
		if prev_end.is_some_and(|prev| run.start <= prev) {
			return Err(Error::Sequence);
		}
		prev_end = Some(run.end);
	}
	Ok(())
}

fn write(buf: &mut impl BufMut, value: u64) -> Result<()> {
	varint::encode_quic(value, buf).map_err(|_| Error::Overflow)
}

/// Why [`Table::parse`] stopped.
enum Stop {
	/// The table goes on past the bytes in hand.
	Short,
	Invalid(Error),
}

impl From<Error> for Stop {
	fn from(err: Error) -> Self {
		Self::Invalid(err)
	}
}

/// Reads the fields of an object of `size` bytes from a `prefix` of it, telling a prefix that is
/// too short apart from an object that is.
struct Reader<'a> {
	prefix: &'a [u8],
	/// How far it read.
	at: u64,
	size: u64,
}

impl Reader<'_> {
	/// The bytes in hand past those read.
	fn rest(&self) -> &[u8] {
		&self.prefix[self.at as usize..]
	}

	/// What running out of the bytes in hand means.
	fn short(&self) -> Stop {
		match (self.prefix.len() as u64) < self.size {
			true => Stop::Short,
			false => Error::Table.into(),
		}
	}

	fn read(&mut self) -> std::result::Result<u64, Stop> {
		let mut rest = self.rest();
		let before = rest.len();
		let value = varint::decode_quic(&mut rest).map_err(|_| self.short())?;
		self.at += (before - rest.len()) as u64;
		Ok(value)
	}

	fn read_u64(&mut self) -> std::result::Result<u64, Stop> {
		let value = self.rest().try_get_u64().map_err(|_| self.short())?;
		self.at += 8;
		Ok(value)
	}

	/// A count of items at least `min` bytes each, refused when the rest of the object can't hold it.
	fn read_count(&mut self, min: u64) -> std::result::Result<u64, Stop> {
		let count = self.read()?;
		match count > self.size.saturating_sub(self.at) / min {
			true => Err(Error::Table.into()),
			false => Ok(count),
		}
	}

	/// How many of `count` items at least `min` bytes each the bytes in hand can hold, to allocate for.
	fn fits(&self, count: u64, min: u64) -> usize {
		count.min(self.rest().len() as u64 / min) as usize
	}

	fn read_skips(&mut self) -> std::result::Result<Vec<ops::Range<u64>>, Stop> {
		// Each skip run encodes a start delta and a count varint.
		let count = self.read_count(2)?;
		let mut skips: Vec<ops::Range<u64>> = Vec::with_capacity(self.fits(count, 2));
		let mut runs = SkipRuns::default();
		for _ in 0..count {
			skips.push(runs.next(self.read()?, self.read()?)?);
		}
		Ok(skips)
	}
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

		let skip = skip_name(ID_MAX).unwrap();
		assert_eq!(parse_skip(&skip).unwrap(), ID_MAX);
		assert!(skip_name(0).unwrap() < skip_name(1).unwrap());
		for bad_skip in [
			"",
			"7",
			"000000000000000000x",
			"0009007199254740992",
			"skip-0000000000000000000",
		] {
			assert!(
				matches!(parse_skip(bad_skip), Err(Error::Path(_)) | Err(Error::Id(_))),
				"{bad_skip}"
			);
		}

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
			"skip-0000000000000000000",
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
					end: Some(10),
					frames: vec![frame(Some(10), b"a"), frame(Some(9), b"bb")],
				},
				Entry {
					sequence: 7,
					end: None,
					frames: vec![frame(Some(12), b"ccc")],
				},
			],
			skips: None,
		};
		let bytes = object.encode(2, true).unwrap();
		assert_eq!(Object::decode(bytes.clone(), true).unwrap(), object);
		assert!(Object::decode(bytes, false).is_err());
		assert_eq!(object.start().unwrap(), Start { group: 3, frame: 4 });
		assert_eq!(object.timestamp(), Some(10));
		assert_eq!(object.next().unwrap(), Position::new(7, 1));

		let split = Object {
			frame_start: 4,
			entries: vec![object.entries[0].clone()],
			skips: None,
		};
		assert_eq!(split.next().unwrap(), Position::group(4));
	}

	#[test]
	fn an_untimed_object_stores_no_timestamps() {
		let object = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 2,
				end: None,
				frames: vec![frame(None, b"x"), frame(None, b"yz")],
			}],
			skips: None,
		};
		let bytes = object.encode(2, false).unwrap();
		// Version, frame start, one entry: sequence 2, no end, two frame lengths, then payloads.
		assert_eq!(bytes.as_ref(), &[2, 0, 1, 2, 0, 2, 1, 2, b'x', b'y', b'z']);
		assert_eq!(Object::decode(bytes.clone(), false).unwrap(), object);
		assert!(matches!(object.encode(2, true), Err(Error::Timing)));
		assert!(matches!(object.encode(3, false), Err(Error::Version(3))));
	}

	#[test]
	fn an_end_only_object_uses_the_next_frame_key() {
		let mut object = Object {
			frame_start: 3,
			entries: vec![Entry {
				sequence: 7,
				frames: Vec::new(),
				end: Some(12),
			}],
			skips: None,
		};
		for timed in [false, true] {
			let bytes = object.encode(2, timed).unwrap();
			assert_eq!(bytes.as_ref(), &[2, 3, 1, 7, 1, 0, 0, 0, 0, 0, 0, 0, 12, 0]);
			assert_eq!(Object::decode(bytes, timed).unwrap(), object);
		}
		assert_eq!(object.start().unwrap(), Start { group: 7, frame: 3 });
		assert_eq!(object.next().unwrap(), Position::group(8));
		object.entries[0].end = Some(u64::MAX);
		assert_eq!(Object::decode(object.encode(2, true).unwrap(), true).unwrap(), object);
		object.entries[0].end = Some(6);
		assert!(object.encode(2, true).is_err());
		assert!(Object::decode(&[2, 3, 1, 7, 2, 12, 0][..], true).is_err());
		assert!(Object::decode(&[2, 0, 1, 7, 1, 0, 0, 0, 0, 0, 0, 0, 12, 0][..], true).is_err());
	}

	#[test]
	fn malformed_objects_are_refused() {
		let empty = Object::default();
		assert!(matches!(empty.encode(2, true), Err(Error::Empty)));

		let descending = Object {
			frame_start: 0,
			entries: vec![
				Entry {
					sequence: 5,
					end: None,
					frames: vec![frame(None, b"a")],
				},
				Entry {
					sequence: 5,
					end: None,
					frames: vec![frame(None, b"b")],
				},
			],
			skips: None,
		};
		assert!(matches!(descending.encode(2, false), Err(Error::Sequence)));

		let no_frames = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 5,
				end: None,
				frames: Vec::new(),
			}],
			skips: None,
		};
		assert!(matches!(no_frames.encode(2, false), Err(Error::Table)));

		let good = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 1,
				end: None,
				frames: vec![frame(None, b"abc")],
			}],
			skips: None,
		}
		.encode(2, false)
		.unwrap();
		// Truncated payload, trailing bytes, and an absurd count.
		assert!(Object::decode(&good[..good.len() - 1], false).is_err());
		let mut trailing = good.to_vec();
		trailing.push(0);
		assert!(Object::decode(&trailing[..], false).is_err());
		assert!(matches!(Object::decode(&[3, 0, 0x7f][..], false), Err(Error::Table)));
		// Version 1 predates declared group ends, and version 4 is unknown.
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
				end: None,
				frames: vec![frame(None, b"abc")],
			}],
			skips: None,
		};
		let at_max = past.encode(2, false).unwrap();
		assert_eq!(Object::decode(at_max, false).unwrap(), past);
		past.frame_start = ID_MAX + 1;
		assert!(matches!(past.encode(2, false), Err(Error::Id(_))));
		let mut table = BytesMut::new();
		for value in [2, ID_MAX + 1, 1, 1, 0, 1, 3] {
			write(&mut table, value).unwrap();
		}
		table.extend_from_slice(b"abc");
		assert!(matches!(Object::decode(table.freeze(), false), Err(Error::Id(_))));
	}

	#[test]
	fn v3_objects_store_inline_skips_before_payload() {
		let object = Object {
			frame_start: 0,
			entries: vec![
				Entry {
					sequence: 2,
					end: None,
					frames: vec![frame(None, b"a")],
				},
				Entry {
					sequence: 10,
					end: None,
					frames: vec![frame(None, b"bb")],
				},
			],
			skips: Some(vec![0..2, 3..5, 7..10]),
		};
		let bytes = object.encode(3, false).unwrap();
		assert!(matches!(object.encode(2, false), Err(Error::Version(2))));
		// Version 3, frame_start 0, 2 entries, then skip table (3 runs), then payloads "abb".
		assert_eq!(bytes[0], 3);
		assert_eq!(&bytes[bytes.len() - 3..], b"abb");
		assert_eq!(Object::decode(bytes, false).unwrap(), object);

		// A v3 object with no skips preserves the v3 distinction from v2 (`None`).
		let empty_skips = Object {
			frame_start: 0,
			entries: vec![Entry {
				sequence: 0,
				end: None,
				frames: vec![frame(None, b"x")],
			}],
			skips: Some(Vec::new()),
		};
		let bytes = empty_skips.encode(3, false).unwrap();
		assert_eq!(bytes.as_ref(), &[3, 0, 1, 0, 0, 1, 1, 0, b'x']);
		assert_eq!(Object::decode(bytes, false).unwrap(), empty_skips);

		// A continuation object allows skips after its first entry and refuses ones at or below it.
		let mut continuation = Object {
			frame_start: 2,
			entries: vec![
				Entry {
					sequence: 3,
					end: Some(4),
					frames: vec![frame(None, b"a")],
				},
				Entry {
					sequence: 8,
					end: None,
					frames: vec![frame(None, b"b")],
				},
			],
			skips: Some(std::iter::once(5..8).collect()),
		};
		let bytes = continuation.encode(3, false).unwrap();
		assert_eq!(Object::decode(bytes, false).unwrap(), continuation);
		continuation.skips = Some(std::iter::once(0..3).collect());
		assert!(matches!(continuation.encode(3, false), Err(Error::Sequence)));
		continuation.skips = Some(std::iter::once(3..4).collect());
		assert!(matches!(continuation.encode(3, false), Err(Error::Sequence)));

		// Invalid inline skip tables are refused.
		let invalid_cases = [
			std::iter::once(5..5).collect(),  // empty
			vec![1..3, 3..5],                 // adjacent (uncoalesced)
			vec![4..6, 2..3],                 // unsorted
			std::iter::once(2..4).collect(),  // overlaps entry 2
			std::iter::once(9..11).collect(), // past last entry 10
		];
		for bad in invalid_cases {
			let mut candidate = object.clone();
			candidate.skips = Some(bad);
			assert!(candidate.encode(3, false).is_err());
		}
	}

	/// A table read as a prefix of its object is incomplete until its last byte, then the same
	/// however much of the payload came with it, each entry placed on its own payload.
	#[test]
	fn a_table_decodes_from_a_prefix_once_it_is_whole() {
		let entry = |sequence: u64, sizes: &[usize], end| Entry {
			sequence,
			end,
			frames: (sequence..)
				.zip(sizes)
				.map(|(pts, size)| Frame {
					timestamp: Some(pts),
					payload: vec![sequence as u8; *size].into(),
				})
				.collect(),
		};
		let object = Object {
			frame_start: 0,
			entries: vec![entry(5, &[300, 0, 7], Some(90)), entry(100, &[1, 70_000], None)],
			skips: Some(vec![20..30, 40..41]),
		};
		let bytes = object.encode(3, true).unwrap();
		let size = bytes.len() as u64;
		let whole = Table::decode(&bytes, size, true).unwrap().unwrap();
		let table = whole.entries[0].payload.start as usize;
		assert_eq!(whole.entries[1].payload, whole.entries[0].payload.end..size);
		assert!(bytes[table..table + 307].iter().all(|byte| *byte == 5));
		for len in 0..table {
			assert_eq!(Table::decode(&bytes[..len], size, true).unwrap(), None, "{len}");
		}
		for len in [table, table + 1, bytes.len()] {
			assert_eq!(Table::decode(&bytes[..len], size, true).unwrap().as_ref(), Some(&whole));
		}
		// The payloads must fill the object exactly, however little of them was read.
		assert!(matches!(
			Table::decode(&bytes[..table], size + 1, true),
			Err(Error::Table)
		));
	}

	#[test]
	fn skip_records_roundtrip_and_validate() {
		let record = SkipRecord {
			skips: vec![0..1, 2..5, ID_MAX..ID_MAX + 1],
		};
		let bytes = record.encode(3).unwrap();
		assert_eq!(bytes[0], 3);
		assert_eq!(SkipRecord::decode(&bytes).unwrap(), record);
		assert_eq!(SkipRecord::decode_high(&bytes).unwrap(), ID_MAX);
		assert!(matches!(record.encode(2), Err(Error::Version(2))));

		// Trailing bytes, empty record, and unsupported versions are refused.
		let mut trailing = bytes.to_vec();
		trailing.push(0);
		assert!(matches!(SkipRecord::decode(&trailing[..]), Err(Error::Table)));
		assert!(matches!(SkipRecord::decode_high(&trailing[..]), Err(Error::Table)));
		for short in 0..bytes.len() {
			assert!(matches!(SkipRecord::decode_high(&bytes[..short]), Err(Error::Table)));
		}
		assert!(matches!(SkipRecord::default().encode(3), Err(Error::Empty)));
		assert!(matches!(SkipRecord::decode(&[3, 0][..]), Err(Error::Empty)));
		assert!(matches!(SkipRecord::decode_high(&[3, 0][..]), Err(Error::Empty)));
		for version in [1, 2, 4] {
			assert!(matches!(
				SkipRecord::decode(&[version, 1, 0, 0][..]),
				Err(Error::Version(v)) if v == version as u64
			));
			assert!(matches!(
				SkipRecord::decode_high(&[version, 1, 0, 0][..]),
				Err(Error::Version(v)) if v == version as u64
			));
		}
		assert!(matches!(
			SkipRecord {
				skips: std::iter::once(ID_MAX + 1..ID_MAX + 2).collect(),
			}
			.encode(3),
			Err(Error::Id(_))
		));
	}

	#[test]
	fn skip_set_coalesces_splits_and_removes() {
		let mut set = SkipSet::default();
		set.insert(5..8);
		set.insert(2..5);
		set.insert(8..10);
		set.insert(12..15);
		assert_eq!(set.clone().into_vec(), vec![2..10, 12..15]);

		set.remove(4..6);
		assert_eq!(set.clone().into_vec(), vec![2..4, 6..10, 12..15]);

		assert_eq!(set.take_range(3..8), vec![3..4, 6..8]);
		assert_eq!(set.clone().into_vec(), vec![2..3, 8..10, 12..15]);

		// Clipped to the range, from a run starting below it, and leaving the set as it was.
		let within = |range| set.within(range).collect::<Vec<_>>();
		assert_eq!(within(9..13), vec![9..10, 12..13]);
		assert_eq!(within(2..3), vec![2..3]);
		assert_eq!(within(3..8), Vec::<std::ops::Range<u64>>::new());
		assert_eq!(within(0..u64::MAX), vec![2..3, 8..10, 12..15]);
		assert_eq!(set.into_vec(), vec![2..3, 8..10, 12..15]);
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
