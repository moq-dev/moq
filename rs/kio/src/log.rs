//! CANDIDATE: a safe-Rust log of chunked append-only segments, for measuring its cost.
//!
//! Entries live in `Arc` segments of write-once `OnceLock` slots, doubling from one slot to
//! 64, published through an atomic `end`. A reader keeps a `Weak` hint to the segment it last
//! read and upgrades it once per [`Read`] (`STRONG_HINT` false), or keeps the segment itself
//! (`STRONG_HINT` true). The writer frees a segment once eviction passes all of it and no
//! read holds it.

use std::{
	collections::VecDeque,
	fmt,
	sync::{
		Arc, Mutex, OnceLock, Weak,
		atomic::{AtomicU64, Ordering},
	},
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

const FIRST_SEGMENT: usize = 1;
const MAX_SEGMENT: usize = 64;
const STRONG_HINT: bool = true;

struct Segment<T> {
	start: u64,
	slots: Box<[OnceLock<T>]>,
	next: OnceLock<Weak<Segment<T>>>,
}

impl<T> Segment<T> {
	const fn heap(capacity: usize) -> usize {
		2 * size_of::<usize>() + size_of::<Segment<T>>() + capacity * size_of::<OnceLock<T>>()
	}

	fn end(&self) -> u64 {
		self.start + self.slots.len() as u64
	}
}

struct Shared<T> {
	end: AtomicU64,
	base: AtomicU64,
	head: Mutex<Weak<Segment<T>>>,
}

/// Appends entries to a log and evicts them from its front.
pub struct Writer<T: Send + Sync + 'static> {
	shared: Arc<Shared<T>>,
	segments: VecDeque<Arc<Segment<T>>>,
	base: u64,
	end: u64,
	heap: usize,
}

impl<T: Send + Sync + 'static> Writer<T> {
	const SHARED: usize = 2 * size_of::<usize>() + size_of::<Shared<T>>();
	const LIST: usize = 4 * size_of::<Arc<Segment<T>>>();

	/// Bytes a log occupies once its first entry is appended.
	pub const HEAP: usize = Self::SHARED + Self::LIST + Segment::<T>::heap(FIRST_SEGMENT);

	/// Bytes the largest segment occupies: the most one eviction frees at once.
	pub const SEGMENT_HEAP: usize = Segment::<T>::heap(MAX_SEGMENT);

	/// An empty log whose first entry gets index `start`.
	pub fn new(start: u64) -> Self {
		Self {
			shared: Arc::new(Shared {
				end: AtomicU64::new(start),
				base: AtomicU64::new(start),
				head: Mutex::new(Weak::new()),
			}),
			segments: VecDeque::new(),
			base: start,
			end: start,
			heap: Self::SHARED,
		}
	}

	/// A reader of this log.
	pub fn reader(&self) -> Reader<T> {
		Reader {
			shared: self.shared.clone(),
			weak: Weak::new(),
			strong: None,
		}
	}

	/// One past the last committed entry.
	pub fn end(&self) -> u64 {
		self.end
	}

	/// The first entry not evicted.
	pub fn base(&self) -> u64 {
		self.base
	}

	/// Make room for the next entry.
	pub fn reserve(&mut self) {
		let capacity = match self.segments.back() {
			Some(tail) if tail.end() > self.end => return,
			Some(tail) => (tail.slots.len() * 2).min(MAX_SEGMENT),
			None => FIRST_SEGMENT,
		};
		let segment = Arc::new(Segment {
			start: self.end,
			slots: (0..capacity).map(|_| OnceLock::new()).collect(),
			next: OnceLock::new(),
		});
		match self.segments.back() {
			Some(tail) => {
				let _ = tail.next.set(Arc::downgrade(&segment));
			}
			None => *self.shared.head.lock().unwrap() = Arc::downgrade(&segment),
		}
		self.heap += Segment::<T>::heap(capacity);
		self.segments.push_back(segment);
	}

	/// Append `value` at [`Self::end`].
	pub fn push(&mut self, value: T) {
		assert!(self.end < u64::MAX, "log index overflow");
		self.reserve();
		let tail = self.segments.back().expect("reserved");
		if tail.slots[(self.end - tail.start) as usize].set(value).is_err() {
			unreachable!("each slot is written once");
		}
		self.end += 1;
		self.shared.end.store(self.end, Ordering::Release);
	}

	/// Evict every entry below `index`; past the end skips to it.
	pub fn evict(&mut self, index: u64) {
		let index = index.max(self.base);
		if index > self.base {
			self.base = index;
			self.shared.base.store(index, Ordering::Release);
		}
		if index > self.end {
			self.end = index;
			self.shared.end.store(index, Ordering::Release);
		}
		let all = index >= self.end;
		let mut dropped = false;
		while let Some(front) = self.segments.front() {
			if !all && front.end() > index {
				break;
			}
			self.heap -= Segment::<T>::heap(front.slots.len());
			self.segments.pop_front();
			dropped = true;
		}
		if dropped {
			*self.shared.head.lock().unwrap() = self.segments.front().map_or_else(Weak::new, Arc::downgrade);
		}
		if self.segments.is_empty() {
			self.segments = VecDeque::new();
		}
	}

	/// Bytes this log occupies.
	pub fn heap(&self) -> usize {
		self.heap + self.segments.capacity() * size_of::<Arc<Segment<T>>>()
	}

	/// The committed entry at `index`, unless it was evicted.
	pub fn get(&self, index: u64) -> Option<&T> {
		if index < self.base || index >= self.end {
			return None;
		}
		let at = self.segments.partition_point(|segment| segment.end() <= index);
		let segment = self.segments.get(at)?;
		segment.slots.get(usize::try_from(index.checked_sub(segment.start)?).ok()?)?.get()
	}
}

impl<T: Send + Sync + 'static> Drop for Writer<T> {
	fn drop(&mut self) {
		self.evict(self.end);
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
			.field("base", &self.base)
			.field("end", &self.end)
			.finish_non_exhaustive()
	}
}

/// Reads a log's committed entries by index, without a lock.
pub struct Reader<T> {
	shared: Arc<Shared<T>>,
	weak: Weak<Segment<T>>,
	strong: Option<Arc<Segment<T>>>,
}

/// A [`Reader`] holding its segment for a run of reads.
pub struct Read<'a, T> {
	reader: &'a mut Reader<T>,
	segment: Option<Arc<Segment<T>>>,
}

impl<T> Reader<T> {
	/// Pin the log for a run of reads.
	pub fn read(&mut self) -> Read<'_, T> {
		let segment = match STRONG_HINT {
			true => self.strong.take(),
			false => self.weak.upgrade(),
		};
		Read { reader: self, segment }
	}
}

impl<T> Drop for Read<'_, T> {
	fn drop(&mut self) {
		if STRONG_HINT {
			self.reader.strong = self.segment.take();
		}
	}
}

impl<T> Read<'_, T> {
	/// The committed entry at `index`, or `None` when nothing is committed there yet.
	pub fn get(&mut self, index: u64) -> Result<Option<&T>, Evicted> {
		let shared = &*self.reader.shared;
		if index < shared.base.load(Ordering::Acquire) {
			return Err(Evicted);
		}
		if index >= shared.end.load(Ordering::Acquire) {
			return Ok(None);
		}
		loop {
			match &self.segment {
				Some(segment) if segment.start <= index && index < segment.end() => break,
				Some(segment) if segment.start <= index => {
					self.segment = segment.next.get().and_then(Weak::upgrade);
					if !STRONG_HINT && let Some(segment) = &self.segment {
						self.reader.weak = Arc::downgrade(segment);
					}
				}
				_ => {
					let head = shared.head.lock().unwrap().upgrade();
					match head {
						Some(head) if head.start <= index => {
							if !STRONG_HINT {
								self.reader.weak = Arc::downgrade(&head);
							}
							self.segment = Some(head);
						}
						_ => return Err(Evicted),
					}
				}
			}
		}
		let segment = self.segment.as_ref().expect("found above");
		Ok(segment.slots[(index - segment.start) as usize].get())
	}
}

impl<T> Clone for Reader<T> {
	fn clone(&self) -> Self {
		Self {
			shared: self.shared.clone(),
			weak: self.weak.clone(),
			strong: self.strong.clone(),
		}
	}
}

impl<T> fmt::Debug for Reader<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Reader").finish_non_exhaustive()
	}
}
