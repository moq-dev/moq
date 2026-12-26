//! The Publish Group Streams under way on a link, one way.

use std::{collections::HashMap, task::Poll};

/// Where a stream stands against the link's others, higher first: by its track, as the listener
/// and then the publisher rank it, and then by its group within the track.
pub(super) type Rank = (i64, i64);

/// A stream among others.
pub(super) trait Ranked: kio::Task<Output = ()> {
	/// Where it stands now.
	fn rank(&self) -> Rank;
	/// Give it up for a better one.
	fn shed(self);
}

struct Slot<T> {
	id: u64,
	stream: T,
}

impl<T: Ranked> kio::Task for Slot<T> {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.stream.poll(waiter)
	}
}

/// At most so many streams, shedding the lowest ranked past that.
pub(super) struct Streams<T> {
	limit: usize,
	slots: kio::Tasks<Slot<T>>,
	keys: HashMap<u64, kio::TaskKey>,
	next: u64,
}

impl<T: Ranked> Streams<T> {
	pub fn new(limit: usize) -> Self {
		Self {
			limit,
			slots: kio::Tasks::new(),
			keys: HashMap::new(),
			next: 0,
		}
	}

	pub fn len(&self) -> usize {
		self.keys.len()
	}

	/// Take one more, which may itself be the one there is no room for.
	pub fn insert(&mut self, stream: T) {
		let id = self.next;
		self.next += 1;
		self.keys.insert(id, self.slots.insert(Slot { id, stream }));
		if self.keys.len() <= self.limit {
			return;
		}
		let lowest = self.slots.iter().map(|slot| (slot.stream.rank(), slot.id)).min();
		let shed = lowest
			.and_then(|(_, id)| self.keys.remove(&id))
			.and_then(|key| self.slots.remove(key));
		if let Some(slot) = shed {
			slot.stream.shed();
		}
	}

	/// Move each one on.
	pub fn poll(&mut self, waiter: &kio::Waiter) {
		let keys = &mut self.keys;
		let _ = self.slots.poll_each(waiter, |slot, ()| _ = keys.remove(&slot.id));
	}

	/// Drop them all.
	pub fn clear(&mut self) {
		self.slots = kio::Tasks::new();
		self.keys.clear();
	}
}

#[cfg(test)]
mod test;
