//! Publisher timeliness at ingest: how late each live frame arrives against its own
//! track's clock, where a track's timeline goes backwards, and where a publisher stalls.

use std::{
	collections::{BTreeMap, VecDeque},
	sync::{
		Arc, Mutex, MutexGuard, PoisonError,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::clock::Instant;

/// How far back a track's best pace reaches. A frame's drift is measured against the
/// lowest arrival offset (arrival minus timestamp) of the frames that arrived within
/// this window, so a publisher clock that runs `n` ppm slow reads at most `n` ppm of
/// the window late, and one that runs fast reads on time.
pub const DRIFT_WINDOW: Duration = Duration::from_secs(60);

/// A gap longer than this between two complete frames of one publisher's broadcast, on
/// any of its live timed tracks, is a stall.
pub const STALL: Duration = Duration::from_secs(1);

/// The resolution of [`DRIFT_WINDOW`]: one lowest offset is kept per slot, so a
/// track holds at most a slot per second of the window however fast it sends.
const SLOT: Duration = Duration::from_secs(1);

/// The window in slots: an offset expires once this many slots have started after its own.
const SLOTS: u64 = DRIFT_WINDOW.as_secs() / SLOT.as_secs();

/// How many of a track's latest groups keep their newest timestamp, for comparing a
/// frame against the group before it when groups arrive out of order.
const GROUPS: usize = 4;

/// Number of [`Histogram`] buckets: one below each edge, plus the open top bucket.
const BUCKETS: usize = Histogram::EDGES.len() + 1;

/// A byte-weighted histogram over media time, cumulative like every
/// [`Traffic`](super::Traffic) counter.
///
/// Each bucket counts the bytes whose sampled value fell below its edge in
/// [`Self::EDGES`] and at or above the edge before it; the last bucket is open
/// above the top edge. Buckets only grow, so the difference of two readouts is the
/// byte-weighted distribution over that interval.
///
/// On the wire it is an object keyed by each bucket's upper edge (`"50ms"` ..
/// `"5s"`, then `"inf"`), with empty buckets omitted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "HistogramWire", into = "HistogramWire")]
pub struct Histogram {
	buckets: [u64; BUCKETS],
}

impl Histogram {
	/// The exclusive upper edge of every bucket but the last.
	pub const EDGES: [Duration; 7] = [
		Duration::from_millis(50),
		Duration::from_millis(100),
		Duration::from_millis(250),
		Duration::from_millis(500),
		Duration::from_secs(1),
		Duration::from_secs(2),
		Duration::from_secs(5),
	];

	/// The bucket `value` falls in.
	fn bucket(value: Duration) -> usize {
		Self::EDGES.partition_point(|edge| *edge <= value)
	}

	/// Bytes per bucket, lowest first; the last is open above the top edge.
	pub fn buckets(&self) -> &[u64] {
		&self.buckets
	}

	/// Total bytes across every bucket, saturating.
	pub fn total(&self) -> u64 {
		self.buckets.iter().fold(0, |sum, bucket| sum.saturating_add(*bucket))
	}

	/// True when nothing has been recorded.
	pub fn is_empty(&self) -> bool {
		self.buckets.iter().all(|bucket| *bucket == 0)
	}

	/// Fold another readout into this one, bucket by bucket, saturating.
	pub fn add(&mut self, other: &Histogram) {
		for (bucket, other) in self.buckets.iter_mut().zip(other.buckets) {
			*bucket = bucket.saturating_add(other);
		}
	}
}

/// The wire shape of a [`Histogram`]: one key per bucket, named by its upper edge.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct HistogramWire {
	#[serde(rename = "50ms", skip_serializing_if = "super::is_zero")]
	b50ms: u64,
	#[serde(rename = "100ms", skip_serializing_if = "super::is_zero")]
	b100ms: u64,
	#[serde(rename = "250ms", skip_serializing_if = "super::is_zero")]
	b250ms: u64,
	#[serde(rename = "500ms", skip_serializing_if = "super::is_zero")]
	b500ms: u64,
	#[serde(rename = "1s", skip_serializing_if = "super::is_zero")]
	b1s: u64,
	#[serde(rename = "2s", skip_serializing_if = "super::is_zero")]
	b2s: u64,
	#[serde(rename = "5s", skip_serializing_if = "super::is_zero")]
	b5s: u64,
	#[serde(rename = "inf", skip_serializing_if = "super::is_zero")]
	inf: u64,
}

impl From<HistogramWire> for Histogram {
	fn from(w: HistogramWire) -> Self {
		Self {
			buckets: [w.b50ms, w.b100ms, w.b250ms, w.b500ms, w.b1s, w.b2s, w.b5s, w.inf],
		}
	}
}

impl From<Histogram> for HistogramWire {
	fn from(h: Histogram) -> Self {
		let [b50ms, b100ms, b250ms, b500ms, b1s, b2s, b5s, inf] = h.buckets;
		Self {
			b50ms,
			b100ms,
			b250ms,
			b500ms,
			b1s,
			b2s,
			b5s,
			inf,
		}
	}
}

/// Atomic backing for one [`Histogram`] readout.
#[derive(Default, Debug)]
pub(super) struct HistogramCounters {
	buckets: [AtomicU64; BUCKETS],
}

impl HistogramCounters {
	pub(super) fn record(&self, value: Duration, weight: u64) {
		if weight > 0 {
			self.buckets[Histogram::bucket(value)].fetch_add(weight, Ordering::Relaxed);
		}
	}

	pub(super) fn snapshot(&self) -> Histogram {
		Histogram {
			buckets: std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed)),
		}
	}
}

/// When one publisher session's broadcast last completed a live timed frame, on any of
/// its tracks, and how many of its tracks ingest now: shared by the broadcast's ingress
/// scope and every track it meters, so a sparse track never reads as a stall while
/// another keeps pace. A gap while none ingests, as when a relay between viewers drops
/// its upstream subscriptions, is no stall.
#[derive(Clone, Default)]
pub(super) struct Arrivals(Arc<Mutex<Arrived>>);

#[derive(Default)]
struct Arrived {
	last: Option<Instant>,
	ingesting: usize,
}

impl Arrivals {
	fn lock(&self) -> MutexGuard<'_, Arrived> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// A frame completed at `now`: whether it ends a gap longer than [`STALL`]. One completing
	/// while no track ingests, of a group still arriving as its track was released, starts none.
	pub(super) fn arrived(&self, now: Instant) -> bool {
		let mut arrived = self.lock();
		if arrived.ingesting == 0 {
			return false;
		}
		let stalled = arrived
			.last
			.is_some_and(|last| now.saturating_duration_since(last) > STALL);
		// Frames of different tracks complete on their own tasks, so `now` may run behind.
		if arrived.last.is_none_or(|last| now > last) {
			arrived.last = Some(now);
		}
		stalled
	}

	/// One more track of the broadcast ingests, until the guard drops.
	fn ingest(&self) -> Ingesting {
		self.lock().ingesting += 1;
		Ingesting(Some(self.clone()))
	}
}

/// One track of a broadcast ingesting, from its ingress scope's attach to its release.
/// Once none does, the broadcast's next frame starts a new gap. Empty by default.
#[derive(Default)]
pub(crate) struct Ingesting(Option<Arrivals>);

impl Drop for Ingesting {
	fn drop(&mut self) {
		let Some(arrivals) = &self.0 else {
			return;
		};
		let mut arrived = arrivals.lock();
		arrived.ingesting -= 1;
		if arrived.ingesting == 0 {
			arrived.last = None;
		}
	}
}

/// One live ingress track's timeline, shared by the meters of its live groups, and its
/// broadcast's [`Arrivals`]. Empty (sampling nothing) by default.
#[derive(Clone, Default)]
pub(crate) struct Timing(Option<Arc<(Mutex<Timeliness>, Arrivals)>>);

impl Timing {
	/// A fresh timeline for a track of the broadcast whose arrivals are `broadcast`.
	pub(super) fn new(broadcast: Arrivals) -> Self {
		Self(Some(Arc::new((Default::default(), broadcast))))
	}

	pub(super) fn lock(&self) -> Option<std::sync::MutexGuard<'_, Timeliness>> {
		self.0
			.as_ref()
			.map(|shared| shared.0.lock().unwrap_or_else(PoisonError::into_inner))
	}

	pub(super) fn broadcast(&self) -> Option<&Arrivals> {
		self.0.as_ref().map(|shared| &shared.1)
	}

	/// The track this timeline belongs to ingests, until the guard drops: held by the
	/// track, not by its groups, which a cache keeps after the track stops.
	pub(crate) fn ingesting(&self) -> Ingesting {
		self.broadcast().map(Arrivals::ingest).unwrap_or_default()
	}
}

/// What one track's timeline has seen: a window of its lowest arrival offsets, and its
/// latest groups' newest timestamps.
#[derive(Default)]
pub(super) struct Timeliness {
	/// The first frame's arrival, which every later arrival counts from.
	base: Option<Instant>,
	/// Per slot of arrival time, oldest first, the lowest offset in microseconds that
	/// arrived in it and still bounds the window: each is below every later one.
	window: VecDeque<(u64, i128)>,
	/// The latest groups by key, each with its newest timestamp in the track's timescale.
	groups: BTreeMap<u64, u64>,
}

impl Timeliness {
	/// A frame of group `group` opened at `timestamp`, in its track's timescale: whether
	/// it falls below the newest timestamp of the group before it. Frames within a group
	/// are not compared, since B-frame reordering makes them non-monotonic there.
	pub(super) fn regressed(&self, group: u64, timestamp: u64) -> bool {
		self.groups
			.range(..group)
			.next_back()
			.is_some_and(|(_, &newest)| timestamp < newest)
	}

	/// A frame of group `group` at `timestamp` that the group accepted: it raises the
	/// group's newest, which a refused frame must not, or it would set the next group's bar.
	pub(super) fn accepted(&mut self, group: u64, timestamp: u64) {
		if let Some(newest) = self.groups.get_mut(&group) {
			*newest = (*newest).max(timestamp);
		} else if self.groups.len() < GROUPS || self.groups.first_key_value().is_some_and(|(&first, _)| first < group) {
			self.groups.insert(group, timestamp);
			if self.groups.len() > GROUPS {
				self.groups.pop_first();
			}
		}
	}

	/// A frame at `timestamp` microseconds of media time completed at `now`: how late it
	/// arrived against the window's best pace.
	pub(super) fn completed(&mut self, timestamp: u128, now: Instant) -> Duration {
		let base = *self.base.get_or_insert(now);
		let arrival = now.saturating_duration_since(base);
		let offset = arrival.as_micros() as i128 - timestamp as i128;
		let slot = arrival.as_secs() / SLOT.as_secs();

		while self.window.front().is_some_and(|&(first, _)| first + SLOTS < slot) {
			self.window.pop_front();
		}
		while self.window.back().is_some_and(|&(_, lowest)| lowest >= offset) {
			self.window.pop_back();
		}
		if self.window.back().is_none_or(|&(last, _)| last != slot) {
			self.window.push_back((slot, offset));
		}
		let lowest = self.window.front().map_or(offset, |&(_, lowest)| lowest);
		Duration::from_micros((offset - lowest).min(u64::MAX as i128) as u64)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A publisher whose clock runs at `ppm` parts per million off real time, sending a
	/// frame every `interval` for `duration`, each arriving `jitter(i)` after it was due.
	fn run(ppm: i64, interval: Duration, duration: Duration, jitter: impl Fn(u64) -> Duration) -> Histogram {
		let counters = HistogramCounters::default();
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		let frames = (duration.as_micros() / interval.as_micros()) as u64;
		for i in 0..frames {
			let sent = interval * i as u32;
			let media = sent.as_micros() as i128 * (1_000_000 + ppm as i128) / 1_000_000;
			let drift = timeliness.completed(media as u128, start.saturating_add(sent + jitter(i)));
			counters.record(drift, 100);
		}
		counters.snapshot()
	}

	#[test]
	fn a_paced_publisher_lands_in_the_lowest_bucket() {
		let jitter = |i: u64| Duration::from_millis(i * 7 % 20);
		let histogram = run(0, Duration::from_millis(20), Duration::from_secs(300), jitter);
		assert_eq!(histogram.buckets()[0], histogram.total());
		assert_eq!(histogram.total(), 15_000 * 100);
	}

	#[test]
	fn a_skewed_clock_stays_in_the_lowest_bucket_over_an_hour() {
		for ppm in [-100, 100] {
			let histogram = run(ppm, Duration::from_millis(40), Duration::from_secs(3600), |_| {
				Duration::ZERO
			});
			assert_eq!(histogram.buckets()[0], histogram.total(), "{ppm} ppm");
		}
	}

	#[test]
	fn a_late_frame_reads_late_and_the_window_reanchors() {
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		let frame = |timeliness: &mut Timeliness, ms: u64, late: u64| {
			let at = start.saturating_add(Duration::from_millis(ms + late));
			timeliness.completed(ms as u128 * 1000, at)
		};
		for ms in (0..10_000).step_by(20) {
			assert_eq!(frame(&mut timeliness, ms, 0), Duration::ZERO);
		}
		assert_eq!(frame(&mut timeliness, 10_000, 300), Duration::from_millis(300));

		// A publisher now steadily 2 s behind its earlier pace reads 2 s late, until the
		// window forgets the earlier pace.
		assert_eq!(frame(&mut timeliness, 10_020, 2000), Duration::from_secs(2));
		let mut drift = Duration::MAX;
		for ms in (10_040..80_000).step_by(20) {
			drift = frame(&mut timeliness, ms, 2000);
		}
		assert_eq!(drift, Duration::ZERO);
	}

	#[test]
	fn a_paused_publisher_records_a_stall_and_no_drift() {
		let mut timeliness = Timeliness::default();
		let arrivals = Arrivals::default();
		let _video = arrivals.ingest();
		let start = Instant::now();
		let mut stalls = 0;
		// Paused from 10 s to 40 s, then resuming on a timeline re-anchored to real time.
		for ms in (0..10_000).chain(40_000..50_000).step_by(20) {
			let at = start.saturating_add(Duration::from_millis(ms));
			assert_eq!(timeliness.completed(ms as u128 * 1000, at), Duration::ZERO, "{ms} ms");
			stalls += arrivals.arrived(at) as u32;
		}
		assert_eq!(stalls, 1);
	}

	#[test]
	fn a_sparse_track_is_no_stall_while_another_keeps_pace() {
		let arrivals = Arrivals::default();
		let (_video, _data) = (arrivals.ingest(), arrivals.ingest());
		let start = Instant::now();
		let at = |ms| start.saturating_add(Duration::from_millis(ms));
		let mut stalls = 0;
		for ms in (0..10_000).step_by(40) {
			stalls += arrivals.arrived(at(ms)) as u32;
			// A data track every 1.3 s, completing on its own task a little behind.
			if ms % 1300 == 0 {
				stalls += arrivals.arrived(at(ms.saturating_sub(5))) as u32;
			}
		}
		assert_eq!(stalls, 0);
		assert!(arrivals.arrived(at(11_100)), "every track silent for over a second");
	}

	/// A frame the group accepts: whether it regressed.
	fn accept(timeliness: &mut Timeliness, group: u64, timestamp: u64) -> bool {
		let regressed = timeliness.regressed(group, timestamp);
		timeliness.accepted(group, timestamp);
		regressed
	}

	#[test]
	fn a_regression_counts_across_groups_but_not_within_one() {
		let mut timeliness = Timeliness::default();
		// Group 1 reorders its frames, as B-frames do.
		for timestamp in [1000, 1080, 1040, 1120, 1100] {
			assert!(!accept(&mut timeliness, 1, timestamp));
		}
		// Group 2 starts past group 1's newest, and group 3 below group 2's.
		assert!(!accept(&mut timeliness, 2, 1200));
		assert!(!accept(&mut timeliness, 2, 1300));
		assert!(accept(&mut timeliness, 3, 1250));
		// A late frame of an earlier group compares only with the group before it.
		assert!(!accept(&mut timeliness, 1, 1110));
		assert!(accept(&mut timeliness, 2, 1050));
	}

	#[test]
	fn only_the_latest_groups_are_kept() {
		let mut timeliness = Timeliness::default();
		for group in 0..100 {
			accept(&mut timeliness, group, group * 100);
		}
		assert_eq!(timeliness.groups.len(), GROUPS);
		// A group older than every one kept has no known predecessor.
		assert!(!accept(&mut timeliness, 10, 0));
		assert_eq!(timeliness.groups.len(), GROUPS);
	}

	#[test]
	fn a_refused_frame_sets_no_bar_for_the_next_group() {
		let mut timeliness = Timeliness::default();
		accept(&mut timeliness, 1, 1000);
		// Group 1's far-future frame is refused, so it counts against group 0 alone.
		assert!(!timeliness.regressed(1, 90_000));
		assert!(!accept(&mut timeliness, 2, 1040));
	}

	#[test]
	fn a_gap_while_no_track_ingests_is_no_stall() {
		let arrivals = Arrivals::default();
		let start = Instant::now();
		let at = |ms| start.saturating_add(Duration::from_millis(ms));
		let video = arrivals.ingest();
		let captions = arrivals.ingest();
		assert!(!arrivals.arrived(at(0)));
		drop(video);
		assert!(arrivals.arrived(at(2000)), "a track still ingests");
		drop(captions);
		// A group still arriving as its track is released completes after.
		assert!(!arrivals.arrived(at(2500)));
		// The relay resubscribes a minute later, for a new viewer.
		let _video = Timing::new(arrivals.clone()).ingesting();
		assert!(!arrivals.arrived(at(62_000)));
		assert!(arrivals.arrived(at(64_000)));
	}

	#[test]
	fn the_window_holds_a_slot_per_second() {
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		// A clock running slow keeps every slot's offset above the one before it.
		for ms in (0..600_000u64).step_by(10) {
			timeliness.completed(ms as u128 * 999, start.saturating_add(Duration::from_millis(ms)));
			assert!(timeliness.window.len() as u64 <= SLOTS + 1);
		}
	}
}
