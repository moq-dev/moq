//! A coalescing request queue drained by request handlers.
use std::{
	borrow::Borrow,
	collections::{HashMap, VecDeque},
	hash::Hash,
};

/// Requests keyed by `K`, drained in FIFO order by a pool of handlers.
///
/// This is the state shared between requesters and the `Requests` handlers that
/// serve them (origin broadcasts, broadcast tracks, track fetches), typically
/// inside a [`kio::Shared`] so both sides work under one lock. It encodes two
/// invariants in one place:
///
/// - A request is only queued while a handler is alive to drain it
///   ([`Self::insert`] fails otherwise), so nothing waits on an empty pool.
/// - A repeat request joins the pending entry ([`Self::join`]) instead of
///   queueing a duplicate, so N requesters cost one handler round-trip.
///
/// [`Self::pop`] hands out only the key: the entry stays pending (still
/// joinable) until the caller explicitly removes it, on resolution or via
/// [`Self::drain_queued`] when the last handler leaves.
pub(super) struct RequestQueue<K, V> {
	// Every pending request: queued or already handed to a handler.
	pending: HashMap<K, Entry<V>>,
	// The queued (not yet popped) subset, FIFO. Every key here is in `pending`.
	order: VecDeque<K>,
	// Live handler count; gates `insert`.
	handlers: usize,
}

/// A pending request, and whether its key still waits in `order`.
struct Entry<V> {
	value: V,
	// Cleared by `pop`, so removing a popped entry skips scanning the queue.
	queued: bool,
}

impl<K, V> Default for RequestQueue<K, V> {
	fn default() -> Self {
		Self {
			pending: HashMap::new(),
			order: VecDeque::new(),
			handlers: 0,
		}
	}
}

impl<K: Clone + Eq + Hash, V> RequestQueue<K, V> {
	/// Join the pending request for `key`, queued or already handed out.
	pub fn join<Q>(&mut self, key: &Q) -> Option<&mut V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		self.pending.get_mut(key).map(|entry| &mut entry.value)
	}

	/// Queue a new request, handing `value` back when no handler is alive to
	/// drain it.
	///
	/// The caller should [`Self::join`] first; inserting over an existing entry
	/// would orphan it.
	pub fn insert(&mut self, key: K, value: V) -> Result<(), V> {
		if self.handlers == 0 {
			return Err(value);
		}
		let prev = self.pending.insert(key.clone(), Entry { value, queued: true });
		debug_assert!(prev.is_none(), "insert over a pending request; join it instead");
		self.order.push_back(key);
		Ok(())
	}

	/// Pop the next queued key for a handler to serve. The entry stays pending
	/// (joinable) until removed.
	pub fn pop(&mut self) -> Option<K> {
		let key = self.order.pop_front()?;
		if let Some(entry) = self.pending.get_mut(&key) {
			entry.queued = false;
		}
		Some(key)
	}

	/// The pending request for `key`, if any.
	pub fn get<Q>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		self.pending.get(key).map(|entry| &entry.value)
	}

	/// Remove and return the pending request for `key`, if any.
	pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		let entry = self.pending.remove(key)?;
		debug_assert!(!entry.queued, "remove of a queued request; take it instead");
		Some(entry.value)
	}

	/// Remove and return the pending request for `key`, purging its queue entry
	/// too, so a handler can never pop a key whose request was fulfilled
	/// elsewhere (a producer creating the track a consumer already asked for).
	pub fn take<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		let entry = self.pending.remove(key)?;
		if entry.queued {
			self.order.retain(|k| k.borrow() != key);
		}
		Some(entry.value)
	}

	/// Remove the pending request for `key` if `f` says it's the caller's own,
	/// leaving a newer entry that replaced it alone. Purges a still-queued key as
	/// [`Self::take`] does, so a handler never pops a withdrawn request.
	pub fn remove_if<Q>(&mut self, key: &Q, f: impl FnOnce(&V) -> bool) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		if !self.get(key).is_some_and(f) {
			return None;
		}
		self.take(key)
	}

	/// The key of every pending request, queued or already handed out, in no order.
	pub fn keys(&self) -> impl Iterator<Item = &K> {
		self.pending.keys()
	}

	/// Returns `true` if a queued (not yet popped) request exists.
	pub fn has_queued(&self) -> bool {
		!self.order.is_empty()
	}

	/// Returns `true` when nothing is pending, queued or handed out.
	pub fn is_empty(&self) -> bool {
		self.pending.is_empty()
	}

	/// Count a new live handler.
	pub fn add_handler(&mut self) {
		self.handlers += 1;
	}

	/// Count a handler out, returning `true` if it was the last one.
	pub fn remove_handler(&mut self) -> bool {
		self.handlers -= 1;
		self.handlers == 0
	}

	/// Returns `true` while at least one handler is alive.
	pub fn has_handlers(&self) -> bool {
		self.handlers > 0
	}

	/// Remove and return every queued (never popped) request, so the caller can
	/// reject them when the last handler leaves. Popped entries stay pending,
	/// owned by whichever handler took them.
	pub fn drain_queued(&mut self) -> Vec<V> {
		self.order
			.drain(..)
			.filter_map(|key| self.pending.remove(&key).map(|entry| entry.value))
			.collect()
	}

	/// Remove and return every pending request, queued or already handed to a
	/// handler, so the caller can reject them all on a terminal teardown.
	pub fn drain_all(&mut self) -> Vec<V> {
		self.order.clear();
		self.pending.drain().map(|(_, entry)| entry.value).collect()
	}
}

#[cfg(test)]
mod test;
