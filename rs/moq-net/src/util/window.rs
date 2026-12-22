//! Sorted runs of keys in one flat ring.
//!
//! A live track appends runs above every other and trims the lowest, which costs a B-tree a
//! descent, and often a node, each. Here both ends are O(1) and a lookup is one binary search.
//! The price is a run landing in the middle, which shifts the shorter side: use it only where a
//! peer cannot grow the runs without a small bound, and `rangemap` elsewhere.

use std::{collections::VecDeque, ops::Range};

use super::shrink;

/// Disjoint runs of keys in order, each with a value. Touching runs of equal value are one run,
/// as in `rangemap::RangeMap`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowMap<V> {
	runs: VecDeque<(Range<u64>, V)>,
}

impl<V> Default for WindowMap<V> {
	fn default() -> Self {
		Self { runs: VecDeque::new() }
	}
}

impl<V> WindowMap<V> {
	pub fn len(&self) -> usize {
		self.runs.len()
	}

	pub fn is_empty(&self) -> bool {
		self.runs.is_empty()
	}

	pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&Range<u64>, &V)> {
		self.runs.iter().map(|(run, value)| (run, value))
	}

	/// The highest run.
	pub fn last_range_value(&self) -> Option<(&Range<u64>, &V)> {
		self.runs.back().map(|(run, value)| (run, value))
	}

	/// The run holding `key`.
	pub fn get_key_value(&self, key: &u64) -> Option<(&Range<u64>, &V)> {
		let (run, value) = self.runs.get(self.ending_after(*key))?;
		(run.start <= *key).then_some((run, value))
	}

	pub fn get(&self, key: &u64) -> Option<&V> {
		self.get_key_value(key).map(|(_, value)| value)
	}

	pub fn contains_key(&self, key: &u64) -> bool {
		self.get_key_value(key).is_some()
	}

	/// The runs with any key in `keys`, whole: none when `keys` is empty.
	pub fn overlapping(&self, keys: &Range<u64>) -> impl DoubleEndedIterator<Item = (&Range<u64>, &V)> + use<'_, V> {
		let from = self.ending_after(keys.start);
		let to = match keys.is_empty() {
			true => from,
			false => self.starting_at(keys.end),
		};
		self.runs.range(from..to).map(|(run, value)| (run, value))
	}

	/// The parts of `keys` no run holds.
	pub fn gaps(&self, keys: &Range<u64>) -> impl Iterator<Item = Range<u64>> + use<'_, V> {
		let mut next = keys.start;
		let end = keys.end;
		let mut runs = self.runs.range(self.ending_after(next)..);
		std::iter::from_fn(move || {
			while next < end {
				let gap = match runs.next() {
					Some((run, _)) => {
						let gap = next..run.start.min(end);
						next = next.max(run.end);
						gap
					}
					None => std::mem::replace(&mut next, end)..end,
				};
				if !gap.is_empty() {
					return Some(gap);
				}
			}
			None
		})
	}

	/// The index of the lowest run ending above `key`: the one holding it, or the next.
	fn ending_after(&self, key: u64) -> usize {
		match self.runs.back() {
			// A live reader mostly asks about the newest keys.
			Some((last, _)) if last.end > key => self.runs.partition_point(|(run, _)| run.end <= key),
			_ => self.runs.len(),
		}
	}

	/// The index of the lowest run starting at or above `key`.
	fn starting_at(&self, key: u64) -> usize {
		match self.runs.back() {
			Some((last, _)) if last.start >= key => self.runs.partition_point(|(run, _)| run.start < key),
			_ => self.runs.len(),
		}
	}
}

impl<V: Clone + Eq> WindowMap<V> {
	/// Give every key in `keys` `value`, which must be at least one key.
	pub fn insert(&mut self, keys: Range<u64>, value: V) {
		assert!(!keys.is_empty(), "an empty run");
		if self.runs.back().is_none_or(|(last, _)| last.end < keys.start) {
			self.runs.push_back((keys, value));
			return;
		}
		// Every run overlapping or touching `keys`.
		let from = self.runs.partition_point(|(run, _)| run.end < keys.start);
		let to = match self.runs.back() {
			Some((last, _)) if last.start <= keys.end => self.runs.len(),
			_ => self.runs.partition_point(|(run, _)| run.start <= keys.end),
		};
		let mut joined = keys.clone();
		let (mut below, mut above) = (None, None);
		if from < to {
			let (first, held) = &self.runs[from];
			if first.start < keys.start {
				match *held == value {
					true => joined.start = first.start,
					false => below = Some((first.start..first.end.min(keys.start), held.clone())),
				}
			}
			let (last, held) = &self.runs[to - 1];
			if last.end > keys.end {
				match *held == value {
					true => joined.end = last.end,
					false => above = Some((last.start.max(keys.end)..last.end, held.clone())),
				}
			}
		}
		self.replace(from..to, [below, Some((joined, value)), above]);
	}

	/// Forget every key in `keys`, which must be at least one key.
	pub fn remove(&mut self, keys: Range<u64>) {
		assert!(!keys.is_empty(), "an empty run");
		if self.runs.front().is_some_and(|(first, _)| *first == keys) {
			self.runs.pop_front();
			shrink(&mut self.runs);
			return;
		}
		let from = self.ending_after(keys.start);
		let to = self.starting_at(keys.end);
		if from >= to {
			return;
		}
		let (first, held) = &self.runs[from];
		let below = (first.start < keys.start).then(|| (first.start..keys.start, held.clone()));
		let (last, held) = &self.runs[to - 1];
		let above = (last.end > keys.end).then(|| (keys.end..last.end, held.clone()));
		self.replace(from..to, [below, above]);
	}

	/// Put `runs` where the runs at `indexes` were.
	fn replace<const N: usize>(&mut self, indexes: Range<usize>, runs: [Option<(Range<u64>, V)>; N]) {
		let mut at = indexes.start;
		for run in runs.into_iter().flatten() {
			match at < indexes.end {
				true => self.runs[at] = run,
				false => self.runs.insert(at, run),
			}
			at += 1;
		}
		if at < indexes.end {
			self.runs.drain(at..indexes.end);
			shrink(&mut self.runs);
		}
	}
}

/// Disjoint, non-touching runs of keys in order: a [`WindowMap`] with nothing to say of each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowSet {
	runs: WindowMap<()>,
}

impl WindowSet {
	pub fn len(&self) -> usize {
		self.runs.len()
	}

	pub fn is_empty(&self) -> bool {
		self.runs.is_empty()
	}

	pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Range<u64>> {
		self.runs.iter().map(|(run, _)| run)
	}

	/// The run holding `key`.
	pub fn get(&self, key: &u64) -> Option<&Range<u64>> {
		self.runs.get_key_value(key).map(|(run, _)| run)
	}

	pub fn contains(&self, key: &u64) -> bool {
		self.runs.contains_key(key)
	}

	/// The runs with any key in `keys`, whole.
	pub fn overlapping(&self, keys: &Range<u64>) -> impl DoubleEndedIterator<Item = &Range<u64>> + use<'_> {
		self.runs.overlapping(keys).map(|(run, _)| run)
	}

	/// The parts of `keys` no run holds.
	pub fn gaps(&self, keys: &Range<u64>) -> impl Iterator<Item = Range<u64>> + use<'_> {
		self.runs.gaps(keys)
	}

	/// Add every key in `keys`, which must be at least one key.
	pub fn insert(&mut self, keys: Range<u64>) {
		self.runs.insert(keys, ());
	}

	/// Forget every key in `keys`, which must be at least one key.
	pub fn remove(&mut self, keys: Range<u64>) {
		self.runs.remove(keys);
	}
}

#[cfg(test)]
mod tests;
