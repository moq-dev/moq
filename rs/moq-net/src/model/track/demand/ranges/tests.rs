use super::super::super::super::subscription::union;
use super::*;
use rand::{RngExt, SeedableRng};

/// A range from the oldest group with an end takes in every one ending before it, so only
/// the furthest end moves the union.
#[test]
fn ranges_from_the_oldest_keep_only_the_furthest_end() {
	let oldest = |end| Range {
		start: Start::Oldest,
		end: Some(end),
		..Range::ALL
	};
	let mut ranges = Ranges::default();
	assert!(ranges.add(oldest(3)));
	assert!(ranges.add(oldest(5)), "a further end moves the union");
	assert!(!ranges.add(oldest(4)), "a nearer one does not");
	assert!(!ranges.add(oldest(5)));
	assert_eq!(ranges.union(), [oldest(5)]);
	assert!(!ranges.remove(oldest(5)), "another holds the furthest end");
	assert!(!ranges.remove(oldest(3)));
	assert!(ranges.remove(oldest(5)), "the furthest end left");
	assert_eq!(ranges.union(), [oldest(4)]);
}

/// Each change reports exactly whether the union moved, and the union matches a full fold
/// of what is held, across a few policies that cover one another in each way.
#[test]
fn incremental_union_matches_a_full_fold() {
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x72616e676573);
	let start = |rng: &mut rand::rngs::StdRng| match rng.random_range(0..10) {
		0 => Start::Oldest,
		1 => Start::Live {
			// One in four with no lag limit.
			min: [None, Some(0), Some(1), Some(2)][rng.random_range(0..4)].map(Duration::from_millis),
			max: [None, Some(Duration::ZERO), Some(Duration::from_millis(5))][rng.random_range(0..3)],
		},
		_ => Start::Time(rng.random_range(0..12)),
	};
	let mut ranges = Ranges::default();
	let mut held: Vec<Range> = Vec::new();
	for step in 0..50_000 {
		let grow = if held.len() < 24 { 0.65 } else { 0.35 };
		let before = union(held.iter().copied());
		let changed = if held.is_empty() || rng.random_bool(grow) {
			let range = Range {
				start: start(&mut rng),
				end: rng.random_bool(0.6).then(|| rng.random_range(0..12)),
				priority: rng.random_range(0..3),
				order: match rng.random_bool(0.5) {
					true => Order::Ascending,
					false => Order::Descending,
				},
			};
			held.push(range);
			ranges.add(range)
		} else {
			let range = held.swap_remove(rng.random_range(0..held.len()));
			ranges.remove(range)
		};
		let after = union(held.iter().copied());
		assert_eq!(ranges.union(), after, "step {step}");
		assert_eq!(changed, before != after, "step {step}");
	}
}
