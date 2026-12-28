//! Waiters bucketed by the level they need, generic over the bucket so a model checks the
//! code the channel runs.

use std::collections::VecDeque;

use crate::waiter::WaiterList;

/// A set of waiters.
pub(crate) trait Bucket: Default {
	/// Empty this bucket into a new one, keeping whatever identity it has.
	fn take(&mut self) -> Self;
	/// Whether nobody is left to wake.
	fn is_empty(&self) -> bool;
}

impl Bucket for WaiterList {
	fn take(&mut self) -> Self {
		self.take()
	}

	fn is_empty(&self) -> bool {
		self.is_empty()
	}
}

/// Drained buckets kept for reuse. A waiter remembers each list it joined, so one that
/// joined a fresh list every time would run out of records.
const SPARE: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Levels<B> {
	/// Ascending by level. A deque, as levels leave from the front and mostly join at the back.
	buckets: VecDeque<(u64, B)>,
	spare: Vec<B>,
}

impl<B> Default for Levels<B> {
	fn default() -> Self {
		Self {
			buckets: VecDeque::new(),
			spare: Vec::new(),
		}
	}
}

impl<B: Bucket> Levels<B> {
	/// The bucket of waiters for `level`.
	pub fn join(&mut self, level: u64) -> &mut B {
		let at = match self.buckets.binary_search_by_key(&level, |(level, _)| *level) {
			Ok(at) => at,
			Err(mut at) => {
				if self.buckets.len() == self.buckets.capacity() {
					// Waiters that left are only noticed here, so sweep before growing.
					self.buckets.retain(|(_, bucket)| !bucket.is_empty());
					self.buckets.reserve(self.buckets.len() + 1);
					at = self.buckets.partition_point(|(other, _)| *other < level);
				}
				self.buckets.insert(at, (level, self.spare.pop().unwrap_or_default()));
				at
			}
		};
		&mut self.buckets[at].1
	}

	/// Take every bucket whose level `reached` covers.
	pub fn drain(&mut self, reached: u64, mut out: impl FnMut(B)) {
		let met = self.buckets.partition_point(|(level, _)| *level <= reached);
		for (_, mut bucket) in self.buckets.drain(..met) {
			out(bucket.take());
			if self.spare.len() < SPARE {
				self.spare.push(bucket);
			}
		}
	}
}
