//! Playout delay targets for audio and video tracks.
//!
//! Implements the algorithm in `doc/concept/audio-jitter/SPEC.md`, which is normative:
//! the browser's `@moq/hang` implements the same page, and the conformance corpus
//! beside it grades both. The design is WebRTC NetEq's underrun estimator
//! (`underrun_optimizer`, `histogram`, and `packet_arrival_history`), implemented
//! from that description rather than from its source.
//!
//! Internal arrival and media times are `f64` milliseconds, evaluated in the order the page writes it,
//! so both languages produce bit-identical targets from the same trace.

use crate::container::{Consumer, Container, Read};
use kio::clock::Instant;
use std::time::Duration;

/// Milliseconds of media time the reference search looks back over.
const WINDOW: f64 = 2000.0;

/// Milliseconds of delay per histogram bucket.
const BUCKET: f64 = 20.0;

/// Histogram buckets, so the measured term saturates at `BUCKET * BUCKETS`.
const BUCKETS: usize = 100;

/// The quantile of the delay distribution the target is read at.
const QUANTILE: f64 = 0.95;

/// Weight retained per folded observation.
const FORGET: f64 = 0.983;

/// Milliseconds of arrival time per resampled observation.
const RESAMPLE: f64 = 500.0;

/// The most weight one observation takes, so a lone one holds the quantile for one half-life at most.
const FRESH_MAX: f64 = 0.1;

/// Idle intervals folded at once, purely to bound the work.
const IDLE_MAX: f64 = 1024.0;

/// Arrivals kept in the reference window, a power of two so it is also the ring's
/// largest capacity.
///
/// The window is media time, and a publisher chooses the timestamp rate, so an
/// uncapped history holds every frame of a stream that advances a nanosecond per
/// frame. Lookups are logarithmic either way; this bounds the memory, and stays far
/// above the 2 s window of any real track (a 1000 fps track holds 2000).
const MAX_HISTORY: usize = 8192;

/// How a track chooses its playout delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
	/// Use this delay exactly, ignoring arrivals, frame duration and catalog hints.
	Fixed(Duration),
	/// Estimate from arrivals with this minimum before adding the codec frame duration.
	Auto(Duration),
}

/// A track's current delay and arrival history.
pub struct Target(State);

enum State {
	Fixed(Duration),
	Auto(Box<Estimator>),
}

impl Target {
	/// Start a track with the publisher's optional jitter floor.
	pub fn new(mode: Mode, advertised: Option<Duration>) -> Self {
		Self(match mode {
			Mode::Fixed(delay) => State::Fixed(delay),
			Mode::Auto(min) => State::Auto(Box::new(Estimator::new(advertised.unwrap_or_default().max(min)))),
		})
	}

	/// Start a video track using the catalog jitter floor or, if absent, one frame interval.
	pub fn video(mode: Mode, catalog: &hang::catalog::VideoConfig) -> Self {
		let floor = catalog.jitter.or_else(|| {
			catalog
				.framerate
				.filter(|fps| fps.is_finite() && *fps > 0.0)
				.map(|fps| Duration::from_millis((1000.0 / fps).ceil() as u64))
		});
		Self::new(mode, floor)
	}

	/// Seed a fresh replacement on the same path without sharing its media timeline or floor.
	pub fn continue_from(&mut self, previous: &Self) {
		let (State::Auto(next), State::Auto(old)) = (&mut self.0, &previous.0) else {
			return;
		};
		next.histogram = old.histogram;
		next.prior = old.prior;
		next.cold = old.cold;
		if old.origin.is_some() {
			// Close the partial interval against the old join, including a stall
			// the switch may itself have been triggered by.
			next.stall = old.stall;
			next.pending = old.pending;
			next.due = old.due;
			next.late = old.late;
			if old.joining() {
				next.pending += 1.0;
			} else {
				next.close(old.bucket());
			}
			next.settle();
			next.due = f64::INFINITY;
			next.late = f64::NEG_INFINITY;
		}
	}

	/// The playout target, without the encoder offset.
	pub fn delay(&self) -> Duration {
		match &self.0 {
			State::Fixed(delay) => *delay,
			State::Auto(estimator) => estimator.target(),
		}
	}

	/// Include the rendition offset only when measuring, bounded by the sink capacity.
	pub fn playout(&self, offset: Option<Duration>) -> Duration {
		match &self.0 {
			State::Fixed(delay) => *delay,
			State::Auto(_) => self
				.delay()
				.saturating_add(offset.unwrap_or_default())
				.min(crate::container::DELAY_MAX),
		}
	}

	/// Observe every read before trimming or decoding, returning its cache arrival.
	pub fn read<F: Container>(&mut self, track: &Consumer<F>, read: &Read) -> Instant {
		let landed = track.arrival().unwrap_or_else(Instant::now);
		let State::Auto(estimator) = &mut self.0 else {
			return landed;
		};
		// An end can precede its own group's final packets. Only a later group
		// or a loss puts the declared silence between two observations.
		match read {
			Read::End { group, .. } => estimator.declared = Some(*group),
			Read::Frame { group, .. } if estimator.declared.is_some_and(|end| end != *group) => {
				estimator.declared = None;
				estimator.end();
			}
			Read::Gap { .. } if estimator.declared.take().is_some() => estimator.end(),
			_ => {}
		}
		// Skipped backlog still extends the join even though we never read it.
		if let Some(backlog) = track.backlog() {
			estimator.backlog(backlog);
		}
		if let Read::Frame { frame, .. } = read
			&& let Some(scale) = frame.timestamp.scale()
		{
			// Preserve fractional ticks until the histogram chooses a bucket.
			let media = frame.timestamp.value() as f64 * 1000.0 / scale.as_u64() as f64;
			estimator.observe(landed, media);
		}
		landed
	}

	/// Whether arrival measurements adjust the delay.
	pub fn is_auto(&self) -> bool {
		matches!(self.0, State::Auto(_))
	}

	/// Observe a frame's cache arrival and presentation time on the media timeline.
	pub fn observe(&mut self, arrival: Instant, media: Duration) {
		if let State::Auto(estimator) = &mut self.0 {
			estimator.observe(arrival, millis(media));
		}
	}

	/// Mark a declared silence immediately before the next observation.
	pub fn end(&mut self) {
		if let State::Auto(estimator) = &mut self.0 {
			estimator.end();
		}
	}

	/// Include a skipped pre-subscription frame's arrival in the initial backlog.
	pub fn backlog(&mut self, arrival: Instant) {
		if let State::Auto(estimator) = &mut self.0 {
			estimator.backlog(arrival);
		}
	}

	/// Set the codec frame duration added to the automatic target.
	pub fn set_frame(&mut self, frame: Duration) {
		if let State::Auto(estimator) = &mut self.0 {
			estimator.frame = frame;
		}
	}
}

/// A duration in `f64` milliseconds, exact for any whole number of nanoseconds
/// below 2^53, which dividing the seconds by a thousandth would not be.
fn millis(duration: Duration) -> f64 {
	duration.as_nanos() as f64 / 1_000_000.0
}

/// The cold-start distribution: a fresh subscription bets on a clean path.
fn seed(i: usize) -> f64 {
	7.0 * 0.125f64.powi(i as i32 + 1)
}

/// What an idle receiver relaxes toward, deeper than [`seed`] since a silent path has shown it can stop.
fn prior(i: usize) -> f64 {
	0.5f64.powi(i as i32 + 1)
}

/// One arrival still inside the reference window.
#[derive(Clone, Copy, Default)]
struct Entry {
	arrival: f64,
	media: f64,
}

impl Entry {
	/// What the reference minimises: how late this frame arrived for its timestamp.
	fn key(&self) -> f64 {
		self.arrival - self.media
	}
}

/// The arrivals inside the reference window, in media order, answering any
/// prefix's fastest arrival in logarithmic time.
///
/// A reordered frame is measured against the prefix at or before its timestamp,
/// so a peer that sends only reordered frames would otherwise force a scan per
/// frame. Entries live in a ring indexed from `head`, and a segment tree over the
/// ring's slots holds each node's fastest slot, the older on a tie, as the scan
/// would pick. A query never spans the ring's wrap point within one node, so a
/// node fully inside it is in arrival order.
#[derive(Default)]
struct History {
	/// The ring, its length a power of two that grows up to `MAX_HISTORY`.
	ring: Vec<Entry>,
	/// The slot of the oldest entry.
	head: usize,
	/// The number of entries held.
	len: usize,
	/// Leaf `ring.len() + slot` holds `slot`; each parent holds the faster of its children.
	tree: Vec<usize>,
}

impl History {
	/// Append an arrival newer than every entry, after dropping those it pushes out of the window.
	fn push(&mut self, arrival: f64, media: f64) {
		// Pruning by media time rather than by arrival is what makes a timestamp jump
		// self-correcting: everything before it leaves the window at once.
		while self.len > 0 && self.ring[self.head].media < media - WINDOW {
			self.pop();
		}
		if self.len == MAX_HISTORY {
			self.pop();
		}
		if self.len == self.ring.len() {
			self.grow();
		}

		let capacity = self.ring.len();
		let slot = (self.head + self.len) & (capacity - 1);
		self.ring[slot] = Entry { arrival, media };
		self.len += 1;

		let mut node = (capacity + slot) / 2;
		while node > 0 {
			self.tree[node] = self.faster(self.tree[2 * node], self.tree[2 * node + 1]);
			node /= 2;
		}
	}

	fn pop(&mut self) {
		self.head = (self.head + 1) & (self.ring.len() - 1);
		self.len -= 1;
	}

	/// Double the ring, unwrapping it to start at slot zero, and rebuild the tree.
	fn grow(&mut self) {
		let old = self.ring.len();
		let capacity = (old * 2).max(1);
		let mut ring = vec![Entry::default(); capacity];
		for (index, entry) in ring.iter_mut().enumerate().take(self.len) {
			*entry = self.ring[(self.head + index) & (old - 1)];
		}
		self.ring = ring;
		self.head = 0;

		self.tree = vec![0; 2 * capacity];
		for slot in 0..capacity {
			self.tree[capacity + slot] = slot;
		}
		for node in (1..capacity).rev() {
			self.tree[node] = self.faster(self.tree[2 * node], self.tree[2 * node + 1]);
		}
	}

	/// The smallest `arrival - media` held, the fastest path seen. Must not be empty.
	fn fastest(&self) -> f64 {
		self.reference(f64::INFINITY).expect("a non-empty history").key()
	}

	/// The fastest entry with `entry.media <= media`, the oldest on a tie.
	fn reference(&self, media: f64) -> Option<Entry> {
		// Media timestamps increase along the ring, so the prefix ends at a binary search.
		let mask = self.ring.len().wrapping_sub(1);
		let (mut lo, mut hi) = (0, self.len);
		while lo < hi {
			let mid = lo + (hi - lo) / 2;
			if self.ring[(self.head + mid) & mask].media <= media {
				lo = mid + 1;
			} else {
				hi = mid;
			}
		}
		let last = lo.checked_sub(1)?;

		let end = (self.head + last) & mask;
		let slot = if self.head <= end {
			self.range(self.head, end)
		} else {
			let older = self.range(self.head, mask);
			self.faster(older, self.range(0, end))
		};
		Some(self.ring[slot])
	}

	/// The fastest slot in `first..=last`, which must not wrap.
	fn range(&self, first: usize, last: usize) -> usize {
		let capacity = self.ring.len();
		let (mut lo, mut hi) = (first + capacity, last + capacity + 1);
		let (mut older, mut newer): (Option<usize>, Option<usize>) = (None, None);
		while lo < hi {
			if lo & 1 == 1 {
				older = Some(older.map_or(self.tree[lo], |slot| self.faster(slot, self.tree[lo])));
				lo += 1;
			}
			if hi & 1 == 1 {
				hi -= 1;
				newer = Some(newer.map_or(self.tree[hi], |slot| self.faster(self.tree[hi], slot)));
			}
			lo /= 2;
			hi /= 2;
		}
		match (older, newer) {
			(Some(older), Some(newer)) => self.faster(older, newer),
			(older, newer) => older.or(newer).expect("a non-empty range"),
		}
	}

	/// Of two slots, `older` first in arrival order, the faster one, keeping `older` on a tie.
	fn faster(&self, older: usize, newer: usize) -> usize {
		if self.ring[newer].key() < self.ring[older].key() {
			newer
		} else {
			older
		}
	}
}

/// Frames stuck behind one outage across several intervals, folded as one observation.
#[derive(Clone, Copy)]
struct Stall {
	/// The bucket of the largest delay seen.
	bucket: usize,
	/// When the latest stalled frame arrived.
	late: f64,
	/// The earliest a stalled frame was due.
	due: f64,
	/// Intervals spanned besides the one it folds as.
	span: f64,
}

/// Estimates the playout target from arrival timing alone.
struct Estimator {
	epoch: Option<Instant>,
	declared: Option<u64>,
	/// The codec's frame duration, never learned from observed timestamps.
	frame: Duration,
	/// The publisher's advertised flush span, a floor on the measured term.
	advertised: Duration,

	/// Arrivals still inside the reference window, in media order.
	history: History,
	/// The largest media timestamp observed, so a reordered frame is recognized.
	newest: f64,

	/// The arrival resample intervals are counted from, once one has been seen.
	origin: Option<f64>,
	/// The interval currently accumulating, counted from `origin`.
	interval: f64,
	/// The largest delay seen in that interval.
	peak: f64,
	/// The oldest media timestamp measured in that interval.
	oldest: f64,
	/// The first arrival, when the subscription began, once one has been seen.
	start: Option<f64>,
	/// The latest a frame produced before the subscription arrived, no earlier than `start`.
	joined: f64,
	/// Every interval closed so far measured the join, so a skipped backlog can still extend it.
	open: bool,
	/// A declared end precedes the next measured observation, so the silence before it is not idle.
	ended: bool,
	/// The earliest a frame stalled in this interval was due.
	due: f64,
	/// The latest a frame stalled in this interval arrived.
	late: f64,

	/// The stall still open, folded once it ends.
	stall: Option<Stall>,
	/// Empty intervals before this one, held until it shows whether they belong to a stall.
	pending: f64,

	histogram: [f64; BUCKETS],
	/// How much of the histogram is still a guess, [`seed`] or [`prior`], rather than evidence.
	prior: f64,
	/// How much of `prior` is still [`seed`].
	cold: f64,
}

impl Estimator {
	fn new(advertised: Duration) -> Self {
		Self {
			epoch: None,
			declared: None,
			frame: Duration::ZERO,
			advertised,
			history: History::default(),
			newest: f64::NEG_INFINITY,
			origin: None,
			interval: 0.0,
			peak: 0.0,
			oldest: 0.0,
			start: None,
			joined: 0.0,
			open: true,
			ended: false,
			due: f64::INFINITY,
			late: f64::NEG_INFINITY,
			stall: None,
			pending: 0.0,
			histogram: std::array::from_fn(seed),
			prior: 1.0,
			cold: 1.0,
		}
	}

	fn elapsed(&mut self, arrival: Instant) -> f64 {
		let epoch = *self.epoch.get_or_insert(arrival);
		// Newest-first replay can deliver a cached arrival from before the first read.
		if arrival < epoch {
			-millis(epoch - arrival)
		} else {
			millis(arrival - epoch)
		}
	}

	fn observe(&mut self, arrival: Instant, media: f64) {
		let arrival = self.elapsed(arrival);
		// A reordered arrival is measured but never joins the window: it arrived after a
		// newer frame, so it is never the fastest, and nothing later is measured against it.
		if media > self.newest {
			self.newest = media;
			self.history.push(arrival, media);
		}

		// A frame due before the first arrival by the window's fastest path was produced
		// before the subscription began: it is the backlog a join delivers, and the join
		// lasts until it has all arrived.
		match self.start {
			// A backlog skipped before this may have landed after it, as when a newest-first
			// replay lands the newer group first.
			None => {
				self.start = Some(arrival);
				self.joined = self.joined.max(arrival);
			}
			Some(start) => {
				if media + self.history.fastest() < start {
					self.joined = self.joined.max(arrival);
				}
			}
		}

		// The fastest frame in the window at or before this one, so delay is measured
		// against the best-case path instead of against the previous frame, and an older
		// frame held behind newer ones reads as the wait playing it in order costs. A
		// frame older than the whole window has nothing to be measured against.
		let Some(reference) = self.history.reference(media) else {
			return;
		};

		// Written in this order on purpose: the document requires bit-identical
		// arithmetic, so the difference is not reassociated.
		let delay = f64::max(0.0, arrival - reference.arrival - (media - reference.media));

		let Some(origin) = self.origin else {
			self.origin = Some(arrival);
			self.peak = delay;
			self.oldest = media;
			self.note(arrival, delay);
			return;
		};

		let interval = ((arrival - origin) / RESAMPLE).floor();
		let resumed = std::mem::take(&mut self.ended);
		if interval <= self.interval {
			self.peak = self.peak.max(delay);
			self.oldest = self.oldest.min(media);
			self.note(arrival, delay);
			return;
		}

		if self.joining() {
			self.pending += 1.0;
		} else {
			self.open = false;
			self.close(self.bucket());
		}

		if resumed {
			// A silence the publisher declared says nothing about the path, so the
			// estimate keeps what it had and a fresh interval starts here.
			self.settle();
			self.origin = Some(arrival);
			self.interval = 0.0;
		} else {
			// Held until this interval closes: a stall it holds owns them.
			self.pending += interval - self.interval - 1.0;
			self.interval = interval;
		}
		self.peak = delay;
		self.oldest = media;
		self.due = f64::INFINITY;
		self.late = f64::NEG_INFINITY;
		self.note(arrival, delay);
	}

	/// An interval holding a frame due before the join's backlog finished arriving
	/// measured the join, not the path: its frames queued behind the backlog, and the
	/// player skipped onto the clock past all of it. It folds nothing, like an interval
	/// with no arrival.
	fn joining(&self) -> bool {
		self.oldest + self.history.fastest() < self.joined
	}

	/// A frame later than a whole interval was due in an earlier one, so it is stalled.
	fn note(&mut self, arrival: f64, delay: f64) {
		if delay > RESAMPLE {
			self.due = self.due.min(arrival - delay);
			self.late = self.late.max(arrival);
		}
	}

	fn bucket(&self) -> usize {
		((self.peak / BUCKET).floor() as usize).min(BUCKETS - 1)
	}

	/// Folds the interval that just ended. One whose stalled frames were due before the
	/// open stall's last one arrived is still behind that stall, so it joins it instead
	/// of counting again: one outage is one observation, as one queue's hundred frames
	/// are within an interval. Only for a window of due time, since back-to-back
	/// flushes are a recurring stall, not one.
	fn close(&mut self, bucket: usize) {
		let stalled = self.late != f64::NEG_INFINITY;
		let pending = std::mem::take(&mut self.pending);
		if stalled
			&& let Some(stall) = &mut self.stall
			&& self.due < stall.late
			&& self.due - stall.due < WINDOW
		{
			stall.bucket = stall.bucket.max(bucket);
			stall.span += pending + 1.0;
			stall.late = self.late;
			return;
		}

		self.settle();
		if stalled {
			self.stall = Some(Stall {
				bucket,
				late: self.late,
				due: self.due,
				span: pending,
			});
		} else {
			for _ in 0..f64::min(pending, IDLE_MAX) as u32 {
				self.fold(None);
			}
			self.fold(Some(bucket));
		}
	}

	/// A stall folds once, its largest delay, and every other interval it spanned is
	/// idle, so the estimate keeps its time constant without the stall taking the
	/// prior's regained weight.
	fn settle(&mut self) {
		let Some(stall) = self.stall.take() else {
			return;
		};
		self.fold(Some(stall.bucket));
		for _ in 0..f64::min(stall.span, IDLE_MAX) as u32 {
			self.fold(None);
		}
	}

	/// A frame produced before the subscription, skipped unread, so the join lasts
	/// until it arrived as if it had been observed.
	fn backlog(&mut self, arrival: Instant) {
		let arrival = self.elapsed(arrival);
		// Before any observation the join has not started, and lasts at least until this once it
		// does. Once an interval measured the path the join is over, and a skip is an outage's.
		if self.open {
			self.joined = self.joined.max(arrival);
		}
	}

	/// A declared end lies between the previous observation and the next, so the
	/// silence it declares does not relax the estimate the way an unexplained gap
	/// does. Called before observing the first frame after the end, not at the
	/// marker, since the stopped encoder's final packets may still follow it.
	fn end(&mut self) {
		// Before any observation there is no interval for the silence to stretch.
		if self.origin.is_some() {
			self.ended = true;
		}
	}

	fn target(&self) -> Duration {
		let mut cumulative = 0.0;
		let mut measured = BUCKETS as f64 * BUCKET;
		for (i, weight) in self.histogram.iter().enumerate() {
			cumulative += weight;
			if cumulative > QUANTILE {
				measured = (i + 1) as f64 * BUCKET;
				break;
			}
		}

		Duration::from_millis(measured as u64)
			.max(self.advertised)
			.saturating_add(self.frame)
	}

	// Evidence decays by `FORGET` and the prior holds the rest, of which an observation
	// takes up to `FRESH_MAX`, so the prior is replaced within seconds while no single
	// interval outweighs the quantile's tail for long. Once the prior is gone this is
	// `h = f*h + (1-f)*x`. An idle interval takes nothing, so its share goes to `prior(i)`
	// and the estimate relaxes toward it at the same time constant. An observation replaces
	// `seed(i)` and `prior(i)` in proportion to what each holds.
	fn fold(&mut self, bucket: Option<usize>) {
		let rest = 1.0 - FORGET * (1.0 - self.prior);
		let fresh = if bucket.is_some() {
			f64::min(FRESH_MAX, rest)
		} else {
			0.0
		};
		let left = rest - fresh;
		let cold = FORGET * self.cold * left / rest;
		let seeded = cold - FORGET * self.cold;
		let idle = left - cold - FORGET * (self.prior - self.cold);

		for (i, weight) in self.histogram.iter_mut().enumerate() {
			*weight = FORGET * *weight + seeded * seed(i) + idle * prior(i);
		}
		if let Some(bucket) = bucket {
			self.histogram[bucket] += fresh;
		}
		self.prior = left;
		self.cold = cold;
	}
}

#[cfg(test)]
mod test;
