//! A durable track: frames stored on an object store before they are published, so the store,
//! not the publisher, is the record.
//!
//! SPIKE: throwaway prototype, never merged.
//!
//! A [`Writer`] owns one track. Every [`Writer::write`] stores its frames as one object, keyed by
//! the sequence of its first frame, with a create-only conditional PUT, and publishes them only
//! once that PUT succeeds. Sequences are dense, so exactly one key names each position: a second
//! writer appending at the same position collides with the first and is told it is
//! [`Error::Fenced`]. No lease or lock is held anywhere; the store's conditional write is the
//! fence.
//! It holds only while the key exists: [`Writer::compact`] deletes keys, so a writer stalled
//! across a compaction recreates one and is acknowledged, and recovery skips its write.
//!
//! A keyframe opens a group whose start is its sequence, and the frames after it follow in that
//! group, so a frame's sequence is its group's start plus its index. A restarted writer recovers
//! the newest keyframe and every frame after it, and publishes that group again under the same
//! start, the same content a reader may already hold. [`Writer::compact`] deletes every object
//! before the newest keyframe; a reader that fell behind it receives the next group, which opens
//! with a keyframe, instead of deltas against state that is gone.
//!
//! # Layout
//!
//! - `<prefix>/<seq>`: 19 zero-padded decimal digits, the sequence of the object's first frame.
//!
//! ```text
//! Object {
//!   Version (i) = 1,
//!   Count (i),            // at least 1
//!   Entry {
//!     Flags (i),          // bit 0: keyframe
//!     Length (i),
//!   } ...,
//!   Payload (..),         // every frame's bytes, in entry order
//! }
//! ```

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures::TryStreamExt;
use moq_net::{Timestamp, group, track, varint};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutPayload};

use crate::{Error, ID_WIDTH, Result, Store};

/// The log object format version, the only one read.
pub const VERSION: u64 = 1;

/// One frame of a durable track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
	/// Whether it opens a new group: a full snapshot rather than a change to the one before.
	pub keyframe: bool,
	/// The frame's bytes.
	pub payload: Bytes,
}

/// What a log holds from its newest keyframe on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovered {
	/// The sequence the next frame takes.
	pub next: u64,
	/// The newest keyframe's sequence and every frame from it on, or `None` for an empty log.
	pub group: Option<(u64, Vec<Bytes>)>,
}

/// The object-store half: dense, fenced, keyframe-aware appends.
#[derive(Clone, Debug)]
pub struct Log<S> {
	store: Store<S>,
}

impl<S: ObjectStore> Log<S> {
	/// A log under `store`'s prefix.
	pub fn new(store: Store<S>) -> Self {
		Self { store }
	}

	/// The underlying store.
	pub fn store(&self) -> &Store<S> {
		&self.store
	}

	/// Every stored object's first sequence and key, oldest first.
	async fn list(&self) -> Result<Vec<(u64, Path)>> {
		let prefix = self.store.prefix();
		let mut keys = Vec::new();
		let mut listing = self.store.inner().list(Some(prefix));
		while let Some(meta) = listing.try_next().await? {
			let name = meta
				.location
				.filename()
				.ok_or_else(|| Error::Path(meta.location.to_string()))?;
			keys.push((parse_seq(name)?, meta.location));
		}
		keys.sort();
		Ok(keys)
	}

	/// The newest keyframe and every frame after it: one LIST, then a GET per object back to the
	/// newest one holding a keyframe.
	///
	/// A log whose oldest object holds no keyframe has lost its start, which is refused.
	pub async fn recover(&self) -> Result<Recovered> {
		let keys = self.list().await?;
		if keys.is_empty() {
			return Ok(Recovered::default());
		}

		let mut objects: Vec<(u64, Vec<Frame>)> = Vec::new();
		let mut next = None;
		for (seq, path) in keys.iter().rev() {
			let bytes = self.store.inner().get(path).await?.bytes().await?;
			let frames = decode(bytes)?;
			if next.is_none() {
				next = Some(seq.checked_add(frames.len() as u64).ok_or(Error::Overflow)?);
			}
			let keyframe = frames.iter().rposition(|frame| frame.keyframe);
			objects.push((*seq, frames));
			if let Some(index) = keyframe {
				let (seq, frames) = objects.pop().expect("just pushed");
				let start = seq + index as u64;
				let mut group: Vec<Bytes> = frames.into_iter().skip(index).map(|frame| frame.payload).collect();
				for (_, frames) in objects.into_iter().rev() {
					group.extend(frames.into_iter().map(|frame| frame.payload));
				}
				return Ok(Recovered {
					next: next.expect("set on the first object"),
					group: Some((start, group)),
				});
			}
		}
		Err(Error::NoKeyframe)
	}

	/// Store `frames` as one object at `seq` with a create-only PUT, returning the sequence after
	/// them.
	///
	/// An existing object with the same bytes is this write retried after a lost response, and
	/// succeeds; any other is another writer's, and is [`Error::Fenced`].
	pub async fn append(&self, seq: u64, frames: &[Frame]) -> Result<u64> {
		if frames.is_empty() {
			return Err(Error::Empty);
		}
		let next = seq.checked_add(frames.len() as u64).ok_or(Error::Overflow)?;
		let path = self.key(seq)?;
		let bytes = encode(frames)?;
		match self
			.store
			.inner()
			.put_opts(&path, PutPayload::from(bytes.clone()), PutMode::Create.into())
			.await
		{
			Ok(_) => Ok(next),
			Err(object_store::Error::AlreadyExists { .. }) => {
				let existing = self.store.inner().get(&path).await?.bytes().await?;
				match existing == bytes {
					true => Ok(next),
					false => Err(Error::Fenced(seq)),
				}
			}
			Err(err) => Err(err.into()),
		}
	}

	/// Delete every object that ends before `keyframe`, the sequence of a stored keyframe, oldest
	/// first so a concurrent listing still starts at a keyframe. Returns how many it deleted.
	pub async fn compact(&self, keyframe: u64) -> Result<usize> {
		let keys = self.list().await?;
		let mut deleted = 0;
		for window in keys.windows(2) {
			let ((_, path), (next_seq, _)) = (&window[0], &window[1]);
			if *next_seq > keyframe {
				break;
			}
			self.store.inner().delete(path).await?;
			deleted += 1;
		}
		Ok(deleted)
	}

	fn key(&self, seq: u64) -> Result<Path> {
		crate::path::push(self.store.prefix(), &format!("{:0width$}", seq, width = ID_WIDTH))
	}
}

/// One track's single writer: stores each write, then publishes it.
pub struct Writer<S> {
	log: Log<S>,
	track: track::Producer,
	group: Option<group::Producer>,
	next: u64,
	/// The newest stored keyframe, which compaction keeps.
	keyframe: Option<u64>,
}

impl<S: ObjectStore> Writer<S> {
	/// Recover `log` and publish its newest group on `track`, which must be untimed.
	pub async fn open(log: Log<S>, track: track::Producer) -> Result<(Self, Recovered)> {
		let recovered = log.recover().await?;
		let mut writer = Self {
			log,
			track,
			group: None,
			next: recovered.next,
			keyframe: None,
		};
		if let Some((start, frames)) = &recovered.group {
			writer.keyframe = Some(*start);
			let mut group = writer.track.append_group(Timestamp::unscaled(*start))?;
			for payload in frames {
				group.write_frame(Timestamp::unscaled(*start), payload.clone())?;
			}
			writer.group = Some(group);
		}
		Ok((writer, recovered))
	}

	/// The sequence the next frame takes.
	pub fn next(&self) -> u64 {
		self.next
	}

	/// Store `frames`, then publish them, returning the first one's sequence.
	///
	/// Fenced by another writer, the track is aborted so its readers move to the new writer, and
	/// this writer is done.
	pub async fn write(&mut self, frames: Vec<Frame>) -> Result<u64> {
		if self.group.is_none() && !frames.first().is_some_and(|frame| frame.keyframe) {
			return Err(Error::NoKeyframe);
		}
		let seq = self.next;
		match self.log.append(seq, &frames).await {
			Ok(next) => self.next = next,
			Err(err) => {
				let _ = self.track.clone().abort(moq_net::Error::Cancel);
				return Err(err);
			}
		}
		for (index, frame) in frames.into_iter().enumerate() {
			let at = seq + index as u64;
			if frame.keyframe {
				let group = self.track.append_group(Timestamp::unscaled(at))?;
				if let Some(previous) = self.group.replace(group) {
					previous.finish()?;
				}
				self.keyframe = Some(at);
			}
			let group = self.group.as_mut().expect("a keyframe opened it");
			let start = group.start;
			group.write_frame(Timestamp::unscaled(start), frame.payload)?;
		}
		Ok(seq)
	}

	/// Delete every object before the newest keyframe.
	pub async fn compact(&self) -> Result<usize> {
		match self.keyframe {
			Some(keyframe) => self.log.compact(keyframe).await,
			None => Ok(0),
		}
	}
}

fn parse_seq(name: &str) -> Result<u64> {
	if name.len() != ID_WIDTH || !name.bytes().all(|b| b.is_ascii_digit()) {
		return Err(Error::Path(name.to_string()));
	}
	name.parse().map_err(|_| Error::Path(name.to_string()))
}

fn encode(frames: &[Frame]) -> Result<Bytes> {
	let mut buf = BytesMut::new();
	let put = |value: u64, buf: &mut BytesMut| varint::encode_quic(value, buf).map_err(|_| Error::Overflow);
	put(VERSION, &mut buf)?;
	put(frames.len() as u64, &mut buf)?;
	for frame in frames {
		put(frame.keyframe as u64, &mut buf)?;
		put(frame.payload.len() as u64, &mut buf)?;
	}
	for frame in frames {
		buf.put_slice(&frame.payload);
	}
	Ok(buf.freeze())
}

fn decode(mut bytes: Bytes) -> Result<Vec<Frame>> {
	let get = |bytes: &mut Bytes| varint::decode_quic(bytes).map_err(|_| Error::Table);
	let version = get(&mut bytes)?;
	if version != VERSION {
		return Err(Error::Version(version));
	}
	let count = get(&mut bytes)?;
	if count == 0 || count > bytes.remaining() as u64 {
		return Err(Error::Table);
	}
	let mut entries = Vec::with_capacity(count as usize);
	for _ in 0..count {
		let flags = get(&mut bytes)?;
		let length = get(&mut bytes)?;
		if flags > 1 {
			return Err(Error::Table);
		}
		entries.push((flags == 1, length));
	}
	let mut frames = Vec::with_capacity(entries.len());
	for (keyframe, length) in entries {
		if length > bytes.remaining() as u64 {
			return Err(Error::Table);
		}
		frames.push(Frame {
			keyframe,
			payload: bytes.split_to(length as usize),
		});
	}
	if bytes.has_remaining() {
		return Err(Error::Table);
	}
	Ok(frames)
}

#[cfg(test)]
mod tests;
