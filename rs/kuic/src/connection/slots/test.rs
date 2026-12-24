use proptest::prelude::*;

use super::*;

const N: u64 = CHUNK as u64;

/// Entries present, as `(pn, value)` pairs in order.
fn entries(slots: &Slots<u64>, range: impl RangeBounds<u64>) -> Vec<(u64, u64)> {
	slots.range(range).map(|(pn, &value)| (pn, value)).collect()
}

/// Remove `pn` wherever it is held
fn remove(slots: &mut Slots<u64>, pn: u64) -> Option<u64> {
	slots.remove_sparse(pn).or_else(|| slots.remove_dense(pn))
}

#[test]
fn holes_cost_at_most_a_chunk() {
	let mut slots = Slots::default();
	slots.insert(0, 0);
	for pn in 1..100 * N {
		slots.insert(pn, pn);
		remove(&mut slots, pn);
	}
	assert_eq!(slots.slots(), CHUNK);
	assert_eq!(entries(&slots, ..), vec![(0, 0)]);
}

#[test]
fn emptied_middle_chunk_is_freed() {
	let mut slots = Slots::default();
	for pn in 0..3 * N {
		slots.insert(pn, pn);
	}
	for pn in N..2 * N {
		assert_eq!(remove(&mut slots, pn), Some(pn));
	}
	assert_eq!(slots.slots(), 2 * CHUNK);
	assert!(slots.get(N).is_none());
	let expected: Vec<_> = (0..N).chain(2 * N..3 * N).map(|pn| (pn, pn)).collect();
	assert_eq!(entries(&slots, ..), expected);
}

#[test]
fn gaps_between_and_within_chunks() {
	let mut slots = Slots::default();
	for pn in [0, 1, 10, 10 * N, 10 * N + 3, 30 * N] {
		slots.insert(pn, pn);
	}
	// The first chunk grew past its first slots; the other two still fit in theirs.
	assert_eq!(slots.slots(), CHUNK + 2 * FIRST);
	for pn in [0, 1, 10, 10 * N, 10 * N + 3, 30 * N] {
		assert_eq!(slots.get(pn), Some(&pn));
	}
	for pn in [2, 9, 11, N, 9 * N, 10 * N + 1, 20 * N, 31 * N] {
		assert!(slots.get(pn).is_none());
		assert!(remove(&mut slots, pn).is_none());
	}
	assert_eq!(slots.last(), Some(30 * N));
	assert_eq!(entries(&slots, 5..=10 * N), vec![(10, 10), (10 * N, 10 * N)]);
	assert_eq!(
		entries(&slots, 10 * N + 1..),
		vec![(10 * N + 3, 10 * N + 3), (30 * N, 30 * N)]
	);
	assert_eq!(entries(&slots, 11..10 * N), vec![]);
	assert_eq!(entries(&slots, 31 * N..), vec![]);
}

#[test]
fn removal_order_and_ends() {
	let mut slots = Slots::default();
	for pn in 0..500 {
		slots.insert(pn, pn);
	}
	for pn in (0..500).step_by(3) {
		assert_eq!(remove(&mut slots, pn), Some(pn));
	}
	let expected: Vec<_> = (0..500).filter(|pn| pn % 3 != 0).map(|pn| (pn, pn)).collect();
	assert_eq!(entries(&slots, ..), expected);
	assert_eq!(slots.last(), Some(499));

	assert_eq!(remove(&mut slots, 1), Some(1));
	assert_eq!(remove(&mut slots, 2), Some(2));
	assert_eq!(slots.range(..).next(), Some((4, &4)));
	for value in slots.values_mut(0) {
		*value += 1000;
	}
	assert_eq!(slots.get(4), Some(&1004));
	let values: Vec<_> = slots.into_values().collect();
	assert_eq!(
		values,
		expected[2..].iter().map(|&(pn, _)| pn + 1000).collect::<Vec<_>>()
	);
}

/// Mutable iteration from a packet number yields what `range` does from it, within a chunk,
/// across chunks, and past the end
#[test]
fn values_mut_from_a_packet_number() {
	let mut slots = Slots::default();
	for pn in (0..3 * N).filter(|pn| pn % 5 != 0) {
		slots.insert(pn, pn);
	}
	remove(&mut slots, N + 1);
	for low in [0, 1, 7, N - 1, N, N + 1, N + 3, 2 * N + 63, 3 * N, 10 * N] {
		let got: Vec<_> = slots.values_mut(low).map(|value| *value).collect();
		let want: Vec<_> = entries(&slots, low..).into_iter().map(|(_, value)| value).collect();
		assert_eq!(got, want, "from {low}");
	}
}

#[test]
fn drains_to_empty_and_reuses() {
	let mut slots = Slots::default();
	for pn in 0..2 * N {
		slots.insert(pn, pn);
	}
	for pn in 0..2 * N {
		assert_eq!(remove(&mut slots, pn), Some(pn));
	}
	assert_eq!(slots.slots(), 0);
	assert_eq!(slots.last(), None);
	slots.insert(5 * N, 1);
	assert_eq!(entries(&slots, ..), vec![(5 * N, 1)]);
}

#[derive(Clone, Debug)]
enum Op {
	/// Insert this many entries, skipping this many numbers before each
	Insert(u64, u64),
	/// Remove every entry but one in this many
	Thin(usize),
	/// Remove the entry this far through those present, out of 256
	Remove(u8),
	/// Remove this many of the oldest entries
	Pop(usize),
}

fn op() -> impl Strategy<Value = Op> {
	prop_oneof![
		(1..3 * N, prop_oneof![4 => Just(0), 1 => 1..2 * N]).prop_map(|(count, skip)| Op::Insert(count, skip)),
		(1..100usize).prop_map(Op::Thin),
		any::<u8>().prop_map(Op::Remove),
		(0..100usize).prop_map(Op::Pop),
	]
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(256))]

	/// The slots hold what a plain ordered map does, read any way, in storage proportional to it
	#[test]
	fn matches_an_ordered_map(ops in proptest::collection::vec(op(), 1..40), low in 0..20 * N, len in 0..4 * N) {
		let mut slots = Slots::default();
		let mut model = BTreeMap::new();
		let mut next = 0;
		for op in ops {
			let removed = match op {
				Op::Insert(count, skip) => {
					for _ in 0..count {
						next += skip;
						slots.insert(next, next);
						model.insert(next, next);
						next += 1;
					}
					// Another chunk started among these, however full the last was
					if count > N {
						prop_assert!(slots.slots() <= SPARSE * model.len() + SPARE + CHUNK);
					}
					vec![]
				}
				Op::Thin(keep) => model.keys().copied().enumerate().filter(|(i, _)| i % keep != 0).map(|(_, pn)| pn).collect(),
				Op::Remove(at) => model.keys().copied().nth(model.len() * usize::from(at) / 256).into_iter().collect(),
				Op::Pop(count) => model.keys().copied().take(count).collect(),
			};
			for pn in removed {
				prop_assert_eq!(remove(&mut slots, pn), model.remove(&pn));
				prop_assert_eq!(remove(&mut slots, pn), None);
			}

			slots.slots();
			prop_assert_eq!(slots.last(), model.last_key_value().map(|(&pn, _)| pn));
			prop_assert_eq!(entries(&slots, ..), model.clone().into_iter().collect::<Vec<_>>());
			let high = low + len;
			prop_assert_eq!(entries(&slots, low..high), model.range(low..high).map(|(&pn, &v)| (pn, v)).collect::<Vec<_>>());
			prop_assert_eq!(entries(&slots, low..=high), model.range(low..=high).map(|(&pn, &v)| (pn, v)).collect::<Vec<_>>());
			for pn in low..high {
				prop_assert_eq!(slots.get(pn), model.get(&pn));
			}
			let values: Vec<_> = slots.values_mut(low).map(|value| *value).collect();
			prop_assert_eq!(values, model.range(low..).map(|(_, &value)| value).collect::<Vec<_>>());
		}
		prop_assert_eq!(slots.into_values().collect::<Vec<_>>(), model.into_values().collect::<Vec<_>>());
	}
}
