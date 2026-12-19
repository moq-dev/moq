use std::ops::Range;

use super::{ArrayRangeSet, RangeSet};

const POINTS: [u64; 5] = [0, 1, 2, u64::MAX - 2, u64::MAX - 1];
fn apply_reference(reference: &mut [bool; POINTS.len()], range: Range<u64>, insert: bool) -> bool {
	let mut changed = false;
	for (index, point) in POINTS.into_iter().enumerate() {
		if range.contains(&point) {
			changed |= reference[index] != insert;
			reference[index] = insert;
		}
	}
	changed
}

fn assert_equivalent(array: &ArrayRangeSet, reference: &[bool; POINTS.len()]) {
	for (index, point) in POINTS.into_iter().enumerate() {
		assert_eq!(array.contains(point), reference[index]);
	}
	let mut previous = 0;
	for range in array.iter() {
		assert!(range.start < range.end);
		assert!(range.start >= previous);
		previous = range.end;
	}
}

#[kani::proof]
#[kani::unwind(8)]
fn bounded_operations_match_the_bitset() {
	let mut array = ArrayRangeSet::new();
	let mut reference = [false; POINTS.len()];
	let range = 0..1;
	let insert = true;
	let expected = apply_reference(&mut reference, range.clone(), insert);
	assert_eq!(
		if insert {
			array.insert(range.clone())
		} else {
			array.remove(range.clone())
		},
		expected
	);
	assert_equivalent(&array, &reference);
}

#[kani::proof]
fn range_set_single_range_operations_are_safe() {
	let mut set = RangeSet::default();
	assert!(set.insert(0..1));
	assert!(set.contains(0));
	assert_eq!(set.min(), Some(0));
	assert_eq!(set.overlapping(0..1).collect::<Vec<_>>(), [0..1]);
	assert!(set.remove(0..1));
	assert!(set.pop_min().is_none());
}

#[kani::proof]
fn max_singleton_does_not_overflow() {
	let mut set = ArrayRangeSet::new();
	assert!(!set.insert_one(u64::MAX));
	assert!(set.is_empty());
}
