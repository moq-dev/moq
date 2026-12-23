use std::collections::{BTreeMap, VecDeque};

use bytes::{Buf, Bytes};

/// Helper to assemble unordered stream frames into an ordered stream
///
/// A large frame that arrives in order is kept as the slice of its packet it came in, and a smaller
/// one is copied whole. Out-of-order bytes, and runs of tiny frames, are copied into a page at their
/// offset, allocated once a byte lands there, so inserting a frame costs its own bytes and never
/// moves another's.
///
/// Callers bound `end - bytes_read` by the window they granted (stream flow control, or
/// `crypto_buffer_size`). The pages cover no more than that span and the rest of the page at each
/// end of it, however the peer splits or orders its frames.
#[derive(Debug, Default)]
pub(super) struct Assembler {
	/// Slices holding every byte from `bytes_read` up to `sliced`, in order and none empty
	slices: VecDeque<Bytes>,
	/// Bytes from `sliced` on, by offset over `PAGE`. Each page holds at least one of them.
	///
	/// A map rather than a list with a slot per page, which a lone distant frame would make long.
	pages: BTreeMap<u64, Box<Page>>,
	/// The stream offset immediately after the bytes consumed by the application.
	bytes_read: u64,
	/// The stream offset immediately after the bytes in `slices`.
	sliced: u64,
}

impl Assembler {
	pub(super) const fn new() -> Self {
		Self {
			slices: VecDeque::new(),
			pages: BTreeMap::new(),
			bytes_read: 0,
			sliced: 0,
		}
	}

	/// Get the next chunk
	pub(super) fn read(&mut self, max_length: usize) -> Option<Bytes> {
		if let Some(front) = self.slices.front_mut() {
			let chunk = if max_length < front.len() {
				front.split_to(max_length)
			} else {
				let chunk = self.slices.pop_front()?;
				// Keep what a burst reuses
				if self.slices.is_empty() && self.slices.capacity() > SPARE_SLICES {
					self.slices.shrink_to(SPARE_SLICES);
				}
				chunk
			};
			self.bytes_read += chunk.len() as u64;
			return Some(chunk);
		}

		let len = (self.first_gap(self.bytes_read.saturating_add(max_length as u64)) - self.bytes_read) as usize;
		if len == 0 {
			return None;
		}
		let mut chunk = Vec::with_capacity(len);
		while chunk.len() < len {
			let page = self.pages.first_entry()?;
			let start = (self.bytes_read % PAGE as u64) as usize;
			let end = PAGE.min(start + len - chunk.len());
			chunk.extend_from_slice(&page.get().data[start..end]);
			self.bytes_read += (end - start) as u64;
			if !page.get().any_from(end) {
				page.remove();
			}
		}
		self.sliced = self.bytes_read;
		Some(chunk.into())
	}

	/// Buffer a frame, a slice of a packet of `packet_len` bytes
	pub(super) fn insert(&mut self, offset: u64, mut bytes: Bytes, packet_len: usize) {
		debug_assert!(
			bytes.len() <= packet_len,
			"frame of {} bytes in a packet of {packet_len}",
			bytes.len(),
		);
		let duplicate = self.sliced.saturating_sub(offset);
		if duplicate >= bytes.len() as u64 {
			return;
		}
		bytes.advance(duplicate as usize);
		let offset = offset + duplicate;

		if offset > self.sliced {
			self.write(offset, &bytes);
			return;
		}
		if bytes.len() >= MIN_SLICE && bytes.len() >= packet_len / 2 {
			self.slices.push_back(bytes);
		} else if bytes.len() >= MIN_COPY || self.slices.back().is_none_or(|last| last.len() >= MIN_COPY) {
			self.slices.push_back(bytes.to_vec().into());
		} else {
			// One of a run of tiny frames, which a page gathers
			self.write(offset, &bytes);
			return;
		}
		self.sliced += self.slices.back().map_or(0, Bytes::len) as u64;
		self.release_pages();
	}

	/// Copy `data` into the pages it covers
	fn write(&mut self, mut offset: u64, mut data: &[u8]) {
		while !data.is_empty() {
			let at = (offset % PAGE as u64) as usize;
			let (head, tail) = data.split_at(data.len().min(PAGE - at));
			self.pages.entry(offset / PAGE as u64).or_default().write(at, head);
			offset += head.len() as u64;
			data = tail;
		}
	}

	/// Drop the pages left without a byte from `sliced` on
	fn release_pages(&mut self) {
		while let Some(page) = self.pages.first_entry() {
			let start = self.sliced.saturating_sub(page.key() * PAGE as u64);
			if start < PAGE as u64 && page.get().any_from(start as usize) {
				break;
			}
			page.remove();
		}
	}

	/// Number of bytes consumed by the application
	pub(super) fn bytes_read(&self) -> u64 {
		self.bytes_read
	}

	/// Number of bytes before `end` the application has yet to read, received or not
	pub(super) fn unread_before(&self, end: u64) -> u64 {
		end.saturating_sub(self.bytes_read)
	}

	/// Whether every byte from `bytes_read` up to `end` is buffered without gaps.
	pub(super) fn is_contiguous_to(&self, end: u64) -> bool {
		self.first_gap(end) >= end
	}

	/// The offset of the first gap, or `limit` if the bytes before it have none
	fn first_gap(&self, limit: u64) -> u64 {
		let mut at = self.sliced;
		for (&index, page) in &self.pages {
			// A gap leaves `at` short of the page's end, where the next page does not match
			if at >= limit || index != at / PAGE as u64 {
				break;
			}
			at += page.run((at % PAGE as u64) as usize) as u64;
		}
		at.min(limit)
	}

	/// Discard buffered data at or past `end`, and the storage behind it
	///
	/// Costs what it discards: only the first cut into a slice copies what is left of it.
	pub(super) fn truncate(&mut self, end: u64) {
		if end < self.sliced {
			// Every page is past `end`
			self.pages.clear();
			while self.sliced > end
				&& let Some(slice) = self.slices.pop_back()
			{
				self.sliced -= slice.len() as u64;
				// A shorter slice would free nothing. Later cuts find what is left in a page.
				let kept = end.saturating_sub(self.sliced).min(slice.len() as u64);
				self.write(self.sliced, &slice[..kept as usize]);
			}
			// Only once half empty, so repeated cuts reallocate in proportion to what they drop
			if self.slices.len() < self.slices.capacity().div_ceil(2) {
				self.slices.shrink_to_fit();
			}
			return;
		}
		while let Some(mut page) = self.pages.last_entry() {
			let start = page.key() * PAGE as u64;
			let kept = end.saturating_sub(start).min(PAGE as u64) as usize;
			page.get_mut().clear_from(kept);
			if page.get().any_from(self.sliced.saturating_sub(start) as usize) {
				break;
			}
			page.remove();
		}
	}

	/// Discard all buffered data, and the storage behind it
	pub(super) fn clear(&mut self) {
		self.slices = VecDeque::new();
		self.pages.clear();
		self.sliced = self.bytes_read;
	}
}

/// The bytes received of one page of the stream
#[derive(Debug)]
struct Page {
	/// A bit per byte of `data`, set once it is received
	present: [u64; PAGE / 64],
	/// Zero where not yet received
	data: [u8; PAGE],
}

impl Default for Page {
	fn default() -> Self {
		Self {
			present: [0; PAGE / 64],
			data: [0; PAGE],
		}
	}
}

impl Page {
	/// Store `data`, which is not empty and fits in the page from `at`
	fn write(&mut self, at: usize, data: &[u8]) {
		// A retransmission carries the same bytes, so overwriting received ones is harmless
		self.data[at..at + data.len()].copy_from_slice(data);
		let last = at + data.len() - 1;
		let (from, to) = (u64::MAX << (at % 64), u64::MAX >> (63 - last % 64));
		if at / 64 == last / 64 {
			self.present[at / 64] |= from & to;
			return;
		}
		self.present[at / 64] |= from;
		self.present[at / 64 + 1..last / 64].fill(u64::MAX);
		self.present[last / 64] |= to;
	}

	/// Number of received bytes in a row from `from`, which is in the page
	fn run(&self, from: usize) -> usize {
		let mut word = from / 64;
		let mut missing = !self.present[word] & (u64::MAX << (from % 64));
		while missing == 0 {
			word += 1;
			let Some(present) = self.present.get(word) else {
				return PAGE - from;
			};
			missing = !present;
		}
		word * 64 + missing.trailing_zeros() as usize - from
	}

	/// Whether any byte at or past `from` was received
	fn any_from(&self, from: usize) -> bool {
		from < PAGE
			&& (self.present[from / 64] >> (from % 64) != 0
				|| self.present[from / 64 + 1..].iter().any(|&word| word != 0))
	}

	/// Forget the bytes at or past `from`
	fn clear_from(&mut self, from: usize) {
		if from < PAGE {
			self.present[from / 64] &= !(u64::MAX << (from % 64));
			self.present[from / 64 + 1..].fill(0);
		}
	}
}

/// Bytes of the stream a page covers
///
/// A page is what a stream holds beyond its credit, so it is smaller than most packets.
const PAGE: usize = 1024;

/// Smallest frame kept as a slice of its packet, which stays allocated with the slice.
const MIN_SLICE: usize = 1024;

/// Smallest in-order frame always worth an allocation of its own, a few times what tracking it takes.
/// A smaller one gets its own only after one this large, so tracking them stays in proportion.
const MIN_COPY: usize = 256;

/// Slice slots a stream keeps once read, so one read as it arrives reuses them. About one
/// packet's worth of memory.
const SPARE_SLICES: usize = 32;

#[cfg(test)]
mod test;
