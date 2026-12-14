use super::*;

/// A newest-first replay lands the newer group first, so a backlog given up before
/// anything was observed can land after the first observed frame. The join lasts until
/// it did either way, so the frames held behind it fold nothing.
#[test]
fn holds_a_backlog_skipped_before_the_first_observation_until_the_join_starts() {
	let [plain, early, late] = [None, Some(0), Some(1)].map(|at| {
		let mut target = Target::new(Duration::ZERO, true, None);
		(0..100)
			.map(|i| {
				if at == Some(i) {
					target.backlog(1000.0);
				}
				let late = if (5..10).contains(&i) { 200.0 } else { 0.0 };
				target.observe(500.0 + i as f64 * 20.0 + late, i as f64 * 20.0);
				target.millis()
			})
			.collect::<Vec<_>>()
	});
	assert_eq!(early, late);
	assert_ne!(late, plain);
}

/// The #3517 regression, without the corpus: a stale frame then paced audio far
/// ahead of it must not carry the media-time gap into the target.
#[test]
fn a_timestamp_jump_is_not_a_delay() {
	let mut target = Target::new(Duration::ZERO, true, None);
	target.set_frame(20.0);
	target.observe(0.0, 0.0);
	for i in 0..500 {
		target.observe(10.0 + i as f64 * 20.0, 14_500.0 + i as f64 * 20.0);
	}
	assert_eq!(target.millis(), 40.0);
}

/// A cold estimator has no interval for a silence to stretch, so an end before
/// the first observation must not linger and excuse the first unexplained gap.
#[test]
fn an_end_before_any_observation_is_ignored() {
	let mut target = Target::new(Duration::ZERO, true, None);
	target.set_frame(20.0);
	target.end();
	for i in 0..500 {
		target.observe(50.0 + i as f64 * 20.0, i as f64 * 20.0);
	}
	let settled = target.millis();
	// The gap folds once the interval after it closes.
	target.observe(50.0 + 500.0 * 20.0 + 30_000.0, 500.0 * 20.0 + 30_000.0);
	target.observe(50.0 + 500.0 * 20.0 + 30_500.0, 500.0 * 20.0 + 30_500.0);
	assert!(target.millis() > settled);
}

#[test]
fn an_advertised_span_floors_rather_than_adds() {
	let target = Target::new(Duration::ZERO, true, Some(Duration::from_millis(200)));
	// The prior reads 100 ms, under the advertised 200 ms.
	assert_eq!(target.millis(), 200.0);
}

#[test]
fn the_measured_term_is_bounded_by_the_histogram() {
	let mut target = Target::new(Duration::ZERO, true, None);
	target.set_frame(20.0);
	// A publisher flushing 3 s of media at once, every 3 s: each flush is its own
	// stall, with its first frame later than the last bucket.
	for batch in 0..200 {
		for frame in 0..150 {
			target.observe((batch + 1) as f64 * 3000.0, (batch * 3000 + frame * 20) as f64);
		}
	}
	assert_eq!(target.millis(), BUCKETS as f64 * BUCKET + 20.0);
}

/// The documented scan: the first entry with the smallest key at or before `media`.
fn scan(history: &History, media: f64) -> Option<(f64, f64)> {
	let mut reference: Option<Entry> = None;
	for index in 0..history.len {
		let entry = history.ring[(history.head + index) & (history.ring.len() - 1)];
		if entry.media > media {
			break;
		}
		if reference.is_none_or(|best| entry.key() < best.key()) {
			reference = Some(entry);
		}
	}
	reference.map(|entry| (entry.arrival, entry.media))
}

/// The tree must pick exactly the entry the documented scan would, ties included,
/// since a tied entry with a different `(arrival, media)` rounds the delay differently.
#[test]
fn reference_matches_the_scan() {
	let mut estimator = Estimator::new(0.0);
	let mut seed = 0x9e37_79b9_7f4a_7c15u64;
	for index in 0..400 {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		// Mostly in order, with an occasional reordered frame and a timestamp jump.
		let media = if index % 37 == 0 {
			(index as f64) * 20.0 - 900.0
		} else if index % 89 == 0 {
			(index as f64) * 20.0 + 3000.0
		} else {
			(index as f64) * 20.0
		};
		// Whole milliseconds of jitter tie often; the occasional fraction does not.
		let jitter = if index % 5 == 0 {
			(seed >> 40) as f64 / 1024.0
		} else {
			(seed >> 61) as f64
		};
		estimator.observe((index as f64) * 20.0 + jitter, media);

		let history = &estimator.history;
		for query in [media - 30.0, media - 10.0, media, media + 10.0, media + 1.0e6] {
			let actual = history.reference(query).map(|entry| (entry.arrival, entry.media));
			assert_eq!(actual, scan(history, query), "frame {index}, query {query}");
		}
	}
}

/// A peer choosing a microsecond per frame cannot grow the history without bound,
/// and the full, wrapped ring still answers every prefix.
#[test]
fn the_history_is_capped() {
	let mut estimator = Estimator::new(0.0);
	for index in 0..(MAX_HISTORY + 5000) {
		let media = index as f64 / 1000.0;
		estimator.observe(index as f64 + (index % 7) as f64, media);
		if index % 997 == 0 {
			let history = &estimator.history;
			for query in [media - 3.0, media - 0.5, media] {
				let actual = history.reference(query).map(|entry| (entry.arrival, entry.media));
				assert_eq!(actual, scan(history, query), "frame {index}, query {query}");
			}
		}
	}
	assert_eq!(estimator.history.len, MAX_HISTORY);
	assert_eq!(estimator.history.ring.len(), MAX_HISTORY);
	assert!(estimator.target().is_finite());
}

#[test]
fn replacement_folds_the_outgoing_stall_but_restarts_media_time() {
	let mut old = Target::new(Duration::ZERO, true, None);
	old.observe(0.0, 0.0);
	old.observe(900.0, 100.0);
	let mut next = Target::new(Duration::ZERO, true, None);
	next.continue_from(&old);
	assert_eq!(next.millis(), 820.0);
	assert!(old.millis() < next.millis());
	// The successor measures a fresh timeline. The old target remains usable.
	next.observe(0.0, 0.0);
	next.observe(500.0, 500.0);
	assert_eq!(next.millis(), 820.0);
	let mut cold = Target::new(Duration::ZERO, true, Some(Duration::from_secs(1)));
	cold.continue_from(&old);
	assert_eq!(cold.millis(), 1000.0);
}
