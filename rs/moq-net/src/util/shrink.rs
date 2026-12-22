//! Giving back the capacity a burst left behind.
//!
//! Std collections never shrink on removal, so a long-lived map that once held a spike
//! keeps its peak allocation for as long as it lives.

use std::{
	collections::{HashMap, HashSet, VecDeque},
	hash::{BuildHasher, Hash},
};

/// The capacity under which a collection is left alone: it costs little, and shrinking it
/// would only reallocate as it refills.
const FLOOR: usize = 32;

/// A collection whose spare capacity can be given back.
pub(crate) trait Shrink {
	/// How many entries it holds, and how many it has room for.
	fn sizes(&self) -> (usize, usize);

	/// Reallocate to hold at least `min` entries, if that takes less room.
	fn shrink_to(&mut self, min: usize);
}

/// Give back most of `collection`'s capacity once it holds under a quarter of it, keeping
/// room for it to double again. Each reallocation at least halves the room, and a hash
/// table's rounding up to a power of two lets at most two follow each halving of its
/// entries, so calling this after every removal costs amortized O(1).
pub(crate) fn shrink(collection: &mut impl Shrink) {
	let (len, capacity) = collection.sizes();
	if capacity > FLOOR && len * 4 < capacity {
		collection.shrink_to((len * 2).max(FLOOR));
	}
}

impl<K: Eq + Hash, V, S: BuildHasher> Shrink for HashMap<K, V, S> {
	fn sizes(&self) -> (usize, usize) {
		(self.len(), self.capacity())
	}

	fn shrink_to(&mut self, min: usize) {
		HashMap::shrink_to(self, min);
	}
}

impl<T: Eq + Hash, S: BuildHasher> Shrink for HashSet<T, S> {
	fn sizes(&self) -> (usize, usize) {
		(self.len(), self.capacity())
	}

	fn shrink_to(&mut self, min: usize) {
		HashSet::shrink_to(self, min);
	}
}

impl<T> Shrink for Vec<T> {
	fn sizes(&self) -> (usize, usize) {
		(self.len(), self.capacity())
	}

	fn shrink_to(&mut self, min: usize) {
		Vec::shrink_to(self, min);
	}
}

impl<T> Shrink for VecDeque<T> {
	fn sizes(&self) -> (usize, usize) {
		(self.len(), self.capacity())
	}

	fn shrink_to(&mut self, min: usize) {
		VecDeque::shrink_to(self, min);
	}
}

#[cfg(test)]
mod tests;
