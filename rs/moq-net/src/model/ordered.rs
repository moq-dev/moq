//! Keyed collections built on std alone, so the model stays within what translates to other
//! languages from source.

use std::borrow::Borrow;
use std::collections::{BTreeMap, btree_map};
use std::hash::{BuildHasher, Hash};

use hashbrown::{HashMap, hash_map};

/// A hash map that keeps its entries in order: an insert goes to the back, or with
/// [`Self::insert_front`] the front, and moves an entry already there.
///
/// The entries form a list linked by index through a vector of nodes, which reuses the nodes
/// of removed entries, so a move costs no allocation. Hashed by `S`, the hash map's default
/// unless a caller names another.
pub(crate) struct Ordered<K, V, S = hashbrown::DefaultHashBuilder> {
	map: HashMap<K, usize, S>,
	nodes: Vec<Node<K, V>>,
	// Nodes holding no entry, for the next insert to take.
	free: Vec<usize>,
	ends: Option<Ends>,
}

struct Node<K, V> {
	entry: Option<(K, V)>,
	prev: Option<usize>,
	next: Option<usize>,
}

/// The first and last node of a nonempty list.
#[derive(Clone, Copy)]
struct Ends {
	front: usize,
	back: usize,
}

impl<K, V, S: Default> Default for Ordered<K, V, S> {
	fn default() -> Self {
		Self {
			map: HashMap::default(),
			nodes: Vec::new(),
			free: Vec::new(),
			ends: None,
		}
	}
}

impl<K, V, S: Default> Ordered<K, V, S> {
	/// An empty map with room for `capacity` entries.
	pub fn with_capacity(capacity: usize) -> Self {
		Self {
			map: HashMap::with_capacity_and_hasher(capacity, S::default()),
			nodes: Vec::with_capacity(capacity),
			..Self::default()
		}
	}
}

impl<K: Clone + Eq + Hash, V, S: BuildHasher> Ordered<K, V, S> {
	pub fn len(&self) -> usize {
		self.map.len()
	}

	pub fn is_empty(&self) -> bool {
		self.map.is_empty()
	}

	fn entry(&self, node: usize) -> &(K, V) {
		self.nodes[node].entry.as_ref().expect("a linked node holds an entry")
	}

	pub fn get<Q>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		Some(&self.entry(*self.map.get(key)?).1)
	}

	pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let node = *self.map.get(key)?;
		Some(&mut self.nodes[node].entry.as_mut().expect("a linked node holds an entry").1)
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
		self.place(key, value, false)
	}

	/// Put `value` at the front under `key`, returning the value it replaced.
	pub fn insert_front(&mut self, key: K, value: V) -> Option<V> {
		self.place(key, value, true)
	}

	fn place(&mut self, key: K, value: V, front: bool) -> Option<V> {
		let vacant = match self.map.entry(key) {
			hash_map::Entry::Occupied(occupied) => {
				let node = *occupied.get();
				self.unlink(node);
				self.link(node, front);
				let entry = self.nodes[node].entry.as_mut().expect("a linked node holds an entry");
				return Some(std::mem::replace(&mut entry.1, value));
			}
			hash_map::Entry::Vacant(vacant) => vacant,
		};
		let entry = Some((vacant.key().clone(), value));
		let node = match self.free.pop() {
			Some(node) => {
				self.nodes[node].entry = entry;
				node
			}
			None => {
				self.nodes.push(Node {
					entry,
					prev: None,
					next: None,
				});
				self.nodes.len() - 1
			}
		};
		vacant.insert(node);
		self.link(node, front);
		None
	}

	/// Link the unlinked `node` in at the front or the back.
	fn link(&mut self, node: usize, front: bool) {
		let Some(ends) = self.ends else {
			self.nodes[node].prev = None;
			self.nodes[node].next = None;
			self.ends = Some(Ends {
				front: node,
				back: node,
			});
			return;
		};
		if front {
			self.nodes[node].prev = None;
			self.nodes[node].next = Some(ends.front);
			self.nodes[ends.front].prev = Some(node);
			self.ends = Some(Ends { front: node, ..ends });
		} else {
			self.nodes[node].prev = Some(ends.back);
			self.nodes[node].next = None;
			self.nodes[ends.back].next = Some(node);
			self.ends = Some(Ends { back: node, ..ends });
		}
	}

	/// Take `node` out of the list, leaving its entry in place.
	fn unlink(&mut self, node: usize) {
		let Node { prev, next, .. } = self.nodes[node];
		match prev {
			Some(prev) => self.nodes[prev].next = next,
			None => {
				self.ends = next.map(|front| Ends {
					front,
					..self.ends.expect("a linked node is listed")
				})
			}
		}
		match next {
			Some(next) => self.nodes[next].prev = prev,
			None => self.ends = prev.and_then(|back| Some(Ends { back, ..self.ends? })),
		}
	}

	/// Unlink `node` and free it, returning its entry.
	fn take(&mut self, node: usize) -> (K, V) {
		self.unlink(node);
		self.free.push(node);
		self.nodes[node].entry.take().expect("a linked node holds an entry")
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
		let node = self.map.remove(key)?;
		Some(self.take(node))
	}

	/// The entry at the front.
	pub fn front(&self) -> Option<(&K, &V)> {
		let (key, value) = self.entry(self.ends?.front);
		Some((key, value))
	}

	pub fn pop_front(&mut self) -> Option<(K, V)> {
		let node = self.ends?.front;
		let (key, value) = self.take(node);
		self.map.remove(&key);
		Some((key, value))
	}

	/// Move the entry under `key`, if there is one, to the back.
	pub fn to_back<Q>(&mut self, key: &Q)
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		if let Some(&node) = self.map.get(key) {
			self.unlink(node);
			self.link(node, false);
		}
	}

	/// The entries, front to back.
	pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
		std::iter::successors(self.ends.map(|ends| ends.front), |&node| self.nodes[node].next).map(|node| {
			let (key, value) = self.entry(node);
			(key, value)
		})
	}

	/// The keys, front to back.
	pub fn keys(&self) -> impl Iterator<Item = &K> {
		self.iter().map(|(key, _)| key)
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

	proptest::proptest! {
		/// Any run of operations leaves the same entries, in the same order, as a plain list.
		#[test]
		fn matches_a_list(ops in proptest::collection::vec((0u8..5, 0u8..8, 0u32..100), 0..64)) {
			let mut map: Ordered<_, _> = Ordered::default();
			let mut list: Vec<(u8, u32)> = Vec::new();
			for (op, key, value) in ops {
				let at = list.iter().position(|(k, _)| *k == key);
				match op {
					0 | 1 => {
						let old = at.map(|at| list.remove(at).1);
						let got = match op {
							0 => { list.push((key, value)); map.insert(key, value) }
							_ => { list.insert(0, (key, value)); map.insert_front(key, value) }
						};
						proptest::prop_assert_eq!(got, old);
					}
					2 => proptest::prop_assert_eq!(map.remove(&key), at.map(|at| list.remove(at).1)),
					3 => {
						if let Some(at) = at {
							let entry = list.remove(at);
							list.push(entry);
						}
						map.to_back(&key);
					}
					_ => proptest::prop_assert_eq!(map.pop_front(), (!list.is_empty()).then(|| list.remove(0))),
				}
				let entries: Vec<_> = map.iter().map(|(k, v)| (*k, *v)).collect();
				proptest::prop_assert_eq!(&entries, &list);
				proptest::prop_assert_eq!(map.len(), list.len());
				proptest::prop_assert_eq!(map.front().map(|(k, v)| (*k, *v)), list.first().copied());
			}
		}
	}
}
