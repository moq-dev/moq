//! Cumulative per-rendition counters behind a publisher's stats and a viewer's feedback.
//!
//! Each track bumps its own atomics as it writes or reads a frame, so counting takes no lock. A
//! reporter reads the whole set about once a second through the [`Registry`] the tracks enrolled in:
//! the catalog [`Producer`](crate::catalog::Producer) for what a publisher writes, the export
//! [`Source`](crate::Source) for what a viewer reads.

use kio::clock::Wall;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// What one published track has written.
#[derive(Default)]
pub(crate) struct Sent {
	frames: AtomicU64,
	bytes: AtomicU64,
	keyframes: AtomicU64,
	skipped: AtomicU64,
	/// The encoder's latest target, in bits per second, or zero before one is reported.
	bitrate: AtomicU64,
}

impl Sent {
	/// Count `frames` media frames carrying `bytes` of payload, `keyframes` of them keyframes.
	pub(crate) fn add(&self, frames: u64, bytes: usize, keyframes: u64) {
		self.frames.fetch_add(frames, Relaxed);
		self.bytes.fetch_add(bytes as u64, Relaxed);
		self.keyframes.fetch_add(keyframes, Relaxed);
	}

	/// Count `frames` frames the source produced but never sent.
	pub(crate) fn skip(&self, frames: u64) {
		self.skipped.fetch_add(frames, Relaxed);
	}

	/// Record the encoder's latest target bitrate.
	pub(crate) fn target(&self, bitrate: moq_net::bandwidth::Rate) {
		self.bitrate.store(bitrate.as_bps(), Relaxed);
	}

	fn report(&self) -> hang::stats::Rendition {
		let mut report = hang::stats::Rendition::default();
		report.frames = self.frames.load(Relaxed);
		report.bytes = self.bytes.load(Relaxed);
		report.keyframes = self.keyframes.load(Relaxed);
		report.skipped = self.skipped.load(Relaxed);
		report.bitrate = Some(self.bitrate.load(Relaxed)).filter(|&bitrate| bitrate != 0);
		report
	}
}

/// What one exported track has read.
#[derive(Debug, Default)]
pub struct Received {
	frames: AtomicU64,
	bytes: AtomicU64,
	decoded: AtomicU64,
	late: AtomicU64,
	errors: AtomicU64,
	underruns: AtomicU64,
	video_stalls: Mutex<Stalls>,
	/// The latest frame's media timestamp, in microseconds.
	timestamp: AtomicU64,
	/// When the latest frame arrived, in milliseconds since the Unix epoch, or zero before the first.
	wall: AtomicU64,
}

#[derive(Debug, Default)]
struct Stalls {
	count: u64,
	duration: Duration,
	start: Option<kio::clock::Instant>,
}

impl Received {
	/// Count one frame of `bytes` payload at media `timestamp`, arriving now.
	pub fn frame(&self, timestamp: moq_net::Timestamp, bytes: usize) {
		self.frames.fetch_add(1, Relaxed);
		self.bytes.fetch_add(bytes as u64, Relaxed);
		if let Some(wall) = crate::clock::host_wall() {
			self.arrive(timestamp, wall);
		}
	}

	/// Fold in what a reader counted on its own since its previous fold, such as an audio decoder
	/// and its sink: `delta`'s counters add to these, and its arrival, when it has one, becomes the
	/// newest.
	pub fn add(&self, delta: &hang::echo::Rendition) {
		self.frames.fetch_add(delta.frames, Relaxed);
		self.bytes.fetch_add(delta.bytes, Relaxed);
		self.decoded.fetch_add(delta.decoded, Relaxed);
		self.late.fetch_add(delta.late, Relaxed);
		self.errors.fetch_add(delta.errors, Relaxed);
		self.underruns.fetch_add(delta.underruns, Relaxed);
		if delta.stalls != 0 || !delta.stalled.is_zero() {
			let mut stalls = self.video_stalls.lock().unwrap();
			stalls.count += delta.stalls;
			stalls.duration += delta.stalled;
		}
		if let Some(arrival) = &delta.arrival
			&& crate::clock::encodable(arrival.wall)
		{
			self.arrive(arrival.timestamp, arrival.wall);
		}
	}

	/// Record media `timestamp` as the newest, arriving at `wall`. A clock before the MoQ epoch has
	/// no wire encoding, so the caller never passes one, and a scale-less track's unscaled key,
	/// which has no media time, is never recorded.
	fn arrive(&self, timestamp: moq_net::Timestamp, wall: Wall) {
		let Ok(micros) = timestamp.as_micros() else {
			return;
		};
		let wall = wall
			.checked_duration_since(Wall::UNIX_EPOCH)
			.map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0));
		let micros = u64::try_from(micros).unwrap_or(u64::MAX);
		self.timestamp.store(micros, Relaxed);
		self.wall.store(wall, Relaxed);
	}

	/// Count a picture or audio packet successfully decoded.
	pub fn decoded(&self) {
		self.decoded.fetch_add(1, Relaxed);
	}

	/// Count a decoder failure.
	pub fn error(&self) {
		self.errors.fetch_add(1, Relaxed);
	}

	/// Count frames discarded because they were too late for presentation.
	pub fn late(&self, count: u64) {
		self.late.fetch_add(count, Relaxed);
	}

	/// Record the start of a video playout stall.
	pub fn stall(&self, at: kio::clock::Instant) {
		let mut stalls = self.video_stalls.lock().unwrap();
		if stalls.start.is_none() {
			stalls.start = Some(at);
			stalls.count += 1;
		}
	}

	/// End a video playout stall when a picture appears or playback stops.
	pub fn resume(&self) {
		let mut stalls = self.video_stalls.lock().unwrap();
		if let Some(start) = stalls.start.take() {
			stalls.duration += start.elapsed();
		}
	}

	/// Read this rendition's cumulative counters and newest arrival.
	pub fn stats(&self) -> hang::echo::Rendition {
		let mut report = hang::echo::Rendition::default();
		report.underruns = self.underruns.load(Relaxed);
		let stalls = self.video_stalls.lock().unwrap();
		report.stalls = stalls.count;
		report.stalled = stalls.duration + stalls.start.map_or(Duration::ZERO, |start| start.elapsed());
		report.decoded = self.decoded.load(Relaxed);
		report.errors = self.errors.load(Relaxed);
		report.late = self.late.load(Relaxed);
		report.frames = self.frames.load(Relaxed);
		report.bytes = self.bytes.load(Relaxed);
		// The pair is read without a lock, so it may straddle two consecutive frames: off by one
		// frame interval at most, which no latency reading resolves.
		let wall = self.wall.load(Relaxed);
		if wall != 0
			&& let Ok(timestamp) = moq_net::Timestamp::from_micros(self.timestamp.load(Relaxed))
		{
			let wall = Wall::UNIX_EPOCH + Duration::from_millis(wall);
			report.arrival = Some(hang::echo::Arrival::new(timestamp, wall));
		}
		report
	}
}

/// The most rendition IDs a registry keeps, so that a remote catalog that keeps renaming its
/// renditions cannot grow it, and each report, without bound.
const MAX_ENTRIES: usize = 1024;

/// Counters keyed by rendition ID, shared by the tracks that bump them and the reporter that reads
/// them.
pub(crate) struct Registry<T> {
	entries: Mutex<BTreeMap<String, Arc<T>>>,
	/// Whether a name has gone unreported because every entry was live, which is logged once.
	full: AtomicBool,
}

impl<T> Default for Registry<T> {
	fn default() -> Self {
		Self {
			entries: Mutex::default(),
			full: AtomicBool::new(false),
		}
	}
}

impl<T: Default> Registry<T> {
	/// The counters for `name`, continuing those of an earlier track under that name. At
	/// [`MAX_ENTRIES`] names, one that no track still counts into makes way; with every one live, a
	/// new name counts into counters no report reads.
	pub(crate) fn track(&self, name: &str) -> Arc<T> {
		let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(counters) = entries.get(name) {
			return counters.clone();
		}
		if entries.len() >= MAX_ENTRIES {
			// Each track holds its counters for as long as it runs, so the registry's is the last.
			// Only one makes way, so the other ended renditions keep their final counts.
			let ended = entries
				.iter()
				.find(|(_, counters)| Arc::strong_count(counters) == 1)
				.map(|(ended, _)| ended.clone());
			let Some(ended) = ended else {
				if !self.full.swap(true, Relaxed) {
					tracing::warn!(
						name,
						limit = MAX_ENTRIES,
						"every reported rendition is live; not reporting more"
					);
				}
				return Arc::default();
			};
			entries.remove(&ended);
		}
		entries.entry(name.to_string()).or_default().clone()
	}

	/// Read every entry. A track that ended keeps its final counts until the registry fills, as the
	/// catalog a finished import leaves up still lists it.
	fn report<R>(&self, read: impl Fn(&T) -> R) -> BTreeMap<String, R> {
		let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
		entries
			.iter()
			.map(|(name, counters)| (name.clone(), read(counters)))
			.collect()
	}
}

impl Registry<Sent> {
	/// Read under the lock so an Arc clone cannot make an ended track look live to eviction.
	pub(crate) fn get(&self, name: &str) -> Option<hang::stats::Rendition> {
		let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
		entries.get(name).map(|sent| sent.report())
	}

	/// What each enrolled track has written.
	pub(crate) fn sent(&self) -> BTreeMap<String, hang::stats::Rendition> {
		self.report(Sent::report)
	}
}

impl Registry<Received> {
	/// What each enrolled track has read.
	pub(crate) fn received(&self) -> BTreeMap<String, hang::echo::Rendition> {
		self.report(Received::stats)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_ended_track_keeps_its_final_counts() {
		let registry = Registry::<Sent>::default();
		let track = registry.track("video");
		track.add(3, 300, 1);
		drop(track);

		for _ in 0..2 {
			let report = registry.sent();
			assert_eq!(report["video"].frames, 3);
			assert_eq!(report["video"].bytes, 300);
			assert_eq!(report["video"].keyframes, 1);
		}
	}

	/// An encoder's skips accumulate, and its target is the latest one set: none until then.
	#[test]
	fn an_encoder_reports_skips_and_its_latest_target() {
		let registry = Registry::<Sent>::default();
		let track = registry.track("video");
		assert_eq!(registry.sent()["video"].bitrate, None);

		track.skip(2);
		track.skip(1);
		track.target(moq_net::bandwidth::Rate::from_bps(2_000_000));
		track.target(moq_net::bandwidth::Rate::from_bps(1_500_000));
		let report = &registry.sent()["video"];
		assert_eq!(report.skipped, 3);
		assert_eq!(report.bitrate, Some(1_500_000));
	}

	#[test]
	fn a_returning_track_continues_its_counts() {
		let registry = Registry::<Sent>::default();
		registry.track("video").add(2, 20, 0);
		registry.track("video").add(1, 10, 0);
		assert_eq!(registry.sent()["video"].frames, 3);
		assert_eq!(registry.sent()["video"].bytes, 30);
	}

	/// With every entry live a new name goes unreported and a known one still counts; once the
	/// tracks end, a new name takes their place.
	#[test]
	fn renditions_past_the_cap_replace_ended_ones() {
		let registry = Registry::<Sent>::default();
		let live: Vec<_> = (0..MAX_ENTRIES).map(|n| registry.track(&format!("r{n}"))).collect();
		for counters in &live {
			counters.add(1, 1, 0);
		}
		registry.track("late").add(1, 1, 0);
		let report = registry.sent();
		assert_eq!(report.len(), MAX_ENTRIES);
		assert!(!report.contains_key("late"));

		registry.track("r0").add(1, 1, 0);
		assert_eq!(registry.sent()["r0"].frames, 2);

		drop(live);
		registry.track("late").add(1, 1, 0);
		let report = registry.sent();
		assert_eq!(report.len(), MAX_ENTRIES);
		assert_eq!(report["late"].frames, 1);
	}

	/// A new name past the cap evicts one ended rendition, so the rest keep their final counts and
	/// a returning one continues them.
	#[test]
	fn a_new_rendition_evicts_only_one_ended() {
		let registry = Registry::<Sent>::default();
		let live = registry.track("live");
		for n in 1..MAX_ENTRIES {
			registry.track(&format!("r{n}")).add(1, 1, 0);
		}

		registry.track("late").add(1, 1, 0);
		let report = registry.sent();
		assert_eq!(report.len(), MAX_ENTRIES);
		assert!(report.contains_key("live"));
		assert!(report.contains_key("late"));
		let kept = (1..MAX_ENTRIES)
			.filter(|n| report.contains_key(&format!("r{n}")))
			.count();
		assert_eq!(kept, MAX_ENTRIES - 2);

		let returning = (1..MAX_ENTRIES)
			.map(|n| format!("r{n}"))
			.find(|name| report.contains_key(name))
			.unwrap();
		registry.track(&returning).add(1, 1, 0);
		assert_eq!(registry.sent()[&returning].frames, 2);
		drop(live);
	}

	#[kio::test]
	async fn arrival_pairs_the_latest_timestamp_with_its_wall_time() {
		let registry = Registry::<Received>::default();
		let track = registry.track("hd");
		assert_eq!(registry.received()["hd"].arrival, None);

		let wall = Wall::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
		kio::clock::sim::step_wall(wall);
		track.frame(moq_net::Timestamp::from_millis(40).unwrap(), 100);
		track.frame(moq_net::Timestamp::from_millis(80).unwrap(), 50);
		let report = &registry.received()["hd"];
		assert_eq!((report.frames, report.bytes), (2, 150));
		let arrival = report.arrival.as_ref().unwrap();
		assert_eq!(arrival.timestamp.as_millis().unwrap(), 80);
		assert_eq!(arrival.wall, wall);
	}

	/// A host clock before the MoQ epoch has no wire encoding: the frame counts, its arrival doesn't.
	#[kio::test]
	async fn an_unset_host_clock_records_no_arrival() {
		let registry = Registry::<Received>::default();
		let track = registry.track("hd");
		kio::clock::sim::step_wall(Wall::UNIX_EPOCH + Duration::from_secs(86_400));
		track.frame(moq_net::Timestamp::from_millis(40).unwrap(), 100);
		let report = &registry.received()["hd"];
		assert_eq!((report.frames, report.bytes), (1, 100));
		assert_eq!(report.arrival, None);
	}

	/// A reader that counts on its own and folds the deltas in reports what counting each frame
	/// here would, except that an arrival before the MoQ epoch is never recorded.
	#[kio::test]
	async fn folded_deltas_match_counting_each_frame() {
		let wall = Wall::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
		kio::clock::sim::step_wall(wall);
		let first = moq_net::Timestamp::from_millis(40).unwrap();
		let second = moq_net::Timestamp::from_millis(80).unwrap();

		let counted = Received::default();
		counted.frame(first, 100);
		counted.decoded();
		counted.frame(second, 50);
		counted.error();
		counted.late(2);

		let folded = Received::default();
		let mut delta = hang::echo::Rendition::default();
		(delta.frames, delta.bytes, delta.decoded) = (1, 100, 1);
		delta.arrival = Some(hang::echo::Arrival::new(first, wall));
		folded.add(&delta);
		let mut delta = hang::echo::Rendition::default();
		(delta.frames, delta.bytes, delta.errors, delta.late) = (1, 50, 1, 2);
		delta.arrival = Some(hang::echo::Arrival::new(second, wall));
		folded.add(&delta);
		assert_eq!(folded.stats(), counted.stats());

		let mut unset = hang::echo::Rendition::default();
		unset.arrival = Some(hang::echo::Arrival::new(first, Wall::UNIX_EPOCH));
		folded.add(&unset);
		assert_eq!(
			folded.stats(),
			counted.stats(),
			"an arrival before the MoQ epoch is dropped"
		);
	}
}
