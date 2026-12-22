use std::{
	cmp::{Ordering, max},
	collections::VecDeque,
	mem,
};

use bytes::{Buf, Bytes, BytesMut};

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
	pub(super) fn read(&mut self, max_length: usize) -> Option<Bytes> {
		let chunk = match &mut self.store {
			Store::Chunks(chunks) => chunks.read(self.bytes_read, max_length)?,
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

	/// Discard buffered data at or past `end`
	pub(super) fn truncate(&mut self, end: u64) {
		// Bytes past `end` will never be buffered again; `insert` bounds unique bytes by `self.end`
		self.end = self.end.min(end.max(self.bytes_read));
		match &mut self.store {
			Store::Chunks(chunks) => chunks.truncate(end),
			Store::Dense(dense) => {
				dense.truncate(self.bytes_read, end);
				if dense.bytes.is_empty() {
					self.store = Store::default();
				}
			}
		}
	}

	/// Discard all buffered data
	pub(super) fn clear(&mut self) {
		match &mut self.store {
			// In place: cheaper than dropping the deque here and again with the stream
			Store::Chunks(chunks) => {
				chunks.data.clear();
				chunks.buffered = 0;
				chunks.allocated = 0;
			}
			Store::Dense(_) => self.store = Store::default(),
		}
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

	/// Copy fragmented chunk data to new chunks backed by a single buffer
	///
	/// This makes sure we're not unnecessarily holding on to many larger allocations.
	/// We merge contiguous chunks in the process of doing so. Bytes before `start`
	/// are treated as already delivered and discarded.
	fn defragment(&mut self, start: u64) {
		// Chunks smaller than min_chunk_size are merged regardless of fragmentation
		let min_chunk_size = max(self.buffered.div_ceil(MAX_CHUNKS), MIN_RETAINED_CHUNK_SIZE);
		let mut buffers = mem::take(&mut self.data);
		self.buffered = 0;
		let mut fragmented_buffered = 0;
		let mut offset = start;
		for chunk in &mut buffers {
			chunk.try_mark_defragment(offset);
			let size = chunk.bytes.len();
			offset = chunk.offset + size as u64;
			self.buffered += size;
			if !chunk.defragmented || size < min_chunk_size {
				fragmented_buffered += size;
			}
		}
		self.allocated = self.buffered;
		self.data.reserve(buffers.len());
		let mut buffer = BytesMut::with_capacity(fragmented_buffered);
		let mut offset = 0;
		for chunk in buffers {
			// bytes might be empty after try_mark_defragment
			if chunk.bytes.is_empty() {
				continue;
			}
			if chunk.defragmented && chunk.bytes.len() >= min_chunk_size {
				// The accumulated chunk starts before this one, so it goes first
				if !buffer.is_empty() {
					self.data
						.push_back(Buffer::new_defragmented(offset, buffer.split().freeze()));
				}
				offset = chunk.end();
				self.data.push_back(chunk);
				continue;
			}
			// Overlap is resolved by try_mark_defragment
			if chunk.offset != offset + (buffer.len() as u64) {
				if !buffer.is_empty() {
					self.data
						.push_back(Buffer::new_defragmented(offset, buffer.split().freeze()));
				}
				offset = chunk.offset;
			}
			buffer.extend_from_slice(&chunk.bytes);
		}
		if !buffer.is_empty() {
			self.data
				.push_back(Buffer::new_defragmented(offset, buffer.split().freeze()));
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
		let threshold = 32768.max(buffered * 3 / 2);
		// Small gapped frames hold over-allocation below the threshold, so bound the count too.
		if over_allocation > threshold || self.data.len() > COMPACT_THRESHOLD {
			self.defragment(bytes_read);
			return self.data.len() > MAX_CHUNKS;
		}
		false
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

	fn truncate(&mut self, end: u64) {
		let (mut buffered, mut allocated) = (self.buffered, self.allocated);
		self.data.retain_mut(|buffer| {
			if buffer.offset >= end {
				buffered -= buffer.bytes.len();
				allocated -= buffer.allocation_size;
				return false;
			}
			let excess = buffer.end().saturating_sub(end) as usize;
			buffer.bytes.truncate(buffer.bytes.len() - excess);
			buffered -= excess;
			true
		});
		self.buffered = buffered;
		self.allocated = allocated;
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
	/// Size of the allocation behind `bytes`, if `defragmented == false`.
	/// Otherwise this will be set to `bytes.len()` by `try_mark_defragment`.
	/// Will never be less than `bytes.len()`.
	allocation_size: usize,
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

	/// Discards data before `offset` and flags `self` as defragmented if it has good utilization
	fn try_mark_defragment(&mut self, offset: u64) {
		let duplicate = offset.saturating_sub(self.offset) as usize;
		self.offset = self.offset.max(offset);
		if duplicate >= self.bytes.len() {
			// All bytes are duplicate
			self.bytes = Bytes::new();
			self.defragmented = true;
			self.allocation_size = 0;
			return;
		}
		self.bytes.advance(duplicate);
		// Make sure that fragmented buffers with high utilization become defragmented and
		// defragmented buffers remain defragmented
		self.defragmented = self.defragmented || self.bytes.len() * 6 / 5 >= self.allocation_size;
		if self.defragmented {
			// Make sure that defragmented buffers do not contribute to over-allocation
			self.allocation_size = self.bytes.len();
		}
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

#[cfg(test)]
mod test;
