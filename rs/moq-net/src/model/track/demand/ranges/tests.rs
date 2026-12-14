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

thread_local! {
	static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn visit() {
	VISITS.set(VISITS.get() + 1);
}

fn time(priority: i8, start: u64, end: u64) -> Range {
	Range {
		priority,
		start: Start::Time(start),
		end: Some(end),
		..Range::ALL
	}
}

#[test]
fn higher_policies_cover_the_whole_merged_run_together() {
	let mut ranges = Ranges::default();
	assert!(ranges.add(time(2, 0, 3)));
	assert!(ranges.add(time(1, 4, 7)));
	let middle = time(0, 2, 6);
	assert!(!ranges.add(middle));
	assert!(!ranges.remove(middle));
	let tail = time(0, 7, 8);
	assert!(ranges.add(tail));
	assert!(ranges.add(middle), "the visible tail now starts earlier");
	assert!(ranges.remove(middle));
	assert!(ranges.remove(tail));
	// Rejoining a third policy must still see edits at the two remaining policies.
	assert!(ranges.remove(time(1, 4, 7)));
	assert!(ranges.add(time(1, 5, 7)));
	assert!(ranges.add(middle), "there is now a hole at 4");
}

#[test]
fn mixed_policy_edits_only_visit_boundary_paths() {
	let n = if cfg!(miri) { 128u64 } else { 8192 };
	let mut ranges = Ranges::default();
	// Allow several treap splits/merges per boundary plus two 64-bit index paths per edit.
	let limit = 128 * (n.ilog2() as usize + 1);
	for i in 0..n {
		ranges.add(time(0, 2 * i, 2 * i));
	}
	let item = time(0, n, n);
	let retuned = time(1, n, n);
	let wide = time(1, 0, 2 * n);
	for policies in 2..=3 {
		VISITS.set(0);
		assert!(ranges.add(time(policies - 1, 2 * n + 2, 2 * n + 2)));
		assert!(VISITS.get() < limit, "policy {policies} joined: {}", VISITS.get());
		for (old, new) in [(item, retuned), (retuned, item)] {
			VISITS.set(0);
			assert!(ranges.remove(old));
			assert!(ranges.add(new));
			let visits = VISITS.get();
			assert!(visits < limit, "{policies} policies: {visits}");
		}
		VISITS.set(0);
		assert!(ranges.add(wide));
		assert!(ranges.remove(wide));
		assert!(VISITS.get() < limit, "wide: {}", VISITS.get());
	}
}

#[test]
fn overlapping_ranges_cover_through_the_last_start() {
	let mut ranges = Ranges::default();
	let left = time(2, 0, 8);
	let right = time(2, 4, u64::MAX);
	let middle = time(1, 1, 3);
	let all = Range {
		start: Start::Time(0),
		priority: 0,
		..Range::ALL
	};
	assert!(ranges.add(left));
	assert!(ranges.add(right));
	assert!(!ranges.add(middle));
	assert!(!ranges.add(all));
	assert!(ranges.remove(left));
	assert!(ranges.remove(all), "start zero is exposed");
	assert!(ranges.add(time(1, 0, 0)));
	assert!(!ranges.add(all), "the overlap survives removal through the last start");
	assert!(ranges.remove(right));
	assert!(ranges.remove(all));
}

#[test]
fn sparse_timestamps_only_store_points_and_branch_nodes() {
	fn nodes(times: &Times) -> usize {
		times
			.0
			.as_ref()
			.map_or(0, |node| 1 + nodes(&node.left) + nodes(&node.right))
	}
	let mut ranges = Ranges::default();
	let n = if cfg!(miri) { 32 } else { 8192 };
	let points = (0..n).map(|i| {
		let start = (i as u64).reverse_bits();
		time(1, start, start)
	});
	for point in points.clone() {
		assert!(ranges.add(point));
	}
	assert_eq!(nodes(&ranges.times), 2 * n - 1);
	let wide = time(0, 0, u64::MAX);
	assert!(ranges.add(wide), "compressed edges leave uncovered gaps");
	assert!(ranges.remove(wide));
	for point in points {
		assert!(ranges.remove(point));
	}
	assert_eq!(nodes(&ranges.times), 0);
}
