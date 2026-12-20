use super::{ArrayRangeSet, RangeSet};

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
