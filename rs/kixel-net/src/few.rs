//! An ordered map that keeps a lone entry inline.

use std::{borrow::Borrow, collections::BTreeMap, ops::Bound};

/// A [`BTreeMap`] for keys that nearly always hold one entry: a tree allocates a leaf with room for
/// eleven, so one tree per path costs far more than what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub enum Few<K, V> {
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
	/// Whether it holds nothing.
	pub fn is_empty(&self) -> bool {
		match self {
			Self::One(..) => false,
			Self::Many(map) => map.is_empty(),
		}
	}

	/// How many entries it holds.
	pub fn len(&self) -> usize {
		match self {
			Self::One(..) => 1,
			Self::Many(map) => map.len(),
		}
	}

	/// The value at `key`.
	#[cfg(any(test, feature = "_wire"))]
	pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
	{
		match self {
			Self::One(held, value) => (Borrow::<Q>::borrow(held) == key).then_some(value),
			Self::Many(map) => map.get(key),
		}
	}

	/// The value at `key`, to change in place.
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
		match self {
			Self::One(held, current) if *held == key => return Some(std::mem::replace(current, value)),
			Self::Many(map) if !map.is_empty() => return map.insert(key, value),
			_ => {}
		}
		*self = match std::mem::take(self) {
			Self::One(first, held) => Self::Many(BTreeMap::from([(first, held), (key, value)])),
			Self::Many(_) => Self::One(key, value),
		};
		None
	}

	/// Drop the entry at `key`, returning its value.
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

	/// Every entry, in order.
	pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
		self.range_from(Bound::Unbounded)
	}

	/// Every entry from `start` on, in order.
	pub fn range_from(&self, start: Bound<&K>) -> impl Iterator<Item = (&K, &V)> {
		let (one, many) = match self {
			Self::One(key, value) => {
				let within = match start {
					Bound::Included(start) => key >= start,
					Bound::Excluded(start) => key > start,
					Bound::Unbounded => true,
				};
				(within.then_some((key, value)), None)
			}
			Self::Many(map) => (None, Some(map.range((start, Bound::Unbounded)))),
		};
		one.into_iter().chain(many.into_iter().flatten())
	}

	/// Every key, in order.
	#[cfg(any(test, feature = "_wire"))]
	pub fn keys(&self) -> impl Iterator<Item = &K> {
		self.iter().map(|(key, _)| key)
	}

	/// The greatest key.
	#[cfg(any(test, feature = "_wire"))]
	pub fn last_key(&self) -> Option<&K> {
		match self {
			Self::One(key, _) => Some(key),
			Self::Many(map) => map.last_key_value().map(|(key, _)| key),
		}
	}

	/// Every value, in key order.
	pub fn values(&self) -> impl Iterator<Item = &V> {
		self.iter().map(|(_, value)| value)
	}
}

#[cfg(test)]
mod tests;
