//! One production cursor per viewer. A report samples it even if the sender
//! hasn't been able to write a single byte since the previous report.

use super::{Arc, HistogramCounters, Instant, Mutex, PoisonError, SendCell, TierCounters, Timestamp, Weak};
use std::{
	sync::atomic::{AtomicU64, Ordering},
	time::Duration,
};

/// Comparing group keys first lets the next group recover from a bad timestamp.
/// Within one group, late frames must never move the edge backwards.
#[derive(Clone, Copy)]
struct Edge {
	group: u64,
	time: Timestamp,
}

impl Edge {
	fn advance(self, current: &mut Option<Self>) {
		if current.is_none_or(|old| (self.group, self.time) > (old.group, old.time)) {
			*current = Some(self);
		}
	}
}

#[derive(Clone, Copy, Default)]
struct Timeline {
	first: Option<Edge>,
	newest: Option<Edge>,
}

#[derive(Default)]
struct Production {
	bytes: AtomicU64,
	timeline: Mutex<Timeline>,
}

#[derive(Clone, Copy, Default)]
struct Progress {
	bytes: u64,
	timeline: Timeline,
}

/// The only part of a cache track a sampler keeps alive. Publish the edge and
/// its weight together, including when old and new groups write concurrently.
#[derive(Clone, Default)]
pub(crate) struct Produced(Arc<Production>);

impl Produced {
	pub(crate) fn record(&self, group: u64, first: Timestamp, time: Timestamp, bytes: u64) {
		if time.scale().is_none() {
			return;
		}
		let mut progress = self.0.timeline.lock().unwrap_or_else(PoisonError::into_inner);
		let edge = Edge { group, time };
		progress.first.get_or_insert(Edge { group, time: first });
		edge.advance(&mut progress.newest);
		self.chunk(bytes);
	}

	/// The first chunk already published the timestamp. Later chunks need
	/// only add weight, even if another group has since moved the edge.
	pub(crate) fn chunk(&self, bytes: u64) {
		self.0.bytes.fetch_add(bytes, Ordering::Release);
	}

	fn read(&self) -> Progress {
		let timeline = self.0.timeline.lock().unwrap_or_else(PoisonError::into_inner);
		Progress {
			bytes: self.0.bytes.load(Ordering::Acquire),
			timeline: *timeline,
		}
	}
}

/// One weak list per broadcast and tier. Also sweep on growth so a burst of
/// short subscriptions between reports costs space only for the live ones.
/// Prove the cycle back to TierCounters once, outside the driver futures.
#[derive(Default)]
pub(super) struct Frontiers(SendCell<Mutex<Vec<Weak<Frontier>>>>);

impl Frontiers {
	pub(super) fn sample(&self, now: Instant) {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|weak| {
			let Some(frontier) = weak.upgrade() else { return false };
			frontier.sample(now);
			true
		});
	}
}

/// Shared by the subscription and its streams, through the last pending ACK.
pub(crate) struct Frontier {
	counters: Arc<TierCounters>,
	state: Mutex<Option<State>>,
}

struct State {
	source: Option<Produced>,
	sampled: u64,
	// Production observed at the last ACK. A quiet source after it adds no stall.
	at_ack: Option<u64>,
	acked: Option<Edge>,
	// Only time in intervals with new production counts toward a stall.
	since: Instant,
	stalled: Duration,
}

impl State {
	fn sample(&mut self, now: Instant, histogram: &HistogramCounters) {
		let elapsed = now.saturating_duration_since(self.since);
		self.since = self.since.max(now);
		let Some(source) = &self.source else { return };
		let progress = source.read();
		let bytes = progress.bytes.saturating_sub(self.sampled);
		self.sampled = progress.bytes;
		if bytes == 0 {
			return;
		}
		let (Some(edge), Some(frontier)) = (progress.timeline.newest, self.acked.or(progress.timeline.first)) else {
			return;
		};
		self.acked = Some(frontier);
		if self.at_ack != Some(progress.bytes) {
			self.stalled = self.stalled.saturating_add(elapsed);
		}
		// Keep timestamps raw until here. A copy can arrive on another scale.
		if let (Ok(edge), Ok(frontier)) = (Duration::try_from(edge.time), Duration::try_from(frontier.time)) {
			histogram.record(edge.saturating_sub(frontier).max(self.stalled), bytes);
		}
	}
}

impl Frontier {
	pub(super) fn open(counters: &Arc<TierCounters>) -> Arc<Self> {
		let frontier = Arc::new(Self {
			counters: counters.clone(),
			state: Mutex::new(Some(State {
				source: None,
				sampled: 0,
				at_ack: None,
				acked: None,
				since: kio::clock::now(),
				stalled: Duration::ZERO,
			})),
		});
		let mut list = counters.frontiers.0.lock().unwrap_or_else(PoisonError::into_inner);
		if list.len() == list.capacity() {
			list.retain(|weak| weak.strong_count() > 0);
			let live = list.len();
			list.reserve(live.max(1));
		}
		list.push(Arc::downgrade(&frontier));
		frontier
	}

	/// Weigh the old route at its own edge, then start at exactly what the
	/// replacement already holds. No retired route or replay contributes twice.
	pub(crate) fn follow(&self, produced: Option<Produced>) {
		let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(state) = state.as_mut() else { return };
		state.sample(kio::clock::now(), &self.counters.publisher.lag);
		state.at_ack = None;
		state.source = produced.inspect(|produced| {
			let progress = produced.read();
			state.sampled = progress.bytes;
			state.acked = state.acked.or(progress.timeline.newest);
		});
	}

	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn ack(&self, group: u64, time: Timestamp) {
		let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(state) = state.as_mut() else { return };
		if time.scale().is_some() {
			Edge { group, time }.advance(&mut state.acked);
		}
		state.at_ack = state
			.source
			.as_ref()
			.map(|produced| produced.0.bytes.load(Ordering::Acquire));
		state.since = kio::clock::now();
		state.stalled = Duration::ZERO;
	}

	/// Late ACKs can still settle the bill, but never change the lag at close.
	pub(super) fn close(&self) {
		let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(mut state) = state.take() {
			state.sample(kio::clock::now(), &self.counters.publisher.lag);
		}
	}

	fn sample(&self, now: Instant) {
		if let Some(state) = self.state.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
			state.sample(now, &self.counters.publisher.lag);
		}
	}
}

#[cfg(test)]
mod test;
