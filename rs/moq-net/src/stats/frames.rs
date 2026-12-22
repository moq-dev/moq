//! The frames a [`Delivery`](super::Delivery) waits on, stored by the stream bytes they cover.

use std::collections::VecDeque;

use crate::{Timestamp, util::shrink};

/// The most stream bytes one record of several frames covers, one bit each.
///
/// Well under the smallest QUIC packet (1200 bytes), so a packet costs a bounded number of
/// records however many frames it carries, while a frame this large keeps a record of its own.
pub(crate) const SPAN: u64 = u128::BITS as u64;

/// One frame's payload on the stream.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
	/// The stream offset its payload starts at.
	pub start: u64,
	/// The stream offset its payload ends at.
	pub end: u64,
	/// Whether it is the first of its group on this stream.
	pub opens: bool,
	/// Its timestamp, `None` without one. A frame sharing a record gives one its record had
	/// reached by then, and the newest once it is the last left.
	pub timestamp: Option<Timestamp>,
}

impl Frame {
	/// Payload overlapping a stream interval, excluding the frame header.
	pub fn payload(&self, from: u64, through: u64) -> u64 {
		self.end.min(through).saturating_sub(self.start.max(from))
	}
}

/// A queue of [`Frame`]s in stream order that keeps every one's exact bounds, in records that
/// cover over [`SPAN`] bytes of the stream between any two.
#[derive(Default)]
pub(super) struct Frames(VecDeque<Record>);

enum Record {
	One(Frame),
	Run(Box<Run>),
}

impl Frames {
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	pub fn push_back(&mut self, frame: Frame) {
		let joined = match self.0.back_mut() {
			Some(last) => last.push(frame),
			None => false,
		};
		if !joined {
			self.0.push_back(Record::One(frame));
		}
	}

	pub fn front(&self) -> Option<Frame> {
		self.iter().next()
	}

	pub fn back(&self) -> Option<Frame> {
		self.iter_rev().next()
	}

	pub fn pop_front(&mut self) -> Option<Frame> {
		let frame = match self.0.front_mut()? {
			Record::One(frame) => *frame,
			Record::Run(run) => {
				let frame = run.pop_front()?;
				if !run.is_empty() {
					return Some(frame);
				}
				frame
			}
		};
		self.0.pop_front();
		Some(frame)
	}

	pub fn pop_back(&mut self) -> Option<Frame> {
		let frame = match self.0.back_mut()? {
			Record::One(frame) => *frame,
			Record::Run(run) => {
				let frame = run.pop_back()?;
				if !run.is_empty() {
					return Some(frame);
				}
				frame
			}
		};
		self.0.pop_back();
		Some(frame)
	}

	/// Oldest first.
	pub fn iter(&self) -> impl Iterator<Item = Frame> {
		self.0.iter().flat_map(|record| record.frames(Run::pop_front))
	}

	/// Newest first.
	pub fn iter_rev(&self) -> impl Iterator<Item = Frame> {
		self.0.iter().rev().flat_map(|record| record.frames(Run::pop_back))
	}

	/// Oldest first, from the record holding the first frame that ends after stream offset `end`.
	pub fn after(&self, end: u64) -> impl Iterator<Item = Frame> {
		let first = self.0.partition_point(|record| record.end() <= end);
		self.0.range(first..).flat_map(|record| record.frames(Run::pop_front))
	}

	/// Give back the room a burst left behind.
	pub fn shrink(&mut self) {
		shrink(&mut self.0);
	}

	/// The records held, and the room for them.
	#[cfg(test)]
	pub fn sizes(&self) -> (usize, usize) {
		(self.0.len(), self.0.capacity())
	}
}

impl Record {
	/// Add `frame` after the rest, if one run holds them all.
	fn push(&mut self, frame: Frame) -> bool {
		match self {
			Self::Run(run) => run.push(frame),
			Self::One(first) => match Run::new(*first, frame) {
				Some(run) => {
					*self = Self::Run(Box::new(run));
					true
				}
				None => false,
			},
		}
	}

	/// Where its last frame ends.
	fn end(&self) -> u64 {
		match self {
			Self::One(frame) => frame.end,
			Self::Run(run) => run.end(),
		}
	}

	/// Its frames in the order `pop` takes them.
	fn frames(&self, pop: fn(&mut Run) -> Option<Frame>) -> impl Iterator<Item = Frame> + use<> {
		let (one, mut run) = match self {
			Self::One(frame) => (Some(*frame), None),
			Self::Run(run) => (None, Some(**run)),
		};
		one.into_iter()
			.chain(std::iter::from_fn(move || run.as_mut().and_then(pop)))
	}
}

/// Frames within [`SPAN`] bytes of the stream, each byte a bit counted up from `base`.
#[derive(Clone, Copy)]
struct Run {
	/// The byte before the first frame's payload, so that one ends at a bit even when empty.
	base: u64,
	/// The bytes that are payload rather than a header.
	payload: u128,
	/// The last byte before each frame's end, which is its header's when it is empty.
	ends: u128,
	/// The `ends` of the frames that open a group.
	opens: u128,
	/// The `ends` of the frames with a timestamp.
	timed: u128,
	/// The first frame's timestamp, or the first there was.
	oldest: Option<Timestamp>,
	/// The newest timestamp.
	newest: Option<Timestamp>,
}

impl Run {
	/// Both frames, if one run holds them.
	fn new(first: Frame, second: Frame) -> Option<Self> {
		let mut run = Self {
			base: first.start.checked_sub(1)?,
			payload: 0,
			ends: 0,
			opens: 0,
			timed: 0,
			oldest: None,
			newest: None,
		};
		(run.push(first) && run.push(second)).then_some(run)
	}

	fn is_empty(&self) -> bool {
		self.ends == 0
	}

	/// Where its last frame ends.
	fn end(&self) -> u64 {
		self.base + u64::from(u128::BITS - self.ends.leading_zeros())
	}

	/// Add `frame` after the rest, unless it ends out of reach or where the last one does.
	fn push(&mut self, frame: Frame) -> bool {
		if frame.end <= self.end() || frame.end - self.base > SPAN {
			return false;
		}
		let end = 1 << (frame.end - self.base - 1);
		self.payload |= below(frame.end - self.base) & !below(frame.start - self.base);
		self.ends |= end;
		if frame.opens {
			self.opens |= end;
		}
		if let Some(time) = frame.timestamp {
			self.timed |= end;
			self.oldest.get_or_insert(time);
			if self.newest.is_none_or(|newest| time > newest) {
				self.newest = Some(time);
			}
		}
		true
	}

	fn pop_front(&mut self) -> Option<Frame> {
		if self.is_empty() {
			return None;
		}
		let frame = self.take(self.ends.trailing_zeros());
		// The last frame with a timestamp accounts for every one before it.
		Some(match self.timed {
			0 => Frame {
				timestamp: frame.timestamp.and(self.newest),
				..frame
			},
			_ => frame,
		})
	}

	fn pop_back(&mut self) -> Option<Frame> {
		let frame = self.take(self.ends.checked_ilog2()?);
		// Which of the rest is the newest is no longer known, so tell what the first had.
		if frame.timestamp.is_some() {
			self.oldest = self.oldest.filter(|_| self.timed != 0);
			self.newest = self.oldest;
		}
		Some(frame)
	}

	/// Remove the frame ending at `bit`, the first or the last.
	fn take(&mut self, bit: u32) -> Frame {
		let end = 1 << bit;
		// The bits after the frame before it, through its own end.
		let before = u128::BITS - (self.ends & (end - 1)).leading_zeros();
		let own = below(u64::from(bit) + 1) & !below(before.into());
		let size = (self.payload & own).count_ones();
		let frame = Frame {
			start: self.base + u64::from(bit + 1 - size),
			end: self.base + u64::from(bit + 1),
			opens: self.opens & end != 0,
			timestamp: self.oldest.filter(|_| self.timed & end != 0),
		};
		for bits in [&mut self.payload, &mut self.ends, &mut self.opens, &mut self.timed] {
			*bits &= !own;
		}
		frame
	}
}

/// The lowest `count` bits, at most all of them.
fn below(count: u64) -> u128 {
	match count {
		0 => 0,
		_ => u128::MAX >> (SPAN - count),
	}
}

#[cfg(test)]
mod tests;
