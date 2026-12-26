//! One playout clock shared by a broadcast's tracks.
//!
//! Each [`Track`] folds its arrivals into the clock with [`Track::received`],
//! and [`Producer::due`] says when media is due. The clock's reference is the earliest
//! arrival any live track has seen, measured against its timestamp, so it sits
//! on the wall clock and follows the live edge, moving later only after a lasting
//! step in path delay (see `doc/concept/audio-jitter/SPEC.md`). Every track presents against
//! it, which holds them together in the steady state. A stalled track does
//! not block the others. If even its fastest frames arrive later for two full
//! windows (one at startup or after reset), the clock counts the difference
//! as pipeline delay, even under congestion. This can raise the shared delay
//! up to [`crate::container::DELAY_MAX`]. A faster frame lowers the estimate
//! immediately. Audio converges on the clock by stretching toward its
//! [`due`](Producer::due) time rather than owning it.
//!
//! Playback trails the reference by the largest target a live track holds
//! ([`Track::set_delay`]), or by the delay passed to [`Producer::new`] while
//! none holds one, then applies [`Producer::with_bounds`] with its maximum taking
//! precedence. Give a [`Consumer`] to a presenter: [`Consumer::present_video`]
//! selects the newest due picture without waiting, so a canvas can repeat its
//! previous picture. A presenter that sleeps until its next picture is due
//! reads the [`VideoSchedule`] it sleeps on and wakes when
//! [`Consumer::poll_video_changed`] reports that it moved.
//!
//! Timestamps keep moving forward across a declared end, so the clock has no
//! notion of one: media after it lands on the same schedule. A track whose
//! timeline breaks, such as at lost media or a later group after a declared end,
//! calls [`Track::reset`] so its arrivals stop holding the clock until the next
//! one, as `@moq/watch`'s `Sync` does. Each [`Track`] holds its own place on the clock,
//! so two tracks of one [`Kind`], such as two audio renditions, never displace each other.

use kio::clock::Instant;
use std::time::Duration;

use moq_net::Timestamp;
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
	task::Poll,
};

use crate::container::Kind;

/// The playout delay split into network buffering and presentation latency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delay {
	/// Buffer needed for network jitter and late arrivals.
	pub network: Duration,
	/// Catalog, decoder, and output latency added to the network buffer.
	pub extra: Duration,
}

/// Which [`Track`] a [`Part`] belongs to, unique for its clock's life.
type Id = u64;

/// How long a track's arrivals must all trail its anchor before the anchor
/// follows them later: the estimator's window, so the clock and the target
/// measure lateness against the same fastest frame.
const FOLLOW: Duration = Duration::from_secs(2);

struct Clock {
	state: Mutex<State>,
	changed: kio::Shared<()>,
}

impl Clock {
	fn new(delay: Duration, min: Option<Duration>, max: Option<Duration>) -> Self {
		Self {
			state: Mutex::new(State::new(delay, min, max)),
			changed: Default::default(),
		}
	}

	fn wake(&self) {
		*self.changed.lock() = ();
	}
}

impl Part {
	/// Fold `arrival` into the open window, and once it closes move the anchor
	/// later to the window's earliest arrival if every arrival in it trailed the
	/// anchor by more than `half`, as after a lasting increase in path delay.
	fn follow(&mut self, arrival: Anchor, half: Duration) {
		let Some(mut window) = self.window else {
			self.window = Some(Window {
				start: arrival.at,
				least: arrival,
				last: None,
			});
			return;
		};
		if arrival.earlier(&window.least) {
			window.least = arrival;
		}
		// The arrival that closes a window counts in it and opens the next.
		if arrival.at.saturating_duration_since(window.start) < FOLLOW {
			if self.minimum.is_some_and(|minimum| arrival.earlier(&minimum)) {
				self.minimum = Some(arrival);
			}
			self.window = Some(window);
			return;
		}
		self.window = Some(Window {
			start: arrival.at,
			least: arrival,
			last: Some(window.least),
		});
		// After bootstrap, require two full windows for a rise but follow faster arrivals immediately.
		self.minimum = Some(match window.last {
			Some(last) if last.earlier(&window.least) => last,
			_ => window.least,
		});
		let Some(anchor) = self.anchor else { return };
		let Some(at) = anchor.at.checked_add(half) else { return };
		let bound = Anchor { at, ..anchor };
		if bound.earlier(&window.least) {
			self.anchor = Some(window.least);
		}
	}
}

/// A schedule pinning media time to the wall clock: `media` arrived at `at`.
#[derive(Clone, Copy, Debug)]
struct Anchor {
	at: Instant,
	media: Duration,
}

impl Anchor {
	/// Whether this schedule runs ahead of `other`, so its media lands earlier.
	fn earlier(&self, other: &Self) -> bool {
		match other.media.checked_sub(self.media) {
			Some(ahead) => self.at.checked_add(ahead).is_some_and(|at| at < other.at),
			None => other
				.at
				.checked_add(self.media - other.media)
				.is_none_or(|at| self.at < at),
		}
	}
}

/// Whether two optional schedules differ.
fn moved(before: Option<Anchor>, after: Option<Anchor>) -> bool {
	match (before, after) {
		(Some(before), Some(after)) => before.earlier(&after) || after.earlier(&before),
		(before, after) => before.is_some() != after.is_some(),
	}
}

/// As in @moq/watch, a larger gap would leave video ahead for too long.
const MAX_EASE: Duration = Duration::from_millis(500);

/// Video slowing to 90% speed since `at`, from the schedule it ran on then.
///
/// That schedule keeps its own reference, so the clock handing its reference to another track
/// leaves the picture where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rise {
	at: Instant,
	from: Schedule,
	cold: bool,
}

impl Rise {
	/// The schedule the picture reaches by `now`.
	fn reached(self, now: Instant) -> Schedule {
		Schedule {
			delay: self.from.delay.saturating_add(now.duration_since(self.at) / 10),
			..self.from
		}
	}
}

/// Picture deadlines while video slows to 90% speed onto a higher target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoSchedule {
	target: Schedule,
	rise: Option<Rise>,
}

impl VideoSchedule {
	/// How far the picture trails `reference` at `now`. An earlier reference can pay for the
	/// entire rise in inferred pipeline delay.
	fn depth(&self, reference: Anchor, now: Instant) -> Duration {
		let target = self.target.behind(reference);
		self.rise
			.map_or(target, |rise| rise.reached(now).behind(reference).min(target))
	}

	/// When this picture is due, or `None` before the first anchor or for an unscaled timestamp.
	pub fn due(&self, timestamp: Timestamp) -> Option<Instant> {
		let target = self.target.due(timestamp)?;
		let Some(rise) = self.rise else { return Some(target) };
		let steady = rise.from.due(timestamp)?;
		// Nine ticks of media take ten ticks of wall time until the two lines meet.
		Some(target.min(steady.saturating_add(steady.duration_since(rise.at) / 9)))
	}

	fn present(&self, timestamps: impl IntoIterator<Item = Timestamp>, now: Instant) -> Option<usize> {
		timestamps
			.into_iter()
			.take_while(|timestamp| self.due(*timestamp).is_none_or(|at| at <= now))
			.count()
			.checked_sub(1)
	}
}

/// One track's hold on the clock.
#[derive(Clone, Copy, Default)]
struct Part {
	/// The earliest arrival on this track's current timeline, or the earliest
	/// of the last window once a whole window trailed it.
	anchor: Option<Anchor>,
	/// The delay this track asks playback to hold.
	delay: Option<Delay>,
	/// Device latency included in the estimated delay.
	output: Duration,
	/// The stretch bound of audio handed to the speaker, zero for unaltered audio, and when it runs dry.
	sounding: Option<(Duration, Instant)>,
	/// The window of arrivals that decides whether the anchor follows a lasting step later.
	window: Option<Window>,
	/// Keep the completed minimum as a schedule so a reference handoff rebases it.
	minimum: Option<Anchor>,
}

/// A window of one track's arrivals: when it opened and the earliest schedule among them.
#[derive(Clone, Copy)]
struct Window {
	start: Instant,
	least: Anchor,
	/// The preceding completed window’s minimum.
	last: Option<Anchor>,
}

/// The playout clock every track of one broadcast presents against.
///
/// Each track keeps the earliest arrival on its own timeline, and the reference
/// is the earliest of those. That is what pulls playback toward live: a frame
/// arriving beyond the lookahead advances it, while a late
/// frame only reports that it is late. A lasting step later in the path's
/// delay moves a track's anchor later once a whole window of its arrivals
/// trailed it by more than half the network delay. A track that resets or goes away
/// gives up its arrivals, so the reference falls back to the earliest track left.
struct State {
	/// How far behind the reference playback runs while no track holds a target.
	delay: Duration,
	/// Optional lower bound for the shared delay.
	min: Option<Duration>,
	/// Optional upper bound for the shared delay and network estimate.
	max: Option<Duration>,
	/// Each live track's hold, by its [`Id`].
	parts: HashMap<Id, Part>,
	/// The [`Id`] the next track takes.
	next: Id,
	/// The schedule the last track to go left behind, which what it already
	/// queued still presents against until any track anchors again.
	left: Option<Anchor>,
	rise: Option<Rise>,
}

impl State {
	fn new(delay: Duration, min: Option<Duration>, max: Option<Duration>) -> Self {
		Self {
			delay,
			min,
			max,
			parts: HashMap::new(),
			next: 0,
			left: None,
			rise: None,
		}
	}

	/// The earliest schedule any track holds.
	fn reference(&self) -> Option<Anchor> {
		self.parts
			.values()
			.filter_map(|part| part.anchor)
			.reduce(|earliest, anchor| if anchor.earlier(&earliest) { anchor } else { earliest })
			.or(self.left)
	}

	/// How far behind the reference playback runs.
	fn delay(&self) -> Duration {
		let reference = self.reference();
		let delay = self
			.parts
			.values()
			.filter_map(|part| {
				let delay = part.delay?;
				let offset = match (reference, part.anchor, part.minimum) {
					(Some(reference), Some(anchor), Some(least)) if reference.earlier(&anchor) => {
						// Subtract only after combining wall and media time. The later
						// schedule's fastest frame may have arrived first.
						least
							.at
							.duration_since(Instant::ZERO)
							.saturating_add(reference.media)
							.saturating_sub(reference.at.duration_since(Instant::ZERO).saturating_add(least.media))
					}
					_ => Duration::ZERO,
				};
				let explicit = delay.network.saturating_add(delay.extra);
				let inferred = delay.network.saturating_add(offset).min(crate::container::DELAY_MAX);
				Some(explicit.max(inferred))
			})
			.max()
			.unwrap_or(self.delay);
		let delay = self.min.map_or(delay, |min| delay.max(min));
		self.max.map_or(delay, |max| delay.min(max))
	}

	fn network(&self) -> Duration {
		let network = self
			.parts
			.values()
			.filter_map(|part| part.delay.map(|delay| delay.network))
			.max()
			.unwrap_or(self.delay);
		self.max.map_or(network, |max| network.min(max))
	}

	/// Hold a place for a new track, returning its [`Id`].
	fn join(&mut self) -> Id {
		let id = self.next;
		self.next += 1;
		self.parts.insert(id, Part::default());
		id
	}

	/// Fold an arrival into track `id`'s timeline, reporting whether that moved the schedule.
	fn received(&mut self, id: Id, timestamp: Timestamp, now: Instant, lookahead: Duration) -> bool {
		// An unscaled key has no media time to anchor on.
		let Ok(media) = Duration::try_from(timestamp) else {
			return false;
		};
		let arrival = Anchor { at: now, media };
		let before = self.schedule();
		let half = self.network() / 2;
		let part = self.parts.entry(id).or_default();
		// The first arrival sets the pace. Advance only by the excess over the
		// window so crossing its edge never discards the whole buffer.
		let limit = Anchor {
			at: now.saturating_add(lookahead),
			media,
		};
		part.anchor = Some(match part.anchor {
			Some(anchor) if !limit.earlier(&anchor) => anchor,
			Some(_) => limit,
			// A joining track cannot pull the other tracks forward within the window.
			None => match before.reference.filter(|_| self.left.is_none() && !lookahead.is_zero()) {
				Some(anchor) if limit.earlier(&anchor) => limit,
				Some(anchor) if arrival.earlier(&anchor) => anchor,
				_ => arrival,
			},
		});
		part.follow(arrival, half);
		self.left = None;
		let after = self.schedule();
		self.retarget(before, after, now, Duration::ZERO);
		before != after
	}

	/// End track `id`'s timeline, reporting whether that moved the schedule.
	fn reset(&mut self, id: Id) -> bool {
		let before = self.video();
		let part = self.parts.entry(id).or_default();
		*part = Part {
			delay: part.delay,
			output: part.output,
			..Part::default()
		};
		self.settle();
		before != self.video()
	}

	/// Release track `id` as it goes.
	fn release(&mut self, id: Id) {
		let part = self.parts.remove(&id).unwrap_or_default();
		if self.parts.values().all(|part| part.anchor.is_none()) {
			self.left = part.anchor.or(self.left);
		}
		self.settle();
	}

	/// The most video may ease at once.
	fn allowance(&self, cold: bool) -> Duration {
		let bounds = self.parts.values().filter_map(|part| part.sounding);
		match bounds.map(|(stretch, _)| stretch).min() {
			Some(stretch) if !cold => stretch.min(MAX_EASE),
			_ => MAX_EASE,
		}
	}

	/// End a rise once the target moved back to where it began, or so far past that it belongs to
	/// another timeline.
	fn settle(&mut self) {
		let target = self.schedule();
		self.rise = self.rise.filter(|rise| {
			let Some(began) = rise.from.reference.filter(|_| target.reference.is_some()) else {
				return false;
			};
			let gap = target.behind(began).saturating_sub(rise.from.delay);
			!gap.is_zero() && gap <= self.allowance(rise.cold)
		});
	}

	fn set_delay(&mut self, id: Id, delay: Delay, estimate: Option<(Duration, Instant)>) -> bool {
		let before = self.schedule();
		// Overlapping renditions share one output device.
		let output = |state: &State| state.parts.values().map(|part| part.output).max().unwrap_or_default();
		let previous = output(self);
		let part = self.parts.entry(id).or_default();
		part.delay = Some(delay);
		part.output = estimate.map_or(Duration::ZERO, |(output, _)| output);
		let after = self.schedule();
		if let Some((_, now)) = estimate {
			self.retarget(before, after, now, output(self).saturating_sub(previous));
		} else if self.rise.take().is_some() {
			return true;
		}
		before != after
	}

	fn retarget(&mut self, before: Schedule, after: Schedule, now: Instant, step: Duration) {
		if before.delay == after.delay {
			self.settle();
			return;
		}
		let previous = VideoSchedule {
			target: before,
			rise: self.rise.take(),
		};
		if before.reference.is_none() {
			return;
		}
		let Some(reference) = after.reference else { return };
		let mut delay = previous.depth(reference, now);
		if delay.is_zero() {
			return;
		}
		// Audio that ran dry has nothing left to stretch, so video eases as if none had joined.
		for part in self.parts.values_mut() {
			part.sounding = part.sounding.filter(|(_, until)| now < *until);
		}
		// The opening packets can refine a cold join after the first write.
		// Keep its allowance until video catches up, even with stretch off.
		let cold = self.parts.values().all(|part| part.sounding.is_none())
			|| previous
				.rise
				.is_some_and(|rise| rise.cold && delay < before.behind(reference));
		// Established audio renders further ahead on a slower device. Only
		// the remaining network or catalog rise can be stretched.
		if !cold {
			delay = delay.saturating_add(step);
		}
		let gap = after.delay.saturating_sub(delay);
		if !gap.is_zero() && gap <= self.allowance(cold) {
			let from = Schedule {
				reference: Some(reference),
				delay,
			};
			self.rise = Some(Rise { at: now, from, cold });
		}
	}

	fn video(&self) -> VideoSchedule {
		VideoSchedule {
			target: self.schedule(),
			rise: self.rise,
		}
	}

	/// The media position the clock will reach at `at`.
	fn position(&self, at: Instant) -> Option<Duration> {
		let reference = self.reference()?;
		Some(
			reference
				.media
				.saturating_add(at.duration_since(Instant::ZERO))
				.saturating_sub(reference.at.duration_since(Instant::ZERO))
				.saturating_sub(self.delay()),
		)
	}

	/// When `timestamp` should be presented, or `None` before any frame has
	/// anchored the clock. `None` means as soon as possible: there is nothing
	/// left to wait for, as for an unscaled timestamp, which has no media time.
	fn due(&self, timestamp: Timestamp) -> Option<Instant> {
		self.schedule().due(timestamp)
	}

	/// The reference and delay every due time derives from.
	fn schedule(&self) -> Schedule {
		Schedule {
			reference: self.reference(),
			delay: self.delay(),
		}
	}
}

/// The playout schedule at one moment: where the reference sits and how far
/// playback trails it.
///
/// Two schedules are equal when they place every timestamp at the same
/// instant, so a reference re-pinned onto the same line compares equal.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
	reference: Option<Anchor>,
	delay: Duration,
}

impl Schedule {
	/// How far behind the reference playback runs.
	pub fn delay(&self) -> Duration {
		self.delay
	}

	/// How far behind another `reference` this schedule runs, zero when it runs ahead of it.
	fn behind(&self, reference: Anchor) -> Duration {
		let Some(own) = self.reference else {
			return Duration::ZERO;
		};
		self.delay
			.saturating_add(own.at.duration_since(Instant::ZERO))
			.saturating_add(reference.media)
			.saturating_sub(reference.at.duration_since(Instant::ZERO))
			.saturating_sub(own.media)
	}

	/// When `timestamp` is due on this schedule, or `None` before the first anchor or for an
	/// unscaled timestamp, which has no media time.
	pub fn due(&self, timestamp: Timestamp) -> Option<Instant> {
		let reference = self.reference?;
		let media = Duration::try_from(timestamp).ok()?;
		// The arrival may predate the clock origin while the delayed deadline is representable.
		let elapsed = reference
			.at
			.duration_since(Instant::ZERO)
			.saturating_add(media)
			.saturating_add(self.delay)
			.saturating_sub(reference.media);
		Some(Instant::ZERO.saturating_add(elapsed))
	}
}

impl PartialEq for Schedule {
	fn eq(&self, other: &Self) -> bool {
		self.delay == other.delay && !moved(self.reference, other.reference)
	}
}

/// One track's hold on the shared clock: its arrivals and target.
///
/// Dropping it releases its arrivals and target.
pub struct Track {
	lookahead: Duration,
	clock: Arc<Clock>,
	id: Id,
}

impl Track {
	/// Fold a frame that arrived at `now` into the clock, reporting whether that
	/// moved the schedule.
	///
	/// A frame arriving beyond the configured lookahead pulls playback toward
	/// live; a late one leaves it alone. A move changes queued deadlines in either
	/// direction, so a presenter has to recompute the deadline it is asleep on.
	/// An [unscaled](Timestamp::unscaled) timestamp has no media time, so it
	/// moves nothing.
	pub fn received(&self, timestamp: Timestamp, now: Instant) -> bool {
		let moved = self
			.clock
			.state
			.lock()
			.unwrap()
			.received(self.id, timestamp, now, self.lookahead);
		if moved {
			self.clock.wake();
		}
		moved
	}

	/// End this track's timeline at a discontinuity, such as lost media, a rewind,
	/// or a later group after a declared end: its arrivals stop holding the clock
	/// until the next one.
	pub fn reset(&self) {
		if self.clock.state.lock().unwrap().reset(self.id) {
			self.clock.wake();
		}
	}

	/// Ask playback to trail the reference by at least `delay`, reporting
	/// whether that moved the schedule. Playback holds the largest target any
	/// live track asks for before applying the producer bounds. An observed
	/// inter-track offset can raise that target up to [`crate::container::DELAY_MAX`].
	/// Hold a fixed target on a separate track without arrivals.
	pub fn set_delay(&self, delay: Delay) -> bool {
		self.update_delay(delay, None)
	}

	/// Set an automatic target, easing video onto bounded rises. `output` is the
	/// device latency already counted in `delay.extra`. Returns whether the target moved.
	pub fn set_estimated_delay(&self, delay: Delay, output: Duration, now: Instant) -> bool {
		self.update_delay(delay, Some((output, now)))
	}

	/// Report that the audio handed to the speaker sounds until `until` unless more follows, and that
	/// it can stretch by up to `stretch`, zero when it plays unaltered.
	pub fn set_sounding(&self, stretch: Duration, until: Instant) {
		self.sound(Some((stretch, until)));
	}

	/// Report that this track's audio is cold or declared silent, as before the first
	/// [`set_sounding`](Self::set_sounding).
	pub fn set_silent(&self) {
		self.sound(None);
	}

	fn sound(&self, sounding: Option<(Duration, Instant)>) {
		let mut state = self.clock.state.lock().unwrap();
		state.parts.entry(self.id).or_default().sounding = sounding;
	}

	fn update_delay(&self, delay: Delay, estimate: Option<(Duration, Instant)>) -> bool {
		let moved = self.clock.state.lock().unwrap().set_delay(self.id, delay, estimate);
		if moved {
			self.clock.wake();
		}
		moved
	}

	/// Ask playback to trail the reference by `target` with no presentation latency.
	#[deprecated(note = "use set_delay(Delay { network, extra })")]
	pub fn set_target(&self, target: Duration) -> bool {
		self.set_delay(Delay {
			network: target,
			extra: Duration::ZERO,
		})
	}

	/// Wait until playback trails the reference by something other than `seen`, returning the new delay.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_delay_changed(&self, waiter: &kio::Waiter, seen: Duration) -> Poll<Duration> {
		let mut delay = seen;
		let _ = std::task::ready!(self.clock.changed.poll(waiter, |_| {
			delay = self.clock.state.lock().unwrap().delay();
			if delay == seen { Poll::Pending } else { Poll::Ready(()) }
		}));
		Poll::Ready(delay)
	}
}

impl Drop for Track {
	fn drop(&mut self) {
		self.clock.state.lock().unwrap().release(self.id);
		self.clock.wake();
	}
}

/// Owns one broadcast's playout clock and hands out its tracks.
///
/// Clones capture this broadcast's clock; resetting a handle never changes the
/// clock its previous clones or tracks update.
#[derive(Clone)]
pub struct Producer {
	lookahead: Duration,
	clock: Arc<Clock>,
	current: Arc<Mutex<Arc<Clock>>>,
}

/// Reads the current playout schedule without moving it.
///
/// Keeps the final schedule readable after its tracks drop, and follows the
/// replacement clock when a producer resets for another broadcast.
#[derive(Clone)]
pub struct Consumer {
	current: Arc<Mutex<Arc<Clock>>>,
}

impl Producer {
	/// Create a broadcast clock that trails the reference by `delay` while no track holds a target.
	pub fn new(delay: Duration) -> Self {
		let clock = Arc::new(Clock::new(delay, None, None));
		Self {
			lookahead: Duration::ZERO,
			clock: clock.clone(),
			current: Arc::new(Mutex::new(clock)),
		}
	}

	/// Allow frames to arrive this far early before advancing the shared clock.
	/// Applies to tracks created through this handle and survives resets.
	#[must_use]
	pub fn with_lookahead(mut self, lookahead: Duration) -> Self {
		self.lookahead = lookahead;
		self
	}

	/// Clamp the shared playout delay to optional bounds. The maximum wins when
	/// the bounds conflict and also overrides a track's larger target.
	#[must_use]
	pub fn with_bounds(self, min: Option<Duration>, max: Option<Duration>) -> Self {
		{
			let mut state = self.clock.state.lock().unwrap();
			let before = state.delay();
			state.min = min;
			state.max = max;
			let after = state.delay();
			if before != after {
				drop(state);
				self.clock.wake();
			}
		}
		self
	}

	/// How far tracks may arrive early. Defaults to zero for live playback.
	pub fn lookahead(&self) -> Duration {
		self.lookahead
	}

	/// The optional maximum shared delay, if configured with [`Self::with_bounds`].
	pub fn max_bound(&self) -> Option<Duration> {
		self.clock.state.lock().unwrap().max
	}

	/// Replace this producer with a new broadcast clock and switch readers to it.
	///
	/// Previous clones and tracks retain their old broadcast's clock.
	#[must_use = "use the returned producer for the replacement broadcast"]
	pub fn reset(self, delay: Duration) -> Self {
		let (min, max) = {
			let state = self.clock.state.lock().unwrap();
			(state.min, state.max)
		};
		let clock = Arc::new(Clock::new(delay, min, max));
		// Wake the clock readers followed, which is not this handle's own when a
		// stale clone resets, and only after the swap so they find the new one.
		let replaced = std::mem::replace(&mut *self.current.lock().unwrap(), clock.clone());
		replaced.wake();
		Self {
			clock,
			lookahead: self.lookahead,
			current: self.current,
		}
	}

	/// Return a reader that follows this handle's broadcast replacements.
	pub fn consume(&self) -> Consumer {
		Consumer {
			current: self.current.clone(),
		}
	}

	/// Return a track bound to this broadcast's clock.
	///
	/// Every track holds its own place whatever its `kind`, which has no effect, so a second track of one kind
	/// joins the clock beside the first rather than replacing it.
	pub fn track(&self, kind: Kind) -> Track {
		let _ = kind;
		let id = self.clock.state.lock().unwrap().join();
		Track {
			lookahead: self.lookahead,
			clock: self.clock.clone(),
			id,
		}
	}

	/// When `timestamp` should be presented, or `None` before any frame has
	/// anchored the clock. `None` means as soon as possible: there is nothing
	/// left to wait for.
	pub fn due(&self, timestamp: Timestamp) -> Option<Instant> {
		self.clock.state.lock().unwrap().due(timestamp)
	}
}

impl Consumer {
	/// How far behind the reference playback runs.
	pub fn delay(&self) -> Duration {
		self.current.lock().unwrap().state.lock().unwrap().delay()
	}

	/// When this timestamp is due, or `None` before the first anchor.
	pub fn due(&self, timestamp: Timestamp) -> Option<Instant> {
		self.current.lock().unwrap().state.lock().unwrap().due(timestamp)
	}

	/// The media time the clock presents at `at`, or `None` before the first anchor.
	pub fn position(&self, at: Instant) -> Option<Duration> {
		self.current.lock().unwrap().state.lock().unwrap().position(at)
	}

	/// The current schedule, to read due times from or to pass to
	/// [`poll_changed`](Self::poll_changed).
	pub fn schedule(&self) -> Schedule {
		self.current.lock().unwrap().state.lock().unwrap().schedule()
	}

	/// Wait until the schedule differs from `seen`, returning the new one.
	///
	/// Resolves once any due time moved: a track re-pinned the reference, the
	/// delay changed, the last anchor went away, or the producer reset onto a
	/// clock that schedules differently. A change made before the call, even
	/// while no wait was pending, resolves it at once; changes that cancel out
	/// before the call do not.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_changed(&self, waiter: &kio::Waiter, seen: Schedule) -> Poll<Schedule> {
		self.poll_schedule(waiter, seen, State::schedule)
	}

	/// Snapshot the current picture deadlines, including any rise in progress.
	pub fn video(&self) -> VideoSchedule {
		self.current.lock().unwrap().state.lock().unwrap().video()
	}

	/// Select the newest picture due on the video schedule, in timestamp order.
	pub fn present_video(&self, timestamps: impl IntoIterator<Item = Timestamp>, now: Instant) -> Option<usize> {
		self.video().present(timestamps, now)
	}

	/// Wait for a change to picture deadlines, including cancellation of a rise.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_video_changed(&self, waiter: &kio::Waiter, seen: VideoSchedule) -> Poll<VideoSchedule> {
		self.poll_schedule(waiter, seen, State::video)
	}

	fn poll_schedule<T: PartialEq>(&self, waiter: &kio::Waiter, seen: T, read: fn(&State) -> T) -> Poll<T> {
		loop {
			let clock = self.current.lock().unwrap().clone();
			let mut changed = None;
			// A reset swaps readers before waking the old clock, so checking the
			// swap under the old clock's signal never misses one.
			let _ = std::task::ready!(clock.changed.poll(waiter, |_| {
				if !Arc::ptr_eq(&self.current.lock().unwrap(), &clock) {
					return Poll::Ready(());
				}
				let schedule = read(&clock.state.lock().unwrap());
				if schedule == seen {
					return Poll::Pending;
				}
				changed = Some(schedule);
				Poll::Ready(())
			}));
			if let Some(schedule) = changed {
				return Poll::Ready(schedule);
			}
		}
	}

	/// The newest picture due on the target schedule, or `None` to repeat the previous one.
	/// For automatic playback use [`Self::present_video`] to ease rises.
	///
	/// Pass queued timestamps in ascending order and discard entries through the
	/// returned index after showing that picture. This stores no frames and leaves
	/// their retention and backpressure to the caller. Query again after every
	/// schedule move, which [`poll_changed`](Self::poll_changed) reports; a cached
	/// deadline can become stale.
	pub fn present(&self, timestamps: impl IntoIterator<Item = Timestamp>, now: Instant) -> Option<usize> {
		VideoSchedule {
			target: self.schedule(),
			rise: None,
		}
		.present(timestamps, now)
	}
}

#[cfg(test)]
mod test;
