//! An ordered map that keeps a lone entry inline.

use std::{borrow::Borrow, collections::BTreeMap};

/// A [`BTreeMap`] for keys that nearly always hold one entry: a tree allocates a leaf with room for
/// eleven, so one tree per path costs far more than what it holds.
pub(crate) enum Few<K, V> {
	/// Its only entry.
	One(K, V),
	/// None, or more than one.
	Many(BTreeMap<K, V>),
}

impl<K, V> Default for Few<K, V> {
	fn default() -> Self {
		Self::Many(BTreeMap::new())
	}
}

impl<K: Ord, V> Few<K, V> {
	pub fn is_empty(&self) -> bool {
		match self {
			Self::One(..) => false,
			Self::Many(map) => map.is_empty(),
		}
	}

	pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
	{
		match self {
			Self::One(held, value) => (Borrow::<Q>::borrow(held) == key).then_some(value),
			Self::Many(map) => map.get(key),
		}
	}

	pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
	where
		K: Borrow<Q>,
	{
		match self {
			Self::One(held, value) => (Borrow::<Q>::borrow(held) == key).then_some(value),
			Self::Many(map) => map.get_mut(key),
		}
	}

	/// Hold `value` at `key`, returning what it replaces.
	pub fn insert(&mut self, key: K, value: V) -> Option<V> {
		if let Some(held) = self.get_mut(&key) {
			return Some(std::mem::replace(held, value));
		}
		*self = match std::mem::take(self) {
			Self::One(first, held) => Self::Many(BTreeMap::from([(first, held), (key, value)])),
			Self::Many(map) if map.is_empty() => Self::One(key, value),
			Self::Many(mut map) => {
				map.insert(key, value);
				Self::Many(map)
			}
		};
		None
	}

	pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
	{
		match self {
			Self::One(held, _) if Borrow::<Q>::borrow(held) != key => None,
			Self::One(..) => match std::mem::take(self) {
				Self::One(_, value) => Some(value),
				Self::Many(_) => None,
			},
			Self::Many(map) => {
				let value = map.remove(key)?;
				if map.len() == 1
					&& let Some((key, value)) = map.pop_first()
				{
					*self = Self::One(key, value);
				}
				Some(value)
			}
		}
	}

	/// Every key, in order.
	pub fn keys(&self) -> impl Iterator<Item = &K> {
		let (one, many) = match self {
			Self::One(key, _) => (Some(key), None),
			Self::Many(map) => (None, Some(map)),
		};
		one.into_iter().chain(many.into_iter().flat_map(BTreeMap::keys))
	}
}

#[cfg(test)]
mod tests;
