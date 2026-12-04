//! Keyed collections built on std alone, so the model stays within what translates to other
//! languages from source.

use std::borrow::Borrow;
use std::collections::hash_map::{self, HashMap, RandomState};
use std::collections::{BTreeMap, btree_map};
use std::hash::Hash;

/// A hash map that keeps its entries in order: an insert goes to the back, or with
/// [`Self::insert_front`] the front, and moves an entry already there.
///
/// Each entry's place is a position in an ordered index beside the map, so moving one costs
/// a lookup there rather than a walk.
pub(crate) struct Ordered<K, V> {
	// Keeps the standard map's hasher for peer-chosen names.
	map: HashMap<K, (u64, V), RandomState>,
	order: BTreeMap<u64, K>,
	// The next position at the front, which counts down, and at the back, which counts up.
	front: u64,
	back: u64,
}

impl<K, V> Default for Ordered<K, V> {
	fn default() -> Self {
		// Both ends start at the middle, so neither runs out.
		Self {
			map: HashMap::default(),
			order: BTreeMap::new(),
			front: u64::MAX / 2,
			back: u64::MAX / 2 + 1,
		}
	}
}

impl<K: Clone + Eq + Hash, V> Ordered<K, V> {
	pub fn len(&self) -> usize {
		self.map.len()
	}

	pub fn is_empty(&self) -> bool {
		self.map.is_empty()
	}

	pub fn get<Q>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.get(key).map(|(_, value)| value)
	}

	pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.get_mut(key).map(|(_, value)| value)
	}

	pub fn contains_key<Q>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.contains_key(key)
	}

	/// Put `value` at the back under `key`, returning the value it replaced.
	pub fn insert(&mut self, key: K, value: V) -> Option<V> {
		let at = self.back;
		self.back += 1;
		self.place(key, value, at)
	}

	/// Put `value` at the front under `key`, returning the value it replaced.
	pub fn insert_front(&mut self, key: K, value: V) -> Option<V> {
		let at = self.front;
		self.front -= 1;
		self.place(key, value, at)
	}

	fn place(&mut self, key: K, value: V, at: u64) -> Option<V> {
		match self.map.entry(key) {
			hash_map::Entry::Occupied(mut entry) => {
				let (was, old) = std::mem::replace(entry.get_mut(), (at, value));
				let key = self.order.remove(&was).expect("every entry has a place");
				self.order.insert(at, key);
				Some(old)
			}
			hash_map::Entry::Vacant(entry) => {
				self.order.insert(at, entry.key().clone());
				entry.insert((at, value));
				None
			}
		}
	}

	pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.remove_entry(key).map(|(_, value)| value)
	}

	pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let (key, (at, value)) = self.map.remove_entry(key)?;
		self.order.remove(&at);
		Some((key, value))
	}

	/// The entry at the front.
	pub fn front(&self) -> Option<(&K, &V)> {
		let (_, key) = self.order.first_key_value()?;
		let (key, (_, value)) = self.map.get_key_value(key)?;
		Some((key, value))
	}

	pub fn pop_front(&mut self) -> Option<(K, V)> {
		let (_, key) = self.order.pop_first()?;
		let (key, (_, value)) = self.map.remove_entry(&key).expect("every place has an entry");
		Some((key, value))
	}

	/// Move the entry under `key`, if there is one, to the back.
	pub fn to_back<Q>(&mut self, key: &Q)
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let Some((at, _)) = self.map.get_mut(key) else {
			return;
		};
		let was = std::mem::replace(at, self.back);
		let key = self.order.remove(&was).expect("every entry has a place");
		self.order.insert(self.back, key);
		self.back += 1;
	}

	/// The keys, front to back.
	pub fn keys(&self) -> btree_map::Values<'_, u64, K> {
		self.order.values()
	}

	/// The entries, front to back.
	pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
		self.order.values().map(|key| {
			let (key, (_, value)) = self.map.get_key_value(key).expect("every place has an entry");
			(key, value)
		})
	}

	/// The values, front to back.
	pub fn values(&self) -> impl Iterator<Item = &V> {
		self.iter().map(|(_, value)| value)
	}
}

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

#[cfg(test)]
mod tests {
	use super::*;

	fn order(map: &Ordered<&'static str, u32>) -> Vec<(&'static str, u32)> {
		map.iter().map(|(key, value)| (*key, *value)).collect()
	}

	/// An insert goes to its end whether or not the key was there, as a linked hash map's does.
	#[test]
	fn inserts_move_to_their_end() {
		let mut map = Ordered::default();
		assert_eq!(map.insert("a", 1), None);
		assert_eq!(map.insert("b", 2), None);
		assert_eq!(map.insert_front("c", 3), None);
		assert_eq!(order(&map), [("c", 3), ("a", 1), ("b", 2)]);

		assert_eq!(map.insert("a", 4), Some(1));
		assert_eq!(map.insert_front("b", 5), Some(2));
		assert_eq!(order(&map), [("b", 5), ("c", 3), ("a", 4)]);

		map.to_back("b");
		map.to_back("missing");
		assert_eq!(order(&map), [("c", 3), ("a", 4), ("b", 5)]);
		assert_eq!(map.front(), Some((&"c", &3)));
		assert_eq!(map.pop_front(), Some(("c", 3)));
		assert_eq!(map.remove_entry("b"), Some(("b", 5)));
		assert_eq!(map.keys().copied().collect::<Vec<_>>(), ["a"]);
		assert_eq!(map.len(), 1);
		assert_eq!(map.pop_front(), Some(("a", 4)));
		assert!(map.is_empty() && map.pop_front().is_none());
	}
}
