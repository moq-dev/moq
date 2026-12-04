//! Values under keys handed out once, built on std alone so the model translates from source.

use std::collections::{BTreeMap, btree_map};

/// Values under keys it hands out, never reusing one, in the order they were inserted.
pub(crate) struct Slots<T> {
	slots: BTreeMap<u64, T>,
	next: u64,
}

impl<T> Default for Slots<T> {
	fn default() -> Self {
		Self {
			slots: BTreeMap::new(),
			next: 0,
		}
	}
}

impl<T> Slots<T> {
	/// Store `value`, returning its key.
	pub fn insert(&mut self, value: T) -> u64 {
		let key = self.next;
		self.next += 1;
		self.slots.insert(key, value);
		key
	}

	pub fn remove(&mut self, key: u64) -> Option<T> {
		self.slots.remove(&key)
	}

	pub fn get(&self, key: u64) -> Option<&T> {
		self.slots.get(&key)
	}

	pub fn get_mut(&mut self, key: u64) -> Option<&mut T> {
		self.slots.get_mut(&key)
	}

	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.slots.len()
	}

	pub fn is_empty(&self) -> bool {
		self.slots.is_empty()
	}

	pub fn clear(&mut self) {
		self.slots.clear();
	}

	pub fn values(&self) -> btree_map::Values<'_, u64, T> {
		self.slots.values()
	}

	pub fn values_mut(&mut self) -> btree_map::ValuesMut<'_, u64, T> {
		self.slots.values_mut()
	}
}

impl<T> std::ops::Index<u64> for Slots<T> {
	type Output = T;

	fn index(&self, key: u64) -> &T {
		self.get(key).expect("no value under the key")
	}
}

impl<T> std::ops::IndexMut<u64> for Slots<T> {
	fn index_mut(&mut self, key: u64) -> &mut T {
		self.get_mut(key).expect("no value under the key")
	}
}
