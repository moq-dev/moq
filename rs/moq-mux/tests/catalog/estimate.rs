use crate::support::estimate::*;
use moq_mux::estimate::*;
use std::time::Duration;

#[derive(serde::Deserialize)]
struct SwitchCase {
	every: u64,
	warm: u64,
	joining: u64,
	replacement: u64,
	learned: u64,
	expected: u64,
}

#[test]
fn switch_during_join_conforms_to_shared_corpus() {
	let case: SwitchCase = serde_json::from_str(include_str!(
		"../../../../doc/concept/audio-jitter/estimator/switch-during-join.json"
	))
	.unwrap();
	let target = || Target::new(Mode::Auto(Duration::ZERO), None);
	let media = |i| Duration::from_millis(i * case.every);
	let mut warm = target();
	for i in 0..case.warm {
		warm.observe(at(i * case.every), media(i));
	}
	let mut joining = target();
	joining.continue_from(&warm);
	for i in 0..case.joining {
		let arrival = at((case.warm + i) * case.every);
		joining.backlog(arrival);
		joining.observe(arrival, media(i));
	}
	let mut replacement = target();
	replacement.continue_from(&joining);
	for i in 0..case.replacement {
		replacement.observe(at((case.warm + case.joining + i) * case.every), media(i));
	}
	assert_eq!(replacement.delay(), Duration::from_millis(case.expected));
	assert_eq!(joining.delay(), Duration::from_millis(case.learned));
}

/// A newest-first replay lands the newer group first, so a backlog given up before
/// anything was observed can land after the first observed frame. The join lasts until
/// it did either way, so the frames held behind it fold nothing.
#[test]
fn holds_a_backlog_skipped_before_the_first_observation_until_the_join_starts() {
	let [plain, early, late] = [None, Some(0), Some(1)].map(|skip| {
		let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
		(0..100)
			.map(|i| {
				if skip == Some(i) {
					target.backlog(at(1000));
				}
				let late = if (5..10).contains(&i) { 200 } else { 0 };
				target.observe(at(500 + i * 20 + late), Duration::from_millis(i * 20));
				target.delay()
			})
			.collect::<Vec<_>>()
	});
	assert_eq!(early, late);
	assert_ne!(late, plain);
}

/// A gap says the path can stop, so it raises even a target still holding its cold start.
#[test]
fn a_gap_before_the_seed_is_spent_raises_the_target() {
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	assert_eq!(target.delay(), Duration::from_millis(40));
	for ms in [0, 30_000, 30_500] {
		target.observe(at(ms), Duration::from_millis(ms));
	}
	assert!(target.delay() > Duration::from_millis(40));
}

/// The #3517 regression, without the corpus: a stale frame then paced audio far
/// ahead of it must not carry the media-time gap into the target.
#[test]
fn a_timestamp_jump_is_not_a_delay() {
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	target.set_frame(Duration::from_millis(20));
	target.observe(at(0), Duration::from_millis(0));
	for i in 0..500 {
		target.observe(at(10 + i * 20), Duration::from_millis(14_500 + i * 20));
	}
	assert_eq!(target.delay(), Duration::from_millis(40));
}

/// A cold estimator has no interval for a silence to stretch, so an end before
/// the first observation must not linger and excuse the first unexplained gap.
#[test]
fn an_end_before_any_observation_is_ignored() {
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	target.set_frame(Duration::from_millis(20));
	target.end();
	for i in 0..500 {
		target.observe(at(50 + i * 20), Duration::from_millis(i * 20));
	}
	let settled = target.delay();
	// The gap folds once the interval after it closes.
	target.observe(at(50 + 500 * 20 + 30_000), Duration::from_millis(500 * 20 + 30_000));
	target.observe(at(50 + 500 * 20 + 30_500), Duration::from_millis(500 * 20 + 30_500));
	assert!(target.delay() > settled);
}

#[test]
fn an_advertised_span_floors_rather_than_adds() {
	let target = Target::new(Mode::Auto(Duration::ZERO), Some(Duration::from_millis(200)));
	// The seed reads 40 ms, under the advertised 200 ms.
	assert_eq!(target.delay(), Duration::from_millis(200));
}

#[test]
fn the_measured_term_is_bounded_by_the_histogram() {
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	target.set_frame(Duration::from_millis(20));
	// A publisher flushing 3 s of media at once, every 3 s: each flush is its own
	// stall, with its first frame later than the last bucket.
	for batch in 0..200 {
		for frame in 0..150 {
			target.observe(at((batch + 1) * 3000), Duration::from_millis(batch * 3000 + frame * 20));
		}
	}
	assert_eq!(target.delay(), Duration::from_millis(2020));
}

#[test]
fn replacement_folds_the_outgoing_stall_but_restarts_media_time() {
	let mut old = Target::new(Mode::Auto(Duration::ZERO), None);
	old.observe(at(0), Duration::from_millis(0));
	old.observe(at(900), Duration::from_millis(100));
	let mut next = Target::new(Mode::Auto(Duration::ZERO), None);
	next.continue_from(&old);
	assert_eq!(next.delay(), Duration::from_millis(820));
	assert!(old.delay() < next.delay());
	// The successor measures a fresh timeline. The old target remains usable.
	next.observe(at(0), Duration::from_millis(0));
	next.observe(at(500), Duration::from_millis(500));
	assert_eq!(next.delay(), Duration::from_millis(820));
	let mut cold = Target::new(Mode::Auto(Duration::ZERO), Some(Duration::from_secs(1)));
	cold.continue_from(&old);
	assert_eq!(cold.delay(), Duration::from_millis(1000));
}
