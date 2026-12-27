//! The bench `decode_clock` compiles this file on its own, so it names nothing else in the crate.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Poll, ready};
use std::time::Duration;

use kio::clock::{Instant, Sleep};

/// The largest supported reorder span in 90 kHz ticks.
pub(crate) const MAX_REORDER: u64 = 2 * 90_000;

/// [`MAX_REORDER`] as a duration: the longest any decode clock holds a frame.
pub(crate) const MAX_REORDER_SPAN: Duration = Duration::from_nanos(MAX_REORDER * 1_000_000_000 / 90_000);

/// The most frames any supported codec reorders: H.264's and H.265's 16-picture DPB.
const MAX_REORDER_FRAMES: usize = 16;

/// The most pictures any H.264 or H.265 level allows in a second: 960, for H.265 High tier at
/// level 7 and up (Rec. ITU-T H.265 (07/2024) Table A.13, `fR` in A.4.2). H.264 allows at most
/// 344, the fields of 172 frames (Rec. ITU-T H.264 (08/2024) Table A-6, `fR` in A.3.1).
const MAX_PICTURE_RATE: u64 = 960;

/// The most frames a decode clock holds once drained: the pictures a conforming stream presents
/// within the longest reorder span.
pub(crate) const MAX_HELD_FRAMES: usize = (MAX_REORDER / 90_000 * MAX_PICTURE_RATE) as usize;

/// How long a [`DecodeClock`] holds a frame before its slot is settled, and how early it decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
	/// Until the highest PTS read is `lookahead` ticks past the slot (the sequence header's depth
	/// at its picture period), each frame decoding at least `floor` ticks before its slot.
	Ticks { floor: u64, lookahead: u64 },
	/// Until more than this many frames held follow the slot in presentation order, for a stream
	/// that declares no timing: one reordering no more pictures than that presents no frame still
	/// to come before it. Each frame decodes at least that many of the least step between slots
	/// before its own, so at a fixed picture rate no frame decodes after it is presented.
	Pictures(u32),
}

impl Bound {
	/// Time a live frame this bound's clock releases from the read that settled it (`latest`): it
	/// arrives no earlier. A count of pictures holds every frame until later ones are read, so its
	/// frame counts as read then too: the jitter clock sets the video's lead by that hold rather
	/// than by when the frame was read, and doesn't judge a frame held past its delay as late.
	pub(crate) fn release(self, arrived: &mut Instant, read: &mut Instant, latest: Instant) {
		*arrived = (*arrived).max(latest);
		if matches!(self, Self::Pictures(_)) {
			*read = (*read).max(latest);
		}
	}
}

/// Which frames [`DecodeClock::pop`] gives out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settle {
	/// Those whose slot the highest PTS read settled.
	Due,
	/// Those, and the frame held longest, which is overdue ([`DecodeClock::settle`]).
	Front,
	/// Every frame held, as nothing still to come is presented before them.
	All,
}

/// A video rendition's decode clock, authored from presentation timestamps.
///
/// [`crate::container::Frame`] carries only a presentation timestamp and frames reach the muxer in decode order,
/// so a B-frame stream arrives with non-monotonic PTS and no decode time. An encoder decodes
/// the n-th frame in decode order at the n-th presentation time, a fixed reorder delay early,
/// so that is the DTS authored here: with decode-order PTS 0, 120, 40, 80 and a delay of one
/// 40 ms frame, the frames decode at -40, 0, 40, 80. It keeps the encoder's own spacing, a
/// frame's or a field's, through any switch between frame and field coding, and the delay is
/// a time, the least that keeps every DTS at or before its PTS (or the SPS's declared depth,
/// when that is more). On a source muxed that way this is its DTS, frame for frame.
///
/// A frame's slot is settled once no frame still to come can be presented before it. A later
/// frame decodes after this one, and is presented no longer after it decodes than the SPS's
/// depth at its picture period allows, so the slot is settled once the highest PTS read is that
/// far past it. Frames wait here until then, as long as the reordering spans and well inside the
/// jitter buffer's delay. How far a frame was presented below the highest PTS read before it
/// bounds it too. With no timing at all, a count of pictures does ([`Bound::Pictures`]). A frame
/// that still comes in below a settled slot (reordering deeper than all of those) is nudged one
/// tick past the last DTS, so the clock stays strictly increasing until the end of the tick range,
/// where only a publisher's bogus timestamps reach and it holds.
///
/// A source whose PTS stops advancing would hold every frame after it here, so a frame that
/// has waited longer than its bound allows is overdue, and settled at once ([`Self::overdue`]):
/// a live source's PTS keeps pace with its arrival, so the frames held stay within what the
/// source sends in that time, like the jitter buffer's. A live source that goes silent reads
/// nothing more to judge that by, so a timer does for a clock counting pictures
/// ([`Self::poll_overdue`]). A burst read at once never makes a frame overdue, so the frame
/// held longest is also settled once the clock holds the export's byte budget and more frames
/// than any codec reorders: no frame still to come can then belong before it, however large one
/// frame is. It is settled likewise past [`MAX_HELD_FRAMES`], whatever the frames cost.
///
/// That settling, and a delay that only grows, depend on everything read before, so two
/// exporters that joined or lost frames at different points can clock the same frame apart.
/// A rendition that declares its catalog `reorder` gets a [`DeclaredClock`] instead.
///
/// Ticks are continuous (unwrapped) 90 kHz, so the clock never wraps mid-stream; the 33-bit
/// wire wrap happens once at emission.
pub(crate) struct DecodeClock<T> {
	/// Frames read but not yet given a DTS, in decode order, with their PTS, arrival and cost.
	held: VecDeque<(T, u64, Instant, usize)>,
	/// What the held frames cost: their payloads and their own footprint.
	bytes: usize,
	/// The held frames' PTS, ascending: the slots they decode in, in turn.
	slots: VecDeque<u64>,
	/// How many leading slots, paired with the held frame of the same rank, already bound the
	/// delay, so each pair is scanned once. A frame read later joins at the last rank and moves
	/// the slots after its own up one, so a pair already scanned keeps its frame and only ever
	/// gets an earlier slot, which bounds the delay less.
	bounded: usize,
	/// How many pairs [`Self::pop`] has examined.
	#[cfg(test)]
	examined: usize,
	/// The highest PTS read.
	high: Option<u64>,
	/// The furthest a frame was presented below the highest PTS read before it, plus a tick.
	reach: u64,
	/// The reorder delay in effect. It never shrinks: that would step the clock back.
	delay: u64,
	/// The least step between two slots held at once, the picture period at a fixed rate.
	step: Option<u64>,
	/// The last DTS handed out, in signed ticks.
	last: Option<i128>,
	/// Fires once the frame held longest is overdue ([`Self::poll_overdue`]).
	timer: Option<Pin<Box<Sleep>>>,
}

impl<T> Default for DecodeClock<T> {
	fn default() -> Self {
		Self {
			held: VecDeque::new(),
			bytes: 0,
			slots: VecDeque::new(),
			bounded: 0,
			#[cfg(test)]
			examined: 0,
			high: None,
			reach: 0,
			delay: 0,
			step: None,
			last: None,
			timer: None,
		}
	}
}

impl<T> DecodeClock<T> {
	/// Hold the next frame in decode order, presented at `pts`, which `arrived` when read and
	/// carries `bytes` of payload.
	pub(crate) fn push(&mut self, item: T, pts: u64, arrived: Instant, bytes: usize) {
		if let Some(high) = self.high
			&& pts < high
		{
			self.reach = self.reach.max((high - pts).saturating_add(1)).min(MAX_REORDER);
		}
		self.high = Some(self.high.map_or(pts, |high| high.max(pts)));
		let at = self.slots.partition_point(|&slot| slot <= pts);
		let below = at
			.checked_sub(1)
			.and_then(|below| self.slots.get(below))
			.map(|&slot| pts - slot);
		let above = self.slots.get(at).map(|&slot| slot - pts);
		for step in [below, above].into_iter().flatten().filter(|&step| step > 0) {
			self.step = Some(self.step.map_or(step, |least| least.min(step)));
		}
		self.slots.insert(at, pts);
		let cost = bytes + std::mem::size_of::<(T, u64, Instant, usize)>();
		self.bytes += cost;
		self.held.push_back((item, pts, arrived, cost));
	}

	/// The next frame and its DTS in signed ticks, once its slot is settled under `bound`, or at
	/// once as `settle` says. Frames presented within the reorder delay of the timeline's start
	/// decode before it, keeping their spacing: a clock that counts pictures releases them that
	/// far apart, so a DTS clamped at zero would judge all but the first late.
	pub(crate) fn pop(&mut self, bound: Bound, settle: Settle) -> Option<(T, i128)> {
		let high = self.high?;
		let lookahead = self.lookahead(bound);
		let floor = match bound {
			Bound::Ticks { floor, .. } => floor,
			Bound::Pictures(depth) => u64::from(depth).saturating_mul(self.step.unwrap_or(0)),
		};
		let front = *self.slots.front()?;
		let held = self.held.len();
		// Whether the slot of the given rank among those held is settled.
		let settled = |rank: usize, slot: u64| match (settle, bound) {
			(Settle::All, _) => true,
			(Settle::Front, _) if slot <= front => true,
			(_, Bound::Ticks { .. }) => high >= slot.saturating_add(lookahead),
			(_, Bound::Pictures(depth)) => held - rank > depth as usize,
		};
		if !settled(0, front) {
			return None;
		}
		// Every settled frame bounds the delay, so one decoding later never steps it back.
		let mut delay = self.delay.max(floor.min(MAX_REORDER));
		let mut bounded = self.bounded;
		for (&slot, (_, pts, ..)) in self.slots.range(bounded..).zip(self.held.range(bounded..)) {
			#[cfg(test)]
			{
				self.examined += 1;
			}
			if !settled(bounded, slot) {
				break;
			}
			delay = delay.max(slot.saturating_sub(*pts));
			bounded += 1;
		}
		self.delay = delay.min(MAX_REORDER);
		self.bounded = bounded - 1;

		let slot = self.slots.pop_front()?;
		let (item, .., cost) = self.held.pop_front()?;
		self.bytes -= cost;
		let dts = i128::from(slot) - i128::from(self.delay);
		let dts = match self.last {
			Some(last) if dts <= last => last.saturating_add(1).min(i128::from(u64::MAX)),
			_ => dts,
		};
		self.last = Some(dts);
		Some((item, dts))
	}

	/// What [`Self::pop`] settles short of a flush: [`Settle::Front`] once the frame held
	/// longest is overdue by the `latest` arrival read ([`Self::overdue`]), else [`Settle::Due`].
	/// Once the clock holds `max_bytes` in more frames than any codec reorders, or more than
	/// [`MAX_HELD_FRAMES`] of any size, [`Settle::All`]:
	/// the frame held longest goes out, and the delay counts every frame held, as the B-frames
	/// already read may be what sets it.
	pub(crate) fn settle(&self, bound: Bound, latest: Instant, delay: Duration, max_bytes: usize) -> Settle {
		match self.buffered(max_bytes) {
			Settle::Due if self.overdue(bound, delay).is_some_and(|overdue| latest >= overdue) => Settle::Front,
			settle => settle,
		}
	}

	/// A recording has no arrival deadline. The same frame and byte limits
	/// bound the lookahead while waiting for reordered pictures.
	pub(crate) fn buffered(&self, max_bytes: usize) -> Settle {
		let held = self.held.len();
		if held > MAX_HELD_FRAMES || (self.bytes >= max_bytes && held > MAX_REORDER_FRAMES) {
			Settle::All
		} else {
			Settle::Due
		}
	}

	/// Ready with the time once the frame held longest under a count of pictures is overdue
	/// ([`Self::overdue`]), waking `waiter` then otherwise: a live source gone silent reads no
	/// later arrival to judge it by, so the caller settles it at this time instead. Pending while
	/// nothing is held. A clock bounded in ticks falls overdue only past the deadline its frame
	/// was read for, so it keeps the frame until a later read or the stream's end settles it
	/// rather than expiring it just to be dropped as late.
	pub(crate) fn poll_overdue(&mut self, bound: Bound, delay: Duration, waiter: &kio::Waiter) -> Poll<Instant> {
		let overdue = self
			.overdue(bound, delay)
			.filter(|_| matches!(bound, Bound::Pictures(_)));
		let Some(at) = overdue else {
			self.timer = None;
			return Poll::Pending;
		};
		let timer = self.timer.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(at)));
		if timer.deadline() != at {
			timer.as_mut().reset(at);
		}
		ready!(waiter.poll_future(timer.as_mut()));
		Poll::Ready(kio::clock::now())
	}

	/// The first instant the frame held longest is overdue, having waited longer than `bound`
	/// allows. One bounded in ticks waits its lookahead plus the export's `delay`. One counting
	/// pictures waits as long as they take at the least step held, so one settled then counts as
	/// read when the pictures that settle it would have been, and the jitter clock, which sets
	/// the video's lead by that hold, sees no lag. Before two slots held at once show that step,
	/// a frame read alone waits at least half the reorder span (1 s), so a short delay never
	/// expires each opening picture before the next can arrive and show their spacing, and at most
	/// the reorder span, leaving at least a second of headroom inside the acquisition wait.
	fn overdue(&self, bound: Bound, delay: Duration) -> Option<Instant> {
		let (_, _, arrived, _) = self.held.front()?;
		let lookahead = Duration::from_nanos(self.lookahead(bound) * 1_000_000_000 / 90_000);
		let wait = match bound {
			Bound::Ticks { .. } => lookahead + delay,
			Bound::Pictures(_) if self.step.is_some() => lookahead,
			Bound::Pictures(_) => delay.clamp(MAX_REORDER_SPAN / 2, MAX_REORDER_SPAN),
		};
		Some(arrived.saturating_add(wait + Duration::from_nanos(1)))
	}

	/// Whether `bound` counts pictures and the clock still holds the first frame of its timeline,
	/// having given out no DTS yet: that frame goes out only once enough pictures follow it, which
	/// can take longer than the export's delay, so an acquisition waits for it
	/// ([`crate::jitter::Engine::await_held`]).
	pub(crate) fn holds_first(&self, bound: Bound) -> bool {
		matches!(bound, Bound::Pictures(_)) && self.last.is_none() && !self.held.is_empty()
	}

	/// The frame held longest, the next in decode order.
	pub(crate) fn front(&self) -> Option<&T> {
		self.held.front().map(|(item, ..)| item)
	}

	/// How many frames are held.
	#[cfg(test)]
	pub(crate) fn len(&self) -> usize {
		self.held.len()
	}

	/// How many pairs of a slot and a held frame [`Self::pop`] has examined.
	#[cfg(test)]
	pub(crate) fn examined(&self) -> usize {
		self.examined
	}

	/// Make the next [`Self::pop`] scan every pair held again, the reference a single scan of
	/// each is tested against.
	#[cfg(test)]
	pub(crate) fn rescan(&mut self) {
		self.bounded = 0;
	}

	/// How far past a slot the highest PTS must be to settle it under `bound`: for
	/// [`Bound::Pictures`], how long that many pictures take at the least step held, which only
	/// judges a frame overdue.
	fn lookahead(&self, bound: Bound) -> u64 {
		let lookahead = match bound {
			Bound::Ticks { lookahead, .. } => lookahead,
			Bound::Pictures(depth) => u64::from(depth).saturating_mul(self.step.unwrap_or(0)),
		};
		lookahead.max(self.reach).min(MAX_REORDER)
	}
}
