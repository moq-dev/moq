//! Reads of stored objects: a table alone, or with the payloads of the groups asked for.
//!
//! A table is read as a prefix of its object, so a reader of frame headers downloads no more than
//! [`TABLE_READ`] or as much again as the table, whatever media follows it. Payloads are read a run
//! of neighbouring groups at a time and cached by group, or a run of one group's frames at a time
//! for a reader that stops short of the rest.

use std::collections::BTreeMap;
use std::ops;
use std::sync::{Arc, Mutex};

use bytes::{Bytes, BytesMut};
use object_store::path::Path;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt};

use super::Shared;
use super::index::{self, Index, Start};
use crate::Error;
use crate::layout::{Header, Table};

const CEILING: u64 = crate::layout::OBJECT_CEILING as u64;

/// The first bytes read of an object for its table. An object names its table's length nowhere,
/// so the read guesses, then doubles. This holds the table of ten seconds of 30 fps video, about
/// nine bytes a frame, in one round trip, five times a producer's default object.
const TABLE_READ: u64 = 4096;

/// What a [`Shared`] cache entry holds, each evicted on its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Key {
	/// The table of the object at a path.
	Table(Path),
	/// The payloads, back to back, that the object at a path holds of one group.
	Group(Path, u64),
}

#[derive(Clone)]
pub(super) enum Cached {
	Table(Arc<Table>),
	Group(Bytes),
}

/// Weighs an entry by the memory it takes.
#[derive(Clone)]
pub(super) struct Weight;

impl quick_cache::Weighter<Key, Cached> for Weight {
	fn weight(&self, _key: &Key, cached: &Cached) -> u64 {
		match cached {
			Cached::Table(table) => table.weight(),
			Cached::Group(payload) => weight(payload.len() as u64),
		}
	}
}

/// What a group's payload of `size` bytes weighs.
fn weight(size: u64) -> u64 {
	size.saturating_add(64)
}

/// Why a read of an object the store lists failed.
#[derive(Debug)]
pub(crate) enum Fault {
	/// The store didn't deliver it, and may once asked again.
	Store(Error),
	/// What it delivered is no object of the layout, however often it is read.
	Malformed(Error),
}

impl From<object_store::Error> for Fault {
	fn from(err: object_store::Error) -> Self {
		Self::Store(err.into())
	}
}

impl From<Fault> for Error {
	fn from(fault: Fault) -> Self {
		match fault {
			Fault::Store(err) | Fault::Malformed(err) => err,
		}
	}
}

impl std::fmt::Display for Fault {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Store(err) | Self::Malformed(err) => err.fmt(f),
		}
	}
}

/// What a read of an indexed object comes to: `None` once it is gone.
type Read<T> = std::result::Result<Option<T>, Fault>;

/// One stored frame, with its payload unless it is for a reader of headers alone.
#[derive(Clone)]
pub(super) struct Frame {
	pub timestamp: Option<u64>,
	pub size: u64,
	pub payload: Option<Bytes>,
}

/// An object as far as it was read.
#[derive(Clone)]
pub(super) struct Object {
	pub start: Start,
	path: Path,
	pub table: Arc<Table>,
	/// Payloads read, by entry position.
	payloads: BTreeMap<usize, Bytes>,
}

impl Object {
	/// Whether the payloads of the entry at `position` were read, or there are none to read.
	pub fn holds(&self, position: usize) -> bool {
		self.payloads.contains_key(&position) || self.table.entries[position].payload.is_empty()
	}

	/// The frames of the entry at `position`, with the payloads [`read`] fetched if `payload`,
	/// which takes that it [`holds`](Self::holds) them.
	pub fn frames(&self, position: usize, payload: bool) -> impl Iterator<Item = Frame> + '_ {
		let mut payload = payload.then(|| self.payloads.get(&position).cloned().unwrap_or_default());
		self.table.entries[position].frames.iter().map(move |header| Frame {
			timestamp: header.timestamp,
			size: header.size,
			payload: payload.as_mut().map(|payload| payload.split_to(header.size as usize)),
		})
	}

	/// This object with no payload but that of the entry at `position`, if it was read.
	pub fn only(&self, position: usize) -> Self {
		let payload = self.payloads.get(&position).cloned();
		Self {
			start: self.start,
			path: self.path.clone(),
			table: self.table.clone(),
			payloads: payload.map(|payload| (position, payload)).into_iter().collect(),
		}
	}

	/// Drop the entries of the groups numbered `below` and later.
	pub fn truncate(&mut self, below: u64) {
		let kept = self.table.entries.partition_point(|entry| entry.sequence < below);
		if kept < self.table.entries.len() {
			Arc::make_mut(&mut self.table).entries.truncate(kept);
			self.payloads.split_off(&kept);
		}
	}

	/// An object read with every payload.
	#[cfg(test)]
	pub fn whole(object: &crate::layout::Object, version: u64, timed: bool) -> Self {
		let bytes = object.encode(version, timed).unwrap();
		let table = Table::decode(&bytes, bytes.len() as u64, timed).unwrap().unwrap();
		let start = table.start().unwrap();
		Self {
			start: (start.group, start.frame),
			path: Path::default(),
			payloads: split(&table, 0..table.entries.len(), bytes, 0),
			table: Arc::new(table),
		}
	}
}

/// The payloads of the entries `positions` from `bytes`, the object's from offset `at` on. Each is
/// its own allocation once there are several, so one kept alone pins none of the others.
fn split(table: &Table, positions: ops::Range<usize>, bytes: Bytes, at: u64) -> BTreeMap<usize, Bytes> {
	let alone = positions.len() == 1;
	positions
		.map(|position| {
			let payload = &table.entries[position].payload;
			let payload = bytes.slice((payload.start - at) as usize..(payload.end - at) as usize);
			let payload = match alone {
				true => payload,
				false => Bytes::copy_from_slice(&payload),
			};
			(position, payload)
		})
		.collect()
}

/// The table of the object at `path`, which is at most `limit` bytes, and the object's first bytes
/// it was decoded from: all of them if `whole`, or a prefix never longer than [`CEILING`].
pub(crate) async fn table<S: ObjectStore>(
	store: &S,
	path: &Path,
	timed: bool,
	whole: bool,
	limit: u64,
) -> std::result::Result<(Table, BytesMut), Fault> {
	let mut held = BytesMut::new();
	let mut next = TABLE_READ;
	loop {
		let from = held.len() as u64;
		let to = from.saturating_add(next).min(CEILING);
		if from == to {
			return Err(Fault::Malformed(Error::Table));
		}
		let options = GetOptions {
			range: (!whole).then_some(GetRange::Bounded(from..to)),
			..Default::default()
		};
		let got = store.get_opts(path, options).await?;
		let size = got.meta.size;
		if size > limit || got.range.end > CEILING {
			return Err(Fault::Malformed(Error::Table));
		}
		held.extend_from_slice(&got.bytes().await?);
		match Table::decode(&held, size, timed).map_err(Fault::Malformed)? {
			Some(table) => return Ok((table, held)),
			// The store cut the object short of the size it states.
			None if held.len() as u64 == from => return Err(Fault::Store(Error::Table)),
			None => next = held.len() as u64,
		}
	}
}

/// The table of the object at `path`, from the cache or a ranged GET, checked against the key it is
/// listed under. `whole` says the caller goes on to every payload, so a miss reads them with it.
/// `None` once the object is gone.
pub(super) async fn open<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	path: &Path,
	start: Start,
	timed: bool,
	whole: bool,
) -> Read<Object> {
	if shared.is_pruned(index, start) {
		return Ok(None);
	}
	let read = open_indexed(shared, path, start, timed, whole).await;
	settle(shared, index, path, start, read).await
}

// Reads await their GETs in place: a future passed down by value is stored, and copied, twice by
// each layer it goes through.
async fn open_indexed<S: ObjectStore>(
	shared: &Shared<S>,
	path: &Path,
	start: Start,
	timed: bool,
	whole: bool,
) -> std::result::Result<Object, Fault> {
	let missing = match shared.cache.get_value_or_guard_async(&Key::Table(path.clone())).await {
		Ok(Cached::Table(table)) => {
			return Ok(Object {
				start,
				path: path.clone(),
				table,
				payloads: BTreeMap::new(),
			});
		}
		Ok(Cached::Group(_)) => unreachable!("a table's key holds a table"),
		Err(missing) => missing,
	};
	let (table, held) = table(shared.store.inner(), path, timed, whole, CEILING).await?;
	let found = table.start().map_err(Fault::Malformed)?;
	if (found.group, found.frame) != start {
		return Err(Fault::Malformed(Error::Path(path.to_string())));
	}
	// Payloads that came along, as a small object's do, need no GET of their own.
	let along = table
		.entries
		.partition_point(|entry| entry.payload.end <= held.len() as u64);
	let payloads = split(&table, 0..along, held.freeze(), 0);
	for (&position, payload) in &payloads {
		shared.keep(path, table.entries[position].sequence, payload);
	}
	let table = Arc::new(table);
	let _ = missing.insert(Cached::Table(table.clone()));
	Ok(Object {
		start,
		path: path.clone(),
		table,
		payloads,
	})
}

/// Take into `object` the payloads the cache holds of its groups from `from` on, without a GET.
pub(super) fn cached<S>(shared: &Shared<S>, object: &mut Object, from: u64) {
	let table = object.table.clone();
	let first = table.entries.partition_point(|entry| entry.sequence < from);
	for (position, entry) in table.entries.iter().enumerate().skip(first) {
		if !object.holds(position)
			&& let Some(Cached::Group(payload)) = shared.cache.get(&Key::Group(object.path.clone(), entry.sequence))
		{
			object.payloads.insert(position, payload);
		}
	}
}

/// Fetch into `object` the payloads of the entries `wanted`, from the cache or GETs of just the
/// bytes missing. A GET goes on for the cache through the neighbouring groups `near` says are read
/// too. `None` once the object is gone.
pub(super) async fn read<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	mut object: Object,
	wanted: ops::Range<usize>,
	near: impl Fn(u64) -> bool,
) -> Read<Object> {
	let start = object.start;
	if shared.is_pruned(index, start) {
		return Ok(None);
	}
	let read = read_indexed(shared, &mut object, wanted, near).await;
	let read = settle(shared, index, &object.path, start, read).await?;
	Ok(read.map(|()| object))
}

/// [`read`] the payload of the entry at `position` for a reader that already took its group, which
/// may finish it past the retention window. `None` once the store no longer holds the object.
pub(super) async fn read_taken<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	mut object: Object,
	position: usize,
) -> Read<Object> {
	match read_indexed(shared, &mut object, position..position + 1, |_| false).await {
		Ok(()) => Ok(Some(object)),
		Err(err) => settle(shared, index, &object.path, object.start, Err(err)).await,
	}
}

async fn read_indexed<S: ObjectStore>(
	shared: &Shared<S>,
	object: &mut Object,
	wanted: ops::Range<usize>,
	near: impl Fn(u64) -> bool,
) -> std::result::Result<(), Fault> {
	let table = object.table.clone();
	let entries = &table.entries;
	for position in wanted.clone() {
		if object.payloads.contains_key(&position) {
			continue;
		}
		let entry = &entries[position];
		if entry.payload.is_empty() {
			object.payloads.insert(position, Bytes::new());
			continue;
		}
		let key = |sequence| Key::Group(object.path.clone(), sequence);
		let missing = match shared.cache.get_value_or_guard_async(&key(entry.sequence)).await {
			Ok(Cached::Group(payload)) => {
				object.payloads.insert(position, payload);
				continue;
			}
			Ok(Cached::Table(_)) => unreachable!("a group's key holds its payload"),
			Err(missing) => missing,
		};
		// Only the cache keeps what is read ahead, so leave out what it can't hold.
		let room = shared.cache.shard_capacity();
		let absent = |position: &usize| {
			let (sequence, payload) = (entries[*position].sequence, &entries[*position].payload);
			!object.payloads.contains_key(position)
				&& (wanted.contains(position) || weight(payload.end - payload.start) <= room)
				&& near(sequence)
				&& shared.cache.peek(&key(sequence)).is_none()
		};
		let low = (0..position).rev().take_while(absent).last();
		let high = (position + 1..entries.len()).take_while(absent).last();
		let run = low.unwrap_or(position)..high.unwrap_or(position) + 1;
		let bytes = entries[run.start].payload.start..entries[run.end - 1].payload.end;
		let got = shared.store.inner().get_range(&object.path, bytes.clone()).await?;
		if got.len() as u64 != bytes.end - bytes.start {
			return Err(Fault::Store(Error::Table));
		}
		let mut fetched = split(&table, run, got, bytes.start);
		for (&other, payload) in fetched.iter().filter(|(other, _)| **other != position) {
			shared.keep(&object.path, entries[other].sequence, payload);
		}
		let _ = missing.insert(Cached::Group(fetched[&position].clone()));
		// Held here too, since the cache may refuse them.
		fetched.retain(|position, _| wanted.contains(position));
		object.payloads.append(&mut fetched);
	}
	Ok(())
}

/// The frames `wanted` of the entry at `position`, by their place in it, for a reader that takes no
/// more of the group: from its payload if that was read or cached, else a GET of just their bytes,
/// which the cache leaves out since it holds only whole payloads. `None` once the object is gone.
pub(super) async fn read_frames<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	object: &Object,
	position: usize,
	wanted: ops::Range<usize>,
) -> Read<Vec<Frame>> {
	if shared.is_pruned(index, object.start) {
		return Ok(None);
	}
	let read = read_frames_indexed(shared, object, position, wanted).await;
	settle(shared, index, &object.path, object.start, read).await
}

async fn read_frames_indexed<S: ObjectStore>(
	shared: &Shared<S>,
	object: &Object,
	position: usize,
	wanted: ops::Range<usize>,
) -> std::result::Result<Vec<Frame>, Fault> {
	let entry = &object.table.entries[position];
	let size = |headers: &[Header]| headers.iter().map(|header| header.size).sum::<u64>();
	let from = size(&entry.frames[..wanted.start]);
	let headers = &entry.frames[wanted];
	let bytes = from..from + size(headers);
	let held = object.payloads.get(&position).cloned().or_else(|| {
		match shared.cache.get(&Key::Group(object.path.clone(), entry.sequence)) {
			Some(Cached::Group(payload)) => Some(payload),
			_ => None,
		}
	});
	let mut payload = match held {
		Some(payload) => payload.slice(bytes.start as usize..bytes.end as usize),
		None if bytes.is_empty() => Bytes::new(),
		None => {
			let stored = entry.payload.start + bytes.start..entry.payload.start + bytes.end;
			let got = shared.store.inner().get_range(&object.path, stored).await?;
			if got.len() as u64 != bytes.end - bytes.start {
				return Err(Fault::Store(Error::Table));
			}
			got
		}
	};
	Ok(headers
		.iter()
		.map(|header| Frame {
			timestamp: header.timestamp,
			size: header.size,
			payload: Some(payload.split_to(header.size as usize)),
		})
		.collect())
}

/// What `read`, of the indexed object starting at `start`, comes to: `None` once retention took
/// the object. Only a confirming listing turns an unavailable object into a retention gap.
async fn settle<S: ObjectStore, T>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	path: &Path,
	start: Start,
	read: std::result::Result<T, Fault>,
) -> Read<T> {
	let err = match read {
		Ok(read) => {
			// A fill can wait for storage across the cutoff, or race another fill's pruning.
			if shared.retention.is_some() {
				let mut index = index.lock().unwrap();
				shared.expire(&mut index);
				if !index.contains(start) {
					shared.evict(path);
					return Ok(None);
				}
			}
			return Ok(Some(read));
		}
		Err(err) => err,
	};
	match index::pruned(shared.store.inner(), index, start).await {
		Ok(true) => Ok(None),
		Ok(false) => {
			tracing::warn!(%path, %err, "archived object is unavailable");
			Err(err)
		}
		Err(list) => {
			tracing::warn!(%path, %err, %list, "archived object is unavailable to read or list");
			Err(err)
		}
	}
}

impl<S> Shared<S> {
	/// Whether retention took the object starting at `start` since it was listed.
	fn is_pruned(&self, index: &Mutex<Index>, start: Start) -> bool {
		self.retention.is_some() && !index.lock().unwrap().contains(start)
	}

	fn keep(&self, path: &Path, sequence: u64, payload: &Bytes) {
		self.cache
			.insert(Key::Group(path.clone(), sequence), Cached::Group(payload.clone()));
	}

	/// Drop what the cache holds of the object at `path`.
	fn evict(&self, path: &Path) {
		if let Some((_, Cached::Table(table))) = self.cache.remove(&Key::Table(path.clone())) {
			for entry in &table.entries {
				self.cache.remove(&Key::Group(path.clone(), entry.sequence));
			}
		}
	}

	pub(super) fn expire(&self, index: &mut Index) {
		index.expire(|path| self.evict(path));
	}
}
