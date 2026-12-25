//! Keep the smallest key inline. A second key spills into the ordered index,
//! preserving logarithmic lookup and range scans for large grants.
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub(super) struct Map<K, V> {
	first: Option<(K, V)>,
	rest: BTreeMap<K, V>,
}

impl<K, V> Default for Map<K, V> {
	fn default() -> Self {
		Self {
			first: None,
			rest: BTreeMap::new(),
		}
	}
}

impl<K: Ord, V> Map<K, V> {
	pub(super) fn len(&self) -> usize {
		usize::from(self.first.is_some()) + self.rest.len()
	}

	pub(super) fn first_key_value(&self) -> Option<(&K, &V)> {
		self.first.as_ref().map(|(k, v)| (k, v))
	}

	pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = (&K, &V)> {
		self.first_key_value().into_iter().chain(self.rest.iter())
	}

	pub(super) fn values(&self) -> impl Iterator<Item = &V> {
		self.iter().map(|(_, v)| v)
	}

	pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
		self.first.iter_mut().map(|(_, v)| v).chain(self.rest.values_mut())
	}

	pub(super) fn range_from<'a>(&'a self, key: &K) -> impl Iterator<Item = (&'a K, &'a V)> {
		self.first_key_value()
			.filter(|(k, _)| *k >= key)
			.into_iter()
			.chain(self.rest.range(key..))
	}

	pub(super) fn at_or_after(&self, key: &K) -> Option<&K> {
		self.range_from(key).next().map(|(k, _)| k)
	}

	/// The first key strictly after `key`.
	pub(super) fn after(&self, key: &K) -> Option<&K> {
		self.range_from(key).map(|(k, _)| k).find(|k| *k != key)
	}

	pub(super) fn floor(&self, key: &K) -> Option<&K> {
		self.rest
			.range(..=key)
			.next_back()
			.or_else(|| self.first_key_value().filter(|(k, _)| *k <= key))
			.map(|(k, _)| k)
	}

	pub(super) fn get(&self, key: &K) -> Option<&V> {
		match &self.first {
			Some((k, v)) if key == k => Some(v),
			_ => self.rest.get(key),
		}
	}

	pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
		match &mut self.first {
			Some((k, v)) if key == k => Some(v),
			_ => self.rest.get_mut(key),
		}
	}

	pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
		match &mut self.first {
			None => {
				self.first = Some((key, value));
				None
			}
			Some((k, v)) if *k == key => Some(std::mem::replace(v, value)),
			Some(first) if key < first.0 => {
				let (k, v) = std::mem::replace(first, (key, value));
				self.rest.insert(k, v)
			}
			Some(_) => self.rest.insert(key, value),
		}
	}

	pub(super) fn pop_first(&mut self) -> Option<(K, V)> {
		let old = std::mem::replace(&mut self.first, self.rest.pop_first());
		self.release_empty();
		old
	}

	pub(super) fn remove(&mut self, key: &K) -> Option<V> {
		if self.first.as_ref().is_some_and(|(k, _)| k == key) {
			return self.pop_first().map(|(_, v)| v);
		}
		let old = self.rest.remove(key);
		self.release_empty();
		old
	}

	// Removing the last spill leaves an allocated B-tree root.
	fn release_empty(&mut self) {
		if self.rest.is_empty() {
			self.rest = BTreeMap::new();
		}
	}

	pub(super) fn keys(&self) -> impl DoubleEndedIterator<Item = &K> {
		self.iter().map(|(k, _)| k)
	}
}

impl<K: Ord> Map<K, usize> {
	pub(super) fn increment(&mut self, key: K) -> usize {
		if let Some(count) = self.get_mut(&key) {
			*count += 1;
			*count
		} else {
			self.insert(key, 1);
			1
		}
	}
}

impl<K: Ord, V> std::ops::Index<&K> for Map<K, V> {
	type Output = V;
	fn index(&self, key: &K) -> &V {
		self.get(key).expect("present key")
	}
}

impl<K: Ord> FromIterator<K> for Map<K, ()> {
	fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
		let mut set = Self::default();
		for key in iter {
			set.insert(key, ());
		}
		set
	}
}
