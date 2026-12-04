//! A group is a stream of frames, split into a [Producer] and [Consumer] handle.
//!
//! A [Producer] writes an ordered stream of frames.
//! Frames can be written all at once ([Producer::write_frame]), or in chunks
//! ([Producer::create_frame]).
//!
//! A [Consumer] reads an ordered stream of frames.
//! The reader can be cloned, in which case each reader receives a copy of each frame. (fanout)
//!
//! Frames are numbered from 0 in write order. A group can be short at its front or its
//! back but never in the middle: `Producer::start_at` starts it later, so a handle can
//! carry the tail of a group whose leading frames came from somewhere else, and
//! [Producer::finish] ends it wherever writing stopped. [Consumer::with_range] bounds a reader to a sub-range the same way [`track::Subscriber`]
//! bounds group keys.
//!
//! A group has no size cap. Each copy holds at most its newest 32 MiB, less
//! under the cache pool's memory pressure, and sheds whole frames from its front to stay
//! there. A reader that reaches a shed frame rides a flight when the track has a
//! [`track::Requests`] handler: a separate copy from that frame, paced by its fastest
//! reader, which it leaves for the copy ahead once that holds its frame within reach.
//! Otherwise reading a shed frame is `Error::Stream(StreamError::Evicted)`.
//!
//! The stream is closed with [Error] when all writers or readers are dropped.
use super::flate;
use super::idle::Idle;
use super::pace::Pace;
use super::resume::Cause;
mod content;
use crate::cache;
use crate::frame::{self, Cached, FrameBuf, Payload};
use crate::{Timescale, stats, track, util::SendCell};
use bytes::Bytes;
#[cfg(all(feature = "async", any(test, feature = "fuzz")))]
pub(crate) use content::StorageBench;
pub(super) use content::{Content, Contents, Key as ContentKey};
use content::{Input, Spec};
use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::ops::RangeBounds;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Poll, ready};

use crate::{Error, Result, StreamError, Timestamp};

/// Maximum size of a group copy's live tail, and of one frame.
///
/// A group has no size cap: a write that takes the frames held past this sheds whole
/// frames from the copy's front until it fits, and a compressed group's inflated copy
/// sheds the same way. A reader that reaches a shed frame rides a flight, or gets
/// `Error::Stream(StreamError::Evicted)` when nothing serves one (see the module docs). A larger declared
/// frame size is [`Error::FrameTooLarge`] before allocating.
pub(crate) const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024; // 32 MB

/// How far behind a copy's fastest reader a reader may board it: half the live tail, less
/// the most one shed frees at once, since the other half may be all ahead of that reader.
pub(super) const ADMIT: u64 = super::pace::AHEAD - kio::log::Writer::<Entry>::SEGMENT_HEAP as u64;

/// Heap one cached group costs beyond its frame payloads, excluding the track-side
/// bookkeeping in [`track::CACHE_OVERHEAD`].
///
/// A group is one kio channel (allocated whether or not anything ever parks on it), the
/// `Arc<Alive>` its writer and observers share, and its frame log with the first segment
/// of slots the first frame allocates; each later segment is charged as it is allocated.
/// Half of [`cache::ENTRY_OVERHEAD`]; see it for why this is derived rather than measured.
pub(super) const CACHE_OVERHEAD: u64 = (kio::Producer::<GroupState>::HEAP
	// `Alive` behind an `Arc`'s two reference counts, which it is pointer-aligned to sit
	// straight after.
	+ 2 * size_of::<usize>()
	+ size_of::<Alive>()
	// The `Pace` its writer and readers share, behind its own `Arc`.
	+ 2 * size_of::<usize>()
	+ size_of::<Pace>()
	+ kio::log::Writer::<Entry>::HEAP) as u64;

/// A group's identity: where it starts, in its track's timescale.
///
/// A group's start is its key on the track: starts strictly increase along a track, so no
/// two groups share one, and a later group never starts earlier. A group a local producer
/// writes starts at its first frame's timestamp; one received over a wire that numbers
/// groups starts at that wire's group ID, verbatim. On a scale-less track (no
/// [`track::Info::timescale`]) a start is a bare number in no known unit.
#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub struct Info {
	/// Where the group starts, in its track's timescale.
	pub start: u64,
}

impl Info {
	/// Create a producer for this group on a millisecond track.
	///
	/// Test-only: real groups are created via [`track::Producer`], which
	/// supplies the parent track's [`track::Info`].
	#[cfg(test)]
	pub(crate) fn produce(self) -> Producer {
		Producer::new(
			self,
			track::Info::default().with_timescale(Timescale::MILLI),
			Default::default(),
		)
	}

	/// Create a producer for this group on an untimed track. Test-only, like [`Self::produce`].
	#[cfg(test)]
	pub(super) fn produce_untimed(self) -> Producer {
		Producer::new(self, track::Info::default(), Default::default())
	}
}

impl From<usize> for Info {
	fn from(start: usize) -> Self {
		Self { start: start as u64 }
	}
}

impl From<u64> for Info {
	fn from(start: u64) -> Self {
		Self { start }
	}
}

impl From<u32> for Info {
	fn from(start: u32) -> Self {
		Self { start: start as u64 }
	}
}

impl From<u16> for Info {
	fn from(start: u16) -> Self {
		Self { start: start as u64 }
	}
}

/// The in-flight (tail) frame being written. At most one exists at a time, since a
/// group is a single ordered stream.
pub(super) struct Partial {
	timestamp: Timestamp,
	fields: Option<Arc<super::object::Fields>>,
	buf: FrameBuf,
	// How much of `buf` has been charged to the cache so far.
	charged: u64,
	// A received DEFLATE slice's inflated size, on a compressed group.
	inflated: Option<u64>,
	// Plain bytes a local producer streams into a compressed group: compressed when the
	// frame commits, so no payload reader sees them, and uncharged until then.
	scratch: bool,
}

/// What [`Producer::write_stored`] writes as one whole frame.
enum Stored {
	/// A payload frame's bytes.
	Payload(Bytes),
	/// A metadata copy's frame header: its declared plain size, and the object fields it
	/// arrived with.
	Header {
		size: u64,
		fields: Option<Arc<super::object::Fields>>,
	},
}

/// A completed frame as a group stores it, with what egress needs beside it.
pub(super) struct Entry {
	owner: Mutex<Option<frame::Shared>>,
	frame: Cached,
	// The IETF object fields it arrived with, for a relay to forward.
	fields: Option<Arc<super::object::Fields>>,
	// A compressed group's inflated size of the stored slice, or a metadata copy's declared
	// frame size beside its empty payload; zero on a plain group.
	inflated: u64,
	// Where the frame ends on its copy's [`Pace`] scale, set as it enters the log.
	end: u64,
}

impl Clone for Entry {
	fn clone(&self) -> Self {
		Self {
			owner: Mutex::new(self.owner.lock().unwrap_or_else(PoisonError::into_inner).clone()),
			frame: self.frame.clone(),
			fields: self.fields.clone(),
			inflated: self.inflated,
			end: self.end,
		}
	}
}

impl Entry {
	/// Where the frame sits on its copy's [`Pace`] scale: its payload, metadata, and slot,
	/// as the live tail charges it, so a paced writer of tiny frames is bounded too.
	fn cost(&self) -> u64 {
		let metadata = self.fields.as_ref().map_or(0, |fields| fields.heap());
		self.frame.payload.len() as u64 + metadata + size_of::<Entry>() as u64
	}

	/// A frame without object fields.
	fn plain(frame: Cached, inflated: u64) -> Self {
		Self {
			owner: Mutex::new(None),
			frame,
			fields: None,
			inflated,
			end: 0,
		}
	}

	/// The header and whole payload a reader gets: on a `sized` group (compressed, or a
	/// metadata copy), the stored slice with its declared plain size.
	fn read(&self, sized: bool) -> (frame::Header, frame::Source) {
		let info = frame::Info {
			size: self.frame.payload.len() as u64,
			timestamp: self.frame.timestamp,
		};
		let header = frame::Header {
			info,
			fields: self.fields.clone(),
			inflated: sized.then_some(self.inflated),
		};
		(header, frame::Source::Complete(self.frame.payload.clone()))
	}
}

/// The frames carried by one transport copy; `end` is exclusive, not the group's end.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Bounds {
	pub start: u64,
	pub end: Option<u64>,
}

/// Shared group state. Model-visible so [`frame`] handles can observe its outcome
/// while streaming a partial frame.
#[derive(Default)]
pub(super) struct GroupState {
	content: Option<Arc<Content>>,
	// Completed frames, each a contiguous payload, from where this copy started (see
	// [`Producer::start_at`]). Its end is one past the last frame fully written. Cursors
	// read it without this state's lock. A compressed group stores DEFLATE slices here.
	log: kio::log::Writer<Entry>,
	// Frames adopted from below the log's first, up to it (see [`Handle::adopt_head`]).
	// Shedding pops them first, so they start at `offset` until the group sheds.
	front: VecDeque<Entry>,
	// IETF relay state, boxed so a group that never carries any pays one pointer.
	relay: Option<Box<Relay>>,
	// Compressed-track state, boxed so a plain group pays one pointer.
	flate: Option<Box<Flate>>,
	// Whether this is a metadata copy: each frame its header alone, an empty payload with
	// its declared size beside it (see [`Producer::write_header`]).
	meta: bool,

	// The single in-flight frame, if one is open.
	pub(super) partial: Option<Partial>,

	// Index of the first frame this handle holds: any the group deliberately started
	// past (see [`Producer::start_at`]). The frames are not here: reading below it
	// fetches them (see [`Consumer::fetches_from`]) or is [`Error::Lagged`]. Frames shed from the front since sit between it and
	// [`Self::held`], and reading them is `Error::Stream(StreamError::Evicted)`.
	pub(super) offset: usize,

	// The index the next frame written will get. Tracked separately from `frames` so it
	// survives the cache being released: a route taking the track over needs to know where
	// production stopped, and an abort is exactly when it asks.
	next_index: usize,

	// Exclusive cap on `next_index`, set when the track ends inside this group: a write
	// past the track's end is refused rather than served as content that does not exist.
	limit: Option<usize>,
	// A transport stopped this copy here; FIN does not declare the original group complete.
	range_end: Option<usize>,

	// The total size (in bytes) of all cached frames plus what the in-flight frame has
	// written so far.
	pub(super) cache: u64,

	// Bills payload and frame-slot growth to the track's shared cache pool, so its bytes count
	// against the byte budget tracks evict toward.
	charge: cache::Charge,

	// Where the group sits in presentation time, settled by its first frame. Kept here
	// rather than read off `frames` so an abort doesn't erase it.
	timeline: Timeline,

	// How the track judged the start against its neighbors' when frame 0 landed.
	origin: Origin,

	// Whether a timed frame 0 must sit at the group's key: a group handed out empty, whose
	// writer stamps frame 0 itself (see [`Producer::keyed`]).
	keyed: bool,

	// How the group ended, if it did. The finished count outlives an abort that frees the
	// cache. Mirrored into `Alive::fall` by the one abort path, `Handle::commit_abort`:
	// anything else ending it would leave track scans reading a group as live.
	pub(super) outcome: Outcome,

	// The readers that could resume this group on another route. A release that is no
	// cache policy moves the frames to them rather than dropping them.
	handoff: Mutex<Weak<Handoff>>,

	// Whether this copy's ingest wrote a frame itself, which it does only after settling the
	// relay state; adopted frames (see [`Handle::adopt_head`]) prove nothing about it.
	wrote: bool,

	// Whether an adopted head (see [`Handle::adopt_head`]) begins at the group's first
	// object, for a wire header that arrives after it.
	adopted: Option<bool>,

	// How far readers got, which each frame entering the log is measured against.
	pace: Arc<Pace>,

	// Set under this lock once a reader first holds the group, after it counts as one, so a
	// writer that reads it before the count sees the reader in one or the other: until then
	// the group is owed to the cursors that admit it (see [`Handle::poll_unowed`]). Atomic only
	// so a read guard sets it without waking every consumer.
	held: AtomicBool,

	// The last frame index whose moq-timestamp Object ID was derived from frame 0, and that ID,
	// so each join's Largest Object resumes the derivation instead of redoing it (see
	// [`Consumer::last_timed_id`]). A frame's ID never changes once derived: frames are
	// immutable and each ID depends only on those before it. A mutex so a read guard fills it.
	#[cfg(feature = "async")]
	timed_last: Mutex<Option<(usize, u64)>>,
}

/// How far a group got toward its end; each step replaces the last.
#[derive(Clone, Debug, Default)]
pub(super) enum Outcome {
	/// Frames may still be written.
	#[default]
	Open,
	/// Finished with this many frames, and where it ends in its track's timescale when its
	/// producer said it is whole: `None` when it finished without an end (see [`Producer::finish`]).
	Finished(usize, Option<u64>),
	/// Finished with this many frames and the end it finished at, then aborted to free its
	/// cache: a reader that took every frame got every frame the group finished with, and one
	/// short of it gets the error.
	Released(usize, Option<u64>, Abort),
	/// Aborted before it finished.
	Aborted(Abort),
}

impl Outcome {
	/// The total number of frames, once finished.
	pub(super) fn frames(&self) -> Option<usize> {
		match self {
			Self::Finished(frames, _) | Self::Released(frames, ..) => Some(*frames),
			Self::Open | Self::Aborted(_) => None,
		}
	}

	/// The error the group was aborted with, before or after it finished.
	pub(super) fn error(&self) -> Option<&Error> {
		match self {
			Self::Released(.., abort) | Self::Aborted(abort) => Some(abort.error()),
			Self::Open | Self::Finished(..) => None,
		}
	}

	/// Whether the pool evicted this copy, so a reader short of its end is owed the frames
	/// it freed, which a flight of the group brings.
	pub(super) fn evicted(&self) -> bool {
		matches!(self, Self::Released(.., Abort::Evicted) | Self::Aborted(Abort::Evicted))
	}
}

/// Why a copy was aborted: recorded where the abort is decided, so a reader never tells the
/// pool's eviction from a failure by the error it reads.
#[derive(Clone, Debug)]
pub(super) enum Abort {
	/// The pool evicted it, read as `Error::Stream(StreamError::Evicted)`.
	Evicted,
	/// The peer reset the stream with this code. A policy code there is the upstream's
	/// cache policy, not this node's, so the copy is abandoned and lends its frames on.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Received(Error),
	/// Anything else: the copy failed, was given up, or aged out.
	Failed(Error),
}

// What a reader of an evicted copy reads, borrowed like any other abort's error.
static EVICTED: Error = Error::Stream(StreamError::Evicted);

impl Abort {
	fn error(&self) -> &Error {
		match self {
			Self::Evicted => &EVICTED,
			Self::Received(err) | Self::Failed(err) => err,
		}
	}
}

impl From<Error> for Abort {
	fn from(err: Error) -> Self {
		Self::Failed(err)
	}
}

/// Whether and why a group was aborted, as track scans read it without taking the group
/// lock: one atomic phase in [`Alive`], so a scan never sees part of an abort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Fall {
	/// Not aborted.
	Live,
	/// Freed by cache policy (`Old`, `Timeout`, `Evicted`), or after it finished: it aged
	/// out of a cache rather than failed.
	Released,
	/// Torn down before it finished: its writer aborted or skipped it, a reader cancelled, or
	/// a copy failed. Like an eviction, it leaves nothing behind on the track.
	Abandoned,
}

impl Fall {
	fn from_u8(phase: u8) -> Self {
		match phase {
			0 => Self::Live,
			1 => Self::Released,
			_ => Self::Abandoned,
		}
	}
}

/// A head [`Handle::take_head`] adopted, still to settle with the track and the cache; see
/// [`Handle::settle_head`].
#[must_use]
pub(super) struct Adopted {
	now: Option<u64>,
	latest: Option<Timestamp>,
	first: bool,
}

/// The frames a copy of a group holds, from where it starts, which a successor copy of
/// the same group on another route adopts below where it starts.
pub(super) struct Head {
	content: Option<Arc<Content>>,
	start: usize,
	// Whether `start` is the group's first object.
	first_object: bool,
	entries: Vec<Entry>,
	// Whether `entries` are a compressed group's stored slices.
	compressed: bool,
	// Whether `entries` are a metadata copy's headers, which no payload copy adopts.
	meta: bool,
}

/// A copy's [`Head`], shared by every reader that could resume its group elsewhere.
///
/// Read from the copy while it holds its frames. Once it fails, its release moves them
/// here instead, so a plain consumer of the failed copy still reads the abort and pins
/// nothing, and the frames go with the last reader holding this. A loan (see
/// [`Self::lent`]) holds a head with no copy behind it.
pub(super) struct Handoff {
	state: Option<kio::ConsumerPassive<GroupState>>,
	salvaged: Mutex<Option<Salvage>>,
}

/// A failed copy's head, billed to its pool while held; see [`cache::Track::hold`].
struct Salvage {
	head: Arc<Head>,
	bill: cache::Bill,
}

impl Handoff {
	/// The copy's head, if it holds any frames, or held them when it failed.
	pub(super) fn head(&self) -> Option<Arc<Head>> {
		// The group's lock first, in `release`'s order: under it the frames are either
		// still in the copy or already moved here, never in neither.
		let state = self.state.as_ref().map(|state| state.read());
		let salvaged = (self.salvaged.lock().unwrap_or_else(PoisonError::into_inner))
			.as_ref()
			.map(|salvage| salvage.head.clone());
		salvaged.or_else(|| state?.head().map(Arc::new))
	}

	/// Hold `head` for a copy of its group still to arrive, which adopts it then, billed to
	/// that copy's pool and reclaimed like a failed copy's head: under capacity pressure, or
	/// once idle. `None` when the pool has no room for it.
	pub(super) fn lent(head: Arc<Head>, cache: &Arc<cache::Track>) -> Option<Arc<Self>> {
		let bill = cache.hold(head.bytes())?;
		let handoff = Arc::new(Self {
			state: None,
			salvaged: Mutex::new(Some(Salvage { head, bill })),
		});
		cache.pool().hold_head(&handoff);
		Some(handoff)
	}

	/// Drop the held head when `reclaim`, or once the pool's idle window passed, returning
	/// whether none is held any more.
	pub(super) fn expire(&self, reclaim: bool) -> bool {
		let mut salvaged = self.salvaged.lock().unwrap_or_else(PoisonError::into_inner);
		if salvaged
			.as_ref()
			.is_some_and(|salvage| reclaim || salvage.bill.expired())
		{
			*salvaged = None;
		}
		salvaged.is_none()
	}
}

impl Head {
	/// How many frames it holds from the group's first, or `None` when it starts later.
	pub(super) fn frames_from_first(&self) -> Option<u64> {
		(self.start == 0 && !self.entries.is_empty()).then_some(self.entries.len() as u64)
	}

	/// Roughly what holding it costs: payloads, fields, and their slots.
	fn bytes(&self) -> u64 {
		let payload: u64 = self.entries.iter().map(|entry| entry.frame.payload.len() as u64).sum();
		let fields: u64 = self
			.entries
			.iter()
			.filter_map(|entry| entry.fields.as_ref())
			.map(|fields| fields.heap())
			.sum();
		self.content.as_ref().map_or(payload, |_| 0) + fields + (self.entries.len() * size_of::<Entry>()) as u64
	}
}

/// What an IETF relay keeps beside a group's frames.
#[derive(Default)]
struct Relay {
	// Known before frames arrive.
	wire: Option<Wire>,
	// The terminal object, learned at the stream tail.
	end_object: Option<Arc<super::object::Fields>>,
	// The newest object ID before the terminal object, which a publisher's Largest names
	// instead of the terminal object it sends past it.
	last_before_end: Option<u64>,
	// Heap charged for this box, its frames' fields, and the terminal object.
	bytes: u64,
}

/// What a compressed group keeps beside its stored DEFLATE slices.
struct Flate {
	// A pending inflater belongs to this delivery even when its Plain is shared.
	release: Option<Arc<Release>>,
	// Compresses a local producer's frames, created by its first write. A received group
	// stores what arrived and never recompresses.
	encoder: Option<flate::Encoder>,
	// The inflated copy every plain reader shares, built on first demand.
	plain: Arc<Plain>,
}

struct Release {
	error: Mutex<Option<Error>>,
	bill: cache::Extra,
}

impl Release {
	fn new(bill: cache::Extra) -> Arc<Self> {
		bill.add(Flate::RELEASE_HEAP);
		Arc::new(Self {
			error: Mutex::default(),
			bill,
		})
	}
}

impl Flate {
	const RELEASE_HEAP: u64 = (2 * size_of::<usize>() + size_of::<Release>()) as u64;

	fn new(plain: Arc<Plain>, bill: cache::Extra) -> Self {
		Self {
			release: Some(Release::new(bill)),
			encoder: None,
			plain,
		}
	}

	/// Compress a locally written frame, returning its stored slice.
	fn deflate(&mut self, payload: &[u8]) -> Bytes {
		let plain = &self.plain;
		let encoder = self.encoder.get_or_insert_with(|| plain.bill.take_encoder());
		encoder.frame(payload)
	}

	/// Park the encoder once no frame follows at `fin`, and drop the decoder if its readers
	/// already inflated every frame.
	fn finish(&mut self, fin: Option<usize>) {
		if let Some(encoder) = self.encoder.take() {
			self.plain.bill.park_encoder(encoder);
		}
		let Some(fin) = fin else {
			return;
		};
		let mut plain = self.plain.lock();
		plain.fin = Some(fin);
		if plain.base + plain.frames.len() == fin {
			self.plain.drop_decoder(&mut plain);
		}
	}

	/// Drop everything but how the group is read, failing a late inflater with `err`.
	fn release(&mut self, err: Error, shared: bool) {
		// Wait for at most the frame currently inflating, just as Plain::release did.
		if let Some(release) = self.release.take() {
			*release.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(err.clone());
		}
		if !shared {
			self.encoder = None;
			self.plain.release(err);
			return;
		}
		if self.encoder.take().is_some() {
			self.plain.bill.sub_state(flate::ENCODER_HEAP);
		}
	}
}

/// A compressed group's inflated copy, shared by its plain readers.
///
/// A reader takes the slices it needs under the group's guard and inflates them under
/// only this lock ([`Inflate`]), so a cold read never holds up the group's writer.
struct Plain {
	// Frames inflated so far, shed or not, so a reader under the group's guard takes only the slices
	// past it without waiting on an inflater.
	len: AtomicUsize,
	// The inflated bytes and the group's codec state, counted toward its eviction size
	// once they exist. Changed only under `state`, or the group's lock for the encoder.
	bill: cache::Extra,
	state: Mutex<PlainState>,
}

#[derive(Default)]
struct PlainState {
	// Inflates the stored slices in order. Dropped once a finished group is fully inflated.
	decoder: Option<flate::Decoder>,
	// Inflated frames, from the group's first not shed, each with the timestamp and fields
	// its slice arrived with, so a reader still gets them once the slice is shed.
	frames: VecDeque<Entry>,
	// The index of the first frame in `frames`: those before it were shed.
	base: usize,
	// What `frames` costs (see [`Plain::cost`]), shed from the front past
	// [`MAX_CACHE_BYTES`].
	bytes: u64,
	// The group's frame count once finished, so the decoder drops after the last frame.
	// Kept here rather than taken with the slices, which may predate the finish.
	fin: Option<usize>,
	// The first failure, sticky: every later frame builds on the one that failed.
	err: Option<Error>,
	// The first frame each inflate job in flight still needs, which no shed passes: the job
	// reads its frames back only after the group's guard is released.
	pins: Vec<usize>,
	// Why the group released its frames, failing a late inflater rather than billing past
	// the release.
	released: Option<Error>,
}

impl PlainState {
	/// The lowest frame an inflate job in flight still needs, or none.
	fn pinned(&self) -> usize {
		self.pins.iter().copied().min().unwrap_or(usize::MAX)
	}
}

impl Plain {
	fn new(bill: cache::Extra) -> Self {
		Self {
			len: AtomicUsize::new(0),
			bill,
			state: Mutex::default(),
		}
	}

	fn lock(&self) -> MutexGuard<'_, PlainState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Drop `state`'s decoder, which no frame needs any more.
	fn drop_decoder(&self, state: &mut PlainState) {
		if state.decoder.take().is_some() {
			self.bill.sub_state(flate::DECODER_HEAP);
		}
	}

	/// Inflated local frame `local`, or why it is not.
	fn get(&self, local: usize) -> Result<Bytes> {
		let state = self.lock();
		if let Some(err) = &state.released {
			return Err(err.clone());
		}
		let Some(at) = local.checked_sub(state.base) else {
			return Err(Error::Stream(StreamError::Evicted));
		};
		match state.frames.get(at) {
			Some(entry) => Ok(entry.frame.payload.contiguous(0)),
			None => Err(state.err.clone().unwrap_or(Error::Dropped)),
		}
	}

	/// Whether inflated frame `local` is held.
	fn holds(&self, local: usize) -> bool {
		let state = self.lock();
		state.released.is_none() && (state.base..state.base + state.frames.len()).contains(&local)
	}

	/// Whether inflated frame `local` was shed, so no plain read can take it again.
	fn shed_past(&self, local: usize) -> bool {
		let state = self.lock();
		state.released.is_none() && local < state.base
	}

	/// Push the inflated frames held in `local..end` into `prefetch`, returning how many.
	fn fill(&self, prefetch: &mut Prefetch, local: usize, end: usize) -> usize {
		let state = self.lock();
		if state.released.is_some() {
			return 0;
		}
		// Shed since the caller checked it held `local`.
		let Some(start) = local
			.checked_sub(state.base)
			.filter(|start| *start < state.frames.len())
		else {
			return 0;
		};
		for entry in state.frames.range(start..).take(end.saturating_sub(local)) {
			prefetch.push(entry, false);
		}
		prefetch.len()
	}

	/// Shed the oldest inflated frames past [`MAX_CACHE_BYTES`], keeping the newest, once
	/// the frames a read asked for were taken out.
	fn trim(&self) {
		let mut state = self.lock();
		while state.bytes > MAX_CACHE_BYTES && state.frames.len() > 1 {
			self.pop(&mut state);
		}
	}

	/// Inflated frame `local` as a ready source, if held.
	fn source(&self, local: usize) -> Option<Source> {
		let state = self.lock();
		let entry = state.frames.get(local.checked_sub(state.base)?)?;
		let (header, source) = entry.read(false);
		Some(Source::Ready(header, source))
	}

	/// What holding an inflated frame costs: its payload, its slot, and its fields.
	fn cost(entry: &Entry) -> u64 {
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		entry.frame.payload.len() as u64 + size_of::<Entry>() as u64 + fields
	}

	/// Shed the oldest inflated frame, returning what it cost.
	fn pop(&self, state: &mut PlainState) -> u64 {
		let bytes = state.frames.pop_front().map_or(0, |entry| Self::cost(&entry));
		state.base += 1;
		state.bytes -= bytes;
		self.bill.sub(bytes);
		bytes
	}

	/// Shed inflated frames from the front toward `debt`, freeing at most about `cap`, as
	/// [`GroupState::shed`] does, keeping the newest when `open`.
	fn shed(&self, debt: u64, cap: u64, open: bool) -> u64 {
		let mut state = self.lock();
		let keep = usize::from(open);
		let mut freed = 0;
		while state.frames.len() > keep
			&& freed < cap
			&& state
				.frames
				.front()
				.is_some_and(|entry| Self::cost(entry) <= debt - freed)
		{
			freed += self.pop(&mut state);
		}
		// Each frame billed its slot, not the deque's spare room: free that too once empty.
		if state.frames.is_empty() {
			state.frames = VecDeque::new();
		}
		freed
	}

	/// Shed the oldest inflated frames a reader took, those ending at or below `read` on the
	/// group copy's pace scale, as [`GroupState::shed_taken`] does for the slices. Stops short of
	/// frame `held`, whose slice is still stored, and of every frame an inflate job in flight
	/// has yet to take.
	fn shed_taken(&self, read: u64, held: usize) {
		let mut state = self.lock();
		while state.base < held.min(state.pinned())
			&& state
				.frames
				.front()
				.is_some_and(|entry| entry.end != 0 && entry.end <= read)
		{
			self.pop(&mut state);
		}
		if state.frames.is_empty() {
			state.frames = VecDeque::new();
		}
	}

	/// Whether inflating failed on the group's content, rather than its release.
	fn malformed(&self) -> bool {
		let state = self.lock();
		state.released.is_none() && state.err.is_some()
	}

	fn release(&self, err: Error) {
		let mut state = self.lock();
		state.decoder = None;
		state.frames = VecDeque::new();
		state.bytes = 0;
		state.released = Some(err);
		self.len.store(0, Ordering::Release);
		self.bill.clear();
	}
}

/// The stored slices a plain read of a compressed group inflates once the group's guard
/// is released.
struct Inflate {
	release: Arc<Release>,
	plain: Arc<Plain>,
	// The group copy's reader progress, told when inflating lets a reclaim shed more slices.
	pace: Arc<Pace>,
	// Local index of the first slice: the copy's inflated length when the read took them.
	from: usize,
	// The first frame the read needs, pinned in `plain` until this job drops, so no shed of
	// the inflated copy passes it.
	keep: usize,
	// Each stored slice, with its declared inflated size.
	slices: Vec<Entry>,
}

impl Inflate {
	/// Inflate the slices, skipping any a concurrent reader already did, then read local
	/// frames back with [`Self::get`]. `meter` counts the bytes this read inflated.
	///
	/// Locks per frame, so a release waits on at most one frame's inflation. Call with no
	/// lock held, since settling the debt takes the track's.
	fn run(&self, meter: &stats::Meter) {
		let advanced = self.inflate(meter);
		// Slices a raw reader took that a taken-frame shed kept for this copy may go now.
		self.pace.retake();
		// The inflated copy is shared by every copy of the group, the live edge's too.
		if advanced {
			self.pace.decoded();
		}
		// The inflated bytes are written like a producer's, so they pay the pool's debt the
		// same way: a finished track has no writer left to settle it.
		self.plain.bill.settle();
	}

	/// [`Self::run`] without settling the pool's debt, so the group's guard may be held.
	///
	/// The inflated copy keeps at most [`MAX_CACHE_BYTES`], shedding its oldest frames past
	/// that, but never one an inflate job in flight needs, this one's [`Self::keep`] on.
	/// Returns whether it inflated a frame.
	fn inflate(&self, meter: &stats::Meter) -> bool {
		let mut advanced = false;
		for (index, slice) in (self.from..).zip(&self.slices) {
			let released = self.release.error.lock().unwrap_or_else(PoisonError::into_inner);
			if released.is_some() {
				break;
			}
			let mut state = self.plain.lock();
			if state.released.is_some() || state.err.is_some() {
				break;
			}
			if state.base + state.frames.len() > index {
				continue;
			}
			let frame = usize::try_from(slice.inflated)
				.map_err(|_| Error::FrameTooLarge)
				.and_then(|size| {
					let bill = &self.plain.bill;
					let decoder = state.decoder.get_or_insert_with(|| {
						bill.add_state(flate::DECODER_HEAP);
						flate::Decoder::new()
					});
					decoder.frame(&slice.frame.payload.contiguous(0), size)
				});
			match frame {
				Ok(frame) => {
					meter.inflated(frame.len() as u64);
					let entry = Entry {
						owner: Mutex::new(None),
						frame: Cached {
							payload: frame.into(),
							..slice.frame.clone()
						},
						fields: slice.fields.clone(),
						inflated: 0,
						end: slice.end,
					};
					let cost = Plain::cost(&entry);
					self.plain.bill.add(cost);
					state.bytes += cost;
					state.frames.push_back(entry);
					advanced = true;
					while state.bytes > MAX_CACHE_BYTES && state.base < state.pinned().min(index) {
						self.plain.pop(&mut state);
					}
					let len = state.base + state.frames.len();
					self.plain.len.store(len, Ordering::Release);
					if state.fin == Some(len) {
						self.plain.drop_decoder(&mut state);
					}
				}
				Err(err) => {
					state.err = Some(err);
					self.plain.drop_decoder(&mut state);
					break;
				}
			}
		}
		advanced
	}

	/// Inflated local frame `local`, or why it is not.
	fn get(&self, local: usize) -> Result<Bytes> {
		let released = self.release.error.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(err) = released.as_ref() {
			return Err(err.clone());
		}
		self.plain.get(local)
	}
}

impl Drop for Inflate {
	fn drop(&mut self) {
		let held_back = {
			let mut state = self.plain.lock();
			if let Some(at) = state.pins.iter().position(|pin| *pin == self.keep) {
				state.pins.swap_remove(at);
			}
			// A reclaim that visited the copy meanwhile left the frames this job pinned, and with
			// the slices shed there is nothing else to list it for.
			state.base < state.pinned()
				&& state
					.frames
					.front()
					.is_some_and(|entry| entry.end != 0 && entry.end <= self.pace.read())
		};
		if held_back {
			self.pace.retake_inflated();
		}
	}
}

/// A frame resolved under the group's guard, by [`GroupState::poll_frame_source`].
enum Source {
	/// Ready to hand out.
	Ready(frame::Header, frame::Source),
	/// A plain read of a compressed group: local frame `local` once `job` inflates it.
	Inflate {
		job: Inflate,
		local: usize,
		timestamp: Timestamp,
		fields: Option<Arc<super::object::Fields>>,
	},
}

/// The IETF header state that cannot be inferred from a plain frame list.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
#[derive(Clone, Debug)]
pub(crate) struct Wire {
	/// Object IDs differ from the public frame ordinals, so ordinal recovery cannot stitch.
	pub sparse: bool,
	pub first_object: bool,
	pub first_id: u64,
	pub extensions: bool,
	pub has_end: bool,
	/// The first frame of an untimed copy that follows an Object ID it lacks with no gap mark.
	/// The frames before it keep their place in the group; it and every frame after don't.
	/// A FETCH copy whose head is not yet known, timed or not, holds `Some(0)` until its
	/// first kept object names where it starts.
	pub hole: Option<u64>,
	pub last: Option<u64>,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl Wire {
	/// Whether every Object ID this copy lacks is accounted for, so a FETCH of any part of it
	/// gets what upstream would answer.
	pub fn fetchable(&self) -> bool {
		self.hole.is_none()
	}
}

/// Where a group sits in presentation time.
///
/// Its first frame settles which: an empty group has not presented anything yet, which
/// is a different answer from a group on an untimed track, whose frames carry no time.
#[derive(Clone, Copy, Debug, Default)]
enum Timeline {
	/// No frame opened yet.
	#[default]
	Empty,
	/// The track is untimed, so the group has no place in media time.
	Untimed,
	/// `start` is the first frame's timestamp, never revised. `latest` is the highest
	/// frame's: the group's presentation end so far, which a reader that has taken
	/// every frame sits at and a drift budget measures it against.
	Timed { start: Timestamp, latest: Timestamp },
}

/// How a timed group's start was checked against its neighbors' (see
/// [`track::Neighbors`]), which decides whether it bounds theirs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Origin {
	/// Not checked: untimed, started past frame 0, written with no open track, or received
	/// from a session. A start read off a later frame is not where the group began, and a
	/// received one may not be media time, so it bounds nothing.
	#[default]
	Unchecked,
	/// Frame 0 fit between its neighbors, so its start bounds theirs.
	Bound,
	/// Frame 0 landed at or below the track's eviction watermark, where its lower bound
	/// may be gone. Accepted so backfill keeps working, but it neither bounds a neighbor
	/// nor drives media-time expiry.
	Unverified,
}

impl GroupState {
	/// Refuse a write that would advance the group to `next_index`, past the track's end.
	fn admit(&self, next_index: usize) -> Result<()> {
		match self.limit {
			Some(limit) if next_index > limit => Err(Error::Closed),
			_ => Ok(()),
		}
	}

	/// One past the last frame that was fully written. Trails `next_index` while a chunked
	/// frame is in flight, which is the frame a replacement route has to redeliver: only
	/// its opener saw the payload, and only partly. Outlives the frames' release.
	fn committed(&self) -> usize {
		self.log.end() as usize
	}

	/// The index of the first committed frame this copy still holds: `offset`, unless its
	/// front was shed.
	fn held(&self) -> usize {
		self.log.base() as usize - self.front.len()
	}

	/// Refuse a read at `index`: below where the copy started, or shed from its front. A
	/// plain read of a compressed group still finds a shed slice's frame in the inflated
	/// copy, while that holds it, and loses one the inflated copy shed even while the slice
	/// stays.
	fn check_read(&self, index: usize, raw: bool) -> Result<()> {
		if index < self.offset {
			return Err(Error::Lagged);
		}
		let plain = self.plain(raw);
		let shed = match index < self.held() {
			true => plain.is_none_or(|plain| !plain.holds(index)),
			false => plain.is_some_and(|plain| plain.shed_past(index)),
		};
		if shed {
			return Err(self
				.outcome
				.error()
				.cloned()
				.unwrap_or(Error::Stream(StreamError::Evicted)));
		}
		Ok(())
	}

	/// The inflated copy a plain read of a compressed group takes frames from.
	fn plain(&self, raw: bool) -> Option<&Plain> {
		self.flate.as_ref().filter(|_| !raw).map(|flate| &*flate.plain)
	}

	/// The committed frame at `index`, while this copy holds it.
	fn entry(&self, index: usize) -> Option<&Entry> {
		let index = index as u64;
		if index < self.log.base() {
			return self
				.front
				.get(usize::try_from(index.checked_sub(self.held() as u64)?).ok()?);
		}
		self.log.get(index)
	}

	/// Each frame's moq-timestamp Object ID in order, from frame 0 through any in flight, for
	/// the group starting at `start`; `None` once this copy no longer holds frame 0.
	///
	/// Derived from timestamps alone, so every copy holding frame 0 agrees on them, while a
	/// copy without it cannot know where a run of tied timestamps pushed the IDs.
	#[cfg(feature = "async")]
	fn timed_ids(&self, start: u64) -> Option<impl Iterator<Item = u64> + '_> {
		// Timestamp IDs skip ticks with no gap mark, so only a relayed copy from the group's
		// first object whose IDs match the derived ones vouches for holding every frame.
		let whole = self.wire().is_none_or(|wire| wire.first_object && !wire.sparse);
		if self.held() != 0 || !whole {
			return None;
		}
		let partial = self.partial.as_ref().map(|partial| partial.timestamp);
		let stamps = self.entries(0, self.committed()).map(|entry| entry.frame.timestamp);
		let mut prior = None;
		Some(stamps.chain(partial).map(move |timestamp| {
			let (id, _) = crate::ietf::object::timestamp_object_id(start, prior, timestamp.value());
			prior = Some(id);
			id
		}))
	}

	/// The moq-timestamp Object ID of frame `last`, as [`Self::timed_ids`] derives it, resumed
	/// from the last one derived.
	#[cfg(feature = "async")]
	fn timed_id(&self, start: u64, last: usize) -> Option<u64> {
		// The same proof `timed_ids` asks for.
		let whole = self.wire().is_none_or(|wire| wire.first_object && !wire.sparse);
		if self.held() != 0 || !whole {
			return None;
		}
		let mut memo = self.timed_last.lock().unwrap_or_else(PoisonError::into_inner);
		let (from, mut prior) = match *memo {
			Some((index, id)) if index <= last => (index + 1, Some(id)),
			_ => (0, None),
		};
		for index in from..=last {
			let timestamp = match self.entry(index) {
				Some(entry) if index < self.committed() => entry.frame.timestamp,
				_ if index == self.committed() => self.partial.as_ref()?.timestamp,
				_ => return None,
			};
			let (id, _) = crate::ietf::object::timestamp_object_id(start, prior, timestamp.value());
			prior = Some(id);
			*memo = Some((index, id));
		}
		match *memo {
			Some((index, id)) if index == last => Some(id),
			_ => None,
		}
	}

	/// The committed frames held in `start..end`, in order.
	fn entries(&self, start: usize, end: usize) -> impl Iterator<Item = &Entry> {
		(start.max(self.held())..end.min(self.committed())).map_while(|index| self.entry(index))
	}

	/// What holding `entry` charges the group: its payload unless canonical content owns
	/// it, and its fields' heap.
	fn entry_bytes(&self, entry: &Entry) -> u64 {
		let payload = entry.frame.payload.len() as u64;
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		let payload = if self.content.is_none() { payload } else { 0 };
		payload + fields
	}

	/// The bytes the live tail holds: every committed frame, their fields, and the
	/// in-flight frame at its declared size.
	fn tail(&self) -> u64 {
		self.cache + self.relay.as_ref().map_or(0, |relay| relay.bytes) + self.unwritten()
	}

	/// The frame slots the tail holds beyond the log's first segment, so a group of empty
	/// frames is bounded too.
	fn slots(&self) -> u64 {
		let log = self.log.heap().saturating_sub(kio::log::Writer::<Entry>::HEAP);
		(log + self.front.capacity() * size_of::<Entry>()) as u64
	}

	/// Stop counting a shed frame's bytes, returning what it charged.
	fn unhold(&mut self, entry: &Entry) -> u64 {
		let fields = entry.fields.as_ref().map_or(0, |fields| fields.heap());
		self.forget(entry.frame.payload.len() as u64, fields);
		self.entry_bytes(entry)
	}

	/// Stop counting `payload` and `fields` bytes of shed frames.
	fn forget(&mut self, payload: u64, fields: u64) {
		self.cache -= payload;
		if let Some(relay) = &mut self.relay {
			relay.bytes -= fields;
		}
	}

	/// Shed every committed frame held below `end`, oldest first, and return the bytes
	/// that frees.
	///
	/// A compressed group whose plain copy started inflates the slices first, so its plain
	/// readers carry on past them; one that never started never will.
	fn shed_to(&mut self, end: usize) -> u64 {
		self.shed_frames(end, true)
	}

	/// [`Self::shed_to`], inflating the slices for the plain copy first only when `inflate`:
	/// not when that copy is about to be shed too.
	fn shed_frames(&mut self, end: usize, inflate: bool) -> u64 {
		let end = end.min(self.committed());
		if end <= self.held() {
			return 0;
		}
		if inflate
			&& let Some(flate) = &self.flate
			&& flate.plain.len.load(Ordering::Acquire) > 0
			&& let Ok(job) = self.inflate(flate, end - 1, end - 1)
		{
			// Inflated under the guard: the slices are gone once it is released. Settled by
			// the next write, which takes the track's lock first.
			job.inflate(&stats::Meter::default());
		}
		let mut freed = 0;
		while self.held() < end
			&& let Some(entry) = self.front.pop_front()
		{
			freed += self.unhold(&entry);
		}
		// An adopted head's slots were billed by capacity, so the emptied deque frees them.
		if self.front.is_empty() && self.front.capacity() > 0 {
			freed += (self.front.capacity() * size_of::<Entry>()) as u64;
			self.front = VecDeque::new();
		}
		let base = self.log.base() as usize;
		if base < end {
			let (mut charged, mut payload, mut fields, mut shed) = (0, 0, 0, 0);
			for entry in (base..end).map(|index| self.log.get(index as u64).expect("committed below the end")) {
				shed = entry.end;
				charged += self.entry_bytes(entry);
				payload += entry.frame.payload.len() as u64;
				fields += entry.fields.as_ref().map_or(0, |fields| fields.heap());
			}
			self.forget(payload, fields);
			self.pace.shed(shed);
			let heap = kio::log::Writer::<Entry>::HEAP;
			let before = self.log.heap().max(heap);
			self.evict_log(end as u64);
			freed += charged + (before - self.log.heap().max(heap)) as u64;
		}
		self.charge.sub(freed);
		freed
	}

	/// Evict the log below `end`, letting go of each frame's canonical content now.
	///
	/// The log drops an evicted entry only once epoch reclamation runs, which reads on any
	/// other thread can hold back, so content billed until its last holder drops would stay
	/// billed that long, past the eviction that was meant to free it.
	fn evict_log(&mut self, end: u64) {
		for index in self.log.base()..end.min(self.log.end()) {
			let entry = self.log.get(index).expect("committed below the end");
			let owner = entry.owner.lock().unwrap_or_else(PoisonError::into_inner).take();
			drop(owner);
		}
		self.log.evict(end);
	}

	/// Shed the oldest committed frames until `extra` more bytes fit the live tail
	/// ([`MAX_CACHE_BYTES`]) with their slots, returning whether the bytes do.
	///
	/// Slots free a segment at a time, so each shed frame counts as one slot's worth.
	fn trim(&mut self, extra: u64) -> bool {
		let mut tail = self.tail().saturating_add(extra);
		let mut slots = self.slots();
		if tail.saturating_add(slots) <= MAX_CACHE_BYTES {
			return true;
		}
		let mut end = self.held();
		while tail.saturating_add(slots) > MAX_CACHE_BYTES
			&& let Some(entry) = self.entry(end)
		{
			tail -= entry.frame.payload.len() as u64 + entry.fields.as_ref().map_or(0, |fields| fields.heap());
			slots = slots.saturating_sub(size_of::<Entry>() as u64);
			end += 1;
		}
		self.shed_to(end);
		tail <= MAX_CACHE_BYTES
	}

	/// Shed whole frames from the front toward `debt`, freeing at most about `cap`, and
	/// return the bytes freed.
	///
	/// An open group keeps its newest committed frame, for the reader about to take it. A
	/// frame larger than what is left of `debt` stays, and so does everything after it,
	/// carrying the debt over as a whole group does. A compressed group's plain copy sheds
	/// its front the same way.
	fn shed(&mut self, debt: u64, cap: u64) -> u64 {
		if self.outcome.error().is_some() {
			return 0;
		}
		let last = match self.outcome.frames() {
			Some(_) => self.committed(),
			None => self.committed().saturating_sub(1),
		};
		let mut end = self.held();
		let mut size = 0u64;
		while end < last
			&& size < cap
			&& let Some(entry) = self.entry(end)
		{
			let bytes = self.entry_bytes(entry);
			if bytes > debt - size {
				break;
			}
			size += bytes;
			end += 1;
		}
		let mut freed = self.shed_to(end);
		if let Some(flate) = &self.flate
			&& freed < cap
			&& freed < debt
		{
			freed += flate
				.plain
				.shed(debt - freed, cap - freed, self.outcome.frames().is_none());
		}
		freed
	}

	/// Shed every committed frame, an open group's newest too, keeping the timeline the
	/// frames presented. A reader of a shed frame reads it as `Error::Stream(StreamError::Evicted)`.
	///
	/// A received compressed group inflates nothing to do it. When that sheds slices its plain
	/// copy has not inflated yet, the copy can never inflate past them, so it is released too,
	/// decoder included, and its readers read the rest as evicted. Otherwise, and in a group a
	/// local producer is still compressing into, the plain copy keeps going, as any shed does:
	/// nothing it would decode next is gone.
	fn shed_all(&mut self) {
		if self.outcome.error().is_some() {
			return;
		}
		let compressing = self.flate.as_ref().is_some_and(|flate| flate.encoder.is_some());
		let (held, end) = (self.held(), self.committed());
		self.shed_frames(end, compressing);
		if let Some(flate) = &self.flate {
			let stranded = !compressing && held < end && flate.plain.len.load(Ordering::Acquire) < end;
			match stranded {
				true => flate.plain.release(Error::Stream(StreamError::Evicted)),
				false => {
					flate.plain.shed(u64::MAX, u64::MAX, false);
				}
			}
		}
	}

	/// Shed the front frames the fastest reader took, those ending at or below `read` on the
	/// pace scale: a reader on the group loses nothing it has yet to take, though a slower one
	/// falls off as after any shed. Frames adopted from a head are off that scale, so the shed
	/// stops at them. So does a started plain copy's inflated prefix: inflating slices to shed
	/// them would bill the session more than it frees.
	///
	/// The plain copy's own front goes with them: each inflated frame whose slice that reader
	/// took, by the `end` it kept. A long group's tail shed leaves inflated frames past `read`
	/// to the plain reader owed them, so the slice front does not bound this. A copy whose
	/// content other copies share leaves them: those readers' progress is not on its scale.
	fn shed_taken(&mut self, read: u64) {
		if self.outcome.error().is_some() {
			return;
		}
		let inflated = match &self.flate {
			Some(flate) => match flate.plain.len.load(Ordering::Acquire) {
				0 => usize::MAX,
				len => len,
			},
			None => usize::MAX,
		};
		let mut end = self.held();
		while end < inflated
			&& let Some(entry) = self.entry(end)
			&& entry.end != 0
			&& entry.end <= read
		{
			end += 1;
		}
		self.shed_frames(end, false);
		if let Some(flate) = &self.flate
			&& self.content.is_none()
		{
			flate.plain.shed_taken(read, self.held());
		}
	}

	/// Whether a frame still arriving bills the session: its payload or its header's fields.
	fn arriving(&self) -> bool {
		self.partial
			.as_ref()
			.is_some_and(|partial| !partial.scratch && (partial.charged > 0 || partial.fields.is_some()))
	}

	/// Whether this copy holds no committed frame.
	fn is_empty(&self) -> bool {
		self.front.is_empty() && self.log.base() == self.log.end()
	}

	/// Append a completed frame, returning the slot growth it charged.
	fn push(&mut self, mut entry: Entry) -> u64 {
		let slots = self.reserve_frame();
		entry.end = self.pace.commit(entry.cost());
		self.log.push(entry);
		slots
	}

	/// Store a whole frame: count its bytes, extend the timeline, and charge its slot plus,
	/// unless canonical content already owns the payload, its bytes.
	///
	/// Returns the coarse tick it stamped, like [`cache::Charge::add`].
	fn commit(&mut self, entry: Entry) -> Option<u64> {
		let size = entry.frame.payload.len() as u64;
		self.cache += size;
		self.stamp(entry.frame.timestamp);
		let slots = self.push(entry);
		self.charge.add(slots + if self.content.is_none() { size } else { 0 })
	}

	/// Whether a compressed group's content failed to inflate.
	fn malformed(&self) -> bool {
		self.flate.as_ref().is_some_and(|flate| flate.plain.malformed())
	}

	/// Whether the first frame opened, or the group ended without one.
	#[cfg(debug_assertions)]
	fn started(&self) -> bool {
		!matches!(self.timeline, Timeline::Empty) || self.outcome.frames().is_some() || self.outcome.error().is_some()
	}

	/// The bytes the in-flight frame declared but has not written yet, which its open
	/// already admitted.
	fn unwritten(&self) -> u64 {
		self.partial
			.as_ref()
			.map_or(0, |partial| partial.buf.size() as u64 - partial.charged)
	}

	/// Content still available to a reader of this group.
	///
	/// Counts the in-flight frame at its declared size, like [`Self::content_range`]: a
	/// reader that skips it misses the whole frame, however much has arrived.
	fn content(&self) -> stats::Content {
		stats::Content {
			bytes: self.cache + self.unwritten(),
			frames: self.next_index.saturating_sub(self.held()) as u64,
			groups: 1,
		}
	}

	/// Content in the half-open frame range that is still cached here.
	pub(super) fn content_range(&self, start: usize, end: usize) -> stats::Content {
		let start = start.max(self.held());
		let end = end.min(self.next_index);
		if start >= end {
			return stats::Content::default();
		}

		let mut bytes = self
			.entries(start, end)
			.map(|entry| entry.frame.payload.len() as u64)
			.sum();
		let committed = self.committed();
		if start <= committed
			&& committed < end
			&& let Some(partial) = &self.partial
		{
			bytes += partial.buf.size() as u64;
		}

		stats::Content {
			bytes,
			frames: (end - start) as u64,
			groups: 0,
		}
	}

	/// The slices a plain read of a compressed group still needs inflated to reach frame
	/// `last`, to inflate once the guard is released. The inflated copy sheds nothing from
	/// `first` on while it runs, so the reader gets every frame it asked for.
	///
	/// [`Error::Lagged`] when the group started past frame 0: its first slice builds on
	/// frames it never held. `Error::Stream(StreamError::Evicted)` when the slices it needs were shed first.
	fn inflate(&self, flate: &Flate, first: usize, last: usize) -> Result<Inflate> {
		if self.offset != 0 {
			return Err(Error::Lagged);
		}
		let from = flate.plain.len.load(Ordering::Acquire).min(last + 1);
		// The slices the plain copy needs next were shed before it inflated them.
		if from <= last && from < self.held() {
			return Err(self
				.outcome
				.error()
				.cloned()
				.unwrap_or(Error::Stream(StreamError::Evicted)));
		}
		let release = flate
			.release
			.clone()
			.ok_or_else(|| self.outcome.error().cloned().unwrap_or(Error::Dropped))?;
		// Under the group's guard, so a shed that takes it sees the pin or finds no job.
		flate.plain.lock().pins.push(first);
		Ok(Inflate {
			release,
			plain: flate.plain.clone(),
			pace: self.pace.clone(),
			from,
			keep: first,
			slices: self.entries(from, last + 1).cloned().collect(),
		})
	}

	/// Resolve the source for the frame at `index`: a completed frame (whole) or the
	/// in-flight tail (streamed). Used by [`Consumer::poll_next_frame`].
	///
	/// A compressed group hands a plain reader each frame whole once it completes, as the
	/// slices to inflate, and a `raw` one the stored slice, streaming one still arriving.
	/// A header reader can also take the declared header of a local scratch frame on open.
	/// A frame handed out counts as taken, pacing the writer (see [`Pace`]).
	fn poll_frame_source(&self, index: usize, raw: bool, header_only: bool) -> Poll<Result<Option<Source>>> {
		self.check_read(index, raw)?;
		if index < self.held()
			&& let Some(plain) = self.plain(raw)
		{
			self.charge.refresh();
			return Poll::Ready(plain.source(index).map(Some).ok_or(Error::Stream(StreamError::Evicted)));
		}
		if let Some(entry) = self.entry(index) {
			// A frame read is a cache access: stamp it so expiry and the eviction
			// walk spare a group a consumer is actively draining.
			self.charge.refresh();
			if let Some(flate) = self.flate.as_ref().filter(|_| !raw) {
				self.pace.took(entry.end);
				return Poll::Ready(Ok(Some(Source::Inflate {
					job: self.inflate(flate, index, index)?,
					local: index,
					timestamp: entry.frame.timestamp,
					fields: entry.fields.clone(),
				})));
			}
			let (header, source) = entry.read(self.sized());
			self.pace.took(entry.end);
			return Poll::Ready(Ok(Some(Source::Ready(header, source))));
		}
		if index == self.committed()
			&& let Some(p) = &self.partial
			&& (header_only || !p.scratch)
			&& (raw || self.flate.is_none())
		{
			self.charge.refresh();
			// A reader streaming the open frame is at the writer's edge.
			self.pace.took_committed();
			let info = frame::Info {
				size: p.buf.size() as u64,
				timestamp: p.timestamp,
			};
			return Poll::Ready(Ok(Some(Source::Ready(
				frame::Header {
					info,
					fields: p.fields.clone(),
					inflated: p.inflated,
				},
				frame::Source::Partial(p.buf.clone()),
			))));
		}
		ready!(self.poll_terminal(index))?;
		Poll::Ready(Ok(None))
	}

	/// Resolve the group's terminal state for a reader positioned at `index`.
	///
	/// A finished group is still aborted once its frames are released to free memory
	/// (idle past the cache pool's expiry window, or evicted under its byte target). A reader
	/// that already consumed every frame is missing nothing, so it gets the clean end of
	/// group; one that fell short sees the abort rather than a silently truncated stream.
	/// A copy cut short at the back holds nothing past its cut, which a reader reaches only
	/// with its cap past it (one capped there ends before asking), so the frames it wants
	/// are missing rather than the group ended.
	fn poll_terminal(&self, index: usize) -> Poll<Result<()>> {
		if self.past_cut(index) {
			return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
		}
		match &self.outcome {
			Outcome::Released(total, _, abort) if index < *total => Poll::Ready(Err(abort.error().clone())),
			Outcome::Finished(..) | Outcome::Released(..) => Poll::Ready(Ok(())),
			Outcome::Aborted(abort) => Poll::Ready(Err(abort.error().clone())),
			Outcome::Open => {
				// Waiting on frames the writer has yet to commit, wherever the reader skipped
				// to, so it holds the writer back from none of them.
				if index >= self.committed() {
					self.pace.took_committed();
				}
				Poll::Pending
			}
		}
	}

	/// Where this copy settled at the back cut its transport bound made. One that finished
	/// short of its bound holds the whole group, which ends there.
	fn cut(&self) -> Option<usize> {
		self.outcome.frames().filter(|&frames| self.range_end == Some(frames))
	}

	/// Whether this copy settled at its back cut, with `index` at or past it.
	fn past_cut(&self, index: usize) -> bool {
		self.cut().is_some_and(|cut| index >= cut)
	}

	/// The relay state once the ingest has settled it, which it does before the first frame,
	/// the end object, or the close: a group is visible before its header is read.
	#[cfg(feature = "async")]
	fn poll_wire(&self) -> Poll<Result<Option<Wire>>> {
		let settled = self.wrote
			|| self.partial.is_some()
			|| self.relay.as_ref().is_some_and(|relay| relay.end_object.is_some())
			|| !matches!(self.outcome, Outcome::Open);
		match settled {
			true => Poll::Ready(Ok(self.wire().cloned())),
			false => Poll::Pending,
		}
	}

	/// The first time the group can't yet place: none once finished, else its newest frame's
	/// timestamp, or 0 with no timed frame. A frame past a time puts the group's End past it
	/// too, and an aborted copy may have lost the End its group was sent with.
	fn unplaced_from(&self) -> Option<u64> {
		match (self.poll_outcome(), &self.timeline) {
			(Poll::Ready(Ok(())), _) => None,
			(_, Timeline::Timed { latest, .. }) => Some(latest.value()),
			_ => Some(0),
		}
	}

	/// Whether the group places `time`; see [`Self::unplaced_from`].
	fn places(&self, time: u64) -> bool {
		self.unplaced_from().is_none_or(|from| time < from)
	}

	/// The group's outcome once final: `Ok` once finished, which a later abort only frees
	/// the cache of, or the abort error.
	fn poll_outcome(&self) -> Poll<Result<()>> {
		match &self.outcome {
			Outcome::Finished(..) | Outcome::Released(..) => Poll::Ready(Ok(())),
			Outcome::Aborted(abort) => Poll::Ready(Err(abort.error().clone())),
			Outcome::Open => Poll::Pending,
		}
	}

	/// Resolve whether a reader at `index`, which already prefetched the frames below
	/// `unread`, can still make progress, answering the same question as a read without
	/// consuming anything.
	/// A cut short of the reader's cap `end` leaves the frames past it missing, whatever
	/// the reader reads before it.
	fn poll_end(&self, index: usize, unread: usize, raw: bool, end: Option<usize>) -> Poll<Result<()>> {
		self.check_read(unread, raw)?;
		if self.cut().is_some_and(|cut| end.is_none_or(|end| end > cut)) {
			return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
		}
		self.poll_terminal(index)
	}

	/// Check the next frame's `timestamp`, returning how to record the group's start.
	///
	/// A group's timestamps never decrease, so lite-07 carries them as unsigned deltas and a
	/// moq-transport Object ID as their offset from the group's start: a frame below its
	/// predecessor is [`Error::TimestampMismatch`].
	///
	/// On a [keyed](Producer::keyed) group, a timed frame 0 off the group's `key` is
	/// [`Error::TimestampMismatch`] too, since lite-07 could not carry it.
	///
	/// Frame 0 is also checked against the track's `neighbors`. Anything but a timed frame 0
	/// checked under an open local track is unchecked, including a relayed copy's first object
	/// when it starts mid-group.
	fn check_frame(&self, neighbors: Option<&track::Neighbors>, key: u64, timestamp: Timestamp) -> Result<Origin> {
		if let Timeline::Timed { latest, .. } = self.timeline
			&& timestamp.value() < latest.value()
		{
			return Err(Error::TimestampMismatch);
		}
		let first = self.next_index == 0 && !self.wire().is_some_and(|wire| !wire.first_object);
		match (neighbors, timestamp.timed()) {
			(_, Some(start)) if first && self.keyed && start.value() != key => Err(Error::TimestampMismatch),
			(Some(neighbors), Some(start)) if first => neighbors.admit(start),
			_ => Ok(self.origin),
		}
	}

	/// Settle how the group holds its start, returning it if frame 0 just became a bound.
	fn settle(&mut self, origin: Origin) -> Option<Timestamp> {
		let bound = origin == Origin::Bound && self.origin != Origin::Bound;
		self.origin = origin;
		match self.timeline {
			Timeline::Timed { start, .. } if bound => Some(start),
			_ => None,
		}
	}

	/// Record a frame's place in presentation time: the first frame starts the group,
	/// and later frames can extend a timed group's end. Every frame matches its track
	/// ([`track::Info::rescale`]), so a group never mixes the two.
	fn stamp(&mut self, timestamp: Timestamp) {
		self.timeline = match (self.timeline, timestamp.timed()) {
			(Timeline::Timed { start, latest }, Some(timestamp)) => Timeline::Timed {
				start,
				latest: latest.later(timestamp),
			},
			(_, Some(start)) => Timeline::Timed { start, latest: start },
			(_, None) => Timeline::Untimed,
		};
	}

	/// The relay state, charging its box the first time a group needs it.
	fn relay(&mut self) -> &mut Relay {
		let charge = &mut self.charge;
		self.relay.get_or_insert_with(|| {
			let bytes = size_of::<Relay>() as u64;
			charge.add(bytes);
			Box::new(Relay {
				bytes,
				..Default::default()
			})
		})
	}

	pub(super) fn wire(&self) -> Option<&Wire> {
		self.relay.as_ref()?.wire.as_ref()
	}

	/// See [`Handle::last_data_object`].
	fn last_data_object(&self) -> Option<u64> {
		match self.wire() {
			Some(wire) => match self.relay.as_ref().filter(|relay| relay.end_object.is_some()) {
				Some(relay) => relay.last_before_end,
				None => wire.last,
			},
			None => (self.next_index as u64).checked_sub(1),
		}
	}

	fn wire_mut(&mut self) -> Option<&mut Wire> {
		self.relay.as_mut()?.wire.as_mut()
	}

	/// Record a relayed object's wire `id` at frame `index` of the group starting at `start`.
	///
	/// A copy stays aligned while each ID is its ordinal, or, on a `timed` track, the
	/// moq-timestamp ID its timestamp takes after the previous object's (see
	/// [`crate::ietf::object::timestamp_object_id`]): either way the same frame has the same ID
	/// on every copy from frame 0. Anything else, or a copy whose first object is not the
	/// group's, is sparse.
	fn relayed(&mut self, id: u64, index: u64, start: u64, timestamp: Timestamp, timed: bool) {
		let offset = self.offset;
		let Some(wire) = self.wire_mut() else {
			return;
		};
		let prior = wire.last.replace(id);
		let derived = timed && id == crate::ietf::object::timestamp_object_id(start, prior, timestamp.value()).0;
		if offset == 0 {
			wire.sparse |= (id != index && !derived) || (!wire.first_object && wire.first_id > 0);
		} else if !timed {
			wire.sparse |= id != index;
		}
	}

	fn canonicalize(&self, index: usize, entry: &mut Entry) -> Result<()> {
		let Some(content) = &self.content else {
			return Ok(());
		};
		let key = Content::key(index, entry.fields.as_deref(), self.wire().is_some());
		let input = match entry.owner.lock().unwrap_or_else(PoisonError::into_inner).clone() {
			Some(row) => Input::Adopt(row),
			None => Input::Whole(entry.frame.payload.clone()),
		};
		let row = content.row(
			Spec {
				key,
				size: entry.frame.payload.len() as u64,
				inflated: self.sized().then_some(entry.inflated),
			},
			input,
			&self.charge,
			None,
		)?;
		entry.frame.payload = row.freeze();
		*entry.owner.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
		Ok(())
	}

	/// The cache account of the track this copy belongs to, kept after its frames are freed.
	pub(super) fn account(&self) -> Option<&Arc<cache::Track>> {
		self.charge.account()
	}

	/// Whether each entry carries a declared plain size beside its stored payload: a
	/// compressed group's slices, or a metadata copy's headers.
	fn sized(&self) -> bool {
		self.flate.is_some() || self.meta
	}

	/// Whether Object IDs left the frame ordinals, so ordinal recovery cannot stitch.
	pub(super) fn sparse(&self) -> bool {
		self.wire().is_some_and(|wire| wire.sparse)
	}

	/// Reserve the next completed frame's slot, returning growth not covered by the fixed
	/// overhead, which holds the log's first segment.
	fn reserve_frame(&mut self) -> u64 {
		let heap = kio::log::Writer::<Entry>::HEAP;
		let before = self.log.heap().max(heap);
		self.log.reserve();
		(self.log.heap().max(heap) - before) as u64
	}

	/// Charge the in-flight frame's bytes written since its last charge, as a write access.
	///
	/// Returns the coarse tick it stamped, like [`cache::Charge::add`].
	fn charge_partial(&mut self) -> Option<u64> {
		let written = match &mut self.partial {
			// Scratch is charged as the slice it commits as.
			Some(partial) if partial.scratch => 0,
			Some(partial) => {
				let written = partial.buf.written(Ordering::Acquire) as u64;
				written - std::mem::replace(&mut partial.charged, written)
			}
			None => 0,
		};
		self.cache += written;
		let slots = match &self.partial {
			Some(_) => self.reserve_frame(),
			None => 0,
		};
		self.charge
			.add(slots + if self.content.is_none() { written } else { 0 })
	}

	/// Whether the frames held start at the group's first object.
	fn first_object(&self) -> bool {
		self.wire().map_or(self.offset == 0, |wire| wire.first_object)
	}

	/// The committed frames, for a successor copy to adopt. Sparse Object IDs refuse
	/// ordinal recovery, so they lend nothing.
	fn head(&self) -> Option<Head> {
		if self.is_empty() || self.sparse() {
			return None;
		}
		let start = self.held();
		Some(Head {
			content: self.content.clone(),
			start,
			first_object: start == self.offset && self.first_object(),
			entries: self.entries(start, self.committed()).cloned().collect(),
			compressed: self.flate.is_some(),
			meta: self.meta,
		})
	}

	/// Drop the cached frames (and any in-flight tail) and release their pool charge.
	///
	/// With `salvage`, the committed frames move to the readers that could resume the
	/// group elsewhere, if any are left, instead of being dropped.
	///
	/// The log frees its frames once no read already running can reach them, whether or
	/// not a cursor ever reads again.
	fn release(&mut self, salvage: bool) {
		let handoff = match salvage && !self.is_empty() && !self.sparse() {
			true => self.handoff.lock().unwrap_or_else(PoisonError::into_inner).upgrade(),
			false => None,
		};
		let head = handoff.as_ref().and_then(|_| self.head());
		let shared = self.content.is_some();
		if let Some(flate) = &mut self.flate {
			flate.release(self.outcome.error().cloned().unwrap_or(Error::Dropped), shared);
		}
		self.front = VecDeque::new();
		self.evict_log(self.log.end());
		self.partial = None;
		let content = self.content.take();
		if let Some(content) = &content {
			content.detach(self.outcome.error().cloned().unwrap_or(Error::Dropped));
		}
		self.cache = 0;
		self.charge.clear();
		// Frames this copy wrote first may be what a live sibling still holds.
		if let Some(content) = content {
			content.siblings.update(&self.charge);
		}
		// The header state and terminal object outlive the frames.
		if let Some(relay) = &mut self.relay {
			relay.bytes = size_of::<Relay>() as u64 + relay.end_object.as_ref().map_or(0, |fields| fields.heap());
			self.charge.add(relay.bytes);
		}
		// Billed once the group's own charge is gone, so the head only takes its place.
		if let (Some(handoff), Some(head)) = (handoff, head)
			&& let Some(track) = self.charge.account()
			&& let Some(bill) = track.hold(head.bytes())
		{
			let salvage = Salvage {
				head: Arc::new(head),
				bill,
			};
			*handoff.salvaged.lock().unwrap_or_else(PoisonError::into_inner) = Some(salvage);
			// Only once it is held: a sweep finding the hand-off empty forgets it.
			track.pool().hold_head(&handoff);
		}
	}
}

impl Drop for GroupState {
	fn drop(&mut self) {
		if let Some(content) = self.content.take() {
			content.detach(Error::Dropped);
			self.charge.clear();
			content.siblings.update(&self.charge);
		}
	}
}

fn modify(state: &kio::Producer<GroupState>) -> Result<kio::Mut<'_, GroupState>> {
	state
		.write()
		.map_err(|r| r.outcome.error().cloned().unwrap_or(Error::Dropped))
}

/// Writes frames to a group in order.
///
/// Each group is delivered independently over a QUIC stream.
/// Use [Self::write_frame] for simple single-buffer frames,
/// or [Self::create_frame] for multi-chunk streaming writes.
///
/// The writer cannot be cloned; move it to its next owner instead.
///
/// ```compile_fail
/// # fn cannot_clone(producer: moq_net::group::Producer) {
/// let _: moq_net::group::Producer = producer.clone();
/// # }
/// ```
#[must_use = "dropping an unfinished group aborts it, as `abort()` does"]
pub struct Producer {
	handle: Handle,
	stats: stats::Meter,
}

/// Shared group state without permission to write frames or finish the group.
#[derive(Clone)]
// Sessions need an abortable observer while public callers use Demand.
pub(crate) struct Handle {
	// The group's frames reach its track and cache account, so the cell proves `Send`
	// once here instead of inside every session machine holding a group.
	state: SendCell<kio::Producer<GroupState>>,
	info: Info,
	track: track::Info,
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
}

/// A group the track no longer caches, held without keeping it open or allocated, so a
/// track abort can still end it while its writer adds to it.
pub(super) struct Detached {
	state: SendCell<kio::Weak<GroupState>>,
	info: Info,
	track: track::Info,
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
}

impl Detached {
	/// The group, while it is neither finished nor aborted.
	pub(super) fn writing(&self) -> Option<Handle> {
		let handle = Handle {
			state: SendCell::new(self.state.upgrade()?),
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		};
		(!handle.is_settled()).then_some(handle)
	}

	/// The group, while anything still holds it and it is not aborted.
	pub(super) fn held(&self) -> Option<Handle> {
		let handle = Handle {
			state: SendCell::new(self.state.upgrade()?),
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		};
		(!handle.is_aborted()).then_some(handle)
	}
}

/// Whether a group failed, without holding it open or pinning its frames.
pub(super) struct Fate(Arc<Alive>);

impl Alive {
	/// The abort's phase. Acquire pairs with the abort's release.
	fn fall(&self) -> Fall {
		Fall::from_u8(self.fall.load(Ordering::Acquire))
	}
}

impl Fate {
	/// Whether the group was aborted other than by cache policy (`Old`, `Timeout`,
	/// `Evicted`): it failed or was given up, rather than aged out of a cache.
	pub(super) fn failed(&self) -> bool {
		self.0.fall() == Fall::Abandoned
	}
}

struct Alive {
	// Monotone mirror of an aborted `GroupState::outcome`, with why, for track scans that
	// already hold the track lock. Set once, whole: an unset one only hands out a group
	// that is concurrently aborting, and it is set after the outcome, so it can never hide
	// a live group. Readable through [`Fate`] once the group is gone.
	//
	// Only ever read on its own. A decision that pairs the abort with something else
	// out of `GroupState` has to read both under one guard, or the two halves can
	// straddle the abort: see `Handle::live_first_frame`.
	//
	// A [`Fall`] as one atomic phase rather than a `OnceLock`, whose first set takes a
	// slow path on every released group.
	fall: AtomicU8,
	// Set once frame 0's rewind check ran, so later writes skip the track lock it takes. A
	// stale false only takes that lock once more.
	checked: AtomicBool,
	// Monotone mirror of `GroupState::started` for the first frame or the finish, set under
	// the group lock after `timeline`/`outcome` is updated and before the lock is released:
	// no reader can observe `GroupState::started()` true (so `poll_started` skips registering)
	// while seeing a stale false here.
	started: AtomicBool,
	// The cache stamp `GroupState::charge` maintains, held here as well so the
	// eviction and expiry walks can weigh a candidate without taking the group lock
	// they already hold the track lock over.
	access: Arc<cache::Access>,
	// A reader of the frame log, cloned into each cursor so it reads frames without the
	// group lock.
	log: kio::log::Reader<Entry>,
	// The `GroupState::pace` cursors report their reads to.
	pace: Arc<Pace>,
	// When the group was created here, on the ambient clock; see [`Consumer::created`].
	created: crate::clock::Instant,
	// Whether this is a metadata copy, mirroring `GroupState::meta` for reads without its lock.
	meta: bool,
}

impl Drop for Producer {
	fn drop(&mut self) {
		// The same retryable teardown as [`Self::abort`]: a no-op once finished or aborted.
		self.handle.abort_unfinished(Error::Stream(StreamError::Cancel));
	}
}

impl std::ops::Deref for Handle {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl std::ops::Deref for Producer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.handle.info
	}
}

impl Producer {
	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.handle.wire()
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_wire(&self, wire: Wire) -> Result<()> {
		self.handle.set_wire(wire)
	}

	#[cfg(feature = "async")]
	pub(crate) fn mark_gap(&self, id: u64, gap: Option<u64>) -> Result<()> {
		self.handle.mark_gap(id, gap)
	}

	#[cfg(all(test, feature = "async"))]
	pub(crate) fn set_end_object(&self, fields: super::object::Fields) -> Result<()> {
		self.handle.set_end_object(fields)
	}

	/// Create a group producer bound to its parent track's [`track::Info`] and cache
	/// account.
	///
	/// Crate-private: groups are only constructed via [`track::Producer`], which
	/// threads both down so properties like the timescale are inherited rather than
	/// passed in. Every frame added to this group is normalized to the track's
	/// timescale by [`Self::create_frame`].
	///
	/// Charges the group into `cache`, so its cached bytes count against the budget the
	/// track evicts toward under memory pressure.
	pub(super) fn new(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Self {
		Self::create(info, track, cache, false)
	}

	/// [`Self::new`] for a metadata copy, which holds each frame's header alone, written with
	/// [`Self::write_header`]. It stores no compressed stream whatever its track declares,
	/// since it holds no payload to compress.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn new_meta(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Self {
		Self::create(info, track, cache, true)
	}

	fn create(info: Info, track: track::Info, cache: Arc<cache::Track>, meta: bool) -> Self {
		let state = kio::Producer::<GroupState>::default();
		let charge = cache.charge();
		let access = charge.access();
		let (log, pace) = {
			let mut state = state.write().ok().expect("a new group is open");
			state.meta = meta;
			if track.compressed() && !meta {
				state.flate = Some(Box::new(Flate::new(
					Arc::new(Plain::new(charge.extra())),
					charge.extra(),
				)));
			}
			if let Some(report) = cache.report(&charge) {
				state.pace.report(report);
			}
			state.charge = charge;
			(state.log.reader(), state.pace.clone())
		};
		let alive = Arc::new(Alive {
			fall: AtomicU8::new(Fall::Live as u8),
			checked: AtomicBool::new(false),
			started: AtomicBool::new(false),
			access,
			log,
			pace,
			created: super::clock::now(),
			meta,
		});
		Self {
			handle: Handle {
				info,
				state: SendCell::new(state),
				track,
				cache,
				alive,
			},
			stats: stats::Meter::default(),
		}
	}

	/// Refuse a timed frame 0 that is not at the group's key, for a group handed out empty to a
	/// writer that stamps frame 0 itself: every other path creates the group from frame 0.
	pub(super) fn keyed(self) -> Self {
		if let Ok(mut state) = modify(&self.handle.state) {
			state.keyed = true;
		}
		self
	}

	/// Attach an ingress payload meter, counting this as one group once its first frame is
	/// written. Called by a tagged [`track::Producer`] when it creates the group.
	pub(super) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter.with_group();
		self
	}

	/// The parent track's timescale, or `None` when it declared no timeline.
	pub fn timescale(&self) -> Option<Timescale> {
		self.handle.track.timescale
	}

	/// Whether the parent track compresses and this is no metadata copy, so a received frame
	/// arrives as a stored slice with its inflated size ([`frame::Header::inflated`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.handle.compressed()
	}

	/// The track to check this group's start against, while frame 0 may still be unwritten.
	///
	/// The caller holds its lock until the frame is recorded, so the check and the stamp are
	/// one step against every other group's (locks are ordered track then group). Only a
	/// timed group not yet checked pays for it, once.
	fn first_frame_track(&self) -> Option<kio::Producer<track::TrackState>> {
		if self.handle.track.timescale.is_none() || self.handle.alive.checked.load(Ordering::Relaxed) {
			return None;
		}
		self.handle.cache.track()
	}

	/// Start the group at frame `index` rather than 0, so the first frame written lands
	/// there.
	///
	/// A group can be short at its front or its back, never in the middle: this trims
	/// the front. Transport cuts at the back also retain their incomplete provenance.
	/// The frames below `index` are not a gap this handle will ever fill. They belong to
	/// whoever produced the head of the group, typically another route serving the same
	/// track (see [`crate::track::Subscriber`]), so a reader positioned below it fetches
	/// them from there: a front recovers them from a route, or the track's
	/// [`crate::track::Requests`] handlers serve them. With neither, the read is
	/// [`Error::Lagged`]; a failed fetch fails it with the fetch's error.
	///
	/// The counterpart of [`Consumer::with_range`], which positions a *reader* the same
	/// way. Where the group begins is part of its shape, so this must come before the
	/// first frame; afterwards it returns [`Error::Closed`]. A second call may raise the
	/// start but not lower it, since the frame log's first index never moves back.
	pub(crate) fn start_at(&mut self, index: u64) -> Result<()> {
		let index = usize::try_from(index).map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		if index == usize::MAX {
			return Err(Error::BoundsExceeded(crate::coding::BoundsExceeded));
		}

		let mut state = modify(&self.handle.state)?;
		// Every write advances `next_index` past `offset`, so this is "nothing written
		// yet".
		if state.outcome.frames().is_some() || state.next_index != state.offset || index < state.offset {
			return Err(Error::Closed);
		}
		state.offset = index;
		state.next_index = index;
		state.log.evict(index as u64);
		Ok(())
	}

	/// Apply transport bounds before this copy is published to the cache.
	pub(crate) fn bound(&mut self, frames: Bounds) -> Result<()> {
		self.start_at(frames.start)?;
		if let Some(end) = frames.end {
			let end = usize::try_from(end).map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
			let mut state = modify(&self.handle.state)?;
			if end < state.offset {
				return Err(Error::InvalidRange);
			}
			state.range_end = Some(end);
			state.limit = Some(state.limit.map_or(end, |limit| limit.min(end)));
		}
		Ok(())
	}

	/// Write a whole `frame`, its payload one contiguous buffer.
	///
	/// If you want to write multiple chunks, use [Self::create_frame] to get a frame producer.
	/// But an upfront size is required.
	///
	/// Its timestamp is converted into the parent track's timescale. On a scale-less track it
	/// is [`Timestamp::unscaled`] at this group's start; a frame that doesn't match its track
	/// is [`Error::TimestampMismatch`]. So is one below the previous frame's timestamp: a
	/// group's timestamps never decrease, so a stream with B-frames stamps decode time and
	/// carries presentation time in its payload. The frame's [`frame::Frame::created`] is
	/// replaced with when it enters this group, so a frame copied from another group is restamped.
	pub fn write_frame(&mut self, frame: frame::Frame) -> Result<()> {
		// A metadata copy holds no payload, so nothing writes one into it.
		if self.handle.alive.meta {
			return Err(Error::Unsupported);
		}
		self.write_stored(frame.timestamp, Stored::Payload(frame.payload))
	}

	/// Write the `header` of a frame of `header.info.size` plain bytes into a metadata copy
	/// (see [`Self::new_meta`]), as a metadata subscription delivers it: no payload, and no
	/// frame or byte billed. Its object fields are kept for a relay to forward.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn write_header(&mut self, header: frame::Header) -> Result<()> {
		if !self.handle.alive.meta {
			return Err(Error::Unsupported);
		}
		let stored = Stored::Header {
			size: header.info.size,
			fields: header.fields,
		};
		self.write_stored(header.info.timestamp, stored)
	}

	/// Write one whole frame as the group stores it: a payload, or a metadata copy's empty
	/// one with its declared size beside it.
	fn write_stored(&mut self, timestamp: Timestamp, stored: Stored) -> Result<()> {
		let (payload, declared, fields) = match stored {
			Stored::Payload(payload) => (payload, None, None),
			Stored::Header { size, fields } => (Bytes::new(), Some(size), fields),
		};
		let timestamp = self.handle.track.rescale_in(timestamp, self.handle.info.start)?;
		if payload.len() as u64 > MAX_CACHE_BYTES {
			return Err(Error::FrameTooLarge);
		}

		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|track| track.read());
		let neighbors = track.as_ref().map(|track| track.neighbors(self.handle.info.start));
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let origin = state.check_frame(neighbors.as_ref(), self.handle.info.start, timestamp)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let inflated = declared.unwrap_or(payload.len() as u64);
		let payload = match &mut state.flate {
			Some(flate) => flate.deflate(&payload),
			None => payload,
		};
		let size = payload.len() as u64;
		let metadata_bytes = fields.as_ref().map_or(0, |fields| fields.heap());
		if !state.trim(size.saturating_add(metadata_bytes)) {
			return Err(self.abort_too_large(state));
		}
		let inflated = if state.sized() { inflated } else { 0 };
		let frame = Cached {
			timestamp,
			payload: payload.into(),
			created: super::clock::now(),
		};
		let object_id = fields.as_ref().map_or(state.next_index as u64, |fields| fields.id);
		let mut entry = Entry {
			fields,
			..Entry::plain(frame, inflated)
		};
		// Checked here too, so a group without shared content skips the call.
		if state.content.is_some()
			&& let Err(err) = state.canonicalize(state.next_index, &mut entry)
		{
			return Err(self.abort_conflict(state, err));
		}
		if metadata_bytes > 0 {
			state.relay().bytes += metadata_bytes;
			state.charge.add(metadata_bytes);
		}
		let index = state.next_index as u64;
		let timed = self.handle.track.timescale.is_some();
		state.relayed(object_id, index, self.handle.info.start, timestamp, timed);
		let now = state.commit(entry);
		state.next_index = next_index;
		state.wrote = true;
		let bound = state.settle(origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		self.advance_largest(&state);
		drop(state);
		// The group's lock is released first: indexing reads it back through its slot.
		if let Some(track) = &track {
			track.first_frame(self.handle.info.start, bound);
		}
		drop(track);
		if first {
			self.handle.reveal_started(producer);
		}

		// With the group lock released (lock order is track then group), settle
		// eviction debt if enough has been written since the track last paid.
		self.handle.cache.settle(now);
		// An untimed frame presents nothing, so it can expire no read.
		if let Some(timestamp) = timestamp.timed() {
			self.handle.cache.wakes().presented(timestamp);
		}

		// Ingress payload: one whole frame written. A header alone delivers no frame.
		if declared.is_none() {
			self.stats.frames(1);
			self.stats.bytes(size);
		}
		Ok(())
	}

	/// Write a whole batch of frames at once, draining `frames`.
	///
	/// One lock covers the batch, so an ingest with several frames in hand pays the
	/// group mutex and the track's eviction settle once rather than per frame. Build
	/// the batch with [`frame::Buffer::push`].
	///
	/// The batch is validated before anything is written, so a rejected frame leaves
	/// both the group and the buffer exactly as they were, ready to retry or redirect,
	/// unless it fails the group: too large, or held differently by another copy.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn write_frames<const N: usize>(&mut self, frames: &mut frame::Buffer<N>) -> Result<()> {
		if self.handle.alive.meta {
			return Err(Error::Unsupported);
		}
		let mut prev: Option<Timestamp> = None;
		for frame in frames.filled() {
			let timestamp = self.handle.track.rescale_in(frame.timestamp, self.handle.info.start)?;
			// The group checks the first against its own frames; the rest are checked here.
			if prev.is_some_and(|prev| timestamp.value() < prev.value()) {
				return Err(Error::TimestampMismatch);
			}
			prev = Some(timestamp);
			if frame.payload.len() as u64 > MAX_CACHE_BYTES {
				return Err(Error::FrameTooLarge);
			}
		}

		let count = frames.len();
		let bytes: u64 = frames.filled().iter().map(|frame| frame.payload.len() as u64).sum();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|track| track.read());
		let neighbors = track.as_ref().map(|track| track.neighbors(self.handle.info.start));
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(count)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let first = frames.filled().first().map(|frame| frame.timestamp);
		let origin = match first {
			Some(timestamp) => state.check_frame(
				neighbors.as_ref(),
				self.handle.info.start,
				self.handle
					.track
					.rescale_in(timestamp, self.handle.info.start)
					.expect("timestamp scale checked above"),
			)?,
			None => state.origin,
		};
		// A compressed group stores slices, compressed aside so a refused batch is untouched.
		let mut deflated = arrayvec::ArrayVec::<Bytes, N>::new();
		if let Some(flate) = &mut state.flate {
			deflated.extend(frames.filled().iter().map(|frame| flate.deflate(&frame.payload)));
		}
		let stored = match state.flate.is_some() {
			true => deflated.iter().map(|slice| slice.len() as u64).sum(),
			false => bytes,
		};
		// Room for the batch and its slots, or for as much of it as fits: its own front
		// sheds once committed.
		let slots = (count * size_of::<Entry>()) as u64;
		state.trim(stored.saturating_add(slots).min(MAX_CACHE_BYTES));

		// The last frame's tick, reused below so settling does not re-read the clock.
		let mut now = None;
		let mut latest: Option<Timestamp> = None;
		let mut deflated = deflated.into_iter();
		let created = super::clock::now();
		// Validation is done, so the batch is taken by value: a conflict below fails the group,
		// which the buffer need not survive, and moving each payload spares a refcount round trip.
		// Only shared canonical content can refuse a frame, so only a group holding it prepares
		// the whole batch before storing any; any other stores each frame as it goes.
		let canonical = state.content.is_some();
		let mut prepared = arrayvec::ArrayVec::<Entry, N>::new();
		for (index, frame) in frames.drain().enumerate() {
			let timestamp = self
				.handle
				.track
				.rescale_in(frame.timestamp, self.handle.info.start)
				.expect("timestamp scale checked above");
			let (payload, inflated) = match state.flate.is_some() {
				true => (
					deflated.next().expect("one slice per frame"),
					frame.payload.len() as u64,
				),
				false => (frame.payload, 0),
			};
			let mut entry = Entry::plain(
				Cached {
					timestamp,
					payload: payload.into(),
					created,
				},
				inflated,
			);
			latest = match (latest, timestamp.timed()) {
				(Some(latest), Some(timestamp)) => Some(latest.later(timestamp)),
				(latest, timestamp) => latest.or(timestamp),
			};
			if !canonical {
				now = state.commit(entry);
				continue;
			}
			if let Err(err) = state.canonicalize(state.next_index + index, &mut entry) {
				return Err(self.abort_conflict(state, err));
			}
			prepared.push(entry);
		}
		for entry in prepared {
			now = state.commit(entry);
		}
		// A batch past the tail on its own, payloads or slots, sheds its own front.
		state.trim(0);
		state.next_index = next_index;
		state.wrote = true;
		let bound = state.settle(origin);
		let first = if count > 0 {
			self.handle.alive.checked.store(true, Ordering::Relaxed);
			let first = self.handle.mark_started();
			self.advance_largest(&state);
			first
		} else {
			false
		};
		drop(state);
		// The group's lock is released first: indexing reads it back through its slot.
		if let Some(track) = &track {
			track.first_frame(self.handle.info.start, bound);
		}
		drop(track);
		if first {
			self.handle.reveal_started(producer);
		}

		self.handle.cache.settle(now);
		if let Some(latest) = latest {
			self.handle.cache.wakes().presented(latest);
		}
		self.stats.frames(count as u64);
		self.stats.bytes(stored);
		Ok(())
	}

	/// Create a frame with an upfront size and presentation timestamp, streamed in
	/// chunks. The returned [`frame::Producer`] takes this writer, so only one frame is
	/// open at a time; its [`finish`](frame::Producer::finish) hands the writer back.
	/// Use [`Self::write_frame`] for a frame already in one buffer.
	///
	/// The `timestamp` is converted into the parent track's timescale, so the scale you
	/// build it with doesn't have to match the track. A frame the group cannot take
	/// aborts the group with the error: [`Error::FrameTooLarge`] if the declared size
	/// exceeds 32 MiB, what a copy holds (refused before allocating),
	/// [`Error::TimestampMismatch`] if the timestamp can't be converted or falls below the
	/// previous frame's, or [`Error::Closed`] once the group finished.
	///
	/// The declared size is allocated up front while the frames in flight through the
	/// origin handle fit its budget, and grows with the bytes written past that, so a
	/// peer's declaration cannot commit memory it never sends.
	pub fn create_frame(self, frame: frame::Info) -> Result<frame::Producer> {
		self.create_object(frame.into())
	}

	/// [`Self::create_frame`] with the moq-transport object fields a relay forwards.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn create_object(mut self, frame: frame::Header) -> Result<frame::Producer> {
		let meter = self.chunk_meter(frame.inflated);
		// A metadata copy holds no payload, so nothing streams one into it.
		let opened = match self.handle.alive.meta {
			true => Err(Error::Unsupported),
			false => self.open_frame(frame),
		};
		let (info, buf, admission) = match opened {
			Ok(opened) => opened,
			Err(err) => {
				let _ = self.handle.abort(err.clone());
				return Err(err);
			}
		};
		Ok(frame::Producer::new(self, buf, info, admission).with_meter(meter))
	}

	/// The meter a streamed frame's chunks bump: none for a plain frame a compressed group
	/// compresses on commit, which counts its stored slice then, as `bytes` counts payload
	/// as stored.
	fn chunk_meter(&self, inflated: Option<u64>) -> stats::Meter {
		match self.handle.track.compressed() && inflated.is_none() {
			true => stats::Meter::default(),
			false => self.stats.clone(),
		}
	}

	/// Open `buf` as the in-flight frame, returning its header in the track's timescale.
	///
	/// Its bytes are charged to the cache as they are written, not here: the declared
	/// size is only a promise until they arrive.
	fn open_frame(&mut self, header: frame::Header) -> Result<(frame::Info, FrameBuf, Option<frame::Admission>)> {
		let frame = header.info;
		let timestamp = self.handle.track.rescale_in(frame.timestamp, self.handle.info.start)?;
		if frame.size > MAX_CACHE_BYTES || header.inflated.is_some_and(|inflated| inflated > MAX_CACHE_BYTES) {
			return Err(Error::FrameTooLarge);
		}
		// Only a compressed group takes a stored slice, and every frame a local producer
		// streams into one is plain until it commits.
		if header.inflated.is_some() && !self.handle.track.compressed() {
			return Err(Error::ProtocolViolation);
		}
		let scratch = self.handle.track.compressed() && header.inflated.is_none();

		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|track| track.read());
		let neighbors = track.as_ref().map(|track| track.neighbors(self.handle.info.start));
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let origin = state.check_frame(neighbors.as_ref(), self.handle.info.start, timestamp)?;
		// Only one frame is ever in flight, so the declared size is the most the cache
		// can grow by before the next check.
		let metadata_bytes = header.fields.as_ref().map_or(0, |fields| fields.heap());
		if !state.trim(frame.size.saturating_add(metadata_bytes)) {
			return Err(self.abort_too_large(state));
		}
		let (buf, admission) = match state.content.as_ref().filter(|_| !scratch) {
			Some(content) => {
				let key = Content::key(state.next_index, header.fields.as_deref(), state.wire().is_some());
				let row = content.row(
					Spec {
						key,
						size: frame.size,
						inflated: header.inflated,
					},
					Input::Stream(None),
					&state.charge,
					None,
				)?;
				let buf = row.fork();
				buf.bill_view(state.charge.extra());
				let admission = buf.admit(self.handle.cache.frames());
				(buf, admission)
			}
			None => FrameBuf::admitted(frame.size as usize, self.handle.cache.frames()),
		};
		let now = state.charge.record_write();
		state.partial = Some(Partial {
			timestamp,
			fields: header.fields,
			buf: buf.clone(),
			charged: 0,
			inflated: header.inflated,
			scratch,
		});
		if metadata_bytes > 0 {
			state.relay().bytes += metadata_bytes;
			state.charge.add(metadata_bytes);
		}
		let object_id = state
			.partial
			.as_ref()
			.and_then(|partial| partial.fields.as_ref())
			.map_or(state.next_index as u64, |fields| fields.id);
		let timed = self.handle.track.timescale.is_some();
		state.relayed(
			object_id,
			(next_index - 1) as u64,
			self.handle.info.start,
			timestamp,
			timed,
		);
		state.next_index = next_index;
		state.wrote = true;
		// Opening the frame is enough: the header carries the timestamp, so the group's
		// place in time is known before a single payload byte streams in.
		state.stamp(timestamp);
		let bound = state.settle(origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		drop(state);
		// The group's lock is released first: indexing reads it back through its slot.
		if let Some(track) = &track {
			track.first_frame(self.handle.info.start, bound);
		}
		drop(track);
		if first {
			self.handle.reveal_started(producer);
		}

		// With the group lock released (lock order is track then group), settle
		// eviction debt if enough has been written since the track last paid.
		self.handle.cache.settle(now);
		// An untimed frame presents nothing, so it can expire no read.
		if let Some(timestamp) = timestamp.timed() {
			self.handle.cache.wakes().presented(timestamp);
		}

		// Ingress payload: one frame opened; its bytes are counted per chunk as the
		// producer writes them.
		self.stats.frames(1);

		Ok((
			frame::Info {
				size: frame.size,
				timestamp,
			},
			buf,
			admission,
		))
	}

	/// Wake consumers parked on the group channel (called after a partial write).
	pub(super) fn frame_notify(&self) {
		// The chunk that was just written is charged, and is a write access: restart the
		// retention clock so a straggler group streaming a large frame isn't expired
		// mid-write. `charge_partial` takes `&mut`, which marks the guard modified: kio
		// only notifies on a mutably-accessed guard's release, and that notify is what
		// delivers the chunk to parked readers.
		let now = self
			.handle
			.state
			.write()
			.ok()
			.and_then(|mut state| state.charge_partial());
		// A long streamed frame also counts as track activity for the independent
		// expiry time gate.
		self.handle.cache.settle(now);
	}

	/// Commit the in-flight frame as a completed frame (called by [`frame::Producer::finish`]).
	pub(super) fn frame_commit(&mut self, frame: Cached) -> Result<()> {
		let mut state = modify(&self.handle.state)?;
		// Completing the frame charges whatever it wrote since the last notify, and is a
		// write access like any chunk, and the only one the payload is guaranteed to get:
		// the wire ingest defers its chunk notifications to the poll boundary, so a tail
		// that arrives and completes in one turn never reaches [`Self::frame_notify`].
		// Without this, a group whose payload streamed in across an idle gap would expire
		// the instant it finished.
		let mut now = state.charge_partial();
		let partial = state.partial.take();
		let mut frame = frame;
		let mut inflated = 0;
		if partial.as_ref().is_some_and(|partial| partial.scratch) {
			let flate = state.flate.as_mut().expect("scratch only opens on a compressed group");
			inflated = frame.payload.len() as u64;
			frame.payload = flate.deflate(&frame.payload.contiguous(0)).into();
			let size = frame.payload.len() as u64;
			// Admitted at its declared plain size, which the slice rarely passes.
			state.trim(size);
			state.cache += size;
			let charged = if state.content.is_none() { size } else { 0 };
			now = state.charge.add(charged);
			self.stats.bytes(size);
		} else if let Some(size) = partial.as_ref().and_then(|partial| partial.inflated) {
			// Declared when it opened.
			inflated = size;
		}
		// Stamped once readable, so a slow DEFLATE above counts against its lateness.
		frame.created = super::clock::now();
		let owner = partial
			.as_ref()
			.filter(|partial| !partial.scratch && state.content.is_some())
			.map(|partial| partial.buf.shared());
		let owned = owner.is_some();
		let fields = partial.and_then(|partial| partial.fields);
		let mut entry = Entry {
			owner: Mutex::new(owner),
			frame,
			fields,
			inflated,
			end: 0,
		};
		if !owned && state.content.is_some() {
			state.canonicalize(state.next_index - 1, &mut entry)?;
		}
		// The slot was reserved and charged by `charge_partial` above.
		state.push(entry);
		debug_assert_eq!(
			state.committed(),
			state.next_index,
			"the in-flight frame was the last opened"
		);
		self.advance_largest(&state);
		drop(state);

		// With the group lock released (lock order is track then group), settle
		// eviction debt and age idle content out, reusing the tick above.
		self.handle.cache.settle(now);
		Ok(())
	}

	/// Raise the track's largest to the last committed frame.
	fn advance_largest(&self, state: &GroupState) {
		self.handle.cache.advance_largest(track::Position {
			group: self.handle.info.start,
			frame: (state.committed() - 1) as u64,
		});
	}

	/// Give up the group because an in-flight frame couldn't complete (called by
	/// [`frame::Producer::abort`] / its drop), as [`Self::abort`] does.
	pub(super) fn frame_abort(&mut self) {
		self.handle.abort_unfinished(Error::Stream(StreamError::Cancel));
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn frame_abort_received(&mut self, err: Error) {
		let _ = self.handle.abort_received(err);
	}

	/// End the group whole at `end`, the exclusive end of its presentation in its track's
	/// timescale, returning the [`Finished`] group: no more frames can be written, but it can
	/// still be read or aborted.
	///
	/// A finished group's own end bounds how long it stays fresh, so the last group of a
	/// paused or finished track ages out without a successor (see
	/// [`track::Info::max_age`]). Its span, from its start to `end`, holds no other group's
	/// start, so no successor may start before `end`. An `end` below the group's start or
	/// below any of its frames' timestamps is [`Error::TimestampMismatch`], which aborts the
	/// group; one equal to either is a group that presents no further. Fails with the abort
	/// error if the group was already aborted.
	pub fn finish_at(self, end: u64) -> Result<Finished> {
		if let Err(err) = self.check_end(end) {
			let _ = self.handle.close_aborted(err.clone());
			return Err(err);
		}
		self.end(Some(end))
	}

	/// Whether [`Self::finish_at`] takes `end`: [`Error::TimestampMismatch`] below the
	/// group's start or below its highest frame timestamp, in its track's timescale.
	pub(crate) fn check_end(&self, end: u64) -> Result<()> {
		let highest = match self.handle.state.read().timeline {
			Timeline::Timed { latest, .. } => latest.value(),
			Timeline::Empty | Timeline::Untimed => 0,
		};
		match end < self.start.max(highest) {
			true => Err(Error::TimestampMismatch),
			false => Ok(()),
		}
	}

	/// End the group without saying where it ends, returning the [`Finished`] group: every
	/// frame written still reaches its readers, but they can't tell the group is whole, since
	/// only [`Self::finish_at`] declares the end a media reader checks against.
	/// What a producer that doesn't know its group's end calls, and how a relay ends a
	/// group that expired or arrived partial. Fails with the abort error if the group was
	/// already aborted.
	pub fn finish(self) -> Result<Finished> {
		self.end(None)
	}

	fn end(self, end: Option<u64>) -> Result<Finished> {
		let mut state = modify(&self.handle.state)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let fin = state.next_index;
		state.outcome = Outcome::Finished(fin, end);
		// No frame follows to compress.
		let original_fin = state.range_end.is_none().then_some(fin);
		// Finished short of its transport bound, a bounded copy reached the group's own end too.
		let whole = state.range_end.is_none_or(|bound| fin < bound);
		state.charge.finish(whole);
		if let Some(content) = &state.content {
			content.siblings.update(&state.charge);
		}
		if let Some(flate) = &mut state.flate {
			flate.finish(original_fin);
		}
		let first = self.handle.mark_started();
		drop(state);
		// An empty group counts as content once it ends.
		if first {
			self.handle.reveal_started(None);
		}
		// A finished group can no longer raise the track's largest, which may end its stream.
		// A copy a transport bound cut short finished only its own range.
		if original_fin.is_some() {
			self.handle.cache.finish_largest(self.start);
		}
		Ok(Finished {
			handle: self.handle.clone(),
		})
	}

	/// Give up this copy of the group for now: its readers end with [`StreamError::Cancel`],
	/// and the track stops caching it at once as if it were evicted, though an end declared
	/// above it settles clean only once the group is created again whole, skipped, or dropped.
	/// Dropping the writer ends readers the same way but leaves the slot for a later
	/// scan, so prefer this. A reader still owed it asks the track's [`track::Requests`]
	/// for it again, or reads it as not found once no handler is left to serve it. Use
	/// [`Self::skip`] for a group that will never exist.
	pub fn abort(self) {
		if self.handle.abort_unfinished(Error::Stream(StreamError::Cancel)) {
			self.handle.abandoned();
		}
	}

	/// Give up the group for good: it will never be produced. Its readers end with
	/// [`StreamError::Skip`], its cached frames are freed, and the track records its start
	/// skipped, as [`track::Requests::skip_groups`] does: creating it again is refused with
	/// [`Error::Skipped`], and a relay serving the track forwards the skip. A no-op once the copy
	/// already ended, such as by eviction, as in JS.
	pub fn skip(self) {
		if self.handle.abort_unfinished(Error::Stream(StreamError::Skip))
			&& let Some(track) = self.handle.cache.track()
		{
			track::TrackState::skip_group(&track, self.start);
		}
	}

	/// Abort a write that shedding the front could not make room for, holding the lock
	/// already taken for that write so nothing else lands in between.
	fn abort_too_large(&self, state: kio::Mut<'_, GroupState>) -> Error {
		self.handle.commit_abort(state, Error::GroupTooLarge);
		Error::GroupTooLarge
	}

	/// Fail the group with a whole frame that another copy of it holds differently. A
	/// compressed group already took the frame into its history, which no reader gets.
	fn abort_conflict(&self, state: kio::Mut<'_, GroupState>, err: Error) -> Error {
		self.handle.commit_abort(state, err.clone());
		err
	}

	/// Resolves once a reader holds the group and the next frame, described by `frame`, fits
	/// within 16 MB past the end of the last frame its fastest reader took, so a local writer
	/// runs no further ahead than the live tail keeps behind that reader.
	///
	/// Ready once the group is closed, so the next write surfaces why. A reader that took
	/// every committed frame is waiting on the writer, so it never holds the writer back, even
	/// for a frame larger than the window, and one whose next frame was shed has fallen off
	/// the group and is not waited on. Writing without waiting never fails: the group sheds
	/// its front instead.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_ready(&self, waiter: &kio::Waiter, frame: &frame::Info) -> Poll<()> {
		ready!(self.poll_paced(waiter, frame.size, super::pace::AHEAD));
		// A closed group reports `Closed`, which is ready too.
		self.handle.state.poll_wanted_changed(waiter, false).map(|_| ())
	}

	/// Poll until the writer may take more from upstream, `partial` bytes into a frame
	/// it has not committed: until it is at most `window` bytes past the end of the last
	/// frame its fastest reader took. Ingest passes its stream's receive credit (see
	/// [`super::pace::window`]); a local writer passes [`super::pace::AHEAD`].
	///
	/// Ready at once while no reader is owed the group (see [`Handle::poll_unowed`]), so a
	/// group nobody watches keeps writing and sheds its front, and once it is closed, so the
	/// next write surfaces why.
	/// A reader that took every committed frame is waiting on the writer, so a frame
	/// larger than the window never stalls it, and one whose next frame was shed has
	/// fallen off the group and is not waited on.
	///
	/// A session's ingest waits on this; a local writer waits on [`Self::poll_ready`].
	pub(crate) fn poll_paced(&self, waiter: &kio::Waiter, partial: u64, window: u64) -> Poll<()> {
		let pace = &self.handle.alive.pace;
		if !pace.ahead(partial, window) {
			return Poll::Ready(());
		}
		// Either wakes the writer: nobody left to read the rest, or the group closing.
		if self.handle.poll_unowed(waiter).is_ready() || self.handle.state.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		match pace.paced(pace.park(waiter), partial, window) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// How many more bytes the writer, `partial` bytes into a frame it has not committed, may
	/// take before [`Self::poll_paced`] holds it at `window`, or `None` once nothing would;
	/// see [`super::pace::Pace::room`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn room(&self, partial: u64, window: u64) -> Option<u64> {
		if self.handle.state.is_closed() {
			return None;
		}
		self.handle.alive.pace.room(partial, window, || self.handle.owed())
	}

	/// The non-writing observer used by the cache and built-in sessions.
	// Sessions need an abortable observer while public callers use Demand.
	pub(crate) fn handle(&self) -> Handle {
		self.handle.clone()
	}

	/// One past the index of the last frame written (completed or in-flight), which is
	/// also the index the next frame will get.
	///
	/// Counts any frames the group started past, so it's the group's
	/// logical length rather than the number of frames this handle holds.
	pub fn frame_count(&self) -> usize {
		self.handle.frame_count()
	}

	/// The highest timestamp written so far, or `None` before a timed frame.
	///
	/// A group's timestamps never decrease, so a timed frame below it is refused.
	pub fn latest(&self) -> Option<Timestamp> {
		match self.handle.state.read().timeline {
			Timeline::Timed { latest, .. } => Some(latest),
			_ => None,
		}
	}

	/// Create a new consumer for the group.
	pub fn consume(&self) -> Consumer {
		self.handle.consume()
	}

	/// Resolves once the group's outcome is final: `Ok` once finished, or the abort error,
	/// including eviction.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.handle.poll_closed(waiter)
	}

	/// Watch reader demand without keeping the group alive, such as for a paced flight to see
	/// its riders leave. [`track::FillGroups::poll_unwanted`] resolves as soon as readers take the group.
	pub fn demand(&self) -> Demand {
		self.handle.demand()
	}
}

/// A group whose writer [finished](Producer::finish) it: every frame is written, and it can
/// still be read or aborted, but not written to.
///
/// Dropping it leaves the group finished.
///
/// ```compile_fail,E0599
/// # fn cannot_write(group: moq_net::group::Finished) {
/// group.write_frame(moq_net::frame::Frame::new(moq_net::Timestamp::ZERO, b"late".as_slice())).unwrap();
/// # }
/// ```
pub struct Finished {
	handle: Handle,
}

impl std::ops::Deref for Finished {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.handle.info
	}
}

impl Finished {
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn handle(&self) -> Handle {
		self.handle.clone()
	}

	/// The number of frames the group holds, counting any it started past.
	pub fn frame_count(&self) -> usize {
		self.handle.frame_count()
	}

	/// Create a new consumer for the group.
	pub fn consume(&self) -> Consumer {
		self.handle.consume()
	}
}

impl Handle {
	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.state.read().wire().cloned()
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_wire(&self, mut wire: Wire) -> Result<()> {
		let mut state = modify(&self.state)?;
		// A head adopted before the header arrived holds the objects below the stream's.
		if let Some(first_object) = state.adopted {
			wire.first_object = first_object;
			wire.first_id = state.offset as u64;
			wire.last = wire.last.or((state.next_index as u64).checked_sub(1));
		}
		state.relay().wire = Some(wire);
		Ok(())
	}

	#[cfg(feature = "async")]
	pub(crate) fn mark_gap(&self, id: u64, gap: Option<u64>) -> Result<()> {
		if gap.is_some_and(|gap| gap > id) {
			return Err(Error::MalformedTrack);
		}
		let mut state = modify(&self.state)?;
		let offset = state.offset as u64;
		// Called before the frame carrying `id` is written, so it lands here.
		let next = state.next_index as u64;
		if let Some(wire) = state.wire_mut() {
			let missing = match wire.last {
				None => id.checked_sub(offset).ok_or(Error::MalformedTrack)?,
				Some(prior) => id
					.checked_sub(prior)
					.and_then(|step| step.checked_sub(1))
					.ok_or(Error::MalformedTrack)?,
			};
			if wire.last.is_some() && gap.is_some_and(|gap| gap > missing) {
				return Err(Error::MalformedTrack);
			}
			// A first object's gap may also cover IDs below where this copy starts. Timestamp
			// Object IDs skip the ticks between frames with no Prior Object ID Gap, so a FETCH
			// judges such a copy's missing head by its first ID instead (`ietf::publisher`).
			if self.track.timescale.is_none() && missing > 0 && gap.is_none_or(|gap| gap < missing) {
				wire.hole.get_or_insert(next);
			}
		}
		Ok(())
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_end_object(&self, fields: super::object::Fields) -> Result<()> {
		let mut state = modify(&self.state)?;
		if state.outcome.frames().is_some() || state.relay.as_ref().is_some_and(|relay| relay.end_object.is_some()) {
			return Err(Error::MalformedTrack);
		}
		let bytes = fields.heap();
		if !state.trim(bytes) {
			return Err(Error::GroupTooLarge);
		}
		state.charge.add(bytes);
		let relay = state.relay();
		relay.bytes += bytes;
		if let Some(wire) = &mut relay.wire {
			relay.last_before_end = wire.last;
			wire.last = Some(fields.id);
		}
		relay.end_object = Some(Arc::new(fields));
		Ok(())
	}

	/// Whether `reader` may ride this copy at its frame: it holds the frame, no further
	/// than [`ADMIT`] behind the end of the last frame its fastest reader took, so the
	/// front shedding as the writer runs a whole window ahead still leaves it in place.
	pub(super) fn admits(&self, reader: &Consumer) -> bool {
		let index = reader.cursor.index;
		let state = self.state.read();
		// Frames adopted below the log sit off this copy's pace scale.
		if state.outcome.error().is_some() || (index as u64) < state.log.base() {
			return false;
		}
		// A plain read of a compressed copy inflates its frame from every slice since the
		// last one inflated, which must all still be held, from frame 0.
		if let Some(plain) = state.plain(reader.cursor.raw)
			&& (state.offset != 0
				|| plain.len.load(Ordering::Acquire).min(index) < state.held()
				|| plain.shed_past(index))
		{
			return false;
		}
		let start = match state.log.get(index as u64) {
			Some(entry) => entry.end - entry.cost(),
			None if index == state.committed() => state.pace.written(),
			None => return false,
		};
		state.pace.read().saturating_sub(start) <= ADMIT
	}

	/// One past the last frame this copy committed: how far its writer got.
	pub(super) fn committed(&self) -> usize {
		self.state.read().committed()
	}

	/// Whether `reader` reads this copy.
	pub(super) fn is_read_by(&self, reader: &Consumer) -> bool {
		Arc::ptr_eq(&self.alive, &reader.cursor.alive)
	}

	/// Whether `other` is a handle of this same copy.
	pub(super) fn is_copy(&self, other: &Handle) -> bool {
		Arc::ptr_eq(&self.alive, &other.alive)
	}

	/// Abort the group without taking ownership of its writer.
	// Sessions cancel a group while its writer is in a frame.
	pub(crate) fn abort(&self, err: Error) -> Result<()> {
		self.close_aborted(err)?;
		self.abandoned();
		Ok(())
	}

	/// Abort the group with the error its stream was reset with, as [`Abort::Received`]. A
	/// reset with [`StreamError::Skip`] is the publisher's word that the group will never
	/// exist, so the track records it skipped, as [`Producer::skip`] does.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort_received(&self, err: Error) -> Result<()> {
		let skipped = matches!(err, Error::Stream(StreamError::Skip));
		self.close_aborted(Abort::Received(err))?;
		match skipped {
			true => {
				if let Some(track) = self.cache.track() {
					track::TrackState::skip_group(&track, self.start);
				}
			}
			false => self.abandoned(),
		}
		Ok(())
	}

	/// Tell the track this copy was given up for now, so it reclaims the slot at once: a
	/// reader owed it misses it now rather than once a scan reclaims it. Takes the track lock,
	/// so never from a path that may already hold it, as `Drop for Producer` may.
	fn abandoned(&self) {
		if let Some(track) = self.cache.track() {
			track::TrackState::abandon_group(&track, self.start);
		}
	}

	/// Abort the group with `err` unless it already holds every frame: the publisher gave
	/// up a group still arriving, while one that finished here stays whole.
	// Sessions cancel an unfinished FETCH while its writer belongs to its data stream.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort_open(&self, err: Error) {
		self.abort_unfinished(err);
	}

	/// [`abort_open`](Self::abort_open) for a drop the subscription delivering it reported, as
	/// [`Abort::Received`]: a policy code it names is the publisher's word on the group, not
	/// this node's cache policy, so the copy lends its frames on.
	pub(super) fn abort_dropped(&self, err: Error) {
		self.abort_unfinished(Abort::Received(err));
	}

	/// Abort the copy unless it already ended, returning whether it did.
	fn abort_unfinished(&self, abort: impl Into<Abort>) -> bool {
		if let Ok(state) = self.state.write()
			&& state.outcome.frames().is_none()
		{
			self.commit_abort(state, abort);
			return true;
		}
		false
	}

	pub(super) fn content(&self) -> Option<Arc<Content>> {
		self.state.read().content.clone()
	}

	pub(super) fn activate_content(&self) -> Result<Option<Arc<Content>>> {
		let Ok(mut state) = self.state.write() else {
			return Ok(None);
		};
		if state.outcome.error().is_some() {
			return Ok(None);
		}
		if let Some(content) = &state.content {
			return Ok(Some(content.clone()));
		}
		let content = Content::new(&state.charge, state.flate.as_ref().map(|flate| flate.plain.clone()));
		content.attach(&state.charge);
		state.content = Some(content.clone());
		let loaded = (|| -> Result<()> {
			let entries: Vec<_> = state.entries(state.held(), state.committed()).cloned().collect();
			for (index, entry) in (state.held()..).zip(entries) {
				let key = Content::key(index, entry.fields.as_deref(), state.wire().is_some());
				let transferred = state.charge.transfer(entry.frame.payload.len() as u64);
				let shared = content.row(
					Spec {
						key,
						size: entry.frame.payload.len() as u64,
						inflated: state.flate.as_ref().map(|_| entry.inflated),
					},
					Input::Whole(entry.frame.payload),
					&state.charge,
					Some(transferred),
				)?;
				*state
					.entry(index)
					.expect("entry remains under the group guard")
					.owner
					.lock()
					.unwrap_or_else(PoisonError::into_inner) = Some(shared);
			}
			if state.partial.as_ref().is_some_and(|partial| !partial.scratch) {
				let partial = state.partial.as_ref().expect("checked above");
				let key = Content::key(state.next_index - 1, partial.fields.as_deref(), state.wire().is_some());
				let (buf, inflated, charged) = (partial.buf.clone(), partial.inflated, partial.charged);
				let transferred = state.charge.transfer(charged);
				buf.bill_view(state.charge.extra());
				content.row(
					Spec {
						key,
						size: buf.size() as u64,
						inflated,
					},
					Input::Stream(Some(buf)),
					&state.charge,
					Some(transferred),
				)?;
			}
			Ok(())
		})();
		if let Err(err) = loaded {
			self.commit_abort(state, err.clone());
			return Err(err);
		}
		Ok(Some(content))
	}

	pub(super) fn register_content(&self, contents: &Contents) {
		let state = self.state.read();
		if let Some(content) = &state.content {
			contents.insert(self.start, content, &state.charge);
		}
	}

	pub(super) fn share_content(&self, content: Arc<Content>) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		debug_assert!(state.partial.is_none() && state.next_index == state.offset);
		let plain = content.attach(&state.charge);
		if let Some(old) = state.content.replace(content) {
			old.detach(Error::Dropped);
		}
		if let (Some(flate), Some(plain)) = (&mut state.flate, plain) {
			flate.plain = plain;
		}
	}

	pub(super) fn same_content(&self, other: &Self) -> bool {
		match (self.content(), other.content()) {
			(Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
			_ => false,
		}
	}

	/// Shed whole frames from the front toward `debt`, freeing at most about `cap`, and
	/// return the bytes freed: see [`GroupState::shed`]. Takes the group's lock, under the
	/// track's.
	pub(super) fn shed(&self, debt: u64, cap: u64) -> u64 {
		match self.state.write() {
			Ok(mut state) => state.shed(debt, cap),
			Err(_) => 0,
		}
	}

	/// Shed like [`Self::shed`] while the group still grows: a finished live edge is pinned,
	/// what a new reader starts from.
	pub(super) fn shed_growing(&self, debt: u64, cap: u64) -> u64 {
		match self.state.write() {
			Ok(mut state) if state.outcome.frames().is_none() => state.shed(debt, cap),
			_ => 0,
		}
	}

	/// Shed every frame this copy holds, as [`GroupState::shed_all`] does. A frame still
	/// arriving cannot be shed, so a copy holding one is aborted with `Error::Stream(StreamError::Evicted)`
	/// instead: only a publisher leaving frames unfinished loses the group itself.
	pub(super) fn shed_all(&self) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		state.shed_all();
		if state.arriving() {
			self.commit_abort(state, Abort::Evicted);
		}
	}

	/// Shed the frames this copy's fastest reader took, see [`GroupState::shed_taken`]. A copy
	/// no reader holds keeps the rest: one not yet handed out is still owed downstream.
	pub(super) fn shed_taken(&self) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		state.shed_taken(self.alive.pace.read());
	}

	pub(super) fn delivery_size(&self) -> u64 {
		let state = self.state.read();
		state.charge.size()
			+ state
				.flate
				.as_ref()
				.and_then(|flate| flate.release.as_ref())
				.map_or(0, |release| release.bill.size())
			+ state.partial.as_ref().map_or(0, |partial| partial.buf.view_size())
	}

	/// Adopt the frames of `head` below where this copy starts, so it holds the group
	/// from `head`'s start, as if this route had delivered them.
	///
	/// A no-op unless `head` starts below this copy and reaches it, the copy shed nothing,
	/// and the frames fit beside its live tail. Readers keep their positions, since frames keep their indices. A
	/// compressed group adopts only a compressed head, taking its inflated sizes beside the
	/// slices, so its plain readers inflate from the adopted frames.
	pub(super) fn adopt_head(&self, head: &Head) {
		if let Some(adopted) = self.take_head(head) {
			self.settle_head(adopted);
		}
	}

	/// The part of [`Self::adopt_head`] that touches only this group, so a track can run it
	/// under its own lock before any reader sees the group: then [`Self::settle_head`], with
	/// that lock released.
	pub(super) fn take_head(&self, head: &Head) -> Option<Adopted> {
		let Ok(mut state) = self.state.write() else {
			return None;
		};
		let offset = state.offset;
		let reaches = head.start.saturating_add(head.entries.len()) >= offset;
		let same_form = head.compressed == state.flate.is_some() && head.meta == state.meta;
		// A copy that shed its front holds no run from `offset` for the head to precede.
		let shed = state.held() != offset;
		if state.outcome.error().is_some() || state.sparse() || !same_form || shed || head.start >= offset || !reaches {
			return None;
		}
		let count = offset - head.start;
		let entries = &head.entries[..count];
		let payload: u64 = entries.iter().map(|entry| entry.frame.payload.len() as u64).sum();
		let metadata: u64 = entries
			.iter()
			.filter_map(|entry| entry.fields.as_ref())
			.map(|fields| fields.heap())
			.sum();
		// Only a head that fits beside the live tail with both their slots, which nothing is
		// shed to make room for.
		let slots = state.slots() + (count * size_of::<Entry>()) as u64;
		if state.tail().saturating_add(payload + metadata + slots) > MAX_CACHE_BYTES {
			return None;
		}
		let mut adopted = Vec::with_capacity(count);
		for (index, entry) in (head.start..).zip(entries) {
			let mut entry = entry.clone();
			if state.canonicalize(index, &mut entry).is_err() {
				return None;
			}
			// Below the log, so off this copy's pace scale: taking it reports nothing.
			entry.end = 0;
			adopted.push(entry);
		}
		// Below the log's first frame, so these never enter it: readers find them here.
		let before = state.front.capacity();
		state.front.reserve(count);
		let growth = ((state.front.capacity() - before) * size_of::<Entry>()) as u64;

		for entry in adopted.into_iter().rev() {
			state.front.push_front(entry);
		}
		if metadata > 0 {
			state.relay().bytes += metadata;
		}
		state.offset = head.start;
		state.cache += payload;
		let start = entries.iter().find_map(|entry| entry.frame.timestamp.timed());
		let head_latest = entries
			.iter()
			.filter_map(|entry| entry.frame.timestamp.timed())
			.reduce(Timestamp::later);
		state.timeline = match (state.timeline, start) {
			(Timeline::Timed { latest, .. }, Some(start)) => Timeline::Timed {
				start,
				latest: latest.later(head_latest.unwrap_or(start)),
			},
			(Timeline::Empty, Some(start)) => Timeline::Timed {
				start,
				latest: head_latest.unwrap_or(start),
			},
			(Timeline::Empty, None) => Timeline::Untimed,
			(timeline, _) => timeline,
		};
		state.adopted = Some(head.first_object);
		if let Some(relay) = state.relay.as_mut()
			&& let Some(wire) = &mut relay.wire
		{
			wire.first_object = head.first_object;
			wire.first_id = head.start as u64;
			wire.last = wire.last.or(Some(offset as u64 - 1));
			// A terminal object held before any frame leaves the head's last as the newest data.
			if relay.end_object.is_some() {
				relay.last_before_end = relay.last_before_end.or(Some(offset as u64 - 1));
			}
		}
		let first = self.mark_started();
		let extra = metadata + growth + if state.content.is_none() { payload } else { 0 };
		Some(Adopted {
			now: state.charge.add(extra),
			latest: head_latest,
			first,
		})
	}

	/// Settle a head [`Self::take_head`] adopted with the track and the cache: the group
	/// counts as content now, as a first frame would make it.
	pub(super) fn settle_head(&self, adopted: Adopted) {
		if adopted.first {
			self.reveal_started(None);
		}
		self.cache.settle(adopted.now);
		if let Some(latest) = adopted.latest {
			self.cache.wakes().presented(latest);
		}
	}

	/// One past the index of the last frame written (completed or in-flight), which is
	/// also the index the next frame will get.
	///
	/// Counts any frames the group started past, so it's the group's
	/// logical length rather than the number of frames this handle holds.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn frame_count(&self) -> usize {
		self.state.read().next_index
	}

	/// Whether this copy stores compressed slices; see [`Producer::compressed`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.track.compressed() && !self.alive.meta
	}

	/// Whether this is a metadata copy, holding each frame's header alone.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn is_meta(&self) -> bool {
		self.alive.meta
	}

	/// The newest object's ID, by its moq-transport object ID when the group carries one,
	/// else its frame index; `None` before the first frame. A terminal object does not
	/// count: a publisher's Largest never names the END_OF_GROUP it sends past the last.
	pub(crate) fn last_data_object(&self) -> Option<u64> {
		self.state.read().last_data_object()
	}

	/// Cap the group at `frames`, for a track end inside it, or lift the cap with `None`:
	/// later writes past the cap are [`Error::Closed`]. A frame already at or past the cap is
	/// [`Error::ProtocolViolation`]. An aborted group gets no more frames, so it takes no cap.
	pub(super) fn limit(&self, frames: Option<u64>) -> Result<()> {
		let Ok(mut state) = self.state.write() else {
			return Ok(());
		};
		let frames = frames.map(|frames| usize::try_from(frames).unwrap_or(usize::MAX));
		if frames.is_some_and(|frames| state.next_index > frames) {
			return Err(Error::ProtocolViolation);
		}
		state.limit = frames;
		Ok(())
	}

	/// Abort with `err` only while nothing consumes the group, returning whether it is
	/// closed. Consumer creation and the check share a lock, so a reader arriving after
	/// [`poll_unwanted`](Self::poll_unwanted) keeps the group alive instead of reading the abort.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort_unwanted(&self, err: Error) -> bool {
		match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				self.commit_abort(guard, err);
				true
			}
			kio::Unwanted::Closed => true,
			kio::Unwanted::Wanted => false,
		}
	}

	pub(super) fn close_aborted(&self, abort: impl Into<Abort>) -> Result<()> {
		self.commit_abort(modify(&self.state)?, abort);
		Ok(())
	}

	fn commit_abort(&self, mut guard: kio::Mut<'_, GroupState>, abort: impl Into<Abort>) {
		let abort = abort.into();
		let err = abort.error();
		let policy = !matches!(abort, Abort::Received(_))
			&& matches!(
				err,
				Error::Stream(StreamError::Old) | Error::Timeout | Error::Stream(StreamError::Evicted)
			);
		// Cache policy frees the frames, as does an oversized group whichever write found it,
		// and a skip, which no copy of the group follows; a copy that failed or was given up
		// lends them on.
		let salvage = !policy && !matches!(err, Error::GroupTooLarge | Error::Stream(StreamError::Skip));
		let fall = match guard.outcome {
			// A finished group's outcome is settled: an abort only releases its cache.
			Outcome::Finished(..) => Fall::Released,
			_ if policy => Fall::Released,
			_ => Fall::Abandoned,
		};
		guard.outcome = match guard.outcome {
			Outcome::Finished(frames, end) => Outcome::Released(frames, end, abort),
			_ => Outcome::Aborted(abort),
		};
		// After the outcome exists, so a scan reading the mirror never hides a live group.
		// The group lock admits one abort, so this is the only store.
		self.alive.fall.store(fall as u8, Ordering::Release);
		guard.release(salvage);
		guard.close();
	}

	/// Whether the group has been aborted (including pool eviction). The track's
	/// read paths treat an aborted cached group as absent.
	///
	/// Reads the mirror rather than the group's state, so a track scan holding the
	/// track lock never takes the group's. Monotone, and only ever conservative: a
	/// concurrent abort can still read as live for the length of [`Self::abort`],
	/// which hands out a group whose consumer then surfaces the abort.
	pub(crate) fn is_aborted(&self) -> bool {
		self.alive.fall() != Fall::Live
	}

	/// Whether the group was aborted only to free its cache, by cache policy or after it
	/// finished, rather than failed. Reads the mirror, like [`Self::is_aborted`].
	pub(super) fn is_released(&self) -> bool {
		self.alive.fall() == Fall::Released
	}

	/// This group as [`Detached`], for the track to end once it stops caching it.
	pub(super) fn detach(&self) -> Detached {
		Detached {
			state: SendCell::new(self.state.downgrade()),
			info: self.info,
			track: self.track.clone(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
		}
	}

	/// This group's [`Fate`], readable after the group and its frames are gone.
	pub(super) fn fate(&self) -> Fate {
		Fate(self.alive.clone())
	}

	/// Whether a transport-bounded copy may answer these requested frames.
	pub(super) fn covers(&self, frames: Bounds) -> bool {
		let state = self.state.read();
		state.outcome.error().is_none()
			&& state.offset as u64 <= frames.start
			&& match (state.range_end, frames.end) {
				(None, _) => true,
				(Some(cap), Some(end)) => end <= cap as u64,
				(Some(_), None) => false,
			}
	}

	/// Whether the writer finished this copy holding every frame in `frames`: what it wrote,
	/// not its transport cap, reaches `frames.end`, or the group's end when that is `None`.
	pub(super) fn finished_holding(&self, frames: Bounds) -> bool {
		let state = self.state.read();
		let Some(written) = state.outcome.frames() else {
			return false;
		};
		state.outcome.error().is_none()
			&& state.offset as u64 <= frames.start
			&& match frames.end {
				None => state.range_end.is_none(),
				Some(end) => written as u64 >= end,
			}
	}

	/// Mark this copy as back-cut at its current frame count (e.g., a lite-07 stream closed
	/// with bare FIN at a Position End without GROUP_END), so whole-group fetches do not treat
	/// it as covering frames past its current end.
	#[cfg(feature = "async")]
	pub(crate) fn bound_back(&self) {
		if let Ok(mut state) = modify(&self.state)
			&& state.range_end.is_none()
		{
			state.range_end = Some(state.next_index);
		}
	}

	/// Whether this copy was cut short at the back by its transport request.
	pub(super) fn back_cut(&self) -> bool {
		self.state.read().range_end.is_some()
	}

	/// Whether the writer finished this copy, which a transport bound may end short of the
	/// group's end.
	pub(super) fn is_settled(&self) -> bool {
		self.state.read().outcome.frames().is_some()
	}

	/// Where the group ends in its track's timescale, once its producer finished it whole
	/// (see [`Producer::finish_at`]).
	pub(crate) fn end(&self) -> Option<u64> {
		match self.state.read().outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			_ => None,
		}
	}

	/// Whether the group was finished: it holds every frame it will ever have.
	pub(crate) fn is_finished(&self) -> bool {
		{
			let state = self.state.read();
			state.outcome.frames().is_some() && state.range_end.is_none()
		}
	}

	/// The index of the first frame this group still holds, or `None` once it has been
	/// aborted. Non-zero when the group started later (see [`Self::start_at`]); a reader
	/// positioned below it fetches the frames it lacks or fails with [`Error::Lagged`].
	///
	/// One guard for both halves, deliberately. The track asks this to decide whether a
	/// cached slot can still answer a request, and reading the abort and the offset
	/// separately lets the abort land between them: the slot reads live, then hands
	/// back an offset it only has because it is dead. The mirror
	/// ([`Self::is_aborted`]) is for scans that ask about the abort alone.
	pub(super) fn live_first_frame(&self) -> Option<usize> {
		let state = self.state.read();
		state.outcome.error().is_none().then_some(state.offset)
	}

	/// One past the last frame committed to an unfinished group, when that is past its
	/// first: where a replacement route resumes. `None` once the group is finished, or
	/// while it holds nothing a replacement could continue.
	///
	/// The *committed* count, not the written one: a route dying midway through a
	/// chunked frame leaves that frame unusable, so the replacement has to send it
	/// again rather than start after it. Answered under one guard so the count can't be
	/// weighed against an offset from a different moment.
	///
	/// An aborted group still answers: readers that already consumed its head want the
	/// tail, and the count outlives the released cache.
	pub(super) fn resume_frame(&self) -> Option<usize> {
		let state = self.state.read();
		if (state.outcome.frames().is_some() && state.range_end.is_none()) || state.sparse() {
			return None;
		}
		(state.committed() > state.offset).then_some(state.committed())
	}

	/// Whether `other` is a handle to this same group.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Whether the group opened its first frame or finished, so the track counts it as
	/// content. An aborted group is not content either way.
	///
	/// Reads the mirror rather than the group's state, so a track scan holding the track
	/// lock never takes the group's.
	pub(super) fn is_started(&self) -> bool {
		self.alive.started.load(Ordering::Acquire)
	}

	/// Record the first frame opening or the group finishing under the group lock, before
	/// dropping the guard wakes `poll_started`. Returns `true` the first time, telling the
	/// caller to notify the track with [`Self::reveal_started`] once the group lock is released.
	fn mark_started(&self) -> bool {
		!self.alive.started.swap(true, Ordering::Release)
	}

	/// The first frame opened or the group finished: tell the track once, so it re-judges
	/// the reads that skipped this group while it was frameless. Called with the group
	/// lock released, since the track's is taken first.
	///
	/// `track` is the track a first frame already reached, so stamping a group upgrades
	/// its link once.
	fn reveal_started(&self, track: Option<kio::Producer<track::TrackState>>) {
		let Some(track) = track.or_else(|| self.cache.track()) else {
			return;
		};
		let answers = track.read().reveal(self);
		if answers && let Ok(mut state) = track.write() {
			state.shown(self.start);
		}
	}

	/// Where the group starts in presentation time: its first frame's timestamp, or
	/// `None` while no frame has been opened or when that frame is untimed.
	///
	/// Stamped once, when the group's first frame arrives, so it measures the group's
	/// place in the media timeline rather than when it happened to be delivered. That
	/// is what lets the track tell a burst of old content apart from live content (see
	/// [`track::Subscriber`]).
	///
	/// `None` for a group accepted unverified below the track's eviction watermark too:
	/// nothing proves where it starts, so it drives no media-time expiry.
	pub(super) fn timestamp(&self) -> Option<Timestamp> {
		let state = self.state.read();
		match state.timeline {
			Timeline::Timed { start, .. } if state.origin != Origin::Unverified => Some(start),
			_ => None,
		}
	}

	/// The start this group lends its neighbors' rewind check: its first frame's timestamp,
	/// once frame 0 was checked to fit between theirs.
	pub(super) fn bound(&self) -> Option<Timestamp> {
		let state = self.state.read();
		match state.timeline {
			Timeline::Timed { start, .. } if state.origin == Origin::Bound => Some(start),
			_ => None,
		}
	}

	/// Highest PTS among this group's timed frames, or `None` while it is empty or untimed.
	///
	/// The newest servable group's highest PTS drives presentation-time drift.
	/// Decode-order B-frames cannot move that edge backwards.
	pub(super) fn latest(&self) -> Option<Timestamp> {
		let state = self.state.read();
		match state.timeline {
			Timeline::Timed { latest, .. } if state.origin != Origin::Unverified => Some(latest),
			_ => None,
		}
	}

	/// The group's full cached footprint (payload plus fixed overhead, and a compressed
	/// group's inflated copy as far as it is built), used by the track to size this group
	/// as an eviction victim.
	pub(super) fn cache_size(&self) -> u64 {
		let state = self.state.read();
		state.charge.size()
			+ state
				.flate
				.as_ref()
				.and_then(|flate| flate.release.as_ref())
				.map_or(0, |release| release.bill.size())
			+ state.content.as_ref().map_or_else(
				|| state.flate.as_ref().map_or(0, |flate| flate.plain.bill.size()),
				|content| content.size(),
			) + state.partial.as_ref().map_or(0, |partial| partial.buf.view_size())
	}

	/// Whether the payload cached after the first frame exceeds `ratio` times the first
	/// frame: what [`track::Info::refresh`] judges a join by. A group holding no first
	/// frame (one started past it, or not written yet) has nothing to compare against,
	/// unless it shed it, which a joiner could only read as `Error::Stream(StreamError::Evicted)`.
	pub(super) fn over_refresh(&self, ratio: u32) -> bool {
		let state = self.state.read();
		if state.offset != 0 {
			return false;
		}
		let Some(first) = state.entry(0) else {
			return state.outcome.error().is_none() && state.held() > 0;
		};
		let first = first.frame.payload.len() as u64;
		state.cache.saturating_sub(first) > first.saturating_mul(ratio.into())
	}

	/// Tick of the group's last cache access, driving eviction protection and age
	/// expiry (see [`cache::Pool::average`]).
	pub(super) fn cache_accessed(&self) -> u64 {
		self.alive.access.get()
	}

	/// Coarse clock tick of the group's last cache access, used by age expiry.
	pub(super) fn cache_accessed_tick(&self, now: Option<u64>) -> Option<u64> {
		self.alive.access.tick(now)
	}

	/// Enter the group into the evictable population: demoted from the live edge,
	/// or inserted behind it. Idempotent; a no-op once the group is closed.
	pub(super) fn cache_demote(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.demote();
			if let Some(content) = &state.content {
				content.siblings.demote();
			}
		}
	}

	/// Stop billing the session for this copy as it leaves the cache, though it lives on for
	/// its holders, unless a sibling copy sharing its frames is still the live edge.
	pub(super) fn cache_leave_edge(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.leave_edge();
			if let Some(content) = &state.content {
				content.siblings.update(&state.charge);
			}
		}
	}

	/// Bill the group to its session's live edges: its track's newest, which eviction never
	/// takes. Idempotent; a no-op once demoted or closed.
	pub(super) fn cache_promote(&self) {
		if let Ok(mut state) = self.state.write() {
			state.charge.promote();
			if let Some(content) = &state.content {
				content.siblings.update(&state.charge);
			}
		}
	}

	/// Pin the group while a fill holds it for a reader, or stop: see [`cache::Charge::hold`].
	/// Through a read guard, so holding wakes no consumer.
	pub(super) fn cache_hold(&self, held: bool) {
		let state = self.state.read();
		state.charge.hold(held);
		// Frames a sibling copy wrote first bill that copy, so it is held with this one.
		if let Some(content) = &state.content {
			content.siblings.update(&state.charge);
		}
	}

	/// Record a cache access (delivery to a subscriber, a FETCH hit, or a fetched
	/// backfill's birth), protecting the group from eviction and restarting its
	/// expiry clock. Stamps through a read guard, whose release never notifies, so
	/// delivery can't wake every consumer parked on the group. Harmless on a
	/// closed group: its charge is already cleared.
	pub(super) fn cache_refresh(&self) {
		self.state.read().charge.refresh();
	}

	/// Create a new consumer for the group.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn consume(&self) -> Consumer {
		let state = self.state.consume();
		self.hold();
		self.consumer(state)
	}

	/// Create a consumer, or `None` once the group is aborted. Paired with
	/// [`abort_unwanted`](Self::abort_unwanted): the closed check and the count share its
	/// lock, so a consumer either exists in time to decline the abort or is never made.
	pub(super) fn try_consume(&self) -> Option<Consumer> {
		let state = self.state.passive().try_consume()?;
		self.hold();
		Some(self.consumer(state))
	}

	/// Mark the group held by a reader that already counts, so its readers all leaving means
	/// nobody is owed the rest.
	fn hold(&self) {
		self.state.read().held.store(true, Ordering::Relaxed);
	}

	/// Whether a reader ever held the group.
	fn held(&self) -> bool {
		self.state.read().held.load(Ordering::Relaxed)
	}

	fn consumer(&self, state: kio::Consumer<GroupState>) -> Consumer {
		Consumer {
			info: self.info,
			delivery: Arc::new(Delivery {
				timescale: self.track.timescale,
				#[cfg(feature = "async")]
				ietf: self.track.ietf(),
				created: self.alive.created,
				stale_counted: AtomicBool::new(false),
				stale_under: std::sync::OnceLock::new(),
			}),
			cursor: Cursor {
				state,
				log: self.alive.log.clone(),
				index: 0,
				end: None,
				prefetch: Prefetch::default(),
				raw: false,
				partial: false,
				compressed: self.track.compressed() && !self.alive.meta,
				cache: self.cache.clone(),
				alive: self.alive.clone(),
				refreshed: self.cache.pool().now(),
			},
			// Untagged: a tagged track attaches the egress meter via `with_meter`
			// when it hands the consumer to a subscriber/fetch.
			stats: stats::Meter::default(),
			expiry: None,
			expired: false,
			adopted: false,
			carry: None,
			idle: None,
			parked: false,
		}
	}

	/// Register for the group's first frame, which settles its [`Self::timestamp`], while
	/// none has been opened.
	pub(super) fn poll_started(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.state.poll(waiter, |state| {
			let started = self.is_started() || self.is_aborted();
			#[cfg(debug_assertions)]
			debug_assert_eq!(
				started,
				state.started(),
				"Alive::started/fall mirror diverged from GroupState::started()"
			);
			let _ = state;
			if started { Poll::Ready(()) } else { Poll::Pending }
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Poll until the group's outcome is final: `Ok` once finished, or the abort error.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		settle(self.state.poll_ref(waiter, |state| state.poll_outcome()))
	}

	/// Poll until the group places `time` (see [`Self::unplaced_from`]): a frame past the time
	/// puts its End past the time too, so it contains the time whatever it ends at. Fails with
	/// the abort when the group aborts first, which proves nothing of where it ends.
	pub(crate) fn poll_past(&self, waiter: &kio::Waiter, time: u64) -> Poll<Result<()>> {
		let placed = |state: &GroupState| match state.places(time) {
			true => Poll::Ready(Ok(())),
			false => state.poll_outcome(),
		};
		Poll::Ready(match ready!(self.state.poll_ref(waiter, |state| placed(state))) {
			Ok(outcome) => outcome,
			Err(closed) => match placed(&closed) {
				Poll::Ready(outcome) => outcome,
				Poll::Pending => Err(Error::Dropped),
			},
		})
	}

	/// The first time the group can't place now, `None` once it finished: it places a time
	/// it holds a timed frame past, which puts its End past the time too. An aborted copy
	/// proves nothing of where its group ends.
	pub(crate) fn unplaced_from(&self) -> Option<u64> {
		self.state.read().unplaced_from()
	}

	/// Poll until the group is aborted, including by eviction and after it finished; ready
	/// with the cause. Finishing alone does not end it.
	// Sessions and track scans watch for an abort that frees a group, finished or not.
	pub(crate) fn poll_aborted(&self, waiter: &kio::Waiter) -> Poll<Error> {
		self.state.poll_closed(waiter).map(|()| self.abort_reason())
	}

	/// Watch reader demand without keeping the group alive.
	// Sessions observe a group while its sole writer belongs to a frame.
	pub(crate) fn demand(&self) -> Demand {
		Demand {
			key: self.info.start,
			state: self.state.passive(),
			prev: None,
		}
	}

	/// Poll for the group becoming unwanted (every consumer dropped).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state.poll_wanted_changed(waiter, true).map(drop)
	}

	/// Whether a reader is owed the rest of the group: one holds it, or none has yet and some
	/// cursor of its track admits it.
	fn owed(&self) -> bool {
		// Held before counted: a reader is marked only once it counts, so seeing the mark first
		// means its count shows too, unless it already left.
		let held = self.held();
		self.state.wanted() || (!held && self.cache.admits().admits(self.info.start))
	}

	/// Ready once the group's outcome is final, finished included, or no reader is owed the
	/// rest of it (see [`Self::poll_unowed`]): a cursor that admits it but has not picked it up
	/// yet counts as one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_released(&self, waiter: &kio::Waiter) -> Poll<()> {
		if self.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		self.poll_unowed(waiter)
	}

	/// Poll until no reader is owed the rest of the group: none holds it, and either one did
	/// and left, or none has yet and no cursor of its track admits it, the track gone or
	/// closed included. Ready once the group closes too.
	///
	/// A group not yet handed out is owed to the cursors that admit it, since a session ingests
	/// only groups some reader asked for, and the first to pick it up reads from the start:
	/// reading on before then would hold more than a window, or shed what that reader wants.
	/// One every cursor passes over, outside its ranges or past its cap, is owed to nobody.
	fn poll_unowed(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// Read before the count, as in `owed`.
			let held = self.held();
			if self.state.wanted() {
				match self.state.poll_wanted_changed(waiter, true) {
					Poll::Pending => return Poll::Pending,
					Poll::Ready(Ok(_)) => continue,
					Poll::Ready(Err(_)) => return Poll::Ready(()),
				}
			}
			if held {
				return Poll::Ready(());
			}
			// The track gone or closed leaves nobody to hand it to.
			let Some(track) = self.cache.track() else {
				return Poll::Ready(());
			};
			if track.poll_closed(waiter).is_ready() {
				return Poll::Ready(());
			}
			if self.cache.admits().poll_passed(self.info.start, waiter).is_ready() {
				return Poll::Ready(());
			}
			match self.state.poll_wanted_changed(waiter, false) {
				Poll::Ready(Ok(_)) => continue,
				Poll::Ready(Err(_)) => return Poll::Ready(()),
				// A reader that arrived and left before that registered shows only here.
				// One that arrived since is still counted, and its arrival wakes `waiter`.
				Poll::Pending => {
					return if self.held() && !self.state.wanted() {
						Poll::Ready(())
					} else {
						Poll::Pending
					};
				}
			}
		}
	}

	/// The recorded abort reason, or [`Error::Dropped`] if the group closed without one.
	fn abort_reason(&self) -> Error {
		self.state.read().outcome.error().cloned().unwrap_or(Error::Dropped)
	}
}

/// The outcome of a group's state polled from a handle: the channel closing short of one
/// (every writer gone without a finish or abort) reads as [`Error::Dropped`].
fn settle(poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, GroupState>>>) -> Poll<Result<()>> {
	Poll::Ready(match ready!(poll) {
		Ok(outcome) => outcome,
		Err(closed) => match closed.poll_outcome() {
			Poll::Ready(outcome) => outcome,
			Poll::Pending => Err(Error::Dropped),
		},
	})
}

/// A cloneable, watch-only handle to a group's readers.
///
/// A paced flight watches it to stop once its riders leave.
/// A frame being read counts as a reader of its group, and a group a track subscription
/// or fetch handed out keeps that track wanted until a reader reads its end
/// ([`track::Demand`]).
/// Once every handle to a finished group is gone, demand waits end with
/// [`Error::Dropped`]; an aborted group's keep its abort reason. Each clone watches on
/// its own, so its first [`poll_wanted_changed`](Self::poll_wanted_changed) reports the
/// current value.
pub struct Demand {
	key: u64,
	state: kio::ProducerPassive<GroupState>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self {
			key: self.key,
			state: self.state.clone(),
			prev: None,
		}
	}
}

impl Demand {
	/// The start of the group this handle watches.
	pub fn start(&self) -> u64 {
		self.key
	}

	/// Whether the group is open and has readers right now.
	pub fn wanted(&self) -> bool {
		!self.state.is_closed() && self.state.wanted()
	}

	/// [`wanted`](Self::wanted) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change. Errors once the group is closed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		loop {
			if self.state.is_closed() {
				return Poll::Ready(Err(self.abort_reason()));
			}
			let wanted = self.state.wanted();
			if self.prev != Some(wanted) {
				self.prev = Some(wanted);
				return Poll::Ready(Ok(wanted));
			}
			// Closing fails the wait, which errors above.
			let _ = ready!(self.state.poll_wanted_changed(waiter, wanted));
		}
	}

	/// Resolves once the group's outcome is final: `Ok` once finished, or the abort error.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		settle(self.state.consume_passive().poll(waiter, |state| state.poll_outcome()))
	}

	fn abort_reason(&self) -> Error {
		self.state.read().outcome.error().cloned().unwrap_or(Error::Dropped)
	}
}

/// A small batch of completed frames, drained from the shared group state under one
/// lock and then handed out without re-locking.
///
/// Each [`Consumer::read_frame`] otherwise takes the group mutex and allocates a
/// waker just to clone one `Bytes`; draining a batch amortizes both across `CAP`
/// frames. Storage is uninitialized and allocated by the first non-empty fill, so a
/// consumer that never reads whole frames, or drains through a higher-level buffer,
/// pays nothing. Inline storage would triple the size of every [`Consumer`], which
/// moves by value through each layer that hands out a group.
///
/// The frame buffer's allocation also holds its cursor and optional metadata pointers,
/// keeping an empty prefetch to one pointer without another allocation on the first fill.
/// Slots hold the public [`frame::Frame`], with a segmented payload set aside in `chains`,
/// so a whole read of a small frame moves it out of its slot as it did before segments.
#[derive(Default)]
struct Prefetch {
	batch: Option<Box<Batch>>,
}

struct Batch {
	// Initialized, not-yet-taken frames are `frames[pos..len]`; the rest are uninitialized.
	// A slot whose frame is in `chains` holds an empty payload.
	frames: [MaybeUninit<frame::Frame>; Prefetch::CAP],
	// Segmented payloads for `frames`, allocated by the first batch that carries one.
	chains: Option<Box<[Option<frame::Chain>; Prefetch::CAP]>>,
	// Relay metadata for `frames`, allocated by the first batch that carries any.
	fields: Option<Box<[Option<Arc<super::object::Fields>>; Prefetch::CAP]>>,
	// Inflated sizes for `frames`, filled only by a batch of a compressed group's stored slices.
	inflated: Option<Box<[u64; Prefetch::CAP]>>,
	pos: usize,
	len: usize,
}

impl Prefetch {
	const CAP: usize = 8;

	/// The inflated size of the stored slice [`Self::pop`] just returned.
	fn take_inflated(&self) -> Option<u64> {
		let batch = self.batch.as_ref()?;
		batch.inflated.as_ref()?.get(batch.pos.checked_sub(1)?).copied()
	}

	/// Take the next buffered frame whole, copying a segmented payload into one buffer.
	// Every small-frame read comes through here, so the chain copy stays out of line:
	// with it inline, this measured ~30 more instructions a frame on `group_read_frames`.
	#[inline(always)]
	fn pop(&mut self) -> Option<frame::Frame> {
		let mut frame = self.take()?;
		if self.batch.as_ref().is_some_and(|batch| batch.chains.is_some()) {
			self.join_chain(&mut frame);
		}
		Some(frame)
	}

	#[cold]
	#[inline(never)]
	fn join_chain(&mut self, frame: &mut frame::Frame) {
		if let Some(chain) = self.take_chain() {
			frame.payload = chain.concat();
		}
	}

	/// Take the next buffered frame as stored, keeping a segmented payload in segments.
	fn pop_cached(&mut self) -> Option<Cached> {
		let frame = self.take()?;
		Some(Cached {
			timestamp: frame.timestamp,
			payload: self.take_chain().map_or(Payload::Whole(frame.payload), Payload::Chain),
			created: frame.created,
		})
	}

	#[inline]
	fn take(&mut self) -> Option<frame::Frame> {
		let batch = self.batch.as_mut()?;
		if batch.pos == batch.len {
			return None;
		}
		// SAFETY: `pos < len`, so this slot was written by `fill` and not yet taken.
		let frame = unsafe { batch.frames[batch.pos].assume_init_read() };
		batch.pos += 1;
		Some(frame)
	}

	/// The segmented payload of the frame [`Self::take`] just returned.
	#[inline]
	fn take_chain(&mut self) -> Option<frame::Chain> {
		let batch = self.batch.as_mut()?;
		batch.chains.as_mut()?.get_mut(batch.pos.checked_sub(1)?)?.take()
	}

	/// The relay metadata of the frame [`Self::pop`] just returned.
	fn take_fields(&mut self) -> Option<Arc<super::object::Fields>> {
		let batch = self.batch.as_mut()?;
		batch.fields.as_mut()?.get_mut(batch.pos.checked_sub(1)?)?.take()
	}

	/// Empty a drained batch (`pop` returned `None`) for a refill, which keeps inflated
	/// sizes beside its frames when it reads a compressed group's stored slices.
	fn reset(&mut self, inflated: bool) {
		let Some(batch) = &mut self.batch else {
			return;
		};
		debug_assert_eq!(batch.pos, batch.len, "a refill of a non-empty batch would leak frames");
		batch.pos = 0;
		batch.len = 0;
		if !inflated {
			batch.inflated = None;
		}
	}

	fn len(&self) -> usize {
		self.batch.as_ref().map_or(0, |batch| batch.len)
	}

	/// Whether every buffered frame was taken.
	fn is_drained(&self) -> bool {
		self.batch.as_ref().is_none_or(|batch| batch.pos == batch.len)
	}

	/// Buffer `entry` at the end of the batch, with its inflated size if `inflated`,
	/// returning where it ends on the group's pace scale.
	fn push(&mut self, entry: &Entry, inflated: bool) -> u64 {
		let batch = self.batch.get_or_insert_with(|| {
			Box::new(Batch {
				frames: [const { MaybeUninit::uninit() }; Self::CAP],
				chains: None,
				fields: None,
				inflated: None,
				pos: 0,
				len: 0,
			})
		});
		let at = batch.len;
		let payload = match (&entry.frame.payload, &mut batch.chains) {
			(Payload::Whole(bytes), Some(slots)) => {
				slots[at] = None;
				bytes.clone()
			}
			(Payload::Whole(bytes), None) => bytes.clone(),
			(Payload::Chain(chain), slots) => {
				slots.get_or_insert_default()[at] = Some(chain.clone());
				Bytes::new()
			}
		};
		batch.frames[at].write(frame::Frame {
			timestamp: entry.frame.timestamp,
			payload,
			created: entry.frame.created,
		});
		// Plain frames never allocate the metadata table.
		match (&entry.fields, &mut batch.fields) {
			(Some(fields), slots) => slots.get_or_insert_default()[at] = Some(fields.clone()),
			(None, Some(slots)) => slots[at] = None,
			(None, None) => {}
		}
		if inflated {
			batch.inflated.get_or_insert_default()[at] = entry.inflated;
		}
		batch.len += 1;
		entry.end
	}

	/// Refill with up to `budget` of the completed frames from `index` on, under the
	/// group's guard.
	///
	/// A compressed group fills its stored slices, with `raw` their inflated sizes beside
	/// them, and otherwise returns the job [`Self::inflate`] runs once the guard is released.
	fn fill(&mut self, state: &GroupState, index: usize, budget: usize, raw: bool) -> Result<Option<Inflate>> {
		let sized = state.sized();
		self.reset(sized && (raw || state.meta));
		let end = index.saturating_add(budget.min(Self::CAP));
		// Below the stored slices, a plain read takes the inflated copy's frames as they are.
		if index < state.held()
			&& let Some(plain) = state.plain(raw)
		{
			return match plain.fill(self, index, end.min(state.held())) {
				0 => Err(Error::Stream(StreamError::Evicted)),
				_ => Ok(None),
			};
		}
		// A plain read of a compressed group takes at most one tail's worth of inflated
		// bytes, which the inflated copy holds until the batch takes them out.
		let mut inflated = 0u64;
		let count = state
			.entries(index, end)
			.enumerate()
			.take_while(|(at, entry)| {
				inflated = inflated.saturating_add(entry.inflated);
				*at == 0 || raw || state.meta || inflated <= MAX_CACHE_BYTES
			})
			.count();
		// Taken before any slot is written, so a refusal leaves the batch empty.
		let job = match &state.flate {
			Some(flate) if !raw && count > 0 => Some(state.inflate(flate, index, index + count - 1)?),
			_ => None,
		};
		let mut end = 0;
		for entry in state.entries(index, index + count) {
			end = self.push(entry, sized && (raw || state.meta));
		}
		// The batch is the reader's whatever the group sheds, so it counts as taken.
		state.pace.took(end);
		Ok(job)
	}

	/// Refill with up to `budget` of the completed frames from `index` on, reading the
	/// log without the group's guard, and return how many. A plain read of a `compressed`
	/// group inflates under the guard instead, through [`Self::fill`].
	///
	/// The batch is the reader's whatever the group sheds, so it reports it taken to `pace`.
	fn fill_log(
		&mut self,
		log: &mut kio::log::Reader<Entry>,
		pace: &Pace,
		index: usize,
		budget: usize,
		compressed: bool,
	) -> usize {
		self.reset(compressed);
		let mut read = log.read();
		let mut end = 0;
		for index in (index as u64..=u64::MAX).take(budget.min(Self::CAP)) {
			// Evicted or not yet committed: the guard resolves which.
			let Ok(Some(entry)) = read.get(index) else {
				break;
			};
			end = self.push(entry, compressed);
		}
		pace.took(end);
		self.len()
	}

	/// Replace a filled batch's stored slices, from local frame `local`, with their inflated
	/// frames. A frame that fails to inflate ends the batch, failing it if first.
	fn inflate(&mut self, job: &Inflate, local: usize, meter: &stats::Meter) -> Result<()> {
		job.run(meter);
		let Some(batch) = &mut self.batch else {
			return Ok(());
		};
		for i in batch.pos..batch.len {
			match job.get(local + i) {
				Ok(payload) => {
					// SAFETY: slots in `pos..len` are initialized (written by `fill`, not yet popped).
					unsafe { batch.frames[i].assume_init_mut() }.payload = payload;
					if let Some(chains) = &mut batch.chains {
						chains[i] = None;
					}
				}
				Err(err) => {
					for slot in &mut batch.frames[i..batch.len] {
						// SAFETY: as above, and `len` drops below them right after.
						unsafe { slot.assume_init_drop() };
					}
					batch.len = i;
					job.plain.trim();
					return if i == batch.pos { Err(err) } else { Ok(()) };
				}
			}
		}
		// Taken out, so the inflated copy may shed them past its tail.
		job.plain.trim();
		Ok(())
	}

	/// `(frame count, total payload bytes)` of the buffered, not-yet-taken frames.
	/// Read once per fill to bump the egress payload counters for the whole batch.
	fn buffered(&self) -> (u64, u64) {
		let mut bytes = 0u64;
		let Some(batch) = &self.batch else {
			return (0, 0);
		};
		for slot in &batch.frames[batch.pos..batch.len] {
			// SAFETY: slots in `pos..len` are initialized (written by `fill`, not yet popped).
			bytes += unsafe { slot.assume_init_ref() }.payload.len() as u64;
		}
		if let Some(chains) = &batch.chains {
			bytes += chains[batch.pos..batch.len]
				.iter()
				.flatten()
				.map(|chain| chain.len() as u64)
				.sum::<u64>();
		}
		((batch.len - batch.pos) as u64, bytes)
	}
}

impl Drop for Batch {
	fn drop(&mut self) {
		for slot in &mut self.frames[self.pos..self.len] {
			// SAFETY: slots in `pos..len` are initialized and were never taken.
			unsafe { slot.assume_init_drop() };
		}
	}
}

/// Consume a group, frame-by-frame.
///
/// A read's error belongs to this group alone, whatever it says: the track reads on, so a
/// reader moves to the next group rather than matching the error. Only the track's own reads
/// report that the track ended.
pub struct Consumer {
	cursor: Cursor,

	// Immutable stream state.
	info: Info,

	// Cold metadata shares the allocation that deduplicates expiry across clones.
	delivery: Arc<Delivery>,

	// Egress payload meter, set by a tagged track via [`Self::with_meter`]. Empty
	// (no-op) for an untagged group. Also owns unread content discarded by expiry.
	stats: stats::Meter,

	// Subscriber-specific drift policy. A group can become stale after the track
	// hands it out, while its reader is waiting for the first or next frame.
	expiry: Option<Arc<dyn Expiry>>,
	expired: bool,
	// A replacement copy was adopted and has not yet returned a frame that matches. Its
	// ordinals match this group's only while its Object IDs do.
	adopted: bool,
	// Carries the read across route changes and onto flights. Boxed: it is the rare case.
	carry: Option<Box<Carry>>,
	// The frame read that last parked, answered again without the read path until something
	// it parked on fires, once a read parks twice in a row; see [`Self::poll_read_as`].
	idle: Option<Box<Idle<()>>>,
	// The last frame read parked with no gate set up yet.
	parked: bool,
}

// Poll layers repeatedly move this value; keep cold state shared or lazy.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Consumer>() <= 184);

/// Drop an end check's held copy once the reader moved to another copy itself.
fn drop_finishing(carry: &mut Option<Box<Carry>>) {
	if let Some(carry) = carry {
		carry.finishing = None;
	}
}

/// What carries a read past the copy it reads; see [`Consumer::with_recover`] and
/// [`track::board`].
#[derive(Default)]
struct Carry {
	// Handed out from a front's logical track: carries the read across route changes.
	recover: Option<super::resume::Recover>,
	// Boarding or riding a flight, once the copy read shed the frame read next.
	ride: Option<Ride>,
	// The copy an end check waits on past the frames this reader prefetched, with the frame
	// it reads that copy from: held between polls so the copy keeps this reader's demand.
	finishing: Option<(usize, Consumer)>,
	// What ended the read once a copy closed the group below the frames already read: no
	// route change after undoes it.
	failed: Option<Error>,
	// The frames up to the cursor this reader skipped rather than read: where it started, or
	// where a skip moved it, until it reads on. A copy closing inside them took no frame back.
	unread: std::ops::Range<usize>,
}

impl Clone for Carry {
	fn clone(&self) -> Self {
		Self {
			recover: self.recover.clone(),
			// A clone reads in parallel, so it boards for itself.
			ride: self.ride.as_ref().map(|ride| Ride {
				boarding: None,
				..*ride
			}),
			finishing: None,
			failed: self.failed.clone(),
			unread: self.unread.clone(),
		}
	}
}

/// A reader's flight: a separate copy of its group, from a frame the copy it read shed.
struct Ride {
	// The flight asked for, until its copy is accepted.
	boarding: Option<track::Boarding>,
	// Whether the copy read is a flight, which the reader hands over from.
	aboard: bool,
	// Frames still to read and drop before the reader's own: a compressed flight starts at
	// frame 0, and its rider inflates its way to the frame it boarded at.
	skip: usize,
}

impl Ride {
	/// Reading the copy boarded, a flight when `flight`, with `skip` frames to drop first.
	fn aboard(flight: bool, skip: usize) -> Self {
		Self {
			boarding: None,
			aboard: flight,
			skip,
		}
	}
}

/// Per-delivery state shared by a consumer's clones and its frame readers.
/// Kept across replacement copies, so provenance and arrival remain the original's.
pub(super) struct Delivery {
	timescale: Option<Timescale>,
	#[cfg(feature = "async")]
	ietf: Option<crate::ietf::Version>,
	created: crate::clock::Instant,
	// Whichever reader observes expiry first records its unread tail only once.
	pub(super) stale_counted: AtomicBool,
	// The budget the first verdict judged the group stale under.
	stale_under: std::sync::OnceLock<std::time::Duration>,
}

/// Subscriber-specific policy for a group after it was handed out: when it expires, and
/// the track demand its readers hold until they read its end.
///
/// Unwind safe so the [`Consumer`] holding it is, and so the published
/// [`track::Fetching`] that holds a consumer stays unwind safe too.
pub(super) trait Expiry: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe {
	/// A reader read the group's end, so it no longer keeps the track wanted.
	fn ended(&self) {}

	/// The budget the group was judged stale under, `Duration::MAX` for the publisher's max
	/// age, or `None` while it is not stale, registering `waiter` for anything that could
	/// change the answer while the group remains live.
	/// A logical reader's `recover` supplies its current budget after the original copy is
	/// gone, asked only once a verdict needs it.
	fn is_expired(&self, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter)
	-> Option<std::time::Duration>;

	/// Whether the group has aged past `budget`, held to the publisher's max age, as
	/// [`Self::is_expired`] judges its own, registering `waiter` for anything that could change
	/// the answer while it has not.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn aged(&self, budget: std::time::Duration, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter)
	-> bool;

	/// Keep the reader's budget and cap while following a replacement track's edge.
	fn for_track(&self, track: &track::Consumer) -> Arc<dyn Expiry>;

	/// What the reader asks a fill with, such as the flight it boards.
	fn asking(&self) -> super::track::Asking;
}

/// What a reader under `expiry` asks a fill with: its subscription's or fetch's, else the
/// defaults.
pub(super) fn asking(expiry: Option<&Arc<dyn Expiry>>) -> track::Asking {
	expiry.map_or(
		track::Asking {
			priority: 0,
			order: super::subscription::Order::Ascending,
		},
		|expiry| expiry.asking(),
	)
}

/// The read cursor over a [`Producer`]'s shared state.
struct Cursor {
	// Shared state with the producer.
	state: kio::Consumer<GroupState>,

	// Reads committed frames without the state's lock, which only the edge, the adopted
	// front, and a compressed group's plain reads still take.
	log: kio::log::Reader<Entry>,

	// The index of the next frame to read.
	// NOTE: Cloned readers inherit this offset, but then run in parallel.
	index: usize,

	// Exclusive cap on `index`, set by [`Consumer::with_range`]. Reads end cleanly at it.
	end: Option<usize>,

	// A batch of completed frames drained ahead under one lock (whole-frame reads only).
	prefetch: Prefetch,

	// Read a compressed group's stored slices rather than its inflated copy.
	raw: bool,

	// Whether the last frame handed out to stream from this copy was still being written,
	// until a skip past it or a header read gives up its payload. Left uncommitted when the
	// copy fails, it is torn. A whole read
	// after it follows its commit, so it can leave this set.
	partial: bool,

	// Whether the group is compressed, so a plain read inflates under the state's lock.
	compressed: bool,

	// Record prefetched reads without entering the group's state on every frame, through
	// the group's access stamp, and report the frames taken to its pace.
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
	refreshed: u64,
}

impl Clone for Cursor {
	fn clone(&self) -> Self {
		// A clone shares the channel and inherits `index`, but starts with an empty
		// prefetch: it re-reads its batch from the shared state, in parallel.
		Self {
			state: self.state.clone(),
			log: self.log.clone(),
			index: self.index,
			end: self.end,
			prefetch: Prefetch::default(),
			raw: self.raw,
			partial: self.partial,
			compressed: self.compressed,
			cache: self.cache.clone(),
			alive: self.alive.clone(),
			refreshed: self.refreshed,
		}
	}
}

impl Clone for Consumer {
	fn clone(&self) -> Self {
		Self {
			cursor: self.cursor.clone(),
			info: self.info,
			delivery: self.delivery.clone(),
			// Inherit the meter without its group: the handle the track handed out counts
			// it, so a clone never counts it again.
			stats: self.stats.clone(),
			expiry: self.expiry.clone(),
			expired: self.expired,
			adopted: self.adopted,
			carry: self.carry.clone(),
			// A clone reads in parallel, so it parks for itself.
			idle: None,
			parked: false,
		}
	}
}

impl std::ops::Deref for Consumer {
	type Target = Info;

	fn deref(&self) -> &Self::Target {
		&self.info
	}
}

impl Consumer {
	/// The final frame count once the group has settled (finished or released), or `None`
	/// while frames may still arrive.
	#[cfg(feature = "async")]
	pub(crate) fn settled_frames(&self) -> Option<usize> {
		self.cursor.state.read().outcome.frames()
	}

	/// Whether this copy settled at its transport back-cut at or before `index`.
	pub(super) fn past_cut(&self, index: usize) -> bool {
		self.cursor.state.read().past_cut(index)
	}

	/// The last object's ID, the terminal one included, as a relay preserves it for Largest.
	#[cfg(feature = "async")]
	pub(crate) fn last_object(&self) -> Option<u64> {
		let state = self.cursor.state.read();
		match state.wire() {
			Some(wire) => wire.last,
			None => (state.next_index as u64).checked_sub(1),
		}
	}

	/// The last data object's ID, as [`Handle::last_data_object`]: never the terminal object.
	#[cfg(feature = "async")]
	pub(crate) fn last_data_object(&self) -> Option<u64> {
		self.cursor.state.read().last_data_object()
	}

	/// The ordinal of the last frame written, which a dense Object ID equals.
	#[cfg(feature = "async")]
	pub(crate) fn last_frame(&self) -> Option<u64> {
		(self.cursor.state.read().next_index as u64).checked_sub(1)
	}

	/// The moq-timestamp Object ID of frame `index` (see [`GroupState::timed_ids`]), or `None`
	/// when it is not written yet or this copy no longer holds frame 0.
	#[cfg(feature = "async")]
	pub(crate) fn timed_id(&self, index: u64) -> Option<u64> {
		let index = usize::try_from(index).ok()?;
		self.cursor.state.read().timed_ids(self.start)?.nth(index)
	}

	/// The moq-timestamp Object ID of the last frame written. A copy that no longer holds
	/// frame 0 answers the last timestamp's offset from the start, which the ID is never below.
	#[cfg(feature = "async")]
	pub(crate) fn last_timed_id(&self) -> Option<u64> {
		let state = self.cursor.state.read();
		let last = state.next_index.checked_sub(1)?;
		if let Some(id) = state.timed_id(self.start, last) {
			return Some(id);
		}
		match state.timeline {
			Timeline::Timed { latest, .. } => Some(latest.value().saturating_sub(self.start)),
			Timeline::Empty | Timeline::Untimed => None,
		}
	}

	/// The first frame whose moq-timestamp Object ID is at least `id`, or the next frame to be
	/// written when none is yet; `None` when this copy no longer holds frame 0.
	#[cfg(feature = "async")]
	pub(crate) fn timed_frame(&self, id: u64) -> Option<u64> {
		let state = self.cursor.state.read();
		let mut ids = state.timed_ids(self.start)?;
		Some(match ids.position(|timed| timed >= id) {
			Some(index) => index as u64,
			None => state.next_index as u64,
		})
	}

	/// Whether the group finished with every frame written, not cut short by its transport.
	#[cfg(feature = "async")]
	pub(crate) fn is_finished(&self) -> bool {
		let state = self.cursor.state.read();
		state.outcome.frames().is_some() && state.range_end.is_none()
	}

	#[cfg(feature = "async")]
	pub(crate) fn wire(&self) -> Option<Wire> {
		self.cursor.state.read().wire().cloned()
	}

	/// The relay state an egress header describes, once the ingest has set it, or
	/// `Error::Stream(StreamError::Old)` once the drift budget gives up on the group first.
	#[cfg(feature = "async")]
	pub(crate) fn poll_wire(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Wire>>> {
		// A dropped producer settled whatever it was going to.
		let res = self
			.cursor
			.poll(waiter, |state| state.poll_wire())
			.map(|res| Ok(res.unwrap_or_else(|_| self.wire())));
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Read a compressed group's stored DEFLATE slices instead of plain frames, with each
	/// frame's inflated size beside it ([`frame::Object::inflated`],
	/// [`frame::Consumer::inflated`]), for egress that carries compression. A no-op on a
	/// plain group.
	pub(crate) fn compressed(mut self) -> Self {
		Idle::disarm(&mut self.idle);
		self.cursor.raw = true;
		self.cursor.prefetch = Prefetch::default();
		self
	}

	/// Resolves once the group's outcome is final, wherever this cursor is: `Ok` once
	/// finished, or the abort error.
	pub(crate) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.cursor.poll(waiter, |state| state.poll_outcome())
	}

	/// The index of the first frame the group holds (see `Producer::start_at`).
	pub(crate) fn first_frame(&self) -> u64 {
		self.cursor.state.read().offset as u64
	}

	#[cfg(feature = "async")]
	pub(crate) fn end_object(&self) -> Option<Arc<super::object::Fields>> {
		self.cursor.state.read().relay.as_ref()?.end_object.clone()
	}

	/// Fill a private batch without losing metadata through the public frame view.
	#[cfg(feature = "async")]
	pub(crate) fn poll_read_objects<const N: usize>(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut arrayvec::ArrayVec<frame::Object, N>,
	) -> Poll<Result<usize>> {
		out.clear();
		while !out.is_full() {
			match self.poll_read_object(waiter) {
				Poll::Ready(Ok(Some(frame))) => out.push(frame),
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) if out.is_empty() => return Poll::Ready(Err(err)),
				Poll::Ready(Err(_)) => break,
				Poll::Pending if out.is_empty() => return Poll::Pending,
				Poll::Pending => break,
			}
		}
		Poll::Ready(Ok(out.len()))
	}

	/// Snapshot the content this cursor would discard if its group were skipped.
	pub(super) fn content(&self) -> stats::Content {
		self.cursor.state.read().content()
	}

	/// Attach an egress payload meter, counting this as one group once its first frame is
	/// read or, [delegated](Self::delegate), delivered. Called by a tagged track when it hands
	/// the consumer to a subscriber or fetch.
	pub(crate) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter.with_group();
		self
	}

	/// Hand this consumer's payload counts, and its clones' made after, to a wire writer that
	/// bills them as the transport delivers them. See [`stats::Meter::delegate`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn delegate(&mut self) -> stats::Meter {
		self.stats.delegate()
	}

	/// Keep applying this subscription's drift budget while the group is read.
	pub(super) fn with_expiry(mut self, expiry: Arc<dyn Expiry>) -> Self {
		Idle::disarm(&mut self.idle);
		self.expiry = Some(expiry);
		self
	}

	/// What this reader asks a fill with: its subscription's or fetch's, else the defaults.
	pub(super) fn asking(&self) -> super::track::Asking {
		asking(self.expiry.as_ref())
	}

	/// Ask, once the copy ends, whether it lent its committed frames on rather than freeing
	/// them; asking holds the hand-off a reader that could resume it elsewhere shares.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn lends(&self) -> impl Fn() -> bool + use<> {
		let handoff = self.handoff();
		move || handoff.head().is_some()
	}

	/// The hand-off of this copy's head, shared by every reader that could resume it
	/// elsewhere.
	pub(super) fn handoff(&self) -> Arc<Handoff> {
		let state = self.cursor.state.read();
		let mut handoff = state.handoff.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(handoff) = handoff.upgrade() {
			return handoff;
		}
		let shared = Arc::new(Handoff {
			state: Some(self.cursor.state.passive()),
			salvaged: Mutex::default(),
		});
		*handoff = Arc::downgrade(&shared);
		shared
	}

	/// Carry this group across a front's route changes; see [`super::resume`].
	pub(super) fn with_recover(mut self, recover: super::resume::Recover) -> Self {
		Idle::disarm(&mut self.idle);
		let index = self.position();
		let carry = self.carry.get_or_insert_default();
		carry.recover = Some(recover);
		carry.unread = 0..index;
		self
	}

	/// The frame this reader reads next: the cursor, plus the frames a compressed flight it
	/// boarded still inflates and drops to get back there.
	fn position(&self) -> usize {
		let skip = self
			.carry
			.as_ref()
			.and_then(|carry| carry.ride.as_ref())
			.map_or(0, |ride| ride.skip);
		self.cursor.index.saturating_add(skip)
	}

	/// Note that the read moved from position `from` to where it is without reading the frames
	/// between.
	fn skipped(&mut self, from: usize) {
		let to = self.position();
		if let Some(carry) = self.carry.as_mut().filter(|carry| carry.recover.is_some())
			&& to > from
		{
			match carry.unread.end == from {
				true => carry.unread.end = to,
				false => carry.unread = from..to,
			}
		}
	}

	/// Run `read`, and once this copy fails with its route, stalls while a newer route serves,
	/// or closes the group short after a newer route took over, continue from the serving
	/// route's copy at the same frame and read again.
	///
	/// `read` ends with `None` only at the end of the group as this copy holds it.
	fn poll_resumed<T>(
		&mut self,
		waiter: &kio::Waiter,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
	) -> Poll<Result<Option<T>>> {
		loop {
			if let Some(err) = self.carry.as_ref().and_then(|carry| carry.failed.clone()) {
				return Poll::Ready(Err(err));
			}
			let res = read(self, waiter);
			// The reader's own budget gave up on it: that is no route's doing.
			if self.expired {
				return res;
			}
			let index = self.cursor.index;
			let short = matches!(res, Poll::Ready(Ok(None))) && self.closed_short();
			// A copy taken over mid-group may close it below the frames already read from the
			// copy before it, so its close cannot be where this read ends. One below only frames
			// the read skipped still ends it cleanly, as an empty range does.
			let past = short && self.closed_past();
			let Some(recover) = self.carry.as_mut().and_then(|carry| carry.recover.as_mut()) else {
				return res;
			};
			let cause = match &res {
				Poll::Ready(Ok(Some(_))) => {
					recover.resumed();
					// The old copy was dense through this frame, so the replacement must be too.
					// The refusal stays: a batch that already holds frames swallows one error.
					if self.adopted {
						if self.cursor.state.read().sparse() {
							// `read_frame` pops prefetched frames without coming back here.
							self.cursor.prefetch = Prefetch::default();
							return Poll::Ready(Err(Error::Unsupported));
						}
						self.adopted = false;
					}
					return res;
				}
				// Closed short of a known end: a route that replaced this copy may hold more.
				Poll::Ready(Ok(None)) if short => Cause::Closed,
				// Read to its end: no route is needed for it any more.
				Poll::Ready(Ok(None)) => {
					self.let_go();
					return res;
				}
				// Content that failed to inflate is the group's under its name, so no copy fixes it.
				Poll::Ready(Err(err)) if !self.cursor.raw && self.cursor.state.read().malformed() => {
					recover.failed(index, err);
					return res;
				}
				// A lite-07 Position End cap cut this copy short at `range_end`: distinct from
				// ordinary cache eviction so route switch-back recovers the missing suffix.
				Poll::Ready(Err(Error::Stream(StreamError::Evicted))) if self.cursor.state.read().past_cut(index) => {
					Cause::Cut
				}
				Poll::Ready(Err(err)) => Cause::Failed(err.clone()),
				Poll::Pending => Cause::Stalled,
			};
			if !recover.wants(&cause, waiter) {
				match &cause {
					Cause::Failed(err) => recover.failed(index, err),
					Cause::Cut => recover.failed(index, &Error::Stream(StreamError::Evicted)),
					// The copy being read still serves and holds no more than was read, so
					// nothing continues the group.
					Cause::Closed if past => {
						recover.failed(index, &Error::Stream(StreamError::NotFound));
						return Poll::Ready(Err(self.fail(Error::Stream(StreamError::NotFound))));
					}
					// The copy being read still serves, so its close is the group's end.
					Cause::Closed => self.let_go(),
					Cause::Stalled => {}
				}
				return res;
			}
			recover.recovering(index, &cause);
			// A close stands only where the read is.
			let closed = short && !past;
			let replacement = match self.replacement(cause, waiter) {
				Poll::Ready(Ok(replacement)) => replacement,
				Poll::Ready(Err(err)) => {
					if let Some(recover) = self.recover_mut() {
						recover.failed(index, &err);
					}
					// Gone stale while waiting, named by the budget that judged it as
					// `poll_expiry` does.
					if let Some(budget) = self.recover().and_then(|recover| recover.stale_under()) {
						let _ = self.delivery.stale_under.set(budget);
						if !self.delivery.stale_counted.swap(true, Ordering::Relaxed) {
							self.stats.stale(self.cursor.unread_content());
						}
					}
					// Nothing continues a group closed short, so it ends where it closed.
					if closed {
						self.let_go();
						return res;
					}
					if past {
						return Poll::Ready(Err(self.fail(err)));
					}
					return Poll::Ready(Err(err));
				}
				// The reader's budget bounds the wait for the rest, as it does a stall, and
				// ends the group where it closed, if that close stands.
				Poll::Pending
					if short
						&& self
							.expiry
							.as_ref()
							.is_some_and(|e| e.is_expired(self.recover(), waiter).is_some()) =>
				{
					if !closed {
						// Named by the budget that judged it, as `poll_expiry` records it.
						let budget =
							(self.expiry.as_ref()).and_then(|expiry| expiry.is_expired(self.recover(), waiter));
						if let Some(budget) = budget {
							let _ = self.delivery.stale_under.set(budget);
						}
						return Poll::Ready(Err(self.fail(Error::Stream(StreamError::Old))));
					}
					self.let_go();
					return res;
				}
				Poll::Pending => return Poll::Pending,
			};
			let recover = (self.carry.as_mut().and_then(|carry| carry.recover.as_mut()))
				.expect("a replacement comes from recovery");
			// Same frames by index, so only the channel changes; read progress and the
			// cap stay this cursor's.
			let (index, end, raw) = (self.cursor.index, self.cursor.end, self.cursor.raw);
			// Another read, such as `poll_finished`, may move the cursor while a frame read
			// is parked on the old copy.
			Idle::disarm(&mut self.idle);
			recover.adopt(&replacement);
			self.expiry = self.expiry.as_ref().map(|expiry| expiry.for_track(&replacement.copy));
			self.cursor = replacement.group.cursor;
			self.cursor.index = index;
			self.cursor.end = end;
			self.cursor.raw = raw;
			self.adopted = true;
			drop_finishing(&mut self.carry);
		}
	}

	/// The serving route's copy to continue this group from once its copy looks past itself for
	/// `cause`, or the error that ends the read instead.
	fn replacement(&mut self, cause: Cause, waiter: &kio::Waiter) -> Poll<Result<super::resume::Replacement>> {
		// An ordinal FETCH would request different content after an Object ID gap.
		if self.cursor.state.read().sparse() {
			return Poll::Ready(Err(Error::Unsupported));
		}
		let index = self.cursor.index as u64;
		let recover = self.recover_mut().expect("only a recovering group needs a replacement");
		let replacement = ready!(recover.poll(index, &cause, waiter))?;
		let failed = match cause {
			Cause::Failed(err) => Some(err),
			Cause::Stalled | Cause::Closed | Cause::Cut => None,
		};
		// A plain read inflates from frame 0, which a replacement starting later lacks
		// when the failed route's head was not lent to it.
		if !self.cursor.raw
			&& replacement.group.first_frame() > 0
			&& replacement.group.cursor.state.read().flate.is_some()
		{
			return Poll::Ready(Err(failed.unwrap_or(Error::Lagged)));
		}
		// A copy that shed the frame read next can't continue it, and recovering onto it
		// again would only fail the same way. One that starts past it lags only itself.
		if let Err(err) = replacement
			.group
			.cursor
			.state
			.read()
			.check_read(self.cursor.index, self.cursor.raw)
			&& !matches!(err, Error::Lagged)
		{
			return Poll::Ready(Err(failed.unwrap_or(err)));
		}
		Poll::Ready(Ok(replacement))
	}

	/// Whether the subscription this group was handed out under has given up on it, waking
	/// once it does.
	///
	/// A publisher still writing the group polls this while it waits on its own transport,
	/// which the group's reads cannot see: once the `max` of the live joins reaching it
	/// ([`Start::Live`](crate::track::Start::Live)) expires the group, it abandons
	/// the stream, even with every frame already read off. It abandons it too once
	/// [`Self::poll_finished`] fails. Stays `true` once set.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn poll_expired(&mut self, waiter: &kio::Waiter) -> bool {
		self.poll_expiry(waiter, true)
	}

	/// Whether the group has aged past `budget` under the subscription it was handed out
	/// under, waking once it does: a range wanting it for that long stops wanting it then,
	/// though another may still. `false` for a group handed out under none.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_aged(&self, budget: std::time::Duration, waiter: &kio::Waiter) -> bool {
		(self.expiry.as_ref()).is_some_and(|expiry| expiry.aged(budget, self.recover(), waiter))
	}

	/// Apply the drift budget to a read that found nothing and is about to park, failing
	/// it with `Error::Stream(StreamError::Old)` once the budget gives up.
	///
	/// A group with frames in hand is always drained to its end: the budget bounds a
	/// group that has *stalled* while the live edge moved on, not one whose reader is
	/// merely slower than the wire. Judging every read instead would truncate the tail
	/// of every group, since the arrival of the next group is exactly what makes the
	/// current one no longer newest.
	///
	/// A reader that took every frame still fails: the producer never finished the
	/// group, so a clean end would pass the prefix off as the whole group to anyone it
	/// is served to.
	///
	/// Keeping it off the ready path also keeps it off the hot path: evaluating the
	/// policy walks the track's group cache under its lock, which is shared by every
	/// subscriber of that track.
	fn poll_expired_if_blocked<T>(&mut self, waiter: &kio::Waiter, res: Poll<Result<T>>) -> Poll<Result<T>> {
		match res.is_pending() && self.poll_expiry(waiter, false) {
			true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			false => res,
		}
	}

	/// Apply the drift budget, judging even a group whose cursor has nothing left to
	/// discard when `held`, since its reader still holds data from it.
	fn poll_expiry(&mut self, waiter: &kio::Waiter, held: bool) -> bool {
		if !self.expired
			&& (held || self.expiry_pending())
			&& let Some(budget) = (self.expiry.as_ref()).and_then(|expiry| expiry.is_expired(self.recover(), waiter))
		{
			self.expired = true;
			let _ = self.delivery.stale_under.set(budget);
			// Another read, such as `poll_expired`, may judge a frame read parked before it.
			Idle::disarm(&mut self.idle);
			if !self.delivery.stale_counted.swap(true, Ordering::Relaxed) {
				self.stats.stale(self.cursor.unread_content());
			}
		}
		self.expired
	}

	/// The budget this group was judged stale under, `Duration::MAX` for the publisher's max
	/// age, or `None` while it was not.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn expired_under(&self) -> Option<std::time::Duration> {
		self.delivery.stale_under.get().copied()
	}

	/// Whether expiry can still discard content or unblock a group that may grow.
	fn expiry_pending(&self) -> bool {
		self.cursor.expiry_pending()
	}

	/// Mark the group as still being read, so a slow batch drain does not expire it.
	pub(crate) fn keep_alive(&self) {
		self.cursor.state.read().charge.refresh();
	}

	/// Record a cache access from the consumer side: a parked group re-offered to
	/// its subscriber. Same stamp as [`Producer::cache_refresh`].
	pub(super) fn cache_refresh(&self) {
		self.keep_alive();
	}

	/// The parent track's timescale, or `None` when it declared no timeline.
	pub fn timescale(&self) -> Option<Timescale> {
		self.delivery.timescale
	}

	/// When the group was created at this hop, before its first frame, on the ambient clock:
	/// when its header was received, or when it was fetched or created here.
	///
	/// Fixed for the consumer's life, so a reader that pulls the group late still measures
	/// from when it landed, as [`frame::Frame::created`] does for each frame. A consumer
	/// resumed onto a replacement copy keeps the original group's arrival.
	pub fn created(&self) -> crate::clock::Instant {
		self.delivery.created
	}

	/// The draft the parent track's moq-transport publisher spoke, which serialized every
	/// object's properties, or `None` for a moq-lite one.
	#[cfg(feature = "async")]
	pub(crate) fn ietf(&self) -> Option<crate::ietf::Version> {
		self.delivery.ietf
	}

	/// The index of the next frame this consumer will return.
	///
	/// Starts at 0, or at the group's first available frame once [`Self::with_range`] has
	/// clamped it, and advances by one per frame read.
	pub fn index(&self) -> u64 {
		self.cursor.index as u64
	}

	/// Limit subsequent reads to these frame indices without rewinding read progress,
	/// returning `self` for chaining.
	///
	/// `2..=5` includes frames 2 through 5; `2..5` excludes frame 5, and `..0` is the empty
	/// range. The start skips ahead, clamped *up* to the group's first available frame:
	/// frames the group never held (see `Producer::start_at`) can't be returned, so read
	/// [`Self::index`] back to learn where the cursor landed. A start below the cursor is
	/// ignored, since those frames may already have been handed out. The end is assigned:
	/// reads past it end cleanly (`None`), as if the group finished there, and an omitted
	/// end removes the cap. Raising the cap re-offers frames that are still cached.
	pub fn with_range(mut self, frames: impl RangeBounds<u64>) -> Self {
		Idle::disarm(&mut self.idle);
		let (start, end) = super::subscription::key_bounds(frames);
		let from = self.position();
		self.cursor.start_at(start);
		self.skipped(from);
		self.cursor.end = end.map(|end| usize::try_from(end).unwrap_or(usize::MAX));
		self
	}

	/// Cap reads before frame `end`, or remove the cap with `None`, without moving the
	/// start, which [`Self::with_range`] would clamp up to the first available frame.
	pub(crate) fn with_end(mut self, end: impl Into<Option<u64>>) -> Self {
		self.end_at(end);
		self
	}

	/// [`Self::with_end`] in place.
	pub(crate) fn end_at(&mut self, end: impl Into<Option<u64>>) {
		Idle::disarm(&mut self.idle);
		self.cursor.end = end.into().map(|end| usize::try_from(end).unwrap_or(usize::MAX));
	}

	/// Advance the read cursor to `index`, skipping every frame below it.
	///
	/// Unlike [`Self::with_range`], this does not clamp past a requested frame the group
	/// never held. A `Producer::start_at` floor above `index` makes a read fetch the
	/// frames below it, from a front's route or the track's [`crate::track::Requests`]
	/// handlers, and surfaces as [`Error::Lagged`] when neither can serve them.
	pub fn skip_to(&mut self, index: u64) {
		Idle::disarm(&mut self.idle);
		let from = self.position();
		self.cursor.skip_to(index);
		self.skipped(from);
	}

	/// The number of frames written so far (completed plus any in-flight), independent of
	/// how many this consumer has read. The final total once the group is finished.
	pub fn frame_count(&self) -> usize {
		let state = self.cursor.state.read();
		state.outcome.frames().unwrap_or(state.next_index)
	}

	/// Where the group ends in its track's timescale, once its producer finished it whole
	/// with [`Producer::finish_at`], kept after its cache is released: `None` while it is open,
	/// when it was aborted unfinished, or when it finished without an end.
	pub fn end(&self) -> Option<u64> {
		match self.cursor.state.read().outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			_ => None,
		}
	}

	/// The next frame, as a consumer for chunked reading.
	///
	/// Returns None if the group is finished and the index is out of range, or the cursor
	/// passed the [`Self::with_range`] cap.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Consumer>>> {
		self.poll_next_frame_as::<false>(waiter)
	}

	/// Read the next frame's header without waiting for a locally compressed slice to commit.
	pub(crate) fn poll_next_header(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Header>>> {
		self.poll_next_frame_as::<true>(waiter)
			.map_ok(|frame| frame.map(|frame| frame.header()))
	}

	fn poll_next_frame_as<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		let res = match !self.resumes() {
			true => match self.poll_next_frame_once::<HEADER>(waiter) {
				// A frame still arriving loses its rest if the pool evicts the copy, which a
				// flight of the group from that frame brings instead.
				Poll::Ready(Ok(Some(frame))) if self.cursor.partial => {
					let index = self.cursor.index as u64 - 1;
					Poll::Ready(Ok(Some(frame.with_flight(self.start, index))))
				}
				res => self.ended_on(res),
			},
			false => match (
				self.poll_resumed(waiter, Self::poll_next_frame_once::<HEADER>),
				self.recover(),
			) {
				// A frame read from a copy that may fail too carries on the same way.
				(Poll::Ready(Ok(Some(frame))), Some(recover)) if !HEADER => Poll::Ready(Ok(Some(
					frame.with_recover(recover.clone(), self.cursor.index as u64 - 1),
				))),
				(res, _) => self.ended_on(res),
			},
		};
		// The cursor moved past a frame that may still be arriving, which a whole-frame read
		// parked on it waits out: that read never hears of the move.
		if let Poll::Ready(Ok(Some(_))) = &res {
			Idle::disarm(&mut self.idle);
		}
		res
	}

	/// Pass a read through, releasing the track demand once it reached the group's end,
	/// or asking for a new group once it reached a frame the copy shed.
	fn ended_on<T>(&self, res: Poll<Result<Option<T>>>) -> Poll<Result<Option<T>>> {
		match res {
			Poll::Ready(Ok(None)) => self.release_if_finished(),
			Poll::Ready(Err(Error::Stream(StreamError::Evicted))) => {
				if let Some(track) = self.cursor.cache.track() {
					track::TrackState::shed_read(track.read(), self.info.start);
				}
			}
			_ => {}
		}
		res
	}

	/// Release the track demand this group holds once it finished, since the track owes it
	/// nothing more. A range cap ends only this reader, and can be raised, so it keeps it.
	fn release_if_finished(&self) {
		if let Some(expiry) = &self.expiry
			&& self.cursor.state.read().outcome.frames().is_some()
		{
			expiry.ended();
		}
	}

	fn poll_next_frame_once<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		self.poll_flown(waiter, Self::poll_next_frame_copy::<HEADER>)
	}

	fn poll_next_frame_copy<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<frame::Consumer>>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let expiry = self
			.expiry
			.as_ref()
			.map(|policy| frame::Expiry::new(policy.clone(), self.stats.clone(), self.delivery.clone()));
		let res = self.cursor.poll_next_frame::<HEADER>(waiter, &mut self.stats, expiry);
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Read the next frame (timestamp and payload) all at once, without blocking.
	pub fn poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Frame>>> {
		self.poll_read_as(waiter, Prefetch::pop)
	}

	/// Read the next frame as stored, so a frame in segments stays in them.
	#[cfg(feature = "async")]
	fn poll_read_cached(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Cached>>> {
		self.poll_read_as(waiter, Prefetch::pop_cached)
	}

	/// Read the next frame through the prefetch with `take`, which picks its form.
	///
	/// A read that parked is answered again with `Pending` until something it parked on
	/// fires: the group, its expiry, the reader's subscription, or the route. A read parks
	/// only with its prefetch drained, so `take` does not change that answer.
	///
	/// The gate is set up once a read parks twice in a row, as it does for a task that polls
	/// it whenever another reader wakes, and arms on the read after: a group read whose next
	/// poll is its own wake, as one task per group has it, never pays for one.
	fn poll_read_as<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		// Most reads of a backlog: kept off the read path below, whose bookkeeping costs
		// every frame drained more than the pop.
		if let Some(frame) = self.take_prefetched(take) {
			return Poll::Ready(Ok(Some(frame)));
		}
		if Idle::parked(&self.idle, (), waiter) {
			return Poll::Pending;
		}
		let mut gate = self.idle.is_some().then(|| Idle::start(&mut self.idle, waiter));
		let read = gate.as_mut().map_or(waiter, |gate| gate.waiter());
		// Read once, carried across route changes when the group came from a front. One call
		// site keeps the read inline: a second costs every frame drained a call frame.
		let res = match !self.resumes() {
			true => self.poll_read_frame_once(read, take),
			false => self.poll_resumed(read, |this, waiter| this.poll_read_frame_once(waiter, take)),
		};
		let parked = res.is_pending();
		match gate {
			Some(gate) => gate.finish(&mut self.idle, (), parked),
			None => {
				if parked && self.parked {
					// Parked twice in a row: the next read parks through a gate. Unarmed, since
					// this read registered on the task's own waiter, not the gate's.
					Idle::start(&mut self.idle, waiter).finish(&mut self.idle, (), false);
				}
				self.parked = parked;
			}
		}
		self.ended_on(res)
	}

	/// Read the next frame with its relay metadata, for wire egress.
	#[cfg(feature = "async")]
	pub(crate) fn poll_read_object(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<frame::Object>>> {
		// Every frame is served through the cursor's prefetch, which holds its fields.
		let frame = ready!(self.poll_read_cached(waiter))?;
		Poll::Ready(Ok(frame.map(|frame| frame::Object {
			frame,
			fields: self.cursor.prefetch.take_fields(),
			inflated: self.cursor.prefetch.take_inflated(),
		})))
	}

	fn poll_read_frame_once<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		self.poll_flown(waiter, |this, waiter| this.poll_read_frame_copy(waiter, take))
	}

	/// Read through `read` from the copy the cursor reads, carried onto a flight once that
	/// copy shed the frame read next, and from a flight onto a copy further along once one
	/// admits the reader (see [`track::board`]).
	fn poll_flown<T>(
		&mut self,
		waiter: &kio::Waiter,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
	) -> Poll<Result<Option<T>>> {
		let mut boarded = false;
		loop {
			ready!(self.poll_boarding(waiter))?;
			if let Some(ride) = self.ride_mut()
				&& ride.aboard
				&& self.cursor.prefetch.is_drained()
				&& let Some(track) = self.cursor.cache.track()
				&& let Some((copy, flight)) = track::hand_over(&track, self)
			{
				let skip = self.ride_mut().map_or(0, |ride| ride.skip);
				self.adopt_copy(copy);
				self.set_ride((flight || skip > 0).then(|| Ride::aboard(flight, skip)));
			}
			let res = read(self, waiter);
			if let Poll::Ready(Ok(Some(_))) = &res
				&& let Some(ride) = self.ride_mut()
				&& ride.skip > 0
			{
				ride.skip -= 1;
				continue;
			}
			if !matches!(res, Poll::Ready(Err(_))) {
				return res;
			}
			if ready!(self.poll_successor(waiter))? {
				continue;
			}
			if !self.board(&mut boarded) {
				return res;
			}
		}
	}

	/// Board a flight, or a copy riding one, for the frames the copy read next shed or lost.
	/// Returns whether it did. `boarded` says it already did in this read: the copy just
	/// boarded shed the frame before the reader took it, so pool debt outruns the reader, and
	/// boarding again now would fare no better.
	fn board(&mut self, boarded: &mut bool) -> bool {
		if !self.shed_next() || std::mem::replace(boarded, true) {
			return false;
		}
		let Some(track) = self.cursor.cache.track() else {
			return false;
		};
		// A rider still skipping to its frame keeps what it has left to skip.
		let skip = self.ride_mut().map_or(0, |ride| ride.skip);
		match track::board(&track, self) {
			None => return false,
			Some(track::Board::Ride(copy, flight)) => {
				self.adopt_copy(copy);
				self.set_ride(Some(Ride::aboard(flight, skip)));
			}
			Some(track::Board::Wait(boarding)) => self.set_ride(Some(Ride {
				boarding: Some(boarding),
				aboard: true,
				skip,
			})),
		}
		true
	}

	/// Wait for the flight this reader is boarding, if any, and move onto it. Fails with
	/// `Error::Stream(StreamError::Evicted)` when nothing serves the frame, so the shed read stands, or
	/// `Error::Stream(StreamError::Old)` when its handler judged the group stale or the reader's budget gave up
	/// on the wait. A reader capped where it stands needs nothing from the flight, so it
	/// waits only once its cap is raised.
	fn poll_boarding(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.cursor.capped() {
			return Poll::Ready(Ok(()));
		}
		let Some(ride) = self.ride_mut() else {
			return Poll::Ready(Ok(()));
		};
		// Frames still to drop when the flight boarded, before the ones it starts below the
		// reader.
		let pending = ride.skip;
		let Some(boarding) = &mut ride.boarding else {
			return Poll::Ready(Ok(()));
		};
		let copy = match boarding.poll(waiter) {
			Poll::Ready(Ok(copy)) => copy,
			Poll::Ready(Err(err)) => {
				self.set_ride(None);
				return Poll::Ready(Err(track::flight_failed(err)));
			}
			// The copy read brings the reader nothing more, even one its pool evicted, which
			// leaves no frame to expire: the budget judges the wait itself.
			Poll::Pending => {
				return match self.poll_expiry(waiter, true) {
					true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					false => Poll::Pending,
				};
			}
		};
		let start = usize::try_from(boarding.frame()).unwrap_or(usize::MAX);
		let start = start.min(self.cursor.index);
		let skip = pending + (self.cursor.index - start);
		self.adopt_copy(copy);
		self.cursor.index = start;
		self.set_ride(Some(Ride::aboard(true, skip)));
		Poll::Ready(Ok(()))
	}

	/// Continue on another copy of this group in the same track once the copy read failed or
	/// ended at a cut short of the reader's cap, such as a re-offer held while that copy was
	/// still arriving (see [`track::successor`]).
	/// Returns whether the reader moved to one, or `Error::Stream(StreamError::Old)` once its budget gives up
	/// on the wait.
	fn poll_successor(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		let Some(copy) = ready!(self.poll_successor_at(waiter, self.cursor.index))? else {
			return Poll::Ready(Ok(false));
		};
		self.adopt_copy(copy);
		Poll::Ready(Ok(true))
	}

	/// The copy that continues this reader from frame `index`, at or past its cursor, once
	/// the copy read failed or ended at a cut short of its cap; see [`Self::poll_successor`].
	fn poll_successor_at(&mut self, waiter: &kio::Waiter, index: usize) -> Poll<Result<Option<Consumer>>> {
		{
			let state = self.cursor.state.read();
			// Only a delivery failure: content that failed to inflate is the group's under its
			// name, and a frame this reader took from the copy partly is lost with it. Ordinals
			// stand for frames only on a dense copy. A copy cut short at the back that the
			// reader's raised cap passed lacks the rest, like a failed one.
			if self.expired
				|| self.carry.as_ref().is_some_and(|carry| carry.ride.is_some())
				|| (state.outcome.error().is_none() && !state.past_cut(index))
				|| (!self.cursor.raw && state.malformed())
				|| (self.cursor.partial && state.committed() < self.cursor.index)
				|| state.sparse()
			{
				return Poll::Ready(Ok(None));
			}
		}
		let Some(track) = self.cursor.cache.track() else {
			return Poll::Ready(Ok(None));
		};
		match track::successor(&track, self, index, waiter) {
			Poll::Ready(copy) => Poll::Ready(Ok(copy)),
			// A stall the budget bounds, though the copy read can receive nothing more.
			Poll::Pending => match self.poll_expiry(waiter, true) {
				true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
				false => Poll::Pending,
			},
		}
	}

	/// Whether this copy can continue `reader` from frame `index`.
	pub(super) fn continues(&self, reader: &Consumer, index: usize) -> bool {
		let raw = reader.cursor.raw;
		let state = self.cursor.state.read();
		// A plain read inflates from frame 0, and a copy that shed the frame can't serve it.
		!state.sparse()
			&& (raw || state.flate.is_none() || state.offset == 0)
			&& state.check_read(index, raw).is_ok()
			// Inflating a frame past the inflated ones needs every slice since, so none shed.
			&& state.plain(raw).is_none_or(|plain| {
				let len = plain.len.load(Ordering::Acquire);
				len > index || len >= state.held()
			})
	}

	fn recover(&self) -> Option<&super::resume::Recover> {
		self.carry.as_ref()?.recover.as_ref()
	}

	/// Drop the recovery once the group ended: no route is needed for it any more.
	fn let_go(&mut self) {
		if let Some(carry) = &mut self.carry {
			carry.recover = None;
		}
	}

	/// Whether this reader read to the end of a copy that closed the group short of a known
	/// end, as a FIN without GROUP_END does, below the reader's own cap: the group may hold
	/// more than this copy got.
	fn closed_short(&self) -> bool {
		!self.cursor.capped()
			&& matches!(
				self.cursor.state.read().outcome,
				Outcome::Finished(frames, None) | Outcome::Released(frames, None, _) if self.cursor.index >= frames
			)
	}

	/// End every later read with `err`, which a route change no longer undoes, and return it.
	/// The recovery goes, so no replaced copy stays subscribed for a read that ended.
	fn fail(&mut self, err: Error) -> Error {
		let carry = self.carry.get_or_insert_default();
		carry.recover = None;
		carry.failed = Some(err.clone());
		err
	}

	/// Whether reads go through [`Self::poll_resumed`]: the group carries on across route
	/// changes, or a failure that ended it stands.
	fn resumes(&self) -> bool {
		self.carry
			.as_ref()
			.is_some_and(|carry| carry.recover.is_some() || carry.failed.is_some())
	}

	/// Whether the copy read closed the group short below a frame this reader read, from the
	/// copy before it: not only below frames it skipped.
	fn closed_past(&self) -> bool {
		let index = self.position();
		let unread = self.carry.as_ref().map_or(0..0, |carry| carry.unread.clone());
		self.cursor
			.state
			.read()
			.outcome
			.frames()
			.is_some_and(|frames| index > frames && !(unread.start <= frames && unread.end >= index))
	}

	fn recover_mut(&mut self) -> Option<&mut super::resume::Recover> {
		self.carry.as_mut()?.recover.as_mut()
	}

	fn ride_mut(&mut self) -> Option<&mut Ride> {
		self.carry.as_mut()?.ride.as_mut()
	}

	fn set_ride(&mut self, ride: Option<Ride>) {
		match (&mut self.carry, ride) {
			(Some(carry), ride) => carry.ride = ride,
			(None, Some(ride)) => {
				self.carry = Some(Box::new(Carry {
					recover: None,
					ride: Some(ride),
					finishing: None,
					failed: None,
					unread: 0..0,
				}))
			}
			(None, None) => {}
		}
	}

	/// Whether the copy read lacks the frame read next, having shed it or started past it,
	/// rather than failing. Ordinals stand for frames only on a dense group, so only one
	/// boards a flight. A plain read of a compressed copy also loses a frame its inflated copy
	/// shed, which the decoder, already past it, cannot inflate again. A group handed out
	/// from a front recovers a frame its copy started past from a route instead. A copy the
	/// pool evicted, such as with a frame still arriving, lacks every frame from the reader's
	/// on, as if shed: the reader is owed the rest of the group, which a flight brings.
	fn shed_next(&self) -> bool {
		let state = self.cursor.state.read();
		let index = self.cursor.index;
		if state.sparse() {
			return false;
		}
		if state.outcome.evicted() {
			return true;
		}
		if state.outcome.error().is_some() {
			return false;
		}
		if index < state.offset {
			return self.recover().is_none();
		}
		index < state.held() || state.plain(self.cursor.raw).is_some_and(|plain| plain.shed_past(index))
	}

	/// Whether reading from frame `index` can fetch the frames below where this copy starts:
	/// a front recovers them from a route, and a track's [`track::Requests`] handlers serve
	/// them as a flight. A failed or refused fetch fails the read.
	pub(crate) fn fetches_from(&self, index: u64) -> bool {
		let state = self.cursor.state.read();
		if index >= state.offset as u64 {
			return true;
		}
		if state.outcome.error().is_some() || state.sparse() {
			return false;
		}
		drop(state);
		self.recover().is_some() || self.cursor.cache.track().is_some_and(|track| track::flies(&track))
	}

	/// Start reads at frame `index`, even below the first frame this copy holds, which a read
	/// then fetches (see [`Self::fetches_from`]). A start below the cursor is ignored.
	#[cfg(feature = "async")]
	pub(crate) fn fetching_from(mut self, index: u64) -> Self {
		self.skip_to(index);
		self
	}

	/// Read the same frames from `copy` from here on, keeping this reader's place and cap.
	fn adopt_copy(&mut self, copy: Consumer) {
		let (index, end, raw) = (self.cursor.index, self.cursor.end, self.cursor.raw);
		// Another read may move the cursor while a frame read is parked on the old copy.
		Idle::disarm(&mut self.idle);
		self.cursor = copy.cursor;
		self.cursor.index = index;
		self.cursor.end = end;
		self.cursor.raw = raw;
		drop_finishing(&mut self.carry);
	}

	/// The frames this reader has yet to read from `index` on: up to its cap.
	pub(super) fn unread(&self, index: usize) -> Bounds {
		Bounds {
			start: index as u64,
			end: self.cursor.end.map(|end| end as u64),
		}
	}

	/// One past the last frame the copy read committed.
	pub(super) fn committed(&self) -> usize {
		self.cursor.state.read().committed()
	}

	fn poll_read_frame_copy<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let res = self.cursor.poll_read_frame(waiter, &mut self.stats, take);
		self.poll_expired_if_blocked(waiter, res)
	}

	/// Read the next frame (timestamp and payload) all at once.
	#[cfg(feature = "async")]
	pub async fn read_frame(&mut self) -> Result<Option<frame::Frame>> {
		// Without building a future or allocating a waker.
		if let Some(frame) = self.take_prefetched(Prefetch::pop) {
			return Ok(Some(frame));
		}
		kio::wait(|waiter| self.poll_read_frame(waiter)).await
	}

	/// The next frame from the prefetched batch, through `take`. A read parks only with its
	/// batch drained, so neither the drift budget, which judges only a read that would park,
	/// nor the idle gate, nor a route applies: one adopted onto a new copy starts empty.
	fn take_prefetched<T>(&mut self, take: impl Fn(&mut Prefetch) -> Option<T>) -> Option<T> {
		if self.expired || self.cursor.capped() {
			return None;
		}
		let frame = take(&mut self.cursor.prefetch)?;
		self.cursor.refresh_if_stale();
		self.cursor.index += 1;
		Some(frame)
	}

	/// Fill `out` with every frame that is ready, up to its capacity, without blocking.
	///
	/// This is a short read: it returns as soon as anything is ready rather than
	/// waiting for `out` to fill. A zero count means the group ended when the buffer
	/// has non-zero capacity.
	#[cfg(feature = "async")]
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn poll_read_frames<const N: usize>(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut frame::Buffer<N>,
	) -> Poll<Result<usize>> {
		out.clear();
		if out.capacity() == 0 {
			return Poll::Ready(Ok(0));
		}

		while !out.is_full() {
			match self.poll_read_frame(waiter) {
				Poll::Ready(Ok(Some(frame))) => out.push(frame).expect("buffer capacity checked"),
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) => {
					if out.is_empty() {
						return Poll::Ready(Err(err));
					}
					break;
				}
				Poll::Pending if !out.is_empty() => break,
				Poll::Pending => return Poll::Pending,
			}
		}

		Poll::Ready(Ok(out.len()))
	}

	/// Fill `out` with every frame that is ready, blocking until a frame arrives or
	/// the group ends. Returns the current batch, empty only at the end of the group.
	#[cfg(feature = "async")]
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) async fn read_frames<'a, const N: usize>(
		&mut self,
		out: &'a mut frame::Buffer<N>,
	) -> Result<&'a mut [frame::Frame]> {
		kio::wait(|waiter| self.poll_read_frames(waiter, out)).await?;
		Ok(out.filled_mut())
	}

	/// This cursor's next frame index once the group terminates, or this cursor reaches
	/// the end of its range.
	///
	/// This answers for the cursor, not the group: a reader that drained every frame gets the
	/// clean end even if the group was aborted afterwards to release its cache, while one that
	/// stopped short gets that abort. A prior [`Self::skip_to`] contributes to the index even
	/// though those frames were not read. Use [`Self::frame_count`] for the producer's total.
	///
	/// An error means the frames this cursor has yet to read are gone (evicted, cut, or
	/// failed upstream) and no route will continue them.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		let res = match !self.resumes() {
			true => self.poll_finished_once(waiter),
			// A reader at the end of a copy that closed the group short reads on from the route
			// that replaced it, as a frame read does, so its end is that copy's.
			false => self
				.poll_resumed(waiter, |this, waiter| {
					this.poll_finished_once(waiter)
						.map(|res| res.map(|index| (!this.closed_short()).then_some(index)))
				})
				.map(|res| res.map(|index| index.unwrap_or(self.position() as u64))),
		};
		if let Poll::Ready(Ok(_)) = res {
			self.release_if_finished();
		}
		res
	}

	/// Like a frame read, a failed copy's end waits out a re-offer held for the group and
	/// reports the end of the copy that took it over (see [`Self::poll_successor`]), or of
	/// the flight that brings the frames the copy shed or lost.
	fn poll_finished_once(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		let mut boarded = false;
		loop {
			ready!(self.poll_boarding(waiter))?;
			let res = self.poll_finished_copy(waiter);
			if !matches!(res, Poll::Ready(Err(_))) {
				return res;
			}
			// Frames this reader already prefetched, and those a copy cut short of its cap
			// still holds up to the cut, are read before a successor is needed, so the end is
			// judged past them, without leaving them behind.
			let mut drained = self.cursor.index + self.cursor.prefetch.buffered().0 as usize;
			{
				let state = self.cursor.state.read();
				if let Some(cut) = state.cut()
					&& self.cursor.end.is_none_or(|end| end > cut)
					&& state.check_read(drained, self.cursor.raw).is_ok()
				{
					drained = drained.max(cut);
				}
			}
			if drained > self.cursor.index {
				return self.poll_finished_past(waiter, drained, res);
			}
			if !ready!(self.poll_successor(waiter))? && !self.board(&mut boarded) {
				return res;
			}
		}
	}

	/// This reader's end once it drained its prefetch up to `drained`: its cap's, if
	/// that comes first, else the end of the copy that continues it from there, judged on a
	/// copy of the reader so its cursor stays on the frames still to drain. `failed` is the
	/// copy's own answer, which stands without one.
	fn poll_finished_past(
		&mut self,
		waiter: &kio::Waiter,
		drained: usize,
		failed: Poll<Result<u64>>,
	) -> Poll<Result<u64>> {
		let index = self.position() as u64;
		if self.cursor.end.is_some_and(|end| drained >= end) {
			return Poll::Ready(Ok(index));
		}
		let kept = self.carry.as_mut().and_then(|carry| carry.finishing.take());
		let mut next = match kept {
			// It hands over to a later copy itself, should it fail too. A cap or mode changed
			// since asks again: the copy kept may not cover the new range.
			Some((at, next))
				if at == drained && next.cursor.end == self.cursor.end && next.cursor.raw == self.cursor.raw =>
			{
				next
			}
			_ => {
				let copy = ready!(self.poll_successor_at(waiter, drained))?;
				let mut next = self.clone();
				next.cursor.index = drained;
				match copy {
					Some(copy) => {
						next.adopt_copy(copy);
						next.cursor.index = drained;
					}
					// Nothing replaced the copy, so the frames past the prefetch come on a
					// flight, as they would for the reader once it drains that far.
					None if next.board(&mut false) => {}
					None => return failed,
				}
				next
			}
		};
		match next.poll_finished_once(waiter) {
			Poll::Ready(res) => {
				// The failed copy holds no end, so the copy that answered releases the demand.
				if res.is_ok() {
					next.release_if_finished();
				}
				Poll::Ready(res.map(|_| index))
			}
			Poll::Pending => {
				// Dropped, it would leave the copy unwanted, and a fetch could abandon it.
				self.carry.get_or_insert_default().finishing = Some((drained, next));
				match self.poll_expiry(waiter, true) {
					true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
					false => Poll::Pending,
				}
			}
		}
	}

	fn poll_finished_copy(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64>> {
		if self.expired {
			return Poll::Ready(Err(Error::Stream(StreamError::Old)));
		}
		let index = self.cursor.index;
		// Where the reader stands, past the frames a compressed flight it boarded still
		// inflates from frame 0 and drops.
		let position = self.position() as u64;
		// Reads end cleanly at the range's end, whatever becomes of the frames past it.
		if self.cursor.capped() {
			return Poll::Ready(Ok(position));
		}
		let (raw, end) = (self.cursor.raw, self.cursor.end);
		// Frames already prefetched are this cursor's whatever the group sheds since, so
		// only the first one past them can be evicted.
		let mut unread = index + self.cursor.prefetch.buffered().0 as usize;
		// The frames below where this copy starts come from a flight, and the group ends
		// where this copy does.
		let offset = self.cursor.state.read().offset;
		if unread < offset && self.recover().is_none() && self.fetches_from(unread as u64) {
			unread = offset;
		}
		let res = self
			.cursor
			.poll(waiter, |state| state.poll_end(index, unread, raw, end))
			.map(|res| res.map(|()| position));
		self.poll_expired_if_blocked(waiter, res)
	}
}

impl Cursor {
	/// Whether this cursor still has unread content or may receive another frame.
	fn expiry_pending(&self) -> bool {
		if self.capped() {
			return false;
		}

		let state = self.state.read();
		state.outcome.error().is_none() && state.outcome.frames().is_none_or(|fin| self.index < fin)
	}

	/// Content this cursor has neither returned nor already counted in a prefetch batch.
	fn unread_content(&self) -> stats::Content {
		let prefetched = self.prefetch.buffered().0 as usize;
		let start = self.index.saturating_add(prefetched);
		let end = self.end.unwrap_or(usize::MAX);
		self.state.read().content_range(start, end)
	}

	/// Record prefetched reads, updating the eviction rank once per sampled tick.
	fn refresh_if_stale(&mut self) {
		self.alive.access.touch();
		let tick = self.cache.pool().now();
		if tick != self.refreshed {
			self.state.read().charge.refresh();
			self.refreshed = tick;
		}
	}

	// A helper to automatically apply Dropped if the state is closed without an error.
	fn poll<F, R>(&self, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
	where
		F: Fn(&kio::Ref<'_, GroupState>) -> Poll<Result<R>>,
	{
		Poll::Ready(match ready!(self.state.poll(waiter, f)) {
			Ok(res) => res,
			// We try to clone abort just in case the function forgot to check for terminal state.
			Err(state) => Err(state.outcome.error().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Whether the cursor has passed the `end_at` cap.
	fn capped(&self) -> bool {
		self.end.is_some_and(|end| self.index >= end)
	}

	fn start_at(&mut self, index: u64) {
		let index = usize::try_from(index).unwrap_or(usize::MAX);
		let index = index.max(self.state.read().offset);
		if index <= self.index {
			return;
		}
		self.index = index;
		// The batch was drained from below the new cursor, so it can't be reused.
		self.prefetch = Prefetch::default();
		self.partial = false;
	}

	fn skip_to(&mut self, index: u64) {
		let index = usize::try_from(index).unwrap_or(usize::MAX);
		if index <= self.index {
			return;
		}
		self.index = index;
		self.prefetch = Prefetch::default();
		// The frame handed out partly is given up below the skip, so a failure tears nothing.
		self.partial = false;
	}

	fn poll_next_frame<const HEADER: bool>(
		&mut self,
		waiter: &kio::Waiter,
		stats: &mut stats::Meter,
		expiry: Option<frame::Expiry>,
	) -> Poll<Result<Option<frame::Consumer>>> {
		if self.capped() {
			return Poll::Ready(Ok(None));
		}
		let end = self.end.unwrap_or(usize::MAX);

		// Hand out any frames a prior read_frame prefetched before touching the tail.
		// Their bytes were already counted at the batch fill, so the frame::Consumer
		// carries no meter.
		if let Some(frame) = self.prefetch.pop_cached() {
			self.refresh_if_stale();
			self.index += 1;
			self.partial = false;
			let tail = self.index.saturating_add(self.prefetch.buffered().0 as usize)..end;
			let info = frame::Info {
				size: frame.payload.len() as u64,
				timestamp: frame.timestamp,
			};
			let source = frame::Source::Complete(frame.payload);
			let header = frame::Header {
				info,
				fields: self.prefetch.take_fields(),
				inflated: self.prefetch.take_inflated(),
			};
			let frame = frame::Consumer::new(self.state.clone(), header, source);
			return Poll::Ready(Ok(Some(match expiry {
				Some(expiry) => frame.with_expiry(expiry.for_frame(tail, false)),
				None => frame,
			})));
		}

		let (index, raw) = (self.index, self.raw || HEADER);
		// A committed frame comes from the log without the lock, unless a plain read of a
		// compressed group has to inflate it under the lock.
		let committed = match !self.compressed || raw {
			true => self.log.read().get(index as u64).ok().flatten().map(|entry| {
				self.alive.pace.took(entry.end);
				entry.read(self.compressed || self.alive.meta)
			}),
			false => None,
		};
		let (info, source) = match committed {
			Some(read) => {
				self.refresh_if_stale();
				read
			}
			None => match ready!(self.poll(waiter, |state| state.poll_frame_source(index, raw, HEADER))?) {
				None => return Poll::Ready(Ok(None)),
				Some(Source::Ready(info, source)) => (info, source),
				// Inflated with the group's guard released.
				Some(Source::Inflate {
					job,
					local,
					timestamp,
					fields,
				}) => {
					job.run(stats);
					let payload = job.get(local);
					job.plain.trim();
					let payload = payload?;
					let info = frame::Info {
						size: payload.len() as u64,
						timestamp,
					};
					let header = frame::Header {
						info,
						fields,
						inflated: None,
					};
					(header, frame::Source::Complete(payload.into()))
				}
			},
		};

		self.index += 1;
		// A header reader has no in-flight payload to lose if this copy fails.
		self.partial = !HEADER && matches!(source, frame::Source::Partial(_));
		// A direct read (not prefetched): count the frame here; the frame::Consumer
		// counts its bytes per chunk as they're read out.
		stats.frames(1);
		let frame = frame::Consumer::new(self.state.clone(), info, source).with_meter(stats.clone());
		Poll::Ready(Ok(Some(match expiry {
			Some(expiry) => frame.with_expiry(expiry.for_frame(self.index..end, true)),
			None => frame,
		})))
	}

	fn poll_read_frame<T>(
		&mut self,
		waiter: &kio::Waiter,
		stats: &mut stats::Meter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if self.capped() {
			return Poll::Ready(Ok(None));
		}

		// Fast path: serve from the prefetched batch without locking or allocating a waker.
		if let Some(frame) = take(&mut self.prefetch) {
			self.refresh_if_stale();
			self.index += 1;
			return Poll::Ready(Ok(Some(frame)));
		}

		let index = self.index;
		// Never buffer past the cap: `end_at` can be raised later, and those frames must
		// come from the shared state then, not from a batch drained under the old cap.
		let budget = self.end.map_or(usize::MAX, |end| end.saturating_sub(index));

		// The batch is drained: refill it from the log without the lock, unless a plain
		// read of a compressed group has to inflate under it.
		if (!self.compressed || self.raw)
			&& self.prefetch.fill_log(
				&mut self.log,
				&self.alive.pace,
				index,
				budget,
				self.compressed || self.alive.meta,
			) > 0
		{
			self.refresh_if_stale();
			let (frames, bytes) = self.prefetch.buffered();
			stats.frames(frames);
			stats.bytes(bytes);
			return Poll::Ready(Ok(take(&mut self.prefetch).inspect(|_| {
				self.index += 1;
			})));
		}

		// Nothing committed at `index` in the log: refill under a single lock, registering
		// the waiter if nothing is ready. Borrow the two fields disjointly so the closure
		// can fill.
		let prefetch = &mut self.prefetch;
		let raw = self.raw;
		let res = self.state.poll(waiter, |state| {
			state.check_read(index, raw)?;
			// Frames committed since the log was read, or adopted below it. `fill` always
			// resets the batch, so an empty one leaves `len == 0` and the terminal checks
			// below resolve abort/fin/pending.
			let job = prefetch.fill(state, index, budget, raw)?;
			if prefetch.len() > 0 {
				// One stamp covers the whole batch: frames popped from the prefetch
				// don't re-stamp until the next refill, which `CAP` bounds.
				state.charge.refresh();
				return Poll::Ready(Ok(job));
			}
			// Nothing completed at `index`: an in-flight tail waits, otherwise resolve
			// the terminal state (whole-frame reads never stream the partial).
			state.poll_terminal(index).map_ok(|()| None)
		});

		match ready!(res) {
			// Inflated with the group's guard released. Only a group from frame 0 inflates.
			Ok(Ok(Some(job))) => self.prefetch.inflate(&job, index, stats)?,
			Ok(Ok(None)) => {}
			Ok(Err(err)) => return Poll::Ready(Err(err)),
			Err(state) => return Poll::Ready(Err(state.outcome.error().cloned().unwrap_or(Error::Dropped))),
		}

		// The refill already updated the eviction rank under the group lock.
		self.refreshed = self.cache.pool().now();

		// A fresh batch was just filled (empty only on a clean end). Count the whole
		// batch once here, under no lock, so the drained pops that follow stay free.
		let (frames, bytes) = self.prefetch.buffered();
		stats.frames(frames);
		stats.bytes(bytes);

		Poll::Ready(Ok(take(&mut self.prefetch).inspect(|_| {
			self.index += 1;
		})))
	}
}

/// Options for a one-shot [`track::Consumer::fetch_group`] of a past group.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Fetch {
	/// Delivery priority for the fetched group's stream, higher first. Defaults to 0.
	pub priority: i8,

	/// Index of the first frame to fetch within the group. Defaults to 0, the whole group.
	///
	/// Only a route change sets it, filling the hole after a head another route already
	/// delivered. An application always fetches from a group's first frame, since a group is
	/// the unit of decodability, and skips frames locally with [`Consumer::with_range`].
	///
	/// There is no public matching end. Private transport caps retain incomplete cache
	/// provenance, so a bounded reply never answers a later whole-group fetch.
	pub(crate) frame_start: u64,
}

impl Fetch {
	/// Set the delivery priority, returning `self` for chaining.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}
}

#[cfg(test)]
impl Producer {
	/// This group's key read as milliseconds: a first frame there starts the group where its
	/// key says, so test groups start in key order on a millisecond track.
	pub(crate) fn key_time(&self) -> Timestamp {
		Timestamp::from_millis(self.start).expect("a test key fits a timestamp")
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::frame::Frame;
	use bytes::Bytes;
	#[cfg(feature = "async")]
	use futures::FutureExt;

	/// A group's timestamps never decrease: a frame below its predecessor is refused where it
	/// is created, by every write path, and a tie is fine.
	#[test]
	fn a_frame_below_its_predecessor_is_refused() {
		let ms = |ms| Timestamp::from_millis(ms).unwrap();
		for mode in 0..3 {
			for (start, timestamps, refused) in [
				(0, [0, 40, 40], None),
				(0, [0, 80, 40], Some(2)),
				(10, [15, 12, 20], Some(1)),
			] {
				let mut group = Some(Info { start }.produce());
				let consumer = group.as_ref().unwrap().consume();
				let timestamps = timestamps.map(ms);
				let res = match mode {
					1 => {
						let mut frames = frame::Buffer::<3>::new();
						for timestamp in timestamps {
							frames.push(Frame::new(timestamp, Bytes::new())).unwrap();
						}
						group.as_mut().unwrap().write_frames(&mut frames)
					}
					_ => timestamps.into_iter().try_for_each(|timestamp| match mode {
						0 => group.as_mut().unwrap().write_frame(Frame::new(timestamp, Bytes::new())),
						_ => {
							let frame = group.take().unwrap().create_frame(frame::Info { size: 0, timestamp })?;
							group = Some(frame.finish()?);
							Ok(())
						}
					}),
				};
				let label = format!("mode {mode}, start {start}");
				match refused {
					None => res.unwrap(),
					Some(_) => assert!(matches!(res, Err(Error::TimestampMismatch)), "{label}: {res:?}"),
				}
				// A refused batch writes none of it.
				let written = match (mode, refused) {
					(1, Some(_)) => 0,
					(_, refused) => refused.unwrap_or(3),
				};
				assert_eq!(consumer.frame_count(), written, "{label}");
			}
		}
	}

	#[test]
	fn adopted_heads_keep_the_highest_pts_beside_the_tail() {
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: [0, 80, 40]
				.into_iter()
				.map(|ms| Entry::plain(Frame::new(Timestamp::from_millis(ms).unwrap(), Bytes::new()).into(), 0))
				.collect(),
			compressed: false,
			meta: false,
		};
		for tail in [None, Some(20), Some(120)] {
			let mut group = Info { start: 0 }.produce();
			group.start_at(3).unwrap();
			if let Some(ms) = tail {
				group
					.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), Bytes::new()))
					.unwrap();
			}
			group.handle.adopt_head(&head);
			let Timeline::Timed { start, latest } = group.handle.state.read().timeline else {
				panic!("adopted timestamps are timed")
			};
			assert_eq!(start, Timestamp::from_millis(0).unwrap());
			assert_eq!(
				latest,
				Timestamp::from_millis(tail.unwrap_or(0).max(80)).unwrap(),
				"tail {tail:?}"
			);
			group.finish().unwrap();
		}
	}

	#[test]
	fn a_zero_group_pts_keeps_its_track_scale_and_untimed_stays_unstamped() {
		let mut timed = Producer::new(
			Info { start: 0 },
			track::Info::default().with_timescale(Timescale::MICRO),
			Default::default(),
		);
		timed
			.write_frame(Frame::new(Timestamp::from_micros(0).unwrap(), Bytes::new()))
			.unwrap();
		assert_eq!(timed.handle.latest(), Some(Timestamp::from_micros(0).unwrap()));
		timed.finish().unwrap();
		let mut untimed = Info { start: 0 }.produce_untimed();
		assert_eq!(untimed.handle.latest(), None);
		untimed
			.write_frame(Frame::new(crate::Timestamp::unscaled(untimed.start), Bytes::new()))
			.unwrap();
		assert_eq!(untimed.handle.latest(), None);
		untimed.finish().unwrap();
	}

	/// Fields sit beside the frames only from the first fielded one, so every read path
	/// must line them up by index across plain frames and prefetch batches.
	#[test]
	#[cfg(feature = "async")]
	fn object_fields_follow_their_frames_through_every_read() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				Bytes::from_static(b"p"),
			))
			.unwrap();
		let plain = pool.used();
		// Ten fielded frames span two prefetch batches, then plain frames follow.
		for id in 1..=10u64 {
			let header = frame::Header {
				info: frame::Info {
					size: 1,
					timestamp: Timestamp::unscaled(0),
				},
				fields: Some(Arc::new(super::super::object::Fields {
					id: id * 10,
					properties: Default::default(),
				})),
				inflated: None,
			};
			let mut frame = group.create_object(header).unwrap();
			frame.write(Bytes::from_static(b"f")).unwrap();
			group = frame.finish().unwrap();
		}
		assert!(pool.used() > plain + 10, "the metadata table is charged");
		for _ in 0..Prefetch::CAP {
			group
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(group.start),
					Bytes::from_static(b"p"),
				))
				.unwrap();
		}
		let group = group.finish().unwrap();
		let expected = |index: u64| (1..=10).contains(&index).then_some(index * 10);

		let mut objects = group.consume();
		let waiter = kio::Waiter::noop();
		for index in 0..(11 + Prefetch::CAP as u64) {
			let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
				panic!("frame {index} is ready");
			};
			assert_eq!(object.fields.map(|fields| fields.id), expected(index), "frame {index}");
		}

		// A public read leaves the batch's fields for a later streamed read to find.
		let mut mixed = group.consume();
		mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
		for index in 1..Prefetch::CAP as u64 {
			let frame = mixed.next_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(
				frame.fields.as_ref().map(|fields| fields.id),
				expected(index),
				"frame {index}"
			);
		}
		// Public reads never take a batch's fields, so a plain batch after them must not
		// hand the stale ones to a wire read.
		for _ in 0..Prefetch::CAP {
			mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
		}
		for index in (2 * Prefetch::CAP as u64)..(11 + Prefetch::CAP as u64) {
			let Poll::Ready(Ok(Some(object))) = mixed.poll_read_object(&waiter) else {
				panic!("frame {index} is ready");
			};
			assert_eq!(object.fields.map(|fields| fields.id), None, "frame {index}");
		}

		drop((objects, mixed));
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(group);
		assert_eq!(pool.used(), 0);
	}

	/// A metadata copy keeps each header's object fields, so a relay forwards sparse object
	/// IDs and properties from it as it would from a payload copy.
	#[test]
	#[cfg(feature = "async")]
	fn metadata_headers_keep_their_object_fields() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut group = Producer::new_meta(Info::from(0u64), track::Info::default(), cache);
		group
			.set_wire(Wire {
				sparse: false,
				first_object: true,
				first_id: 0,
				extensions: true,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		for (id, size) in [(0, 5), (7, 3)] {
			group
				.write_header(frame::Header {
					info: frame::Info {
						size,
						timestamp: Timestamp::unscaled(0),
					},
					fields: (id != 0).then(|| {
						Arc::new(super::super::object::Fields {
							id,
							properties: Default::default(),
						})
					}),
					inflated: None,
				})
				.unwrap();
		}
		let wire = group.wire().unwrap();
		assert!(wire.sparse, "object 7 at index 1 is sparse");
		assert_eq!(wire.last, Some(7));

		let group = group.finish().unwrap();
		let mut objects = group.consume();
		let waiter = kio::Waiter::noop();
		for (id, size) in [(None, 5), (Some(7), 3)] {
			let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
				panic!("object {id:?} is ready");
			};
			assert_eq!(object.fields.map(|fields| fields.id), id);
			assert_eq!(object.inflated, Some(size));
			assert!(object.frame.payload.is_empty());
		}
		drop(objects);
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(group);
		assert_eq!(pool.used(), 0);
	}

	#[test]
	#[cfg(feature = "async")]
	fn terminal_metadata_stays_charged_after_frames_are_released() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				Bytes::from_static(b"payload"),
			))
			.unwrap();
		let fields = super::super::object::Fields {
			id: 4,
			properties: Default::default(),
		};
		let charged = size_of::<Relay>() as u64 + fields.heap();
		group.set_end_object(fields.clone()).unwrap();
		assert!(matches!(group.set_end_object(fields), Err(Error::MalformedTrack)));
		let group = group.finish().unwrap();
		let consumer = group.consume();
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(group);
		assert_eq!(consumer.end_object().unwrap().id, 4);
		assert_eq!(pool.used(), charged);
		drop(consumer);
		assert_eq!(pool.used(), 0);
	}

	#[test]
	#[cfg(feature = "async")]
	fn a_leading_gap_may_reach_below_where_the_copy_starts() {
		for (gap, fetchable) in [(Some(6), true), (Some(4), true), (Some(3), false), (None, false)] {
			let mut group = Info { start: 0 }.produce_untimed();
			group.start_at(2).unwrap();
			group
				.set_wire(Wire {
					sparse: true,
					first_object: false,
					first_id: 6,
					extensions: true,
					has_end: true,
					hole: None,
					last: None,
				})
				.unwrap();
			group.mark_gap(6, gap).unwrap();
			assert_eq!(group.wire().unwrap().fetchable(), fetchable, "{gap:?}");
		}
	}

	/// Timestamp Object IDs skip the ticks between frames with no gap mark, so a timed copy
	/// never holds a hole: a FETCH judges its missing head by its first ID instead.
	#[test]
	#[cfg(feature = "async")]
	fn a_timed_copy_skips_ids_without_a_hole() {
		let group = Info { start: 0 }.produce();
		group
			.set_wire(Wire {
				sparse: false,
				first_object: true,
				first_id: 0,
				extensions: true,
				has_end: true,
				hole: None,
				last: Some(0),
			})
			.unwrap();
		group.mark_gap(33, None).unwrap();
		assert!(group.wire().unwrap().fetchable());
	}

	/// A join's Largest Object resumes the moq-timestamp derivation from the last frame it
	/// reached, and always agrees with deriving every frame's ID from frame 0: across ties,
	/// skipped ticks, a frame still streaming in, and queries that skip several writes.
	#[test]
	#[cfg(feature = "async")]
	fn the_last_timed_id_matches_a_fresh_derivation() {
		const START: u64 = 1_000;
		let mut group = Info { start: START }.produce();
		let consumer = group.consume();
		let (mut written, mut prior, mut time) = (Vec::new(), None, START);
		let mut fresh = |written: &[u64]| {
			let mut id = None;
			for &dts in written {
				id = Some(crate::ietf::object::timestamp_object_id(START, id, dts).0);
			}
			prior = id;
			id
		};
		// A cheap deterministic mix of ties, single ticks, and gaps.
		let mut seed = 0x9e37_79b9_u64;
		for step in 0..200u64 {
			seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
			if step > 0 {
				time += [0, 0, 1, 33][(seed >> 33) as usize % 4];
			}
			let at = Timestamp::from_millis(time).unwrap();
			written.push(time);
			if step % 7 == 3 {
				// Streamed: its ID counts from the moment its header opens it.
				let mut frame = group.create_frame(frame::Info { size: 1, timestamp: at }).unwrap();
				assert_eq!(consumer.last_timed_id(), fresh(&written), "step {step}: open frame");
				frame.write(Bytes::from_static(b"x")).unwrap();
				group = frame.finish().unwrap();
			} else {
				group.write_frame(Frame::new(at, Bytes::from_static(b"x"))).unwrap();
			}
			if !seed.is_multiple_of(3) {
				assert_eq!(consumer.last_timed_id(), fresh(&written), "step {step}");
			}
		}
		assert_eq!(consumer.last_timed_id(), fresh(&written));
		assert!(prior.unwrap() > written.len() as u64, "the sequence skipped ticks");
	}

	#[test]
	fn demand_watches_readers_without_keeping_the_group_alive() {
		let waiter = kio::Waiter::noop();
		let producer = Info { start: 7 }.produce();
		let mut demand = producer.demand();
		assert_eq!(demand.start(), 7);
		assert!(!demand.wanted());
		assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(false))));
		assert!(demand.poll_wanted_changed(&waiter).is_pending());

		let first = producer.consume();
		let second = first.clone();
		assert!(demand.wanted());
		assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(true))));
		drop(first);
		assert!(demand.poll_wanted_changed(&waiter).is_pending());

		// A clone reports the current value first, whatever the original last returned.
		let mut clone = demand.clone();
		assert!(matches!(clone.poll_wanted_changed(&waiter), Poll::Ready(Ok(true))));

		drop(second);
		assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(false))));
		drop(producer);
		assert!(!demand.wanted());
		assert!(matches!(
			demand.poll_wanted_changed(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
		));
	}

	/// The fixed overhead covers the first segment of frame slots, and each later segment
	/// is charged when it is allocated, whichever way the frame is written. All of it is
	/// released with the frames.
	#[test]
	fn frame_slots_are_charged_and_released() {
		for mode in 0..3 {
			let pool = cache::Pool::unbounded();
			let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
			let mut group = Producer::new(Info::from(0u64), track::Info::timed(), cache);
			let mut grew = Vec::new();
			// Segments double from one slot: the first is in the fixed overhead, and the
			// second and fourth frames each allocate the next.
			for _ in 0..5 {
				let heap = group
					.handle
					.state
					.read()
					.log
					.heap()
					.max(kio::log::Writer::<Entry>::HEAP);
				let before = pool.used();
				match mode {
					0 => group
						.write_frame(Frame::new(group.key_time(), bytes::Bytes::new()))
						.unwrap(),
					1 => {
						let mut buffer = frame::Buffer::<1>::new();
						buffer.push(Frame::new(Timestamp::ZERO, bytes::Bytes::new())).unwrap();
						group.write_frames(&mut buffer).unwrap();
					}
					_ => {
						let frame = group
							.create_frame(frame::Info {
								size: 0,
								timestamp: Timestamp::ZERO,
							})
							.unwrap();
						group = frame.finish().unwrap();
					}
				}
				let grown = group.handle.state.read().log.heap() - heap;
				assert_eq!(pool.used() - before, grown as u64);
				grew.push(grown > 0);
			}
			assert_eq!(grew, [false, true, false, true, false]);
			let consumer = group.consume();
			let before = consumer.cursor.state.read().log.heap();
			group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
			drop(group);
			assert!(
				consumer.cursor.state.read().log.heap() < before,
				"the segments are freed"
			);
			assert!(consumer.cursor.state.read().is_empty());
		}
	}

	#[test]
	#[cfg(feature = "async")]
	fn basic_frame_reading() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"frame0")))
			.unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"frame1")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		let f0 = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(f0.size, 6);
		let f1 = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(f1.size, 6);
		let end = consumer.next_frame().now_or_never().unwrap().unwrap();
		assert!(end.is_none());
	}

	#[test]
	#[cfg(feature = "async")]
	fn read_frame_preserves_timestamp() {
		let mut producer = Info { start: 0 }.produce();
		let timestamp = Timestamp::from_micros(20_000).unwrap();
		producer
			.write_frame(Frame::new(timestamp, Bytes::from_static(b"hello")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.timestamp.as_micros().unwrap(), 20_000);
		assert_eq!(frame.payload, Bytes::from_static(b"hello"));
	}

	/// An untimed frame reads back untimed, and still counts as the group's first frame:
	/// an empty group and a group on an untimed track are different answers.
	#[test]
	#[cfg(feature = "async")]
	fn an_untimed_frame_still_starts_the_group() {
		let mut producer = Info { start: 0 }.produce_untimed();
		let waiter = kio::Waiter::noop();
		assert!(
			producer.handle.poll_started(&waiter).is_pending(),
			"nothing presented yet"
		);

		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"hello"),
			))
			.unwrap();
		let producer = producer.finish().unwrap();

		assert!(producer.handle.poll_started(&waiter).is_ready());
		assert_eq!(producer.handle.timestamp(), None);
		assert_eq!(producer.handle.latest(), None);

		let mut consumer = producer.consume();
		let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.timestamp, Timestamp::unscaled(0));
		assert_eq!(frame.payload, Bytes::from_static(b"hello"));
	}

	/// `is_started()` must already be true by the moment `poll_started` wakes its waiter, across
	/// every path that starts a group: a reader woken on `GroupState` release would otherwise see
	/// `is_started() == false` while `poll_started` sees the started state and skips registering.
	#[test]
	fn is_started_is_visible_when_poll_started_wakes() {
		use std::sync::atomic::{AtomicBool, Ordering};
		use std::task::{Wake, Waker};

		struct Observe {
			handle: Handle,
			woken: AtomicBool,
			started_on_wake: AtomicBool,
		}

		impl Wake for Observe {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}

			fn wake_by_ref(self: &Arc<Self>) {
				self.woken.store(true, Ordering::SeqCst);
				if self.handle.is_started() {
					self.started_on_wake.store(true, Ordering::SeqCst);
				}
			}
		}

		let check = |label: &str, handle: &Handle, start: Box<dyn FnOnce()>| {
			let obs = Arc::new(Observe {
				handle: handle.clone(),
				woken: AtomicBool::new(false),
				started_on_wake: AtomicBool::new(false),
			});
			let waiter = kio::Waiter::new(Waker::from(obs.clone()));
			assert!(handle.poll_started(&waiter).is_pending(), "{label}: starts pending");
			start();
			assert!(obs.woken.load(Ordering::SeqCst), "{label}: poll_started waiter woke");
			assert!(
				obs.started_on_wake.load(Ordering::SeqCst),
				"{label}: is_started() was false when poll_started woke"
			);
			assert!(
				handle.poll_started(&kio::Waiter::noop()).is_ready(),
				"{label}: ready after start"
			);
		};

		// 1. write_frame
		let mut producer = Info { start: 0 }.produce();
		let handle = producer.handle.clone();
		check(
			"write_frame",
			&handle,
			Box::new(move || {
				producer
					.write_frame(Frame::new(
						Timestamp::from_millis(10).unwrap(),
						Bytes::from_static(b"a"),
					))
					.unwrap();
			}),
		);

		// 2. write_frames
		let mut producer = Info { start: 0 }.produce();
		let handle = producer.handle.clone();
		check(
			"write_frames",
			&handle,
			Box::new(move || {
				let mut frames = frame::Buffer::<1>::new();
				frames
					.push(Frame::new(
						Timestamp::from_millis(10).unwrap(),
						Bytes::from_static(b"a"),
					))
					.unwrap();
				producer.write_frames(&mut frames).unwrap();
			}),
		);

		// 3. create_frame (create_object)
		let producer = Info { start: 0 }.produce();
		let handle = producer.handle.clone();
		check(
			"create_frame",
			&handle,
			Box::new(move || {
				let frame = producer
					.create_frame(frame::Info {
						size: 1,
						timestamp: Timestamp::from_millis(10).unwrap(),
					})
					.unwrap();
				drop(frame);
			}),
		);

		// 4. finish on an empty group
		let producer = Info { start: 0 }.produce();
		let handle = producer.handle.clone();
		check(
			"finish",
			&handle,
			Box::new(move || {
				let _ = producer.finish().unwrap();
			}),
		);

		// 5. adopt_head (take_head / settle_head)
		let mut donor = Info { start: 0 }.produce();
		donor
			.write_frame(Frame::new(
				Timestamp::from_millis(10).unwrap(),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		let handoff = donor.consume().handoff();
		donor.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(donor);
		let head = handoff.head().expect("salvaged head");

		let mut successor = Info { start: 0 }.produce();
		successor.start_at(1).unwrap();
		let handle = successor.handle.clone();
		check(
			"adopt_head",
			&handle,
			Box::new(move || {
				successor.handle.adopt_head(&head);
			}),
		);
	}

	/// A track is all timed or all untimed, so a frame that doesn't match it is refused.
	#[test]
	fn a_mismatched_frame_is_refused() {
		let time = |timed| match timed {
			true => Timestamp::ZERO,
			false => Timestamp::unscaled(0),
		};
		for timed in [false, true] {
			let mut group = if timed {
				Info { start: 0 }.produce()
			} else {
				Info { start: 0 }.produce_untimed()
			};
			let mut frames = frame::Buffer::<2>::new();
			frames.push(Frame::new(time(timed), Bytes::from_static(b"a"))).unwrap();
			frames.push(Frame::new(time(!timed), Bytes::from_static(b"b"))).unwrap();
			assert!(matches!(group.write_frames(&mut frames), Err(Error::TimestampMismatch)));
			assert_eq!(frames.len(), 2, "a refused tail leaves the whole batch intact");
			assert_eq!(group.frame_count(), 0, "a refused tail publishes no prefix");
			assert!(!group.handle().is_aborted(), "a bad timestamp does not fail the group");
			group.finish().unwrap();
		}

		let mut untimed = Info { start: 0 }.produce_untimed();
		assert!(matches!(
			untimed.write_frame(Frame::new(untimed.key_time(), Bytes::from_static(b"x"))),
			Err(Error::TimestampMismatch)
		));

		let mut timed = Info { start: 0 }.produce();
		assert!(matches!(
			timed.write_frame(Frame::new(
				crate::Timestamp::unscaled(timed.start),
				Bytes::from_static(b"x")
			)),
			Err(Error::TimestampMismatch)
		));
		// A scale-less frame carries its group's key, so another key is a mismatch.
		assert!(matches!(
			untimed.write_frame(Frame::new(Timestamp::unscaled(1), Bytes::from_static(b"x"))),
			Err(Error::TimestampMismatch)
		));
		assert!(matches!(
			timed.create_frame(frame::Info {
				size: 1,
				timestamp: Timestamp::unscaled(0)
			}),
			Err(Error::TimestampMismatch)
		));
	}

	/// A keyed group's timed frame 0 sits at its key on every write path, or lite-07 could not carry
	/// it; later frames only never decrease.
	#[test]
	fn a_timed_frame_0_off_its_key_is_refused() {
		let at = |ms| Timestamp::from_millis(ms).unwrap();
		let mut group = Info { start: 100 }.produce().keyed();
		assert!(matches!(
			group.write_frame(Frame::new(at(101), Bytes::from_static(b"x"))),
			Err(Error::TimestampMismatch)
		));
		let mut frames = frame::Buffer::<1>::new();
		frames.push(Frame::new(at(99), Bytes::from_static(b"x"))).unwrap();
		assert!(matches!(group.write_frames(&mut frames), Err(Error::TimestampMismatch)));
		assert!(matches!(
			Info { start: 100 }.produce().keyed().create_frame(frame::Info {
				size: 1,
				timestamp: at(101)
			}),
			Err(Error::TimestampMismatch)
		));
		assert_eq!(group.frame_count(), 0);
		group
			.write_frame(Frame::new(at(100), Bytes::from_static(b"x")))
			.unwrap();
		group
			.write_frame(Frame::new(at(150), Bytes::from_static(b"y")))
			.unwrap();
		group.finish().unwrap();
	}

	#[test]
	#[cfg(feature = "async")]
	fn chunked_frame_reads_whole() {
		let producer = Info { start: 0 }.produce();
		let mut frame = producer
			.create_frame(frame::Info {
				size: 10,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		frame.write(Bytes::from_static(b"hello")).unwrap();
		frame.write(Bytes::from_static(b"world")).unwrap();
		let producer = frame.finish().unwrap();
		let producer = producer.finish().unwrap();

		// Frame data is held in a single per-frame buffer; a whole-frame read returns
		// the full contents in one slice.
		let mut consumer = producer.consume();
		let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, Bytes::from_static(b"helloworld"));
	}

	#[test]
	#[cfg(feature = "async")]
	fn chunked_frame_streams_partial() {
		let producer = Info { start: 0 }.produce();
		let mut consumer = producer.consume();

		let mut frame = producer
			.create_frame(frame::Info {
				size: 6,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		frame.write(Bytes::from_static(b"foo")).unwrap();

		// A consumer can stream the in-flight tail before it's finished.
		let mut f = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		let c1 = f.read_chunk().now_or_never().unwrap().unwrap();
		assert_eq!(c1, Some(Bytes::from_static(b"foo")));
		assert!(f.read_chunk().now_or_never().is_none());

		frame.write(Bytes::from_static(b"bar")).unwrap();
		let _producer = frame.finish().unwrap();

		let c2 = f.read_chunk().now_or_never().unwrap().unwrap();
		assert_eq!(c2, Some(Bytes::from_static(b"bar")));
		let c3 = f.read_chunk().now_or_never().unwrap().unwrap();
		assert_eq!(c3, None);
	}

	#[test]
	#[cfg(feature = "async")]
	fn group_finish_returns_none() {
		let producer = Info { start: 0 }.produce();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		let end = consumer.next_frame().now_or_never().unwrap().unwrap();
		assert!(end.is_none());
	}

	/// Draining the first parked group must not enter an unrelated group's lock.
	/// Holding an unrelated group guard makes a backlog walk deadlock.
	#[test]
	fn draining_a_parked_group_does_not_lock_the_backlog() {
		let broadcast = super::super::broadcast::Producer::new(Default::default());
		let track = broadcast.create_track("parked", track::Info::timed()).unwrap();
		let mut subscriber =
			track.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(3600)));
		let groups: Vec<_> = (0..3)
			.map(|key| {
				let mut group = track.create_empty(Info { start: key }).unwrap();
				group.write_frame(Frame::new(group.key_time(), b"f".as_ref())).unwrap();
				group.finish().unwrap()
			})
			.collect();
		subscriber.set_range(..0);
		let waiter = kio::Waiter::noop();
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
		subscriber.set_range(..1);
		let _unrelated = groups[2].handle.state.read();
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("group zero is in range")
		};
		assert_eq!(group.start, 0);
	}

	#[test]
	#[cfg(feature = "async")]
	fn abort_propagates() {
		let producer = Info { start: 0 }.produce();
		let mut consumer = producer.consume();
		producer
			.handle()
			.abort(crate::Error::Stream(crate::StreamError::Cancel))
			.unwrap();

		let result = consumer.next_frame().now_or_never().unwrap();
		assert!(matches!(result, Err(crate::Error::Stream(crate::StreamError::Cancel))));
	}

	#[test]
	fn abort_unwanted_pairs_with_try_consume() {
		let producer = Info { start: 0 }.produce();

		let consumer = producer.handle.try_consume().expect("open");
		assert!(
			!producer
				.handle
				.abort_unwanted(crate::Error::Stream(crate::StreamError::Cancel)),
			"a reader declines the abort"
		);
		drop(consumer);

		assert!(
			producer
				.handle
				.abort_unwanted(crate::Error::Stream(crate::StreamError::Cancel))
		);
		assert!(
			producer.handle.try_consume().is_none(),
			"an aborted group mints no reader"
		);
	}

	#[test]
	fn abort_clears_cached_frames() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
			.unwrap();

		// A stale consumer that never reads must not pin the cached frames.
		let _consumer = producer.consume();
		assert_eq!(producer.handle.state.read().entries(0, usize::MAX).count(), 1);

		producer
			.handle()
			.abort(crate::Error::Stream(crate::StreamError::Cancel))
			.unwrap();

		let state = producer.handle.state.read();
		assert!(state.is_empty(), "cached frames should be dropped on abort");
		assert_eq!(state.cache, 0);
	}

	/// A failed copy moves its frames to the readers that could resume it, so they outlive
	/// the release only as long as one of those readers does; cache policy and an oversized
	/// group keep nothing.
	#[test]
	fn an_abort_hands_the_head_to_its_resumers() {
		for (err, kept) in [
			(Error::Stream(StreamError::Cancel), true),
			(Error::Stream(StreamError::Evicted), false),
			(Error::GroupTooLarge, false),
		] {
			let pool = cache::Pool::unbounded();
			let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
			let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
			producer
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(producer.start),
					Bytes::from_static(b"a"),
				))
				.unwrap();
			producer
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(producer.start),
					Bytes::from_static(b"b"),
				))
				.unwrap();
			let handoff = producer.consume().handoff();
			assert_eq!(handoff.head().map(|head| head.entries.len()), Some(2), "read live");

			producer.handle().abort(err.clone()).unwrap();
			assert!(producer.handle.state.read().is_empty(), "{err}: released");
			assert_eq!(pool.used() > 0, kept, "{err}: billed only while held");
			let head = handoff.head();
			assert_eq!(head.is_some(), kept, "{err}");
			if let Some(head) = head {
				assert_eq!((head.start, head.first_object, head.entries.len()), (0, true, 2));
				let held = Arc::downgrade(&head);
				drop((head, handoff));
				assert!(held.upgrade().is_none(), "freed with the last resumer");
				assert_eq!(pool.used(), 0, "unbilled with it");
			}
		}
	}

	/// A resuming reader that stops polling holds a failed copy's head no longer than an
	/// idle group stays cached.
	#[test]
	fn a_held_head_expires_with_the_pool_window() {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		let handoff = producer.consume().handoff();
		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		assert!(handoff.head().is_some());

		pool.step(std::time::Duration::from_secs(2));
		pool.sweep();
		assert!(handoff.head().is_none(), "the sweep drops a held head past the window");
		assert_eq!(pool.used(), 0);
	}

	/// A peer's reset carrying a policy code abandons the copy and lends its frames on, while
	/// the same code decided here is this node's cache policy and frees them.
	#[test]
	fn only_a_local_policy_code_releases_the_copy() {
		for code in [StreamError::Old, StreamError::Evicted] {
			for received in [true, false] {
				let pool = cache::Pool::unbounded();
				let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
				let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
				producer
					.write_frame(Frame::new(
						crate::Timestamp::unscaled(producer.start),
						Bytes::from_static(b"a"),
					))
					.unwrap();
				let handoff = producer.consume().handoff();
				let err = Error::Stream(code.clone());
				match received {
					true => producer.handle().abort_received(err).unwrap(),
					false => producer.handle().abort(err).unwrap(),
				}
				assert_eq!(handoff.head().is_some(), received, "{code:?} received={received}");
			}
		}
	}

	/// A head lent to a copy for a group still to arrive is billed to that copy's pool like a
	/// failed copy's held head, and reclaimed the same way: refused when the pool is full, and
	/// dropped once idle past the window.
	#[test]
	fn a_lent_head_is_billed_and_expires_with_the_pool_window() {
		let source = cache::Track::new(
			cache::Pool::unbounded(),
			Default::default(),
			Default::default(),
			kio::Weak::new(),
		);
		let mut producer = Producer::new(Info::from(0u64), track::Info::default(), source);
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		let head = producer.consume().handoff().head().unwrap();

		let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let loan = Handoff::lent(head.clone(), &cache).expect("room for it");
		assert!(pool.used() > 0, "billed while lent");
		pool.step(std::time::Duration::from_secs(2));
		pool.sweep();
		assert!(loan.head().is_none(), "the sweep drops an idle loan");
		assert_eq!(pool.used(), 0);

		let full = cache::Pool::new(cache::Config::default().with_capacity(1));
		let cache = cache::Track::new(full, Default::default(), Default::default(), kio::Weak::new());
		assert!(Handoff::lent(head, &cache).is_none(), "a full pool lends nothing");
	}

	/// The registry the sweep expires held heads from grows with the heads held, not with
	/// every group that failed, and gives back what a burst grew it to once they expire.
	#[test]
	fn the_held_registry_follows_the_heads_held() {
		const BURST: usize = 64;
		let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let fail = |key: u64| {
			let mut producer = Producer::new(Info::from(key), track::Info::default(), cache.clone());
			producer
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(producer.start),
					Bytes::from_static(b"a"),
				))
				.unwrap();
			let handoff = producer.consume().handoff();
			producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
			drop(producer);
			handoff
		};

		// Recovery adopts each head as soon as its group fails.
		for key in 0..BURST as u64 {
			drop(fail(key));
		}
		assert!(pool.held_capacity() < BURST, "adopted hand-offs pinned the registry");

		// Readers that stop polling hold every head until the window passes.
		let held: Vec<_> = (0..BURST as u64).map(fail).collect();
		assert!(pool.held_capacity() >= BURST);
		pool.step(std::time::Duration::from_secs(2));
		pool.sweep();
		assert!(held.iter().all(|handoff| handoff.head().is_none()));
		assert!(pool.held_capacity() < BURST, "the sweep kept a burst's allocation");
	}

	/// A failed copy's head is held only while the pool has room for it.
	#[test]
	fn a_full_pool_holds_no_head() {
		let pool = cache::Pool::new(cache::Config::default().with_capacity(1));
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		let handoff = producer.consume().handoff();
		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		assert!(handoff.head().is_none());
		assert_eq!(pool.used(), 0);
	}

	/// The in-flight frame's unwritten remainder counts against the live tail, so an
	/// adoption cannot take the group past it once the frame finishes streaming.
	#[test]
	fn an_open_frame_reserves_its_remainder_from_adoption() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
		let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
		tail.start_at(1).unwrap();
		let adopter = tail.handle();
		let _frame = tail
			.create_frame(frame::Info {
				size: MAX_CACHE_BYTES - 1,
				timestamp: Timestamp::unscaled(0),
			})
			.unwrap();
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: vec![Entry::plain(
				Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"ab")).into(),
				0,
			)],
			compressed: false,
			meta: false,
		};
		adopter.adopt_head(&head);
		assert_eq!(
			adopter.state.read().offset,
			1,
			"the head does not fit beside the open frame"
		);
	}

	/// A head's slots count against the live tail, so a head of empty frames that would
	/// take the group's slots past it is not adopted.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	fn an_adopted_head_counts_its_slots() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
		let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
		let count = MAX_CACHE_BYTES as usize / size_of::<Entry>() + 1;
		tail.start_at(count as u64).unwrap();
		let adopter = tail.handle();
		let entry = Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::new()).into(), 0);
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: vec![entry; count],
			compressed: false,
			meta: false,
		};
		adopter.adopt_head(&head);
		assert_eq!(adopter.state.read().offset, count, "the head's slots do not fit");
	}

	/// An adopted head leads the fields and the wire header, whether the header was set
	/// before the adoption or arrives after it.
	#[test]
	#[cfg(feature = "async")]
	fn an_adopted_head_keeps_fields_and_the_wire_aligned() {
		let fields = |id| {
			Some(Arc::new(super::super::object::Fields {
				id,
				properties: Default::default(),
			}))
		};
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: vec![
				Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"a")).into(), 0),
				Entry {
					owner: Mutex::new(None),
					frame: Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"b")).into(),
					fields: fields(1),
					inflated: 0,
					end: 0,
				},
			],
			compressed: false,
			meta: false,
		};
		let wire = Wire {
			sparse: false,
			first_object: false,
			first_id: 2,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		};
		for wired_first in [true, false] {
			let pool = cache::Pool::unbounded();
			let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
			let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
			tail.start_at(2).unwrap();
			if wired_first {
				tail.set_wire(wire.clone()).unwrap();
			}
			let mut reader = tail.consume().with_range(2..);
			let before = pool.used();
			tail.handle.adopt_head(&head);
			assert!(pool.used() >= before + 2, "the adopted frames are charged");
			if !wired_first {
				tail.set_wire(wire.clone()).unwrap();
			}
			let written = tail.handle.state.read().wire().cloned().unwrap();
			assert_eq!(
				(written.first_object, written.first_id, written.last),
				(true, 0, Some(1))
			);
			tail.mark_gap(2, None).unwrap();
			assert!(
				tail.handle.state.read().wire().unwrap().fetchable(),
				"no gap below the stream"
			);
			tail.write_frame(Frame::new(
				crate::Timestamp::unscaled(tail.start),
				Bytes::from_static(b"c"),
			))
			.unwrap();
			let tail = tail.finish().unwrap();

			let waiter = kio::Waiter::noop();
			let mut whole = tail.consume();
			let mut read = Vec::new();
			while let Poll::Ready(Ok(Some(object))) = whole.poll_read_object(&waiter) {
				read.push((
					object.frame.payload.contiguous(0),
					object.fields.map(|fields| fields.id),
				));
			}
			assert_eq!(
				read,
				[
					(Bytes::from_static(b"a"), None),
					(Bytes::from_static(b"b"), Some(1)),
					(Bytes::from_static(b"c"), None)
				]
			);
			let next = reader.read_frame().now_or_never().unwrap().unwrap();
			assert_eq!(
				next.map(|frame| frame.payload),
				Some(Bytes::from_static(b"c")),
				"a reader keeps its place"
			);
		}
	}

	/// A head adopted into a copy that already holds its terminal object, and no frame,
	/// leaves the head's last object as the newest data object, not the terminal one.
	#[test]
	#[cfg(feature = "async")]
	fn an_adopted_head_below_a_terminal_object_is_the_last_data() {
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: vec![
				Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"a")).into(), 0),
				Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"b")).into(), 0),
			],
			compressed: false,
			meta: false,
		};
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
		let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
		tail.start_at(2).unwrap();
		tail.set_wire(Wire {
			sparse: false,
			first_object: false,
			first_id: 2,
			extensions: false,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
		tail.set_end_object(super::super::object::Fields {
			id: 2,
			properties: Default::default(),
		})
		.unwrap();
		assert_eq!(tail.handle.last_data_object(), None, "no data object yet");
		tail.handle.adopt_head(&head);
		assert_eq!(tail.handle.state.read().offset, 0, "the head is adopted");
		assert_eq!(tail.handle.last_data_object(), Some(1));
	}

	#[test]
	#[cfg(feature = "async")]
	fn drop_unfinished_clears_cached_frames() {
		let mut writer = Info { start: 0 }.produce();
		let producer = writer.handle();
		writer
			.write_frame(Frame::new(writer.key_time(), Bytes::from_static(b"data")))
			.unwrap();

		// A stale consumer keeps the channel (and thus the cache) alive.
		let mut consumer = producer.consume();
		assert_eq!(producer.state.read().entries(0, usize::MAX).count(), 1);

		// Drop every producer without finishing: the cache is released.
		drop(writer);
		drop(producer);

		let result = consumer.next_frame().now_or_never().unwrap();
		assert!(matches!(result, Err(crate::Error::Stream(crate::StreamError::Cancel))));
	}

	#[test]
	#[cfg(feature = "async")]
	fn drop_finished_keeps_cached_frames() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		drop(producer);

		// A cleanly finished group keeps its cache so the consumer can still drain.
		let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, Bytes::from_static(b"data"));
	}

	#[test]
	#[cfg(feature = "async")]
	fn pending_then_ready() {
		let mut producer = Info { start: 0 }.produce();
		let mut consumer = producer.consume();

		// Consumer blocks because no frames yet.
		assert!(consumer.next_frame().now_or_never().is_none());

		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
			.unwrap();
		producer.finish().unwrap();

		let frame = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.size, 4);
	}

	/// `count` frames of 1 MiB, each naming its index and incompressible.
	#[cfg(feature = "async")]
	fn mebibytes(count: usize) -> Vec<Bytes> {
		let mut seed = 0x9e37_79b9_7f4a_7c15u64;
		(0..count)
			.map(|index| {
				let mut frame = Vec::with_capacity(1 << 20);
				frame.extend_from_slice(&(index as u64).to_le_bytes());
				while frame.len() < 1 << 20 {
					seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
					frame.extend_from_slice(&seed.to_le_bytes());
				}
				Bytes::from(frame)
			})
			.collect()
	}

	/// A group grows past its live tail by shedding whole frames from its front: a reader
	/// that keeps up reads every frame, a late one gets `Evicted`, and nothing aborts.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	#[cfg(feature = "async")]
	fn a_long_group_sheds_its_front() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
		let mut live = producer.consume();
		let mut late = producer.consume();
		let mut finished = producer.consume();

		let frames = mebibytes(48);
		for (index, frame) in frames.iter().enumerate() {
			producer
				.write_frame(Frame::new(crate::Timestamp::unscaled(producer.start), frame.clone()))
				.unwrap();
			let read = live.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(read.payload, *frame, "frame {index}");
			assert!(pool.used() <= MAX_CACHE_BYTES + (1 << 20), "{} bytes held", pool.used());
		}
		{
			let state = producer.handle.state.read();
			assert!(state.outcome.error().is_none());
			assert_eq!(state.offset, 0);
			assert!((48 - 32..48 - 30).contains(&state.held()), "held from {}", state.held());
		}
		assert!(matches!(
			late.read_frame().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Evicted))
		));
		assert!(matches!(
			late.next_frame().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Evicted))
		));
		assert!(matches!(
			finished.finished().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Evicted))
		));

		producer.finish().unwrap();
		assert!(live.read_frame().now_or_never().unwrap().unwrap().is_none());
	}

	/// Empty frames still cost their slot, so a group of them sheds its front too.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	fn empty_frames_shed_by_their_slots() {
		let mut producer = Info { start: 0 }.produce();
		let slot = size_of::<Entry>();
		let count = 2 * MAX_CACHE_BYTES as usize / slot;
		for _ in 0..count {
			producer.write_frame(Frame::new(Timestamp::ZERO, Bytes::new())).unwrap();
		}
		let state = producer.handle.state.read();
		assert!(state.held() > 0, "the front was shed");
		assert!(state.slots() <= MAX_CACHE_BYTES, "{} bytes of slots", state.slots());
		assert!(state.outcome.error().is_none());
	}

	/// Batches of empty frames count their new slots too, so they shed the front as
	/// single writes do.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	fn empty_frame_batches_shed_by_their_slots() {
		let mut producer = Info { start: 0 }.produce();
		let count = 2 * MAX_CACHE_BYTES as usize / size_of::<Entry>();
		for _ in 0..count / 64 {
			let mut batch = frame::Buffer::<64>::new();
			for _ in 0..64 {
				batch.push(Frame::new(Timestamp::ZERO, Bytes::new())).unwrap();
			}
			producer.write_frames(&mut batch).unwrap();
		}
		let state = producer.handle.state.read();
		assert!(state.held() > 0, "the front was shed");
		// Slots free a segment at a time, so the oldest segment may linger part-shed.
		let segment = 64 * size_of::<Entry>() as u64;
		assert!(
			state.slots() <= MAX_CACHE_BYTES + segment,
			"{} bytes of slots",
			state.slots()
		);
		assert!(state.outcome.error().is_none());
	}

	/// A frame count past the old 8192-frame cap is held whole while it fits the tail.
	#[test]
	#[cfg_attr(miri, ignore = "each write takes Miri ~30 ms, so 10,000 run past its SLOW mark")]
	fn a_group_has_no_frame_cap() {
		let mut producer = Info { start: 0 }.produce();
		for _ in 0..10_000 {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"x")))
				.unwrap();
		}
		let producer = producer.finish().unwrap();

		let state = producer.handle.state.read();
		assert_eq!(state.offset, 0);
		assert_eq!(state.entries(0, usize::MAX).count(), 10_000);
		assert!(state.outcome.error().is_none());
	}

	/// Pool debt sheds a group's front, keeping an open group's newest frame for the
	/// reader about to take it.
	#[test]
	fn debt_sheds_the_front_but_not_the_newest_frame() {
		let mut producer = Info { start: 0 }.produce();
		// Small frames keep Miri's per-byte cost down; shedding is per frame, not per byte.
		for index in 0..4u8 {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![index; 1024])))
				.unwrap();
		}
		let freed = producer.handle.shed(u64::MAX, u64::MAX);
		assert!(freed >= 3 * 1024, "freed {freed}");
		assert_eq!(producer.handle.state.read().held(), 3);

		let producer = producer.finish().unwrap();
		producer.handle.shed(u64::MAX, u64::MAX);
		assert!(producer.handle.state.read().is_empty());
		assert_eq!(producer.handle.state.read().cache, 0);
	}

	#[test]
	#[cfg(feature = "async")]
	fn clone_consumer_independent() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();

		let mut c1 = producer.consume();
		// Read one frame from c1
		let _ = c1.next_frame().now_or_never().unwrap().unwrap().unwrap();

		// Clone c1, inheriting its index (past first frame).
		let mut c2 = c1.clone();

		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
			.unwrap();
		producer.finish().unwrap();

		// c2 should get the second frame (inherited index)
		let f = c2.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(f.size, 1); // "b"

		let end = c2.next_frame().now_or_never().unwrap().unwrap();
		assert!(end.is_none());
	}

	#[cfg(feature = "async")]
	fn prefetched_consumer(pool: &cache::Pool, max_age: std::time::Duration) -> (Finished, Consumer) {
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let track = track::Info::timed().with_max_age(max_age);
		let mut producer = Producer::new(Info { start: 0 }, track, cache);
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		(producer, consumer)
	}

	#[test]
	#[cfg(feature = "async")]
	fn keep_alive_restarts_expiry_within_one_sampled_tick() {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
		let (producer, consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
		consumer.keep_alive();
		let stamp = producer.handle.cache_accessed();
		assert_eq!(producer.handle.cache_accessed_tick(Some(pool.now())), Some(pool.now()));
		consumer.keep_alive();
		assert_eq!(
			producer.handle.cache_accessed(),
			stamp,
			"same-tick reads do not inflate eviction rank"
		);
		assert_eq!(
			producer.handle.cache_accessed_tick(None),
			None,
			"every frame resets the idle clock"
		);
	}

	#[test]
	#[cfg(feature = "async")]
	fn keep_alive_keeps_the_counted_access_mean_balanced() {
		let pool = cache::Pool::new(cache::Config::default().with_capacity(1_000_000));
		let (producer, consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
		producer.handle.cache_demote();
		consumer.keep_alive();
		assert_eq!(pool.average(), Some(producer.handle.cache_accessed()));
		let before = producer.handle.cache_accessed();
		pool.step(std::time::Duration::from_millis(100));
		consumer.keep_alive();
		assert!(producer.handle.cache_accessed() > before);
		assert_eq!(pool.average(), Some(producer.handle.cache_accessed()));
		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		assert_eq!(
			pool.average(),
			None,
			"removal subtracts the same sample that was inserted"
		);
	}

	#[test]
	#[cfg(feature = "async")]
	fn prefetch_refresh_honors_pool_expiry() {
		let config = cache::Config::default().with_expiry(std::time::Duration::from_secs(1));
		let pool = cache::Pool::new(config);
		let (producer, mut consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
		let before = producer.handle.cache_accessed();

		pool.step(std::time::Duration::from_millis(600));
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

		assert!(producer.handle.cache_accessed() > before, "the pool cadence is used");
	}

	#[test]
	#[cfg(feature = "async")]
	fn prefetch_refresh_honors_track_max_age() {
		let config = cache::Config::default().with_expiry(std::time::Duration::from_secs(30));
		let pool = cache::Pool::new(config);
		let (producer, mut consumer) = prefetched_consumer(&pool, std::time::Duration::from_secs(1));
		let before = producer.handle.cache_accessed();

		pool.step(std::time::Duration::from_millis(600));
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

		assert!(
			producer.handle.cache_accessed() > before,
			"the track cadence remains in force"
		);
	}

	/// Reading more than one prefetch batch drains every frame in order across the
	/// batch boundary (the refill starts exactly where the previous batch ended).
	#[test]
	#[cfg(feature = "async")]
	fn read_frame_crosses_prefetch_batches() {
		let n = Prefetch::CAP * 3 + 5;
		let mut producer = Info { start: 0 }.produce();
		for i in 0..n {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i as u8; 4])))
				.unwrap();
		}
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		for i in 0..n {
			let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(frame.payload, Bytes::from(vec![i as u8; 4]));
		}
		assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
	}

	/// A group places a time once it holds a frame past it or finishes, never by aborting: an
	/// aborted copy may have lost the End its group was sent with.
	#[test]
	fn a_group_places_a_time_only_once_it_passes_it_or_finishes() {
		let frame = |producer: &mut Producer, millis| {
			producer
				.write_frame(Frame::new(
					Timestamp::from_millis(millis).unwrap(),
					Bytes::from_static(b"x"),
				))
				.unwrap();
		};
		let mut open = Info { start: 1000 }.produce();
		assert_eq!(open.handle().unplaced_from(), Some(0), "no frame");
		frame(&mut open, 1000);
		assert_eq!(open.handle().unplaced_from(), Some(1000));
		frame(&mut open, 1800);
		assert_eq!(open.handle().unplaced_from(), Some(1800), "places 1700, not 1800");

		let mut aborted = Info { start: 1000 }.produce();
		frame(&mut aborted, 1000);
		let handle = aborted.handle();
		aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(aborted);
		assert_eq!(handle.unplaced_from(), Some(1000), "aborted");

		let mut finished = Info { start: 1000 }.produce();
		frame(&mut finished, 1000);
		let handle = finished.handle();
		drop(finished.finish().unwrap());
		assert_eq!(handle.unplaced_from(), None, "finished");
	}

	/// A finished group is still aborted once its frames are released to free memory (the
	/// cache pool's expiry window or byte target). A reader that already drained every frame
	/// is missing nothing, so it must see the clean end of group, and where it ends, rather
	/// than the abort.
	#[test]
	#[cfg(feature = "async")]
	fn abort_after_finish_keeps_the_clean_end_for_a_drained_reader() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"hello")))
			.unwrap();
		let producer = producer.finish_at(1).unwrap();

		let mut drained = producer.consume();
		let mut behind = producer.consume();
		let frame = drained.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, Bytes::from_static(b"hello"));

		producer.handle().abort(Error::Stream(StreamError::Old)).unwrap();
		drop(producer);

		// Drained everything before the abort: nothing is missing.
		assert!(drained.read_frame().now_or_never().unwrap().unwrap().is_none());
		assert!(drained.next_frame().now_or_never().unwrap().unwrap().is_none());
		assert_eq!(drained.end(), Some(1));

		// Never read the frame, and its bytes are gone: a truncated stream, not a clean end.
		assert!(matches!(
			behind.read_frame().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Old))
		));
	}

	/// `finished` answers for the cursor: a drained reader gets the clean end even after the
	/// abort that released the cache, and one that stopped short gets that abort. The
	/// producer's total stays available on `frame_count`.
	#[test]
	#[cfg(feature = "async")]
	fn finished_answers_for_the_cursor() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut drained = producer.consume();
		let mut behind = producer.consume();
		while drained.read_frame().now_or_never().unwrap().unwrap().is_some() {}
		behind.read_frame().now_or_never().unwrap().unwrap().unwrap();

		producer.handle().abort(Error::Stream(StreamError::Old)).unwrap();
		drop(producer);

		assert_eq!(drained.finished().now_or_never().unwrap().unwrap(), 2);
		assert!(matches!(
			behind.finished().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Old))
		));
		assert_eq!(behind.frame_count(), 2);
	}

	/// Frames a cursor already prefetched are its own, so shedding them from the group
	/// does not make `finished` report the cursor evicted.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	#[cfg(feature = "async")]
	fn finished_counts_prefetched_frames_as_read() {
		let mut producer = Info { start: 0 }.produce();
		let frames = mebibytes(36);
		for frame in &frames[..8] {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, frame.clone()))
				.unwrap();
		}
		let mut consumer = producer.consume();
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		for frame in &frames[8..] {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, frame.clone()))
				.unwrap();
		}
		let held = producer.handle.state.read().held();
		assert!((2..=8).contains(&held), "shed into the prefetch: {held}");
		assert!(consumer.finished().now_or_never().is_none(), "still pending");
		for frame in &frames[1..8] {
			let read = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(&read.payload, frame);
		}
	}

	/// `next_frame` drains frames a prior `read_frame` prefetched, preserving order.
	#[test]
	#[cfg(feature = "async")]
	fn interleave_read_and_next_frame() {
		let mut producer = Info { start: 0 }.produce();
		for i in 0..5u8 {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i; 1])))
				.unwrap();
		}
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		// The first whole-frame read prefetches all five frames into the batch.
		let f0 = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(f0.payload, Bytes::from(vec![0u8; 1]));

		// next_frame must continue from the batch, not skip ahead or repeat.
		for i in 1..5u8 {
			let mut f = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
			let data = f.read_all().now_or_never().unwrap().unwrap();
			assert_eq!(data, Bytes::from(vec![i; 1]));
		}
		assert!(consumer.next_frame().now_or_never().unwrap().unwrap().is_none());
	}

	/// A `read_frame` whose index sits past the buffered frames (cleared by an abort)
	/// must surface the error, not panic on an out-of-range `range(local..)`.
	#[test]
	#[cfg(feature = "async")]
	fn read_frame_past_cleared_frames_does_not_panic() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
			.unwrap();

		let mut consumer = producer.consume();
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

		// Abort clears the cached frames but leaves the consumer's index (2) past them, so the
		// refill's `local` (2) exceeds `frames.len()` (0).
		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);

		let result = consumer.read_frame().now_or_never().unwrap();
		assert!(
			matches!(result, Err(Error::Stream(StreamError::Cancel))),
			"expected Cancel, got {result:?}"
		);
	}

	/// Dropping a consumer mid-batch must drop the buffered-but-untaken frames
	/// (exercises the `MaybeUninit` Drop path; run under miri to catch leaks/UB).
	#[test]
	#[cfg(feature = "async")]
	fn drop_with_partial_batch() {
		let mut producer = Info { start: 0 }.produce();
		for _ in 0..Prefetch::CAP {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"x")))
				.unwrap();
		}
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		// Take one frame so the batch is filled but only partially drained.
		let _ = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		drop(consumer);
	}

	/// A parked chunk reader is woken by each chunk write. kio only notifies when
	/// a write guard was mutably accessed, so `frame_notify` must mark the guard
	/// modified; a guard dropped untouched wakes nobody and the reader would
	/// stall until the frame completed.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn chunk_write_wakes_parked_reader() {
		let producer = Info { start: 0 }.produce();
		let mut consumer = producer.consume();
		let mut frame = producer
			.create_frame(frame::Info {
				size: 6,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		let mut f = consumer.next_frame().await.unwrap().unwrap();
		let handle = kio::clock::sim::spawn(async move { f.read_chunk().await });
		// Let the reader park on the empty partial before the chunk lands.
		kio::clock::sleep(std::time::Duration::from_millis(50)).await;
		frame.write(Bytes::from_static(b"foo")).unwrap();
		let chunk = kio::clock::timeout(std::time::Duration::from_secs(2), handle)
			.await
			.expect("parked chunk reader was never woken by the chunk write")
			.unwrap()
			.unwrap();
		assert_eq!(chunk, Some(Bytes::from_static(b"foo")));
	}

	/// Each frame is stamped when its last byte lands, whichever way it is written, and
	/// readers see that stamp however late they read.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn frames_carry_when_they_landed() {
		use std::time::Duration;

		let start = kio::clock::now();
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();

		kio::clock::sleep(Duration::from_millis(10)).await;
		let mut chunked = producer
			.create_frame(frame::Info {
				size: 2,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		chunked.write(Bytes::from_static(b"b")).unwrap();
		kio::clock::sleep(Duration::from_millis(10)).await;
		chunked.write(Bytes::from_static(b"c")).unwrap();
		producer = chunked.finish().unwrap();

		kio::clock::sleep(Duration::from_millis(10)).await;
		let mut batch = frame::Buffer::<2>::new();
		batch
			.push(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
			.unwrap();
		kio::clock::sleep(Duration::from_millis(10)).await;
		batch
			.push(Frame::new(Timestamp::ZERO, Bytes::from_static(b"e")))
			.unwrap();
		producer.write_frames(&mut batch).unwrap();
		let producer = producer.finish().unwrap();

		kio::clock::sleep(Duration::from_secs(1)).await;
		let mut consumer = producer.consume();
		let mut created = Vec::new();
		while let Some(frame) = consumer.read_frame().await.unwrap() {
			created.push(frame.created.duration_since(start).as_millis());
		}
		assert_eq!(created, [0, 20, 40, 40], "stamped on completion, a batch at its write");
	}

	/// A group is stamped when it is created here, and a reader pulling it late from its track
	/// still sees that stamp.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn groups_carry_when_they_landed() {
		let start = kio::clock::now();
		let alone = Info { start: 0 }.produce();
		let track = crate::broadcast::Info::new()
			.produce()
			.create_track("test", None)
			.unwrap();
		let mut subscriber = track.subscribe(None);
		let live = track.create_empty(Info { start: 0 }).unwrap();

		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		assert_eq!(alone.consume().created(), start);
		let group = subscriber.recv_group().await.unwrap().expect("the live group");
		assert_eq!(group.created(), start);
		assert_eq!(group.clone().created(), start, "a clone keeps it");

		alone.finish().unwrap();
		live.finish().unwrap();
	}

	/// A frame whose timestamp is at a different scale is converted to the group's
	/// scale by `create_frame`.
	#[test]
	fn create_frame_converts_mismatched_scale() {
		use crate::{Timescale, Timestamp};

		let producer = Producer::new(
			Info { start: 0 },
			track::Info::default().with_timescale(Timescale::MICRO),
			Default::default(),
		);
		let frame = frame::Info {
			size: 3,
			timestamp: Timestamp::from_millis(1).unwrap(), // 1ms -> 1000µs
		};
		let writer = producer.create_frame(frame).unwrap();
		assert_eq!(writer.timestamp.scale(), Some(Timescale::MICRO));
		assert_eq!(writer.timestamp.value(), 1000);
	}

	/// A group can start partway in, so a route can serve the tail of a group whose
	/// head came from somewhere else.
	#[test]
	#[cfg(feature = "async")]
	fn start_at_starts_the_group_later() {
		let mut producer = Info { start: 0 }.produce();
		producer.start_at(3).unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
			.unwrap();
		let producer = producer.finish().unwrap();

		// The frame landed at index 3, so the group's length counts the missing head.
		assert_eq!(producer.frame_count(), 4);

		let mut consumer = producer.consume();
		assert_eq!(consumer.frame_count(), 4);

		// A reader positioned at the start is missing the head, and `finished` answers
		// for that cursor.
		assert!(matches!(
			consumer.finished().now_or_never().unwrap(),
			Err(Error::Lagged)
		));
		assert!(matches!(
			consumer.read_frame().now_or_never().unwrap(),
			Err(Error::Lagged)
		));
	}

	/// Seeking to the group's first available frame is how a front's pump picks up
	/// the tail; a lower index clamps up rather than failing.
	#[test]
	#[cfg(feature = "async")]
	fn start_at_clamps_up_to_the_first_frame() {
		let mut producer = Info { start: 0 }.produce();
		producer.start_at(3).unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume().with_range(1..);
		assert_eq!(consumer.index(), 3, "clamped up to the first frame that exists");
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
			Bytes::from_static(b"d")
		);
	}

	/// `end_at` ends the read cleanly at the cap, and raising it re-offers the frames
	/// still cached behind it.
	#[test]
	#[cfg(feature = "async")]
	fn end_at_caps_and_reopens() {
		let mut producer = Info { start: 0 }.produce();
		for i in 0..4u8 {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i])))
				.unwrap();
		}
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		consumer = consumer.with_range(..2);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			0
		);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			1
		);
		assert!(
			consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
			"capped reads end cleanly"
		);

		consumer = consumer.with_range(..);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			2
		);
	}

	#[test]
	#[cfg(feature = "async")]
	fn frame_ranges_preserve_progress_and_make_inclusion_explicit() {
		let mut producer = Info { start: 0 }.produce();
		for i in 0..4u8 {
			producer
				.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i])))
				.unwrap();
		}
		let producer = producer.finish().unwrap();
		let mut consumer = producer.consume();
		consumer = consumer.with_range(1..=1);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			1
		);
		assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
		consumer = consumer.with_range(..3);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			2
		);
		assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
		consumer = consumer.with_range(0..=3);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			3
		);
	}

	/// An exclusive cap at 0 is the empty range: no frame is delivered, and raising
	/// it re-offers the held frames.
	#[test]
	#[cfg(feature = "async")]
	fn end_at_zero_is_empty() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"x")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let mut consumer = producer.consume();
		consumer = consumer.with_range(..0);
		assert!(
			consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
			"empty cap delivers nothing"
		);

		consumer = consumer.with_range(..1);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
			Bytes::from_static(b"x")
		);
	}

	/// Where the group begins is part of its shape, so it can't move once frames exist.
	#[test]
	fn start_at_rejected_after_a_frame() {
		let mut producer = Info { start: 0 }.produce();
		// Re-declaring before the first frame is fine; the shape isn't committed yet.
		producer.start_at(2).unwrap();
		producer.start_at(3).unwrap();
		assert!(
			matches!(producer.start_at(2), Err(Error::Closed)),
			"the start never moves back"
		);

		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		assert!(matches!(producer.start_at(4), Err(Error::Closed)));
		assert_eq!(producer.frame_count(), 4, "the frame landed at index 3");
	}

	/// The start must leave room for at least one frame index.
	#[test]
	fn start_at_rejects_the_largest_index() {
		let mut producer = Info { start: 0 }.produce();
		assert!(matches!(
			producer.start_at(usize::MAX as u64),
			Err(Error::BoundsExceeded(_))
		));
	}

	/// The per-frame size cap (the group byte budget) is enforced before allocating.
	#[test]
	fn create_frame_rejects_oversized() {
		let producer = Info { start: 0 }.produce();
		let result = producer.create_frame(frame::Info {
			size: MAX_CACHE_BYTES + 1,
			timestamp: Timestamp::ZERO,
		});
		assert!(matches!(result, Err(Error::FrameTooLarge)));
	}

	fn sized(size: u64) -> frame::Info {
		frame::Info {
			size,
			timestamp: Timestamp::ZERO,
		}
	}

	/// A declared size costs the peer nothing, so the pool is charged as the bytes
	/// arrive. Charging the declaration would let a peer evict the cache without
	/// sending anything.
	#[test]
	fn frame_is_charged_as_written() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let producer = Producer::new(Info { start: 0 }, track::Info::timed(), cache);
		let before = pool.used();

		let observing = producer.handle();
		let mut frame = producer.create_frame(sized(MAX_CACHE_BYTES)).unwrap();
		assert_eq!(pool.used(), before, "the declared size was charged");

		frame.write_deferred(Bytes::from(vec![0u8; 100])).unwrap();
		assert_eq!(pool.used(), before, "charged before the write was published");
		frame.notify();
		assert_eq!(pool.used(), before + 100);
		assert_eq!(observing.state.read().cache, 100);
		// A reader skipping the group still misses the whole declared frame.
		assert_eq!(observing.state.read().content().bytes, MAX_CACHE_BYTES);

		// Aborting releases what was charged.
		frame.abort_with(Error::Stream(StreamError::Cancel));
		assert_eq!(observing.state.read().cache, 0);
		assert!(pool.used() <= before);
	}

	/// An open frame still reads its group: which one it is, how many frames it holds,
	/// and whether anyone reads it. Finishing the frame hands the same writer back.
	#[test]
	#[cfg(feature = "async")]
	fn an_open_frame_reads_its_group() {
		let mut producer = Info { start: 3 }.produce();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		let mut consumer = producer.consume();

		let mut frame = producer.create_frame(sized(1)).unwrap();
		let group = frame.group();
		assert_eq!(group.start, 3);
		assert_eq!(group.frame_count(), 2, "the open frame counts");
		assert!(group.demand().wanted());
		assert!(group.poll_closed(&kio::Waiter::noop()).is_pending());

		frame.write(Bytes::from_static(b"b")).unwrap();
		let producer = frame.finish().unwrap();
		producer.finish().unwrap();
		let mut read = || consumer.read_frame().now_or_never().unwrap().unwrap();
		assert_eq!(read().unwrap().payload, Bytes::from_static(b"a"));
		assert_eq!(read().unwrap().payload, Bytes::from_static(b"b"));
		assert!(read().is_none());
	}

	#[test]
	fn refused_frame_aborts_with_its_error() {
		let producer = Info { start: 0 }.produce();
		let handle = producer.handle();
		assert!(matches!(
			producer.create_frame(sized(MAX_CACHE_BYTES + 1)),
			Err(Error::FrameTooLarge)
		));
		assert!(matches!(
			handle.poll_closed(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::FrameTooLarge))
		));
	}

	/// `closed` settles on a finish, and an abort after it only frees the cache: the
	/// outcome stays clean, a drained reader ends cleanly, and nothing records a cut.
	#[test]
	fn abort_after_finish_keeps_the_clean_outcome() {
		let mut producer = Info { start: 0 }.produce();
		let handle = producer.handle();
		let demand = producer.demand();
		let mut consumer = producer.consume();
		let waiter = kio::Waiter::noop();
		assert!(producer.poll_closed(&waiter).is_pending());
		assert!(demand.poll_closed(&waiter).is_pending());

		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		let producer = producer.finish().unwrap();
		assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Ok(()))));
		assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Ok(()))));
		assert!(
			handle.poll_aborted(&waiter).is_pending(),
			"a finish alone frees nothing"
		);
		assert!(matches!(consumer.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));

		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Ok(()))));
		assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Ok(()))));
		assert!(matches!(
			handle.poll_aborted(&waiter),
			Poll::Ready(Error::Stream(StreamError::Cancel))
		));
		assert!(!handle.fate().failed());
		assert!(matches!(consumer.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	}

	/// An abort before the finish is the outcome, on every observer.
	#[test]
	fn abort_before_finish_is_the_outcome() {
		let producer = Info { start: 0 }.produce();
		let handle = producer.handle();
		let demand = producer.demand();
		producer.handle().abort(Error::Timeout).unwrap();
		drop(producer);
		let waiter = kio::Waiter::noop();
		assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Err(Error::Timeout))));
		assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Err(Error::Timeout))));
	}

	/// Completing a frame charges whatever it wrote since the last notify.
	#[test]
	fn frame_commit_charges_the_tail() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let producer = Producer::new(Info { start: 0 }, track::Info::timed(), cache);
		let before = pool.used();

		let observing = producer.handle();
		let mut frame = producer.create_frame(sized(300)).unwrap();
		frame.write(Bytes::from(vec![0u8; 100])).unwrap();
		frame.write_deferred(Bytes::from(vec![0u8; 200])).unwrap();
		let _producer = frame.finish().unwrap();
		assert_eq!(pool.used(), before + 300);
		assert_eq!(observing.state.read().cache, 300);
	}

	/// Frames within their origin's budget allocate their declared size up front; past
	/// it, a frame's buffer holds only what has arrived. A frame hands its share back
	/// once it ends.
	#[test]
	fn frame_budget_bounds_upfront_allocation() {
		let budget = frame::Budget::new(1024);
		let pool = cache::Pool::unbounded();
		let group = |key| {
			let cache = cache::Track::new(pool.clone(), budget.clone(), Default::default(), kio::Weak::new());
			Producer::new(Info { start: key }, track::Info::timed(), cache)
		};
		let a = group(0);
		let b = group(1);

		let mut first = a.create_frame(sized(1024)).unwrap();
		first.write(Bytes::from_static(b"x")).unwrap();
		assert_eq!(first.allocated(), 1024, "a frame within budget is allocated up front");

		let mut second = b.create_frame(sized(MAX_CACHE_BYTES)).unwrap();
		second.write(Bytes::from(vec![0u8; 100])).unwrap();
		assert_eq!(
			second.allocated(),
			100,
			"a frame past budget allocated its declared size"
		);
		second.abort_with(Error::Stream(StreamError::Cancel));

		first.write(Bytes::from(vec![0u8; 1023])).unwrap();
		let a = first.finish().unwrap();
		a.finish().unwrap();

		let a = group(2);
		let mut third = a.create_frame(sized(1024)).unwrap();
		third.write(Bytes::from_static(b"x")).unwrap();
		assert_eq!(third.allocated(), 1024, "the finished frame did not return its share");
	}

	/// A frame past one segment reserves and allocates a segment rather than its declared
	/// size, so a peer declaring the largest frame commits no more than a small one.
	#[test]
	fn a_large_frame_allocates_one_segment_ahead() {
		let budget = frame::Budget::new(2 * frame::SEGMENT);
		let pool = cache::Pool::unbounded();
		let group = |key| {
			let cache = cache::Track::new(pool.clone(), budget.clone(), Default::default(), kio::Weak::new());
			Producer::new(Info { start: key }, track::Info::timed(), cache)
		};

		let frames: Vec<_> = (0..2)
			.map(|key| {
				let mut frame = group(key).create_frame(sized(MAX_CACHE_BYTES)).unwrap();
				frame.write(Bytes::from_static(b"x")).unwrap();
				frame
			})
			.collect();
		for frame in &frames {
			assert_eq!(frame.allocated(), frame::SEGMENT, "reserved other than one segment");
		}
	}

	/// A prefetched batch mixing small and segmented frames hands each one out intact,
	/// whether it is read whole, streamed, or read as stored for the wire.
	#[test]
	#[cfg(feature = "async")]
	fn a_batch_mixes_segmented_frames() {
		let mut group = Info { start: 0 }.produce();
		let payloads: Vec<Bytes> = (0..Prefetch::CAP)
			.map(|i| match i % 2 {
				0 => Bytes::from(vec![i as u8; 3]),
				_ => Bytes::from(frame::pattern(i, 2 * frame::SEGMENT + 7)),
			})
			.collect();
		for payload in &payloads {
			let mut frame = group
				.create_frame(frame::Info {
					size: payload.len() as u64,
					timestamp: Timestamp::ZERO,
				})
				.unwrap();
			// Written in pieces, so the large ones chain.
			for piece in payload.chunks(300_000) {
				frame.write(payload.slice_ref(piece)).unwrap();
			}
			group = frame.finish().unwrap();
		}
		let group = group.finish().unwrap();

		let mut whole = group.consume();
		for (i, payload) in payloads.iter().enumerate() {
			let frame = whole.read_frame().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(&frame.payload, payload, "whole frame {i}");
		}

		// The first read prefetches the batch, so the streamed rest come out of it.
		let mut mixed = group.consume();
		mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
		for (i, payload) in payloads.iter().enumerate().skip(1) {
			let mut frame = mixed.next_frame().now_or_never().unwrap().unwrap().unwrap();
			let first = frame.read_chunk().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(
				first.len(),
				payload.len().min(frame::SEGMENT),
				"streamed frame {i} lost its segments"
			);
			let rest = frame.read_all().now_or_never().unwrap().unwrap();
			assert_eq!([first, rest].concat(), payload[..], "streamed frame {i}");
		}

		let mut objects = group.consume();
		let waiter = kio::Waiter::noop();
		for (i, payload) in payloads.iter().enumerate() {
			let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
				panic!("frame {i} is ready");
			};
			let chained = matches!(object.frame.payload, Payload::Chain(_));
			assert_eq!(chained, payload.len() > frame::SEGMENT, "stored frame {i}");
			assert_eq!(object.frame.payload.contiguous(0), payload, "stored frame {i}");
		}
	}

	/// A repetitive frame DEFLATE shrinks, distinct per index.
	fn verbose(index: usize) -> Bytes {
		Bytes::from(format!("{index}:{}", "moq".repeat(300)))
	}

	/// A scale-less frame of `size` bytes in group 0.
	fn untimed(size: usize) -> frame::Info {
		frame::Info {
			size: size as u64,
			timestamp: Timestamp::unscaled(0),
		}
	}

	fn compressed_group(pool: &cache::Pool) -> Producer {
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		Producer::new(
			Info::from(0u64),
			track::Info::default().with_compression(crate::track::Compression::Deflate),
			cache,
		)
	}

	fn read_plain(consumer: &mut Consumer) -> Result<Option<Bytes>> {
		match consumer.poll_read_frame(&kio::Waiter::noop()) {
			Poll::Ready(res) => res.map(|frame| frame.map(|frame| frame.payload)),
			Poll::Pending => panic!("the frame is ready"),
		}
	}

	#[test]
	fn a_deflate_header_opens_before_its_payload_slice() {
		let group = compressed_group(&cache::Pool::unbounded());
		let mut headers = group.consume();
		let mut raw = group.consume().compressed();
		let mut plain = group.consume();
		let mut open = group.create_frame(untimed(3)).unwrap();
		let waiter = kio::Waiter::noop();

		assert!(matches!(headers.poll_next_header(&waiter), Poll::Ready(Ok(Some(header))) if header.info.size == 3));
		assert!(raw.poll_next_frame(&waiter).is_pending());
		assert!(plain.poll_next_frame(&waiter).is_pending());
		open.write(Bytes::from_static(b"abc")).unwrap();
		open.finish().unwrap().finish().unwrap();
		assert!(matches!(raw.poll_next_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert_eq!(read_plain(&mut plain).unwrap(), Some(Bytes::from_static(b"abc")));
		assert!(matches!(headers.poll_next_header(&waiter), Poll::Ready(Ok(None))));
	}

	/// A compressed group sheds its stored slices like a plain one. Its plain copy inflates
	/// them first once a plain reader started, so that reader carries on past the shed
	/// front, and sheds its own front past the tail; a plain or raw reader that starts after
	/// frame 0 was shed gets `Evicted`.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	#[cfg(feature = "async")]
	fn a_long_compressed_group_sheds_its_front() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		let mut plain = group.consume();
		let mut raw = group.consume().compressed();

		let frames = mebibytes(80);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frames[0].clone()))
			.unwrap();
		assert_eq!(read_plain(&mut plain).unwrap().unwrap(), frames[0]);
		// 34 frames behind, past the stored tail but within the inflated one: the slices it
		// needs inflate before they go.
		for frame in &frames[1..35] {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
				.unwrap();
		}
		for (index, frame) in frames.iter().enumerate().skip(35) {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
				.unwrap();
			let read = read_plain(&mut plain).unwrap().unwrap();
			assert_eq!(read, frames[index - 34], "frame {}", index - 34);
			assert!(pool.used() <= 3 * MAX_CACHE_BYTES, "{} bytes held", pool.used());
		}
		assert!(group.handle.state.read().held() > 1, "the slices were shed");

		let mut late = group.consume();
		assert!(matches!(
			read_plain(&mut late),
			Err(Error::Stream(StreamError::Evicted))
		));
		assert!(matches!(
			raw.read_frame().now_or_never().unwrap(),
			Err(Error::Stream(StreamError::Evicted))
		));
	}

	/// A compressed copy that shed its front slices before any plain read inflated them
	/// continues no plain reader, even past them: inflating its frame needs them. A raw
	/// reader takes the stored slice.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	#[cfg(feature = "async")]
	fn a_copy_shed_before_inflating_continues_no_plain_reader() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		for frame in &mebibytes(40) {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
				.unwrap();
		}
		let held = group.handle.state.read().held();
		assert!(held > 1, "the slices were shed");
		let copy = group.consume();
		let mut plain = group.consume();
		plain.skip_to(held as u64);
		assert!(!copy.continues(&plain, held));
		assert!(
			matches!(read_plain(&mut plain), Err(Error::Stream(StreamError::Evicted))),
			"inflating needs them"
		);
		assert!(copy.continues(&group.consume().compressed(), held));
	}

	/// The inflated copy charges each frame's slot, so empty frames count toward its tail.
	#[test]
	#[cfg(feature = "async")]
	fn the_inflated_copy_charges_its_slots() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		let mut plain = group.consume();
		for _ in 0..1_000 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), Bytes::new()))
				.unwrap();
			assert!(read_plain(&mut plain).unwrap().unwrap().is_empty());
		}
		let flate = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
		assert!(flate.lock().bytes >= 1_000 * size_of::<Entry>() as u64);
	}

	/// A group of four frames whose slices are all inflated, with the pace each frame ends at.
	/// No reader took any, so nothing is owed to the pace yet.
	#[cfg(feature = "async")]
	fn inflated_group(pool: &cache::Pool) -> (Producer, Arc<Plain>, Vec<u64>) {
		let mut group = compressed_group(pool);
		for index in 0..4 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
				.unwrap();
		}
		take_slices(&group.handle, 3).run(&stats::Meter::default());
		let state = group.handle.state.read();
		let ends = (0..4).map(|index| state.entry(index).unwrap().end).collect();
		let copy = state.flate.as_ref().unwrap().plain.clone();
		drop(state);
		assert_eq!(copy.len.load(Ordering::Acquire), 4, "every slice inflated");
		(group, copy, ends)
	}

	/// A taken-frame shed drops the inflated frames of the slices a reader took along with the
	/// slices, and stops at the first frame that reader has yet to take.
	#[test]
	#[cfg(feature = "async")]
	fn a_taken_shed_drops_the_inflated_frames_a_reader_took() {
		let pool = cache::Pool::unbounded();
		let (group, plain, ends) = inflated_group(&pool);
		let billed = plain.bill.size();
		// Frames 0 and 1 are all that is held of the slices, as after a long group's tail shed.
		group.handle.state.write().ok().unwrap().shed_frames(2, true);
		group.handle.state.read().pace.took(ends[0]);

		group.handle.shed_taken();
		assert_eq!(plain.lock().base, 1, "only the frame its reader took went");
		assert!(plain.bill.size() < billed, "the inflated frame was billed");
		assert_eq!(plain.get(1).unwrap(), verbose(1), "an owed frame stayed");

		group.handle.state.read().pace.took(ends[3]);
		group.handle.shed_taken();
		let state = plain.lock();
		assert_eq!(
			(state.base, state.frames.len()),
			(4, 0),
			"every frame a reader took went"
		);
		assert_eq!(state.bytes, 0);
		drop(state);
		assert!(matches!(plain.get(0), Err(Error::Stream(StreamError::Evicted))));
		assert_eq!(group.handle.state.read().held(), 4, "the slices went too");
	}

	/// A copy whose content other copies share leaves the inflated frames alone: a sibling's
	/// reader, on its own pace scale, may still be owed them, and cannot inflate them again.
	#[test]
	#[cfg(feature = "async")]
	fn a_taken_shed_leaves_inflated_frames_shared_content_holds() {
		let pool = cache::Pool::unbounded();
		let (group, plain, ends) = inflated_group(&pool);
		group.handle.activate_content().unwrap().unwrap();
		group.handle.state.read().pace.took(ends[3]);

		group.handle.shed_taken();
		assert_eq!(plain.lock().base, 0, "a shared inflated copy was shed");
		assert_eq!(group.handle.state.read().held(), 4, "the slices still went");
	}

	/// Once a job that pinned frames from a reclaim is done, the edge lists again for them, even
	/// when every slice they came from is shed and its reader's progress shows nothing new.
	#[test]
	#[cfg(feature = "async")]
	fn a_finished_job_relists_the_frames_it_pinned() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(
			pool.clone(),
			Default::default(),
			cache::Edges::new(Some(1 << 30)),
			kio::Weak::new(),
		);
		let mut group = Producer::new(
			Info::from(0u64),
			track::Info::default().with_compression(crate::track::Compression::Deflate),
			cache.clone(),
		);
		for index in 0..4 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
				.unwrap();
		}
		// Inflated without telling the session, so only the job's drop can list the edge.
		take_slices(&group.handle, 3).inflate(&stats::Meter::default());
		let end = group.handle.state.read().entry(3).unwrap().end;
		// Taken before the copy is the live edge, so it lists nothing; a reclaim that visited
		// it meanwhile would have left it unlisted the same way.
		group.handle.state.read().pace.took(end);
		group.handle.state.write().ok().unwrap().charge.promote();
		assert!(!cache.listed());

		let job = take_slices(&group.handle, 2);
		assert!(!cache.listed(), "a job in flight listed the edge");
		drop(job);
		assert!(cache.listed(), "the pinned frames went unreported");
	}

	/// A taken-frame shed never passes the frames an inflate job in flight has yet to take: the
	/// job reads them back once the group's guard is released, after its slices were counted
	/// taken, and a later reader reaches the rest only once the job is done.
	#[test]
	#[cfg(feature = "async")]
	fn a_taken_shed_leaves_the_frames_of_a_job_in_flight() {
		let pool = cache::Pool::unbounded();
		let (group, plain, ends) = inflated_group(&pool);
		let job = take_slices(&group.handle, 2);
		group.handle.state.read().pace.took(ends[3]);

		group.handle.shed_taken();
		assert_eq!(plain.lock().base, 2, "a frame the job needs went");
		job.run(&stats::Meter::default());
		assert_eq!(job.get(2).unwrap(), verbose(2));
		assert_eq!(job.get(3).unwrap(), verbose(3));

		drop(job);
		group.handle.shed_taken();
		assert_eq!(plain.lock().base, 4, "the finished job still pinned its frames");
	}

	/// A batch of large frames that deflate to almost nothing stays within one tail of
	/// inflated bytes, and the copy sheds what the reader took past its tail.
	#[test]
	#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
	#[cfg(feature = "async")]
	fn a_batch_of_large_compressible_frames_stays_in_the_tail() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		let frame = Bytes::from(vec![7u8; 31 << 20]);
		for _ in 0..8 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
				.unwrap();
		}
		let group = group.finish().unwrap();
		let mut plain = group.consume();
		for _ in 0..8 {
			assert_eq!(read_plain(&mut plain).unwrap().unwrap(), frame);
		}
		drop(plain);
		let flate = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
		assert!(
			flate.lock().bytes <= MAX_CACHE_BYTES,
			"{} inflated bytes held",
			flate.lock().bytes
		);
	}

	/// Every group starts cold even when a finished encoder is reused. Open groups
	/// keep independent windows, and aborting one does not consume another's spare.
	#[test]
	#[cfg(feature = "async")]
	fn reused_encoders_start_independent_group_streams() {
		let pool = cache::Pool::unbounded();
		let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let info = track::Info::default().with_compression(crate::track::Compression::Deflate);
		let mut concurrent = Producer::new(0u64.into(), info.clone(), account.clone());
		concurrent
			.write_frame(Frame::new(crate::Timestamp::unscaled(concurrent.start), verbose(0)))
			.unwrap();
		for key in 1..5u64 {
			let mut group = Producer::new(key.into(), info.clone(), account.clone());
			let mut reference = flate::Encoder::new();
			let frames = [verbose(0), Bytes::new(), verbose(key as usize)];
			let slices: Vec<_> = frames.iter().map(|frame| reference.frame(frame)).collect();
			for frame in &frames {
				group
					.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
					.unwrap();
			}
			let group = group.finish().unwrap();
			let mut raw = group.consume().compressed();
			let mut decoder = flate::Decoder::new();
			for (frame, expected) in frames.iter().zip(&slices) {
				let Poll::Ready(Ok(Some(object))) = raw.poll_read_object(&kio::Waiter::noop()) else {
					panic!("a stored slice is ready");
				};
				let slice = object.frame.payload.contiguous(0);
				assert_eq!(slice, *expected, "reuse must emit a cold stream");
				assert_eq!(decoder.frame(&slice, frame.len()).unwrap(), *frame);
			}
		}
		concurrent
			.write_frame(Frame::new(crate::Timestamp::unscaled(concurrent.start), verbose(1)))
			.unwrap();
		let mut reader = concurrent.consume();
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));
		concurrent.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(concurrent);
		drop(reader);
		assert_eq!(pool.used(), flate::ENCODER_HEAP, "the spare survives a sibling's abort");
		drop(account);
		assert_eq!(pool.used(), 0);
	}

	/// A compressed group stores DEFLATE slices, hands plain readers the frames as written
	/// from one shared inflated copy, and hands egress the slices with their sizes.
	#[test]
	#[cfg(feature = "async")]
	fn compressed_group_stores_slices_and_inflates_once() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		// A chunked frame's payload is compressed whole after its last chunk.
		let mut frame = group.create_frame(untimed(verbose(1).len())).unwrap();
		for chunk in verbose(1).chunks(100) {
			frame.write(Bytes::copy_from_slice(chunk)).unwrap();
		}
		group = frame.finish().unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(2)))
			.unwrap();
		let group = group.finish().unwrap();

		let plain: usize = (0..3).map(|index| verbose(index).len()).sum();
		let stored = pool.used();
		let uncompressed = cache::Pool::unbounded();
		let mut reference = Producer::new(
			Info::from(0u64),
			track::Info::default(),
			cache::Track::new(
				uncompressed.clone(),
				Default::default(),
				Default::default(),
				kio::Weak::new(),
			),
		);
		for index in 0..3 {
			reference
				.write_frame(Frame::new(crate::Timestamp::unscaled(reference.start), verbose(index)))
				.unwrap();
		}
		let _reference = reference.finish().unwrap();
		assert!(
			stored - flate::ENCODER_HEAP + (plain as u64) / 2 < uncompressed.used(),
			"slices are stored: {stored} against {}",
			uncompressed.used()
		);

		let mut first = group.consume();
		let mut second = group.consume();
		for index in 0..3 {
			assert_eq!(
				read_plain(&mut first).unwrap().unwrap(),
				verbose(index),
				"frame {index}"
			);
		}
		let inflated = pool.used();
		assert!(inflated >= stored + plain as u64, "the inflated copy is billed");
		for index in 0..3 {
			assert_eq!(
				read_plain(&mut second).unwrap().unwrap(),
				verbose(index),
				"frame {index}"
			);
		}
		assert_eq!(pool.used(), inflated, "a second reader shares the inflated copy");
		assert!(read_plain(&mut first).unwrap().is_none());

		let mut raw = group.consume().compressed();
		let mut decoder = flate::Decoder::new();
		for index in 0..3 {
			let Poll::Ready(Ok(Some(object))) = raw.poll_read_object(&kio::Waiter::noop()) else {
				panic!("frame {index} is ready");
			};
			let size = object.inflated.expect("a stored slice carries its size");
			assert_eq!(size, verbose(index).len() as u64);
			let frame = decoder
				.frame(&object.frame.payload.contiguous(0), size as usize)
				.unwrap();
			assert_eq!(frame, verbose(index), "slice {index}");
		}

		drop((first, second, raw));
		drop(group);
		assert_eq!(pool.used(), 0, "the inflated copy is released with the group");
	}

	/// A compressed successor adopts a failed compressed copy's slices with their inflated
	/// sizes, so its plain readers inflate the group from its first frame; a plain head is
	/// not its form and stays out.
	#[test]
	#[cfg(feature = "async")]
	fn a_compressed_group_adopts_a_compressed_head() {
		let pool = cache::Pool::unbounded();
		let fail = |group: &mut Producer| {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
				.unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
				.unwrap();
			let handoff = group.consume().handoff();
			group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
			handoff.head().expect("held for its resumers")
		};
		let successor = || {
			let mut group = compressed_group(&pool);
			group.start_at(2).unwrap();
			group
		};

		let plain = fail(&mut Producer::new(
			Info::from(0u64),
			track::Info::default(),
			cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new()),
		));
		let refused = successor();
		refused.handle.adopt_head(&plain);
		assert_eq!(refused.handle.state.read().offset, 2, "a plain head stays out");

		let head = fail(&mut compressed_group(&pool));
		let group = successor();
		group.handle.adopt_head(&head);
		let group = group.finish().unwrap();
		let mut reader = group.consume();
		for index in 0..2 {
			assert_eq!(
				read_plain(&mut reader).unwrap().unwrap(),
				verbose(index),
				"frame {index}"
			);
		}
		assert!(read_plain(&mut reader).unwrap().is_none());
	}

	/// The slices a plain read up to local frame `last` takes under the group's guard.
	fn take_slices(group: &Handle, last: usize) -> Inflate {
		let state = group.state.read();
		state.inflate(state.flate.as_ref().unwrap(), last, last).unwrap()
	}

	/// Plain readers inflate with the group's guard released, into one shared copy: a reader
	/// that took the same slices skips what another inflated, the bytes count toward the
	/// group's eviction size and the inflating reader's stats once, and a reader that took
	/// its slices before a release bills nothing after it.
	#[test]
	#[cfg(feature = "async")]
	fn inflation_is_shared_and_stops_at_release() {
		let registry = stats::Registry::new(stats::Config::new());
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
		let inflated = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.find(|(_, role, _)| *role == stats::Role::Publisher)
				.map_or(0, |(_, _, traffic)| traffic.inflated)
		};
		let plain: u64 = (0..3).map(|index| verbose(index).len() as u64).sum();
		let pool = cache::Pool::unbounded();
		let write = || {
			let mut group = compressed_group(&pool);
			for index in 0..3 {
				group
					.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
					.unwrap();
			}
			group.finish().unwrap()
		};

		let group = write();
		let (stored, used) = (group.handle.cache_size(), pool.used());
		let (first, second) = (take_slices(&group.handle, 2), take_slices(&group.handle, 2));
		first.run(&meter);
		// The inflated copy bills each frame's slot beside its bytes.
		let copy = plain + 3 * size_of::<Entry>() as u64;
		assert_eq!(
			group.handle.cache_size(),
			stored + copy,
			"the copy counts toward eviction once built"
		);
		assert_eq!(pool.used(), used + copy);
		second.run(&meter);
		assert_eq!(
			group.handle.cache_size(),
			stored + copy,
			"the second reader inflates nothing"
		);
		assert_eq!(second.get(1).unwrap(), verbose(1));
		assert_eq!(inflated(), plain, "each inflated byte counts once");

		let group = write();
		let late = take_slices(&group.handle, 1);
		group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		drop(group);
		let used = pool.used();
		late.run(&meter);
		assert!(matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))));
		assert_eq!(pool.used(), used, "a late inflater bills nothing past the release");
		assert_eq!(inflated(), plain);
		// A job belongs to its delivery even when another copy keeps the canonical
		// inflated cache alive. Releasing one must not make its pending read succeed.
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let info = track::Info::default().with_compression(crate::track::Compression::Deflate);
		let mut released = Producer::new(Info::from(0u64), info.clone(), cache.clone());
		released.bound(Bounds { start: 0, end: Some(2) }).unwrap();
		for index in 0..2 {
			released
				.write_frame(Frame::new(crate::Timestamp::unscaled(released.start), verbose(index)))
				.unwrap();
		}
		let released = released.finish().unwrap();
		let content = released.handle.activate_content().unwrap().unwrap();
		let mut survivor = Producer::new(Info::from(0u64), info, cache);
		survivor.handle.share_content(content);
		for index in 0..3 {
			survivor
				.write_frame(Frame::new(crate::Timestamp::unscaled(survivor.start), verbose(index)))
				.unwrap();
		}
		let survivor = survivor.finish().unwrap();
		let late = take_slices(&released.handle, 1);
		released.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		drop(released);
		let used = pool.used();
		late.run(&stats::Meter::default());
		assert!(
			matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))),
			"a released delivery cannot read through another copy's inflation"
		);
		assert_eq!(pool.used(), used, "a released job creates no inflation charge");
		let mut reader = survivor.consume();
		for index in 0..3 {
			assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(index));
		}
		assert!(
			matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))),
			"the other copy's completion cannot revive this read"
		);
	}

	/// A handed-out group counts once, with the first frame its handle counts, whether it reads
	/// whole frames or streams them; one handed out and never read counts nothing, and a clone
	/// of a handed-out consumer never counts it again.
	#[test]
	#[cfg(feature = "async")]
	fn a_group_counts_with_its_first_counted_frame() {
		let registry = stats::Registry::new(stats::Config::new());
		let metered = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == stats::Role::Publisher)
				.fold((0, 0), |(groups, frames), (_, _, traffic)| {
					(groups + traffic.groups, frames + traffic.frames)
				})
		};
		let meter = || registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
		let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
		let mut whole = group.consume().with_meter(meter());
		let mut streamed = group.consume().with_meter(meter());
		let mut clone = streamed.clone();
		let _unread = group.consume().with_meter(meter());
		group
			.write_frame(Frame::new(Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		for _ in 1..3 {
			group
				.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
				.unwrap();
		}
		let _group = group.finish().unwrap();

		for _ in 0..3 {
			assert!(read_plain(&mut whole).unwrap().is_some());
			let Poll::Ready(Ok(Some(_))) = streamed.poll_next_frame(&kio::Waiter::noop()) else {
				panic!("the frame is ready");
			};
			assert!(read_plain(&mut clone).unwrap().is_some());
		}
		assert_eq!(metered(), (2, 9));
	}

	/// A compressed group meters `bytes` as stored, whether a frame is written whole, in a
	/// batch, or in chunks.
	#[test]
	#[cfg(feature = "async")]
	fn compressed_writes_meter_the_stored_bytes() {
		let registry = stats::Registry::new(stats::Config::new());
		let metered = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.find(|(_, role, _)| *role == stats::Role::Publisher)
				.map_or(0, |(_, _, traffic)| traffic.bytes)
		};
		let pool = cache::Pool::unbounded();
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
		let mut group = compressed_group(&pool).with_meter(meter);

		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		let mut batch = frame::Buffer::<2>::new();
		for index in 1..3 {
			batch.push(Frame::new(Timestamp::unscaled(0), verbose(index))).unwrap();
		}
		group.write_frames(&mut batch).unwrap();
		let mut frame = group.create_frame(untimed(verbose(3).len())).unwrap();
		for chunk in verbose(3).chunks(100) {
			frame.write(Bytes::copy_from_slice(chunk)).unwrap();
		}
		group = frame.finish().unwrap();
		let group = group.finish().unwrap();

		let stored: u64 = (group.handle.state.read().entries(0, usize::MAX))
			.map(|entry| entry.frame.payload.len() as u64)
			.sum();
		let plain: u64 = (0..4).map(|index| verbose(index).len() as u64).sum();
		assert!(stored < plain, "the frames compressed");
		assert_eq!(metered(), stored);
	}

	/// Shedding every inflated frame frees the deque that held them, keeping the decoder
	/// for the frames still to come.
	#[test]
	#[cfg(feature = "async")]
	fn shedding_every_inflated_frame_frees_its_slots() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		for index in 0..2 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
				.unwrap();
		}
		let mut reader = group.consume();
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
		let plain = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
		assert!(plain.lock().frames.capacity() > 0);

		group.handle.shed_all();
		assert_eq!(plain.lock().frames.capacity(), 0);
		assert!(plain.lock().decoder.is_some(), "the open group still decodes");
	}

	/// Shedding an adopted head frees the slots it was billed by capacity, empty frames too.
	#[test]
	fn shedding_an_adopted_head_frees_its_slots() {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
		let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
		tail.start_at(64).unwrap();
		let adopter = tail.handle();
		let entry = Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::new()).into(), 0);
		let head = Head {
			content: None,
			start: 0,
			first_object: true,
			entries: vec![entry; 64],
			compressed: false,
			meta: false,
		};
		let before = adopter.state.read().charge.size();
		adopter.adopt_head(&head);
		assert_eq!(adopter.state.read().offset, 0, "the head was adopted");
		assert!(adopter.state.read().charge.size() > before);

		adopter.shed_all();
		assert_eq!(adopter.state.read().front.capacity(), 0);
		assert_eq!(adopter.state.read().charge.size(), before);
		drop(tail);
	}

	/// The codec state counts toward the pool while it lives: the encoder moves to its
	/// track when the group finishes, and a decoder drops when the last frame inflates.
	#[test]
	#[cfg(feature = "async")]
	fn codec_state_is_billed_while_held() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
		assert_eq!(group.handle.cache_size(), stored + flate::ENCODER_HEAP);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
			.unwrap();

		// The read inflates both frames ahead, but the open group may still get a third.
		let mut reader = group.consume();
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
		// The inflated copy bills each frame's slot beside its bytes.
		let inflated = (verbose(0).len() + verbose(1).len() + 2 * size_of::<Entry>()) as u64;
		let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
		let held = stored + flate::ENCODER_HEAP + flate::DECODER_HEAP + inflated;
		assert_eq!(group.handle.cache_size(), held, "an open group keeps both");

		let group = group.finish().unwrap();
		assert_eq!(
			group.handle.cache_size(),
			stored + inflated,
			"finishing releases both from the group"
		);
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));

		// A finished group's decoder goes with the last frame it inflates.
		let mut group = compressed_group(&pool);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		let mut reader = group.consume();
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
			.unwrap();
		let group = group.finish().unwrap();
		let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));
		assert_eq!(group.handle.cache_size(), stored + inflated);

		// So does one whose reader took the last slice before the group finished.
		let mut group = compressed_group(&pool);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
			.unwrap();
		let job = take_slices(&group.handle, 1);
		let group = group.finish().unwrap();
		job.run(&stats::Meter::default());
		let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
		assert_eq!(group.handle.cache_size(), stored + inflated, "the decoder is dropped");
	}

	/// A plain read of a compressed group that started past frame 0 lags on every read,
	/// never handing out the stored slices it cannot inflate.
	#[test]
	fn a_plain_read_past_frame_zero_lags() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		group.start_at(1).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
			.unwrap();
		let group = group.finish().unwrap();

		let mut consumer = group.consume().with_range(1..);
		assert!(matches!(read_plain(&mut consumer), Err(Error::Lagged)));
		assert!(matches!(read_plain(&mut consumer), Err(Error::Lagged)));
	}

	/// A conflict with shared content fails the whole group, including when a batch's
	/// prefix matched. A compressed copy cannot continue with its advanced encoder.
	#[test]
	fn a_refused_shared_write_fails_the_group() {
		for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
			let cache = cache::Track::new(
				cache::Pool::unbounded(),
				Default::default(),
				Default::default(),
				kio::Weak::new(),
			);
			let info = track::Info::default().with_compression(compression);
			let mut first = Producer::new(Info::from(0u64), info.clone(), cache.clone());
			first
				.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), verbose(0)))
				.unwrap();
			first
				.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), verbose(1)))
				.unwrap();
			let content = first.handle.activate_content().unwrap().unwrap();
			let copy = || {
				let copy = Producer::new(Info::from(0u64), info.clone(), cache.clone());
				copy.handle.share_content(content.clone());
				copy
			};

			let mut whole = copy();
			assert!(matches!(
				whole.write_frame(Frame::new(crate::Timestamp::unscaled(whole.start), verbose(10))),
				Err(Error::ProtocolViolation)
			));
			assert!(whole.handle.is_aborted());

			let mut batch = copy();
			let mut frames = frame::Buffer::<2>::new();
			frames.push(Frame::new(Timestamp::unscaled(0), verbose(0))).unwrap();
			frames.push(Frame::new(Timestamp::unscaled(0), verbose(10))).unwrap();
			assert!(matches!(batch.write_frames(&mut frames), Err(Error::ProtocolViolation)));
			assert!(batch.handle.is_aborted());
		}
	}

	/// A received slice that inflates to other than its declared size fails the read.
	#[test]
	fn a_received_size_mismatch_fails_the_read() {
		let pool = cache::Pool::unbounded();
		let group = compressed_group(&pool);
		let slice = flate::Encoder::new().frame(&verbose(0));
		let header = frame::Header {
			info: untimed(slice.len()),
			fields: None,
			inflated: Some(verbose(0).len() as u64 + 1),
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(slice).unwrap();
		let group = frame.finish().unwrap();
		let group = group.finish().unwrap();

		assert!(matches!(read_plain(&mut group.consume()), Err(Error::WrongSize)));
	}

	/// A declared inflated size past the cache budget is refused before anything inflates,
	/// and only a compressed track takes one.
	#[test]
	fn an_inflated_size_is_checked_on_open() {
		let header = |inflated| frame::Header {
			info: untimed(1),
			fields: None,
			inflated: Some(inflated),
		};
		let pool = cache::Pool::unbounded();
		let res = compressed_group(&pool).create_object(header(MAX_CACHE_BYTES + 1));
		assert!(matches!(res, Err(Error::FrameTooLarge)));

		let res = Info::from(0u64).produce_untimed().create_object(header(1));
		assert!(matches!(res, Err(Error::ProtocolViolation)));
	}

	/// A budget that gives up exactly when the test says so, waking the reads it judged as
	/// a real budget does.
	#[derive(Clone, Default)]
	struct Switch(Arc<(AtomicBool, Mutex<kio::WaiterList>)>);

	impl Switch {
		fn set(&self, expired: bool) {
			self.0.0.store(expired, Ordering::Relaxed);
			self.0.1.lock().unwrap().wake();
		}
	}

	impl Expiry for Switch {
		fn is_expired(
			&self,
			_: Option<&crate::model::resume::Recover>,
			waiter: &kio::Waiter,
		) -> Option<std::time::Duration> {
			waiter.register(&mut self.0.1.lock().unwrap());
			self.0.0.load(Ordering::Relaxed).then_some(std::time::Duration::ZERO)
		}

		fn aged(
			&self,
			_: std::time::Duration,
			recover: Option<&crate::model::resume::Recover>,
			waiter: &kio::Waiter,
		) -> bool {
			self.is_expired(recover, waiter).is_some()
		}

		fn for_track(&self, _: &track::Consumer) -> Arc<dyn Expiry> {
			Arc::new(self.clone())
		}

		fn asking(&self) -> crate::model::track::Asking {
			crate::model::track::Asking {
				priority: 0,
				order: crate::model::subscription::Order::Ascending,
			}
		}
	}

	/// A reader that took every frame of an unfinished group still fails with `Old` when
	/// the budget gives up: the producer never finished it, so a clean end would pass the
	/// prefix off as the whole group.
	#[test]
	fn a_drained_unfinished_group_expires_as_old() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();

		let expired = Switch::default();
		let mut group = producer.consume().with_expiry(Arc::new(expired.clone()));
		let waiter = kio::Waiter::noop();
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(group.poll_read_frame(&waiter).is_pending(), "parked at the tail");
		assert!(group.poll_read_frame(&waiter).is_pending(), "and parks again");

		expired.set(true);
		let mut next = group.clone();
		let mut finished = group.clone();
		assert!(matches!(
			group.poll_read_frame(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		));
		assert!(
			matches!(
				group.poll_read_frame(&waiter),
				Poll::Ready(Err(Error::Stream(StreamError::Old)))
			),
			"and stays failed when probed again"
		);
		assert!(matches!(
			next.poll_next_frame(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		));
		assert!(matches!(
			finished.poll_finished(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		));
	}

	/// Records a wake.
	#[derive(Default)]
	struct Woken(AtomicBool);

	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}

	impl Woken {
		fn take(&self) -> bool {
			self.0.swap(false, Ordering::Relaxed)
		}
	}

	/// A frame read that found nothing parks again at once until the group changes, but
	/// parks anew for another task, which the next frame then wakes instead.
	#[test]
	fn an_idle_frame_read_parks_for_the_task_polling_it() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		let mut group = producer.consume();
		let first = Arc::new(Woken::default());
		let waiter = kio::Waiter::new(first.clone().into());
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		for _ in 0..3 {
			assert!(group.poll_read_frame(&waiter).is_pending(), "nothing fired");
		}
		assert!(!first.take());

		let other = Arc::new(Woken::default());
		let moved = kio::Waiter::new(other.clone().into());
		assert!(group.poll_read_frame(&moved).is_pending());
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"b")))
			.unwrap();
		assert!(other.take(), "the next frame wakes the task that polled last");
		assert!(matches!(group.poll_read_frame(&moved), Poll::Ready(Ok(Some(_)))));
	}

	/// A read that parks once and is then woken by its next frame never sets up a gate.
	#[test]
	fn a_read_woken_by_its_frame_takes_no_gate() {
		let mut producer = Info { start: 0 }.produce();
		let mut group = producer.consume();
		let waiter = kio::Waiter::new(Arc::new(Woken::default()).into());
		for payload in [b"a", b"b", b"c"] {
			assert!(group.poll_read_frame(&waiter).is_pending());
			producer
				.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
				.unwrap();
			assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		}
		assert!(group.idle.is_none(), "a reader its own wake polls paid for a gate");
	}

	/// A chunked read that takes the frame a whole-frame read parked on moves the cursor, so
	/// that read looks again rather than waiting out a frame it no longer reads.
	#[test]
	fn a_chunked_read_moves_a_parked_frame_read_on() {
		let producer = Info { start: 0 }.produce();
		let mut group = producer.consume().with_range(0..1);
		let mut frame = producer
			.create_frame(frame::Info {
				size: 6,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		frame.write(Bytes::from_static(b"foo")).unwrap();
		let waiter = kio::Waiter::noop();
		for _ in 0..3 {
			assert!(
				group.poll_read_frame(&waiter).is_pending(),
				"the frame is still arriving"
			);
		}
		assert!(matches!(group.poll_next_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(
			matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))),
			"past the cap"
		);
	}

	/// A reader capped by its range finishes there cleanly whatever becomes of the frames past
	/// it, so a publisher that served the range keeps its stream when the rest fails upstream.
	#[test]
	fn a_capped_reader_finishes_at_its_range_end() {
		let mut producer = Info { start: 0 }.produce();
		for payload in [b"a", b"b"] {
			producer
				.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
				.unwrap();
		}
		let waiter = kio::Waiter::noop();
		let mut capped = producer.consume().with_range(..1);
		let mut whole = producer.consume();
		assert!(capped.poll_finished(&waiter).is_pending(), "its frame is still unread");
		for reader in [&mut capped, &mut whole] {
			assert!(matches!(reader.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		}

		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		assert!(matches!(capped.poll_finished(&waiter), Poll::Ready(Ok(1))));
		assert!(matches!(
			whole.poll_finished(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
		));
	}

	/// A copy its transport bound at frame 4 that finishes after frame 2 ends there: the group
	/// holds two frames, so a reader past them reads a clean end rather than a cut.
	#[test]
	fn a_bounded_copy_finished_short_of_its_bound_ends_cleanly() {
		let mut producer = Info { start: 0 }.produce();
		producer.bound(Bounds { start: 0, end: Some(4) }).unwrap();
		let mut reader = producer.consume();
		for payload in [b"a", b"b"] {
			producer
				.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
				.unwrap();
		}
		producer.finish().unwrap();
		reader.skip_to(4);
		let waiter = kio::Waiter::noop();
		let res = reader.poll_read_frame(&waiter);
		assert!(matches!(res, Poll::Ready(Ok(None))), "{res:?}");
		let res = reader.poll_finished(&waiter);
		assert!(matches!(res, Poll::Ready(Ok(4))), "{res:?}");
	}

	/// A bounded copy finishing short of its bound reached the group's own end, which makes its
	/// siblings whole too; one finishing at its bound finished only the range it was cut to.
	#[test]
	fn a_copy_finished_short_of_its_bound_is_whole() {
		for (frames, whole) in [(2, true), (4, false)] {
			let mut producer = Info { start: 0 }.produce();
			producer.bound(Bounds { start: 0, end: Some(4) }).unwrap();
			let handle = producer.handle();
			for _ in 0..frames {
				producer
					.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"x")))
					.unwrap();
			}
			producer.finish().unwrap();
			assert_eq!(handle.state.read().charge.is_whole(), whole, "{frames} frames");
		}
	}

	/// A publisher that read every frame of a finished group still learns when the budget
	/// gives up on it, so it can abandon the stream it is still writing.
	#[test]
	fn a_fully_read_group_still_reports_its_expiry() {
		let mut producer = Info { start: 0 }.produce();
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
			.unwrap();
		let producer = producer.finish().unwrap();

		let expired = Switch::default();
		let mut group = producer.consume().with_expiry(Arc::new(expired.clone()));
		let waiter = kio::Waiter::noop();
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(
			matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))),
			"read whole"
		);
		assert!(!group.poll_expired(&waiter));

		expired.set(true);
		assert!(group.poll_expired(&waiter), "the writer abandons its stream");
		expired.set(false);
		assert!(group.poll_expired(&waiter), "and the verdict stands");
	}
	/// A captured job owns its release guard independently of the cached delivery.
	#[test]
	fn inflater_release_guard_charge_follows_its_last_job() {
		let pool = cache::Pool::unbounded();
		let mut group = compressed_group(&pool);
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		let group = group.finish().unwrap();
		let job = take_slices(&group.handle, 0);
		let retained = job.release.clone();
		group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		drop(group);
		assert_eq!(
			pool.used(),
			Flate::RELEASE_HEAP + flate::ENCODER_HEAP,
			"the job owns its guard, and the account owns its spare"
		);
		assert!(matches!(job.get(0), Err(Error::Stream(StreamError::Evicted))));
		drop(job);
		assert_eq!(
			pool.used(),
			Flate::RELEASE_HEAP + flate::ENCODER_HEAP,
			"clones share one intrinsic charge"
		);
		drop(retained);
		assert_eq!(pool.used(), 0, "the final guard also releases its account's spare");
	}
}
