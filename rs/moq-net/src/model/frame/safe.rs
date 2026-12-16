//! A segment protected by the frame's segments mutex. Only unfinished
//! reads need a copy, and only of the requested range.

use std::ops::Range;

use bytes::Bytes;

pub(super) struct Open(Vec<u8>);

impl Open {
	pub(super) fn new(capacity: usize) -> Self {
		Self(Vec::with_capacity(capacity))
	}

	pub(super) fn append(&mut self, offset: usize, src: &[u8], len: usize) {
		debug_assert_eq!(self.0.len(), offset);
		let needed = offset + src.len();
		if needed > self.0.capacity() {
			let capacity = needed.max(self.0.capacity() * 2).min(len);
			self.0.reserve_exact(capacity - offset);
		}
		self.0.extend_from_slice(src);
	}

	pub(super) fn slice(&self, range: Range<usize>, _published: impl FnOnce() -> usize) -> Bytes {
		Bytes::copy_from_slice(&self.0[range])
	}

	pub(super) fn seal(self, len: usize) -> Bytes {
		debug_assert_eq!(self.0.len(), len);
		Bytes::from(self.0)
	}

	#[cfg(test)]
	pub(super) fn capacity(&self) -> usize {
		self.0.capacity()
	}
}
