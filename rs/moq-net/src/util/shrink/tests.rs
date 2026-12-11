use std::collections::HashMap;

use super::{FLOOR, shrink};

/// Entries a burst leaves behind.
const PEAK: u64 = if cfg!(miri) { 1_000 } else { 100_000 };

/// A key never removed, whose entry moves only when the table reallocates.
const KEPT: u64 = u64::MAX;

fn burst() -> HashMap<u64, u64> {
	let mut map: HashMap<u64, u64> = (0..PEAK).map(|i| (i, i)).collect();
	map.insert(KEPT, 0);
	map
}

/// Where the kept entry lives, which changes only when the table reallocates.
fn at(map: &HashMap<u64, u64>) -> *const u64 {
	&map[&KEPT]
}

#[test]
fn a_drained_map_gives_its_capacity_back() {
	let mut map = burst();
	for i in 0..PEAK {
		map.remove(&i);
		shrink(&mut map);
		// Never more than four times what it holds, past the floor.
		assert!(
			map.capacity() <= (map.len() * 4).max(2 * FLOOR),
			"{} in {}",
			map.len(),
			map.capacity()
		);
	}
	assert!(map.capacity() <= 2 * FLOOR, "{}", map.capacity());
}

#[test]
fn a_drained_vec_gives_its_capacity_back() {
	let mut vec: Vec<u64> = (0..PEAK).collect();
	while vec.pop().is_some() {
		shrink(&mut vec);
		assert!(
			vec.capacity() <= (vec.len() * 4).max(FLOOR),
			"{} in {}",
			vec.len(),
			vec.capacity()
		);
	}
	assert!(vec.capacity() <= FLOOR, "{}", vec.capacity());
}

/// Churn right past the point where it shrinks reallocates once, not on every removal.
#[test]
fn churn_at_the_threshold_does_not_thrash() {
	let mut map = burst();
	let peak = at(&map);
	let mut next = 0;
	while at(&map) == peak {
		map.remove(&next);
		next += 1;
		shrink(&mut map);
	}
	let settled = at(&map);
	for _ in 0..10_000 {
		map.insert(next - 1, 0);
		map.remove(&(next - 1));
		shrink(&mut map);
		assert_eq!(at(&map), settled);
	}
}
