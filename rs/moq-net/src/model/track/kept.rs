//! What a track keeps past pressure beside its live edge: the groups consumers pin, and its
//! floor.
//!
//! Both are bookkeeping alone: the track marks each group's copies as these report (see
//! `cache::Mark`), which moves their bytes to the pool counters pressure spares, and passes
//! over the groups they name when it pays the pool's debt. Neither stops idle expiry.
//!
//! A pin names the incarnations cached when it was taken, so a group evicted some other way
//! and served again later is not pinned by it. It lasts until its handle drops or the track
//! ends: the pool's pin budget bounds what pins hold, and idle expiry still reclaims a group
//! a stalled consumer stops touching.
//!
//! The floor names the newest groups behind the live edge that the pool's floor duration
//! spans, oldest first, on a track that entered on a local link. The track admits each group
//! the live edge leaves behind and drops the oldest once the ones after it span the floor
//! alone.

use std::collections::{BTreeMap, VecDeque};

/// A cached group's key and the incarnation stamp of its slot.
pub(super) type Key = (u64, u32);

/// The consumer pins on a track.
#[derive(Default)]
pub(super) struct Pins {
	next: u64,
	/// The groups each pin holds.
	pins: BTreeMap<u64, Vec<Key>>,
	/// How many pins hold each group.
	counts: BTreeMap<Key, u32>,
}

impl Pins {
	/// Whether a pin holds `key`.
	pub fn pinned(&self, key: Key) -> bool {
		self.counts.contains_key(&key)
	}

	/// Hold `keys`, returning the pin's id and the keys no pin held before.
	pub fn add(&mut self, keys: Vec<Key>) -> (u64, Vec<Key>) {
		let id = self.next;
		self.next += 1;
		let mut fresh = Vec::new();
		for key in &keys {
			let count = self.counts.entry(*key).or_default();
			if *count == 0 {
				fresh.push(*key);
			}
			*count += 1;
		}
		self.pins.insert(id, keys);
		(id, fresh)
	}

	/// Drop pin `id`, returning the keys no pin holds any more. A no-op once cleared.
	pub fn remove(&mut self, id: u64) -> Vec<Key> {
		let Some(keys) = self.pins.remove(&id) else {
			return Vec::new();
		};
		let mut released = Vec::new();
		for key in keys {
			let Some(count) = self.counts.get_mut(&key) else {
				continue;
			};
			*count -= 1;
			if *count == 0 {
				self.counts.remove(&key);
				released.push(key);
			}
		}
		released
	}

	/// Drop every pin, returning the keys they held.
	pub fn clear(&mut self) -> Vec<Key> {
		self.pins.clear();
		std::mem::take(&mut self.counts).into_keys().collect()
	}
}

/// A track's floor.
#[derive(Default)]
pub(super) struct Floor {
	/// The groups it keeps, oldest first.
	keys: VecDeque<Key>,
	/// Whether the track's session lists it among the tracks whose floors it may release.
	pub listed: bool,
}

impl Floor {
	/// Whether the floor keeps `key`.
	pub fn contains(&self, key: Key) -> bool {
		self.keys
			.binary_search_by_key(&key.0, |(group, _)| *group)
			.is_ok_and(|at| self.keys[at] == key)
	}

	/// Keep `key`, newer than every group kept.
	pub fn push(&mut self, key: Key) {
		debug_assert!(self.keys.back().is_none_or(|back| back.0 < key.0));
		self.keys.push_back(key);
	}

	/// The oldest group kept, and the one after it.
	pub fn oldest(&self) -> Option<(Key, Option<Key>)> {
		Some((*self.keys.front()?, self.keys.get(1).copied()))
	}

	pub fn pop_oldest(&mut self) {
		self.keys.pop_front();
	}

	/// Give up every group kept, returning them.
	pub fn take(&mut self) -> VecDeque<Key> {
		self.listed = false;
		std::mem::take(&mut self.keys)
	}

	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.keys.len()
	}
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn overlapping_pins_hold_a_group_until_the_last_releases() {
		let mut pins = Pins::default();
		let (a, fresh) = pins.add(vec![(1, 0), (2, 0)]);
		assert_eq!(fresh, vec![(1, 0), (2, 0)]);
		let (b, fresh) = pins.add(vec![(2, 0), (3, 0)]);
		assert_eq!(fresh, vec![(3, 0)], "group 2 was already pinned");

		assert_eq!(pins.remove(a), vec![(1, 0)], "b still holds group 2");
		assert!(pins.pinned((2, 0)));
		assert!(!pins.pinned((2, 1)), "another incarnation is not pinned");
		assert_eq!(pins.remove(a), Vec::<Key>::new(), "a second release is a no-op");
		assert_eq!(pins.remove(b), vec![(2, 0), (3, 0)]);
	}

	#[test]
	fn cleared_pins_release_nothing_on_drop() {
		let mut pins = Pins::default();
		let (a, _) = pins.add(vec![(1, 0)]);
		assert_eq!(pins.clear(), vec![(1, 0)]);
		assert!(!pins.pinned((1, 0)));
		assert!(pins.remove(a).is_empty(), "a cleared pin's drop releases nothing");
	}

	#[test]
	fn floor_finds_only_the_incarnation_it_keeps() {
		let mut floor = Floor::default();
		floor.push((1, 4));
		floor.push((3, 5));
		assert!(floor.contains((3, 5)));
		assert!(!floor.contains((3, 6)));
		assert!(!floor.contains((2, 5)));
		assert_eq!(floor.oldest(), Some(((1, 4), Some((3, 5)))));
		floor.pop_oldest();
		assert_eq!(floor.oldest(), Some(((3, 5), None)));
		floor.listed = true;
		assert_eq!(floor.take().len(), 1);
		assert!(!floor.listed);
	}
}
