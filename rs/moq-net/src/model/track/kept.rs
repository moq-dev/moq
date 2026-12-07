//! What a track keeps past pressure beside its live edge: the groups consumers pin, and its
//! floor.
//!
//! Both are bookkeeping alone: the track marks each group's copies as these report (see
//! `cache::Mark`), which moves their bytes to the pool counters pressure spares, and passes
//! over the groups they name when it pays the pool's debt. Neither stops idle expiry.
//!
//! A pin names the incarnations cached when it was taken, so a group evicted some other way
//! and served again later is not pinned by it. It lapses once the track's retention passes,
//! so a stalled consumer cannot hold memory indefinitely.
//!
//! The floor names the newest groups behind the live edge that the pool's floor duration
//! spans, oldest first, on a track that entered on a local link. The track admits each group
//! the live edge leaves behind and drops the oldest once the ones after it span the floor
//! alone.

use std::collections::{BTreeMap, VecDeque};

use crate::clock::Instant;

/// A cached group's key and the incarnation stamp of its slot.
pub(super) type Key = (u64, u32);

/// The consumer pins on a track.
#[derive(Default)]
pub(super) struct Pins {
	next: u64,
	pins: BTreeMap<u64, Pin>,
	/// How many pins hold each group.
	counts: BTreeMap<Key, u32>,
	/// The earliest instant a pin lapses at, so a track with none due skips the walk.
	earliest: Option<Instant>,
}

/// One pin: the groups it holds, and the instant it lapses at.
struct Pin {
	keys: Vec<Key>,
	deadline: Instant,
}

impl Pins {
	/// Whether a pin holds `key`.
	pub fn pinned(&self, key: Key) -> bool {
		self.counts.contains_key(&key)
	}

	/// Hold `keys` until `deadline`, returning the pin's id and the keys no pin held before.
	pub fn add(&mut self, keys: Vec<Key>, deadline: Instant) -> (u64, Vec<Key>) {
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
		self.pins.insert(id, Pin { keys, deadline });
		self.earliest = Some(self.earliest.map_or(deadline, |earliest| earliest.min(deadline)));
		(id, fresh)
	}

	/// Drop pin `id`, returning the keys no pin holds any more. A no-op once it lapsed.
	pub fn remove(&mut self, id: u64) -> Vec<Key> {
		let Some(pin) = self.pins.remove(&id) else {
			return Vec::new();
		};
		self.release(pin.keys)
	}

	/// Drop every pin whose deadline is at or before `now`, returning the keys no pin holds
	/// any more.
	pub fn lapse(&mut self, now: Instant) -> Vec<Key> {
		if self.earliest.is_none_or(|earliest| earliest > now) {
			return Vec::new();
		}
		let mut keys = Vec::new();
		self.pins.retain(|_, pin| {
			let lapsed = pin.deadline <= now;
			if lapsed {
				keys.append(&mut pin.keys);
			}
			!lapsed
		});
		self.earliest = self.pins.values().map(|pin| pin.deadline).min();
		self.release(keys)
	}

	/// Drop every pin, returning the keys they held.
	pub fn clear(&mut self) -> Vec<Key> {
		self.pins.clear();
		self.earliest = None;
		std::mem::take(&mut self.counts).into_keys().collect()
	}

	fn release(&mut self, keys: Vec<Key>) -> Vec<Key> {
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

	/// `secs` past the clock's zero.
	fn at(secs: u64) -> Instant {
		Instant::ZERO.saturating_add(std::time::Duration::from_secs(secs))
	}

	#[test]
	fn overlapping_pins_hold_a_group_until_the_last_releases() {
		let mut pins = Pins::default();
		let (a, fresh) = pins.add(vec![(1, 0), (2, 0)], at(10));
		assert_eq!(fresh, vec![(1, 0), (2, 0)]);
		let (b, fresh) = pins.add(vec![(2, 0), (3, 0)], at(20));
		assert_eq!(fresh, vec![(3, 0)], "group 2 was already pinned");

		assert_eq!(pins.remove(a), vec![(1, 0)], "b still holds group 2");
		assert!(pins.pinned((2, 0)));
		assert!(!pins.pinned((2, 1)), "another incarnation is not pinned");
		assert_eq!(pins.remove(a), Vec::<Key>::new(), "a second release is a no-op");
		assert_eq!(pins.remove(b), vec![(2, 0), (3, 0)]);
	}

	#[test]
	fn pins_lapse_at_their_deadline() {
		let mut pins = Pins::default();
		let (early, _) = pins.add(vec![(1, 0)], at(10));
		pins.add(vec![(2, 0)], at(20));
		assert!(pins.lapse(at(9)).is_empty());
		assert_eq!(pins.lapse(at(10)), vec![(1, 0)]);
		assert!(pins.remove(early).is_empty(), "a lapsed pin's drop releases nothing");
		assert!(pins.lapse(at(19)).is_empty());
		assert_eq!(pins.lapse(at(20)), vec![(2, 0)]);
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
