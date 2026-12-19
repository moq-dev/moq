//! A writer appends past the published prefix while readers share its allocation.

use std::{mem::MaybeUninit, ops::Range, sync::Arc};

use bytes::Bytes;

/// Heap a segment's `Arc` adds to its bytes.
pub(super) const SEGMENT_HEAP: usize = 2 * size_of::<usize>() + size_of::<Segment>();

/// Heap a `Bytes` owning part of a segment adds: `Bytes::from_owner`'s reference count
/// beside the owner.
pub(super) const OWNER_HEAP: usize = size_of::<usize>() + size_of::<Filled>();

/// Heap a sealed segment holds besides its bytes: its `Arc` and the `Bytes` owning it.
pub(super) const SEALED_HEAP: usize = SEGMENT_HEAP + OWNER_HEAP;

/// A segment that is still being written, and may still grow.
pub(super) struct Open {
	pub(super) segment: Arc<Segment>,
	// The readers' owner of its published bytes; see [`share`].
	shared: Option<Bytes>,
}

impl Open {
	/// Heap it holds besides its bytes: the segment's `Arc`.
	pub(super) const HEAP: usize = SEGMENT_HEAP;

	pub(super) fn new(capacity: usize) -> Self {
		Self {
			segment: Arc::new(Segment::new(capacity)),
			shared: None,
		}
	}

	pub(super) fn append(&mut self, offset: usize, src: &[u8], len: usize) {
		self.reserve(offset, offset + src.len(), len);
		// SAFETY: publication serializes writers, and only the prefix before offset is visible.
		unsafe { self.segment.write(offset, src) };
	}

	pub(super) fn slice(&mut self, range: Range<usize>, published: impl FnOnce() -> usize) -> Bytes {
		share(&mut self.shared, &self.segment, range, published)
	}

	pub(super) fn seal(self, len: usize) -> Bytes {
		Bytes::from_owner(Filled {
			segment: self.segment,
			len,
		})
	}

	#[cfg(test)]
	pub(super) fn capacity(&self) -> usize {
		self.segment.capacity
	}

	/// Replace the segment with a larger copy of its first `filled` bytes if it holds fewer
	/// than `needed` of the `len` it grows to.
	///
	/// Doubling keeps the copies linear in `len`, and the cap makes the last copy exactly
	/// `len`, so it seals without another. The readers' owner goes with the old segment,
	/// which then lives only as long as the slices already cut from it.
	fn reserve(&mut self, filled: usize, needed: usize, len: usize) {
		if self.segment.capacity >= needed {
			return;
		}
		let next = Segment::new(needed.max(self.segment.capacity * 2).min(len));
		let filled = Filled {
			segment: self.segment.clone(),
			len: filled,
		};
		// Safety: `next` is new, so nothing reads it yet.
		unsafe { next.write(0, filled.as_ref()) };
		self.segment = Arc::new(next);
		self.shared = None;
	}
}

/// Slice `range` of `segment`, from the owner in `shared` if it covers the range, or else
/// from a new one over the segment's first `published()` bytes that replaces it.
///
/// Readers reading up to the same published length share one owner, so reading a frame
/// still arriving allocates once per publication rather than once per reader per read. An
/// owner covers only published bytes, since the writer is still filling the rest.
pub(super) fn share(
	shared: &mut Option<Bytes>,
	segment: &Arc<Segment>,
	range: Range<usize>,
	published: impl FnOnce() -> usize,
) -> Bytes {
	if shared.as_ref().is_none_or(|owner| owner.len() < range.end) {
		let len = published();
		debug_assert!(range.end <= len && len <= segment.capacity);
		*shared = Some(Bytes::from_owner(Filled {
			segment: segment.clone(),
			len,
		}));
	}
	shared.as_ref().expect("covers the range").slice(range)
}

/// An owned heap allocation that chunked writes are copied into.
///
/// Left uninitialized, since only its published prefix is ever read, and every byte of
/// that was written before it was published. Reading past it would already race the
/// writer filling those bytes.
pub(super) struct Segment {
	data: *mut u8,
	pub(super) capacity: usize,
}

// Safety: `data` is owned (Box-allocated, freed in Drop). Publication serializes
// writers, which never rewrite published bytes; consumers only read `< written`.
unsafe impl Send for Segment {}
unsafe impl Sync for Segment {}

impl Drop for Segment {
	fn drop(&mut self) {
		// Safety: data was obtained from `Box::into_raw` of a `Box<[MaybeUninit<u8>]>` of
		// length `capacity` and is not aliased at drop (Arc refcount hit 0).
		unsafe {
			let slice = std::ptr::slice_from_raw_parts_mut(self.data.cast::<MaybeUninit<u8>>(), self.capacity);
			drop(Box::from_raw(slice));
		}
	}
}

impl Segment {
	pub(super) fn new(capacity: usize) -> Self {
		let boxed = Box::<[u8]>::new_uninit_slice(capacity);
		let capacity = boxed.len();
		let data = Box::into_raw(boxed).cast::<u8>();
		Self { data, capacity }
	}

	/// Copy `src` in at `offset`.
	///
	/// Safety: caller must be the sole writer, `offset + src.len()` must be within
	/// `capacity`, and no reader may have been handed bytes at or past `offset`.
	pub(super) unsafe fn write(&self, offset: usize, src: &[u8]) {
		debug_assert!(offset + src.len() <= self.capacity);
		unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), self.data.add(offset), src.len()) };
	}
}

/// The first `len` bytes of a [`Segment`], all written, so it can back a
/// [`Bytes::from_owner`].
struct Filled {
	segment: Arc<Segment>,
	len: usize,
}

impl AsRef<[u8]> for Filled {
	fn as_ref(&self) -> &[u8] {
		// Safety: `len` never exceeds what the producer had published when this was
		// built, and the producer never rewrites published bytes. The Arc keeps the
		// allocation alive while any reference to the slice lives.
		unsafe { std::slice::from_raw_parts(self.segment.data, self.len) }
	}
}
