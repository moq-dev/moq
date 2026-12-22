//! Spike, never lands: a lock-free append-only log of a track's live groups, one writer to
//! many readers, with one coalesced wake per worker.
//!
//! The writer appends into fixed segments whose slots are each written once, so a reader takes
//! an entry with one acquire load and no lock. Readers on one thread share a [`Shard`]: an
//! append wakes at most one of them, the shard's leader, whose next poll wakes the rest on
//! their own thread. A second append before that poll finds the shard pending and wakes nobody.
//!
//! A log only ever holds one regular run: anything a plain append cannot say (the track's end,
//! a drop or skip, a late or replaced group) [closes](Writer::close) it. A reader takes every
//! entry before the close, then leaves for the general path.
//!
//! `bench/spike-loom` compiles this same file against `loom`.

use super::ring_sync::{Arc, AtomicBool, AtomicUsize, Mutex, OnceLock, Ordering, ThreadId, Waiter, WaiterList, Waker, thread_id, wake};

/// Entries per segment: a reader touches a shared reference count once per segment.
#[cfg(not(loom))]
const SEGMENT: usize = 32;
#[cfg(loom)]
const SEGMENT: usize = 2;

struct Segment<T> {
	slots: [OnceLock<T>; SEGMENT],
	next: OnceLock<Arc<Segment<T>>>,
}

impl<T> Segment<T> {
	fn new() -> Arc<Self> {
		Arc::new(Self {
			slots: std::array::from_fn(|_| OnceLock::new()),
			next: OnceLock::new(),
		})
	}
}

impl<T> Drop for Segment<T> {
	fn drop(&mut self) {
		// Unlinked in a loop: a chain left by a reader that lagged far behind would otherwise
		// recurse once per segment.
		let mut next = self.next.take();
		while let Some(segment) = next {
			next = Arc::try_unwrap(segment).ok().and_then(|mut segment| segment.next.take());
		}
	}
}

/// What the writer and every reader share.
struct Shared {
	closed: AtomicBool,
	shards: Mutex<Vec<Arc<Shard>>>,
	/// How many shards there are, so the writer takes the lock only when one joined.
	count: AtomicUsize,
}

/// The readers of one log on one thread.
struct Shard {
	thread: ThreadId,
	/// An append the shard's readers have yet to be told of: its leader was woken, or none was
	/// parked.
	pending: AtomicBool,
	parked: Mutex<Parked>,
}

struct Parked {
	readers: WaiterList,
	/// The reader an append wakes, by [`Reader::id`]. `None` only while no reader is parked.
	leader: Option<(usize, Waker)>,
	next_id: usize,
}

impl Shard {
	/// Take the pending mark, waking every parked reader if there was one.
	///
	/// Whoever clears the mark owes the others their wake: the append that set it woke only the
	/// leader.
	fn relay(&self) {
		if !self.pending.load(Ordering::Acquire) || !self.pending.swap(false, Ordering::AcqRel) {
			return;
		}
		self.wake_all();
	}

	fn wake_all(&self) {
		// Outside the lock, since a waker may poll its task inline.
		let mut readers = self.parked.lock().unwrap().readers.take();
		readers.wake();
	}
}

/// The one writer. Appends and closes happen under the track's own lock; [`Self::notify`]
/// need not.
pub(super) struct Writer<T> {
	shared: Arc<Shared>,
	segment: Arc<Segment<T>>,
	at: usize,
	shards: Vec<Arc<Shard>>,
}

impl<T> Writer<T> {
	pub(super) fn new() -> Self {
		Self {
			shared: Arc::new(Shared {
				closed: AtomicBool::new(false),
				shards: Mutex::new(Vec::new()),
				count: AtomicUsize::new(0),
			}),
			segment: Segment::new(),
			at: 0,
			shards: Vec::new(),
		}
	}

	/// Append `value` and wake each worker with a reader, once until it looks.
	pub(super) fn push(&mut self, value: T) {
		if self.at == SEGMENT {
			let next = Segment::new();
			let _ = self.segment.next.set(next.clone());
			self.segment = next;
			self.at = 0;
		}
		let _ = self.segment.slots[self.at].set(value);
		self.at += 1;
		self.notify();
	}

	fn notify(&mut self) {
		// No fence: a mark already set is cleared by a swap that acquires this append, and a
		// mark newly set is followed by the lock, so a reader either parked before it and is
		// woken, or parked after it and sees the append on its recheck.
		if self.shared.count.load(Ordering::Acquire) != self.shards.len() {
			self.shards = self.shared.shards.lock().unwrap().clone();
		}
		for shard in &self.shards {
			if shard.pending.swap(true, Ordering::AcqRel) {
				continue;
			}
			let leader = shard.parked.lock().unwrap().leader.as_ref().map(|(_, waker)| waker.clone());
			if let Some(leader) = leader {
				wake(leader);
			}
		}
	}

	/// Whether anyone reads it: the last reader's leaving is how a track stops paying for it.
	pub(super) fn is_read(&self) -> bool {
		Arc::strong_count(&self.shared) > 1
	}

	/// A reader of every entry appended from here on.
	pub(super) fn reader(&self) -> Reader<T> {
		let thread = thread_id();
		let mut shards = self.shared.shards.lock().unwrap();
		let shard = match shards.iter().find(|shard| shard.thread == thread) {
			Some(shard) => shard.clone(),
			None => {
				let shard = Arc::new(Shard {
					thread,
					pending: AtomicBool::new(false),
					parked: Mutex::new(Parked {
						readers: WaiterList::new(),
						leader: None,
						next_id: 0,
					}),
				});
				shards.push(shard.clone());
				self.shared.count.store(shards.len(), Ordering::Release);
				shard
			}
		};
		drop(shards);
		let id = {
			let mut parked = shard.parked.lock().unwrap();
			parked.next_id += 1;
			parked.next_id
		};
		Reader {
			shared: self.shared.clone(),
			segment: self.segment.clone(),
			at: self.at,
			shard,
			id,
		}
	}
}

impl<T> Drop for Writer<T> {
	/// Close the log: every reader takes what is left, then ends.
	fn drop(&mut self) {
		self.shared.closed.store(true, Ordering::Release);
		self.notify();
	}
}

/// What a [`Reader`] found.
pub(super) enum Next<T> {
	Entry(T),
	/// The log closed and every entry was read.
	Closed,
	/// Parked until the next append.
	Parked,
}

/// One reader's place in the log.
pub(super) struct Reader<T> {
	shared: Arc<Shared>,
	segment: Arc<Segment<T>>,
	at: usize,
	shard: Arc<Shard>,
	id: usize,
}

impl<T: Clone> Reader<T> {
	/// Hand a pending wake on to the thread's other readers. The owner calls this before
	/// anything of its own may block, or a stalled leader would strand them.
	pub(super) fn relay(&self) {
		self.shard.relay();
	}

	fn take(&mut self) -> Option<T> {
		if self.at == SEGMENT {
			let next = self.segment.next.get()?.clone();
			self.segment = next;
			self.at = 0;
		}
		let value = self.segment.slots[self.at].get()?.clone();
		self.at += 1;
		Some(value)
	}

	/// The next entry, or whether the log closed, without parking.
	fn look(&mut self) -> Option<Next<T>> {
		if let Some(value) = self.take() {
			return Some(Next::Entry(value));
		}
		if !self.shared.closed.load(Ordering::Acquire) {
			return None;
		}
		// Appended before the close, which the first look may have missed.
		Some(self.take().map_or(Next::Closed, Next::Entry))
	}

	/// The next entry, or park `waiter` for one.
	pub(super) fn poll(&mut self, waiter: &Waiter) -> Next<T> {
		loop {
			if let Some(next) = self.look() {
				return next;
			}
			// Before parking, so the next append finds the mark clear and wakes the leader.
			self.shard.relay();
			{
				let mut parked = self.shard.parked.lock().unwrap();
				waiter.register(&mut parked.readers);
				if parked.leader.as_ref().is_none_or(|(id, _)| *id == self.id)
					&& !parked.leader.as_ref().is_some_and(|(_, waker)| waker.will_wake(waiter.waker()))
				{
					parked.leader = Some((self.id, waiter.waker().clone()));
				}
			}
			// An append that found the mark set, or no leader, woke nobody for this reader, so it
			// must be seen here.
			if self.is_empty() && !self.shard.pending.load(Ordering::Acquire) {
				return Next::Parked;
			}
		}
	}

	fn is_empty(&self) -> bool {
		if self.shared.closed.load(Ordering::Acquire) {
			return false;
		}
		match self.at {
			SEGMENT => self.segment.next.get().is_none(),
			at => self.segment.slots[at].get().is_none(),
		}
	}
}

impl<T> Drop for Reader<T> {
	fn drop(&mut self) {
		let leads = {
			let mut parked = self.shard.parked.lock().unwrap();
			let leads = parked.leader.as_ref().is_some_and(|(id, _)| *id == self.id);
			if leads {
				parked.leader = None;
			}
			leads
		};
		// The others may be owed the wake this reader took: let them look, and elect another.
		if leads {
			// A swap, not a store, so it is ordered against the writer's and acquires its entry.
			self.shard.pending.swap(false, Ordering::AcqRel);
			self.shard.wake_all();
		}
	}
}

#[cfg(all(test, not(loom)))]
mod test;
