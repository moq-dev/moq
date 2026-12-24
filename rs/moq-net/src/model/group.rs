//! A group is a stream of frames, split into a [Producer] and [Consumer] handle.
//!
//! A [Producer] writes an ordered stream of frames.
//! Write a whole frame ([Producer::write_frame]), a batch ([Producer::write_batch]),
//! or a frame in chunks ([Producer::create_frame]).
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
mod log;
mod prefetch;
use crate::cache;
use crate::frame::{self, Cached, FrameBuf, Payload};
use crate::{
	Timescale, stats, track,
	util::{SendBox, SendCell},
};
use bytes::Bytes;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use content::StorageBench;
pub(super) use content::{Content, Contents, Key as ContentKey};
use content::{Input, Spec};
pub(super) use log::Log;
use prefetch::Prefetch;
use std::collections::VecDeque;
use std::ops::RangeBounds;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use crate::{Error, Result, StreamError, Timestamp};

/// Maximum size of a group copy's live tail, and of one frame.
///
/// A group has no size cap: a write that takes the frames held past this sheds whole
/// frames from the copy's front until it fits, and a compressed group's inflated copy
/// sheds the same way. A reader that reaches a shed frame rides a flight, or gets
/// `Error::Stream(StreamError::Evicted)` when nothing serves one (see the module docs). A larger declared
/// frame size is [`StreamError::FrameTooLarge`] before allocating.
pub(crate) const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024; // 32 MB

/// Refuse a frame of `size` stored bytes that no copy holds, before allocating: a plain
/// frame past [`MAX_CACHE_BYTES`], or a compressed slice, whose plain size `inflated`
/// declares, past it once inflated or larger than DEFLATE ever makes that size.
fn check_size(size: u64, inflated: Option<u64>) -> Result<()> {
	let fits = match inflated {
		Some(inflated) => inflated <= MAX_CACHE_BYTES && size <= flate::bound(inflated),
		None => size <= MAX_CACHE_BYTES,
	};
	match fits {
		true => Ok(()),
		false => Err(Error::Stream(StreamError::FrameTooLarge)),
	}
}

/// About how much of a group's front a copy keeps as its warm-start head once it sheds what
/// follows, so a reader joining at frame 0 gets its first frames (a keyframe) at once while a
/// flight brings the rest: frames from 0 until they reach this, never past [`WARM_MAX`].
pub(super) const WARM: u64 = 1024 * 1024;

/// The most a warm-start head holds: a frame 0 past it gets none.
const WARM_MAX: u64 = 2 * WARM;

/// What a reflyable copy nobody reads any more keeps of its live tail once past
/// [`MAX_CACHE_BYTES`]: a reader joining later boards a flight for what it shed.
pub(super) const FLOOR: u64 = 1024 * 1024;

/// How far behind a copy's fastest reader a reader may board it, when its writer runs up to
/// `lead` ahead of that reader (its pacing window plus the largest frame it may commit past
/// it): the live tail less that lead, which may all be ahead of the reader, and room for a
/// partially occupied segment at each end. About half the tail for ingest at [`super::pace::AHEAD`]; most of
/// it for a local writer of small frames.
pub(super) fn admit(lead: u64) -> u64 {
	MAX_CACHE_BYTES.saturating_sub(lead).saturating_sub(2 * SEGMENT_HEAP)
}

/// Heap the largest segment of a group's log occupies: the most slots one shed frame frees.
pub(super) const SEGMENT_HEAP: u64 = log::Writer::<Entry>::SEGMENT_HEAP as u64;

/// What a frame's slot costs a long group.
pub(super) const ENTRY_HEAP: u64 = log::Writer::<Entry>::ENTRY_HEAP as u64;

/// Heap one cached group costs beyond its frame payloads, excluding the track-side
/// bookkeeping in [`track::CACHE_OVERHEAD`].
///
/// A group is one kio channel (allocated whether or not anything ever parks on it), the
/// `Arc<Alive>` its writer and observers share, and the `Arc<Pace>` holding its first frame's
/// slot; each segment of slots after it is charged as it is allocated.
/// Half of [`cache::ENTRY_OVERHEAD`]; see it for why this is derived rather than measured.
pub(super) const CACHE_OVERHEAD: u64 = (kio::Producer::<ChannelState>::HEAP
	// Safe storage moves the group data out of the channel, and the frame log out of the
	// `Pace`, into boxes of their own.
	+ if cfg!(feature = "unsafe") { 0 } else { size_of::<GroupState>() + size_of::<Log<Entry>>() }
	// `Alive` behind an `Arc`'s two reference counts, which it is pointer-aligned to sit
	// straight after.
	+ 2 * size_of::<usize>()
	+ size_of::<Alive>()
	// The `Pace` its writer and readers share, behind its own `Arc`.
	+ 2 * size_of::<usize>()
	+ size_of::<Pace>()) as u64;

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
	owner: kio::Mutex<Option<frame::Shared>>,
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
			owner: kio::Mutex::new(self.owner.lock().clone()),
			frame: self.frame.clone(),
			fields: self.fields.clone(),
			inflated: self.inflated,
			end: self.end,
		}
	}
}

impl Entry {
	fn release(&self) -> u64 {
		let owner = self.owner.lock().take();
		owner.map_or(0, frame::Shared::release)
	}

	/// Where the frame sits on its copy's [`Pace`] scale: its payload, metadata, and slot,
	/// as the live tail charges it, so a paced writer of tiny frames is bounded too.
	fn cost(&self) -> u64 {
		self.frame_bytes() + ENTRY_HEAP
	}

	/// Eviction budgets payload and metadata separately from log storage.
	fn frame_bytes(&self) -> u64 {
		self.frame.payload.len() as u64 + self.fields.as_ref().map_or(0, |fields| fields.heap())
	}

	/// A frame without object fields.
	fn plain(frame: Cached, inflated: u64) -> Self {
		Self {
			owner: kio::Mutex::new(None),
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

/// The frames from 0 a warm-start head would keep and what they cost: frames until they reach
/// [`WARM`], never past [`WARM_MAX`].
#[derive(Clone, Copy, Debug, Default)]
struct Prefix {
	end: usize,
	cost: u64,
	// No later frame joins it: it reached [`WARM`], or the next would pass [`WARM_MAX`].
	full: bool,
}

impl Prefix {
	/// Count frame `index`, costing `cost`, if it is the next from frame 0.
	fn push(&mut self, index: usize, cost: u64) {
		if self.full || index != self.end {
			return;
		}
		match self.cost.saturating_add(cost) {
			total if total > WARM_MAX => self.full = true,
			total => {
				self.end += 1;
				self.cost = total;
				self.full = total >= WARM;
			}
		}
	}
}

/// A copy's warm-start head through its life.
enum Warm {
	/// Counted as frames from 0 commit, so a write under pressure never walks them, until a
	/// shed past them keeps them.
	Counting(Prefix),
	/// Kept below the gap a shed left, with what its frames cost.
	Kept { entries: Box<[Entry]>, cost: u64 },
	/// Dropped (Tier 1) or released: never refilled.
	Gone,
}

impl Default for Warm {
	fn default() -> Self {
		Self::Counting(Prefix::default())
	}
}

pub(super) type ChannelState = SendCell<GroupState>;

/// A copy's committed frames, looked up with its log locked: [`GroupState::frames`].
struct Frames<'a> {
	state: &'a GroupState,
	log: log::Read<'a, Entry>,
}

impl Frames<'_> {
	/// The committed frame at `index`, while the copy holds it.
	fn get(&self, index: usize) -> Option<&Entry> {
		if let Some(entry) = self.state.warm().get(index) {
			return Some(entry);
		}
		if index < self.state.log.base() {
			return self.state.front.get(index.checked_sub(self.state.held())?);
		}
		self.log.get(index)
	}

	/// The committed frames held in `start..end`, in order and without a gap: from the first
	/// held at or past `start`, stopping where the warm head ends if it starts in it.
	fn range(&self, start: usize, end: usize) -> impl Iterator<Item = &Entry> {
		let first = match start < self.state.warm().len() {
			true => start,
			false => start.max(self.state.held()),
		};
		(first..end.min(self.state.committed())).map_while(|index| self.get(index))
	}
}

/// Shared group state. Model-visible so [`frame`] handles can observe its outcome
/// while streaming a partial frame.
#[derive(Default)]
pub(super) struct GroupState {
	content: Option<Arc<Content>>,
	// Writes completed frames, each a contiguous payload, into [`Pace::log`] from where this
	// copy started (see [`Producer::start_at`]). Its end is one past the last frame fully
	// written. Cursors read them without this state's lock. A compressed group stores DEFLATE
	// slices here.
	log: log::Writer<Entry>,
	// Frames adopted from below the log's first, up to it (see [`Handle::adopt_head`]).
	// Shedding pops them first, so they start at `offset` until the group sheds.
	front: VecDeque<Entry>,
	// The warm-start head: frames from 0 (about [`WARM`] bytes) a reflyable copy keeps when it
	// sheds the frames after them, so a reader joining at frame 0 reads them at once and boards
	// a flight where they end.
	warm: Warm,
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
	// Every payload byte this copy held, shed or not: how far the group grew past frame 0,
	// which a shed middle behind the warm head must not hide.
	written: u64,
	// The largest cost of a frame committed to the log: a writer within its pacing window may
	// still commit a frame this large past it, so a reader boards no closer to the cap.
	largest: u64,
	// Whether the live tail ever passed [`MAX_CACHE_BYTES`], so a reflyable copy nobody reads
	// any more keeps only [`FLOOR`] of it: a pool shed of its front alone never sets it.
	overflowed: bool,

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

	// How its span is checked against its neighbors' (see [`Producer::mark_received`]).
	rule: track::Rule,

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

	// The start of the latest head this copy could not take for what it holds: too large beside
	// the live tail, which only grows, or not this group's content. One from there or lower
	// holds the same frames, so [`Self::adopts`] refuses it unread.
	unfit: Option<usize>,

	// Whether an adopted head (see [`Handle::adopt_head`]) begins at the group's first
	// object, for a wire header that arrives after it.
	adopted: Option<bool>,

	// The log's frames, and how far readers got, which each one entering is measured against.
	pace: Arc<Pace>,

	// Set under this lock once a reader first holds the group, after it counts as one, so a
	// writer that reads it before the count sees the reader in one or the other: until then
	// the group is owed to the cursors that admit it (see [`Handle::poll_unowed`]). Atomic only
	// so a read guard sets it without waking every consumer.
	held: AtomicBool,

	// One count per cursor that gave this copy back unread. Independent of the group
	// channel so waiting for another hand-out never pins the copy in the cache.
	returned: OnceLock<kio::Producer<()>>,

	// The last frame index whose moq-timestamp Object ID was derived from frame 0, and that ID,
	// so each join's Largest Object resumes the derivation instead of redoing it (see
	// [`Consumer::last_object_edge`]). A frame's ID never changes once derived: frames are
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

	/// Preserve the origin of OLD even after the track forgets its drop.
	pub(super) fn failure(&self, err: &Error) -> Cause {
		match self {
			Self::Aborted(Abort::LegacyDrop) => Cause::LegacyDrop,
			_ => Cause::Failed(err.clone()),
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
	Received(Error),
	/// An untyped subscription drop ended this delivery before any stream reset.
	LegacyDrop,
	/// Anything else: the copy failed, was given up, or aged out.
	Failed(Error),
}

// What a reader of an evicted copy reads, borrowed like any other abort's error.
static EVICTED: Error = Error::Stream(StreamError::Evicted);

impl Abort {
	fn error(&self) -> &Error {
		match self {
			Self::Evicted => &EVICTED,
			Self::LegacyDrop => &Error::Stream(StreamError::Old),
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
}

/// The frames a copy of a group holds, from where it starts, which a successor copy of
/// the same group on another route adopts below where it starts.
pub(super) struct Head {
	pub(super) extent: Extent,
	// Whether it starts at the group's first object.
	first_object: bool,
	entries: Vec<Entry>,
}

/// What a [`Head`] holds, read without building one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Extent {
	start: usize,
	end: usize,
	// Whether its frames are a compressed group's stored slices.
	compressed: bool,
	// Whether its frames are a metadata copy's headers, which no payload copy adopts.
	meta: bool,
	// At most what holding it costs: payloads, fields, and their slots.
	pub(super) bytes: u64,
}

impl Extent {
	/// How many frames it holds from the group's first, or `None` when it starts later.
	pub(super) fn frames_from_first(&self) -> Option<u64> {
		(self.start == 0 && self.end > 0).then_some(self.end as u64)
	}
}

/// A copy's [`Head`], shared by every reader that could resume its group elsewhere.
///
/// Read from the copy while it holds its frames. Once it fails, its release moves them
/// here instead, so a plain consumer of the failed copy still reads the abort and pins
/// nothing, and the frames go with the last reader holding this. A loan (see
/// [`Self::lent`]) holds a head with no copy behind it.
pub(super) struct Handoff {
	state: Option<kio::ConsumerPassive<ChannelState>>,
	salvaged: Mutex<Option<Salvage>>,
}

/// A failed copy's head, billed to its pool while held; see [`cache::Track::hold`].
struct Salvage {
	head: Arc<Head>,
	bill: cache::Bill,
}

impl Handoff {
	/// The copy's head, if it holds any frames, or held them when it failed. Clones every
	/// frame of a live copy: ask [`Self::extent`] whether it is of use first.
	pub(super) fn head(&self) -> Option<Arc<Head>> {
		self.read(Arc::clone, |state| state.head().map(Arc::new))
	}

	/// What [`Self::head`] holds, in constant time.
	pub(super) fn extent(&self) -> Option<Extent> {
		self.read(|head| head.extent, GroupState::extent)
	}

	fn read<R>(
		&self,
		salvaged: impl FnOnce(&Arc<Head>) -> R,
		live: impl FnOnce(&GroupState) -> Option<R>,
	) -> Option<R> {
		// The group's lock first, in `release`'s order: under it the frames are either
		// still in the copy or already moved here, never in neither.
		let state = self.state.as_ref().map(|state| state.read());
		let salvaged = (self.salvaged.lock().unwrap_or_else(PoisonError::into_inner))
			.as_ref()
			.map(|salvage| salvaged(&salvage.head));
		salvaged.or_else(|| state.and_then(|state| live(&state)))
	}

	/// Hold `head` for a copy of its group still to arrive, which adopts it then, billed to
	/// that copy's pool and reclaimed like a failed copy's head: under capacity pressure, or
	/// once idle. `None` when the pool has no room for it.
	pub(super) fn lent(head: Arc<Head>, cache: &Arc<cache::Track>) -> Option<Arc<Self>> {
		let bill = cache.hold(head.extent.bytes)?;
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

/// What an IETF relay keeps beside a group's frames.
#[derive(Default)]
struct Relay {
	// Known before frames arrive.
	wire: Option<Wire>,
	// GROUP_FIN is a normal object on the wire, but occupies no frame ordinal.
	group_fin: Option<(u64, Arc<super::object::Fields>)>,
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
	error: kio::Mutex<Option<Error>>,
	bill: cache::Extra,
}

impl Release {
	fn new(bill: cache::Extra) -> Arc<Self> {
		bill.add(Flate::RELEASE_HEAP);
		Arc::new(Self {
			error: kio::Mutex::default(),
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
			*release.error.lock() = Some(err.clone());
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
	// Every frame builds on the first failure. A receiver watches it separately so it
	// never waits on a reader holding the decoder lock for an entire frame.
	receivers: Mutex<Result<kio::WaiterList>>,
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
			receivers: Mutex::new(Ok(kio::WaiterList::new())),
		}
	}

	fn receivers(&self) -> MutexGuard<'_, Result<kio::WaiterList>> {
		self.receivers.lock().unwrap_or_else(PoisonError::into_inner)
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
	fn get(&self, local: usize) -> Result<Payload> {
		let state = self.lock();
		if let Some(err) = &state.released {
			return Err(err.clone());
		}
		let Some(at) = local.checked_sub(state.base) else {
			return Err(Error::Stream(StreamError::Evicted));
		};
		match state.frames.get(at) {
			Some(entry) => Ok(entry.frame.payload.clone()),
			None => Err(self.receivers().as_ref().err().cloned().unwrap_or(Error::Dropped)),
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
	/// has yet to take. Returns the bytes freed.
	fn shed_taken(&self, read: u64, held: usize) -> u64 {
		let mut state = self.lock();
		let mut freed = 0;
		while state.base < held.min(state.pinned())
			&& state
				.frames
				.front()
				.is_some_and(|entry| entry.end != 0 && entry.end <= read)
		{
			freed += self.pop(&mut state);
		}
		if state.frames.is_empty() {
			state.frames = VecDeque::new();
		}
		freed
	}

	/// Whether inflating failed on the group's content, rather than its release.
	fn malformed(&self) -> bool {
		// Stopping the stream releases the copy, but no replacement can repair its content.
		self.receivers().is_err()
	}

	/// Drop the inflated copy, failing its readers with `err`, and return the bytes freed.
	fn release(&self, err: Error) -> u64 {
		let mut state = self.lock();
		let freed = self.bill.size();
		state.decoder = None;
		state.frames = VecDeque::new();
		state.bytes = 0;
		state.released = Some(err);
		self.len.store(0, Ordering::Release);
		self.bill.clear();
		freed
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
	// Where the last frame the read takes ends on the pace scale, zero while it takes none.
	taken: u64,
}

/// What a read inflated so far in this poll. One further past the inflated copy than
/// [`Self::LIMIT`] yields and goes on in the next.
#[derive(Clone, Copy, Default)]
struct InflateBudget {
	// Narrow, so a cursor keeps it in its padding: at most the limit, or one frame.
	spent: u32,
}

impl InflateBudget {
	/// What one poll inflates, unless a single frame is larger.
	const LIMIT: u64 = frame::SEGMENT as u64;

	/// Spend `cost` if it fits, or if nothing was spent yet, so every poll makes progress.
	fn spend(&mut self, cost: u64) -> bool {
		let total = cost.saturating_add(self.spent.into());
		let fits = self.spent == 0 || total <= Self::LIMIT;
		if fits {
			self.spent = total.try_into().unwrap_or(u32::MAX);
		}
		fits
	}
}

impl Inflate {
	/// One past the last frame this job inflates: at or below the frame its read wants while
	/// the inflated copy still catches up.
	fn end(&self) -> usize {
		self.from + self.slices.len()
	}

	/// Whether the inflated copy reached [`Self::end`], or why it never will.
	fn reached(&self) -> Result<()> {
		if let Some(err) = self.release.error.lock().as_ref() {
			return Err(err.clone());
		}
		let state = self.plain.lock();
		match &state.released {
			Some(err) => Err(err.clone()),
			None if state.base + state.frames.len() >= self.end() => Ok(()),
			None => Err(self.plain.receivers().as_ref().err().cloned().unwrap_or(Error::Dropped)),
		}
	}

	/// Inflate the slices, skipping any a concurrent reader already did, then read local
	/// frames back with [`Self::get`]. `meter` counts the bytes this read inflated.
	///
	/// Locks per frame, so a release waits on at most one frame's inflation. Call with no
	/// lock held, since settling the debt takes the track's.
	fn run(&self, meter: &stats::Meter) {
		let advanced = self.inflate(meter);
		// Only once inflated, so a shed of what readers took never takes a slice still wanted.
		self.pace.took(self.taken);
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
			let released = self.release.error.lock();
			if released.is_some() {
				break;
			}
			let mut state = self.plain.lock();
			if state.released.is_some() || self.plain.receivers().is_err() {
				break;
			}
			if state.base + state.frames.len() > index {
				continue;
			}
			let frame = usize::try_from(slice.inflated)
				.map_err(|_| Error::Stream(StreamError::FrameTooLarge))
				.and_then(|size| {
					let bill = &self.plain.bill;
					let decoder = state.decoder.get_or_insert_with(|| {
						bill.add_state(flate::DECODER_HEAP);
						flate::Decoder::new()
					});
					decoder.frame(&slice.frame.payload, size)
				});
			match frame {
				Ok(frame) => {
					meter.inflated(frame.len() as u64);
					let entry = Entry {
						owner: kio::Mutex::new(None),
						frame: Cached {
							payload: frame,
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
					self.plain.drop_decoder(&mut state);
					let receivers = std::mem::replace(&mut *self.plain.receivers(), Err(err));
					drop(state);
					drop(released);
					if let Ok(mut receivers) = receivers {
						receivers.wake();
					}
					break;
				}
			}
		}
		advanced
	}

	/// Inflated local frame `local`, or why it is not.
	fn get(&self, local: usize) -> Result<Payload> {
		let released = self.release.error.lock();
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
	/// A plain read of a compressed group: local frame `local` once `job` inflates it, or a
	/// later one does if `job` ends short of it.
	Inflate {
		job: Inflate,
		local: usize,
		timestamp: Timestamp,
		fields: Option<Arc<super::object::Fields>>,
	},
}

/// The IETF header state that cannot be inferred from a plain frame list.
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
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

#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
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

/// How far a write admitting frame 0 took its group's span once it committed: its start, if
/// frame 0 bound it, and its latest frame, which the group after it starts past, unless the copy
/// started mid-group and so was never checked (see [`Origin::Unchecked`]). A later frame
/// raises the span as its check passes ([`track::Spans::frame`]), so it leaves nothing here.
#[derive(Clone, Copy, Default)]
struct Reached {
	bound: Option<u64>,
	latest: Option<u64>,
}

impl Reached {
	/// A write that took a group to `latest`, which when `admitted` checked its frame 0 and,
	/// when `bound`, started it there.
	fn new(checked: Checked, bound: Option<u64>, latest: u64) -> Self {
		Self {
			bound,
			latest: (checked.admitted && checked.origin != Origin::Unchecked).then_some(latest),
		}
	}
}

/// What a frame write's check found: how the group holds its start, and whether this write
/// admitted frame 0, whose span its commit then binds and raises.
#[derive(Clone, Copy)]
struct Checked {
	origin: Origin,
	admitted: bool,
}

/// How a group's start was checked against its neighbors' (see [`track::Spans::neighbors`]), which
/// decides whether it bounds theirs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Origin {
	/// Not checked: started past frame 0, or written with no open track. A start read off a
	/// later frame is not where the group began, so it bounds nothing, and its later frames
	/// are not checked either.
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
	/// No frame may follow GROUP_FIN or reach past the track's end.
	fn admit(&self, next_index: usize) -> Result<()> {
		if self.relay.as_ref().is_some_and(|relay| relay.group_fin.is_some()) {
			return Err(Error::MalformedTrack);
		}
		match self.limit {
			Some(limit) if next_index > limit => Err(Error::Closed),
			_ => Ok(()),
		}
	}

	/// One past the last frame that was fully written. Trails `next_index` while a chunked
	/// frame is in flight, which is the frame a replacement route has to redeliver: only
	/// its opener saw the payload, and only partly. Outlives the frames' release.
	fn committed(&self) -> usize {
		self.log.end()
	}

	/// The index of the first committed frame this copy still holds: `offset`, unless its
	/// front was shed.
	fn held(&self) -> usize {
		self.log.base() - self.front.len()
	}

	/// The warm head's frames, from frame 0, while the copy keeps one.
	fn warm(&self) -> &[Entry] {
		match &self.warm {
			Warm::Kept { entries, .. } => entries,
			Warm::Counting(_) | Warm::Gone => &[],
		}
	}

	/// Whether this copy holds frame `index` as one of its warm head's, or past where its tail
	/// run starts.
	fn holds(&self, index: usize) -> bool {
		index < self.warm().len() || index >= self.held()
	}

	/// Whether every frame this copy committed from `start` is still held, for a raw read and a
	/// plain one alike: a shed front, or one past a warm head, leaves a gap a read meets as
	/// evicted.
	fn resident_from(&self, start: usize) -> bool {
		self.offset <= start
			&& self.held() <= start.max(self.warm().len())
			&& self.plain(false).is_none_or(|plain| !plain.shed_past(start))
	}

	/// Refuse a read at `index`: below where the copy started, or shed from its front. A
	/// plain read of a compressed group still finds a shed slice's frame in the inflated
	/// copy, while that holds it, and loses one the inflated copy shed, or can no longer reach
	/// (see [`Self::severed`]), even while the slice stays.
	fn check_read(&self, index: usize, raw: bool) -> Result<()> {
		if index < self.offset {
			return Err(Error::Lagged);
		}
		let plain = self.plain(raw);
		let shed = match !self.holds(index) {
			true => plain.is_none_or(|plain| !plain.holds(index)),
			false => self.severed(index, raw) || plain.is_some_and(|plain| plain.shed_past(index)),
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

	/// Whether a plain read of frame `index` builds on slices this copy shed before inflating
	/// them. A copy that never held them, starting past frame 0, lags instead, and
	/// the end of a settled group builds on none.
	fn severed(&self, index: usize, raw: bool) -> bool {
		self.offset == 0
			&& self.outcome.frames().is_none_or(|end| index < end)
			&& self.plain(raw).is_some_and(|plain| {
				let len = plain.len.load(Ordering::Acquire);
				len <= index && len < self.held()
			})
	}

	/// The inflated copy a plain read of a compressed group takes frames from.
	fn plain(&self, raw: bool) -> Option<&Plain> {
		self.flate.as_ref().filter(|_| !raw).map(|flate| &*flate.plain)
	}

	/// Lock the log to look up committed frames. Take it once for a run of them.
	fn frames(&self) -> Frames<'_> {
		Frames {
			state: self,
			log: self.pace.log.read(),
		}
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
		let frames = self.frames();
		let stamps = (0..self.committed()).map_while(move |index| Some(frames.get(index)?.frame.timestamp));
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
		let frames = self.frames();
		for index in from..=last {
			let timestamp = match frames.get(index) {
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

	/// The frame slots the tail holds beyond the log's inline one, so a group of empty
	/// frames is bounded too.
	fn slots(&self) -> u64 {
		(self.log.heap() + (self.front.capacity() + self.warm().len()) * size_of::<Entry>()) as u64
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
	/// A received compressed group inflates nothing to do it. Slices its plain copy has yet to
	/// inflate strand that copy, which can never inflate past them: it is released, decoder
	/// included, and its readers read the rest as evicted. One that inflated them already keeps
	/// going, as nothing it would decode next is gone.
	///
	/// A group a local producer is still compressing into inflates them first instead, once its
	/// plain copy started, so its plain readers carry on past them.
	fn shed_to(&mut self, end: usize) -> u64 {
		self.shed_frames(end, true)
	}

	/// [`Self::shed_to`], keeping a warm head only when `warm`.
	fn shed_frames(&mut self, end: usize, warm: bool) -> u64 {
		let end = end.min(self.committed());
		if warm && let Some(warm) = self.warm_end() {
			if end <= warm {
				return 0;
			}
			self.keep_warm(warm);
		}
		if end <= self.held() {
			return 0;
		}
		let mut released = 0;
		if let Some(flate) = &self.flate
			&& (1..end).contains(&flate.plain.len.load(Ordering::Acquire))
		{
			if flate.encoder.is_some() {
				// Inflated under the guard: the slices are gone once it is released. Settled by
				// the next write, which takes the track's lock first.
				if let Ok(job) = self.inflate(flate, end - 1, end - 1, None) {
					job.inflate(&stats::Meter::default());
				}
			} else if self.content.is_none() {
				// Copies sharing content share the inflated one, which another may still feed.
				released += flate.plain.release(Error::Stream(StreamError::Evicted));
			}
		}
		let mut freed = 0;
		while self.held() < end
			&& let Some(entry) = self.front.pop_front()
		{
			freed += self.unhold(&entry);
			released += entry.release();
		}
		// An adopted head's slots were billed by capacity, so the emptied deque frees them.
		if self.front.is_empty() && self.front.capacity() > 0 {
			freed += (self.front.capacity() * size_of::<Entry>()) as u64;
			self.front = VecDeque::new();
		}
		if self.log.base() < end {
			let before = self.log.heap();
			let evicted = self.log.evict(&self.pace.log, end);
			let (mut payload, mut fields, mut shed) = (0, 0, 0);
			for entry in evicted.iter() {
				shed = entry.end;
				freed += self.entry_bytes(entry);
				released += entry.release();
				payload += entry.frame.payload.len() as u64;
				fields += entry.fields.as_ref().map_or(0, |fields| fields.heap());
			}
			self.forget(payload, fields);
			self.pace.shed(shed);
			freed += (before - self.log.heap()) as u64;
		}
		self.charge.sub(freed);
		freed + released
	}

	/// Whether the cache sheds what this copy's readers took before cold groups, and a reader
	/// reaching a shed frame boards a flight for it: a plain group whose track has a handler
	/// that refills part of a live group. A compressed group's flight starts at frame 0, so it
	/// sheds as a group no flight serves.
	fn reflies(&self) -> bool {
		self.flate.is_none() && !self.meta && self.charge.account().is_some_and(|track| track.reflyable())
	}

	/// Whether a shed past this copy's front keeps a warm head: it reflies, holds the group
	/// from frame 0, and its ordinals stand for frames.
	fn warms(&self) -> bool {
		self.offset == 0 && !self.sparse() && self.reflies()
	}

	/// Where the warm head ends if a shed keeps one now: `None` unless it is due, the copy
	/// warming and holding its front, and frame 0 fits [`WARM_MAX`].
	fn warm_end(&self) -> Option<usize> {
		let Warm::Counting(prefix) = &self.warm else {
			return None;
		};
		if self.held() != 0 || !self.warms() {
			return None;
		}
		(prefix.end > 0).then_some(prefix.end)
	}

	/// The first frame a shed from the front may take: past the warm head it keeps.
	fn shed_start(&self) -> usize {
		self.warm_end().unwrap_or_else(|| self.held())
	}

	/// What the warm head costs, kept or due: its frames' payloads, fields, and slots.
	fn warm_bytes(&self) -> u64 {
		match &self.warm {
			Warm::Kept { cost, .. } => *cost,
			Warm::Counting(prefix) if self.warm_end().is_some() => prefix.cost,
			Warm::Counting(_) | Warm::Gone => 0,
		}
	}

	/// Move frames `0..end` from the front and the log into the warm head, ahead of a shed
	/// taking what follows them. Their bytes stay billed; only their slots move.
	fn keep_warm(&mut self, end: usize) {
		let before = self.slots();
		let mut warm = Vec::with_capacity(end);
		while self.held() < end
			&& let Some(entry) = self.front.pop_front()
		{
			warm.push(entry);
		}
		if self.front.is_empty() {
			self.front = VecDeque::new();
		}
		let base = self.log.base();
		if base < end {
			let log = self.pace.log.read();
			warm.extend((base..end).map(|index| log.get(index).expect("committed below the end").clone()));
		}
		self.warm = Warm::Kept {
			cost: warm.iter().map(Entry::cost).sum(),
			entries: warm.into_boxed_slice(),
		};
		if base < end {
			self.evict_log(end);
		}
		let after = self.slots();
		match after.checked_sub(before) {
			Some(grown) => {
				self.charge.add(grown);
			}
			None => self.charge.sub(before - after),
		}
	}

	/// Drop the warm head (Tier 1), returning the bytes it freed: a reader joining at frame 0
	/// boards a flight from there instead.
	fn drop_warm(&mut self) -> u64 {
		let warm = match std::mem::replace(&mut self.warm, Warm::Gone) {
			Warm::Kept { entries, .. } => entries,
			other => {
				self.warm = other;
				return 0;
			}
		};
		let mut released = 0;
		let mut freed = (warm.len() * size_of::<Entry>()) as u64;
		for entry in &warm {
			freed += self.unhold(entry);
			released += entry.release();
		}
		self.charge.sub(freed);
		freed + released
	}

	/// Shed whole frames from the front below frame `end`, keeping the warm head, toward
	/// `debt` and freeing at most about `cap`: a frame larger than what is left of the debt
	/// stays, and so does everything after it. Returns the bytes freed.
	fn shed_below(&mut self, end: usize, debt: u64, cap: u64) -> u64 {
		if self.outcome.error().is_some() {
			return 0;
		}
		let end = end.min(self.committed());
		let mut stop = self.shed_start();
		let mut size = 0u64;
		let frames = self.frames();
		while stop < end
			&& size < cap
			&& let Some(entry) = frames.get(stop)
		{
			// Budget for the payload even if another delivery may keep it.
			let bytes = entry.frame_bytes();
			if bytes > debt - size {
				break;
			}
			size += bytes;
			stop += 1;
		}
		drop(frames);
		self.shed_to(stop)
	}

	/// One past the last frame from the shed start that ends at or below `read` on the pace
	/// scale: what the fastest reader took.
	fn taken_end(&self, read: u64) -> usize {
		let mut end = self.shed_start();
		let frames = self.frames();
		while let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= read
		{
			end += 1;
		}
		end
	}

	/// One past the last frame from the shed start that ends a whole pacing window
	/// ([`super::pace::AHEAD`]) or more below where the writer got: frames a writer that ran
	/// past its pacing left outside its fastest reader's window.
	fn outrun_end(&self) -> usize {
		let floor = self.pace.written().saturating_sub(super::pace::AHEAD);
		let mut end = self.shed_start();
		let frames = self.frames();
		while let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= floor
		{
			end += 1;
		}
		end
	}

	/// The first of the newest committed frames that fit [`FLOOR`], what a copy nobody reads
	/// keeps of its tail run.
	fn floor_end(&self) -> usize {
		let start = self.shed_start();
		let mut end = self.committed();
		let mut kept = 0u64;
		let frames = self.frames();
		while end > start
			&& let Some(entry) = frames.get(end - 1)
		{
			kept = kept.saturating_add(entry.cost());
			if kept > FLOOR {
				break;
			}
			end -= 1;
		}
		end
	}

	/// Evict the log below `end`, returning the canonical content that lets go of.
	fn evict_log(&mut self, end: usize) -> u64 {
		let evicted = self.log.evict(&self.pace.log, end);
		evicted.iter().map(Entry::release).sum()
	}

	/// Make room for one frame, its slot included: one that needs a new segment counts the
	/// whole segment in this trim.
	fn trim_frame(&mut self, extra: u64, wanted: bool) {
		let slots = self.log.reserve() as u64;
		if slots > 0 {
			self.charge.add(slots);
		}
		self.trim(extra, wanted);
	}

	/// Shed the oldest committed frames until `extra` more bytes fit the live tail
	/// ([`MAX_CACHE_BYTES`]) with their slots, or until none is left. A lone frame is always
	/// admitted, so the tail can pass the cap by what [`check_size`] lets a frame pass it
	/// (a slice's DEFLATE overhead), plus its fields and slot, all bounded per frame.
	///
	/// Each shed frame credits the slots its eviction frees, which the log frees a segment
	/// at a time, and an adopted head frees its slots once all of it goes.
	///
	/// A reflyable copy keeps its warm head, and once past the cap with nobody reading it any
	/// more (a reader held it and every one left, `wanted` false) keeps only [`FLOOR`] of its
	/// tail run beside that head from then on: a reader arriving later boards a flight.
	fn trim(&mut self, extra: u64, wanted: bool) {
		let mut tail = self.tail().saturating_add(extra);
		let mut slots = self.slots();
		self.overflowed |= tail.saturating_add(slots) > MAX_CACHE_BYTES;
		let floor = self.overflowed
			&& self.reflies()
			&& self.held.load(Ordering::Relaxed)
			&& !wanted
			&& !self.returned.get().is_some_and(kio::Producer::wanted);
		let cap = match floor {
			true => FLOOR.saturating_add(self.warm_bytes()),
			false => MAX_CACHE_BYTES,
		};
		if tail.saturating_add(slots) <= cap {
			return;
		}
		// A head due to be kept is kept before predicting the rest, since keeping it moves its
		// frames' slots out of the log.
		if let Some(warm) = self.warm_end()
			&& warm < self.committed()
		{
			self.keep_warm(warm);
			slots = self.slots();
		}
		let mut end = self.shed_start();
		let warm = std::mem::size_of_val(self.warm());
		let frames = self.frames();
		while tail.saturating_add(slots) > cap
			&& let Some(entry) = frames.get(end)
		{
			tail -= entry.frame_bytes();
			end += 1;
			// The log evicts only past its base; frames below it are the adopted head's.
			let front = match end < self.log.base() {
				true => self.front.capacity() * size_of::<Entry>(),
				false => 0,
			};
			slots = (self.log.heap_after(end) + front + warm) as u64;
		}
		drop(frames);
		self.shed_to(end);
		// Crediting what each eviction frees predicts the slots left exactly.
		debug_assert!(
			self.slots() == slots,
			"predicted {slots} slot bytes, left {}",
			self.slots()
		);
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
		let mut end = self.shed_start();
		let mut size = 0u64;
		let frames = self.frames();
		while end < last
			&& size < cap
			&& let Some(entry) = frames.get(end)
		{
			// Budget for the payload even if another delivery may keep it.
			let bytes = entry.frame_bytes();
			if bytes > debt - size {
				break;
			}
			size += bytes;
			end += 1;
		}
		drop(frames);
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

	/// [`Self::shed`] an open group no handler refills while a reader is owed it: only what
	/// its fastest reader took, up to `read` on the pace scale, or what a writer that ran past
	/// its pacing left behind. Any other frame would be lost to that reader for good.
	fn shed_owed(&mut self, read: u64, debt: u64, cap: u64) -> u64 {
		let end = self.taken_end(read).max(self.outrun_end());
		let mut freed = self.shed_below(end.min(self.committed().saturating_sub(1)), debt, cap);
		if let Some(flate) = &self.flate
			&& self.content.is_none()
			&& freed < cap
			&& freed < debt
		{
			// Copies sharing content share the inflated frames, and their readers are not on
			// this copy's pace scale.
			freed += flate.plain.shed_taken(read, self.held());
		}
		freed
	}

	/// Shed every committed frame, an open group's newest too, keeping the timeline the
	/// frames presented. A reader of a shed frame reads it as `Error::Stream(StreamError::Evicted)`.
	///
	/// The plain copy sheds every frame too, and is released, its content shared or not, once
	/// stranded as [`Self::shed_to`] describes.
	fn shed_all(&mut self) {
		if self.outcome.error().is_some() {
			return;
		}
		let compressing = self.flate.as_ref().is_some_and(|flate| flate.encoder.is_some());
		let (held, end) = (self.held(), self.committed());
		self.drop_warm();
		self.shed_frames(end, false);
		if let Some(flate) = &self.flate {
			let stranded = !compressing && held < end && flate.plain.len.load(Ordering::Acquire) < end;
			match stranded {
				true => flate.plain.release(Error::Stream(StreamError::Evicted)),
				false => flate.plain.shed(u64::MAX, u64::MAX, false),
			};
		}
	}

	/// Shed the front frames the fastest reader took, those ending at or below `read` on the
	/// pace scale: a reader on the group loses nothing it has yet to take, though a slower one
	/// falls off as after any shed. Frames adopted from a head are off that scale, so the shed
	/// stops at them. So does a started plain copy's inflated prefix: a raw reader's progress
	/// never costs a plain one the slices it has yet to inflate.
	///
	/// The plain copy's own front goes with them: each inflated frame whose slice that reader
	/// took, by the `end` it kept. A long group's tail shed leaves inflated frames past `read`
	/// to the plain reader owed them, so the slice front does not bound this. A copy whose
	/// content other copies share leaves them: those readers' progress is not on its scale.
	///
	/// The warm head goes too once that reader took it: the session's live-edge budget bills
	/// it, so keeping it would leave the budget to shed frames readers have yet to take.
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
		if self
			.warm()
			.last()
			.is_some_and(|entry| entry.end != 0 && entry.end <= read)
		{
			self.drop_warm();
		}
		let mut end = self.held();
		let frames = self.frames();
		while end < inflated
			&& let Some(entry) = frames.get(end)
			&& entry.end != 0
			&& entry.end <= read
		{
			end += 1;
		}
		drop(frames);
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
		self.front.is_empty() && self.warm().is_empty() && self.log.base() == self.log.end()
	}

	/// Append a completed frame after charging its slot and payload, so the pacing
	/// snapshot can pin them immediately.
	fn push(&mut self, mut entry: Entry) {
		let cost = entry.cost();
		self.largest = self.largest.max(cost);
		let index = self.committed();
		if let Warm::Counting(prefix) = &mut self.warm {
			prefix.push(index, cost);
		}
		entry.end = self.pace.commit(cost);
		self.log.push(&self.pace.log, entry);
	}

	/// Store a whole frame: count its bytes, extend the timeline, and charge its slot plus,
	/// unless canonical content already owns the payload, its bytes.
	///
	/// Returns the coarse tick it stamped, like [`cache::Charge::add`].
	fn commit(&mut self, entry: Entry) -> Option<u64> {
		let size = entry.frame.payload.len() as u64;
		self.cache += size;
		self.written += size;
		self.stamp(entry.frame.timestamp);
		let slots = self.log.reserve() as u64;
		let now = self.charge.add(slots + if self.content.is_none() { size } else { 0 });
		self.push(entry);
		now
	}

	/// The recorded abort reason, or [`Error::Dropped`] if the group closed without one.
	fn abort_reason(&self) -> Error {
		self.outcome.error().cloned().unwrap_or(Error::Dropped)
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
			// The warm head's frames, then the tail run past the gap a shed left after them.
			frames: (self.warm().len() + self.next_index.saturating_sub(self.held())) as u64,
			groups: 1,
		}
	}

	/// Content in the half-open frame range that is still cached here.
	pub(super) fn content_range(&self, start: usize, end: usize) -> stats::Content {
		// What the warm head holds of the range, then the tail run, never the gap between.
		let warm = start..end.min(self.warm().len());
		let start = start.max(self.held());
		let end = end.min(self.next_index);
		let tail = start..end;

		let frames = self.frames();
		let mut bytes = warm
			.clone()
			.chain(tail.clone())
			.filter_map(|index| frames.get(index))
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
			frames: (warm.len() + tail.len()) as u64,
			groups: 0,
		}
	}

	/// The slices a plain read of a compressed group still needs inflated to reach frame
	/// `last`, within any `budget`, to inflate once the guard is released. The inflated copy sheds
	/// nothing from `first` on while it runs, so the reader gets every frame it reached.
	///
	/// [`Error::Lagged`] when the group started past frame 0: its first slice builds on
	/// frames it never held. `Error::Stream(StreamError::Evicted)` when the slices it needs were shed first.
	fn inflate(
		&self,
		flate: &Flate,
		first: usize,
		last: usize,
		mut budget: Option<&mut InflateBudget>,
	) -> Result<Inflate> {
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
			slices: (self.frames().range(from, last + 1))
				.take_while(|slice| {
					let cost = slice.inflated + size_of::<Entry>() as u64;
					budget.as_deref_mut().is_none_or(|budget| budget.spend(cost))
				})
				.cloned()
				.collect(),
			taken: 0,
		})
	}

	/// Resolve the source for the frame at `index`: a completed frame (whole) or the
	/// in-flight tail (streamed). Used by [`Consumer::poll_next_frame`].
	///
	/// A compressed group hands a plain reader each frame whole once it completes, as the
	/// slices to inflate, and a `raw` one the stored slice, streaming one still arriving.
	/// A header reader can also take the declared header of a local scratch frame on open.
	/// A frame handed out counts as taken, pacing the writer (see [`Pace`]). Those slices stop
	/// at `budget`, short of the frame while the inflated copy is further behind it.
	fn poll_frame_source(
		&self,
		index: usize,
		raw: bool,
		header_only: bool,
		budget: &mut InflateBudget,
	) -> Poll<Result<Option<Source>>> {
		self.check_read(index, raw)?;
		if index < self.held()
			&& let Some(plain) = self.plain(raw)
		{
			self.charge.refresh();
			return Poll::Ready(plain.source(index).map(Some).ok_or(Error::Stream(StreamError::Evicted)));
		}
		// Nothing committed there leaves the log unlocked, as [`Prefetch::fill`] does.
		if index < self.committed()
			&& let Some((end, (header, source))) =
				(self.frames().get(index)).map(|entry| (entry.end, entry.read(self.sized())))
		{
			// A frame read is a cache access: stamp it so expiry and the eviction
			// walk spare a group a consumer is actively draining.
			self.charge.refresh();
			let source = match self.flate.as_ref().filter(|_| !raw) {
				Some(flate) => {
					let mut job = self.inflate(flate, index, index, Some(budget))?;
					if job.end() > index {
						job.taken = end;
					}
					Source::Inflate {
						job,
						local: index,
						timestamp: header.info.timestamp,
						fields: header.fields,
					}
				}
				None => {
					self.pace.took(end);
					Source::Ready(header, source)
				}
			};
			return Poll::Ready(Ok(Some(source)));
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
	/// predecessor is [`StreamError::TimestampMismatch`].
	///
	/// On a [keyed](Producer::keyed) group, a timed frame 0 off the group's `key` is
	/// [`StreamError::TimestampMismatch`] too, since lite-07 could not carry it.
	///
	/// Frame 0 checked under an open local track (`admit`) must start at or past the span
	/// below and before the start above, and its start then bounds its neighbors'; every frame
	/// after it stays below the start above. Any other frame 0 is unchecked, including a
	/// relayed copy's first object when it starts mid-group: with no known start, that copy's
	/// frames are neither checked nor a bound.
	///
	/// `latest` is the highest frame the write carries, `timestamp`'s own for a single frame,
	/// which the start above caps. A later frame raises the group's span past it as it passes.
	fn check_frame(
		&self,
		spans: &mut track::Spans,
		admit: bool,
		key: u64,
		timestamp: Timestamp,
		latest: Timestamp,
	) -> Result<Checked> {
		if let Timeline::Timed { latest, .. } = self.timeline
			&& timestamp.value() < latest.value()
		{
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let first = self.next_index == 0 && !self.wire().is_some_and(|wire| !wire.first_object);
		if first && self.keyed && timestamp.timed().is_some_and(|start| start.value() != key) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let origin = match (first && admit, self.origin) {
			(true, _) => {
				let neighbors = spans.neighbors(key, self.rule);
				let origin = neighbors.admit(timestamp.value())?;
				neighbors.frame(latest.value())?;
				origin
			}
			(false, Origin::Unchecked) => Origin::Unchecked,
			(false, origin) => spans.frame(key, latest.value(), self.rule).map(|()| origin)?,
		};
		Ok(Checked {
			origin,
			admitted: first && admit,
		})
	}

	/// Settle how the group holds its start, returning whether frame 0 just became a bound.
	fn settle(&mut self, origin: Origin) -> bool {
		let bound = origin == Origin::Bound && self.origin != Origin::Bound;
		self.origin = origin;
		bound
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
		let input = match entry.owner.lock().clone() {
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
		*entry.owner.lock() = Some(row);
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
		self.written += written;
		let slots = match &self.partial {
			Some(_) => self.log.reserve() as u64,
			None => 0,
		};
		self.charge
			.add(slots + if self.content.is_none() { written } else { 0 })
	}

	/// Whether the frames held start at the group's first object.
	fn first_object(&self) -> bool {
		self.wire().map_or(self.offset == 0, |wire| wire.first_object)
	}

	/// What the committed frames span, for a successor copy to adopt. Sparse Object IDs
	/// refuse ordinal recovery, so they lend nothing.
	fn extent(&self) -> Option<Extent> {
		if self.is_empty() || self.sparse() {
			return None;
		}
		let (start, end) = (self.held(), self.committed());
		let payload = match self.content {
			Some(_) => 0,
			None => self.cache - self.partial.as_ref().map_or(0, |partial| partial.charged),
		};
		let fields = self.relay.as_ref().map_or(0, |relay| relay.bytes);
		Some(Extent {
			start,
			end,
			compressed: self.flate.is_some(),
			meta: self.meta,
			bytes: payload + fields + ((end - start) * size_of::<Entry>()) as u64,
		})
	}

	/// The committed frames, for a successor copy to adopt.
	fn head(&self) -> Option<Head> {
		let extent = self.extent()?;
		let entries: Vec<_> = self.frames().range(extent.start, extent.end).cloned().collect();
		debug_assert_eq!(entries.len(), extent.end - extent.start, "the tail holds every frame");
		Some(Head {
			extent,
			first_object: extent.start == self.offset && self.first_object(),
			entries,
		})
	}

	/// Whether this copy can take a head of `extent` below where it starts: one of its form
	/// that starts below it and reaches it, while it still holds every frame from there. The
	/// frames must then also fit; see [`Handle::take_head`].
	fn adopts(&self, extent: &Extent) -> bool {
		self.outcome.error().is_none()
			&& !self.sparse()
			&& extent.compressed == self.flate.is_some()
			&& extent.meta == self.meta
			// A copy that shed its front holds no run from `offset` for the head to precede.
			&& self.held() == self.offset
			&& extent.start < self.offset
			&& self.offset <= extent.end
			&& self.unfit.is_none_or(|unfit| extent.start > unfit)
	}

	/// Drop the cached frames (and any in-flight tail) and release their pool charge.
	///
	/// With `salvage`, the committed frames move to the readers that could resume the
	/// group elsewhere, if any are left, instead of being dropped.
	///
	/// The log frees its frames now, whether or not a cursor ever reads again.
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
		self.warm = Warm::Gone;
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
			relay.bytes = size_of::<Relay>() as u64
				+ relay.end_object.as_ref().map_or(0, |fields| fields.heap())
				+ relay.group_fin.as_ref().map_or(0, |(_, fields)| fields.heap());
			self.charge.add(relay.bytes);
		}
		// Billed once the group's own charge is gone, so the head only takes its place.
		if let (Some(handoff), Some(head)) = (handoff, head)
			&& let Some(track) = self.charge.account()
			&& let Some(bill) = track.hold(head.extent.bytes)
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
		// The log lives on in whatever still holds the pace, such as an inflate job.
		self.log.evict(&self.pace.log, self.log.end());
	}
}

fn modify(state: &kio::Producer<ChannelState>) -> Result<kio::Mut<'_, ChannelState>> {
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
	/// The track's timeline at ingest, which a live group's frames sample.
	timing: stats::Timing,
	/// Only the live feed contributes to the lag edge shared by the track's viewers.
	source: Feed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Feed {
	Live,
	History,
	Flight,
}

/// Where a group's writer waits for its fastest reader between frames, watched without the writer;
/// see [`Producer::poll_paced`].
#[cfg(feature = "async")]
pub(crate) struct Gate {
	handle: Handle,
	source: Feed,
	window: u64,
}

#[cfg(feature = "async")]
impl Gate {
	/// Poll until the writer may go on to its next frame.
	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.handle.poll_paced(self.source, waiter, 0, self.window)
	}

	/// How many more bytes the writer may take, as [`Producer::room`].
	pub(crate) fn room(&self) -> Option<u64> {
		self.handle.room(self.source, 0, self.window)
	}
}

/// Shared group state without permission to write frames or finish the group.
#[derive(Clone)]
// Sessions need an abortable observer while public callers use Demand.
pub(crate) struct Handle {
	// The group's frames reach its track and cache account, so the cell proves `Send`
	// once here instead of inside every session machine holding a group.
	state: kio::Producer<ChannelState>,
	info: Info,
	track: track::Info,
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
}

/// A group the track no longer caches, held without keeping it open or allocated, so a
/// track abort can still end it while its writer adds to it.
pub(super) struct Detached {
	state: kio::Weak<ChannelState>,
	info: Info,
	track: track::Info,
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
}

impl Detached {
	/// The group, while it is neither finished nor aborted.
	pub(super) fn writing(&self) -> Option<Handle> {
		let handle = Handle {
			state: self.state.upgrade()?,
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
			state: self.state.upgrade()?,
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
	// The `GroupState::pace` cursors read committed frames from and report their reads to,
	// both without the group lock.
	pace: Arc<Pace>,
	// When the group was created here, on the ambient clock; see [`Consumer::created`].
	created: crate::clock::Instant,
	// Whether this is a metadata copy, mirroring `GroupState::meta` for reads without its lock.
	meta: bool,
	// The budget a fill that delivers this copy asked under, `Duration::MAX` for none, unset for
	// the live feed's: set before the copy is published and never after, so a reader of it always
	// sees which.
	filled: OnceLock<Duration>,
}

impl Drop for Producer {
	fn drop(&mut self) {
		// The same teardown as [`Self::abort`]: a no-op once finished or aborted.
		self.handle.abandon();
	}
}

/// A group made under its track's lock and not yet handed out. Dropped there, as an early
/// return drops it, it aborts without telling the track, which never saw it and whose lock is
/// held; [`Self::publish`] hands out its [`Producer`], whose drop tells the track.
pub(super) struct Fresh(Option<Producer>);

impl Fresh {
	pub(super) fn new(producer: Producer) -> Self {
		Self(Some(producer))
	}

	/// Publish a replay whose writer shares spare pool space with other flights.
	pub(super) fn flight(self) -> Producer {
		let mut writer = self.publish();
		writer.source = Feed::Flight;
		writer
	}

	/// Hand out the producer, once the track holds the group.
	pub(super) fn publish(mut self) -> Producer {
		self.0.take().expect("held until published")
	}
}

impl std::ops::Deref for Fresh {
	type Target = Producer;

	fn deref(&self) -> &Producer {
		self.0.as_ref().expect("held until published")
	}
}

impl std::ops::DerefMut for Fresh {
	fn deref_mut(&mut self) -> &mut Producer {
		self.0.as_mut().expect("held until published")
	}
}

impl Drop for Fresh {
	fn drop(&mut self) {
		// Aborted first, so the producer's own drop finds nothing left to tell the track.
		if let Some(group) = &self.0 {
			group.handle.abort_unfinished(Error::Stream(StreamError::Cancel));
		}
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
	pub(super) fn new_meta(info: Info, track: track::Info, cache: Arc<cache::Track>) -> Self {
		Self::create(info, track, cache, true)
	}

	fn create(info: Info, track: track::Info, cache: Arc<cache::Track>, meta: bool) -> Self {
		let charge = cache.charge();
		let access = charge.access();
		let flate = (track.compressed() && !meta)
			.then(|| Box::new(Flate::new(Arc::new(Plain::new(charge.extra())), charge.extra())));
		let refly = flate.is_none() && !meta && cache.reflyable();
		let pace = Arc::new(Pace::new(cache.report(&charge, refly)));
		let group_state = GroupState {
			content: None,
			log: log::Writer::default(),
			front: VecDeque::new(),
			warm: Warm::default(),
			relay: None,
			flate,
			meta,
			partial: None,
			offset: 0,
			next_index: 0,
			limit: None,
			range_end: None,
			cache: 0,
			written: 0,
			largest: 0,
			overflowed: false,
			charge,
			timeline: Timeline::Empty,
			origin: Origin::Unchecked,
			keyed: false,
			rule: track::Rule::Strict,
			outcome: Outcome::Open,
			handoff: Mutex::new(Weak::new()),
			wrote: false,
			unfit: None,
			adopted: None,
			pace: pace.clone(),
			held: AtomicBool::new(false),
			returned: OnceLock::new(),
			#[cfg(feature = "async")]
			timed_last: Mutex::new(None),
		};
		let state = kio::Producer::new(SendCell::new(group_state));
		let alive = Arc::new(Alive {
			fall: AtomicU8::new(Fall::Live as u8),
			checked: AtomicBool::new(false),
			started: AtomicBool::new(false),
			access,
			pace,
			created: super::clock::now(),
			meta,
			filled: OnceLock::new(),
		});
		Self {
			handle: Handle {
				info,
				state,
				track,
				cache,
				alive,
			},
			stats: stats::Meter::default(),
			timing: stats::Timing::default(),
			source: Feed::History,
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

	/// Check this group's span as one a session receives, before its first frame.
	///
	/// TEMPORARY MIGRATION, delete in 0.23; see [`track::Rule::Received`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn mark_received(&self) {
		if let Ok(mut state) = modify(&self.handle.state) {
			state.rule = track::Rule::Received;
		}
	}

	/// Attach an ingress payload meter, counting this as one group once its first frame is
	/// written. Called by a tagged [`track::Producer`] when it creates the group.
	pub(super) fn with_meter(mut self, meter: stats::Meter) -> Self {
		self.stats = meter.with_group();
		self
	}

	/// Mark this copy, not yet published, as one a fill delivers; see [`Consumer::filled`].
	pub(super) fn mark_filled(&self, budget: Duration) {
		let _ = self.handle.alive.filled.set(budget);
	}

	/// Sample the track's ingress `timing` with this group's frames: only a live group
	/// does, since a fetched one arrives behind the track's clock by design.
	pub(super) fn live(&mut self, timing: stats::Timing) {
		self.source = Feed::Live;
		self.timing = timing;
	}

	/// A recovery shares the feed's cache but its frames are history.
	#[cfg(feature = "async")]
	pub(crate) fn historical(&mut self) {
		self.source = Feed::History;
		self.timing = stats::Timing::default();
	}

	/// The parent track's timescale, or `None` when it declared no timeline.
	pub fn timescale(&self) -> Option<Timescale> {
		self.handle.track.timescale
	}

	/// Whether the parent track compresses and this is no metadata copy, so a received frame
	/// arrives as a stored slice with its inflated size ([`frame::Header::inflated`]).
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.handle.compressed()
	}

	/// The track to check this group's start against, while frame 0 may still be unwritten.
	///
	/// The caller holds its lock until the frame is recorded, so whether the cache still holds
	/// the group is settled with its span (locks are ordered track, spans, then group). Only a
	/// group not yet checked pays for it, once.
	fn first_frame_track(&self) -> Option<kio::Producer<track::TrackState>> {
		if self.handle.alive.checked.load(Ordering::Relaxed) {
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
		state.evict_log(index);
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
	/// is [`StreamError::TimestampMismatch`]. So is one below the previous frame's timestamp: a
	/// group's timestamps never decrease, so a stream with B-frames stamps decode time and
	/// carries presentation time in its payload. So is one at or past the start of a group above
	/// this one on its track, since a lower group's frames come before a higher group's. The
	/// frame's [`frame::Frame::created`] is replaced with when it enters this group, so a frame
	/// copied from another group is restamped.
	pub fn write_frame(&mut self, frame: frame::Frame) -> Result<()> {
		// A metadata copy holds no payload, so nothing writes one into it.
		if self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		self.write_stored(frame.timestamp, Stored::Payload(frame.payload))
	}

	/// Write the next frame's timestamp and exact plain byte length into a metadata copy.
	/// A payload group refuses this with [`StreamError::NotSupported`].
	pub fn write_header(&mut self, header: frame::Info) -> Result<()> {
		if header.size > MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}
		self.write_object_header(header.into())
	}

	/// Keep a received header's object fields for a relay to forward.
	pub(crate) fn write_object_header(&mut self, header: frame::Header) -> Result<()> {
		if !self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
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
		if declared.is_none() {
			self.stats.opened(&self.timing, self.handle.info.start, timestamp);
		}
		if payload.len() as u64 > MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}

		let _hold = kio::hold();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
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
		let checked = state.check_frame(
			&mut spans,
			track.is_some(),
			self.handle.info.start,
			timestamp,
			timestamp,
		)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let inflated = declared.unwrap_or(payload.len() as u64);
		let payload = match &mut state.flate {
			Some(flate) => flate.deflate(&payload),
			None => payload,
		};
		let size = payload.len() as u64;
		let metadata_bytes = fields.as_ref().map_or(0, |fields| fields.heap());
		state.trim_frame(size.saturating_add(metadata_bytes), self.handle.state.wanted());
		let inflated = if state.sized() { inflated } else { 0 };
		let created = super::clock::now();
		let frame = Cached {
			timestamp,
			payload: payload.into(),
			created,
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
			return Err(self.abort_conflict(state, (spans, track), err));
		}
		if declared.is_none() {
			self.stats.accepted(&self.timing, self.handle.info.start, timestamp);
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
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		self.advance_largest(&state);
		drop(state);
		let reached = Reached::new(checked, bound.then_some(timestamp.value()), timestamp.value());
		self.handle.frame_started(track, spans, reached, first);

		// With the group lock released (lock order is track then group), settle
		// eviction debt if enough has been written since the track last paid.
		self.handle.cache.settle(now);
		// An untimed frame presents nothing, so it can expire no read.
		if let Some(timestamp) = timestamp.timed() {
			self.handle.cache.wakes().presented(timestamp);
		}

		// Ingress payload: one whole frame written. A header alone delivers no frame.
		if declared.is_none() {
			self.produced(timestamp, size);
			self.stats.frames(1);
			self.stats
				.completed(&self.timing, self.handle.info.start, timestamp, size, created);
		}
		Ok(())
	}

	/// Write complete frames in order under one group lock.
	///
	/// As in [`Self::write_frame`], timestamps are converted to the track scale and each
	/// stored frame gets a fresh [`created`](frame::Frame::created) instant.
	/// The whole slice is validated before publishing any frame. A conflict with another
	/// copy fails the group. An empty slice only checks that the group can be written.
	/// A batch larger than the cache can evict its own first frames.
	pub fn write_batch(&mut self, frames: &[frame::Frame]) -> Result<()> {
		self.write_many(frames, |frames| frames.iter().cloned(), Vec::new())
	}

	/// Write a whole batch of frames at once, draining `frames`.
	///
	/// One lock covers the batch, so an ingest with several frames in hand pays the
	/// group mutex and the track's eviction settle once rather than per frame. Build
	/// the batch with [`frame::Buffer::push`].
	///
	/// The batch is validated before anything is written, so a rejected frame leaves
	/// both the group and the buffer exactly as they were, ready to retry or redirect,
	/// unless it fails the group: held differently by another copy.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn write_frames<const N: usize>(&mut self, frames: &mut frame::Buffer<N>) -> Result<()> {
		self.write_many(frames, frame::Buffer::drain, arrayvec::ArrayVec::<Entry, N>::new())
	}

	// Borrow for validation, then take ownership for commit. A fixed buffer can move
	// its payloads and stage shared entries on the stack.
	fn write_many<B: AsRef<[frame::Frame]>, I: Iterator<Item = frame::Frame>>(
		&mut self,
		batch: B,
		take: impl FnOnce(B) -> I,
		mut prepared: impl Extend<Entry> + IntoIterator<Item = Entry>,
	) -> Result<()> {
		if self.handle.alive.meta {
			return Err(Error::Stream(StreamError::NotSupported));
		}
		let frames = batch.as_ref();
		let start = self.handle.info.start;
		let mut prev: Option<Timestamp> = None;
		for frame in frames {
			let timestamp = self.handle.track.rescale_in(frame.timestamp, start)?;
			self.stats.opened(&self.timing, start, timestamp);
			if prev.is_some_and(|prev| timestamp.value() < prev.value()) {
				return Err(Error::Stream(StreamError::TimestampMismatch));
			}
			prev = Some(timestamp);
			if frame.payload.len() as u64 > MAX_CACHE_BYTES {
				return Err(Error::Stream(StreamError::FrameTooLarge));
			}
		}

		let count = frames.len();
		let _hold = kio::hold();
		let producer = frames.first().and_then(|_| self.first_frame_track());
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
		let mut state = modify(&self.handle.state)?;
		if state.outcome.frames().is_some() {
			return Err(Error::Closed);
		}
		let Some(first) = frames.first() else {
			return Ok(());
		};
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let next_index = state
			.next_index
			.checked_add(count)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		state.admit(next_index)?;
		let last = prev.expect("nonempty batch validated above");
		let first_time = self.handle.track.rescale_in(first.timestamp, start)?;
		let checked = state.check_frame(&mut spans, track.is_some(), start, first_time, last)?;

		let wanted = self.handle.state.wanted();
		let mut stored = 0;
		let mut now = None;
		let mut commit = |state: &mut GroupState, entry: Entry| {
			let size = entry.frame.payload.len() as u64;
			let timestamp = entry.frame.timestamp;
			let created = entry.frame.created;
			self.stats.accepted(&self.timing, start, timestamp);
			let index = state.next_index as u64;
			state.relayed(index, index, start, timestamp, self.handle.track.timescale.is_some());
			// Make room first: a lone DEFLATE slice may exceed the plain frame cap.
			state.trim_frame(size, wanted);
			now = state.commit(entry);
			state.next_index += 1;
			stored += size;
			self.stats.completed(&self.timing, start, timestamp, size, created);
		};
		// Only shared content can still refuse a frame. Check every such entry before
		// publishing the first. Other groups store even compressed frames as they go.
		for (offset, frame) in take(batch).enumerate() {
			let timestamp = self
				.handle
				.track
				.rescale_in(frame.timestamp, start)
				.expect("timestamp scale checked above");
			let (payload, inflated) = match &mut state.flate {
				Some(flate) => (flate.deflate(&frame.payload), frame.payload.len() as u64),
				None => (frame.payload, 0),
			};
			let mut entry = Entry::plain(
				Cached {
					timestamp,
					payload: payload.into(),
					created: super::clock::now(),
				},
				inflated,
			);
			if state.content.is_none() {
				commit(&mut state, entry);
				continue;
			}
			if let Err(err) = state.canonicalize(state.next_index + offset, &mut entry) {
				return Err(self.abort_conflict(state, (spans, track), err));
			}
			prepared.extend([entry]);
		}
		for entry in prepared {
			commit(&mut state, entry);
		}
		debug_assert_eq!(state.next_index, next_index);
		state.wrote = true;
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		self.advance_largest(&state);
		let start = match state.timeline {
			Timeline::Timed { start, .. } => start.value(),
			Timeline::Empty | Timeline::Untimed => self.handle.info.start,
		};
		drop(state);
		let reached = Reached::new(checked, bound.then_some(start), last.value());
		self.handle.frame_started(track, spans, reached, first);
		self.handle.cache.settle(now);
		if let Some(latest) = prev.and_then(Timestamp::timed) {
			self.handle.cache.wakes().presented(latest);
		}
		self.stats.frames(count as u64);
		if self.source == Feed::Live {
			self.handle
				.cache
				.produced
				.record(self.handle.info.start, first_time, last, stored);
		}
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
	/// aborts the group with the error: [`StreamError::FrameTooLarge`] if the declared size
	/// exceeds 32 MiB, what a copy holds (refused before allocating),
	/// [`StreamError::TimestampMismatch`] if the timestamp can't be converted, falls below the
	/// previous frame's, or reaches the start of a group above this one, or [`Error::Closed`]
	/// once the group finished.
	///
	/// The declared size is allocated up front while the frames in flight through the
	/// origin handle fit its budget, and grows with the bytes written past that, so a
	/// peer's declaration cannot commit memory it never sends.
	pub fn create_frame(self, frame: frame::Info) -> Result<frame::Producer> {
		self.create_object(frame.into())
	}

	/// [`Self::create_frame`] with the moq-transport object fields a relay forwards.
	pub(crate) fn create_object(mut self, frame: frame::Header) -> Result<frame::Producer> {
		let scratch = self.handle.track.compressed() && frame.inflated.is_none();
		// A metadata copy holds no payload, so nothing streams one into it.
		let opened = match self.handle.alive.meta {
			true => Err(Error::Stream(StreamError::NotSupported)),
			false => self.open_frame(frame),
		};
		let (info, buf, admission) = match opened {
			Ok(opened) => opened,
			Err(err) => {
				let _ = self.handle.abort(err.clone());
				return Err(err);
			}
		};
		Ok(frame::Producer::new(self, buf, info, admission, scratch))
	}

	/// More bytes of a frame whose first chunk already recorded its timestamp.
	pub(super) fn chunk(&self, bytes: u64) {
		self.stats.bytes(bytes);
		if self.source == Feed::Live && self.timescale().is_some() {
			self.handle.cache.produced.chunk(bytes);
		}
	}

	/// Stored payload, in the track's scale. A batch commits in timestamp order.
	pub(super) fn produced(&self, timestamp: Timestamp, bytes: u64) {
		self.stats.bytes(bytes);
		if self.source == Feed::Live {
			self.handle
				.cache
				.produced
				.record(self.handle.info.start, timestamp, timestamp, bytes);
		}
	}

	/// Open `buf` as the in-flight frame, returning its header in the track's timescale.
	///
	/// Its bytes are charged to the cache as they are written, not here: the declared
	/// size is only a promise until they arrive.
	fn open_frame(&mut self, header: frame::Header) -> Result<(frame::Info, FrameBuf, Option<frame::Admission>)> {
		let frame = header.info;
		let timestamp = self.handle.track.rescale_in(frame.timestamp, self.handle.info.start)?;
		self.stats.opened(&self.timing, self.handle.info.start, timestamp);
		check_size(frame.size, header.inflated)?;
		// Only a compressed group takes a stored slice, and every frame a local producer
		// streams into one is plain until it commits.
		if header.inflated.is_some() && !self.handle.track.compressed() {
			return Err(Error::ProtocolViolation);
		}
		let scratch = self.handle.track.compressed() && header.inflated.is_none();

		let _hold = kio::hold();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| (producer, producer.read()));
		let mut spans = self.handle.cache.spans();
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
		let checked = state.check_frame(
			&mut spans,
			track.is_some(),
			self.handle.info.start,
			timestamp,
			timestamp,
		)?;
		// Only one frame is ever in flight, so the declared size is the most the cache
		// can grow by before the next check.
		let metadata_bytes = header.fields.as_ref().map_or(0, |fields| fields.heap());
		state.trim_frame(frame.size.saturating_add(metadata_bytes), self.handle.state.wanted());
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
		self.stats.accepted(&self.timing, self.handle.info.start, timestamp);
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
		let bound = state.settle(checked.origin);
		self.handle.alive.checked.store(true, Ordering::Relaxed);
		let first = self.handle.mark_started();
		drop(state);
		let reached = Reached::new(checked, bound.then_some(timestamp.value()), timestamp.value());
		self.handle.frame_started(track, spans, reached, first);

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
		let scratch = partial.as_ref().is_some_and(|partial| partial.scratch);
		if scratch {
			let flate = state.flate.as_mut().expect("scratch only opens on a compressed group");
			inflated = frame.payload.len() as u64;
			frame.payload = flate.deflate(&frame.payload.contiguous(0)).into();
			let size = frame.payload.len() as u64;
			// Admitted at its declared plain size, which the slice rarely passes.
			state.trim(size, self.handle.state.wanted());
			state.cache += size;
			state.written += size;
			let charged = if state.content.is_none() { size } else { 0 };
			now = state.charge.add(charged);
		} else if let Some(size) = partial.as_ref().and_then(|partial| partial.inflated) {
			// Declared when it opened.
			inflated = size;
		}
		// Stamped once readable, so a slow DEFLATE above counts against its lateness.
		frame.created = super::clock::now();
		let arrived = (frame.timestamp, frame.payload.len() as u64, frame.created);
		let owner = partial
			.as_ref()
			.filter(|partial| !partial.scratch && state.content.is_some())
			.map(|partial| partial.buf.shared());
		let owned = owner.is_some();
		let fields = partial.and_then(|partial| partial.fields);
		let mut entry = Entry {
			owner: kio::Mutex::new(owner),
			frame,
			fields,
			inflated,
			end: 0,
		};
		if !owned
			&& state.content.is_some()
			&& let Err(err) = state.canonicalize(state.next_index - 1, &mut entry)
		{
			return Err(self.abort_conflict(state, (), err));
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
		let (timestamp, bytes, created) = arrived;
		// Empty frames have no first chunk to publish their timestamp.
		if scratch || bytes == 0 {
			self.produced(timestamp, bytes);
		}
		self.stats
			.completed(&self.timing, self.handle.info.start, timestamp, bytes, created);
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
		self.handle.abandon();
	}

	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(super) fn frame_abort_received(&mut self, err: Error) {
		let _ = self.handle.abort_received(err);
	}

	/// End the group whole at `end`, the exclusive end of its presentation in its track's
	/// timescale, returning the [`Finished`] group: no more frames can be written, but it can
	/// still be read or aborted.
	///
	/// Once superseded, the group ages in media time from `end` (see
	/// [`crate::track::Info::max_age`]). Its span, from its start to `end`, holds no other group's
	/// start, so no successor may start before `end`. An `end` below the group's start, below
	/// any of its frames' timestamps, or past the start of a group above it on its track is
	/// [`StreamError::TimestampMismatch`], which aborts the group; one equal to either of the
	/// first two is a group that presents no further. Fails with the abort error if the group
	/// was already aborted.
	///
	/// Pass the end as soon as it is known: `start + 1` on an untimed track, or the next group's start
	/// when timestamps follow a fixed cadence. Otherwise hold the group until the next append and pass
	/// that group's start, so no gap is left to report skipped. A track's last group ends at its
	/// [`latest`](Self::latest) timestamp. An earlier group may close there too, but its content then
	/// counts as over at once: a later time seek passes it by, and it ages from that timestamp.
	pub fn finish_at(self, end: u64) -> Result<Finished> {
		// Held from the check through the end, so no group starts inside the span meanwhile.
		let _hold = kio::hold();
		let cache = self.handle.cache.clone();
		let producer = self.first_frame_track();
		let track = producer.as_ref().map(|producer| producer.read());
		let spans = cache.spans();
		let cached = track.is_some_and(|track| track.caches(&self.handle));
		let bind = match self.handle.check_end_under(&spans, end) {
			Ok(origin) => cached && origin == Origin::Bound,
			Err(err) => {
				// An abort may reach the track, which no spans guard may wait on.
				drop(spans);
				let _ = self.handle.abort(err.clone());
				return Err(err);
			}
		};
		let changed = (self.handle.cache.clone(), self.start);
		let result = self.end(Some((end, spans, bind)));
		if result.is_ok() {
			changed.0.record_change(changed.1);
		}
		result
	}

	/// End the group without saying where it ends, returning the [`Finished`] group: every
	/// frame written still reaches its readers, but they can't tell the group is whole, since
	/// only [`Self::finish_at`] declares the end a media reader checks against.
	/// What a producer that doesn't know its group's end calls, and how a relay ends a
	/// group that expired or arrived partial. Fails with the abort error if the group was
	/// already aborted.
	#[deprecated(
		note = "use finish_at with the end: start + 1 if untimed, else the next group's start, or latest() for the last group"
	)]
	pub fn finish(self) -> Result<Finished> {
		self.end(None)
	}

	/// End the group at `end`, raising its span to it under the `spans` guard that checked it.
	fn end(self, declared: Option<(u64, MutexGuard<'_, track::Spans>, bool)>) -> Result<Finished> {
		let end = declared.as_ref().map(|(end, ..)| *end);
		let mut state = modify(&self.handle.state)?;
		debug_assert!(state.partial.is_none(), "a frame is already open");
		let fin = state.next_index;
		state.outcome = Outcome::Finished(fin, end);
		// No frame follows to compress.
		let original_fin = state.range_end.is_none().then_some(fin);
		// Finished short of its transport bound, a bounded copy reached the group's own end too.
		let whole = state.range_end.is_none_or(|bound| fin < bound);
		state.pace.flush_window();
		state.charge.finish(whole);
		if let Some(content) = &state.content {
			content.siblings.update(&state.charge);
		}
		if let Some(flate) = &mut state.flate {
			flate.finish(original_fin);
		}
		let first = self.handle.mark_started();
		drop(state);
		if let Some((end, mut spans, bind)) = declared {
			if bind {
				spans.bind(self.start, self.start);
			}
			spans.finish(self.start, end);
		}
		// An empty group counts as content once it ends.
		if first {
			self.handle.reveal_started();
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
	/// Dropping the writer unfinished does the same. A reader still owed it asks the track's
	/// [`track::Requests`] for it again, or reads it as not found once no handler is left to
	/// serve it. Use [`Self::skip`] for a group that will never exist.
	#[deprecated(note = "drop the writer instead, which does the same")]
	pub fn abort(self) {
		self.handle.abandon();
	}

	/// Give up the group for good: it will never be produced. Its readers end with
	/// [`StreamError::Skip`], its cached frames are freed, and the track records its start
	/// skipped, as [`track::Requests::skip_groups`] does: creating it again is refused with
	/// [`Error::Skipped`], and a relay serving the track forwards the skip. Admission is bounded:
	/// a fresh skip is protected through the publisher's original finite [`crate::track::Info::max_age`],
	/// then up to 1,024 retired skip runs are retained. Once both indexes forget it, an old group
	/// may be admitted again, so keep a sufficiently long history handler authoritative for
	/// retired read verdicts and preserve skipped keys across replay. A no-op once the copy already
	/// ended, such as by eviction, as in JS.
	pub fn skip(self) {
		if self.handle.abort_unfinished(Error::Stream(StreamError::Skip))
			&& let Some(track) = self.handle.cache.track()
		{
			track::TrackState::skip_group(&track, self.start);
		}
	}

	/// Fail the group with a frame that another copy of it holds differently, and tell the
	/// track once `track`, any track lock frame 0's check reads it under, is released. A
	/// compressed group already took the frame into its history, which no reader gets.
	fn abort_conflict<T>(&self, state: kio::Mut<'_, ChannelState>, track: T, err: Error) -> Error {
		self.handle.commit_abort(state, err.clone());
		drop(track);
		self.handle.abandoned();
		err
	}

	/// Resolves once a reader holds the group and the next frame, described by `frame`, fits
	/// within 2 MiB past the end of the last frame its fastest reader took, so a local writer
	/// buffers little that nobody has read.
	///
	/// Ready once the group is closed, so the next write surfaces why. A reader that took
	/// every committed frame is waiting on the writer, so it never holds the writer back, even
	/// for a frame larger than the window, and one whose next frame was shed has fallen off
	/// the group and is not waited on. Writing without waiting never fails: the group sheds
	/// its front instead.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_ready(&self, waiter: &kio::Waiter, frame: &frame::Info) -> Poll<()> {
		ready!(self.poll_paced(waiter, frame.size, super::pace::LOCAL));
		// A closed group reports `Closed`, which is ready too.
		self.handle.state.poll_wanted_changed(waiter, false).map(|_| ())
	}

	/// Poll until the writer may take more from upstream, `partial` bytes into a frame
	/// it has not committed: until it is at most `window` bytes past the end of the last
	/// frame its fastest reader took. Ingest passes its stream's receive credit (see
	/// [`super::pace::window`]); a local writer passes [`super::pace::LOCAL`].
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
		self.handle.poll_paced(self.source, waiter, partial, window)
	}

	/// Whether a frame costing `size` fits the live tail beside every byte the fastest reader has
	/// yet to take, so a paced writer may still admit it without shedding any of those. Never for
	/// a flight once the pool has no room for it.
	#[cfg(feature = "async")]
	pub(crate) fn fits(&self, size: u64) -> bool {
		let tail = self.handle.flight_window(self.source, admit(0));
		!self.handle.alive.pace.ahead(size, tail)
	}

	/// The pace gate at the frame boundary after what is written now, which outlives this writer
	/// moving on to its next frame.
	#[cfg(feature = "async")]
	pub(crate) fn gate(&self, window: u64) -> Gate {
		Gate {
			handle: self.handle.clone(),
			source: self.source,
			window,
		}
	}

	/// How many more bytes the writer, `partial` bytes into a frame it has not committed, may
	/// take before [`Self::poll_paced`] holds it at `window`, or `None` once nothing would;
	/// see [`super::pace::Pace::room`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn room(&self, partial: u64, window: u64) -> Option<u64> {
		self.handle.room(self.source, partial, window)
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
	#[cfg(test)]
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
	/// Check a GROUP_END even while an in-flight frame owns the writer.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn check_end(&self, end: u64) -> Result<()> {
		self.check_end_under(&self.cache.spans(), end).map(|_| ())
	}

	// A whole empty group has no frame 0 to admit its start. A partial copy still bounds
	// its end against the next start, but never binds a start of its own.
	fn check_end_under(&self, spans: &track::Spans, end: u64) -> Result<Origin> {
		let state = self.state.read();
		let highest = match state.timeline {
			Timeline::Timed { latest, .. } => latest.value(),
			Timeline::Empty | Timeline::Untimed => 0,
		};
		if end < self.start.max(highest) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		let neighbors = spans.neighbors(self.start, state.rule);
		neighbors.end(end)?;
		if state.next_index == 0 && state.range_end != Some(0) && state.wire().is_none_or(|wire| wire.first_object) {
			return neighbors.admit(self.start);
		}
		Ok(Origin::Unchecked)
	}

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

	/// Keep GROUP_FIN for replay through a relay, independently of a following status object.
	#[cfg(feature = "async")]
	pub(crate) fn set_group_fin(&self, end: u64, fields: super::object::Fields) -> Result<()> {
		let mut state = modify(&self.state)?;
		if state.relay.as_ref().is_some_and(|relay| relay.group_fin.is_some()) {
			return Err(Error::MalformedTrack);
		}
		let bytes = fields.heap();
		state.charge.add(bytes);
		let relay = state.relay();
		relay.bytes += bytes;
		relay.group_fin = Some((end, Arc::new(fields)));
		Ok(())
	}

	#[cfg(feature = "async")]
	pub(crate) fn group_fin(&self) -> Option<u64> {
		self.state
			.read()
			.relay
			.as_ref()?
			.group_fin
			.as_ref()
			.map(|(end, _)| *end)
	}

	#[cfg(feature = "async")]
	pub(crate) fn set_end_object(&self, fields: super::object::Fields) -> Result<()> {
		let mut state = modify(&self.state)?;
		if state.outcome.frames().is_some() || state.relay.as_ref().is_some_and(|relay| relay.end_object.is_some()) {
			return Err(Error::MalformedTrack);
		}
		// Terminal metadata is bounded like a frame's fields and ends the group, so it sheds
		// nothing: trimming for it could evict a last frame no reader has taken yet.
		let bytes = fields.heap();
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
	/// than [`admit`] behind the end of the last frame its fastest reader took, so the
	/// front shedding as the writer runs a whole window ahead, plus a frame as large as any
	/// it committed, still leaves it in place.
	pub(super) fn admits(&self, reader: &Consumer) -> bool {
		let index = reader.cursor.index;
		let state = self.state.read();
		// Frames adopted below the log sit off this copy's pace scale.
		if state.outcome.error().is_some() || index < state.log.base() {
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
		let start = match state.frames().get(index) {
			Some(entry) => entry.end - entry.cost(),
			None if index == state.committed() => state.pace.written(),
			None => return false,
		};
		let lead = state.pace.window().saturating_add(state.largest);
		state.pace.read().saturating_sub(start) <= admit(lead)
	}

	/// One past the last frame this copy committed: how far its writer got.
	pub(super) fn committed(&self) -> usize {
		self.state.read().committed()
	}

	/// Watch the live edge inside an open group, where commits do not wake the track.
	pub(super) fn watch_committed(&self, waiter: &kio::Waiter) -> usize {
		let mut committed = 0;
		let _ = self.state.poll_ref(waiter, |state| {
			committed = state.committed();
			Poll::<()>::Pending
		});
		committed
	}

	/// Whether a fill delivers this copy, rather than the live feed.
	pub(super) fn is_filled(&self) -> bool {
		self.alive.filled.get().is_some()
	}

	/// The frames this copy committed, from the first it was written from, watching for the next
	/// commit or its end as [`Self::watch_committed`] does.
	pub(super) fn watch_held(&self, waiter: &kio::Waiter) -> std::ops::Range<u64> {
		let mut held = 0..0;
		let _ = self.state.poll_ref(waiter, |state| {
			held = state.offset as u64..state.committed() as u64;
			Poll::<()>::Pending
		});
		held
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

	/// Give the copy up as this side's transport evicted its stream: its frames are freed, as
	/// the pool's eviction frees them, and its readers read `Error::Stream(StreamError::Evicted)`.
	/// A reader of the track yet to take it asks for it again; see
	/// [`track::TrackState::evict_received`].
	#[cfg(feature = "async")]
	pub(crate) fn evict_received(&self) {
		let cached =
			(self.cache.track()).is_some_and(|track| track::TrackState::evict_received(&track, self.start, self));
		if !cached {
			let _ = self.close_aborted(Abort::Evicted);
		}
	}

	/// Abort the group with the error its stream was reset with, as [`Abort::Received`]. A
	/// reset with [`StreamError::Skip`] is the publisher's word that the group will never
	/// exist, so the track records it skipped, as [`Producer::skip`] does.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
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

	/// [`Self::abort_unfinished`] with [`StreamError::Cancel`], telling the track if it gave the
	/// copy up. Takes the track lock, so never from a path that holds it: a group made under
	/// it is a [`Fresh`] until handed out.
	fn abandon(&self) {
		if self.abort_unfinished(Error::Stream(StreamError::Cancel)) {
			self.abandoned();
		}
	}

	/// Tell the track this copy was given up for now, so it reclaims the slot at once: a
	/// reader owed it misses it now rather than once a scan reclaims it. Takes the track lock,
	/// so never from a path that holds it.
	fn abandoned(&self) {
		if let Some(track) = self.cache.track() {
			track::TrackState::abandon_group(&track, self.start);
		}
	}

	/// Abort the group with `err` unless it already holds every frame: the publisher gave
	/// up a group still arriving, while one that finished here stays whole.
	// Sessions cancel an unfinished FETCH while its writer belongs to its data stream.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_open(&self, err: Error) {
		self.abort_unfinished(err);
	}

	/// Abort the copy unless it already ended, returning whether it did.
	pub(super) fn abort_unfinished(&self, abort: impl Into<Abort>) -> bool {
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
			// The warm head's frames, then the tail run past the gap a shed left after them.
			let frames = state.frames();
			let held: Vec<(usize, Entry)> = (0..state.warm().len())
				.chain(state.held()..state.committed())
				.filter_map(|index| Some((index, frames.get(index)?.clone())))
				.collect();
			drop(frames);
			for (index, entry) in held {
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
					.frames()
					.get(index)
					.expect("entry remains under the group guard")
					.owner
					.lock() = Some(shared);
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
	/// what a new reader starts from. When its writer paces, as a session's ingest does, never
	/// what its fastest reader, or one still to pick it up, has yet to take: nothing brings
	/// that back, and pacing bounds it.
	pub(super) fn shed_growing(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which this reads through the state.
		let owed = self.alive.pace.paces() && self.owed();
		match self.state.write() {
			Ok(mut state) if state.outcome.frames().is_none() => match owed {
				true => state.shed_owed(self.alive.pace.read(), debt, cap),
				false => state.shed(debt, cap),
			},
			_ => 0,
		}
	}

	/// Shed like [`Self::shed`] a flight, but of a compressed group never what its fastest rider
	/// has yet to take: one that loses a slice before inflating it replays the group from frame
	/// 0, and pacing bounds what it leaves.
	pub(super) fn shed_flight(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which this reads through the state.
		let owed = self.track.compressed() && self.alive.pace.paces() && self.owed();
		match self.state.write() {
			Ok(mut state) if owed => state.shed_owed(self.alive.pace.read(), debt, cap),
			Ok(mut state) => state.shed(debt, cap),
			Err(_) => 0,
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

	/// Whether the cache sheds this copy by tier: a plain group whose track refills part of a
	/// live group, so what its readers took goes before cold groups, and a reader reaching a
	/// shed frame boards a flight.
	pub(super) fn reflies(&self) -> bool {
		self.state.read().reflies()
	}

	/// Shed what every reader of this copy took (Tier 3), keeping its warm head, toward `debt`
	/// and freeing at most about `cap`; returns the bytes freed. With no reader left, one that
	/// held it once and left, or one no reader is owed, keeps only [`FLOOR`] of its tail run. A
	/// copy no reader held yet keeps every frame when it starts past frame 0, such as a flight
	/// waiting for its first rider. A no-op unless it [`reflies`](Self::reflies).
	pub(super) fn shed_read(&self, debt: u64, cap: u64) -> u64 {
		// Before the write guard, which these read through the state.
		let (owed, held) = (self.owed(), self.held());
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		if !state.reflies() {
			return 0;
		}
		// Under the guard, so a reader the state lets on since is counted.
		let end = match self.alive.pace.slowest() {
			Some(at) => at,
			None if owed || (!held && state.offset != 0) => return 0,
			None => {
				let released = state.charge.released_window();
				let end = state.floor_end();
				return state.shed_below(end, debt.max(released), cap.max(released));
			}
		};
		state.shed_below(end, debt, cap)
	}

	/// Shed what this copy's fastest reader took (Tier 2), keeping its warm head: slower readers
	/// board a flight for it. Never what that reader has yet to take within its pacing window
	/// (Tier 0), only what a writer that ran past its pacing left beyond it. Returns the bytes
	/// freed. A no-op unless it [`reflies`](Self::reflies).
	pub(super) fn shed_lag(&self, debt: u64, cap: u64) -> u64 {
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		if !state.reflies() {
			return 0;
		}
		let end = state.taken_end(self.alive.pace.read()).max(state.outrun_end());
		state.shed_below(end, debt, cap)
	}

	/// Drop this copy's warm head (Tier 1) toward `debt`, returning the bytes freed: a reader
	/// joining at frame 0 boards a flight from there instead. A head larger than `debt` stays,
	/// carrying the debt over as a whole group does, so a small write never costs one.
	pub(super) fn drop_warm(&self, debt: u64) -> u64 {
		let Ok(mut state) = self.state.write() else {
			return 0;
		};
		// A copy no handler refills any more keeps it: a joiner would find frame 0 evicted.
		match state.warm().is_empty()
			|| !state.reflies()
			|| state.warm_bytes() > debt
			|| state.charge.window_over_capacity()
		{
			true => 0,
			false => state.drop_warm(),
		}
	}

	/// Whether this copy keeps a warm head below a shed gap.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn warm(&self) -> usize {
		self.state.read().warm().len()
	}

	/// Where the run past the gap a shed left starts.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn tail_start(&self) -> usize {
		self.state.read().held()
	}

	/// What this copy holds of frames `start..end`.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn content_range(&self, start: usize, end: usize) -> stats::Content {
		self.state.read().content_range(start, end)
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
	/// A no-op unless it [`Self::adopts`] `head` and the frames fit beside its live tail.
	/// Readers keep their positions, since frames keep their indices. A compressed group
	/// adopts only a compressed head, taking its inflated sizes beside the slices, so its
	/// plain readers inflate from the adopted frames.
	pub(super) fn adopt_head(&self, head: &Head) {
		if let Some(adopted) = self.take_head(head) {
			self.settle_head(adopted);
			self.cache.record_change(self.start);
		}
	}

	/// Whether a head of `extent` is worth building for this copy; see [`GroupState::adopts`].
	pub(super) fn adopts(&self, extent: &Extent) -> bool {
		self.state.read().adopts(extent)
	}

	/// The part of [`Self::adopt_head`] that touches only this group, so a track can run it
	/// under its own lock before any reader sees the group: then [`Self::settle_head`], with
	/// that lock released.
	pub(super) fn take_head(&self, head: &Head) -> Option<Adopted> {
		let Ok(mut state) = self.state.write() else {
			return None;
		};
		if !state.adopts(&head.extent) {
			return None;
		}
		let (start, offset) = (head.extent.start, state.offset);
		let count = offset - start;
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
			state.unfit = Some(start);
			return None;
		}
		let mut adopted = Vec::with_capacity(count);
		for (index, entry) in (start..).zip(entries) {
			let mut entry = entry.clone();
			if state.canonicalize(index, &mut entry).is_err() {
				state.unfit = Some(start);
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
		// Frames from 0 now come first: count them before the log's.
		if start == 0
			&& let Warm::Counting(_) = state.warm
		{
			let mut prefix = Prefix::default();
			let frames = state.frames();
			for (index, entry) in frames.range(0, state.committed()).enumerate() {
				prefix.push(index, entry.cost());
				if prefix.full {
					break;
				}
			}
			drop(frames);
			state.warm = Warm::Counting(prefix);
		}
		if metadata > 0 {
			state.relay().bytes += metadata;
		}
		state.offset = start;
		state.cache += payload;
		state.written += payload;
		let head_start = entries.iter().find_map(|entry| entry.frame.timestamp.timed());
		let head_latest = entries
			.iter()
			.filter_map(|entry| entry.frame.timestamp.timed())
			.reduce(Timestamp::later);
		state.timeline = match (state.timeline, head_start) {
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
			wire.first_id = start as u64;
			wire.last = wire.last.or(Some(offset as u64 - 1));
			// A terminal object held before any frame leaves the head's last as the newest data.
			if relay.end_object.is_some() {
				relay.last_before_end = relay.last_before_end.or(Some(offset as u64 - 1));
			}
		}
		self.mark_started();
		let extra = metadata + growth + if state.content.is_none() { payload } else { 0 };
		Some(Adopted {
			now: state.charge.add(extra),
			latest: head_latest,
		})
	}

	/// Settle a head [`Self::take_head`] adopted with the track and the cache: the group
	/// counts as content now, as a first frame would make it.
	pub(super) fn settle_head(&self, adopted: Adopted) {
		// An earlier prefix can lower an already started copy's indexed timestamp.
		self.reveal_started();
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn compressed(&self) -> bool {
		self.track.compressed() && !self.alive.meta
	}

	/// Whether this is a metadata copy, holding each frame's header alone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort_unwanted(&self, err: Error) -> bool {
		match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) if guard.returned.get().is_some_and(kio::Producer::wanted) => false,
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

	fn commit_abort(&self, mut guard: kio::Mut<'_, ChannelState>, abort: impl Into<Abort>) {
		let abort = abort.into();
		let err = abort.error();
		let policy = !matches!(abort, Abort::Received(_) | Abort::LegacyDrop)
			&& matches!(
				err,
				Error::Stream(StreamError::Old) | Error::Timeout | Error::Stream(StreamError::Evicted)
			);
		// Cache policy frees the frames, as does an oversized group whichever write found it,
		// and a skip, which no copy of the group follows; a copy that failed or was given up
		// lends them on.
		let salvage = !policy
			&& !matches!(
				err,
				Error::Stream(StreamError::GroupTooLarge) | Error::Stream(StreamError::Skip)
			);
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
		if fall == Fall::Abandoned {
			self.cache.group_loosened(self.start);
		}
		guard.release(salvage);
		guard.close();
		self.cache.record_change(self.start);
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
			state: self.state.downgrade(),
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
	/// not its transport cap, reaches `frames.end`, or the group's end when that is `None`, and
	/// none of them was shed since. One guard for all of it, as for [`Self::live_first_frame`].
	pub(super) fn finished_holding(&self, frames: Bounds) -> bool {
		let state = self.state.read();
		let Some(written) = state.outcome.frames() else {
			return false;
		};
		state.outcome.error().is_none()
			&& usize::try_from(frames.start).is_ok_and(|start| state.resident_from(start))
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
			drop(state);
			self.cache.record_change(self.start);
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
	/// caller to notify the track after releasing the group lock.
	fn mark_started(&self) -> bool {
		!self.alive.started.swap(true, Ordering::Release)
	}

	/// Record how far a frame just written took the group's span under the spans guard its
	/// check held, then publish its first frame under the track guard, if any, already used to
	/// check its start. The group's lock is released first: whether the cache still holds the
	/// group is read through its slot.
	fn frame_started(
		&self,
		track: Option<(&kio::Producer<track::TrackState>, kio::Ref<'_, track::TrackState>)>,
		mut spans: MutexGuard<'_, track::Spans>,
		reached: Reached,
		first: bool,
	) {
		if let (Some(start), Some((_, state))) = (reached.bound, &track)
			&& state.caches(self)
		{
			spans.bind(self.start, start);
		}
		if let Some(latest) = reached.latest {
			spans.reach(self.start, latest);
		}
		// Revealing may write the track, which no spans guard may wait on.
		drop(spans);
		match track {
			Some((producer, state)) if first => self.reveal_under(producer, state),
			Some(_) => {}
			None if first => self.reveal_started(),
			None => {}
		}
	}

	/// Tell the track once a group starts without holding a track guard, as on an
	/// untimed frame or a finish with no frames.
	fn reveal_started(&self) {
		if let Some(track) = self.cache.track() {
			self.reveal_under(&track, track.read());
		}
	}

	/// Wake the reads that passed over this group while it was frameless.
	fn reveal_under(&self, track: &kio::Producer<track::TrackState>, state: kio::Ref<'_, track::TrackState>) {
		let answers = state.reveal(self);
		drop(state);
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

	/// Whether the payload written after the first frame exceeds `ratio` times the first
	/// frame: what [`track::Info::refresh`] judges a join by. A group holding no first
	/// frame (one started past it, or not written yet) has nothing to compare against,
	/// unless it shed it, which a joiner could only read as `Error::Stream(StreamError::Evicted)`.
	pub(super) fn over_refresh(&self, ratio: u32) -> bool {
		let state = self.state.read();
		if state.offset != 0 {
			return false;
		}
		let first = state.frames().get(0).map(|entry| entry.frame.payload.len() as u64);
		let Some(first) = first else {
			return state.outcome.error().is_none() && state.held() > 0;
		};
		// Every byte written past frame 0, not what is still cached: a middle shed behind the
		// warm head still grew the group.
		state.written.saturating_sub(first) > first.saturating_mul(ratio.into())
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

	/// Mark the group as a fill holding it, a consumer pinning it, or its track's floor keeping
	/// it does, or stop: see [`cache::Charge::mark`]. A fill's hold goes through a read guard,
	/// so holding wakes no consumer; a pin or floor moves the group's access sample, which
	/// takes the write guard, as demoting does. A no-op once the group is closed, whose
	/// charge cleared every mark.
	pub(super) fn cache_mark(&self, mark: cache::Mark, on: bool) {
		match mark {
			cache::Mark::Held => {
				let state = self.state.read();
				state.charge.hold(on);
				// Frames a sibling copy wrote first bill that copy, so it is marked with this one.
				if let Some(content) = &state.content {
					content.siblings.update(&state.charge);
				}
			}
			cache::Mark::Pinned | cache::Mark::Floor => {
				// Marks change only under the track lock, so a copy already as asked takes no
				// write, which would wake its readers: removing a slot clears every mark.
				if self.state.read().charge.marked(mark) == on {
					return;
				}
				if let Ok(mut state) = self.state.write() {
					state.charge.mark(mark, on);
					if let Some(content) = &state.content {
						content.siblings.update(&state.charge);
					}
				}
			}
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

	/// Create a consumer that counts as a reader only while it lives: unlike [`Self::consume`],
	/// it marks the group held only once [`Consumer::hold`] says it was handed out, so a cursor
	/// that parks and drops it first leaves the group owed to the cursors that admit it.
	pub(crate) fn peek(&self) -> Consumer {
		let state = self.state.consume();
		self.consumer(state)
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

	fn consumer(&self, state: kio::Consumer<ChannelState>) -> Consumer {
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
				index: 0,
				end: None,
				prefetch: Prefetch::default(),
				raw: false,
				partial: false,
				stall: Stall::Waiting,
				compressed: self.track.compressed() && !self.alive.meta,
				budget: InflateBudget::default(),
				cache: self.cache.clone(),
				alive: self.alive.clone(),
				reading: self.alive.pace.join(0, self.cache.pool().now()),
			},
			// Untagged: a tagged track attaches the egress meter via `with_meter`
			// when it hands the consumer to a subscriber/fetch.
			stats: stats::Meter::default(),
			expiry: None,
			expired: false,
			lapses: None,
			lapse: Lapse::Off,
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
		self.state
			.poll_closed(waiter)
			.map(|()| self.state.read().abort_reason())
	}

	/// Stop an incoming stream on a group abort or a plain reader's lazy decode failure.
	/// Only the receiver aborts its delivery. Track scans still observe the committed outcome.
	#[cfg(feature = "async")]
	pub(crate) fn poll_receive_error(&self, waiter: &kio::Waiter) -> Poll<Error> {
		let aborted = self.poll_aborted(waiter);
		if aborted.is_pending()
			&& self.compressed()
			&& let Some(flate) = &self.state.read().flate
		{
			match &mut *flate.plain.receivers() {
				Ok(receivers) => receivers.register(waiter),
				Err(err) => return Poll::Ready(err.clone()),
			}
		}
		aborted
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

	/// Wait until neither an active reader nor an unread return needs this group.
	pub(crate) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if ready!(self.state.poll_wanted_changed(waiter, true)).is_err() {
				return Poll::Ready(());
			}
			// A cursor takes the reader before dropping its return. Check both under
			// the lock that admits the first reader, just as in `owed`.
			let state = self.state.read();
			if let Some(returned) = state.returned.get()
				&& returned.poll_wanted_changed(waiter, true).is_pending()
			{
				drop(state);
				return self.state.poll_closed(waiter);
			}
			if !self.state.wanted() {
				return Poll::Ready(());
			}
		}
	}

	/// Keep this copy owed until the cursor takes it again or passes it.
	pub(super) fn give_back(&self) -> kio::Consumer<()> {
		self.state
			.read()
			.returned
			.get_or_init(|| kio::Producer::new(()))
			.consume()
	}

	/// A flight pays for writes out of its own front once the pool fills. Limit speculative
	/// reads to what spare capacity and cold history can absorb. At zero, a caught-up rider can
	/// still take one frame, the newest frame that shedding already leaves on an open copy.
	fn pace_window(&self, source: Feed, window: u64) -> u64 {
		// Admission must leave room for the full window when pressure eases.
		let pace = &self.alive.pace;
		if !pace.paces() {
			let report = self.cache.watch(&self.state.read().charge);
			pace.start(report);
		}
		pace.pace_at(window);
		self.flight_window(source, window)
	}

	fn flight_window(&self, source: Feed, window: u64) -> u64 {
		match source {
			Feed::Flight => self.cache.flight_window(window),
			Feed::Live | Feed::History => window,
		}
	}

	/// [`Producer::poll_paced`].
	fn poll_paced(&self, source: Feed, waiter: &kio::Waiter, partial: u64, window: u64) -> Poll<()> {
		let window = self.pace_window(source, window);
		let pace = &self.alive.pace;
		if !pace.ahead(partial, window) {
			return Poll::Ready(());
		}
		// Either wakes the writer: nobody left to read the rest, or the group closing.
		if self.poll_unowed(waiter).is_ready() || self.state.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		match pace.paced(pace.park(waiter), partial, window) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// [`Producer::room`].
	fn room(&self, source: Feed, partial: u64, window: u64) -> Option<u64> {
		if self.state.is_closed() {
			return None;
		}
		self.alive
			.pace
			.room(partial, self.pace_window(source, window), || self.owed())
	}

	/// Whether a reader holds the group, gave it back unread, or may still take it first.
	pub(super) fn owed(&self) -> bool {
		let state = self.state.read();
		if state.returned.get().is_some_and(kio::Producer::wanted) || self.state.wanted() {
			return true;
		}
		let held = state.held.load(Ordering::Relaxed);
		drop(state);
		!held && self.cache.admits().admits(self.info.start)
	}

	/// Ready once the group's outcome is final, finished included, or no reader is owed the
	/// rest of it (see [`Self::poll_unowed`]): a cursor that admits it but has not picked it up
	/// yet counts as one.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_released(&self, waiter: &kio::Waiter) -> Poll<()> {
		if self.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		self.poll_unowed(waiter)
	}

	/// Wait for all readers and unread returns to leave. Before the first hand-out,
	/// wait for every cursor to pass the group too. Closing the group ends either wait.
	///
	/// A group not yet handed out is owed to the cursors that admit it, since a session ingests
	/// only groups some reader asked for, and the first to pick it up reads from the start:
	/// reading on before then would hold more than a window, or shed what that reader wants.
	/// One every cursor passes over, outside its ranges or past its cap, is owed to nobody.
	fn poll_unowed(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let held = self.held();
			ready!(self.poll_unwanted(waiter));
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
					if !self.held() {
						return Poll::Pending;
					}
				}
			}
		}
	}
}

/// Where a group ends, watched without reading it or keeping it wanted; see
/// [`Consumer::end_watch`].
#[cfg(feature = "async")]
pub(crate) struct EndWatch {
	state: kio::ConsumerPassive<ChannelState>,
}

#[cfg(feature = "async")]
impl EndWatch {
	/// Where the group ends once its outcome is final: `None` unless it finished whole with
	/// an end (see [`Producer::finish_at`]).
	pub(crate) fn poll_end(&self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let end = |state: &ChannelState| match state.outcome {
			Outcome::Finished(_, end) | Outcome::Released(_, end, _) => end,
			Outcome::Open | Outcome::Aborted(_) => None,
		};
		let polled = self.state.poll(waiter, |state| match state.outcome {
			Outcome::Open => Poll::Pending,
			_ => Poll::Ready(end(state)),
		});
		Poll::Ready(match ready!(polled) {
			Ok(end) => end,
			Err(closed) => end(&closed),
		})
	}
}

/// The outcome of a group's state polled from a handle: the channel closing short of one
/// (every writer gone without a finish or abort) reads as [`Error::Dropped`].
fn settle(poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, ChannelState>>>) -> Poll<Result<()>> {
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
	state: kio::ProducerPassive<ChannelState>,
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
				return Poll::Ready(Err(self.state.read().abort_reason()));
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
	// When time alone gives the group up, as last judged, or once it is given up, when it was.
	lapses: Option<crate::clock::Instant>,
	// Whether the budget giving up on the read under way waits for it to try another copy
	// first; see [`Lapse`].
	lapse: Lapse,
	// A replacement copy was adopted and has not yet returned a frame that matches. Its
	// ordinals match this group's only while its Object IDs do.
	adopted: bool,
	// Carries the read across route changes and onto flights. Boxed: it is the rare case.
	carry: Option<SendBox<Carry>>,
	// The frame read that last parked, answered again without the read path until something
	// it parked on fires, once a read parks twice in a row; see [`Self::poll_read_as`].
	idle: Option<Box<Idle<()>>>,
	// The last frame read parked with no gate set up yet.
	parked: bool,
}

/// Whether the budget giving up on a read waits for the read to try another copy first: only a
/// read in [`Consumer::poll_resumed`] can take one in the same poll, so every other wait, such as
/// a publisher's or the wire's, keeps the budget's verdict.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Lapse {
	#[default]
	Off,
	Armed,
	/// The budget gave up on a read stalled on an ended track's serving copy.
	Lapsed,
}

/// What a read in [`Consumer::poll_resumed`] needs from a copy to get on.
#[derive(Clone, Copy)]
enum Progress {
	/// The next frame, or the group's end there.
	Frame,
	/// The group's end.
	End,
}

/// Drop an end check's held copy once the reader moved to another copy itself.
fn drop_finishing(carry: &mut Option<SendBox<Carry>>) {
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
	// A short batch returns its frames first. Only this cursor owes that error once.
	deferred: Option<Error>,
	// A terminal failure, even after another route change or a clone.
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
			deferred: None,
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

/// Whether a group is stale: one its successor superseded longer ago, by the wall clock or the
/// media's, than its reader's budget allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict<T = std::time::Duration> {
	/// Not yet, and time alone makes it so at the instant, `None` while nothing superseded it.
	Fresh(Option<crate::clock::Instant>),
	/// By this reason: for a reader, the budget it is judged under, `Duration::MAX` for the
	/// publisher's max age.
	Stale(T),
}

impl<T> Verdict<T> {
	/// Why it is stale, or `None` while it is not.
	pub(super) fn stale(self) -> Option<T> {
		match self {
			Self::Fresh(_) => None,
			Self::Stale(why) => Some(why),
		}
	}
}

/// Subscriber-specific policy for a group after it was handed out: when it expires, and
/// the track demand its readers hold until they read its end.
///
/// Unwind safe so the [`Consumer`] holding it is, and so the published
/// [`track::Fetching`] that holds a consumer stays unwind safe too.
pub(super) trait Expiry: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe {
	/// A reader read the group's end, so it no longer keeps the track wanted.
	fn ended(&self) {}

	/// Whether the group is stale, registering `waiter` for anything that could change the
	/// answer while the group remains live.
	/// A logical reader's `recover` supplies its current budget after the original copy is
	/// gone, asked only once a verdict needs it.
	fn judge(&self, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter) -> Verdict;

	/// Whether the group has aged past `budget`, held to the publisher's max age, as
	/// [`Self::judge`] judges its own, registering `waiter` for anything that could change
	/// the answer while it has not.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	fn aged(&self, budget: std::time::Duration, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter)
	-> bool;

	/// Keep the reader's budget and cap while following a replacement track's edge.
	fn for_replacement(&self, replacement: &super::resume::Replacement) -> Arc<dyn Expiry>;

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
			max_age: std::time::Duration::MAX,
		},
		|expiry| expiry.asking(),
	)
}

/// Why a read found nothing.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stall {
	/// It waits on the group.
	#[default]
	Waiting,
	/// A frame is still arriving, which only [`Consumer::poll_next_frame`] can stream, so
	/// callers that fall back to it can skip it otherwise.
	Partial,
	/// Nothing: it spent its [`InflateBudget`] and already woke its task to read on.
	Yielded,
}

/// The read cursor over a [`Producer`]'s shared state.
struct Cursor {
	// Shared state with the producer, locked only for the edge, the adopted front, and a
	// compressed group's plain reads: committed frames come from the copy's log without it.
	state: kio::Consumer<ChannelState>,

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

	// Why the last read that found nothing did.
	stall: Stall,

	// Whether the group is compressed, so a plain read inflates under the state's lock.
	compressed: bool,

	// What the read under way may still inflate, renewed with each one.
	budget: InflateBudget,

	// Record prefetched reads without entering the group's state on every frame, through
	// the group's access stamp, and report the frames taken to its pace.
	cache: Arc<cache::Track>,
	alive: Arc<Alive>,
	// Where this cursor reads next, as its copy's pace sees it: frames below every cursor's
	// are shed first under memory pressure. Synced at each refill, so it trails `index` by at
	// most a batch it already holds. Also keeps the tick its reads last stamped the group at.
	reading: super::pace::Reading,
}

impl Clone for Cursor {
	fn clone(&self) -> Self {
		// A clone shares the channel and inherits `index`, but starts with an empty
		// prefetch: it re-reads its batch from the shared state, in parallel.
		Self {
			state: self.state.clone(),
			index: self.index,
			end: self.end,
			prefetch: Prefetch::default(),
			raw: self.raw,
			partial: self.partial,
			stall: Stall::Waiting,
			compressed: self.compressed,
			budget: InflateBudget::default(),
			cache: self.cache.clone(),
			alive: self.alive.clone(),
			reading: self.alive.pace.join(self.index, self.reading.refreshed()),
		}
	}
}

impl Drop for Cursor {
	fn drop(&mut self) {
		self.alive.pace.leave(&self.reading);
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
			lapses: self.lapses,
			lapse: Lapse::Off,
			adopted: self.adopted,
			carry: self.carry.as_deref().cloned().map(SendBox::new),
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

/// The last object's egress ID and frame position in a group.
#[cfg(feature = "async")]
pub(crate) struct ObjectEdge {
	pub id: u64,
	pub next_frame: u64,
	pub estimated: bool,
}

impl Consumer {
	/// The cache that delivered this cursor, even if a front has switched again since.
	pub(super) fn source(&self) -> &Arc<cache::Track> {
		&self.cursor.cache
	}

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

	/// The last object's egress ID and the next frame ordinal from the same snapshot.
	/// Without frame 0, a timed copy can only provide a lower bound from the last timestamp.
	#[cfg(feature = "async")]
	pub(crate) fn last_object_edge(&self) -> Option<ObjectEdge> {
		let state = self.cursor.state.read();
		let next_frame = state.next_index as u64;
		let (id, estimated) = if self.timescale().is_some()
			&& let Outcome::Finished(_, Some(end)) | Outcome::Released(_, Some(end), _) = state.outcome
		{
			if let Some((_, fin)) = state.relay.as_ref().and_then(|relay| relay.group_fin.as_ref()) {
				(fin.id, false)
			} else {
				let prior = state
					.next_index
					.checked_sub(1)
					.and_then(|last| state.timed_id(self.start, last));
				let (id, _) = crate::ietf::object::timestamp_object_id(self.start, prior, end);
				(id, prior.is_none() && next_frame > 0)
			}
		} else if let Some(wire) = state.wire() {
			(wire.last?, false)
		} else {
			let last = state.next_index.checked_sub(1)?;
			if self.timescale().is_none() {
				(last as u64, false)
			} else if let Some(id) = state.timed_id(self.start, last) {
				(id, false)
			} else {
				let Timeline::Timed { latest, .. } = state.timeline else {
					return None;
				};
				(latest.value().saturating_sub(self.start), true)
			}
		};
		Some(ObjectEdge {
			id,
			next_frame,
			estimated,
		})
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

	/// Whether this copy holds a whole group that finished without objects.
	#[cfg(feature = "async")]
	pub(crate) fn is_finished_empty(&self) -> bool {
		let state = self.cursor.state.read();
		matches!(state.outcome, Outcome::Finished(0, end) if end.is_none() || self.timescale().is_none())
			&& state.offset == 0
			&& state.range_end.is_none()
			&& state.wire().is_none_or(|wire| wire.first_object && wire.last.is_none())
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

	/// Whether this cursor emits compressed slices with their inflated sizes.
	#[cfg(feature = "async")]
	pub(crate) fn stored_compressed(&self) -> bool {
		self.cursor.compressed && self.cursor.raw
	}

	/// Recover the copy from frame zero as a read would, without consuming that frame.
	#[cfg(feature = "async")]
	pub(crate) fn poll_head(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.index() != 0 {
			return Poll::Ready(Err(Error::Lagged));
		}
		let head = ready!(self.poll_resumed(waiter, Progress::Frame, |group, waiter| {
			group.poll_flown(waiter, |group, _| {
				let state = group.cursor.state.read();
				Poll::Ready(state.check_read(0, group.cursor.raw).map(Some))
			})
		}))?;
		Poll::Ready(head.ok_or(Error::Lagged))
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

	/// Watch where the copy this cursor reads ends, without reading it or keeping it wanted.
	#[cfg(feature = "async")]
	pub(crate) fn end_watch(&self) -> EndWatch {
		EndWatch {
			state: self.cursor.state.passive(),
		}
	}

	/// The index of the first frame the group holds (see `Producer::start_at`).
	pub(crate) fn first_frame(&self) -> u64 {
		self.cursor.state.read().offset as u64
	}

	#[cfg(feature = "async")]
	pub(crate) fn group_fin(&self) -> Option<Arc<super::object::Fields>> {
		Some(self.cursor.state.read().relay.as_ref()?.group_fin.as_ref()?.1.clone())
	}

	#[cfg(feature = "async")]
	pub(crate) fn end_object(&self) -> Option<Arc<super::object::Fields>> {
		self.cursor.state.read().relay.as_ref()?.end_object.clone()
	}

	/// Whether the last parked [`Self::poll_read_objects`] observed an in-flight chunked frame
	/// that [`Self::poll_next_frame`] may stream before it commits.
	#[cfg(feature = "async")]
	pub(crate) fn saw_partial(&self) -> bool {
		self.cursor.stall == Stall::Partial
	}

	/// Fill a private batch without losing metadata through the public frame view.
	#[cfg(feature = "async")]
	pub(crate) fn poll_read_objects<const N: usize>(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut arrayvec::ArrayVec<frame::Object, N>,
	) -> Poll<Result<usize>> {
		out.clear();
		match self.poll_drain(waiter, N, Self::poll_read_object, |frame| out.push(frame)) {
			Poll::Ready(Err(err)) if out.is_empty() => Poll::Ready(Err(err)),
			Poll::Pending => Poll::Pending,
			Poll::Ready(_) => Poll::Ready(Ok(out.len())),
		}
	}

	/// Drain ready frames, reporting errors even after a prefix so the caller can defer them.
	fn poll_drain<T>(
		&mut self,
		waiter: &kio::Waiter,
		max: usize,
		read: impl Fn(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
		mut push: impl FnMut(T),
	) -> Poll<Result<()>> {
		let mut short_refill = false;
		let mut inflated = 0;
		let unbounded_refill = !self.cursor.compressed || self.cursor.raw;
		for index in 0..max {
			// Draining a short refill reaches the live edge. Don't park just to confirm it. Nor
			// inflate more than one poll's worth while frames are already in hand.
			if index > 0 && self.cursor.prefetch.is_drained() && (short_refill || inflated >= InflateBudget::LIMIT) {
				break;
			}
			let was_drained = self.cursor.prefetch.is_drained();
			match read(self, waiter) {
				Poll::Ready(Ok(Some(frame))) => {
					push(frame);
					if was_drained {
						short_refill = unbounded_refill && self.cursor.prefetch.len() < Prefetch::CAP;
						inflated += u64::from(self.cursor.budget.spent);
					}
				}
				Poll::Ready(Ok(None)) => break,
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending if index == 0 => return Poll::Pending,
				Poll::Pending => break,
			}
		}
		Poll::Ready(Ok(()))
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn delegate(&mut self) -> stats::Meter {
		// Which cache account each session is served from, which `test/mixed-cache` reads to
		// tell a track's role and a joiner's first group.
		tracing::debug!(
			target: "moq_net::cache::serve",
			track = self.cursor.cache.id(),
			group = self.start,
			frame = self.cursor.index,
			"group served",
		);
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

	/// The budget of the fill that delivers the copy read, `Duration::MAX` for one that asked
	/// under none, or `None` for the live feed's: what a too-old verdict on that copy answers.
	pub(super) fn filled(&self) -> Option<Duration> {
		self.cursor.alive.filled.get().copied()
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

	/// Whether this reader reached its range's end: by the frame it returns next, so a rider
	/// capped there needs none of the frames it would drop first.
	fn capped(&self) -> bool {
		self.cursor.end.is_some_and(|end| self.position() >= end)
	}

	/// Note that the read moved from position `from` to where it is without reading the frames
	/// between.
	fn skipped(&mut self, from: usize) {
		let to = self.position();
		if let Some(carry) = self.carry.as_mut()
			&& to > from
		{
			carry.deferred = None;
			if carry.recover.is_none() {
				return;
			}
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
		progress: Progress,
		mut read: impl FnMut(&mut Self, &kio::Waiter) -> Poll<Result<Option<T>>>,
	) -> Poll<Result<Option<T>>> {
		// Once no copy gave a lapsed read progress, the budget's verdict stands.
		let mut arm = true;
		loop {
			if let Some(err) = self.carry.as_ref().and_then(|carry| carry.failed.clone()) {
				return Poll::Ready(Err(err));
			}
			self.lapse = if arm { Lapse::Armed } else { Lapse::Off };
			let res = read(self, waiter);
			// A stall on an ended track's serving copy outlasted the budget: another copy that
			// gives the read progress continues it, else the budget's verdict stands. Ordinals
			// name the same frames across copies only on a dense group.
			if std::mem::replace(&mut self.lapse, Lapse::Off) == Lapse::Lapsed {
				let dense = !self.cursor.state.read().sparse();
				match self.lapsed(progress).filter(|_| dense) {
					Some(replacement) => {
						let index = self.cursor.index;
						if let Some(recover) = self.recover_mut() {
							recover.recovering(index, &Cause::Stalled);
						}
						self.adopt(replacement);
					}
					None => arm = false,
				}
				continue;
			}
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
					// Even at the last object, the advanced cursor must never signal clean EOF.
					if self.adopted {
						if self.cursor.state.read().sparse() {
							// `read_frame` pops prefetched frames without coming back here.
							self.cursor.prefetch = Prefetch::default();
							return Poll::Ready(Err(self.fail(Error::Stream(StreamError::NotSupported))));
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
				Poll::Ready(Err(err)) => self.cursor.state.read().outcome.failure(err),
				// Still inflating its way to a frame this copy holds.
				Poll::Pending if self.cursor.stall == Stall::Yielded => return res,
				Poll::Pending => Cause::Stalled,
			};
			// poll_flown already tried a flight for a local eviction. Only a
			// peer's EVICTED reset warrants another fetch from this same route.
			if !recover.wants(&cause, waiter)
				|| (cause.error().is_some() && self.cursor.state.read().outcome.evicted() && recover.serves_copy())
			{
				match &cause {
					Cause::Failed(err) => recover.failed(index, err),
					Cause::LegacyDrop => recover.failed(index, &Error::Stream(StreamError::Old)),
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
							.is_some_and(|e| e.judge(self.recover(), waiter).stale().is_some()) =>
				{
					if !closed {
						// Named by the budget that judged it, as `poll_expiry` records it.
						let budget =
							(self.expiry.as_ref()).and_then(|expiry| expiry.judge(self.recover(), waiter).stale());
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
			self.adopt(replacement);
		}
	}

	/// The serving route's copy to continue this group from once its copy looks past itself for
	/// `cause`, or the error that ends the read instead.
	fn replacement(&mut self, cause: Cause, waiter: &kio::Waiter) -> Poll<Result<super::resume::Replacement>> {
		// An ordinal FETCH would request different content after an Object ID gap.
		if self.cursor.state.read().sparse() {
			return Poll::Ready(Err(Error::Stream(StreamError::NotSupported)));
		}
		let index = self.cursor.index as u64;
		let recover = self.recover_mut().expect("only a recovering group needs a replacement");
		let replacement = ready!(recover.poll(index, &cause, waiter))?;
		let failed = cause.error().cloned();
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
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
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
		// A read still inflating its way to its frame has it in hand too.
		let blocked = res.is_pending() && self.cursor.stall != Stall::Yielded;
		match blocked && self.poll_expiry(waiter, false) {
			true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			false => res,
		}
	}

	/// Apply the drift budget, judging even a group whose cursor has nothing left to
	/// discard when `held`, since its reader still holds data from it.
	fn poll_expiry(&mut self, waiter: &kio::Waiter, held: bool) -> bool {
		if !self.expired
			&& (held || self.expiry_pending())
			&& let Some(expiry) = &self.expiry
		{
			let budget = match expiry.judge(self.recover(), waiter) {
				Verdict::Fresh(lapses) => {
					self.lapses = lapses;
					return false;
				}
				Verdict::Stale(budget) => budget,
			};
			// A read stalled on an ended track's serving copy tries another copy first, in
			// the same poll (see `poll_resumed`); it goes stale only if none gives it progress.
			if self.lapse == Lapse::Armed && self.recover().is_some_and(|recover| recover.stalls_ended()) {
				self.lapse = Lapse::Lapsed;
				return false;
			}
			self.expired = true;
			let now = super::clock::now();
			self.lapses = Some(self.lapses.map_or(now, |at| at.min(now)));
			let _ = self.delivery.stale_under.set(budget);
			// Another read, such as `poll_expired`, may judge a frame read parked before it.
			Idle::disarm(&mut self.idle);
			if !self.delivery.stale_counted.swap(true, Ordering::Relaxed) {
				self.stats.stale(self.cursor.unread_content());
			}
		}
		self.expired
	}

	/// The copy that continues a read whose budget lapsed while it stalled on an ended track's
	/// serving copy: one that gives `progress` at the cursor and can serve this read.
	fn lapsed(&self, progress: Progress) -> Option<super::resume::Replacement> {
		let index = self.cursor.index;
		self.recover()?.held(index as u64, |group| {
			let progressed = {
				let state = group.cursor.state.read();
				match (progress, &state.outcome) {
					// A frame to read, or the group's declared end right there.
					(Progress::Frame, Outcome::Finished(frames, Some(_)) | Outcome::Released(frames, Some(_), _)) => {
						*frames == index || state.committed() > index
					}
					(Progress::Frame, _) => state.committed() > index,
					// An end check resolves only on a copy that ended the group whole: an open
					// one may stall too, leaving the check where it was.
					(Progress::End, Outcome::Finished(frames, Some(_))) => *frames >= index,
					(Progress::End, Outcome::Released(frames, Some(_), _)) => *frames == index,
					(Progress::End, _) => false,
				}
			};
			progressed && group.continues(self, index)
		})
	}

	/// Continue the read on `replacement`, a copy of the same group: only the channel changes,
	/// read progress and the cap stay this cursor's.
	fn adopt(&mut self, replacement: super::resume::Replacement) {
		let recover =
			(self.carry.as_mut().and_then(|carry| carry.recover.as_mut())).expect("a replacement comes from recovery");
		recover.adopt(&replacement);
		self.expiry = self.expiry.as_ref().map(|expiry| expiry.for_replacement(&replacement));
		// A flight boarded for the copy left behind no longer feeds this read, which would
		// otherwise wait on it before the copy adopted; only the frames still to drop carry over.
		let skip = self.ride_mut().map_or(0, |ride| ride.skip);
		self.set_ride((skip > 0).then(|| Ride::aboard(false, skip)));
		self.adopt_copy(replacement.group);
		self.adopted = true;
	}

	/// When time alone gives the group up, as a parked read or [`Self::poll_expired`] last judged
	/// it, or when it was given up; `None` while nothing superseded it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn lapses(&self) -> Option<crate::clock::Instant> {
		self.lapses
	}

	/// The budget this group was judged stale under, `Duration::MAX` for the publisher's max
	/// age, or `None` while it was not.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn expired_under(&self) -> Option<std::time::Duration> {
		self.delivery.stale_under.get().copied()
	}

	/// Whether expiry can still discard content or unblock a group that may grow.
	fn expiry_pending(&self) -> bool {
		self.cursor.expiry_pending()
	}

	/// Mark the group held, as [`Handle::consume`] does, once a [`Handle::peek`] is handed out.
	pub(crate) fn hold(&self) {
		self.cursor.state.read().held.store(true, Ordering::Relaxed);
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
	/// clamped it, and advances by one per frame read. A reader catching up on a flight that
	/// starts below it still reports the frame it returns next, not the ones it drops first.
	pub fn index(&self) -> u64 {
		self.position() as u64
	}

	/// The frame this reader reads next from the copy it reads: below [`Self::index`] while it
	/// drops the frames a flight started it on before its own.
	pub(super) fn copy_index(&self) -> u64 {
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
		let (start, end) = super::subscription::key_bounds(frames);
		let from = self.position();
		self.advance(start, Cursor::start_at);
		self.skipped(from);
		self.end_at(end);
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
		let end = end.into().map(|end| usize::try_from(end).unwrap_or(usize::MAX));
		if self.cursor.end != end
			&& let Some(carry) = &mut self.carry
		{
			carry.deferred = None;
		}
		self.cursor.end = end;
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
		self.advance(index, Cursor::skip_to);
		self.skipped(from);
	}

	/// Move the frame read next forward to `index` through `cursor`, or, while a flight's
	/// rider still drops the frames it started on below its own, by dropping through to it:
	/// its writer paces on frames taken, so the rider skips none of them.
	fn advance(&mut self, index: u64, cursor: fn(&mut Cursor, u64)) {
		let ahead = usize::try_from(index)
			.unwrap_or(usize::MAX)
			.saturating_sub(self.position());
		match self.ride_mut().filter(|ride| ride.skip > 0) {
			Some(ride) => ride.skip = ride.skip.saturating_add(ahead),
			None => cursor(&mut self.cursor, index),
		}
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
		self.check_deferred()?;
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
				self.poll_resumed(waiter, Progress::Frame, Self::poll_next_frame_once::<HEADER>),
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
	#[inline]
	fn poll_read_as<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		self.check_deferred()?;
		// Most reads of a backlog: kept off the read path below, whose bookkeeping costs
		// every frame drained more than the pop.
		if let Some(frame) = self.take_prefetched(take) {
			return Poll::Ready(Ok(Some(frame)));
		}
		self.poll_refill(waiter, take)
	}

	fn poll_refill<T>(
		&mut self,
		waiter: &kio::Waiter,
		take: impl Fn(&mut Prefetch) -> Option<T> + Copy,
	) -> Poll<Result<Option<T>>> {
		if Idle::parked(&self.idle, (), waiter) {
			return Poll::Pending;
		}
		let mut gate = self.idle.is_some().then(|| Idle::start(&mut self.idle, waiter));
		let mut read = |read: &kio::Waiter| match !self.resumes() {
			true => self.poll_read_frame_once(read, take),
			false => self.poll_resumed(read, Progress::Frame, |this, waiter| {
				this.poll_read_frame_once(waiter, take)
			}),
		};
		let res = match &mut gate {
			Some(gate) => gate.with_waiter(read),
			None => read(waiter),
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
		self.cursor.start_read();
		// Dropping frames never moves the reader's position, so a cap it has not reached here
		// stays unreached through the catch-up below. An expired reader stays `Old` regardless,
		// as its copy read answers.
		if !self.expired && self.capped() {
			return Poll::Ready(Ok(None));
		}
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
		let board = track::board(&track, self);
		if tracing::enabled!(target: "moq_net::cache::board", tracing::Level::DEBUG) {
			let frame = self.cursor.index;
			let state = self.cursor.state.read();
			// A joiner that read a kept warm head boards where it ends, since no reader starts
			// mid-group: this is that warm-head start.
			let warm = state.warm().len();
			let evicted = state.outcome.evicted();
			drop(state);
			// Whether the copy that shed the frame was a flight, rather than a cached copy.
			let aboard = self.ride_mut().is_some_and(|ride| ride.aboard);
			tracing::debug!(
				target: "moq_net::cache::board",
				track = self.cursor.cache.id(),
				group = self.start,
				frame,
				warm = warm > 0 && warm == frame,
				aboard,
				evicted,
				outcome = match &board {
					None => "none",
					Some(track::Board::Ride(_, true)) => "flight",
					Some(track::Board::Ride(_, false)) => "copy",
					Some(track::Board::Wait(_)) => "wait",
				},
				"shed frame boarded",
			);
		}
		match board {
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
		if self.capped() {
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
		self.cursor.at(start);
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
		if let Some(recover) = self.recover_mut() {
			recover.successor(&copy);
		}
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
		!state.sparse() && (raw || state.flate.is_none() || state.offset == 0) && state.check_read(index, raw).is_ok()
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
		!self.capped()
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
	pub(super) fn resumes(&self) -> bool {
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
				self.carry = Some(SendBox::new(Carry {
					ride: Some(ride),
					..Default::default()
				}))
			}
			(None, None) => {}
		}
	}

	/// Whether the copy read lacks the frame read next, having shed it or started past it,
	/// rather than failing. Ordinals stand for frames only on a dense group, so only one
	/// boards a flight. A plain read of a compressed copy also loses a frame its inflated copy
	/// shed, which the decoder, already past it, cannot inflate again, and one past slices shed
	/// before it inflated them. A group handed out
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
		let raw = self.cursor.raw;
		!state.holds(index) || state.severed(index, raw) || state.plain(raw).is_some_and(|plain| plain.shed_past(index))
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
		self.cursor.at(index);
		self.cursor.end = end;
		self.cursor.raw = raw;
		drop_finishing(&mut self.carry);
		let filled = self.filled();
		if let Some(recover) = self.recover_mut() {
			recover.reads(filled);
		}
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
		self.check_deferred()?;
		// Without building a future or allocating a waker.
		if let Some(frame) = self.take_prefetched(Prefetch::pop) {
			return Ok(Some(frame));
		}
		kio::wait(|waiter| self.poll_read_frame(waiter)).await
	}

	/// The next frame from the prefetched batch, through `take`. A read parks only with its
	/// batch drained, so neither the drift budget, which judges only a read that would park,
	/// nor the idle gate, nor a route applies: one adopted onto a new copy starts empty.
	///
	/// The copy's own cap suffices here: a flight's rider still dropping frames holds no batch.
	fn take_prefetched<T>(&mut self, take: impl Fn(&mut Prefetch) -> Option<T>) -> Option<T> {
		if self.expired || self.cursor.capped() {
			return None;
		}
		let frame = take(&mut self.cursor.prefetch)?;
		self.cursor.refresh_if_stale();
		self.cursor.index += 1;
		Some(frame)
	}

	fn check_deferred(&mut self) -> Result<()> {
		if let Some(err) = self.carry.as_mut().and_then(|carry| carry.deferred.take()) {
			return Err(err);
		}
		Ok(())
	}

	/// Clear `out` and read up to `max` complete frames, returning as soon as any are ready.
	///
	/// With a positive limit, an empty success means end of group or range. A zero limit
	/// clears `out` without advancing or observing errors. If a read fails after some frames,
	/// those frames are returned first and the next read or end check reports the error.
	/// Moving the cursor or changing its range cap discards that pending report.
	/// Clones inherit terminal failures, but do not inherit a pending report.
	///
	/// The first poll clears the vector, so cancellation while waiting leaves it empty.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_batch(
		&mut self,
		waiter: &kio::Waiter,
		out: &mut Vec<frame::Frame>,
		max: usize,
	) -> Poll<Result<()>> {
		out.clear();
		match self.poll_drain(waiter, max, Self::poll_read_frame, |frame| out.push(frame)) {
			Poll::Ready(Err(err)) if !out.is_empty() => {
				self.carry.get_or_insert_default().deferred = Some(err);
				Poll::Ready(Ok(()))
			}
			res => res,
		}
	}

	/// Fill `out` with every frame that is ready, up to its capacity, without blocking.
	///
	/// This is a short read: it returns as soon as anything is ready rather than
	/// waiting for `out` to fill. A zero count means the group ended when the buffer
	/// has non-zero capacity.
	#[cfg(feature = "async")]
	#[cfg(any(test, feature = "_fuzz"))]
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
	#[cfg(any(test, feature = "_fuzz"))]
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
		self.check_deferred()?;
		let res = match !self.resumes() {
			true => self.poll_finished_once(waiter),
			// A reader at the end of a copy that closed the group short reads on from the route
			// that replaced it, as a frame read does, so its end is that copy's.
			false => self
				.poll_resumed(waiter, Progress::End, |this, waiter| {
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
		self.cursor.start_read();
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
				next.cursor.at(drained);
				match copy {
					Some(copy) => {
						next.adopt_copy(copy);
						next.cursor.index = drained;
						next.cursor.at(drained);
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
		if self.capped() {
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
	/// Register with the copy's pace that this cursor reads frame `index` next.
	#[inline]
	fn at(&self, index: usize) {
		self.alive.pace.at(&self.reading, index);
	}

	/// Forget how the last read ended, and renew what this one may inflate.
	fn start_read(&mut self) {
		self.stall = Stall::Waiting;
		self.budget = InflateBudget::default();
	}

	/// Wake the task to read on, having spent the budget short of the frame it wants. Ready, with
	/// the budget renewed, only when the caller should read on now.
	fn poll_yield(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.stall = Stall::Yielded;
		ready!(kio::coop::Budget::new(0).poll_yield(waiter));
		self.start_read();
		Poll::Ready(())
	}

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
		if tick != self.reading.refreshed() {
			self.state.read().charge.refresh();
			self.reading.refresh(tick);
		}
	}

	// A helper to automatically apply Dropped if the state is closed without an error.
	fn poll<F, R>(&self, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
	where
		F: FnOnce(&kio::Ref<'_, ChannelState>) -> Poll<Result<R>>,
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
		self.at(index);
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
		self.at(index);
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
			true => {
				let sized = self.compressed || self.alive.meta;
				let log = self.alive.pace.log.read_from(index);
				(log.as_ref().and_then(|log| log.get(index))).map(|entry| (entry.end, entry.read(sized)))
			}
			false => None,
		};
		let (info, source) = match committed {
			Some((end, read)) => {
				self.alive.pace.took(end);
				self.refresh_if_stale();
				read
			}
			None => loop {
				let mut budget = self.budget;
				let source = self.poll(waiter, |state| state.poll_frame_source(index, raw, HEADER, &mut budget));
				self.budget = budget;
				match ready!(source)? {
					None => return Poll::Ready(Ok(None)),
					Some(Source::Ready(info, source)) => break (info, source),
					// Inflated with the group's guard released.
					Some(Source::Inflate {
						job,
						local,
						timestamp,
						fields,
					}) => {
						job.run(stats);
						if job.end() <= local {
							job.reached()?;
							ready!(self.poll_yield(waiter));
							continue;
						}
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
						break (header, frame::Source::Complete(payload));
					}
				}
			},
		};

		self.index += 1;
		self.at(self.index);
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
		let frames = self.end.map_or(usize::MAX, |end| end.saturating_sub(index));

		// Every frame below the batch was handed out: a shed may take them.
		self.at(index);
		// The batch is drained: refill it from the log without the lock, unless a plain
		// read of a compressed group has to inflate under it.
		if (!self.compressed || self.raw)
			&& self
				.prefetch
				.fill_log(&self.alive.pace, index, frames, self.compressed || self.alive.meta)
				> 0
		{
			// The batch is the reader's whatever the copy sheds, as `pace` counts it.
			self.at(index + self.prefetch.len());
			self.refresh_if_stale();
			let (frames, bytes) = self.prefetch.buffered();
			stats.frames(frames);
			stats.bytes(bytes);
			return Poll::Ready(Ok(take(&mut self.prefetch).inspect(|_| {
				self.index += 1;
			})));
		}

		// Nothing committed at `index` in the log: refill under a single lock, registering
		// the waiter if nothing is ready. Borrow the fields disjointly so the closure can fill.
		let raw = self.raw;
		loop {
			let (prefetch, budget, stall) = (&mut self.prefetch, &mut self.budget, &mut self.stall);
			let job = match ready!(self.state.poll(waiter, |state| {
				state.check_read(index, raw)?;
				// Frames committed since the log was read, or adopted below it. `fill` always
				// resets the batch, so an empty one leaves `len == 0` and the terminal checks
				// below resolve abort/fin/pending.
				let job = prefetch.fill(state, index, frames, raw, budget)?;
				if prefetch.len() > 0 || job.is_some() {
					// One stamp covers the whole batch: frames popped from the prefetch
					// don't re-stamp until the next refill, which `CAP` bounds.
					state.charge.refresh();
					return Poll::Ready(Ok(job));
				}
				// Nothing completed at `index`: an in-flight tail waits, otherwise resolve
				// the terminal state (whole-frame reads never stream the partial).
				if state.partial.is_some() {
					*stall = Stall::Partial;
				}
				state.poll_terminal(index).map_ok(|()| None)
			})) {
				Ok(job) => job?,
				Err(state) => return Poll::Ready(Err(state.outcome.error().cloned().unwrap_or(Error::Dropped))),
			};
			let Some(job) = job else {
				break;
			};
			// Inflated with the group's guard released. Only a group from frame 0 inflates.
			self.prefetch.inflate(&job, index, stats)?;
			if self.prefetch.len() > 0 {
				break;
			}
			job.reached()?;
			// Still behind `index`: the next poll inflates on.
			ready!(self.poll_yield(waiter));
		}

		// The refill already updated the eviction rank under the group lock.
		self.reading.refresh(self.cache.pool().now());
		self.at(index + self.prefetch.len());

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
	/// Recovery sets it, filling the hole after a head the reader already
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
mod test;
