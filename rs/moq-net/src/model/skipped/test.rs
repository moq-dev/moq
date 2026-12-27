use super::*;

const NARROW: Duration = Duration::from_secs(1);
const WIDE: Duration = Duration::from_secs(5);
/// The floor of a cache that holds every group under it from a finite budget.
const FLOOR: u64 = 100;

#[test]
fn a_widening_takes_only_the_runs_judged_narrower() {
	let mut skipped = Skipped::default();
	skipped.insert(1, NARROW);
	skipped.insert(2, NARROW);
	skipped.insert(4, WIDE);
	assert_eq!(skipped.runs(), 2);
	assert_eq!(skipped.next_from(0), Some(1));

	assert!(
		skipped.widened(&Budget::uniform(NARROW), None, 0).is_empty(),
		"the same budget reverses nothing"
	);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None, 0), vec![1..=2]);
	assert!(
		skipped.widened(&Budget::uniform(WIDE), None, 0).is_empty(),
		"a run judged at the budget stays"
	);
	assert_eq!(
		skipped.next_from(0),
		Some(1),
		"a widened run stays until it is handed out"
	);
	// Rejudged under WIDE, the widened run now merges with the run already judged there.
	assert_eq!(skipped.widened(&Budget::uniform(WIDE * 2), None, 0), vec![1..=2, 4..=4]);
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
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None, 0), vec![3..=3, 5..=5]);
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
		assert!(!skipped.widens(1, finite, bound, FLOOR));
	}
	assert_eq!(
		skipped.widened(&Budget::uniform(WIDE * 2), bound, FLOOR),
		vec![4..=4],
		"none past the bound but an unlimited one, below the floor"
	);
	assert!(skipped.widens(1, Duration::MAX, bound, FLOOR));
	assert!(
		!skipped.widens(6, Duration::MAX, bound, FLOOR),
		"judged at the bound already"
	);
	assert_eq!(
		skipped.widened(&Budget::uniform(Duration::MAX), bound, FLOOR),
		vec![1..=2]
	);
	assert!(
		skipped
			.widened(&Budget::uniform(Duration::MAX), bound, FLOOR)
			.is_empty(),
		"once"
	);
}

#[test]
fn an_upstream_verdict_overwrites_none_narrower() {
	let mut skipped = Skipped::default();
	skipped.insert(3, NARROW);
	skipped.insert_floor(5, WIDE * 2);
	skipped.insert_narrower(2..=6, WIDE);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None, FLOOR), vec![3..=3]);
	assert_eq!(
		skipped.widened(&Budget::uniform(WIDE * 2), None, FLOOR),
		vec![2..=4, 6..=6],
		"the floor still holds 5"
	);
	assert!(
		skipped.widens(5, Duration::MAX, Some(WIDE), FLOOR),
		"still below the floor, whatever the bound"
	);

	// What an earlier widening left is as wide as it went, until a fold under less gives it up again.
	let mut skipped = Skipped::default();
	skipped.insert_narrower(2..=6, NARROW);
	for _ in 0..2 {
		assert_eq!(skipped.widened(&Budget::uniform(Duration::MAX), None, 0), vec![2..=6]);
		assert!(
			skipped.widened(&Budget::uniform(Duration::MAX), None, 0).is_empty(),
			"once"
		);
		skipped.insert_narrower(1..=4, NARROW);
		assert_eq!(
			skipped.widened(&Budget::uniform(WIDE), None, 0),
			vec![1..=4],
			"only those"
		);
		skipped.insert_narrower(1..=6, NARROW);
		skipped.remove(1);
	}

	// Bounded as a reader's own skips are, the lowest going first.
	let mut skipped = Skipped::default();
	for key in 0..2 * MAX_RUNS as u64 {
		skipped.insert_narrower(2 * key..=2 * key, NARROW);
	}
	assert_eq!(skipped.runs(), MAX_RUNS);
	assert_eq!(skipped.next_from(0), Some(2 * MAX_RUNS as u64));
}

/// What the floor of one cache skipped comes back to a wider finite budget only where the cache now
/// read has no floor over it, and to an unlimited one wherever. Beside it, what the budget alone
/// skipped comes back to any wider one.
#[test]
fn a_floor_skip_comes_back_to_a_wider_budget_off_the_floor() {
	let skipped = || {
		let mut skipped = Skipped::default();
		for key in 1..=4 {
			skipped.insert_floor(key, NARROW);
		}
		skipped.insert(6, NARROW);
		skipped
	};
	for bound in [None, Some(WIDE), Some(WIDE * 4)] {
		for (floor, off) in [(FLOOR, vec![6]), (3, vec![3, 4, 6]), (0, vec![1, 2, 3, 4, 6])] {
			let case = format!("bound={bound:?} floor={floor}");
			let mut skipped = skipped();
			let again = |skipped: &mut Skipped, budget| {
				let widens: Vec<_> = (0..8)
					.filter(|key| skipped.widens(*key, budget, bound, floor))
					.collect();
				let widened = skipped.widened(&Budget::uniform(budget), bound, floor);
				let keys: Vec<_> = widened.into_iter().flatten().collect();
				assert_eq!(keys, widens, "{case}: {budget:?}");
				let again = skipped.widened(&Budget::uniform(budget), bound, floor);
				assert!(again.is_empty(), "{case}: {budget:?}: once");
				keys
			};
			assert!(again(&mut skipped, NARROW).is_empty(), "{case}: no wider");
			assert_eq!(again(&mut skipped, WIDE), off, "{case}: wider");
			let held: Vec<_> = (1..floor.min(5)).collect();
			let want = match bound {
				// Judged at the bound already, but for what the floor held.
				Some(WIDE) => held,
				_ => vec![1, 2, 3, 4, 6],
			};
			assert_eq!(again(&mut skipped, Duration::MAX), want, "{case}: unlimited");
		}
	}
}

/// What the floor holds brings no scan of the runs at each poll of a wider finite budget.
#[test]
fn what_the_floor_holds_brings_no_scan() {
	let mut skipped = Skipped::default();
	skipped.insert_floor(1, NARROW);
	skipped.insert(6, NARROW);
	let may = |skipped: &Skipped| skipped.0.as_ref().unwrap().may_widen(WIDE, None, FLOOR);
	assert!(may(&skipped));
	assert_eq!(skipped.widened(&Budget::uniform(WIDE), None, FLOOR), vec![6..=6]);
	assert!(!may(&skipped));
}
