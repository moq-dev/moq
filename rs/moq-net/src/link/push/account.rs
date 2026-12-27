//! Which groups of a pushed track are accounted for, so it ends once all of them are.

use std::collections::{HashMap, VecDeque, hash_map::Entry};

/// The fewest groups remembered once their streams ended, in case a report names one too.
///
/// A publisher reports a group as its stream ends, so the report trails the stream by about a round
/// trip. A later one would end the track a group early, so this is as many streams as a
/// [link](super::Limits::groups) has under way at once by default, all of them one track's. One
/// that allows more remembers as many.
const RECENT: usize = 1024;

/// The groups of one track accounted for, by a stream that named its group, a report that its
/// stream may never do so, or both. Each counts once.
pub(super) struct Counted {
	total: u64,
	/// Those that may be named again, and when each last [passed](Self::pass), or `None` while a
	/// stream still carries it: one may be reported however late while it is.
	known: HashMap<u64, Option<u64>>,
	/// Those reported or whose stream ended, oldest first, and which pass each entry is.
	past: VecDeque<(u64, u64)>,
	/// How many passes there were.
	passes: u64,
	/// The most kept in `past`.
	limit: usize,
}

impl Counted {
	/// None yet, on a link that takes so many `groups` at once.
	pub fn new(groups: usize) -> Self {
		Self {
			total: 0,
			known: HashMap::new(),
			past: VecDeque::new(),
			passes: 0,
			limit: groups.max(RECENT),
		}
	}

	/// How many there are.
	pub fn total(&self) -> u64 {
		self.total
	}

	/// The publisher reported the group at `start`.
	pub fn dropped(&mut self, start: u64) {
		if !self.known.contains_key(&start) {
			self.total += 1;
			self.pass(start);
		}
	}

	/// A stream says it carries the group at `start`. Returns whether it is the only one to.
	fn arrived(&mut self, start: u64) -> bool {
		match self.known.entry(start) {
			Entry::Occupied(mut entry) => entry.insert(None).is_some(),
			Entry::Vacant(entry) => {
				entry.insert(None);
				self.total += 1;
				true
			}
		}
	}

	/// The stream that carried the group at `start` is over.
	fn closed(&mut self, start: u64) {
		self.pass(start);
	}

	/// Remember the group at `start` as the latest past, forgetting the longest past once there are
	/// too many.
	fn pass(&mut self, start: u64) {
		self.passes += 1;
		self.known.insert(start, Some(self.passes));
		self.past.push_back((start, self.passes));
		if self.past.len() > self.limit
			&& let Some((oldest, pass)) = self.past.pop_front()
			// A stream that came after the report passes again as it ends, which counts instead.
			&& let Entry::Occupied(entry) = self.known.entry(oldest)
			&& *entry.get() == Some(pass)
		{
			entry.remove();
		}
	}
}

/// A stream that says which group it carries, until it is over.
pub(super) struct Arrival {
	counted: kio::Shared<Counted>,
	start: u64,
	/// Not for a second stream of one group, which is not the one to end it.
	only: bool,
}

impl Arrival {
	pub fn new(counted: kio::Shared<Counted>, start: u64) -> Self {
		let only = counted.lock().arrived(start);
		Self { counted, start, only }
	}
}

impl Drop for Arrival {
	fn drop(&mut self) {
		if self.only {
			self.counted.lock().closed(self.start);
		}
	}
}

#[cfg(test)]
mod test;
