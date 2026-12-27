#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Poll, ready};

use kio::clock::Instant;
use moq_net::Timestamp;

use super::{Container, Frame, Read, TimestampRewind, time};

/// Media and group boundaries in delivery order.
pub(crate) enum Event {
	/// A media frame, with when the wire frame carrying it landed in this node's cache
	/// ([`moq_net::frame::Frame::created`]).
	Frame { frame: Frame, arrived: Instant },
	/// An endpoint marker. `opens` when no media precedes it in its group: a declared stop
	/// (a marker group or an audio terminal) rather than the previous frame's duration.
	FrameEnd { end: Timestamp, opens: bool },
	/// The group finished cleanly.
	GroupEnd,
	/// The group was lost upstream partway, so nothing more of it arrives. The gap it leaves is
	/// read once the next group resumes the track. `observed` is when the loss was read.
	Cut { observed: Instant },
}

/// Read items and exporter-only boundaries in delivery order.
pub(crate) enum Item {
	/// [`Read::Frame`], with when it landed as [`Event::Frame`] has.
	Frame {
		group: u64,
		frame: Frame,
		arrived: Instant,
	},
	/// [`Read::Gap`].
	Gap {
		timestamp: Timestamp,
		duration: std::time::Duration,
	},
	/// [`Read::End`].
	End {
		group: u64,
		end: Timestamp,
	},
	FrameEnd(Timestamp),
	GroupEnd,
	Cut {
		observed: Instant,
	},
}

/// Decode a moq-lite track into a stream of media [`Frame`]s in age-bounded
/// presentation order.
///
/// `Consumer` reads a [`moq_net::track::Subscriber`] through its
/// [`Ordered`](moq_net::track::Ordered) reader and decodes it with a [`Container`] format
/// implementation, typically [`catalog::hang::Wire`](crate::catalog::hang::Wire).
/// Yields decoded frames via [`poll_read`](Self::poll_read).
///
/// ## Ordering & age skipping
///
/// Groups can arrive on the wire out of order. The [`Ordered`](moq_net::track::Ordered) reader
/// hands them out by start and decides every missing one: it waits for a group the track still
/// owes until everything it could still present (bounded by where the next group begins) falls
/// [`Delay::max`] behind the newest content, and reports what it gives up as a gap. The reader hands
/// over whatever it holds, however late, so the consumer passes over each group that fell the
/// subscription's max behind while it waited there: a decoder slower than the media would otherwise
/// fall behind without bound. With the default max delay of zero it gives up at once: any group that
/// has a newer alternative is dropped. [`Delay::min`] only sets where the reader starts. A run the publisher declared
/// skipped (by appending past it, [`group::Producer::skip`](moq_net::group::Producer::skip), or
/// [`skip_groups`](moq_net::track::Requests::skip_groups)) holds no group, and the consumer steps
/// over it at once, as it does over keys the subscription's ranges leave out.
///
/// Within a group the consumer reads frames in arrival order. A group already handed out that
/// stalls behind newer ones is skipped by the same budget, measured from where the next group
/// begins.
///
/// Delivery starts at the first group the ordered reader hands out: the publisher resolved a
/// live join [`Delay::min`] plus any [`Playout::warmup`] behind the live edge, and the ordered
/// reader waits for the groups below it that the feed owes. Until the first item, the start also
/// moves past each group whose first frame trails the newest content by more than the max delay
/// plus the warmup, as `@moq/hang`'s consumer measures, unless that group covers the live edge
/// less the min delay and the warmup: a backlog that landed whole would otherwise play from its
/// oldest group, since nothing blocks, and stay that far behind. From there the same budget is
/// the one rule that catches the consumer up to the live edge.
///
/// A stalled group is also skipped early, regardless of the max delay budget, once it has
/// presented up to where the next group begins. CMAF frames carry a per-sample duration,
/// so a group whose most recent frame ends (timestamp + duration) at or past the next
/// group's first timestamp has nothing left worth waiting for. Containers without a
/// duration report zero, which disables this check and falls back to the max delay budget.
///
/// Put the initial [`Delay`] on the [`moq_net::track::Subscription`] with
/// [`Delay::subscription`] before subscribing. [`new`](Self::new) inherits it, taking the min
/// from the furthest live join among its ranges and reading none as zero, and
/// [`set_delay`](Self::set_delay) changes the whole [`Delay`] while reading. To build one at a
/// delay the subscription does not carry, or with a catalog `warmup`, use a [`Playout`].
///
/// ## Gaps and ends
///
/// [`poll_read`](Self::poll_read) yields [`Read::Gap`] wherever media after an item already read
/// will never arrive: a latency skip, an evicted current group, or keys between two groups the
/// publisher did not declare skipped whose boundary is not contiguous within 1 ms. The later group
/// continues the earlier when any of its frames presents by where the earlier ended, so an open
/// GOP's leading pictures count, and its first frame waits until one shows it, at most as many frames
/// as the track has reordered. Frames without a duration end one picture past the highest: the
/// largest step between the group's latest presentation times. A local track
/// owes nothing, so there a discontinuous run is a gap the moment the group past it lands. Whatever is lost before the first item is no
/// gap, since nothing was read before it. A marker group (no decodable frames: one empty
/// payload, or on a data track one object with no bytes) is the publisher declaring a stop,
/// read as [`Read::End`]; nothing is missing. A data track's marker carries no timestamp, so
/// it ends at the furthest point read, and reads as nothing before the first item.
/// Empty groups (zero objects) mean nothing. Errors come in delivery order: a payload that fails
/// to decode, or a group below an earlier group's start, ends the reader where it sits, and a
/// failed track once the groups already here drain. A skip returns the error of a malformed group
/// it already read rather than a gap; a group dropped unread is not validated, since decoding data
/// that is thrown away is work a peer could force. After an error the reader reads as finished.
///
/// ## Memory
///
/// Decoded frames waiting to be read are charged to a byte cap, one group at the transport's size cap,
/// counting the whole wire payload they share, along with each buffered frame's and group's own
/// overhead. Once it is full the consumer stops
/// decoding ahead and stops pulling new groups past one successor to the cursor's group, so the
/// undecoded rest stays in the transport's cache, which bounds it. The group the cursor is on still decodes a wire frame whenever it holds nothing, so
/// reading never waits on its own lookahead. If that group stalls while the cap is full, the cursor
/// moves on to the next group like a skip past a slow group, read or not: the consumer can hold no
/// more of what it would wait behind.
pub struct Consumer<F: Container> {
	reader: Reader<F::Error>,
	name: std::sync::Arc<str>,

	format: F,

	// The current group that we want to read from
	current: u64,

	// Groups that we are monitoring, sorted by sequence ascending.
	pending: VecDeque<GroupBuffer<F>>,

	// The last group whose input finished, so watching EOF never rescans that prefix.
	received: Option<u64>,

	// Reap unread evictions only after metadata doubles, charging each sweep to new handles.
	collect_at: usize,

	// What the pending groups hold, against the max buffer.
	memory: Memory,

	// The last pull stopped at a full max buffer rather than at the track, so nothing wakes the reader
	// once a skip refunds room: it pulls again itself.
	gated: bool,

	// How the cursor chooses its first group.
	startup: Startup,

	// Groups below this key were already read by an earlier reader of the track, so they are
	// dropped as they arrive, before any start, gap, or backlog accounting sees them.
	min_group: Option<u64>,

	// How far behind the live edge the reader plays, before the warmup: see `Delay::min`. The start
	// skip keeps the group covering the live edge less it, reading `None` as zero.
	min_delay: Option<std::time::Duration>,

	// How much further than the min delay the start reaches: see `Playout`.
	warmup: std::time::Duration,

	// Where the warming ends: the warmup past the first frame delivered. `None` before it.
	warmed: Option<std::time::Duration>,

	// How far we may drift from the live edge before skipping a group.
	max_delay: std::time::Duration,

	// The max each live join of the subscription should carry: see `wire_max`.
	wire_max: Option<std::time::Duration>,

	// What `wire_max` falls to once the reader has caught up with where it joined, if it is larger
	// until then: the reader's own max. Holding the headroom on would hold a hole open that much
	// longer, since the subscription's max alone gives a missing group up.
	settles: Option<std::time::Duration>,

	// The reader has read past the live edge it joined at, so nothing it still wants is older than
	// its own delay.
	settled: bool,

	// A live join is narrower than `wire_max` and waits for the start to be held at: see `retune`.
	joining: bool,

	// The group the start was decided at.
	began: Option<u64>,

	// The live joins held as history from the group the cursor was on, by the start and end of the
	// range each became.
	pins: Vec<(u64, Option<u64>)>,

	// When the first live join was held.
	held: Option<Instant>,

	// Wakes a reader parked behind a missing group once the held joins return to live, since history
	// waits for one without limit. A panic part way through a poll leaves it valid, at worst late.
	release: Option<AssertUnwindSafe<std::pin::Pin<Box<kio::clock::Sleep>>>>,

	// The subscription joined live with a limit, so its first group can expire on its way: see
	// `poll_whole_start`.
	expires: bool,

	// The subscription joined live alone, limited or not, so a stated min decides where it starts: see
	// `poll_covering`.
	live: bool,

	// Nothing paces what is read, so starting with a whole old group costs no latency.
	unpaced: bool,
	// Group keys carry no timing, and the object reader has only placeholder timestamps.
	opaque_groups: bool,

	// The furthest presentation point delivered so far: max(timestamp + duration), endpoints
	// included. `None` until the first item, so a loss before it is no gap.
	edge: Option<std::time::Duration>,

	// The first frame delivered from the latest group, and that group. Group starts never go
	// backwards, so a later group with a frame below this is malformed.
	start: Option<(u64, Timestamp)>,

	// The start of the group the cursor most recently left. A frame below it is a rewind. Every
	// frame also presents after that group's content, which a reader assumes rather than checks.
	floor: Option<Timestamp>,

	// Presentation end of the group we most recently advanced past, for the 1 ms
	// contiguity check on a delivered hole.
	presented_end: Option<std::time::Duration>,

	// How the groups read so far run, for judging an unproven step.
	cadence: Cadence,

	// The cursor's group's frames read so far.
	pictures: Pictures,

	// Media went missing since the last item read, so the next one is preceded by a gap.
	gap: bool,

	// The cursor stepped over keys nothing declared skipped, so whether they held media is judged
	// once the group it landed on shows where it starts: its first frame is held until then.
	unproven: bool,

	// The item a gap was returned ahead of.
	next: Option<Item>,

	// The group the last event came from.
	group: u64,

	// When the wire frame behind the last frame read landed in this node's cache.
	arrived: Option<Instant>,

	// The publisher's largest so far.
	largest: Option<moq_net::track::Position>,

	// The track ended, so no larger one follows.
	largest_ended: bool,

	// One past the highest group the ordered reader gave up.
	passed: u64,

	// The publisher's largest group as the start was decided: one at or below it was produced
	// before the subscription, so dropping it unread skips the join's backlog.
	joined: Option<u64>,

	// When the latest backlog group dropped without delivering all of it landed.
	backlog: Option<Instant>,
}

/// Whether a [`Consumer`] still reads its subscription.
enum Reader<E> {
	/// Receiving groups.
	Reading(moq_net::track::Ordered),
	/// The track failed, so no group can arrive. The error is returned once the groups already here
	/// drain.
	Failed(moq_net::track::Ordered, E),
	/// An error ended the reader, which reads as finished from then on. The subscription is
	/// released, and the publisher's demand with it.
	Ended,
	/// The track's own failure ended the reader once its groups drained, as [`Self::Ended`] does.
	Lost,
}

/// How a [`Consumer`]'s cursor chooses its first group.
#[derive(Clone, Copy)]
enum Startup {
	/// The first group the ordered reader hands out.
	Earliest,
	/// The newest group, discarding what arrived below it.
	Newest,
	/// The cursor is on its first group or past it.
	Started,
}

/// Two adjacent groups are timeline-contiguous when the next start is within this slack
/// of the current end. Per-sample durations and base-decode-times round to microseconds
/// independently, so a genuine boundary can be off by ~1 µs; a real missing group spans
/// about one group duration.
const CONTIGUITY_TOLERANCE: std::time::Duration = std::time::Duration::from_millis(1);

/// The default decoded-byte cap: one group at the transport's size cap.
pub(crate) const DEFAULT_MAX_BUFFER: usize = 32 * 1024 * 1024;

/// The decoded bytes a consumer's groups hold, shared with each group so one dropped by any path
/// refunds what it held.
#[derive(Clone)]
struct Memory(Arc<MemoryState>);

struct MemoryState {
	used: AtomicUsize,
	max: AtomicUsize,
}

impl Memory {
	fn new(max: usize) -> Self {
		Self(Arc::new(MemoryState {
			used: AtomicUsize::new(0),
			max: AtomicUsize::new(max),
		}))
	}

	fn used(&self) -> usize {
		self.0.used.load(Ordering::Relaxed)
	}

	fn full(&self) -> bool {
		self.used() >= self.0.max.load(Ordering::Relaxed)
	}

	#[cfg(test)]
	fn set_max(&self, max: usize) {
		self.0.max.store(max, Ordering::Relaxed);
	}

	fn charge(&self, bytes: usize) {
		self.0.used.fetch_add(bytes, Ordering::Relaxed);
	}

	fn refund(&self, bytes: usize) {
		self.0.used.fetch_sub(bytes, Ordering::Relaxed);
	}
}

fn pts_contiguous(end: Option<std::time::Duration>, next_start: std::time::Duration) -> bool {
	end.is_some_and(|end| next_start <= end.saturating_add(CONTIGUITY_TOLERANCE))
}

/// The deepest reordering a codec allows, in pictures: H.264 and HEVC hold at most 16 frames, so 32
/// fields. A reader measures a track's reordering and its last picture's duration within this many of
/// a group's latest presentation times.
const REORDER_MAX: usize = 32;

/// How the groups read so far run, for judging a step over keys nothing declared skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cadence {
	/// One picture, for a group whose frames carry no duration: its highest timestamp is where its
	/// last picture starts, not ends. The largest step between its latest presentation times, so a
	/// field/frame mix allows a frame. Zero once a group's end was exact.
	slack: std::time::Duration,
	/// The most frames that decoded ahead of a frame they present after, in any group read: an open
	/// GOP's leading pictures decode after the keyframe, so its lowest picture comes within that many.
	depth: usize,
}

/// Where the groups a reader read through ended, so a later reader of the track continues there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reached {
	end: Option<std::time::Duration>,
	cadence: Cadence,
}

/// The cursor's group's frames read so far.
#[derive(Default)]
struct Pictures {
	/// The group's latest presentation times, ascending, at most [`REORDER_MAX`].
	latest: Vec<std::time::Duration>,
}

impl Pictures {
	/// Note a frame presenting `at`, returning how many frames read before it present after it.
	fn read(&mut self, at: std::time::Duration) -> usize {
		let below = self.latest.partition_point(|&t| t <= at);
		let after = self.latest.len() - below;
		match self.latest.len() < REORDER_MAX {
			true => self.latest.insert(below, at),
			// Full: the earliest leaves, unless this frame presents before every time kept.
			false if below > 0 => {
				self.latest.remove(0);
				self.latest.insert(below - 1, at);
			}
			false => {}
		}
		after
	}

	/// The largest step between the latest presentation times read, zero for fewer than two.
	fn step(&self) -> std::time::Duration {
		(self.latest.windows(2))
			.map(|pair| pair[1] - pair[0])
			.max()
			.unwrap_or_default()
	}

	/// The highest presentation time read.
	fn highest(&self) -> Option<std::time::Duration> {
		self.latest.last().copied()
	}
}

/// A gap from the delivered `edge` to `resume`, in the resume's scale. Refused for an unscaled
/// `resume`, which has no time to resume at.
fn gap(edge: std::time::Duration, resume: Timestamp) -> Result<Item, moq_net::Error> {
	let scale = resume
		.scale()
		.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
	// A next group may start before the edge (an overlapping endpoint), so the span bottoms out at zero.
	let start = edge
		.as_nanos()
		.saturating_mul(scale.as_u64() as u128)
		.div_euclid(1_000_000_000)
		.min(resume.value() as u128) as u64;
	let timestamp = Timestamp::new(start, scale).expect("at or below a valid timestamp");
	let duration = resume
		.checked_sub(timestamp)
		.expect("at or below the resume, in its scale");
	let duration = std::time::Duration::try_from(duration).expect("a scaled span");
	Ok(Item::Gap { timestamp, duration })
}

/// How far behind the live edge a media reader plays: where it starts, and how late it may fall.
///
/// The default states no minimum and a zero maximum, which starts at the latest group and skips a
/// superseded group at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delay {
	/// The playout delay held behind the live edge, or `None` when the reader did not state one.
	///
	/// Local to the reader: no subscription carries it. A [`Playout`] joins live no further back
	/// than it needs to cover this, and keeps the group covering the live edge less this as it
	/// starts, reading an unstated one as zero. A missing group is given up by [`Self::max`]
	/// alone, whatever the minimum.
	#[deprecated(note = "State only `max`. `Delivery { max_delay, order }` replaces `Delay` in 0.23.0.")]
	pub min: Option<std::time::Duration>,
	/// How long a superseded group stays worth delivering, or `None` for as long as the publisher
	/// keeps it: each live join's [`Start::Live`](moq_net::track::Start::Live) `max`, which also
	/// bounds how far back it reaches. With no [`Self::min`] either, a range starting at the
	/// oldest group stays history, delivered in full.
	pub max: Option<std::time::Duration>,
}

impl Default for Delay {
	fn default() -> Self {
		Self {
			min: None,
			max: Some(std::time::Duration::ZERO),
		}
	}
}

impl Delay {
	/// Set [`Self::min`], returning `self` for chaining.
	#[deprecated(note = "State only `max`. `Delivery { max_delay, order }` replaces `Delay` in 0.23.0.")]
	pub fn with_min(mut self, min: impl Into<Option<std::time::Duration>>) -> Self {
		self.min = min.into();
		self
	}

	/// Set [`Self::max`], returning `self` for chaining.
	pub fn with_max(mut self, max: impl Into<Option<std::time::Duration>>) -> Self {
		self.max = max.into();
		self
	}

	/// Which of a reader's groups to send first: oldest first to fill the buffer a stated
	/// [`Self::min`] plays from, or to drain a history. Otherwise newest first, so a congested path
	/// sheds the backlog rather than the live edge.
	pub(crate) fn order(&self) -> moq_net::track::Order {
		let buffered = self.min.is_some_and(|min| !min.is_zero());
		match buffered || (self.min.is_none() && self.max.is_none()) {
			true => moq_net::track::Order::Ascending,
			false => moq_net::track::Order::Descending,
		}
	}

	/// `subscription` at this delay: each range starting at the oldest group joins live, reaching
	/// back as far as [`Self::max`] allows, and each live join takes [`Self::max`] as its own. A
	/// time start stays history, as does the oldest group when neither bound is stated.
	///
	/// [`Subscription::default`](moq_net::track::Subscription::default) is already a live join,
	/// at the latest group, so a range this delay should place starts at
	/// [`Range::ALL`](moq_net::track::Range::ALL) instead.
	pub fn subscription(&self, subscription: moq_net::track::Subscription) -> moq_net::track::Subscription {
		use moq_net::track::{Range, Start};
		let ranges: Vec<Range> = subscription
			.ranges
			.iter()
			.map(|range| {
				let start = match range.start {
					Start::Oldest if self.max == Some(std::time::Duration::ZERO) => Start::LATEST,
					Start::Oldest if self.min.is_some() || self.max.is_some() => Start::Live {
						min: None,
						max: self.max,
					},
					Start::Live { min, .. } => Start::Live { min, max: self.max },
					start => start,
				};
				let mut range = *range;
				range.start = start;
				range
			})
			.collect();
		subscription.with_ranges(ranges)
	}

	/// [`Self::subscription`] as an update to `current`, the subscription it replaces: a range
	/// starting at the oldest group that `current` already joins live with the same end keeps
	/// that join and takes the new [`Self::max`], in place.
	pub fn update(
		&self,
		current: &moq_net::track::Subscription,
		subscription: moq_net::track::Subscription,
	) -> moq_net::track::Subscription {
		use moq_net::track::Start;
		let starts: Vec<_> = subscription
			.ranges
			.iter()
			.map(|range| (range.start, range.end))
			.collect();
		let mut updated = self.subscription(subscription);
		for (range, (start, end)) in updated.ranges.iter_mut().zip(starts) {
			if start != Start::Oldest {
				continue;
			}
			// For a caller whose own ranges start at the oldest group or a time, as the bindings'
			// do, a live join in `current` is one a delay placed.
			let held = current.ranges.iter().find_map(|held| match held.start {
				Start::Live { min, .. } if held.end == end => Some(min),
				_ => None,
			});
			if let Some(min) = held {
				range.start = Start::Live { min, max: self.max };
			}
		}
		updated
	}
}

/// The playout delay `subscription` states: the largest deprecated `min` of its live joins, or
/// `None` when none has one. The publisher ignores it, so only where the reader starts follows it.
fn stated(subscription: &moq_net::track::Subscription) -> Option<std::time::Duration> {
	subscription
		.ranges
		.iter()
		.filter_map(|range| match range.start {
			moq_net::track::Start::Live { min, .. } => min,
			_ => None,
		})
		.max()
}

/// The longest any range of `subscription` keeps a superseded group: `None` while a history range
/// is asked for or a live join has no `max`.
fn widest(subscription: &moq_net::track::Subscription) -> Option<std::time::Duration> {
	let mut widest = Some(std::time::Duration::ZERO);
	for range in &subscription.ranges {
		let max = match range.start {
			moq_net::track::Start::Live { max, .. } => max,
			_ => None,
		};
		widest = widest.zip(max).map(|(widest, max)| widest.max(max));
	}
	widest
}

/// A [`Consumer`]'s [`Delay`] and the catalog rendition's warmup, applied together.
///
/// The warmup is how much media a decoder needs before its output is clean, such as an Opus
/// decoder's pre-roll: pass the catalog audio rendition's `warmup`. Subscribe with
/// [`subscription`](Self::subscription), then build the consumer with [`consumer`](Self::consumer).
///
/// The subscription carries no minimum, only how late a group may fall: the max delay plus the
/// warmup, and at least half a second past a stated [`Delay::min`], so the groups a player's buffer
/// starts with outlive their transfer. The publisher and the transport skip what falls outside
/// that budget, while the consumer skips at the max delay alone once it started.
///
/// A live join reaches back as far as that budget. A stated [`Delay::min`] narrows the join to
/// what covers it, rather than download a longer max delay's backlog: the consumer then holds the
/// subscription at the group it started on, and lets go once it falls the whole budget behind.
/// Until the reader is the warmup past its first frame, the skip also tolerates the warmup, so the
/// media leading up to the start is not dropped as stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Playout {
	/// The delay the consumer plays at, and skips past.
	pub delay: Delay,
	/// How much further back than [`Delay::min`] the start reaches, at most 10 s.
	pub warmup: std::time::Duration,
}

/// The longest playout delay: it caps a reader's latency and how far catalog `warmup` reaches back,
/// so a publisher cannot hold a reader's media without bound. Mirrored by `@moq/hang`'s `DELAY_MAX`.
pub const DELAY_MAX: std::time::Duration = std::time::Duration::from_secs(10);

/// How much longer than a player's own delay the wire keeps a group. The group its buffer starts
/// with is that old as it is asked for, so without this it expires on its way. Half a second, what
/// the exporters' auto delay allows for network variation. Mirrored by `@moq/hang`'s `HEADROOM`.
const HEADROOM: std::time::Duration = std::time::Duration::from_millis(500);

/// How far behind the live edge a player at `delay` needs groups to stay available, before any
/// warmup: its min delay, no further than its max, and the [`HEADROOM`] to fetch them. Zero at the
/// live edge.
fn covering(delay: Delay) -> std::time::Duration {
	let min = delay.min.unwrap_or_default();
	match delay.max.map_or(min, |max| min.min(max)) {
		std::time::Duration::ZERO => std::time::Duration::ZERO,
		min => min.saturating_add(HEADROOM),
	}
}

/// The max a subscription carries for a reader at `delay` starting `warmup` further back.
fn wire_max(delay: Delay, warmup: std::time::Duration) -> Option<std::time::Duration> {
	delay.max.map(|max| max.max(covering(delay)).saturating_add(warmup))
}

/// Whether `max` keeps a group longer than `held`, reading `None` as no limit.
fn widens(max: Option<std::time::Duration>, held: Option<std::time::Duration>) -> bool {
	held.is_some_and(|held| max.is_none_or(|max| max > held))
}

impl Playout {
	/// Play at `delay`, starting `warmup` further back.
	pub fn new(delay: Delay, warmup: std::time::Duration) -> Self {
		Self { delay, warmup }
	}

	/// `subscription` at this playout: see [`Delay::subscription`]. A live join reaches back by
	/// the max delay, or by the min delay when one is stated, and the warmup.
	pub fn subscription(&self, subscription: moq_net::track::Subscription) -> moq_net::track::Subscription {
		let max = wire_max(self.delay, self.reach());
		let join = match self.delay.min {
			Some(_) => {
				let join = covering(self.delay).saturating_add(self.reach());
				Some(max.map_or(join, |max| max.min(join)))
			}
			None => max,
		};
		Delay { min: None, max: join }.subscription(subscription)
	}

	/// Decode `track` as `format` at this playout.
	///
	/// Subscribe `track` with [`subscription`](Self::subscription): the publisher may already
	/// have skipped what a narrower one left out, and the live join starts where it was
	/// subscribed. A track subscribed otherwise has its max delay set here, as
	/// [`Consumer::set_delay`] does.
	pub fn consumer<F: Container>(&self, track: moq_net::track::Subscriber, format: F) -> Consumer<F> {
		let mut consumer = Consumer::new(track, format);
		consumer.warmup = self.reach();
		consumer.set_delay(self.delay);
		consumer
	}

	/// The warmup, capped at [`DELAY_MAX`].
	fn reach(&self) -> std::time::Duration {
		self.warmup.min(DELAY_MAX)
	}
}

impl<F: Container> Consumer<F> {
	/// Create a Consumer wrapping the given moq-lite consumer, decoding `format`.
	///
	/// The ordering window inherits the widest live join `max` the subscriber asks, none while
	/// it asks for history, clamped to the track's max age. Put that budget on the
	/// [`moq_net::track::Subscription`] before awaiting the subscription, so the
	/// publisher preserves the same replay window.
	pub fn new(track: moq_net::track::Subscriber, format: F) -> Self {
		let subscription = track.subscription();
		// The budget is clamped to the track's max age, since a group the publisher already marks
		// stale can't be waited for and would otherwise stall the catch-up by the excess.
		let widest = widest(&subscription);
		let max_delay = widest
			.unwrap_or(std::time::Duration::MAX)
			.min(track.info().max_age.unwrap_or(std::time::Duration::MAX));
		Self {
			name: track.name().into(),
			reader: Reader::Reading(track.ordered()),
			format,
			current: 0,
			pending: VecDeque::new(),
			received: None,
			collect_at: 1,
			memory: Memory::new(DEFAULT_MAX_BUFFER),
			gated: false,
			startup: Startup::Earliest,
			min_group: None,
			min_delay: stated(&subscription),
			warmup: std::time::Duration::ZERO,
			warmed: None,
			max_delay,
			wire_max: widest,
			settles: None,
			settled: false,
			joining: false,
			began: None,
			pins: Vec::new(),
			held: None,
			release: None,
			expires: widest.is_some(),
			live: (subscription.ranges.iter()).all(|range| matches!(range.start, moq_net::track::Start::Live { .. })),
			unpaced: false,
			opaque_groups: false,
			edge: None,
			start: None,
			floor: None,
			presented_end: None,
			cadence: Cadence::default(),
			pictures: Pictures::default(),
			gap: false,
			unproven: false,
			next: None,
			group: 0,
			arrived: None,
			largest: None,
			largest_ended: false,
			passed: 0,
			joined: None,
			backlog: None,
		}
	}

	pub(crate) fn with_opaque_groups(mut self, opaque: bool) -> Self {
		self.opaque_groups = opaque;
		self
	}

	/// Continue groups an earlier reader of this track read up to `reached`: the first group
	/// starting there reads as continuing them rather than past a hole.
	pub(crate) fn continuing(mut self, reached: Reached) -> Self {
		self.presented_end = reached.end;
		self.cadence = reached.cadence;
		self
	}

	/// Read only groups from `floor` on: a resubscription skips the groups an earlier reader of
	/// the track already read, while its subscription keeps asking by its live budget.
	pub(crate) fn floored(mut self, floor: u64) -> Self {
		self.min_group = Some(floor);
		self
	}

	/// Where the groups read through ended, for [`Self::continuing`].
	pub(crate) fn reached(&self) -> Reached {
		Reached {
			end: self.presented_end,
			cadence: self.cadence,
		}
	}

	/// Start at the newest group, the live edge, rather than the floor or the oldest group the
	/// publisher serves: the publisher's largest when it reports one past what has arrived. The
	/// subscription keeps its budget, so every group after the start arrives as it would for any
	/// reader; what arrived below the start is discarded.
	pub(crate) fn live(mut self) -> Self {
		self.startup = Startup::Newest;
		self.expires = false;
		self
	}

	/// Judge the group this reader starts on by where it ends rather than where it begins: the
	/// caller drains what it is handed at once, so a whole group whose end is within the max delay
	/// is media to keep, not latency.
	pub(crate) fn unpaced(mut self) -> Self {
		self.unpaced = true;
		self
	}

	/// Keep each live join of the subscription at `max` rather than what it was subscribed with,
	/// as [`set_delay`](Self::set_delay) would, leaving the reader's own skip as it is.
	pub(crate) fn reaching(mut self, max: Option<std::time::Duration>) -> Self {
		self.wire_max = max;
		self.settles = None;
		self.retune();
		self
	}

	/// When the wire frame behind the latest frame read landed in this node's cache
	/// ([`moq_net::frame::Frame::created`]), or `None` before the first frame.
	///
	/// A gap or an end leaves it at the frame before. A frame from cache, such as a join on a
	/// track that already holds groups, reports when it landed, not when it was read. Frames
	/// packed into one wire frame, as a CMAF fragment packs its samples, share its arrival.
	pub fn arrival(&self) -> Option<Instant> {
		self.arrived
	}

	/// When the latest backlog group this reader dropped without delivering all of it landed in
	/// this node's cache, or `None` before the first.
	///
	/// Backlog is a group at or below the publisher's largest when the subscription began, so it
	/// was produced before. Its frames were never read, so a caller timing
	/// [`arrival`](Self::arrival)s learns when a join's backlog finished arriving even when the
	/// reader skipped it: one the ordered reader gave up as stale or late (see
	/// [`Item::Gap`](moq_net::track::Item::Gap)'s `landed`), or one a skip here passed over. A gap
	/// reaching past the join counts for none of it, since its landing may be a later group's.
	pub fn backlog(&self) -> Option<Instant> {
		self.backlog
	}

	/// The group sequence of the last event read.
	pub(crate) fn group(&self) -> u64 {
		self.group
	}

	/// The track's name.
	pub(crate) fn name(&self) -> &str {
		&self.name
	}

	/// Read the next frame from the track.
	///
	/// This method handles timestamp decoding, group ordering, and age management
	/// automatically. It will skip groups that are too far behind to maintain the
	/// configured max delay.
	///
	/// Returns `None` when the track has ended, and after an error. See [`Read`] for the items between frames;
	/// an undeclared forward timestamp jump is not a gap, since nothing says media is missing.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Read>, F::Error>> {
		loop {
			let read = match ready!(self.poll_item(waiter))? {
				Some(Item::Frame { group, frame, arrived }) => {
					self.arrived = Some(arrived);
					Read::Frame { group, frame }
				}
				Some(Item::Gap { timestamp, duration }) => Read::Gap { timestamp, duration },
				Some(Item::End { group, end }) => Read::End { group, end },
				Some(Item::FrameEnd(_) | Item::GroupEnd | Item::Cut { .. }) => continue,
				None => return Poll::Ready(Ok(None)),
			};
			return Poll::Ready(Ok(Some(read)));
		}
	}

	/// Whether the track ended and only its end was left to read, judged from the groups held now without waiting; it consumes the reader.
	pub fn drained(mut self) -> bool {
		self.look_for_end()
	}

	fn look_for_end(&mut self) -> bool {
		/// Records a wake of the poll that called it.
		struct Woken(AtomicBool);

		impl std::task::Wake for Woken {
			fn wake(self: Arc<Self>) {
				self.0.store(true, Ordering::Release);
			}
		}

		let woken = Arc::new(Woken(AtomicBool::new(false)));
		let waiter = kio::Waiter::new(woken.clone().into());
		// The first poll moves the groups the subscription queued into `pending`, so the snapshot is
		// taken once it returns. Each held group can still yield one item per wire frame left unread
		// and per marker already decoded, plus a wake and its group end or cut; a wake and the
		// track's end follow them. A group arriving after the snapshot is past the last held one.
		let mut snapshot = None::<(usize, Option<u64>)>;
		let mut marked = false;
		loop {
			let polled = self.poll_item(&waiter);
			let (budget, last) = snapshot.get_or_insert_with(|| {
				let held = self.pending.iter().map(|group| {
					let unread = group.group.frame_count().saturating_sub(group.group.index() as usize);
					unread + group.markers.len() + 2
				});
				(held.sum::<usize>() + 2, self.pending.back().map(|group| group.start))
			});
			if last.is_none_or(|last| self.current > last) && !self.pending.is_empty() {
				return false;
			}
			match budget.checked_sub(1) {
				Some(left) => *budget = left,
				None => return false,
			}
			match polled {
				Poll::Ready(Ok(None)) => return true,
				Poll::Ready(Ok(Some(Item::FrameEnd(_) | Item::GroupEnd | Item::Cut { .. }))) => {}
				// The final stop marker, which a track's end follows.
				Poll::Ready(Ok(Some(Item::End { .. }))) if !std::mem::replace(&mut marked, true) => {}
				Poll::Ready(_) => return false,
				Poll::Pending if woken.0.swap(false, Ordering::AcqRel) => {}
				Poll::Pending => return false,
			}
		}
	}

	/// The next frame, passing over gaps and ends.
	#[cfg(test)]
	pub(crate) async fn read_frame(&mut self) -> Result<Option<Frame>, F::Error> {
		loop {
			match self.read().await? {
				Some(Read::Frame { frame, .. }) => return Ok(Some(frame)),
				Some(Read::Gap { .. } | Read::End { .. }) => continue,
				None => return Ok(None),
			}
		}
	}

	/// Read items while preserving boundaries needed to finish exporter fragments.
	pub(crate) fn poll_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>, F::Error>> {
		if let Some(item) = self.next.take() {
			return Poll::Ready(Ok(Some(item)));
		}
		let edge = self.edge;
		let event = ready!(self.poll_event(waiter))?;
		let (item, resume) = match event {
			Some(Event::Frame { frame, arrived }) => {
				let resume = frame.timestamp;
				let group = self.group;
				(Item::Frame { group, frame, arrived }, resume)
			}
			// Audio marks the terminal drain wherever it begins in the group. Only
			// video uses a trailing marker for the previous picture's duration.
			Some(Event::FrameEnd { end, opens: false }) if self.format.kind() != super::Kind::Audio => {
				return Poll::Ready(Ok(Some(Item::FrameEnd(end))));
			}
			Some(Event::FrameEnd { end, .. }) => (Item::End { group: self.group, end }, end),
			Some(Event::GroupEnd) => return Poll::Ready(Ok(Some(Item::GroupEnd))),
			Some(Event::Cut { observed }) => return Poll::Ready(Ok(Some(Item::Cut { observed }))),
			None => return Poll::Ready(Ok(None)),
		};
		if std::mem::take(&mut self.gap)
			&& let Some(edge) = edge
		{
			self.next = Some(item);
			return Poll::Ready(Ok(Some(gap(edge, resume)?)));
		}
		Poll::Ready(Ok(Some(item)))
	}

	/// Whether the error that ended the reader was its track's own failure, rather than its media.
	pub(crate) fn lost(&self) -> bool {
		matches!(self.reader, Reader::Lost)
	}

	/// Read media or a clean group boundary without waiting for a successor group.
	pub(crate) fn poll_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Event>, F::Error>> {
		// An error ended the reader, which reads as finished from then on: a decode error has
		// already consumed the frame it came from, so reading on would skip it.
		if let Reader::Ended | Reader::Lost = self.reader {
			return Poll::Ready(Ok(None));
		}
		let event = ready!(self.poll_event_inner(waiter));
		if event.is_err() {
			// Nothing more is read, so release the subscription and the groups it holds rather
			// than pin the publisher's demand and cache for as long as the caller keeps this.
			if !matches!(self.reader, Reader::Lost) {
				self.reader = Reader::Ended;
			}
			self.pending.clear();
		}
		Poll::Ready(event)
	}

	fn poll_event_inner(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Event>, F::Error>> {
		loop {
			match self.poll_event_once(waiter) {
				// A skip refunded room for groups the max buffer held back, so pull them.
				Poll::Pending if std::mem::take(&mut self.gated) && !self.pull_gated() => continue,
				res => return res,
			}
		}
	}

	fn poll_event_once(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Event>, F::Error>> {
		// Where the publisher stood as the subscription began, read as soon as its answer reports a
		// largest, before a group the reader waits on lets later ones raise it. A largest not yet in
		// range takes the first one that is.
		if self.joined.is_none() {
			self.join(waiter);
		}
		// Grab any new groups from the track, recording whether the track is finished.
		let finished = ready!(self.poll_pull(true, waiter));

		match self.startup {
			// The ordered reader already waited for the groups below its first that the feed owes.
			Startup::Earliest => {
				if let Some(front) = self.pending.front() {
					self.current = front.start;
					self.join(waiter);
					self.startup = Startup::Started;
				}
			}
			Startup::Newest => {
				// NOTE: poll_min_timestamp buffers at least one frame per group and registers the
				// waiter on the ones still empty. Any wire frame counts, so a paused track whose only
				// group is a marker still reads its end. The oldest buffers past a full max buffer, so
				// a start is always found.
				let any_frame = self.pending.iter_mut().enumerate().any(|(i, group)| {
					let _ = group.poll_min_timestamp(waiter, &self.format, i == 0);
					!group.is_empty()
				});
				if any_frame {
					// A live reader takes the newest group, though its frames may still be on their
					// way, and discards the older ones the budget also delivers. The publisher's
					// largest names it before its stream lands.
					self.poll_largest(waiter);
					let back = self.pending.back().expect("a group has a frame").start;
					let start = back.max(self.largest.map_or(back, |largest| largest.group));
					self.join(waiter);
					// Nothing has been read, so discarding what lies below the start is no gap.
					self.discard(|group| group.start < start)?;
					self.current = start;
					self.startup = Startup::Started;
				}
			}
			Startup::Started => {}
		}

		// The start is decided, so a join narrower than the budget can be held there.
		if matches!(self.startup, Startup::Started) {
			self.poll_retune(waiter);
		}

		loop {
			// A live join may reach further back than the start, by the headroom its groups need to
			// arrive in. And a first group a newer one superseded may expire on its way, so nothing of
			// it is read until all of it is here.
			let partial = match self.poll_first(!finished, waiter) {
				Poll::Ready(Ok(true)) => false,
				Poll::Ready(Ok(false)) => continue,
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => true,
			};

			// Until the first item, a backlog that landed whole starts within the budget: nothing
			// blocks, so the skip below would play it from its oldest group and stay that far behind
			// for good. The start moves past each group whose first frame trails the newest content
			// by more than the budget, as `@moq/hang`'s consumer measures, unless that group covers
			// the live edge less the reach (see `Playout`), which the start promises.
			if !self.opaque_groups && self.edge.is_none() && self.start_skip(waiter)? {
				continue;
			}

			// Keys stepped over below the cursor's group lost media unless the group continues where
			// the content read so far ended, which may take frames after its first to show: an open
			// GOP's leading pictures decode after its keyframe but present before it. The group holds
			// its first frame until it shows, so a gap is still read ahead of it.
			let mut held = partial;
			if !partial
				&& self.unproven
				&& let Some(group) = self.pending.front_mut()
				&& group.start <= self.current
			{
				// Before the first item nothing was read to lose, so there is nothing to wait for.
				let bound = if self.opaque_groups {
					None
				} else {
					self.edge.and(self.presented_end).map(|end| end + self.cadence.slack)
				};
				match group.poll_continues(waiter, &self.format, bound, self.cadence.depth) {
					Poll::Ready(Some(true)) => self.unproven = false,
					Poll::Ready(Some(false)) => self.lose(),
					// An endpoint, the group's end, or its failure comes first and is judged as it is read.
					Poll::Ready(None) => {}
					Poll::Pending => held = true,
				}
			}

			// Return the next frame from the current group if possible.
			// If the current group is finished or errored, advance to the next group.
			if !held
				&& let Some(group) = self.pending.front_mut()
				&& group.start <= self.current
			{
				match group.poll_read(waiter, &self.format) {
					Poll::Ready(Ok(Some(Event::Frame { frame, arrived }))) => {
						let seq = group.group.start;
						let ts = frame.timestamp;
						let first = time(ts).ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
						if let Some(floor) = self.floor
							&& time(floor).is_some_and(|floor| first.as_micros() < floor.as_micros())
						{
							return Poll::Ready(Err(TimestampRewind { timestamp: ts, floor }.into()));
						}
						if self.start.is_none_or(|(start, _)| start != seq) {
							self.start = Some((seq, ts));
							self.pictures.latest.clear();
						}
						let reordered = self.pictures.read(first);
						self.cadence.depth = self.cadence.depth.max(reordered);
						self.warmed.get_or_insert_with(|| first.saturating_add(self.warmup));
						let end = first + frame.duration.and_then(time).unwrap_or_default();
						self.advance(end);
						self.group = seq;
						return Poll::Ready(Ok(Some(Event::Frame { frame, arrived })));
					}
					Poll::Ready(Ok(Some(Event::FrameEnd { end, opens }))) => {
						self.group = group.group.start;
						let at = time(end).ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
						let bound = self.presented_end.map(|end| end + self.cadence.slack);
						if std::mem::take(&mut self.unproven) && !pts_contiguous(bound, at) {
							self.lose();
						}
						self.advance(at);
						return Poll::Ready(Ok(Some(Event::FrameEnd { end, opens })));
					}
					Poll::Ready(Ok(Some(event))) => return Poll::Ready(Ok(Some(event))),
					// Still blocked on this group, don't skip it yet.
					Poll::Pending => {}
					// A decode error is real and the caller must see it, not have the group
					// silently dropped.
					Poll::Ready(Err(Failure::Decode(e))) => {
						tracing::warn!(
							track = &*self.name,
							group = group.group.start,
							error = ?e,
							"group payload failed to decode; ending the reader"
						);
						return Poll::Ready(Err(e));
					}
					Poll::Ready(Err(Failure::Lost(e))) => {
						// The group aged out of the relay cache (`Error::Old`) or was otherwise
						// aborted. Any sequences between it and the next buffered group were
						// evicted alongside it, so jump straight to that group instead of
						// stepping one-by-one and then blocking on a sequence gap of groups
						// that will never arrive.
						tracing::warn!(
							track = &*self.name,
							group = group.group.start,
							error = ?e,
							"current group evicted; skipping to next buffered group"
						);
						// Whatever the group still held is lost, so this is a skip like any other.
						self.lose();
						let current = self.current;
						self.discard(|group| group.start <= current)?;
						self.current = self.pending.front().map_or(self.current + 1, |g| g.start);
						// Said now rather than with the gap, which waits for the next group: what
						// the caller holds of this one need not wait for a successor.
						return Poll::Ready(Ok(Some(Event::Cut {
							observed: kio::clock::now(),
						})));
					}
					// Cleanly finished group: advance past its key.
					Poll::Ready(Ok(None)) => {
						// A data track's marker carries no timestamp, so it ends where this reader
						// got to. Before the first item there is nothing to end.
						if let Content::Bare { ended } = &mut group.content
							&& !std::mem::replace(ended, true)
							&& let Some(edge) = self.edge
						{
							let end = u64::try_from(edge.as_micros())
								.ok()
								.and_then(|micros| Timestamp::from_micros(micros).ok())
								.ok_or(moq_net::Error::Decode(moq_net::DecodeError::BoundsExceeded))?;
							self.group = group.group.start;
							// It has no timestamp to prove the keys stepped over below it held nothing.
							if std::mem::take(&mut self.unproven) {
								self.lose();
							}
							return Poll::Ready(Ok(Some(Event::FrameEnd { end, opens: true })));
						}
						// A group its producer finished whole presents up to its end, which can pass
						// what its frames reach when they carry no duration.
						let whole = group.presentation.end(&group.group).and_then(time);
						if let Some(end) = group.max_end.max(whole) {
							self.presented_end = Some(end);
							// Frames it carried say where its last picture ends: exactly when a duration
							// or its end reaches past them, otherwise one picture past the highest.
							if self.start.is_some_and(|(seq, _)| seq == group.group.start) {
								let step = self.pictures.step();
								if self.pictures.highest().is_some_and(|highest| end > highest) {
									self.cadence.slack = std::time::Duration::ZERO;
								} else if !step.is_zero() {
									self.cadence.slack = step;
								}
							}
						}
						self.pending.pop_front();
						self.current += 1;
						self.note_group_edge();
						return Poll::Ready(Ok(Some(Event::GroupEnd)));
					}
				}
			}

			// The ordered reader hands out a group only once it resolved every key below it: a
			// declared skip, one the ranges leave out, or one it gave up on. So the cursor steps to
			// the next group at once, past one aborted before anything of it was read.
			if let Some(front) = self.pending.front_mut()
				&& front.start > self.current
			{
				if front.reapable(waiter) {
					self.discard_front(1)?;
					continue;
				}
				let next = front.start;
				// Keys the publisher declared skipped hold no group. Any other run lost media unless
				// the group past it continues the timeline, which its first frame shows.
				if !self.is_skipped(self.current..next) {
					self.unproven = true;
				}
				self.current = next;
				self.note_group_edge();
				continue;
			}

			// Reap later aborts only when delivery blocks. An aborted group past the current one
			// must not hold its buffer. Buffered frames and faults stay in delivery order; the
			// current group has its eviction path above. Live groups register the waiter here so a
			// later abort wakes the reader.
			let current = self.current;
			self.discard(|group| group.start > current && group.reapable(waiter))?;

			// The current group's furthest presentation point (timestamp + duration).
			let current_end = if !self.opaque_groups
				&& let Some(current) = self.pending.front_mut()
				&& current.start <= self.current
			{
				let polled = current.poll_min_timestamp(waiter, &self.format, true);
				// A frame that landed since the read above is delivered, not judged: its end can
				// reach the next group, and skipping there would throw it away as lost. A held frame
				// waits on frames still to come instead.
				if current.ready() && !held {
					continue;
				}
				match polled {
					// A picture still on its way may present before the furthest one here.
					Poll::Ready(Some(_)) if !partial => current.max_end,
					_ => None,
				}
			} else {
				None
			};

			// The current group is blocking. Everything it could still present ends
			// where the next group begins, so skip once that reach falls a full budget
			// behind the newest content, the same measure as a missing group. Its own
			// first frame is no bound once reading began: a group longer than the budget
			// would be cut short whenever it blocks behind a newer one racing ahead on its
			// own stream. Only the start, above, measures the first frame. Skip early too
			// once it has presented up to where the next group begins (duration
			// coverage), since nothing is left worth waiting for.
			// While the reader warms, the start reached the warmup further back than the max delay.
			let budget = match self.warming() {
				true => self.max_delay.saturating_add(self.warmup),
				false => self.max_delay,
			};
			// Until the first item, the first group has as long to arrive as the wire keeps it.
			let budget = match (self.edge, self.wire_max) {
				(None, Some(max)) => budget.max(max),
				_ => budget,
			};
			let target = if self.opaque_groups {
				None
			} else {
				let next_group = self.poll_next_group(waiter);
				let max_timestamp = self.poll_newest(waiter);
				next_group.filter(|&(_, start)| {
					max_timestamp.saturating_sub(start) >= budget || current_end.is_some_and(|end| end >= start)
				})
			};
			let target = match target {
				Some((i, start)) => Some((i, Some(start))),
				// Looking at the later groups can fill the max buffer while the cursor's group holds its
				// first frame, which it then judges by what it holds and reads, as any group holding a
				// frame does rather than be skipped. One still holding nothing is skipped below.
				None if held && self.memory.full() && self.pending.front().is_some_and(GroupBuffer::ready) => continue,
				// Once the later groups fill the max buffer, no more of them can be held while it waits,
				// so move on to the next group even with nothing of it read yet: it reads as the
				// cursor's group, and each such skip refunds what the group left behind held.
				None if self.memory.full() => self
					.pending
					.iter()
					.position(|group| group.start > self.current)
					.map(|i| (i, self.pending[i].min_timestamp.and_then(time))),
				None => None,
			};

			if let Some((new_idx, next_start)) = target {
				self.skip_to(new_idx, next_start, current_end)?;
				continue;
			}

			if finished && self.pending.is_empty() {
				if let Reader::Failed(..) = self.reader
					&& let Reader::Failed(_, err) = std::mem::replace(&mut self.reader, Reader::Lost)
				{
					// The caller only gets the bare error, with nothing to say which track died.
					tracing::warn!(track = &*self.name, error = ?err, "track failed; ending the reader");
					return Poll::Ready(Err(err));
				}
				return Poll::Ready(Ok(None));
			}

			return Poll::Pending;
		}
	}

	// Before the first item, settle which group is read first. Ready with whether the cursor's group
	// may be read, false having dropped it, unread, for a later one.
	fn poll_first(&mut self, more: bool, waiter: &kio::Waiter) -> Poll<Result<bool, F::Error>> {
		if self.edge.is_some() || self.opaque_groups || !matches!(self.startup, Startup::Started) {
			return Poll::Ready(Ok(true));
		}
		match ready!(self.poll_covering(more, waiter)) {
			Ok(true) => self.poll_whole_start(waiter),
			moved => Poll::Ready(moved),
		}
	}

	// Before the first item, wait for all of the cursor's group when a newer one superseded it: the
	// budget may expire it partway through, and nothing read of it yet means the reader can still
	// start on the newer one instead. Ready with whether the cursor's group may be read, false
	// having dropped it, unread, for the next one.
	fn poll_whole_start(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, F::Error>> {
		if !self.expires {
			return Poll::Ready(Ok(true));
		}
		// Named before its stream lands, which oldest first may be only once this group is through.
		self.poll_largest(waiter);
		let Some(group) = self.pending.front().map(|group| group.start) else {
			return Poll::Ready(Ok(true));
		};
		let successor = self.pending.len() > 1;
		if group > self.current || !(successor || self.largest.is_some_and(|largest| largest.group > group)) {
			return Poll::Ready(Ok(true));
		}
		let front = self.pending.front_mut().expect("just read");
		let whole = front.poll_whole(waiter, &self.format);
		// Media up to where the next group begins leaves nothing worth waiting for.
		let end = front.max_end;
		let covers =
			|start: Option<std::time::Duration>| start.is_some_and(|start| end.is_some_and(|end| end >= start));
		match whole {
			Poll::Ready(true) => return Poll::Ready(Ok(true)),
			Poll::Ready(false) => {}
			Poll::Pending if covers(self.poll_next_group(waiter).map(|(_, start)| start)) => {
				return Poll::Ready(Ok(true));
			}
			// No more of it can be held, so it never will be whole. With nothing to start on
			// instead, it is read as it comes.
			Poll::Pending if self.memory.full() && !successor => return Poll::Ready(Ok(true)),
			Poll::Pending if self.memory.full() => {}
			Poll::Pending => return Poll::Pending,
		}
		tracing::debug!(
			track = &*self.name,
			group,
			"first group superseded and incomplete; starting on the next"
		);
		if let Err(err) = self.discard_front(1) {
			return Poll::Ready(Err(err));
		}
		self.current = self.pending.front().map_or(group + 1, |group| group.start);
		Poll::Ready(Ok(false))
	}

	// How far behind the live edge this reader starts.
	fn reach(&self) -> std::time::Duration {
		self.min_delay
			.unwrap_or_default()
			.min(self.max_delay)
			.saturating_add(self.warmup)
	}

	// Before the first item of a live join at a stated min, move the cursor to the group covering the
	// live edge the reader joined at less the reach. The edge at the join, so a reader slow to take
	// its first item starts where it joined. Ready with whether the cursor's group may be read, false
	// having moved it, and pending while a group still to come may cover the point instead.
	fn poll_covering(&mut self, more: bool, waiter: &kio::Waiter) -> Poll<Result<bool, F::Error>> {
		if self.min_delay.is_none() || !self.live {
			return Poll::Ready(Ok(true));
		}
		let Some((joined, start)) = self.joined.and_then(|joined| Some((joined, self.key(joined)?))) else {
			return Poll::Ready(Ok(true));
		};
		let end = (self.pending.iter_mut().find(|group| group.start == joined)).and_then(|group| {
			match group.poll_max_timestamp(waiter, &self.format) {
				Poll::Ready(max) => max.and_then(time),
				Poll::Pending => None,
			}
		});
		let target = end.unwrap_or(start).max(start).saturating_sub(self.reach());
		let covers = |group: &GroupBuffer<F>| self.key(group.start).is_some_and(|start| start <= target);
		if let Some(covering) = self.pending.iter().rposition(covers).filter(|covering| *covering > 0) {
			// Nothing was read, so what lies below is no gap.
			if let Err(err) = self.discard_front(covering) {
				return Poll::Ready(Err(err));
			}
			self.current = self.pending.front().expect("the covering group").start;
			return Poll::Ready(Ok(false));
		}
		// Alone below the live edge, a group beginning before the point is short of it until its own media
		// passes it or the next group begins after it.
		let short = (self.pending.front().and_then(|group| self.key(group.start))).is_some_and(|start| start < target);
		if more
			&& short && !self.memory.full()
			&& self.pending.len() == 1
			&& let Some(group) = self.pending.front_mut()
			&& group.start < joined
			&& !matches!(group.poll_whole(waiter, &self.format), Poll::Ready(false))
			&& group.max_end.is_none_or(|end| end <= target)
		{
			return Poll::Pending;
		}
		Poll::Ready(Ok(true))
	}

	// Before the first item, move the cursor past its group when that group's first frame trails the
	// newest content by more than the budget and the next group still starts at or before the live
	// edge less the reach, so it is not what the start covers, and repeat for the group it lands on.
	// An unpaced reader measures from where the group ends instead. Returns whether it moved.
	fn start_skip(&mut self, waiter: &kio::Waiter) -> Result<bool, F::Error> {
		// The newest content lies in the highest group with a timestamp, which a skip never drops, so
		// one read serves every skip and a long backlog is walked once.
		let mut newest = None;
		let mut moved = false;
		while let Some(group) = self.pending.front_mut() {
			if group.start > self.current {
				break;
			}
			let _ = group.poll_min_timestamp(waiter, &self.format, true);
			let Some(first) = group.buffered.front().and_then(|(frame, ..)| time(frame.timestamp)) else {
				break;
			};
			let current_end = group.max_end;
			// The next group that arrived, even one whose first frame is still in flight: that frame
			// may land within the budget, so skipping on to a later group could drop the one the start
			// belongs on. Until it lands, nothing is skipped, as `@moq/hang`'s consumer waits on its
			// successor's start.
			let Some(idx) = self.pending.iter().position(|group| group.start > self.current) else {
				break;
			};
			let Poll::Ready(Some(next_start)) = self.pending[idx].poll_min_timestamp(waiter, &self.format, false)
			else {
				break;
			};
			let Some(next_start) = time(next_start) else {
				break;
			};
			let newest = *newest.get_or_insert_with(|| self.poll_newest(waiter));
			let from = match self.unpaced {
				true => self.pending[0]
					.whole_end(waiter)
					.map_or(next_start, |end| end.min(next_start)),
				false => first,
			};
			// Nothing has been read, so the reader still warms.
			if newest.saturating_sub(from) <= self.max_delay.saturating_add(self.warmup) {
				break;
			}
			// The group the start reaches back to is kept: the next one begins past that point.
			let reach = self.reach();
			if !reach.is_zero() && next_start > newest.saturating_sub(reach) {
				break;
			}
			self.skip_to(idx, Some(next_start), current_end)?;
			moved = true;
		}
		Ok(moved)
	}

	// The first group past the cursor with a timestamp, the skip target, and where it starts.
	fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Option<(usize, std::time::Duration)> {
		for (i, group) in self.pending.iter_mut().enumerate() {
			if group.start <= self.current {
				continue;
			}

			if let Poll::Ready(Some(ts)) = group.poll_min_timestamp(waiter, &self.format, false)
				&& let Some(ts) = time(ts)
			{
				return Some((i, ts));
			}
		}
		None
	}

	// The max timestamp across the groups past the cursor, or zero without one.
	fn poll_newest(&mut self, waiter: &kio::Waiter) -> std::time::Duration {
		for group in self.pending.iter_mut().rev() {
			if group.start <= self.current {
				break;
			}

			// Older groups won't be newer than this.
			if let Poll::Ready(Some(ts)) = group.poll_max_timestamp(waiter, &self.format)
				&& let Some(ts) = time(ts)
			{
				return ts;
			}
		}
		std::time::Duration::ZERO
	}

	// Move the cursor to the pending group at `new_idx`, dropping what lies below it. `next_start` is
	// where that group begins, if read, and `current_end` how far the group left behind presented.
	fn skip_to(
		&mut self,
		new_idx: usize,
		next_start: Option<std::time::Duration>,
		current_end: Option<std::time::Duration>,
	) -> Result<(), F::Error> {
		// Without a start read yet, nothing proves the timeline continues.
		let hole = self.opaque_groups
			|| next_start.is_none_or(|start| !pts_contiguous(current_end.or(self.presented_end), start));
		let had_marker = self.pending.iter().take(new_idx).any(GroupBuffer::marker);
		// Buffered frames are thrown away, and `current_end` counts them, so contiguity alone would hide them.
		let discarded = self
			.pending
			.iter()
			.take(new_idx)
			.any(|group| !group.buffered.is_empty());
		// `pending` is in sequence order, so what lies below the target is its prefix.
		self.discard_front(new_idx)?;
		if hole || had_marker || discarded {
			self.lose();
		}
		let new_current = self.pending.front().map(|g| g.start).unwrap();

		tracing::debug!(old = self.current, new = new_current, "skipping slow groups");

		self.current = new_current;
		self.note_group_edge();
		Ok(())
	}

	// The reader has not yet read the warmup past its first frame.
	fn warming(&self) -> bool {
		self.warmed
			.is_none_or(|warmed| self.edge.is_none_or(|edge| edge < warmed))
	}

	/// Has the publisher already declared an end when it answers? Unlike polling for the
	/// largest frame, this also settles an open, empty local track.
	pub(super) fn poll_recording(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<bool>> {
		let track = self.subscriber();
		let largest = ready!(track.poll_answered(waiter))?;
		match track.poll_finished(waiter)? {
			Poll::Ready(end) => {
				// On older wires the end can overtake the first group. Wait for
				// the edge (or a settled empty track) before comparing them.
				let fin = end.group.saturating_add(u64::from(end.frame != 0));
				let largest = if largest.is_none() && fin > 0 {
					self.poll_largest(waiter);
					if self.largest.is_none() && !self.largest_ended {
						return Poll::Pending;
					}
					self.largest
				} else {
					largest
				};
				// A publisher can declare an end ahead of its live edge.
				let next = largest.map_or(fin, |at| at.group.saturating_add(1));
				Poll::Ready(Ok(next >= fin || self.subscriber().is_skipped(next..fin)))
			}
			Poll::Pending => {
				// A nonempty answer can precede a separate end message. Leave
				// the cursor untouched until the first frame is available.
				if largest.is_some() && !ready!(self.poll_pull(false, waiter)) {
					let Some(first) = self.pending.front() else {
						return Poll::Pending;
					};
					let _ = ready!(first.group.clone().poll_next_frame(waiter));
				}
				Poll::Ready(Ok(false))
			}
		}
	}

	/// Reuse the decoder when reopening an unread subscription from the beginning.
	pub(super) fn into_format(self) -> F {
		self.format
	}

	// The subscription, which only an error ending the reader drops.
	pub(super) fn subscriber(&mut self) -> &mut moq_net::track::Ordered {
		match &mut self.reader {
			Reader::Reading(track) | Reader::Failed(track, _) => track,
			Reader::Ended | Reader::Lost => unreachable!("read only until an error ends the reader"),
		}
	}

	// Media this reader will never deliver: the next item is preceded by a gap.
	fn lose(&mut self) {
		self.gap = true;
		self.unproven = false;
	}

	fn advance(&mut self, end: std::time::Duration) {
		if self.edge.is_none_or(|edge| end > edge) {
			self.edge = Some(end);
		}
	}

	fn note_group_edge(&mut self) {
		if let Some((_, ts)) = self.start {
			self.floor = Some(ts);
		}
	}

	/// Receive group handles and wait for the track and every received group to finish.
	pub(crate) fn poll_received(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Reader::Ended | Reader::Lost = self.reader {
			return Poll::Ready(());
		}
		if !ready!(self.poll_pull(false, waiter)) {
			return Poll::Pending;
		}
		if let Reader::Failed(..) = self.reader {
			return Poll::Pending;
		}
		let first = self
			.pending
			.partition_point(|group| self.received.is_some_and(|last| group.start <= last));
		for group in self.pending.range_mut(first..) {
			if !matches!(group.group.poll_finished(waiter), Poll::Ready(Ok(_))) {
				return Poll::Pending;
			}
			self.received = Some(group.start);
		}
		Poll::Ready(())
	}

	// Take in any new groups, shedding those that went stale while they waited, and return whether the
	// track finished or failed. Reads their first frames to judge them only when `payload`. Pending only
	// to yield, having woken the task.
	fn poll_pull(&mut self, payload: bool, waiter: &kio::Waiter) -> Poll<bool> {
		let mut budget = kio::coop::Budget::new(32);
		loop {
			let held = self.pending.back().map(|group| group.start);
			let finished = self.poll_read_finish(waiter).is_ready();
			if self.pending.back().map(|group| group.start) != held {
				self.shed(held, payload, waiter);
				// What it dropped may leave room for groups a full max buffer held back.
				if self.gated && !self.pull_gated() {
					// Room to pull is a retry, which would swallow the yield.
					self.gated = false;
					ready!(budget.poll_yield(waiter));
					continue;
				}
			}
			return Poll::Ready(finished);
		}
	}

	// Reads any new groups from the track until it finished or failed.
	//
	// Returns Pending until all groups have been consumed.
	fn poll_read_finish(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.collect_pending(waiter);
		self.gated = false;
		if let Reader::Failed(..) = self.reader {
			return Poll::Ready(());
		}
		let mut passed = None;
		loop {
			// Past the max buffer, later groups wait in the transport's cache.
			if self.pull_gated() {
				self.gated = true;
				return Poll::Pending;
			}
			let next = match ready!(self.subscriber().poll_next_item(waiter)) {
				Ok(next) => next,
				Err(err) => {
					if let Reader::Reading(track) = std::mem::replace(&mut self.reader, Reader::Ended) {
						self.reader = Reader::Failed(track, err.into());
					}
					return Poll::Ready(());
				}
			};
			// Any item shows the subscription answered, so the publisher's largest now says where it
			// stood as it began.
			self.join(waiter);

			let group = match next {
				Some(moq_net::track::Item::Group(group)) if self.min_group.is_some_and(|min| group.start < min) => {
					continue;
				}
				Some(moq_net::track::Item::Gap { range, .. }) if self.min_group.is_some_and(|min| range.end <= min) => {
					continue;
				}
				Some(moq_net::track::Item::Group(group)) => group,
				// What the ordered reader gave up was never read, so it is backlog when produced before
				// the subscription. Its landing is the latest group's, so a gap reaching past the join
				// may report one produced since, and folds nothing.
				Some(moq_net::track::Item::Gap { range, landed, .. }) => {
					self.passed = self.passed.max(range.end);
					if self.joined.is_some_and(|joined| range.end.saturating_sub(1) <= joined) {
						self.backlog = self.backlog.max(landed);
					}
					passed = landed.or(passed);
					continue;
				}
				// An item this version does not know is not a group to read.
				Some(_) => continue,
				// Track is finished.
				None => return Poll::Ready(()),
			};

			let mut reader = GroupBuffer::new(group, self.memory.clone());
			reader.passed = passed.take();
			// Groups come in key order, so only a live start, which jumped to the newest, leaves any
			// below the cursor.
			if reader.start < self.current {
				tracing::debug!(old = ?reader.start, current = ?self.current, "skipping old group");
				Self::skip(self.joined, &mut self.backlog, &reader);
				continue;
			}
			self.pending.push_back(reader);
			self.collect_pending(waiter);
		}
	}

	// Drop each group pulled past `held` that fell the subscription's live max behind while it waited, as
	// the publisher does one it still has to send. The track hands over whatever it holds, so a decoder
	// slower than the media would otherwise fall behind without bound. Judged once, by where their keys
	// say they start unless `payload`: as pulled, or once the next is, for one only its start bounds.
	fn shed(&mut self, held: Option<u64>, payload: bool, waiter: &kio::Waiter) {
		let Some(budget) = widest(&self.subscriber().subscription()) else {
			return;
		};
		// The publisher's largest stands for what a full max buffer left in the transport.
		self.poll_largest(waiter);
		let largest = self.largest.map(|largest| largest.group);
		let newest = match self.opaque_groups {
			true => None,
			false => {
				let read = payload.then(|| self.poll_newest(waiter));
				let named = largest.max(self.pending.back().map(|back| back.start));
				read.max(named.and_then(|named| self.key(named)))
			}
		};
		// Where the groups above start presenting, and when the next one landed.
		let mut above: Option<(Option<std::time::Duration>, Instant)> = (self.pending.back())
			.filter(|back| largest.is_some_and(|largest| largest > back.start))
			.map(|_| (None, kio::clock::now()));
		for i in (0..self.pending.len()).rev() {
			let end = self.pending[i].group.end().and_then(|end| self.key(end));
			let named = self.key(self.pending[i].start).filter(|_| !self.opaque_groups);
			let group = &mut self.pending[i];
			if held.is_some_and(|held| group.start <= held) && !(group.unjudged && group.delivered == 0) {
				break;
			}
			let landed = group.group.created();
			let start = match payload {
				true => match group.poll_min_timestamp(waiter, &self.format, false) {
					Poll::Ready(start) => start.and_then(time),
					// A full max buffer leaves it unread, and its key still says.
					Poll::Pending => named,
				},
				false => named,
			};
			// A full max buffer pulls one group at a time, so what bounds it may still be in the transport.
			group.unjudged = above.is_some_and(|(next, _)| end.or(next).is_none());
			let stale = above.is_some_and(|(next, landed)| {
				let behind = (newest.zip(end.or(next))).map(|(newest, reach)| newest.saturating_sub(reach));
				landed.elapsed() >= budget || behind.is_some_and(|behind| behind >= budget)
			});
			// A group that failed before any of it arrived replaces nothing.
			if !group.reapable(waiter) {
				let landed = group.passed.unwrap_or(landed);
				above = Some((start.or(above.and_then(|(next, _)| next)), landed));
			}
			if stale && let Some(group) = self.pending.remove(i) {
				Self::skip(self.joined, &mut self.backlog, &group);
			}
		}
	}

	fn collect_pending(&mut self, waiter: &kio::Waiter) {
		if self.pending.len() < self.collect_at {
			return;
		}
		let current = self.current;
		self.pending.retain_mut(|group| {
			// Keep the cursor's gap and anything already decoded, including markers and faults.
			// A never-read evicted group holds no event that its missing sequence cannot say.
			group.start == current || !group.is_empty() || !group.poll_aborted(waiter)
		});
		self.collect_at = self.pending.len().saturating_mul(2).max(1);
	}

	// Whether the max buffer holds back the next group: it is full, and the cursor's group already has a
	// successor to move on to, so however small the cap, a stalled group can always be skipped.
	fn pull_gated(&self) -> bool {
		self.memory.full() && self.pending.len() >= 2
	}

	// Note `group` dropped without delivering all of it: backlog when the publisher's largest at the
	// subscription's start reached it. One above was produced since, such as an outage's.
	fn skip(joined: Option<u64>, backlog: &mut Option<Instant>, group: &GroupBuffer<F>) {
		if joined.is_some_and(|joined| group.start <= joined) {
			*backlog = (*backlog).max(Some(group.group.created()));
		}
	}

	// Take every largest the publisher reported since the last poll.
	fn poll_largest(&mut self, waiter: &kio::Waiter) {
		while let Poll::Ready(largest) = self.subscriber().poll_largest(waiter) {
			if largest.is_none() {
				self.largest_ended = true;
				return;
			}
			self.largest = self.largest.max(largest);
		}
	}

	// Where the publisher stood as the subscription began, taken once: after its answer rather than
	// from a group that raced it, and at the latest as the start is decided, before anything is
	// dropped against it.
	fn join(&mut self, waiter: &kio::Waiter) {
		if self.joined.is_some() {
			return;
		}
		self.poll_largest(waiter);
		self.joined = self.largest.map(|largest| largest.group);
	}

	// Drop the pending groups `pick` selects without delivering them. A drop must not hide what
	// was already found, so the lowest one holding a fault, or with frames below the start of the
	// latest delivered group, ends the reader instead. What was never read stays unread: decoding
	// data only to throw it away is work a peer could force.
	fn discard(&mut self, mut pick: impl FnMut(&mut GroupBuffer<F>) -> bool) -> Result<(), F::Error> {
		let start = self.start;
		let mut fault = None;
		let (joined, backlog) = (self.joined, &mut self.backlog);
		self.pending.retain_mut(|group| {
			if !pick(group) {
				return true;
			}
			Self::skip(joined, backlog, group);
			if fault.is_none() {
				fault = Self::discard_fault(start, group);
			}
			false
		});
		self.discarded(fault)
	}

	// `discard` of the lowest `count` pending groups, in time proportional to them rather than to every
	// pending group, so a start that skips a long backlog one group at a time stays linear.
	fn discard_front(&mut self, count: usize) -> Result<(), F::Error> {
		let start = self.start;
		let mut fault = None;
		for mut group in self.pending.drain(..count) {
			Self::skip(self.joined, &mut self.backlog, &group);
			if fault.is_none() {
				fault = Self::discard_fault(start, &mut group);
			}
		}
		self.discarded(fault)
	}

	// The fault a discarded group would hide: its own, or frames below the latest delivered start.
	fn discard_fault(start: Option<(u64, Timestamp)>, group: &mut GroupBuffer<F>) -> Option<F::Error> {
		match (start, group.min_timestamp) {
			(Some((prev, floor)), Some(min))
				if group.start > prev
					&& time(min)
						.zip(time(floor))
						.is_some_and(|(min, floor)| min.as_micros() < floor.as_micros()) =>
			{
				Some(TimestampRewind { timestamp: min, floor }.into())
			}
			_ => group.fault.take(),
		}
	}

	fn discarded(&self, fault: Option<F::Error>) -> Result<(), F::Error> {
		match fault {
			Some(err) => {
				tracing::warn!(track = &*self.name, error = ?err, "discarded a malformed group; ending the reader");
				Err(err)
			}
			None => Ok(()),
		}
	}

	/// Whether the publisher declared every group start in `groups` skipped, so no group lies
	/// there; see [`moq_net::track::Ordered::is_skipped`]. A group with nothing possible
	/// below it is its track's first. False once an error ended the reader.
	pub fn is_skipped(&self, groups: std::ops::Range<u64>) -> bool {
		match &self.reader {
			Reader::Reading(track) | Reader::Failed(track, _) => track.is_skipped(groups),
			Reader::Ended | Reader::Lost => false,
		}
	}

	/// Whether everything up to the publisher's largest was read or will never come, so a pending
	/// read waits on media yet to be published rather than on its way here. The publisher says a
	/// track has no group yet as it answers the subscription.
	pub(crate) fn caught_up(&mut self, waiter: &kio::Waiter) -> bool {
		if let Reader::Ended | Reader::Lost = self.reader {
			return true;
		}
		self.poll_largest(waiter);
		let largest = match self.largest {
			Some(largest) => largest,
			None => match self.subscriber().poll_answered(waiter) {
				Poll::Ready(Ok(Some(largest))) => largest,
				// A read reports why a failed answer failed.
				Poll::Ready(Ok(None) | Err(_)) => return true,
				Poll::Pending => return self.largest_ended,
			},
		};
		if self.next.is_some() {
			return false;
		}
		if let Some(group) = self.pending.front()
			&& group.start <= largest.group
		{
			// The largest group stays open at the live edge, so it is read up to the largest frame.
			return group.start == largest.group && !group.ready() && group.group.index() > largest.frame;
		}
		let next = self.current.max(self.passed).max(self.min_group.unwrap_or(0));
		next > largest.group || self.is_skipped(next..largest.group.saturating_add(1))
	}

	/// Set the [`Delay`], mid-stream or before the first read.
	///
	/// [`Delay::max`] is clamped to the track's max age like [`new`](Self::new). Each live join of
	/// the subscription keeps where it started and takes the requested max verbatim, plus any
	/// [`Playout::warmup`]. A [`Delay::min`] moves where this reader keeps a start still to come,
	/// reading an unstated one as zero. A min past the max starts at the max, since the publisher
	/// serves nothing older. A missing group is given up by the subscription's max alone.
	pub fn set_delay(&mut self, delay: Delay) {
		self.set_skip(delay);
		// The transport enforces the same budget on the subscription itself, so a
		// tolerance set here has to reach it: otherwise moq-net skips the very groups
		// this consumer was told to wait for, before they ever get here.
		let kept = delay.max.map(|max| max.saturating_add(self.warmup));
		self.wire_max = match self.settled {
			true => kept,
			false => wire_max(delay, self.warmup),
		};
		self.settles = kept.filter(|_| self.wire_max != kept);
		self.retune();
	}

	// Carry `wire_max` on each live join, without reaching below the group the reader started at: a
	// widened join asks again for every group it reaches. So one narrowed to a stated min, or to the
	// latest group, is held as history from the start instead, the latest one as soon as the
	// publisher names it, before the reader takes its first item. Nothing from the start on can be
	// older than the max until the max has passed since, so holding it keeps nothing the live join
	// would drop. After that it joins live again, and the publisher sheds what falls behind.
	fn retune(&mut self) {
		use moq_net::track::Start;
		let max = self.wire_max;
		let released = self.released();
		let narrowed = self.min_delay.is_some() || matches!(self.startup, Startup::Newest);
		let started = matches!(self.startup, Startup::Started);
		if !started {
			self.join(&kio::Waiter::noop());
		}
		let (Reader::Reading(track) | Reader::Failed(track, _)) = &mut self.reader else {
			// An ended reader has no subscription left to tune.
			return;
		};
		let current = track.subscription();
		let mut subscription = current.clone();
		self.joining = false;
		for range in &mut subscription.ranges {
			match range.start {
				Start::Live { min, max: held } => {
					let narrow = widens(max, held) && (started || narrowed) && !released;
					// Only a join at the latest group starts where the publisher stood.
					let latest = held.is_some_and(|held| held.is_zero());
					let start = match started {
						true => Some(self.current),
						false => self.joined.filter(|_| latest),
					};
					match start {
						_ if !narrow => range.start = Start::Live { min, max },
						Some(start) if range.end.is_none_or(|end| end >= start) => {
							range.start = Start::Time(start);
							self.pins.push((start, range.end));
							self.held.get_or_insert_with(kio::clock::now);
						}
						Some(_) => {}
						None => self.joining = true,
					}
				}
				Start::Time(start) if released => {
					if let Some(pin) = self.pins.iter().position(|pin| *pin == (start, range.end)) {
						self.pins.swap_remove(pin);
						range.start = Start::Live { min: None, max };
					}
				}
				_ => {}
			}
		}
		if subscription != current {
			let _ = track.update(subscription);
		}
	}

	// Retune once the start is decided, and from there as the reader's place calls for it.
	fn poll_retune(&mut self, waiter: &kio::Waiter) {
		let first = self.began.is_none();
		let began = *self.began.get_or_insert(self.current);
		let caught = self.current > self.joined.map_or(began, |joined| joined.max(began));
		let settles = match !self.settled && self.edge.is_some() && caught {
			true => {
				self.settled = true;
				self.settles.take()
			}
			false => None,
		};
		if let Some(max) = settles {
			self.wire_max = Some(max);
		}
		if settles.is_some() || (first && self.joining) {
			self.retune();
		}
		if let Some(at) = self.releases() {
			let timer = self
				.release
				.get_or_insert_with(|| AssertUnwindSafe(Box::pin(kio::clock::sleep_until(at))));
			if timer.deadline() != at {
				timer.as_mut().reset(at);
			}
			if waiter.poll_future(timer.as_mut()).is_ready() {
				self.retune();
			}
		}
	}

	// When the held joins return to live: once the max has passed since, the start may be older than it.
	fn releases(&self) -> Option<Instant> {
		let held = self.held.filter(|_| !self.pins.is_empty())?;
		Some(held.saturating_add(self.wire_max?))
	}

	// Whether the max has passed since a join was held.
	fn released(&self) -> bool {
		self.held
			.zip(self.wire_max)
			.is_some_and(|(held, max)| held.saturating_add(max) <= kio::clock::now())
	}

	// The time a group start names, `None` on a track with no timescale.
	fn key(&self, start: u64) -> Option<std::time::Duration> {
		let (Reader::Reading(track) | Reader::Failed(track, _)) = &self.reader else {
			return None;
		};
		time(Timestamp::new(start, track.info().timescale?).ok()?)
	}

	/// Skip at `delay`, clamped like [`set_delay`](Self::set_delay), leaving the subscription's
	/// delay as it is. A delay past the subscription's skips nothing later, since the transport
	/// drops a group first.
	pub(crate) fn skipping_at(mut self, delay: Delay) -> Self {
		self.set_skip(delay);
		self
	}

	// Wait and skip at `delay`, its max clamped to the track's max age.
	fn set_skip(&mut self, delay: Delay) {
		if let Reader::Reading(track) | Reader::Failed(track, _) = &self.reader {
			self.min_delay = delay.min;
			self.max_delay = delay
				.max
				.unwrap_or(std::time::Duration::MAX)
				.min(track.info().max_age.unwrap_or(std::time::Duration::MAX));
		}
	}

	/// Cap the bytes of decoded frames held ahead of the reader, counting the wire payload they share
	/// and each frame's and group's own overhead (default [`DEFAULT_MAX_BUFFER`]). Past it the consumer stops decoding ahead
	/// and pulling new groups; see the type docs.
	#[cfg(test)]
	pub(crate) fn set_max_buffer(&mut self, bytes: usize) {
		self.memory.set_max(bytes);
	}

	/// The bytes currently charged against [`set_max_buffer`](Self::set_max_buffer).
	#[cfg(test)]
	pub(crate) fn buffered_bytes(&self) -> usize {
		self.memory.used()
	}
}

/// Why a group stopped buffering.
enum Failure<E> {
	/// A consumed payload failed to decode, so the track is malformed.
	Decode(E),
	/// The transport aborted or evicted the group before its next frame arrived.
	Lost(E),
}

/// Internal reader for a group of frames.
///
/// Handles two-phase frame reading (get FrameConsumer, then read all data),
/// timestamp parsing, and min/max timestamp tracking for age decisions.
struct GroupBuffer<F: Container> {
	group: moq_net::group::Consumer,

	// When the groups the ordered reader gave up just below this one landed, if any did.
	passed: Option<Instant>,

	// Whether a newer group exists but not yet where this one ends, so its age is still to be judged.
	unjudged: bool,

	// The current frame index within the group.
	index: usize,

	content: Content,

	// A decode error found while looking ahead, delivered after the frames buffered before it.
	fault: Option<F::Error>,

	// Read frames that haven't been consumed yet, each with when its wire frame landed.
	// Each with when it arrived and what it holds against the max buffer.
	buffered: VecDeque<(Frame, Instant, usize)>,
	markers: VecDeque<(usize, Timestamp)>,
	delivered: usize,

	// The consumer's max buffer, and how much of it this group holds, refunded when it drops.
	memory: Memory,
	charged: usize,

	// The minimum timestamp in the group.
	min_timestamp: Option<Timestamp>,

	// The maximum timestamp in the group.
	presentation: super::Presentation,

	// The furthest presentation point reached so far, i.e. max(timestamp + duration).
	// Equals the max timestamp when the container carries no per-frame duration.
	// Stored as a wall-clock duration so cross-scale comparisons are cheap.
	max_end: Option<std::time::Duration>,
}

/// What a group has carried so far.
enum Content {
	/// No wire frame: an empty group means nothing.
	Empty,
	/// Wire frames but no media, so a marker once it finishes.
	Marker,
	/// A data track's marker: one object with no bytes. `ended` once it was read as an end,
	/// since it has no timestamp of its own.
	Bare { ended: bool },
	/// A decodable (non-marker) frame was buffered.
	Media { untimed_tail: bool },
}

impl<F: Container> GroupBuffer<F> {
	fn new(group: moq_net::group::Consumer, memory: Memory) -> Self {
		let mut this = Self {
			group,
			passed: None,
			unjudged: false,
			index: 0,
			content: Content::Empty,
			fault: None,
			buffered: VecDeque::new(),
			markers: VecDeque::new(),
			delivered: 0,
			presentation: Default::default(),
			min_timestamp: None,
			max_end: None,
			memory,
			charged: 0,
		};
		this.charge(std::mem::size_of::<Self>());
		this
	}

	/// Poll for the next frame from this group.
	/// Whether [`Self::poll_read`] would hand out an item without reading the wire: a frame
	/// looked ahead, or a marker it reached.
	fn ready(&self) -> bool {
		!self.buffered.is_empty() || self.markers.front().is_some_and(|(index, _)| *index <= self.delivered)
	}

	fn poll_read(&mut self, waiter: &kio::Waiter, format: &F) -> Poll<Result<Option<Event>, Failure<F::Error>>> {
		loop {
			if self.markers.front().is_some_and(|(index, _)| *index <= self.delivered) {
				let (index, end) = self.markers.pop_front().unwrap();
				self.refund(MARKER_COST);
				return Poll::Ready(Ok(Some(Event::FrameEnd { end, opens: index == 0 })));
			}
			if let Some((frame, arrived, cost)) = self.buffered.pop_front() {
				self.delivered += 1;
				self.refund(cost);
				return Poll::Ready(Ok(Some(Event::Frame { frame, arrived })));
			}
			if !ready!(self.buffer_once(waiter, format)?) {
				return Poll::Ready(Ok(None));
			}
		}
	}

	/// Whether this group, landed on past keys nothing declared skipped, continues the content read
	/// before it: a frame of it presents by `bound`, within one millisecond. Its lowest picture
	/// decodes within `depth` frames of its first, so it looks no further, nor past its end, its
	/// failure, or a full max buffer. `None` while it holds no frame, when an endpoint, its end, or a
	/// failure comes first.
	fn poll_continues(
		&mut self,
		waiter: &kio::Waiter,
		format: &F,
		bound: Option<std::time::Duration>,
		depth: usize,
	) -> Poll<Option<bool>> {
		// Nothing proves a step with nowhere to continue from, so the first frame decides.
		let depth = if bound.is_some() { depth } else { 0 };
		loop {
			if self.buffered.is_empty() && self.ready() {
				return Poll::Ready(None);
			}
			let continues = (self.buffered.iter().take(depth + 1))
				.any(|(frame, ..)| time(frame.timestamp).is_some_and(|at| pts_contiguous(bound, at)));
			if continues {
				return Poll::Ready(Some(true));
			}
			if self.buffered.len() > depth {
				return Poll::Ready(Some(false));
			}
			// A group holding nothing buffers past a full max buffer, as the cursor's does. One holding
			// a frame judges by what it holds, since only reading frames frees the buffer.
			let lead = self.buffered.is_empty();
			if !lead && self.memory.full() {
				return Poll::Ready(Some(false));
			}
			if !ready!(self.look_once(waiter, format, !lead)) {
				return Poll::Ready((!self.buffered.is_empty()).then_some(false));
			}
		}
	}

	// Add one more frame to the buffer if possible, first returning a decode error the lookahead kept.
	//
	// Returns false if the group is finished.
	fn buffer_once(&mut self, waiter: &kio::Waiter, format: &F) -> Poll<Result<bool, Failure<F::Error>>> {
		if let Some(err) = self.fault.take() {
			return Poll::Ready(Err(Failure::Decode(err)));
		}
		// A failed read is the transport's, while a failed decode is the payload's: an abort of
		// the tail behind a malformed frame must not hide that frame.
		let wire = match ready!(self.group.poll_read_frame(waiter)) {
			Ok(Some(wire)) => wire,
			Ok(None) => {
				// Report a late end to streaming exporters, even after the picture was delivered.
				if let Content::Media { untimed_tail: true } = self.content
					&& let Some(end) = self.presentation.end(&self.group)
					&& let Some(at) = time(end)
					&& Some(at) > self.max_end
				{
					self.note_end(at);
					self.markers.push_back((self.index, end));
					self.charge(MARKER_COST);
					return Poll::Ready(Ok(true));
				}
				return Poll::Ready(Ok(false));
			}
			Err(err) if self.poll_aborted(waiter) => return Poll::Ready(Err(Failure::Lost(err.into()))),
			Err(err) => return Poll::Ready(Err(Failure::Decode(err.into()))),
		};
		if matches!(self.content, Content::Empty) {
			self.content = Content::Marker;
		}
		let arrived = wire.created;
		let size = wire.payload.len();
		let frames = format.decode(wire).map_err(Failure::Decode)?;
		if format.kind() == super::Kind::Data {
			// A data track's marker is one object with no bytes, alone in its group.
			match (&self.content, frames.is_empty()) {
				(Content::Bare { .. }, _) | (Content::Media { .. }, true) => {
					let err = moq_net::Error::Decode(moq_net::DecodeError::ExpectedEnd).into();
					return Poll::Ready(Err(Failure::Decode(err)));
				}
				(_, true) => self.content = Content::Bare { ended: false },
				(_, false) => {}
			}
		}

		// Decoded payloads are views of the wire payload, which stays allocated while any of them is
		// held, so the last one read also holds whatever of it the views leave out, such as a header.
		let mut views = 0;
		let first = self.buffered.len();
		// Media is timed: a scale-less track's unscaled keys carry no time to present at.
		let unscaled = || Failure::Decode(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into());
		for mut frame in frames {
			if let Some(bound) = format.end(&frame) {
				if let Content::Media { untimed_tail } = &mut self.content {
					*untimed_tail = false;
				}
				let end = time(bound).ok_or_else(unscaled)?;
				self.note_end(end);
				self.markers.push_back((self.index, bound));
				self.charge(MARKER_COST);
				continue;
			}
			let at = time(frame.timestamp).ok_or_else(unscaled)?;
			let duration = frame
				.duration
				.map(|duration| time(duration).ok_or_else(unscaled))
				.transpose()?;

			// Every buffered timestamp has a time, so any two of them compare.
			self.min_timestamp = Some(match self.min_timestamp {
				Some(existing) if existing <= frame.timestamp => existing,
				_ => frame.timestamp,
			});

			self.presentation.observe(format, &frame);

			// Furthest presentation point, in wall-clock terms so timestamp and
			// duration can be at different scales without extra conversions. A frame
			// with no duration contributes only its timestamp.
			self.note_end(at);
			if let Some(duration) = duration {
				self.note_end(at + duration);
			}

			// First frame of a group is always a keyframe by protocol invariant; trust
			// the container's flag otherwise so CMAF mid-group keyframes survive.
			frame.keyframe = frame.keyframe || self.index == 0;
			self.index += 1;
			self.content = Content::Media {
				untimed_tail: format.kind() == super::Kind::Video
					&& frame.duration.is_none()
					&& self.presentation.highest == Some(frame.timestamp),
			};

			let cost = frame_cost(&frame);
			views += frame.payload.len();
			self.charge(cost);
			self.buffered.push_back((frame, arrived, cost));
		}
		// Views that leave out more than they keep are copied out, freeing the wire payload, so
		// whoever holds a frame after the reader retains at most twice its payload.
		let rest = size.saturating_sub(views);
		if rest > views {
			for (frame, ..) in self.buffered.range_mut(first..) {
				frame.payload = bytes::Bytes::copy_from_slice(&frame.payload);
			}
		} else if self.buffered.len() > first
			&& rest > 0
			&& let Some((_, _, cost)) = self.buffered.back_mut()
		{
			*cost += rest;
			self.charge(rest);
		}

		Poll::Ready(Ok(true))
	}

	// Buffer one more frame ahead of the cursor. Nothing here hands an error to a caller, so a
	// decode error is kept for the reader rather than dropped with the frame it consumed; a
	// transport abort is left for the cursor to find.
	//
	// Returns false once this group can buffer nothing more. When `capped`, pends without registering
	// the waiter while the max buffer is full: only the reader taking frames frees it.
	fn look_once(&mut self, waiter: &kio::Waiter, format: &F, capped: bool) -> Poll<bool> {
		if self.fault.is_some() {
			return Poll::Ready(false);
		}
		if capped && self.memory.full() {
			return Poll::Pending;
		}
		match ready!(self.buffer_once(waiter, format)) {
			Ok(more) => Poll::Ready(more),
			Err(Failure::Decode(err)) => {
				self.fault = Some(err);
				Poll::Ready(false)
			}
			Err(Failure::Lost(_)) => Poll::Ready(false),
		}
	}

	/// Buffer all of this group: ready with whether nothing of it was lost, a payload that failed
	/// to decode included, since the reader reports that. Pends without registering the waiter
	/// while the max buffer is full.
	fn poll_whole(&mut self, waiter: &kio::Waiter, format: &F) -> Poll<bool> {
		// Before the cap, which the group's last frame may fill.
		while !self.whole(waiter) {
			if !ready!(self.look_once(waiter, format, !self.buffered.is_empty())) {
				break;
			}
		}
		Poll::Ready(self.fault.is_some() || !self.poll_aborted(waiter))
	}

	/// Whether this group finished and all of it was read.
	fn whole(&mut self, waiter: &kio::Waiter) -> bool {
		// Finished answers for the producer, and the count for what this reader has yet to read of it.
		matches!(self.group.poll_finished(waiter), Poll::Ready(Ok(_)))
			&& self.group.index() >= self.group.frame_count() as u64
	}

	/// Where this group's media ends, once all of it was read.
	fn whole_end(&mut self, waiter: &kio::Waiter) -> Option<std::time::Duration> {
		self.whole(waiter)
			.then(|| self.max_end.max(self.presentation.end(&self.group).and_then(time)))
			.flatten()
	}

	fn look_all(&mut self, waiter: &kio::Waiter, format: &F) -> Poll<()> {
		while ready!(self.look_once(waiter, format, true)) {}
		Poll::Ready(())
	}

	/// Poll for the maximum timestamp in this group, or `None` if it ended without one.
	fn poll_max_timestamp(&mut self, waiter: &kio::Waiter, format: &F) -> Poll<Option<Timestamp>> {
		// Keep reading more frames just to advance the max timestamp.
		let looked = self.look_all(waiter, format);

		if let Some(max) = self.presentation.highest {
			return Poll::Ready(Some(max));
		}
		// Frames left unread behind a full max buffer may still carry one.
		ready!(looked);
		self.poll_ended(waiter)
	}

	/// Poll for the minimum timestamp in this group, or `None` if it ended without one. A `lead` group
	/// buffers past a full max buffer only while it holds nothing, endpoint markers included.
	fn poll_min_timestamp(&mut self, waiter: &kio::Waiter, format: &F, lead: bool) -> Poll<Option<Timestamp>> {
		// A wire frame can decode to no media frames, so keep going until one is buffered.
		let mut looked = Poll::Ready(());
		while self.buffered.is_empty() {
			let capped = !lead || !self.markers.is_empty();
			match self.look_once(waiter, format, capped) {
				Poll::Ready(true) => continue,
				Poll::Ready(false) => break,
				Poll::Pending => {
					looked = Poll::Pending;
					break;
				}
			}
		}

		if let Some(min) = self.min_timestamp {
			return Poll::Ready(Some(min));
		}
		// Frames left unread behind a full max buffer may still carry one.
		ready!(looked);
		self.poll_ended(waiter)
	}

	// Ready with no timestamp once the group can no longer produce one: it ended or failed to decode.
	fn poll_ended(&mut self, waiter: &kio::Waiter) -> Poll<Option<Timestamp>> {
		if self.fault.is_some() || self.group.poll_finished(waiter).is_ready() {
			return Poll::Ready(None);
		}
		Poll::Pending
	}

	/// True if the transport can no longer deliver the frame this group is stopped on:
	/// the stream was reset (evicted, `Old`, cancelled, oversized, ...).
	fn poll_aborted(&mut self, waiter: &kio::Waiter) -> bool {
		matches!(self.group.poll_finished(waiter), Poll::Ready(Err(_)))
	}

	/// True if this group holds nothing to deliver and never will: aborted with nothing
	/// buffered, no endpoint decoded, and no fault to report.
	fn reapable(&mut self, waiter: &kio::Waiter) -> bool {
		self.buffered.is_empty() && self.markers.is_empty() && self.fault.is_none() && self.poll_aborted(waiter)
	}

	fn note_end(&mut self, end: std::time::Duration) {
		self.max_end = Some(self.max_end.map_or(end, |existing| existing.max(end)));
	}

	fn marker(&self) -> bool {
		matches!(self.content, Content::Marker | Content::Bare { .. })
	}

	/// The group has carried no wire frame.
	fn is_empty(&self) -> bool {
		matches!(self.content, Content::Empty)
	}

	fn charge(&mut self, bytes: usize) {
		self.charged += bytes;
		self.memory.charge(bytes);
	}

	fn refund(&mut self, bytes: usize) {
		self.charged -= bytes;
		self.memory.refund(bytes);
	}
}

impl<F: Container> Drop for GroupBuffer<F> {
	fn drop(&mut self) {
		self.memory.refund(self.charged);
	}
}

/// What a buffered endpoint marker holds against the max buffer.
const MARKER_COST: usize = std::mem::size_of::<(usize, Timestamp)>();

/// What a buffered frame holds against the max buffer: its payload and its own entry.
pub(crate) fn frame_cost(frame: &Frame) -> usize {
	std::mem::size_of::<(Frame, Instant, usize)>() + frame.payload.len()
}

impl<F: Container> std::ops::Deref for GroupBuffer<F> {
	type Target = moq_net::group::Consumer;

	fn deref(&self) -> &Self::Target {
		&self.group
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod test;
