//! A keyed cache of weak handles with amortized garbage collection.

use std::{borrow::Borrow, collections::hash_map::RandomState, hash::Hash};

use super::ordered::Ordered;

/// A weak handle whose liveness and identity the model can probe.
///
/// Implemented by the weak consumer handles cached for dynamic dedup
/// ([`super::broadcast::WeakConsumer`], [`super::track::TrackWeak`]).
pub(crate) trait WeakEntry {
	/// True once the entry can go: its underlying channel closed (every producer dropped), and
	/// nothing keeps it for later lookups.
	fn is_closed(&self) -> bool;

	/// True while a producer serves the entry, which an insert under its key never replaces. An
	/// entry neither live nor closed is kept for lookups until another takes its key.
	fn is_live(&self) -> bool {
		!self.is_closed()
	}

	/// True if both handles reference the same underlying channel.
	fn same_channel(&self, other: &Self) -> bool;
}

/// Number of entries probed per insert or owner removal.
const GC_PROBE: usize = 2;

/// A keyed cache of weak handles, ordered for bounded, rotating garbage collection.
///
/// Each handle has one slot: keyed removal unlinks it immediately, including when
/// no later operation arrives. Inserts and owner removals also probe a bounded
/// window, so closed one-shot keys do not accumulate or require a whole-table scan.
pub(crate) struct WeakCache<K, V> {
	// Preserve the standard map's hasher for peer-chosen names.
	map: Ordered<K, V, RandomState>,
}

impl<K, V> Default for WeakCache<K, V> {
	fn default() -> Self {
		Self {
			map: Default::default(),
		}
	}
}

impl<K, V> WeakCache<K, V>
where
	K: Clone + Eq + Hash,
	V: WeakEntry + Clone,
{
	/// Return the handle for `key`, live or kept, ignoring a closed one.
	///
	/// Takes `&self` so a hit read through a shared guard writes nothing; a caller
	/// reclaims a closed entry it finds with [`Self::remove`].
	pub fn get<Q>(&self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.get(key).filter(|v| !v.is_closed()).cloned()
	}

	/// Insert `value` under `key`, unless a *live* entry already holds it.
	///
	/// Returns the existing live handle (leaving it in place) when the key is
	/// already live, so a caller racing to serve the same key can dedup onto it
	/// rather than replace a good entry. Otherwise inserts `value` (replacing a
	/// closed or kept entry), runs a bounded GC pass, and returns `None`.
	pub fn insert(&mut self, key: K, value: V) -> Option<V> {
		if let Some(existing) = self.map.get(&key)
			&& existing.is_live()
		{
			return Some(existing.clone());
		}

		self.map.insert(key, value);
		self.gc();
		None
	}

	/// Iterate every entry, closed ones included, for a teardown walk. A closed
	/// entry may still carry side state the walk must settle (a cancelled front's
	/// parked requesters), so nothing is filtered here.
	pub fn values(&self) -> impl Iterator<Item = &V> {
		self.map.values()
	}

	/// Remove and return the entry for `key`, if any.
	pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.remove(key)
	}

	/// Remove the entry for `key`, live or closed, only when it satisfies `f`, so an
	/// owner taking out its own entry leaves a successor's alone.
	///
	/// Also probes for closed entries, so owners leaving reclaim one-shot keys
	/// without making another insert necessary.
	pub fn remove_if<Q>(&mut self, key: &Q, f: impl FnOnce(&V) -> bool) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		let removed = match self.map.get(key) {
			Some(entry) if f(entry) => self.map.remove(key),
			_ => None,
		};
		if removed.is_some() {
			self.gc();
		}
		removed
	}

	/// True if `key` has an entry, whether live or closed-but-not-yet-reclaimed.
	pub fn contains_key<Q>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
		Q: Hash + Eq + ?Sized,
	{
		self.map.contains_key(key)
	}

	/// Probe a bounded, rotating window, unlinking closed entries in place.
	fn gc(&mut self) {
		for _ in 0..self.map.len().min(GC_PROBE) {
			let Some((key, entry)) = self.map.pop_front() else {
				break;
			};
			if !entry.is_closed() {
				self.map.insert(key, entry);
			}
		}
	}
}

#[cfg(test)]
impl<K: Clone + Eq + std::hash::Hash, V> WeakCache<K, V> {
	/// Number of entries currently in the map (live or not-yet-reclaimed).
	pub fn len(&self) -> usize {
		self.map.len()
	}
}

#[cfg(test)]
mod tests;
