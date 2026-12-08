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

use crate::{Error, Result, StreamError, Timescale, Timestamp, coding};
use crate::{broadcast, cache, frame, group, stats};
use std::sync::Mutex;

use super::delivered::Delivered;
use super::idle;
use super::record::{Beside, Pending, Record, Report, SkipEnd, SkipLookup, Standing};
use crate::ledger::{self, Ledger};

use super::subscription;
pub(crate) use super::subscription::Policy;
pub(crate) use super::subscription::Resolved;
use super::subscription::{
	Accounted, Budget, Containing, Cover, Found, Holdings, Join, Joining, Unplaced, Window, minus,
};
pub(crate) use super::subscription::{JoinAsk, live_millis};
pub use super::subscription::{Order, Position, Range, Start, Subscription};
#[cfg(feature = "async")]
pub(crate) use super::subscription::{budget, max_of};
use rangemap::{RangeInclusiveSet, RangeMap, RangeSet};

mod demand;
pub(crate) use demand::Audience;
pub(super) use demand::Changes;
pub(crate) use demand::Edit;
pub(super) use demand::Preferences;
use demand::{Seat, SubscriptionsLock};

/// Move the process-wide join tick, as another track's answer to a live join does.
#[cfg(all(test, feature = "async"))]
pub(crate) fn answer_elsewhere() {
	demand::answered();
}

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

#[cfg_attr(not(feature = "async"), allow(unused_imports, reason = "async-only"))]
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
	/// A pool shrink's: nothing past whole groups. Records cost a reader a wait, a fill, or
	/// a judgment, which only a write's growth justifies.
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
	/// its successor arrived at this hop, or how far its successor's first timestamp
	/// trails the live edge (see [`Start::Live`]). An untimed track is judged
	/// by the wall clock alone, and a peer whose timestamps stop advancing cannot pin a
	/// superseded group.
	///
	/// A freshness bound on what may still be served, the inverse of an HTTP
	/// `Cache-Control: max-age`. A live join's `max` is clamped to this, since a
	/// group can't be waited for once it is stale. Reported in TRACK_INFO so
	/// relays re-serve with the same bound: a relay serves a group it holds without asking
	/// upstream while this keeps it fresh. One it holds with no successor, no timed end, and
	/// no live feed that would bring either expires by its arrival there instead, becoming a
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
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

#[cfg(any(test, feature = "fuzz"))]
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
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
	/// A lite copy before lite-07, whose answers say nothing of the edge: its first live group
	/// does. A group starting writes no track state, so the first to start on a feed writes
	/// `shown` to wake the readers waiting on the edge.
	FirstGroup { shown: bool },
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
	},
	/// Aborted, or refused before anyone published it.
	Aborted {
		err: Error,
		/// The end declared before the abort. Readers reaching it get the clean end only if it
		/// had settled first ([`End::settled`]); otherwise a group below it was still open, and
		/// they get `err`.
		end: Option<End>,
		/// Where production stopped when the open groups went.
		resume: Option<Position>,
		/// How long the upstream refusing the request asked to wait before asking again, kept
		/// so a relay refuses its own readers with the same interval rather than deriving one.
		#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
		retry: Option<Duration>,
	},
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
}

impl TailState {
	fn pending(self) -> Option<crate::clock::Instant> {
		match self {
			Self::Pending(at) => Some(at),
			Self::Local | Self::Settled => None,
		}
	}

	fn pending_mut(&mut self) -> Option<&mut crate::clock::Instant> {
		match self {
			Self::Pending(at) => Some(at),
			Self::Local | Self::Settled => None,
		}
	}

	fn is_received(self) -> bool {
		matches!(self, Self::Pending(_) | Self::Settled)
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
		match self {
			Self::Aborted { err, .. } => Some(err),
			_ => None,
		}
	}

	/// The abort's error, if it cut the track off before its declared end settled.
	fn cut_off(&self) -> Option<&Error> {
		match self {
			Self::Aborted { err, end, .. } if !end.as_ref().is_some_and(End::settled) => Some(err),
			_ => None,
		}
	}

	/// How long the upstream refusing the track asked to wait before asking again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn retry(&self) -> Option<Duration> {
		match self {
			Self::Aborted { retry, .. } => *retry,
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
	Resolved(u64),
}

impl FeedStart {
	/// The first group the live feed serves, or the floor asked while that is pending.
	fn key(self) -> Option<u64> {
		match self {
			Self::Unknown => None,
			Self::Pending(floor) => floor,
			Self::Declared(start) | Self::Resolved(start) => Some(start),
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Groups(RangeSet<u64>),
}

impl Fed {
	/// No subscription feeds the copy.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn none() -> Self {
		Self::Groups(RangeSet::new())
	}

	/// Whether nothing reaches the copy but what fills answer.
	fn is_none(&self) -> bool {
		matches!(self, Self::Groups(groups) if groups.is_empty())
	}

	/// Whether a subscription feeds group `key` to the copy.
	fn covers(&self, key: u64) -> bool {
		match self {
			Self::All => true,
			Self::Groups(groups) => groups.contains(&key),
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

/// How a received lite-07 copy's publisher answered the newest range asking one live join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JoinAnswer {
	/// The group the join starts at, `None` for nothing to deliver.
	start: Option<u64>,
	/// The narrowest `max` the range was asked under before its answer, as a budget: a relay
	/// answering it starts no lower than the groups its own copy's max age bound expired, a bound
	/// that `max` may have set, so the start holds only for a reader within it.
	budget: Duration,
	/// When it was recorded, by the join tick (see [`demand::Prefs::since`]): a reader that
	/// began waiting later takes only a newer answer, since the live edge moved on.
	tick: u64,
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

#[derive(Default)]
pub(crate) struct TrackState {
	// Whether this is a metadata copy, holding each frame's header alone: a broadcast entry
	// apart from the payload copy, which no payload reader is ever handed.
	meta: bool,
	// Ingress stats scope, inherited from a tagged [`broadcast::Producer`] or [`Request`].
	// Every group written into the track meters against it, whether the publisher wrote
	// it live or it answers a fill. Empty (no-op) for an untagged broadcast.
	ingress: stats::Scope,
	// The track's timeline at ingest, which the live groups metered against `ingress`
	// sample, held while `ingress` is attached. Empty until then.
	ingest: stats::Ingest,
	// The publisher's properties, once known; always Some for Subscriber/Producer.
	// Copied by value into each group it creates.
	info: Option<Info>,
	// How far the track got toward a live Producer. A reverse fetch may install `info`
	// before acceptance, so the two are deliberately separate.
	publication: Publication,
	// Where the last producer stopped when the track was asked for again because it dropped
	// while read, found before the groups it left open went: `resume_position` never reports
	// less, so a renewal refused or abandoned later still resumes there.
	handoff: Option<Position>,
	// The renewal budget: a reader joining refills it to one renewal, and a renewal spends it.
	// So a handler failing every time is asked again at most once per reader join, whatever
	// the cache holds. Atomic so a join refills it under the read lock it already takes.
	renewal_spent: AtomicBool,

	// The broadcast this track belongs to. Supplies the cache pool its groups charge
	// into and the local `cache_duration` ceiling.
	broadcast: Arc<broadcast::Info>,

	// This track's account against the shared cache pool, shared with every group it
	// creates (see `cache::Track`). Holds the gross-write counter `charge_debt` drains,
	// and the weak link a frame write follows back here to settle its own debt.
	cache: Arc<cache::Track>,
	// The upstream publisher's Largest Object, retained even on a fetch-only copy, with the
	// track's largest position once it was reported: anything received past that outdates it.
	object_edge: Option<((u64, u64), Position)>,
	// The immediate upstream speaks moq-transport, even if it sent no Track Properties.
	moq_transport_upstream: bool,
	// The narrowest budget any upstream subscription feeding this copy asked, `None` while none
	// asked a live join: a group whose stream that upstream reset as too old may have been
	// judged under it, so the verdict stands only for a reader no wider.
	judging: Option<Duration>,

	// Cached groups by key: the single source of truth for what is cached. The
	// two orderings below hold bare keys and validate against this map, so a
	// removed or replaced group turns their entries into discarded-on-pop hints.
	// Ordered so an in-range subscriber can seek to its cursor instead of scanning
	// every cached group for each delivery.
	lookup: BTreeMap<u64, Slot>,
	// The keys in `lookup` the live feed holds ([`Slot::visible`]): the searches for
	// live content walk these, so fetched backfill between them costs nothing.
	visible: BTreeSet<u64>,
	contents: group::Contents,
	// Copies that left `lookup`, or never entered it, while a fetch or reader may still
	// hold them, so a teardown ends those still being written. Pruned once it doubles
	// past `detached_kept`, the count its last prune left.
	detached: Vec<group::Detached>,
	detached_kept: usize,
	// The flights of each group: copies of their own, from a frame a cached copy shed, for
	// the readers riding them; see [`Self::board`]. Held weakly, so the last rider leaving
	// frees one, and pruned as they are looked up.
	flights: BTreeMap<u64, Vec<group::Detached>>,
	// The copies of each key still arriving that another received copy waits on, once per
	// [`Hold`], which a reader of that copy waits out when it fails; see [`successor`].
	holds: BTreeMap<u64, Vec<group::Handle>>,

	// Publisher-produced groups in arrival order, walked by subscriptions; an entry
	// only resolves while its stamp matches the slot's. Fetched backfill
	// (`insert_group_request`) is deliberately absent: it is served by key, never
	// replayed to arrival-order subscribers. A fetched head of a live group is the
	// exception, served through that group's entry. Dead entries are dropped anywhere,
	// not just at the front, so the protected live edge pins none behind it.
	arrival: VecDeque<Arrived>,

	// Eviction order under memory pressure as (key, stamp): every cached
	// group except the protected latest. `pay_debt` scans victims from the front;
	// groups accessed more recently than the pool-wide average rotate to the back
	// instead of dying, decoupling eviction order from arrival order. Entries are
	// hints that only resolve while their stamp matches the slot's, so a re-served
	// key can't accumulate duplicate hints that alias its replacement.
	// Eviction is deliberately approximate: a bounded scan per write.
	evict: VecDeque<(u64, u32)>,

	// Outstanding eviction debt in bytes, accrued by writes while the shared pool
	// is over capacity (see `cache::Pool::accrue`) and paid by aborting this
	// track's own oldest groups. Per track, so eviction lands proportionally to
	// what each track writes and never touches another track's cache.
	debt: u64,

	// The position the next entry of `arrival` takes: positions only grow, so a reader's
	// cursor stays valid as dead entries leave from anywhere.
	next_arrival: usize,

	// The highest key successfully appended to the track, which can run ahead
	// of any cached group.
	max_key: Option<u64>,

	// The newest group the publisher produced, which fetched backfill never moves: the live
	// edge a join measures from (see `latest_live`).
	newest_produced: Option<u64>,

	// The checked starts cached groups hold, by key (see [`group::Origin::Bound`]), so a
	// first frame finds its neighbors without walking groups not yet stamped. Filled through
	// the read guard a first frame holds, so it needs its own lock, never contended.
	bounds: Mutex<BTreeMap<u64, Timestamp>>,

	// The frames of each group a reader already held when it asked this copy to resume that
	// group past them, by key, which the group adopts as it arrives (see
	// [`Consumer::lend_head`]). Filled through a read guard, so it needs its own lock. One per
	// group, taken as that group arrives or dropped as it is given up or the track tears down,
	// so it holds only the groups readers resumed this copy at that are still to come, each
	// billed to the pool, which reclaims it as it would a failed copy's head.
	lent: Mutex<Lent>,

	// The key and start of the highest-key group that left the cache holding a
	// checked start (see [`group::Origin::Bound`]). Eviction is not a key prefix, so a
	// group above it is checked against it as well as its cached neighbors; one at or below
	// it may have lost its lower bound. One entry, so nothing grows with the cache.
	evicted: Option<(u64, Timestamp)>,
	// The keys from the lowest through the highest whose live copy was given up unfinished
	// for now and reclaimed: an end above an unresolved one never settles clean, leaving the
	// outcome to the track's own abort or drop, as the slot would have had it stayed. A key
	// resolves once a copy of it finishes whole or it is given up for good, which retires the
	// low end past it while the record still shows it ([`TrackState::retire_cut`]). One span, so
	// nothing grows with the groups given up. The cost: a key inside it that resolved and left
	// the cache before the low end reached it, as when two cuts resolve out of key order, still
	// holds the end, so a later track abort reports its error rather than a clean end.
	cut: Option<ops::RangeInclusive<u64>>,
	// The live groups the cache let go of, by key: only the lowest between two cached groups,
	// so one at most per cached group and one below them all. It is still the immediate
	// successor of the group below it, which a read judges by and a time start past it is
	// not placed in (see [`Self::departed_above`]).
	//
	// That bound is deliberate: keeping every departure a reader's disjoint ranges might
	// judge by would grow with eviction history rather than with the cache. A reader whose
	// ranges skip the lowest departure in a gap judges the group below that gap by the next
	// cached group instead, and so may find it fresh where it was stale. That needs a reader
	// with several ranges plus a group evicted, fetched back, and evicted again between them.
	departed: BTreeMap<u64, Departed>,
	// The newest live group the cache let go of, by key, and its newest frame: the live edge a
	// join measures stays where its publisher reached once the cache lets the newest group go.
	departed_edge: Option<(u64, Timestamp)>,

	// The key of the newest cached group: the live edge, protected from
	// eviction by never entering the eviction order until no producer remains.
	// Tracked separately from `max_key`, which a reserved key can push past
	// any cached group.
	latest_group: Option<u64>,

	// Incarnation counter for `Slot::stamp`.
	next_stamp: u32,

	// How far the track got toward its end: declared, sealed, dropped, or aborted, with
	// what each of those phases knows. Retained independently of the cache, so an evicted
	// last group does not lose where the track ended.
	outcome: Outcome,

	// The keys the live feed delivered, and the drops a reclaim forgot: what a pending
	// tail is judged by. Fetched copies never count, and eviction never touches it. A gap folds
	// away a subscription's grace after a later arrival opened it, as the session's tail
	// does, so this holds only the gaps still worth waiting for.
	arrivals: Ledger,
	// What `arrivals` bills to the pool, [`ledger::RUN_OVERHEAD`] per gap. Paying eviction
	// debt folds its oldest gaps early, so an unbounded grace holds no more gaps than the
	// pool would.
	arrivals_bill: cache::Extra,
	// The live groups the pool evicted after they arrived, which readers that had yet to take
	// one ask for again. Kept a grace, and billed to the pool like the arrivals: paying
	// eviction debt forgets the oldest first.
	lost: miss::Lost,
	// What `lost` bills to the pool, [`miss::LOST_OVERHEAD`] per eviction.
	lost_bill: cache::Extra,

	// The first key the live feed serves, as the publisher declared it (the wire's
	// SUBSCRIBE_START). Lower groups are not waited for, though one may still arrive late
	// or be fetched.
	start: FeedStart,

	// Whether this is a copy received from a remote publisher, and what its readers' range
	// starts resolve against there.
	anchors: Anchors,
	// Whether readers ask no fills below `start`: its publisher resolved it from the
	// budget, but neither this copy's timestamps nor a fill can judge an older group against
	// a reader's budget. A widened budget reaches lower groups through the feed's re-offer.
	fills_from_start: bool,
	// Whether readers start a time at the group starting there, held or not: the wire's
	// publisher starts one at the first group at or after it, and a copy holding part of the
	// track cannot tell which earlier group contains the time.
	starts_at_keys: bool,
	// Whether readers place a live join only where the upstream answered a range asking it:
	// a lite-07 copy, whose ranges carry each join and whose publisher reports where each
	// starts. Another copy measures the live edge from what it holds and its upstream's Largest.
	answers_joins: bool,
	// Whether the copy's wire names every start: a lite-07 publisher tells each with a group,
	// its GROUP_END, a skip, a drop, or the track's end, so no gap is given up for its age.
	// Another copy gives up a gap once its grace passes, as nothing else may ever name it.
	proven: bool,
	// How readers learn where the live feed is; see [`Subscriber::knows_edge`].
	edge: EdgeSource,
	// Where the upstream publisher started each of a lite-07 copy's live wire ranges, by the
	// time it asked from (0 for the oldest group): a copy holding part of the track cannot tell
	// which group contains a time it holds no group at, so a reader's time start it can't place
	// asks its upstream with a range of its own (see [`Subscriber::asks`]). Replaced whole as
	// the ranges change, so it holds at most one entry per time asked from.
	time_starts: BTreeMap<u64, TimeStart>,
	// How the upstream publisher answered the newest of a lite-07 copy's live wire ranges
	// asking each live join, by its lag and end: only that answer places a reader's join, the
	// live edge being the upstream's (see [`Subscriber::joins`]). Holds only the joins its
	// live ranges still ask.
	join_answers: BTreeMap<(Option<Duration>, Option<u64>), JoinAnswer>,
	// Counts changes to how a time start is placed other than by groups arriving or drops:
	// `time_starts`, `anchors`, and `starts_at_keys`. See [`Unplaced::mark`].
	placing: u64,
	// Keys the upstream publisher gave up, with why: an incoming SUBSCRIBE_SKIP or
	// SUBSCRIBE_DROP, or a producer cut. Kept apart from the cache so reclaiming a slot
	// cannot erase a disposition a relay must forward, and as ranges so a wide one costs
	// one entry.
	drops: RangeMap<u64, Hole>,
	// The keys in `drops`, whatever the reason, as coalesced runs, so whether drops cover a
	// span is one lookup rather than a walk of every run in it.
	dropped: RangeSet<u64>,
	// The keys in `drops` no budget takes back, skips and final drops, as coalesced runs: a
	// stale drop says nothing of a reader wider than the budget it was judged under.
	gone: RangeSet<u64>,
	// What this track's own publisher produced or dropped since its last `append_group`, which
	// skips every key below it that never arrived and was not given up: the producer moved on.
	// Arrivals cannot say so, since a gap folds into them once nobody waits for it, and a drop
	// the cache let go of says nothing either. Only keys at or above `appended` are kept, so it
	// holds the runs created or dropped since then.
	produced: RangeSet<u64>,
	// One past the last `append_group`: every key below it arrived, was given up, or was skipped.
	appended: Option<u64>,
	// The span of keys at or above `appended` this track's own publisher dropped through a fill,
	// kept as one span rather than per run, so readers asking disjoint keys cost no state. The
	// cache may forget those drops, so settling the head or a released handle reports what in
	// it nothing produced or gave up not found rather than skipped: whether it existed is not
	// known.
	dropped_span: Option<ops::Range<u64>>,
	// Bumped on every insert into `drops`, so a cursor rescans it only after a change.
	drops_revision: u64,
	// Bumped whenever a stale run leaves `drops` or another verdict replaces it, so a front's
	// reader rechecks the received stale runs it queued only after one may be gone.
	stale_revision: u64,
	drops_changes: ledger::Changes,
	// The pool tick past which each run of `drops` outlives the pool's expiry window, as of
	// when it was last given up, rounded up to a quarter of the window so runs given up
	// together stay one entry. Empty when the pool has no expiry.
	drops_born: RangeMap<u64, u64>,
	// At most the lowest tick in `drops_born`, so an expiry scan finds nothing to forget
	// without walking it.
	drops_oldest: Option<u64>,
	// What `drops` and `drops_born` bill to the pool: [`RUN_OVERHEAD`] and [`BORN_OVERHEAD`]
	// per entry. Paying
	// eviction debt sheds the lowest runs, and the expiry scan forgets those older than the
	// pool's window; either leaves their keys unknown again.
	drops_bill: cache::Extra,
	// The runs reclaimed from `drops`, for readers that judged them to judge again.
	forgotten: miss::Forgotten,
	// How many copies the cache took in that the live feed didn't deliver: fetched backfill,
	// and fetched heads joining a live group, which may give it a start. Neither is in the
	// arrival ledger, so a time end parked on a gap looks again.
	fetched: u64,
	// Every reader's eviction inbox. Its own lock, so a reader registers through the read
	// guard it judges under.
	inboxes: Mutex<miss::Inboxes>,
	// Bumped whenever an eviction lands in an inbox, so a reader with nothing new skips
	// its own lock.
	evictions: u64,
	// Bumped as each group is cached, stamped on its slot: a reader judged a slot cached
	// only if it was cached by the count the reader last judged at.
	cached: u64,

	// Whether the cache reflects the live feed: readers get nothing from it while it does
	// not, since how stale it is cannot be told; fetches still do. A track is live from
	// creation, and only a session's copy goes idle: when its upstream subscription ends
	// with the copy still held, until the route's answer shows in the cache.
	feed: Feed,
	// The groups a subscription upstream feeds this copy. Set only by the session, from its
	// own state, never judged from the cache. A bounded read's holes in history the copy
	// reached that no subscription feeds are misses at once, with nothing to wait for (see
	// [`Self::immediate_misses`] and `Misses::judge`).
	fed: Fed,
	// Bumped whenever `fed` changes, so a fetch waiting on a group the feed no longer covers
	// judges it again.
	fed_revision: u64,
	// The route's live feed starts past a gap after everything cached, so the cache
	// below this group is unjudgeable for readers with a finite delay budget.
	live_floor: Option<u64>,

	// Active subscriptions, under their own lock so a read-only `Consumer`
	// registers under that lock instead of writing back into the track state.
	// Kept here (rather than threaded through every handle) so any holder reaches it.
	subscriptions: SubscriptionsLock,

	// Demand wakes a write owes, fired once the state guard is released (see
	// [`Self::deferred`]). A woken waker may read this track, so none fires under its lock.
	deferred: Vec<kio::WaiterList>,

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

	// A front's logical track: read straight from its routes' copies rather than this
	// cache, which stays empty; see [`super::resume`].
	routes: Option<super::resume::Consumer>,
}

/// A live group the cache let go of; see [`TrackState::departed`].
#[derive(Clone, Copy, Debug)]
struct Departed {
	/// When it arrived, which started the wall clock of the group before it.
	arrived: crate::clock::Instant,
	/// Where it started presenting, which bounds the reach of the group before it.
	start: Option<Timestamp>,
}

/// A publisher-produced group in [`TrackState::arrival`].
#[derive(Clone, Copy, Debug)]
struct Arrived {
	/// Its position in arrival order, which a reader's cursor counts in.
	at: usize,
	key: u64,
	stamp: u32,
}

/// The starts a group's first frame must fall between: a timed track never holds a group
/// whose start is at or before the one before it. Read under the track lock and checked
/// under it, so no two groups stamped concurrently can each accept a rewind.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Neighbors {
	floor: Option<Timestamp>,
	ceiling: Option<Timestamp>,
	// At or below the eviction watermark, where the floor may have been evicted.
	late: bool,
}

impl Neighbors {
	/// Refuse a `start` that rewinds past a neighbor's, or ties one, with
	/// [`StreamError::TimestampMismatch`], or say how the group holds it: starts strictly increase.
	pub(super) fn admit(&self, start: Timestamp) -> Result<group::Origin> {
		if self.floor.is_some_and(|floor| start <= floor) || self.ceiling.is_some_and(|ceiling| start >= ceiling) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		Ok(if self.late {
			group::Origin::Unverified
		} else {
			group::Origin::Bound
		})
	}
}

/// A cached group plus its bookkeeping in the track's `lookup` map.
///
/// Access times and the evictable-population sample live in the group's own
/// `cache::Charge`, so they share the group's lifecycle exactly: an abort from any
/// handle releases the bytes and the sample together.
struct Slot {
	group: group::Handle,

	// Incarnation stamp, echoed by this slot's arrival entry (if any). A re-served
	// key (an aborted group re-created by the publisher or re-fetched as
	// backfill) gets a fresh stamp, so a historical arrival entry can't resolve to
	// the replacement and deliver it twice or at the wrong position.
	stamp: u32,

	// [`TrackState::cached`] once this incarnation was cached.
	cached: u64,

	// Whether this incarnation came from the live publisher and can replace older
	// subscription content. Fetch-only backfill stays cached but never anchors drift.
	visible: bool,

	// When the group arrived here, before its first frame: the start of the wall clock for
	// the group before it (see [`TrackState::arrival`]). Read on the pool's clock.
	arrived: crate::clock::Instant,

	// A fetched copy of a live `group` that the feed started past the frames a fetch
	// asked for. One that runs to the end of the group is served in the live group's
	// place while it lasts; `group` stays the slot, still written by the feed,
	// so an abandoned fetch leaves the group servable rather than gone. Boxed: rare.
	head: Option<Box<group::Handle>>,
}

impl Slot {
	/// Whether the live feed's group still holds this slot.
	fn is_live(&self) -> bool {
		self.visible && !self.group.is_aborted()
	}

	/// Whether this slot counts as live content: [`Self::is_live`], and its first frame
	/// opened or it finished. A frameless group is handed to readers, but no judgment
	/// counts it until then: not the live edge, a successor, nor the rejoin wait.
	fn is_shown(&self) -> bool {
		self.is_live() && self.group.is_started()
	}

	/// Whether this live-feed group bounds the one before it: no failure took it back, so it
	/// is still held or only aged out of the cache, as an ended track's sweep leaves it in
	/// place. Either way it arrived, as an evicted one did (see [`TrackState::departed_above`]).
	fn succeeds(&self) -> bool {
		self.visible && (!self.group.is_aborted() || self.group.is_released())
	}

	/// Whether a group-only reader may treat this slot as reaching the original end.
	fn serves_end(&self) -> bool {
		let group = self.serving();
		!group.is_aborted() && !group.back_cut()
	}

	/// Whether the arrival walk hands this slot out: the live feed's, and still serving, a
	/// fetched head counting for an aborted live group.
	fn is_walked(&self) -> bool {
		self.visible && self.serves_end()
	}

	/// The copy to hand readers: the fetched head while it lasts, else the live group.
	fn serving(&self) -> &group::Handle {
		match &self.head {
			Some(head) if !head.is_aborted() && !head.back_cut() => head,
			_ => &self.group,
		}
	}

	/// Whether the copy serving this slot finished, even one a transport bound cut short, so
	/// nothing it promised a reader is still in flight. A fetched head serving the group to
	/// its end is judged in place of the live copy beside it, which may still be written or
	/// may have been cut or evicted. Once no head serves, an aborted live copy holds the end
	/// open: a session that died mid-group delivered less than the end promised. A failed
	/// fetch-only copy holds nothing open, since the feed never promised it.
	fn is_settled(&self) -> bool {
		(!self.visible && self.is_aborted()) || self.serving().is_settled()
	}

	/// Where the group ends whole, as any copy that finished it says: a fetched head can
	/// finish it while the live copy is still open or aborted.
	fn end(&self) -> Option<u64> {
		self.copies().find_map(group::Handle::end)
	}

	/// The first time no copy of this group places, `None` once one finished; see
	/// [`group::Handle::places`].
	fn unplaced_from(&self) -> Option<u64> {
		self.copies()
			.try_fold(0, |from, copy| copy.unplaced_from().map(|own| own.max(from)))
	}

	/// Whether a copy of this group places `time`; see [`group::Handle::places`].
	fn places(&self, time: u64) -> bool {
		self.unplaced_from().is_none_or(|from| time < from)
	}

	/// Where a range from `time` starts, this group, at `key`, being the newest starting at or
	/// before it; see [`reached`].
	fn reached(&self, key: u64, time: u64) -> u64 {
		reached(key, time, self.end())
	}

	/// Whether a copy finished the group whole, reaching the group's own end rather than a
	/// bound its transport cut it short at.
	fn finished_whole(&self) -> bool {
		self.copies().any(|copy| copy.is_settled() && !copy.back_cut())
	}

	/// Every copy this slot holds, the live group first.
	fn copies(&self) -> impl Iterator<Item = &group::Handle> {
		std::iter::once(&self.group).chain(self.head.as_deref())
	}

	/// Whether every copy is gone, so the slot has nothing left to serve.
	fn is_aborted(&self) -> bool {
		self.copies().all(group::Handle::is_aborted)
	}

	/// Whether the feed delivered this group and every copy of it was given up for now,
	/// rather than released by cache policy: lost to the cache, as an evicted group is, so a
	/// reader still owed it asks for it again.
	fn is_abandoned(&self) -> bool {
		self.visible && self.is_aborted() && !self.copies().any(group::Handle::is_released)
	}

	/// The mean access over copies still held, weighed the way each one samples the
	/// pool's average: a maximum would sit above the mean forever, so a lone slot with
	/// two copies could never be evicted.
	fn cache_accessed(&self) -> u64 {
		let (sum, count) = self
			.copies()
			.filter(|group| !group.is_aborted())
			.fold((0u128, 0u128), |(sum, count), group| {
				(sum + group.cache_accessed() as u128, count + 1)
			});
		(sum / count.max(1)) as u64
	}

	/// The bytes every copy holds, all freed together.
	fn cache_size(&self) -> u64 {
		let mut size = self.group.cache_size();
		if let Some(head) = &self.head {
			size += if head.same_content(&self.group) {
				head.delivery_size()
			} else {
				head.cache_size()
			};
		}
		size
	}

	/// Whether every copy still held sat idle past the scan's expiry window. Asks
	/// each one, so a cleanup scan dates them all.
	fn is_expired(&self, scan: &ExpiryScan) -> bool {
		let idle = |group: &group::Handle| {
			group
				.cache_accessed_tick(scan.gc.then_some(scan.now))
				.is_some_and(|tick| scan.now.saturating_sub(tick) > scan.max_ticks)
		};
		let mut expired = true;
		// Not `all`, which stops at the first live copy and leaves the rest undated.
		for group in self.copies().filter(|group| !group.is_aborted()) {
			expired &= idle(group);
		}
		expired
	}

	/// Enter every copy into the evictable population, so the pool's access average
	/// samples whichever one readers use.
	fn cache_demote(&self) {
		for group in self.copies() {
			group.cache_demote();
		}
	}

	/// The checked start of whichever copy began at frame 0.
	fn bound(&self) -> Option<Timestamp> {
		self.copies().find_map(group::Handle::bound)
	}

	/// Abort every copy this slot holds.
	fn abort(&self, abort: impl Into<group::Abort>) {
		let abort = abort.into();
		for group in self.copies() {
			let _ = group.close_aborted(abort.clone());
		}
	}
}

/// Heap the track keeps per cached group, excluding the group itself
/// ([`group::CACHE_OVERHEAD`]).
///
/// One [`Slot`] under its key in `lookup`, its key in `visible`, its start in
/// `starts` once frame 0 arrives, a hint in each of `arrival` and `evict`, plus at most one
/// group let go of above it in `departed`. Doubled
/// because the containers run half empty in the worst case: a
/// `BTreeMap` node sits between half and fully packed, and a `VecDeque` holds up to
/// twice the entries in it. Half of [`cache::ENTRY_OVERHEAD`]; see it for why this is
/// derived rather than measured.
pub(super) const CACHE_OVERHEAD: u64 = 2
	* (2 * size_of::<u64>()
		+ size_of::<Slot>()
		+ size_of::<(u64, Timestamp)>()
		+ size_of::<Arrived>()
		+ size_of::<(u64, u32)>()
		+ size_of::<(u64, Departed)>()) as u64;

/// Heap the track keeps per run of its drop set: the run and its reason in `drops`, at most
/// one coalesced run in each of `dropped` and `gone`, and its two entries in `drops_changes`. Doubled for half-full `BTreeMap` nodes, as
/// [`CACHE_OVERHEAD`] is. Billed to the pool, so a peer fragmenting its drops into runs costs
/// what the cache would hold, never more.
pub(super) const RUN_OVERHEAD: u64 = 2
	* (size_of::<(ops::Range<u64>, Hole)>()
		+ 2 * size_of::<ops::Range<u64>>()
		+ size_of::<(u64, (u64, u64))>()
		+ size_of::<(u64, u64)>()) as u64;

/// Where a range from `time` starts, the group at `key` being the newest starting at or before
/// it and `end` where it ended whole, if it did: there, unless it ended at or before the time,
/// then at its End, so at the next group, since no group contains a time past a whole group's
/// span. A time at the group's start names it whatever its End.
fn reached(key: u64, time: u64, end: Option<u64>) -> u64 {
	match end {
		Some(end) if time > key && end <= time => end.max(key.saturating_add(1)),
		_ => key,
	}
}

/// Heap the track keeps per entry of its drop set's expiry index, `drops_born`, doubled as
/// [`RUN_OVERHEAD`] is.
pub(super) const BORN_OVERHEAD: u64 = 2 * size_of::<(ops::Range<u64>, u64)>() as u64;

/// The groups this hop holds, for resolving range starts: ordered lookups in the cache, so no
/// query walks more than the groups it answers.
impl Holdings for TrackState {
	fn looks_up(&self) -> bool {
		// A received copy's handler is its session, which fetches by group alone.
		!self.anchors.received() && self.fills.read().has_handlers()
	}

	fn containing(&self, time: u64, budget: Duration) -> Containing {
		if self.starts_at_keys {
			return Containing::At(time);
		}
		if self.anchors == Anchors::Wire {
			return self.containing_received(time, budget);
		}
		match self.lookup.range(..=time).next_back() {
			// A live group the cache let go of between them starts after it, so this one does
			// not contain the time: a range from it starts there, though nothing is held. A
			// handler that looks it up finds it from the group held instead, as for any group
			// the cache let go of.
			Some((&key, _))
				if !self.looks_up()
					&& let Some((gone, _)) = self.departed_above(key, &Servable::ALL, None)
					&& gone <= time =>
			{
				Containing::At(gone)
			}
			Some((&key, slot)) => Containing::At(slot.reached(key, time)),
			// Every key at or before it is gone, so whichever group held it will never arrive.
			None if self.dropped_cover(0..time.saturating_add(1)) => Containing::Before,
			None if self.lookup.is_empty() => Containing::Unknown,
			None => Containing::Before,
		}
	}

	/// Only times [`Self::containing`] can't place, but those `time_starts` places directly.
	fn unplaced(&self) -> Option<Unplaced> {
		let none = Unplaced::NONE;
		// The times at or after `from` whose keys from `from` through them drops do not all
		// cover. As in `dropped_cover`, the last time checks the keys below it only, so a run
		// from the last key covers nothing and leaves nothing unplaced.
		let uncovered = |from: u64| match self.dropped.get(&from) {
			_ if from == u64::MAX => none.clone(),
			Some(run) if run.end == u64::MAX => none.clone(),
			Some(run) => run.end..=u64::MAX,
			None => from..=u64::MAX,
		};
		let [below, above] = if self.starts_at_keys {
			[none.clone(), none]
		} else {
			match (self.lookup.first_key_value(), self.lookup.last_key_value()) {
				// Before any group, only a time whose keys down to 0 were all dropped is placed.
				(None, _) | (_, None) => [uncovered(0), none],
				(Some(_), Some(_)) if self.anchors != Anchors::Wire => [none.clone(), none],
				// A copy places a time below its groups only once the keys down to 0 were
				// dropped, and one above them only once the keys down to the newest were.
				(Some((&first, _)), Some((&last, slot))) => {
					let below = uncovered(0);
					let below = *below.start()..=(*below.end()).min(first.saturating_sub(1));
					let below = match first {
						0 => none.clone(),
						_ => below,
					};
					// Past the newest group, a time is unplaced until the drops reach it, and past
					// that group's newest frame until it finishes.
					let above = match last.checked_add(1) {
						Some(next) => {
							let drops = uncovered(TrackState::past_span(last, slot));
							match slot.unplaced_from().map(|from| from.max(next)) {
								None => drops,
								Some(from) if drops.is_empty() => from..=u64::MAX,
								Some(from) => from.min(*drops.start())..=u64::MAX,
							}
						}
						None => none,
					};
					[below, above]
				}
			}
		};
		Some(Unplaced {
			runs: [below, above, Unplaced::NONE, Unplaced::NONE],
			mark: self.placing,
		})
	}

	fn next_start(&self, from: u64) -> Option<u64> {
		self.lookup.range(from..).next().map(|(&key, _)| key)
	}

	fn complete(&self) -> bool {
		// A finished lite-07 copy still served takes what it can't place from its upstream,
		// which its session asks (see [`Subscriber::asks`]).
		self.outcome.is_final() && !(self.anchors == Anchors::Wire && self.fills.read().has_handlers())
	}

	/// In media time, from the newest frame held, or the newest group still served when it
	/// starts later, never a group given up, as a time the window resolves like any range start;
	/// on a scale-less track, by arrival on this hop's clock, as expiry measures it.
	///
	/// A received lite-07 copy places it only where its upstream answered a range asking the
	/// same join (see [`Self::answered_join`]): the live edge is the upstream's, which no group held
	/// here measures, and a start past groups a narrower `max` expired would skip groups this
	/// reader still wants. Otherwise it waits on its upstream, which its session asks with a range
	/// of its own, until the copy completes: a session settles a lite-07 copy's tail only once
	/// every range it asked is answered. Another copy whose wire reports where its ranges start,
	/// or a lite-07 copy once complete, places it only where the groups it holds prove, and waits
	/// otherwise, until its end is declared and settled: then the join resolves as a time start.
	///
	/// An idle copy waits as [`Self::latest_live`] does: what an ended feed left measures no
	/// live edge, and the groups it missed since leave a hole the next feed may not fill.
	fn join(&self, min: Option<Duration>, end: Option<u64>, budget: Duration, since: u64) -> Join {
		// Once the copy completes, nothing more is answered: it places as the groups held
		// measure it, unless an answer already named a group (see `Window::place_range`).
		if self.joins_answered() {
			return match self.join_answer(min, end, budget, since) {
				Some(answer) => answer.start.map_or(Join::Empty, Join::Group),
				None => Join::Unknown,
			};
		}
		if !self.readable() {
			return Join::Unknown;
		}
		let oldest = || self.walked(..).next().map(|(&key, _)| Join::Group(key));
		let Some(info) = self.info.as_ref() else {
			return Join::Unknown;
		};
		let wire = self.anchors == Anchors::Wire;
		// Nothing more arrives, so the read ends as the groups held stand, as the arrival walk
		// ends it: every group below the end arrived, even one still filling.
		let ended = self.outcome.is_final() || self.is_complete();
		let Some(scale) = info.timescale else {
			let aged = min.and_then(|min| self.walked(..).rev().find(|(_, slot)| self.aged(slot.arrived, min)));
			return match aged {
				Some((&key, _)) => Join::Group(key),
				// This copy's arrivals don't reach back that far yet, but its upstream's may. One with
				// no lag limit, which no arrival ever reaches, waits only on an upstream that answers
				// joins, whose answer may still land until the read ends.
				None if wire && (min.is_some() || (self.answers_joins && !ended)) => Join::Unknown,
				// It reaches back past every arrival, so it starts where a time start from 0
				// does, taking a lower group that arrives late as the oldest group would. On a copy
				// that asks upstream for any lower group the copy lacks, as on a timed track.
				None => Join::Time(0),
			};
		};
		// The newest group's newest frame, held, expired in place by an ended track's sweep, or
		// let go of by the cache: its publisher reached it. An older group's later frames don't
		// move it, held or not.
		// Held or released alike, down to the first that presents a frame: a group with none,
		// still cached or not, measures nothing, as `live_edge` skips it.
		let expired = self
			.lookup
			.iter()
			.rev()
			.filter(|(_, slot)| slot.succeeds() && slot.group.is_started())
			.find_map(|(&key, slot)| Some((key, slot.group.latest().or_else(|| self.started_at(slot))?)));
		let newest = self
			.live_edge(&Servable::ALL)
			.map(|edge| (edge.key, edge.timestamp))
			.into_iter()
			.chain(expired)
			.chain(self.departed_edge)
			.reduce(|held, gone| if gone > held { gone } else { held })
			.and_then(|(_, edge)| edge.convert(scale).ok())
			.map(Timestamp::value);
		// Rounded up to whole ticks, so the start is never newer than the lag allows; one past
		// every timestamp, or with no lag limit, reaches back to the oldest group.
		let back = min.map_or(u64::MAX, |min| {
			u64::try_from(
				min.as_nanos()
					.saturating_mul(u128::from(scale.as_u64()))
					.div_ceil(1_000_000_000),
			)
			.unwrap_or(u64::MAX)
		});
		if self.anchors == Anchors::Refused || self.starts_at_keys {
			// Keys that aren't times: by when each group's first frame presented. No group
			// presents before time 0, so a join reaching back that far starts as the oldest group
			// does, taking a lower group that arrives late rather than starting at the oldest group
			// this hop happens to hold. One with no lag limit needs no frame to measure it by, so
			// groups whose frames are still on their way place it all the same.
			let target = match newest {
				_ if min.is_none() => 0,
				Some(newest) => newest.saturating_sub(back),
				// No frame measures the edge yet, and the read ends before one must: it starts at
				// the oldest group held.
				None if ended => 0,
				None => return Join::Unknown,
			};
			if target == 0 {
				return Join::Oldest;
			}
			let started = |slot: &Slot| {
				self.started_at(slot)
					.and_then(|start| start.convert(scale).ok())
					.is_some_and(|start| start.value() <= target)
			};
			let key = self.walked(..).rev().find(|(_, slot)| started(slot));
			return key
				.map(|(&key, _)| Join::Group(key))
				.or_else(oldest)
				.unwrap_or(Join::Unknown);
		}
		// Keys are group starts, so the newest group held starts no later than the edge, and
		// on a copy so does the newest group its upstream answered with: one still filling in
		// older groups measures from where its upstream's feed is, not from them.
		let held = self.walked(..).next_back().map(|(&key, _)| key);
		let answered = match self.feed {
			Feed::Live { edge, .. } if wire => edge,
			_ => None,
		};
		let Some(edge) = newest.max(held).max(answered) else {
			return Join::Unknown;
		};
		let target = edge.saturating_sub(back);
		// No group starts before time 0, so a join reaching back that far starts where a time
		// start from 0 does, whatever a copy holds.
		if target == 0 || !wire || self.containing_received(target, budget) != Containing::Unknown {
			return Join::Time(target);
		}
		// Groups never overlap in time, so one held starting by the target with a frame at or
		// past it contains it: every later group starts after that frame.
		let holder = self.walked(..=target).next_back();
		let through = |slot: &Slot| slot.group.latest().and_then(|latest| latest.convert(scale).ok());
		match holder {
			Some((&key, slot)) if through(slot).is_some_and(|through| through.value() >= target) => Join::Group(key),
			// Once every group below the declared end arrived or was given up, the edge is final
			// and no more groups will prove it: a time start asks upstream.
			_ if ended => Join::Time(target),
			_ => Join::Unknown,
		}
	}

	fn answers_joins(&self) -> bool {
		self.joins_answered()
	}

	fn answered_join(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<Option<u64>> {
		Some(self.join_answer(min, end, budget, since)?.start)
	}

	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		// Skip runs coalesce, so a gap between two held groups is one run unless the cache
		// evicted a group inside it.
		keys.is_empty()
			|| self
				.drops
				.get_key_value(&keys.start)
				.is_some_and(|(run, hole)| *hole == Hole::Skip && run.end >= keys.end)
	}
}

/// The heads lent to a copy for the groups its readers resumed it at, by key, each held as a
/// failed copy's head is (see [`group::Handoff::lent`]); see [`Consumer::lend_head`].
#[derive(Default)]
struct Lent {
	loans: BTreeMap<u64, Arc<group::Handoff>>,
	/// How many loans it holds before it next forgets those the pool reclaimed: twice what
	/// the last pass kept, so a pass costs no more than the loans added since.
	prune_at: usize,
}

impl Lent {
	/// Hold `head` for group `key`, billed to `cache`. Of two loans for one group the longer
	/// stands.
	fn lend(&mut self, key: u64, head: &Arc<group::Head>, cache: &Arc<cache::Track>) {
		let held = |head: &group::Head| head.frames_from_first().unwrap_or_default();
		let standing = self.loans.get(&key).and_then(|loan| loan.head());
		if standing.is_some_and(|slot| held(&slot) >= held(head)) {
			return;
		}
		// Forget the loans the pool reclaimed, so the map grows no further than twice the loans
		// it bills, however many groups readers resume a copy at that never arrive.
		if self.loans.len() >= self.prune_at {
			self.loans.retain(|_, loan| loan.head().is_some());
			self.prune_at = 2 * self.loans.len() + 1;
		}
		if let Some(loan) = group::Handoff::lent(head.clone(), cache) {
			self.loans.insert(key, loan);
		}
	}

	/// The head lent for group `key`, unless its pool reclaimed it.
	fn take(&mut self, key: u64) -> Option<Arc<group::Head>> {
		self.loans.remove(&key)?.head()
	}

	/// The head lent for group `key`, left in place, unless its pool reclaimed it.
	fn peek(&self, key: u64) -> Option<Arc<group::Head>> {
		self.loans.get(&key)?.head()
	}

	fn retain(&mut self, keep: impl Fn(u64) -> bool) {
		self.loans.retain(|key, _| keep(*key));
	}
}

impl TrackState {
	/// The copy serving the cached group `key`, if the cache holds it.
	pub(super) fn cached_handle(&self, key: u64) -> Option<group::Handle> {
		self.lookup.get(&key).map(|slot| slot.serving().clone())
	}

	/// See [`Consumer::owed_from`].
	fn owed_from(&self, key: u64, from: u64) -> Option<u64> {
		if self.dropped.contains(&key) {
			return None;
		}
		match self.cached_handle(key) {
			Some(group) if group.is_aborted() || group.is_finished() => None,
			// Still arriving, even below the start: an older subscription's group a reader drains.
			Some(group) => Some(from.max(u64::try_from(group.committed()).unwrap_or(u64::MAX))),
			// Below the start, or past what its subscription feeds, only a fetch still waiting
			// on it is owed.
			None if self.start.key().is_some_and(|start| key < start) || !self.fed.covers(key) => {
				self.fills.read().awaits(key).then_some(from)
			}
			// Arrived and since let go, or a gap the live feed gave up on.
			None if self.arrivals.covers(key..key.saturating_add(1)) => None,
			None => Some(from),
		}
	}

	/// The head lent for group `key`, taken; see [`Consumer::lend_head`].
	fn take_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.lent.lock().unwrap_or_else(PoisonError::into_inner).take(key)
	}

	/// The head lent for group `key`, left for an arrival that can adopt it.
	fn peek_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.lent.lock().unwrap_or_else(PoisonError::into_inner).peek(key)
	}

	/// Hold `head` for group `key` until it arrives, or return the copies of it already
	/// cached, to adopt it with this state's lock released; see [`Consumer::lend_head`].
	fn lend(&self, key: u64, head: &Arc<group::Head>) -> Vec<group::Handle> {
		// Under the caller's read guard, so the group cannot arrive before the loan is held.
		// Held even when copies are cached: one arriving to displace them once the guard is
		// released, before they adopt the head, takes the loan as it lands.
		(self.lent.lock().unwrap_or_else(PoisonError::into_inner)).lend(key, head, &self.cache);
		(self.lookup.get(&key)).map_or_else(Vec::new, |slot| slot.copies().cloned().collect())
	}

	/// Drop the loan for `key` once a cached copy holds that group from its first frame:
	/// nothing displaces that copy, so the loan has nothing left to complete.
	fn settle_loan(&self, key: u64) {
		if self.covering_group(key, 0).is_some() {
			self.take_lent(key);
		}
	}

	/// How many keys just below `key` the publisher declared it never produced: the skip
	/// run that ends at `key`, as a moq-transport Prior Group ID Gap names it.
	fn skipped_below(&self, key: u64) -> u64 {
		let Some(below) = key.checked_sub(1) else {
			return 0;
		};
		match self.drops.get_key_value(&below) {
			Some((run, Hole::Skip)) => key - run.start,
			_ => 0,
		}
	}
}

impl TrackState {
	/// Stop serving fills once the last producer left, under the track's lock (then the fills'
	/// lock, as everywhere), so a reader the same change wakes finds no handler to wait on.
	fn release_fills(&mut self) {
		self.fills.lock().release();
	}

	/// The upstream's answer to the live join `min` through `end`, recorded after join tick
	/// `since` under a budget at least as wide as the reader's `budget`, capped by the cache
	/// ceiling as the copy's own ask is.
	fn join_answer(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<&JoinAnswer> {
		let answer = self.join_answers.get(&(min, end))?;
		// Judged as asked: the copy asks a join capped by its cache ceiling, so a reader wanting
		// more is still placed by an answer to that cap. Nothing wider is ever asked.
		let budget = clamp_max_delay(budget, self.demand_bound());
		(answer.tick > since && budget <= answer.budget).then_some(answer)
	}

	/// Whether only its upstream's answer places a reader's live join here: a lite-07 copy
	/// whose session may still ask, until its end is reached with its tail settled. A publisher
	/// may answer a range as late as the track's end, so an end alone leaves the join to its
	/// answer, and a read waits on it for exactly as long as it cannot end.
	fn joins_answered(&self) -> bool {
		self.answers_joins
			&& match &self.outcome {
				Outcome::Open => true,
				Outcome::Ending(_) => !self.is_complete(),
				Outcome::Sealed(_) | Outcome::Dropped { .. } | Outcome::Aborted { .. } => false,
			}
	}

	/// [`Holdings::containing`] on a lite-07 copy, which holds only part of the track, for a
	/// reader within `budget`. It places a time only where it can prove what its upstream would
	/// answer: at a group held there, at a group held before it once every key between is
	/// given up for this reader (a GROUP's Previous Start links the two, and a whole group's
	/// GROUP_END gives up the starts inside its span, so it alone proves every time there),
	/// or at its End once the time is past that span, before every group
	/// once every key through it is, or where its upstream answered a range asked from that
	/// time. A stale drop is given up only for a reader within the budget it was judged under:
	/// a wider one may still get that group, as for an answer.
	/// Anything else is unknown, and the reader's session asks its upstream for it (see
	/// [`Subscriber::asks`]): a group held after the time says nothing of one between.
	fn containing_received(&self, time: u64, budget: Duration) -> Containing {
		let held = self.lookup.range(..=time).next_back();
		// An open group's End may yet land at or before the time, so only a frame past it, or
		// the group finishing, proves the group reaches it: an aborted copy may have lost its End.
		if let Some((&key, slot)) = held
			&& (key == time || slot.places(time))
			&& self.given_up_for(Self::past_span(key, slot)..time.saturating_add(1), budget)
		{
			return Containing::At(slot.reached(key, time));
		}
		if let Some(placed) = (self.time_starts.get(&time)).and_then(|reported| reported.containing(time)) {
			return placed;
		}
		match held {
			None if self.given_up_for(0..time.saturating_add(1), budget) => Containing::Before,
			_ => Containing::Unknown,
		}
	}

	/// The first key past the group held at `key` that its own End does not give up: its End
	/// once whole, even after the skip its GROUP_END recorded expired, else the next key.
	fn past_span(key: u64, slot: &Slot) -> u64 {
		let next = key.saturating_add(1);
		slot.end().map_or(next, |end| end.max(next))
	}

	/// Whether the range asked from `time` had no group at or before it: the live feed brings
	/// it none of the range's groups there.
	fn answered_empty(&self, time: u64) -> bool {
		(self.time_starts.get(&time)).is_some_and(|reported| reported.containing(time) == Some(Containing::Before))
	}

	/// Whether drops, for whatever reason, cover every key in `keys`. An empty run is covered.
	fn dropped_cover(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty() || self.dropped.get(&keys.start).is_some_and(|run| run.end >= keys.end)
	}

	/// Whether skips and final drops, never a stale one, cover every key in `keys`. An empty run
	/// is covered.
	fn gone_cover(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty() || self.gone.get(&keys.start).is_some_and(|run| run.end >= keys.end)
	}

	/// Whether every key in `keys` is given up for a reader within `budget`: skipped, dropped
	/// for good, or judged stale under at least that budget. Walks the drop runs only when a
	/// stale one lies in `keys`.
	fn given_up_for(&self, keys: ops::Range<u64>, budget: Duration) -> bool {
		self.gone_cover(keys.clone())
			|| (self.dropped_cover(keys.clone())
				&& (self.drops.overlapping(&keys))
					.all(|(_, hole)| hole.stale_budget().is_none_or(|stale| budget <= stale)))
	}

	/// Whether fills answer `subscription`, an [exact bounded](Subscription::exact_bounded)
	/// read, so it needs no subscription upstream: it ends within the
	/// [history reached](Self::reached_end), or the track's own publisher serves fetches.
	fn reached(&self, subscription: &Subscription) -> bool {
		subscription.exact_bounded()
			&& subscription.end().is_some_and(|end| {
				end > 0 && (self.fills_fetches() || self.reached_end().is_some_and(|reached| end <= reached))
			})
	}

	/// Whether this is a track's own publisher's copy with a fill handler, which answers a
	/// fetch's every miss, past its live edge too. A received copy's handler is its session,
	/// which only an accepted copy is known not to be, and a logical track caches nothing.
	pub(super) fn fills_fetches(&self) -> bool {
		self.own_publisher() && self.fills.read().has_handlers()
	}

	/// Whether this is a track's own publisher's copy, which nothing feeds but its producer.
	pub(super) fn own_publisher(&self) -> bool {
		self.routes.is_none() && self.minted() && !self.anchors.received()
	}

	/// Where a range from `start`, below `end` when bounded, starts on this copy, the track's
	/// own publisher's, for a reader told of the keys it misses from `reach` (see
	/// [`Window`](super::subscription::Window)). The span of a group held whole below it holds no
	/// other group's start (see [`group::Producer::finish_at`]): a range inside it starts nowhere,
	/// and one reaching past it starts no earlier than its end.
	fn source_start(&self, start: u64, reach: u64, end: Option<u64>) -> SourceStart {
		let spanned = self.lookup.range(..start).next_back().and_then(|(_, slot)| slot.end());
		if let (Some(end), Some(whole)) = (end, spanned)
			&& whole >= end
		{
			return SourceStart::Empty;
		}
		let floor = spanned.map_or(start, |whole| whole.max(start));
		if self.fills_fetches() {
			return SourceStart::At {
				floor,
				first: Some(floor),
			};
		}
		let keys = (Bound::Included(floor), end.map_or(Bound::Unbounded, Bound::Excluded));
		let first = (self.lookup.range(keys))
			.find(|(_, slot)| slot.is_walked())
			.map(|(key, _)| *key);
		// The keys in range below the first group held, or below its end when a group was appended
		// past it: the ones a reader is told of.
		let until = match (first, end) {
			(Some(first), _) => first,
			(None, Some(end)) if self.max_key.is_some_and(|max| max >= end) => end,
			(None, _) => return SourceStart::At { floor, first },
		};
		// What a reader from `reach` is told below that group. A time start reaching back past
		// every group is told of every key from its time, whatever the source recorded there:
		// answered below its time, it would name a group as containing the time that a reader
		// then waits on, though none does. Otherwise, the first key that is not skipped: a drop,
		// or a key nothing accounts for. Skips coalesce, so the run holding the floor ends there.
		let from = reach.max(floor);
		if from >= until || self.start != FeedStart::Unknown {
			return SourceStart::At { floor, first };
		}
		let named = match from > floor {
			true => from,
			false => self.skip_end(from).unwrap_or(from),
		};
		match named < until {
			true => SourceStart::Named(named),
			false => SourceStart::At { floor, first },
		}
	}

	/// The end, exclusive, of the history this track reached: below the newest key it holds or
	/// its upstream reported, and that group too once it is held whole. The newest group may
	/// still be growing, which only a feed delivers, and a key past it may yet be produced.
	fn reached_end(&self) -> Option<u64> {
		let newest = (self.max_key)
			.max(self.newest_produced)
			.max(self.cache.largest().map(|largest| largest.group))
			.max(self.object_edge.map(|((group, _), _)| group))?;
		let whole = (self.covering_group(newest, 0))
			.is_some_and(|group| group.live_first_frame() == Some(0) && group.is_finished());
		Some(newest.saturating_add(whole.into()))
	}

	/// The upstream publisher's Largest Object, unless a frame or group received since its
	/// report outdates it, even one the cache has since evicted.
	fn object_edge(&self) -> Option<(u64, u64)> {
		let (edge, mark) = self.object_edge?;
		self.cache
			.largest()
			.is_none_or(|largest| largest <= mark)
			.then_some(edge)
	}

	/// Ask for a group past every key written, judged by [`Info::refresh`]: a live join
	/// only when the newest group outweighs the ratio, and either request only once the
	/// newest group is at least the interval old. A request made sooner is deferred until
	/// then, and one made while a request is pending coalesces into it.
	///
	/// Takes the read guard to release it before locking the demand, so the two locks
	/// never nest.
	pub(crate) fn ask(state: kio::Ref<'_, TrackState>, ask: Ask) {
		let Some((at, subscriptions)) = Self::admit(state, ask) else {
			return;
		};
		let mut wakes = subscriptions.lock().refresh(at);
		wakes.wake();
	}

	/// [`Self::ask`] for a [`Subscriber::refresh`] caller, who waits for the request to be
	/// sent and withdraws it by dropping the [`Refreshing`].
	fn request(state: &kio::ConsumerPassive<TrackState>) -> Refreshing {
		let Some((at, subscriptions)) = Self::admit(state.read(), Ask::Refresh) else {
			return Refreshing::done();
		};
		let (requested, mut wakes) = subscriptions.lock().request(at);
		wakes.wake();
		match requested {
			demand::Requested::Done => Refreshing::done(),
			demand::Requested::Waiting(epoch) => Refreshing::waiting(Ticket {
				state: state.clone(),
				subscriptions,
				epoch,
			}),
		}
	}

	/// When a request as `ask` takes effect, if the track's [`Refresh`] lets it ask at all.
	fn admit(state: kio::Ref<'_, TrackState>, ask: Ask) -> Option<(crate::clock::Instant, SubscriptionsLock)> {
		let refresh = state.info.as_ref().map(|info| info.refresh).filter(Refresh::enabled)?;
		let latest = state.latest_group?;
		let slot = state.lookup.get(&latest);
		let ratio = match ask {
			Ask::Join => refresh.ratio,
			// The interval alone judges a request on a track that declares one.
			Ask::Refresh => refresh.ratio.filter(|_| refresh.interval.is_none()),
			Ask::Shed => None,
		};
		if let Some(ratio) = ratio
			&& !slot.is_some_and(|slot| slot.serving().over_refresh(ratio))
		{
			return None;
		}
		let now = state.cache.pool().now_wall();
		let at = match (refresh.interval, slot) {
			// `None` when no instant reaches it.
			(Some(interval), Some(slot)) => slot.arrived.checked_add(interval)?.max(now),
			_ => now,
		};
		Some((at, state.subscriptions.clone()))
	}

	/// A reader of group `key` reached a frame its copy shed: ask for a new group if it is
	/// the newest, regardless of the ratio. An older group's reader moves on to the groups
	/// after it instead.
	pub(super) fn shed_read(state: kio::Ref<'_, TrackState>, key: u64) {
		if state.latest_group == Some(key) {
			Self::ask(state, Ask::Shed);
		}
	}

	/// The starts a first frame of group `key` must fall between: the nearest checked
	/// starts cached on either side, since groups land out of key order, and the
	/// eviction watermark. A group at or below the watermark is late: its floor may be gone,
	/// so the watermark caps it instead.
	///
	/// Usually one group lookup each way; only unstarted or partial neighbors are skipped.
	pub(super) fn neighbors(&self, key: u64) -> Neighbors {
		let bounds = self.bounds.lock().unwrap_or_else(PoisonError::into_inner);
		let below = bounds.range(..key).next_back().map(|(_, start)| *start);
		let above = bounds
			.range((Bound::Excluded(key), Bound::Unbounded))
			.next()
			.map(|(_, start)| *start);
		drop(bounds);
		match self.evicted {
			// The evicted group itself, fetched again, starts where it did.
			Some((evicted, _)) if key == evicted => Neighbors {
				floor: below,
				ceiling: above,
				late: true,
			},
			Some((evicted, start)) if key < evicted => Neighbors {
				floor: below,
				ceiling: Some(above.map_or(start, |above| above.earlier(start))),
				late: true,
			},
			Some((_, start)) => Neighbors {
				floor: Some(below.map_or(start, |below| below.later(start))),
				ceiling: above,
				late: false,
			},
			None => Neighbors {
				floor: below,
				ceiling: above,
				late: false,
			},
		}
	}

	/// Group `key` wrote its first frame: share a just-checked `bound` with its neighbors.
	pub(super) fn first_frame(&self, key: u64, bound: Option<Timestamp>) {
		if let Some(bound) = bound {
			self.share_bound(key, bound);
		}
	}

	/// Record group `key`'s just-checked `start` as a bound for its neighbors. A group
	/// stamped after it left the cache bounds nothing.
	fn share_bound(&self, key: u64, start: Timestamp) {
		if self.lookup.get(&key).and_then(Slot::bound) != Some(start) {
			return;
		}
		self.bounds
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(key, start);
	}

	/// Take group `key` out of the cache, raising the eviction watermark to its start.
	fn uncache(&mut self, key: u64) -> Option<Slot> {
		// Judged while the slot still shows whether a copy of it finished.
		self.retire_cut();
		let slot = self.remove_slot(key)?;
		// Its copies may live on for their holders, but no longer as the live edge, nor held,
		// pinned, or kept in a floor.
		for group in slot.copies() {
			group.cache_leave_edge();
			for mark in cache::Mark::ALL {
				group.cache_mark(mark, false);
			}
		}
		if let Some(start) = slot.bound()
			&& self.evicted.is_none_or(|(evicted, _)| key > evicted)
		{
			self.evicted = Some((key, start));
		}
		Some(slot)
	}

	/// Evict cached group `key` to pay the pool's debt. A group the live feed delivered, or
	/// one a fill holds for its reader, is lost to the cache, so a reader yet to take it asks
	/// again while a fill could hold it; an expired one is stale for every reader instead.
	fn evict_for_debt(&mut self, key: u64) {
		let slot = self.lookup.get(&key).expect("a cached group");
		let (size, fed) = (slot.cache_size(), slot.visible);
		if fed {
			self.lose(key, size);
		}
		let holders = self.fill_holds.holders(key).to_vec();
		self.evict_group(key, group::Abort::Evicted);
		// Judged once its own hold is gone: whether it fits beside the pins and the other
		// holds. Kept on each fill that held it, for its readers to read when they find the
		// eviction, where neither a grace nor a debt forgets it.
		if !holders.is_empty() && !self.cache.pool().hold_room(size) {
			let fills = self.fills.read();
			for id in holders {
				fills.unfit(id, key);
			}
		}
	}

	/// Record live group `key`, of `size` bytes, as lost to the cache, so a reader yet to take
	/// it asks again while a fill could hold it.
	fn lose(&mut self, key: u64, size: u64) {
		let now = self.cache.pool().now_wall();
		self.lost.expire(now, self.arrival_grace());
		self.lost.evicted(key, now, size);
		// Paid out of what letting the group go frees, by whatever let it go.
		let billed = self.lost.len() as u64 * miss::LOST_OVERHEAD;
		let before = self.lost_bill.size();
		match billed.checked_sub(before) {
			Some(grown) => self.lost_bill.add_paid(grown),
			None => self.lost_bill.sub(before - billed),
		}
	}

	/// [`Self::uncache`] a servable group to free the cache and abort it with `abort`, recording
	/// it for the readers that judged it cached to judge again.
	fn evict_group(&mut self, key: u64, abort: impl Into<group::Abort>) {
		self.let_go(key).abort(abort);
	}

	/// [`Self::uncache`] a servable group without failing it, recording it for the readers that
	/// judged it cached to judge again: a reader holding it reads on.
	fn let_go(&mut self, key: u64) -> Slot {
		let slot = self.uncache(key).expect("a cached group");
		self.depart(key, &slot);
		if let Some(end) = slot.end()
			&& let Some(from) = key.checked_add(1)
			&& end > from
		{
			self.skip_groups(from..end);
		}
		let landed = self
			.inboxes
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.evicted(key, slot.cached);
		if landed {
			self.evictions += 1;
		}
		slot
	}

	/// Whether held group `key` outlived the track's max age by its own arrival here with
	/// nothing that would ever judge it against the publisher's live edge: no subscription feeds
	/// this copy past it, it has no timed end, and no successor arrived. Upstream may since have
	/// moved on, so the group expires from new lookups into a miss rather than this copy
	/// answering `Old` for it. Judged for a lookup made at `opened`: a group that arrived since
	/// may be the answer to it, so it stays, as does one a fill holds for a reader that has yet
	/// to take it.
	///
	/// Only a copy whose wire answers a range by its start can ask for the group again: over an
	/// older wire, a subscription starts at the latest group, so a miss would lose it instead.
	fn unfed_expired(&self, key: u64, opened: crate::clock::Instant) -> bool {
		let (Some(slot), Some(bound)) = (self.lookup.get(&key), self.max_age_bound()) else {
			return false;
		};
		self.anchors == Anchors::Wire
			&& slot.arrived < opened
			&& slot.finished_whole()
			&& !self.fed.feeds_from(key)
			&& self.aged(slot.arrived, bound)
			&& self.ended_at(key).is_none()
			&& self.arrival(key, &Servable::ALL).is_none()
			&& self.departed_above(key, &Servable::ALL, None).is_none()
			&& !self.fill_held(key)
	}

	/// Let group `key` go if [`Self::unfed_expired`] still holds, a live one as lost to the
	/// cache, as an eviction does, but without failing it: a reader holding it reads on.
	/// Returns whether it did.
	fn expire_unfed(&mut self, key: u64, opened: crate::clock::Instant) -> bool {
		if !self.unfed_expired(key, opened) {
			return false;
		}
		let slot = self.lookup.get(&key).expect("a cached group");
		if slot.visible {
			self.lose(key, slot.cache_size());
		}
		self.let_go(key);
		true
	}

	/// The account leading to the track to take [`Self::expire_unfed`] on, once it is due: its
	/// lock is taken only then.
	fn expiring(&self, key: u64, opened: crate::clock::Instant) -> Option<Arc<cache::Track>> {
		self.unfed_expired(key, opened).then(|| self.cache.clone())
	}

	/// [`Self::expire_unfed`] on the track `cache` accounts for, which [`Self::expiring`] found
	/// due. Call with no lock held: reaching the track takes its lock. Returns whether the group
	/// left the cache, which a closed track's never does: nothing could ask for it again.
	fn expire(cache: Option<Arc<cache::Track>>, key: u64, opened: crate::clock::Instant) -> bool {
		let Some(track) = cache.and_then(|cache| cache.track()) else {
			return false;
		};
		let Ok(mut track) = track.write() else {
			return false;
		};
		let expired = track.expire_unfed(key, opened);
		let deferred = track.deferred();
		drop(track);
		deferred.wake();
		expired
	}

	/// Record live group `key`, which the cache let go of, for the groups below it: the
	/// lowest one gone between two cached groups shadows any above it.
	fn depart(&mut self, key: u64, slot: &Slot) {
		if !slot.is_shown() {
			return;
		}
		if let Some(latest) = slot.group.latest()
			&& self.departed_edge.is_none_or(|edge| (key, latest) > edge)
		{
			self.departed_edge = Some((key, latest));
		}
		let below = self.lookup.range(..key).next_back().map_or(0, |(&below, _)| below + 1);
		if self.departed.range(below..key).next().is_some() {
			return;
		}
		self.forget_departed_above(key);
		let start = self.started_at(slot);
		self.departed.insert(
			key,
			Departed {
				arrived: slot.arrived,
				start,
			},
		);
	}

	/// Forget the group gone between `key` and the next cached group: one at or below `key`
	/// shadows it now.
	fn forget_departed_above(&mut self, key: u64) {
		let Some(from) = key.checked_add(1) else {
			return;
		};
		let above = self.lookup.range(from..).next().map(|(&above, _)| above);
		let shadowed = match above {
			Some(above) => self.departed.range(from..above).next(),
			None => self.departed.range(from..).next(),
		};
		if let Some((&shadowed, _)) = shadowed {
			self.departed.remove(&shadowed);
		}
	}

	/// The live group gone just above `key` in `servable`, when the cache let it go below
	/// `held`, the next one it holds there: still `key`'s immediate successor.
	fn departed_above(&self, key: u64, servable: &Servable, held: Option<u64>) -> Option<(u64, &Departed)> {
		let from = key.checked_add(1)?;
		let mut gone = match held {
			Some(held) => self.departed.range(from..held),
			None => self.departed.range(from..),
		};
		gone.find(|(gone, _)| servable.contains(**gone))
			.map(|(&gone, record)| (gone, record))
	}

	/// `keys` cut below each live group `servable` holds that the cache let go of inside it: a
	/// group that landed late bounds the keys below it by its own arrival, so each piece shares
	/// one successor and is judged by its newest key. One piece when none lies inside.
	fn split_at_departed<'a>(
		&'a self,
		keys: ops::Range<u64>,
		servable: &'a Servable,
	) -> impl Iterator<Item = ops::Range<u64>> + 'a {
		let from = keys.start.saturating_add(1);
		let inside = (from < keys.end).then(|| self.departed.range(from..keys.end));
		let mut start = keys.start;
		(inside.into_iter().flatten())
			.map(|(&gone, _)| gone)
			.filter(|&gone| servable.contains(gone))
			.chain(std::iter::once(keys.end))
			.map(move |end| {
				let piece = start..end;
				start = end;
				piece
			})
	}

	/// [`Self::uncache`] a group that another copy displaces rather than one that ends, so a
	/// teardown still ends the copies its readers hold.
	fn displace(&mut self, key: u64) {
		if let Some(slot) = self.uncache(key) {
			for group in slot.copies() {
				self.detach(group);
			}
		}
	}

	/// Keep `group` for a teardown to end, though the cache does not hold it.
	fn detach(&mut self, group: &group::Handle) {
		self.detached.push(group.detach());
		if self.detached.len() > 2 * self.detached_kept {
			self.detached.retain(|copy| copy.writing().is_some());
			self.detached_kept = self.detached.len();
		}
	}

	/// Record keys the upstream publisher gave up, with why. A skip is final and the
	/// most authoritative verdict, so a drop never replaces one; see [`Self::skip_groups`].
	/// Returns the runs recorded.
	fn drop_groups(&mut self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		let mut runs = RangeSet::new();
		// Nothing at or past the end exists to give up, and a reader would ask for it again.
		let groups = match hole {
			Hole::Skip => groups,
			_ => groups.start..groups.end.min(self.final_key().unwrap_or(u64::MAX)),
		};
		if groups.is_empty() {
			return runs;
		}
		runs.insert(groups.clone());
		if hole != Hole::Skip {
			for (run, given) in self.drops.overlapping(&groups) {
				if *given == Hole::Skip {
					runs.remove(run.clone());
				}
			}
		}
		self.cache.wakes().arrived(groups);
		for run in runs.iter() {
			self.change_drops(run.clone(), Some(hole.clone()));
		}
		runs
	}

	/// The parts of `groups` the publisher declared skipped: a cost in the skipped runs it
	/// overlaps, not its length.
	fn skipped_in(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		if groups.is_empty() {
			return RangeSet::new();
		}
		self.drops
			.overlapping(&groups)
			.filter(|(_, hole)| matches!(hole, Hole::Skip))
			.map(|(run, _)| run.start.max(groups.start)..run.end.min(groups.end))
			.collect()
	}

	/// Whether the publisher declared `key` skipped: never produced, which is final.
	fn skipped(&self, key: u64) -> bool {
		self.drops.get(&key).is_some_and(|hole| *hole == Hole::Skip)
	}

	/// The exclusive end of the run at `key` that no group will fill: one the publisher
	/// declared skipped, or with `dropped`, also one given up for good. A stale drop is not:
	/// a wider budget takes it back.
	fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		let (run, hole) = self.drops.get_key_value(&key)?;
		let gone = match hole {
			Hole::Skip => true,
			Hole::Drop | Hole::Old { .. } => dropped && hole.stale_budget().is_none(),
		};
		gone.then_some(run.end)
	}

	/// The runs of `keys` outside every whole group's span, where a group may still start:
	/// none starts inside one (see [`Self::span_end`]).
	fn outside_spans(&self, keys: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		let mut runs = Vec::new();
		let mut at = keys.start;
		while at < keys.end {
			// A whole group's span may run past the rest of `keys`.
			at = self.span_end(at).max(at);
			if at >= keys.end {
				break;
			}
			// The next span starts just past the next group held whole.
			let next = self
				.lookup
				.range(at..keys.end)
				.find_map(|(key, slot)| slot.end().filter(|end| *end > key + 1).map(|_| key + 1))
				.unwrap_or(keys.end);
			if at < next {
				runs.push(at..next);
			}
			at = next;
		}
		runs
	}

	/// Where a run of starts up to the exclusive `end` ends once it takes in the rest of the
	/// span of the group it reaches into: no other group starts inside a whole group's span,
	/// from its start to its end (see [`group::Producer::finish_at`]). `end` itself when the
	/// group starting below it is not held whole.
	fn span_end(&self, end: u64) -> u64 {
		match self.lookup.range(..end).next_back() {
			Some((_, slot)) => slot.end().map_or(end, |whole| whole.max(end)),
			None => end,
		}
	}

	/// When the latest group cached at `keys` landed here, `None` when none is.
	fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		self.lookup.range(keys).map(|(_, slot)| slot.arrived).max()
	}

	/// One past the declared skip run holding `key`, if `key` was declared skipped.
	fn skip_end(&self, key: u64) -> Option<u64> {
		match self.drops.get_key_value(&key) {
			Some((run, Hole::Skip)) => Some(run.end),
			_ => None,
		}
	}

	/// Skip `groups`, replacing any drop of them, final or stale: "never produced" is the most
	/// authoritative verdict on a key. A reader a drop already ended stays ended, and a relay
	/// forwards the skip over the drop it reported. A cached group no copy finished whole (one
	/// still arriving, given up, or cut short by its transport) is superseded: its copies end
	/// with [`StreamError::Skip`] and leave the cache. One a copy finished whole is never
	/// overwritten, since it was produced after all. Returns the cached keys left alone. See
	/// [`group::Producer::skip`].
	fn skip_groups(&mut self, groups: ops::Range<u64>) -> RangeSet<u64> {
		let mut cached = RangeSet::new();
		if groups.is_empty() {
			return cached;
		}
		let mut left = RangeSet::new();
		left.insert(groups.clone());
		let mut superseded = Vec::new();
		for (&key, slot) in self.lookup.range(groups.clone()) {
			let Some(end) = key.checked_add(1) else {
				continue;
			};
			match slot.finished_whole() {
				true => {
					left.remove(key..end);
					cached.insert(key..end);
				}
				false => superseded.push(key),
			}
		}
		for key in superseded {
			if let Some(slot) = self.uncache(key) {
				slot.abort(Error::Stream(StreamError::Skip));
			}
		}
		// Already skipped: nothing changes, so no reader rescans.
		for (run, hole) in self.drops.overlapping(&groups) {
			if *hole == Hole::Skip {
				left.remove(run.clone());
			}
		}
		for run in left.iter().cloned().collect::<Vec<_>>() {
			self.drop_groups(run, Hole::Skip);
		}
		cached
	}

	/// Settle an append at `key`: skip every key below it that this track's own
	/// publisher never produced or dropped, from just past its previous append (or 0 before the
	/// first, even when groups were created earlier), since appending says it will not go back.
	/// A drop given there stays a drop.
	///
	/// A reader asking from the oldest group is owed every key from 0, so a time-keyed track
	/// whose first group starts at its wall-clock time would otherwise leave it waiting on keys
	/// no one will produce. A received copy records nothing it produced, so it skips nothing
	/// before its first append.
	fn appended(&mut self, key: u64) {
		// The append's own group is in `produced` already.
		self.skip_to(key);
		self.appended = key.checked_add(1);
		if let Some(appended) = self.appended {
			self.produced.remove(0..appended);
		}
	}

	/// Once no [`Requests`] handle is left to create them, skip the keys below the newest group
	/// this track's own publisher never produced, except those a fill already taken still
	/// answers, but `ending`'s, a fill closing now: its end does this again. Whether it skipped
	/// any. Read first, so a call with nothing to skip never flags the state modified and wakes
	/// its readers.
	fn skip_unclaimed(state: &mut kio::Mut<'_, Self>, fills: &fill::FillState, ending: Option<u64>) -> bool {
		if fills.has_handlers() || !state.own_publisher() {
			return false;
		}
		let skips = state.unproduced(fills.taken(ending));
		for run in skips.iter() {
			state.settle_run(run.clone());
		}
		!skips.is_empty()
	}

	/// The keys below the newest group this track's own publisher never produced, skipped, or
	/// gave up, from just past its previous append or skip (or 0), outside `covered`: what a
	/// [`Requests`] handle could still create there.
	fn unproduced(&self, covered: RangeSet<u64>) -> RangeSet<u64> {
		let mut left = RangeSet::new();
		let from = self.appended.unwrap_or(0);
		// A declared end changes nothing: no writer is left to create below the newest group.
		let Some(max) = self.max_key else {
			return left;
		};
		if from >= max {
			return left;
		}
		left.insert(from..max);
		for run in self.produced.iter().chain(covered.iter()) {
			left.remove(run.clone());
		}
		for (run, _) in self.drops.overlapping(&(0..max)) {
			left.remove(run.clone());
		}
		left
	}

	/// Skip every key below `end` this track's own publisher never produced, skipped, or
	/// dropped, from just past its previous append (or 0 before the first): a gap appended at
	/// the head. A drop given there stays a drop: settling the head says nothing new of a key
	/// the publisher already named. A group created at or past `end` stays produced, for an
	/// append that must pass it.
	fn skip_to(&mut self, end: u64) {
		let own = (!self.anchors.received()).then_some(0);
		let Some(from) = self.appended.or(own) else {
			return;
		};
		if from >= end {
			return;
		}
		let mut left = RangeSet::new();
		left.insert(from..end);
		for run in self.produced.iter() {
			left.remove(run.clone());
		}
		for (run, _) in self.drops.overlapping(&(from..end)) {
			left.remove(run.clone());
		}
		for run in left.iter().cloned().collect::<Vec<_>>() {
			self.settle_run(run);
		}
		self.produced.remove(0..end);
		self.appended = Some(end);
		if let Some(span) = &mut self.dropped_span {
			span.start = span.start.max(end);
			if span.is_empty() {
				self.dropped_span = None;
			}
		}
	}

	/// Skip `run`, which this track's own publisher never produced, skipped, or dropped,
	/// except inside `dropped_span`, where it is a drop: a fill's drop there the cache forgot
	/// keeps the verdict it had.
	fn settle_run(&mut self, run: ops::Range<u64>) {
		let lost = match &self.dropped_span {
			Some(span) => span.start.max(run.start)..span.end.min(run.end),
			None => run.end..run.end,
		};
		if lost.is_empty() {
			self.give_up_run(run, &Hole::Skip);
			return;
		}
		self.give_up_run(run.start..lost.start, &Hole::Skip);
		self.give_up_run(lost.clone(), &Hole::Drop);
		self.give_up_run(lost.end..run.end, &Hole::Skip);
	}

	fn give_up_run(&mut self, run: ops::Range<u64>, hole: &Hole) {
		if run.is_empty() {
			return;
		}
		match hole {
			Hole::Skip => {
				self.skip_groups(run);
			}
			_ => {
				self.drop_groups(run, hole.clone());
			}
		}
	}

	/// Record that this track's own publisher dropped `groups` through a fill, widening
	/// `dropped_span` over them.
	fn record_lost(&mut self, groups: ops::Range<u64>) {
		if self.anchors.received() {
			return;
		}
		let start = self
			.appended
			.map_or(groups.start, |appended| groups.start.max(appended));
		if start >= groups.end {
			return;
		}
		self.dropped_span = Some(match self.dropped_span.take() {
			Some(span) => span.start.min(start)..span.end.max(groups.end),
			None => start..groups.end,
		});
	}

	/// Forget every run held as stale, and every run the replaced subscription dropped for
	/// itself alone; see [`Producer::supersede_stale`].
	fn supersede_stale(&mut self) -> RangeSet<u64> {
		self.lost.forget_dropped();
		let stale: RangeSet<u64> = self
			.drops
			.iter()
			.filter(|(_, hole)| hole.stale_budget().is_some())
			.map(|(run, _)| run.clone())
			.collect();
		for run in stale.iter() {
			self.change_drops(run.clone(), None);
		}
		stale
	}

	/// Keep the change index aligned with the range map, including the neighbours an
	/// insertion coalesces and the two pieces a removal can leave.
	fn change_drops(&mut self, groups: ops::Range<u64>, hole: Option<Hole>) {
		// A group skipped never arrives to take the head lent for it. A drop, stale or not, can
		// still be followed by the group, so its loan stands until the pool reclaims it.
		if hole == Some(Hole::Skip) {
			let lent = self.lent.get_mut().unwrap_or_else(PoisonError::into_inner);
			lent.retain(|key| !groups.contains(&key));
			self.cache.skip_largest(&groups);
		}
		if hole.as_ref().is_none_or(|hole| hole.stale_budget().is_none())
			&& self
				.drops
				.overlapping(&groups)
				.any(|(_, held)| held.stale_budget().is_some())
		{
			self.stale_revision += 1;
		}
		let mut affected = groups.start.saturating_sub(1)..groups.end.saturating_add(1);
		let old: Vec<_> = self.drops.overlapping(&affected).map(|(run, _)| run.clone()).collect();
		for run in &old {
			self.drops_changes.remove(run.start);
			affected.start = affected.start.min(run.start);
			affected.end = affected.end.max(run.end);
		}
		// Whole-map lengths: a coalesced run can span many expiry entries, which a count over
		// the affected span would scan on every change.
		let entries =
			|state: &Self| state.drops.len() as u64 * RUN_OVERHEAD + state.drops_born.len() as u64 * BORN_OVERHEAD;
		let before = entries(self);
		match hole {
			Some(hole) => {
				match hole.stale_budget() {
					Some(_) => self.gone.remove(groups.clone()),
					None => self.gone.insert(groups.clone()),
				}
				self.drops.insert(groups.clone(), hole);
				self.dropped.insert(groups.clone());
				let max_ticks = self.cache.pool().expiry_ticks();
				if max_ticks != u64::MAX {
					// Rounded up to a quarter of the window, so a run is forgotten no sooner
					// than the window after it was given up.
					let quarter = (max_ticks / 4).max(1);
					let now = self.cache.pool().now();
					let expires = (now / quarter)
						.saturating_add(1)
						.saturating_mul(quarter)
						.saturating_add(max_ticks);
					self.drops_born.insert(groups, expires);
					self.drops_oldest = Some(self.drops_oldest.map_or(expires, |oldest| oldest.min(expires)));
				}
			}
			None => {
				self.drops.remove(groups.clone());
				self.dropped.remove(groups.clone());
				self.gone.remove(groups.clone());
				self.drops_born.remove(groups);
			}
		}
		for (run, _) in self.drops.overlapping(&affected) {
			self.drops_changes.insert(run.clone());
		}
		let after = entries(self);
		if after > before {
			self.drops_bill.add(after - before);
		} else {
			self.drops_bill.sub(before - after);
		}
		self.drops_revision += 1;
		self.retire_cut();
	}

	/// Whether a run of the drop set may have outlived the pool's expiry window by `now`.
	fn drops_expired(&self, now: u64) -> bool {
		self.drops_oldest.is_some_and(|expires| now >= expires)
	}

	/// Forget the runs of the drop set given up longer than the pool's expiry window before
	/// `now`: their keys are unknown again to a reader that never judged them, as a shed run's
	/// are. Walks the set only once
	/// its oldest run is due, which a quarter of the window separates from the next.
	fn expire_drops(&mut self, now: u64) {
		if !self.drops_expired(now) {
			return;
		}
		let kept = self.kept_drops();
		let expired: Vec<_> = self
			.drops_born
			.iter()
			.filter(|(run, expires)| now >= **expires && run.start < kept && !self.pins_drops(run.start))
			.map(|(run, _)| run.start..run.end.min(kept))
			.collect();
		for run in expired {
			self.forget_drops(run);
		}
		self.drops_oldest = self
			.drops_born
			.iter()
			.filter(|(run, _)| run.start < kept && !self.pins_drops(run.start))
			.map(|(_, expires)| *expires)
			.min();
	}

	/// Whether the dropped run holding `key` lies directly above a group a local track still
	/// caches, which keeps it: forgetting it would read like evicted groups between two held
	/// ones, a gap its publisher never left. Each cached group keeps at most one run, until it
	/// leaves (see [`Self::remove_slot`]). A received copy keeps none, since upstream answers
	/// for what it forgets.
	fn pins_drops(&self, key: u64) -> bool {
		!self.anchors.received()
			&& self
				.dropped
				.get(&key)
				.and_then(|run| run.start.checked_sub(1))
				.is_some_and(|below| self.lookup.contains_key(&below))
	}

	/// Where the runs a reclaim may forget end: every run on a received copy, whose tail
	/// decides its end, but only those below a local track's edge, since one above it is what
	/// lets its declared end be reached (see [`Self::reaches`]). A local producer gives up only
	/// what it chose to. A closed track keeps them until its last handle frees the state.
	fn kept_drops(&self) -> u64 {
		match self.anchors.received() {
			true => u64::MAX,
			false => self.next_key(),
		}
	}

	/// The runs in `runs` below [`Self::kept_drops`] were kept and are now reclaimable: date
	/// the oldest of them, which the expiry scan skipped, so the next scan finds it.
	fn rearm_drops(&mut self, runs: ops::Range<u64>) {
		let runs = runs.start..runs.end.min(self.kept_drops());
		if runs.is_empty() {
			return;
		}
		let due = self.drops_born.overlapping(&runs).map(|(_, expires)| *expires).min();
		if let Some(due) = due {
			self.drops_oldest = Some(self.drops_oldest.map_or(due, |oldest| oldest.min(due)));
		}
	}

	/// Forget the lowest runs of the drop set until the debt is paid or `cap` bytes are
	/// freed, returning the bytes freed. Their keys are unknown again to a reader that never
	/// judged them, which judges them by its budget or fills them by range; one that did keeps
	/// its verdict.
	fn shed_drops(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		let kept = self.kept_drops();
		// Past the runs found kept, so each is skipped once.
		let mut from = 0;
		while self.debt > 0 && paid < cap && from < kept {
			let Some(run) = self
				.dropped
				.overlapping(&(from..kept))
				.find(|run| !self.pins_drops(run.start))
				.and_then(|run| self.drops.overlapping(run).next())
				.map(|(run, _)| run.start..run.end.min(kept))
			else {
				break;
			};
			from = run.start;
			let billed = self.drops_bill.size();
			self.forget_drops(run);
			let freed = billed.saturating_sub(self.drops_bill.size());
			self.debt -= freed.min(self.debt);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// Forget `run` of the drop set to reclaim it, accounting it in the arrivals as an evicted
	/// group stays: the publisher accounted for it, so neither the tail nor a reader waits on
	/// it again, and a reader that never judged it asks a fill or judges it by its budget.
	///
	/// On a copy whose wire names every start, the run alone is accounted, since a gap below it
	/// is still owed, and the arrivals' own bound covers what that adds. Otherwise a reclaim
	/// never adds a run to the arrivals, so forgetting a flood of fragments costs nothing there:
	/// a run touching no accounted one takes the gap below it too, given up early as a fold
	/// would. Nothing below the tail's floor is accounted, since nothing waits on it and
	/// accounting it would lower the floor onto gaps nobody waited for. Without a declared start
	/// the lowest arrival stands in for that floor, which a lower one still moves down, so a run
	/// reaching it extends it down instead: that opens no gap. A proven copy never folds a gap,
	/// so a skip it left unaccounted under the floor would hold a reader reaching there, such
	/// as an oldest read, forever: it accounts that skip's keys alone instead, leaving the lowest
	/// arrival where the feed began, so the floor stays put and the reader's fill settles them.
	/// Only a skip, which is final: a newer upstream subscription judges a drop there afresh.
	fn forget_drops(&mut self, run: ops::Range<u64>) {
		// Read before the drop set forgets which keys were skipped.
		let skipped = match self.proven {
			true => self.skipped_in(run.start..run.end.min(self.tail_floor())),
			false => RangeSet::new(),
		};
		self.change_drops(run.clone(), None);
		self.forgotten.record(run.clone());
		self.account_given(run, &skipped);
	}

	/// Account `run`, which the publisher accounted for without a group, in the arrivals as
	/// [`Self::forget_drops`] says, with `skipped`, the skips under the tail's floor it holds.
	fn account_given(&mut self, run: ops::Range<u64>, skipped: &RangeSet<u64>) {
		let floor = self.tail_floor();
		let reaches = self.start == FeedStart::Unknown
			&& self
				.arrivals
				.lowest()
				.is_some_and(|lowest| run.start < lowest && lowest <= run.end);
		let start = if reaches { run.start } else { run.start.max(floor) };
		// The highest accounted run starting at or below the run's end touches it when it ends
		// at or past its start; otherwise it is the run below.
		let start = match self.arrivals.end_below(run.end) {
			_ if start >= run.end => run.end,
			Some(end) if end >= start => start,
			_ if self.proven => start,
			below => below.map_or(floor, |end| end.max(floor)),
		};
		// A skip reaching the run joins it in one insertion: inserted alone at the arrivals'
		// bound, it would be the lowest run, forgotten at once with every key under it.
		let mut under: Vec<_> = skipped.iter().cloned().collect();
		let mut joined = start;
		while start < run.end
			&& let Some(skip) = under.pop_if(|skip| skip.end >= joined)
		{
			joined = joined.min(skip.start);
		}
		if start < run.end {
			under.push(joined..run.end);
		}
		if under.is_empty() {
			return;
		}
		let now = self.cache.pool().now_wall();
		// Only a first run takes this as the age of the gap below it, which nothing opened yet:
		// the tail's, so an end already reached stays reached.
		let since = self
			.outcome
			.end()
			.and_then(|end| end.tail.pending())
			.map_or(now, |tail| tail.min(now));
		for keys in under {
			// Only the keys from the start of the run itself move the lowest arrival.
			self.arrivals.account_under(keys.clone(), start, since);
			self.cache.wakes().arrived(keys);
		}
		self.bill_arrivals();
	}

	/// Account `run`, which the upstream subscription dropped for itself alone: an ordered
	/// read need not wait on those keys, and a reader still owed one asks for history.
	fn account_dropped(&mut self, run: ops::Range<u64>) {
		self.account_given(run.clone(), &RangeSet::new());
		// Nothing at or past the end exists to ask for.
		let run = run.start..run.end.min(self.final_key().unwrap_or(u64::MAX));
		if run.is_empty() {
			return;
		}
		let now = self.cache.pool().now_wall();
		self.lost.expire(now, self.arrival_grace());
		self.lost.dropped(run.clone(), now);
		self.bill_lost();
		self.cache.wakes().arrived(run);
	}

	/// Remove an aborted slot: like an evicted group, it leaves nothing behind, and one given
	/// up for now is lost to the cache as an evicted one is, so the readers that judged it
	/// cached judge it again.
	fn reclaim_aborted(&mut self, key: u64) {
		if let Some(slot) = self.uncache(key)
			&& slot.is_abandoned()
		{
			if !slot.is_settled() {
				self.cut = Some(match self.cut.take() {
					Some(cut) => (*cut.start()).min(key)..=(*cut.end()).max(key),
					None => key..=key,
				});
			}
			let now = self.cache.pool().now_wall();
			self.lost.expire(now, self.arrival_grace());
			// Its frames are gone, so it holds nothing a fill could not hold again.
			self.lost.evicted(key, now, 0);
			self.bill_lost();
			let landed = (self.inboxes.get_mut().unwrap_or_else(PoisonError::into_inner)).evicted(key, slot.cached);
			if landed {
				self.evictions += 1;
			}
		}
	}

	/// Why `key` was given up, if it was.
	fn given_up(&self, key: u64) -> Option<Error> {
		self.drops.get(&key).map(|hole| Error::Stream(hole.error()))
	}

	/// Whether a Producer was minted, committed or not.
	fn minted(&self) -> bool {
		matches!(self.publication, Publication::Staged | Publication::Published)
	}

	/// A dynamic handler took the request.
	fn claim(&mut self) {
		self.publication = Publication::Claimed;
	}

	/// Mint the Producer, holding waiting subscribers until [`Self::commit`].
	fn stage(&mut self, info: Info) {
		self.publication = Publication::Staged;
		self.install(info);
	}

	/// Resolve waiting subscribers with what the minted Producer wrote.
	fn commit(&mut self) {
		debug_assert_eq!(self.publication, Publication::Staged, "only a staged track commits");
		self.publication = Publication::Published;
	}

	/// Mint the Producer and resolve waiting subscribers at once.
	fn publish(&mut self, info: Info) {
		self.publication = Publication::Published;
		self.install(info);
	}

	fn poll_info(&self) -> Poll<Result<Info>> {
		if let Some(info) = self.info.as_ref().filter(|_| self.publication != Publication::Staged) {
			Poll::Ready(Ok(info.clone()))
		} else if let Some(err) = self.outcome.aborted() {
			// Aborted before anyone served it, so the info can never arrive: fail the
			// waiting subscribes instead of parking them on a track nobody will fill.
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	/// Whether readers may take from the cache: it reflects the live feed, or the track
	/// reached its end, which makes the cache the whole of it. An end declared but not
	/// reached does not: the groups before it are still to come from the feed.
	fn readable(&self) -> bool {
		self.feed.is_live() || self.outcome.is_final() || self.is_complete()
	}

	/// The latest group a live join measures from: the live feed's newest group, produced or
	/// answered. `None` while the cache does not reflect the feed, since an idle copy's
	/// newest group is only what an ended feed left: a start taken then waits, as on an
	/// empty track. An idle copy that ends counts from its newest cached group.
	fn latest_live(&self) -> Option<u64> {
		let edge = match self.feed {
			Feed::Live { edge, .. } => edge,
			_ => None,
		};
		let floor = self.live_floor.unwrap_or(0);
		self.newest_produced
			.max(edge)
			.filter(|&latest| self.readable() && latest >= floor)
	}

	/// Where a live join that waited on [`Self::latest_live`] starts. An idle
	/// copy that ended without going live counts from its newest group, which its cache now
	/// holds the whole of, and not from where an earlier feed began.
	fn first_live(&self) -> Option<u64> {
		match self.feed {
			Feed::Live { first, .. } => first,
			_ => self.latest_live(),
		}
	}

	/// The cache reflects the live feed again, which reaches `edge` if the route named it:
	/// a live join that waited starts at its newest group now.
	fn go_live(&mut self, edge: Option<u64>) {
		self.feed = Feed::Live { first: None, edge };
		self.feed = Feed::Live {
			first: self.latest_live(),
			edge,
		};
	}

	/// Take in the live groups that arrived at or after `index`, for a reader reading `window`
	/// from `min_key` to pick from in its Group Order: their keys, in arrival order, appended
	/// to `arrived`, which the reader keeps so a group arriving allocates nothing.
	///
	/// Moves `index` past every entry it looks at, the dead ones and those below `min_key`
	/// included, which a lower floor re-offers from the cache instead. It stays only on a
	/// trailing entry not handed out yet, which a fetched head may revive, so a wake walks
	/// only that trailing run and what arrived since, however many stale entries did. The run
	/// holds only groups that arrived cut short after the last readable one.
	///
	/// Ready with `true` once it took some in, `false` once the track completed, or with its abort.
	fn poll_arrivals(
		&self,
		index: &Cell<usize>,
		min_key: u64,
		window: &Window,
		arrived: &mut Vec<u64>,
	) -> Poll<Result<bool>> {
		let taken = arrived.len();
		if self.serves_bounded(window) {
			let mut stop = None;
			let mut past = index.get();
			for entry in self.arrivals_from(index.get()) {
				past = entry.at + 1;
				let slot = self.lookup.get(&entry.key).filter(|slot| slot.stamp == entry.stamp);
				let Some(slot) = slot.filter(|_| entry.key >= min_key) else {
					continue;
				};
				if slot.is_walked() {
					arrived.push(entry.key);
					stop = None;
				} else {
					stop.get_or_insert(entry.at);
				}
			}
			index.set(stop.unwrap_or(past));
		}
		if arrived.len() > taken {
			return Poll::Ready(Ok(true));
		}

		// TODO once we have drop notifications, check if index == final_key.
		if self.is_complete() && !self.awaits_time_answer(window) {
			Poll::Ready(Ok(false))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	/// The cached groups [`Self::poll_next_in_range`] hands out from `next_key` on, lowest
	/// first.
	fn walk<'a>(
		&'a self,
		next_key: u64,
		end_key: Option<u64>,
		window: &'a Window,
	) -> impl Iterator<Item = &'a Slot> + 'a {
		let serves = self.serves_bounded(window);
		window.runs(next_key).filter(move |_| serves).flat_map(move |run| {
			self.lookup
				.range(run)
				.map(|(_, slot)| slot)
				.take_while(move |slot| super::subscription::before_end(slot.group.start, end_key))
				.filter(|slot| slot.serves_end())
		})
	}

	/// Find the smallest-key cached group in `window` satisfying
	/// `next_key <= seq < end_key (if set)`. Used by
	/// [`Subscriber::next_group`] so the range can be widened (or unset)
	/// after the fact and previously-skipped cached groups become available
	/// without scanning past them in arrival order.
	///
	/// Returns `Poll::Pending` when no in-range group is currently cached but
	/// future groups could still arrive in range; returns `Ok(None)` only when
	/// the track is finalized and no further in-range group is possible.
	fn poll_next_in_range(
		&self,
		next_key: u64,
		end_key: Option<u64>,
		window: &Window,
	) -> Poll<Result<Option<group::Handle>>> {
		// Nothing more can arrive once the track was sealed (dropped with its end
		// declared) or aborted. Either closed the channel, so parking is not an option:
		// the consumer would be handed the abort, or `Dropped`, instead of how it ended.
		let closed = self.outcome.is_final();
		// Once nothing more is in range: an abort before the end settled cut the track
		// off. One after it is a clean end (see `is_complete`), as is reaching the end.
		let end = || match self.outcome.cut_off() {
			Some(err) => Poll::Ready(Err(err.clone())),
			None if self.awaits_time_answer(window) => Poll::Pending,
			None => Poll::Ready(Ok(None)),
		};

		// If the exclusive end is already at or below where we'd resume, no
		// group can ever satisfy this call until the cap rises or the ranges widen.
		// Pending (not None) so the consumer is parked rather than told the stream
		// is over, unless the track declared its end: a finished track ends a reader
		// with nothing left in range, as the arrival path does. An empty range
		// (`end == 0`) parks even at the first key.
		let cap = match (end_key, window.end()) {
			(Some(cap), Some(end)) => Some(cap.min(end)),
			(cap, end) => cap.or(end),
		};
		if let Some(cap) = cap
			&& cap <= next_key
		{
			if closed || self.final_key().is_some() {
				return end();
			}
			return Poll::Pending;
		}

		let best = self.walk(next_key, end_key, window).next().map(Slot::serving);

		if let Some(group) = best {
			// Deliberately no cache refresh here: this is a pure seek, and the caller may
			// convict the candidate rather than deliver it. The caller stamps what it
			// delivers; a group walked off must not be shielded from eviction. The caller
			// consumes it with the track guard released, like `poll_recv_group`.
			return Poll::Ready(Ok(Some(group.clone())));
		}

		// No in-range group is cached. Decide whether more could ever arrive.
		// `final_key` is one past the last possible key. If our
		// floor is already at/past it, nothing else can land in range.
		// A closed track produces nothing more either, so a gap below its
		// boundary is the end, not a wait, as is one in a complete track, which
		// ends the arrival path too. Cached in-range groups were returned above,
		// so an aborted track drains what finished first.
		// This is the cursor the ordered reader uses.
		if closed || self.is_complete() || self.final_key().is_some_and(|fin| next_key >= fin) {
			return end();
		}
		Poll::Pending
	}

	/// The cached group for `key`, but only when it holds every frame from
	/// `frame_start` onward.
	///
	/// A group cached from a frame-bounded subscription starts partway in, and serving
	/// it to someone who asked for the whole group would silently hand back a tail. It
	/// is a miss instead, so the fetch goes upstream for the frames that are missing.
	fn covering_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.covering_range(
			key,
			group::Bounds {
				start: frame_start,
				end: None,
			},
		)
	}

	fn covering_range(&self, key: u64, frames: group::Bounds) -> Option<&group::Handle> {
		self.lookup.get(&key)?.copies().find(|group| group.covers(frames))
	}

	/// The local freshness bound, or `None` when unknown or unlimited: the publisher's max
	/// age under the local ceiling, how long a reader may wait for a late group, without
	/// changing the publisher's metadata.
	fn max_age_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		match published {
			Some(age) => Some(self.broadcast.cache_duration.map_or(age, |ceiling| age.min(ceiling))),
			None => self.demand_bound(),
		}
	}

	/// What a group judged stale under `budget`, clamped to [`Self::max_age_bound`], is named
	/// by: `budget`, unless the local cache ceiling decided the verdict, which names the ceiling,
	/// since upstream may still hold the group. A verdict the publisher's own max age decided
	/// names `budget`, so a reader wider than that max age settles on it rather than ask again.
	fn stale_name(&self, budget: Duration) -> Duration {
		clamp_max_delay(budget, self.stale_naming_bound())
	}

	fn stale_naming_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		self.broadcast
			.cache_duration
			.filter(|&ceiling| published.is_none_or(|age| ceiling < age))
	}

	/// The bound on the aggregate subscription: the local cache ceiling alone, or `None`
	/// when unlimited. It needs no info, so a track asks upstream for the same demand
	/// before and after its info lands, and the publisher enforces its own max age.
	fn demand_bound(&self) -> Option<Duration> {
		self.broadcast.cache_duration
	}

	/// The live edge a subscription served `servable` measures drift against: the
	/// highest-key group in it that has presented a frame, or `None` while nothing
	/// stamped is servable (an unstamped track drives no media-time expiry; the wall
	/// clock alone judges it).
	///
	/// One scan answers a whole poll. The highest-key edge in range is above
	/// every candidate below it and above none at or past it. Recomputing per candidate
	/// would make walking a backlog of N groups off in one poll cost O(N^2).
	///
	/// Bounded because a group can only be late relative to data that would actually be
	/// served in its place: a reader capped by [`Subscriber::with_range`] can't jump past
	/// the cap, and one reading disjoint ranges never reads the gap between them, so the
	/// groups it still wants aren't stale just because the track ran on.
	/// Fetched backfill is absent from `arrival`, so it cannot age subscription content
	/// as though it were a live replacement.
	fn live_edge(&self, servable: &Servable) -> Option<PresentationEdge> {
		// A scale-less track's groups start at no time, so none is an edge: skip the scan.
		self.timescale()?;
		self.find_servable(servable, 0, true, |slot| {
			if !slot.is_shown() {
				return None;
			}
			// The map is ordered by key, so the first stamped group from the
			// back is the newest content that exists.
			let timestamp = self.started_at(slot)?;
			Some(PresentationEdge {
				key: slot.group.start,
				stamp: slot.stamp,
				timestamp: slot.group.latest().unwrap_or(timestamp),
			})
		})
	}

	/// This track's own edge within `servable`, for measuring drift. A scale-less track has
	/// none: its bare starts are no time, so it ages by arrival alone.
	fn drift_edge(&self, servable: &Servable) -> Edge {
		Edge {
			presentation: self.live_edge(servable),
			whole: WholeEdge::default(),
			servable: servable.clone(),
		}
	}

	/// Wake `waiter` once a live group held starts: a group starting wakes no reader parked on
	/// the track, and a live join's reach back waits on one to measure the live edge by.
	fn watch_starts(&self, waiter: &kio::Waiter) {
		for (_, slot) in self.walked(..) {
			let _ = slot.group.poll_started(waiter);
		}
	}

	/// Wake `waiter` once the group held at or before each of `times` places it: a frame past
	/// the time or the group ending changes only the group, yet lets
	/// [`Self::containing_received`] place the time.
	fn watch_places(&self, times: impl Iterator<Item = u64>, waiter: &kio::Waiter) {
		if self.anchors != Anchors::Wire {
			return;
		}
		// One poll per group, at the largest of its times: a group that places that one places
		// every smaller one, and one that doesn't wakes the waiter on its next change. Polling
		// each time would spin on a group already past many of them.
		let mut run: Option<(u64, u64)> = None;
		for time in times {
			let Some((&key, _)) = self.lookup.range(..=time).next_back() else {
				continue;
			};
			match &mut run {
				Some((held, largest)) if *held == key => *largest = time.max(*largest),
				_ => {
					if let Some((held, largest)) = run.replace((key, time)) {
						self.watch_place(held, largest, waiter);
					}
				}
			}
		}
		if let Some((held, largest)) = run {
			self.watch_place(held, largest, waiter);
		}
	}

	/// Wake `waiter` once each copy of the group held at `key` places `time`.
	fn watch_place(&self, key: u64, time: u64, waiter: &kio::Waiter) {
		for copy in self.lookup[&key].copies() {
			let _ = copy.poll_past(waiter, time);
		}
	}

	/// The live-feed groups in `range` still served: an aborted one cannot start a join, whose
	/// floor would then pass the usable group before it.
	fn walked(&self, range: impl ops::RangeBounds<u64>) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
		self.live(range).filter(|(_, slot)| slot.is_walked())
	}

	/// The live feed's cached groups within `range`, by key: never fetched backfill.
	fn live(&self, range: impl ops::RangeBounds<u64>) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
		// Without backfill every cached group is the feed's, so the cache is walked as is.
		match self.visible.len() == self.lookup.len() {
			true => LiveWalk::Cached(self.lookup.range(range)),
			false => LiveWalk::Indexed(
				self.visible
					.range(range)
					.map(|key| (key, self.lookup.get(key).expect("an indexed live slot"))),
			),
		}
	}

	/// The first live-feed group at or above `from` that `servable` covers for which `f`
	/// answers, lowest first or, with `rev`, highest first: one lookup for a single run, and
	/// the reader's index of the live groups among several.
	fn find_servable<'a, R>(
		&'a self,
		servable: &Servable,
		from: u64,
		rev: bool,
		mut f: impl FnMut(&'a Slot) -> Option<R>,
	) -> Option<R> {
		match servable {
			Servable::Run { start, end } => {
				let from = from.max(*start);
				// A range ending before it starts would panic, and holds nothing anyway.
				if end.is_some_and(|end| end < from) {
					return None;
				}
				let end = end.map_or(Bound::Unbounded, Bound::Excluded);
				let mut live = self.live((Bound::Included(from), end));
				match rev {
					true => live.rev().find_map(|(_, slot)| f(slot)),
					false => live.find_map(|(_, slot)| f(slot)),
				}
			}
			Servable::Runs(several) => {
				let hi = match several.cap {
					Some(cap) => cap.checked_sub(1)?,
					None => u64::MAX,
				};
				if from > hi {
					return None;
				}
				// Through the reader's index of the live groups among its runs.
				several
					.live
					.find(self, &several.groups, from, hi, rev, &mut f)
					.map(|(_, found)| found)
			}
		}
	}

	/// Whether `key` still holds the servable incarnation `stamp`.
	fn holds(&self, key: u64, stamp: u32) -> bool {
		self.lookup
			.get(&key)
			.is_some_and(|slot| slot.stamp == stamp && slot.serves_end())
	}

	/// The furthest presentation time the group at `key` could still reach: where
	/// its immediate successor begins, or `None` when nothing proves where it stops.
	///
	/// An upper bound, deliberately. A frame's duration is not on the wire, so a group's
	/// own last timestamp says where it *starts* presenting, not where it ends; only its
	/// successor's start proves it cannot run past it. The bound is the *immediate*
	/// servable successor's start, so an unstamped successor leaves the reach unbounded
	/// until it presents its first frame, and so does having no successor in `servable`
	/// at all. A successor the cache let go of still bounds it (see [`Self::departed_above`]).
	///
	/// `above` finds what lies above `key`, asked only once the group's own end does not bound
	/// it, which counts only when `own`.
	fn reach<'a>(&'a self, key: u64, own: bool, above: &mut impl Above<'a>) -> Option<Timestamp> {
		if own && let Some(end) = self.own_end(key) {
			return Some(end);
		}
		let successor = above.successor();
		if let Some((_, gone)) = above.departed(successor.map(|slot| slot.group.start)) {
			return gone.start;
		}
		self.started_at(successor?)
	}

	/// The track's timescale, or `None` on a scale-less track, or before its info is known.
	fn timescale(&self) -> Option<crate::Timescale> {
		self.info.as_ref()?.timescale
	}

	/// A key, or a group's end, in the track's timescale, or `None` on a scale-less track,
	/// whose bare numbers are no time.
	fn presented(&self, value: u64) -> Option<Timestamp> {
		Timestamp::new(value, self.timescale()?).ok()
	}

	/// Where the group in `slot` starts presenting: its first frame's timestamp, or `None` on
	/// a scale-less track, whose frames carry no time.
	fn started_at(&self, slot: &Slot) -> Option<Timestamp> {
		self.timescale()?;
		slot.group.timestamp()
	}

	/// The first key cached past `key`. Time starts resolve against group keys, and no group
	/// spans another's start, so group `key` holds no time at or past it.
	fn key_after(&self, key: u64) -> Option<u64> {
		self.lookup.range(key.checked_add(1)?..).next().map(|(&key, _)| key)
	}

	/// Where group `key` ends, once its producer finished it whole: what bounds its reach
	/// without a successor (see [`group::Producer::finish_at`]).
	fn own_end(&self, key: u64) -> Option<Timestamp> {
		self.presented(self.lookup.get(&key)?.group.end()?)
	}

	/// When group `key`, finished whole, stops presenting on the wall clock: its arrival plus
	/// its span, which stands in for a successor arriving, so the last group of a paused or
	/// finished track ages out without one. A scale-less group's span is no time, so it waits
	/// for a successor.
	fn ended_at(&self, key: u64) -> Option<crate::clock::Instant> {
		let slot = self.lookup.get(&key)?;
		let span = self.presented(slot.group.end()?.checked_sub(key)?)?;
		slot.arrived.checked_add(Duration::try_from(span).ok()?)
	}

	/// The group after `key` that bounds it: the first servable one in `servable` that
	/// [`Slot::succeeds`] it and whose first frame opened or that finished, stamped or not,
	/// empty or not.
	fn successor(&self, key: u64, servable: &Servable) -> Option<&Slot> {
		self.find_servable(servable, key.checked_add(1)?, false, |slot| {
			(slot.succeeds() && slot.group.is_started()).then_some(slot)
		})
	}

	/// The group after `key` that starts its wall clock: like [`Self::successor`], but
	/// counting a group before its first frame. Its header arrived, so a relay ages the group
	/// before it as the origin does, even if its first frame never comes.
	fn arrival(&self, key: u64, servable: &Servable) -> Option<&Slot> {
		self.find_servable(servable, key.checked_add(1)?, false, |slot| {
			slot.succeeds().then_some(slot)
		})
	}

	/// The slot `select` picks, with `waiter` parked on its abort.
	///
	/// An abort only closes the group, never touching the track, so one that failed before
	/// registering re-selects, or the replacement would go unwatched. One that only freed its
	/// cache still bounds the group before it, so it stays selected once the mirror `select`
	/// reads says so.
	fn watch_abort<'a>(
		&'a self,
		waiter: &kio::Waiter,
		select: impl Fn(&'a Self) -> Option<&'a Slot>,
	) -> Option<&'a Slot> {
		loop {
			match select(self) {
				Some(slot) if slot.group.poll_aborted(waiter).is_ready() && !slot.group.is_released() => continue,
				slot => return slot,
			}
		}
	}

	/// Whether `key`'s successor arrived a full `budget` ago.
	///
	/// The wall-clock twin of [`Self::reach`], re-read the same way rather than latched:
	/// a group that lands between the two restarts the clock, and an aborted successor
	/// hands it to the next one. The clock is read only once there is a successor,
	/// so judging the newest group, the common case, costs no clock read.
	///
	/// `above` finds what lies above `key`; the group's own end counts only when `own`.
	fn superseded<'a>(&'a self, key: u64, budget: Duration, own: bool, above: &mut impl Above<'a>) -> bool {
		let arrival = above.arrival();
		if let Some((_, gone)) = above.departed(arrival.map(|slot| slot.group.start)) {
			return self.aged(gone.arrived, budget);
		}
		match arrival {
			Some(successor) => self.aged(successor.arrived, budget),
			None => own && self.ended_at(key).is_some_and(|ended| self.aged(ended, budget)),
		}
	}

	/// Whether a full `budget` passed since a successor `arrived`, or since a group finished
	/// whole stops presenting, which may still be ahead: a zero budget ages it only once
	/// that comes.
	fn aged(&self, arrived: crate::clock::Instant, budget: Duration) -> bool {
		let now = self.cache.pool().now_wall();
		now >= arrived && now.saturating_duration_since(arrived) >= budget
	}

	/// When a group was superseded, given `arrival`, its cached successor in `servable`: when
	/// `arrival` arrived, or when the successor `superseded` recorded did, unless a group landed
	/// between them since. The record outlives the successor's eviction: otherwise an evicted
	/// successor restarts the clock at whichever newer group the cache still holds, which a
	/// budget past the cache window never reaches. A recorded successor that failed hands the
	/// clock on, as a re-read does, whether or not the cache has reclaimed it yet.
	fn superseded_at(
		&self,
		arrival: Option<&Slot>,
		servable: &Servable,
		superseded: Option<&Superseded>,
	) -> Option<crate::clock::Instant> {
		let Some(superseded) = superseded else {
			return arrival.map(|slot| slot.arrived);
		};
		let mut last = superseded.0.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(recorded) = &*last
			&& !recorded.fate.failed()
			&& servable.contains(recorded.key)
			&& arrival.is_none_or(|slot| slot.group.start > recorded.key)
		{
			return Some(recorded.arrived);
		}
		*last = arrival.map(|slot| Successor {
			key: slot.group.start,
			arrived: slot.arrived,
			fate: slot.group.fate(),
		});
		arrival.map(|slot| slot.arrived)
	}

	/// Whether the group at `key` has drifted further behind `edge` than `budget`
	/// tolerates, so a subscriber should skip it rather than hand it over.
	///
	/// Presentation time measures a group by how far it could still *reach*, not by how far
	/// behind it started. Being behind is survivable: priority transmits newer groups
	/// first, so a backlog bursts at whatever rate is left over and closes the gap faster
	/// than the live edge advances. What is not survivable is having nothing left worth
	/// delivering, so a group is abandoned only once everything it could still present
	/// falls outside the budget.
	///
	/// A group's reach is bounded by its own end once finished whole, else by its immediate
	/// successor (see [`Self::reach`]): it cannot present past where the next group begins.
	/// The candidate itself needs no timestamp: an empty group is bounded by its stamped
	/// successor the same way.
	///
	/// The wall clock judges it too: a group is also stale once its successor arrived a
	/// full `budget` ago (see [`Self::superseded`]), so a peer whose timestamps stop
	/// advancing or an empty successor that never presents cannot pin a superseded group.
	/// Media time still convicts first when a burst arrives at once. A scale-less track has
	/// no media time, so only the wall clock judges it. A group finished whole
	/// ages from its arrival plus its span instead when no successor arrived, so the last
	/// group of a paused or finished track ages out; one with neither is never convicted.
	///
	/// The bound is exclusive, so the comparison is `>=` rather than `>`: the freshest frame
	/// a group could still hold sits just *below* its reach, so an age equal to the budget
	/// already puts every frame in it strictly past the budget. That also makes a zero
	/// budget fall out for free instead of needing a special case.
	///
	/// The edge must sit strictly above the candidate. The live edge is never late
	/// against itself, and a group received from past its first frame carries a later
	/// frame's timestamp on a low key without being an edge at all.
	///
	/// A group below [`Self::cache_floor`] is stale whether or not the cache still holds
	/// it: an eviction between selecting it and this verdict must not hand it out.
	///
	/// A group past the track's max age is stale too, judged as [`Self::aged_past`] does.
	fn is_stale(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		self.stale(key, edge, budget).is_some()
	}

	/// [`Self::is_stale`], saying why: the max age first, whose verdict no wider budget overturns.
	fn stale(&self, key: u64, edge: &Edge, budget: Duration) -> Option<Stale> {
		if key < self.cache_floor(budget) {
			return Some(Stale::Budget);
		}
		if !self.lookup.contains_key(&key) {
			return None;
		}
		if self.aged_past(key, edge) {
			return Some(Stale::MaxAge);
		}
		self.drifted(key, edge, budget).then_some(Stale::Budget)
	}

	/// Whether group `key` is past the track's max age against the whole track, where the
	/// edge's window stops short of it: a reader whose drift is measured within a window that
	/// ends before the track does, such as a bounded range, still never gets a group a fetch of
	/// it refuses as old. Its own budget only ever judges within its window; the max age is the
	/// publisher's, and holds whatever follows the window. Within it, the reader's budget, never
	/// wider than the max age, already judges what this would.
	fn aged_past(&self, key: u64, edge: &Edge) -> bool {
		let Some(bound) = self.max_age_past(key, &edge.servable) else {
			return false;
		};
		let whole = Edge {
			presentation: *edge.whole.0.get_or_init(|| self.live_edge(&Servable::ALL)),
			whole: WholeEdge::default(),
			servable: Servable::ALL,
		};
		self.drifted(key, &whole, bound)
	}

	/// The track's max age, when `servable` stops short of the whole track past `key`, so that
	/// judging against the rest of it may convict more; see [`Self::aged_past`].
	fn max_age_past(&self, key: u64, servable: &Servable) -> Option<Duration> {
		servable.short(key).then(|| self.max_age_bound()).flatten()
	}

	/// Whether `budget` gave up group `key`, whose head a fill still owes, parking `waiter` on
	/// what may give it up later: a group landing above it, or the clock alone, which no fill
	/// answering or track change marks. Judged whether or not the cache still holds the
	/// headless copy: an evicted one goes stale all the same.
	fn poll_head_stale(&self, key: u64, servable: &Servable, budget: Duration, waiter: &kio::Waiter) -> Option<Stale> {
		// Parked first, so a group landing above while this judges wakes it.
		let _ = self.cache.wakes().watch_landing(key, waiter);
		if key < self.cache_floor(budget) {
			return Some(Stale::Budget);
		}
		self.poll_stale(key, servable, budget, None, waiter)
	}

	/// Where a live join placed at `placed` starts for a reader within `budget`, as its
	/// publisher reports it: past the groups held there and after that the budget expired, as
	/// delivery starts at the first group it serves.
	///
	/// A copy whose upstream answers joins reports the answer that placed it, given under a max
	/// at least as wide: its upstream judged the groups, and those owed from there may not have
	/// arrived yet. Any other copy starts no lower than where its upstream said its feed starts,
	/// that wire's answer for the whole subscription, and skips a stale group only once every key
	/// below it is given up for the reader, since a group still on its way there may be fresh.
	fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		if self.joins_answered() {
			return placed;
		}
		let budget = self.max_age_bound().map_or(budget, |bound| budget.min(bound));
		let edge = self.drift_edge(&Servable::ALL);
		let received = self.anchors.received();
		let mut from = match self.start {
			FeedStart::Declared(start) | FeedStart::Resolved(start) if received => placed.max(start),
			_ => placed,
		};
		for (&key, _) in self.walked(from..) {
			if received && !self.given_up_for(from..key, budget) {
				break;
			}
			if !self.is_stale(key, &edge, budget) {
				return key;
			}
			from = key.saturating_add(1);
		}
		from
	}

	/// The first group held from `placed` up that `budget` leaves fresh, past every one stale:
	/// where a join reading only what this copy holds now starts. Unlike [`Self::join_start`],
	/// a key this copy has not accounted for does not stop it, since a group arriving there
	/// later is not yet owed.
	///
	/// A copy whose upstream answers joins defers to that answer, as [`Self::join_start`] does:
	/// groups owed from there may not have arrived yet. `cap` is the reader's exclusive end, the
	/// edge its drift is judged against.
	fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		if self.joins_answered() {
			return placed;
		}
		let budget = self.max_age_bound().map_or(budget, |bound| budget.min(bound));
		let edge = self.drift_edge(&Servable::ALL.below(cap));
		let mut from = placed;
		for (&key, _) in self.walked(placed..cap.unwrap_or(u64::MAX).max(placed)) {
			if !self.is_stale(key, &edge, budget) {
				return key;
			}
			from = key.saturating_add(1);
		}
		from
	}

	/// The first drop of `run` this track holds that settles a reader within `budget` reading
	/// `coverage`, with why: a stale one only as [`settles`] judges it, as the reader's drop
	/// scan does.
	fn next_settled_drop(
		&self,
		run: ops::Range<u64>,
		budget: &Budget,
		coverage: &Coverage,
	) -> Option<(ops::Range<u64>, Hole)> {
		(self.drops.overlapping(&run))
			.map(|(held, hole)| (held.start.max(run.start)..held.end.min(run.end), hole))
			.find(|(held, hole)| settles(budget, coverage, held.start, hole))
			.map(|(held, hole)| (held, hole.clone()))
	}

	/// A finite subscription cannot admit a cache whose reach its resumed feed cannot
	/// bound. Unlimited history still owes it, and one-shot fetches judge their own budget.
	fn cache_floor(&self, budget: Duration) -> u64 {
		self.live_floor.filter(|_| budget != Duration::MAX).unwrap_or(0)
	}

	/// Whether group `key`, cached or not, has a successor a full `budget` behind
	/// the edge, or one that arrived a full `budget` ago.
	fn drifted(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		let mut above = Afresh {
			state: self,
			key,
			servable: &edge.servable,
		};
		self.drifted_by(key, edge, budget, true, &mut above)
	}

	/// [`Self::drifted`], with what lies above `key` found by `above`, so a walk over many keys
	/// finds each group above them once. Without `own`, judged as a key the track does not hold,
	/// so its own end bounds nothing.
	fn drifted_by<'a>(
		&'a self,
		key: u64,
		edge: &Edge,
		budget: Duration,
		own: bool,
		above: &mut impl Above<'a>,
	) -> bool {
		if self.superseded(key, budget, own, above) {
			return true;
		}
		self.live_above(key, edge)
			.is_some_and(|live| live.behind(self.reach(key, own, above), budget))
	}

	/// Whether every key in `keys` that `delivered` lacks has [`Self::drifted`] past `budget`,
	/// as its own successor judges it.
	///
	/// Keys between two groups that bound them, which the track caches or let go of, share a
	/// successor, so a verdict: it judges the newest key of each gap and the key just below each
	/// such group, as one the track does not hold, never key by key. A group the track holds
	/// without an end of its own is judged exactly so. One with an explicit end is judged by it
	/// too, since its successor's leading frames may start presenting before that end.
	///
	/// A group landing late restarts the clock of the keys below it, and an unstamped one leaves
	/// their reach unbounded, so no group above them stands in for their own verdict.
	fn drifted_through(&self, keys: ops::Range<u64>, delivered: &Delivered, edge: &Edge, budget: Duration) -> bool {
		// Each key, and whether its own end counts.
		let mut judged: Vec<(u64, bool)> = delivered.gaps(keys.clone()).map(|gap| (gap.end - 1, false)).collect();
		for (&key, slot) in self.lookup.range(keys.start..=keys.end) {
			if key > keys.start && slot.succeeds() {
				judged.push((key - 1, false));
			}
			if key < keys.end && slot.group.end().is_some() {
				judged.push((key, true));
			}
		}
		judged.extend((self.departed.range(keys.start + 1..=keys.end)).map(|(&key, _)| (key - 1, false)));
		judged.retain(|(key, _)| !delivered.contains(*key));
		judged.sort_unstable();
		judged.dedup();
		let mut above = Walk {
			state: self,
			servable: &edge.servable,
			key: 0,
			arrival: None,
			successor: None,
			departed: None,
		};
		judged.into_iter().all(|(key, own)| {
			above.key = key;
			self.drifted_by(key, edge, budget, own, &mut above)
		})
	}

	/// The edge that could convict group `key`: above it, and still holding the
	/// servable incarnation it was resolved from. It was resolved under an earlier lock,
	/// and failing safe (delivering) is right, since the next poll resolves a fresh edge.
	fn live_above(&self, key: u64, edge: &Edge) -> Option<PresentationEdge> {
		edge.presentation
			.filter(|live| live.key > key && self.holds(live.key, live.stamp))
	}

	/// [`Self::drifted`] within `servable`, parking `waiter` on exactly what else can move the
	/// verdict: the successor's first frame or abort, the edge's abort, the edge crossing
	/// the media deadline, and the wall clock crossing the successor's arrival plus
	/// `budget`. Parking on every track change instead wakes each of N parked reads per append.
	///
	/// The caller parks on a group landing above `key` first, in the way that fits
	/// whether this track holds it. A reader holding the group passes its `superseded`, so
	/// the wall clock outlives the successor's eviction; see [`Self::superseded_at`].
	fn poll_drifted(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> bool {
		self.poll_stale(key, servable, budget, superseded, waiter).is_some()
	}

	/// [`Self::poll_drifted`], saying why: the max age first, as [`Self::stale`] judges it.
	fn poll_stale(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> Option<Stale> {
		let wall = |at| self.cache.watch_wall(at, waiter);
		// Past the track's max age against the whole track, as [`Self::aged_past`] judges it.
		// Parked on the whole track's successor and edge, which a landing above `key` the
		// caller parks on reaches too.
		if let Some(bound) = self.max_age_past(key, servable)
			&& self.poll_drifted_wall(key, &Servable::ALL, bound, None, waiter, wall)
		{
			return Some(Stale::MaxAge);
		}
		self.poll_drifted_wall(key, servable, budget, superseded, waiter, wall)
			.then_some(Stale::Budget)
	}

	/// Judge drift with the caller collecting the wall deadline. A scan over fills needs
	/// only its earliest deadline: once it fires the scan judges every outstanding fill anew.
	fn poll_drifted_wall(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
		wall: impl FnOnce(crate::clock::Instant),
	) -> bool {
		// Unbounded until a group lands above. Registered before judging, so a racing abort
		// is observed or wakes us, and armed for whichever successor this pass selected, so
		// re-selecting re-arms it.
		let arrival = self.watch_abort(waiter, |state| state.arrival(key, servable));
		let gone = self.departed_above(key, servable, arrival.map(|slot| slot.group.start));
		// A group finished whole ages from its own end without one; see [`Self::ended_at`].
		let Some(arrived) = gone
			.map(|(_, gone)| gone.arrived)
			.or_else(|| self.superseded_at(arrival, servable, superseded))
			.or_else(|| self.ended_at(key))
		else {
			return false;
		};
		if let Some(deadline) = arrived.checked_add(budget) {
			wall(deadline);
		}
		if self.aged(arrived, budget) {
			return true;
		}
		// A scale-less track ages by arrival alone.
		if self.timescale().is_none() {
			return false;
		}
		let reach = loop {
			if let Some(end) = self.own_end(key) {
				break end;
			}
			// An abort can change reach even after the successor is stamped. Unbounded
			// until a group shows above, or the successor presents its first frame.
			let successor = self.watch_abort(waiter, |state| state.successor(key, servable));
			if let Some((_, gone)) = self.departed_above(key, servable, successor.map(|slot| slot.group.start)) {
				match gone.start {
					Some(start) => break start,
					None => return false,
				}
			}
			let Some(successor) = successor else {
				return false;
			};
			if let Some(reach) = self.started_at(successor) {
				break reach;
			}
			let successor = &successor.group;
			if successor.poll_started(waiter).is_pending() || successor.timestamp().is_none() {
				return false;
			}
		};
		// Registered before the edge is resolved, so a write crossing the deadline is
		// either seen here or wakes us.
		self.cache.wakes().watch_deadline(reach, budget, waiter);
		loop {
			let edge = self.drift_edge(servable);
			// The edge's abort presents nothing and never touches the track, yet hands the
			// edge to a lower group that may already sit past the deadline. Watch it, and
			// re-resolve if it already landed. Terminates: an aborted group is never the
			// edge again, so each pass resolves a lower one.
			if let Some(live) = edge.presentation
				&& let Some(slot) = self.lookup.get(&live.key)
				&& slot.group.poll_aborted(waiter).is_ready()
			{
				continue;
			}
			return self.drifted(key, &edge, budget);
		}
	}

	/// Resolve a one-shot fetch from the track side: the cached group, or an [`Error`]
	/// once it can never be served. A missing group is a failure (`Error::Stream(StreamError::NotFound)`), not an
	/// end-of-stream. The handler side (a refusal, or no [`Requests`] at all) lives
	/// in the track's fills; [`Fetching`] polls both.
	fn poll_fetch_cached(&self, key: u64, frames: group::Bounds) -> Poll<Result<group::Consumer>> {
		// A group aborted between the lookup and the consume (an abandoned fetch cut
		// short) is a miss, not a hit that fails on its first read.
		if let Some(group) = self.covering_range(key, frames)
			&& let Some(consumer) = group.try_consume()
		{
			// A cache hit refreshes the group: it resets both its age (expiry keys
			// off the last access) and its standing against the pool-wide average,
			// so the eviction walk keeps it over never-read groups.
			group.cache_refresh();
			return Poll::Ready(Ok(consumer));
		}

		if let Some(err) = self.outcome.aborted() {
			return Poll::Ready(Err(err.clone()));
		}

		// Past the final key: the group can never exist.
		if self.final_key().is_some_and(|fin| key >= fin) {
			return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
		}

		Poll::Pending
	}

	/// Expire groups idle past the pool's wall-clock LRU window, never the latest.
	///
	/// The window is the pool's [`expiry`](cache::Pool::expiry), not the track's
	/// [`max_age`](Info::max_age): max age only bounds how long a superseded group stays
	/// fresh and frees nothing, while this is the cache's own guard against unread content pinning RAM, shared by every
	/// track in the pool.
	///
	/// One bounded, rotating scan over the eviction order, which holds every cached
	/// group except the protected latest. The cursor persists in the cache account, so
	/// entries beyond one scan window can't be starved by fresh (recently read,
	/// fetched, or written) entries in front of them: every position is revisited
	/// within a few writes. Expiry throughput is therefore EVICT_SCAN groups per write; the
	/// byte budget reclaims the remainder under memory pressure, and the pool's sweep
	/// ([`Self::expiry_scan_drain`]) covers a track that stopped writing entirely.
	pub(super) fn evict_expired(&mut self) {
		let scan = self.expiry_scan();
		self.evict_expired_scan(scan);
	}

	/// Describe the next bounded expiry scan without mutating observable track state.
	pub(super) fn expiry_scan(&self) -> ExpiryScan {
		ExpiryScan {
			start: self.cache.next_expiry_scan(EVICT_SCAN),
			width: EVICT_SCAN,
			now: self.cache.pool().now(),
			max_ticks: self.cache.pool().expiry_ticks(),
			gc: false,
		}
	}

	/// Scan every cached candidate so undated accesses and old entries cannot hide
	/// behind fresh entries at the front of the eviction order.
	pub(super) fn expiry_scan_drain(&self) -> ExpiryScan {
		ExpiryScan {
			start: 0,
			width: self.evict.len(),
			now: self.cache.pool().now(),
			max_ticks: self.cache.pool().expiry_ticks(),
			gc: true,
		}
	}

	#[cfg(test)]
	pub(super) fn date_cache_accesses(&self, now: u64) {
		for slot in self.lookup.values() {
			slot.group.cache_accessed_tick(Some(now));
		}
	}

	/// Whether an expiry scan would change observable track state.
	///
	/// Mirrors [`Self::evict_expired_scan`]'s walk exactly, stop rule included: a memo
	/// that scanned further would report work the scan itself will not do.
	pub(super) fn expiry_mutation_due(&self, scan: ExpiryScan) -> bool {
		let len = self.evict.len();
		if len > 0 {
			let start = scan.start % len;
			let mut retained = 0;
			for step in 0..len.min(scan.width) {
				let (key, stamp) = self.evict[(start + step) % len];
				let Some(slot) = self.lookup.get(&key) else {
					continue;
				};
				if slot.stamp != stamp {
					continue;
				}
				if slot.is_aborted() || (!self.spares(key) && slot.is_expired(&scan)) {
					return true;
				}
				retained += 1;
				if !scan.gc && retained >= EVICT_SCAN {
					break;
				}
			}
		}

		self.drops_expired(scan.now)
			|| self
				.arrival
				.front()
				.is_some_and(|entry| !self.is_current(entry.key, entry.stamp))
			|| self
				.evict
				.front()
				.is_some_and(|(key, stamp)| !self.is_current(*key, *stamp))
			|| self.evict.len() > 2 * self.lookup.len() + EVICT_SLACK
			|| self.arrival.len() > 2 * self.lookup.len() + EVICT_SLACK
	}

	/// Expire an ended track's idle groups, whose closed channel refuses the write
	/// [`Self::evict_expired_scan`] takes: abort the groups in place, releasing their
	/// frames, leaving entries that every read path skips.
	pub(super) fn expire_closed(&self, scan: ExpiryScan) {
		for (key, stamp) in &self.evict {
			let Some(slot) = self.lookup.get(key) else {
				continue;
			};
			if slot.stamp != *stamp || slot.is_aborted() || !slot.is_expired(&scan) {
				continue;
			}
			slot.abort(Error::Stream(StreamError::Old));
		}
	}

	/// Apply a scan previously selected by [`Self::expiry_scan`] or
	/// [`Self::expiry_scan_drain`].
	pub(super) fn evict_expired_scan(&mut self, scan: ExpiryScan) {
		let len = self.evict.len();
		if len > 0 {
			let start = scan.start % len;
			let mut retained = 0;
			for step in 0..len.min(scan.width) {
				let (key, stamp) = self.evict[(start + step) % len];
				let Some(slot) = self.lookup.get(&key) else {
					continue;
				};
				if slot.stamp != stamp {
					// A historical hint; the live entry is elsewhere in the queue.
					continue;
				}
				// Already aborted: the frames are gone, reclaim the slot so a
				// later fetch can serve the key again.
				if slot.is_aborted() {
					self.reclaim_aborted(key);
					continue;
				}
				if self.spares(key) || !slot.is_expired(&scan) {
					// Writes keep their scan bounded. Cleanup visits the entire
					// queue to date pending accesses and find idle entries behind them.
					retained += 1;
					if !scan.gc && retained >= EVICT_SCAN {
						break;
					}
					continue;
				}
				// Take the group out of the cache and abort it, so any consumer
				// still reading surfaces `Error::Stream(StreamError::Old)` instead of blocking forever
				// on a frame that will never arrive.
				self.evict_group(key, Error::Stream(StreamError::Old));
			}
		}

		self.expire_drops(scan.now);

		// Trim dead leading arrival entries. An entry is dead once its slot is gone or
		// re-stamped by a newer incarnation.
		while let Some(entry) = self.arrival.front() {
			if self.is_current(entry.key, entry.stamp) {
				break;
			}
			self.arrival.pop_front();
		}
		self.compact_arrival();

		// Drop dead leading eviction entries so scans stay over live candidates.
		while let Some((key, stamp)) = self.evict.front() {
			if self.lookup.get(key).is_some_and(|slot| slot.stamp == *stamp) {
				break;
			}
			self.evict.pop_front();
		}

		// Dead entries behind a live front can linger; rebuild once they clearly
		// outnumber the live slots.
		if self.evict.len() > 2 * self.lookup.len() + EVICT_SLACK {
			let lookup = &self.lookup;
			self.evict
				.retain(|(key, stamp)| lookup.get(key).is_some_and(|slot| slot.stamp == *stamp));
		}
	}

	/// Drop the dead arrival entries once they clearly outnumber the cached groups, wherever
	/// they sit: behind a protected live edge, none ever reaches the front. A rebuild drops
	/// more entries than it keeps, each pushed once, so it costs a constant per push.
	fn compact_arrival(&mut self) {
		if self.arrival.len() > 2 * self.lookup.len() + EVICT_SLACK {
			let lookup = &self.lookup;
			self.arrival
				.retain(|entry| lookup.get(&entry.key).is_some_and(|slot| slot.stamp == entry.stamp));
		}
	}

	/// The arrival entries at or after position `at`.
	fn arrivals_from(&self, at: usize) -> vec_deque::Iter<'_, Arrived> {
		let start = self.arrival.partition_point(|entry| entry.at < at);
		self.arrival.range(start..)
	}

	/// Whether `(key, stamp)` names the currently cached incarnation.
	fn is_current(&self, key: u64, stamp: u32) -> bool {
		self.lookup.get(&key).is_some_and(|slot| slot.stamp == stamp)
	}

	/// Whether `key` is the live edge, which eviction and expiry never take
	/// while a producer remains.
	fn protects(&self, key: u64) -> bool {
		!self.outcome.is_released() && Some(key) == self.latest_group
	}

	/// Whether eviction, shedding, and expiry pass over group `key`: the live edge, or a group
	/// a fill holds for a reader that has yet to take it.
	fn spares(&self, key: u64) -> bool {
		self.protects(key) || self.fill_held(key)
	}

	/// Whether a fill holds group `key` for a reader that still wants it next, and the pool's
	/// holds fit its capacity beside the pins. A reader taking it, moving on, or leaving
	/// updates the fill at once, and the hold here only once its handler looks again, so what
	/// nobody wants next is never spared meanwhile. Past the capacity, a held group is evicted
	/// like any other, so holds never keep the pool past it.
	fn fill_held(&self, key: u64) -> bool {
		let holders = self.fill_holds.holders(key);
		!holders.is_empty() && self.cache.pool().holds_fit() && {
			let fills = self.fills.read();
			holders.iter().any(|id| fills.holds_for(*id, key))
		}
	}

	/// Pin or unpin the groups whose hold changed.
	fn pin_held(&self, flips: Vec<held::Flip>) {
		for (key, held) in flips {
			if let Some(slot) = self.lookup.get(&key) {
				for group in slot.copies() {
					group.cache_mark(cache::Mark::Held, held);
				}
			}
		}
	}

	/// Fill `id` holds the group at `accepted` and awaits `awaiting` from now on; see
	/// [`held::Holds::set`].
	pub(super) fn hold_fill(&mut self, id: u64, accepted: Option<u64>, awaiting: Option<(ops::Range<u64>, Order)>) {
		let flips = self.fill_holds.set(id, accepted, awaiting);
		self.pin_held(flips);
	}

	/// Fill `id` holds nothing any more.
	pub(super) fn release_fill(&mut self, id: u64) {
		let flips = self.fill_holds.release(id);
		self.pin_held(flips);
	}

	/// Mark every copy of the group at `key` with `mark`, or stop, if it is still that
	/// incarnation.
	fn mark_kept(&self, (key, stamp): kept::Key, mark: cache::Mark, on: bool) {
		if let Some(slot) = self.lookup.get(&key).filter(|slot| slot.stamp == stamp) {
			for group in slot.copies() {
				group.cache_mark(mark, on);
			}
		}
	}

	/// Whether pressure passes over group `key` at incarnation `stamp`: a consumer pins it, or
	/// the track's floor keeps it while the floor is spared.
	fn kept(&self, key: u64, stamp: u32) -> bool {
		self.pins.pinned((key, stamp)) || (self.floor.contains((key, stamp)) && self.cache.floor_kept())
	}

	/// How long the cache retains the track's groups: the pool's idle window (or
	/// [`cache::DEFAULT_EXPIRY`] when it has none), clamped by the track's max age if set. What
	/// a floor may span.
	fn retention(&self) -> Duration {
		let expiry = self.cache.pool().expiry().unwrap_or(cache::DEFAULT_EXPIRY);
		self.info
			.as_ref()
			.and_then(|info| info.max_age)
			.map_or(expiry, |max_age| max_age.min(expiry))
	}

	/// Pin the groups in `groups` cached now, within the pool's pin budget, until
	/// [`Self::unpin`]. Returns the pin's id, or `None` when the budget cannot fit the groups
	/// no pin holds yet.
	pub(super) fn pin(&mut self, groups: (ops::Bound<u64>, ops::Bound<u64>)) -> Option<u64> {
		let pool = self.cache.pool().clone();
		// An inverted range names no group, where `BTreeMap::range` would panic.
		let inverted = match groups {
			(ops::Bound::Excluded(start), ops::Bound::Excluded(end)) => start >= end,
			(
				ops::Bound::Included(start) | ops::Bound::Excluded(start),
				ops::Bound::Included(end) | ops::Bound::Excluded(end),
			) => start > end,
			_ => false,
		};
		let keys: Vec<kept::Key> = match inverted {
			true => Vec::new(),
			false => self
				.lookup
				.range(groups)
				.filter(|(_, slot)| !slot.is_aborted())
				.map(|(key, slot)| (*key, slot.stamp))
				.collect(),
		};
		let size = keys
			.iter()
			.filter(|key| !self.pins.pinned(**key))
			.filter_map(|(key, _)| self.lookup.get(key))
			.map(Slot::cache_size)
			.fold(0u64, u64::saturating_add);
		if !pool.reserve_pins(size) {
			return None;
		}
		let (id, fresh) = self.pins.add(keys);
		for key in fresh {
			self.mark_kept(key, cache::Mark::Pinned, true);
		}
		pool.unreserve_pins(size);
		Some(id)
	}

	/// Drop pin `id`; a no-op once the track ended.
	pub(super) fn unpin(&mut self, id: u64) {
		for key in self.pins.remove(id) {
			self.mark_kept(key, cache::Mark::Pinned, false);
		}
	}

	/// The live edge moved past group `demoted`: admit it to the floor if the track keeps one
	/// and its session's budget fits it, then drop the floor's oldest groups once the ones after
	/// them span the floor alone. The floor is the pool's for a local track, clamped by the
	/// retention.
	fn floor_moved(&mut self, demoted: u64) {
		let floor = self.cache.floor().min(self.retention());
		if floor.is_zero() {
			// A retention cut to zero (a new max age) leaves nothing for the floor to span.
			self.release_floor();
			return;
		}
		let Some(latest) = self.latest_group.and_then(|key| self.lookup.get(&key)) else {
			return;
		};
		let latest = latest.arrived;
		if let Some(slot) = self
			.lookup
			.get(&demoted)
			.filter(|slot| slot.visible && !slot.is_aborted())
		{
			let key = (demoted, slot.stamp);
			if self.cache.floor_admit(slot.cache_size(), self.floor.listed) {
				self.floor.listed = true;
				self.floor.push(key);
				self.mark_kept(key, cache::Mark::Floor, true);
			}
		}
		while let Some((oldest, next)) = self.floor.oldest() {
			let current = self.is_current(oldest.0, oldest.1);
			// Where the group after the oldest starts: the next kept, or the live edge.
			let after = next
				.and_then(|(key, stamp)| self.lookup.get(&key).filter(|slot| slot.stamp == stamp))
				.map_or(latest, |slot| slot.arrived);
			if current && latest.duration_since(after) < floor {
				break;
			}
			self.floor.pop_oldest();
			self.mark_kept(oldest, cache::Mark::Floor, false);
		}
	}

	/// Give up the floor's protection, leaving its groups to eviction: the session is past its
	/// budget, and floors go before any live edge.
	pub(super) fn release_floor(&mut self) {
		for key in self.floor.take() {
			self.mark_kept(key, cache::Mark::Floor, false);
		}
	}

	/// How many groups the floor keeps.
	#[cfg(test)]
	pub(super) fn floor_len(&self) -> usize {
		self.floor.len()
	}

	/// Publishing ended: drop the ingress scope, whose session a reader still draining the
	/// track must not keep open. The groups already written keep their own meters.
	fn release_ingress(&mut self) {
		self.ingress = stats::Scope::default();
		self.ingest = stats::Ingest::default();
	}

	/// Meter ingress against `scope`, whose live groups sample one timeline for the track.
	fn attach_ingress(&mut self, scope: stats::Scope) {
		self.ingest = scope.ingest();
		self.ingress = scope;
	}

	/// No producer remains: stop protecting the live edge, so the pool's idle expiry
	/// reclaims every group once readers stop touching it, and a stale consumer can't
	/// pin the cache (and its frame buffers) forever.
	fn close_cache(&mut self) {
		self.cache.end_largest();
		if let Some(latest) = self.latest_group
			&& let Some(slot) = self.lookup.get(&latest)
		{
			slot.cache_demote();
			self.evict.push_back((latest, slot.stamp));
		}
		// An ended track keeps no floor and no pin: nothing would release the floor once the
		// producer is gone, and it would keep billing the session's live-edge budget, while a
		// pin's drop finds the track closed and takes no write, so it would keep spending the
		// pin budget.
		self.release_floor();
		for key in self.pins.clear() {
			self.mark_kept(key, cache::Mark::Pinned, false);
		}
	}

	/// End the track abruptly with `err`: abort the open groups nobody will finish, keep the
	/// finished ones for readers still draining, and stop protecting the live edge.
	///
	/// Returns where production stopped, snapshotted before the open group it may sit in
	/// goes (an abrupt end is exactly when a replacement route asks where to resume), and
	/// every unfinished copy, cached or not, to abort once the track lock is released, so a
	/// reader that already pulled one ends with `err` too and its writer fails.
	fn tear_down(&mut self, err: Error) -> (Option<Position>, OpenGroups) {
		self.release_ingress();
		// Nothing arrives after this to take a lent head.
		*self.lent.get_mut().unwrap_or_else(PoisonError::into_inner) = Lent::default();
		let resume = self.resume_position();
		let groups = self
			.lookup
			.values()
			.flat_map(Slot::copies)
			.filter(|group| !group.is_settled())
			.cloned()
			.chain(self.detached.drain(..).filter_map(|copy| copy.writing()))
			.collect();
		// A slot survives only on a copy holding the whole group. A finished bounded copy
		// serves no group reader, so it leaves the cache like an open one; a reader already
		// holding it keeps it, since its writer settled and it is not aborted above. An open
		// one leaves no verdict behind, as an aborted group does: it arrived, so a reader that
		// had not taken it asks for it again, as it would an evicted one.
		let open: Vec<u64> = self
			.lookup
			.iter()
			.filter(|(_, slot)| slot.visible && !slot.copies().any(|group| group.is_finished() || group.is_released()))
			.map(|(&key, _)| key)
			.collect();
		if !open.is_empty() {
			let now = self.cache.pool().now_wall();
			self.lost.expire(now, self.arrival_grace());
			for key in open {
				// Its frames go with it, so it holds nothing a fill could not hold again.
				self.lost.evicted(key, now, 0);
			}
			self.bill_lost();
		}
		self.lookup
			.retain(|_, slot| slot.copies().any(group::Handle::is_finished));
		let lookup = &self.lookup;
		self.visible.retain(|key| lookup.contains_key(key));
		self.bounds
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.retain(|key, _| lookup.contains_key(key));
		(resume, OpenGroups { groups, err })
	}

	/// Take `key` out of the cache, along with its checked start.
	fn remove_slot(&mut self, key: u64) -> Option<Slot> {
		let slot = self.lookup.remove(&key)?;
		self.visible.remove(&key);
		// The groups gone on either side of it now lie between the same two cached groups.
		// At `key` too: a fetched copy keeps the departure of the live group it stands in for.
		if self.departed.range(..=key).next_back().is_some_and(|(&departed, _)| {
			self.lookup
				.range(..key)
				.next_back()
				.is_none_or(|(&below, _)| departed > below)
		}) {
			self.forget_departed_above(key);
		}
		// The run it kept above it may expire now.
		if let Some(above) = key.checked_add(1)
			&& let Some(run) = self.dropped.get(&above).filter(|run| run.start == above).cloned()
		{
			self.rearm_drops(run);
		}
		self.bounds
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&key);
		Some(slot)
	}

	/// Record that this track's own publisher produced `key`, live or as a fill answered, so
	/// skipping what a handle left unclaimed never takes it, cached or not.
	pub(super) fn record_produced(&mut self, key: u64) {
		if let Some(end) = key.checked_add(1) {
			self.record_settled(key..end);
		}
	}

	/// Record that this track's own publisher produced or dropped `groups`, so a later append
	/// or released handle never skips them, even once the cache forgets the drop.
	fn record_settled(&mut self, groups: ops::Range<u64>) {
		if self.anchors.received() {
			return;
		}
		let start = self
			.appended
			.map_or(groups.start, |appended| groups.start.max(appended));
		if start < groups.end {
			self.produced.insert(start..groups.end);
		}
	}

	/// Record that the live feed delivered `key`, then fold the gaps that aged out.
	fn record_arrival(&mut self, key: u64, now: crate::clock::Instant) {
		self.arrivals.arrive(key, now);
		self.record_produced(key);
		// A feed still delivering keeps the gap above its last arrival open.
		self.refresh_tail(now);
		self.fold_arrivals(now);
	}

	/// Fold every gap in the arrivals a subscription's grace stopped waiting for: the grace
	/// the session's tail uses, from the max delay the track's subscribers ask for.
	fn fold_arrivals(&mut self, now: crate::clock::Instant) {
		// Only a gap folds, so an in-order feed never reads the subscriptions. While idle no
		// feed delivers, so no gap is late until the next one answers.
		if self.arrivals.has_gaps() && !matches!(self.feed, Feed::Idle { .. }) {
			self.arrivals.set_grace(self.arrival_grace());
			self.arrivals.expire(now);
		}
		// Only once something was lost, so an in-order feed still never reads the subscriptions.
		if !self.lost.is_empty() {
			self.lost.expire(now, self.arrival_grace());
			self.bill_lost();
		}
		self.bill_arrivals();
	}

	/// Bill the lost groups to the pool, after any change to them.
	fn bill_lost(&mut self) {
		let billed = self.lost.len() as u64 * miss::LOST_OVERHEAD;
		let before = self.lost_bill.size();
		if billed > before {
			self.lost_bill.add(billed - before);
		} else if billed < before {
			self.lost_bill.sub(before - billed);
		}
	}

	/// Forget the oldest lost groups until the debt is paid or `cap` bytes are freed,
	/// returning the bytes freed: a reader that had yet to take one gives it up, as once the
	/// grace passes.
	fn shed_lost(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		while self.debt > 0 && paid < cap && self.lost.forget_oldest() {
			let billed = self.lost_bill.size();
			self.bill_lost();
			let freed = billed.saturating_sub(self.lost_bill.size());
			self.debt -= freed.min(self.debt);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// Bill the arrivals' gaps to the pool, after any change to them. The run they split is
	/// the track's own, so an in-order feed bills nothing.
	fn bill_arrivals(&mut self) {
		let billed = self.arrivals.len().saturating_sub(1) as u64 * ledger::RUN_OVERHEAD;
		let before = self.arrivals_bill.size();
		if billed > before {
			self.arrivals_bill.add(billed - before);
		} else if billed < before {
			self.arrivals_bill.sub(before - billed);
		}
	}

	/// Fold the oldest gaps of the arrivals until the debt is paid or `cap` bytes are freed,
	/// returning the bytes freed: nothing waits on them any longer, as when their grace
	/// passes, so a reader parked on one judges it missing.
	fn shed_arrivals(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		while self.debt > 0 && paid < cap {
			let Some(gap) = self.arrivals.fold_oldest() else {
				break;
			};
			let billed = self.arrivals_bill.size();
			self.bill_arrivals();
			let freed = billed.saturating_sub(self.arrivals_bill.size());
			self.debt -= freed.min(self.debt);
			paid = paid.saturating_add(freed);
			self.cache.wakes().arrived(gap);
		}
		paid
	}

	/// How long a missing live group is waited for, from the max delay the track's
	/// subscribers ask for, bounded by the max age, or [`ledger::GRACE`] when neither bounds
	/// it, so every hole on a wire that never names a start is given up in finite time: for as
	/// long as it takes on a local track or a copy whose wire names every start. The one timer
	/// the tail, the arrivals, and a reader's misses all wait by.
	pub(super) fn arrival_grace(&self) -> Duration {
		if self.proven || !self.anchors.received() {
			return Duration::MAX;
		}
		let max_delay = clamp_max_delay(self.subscriptions.lock().max_delay(), self.max_age_bound());
		ledger::grace(max_delay)
	}

	/// Refuse a request nobody published with `err`, waking the subscribes waiting on it.
	/// No producer ever wrote to it, so there is nothing to tear down, but a fill answered
	/// before the refusal may have cached the live edge, which nothing protects anymore.
	fn reject(&mut self, err: Error, retry: Option<Duration>) {
		self.release_ingress();
		let released = self.outcome.is_released();
		self.outcome = Outcome::Aborted {
			err,
			end: None,
			resume: None,
			retry,
		};
		if !released {
			self.close_cache();
		}
	}

	/// Attach the publisher's immutable metadata without replacing it with local cache policy.
	fn install(&mut self, info: Info) {
		self.cache.set_publisher(info.priority);
		// A replaced max age moves every parked read's budget.
		if self.info.replace(info).is_some() {
			self.cache.wakes().wake_all();
		}
	}

	/// Create the shared state for a track under `broadcast`, along with the cache
	/// account it and its groups charge into.
	///
	/// The account holds a [`kio::Weak`] back to this state: a group must be able to
	/// settle the track's eviction debt as it writes, but the track owns its cached
	/// groups, so anything stronger would make the pair immortal.
	fn spawn(broadcast: Arc<broadcast::Info>, meta: bool) -> kio::Producer<Self> {
		let state = kio::Producer::new(Self {
			broadcast: broadcast.clone(),
			meta,
			..Default::default()
		});
		let cache = cache::Track::new(
			broadcast.pool.clone(),
			broadcast.frames.clone(),
			broadcast.edges.clone(),
			state.downgrade(),
		);
		let mut new = state.write().ok().expect("a new track is open");
		new.drops_bill = cache.extra();
		new.arrivals_bill = cache.extra();
		new.subscriptions.lock().account = Some(cache.clone());
		new.lost_bill = cache.extra();
		new.cache = cache;
		drop(new);
		state
	}

	/// A new group of this track, charged to its cache and metered as ingress: a metadata
	/// copy's holds each frame's header alone. A `live` group, one the publisher sends
	/// rather than one answering a fill, samples the track's timeline too: a subscription
	/// may deliver history as well, which the timeline tells apart as its frames complete.
	fn new_group(&self, info: group::Info, track: Info, live: bool) -> group::Producer {
		let group = match self.meta {
			true => group::Producer::new_meta(info, track, self.cache.clone()),
			false => group::Producer::new(info, track, self.cache.clone()),
		};
		let group = group.with_meter(self.ingress.meter());
		match live {
			true => group.with_timing(self.ingest.timing().clone()),
			false => group,
		}
	}

	/// Record a written key. It raises the largest too, so a later group below it never
	/// changes it, even one below a reached end.
	///
	/// `answers` when it is a group subscribers receive, which answers a pending refresh.
	///
	/// The demand wakes it owes wait in [`Self::deferred`] for the caller to fire once its guard
	/// is released.
	fn advance(&mut self, key: u64, answers: bool) {
		let kept = self.kept_drops();
		self.max_key = Some(self.max_key.map_or(key, |max| max.max(key)));
		self.rearm_drops(kept..u64::MAX);
		self.cache.advance_largest(Position::group(key));
		let wakes = self.subscriptions.lock().wrote(key, answers);
		self.deferred
			.extend(wakes.into_iter().filter(|wakes| !wakes.is_empty()));
	}

	/// Take the wakes [`Self::advance`] deferred, to fire once the state guard is released.
	pub(super) fn deferred(&mut self) -> Deferred {
		Deferred(std::mem::take(&mut self.deferred))
	}

	/// One past every key this track holds, or 0 on an empty track: where the live edge
	/// stands against the end. No key exceeds the reserved `u64::MAX`, so it never overflows.
	fn next_key(&self) -> u64 {
		self.max_key.map_or(0, |max| max + 1)
	}

	/// The copy of the feed's `key` that still answers from `frame_start`, if any.
	///
	/// A dead (aborted or evicted) copy holds nothing, and neither does one that starts
	/// above `frame_start`: it cannot answer a request from there. A fetched backfill never
	/// holds the key against the feed: subscribers read only the feed's groups.
	fn holding_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.lookup.get(&key).filter(|slot| slot.visible)?;
		self.covering_group(key, frame_start)
	}

	/// Insert a freshly-created group into the cache.
	///
	/// Updates the live edge, demoting the previous latest into the eviction order;
	/// the current latest is never enqueued, which is what protects it from
	/// eviction. `visible` controls arrival-order delivery: publisher-produced
	/// groups reach subscribers, fetched backfill is served by key only. A group
	/// counts as content only once [`Self::reveal`] reports its first frame or finish.
	fn insert_group(&mut self, group: &group::Handle, visible: bool) {
		self.latch_settled();
		let key = group.start;
		self.lost.cached(key);
		if visible {
			self.contents.remove(key);
		}
		group.register_content(&self.contents);
		self.next_stamp = self.next_stamp.wrapping_add(1);
		let stamp = self.next_stamp;

		// The live edge is tracked separately from `max_key`, which can run past
		// any cached group: demotion must still fire when the next group lands beyond it.
		let mut demoted = None;
		if self.latest_group.is_none_or(|latest| key >= latest) {
			// Demote the previous latest: it joins the eviction order (and the
			// pool's access average) like any other cached group.
			if let Some(latest) = self.latest_group
				&& key > latest
				&& let Some(prev) = self.lookup.get(&latest)
			{
				prev.cache_demote();
				self.evict.push_back((latest, prev.stamp));
				demoted = Some(latest);
			}
			self.latest_group = Some(key);
		}
		if visible {
			if let Feed::Live { first, .. } = &mut self.feed {
				first.get_or_insert(key);
			}
			self.newest_produced = self.newest_produced.max(Some(key));
		}
		if self.protects(key) {
			// Billed to the session as its newest live edge, which pays for it if the
			// session holds too many.
			group.cache_promote();
			self.cache.edge_moved();
		} else {
			group.cache_demote();
			self.evict.push_back((key, stamp));
		}

		self.advance(key, visible);
		if !visible {
			self.fetched += 1;
		}
		// A publisher may re-create a group it cut; the key is no longer given up.
		if visible
			&& self.drops.contains_key(&key)
			&& let Some(end) = key.checked_add(1)
		{
			self.change_drops(key..end, None);
		}
		let now = self.cache.pool().now_wall();
		if visible {
			self.record_arrival(key, now);
		}
		self.cached += 1;
		let replaced = self.lookup.insert(
			key,
			Slot {
				group: group.clone(),
				stamp,
				cached: self.cached,
				visible,
				arrived: now,
				head: None,
			},
		);
		match visible {
			true => {
				// Held again, so it is no longer gone.
				self.departed.remove(&key);
				self.visible.insert(key)
			}
			false => self.visible.remove(&key),
		};
		// A fill holds the group from the moment it lands: the pool's next write may evict
		// anything else before the fill's reader gets to it.
		if let Some(replaced) = &replaced {
			for copy in replaced.copies() {
				for mark in cache::Mark::ALL {
					copy.cache_mark(mark, false);
				}
			}
		}
		let flips = self.fill_holds.land(key);
		self.pin_held(flips);
		if self.fill_holds.holds(key) {
			group.cache_mark(cache::Mark::Held, true);
		}
		if let Some(demoted) = demoted {
			self.floor_moved(demoted);
		}
		if replaced.is_some() {
			self.bounds
				.get_mut()
				.unwrap_or_else(PoisonError::into_inner)
				.remove(&key);
		}
		self.cache.wakes().arrived(key..=key);
		if visible {
			// Readers and group demand reach it at once. Its arrival starts the wall clock of
			// the reads it succeeds, but it counts as content only once it starts.
			self.arrival.push_back(Arrived {
				at: self.next_arrival,
				key,
				stamp,
			});
			self.next_arrival += 1;
			self.compact_arrival();
			// Publishes the landing to reads judging expiry without the track lock, then
			// checks for one parked. Reveal only holds a read lock and cannot use the shortcut.
			if self.cache.wakes().land(key) {
				self.wake_landed(key);
			}
		}
	}

	/// Count `group` as content now that its first frame opened or it finished, if it
	/// still holds its slot: wake the reads it succeeds. Returns whether an answer or the
	/// edge waits on it, which the caller shows with [`Self::shown`] under the write lock.
	///
	/// Takes the read lock so a group starting wakes only the reads it can move, not every
	/// reader parked on the track.
	pub(super) fn reveal(&self, group: &group::Handle) -> bool {
		let key = group.start;
		match self.lookup.get(&key) {
			Some(slot) if slot.visible && slot.group.is_clone(group) && !slot.group.is_aborted() => {}
			_ => return false,
		}
		self.wake_landed(key);
		matches!(self.feed, Feed::Answered { from } if key >= from)
			|| self.edge == (EdgeSource::FirstGroup { shown: false })
	}

	/// Wake the reads a group landing at `key` succeeds.
	fn wake_landed(&self, key: u64) {
		let below = self
			.live(..key)
			.rev()
			.find(|(_, slot)| slot.is_shown())
			.map(|(below, _)| *below);
		let oldest = self.lookup.first_key_value().map_or(key, |(oldest, _)| *oldest);
		self.cache.wakes().landed(below, key, oldest);
	}

	/// Content at `key` became readable: an answer waiting on it now shows, and so does the
	/// edge of a copy that learns it from its first group.
	pub(super) fn shown(&mut self, key: u64) {
		if let EdgeSource::FirstGroup { shown } = &mut self.edge {
			*shown = true;
		}
		if let Feed::Answered { from } = self.feed
			&& key >= from
		{
			self.go_live(Some(from));
		}
	}

	/// Admit a freshly-created group: settle eviction debt first (so the newcomer
	/// can never be a victim of the very write that created it), insert it, then
	/// expire idle groups.
	fn commit_group(&mut self, group: &group::Handle) {
		self.charge_debt();
		self.insert_group(group, true);
		self.evict_expired();
	}

	/// Accrue and pay eviction debt for everything written since the last charge:
	/// this track's account, which the groups' charges feed on every frame (so
	/// growth on already-demoted groups and backfill is billed too).
	///
	/// Runs BEFORE the new group is inserted, so a brand-new entry is never a
	/// victim of the very write that created it. A track whose oldest content is
	/// staler than the pool-wide average access time accrues at double rate, so
	/// stale-heavy tracks drain first.
	///
	/// Also runs from the frame-write path via [`cache::Track::settle`], which is
	/// why it's reachable from the account, so a track that only appends frames to
	/// open groups still pays.
	pub(super) fn charge_debt(&mut self) {
		let written = self.cache.take_written();
		let pool = self.cache.pool().clone();
		// Held heads go first: they are a failed copy's frames that no track can evict.
		pool.reclaim_held();
		self.pay_written(&pool, written);
	}

	/// [`Self::charge_debt`] for the records a peer's drops left in this track's arrivals and
	/// lost groups: the track pays with its own content and records first, and the pool-wide
	/// held-head reclaim only runs for what that leaves, so a flood of drops never costs
	/// another broadcast a held head the track could have paid for itself.
	fn charge_dropped(&mut self) {
		let written = self.cache.take_written();
		let pool = self.cache.pool().clone();
		self.pay_written(&pool, written);
		if self.debt > 0 {
			pool.reclaim_held();
		}
	}

	/// Accrue the debt `written` bytes owe and pay what one write may.
	fn pay_written(&mut self, pool: &cache::Pool, written: u64) {
		match pool.accrue(written) {
			Some(mut accrued) => {
				if self.oldest_is_stale(pool) {
					accrued = accrued.saturating_mul(2);
				}
				// What the pool doesn't spare bounds what eviction could ever free, keeping a
				// track that can't pay (everything protected) from hoarding a stale schedule.
				self.debt = self.debt.saturating_add(accrued).min(pool.reclaimable());
				// Cap each payment at twice what was written so one write never dumps
				// a deep backlog at once; the remainder carries to the next write.
				let cap = written.saturating_mul(2);
				self.pay_debt(pool, cap, Payment::Write);
			}
			// Within its target there is nothing to work off, and stale debt would
			// cause a spurious eviction burst at the next pressure spike.
			None => self.debt = 0,
		}
	}

	/// Pay up to `share` bytes of the pool's excess now, as [`cache::Pool::resize`] asks of
	/// every track when it shrinks: stalest whole groups past the pool's mean access time,
	/// never records, frames being read, or the live edge. Returns what it freed.
	pub(super) fn reclaim(&mut self, share: u64) -> u64 {
		let pool = self.cache.pool().clone();
		// Paid from a budget of its own, so what the shrink leaves unpaid never becomes debt a
		// later write pays by shedding what a shrink spares.
		let owed = std::mem::replace(&mut self.debt, share.min(pool.reclaimable()));
		let budget = self.debt;
		let paid = self.pay_debt(&pool, share, Payment::Shrink);
		self.debt = owed.saturating_sub(budget - self.debt);
		paid
	}

	/// Whether this track's oldest evictable group was accessed at or before the
	/// pool-wide average, doubling the debt it accrues. A dead entry at the front
	/// just reads as not-stale until the next payment or expiry cleans it up.
	fn oldest_is_stale(&self, pool: &cache::Pool) -> bool {
		let Some(average) = pool.average() else {
			return false;
		};
		let Some((key, stamp)) = self.evict.front() else {
			return false;
		};
		let Some(slot) = self.lookup.get(key) else {
			return false;
		};
		slot.stamp == *stamp && !slot.is_aborted() && slot.cache_accessed() <= average
	}

	/// Abort this track's stalest groups until the outstanding debt is paid, or
	/// `cap` bytes have been freed by this call.
	///
	/// Deliberately approximate, Redis-style: at most a handful of live candidates
	/// are examined per call, from the front of the eviction order. A group
	/// accessed more recently than the pool-wide average is protected and rotates
	/// to the back, so fresh content in this track never dies while staler content
	/// survives elsewhere; the unfreed bytes keep the pool over budget, shifting
	/// the debt onto the tracks holding that staler content. When the next victim
	/// is larger than the remaining debt it is left in place and the debt carries
	/// over, so a small write never evicts a huge group (once the debt does cover
	/// it, that one victim may overshoot `cap`). Returns the bytes it freed.
	///
	/// A [`Payment::Shrink`] offers every candidate rather than a handful, since no later
	/// write retries it, and stops after the whole groups: with no write to pay for, nothing
	/// justifies costing a reader its records or the frames it is reading.
	fn pay_debt(&mut self, pool: &cache::Pool, cap: u64, payment: Payment) -> u64 {
		let average = pool.average().unwrap_or(0);
		// A write samples a handful of candidates; a shrink, which nothing retries, offers
		// every one.
		let scan = match payment {
			Payment::Write => EVICT_SCAN,
			Payment::Shrink => self.evict.len(),
		};
		let mut paid = 0u64;
		let mut scanned = 0usize;
		let mut fresh = Vec::new();
		// Whether every cold group was offered, so a debt left at the end is one the track
		// itself cannot pay.
		let mut swept = true;
		for _ in 0..self.evict.len() {
			if self.debt == 0 || paid >= cap || scanned >= scan {
				swept = self.debt == 0 || paid >= cap;
				break;
			}
			let Some((key, stamp)) = self.evict.pop_front() else {
				break;
			};
			let Some(slot) = self.lookup.get(&key) else {
				// Evicted or expired; discard the dead entry.
				continue;
			};
			if slot.stamp != stamp {
				// A historical hint; the live entry is elsewhere in the queue.
				continue;
			}
			if slot.is_aborted() {
				// Aborted upstream: the frames are already gone, reclaim the slot.
				self.reclaim_aborted(key);
				continue;
			}
			// A spared group counts too, as the expiry scan's do, so held groups never stretch
			// one payment over the whole queue.
			scanned += 1;
			if self.spares(key) || self.kept(key, stamp) {
				// The live edge is never enqueued, but tolerate finding it anyway; a group a
				// fill holds waits for its reader, which takes it next; a consumer's pin or the
				// floor keeps one past pressure.
				self.evict.push_back((key, stamp));
				continue;
			}

			// Protected: accessed more recently than the average (a fresh insert,
			// an active reader, or a FETCH hit, which also covers a backfill still
			// being filled). Rotate to the back, but shed its front below if the debt
			// outlives the scan.
			if slot.cache_accessed() > average {
				self.evict.push_back((key, stamp));
				fresh.push(key);
				continue;
			}
			// The full footprint including overhead, so even empty groups repay
			// their share of the budget when evicted.
			let size = slot.cache_size();
			// A shrink has no later write to carry the rest to, so its last victim may overshoot.
			if size > self.debt && payment == Payment::Write {
				self.evict.push_front((key, stamp));
				return paid;
			}

			// The lost entry an eviction leaves is paid out of what it frees, so a payment
			// never leaves the pool over its target by the entries it made. The cap bounds
			// what one write evicts, so it counts the whole group.
			let billed = self.lost_bill.size();
			self.evict_for_debt(key);
			let freed = size.saturating_sub(self.lost_bill.size().saturating_sub(billed));
			self.debt -= freed.min(self.debt);
			paid = paid.saturating_add(size);
		}
		if payment == Payment::Shrink {
			return paid;
		}
		// Then the arrivals' oldest gaps, which costs a reader only the wait for a late group, as
		// the grace passing would.
		if self.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_arrivals(cap - paid));
		}
		// Then the oldest lost groups, which costs a reader only the refill of a group it may
		// no longer want.
		if self.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_lost(cap - paid));
		}
		// Then the drop set, oldest keys first: losing a run costs a reader a judgment or
		// a fill, never content being read.
		if self.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_drops(cap - paid));
		}
		// No cold group left to pay with: shed the front of the groups that could not go
		// whole, the ones being read and then the live edge, so neither grows without bound.
		// A finished live edge is pinned instead: it no longer grows, and a new reader starts
		// from it. A consumer's pin keeps a growing one whole too, as it keeps any group.
		let latest = self.latest_group.filter(|latest| {
			self.protects(*latest)
				&& !self.fill_held(*latest)
				&& self
					.lookup
					.get(latest)
					.is_none_or(|slot| !self.kept(*latest, slot.stamp))
		});
		fresh.extend(latest);
		for key in fresh {
			if self.debt == 0 || paid >= cap {
				break;
			}
			let Some(slot) = self.lookup.get(&key) else {
				continue;
			};
			for group in slot.copies() {
				let budget = cap - paid.min(cap);
				let freed = match Some(key) == latest {
					true => group.shed_growing(self.debt, budget),
					false => group.shed(self.debt, budget),
				};
				self.debt -= freed.min(self.debt);
				paid = paid.saturating_add(freed);
			}
		}
		// Then the flights, which readers ride for the same reason, cached group or not.
		for flight in self.flights.values().flatten() {
			if self.debt == 0 || paid >= cap {
				break;
			}
			if let Some(group) = flight.held() {
				let freed = group.shed(self.debt, cap - paid.min(cap));
				self.debt -= freed.min(self.debt);
				paid = paid.saturating_add(freed);
			}
		}
		// Last, the readers' records: nothing cheaper is left, so each reader folds what it
		// settled for good, and one that cannot ends rather than forgo a promise.
		if swept && self.debt > 0 && paid < cap {
			self.cache.owe_readers(&mut self.debt);
		}
		paid
	}

	/// Shed the frames each copy's fastest reader took of the live edge its session queued at
	/// its `moves`th move, if it is still the edge: the session holds more live edges than its
	/// budget, and this one moved longest ago.
	///
	/// The group stays cached, its timeline intact, so it still marks where the live edge is:
	/// a live join is placed and staleness is judged as before, and a reader reaching a shed
	/// frame reads `Error::Stream(StreamError::Evicted)`, as after any shed.
	pub(super) fn shed_edge_taken(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_taken();
		}
	}

	/// Shed every frame of the live edge queued at its `moves`th move, read or not, and abort
	/// each copy still receiving a frame, which cannot be shed: the session is past its budget
	/// with no frame its readers took left to shed.
	pub(super) fn shed_edge_all(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_all();
		}
	}

	/// The copies of the live edge its session queued at its `moves`th move, if it is still
	/// the edge.
	fn edge_copies(&self, moves: u64) -> impl Iterator<Item = &group::Handle> {
		self.latest_group
			.filter(|latest| self.cache.edge_is(moves) && self.protects(*latest))
			.and_then(|latest| self.lookup.get(&latest))
			.into_iter()
			.flat_map(Slot::copies)
	}

	/// Shed up to `excess` bytes of the live edge's older frames, keeping the newest of an
	/// open group: the session is past its budget with no other live edge left to shed.
	pub(super) fn shed_edge(&mut self, excess: u64) {
		let Some(slot) = self
			.latest_group
			.filter(|latest| self.protects(*latest))
			.and_then(|latest| self.lookup.get(&latest))
		else {
			return;
		};
		let mut freed = 0u64;
		for group in slot.copies() {
			if freed >= excess {
				break;
			}
			// Whatever the frames' sizes: the budget, not a write, decides what goes.
			freed = freed.saturating_add(group.shed(u64::MAX, excess - freed));
		}
	}

	/// Group `key` once cached, `None` once the feed starts past it or ends before it,
	/// and pending while it still may land.
	fn landing(&self, key: u64) -> Poll<Option<group::Consumer>> {
		if let Some(slot) = self.lookup.get(&key)
			&& slot.serves_end()
		{
			return Poll::Ready(Some(slot.serving().consume()));
		}
		match self.start.key().is_some_and(|start| start > key) || self.final_key().is_some_and(|fin| fin <= key) {
			true => Poll::Ready(None),
			false => Poll::Pending,
		}
	}

	/// A live group, or a verdict from its arrival record, independent of stream order:
	/// the error it was given up with, or `None` once it is gone or never coming.
	fn poll_arrival(
		&self,
		key: u64,
		now: crate::clock::Instant,
		grace: Duration,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		if let Poll::Ready(Some(group)) = self.landing(key) {
			return Poll::Ready(Ok(Some(group)));
		}
		if let Some(err) = self.given_up(key) {
			return Poll::Ready(Err(err));
		}
		if self.landing(key).is_ready()
			|| key.checked_add(1).is_some_and(|end| self.arrivals.covers(key..end))
			|| self.arrivals.folds_at(key, grace).is_some_and(|at| at <= now)
		{
			return Poll::Ready(Ok(None));
		}
		self.cache.wakes().watch_arrival(key, waiter);
		Poll::Pending
	}

	/// Whether a group in `groups` may still land from the live feed, by the rule
	/// [`Self::poll_arrival`] applies: not accounted for, not dropped, within the feed, and
	/// in a gap a later arrival opened less than `grace` ago, or that nothing later opened.
	/// Below the first arrival only when the feed was asked to start lower, as `floor` says.
	/// With `delivered`, only a group it lacks counts. Parks `waiter` until the gap folds. A
	/// copy whose wire names every start waits however long `grace` would have given up.
	fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		let grace = match self.proven {
			true => Duration::MAX,
			false => grace,
		};
		self.find_landable(groups, floor, grace, |open, folds| {
			if delivered.is_some_and(|delivered| delivered.covers(open)) {
				return None;
			}
			if let Some(at) = folds {
				self.cache.watch_wall(at, waiter);
			}
			Some(())
		})
		.is_some()
	}

	/// The first `f` answers of the runs of `groups` that may still land from the live
	/// feed, lowest first, by the rule [`Self::may_land`] applies.
	fn find_landable<R>(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		mut f: impl FnMut(ops::Range<u64>, Option<crate::clock::Instant>) -> Option<R>,
	) -> Option<R> {
		let start = match floor {
			true => groups.start,
			false => groups.start.max(self.arrivals.lowest()?),
		};
		let start = start.max(self.start.key().unwrap_or(0)).max(self.unproven());
		let end = groups.end.min(self.final_key().unwrap_or(u64::MAX));
		let now = self.cache.pool().now_wall();
		for (gap, opened) in self.arrivals.gaps(start..end) {
			let folds = opened.and_then(|opened| opened.checked_add(grace));
			if folds.is_some_and(|folds| now >= folds) {
				continue;
			}
			let found = self.drops.gaps(&gap).find_map(|open| {
				self.lost
					.not_dropped(&open)
					.flat_map(|open| self.outside_spans(open))
					.find_map(|open| f(open, folds))
			});
			if found.is_some() {
				return found;
			}
		}
		None
	}

	/// When the grace folds for the lowest key of `keys` the live feed has not accounted for
	/// a reader under `drift`: not arrived, without a verdict settling it, before the track's
	/// end, and in a gap whose grace has not folded. A stale verdict that does not settle the
	/// reader is no verdict: it asks the group again, and only the answer, in `misses`, counts.
	/// `None` with none left. Unlike [`Self::find_landable`], a key below where the feed starts
	/// counts.
	fn unaccounted(
		&self,
		keys: ops::Range<u64>,
		drift: &Drift,
		grace: Duration,
		misses: Option<&miss::Misses>,
	) -> Option<Option<crate::clock::Instant>> {
		let end = keys.end.min(self.final_key().unwrap_or(u64::MAX));
		let now = self.cache.pool().now_wall();
		for (gap, opened) in self.arrivals.gaps(keys.start.max(self.unproven())..end) {
			let folds = opened.and_then(|opened| opened.checked_add(grace));
			if folds.is_some_and(|folds| now >= folds) {
				continue;
			}
			let open = match misses {
				Some(misses) => misses.unanswered(self, gap, drift),
				None => miss::unsettled(self, gap, drift),
			};
			if !open.is_empty() {
				return Some(folds);
			}
		}
		None
	}

	/// The end of what the arrivals forgot to stay within their bound: a group below it they
	/// do not cover may have arrived already, so a reader asks for it rather than wait on the
	/// live feed, which delivers each group once.
	fn unproven(&self) -> u64 {
		self.arrivals.forgotten().unwrap_or(0)
	}

	/// The lowest group in `groups` and `window` a key-order reader still waits for:
	/// one only a subscription owes, so a received copy's live feed may still land it. Not a
	/// group accounted for by its arrivals (since evicted or aborted), dropped,
	/// outside the feed, or in a gap its grace stopped waiting for. A track's own publisher owes
	/// every key it has not produced, skipped, or dropped while a [`Requests`] handle may still
	/// create it, until it finishes: a relayed reader waits on the same key, so a direct one
	/// does too. Without a handle, only appends produce, and they skip what they pass.
	fn owed(&self, groups: ops::Range<u64>, window: &Window) -> Option<u64> {
		if self.outcome.is_released() || !self.readable() {
			return None;
		}
		let asked = match self.anchors.received() {
			// A start still pending at no floor waits on SUBSCRIBE_START: groups arrive newest
			// first, so the feed may start below the first to arrive.
			true => self.start.key().is_some() || self.start == FeedStart::Pending(None),
			false if self.final_key().is_none() && self.fills_fetches() => true,
			false => return None,
		};
		self.find_landable(groups, asked, self.arrival_grace(), |open, _| {
			window.clip(open).map(|run| run.start)
		})
	}

	/// Record the declared first key of the live feed, replacing any earlier
	/// declaration: the signal is scoped to the current subscription's demand,
	/// which may legitimately move in either direction. `None` clears it (the
	/// demand dropped to the live edge, whose floor is unknown until declared).
	///
	/// A declared start asks the feed for every group from it, so a gap in the arrivals at
	/// or above it, and a pending tail above the last arrival, is waited for a fresh grace:
	/// the feed may only now be sending it.
	fn set_start(&mut self, start: FeedStart) {
		self.latch_settled();
		self.start = start;
		if let Some(start) = start.key() {
			self.cache.wakes().arrived(..start);
			let now = self.cache.pool().now_wall();
			self.arrivals.demand(start..u64::MAX, now);
			self.refresh_tail(now);
		}
	}

	/// Restart a received copy's tail grace from `now`, once it is waiting one out.
	fn refresh_tail(&mut self, now: crate::clock::Instant) {
		if let Some(tail) = self.outcome.end_mut().and_then(|end| end.tail.pending_mut()) {
			*tail = now;
		}
	}

	/// Record the exclusive end, rejecting a second end, one that would orphan
	/// already-produced groups, or one inside a group that already holds a frame past it.
	/// A mid-group end caps that group, so no later write can land past it either.
	fn set_end(&mut self, end: Position) -> Result<()> {
		if !matches!(self.outcome, Outcome::Open) {
			return Err(Error::Closed);
		}
		self.refuse_dropped_past(end)?;
		self.declare(end, TailState::Local, false)
	}

	/// End the track for [`Producer::finish`]: past its newest group, or past the highest group
	/// this track's own publisher gave up above it with [`Requests::drop_groups`], so that drop
	/// stays a gap before the end at every hop. A fill's miss there answers a reader that asked
	/// past what the source had, so the end forgets it instead (see [`Self::declare`]). The keys
	/// between the newest group and that drop the publisher never produced or gave up are
	/// skipped, as an append past them would: finishing says nothing follows the newest group,
	/// and a reader would otherwise wait on them for as long as the producer is held.
	fn finish_local(&mut self) -> Result<()> {
		let next = self.next_key();
		let end = self.own_dropped_end(next).map_or(next, |end| end.max(next));
		self.set_end(Position::group(end))?;
		if next >= end {
			return Ok(());
		}
		let mut holes = RangeSet::new();
		holes.insert(next..end);
		for run in self.produced.iter() {
			holes.remove(run.clone());
		}
		for (run, _) in self.drops.overlapping(&(next..end)) {
			holes.remove(run.clone());
		}
		// Skipped outright, not through `settle_run`: a local track keeps every drop at or above
		// its edge (see `kept_drops`), so `dropped_span`'s guard against forgotten fill drops says
		// nothing here, and widening it over these keys would report them lost.
		for run in holes.iter().cloned().collect::<Vec<_>>() {
			self.skip_groups(run);
		}
		Ok(())
	}

	/// One past the highest group at or past `from` this track's own publisher gave up with
	/// [`Requests::drop_groups`]. Those drops at or above `appended` are in `produced` (see
	/// [`Self::record_settled`]), and a local track keeps every drop at or above its edge (see
	/// [`Self::kept_drops`]).
	fn own_dropped_end(&self, from: u64) -> Option<u64> {
		if self.anchors.received() {
			return None;
		}
		(self.produced.iter().rev())
			.take_while(|run| run.end > from)
			.find_map(|run| {
				let run = run.start.max(from)..run.end;
				(self.drops.overlapping(&run))
					.filter(|(_, hole)| **hole != Hole::Skip)
					.map(|(drop, _)| drop.end.min(run.end))
					.next_back()
			})
	}

	/// Refuse an end this track's own publisher declares at or below a group it gave up with
	/// [`Requests::drop_groups`]: it contradicts itself. Every other drop there is forgotten
	/// instead (see [`Self::declare`]): a copy's wire verdict, since refusing it would fail the
	/// session every broadcast on it shares, a fill's miss, which answers a reader that asked
	/// past what the source had, and anything a teardown ending a track nobody wants finds.
	fn refuse_dropped_past(&self, end: Position) -> Result<()> {
		let fin = end.final_key().ok_or(coding::BoundsExceeded)?;
		if self.anchors.received() || fin == u64::MAX {
			return Ok(());
		}
		// The publisher's own drops at or above `appended` are in `produced` (see
		// `record_settled`), which holds every key at or past an end above the newest group, while
		// a fill's are not. A group created there is refused by `declare` already.
		let own = |run: &ops::Range<u64>| self.produced.overlaps(&(run.start.max(fin)..run.end));
		if (self.drops.overlapping(&(fin..u64::MAX))).any(|(run, hole)| *hole != Hole::Skip && own(run)) {
			return Err(Error::ProtocolViolation);
		}
		Ok(())
	}

	/// Declare `end` on an open track, or one whose declared end it refines (the declared end
	/// already taken out of `outcome`), carrying over that end's `tail` and settling.
	fn declare(&mut self, end: Position, tail: TailState, settled: bool) -> Result<()> {
		let fin = end.final_key().ok_or(coding::BoundsExceeded)?;
		if let Some(max) = self.max_key
			&& fin <= max
		{
			return Err(Error::ProtocolViolation);
		}
		if end.frame != 0
			&& let Some(slot) = self.lookup.get(&end.group)
		{
			for (capped, group) in slot.copies().enumerate() {
				if let Err(err) = group.limit(Some(end.frame)) {
					// A refused end declares nothing, so it caps nothing either.
					for group in slot.copies().take(capped) {
						let _ = group.limit(None);
					}
					return Err(err);
				}
			}
		}
		// Nothing at or past the end exists: a copy's drop or stale verdict recorded there before
		// the end was known is forgotten, or a reader would ask for what can never arrive.
		self.lost.forget_dropped_from(fin);
		let past: Vec<ops::Range<u64>> = match fin {
			u64::MAX => Vec::new(),
			fin => (self.drops.overlapping(&(fin..u64::MAX)))
				.filter(|(_, hole)| **hole != Hole::Skip)
				.map(|(run, _)| run.start.max(fin)..run.end)
				.collect(),
		};
		for run in past {
			self.change_drops(run, None);
		}
		self.outcome = Outcome::Ending(End {
			at: end,
			tail,
			settled: AtomicBool::new(settled),
		});
		// The feed ends here, though a copy may stay cached to serve what it holds.
		self.ingest.stop();
		self.cache.declare_end();
		self.cache.wakes().arrived(fin..);
		Ok(())
	}

	/// The declared end's position.
	fn declared(&self) -> Option<Position> {
		self.outcome.end().map(|end| end.at)
	}

	/// The first group the end excludes whole: one past the last group that may exist.
	fn final_key(&self) -> Option<u64> {
		self.declared().and_then(Position::final_key)
	}

	/// Cap a new group the end cuts, so it never holds a frame past the end.
	fn cap(&self, group: &group::Handle) -> Result<()> {
		match self.declared() {
			Some(end) if end.frame != 0 && end.group == group.start => group.limit(Some(end.frame)),
			_ => Ok(()),
		}
	}

	/// Whether the track has reached its end: the final boundary is set and the live
	/// edge has caught up to it, so no further group can arrive. A future boundary
	/// (declared via [`Producer::finish_at`] ahead of the live edge) stays incomplete
	/// until the remaining groups are produced, the last producer drops without them, or,
	/// on a received copy, the grace for them passes. Drives the end-of-stream signal from
	/// the read methods (`recv_group` / `next_group` / `read_frame` return `None`).
	///
	/// An abort before the end settled wins over it: a group below the boundary was
	/// still open, so the track was cut off rather than ended.
	fn is_complete(&self) -> bool {
		match &self.outcome {
			Outcome::Ending(end) => end
				.at
				.final_key()
				.is_some_and(|fin| self.reaches(fin) && !self.awaits_tail(fin)),
			// A declared end the last producer dropped short of.
			Outcome::Sealed(_) => true,
			// An abort wins unless the end had already settled: a group below it was still open.
			Outcome::Aborted { end, .. } => end.as_ref().is_some_and(End::settled),
			Outcome::Open | Outcome::Dropped { .. } => false,
		}
	}

	/// An ended wire copy can still place time ranges through an upstream probe.
	fn awaits_time_answer(&self, window: &Window) -> bool {
		self.anchors == Anchors::Wire
			&& !self.starts_at_keys
			&& !self.outcome.is_final()
			&& window.asks().next().is_some()
			&& self.fills.read().has_handlers()
	}

	/// Whether a bounded window reads from the cache: whenever readers may, and on a copy no
	/// subscription feeds, whose groups in the window are the groups themselves however old
	/// its live edge is. An open window still waits for the feed.
	fn serves_bounded(&self, window: &Window) -> bool {
		self.readable() || self.fed.is_none() && window.end().is_some()
	}

	/// Whether the live edge reached `fin`, counting a gap up to it that was wholly given up
	/// (skipped or dropped), or a received copy's tail decides it instead: what it still
	/// misses up to `fin` is waited for only while the subscription owes it.
	fn reaches(&self, fin: u64) -> bool {
		let edge = self.next_key();
		edge >= fin
			|| self.outcome.end().is_some_and(|end| end.tail.is_received())
			|| self.drops.gaps(&(edge..fin)).next().is_none()
	}

	/// Whether the largest can no longer advance while a producer is still held: the track
	/// reached its declared end, and the largest group's content is final. Every key below
	/// the end raised it already, and a group name fixes its content, so no legal write moves
	/// it after this: not a late group below it, nor a recreated or fetched copy of it.
	fn largest_settled(&self) -> bool {
		self.is_complete() && !self.cache.largest_open()
	}

	/// Whether a group below `fin` the wire subscription still owes has yet to arrive.
	/// Only such a hole holds readers, so a tail with nothing missing ends them at once.
	fn awaits_tail(&self, fin: u64) -> bool {
		// Nothing arrives after an abort, so a hole left then is final.
		self.outcome.aborted().is_none() && self.owes(fin)
	}

	/// Whether the tail misses a key from where the feed starts up to `fin` that is
	/// still worth waiting for; see [`Self::tail_deadline`].
	fn owes(&self, fin: u64) -> bool {
		self.tail_deadline(fin)
			.is_some_and(|at| at.is_none_or(|at| self.cache.pool().now_wall() < at))
	}

	/// When a received copy's declared end stops waiting for its tail: the latest instant a
	/// key below `fin` it still misses is given up, or `Some(None)` when one is never given
	/// up, as on a proven copy, which waits for its session to settle the tail, or an idle one. `None`
	/// when nothing is missing.
	///
	/// A missing key is one no live group delivered and the publisher did
	/// not drop. A gap below an arrival is given up a grace after that arrival opened it, as
	/// the session's tail does. The gap above the last arrival is given up a grace after
	/// the end or a start was declared, or a group last arrived, so a feed still delivering toward an
	/// end declared ahead of it is not cut off. Judged by the arrivals, not the cache, so an evicted group
	/// counts as delivered, and the check costs the same however much is cached.
	///
	/// A copy whose wire names every start owes its tail until its session settles it: that
	/// session's own tail waits for every group it owes and for every range's start, which only
	/// it knows were asked, so the copy never ends on what it happens to hold. Nor does an idle
	/// copy give anything up: no feed delivers, so nothing is late until the next one answers,
	/// which restarts the grace.
	fn tail_deadline(&self, fin: u64) -> Option<Option<crate::clock::Instant>> {
		let active = self.outcome.end()?.tail.pending()?;
		if self.proven {
			return Some(None);
		}
		let deadline = self.fed_tail_deadline(fin, active)?;
		match self.feed {
			Feed::Idle { .. } => Some(None),
			Feed::Live { .. } | Feed::Answered { .. } => Some(deadline),
		}
	}

	/// [`Self::tail_deadline`] while a feed delivers to a copy that gives a gap up a grace
	/// after it is late, from `active`, when its pending tail last restarted.
	fn fed_tail_deadline(&self, fin: u64, active: crate::clock::Instant) -> Option<Option<crate::clock::Instant>> {
		let grace = self.arrival_grace();
		// Fetched backfill never reaches a reader in arrival order, so only the live feed's
		// arrivals count. Without a declared start, the lowest one stands in for it.
		// Where the feed starts is still unknown, so everything below the end not yet
		// delivered or dropped is owed.
		if self.start == FeedStart::Pending(None) {
			let missing = self
				.arrivals
				.gaps(0..fin)
				.any(|(gap, _)| self.drops.gaps(&gap).next().is_some());
			return missing.then(|| active.checked_add(grace));
		}
		let floor = self.tail_floor().min(fin);
		let check = |range: ops::Range<u64>| {
			self.arrivals
				.gaps(range)
				.filter(|(gap, _)| self.drops.gaps(gap).next().is_some())
				.map(|(_, opened)| opened.unwrap_or(active).checked_add(grace))
				// A gap that is never given up holds the end for good.
				.reduce(|a, b| a.zip(b).map(|(a, b)| a.max(b)))
		};
		// Nothing opened the gap above the last arrival, so its grace runs from `active`.
		check(floor..fin)
	}

	/// The lowest key a received copy's tail owes: where the feed starts, or before a
	/// start is declared, its lowest arrival ever, which no group leaving the arrivals raises.
	fn tail_floor(&self) -> u64 {
		match self.start {
			FeedStart::Pending(None) => 0,
			start => start.key().or(self.arrivals.lowest()).unwrap_or(0),
		}
	}

	/// Wake `waiter` when a received copy's declared end stops waiting for its tail.
	fn watch_tail(&self, waiter: &kio::Waiter) {
		if let Some(Some(at)) = self.final_key().and_then(|fin| self.tail_deadline(fin))
			&& self.cache.pool().now_wall() < at
		{
			self.cache.watch_wall(at, waiter);
		}
	}

	/// Whether the declared end is reached, the pending tail owes nothing below it, and
	/// every cached slot below it settled ([`Slot::is_settled`]), so nothing the end
	/// promised is still in flight.
	fn is_settled(&self) -> bool {
		let Some(fin) = self.final_key() else {
			return false;
		};
		let reached = matches!(self.outcome, Outcome::Sealed(_)) || self.reaches(fin);
		reached && self.cut_below(fin).is_none() && !self.owes(fin) && self.unsettled_below(fin).next().is_none()
	}

	/// The cached slots below `fin` still unsettled ([`Slot::is_settled`]), skipping a key given
	/// up for good, which the end does not wait for whatever copy of it failed.
	fn unsettled_below(&self, fin: u64) -> impl Iterator<Item = &Slot> {
		(self.lookup.range(..fin))
			.filter(|&(&key, slot)| !slot.is_settled() && self.hole_end(key, true).is_none())
			.map(|(_, slot)| slot)
	}

	/// The lowest key below `fin` in [`Self::cut`] still unresolved, so `fin` cannot settle clean.
	fn cut_below(&self, fin: u64) -> Option<u64> {
		self.cut_from().filter(|&key| key < fin)
	}

	/// The lowest key in [`Self::cut`] still unresolved: no copy of it since restored every frame
	/// the track promised ([`Self::restores`]), and it was not given up for good. Each step
	/// passes a cached slot or a hole's run.
	fn cut_from(&self) -> Option<u64> {
		let cut = self.cut.as_ref()?;
		let mut key = *cut.start();
		while key <= *cut.end() {
			if let Some(end) = self.hole_end(key, true) {
				key = end;
			} else if self.restores(key) {
				key = key.checked_add(1)?;
			} else {
				return Some(key);
			}
		}
		None
	}

	/// Whether a cached copy of group `key` finished holding every frame the track promised of
	/// it: from frame 0, through the group's end or, written, through the declared end inside it.
	fn restores(&self, key: u64) -> bool {
		let frames = group::Bounds {
			start: 0,
			end: self
				.declared()
				.filter(|at| at.group == key && at.frame != 0)
				.map(|at| at.frame),
		};
		(self.lookup.get(&key)).is_some_and(|slot| slot.copies().any(|copy| copy.finished_holding(frames)))
	}

	/// Move [`Self::cut`]'s low end past the keys resolved now, before the cache or the drops
	/// forget what resolved them.
	fn retire_cut(&mut self) {
		self.cut = match (self.cut_from(), self.cut.take()) {
			(Some(from), Some(cut)) => Some(from..=*cut.end()),
			_ => None,
		};
	}

	/// Record that the end settled before a write that could reopen it: an abort, a late
	/// group below the end, or a fresh grace for the tail. The clean outcome `closed()` saw
	/// then stands, and a later abort ends readers cleanly. A late group or a wider
	/// subscription is still served; it just cannot turn the outcome into an error.
	fn latch_settled(&mut self) {
		if let Outcome::Ending(end) | Outcome::Sealed(end) = &self.outcome
			&& !end.settled()
			&& self.is_settled()
		{
			end.settled.store(true, Ordering::Relaxed);
		}
	}

	/// Where a replacement route should pick this track up: one past the last frame
	/// produced, rolling to the start of the next group once the latest group is
	/// complete (nothing more can be appended to it).
	///
	/// `None` while the track has produced nothing, which is an unbounded takeover.
	fn resume_position(&self) -> Option<Position> {
		// A snapshot taken when the open groups were released wins; the group it was
		// derived from may be gone.
		if let Outcome::Dropped { resume: Some(resume) }
		| Outcome::Aborted {
			resume: Some(resume), ..
		} = self.outcome
		{
			return Some(resume);
		}

		let Some(max) = self.latest_group else {
			return self.handoff;
		};
		let live = match self.lookup.get(&max) {
			// A renewal's teardown took the group its producer left open, and nothing since
			// went past it.
			None if self.handoff.is_some_and(|handoff| max <= handoff.group) => return self.handoff,
			slot => slot.and_then(|slot| slot.group.resume_frame()),
		};
		let live = match live {
			// Still open *and* carrying frames, so the replacement continues it
			// frame-by-frame.
			Some(frame) => Position {
				group: max,
				frame: frame as u64,
			},
			// A copy that wrote nothing has no frames to continue, and the reader
			// already holds its (empty) handle. Pointing a replacement at frame 0 would
			// hand the same key out twice, so roll to the next group exactly as a
			// finished one does.
			None => Position::group(max.saturating_add(1)),
		};
		// A renewal's producer replaying fewer frames than the last one wrote does not move
		// the resume back.
		Some(live).max(self.handoff)
	}

	/// The upstream subscription ended with the copy still held: what it cached may go
	/// stale, so readers get nothing from it until the route answers again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn set_idle(&mut self) {
		self.ingest.stop();
		let newest = self
			.lookup
			.iter()
			.rev()
			.find(|(_, slot)| slot.is_shown())
			.map(|(key, _)| *key);
		// An open group stops because this copy dropped its feed, not because the publisher
		// gave it up: its stream resets as a cut would, so it leaves the cache first, and the
		// next feed sends it again.
		let open: Vec<u64> = self
			.lookup
			.iter()
			.filter(|(_, slot)| slot.visible && !slot.is_aborted() && !slot.copies().any(group::Handle::is_finished))
			.map(|(&key, _)| key)
			.collect();
		// Nor did it arrive whole, so the arrivals stop counting it: an end, declared already or
		// by the next feed, waits for it again as for any group still to come below it.
		let now = self.cache.pool().now_wall();
		let mut forgot = false;
		for key in open {
			self.displace(key);
			forgot |= self.arrivals.forget(key, now);
		}
		if forgot {
			self.bill_arrivals();
			// Only a pending tail is judged by the arrivals, so one the ended feed settled
			// reopens: the next feed settles it again once the group is back.
			if let Outcome::Ending(end) = &mut self.outcome
				&& end.tail == TailState::Settled
			{
				end.tail = TailState::Pending(now);
			}
		}
		// Largest names an object, so an empty group holds nothing to judge.
		let held = self
			.lookup
			.iter()
			.rev()
			.filter(|(_, slot)| slot.is_shown())
			.find_map(|(&group, slot)| {
				Some(Position {
					group,
					frame: slot.group.last_data_object()?,
				})
			});
		self.feed = Feed::Idle { newest, held };
		// The next feed's answer, or its first group, says afresh where the live feed is.
		match &mut self.edge {
			EdgeSource::Answer { answered } => *answered = false,
			EdgeSource::FirstGroup { shown } => *shown = false,
			EdgeSource::Cache => {}
		}
	}

	/// The route answered with its largest position (`None` for nothing yet): the cache
	/// is current up to there. `start` is the first group the feed serves, when the answer
	/// names it; otherwise the largest stands in. A feed that starts past a gap after
	/// everything cached leaves the cache unjudgeable, since nothing bounds how far an old
	/// group reached, so readers with a finite delay budget skip it; an unlimited read
	/// still serves it. Whatever the feed delivers stays.
	///
	/// Readers wait until the cache shows that position: before then its newest group would
	/// read as the live edge, though the route already holds a newer one.
	///
	/// [`Error::MalformedTrack`] when the answer is behind the cache; see [`Self::judge`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn set_live(&mut self, largest: Option<Position>, finished: Option<bool>, start: Option<u64>) -> Result<()> {
		self.judge(largest)?;
		self.report_answer(largest, finished);
		self.answered(largest, start, true);
		Ok(())
	}

	/// [`Self::set_live`] for a feed that serves no group from `largest`'s on, such as a
	/// bounded subscription of history: the cache can never show that group, so the answer
	/// alone makes it current, and live joins measure from that group. `None` for an answer
	/// that did not know the largest, which says nothing to judge the cache against.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn set_live_ahead(&mut self, largest: Option<Position>, finished: Option<bool>, start: Option<u64>) -> Result<()> {
		if largest.is_some() {
			self.judge(largest)?;
		}
		self.report_answer(largest, finished);
		self.answered(largest, start, false);
		Ok(())
	}

	/// Record the answered largest, its group ended there when `finished`, before the feed
	/// goes live and under the same guard: a reader that going live wakes would otherwise
	/// take the frames that arrived ahead of the answer as the largest, and read the rest
	/// of that group as newer. `finished` is `None` for a largest whose frame is not a frame
	/// ordinal, such as an IETF Object ID, which the cache never records.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn report_answer(&self, largest: Option<Position>, finished: Option<bool>) {
		if let (Some(largest), Some(finished)) = (largest, finished) {
			self.cache
				.report_largest(largest, finished, self.skipped(largest.group));
		}
	}

	/// [`Self::set_live`] for an answer with no Largest, where the first group the feed
	/// sent, `first`, stands in for it. A group says nothing of how far the route's feed
	/// reaches, so the cache is not judged against it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn set_live_from(&mut self, first: Position, start: Option<u64>) {
		self.answered(Some(first), start, true);
	}

	/// An idle copy's route answered behind what its ended feed left in the cache: no
	/// Largest while the copy held an object, or a Largest before the newest one it held.
	/// The cache is likely another track, so it is dropped rather than served while the
	/// copy fails.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn judge(&mut self, largest: Option<Position>) -> Result<()> {
		let Feed::Idle { held: Some(held), .. } = self.feed else {
			return Ok(());
		};
		if largest.is_some_and(|largest| largest >= held) {
			return Ok(());
		}
		let err = Error::MalformedTrack;
		let keys: Vec<u64> = self.lookup.keys().copied().collect();
		for key in keys {
			self.evict_group(key, err.clone());
		}
		// Nor does anything it let go of bound this track's groups or edge.
		self.departed.clear();
		self.departed_edge = None;
		Err(err)
	}

	/// The newest group an idle copy still shows from its ended feed. Judged by what
	/// survived: the cancel that idled the copy resets the group in flight.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn idle_cached(&self) -> Option<u64> {
		let Feed::Idle { newest, .. } = self.feed else {
			return None;
		};
		self.lookup
			.range(..=newest?)
			.rev()
			.find(|(_, slot)| slot.is_shown())
			.map(|(key, _)| *key)
	}

	/// The route answered with `largest`. With `reaches`, its feed reaches that group, so
	/// readers wait until the cache shows it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn answered(&mut self, largest: Option<Position>, start: Option<u64>, reaches: bool) {
		if !matches!(self.feed, Feed::Idle { .. }) {
			return;
		}
		self.ingest.resume();
		// No feed delivered while idle, so every gap, and the tail above the last arrival, is
		// late only from now.
		let now = self.cache.pool().now_wall();
		self.arrivals.demand(0..u64::MAX, now);
		self.refresh_tail(now);
		// An answer past the newest group still cached leaves a gap after it.
		let cached = self.idle_cached();
		// A feed asked from the cache's head resends what follows it, newest first on a
		// descending track, so its largest alone would read as a gap.
		let start = start.or(largest.map(|largest| largest.group));
		if let (Some(start), Some(cached)) = (start, cached)
			&& start > cached.saturating_add(1)
		{
			self.live_floor = Some(cached + 1);
		}
		match largest.map(|largest| largest.group) {
			Some(from) if reaches && !self.shows(from) => self.feed = Feed::Answered { from },
			edge => self.go_live(edge),
		}
	}

	/// Whether readers can already see content at or past `key`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn shows(&self, key: u64) -> bool {
		self.lookup.range(key..).any(|(_, slot)| slot.is_shown())
	}

	/// The newest live group the cache holds, and the number of frames it has so far.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn newest(&self) -> Option<(u64, u64)> {
		let (key, slot) = self.live(..).rev().find(|(_, slot)| slot.group.is_started())?;
		Some((*key, slot.group.frame_count() as u64))
	}

	/// The largest position the cache holds: the newest live group's last frame (its head,
	/// while it has none).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn largest(&self) -> Option<Position> {
		self.newest().map(|(group, frames)| Position {
			group,
			frame: frames.saturating_sub(1),
		})
	}

	fn poll_finished(&self) -> Poll<Result<Position>> {
		if let Some(end) = self.declared() {
			Poll::Ready(Ok(end))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	fn modify(producer: &kio::Producer<Self>) -> Result<kio::Mut<'_, Self>> {
		producer
			.write()
			.map_err(|r| r.outcome.aborted().cloned().unwrap_or(Error::Dropped))
	}

	/// Observe a shared track's abort, or every producer leaving, without extending its
	/// publisher lifetime. A finish alone does not end it: lower groups may still arrive.
	// Sessions retain shared state while a FETCH owns its group writer.
	pub(crate) fn poll_aborted(producer: &kio::Producer<Self>, waiter: &kio::Waiter) -> Poll<Error> {
		producer
			.poll_closed(waiter)
			.map(|()| producer.read().outcome.aborted().cloned().unwrap_or(Error::Dropped))
	}

	/// The track's outcome once final: `Ok` once its declared end is reached with every
	/// cached group below it finished, which a later abort keeps, or the abort error.
	///
	/// A clean outcome latches once reported: a received copy's tail grace is judged when
	/// polled, and a later subscription asking for a longer one must not reopen it.
	fn poll_outcome(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.outcome.end().is_some_and(End::settled) {
			return Poll::Ready(Ok(()));
		}
		if self.is_complete() {
			// An abort after the end settled keeps the clean end; until then a group below it
			// may still abort, which would cut the track off, so wait for each slot to settle
			// ([`Slot::is_settled`]). One whose last serving copy aborts, even once reclaimed
			// ([`Self::cut`]), leaves the outcome to the track's own abort or drop.
			if self.outcome.aborted().is_none()
				&& let Some(fin) = self.final_key()
			{
				// A copy of it finishing resolves it; one created or a hole recorded changes the
				// track, which wakes the wait. Judged again after watching, so a copy finishing
				// meanwhile is seen.
				while let Some(cut) = self.cut_below(fin) {
					for group in self.lookup.get(&cut).into_iter().flat_map(Slot::copies) {
						let _ = group.poll_closed(waiter);
					}
					if self.cut_below(fin) == Some(cut) {
						return Poll::Pending;
					}
				}
				for slot in self.unsettled_below(fin) {
					// Watch every copy, since a serving head that aborts hands the slot back to
					// the live group, then judge again so a copy closing meanwhile is seen.
					for group in slot.copies() {
						let _ = group.poll_closed(waiter);
					}
					if !slot.is_settled() {
						return Poll::Pending;
					}
				}
			}
			if let Some(end) = self.outcome.end() {
				end.settled.store(true, Ordering::Relaxed);
			}
			Poll::Ready(Ok(()))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			self.watch_tail(waiter);
			Poll::Pending
		}
	}

	/// [`Self::poll_outcome`] read through a handle: the channel closing short of an
	/// outcome (every producer gone without an end or abort) reads as [`Error::Dropped`].
	fn settle(poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, Self>>>) -> Poll<Result<()>> {
		Poll::Ready(match ready!(poll) {
			Ok(outcome) => outcome,
			Err(closed) if closed.is_complete() => Ok(()),
			Err(closed) => Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Reclaim group `key` at once, which its producer gave up for now: a reader owed it
	/// misses it now rather than once a scan reclaims it, and a reader that judged it
	/// cached would otherwise pass over it unread. A copy held on it may still take the
	/// group, so it stays until the last [`Hold`] goes.
	pub(super) fn abandon_group(producer: &kio::Producer<Self>, key: u64) {
		if let Ok(mut state) = Self::modify(producer) {
			state.reclaim_abandoned(key);
		}
	}

	/// [`Self::reclaim_aborted`] for slot `key` if its copy was given up for now and no copy
	/// held on it may still take the group.
	fn reclaim_abandoned(&mut self, key: u64) {
		if !self.holds.contains_key(&key) && self.lookup.get(&key).is_some_and(Slot::is_abandoned) {
			self.reclaim_aborted(key);
		}
	}

	/// Record the group at `key` skipped for good, superseding any copy of it that did not
	/// finish whole; see [`group::Producer::skip`].
	pub(super) fn skip_group(producer: &kio::Producer<Self>, key: u64) {
		if let Some(end) = key.checked_add(1) {
			Writer(producer, None).skip_received(key..end);
		}
	}

	/// Abort shared track state without extending its publisher lifetime.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort(producer: &kio::Producer<Self>, err: Error) -> Result<()> {
		commit_abort(Self::modify(producer)?, err, None).abort();
		Ok(())
	}

	fn content_for_copy(&self, key: u64) -> Result<Option<Arc<group::Content>>> {
		if let Some(content) = self.contents.get(key) {
			return Ok(Some(content));
		}
		if let Some(slot) = self.lookup.get(&key) {
			for copy in slot.copies() {
				if let Some(content) = copy.activate_content()? {
					return Ok(Some(content));
				}
			}
		}
		Ok(None)
	}

	/// Insert a group a [`FillGroups`] answered, setting the track's [`Info`]
	/// if it isn't accepted yet. The group's timescale comes from that info, so a
	/// fetch can serve an as-yet-unaccepted track (e.g. a relay with no live
	/// subscription). The group lands in the cache so a waiting
	/// [`Fetching`] resolves via [`Self::poll_fetch`]. `None` when a copy already covers it.
	pub(super) fn insert_group_request(
		&mut self,
		key: u64,
		frames: group::Bounds,
		info: Option<Info>,
	) -> Result<Option<group::Producer>> {
		if let Some(err) = self.outcome.aborted() {
			return Err(err.clone());
		}
		if let Some(fin) = self.final_key()
			&& key >= fin
		{
			return Err(Error::Closed);
		}
		// Never produced, so no fill holds it either.
		if self.skipped(key) {
			return Err(Error::Skipped);
		}

		// Adopt the supplied info only if the track hasn't been accepted yet. Groups
		// created here charge the same account as any other, so backfill written
		// before the track is accepted settles its debt like the rest. Without one, the
		// provisional info claims no publisher max age, not an authored track's zero: the
		// publisher's real bound is unknown until its metadata arrives.
		if self.info.is_none() {
			self.install(info.unwrap_or_else(|| Info::default().with_max_age(None)));
		}
		let info = self.info.clone().unwrap();

		if self.covering_range(key, frames).is_some() {
			return Ok(None);
		}
		let content = self.content_for_copy(key)?;

		// A copy cut short at the back never displaces a fetched one that reaches the end,
		// which whole-group readers still take. The fill hands it to its own fetch instead.
		let kept = frames.end.is_some()
			&& self.lookup.get(&key).is_some_and(|slot| match slot.is_live() {
				true => slot
					.head
					.as_deref()
					.is_some_and(|head| !head.is_aborted() && !head.back_cut()),
				false => slot.serves_end(),
			});
		if !kept && !self.lookup.get(&key).is_some_and(Slot::is_live) {
			self.displace(key);
		}

		let mut group = self.new_group(group::Info { start: key }, info, false);
		if let Some(content) = content {
			group.handle().share_content(content);
		}
		group.handle().register_content(&self.contents);
		// Start where the request did before the group is visible: a fetch looking it up
		// in between would otherwise see it begin at 0 and get a reader that later skips
		// the head it asked for.
		group.bound(frames)?;
		self.cap(&group.handle())?;
		// A backfill exists because someone is fetching it right now: stamp that
		// access so the eviction walk can't kill it before the fetch resolves.
		group.handle().cache_refresh();

		// Settled first, like `commit_group`, which may evict the live slot itself.
		self.charge_debt();
		let protected = self.protects(key);
		// What a consumer pin or the floor keeps of the slot's incarnation, which the new head
		// inherits from the one it replaces.
		let kept_marks = self.lookup.get(&key).map(|slot| {
			let incarnation = (key, slot.stamp);
			[
				(cache::Mark::Pinned, self.pins.pinned(incarnation)),
				(cache::Mark::Floor, self.floor.contains(incarnation)),
			]
		});
		match self.lookup.get_mut(&key).filter(|slot| slot.is_live()) {
			_ if kept => self.detach(&group.handle()),
			Some(slot) => {
				// Joins the slot's standing: demoted already unless it is the live edge.
				match protected {
					true => group.handle().cache_promote(),
					false => group.handle().cache_demote(),
				}
				if let Some(head) = slot.head.replace(Box::new(group.handle())) {
					head.cache_leave_edge();
					// Detached, nothing would clear its marks later.
					for mark in cache::Mark::ALL {
						head.cache_mark(mark, false);
					}
					self.detach(&head);
				}
				if self.fill_holds.holds(key) {
					group.handle().cache_mark(cache::Mark::Held, true);
				}
				for (mark, on) in kept_marks.into_iter().flatten() {
					if on {
						group.handle().cache_mark(mark, true);
					}
				}
				// A head holding frame 0 gives a group received past it a start.
				self.fetched += 1;
			}
			// Below the live edge, history: invisible to arrival-order subscribers, served by
			// key to whoever misses it. A whole group past every one the live publisher
			// produced is the live feed, which a subscription delivers like any group it
			// produces. A received copy's feed is its upstream's subscription, which delivers
			// the group itself, and a track nobody accepted has no live feed yet.
			None => {
				let live = !self.anchors.received()
					&& self.minted()
					&& self.feed.is_live()
					&& frames.start == 0
					&& frames.end.is_none()
					&& self.newest_produced.is_none_or(|newest| key > newest);
				self.insert_group(&group.handle(), live)
			}
		}
		self.evict_expired();
		Ok(Some(group))
	}
}

impl TrackState {
	/// Store a flight a [`FillGroups`] answered: a copy of group `key` of its own, from the
	/// frame its riders start at, which the cache never serves in place of its cached copy.
	pub(super) fn insert_flight(
		&mut self,
		key: u64,
		frames: group::Bounds,
		info: Option<Info>,
	) -> Result<group::Producer> {
		if let Some(err) = self.outcome.aborted() {
			return Err(err.clone());
		}
		if self.info.is_none() {
			self.install(info.unwrap_or_else(|| Info::default().with_max_age(None)));
		}
		let info = self.info.clone().unwrap();
		let mut group = self.new_group(group::Info { start: key }, info.clone(), false);
		// A compressed flight inflates from frame 0 with a decoder of its own, so it keeps
		// its own content rather than the cached copy's, whose inflated copy is further on.
		if !info.compressed() {
			if let Some(content) = self.content_for_copy(key)? {
				group.handle().share_content(content);
			}
			group.handle().register_content(&self.contents);
		}
		group.bound(frames)?;
		self.cap(&group.handle())?;
		self.charge_debt();
		self.detach(&group.handle());
		// Forget every flight gone since, so only flights still held are kept.
		self.flights.retain(|_, flights| {
			flights.retain(|flight| flight.held().is_some());
			!flights.is_empty()
		});
		self.flights.entry(key).or_default().push(group.handle().detach());
		Ok(group)
	}

	/// The copy of its group `reader` rides at its frame, furthest along of those that admit
	/// it (see [`group::Handle::admits`]), and whether it is a flight rather than a cached
	/// copy. When `ahead`, only one further along than the copy it reads, which it hands
	/// over from.
	pub(super) fn ride(&self, reader: &group::Consumer, ahead: bool) -> Option<(group::Handle, bool)> {
		let key = reader.start;
		let cached = self
			.lookup
			.get(&key)
			.into_iter()
			.flat_map(Slot::copies)
			.map(|copy| (copy.clone(), false));
		let flights = self
			.flights
			.get(&key)
			.into_iter()
			.flatten()
			.filter_map(|flight| Some((flight.held()?, true)));
		let past = ahead.then(|| reader.committed());
		cached
			.chain(flights)
			.filter(|(copy, _)| !ahead || !copy.is_read_by(reader))
			.map(|(copy, flight)| (copy.committed(), copy, flight))
			.filter(|(committed, copy, _)| past.is_none_or(|past| *committed > past) && copy.admits(reader))
			.max_by_key(|(committed, ..)| *committed)
			.map(|(_, copy, flight)| (copy, flight))
	}
}

/// The copy of its group `reader` continues on from frame `index` once the copy it reads
/// failed: one holding the group from there, once no re-offer of it is still held (see [`Hold`]). A
/// group's name fixes its content, so any such copy continues it.
pub(super) fn successor(
	track: &kio::Producer<TrackState>,
	reader: &group::Consumer,
	index: usize,
	waiter: &kio::Waiter,
) -> Poll<Option<group::Consumer>> {
	let key = reader.start;
	// A copy cut short at the back still continues a reader capped no later than the cut.
	let frames = reader.unread(index);
	let found = track.poll_ref(waiter, |state| {
		// A hold on the copy read, or on any copy of the group that failed, promises a copy
		// that takes the group over, which continues this reader too. One on a copy still
		// arriving waits on that copy, which the reader takes instead.
		if state
			.holds
			.get(&key)
			.is_some_and(|held| held.iter().any(|copy| copy.is_read_by(reader) || copy.is_aborted()))
		{
			return Poll::Pending;
		}
		// Every copy, since one that fails or cannot serve the frame may sit before one that can.
		Poll::Ready(
			state
				.lookup
				.get(&key)
				.into_iter()
				.flat_map(Slot::copies)
				.filter(|copy| copy.covers(frames) && !copy.is_read_by(reader))
				.filter_map(group::Handle::try_consume)
				.find(|copy| copy.continues(reader, index)),
		)
	});
	Poll::Ready(match found {
		Poll::Ready(Ok(copy)) => copy,
		Poll::Ready(Err(_closed)) => None,
		Poll::Pending => return Poll::Pending,
	})
}

/// Where a reader at a frame its copy shed goes: see [`board`].
pub(super) enum Board {
	/// Ride this copy, a flight or a cached copy, which holds the frame.
	Ride(group::Consumer, bool),
	/// Wait for a flight the track's handlers were asked for.
	Wait(Boarding),
}

/// Board `reader`'s group at its frame, which the copy it read shed: ride a copy that
/// admits it, else ask the track's [`Requests`] handlers for a flight from that frame,
/// with the reader's priority.
/// `None` when no handler can serve one.
///
/// A compressed group's flight starts at frame 0, since a later frame builds on the ones
/// before it, and its riders skip to their frame.
pub(super) fn board(track: &kio::Producer<TrackState>, reader: &group::Consumer) -> Option<Board> {
	let state = track.read();
	let compress = state.info.as_ref()?.compressed();
	if let Some((copy, flight)) = state.ride(reader, false)
		&& let Some(copy) = copy.try_consume()
	{
		return Some(Board::Ride(copy, flight));
	}
	drop(state);
	let frame = if compress { 0 } else { reader.index() };
	board_at(track, reader.start, frame, reader.asking()).map(Board::Wait)
}

/// Ask `track`'s [`Requests`] handlers for a flight of group `key` from `frame`.
fn board_at(track: &kio::Producer<TrackState>, key: u64, frame: u64, asking: Asking) -> Option<Boarding> {
	let fills = track.read().fills.clone();
	// One group either way, so it never turns a wider fill it joins newest first.
	let asking = fill::Asking {
		order: Order::Ascending,
		..asking
	};
	let join = fills.lock().fly(&fills, key, frame, asking)?;
	Some(Boarding {
		join: Box::new(join),
		key,
		frame,
	})
}

/// Continues a frame handed out still arriving once the pool evicts its copy: a flight of
/// its group from that frame, which holds the same bytes under the same name.
pub(super) struct Refly {
	cache: Arc<cache::Track>,
	key: u64,
	frame: u64,
	asking: Asking,
	state: ReflyState,
}

enum ReflyState {
	Idle,
	Boarding(Boarding),
	Aboard(group::Consumer),
}

impl Clone for Refly {
	/// A clone of the frame asks its own flight.
	fn clone(&self) -> Self {
		Self::new(self.cache.clone(), self.key, self.frame, self.asking)
	}
}

impl Refly {
	pub(super) fn new(cache: Arc<cache::Track>, key: u64, frame: u64, asking: Asking) -> Self {
		Self {
			cache,
			key,
			frame,
			asking,
			state: ReflyState::Idle,
		}
	}

	/// The frame's index in its group.
	pub(super) fn frame(&self) -> u64 {
		self.frame
	}

	/// Poll for the frame on a flight, or `Error::Stream(StreamError::Evicted)` when nothing serves one: the
	/// track is gone, has no handlers, or stores frames compressed, whose flights start at
	/// the group's first frame. Each call after an answer asks a new flight.
	pub(super) fn poll_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<crate::frame::Consumer>> {
		loop {
			match &mut self.state {
				ReflyState::Idle => {
					let Some(track) = self.cache.track() else {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					};
					if track.read().info.as_ref().is_none_or(|info| info.compressed()) {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					}
					let Some(boarding) = board_at(&track, self.key, self.frame, self.asking) else {
						return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
					};
					self.state = ReflyState::Boarding(boarding);
				}
				ReflyState::Boarding(boarding) => {
					let res = ready!(boarding.poll(waiter));
					self.state = ReflyState::Idle;
					let mut group = res.map_err(flight_failed)?;
					group.skip_to(self.frame);
					self.state = ReflyState::Aboard(group);
				}
				ReflyState::Aboard(group) => {
					let res = ready!(group.poll_next_frame(waiter));
					self.state = ReflyState::Idle;
					return Poll::Ready(res?.ok_or(Error::WrongSize));
				}
			}
		}
	}
}

/// Whether `track`'s [`Requests`] handlers can serve a flight, which [`board`] asks of them.
pub(super) fn flies(track: &kio::Producer<TrackState>) -> bool {
	track.read().fills.read().has_handlers()
}

/// The copy `reader`, riding a flight, hands over to: one further along that admits it,
/// and whether that is a flight. See [`TrackState::ride`].
pub(super) fn hand_over(
	track: &kio::Producer<TrackState>,
	reader: &group::Consumer,
) -> Option<(group::Consumer, bool)> {
	let (copy, flight) = track.read().ride(reader, true)?;
	Some((copy.try_consume()?, flight))
}

/// A reader waiting on the flight it asked for.
pub(super) struct Boarding {
	// Boxed: a reader holds one only while boarding.
	join: Box<fill::Join>,
	key: u64,
	frame: u64,
}

impl Boarding {
	/// The frame the flight starts at.
	pub(super) fn frame(&self) -> u64 {
		self.frame
	}

	/// Poll for a reader of the flight, or why none came: the handlers refused it, or went
	/// away without answering.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<group::Consumer>> {
		let frames = group::Bounds {
			start: self.frame,
			end: None,
		};
		let key = self.key;
		let answer = self.join.outcome().poll(waiter, |outcome| match outcome.refused(key) {
			Some(err) => Poll::Ready(Err(err.clone())),
			None if outcome.is_accepted(key) => {
				Poll::Ready(outcome.partial(key, frames).ok_or(Error::Stream(StreamError::Cancel)))
			}
			None => Poll::Pending,
		});
		match ready!(answer.map(|answer| answer.map_err(drop))) {
			Ok(Ok(copy)) => Poll::Ready(copy.try_consume().ok_or(Error::Stream(StreamError::Cancel))),
			Ok(Err(err)) => Poll::Ready(Err(err)),
			Err(_closed) => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
		}
	}
}

/// Why a reader's frames are gone once the flight it boarded for them failed: the group is
/// stale when its handler judged it too old, else the cache's eviction stands.
pub(super) fn flight_failed(err: Error) -> Error {
	match is_stale(&err) {
		true => Error::Stream(StreamError::Old),
		false => Error::Stream(StreamError::Evicted),
	}
}

/// Whether `err` judged a group too old, as a local verdict or one read off the wire.
fn is_stale(err: &Error) -> bool {
	StreamError::from(err) == StreamError::Old
}

/// Demand wakes taken out of the track state, fired once its guard is gone.
#[must_use = "fire the wakes once the guard is released"]
pub(super) struct Deferred(Vec<kio::WaiterList>);

impl Deferred {
	pub(super) fn wake(self) {
		for mut wakes in self.0 {
			wakes.wake();
		}
	}
}

/// Record `err` and close the track, the shared tail of every abort, returning the open
/// groups to abort once the guard is gone.
fn commit_abort(mut state: kio::Mut<'_, TrackState>, err: Error, retry: Option<Duration>) -> OpenGroups {
	// Decided before the open groups go: the groups below the end are the evidence. A gap
	// past the grace was lost before the abort rather than cut off by it.
	let now = state.cache.pool().now_wall();
	state.fold_arrivals(now);
	state.latch_settled();
	// Keep what finished for consumers still draining: they get it, then the abort (or
	// the clean end, when the end settled). Clearing here would abort finished groups a
	// slower reader has not pulled yet. The pool's idle expiry bounds how long they stay.
	let released = state.outcome.is_released();
	let (resume, open) = state.tear_down(err.clone());
	let end = match std::mem::take(&mut state.outcome) {
		Outcome::Ending(end) | Outcome::Sealed(end) => Some(end),
		_ => None,
	};
	state.outcome = Outcome::Aborted {
		err,
		end,
		resume,
		retry,
	};
	if !released {
		state.close_cache();
	}
	state.close();
	open
}

/// The unfinished groups a teardown took out of the track, aborted once the track lock
/// is released.
#[must_use = "abort the open groups after releasing the track lock"]
struct OpenGroups {
	groups: Vec<group::Handle>,
	err: Error,
}

impl OpenGroups {
	/// End each group with the teardown's error: its readers end and its writer fails.
	fn abort(self) {
		for group in self.groups {
			let _ = group.abort(self.err.clone());
		}
	}
}

/// What an ordered read does with a group it held behind a gap; see [`Subscriber::held`].
pub(crate) enum Held {
	/// The ranges cover it: hand it out.
	Keep,
	/// A range not yet placed may come to hold it: keep it, and hand out nothing past it until
	/// that range places.
	Placing,
	/// Nothing in range from it on: hold it for the ranges to widen again.
	Wait,
	/// The ranges moved past it: pass it.
	Pass,
	/// The ranges can't be served, so every read fails with this until they change.
	Refused(Error),
}

/// Why a front's copy failed a read: a refusal the reader recovers from once its ranges change,
/// or the track's end, which the copy is done with.
#[derive(Debug)]
pub(super) enum Failure {
	/// The ranges can't be served until they change.
	Refused(Error),
	/// The track failed.
	Ended(Error),
}

impl From<Failure> for Error {
	fn from(failure: Failure) -> Self {
		match failure {
			Failure::Refused(err) | Failure::Ended(err) => err,
		}
	}
}

/// A reader's local group bounds: the floor, and the exclusive cap (`None` for none).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Bounds {
	pub start: u64,
	pub end: Option<u64>,
}

impl Bounds {
	/// Whether group `key` is within these bounds.
	pub fn contains(&self, key: u64) -> bool {
		key >= self.start && super::subscription::before_end(key, self.end)
	}
}

/// Poll `cache` for a largest location within `bounds` newer than `seen`, recording it there.
///
/// The largest is what the source reported and what its feed delivered since, never what
/// the cache happens to hold, so `live` holds the stream until the track's feed is live: an
/// idle copy's largest is only what an ended feed left. Past the cap or below the floor it
/// reports nothing. `ended` polls the track for [`TrackState::largest_settled`], or its
/// channel closing without ending the cache (a dropped request), either of which ends the
/// stream.
fn poll_largest(
	cache: &cache::Track,
	seen: &mut Option<Position>,
	bounds: Bounds,
	waiter: &kio::Waiter,
	live: impl FnOnce(&kio::Waiter) -> Poll<()>,
	ended: impl FnOnce(&kio::Waiter) -> Poll<()>,
) -> Poll<Option<Position>> {
	ready!(live(waiter));
	if let Poll::Ready(next) = cache.poll_largest(seen, bounds, waiter) {
		return Poll::Ready(next);
	}
	ready!(ended(waiter));
	Poll::Ready(cache.take_largest(seen, bounds))
}

/// The lowest key of `runs`, which ascend, that no hole `hole_end` reports covers.
pub(super) fn first_open(
	runs: impl Iterator<Item = ops::RangeInclusive<u64>>,
	hole_end: impl Fn(u64) -> Option<u64>,
) -> Option<u64> {
	let mut floor = 0;
	for run in runs {
		let mut key = (*run.start()).max(floor);
		while key <= *run.end() {
			match hole_end(key) {
				Some(end) => key = end,
				None => return Some(key),
			}
		}
		floor = key;
	}
	None
}

/// Ready once the track's feed is live, or nothing more can move its largest. A declared
/// end that is not reached yet does not count: an idle copy's largest is still only what
/// its ended feed left.
fn largest_live(state: &TrackState, waiter: &kio::Waiter) -> Poll<()> {
	match state.feed.is_live() || state.outcome.is_final() || state.largest_settled() {
		true => Poll::Ready(()),
		false => {
			state.watch_tail(waiter);
			Poll::Pending
		}
	}
}

/// Ready once the track's largest can no longer advance; see [`TrackState::largest_settled`].
fn largest_ended(state: &TrackState, waiter: &kio::Waiter) -> Poll<()> {
	match state.largest_settled() {
		true => Poll::Ready(()),
		false => {
			state.watch_tail(waiter);
			Poll::Pending
		}
	}
}

/// How [`Writer::create_group_inner`] treats a start another group already holds.
#[derive(Clone, Copy)]
enum Admit {
	/// Replace it: the producer says nothing else writes the start.
	Replace,
	/// Leave it and create nothing: the first writer wins.
	Claim,
	/// A received copy from this frame: refused once the holder settled, else held on it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Received(u64),
}

/// Where a received copy of a group goes.
pub(crate) enum Received {
	/// A new group, for the copy to fill.
	Group(group::Producer),
	/// Another copy of the key that is still arriving: whether this one is needed
	/// depends on how that one settles.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Held(Hold),
}

/// A received copy waiting on another copy of its key still arriving. While it waits,
/// a reader of that copy that fails waits for this one to take the group instead of failing.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) struct Hold {
	arriving: group::Handle,
	track: kio::Weak<TrackState>,
	key: u64,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl Hold {
	/// The copy still arriving.
	pub(crate) fn arriving(&self) -> &group::Handle {
		&self.arriving
	}
}

impl Drop for Hold {
	fn drop(&mut self) {
		let Some(track) = self.track.upgrade() else {
			return;
		};
		let Ok(mut state) = track.write() else {
			return;
		};
		if let btree_map::Entry::Occupied(mut holds) = state.holds.entry(self.key) {
			if let Some(at) = holds.get().iter().position(|held| held.is_copy(&self.arriving)) {
				holds.get_mut().swap_remove(at);
			}
			if holds.get().is_empty() {
				holds.remove();
				// No copy took the group, so one given up for now is lost now.
				state.reclaim_abandoned(self.key);
			}
		}
	}
}

/// Group creation at any start, shared by [`Producer`] (crate-internal copies and tests) and
/// [`Requests`], the only public way to create a group below the head.
/// Writes into a track: as its producer, or as a [`Requests`] handle of the handler generation
/// it names, which a renewal retiring it refuses, checked under each write's lock.
struct Writer<'a>(&'a kio::Producer<TrackState>, Option<u64>);

impl Writer<'_> {
	/// The track's lock, refused with [`Error::Dropped`] to a handler a renewal retired.
	fn modify(&self) -> Result<kio::Mut<'_, TrackState>> {
		let state = TrackState::modify(self.0)?;
		match self.retired(&state) {
			true => Err(Error::Dropped),
			false => Ok(state),
		}
	}

	/// Whether a renewal retired the handler this writes for.
	fn retired(&self, state: &TrackState) -> bool {
		self.1
			.is_some_and(|generation| state.fills.read().generation() != generation)
	}

	/// `timestamp` in the track's timescale, for a group's first frame of `size` bytes:
	/// refused before the group exists, so a refused frame leaves no group behind.
	fn first_frame(&self, timestamp: Timestamp, size: u64) -> Result<Timestamp> {
		if size > group::MAX_CACHE_BYTES {
			return Err(Error::Stream(StreamError::FrameTooLarge));
		}
		// A request not yet accepted has no timescale to place the frame by.
		self.modify()?
			.info
			.as_ref()
			.ok_or(Error::Stream(StreamError::NotFound))?
			.rescale(timestamp)
	}

	fn create_group(&self, mut frame: frame::Frame) -> Result<group::Producer> {
		frame.timestamp = self.first_frame(frame.timestamp, frame.payload.len() as u64)?;
		let group = self.create_unopened(group::Info {
			start: frame.timestamp.value(),
		})?;
		open_with(group, frame)
	}

	fn claim_group(&self, mut frame: frame::Frame) -> Result<Option<group::Producer>> {
		frame.timestamp = self.first_frame(frame.timestamp, frame.payload.len() as u64)?;
		match self.claim_unopened(group::Info {
			start: frame.timestamp.value(),
		})? {
			Some(group) => open_with(group, frame).map(Some),
			None => Ok(None),
		}
	}

	fn create_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		let timestamp = self.first_frame(frame.timestamp, frame.size)?;
		let group = self.create_unopened(group::Info {
			start: timestamp.value(),
		})?;
		// It ends the group itself when it refuses the frame.
		group.create_frame(frame::Info { timestamp, ..frame })
	}

	/// A group at `group.start` with no frame yet, replacing any other there.
	fn create_unopened(&self, group: group::Info) -> Result<group::Producer> {
		match self.create_group_inner(group, Admit::Replace, 0..0)? {
			Some(Received::Group(group)) => Ok(group),
			_ => unreachable!("a replacing create always creates"),
		}
	}

	/// A group at `group.start` with no frame yet, unless a live group holds it: a received
	/// copy whose frames arrive after it opens.
	fn claim_unopened(&self, group: group::Info) -> Result<Option<group::Producer>> {
		match self.create_group_inner(group, Admit::Claim, 0..0)? {
			Some(Received::Group(group)) => Ok(Some(group)),
			None => Ok(None),
			Some(Received::Held(_)) => unreachable!("only a received copy waits on another"),
		}
	}

	/// A received copy starts at its wire offset before any reader can see it.
	///
	/// A copy that already answers from `start` holds the key: a finished one refuses
	/// this copy with [`Error::Duplicate`], and one still arriving is returned to wait on.
	///
	/// `passed` are the starts just below the group that its header says were never produced,
	/// recorded as [`Requests::skip_groups`] does whether or not the group is created. Both land
	/// under one lock: a relay names the skip below a group only as it opens the group's
	/// stream (a moq-transport Prior Group ID Gap), so one that saw the group first would
	/// leave its reader waiting on keys that never come.
	#[cfg(feature = "async")]
	fn create_group_at(&self, group: group::Info, start: u64, passed: ops::Range<u64>) -> Result<Received> {
		let received = self.create_group_inner(group, Admit::Received(start), passed)?;
		Ok(received.expect("a received copy is refused or held, never passed over"))
	}

	fn create_group_inner(&self, info: group::Info, admit: Admit, passed: ops::Range<u64>) -> Result<Option<Received>> {
		// Reserved, so every group fits an exclusive range.
		if info.start == u64::MAX {
			return Err(coding::BoundsExceeded.into());
		}
		let mut state = self.modify()?;
		if !passed.is_empty() {
			let cached = state.skip_groups(passed.clone());
			state.charge_debt();
			// A group that arrived was produced after all, so the skip contradicts it: it
			// keeps the group, and the session goes on.
			if let Some(first) = cached.iter().next() {
				tracing::warn!(
					group = info.start,
					passed = ?passed,
					cached = first.start,
					"protocol error: GROUP passes over a group that arrived; keeping the group"
				);
			}
		}
		let admitted = self.admit_group(&mut state, info, admit);
		let deferred = state.deferred();
		drop(state);
		let admitted = admitted.map(|admitted| {
			admitted.map(|(received, adopted)| {
				if let (Received::Group(group), Some(adopted)) = (&received, adopted) {
					group.handle().settle_head(adopted);
				}
				received
			})
		});
		deferred.wake();
		admitted
	}

	/// [`Self::create_group_inner`] under the track lock, with the head the group adopted, which
	/// is settled once the lock is released.
	fn admit_group(
		&self,
		state: &mut TrackState,
		info: group::Info,
		admit: Admit,
	) -> Result<Option<(Received, Option<group::Adopted>)>> {
		if matches!(state.outcome, Outcome::Sealed(_)) || state.final_key().is_some_and(|fin| info.start >= fin) {
			return Err(Error::Closed);
		}
		// A skip says the key will never be produced, so it is final. A drop is not: a
		// publisher may re-create a group it cut or aborted.
		if state.skipped(info.start) {
			return Err(Error::Skipped);
		}
		let (start, content) = match admit {
			Admit::Replace => (0, None),
			Admit::Claim if state.holding_group(info.start, 0).is_some() => return Ok(None),
			Admit::Claim => (0, None),
			Admit::Received(start) => {
				if let Some(holding) = state.holding_group(info.start, start) {
					if holding.is_settled() {
						return Err(Error::Duplicate);
					}
					let arriving = holding.clone();
					state.holds.entry(info.start).or_default().push(arriving.clone());
					let hold = Hold {
						arriving,
						track: self.0.downgrade(),
						key: info.start,
					};
					return Ok(Some((Received::Held(hold), None)));
				}
				(start, state.content_for_copy(info.start)?)
			}
		};
		let track = state.info.clone().unwrap();
		// Whatever holds the key lets it go; readers draining it keep their own handle.
		state.displace(info.start);
		let mut group = state.new_group(info, track, true);
		if start != 0 {
			group.bound(group::Bounds { start, end: None })?;
		}
		if let Some(content) = content {
			group.handle().share_content(content);
		}
		// Before any reader can see it, so none takes it without the head (lock order is track
		// then group), settled once the track lock is released. A whole copy needs no loan,
		// and drops it; one the head does not reach leaves it for a wider arrival.
		let adopted = if start == 0 {
			state.take_lent(info.start);
			None
		} else {
			let adopted = state
				.peek_lent(info.start)
				.and_then(|head| group.handle().take_head(&head));
			if adopted.is_some() {
				state.take_lent(info.start);
			}
			adopted
		};
		state.cap(&group.handle())?;
		state.commit_group(&group.handle());
		Ok(Some((Received::Group(group), adopted)))
	}

	/// Skip `groups`, returning the cached keys it left alone, since a copy finished them
	/// whole.
	fn skip_received(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		let cached = state.skip_groups(groups);
		state.charge_debt();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
		cached
	}

	/// Account for this subscription's drop so readers still owed the groups can ask for them.
	/// Give up its own writers unless a copy already finished the group whole.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn drop_received(&self, groups: ops::Range<u64>, mut writers: Vec<group::Handle>) {
		if groups.is_empty() {
			return;
		}
		let Ok(mut state) = self.modify() else {
			return;
		};
		writers.retain(|group| !state.lookup.get(&group.start).is_some_and(Slot::finished_whole));
		state.account_dropped(groups);
		state.charge_dropped();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
		// Ended with the track guard released.
		for group in writers {
			group.abort_dropped(Error::Stream(StreamError::Cancel));
		}
	}

	/// Record `groups` given up as `hole` describes, returning the runs recorded: a drop
	/// leaves a skipped key skipped, and a group a copy still serves whole, since a group
	/// stream wins over its drop: a stale drop leaves it still arriving or not, and any other
	/// ends the live copy still arriving but leaves a group finished here or served by a
	/// fetched head.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn give_up(&self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		if groups.is_empty() {
			return RangeSet::new();
		}
		if hole == Hole::Skip {
			let mut runs = RangeSet::new();
			runs.insert(groups.clone());
			for cached in self.skip_received(groups).iter() {
				runs.remove(cached.clone());
			}
			return runs;
		}
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		let (runs, open) = Self::give_up_held(&mut state, groups, &hole);
		drop(state);
		Self::abort_open(open, &hole);
		runs
	}

	/// [`Self::give_up`] a drop this track's own publisher gave through
	/// [`Requests::drop_groups`]: refused with [`Error::Closed`], recording nothing, once it
	/// names a key at or past the declared end's final key, where nothing exists to give up. A
	/// closed track records nothing but refuses the same drops, as js/net does. A copy's wire verdict there is forgotten instead (see
	/// [`TrackState::drop_groups`]), since refusing it would fail the session every broadcast on it
	/// shares.
	fn drop_local(&self, groups: ops::Range<u64>) -> Result<()> {
		if groups.is_empty() {
			return Ok(());
		}
		let past = |state: &TrackState| state.final_key().is_some_and(|fin| groups.end > fin);
		let Ok(mut state) = TrackState::modify(self.0) else {
			return match past(&self.0.read()) {
				true => Err(Error::Closed),
				false => Ok(()),
			};
		};
		if self.retired(&state) {
			return Err(Error::Dropped);
		}
		if past(&state) {
			return Err(Error::Closed);
		}
		state.record_settled(groups.clone());
		let (_, open) = Self::give_up_held(&mut state, groups, &Hole::Drop);
		drop(state);
		Self::abort_open(open, &Hole::Drop);
		Ok(())
	}

	/// [`Self::give_up`]'s accounting under the track guard, returning the runs recorded and the
	/// copies still arriving that the drop ends.
	fn give_up_held(
		state: &mut TrackState,
		groups: ops::Range<u64>,
		hole: &Hole,
	) -> (RangeSet<u64>, Vec<group::Handle>) {
		let stale = hole.stale_budget().is_some();
		let mut left = RangeSet::new();
		left.insert(groups.clone());
		let mut open = Vec::new();
		for (&key, slot) in state.lookup.range(groups) {
			if !slot.visible {
				continue;
			}
			// A drop ends only the live feed's copy still arriving: a fetched head or
			// fetch-only backfill may still complete.
			let arriving = !slot.group.is_aborted() && !slot.group.is_settled();
			if !stale && arriving {
				open.push(slot.group.clone());
			}
			// A lite-07 publisher may serve a group after its stale drop, and the group's
			// stream may land first. A group a copy still serves whole stays, whichever
			// copy serves it, as a re-sent copy the subscriber refused leaves it: naming
			// it given up would hide it from every reader.
			let ended = !stale && arriving && std::ptr::eq(slot.serving(), &slot.group);
			if !ended
				&& slot.serves_end()
				&& let Some(end) = key.checked_add(1)
			{
				left.remove(key..end);
			}
		}
		let mut runs = RangeSet::new();
		for run in left.iter() {
			runs.extend(state.drop_groups(run.clone(), hole.clone()).iter().cloned());
		}
		state.charge_debt();
		(runs, open)
	}

	/// Settle the readers of each group still arriving that `hole` ended, with the track guard
	/// released.
	fn abort_open(open: Vec<group::Handle>, hole: &Hole) {
		let error = Error::Stream(hole.error());
		for group in open {
			group.abort_dropped(error.clone());
		}
	}
}

/// Write frame 0 into a group just created for it, ending the group if it is refused.
fn open_with(mut group: group::Producer, frame: frame::Frame) -> Result<group::Producer> {
	match group.write_frame(frame) {
		Ok(()) => Ok(group),
		Err(err) => {
			group.abort();
			Err(err)
		}
	}
}

/// A producer for a track, used to create new groups.
#[derive(Clone)]
pub struct Producer {
	name: Arc<str>,
	info: Info,
	// The parent broadcast's info, inherited from [`broadcast::Producer::create_track`].
	// Top link of the ownership chain; carried for identity and future inheritance.
	broadcast: Arc<broadcast::Info>,
	state: kio::Producer<TrackState>,
	prev_subscription: Option<Subscription>,
	// Shared with every clone and every `Requests`: its `Drop` is the teardown.
	alive: Arc<Alive>,
}

impl Producer {
	/// The immutable publisher priority committed when this track was accepted.
	#[cfg(test)]
	#[cfg(feature = "async")]
	pub(crate) fn publisher_priority(&self) -> i8 {
		self.info.priority
	}

	/// Build a producer for the given track metadata.
	///
	/// Crate-private: tracks are born from their broadcast via
	/// [`broadcast::Producer::create_track`] (or served on demand through a
	/// [`Request`]), which threads the broadcast's `Arc<broadcast::Info>` down. The
	/// track opens its cache account against that broadcast's origin pool, and every
	/// group it creates charges into it.
	pub(crate) fn new(
		broadcast: Arc<broadcast::Info>,
		name: impl Into<Arc<str>>,
		info: impl Into<Option<Info>>,
	) -> Self {
		Self::create(broadcast, name.into(), info.into().unwrap_or_default(), false)
	}

	/// [`Self::new`] for a metadata copy, which a test reads a metadata Group Stream into.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn new_meta(broadcast: Arc<broadcast::Info>, name: impl Into<Arc<str>>, info: Info) -> Self {
		Self::create(broadcast, name.into(), info, true)
	}

	fn create(broadcast: Arc<broadcast::Info>, name: Arc<str>, info: Info, meta: bool) -> Self {
		let state = TrackState::spawn(broadcast.clone(), meta);
		state.write().ok().expect("a new track is open").publish(info.clone());
		let alive = Alive::new(name.clone(), state.clone());
		alive.publish(None);
		Self {
			name,
			info,
			state,
			broadcast,
			prev_subscription: None,
			alive,
		}
	}

	/// Attach the parent broadcast's ingress stats scope, counting this track as one
	/// ingress subscription (closed when the last producer clone drops). Called by a
	/// tagged [`broadcast::Producer`] when it creates the track.
	pub(super) fn with_stats(self, scope: stats::Scope) -> Self {
		self.alive.publish(Some(&scope));
		if let Ok(mut state) = self.state.write() {
			state.attach_ingress(scope);
		}
		self
	}

	/// Keep the broadcast's listing of this track until it leaves the table.
	pub(super) fn listed(self, unlist: broadcast::Unlist) -> Self {
		self.alive.list(unlist);
		self
	}

	/// Tie the track to `home`, the broadcast it was created in, whose closing ends a track
	/// still read when its last producer leaves with [`StreamError::Unroutable`](crate::StreamError::Unroutable).
	pub(super) fn homed(self, home: broadcast::Home) -> Self {
		let _ = self.alive.home.set(home);
		self
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The parent broadcast this track belongs to.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// The properties this track was created with.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// `timestamp` in the track's timescale, for a group's first frame of `size` bytes:
	/// refused before the group exists, so a refused frame leaves no group behind.
	fn first_frame(&self, timestamp: Timestamp, size: u64) -> Result<Timestamp> {
		self.writer().first_frame(timestamp, size)
	}

	/// The group creation this producer shares with its [`Requests`].
	fn writer(&self) -> Writer<'_> {
		Writer(&self.state, None)
	}

	/// [`Requests::create_group`] without holding a handle: for tests of a cache that takes
	/// groups in any order, which leaves the keys below it neither owed nor skipped.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn create_group(&self, frame: frame::Frame) -> Result<group::Producer> {
		self.writer().create_group(frame)
	}

	/// Create group `group` with no frame yet, as a received GROUP header opens it: for tests
	/// that write its frames themselves.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn create_empty(&self, group: group::Info) -> Result<group::Producer> {
		self.writer().create_unopened(group)
	}

	/// [`Self::create_empty`], unless another live group already holds the start.
	#[cfg(test)]
	pub(crate) fn claim_empty(&self, group: group::Info) -> Result<Option<group::Producer>> {
		self.writer().claim_unopened(group)
	}

	/// A group at `group.start` with no frame yet, unless a live group holds it: a received
	/// copy whose frames arrive after it opens.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn claim_unopened(&self, group: group::Info) -> Result<Option<group::Producer>> {
		self.writer().claim_unopened(group)
	}

	/// A received copy starts at its wire offset before any reader can see it; see
	/// [`Writer::create_group_at`].
	#[cfg(feature = "async")]
	pub(crate) fn create_group_at(&self, group: group::Info, start: u64, passed: ops::Range<u64>) -> Result<Received> {
		self.writer().create_group_at(group, start, passed)
	}

	/// Create the next group, after every group this track holds, whose first frame is `frame`,
	/// whose timestamp is where the group starts.
	///
	/// A timed track converts that timestamp into its timescale, as [`Self::write_frame`] does; a
	/// scale-less track takes [`Timestamp::unscaled`] at the group's key. A timestamp that
	/// doesn't match the track, or that its scale can't hold, is [`StreamError::TimestampMismatch`].
	///
	/// Appending says the producer will not go back, so it skips every start below the new
	/// group that it never produced or dropped, from just past its previous append (from 0
	/// before the first, even after [`Requests::create_group`]), as [`Requests::skip_groups`]
	/// would: consecutive appends name the span between their starts. A drop given there stays
	/// a drop. The skipped starts are then final: creating one is refused. A start at or before
	/// a group this track holds, or below an earlier append, is [`StreamError::TimestampMismatch`],
	/// like a rewound frame (a skipped start is [`Error::Skipped`]).
	///
	/// The same broadcast, track, and group start always name the same content, and nothing
	/// checks it: the broadcast remembers nothing of an earlier producer of the name. A
	/// recreated track, or a restarted publisher keeping its identity, keeps its starts moving
	/// forward, as its media time does, or uses a new track name or identity. Reusing a start
	/// only corrupts this broadcast for its readers.
	pub fn append_group(&self, mut frame: frame::Frame) -> Result<group::Producer> {
		frame.timestamp = self.first_frame(frame.timestamp, frame.payload.len() as u64)?;
		let group = self.append_key(frame.timestamp.value())?;
		open_with(group, frame)
	}

	/// [`Self::append_group`] with its first frame streamed: the group exists once this
	/// returns, and [`frame::Producer::finish`] hands it back to write the rest.
	pub fn append_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		let timestamp = self.first_frame(frame.timestamp, frame.size)?;
		let group = self.append_key(timestamp.value())?;
		// It ends the group itself when it refuses the frame.
		group.create_frame(frame::Info { timestamp, ..frame })
	}

	/// [`Self::append_group`] with no frame yet, as a received GROUP header opens it: for tests
	/// that write its frames themselves.
	#[cfg(test)]
	pub(crate) fn append_empty(&self, start: Timestamp) -> Result<group::Producer> {
		let start = self.modify()?.info.as_ref().unwrap().rescale(start)?.value();
		self.append_key(start)
	}

	/// The next group at `start`, the group's key in the track's timescale, with no frame yet.
	fn append_key(&self, start: u64) -> Result<group::Producer> {
		let mut state = self.modify()?;
		// Reserved, so every group fits an exclusive range.
		if start == u64::MAX {
			return Err(coding::BoundsExceeded.into());
		}
		if state.max_key.is_some_and(|max| start <= max) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		if let Some(fin) = state.final_key()
			&& start >= fin
		{
			return Err(Error::Closed);
		}
		if state.skipped(start) {
			return Err(Error::Skipped);
		}
		// Below the head an append settled: the producer said it will not go back.
		if state.appended.is_some_and(|head| start < head) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}

		let track = state.info.clone().unwrap();

		let group = state.new_group(group::Info { start }, track, true);
		state.cap(&group.handle())?;
		state.commit_group(&group.handle());
		state.appended(start);
		let deferred = state.deferred();
		drop(state);
		deferred.wake();

		Ok(group)
	}

	/// [`Self::append_empty`] one past every group this track holds, or at 0 on an empty
	/// track: for tests that count groups rather than time them.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn append_next(&self) -> Result<group::Producer> {
		let start = self.modify()?.next_key();
		self.append_key(start)
	}

	/// Append a group holding only `frame`, whose timestamp is where the group starts.
	///
	/// The timestamp is converted into the track's timescale. On a scale-less track it is
	/// [`Timestamp::unscaled`] at the group's key. The group finishes after its frame,
	/// since nothing says where it ends (see [`group::Producer::finish`]).
	pub fn write_frame(&mut self, frame: frame::Frame) -> Result<()> {
		self.append_group(frame)?.finish()?;
		Ok(())
	}

	/// End the track after its highest group, or after the highest group
	/// [`Requests::drop_groups`] gave up above it, returning the [`Finished`] track: no group at
	/// or above that end can be created, but an older group below it still can. The keys
	/// between the highest group and that drop that were never produced are skipped, so a
	/// track that wrote groups 0 to 5 and dropped 8 and 9 ends at 10, with 6 and 7 skipped.
	///
	/// Other clones of this producer stay open handles, and refuse a group at or past the end
	/// with [`Error::Closed`]. Fails with [`Error::Closed`] if the track already declared an
	/// end, or with the abort error.
	pub fn finish(self) -> Result<Finished> {
		self.finish_shared()?;
		Ok(Finished { producer: self })
	}

	/// [`Self::finish`] through a shared handle, which a session keeps to take the lower
	/// groups still in flight.
	///
	/// On a received copy whose end was already declared, this settles the wait for its tail:
	/// the session has every group stream it will get, preserving the declared boundary even
	/// when trailing keys were skipped, dropped, or never asked.
	pub(crate) fn finish_shared(&self) -> Result<()> {
		// A session settles its copy as soon as its tail does, and again as it finishes.
		if let Outcome::Ending(declared) = &self.state.read().outcome
			&& declared.tail == TailState::Settled
		{
			return Ok(());
		}
		let mut state = self.modify()?;
		if let Outcome::Ending(declared) = &mut state.outcome
			&& declared.tail.is_received()
		{
			declared.tail = TailState::Settled;
			let fin = declared.at.final_key();
			state.latch_settled();
			if let Some(fin) = fin {
				state.cache.wakes().arrived(0..fin);
			}
			return Ok(());
		}
		state.finish_local()
	}

	/// Declare the track's exclusive end, possibly ahead of the live edge.
	///
	/// `end` is the first position that will never be produced. [`Position::group`]
	/// ends before a group, so a track whose last group is 89 finishes at
	/// `Position::group(90)`. A mid-group end such as `{ group: 89, frame: 5 }` also
	/// caps group 89 at frames 0 to 4. Passing an end beyond the live edge records a
	/// known ending before the remaining groups arrive (e.g. learning a track ends at
	/// group 89 while only 87 has been received).
	///
	/// Groups and frames below `end` may still be created afterwards; anything at or past
	/// it is rejected ([`Error::Closed`]). An end that would orphan a group or frame that
	/// already exists, or a group [`Requests::drop_groups`] gave up, is
	/// [`Error::ProtocolViolation`]; on a copy a session received, a drop its wire gave there
	/// is forgotten instead. Consumers only see end-of-stream
	/// once the live edge reaches the end's group. Use [`Self::finish`] to finish at the live
	/// edge, or past it when [`Requests::drop_groups`] gave up a higher group.
	///
	/// Repeating the declared end is a no-op, and a mid-group end may refine the group
	/// boundary it falls just before (a peer may name only the boundary first). Any other
	/// second end is [`Error::ProtocolViolation`].
	///
	/// On a copy a session received, groups below the end may still be in flight:
	/// readers wait for a missing one until a grace passes, the subscription's max delay
	/// or one second without one, before ending at the boundary.
	pub fn finish_at(&mut self, end: Position) -> Result<()> {
		let mut state = self.modify()?;
		// A received copy's readers wait out a grace for groups still in flight below its end.
		let tail = match state.anchors.received() {
			true => TailState::Pending(state.cache.pool().now_wall()),
			false => TailState::Local,
		};
		match std::mem::take(&mut state.outcome) {
			Outcome::Open => state
				.refuse_dropped_past(end)
				.and_then(|()| state.declare(end, tail, false)),
			Outcome::Ending(declared) if declared.at == end => {
				state.outcome = Outcome::Ending(declared);
				Ok(())
			}
			Outcome::Ending(declared)
				if declared.at.frame == 0 && end.frame != 0 && end.final_key() == Some(declared.at.group) =>
			{
				let keep = match declared.tail {
					TailState::Local => tail,
					other => other,
				};
				let refined = state.declare(end, keep, declared.settled());
				if refined.is_err() {
					state.outcome = Outcome::Ending(declared);
				}
				refined
			}
			outcome => {
				state.outcome = outcome;
				Err(Error::ProtocolViolation)
			}
		}
	}

	/// Declare the first group the live feed serves (the wire's SUBSCRIBE_START,
	/// or the start the subscription itself requested): groups below `key`
	/// are not waited for, so a reader waiting for one fails over instead of
	/// stalling. One may still arrive late, and a fetch can still retrieve them.
	///
	/// Scoped to the current subscription's demand, so a later declaration
	/// replaces this one in either direction: a re-subscription may start
	/// earlier, and a narrowed subscription skips groups an earlier declaration
	/// still promised. Pass `None` to clear it, for demand at the live edge:
	/// its floor is unknown until the feed declares one.
	///
	/// Resolves a start a subscriber session left pending. A publisher's own track declares
	/// nothing this way: it drops what it no longer has with [`Requests::drop_groups`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn start_at(&mut self, key: impl Into<Option<u64>>) -> Result<()> {
		let start = key.into().map_or(FeedStart::Unknown, FeedStart::Declared);
		self.modify()?.set_start(start);
		Ok(())
	}

	/// [`Self::start_at`] a start the publisher resolved from its subscriber's budget. An
	/// update can cross the response, so that budget is unknown: every older group stays
	/// fillable, and a fill that finds none ends empty.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn start_resolved(&mut self, key: u64) -> Result<()> {
		self.modify()?.set_start(FeedStart::Resolved(key));
		Ok(())
	}

	/// Mark this track as a copy received from a remote publisher, before writing to it.
	///
	/// Its declared end waits for groups still in flight below it; see [`Self::finish_at`].
	/// Its readers' time starts and live joins resolve against what it holds, unless its
	/// session's wire reports where its publisher placed them (see [`Self::anchored`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn received(&self) {
		self.received_from(false);
	}

	/// Mark a copy received over moq-transport before exposing it to readers.
	#[cfg(feature = "async")]
	pub(crate) fn received_moq_transport(&self) {
		self.received_from(true);
	}

	fn received_from(&self, moq_transport: bool) {
		if let Ok(mut state) = self.modify() {
			state.moq_transport_upstream = moq_transport;
			if state.anchors == Anchors::Local {
				state.anchors = Anchors::Refused;
				state.placing += 1;
			}
		}
	}

	/// Let this received copy's readers resolve time starts and live joins as its publisher
	/// does, for a wire that reports where each range starts and media time and asks for
	/// every group the budget allows.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn anchored(&self) {
		if let Ok(mut state) = self.modify() {
			state.anchors = Anchors::Wire;
			state.placing += 1;
		}
	}

	/// Have this received copy's readers place a live join only where its upstream answered a
	/// range asking it, for a wire whose ranges carry each join and report where each starts.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn answers_joins(&self) {
		if let Ok(mut state) = self.modify() {
			state.answers_joins = true;
			state.placing += 1;
		}
	}

	/// Have this received copy wait on its wire for every start rather than give a gap up once
	/// its grace passes: a lite-07 publisher names each one, with a group, its GROUP_END, a skip,
	/// a drop, or the track's end.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn proven(&self) {
		if let Ok(mut state) = self.modify() {
			state.proven = true;
			state.arrivals.prove();
		}
	}

	/// Have this lite-07 copy say nothing of the live edge until [`Self::answer_edge`]: it is
	/// accepted live, so its readers read what lands before its upstream says where the feed
	/// is. See [`Subscriber::knows_edge`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn await_edge(&self) {
		if let Ok(mut state) = self.modify() {
			state.edge = EdgeSource::Answer { answered: false };
		}
	}

	/// Have this lite copy from before lite-07 say nothing of the live edge until it holds a live
	/// group: no answer on those wires says where the feed is, so its first group does.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn edge_from_groups(&self) {
		if let Ok(mut state) = self.modify() {
			state.edge = EdgeSource::FirstGroup { shown: false };
		}
	}

	/// Record that this lite-07 copy's upstream said where the live feed is, or that it holds
	/// nothing, once what it said is recorded; see [`Self::await_edge`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn answer_edge(&self) {
		if let Ok(mut state) = self.modify()
			&& state.edge == (EdgeSource::Answer { answered: false })
		{
			state.edge = EdgeSource::Answer { answered: true };
		}
	}

	/// Have this received copy's readers ask no fills below the start its publisher resolved
	/// from the budget, for a wire whose fills and timestamps cannot bound them by it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn fills_from_start(&self) {
		if let Ok(mut state) = self.modify() {
			state.fills_from_start = true;
		}
	}

	/// Record where the upstream publisher started each of this lite-07 copy's live history
	/// ranges, as `(time, start)` by the time each asked from (0 for the oldest group), `None`
	/// for one with no group to deliver at or before its time, replacing the last set. A
	/// reader's time start this copy cannot place among its own groups resolves to the range
	/// asked from it: a start at or before the time names the group containing it, one past the
	/// time starts the range there, and no start says no group at or before the time is left.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn time_starts(&self, starts: impl IntoIterator<Item = (u64, Option<u64>)>) {
		let mut merged: BTreeMap<u64, TimeStart> = BTreeMap::new();
		for (time, start) in starts {
			let held = merged.entry(time).or_default();
			if let Some(start) = start {
				held.start = Some(held.start.map_or(start, |held| held.min(start)));
			}
			held.past |= start.is_none_or(|start| start > time);
		}
		if let Ok(mut state) = self.modify()
			&& state.time_starts != merged
		{
			state.time_starts = merged;
			state.placing += 1;
		}
	}

	/// Fail the readers of this lite-07 copy waiting now on time start `time` with `err`, as its
	/// upstream refused the range asked to place it, the way a refused fill fails the readers
	/// of its groups. A reader waiting on it later asks again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn refuse_time(&self, time: u64, err: Error) {
		let subscriptions = self.state.read().subscriptions.clone();
		// Woken once the lock is released, so a watcher reading the demand at once finds it free.
		let mut wakes = subscriptions.lock().refuse(time, err);
		wakes.wake();
		// Recorded first, so a reader woken here finds it.
		if let Ok(mut state) = self.modify() {
			state.placing += 1;
		}
	}

	/// Record how the upstream publisher answered a range of this lite-07 copy asking the live
	/// join `min` behind the live edge through `end`: at group `start`, or `None` for nothing
	/// to deliver, asked under at most `budget`. It replaces the join's earlier answer, and
	/// places every reader of that join that began waiting before now, within the budget.
	/// Returns the tick it was recorded at.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn answer_join(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		start: Option<u64>,
		budget: Duration,
	) -> u64 {
		// Ticked first: a range added once the tick moved takes no answer recorded at it, and
		// asks again.
		let tick = demand::answered();
		let Ok(mut state) = self.modify() else {
			return tick;
		};
		state
			.join_answers
			.insert((min, end), JoinAnswer { start, budget, tick });
		// A reader's join waiting on the upstream's answer places now.
		state.placing += 1;
		tick
	}

	/// Forget the answers of the live joins `keep` rejects: no live range asks them, so no
	/// reader waits on them.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn retain_joins(&self, keep: impl Fn(Option<Duration>, Option<u64>) -> bool) {
		let stale = |state: &TrackState| state.join_answers.keys().any(|&(min, end)| !keep(min, end));
		if !stale(&self.state.read()) {
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.join_answers.retain(|&(min, end), _| keep(min, end));
		}
	}

	/// Have this received copy's readers start a time anchor at the group starting there,
	/// held or not, for a wire whose publisher starts one at the first group at or after it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn starts_at_keys(&self) {
		if let Ok(mut state) = self.modify() {
			state.starts_at_keys = true;
			state.placing += 1;
		}
	}

	/// Record that the publisher has no copy of `groups`, at any start; the public form is
	/// [`Requests::drop_groups`].
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn drop_groups(&self, groups: ops::Range<u64>) {
		self.give_up(groups, Hole::Drop);
	}

	/// Skip `groups` at any start; the public form is [`Requests::skip_groups`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn skip_groups(&self, groups: ops::Range<u64>) {
		self.skip_received(groups);
	}

	/// [`Self::skip_groups`], returning the cached keys it left alone: a skip naming a
	/// group that finished whole contradicts it, which a subscriber reports.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn skip_received(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.writer().skip_received(groups)
	}

	/// Account for `groups`, which the upstream subscription feeding this copy dropped for
	/// itself alone; see [`Writer::drop_received`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn drop_received(&self, groups: ops::Range<u64>, writers: Vec<group::Handle>) {
		self.writer().drop_received(groups, writers);
	}

	/// The parts of `groups` recorded skipped, never to be produced: a cost in the skipped
	/// runs it overlaps, not its length.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn skipped(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.state.read().skipped_in(groups)
	}

	/// The keys of `groups` the pool could not hold for a reader if recovered again (see
	/// [`TrackState::unholdable`]): each would be evicted again as it lands.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn unholdable(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.state.read().unholdable(groups)
	}

	/// Forget every run held as stale, and every run the subscription it replaces dropped for
	/// itself alone: a new upstream subscription judges them afresh, and may deliver them, so
	/// they are unknown again, and a reader that wants one fills it.
	/// Returns the runs forgotten; a group that arrived since its stale drop replaced it, so
	/// it is not among them.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn supersede_stale(&self) -> RangeSet<u64> {
		let Ok(mut state) = self.modify() else {
			return RangeSet::new();
		};
		state.supersede_stale()
	}

	/// Forget what was given up in `groups`, as the cache pool's expiry or debt does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn forget_drops(&self, groups: ops::Range<u64>) {
		self.modify().unwrap().forget_drops(groups);
	}

	/// The parts of `groups` a fill of whole groups out, queued or taken, still owes.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn fills_owe(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		// Unlocked from the track before the fills, as their other readers do.
		let fills = self.state.read().fills.clone();
		fills.read().owing(groups)
	}

	/// Record `groups` given up as `hole` describes, returning the runs recorded; see
	/// [`Writer::give_up`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn give_up(&self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		self.writer().give_up(groups, hole)
	}

	/// Readers get nothing from the cache until [`Self::set_live`]: the upstream
	/// subscription ended with this copy still held, so what it cached may go stale.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn set_idle(&mut self) {
		if let Ok(mut state) = self.modify() {
			state.set_idle();
		}
	}

	/// The route answered with its largest position, `None` for nothing yet, and the first
	/// group its feed serves when the answer names it; see [`Self::set_idle`]. Readers
	/// resume once the cache shows the largest position. A no-op unless idle, but for
	/// recording the largest: with `finished`, whether its group ended there, it is the
	/// track's largest from then on; `None` for a largest in IETF Object IDs, which do not
	/// count frames.
	///
	/// [`Error::MalformedTrack`] when the answer is behind the cache (no Largest while the
	/// copy shows groups, or a Largest before its newest position): the cache is likely
	/// another track, so the caller fails the copy and the next request builds a fresh one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn set_live(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		match self.modify() {
			Ok(mut state) => state.set_live(largest, finished, start),
			Err(_) => Ok(()),
		}
	}

	/// [`Self::set_live`] for a feed that serves no group from `largest`'s on, such as a
	/// bounded subscription of history: readers resume at once, live joins measuring from
	/// `largest`'s group, or from the first the feed sends when the answer did not know it.
	/// A no-op unless idle, but for recording the largest.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn set_live_ahead(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		match self.modify() {
			Ok(mut state) => state.set_live_ahead(largest, finished, start),
			Err(_) => Ok(()),
		}
	}

	/// [`Self::set_live`] for an answer with no Largest, where `first`, the first group the
	/// feed sent, stands in for it. The cache is not judged against it. A no-op unless idle.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn set_live_from(&mut self, first: Position, start: Option<u64>) {
		if let Ok(mut state) = self.modify() {
			state.set_live_from(first, start);
		}
	}

	/// Which groups a subscription upstream feeds this copy. Only the session knows, from its
	/// own state; the cache never tells. A bounded read's holes in history the copy reached
	/// that `fed` leaves out are misses at once, and while nothing feeds it, it reads the
	/// cache whether or not the copy is idle.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn set_fed(&self, fed: Fed) {
		// Unchanged wakes nobody: every write wakes the readers.
		if self.state.read().fed == fed {
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.fed = fed;
			state.fed_revision += 1;
		}
	}

	/// Whether `subscription` reads only history this copy already reached, which its fills
	/// answer without a subscription upstream.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reached(&self, subscription: &Subscription) -> bool {
		self.state.read().reached(subscription)
	}

	/// The end, exclusive, of the history this copy reached; see [`Self::reached`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reached_end(&self) -> Option<u64> {
		self.state.read().reached_end()
	}

	/// The groups the cache holds and still serves in `span` that are still open and owed to
	/// a reader: one holds it, or none has yet and a cursor admits it (see
	/// [`group::Handle::poll_released`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn owed_groups(&self, span: ops::Range<u64>) -> Vec<group::Handle> {
		let groups: Vec<_> = {
			let state = self.state.read();
			(state.lookup.range(span))
				.filter(|(_, slot)| slot.serves_end())
				.map(|(_, slot)| slot.serving().clone())
				.collect()
		};
		// Judged unlocked: owing a group polls this track's state.
		let waiter = kio::Waiter::noop();
		groups
			.into_iter()
			.filter(|group| group.poll_released(&waiter).is_pending())
			.collect()
	}

	/// The group of the newest Largest Object the upstream publisher's answers reported,
	/// kept however far the cache has moved past it: every group below it is history there.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reported_group(&self) -> Option<u64> {
		self.state.read().object_edge.map(|((group, _), _)| group)
	}

	/// The live feed's route answered that it reaches `group`: a live join measures from it,
	/// rather than from whichever group lands first. A no-op unless live.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn report_edge(&self, group: u64) {
		// Most answers repeat an edge already recorded: skip the write lock that wakes every reader.
		if let Feed::Live {
			first: Some(_),
			edge: Some(edge),
		} = self.state.read().feed
			&& edge >= group
		{
			return;
		}
		if let Ok(mut state) = self.modify()
			&& let Feed::Live { first, edge } = &mut state.feed
		{
			*edge = (*edge).max(Some(group));
			first.get_or_insert(group);
		}
	}

	/// An upstream subscription feeding this copy asks a live join under `budget`, before it
	/// reaches the wire: that upstream may judge a group too old under it from then on.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn judge_under(&self, budget: Duration) {
		if self.state.read().judging.is_some_and(|judging| judging <= budget) {
			return;
		}
		if let Ok(mut state) = self.modify() {
			state.judging = Some(state.judging.map_or(budget, |judging| judging.min(budget)));
		}
	}

	/// Record the upstream Object ID separately from the frame ordinal readers count.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn report_object(&self, group: u64, object: u64) {
		if let Ok(mut state) = self.modify() {
			// A frame received past the report outdates it on arrival. A frame's ordinal never
			// exceeds its Object ID, so one past the reported object proves the report stale.
			if state
				.cache
				.largest()
				.is_some_and(|largest| largest > Position { group, frame: object })
			{
				return;
			}
			let edge = state.object_edge().max(Some((group, object)));
			state.cache.advance_largest(Position::group(group));
			let mark = state.cache.largest().unwrap_or(Position::group(group));
			state.object_edge = edge.map(|edge| (edge, mark));
		}
	}

	/// The source reported its largest frame, which [`Self::largest`] follows before the
	/// frame itself arrives, and whether its group ended there, which a relay forwards. A
	/// hint about the edge: it never makes the frame readable.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn report_largest(&self, largest: Position, finished: bool) {
		self.state.read().report_answer(Some(largest), Some(finished));
	}

	/// Whether readers may take from the cache; see [`Self::set_idle`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn is_live(&self) -> bool {
		self.state.read().feed.is_live()
	}

	/// While idle, the newest group cached when the track went idle: a route asked from
	/// its head sends it again, and its first frame says whether the cache is current.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn idle_newest(&self) -> Option<u64> {
		let state = self.state.read();
		match state.feed {
			Feed::Idle { newest, .. } => newest,
			_ => None,
		}
	}

	/// [`Request::request_start`] for a copy already accepted, which a held copy's next
	/// subscription asks for again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn request_start(&mut self, key: Option<u64>) -> Result<()> {
		self.modify()?.set_start(FeedStart::Pending(key));
		Ok(())
	}

	/// The cached groups' keys in the order they arrived, which no reader's Group Order changes.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn arrival_order(&self) -> Vec<u64> {
		let state = self.state.read();
		(state.arrivals_from(0))
			.filter(|entry| state.is_current(entry.key, entry.stamp))
			.map(|entry| entry.key)
			.collect()
	}

	/// Evict group `key` from the cache, as expiry does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn evict(&self, key: u64) {
		self.modify().unwrap().evict_group(key, group::Abort::Evicted);
	}

	/// Evict group `key` from the cache, as the pool's debt does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn evict_for_debt(&self, key: u64) {
		self.modify().unwrap().evict_for_debt(key);
	}

	/// Forget every group the pool evicted, as a debt or the miss grace does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn forget_lost(&self) {
		let mut state = self.modify().unwrap();
		while state.lost.forget_oldest() {}
		state.bill_lost();
	}

	/// The exclusive end, once [`Self::finish`] or [`Self::finish_at`] declared one.
	///
	/// `None` while the track is still open ended. Both methods reject a second end, so
	/// callers that may have already declared one check here first.
	pub fn finished(&self) -> Option<Position> {
		self.state.read().declared()
	}

	/// Abort the track with the given error, for a session or relay resetting it on the wire.
	///
	/// Publishers stop a track by dropping it instead, which carries no error.
	///
	/// Consumes the handle, since nothing can be written to an aborted track. Consumers
	/// still draining get the finished groups, then the abort error. Open groups, fetched
	/// copies included, are aborted with the same error and leave the cache, so a consumer
	/// that already pulled one ends with it too, and their writers fail. The pool's idle expiry (see
	/// [`cache::Config::with_expiry`]) reclaims the rest, the latest group included, so a
	/// stale [`Consumer`] can't pin them in memory forever.
	///
	/// If the declared end had settled (the final key from
	/// [`finish_at`](Self::finish_at) was reached and every group below it finished),
	/// consumers get that end instead of the error, as after [`finish`](Self::finish).
	///
	/// [`finish`](Self::finish) is deliberately not terminal: it declares the final
	/// key, and lower-numbered groups may still be written afterwards.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort(self, err: Error) -> Result<()> {
		// Unlisted first, so the track leaves the listing before its name is free again.
		self.alive.unlist(false);
		commit_abort(self.modify()?, err, None).abort();
		Ok(())
	}

	/// Abort the track as an upstream refusal that asked to be tried again after `retry`, so
	/// a relay refuses the readers still waiting with that interval.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn refuse(self, err: Error, retry: Duration) -> Result<()> {
		self.alive.unlist(false);
		commit_abort(self.modify()?, err, Some(retry)).abort();
		Ok(())
	}

	/// Abort an unwanted track, returning the producer unchanged if consumers remain.
	///
	/// For a session that keeps serving a reader that joined since the track went idle on the
	/// upstream subscription it already holds, rather than dropping the producer, which asks
	/// for the track again. Consumer creation and the unwanted check share a lock. `Ok(())`
	/// means the track is closed, including when it was already closed. The abort is the same
	/// as [`Self::abort`]. A reader still in a group it was handed counts as a consumer until
	/// it reads the group's end.
	#[cfg_attr(
		target_pointer_width = "64",
		expect(
			clippy::result_large_err,
			reason = "return the owned producer without allocating on an idle check"
		)
	)]
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn abort_unwanted(self, err: Error) -> std::result::Result<(), Self> {
		let wanted = match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				commit_abort(guard, err, None).abort();
				false
			}
			kio::Unwanted::Closed => false,
			kio::Unwanted::Wanted => true,
		};
		if wanted {
			return Err(self);
		}
		// After the track's own lock is released; a later track of the name, listed in
		// between, keeps its listing.
		self.alive.unlist(false);
		Ok(())
	}

	/// Resolves once the track's outcome is final: `Ok` once its declared end is reached, or the
	/// abort error. Every producer leaving without
	/// either ends it cleanly at its live edge while nobody wants it, and with
	/// [`Error::Dropped`] while a reader does and no broadcast asks for it again.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		TrackState::settle(self.state.poll_ref(waiter, |state| state.poll_outcome(waiter)))
	}

	/// Poll until the track is aborted, or every producer left; ready with the cause.
	// Sessions stop serving on an abort, but keep taking lower groups past a finish.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_aborted(&self, waiter: &kio::Waiter) -> Poll<Error> {
		TrackState::poll_aborted(&self.state, waiter)
	}

	/// Return true if the track has been closed.
	pub fn is_closed(&self) -> bool {
		self.state.read().is_closed()
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn latest_key(&self) -> Option<u64> {
		self.state.read().max_key
	}

	/// The track's largest location: its newest group at the newest frame (0 while empty), `None` before any.
	pub fn largest(&self) -> Option<Position> {
		self.state.read().cache.largest()
	}

	/// Ready once the track holds content past `key`, or is closed: a later group whose
	/// first frame opened or that finished. A frameless group header
	/// does not count, since nothing says the copy reached it yet.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_past(&self, key: u64, waiter: &kio::Waiter) -> Poll<()> {
		let Some(next) = key.checked_add(1) else {
			return Poll::Pending;
		};
		let past = self.state.poll_ref(waiter, |state| {
			if state.shows(next) {
				return Poll::Ready(());
			}
			// A group starting wakes no reader parked on the track, so wait on each one past
			// it that has yet to start.
			let started = state
				.lookup
				.range(next..)
				.filter(|(_, slot)| slot.is_live())
				.any(|(_, slot)| slot.group.poll_started(waiter).is_ready() && !slot.group.is_aborted());
			match started {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		past.map(|_| ())
	}

	/// Return true if this is the same track.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Create a weak reference that doesn't prevent auto-close.
	pub(super) fn weak(&self) -> TrackWeak {
		TrackWeak::new(self.name.clone(), &self.state)
	}

	/// Create a [`Demand`]: a cloneable, watch-only handle to this track's
	/// subscriber demand.
	///
	/// Lets a publisher gate work (e.g. on-demand capture) on whether anyone is
	/// subscribed, without the ability to publish frames or close the track. The
	/// handle is weak, so holding one neither keeps the track alive nor pins its
	/// cached groups.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), self.state.passive())
	}

	/// Get a consumer handle for this in-process track.
	///
	/// Unlike a wire subscription, the info is already known, so a subscription
	/// opened from this handle resolves immediately.
	pub fn consume(&self) -> Consumer {
		Consumer::new(self.name.clone(), self.state.passive().consume_passive())
	}

	/// Subscribing to this in-process track, resolving synchronously.
	///
	/// The info is fixed at creation, so there's nothing to wait for (no
	/// SUBSCRIBE_OK round trip). Pass `None` for [`Subscription::default`].
	///
	/// Reads only the groups the subscription's ranges cover. A group reached only through
	/// live joins is skipped once the widest of their `max` convicts it, so the default
	/// [`Start::LATEST`] delivers only the latest group; a history range delivers every group
	/// it covers.
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> Subscriber {
		let preferences = subscription.into().unwrap_or_default();

		// Info is fixed at creation and survives a close/abort, so read it without
		// requiring a live producer state. If the track already ended, the returned
		// subscriber surfaces the close/abort on its first read; the preferences are
		// simply never registered (nothing aggregates them anymore).
		let info = self.info.clone();
		let subscription = Preferences::register(self.state.read(), preferences);

		// Hoisted: an inline `read()` guard would live to the end of the struct literal,
		// deadlocking against the `consume()` below.
		let broadcast = self.state.read().broadcast.clone();
		Subscriber {
			name: self.name.clone(),
			broadcast,
			info,
			inner: Inner::Plain(Cursor::new(self.state.consume(), subscription, None)),
			// A producer-side (in-process) subscribe is not egress: stay untagged.
			stats: stats::Scope::default(),
			stats_sub: Some(stats::Subscription::default()),
			_seat: None,
			largest: Reported::default(),
			parks: false,
			held: None,
		}
	}

	/// A non-blocking snapshot of the current aggregate subscription, or `None`
	/// when there are no live subscribers. Unlike [`Self::subscription`], this
	/// doesn't wait for a change or advance the change cursor.
	///
	/// Each live join's `max` in the aggregate is the subscribers' own, capped only by
	/// the local cache ceiling ([`broadcast::Info::cache_duration`]). The publisher
	/// enforces its own [`Info::max_age`], which each reader's lateness budget also
	/// applies, so the demand asked upstream is the same before and after the info lands.
	pub fn subscription(&self) -> Option<Subscription> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		snapshot_subscription(&subs, bound)
	}

	/// Arm `waiter` for the next change to the subscribers' demand, without reading it: a
	/// caller that follows each subscriber's own edits needs the wake, not the aggregate,
	/// whose ranges cost every subscriber's to build.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn watch_subscription(&self, waiter: &kio::Waiter) {
		watch_combined(&self.state, waiter);
	}

	/// The aggregate subscription once it changes: the most demanding request across all
	/// live subscribers, or `None` once the last one drops. Errors once the track is aborted.
	///
	/// Used by relays to forward downstream demand upstream (e.g. SUBSCRIBE_UPDATE).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_subscription_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Subscription>>> {
		// Surface an abort as the stream ending. `poll_closed` parks on the closed
		// waiters, so per-group churn on the track state never wakes this poll.
		if self.state.poll_closed(waiter).is_ready() {
			let abort = self.state.read().outcome.aborted().cloned();
			return Poll::Ready(Err(abort.unwrap_or(Error::Dropped)));
		}

		// Read the bound before locking `subs`, so the aggregation never nests the two locks.
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);

		poll_combined_changed(&subs, bound, &mut self.prev_subscription, waiter).map(Ok)
	}

	/// Count `seen` as the aggregate already acted on, so
	/// [`Self::poll_subscription_changed`] reports only a change from it: the demand a
	/// subscriber session asked upstream for before accepting the track, or `None`
	/// after abandoning that setup.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn seen_subscription(&mut self, seen: Option<Subscription>) {
		self.prev_subscription = seen;
	}

	/// How long a subscriber session's tail waits for a late group: `budget`, bounded by how
	/// long the publisher keeps one. The aggregate asked upstream is not bounded by it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn tail_grace(&self, budget: Duration) -> Duration {
		ledger::grace(clamp_max_delay(budget, self.state.read().max_age_bound()))
	}

	/// An empty bill against this track's cache account, for a subscription's tail ledger.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn tail_bill(&self) -> cache::Reader {
		self.state.read().cache.reader()
	}

	/// Create a [`Requests`] handle that serves on-demand fetches of uncached
	/// (old) groups. Most producers never need this; a relay creates one to fetch
	/// past groups from upstream.
	pub fn requests(&self) -> Requests {
		Requests::new(self.name.clone(), self.state.clone())
	}

	fn modify(&self) -> Result<kio::Mut<'_, TrackState>> {
		TrackState::modify(&self.state)
	}
}

/// A track whose producer [finished](Producer::finish) it: its end is declared, and it can
/// still take or serve an older group below that end, or be read, but not append.
///
/// Dropping it releases this handle like dropping a [`Producer`]: once no clone is left, the
/// track leaves its broadcast's listing as finished, so a new reader can no longer find it.
///
/// ```compile_fail,E0599
/// # fn cannot_append(track: moq_net::track::Finished) {
/// let _ = track.append_next();
/// # }
/// ```
#[must_use = "dropping the last handle releases the track, which new readers can then no longer find"]
pub struct Finished {
	producer: Producer,
}

impl Finished {
	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.producer.name()
	}

	/// The parent broadcast this track belongs to.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.producer.broadcast()
	}

	/// The properties this track was created with.
	pub fn info(&self) -> &Info {
		&self.producer.info
	}

	/// Serve on-demand fetches of uncached groups below the end; see [`Producer::requests`].
	pub fn requests(&self) -> Requests {
		self.producer.requests()
	}

	/// Create an empty older group below the end, for tests; see [`Producer::create_empty`].
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn create_empty(&self, group: group::Info) -> Result<group::Producer> {
		self.producer.create_empty(group)
	}

	/// Abort the track as a session resetting a finished copy does, for tests; see
	/// [`Producer::abort`].
	#[cfg(test)]
	pub(crate) fn abort(self, err: Error) -> Result<()> {
		self.producer.abort(err)
	}

	/// Resolves once the track's outcome is final; see [`Producer::poll_closed`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.producer.poll_closed(waiter)
	}

	/// Get a consumer handle for this in-process track.
	pub fn consume(&self) -> Consumer {
		self.producer.consume()
	}

	/// Subscribe to this in-process track; see [`Producer::subscribe`].
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> Subscriber {
		self.producer.subscribe(subscription)
	}
}

/// Serves the groups a track's readers miss, the group-level analogue of
/// [`broadcast::Requests`].
///
/// Most tracks never serve old content, so this capability lives on a dedicated
/// handle rather than [`Producer`]: a relay creates one (via
/// [`Producer::requests`] or [`Request::requests`]) to pull past groups
/// from upstream. While at least one is alive a reader's miss queues a [`FillGroups`] for it
/// to serve; with none, the miss is named dropped, and a cache-miss
/// [`Consumer::fetch_group`] on an accepted track fails fast with `Error::Stream(StreamError::NotFound)`.
/// Keep taking fills until it drops: a reader waits on its fill until it is answered or
/// dropped, so a handle left alive but unread stalls that reader.
///
/// On the track's own publisher a fetch ([`Consumer::fetch_group`], or a peer's bounded read of
/// named groups) also asks for groups past the newest one produced. A handler that may still
/// produce such a group, as a store still recording does, leaves it unanswered while keeping the
/// fill: the live feed delivering it answers the fill. [`FillGroups::drop_groups`] says it never
/// will be.
///
/// A live handle also lets a reader at a frame a group copy shed replay it: a [`FillGroups`] of
/// that one group from that frame asks for a flight, a copy of its own paced by the readers
/// riding it, which they leave for the copy ahead once it holds their frame within reach.
/// Serve it like any group, and stop once nobody reads it: see [`FillGroups::is_wanted`].
pub struct Requests {
	name: Arc<str>,
	// Kept to insert served groups into the cache and observe track abort.
	state: kio::Producer<TrackState>,
	// The fills this handle drains; its handler count gates queueing. A handler doesn't keep
	// the track alive: the last producer dropping ends it, and the fills with it.
	fills: kio::Shared<FillState>,
	// The handler generation it serves, which a renewal retires (see `FillState::retire`).
	generation: u64,
}

impl Requests {
	/// The writer for an accepted request: before [`Request::accept`] mints its producer, a
	/// fill may have installed provisional info, which is no publisher's to write under.
	fn writer(&self) -> Result<Writer<'_>> {
		match self.state.read().minted() {
			// A handle a renewal retired writes nothing into the next producer's track.
			true => Ok(Writer(&self.state, Some(self.generation))),
			false => Err(Error::Stream(StreamError::NotFound)),
		}
	}

	fn new(name: Arc<str>, state: kio::Producer<TrackState>) -> Self {
		let fills = state.read().fills.clone();
		let (first, generation) = {
			let mut fills = fills.lock();
			let first = !fills.has_handlers();
			(first, fills.add_handler())
		};
		if first {
			state.read().cache.wakes().wake_all();
		}
		Self {
			name,
			state,
			fills,
			generation,
		}
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The next run of groups readers miss, to serve via [`FillGroups::accept`] and
	/// [`FillGroups::drop_groups`], including the group containing a reader's time start that
	/// no group the cache holds places (see [`FillGroups::floor`]), and a fetch's groups past the
	/// newest one produced (see [`Requests`]).
	///
	/// A relay fetches the run upstream; an origin serves the groups its cache evicted
	/// from its own store, as `moq-archive` does. `None` once the track's last producer
	/// dropped, finished or not, and its abort once aborted: a handler never keeps the track
	/// open itself, so its loop ends with the track. A track renewed for a reader still on it
	/// ends this handler too: the next producer's own [`Producer::requests`] serves it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested_fill(&self, waiter: &kio::Waiter) -> Poll<Result<Option<FillGroups>>> {
		fill::poll_requested(&self.state, &self.fills, self.generation, waiter)
	}

	/// The next fill, which a test expects to name a single group.
	#[cfg(test)]
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(crate) fn poll_requested_fill_group(&self, waiter: &kio::Waiter) -> Poll<Result<GroupFill>> {
		// The track's end reads as `Dropped` here, so a test's `while let Ok(..)` loop exits.
		self.poll_requested_fill(waiter).map(|fill| {
			let fill = fill?.ok_or(Error::Dropped)?;
			assert_eq!(fill.end() - fill.start().group, 1, "a one-group fill");
			Ok(fill.group(fill.start().group))
		})
	}

	/// Watch subscriber demand without keeping the track alive.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), self.state.passive())
	}

	/// Create a group whose first frame is `frame`, whose timestamp is where the group starts:
	/// its key on the track, in the track's timescale. Unlike [`Producer::append_group`] it may
	/// start below the newest group, as a store replaying history or an end-to-end copy does.
	///
	/// It says nothing about the starts around it. A start below it the track's own publisher
	/// never produced stays owed while a [`Requests`] handle lives, since that handle may still
	/// create it: an ordered reader waits on it, locally or through a relay. Once the last
	/// handle drops, every such start is skipped, except those a fill already taken still
	/// answers. A start already skipped is refused with [`Error::Skipped`], a timestamp that
	/// doesn't match the track with [`StreamError::TimestampMismatch`] (as
	/// [`Producer::write_frame`] says), and a request not yet accepted with [`StreamError::NotFound`](StreamError::NotFound).
	///
	/// A start another group holds is replaced: the new group takes the slot, and readers
	/// already draining the old one keep their own handle. The same broadcast, track, and
	/// group start always name the same content, and nothing checks it, as with
	/// [`Producer::append_group`]. Two writers that may race to one start use
	/// [`Self::claim_group`] instead.
	pub fn create_group(&self, frame: frame::Frame) -> Result<group::Producer> {
		self.writer()?.create_group(frame)
	}

	/// [`Self::create_group`], unless another live group already holds the start: then
	/// `None`, and that group is left alone. The first writer of a start wins.
	pub fn claim_group(&self, frame: frame::Frame) -> Result<Option<group::Producer>> {
		self.writer()?.claim_group(frame)
	}

	/// [`Self::create_group`] with its first frame streamed: the group exists once this
	/// returns, and [`frame::Producer::finish`] hands it back to write the rest.
	pub fn create_frame(&self, frame: frame::Info) -> Result<frame::Producer> {
		self.writer()?.create_frame(frame)
	}

	/// Whether a live group holds `start`, the key [`Self::claim_group`] would find taken: for
	/// a writer that skips the work of producing a group another writer already holds.
	pub fn has_group(&self, start: u64) -> bool {
		self.state.read().holding_group(start, 0).is_some()
	}

	/// Record that the publisher has no copy of `groups`, at any start: none will arrive now,
	/// so a reader waiting on one moves past it as not found, a group still arriving in them
	/// ends, the declared end does not wait for them, and a relay serving this track forwards
	/// the drop.
	///
	/// For a producer that cannot produce a group it may have had, such as a replay whose copy
	/// was pruned or a store re-created without its earlier groups; one that never will
	/// produce it says so with [`Self::skip_groups`]. Unlike a skip it is not final: a group
	/// created there later is served, but only to a reader that has not yet moved past it. A
	/// reader the drop already settled, here or through a relay, never sees it: the same
	/// broadcast, track, and group start always name the same content, so a publisher that
	/// re-creates a group it dropped breaks that for its own broadcast alone. Unlike a group, a
	/// drop needs no track info, so it lands before the request is accepted too.
	///
	/// Once the track declared its end, naming any group at or past it is [`Error::Closed`], and
	/// nothing is recorded: no group exists there to give up. A handle a renewal retired records
	/// nothing either, with [`Error::Dropped`].
	pub fn drop_groups(&self, groups: ops::Range<u64>) -> Result<()> {
		Writer(&self.state, Some(self.generation)).drop_local(groups)
	}

	/// Declare that the track will never hold `groups`, at any start, as
	/// [`group::Producer::skip`] does for one group. A group that finished here keeps what it
	/// is, since it was produced after all; one still arriving, or cut short, ends for good.
	/// Unlike a group, a skip needs no track info, so it lands before the request is accepted
	/// too.
	pub fn skip_groups(&self, groups: ops::Range<u64>) {
		Writer(&self.state, Some(self.generation)).skip_received(groups);
	}
}

impl Clone for Requests {
	fn clone(&self) -> Self {
		// Count each live handle (mirrors `broadcast::Requests`).
		self.fills.lock().join_handler(self.generation);
		Self {
			name: self.name.clone(),
			state: self.state.clone(),
			fills: self.fills.clone(),
			generation: self.generation,
		}
	}
}

impl Drop for Requests {
	fn drop(&mut self) {
		// Unlike `broadcast::Requests`, dropping the last handle doesn't abort the track:
		// a live `Producer` may still be serving the subscription. It just stops serving
		// fills: a queued one no handler will ever take closes, so its readers stop
		// waiting on it, while one already taken stays with its `Fill`.
		//
		// The last handle was the only writer that could create a start below the head, so the
		// own publisher's starts it left unproduced are skipped first, under the track lock
		// (then the fills lock, as everywhere): a reader waiting on one sees the skip, not the
		// closed fill. A start a taken fill still answers stays with that fill.
		//
		// Ending a queued fill wakes its fetch, which reads the track inline: wakes wait for
		// both locks to drop.
		let _hold = kio::hold();
		let Ok(mut state) = TrackState::modify(&self.state) else {
			self.fills.lock().remove_handler(self.generation);
			return;
		};
		let mut fills = self.fills.lock();
		// A handle a renewal retired was counted out then, and skips nothing for the next
		// producer, whose own handles may still create those starts.
		if fills.generation() != self.generation {
			return;
		}
		fills.remove_handler(self.generation);
		let skipped = TrackState::skip_unclaimed(&mut state, &fills, None);
		drop(fills);
		if !skipped {
			return;
		}
		state.charge_debt();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
	}
}

/// Ends the track when the last [`Producer`] drops. A [`Requests`] handler doesn't count.
///
/// A refcount rather than a "am I the last one?" check inside `Drop`: that answer is a
/// snapshot, and acting on it is exactly what invalidates it. The track state's own
/// producer count can't answer it either, since a group settling its eviction debt
/// upgrades the account's weak handle and counts there for the duration (see
/// [`cache::Track::settle`]). Holding a producer of its own also keeps the state
/// writable until the teardown has run, whatever order the last owner's fields drop in.
struct Alive {
	name: Arc<str>,
	state: kio::Producer<TrackState>,

	// Set when a `Producer` is first minted, so a `Request` nobody accepted isn't reported as
	// an abandoned publisher.
	published: AtomicBool,

	// Set for a request asking again for a track whose last producer dropped while read.
	renewal: AtomicBool,

	// Ingress subscription for this track, opened by the tagged producer that claimed
	// it and closed when this guard drops.
	stats: OnceLock<stats::Subscription>,

	// The broadcast the track was created or requested in. Its closing ends a track still
	// read when this guard drops with `Unroutable`, and a renewable track asks it again.
	home: OnceLock<broadcast::Home>,

	// Set for a track a `Requests` handler took, which its home is asked for again when this
	// guard drops while a reader still wants it. A track created upfront never is.
	renewable: AtomicBool,

	// The broadcast's listing of a track its producer created, withdrawn once the track
	// leaves the table: on abort, or when this guard drops.
	listed: kio::Lock<Option<broadcast::Unlist>>,
}

impl Alive {
	fn new(name: Arc<str>, state: kio::Producer<TrackState>) -> Arc<Self> {
		Arc::new(Self {
			name,
			state,
			published: Default::default(),
			renewal: Default::default(),
			stats: Default::default(),
			home: OnceLock::new(),
			renewable: Default::default(),
			listed: kio::Lock::new(None),
		})
	}

	fn list(&self, unlist: broadcast::Unlist) {
		*self.listed.lock() = Some(unlist);
	}

	/// Withdraw the track from its broadcast's listing, as one that `finished` or left
	/// unfinished, returning whether it was listed. Never under the broadcast's lock.
	fn unlist(&self, finished: bool) -> bool {
		let unlist = self.listed.lock().take();
		let listed = unlist.is_some();
		if let Some(unlist) = unlist {
			unlist.unlist(finished);
		}
		listed
	}

	/// Note that a [`Producer`] was minted from this track, optionally under a tagged
	/// broadcast's ingress scope (counted as one subscription for as long as the track
	/// has a publisher).
	fn publish(&self, stats: Option<&stats::Scope>) {
		self.published.store(true, Ordering::Relaxed);
		if let Some(scope) = stats {
			// At most one scope ever arrives: a track is minted either through
			// `Producer::new` (+ `with_stats`) or through `Request::accept`, never both.
			let _ = self.stats.set(scope.subscribe());
		}
	}
}

impl Drop for Alive {
	fn drop(&mut self) {
		// Every wake the teardown makes, its fills' and a renewal's included, waits until its
		// locks drop: a reader polled inline from one reads this track or its broadcast.
		let _hold = kio::hold();
		// Withdrawn before the state closes, so the track leaves the listing before a
		// later one can take its name. It finished if its producer declared its end.
		let finished = self.state.read().outcome.end().is_some();
		self.unlist(finished);
		if let Ok(mut state) = self.state.write() {
			state.release_ingress();
		}
		// A request nobody accepted was never publishing; there's nothing to tear down.
		if !self.published.load(Ordering::Relaxed) {
			// Unless it renewed a published track: end that as its producer's drop would have,
			// so the live edge held for the next producer stops being protected. Without asking
			// its broadcast again, whose queue may be dropping it under the broadcast's lock.
			if self.renewal.load(Ordering::Relaxed)
				&& let Ok(state) = self.state.write()
				&& matches!(state.outcome, Outcome::Open)
			{
				Self::drop_wanted(state, &self.name);
			} else if let Ok(mut state) = self.state.write() {
				// Closed here, as `Request::reject` does: a `Requests` taken from it keeps none open.
				// A fill served before the accept may have cached a group, which the closed-track
				// sweep then reclaims.
				state.release_fills();
				state.close_cache();
				state.close();
			}
			return;
		}
		// Decided under the lock a lookup joins the track under: a reader either joins in
		// time to be handed to the next producer, or finds the track closed and asks afresh.
		let (mut state, home, unroutable) = match self.state.write_unwanted() {
			kio::Unwanted::Idle(state) => return Self::close_unwanted(state),
			// Asked before the track's lock, which the broadcast's precedes: a broadcast nobody
			// serves leaves the track to end as dropped, its budget unspent, and one that closed
			// leaves it to end as unroutable.
			kio::Unwanted::Wanted => {
				let home = self.home.get();
				let unroutable = home.is_some_and(|home| home.closing());
				let home = home
					.filter(|home| self.renewable.load(Ordering::Relaxed) && home.serves())
					.cloned();
				match self.state.write() {
					Ok(state) => (state, home, unroutable),
					Err(_) => return,
				}
			}
			kio::Unwanted::Closed => return,
		};
		// The last producer going away ends what it declared: nothing protects its live edge
		// anymore, so the pool's idle expiry reclaims what a stale consumer would pin.
		match std::mem::take(&mut state.outcome) {
			Outcome::Open => {}
			// Groups still missing below the boundary can no longer arrive, so a reader
			// waiting on one ends cleanly instead of with `Dropped`.
			Outcome::Ending(end) => {
				state.outcome = Outcome::Sealed(end);
				state.close_cache();
				state.release_fills();
				// Closed here, not by the last handle: a `Requests` or taken fill keeps none open.
				state.close();
				return;
			}
			outcome => {
				state.outcome = outcome;
				state.release_fills();
				return;
			}
		}
		// Its broadcast went offline: a reader looks for another route rather than waiting on a
		// producer that dropped.
		if unroutable {
			state.release_fills();
			commit_abort(state, Error::Stream(crate::StreamError::Unroutable), None).abort();
			return;
		}
		// Each renewal spends the budget a reader joining refilled: a handler failing each time
		// would otherwise loop for as long as the reader stays.
		let Some(home) = home else {
			return Self::drop_wanted(state, &self.name);
		};
		if std::mem::replace(state.renewal_spent.get_mut(), true) {
			return Self::drop_wanted(state, &self.name);
		}
		// A reader still wants the track, so its broadcast asks for it again, as a later lookup
		// would, and the reader waits on the same state for the next producer. The groups this
		// producer left open end as superseded: nobody can finish them, and the next producer's
		// groups replace them, so a reader holding one moves on as past any group gone old.
		let (resume, mut open) = state.tear_down(Error::Stream(StreamError::Old));
		state.publication = Publication::Pending;
		state.handoff = resume;
		// The outgoing producer's handlers go with it: one still waiting would otherwise take a
		// fill meant for the next producer, from a source that already stopped.
		let generation = state.fills.lock().retire();
		let cache = state.cache.clone();
		drop(state);
		// As a first handler appearing does (`Requests::new`): reads parked on their drift budget
		// look again now a handler counts in.
		cache.wakes().wake_all();
		// A track a handler served was never listed, so its renewal isn't either.
		let request = Request::renew(self.name.clone(), self.state.clone(), home.clone(), generation);
		let Err(request) = home.request(request) else {
			return open.abort();
		};
		// The broadcast stopped serving since it was asked, so nothing will serve it again: its
		// readers, and those holding only an open group, end as at an abrupt teardown, resuming
		// where this producer stopped, unless the broadcast's end already refused them.
		open.err = Error::Dropped;
		open.abort();
		if let Ok(state) = request.state.write()
			&& state.publication == Publication::Pending
			&& matches!(state.outcome, Outcome::Open)
		{
			Self::end_dropped(state, &self.name, resume);
		}
	}
}

impl Alive {
	/// End a track nobody wants, cleanly at its live edge: no reader is left to tell, and a
	/// later lookup finds it closed and requests it afresh. Closed under the lock a lookup
	/// joins under, so none joins in between.
	fn close_unwanted(mut state: kio::Mut<'_, TrackState>) {
		state.release_fills();
		let open = match std::mem::take(&mut state.outcome) {
			Outcome::Open => {
				let (resume, open) = state.tear_down(Error::Stream(StreamError::Cancel));
				let end = Position::group(state.next_key());
				state.outcome = match state.declare(end, TailState::Local, true) {
					Ok(()) => match std::mem::take(&mut state.outcome) {
						Outcome::Ending(end) => Outcome::Sealed(end),
						_ => unreachable!("declare sets the end"),
					},
					Err(_) => Outcome::Dropped { resume },
				};
				Some(open)
			}
			Outcome::Ending(end) => {
				state.outcome = Outcome::Sealed(end);
				None
			}
			// Only an abort, which closes the channel, leaves another outcome while a producer
			// remains, and `write_unwanted` found it open.
			outcome => {
				state.outcome = outcome;
				return;
			}
		};
		state.close_cache();
		state.close();
		if let Some(open) = open {
			open.abort();
		}
	}

	/// End a track a reader still wants and no broadcast will ask for again, abruptly, as an
	/// abort with [`Error::Dropped`] does: the open groups go and the finished ones stay for
	/// readers still draining.
	fn drop_wanted(mut state: kio::Mut<'_, TrackState>, name: &str) {
		let (resume, open) = state.tear_down(Error::Dropped);
		Self::end_dropped(state, name, resume);
		open.abort();
	}

	/// End a torn-down track with [`Error::Dropped`], at the `resume` position its teardown
	/// found: a second teardown would find the open groups already gone.
	fn end_dropped(mut state: kio::Mut<'_, TrackState>, name: &str, resume: Option<Position>) {
		state.release_fills();
		tracing::warn!(track = %name, "track::Producer dropped without finish()");
		state.outcome = Outcome::Dropped { resume };
		state.close_cache();
		state.close();
	}
}

/// Poll the counted aggregate without registering on individual readers.
fn poll_combined_changed(
	subs: &SubscriptionsLock,
	bound: Option<Duration>,
	prev: &mut Option<Subscription>,
	waiter: &kio::Waiter,
) -> Poll<Option<Subscription>> {
	subs.lock().poll_changed(bound, prev, waiter)
}

/// Arm `waiter` for the next change to the counted aggregate, reading none of it.
fn watch_combined(state: &kio::Producer<TrackState>, waiter: &kio::Waiter) {
	let subs = state.read().subscriptions.clone();
	subs.lock().watch(waiter);
}

/// Read the counted aggregate without walking the audience.
fn snapshot_subscription(subs: &SubscriptionsLock, bound: Option<Duration>) -> Option<Subscription> {
	clamp_combined(subs.lock().combined(), bound)
}

/// Clamp a drift budget to a max age: nobody can wait for a late group longer than it
/// stays fresh.
///
/// The single clamp point. Subscribers hold their preferences verbatim, so what they asked
/// for stays readable, and it is applied here on both sides of the aggregate: to the
/// combined request the publisher sees ([`clamp_combined`]), with the local cache ceiling
/// ([`TrackState::demand_bound`]), and to one subscriber's own budget when it decides a
/// group is stale ([`TrackState::is_stale`]), with the publisher's window too
/// ([`TrackState::max_age_bound`]). The publisher applies its own window to the request,
/// and `min` distributes over the `max` that combines the subscribers, so a group is stale
/// under the request exactly when it is stale for one of them. `bound` is `None` when
/// nothing imposes a window.
fn clamp_max_delay(mut max_delay: Duration, bound: Option<Duration>) -> Duration {
	if let Some(bound) = bound {
		max_delay = max_delay.min(bound);
	}
	max_delay
}

/// Clamp each live join's `max` in the aggregate to `bound`; see [`clamp_max_delay`]. A
/// bound that doesn't lower a budget leaves it as is, so an unbounded one stays `None` on the
/// wire rather than becoming a huge value no version can carry. History ranges carry no
/// budget: what the publisher keeps bounds them.
fn clamp_combined(combined: Option<Subscription>, bound: Option<Duration>) -> Option<Subscription> {
	let mut combined = combined?;
	let Some(bound) = bound else {
		return Some(combined);
	};
	for range in &mut combined.ranges {
		if let Start::Live { max, .. } = &mut range.start
			&& subscription::budget(*max) > bound
		{
			*max = Some(bound);
		}
	}
	for join in &mut combined.joins {
		join.budget = join.budget.min(bound);
	}
	Some(combined)
}

/// A front's logical track served from one route's copy, for benches.
#[cfg(any(feature = "fuzz", all(test, feature = "async")))]
pub(crate) struct Routed {
	/// The logical track readers subscribe to.
	pub logical: Producer,
	/// The route's copy, which its source writes.
	pub copy: Producer,
	/// Concludes the logical track once dropped.
	#[cfg_attr(
		not(all(test, feature = "async")),
		expect(dead_code, reason = "only tests switch routes")
	)]
	routes: super::resume::Producer,
}

#[cfg(any(feature = "fuzz", all(test, feature = "async")))]
impl Routed {
	/// A logical track named `name`, and a copy of it serving it, both with `info`.
	pub(crate) fn new(name: &str, info: Info) -> Self {
		let broadcast = Arc::new(broadcast::Info::default());
		let routes = super::resume::Producer::new();
		let logical = Request::new(broadcast.clone(), name)
			.routes(routes.consume())
			.accept(info.clone());
		let copy = Producer::new(broadcast, name, info);
		routes.serve(copy.consume());
		Self { logical, copy, routes }
	}

	/// Serve the logical track from `copy` from now on, as a front switching routes does.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn switch(&self, copy: &Producer) {
		self.routes.serve(copy.consume());
	}
}

/// A session at its live-edge budget, for benches: `quiet` edges that moved first, each
/// holding one frame nobody read, and one edge written a frame at a time, which a reader
/// takes as it lands. Each write past the budget reclaims.
#[cfg(all(feature = "async", any(test, feature = "fuzz")))]
pub(crate) struct EdgesBench {
	_quiet: Vec<(Producer, group::Producer)>,
	written: Producer,
	group: group::Producer,
	reader: group::Consumer,
	frame: bytes::Bytes,
	frames: usize,
}

#[cfg(all(feature = "async", any(test, feature = "fuzz")))]
impl EdgesBench {
	/// Frames the written edge takes before it moves to a new group.
	const GROUP: usize = 1024;

	/// `quiet` quiet edges of a `frame`-byte frame each, and a written edge of `frame`-byte
	/// frames, with room past the quiet edges for a new group's first frame, two more, and
	/// the two log segments of slots a shed may leave billed, so only the written edge sheds.
	pub(crate) fn new(quiet: usize, frame: usize) -> Self {
		let frame = bytes::Bytes::from(vec![0u8; frame]);
		// What an edge of one frame bills, measured on a session that never sheds.
		let probe = Self::session(Some(u64::MAX));
		let (_edge, edge) = (Self::quiet(&probe, "probe", &frame), probe.edges.used());
		let slots = 2 * kio::log::Writer::<group::Entry>::SEGMENT_HEAP as u64;
		let room = edge + 2 * frame.len() as u64 + slots;
		let broadcast = Self::session(Some(edge * quiet as u64 + room));
		let quiet = (0..quiet)
			.map(|i| Self::quiet(&broadcast, &format!("quiet{i}"), &frame))
			.collect();
		let written = Producer::new(broadcast, "written", Info::timed());
		let (group, reader) = Self::open(&written);
		Self {
			_quiet: quiet,
			written,
			group,
			reader,
			frame,
			frames: 0,
		}
	}

	fn session(limit: Option<u64>) -> Arc<broadcast::Info> {
		Arc::new(broadcast::Info {
			edges: cache::Edges::new(limit),
			..Default::default()
		})
	}

	fn quiet(broadcast: &Arc<broadcast::Info>, name: &str, frame: &bytes::Bytes) -> (Producer, group::Producer) {
		let producer = Producer::new(broadcast.clone(), name, Info::timed());
		let mut group = producer.append_next().expect("open");
		group
			.write_frame(frame::Frame::new(Self::time(&group), frame.clone()))
			.expect("open");
		(producer, group)
	}

	/// Where `group` starts on a millisecond track, so groups start in key order.
	fn time(group: &group::Producer) -> Timestamp {
		Timestamp::from_millis(group.start).expect("a bench key fits a timestamp")
	}

	fn open(written: &Producer) -> (group::Producer, group::Consumer) {
		let group = written.append_next().expect("open");
		let reader = written.consume().peek_group(group.start).expect("cached");
		(group, reader)
	}

	/// Write one frame to the written edge and read it, moving to a new group every
	/// [`Self::GROUP`] frames.
	pub(crate) fn write(&mut self) {
		if self.frames == Self::GROUP {
			(self.group, self.reader) = Self::open(&self.written);
			self.frames = 0;
		}
		self.frames += 1;
		let time = Self::time(&self.group);
		self.group
			.write_frame(frame::Frame::new(time, self.frame.clone()))
			.expect("open");
		let read = self.reader.poll_read_frame(&kio::Waiter::noop());
		assert!(matches!(read, Poll::Ready(Ok(Some(_)))), "{read:?}");
	}
}

/// A weak reference to a track that doesn't prevent auto-close.
#[derive(Clone)]
pub(super) struct TrackWeak {
	key: Key,
	state: kio::ProducerPassive<TrackState>,
}

impl TrackWeak {
	fn new(name: Arc<str>, state: &kio::Producer<TrackState>) -> Self {
		let meta = state.read().meta;
		Self {
			key: Key { name, meta },
			state: state.passive(),
		}
	}

	/// Join the cached track's demand, or `None` once it has closed.
	///
	/// The count moves under the same lock an idle teardown closes the track under: a
	/// request either joins in time to be served by the next producer, or gets nothing and
	/// re-requests the track. It is never handed a track that is already on its way out.
	pub(super) fn try_consume(
		&self,
		subscription: Option<&Subscription>,
	) -> Option<(kio::Consumer<TrackState>, Option<Preferences>)> {
		let state = self.state.read();
		// Refilled before the join counts as demand, so a last producer dropping once it does
		// sees the refill and asks for the track again.
		state.renewal_spent.store(false, Ordering::Relaxed);
		// Register before the first consumer can wake the serving session, while
		// still refusing a copy whose idle teardown already committed.
		let preferences = subscription.map(|value| Preferences::register(state, value.clone()));
		Some((self.state.try_consume()?, preferences))
	}

	/// Whether a producer serves the track, rather than a request still waiting for one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn minted(&self) -> bool {
		self.state.read().minted()
	}

	/// Read the cached track without joining its demand.
	pub(super) fn peek(&self) -> kio::ConsumerPassive<TrackState> {
		self.state.consume_passive()
	}

	/// The broadcast lookup key (clone is a refcount bump, and the same name `Arc` is shared
	/// with the track's handles).
	pub(super) fn key(&self) -> &Key {
		&self.key
	}

	/// The shared name handle.
	pub(super) fn name(&self) -> &Arc<str> {
		&self.key.name
	}

	/// Reject a track nothing ever served, resolving its pending subscribes with `err`.
	///
	/// A track whose [`Producer`] was minted is left alone and this returns false;
	/// so is one a handler claimed, and one that already carries an abort reason. Fetched backfill can install
	/// [`Info`] before acceptance, so metadata alone does not prove a publisher exists.
	///
	/// Closes the state like [`Producer::abort`], so a [`Request`] still held by the
	/// publisher can't `accept` its way back to life afterwards.
	pub(super) fn reject(&self, err: Error) -> bool {
		let Some(producer) = self.state.upgrade() else {
			return false;
		};
		let Ok(mut state) = producer.write() else {
			return false;
		};
		if state.publication != Publication::Pending || state.outcome.aborted().is_some() {
			return false;
		}
		state.reject(err, None);
		state.close();
		true
	}

	/// Whether its producer declared the track's end, which is how its listing ends too.
	pub(super) fn is_finished(&self) -> bool {
		self.state.read().outcome.end().is_some()
	}

	/// Whether anyone is consuming the track right now. A closed track doesn't
	/// count even if consumers linger to drain its cache: no new work is owed.
	pub(super) fn is_wanted(&self) -> bool {
		!self.state.is_closed() && self.state.wanted()
	}

	/// Whether any handle still reads the track, closed or not, such as a fetch of a finished
	/// track still reading its group.
	pub(super) fn is_held(&self) -> bool {
		self.state.wanted()
	}

	/// A [`Demand`] on the cached track, for a broadcast to watch.
	pub(super) fn demand(&self) -> Demand {
		Demand::new(self.key.name.clone(), self.state.clone())
	}

	/// [`Self::subscription`] without its ranges, costing none of them.
	pub(super) fn terms(&self) -> Option<(Subscription, usize)> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		let subs = subs.lock();
		Some((clamp_combined(subs.terms(), bound)?, subs.len()))
	}

	/// The widest staleness budget the readers' subscriptions ask (see
	/// [`subscription::budget`]), a limited one bounded by the publisher's max age, without
	/// building their ranges, or `None` without a subscription. `waiter` wakes once they change.
	pub(super) fn poll_budget(&self, waiter: &kio::Waiter) -> Option<Duration> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		let mut subs = subs.lock();
		subs.watch(waiter);
		// A history range or an unlimited live one asks no limit, which the bound would mistake
		// for one as wide as the cache.
		(subs.len() != 0).then(|| match subs.max_delay() {
			Duration::MAX => Duration::MAX,
			widest => clamp_max_delay(widest, bound),
		})
	}

	/// The readers' aggregate demand and contribution count, or `None` without one.
	pub(super) fn subscription(&self) -> Option<(Subscription, usize)> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		let subs = subs.lock();
		Some((clamp_combined(subs.combined(), bound)?, subs.len()))
	}

	/// End the track with `err` unless a reader holds it, atomically with lookups: a
	/// lookup either gets a consumer in time to keep it, or finds it closed and asks
	/// afresh. True once the track is gone.
	pub(super) fn abort_unwanted(&self, err: Error) -> bool {
		let Some(producer) = self.state.upgrade() else {
			return true;
		};
		match producer.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				commit_abort(guard, err, None).abort();
				true
			}
			kio::Unwanted::Closed => true,
			kio::Unwanted::Wanted => false,
		}
	}

	/// `Ready(Ok)` while anyone reads the open track, `Ready(Err)` once it closed, and
	/// otherwise park `waiter` for the next reader. Only `Pending` registers: act on the
	/// answer, not a later [`Self::is_wanted`], or a reader leaving in between is never seen.
	pub(super) fn poll_wanted(&self, waiter: &kio::Waiter) -> Poll<std::result::Result<(), kio::Closed>> {
		self.state.poll_wanted_changed(waiter, false).map_ok(drop)
	}

	/// `Ready` once [`Self::is_held`] differs from `last`, closed or not, and otherwise park
	/// `waiter` for the change.
	pub(super) fn poll_held_changed(&self, waiter: &kio::Waiter, last: bool) -> Poll<bool> {
		self.state.poll_held_changed(waiter, last)
	}

	/// `Ready(Ok)` while nobody reads the track, `Ready(Err)` once it closed, and
	/// otherwise park `waiter` for the last reader leaving. Only `Pending` registers,
	/// as with [`Self::poll_wanted`].
	pub(super) fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<std::result::Result<(), kio::Closed>> {
		self.state.poll_wanted_changed(waiter, true).map_ok(drop)
	}
}

impl super::WeakEntry for TrackWeak {
	fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	fn same_channel(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// A cloneable, watch-only handle to a track's subscriber demand.
///
/// Obtained from [`Producer::demand`], [`Request::demand`], or [`Requests::demand`].
/// A publisher uses it to learn which group anyone subscribed, querying, or fetching
/// wants (on-demand capture / encoding) without being able to publish frames or close the
/// track. A bare [`Consumer`] is not demand. A group a subscription or fetch handed out
/// keeps its track wanted until a reader reads its end, and a wanted track makes its
/// broadcast wanted ([`broadcast::Demand`]). It's a weak handle, so it neither keeps
/// the track alive nor pins its cached groups; once the owning [`Producer`]
/// goes away, [`poll_wanted_changed`](Self::poll_wanted_changed) reports the track's
/// closure. Each clone watches on its own, so its first
/// [`poll_wanted_changed`](Self::poll_wanted_changed) reports the current value.
pub struct Demand {
	name: Arc<str>,
	state: kio::ProducerPassive<TrackState>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self::new(self.name.clone(), self.state.clone())
	}
}

impl Demand {
	fn new(name: Arc<str>, state: kio::ProducerPassive<TrackState>) -> Self {
		Self {
			name,
			state,
			prev: None,
		}
	}

	/// The track name this handle is bound to.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// Whether anyone consumes the open track: a subscription, query, fetch, or a group one
	/// of them handed out and a reader has not finished.
	pub fn wanted(&self) -> bool {
		self.is_wanted()
	}

	/// [`wanted`](Self::wanted) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change. Errors once the track is closed
	/// or aborted.
	///
	/// So `while demand.wanted_changed().await? {}` runs while anyone wants the track, and
	/// `while !demand.wanted_changed().await? {}` waits for someone to. End a track nobody
	/// wants by dropping its [`Producer`]: a reader that joined since is served by the next
	/// request for it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		let active = match self.poll_state(waiter) {
			DemandState::Closed => return Poll::Ready(Err(self.abort_reason())),
			DemandState::Active => true,
			DemandState::Idle => false,
		};
		if self.prev == Some(active) {
			return Poll::Pending;
		}
		self.prev = Some(active);
		Poll::Ready(Ok(active))
	}

	/// Ready while a consumer asks for a new group: the first group of a track with none
	/// written, or a live join or [`Subscriber::refresh`] judged by [`Info::refresh`], once
	/// its interval has passed. The next group appended answers it, so a publisher waits
	/// here, opens a group (a keyframe or a snapshot), and waits again. Errors once the track
	/// is closed or aborted.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_refresh(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		match self.poll_state(waiter) {
			DemandState::Closed => return Poll::Ready(Err(self.abort_reason())),
			DemandState::Idle => return Poll::Pending,
			DemandState::Active => {}
		}
		match self.poll_asked(waiter) {
			Some(_) => Poll::Ready(Ok(())),
			None => Poll::Pending,
		}
	}

	/// The group start consumers ask for when it is past every key written, whether or not
	/// anyone consumes now.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn asked(&self) -> Option<u64> {
		self.check_asked(None)
	}

	/// [`Self::asked`], arming `waiter` for a change otherwise, including a deferred refresh
	/// coming due.
	pub(crate) fn poll_asked(&self, waiter: &kio::Waiter) -> Option<u64> {
		self.check_asked(Some(waiter))
	}

	fn check_asked(&self, waiter: Option<&kio::Waiter>) -> Option<u64> {
		let state = self.state.read();
		let now = state.cache.pool().now_wall();
		let cache = state.cache.clone();
		let subscriptions = state.subscriptions.clone();
		drop(state);
		let mut subs = subscriptions.lock();
		if subs.asking(now) {
			let wanted = subs.wanted(now);
			let mut wakes = subs.sent(now);
			drop(subs);
			wakes.wake();
			return Some(wanted);
		}
		let waiter = waiter?;
		subs.watch(waiter);
		let deferred = subs.deferred(now);
		drop(subs);
		if let Some(at) = deferred {
			cache.watch_wall(at, waiter);
		}
		None
	}

	/// The lowest group start consumers want, `None` while nobody consumes: past every key
	/// written while they ask for a new group.
	#[cfg(test)]
	pub(crate) fn wanted_start(&self) -> Option<u64> {
		if !self.is_wanted() {
			return None;
		}
		let now = self.state.read().cache.pool().now_wall();
		Some(self.state.read().subscriptions.clone().lock().wanted(now))
	}

	/// Resolves once the track's outcome is final; see [`Producer::poll_closed`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		TrackState::settle(
			self.state
				.consume_passive()
				.poll(waiter, |state| state.poll_outcome(waiter)),
		)
	}

	/// The publisher's tie-break priority, as set in [`Info::priority`].
	pub(super) fn priority(&self) -> i8 {
		// Always Some once the track exists; a closed one reads its last value.
		self.state
			.read()
			.info
			.as_ref()
			.map_or(DEFAULT_PRIORITY, |info| info.priority)
	}

	/// Whether the track is open and anyone consumes it right now, without waiting.
	pub(super) fn is_wanted(&self) -> bool {
		!self.state.is_closed() && self.state.wanted()
	}

	/// Whether the track is gone, without waiting.
	pub(super) fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	/// Read the current demand and arm `waiter` for the next transition.
	///
	/// Level-triggered: it answers what the demand is *now* and wakes on whichever way it
	/// can move next, so a poll-driven caller watching several tracks at once doesn't have
	/// to track which edge it's waiting for.
	pub(super) fn poll_state(&self, waiter: &kio::Waiter) -> DemandState {
		loop {
			match self.state.poll_wanted_changed(waiter, false) {
				Poll::Ready(Err(_)) => return DemandState::Closed,
				// Not wanted, and armed for it becoming wanted.
				Poll::Pending => return DemandState::Idle,
				// Wanted, so arm for the reverse.
				Poll::Ready(Ok(_)) => match self.state.poll_wanted_changed(waiter, true) {
					Poll::Ready(Err(_)) => return DemandState::Closed,
					Poll::Pending => return DemandState::Active,
					// Went idle between the two reads, so neither poll armed anything.
					// Start over rather than returning a state with no waker behind it.
					Poll::Ready(Ok(_)) => continue,
				},
			}
		}
	}

	/// [`Self::poll_state`] counting only the subscriptions `audience`'s connection holds, or
	/// every consumer without one.
	pub(super) fn poll_state_in(&self, audience: Option<Audience>, waiter: &kio::Waiter) -> DemandState {
		let state = self.poll_state(waiter);
		match (state, audience) {
			// A connection's subscription is a consumer, so an idle track has none of them.
			(DemandState::Active, Some(audience)) => {
				let subscriptions = self.state.read().subscriptions.clone();
				match subscriptions.lock().poll_seated(audience, waiter) {
					true => DemandState::Active,
					false => DemandState::Idle,
				}
			}
			_ => state,
		}
	}

	/// The recorded abort reason, or [`Error::Dropped`] if the track closed without one.
	fn abort_reason(&self) -> Error {
		self.state.read().outcome.aborted().cloned().unwrap_or(Error::Dropped)
	}
}

#[cfg(all(test, feature = "async"))]
impl Demand {
	/// Wait until [`Self::wanted`] satisfies `f`, returning it. Errors once the track closes.
	pub(crate) async fn until(&mut self, f: impl Fn(bool) -> bool) -> Result<bool> {
		kio::wait(|waiter| {
			loop {
				match self.poll_wanted_changed(waiter) {
					Poll::Ready(Ok(wanted)) if f(wanted) => return Poll::Ready(Ok(wanted)),
					Poll::Ready(Ok(_)) => continue,
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => return Poll::Pending,
				}
			}
		})
		.await
	}
}

/// What [`Demand::poll_state`] found.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum DemandState {
	/// At least one subscriber.
	Active,
	/// No subscribers, but the track is still open.
	Idle,
	/// The track is gone; it will never be demanded again.
	Closed,
}

/// A watch-only handle to a track's live arrivals.
// Legacy fetch batches share one ledger read per poll.
pub(crate) struct Arrivals {
	state: kio::ConsumerPassive<TrackState>,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl Arrivals {
	/// Whether both handles watch the same track.
	// A fetch batch may share only one track's arrival ledger.
	pub(crate) fn same_channel(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Read the ledger and wake its owner when arrivals or terminal bounds change.
	// One owner watch opens batch deadlines without waking each held fetch.
	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> ArrivalRead<'_> {
		let _ = self.state.poll(waiter, |_| Poll::<()>::Pending);
		let state = self.state.read();
		let grace = state.arrival_grace();
		ArrivalRead { state, grace }
	}
}

/// A locked arrival ledger, so a batch never copies or re-locks its runs per fetch.
pub(crate) struct ArrivalRead<'a> {
	state: kio::Ref<'a, TrackState>,
	grace: Duration,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl ArrivalRead<'_> {
	/// Whether the live feed can no longer deliver any missing group.
	// The batch checks closure without re-locking the track.
	pub(crate) fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	/// Gaps that can expire held fetches, including the gap before the first arrival.
	// Only the session's held-fetch deadline index needs all live gaps.
	pub(crate) fn folds(&self) -> impl Iterator<Item = (ops::Range<u64>, crate::clock::Instant)> + '_ {
		self.state.arrivals.folds(self.grace)
	}

	/// Judge one live group and register only for its own arrival or terminal bound: the
	/// group, the error it was given up with, or `None` once it is never coming.
	// Legacy wires lack FETCH, so held requests need the live-feed verdict.
	pub(crate) fn poll_group(
		&self,
		key: u64,
		now: crate::clock::Instant,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		match self.state.poll_arrival(key, now, self.grace, waiter) {
			Poll::Pending if self.state.is_closed() => Poll::Ready(Ok(None)),
			res => res,
		}
	}

	/// The groups of `groups` [`Self::poll_group`] gives up on, judged by run, so a span a
	/// peer made wide costs what the cache and ledger hold rather than its width.
	// Legacy wires lack FETCH, so a held fill settles what the feed gave up in bulk.
	pub(crate) fn given_up(&self, groups: ops::Range<u64>, now: crate::clock::Instant) -> RangeSet<u64> {
		let state = &*self.state;
		let mut gone = RangeSet::new();
		let mut give_up = |groups: ops::Range<u64>| {
			if !groups.is_empty() {
				gone.insert(groups);
			}
		};
		let closed = self.state.is_closed();
		let start = state.start.key().unwrap_or(0);
		let fin = state.final_key().unwrap_or(u64::MAX);
		for hole in miss::holes(state, groups) {
			if closed {
				give_up(hole);
				continue;
			}
			give_up(hole.start..hole.end.min(start));
			give_up(hole.start.max(fin)..hole.end);
			for (dropped, _) in state.drops.overlapping(&hole) {
				give_up(dropped.start.max(hole.start)..dropped.end.min(hole.end));
			}
			// Every group of a gap folds at once: its grace runs from the run above it.
			let folded = |gap: u64| state.arrivals.folds_at(gap, self.grace).is_some_and(|at| at <= now);
			let mut from = hole.start;
			for arrived in state.arrivals.accounted(hole.clone()) {
				if from < arrived.start && folded(from) {
					give_up(from..arrived.start);
				}
				from = arrived.end;
				give_up(arrived);
			}
			if from < hole.end && folded(from) {
				give_up(from..hole.end);
			}
		}
		gone
	}
}

/// A lazy handle to a single track within a broadcast.
///
/// Obtained from [`broadcast::Consumer::track`]. Holding it sends nothing and is not
/// [`Demand`]: the track is requested, and counts as demanded, only while an
/// [`info`](Self::info), [`subscribe`](Self::subscribe) (a live, ongoing stream of
/// groups), or [`fetch_group`](Self::fetch_group) (one group) made from it is held. The
/// same handle can be used any number of times, and clones are cheap.
#[derive(Clone)]
pub struct Consumer {
	name: Arc<str>,
	// Whether a broadcast lookup resolves the metadata copy rather than the payload one.
	meta: bool,
	// The broadcast this track belongs to, so a catalog track can name the path its
	// relative references resolve against. Rebound by `broadcast::Consumer::track` to
	// that handle's view, which may name the broadcast differently than its producer did.
	broadcast: Arc<broadcast::Info>,
	source: Source,
	// Egress stats scope, set by a tagged [`broadcast::Consumer`] via
	// [`Self::with_stats`]. Empty (no-op) for an untagged track.
	stats: stats::Scope,
	// Last position this handle yielded through `largest`.
	largest: Option<Position>,
}

/// Where a [`Consumer`] finds its track. Neither joins the track's consumer count, which
/// is its demand: only the requests made from the handle do.
#[derive(Clone)]
enum Source {
	/// One track instance, from its producer or request.
	Track(kio::ConsumerPassive<TrackState>),
	/// Whatever the broadcast serves under the name when a request is made, asking for
	/// the track only then. Once the broadcast has ended, the track it served when the
	/// handle was made, if any: a handle already handed out keeps reading it. Boxed so the
	/// handle stays small.
	Broadcast(Box<broadcast::Consumer>, Option<kio::ConsumerPassive<TrackState>>),
}

impl SkipLookup for kio::Consumer<TrackState> {
	fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
		let state = self.read();
		f(&|key| state.skip_end(key));
	}
}

impl Consumer {
	/// Look up declared skips on this track (or its serving route) under a single read lock.
	pub(super) fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
		if let Some(serving) = self.serving() {
			serving.with_skips(f);
			return;
		}
		let _ = self.with_state(|state| {
			let state = state?.read();
			f(&|key| state.skip_end(key));
			Some(())
		});
	}
}

impl Consumer {
	/// Pin the groups in `groups` this track caches now, so pressure eviction passes over them
	/// until the returned pin drops or the track ends.
	///
	/// For a consumer in this process that still needs cached groups it has read past, such as
	/// a segmenter whose playlist lists a segment, or a recorder that has yet to write a group
	/// out. Groups cached later, even within `groups`, are not pinned, and idle expiry still
	/// reclaims a pinned group nobody touches for the cache's idle window, as it would unpinned:
	/// a stalled pin keeps only what idle expiry spares anyway, such as a live track's latest
	/// group, which still spends the pin budget.
	/// The pin protects only this process's cache: on a relay, the copy serving the track
	/// when it was taken.
	///
	/// `None` when the pool's pin budget ([`cache::Config::with_pins`]) cannot fit the groups
	/// no pin holds yet, or the track has ended: nothing is pinned then.
	pub fn pin(&self, groups: impl RangeBounds<u64>) -> Option<cache::Pin> {
		let bounds = (groups.start_bound().cloned(), groups.end_bound().cloned());
		// A relay's front caches nothing itself: pin the copy that serves it now.
		if let Some(serving) = self.serving() {
			return serving.pin(bounds);
		}
		let account = self.with_state(|state| Some(state?.read().cache.clone()))?;
		let state = account.track()?;
		let id = TrackState::modify(&state).ok()?.pin(bounds)?;
		Some(cache::Pin::new(account, id))
	}

	/// Whether these handles resolve to the same cached track, without subscribing.
	pub(super) fn same_channel(&self, other: &Self) -> bool {
		self.with_state(|left| {
			other.with_state(|right| left.zip(right).is_some_and(|(left, right)| left.is_clone(right)))
		})
	}

	/// An already declared end, without resolving a pending subscription or registering a wake.
	pub(super) fn declared_end(&self) -> Option<Position> {
		self.with_state(|state| state?.read().declared())
	}

	/// The first frame at or past `from` of group `key` this copy lacks and still waits for, or
	/// `None` once it owes nothing of the group from there: it gave the group up (skipped,
	/// dropped, superseded, or cut), holds it whole, started past it or is fed no subscription
	/// covering it with no fetch waiting on it, or let go of it after it arrived. A copy whose
	/// track ended still owes the rest of a group it holds part of, or fetches. A front's
	/// logical track answers for its serving copy. What a standby compares another route's
	/// reports with.
	pub(super) fn owed_from(&self, key: u64, from: u64) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.owed_from(key, from);
		}
		self.with_state(|state| state?.read().owed_from(key, from))
	}

	/// The newest group this copy holds and how many of its frames it committed, or `None`
	/// while that group has none: whether it moved, for a standby telling a quiet track from a
	/// stalled one. A group opened without a frame is no progress, so a route delivering only
	/// group headers stays stalled.
	pub(super) fn progress(&self) -> Option<(u64, usize)> {
		if let Some(serving) = self.serving() {
			return serving.progress();
		}
		self.with_state(|state| {
			let state = state?.read();
			let key = state.latest_group?;
			let committed = state.cached_handle(key).map_or(0, |group| group.committed());
			(committed != 0).then_some((key, committed))
		})
	}

	fn new(name: Arc<str>, state: kio::ConsumerPassive<TrackState>) -> Self {
		let (broadcast, meta) = {
			let state = state.read();
			(state.broadcast.clone(), state.meta)
		};
		Self {
			name,
			meta,
			broadcast,
			source: Source::Track(state),
			stats: stats::Scope::default(),
			largest: None,
		}
	}

	/// A handle resolving `key` through `broadcast` on each request. Called by
	/// [`broadcast::Consumer::track`] with that handle's view of the broadcast, and the
	/// track it serves under the key now, if any.
	pub(super) fn lookup(
		key: Key,
		info: Arc<broadcast::Info>,
		broadcast: broadcast::Consumer,
		current: Option<kio::ConsumerPassive<TrackState>>,
	) -> Self {
		Self {
			name: key.name,
			meta: key.meta,
			broadcast: info,
			source: Source::Broadcast(Box::new(broadcast), current),
			stats: stats::Scope::default(),
			largest: None,
		}
	}

	/// The track a request made now reads, joined to its consumer count. A broadcast
	/// that cannot serve the name answers with a track closed with its error.
	fn resolve(&self, subscription: Option<&Subscription>) -> (kio::Consumer<TrackState>, Option<Preferences>) {
		let state = match &self.source {
			Source::Track(state) => state.clone(),
			Source::Broadcast(broadcast, current) => match broadcast.resolve_track(&self.key(), subscription) {
				Ok(resolved) => return resolved,
				Err(Error::Stream(StreamError::Unroutable)) if let Some(current) = current => current.clone(),
				Err(err) => {
					let request = Request::new(self.broadcast.clone(), self.key());
					let state = request.peek();
					request.reject(err);
					state
				}
			},
		};
		let preferences = subscription.map(|value| Preferences::register(state.read(), value.clone()));
		(state.consume(), preferences)
	}

	/// Run `f` on the track instance this handle reads now, without joining its consumer
	/// count: `None` when an open broadcast serves nothing under the name now.
	fn with_state<R>(&self, f: impl FnOnce(Option<&kio::ConsumerPassive<TrackState>>) -> R) -> R {
		match &self.source {
			Source::Track(state) => f(Some(state)),
			Source::Broadcast(broadcast, current) => f(broadcast.peek_track(&self.key(), current.as_ref()).as_ref()),
		}
	}

	/// What a broadcast holds this track under.
	fn key(&self) -> Key {
		Key {
			name: self.name.clone(),
			meta: self.meta,
		}
	}

	/// Attach an egress stats scope, inherited by the subscriptions, fetches, and
	/// groups derived from this handle. Called by a tagged [`broadcast::Consumer`].
	pub(crate) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// This handle with its stats scope cleared, so the subscriptions, fetches, and groups
	/// derived from it count toward no stats session: for reads a consumer makes for itself
	/// rather than on behalf of whoever its origin is metered for.
	pub fn unmetered(mut self) -> Self {
		self.stats = stats::Scope::default();
		self
	}

	/// The track name this handle is bound to.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	/// Its [`path`](broadcast::Info::path) is what a catalog's relative `broadcast`
	/// references resolve against.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// Open a live subscription.
	///
	/// Registers the subscription on the track and returns a [`kio::Pending`] that resolves to the
	/// [`Subscriber`] once the track info is available, or the track's abort error (or
	/// [`Error::Dropped`]) if it is already closed.
	///
	/// Reads only the groups the subscription's ranges cover. A group reached only through
	/// live joins is skipped once the widest of their `max` convicts it, so the default
	/// [`Start::LATEST`] delivers only the latest group; a history range delivers every group
	/// it covers.
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> kio::Pending<Subscribing> {
		let (state, subscription) = self.resolve(Some(&subscription.into().unwrap_or_default()));
		let subscription = subscription.expect("a subscription was requested");
		// A read naming every group it reads, as a lite-07 peer's fetch, counts as the fetch a
		// FETCH would, as it is requested, rather than as a subscription or viewer.
		if subscription.read().fetches() {
			self.stats.fetch();
		}

		kio::Pending::new(Subscribing {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state,
			subscription,
			audience: self.stats.audience(),
			stats: self.stats.clone(),
			admits: None,
		})
	}

	/// Poll for the first group the live feed serves, once the serving session has
	/// resolved it: `Some` for a declared start, `None` for none (the live edge, or a
	/// source that never declares one). Parks while a lite-06+ session still owes its
	/// SUBSCRIBE_START (see [`Producer::request_start`]); a closed track is ready with
	/// whatever it last declared, since nothing will resolve it anymore.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_state_start(state: &kio::Consumer<TrackState>, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let res = state.poll(waiter, |state| match state.start {
			FeedStart::Pending(_) if state.outcome.aborted().is_none() => Poll::Pending,
			start => Poll::Ready(start.key()),
		});
		match ready!(res) {
			Ok(start) => Poll::Ready(start),
			Err(state) => Poll::Ready(state.start.key()),
		}
	}

	/// The narrowest budget an upstream subscription feeding this copy asked (see
	/// [`Producer::judge_under`]), `None` while none asked one.
	pub(crate) fn judged_under(&self) -> Option<Duration> {
		self.with_state(|state| state?.read().judging)
	}

	/// The upstream publisher's Largest Object, independently of which groups are cached.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reported_object(&self) -> Option<(u64, u64)> {
		if let Some(serving) = self.serving() {
			return serving.reported_object();
		}
		self.with_state(|state| state?.read().object_edge())
	}

	/// The source's reported Largest in frame ordinals, independent of cached writes.
	#[cfg(feature = "async")]
	pub(crate) fn reported_frame(&self) -> Option<Position> {
		if let Some(serving) = self.serving() {
			return serving.reported_frame();
		}
		self.with_state(|state| state?.read().cache.reported_largest())
	}

	/// Whether the serving copy received this track directly over moq-transport.
	#[cfg(feature = "async")]
	pub(crate) fn is_moq_transport_upstream(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_moq_transport_upstream();
		}
		self.with_state(|state| state.is_some_and(|state| state.read().moq_transport_upstream))
	}

	/// The newest group, when it is already cached: resolved synchronously, without
	/// counting as a fetch or a delivery. The IETF publisher snapshots its frame count to
	/// resolve Largest Object; a group that is not immediately available reads as no edge.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn peek_latest(&self) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_latest();
		}
		let key = self.with_state(|state| state?.read().max_key)?;
		self.peek_group(key)
	}

	/// The nearest cached group below `key`, under the same terms as
	/// [`Self::peek_group`]. Walks the cache's own order, so gaps in the group numbering
	/// are crossed and aborted (evicted) entries are skipped.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn peek_before(&self, key: u64) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_before(key);
		}
		self.with_state(|state| {
			state?
				.read()
				.lookup
				.range(..key)
				.rev()
				.find(|(_, slot)| slot.serves_end())
				.map(|(_, slot)| slot.serving().consume())
		})
	}

	/// A cached group by key, under the same terms as [`Self::peek_latest`]. Unlike a
	/// fetch, a peek does not refresh the group's cache standing, so it never keeps a
	/// group alive over one a subscriber actually read; an aborted (evicted) group, or a
	/// copy cut short at the back, is a miss.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_group(key);
		}
		self.with_state(|state| {
			let state = state?.read();
			let slot = state.lookup.get(&key).filter(|slot| slot.serves_end())?;
			Some(slot.serving().consume())
		})
	}

	/// The live arrivals of the track this handle reads now, without joining its demand.
	// This batch view avoids per-fetch ledger copies and locks in the session.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn arrivals(&self) -> Option<Arrivals> {
		self.with_state(|state| state.map(|state| Arrivals { state: state.clone() }))
	}

	/// Poll for a cached group, a terminal disposition, or a gap outliving its grace: the
	/// group, the error a dropped or cut group was given up with, or `None` once it is gone.
	/// A front's logical track answers from the copy serving it, which holds its groups.
	pub(crate) fn poll_group(&self, key: u64, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		if let Some(serving) = self.serving() {
			return serving.poll_group(key, waiter);
		}
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Ready(Ok(None));
			};
			let res = state.poll(waiter, |state| {
				let grace = state.arrival_grace();
				let now = state.cache.pool().now_wall();
				let res = state.poll_arrival(key, now, grace, waiter);
				if res.is_pending() {
					let Some(at) = state.arrivals.folds_at(key, grace) else {
						// No later arrival yet: only this wait uses the track's change channel.
						return Poll::Pending;
					};
					state.cache.watch_wall(at, waiter);
				}
				// A known gap waits on its own arrival and deadline, not unrelated writes.
				Poll::Ready(res)
			});
			let res = match res {
				Poll::Ready(Ok(res)) => res,
				Poll::Ready(Err(_)) => Poll::Ready(Ok(None)),
				Poll::Pending => Poll::Pending,
			};
			if res.is_pending() && state.poll_closed(waiter).is_ready() {
				// A cached arrival may have raced closure after the first lookup.
				let state = state.read();
				return Poll::Ready(match state.landing(key) {
					Poll::Ready(Some(group)) => Ok(Some(group)),
					_ => state.given_up(key).map_or(Ok(None), Err),
				});
			}
			res
		})
	}

	/// Lend `head` to group `key` of this copy: to the copies it caches now, or else to the
	/// first that arrives, which then holds it whole if it arrives partway through. Of two
	/// loans for one group the longer stands; see [`group::Handle::adopt_head`].
	pub(super) fn lend_head(&self, key: u64, head: Arc<group::Head>) {
		let copies = self.with_state(|state| state.map_or_else(Vec::new, |state| state.read().lend(key, &head)));
		if copies.is_empty() {
			return;
		}
		for group in copies {
			group.adopt_head(&head);
		}
		self.with_state(|state| {
			if let Some(state) = state {
				state.read().settle_loan(key);
			}
		});
	}

	/// Lend `head` to the cached copies of group `key`; see
	/// [`group::Handle::adopt_head`].
	pub(super) fn adopt_head(&self, key: u64, head: &group::Head) {
		let copies: Vec<group::Handle> = self.with_state(|state| {
			let Some(state) = state else {
				return Vec::new();
			};
			let state = state.read();
			state
				.lookup
				.get(&key)
				.map_or_else(Vec::new, |slot| slot.copies().cloned().collect())
		});
		// With the track lock released (lock order is track then group): adopting settles
		// the group's cache debt.
		for group in copies {
			group.adopt_head(head);
		}
	}

	/// Poll for group `key` falling a full `budget`, clamped to this track's max age,
	/// behind its live edge, as a reader would judge it, whether the track holds it or not;
	/// see `TrackState::drifted`, resolving to the budget the verdict is named by (see
	/// `TrackState::stale_name`). Parks in this track's expiry index, so only a change that
	/// can make the group stale, or land it here, wakes it. Pending for good once the track closes.
	///
	/// Judged within `within`, a reader's groups and its exclusive cap (see
	/// [`Servable::within`]), else every group, searched through `live`, which the caller keeps
	/// across polls.
	pub(super) fn poll_stale(
		&self,
		key: u64,
		budget: Duration,
		within: Option<(Option<Cover>, Option<u64>)>,
		live: &Arc<Live>,
		waiter: &kio::Waiter,
	) -> Poll<Duration> {
		let servable = Servable::within(within, live);
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			let state = state.read();
			let clamped = clamp_max_delay(budget, state.max_age_bound());
			state.cache.wakes().watch_held(key, waiter);
			match state.poll_drifted(key, &servable, clamped, None, waiter) {
				true => Poll::Ready(state.stale_name(budget)),
				false => Poll::Pending,
			}
		})
	}

	/// How many groups arrived here so far; see [`Self::poll_arrived`].
	pub(super) fn arrived(&self) -> usize {
		self.with_state(|state| state.map_or(0, |state| state.read().next_arrival))
	}

	/// Ready once more than `seen` groups arrived here. A received copy still takes the groups
	/// in flight below an end its readers stopped waiting at. Pending for good once the track closes.
	pub(super) fn poll_arrived(&self, seen: usize, waiter: &kio::Waiter) -> Poll<()> {
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			match state.poll(waiter, |state| match state.next_arrival > seen {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(Ok(())) => Poll::Ready(()),
				_ => Poll::Pending,
			}
		})
	}

	/// Whether a group in `groups` may still land here; see `TrackState::may_land`. Never
	/// once no producer is left to write one. Parks `waiter` until its gap folds.
	pub(super) fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		if let Some(serving) = self.serving() {
			return serving.may_land(groups, floor, grace, delivered, waiter);
		}
		self.with_state(|state| {
			state.is_some_and(|state| {
				!state.is_closed() && state.read().may_land(groups, floor, grace, delivered, waiter)
			})
		})
	}

	/// Whether this copy's wire names every start; see [`Producer::proven`].
	pub(super) fn is_proven(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_proven();
		}
		self.with_state(|state| state.is_some_and(|state| state.read().proven))
	}

	/// The wall clock this track's cache judges ages by.
	pub(super) fn now(&self) -> crate::clock::Instant {
		if let Some(serving) = self.serving() {
			return serving.now();
		}
		self.with_state(|state| match state {
			Some(state) => state.read().cache.pool().now_wall(),
			None => super::clock::wall(),
		})
	}

	/// Poll for this track's wall clock reaching `at`; see [`Self::now`].
	pub(super) fn poll_wall(&self, at: crate::clock::Instant, waiter: &kio::Waiter) -> Poll<()> {
		if let Some(serving) = self.serving() {
			return serving.poll_wall(at, waiter);
		}
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Ready(());
			};
			let state = state.read();
			if state.cache.pool().now_wall() >= at {
				return Poll::Ready(());
			}
			state.cache.watch_wall(at, waiter);
			Poll::Pending
		})
	}

	/// The group a front's parked copy would serve for `key` from `frame_start`, when it
	/// is whole: finished from frame 0 on a copy still open. Anything less (open, headless,
	/// aborted, or on a failed copy) needs the route. The fetch joins the copy's demand, so
	/// a copy kept busy only by fetches stays cached at its session.
	fn parked_whole(&self, key: u64, frame_start: u64) -> Option<(kio::Consumer<TrackState>, group::Consumer)> {
		let copy = self.with_state(|state| state?.read().routes.as_ref()?.parked())?;
		copy.with_state(|state| {
			let state = state?;
			let opened = state.read().cache.pool().now_wall();
			let due = state.read().expiring(key, opened);
			TrackState::expire(due, key, opened);
			let group = {
				let track = state.read();
				let group = track.covering_group(key, frame_start)?;
				let whole = !track.is_closed()
					&& track.outcome.aborted().is_none()
					&& group.live_first_frame() == Some(0)
					&& group.is_finished();
				if !whole {
					return None;
				}
				let consumer = group.try_consume()?;
				group.cache_refresh();
				consumer
			};
			Some((state.consume(), group))
		})
	}

	/// The serving route's copy, for a front's logical track; see [`super::resume`].
	fn serving(&self) -> Option<Consumer> {
		self.routes()?.serving()
	}

	/// Whether `subscription` reads only history the track this handle reads already
	/// reached; see [`TrackState::reached`].
	pub(super) fn reached(&self, subscription: &Subscription) -> bool {
		if let Some(serving) = self.serving() {
			return serving.reached(subscription);
		}
		self.with_state(|state| state.is_some_and(|state| state.read().reached(subscription)))
	}

	/// Ask the identity this handle reads for a new group; see [`Subscriber::ask`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn ask(&self, ask: Ask) {
		if let Some(serving) = self.serving() {
			return serving.ask(ask);
		}
		self.with_state(|state| {
			if let Some(state) = state {
				TrackState::ask(state.read(), ask);
			}
		});
	}

	/// Request a new group from the identity this handle reads; see [`Subscriber::refresh`].
	fn request(&self) -> Refreshing {
		self.with_state(|state| match state {
			Some(state) if state.read().routes.is_some() => Refreshing::front(state),
			Some(state) => TrackState::request(state),
			None => Refreshing::done(),
		})
	}

	/// Whether the cache is fed live, so the newest object it holds is the track's largest.
	/// Fetch-only, closed, and parked copies are not, even once they learn the end.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn is_live(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_live();
		}
		// A front's track with no copy spliced is not fed at all.
		self.with_state(|state| {
			state.is_some_and(|state| {
				let state = state.read();
				state.routes.is_none() && state.minted() && !state.outcome.is_released() && state.feed.is_live()
			})
		})
	}

	/// Fetching a single past group, without holding a live subscription.
	///
	/// Returns a [`kio::Pending`] that resolves to the [`group::Consumer`]:
	/// immediately if the group is cached, otherwise once a [`Requests`] serves
	/// the request (a wire FETCH for a relay). `options` accepts `None`, a [`group::Fetch`],
	/// or `group::Fetch::default()`.
	///
	/// The returned future resolves to `Error::Stream(StreamError::NotFound)` when the group can never be served
	/// (past the final key, or no [`Requests`] on the track), the handler's
	/// rejection (a relay's upstream miss is [`StreamError::NotFound`](StreamError::NotFound)),
	/// or the track's abort error if it's already closed. A miss queues a one-group [`FillGroups`],
	/// which concurrent fetches of the same key from the same frame join. A key past the live
	/// edge of a track fed over lite-07 waits for the group, as a subscription would; the
	/// track's own publisher asks its [`Requests`] for it at once.
	pub fn fetch_group(&self, key: u64, options: impl Into<Option<group::Fetch>>) -> kio::Pending<Fetching> {
		self.fetching(
			key,
			FetchOptions {
				options: options.into().unwrap_or_default(),
				end: None,
			},
		)
	}

	/// Fill a wire request, widening a cold or compressed group to a reusable prefix. It asks
	/// on a reader's behalf, so a key the serving copy gave up for good is answered from
	/// that drop rather than asked upstream again, as the copy's own readers are.
	pub(crate) fn fetch_range(&self, key: u64, mut request: FetchOptions) -> kio::Pending<Fetching> {
		let state = self.resolve(None).0;
		{
			let state = state.read();
			if state.lookup.get(&key).is_none_or(Slot::is_aborted)
				|| state.info.as_ref().is_none_or(|info| info.compressed())
			{
				request.options.frame_start = 0;
			}
			// A compressed stream needs the entire dictionary; an unknown track is conservative
			// until TRACK_INFO has told the relay which representation it will receive.
			if state.info.as_ref().is_none_or(|info| info.compressed()) {
				request.end = None;
			}
		}
		self.fetching(key, request)
	}

	fn fetching(&self, key: u64, request: FetchOptions) -> kio::Pending<Fetching> {
		let FetchOptions {
			options,
			end: frame_end,
		} = request;

		// One fetch per calling context, counted here (coalesced upstream work is
		// still one request served). Independent of `subscriptions` and the viewer
		// refcount.
		self.stats.fetch();

		// Nothing more feeds a whole group, so no route needs to stay up for it: the copy a
		// front parked serves it without reviving the logical track for one read.
		if let Some((state, group)) = self.parked_whole(key, options.frame_start) {
			let fills = state.read().fills.clone();
			return kio::Pending::new(Fetching {
				state,
				fills,
				key,
				frame_start: options.frame_start,
				frame_end,
				priority: options.priority,
				judges_drift: true,
				result: None,
				hit: Some(Box::new(group)),
				stats: self.stats.clone(),
				resume: None,
			});
		}

		let state = self.resolve(None).0;
		let resume = state.read().routes.clone();

		// A front's logical track caches nothing: the serving route answers.
		if let Some(resume) = resume {
			return kio::Pending::new(Fetching {
				state: state.clone(),
				fills: state.read().fills.clone(),
				key,
				frame_start: options.frame_start,
				frame_end,
				priority: options.priority,
				judges_drift: true,
				result: None,
				hit: None,
				stats: self.stats.clone(),
				resume: Some(Box::new(resume.fetch_group(
					key,
					FetchOptions {
						options,
						end: frame_end,
					},
					state.clone(),
				))),
			});
		}

		let opened = state.read().cache.pool().now_wall();
		kio::Pending::new(Fetching::cached_or_queued(
			state,
			key,
			FetchOptions {
				options,
				end: frame_end,
			},
			self.stats.clone(),
			opened,
		))
	}

	/// The exclusive end of the run at `key` that no group will fill: one declared skipped,
	/// or with `dropped`, also one given up for good. See [`Subscriber::next_in_range`].
	pub(super) fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		if let Some(routes) = self.routes() {
			// A front's logical track also knows the skips of the copies it served before.
			let serving = routes.serving().and_then(|serving| serving.hole_end(key, dropped));
			return serving.max(routes.skips().hole_end(key));
		}
		self.with_state(|state| state?.read().hole_end(key, dropped))
	}

	/// The front's routes, on a logical track.
	fn routes(&self) -> Option<super::resume::Consumer> {
		self.with_state(|state| state?.read().routes.clone())
	}

	/// Every run the publisher declared skipped, on a front's logical track those of the copies
	/// it served before too: a cost in the runs, not their length.
	pub(super) fn skips(&self) -> RangeSet<u64> {
		if let Some(routes) = self.routes() {
			let mut skips = routes.serving().map(|serving| serving.skips()).unwrap_or_default();
			skips.extend(
				routes
					.skips()
					.skipped_in(0..u64::MAX, &kio::Waiter::noop())
					.iter()
					.cloned(),
			);
			return skips;
		}
		self.with_state(|state| Some(state?.read().skipped_in(0..u64::MAX)))
			.unwrap_or_default()
	}

	/// The runs below `below` declared skipped that changed since `seen` (every one from
	/// [`SkipsSeen::default`]), moving `seen` to now, without subscribing. Parks `waiter` until
	/// that may change. A front's logical track answers from the skips it kept and the copy it
	/// answers with, and wakes `waiter` when that copy changes.
	pub(super) fn skips_since(&self, seen: &mut SkipsSeen, below: u64, waiter: &kio::Waiter) -> RangeSet<u64> {
		if let Some(routes) = self.routes() {
			routes.register(waiter);
			let mut found = routes.skips().since(&mut seen.revision, false, &(0..below), waiter);
			if let (generation, Some(serving), _) = routes.answering() {
				let mut read = match seen.serving.take() {
					Some((read_at, read)) if read_at == generation => read,
					_ => Box::default(),
				};
				found.extend(serving.skips_since(&mut read, below, waiter).iter().cloned());
				seen.serving = Some((generation, read));
			}
			return found;
		}
		self.with_state(|state| {
			// Read once under the lock: a closed channel still runs this before it says so.
			let mut found = RangeSet::new();
			let _ = state?.poll(waiter, |state| {
				found = (state.drops_changes.since(seen.revision))
					.filter(|run| run.start < below && state.skipped(run.start))
					.map(|run| run.start..run.end.min(below))
					.collect();
				seen.revision = state.drops_changes.revision();
				Poll::<()>::Pending
			});
			Some(found)
		})
		.unwrap_or_default()
	}

	/// The parts of `groups` the publisher declared skipped, never to be produced. Parks
	/// `waiter` until a change here while some of `groups` is not.
	pub(super) fn skipped_in(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		if let Some(routes) = self.routes() {
			let mut skipped = (routes.serving())
				.map(|serving| serving.skipped_in(groups.clone(), waiter))
				.unwrap_or_default();
			skipped.extend(routes.skips().skipped_in(groups, waiter).iter().cloned());
			return skipped;
		}
		self.with_state(|state| {
			let state = state?;
			let mut found = RangeSet::new();
			match state.poll(waiter, |state| skips(state, &groups, &mut found)) {
				Poll::Ready(Err(state)) => Some(state.skipped_in(groups)),
				_ => Some(found),
			}
		})
		.unwrap_or_default()
	}

	/// Where a run of starts up to `end` ends with the span it reaches into; see
	/// [`Subscriber::span_end`].
	pub(crate) fn span_end(&self, end: u64) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.span_end(end);
		}
		self.with_state(|state| state.map(|state| state.read().span_end(end)))
			.unwrap_or(end)
	}

	/// When the latest group cached at `keys` landed; see [`Subscriber::landed`].
	pub(super) fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		if let Some(serving) = self.serving() {
			return serving.landed(keys);
		}
		self.with_state(|state| state.and_then(|state| state.read().landed(keys)))
	}

	/// The first key cached past `key`; see [`TrackState::key_after`].
	pub(super) fn key_after(&self, key: u64) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.key_after(key);
		}
		self.with_state(|state| state.and_then(|state| state.read().key_after(key)))
	}

	/// The keys of `span` the cache holds, lowest first.
	pub(crate) fn cached_groups(&self, span: ops::Range<u64>) -> Vec<u64> {
		if let Some(serving) = self.serving() {
			return serving.cached_groups(span);
		}
		self.with_state(|state| {
			let Some(state) = state else {
				return Vec::new();
			};
			let state = state.read();
			state
				.lookup
				.range(span)
				.filter(|(_, slot)| slot.serves_end())
				.map(|(key, _)| *key)
				.collect()
		})
	}

	/// Resolve the track's [`Info`] without subscribing.
	///
	/// A [`Consumer`] is a lazy handle, so the info may not be known yet: this waits
	/// for the producer to [`Request::accept`] the track (a wire TRACK_INFO round-trip
	/// for a relay), and errors with the track's abort error if it closes first.
	/// [`Subscriber::info`] is the already-resolved counterpart.
	pub fn info(&self) -> kio::Pending<Resolving> {
		kio::Pending::new(Resolving {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state: self.resolve(None).0,
			stats: self.stats.clone(),
		})
	}

	/// The track's largest location, its newest group at the newest frame (0 while empty):
	/// the current one, then each newer one, and `None` once the track ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let mut seen = self.largest;
		let next = self.poll_largest_after(&mut seen, Bounds::default(), waiter);
		self.largest = seen;
		next
	}

	/// Whether `position` is the largest and its group ended there, so no frame follows it. A
	/// front's logical track asks the route serving it.
	pub(super) fn largest_finished(&self, position: Position) -> bool {
		self.with_state(|state| {
			let Some(state) = state else {
				return false;
			};
			let (routes, cache) = {
				let state = state.read();
				(state.routes.clone(), state.cache.clone())
			};
			match routes {
				Some(routes) => routes.largest_finished(position),
				None => cache.largest_finished(position),
			}
		})
	}

	/// Poll for a largest frame within `bounds` newer than `seen`, recording it there. A
	/// front's logical track follows the route serving it. Reads the identity served now
	/// without asking for it, so a broadcast serving nothing under the name ends the stream.
	pub(super) fn poll_largest_after(
		&self,
		seen: &mut Option<Position>,
		bounds: Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Ready(None);
			};
			let (routes, cache) = {
				let state = state.read();
				(state.routes.clone(), state.cache.clone())
			};
			match routes {
				Some(routes) => routes.poll_largest(seen, bounds, waiter),
				None => poll_largest(
					&cache,
					seen,
					bounds,
					waiter,
					|waiter| state.poll(waiter, |state| largest_live(state, waiter)).map(|_| ()),
					|waiter| state.poll(waiter, |state| largest_ended(state, waiter)).map(|_| ()),
				),
			}
		})
	}

	pub(crate) fn latest_key(&self) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.latest_key();
		}
		self.with_state(|state| state?.read().max_key)
	}

	/// See [`TrackState::skipped_below`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn skipped_below(&self, key: u64) -> u64 {
		if let Some(routes) = self.routes() {
			let serving = routes.serving().map_or(0, |serving| serving.skipped_below(key));
			return serving.max(routes.skips().skipped_below(key));
		}
		self.with_state(|state| state.map_or(0, |state| state.read().skipped_below(key)))
	}

	/// The freshness bound this track holds every reader to, `None` when unlimited.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn max_age_bound(&self) -> Option<Duration> {
		if let Some(serving) = self.serving() {
			return serving.max_age_bound();
		}
		self.with_state(|state| state.and_then(|state| state.read().max_age_bound()))
	}

	/// Ready once [`Self::latest_key`] is `Some`: the track holds a group. Stays pending
	/// on a track that closed without one.
	pub(super) fn poll_grouped(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			let routes = state.read().routes.clone();
			if let Some(routes) = routes {
				return routes.poll_grouped(waiter);
			}
			match state.poll(waiter, |state| match state.max_key {
				Some(_) => Poll::Ready(()),
				None => Poll::Pending,
			}) {
				Poll::Ready(Ok(())) => Poll::Ready(()),
				Poll::Ready(Err(closed)) if closed.max_key.is_some() => Poll::Ready(()),
				_ => Poll::Pending,
			}
		})
	}

	/// Where a live join placed at `placed` starts for a reader within `budget`, on the copy
	/// this handle reads; see [`TrackState::join_start`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.join_start(placed, budget);
		}
		self.with_state(|state| state.map_or(placed, |state| state.read().join_start(placed, budget)))
	}

	/// The first group held from `placed` up that `budget` leaves fresh, on the copy this handle
	/// reads; see [`TrackState::fresh_start`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.fresh_start(placed, budget, cap);
		}
		self.with_state(|state| state.map_or(placed, |state| state.read().fresh_start(placed, budget, cap)))
	}

	/// The first group the declared end excludes whole, or `None` while the track is open ended.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn final_key(&self) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.final_key();
		}
		self.with_state(|state| state?.read().final_key())
	}

	/// The frame-precise point a replacement route should resume from: one past the
	/// last frame this copy produced. `None` if it produced nothing.
	///
	/// Survives the track aborting, which is when a route change asks.
	#[cfg(test)]
	pub(crate) fn resume_position(&self) -> Option<Position> {
		self.with_state(|state| state?.read().resume_position())
	}

	/// The error that aborted the track, kept even when the abort came after its declared end
	/// settled and so ended its readers cleanly.
	pub(super) fn aborted(&self) -> Option<Error> {
		self.with_state(|state| state?.read().outcome.aborted().cloned())
	}

	/// Poll for the track closing: no producer is left to write it, so nothing more
	/// will ever arrive. A name the broadcast serves nothing under reads as closed.
	pub(super) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.with_state(|state| state.map_or(Poll::Ready(()), |state| state.poll_closed(waiter)))
	}

	/// Poll for the track reaching a terminal state: `Ok(())` once it is complete
	/// (the final group was produced), `Err` once it closed or aborted before
	/// completing. This tells a track that truly ended from one whose serving route
	/// died mid-stream.
	pub(super) fn poll_complete(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Ready(Err(Error::Dropped));
			};
			match ready!(state.poll(waiter, |state| {
				if state.is_complete() {
					Poll::Ready(())
				} else {
					state.watch_tail(waiter);
					Poll::Pending
				}
			})) {
				Ok(_) => Poll::Ready(Ok(())),
				// Closed before completing. Read through the returned guard: it holds
				// the lock, so re-locking the channel here would deadlock.
				Err(closed) => Poll::Ready(Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped))),
			}
		})
	}
}

/// What a [`Subscribing`] counts in its track's [`Admits`] before it has a cursor.
enum Placeholder {
	/// A reader's, within its local bounds.
	Reader(admits::Counted),
	/// Demand held for readers yet to subscribe.
	StandIn(#[expect(dead_code, reason = "held until it drops")] admits::StandIn),
}

/// The pollable state of a [`Consumer::subscribe`]; awaited via the
/// [`kio::Pending`] wrapper, whose `DerefMut` exposes [`Self::update`].
pub struct Subscribing {
	name: Arc<str>,
	broadcast: Arc<broadcast::Info>,
	state: kio::Consumer<TrackState>,
	subscription: Preferences,
	stats: stats::Scope,
	/// The connection the subscriber serves, if a session's: see [`Self::seat`].
	audience: Option<Audience>,
	/// What this subscription counts before it has a cursor: see [`Self::reading`] and
	/// [`Self::stand_in`]. Boxed: callers keep this in their own states.
	admits: Option<Box<Placeholder>>,
}

impl Subscribing {
	/// Count every group from `floor` below `cap` as admitted for a reader of `front` until
	/// the subscriber's cursor counts what it reads, for a reader that resolves this later:
	/// until then nothing knows which of them it will pick up, and one it would must not read
	/// on past its start. Called again as those local bounds move.
	pub(super) fn reading(&mut self, front: Front, floor: u64, cap: Option<u64>) {
		let admitted = Admitted {
			groups: None,
			floor,
			cap,
		};
		match self.admits.as_deref_mut() {
			Some(Placeholder::Reader(counted)) => counted.set(admitted),
			_ => {
				let cache = self.state.read().cache.clone();
				let counted = admits::Counted::new(cache, admitted, Some(front));
				self.admits = Some(Box::new(Placeholder::Reader(counted)));
			}
		}
	}

	/// Stand in for `front`'s readers, whose demand this subscription holds, admitting every
	/// group while none of them counts on the track: their own reading starts later, and a
	/// group that lands first is still theirs.
	pub(super) fn stand_in(&mut self, front: Front) {
		let cache = self.state.read().cache.clone();
		self.admits = Some(Box::new(Placeholder::StandIn(admits::StandIn::new(cache, front))));
	}

	/// Count the subscriber in `audience`, the connection a logical track's reader serves, so
	/// a copy it reads knows that connection reads it too.
	pub(super) fn seat(&mut self, audience: Option<Audience>) {
		self.audience = audience;
	}

	/// The relay front whose reader this subscription counts for, if one's.
	fn front(&self) -> Option<Front> {
		match self.admits.as_deref()? {
			Placeholder::Reader(counted) => counted.front(),
			Placeholder::StandIn(_) => None,
		}
	}

	/// Lend `head` to group `key` of the subscribed copy; see [`Consumer::lend_head`].
	pub(super) fn lend_head(&self, key: u64, head: Arc<group::Head>) {
		let copies = self.state.read().lend(key, &head);
		if copies.is_empty() {
			return;
		}
		for group in copies {
			group.adopt_head(&head);
		}
		self.state.read().settle_loan(key);
	}

	/// Resolve the same track's info with this subscription already registered.
	pub(super) fn info(&self) -> Resolving {
		Resolving {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state: self.state.clone(),
			stats: self.stats.clone(),
		}
	}

	/// How long the upstream that refused the track asked to wait before asking again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn retry(&self) -> Option<Duration> {
		self.state.read().outcome.retry()
	}

	/// Poll until the peer confirms the subscription, yielding the [`Subscriber`].
	/// Errors if the track is aborted or not found.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Subscriber>> {
		// Wait until the track info is available
		let info = ready!(self.state.poll(waiter, |state| state.poll_info()))
			.map_err(|e| e.outcome.aborted().cloned().unwrap_or(Error::Dropped))??;

		let resume = self.state.read().routes.clone();
		// Resolved, so a history read is judged now: a logical track asks the copy serving it
		// too, which holds what the front has not read yet.
		self.subscription.settle(|subscription| {
			self.state.read().reached(subscription)
				|| (resume.as_ref())
					.and_then(|routes| routes.serving())
					.is_some_and(|copy| copy.reached(subscription))
		});
		let inner = match resume {
			Some(resume) => Inner::Resume(
				Box::new(resume.subscribe(self.subscription.clone(), self.audience)),
				Logical {
					state: self.state.clone(),
					record: Record::default(),
					dropping: false,
					key_order: false,
				},
			),
			None => Inner::Plain(Cursor::new(self.state.clone(), self.subscription.clone(), self.front())),
		};
		// A fetch counted as one when it was requested, and counts as a subscription and viewer
		// only once a change makes it live (see `Subscriber::joined`).
		let stats_sub = (!self.subscription.read().fetches()).then(|| self.stats.subscribe());
		let seat = (self.audience).map(|audience| {
			// Seating wakes allocator watchers, so release the state guard first.
			let subscriptions = self.state.read().subscriptions.clone();
			Seat::new(subscriptions, audience)
		});
		Poll::Ready(Ok(Subscriber {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			info,
			inner,
			stats: self.stats.clone(),
			stats_sub,
			_seat: seat,
			largest: Reported::default(),
			parks: false,
			held: None,
		}))
	}

	/// Change the subscription preferences before (or after) it resolves.
	///
	/// Returns [`Error::Closed`] if the track already ended; the update is
	/// meaningless at that point and can usually be ignored.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.subscription.update(subscription)
	}

	/// The subscription's preferences, which [`Preferences::edit`] changes by key.
	pub(super) fn preferences(&self) -> &Preferences {
		&self.subscription
	}
}

impl kio::Task for Subscribing {
	type Output = Result<Subscriber>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// The pollable state of a [`Consumer::info`]; awaited via the
/// [`kio::Pending`] wrapper.
///
/// Counts as the track's [`Demand`] while held, answered or not.
pub struct Resolving {
	name: Arc<str>,
	broadcast: Arc<broadcast::Info>,
	state: kio::Consumer<TrackState>,
	stats: stats::Scope,
}

impl Resolving {
	/// How long the upstream that refused the track asked to wait before asking again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn retry(&self) -> Option<Duration> {
		self.state.read().outcome.retry()
	}

	/// A handle on the track instance this resolves, whatever its broadcast serves later.
	pub fn track(&self) -> Consumer {
		Consumer {
			name: self.name.clone(),
			meta: self.state.read().meta,
			broadcast: self.broadcast.clone(),
			source: Source::Track(self.state.passive()),
			stats: self.stats.clone(),
			largest: None,
		}
	}

	/// Poll until the track's [`Info`] is known, without subscribing to its groups.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		// Wait until the track info is available
		let info = ready!(self.state.poll(waiter, |state| state.poll_info()))
			.map_err(|e| e.outcome.aborted().cloned().unwrap_or(Error::Dropped))??;
		Poll::Ready(Ok(info))
	}
}

impl kio::Task for Resolving {
	type Output = Result<Info>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// Join the fill covering `key`, or queue a one-group fill; `None` when no handler
/// exists to take one, or for the reserved key `u64::MAX`, which no group holds.
fn queue(fills: &kio::Shared<FillState>, key: u64, request: &FetchOptions) -> Option<Box<fill::Join>> {
	let options = &request.options;
	let end = key.checked_add(1)?;
	let ask = fill::Ask {
		start: Position {
			group: key,
			frame: options.frame_start,
		},
		end,
		frame_end: request.end,
		asking: fill::Asking {
			priority: options.priority,
			// One group either way, so it never turns a wider fill it joins newest first.
			order: Order::Ascending,
		},
	};
	// The handler gate is atomic with a handler dropping (no fill stranded on a queue
	// nobody drains); with no handler, `Fetching::poll` fails fast.
	let (joins, _) = fills.lock().join(fills, &ask);
	// A fetch reads this one group, so its fill holds it for the fetch.
	let mut join = joins.into_iter().next()?;
	join.set_front(true);
	Some(Box::new(join))
}

/// One transport request, whose end may cut the stored copy short.
#[derive(Clone)]
pub(crate) struct FetchOptions {
	pub options: group::Fetch,
	pub end: Option<u64>,
}

/// The pollable state of a [`Consumer::fetch_group`].
///
/// Awaited via the [`kio::Pending`] wrapper; resolves to the
/// [`group::Consumer`] once the group lands in the track's cache (already present,
/// or produced after a wire FETCH), or `Error::Stream(StreamError::NotFound)` if it can never exist.
pub struct Fetching {
	state: kio::Consumer<TrackState>,
	fills: kio::Shared<FillState>,
	key: u64,
	// This caller's own start, so a cached group that begins above it is a miss
	// rather than a short answer.
	frame_start: u64,
	frame_end: Option<u64>,
	// This caller's priority, for a fetch that moves to a front's routes.
	priority: i8,
	// Whether this fetch refuses a group the publisher's max age expired, judged across the
	// whole cache. A cursor's head fill leaves it to the cursor, which judges its window.
	judges_drift: bool,
	// The fill this fetch joined; `None` on a cache hit, or when no handler existed to
	// queue on. Boxed: a miss already allocates, and the handle stays small.
	result: Option<Box<fill::Join>>,
	// The group already cached when the fetch was made, held so it stays wanted.
	// Boxed: a group consumer dwarfs the rest of the handle.
	hit: Option<Box<group::Consumer>>,
	// Egress stats scope, so the resolved group carries a payload meter (and counts
	// as one delivered group). Empty (no-op) for an untagged track.
	stats: stats::Scope,
	// A front's logical track: fetched from whichever route serves it. Boxed: rare.
	resume: Option<Box<super::resume::Fetching>>,
}

impl Fetching {
	/// A fetch of `key` from the track's own cache, queueing a fill for it only when
	/// the cache can't resolve it (cached, aborted, or past-final all resolve through
	/// [`Self::poll`] without one).
	fn cached_or_queued(
		state: kio::Consumer<TrackState>,
		key: u64,
		request: FetchOptions,
		stats: stats::Scope,
		opened: crate::clock::Instant,
	) -> Self {
		let frames = group::Bounds {
			start: request.options.frame_start,
			end: request.end,
		};
		let due = state.read().expiring(key, opened);
		TrackState::expire(due, key, opened);
		let (fills, cached) = {
			let state = state.read();
			(state.fills.clone(), state.poll_fetch_cached(key, frames))
		};
		let result = match cached.is_pending() {
			true => queue(&fills, key, &request),
			false => None,
		};
		// Hold a hit until the caller polls: the held consumer keeps the group wanted,
		// so an abandoned fetch filling it can't abort it in between.
		let hit = match cached {
			Poll::Ready(Ok(group)) => Some(Box::new(group)),
			_ => None,
		};
		Self {
			state,
			fills,
			key,
			frame_start: request.options.frame_start,
			frame_end: request.end,
			priority: request.options.priority,
			judges_drift: true,
			result,
			hit,
			stats,
			resume: None,
		}
	}

	/// Leave staleness to the caller, a cursor filling a head: it judges the group against
	/// its own window when it hands it out, where a newer group outside that window
	/// supersedes nothing.
	fn unjudged(mut self) -> Self {
		self.judges_drift = false;
		self
	}
}

impl kio::Task for Fetching {
	type Output = Result<group::Consumer>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let res = ready!(self.poll_answer(waiter));
		// Taken, so a batch fill this fetch joined may serve its next group, though the
		// caller keeps the fetch and its join.
		if let Some(join) = &self.result {
			join.took(self.key);
		}
		Poll::Ready(res)
	}
}

impl Fetching {
	fn poll_answer(&mut self, waiter: &kio::Waiter) -> Poll<Result<group::Consumer>> {
		// Made before a front took its logical track, which caches nothing: the serving
		// route answers instead.
		if self.resume.is_none()
			&& let Some(routes) = self.state.read().routes.clone()
		{
			let options = group::Fetch {
				priority: self.priority,
				frame_start: self.frame_start,
			};
			self.resume = Some(Box::new(routes.fetch_group(
				self.key,
				FetchOptions {
					options,
					end: self.frame_end,
				},
				self.state.clone(),
			)));
		}
		if let Some(resume) = &mut self.resume {
			let group = ready!(kio::Task::poll(&mut **resume, waiter))?;
			return Poll::Ready(Ok(group.with_meter(self.stats.meter())));
		}
		let (state, fills, key, frame_start, result) = (
			&self.state,
			&self.fills,
			self.key,
			self.frame_start,
			self.result.as_ref(),
		);
		let cache = {
			let state = state.read();
			let budget = clamp_max_delay(Duration::MAX, state.max_age_bound());
			let _ = state.cache.wakes().watch_landing(key, waiter);
			if self.judges_drift && state.poll_drifted(key, &Servable::ALL, budget, None, waiter) {
				return Poll::Ready(Err(Error::Stream(StreamError::Old)));
			}
			state.cache.clone()
		};

		// Hand back a consumer sitting where the caller asked rather than at the group's
		// own start. Coverage was checked first, so this can only skip frames they excluded.
		let expiry: Arc<dyn group::Expiry> = Arc::new(FetchExpiry {
			state: state.passive(),
			cache,
			reading: Reading::new(state.clone()),
			key,
			priority: self.priority,
			superseded: Superseded::default(),
		});
		let resolve = |group: group::Consumer| {
			group
				.with_range(frame_start..)
				.with_end(self.frame_end)
				.with_meter(self.stats.meter())
				.with_expiry(expiry.clone())
		};
		if let Some(group) = &self.hit {
			return Poll::Ready(Ok(resolve((**group).clone())));
		}

		// Track side: the cached group, the abort error, or past-final. The outer
		// error is the channel closing without any of those.
		let frames = group::Bounds {
			start: frame_start,
			end: self.frame_end,
		};
		let cached = |waiter: &kio::Waiter| match state.poll(waiter, |state| state.poll_fetch_cached(key, frames)) {
			Poll::Ready(Ok(res)) => Poll::Ready(res.map(resolve)),
			Poll::Ready(Err(closed)) => Poll::Ready(Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped))),
			Poll::Pending => Poll::Pending,
		};
		if let Poll::Ready(res) = cached(waiter) {
			return Poll::Ready(res);
		}

		// Handler side.
		let Some(result) = result else {
			// No group is ever created at the reserved key, so no handler is asked for it.
			if key == u64::MAX {
				return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
			}
			// Never queued: no handler existed when the fetch was made. Fail fast while
			// that's still true; a handler that appeared since may yet fill the cache.
			return match fills.poll(waiter, |fills| match fills.has_handlers() {
				false => Poll::Ready(()),
				true => Poll::Pending,
			}) {
				Poll::Ready(_guard) => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
				Poll::Pending => Poll::Pending,
			};
		};

		// An answered fill fails a joined fetch the cache cannot cover. The channel
		// closing without an answer means its handlers went away.
		let (err, partial) = match result.outcome().poll(waiter, |outcome| match outcome.refused(key) {
			Some(err) => Poll::Ready((err.clone(), None)),
			None if outcome.is_accepted(key) => {
				Poll::Ready((Error::Stream(StreamError::NotFound), outcome.partial(key, frames)))
			}
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(res)) => res,
			Poll::Ready(Err(_closed)) => (Error::Stream(StreamError::NotFound), None),
			Poll::Pending => return Poll::Pending,
		};
		// An accept caches the group before it answers the channel, which may land
		// between the track check above and this one: look again before failing.
		if let Poll::Ready(res) = cached(waiter) {
			return Poll::Ready(res);
		}
		// A later copy displaced the one accepted for this fetch from the cache.
		if let Some(group) = partial.as_ref().and_then(group::Handle::try_consume) {
			return Poll::Ready(Ok(resolve(group)));
		}
		Poll::Ready(Err(err))
	}
}

/// What a publisher knows of where its delivery can start; see [`Subscriber::delivery_start`].
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) struct Opening<'a, V> {
	/// The first group going out.
	pub first: u64,
	/// Where the source's feed starts (see [`Subscriber::poll_start`]), if it names one.
	pub source: Option<u64>,
	/// The runs the publisher gave up before delivery started, which it can't start in.
	pub given_up: &'a RangeMap<u64, V>,
	/// Whether the publisher can serve a held group from the frames asked of it.
	pub serves: &'a dyn Fn(&group::Consumer) -> bool,
}

/// A live subscription to a track, used to read its groups.
///
/// Created via [`Consumer::subscribe`](Consumer::subscribe), or
/// directly from a [`Producer`] for an in-process track. Carries this
/// subscriber's [`Subscription`] preferences, which feed the producer's aggregate.
///
/// # Ranges
///
/// [`Subscription::ranges`], set via [`Self::update`], are both a **request to the publisher**
/// and **this subscriber's read filter**. The publisher sees the union across every live
/// subscriber, but each subscriber reads only the groups its own ranges cover, resolved where
/// it is served: a live join placed by its [`Start::Live`] lag behind the latest group (or at
/// the first to arrive, before any exists), again whenever the ranges are replaced.
///
/// A group outside them is held rather than skipped past, so widening them later makes it
/// available again. Within them, a live join's `max` decides what it still delivers, measured
/// against the track's live edge; a history range delivers every group.
pub struct Subscriber {
	name: Arc<str>,
	// The broadcast this track belongs to; see [`Self::broadcast`].
	broadcast: Arc<broadcast::Info>,
	info: Info,
	inner: Inner,
	// Egress stats scope, used to meter the groups this subscriber reads. Empty
	// (no-op) for an untagged track.
	stats: stats::Scope,
	// The subscription guard: bumps `subscriptions` (and the egress viewer refcount)
	// while held, closing them on drop. Empty (no-op) for an untagged track, and none
	// while the subscriber is a fetch, which counted in `fetches` instead.
	stats_sub: Option<stats::Subscription>,
	/// Counts this subscription for the connection it serves, if a session's handle made it.
	_seat: Option<Seat>,
	largest: Reported,
	/// Whether a read past a bounded window's end parks rather than ending: a wire
	/// publisher's, whose peer would read the end of its stream as the track's.
	parks: bool,
	/// A group handed out that its publisher holds waiting for stream credit (see
	/// [`Self::hold`]), which the record's fold leaves above it.
	held: Option<u64>,
}

/// What a [`Subscriber`]'s `largest` stream last reported.
#[derive(Default)]
struct Reported {
	position: Option<Position>,
	// The stream ended: moving the bounds afterwards does not bring it back.
	ended: bool,
	// The parked poll, woken when the bounds move. Its registration dies with its waiter,
	// so a dropped `largest()` future leaves nothing behind.
	parked: kio::WaiterList,
}

impl Reported {
	/// The bounds moved: wake a parked poll, since the largest may now be within them.
	fn bounds_moved(&mut self) {
		self.parked.wake();
	}
}

/// Unread groups a logical reader can still take from a replaced copy.
pub(super) struct Unread<'a> {
	pub start: u64,
	pub end: Option<u64>,
	pub delivered: &'a Delivered,
}

/// How a [`Subscriber`] reads: its track's own cache, or a front's routes.
#[allow(
	clippy::large_enum_variant,
	reason = "the plain cursor is the hot path, so it stays inline and the front's reader is boxed; an allow, since the size gap varies by build"
)]
enum Inner {
	Plain(Cursor),
	/// A front's logical track, read straight from its routes' copies; see
	/// [`super::resume`]. Holds the logical track so it counts as a reader.
	/// Boxed: the plain cursor is the hot path.
	Resume(Box<super::resume::Subscriber>, Logical),
}

/// A front's logical track, held so it counts as a reader, and what its reader settled.
struct Logical {
	state: kio::Consumer<TrackState>,
	record: Record,
	/// Whether a publisher polled this reader's drops: only then does its record report what
	/// it hands out. A debt fold raising the floor is no sign of it.
	dropping: bool,
	/// Whether an [`Ordered`] reads it, which passes every key below the group it hands out.
	key_order: bool,
}

/// A group a [`Subscriber`] reserved without handing it out; see
/// [`Subscriber::poll_peek_group`]. It holds the group and the step that moves past it,
/// so taking it never asks the cursor again: a route or bound that moved meanwhile cannot
/// lose it.
#[allow(
	clippy::large_enum_variant,
	reason = "a plain read, the hot path, passes its group on the stack instead of allocating"
)]
pub(super) enum Reserved {
	Plain(Peeked),
	Resume(Box<super::resume::Candidate>),
}

impl Reserved {
	pub(super) fn key(&self) -> u64 {
		match self {
			Self::Plain(peeked) => peeked.group.start,
			Self::Resume(candidate) => candidate.key(),
		}
	}

	/// Where a [`Pick::Ranked`] read ranked it.
	pub(super) fn rank(&self) -> Option<Rank> {
		match self {
			Self::Plain(peeked) => peeked.rank,
			Self::Resume(candidate) => candidate.rank(),
		}
	}

	/// Whether it was found in key order rather than arrival order.
	pub(super) fn ordered(&self) -> bool {
		match self {
			Self::Plain(peeked) => peeked.arrival.is_none(),
			Self::Resume(candidate) => candidate.ordered(),
		}
	}
}

/// Which groups a subscriber may still hand out, against the staleness verdict it held when
/// taken; see [`Subscriber::taking`].
pub(super) struct Taking<'a> {
	sub: &'a Subscriber,
	/// `None` while the edge is unknown, which judges nothing stale.
	drift: Option<Drift>,
}

impl Taking<'_> {
	/// Whether the subscriber may still hand out group `key`: its ranges and floor cover it,
	/// nothing skipped or gave it up, it has not handed it out or passed it, as an ordered read
	/// passes what lies below where it reads next, and it is not stale under the budget, which
	/// skips it when reached, nor written off as stale already, which stays so after the groups
	/// that convicted it leave: only a wider budget offers it again, and at the track's max age
	/// bound none does.
	pub fn may_take(&self, key: u64) -> bool {
		let record = self.sub.record();
		let ahead = match &self.sub.inner {
			Inner::Plain(cursor) => {
				cursor.next_key <= key
					&& match &self.drift {
						None => !record.written_off.contains(&key),
						Some(drift) => {
							let budget = drift.budget.at(key);
							(!record.written_off.contains(&key) || record.skipped.widens(key, budget))
								&& !cursor.state.read().is_stale(key, &drift.edge, budget)
						}
					}
			}
			Inner::Resume(..) => true,
		};
		ahead && self.sub.next_in_range(key) == Some(key) && !record.delivered.contains(key)
	}
}

/// Why a reader gives up a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stale {
	/// Past the reader's own budget, which a wider one may overturn.
	Budget,
	/// Past the track's max age, the publisher's, which no wider budget overturns.
	MaxAge,
}

/// One poll's view of how far this subscription may drift: the clamped budget and the
/// live edge to measure a candidate group against. Resolved once, then applied to every
/// group that poll considers.
#[derive(Clone)]
struct Drift {
	budget: Budget,
	/// The budget to name when a publisher limit clamps what the reader can deliver.
	naming: Option<Budget>,
	/// The track's max age bound, which no widening passes: a verdict at it is final.
	bound: Option<Duration>,
	edge: Edge,
	/// The groups this reader reads; see [`Coverage`].
	coverage: Coverage,
}

/// The groups a reader reads, and the exclusive end it stops at, or `None` before its ranges
/// resolve.
pub(super) type Coverage = Option<(Cover, Option<u64>)>;

/// Whether a reader judging under `budget` with `coverage` is settled by `hole` over a run
/// from `start`. Any hole but a received stale one settles every reader. A stale verdict
/// holds for a reader no wider than the budget it was judged under that reads every group
/// above the run's start: its own successor and edge are then no older than those the
/// verdict was judged against, since a group's verdict looks only above it. An uncapped
/// reader reads them past the live edge; a capped one only when the upstream judged within
/// that very cap, else the verdict may rest on groups above the cap it never sees. Any other
/// reader treats the run as unknown, and fills it on a request of its own: the upstream
/// subscription never delivers a group it dropped.
pub(super) fn settles(budget: &Budget, coverage: &Coverage, start: u64, hole: &Hole) -> bool {
	let Some(stale) = hole.stale_budget() else {
		return true;
	};
	// A reader whose budget varies by group is held to its widest.
	let budget = match budget.is_uniform() {
		true => budget.at(start),
		false => budget.widest(),
	};
	let Some((groups, cap)) = coverage else {
		return false;
	};
	let cap = bound(groups, *cap);
	if cap.is_some() && hole.stale_cap() != cap {
		return false;
	}
	let Some(above) = start.checked_add(1) else {
		return budget <= stale;
	};
	// Whether the reader reads every group of `run`, an exclusive end of `u64::MAX` past the
	// live edge.
	let reads = |run: ops::Range<u64>| {
		let open = run.end == u64::MAX;
		if cap.is_some_and(|cap| open || run.end > cap) {
			return false;
		}
		groups.first(run.start, run.start).is_some_and(|held| match open {
			true => *held.end() == u64::MAX,
			false => *held.end() >= run.end - 1,
		})
	};
	// Nothing above the run within the cap: the upstream judged it from no more.
	let end = cap.unwrap_or(u64::MAX);
	budget <= stale && (above >= end || reads(above..end))
}

/// The exclusive end a reader of `groups` stops at: its own `cap`, or where its ranges end,
/// whichever is lower, `None` when it reads on past the live edge.
fn bound(groups: &Cover, cap: Option<u64>) -> Option<u64> {
	let ends = groups.highest().and_then(|top| top.checked_add(1));
	match (cap, ends) {
		(Some(cap), Some(ends)) => Some(cap.min(ends)),
		(cap, ends) => cap.or(ends),
	}
}

/// The starts at which a received stale run settles a reader whose coverage grew from `old`
/// to `new` under the same budget and did not before, or `None` inside for none: `None` when
/// the coverage changed other than by growing. See [`settles`]: an uncapped reader is
/// settled by a run whose next key the open run of its groups holds, and that run's start
/// only falls as the groups grow; a capped reader's groups growing may settle runs anywhere
/// below its cap, so that is a rescan.
fn settling(old: &Coverage, new: &Coverage) -> Option<Option<ops::Range<u64>>> {
	let ((old, old_cap), (new, cap)) = match (old, new) {
		(None, None) => return Some(None),
		(Some(old), Some(new)) => (old, new),
		_ => return None,
	};
	let (old_cap, cap) = (bound(old, *old_cap), bound(new, *cap));
	if old_cap != cap || !old.gained(new, 0, u64::MAX).is_empty() {
		return None;
	}
	if cap.is_some() {
		return new.gained(old, 0, u64::MAX).is_empty().then_some(None);
	}
	// The lowest start settled: the one just below the open run, or only the last key.
	let settled = |groups: &Cover| groups.open_from().map_or(u64::MAX, |start| start.saturating_sub(1));
	let run = settled(new)..settled(old);
	Some((!run.is_empty()).then_some(run))
}

impl Drift {
	fn named(&self, key: u64) -> Duration {
		self.naming.as_ref().unwrap_or(&self.budget).at(key)
	}

	/// The budget to name for group `key`, given up for `stale`: one past the track's max age
	/// names at least that bound, so the verdict settles every reader, however wide.
	fn named_for(&self, key: u64, stale: Stale) -> Duration {
		let named = self.named(key);
		match (stale, self.bound) {
			(Stale::MaxAge, Some(bound)) => named.max(bound),
			_ => named,
		}
	}

	/// Whether `hole`, over a run from `start`, settles this reader; see [`settles`].
	fn settles(&self, start: u64, hole: &Hole) -> bool {
		settles(&self.budget, &self.coverage, start, hole)
	}
}

/// Keeps one handed-out group tied to the subscription whose cursor selected it.
struct GroupExpiry {
	state: kio::ConsumerPassive<TrackState>,
	/// The track's cache account, whose wakes judge a group with nothing above it without
	/// locking `state`.
	cache: Arc<cache::Track>,
	reading: Reading,
	subscription: kio::Consumer<demand::Prefs>,
	/// The groups whose landing above supersedes this one.
	successors: Successors,
	key: u64,
	superseded: Superseded,
}

/// The groups a [`GroupExpiry`] measures drift within.
enum Successors {
	/// What the cursor that handed the group out can be served; see [`Cursor::published`].
	Cursor(kio::Consumer<Published>),
	/// The group moved onto another copy: the logical reader's window, below its local cap.
	/// Not the cursor's, which a route switch capped at the boundary, nor the new copy's own,
	/// which starts there. Indexed on whichever copy it is judged on.
	Reader(Arc<Live>),
}

/// Keeps one fetched group tied to the publisher's max age.
struct FetchExpiry {
	state: kio::ConsumerPassive<TrackState>,
	/// See [`GroupExpiry::cache`].
	cache: Arc<cache::Track>,
	reading: Reading,
	key: u64,
	priority: i8,
	superseded: Superseded,
}

/// The track demand a handed-out group holds for its readers, and the frames they take,
/// until one of them reads the group's end: from then on the track owes it nothing.
struct Reading(Mutex<Option<kio::Consumer<TrackState>>>);

impl Reading {
	fn new(track: kio::Consumer<TrackState>) -> Self {
		Self(Mutex::new(Some(track)))
	}

	/// The same hold on the copy a reader moved to, unless the group already ended.
	fn moved(&self, track: &kio::ConsumerPassive<TrackState>) -> Self {
		let held = self.0.lock().unwrap_or_else(PoisonError::into_inner).is_some();
		Self(Mutex::new(held.then(|| track.consume())))
	}

	fn release(&self) {
		let track = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
		// Dropped outside the lock: the last reader leaving wakes the track's watchers.
		drop(track);
	}
}

/// The successor a handed-out group was last judged by, so the group stays judgeable once
/// the cache evicts both; see [`TrackState::superseded_at`]. Each reader keeps its own, so
/// the memory is bounded by the groups readers hold.
#[derive(Default)]
struct Superseded(Mutex<Option<Successor>>);

/// A successor, when it arrived, and whether it has since failed.
struct Successor {
	key: u64,
	arrived: crate::clock::Instant,
	fate: group::Fate,
}

impl group::Expiry for FetchExpiry {
	fn for_track(&self, track: &Consumer) -> Arc<dyn group::Expiry> {
		// A replacement copy is always one track instance; the fallback is never read.
		let state = track.with_state(|state| state.cloned());
		let (state, cache) = match state {
			Some(state) => {
				let cache = state.read().cache.clone();
				(state, cache)
			}
			None => (self.state.clone(), self.cache.clone()),
		};
		Arc::new(Self {
			reading: self.reading.moved(&state),
			state,
			cache,
			key: self.key,
			priority: self.priority,
			superseded: Superseded::default(),
		})
	}

	fn asking(&self) -> Asking {
		Asking {
			priority: self.priority,
			order: Order::Ascending,
		}
	}

	fn ended(&self) {
		self.reading.release();
	}

	fn aged(&self, budget: Duration, _: Option<&super::resume::Recover>, waiter: &kio::Waiter) -> bool {
		if !self.cache.wakes().watch_landing(self.key, waiter) {
			return false;
		}
		let state = self.state.read();
		let budget = clamp_max_delay(budget, state.max_age_bound());
		state.poll_drifted(self.key, &Servable::ALL, budget, Some(&self.superseded), waiter)
	}

	fn is_expired(&self, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter) -> Option<Duration> {
		// Parked first, so a group landing above while this judges wakes it.
		if !self.cache.wakes().watch_landing(self.key, waiter) {
			return None;
		}
		let route = recover.and_then(|recover| recover.poll_budget(waiter));
		let state = self.state.read();
		let budget = route.map_or(Duration::MAX, |route| route.at(self.key));
		// Judged under the bound, but named by the budget where the publisher's max age decided:
		// the group is gone for every budget above it. See `TrackState::stale_name`.
		let judged = clamp_max_delay(budget, state.max_age_bound());
		(state.poll_drifted(self.key, &Servable::ALL, judged, Some(&self.superseded), waiter))
			.then(|| state.stale_name(budget))
	}
}

impl group::Expiry for GroupExpiry {
	fn for_track(&self, track: &Consumer) -> Arc<dyn group::Expiry> {
		// A replacement copy is always one track instance; the fallback is never read.
		let state = track.with_state(|state| state.cloned());
		let (state, cache) = match state {
			Some(state) => {
				let cache = state.read().cache.clone();
				(state, cache)
			}
			None => (self.state.clone(), self.cache.clone()),
		};
		Arc::new(Self {
			reading: self.reading.moved(&state),
			state,
			cache,
			subscription: self.subscription.clone(),
			successors: Successors::Reader(Arc::default()),
			key: self.key,
			superseded: Superseded::default(),
		})
	}

	fn asking(&self) -> Asking {
		let subscription = self.subscription.read();
		Asking {
			priority: subscription.policy().priority,
			order: subscription.policy().order,
		}
	}

	fn ended(&self) {
		self.reading.release();
	}

	/// As [`Self::is_expired`], under `budget` rather than the subscription's.
	fn aged(&self, budget: Duration, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter) -> bool {
		if !self.cache.wakes().watch_landing(self.key, waiter) {
			return false;
		}
		let servable = match &self.successors {
			Successors::Cursor(published) => {
				let mut servable = Servable::ALL;
				let _ = published.poll(waiter, |current| {
					servable = current.servable.clone();
					Poll::<()>::Pending
				});
				servable
			}
			Successors::Reader(live) => Servable::within(recover.and_then(|recover| recover.window(waiter)), live),
		};
		let state = self.state.read();
		let budget = clamp_max_delay(budget, state.max_age_bound());
		state.poll_drifted(self.key, &servable, budget, Some(&self.superseded), waiter)
	}

	/// A group nothing ever landed above has no successor, so neither clock can convict it:
	/// that verdict, the common one at the live edge, takes neither the track's lock, the
	/// subscription's, nor a logical reader's. Nothing it skips parking on can move it until
	/// a group lands above, which wakes the read; a reader's preferences reach its copies
	/// without this poll, since every update mirrors them at once.
	fn is_expired(&self, recover: Option<&super::resume::Recover>, waiter: &kio::Waiter) -> Option<Duration> {
		// Parked first, so a group landing above while this judges wakes it.
		if !self.cache.wakes().watch_landing(self.key, waiter) {
			return None;
		}
		let mut budget = recover.and_then(|recover| recover.poll_budget(waiter));
		let mut servable = Servable::ALL;
		match &self.successors {
			Successors::Cursor(published) => {
				let _ = published.poll(waiter, |current| {
					servable = current.servable.clone();
					budget.get_or_insert_with(|| current.budget.clone());
					Poll::<()>::Pending
				});
			}
			// Without a reader, as for a nested front's, every group.
			Successors::Reader(live) => {
				servable = Servable::within(recover.and_then(|recover| recover.window(waiter)), live);
			}
		}
		// Without a window to place the ranges, the widest any of them gives.
		let budget = budget.unwrap_or_else(|| {
			let mut widest = Duration::default();
			let _ = self.subscription.poll(waiter, |subscription| {
				widest = subscription.widest();
				Poll::<()>::Pending
			});
			Budget::uniform(widest)
		});

		let state = self.state.read();
		// Named as `FetchExpiry` names it.
		let budget = budget.at(self.key);
		let judged = clamp_max_delay(budget, state.max_age_bound());
		(state.poll_drifted(self.key, &servable, judged, Some(&self.superseded), waiter))
			.then(|| state.stale_name(budget))
	}
}

/// The group a poll's drift is measured against, identified well enough to tell it apart
/// from whatever may occupy its key by the time a candidate is judged.
#[derive(Clone, PartialEq)]
struct Edge {
	/// This track's own edge, revalidated before it convicts anything.
	presentation: Option<PresentationEdge>,
	/// The whole track's edge, which the track's max age judges against where `servable`
	/// stops short; see [`TrackState::aged_past`].
	whole: WholeEdge,
	/// What the edge was resolved within, so per-candidate reach lookups measure
	/// against the same servable window.
	servable: Servable,
}

/// The whole track's edge, resolved on the first candidate that needs it, so one scan answers a
/// whole poll as [`TrackState::live_edge`] does, and a poll that never needs it walks no group
/// outside its window. A cache of the track, never what tells two edges apart.
#[derive(Clone, Default)]
struct WholeEdge(std::sync::OnceLock<Option<PresentationEdge>>);

impl PartialEq for WholeEdge {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

/// What a cursor's arrival walk reads: its window from the floor, below the cap. Holds a
/// snapshot of the window's cover, so taking it again after the window moves diffs the two
/// snapshots and costs what moved, not every run of the window.
#[derive(Clone, Debug, Default, PartialEq)]
struct Admitted {
	/// The window's groups, `None` while a live join waits and every group is in it.
	groups: Option<Cover>,
	floor: u64,
	cap: Option<u64>,
}

impl Admitted {
	fn new(window: &Window, floor: u64, cap: Option<u64>) -> Self {
		Self {
			groups: window.groups().cloned(),
			floor,
			cap,
		}
	}

	/// The last group admitted, `None` for none.
	fn last(&self) -> Option<u64> {
		match self.cap {
			Some(cap) => cap.checked_sub(1).filter(|last| *last >= self.floor),
			None => Some(u64::MAX),
		}
	}

	/// The admitted runs reaching into `run`, clipped to it, lowest first.
	fn overlapping(&self, run: ops::RangeInclusive<u64>) -> Vec<ops::RangeInclusive<u64>> {
		let Some(last) = self.last() else {
			return Vec::new();
		};
		let (lo, hi) = ((*run.start()).max(self.floor), (*run.end()).min(last));
		if lo > hi {
			return Vec::new();
		}
		match &self.groups {
			None => std::iter::once(lo..=hi).collect(),
			Some(groups) => groups
				.runs(lo)
				.take_while(|run| *run.start() <= hi)
				.map(|run| *run.start()..=(*run.end()).min(hi))
				.collect(),
		}
	}

	/// Every admitted run, lowest first.
	fn runs(&self) -> Vec<ops::RangeInclusive<u64>> {
		self.overlapping(0..=u64::MAX)
	}

	/// What this admits and `old` doesn't within `lo..=hi`, when neither waits on a live
	/// join: `None` otherwise. Costs where the window, the floor, or the cap moved between
	/// them, never the runs that stayed.
	fn gained(&self, old: &Self, lo: u64, hi: u64) -> Option<Vec<ops::RangeInclusive<u64>>> {
		let (groups, old_groups) = (self.groups.as_ref()?, old.groups.as_ref()?);
		let Some(last) = self.last() else {
			return Some(Vec::new());
		};
		let (lo, hi) = (lo.max(self.floor), hi.min(last));
		if lo > hi {
			return Some(Vec::new());
		}
		let mut moved: RangeInclusiveSet<u64> = groups.moved(old_groups).into_iter().collect();
		if self.floor != old.floor {
			moved.insert(self.floor.min(old.floor)..=self.floor.max(old.floor) - 1);
		}
		let old_last = old.last();
		match old_last {
			Some(old_last) if old_last != last => {
				moved.insert(old_last.min(last) + 1..=old_last.max(last));
			}
			Some(_) => {}
			// The old admitted nothing, so all of this is new.
			None => moved.insert(lo..=hi),
		}
		let mut gained = Vec::new();
		for span in moved.overlapping(lo..=hi) {
			for run in groups.within((*span.start()).max(lo), (*span.end()).min(hi)) {
				let (start, end) = (*run.start(), *run.end());
				// What lies outside the old bounds is new whatever its runs held.
				let inside = old_last.map(|old_last| (start.max(old.floor), end.min(old_last)));
				match inside.filter(|(from, to)| from <= to) {
					None => gained.push(run),
					Some((from, to)) => {
						if start < from {
							gained.push(start..=from - 1);
						}
						gained.extend(super::subscription::minus(from..=to, old_groups));
						if to < end {
							gained.push(to + 1..=end);
						}
					}
				}
			}
		}
		Some(gained)
	}
}

/// What a cursor asks its fills with, read only once it asks, since every probe that asks
/// nothing would otherwise take the subscription's lock for it. One read in key order
/// (`ordered`) takes groups oldest first whatever its subscription's order, so its fills serve
/// the oldest first: a fill waits for its reader to take each group before the next.
fn asking(subscription: &Preferences, ordered: bool) -> miss::Asking {
	let subscription = subscription.read();
	miss::Asking {
		priority: subscription.policy().priority,
		order: match ordered {
			true => Order::Ascending,
			false => subscription.policy().order,
		},
	}
}

/// `runs`, lowest first, below the exclusive `cap`.
fn below(runs: impl Iterator<Item = ops::RangeInclusive<u64>>, cap: Option<u64>) -> RangeInclusiveSet<u64> {
	let mut below = RangeInclusiveSet::new();
	let last = match cap {
		Some(end) => match end.checked_sub(1) {
			Some(last) => last,
			None => return below,
		},
		None => u64::MAX,
	};
	for run in runs {
		if *run.start() > last {
			break;
		}
		below.insert(*run.start()..=(*run.end()).min(last));
	}
	below
}

/// A cursor's [`Servable`] as the groups it handed out see it, derived from its two
/// inputs: the window, which a [`Control`] replacing the ranges republishes, and the cap,
/// which only the cursor moves. Each writer replaces its own input and derives the servable
/// under the same write, so neither can publish one cut from the other's stale input.
#[derive(Clone, PartialEq)]
struct Published {
	/// The window's groups, resolved for `revision` of the ranges.
	runs: Servable,
	/// The [`Preferences::ranges_revision`] `runs` were resolved for.
	revision: u64,
	cap: Option<u64>,
	/// `runs` below `cap`.
	servable: Servable,
	/// How long each group stays worth delivering, as the window's ranges set it.
	budget: Budget,
}

impl Published {
	fn new(runs: Servable, budget: Budget, revision: u64, cap: Option<u64>) -> Self {
		let servable = runs.below(cap);
		Self {
			runs,
			revision,
			cap,
			servable,
			budget,
		}
	}
}

/// [`TrackState::live`]'s walk, one branch per call rather than a chain checking both on
/// every step: every search for live content goes through it.
enum LiveWalk<C, I> {
	/// The cache, which holds only the live feed.
	Cached(C),
	/// The live index, each key looked up in the cache.
	Indexed(I),
}

impl<T, C: Iterator<Item = T>, I: Iterator<Item = T>> Iterator for LiveWalk<C, I> {
	type Item = T;

	fn next(&mut self) -> Option<T> {
		match self {
			Self::Cached(cached) => cached.next(),
			Self::Indexed(indexed) => indexed.next(),
		}
	}
}

impl<T, C: DoubleEndedIterator<Item = T>, I: DoubleEndedIterator<Item = T>> DoubleEndedIterator for LiveWalk<C, I> {
	fn next_back(&mut self) -> Option<T> {
		match self {
			Self::Cached(cached) => cached.next_back(),
			Self::Indexed(indexed) => indexed.next_back(),
		}
	}
}

/// The groups a reader can be served, the only ones its budget's drift is measured against: one
/// it never reads, past its cap or in a gap between its ranges, never stands in for one it does.
/// The track's max age judges past them; see [`TrackState::aged_past`].
#[derive(Clone, PartialEq)]
enum Servable {
	/// From `start` up to the exclusive `end`, or onward without one: one run, the common
	/// case, kept as cheap to copy and look up as a cap. Its start still bounds a group
	/// handed out before the run moved above it, which is judged against the run.
	Run { start: u64, end: Option<u64> },
	/// Several runs, as the window holds them.
	Runs(Arc<Several>),
}

/// A servable window of several runs: a snapshot of the window's cover, below the exclusive
/// `cap`, with the reader's index of the live groups inside that cover.
///
/// Built again whenever the window or cap moves, which a time end does on each group. The
/// snapshot is a pointer clone, and the index carries over: a move of only the cap changes
/// nothing in it, and a move of the cover costs the runs that moved.
struct Several {
	groups: Cover,
	cap: Option<u64>,
	live: Arc<Live>,
}

impl PartialEq for Several {
	fn eq(&self, other: &Self) -> bool {
		self.groups == other.groups && self.cap == other.cap
	}
}

/// A reader's index of the live feed's cached groups inside its window's cover, so a
/// search costs the live groups it passes, never the runs between them: thousands of runs
/// in the gaps of a sparsely numbered feed would otherwise each cost a lookup.
///
/// Taken in from the arrival order, which every live group enters once, on the reader's own
/// search: each arrival costs it one lookup in the cover. A slot that leaves or is
/// replaced leaves its entry stale, dropped when a search meets it or once stale entries
/// could outnumber the live groups.
///
/// One index per track searched: a group's expiry that moved to a replacement copy (see
/// [`GroupExpiry::for_track`]) searches its reader's servable on that copy's track, whose
/// arrival order and stamps are its own.
///
/// Each index is for the cover it last searched: a search under an edited cover moves only
/// the runs the edit moved, so a SUBSCRIBE_UPDATE costs its own ranges, never the cache.
#[derive(Default)]
pub(super) struct Live(Mutex<Vec<Indexed>>);

struct Indexed {
	/// The track indexed, by its cache account. Held weakly, so a track that went away
	/// leaves an entry another track's can't be mistaken for.
	track: Weak<cache::Track>,
	/// The cover the entries were taken in for.
	cover: Cover,
	/// How far into the arrival order this has taken in, as an absolute index.
	taken: usize,
	/// The stamp of each live group inside the cover, by key, as it arrived.
	groups: BTreeMap<u64, u32>,
}

/// How many index entries a search takes per lock: the search answers with the lock
/// released, since the answer reads each group's own state.
const LIVE_BATCH: usize = 16;

impl Indexed {
	/// Whether this indexes `state`'s track.
	fn indexes(&self, state: &TrackState) -> bool {
		std::ptr::eq(self.track.as_ptr(), Arc::as_ptr(&state.cache))
	}

	/// Take in what arrived since the last call, under `groups`.
	fn catch_up(&mut self, state: &TrackState, groups: &Cover) {
		if self.taken == 0 {
			// Nothing taken in yet: every live group has an arrival entry, so the walk below
			// takes in all of them under `groups`.
			self.cover = groups.clone();
		} else if self.cover != *groups {
			self.recover(state, groups);
		}
		for entry in state.arrivals_from(self.taken) {
			if groups.contains(entry.key) {
				self.groups.insert(entry.key, entry.stamp);
			}
		}
		self.taken = state.next_arrival;
		// A live entry is a visible slot, so past twice their count most entries are stale,
		// and a prune costs each entry it drops one lookup.
		if self.groups.len() > 2 * state.visible.len().max(LIVE_BATCH) {
			self.groups.retain(|key, stamp| current(state, *key, *stamp).is_some());
		}
	}

	/// Move the entries to `groups` from the cover they were taken in for: only where the
	/// two differ, which for an edited copy costs the runs the edit moved and the live groups
	/// in them. A group not yet taken in from the arrival order still is, as an entry again.
	fn recover(&mut self, state: &TrackState, groups: &Cover) {
		let old = std::mem::replace(&mut self.cover, groups.clone());
		for span in groups.moved(&old) {
			let (lo, hi) = (*span.start(), *span.end());
			for run in old.within(lo, hi) {
				for lost in minus(run, groups) {
					let keys: Vec<u64> = self.groups.range(lost).map(|(key, _)| *key).collect();
					for key in keys {
						self.groups.remove(&key);
					}
				}
			}
			for run in groups.within(lo, hi) {
				for gained in minus(run, &old) {
					for (key, slot) in state.live(gained) {
						self.groups.insert(*key, slot.stamp);
					}
				}
			}
		}
	}
}

/// The live slot at `key`, if it is still the incarnation stamped `stamp`.
fn current(state: &TrackState, key: u64, stamp: u32) -> Option<&Slot> {
	state
		.lookup
		.get(&key)
		.filter(|slot| slot.stamp == stamp && slot.visible)
}

impl Live {
	/// The index of `state`'s track among `indexes`, made on its first search. Indexes of
	/// tracks that went away are dropped then.
	fn index<'a>(indexes: &'a mut Vec<Indexed>, state: &TrackState) -> &'a mut Indexed {
		let position = match indexes.iter().position(|indexed| indexed.indexes(state)) {
			Some(position) => position,
			None => {
				indexes.retain(|indexed| indexed.track.strong_count() > 0);
				indexes.push(Indexed {
					track: Arc::downgrade(&state.cache),
					cover: Cover::default(),
					taken: 0,
					groups: BTreeMap::new(),
				});
				indexes.len() - 1
			}
		};
		&mut indexes[position]
	}

	/// The first live group inside `groups`, within `lo..=hi`, for which `f` answers, lowest
	/// first or, with `rev`, highest first, with its key.
	fn find<'a, R>(
		&self,
		state: &'a TrackState,
		groups: &Cover,
		mut lo: u64,
		mut hi: u64,
		rev: bool,
		f: &mut impl FnMut(&'a Slot) -> Option<R>,
	) -> Option<(u64, R)> {
		let mut caught_up = false;
		loop {
			if lo > hi {
				return None;
			}
			let mut batch = [(0, 0); LIVE_BATCH];
			let taken = {
				let mut indexes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
				let indexed = Self::index(&mut indexes, state);
				// Again whenever another search re-indexed it under its own cover meanwhile.
				if !caught_up || indexed.cover != *groups {
					indexed.catch_up(state, groups);
					caught_up = true;
				}
				let entries = indexed.groups.range(lo..=hi).map(|(&key, &stamp)| (key, stamp));
				let mut taken = 0;
				let mut put = |entry| {
					batch[taken] = entry;
					taken += 1;
				};
				match rev {
					true => entries.rev().take(LIVE_BATCH).for_each(&mut put),
					false => entries.take(LIVE_BATCH).for_each(&mut put),
				}
				taken
			};
			let batch = &batch[..taken];
			let mut stale = Vec::new();
			let mut found = None;
			for &(key, stamp) in batch {
				match current(state, key, stamp) {
					Some(slot) => {
						if let Some(answer) = f(slot) {
							found = Some((key, answer));
							break;
						}
					}
					None => stale.push(key),
				}
			}
			if !stale.is_empty() {
				let mut indexes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
				let indexed = Self::index(&mut indexes, state);
				for key in stale {
					indexed.groups.remove(&key);
				}
			}
			if found.is_some() || taken < LIVE_BATCH {
				return found;
			}
			let &(last, _) = batch.last().expect("a full batch");
			match rev {
				true => hi = last.checked_sub(1)?,
				false => lo = last.checked_add(1)?,
			}
		}
	}
}

impl Servable {
	/// Every group, for a reader no window narrows.
	const ALL: Self = Self::Run { start: 0, end: None };

	/// No group.
	const NONE: Self = Self::Run { start: 0, end: Some(0) };

	/// Whether these stop short of the whole track past group `key`: a run or window that ends,
	/// a cap, or a gap between `key` and the run reaching past every key. A run with no end
	/// gives a group in or just below it the same successor and live edge the whole track
	/// does.
	fn short(&self, key: u64) -> bool {
		let gap = |from: u64| key.saturating_add(1) < from;
		match self {
			Self::Run { start, end } => end.is_some() || gap(*start),
			Self::Runs(several) => several.cap.is_some() || several.groups.open_from().is_none_or(gap),
		}
	}

	/// Whether group `key` is among these.
	fn contains(&self, key: u64) -> bool {
		match self {
			Self::Run { start, end } => key >= *start && end.is_none_or(|end| key < end),
			Self::Runs(several) => several.cap.is_none_or(|cap| key < cap) && several.groups.contains(key),
		}
	}

	/// The groups `window` reads, searched through `live`, the reader's index of the live
	/// groups, which follows the cover it is searched under.
	fn of(window: &Window, live: &Arc<Live>) -> Self {
		match window.groups() {
			None => Self::ALL,
			Some(groups) => Self::covering(groups.clone(), None, live),
		}
	}

	/// A reader's groups below its exclusive cap, as [`super::resume::Recover::window`] gives
	/// them: below the cap alone while a live join waits on a first group, and every group
	/// without a reader.
	fn within(within: Option<(Option<Cover>, Option<u64>)>, live: &Arc<Live>) -> Self {
		match within {
			Some((Some(groups), cap)) => Self::covering(groups, cap, live),
			Some((None, cap)) => Self::ALL.below(cap),
			None => Self::ALL,
		}
	}

	/// The groups in `groups` below the exclusive `cap`. Only several runs allocate: every
	/// subscriber resolves one, so the common single run stays off the heap.
	fn covering(groups: Cover, cap: Option<u64>, live: &Arc<Live>) -> Self {
		let last = match cap {
			Some(cap) => match cap.checked_sub(1) {
				Some(last) => last,
				None => return Self::NONE,
			},
			None => u64::MAX,
		};
		let (first, more) = {
			let mut runs = groups.runs(0).take_while(|run| *run.start() <= last);
			(runs.next(), runs.next().is_some())
		};
		let Some(first) = first else {
			return Self::NONE;
		};
		if !more {
			return Self::Run {
				start: *first.start(),
				end: (*first.end()).min(last).checked_add(1),
			};
		}
		Self::Runs(Arc::new(Several {
			groups,
			cap,
			live: live.clone(),
		}))
	}

	/// These groups below the exclusive `cap`.
	fn below(&self, cap: Option<u64>) -> Self {
		let Some(cap) = cap else {
			return self.clone();
		};
		match self {
			Self::Run { start, end } => {
				let end = end.map_or(cap, |end| end.min(cap));
				match end > *start {
					true => Self::Run {
						start: *start,
						end: Some(end),
					},
					false => Self::NONE,
				}
			}
			Self::Runs(several) => {
				let cap = several.cap.map_or(cap, |own| own.min(cap));
				Self::covering(several.groups.clone(), Some(cap), &several.live)
			}
		}
	}
}

/// What lies above a key and bounds it, as [`TrackState::drifted_by`] asks for it.
trait Above<'a> {
	/// What [`TrackState::arrival`] finds.
	fn arrival(&mut self) -> Option<&'a Slot>;
	/// What [`TrackState::successor`] finds.
	fn successor(&mut self) -> Option<&'a Slot>;
	/// What [`TrackState::departed_above`] finds below `held`.
	fn departed(&mut self, held: Option<u64>) -> Option<(u64, &'a Departed)>;
}

/// [`Above`] found afresh for one key.
struct Afresh<'a> {
	state: &'a TrackState,
	key: u64,
	servable: &'a Servable,
}

impl<'a> Above<'a> for Afresh<'a> {
	fn arrival(&mut self) -> Option<&'a Slot> {
		self.state.arrival(self.key, self.servable)
	}

	fn successor(&mut self) -> Option<&'a Slot> {
		self.state.successor(self.key, self.servable)
	}

	fn departed(&mut self, held: Option<u64>) -> Option<(u64, &'a Departed)> {
		self.state.departed_above(self.key, self.servable, held)
	}
}

/// What a search found above the key it was asked from, which holds for any key from there up
/// to just below the group it found.
type Seen<T> = Option<(u64, Option<(u64, T)>)>;

/// [`Above`] carried up a walk over keys, lowest first: each group a search found above one key
/// serves every later key below it, so the groups between that bound nothing cost one walk.
struct Walk<'a> {
	state: &'a TrackState,
	servable: &'a Servable,
	/// The key judged now.
	key: u64,
	arrival: Seen<&'a Slot>,
	successor: Seen<&'a Slot>,
	departed: Option<Scanned<'a>>,
}

/// The first departed group a search found above `from`, among those below `until`, the
/// exclusive bound it scanned to, or onward without one.
struct Scanned<'a> {
	from: u64,
	until: Option<u64>,
	found: Option<(u64, &'a Departed)>,
}

impl Walk<'_> {
	/// What `seen` holds for `key`, or what `find` finds afresh from it.
	fn reuse<T: Copy>(seen: &mut Seen<T>, key: u64, find: impl FnOnce() -> Option<(u64, T)>) -> Option<(u64, T)> {
		match *seen {
			Some((from, group)) if from <= key && group.is_none_or(|(start, _)| key < start) => group,
			_ => {
				let group = find();
				*seen = Some((key, group));
				group
			}
		}
	}
}

impl<'a> Above<'a> for Walk<'a> {
	fn arrival(&mut self) -> Option<&'a Slot> {
		let (state, key, servable) = (self.state, self.key, self.servable);
		Self::reuse(&mut self.arrival, key, || {
			state.arrival(key, servable).map(|slot| (slot.group.start, slot))
		})
		.map(|(_, slot)| slot)
	}

	fn successor(&mut self) -> Option<&'a Slot> {
		let (state, key, servable) = (self.state, self.key, self.servable);
		Self::reuse(&mut self.successor, key, || {
			state.successor(key, servable).map(|slot| (slot.group.start, slot))
		})
		.map(|(_, slot)| slot)
	}

	fn departed(&mut self, held: Option<u64>) -> Option<(u64, &'a Departed)> {
		let (state, key, servable) = (self.state, self.key, self.servable);
		if let Some(seen) = &mut self.departed
			&& seen.from <= key
		{
			match seen.found {
				Some((gone, record)) if key < gone => {
					return held.is_none_or(|held| gone < held).then_some((gone, record));
				}
				Some(_) => {}
				// None between `from` and `until`, so only past `until` is new: never past `held`,
				// the group the track holds above `key`, so groups out of reach cost no scan.
				None => {
					let until = seen.until?;
					if held.is_some_and(|held| held <= until) {
						return None;
					}
					seen.from = key;
					seen.until = held;
					seen.found = state.departed_above(until.max(key + 1) - 1, servable, held);
					return seen.found;
				}
			}
		}
		let found = state.departed_above(key, servable, held);
		self.departed = Some(Scanned {
			from: key,
			until: held,
			found,
		});
		found
	}
}

/// The newest servable group that has presented at least one frame.
#[derive(Clone, Copy, PartialEq)]
struct PresentationEdge {
	key: u64,
	/// The slot incarnation this timestamp was read from, so an eviction or a re-served
	/// key between resolving the edge and using it is detectable.
	stamp: u32,
	/// The newest frame this group has presented, not its first. The candidate side of the
	/// comparison is an upper bound on what a group could still reach, so the edge side has
	/// to be the newest content that actually exists, or the two meet and nothing is ever
	/// convicted. Only ever grows as the group fills.
	timestamp: Timestamp,
}

impl PresentationEdge {
	/// Whether a group that can present until `reach` is a full `budget` behind this edge.
	fn behind(&self, reach: Option<Timestamp>, budget: Duration) -> bool {
		reach
			.and_then(|reach| self.timestamp.checked_sub(reach).ok())
			.and_then(|span| Duration::try_from(span).ok())
			.is_some_and(|age| age >= budget)
	}
}

/// What a fold of a reader's handed-out record judges by: the reader's budget, and the groups
/// its ranges hold, `None` while a range is still being placed. A gap no range holds was never
/// judged, so a range added later owes it again (see [`Delivered::fold_below`]).
pub(super) struct FoldTerms {
	pub budget: Budget,
	pub ranges: Option<Cover>,
}

/// The read cursor behind a [`Subscriber`].
struct Cursor {
	state: kio::Consumer<TrackState>,
	/// The track's cache account, handed to each group's [`GroupExpiry`] without locking
	/// `state` per delivery.
	cache: Arc<cache::Track>,
	/// What this cursor admits, counted in its track's [`Admits`], so ingest stops pacing a
	/// group no cursor will pick up.
	counted: admits::Counted,

	subscription: Preferences,
	/// How far `recv_group` took in the track's arrivals, which it owes until handed out.
	index: usize,
	/// Minimum key to return from any `recv` method. Set by `set_range`.
	min_key: u64,
	/// This subscriber's own ranges, resolved. Boxed: every reader embeds a cursor.
	filter: Box<Filter>,
	/// One past the highest key returned by `next_group`.
	/// Used only by that method to skip late arrivals; does not affect `recv_group`.
	next_key: u64,
	/// The absolute arrival index [`Self::late`] has read up to.
	late: usize,
	/// Exclusive upper key bound for `next_group` and `recv_group`. `None` means no
	/// cap. Set by `set_range`;
	/// can be raised, lowered, or unset at any time. Groups at or past the cap stay in
	/// the producer's cache and become eligible again when the cap rises (or is removed).
	/// `Some(0)` is the empty range.
	end_key: Option<u64>,
	/// What this cursor can be served, the only groups its budget's drift is measured within:
	/// its window below its cap, so a range behind the live edge is judged against its own
	/// newest group, and a group in a gap between ranges against nothing. Where it stops short,
	/// the track's max age still judges against the whole track; see [`TrackState::aged_past`].
	servable: Servable,
	/// [`Self::servable`], shared with the groups this cursor hands out so their expiry
	/// measures drift against the same groups after the cap or ranges move, and with its
	/// [`Control`]s, which republish it when they replace the ranges.
	published: kio::Producer<Published>,
	/// This cursor's index of the live groups its servable window covers, kept across every
	/// move of the window, so an edit to the ranges costs the runs it moved.
	live: Arc<Live>,
	/// Groups the drift budget skipped since the count was last drained. Accumulated
	/// here rather than metered in place because the stats scope lives on the owning
	/// [`Subscriber`], which drains this after every read.
	stale: stats::Content,
	/// Groups the seek path has convicted but whose keys no caller has committed
	/// past yet, keyed by key, with the budget that convicted each; see
	/// [`Self::commit_seek_stale`].
	seek_pending: BTreeMap<u64, (stats::Content, Duration)>,
	/// What this cursor handed out, skipped, gave up, and reported.
	record: Record,
	/// The drops a wire publisher forwards, once it first polls for one.
	drops: Option<Box<DropCursor>>,
	/// What this cursor misses and asks fills for, once it first reads.
	misses: Option<Box<miss::Misses>>,
	/// The keys a bounded window owes that the local floor or cap keeps out and the track
	/// cannot prove skipped, asked of fills; see [`Self::ask_kept_out`].
	kept_out: Option<Box<KeptOut>>,
	/// The same for the keys a front's resumed reader owes and asks this route copy about
	/// (see [`Subscriber::ask_unproven`]), apart so neither moves what the other asks.
	routed_out: Option<Box<KeptOut>>,
	/// Behind an [`Ordered`], whose dropped reports are gaps it has yet to return: the runs a
	/// widening took back from them, for it to forget. `None` for a wire publisher, which
	/// told its peer of every drop it reported, for good.
	withdrawn: Option<RangeSet<u64>>,
	/// Read in key order, whatever the subscription's: behind an [`Ordered`], or a front's copy
	/// its key-order reader reads. Its fills then serve the oldest first.
	key_order: bool,
	/// The heads a bounded window asked for, once it first finds a group missing one.
	heads: Option<Box<Heads>>,
	/// The group read that last parked, answered again without the walk until something
	/// it parked on fires, once it first parks.
	idle: Option<Box<idle::Idle<idle::Walk>>>,
	/// [`Self::state`] for [`Self::poll_finished`], which a publisher re-polls on every
	/// wake: one the track has not changed since skips the lock. Made on the first poll.
	finished: Option<Box<kio::Watch<TrackState>>>,
	/// The time starts and live joins this cursor's window waits on that it counts in the
	/// demand's asks.
	asked: Asked,
}

/// What a [`Cursor`] asks fills for of the keys its bounded window owes that its local floor
/// or cap keeps out.
#[derive(Default)]
struct KeptOut {
	/// The keys asked about, as [`Cursor::unproven`] last found them.
	unproven: RangeSet<u64>,
	/// Bumped whenever `unproven` changes, so `misses` judges them again.
	revision: u64,
	/// The window revision and local bounds `unproven` was found under: once they move, what it
	/// asked may no longer be owed (see [`Cursor::let_go_kept_out`]).
	terms: (u64, u64, Option<u64>),
	misses: miss::Misses,
}

/// The time starts and live joins a [`Cursor`] on a received lite-07 copy counts in its
/// track's demand as waiting, each under the budget it waits with (see
/// [`Subscription::asks`] and [`Subscription::joins`]): the session asks its upstream with a
/// range of its own for each, and they leave as the cursor does.
#[derive(Default)]
struct Asked {
	/// The demand counting them, once one is counted.
	subscriptions: Option<SubscriptionsLock>,
	times: Vec<u64>,
	/// The demand's refusals when each of `times` was first counted, so only a refusal since
	/// fails it.
	since: BTreeMap<u64, u64>,
	joins: Vec<JoinAsk>,
}

impl Asked {
	/// Count `times` and `joins` instead of those counted now, each once however many of the
	/// window's ranges wait on it: the demand counts readers, so a count added once is taken
	/// once.
	fn set(&mut self, mut times: Vec<u64>, mut joins: Vec<JoinAsk>, subscriptions: impl FnOnce() -> SubscriptionsLock) {
		// Sorted, so taking duplicates out and diffing against what is counted stay linear past
		// the sort: a copy's readers can wait on thousands of time starts, re-asked on every sync.
		times.sort_unstable();
		times.dedup();
		joins.sort_unstable();
		joins.dedup();
		if times == self.times && joins == self.joins {
			return;
		}
		let subscriptions = self.subscriptions.get_or_insert_with(subscriptions);
		let wakes: Vec<kio::WaiterList> = {
			let mut subs = subscriptions.lock();
			/// Each ask `new` adds (`true`) or `old` lost (`false`), both sorted without duplicates.
			fn changes<T: Copy + Ord>(old: &[T], new: &[T]) -> Vec<(T, bool)> {
				let (mut old, mut new) = (old.iter().peekable(), new.iter().peekable());
				let mut changes = Vec::new();
				loop {
					match (old.peek(), new.peek()) {
						(Some(gone), Some(came)) if gone == came => {
							old.next();
							new.next();
						}
						(Some(gone), Some(came)) if gone < came => {
							changes.push((**gone, false));
							old.next();
						}
						(_, Some(came)) => {
							changes.push((**came, true));
							new.next();
						}
						(Some(gone), None) => {
							changes.push((**gone, false));
							old.next();
						}
						(None, None) => return changes,
					}
				}
			}
			let refusals = subs.refusals();
			let since = &mut self.since;
			let times = changes(&self.times, &times).into_iter().map(|(time, waits)| {
				let at = match waits {
					true => {
						since.insert(time, refusals);
						refusals
					}
					false => since.remove(&time).expect("a counted time"),
				};
				subs.ask(time, at, waits)
			});
			let times: Vec<_> = times.collect();
			let joins = changes(&self.joins, &joins)
				.into_iter()
				.map(|(join, waits)| subs.join(join, waits));
			times.into_iter().chain(joins).collect()
		};
		(self.times, self.joins) = (times, joins);
		for mut wakes in wakes {
			wakes.wake();
		}
	}

	/// Stop counting each time start the upstream refused since it was counted, so counting it
	/// again asks afresh.
	fn forget_refused(&mut self) {
		let Some(subscriptions) = self.subscriptions.clone() else {
			return;
		};
		let times: Vec<u64> = {
			let subs = subscriptions.lock();
			if !subs.has_refusals() {
				return;
			}
			let times = self.times.iter().copied();
			times
				.filter(|time| subs.refusal(*time, self.since[time]).is_none())
				.collect()
		};
		if times.len() < self.times.len() {
			self.set(times, self.joins.clone(), || subscriptions);
		}
	}

	/// Why the upstream refused a time start counted here since it was counted, if it did.
	fn refused(&self) -> Option<Error> {
		let subs = self.subscriptions.as_ref()?.lock();
		if !subs.has_refusals() {
			return None;
		}
		(self.times.iter()).find_map(|time| subs.refusal(*time, self.since[time]))
	}
}

impl Drop for Asked {
	fn drop(&mut self) {
		self.set(Vec::new(), Vec::new(), || {
			unreachable!("nothing counted without a demand")
		});
	}
}

/// A time start a [`Cursor`]'s window looks up through a fill.
struct Lookup {
	time: u64,
	/// The oldest key the fill asks from; a lower one is a new look-up.
	floor: u64,
	stage: Look,
}

/// Where a [`Lookup`] stands. Each way out places the time where the origin would, whatever
/// the cache holds meanwhile: a group whose span decides it is read by the lookup itself (see
/// [`Probe`]).
enum Look {
	/// The fill is out, or `None` with no handler to answer. `below` is the group held just
	/// under the floor when it was asked, the one the floor is past: should the fill find no
	/// group from the floor, that group's span places the time.
	Asked {
		join: Option<fill::Join>,
		below: Option<(u64, group::Handle)>,
	},
	/// Answered by a group starting below the time, or by none above `below`: that group's
	/// span places the time, once it holds a frame past it or ends.
	Placing(Probe),
	/// Taken in. A span asking the same time from the same floor finds it unanswered.
	Done,
}

/// A reader of the group whose span places a looked-up time. It takes each frame as it lands,
/// reading none, so a writer pacing on its readers (see [`group::Producer::poll_ready`]) goes
/// on, and holds the group's End once the cache lets it go.
struct Probe {
	key: u64,
	handle: group::Handle,
	// Its thread-safety proven once here, rather than through every task that holds a cursor.
	reader: crate::util::SendCell<group::Consumer>,
}

impl Probe {
	fn new(key: u64, handle: group::Handle) -> Self {
		let reader = crate::util::SendCell::new(handle.consume());
		Self { key, handle, reader }
	}

	/// Ready with where a range from `time` starts once the group places it, or with the abort
	/// that left where it ends unknown.
	fn poll(&mut self, waiter: &kio::Waiter, time: u64) -> Poll<Result<u64>> {
		while let Poll::Ready(Ok(Some(_))) = self.reader.poll_next_frame(waiter) {}
		ready!(self.handle.poll_past(waiter, time))?;
		Poll::Ready(Ok(reached(self.key, time, self.handle.end())))
	}
}

/// A group a cursor found but has not moved past; see [`Cursor::take`].
pub(super) struct Peeked {
	group: group::Consumer,
	/// How taking it moves the cursor: an arrival read past where it came from, or a
	/// key read past its key.
	arrival: Option<Taken>,
	/// Where it ranks, for a [`Pick::Ranked`] read that found it by rank.
	rank: Option<Rank>,
}

/// Where a group ranks among its subscription's: the priority of the policy it goes out at,
/// then its place in that policy's order ([`crate::priority::in_group`]), greater first.
pub(crate) type Rank = (i8, i64);

/// Which of the groups it holds unread an arrival read hands out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) enum Pick {
	/// The first in the subscription's order.
	Next,
	/// The one ranked highest by the policy it would go out at now: the top of the ranges still
	/// wanting it, past the budgets of those it aged out of.
	Ranked,
}

/// What one walk of a cursor's read came to.
#[allow(
	clippy::large_enum_variant,
	reason = "returned once per walk and taken apart at once, so boxing would only allocate"
)]
enum Walked {
	Found(Peeked),
	/// The feed ended with nothing left to hand out.
	Ended,
	/// The feed ended as the window moved, which may reach what the walk passed or ask a lookup
	/// the read has yet to send: the read starts over.
	Again,
}

impl Walked {
	/// What the read returns, or `None` to start it over.
	fn settled(self) -> Option<Option<Peeked>> {
		match self {
			Self::Found(peeked) => Some(Some(peeked)),
			Self::Ended => Some(None),
			Self::Again => None,
		}
	}
}

/// Where a recv-order candidate came from, which taking it advances past.
#[derive(Clone, Copy)]
enum Taken {
	/// What this cursor owes: an arrival, or what a widening newly covers.
	Owed,
	/// What a fill answered.
	Filled,
	/// A head a bounded window asked for.
	Head,
}

/// The groups a bounded window read missing their head, which it hands out only once a
/// fill answered from their first frame: a whole-group read never starts short.
#[derive(Default)]
struct Heads {
	/// Asked, by key.
	fetching: BTreeMap<u64, Fetching>,
	/// Answered and not handed out yet.
	filled: BTreeMap<u64, group::Consumer>,
}

/// The keys a [`DropCursor`] reports from: a cursor's span, narrowed to its window, and
/// the drift that says which received stale runs settle it.
struct Within<'a> {
	span: ops::Range<u64>,
	window: &'a Window,
	revision: u64,
	drift: Option<&'a Drift>,
}

/// The span, window revision, and the budget and coverage that settle received stale runs
/// (see [`Drift::settles`]) a [`DropCursor`] last scanned the whole span under; between them
/// it folds in only the runs that changed, and what the window gained.
type Scan = (ops::Range<u64>, u64, Option<(Budget, Coverage)>);

/// What a wire publisher's cursor gave up, found as it changes rather than by rescanning
/// the cache on every poll.
struct DropCursor {
	/// What [`Record::pending`] last folded in; see [`Scan`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	scanned: Option<Scan>,
	/// The [`TrackState::drops_changes`] revision [`Record::pending`] folded in.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	seen: u64,
	/// The window's missable groups as of [`Self::scanned`]'s revision, so a window that only grew
	/// since folds in what it gained rather than rescanning the span.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	missable: Option<Cover>,
	/// The corresponding full window, whose keys a declared skip can settle.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	groups: Option<Cover>,
	/// The budget and coverage of the last drift judged, which settle received stale runs
	/// until the next: a queue-only poll judges none, and must not unsettle them.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	drift: Option<(Budget, Coverage)>,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl DropCursor {
	fn new() -> Self {
		Self {
			scanned: None,
			seen: 0,
			missable: None,
			groups: None,
			drift: None,
		}
	}

	/// Record a run this cursor's fills gave up on as a miss, as `hole` says; a reason
	/// already pending, such as the track's own drop, is kept.
	fn give_up(record: &mut Record, run: ops::Range<u64>, hole: Hole) {
		let gaps: Vec<_> = record.pending.gaps(&run).collect();
		for gap in gaps {
			record.pending.insert(gap, Pending::own(hole.clone()));
		}
	}

	/// What a scan of `span` would newly find since the last, when the span is the same and
	/// the window and the reader's coverage only grew: the runs the window gained, and each
	/// received stale run a wider coverage now settles. `None` when anything else moved.
	fn grown(
		&self,
		state: &TrackState,
		window: &Window,
		old_drift: Option<&(Budget, Coverage)>,
		span: &ops::Range<u64>,
	) -> Option<Vec<ops::Range<u64>>> {
		let last = span.end.checked_sub(1).filter(|last| *last >= span.start);
		// A skip proves there is no group below a time anchor, even outside its missable
		// keys, so its scan also depends on the full window.
		let mut grown = Vec::new();
		if let Some(last) = last {
			for (new, old) in [
				(window.groups()?, self.groups.as_ref()?),
				(window.missable_groups()?, self.missable.as_ref()?),
			] {
				if !old.gained(new, span.start, last).is_empty() {
					return None;
				}
				grown.extend(
					new.gained(old, span.start, last)
						.into_iter()
						.map(|run| *run.start()..run.end().saturating_add(1)),
				);
			}
		}
		let settling = match (old_drift, &self.drift) {
			(None, None) => None,
			(Some((old_budget, old)), Some((budget, new))) if old_budget == budget => settling(old, new)?,
			_ => return None,
		};
		// A scan judges a drop at its start within the span, so each one starting where a
		// stale run newly settles is folded in whole. One wholly outside the span is never
		// scanned, so only drops reaching into both are candidates.
		if let Some(settling) = settling {
			let within = settling.start.max(span.start)..settling.end.min(span.end);
			if !within.is_empty() {
				for (run, _) in state.drops.overlapping(&within) {
					let start = run.start.max(span.start);
					if settling.contains(&start) {
						grown.push(start..run.end.min(span.end));
					}
				}
			}
		}
		Some(grown)
	}

	/// The lowest unreported run of `within` given up, now marked reported, with why.
	fn next(
		&mut self,
		record: &mut Record,
		state: &TrackState,
		within: &Within<'_>,
		withdrawable: bool,
	) -> Option<(ops::Range<u64>, Hole)> {
		let (span, window) = (&within.span, within.window);
		// Rescan the span only after the window moves other than by growing, or what settles a
		// stale run does, since out-of-window and unsettling runs were skipped and may be owed
		// now; otherwise fold in only the runs that changed and what the window gained, so a
		// drop costs each cursor the runs it touches, even one that starts a range.
		if let Some(drift) = within.drift {
			self.drift = Some((drift.budget.clone(), drift.coverage.clone()));
		}
		let scan = (span.clone(), within.revision, self.drift.clone());
		let rescan = std::mem::take(&mut record.rescan);
		let grown = match &self.scanned {
			_ if rescan => None,
			Some(scanned) if *scanned == scan => Some(Vec::new()),
			Some((old_span, _, old_drift)) if old_span == span => self.grown(state, window, old_drift.as_ref(), span),
			_ => None,
		};
		self.scanned = Some(scan);
		self.missable = window.missable_groups().cloned();
		self.groups = window.groups().cloned();
		let changed: Vec<ops::Range<u64>> = match grown {
			Some(grown) => state.drops_changes.since(self.seen).chain(grown).collect(),
			None => {
				let received: Vec<_> = record
					.pending
					.iter()
					.filter(|(_, pending)| pending.received)
					.map(|(run, _)| run.clone())
					.collect();
				for run in received {
					record.pending.remove(run);
				}
				vec![span.clone()]
			}
		};
		self.seen = state.drops_changes.revision();
		for changed in changed {
			let changed = changed.start.max(span.start)..changed.end.min(span.end);
			if changed.is_empty() {
				continue;
			}
			let received: Vec<_> = record
				.pending
				.overlapping(&changed)
				.filter(|(_, pending)| pending.received)
				.map(|(run, _)| run.start.max(changed.start)..run.end.min(changed.end))
				.collect();
			for run in received {
				record.pending.remove(run);
			}
			for (dropped, hole) in state.drops.overlapping(&changed) {
				let run = dropped.start.max(changed.start)..dropped.end.min(changed.end);
				// A received stale run that does not settle this reader is unknown to it.
				let settled = match &self.drift {
					Some((budget, coverage)) => settles(budget, coverage, run.start, hole),
					None => hole.stale_budget().is_none(),
				};
				if settled {
					record.pending.insert(
						run,
						Pending {
							hole: hole.clone(),
							received: true,
						},
					);
				}
			}
		}
		while let Some((range, pending)) = record
			.pending
			.iter()
			.next()
			.map(|(range, pending)| (range.clone(), pending.clone()))
		{
			record.pending.remove(range.clone());
			// A received run the track has since forgotten, shed or superseded, is unknown
			// again: only the part the track still holds as it was folded in is owed.
			let range = match pending.received {
				true => {
					let Some((held, _)) = state.drops.overlapping(&range).find(|(_, hole)| **hole == pending.hole)
					else {
						continue;
					};
					let held = range.start.max(held.start)..range.end.min(held.end);
					if held.end < range.end {
						record.pending.insert(held.end..range.end, pending.clone());
					}
					held
				}
				false => range,
			};
			// Only what this subscriber asked for is owed: the first run of its ranges in it,
			// the rest of the range waiting its turn.
			let from = range.start.max(span.start);
			let end = range.end.min(span.end);
			let clipped = match pending.hole {
				Hole::Skip => window.clip(from..end),
				_ => window.clip_missable(from..end),
			};
			let Some(clipped) = clipped else {
				continue;
			};
			if clipped.end < range.end {
				record.pending.insert(clipped.end..range.end, pending.clone());
			}
			if let Some(gap) = record.report(clipped, &pending.hole, withdrawable) {
				if gap.end < range.end {
					record.pending.insert(gap.end..range.end, pending.clone());
				}
				return Some((gap, pending.hole));
			}
		}
		None
	}
}

/// What changed in a cursor's ranges since its window resolved them.
enum Change {
	/// The ranges keyed so, each as it stands now: `None` for one retired.
	Edit(Vec<(u64, Option<Range>)>),
	/// Every range, in key order, when the changes are no longer known one by one.
	All(Vec<(u64, Range)>),
}

/// The join tick each live join range in `prefs` keyed `keys` was added at: see
/// [`demand::Prefs::since`].
fn since_of(prefs: &demand::Prefs, keys: impl IntoIterator<Item = u64>) -> BTreeMap<u64, Joining> {
	keys.into_iter().map(|key| (key, prefs.joining(key))).collect()
}

/// The capacity, in keys, a reader keeps in [`Filter::arrived`] between arrival walks.
const ARRIVED_KEPT: usize = 4;

/// A cursor's own ranges, resolved, and what keeps them current.
struct Filter {
	/// Only the groups in it are read.
	window: Window,
	/// The [`Preferences::ranges_revision`] the window was resolved from.
	resolved: u64,
	/// Bumped whenever the window moves, so the drop scan knows to look again.
	revision: u64,
	/// Why the ranges can't be served here: a time anchor on an untimed track.
	refused: Option<Error>,
	/// The window was left as it was by a refused change, so the next one resolves every range.
	stale: bool,
	/// What the arrival walk reads: the window from the floor, below the cap. The walk
	/// passes a group outside it holding nothing, so widening it re-scans the cache.
	admitted: Admitted,
	/// The floor, [`Self::revision`], and cap [`Self::admitted`] was taken at.
	admitted_at: Option<(u64, u64, Option<u64>)>,
	/// What the arrival read holds unread: the arrivals it took in and not handed out yet,
	/// and the spans a widening newly covers, from the ranges, the floor, the cap, or the
	/// budget. Scanned in the cache in the subscription's order, so each cached group in
	/// them is visited once.
	owed: RangeInclusiveSet<u64>,
	/// The keys the arrival walk just took in, until [`Cursor::owe_arrivals`] owes them.
	/// Empty between reads, and kept at up to [`ARRIVED_KEPT`] keys of capacity so a wake
	/// taking in a few groups allocates nothing.
	arrived: Vec<u64>,
	/// The time starts [`Self::window`] looks up from the track's history, each asked once.
	lookups: Vec<Lookup>,
	/// Whether the window is a fetch, as of [`Self::resolved`]; see [`demand::Prefs::fetches`].
	fetch: bool,
}

impl Cursor {
	/// A cursor reading `state` by `subscription`, counted for a reader of `front` if one's.
	fn new(state: kio::Consumer<TrackState>, subscription: Preferences, front: Option<Front>) -> Self {
		// The ranges floor the cursor, raised for a live join by its lag, and the budget
		// picks where above it to start, timed or not: delivery skips the cached groups it
		// already judges stale, on whichever clock convicts them.
		if subscription.read().joins_live() {
			TrackState::ask(state.read(), Ask::Join);
		}
		let (filter, cache) = {
			let preferences = subscription.read();
			let ranges_revision = preferences.revision;
			let state = state.read();
			let since = since_of(&preferences, preferences.ranges().map(|(key, _)| key));
			let window = Window::keyed_since(
				preferences.ranges(),
				|key| since.get(&key).copied().unwrap_or_default(),
				state.latest_live(),
				&*state,
			);
			let filter = Filter {
				window,
				fetch: preferences.fetches(),
				resolved: ranges_revision,
				revision: 0,
				stale: false,
				refused: None,
				admitted: Admitted::default(),
				admitted_at: None,
				owed: RangeInclusiveSet::new(),
				arrived: Vec::new(),
				lookups: Vec::new(),
			};
			(filter, state.cache.clone())
		};
		let live = Arc::<Live>::default();
		let published = Published::new(
			Servable::of(&filter.window, &live),
			filter.window.budget(),
			filter.resolved,
			None,
		);
		let counted = admits::Counted::new(
			cache.clone(),
			Admitted::new(&filter.window, filter.window.floor().unwrap_or(0), None),
			front,
		);
		let mut cursor = Self {
			state,
			cache,
			counted,
			subscription,
			min_key: 0,
			filter: Box::new(filter),
			index: 0,
			next_key: 0,
			late: 0,
			end_key: None,
			// Uncapped, the servable groups are the window's.
			servable: published.servable.clone(),
			published: kio::Producer::new(published),
			live,
			stale: stats::Content::default(),
			seek_pending: BTreeMap::new(),
			record: Record::default(),
			drops: None,
			misses: None,
			kept_out: None,
			routed_out: None,
			withdrawn: None,
			key_order: false,
			heads: None,
			idle: None,
			finished: None,
			asked: Asked::default(),
		};
		cursor.ask();
		cursor
	}

	/// The next run given up, judging the live edge first only when `probe`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_drop(&mut self, probe: bool, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		// What the group read walks, which this poll may move outside that read.
		let walks = (self.filter.revision, self.fill_view());
		self.sync();
		if self.drops.is_none() {
			self.drops = Some(Box::new(DropCursor::new()));
			if let Some(misses) = &self.misses {
				for run in misses.given_up().iter() {
					for skipped in misses.skipped().overlapping(run) {
						let skipped = skipped.start.max(run.start)..skipped.end.min(run.end);
						DropCursor::give_up(&mut self.record, skipped, Hole::Skip);
					}
					for missed in misses.skipped().gaps(run) {
						DropCursor::give_up(&mut self.record, missed, Hole::missed(None));
					}
				}
			}
		}
		let mut judged = None;
		if probe
			&& self.filter.refused.is_none()
			&& let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter)
		{
			// From where the reader reads next: an ordered one asks nothing below what it took.
			let from = self.next_key.max(self.floor());
			self.probe(from, &drift, waiter);
			judged = Some(drift);
		}
		// The window settled, or a fill was asked or answered, on this poll's waiter rather
		// than the one the group read parked on: that read, and every gate it nests in, reads
		// again.
		if (self.filter.revision, self.fill_view()) != walks {
			idle::Idle::reopen(&mut self.idle);
		}
		// A cap at or below the floor leaves nothing to report, not a reversed span.
		let floor = self.floor();
		let within = Within {
			span: floor..self.end_key.unwrap_or(u64::MAX).max(floor),
			window: &self.filter.window,
			revision: self.filter.revision,
			drift: judged.as_ref(),
		};
		let drops = match &mut self.drops {
			Some(drops) => drops,
			None => self.drops.insert(Box::new(DropCursor::new())),
		};
		let record = &mut self.record;
		let withdrawable = self.withdrawn.is_some();
		let next = match self.state.poll(waiter, |state| {
			drops
				.next(record, state, &within, withdrawable)
				.map_or(Poll::Pending, Poll::Ready)
		}) {
			Poll::Ready(Ok(range)) => Poll::Ready(range),
			Poll::Ready(Err(state)) => drops
				.next(record, &state, &within, withdrawable)
				.map_or(Poll::Pending, Poll::Ready),
			Poll::Pending => Poll::Pending,
		};
		if let Poll::Ready((ref gap, Hole::Skip)) = next
			&& let Some(misses) = &mut self.misses
			&& self.record.delivered.covers(gap.clone())
		{
			misses.forget(gap.clone());
		}
		next
	}

	/// The keys that landed in this cursor's window since it last looked, below `below`: a key
	/// cursor already read past them, so it never hands them out.
	fn late(&mut self, below: u64) -> Vec<u64> {
		let state = self.state.read();
		let from = self.late;
		self.late = state.next_arrival;
		state
			.arrivals_from(from)
			.map(|entry| entry.key)
			.filter(|key| *key < below && self.filter.window.contains(*key))
			.collect()
	}

	/// Count what this cursor admits in its track's [`Admits`]: its window from its floor,
	/// below its cap, and in key order from where it reads next, since it passes what lies
	/// below that.
	fn count_admitted(&mut self) {
		let floor = match self.key_order {
			true => self.floor().max(self.next_key),
			false => self.floor(),
		};
		self.counted
			.set(Admitted::new(&self.filter.window, floor, self.end_key));
	}

	/// Resolve [`Self::servable`] again once the window, floor, or cap moved, and publish it
	/// to the groups already handed out and what it admits to the track. Costs the ranges,
	/// never the cache.
	fn update_servable(&mut self) {
		// A moved window or cap notifies nothing this cursor parked on.
		idle::Idle::disarm(&mut self.idle);
		self.count_admitted();
		let runs = Servable::of(&self.filter.window, &self.live);
		let budget = self.filter.window.budget();
		let (revision, cap) = (self.filter.resolved, self.end_key);
		self.servable = runs.below(cap);
		let next = |current: &Published| {
			// Ranges a `Control` republished past this window stay until this cursor syncs
			// to them; the cap is this cursor's own.
			let (runs, budget) = match current.revision > revision {
				true => (current.runs.clone(), current.budget.clone()),
				false => (runs.clone(), budget.clone()),
			};
			let next = Published::new(runs, budget, revision.max(current.revision), cap);
			(next != *current).then_some(next)
		};
		// A no-op write is skipped: every handed-out group's expiry watches the channel.
		if next(&self.published.read()).is_none() {
			return;
		}
		if let Ok(mut current) = self.published.write()
			&& let Some(next) = next(&current)
		{
			*current = next;
		}
	}

	/// Bring [`Self::window`] up to date: the ranges the subscriber changed resolved, placing
	/// live joins behind the latest group then, and settled as the groups it waits on arrive,
	/// and count the time starts it still waits on in the demand's asks. Returns whether the
	/// window moved.
	fn sync(&mut self) -> bool {
		let resolved = self.filter.resolved;
		let moved = self.sync_window();
		// Ranges resolved afresh ask afresh, even before the reads took an earlier refusal.
		if self.filter.resolved != resolved {
			self.asked.forget_refused();
		}
		self.ask();
		moved
	}

	/// Count the time starts and live joins the window waits on in the demand's asks, on a
	/// received lite-07 copy, whose session asks its upstream to place each (see [`Asked`]).
	fn ask(&mut self) {
		let window = &self.filter.window;
		let mut times = window.asks().peekable();
		let mut joins = window.joins().peekable();
		if times.peek().is_none()
			&& joins.peek().is_none()
			&& self.asked.times.is_empty()
			&& self.asked.joins.is_empty()
		{
			return;
		}
		let state = self.state.read();
		// A failed read waits on no time start until its ranges change.
		let times = match state.anchors == Anchors::Wire && self.filter.refused.is_none() {
			true => times.collect(),
			false => Vec::new(),
		};
		let bound = state.demand_bound();
		let joins = match Holdings::answers_joins(&*state) {
			true => (joins.map(|(min, end, budget, since)| JoinAsk {
				min,
				end,
				budget: clamp_max_delay(budget, bound),
				since,
			}))
			.collect(),
			false => Vec::new(),
		};
		let subscriptions = state.subscriptions.clone();
		// Released first, so the two locks never nest.
		drop(state);
		self.asked.set(times, joins.clone(), || subscriptions.clone());
		// The upstream refused to place one: the reads fail with its error, as a refused
		// lookup's do, and a later reader asks again.
		if let Some(err) = self.asked.refused() {
			(self.filter.refused, self.filter.stale) = (Some(err), true);
			self.asked.set(Vec::new(), joins, || subscriptions);
		}
	}

	/// [`Self::sync`] without the asks. Returns whether the window moved.
	fn sync_window(&mut self) -> bool {
		let changed = {
			let preferences = self.subscription.read();
			(preferences.revision != self.filter.resolved).then(|| {
				let keys = match self.filter.stale {
					true => None,
					false => match preferences.changes(self.filter.resolved) {
						demand::Changes::Keys(keys) => Some(keys),
						demand::Changes::Overflowed => {
							let (ranges, joining) = self.filter.window.ranges();
							Some(preferences.differ(ranges, joining))
						}
						demand::Changes::Restated => None,
					},
				};
				let change = match keys {
					Some(keys) => Change::Edit(keys.into_iter().map(|key| (key, preferences.range(key))).collect()),
					None => Change::All(preferences.ranges().collect()),
				};
				let keys = match &change {
					Change::Edit(changes) => changes.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
					Change::All(ranges) => ranges.iter().map(|(key, _)| *key).collect(),
				};
				self.filter.fetch = preferences.fetches();
				(preferences.revision, change, since_of(&preferences, keys))
			})
		};
		// A settled window has nothing to read from the track, whose lock every subscriber
		// of it takes.
		if changed.is_none() && self.filter.window.is_settled() {
			return false;
		}
		let state = self.state.read();
		let holdings = &*state;
		let moved = match changed {
			Some((revision, change, since)) => {
				let since = |key: u64| since.get(&key).copied().unwrap_or_default();
				self.filter.resolved = revision;
				match change {
					Change::Edit(changes) => {
						let added: Vec<(u64, Range)> = changes
							.iter()
							.filter_map(|(key, range)| Some((*key, (*range)?)))
							.collect();
						self.filter.window.edit_since(
							changes.iter().map(|(key, _)| *key),
							&added,
							since,
							state.latest_live(),
							holdings,
						);
						// A time looked up and answered is asked again for a range that names it anew.
						self.filter.lookups.retain(|lookup| {
							matches!(lookup.stage, Look::Asked { join: Some(_), .. } | Look::Placing(_))
						});
					}
					Change::All(ranges) => {
						self.filter.window = Window::keyed_since(ranges, since, state.latest_live(), holdings);
						self.filter.lookups.clear();
					}
				}
				// A refused lookup's ranges resolved afresh, so the reads go on.
				(self.filter.refused, self.filter.stale) = (None, false);
				true
			}
			None if self.filter.window.is_settled() => false,
			// The live feed had no group when the ranges resolved, so the newest one then was
			// the first to arrive, or the newest once it went live, however many have arrived
			// or left since. A live join not yet started reaches back by its lag.
			None if self.filter.window.is_pending() => self.filter.window.settle(state.first_live(), holdings),
			// A live join waiting on a group to measure the live edge by has not started either.
			None => self.filter.window.settle(state.latest_live(), holdings),
		};
		drop(state);
		if moved {
			self.window_moved();
		}
		moved
	}

	/// Take in a window that moved: what a fold counted as handed out before any range held it,
	/// the ranges placed so far now owe, even while another still waits on its anchor, and the
	/// reads resolve against the new ranges.
	fn window_moved(&mut self) {
		self.record.delivered.reopen(self.filter.window.held());
		self.filter.revision += 1;
		self.update_servable();
	}

	/// Settle a parked read's window on the groups that arrived since: a window waiting on a
	/// group parks on the track, which every arrival wakes. Returns whether the window
	/// moved, so the read goes again rather than parking.
	fn watch_time(&mut self) -> bool {
		if self.filter.window.is_settled() || self.filter.refused.is_some() {
			return false;
		}
		self.sync()
	}

	/// The lowest group this cursor reads: its own floor, raised to its window's.
	fn floor(&self) -> u64 {
		self.min_key.max(self.filter.window.floor().unwrap_or(0))
	}

	/// Whether a bounded window has nothing left to deliver: every group in its ranges was
	/// handed out, dropped, skipped as stale, or given up as unfillable (see [`Self::accounts`]).
	fn is_exhausted(&mut self, waiter: &kio::Waiter) -> bool {
		let window = &self.filter.window;
		let Some(end) = window.end() else {
			return false;
		};
		let gaps: Vec<ops::Range<u64>> = window
			.runs(window.floor().unwrap_or(0))
			.take_while(|run| *run.start() < end)
			.flat_map(|run| {
				let run = *run.start()..run.end().checked_add(1).map_or(end, |next| next.min(end));
				self.record.delivered.gaps(run)
			})
			.collect();
		self.accounts(&gaps, waiter)
	}

	/// Whether this cursor accounts for every key of `gaps` it did not hand out itself: each
	/// was dropped, skipped as stale, or given up as unfillable, or lies outside its window,
	/// which it never reads. An open window, or one with a fill still out, accounts for nothing
	/// yet, and a key the local floor or cap keeps out stays owed, since a reader may lower or
	/// raise them again, until the track proves it gone. One it cannot prove is asked of a fill
	/// (see [`Self::ask_kept_out`]), parking `waiter` on the answer.
	fn accounts(&mut self, gaps: &[ops::Range<u64>], waiter: &kio::Waiter) -> bool {
		match self.unproven(gaps) {
			Some(unproven) => self.ask_kept_out(unproven, waiter),
			None => false,
		}
	}

	/// The keys of `gaps` the local floor or cap keeps out that nothing accounts for, once
	/// every other key of them is: `None` while one this cursor reads is not. A key its
	/// publisher has yet to produce, skip, or drop is not accounted for, on a copy or on the
	/// track's own publisher alike, since that publisher may still create it.
	fn unproven(&self, gaps: &[ops::Range<u64>]) -> Option<RangeSet<u64>> {
		let window = &self.filter.window;
		let end = window.end().filter(|_| !window.is_pending() && !self.awaits_fill())?;
		let given_up = self.misses.as_ref().map(|misses| misses.given_up());
		let coverage = self.coverage();
		let state = self.state.read();
		if state.awaits_time_answer(window) {
			return None;
		}
		let budget = window.budget().clamped(state.max_age_bound());
		let mut unproven = RangeSet::new();
		let mut accounted = |gap: ops::Range<u64>| {
			let mut left = RangeSet::new();
			left.insert(gap.clone());
			for run in self.record.written_off.overlapping(&gap) {
				left.remove(run.clone());
			}
			if let Some(given_up) = given_up {
				for run in given_up.overlapping(&gap) {
					left.remove(run.clone());
				}
			}
			// A received stale run that does not settle this reader is unknown to it, so it
			// still wants those groups.
			for (run, _) in state
				.drops
				.overlapping(&gap)
				.filter(|(run, hole)| settles(&budget, &coverage, run.start.max(gap.start), hole))
			{
				left.remove(run.clone());
			}
			for key in self.seek_pending.range(gap).map(|(key, _)| *key) {
				left.remove(key..key + 1);
			}
			for open in left.iter().flat_map(|open| state.outside_spans(open.clone())) {
				let read = open.start.max(self.min_key)..open.end.min(self.end_key.unwrap_or(u64::MAX));
				if !read.is_empty() {
					return false;
				}
				unproven.insert(open.clone());
			}
			true
		};
		gaps.iter()
			.flat_map(|gap| {
				let gap_end = gap.end.min(end);
				window
					.runs(gap.start)
					.take_while(move |run| *run.start() < gap_end)
					.map(move |run| (*run.start()).max(gap.start)..run.end().saturating_add(1).min(gap_end))
			})
			.flat_map(|gap| self.record.delivered.gaps(gap))
			.all(&mut accounted)
			.then_some(unproven)
	}

	/// Whether nothing of `unproven`, the kept-out keys [`Self::unproven`] found, is still owed:
	/// each was given up as unfillable or stale, as a read under a lowered floor or raised cap
	/// would give it up. The rest is judged as a miss, as for any key the cache cannot answer:
	/// once the feed is past it, a fill asks upstream, whose skip accounts for it. A track that
	/// forgot a skip it was told, as its expiry window does, so asks again rather than keep it.
	/// A group answered stays owed until the floor or cap admits it.
	fn ask_kept_out(&mut self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> bool {
		if unproven.is_empty() && self.kept_out.is_none() {
			return true;
		}
		let mut kept = self.kept_out.take().unwrap_or_default();
		let settled = self.judge_unproven(&mut kept, unproven, waiter);
		// Nothing left to prove holds nothing to remember.
		if !(settled && kept.unproven.is_empty()) {
			self.kept_out = Some(kept);
		}
		settled
	}

	/// Let go of the kept-out keys asked about under a window or local bounds that have moved
	/// since, withdrawing the fills nobody else waits on: what is still owed is found and asked
	/// again once the read would otherwise end, and a window no longer bounded owes none.
	fn let_go_kept_out(&mut self) {
		let terms = self.kept_terms();
		for slot in [&mut self.kept_out, &mut self.routed_out] {
			if slot.as_ref().is_some_and(|kept| kept.terms != terms) {
				*slot = None;
			}
		}
	}

	/// What [`KeptOut::terms`] records.
	fn kept_terms(&self) -> (u64, u64, Option<u64>) {
		(self.filter.revision, self.min_key, self.end_key)
	}

	/// Judge `unproven` as misses of `kept`, asking fills for what the feed no longer
	/// delivers, and return whether `kept` gave up every key of it with nothing still asked.
	fn judge_unproven(&mut self, kept: &mut KeptOut, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> bool {
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter) else {
			return false;
		};
		kept.terms = self.kept_terms();
		if kept.unproven != unproven {
			kept.unproven = unproven;
			kept.revision += 1;
		}
		let id = (0, kept.revision, None);
		let owed = &kept.unproven;
		let target = |span: ops::RangeInclusive<u64>| -> RangeInclusiveSet<u64> {
			let span = *span.start()..span.end().saturating_add(1);
			owed.overlapping(&span)
				.map(|run| run.start.max(span.start)..=(run.end.min(span.end) - 1))
				.collect()
		};
		let misses = &mut kept.misses;
		// A wider budget asks again what a narrower one gave up as stale.
		for run in misses.retake(&drift).iter() {
			misses.reopen(run.clone());
		}
		misses.retain(id, None, || target(0..=u64::MAX - 1));
		// What it gives up is never read, so never reported as dropped.
		let mut given_up = Vec::new();
		let window = &self.filter.window;
		let asks = misses.judge(
			&self.state.read(),
			id,
			None,
			window.named(),
			window.end().map(|end| miss::Bound {
				end,
				fetch: self.filter.fetch,
			}),
			target,
			&self.record.delivered,
			&drift,
			&mut given_up,
			waiter,
		);
		misses.chase(
			&self.state,
			&asks,
			|| asking(&self.subscription, self.key_order),
			&drift,
			self.record.owes(),
			&mut given_up,
			waiter,
		);
		// A group answered is held by the cache, where it stays owed, not by this reader.
		misses.let_go_filled();
		!misses.is_waiting() && owed.iter().all(|run| misses.given_up().gaps(run).next().is_none())
	}

	/// Whether group `key`, at or above [`Self::floor`], is one this cursor reads now:
	/// in its window and below its cap. One that isn't may be later.
	fn admits(&self, key: u64) -> bool {
		super::subscription::before_end(key, self.end_key) && self.filter.window.contains(key)
	}

	/// [`Filter::owed`] as of `admitted`: what was owed and what the walk newly reads since
	/// [`Filter::admitted`] was taken, both cut to `admitted`. Costs every run of both.
	fn owed(&self, admitted: &Admitted) -> RangeInclusiveSet<u64> {
		// Nothing is owed before the walk first reads: it starts at the oldest arrival.
		if self.filter.admitted_at.is_none() {
			return RangeInclusiveSet::new();
		}
		let mut owed = RangeInclusiveSet::new();
		for run in admitted.runs() {
			let mut from = Some(*run.start());
			for held in self.filter.admitted.overlapping(run.clone()) {
				if let Some(gap) = from.filter(|from| from < held.start()) {
					owed.insert(gap..=*held.start() - 1);
				}
				from = held.end().checked_add(1);
			}
			if let Some(gap) = from.filter(|from| from <= run.end()) {
				owed.insert(gap..=*run.end());
			}
			for span in self.filter.owed.overlapping(&run) {
				owed.insert((*span.start()).max(*run.start())..=(*span.end()).min(*run.end()));
			}
		}
		owed
	}

	/// Take in a move of the floor, the ranges, or the cap: whatever it newly admits is
	/// owed. Costs the ranges, never the cache, and only when one moved: what they gain is
	/// owed only where the cache holds a group now, the only place a scan finds one, and
	/// what they lose is cut only from what is owed.
	fn admit(&mut self) {
		let at = (self.floor(), self.filter.revision, self.end_key);
		if self.filter.admitted_at == Some(at) {
			return;
		}
		// The arrival walk reads the window from the floor.
		let admitted = Admitted::new(&self.filter.window, self.floor(), self.end_key);
		let moved = self.filter.admitted_at.and_then(|_| {
			let cached = {
				let state = self.state.read();
				state
					.lookup
					.first_key_value()
					.map(|(first, _)| *first)
					.zip(state.lookup.last_key_value().map(|(last, _)| *last))
			};
			let gained = match cached {
				Some((first, last)) => admitted.gained(&self.filter.admitted, first, last)?,
				None => admitted.gained(&self.filter.admitted, 1, 0)?,
			};
			let owed = self
				.filter
				.owed
				.first()
				.map(|run| *run.start())
				.zip(self.filter.owed.last().map(|run| *run.end()));
			let lost = match owed {
				Some((first, last)) => self.filter.admitted.gained(&admitted, first, last)?,
				None => Vec::new(),
			};
			Some((gained, lost))
		});
		match moved {
			Some((gained, lost)) => {
				for run in lost {
					self.filter.owed.remove(run);
				}
				for run in gained {
					self.filter.owed.insert(run);
				}
			}
			None => self.filter.owed = self.owed(&admitted),
		}
		self.filter.admitted = admitted;
		self.filter.admitted_at = Some(at);
	}

	/// Move each group written off as stale that nothing can offer again, since its group
	/// left the cache or was judged at the bound, into `taken`, which compacts what it
	/// accounts for below its floor. Only a group a wider budget may still offer stays
	/// written off, so the write-offs never outnumber the stale skips the cache holds.
	fn retire_written_off(&mut self) {
		// Only a released key can settle: every other write-off is still skipped. Taken even
		// with nothing written off, so the released keys never pile up.
		let released = self.record.skipped.take_released();
		// Most cursors never write a group off, and this runs on every hand-out.
		if self.record.written_off.is_empty() || released.is_empty() {
			return;
		}
		// By run, so a long stale run costs one lookup rather than one per group.
		let mut settled: Vec<ops::Range<u64>> = Vec::new();
		for released in released.iter() {
			let span = *released.start()..released.end().saturating_add(1);
			for run in self.record.written_off.overlapping(&span) {
				let (start, end) = (run.start.max(span.start), run.end.min(span.end));
				if start < end {
					let gaps = self.record.skipped.gaps(start..=end - 1);
					settled.extend(gaps.into_iter().map(|gap| *gap.start()..gap.end() + 1));
				}
			}
		}
		for run in settled {
			self.record.written_off.remove(run.clone());
			self.record.delivered.insert_run(run);
		}
	}

	/// The next cached group still owed in `order`; see [`Self::first_owed`].
	fn next_owed(&mut self, order: Order) -> Option<group::Handle> {
		self.first_owed(order == Order::Ascending)
	}

	/// The lowest cached group still owed, or with `ascending` false the highest, consuming
	/// the spans scanned on the way: only one the arrivals could have delivered, never
	/// fetched backfill or a withheld group. The group itself stays owed until
	/// [`Self::advance_arrival`] takes it, so a peek keeps it.
	fn first_owed(&mut self, ascending: bool) -> Option<group::Handle> {
		if self.filter.owed.is_empty() {
			return None;
		}
		let state = self.state.read();
		// Nothing is read from the cache now, so leave what is owed until it is.
		if !state.serves_bounded(&self.filter.window) {
			return None;
		}
		loop {
			let run = match ascending {
				true => self.filter.owed.first(),
				false => self.filter.owed.last(),
			}
			.cloned()?;
			let mut slots = state.lookup.range(run.clone()).map(|(_, slot)| slot);
			let found = match ascending {
				true => slots.find(|slot| slot.is_walked()),
				false => slots.rev().find(|slot| slot.is_walked()),
			}
			.map(Slot::serving);
			// What it passes over abandoned before it went out is lost to the cache, so a miss
			// to judge again.
			let mut pass = |span: ops::RangeInclusive<u64>| {
				if let Some(misses) = &mut self.misses {
					for (&key, _) in state.lookup.range(span.clone()).filter(|(_, slot)| slot.is_abandoned()) {
						misses.reopen(key..key.saturating_add(1));
					}
				}
				self.filter.owed.remove(span);
			};
			let Some(group) = found else {
				pass(run);
				continue;
			};
			let scanned = match ascending {
				true => group.start.checked_sub(1).map(|below| *run.start()..=below),
				false => group.start.checked_add(1).map(|above| above..=*run.end()),
			};
			if let Some(scanned) = scanned.filter(|scanned| !scanned.is_empty()) {
				pass(scanned);
			}
			return Some(group.clone());
		}
	}

	/// The group this arrival read holds unread, owed and cached, answered by a fill, or a head
	/// answered, that ranks highest by the policy it would go out at now, with where it came
	/// from and its rank. Within one range's run its groups rank in that range's order, so the
	/// first one there the range still wants ranks highest among them; the best of those, one
	/// per range, is the best of all. `None` when no range wants any it holds.
	#[cfg(feature = "async")]
	fn best_unread(&self, drift: &Drift) -> Option<(group::Consumer, Taken, Rank)> {
		let state = self.state.read();
		let owed = state.serves_bounded(&self.filter.window);
		let mut best: Option<(u64, Taken, Rank)> = None;
		for (range, run) in self.filter.window.reads() {
			let policy = range.policy();
			let budget = clamp_max_delay(range.budget(), drift.bound);
			let wants = |key: u64| !state.is_stale(key, &drift.edge, budget);
			let ascending = policy.order == Order::Ascending;
			let Some((key, taken)) = self.first_unread(&state, owed, run, ascending, wants) else {
				continue;
			};
			let rank = (policy.priority, crate::priority::in_group(key, 0, policy.order));
			if best.is_none_or(|(_, _, best)| rank > best) {
				best = Some((key, taken, rank));
			}
		}
		let (key, taken, rank) = best?;
		let consumer = match taken {
			Taken::Owed | Taken::Filled => state.lookup.get(&key)?.serving().consume(),
			Taken::Head => self.heads.as_ref()?.filled.get(&key)?.clone(),
		};
		Some((consumer, taken, rank))
	}

	/// The first group in `run`, ascending or not, this arrival read holds unread that `wants`
	/// takes: owed and cached when `owed` (the cache serves the window), answered by a fill,
	/// or a head answered. Costs the groups it passes, which a backlog `wants` passes over
	/// bounds, as the cache does.
	#[cfg(feature = "async")]
	fn first_unread(
		&self,
		state: &TrackState,
		owed: bool,
		run: ops::RangeInclusive<u64>,
		ascending: bool,
		wants: impl Fn(u64) -> bool,
	) -> Option<(u64, Taken)> {
		let owed_keys = owed
			.then(|| {
				let runs = self.filter.owed.overlapping(&run);
				let clip =
					|owed: &ops::RangeInclusive<u64>| (*owed.start()).max(*run.start())..=(*owed.end()).min(*run.end());
				let keys: Box<dyn Iterator<Item = u64>> = match ascending {
					true => Box::new(runs.flat_map(move |owed| {
						state
							.lookup
							.range(clip(owed))
							.filter(|(_, slot)| slot.is_walked())
							.map(|(key, _)| *key)
					})),
					false => Box::new(runs.rev().flat_map(move |owed| {
						(state.lookup.range(clip(owed)).rev())
							.filter(|(_, slot)| slot.is_walked())
							.map(|(key, _)| *key)
					})),
				};
				keys
			})
			.into_iter()
			.flatten()
			.map(|key| (key, Taken::Owed));
		let filled = (self.misses.as_ref())
			.map(|misses| misses.filled_in(run.clone()))
			.into_iter()
			.flatten();
		let filled: Box<dyn Iterator<Item = u64> + '_> = match ascending {
			true => Box::new(filled),
			false => Box::new(filled.rev()),
		};
		let filled = (filled.filter(|key| state.lookup.get(key).is_some_and(|slot| slot.serves_end())))
			.map(|key| (key, Taken::Filled));
		let heads = (self.heads.as_ref())
			.map(|heads| heads.filled.range(run.clone()).map(|(key, _)| *key))
			.into_iter()
			.flatten();
		let heads: Box<dyn Iterator<Item = u64> + '_> = match ascending {
			true => Box::new(heads),
			false => Box::new(heads.rev()),
		};
		let heads = heads.map(|key| (key, Taken::Head));
		// Each source's first that `wants` takes, then the first of those in the run's order.
		// Newest first too, one stale is no proof the older are: groups arriving out of order age
		// by their own successors.
		let first = |mut source: Box<dyn Iterator<Item = (u64, Taken)> + '_>| -> Option<(u64, Taken)> {
			source.find(|(key, _)| wants(*key))
		};
		[
			first(Box::new(owed_keys)),
			first(Box::new(filled)),
			first(Box::new(heads)),
		]
		.into_iter()
		.flatten()
		.reduce(|first, next| match ascending == (next.0 < first.0) {
			true => next,
			false => first,
		})
	}

	/// The lowest group at or above `from` this arrival read holds unread: owed and cached,
	/// answered by a fill, or a head answered. Costs the owed runs up to it.
	fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
		let state = self.state.read();
		let owed = (self.filter.owed.overlapping(&(from..=u64::MAX))).find_map(|run| {
			let mut slots = state.lookup.range((*run.start()).max(from)..=*run.end());
			slots.find(|(_, slot)| slot.is_walked()).map(|(_, slot)| slot.serving())
		});
		// An answered group evicted or aborted since is passed over, as `next_filled` prunes it.
		let filled = (self.misses.as_ref()).and_then(|misses| {
			misses.filled_from(from).find_map(|key| {
				state
					.lookup
					.get(&key)
					.filter(|slot| slot.serves_end())
					.map(Slot::serving)
			})
		});
		let lowest = [owed, filled]
			.into_iter()
			.flatten()
			.min_by_key(|group| group.start)
			.map(|group| group.consume());
		drop(state);
		let head = self
			.heads
			.as_ref()
			.and_then(|heads| heads.filled.range(from..).next().map(|(_, group)| group.clone()));
		[lowest, head].into_iter().flatten().min_by_key(|group| group.start)
	}

	/// Record `key` as skipped stale under `budget`, so a wider one owes it again.
	fn skip(&mut self, key: u64, budget: Duration) {
		self.record.skipped.insert(key, budget);
		self.prune_skipped();
	}

	/// Forget the skipped runs left with no cached group, nor a lost one a widening asks for
	/// again as it does any lost group: nothing can offer them again.
	fn prune_skipped(&mut self) {
		// Most cursors never skip, and this runs on every hand-out.
		if self.record.skipped.is_empty() {
			return;
		}
		let state = self.state.read();
		// A fill's answer counts too: a widening hands it back to the fills (see `reowe`).
		let refills = self.misses.is_some();
		self.record.skipped.prune(state.lookup.len() + state.lost.len(), |run| {
			!(state.lookup.range(run.clone())).any(|(_, slot)| slot.is_walked() || (refills && slot.serves_end()))
				&& !state.lost.holds(run.clone())
		});
	}

	/// Owe again the groups this cursor skipped as stale under a budget narrower than
	/// `budget`: only a widening reverses a stale verdict it has not reported. Costs the
	/// skipped runs, never the cache, and nothing when the budget did not widen.
	fn reoffer(&mut self, budget: &Budget) {
		for run in self.record.skipped.widened(budget) {
			self.reowe(run);
		}
	}

	/// Owe `run` of skipped groups again, judged anew, withdrawing a stale drop of it not
	/// reported yet; a reported one stands.
	fn reowe(&mut self, run: ops::RangeInclusive<u64>) {
		let span = *run.start()..run.end().saturating_add(1);
		self.record.written_off.remove(span.clone());
		if self.drops.is_some() {
			let old: Vec<_> = self
				.record
				.pending
				.overlapping(span.clone())
				.filter(|(_, pending)| pending.hole.stale_budget().is_some())
				.map(|(range, _)| range.start.max(span.start)..range.end.min(span.end))
				.collect();
			for range in old {
				self.record.pending.remove(range);
			}
		}
		let state = self.state.read();
		for owed in self.filter.admitted.overlapping(run) {
			// A fill's answer is no live-feed slot, which is all the owed set reads: it goes
			// back to the fills answered.
			if let Some(misses) = &mut self.misses {
				for (key, slot) in state.lookup.range(owed.clone()) {
					if !slot.visible && slot.serves_end() {
						misses.refill(*key);
					}
				}
			}
			self.filter.owed.insert(owed);
		}
	}

	// A helper to automatically apply Dropped if the state is closed without an error.
	fn poll<F, R>(&self, waiter: &kio::Waiter, f: F) -> Poll<Result<R>>
	where
		F: Fn(&kio::Ref<'_, TrackState>) -> Poll<Result<R>>,
	{
		let polled = self.state.poll(waiter, |state| {
			let res = f(state);
			if res.is_pending() {
				// The end can settle with no write: when the grace for a missing group passes.
				state.watch_tail(waiter);
				if self.filter.window.is_reaching() {
					state.watch_starts(waiter);
				}
				state.watch_places(self.filter.window.asks(), waiter);
			}
			res
		});
		Poll::Ready(match ready!(polled) {
			Ok(res) => res,
			// We try to clone abort just in case the function forgot to check for terminal state.
			Err(state) => Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Poll for the track's declared end, or the error it was cut short with.
	///
	/// Through a [`kio::Watch`]: the end and the abort are plain fields of the track, so an
	/// unchanged version proves the answer unchanged. [`Self::poll`]'s tail watch is no loss
	/// here: a pending answer means no end, and the tail only waits once one is declared.
	fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		let watch = self
			.finished
			.get_or_insert_with(|| Box::new(kio::Watch::new(self.state.clone())));
		Poll::Ready(match ready!(watch.poll(waiter, |state| state.poll_finished())) {
			Ok(res) => res,
			Err(state) => Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Whether a group read in `walk` order would park again at once; see [`idle`].
	fn parked(&self, walk: idle::Walk, waiter: &kio::Waiter) -> bool {
		idle::Idle::parked(&self.idle, walk, waiter)
	}

	/// Take the groups skipped since the last call, for the owner to meter.
	fn take_stale(&mut self) -> stats::Content {
		std::mem::take(&mut self.stale)
	}

	/// The lowest group at or above `from` this read holds unread that `delivered` lacks, past
	/// any one stale even at the track's max age bound, judged within this read's own window
	/// and cap: no budget reads one stale there.
	///
	/// Takes in what arrived since the read last looked first, which it owes as a poll would:
	/// nothing polls a copy past its reader's budget, yet a widened budget reads the groups
	/// that landed on it meanwhile. Each arrival is taken in once, however often this asks.
	fn lowest_owed(&mut self, mut from: u64, delivered: &Delivered) -> Option<u64> {
		self.take_arrivals();
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, &kio::Waiter::noop()) else {
			return None;
		};
		let bound = drift.bound.unwrap_or(Duration::MAX);
		let stale = |key: u64| self.state.read().is_stale(key, &drift.edge, bound);
		while let Some(group) = self.lowest_unread(from) {
			// Past the whole run handed out, not each group held in it: a copy replaced
			// mid-run holds many the serving copy delivered.
			if delivered.contains(group.start) {
				from = delivered.gaps(group.start..u64::MAX).next()?.start;
				continue;
			}
			if !stale(group.start) {
				return Some(group.start);
			}
			from = group.start.checked_add(1)?;
		}
		None
	}

	/// Owe what arrived since the last look; see [`Self::owe_arrivals`], whose answer this
	/// returns once any arrived.
	fn take_arrivals(&mut self) -> bool {
		let index = Cell::new(self.index);
		let floor = self.floor();
		let filter = &mut *self.filter;
		let took = (self.state.read()).poll_arrivals(&index, floor, &filter.window, &mut filter.arrived);
		self.index = index.get();
		matches!(took, Poll::Ready(Ok(true))) && self.owe_arrivals()
	}

	/// The groups this reader reads, and its cap; see [`Coverage`].
	fn coverage(&self) -> Coverage {
		Some((self.filter.window.groups()?.clone(), self.end_key))
	}

	/// This subscriber's clamped drift budget and the live edge to measure against,
	/// resolved once per poll.
	///
	/// `servable` bounds the edge: the caller passes the same window it reads from, so a
	/// group is only ever judged against content that could actually be served in its
	/// place. Read fresh each poll, so a mid-stream [`Control::update`] applies
	/// to the very next group, and shared across every candidate that poll walks off, so
	/// discarding a backlog of N groups costs one scan rather than N. Only ever
	/// [`Poll::Ready`]; the track ending surfaces as the error the caller was going to
	/// get anyway.
	fn poll_drift(&self, servable: &Servable, waiter: &kio::Waiter) -> Poll<Result<Drift>> {
		// Parked on the preferences, whose change the next sync of the window applies.
		let _ = self.subscription.poll_ref(waiter, |_| Poll::<()>::Pending);
		let budget = self.filter.window.budget();
		let coverage = self.coverage();
		self.poll(waiter, |state| {
			let bound = state.max_age_bound();
			let naming_bound = state.stale_naming_bound();
			Poll::Ready(Ok(Drift {
				budget: budget.clone().clamped(bound),
				naming: (bound != naming_bound).then(|| budget.clone().clamped(naming_bound)),
				bound,
				edge: state.drift_edge(servable),
				coverage: coverage.clone(),
			}))
		})
	}

	/// The first group in `groups` the track still owes (`TrackState::owed`), past what this
	/// reader told as a gap where the track's own publisher owes it: a fill refusing such a key
	/// is a gap for this reader alone, recorded nowhere on the track, and the publisher's debt
	/// has no clock to give it up.
	fn unanswered(&self, state: &TrackState, groups: ops::Range<u64>) -> Option<u64> {
		let window = &self.filter.window;
		match state.anchors.received() {
			true => state.owed(groups, window),
			false => (self.record.untold(groups).iter()).find_map(|run| state.owed(run.clone(), window)),
		}
	}

	/// Pending while a group in `groups` that the live feed still owes is within the drift
	/// budget, so a read in key order waits for it; see `TrackState::owed`. A budget
	/// with no deadline waits until the hole resolves: the group lands, or the track learns
	/// it won't.
	///
	/// Ready with `true` once the walk would hand out a group in `groups` cached after
	/// `seen`, the [`TrackState::cached`] count it began at: groups land on other threads,
	/// and one landing after the walk passed its key would read as accounted for here, yet
	/// never be handed out. Each `true` takes a new landing, so walking again cannot spin.
	fn poll_owed(&self, groups: ops::Range<u64>, seen: u64, drift: &Drift, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		if groups.is_empty() {
			return Poll::Ready(Ok(false));
		}
		let window = &self.filter.window;
		self.poll(waiter, |state| {
			// Nothing cached since the walk began leaves nothing to find: no rescan per candidate.
			if state.cached > seen
				&& state
					.walk(groups.start, self.end_key, window)
					.take_while(|slot| slot.group.start < groups.end)
					.any(|slot| slot.cached > seen)
			{
				return Poll::Ready(Ok(true));
			}
			// An unjudgeable old gap cannot stand in for a fresh gap above the floor.
			let floor = groups.start.max(drift.budget.floor(state.live_floor));
			if floor >= groups.end {
				return Poll::Ready(Ok(false));
			}
			// The gap's first owed group stands for the rest only under its own budget, so each
			// stretch under another is judged by its own first.
			for (run, budget) in drift.budget.runs(floor..groups.end) {
				let Some(owed) = self.unanswered(state, run) else {
					continue;
				};
				if state.poll_drifted(owed, &drift.edge.servable, budget, None, waiter) {
					continue;
				}
				// The ledger may stop owing it before the budget gives up on it.
				if let Some(folds) = state.arrivals.folds_at(owed, state.arrival_grace()) {
					state.cache.watch_wall(folds, waiter);
				}
				// Parked on the track too: the group landing, its drop, or a group landing
				// between it and the candidate, which can convict it sooner.
				return Poll::Pending;
			}
			Poll::Ready(Ok(false))
		})
	}

	/// Pending while a time start in `times` waits to be placed, on the groups held or a lookup
	/// of the track's history, and the group containing it, at or before its time and so below
	/// `times.end`, may still land at or past the read's floor `times.start` within the drift
	/// budget. Its landing, the answer placing the start,
	/// the grace for a gap below it folding, or the budget giving up on it wakes us; a closed
	/// track places it. `Ready(true)` when a change placed one meanwhile, so the caller looks
	/// again.
	fn poll_time_start(&mut self, times: ops::Range<u64>, drift: &Drift, waiter: &kio::Waiter) -> Poll<bool> {
		if self.filter.window.is_settled() || self.filter.window.unresolved_in(times.clone()).next().is_none() {
			return Poll::Ready(false);
		}
		let window = &self.filter.window;
		let waited = std::cell::RefCell::new(Vec::new());
		let closed = self
			.poll(waiter, |state| {
				waited.borrow_mut().clear();
				// An unjudgeable old gap cannot hold a finite read, as for an owed group.
				let floor = times.start.max(drift.budget.floor(state.live_floor));
				let grace = state.arrival_grace();
				for time in window.unresolved_in(floor..times.end) {
					// With every key from the floor through the time accounted for, a group still
					// to come containing it lies below the floor, which the read never hands out.
					let unaccounted = match state.anchors.received() {
						true => state.unaccounted(floor..time.saturating_add(1), drift, grace, self.misses.as_deref()),
						false => Some(None),
					};
					let Some(unaccounted) = unaccounted else {
						continue;
					};
					if let Some(folds) = unaccounted {
						state.cache.watch_wall(folds, waiter);
					}
					// Its range had no group to deliver, so the feed lands none of it. Its
					// successor is this group's or one below: the group containing the time is
					// judged as an owed group at it would be.
					if state.answered_empty(time)
						|| state.poll_drifted(time, &drift.edge.servable, drift.budget.at(time), None, waiter)
					{
						continue;
					}
					waited.borrow_mut().push(time);
				}
				Poll::<Result<()>>::Pending
			})
			.is_ready();
		let waited = waited.into_inner();
		if closed || waited.is_empty() {
			return Poll::Ready(false);
		}
		// Registered before syncing again, so a change placing one meanwhile is not missed.
		self.sync();
		let window = &self.filter.window;
		if waited
			.iter()
			.any(|&time| window.unresolved_in(time..=time).next().is_none())
		{
			return Poll::Ready(true);
		}
		Poll::Pending
	}

	/// Pending while a time start below `end` holds a gap there as [`Self::poll_time_start`]
	/// holds a group: the group containing it may lie below the gap, and an ordered read never
	/// goes back. `from` is where the ordered read stands.
	fn poll_gap_held(&mut self, from: u64, end: u64, waiter: &kio::Waiter) -> Poll<()> {
		self.sync();
		let drift = match ready!(self.poll_drift(&self.servable, waiter)) {
			Ok(drift) => drift,
			// The read reports the error.
			Err(_) => return Poll::Ready(()),
		};
		let from = from.max(self.next_key).max(self.floor());
		// One placed meanwhile changed the runs, which the caller looks at again.
		while ready!(self.poll_time_start(from..end, &drift, waiter)) {}
		Poll::Ready(())
	}

	/// Park `waiter` on what can make the budget skip group `key`: a group landing above it,
	/// or the clock crossing its deadline.
	fn watch_stale(&self, key: u64, waiter: &kio::Waiter) {
		let Poll::Ready(Ok(drift)) = self.poll_drift(&self.servable, waiter) else {
			return;
		};
		let state = self.state.read();
		state.poll_drifted(key, &drift.edge.servable, drift.budget.at(key), None, waiter);
	}

	/// Whether, and why, the drift budget says to skip group `key`, against a [`Drift`] already
	/// resolved for this poll.
	fn poll_stale(&self, key: u64, drift: &Drift, waiter: &kio::Waiter) -> Poll<Result<Option<Stale>>> {
		self.poll(waiter, |state| {
			Poll::Ready(Ok(state.stale(key, &drift.edge, drift.budget.at(key))))
		})
	}

	/// Take back `key`, handed out and never read: it is owed again where it came from, the
	/// arrivals or a fill, so a read hands it out while it is cached and wanted, as one never
	/// handed out. One the cursor no longer reads, its ranges or cap having moved off it
	/// meanwhile, is owed nowhere: ranges widening over it again ask for it afresh.
	#[cfg(feature = "async")]
	fn give_back(&mut self, key: u64) {
		self.record.delivered.remove(key..key + 1);
		// Judged by the window last synced: a later move clips what it owes then.
		if key < self.floor() || !self.admits(key) {
			return;
		}
		let arrived = (self.state.read().lookup.get(&key)).is_none_or(Slot::is_walked);
		match &mut self.misses {
			Some(misses) if !arrived => misses.refill(key),
			misses => {
				// Owed again, so judged again: lost before it goes out again, it is a miss.
				if let Some(misses) = misses {
					misses.reopen(key..key.saturating_add(1));
				}
				self.filter.owed.insert(key..=key);
			}
		}
		idle::Idle::disarm(&mut self.idle);
	}

	/// Record `key` as handed out. An ordered read never goes back, and any reader
	/// stops expecting what is past its budget, so only the gaps within it cost memory.
	fn hand_out(&mut self, key: u64, ordered: bool) {
		if ordered {
			self.record.delivered.forget_below(key);
		}
		self.prune_skipped();
		self.record.delivered.insert(key);
		let mut delivered = std::mem::take(&mut self.record.delivered);
		let terms = FoldTerms {
			budget: self.filter.window.budget(),
			ranges: self.filter.window.groups().cloned(),
		};
		self.forget_past_budget(&mut delivered, terms, None);
		self.record.delivered = delivered;
		self.retire_written_off();
		// Only prune `misses.given_up` once drops are being polled (so any give-up was already
		// queued into `record.pending` and will not be lost if `poll_drop` is called later).
		// Behind an ordered reader, keep stale verdicts for buffered unreturned gaps intact so
		// a budget widening between reads can still withdraw them.
		if self.drops.is_some()
			&& let Some(misses) = &mut self.misses
		{
			let floor = self.record.delivered.floor();
			let limit = match self.withdrawn {
				Some(_) => {
					let reported = &self.record.reported;
					let unreturned_stale = misses.stale_runs().find_map(|run| {
						if run.start >= floor {
							return None;
						}
						// Any key in `run` not yet settled as `Report::Final` may still be
						// withdrawn on a budget widening.
						let end = run.end.min(floor);
						let mut at = run.start;
						for (rep, kind) in reported.overlapping(at..end) {
							if rep.start > at {
								return Some(at);
							}
							if *kind != Report::Final {
								return Some(at.max(rep.start));
							}
							at = at.max(rep.end);
						}
						(at < end).then_some(at)
					});
					[
						unreturned_stale,
						reported
							.overlapping(0..floor)
							.find(|(_, report)| **report == Report::Withdrawable)
							.map(|(run, _)| run.start),
						self.record
							.pending
							.overlapping(0..floor)
							.find(|(_, pending)| pending.hole.stale_budget().is_some())
							.map(|(run, _)| run.start),
					]
					.into_iter()
					.flatten()
					.min()
					.unwrap_or(u64::MAX)
				}
				None => u64::MAX,
			};
			let after = floor.min(limit);
			if after > 0 {
				misses.forget(0..after);
			}
			if key >= after
				&& let Some(end) = key.checked_add(1)
			{
				misses.forget(key..end);
			}
		}
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms` now whose
	/// every key is past it too, as its own successor judges it, whether this track holds it or
	/// not: one landing there would be written off. A group skipped as stale is not forgotten,
	/// since a wider budget owes it again, and neither is one a widening still owes, which a
	/// newest-first re-offer has yet to judge, nor any gap at or above `keep`. A gap no range
	/// holds, which the budget never judged, a range added later owes again (see
	/// [`Delivered::fold_below`]).
	///
	/// One edge for every group judged, so forgetting N gaps never resolves it N times.
	fn forget_past_budget(&self, delivered: &mut Delivered, terms: FoldTerms, keep: Option<u64>) {
		if delivered.above_gap().is_none() {
			return;
		}
		let owed = self.filter.owed.first().map(|run| *run.start());
		let state = self.state.read();
		let kept = (self.record.skipped.lowest().into_iter()).chain(owed).chain(keep).min();
		let budgets = terms.budget.clamped(state.max_age_bound());
		let edge = state.drift_edge(&self.servable);
		let now = state.cache.pool().now_wall();
		let judged = terms.ranges.as_ref();
		while let Some(oldest) = delivered.above_gap() {
			// The gap below takes this verdict only judged under a budget at least as wide as its own.
			let budget = (budgets.runs(delivered.floor()..oldest + 1).into_iter())
				.map(|(_, budget)| budget)
				.fold(Duration::ZERO, Duration::max);
			// Either clock, as `drifted` judges a group: without a successor, neither.
			let Some(arrival) = state.arrival(oldest, &edge.servable) else {
				break;
			};
			let shared = if now.saturating_duration_since(arrival.arrived) >= budget {
				arrival.group.start
			} else if let Some(successor) = state.successor(oldest, &edge.servable)
				&& let Some(live) = state.live_above(oldest, &edge)
				&& live.behind(successor.group.timestamp(), budget)
			{
				successor.group.start.min(live.key)
			} else {
				break;
			};
			// Nor does a group above it under a wider budget, nor any after.
			let shared = (budgets.runs(oldest..shared).into_iter())
				.find(|(_, wider)| *wider > budget)
				.map_or(shared, |(run, _)| run.start);
			// Every delivered run below this successor shares its verdict. Retire
			// them in one split, including the highest run, rather than once per gap.
			let last = delivered
				.last_before(shared)
				.expect("the oldest run is below its successor");
			let until = kept.map_or(last, |kept| kept.min(last));
			if until <= delivered.floor() {
				break;
			}
			// Unless a key below a group landing in between is fresh by that group: then every
			// key sharing its successor stays owed, whichever runs lie between, so the batch waits.
			if !state.drifted_through(delivered.floor()..until, delivered, &edge, budget) {
				break;
			}
			delivered.fold_below(until, judged);
			if until < last {
				break;
			}
		}
	}

	/// Hand `group` out whole from its first frame, expiring against its budget.
	///
	/// A group missing its head reads it as [`Error::Lagged`], which a route copy recovers
	/// from another.
	fn deliver(&self, group: group::Consumer) -> group::Consumer {
		let key = group.start;
		group.with_expiry(Arc::new(GroupExpiry {
			state: self.state.passive(),
			cache: self.cache.clone(),
			reading: Reading::new(self.state.clone()),
			subscription: self.subscription.consume(),
			successors: Successors::Cursor(self.published.consume()),
			key,
			superseded: Superseded::default(),
		}))
	}

	/// Ask a fill for the group containing each time start the window can't resolve from the
	/// cache, once, and take in the answers, parking `waiter` on the fills still out. A
	/// refused one fails the reads until the ranges change.
	///
	/// Indexed by time, so a pass costs O(L log L) in the lookups out rather than O(L²).
	fn look_up(&mut self, waiter: &kio::Waiter) {
		if self.filter.refused.is_some() {
			return;
		}
		let mut moved = false;
		// An answer the window takes in may look its time up again from lower down.
		while self.look_up_pass(waiter, &mut moved) {}
		if moved {
			self.window_moved();
		}
	}

	/// One pass of [`Self::look_up`]: returns whether the window looks up a time again.
	fn look_up_pass(&mut self, waiter: &kio::Waiter, moved: &mut bool) -> bool {
		// The first span looking a time up sets the floor its fill asks from.
		let mut lookups = BTreeMap::new();
		for (time, floor) in self.filter.window.lookups() {
			lookups.entry(time).or_insert(floor);
		}
		if lookups.is_empty()
			&& self
				.filter
				.lookups
				.iter()
				.all(|lookup| matches!(lookup.stage, Look::Done))
		{
			return false;
		}
		let asking = &asking(&self.subscription, self.key_order);
		let fills = self.state.read().fills.clone();
		let asked: BTreeSet<(u64, u64)> = self
			.filter
			.lookups
			.iter()
			.map(|lookup| (lookup.time, lookup.floor))
			.collect();
		for (&time, &floor) in &lookups {
			if asked.contains(&(time, floor)) {
				continue;
			}
			let join = fills.lock().time_start(&fills, time, floor, *asking);
			// The group the floor is past: the one just below it, or a whole one ending there.
			let below = (self.state.read().lookup.range(..floor).next_back())
				.filter(|(key, slot)| key.checked_add(1) == Some(floor) || slot.end() == Some(floor))
				.map(|(&key, slot)| (key, slot.serving().clone()));
			self.filter.lookups.push(Lookup {
				time,
				floor,
				stage: Look::Asked { join, below },
			});
		}
		let mut again = false;
		for lookup in &mut self.filter.lookups {
			// The window stops looking once replaced, or looks again from lower down. An answer
			// taken in below stops only the spans looking up that time.
			if lookups.get(&lookup.time) != Some(&lookup.floor) {
				lookup.stage = Look::Done;
				continue;
			}
			let time = lookup.time;
			let found = match &mut lookup.stage {
				Look::Done | Look::Asked { join: None, .. } => Ok(Found::Unanswered),
				Look::Placing(probe) => match probe.poll(waiter, time) {
					Poll::Ready(start) => start.map(Found::Group),
					Poll::Pending => continue,
				},
				Look::Asked {
					join: Some(join),
					below,
				} => {
					// What the reader asks with still reaches the lookups it waits on.
					join.update(asking);
					let (answer, held) = match join.outcome().poll(waiter, |outcome| {
						(outcome.time_start(time))
							.map_or(Poll::Pending, |answer| Poll::Ready((answer, outcome.answer().cloned())))
					}) {
						Poll::Ready(Ok(answer)) => answer,
						// Ended unanswered: no handler is left to answer it.
						Poll::Ready(Err(closed)) => (
							closed.time_start(time).unwrap_or(fill::TimeStart::Unanswered),
							closed.answer().cloned(),
						),
						Poll::Pending => continue,
					};
					// A group answered below the time, or the one below a floor no group starts
					// from, may end whole before the time, which then lies in the pause past it:
					// its span places the time, read through a probe of the lookup's own.
					let placing = match answer {
						fill::TimeStart::Group(group) if group < time => held.map(|held| (group, held)),
						fill::TimeStart::Dropped => below.take(),
						_ => None,
					};
					match (placing, answer) {
						(Some((key, handle)), _) => {
							let mut probe = Probe::new(key, handle);
							let polled = probe.poll(waiter, time);
							lookup.stage = Look::Placing(probe);
							match polled {
								Poll::Ready(start) => start.map(Found::Group),
								Poll::Pending => continue,
							}
						}
						(None, fill::TimeStart::Group(group)) => Ok(Found::Group(group)),
						// No group from the floor and none held below it: from 0, before every
						// group; otherwise the group the floor was past is gone, so look again
						// from lower down rather than guess where it ended.
						(None, fill::TimeStart::Dropped) if lookup.floor == 0 => Ok(Found::Dropped { floor: 0 }),
						(None, fill::TimeStart::Dropped | fill::TimeStart::Unanswered) => Ok(Found::Unanswered),
						(None, fill::TimeStart::Refused(err)) => Err(err),
					}
				}
			};
			lookup.stage = Look::Done;
			// Refused, or the group placing it aborted first: where the time falls is unknown, so
			// the reads fail rather than guess from the cache. The ranges resolve afresh once they
			// change, asking again.
			let found = match found {
				Ok(found) => found,
				Err(err) => {
					(self.filter.refused, self.filter.stale) = (Some(err), true);
					*moved = true;
					return false;
				}
			};
			let state = self.state.read();
			*moved |= self.filter.window.found(lookup.time, found, &*state);
			again |= self.filter.window.lookups().any(|(time, _)| time == lookup.time);
		}
		again
	}

	/// Ask fills for what this cursor misses from `from`, and take in what they answered,
	/// parking `waiter` on the fills still out. Whatever it gives up goes to the drop cursor.
	/// `taken` is what its subscriber handed out, which an eviction never makes a miss.
	///
	/// A live reader that takes each group as it arrives never misses one, so most probes
	/// find nothing to ask and hold no fill: those skip the fills, the subscription, and
	/// the answers entirely, paying only for the judgement that the new groups arrived.
	fn probe(&mut self, from: u64, drift: &Drift, waiter: &kio::Waiter) {
		self.let_go_kept_out();
		self.look_up(waiter);
		if let Some(drops) = &mut self.drops {
			drops.drift = Some((drift.budget.clone(), drift.coverage.clone()));
		}
		self.rejudge(drift);
		let (window, cap, revision) = (&self.filter.window, self.end_key, self.filter.revision);
		let misses = self.misses.get_or_insert_with(Box::default);
		let mut given_up = Vec::new();
		misses.retain((from, revision, cap), window.missable_groups(), || {
			below(window.missable(from), cap)
		});
		// One lock for the judgement, since every subscriber of the track probes through it.
		let asks = {
			let state = self.state.read();
			let taken = &self.record.delivered;
			misses.judge(
				&state,
				(from, revision, cap),
				window.missable_groups(),
				window.named(),
				window.end().map(|end| miss::Bound {
					end,
					fetch: self.filter.fetch,
				}),
				|span| {
					let end = cap.map_or(*span.end(), |cap| (*span.end()).min(cap.saturating_sub(1)));
					if cap == Some(0) || *span.start() > end {
						return RangeInclusiveSet::new();
					}
					window
						.missable(*span.start())
						.take_while(|run| *run.start() <= end)
						.map(|run| *run.start()..=(*run.end()).min(end))
						.collect()
				},
				taken,
				drift,
				&mut given_up,
				waiter,
			)
		};
		misses.chase(
			&self.state,
			&asks,
			|| asking(&self.subscription, self.key_order),
			drift,
			self.record.owes(),
			&mut given_up,
			waiter,
		);
		if self.drops.is_some() {
			for (run, hole) in given_up {
				DropCursor::give_up(&mut self.record, run, hole);
			}
		}
		// A refusal taken in may move a time end walking history past it, widening what
		// is missed: the read goes again to ask for it.
		if !self.filter.window.is_settled() && self.sync() {
			waiter.waker().wake_by_ref();
		}
	}

	/// Judge again what this cursor's misses gave up as stale that `drift` no longer settles,
	/// as [`Self::reoffer`] does for the cached groups it skipped: a drop judged under a
	/// narrower budget never settles a wider reader, nor one judged within a cap another
	/// reader's does not share. What it already told stands: a
	/// gap an [`Ordered`] returned, or any drop a wire publisher reported. A gap an
	/// [`Ordered`] has yet to return is taken back from it.
	fn rejudge(&mut self, drift: &Drift) {
		let Some(misses) = &mut self.misses else {
			return;
		};
		let widened = misses.retake(drift);
		let record = &mut self.record;
		let mut untold = false;
		for run in widened.iter() {
			let mut open = record.untold(run.clone());
			if self.withdrawn.is_some() {
				for (dropped, report) in record.reported.overlapping(run) {
					if *report == Report::Withdrawable {
						open.insert(dropped.start.max(run.start)..dropped.end.min(run.end));
					}
				}
			}
			for open in open.iter() {
				misses.reopen(open.clone());
				let stale: Vec<_> = record
					.pending
					.overlapping(open)
					.filter(|(_, pending)| !pending.received && pending.hole.stale_budget().is_some())
					.map(|(range, _)| range.start.max(open.start)..range.end.min(open.end))
					.collect();
				for range in stale {
					record.pending.remove(range);
				}
				if let Some(withdrawn) = &mut self.withdrawn
					&& record.reported.overlapping(open).next().is_some()
				{
					record.untell(open.clone());
					withdrawn.insert(open.clone());
					untold = true;
				}
			}
		}
		// A drop the track holds that the taken-back report stood in for is owed again.
		if untold {
			record.rescan = true;
		}
	}

	/// The next group a fill answered for this cursor in `order`, cached and not handed out
	/// yet, asking again for any evicted before it got to them.
	fn next_filled(&mut self, order: Order) -> Option<group::Handle> {
		let misses = self.misses.as_mut().filter(|misses| misses.has_filled())?;
		let (mut lost, mut given_up) = (RangeSet::new(), Vec::new());
		let group = misses.next_filled(&self.state.read(), order, &mut lost, &mut given_up);
		if !lost.is_empty() {
			let fills = self.state.read().fills.clone();
			let asking = asking(&self.subscription, self.key_order);
			misses.ask(&self.state, &fills, &lost, &asking, &mut given_up);
		}
		if self.drops.is_some() {
			for (run, hole) in given_up {
				DropCursor::give_up(&mut self.record, run, hole);
			}
		}
		group
	}

	/// What a group read consults of the fills: the lowest group still owed, whether a filled
	/// one waits to be taken, and whether any is owed at all.
	fn fill_view(&self) -> (Option<u64>, bool, bool) {
		let Some(misses) = &self.misses else {
			return (None, false, false);
		};
		(misses.lowest_wanted(), misses.has_filled(), misses.is_waiting())
	}

	/// Whether a fill still owes this cursor a group, so the end of the feed is not its end.
	fn awaits_fill(&self) -> bool {
		self.misses.as_ref().is_some_and(|misses| misses.is_waiting())
			|| self.filter.window.lookups().next().is_some()
			|| self.heads.as_ref().is_some_and(|heads| !heads.fetching.is_empty())
	}

	/// Move past the group `peeked` found and hand it out: the exact group, even if its
	/// producer evicted it since, so eviction cannot advance the reader past a gap.
	fn take(&mut self, peeked: Peeked) -> group::Consumer {
		let Peeked { group, arrival, .. } = peeked;
		let Some(taken) = arrival else {
			return self.advance_key(group);
		};
		self.advance_arrival(group.start, taken);
		self.record.skipped.remove(group.start);
		// Taking is the cache access a peek is not.
		group.cache_refresh();
		self.deliver(group)
	}

	fn poll_peek_recv(&mut self, pick: Pick, waiter: &kio::Waiter) -> Poll<Result<Option<Peeked>>> {
		loop {
			self.sync();
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			self.admit();

			// One scan for the whole poll, so walking a backlog off stays linear in its size.
			let drift = ready!(self.poll_drift(&self.servable, waiter))?;
			self.reoffer(&drift.budget);
			self.probe(self.floor(), &drift, waiter);
			// A time start's lookup the probe took in may have been refused.
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			// Or answered, moving the window over groups the walk passed while it read nothing,
			// which nothing wakes it for once the window settles.
			self.admit();
			if let Some(misses) = &mut self.misses {
				misses.pick_up();
			}
			if let Some(peeked) = ready!(self.poll_recv_with(drift, pick, waiter))?.settled() {
				return Poll::Ready(Ok(peeked));
			}
		}
	}

	/// [`Self::poll_peek_recv`] once synced, judging against `drift`.
	fn poll_recv_with(&mut self, mut drift: Drift, pick: Pick, waiter: &kio::Waiter) -> Poll<Result<Walked>> {
		self.poll_heads(waiter);
		self.expire_heads(&drift, waiter);
		loop {
			// What arrived since the last look is owed too, so the pick below sees every group
			// held unread, buffered or re-offered by a widening, and hands out the first in the
			// subscription's order. A late lower group is owed once it arrives, never passed over.
			if self.take_arrivals() {
				drift = ready!(self.poll_drift(&self.servable, waiter))?;
			}
			// Read once, so an update landing mid-pick applies to the next pick whole.
			let order = self.subscription.read().policy().order;
			ready!(self.write_off_oldest(order, &drift, waiter))?;
			// A ranked read falls back to the subscription's order only for what no range ranks,
			// which the drift budget gives up below.
			let ranked = match pick {
				#[cfg(feature = "async")]
				Pick::Ranked => self.best_unread(&drift),
				_ => None,
			};
			if let Some((consumer, taken, rank)) = ranked {
				if self.lacks_head(&consumer) {
					self.advance_arrival(consumer.start, taken);
					self.ask_head(consumer.start, waiter);
					continue;
				}
				return Poll::Ready(Ok(Walked::Found(Peeked {
					group: consumer,
					arrival: Some(taken),
					rank: Some(rank),
				})));
			}
			// A fill answers what the arrivals never deliver, backfill and heads, which go in the
			// same order. A tie goes to the arrival.
			let (owed, filled, head) = (self.next_owed(order), self.next_filled(order), self.next_head(order));
			let ascending = order == Order::Ascending;
			let keys = [
				owed.as_ref().map(|group| (group.start, Taken::Owed)),
				filled.as_ref().map(|group| (group.start, Taken::Filled)),
				head.as_ref().map(|group| (group.start, Taken::Head)),
			];
			let pick = keys.into_iter().flatten().reduce(|first, next| {
				let goes_first = match ascending {
					true => next.0 < first.0,
					false => next.0 > first.0,
				};
				if goes_first { next } else { first }
			});
			// Only the group handed out is consumed.
			let first = match pick.map(|(_, taken)| taken) {
				Some(Taken::Owed) => owed.map(|group| (group.consume(), Taken::Owed)),
				Some(Taken::Filled) => filled.map(|group| (group.consume(), Taken::Filled)),
				Some(Taken::Head) => head.map(|group| (group, Taken::Head)),
				None => None,
			};
			let (consumer, taken) = match first {
				Some((consumer, taken)) => (consumer, taken),
				None => {
					let index = Cell::new(self.index);
					let floor = self.floor();
					let arrived = std::cell::RefCell::new(std::mem::take(&mut self.filter.arrived));
					let polled = self.poll(waiter, |state| {
						state.poll_arrivals(&index, floor, &self.filter.window, &mut arrived.borrow_mut())
					});
					self.filter.arrived = arrived.into_inner();
					self.index = index.get();
					// A moved window moved the servable edge `drift` was judged against. A feed found
					// ended settles the window first: the end may have landed since the read's sync,
					// and a join waiting on its upstream places only once it has, maybe over a group
					// the walk passed or at a time start whose lookup the read has yet to ask. So
					// the read starts over.
					let ended = matches!(polled, Poll::Ready(Ok(false)));
					if (ended || polled.is_pending()) && self.watch_time() {
						if ended {
							return Poll::Ready(Ok(Walked::Again));
						}
						self.admit();
						drift = ready!(self.poll_drift(&self.servable, waiter))?;
						self.expire_heads(&drift, waiter);
						continue;
					}
					if !ready!(polled)? {
						// The feed ended, but a fill still owes a group. Its answer wakes us.
						if self.awaits_fill() {
							return Poll::Pending;
						}
						// Nothing reads the kept-out keys now: a read polled again asks anew.
						self.kept_out = None;
						return Poll::Ready(Ok(Walked::Ended));
					}
					if self.owe_arrivals() {
						drift = ready!(self.poll_drift(&self.servable, waiter))?;
					}
					continue;
				}
			};

			// Drop a group the drift budget has given up on and keep scanning, so one
			// poll walks a whole backlog off rather than handing it out group by group.
			if let Some(stale) = ready!(self.poll_stale(consumer.start, &drift, waiter))? {
				self.advance_arrival(consumer.start, taken);
				self.write_off_stale(consumer.start, consumer.content(), &drift, stale);
				continue;
			}
			if self.lacks_head(&consumer) {
				self.advance_arrival(consumer.start, taken);
				self.ask_head(consumer.start, waiter);
				continue;
			}
			return Poll::Ready(Ok(Walked::Found(Peeked {
				group: consumer,
				arrival: Some(taken),
				rank: None,
			})));
		}
	}

	/// Write off the stale groups at the old end of what a newest-first read holds, owed,
	/// filled, or a head, oldest first, until one is fresh: the drift budget gives up the oldest first, and an
	/// arrival-order walk judged them before handing out anything newer. So what it gives up
	/// is settled before the groups above go out, and a publisher resolving where delivery
	/// starts from the lowest group still held finds a fresh one. Each group is judged once.
	fn write_off_oldest(&mut self, order: Order, drift: &Drift, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if order == Order::Ascending {
			return Poll::Ready(Ok(()));
		}
		loop {
			// The lowest of what the arrivals, fills, and heads hold, as a pick ascending would
			// take it.
			let (owed, filled, head) = (
				self.first_owed(true),
				self.next_filled(Order::Ascending),
				self.next_head(Order::Ascending),
			);
			let keys = [
				owed.as_ref().map(|group| (group.start, Taken::Owed)),
				filled.as_ref().map(|group| (group.start, Taken::Filled)),
				head.as_ref().map(|group| (group.start, Taken::Head)),
			];
			let lowest = keys
				.into_iter()
				.flatten()
				.reduce(|first, next| if next.0 < first.0 { next } else { first });
			let Some((key, taken)) = lowest else {
				break;
			};
			let Some(stale) = ready!(self.poll_stale(key, drift, waiter))? else {
				break;
			};
			// Only a group written off is consumed, for the content it gives up: the fresh one
			// usually goes out next, consumed by the pick.
			let content = match taken {
				Taken::Owed => owed.expect("picked").consume().content(),
				Taken::Filled => filled.expect("picked").consume().content(),
				Taken::Head => head.expect("picked").content(),
			};
			self.advance_arrival(key, taken);
			self.write_off_stale(key, content, drift, stale);
		}
		Poll::Ready(Ok(()))
	}

	/// Owe the [`Filter::arrived`] groups this cursor reads, for [`Self::next_owed`] to pick
	/// from, emptying it. A group beyond the cap or outside the ranges is passed holding
	/// nothing: a widening finds it in the cache again. The first group to arrive places a live
	/// join, which may land above it, and a later one may settle where a time end falls. Returns
	/// whether that moved a placed window, and with it the servable edge a drift was judged against.
	fn owe_arrivals(&mut self) -> bool {
		let moved = !self.filter.window.is_settled() && {
			self.sync();
			self.admit();
			// The snapshot saw the pending window, which serves everything.
			!self.filter.window.is_pending()
		};
		let floor = self.floor();
		let mut arrived = std::mem::take(&mut self.filter.arrived);
		for key in arrived.drain(..) {
			if key >= floor && self.admits(key) {
				self.filter.owed.insert(key..=key);
			}
		}
		// A catch-up walk can take in a whole cache at once: keep only what a wake that takes
		// in a few groups needs, so an idle reader holds no more than that.
		arrived.shrink_to(ARRIVED_KEPT);
		self.filter.arrived = arrived;
		self.prune_owed();
		moved
	}

	/// Forget every owed run no cached group is left in once the runs outnumber the cache's
	/// groups twice over. [`Self::first_owed`] drops such a run only on reaching it, which a
	/// newest-first read holding an old group may never do, so this keeps a run per cached
	/// group at O(1) per arrival amortized.
	fn prune_owed(&mut self) {
		let state = self.state.read();
		if self.filter.owed.len() <= state.lookup.len().saturating_mul(2) || !state.serves_bounded(&self.filter.window)
		{
			return;
		}
		let gone: Vec<_> = (self.filter.owed.iter())
			.filter(|run| !state.lookup.range((*run).clone()).any(|(_, slot)| slot.is_walked()))
			.cloned()
			.collect();
		drop(state);
		for run in gone {
			self.filter.owed.remove(run);
		}
	}

	/// Write off group `key`, which the drift budget gave up on, as dropped `Old`:
	/// skipped for a wider budget to offer again, unless the budget is at its bound or the
	/// track's max age gave it up.
	fn write_off_stale(&mut self, key: u64, content: stats::Content, drift: &Drift, stale: Stale) {
		self.stale.add(content);
		if self.drops.is_some()
			&& let Some(end) = key.checked_add(1)
		{
			self.record
				.pending
				.insert(key..end, Pending::own(Hole::stale(drift.named_for(key, stale))));
		}
		match stale == Stale::MaxAge || drift.bound.is_some_and(|bound| drift.budget.at(key) >= bound) {
			// A re-offered group stale at the bound is final.
			true => self.record.skipped.remove(key),
			false => self.skip(key, drift.budget.at(key)),
		}
		// Whatever the window is now: narrowed to a bounded one later, it accounts for this
		// group by it, even once the group left the cache.
		if let Some(end) = key.checked_add(1) {
			self.record.written_off.insert(key..end);
			// Settled by the next retire unless still skipped.
			self.record.skipped.release(key);
		}
	}

	/// Move the arrival read past a group it read: out of the owed spans, the fills
	/// answered, or the heads asked.
	fn advance_arrival(&mut self, key: u64, taken: Taken) {
		match taken {
			Taken::Owed => self.filter.owed.remove(key..=key),
			Taken::Filled => {
				if let Some(misses) = &mut self.misses {
					misses.take_filled(key);
				}
			}
			Taken::Head => {
				if let Some(heads) = &mut self.heads {
					heads.filled.remove(&key);
				}
			}
		}
	}

	/// Whether `group` is one this cursor hands out only from its first frame, which it
	/// lacks: the window is bounded, so it reads whole groups as a fetch would.
	fn lacks_head(&self, group: &group::Consumer) -> bool {
		self.filter.window.end().is_some() && group.first_frame() > 0
	}

	/// Ask a fill for the head of `key`, as a fetch from frame 0 would, taking in an
	/// answer already at hand.
	fn ask_head(&mut self, key: u64, waiter: &kio::Waiter) {
		let priority = self.subscription.read().policy().priority;
		let request = FetchOptions {
			options: group::Fetch {
				priority,
				frame_start: 0,
			},
			end: None,
		};
		// The cursor judges the answer against its window when it hands it out.
		// A group that arrived since this cursor's subscription asked may be its answer.
		let opened = self.subscription.opened();
		let mut fetching =
			Fetching::cached_or_queued(self.state.clone(), key, request, stats::Scope::default(), opened).unjudged();
		let heads = self.heads.get_or_insert_default();
		match kio::Task::poll(&mut fetching, waiter) {
			Poll::Pending => {
				heads.fetching.insert(key, fetching);
			}
			Poll::Ready(Ok(group)) => {
				heads.filled.insert(key, group);
			}
			Poll::Ready(Err(_)) => self.give_up_heads(std::iter::once(key..key.saturating_add(1))),
		}
	}

	/// Take in the heads answered, parking `waiter` on those still out, once per read. A
	/// head the reader's bounds no longer admit is let go: a widening offers its group again.
	fn poll_heads(&mut self, waiter: &kio::Waiter) {
		let Some(mut heads) = self.heads.take() else { return };
		let floor = self.floor();
		let admitted = |key: &u64| *key >= floor && self.admits(*key);
		heads.fetching.retain(|key, _| admitted(key));
		heads.filled.retain(|key, _| admitted(key));
		let mut given_up = Vec::new();
		heads
			.fetching
			.retain(|key, fetching| match kio::Task::poll(fetching, waiter) {
				Poll::Pending => true,
				Poll::Ready(Ok(group)) => {
					heads.filled.insert(*key, group);
					false
				}
				Poll::Ready(Err(_)) => {
					given_up.push(*key..key.saturating_add(1));
					false
				}
			});
		self.heads = Some(heads);
		self.give_up_heads(given_up);
	}

	/// Whether, and why, the budget gave up group `key`, whose head an ordered read waits on,
	/// parking `waiter` on what may give it up later; see [`TrackState::poll_head_stale`].
	fn poll_head_stale(&self, key: u64, drift: &Drift, waiter: &kio::Waiter) -> Option<Stale> {
		let budget = drift.budget.at(key);
		let polled = self.poll(waiter, |state| {
			Poll::Ready(Ok(state.poll_head_stale(key, &self.servable, budget, waiter)))
		});
		match polled {
			Poll::Ready(Ok(stale)) => stale,
			_ => None,
		}
	}

	/// Write off the heads still asked whose group went stale within this cursor's window,
	/// so a bounded read never waits on a fill for a group it would not hand out. The cursor
	/// judges what it hands out, so a head fill does not ([`Fetching::unjudged`]).
	fn expire_heads(&mut self, drift: &Drift, waiter: &kio::Waiter) {
		let Some(heads) = &self.heads else { return };
		if heads.fetching.is_empty() {
			return;
		}
		let asked: Vec<u64> = heads.fetching.keys().copied().collect();
		let servable = self.servable.clone();
		let Poll::Ready(Ok(stale)) = self.poll(waiter, |state| {
			let stale: Vec<(u64, stats::Content, Stale)> = asked
				.iter()
				.filter_map(|&key| {
					Some((
						key,
						state.poll_head_stale(key, &servable, drift.budget.at(key), waiter)?,
					))
				})
				.map(|(key, stale)| {
					// An evicted headless copy counts as a group of unknown size.
					let content = match state.lookup.get(&key) {
						Some(slot) => slot.group.consume().content(),
						None => stats::Content {
							groups: 1,
							..Default::default()
						},
					};
					(key, content, stale)
				})
				.collect();
			Poll::Ready(Ok(stale))
		}) else {
			return;
		};
		for (key, content, stale) in stale {
			if let Some(heads) = &mut self.heads {
				heads.fetching.remove(&key);
			}
			// Counted here, so an ordered walk's pending conviction of it is not counted again.
			self.seek_pending.remove(&key);
			self.write_off_stale(key, content, drift, stale);
		}
	}

	/// Give up the groups whose head no fill can serve, as a refused miss is.
	fn give_up_heads(&mut self, given_up: impl IntoIterator<Item = ops::Range<u64>>) {
		let mut given_up = given_up.into_iter().peekable();
		if given_up.peek().is_none() {
			return;
		}
		let misses = self.misses.get_or_insert_with(Box::default);
		let mut runs = Vec::new();
		for run in given_up {
			misses.give_up(run, &mut runs);
		}
		// A head the cursor found missing belonged to a group that existed.
		if self.drops.is_some() {
			for (run, _) in runs {
				DropCursor::give_up(&mut self.record, run, Hole::Drop);
			}
		}
	}

	/// The next head answered and not handed out yet, in `order`.
	fn next_head(&self, order: Order) -> Option<group::Consumer> {
		let heads = self.heads.as_ref()?;
		let mut filled = heads.filled.values();
		match order {
			Order::Ascending => filled.next(),
			Order::Descending => filled.next_back(),
		}
		.cloned()
	}

	/// Pass groups another copy already handed out, without delivering or metering them.
	fn skip_ordered(&mut self, floor: u64) {
		if floor <= self.next_key {
			return;
		}
		idle::Idle::disarm(&mut self.idle);
		self.next_key = floor;
		self.count_admitted();
		// A group delivered on another copy is not a stale skip on this one.
		if !self.seek_pending.is_empty() {
			self.seek_pending = self.seek_pending.split_off(&floor);
		}
		self.forget_heads_below(floor);
	}

	/// Pass every key below `end` for good, as an ordered read whose bounded window ran out
	/// at `end`, or at its cap below that: a group created there later is late, so later reads
	/// end at once too. The groups it stepped over as stale are given up for good with them.
	fn pass_end(&mut self, end: u64) {
		self.commit_seek_stale(end);
		self.skip_ordered(end);
		self.record.delivered.forget_below(end);
	}

	/// Let go of the heads asked below `next`, which an ordered read never goes back for:
	/// one still out would keep the read waiting on a fill it no longer polls.
	fn forget_heads_below(&mut self, next: u64) {
		if let Some(heads) = &mut self.heads {
			heads.fetching = heads.fetching.split_off(&next);
			heads.filled = heads.filled.split_off(&next);
		}
	}

	/// The lowest servable group past the last one returned, walking off everything the
	/// drift budget has convicted on the way.
	fn poll_peek_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Peeked>>> {
		loop {
			let next = self.next_key;
			self.sync();
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			let floor = next.max(self.floor());
			// One scan for the whole poll, so walking a backlog off stays linear in its size.
			let drift = ready!(self.poll_drift(&self.servable, waiter))?;
			self.probe(floor, &drift, waiter);
			// A time start's lookup the probe took in may have been refused.
			if let Some(err) = &self.filter.refused {
				return Poll::Ready(Err(err.clone()));
			}
			if let Some(misses) = &mut self.misses {
				misses.pick_up();
			}
			if let Some(peeked) = ready!(self.poll_next_with(floor, drift, waiter))?.settled() {
				return Poll::Ready(Ok(peeked));
			}
		}
	}

	/// [`Self::poll_peek_next`] once synced, from `floor`, judging against `drift`.
	fn poll_next_with(&mut self, mut floor: u64, mut drift: Drift, waiter: &kio::Waiter) -> Poll<Result<Walked>> {
		let end = self.end_key;
		self.poll_heads(waiter);
		// Where the gap below the candidate starts: groups stepped over as stale are cached.
		let mut from = floor;
		// The cached count the walk from `from` began at: a group cached past it may sit below
		// a key the walk already passed.
		let mut seen = None;
		let group = loop {
			let window = &self.filter.window;
			let polled = self.poll(waiter, |state| {
				state
					.poll_next_in_range(floor, end, window)
					.map_ok(|group| (group, state.cached))
			});
			// A moved window moved the servable edge `drift` was judged against. A feed found ended
			// settles the window first and starts over from the next key, as the arrival read does:
			// the window may now reach below groups this walk stepped over.
			let ended = matches!(polled, Poll::Ready(Ok((None, _))));
			if (ended || polled.is_pending()) && self.watch_time() {
				if ended {
					return Poll::Ready(Ok(Walked::Again));
				}
				drift = ready!(self.poll_drift(&self.servable, waiter))?;
				continue;
			}
			// A head the walk passed as stale is owed no more, so its fill holds nothing: with no
			// later group to hand out, open feed or ended, it would hold a bounded read's end.
			if !matches!(polled, Poll::Ready(Ok((Some(_), _)))) {
				self.expire_heads(&drift, waiter);
			}
			let (producer, cached) = ready!(polled)?;
			let began = *seen.get_or_insert(cached);
			let Some(producer) = producer else {
				// The feed ended, but a fill still owes a group. Its answer wakes us.
				if self.awaits_fill() {
					return Poll::Pending;
				}
				// Nothing reads the kept-out keys now: a read polled again asks anew.
				self.kept_out = None;
				// Deliberately no flush of `seek_pending` here: only a delivery commit
				// may count a conviction. This `None` can be an artifact of a floor
				// that will lower again. A conviction never committed is dropped
				// uncounted with the cursor.
				return Poll::Ready(Ok(Walked::Ended));
			};
			// In order means a group a fill still owes below this one comes first. Its
			// answer, or giving it up, wakes us.
			if self
				.misses
				.as_ref()
				.and_then(|misses| misses.lowest_wanted())
				.is_some_and(|wanted| wanted < producer.start)
			{
				return Poll::Pending;
			}
			let group = producer.consume();

			// The first group to arrive places a live join, which may land above it, and a
			// later one may settle where a time end falls.
			if !self.filter.window.is_settled() {
				self.sync();
				// The snapshot saw the pending window, which serves everything.
				if !self.filter.window.is_pending() {
					drift = ready!(self.poll_drift(&self.servable, waiter))?;
				}
				from = from.max(self.floor());
				if group.start < self.floor() || !self.filter.window.contains(group.start) {
					floor = floor.max(self.floor()).max(group.start.saturating_add(1));
					continue;
				}
			}

			// Skip a group the budget has given up on and keep scanning, so one poll
			// walks a whole backlog off rather than handing it out group by group.
			if let Some(stale) = ready!(self.poll_stale(group.start, &drift, waiter))? {
				// Not counted yet: a conviction is not permanent (the budget can widen,
				// the edge can be evicted), so the group may still be delivered.
				// Re-snapshot on every re-examination so the eventual count reflects the
				// group's latest observed content.
				self.seek_pending
					.insert(group.start, (group.content(), drift.named_for(group.start, stale)));
				floor = group.start.saturating_add(1);
				continue;
			}

			// In order means the group a waiting time start resolves to comes first, until the
			// budget gives up on it.
			if ready!(self.poll_time_start(from..group.start, &drift, waiter)) {
				continue;
			}

			// In order means a group the live feed still owes below this one comes first,
			// until the budget gives up on it. Its landing, its drop, or that verdict wakes us.
			// One that landed since the walk passed its key goes first: walk again from the
			// gap's start, since it may sit below a group stepped over as stale.
			if ready!(self.poll_owed(from..group.start, began, &drift, waiter))? {
				floor = from;
				seen = None;
				continue;
			}

			// A group missing its head comes from the fill asked for it, in its turn.
			let group = match self.lacks_head(&group) {
				false => group,
				true => {
					let key = group.start;
					if self
						.heads
						.as_ref()
						.is_none_or(|heads| !heads.fetching.contains_key(&key) && !heads.filled.contains_key(&key))
						&& self.misses.as_ref().is_none_or(|misses| misses.gone(key).is_none())
					{
						self.ask_head(key, waiter);
					}
					match self.heads.as_ref().and_then(|heads| heads.filled.get(&key)) {
						Some(head) => head.clone(),
						// Given up: past it, as past any group no fill can serve.
						None if self.misses.as_ref().is_some_and(|misses| misses.gone(key).is_some()) => {
							floor = key.saturating_add(1);
							continue;
						}
						None => {
							// The budget gives it up while the fill is out, as [`Self::poll_stale`] would.
							let Some(stale) = self.poll_head_stale(key, &drift, waiter) else {
								return Poll::Pending;
							};
							self.seek_pending
								.insert(key, (group.content(), drift.named_for(key, stale)));
							floor = key.saturating_add(1);
							continue;
						}
					}
				}
			};

			// A conviction the budget walked back: the group is handed over after all,
			// so it must never reach the stale count.
			self.seek_pending.remove(&group.start);
			break group;
		};

		Poll::Ready(Ok(Walked::Found(Peeked {
			group,
			arrival: None,
			rank: None,
		})))
	}

	fn advance_key(&mut self, group: group::Consumer) -> group::Consumer {
		self.next_key = group.start + 1;
		self.count_admitted();
		// The reader holds the group itself now, as on the arrival path.
		if let Some(misses) = &mut self.misses {
			misses.take_filled(group.start);
		}
		self.forget_heads_below(self.next_key);
		// The delivery commits everything the seek stepped over to reach this group.
		self.commit_seek_stale(self.next_key);
		group.cache_refresh();
		self.deliver(group)
	}

	/// Count the key path's convictions below `committed` into [`Self::stale`],
	/// exactly once each.
	///
	/// A conviction only becomes a real skip once a delivery commits past it. Until then
	/// the entry waits in [`Self::seek_pending`], where a delivered group removes itself
	/// (see [`Self::poll_next_with`]). `committed` must be the key watermark (one
	/// past the last delivery), which only rises. The seek's floor is NOT that: it
	/// includes the local floor, which can be lowered again, and a conviction it flushed could
	/// then be delivered after all.
	fn commit_seek_stale(&mut self, committed: u64) {
		let keep = self.seek_pending.split_off(&committed);
		for (key, (content, budget)) in std::mem::replace(&mut self.seek_pending, keep) {
			self.stale.add(content);
			// Given up for good now, so it is as reported as a write-off is: a key-order
			// reader tells its caller the group will not come.
			if self.drops.is_some()
				&& let Some(end) = key.checked_add(1)
			{
				self.record.pending.insert(key..end, Pending::own(Hole::stale(budget)));
			}
		}
	}
}

/// A cloneable handle to a subscriber's delivery preferences.
///
/// This updates the same subscription as the owning [`Subscriber`] without
/// borrowing its read cursor, so callers can change delivery priority, the max delay
/// budget, or group bounds while another task is waiting for groups.
#[derive(Clone)]
pub struct Control {
	subscription: Preferences,
	/// A plain cursor's servable window, republished when the ranges are replaced, so a
	/// group it handed out is judged against them before the cursor next reads. `None`
	/// for a reader that follows a route, which [`Self::mirror`] serves instead.
	republish: Option<Republish>,
	/// A reader that follows a route, whose copies take the new preferences at once.
	mirror: Option<super::resume::Mirror>,
	/// What [`Self::refresh`] asks.
	target: Target,
}

/// The track a reader's refresh asks: its own, or for a front's reader, the copy serving it.
#[derive(Clone)]
enum Target {
	Plain(kio::ConsumerPassive<TrackState>),
	Front(kio::ConsumerPassive<TrackState>),
}

impl Target {
	fn request(&self) -> Refreshing {
		match self {
			Self::Plain(state) => TrackState::request(state),
			Self::Front(logical) => Refreshing::front(logical),
		}
	}
}

/// What a [`Control`] needs to republish a plain cursor's [`Published`] window.
#[derive(Clone)]
struct Republish {
	state: kio::ConsumerPassive<TrackState>,
	published: kio::ProducerPassive<Published>,
}

impl Republish {
	/// Resolve the ranges in `preferences` as the cursor will, and publish them under the
	/// cap the cursor holds then, unless the cursor already published them or newer.
	fn publish(&self, preferences: &Preferences) {
		let Some(published) = self.published.upgrade() else {
			return;
		};
		let (ranges, since, revision) = {
			let current = preferences.read();
			let since = since_of(&current, current.ranges().map(|(key, _)| key));
			(current.ranges().collect::<Vec<_>>(), since, current.revision)
		};
		if published.read().revision >= revision {
			return;
		}
		let state = self.state.read();
		let since = |key: u64| since.get(&key).copied().unwrap_or_default();
		let window = Window::keyed_since(ranges, since, state.latest_live(), &*state);
		drop(state);
		let runs = Servable::of(&window, &Arc::default());
		if let Ok(mut current) = published.write()
			&& current.revision < revision
		{
			*current = Published::new(runs, window.budget(), revision, current.cap);
		}
	}
}

impl Control {
	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.subscription.read().subscription()
	}

	/// Replace this subscriber's preferences, updating the producer's aggregate.
	///
	/// Returns [`Error::Closed`] if the track already ended; the update is
	/// meaningless at that point and can usually be ignored.
	pub fn update(&self, subscription: Subscription) -> Result<()> {
		self.subscription.update(subscription)?;
		if let Some(republish) = &self.republish {
			republish.publish(&self.subscription);
		}
		if let Some(mirror) = &self.mirror {
			mirror.sync();
		}
		Ok(())
	}

	/// Ask for a group newer than the newest held, as [`Subscriber::refresh`] does.
	pub fn refresh(&self) -> Refreshing {
		self.target.request()
	}
}

impl Subscriber {
	/// Count the payload of the groups taken from now on only as the caller delivers it,
	/// through the returned [`stats::Bill`], rather than as it is read. A reader that drops
	/// some of what it reads, such as a gateway's jitter buffer, takes it before its first
	/// group, so what it drops counts nothing.
	pub fn bill(&mut self) -> stats::Bill {
		self.stats.bill()
	}

	/// The track's [`Info`], resolved when the subscription was established.
	///
	/// Free, unlike [`Consumer::info`]: subscribing already waited for the info
	/// (SUBSCRIBE_OK on the wire), so a subscriber always has it.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	/// Its [`path`](broadcast::Info::path) is what a catalog's relative `broadcast`
	/// references resolve against.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// Attribute the groups the drift budget skipped since the last read.
	fn count_stale(&mut self, meter: &stats::Meter) {
		// An untagged subscriber leaves the count where it is.
		if meter.is_tracked() {
			meter.stale(self.take_stale());
		}
	}

	/// The groups the drift budget skipped since the last call; see [`Cursor::take_stale`].
	pub(super) fn take_stale(&mut self) -> stats::Content {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.take_stale(),
			Inner::Resume(resume, _) => resume.take_stale(),
		}
	}

	/// Read this subscription's track cache without sharing its cursor.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn consume(&self) -> Consumer {
		let state = match &self.inner {
			Inner::Plain(cursor) => cursor.state.passive(),
			Inner::Resume(_, logical) => logical.state.passive(),
		};
		Consumer::new(self.name.clone(), state)
	}

	/// Create a handle for updating this subscriber's delivery preferences.
	pub fn control(&self) -> Control {
		match &self.inner {
			Inner::Plain(cursor) => Control {
				subscription: cursor.subscription.clone(),
				republish: Some(Republish {
					state: cursor.state.passive(),
					published: cursor.published.passive(),
				}),
				mirror: None,
				target: self.target(),
			},
			Inner::Resume(resume, _) => Control {
				subscription: resume.subscription().clone(),
				republish: None,
				mirror: Some(resume.mirror()),
				target: self.target(),
			},
		}
	}

	fn target(&self) -> Target {
		match &self.inner {
			Inner::Plain(cursor) => Target::Plain(cursor.state.passive()),
			Inner::Resume(_, logical) => Target::Front(logical.state.passive()),
		}
	}

	/// The next group to arrive, picking from those held unread in the subscription's
	/// [`Order`].
	///
	/// Returns each group it delivers exactly once. A reader that keeps up gets each group
	/// as it lands, out of key under network reordering or loss. One holding several unread,
	/// a backlog or a replayed cache, gets the newest first unless [`Order::Ascending`]: ask
	/// ascending to read them oldest first. A lower group that lands late is still
	/// delivered. Use [`Self::ordered`] if you only want groups whose key is higher than any
	/// previously returned.
	///
	/// Once means once per key: a group the publisher aborts and re-creates, or that
	/// a second route delivers too, is not handed out again. Once a group is past the
	/// budget below, the subscriber stops expecting every group before it, so a gap that
	/// old is never filled, which holds because a timed track refuses a group whose start
	/// rewinds. The exception is a cached group it skipped as stale, which a wider budget
	/// offers again.
	///
	/// Groups are semi-reliable, and a live join's `max` is the other thing (alongside
	/// eviction and a moving start) that decides which of them arrive: a group reached only
	/// through live joins that has drifted further behind the live edge than the widest
	/// tolerates is skipped rather than handed over, so a single read walks off a whole
	/// backlog. The default [`Start::LATEST`] takes the live edge and writes the rest off;
	/// a history range (a time, position, or oldest start) reads every group it covers. [`Consumer::fetch_group`] is the way to ask for one old group outright.
	/// Across same-identity route copies, the first group any copy holds in that order is
	/// delivered first.
	/// The budget remains attached to a returned group: if it stalls while newer data
	/// advances, its pending frame read ends with `Error::Stream(StreamError::Old)`.
	///
	/// Widening the ranges offers the groups they newly cover that the cache still holds,
	/// newest first unless [`Order::Ascending`]. Widening the
	/// budget offers the cached groups it skipped as stale and now covers the same way.
	/// Once the track finishes, a reader with nothing left in range ends.
	///
	/// A reader whose [`Subscription::ranges`] all end ends too, once every group in them
	/// was handed out, dropped, skipped as stale, or given up as unfillable, rather than
	/// waiting for an update to widen them: a reader that wants more keeps a range open. A
	/// track an origin serves from whichever of its routes is up ends
	/// the same way, once no route it left may still deliver a group in range.
	/// Later reads return `Ok(None)` immediately too. Widening the ranges with
	/// [`Self::update`] resumes reading the newly covered groups without replaying any.
	///
	/// A group one of [`Subscription::ranges`] starts or ends inside reads only the frames
	/// they cover there. One missing the frames asked for reads [`Error::Lagged`] rather
	/// than starting short.
	///
	/// Returns `Ok(Some(group))` when a group is available, `Ok(None)` when the track is
	/// finished or the ranges are read, or the error when the track has been aborted.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group(false, waiter)
	}

	/// [`Self::poll_recv_group`], picking the group ranked highest by the policy it would go out
	/// at now ([`Pick::Ranked`]) and handing it out only if it ranks above `above`, when given:
	/// one refused stays unread, and the read is `Pending` without parking on it. Nothing ranked
	/// lower holds back one ranked higher.
	#[cfg(feature = "async")]
	pub(crate) fn poll_recv_group_above(
		&mut self,
		above: Option<Rank>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		let admit = |_: &mut Self, reserved: &Reserved| {
			above.is_none_or(|above| reserved.rank().is_some_and(|rank| rank > above))
		};
		self.poll_group_in(false, Pick::Ranked, admit, waiter)
	}

	/// The next group an arrival read picks, or in key order for `ordered`, skipping any
	/// already handed out.
	fn poll_group(&mut self, ordered: bool, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group_in(ordered, Pick::Next, |_, _| true, waiter)
	}

	/// [`Self::poll_group`], picking as `pick` says, and refusing the group picked unless
	/// `admit` takes it.
	fn poll_group_in(
		&mut self,
		ordered: bool,
		pick: Pick,
		admit: impl FnOnce(&mut Self, &Reserved) -> bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		let res = self.poll_group_unsettled(ordered, pick, admit, waiter);
		// What the read settled is billed now, and pays what it can of its readers' debt. The
		// group it hands out stays above the fold until its reader accounts for it.
		let handed = match &res {
			Poll::Ready(Ok(Some(group))) => Some(group.start),
			_ => None,
		};
		self.settle_record(handed);
		res
	}

	fn poll_group_unsettled(
		&mut self,
		ordered: bool,
		pick: Pick,
		admit: impl FnOnce(&mut Self, &Reserved) -> bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		// Ahead of the meter: a read that parks again counts only what a peek skipped.
		let walk = idle::Walk::new(ordered);
		match &self.inner {
			Inner::Plain(cursor) if cursor.parked(walk, waiter) => {
				if cursor.stale != stats::Content::default() && self.stats.is_tagged() {
					self.count_stale(&self.stats.meter());
				}
				return Poll::Pending;
			}
			// A resumed read takes its copies' skips only on a full read, which counts them.
			Inner::Resume(resume, _) if resume.parked(walk, waiter) => return Poll::Pending,
			_ => {}
		}
		let res = match self.poll_peek_group(ordered, pick, waiter) {
			Poll::Ready(Ok(Some(reserved))) => match admit(self, &reserved) {
				true => return Poll::Ready(self.take(reserved).map(Some)),
				// Refused, it may age out with nothing else to wake the read, which then passes it.
				false => {
					self.watch_stale(&reserved, waiter);
					Poll::Ready(Ok(Some(reserved)))
				}
			},
			res => res,
		};
		// What the peek skipped for age counts even when nothing is handed out.
		self.count_stale(&self.stats.meter());
		match res {
			Poll::Ready(Ok(None)) => Poll::Ready(Ok(None)),
			// Refused: it stays unread. Picked first, so nothing it stays ahead of is admitted
			// either: by rank for a ranked read, or in the subscription's order.
			Poll::Ready(Ok(Some(_))) => Poll::Pending,
			res => res.map(|res| res.map(|_| None).map_err(Error::from)),
		}
	}

	/// Park `waiter` on group `reserved` going stale, as the read that reserved it judges it.
	pub(super) fn watch_stale(&mut self, reserved: &Reserved, waiter: &kio::Waiter) {
		match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), _) => cursor.watch_stale(reserved.key(), waiter),
			(Inner::Resume(resume, _), Reserved::Resume(candidate)) => resume.watch_stale(candidate, waiter),
			(Inner::Resume(..), Reserved::Plain(_)) => unreachable!("a resumed read reserves through a copy"),
		}
	}

	/// Reserve the next group not yet handed out, without moving past it: [`Self::take`]
	/// hands out that exact group, even if its producer evicted it meanwhile.
	pub(super) fn poll_peek_group(
		&mut self,
		ordered: bool,
		pick: Pick,
		waiter: &kio::Waiter,
	) -> Poll<std::result::Result<Option<Reserved>, Failure>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				// A front's copy learns it is read in key order only from the read.
				if ordered && !cursor.key_order {
					cursor.key_order = true;
					cursor.count_admitted();
				}
				let walk = idle::Walk::new(ordered);
				if cursor.parked(walk, waiter) {
					return Poll::Pending;
				}
				let mut idle = idle::Idle::start(&mut cursor.idle, waiter);
				// Taken once for the whole read: taking it again may retire it for a fresh one,
				// dropping what the read registered on so far.
				let parked = idle.waiter();
				// A group this read found due but could not let go.
				let mut kept = None;
				let polled = loop {
					let peeked = match ordered {
						true => cursor.poll_peek_next(parked),
						false => cursor.poll_peek_recv(pick, parked),
					};
					let peeked = match peeked {
						Poll::Pending => {
							// A read that only skipped since its last hand-out settles its write-offs too.
							cursor.retire_written_off();
							break match !self.parks && cursor.is_exhausted(parked) {
								true => {
									if ordered && let Some(end) = cursor.filter.window.end() {
										cursor.pass_end(cursor.end_key.map_or(end, |cap| cap.min(end)));
									}
									Poll::Ready(Ok(None))
								}
								false => Poll::Pending,
							};
						}
						// Classified by the cursor's own filter, which only its sync just now set.
						Poll::Ready(Err(err)) => {
							break Poll::Ready(Err(match cursor.filter.refused.is_some() {
								true => Failure::Refused(err),
								false => Failure::Ended(err),
							}));
						}
						Poll::Ready(Ok(None)) => break Poll::Ready(Ok(None)),
						Poll::Ready(Ok(Some(peeked))) => peeked,
					};
					// A bounded range reads a group held from before it asked only while the max
					// age keeps it fresh: one that outlived it unfed leaves the cache, so the read
					// finds a miss and asks upstream, as it would had the cache never held it. One
					// that stays, as on a closed copy, is served as held.
					let key = peeked.group.start;
					if kept != Some(key) && cursor.filter.window.reads_bounded(key) {
						let opened = cursor.subscription.opened();
						let due = cursor.state.read().expiring(key, opened);
						if due.is_some() {
							drop(peeked);
							if !TrackState::expire(due, key, opened) {
								kept = Some(key);
							}
							continue;
						}
					}
					if !cursor.record.delivered.contains(peeked.group.start) {
						break Poll::Ready(Ok(Some(Reserved::Plain(peeked))));
					}
					// A replay advances only this copy's cursor, as an ordinary read would.
					cursor.take(peeked);
				};
				idle.finish(&mut cursor.idle, walk, polled.is_pending());
				polled
			}
			Inner::Resume(resume, logical) => {
				let polled = resume.poll_peek_group(ordered, pick, self.parks, &mut logical.record, waiter);
				polled.map(|res| res.map(|candidate| candidate.map(|candidate| Reserved::Resume(Box::new(candidate)))))
			}
		}
	}

	/// Whether this route copy accounts for every key of `gaps`, which none of the logical
	/// readers that handed out `logical` did: what this copy took itself, wrote off, or gave
	/// up counts, as [`Cursor::accounts`] has it. A copy that is another front's logical
	/// track judges across its own copies.
	pub(super) fn accounts_for(
		&mut self,
		logical: &[&Delivered],
		gaps: &[ops::Range<u64>],
		waiter: &kio::Waiter,
	) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.accounts(gaps, waiter),
			Inner::Resume(resume, own) => {
				let mut taken = Vec::with_capacity(logical.len() + 1);
				taken.push(&own.record.delivered);
				taken.extend_from_slice(logical);
				let gaps: Vec<ops::Range<u64>> = gaps
					.iter()
					.flat_map(|gap| own.record.delivered.gaps(gap.clone()))
					.collect();
				resume.accounts(&taken, &gaps, waiter)
			}
		}
	}

	/// Ask this route copy's fills for the keys of `unproven` that a front's resumed reader
	/// owes and its track cannot prove skipped, once its feed no longer delivers them, as
	/// [`Cursor::ask_kept_out`] does for a cursor's own: its track forgets a skip it was told
	/// once the pool's expiry window passes, and only a fill asks upstream again. A copy that
	/// is another front's logical track asks its serving copy the same way, one level per nesting.
	///
	/// Returns the keys of `unproven` those fills gave up (refused, unfillable, or stale), which
	/// the reader counts as accounted, as one cursor does.
	pub(super) fn ask_unproven(&mut self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.ask_unproven(unproven, waiter),
		};
		let mut kept = cursor.routed_out.take().unwrap_or_default();
		cursor.judge_unproven(&mut kept, unproven.clone(), waiter);
		let given_up = kept.misses.given_up();
		let given_up = unproven
			.iter()
			.flat_map(|run| {
				given_up
					.overlapping(run)
					.map(|gone| gone.start.max(run.start)..gone.end.min(run.end))
			})
			.collect();
		cursor.routed_out = Some(kept);
		given_up
	}

	/// Whether a group in `groups` may still land for this subscriber, by the rule
	/// [`Consumer::may_land`] applies: a front's logical track asks every route copy it still
	/// keeps, since one it replaced may land a group the serving copy never will.
	pub(super) fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => {
				!cursor.state.is_closed() && cursor.state.read().may_land(groups, floor, grace, delivered, waiter)
			}
			Inner::Resume(resume, _) => resume.may_land(groups, floor, grace, delivered, waiter),
		}
	}

	/// Whether an ordered read here still waits for a group in `groups`: one a fill it asked
	/// has yet to answer, one whose head a bounded window asked for, or one this received
	/// copy's live feed owes within its arrival grace (see `TrackState::owed`). Parks `waiter`
	/// until that grace folds. A front's logical track asks the route copies it keeps.
	pub(super) fn owes(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> bool {
		let cursor = match &self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.owes(groups, waiter),
		};
		if groups.is_empty() {
			return false;
		}
		if cursor.misses.as_ref().is_some_and(|misses| misses.wants(&groups)) {
			return true;
		}
		// The live feed counts a group whose head is still asked for as arrived.
		if (cursor.heads.as_ref()).is_some_and(|heads| heads.fetching.range(groups.clone()).next().is_some()) {
			return true;
		}
		let state = cursor.state.read();
		let Some(owed) = cursor.unanswered(&state, groups) else {
			return false;
		};
		if let Some(folds) = state.arrivals.folds_at(owed, state.arrival_grace()) {
			state.cache.watch_wall(folds, waiter);
		}
		true
	}

	/// The parts of `groups` the publisher declared skipped, as this subscriber knows them: a
	/// front's logical track counts every route it holds.
	/// Parks `waiter` until a change while some of `groups` is not.
	pub(super) fn skipped_in(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let mut found = RangeSet::new();
				match cursor.state.poll(waiter, |state| skips(state, &groups, &mut found)) {
					Poll::Ready(Err(state)) => state.skipped_in(groups),
					_ => found,
				}
			}
			Inner::Resume(resume, _) => resume.skipped_in(groups, waiter),
		}
	}

	/// Hand out the group a [`Self::poll_peek_group`] on this subscriber reserved.
	pub(super) fn take(&mut self, reserved: Reserved) -> Result<group::Consumer> {
		let meter = self.stats.meter();
		let ordered = reserved.ordered();
		let res = match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), Reserved::Plain(peeked)) => Ok(cursor.take(peeked)),
			(Inner::Resume(resume, _), Reserved::Resume(candidate)) => resume.take(*candidate),
			_ => unreachable!("a reservation is taken from the subscriber that made it"),
		};
		if let Ok(group) = &res {
			self.hand_out(group.start, ordered);
		}
		self.count_stale(&meter);
		res.map(|group| group.with_meter(meter))
	}

	/// How many groups this read's track cached so far, fetched ones included; see
	/// [`Self::cached_in`]. A front's logical track caches none of its own.
	pub(super) fn cached(&self) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().cached,
			Inner::Resume(..) => 0,
		}
	}

	/// Whether a group in `groups` that a read in key order here hands out was cached after
	/// the first `seen`, as [`Self::cached`] counts them: the check `Cursor::poll_owed` makes.
	pub(super) fn cached_in(&self, seen: u64, groups: &RangeSet<u64>) -> bool {
		let Inner::Plain(cursor) = &self.inner else {
			return false;
		};
		let state = cursor.state.read();
		// Nothing cached since leaves no slot to look up.
		state.cached > seen
			&& groups.iter().any(|run| {
				(state.walk(run.start, cursor.end_key, &cursor.filter.window))
					.take_while(|slot| slot.group.start < run.end)
					.any(|slot| slot.cached > seen)
			})
	}

	/// Forget the parked group read: a group was cached that the caller saw before its wake
	/// reached the read.
	pub(super) fn disarm(&mut self) {
		if let Inner::Plain(cursor) = &mut self.inner {
			idle::Idle::disarm(&mut cursor.idle);
		}
	}

	/// Pass every key below `end` for good, as an ordered read does once it returns a gap ending
	/// there: no group below it is handed out after the gap, and no fill still owes one. Unlike
	/// [`Cursor::pass_end`], stale convictions below it are let go rather than committed: the read
	/// already accounted for every key below the gap, and the gap itself names those in it, so
	/// committing them would report the same groups twice.
	fn pass_gap(&mut self, end: u64) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.skip_ordered(end);
				cursor.record.delivered.forget_below(end);
			}
			Inner::Resume(..) => self.skip_ordered(end),
		}
	}

	/// Pass groups another route copy handed out, preserving the arrival cursor and bounds.
	pub(super) fn skip_ordered(&mut self, floor: u64) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.skip_ordered(floor),
			Inner::Resume(resume, logical) => {
				// What it handed out moves, which nothing it parked on notifies.
				if !logical.record.delivered.covers(0..floor) {
					resume.disarm();
				}
				// Its retention decisions also need the containing reader's past prefix.
				// This records what is no longer owed, without handing a group out.
				logical.record.delivered.forget_below(floor);
			}
		}
	}

	/// Keep group `key`, handed out and waiting on its publisher for stream credit, out of the
	/// record's fold until it is released with `None` or given back: a group that outranks it
	/// may still take its place, which takes back what its publisher told its wire of it.
	#[cfg(feature = "async")]
	pub(crate) fn hold(&mut self, key: Option<u64>) {
		self.held = key;
		if let Inner::Resume(resume, _) = &mut self.inner {
			resume.hold(key);
		}
	}

	/// Take back group `key`, handed out by an unordered read and never read, so a read hands
	/// it out again while it is cached and wanted, as one never handed out. A publisher whose
	/// stream for it waited for credit leaves it to the cache this way when a higher-ranked
	/// group takes the stream's place.
	#[cfg(feature = "async")]
	pub(crate) fn give_back(&mut self, key: u64) {
		self.held.take_if(|held| *held == key);
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.give_back(key),
			Inner::Resume(resume, logical) => {
				logical.record.delivered.remove(key..key + 1);
				resume.give_back(key);
			}
		}
	}

	/// Record `key` as handed out. An ordered read never goes back, and any reader
	/// stops expecting what is past its budget, so only the gaps within it cost memory.
	fn hand_out(&mut self, key: u64, ordered: bool) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.hand_out(key, ordered),
			Inner::Resume(resume, logical) => {
				let record = &mut logical.record;
				if ordered {
					// What a copy gave up below the group is the reader's gap, reported before the
					// group: taken first, since passing the keys below counts them handed out, and
					// a copy reports none it counts so.
					for (run, hole) in resume.take_drops_below(key, &record.delivered) {
						record.pending.insert(run, Pending::own(hole));
					}
					record.delivered.forget_below(key);
				}
				record.delivered.insert(key);
				resume.forget_past_budget(&mut record.delivered);
			}
		}
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms` now: one
	/// landing there would be written off. The terms are the reader's whose `delivered` this is,
	/// which a front's copy, its ranges raised to a resume point, cannot judge by its own. No gap
	/// at or above `keep` is forgotten.
	pub(super) fn forget_past_budget(&self, delivered: &mut Delivered, terms: FoldTerms, keep: Option<u64>) {
		match &self.inner {
			Inner::Plain(cursor) => cursor.forget_past_budget(delivered, terms, keep),
			Inner::Resume(resume, _) => resume.forget_past(delivered, terms, keep),
		}
	}

	/// How many runs of groups this subscriber's arrival read owes.
	#[cfg(test)]
	pub(super) fn owed_runs(&self) -> usize {
		match &self.inner {
			Inner::Plain(cursor) => cursor.filter.owed.len(),
			Inner::Resume(..) => 0,
		}
	}

	/// The front's reader this subscriber resumes through.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn resumed(&self) -> &super::resume::Subscriber {
		match &self.inner {
			Inner::Resume(resume, _) => resume,
			Inner::Plain(_) => panic!("not a front's subscriber"),
		}
	}

	/// How many runs of handed-out groups this subscriber remembers.
	#[cfg(test)]
	pub(super) fn delivered_runs(&self) -> usize {
		self.record().delivered.runs()
	}

	/// Bill what this reader settled, retire the gaps its ranges left behind, and pay what it
	/// can of the debt its track left its readers.
	pub(super) fn settle_record(&mut self, handed: Option<u64>) {
		let from = self.floor().unwrap_or(0);
		let held = self.held;
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let window = &cursor.filter.window;
				let state = &cursor.state;
				let reader = Standing {
					from,
					handed,
					held,
					ranges: window.is_settled().then(|| window.groups().cloned()).flatten(),
				};
				let skips: Option<&dyn SkipLookup> = cursor.drops.is_none().then_some(state);
				match cursor.misses.as_deref_mut() {
					Some(misses) => cursor
						.record
						.settle_with(|| state.read().cache.clone(), misses, reader, skips),
					None => cursor
						.record
						.settle_with(|| state.read().cache.clone(), &mut (), reader, skips),
				}
			}
			Inner::Resume(resume, logical) => {
				let reader = Standing {
					from,
					handed,
					held,
					ranges: resume.ranges(),
				};
				let state = &logical.state;
				let skips: Option<&dyn SkipLookup> = Some(&**resume);
				logical
					.record
					.settle_with(|| state.read().cache.clone(), &mut (), reader, skips)
			}
		}
	}

	/// Leave this reader's track's readers `debt` to pay, as a reclaim that found nothing cheaper
	/// to shed would, so the next settle folds what each record settled for good.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn owe(&self, mut debt: u64) {
		let cache = match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.clone(),
			Inner::Resume(_, logical) => logical.state.read().cache.clone(),
		};
		cache.owe_readers(&mut debt);
	}

	/// What this reader settled.
	pub(crate) fn record(&self) -> &Record {
		match &self.inner {
			Inner::Plain(cursor) => &cursor.record,
			Inner::Resume(_, logical) => &logical.record,
		}
	}

	/// What this reader settled, for its publisher to record what its wire was told.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn record_mut(&mut self) -> &mut Record {
		match &mut self.inner {
			Inner::Plain(cursor) => &mut cursor.record,
			Inner::Resume(_, logical) => &mut logical.record,
		}
	}

	/// Forget what this reader reported of `range`, which its publisher never told its wire: a
	/// run given up below where delivery starts. Ranges that later ask for it report it again,
	/// on a front through whichever copy serves then.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn untell(&mut self, range: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.record.untell(range),
			Inner::Resume(resume, logical) => {
				logical.record.untell(range.clone());
				resume.untell(range);
			}
		}
	}

	/// Record `key` as final in `reported` when this subscriber is already tracking drops, so a
	/// front's copy coalesces each handed-out group with the skipped runs between them without
	/// adding runs to a copy that never polls drops.
	pub(super) fn settle_if_dropping(&mut self, key: u64) {
		let Some(end) = key.checked_add(1) else {
			return;
		};
		match &mut self.inner {
			Inner::Plain(cursor) if cursor.drops.is_some() => {
				cursor.record.tell(key..end, Report::Final);
			}
			Inner::Resume(_, logical) if logical.dropping => {
				logical.record.tell(key..end, Report::Final);
			}
			_ => {}
		}
	}

	/// Rescan the track's recorded drops on the next drop poll, once delivery has widened below
	/// where an earlier start held drops back.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn rescan_drops(&mut self) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.record.rescan = true,
			// Each copy scans its own drops, and the reader the skips its copies declared.
			Inner::Resume(resume, logical) => {
				logical.record.rescan = true;
				resume.rescan_drops();
			}
		}
	}

	/// How many runs of groups written off as stale this subscriber remembers.
	#[cfg(test)]
	fn written_off_runs(&self) -> usize {
		match &self.inner {
			Inner::Plain(cursor) => cursor.record.written_off.iter().count(),
			Inner::Resume(..) => 0,
		}
	}

	/// Whether an unread cached group needs this subscription, without moving its cursor.
	pub(super) fn has_unread_group(&self, unread: &Unread<'_>) -> bool {
		let cursor = match &self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.has_unread_group(unread),
		};
		let state = cursor.state.read();
		// A finite budget skips the cache below its floor at once, so it is not unread.
		let budget = cursor.filter.window.budget().clamped(state.max_age_bound());
		let floor = cursor.floor().max(budget.floor(state.live_floor)).max(unread.start);
		let eligible = |key: u64| {
			key >= floor
				&& super::subscription::before_end(key, unread.end)
				&& cursor.filter.window.contains(key)
				&& !unread.delivered.contains(key)
		};
		// What a widening owes, the walk has yet to take in, or lifting the local cap would:
		// a group past it is unread, not gone.
		let owed = cursor.owed(&Admitted::new(&cursor.filter.window, cursor.floor(), None));
		let last = unread.end.map(|end| end.checked_sub(1));
		let owed = || {
			owed.iter().any(|run| {
				let end = match last {
					Some(Some(last)) => (*run.end()).min(last),
					Some(None) => return false,
					None => *run.end(),
				};
				*run.start() <= end
					&& state
						.lookup
						.range(*run.start()..=end)
						.any(|(key, slot)| eligible(*key) && slot.is_walked())
			})
		};
		state.readable()
			&& (state.arrivals_from(cursor.index).any(|entry| {
				eligible(entry.key)
					&& state
						.lookup
						.get(&entry.key)
						.is_some_and(|slot| slot.stamp == entry.stamp && slot.is_walked())
			}) || owed())
	}

	/// The keys that landed on this copy since the last call, below `below`.
	pub(super) fn late(&mut self, below: u64) -> Vec<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.late(below),
			Inner::Resume(resume, _) => resume.late(below),
		}
	}

	/// Report the groups that landed below where this key-order reader had read, which it
	/// never hands out, as given up `Old`. A group it handed out or judged stale is already
	/// settled, so the record blocks it.
	fn note_late(&mut self) {
		let mut late = match &mut self.inner {
			Inner::Plain(cursor) => cursor.late(cursor.next_key),
			Inner::Resume(resume, logical) => resume.late(logical.record.delivered.floor()),
		};
		// A copy's window can be wider than this reader's ranges and bounds, so a late key they
		// leave out is no gap of this reader's, as the plain path's window already clips it.
		if matches!(self.inner, Inner::Resume(..)) {
			late.retain(|key| !self.runs_in_range(*key, key.saturating_add(1)).is_empty());
		}
		let record = match &mut self.inner {
			Inner::Plain(cursor) => &mut cursor.record,
			Inner::Resume(_, logical) => &mut logical.record,
		};
		for key in late {
			if let Some(end) = key.checked_add(1) {
				DropCursor::give_up(record, key..end, Hole::superseded());
			}
		}
	}

	/// Record `key` as served, so no cut or drop of it is reported afterwards.
	fn settle(&mut self, key: u64) {
		if let Some(end) = key.checked_add(1) {
			self.settle_range(key..end);
		}
	}

	/// The drops reported to an [`Ordered`] and taken back since the last call, which a
	/// widened budget asks again (see [`Cursor::rejudge`]).
	fn take_withdrawn(&mut self) -> RangeSet<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.withdrawn.as_mut().map(std::mem::take).unwrap_or_default(),
			Inner::Resume(..) => RangeSet::new(),
		}
	}

	/// Record `keys` as served or reported, so no cut or drop of them is reported again.
	fn settle_range(&mut self, keys: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.record.tell(keys, Report::Final);
				// The walk parked on these keys may now pass them, and nothing notifies it.
				idle::Idle::disarm(&mut cursor.idle);
			}
			Inner::Resume(resume, logical) => {
				logical.record.tell(keys.clone(), Report::Final);
				resume.settle_own(keys);
			}
		}
	}

	/// The ordered read reading this copy told `keys` as a gap. Where the track's own publisher
	/// still owes them, this copy stops waiting on them (see [`Cursor::unanswered`]); a received
	/// copy's live feed judges its own debt.
	pub(super) fn settle_own(&mut self, keys: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				if cursor.state.read().own_publisher() {
					cursor.record.tell(keys, Report::Final);
					idle::Idle::disarm(&mut cursor.idle);
				}
			}
			Inner::Resume(resume, _) => resume.settle_own(keys),
		}
	}

	/// Pending while a waiting time start below `end` holds back a gap an [`Ordered`] read at
	/// `from` would return; see [`Cursor::poll_gap_held`]. A resumed reader's own window owes
	/// every key from the read until a copy places its time starts, so [`Self::next_in_range`]
	/// already holds such a gap.
	fn poll_gap_held(&mut self, from: u64, end: u64, waiter: &kio::Waiter) -> Poll<()> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_gap_held(from, end, waiter),
			Inner::Resume(..) => Poll::Ready(()),
		}
	}

	/// The key cursor behind [`Ordered`], which owns the only public door to it.
	pub(super) fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group(true, waiter)
	}

	/// Read this track's groups in key order instead of arrival order.
	///
	/// Consumes the subscriber, so one handle carries exactly one cursor: an
	/// arrival-order [`Subscriber`] or a key-order [`Ordered`], never both at once.
	/// The two advance independently, and interleaving them produces a group stream that
	/// is neither, which is why the choice is a handle rather than a method.
	pub fn ordered(mut self) -> Ordered {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.withdrawn = Some(RangeSet::new());
				cursor.key_order = true;
				cursor.count_admitted();
			}
			Inner::Resume(_, logical) => logical.key_order = true,
		}
		Ordered {
			inner: self,
			held: None,
			gaps: BTreeMap::new(),
			at: 0,
			started: false,
			idle: None,
		}
	}

	/// Whether `other` was cloned from this subscriber (shares the same underlying state).
	pub fn is_clone(&self, other: &Self) -> bool {
		match (&self.inner, &other.inner) {
			(Inner::Plain(a), Inner::Plain(b)) => a.state.is_clone(&b.state),
			(Inner::Resume(a, _), Inner::Resume(b, _)) => a.subscription().same_channel(b.subscription()),
			_ => false,
		}
	}

	/// Where delivery starts once `opening.first` goes out first: the lowest group below it this
	/// read holds unread and `opening.serves`, or no higher than where the source's feed starts,
	/// passing every group from there that was given up or is held and can't be served. Never
	/// above the first group out, which is served.
	///
	/// A read handing out the newest first has yet to deliver the groups it holds below the
	/// first out, and a newer group's stream can beat where the source's feed starts: resolving
	/// from the first group alone would drop the older ones for good.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn delivery_start<V: Eq + Clone>(&self, opening: Opening<'_, V>) -> u64 {
		let Opening {
			first,
			source,
			given_up,
			serves,
		} = opening;
		let held_below = |from: u64| self.lowest_unread(from).filter(|held| held.start < first);
		let mut lowest = first;
		let mut from = 0;
		while let Some(held) = held_below(from) {
			from = held.start + 1;
			if serves(&held) {
				lowest = held.start;
				break;
			}
		}
		let mut start = source.map_or(lowest, |source| source.min(lowest));
		// This stops at the lowest servable group at the latest. Adjacent runs given up with
		// different errors stay separate, so walk them all.
		while start < first {
			let given_up = given_up.get_key_value(&start).map(|(run, _)| run.end);
			let unservable = || {
				let held = held_below(start)?;
				(held.start == start && !serves(&held)).then_some(start + 1)
			};
			match given_up.or_else(unservable) {
				Some(end) => start = end.min(first),
				None => break,
			}
		}
		start
	}

	/// The lowest group at or above `from` an arrival read holds unread, on any copy it reads:
	/// a read handing out the newest first has yet to deliver it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.lowest_unread(from),
			Inner::Resume(resume, _) => resume.lowest_unread(from),
		}
	}

	/// The lowest group at or above `from` an arrival read holds unread that `delivered` lacks
	/// and some budget still reads: past any one stale even at its track's max age bound,
	/// judged by the read that holds it.
	pub(super) fn lowest_owed(&mut self, from: u64, delivered: &Delivered) -> Option<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.lowest_owed(from, delivered),
			Inner::Resume(resume, _) => resume.lowest_owed(from, delivered),
		}
	}

	/// Poll for where the source's feed starts, raised to this cursor's floor, once
	/// resolved: the first group a publisher tells its peer it serves. A feed starting
	/// below the floor serves the floor's group too, and a fill this cursor waits on starts it
	/// lower still. `None` when the source declares none and no fill is out.
	///
	/// Where a reader that waits on each group in key starts when [`Self::floor`] names
	/// none: groups arrive newest first, so the first to arrive is not the oldest served.
	///
	/// Pending too while a time start waits on the groups held to place it, since where its
	/// range starts is unknown until then, unless the floor sits at or past that time, as a
	/// pre-lite-07 wire's start does: the group containing it is out of range then. Likewise
	/// while a live join waits on its upstream's answer or a group starting to place it: a
	/// start answered before then names none for it, for good.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn poll_start(&mut self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		self.poll_start_from(true, waiter)
	}

	/// [`Self::poll_start`] without the fill this cursor waits on: only where the source says
	/// its feed starts, raised to the floor. A pre-lite-06 join at the latest group reaches
	/// below its first group only for that, never for history a reader's fill asks.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "session-only"))]
	pub(crate) fn poll_declared_start(&mut self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		self.poll_start_from(false, waiter)
	}

	/// [`Self::poll_start`], lowered to the fill this cursor waits on if `fills`.
	pub(super) fn poll_start_from(&mut self, fills: bool, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.poll_start(fills, waiter),
		};
		let start = ready!(Consumer::poll_state_start(&cursor.state, waiter));
		cursor.sync();
		let floor = cursor.min_key;
		// A refused read places nothing more: its next read fails with the refusal.
		let unplaced = |filter: &Filter| {
			filter.refused.is_none() && (filter.window.is_waiting_above(floor) || filter.window.is_reaching())
		};
		if unplaced(&cursor.filter) {
			// Registered before syncing again, so a change placing it after this wakes it, such
			// as the upstream's answer to the range asked, a live group starting, or a group
			// placing a time. A closed track places it at once, since nothing more can arrive.
			let window = &cursor.filter.window;
			let closed = cursor
				.state
				.poll(waiter, |state| {
					state.watch_starts(waiter);
					state.watch_places(window.asks(), waiter);
					Poll::<()>::Pending
				})
				.is_ready();
			cursor.sync();
			if !closed && unplaced(&cursor.filter) {
				return Poll::Pending;
			}
		}
		let start = start.map(|start| start.max(cursor.floor()));
		let filling = (cursor.misses.as_ref())
			.filter(|_| fills)
			.and_then(|misses| misses.lowest());
		Poll::Ready(match (start, filling) {
			(Some(start), Some(filling)) => Some(start.min(filling)),
			(start, filling) => start.or(filling),
		})
	}

	/// The lowest group this subscriber's ranges name, as resolved here when it last read:
	/// `None` while one reaches back to the oldest group still around, or a live join still
	/// waits on the first group from the live feed.
	///
	/// Where a reader that waits on each group in key starts, rather than at whatever
	/// arrives first, which newest-first delivery makes the latest.
	pub fn floor(&self) -> Option<u64> {
		let start = match &self.inner {
			Inner::Plain(cursor) => cursor.filter.window.start(),
			Inner::Resume(resume, _) => resume.floor(),
		};
		Some(start?.max(self.bounds().start))
	}

	/// Each of this subscriber's ranges keyed in `keys` as resolved here, in that order: its
	/// first group and exclusive end, `None` while open, or `None` for one whose start still
	/// waits on the live feed or a lookup, or that isn't held. One empty as given, or that only
	/// resolves empty, ends at or below its start.
	///
	/// A publisher tells its peer where a live join or time start landed, which the peer
	/// can't work out from the groups it receives. Settles the ranges once for the batch, so
	/// asking for k of them costs O(k log n) past that.
	pub(crate) fn resolved_keys(&mut self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<Resolved>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				keys.into_iter()
					.map(|key| cursor.filter.window.resolved_key(key))
					.collect()
			}
			Inner::Resume(resume, _) => resume.resolved_keys(keys),
		}
	}

	/// Whether what this subscriber reads says where the live feed is: a local track does, and a
	/// lite copy once its upstream answered with the edge, or on a wire before lite-07 once it
	/// holds a live group, or once it ended (see [`Producer::await_edge`],
	/// [`Producer::edge_from_groups`]). `false` while a front's reader has no copy serving.
	/// Registers `waiter` for the answer, the end, or the first live group starting.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn knows_edge(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let known = |state: &TrackState| {
					let ended = state.outcome.is_final() || state.declared().is_some();
					match state.edge {
						EdgeSource::Cache => true,
						EdgeSource::Answer { answered } => answered || ended,
						EdgeSource::FirstGroup { .. } => state.largest().is_some() || ended,
					}
				};
				let polled = cursor.state.poll(waiter, |state| match known(state) {
					true => Poll::Ready(()),
					false => Poll::Pending,
				});
				match polled {
					Poll::Ready(Ok(())) => true,
					Poll::Ready(Err(state)) => known(&state),
					Poll::Pending => false,
				}
			}
			Inner::Resume(resume, _) => resume.knows_edge(waiter),
		}
	}

	/// What this subscriber gave up below `below` and queued without judging anything anew, for
	/// a front's ordered read about to pass those keys (see [`resume::Subscriber::take_drops_below`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn take_queued_drops(&mut self, below: u64) -> Vec<(ops::Range<u64>, Hole)> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let mut taken = Vec::new();
				while let Poll::Ready(drop) = cursor.poll_drop(false, &kio::Waiter::noop()) {
					taken.push(drop);
				}
				taken
			}
			Inner::Resume(resume, logical) => {
				let mut taken: Vec<_> = std::iter::from_fn(|| logical.record.next_pending(logical.key_order)).collect();
				taken.extend(resume.take_drops_below(below, &logical.record.delivered));
				taken
			}
		}
	}

	/// Whether this subscriber reads the track's own publisher's copy, which holds every group
	/// it produced and still keeps, so a range resolved here is what the source answers.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reads_source(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().own_publisher(),
			Inner::Resume(resume, _) => resume.reads_source(waiter),
		}
	}

	/// Where the source starts a range from `start`, below `end` when bounded, for a reader
	/// told of its misses from `reach`, read on the track's own publisher's copy (see
	/// [`Self::reads_source`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn source_start(
		&mut self,
		start: u64,
		reach: u64,
		end: Option<u64>,
		waiter: &kio::Waiter,
	) -> SourceStart {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().source_start(start, reach, end),
			Inner::Resume(resume, _) => resume.source_start(start, reach, end, waiter),
		}
	}

	/// Whether the copy this subscriber reads places a range only where its publisher would,
	/// from that publisher's answer for it or groups proving it, so [`Self::resolved_keys`]
	/// needs no other range answered first. `false` while a front's reader has no copy serving.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn places_as_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().anchors == Anchors::Wire,
			Inner::Resume(resume, _) => resume.places_as_upstream(waiter),
		}
	}

	/// Where a live join placed at `placed` starts under `budget`. A publisher passes
	/// [`Duration::MAX`] so only the serving copy's own bound limits the history it
	/// reports. See [`TrackState::join_start`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().join_start(placed, budget),
			Inner::Resume(_, logical) => match logical.state.read().routes.clone() {
				Some(routes) => routes.serving().map_or(placed, |copy| copy.join_start(placed, budget)),
				None => placed,
			},
		}
	}

	/// The first group held from `placed` up that `budget` leaves fresh, read on the copy this
	/// subscriber reads; see [`TrackState::fresh_start`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().fresh_start(placed, budget, cap),
			Inner::Resume(_, logical) => match logical.state.read().routes.clone() {
				Some(routes) => routes
					.serving()
					.map_or(placed, |copy| copy.fresh_start(placed, budget, cap)),
				None => placed,
			},
		}
	}

	/// The first drop of `run` this subscriber's track holds that settles it, with why, which a
	/// start lowered to it owes once [`Self::untell`] forgot it: a stale one only under the
	/// budget and coverage its drop scan judges by. A front's reader reads its retained skips and
	/// its serving copy's drops, less what another copy may still deliver, as its polls report
	/// them. Looked up one at a time, so a caller walking a long history holds none of it.
	/// Pending, parking `waiter`, while a front's serving route has yet to answer: no verdict is
	/// known there yet, which is not the same as none.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn next_settled_drop(
		&self,
		run: ops::Range<u64>,
		waiter: &kio::Waiter,
	) -> Poll<Option<(ops::Range<u64>, Hole)>> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let coverage = cursor.coverage();
				let state = cursor.state.read();
				let budget = cursor.filter.window.budget().clamped(state.max_age_bound());
				Poll::Ready(state.next_settled_drop(run, &budget, &coverage))
			}
			Inner::Resume(resume, logical) => resume.next_settled_drop(run, &logical.record.delivered, waiter),
		}
	}

	/// This subscriber's ranges keyed in `keys` while their time starts wait on the groups
	/// held to place them, or on its route copies for a reader following them: each one's
	/// time, and the exclusive end it resolved to. `None` for one that resolved.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn waiting_keys(&mut self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<(u64, Option<u64>)>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				keys.into_iter()
					.map(|key| cursor.filter.window.waiting_key(key))
					.collect()
			}
			Inner::Resume(resume, _) => resume.waiting_keys(keys),
		}
	}

	/// The ranges covering group `key`, by key, each with how long it keeps the group worth
	/// delivering once superseded: a range not yet placed may cover any group up to its end.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn covering(&mut self, key: u64) -> Vec<(u64, Duration)> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				let window = &cursor.filter.window;
				window.covering(key, |id| window.range(id))
			}
			Inner::Resume(resume, _) => resume.covering(key),
		}
	}

	/// This subscriber's range keyed `key` as resolved here; see [`Self::resolved_keys`].
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn resolved_range(&mut self, key: u64) -> Option<Resolved> {
		self.resolved_keys([key]).pop().flatten()
	}

	/// The lowest group at or above `from` this subscriber's ranges and
	/// [`Self::with_range`] floor cover, past the starts the publisher declared skipped
	/// (see [`crate::group::Producer::skip`]) and those given up for good, `None` when none does:
	/// the groups between are never read, so a reader waiting on each group in key need not
	/// wait for them. A wire before lite-07 forwards a skip as such a drop. `Some` from there
	/// while a live join waits on the first group, which can't say yet.
	pub(crate) fn next_in_range(&self, from: u64) -> Option<u64> {
		let from = from.max(self.bounds().start);
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				first_open(cursor.filter.window.runs(from), |key| state.hole_end(key, true))
			}
			Inner::Resume(resume, _) => resume.next_in_range(from),
		}
	}

	/// Which groups this subscriber may still hand out, judged against one staleness verdict
	/// taken now, so a walk over many keys resolves the edge once; see [`Taking::may_take`].
	pub(super) fn taking(&self) -> Taking<'_> {
		let drift = match &self.inner {
			Inner::Plain(cursor) => match cursor.poll_drift(&cursor.servable, &kio::Waiter::noop()) {
				Poll::Ready(Ok(drift)) => Some(drift),
				_ => None,
			},
			Inner::Resume(..) => None,
		};
		Taking { sub: self, drift }
	}

	/// Whether the publisher declared every start in `groups` skipped, never to be produced
	/// (see [`Requests::skip_groups`], which appending does between groups), so no group can
	/// arrive there: true for an empty range. This ignores the subscriber's ranges. A copy
	/// knows only the skips its wire forwarded.
	///
	/// What tells a reader that nothing lies between two groups, or before a track's first.
	/// It knows only the skips recorded so far, so `false` means "not known skipped": a skip
	/// still in flight reads `false`, as does one a local producer's cache expired below its
	/// edge. A reader that asks once treats such a group as one with something before it.
	pub fn is_skipped(&self, groups: ops::Range<u64>) -> bool {
		let Some(last) = groups.end.checked_sub(1).filter(|last| *last >= groups.start) else {
			return true;
		};
		let run = std::iter::once(groups.start..=last);
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				first_open(run, |key| state.hole_end(key, false)).is_none()
			}
			Inner::Resume(resume, _) => resume.is_skipped(run),
		}
	}

	/// Where a run of starts up to the exclusive `end` ends once it takes in the rest of the
	/// span of the group it reaches into, the one starting just below `end`, when the cache
	/// holds that group whole: no other group starts inside a whole group's span, so the run
	/// names those starts with it. `end` itself otherwise.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn span_end(&self, end: u64) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().span_end(end),
			Inner::Resume(resume, _) => resume.span_end(end),
		}
	}

	/// The freshness bound the track holds this reader to, whatever budget it asks: `None`
	/// when unlimited. A run stale under it stays stale under any wider budget.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn max_age_bound(&self) -> Option<Duration> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().max_age_bound(),
			Inner::Resume(resume, _) => resume.max_age_bound(),
		}
	}

	/// When the latest group the track's cache holds at `keys` landed here, `None` when it
	/// holds none: a group evicted since leaves no trace.
	fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().landed(keys),
			Inner::Resume(resume, _) => resume.landed(keys),
		}
	}

	/// The groups from `from` up to the exclusive `end` that this subscriber's ranges and
	/// [`Self::with_range`] bounds name, lowest first: the groups it is owed, without the
	/// ones between disjoint ranges.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn runs_in_range(&mut self, from: u64, end: u64) -> Vec<ops::Range<u64>> {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		let end = bounds.end.map_or(end, |cap| cap.min(end));
		let runs = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.runs(from).collect::<Vec<_>>()
			}
			Inner::Resume(resume, _) => resume.runs(from),
		};
		Self::clip(runs, end)
	}

	/// The first group the track's declared end excludes whole, `None` while it is open ended.
	fn final_key(&self) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().final_key(),
			Inner::Resume(resume, _) => resume.final_key(),
		}
	}

	/// The groups from `from` up to the exclusive `end` that the placed ranges and the bounds
	/// name, lowest first: unlike [`Self::runs_in_range`], a range still to be placed names none.
	pub(crate) fn placed_in_range(&mut self, from: u64, end: u64) -> Vec<ops::Range<u64>> {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		let end = bounds.end.map_or(end, |cap| cap.min(end));
		let runs = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.placed(from).collect::<Vec<_>>()
			}
			Inner::Resume(resume, _) => resume.with_window(|window| window.placed(from).collect()),
		};
		Self::clip(runs, end)
	}

	/// `runs` up to the exclusive `end`, as half-open ranges.
	fn clip(runs: Vec<ops::RangeInclusive<u64>>, end: u64) -> Vec<ops::Range<u64>> {
		runs.into_iter()
			.take_while(|run| *run.start() < end)
			.map(|run| *run.start()..run.end().saturating_add(1).min(end))
			.collect()
	}

	/// What an ordered read does with group `key`, held behind a gap and ending at time `end`
	/// if known, judged in one step: the track's closure, then the first group cached past it,
	/// which bounds its end, then one sync of the ranges, so an answer landing midway can't pass
	/// a group they cover, or hand one out past a refusal. Closure goes first: a close after it
	/// wakes the read, which runs its cursor before judging.
	pub(crate) fn held(&mut self, key: u64, end: Option<u64>) -> Held {
		let bounds = self.bounds();
		let closed = self.is_closed();
		let within = bounds.contains(key);
		let from = key.max(bounds.start);
		// Only placed ranges count: a live join still waiting on a first group names every key.
		let judge = |window: &subscription::Window, end: Option<u64>| {
			let next = window.placed(from).next().map(|run| *run.start());
			(next, within && window.may_hold(key, end))
		};
		let (next, may_hold) = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				if let Some(err) = cursor.filter.refused.clone() {
					return Held::Refused(err);
				}
				let end = end.or_else(|| cursor.state.read().key_after(key));
				judge(&cursor.filter.window, end)
			}
			// Its own window, which spans every copy, places a range once a copy does.
			Inner::Resume(resume, _) => {
				if let Some(err) = resume.refused() {
					return Held::Refused(err);
				}
				let end = end.or_else(|| resume.key_after(key));
				resume.with_window(|window| judge(window, end))
			}
		};
		// Once the track closed, nothing places a range any more, so one still unplaced holds
		// nothing back.
		match next.filter(|start| bounds.end.is_none_or(|cap| *start < cap)) {
			Some(start) if within && start == key => Held::Keep,
			_ if may_hold && !closed => Held::Placing,
			Some(_) => Held::Pass,
			None => Held::Wait,
		}
	}

	/// Whether the track closed: aborted, or every producer gone, so nothing lands or places
	/// any more.
	fn is_closed(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().is_closed(),
			Inner::Resume(_, logical) => logical.state.read().is_closed(),
		}
	}

	/// Whether `accounted` holds every group from `from` on that this subscriber's ranges
	/// and [`Self::with_range`] bounds name, once every range has a resolved end: `false`
	/// while one stays open, counts back from a group not seen yet, or ends at a time not
	/// settled yet.
	///
	/// A publisher that accounts for each group it serves or drops learns from it that a
	/// bounded subscription has nothing more to deliver.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn covered(&mut self, from: u64, accounted: &impl Accounted) -> bool {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.covered_by(from, bounds.end, accounted)
			}
			Inner::Resume(resume, _) => resume.covered(from, bounds.end, accounted),
		}
	}

	/// Whether what the wire was told in this subscriber's record holds every group from
	/// `from` on that its bounded ranges name; see [`Self::covered`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn told_covered(&mut self, from: u64) -> bool {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.covered_by(from, bounds.end, &cursor.record)
			}
			Inner::Resume(resume, logical) => resume.covered(from, bounds.end, &logical.record),
		}
	}

	/// Why this subscriber's ranges can't be served from its track, the error its reads
	/// fail with: for a front's reader, a copy still serving it refusing them.
	pub(super) fn refused(&mut self) -> Option<Error> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.refused.clone()
			}
			Inner::Resume(resume, _) => resume.refused(),
		}
	}

	/// The ranges of `subscription` resolved against this track's cache now, by index: a live
	/// join added now takes no answer recorded before.
	pub(super) fn resolve_ranges(&self, subscription: &Subscription) -> Vec<Option<Resolved>> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let tick = demand::join_tick();
				let state = cursor.state.read();
				let ranges = (0..).zip(subscription.ranges.iter().copied());
				let joining = |key| match subscription.placed.get(&key) {
					Some(group) => Joining::At(*group),
					None => Joining::Since(tick),
				};
				Window::keyed_since(ranges, joining, state.latest_live(), &*state).resolved()
			}
			Inner::Resume(..) => Vec::new(),
		}
	}

	/// Poll for a run of keys this subscription gave up without serving, with the
	/// error it was given up with, so a publisher can tell its peer not to wait for them.
	///
	/// Stale skips are recorded only once this has been polled, so a reader that never
	/// forwards drops keeps none.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_drop(&mut self, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		self.poll_drop_probing(true, waiter)
	}

	/// [`Self::poll_drop`] without judging the live edge again: only the runs a read since
	/// the last judgement gave up, such as a receive that probed after a drop poll found
	/// nothing. That judgement parked `waiter` on everything that could change it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_queued_drop(&mut self, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		self.poll_drop_probing(false, waiter)
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_drop_probing(&mut self, probe: bool, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		// What a publisher told its wire since is billed now.
		self.settle_record(None);
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_drop(probe, waiter),
			// Each copy reports to its own route; the logical record keeps one route's run from
			// going out over what another's already settled.
			Inner::Resume(resume, logical) => loop {
				logical.dropping = true;
				// What any copy declared skipped, one the front served before too, goes first: a
				// skip is the most authoritative verdict, so a copy's drop of the same keys, such
				// as the serving copy giving up a gap it never received, goes out over none of it.
				if let Poll::Ready(next) = resume.poll_skip(&mut logical.record, waiter) {
					return Poll::Ready(next);
				}
				if let Some(next) = logical.record.next_pending(logical.key_order) {
					return Poll::Ready(next);
				}
				// Letting a copy go may keep its skips, which the next turn reports.
				let (range, hole) =
					std::task::ready!(resume.poll_drop(&mut logical.record, logical.key_order, probe, waiter));
				logical.record.pending.insert(range, Pending::own(hole));
			},
		}
	}

	/// Poll for the track's cache reflecting its live feed (or the track ending), with the
	/// largest position it holds; `None` for a track with nothing yet. A front's logical
	/// track answers for the route serving it. See [`Producer::set_idle`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_live(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.poll_live(waiter),
		};
		let res = cursor.state.poll(waiter, |state| match state.readable() {
			true => Poll::Ready(state.largest()),
			false => Poll::Pending,
		});
		match res {
			Poll::Ready(Ok(largest)) => Poll::Ready(largest),
			Poll::Ready(Err(state)) => Poll::Ready(state.largest()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The track's declared exclusive end, as [`Self::poll_finished`] reports it, without
	/// registering a wake. A track that never declared one answers without its lock.
	pub(super) fn declared_end(&mut self) -> Option<Position> {
		match &mut self.inner {
			Inner::Plain(cursor) => match cursor.cache.end_declared() {
				true => cursor.state.read().declared(),
				false => None,
			},
			Inner::Resume(..) => match self.poll_finished(&kio::Waiter::noop()) {
				Poll::Ready(Ok(end)) => Some(end),
				_ => None,
			},
		}
	}

	/// Peek a cached group by key without advancing the subscription or refreshing cache order.
	#[cfg(feature = "async")]
	pub(crate) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				let slot = state.lookup.get(&key).filter(|slot| slot.serves_end())?;
				Some(slot.serving().consume())
			}
			Inner::Resume(resume, _) => resume.peek_group(key),
		}
	}

	/// The track's declared exclusive end position, or the cause on an abort. See
	/// [`Producer::finish_at`] for what the position means.
	///
	/// Resolves as soon as the end is known, which may be ahead of the live edge
	/// when the producer finished via [`Producer::finish_at`]. This reports the declared
	/// end, not that every group has arrived. A local session close without a declared
	/// end returns [`Error::Closed`]. Read [`Self::poll_recv_group`] (or
	/// [`Ordered::poll_next_group`]) until it yields `None` to observe the track fully drained.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_finished(waiter),
			Inner::Resume(resume, _) => resume.poll_finished(waiter),
		}
	}

	/// Limit subsequent reads to these group keys, returning `self` for chaining.
	///
	/// `2..=5` includes groups 2 through 5; `2..5` excludes group 5, and `..0` is the
	/// empty range. Both bounds are assigned, in either direction: an omitted start is
	/// group 0 and an omitted end removes the cap. Lowering the floor or raising the cap
	/// offers the groups it newly covers that the cache still holds and this reader never
	/// handed out, in its [`Order`]; a group is never handed out twice while the
	/// subscription's ranges hold it (see [`Self::update`]). Groups past the cap stay cached,
	/// and lowering the cap below the cursor waits until it rises again or the track
	/// finishes, unless bounded subscription ranges have nothing left to deliver, which
	/// ends the read. [`Self::poll_largest`] reports within these bounds.
	///
	/// A local filter, not a request: it tells the publisher nothing, so groups outside it
	/// are still delivered and simply not returned. To change what is requested, set
	/// [`Subscription::ranges`] via [`Self::update`]. See [Ranges](Self#ranges). One exception: on a track served
	/// across route changes, lowering the floor asks the serving route again for the groups
	/// it newly covers within those ranges, since the route that delivered them may be gone.
	#[cfg(not(feature = "test-support"))]
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// Return only the groups within `groups`: a local filter that tells the publisher
	/// nothing, so it wastes the bandwidth of what it drops. Set [`Subscription::ranges`]
	/// instead.
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(feature = "test-support")]
	pub fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// [`Self::with_range`] on a reader held in place.
	/// Park past the end of a bounded window rather than end the read there, as a wire
	/// publisher does: its peer reads the end of a subscription's stream as the track's,
	/// unless the wire ends a covered subscription itself.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn parked(mut self) -> Self {
		self.parks = true;
		self
	}

	pub(crate) fn set_range(&mut self, groups: impl RangeBounds<u64>) {
		let (start, end) = super::subscription::key_bounds(groups);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.min_key = start;
				cursor.end_key = end;
				cursor.update_servable();
			}
			Inner::Resume(resume, logical) => resume.set_range(start, end, &logical.record.delivered),
		}
		self.largest.bounds_moved();
	}

	/// The local bounds `largest` reports within.
	fn bounds(&self) -> Bounds {
		match &self.inner {
			Inner::Plain(cursor) => Bounds {
				start: cursor.min_key,
				end: cursor.end_key,
			},
			Inner::Resume(resume, _) => resume.bounds(),
		}
	}

	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.control().subscription()
	}

	/// This subscriber's preferences, read by key without materializing them.
	pub(super) fn preferences(&self) -> &Preferences {
		match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		}
	}

	/// Replace this subscriber's delivery preferences.
	///
	/// Stored verbatim; the publisher's max age window is applied to the aggregate, not
	/// here (see [`Producer::subscription`]). Replaced ranges resolve again here, a live
	/// join placed behind the latest group now, and widening them offers
	/// the cached groups they newly cover, even ones that arrived before the groups
	/// already read. A group read stays read while the ranges hold it; ranges replaced off it
	/// may forget it, so ranges holding it again may hand it out again, as a new subscription
	/// would. Returns [`Error::Closed`] if the track already ended; the update is meaningless
	/// at that point and can usually be ignored.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.update_stamped(subscription, [])
	}

	/// [`Self::update`], each live join keyed in `since` noted as added at its tick before the
	/// window places it: see [`Preferences::stamp`].
	pub(super) fn update_stamped(
		&mut self,
		subscription: Subscription,
		since: impl IntoIterator<Item = (u64, u64)>,
	) -> Result<()> {
		self.replace(subscription, since, true)
	}

	/// [`Self::update`] for a subscription restated whole, as a SUBSCRIBE_UPDATE before
	/// lite-07 restates it: every range is placed afresh, a live join whose `max` alone
	/// changed included, since that wire names no range to retune. What this reader already
	/// handed out or reported stays settled.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn restate(&mut self, subscription: Subscription) -> Result<()> {
		self.replace(subscription, [], false)
	}

	/// [`Self::restate`], each live join keyed in `since` noted as added at its tick before the
	/// window places it: see [`Preferences::stamp`].
	pub(super) fn restate_stamped(
		&mut self,
		subscription: Subscription,
		since: impl IntoIterator<Item = (u64, u64)>,
	) -> Result<()> {
		self.replace(subscription, since, false)
	}

	fn replace(
		&mut self,
		subscription: Subscription,
		since: impl IntoIterator<Item = (u64, u64)>,
		retune: bool,
	) -> Result<()> {
		let channel = match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		};
		match retune {
			true => channel.update(subscription)?,
			false => channel.restate(subscription)?,
		}
		channel.stamp(since)?;
		self.joined();
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
			}
			// The copies take the change now, not on the next read, so it reaches their
			// sources even while nobody reads.
			Inner::Resume(resume, _) => resume.mirror().sync(),
		}
		// Retire the gaps the ranges left behind now, not on the next read.
		self.settle_record(None);
		Ok(())
	}

	/// Count a fetch a change made live as a subscription and viewer from now on, its fetch
	/// still counted. Once it counts as one, nothing changes that.
	fn joined(&mut self) {
		if self.stats_sub.is_none() && !self.preferences().read().fetches() {
			self.stats_sub = Some(self.stats.subscribe());
		}
	}

	/// Apply `edit` to this subscriber's preferences, costing the ranges it names: only the
	/// ranges it adds resolve, and every other keeps where it resolved; see [`Edit`].
	///
	/// The keys are the caller's. The ranges the subscription started with, or that
	/// [`Self::update`] last gave, are keyed by position.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn edit(&mut self, edit: Edit) -> Result<()> {
		self.edit_stamped(edit, [])
	}

	/// [`Self::edit`], each live join keyed in `since` noted as added at its tick before the
	/// window places it: see [`Preferences::stamp`].
	pub(super) fn edit_stamped(&mut self, edit: Edit, since: impl IntoIterator<Item = (u64, u64)>) -> Result<()> {
		let channel = match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		};
		channel.edit(edit)?;
		channel.stamp(since)?;
		self.joined();
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
			}
			Inner::Resume(resume, _) => resume.mirror().sync(),
		}
		// Retire the gaps the ranges left behind now, not on the next read.
		self.settle_record(None);
		Ok(())
	}

	/// Poll for the track's largest location: the current one, then each newer one, and `None`
	/// once the track ends.
	///
	/// The largest is the newest group at the newest frame (0 while empty), as
	/// the source reported it and its live feed delivered since, so nothing reports until
	/// the track's feed is live. A largest past the cap or below the floor reports nothing:
	/// the cache does not stand in for it, so a cap moved below the largest stays pending.
	/// Moving the bounds wakes a parked poll, which reports the largest once it is within
	/// them and newer than the last report.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		if self.largest.ended {
			return Poll::Ready(None);
		}
		let bounds = self.bounds();
		let poll = self.poll_largest_within(bounds, waiter);
		// Only a parked poll waits on the bounds; a finished one is not woken by them.
		match poll {
			Poll::Pending => waiter.register(&mut self.largest.parked),
			Poll::Ready(next) => {
				self.largest.parked = kio::WaiterList::new();
				self.largest.ended = next.is_none();
			}
		}
		poll
	}

	fn poll_largest_within(&mut self, bounds: Bounds, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let seen = &mut self.largest.position;
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let state = &cursor.state;
				let cache = state.read().cache.clone();
				poll_largest(
					&cache,
					seen,
					bounds,
					waiter,
					|waiter| state.poll(waiter, |state| largest_live(state, waiter)).map(|_| ()),
					|waiter| state.poll(waiter, |state| largest_ended(state, waiter)).map(|_| ()),
				)
			}
			Inner::Resume(resume, _) => resume.poll_largest(seen, bounds, waiter),
		}
	}

	/// The newest group: fetched once [`Self::poll_largest`] names it, so one already evicted
	/// is retrieved from upstream. `None` when the track ends before any group. Keep this
	/// subscriber while reading the group, which carries no demand of its own: dropped, the
	/// feed may end before the group's last frames arrive.
	#[cfg(feature = "async")]
	pub async fn newest_group(&mut self) -> Result<Option<group::Consumer>> {
		let Some(largest) = kio::wait(|waiter| self.poll_largest(waiter)).await else {
			return Ok(None);
		};
		let track = self.consume().with_stats(self.stats.clone());
		track.fetch_group(largest.group, None).await.map(Some)
	}

	/// Whether `position`, the largest, ended there: its group finished or closed, or its
	/// source said so. An aborted group stays open, since it can be recreated or fetched.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn largest_finished(&self, position: Position) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.largest_finished(position),
			Inner::Resume(resume, _) => resume.largest_finished(position),
		}
	}

	/// The track's largest location known now, ignoring [`Self::with_range`], without waiting
	/// or moving [`Self::poll_largest`] on: past what the cache holds once the source
	/// reported a newer one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn peek_largest(&mut self) -> Option<Position> {
		let mut seen = None;
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.take_largest(&mut seen, Bounds::default()),
			Inner::Resume(resume, _) => match resume.poll_largest(&mut seen, Bounds::default(), &kio::Waiter::noop()) {
				Poll::Ready(largest) => largest,
				Poll::Pending => None,
			},
		}
	}

	/// The parts of `run` this subscriber's track still holds as a received stale run: one
	/// a new upstream subscription superseded is gone (see [`Producer::supersede_stale`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn stale_held(&self, run: ops::Range<u64>) -> RangeSet<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor
				.state
				.read()
				.drops
				.overlapping(&run)
				.filter(|(_, hole)| hole.stale_budget().is_some())
				.map(|(held, _)| held.start.max(run.start)..held.end.min(run.end))
				.collect(),
			// A front's reader checks its own routes' copies.
			Inner::Resume(..) => RangeSet::new(),
		}
	}

	/// Bumped whenever a run [`Self::stale_held`] reported may no longer be held, so a caller
	/// rechecks the runs it holds only after a change.
	/// Whether the copy ended abruptly with an error asking again may cure, as a route
	/// failure does: what it gives up since is no verdict on the groups.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn route_failed(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().outcome.aborted().is_some_and(Error::retryable),
			Inner::Resume(..) => false,
		}
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn stale_revision(&self) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().stale_revision,
			Inner::Resume(..) => 0,
		}
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn latest_key(&self) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().max_key,
			Inner::Resume(resume, _) => resume.latest(),
		}
	}

	/// How many keys just below `key` the publisher declared it never produced; see
	/// [`Requests::skip_groups`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn skipped_below(&self, key: u64) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().skipped_below(key),
			Inner::Resume(resume, _) => resume.skipped_below(key),
		}
	}

	/// Ask the publisher for a group starting after the newest one this node holds, judged
	/// by the track's [`Refresh`], resolving once the request is sent.
	///
	/// The request is made now. It is sent once the newest group is old enough, when
	/// whatever serves this node's copy reads it: the session forwarding it upstream, or a
	/// local publisher waiting in [`Demand::poll_refresh`]. Concurrent requests coalesce into one,
	/// and all of them resolve when it is sent. Dropping the future before then withdraws
	/// this caller's request; one already sent stays sent. It resolves at once when there is
	/// nothing to send: a track that does not refresh, a ratio the newest group is under, a
	/// track with no group yet (whose first is already asked for), or a request already
	/// sent. It also resolves when a newer group lands first, which answers it. It errors
	/// if the track closes before then. A front's reader asks the copy serving it, and asks
	/// the next one if that copy closes first.
	///
	/// The answer arrives like any other group: the first group this subscriber receives
	/// that starts after the newest held when it was called. A group already on its way when
	/// the request reached the publisher answers it, so across hops "made after this call"
	/// is best effort; a reader that needs that puts its own marker in the frame.
	pub fn refresh(&self) -> Refreshing {
		self.target().request()
	}

	/// Ask for a new group as `ask`, a request nobody withdraws; a front's reader asks the
	/// copy serving it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn ask(&self, ask: Ask) {
		match &self.inner {
			Inner::Plain(cursor) => TrackState::ask(cursor.state.read(), ask),
			Inner::Resume(_, logical) => {
				let routes = logical.state.read().routes.clone();
				if let Some(copy) = routes.and_then(|routes| routes.serving()) {
					copy.ask(ask);
				}
			}
		}
	}
}

/// A [`Subscriber::refresh`] request, resolving once it is sent. Dropping it before then
/// withdraws the request.
///
/// Owns its handles, so it borrows no subscriber: a reader keeps reading groups while it waits.
#[must_use = "dropping it withdraws the request"]
pub struct Refreshing {
	ticket: Option<Ticket>,
	/// A front's reader follows its logical track's route instead; see [`Failover`].
	failover: Option<Box<Failover>>,
	park: kio::Park,
}

/// A front reader's request outlives the copy it asked: once that copy closes while the
/// logical track is open, it asks the copy serving next, so only the logical track closing
/// rejects it.
struct Failover {
	logical: kio::ConsumerPassive<TrackState>,
	routes: super::resume::Consumer,
	/// The route generation of the copy last asked.
	asked: u64,
	/// The request to that copy, itself a front's when fronts are chained.
	copy: Option<Refreshing>,
	/// How that copy's request ended: the track's end once no route serves another.
	closed: Error,
}

impl Failover {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		loop {
			if self.logical.poll_closed(waiter).is_ready() {
				self.copy = None;
				let err = self.logical.read().outcome.aborted().cloned();
				return Poll::Ready(Err(err.unwrap_or(Error::Dropped)));
			}
			if let Some(copy) = &mut self.copy {
				match copy.poll(waiter) {
					Poll::Pending => return Poll::Pending,
					Poll::Ready(Ok(())) => return Poll::Ready(Ok(())),
					Poll::Ready(Err(err)) => {
						self.copy = None;
						self.closed = err;
						continue;
					}
				}
			}
			// The copy asked closed, or none served: ask the next one the route serves.
			let (generation, copy, terminal) = self.routes.answering();
			if generation != self.asked {
				self.asked = generation;
				if let Some(copy) = copy {
					let request = copy.request();
					// The new copy has nothing to send, such as no group yet: its join asks.
					if request.is_done() {
						return Poll::Ready(Ok(()));
					}
					self.copy = Some(request);
				}
				continue;
			}
			if terminal {
				return Poll::Ready(Err(std::mem::replace(&mut self.closed, Error::Dropped)));
			}
			ready!(self.routes.poll_changed(generation, waiter));
		}
	}
}

/// A caller's claim on a pending request: [`Refreshing`] without the parked waiter.
struct Ticket {
	state: kio::ConsumerPassive<TrackState>,
	subscriptions: SubscriptionsLock,
	epoch: u64,
}

impl Refreshing {
	fn done() -> Self {
		Self {
			ticket: None,
			failover: None,
			park: kio::Park::default(),
		}
	}

	fn waiting(ticket: Ticket) -> Self {
		Self {
			ticket: Some(ticket),
			failover: None,
			park: kio::Park::default(),
		}
	}

	/// A request on the logical track `logical`, asking the copy its routes serve.
	fn front(logical: &kio::ConsumerPassive<TrackState>) -> Self {
		let Some(routes) = logical.read().routes.clone() else {
			return Self::done();
		};
		let (asked, copy, _) = routes.answering();
		let copy = copy.map(|copy| copy.request()).filter(|copy| !copy.is_done());
		// A logical track already closed still rejects, as a plain track does.
		if copy.is_none() && !logical.is_closed() {
			return Self::done();
		}
		Self {
			ticket: None,
			failover: Some(Box::new(Failover {
				logical: logical.clone(),
				routes,
				asked,
				copy,
				closed: Error::Dropped,
			})),
			park: kio::Park::default(),
		}
	}

	fn is_done(&self) -> bool {
		self.ticket.is_none() && self.failover.is_none()
	}

	/// Ready once the request is sent, or ended without needing to be: answered by a newer
	/// group. Errors if the track closes first.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		Self::poll_request(&mut self.ticket, &mut self.failover, waiter)
	}

	fn poll_request(
		slot: &mut Option<Ticket>,
		failover: &mut Option<Box<Failover>>,
		waiter: &kio::Waiter,
	) -> Poll<Result<()>> {
		let Some(front) = failover else {
			return Self::poll_ticket(slot, waiter);
		};
		let result = front.poll(waiter);
		if result.is_ready() {
			*failover = None;
		}
		result
	}

	fn poll_ticket(slot: &mut Option<Ticket>, waiter: &kio::Waiter) -> Poll<Result<()>> {
		let Some(ticket) = slot else {
			return Poll::Ready(Ok(()));
		};
		if ticket.subscriptions.lock().requested(ticket.epoch, waiter) {
			*slot = None;
			return Poll::Ready(Ok(()));
		}
		if ticket.state.poll_closed(waiter).is_ready() {
			let err = ticket.state.read().outcome.aborted().cloned().unwrap_or(Error::Dropped);
			// The request can no longer be sent, so dropping the ticket withdraws it.
			*slot = None;
			return Poll::Ready(Err(err));
		}
		Poll::Pending
	}
}

impl Future for Refreshing {
	type Output = Result<()>;

	fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		let waiter = this.park.hold(cx);
		Refreshing::poll_request(&mut this.ticket, &mut this.failover, waiter)
	}
}

impl Drop for Ticket {
	fn drop(&mut self) {
		let wakes = self.subscriptions.lock().withdraw(self.epoch);
		for mut wakes in wakes {
			wakes.wake();
		}
	}
}

/// A [`Subscriber`] that reads groups in key order.
///
/// Created by [`Subscriber::ordered`], which consumes the subscriber, so a track is read
/// one way or the other and never both. Every group it returns has a higher key
/// than the last, so a late arrival (network reordering, or a gap the cache filled after
/// the fact) is skipped, or reported as a [gap](Item::Gap), rather than delivered out of turn.
///
/// # Age and skipping
///
/// A live join's `max` applies as this cursor reads, exactly as it does on the
/// arrival cursor: a group is skipped once its *reach*, where its immediate successor
/// begins, is that far behind the newest frame on the track. Nothing weaker convicts it,
/// because the reach is the only proof that *every* frame it could still hold is past the
/// budget: a group's own timestamps say where it starts presenting, not where it stops,
/// and an unstamped successor leaves it unbounded and therefore kept. A backlog inside
/// the budget is still delivered whole, as a burst in order, which is what a decoder
/// reading a gap-free key needs.
///
/// The same budget follows a group already handed out: once newer content pulls that far
/// ahead, a read still waiting on it ends with `Error::Stream(StreamError::Old)` and the cursor moves on.
///
/// # Gaps
///
/// A missing group is waited for only while the track still owes it: on a copy a
/// subscription feeds, a group that may still land, reordered behind its successor, is
/// read first, until the same budget gives up on it. Without a budget (`None`, which a
/// history or VOD read uses) it waits until the hole resolves. A group the track knows will never land costs nothing:
/// one the publisher dropped, one that arrived and was since evicted or aborted, or one
/// below where the feed starts. A locally produced track owes a key below its newest group
/// only while a [`Requests`] handle may still create it, as a relay's copy of it does; once
/// the last handle drops, those keys are skipped. Append, [`crate::group::Producer::skip`], or
/// [`Requests::skip_groups`] say a key will never come.
///
/// An unlimited or long budget only avoids blocking where the feed signals its gaps:
/// moq-lite, whose publisher sends `SUBSCRIBE_DROP` for every group it won't deliver, or an
/// ordered moq-transport FETCH. A moq-transport SUBSCRIBE signals no gaps, so there a group
/// lost in transit can hold the ordered reader at its hole until the track ends.
///
/// A group this reader gives up on is not lost silently: [`Self::poll_next_item`] returns it as an
/// [`Item::Gap`], so a reader that paces on what was sent counts the loss instead of
/// waiting for a group that will never come. That is every group below the declared end the
/// publisher or a relay dropped, the transport evicted, the budget aged out, a fetch could not find, or that
/// landed after the read passed its key (reported as `Old`). A gap carries the keys it
/// spans and is returned once, after any group the read still owes below it and before
/// the next group above it, or when the track ends. Keys the publisher declared skipped
/// (see [`crate::group::Producer::skip`]) were never groups, so they are no gap;
/// [`Self::is_skipped`] answers for them.
///
/// The budget is updatable mid-stream through [`Self::control`]. [`Duration::ZERO`] (the
/// default) keeps only what nothing newer has superseded, so a consumer that stalls and
/// resumes rejoins the live edge instead of replaying at 1x.
pub struct Ordered {
	inner: Subscriber,
	/// A group read and not yet returned, because a gap below it goes first.
	held: Option<Box<group::Consumer>>,
	/// The gaps found and not yet returned, with the verdict that may still be withdrawn.
	gaps: BTreeMap<u64, (u64, Hole)>,
	/// One past the highest key returned, as a group or the end of a gap.
	at: u64,
	/// Whether the drop record exists. It holds only what happened after it began, so it
	/// starts before the first read.
	started: bool,
	/// The read that last parked or ended, answered again until something it registered on
	/// fires.
	idle: Option<Box<idle::Idle<Rest>>>,
}

/// The answer an [`Ordered`] read repeats while nothing it registered on fired.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rest {
	/// It parked.
	Pending,
	/// It ended cleanly, which only new ranges undo: a caller polling past the end, as one
	/// reading the groups it holds does, pays nothing for it.
	End,
}

/// What [`Ordered::poll_next_item`] returns next.
#[non_exhaustive]
pub enum Item {
	/// A group, with a higher key than any group returned before.
	Group(group::Consumer),
	/// Groups this reader gave up on, which it will not return.
	#[non_exhaustive]
	Gap {
		/// The keys given up, as group starts.
		range: ops::Range<u64>,
		/// Why: what a read of those groups would have ended with.
		error: Error,
		/// When the latest of those groups landed here, `None` when none did or the cache
		/// has since evicted it: a reader timing arrivals learns when what it never read came
		/// in, such as a join's backlog skipped as stale.
		landed: Option<crate::clock::Instant>,
	},
}

impl Ordered {
	/// The track's [`Info`], resolved when the subscription was established.
	pub fn info(&self) -> &Info {
		self.inner.info()
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.inner.name()
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.inner.broadcast()
	}

	/// The next group with a higher key than any previously returned, passing over any gap
	/// [`Self::poll_next_item`] would report below it.
	///
	/// Returns `Ok(Some(group))` when a group is available, and otherwise ends as
	/// [`Self::poll_next_item`] does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		loop {
			match ready!(self.poll_next_item(waiter)?) {
				Some(Item::Group(group)) => return Poll::Ready(Ok(Some(group))),
				Some(Item::Gap { .. }) => continue,
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// The next group with a higher key than any previously returned, or a gap this reader
	/// gave up on (see [Gaps](Self#gaps)).
	///
	/// Ranges that all end end the read once they are accounted for, as for
	/// [`Subscriber::poll_recv_group`].
	/// Later reads return `Ok(None)` immediately too; widening the ranges with
	/// [`Self::update`] resumes reading above the end the read passed (or the cap, when that
	/// was lower), so a group created below that end afterward is never handed out.
	///
	/// Returns `Ok(Some(item))` when a group or gap is available, `Ok(None)` when the track is
	/// finished (including a session reset after its declared end settled) or the ranges are
	/// read, or the error when the track ended short of its end.
	/// Every gap below the declared end is returned before the end, even a clean one.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>>> {
		if idle::Idle::parked(&self.idle, Rest::Pending, waiter) {
			return Poll::Pending;
		}
		if idle::Idle::parked(&self.idle, Rest::End, waiter) {
			return Poll::Ready(Ok(None));
		}
		let mut idle = idle::Idle::start(&mut self.idle, waiter);
		// Taken once for the whole read: taking it again may retire it for a fresh one,
		// dropping what the read registered on so far.
		let parked = idle.waiter();
		let polled = self.poll_item(parked);
		let rest = match &polled {
			Poll::Pending => Some(Rest::Pending),
			Poll::Ready(Ok(None)) => {
				// The ranges are what can move past an end, as a widening update does through
				// a [`Control`], whose write wakes this registration.
				let _ = self.inner.preferences().poll_ref(parked, |_| Poll::<()>::Pending);
				Some(Rest::End)
			}
			Poll::Ready(_) => None,
		};
		idle.finish(&mut self.idle, rest.unwrap_or(Rest::Pending), rest.is_some());
		polled
	}

	fn poll_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>>> {
		// Gaps are recorded only once polled for, so before the first read.
		if !self.started {
			self.started = true;
			self.find_gap(true, waiter);
		}
		let read = self.read(waiter);
		// After the read, which judged what it walked past: a group it handed out leaves only
		// what that queued, and anything else judges the live edge for the gaps it parks on.
		self.find_gap(!matches!(read, Poll::Ready(Ok(Some(_)))), waiter);
		// No group exists at or past the declared end, so no gap there is owed: a drop the
		// publisher recorded there before it finished goes unreported, as a peer past its
		// SUBSCRIBE_END never names one.
		if !self.gaps.is_empty()
			&& let Some(fin) = self.inner.final_key()
		{
			self.forget_gaps(fin..u64::MAX);
		}
		match read {
			Poll::Ready(Ok(Some(group))) => {
				let key = group.start;
				match self.lowest_gap() {
					// The gap lies wholly below it, or around it: the part below goes first.
					Some((at, span)) if span.start < key => {
						// What lies above the group, or above the run when it ends before it, waits.
						let resume = if span.end <= key {
							span.end
						} else {
							key.saturating_add(1)
						};
						let below = span.start..span.end.min(key);
						let item = self.take_gap(at, below, resume);
						self.held = Some(Box::new(group));
						Poll::Ready(Ok(Some(item)))
					}
					// A group handed out is no gap, even one a drop also named, as a cut group is.
					lowest => {
						if let Some((at, span)) = lowest
							&& span.start == key
						{
							self.cut_gap(at, span.start, key.saturating_add(1));
						}
						self.at = self.at.max(key.saturating_add(1));
						Poll::Ready(Ok(Some(Item::Group(group))))
					}
				}
			}
			// What the read still owes lies above the gap, so the gap goes first.
			Poll::Pending => match self.next_gap(waiter) {
				Some(item) => Poll::Ready(Ok(Some(item))),
				None => Poll::Pending,
			},
			// Every gap below the declared end is returned before the end, but none past a group
			// still held.
			Poll::Ready(end) => match self.lowest_gap() {
				Some((at, span)) if !self.held_below(span.start) => {
					let resume = span.end;
					Poll::Ready(Ok(Some(self.take_gap(at, span, resume))))
				}
				_ => Poll::Ready(end.map(|_| None)),
			},
		}
	}

	/// The next group in key order: the one held behind a gap, if the ranges still cover it.
	fn read(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		if let Some(group) = self.held.take() {
			let key = group.start;
			// One step: the cursor runs first, refusing every group past this one, then the group
			// is judged. A group below goes first, as the read never goes back, and a front's
			// backfill is asked. Running first registers the read on the track and on the group
			// finishing, whose end may rule a range out, so whatever changes after the judgment
			// wakes it. A closed track skips the run, draining what it holds before its abort.
			let mut failed = None;
			if !self.inner.is_closed() {
				let _ = group.poll_closed(waiter);
				match self
					.inner
					.poll_group_in(true, Pick::Next, |_, lower| lower.key() < key, waiter)
				{
					Poll::Pending | Poll::Ready(Ok(None)) => {}
					Poll::Ready(Ok(Some(lower))) => {
						self.held = Some(group);
						self.inner.settle(lower.start);
						return Poll::Ready(Ok(Some(lower)));
					}
					// Held until the judgment knows whether the ranges cover the group: one they
					// cover goes out first, and the next read runs into the failure again.
					Poll::Ready(Err(err)) => failed = Some(err),
				}
			}
			match self.inner.held(key, group.end()) {
				Held::Keep => return Poll::Ready(Ok(Some(*group))),
				// Neither handed out nor passed until the range places: it may or may not name
				// it, and the read never goes back. Its cap or the track's declared end does not
				// end the read meanwhile, since an upstream still answers where the start lies.
				Held::Placing => {
					self.held = Some(group);
					return failed.map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
				}
				// A range moved off it with nothing in range above waits for the range to widen
				// again, and the read waits or ends as it does for capped ranges.
				Held::Wait => self.held = Some(group),
				Held::Pass => {}
				// Kept, so the ranges changing again judges it afresh.
				Held::Refused(err) => {
					self.held = Some(group);
					return Poll::Ready(Err(err));
				}
			}
			if let Some(err) = failed {
				return Poll::Ready(Err(err));
			}
		}
		let read = self.inner.poll_next_group(waiter);
		if let Poll::Ready(Ok(Some(group))) = &read {
			// Handed out, so no later cut or drop of it is a gap.
			self.inner.settle(group.start);
		}
		read
	}

	/// The lowest run of a gap the placed ranges cover now, as the gap's key in `gaps` and the
	/// keys of it that run covers, since the ranges may have moved since the gap was found. A gap
	/// they exclude waits, in case they widen again, and so does one only a range still to be
	/// placed may name, as a held group does.
	fn lowest_gap(&mut self) -> Option<(u64, ops::Range<u64>)> {
		// The fields borrow apart, so the map is walked in place and the walk stops at the
		// first gap the ranges cover.
		let mut budget = None;
		loop {
			let (at, mut span, stale) = self.gaps.iter().find_map(|(start, (end, hole))| {
				let span = self.inner.placed_in_range(*start, *end).into_iter().next()?;
				Some((*start, span, hole.stale_budget()))
			})?;
			// A front can buffer several of its copy's OLD reports before returning any of
			// them. The copy has already moved past those keys, so it cannot withdraw them
			// for us as a plain cursor does. Judge the head again before returning it.
			if let (Some(stale), Inner::Resume(resume, logical)) = (stale, &mut self.inner.inner) {
				let (within, end) = budget.get_or_insert_with(|| resume.gap_budget()).stretch(span.start);
				span.end = end.map_or(span.end, |end| span.end.min(end));
				if within > stale {
					logical.record.untell(span.clone());
					self.cut_gap(at, span.start, span.end);
					continue;
				}
			}
			return Some((at, span));
		}
	}

	/// Take `given` from the gap `lowest_gap` found, as an item. What lies from `resume` on stays
	/// a gap, to be clipped and returned later, as does what lies below `given`.
	fn take_gap(&mut self, at: u64, given: ops::Range<u64>, resume: u64) -> Item {
		let hole = self.cut_gap(at, given.start, resume);
		self.give(given, hole.error().into())
	}

	/// Remove `from..resume` from the gap held at `at`, returning its error. What lies below
	/// `from`, which the ranges leave out, and from `resume` on stay gaps, to be clipped and
	/// returned later.
	fn cut_gap(&mut self, at: u64, from: u64, resume: u64) -> Hole {
		let (end, hole) = self.gaps.remove(&at).expect("the lowest gap is held");
		if at < from {
			self.gaps.insert(at, (from, hole.clone()));
		}
		if end > resume {
			self.gaps.insert(resume, (end, hole.clone()));
		}
		hole
	}

	/// Look for every drop recorded, in whatever order they come.
	fn find_gap(&mut self, judge: bool, waiter: &kio::Waiter) {
		self.inner.note_late();
		loop {
			let polled = match judge {
				true => self.inner.poll_drop(waiter),
				false => self.inner.poll_queued_drop(waiter),
			};
			// Taken back by a widening, before or during this poll, so before what it reported.
			for run in self.inner.take_withdrawn().iter() {
				self.forget_gaps(run.clone());
			}
			let Poll::Ready((range, hole)) = polled else {
				return;
			};
			match hole {
				Hole::Drop | Hole::Old { .. } => {
					// A final drop replaces a stale one still waiting, rather than overlap it.
					self.forget_gaps(range.clone());
					self.gaps.insert(range.start, (range.end, hole));
				}
				// A skip was never a group: nothing was given up, and it replaces a drop
				// still waiting.
				Hole::Skip => self.forget_gaps(range),
			}
		}
	}

	/// Remove `skipped` from the gaps waiting, splitting those it only partly covers.
	fn forget_gaps(&mut self, skipped: ops::Range<u64>) {
		// The gaps never overlap, so their ends rise with their starts: walk down from the
		// highest one that starts below the skip's end, and stop at the first that ends before it.
		let hit: Vec<u64> = self
			.gaps
			.range(..skipped.end)
			.rev()
			.take_while(|(_, (end, _))| *end > skipped.start)
			.map(|(start, _)| *start)
			.collect();
		for start in hit {
			let (end, error) = self.gaps.remove(&start).expect("the gap was just found");
			if start < skipped.start {
				self.gaps.insert(start, (skipped.start, error.clone()));
			}
			if end > skipped.end {
				self.gaps.insert(skipped.end, (end, error));
			}
		}
	}

	/// The lowest gap, once nothing the read still owes lies below it, and no time start still
	/// waiting below its end may resolve to a group below it.
	fn next_gap(&mut self, waiter: &kio::Waiter) -> Option<Item> {
		let (_, span) = self.lowest_gap()?;
		if self.held_below(span.start) {
			return None;
		}
		if self.inner.poll_gap_held(self.at, span.end, waiter).is_pending() {
			return None;
		}
		let (at, span) = self.lowest_gap()?;
		let ready = span.start <= self.at || self.inner.next_in_range(self.at).is_none_or(|owed| owed >= span.start);
		let resume = span.end;
		ready.then(|| self.take_gap(at, span, resume))
	}

	/// Whether a group still held lies below `key`: what lies past it waits for the read to
	/// hand it out or pass it, since the read never goes back.
	fn held_below(&self, key: u64) -> bool {
		self.held.as_ref().is_some_and(|held| held.start < key)
	}

	/// A gap as an item, which the read has now moved past.
	fn give(&mut self, range: ops::Range<u64>, error: Error) -> Item {
		self.at = self.at.max(range.end);
		// Told once: no later drop of these keys is a gap again.
		self.inner.settle_range(range.clone());
		let landed = self.inner.landed(range.clone());
		self.inner.pass_gap(range.end);
		Item::Gap { range, error, landed }
	}

	/// Narrow subsequent reads to these group keys, as [`Subscriber::with_range`] does: a
	/// read in key order never goes back, so lowering the floor below a group it already
	/// returned offers nothing.
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// [`Self::with_range`] on a reader held in place.
	#[cfg(test)]
	fn set_range(&mut self, groups: impl RangeBounds<u64>) {
		// A moved range notifies nothing a parked read waits on.
		idle::Idle::disarm(&mut self.idle);
		self.inner.set_range(groups);
	}

	/// Create a handle for updating this subscriber's delivery preferences without
	/// borrowing the read cursor.
	pub fn control(&self) -> Control {
		self.inner.control()
	}

	/// Ask for a group newer than the newest held; see [`Subscriber::refresh`].
	pub fn refresh(&self) -> Refreshing {
		self.inner.refresh()
	}

	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.inner.subscription()
	}

	/// Replace this subscriber's delivery preferences.
	///
	/// Returns [`Error::Closed`] if the track already ended.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		idle::Idle::disarm(&mut self.idle);
		self.inner.update(subscription)
	}

	/// The exclusive end position, once the track declares its end.
	///
	/// See [`Subscriber::poll_finished`]: this reports the declared end, not that every group
	/// has arrived.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		self.inner.poll_finished(waiter)
	}

	/// The track's largest location; see [`Subscriber::poll_largest`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		self.inner.poll_largest(waiter)
	}

	/// Whether the publisher declared every start in `groups` skipped, never to be produced
	/// (see [`Requests::skip_groups`], which appending does between groups), so no group can
	/// arrive there: true for an empty range. Unlike the gaps, this ignores the ranges. A copy
	/// knows only the skips its wire forwarded.
	///
	/// What tells a reader that nothing lies between two groups, or before a track's first.
	/// It knows only the skips recorded so far, so `false` means "not known skipped": a skip
	/// still in flight reads `false`, as does one a local producer's cache expired below its
	/// edge. A reader that asks once treats such a group as one with something before it.
	pub fn is_skipped(&self, groups: ops::Range<u64>) -> bool {
		self.inner.is_skipped(groups)
	}

	/// Whether `other` reads the same underlying track state.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.inner.is_clone(&other.inner)
	}
}

/// A requested track being written before any subscriber sees it; see [`Request::stage`].
///
/// Write through it as through the [`Producer`] it derefs to. Subscribers waiting on the
/// request resolve only at [`Self::commit`], with everything written by then. Dropping it
/// uncommitted rejects the request with [`Error::Dropped`].
#[must_use = "a staged track is rejected unless committed"]
pub(crate) struct Staged {
	// Taken only by `commit`.
	producer: Option<Producer>,
	// The request's fetch claim, held until the track is published like an unanswered
	// request's: a cache miss meanwhile waits rather than racing its own handler.
	_dynamic: Requests,
}

impl Staged {
	/// Publish the track: every waiting subscriber resolves now, with what was written.
	pub(crate) fn commit(mut self) -> Producer {
		let producer = self.producer.take().expect("taken only by commit");
		if let Ok(mut state) = producer.state.write() {
			state.commit();
		}
		producer
	}
}

impl ops::Deref for Staged {
	type Target = Producer;

	fn deref(&self) -> &Producer {
		self.producer.as_ref().expect("taken only by commit")
	}
}

impl ops::DerefMut for Staged {
	fn deref_mut(&mut self) -> &mut Producer {
		self.producer.as_mut().expect("taken only by commit")
	}
}

impl Drop for Staged {
	fn drop(&mut self) {
		let Some(producer) = self.producer.take() else {
			return;
		};
		// Aborted like the producer it derefs to, so a group written through it ends too.
		let _ = producer.abort(Error::Dropped);
	}
}

/// A subscriber asked for a track this broadcast doesn't have yet.
///
/// Yielded by [`poll_requested_track`](crate::broadcast::Requests::poll_requested_track),
/// or created up front with [`broadcast::Producer::reserve_track`](crate::broadcast::Producer::reserve_track).
/// Subscribers block until the request is
/// resolved: call [`accept`](Self::accept) to serve it with a [`Producer`], or
/// [`reject`](Self::reject) to fail them. Dropping it without either rejects with
/// [`Error::Dropped`].
///
/// Concurrent requests for one name are coalesced, so exactly one of these exists per
/// name at a time.
pub struct Request {
	name: Arc<str>,
	// The parent broadcast's info, threaded into the [`Producer`] on accept.
	broadcast: Arc<broadcast::Info>,
	state: kio::Producer<TrackState>,

	// The previous subscription that was combined, used to detect changes.
	prev_subscription: Option<Subscription>,

	// Shared with the accepted [`Producer`] and every [`Requests`]: its `Drop` is the
	// teardown, and it stays inert until a producer is minted.
	alive: Arc<Alive>,

	// A requested track is served on demand, so it counts as fetch-capable from
	// birth: a consumer's cache-miss `fetch_group` waits to be served instead of
	// racing the producer (e.g. a relay) into creating its own handler. Released
	// when the request is accepted or dropped; by then the relay holds its own.
	_dynamic: Requests,

	// Ingress stats scope, threaded into the accepted [`Producer`]. Empty (no-op)
	// unless this request was reserved on a tagged broadcast.
	stats: stats::Scope,

	// Where the accepted track's start is pending; see [`Self::request_start`].
	requested_start: RequestedStart,

	// Whether the accepted track starts idle; see [`Self::idle`].
	idle: bool,

	// A track the producer reserved, listed by its broadcast once accepted.
	list: Option<broadcast::ListOnAccept>,

	// Asked for again after its last producer dropped while read; see [`Self::renew`].
	renewed: bool,
}

/// Whether a [`Request`] asked for its accepted track's start to be pending.
enum RequestedStart {
	/// The track starts as [`Request::accept`] leaves it.
	Unset,
	/// Pending at this floor, `None` for the live edge, until the source resolves it.
	Pending(Option<u64>),
}

impl Request {
	pub(super) fn new(broadcast: Arc<broadcast::Info>, key: impl Into<Key>) -> Self {
		let key = key.into();
		Self::with_state(key.name, TrackState::spawn(broadcast, key.meta))
	}

	/// Ask for a track again on the state its last producer left, so the readers still
	/// waiting on it are served by the producer accepting this. Its handle of `generation` was
	/// already counted in by [`FillState::retire`](fill::FillState::retire).
	fn renew(name: Arc<str>, state: kio::Producer<TrackState>, home: broadcast::Home, generation: u64) -> Self {
		let fills = state.read().fills.clone();
		let dynamic = Requests {
			name: name.clone(),
			state: state.clone(),
			fills,
			generation,
		};
		let request = Self {
			renewed: true,
			..Self::with_requests(name, state, dynamic).homed(home)
		};
		request.alive.renewal.store(true, Ordering::Relaxed);
		request
	}

	fn with_state(name: Arc<str>, state: kio::Producer<TrackState>) -> Self {
		let dynamic = Requests::new(name.clone(), state.clone());
		Self::with_requests(name, state, dynamic)
	}

	fn with_requests(name: Arc<str>, state: kio::Producer<TrackState>, dynamic: Requests) -> Self {
		let broadcast = state.read().broadcast.clone();
		let alive = Alive::new(name.clone(), state.clone());
		Self {
			name,
			broadcast,
			state,
			prev_subscription: None,
			alive,
			_dynamic: dynamic,
			stats: stats::Scope::default(),
			requested_start: RequestedStart::Unset,
			idle: false,
			list: None,
			renewed: false,
		}
	}

	/// List the track in its broadcast once accepted: the producer reserved it.
	pub(super) fn listed(mut self, list: broadcast::ListOnAccept) -> Self {
		self.list = Some(list);
		self
	}

	/// Leave the listing to the caller, which lists the track under the broadcast's lock that
	/// an accept listing it would take again.
	pub(super) fn unlisted(mut self) -> Self {
		self.list = None;
		self
	}

	/// Tie the track to `home`, the broadcast it was requested in; see [`Producer::homed`].
	pub(super) fn homed(self, home: broadcast::Home) -> Self {
		let _ = self.alive.home.set(home);
		self
	}

	/// Ask the track's home for it again if its last producer leaves while a reader wants it:
	/// for a request a [`broadcast::Requests`] handler took, never a track created upfront.
	pub(super) fn renewable(self) -> Self {
		self.alive.renewable.store(true, Ordering::Relaxed);
		self
	}

	/// Serve the track from a front's routes, read straight from their copies; see
	/// [`super::resume`]. Applied at once, so a fetch made before [`Self::accept`] already
	/// reaches the copy whose info is still in flight.
	pub(super) fn routes(self, routes: super::resume::Consumer) -> Self {
		if let Ok(mut state) = self.state.write() {
			// What its copies declared skipped is billed to the logical track.
			routes.bind_skips(&state.cache);
			state.routes = Some(routes);
		}
		self
	}

	/// Accept the track with its start pending at `floor`, the first group its source was
	/// asked for (`None` for the live edge), until the source says where its feed starts
	/// with [`Producer::start_at`].
	///
	/// Nothing below `floor` arrives, as with [`Producer::start_at`], and groups are read
	/// as they arrive, but a relay serving the track waits for the resolved start before
	/// declaring its own. Applied atomically with [`Self::accept`], before any reader can
	/// see the track.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn request_start(mut self, floor: impl Into<Option<u64>>) -> Self {
		self.requested_start = RequestedStart::Pending(floor.into());
		self
	}

	/// Accept the track idle, as a copy that no live feed fills yet: readers get nothing
	/// from it until the feed goes live. Applied atomically with [`Self::accept`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn idle(mut self) -> Self {
		self.idle = true;
		self
	}

	/// Attach an ingress stats scope, which meters every group the track takes, including
	/// fills answered before accept. Set by a tagged [`broadcast::Producer::reserve_track`].
	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		if let Ok(mut state) = self.state.write() {
			state.attach_ingress(scope.clone());
		}
		self.stats = scope;
		self
	}

	/// The requested track name.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// A [`Consumer`] for the eventual track, usable before the request is accepted.
	pub fn consume(&self) -> Consumer {
		Consumer::new(self.name.clone(), self.state.passive().consume_passive())
	}

	/// Create a [`Requests`] handle that serves on-demand fetches of uncached
	/// groups, before [`Self::accept`] is even called. A relay creates one to fetch
	/// past groups from upstream while (or instead of) serving a live subscription.
	pub fn requests(&self) -> Requests {
		Requests::new(self.name.clone(), self.state.clone())
	}

	/// Watch subscriber demand without keeping the track alive.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), self.state.passive())
	}

	/// Join the eventual track's demand, for a request made through its broadcast.
	pub(super) fn join(&self, subscription: Option<&Subscription>) -> (kio::Consumer<TrackState>, Option<Preferences>) {
		let preferences = subscription.map(|value| Preferences::register(self.state.read(), value.clone()));
		(self.state.consume(), preferences)
	}

	/// Read the eventual track without joining its demand.
	pub(super) fn peek(&self) -> kio::ConsumerPassive<TrackState> {
		self.state.passive().consume_passive()
	}

	/// Mark this request as taken by a dynamic handler, which alone decides its answer.
	pub(super) fn claim(self) -> Self {
		if let Ok(mut state) = self.state.write() {
			state.claim();
		}
		self
	}

	/// Reject only while no consumer needs this pending track. Demand and the check
	/// share one lock, so demand returning after `Demand::wanted` went to `None` wins the race, and the
	/// close under that lock stops a later consumer attaching to a dead request.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn reject_unwanted(&self, err: Error) -> bool {
		match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				commit_abort(guard, err, None).abort();
				true
			}
			kio::Unwanted::Closed => true,
			kio::Unwanted::Wanted => false,
		}
	}

	/// Serve the request with the given track, resolving every waiting subscriber.
	///
	/// The name is taken from [`Self::name`]; `info` supplies the remaining knobs
	/// (`None` for the defaults). A track asked for again because its last producer dropped
	/// while read must be accepted with the info it was first accepted with, which its
	/// readers already hold: a different `info` aborts the track with [`Error::MalformedTrack`],
	/// so those readers end and a later lookup asks for the track afresh. Such a track also
	/// keeps the groups its last producer finished, so continue past them, as
	/// [`Producer::append_group`] does, rather than numbering from zero again. If the track was
	/// already aborted, or is aborted that way, the returned [`Producer`] is inert: writes
	/// fail with the abort error, as if it had been aborted immediately after accepting.
	pub fn accept(self, info: impl Into<Option<Info>>) -> Producer {
		self.stage(info).commit()
	}

	/// Mint the track's [`Producer`] without resolving any subscriber yet, so content
	/// written through the returned [`Staged`] is there when the first reader looks.
	///
	/// For a relay that already holds groups of the track: write them, then
	/// [`Staged::commit`]. Dropping the [`Staged`] uncommitted rejects the request with
	/// [`Error::Dropped`].
	pub(crate) fn stage(self, info: impl Into<Option<Info>>) -> Staged {
		let info = info.into().unwrap_or_default();
		let conflicts = self.conflicts(&info);
		// A closed state means the track was aborted under us. Mirror `reject` and
		// tolerate it: the Producer we hand back simply can't write.
		let open = match self.state.write() {
			// Its readers, and the peers they forward to, already hold the info the track was
			// first accepted with, which nothing may change under them. Aborted as a producer
			// would abort it: a fill answered before this accept may have opened groups. A cause
			// every version carries as terminal, so a relay stops rather than asks again.
			Ok(state) if conflicts => {
				commit_abort(state, Error::MalformedTrack, None).abort();
				false
			}
			Ok(mut state) => {
				state.stage(info.clone());
				if let RequestedStart::Pending(floor) = self.requested_start {
					state.set_start(FeedStart::Pending(floor));
				}
				if self.idle {
					state.set_idle();
				}
				true
			}
			Err(_) => false,
		};
		// Accepting the request creates the track producer: count it as one ingress
		// subscription (closed when the last handle drops). No-op when untagged.
		self.alive.publish(Some(&self.stats));
		// An aborted track already left the table, so it is never listed.
		if let Some(list) = self.list.filter(|_| open) {
			self.alive.list(list.list(&info));
		}
		Staged {
			producer: Some(Producer {
				name: self.name,
				info,
				broadcast: self.broadcast,
				state: self.state,
				prev_subscription: None,
				alive: self.alive,
			}),
			_dynamic: self._dynamic,
		}
	}

	/// Whether accepting with `info` would change the info a renewed track's readers hold.
	pub(super) fn conflicts(&self, info: &Info) -> bool {
		self.renewed && self.state.read().info.as_ref().is_some_and(|held| held != info)
	}

	/// Reject the request, waking all waiting subscribers with `err`.
	pub fn reject(self, err: Error) {
		if let Ok(mut state) = self.state.write() {
			state.reject(err, None);
			// Closed here rather than by the last handle: a `Requests` taken from this request
			// keeps none open, so its fill loop ends and the name frees.
			state.close();
		}
	}

	/// Reject the request as an upstream refusal that asked to be tried again after `retry`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn refuse(self, err: Error, retry: Duration) {
		if let Ok(mut state) = self.state.write() {
			state.reject(err, Some(retry));
			// As in `reject`: a `Requests` taken from this request keeps the track open no longer.
			state.close();
		}
	}

	/// The delivery preferences aggregated across everyone waiting on this request,
	/// or `None` if nobody is waiting. Useful for sizing the track before accepting.
	pub fn subscription(&self) -> Option<Subscription> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		snapshot_subscription(&subs, bound)
	}

	/// Arm `waiter` for the next change to the demand of everyone waiting, without reading
	/// it; see [`Producer::watch_subscription`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn watch_subscription(&self, waiter: &kio::Waiter) {
		watch_combined(&self.state, waiter);
	}

	/// The aggregate [`subscription`](Self::subscription) once it changes, or `None` once
	/// nobody is waiting.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_subscription_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<Subscription>> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);

		poll_combined_changed(&subs, bound, &mut self.prev_subscription, waiter)
	}

	pub(super) fn weak(&self) -> TrackWeak {
		TrackWeak::new(self.name.clone(), &self.state)
	}

	/// Whether the request is for the metadata copy, which its handler fills with each
	/// frame's header alone: a metadata subscription where its session carries one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn meta(&self) -> bool {
		self.state.read().meta
	}
}

#[cfg(test)]
use futures::FutureExt;

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Subscriber {
	pub fn assert_group(&mut self) -> group::Consumer {
		kio::wait(|waiter| self.poll_recv_group(waiter))
			.now_or_never()
			.expect("group would have blocked")
			.expect("would have errored")
			.expect("track was closed")
	}

	pub fn assert_no_group(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_recv_group(waiter))
				.now_or_never()
				.is_none(),
			"recv_group would not have blocked"
		);
	}

	pub fn assert_not_closed(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_finished(waiter)).now_or_never().is_none(),
			"should not be closed"
		);
	}

	pub fn assert_closed(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_finished(waiter)).now_or_never().is_some(),
			"should be closed"
		);
	}

	pub fn assert_is_clone(&self, other: &Self) {
		assert!(self.is_clone(other), "should be clone");
	}

	pub fn assert_not_clone(&self, other: &Self) {
		assert!(!self.is_clone(other), "should not be clone");
	}
}

/// How far [`Consumer::skips_since`] read, so the next call reads only what changed.
#[derive(Default)]
pub(super) struct SkipsSeen {
	/// A plain track's drop revision, or a front's kept-skips revision.
	pub(super) revision: u64,
	/// A front's serving copy, by generation, and how far it was read.
	pub(super) serving: Option<(u64, Box<SkipsSeen>)>,
}

/// Read into `found` the parts of `groups` `state` holds skipped: ready once they cover
/// `groups`, so a poll parks only while some of it is not.
fn skips(state: &TrackState, groups: &ops::Range<u64>, found: &mut RangeSet<u64>) -> Poll<()> {
	*found = state.skipped_in(groups.clone());
	match found.gaps(groups).next() {
		None => Poll::Ready(()),
		Some(_) => Poll::Pending,
	}
}

#[cfg(test)]
mod test;
