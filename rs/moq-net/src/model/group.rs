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
mod codec;
mod consumer;
mod content;
mod cursor;
mod handle;
mod log;
mod prefetch;
mod producer;
mod state;
use crate::cache;
use crate::frame::{self, Cached, FrameBuf, Payload};
use crate::{
	Timescale, stats, track,
	util::{SendBox, SendCell},
};
use bytes::Bytes;
#[cfg(feature = "_fuzz")]
use codec::Release;
use codec::{Flate, Inflate, InflateBudget, Plain, Source};
pub use consumer::Consumer;
pub(super) use consumer::{Delivery, Expiry, asking};
use consumer::{Lapse, Stall};
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) use content::StorageBench;
pub(super) use content::{Content, Contents, Key as ContentKey};
use content::{Input, Spec};
use cursor::Cursor;
use handle::Alive;
pub use handle::Demand;
#[cfg(feature = "async")]
pub(crate) use handle::EndWatch;
pub(crate) use handle::Handle;
pub(super) use handle::{Detached, Fate};
pub(super) use log::Log;
use prefetch::Prefetch;
use producer::Feed;
pub(super) use producer::Fresh;
#[cfg(feature = "async")]
pub(crate) use producer::Gate;
pub use producer::{Finished, Producer};
#[cfg(all(test, feature = "async"))]
use state::Relay;
pub(crate) use state::Wire;
pub(super) use state::{
	Abort, Adopted, ChannelState, Entry, Extent, GroupState, Handoff, Head, Origin, Outcome, Partial,
};
use state::{Fall, Prefix, Reached, Stored, Timeline, Warm, modify};
use std::collections::VecDeque;
use std::num::NonZeroU64;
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

/// The frames carried by one transport copy; `end` is exclusive, not the group's end.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Bounds {
	pub start: u64,
	pub end: Option<u64>,
}

/// The last object's egress ID and frame position in a group.
#[cfg(feature = "async")]
pub(crate) struct ObjectEdge {
	pub id: u64,
	pub next_frame: u64,
	pub estimated: bool,
}

/// Options for a one-shot [`track::Consumer::fetch_group`] of a past group.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Fetch {
	/// Delivery priority for the fetched group's stream, higher first. Defaults to 0.
	pub priority: i8,

	/// How many frames to fetch, counted from the group's first. Defaults to `None`, the whole
	/// group.
	///
	/// The [`Consumer`] ends cleanly after that many frames, or where the group does if that
	/// comes first, and a miss asks upstream for no more of them where the wire can say so. The
	/// copy that brings back is cached as the prefix it is, so a later fetch of the whole group,
	/// or of more frames, still gets the rest.
	pub frame_limit: Option<NonZeroU64>,

	/// Index of the first frame to fetch within the group. Defaults to 0, the whole group.
	///
	/// Recovery sets it, filling the hole after a head the reader already
	/// delivered. An application always fetches from a group's first frame, since a group is
	/// the unit of decodability, and skips frames locally with [`Consumer::with_range`].
	///
	/// [`Self::frame_limit`] is the matching end, which counts from the group's first frame
	/// whatever this is.
	pub(crate) frame_start: u64,
}

impl Fetch {
	/// Set the delivery priority, returning `self` for chaining.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}

	/// Fetch only the group's first `limit` frames, or the whole group for `None`, returning
	/// `self` for chaining; see [`Self::frame_limit`].
	///
	/// ```
	/// use std::num::NonZeroU64;
	///
	/// // Enough to read a keyframe's header, without the rest of its group.
	/// let options = moq_net::group::Fetch::default().with_frame_limit(NonZeroU64::MIN);
	/// assert_eq!(options.frame_limit, NonZeroU64::new(1));
	/// ```
	pub fn with_frame_limit(mut self, limit: impl Into<Option<NonZeroU64>>) -> Self {
		self.frame_limit = limit.into();
		self
	}
}

#[cfg(test)]
mod test;
