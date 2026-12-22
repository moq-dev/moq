//! A group's committed frames: one [`Writer`] appends and evicts, and any number of cursors
//! read by index, without the group's lock.
//!
//! The first entry sits inline and the rest in fixed segments of 4, 8, 16, 32, then 64 slots,
//! so a one-frame group allocates nothing and no buffer ever grows or moves. A log that
//! empties starts over, its next entry inline again.
//!
//! One `RwLock` covers it all. Only the writer takes it for writing, and only under the
//! group's write guard, so a read under any group guard never meets a waiting writer and
//! reads may nest there. A cursor holds no group guard, so it takes one read at a time and
//! nothing between batches, and one waiting at the end checks an atomic instead: readers
//! taking the lock there only to find nothing cost up to 70% on 4 to 16 threads, most of it
//! under the group's guard, where every other reader waits. Nothing is allocated for a
//! segment, nor any entry dropped, while the lock is held for writing.
//!
//! Segments follow a fixed progression, so four indices place every slot: the writer keeps
//! them beside the lock and accounts for its heap without taking it.

use std::collections::VecDeque;
use std::sync::{
	PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
	atomic::{AtomicUsize, Ordering},
};

/// Slots in the first segment. Each later one doubles, up to [`LARGEST`].
const SMALLEST: usize = 4;

/// Slots in every segment past the [`GROWING`] ones.
const LARGEST: usize = SMALLEST << GROWING;

/// Segments smaller than [`LARGEST`].
const GROWING: usize = 4;

/// Slots in all of the segments smaller than [`LARGEST`].
const GROWN: usize = LARGEST - SMALLEST;

/// The slots before segment `at`, counted from the first segment's.
const fn segment_start(at: usize) -> usize {
	match at {
		0..=GROWING => SMALLEST * ((1 << at) - 1),
		_ => GROWN + LARGEST * (at - GROWING),
	}
}

/// The segment holding slot `offset`, counted from the first segment's.
const fn segment_of(offset: usize) -> usize {
	match offset < GROWN {
		true => (offset / SMALLEST + 1).ilog2() as usize,
		false => GROWING + (offset - GROWN) / LARGEST,
	}
}

/// Up to its fixed capacity of slots, filled in order and each emptied in place.
type Segment<T> = Vec<Option<T>>;

/// Which indices a log holds.
#[derive(Clone, Copy, Default)]
struct Span {
	// The first entry not evicted.
	base: usize,
	// One past the last entry.
	end: usize,
	// The entry held inline, the first since the log was last empty.
	inline: usize,
}

impl Span {
	/// An empty log whose next entry gets `index`.
	fn empty(index: usize) -> Self {
		Self {
			base: index,
			end: index,
			inline: index,
		}
	}

	/// Where `index` falls among the segments' slots, or `None` for the inline one.
	fn offset(&self, index: usize) -> Option<usize> {
		(index - self.inline).checked_sub(1)
	}

	/// The oldest segment an entry at or past `base` may need.
	fn oldest(&self, base: usize) -> usize {
		self.offset(base).map_or(0, segment_of)
	}
}

/// The entries themselves, shared by the writer and every cursor.
pub(in super::super) struct Log<T> {
	slots: RwLock<Slots<T>>,
	// Mirrors the span's end, so a reader waiting there leaves the lock alone.
	end: AtomicUsize,
}

struct Slots<T> {
	span: Span,
	first: Option<T>,
	// From the oldest one still holding an entry.
	segments: VecDeque<Segment<T>>,
}

impl<T> Default for Log<T> {
	fn default() -> Self {
		Self {
			slots: RwLock::new(Slots {
				span: Span::default(),
				first: None,
				segments: VecDeque::new(),
			}),
			end: AtomicUsize::new(0),
		}
	}
}

impl<T> Log<T> {
	/// Lock the log to read entries, holding up its writer until dropped.
	#[inline]
	pub(super) fn read(&self) -> Read<'_, T> {
		Read(self.slots.read().unwrap_or_else(PoisonError::into_inner))
	}

	/// Lock the log to read on from `index`, unless nothing was committed there yet.
	#[inline]
	pub(super) fn read_from(&self, index: usize) -> Option<Read<'_, T>> {
		(index < self.end.load(Ordering::Acquire)).then(|| self.read())
	}

	/// Lock the log to change what it holds to `span`.
	fn write(&self, span: Span) -> RwLockWriteGuard<'_, Slots<T>> {
		let mut slots = self.slots.write().unwrap_or_else(PoisonError::into_inner);
		slots.span = span;
		self.end.store(span.end, Ordering::Release);
		slots
	}
}

/// A log locked for reading.
pub(super) struct Read<'a, T>(RwLockReadGuard<'a, Slots<T>>);

impl<T> Read<'_, T> {
	/// The entry at `index`, or `None` if it was evicted or is not committed yet: the group's
	/// state tells which.
	#[inline]
	pub fn get(&self, index: usize) -> Option<&T> {
		let slots = &*self.0;
		if !(slots.span.base..slots.span.end).contains(&index) {
			return None;
		}
		let Some(offset) = slots.span.offset(index) else {
			return slots.first.as_ref();
		};
		let at = segment_of(offset);
		let segment = slots.segments.get(at - slots.span.oldest(slots.span.base))?;
		segment.get(offset - segment_start(at))?.as_ref()
	}
}

/// The sole writer of a [`Log`], which each write is handed: it lives in the group's shared
/// allocation, while this stays under the group's lock.
pub(super) struct Writer<T> {
	// Mirrors the log's own, which only this writer changes.
	span: Span,
	// One past the last index with a slot.
	room: usize,
	// The segment reserved for the next entry, until that is written.
	spare: Option<Segment<T>>,
}

impl<T> Default for Writer<T> {
	fn default() -> Self {
		Self {
			span: Span::default(),
			room: 1,
			spare: None,
		}
	}
}

impl<T> Writer<T> {
	/// A segment's place in the list of them, with room for the list to double.
	const LINK: usize = 2 * size_of::<Segment<T>>();

	/// Heap the largest segment occupies: the most one eviction step frees.
	pub const SEGMENT_HEAP: usize = LARGEST * size_of::<Option<T>>() + Self::LINK;

	/// Heap per entry of a full largest segment.
	pub const ENTRY_HEAP: usize = Self::SEGMENT_HEAP.div_ceil(LARGEST);

	/// Index of the first entry not evicted.
	pub fn base(&self) -> usize {
		self.span.base
	}

	/// One past the last entry.
	pub fn end(&self) -> usize {
		self.span.end
	}

	/// Heap the log's segments occupy, any reserved one included. The inline slot is part of
	/// the [`Log`] itself.
	pub fn heap(&self) -> usize {
		self.heap_after(self.span.base)
	}

	/// What [`Self::heap`] would be after [`Self::evict`] to `index`.
	pub fn heap_after(&self, index: usize) -> usize {
		let base = index.max(self.span.base);
		// The slots allocated past the inline one, unless evicting that far empties the log.
		let slots = match base >= self.span.end {
			true => 0,
			false => self.room - self.span.inline - 1,
		};
		if slots == 0 {
			return 0;
		}
		let oldest = self.span.oldest(base);
		let segments = segment_of(slots - 1) - oldest + 1;
		(slots - segment_start(oldest)) * size_of::<Option<T>>() + segments * Self::LINK
	}

	/// Allocate the next entry's slot, if it has none, without publishing it. Returns what that
	/// adds to [`Self::heap`].
	pub fn reserve(&mut self) -> usize {
		if self.span.end < self.room {
			return 0;
		}
		let before = self.heap();
		let at = segment_of(self.room - self.span.inline - 1);
		let capacity = segment_start(at + 1) - segment_start(at);
		self.spare = Some(Vec::with_capacity(capacity));
		// An index near the end of the space, which a peer may choose, needs no slots past it.
		self.room = self.room.saturating_add(capacity);
		self.heap() - before
	}

	/// Append `value` to `log` at [`Self::end`], visible to every reader once this returns.
	pub fn push(&mut self, log: &Log<T>, value: T) {
		self.reserve();
		let spare = self.spare.take();
		let inline = self.span.end == self.span.inline;
		self.span.end += 1;

		let mut slots = log.write(self.span);
		slots.segments.extend(spare);
		match slots.segments.back_mut() {
			Some(segment) if !inline => segment.push(Some(value)),
			_ => slots.first = Some(value),
		}
	}

	/// Evict the entries below `index` from `log` and return them, for the caller to drop
	/// once the log is unlocked. An index past the end skips to it.
	pub fn evict(&mut self, log: &Log<T>, index: usize) -> Evicted<T> {
		let before = self.span;
		if index <= before.base {
			return Evicted::default();
		}
		if index >= before.end {
			*self = Self {
				span: Span::empty(index),
				room: index.saturating_add(1),
				spare: None,
			};
			let mut slots = log.write(self.span);
			return Evicted {
				first: slots.first.take(),
				segments: std::mem::take(&mut slots.segments),
				rest: Vec::new(),
			};
		}

		self.span.base = index;
		// Entries remain, so the evicted ones include the inline one and end in the segment
		// `index` falls in, which stays.
		let oldest = before.oldest(before.base);
		let kept = self.span.oldest(index);
		let start = segment_start(kept);
		let offset = |index| self.span.offset(index).unwrap_or(0).saturating_sub(start);
		let (from, to) = (offset(before.base), offset(index));
		let mut evicted = Evicted {
			first: None,
			segments: VecDeque::with_capacity(kept - oldest),
			rest: Vec::with_capacity(to - from),
		};

		let mut slots = log.write(self.span);
		evicted.first = slots.first.take();
		evicted.segments.extend(slots.segments.drain(..kept - oldest));
		if let Some(segment) = slots.segments.front_mut() {
			evicted
				.rest
				.extend(segment[from..to].iter_mut().filter_map(Option::take));
		}
		drop(slots);
		evicted
	}
}

/// Entries [`Writer::evict`] took out of a log.
pub(super) struct Evicted<T> {
	first: Option<T>,
	segments: VecDeque<Segment<T>>,
	// Those from the oldest segment left.
	rest: Vec<T>,
}

impl<T> Default for Evicted<T> {
	fn default() -> Self {
		Self {
			first: None,
			segments: VecDeque::new(),
			rest: Vec::new(),
		}
	}
}

impl<T> Evicted<T> {
	/// The entries, oldest first.
	pub fn iter(&self) -> impl Iterator<Item = &T> {
		let segments = self.segments.iter().flatten().flatten();
		self.first.iter().chain(segments).chain(&self.rest)
	}
}

#[cfg(test)]
mod test;
