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
	assert_eq!(skipped.lowest(), Some(1));

	assert!(
		skipped.widened(&Budget::uniform(NARROW)).is_empty(),
		"the same budget reverses nothing"
	);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE)), vec![1..=2]);
	assert!(
		skipped.widened(&Budget::uniform(WIDE)).is_empty(),
		"a run judged at the budget stays"
	);
	assert_eq!(skipped.lowest(), Some(1), "a widened run stays until it is handed out");
	// Rejudged under WIDE, the widened run now merges with the run already judged there.
	assert_eq!(skipped.widened(&Budget::uniform(WIDE * 2)), vec![1..=2, 4..=4]);
	skipped.remove(1);
	skipped.remove(2);
	assert_eq!(skipped.lowest(), Some(4));
}

#[test]
fn a_hand_out_splits_a_run() {
	let mut skipped = Skipped::default();
	for key in 3..=5 {
		skipped.insert(key, NARROW);
	}
	skipped.remove(4);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE)), vec![3..=3, 5..=5]);
}

#[test]
fn prune_drops_runs_with_nothing_cached() {
	let mut skipped = Skipped::default();
	for key in [1, 3, 5, 7] {
		skipped.insert(key, NARROW);
	}
	// The lowest runs go until one still holds a group.
	skipped.prune(4, |run| *run.start() < 3);
	assert_eq!(skipped.lowest(), Some(3));
	assert_eq!(skipped.runs(), 3);

	// More runs than twice the cache prunes every one that holds nothing.
	skipped.prune(0, |run| *run.start() != 5);
	assert_eq!(skipped.widened(&Budget::uniform(WIDE)), vec![5..=5]);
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
	skipped.prune(3, |run| *run.start() < 20);
	skipped.release(u64::MAX);
	let released: Vec<_> = skipped.take_released().into_iter().collect();
	assert_eq!(
		released,
		[10..=10, 20..=20, u64::MAX..=u64::MAX],
		"never-skipped 25 is not"
	);
	assert!(skipped.take_released().is_empty(), "taken once");
	assert_eq!(skipped.lowest(), Some(30));
}
