use proptest::prelude::*;
use rangemap::RangeMap;

use super::*;

proptest! {
	#![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 512 }))]

	/// A window answers everything as `rangemap` does, whatever order its runs come in.
	#[test]
	fn a_window_matches_rangemap(
		ops in proptest::collection::vec((0u8..5, 0u64..64, 1u64..12, 0u8..3), 1..60),
		probes in proptest::collection::vec((0u64..80, 0u64..80), 12),
	) {
		let mut window = WindowMap::default();
		let mut set = WindowSet::default();
		let mut model = RangeMap::new();
		let mut tail = 0;
		for (op, start, len, value) in ops {
			let keys = match op {
				// Mostly a live feed: a run above the rest, touching the highest when `start` is even.
				0..=2 => tail + start % 2..tail + start % 2 + len,
				_ => start..start + len,
			};
			if op == 4 {
				window.remove(keys.clone());
				set.remove(keys.clone());
				model.remove(keys);
			} else {
				tail = tail.max(keys.end);
				window.insert(keys.clone(), value);
				set.insert(keys.clone());
				model.insert(keys, value);
			}
			prop_assert!(window.iter().eq(model.iter()));
			prop_assert!(window.iter().rev().eq(model.iter().rev()));
			prop_assert_eq!(window.len(), model.len());
			prop_assert_eq!(window.is_empty(), model.is_empty());
			prop_assert_eq!(window.last_range_value(), model.last_range_value());
			let union: rangemap::RangeSet<u64> = model.iter().map(|(run, _)| run.clone()).collect();
			prop_assert!(set.iter().eq(union.iter()));
			for &(from, to) in &probes {
				prop_assert_eq!(window.get_key_value(&from), model.get_key_value(&from));
				prop_assert_eq!(window.get(&from), model.get(&from));
				prop_assert_eq!(window.contains_key(&from), model.contains_key(&from));
				prop_assert_eq!(set.get(&from), union.get(&from));
				prop_assert_eq!(set.contains(&from), union.contains(&from));
				// Backwards and empty probes too: callers clip without checking.
				let keys = from..to;
				prop_assert!(window.overlapping(&keys).eq(model.overlapping(&keys)));
				prop_assert!(window.overlapping(&keys).rev().eq(model.overlapping(&keys).rev()));
				prop_assert!(window.gaps(&keys).eq(model.gaps(&keys)));
				prop_assert!(set.overlapping(&keys).eq(union.overlapping(&keys)));
				prop_assert!(set.gaps(&keys).eq(union.gaps(&keys)));
			}
		}
	}
}

/// A burst gives its room back once trimmed one run at a time, or swallowed whole by one run.
#[test]
fn a_shrunken_window_gives_back_its_room() {
	let burst = || {
		let mut set = WindowSet::default();
		for key in 0..4096u64 {
			set.insert(key * 2..key * 2 + 1);
		}
		assert_eq!(set.len(), 4096);
		set
	};
	let mut trimmed = burst();
	for key in 0..4090u64 {
		trimmed.remove(key * 2..key * 2 + 1);
	}
	let mut swallowed = burst();
	swallowed.insert(0..8192);
	let mut cleared = burst();
	cleared.remove(0..8192);
	for (set, len) in [(trimmed, 6), (swallowed, 1), (cleared, 0)] {
		assert_eq!(set.len(), len);
		assert!(set.runs.runs.capacity() <= 64, "kept {}", set.runs.runs.capacity());
	}
}
