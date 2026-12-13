//! Subscription ranges and their placements usually have just one entry. Keep it inline
//! rather than allocating a tree node with room for eleven large values on every hop.

use std::{collections::BTreeMap, ops::Index};

/// Ordered range IDs, promoting to a tree when a second range arrives.
#[derive(Clone, Debug, Default)]
pub(crate) enum ById<T> {
	#[default]
	Empty,
	One(u64, T),
	Many(BTreeMap<u64, T>),
}

impl<T> ById<T> {
	pub fn len(&self) -> usize {
		match self {
			Self::Empty => 0,
			Self::One(..) => 1,
			Self::Many(map) => map.len(),
		}
	}

	pub fn get(&self, id: &u64) -> Option<&T> {
		match self {
			Self::Empty => None,
			Self::One(key, value) => (key == id).then_some(value),
			Self::Many(map) => map.get(id),
		}
	}

	/// Like [`BTreeMap::insert`], returning the value `id` held before.
	pub fn insert(&mut self, id: u64, value: T) -> Option<T> {
		let (next, replaced) = match std::mem::take(self) {
			Self::Empty => (Self::One(id, value), None),
			Self::One(key, old) if key == id => (Self::One(id, value), Some(old)),
			Self::One(key, old) => (Self::Many(BTreeMap::from([(key, old), (id, value)])), None),
			Self::Many(mut map) => {
				let replaced = map.insert(id, value);
				(Self::Many(map), replaced)
			}
		};
		*self = next;
		replaced
	}

	pub fn remove(&mut self, id: &u64) -> Option<T> {
		// Retunes remove then reinsert. Keep the tree to avoid reallocating on every edit.
		if let Self::Many(map) = self {
			return map.remove(id);
		}
		match std::mem::take(self) {
			Self::One(key, value) if key == *id => Some(value),
			other => {
				*self = other;
				None
			}
		}
	}

	pub fn iter(&self) -> impl Iterator<Item = (&u64, &T)> {
		let (one, many) = match self {
			Self::Empty => (None, Default::default()),
			Self::One(id, value) => (Some((id, value)), Default::default()),
			Self::Many(map) => (None, map.iter()),
		};
		one.into_iter().chain(many)
	}

	pub fn values(&self) -> impl Iterator<Item = &T> {
		self.iter().map(|(_, value)| value)
	}
}

impl<T> Index<&u64> for ById<T> {
	type Output = T;

	fn index(&self, id: &u64) -> &T {
		self.get(id).expect("missing range ID")
	}
}
