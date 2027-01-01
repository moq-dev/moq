use std::{
	collections::VecDeque,
	ops::{Deref, Range},
};

use bytes::{Buf, Bytes};

use crate::{VarInt, range_set::RangeSet};

/// Buffer of outgoing retransmittable stream data
#[derive(Default, Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
pub(super) struct SendBuffer {
	/// Data queued by the application whose allocation is not yet released. May or may not have been
	/// sent, and the first segment may start with acknowledged data.
	unacked_segments: VecDeque<Segment>,
	/// The first offset whose allocation is still held, or `offset` once none is
	held: u64,
	/// How much of `unacked_segments` lies past the acknowledged prefix
	unacked_len: usize,
	/// The buffer whose start was written and whose rest its writer still holds, up to the end of
	/// its last slice queued without a copy
	split: Option<Range<u64>>,
	/// The buffers written whole in several slices, each up to the end of its last slice queued
	/// without a copy, which holds all of it
	splits: VecDeque<Range<u64>>,
	/// The first offset that hasn't been written by the application, i.e. the offset past the end of `unacked`
	offset: u64,
	/// The first offset that hasn't been sent
	///
	/// Always lies in (offset - unacked.len())..offset
	unsent: u64,
	/// Acknowledged ranges which couldn't be discarded yet as they don't include the earliest
	/// offset in `unacked`
	// TODO: Recover storage from these by compacting (#700)
	pub(super) acks: RangeSet,
	/// Previously transmitted ranges deemed lost
	retransmits: RangeSet,
}

/// The end of the part of `range` a STREAM frame carries in `max_len` bytes, and whether the
/// frame encodes its length, which it omits when the data fills the rest of the packet
///
/// `max_len` includes the space for the frame's offset and length. The caller has to guarantee
/// that there is at least enough space available to write maximum-sized metadata (8 byte offset +
/// 8 byte length).
fn fit(range: Range<u64>, mut max_len: usize) -> (u64, bool) {
	debug_assert!(max_len >= 8 + 8);
	debug_assert!(range.start <= VarInt::MAX.into_inner());
	debug_assert!(range.end <= VarInt::MAX.into_inner());
	let mut encode_length = false;
	// When the offset is known, we know how many bytes are required to encode it.
	// Offset 0 requires no space
	if range.start != 0 {
		// SAFETY: a nonzero stream offset is bounded by QUIC's 62-bit maximum.
		max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(range.start) });
	}
	let len = range.end - range.start;
	if len < max_len as u64 {
		encode_length = true;
		// The length takes no more bytes than all of `range`'s would, so only a range a few bytes
		// short of filling the packet splits.
		// SAFETY: stream offsets, and so lengths, stay below 2^62 (RFC 9000 section 4.5)
		max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(len) });
	}
	let end = range.end.min((max_len as u64).saturating_add(range.start));
	(end, encode_length)
}

#[cfg(kani)]
mod proofs {
	use super::*;

	#[kani::proof]
	#[kani::unwind(10)]
	fn fit_only_constructs_bounded_varints() {
		let start: u64 = kani::any_where(|&value| value <= VarInt::MAX.into_inner());
		let end: u64 = kani::any_where(|&value| value >= start && value <= VarInt::MAX.into_inner());
		let max_len: usize = kani::any_where(|&value| value >= 8 + 8);
		let (actual_end, _) = fit(start..end, max_len);
		assert!(actual_end >= start && actual_end <= end);
	}
}

/// The longest slice copied instead of held: one no larger than the segment that would hold it
const SMALL: usize = size_of::<Segment>();

/// What consecutive copied slices share an allocation up to, about a packet's worth
const COPIED: usize = 1024;

/// Consecutive bytes of the stream in one allocation, released together
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
struct Segment {
	/// The stream offset of the first byte of `data`
	offset: u64,
	data: Data,
}

impl Segment {
	/// The stream offset past the last byte of `data`
	fn end(&self) -> u64 {
		self.offset + self.data.len() as u64
	}
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
enum Data {
	/// A slice of the application's buffer
	Shared(Bytes),
	/// Small slices, one after the other
	Copied(Vec<u8>),
}

impl Deref for Data {
	type Target = [u8];

	#[inline]
	fn deref(&self) -> &[u8] {
		match self {
			Self::Shared(data) => data,
			Self::Copied(data) => data,
		}
	}
}

impl SendBuffer {
	/// Construct an empty buffer at the initial offset
	pub(super) fn new() -> Self {
		Self::default()
	}

	/// Append up to `limit` bytes of application data to the end of the stream, returning how many,
	/// which is also how much [`Self::buffered`] grows by
	#[inline]
	pub(super) fn write(&mut self, data: &mut impl Buf, limit: usize) -> usize {
		let mut left = limit;
		while left > 0 {
			let chunk = data.chunk();
			let take = chunk.len().min(left);
			if take == 0 {
				break;
			}
			left -= take;
			if take < chunk.len() || self.split.is_some() {
				self.write_slice(data, take);
			} else if take <= SMALL {
				self.copy(&chunk[..take]);
				data.advance(take);
			} else {
				self.share(data.copy_to_bytes(take));
			}
		}
		limit - left
	}

	/// Append `take` bytes of a buffer that flow control splits, which its last slice holds whole
	///
	/// The writer is expected to write the rest next, or to end the stream. Other data in its place
	/// is taken for the rest, so the count is only right again once it is acknowledged.
	#[cold]
	fn write_slice(&mut self, data: &mut impl Buf, take: usize) {
		let last = take == data.chunk().len();
		let mut buffer = self.split.take().unwrap_or(self.offset..self.offset);
		let slice = data.copy_to_bytes(take);
		// The rest still holds the buffer, unless the source had to copy the slice out of it
		let held = !slice.is_unique();
		if take <= SMALL {
			self.copy(&slice);
		} else {
			self.share(slice);
			buffer.end = self.offset;
		}
		if !last {
			self.split = held.then_some(buffer);
		} else if self.held > buffer.start {
			self.detach(buffer.start);
		} else if !buffer.is_empty() {
			self.splits.push_back(buffer);
		}
	}

	/// Take no more data, so the rest of a buffer flow control split is never written
	///
	/// Its writer may drop that rest, which nothing here would hear of, so what was queued is copied.
	pub(super) fn finish(&mut self) {
		if let Some(buffer) = self.split.take() {
			self.detach(buffer.start);
		}
	}

	/// Copy what is retained of the buffer written from `start` on, which holds it no more
	///
	/// Its start no longer counts, and counting it again could exceed what the writer was admitted.
	#[cold]
	fn detach(&mut self, start: u64) {
		for segment in self.unacked_segments.iter_mut().rev() {
			if segment.offset < start {
				break;
			}
			if let Data::Shared(data) = &segment.data {
				segment.data = Data::Copied(data.to_vec());
			}
		}
	}

	/// Append a slice without copying it
	fn share(&mut self, data: Bytes) {
		let offset = self.offset;
		self.unacked_len += data.len();
		self.offset += data.len() as u64;
		self.unacked_segments.push_back(Segment {
			offset,
			data: Data::Shared(data),
		});
	}

	/// Append a copy of `data`, so what holds it stays proportional to its length
	fn copy(&mut self, data: &[u8]) {
		let offset = self.offset;
		self.unacked_len += data.len();
		self.offset += data.len() as u64;
		if let Some(Segment {
			data: Data::Copied(tail),
			..
		}) = self.unacked_segments.back_mut()
			&& tail.len() + data.len() <= COPIED
		{
			tail.extend_from_slice(data);
			return;
		}
		self.unacked_segments.push_back(Segment {
			offset,
			data: Data::Copied(data.to_vec()),
		});
	}

	/// Discard a range of acknowledged stream data
	pub(super) fn ack(&mut self, mut range: Range<u64>) {
		// Clamp the range to data which is still tracked, which `truncate` may have cut short
		let base_offset = self.offset - self.unacked_len as u64;
		range.start = base_offset.max(range.start);
		range.end = base_offset.max(range.end).min(self.offset);
		if range.is_empty() {
			return;
		}

		// A bandwidth probe's duplicate can deliver a range already queued for retransmission
		if !self.retransmits.is_empty() {
			self.retransmits.remove(range.clone());
		}

		let prefix = if range.start == base_offset && self.acks.is_empty() {
			range
		} else {
			// Merge first so an overlapping or adjacent ACK extends this prefix.
			self.acks.insert(range);
			if self.acks.min() != Some(base_offset) {
				return;
			}
			self.acks.pop_min().unwrap()
		};
		self.unacked_len -= (prefix.end - prefix.start) as usize;
		while self
			.unacked_segments
			.front()
			.is_some_and(|front| front.end() <= prefix.end)
		{
			self.unacked_segments.pop_front();
		}
		if self.unacked_segments.len() * 4 < self.unacked_segments.capacity() {
			self.unacked_segments.shrink_to_fit();
		}
		self.held = self.unacked_segments.front().map_or(self.offset, |front| front.offset);
		if !self.splits.is_empty() {
			self.release_splits(prefix.end);
		}
	}

	/// Release the split buffers acknowledged up to `end`, and hold the whole of one that is not
	#[cold]
	fn release_splits(&mut self, end: u64) {
		while self.splits.front().is_some_and(|buffer| buffer.end <= end) {
			self.splits.pop_front();
		}
		if self.splits.len() * 4 < self.splits.capacity() {
			self.splits.shrink_to_fit();
		}
		if let Some(buffer) = self.splits.front() {
			self.held = self.held.min(buffer.start);
		}
	}

	/// Compute the next range to transmit on this stream and update state to account for that
	/// transmission.
	///
	/// `max_len` here includes the space which is available to transmit the
	/// offset and length of the data to send. The caller has to guarantee that
	/// there is at least enough space available to write maximum-sized metadata
	/// (8 byte offset + 8 byte length).
	///
	/// The method returns a tuple:
	/// - The first return value indicates the range of data to send
	/// - The second return value indicates whether the length needs to be encoded
	///   in the STREAM frames metadata (`true`), or whether it can be omitted
	///   since the selected range will fill the whole packet.
	#[inline]
	pub(super) fn poll_transmit(&mut self, max_len: usize) -> (Range<u64>, bool) {
		if self.has_retransmits() {
			return self.poll_retransmit(max_len);
		}

		// Transmit new data
		let (end, encode_length) = fit(self.unsent..self.offset, max_len);
		let result = self.unsent..end;
		self.unsent = end;
		(result, encode_length)
	}

	/// [`Self::poll_transmit`] of the first lost range
	#[cold]
	fn poll_retransmit(&mut self, max_len: usize) -> (Range<u64>, bool) {
		let range = self.retransmits.pop_min().expect("lost data is queued");
		let (end, encode_length) = fit(range.clone(), max_len);
		if end != range.end {
			self.retransmits.insert(end..range.end);
		}
		#[cfg(feature = "_retransmits")]
		crate::sim::retransmitted(end - range.start);
		(range.start..end, encode_length)
	}

	/// Whether part of sent `range` lies past the acknowledged prefix
	pub(super) fn unacked(&self, range: Range<u64>) -> bool {
		range.start.max(self.acked()) < range.end.min(self.offset)
	}

	/// The part of sent `range` past the acknowledged prefix, sized like [`Self::poll_transmit`]
	/// to send again without queueing a retransmission, or `None` if none of it is left
	pub(super) fn duplicate(&self, range: Range<u64>, max_len: usize) -> Option<(Range<u64>, bool)> {
		let start = range.start.max(self.acked());
		// Truncation abandons data past it
		let end = range.end.min(self.offset);
		if start >= end {
			return None;
		}
		let (end, encode_length) = fit(start..end, max_len);
		Some((start..end, encode_length))
	}

	/// Returns the data in a range of unacknowledged offsets, one slice per segment it spans
	///
	/// A binary search finds the first segment, so a packet's cost does not grow with every one
	/// retained ahead of it.
	pub(super) fn get(&self, offsets: Range<u64>) -> impl Iterator<Item = &[u8]> {
		assert!(
			self.acked() <= offsets.start && offsets.end <= self.offset,
			"{offsets:?} is not retained"
		);
		// The segment holding the first byte is the last one starting at or before it
		let first = self
			.unacked_segments
			.partition_point(|segment| segment.offset <= offsets.start)
			.saturating_sub(1);
		let mut segments = self.unacked_segments.range(first..);
		let mut left = (offsets.end - offsets.start) as usize;
		let mut skip = match self.unacked_segments.get(first) {
			Some(segment) => (offsets.start - segment.offset) as usize,
			None => 0,
		};
		std::iter::from_fn(move || {
			if left == 0 {
				return None;
			}
			let data = &segments.next()?.data[std::mem::take(&mut skip)..];
			let data = &data[..data.len().min(left)];
			left -= data.len();
			Some(data)
		})
	}

	/// Abandon all data at or past `end`, which no longer needs to be sent or acknowledged
	///
	/// The buffer then ends at `end`, so the caller tracks the stream's final size.
	pub(super) fn truncate(&mut self, end: u64) {
		if end >= self.offset {
			self.finish();
			return;
		}
		let base_offset = self.offset - self.unacked_len as u64;
		let keep = end.saturating_sub(base_offset) as usize;
		if keep == 0 {
			// Every byte before `end` was acknowledged, so nothing is retained
			*self = Self {
				held: end,
				offset: end,
				unsent: end,
				..Self::default()
			};
			return;
		}
		// A slice of what is kept would hold every buffer it was written from
		let mut data = Vec::with_capacity(keep);
		for part in self.get(base_offset..end) {
			data.extend_from_slice(part);
		}
		self.unacked_segments = VecDeque::from([Segment {
			offset: base_offset,
			data: Data::Copied(data),
		}]);
		self.split = None;
		self.splits = VecDeque::new();
		self.held = base_offset;
		self.unacked_len = keep;
		self.offset = end;
		self.unsent = self.unsent.min(end);
		self.acks.remove(end..u64::MAX);
		self.retransmits.remove(end..u64::MAX);
	}

	/// Queue a range of sent data to be retransmitted, skipping whatever was acknowledged
	///
	/// A bandwidth probe's duplicate can deliver the data before its original is declared lost.
	pub(super) fn retransmit(&mut self, mut range: Range<u64>) {
		// Data past a truncation is abandoned rather than lost
		range.start = range.start.max(self.acked());
		range.end = range.end.min(self.offset);
		if range.is_empty() {
			return;
		}
		debug_assert!(range.end <= self.unsent, "unsent data can't be lost");
		self.retransmits.insert(range.clone());
		// Only the acknowledged ranges this one overlaps, so a loss costs what it spans rather
		// than every gap a peer's ACKs left below it
		for acked in self.acks.overlapping(range) {
			self.retransmits.remove(acked);
		}
	}

	/// First stream offset unwritten by the application, i.e. the offset that the next write will
	/// begin at
	pub(super) fn offset(&self) -> u64 {
		self.offset
	}

	/// The end of the prefix transmitted at least once, retransmits aside
	pub(super) fn sent(&self) -> u64 {
		self.unsent
	}

	/// The end of the contiguous acknowledged prefix
	pub(super) fn acked(&self) -> u64 {
		self.offset - self.unacked_len as u64
	}

	/// Whether all sent data has been acknowledged
	pub(super) fn is_fully_acked(&self) -> bool {
		self.unacked_len == 0
	}

	/// Whether there's data to send
	///
	/// There may be sent unacknowledged data even when this is false.
	pub(super) fn has_unsent_data(&self) -> bool {
		self.unsent != self.offset || !self.retransmits.is_empty()
	}

	/// The memory held until the peer acknowledges more, which the send window covers
	///
	/// Data counts until its allocation is released, acknowledged bytes included, and so do the
	/// nodes of split acknowledged and lost ranges. Zero once everything is acknowledged. A slice
	/// the application cut itself counts as its own length, since nothing tells what it holds.
	///
	/// The queues' own slots do not count, but consecutive slices up to [`SMALL`] share a segment, so
	/// the slots stay within a fixed multiple of the data.
	#[inline]
	pub(super) fn buffered(&self) -> u64 {
		let data = self.offset - self.held;
		if !self.acks.is_split() && !self.retransmits.is_split() {
			return data;
		}
		data + (self.acks.heap() + self.retransmits.heap()) as u64
	}

	/// Whether the next transmission is a retransmission, the only kind that changes
	/// [`Self::buffered`]
	pub(super) fn has_retransmits(&self) -> bool {
		!self.retransmits.is_empty()
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod test;
