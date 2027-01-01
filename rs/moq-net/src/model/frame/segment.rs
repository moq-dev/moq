//! A writer appends past the published prefix while readers share its allocation.

use std::{mem::MaybeUninit, ops::Range, sync::Arc};

use bytes::Bytes;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Heap a segment's `Arc` adds to its bytes.
pub(super) const SEGMENT_HEAP: usize = 2 * size_of::<usize>() + size_of::<Segment>();

/// Heap a `Bytes` owning part of a segment adds: `Bytes::from_owner`'s reference count
/// beside the owner.
pub(super) const OWNER_HEAP: usize = size_of::<usize>() + size_of::<Filled>();

/// Heap a sealed segment holds besides its bytes: its `Arc` and the `Bytes` owning it.
pub(super) const SEALED_HEAP: usize = SEGMENT_HEAP + OWNER_HEAP;

#[cfg(verus_keep_ghost)]
verus! {
	// TRUSTED: opaque owner, accessed only through the Bytes boundary.
	#[verifier::external_type_specification]
	#[verifier::external_body]
	pub struct ExBytes(Bytes);

	pub uninterp spec fn bytes_len(b: Bytes) -> usize;

	// TRUSTED: an allocation has one append permission. Snapshots give
	// read-only access to a prefix that will never be overwritten.
	#[verifier::external_body]
	pub tracked struct Prefix { private: () }
	#[verifier::external_body]
	pub tracked struct Init { private: () }

	impl Prefix {
		pub uninterp spec fn data(self) -> *mut u8;
		pub uninterp spec fn end(self) -> usize;

		// TRUSTED: a read snapshot covers exactly the initialized prefix and grants no write access.
		#[verifier::external_body]
		pub(super) proof fn snapshot(tracked &self) -> (tracked i: Init)
			ensures i.data() == self.data(), i.end() == self.end(),
		{ unimplemented!() }
	}

	impl Init {
		pub uninterp spec fn data(self) -> *mut u8;
		pub uninterp spec fn end(self) -> usize;

		// TRUSTED: duplicating an immutable snapshot leaves its allocation and extent unchanged.
		#[verifier::external_body]
		pub(super) proof fn duplicate(tracked &self) -> (tracked i: Init)
			ensures i == *self,
		{ unimplemented!() }
	}
}

/// A segment that is still being written, and may still grow.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct Open {
	pub(super) segment: Arc<Segment>,
	// The readers' owner of its published bytes; see [`share`].
	pub(super) shared: Option<Bytes>,
}

impl Open {
	/// Heap it holds besides its bytes: the segment's `Arc`.
	pub(super) const HEAP: usize = SEGMENT_HEAP;
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Open {
	#[cfg_attr(verus_keep_ghost, verus_spec(r =>
		with -> prefix: Tracked<Prefix>
		ensures r.segment.capacity == capacity, prefix@.data() == r.segment.data, prefix@.end() == 0,
	))]
	pub(super) fn new(capacity: usize) -> Self {
		proof_with!(=> Tracked(prefix));
		let segment = Segment::new(capacity);
		proof_with!(|= Tracked(prefix));
		Self {
			segment: Arc::new(segment),
			shared: None,
		}
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Open {
	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(prefix): Tracked<&mut Prefix>
		requires old(prefix).data() == old(self).segment.data, old(prefix).end() == offset,
			offset <= old(self).segment.capacity <= len <= super::SEGMENT, offset + src.len() <= len,
		ensures final(prefix).data() == final(self).segment.data, final(prefix).end() == offset + src.len(),
			offset + src.len() <= final(self).segment.capacity <= len,
	))]
	pub(super) fn append(&mut self, offset: usize, src: &[u8], len: usize) {
		debug_assert!(offset <= len && src.len() <= len - offset);
		proof_with!(Tracked(&mut *prefix));
		self.reserve(offset, offset + src.len(), len);
		// SAFETY: publication serializes writers, and only the prefix before offset is visible.
		unsafe {
			proof_with!(Tracked(&mut *prefix));
			self.segment.write(offset, src)
		};
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Open {
	#[cfg_attr(verus_keep_ghost, verus_spec(r =>
		with Tracked(prefix): Tracked<&Prefix>
		requires prefix.data() == self.segment.data, len == prefix.end() <= self.segment.capacity,
		ensures bytes_len(r) == len,
	))]
	pub(super) fn seal(self, len: usize) -> Bytes {
		proof_with!(Tracked(&prefix.snapshot()));
		owner(Filled {
			segment: self.segment,
			len,
		})
	}
}

impl Open {
	#[cfg(test)]
	pub(super) fn capacity(&self) -> usize {
		self.segment.capacity
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Open {
	/// Replace the segment with a larger copy of its first `filled` bytes if it holds fewer
	/// than `needed` of the `len` it grows to.
	///
	/// Doubling keeps the copies linear in `len`, and the cap makes the last copy exactly
	/// `len`, so it seals without another. The readers' owner goes with the old segment,
	/// which then lives only as long as the slices already cut from it.
	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(prefix): Tracked<&mut Prefix>
		requires old(prefix).data() == old(self).segment.data, old(prefix).end() == filled,
			filled <= old(self).segment.capacity <= len <= super::SEGMENT, filled <= needed <= len,
		ensures final(prefix).data() == final(self).segment.data, final(prefix).end() == filled,
			needed <= final(self).segment.capacity <= len,
	))]
	fn reserve(&mut self, filled: usize, needed: usize, len: usize) {
		if self.segment.capacity >= needed {
			return;
		}
		proof_with!(=> Tracked(mut fresh));
		let next = Segment::new(needed.max(self.segment.capacity * 2).min(len));
		let filled = Filled {
			segment: self.segment.clone(),
			len: filled,
		};
		// Safety: `next` is new, so nothing reads it yet.
		unsafe {
			proof_with!(Tracked(&prefix.snapshot()));
			let bytes = filled.bytes();
			proof_with!(Tracked(&mut fresh));
			next.write(0, bytes)
		};
		proof! { *prefix = fresh; }
		self.segment = Arc::new(next);
		self.shared = None;
	}
}

/// TRUSTED: Bytes retains the owner and exposes only its initialized slice.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(r =>
	with Tracked(prefix): Tracked<&Init>
	requires prefix.data() == filled.segment.data, filled.len <= prefix.end() <= filled.segment.capacity,
	ensures bytes_len(r) == filled.len,
))]
fn owner(filled: Filled) -> Bytes {
	Bytes::from_owner(filled)
}

/// TRUSTED: Bytes reports the length of the retained slice.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(r =>
	ensures r == (shared is Some && end <= bytes_len(shared->Some_0)),
))]
fn covered(shared: &Option<Bytes>, end: usize) -> bool {
	shared.as_ref().is_some_and(|owner| owner.len() >= end)
}

/// TRUSTED: Bytes checks the requested range and retains the allocation.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(
	requires shared is Some, range.start <= range.end <= bytes_len(shared->Some_0),
))]
fn slice(shared: &Option<Bytes>, range: Range<usize>) -> Bytes {
	shared.as_ref().expect("covers the range").slice(range)
}

/// Reuse an owner or construct one over the acquired, initialized bytes.
#[cfg_attr(verus_keep_ghost, verus_verify, verus_spec(
	with Tracked(prefix): Tracked<&Init>
	requires prefix.data() == segment.data, prefix.end() <= segment.capacity,
		range.start <= range.end, base + range.end <= written <= base + prefix.end(),
))]
pub(super) fn share(
	shared: &mut Option<Bytes>,
	segment: &Arc<Segment>,
	range: Range<usize>,
	base: usize,
	written: usize,
) -> Bytes {
	if !covered(shared, range.end) {
		let len = written - base;
		proof_with!(Tracked(prefix));
		let bytes = owner(Filled {
			segment: segment.clone(),
			len,
		});
		*shared = Some(bytes);
	}
	slice(shared, range)
}

/// An owned heap allocation that chunked writes are copied into.
///
/// Left uninitialized, since only its published prefix is ever read, and every byte of
/// that was written before it was published. Reading past it would already race the
/// writer filling those bytes.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct Segment {
	pub(super) data: *mut u8,
	pub(super) capacity: usize,
}

// Safety: `data` is owned (Box-allocated, freed in Drop). Publication serializes
// writers, which never rewrite published bytes; consumers only read `< written`.
unsafe impl Send for Segment {}
// SAFETY: publication serializes writes, and readers only access initialized immutable bytes.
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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Segment {
	/// TRUSTED: Box allocates exactly this capacity with a fresh unwritten tail.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with -> prefix: Tracked<Prefix>
		ensures r.capacity == capacity, prefix@.data() == r.data, prefix@.end() == 0,
	))]
	pub(super) fn new(capacity: usize) -> Self {
		let boxed = Box::<[u8]>::new_uninit_slice(capacity);
		let capacity = boxed.len();
		let data = Box::into_raw(boxed).cast::<u8>();
		proof_with!(|= Tracked::assume_new());
		Self { data, capacity }
	}

	/// Copy `src` in at `offset`.
	///
	/// Safety: caller must be the sole writer, `offset + src.len()` must be within
	/// `capacity`, and no reader may have been handed bytes at or past `offset`.
	/// TRUSTED: the raw copy initializes exactly the indicated range.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(
		with Tracked(prefix): Tracked<&mut Prefix>
		requires old(prefix).data() == self.data, old(prefix).end() == offset, offset + src.len() <= self.capacity,
		ensures final(prefix).data() == self.data, final(prefix).end() == offset + src.len(),
	))]
	pub(super) unsafe fn write(&self, offset: usize, src: &[u8]) {
		debug_assert!(offset + src.len() <= self.capacity);
		// SAFETY: the caller maintains the exclusive prefix and the bounds assertion covers the copy.
		unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), self.data.add(offset), src.len()) };
	}
}

/// The first `len` bytes of a [`Segment`], all written, so it can back a
/// [`Bytes::from_owner`].
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct Filled {
	segment: Arc<Segment>,
	len: usize,
}

impl AsRef<[u8]> for Filled {
	fn as_ref(&self) -> &[u8] {
		self.bytes()
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Filled {
	/// TRUSTED: raw slice construction preserves the Arc lifetime and exact length.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(prefix): Tracked<&Init>
		requires prefix.data() == self.segment.data, self.len <= prefix.end() <= self.segment.capacity,
		ensures r.len() == self.len,
	))]
	fn bytes(&self) -> &[u8] {
		// Safety: `len` never exceeds what the producer had published when this was
		// built, and the producer never rewrites published bytes. The Arc keeps the
		// allocation alive while any reference to the slice lives.
		unsafe { std::slice::from_raw_parts(self.segment.data, self.len) }
	}
}
