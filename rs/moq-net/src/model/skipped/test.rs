use super::*;

const NARROW: Duration = Duration::from_secs(1);
const WIDE: Duration = Duration::from_secs(5);

#[test]
fn a_widening_takes_only_the_runs_judged_narrower() {
	let mut skipped = Skipped::default();
	skipped.insert(1, NARROW);
	skipped.insert(2, NARROW);
	skipped.insert(4, WIDE);
	assert_eq!(skipped.runs(), 2);
	assert_eq!(skipped.next_from(0), Some(1));

	assert!(
		skipped.widened(&Budget::uniform(NARROW), None).is_empty(),
		"the same budget reverses nothing"
	);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None), vec![1..=2]);
	assert!(
		skipped.widened(&Budget::uniform(WIDE), None).is_empty(),
		"a run judged at the budget stays"
	);
	assert_eq!(
		skipped.next_from(0),
		Some(1),
		"a widened run stays until it is handed out"
	);
	// Rejudged under WIDE, the widened run now merges with the run already judged there.
	assert_eq!(skipped.widened(&Budget::uniform(WIDE * 2), None), vec![1..=2, 4..=4]);
	skipped.remove(1);
	skipped.remove(2);
	assert_eq!(skipped.next_from(0), Some(4));
}

#[test]
fn a_hand_out_splits_a_run() {
	let mut skipped = Skipped::default();
	for key in 3..=5 {
		skipped.insert(key, NARROW);
	}
	skipped.remove(4);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None), vec![3..=3, 5..=5]);
}

#[test]
fn released_holds_only_what_left_since_the_last_take() {
	let mut skipped = Skipped::default();
	assert!(skipped.take_released().is_empty());
	for key in [10, 20, 30] {
		skipped.insert(key, NARROW);
	}
	skipped.remove(20);
	skipped.remove(25);
	skipped.remove(10);
	skipped.release(u64::MAX);
	let released: Vec<_> = skipped.take_released().into_iter().collect();
	assert_eq!(
		released,
		[10..=10, 20..=20, u64::MAX..=u64::MAX],
		"never-skipped 25 is not"
	);
	assert!(skipped.take_released().is_empty(), "taken once");
	assert_eq!(skipped.next_from(0), Some(30));
}

#[test]
fn a_floor_skip_at_the_bound_comes_back_only_unlimited() {
	let bound = Some(WIDE);
	let mut skipped = Skipped::default();
	skipped.insert_floor(1, WIDE);
	skipped.insert_floor(2, WIDE);
	skipped.insert(4, NARROW);
	skipped.insert(6, WIDE);
	for finite in [WIDE, WIDE * 2] {
		assert!(!skipped.widens(1, finite, bound));
	}
	assert_eq!(
		skipped.widened(&Budget::uniform(WIDE * 2), bound),
		vec![4..=4],
		"none past the bound but an unlimited one, below the floor"
	);
	assert!(skipped.widens(1, Duration::MAX, bound));
	assert!(!skipped.widens(6, Duration::MAX, bound), "judged at the bound already");
	assert_eq!(skipped.widened(&Budget::uniform(Duration::MAX), bound), vec![1..=2]);
	assert!(
		skipped.widened(&Budget::uniform(Duration::MAX), bound).is_empty(),
		"once"
	);
}

#[test]
fn an_upstream_verdict_overwrites_none_held() {
	let mut skipped = Skipped::default();
	skipped.insert(3, NARROW);
	skipped.insert_floor(5, WIDE * 2);
	skipped.insert_gaps(2..=6, WIDE);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None), vec![3..=3]);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE * 2), None), vec![2..=4, 6..=6]);
	assert_eq!(
		skipped.widened(&Budget::uniform(WIDE * 3), None),
		vec![2..=4, 5..=5, 6..=6]
	);

	// Bounded as a reader's own skips are, the lowest going first.
	let mut skipped = Skipped::default();
	for key in 0..2 * MAX_RUNS as u64 {
		skipped.insert_gaps(2 * key..=2 * key, NARROW);
	}
	assert_eq!(skipped.runs(), MAX_RUNS);
	assert_eq!(skipped.next_from(0), Some(2 * MAX_RUNS as u64));
}

/// A front may read on from a copy without the floor, so a wider finite budget offers a floor skip
/// again, and it stays one for an unlimited budget after that.
#[test]
fn a_floor_skip_comes_back_to_a_wider_budget() {
	let bound = Some(WIDE);
	let mut skipped = Skipped::default();
	skipped.insert_floor(1, NARROW);
	for (budget, again) in [(NARROW, 0), (WIDE, 1), (Duration::MAX, 1)] {
		assert_eq!(skipped.widens(1, budget, bound), again > 0, "{budget:?}");
		assert_eq!(
			skipped.widened(&Budget::uniform(budget), bound).len(),
			again,
			"{budget:?}"
		);
		assert!(skipped.widened(&Budget::uniform(budget), bound).is_empty(), "once");
	}
}
