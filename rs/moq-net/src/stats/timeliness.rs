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

/// A track whose frames last arrived further apart than this is sparse, as a data or
/// telemetry track is: its frames refresh its broadcast's stall clock but end no stall, so
/// a broadcast of sparse tracks alone counts none.
const SPARSE: Duration = Duration::from_millis(500);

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

/// When one publisher session's broadcast last completed a live timed frame on a track
/// whose feed runs: shared by the broadcast's ingress scope and every track it meters, so a
/// sparse track never reads as a stall while another keeps pace. Any of its tracks' feeds
/// stopping clears it, so a gap spanning one, as when a viewer pauses a track and the relay
/// drops its upstream subscription, is no stall.
#[derive(Clone, Default)]
pub(super) struct Arrivals(Arc<Mutex<Option<Instant>>>);

impl Arrivals {
	fn lock(&self) -> MutexGuard<'_, Option<Instant>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// A frame completed at `now`: whether it ends a gap longer than [`STALL`], which only
	/// a frame of a track that `paced` its frames closer than [`SPARSE`] can.
	fn arrived(&self, now: Instant, paced: bool) -> bool {
		let mut last = self.lock();
		let stalled = paced && last.is_some_and(|last| now.saturating_duration_since(last) > STALL);
		// Frames of different tracks complete on their own tasks, so `now` may run behind.
		if last.is_none_or(|last| now > last) {
			*last = Some(now);
		}
		stalled
	}

	/// A track's feed stopped: the next frame starts a new gap.
	fn clear(&self) {
		*self.lock() = None;
	}
}

/// One live ingress track's timeline, shared by the track and the meters of its live
/// groups, and its broadcast's [`Arrivals`]. Empty (sampling nothing) by default.
#[derive(Clone, Default)]
pub(crate) struct Timing(Option<Arc<(Mutex<Timeliness>, Arrivals)>>);

impl Timing {
	/// A fresh timeline for a track of the broadcast whose arrivals are `broadcast`.
	pub(super) fn new(broadcast: Arrivals) -> Self {
		Self(Some(Arc::new((Default::default(), broadcast))))
	}

	pub(super) fn lock(&self) -> Option<MutexGuard<'_, Timeliness>> {
		self.0
			.as_ref()
			.map(|shared| shared.0.lock().unwrap_or_else(PoisonError::into_inner))
	}

	/// A frame of group `group` at `timestamp` microseconds of media time completed at
	/// `now`: how late it arrived against the track's best pace, and whether it ends a stall
	/// of the broadcast. `None` for an empty timeline, or for history: a frame of a group
	/// older than one whose frame already completed.
	pub(super) fn completed(&self, group: u64, timestamp: u128, now: Instant) -> Option<(Duration, bool)> {
		let (timeliness, broadcast) = &**self.0.as_ref()?;
		let mut timeliness = timeliness.lock().unwrap_or_else(PoisonError::into_inner);
		let (drift, paced) = timeliness.completed(group, timestamp, now)?;
		// Under the timeline's lock, so a feed stopping meanwhile leaves no stale arrival.
		let stalled = !timeliness.stopped && broadcast.arrived(now, paced);
		Some((drift, stalled))
	}

	/// The track's feed stopped, or `!stopped` started again. A frame of a stopped feed still
	/// samples drift as it completes, but is no arrival of the broadcast.
	fn feed(&self, stopped: bool) {
		let Some((timeliness, broadcast)) = self.0.as_deref() else {
			return;
		};
		let mut timeliness = timeliness.lock().unwrap_or_else(PoisonError::into_inner);
		// Only as it stops: a feed long stopped clearing again would hide another track's stall.
		if stopped && !timeliness.stopped {
			broadcast.clear();
		}
		timeliness.stopped = stopped;
	}
}

/// A track's ingress [`Timing`], held by the track from its ingress scope's attach to its
/// release, which stops its feed. Empty by default.
#[derive(Default)]
pub(crate) struct Ingest(Timing);

impl Ingest {
	/// Ingest into `timing`.
	pub(super) fn new(timing: Timing) -> Self {
		Self(timing)
	}

	/// The timeline the track's live groups sample.
	pub(crate) fn timing(&self) -> &Timing {
		&self.0
	}

	/// The track's upstream feed stopped while the track stays, as a relay's cached copy
	/// does once its viewers leave: a gap until it resumes is no stall.
	pub(crate) fn stop(&self) {
		self.0.feed(true);
	}

	/// The track's upstream feed started again.
	pub(crate) fn resume(&self) {
		self.0.feed(false);
	}
}

impl Drop for Ingest {
	fn drop(&mut self) {
		self.stop();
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
	/// The newest group a frame completed in: a frame of an older one is history.
	newest: Option<u64>,
	/// When the track's last frame completed, and how long after the one before it.
	last: Option<(Instant, Duration)>,
	/// The track's feed stopped; see [`Ingest::stop`].
	stopped: bool,
}

impl Timeliness {
	/// A frame of group `group` opened at `timestamp`, in its track's timescale: whether
	/// it falls below the newest timestamp of the group before it. Frames within a group
	/// are not compared: the group already refuses one below its predecessor.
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

	/// A frame of group `group` at `timestamp` microseconds of media time completed at `now`:
	/// how late it arrived against the window's best pace, and whether the track's frames
	/// came closer than [`SPARSE`]. `None` for a frame of a group older than one whose frame
	/// already completed: history, such as a viewer reaching back delivers, which arrives
	/// behind the clock by design, in whatever order, and before or after the answer that
	/// would say so.
	pub(super) fn completed(&mut self, group: u64, timestamp: u128, now: Instant) -> Option<(Duration, bool)> {
		if self.newest.is_some_and(|newest| group < newest) {
			return None;
		}
		self.newest = Some(group);
		let paced = self.last.is_some_and(|(_, gap)| gap < SPARSE);
		let gap = self
			.last
			.map_or(Duration::MAX, |(last, _)| now.saturating_duration_since(last));
		// Groups complete on their own tasks, so `now` may run behind the last frame's.
		if self.last.is_none_or(|(last, _)| now >= last) {
			self.last = Some((now, gap));
		}
		Some((self.drift(timestamp, now), paced))
	}

	/// How late a frame at `timestamp` microseconds of media time completing at `now` arrived
	/// against the window's best pace.
	fn drift(&mut self, timestamp: u128, now: Instant) -> Duration {
		let base = *self.base.get_or_insert(now);
		let arrival = now.saturating_duration_since(base);
		let offset = arrival.as_micros() as i128 - timestamp as i128;
		// Groups complete on their own tasks, so `now` may run behind the newest slot.
		let newest = self.window.back().map_or(0, |&(slot, _)| slot);
		let slot = (arrival.as_secs() / SLOT.as_secs()).max(newest);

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
			let drift = timeliness.drift(media as u128, start.saturating_add(sent + jitter(i)));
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
			timeliness.drift(ms as u128 * 1000, at)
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
		let start = Instant::now();
		let mut stalls = 0;
		// Paused from 10 s to 40 s, then resuming on a timeline re-anchored to real time.
		for ms in (0..10_000).chain(40_000..50_000).step_by(20) {
			let at = start.saturating_add(Duration::from_millis(ms));
			assert_eq!(timeliness.drift(ms as u128 * 1000, at), Duration::ZERO, "{ms} ms");
			stalls += arrivals.arrived(at, true) as u32;
		}
		assert_eq!(stalls, 1);
	}

	#[test]
	fn a_sparse_track_is_no_stall_while_another_keeps_pace() {
		let arrivals = Arrivals::default();
		let start = Instant::now();
		let at = |ms| start.saturating_add(Duration::from_millis(ms));
		let mut stalls = 0;
		for ms in (0..10_000).step_by(40) {
			stalls += arrivals.arrived(at(ms), true) as u32;
			// A data track every 1.3 s, completing on its own task a little behind.
			if ms % 1300 == 0 {
				stalls += arrivals.arrived(at(ms.saturating_sub(5)), false) as u32;
			}
		}
		assert_eq!(stalls, 0);
		assert!(
			arrivals.arrived(at(11_100), true),
			"every track silent for over a second"
		);
	}

	/// A frame the group accepts: whether it regressed.
	fn accept(timeliness: &mut Timeliness, group: u64, timestamp: u64) -> bool {
		let regressed = timeliness.regressed(group, timestamp);
		timeliness.accepted(group, timestamp);
		regressed
	}

	#[test]
	fn a_regression_counts_across_groups() {
		let mut timeliness = Timeliness::default();
		for timestamp in [1000, 1040, 1080, 1120] {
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

	/// A gap spanning any track's feed stopping, as when a viewer pauses it, is no stall,
	/// and a frame of a stopped feed still completing starts none.
	#[test]
	fn a_stopped_feed_starts_a_new_gap() {
		let arrivals = Arrivals::default();
		let start = Instant::now();
		let video = Ingest::new(Timing::new(arrivals.clone()));
		let audio = Ingest::new(Timing::new(arrivals.clone()));
		// Frames every 40 ms from `from` through `to`: whether any ended a stall.
		let paced = |ingest: &Ingest, from: u64, to: u64| {
			(from..=to).step_by(40).fold(false, |stalled, ms| {
				let at = start.saturating_add(Duration::from_millis(ms));
				let (_, ended) = ingest.timing().completed(ms, ms as u128 * 1000, at).unwrap();
				stalled | ended
			})
		};
		assert!(!paced(&video, 0, 400));
		assert!(!paced(&audio, 0, 400));
		video.stop();
		assert!(!paced(&video, 2500, 2600), "a group of the stopped feed still arriving");
		video.resume();
		assert!(!paced(&video, 30_000, 30_400), "the viewer resumes");
		assert!(paced(&video, 32_000, 32_400), "a pause while the feed runs");
		// Audio's feed ends with its track.
		drop(audio);
		assert!(!paced(&video, 34_000, 34_400));
		let audio = Ingest::new(Timing::new(arrivals.clone()));
		assert!(!paced(&audio, 36_000, 36_400));
		video.stop();
		assert!(!paced(&audio, 36_440, 36_800));
		// Video, long stopped, is released during an audio outage, which still counts.
		drop(video);
		assert!(paced(&audio, 39_000, 39_400), "audio paused for 2 s");
	}

	/// A frame of a group older than one whose frame already completed is history, in
	/// whatever order it arrives, and samples nothing.
	#[test]
	fn history_samples_nothing() {
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		let at = |ms| start.saturating_add(Duration::from_millis(ms));
		// A viewer's history, newest group first, overtaking the live feed.
		assert!(timeliness.completed(9, 9_000_000, at(10_000)).is_some());
		assert!(timeliness.completed(3, 3_000_000, at(10_000)).is_none());
		assert!(timeliness.completed(9, 9_100_000, at(10_100)).is_some());
		assert!(timeliness.completed(10, 10_000_000, at(11_000)).is_some());
		assert!(timeliness.completed(9, 9_200_000, at(11_000)).is_none());
	}

	/// A broadcast whose tracks all send less often than [`SPARSE`] counts no stall, however
	/// far apart its frames; a paced track's pause still does.
	#[test]
	fn sparse_tracks_end_no_stall() {
		let arrivals = Arrivals::default();
		let start = Instant::now();
		let telemetry = Ingest::new(Timing::new(arrivals.clone()));
		let video = Ingest::new(Timing::new(arrivals.clone()));
		let frame = |ingest: &Ingest, ms: u64| {
			let at = start.saturating_add(Duration::from_millis(ms));
			let (_, stalled) = ingest.timing().completed(ms, ms as u128 * 1000, at).unwrap();
			stalled
		};
		for ms in (0..30_000).step_by(2500) {
			assert!(!frame(&telemetry, ms), "{ms} ms");
		}
		for ms in (30_000..31_000).step_by(40) {
			frame(&video, ms);
		}
		assert!(frame(&video, 33_000), "video paused for 2 s");
	}

	/// A frame whose group read the clock before another's completed lands in the newest
	/// slot, so the window stays in slot order and expires on time.
	#[test]
	fn a_frame_completing_behind_keeps_the_window_in_order() {
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		let at = |ms| start.saturating_add(Duration::from_millis(ms));
		timeliness.drift(0, at(0));
		timeliness.drift(5_000_000, at(5000));
		timeliness.drift(4_800_000, at(4900));
		let slots: Vec<_> = timeliness.window.iter().map(|&(slot, _)| slot).collect();
		assert!(slots.is_sorted(), "{slots:?}");
	}

	#[test]
	fn the_window_holds_a_slot_per_second() {
		let mut timeliness = Timeliness::default();
		let start = Instant::now();
		// A clock running slow keeps every slot's offset above the one before it.
		for ms in (0..600_000u64).step_by(10) {
			timeliness.drift(ms as u128 * 999, start.saturating_add(Duration::from_millis(ms)));
			assert!(timeliness.window.len() as u64 <= SLOTS + 1);
		}
	}
}
