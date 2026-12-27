use super::*;

fn runs(delivered: &Delivered) -> Vec<(u64, u64)> {
	delivered.runs.iter().map(|(first, last)| (*first, *last)).collect()
}

#[test]
fn gaps_are_what_no_run_covers() {
	let mut delivered = Delivered::default();
	for key in [2, 4, 5, 9] {
		delivered.insert(key);
	}
	assert_eq!(delivered.gaps(0..12).collect::<Vec<_>>(), [0..2, 3..4, 6..9, 10..12]);
	assert_eq!(delivered.gaps(4..6).next(), None);
	assert_eq!(delivered.gaps(5..11).collect::<Vec<_>>(), [6..9, 10..11]);
	delivered.insert(u64::MAX - 1);
	let gaps: Vec<_> = delivered.gaps(u64::MAX - 2..u64::MAX).collect();
	assert_eq!((gaps.len(), gaps.first()), (1, Some(&(u64::MAX - 2..u64::MAX - 1))));
}

#[test]
fn insert_joins_neighbouring_runs() {
	let mut delivered = Delivered::default();
	assert!(delivered.insert(5));
	assert!(delivered.insert(7));
	assert_eq!(runs(&delivered), [(5, 5), (7, 7)]);
	assert!(delivered.insert(6));
	assert_eq!(runs(&delivered), [(5, 7)]);
	assert!(!delivered.insert(6));
	assert!(delivered.insert(4));
	assert!(delivered.insert(8));
	assert_eq!(runs(&delivered), [(4, 8)]);
	assert!(delivered.contains(4) && delivered.contains(8));
	assert!(!delivered.contains(3) && !delivered.contains(9));
	assert_eq!(delivered.floor(), 0, "a run above a gap is not the prefix");
	assert!(delivered.covers(4..9) && delivered.covers(9..9));
	assert!(!delivered.covers(3..5) && !delivered.covers(8..10));
}

#[test]
fn insert_run_joins_every_run_it_touches() {
	let mut delivered = Delivered::default();
	for key in [2, 5, 6, 9, 14] {
		delivered.insert(key);
	}
	delivered.insert_run(3..5);
	assert_eq!(runs(&delivered), [(2, 6), (9, 9), (14, 14)], "adjacent on both sides");
	delivered.insert_run(8..13);
	assert_eq!(runs(&delivered), [(2, 6), (8, 12), (14, 14)], "a run inside it");
	delivered.insert_run(4..15);
	assert_eq!(runs(&delivered), [(2, 14)], "overlapping several");
	delivered.insert_run(7..7);
	assert_eq!(runs(&delivered), [(2, 14)], "an empty run");
	delivered.insert_run(u64::MAX - 1..u64::MAX);
	assert!(delivered.contains(u64::MAX - 1) && !delivered.contains(u64::MAX));
}

#[test]
fn remove_splits_the_runs_it_cuts() {
	let mut delivered = Delivered::default();
	delivered.insert_run(2..7);
	for key in [9, 12] {
		delivered.insert(key);
	}
	delivered.remove(4..10);
	assert_eq!(runs(&delivered), [(2, 3), (12, 12)], "the tail of one, all of another");
	delivered.insert_run(2..12);
	delivered.remove(5..6);
	assert_eq!(runs(&delivered), [(2, 4), (6, 12)], "the middle of one");
	delivered.remove(13..20);
	delivered.remove(8..8);
	assert_eq!(
		runs(&delivered),
		[(2, 4), (6, 12)],
		"nothing handed out, or nothing at all"
	);
	delivered.insert(u64::MAX - 1);
	delivered.remove(0..u64::MAX);
	assert_eq!(runs(&delivered), []);
}

#[test]
fn the_extremes_are_keys_too() {
	let mut delivered = Delivered::default();
	assert!(delivered.insert(0));
	assert!(delivered.insert(u64::MAX - 1));
	assert!(!delivered.insert(u64::MAX - 1));
	assert_eq!(runs(&delivered), [(0, 0), (u64::MAX - 1, u64::MAX - 1)]);
	delivered.forget_below(u64::MAX);
	assert_eq!(runs(&delivered), [(0, u64::MAX - 1)]);
	assert_eq!(delivered.floor(), u64::MAX);
}

#[test]
fn forget_below_closes_the_gaps_under_the_floor() {
	let mut delivered = Delivered::default();
	for key in [3, 5, 6, 9, 12] {
		delivered.insert(key);
	}
	assert_eq!(delivered.above_gap(), Some(3));
	assert_eq!(delivered.last_before(0), None);
	assert_eq!(delivered.last_before(3), None);
	assert_eq!(delivered.last_before(5), Some(3));
	assert_eq!(delivered.last_before(9), Some(5));
	assert_eq!(delivered.last_before(13), Some(12));
	delivered.forget_below(0);
	assert_eq!(delivered.runs(), 4);

	// A floor at a run's start takes the run along.
	delivered.forget_below(5);
	assert_eq!(runs(&delivered), [(0, 6), (9, 9), (12, 12)]);
	assert_eq!(delivered.above_gap(), Some(9));
	assert!(delivered.contains(4), "below the floor counts as handed out");
	assert_eq!(delivered.floor(), 7);

	// A floor inside a gap keeps the run above it.
	delivered.forget_below(11);
	assert_eq!(runs(&delivered), [(0, 10), (12, 12)]);
	delivered.forget_below(13);
	assert_eq!(runs(&delivered), [(0, 12)]);
	assert_eq!(delivered.above_gap(), None);
}

#[test]
fn count_runs_in_counts_overlapping_runs_up_to_limit() {
	let mut delivered = Delivered::default();
	delivered.insert_run(10..15);
	for key in [20, 22, 24, 26] {
		delivered.insert(key);
	}
	assert_eq!(delivered.count_runs_in(0..10, 4), 0);
	assert_eq!(delivered.count_runs_in(12..14, 4), 1);
	assert_eq!(delivered.count_runs_in(14..21, 4), 2);
	assert_eq!(delivered.count_runs_in(20..30, 2), 2);
	assert_eq!(delivered.count_runs_in(20..30, 10), 4);
	assert_eq!(delivered.count_runs_in(21..22, 4), 0);
	assert_eq!(delivered.count_runs_in(20..20, 4), 0);
	assert_eq!(delivered.count_runs_in(20..30, 0), 0);
}

#[test]
fn a_fold_reopens_only_the_gaps_no_range_judged() {
	let mut delivered = Delivered::default();
	for key in [4, 9] {
		delivered.insert(key);
	}
	// Ranges hold 2..=4 and 6..=7 as the fold closes every gap below 9.
	delivered.fold_below(9, Some(&Cover::new([2..=4, 6..=7])));
	assert_eq!(runs(&delivered), [(0, 9)]);
	assert_eq!(delivered.runs(), 4, "the floor plus three gaps no range held");

	// A range added over 0..=8 owes the gaps folded unjudged, never a hand-out nor what the
	// budget judged.
	delivered.reopen(&Cover::new(std::iter::once(0..=8)));
	assert_eq!(runs(&delivered), [(2, 4), (6, 7), (9, 9)]);
	assert_eq!(delivered.runs(), 3, "nothing left to reopen");

	// Folded while the ranges are still being placed, every gap is unjudged; one handed out or
	// settled since is not reopened.
	delivered.fold_below(10, None);
	delivered.insert_run(0..1);
	delivered.reopen(&Cover::new(std::iter::once(0..=9)));
	assert_eq!(runs(&delivered), [(0, 0), (2, 4), (6, 7), (9, 9)]);

	// Settled for good, nothing below is owed again.
	delivered.fold_below(10, None);
	delivered.settle_below(10);
	delivered.reopen(&Cover::new(std::iter::once(0..=9)));
	assert_eq!(runs(&delivered), [(0, 9)]);
	assert_eq!(delivered.runs(), 1);
}

#[test]
fn a_fold_never_reopens_a_group_handed_out() {
	let mut delivered = Delivered::default();
	// Ranges moving to a fresh group each time, each handed out and folded past by ranges
	// then holding only the live edge.
	for key in (10..100).step_by(10) {
		delivered.insert(key);
		delivered.fold_below(key + 5, Some(&Cover::new(std::iter::once(key + 5..=1000))));
	}
	assert_eq!(delivered.runs(), 11, "the floor and a gap around each hand-out");
	// A range added over all of them owes the gaps alone.
	delivered.reopen(&Cover::new(std::iter::once(0..=1000)));
	let handed: Vec<_> = (10..100).step_by(10).map(|key| (key, key)).collect();
	assert_eq!(runs(&delivered), handed);
	// Folded again while one range holds only a middle gap, only the others come back.
	delivered.fold_below(95, Some(&Cover::new([41..=49, 95..=1000])));
	delivered.reopen(&Cover::new(std::iter::once(0..=1000)));
	assert!(delivered.covers(40..51), "judged by a budget, never owed again");
	assert!((10..100).step_by(10).all(|key| delivered.contains(key)));
	assert!(!delivered.contains(39) && !delivered.contains(51));
}

#[test]
fn a_fold_joins_the_lowest_unjudged_runs_past_the_limit() {
	for placed in [true, false] {
		let mut delivered = Delivered::default();
		let groups = 3 * MAX_RUNS as u64;
		for key in (0..groups).map(|group| group * 2 + 1) {
			delivered.insert(key);
			let live = Cover::new(std::iter::once(key + 1..=u64::MAX - 1));
			delivered.fold_below(key + 1, placed.then_some(&live));
			assert!(delivered.unjudged.len() <= MAX_RUNS);
		}
		// The newest stay exact; nothing never handed out is missed among the oldest.
		let edge = 2 * groups;
		delivered.reopen(&Cover::new(std::iter::once(0..=u64::MAX - 1)));
		assert!((edge - MAX_RUNS as u64 / 2..edge).all(|key| delivered.contains(key) == (key % 2 == 1)));
		assert!((0..edge).step_by(2).all(|key| !delivered.contains(key)));
	}
}

/// [`Delivered::read_at`] names only a group that was handed out and that nothing owes again,
/// against an exact record of both, whatever else was counted as handed out around it.
#[test]
fn read_at_names_only_groups_handed_out() {
	use rand::{RngExt, SeedableRng};
	let mut named = 0;
	for seed in 0..if cfg!(miri) { 4 } else { 500 } {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		let mut delivered = Delivered::default();
		let mut read = std::collections::BTreeSet::new();
		for step in 0..40 {
			let start = rng.random_range(0..40);
			let run = start..start + rng.random_range(1..6);
			match rng.random_range(0..12) {
				0 => delivered.fold_below(start, None),
				1 => delivered.fold_below(start, Some(&Cover::new(std::iter::once(start / 2..=start)))),
				2 => delivered.compact_skip(run),
				3 => delivered.insert_run(run),
				4 => delivered.pass_below(start),
				5 => delivered.settle_below(start),
				6 => {
					read.retain(|key| !run.contains(key));
					delivered.remove(run);
				}
				7 => {
					for held in delivered.reopen(&Cover::new(std::iter::once(start..=run.end))) {
						read.retain(|key| !held.contains(key));
					}
				}
				_ => {
					if delivered.insert(start) {
						read.insert(start);
					}
				}
			}
			for key in 0..50 {
				let Some(at) = delivered.read_at(key) else { continue };
				named += 1;
				assert!(
					at <= key && read.contains(&at),
					"seed {seed}, step {step}: {at} for {key}"
				);
				assert!(delivered.judged(at..at + 1), "seed {seed}, step {step}: {at} is owed");
			}
		}
	}
	assert!(named > 1_000 || cfg!(miri), "named {named}");
}

/// With only gaps closed between groups read, the newest group is still known read, and one read
/// before a closed gap is too.
#[test]
fn read_at_finds_the_group_before_a_closed_gap() {
	let mut delivered = Delivered::default();
	delivered.insert(6);
	assert_eq!([5, 6, 7].map(|key| delivered.read_at(key)), [None, Some(6), Some(6)]);
	delivered.compact_skip(7..10);
	assert_eq!([7, 9].map(|key| delivered.read_at(key)), [Some(6); 2]);

	// An ordered read passes the gap as it hands out the next group.
	let mut delivered = Delivered::default();
	for key in [6, 10] {
		delivered.pass_below(key);
		delivered.insert(key);
	}
	assert_eq!(delivered.read_at(10), Some(10));
	assert_eq!(delivered.read_at(6), None, "one span covers both gaps");
}
