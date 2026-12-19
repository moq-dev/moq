//! An append-only log with a single writer and any number of readers.
//!
//! Readers hold the mutex only while looking up an entry. A read owns the entry
//! it borrowed, so eviction can proceed even on the thread holding the read.

use std::{
	collections::VecDeque,
	fmt,
	sync::{Arc, Mutex, PoisonError},
};

/// The entry was evicted before the reader got to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Evicted;

impl fmt::Display for Evicted {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "log entry evicted")
	}
}

impl std::error::Error for Evicted {}

struct State<T> {
	base: u64,
	entries: VecDeque<Arc<T>>,
}

impl<T> State<T> {
	fn new(base: u64) -> Self {
		Self {
			base,
			entries: VecDeque::new(),
		}
	}

	fn get(&self, index: u64) -> Result<Option<&Arc<T>>, Evicted> {
		let offset = index.checked_sub(self.base).ok_or(Evicted)?;
		Ok(usize::try_from(offset).ok().and_then(|i| self.entries.get(i)))
	}

	fn evict(&mut self, index: u64, count: usize) {
		self.base = index;
		self.entries.drain(..count);
		// Leave the deques half full so alternating pushes and pops don't
		// reallocate. This also preserves a reservation unless evicting to the end.
		let len = self.entries.len();
		if len <= self.entries.capacity() / 4 {
			self.entries.shrink_to(2 * len);
		}
	}
}

/// The sole writer of an append-only log.
pub struct Writer<T: Send + Sync + 'static> {
	// Mirror the pointers, not the values. Writer::get can lend &T directly
	// without a guard, and eviction drops T only after unlocking the reader side.
	local: State<T>,
	shared: Arc<Mutex<State<T>>>,
	reserved: bool,
}

impl<T: Send + Sync + 'static> Writer<T> {
	const SHARED: usize = crate::arc_heap::<Mutex<State<T>>>();
	const POINTERS: usize = 2 * size_of::<Arc<T>>();

	/// Heap for the shared state and the first entry in both deques.
	pub const HEAP: usize = Self::SHARED + Self::SEGMENT_HEAP;

	/// Each entry owns an allocation and one pointer in each deque.
	pub const SEGMENT_HEAP: usize = crate::arc_heap::<T>() + Self::POINTERS;

	/// Conservative heap per entry including spare capacity in both deques.
	/// Eviction shrinks them once a quarter full.
	pub const ENTRY_HEAP: usize = crate::arc_heap::<T>() + 4 * Self::POINTERS;

	/// An empty log whose first entry gets index `start`.
	pub fn new(start: u64) -> Self {
		Self {
			local: State::new(start),
			shared: Arc::new(Mutex::new(State::new(start))),
			reserved: false,
		}
	}

	/// A reader of this log.
	pub fn reader(&self) -> Reader<T> {
		Reader {
			shared: self.shared.clone(),
		}
	}

	/// Index of the first entry not evicted.
	pub fn base(&self) -> u64 {
		self.local.base
	}

	/// One past the last committed entry.
	pub fn end(&self) -> u64 {
		self.base() + self.local.entries.len() as u64
	}

	/// The committed entry at `index`, unless it was evicted.
	pub fn get(&self, index: u64) -> Option<&T> {
		self.local.get(index).ok().flatten().map(Arc::as_ref)
	}

	/// Heap held by both deques and their entries, including the next entry's
	/// allocation if reserved. The value itself arrives only at `push`.
	pub fn heap(&self) -> usize {
		let entries = &self.local.entries;
		Self::SHARED
			+ Self::POINTERS * entries.capacity()
			+ crate::arc_heap::<T>() * (entries.len() + usize::from(self.reserved))
	}

	/// Each index whose eviction frees heap, in increasing order, with [`Self::heap`] once
	/// [`Self::evict`] runs to it from here: every entry, and the deques' spare capacity
	/// once they shrink.
	pub fn evictions(&self) -> impl Iterator<Item = Eviction> + '_ {
		let (base, end) = (self.base(), self.end());
		let capacity = self.local.entries.capacity();
		let current = self.heap();
		// Evicting to the base frees only an empty log's reservation.
		let first = match base == end {
			true => base,
			false => base + 1,
		};
		(first..=end).filter_map(move |index| {
			let len = (end - index) as usize;
			// As `State::evict` shrinks.
			let capacity = match len <= capacity / 4 {
				true => 2 * len,
				false => capacity,
			};
			let reserved = self.reserved && index < end;
			let heap =
				Self::SHARED + Self::POINTERS * capacity + crate::arc_heap::<T>() * (len + usize::from(reserved));
			(heap < current).then_some(Eviction {
				index,
				heap_after: heap,
			})
		})
	}

	/// Reserve the next entry's space without publishing it.
	///
	/// # Panics
	///
	/// Panics when the index space is exhausted.
	pub fn reserve(&mut self) {
		if self.reserved {
			return;
		}
		assert!(self.end() < u64::MAX, "log index overflow");
		let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
		for entries in [&mut self.local.entries, &mut state.entries] {
			if entries.is_empty() {
				entries.reserve_exact(1);
			} else {
				entries.reserve(1);
			}
		}
		self.reserved = true;
	}

	/// Append `value` at [`Self::end`], visible to every reader once this returns.
	///
	/// # Panics
	///
	/// Panics when the index space is exhausted.
	pub fn push(&mut self, value: T) {
		self.reserve();
		let value = Arc::new(value);
		self.local.entries.push_back(value.clone());
		let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
		state.entries.push_back(value);
		self.reserved = false;
	}

	/// Evict entries below `index`. An index past the end skips to it.
	pub fn evict(&mut self, index: u64) {
		if index < self.base() || (index == self.base() && index < self.end()) {
			return;
		}
		let count = (index.min(self.end()) - self.base()) as usize;
		if index >= self.end() {
			self.reserved = false;
		}
		self.shared
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.evict(index, count);
		self.local.evict(index, count);
	}
}

impl<T: Send + Sync + 'static> Drop for Writer<T> {
	fn drop(&mut self) {
		self.evict(self.end());
	}
}

impl<T: Send + Sync + 'static> Default for Writer<T> {
	fn default() -> Self {
		Self::new(0)
	}
}

impl<T: Send + Sync + 'static> fmt::Debug for Writer<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Writer")
			.field("base", &self.base())
			.field("end", &self.end())
			.finish_non_exhaustive()
	}
}

/// Reads a log's committed entries by index.
pub struct Reader<T> {
	shared: Arc<Mutex<State<T>>>,
}

impl<T> Reader<T> {
	/// Start a run of reads. No entries are retained between runs.
	pub fn read(&mut self) -> Read<'_, T> {
		Read {
			reader: self,
			held: None,
			_thread: std::marker::PhantomData,
		}
	}
}

impl<T> Clone for Reader<T> {
	fn clone(&self) -> Self {
		Self {
			shared: self.shared.clone(),
		}
	}
}

impl<T> fmt::Debug for Reader<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Reader").finish_non_exhaustive()
	}
}

/// A run of reads from [`Reader::read`].
pub struct Read<'a, T> {
	reader: &'a mut Reader<T>,
	held: Option<Arc<T>>,
	// A read is thread-local just like the lock-free backend's epoch pin.
	_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl<T> Read<'_, T> {
	/// The committed entry at `index`, or `None` when nothing is committed there yet.
	pub fn get(&mut self, index: u64) -> Result<Option<&T>, Evicted> {
		let entry = self
			.reader
			.shared
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(index)?
			.cloned();
		// The previous entry's destructor can itself read this log.
		self.held = entry;
		Ok(self.held.as_deref())
	}
}

#[cfg(test)]
#[path = "trace.rs"]
mod trace;

#[path = "eviction.rs"]
mod eviction;
pub use eviction::Eviction;
