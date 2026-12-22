use std::{collections::VecDeque, ops::Range};

use bytes::{Buf, Bytes};

use crate::{VarInt, range_set::RangeSet};

/// Buffer of outgoing retransmittable stream data
#[derive(Default, Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
pub(super) struct SendBuffer {
	/// Data queued by the application but not yet acknowledged. May or may not have been sent.
	unacked_segments: VecDeque<Segment>,
	/// Total size of `unacked_segments`
	unacked_len: usize,
	/// Acknowledged bytes no longer in a segment's view but still held by the allocation of the
	/// first segment, or of the next write while nothing is queued
	trimmed: usize,
	/// The address after the last segment released, where the rest of its buffer would continue
	///
	/// Read only while `trimmed` is not zero.
	trimmed_end: usize,
	/// What [`Self::settle`] last counted
	counted: u64,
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

/// One application write, still retained
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
struct Segment {
	/// The stream offset of the first byte of `data`
	offset: u64,
	data: Bytes,
}

impl SendBuffer {
	/// Construct an empty buffer at the initial offset
	pub(super) fn new() -> Self {
		Self::default()
	}

	/// Append application data to the end of the stream
	pub(super) fn write(&mut self, data: Bytes) {
		if self.trimmed != 0 && self.unacked_segments.is_empty() && address(&data) != self.trimmed_end {
			self.trimmed = 0;
		}
		let offset = self.offset;
		self.unacked_len += data.len();
		self.offset += data.len() as u64;
		self.unacked_segments.push_back(Segment { offset, data });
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
		let mut to_advance = (prefix.end - prefix.start) as usize;

		self.unacked_len -= to_advance;
		// Consecutive slices of one buffer, such as a write cut short by flow control, hold all of
		// it until the last is released
		let mut end = None;
		while to_advance > 0 {
			let front = self.unacked_segments.front_mut().expect("Expected buffered data");
			let start = address(&front.data);
			if end.is_some_and(|end| end != start) {
				self.trimmed = 0;
			}

			let len = front.data.len();
			if len > to_advance {
				front.data.advance(to_advance);
				front.offset += to_advance as u64;
				self.trimmed += to_advance;
				break;
			}
			to_advance -= len;
			self.trimmed += len;
			end = Some(start + len);
			let released = self.unacked_segments.pop_front();
			if self.unacked_segments.len() * 4 < self.unacked_segments.capacity() {
				self.unacked_segments.shrink_to_fit();
			}

			if to_advance == 0 {
				self.trimmed_end = start + len;
				// Two buffers can also touch, but nothing else holds a unique one
				if (self.unacked_segments.front()).is_some_and(|next| address(&next.data) != self.trimmed_end)
					|| released.is_some_and(|released| released.data.is_unique())
				{
					self.trimmed = 0;
				}
			}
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
	pub(super) fn poll_transmit(&mut self, max_len: usize) -> (Range<u64>, bool) {
		if let Some(range) = self.retransmits.pop_min() {
			// Retransmit sent data
			let (end, encode_length) = fit(range.clone(), max_len);
			if end != range.end {
				self.retransmits.insert(end..range.end);
			}
			#[cfg(feature = "_retransmits")]
			crate::sim::retransmitted(end - range.start);
			return (range.start..end, encode_length);
		}

		// Transmit new data
		let (end, encode_length) = fit(self.unsent..self.offset, max_len);
		let result = self.unsent..end;
		self.unsent = end;
		(result, encode_length)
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

	/// Returns the data in a range of unacknowledged offsets, one slice per write it spans
	///
	/// A binary search finds the first write, so a packet's cost does not grow with every write
	/// retained ahead of it.
	pub(super) fn get(&self, offsets: Range<u64>) -> impl Iterator<Item = &[u8]> {
		assert!(
			self.acked() <= offsets.start && offsets.end <= self.offset,
			"{offsets:?} is not retained"
		);
		// The write holding the first byte is the last one starting at or before it
		let first = self
			.unacked_segments
			.partition_point(|segment| segment.offset <= offsets.start)
			.saturating_sub(1);
		self.unacked_segments
			.range(first..)
			.take_while(move |segment| segment.offset < offsets.end)
			.map(move |segment| {
				let start = offsets.start.saturating_sub(segment.offset) as usize;
				let end = (offsets.end - segment.offset).min(segment.data.len() as u64) as usize;
				&segment.data[start..end]
			})
	}

	/// Abandon all data at or past `end`, which no longer needs to be sent or acknowledged
	///
	/// The buffer then ends at `end`, so the caller tracks the stream's final size.
	pub(super) fn truncate(&mut self, end: u64) {
		if end >= self.offset {
			return;
		}
		let base_offset = self.offset - self.unacked_len as u64;
		let keep = end.saturating_sub(base_offset) as usize;
		if keep == 0 {
			// Every byte before `end` was acknowledged, so nothing is retained
			*self = Self {
				offset: end,
				unsent: end,
				counted: self.counted,
				..Self::default()
			};
			return;
		}
		// A view of what is kept would hold every buffer it was written from
		let mut data = Vec::with_capacity(keep);
		for part in self.get(base_offset..end) {
			data.extend_from_slice(part);
		}
		self.unacked_segments = VecDeque::from([Segment {
			offset: base_offset,
			data: data.into(),
		}]);
		self.trimmed = 0;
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
	/// Application writes count until their buffer is released, acknowledged bytes included, and
	/// so do the segment queue and the acknowledged and lost ranges. Zero once all is acknowledged.
	/// A slice of a buffer counts as its own length and the slices written right before it.
	pub(super) fn buffered(&self) -> u64 {
		if self.unacked_len == 0 {
			return 0;
		}
		let segments = self.unacked_segments.capacity() * size_of::<Segment>();
		((self.unacked_len + self.trimmed).max(segments) + self.acks.heap() + self.retransmits.heap()) as u64
	}

	/// Bring `total`, the sum of every stream's [`Self::buffered`], up to date with this one's
	///
	/// Due after every call that writes, acknowledges, truncates, or retransmits data.
	pub(super) fn settle(&mut self, total: &mut u64) {
		let buffered = self.buffered();
		*total = *total - self.counted + buffered;
		self.counted = buffered;
	}

	/// Whether a transmission may change [`Self::buffered`], as only a retransmission does
	pub(super) fn has_retransmits(&self) -> bool {
		!self.retransmits.is_empty()
	}
}

/// Where `data` starts in memory
fn address(data: &Bytes) -> usize {
	data.as_ptr().addr()
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod test;
