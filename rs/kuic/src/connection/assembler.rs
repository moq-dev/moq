use std::{
	cmp::{Ordering, max},
	collections::VecDeque,
	mem,
};

use bytes::{Buf, Bytes};

/// Helper to assemble unordered stream frames into an ordered stream
///
/// Callers bound `end - bytes_read` by the window they granted (stream flow control, or
/// `crypto_buffer_size`), which in turn bounds the dense storage loss can switch to.
#[derive(Debug, Default)]
pub(super) struct Assembler {
	store: Store,
	/// The stream offset immediately after the bytes consumed by the application.
	bytes_read: u64,
	end: u64,
}

#[derive(Debug)]
enum Store {
	/// Frames kept as received, without copying, and compacted when fragmented
	Chunks(Chunks),
	/// One copy of the unread window, used while too many gaps split it to track spans
	///
	/// Boxed so the rare mode does not grow every stream's assembler.
	Dense(Box<Dense>),
}

impl Default for Store {
	fn default() -> Self {
		Self::Chunks(Chunks::new())
	}
}

impl Assembler {
	pub(super) const fn new() -> Self {
		Self {
			store: Store::Chunks(Chunks::new()),
			bytes_read: 0,
			end: 0,
		}
	}

	/// Get the next chunk
	///
	/// Callers read until `None`, which releases the storage the chunks read leave over.
	pub(super) fn read(&mut self, max_length: usize) -> Option<Bytes> {
		let chunk = match &mut self.store {
			Store::Chunks(chunks) => {
				let Some(chunk) = chunks.read(self.bytes_read, max_length) else {
					// Not after each chunk, which would copy those about to be read
					chunks.compact_over_allocated(self.bytes_read, self.end);
					chunks.release_spare();
					return None;
				};
				chunk
			}
			Store::Dense(dense) => {
				let chunk = dense.read(self.bytes_read, max_length)?;
				if dense.bytes.is_empty() {
					self.store = Store::default();
				}
				chunk
			}
		};
		self.bytes_read += chunk.len() as u64;
		Some(chunk)
	}

	// Note: If a packet contains many frames from the same stream, the estimated over-allocation
	// will be much higher because we are counting the same allocation multiple times.
	pub(super) fn insert(&mut self, mut offset: u64, mut bytes: Bytes, allocation_size: usize) {
		debug_assert!(
			bytes.len() <= allocation_size,
			"allocation_size less than bytes.len(): {:?} < {:?}",
			allocation_size,
			bytes.len()
		);
		self.end = self.end.max(offset + bytes.len() as u64);
		if offset < self.bytes_read {
			if (offset + bytes.len() as u64) <= self.bytes_read {
				return;
			} else {
				let diff = self.bytes_read - offset;
				offset += diff;
				bytes.advance(diff as usize);
			}
		}

		match &mut self.store {
			Store::Chunks(chunks) => {
				if !chunks.insert(self.bytes_read, self.end, offset, bytes, allocation_size) {
					return;
				}
				// Too many disjoint spans to track one by one: copy them into one buffer
				let Store::Chunks(chunks) = mem::take(&mut self.store) else {
					unreachable!()
				};
				self.store = Store::Dense(Dense::new(self.bytes_read, chunks.data));
			}
			Store::Dense(dense) => {
				if bytes.is_empty() {
					return;
				}
				dense.write(self.bytes_read, offset, &bytes);
			}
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
		match &self.store {
			Store::Chunks(chunks) => chunks.is_contiguous_to(self.bytes_read, end),
			Store::Dense(dense) => self.bytes_read + dense.run(self.bytes_read, end) >= end,
		}
	}

	/// Discard buffered data at or past `end`, and the storage behind it
	pub(super) fn truncate(&mut self, end: u64) {
		// Bytes past `end` will never be buffered again; `insert` bounds unique bytes by `self.end`
		self.end = self.end.min(end.max(self.bytes_read));
		match &mut self.store {
			Store::Chunks(chunks) => chunks.truncate(self.bytes_read, self.end, end),
			Store::Dense(dense) => {
				dense.truncate(self.bytes_read, end);
				if dense.bytes.is_empty() {
					self.store = Store::default();
				}
			}
		}
	}

	/// Discard all buffered data, and the storage behind it
	pub(super) fn clear(&mut self) {
		self.store = Store::default();
	}
}

/// Received frames, kept as the reference-counted buffers they arrived in
#[derive(Debug, Default)]
struct Chunks {
	/// Buffered chunks, in `Buffer::cmp` order
	data: VecDeque<Buffer>,
	/// Total number of buffered bytes, including duplicates.
	buffered: usize,
	/// Estimated number of allocated bytes, will never be less than `buffered`.
	allocated: usize,
}

impl Chunks {
	const fn new() -> Self {
		Self {
			data: VecDeque::new(),
			buffered: 0,
			allocated: 0,
		}
	}

	fn read(&mut self, bytes_read: u64, max_length: usize) -> Option<Bytes> {
		while self.data.front()?.end() <= bytes_read {
			// Next buffer ends before the current read index
			let front = self.data.pop_front().unwrap();
			self.buffered -= front.bytes.len();
			self.allocated -= front.allocation_size;
		}

		if self.data.front()?.offset > bytes_read {
			// Next buffer starts after the current read index
			return None;
		}

		let mut front = self.data.pop_front()?;
		if let Some(skip) = bytes_read.checked_sub(front.offset) {
			// Advance front to the slice of useful data
			front.bytes.advance(skip as usize);
			front.offset = bytes_read;
			self.buffered -= skip as usize;
		}

		let chunk = if max_length < front.bytes.len() {
			// Take a prefix of the front buffer and reinsert the remainder
			let chunk = front.bytes.split_to(max_length);
			front.offset += max_length as u64;
			let idx = self.data.iter().take_while(|other| **other < front).count();
			self.data.insert(idx, front);
			chunk
		} else {
			// Take the entirety of the front buffer
			self.allocated -= front.allocation_size;
			front.bytes
		};

		self.buffered -= chunk.len();
		Some(chunk)
	}

	/// Copy fragmented chunk data to new chunks
	///
	/// This makes sure we're not unnecessarily holding on to many larger allocations.
	/// We merge contiguous chunks in the process of doing so, each run into an allocation of its
	/// own so that dropping one frees its bytes. Bytes before `start` are treated as already
	/// delivered and discarded.
	fn defragment(&mut self, start: u64) {
		// Chunks smaller than min_chunk_size are merged regardless of fragmentation
		let min_chunk_size = max(self.buffered.div_ceil(MAX_CHUNKS), MIN_RETAINED_CHUNK_SIZE);
		let mut buffers = mem::take(&mut self.data);
		self.buffered = 0;
		self.allocated = 0;
		let mut offset = start;
		// Overlap is resolved by try_mark_defragment, which leaves a duplicate empty
		buffers.retain_mut(|chunk| {
			chunk.try_mark_defragment(offset);
			offset = chunk.end();
			!chunk.bytes.is_empty()
		});
		let retained = |chunk: &Buffer| chunk.defragmented && chunk.bytes.len() >= min_chunk_size;
		let merges = |a: &Buffer, b: &Buffer| !retained(a) && !retained(b) && a.end() == b.offset;
		let buffers = buffers.make_contiguous();
		self.data.reserve_exact(buffers.chunk_by(merges).count());
		for run in buffers.chunk_by_mut(merges) {
			let offset = run[0].offset;
			let buffer = if retained(&run[0]) {
				let bytes = mem::take(&mut run[0].bytes);
				Buffer { bytes, ..run[0] }
			} else {
				let mut bytes = Vec::with_capacity(run.iter().map(|chunk| chunk.bytes.len()).sum());
				for chunk in run {
					bytes.extend_from_slice(&chunk.bytes);
				}
				Buffer::new_defragmented(offset, bytes.into())
			};
			self.buffered += buffer.bytes.len();
			self.allocated += buffer.allocation_size;
			self.data.push_back(buffer);
		}
	}

	/// Buffer a frame starting at or after `bytes_read`, returning whether compaction left
	/// more than `MAX_CHUNKS` disjoint spans
	fn insert(&mut self, bytes_read: u64, end: u64, offset: u64, bytes: Bytes, allocation_size: usize) -> bool {
		if !bytes.is_empty() {
			let buffer = Buffer::new(offset, bytes, allocation_size);
			self.buffered += buffer.bytes.len();
			self.allocated += buffer.allocation_size;
			insert_ordered(&mut self.data, buffer);
		}
		// Small gapped frames hold over-allocation below the threshold, so bound the count too.
		if self.over_allocated(bytes_read, end) || self.data.len() > COMPACT_THRESHOLD {
			self.defragment(bytes_read);
			return self.data.len() > MAX_CHUNKS;
		}
		false
	}

	/// Whether the chunks hold too much storage for the unique bytes among them
	#[inline]
	fn over_allocated(&self, bytes_read: u64, end: u64) -> bool {
		// `self.buffered` also counts duplicate bytes, therefore we use
		// `end - bytes_read` as an upper bound of buffered unique
		// bytes. This will cause a defragmentation if the amount of duplicate
		// bytes exceedes a proportion of the receive window size.
		let buffered = self.buffered.min((end - bytes_read) as usize);
		let over_allocation = self.allocated - buffered;
		// Rationale: on the one hand, we want to defragment rarely, ideally never
		// in non-pathological scenarios. However, a pathological or malicious
		// peer could send us one-byte frames, and since we use reference-counted
		// buffers in order to prevent copying, this could result in keeping a lot
		// of memory allocated. This limits over-allocation in proportion to the
		// buffered data. The constants are chosen somewhat arbitrarily and try to
		// balance between defragmentation overhead and over-allocation.
		over_allocation > 32768.max(buffered * 3 / 2)
	}

	/// Compact once bytes were read or dropped, as fewer justify less over-allocation
	#[inline]
	fn compact_over_allocated(&mut self, bytes_read: u64, end: u64) {
		if self.over_allocated(bytes_read, end) {
			self.defragment(bytes_read);
		}
	}

	/// Shrink the chunk list once it is mostly empty, keeping what a burst reuses
	#[inline]
	fn release_spare(&mut self) {
		if self.data.capacity() > SPARE_CHUNKS && self.data.len() < self.data.capacity() / 4 {
			self.data.shrink_to(SPARE_CHUNKS.max(self.data.len() * 2));
		}
	}

	fn is_contiguous_to(&self, bytes_read: u64, end: u64) -> bool {
		let mut cursor = bytes_read;
		for buffer in &self.data {
			if buffer.offset > cursor {
				return false;
			}
			cursor = cursor.max(buffer.end());
			if cursor >= end {
				return true;
			}
		}
		cursor >= end
	}

	/// Drop bytes at or past `end`, where `unread_end` is the assembler's end once they are gone
	fn truncate(&mut self, bytes_read: u64, unread_end: u64, end: u64) {
		let (mut buffered, mut allocated) = (0, 0);
		self.data.retain_mut(|buffer| {
			if buffer.offset >= end {
				return false;
			}
			let excess = buffer.end().saturating_sub(end) as usize;
			if excess > 0 {
				buffer.bytes.truncate(buffer.bytes.len() - excess);
				// A shorter slice frees nothing. Copying only once it uses its allocation badly
				// keeps the copies of one that is shortened repeatedly proportional to it.
				if !buffer.well_utilized() {
					// Not `Bytes::copy_from_slice`, which `DatagramState::received` inlines as its only caller
					*buffer = Buffer::new_defragmented(buffer.offset, buffer.bytes.to_vec().into());
				}
			}
			buffered += buffer.bytes.len();
			allocated += buffer.allocation_size;
			true
		});
		self.buffered = buffered;
		self.allocated = allocated;
		self.compact_over_allocated(bytes_read, unread_end);
		// Only once half empty, so repeated cuts reallocate in proportion to what they drop
		if self.data.len() < self.data.capacity().div_ceil(2) {
			self.data.shrink_to_fit();
		}
	}
}

/// The unread window copied into one buffer, with a bit per byte marking what has arrived
///
/// Stay dense until drained so filling gaps cannot repeatedly copy the same unread prefix.
/// Including spare capacity, the bytes and bitmap take about 2.25 times the unread span at most.
#[derive(Debug)]
struct Dense {
	/// Bytes from `bytes_read` up to the highest byte received, zero where not yet received
	bytes: VecDeque<u8>,
	/// One bit per offset from `base`, set once that byte is received
	present: VecDeque<u64>,
	/// Offset of the first bit of `present`, a multiple of 64 at or below `bytes_read`
	base: u64,
}

impl Dense {
	/// Copy compacted, non-overlapping `data` starting at or after `bytes_read`
	fn new(bytes_read: u64, data: VecDeque<Buffer>) -> Box<Self> {
		let mut dense = Box::new(Self {
			bytes: VecDeque::new(),
			present: VecDeque::new(),
			base: bytes_read - bytes_read % 64,
		});
		dense.grow(bytes_read, data.back().map_or(bytes_read, Buffer::end));
		for buffer in data {
			dense.write(bytes_read, buffer.offset, &buffer.bytes);
		}
		dense
	}

	// Grow by half and shrink below half capacity. Doubling on growth would let a single
	// read undo a growth and the next insert force another full copy.
	fn extend<T: Default + Clone>(buf: &mut VecDeque<T>, len: usize) {
		if len > buf.capacity() {
			buf.reserve_exact((len - buf.len()).max(buf.capacity() / 2));
		}
		buf.resize(len, T::default());
	}

	fn shrink(&mut self) {
		if self.bytes.len() < self.bytes.capacity().div_ceil(2) {
			self.bytes.shrink_to_fit();
		}
		if self.present.len() < self.present.capacity().div_ceil(2) {
			self.present.shrink_to_fit();
		}
	}

	fn end(&self, bytes_read: u64) -> u64 {
		bytes_read + self.bytes.len() as u64
	}

	/// Cover offsets up to `end` with not-yet-received bytes
	fn grow(&mut self, bytes_read: u64, end: u64) {
		let old = self.end(bytes_read);
		if end <= old {
			return;
		}
		Self::extend(&mut self.bytes, (end - bytes_read) as usize);
		Self::extend(&mut self.present, (end - self.base).div_ceil(64) as usize);
	}

	/// Store a frame starting at or after `bytes_read`
	fn write(&mut self, bytes_read: u64, offset: u64, data: &[u8]) {
		let end = offset + data.len() as u64;
		self.grow(bytes_read, end);
		let at = (offset - bytes_read) as usize;
		// A retransmission carries the same bytes, so overwriting received ones is harmless
		let (front, back) = self.bytes.as_mut_slices();
		let split = front.len().saturating_sub(at).min(data.len());
		if split > 0 {
			front[at..at + split].copy_from_slice(&data[..split]);
		}
		let rest = at.saturating_sub(front.len());
		back[rest..rest + data.len() - split].copy_from_slice(&data[split..]);
		self.for_each_word(offset, end, |word, mask| *word |= mask);
	}

	/// Number of received bytes in a row from `from`
	fn run(&self, from: u64, limit: u64) -> u64 {
		let end = limit.min(self.end(from));
		let mut at = from;
		while at < end {
			let bit = (at - self.base) % 64;
			let word = self.present[((at - self.base) / 64) as usize] >> bit;
			let ones = (!word).trailing_zeros() as u64;
			at += ones.min(64 - bit);
			if ones < 64 - bit {
				break;
			}
		}
		at.min(end).saturating_sub(from)
	}

	fn read(&mut self, bytes_read: u64, max_length: usize) -> Option<Bytes> {
		let run = self.run(bytes_read, bytes_read.saturating_add(max_length.max(1) as u64));
		if run == 0 {
			return None;
		}
		let len = (run as usize).min(max_length);
		if len == self.bytes.len() {
			return Some(Bytes::from(Vec::from(mem::take(&mut self.bytes))));
		}
		// Give the caller only the requested bytes. A shared slice would pin the whole window.
		let chunk = Bytes::from(self.bytes.drain(..len).collect::<Vec<_>>());
		let read = bytes_read + len as u64;
		while self.base + 64 <= read {
			self.present.pop_front();
			self.base += 64;
		}
		self.shrink();
		Some(chunk)
	}

	/// Drop offsets at or past `end`
	fn truncate(&mut self, bytes_read: u64, end: u64) {
		let old = self.end(bytes_read);
		let end = end.clamp(bytes_read, old);
		self.for_each_word(end, old, |word, mask| *word &= !mask);
		self.bytes.truncate((end - bytes_read) as usize);
		self.present.truncate((end - self.base).div_ceil(64) as usize);
		self.shrink();
	}

	/// Visit each word of `present` covering `[from, to)` with the mask of bits in range
	fn for_each_word(&mut self, from: u64, to: u64, mut f: impl FnMut(&mut u64, u64)) {
		let mut at = from - self.base;
		let to = to - self.base;
		while at < to {
			let bit = at % 64;
			let len = (64 - bit).min(to - at);
			let mask = (u64::MAX >> (64 - len)) << bit;
			f(&mut self.present[(at / 64) as usize], mask);
			at += len;
		}
	}
}

#[derive(Debug, Eq)]
struct Buffer {
	offset: u64,
	bytes: Bytes,
	/// Size of the allocation behind `bytes`, never less than `bytes.len()`
	allocation_size: usize,
	/// Whether the last compaction found `bytes` using its allocation well
	defragmented: bool,
}

impl Buffer {
	/// Constructs a new fragmented Buffer
	fn new(offset: u64, bytes: Bytes, allocation_size: usize) -> Self {
		Self {
			offset,
			bytes,
			allocation_size,
			defragmented: false,
		}
	}

	/// Constructs a new defragmented Buffer
	fn new_defragmented(offset: u64, bytes: Bytes) -> Self {
		let allocation_size = bytes.len();
		Self {
			offset,
			bytes,
			allocation_size,
			defragmented: true,
		}
	}

	/// Exclusive upper bound of the covered index range
	fn end(&self) -> u64 {
		self.offset + self.bytes.len() as u64
	}

	/// Whether `bytes` uses most of its allocation, so copying it would free little
	fn well_utilized(&self) -> bool {
		self.bytes.len() * 6 / 5 >= self.allocation_size
	}

	/// Discards data before `offset` and flags `self` as defragmented if it has good utilization
	fn try_mark_defragment(&mut self, offset: u64) {
		let duplicate = offset.saturating_sub(self.offset) as usize;
		self.offset = self.offset.max(offset);
		// All bytes may be duplicate
		self.bytes.advance(duplicate.min(self.bytes.len()));
		self.defragmented = self.well_utilized();
	}
}

impl Ord for Buffer {
	// Ascending offset, longer chunks first at equal offsets
	fn cmp(&self, other: &Self) -> Ordering {
		self.offset
			.cmp(&other.offset)
			.then(other.bytes.len().cmp(&self.bytes.len()))
	}
}

impl PartialOrd for Buffer {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl PartialEq for Buffer {
	fn eq(&self, other: &Self) -> bool {
		(self.offset, self.bytes.len()) == (other.offset, other.bytes.len())
	}
}

/// O(1) for a frame in order or below everything buffered, otherwise an insert that
/// shifts up to half of `data` (see `COMPACT_THRESHOLD`)
fn insert_ordered(data: &mut VecDeque<Buffer>, buffer: Buffer) {
	if data.back().is_none_or(|back| *back <= buffer) {
		data.push_back(buffer);
		return;
	}
	// Order among equal chunks is unspecified, as it was under the heap, so a duplicate
	// of the front takes this path rather than an insert
	if data.front().is_some_and(|front| buffer <= *front) {
		data.push_front(buffer);
		return;
	}
	let idx = data.partition_point(|chunk| *chunk <= buffer);
	data.insert(idx, buffer);
}

/// Disjoint spans kept as separate chunks
///
/// Past this many after compaction, the assembler copies them into dense storage instead,
/// bounding per-span metadata however small the peer's frames and gaps are.
const MAX_CHUNKS: usize = 1024;

/// Minimum size of a defragmented chunk that is retained without coalescing.
///
/// Chunks below this size will be copied on every compaction. 128 bytes balances
/// being cheap to copy while reducing the overhead of many small buffer nodes.
const MIN_RETAINED_CHUNK_SIZE: usize = 128;

/// Chunk count past which `insert` compacts before deciding whether to switch to dense storage
///
/// Above `MAX_CHUNKS` so a flood of mergeable frames cannot force a defragmentation
/// per frame.
const COMPACT_THRESHOLD: usize = 2 * MAX_CHUNKS;

/// Chunk slots a stream keeps once read, so one read as it arrives reuses them. About one
/// packet's worth of memory.
const SPARE_CHUNKS: usize = 32;

#[cfg(test)]
mod test;
