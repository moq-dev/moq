use super::{ArrayRangeSet, RangeSet};
use std::ops::Range;

// Three points allow a split, and a third update can merge the runs again.
#[kani::proof]
#[kani::unwind(4)]
fn bounded_operations_match_the_bitset() {
	let base = if kani::any() { 0 } else { u64::MAX - 3 };
	let mut set = ArrayRangeSet::new();
	let mut bits = [false; 3];
	for _ in 0..3 {
		let start = base + u64::from(kani::any::<u8>() % 4);
		let end = base + u64::from(kani::any::<u8>() % 4);
		let range = start..end;
		let insert = kani::any();
		let before = bits;
		for (i, bit) in bits.iter_mut().enumerate() {
			if range.contains(&(base + i as u64)) {
				*bit = insert;
			}
		}
		let changed = if insert { set.insert(range) } else { set.remove(range) };
		assert_eq!(changed, bits != before);
		for (i, bit) in bits.into_iter().enumerate() {
			assert_eq!(set.contains(base + i as u64), bit);
		}
		let mut previous = None;
		for run in set.iter() {
			assert!(base <= run.start && run.start < run.end && run.end <= base + 3);
			assert!(previous.is_none_or(|end| end < run.start));
			previous = Some(run.end);
		}
	}
}

// Split concrete mutations before CBMC joins the states. Otherwise even a
// two-point universe makes it unwind unreachable BTreeMap allocations.
#[kani::proof]
#[kani::unwind(3)]
fn single_run_matches_the_bitset() {
	fn check(base: u64, removed: std::ops::Range<u64>) {
		let mut set = RangeSet::default();
		assert!(set.insert(base..base + 2));
		assert_eq!(set.remove(removed.clone()), !removed.is_empty());
		let first = !removed.contains(&base);
		let last = !removed.contains(&(base + 1));
		let point = kani::any::<u64>();
		assert_eq!(
			set.contains(point),
			(first && point == base) || (last && point == base + 1)
		);
		let expected = (first || last).then_some((base + u64::from(!first))..(base + 1 + u64::from(last)));
		assert_eq!(set.min(), expected.as_ref().map(|run| run.start));
		let query = kani::any::<u64>()..kani::any::<u64>();
		let hit = first && query.contains(&base) || last && query.contains(&(base + 1));
		assert!(set.overlapping(query).eq(expected.clone().filter(|_| hit)));
		assert_eq!(set.pop_min(), expected);
		assert!(set.is_empty());
	}

	fn domain(base: u64) {
		check(base, base..base);
		check(base, base..base + 1);
		check(base, base + 1..base + 2);
		check(base, base..base + 2);
	}

	domain(0);
	domain(u64::MAX - 2);
}

#[kani::proof]
#[kani::unwind(3)]
fn max_singleton_does_not_overflow() {
	let mut set = ArrayRangeSet::new();
	let x: u64 = kani::any();
	assert_eq!(set.insert_one(x), x != u64::MAX);
	assert_eq!(set.max(), (x != u64::MAX).then_some(x));
	assert_eq!(set.is_empty(), x == u64::MAX);
}

// Derive the exact maximal runs independently, including the exclusive upper end.
fn runs(base: u64, bits: u8) -> impl Iterator<Item = Range<u64>> {
	let mut left = bits;
	std::iter::from_fn(move || {
		if left == 0 {
			return None;
		}
		let start = left.trailing_zeros();
		let end = start + (left >> start).trailing_ones();
		left &= u8::MAX << end;
		Some(base + u64::from(start)..base + u64::from(end))
	})
}

fn check(base: u64, bits: u8, array: &ArrayRangeSet, tree: &RangeSet) {
	assert!(array.iter().eq(runs(base, bits)));
	assert!(tree.overlapping(0..u64::MAX).eq(runs(base, bits)));
	let min = runs(base, bits).next().map(|r| r.start);
	let max = runs(base, bits).last().map(|r| r.end - 1);
	assert_eq!(array.min(), min);
	assert_eq!(array.max(), max);
	assert_eq!(tree.min(), min);
	assert_eq!(tree.max(), max);
	assert_eq!(array.is_empty(), bits == 0);
	assert_eq!(tree.is_empty(), bits == 0);
}

// All possible two-point sets are empty or one run. Closing this finite
// domain under each mutation checks every sequence, including repeated pops.
#[kani::proof]
#[kani::unwind(4)]
fn bitset_transitions() {
	let base = if kani::any() { 0 } else { u64::MAX - 2 };
	let mut array = ArrayRangeSet::new();
	let mut tree = RangeSet::default();
	let initial = match kani::any::<u8>() % 4 {
		0 => 0,
		1 => 1,
		2 => 2,
		_ => 3,
	};
	for run in runs(base, initial) {
		assert!(array.insert(run.clone()));
		assert!(tree.insert(run));
	}
	let mask = match kani::any::<u8>() % 4 {
		0 => 0,
		1 => 1,
		2 => 2,
		_ => 3,
	};
	let r = runs(base, mask).next().unwrap_or(base..base);
	let expected = match kani::any::<u8>() % 4 {
		0 => {
			let changed = initial | mask != initial;
			assert_eq!(array.insert(r.clone()), changed);
			assert_eq!(tree.insert(r), changed);
			initial | mask
		}
		1 => {
			let changed = initial & mask != 0;
			assert_eq!(array.remove(r.clone()), changed);
			assert_eq!(tree.remove(r), changed);
			initial & !mask
		}
		2 => {
			let popped = runs(base, initial).next();
			assert_eq!(array.pop_min(), popped);
			assert_eq!(tree.pop_min(), popped);
			0
		}
		_ => {
			let bit = if mask & 1 == 0 { 1 } else { 2 };
			let singleton = runs(base, bit).next().unwrap();
			assert_eq!(array.insert_one(singleton.start), initial & bit == 0);
			assert_eq!(tree.insert(singleton), initial & bit == 0);
			initial | bit
		}
	};
	check(base, expected, &array, &tree);
	for i in 0..2 {
		assert_eq!(array.contains(base + i), expected & (1 << i) != 0);
		assert_eq!(tree.contains(base + i), expected & (1 << i) != 0);
	}
}

#[kani::proof]
#[kani::unwind(5)]
fn heap_promotion_and_reuse() {
	let mut array = ArrayRangeSet::new();
	let mut tree = RangeSet::default();
	let base = u64::MAX - 5;
	let mut bits = 0;
	for i in [0, 2, 4] {
		assert!(array.insert_one(base + i));
		assert!(tree.insert(base + i..base + i + 1));
		bits |= 1 << i;
		check(base, bits, &array, &tree);
	}
	assert!(matches!(tree, RangeSet::Tree(_)));
	assert!(array.insert(base + 1..base + 4));
	assert!(tree.insert(base + 1..base + 4));
	check(base, 31, &array, &tree);
	assert!(matches!(tree, RangeSet::Tree(_)));
	assert!(array.remove(base + 1..base + 4));
	assert!(tree.remove(base + 1..base + 4));
	check(base, 17, &array, &tree);
	check(base, 17, &array.clone(), &tree);
	assert!(tree.overlapping(base + 1..base + 5).eq([base + 4..base + 5]));
	for remaining in [16, 0] {
		assert_eq!(array.pop_min(), tree.pop_min());
		check(base, remaining, &array, &tree);
	}
	assert!(matches!(tree, RangeSet::Empty));
}
