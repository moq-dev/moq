//! What `src/ranges.rt` does to `rattle/rangemap`, here to the `rangemap` of crates.io that it ports.

mod cases;

use rangemap::{RangeInclusiveMap, RangeInclusiveSet, RangeMap, RangeSet};
use std::fmt::Debug;
use std::ops::{Range, RangeInclusive};

fn fold(hash: u64, word: u64) -> u64 {
	(hash ^ word).wrapping_mul(0x100000001b3)
}

fn key(byte: u8) -> u64 {
	let near = u64::from(byte % 32);
	if byte < 192 { near } else { u64::MAX - near }
}

/// The first and last keys of a range that isn't empty.
trait Closed: Clone + Debug {
	fn closed(&self) -> (u64, u64);
}

impl Closed for Range<u64> {
	fn closed(&self) -> (u64, u64) {
		(self.start, self.end - 1)
	}
}

impl Closed for RangeInclusive<u64> {
	fn closed(&self) -> (u64, u64) {
		(*self.start(), *self.end())
	}
}

/// One operation, and all that a map and a set then answer. The original panics if a range is empty, and ours
/// takes it to have no keys.
macro_rules! act {
	($map:ident, $set:ident, $operation:expr, $range:expr, $empty:expr, $key:expr, $hash:expr) => {{
		let (operation, range, empty, key, mut hash) = ($operation, $range, $empty, $key, $hash);
		let value = ["", "a", "bc"][usize::from(operation / 16 % 3)];
		match operation % 16 {
			0..=8 if !empty => {
				$map.insert(range.clone(), value.to_string());
				$set.insert(range.clone());
			}
			9..=12 if !empty => {
				$map.remove(range.clone());
				$set.remove(range.clone());
			}
			13 => {
				$map.clear();
				$set.clear();
			}
			14 => {
				let copy = $map.clone();
				if !empty {
					$map.remove(range.clone());
				}
				if $map == copy {
					$map.clear();
				}
			}
			15 => {
				let copy = $set.clone();
				if !empty {
					$set.remove(range.clone());
				}
				if $set == copy {
					$set.clear();
				}
			}
			_ => {}
		}

		let word = |hash: &mut u64, word: u64| *hash = fold(*hash, word);
		let ends = |hash: &mut u64, range: &_| {
			let (first, last) = Closed::closed(range);
			*hash = fold(fold(*hash, first), last);
		};
		word(&mut hash, $map.len() as u64);
		word(&mut hash, $map.is_empty().into());
		word(&mut hash, $map.contains_key(&key).into());
		word(&mut hash, (!empty && $map.overlaps(&range)).into());
		if let Some(value) = $map.get(&key) {
			word(&mut hash, value.len() as u64);
		}
		let entries = [
			$map.get_key_value(&key),
			$map.first_range_value(),
			$map.last_range_value(),
		];
		for (range, value) in entries.into_iter().flatten().chain($map.iter()) {
			ends(&mut hash, range);
			word(&mut hash, value.len() as u64);
		}
		if !empty {
			for (range, value) in $map.overlapping(range.clone()).rev() {
				ends(&mut hash, range);
				word(&mut hash, value.len() as u64);
			}
			for gap in $map.gaps(&range) {
				ends(&mut hash, &gap);
			}
		}

		word(&mut hash, $set.len() as u64);
		word(&mut hash, $set.is_empty().into());
		word(&mut hash, $set.contains(&key).into());
		word(&mut hash, (!empty && $set.overlaps(&range)).into());
		for range in [$set.get(&key), $set.first(), $set.last()]
			.into_iter()
			.flatten()
			.chain($set.iter().rev())
		{
			ends(&mut hash, range);
		}
		if !empty {
			for range in $set.overlapping(range.clone()) {
				ends(&mut hash, range);
			}
			for gap in $set.gaps(&range) {
				ends(&mut hash, &gap);
			}
		}
		hash
	}};
}

/// The answer that `rangemap_cases` has to have.
fn original(bytes: &[u8]) -> u64 {
	let mut map: RangeMap<u64, String> = RangeMap::new();
	let mut set = RangeSet::new();
	let mut inclusive_map: RangeInclusiveMap<u64, String> = RangeInclusiveMap::new();
	let mut inclusive_set = RangeInclusiveSet::new();
	let mut hash = 0xcbf29ce484222325;
	for &[operation, start, end, at] in bytes.as_chunks::<4>().0 {
		let (start, end, at) = (key(start), key(end), key(at));
		hash = act!(map, set, operation, start..end, start >= end, at, hash);
		hash = act!(
			inclusive_map,
			inclusive_set,
			operation,
			start..=end,
			start > end,
			at,
			hash
		);
	}
	hash
}

#[test]
fn the_original_agrees() {
	cases::agree("rangemap_cases", original);
}

/// More, and longer, than the interpreter has time for.
#[test]
fn the_original_agrees_on_random_cases() {
	let mut state: u64 = 1;
	let mut random = || {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		(state >> 32) as u8
	};
	let rounds = match () {
		() if cfg!(miri) => 2,
		() if cfg!(debug_assertions) => 200,
		() => 3000,
	};
	let mut answers = std::collections::HashSet::new();
	for round in 0..rounds {
		let length = if cfg!(miri) { 40 } else { 4 * (round % 200 + 1) };
		let case: Vec<u8> = (0..length).map(|_| random()).collect();
		let answer = parity::rangemap_cases(&case);
		assert_eq!(answer, original(&case), "round {round}: {case:?}");
		answers.insert(answer);
	}
	assert!(answers.len() > rounds * 9 / 10, "the cases hardly differ");
}
