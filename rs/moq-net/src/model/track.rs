//! A track is a collection of semi-reliable and semi-ordered streams, split into a [Producer] and [Subscriber] handle.
//!
//! A [Producer] creates streams with a key and priority.
//! The key is used to determine the order of streams, while the priority is used to determine which stream to transmit first.
//! This may seem counter-intuitive, but is designed for live streaming where the newest streams may be higher priority.
//! A cloned [Producer] can be used to create streams in parallel, but will error if a duplicate key is used.
//!
//! A [Subscriber] may not receive all streams in order or at all.
//! These streams are meant to be transmitted over congested networks and the key to MoQ Transport is to not block on them.
//! Streams will be cached for a potentially limited duration added to the unreliable nature.
//! A [Consumer] is a cheap, cloneable handle; subscribing it multiple times fans the same
//! cached streams out to each independent [Subscriber].
//!
//! The track is closed with [Error] when all writers or readers are dropped.

use crate::{Error, Result, StreamError, Timescale, Timestamp, coding, util::SendCell};
use crate::{broadcast, cache, frame, group, stats};
use std::sync::Mutex;

use super::delivered::Delivered;
use super::idle;
use super::record::{Beside, Gap, Pending, Record, Report, SkipEnd, SkipLookup, Standing};
use crate::ledger::{self, Ledger};

use super::subscription;
pub(crate) use super::subscription::Policy;
pub(crate) use super::subscription::Resolved;
pub(crate) use super::subscription::live_millis;
use super::subscription::{Accounted, Budget, Containing, Cover, Found, Holdings, Reach, Unplaced, Window};
pub use super::subscription::{Order, Position, Range, Start, Subscription};
#[cfg(feature = "async")]
pub(crate) use super::subscription::{budget, max_of};
use rangemap::{RangeInclusiveSet, RangeMap, RangeSet};

/// Operations on the channel or the common fields are identical for both types.
macro_rules! dispatch {
	($handle:expr, |$state:ident| $body:expr) => {
		match $handle {
			$crate::track::Backend::Cached($state) => $body,
			$crate::track::Backend::Routed($state) => $body,
		}
	};
}

pub(super) use dispatch;

mod demand;
pub(crate) use demand::Audience;
pub(super) use demand::Changes;
pub(crate) use demand::Edit;
pub(super) use demand::Preferences;
use demand::{Seat, SeenDemand, SubscriptionsLock};

mod admits;
pub(super) use admits::{Admits, Front};
mod fill;
mod held;
mod hole;
mod kept;
mod miss;
pub(super) use fill::Asking;
pub use fill::FillGroups;
use fill::FillState;
pub(crate) use hole::Hole;
pub(super) use miss::Failed;

#[cfg_attr(not(feature = "async"), expect(unused_imports, reason = "async-only"))]
pub(crate) use fill::{GroupFill, Readers as FillReaders};

use std::{
	cell::Cell,
	collections::{BTreeMap, BTreeSet, VecDeque, btree_map, vec_deque},
	ops::{self, Bound, RangeBounds},
	sync::Arc,
	sync::OnceLock,
	sync::PoisonError,
	sync::Weak,
	sync::atomic::{AtomicBool, Ordering},
	task::{Poll, ready},
	time::Duration,
};

// The unset priority, the midpoint of the signed range. It goes out as byte 128 on moq-lite
// and 127 on IETF, which flips priority (lower first): one urgency on both.
const DEFAULT_PRIORITY: i8 = 0;

/// Slack before the eviction order is rebuilt, so a track holding just a few groups
/// doesn't rebuild on every write.
const EVICT_SLACK: usize = 64;

/// How many live eviction candidates one debt payment examines (Redis-style
/// bounded sampling): enough to step over a few protected (recently accessed)
/// groups, small enough that a write never scans a long queue.
const EVICT_SCAN: usize = 4;

/// What a debt payment may shed once no stale whole group is left to evict.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Payment {
	/// A write's: the fronts of groups being read, the live edge, flights, then readers'
	/// records, so a writing track never grows without bound.
	Write,
	/// A pool shrink's: what every reader of the live edge took, then nothing past whole
	/// groups. Records cost a reader a wait, a fill, or a judgment, which only a write's growth
	/// justifies.
	Shrink,
}

/// One pass over the eviction order at a fixed cache time.
#[derive(Clone, Copy)]
pub(super) struct ExpiryScan {
	start: usize,
	// Ceiling on how many entries this pass examines. `EVICT_SCAN` from the write
	// path, the whole queue from the pool's cleanup pass.
	width: usize,
	now: u64,
	max_ticks: u64,
	// Cleanup dates pending activity; write-driven scans only check dated entries.
	gc: bool,
}

/// How long a track nobody reads stays, with its cache, before it is let go.
///
/// Within the window a returning viewer, or the next of a run of back-to-back
/// fetches, finds it: a front its verdicts, a session's copy the groups it cached,
/// without another round trip upstream. Sized above the fetch cadence of a segmented
/// consumer: HLS polls every `TARGETDURATION` seconds, commonly 6 or 10. A lingering
/// track holds no upstream subscription, so waiting longer costs cached state, not a
/// viewer.
pub(crate) const IDLE_LINGER: Duration = Duration::from_secs(30);

/// What a lookup reads of a track, which decides whether a track kept in its broadcast after
/// its producer left answers it (see [`TrackWeak::answers`]).
#[derive(Clone, Copy)]
pub(crate) enum Read<'a> {
	/// A subscription with these ranges.
	Subscribe(&'a Subscription),
	/// One group.
	Fetch(u64),
	/// The track's info alone.
	Info,
}

impl<'a> Read<'a> {
	/// The subscription a subscribe registers.
	pub(crate) fn subscription(self) -> Option<&'a Subscription> {
		match self {
			Self::Subscribe(subscription) => Some(subscription),
			Self::Fetch(_) | Self::Info => None,
		}
	}
}

/// What a broadcast holds a track under: its name, and whether the entry is the metadata
/// copy, each frame's header alone, kept apart from the payload copy so no payload reader
/// is ever handed it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Key {
	pub name: Arc<str>,
	pub meta: bool,
}

impl Key {
	/// The payload copy of `name`.
	pub fn payload(name: impl Into<Arc<str>>) -> Self {
		Self {
			name: name.into(),
			meta: false,
		}
	}
}

impl From<&str> for Key {
	fn from(name: &str) -> Self {
		Self::payload(name)
	}
}

impl From<Arc<str>> for Key {
	fn from(name: Arc<str>) -> Self {
		Self::payload(name)
	}
}

impl std::fmt::Display for Key {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.meta {
			true => write!(f, "{} (metadata)", self.name),
			false => self.name.fmt(f),
		}
	}
}

/// Publisher-side properties of a track.
///
/// These are fixed by the publisher when the track is created and don't change
/// while the track is alive. A subscriber learns them via
/// [`broadcast::Consumer::track`](broadcast::Consumer::track),
/// which returns the publisher's [`Info`] once the subscription is accepted.
//
// Deliberately not `Copy`, even though it's now a plain value: adding `Copy` turns
// every existing `info.clone()` in a consumer's code into a `clippy::clone_on_copy`
// error under `-D warnings`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Info {
	/// Units per second for per-frame timestamps on this track, or `None` for an untimed
	/// track.
	///
	/// A track is all timed or all untimed: every frame on a timed track
	/// carries a timestamp, none on an untimed one does, and a write that doesn't match
	/// is refused with [`StreamError::TimestampMismatch`]. Defaults to `None` (untimed). On
	/// Lite05+ it is reported in TRACK_INFO and the publisher zigzag-delta encodes
	/// per-frame timestamps at this scale on the wire; on moq-transport it is the
	/// `ID_TIMESCALE` (`0x40B70`) Track Property. A track received without one (pre-Lite05
	/// moq-lite, or moq-transport without `ID_TIMESCALE`) is untimed.
	pub timescale: Option<Timescale>,
	/// How long a superseded group stays fresh. The newest group is never stale.
	///
	/// A group is stale once either clock reaches the budget: the wall-clock time since
	/// its successor arrived at this hop, or how far its end (for a whole group) or the
	/// lowest known timestamp above it trails the live edge (see [`Start::Live`]). An untimed track is judged
	/// by the wall clock alone, and a peer whose timestamps stop advancing cannot pin a
	/// superseded group.
	///
	/// A freshness bound on what may still be served, the inverse of an HTTP
	/// `Cache-Control: max-age`. A live join's `max` is clamped to this, since a
	/// group can't be waited for once it is stale. Reported in TRACK_INFO so
	/// relays re-serve with the same bound: a relay serves a group it holds without asking
	/// upstream while this keeps it fresh. One it holds with no successor and
	/// no live feed that would bring one expires by its arrival there instead, becoming a
	/// cache miss that asks upstream.
	///
	/// An authored track defaults to `Some(Duration::ZERO)`: a superseded group is stale at once,
	/// so only the live edge is served, and a publisher that wants a reader to reach history sets a
	/// longer age, or `None`, explicitly. `None` sets no publisher limit: requested with
	/// `with_max_age(None)`, and kept by a track received without one (an older moq-lite, or
	/// moq-transport without MAX_CACHE_DURATION). A hop's cache still bounds what it keeps with
	/// its own pool and ceiling. Stale groups are skipped by readers; reclaiming their bytes is
	/// the cache pool's [`expiry`](crate::cache::Pool::expiry) window.
	///
	/// This is the `Publisher Max Age` on the wire, the publisher-side half of the
	/// budget a live join's `max` sets for a subscriber (see [`Start::Live`]).
	///
	/// Encoded as milliseconds in a QUIC varint, so a duration of `2^62` milliseconds
	/// or more cannot be put on lite-07 wires. moq-transport egress never sends it, since
	/// its `MAX_CACHE_DURATION` would also expire the newest group; a received one still sets it. Lite05/06 map values at or above
	/// `2^53 - 1` milliseconds to no limit for older JavaScript readers. Sub-millisecond precision is rounded up
	/// at encode time.
	pub max_age: Option<Duration>,
	/// The publisher's priority for this track, higher first, defaulting to 0.
	///
	/// It breaks ties between subscriptions of equal subscriber priority. Reported in
	/// TRACK_INFO (Lite05+).
	pub priority: i8,
	/// How frames are compressed per group, so later frames compress against earlier ones in
	/// the same group. Defaults to [`Compression::None`].
	///
	/// Writers and readers see plain frames either way: the producer compresses each
	/// frame as it is written and the cache stores the compressed form. A moq-lite-07 peer or a
	/// moq-transport peer negotiating the Flate extension receives the compressed
	/// bytes and the codec. Other sessions receive one shared inflated copy per group,
	/// unless a sealed compression declaration makes that fallback unsupported.
	/// Worth it for small, repetitive payloads like JSON; wasted on media.
	pub compression: Compression,
	/// When a reader asks for a new group: on a live join, on a [`Subscriber::refresh`], or
	/// both. Defaults to never. See [`Refresh`].
	///
	/// On moq-transport, a track that refreshes at all is advertised as DYNAMIC_GROUPS, which
	/// arrives as a [`Refresh::ratio`] of `Some(0)`.
	pub refresh: Refresh,
	/// The draft a moq-transport publisher spoke and the Track Properties moq-net does not
	/// interpret, forwarded unchanged. `None` for a track published over moq-lite, which
	/// therefore carries no moq-transport state.
	///
	/// Relay-only: moq-lite carries them only between relays, with the `ietf` extension.
	/// Shared, since every group holds a copy of the info.
	pub(crate) properties: Option<Arc<crate::model::object::TrackProperties>>,
}

/// What asks a track for a new group; see [`Refresh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
	/// A reader joined at the live edge, judged by the ratio.
	Join,
	/// A reader called [`Subscriber::refresh`], or a peer asked for a group past the largest.
	Refresh,
	/// A reader of the newest group reached a frame its copy shed, so it cannot decode on.
	Shed,
}

/// When a reader of a track asks its publisher for a new group, which TRACK_INFO carries.
///
/// A track opting in starts each group with an independent frame (a snapshot or a keyframe)
/// that the frames after it build on, so a new group is something the publisher can make on
/// request. A request asks for a group starting past the newest one; every hop judges it
/// against its own cache, which holds the same group, and requests made while one is pending
/// coalesce into it. The reader still receives the cached group while the new one is pending.
///
/// A live join asks when the newest group outweighs [`ratio`](Self::ratio) (any join
/// without one). [`Subscriber::refresh`] asks regardless of the ratio on a track with an
/// [`interval`](Self::interval), and like a join otherwise. Either request waits out the
/// interval: it takes effect only once the newest group arrived at least that long ago, so
/// the interval caps how often the publisher makes groups however many readers ask. A
/// track with no group asks for its first at once. The default asks for nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Refresh {
	/// The ratio of a group's bytes after its first frame to the first frame past which a
	/// live join asks for a new group: once the deltas outweigh `ratio` times the first
	/// frame, a fresh group is cheaper for the joiner. `Some(0)` asks on any join once a delta
	/// follows the first frame.
	pub ratio: Option<u32>,
	/// How long after the newest group arrived a request may ask for another, measured on
	/// each hop's own clock from when the group reached it (or, at the publisher, was
	/// created), as expiry measures it. A request made sooner waits until then.
	///
	/// Encoded as milliseconds like [`Info::max_age`]; sub-millisecond precision is
	/// rounded up.
	pub interval: Option<Duration>,
}

impl Refresh {
	/// Set the [`ratio`](Self::ratio), returning `self` for chaining.
	pub fn with_ratio(mut self, ratio: impl Into<Option<u32>>) -> Self {
		self.ratio = ratio.into();
		self
	}

	/// Set the [`interval`](Self::interval), returning `self` for chaining.
	pub fn with_interval(mut self, interval: impl Into<Option<Duration>>) -> Self {
		self.interval = interval.into();
		self
	}

	/// Whether any request may ask for a new group.
	pub(crate) fn enabled(&self) -> bool {
		self.ratio.is_some() || self.interval.is_some()
	}
}

/// How a track's frames are compressed, with the values TRACK_INFO's `Compression` field
/// carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Compression {
	/// Frames travel as written.
	#[default]
	None = 0,
	/// Each group is one DEFLATE stream (draft-lcurley-moq-flate).
	Deflate = 1,
}

/// An authored track's defaults: untimed, a zero [`max_age`](Info::max_age) (the live edge only),
/// priority 0, uncompressed, never asking for a refresh.
impl Default for Info {
	fn default() -> Self {
		Self {
			timescale: None,
			max_age: Some(Duration::ZERO),
			priority: DEFAULT_PRIORITY,
			compression: Compression::None,
			refresh: Refresh::default(),
			properties: None,
		}
	}
}

impl Info {
	/// A new publisher owns its metadata. An edited clone cannot restate its source's seals.
	pub(super) fn authored(mut self) -> Self {
		self.properties = None;
		self
	}

	/// Set the per-frame timestamp scale, or `None` for an untimed track, returning `self`
	/// for chaining.
	///
	/// Defaults to `None` (untimed). On Lite05+ this scale is reported in TRACK_INFO
	/// and used to encode per-frame timestamps on the wire.
	pub fn with_timescale(mut self, timescale: impl Into<Option<Timescale>>) -> Self {
		self.timescale = timescale.into();
		self
	}

	/// Set how long a superseded group stays fresh, or `None` for no publisher limit,
	/// returning `self` for chaining. See [`max_age`](Self::max_age).
	pub fn with_max_age(mut self, max_age: impl Into<Option<Duration>>) -> Self {
		self.max_age = max_age.into();
		self
	}

	/// Set the publisher's priority, returning `self` for chaining.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}

	/// Set how frames are compressed per group, returning `self` for chaining.
	pub fn with_compression(mut self, compression: Compression) -> Self {
		self.compression = compression;
		self
	}

	/// Whether frames are compressed at all.
	pub(crate) fn compressed(&self) -> bool {
		self.compression != Compression::None
	}

	/// Set when a reader asks for a new group, returning `self` for chaining.
	pub fn with_refresh(mut self, refresh: Refresh) -> Self {
		self.refresh = refresh;
		self
	}

	/// `timestamp` at this track's [`timescale`](Self::timescale).
	///
	/// A track is all timed or all scale-less, so a frame must match it: a scaled timestamp
	/// on a scale-less track, or an [unscaled](Timestamp::unscaled) one on a timed track, is
	/// [`StreamError::TimestampMismatch`], as is a timestamp the track's scale can't hold. A writer
	/// that changes state before its frame reaches the track, such as signing or encrypting
	/// it, rescales first so a refused timestamp changes nothing.
	pub fn rescale(&self, timestamp: Timestamp) -> Result<Timestamp> {
		match (timestamp.scale(), self.timescale) {
			(Some(_), Some(timescale)) => timestamp
				.convert(timescale)
				.map_err(|_| Error::Stream(StreamError::TimestampMismatch)),
			(None, None) => Ok(timestamp),
			_ => Err(Error::Stream(StreamError::TimestampMismatch)),
		}
	}

	/// [`Self::rescale`] for a frame of group `key`: a scale-less track's frame carries its
	/// group's key, so any other is [`StreamError::TimestampMismatch`]. A writer that changes state
	/// before its frame reaches the group checks this first, as with [`Self::rescale`].
	pub fn rescale_in(&self, timestamp: Timestamp, key: u64) -> Result<Timestamp> {
		let timestamp = self.rescale(timestamp)?;
		match timestamp.scale() {
			None if timestamp.value() != key => Err(Error::Stream(StreamError::TimestampMismatch)),
			_ => Ok(timestamp),
		}
	}

	/// The original moq-transport publisher's draft, or `None` for a native moq-lite track.
	pub(crate) fn ietf(&self) -> Option<crate::ietf::Version> {
		self.properties.as_ref().map(|properties| properties.version)
	}
}

#[cfg(any(test, feature = "_fuzz"))]
impl Info {
	/// A millisecond track with no publisher max age, for tests that write timestamps: a test
	/// of staleness sets its max age explicitly.
	pub(crate) fn timed() -> Self {
		Self::default().with_timescale(Timescale::MILLI).with_max_age(None)
	}
}

/// Whether a track's cache reflects its live feed; see [`TrackState::set_idle`]. Each
/// state holds what only that feed knows, so nothing an ended feed set outlives it.
#[derive(Clone, Copy, Debug)]
enum Feed {
	/// Readers take from the cache.
	Live {
		/// Where a live join taken before the feed produced anything starts: the newest
		/// group when it went live, or else the first it produced since.
		/// Kept after the group is evicted.
		first: Option<u64>,
		/// The group the route answered with, which can be ahead of any group cached: a
		/// live join measures the edge from it until a newer group arrives.
		edge: Option<u64>,
	},
	/// The upstream subscription ended with the copy still held, so how stale the cache
	/// is cannot be told until the route answers again.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	Idle {
		/// The newest group cached when the track went idle: what the route's answer is
		/// judged against, whatever lands before it.
		newest: Option<u64>,
		/// The newest object the ended feed left in the cache. Snapshotted, since the next
		/// feed's groups can land before its answer is judged.
		held: Option<Position>,
	},
	/// The route answered that its feed reaches group `from`, which the cache cannot show
	/// yet: until it can, the newest group cached would read as the live edge.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	Answered { from: u64 },
}

impl Default for Feed {
	fn default() -> Self {
		Self::Live {
			first: None,
			edge: None,
		}
	}
}

impl Feed {
	fn is_live(&self) -> bool {
		matches!(self, Self::Live { .. })
	}
}

/// How a track's readers learn where its live feed is. A lite copy is accepted live, so its
/// readers read what lands before its upstream answers, but what it holds then says nothing of
/// the edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EdgeSource {
	/// What it holds: a local track, or a copy accepted idle, which readers read nothing from
	/// until its route answers.
	#[default]
	Cache,
	/// A lite-07 copy: a SUBSCRIBE_START says where the live feed is, or that it holds nothing
	/// (`answered`), once the copy recorded what it said.
	Answer { answered: bool },
	/// A lite copy before lite-07, whose answers say nothing of the edge, or an archive's whose
	/// feed has yet to read its store: its first live group does. A group starting writes no track state, so the first to start on a feed writes
	/// `shown` to wake the readers waiting on the edge.
	FirstGroup { shown: bool },
	/// An archive copy waits for its store refresh to establish the edge.
	#[cfg_attr(
		not(feature = "_archive"),
		expect(dead_code, reason = "constructed by the optional archive feature")
	)]
	Archive { shown: bool },
}

/// How far a track got toward a live [`Producer`]; each step replaces the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Publication {
	/// Nobody answered the request yet.
	#[default]
	Pending,
	/// A dynamic handler took the request. Its answer is the handler's call, so ending
	/// the broadcast leaves it pending rather than rejecting it.
	Claimed,
	/// Minted by `Request::stage` and not committed yet: the producer writes, but waiting
	/// subscribers resolve only at `Staged::commit`, with everything written by then.
	Staged,
	/// A live Producer was minted and committed.
	Published,
}

/// How far a track got toward its end; each step replaces the last, and only an abort
/// follows a seal or a drop.
#[derive(Debug, Default)]
enum Outcome {
	/// Producing, with no end declared.
	#[default]
	Open,
	/// The end is declared and a producer remains: groups below it may still arrive.
	Ending(End),
	/// The end is declared and the last producer dropped: nothing more arrives.
	Sealed(End),
	/// The last producer dropped without declaring an end or aborting.
	Dropped {
		/// Where production stopped when the open groups went; see
		/// [`TrackState::resume_position`].
		resume: Option<Position>,
		/// One past every group the producer made or gave up, frozen as it dropped (see
		/// [`TrackState::settled_edge`]): no group at or past it exists, while one below it
		/// may still be filled. A read capped at or below it ends cleanly, and one reaching
		/// past it ends with [`Error::Dropped`].
		edge: u64,
	},
	/// Aborted, or refused before anyone published it.
	Aborted {
		refusal: Refusal,
		/// The end declared before the abort. A read reaching it ends cleanly if it settled
		/// for the whole track ([`End::settled`]) or from the reader's start ([`TailState::DrainedFrom`]).
		end: Option<End>,
		/// Where production stopped when the open groups went.
		resume: Option<Position>,
		/// One past every group the track held or gave up when it aborted, as for
		/// [`Self::Dropped`]: a read capped at or below it ends cleanly instead of with the
		/// refusal's error.
		edge: u64,
	},
}

/// Why a track was refused or aborted, kept typed so a caller tells a name its source has no
/// track of from any other failure without inspecting the error.
#[derive(Clone, Debug)]
pub(crate) enum Refusal {
	/// The source has no track of the name, as a lookup answered `StreamError::NotFound`
	/// without inviting a retry says. Readers fail with that error.
	Absent,
	/// Any other refusal or abort.
	Failed {
		err: Error,
		/// How long the upstream refusing the request asked to wait before asking again, kept
		/// so a relay refuses its own readers with the same interval rather than deriving one.
		retry: Option<Duration>,
	},
}

/// The error readers of an [`Refusal::Absent`] track get.
static ABSENT: Error = Error::Stream(crate::StreamError::NotFound);

impl Refusal {
	/// The error readers get.
	pub(crate) fn error(&self) -> &Error {
		match self {
			Self::Absent => &ABSENT,
			Self::Failed { err, .. } => err,
		}
	}

	/// How long the upstream refusing the request asked to wait before asking again.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn retry(&self) -> Option<Duration> {
		match self {
			Self::Absent => None,
			Self::Failed { retry, .. } => *retry,
		}
	}

	/// Whether the source has no track of the name.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn is_absent(&self) -> bool {
		matches!(self, Self::Absent)
	}

	/// The refusal of a lookup answered `err`. One inviting a retry after `retry` is a failure,
	/// since the name may yet resolve.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn new(err: Error, retry: Option<Duration>) -> Self {
		match retry {
			None => err.into(),
			retry => Self::Failed { err, retry },
		}
	}
}

impl From<Error> for Refusal {
	/// A lookup answered `NotFound` has no track of the name: the one place a refusal's error
	/// is read, so every lookup, local or relayed, reports absence the same way.
	fn from(err: Error) -> Self {
		match err {
			Error::Stream(StreamError::NotFound) => Self::Absent,
			err => Self::Failed { err, retry: None },
		}
	}
}

/// A track's declared end.
/// How a declared end waits on lower groups still in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailState {
	/// Local track: no wire tail; `reaches` waits for the live edge to reach `at`.
	Local,
	/// Received copy whose wire subscription is still delivering up to `at`, waiting since the
	/// recorded instant.
	Pending(crate::clock::Instant),
	/// Received copy whose wire subscription settled its tail: no further live groups arrive.
	Settled,
	/// The wire settled, then the copy aborted with earlier groups unfinished. From
	/// this key to the declared end, nothing the wire promised was still in flight.
	DrainedFrom(u64),
}

impl TailState {
	fn pending(self) -> Option<crate::clock::Instant> {
		match self {
			Self::Pending(at) => Some(at),
			Self::Local | Self::Settled | Self::DrainedFrom(_) => None,
		}
	}

	fn pending_mut(&mut self) -> Option<&mut crate::clock::Instant> {
		match self {
			Self::Pending(at) => Some(at),
			Self::Local | Self::Settled | Self::DrainedFrom(_) => None,
		}
	}

	fn is_received(self) -> bool {
		!matches!(self, Self::Local)
	}
}

#[derive(Debug)]
struct End {
	/// The exclusive end: no frame at or past it exists.
	at: Position,
	/// On a received copy, whether its readers are still waiting out the tail for group streams
	/// below the end that QUIC may deliver in any order, or the subscription already settled it.
	/// `Local` on a local track, which owes no tail.
	tail: TailState,
	/// Whether the end settled before a write that could reopen it or an abort, or
	/// `closed()` reported it: every group below it was produced and finished then, so the
	/// clean end stands for good. Atomic so reporting it latches through a read guard; see
	/// [`TrackState::latch_settled`].
	settled: AtomicBool,
}

impl End {
	fn settled(&self) -> bool {
		self.settled.load(Ordering::Relaxed)
	}
}

impl Outcome {
	/// The declared end, which an abort keeps.
	fn end(&self) -> Option<&End> {
		match self {
			Self::Ending(end) | Self::Sealed(end) | Self::Aborted { end: Some(end), .. } => Some(end),
			Self::Open | Self::Dropped { .. } | Self::Aborted { end: None, .. } => None,
		}
	}

	fn end_mut(&mut self) -> Option<&mut End> {
		match self {
			Self::Ending(end) | Self::Sealed(end) | Self::Aborted { end: Some(end), .. } => Some(end),
			Self::Open | Self::Dropped { .. } | Self::Aborted { end: None, .. } => None,
		}
	}

	/// The abort's error.
	fn aborted(&self) -> Option<&Error> {
		self.refusal().map(Refusal::error)
	}

	/// Why the track was refused or aborted.
	fn refusal(&self) -> Option<&Refusal> {
		match self {
			Self::Aborted { refusal, .. } => Some(refusal),
			_ => None,
		}
	}

	/// The abort's error, if it cut the track off before its declared end settled.
	fn cut_off(&self) -> Option<&Error> {
		match self {
			Self::Aborted { refusal, end, .. } if !end.as_ref().is_some_and(End::settled) => Some(refusal.error()),
			_ => None,
		}
	}

	/// Where a drop, or an abort before the declared end settled, cut the track off, and the
	/// error a read reaching past it ends with.
	fn cut(&self) -> Option<(u64, Error)> {
		match self {
			Self::Dropped { edge, .. } => Some((*edge, Error::Dropped)),
			Self::Aborted { edge, .. } => self.cut_off().map(|err| (*edge, err.clone())),
			_ => None,
		}
	}

	/// Whether nothing more can arrive: the track was sealed or aborted.
	fn is_final(&self) -> bool {
		matches!(self, Self::Sealed(_) | Self::Aborted { .. })
	}

	/// Whether no producer remains (sealed, dropped, or aborted), so nothing protects the
	/// live edge any longer: the pool's idle expiry reclaims it like every other group, and a
	/// stale consumer cannot pin the cache.
	fn is_released(&self) -> bool {
		!matches!(self, Self::Open | Self::Ending(_))
	}
}

/// Where a track's live feed starts, as its publisher declared it; each declaration
/// replaces the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FeedStart {
	/// Nothing declared.
	#[default]
	Unknown,
	/// The floor a subscription asked for (`None` at the live edge), still waiting on the
	/// serving session to resolve where the live feed begins (a lite-06+ SUBSCRIBE_START).
	/// Readers that must know the resolved start (see [`Subscriber::poll_start`]) wait on it;
	/// everything else treats the floor as declared.
	Pending(Option<u64>),
	/// The first group the live feed serves.
	Declared(u64),
	/// The first group the live feed serves, which its publisher resolved from its
	/// subscriber's budget (a lite-06+ SUBSCRIBE_START): it may sit above history a reader
	/// can still fill.
	Resolved {
		start: u64,
		/// Whether the subscription asked under a max age, so its publisher may still hold the
		/// groups below the start that it left out as stale.
		limited: bool,
	},
}

impl FeedStart {
	/// The first group the live feed serves, or the floor asked while that is pending.
	fn key(self) -> Option<u64> {
		match self {
			Self::Unknown => None,
			Self::Pending(floor) => floor,
			Self::Declared(start) | Self::Resolved { start, .. } => Some(start),
		}
	}
}

/// Which groups a subscription upstream feeds a copy, as its session last said: only those
/// arrive without a fill.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Fed {
	/// Every group it reaches: a track's own publisher's, or a copy whose subscription covers
	/// whatever its readers ask.
	#[default]
	All,
	/// Only these groups. None when its session holds no subscription for it, so nothing
	/// reaches it but what fills answer.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	Groups(RangeSet<u64>),
}

impl Fed {
	/// No subscription feeds the copy.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn none() -> Self {
		Self::Groups(RangeSet::new())
	}

	/// Whether nothing reaches the copy but what fills answer.
	fn is_none(&self) -> bool {
		matches!(self, Self::Groups(groups) if groups.is_empty())
	}

	/// Whether a subscription feeds group `key` to the copy.
	pub(crate) fn covers(&self, key: u64) -> bool {
		match self {
			Self::All => true,
			Self::Groups(groups) => groups.contains(&key),
		}
	}

	/// Whether a subscription feeds the copy any group `window` reads.
	fn feeds_any(&self, window: &Window) -> bool {
		match self {
			Self::All => true,
			Self::Groups(groups) => (groups.iter()).any(|run| {
				let mut read = window.runs(run.start);
				read.next().is_some_and(|read| *read.start() < run.end)
			}),
		}
	}

	/// Whether a subscription feeds every group from `key` on, so the successor of a group
	/// held there reaches the copy: not a bounded read that stops past it.
	fn feeds_from(&self, key: u64) -> bool {
		match self {
			Self::All => true,
			Self::Groups(groups) => groups.get(&key).is_some_and(|run| run.end == u64::MAX),
		}
	}
}

/// Whether a track is a copy received from a remote publisher, and what its readers' range
/// starts resolve against. Each step replaces the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Anchors {
	/// The track's own publisher's copy: starts resolve against its own groups.
	#[default]
	Local,
	/// A received copy holding only part of the track, whose declared end waits for groups
	/// still in flight below it (see [`End::tail`]), over a wire that reports no range's start:
	/// its readers' starts resolve against what it holds.
	Refused,
	/// A received copy whose wire reports where each range starts, and carries times as group
	/// starts, so they resolve here as at the publisher.
	Wire,
}

impl Anchors {
	fn received(self) -> bool {
		self != Self::Local
	}
}

/// Where the track's own publisher starts a range it is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceStart {
	/// Somewhere in the range.
	At {
		/// Where the range's groups may start: its own start, raised to the end of a whole
		/// group's span reaching into it, where no other group starts.
		floor: u64,
		/// The first group to serve: `floor` when a fill handler restores what the copy misses,
		/// else the first group it holds from `floor`. `None` while it holds none there, since
		/// one may still be produced.
		first: Option<u64>,
	},
	/// At this key, wherever delivery starts: below the first group held, the time of a time
	/// start reaching back past every group, from which a reader is told of its misses, or else
	/// the first key a direct read reports (a drop, or a key nothing accounts for). Only on a
	/// track whose feed declared no start, which would owe nothing below it.
	Named(u64),
	/// Nowhere: the range lies inside the span of a group it holds whole.
	Empty,
}

/// How a received copy's publisher answered the ranges asked from one time.
///
/// The publisher starts a history range at the group containing the time, or the oldest it
/// holds past it, so a start at or before the time is that group. A start past the time is
/// where a range from it starts: the time lies in the pause past a whole group, or no group at
/// or before it is left. No group to deliver says none at or before it is left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TimeStart {
	/// The lowest group a range asked from the time started at.
	start: Option<u64>,
	/// Whether a range asked from the time was answered with no group at or before it.
	past: bool,
}

impl TimeStart {
	/// Where the time falls, `None` when no answer proves it.
	fn containing(&self, time: u64) -> Option<Containing> {
		match (self.start, self.past) {
			(Some(start), _) if start <= time => Some(Containing::At(start)),
			// Not before every group: a whole one before the time may end short of it, and the
			// oldest group this copy holds says nothing of the range.
			(Some(start), true) => Some(Containing::At(start)),
			(None, true) => Some(Containing::Before),
			_ => None,
		}
	}
}

/// Per-track cache, arrival, eviction, upstream-feed, drop-ledger, and fill state.
///
/// Only the cached channel carries these fields.
#[derive(Default)]
pub(crate) struct CacheState {
	// Demand wakes a write owes, fired once the state guard is released (see
	// [`TrackState::deferred`]). A woken waker may read this track, so none fires under its lock.
	deferred: Vec<kio::WaiterList>,

	// Where the last producer stopped when the track was asked for again because it dropped
	// while read, found before the groups it left open went: `resume_position` never reports
	// less, so a renewal refused or abandoned later still resumes there.
	handoff: Option<Position>,
	// How far this copy was written when a teardown took the groups it left open, with their
	// committed frames: see [`TrackState::written`].
	torn: Option<Position>,
	// The renewal budget: a reader joining refills it to one renewal, and a renewal spends it.
	// So a handler failing every time is asked again at most once per reader join, whatever
	// the cache holds. Atomic so a join refills it under the read lock it already takes.
	renewal_spent: AtomicBool,
	// The created track that took over this queued metadata request, set as it closes: every
	// handle still waiting here reads that track instead (see [`Request::hand_over`]).
	successor: Option<kio::ConsumerPassive<TrackState>>,

	// Ingress stats scope, inherited from a tagged [`broadcast::Producer`] or [`Request`].
	// Every group written into the track meters against it, whether the publisher wrote
	// it live or it answers a fill. Empty (no-op) for an untagged broadcast.
	ingress: stats::Scope,
	// The track's timeline at ingest, which the live groups metered against `ingress`
	// sample, held while `ingress` is attached. Empty until then.
	ingest: stats::Ingest,
	// Cached groups by key: the single source of truth for what is cached. The
	// two orderings below hold bare keys and validate against this map, so a
	// removed or replaced group turns their entries into discarded-on-pop hints.
	// Ordered so an in-range subscriber can seek to its cursor instead of scanning
	// every cached group for each delivery.
	lookup: BTreeMap<u64, Slot>,
	// The keys in `lookup` the live feed holds ([`Slot::visible`]): the searches for
	// live content walk these, so fetched backfill between them costs nothing.
	visible: BTreeSet<u64>,
	// First verified timestamps of cached groups, plus the lowest departed stamp per cache gap.
	// A first frame publishes under a shared track guard so it wakes only affected readers.
	stamps: std::sync::RwLock<BTreeMap<u64, Stamp>>,
	contents: group::Contents,

	// Out-of-cache copies: detached writers, shed-frame flights, re-offer holds, and lent heads.
	copies: Copies,

	// Publisher-produced groups in arrival order, walked by subscriptions; an entry
	// only resolves while its stamp matches the slot's. Fetched backfill
	// (`insert_group_request`) is deliberately absent: it is served by key, never
	// replayed to arrival-order subscribers. A fetched head of a live group is the
	// exception, served through that group's entry. Dead entries are dropped anywhere,
	// not just at the front, so the protected live edge pins none behind it.
	arrival: VecDeque<Arrived>,

	// The position the next entry of `arrival` takes: positions only grow, so a reader's
	// cursor stays valid as dead entries leave from anywhere.
	next_arrival: usize,

	// The highest key successfully appended to the track, which can run ahead
	// of any cached group.
	max_key: Option<u64>,

	// The newest group the publisher produced, which fetched backfill never moves: the live
	// edge a join measures from (see `latest_live`).
	newest_produced: Option<u64>,

	// The key of the newest cached group: the live edge, protected from
	// eviction by never entering the eviction order until no producer remains.
	// Tracked separately from `max_key`, which a reserved key can push past
	// any cached group.
	latest_group: Option<u64>,

	// Incarnation counter for `Slot::stamp`.
	next_stamp: u32,

	// Eviction queue, byte debt, departures, eviction inboxes, lost ledger, and cut span.
	eviction: Eviction,

	// Arrival ledger and local-producer append bookkeeping.
	production: Production,

	// When the whole groups no copy holds first arrived, shared with the copies before and after
	// this one. Set once the broadcast caches a received copy.
	carry: OnceLock<Arc<Carry>>,

	// Upstream feed state, protocol capabilities, and range/join resolution tables.
	upstream: Upstream,

	// Drop/skip ledger, change index, expiry schedule, pool bill, and forgotten runs.
	drops: Drops,

	// How many copies the cache took in that the live feed didn't deliver: fetched backfill,
	// and fetched heads joining a live group, which may give it a start. Neither is in the
	// arrival ledger, so a time end parked on a gap looks again.
	fetched: u64,
	// Bumped as each group is cached, stamped on its slot: a reader judged a slot cached
	// only if it was cached by the count the reader last judged at.
	cached: u64,

	// The fills readers queued for groups they miss (see [`FillGroups`]), same reasoning: a miss
	// queues here and a `Requests` drains.
	fills: kio::Shared<FillState>,
	// The groups taken fills hold for their readers until taken, which eviction, shedding,
	// and expiry pass over; see [`held`].
	fill_holds: held::Holds,
	// The groups consumers in this process pin, and the floor behind the live edge,
	// both of which pressure passes over; see [`kept`].
	pins: kept::Pins,
	floor: kept::Floor,
}

/// The channel's type fixes the backend before the first reader can join. Only handles
/// that can refer to either kind need to dispatch. A writer, fill or cursor always holds
/// the cached channel directly.
#[derive(Clone)]
pub(super) enum Backend<C, R> {
	Cached(C),
	Routed(R),
}

// Groups and routes both point to tracks. Prove Send and Sync once at channel
// creation so the session driver's proof needn't traverse that recursive graph.
pub(crate) type TrackState = SendCell<State<CacheState>>;
pub(super) type RoutedState = SendCell<State<super::resume::Consumer>>;
pub(super) type Active = Backend<kio::Consumer<TrackState>, kio::Consumer<RoutedState>>;
pub(super) type Passive = Backend<kio::ConsumerPassive<TrackState>, kio::ConsumerPassive<RoutedState>>;
type Observer = Backend<kio::ProducerPassive<TrackState>, kio::ProducerPassive<RoutedState>>;

/// A track's shared state, behind one lock. Never give a group up while holding that lock,
/// whether by dropping or aborting a handed-out, unfinished [`group::Producer`] or by a write
/// that fails it: the group tells the track, taking this lock again. A group made under it
/// is a [`group::Fresh`] until handed out.
pub(crate) struct State<B> {
	#[cfg(debug_assertions)]
	reuse: OnceLock<Arc<reuse::Check>>,
	// Whether this is a metadata copy, holding each frame's header alone: a broadcast entry
	// apart from the payload copy, which no payload reader is ever handed.
	meta: bool,
	// The publisher's properties, once known; always Some for Subscriber/Producer.
	// Copied by value into each group it creates.
	info: Option<Info>,
	// How far the track got toward a live Producer. A reverse fetch may install `info`
	// before acceptance, so the two are deliberately separate.
	publication: Publication,
	// The broadcast this track belongs to. Supplies the cache pool its groups charge
	// into and the local `cache_duration` ceiling.
	broadcast: Arc<broadcast::Info>,

	// This track's account against the shared cache pool, shared with every group it
	// creates (see `cache::Track`). Holds the gross-write counter `charge_debt` drains,
	// and the weak link a frame write follows back here to settle its own debt.
	cache: Arc<cache::Track>,

	// How far the track got toward its end: declared, sealed, dropped, or aborted, with
	// what each of those phases knows. Retained independently of the cache, so an evicted
	// last group does not lose where the track ended.
	outcome: Outcome,

	// Active subscriptions, under their own lock so a read-only `Consumer`
	// registers under that lock instead of writing back into the track state.
	// Kept here (rather than threaded through every handle) so any holder reaches it.
	subscriptions: SubscriptionsLock,

	// Cached groups on a copy, the route reader on a front.
	data: B,
}

mod routed;
pub(super) use routed::{RouteProducer, RouteRequest};

/// A live group the cache let go of; see [`Eviction::departed`].
#[derive(Clone, Copy, Debug)]
struct Departed {
	/// When it arrived ([`Slot::superseded_at`]), which started the wall clock of the group before it.
	arrived: crate::clock::Instant,
}

/// A publisher-produced group in [`CacheState::arrival`].
#[derive(Clone, Copy, Debug)]
struct Arrived {
	/// Its position in arrival order, which a reader's cursor counts in.
	at: usize,
	key: u64,
	stamp: u32,
}

mod carry;
mod consumer;
mod copies;
mod cursor;
mod drops;
mod eviction;
mod expiry;
mod flight;
mod ordered;
mod producer;
mod production;
#[cfg(debug_assertions)]
mod reuse;
#[cfg(debug_assertions)]
pub(super) use reuse::{Check as ReuseCheck, Recent};
#[cfg_attr(
	not(feature = "async"),
	expect(dead_code, reason = "only ranked reads consult the memo")
)]
mod proven;
mod slot;
mod spans;
mod state;
mod subscriber;
mod upstream;

pub(super) use carry::{Carries, Carry};
use copies::Copies;
use drops::Drops;
pub(crate) use drops::MAX_FINAL_RUNS;
use eviction::Eviction;
use production::Production;
#[cfg(feature = "async")]
use proven::Basis;
use proven::Proven;
use upstream::Upstream;
pub(crate) use upstream::{Latest, Oldest};

pub use consumer::{Consumer, Fetching, Resolving, Subscribing};
pub(crate) use consumer::{FetchOptions, Opening};
pub(crate) use cursor::Rank;
#[cfg(test)]
use cursor::Walked;
use cursor::{
	Admitted, Cursor, DropCursor, Edge, EdgeFrom, Filter, LiveWalk, PresentationEdge, Published, Walk, WholeEdge,
	placed_of,
};
pub(super) use cursor::{FoldTerms, Joined, Pick, Ranking, Reservation, Scan, Servable};
use expiry::settled;
pub(super) use expiry::settles;
use expiry::{Drift, FetchExpiry, GroupExpiry, Reading, Stale, Successor, Successors, Superseded};
use flight::{Admit, OpenGroups, commit_abort, commit_cut, is_stale, largest_ended, largest_live, poll_largest};
pub(super) use flight::{
	Board, Boarding, Bounds, Deferred, Failure, Refly, board, first_open, flies, flight_failed, hand_over, successor,
};
pub(crate) use flight::{Held, Hold, Received};
#[cfg(test)]
use futures_util::FutureExt;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use miss::{MissBench, MissRuns};
pub use ordered::{Item, Ordered, OrderedFrame};
pub(super) use ordered::{SkipCursor, SkipSource, queue_skips};
pub(crate) use producer::Arrivals;
#[cfg(any(feature = "_fuzz", all(test, feature = "async")))]
pub(crate) use producer::Routed;
use producer::{
	Alive, Writer, clamp_combined, clamp_max_delay, poll_combined_changed, snapshot_subscription, watch_combined,
};
pub use producer::{Demand, Finished, Producer, Requests};
pub(super) use producer::{DemandState, TrackWeak};
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use producer::{EdgesBench, JoinBench, RankedBench};
pub(super) use slot::{BORN_OVERHEAD, CACHE_OVERHEAD, RUN_OVERHEAD};
use slot::{Lent, Slot, Stamp, StampFrom, reached};
pub(super) use spans::{Rule, Spans};
pub use subscriber::{Control, Refreshing, Request, Subscriber};
use subscriber::{Inner, Logical, Reported, Ticket, skips};
pub(super) use subscriber::{Reserved, SkipsSeen, Taking, Unread};

#[cfg(test)]
mod test;
