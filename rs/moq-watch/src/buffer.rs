//! Encoded playback retention in media time.

use moq_mux::container::Frame;
use std::collections::VecDeque;
use std::time::Duration;

/// Encoded access units stay in decode order, even when their PTS reorders.
pub(super) struct Buffer {
	pub frames: VecDeque<Frame>,
	pub bytes: usize,
	edge: Option<moq_net::Timestamp>,
	retention: Duration,
	// Monotone minimum: PTS can reorder behind the front of decode order.
	oldest: VecDeque<moq_net::Timestamp>,
	pub generation: u64,
	/// The keyframe the buffer last resumed at. A picture presenting before it references
	/// media the buffer never had, so it is neither decoded nor shown.
	pub floor: Option<moq_net::Timestamp>,
	waiting_keyframe: bool,
	pub ended: bool,
}

impl Default for Buffer {
	fn default() -> Self {
		Self {
			frames: VecDeque::new(),
			bytes: 0,
			edge: None,
			retention: Duration::ZERO,
			oldest: VecDeque::new(),
			generation: 0,
			floor: None,
			// A join resumes at its first keyframe, like any other break.
			waiting_keyframe: true,
			ended: false,
		}
	}
}

impl Buffer {
	/// The earliest presentation time still buffered, wherever it sits in
	/// decode order.
	pub fn oldest(&self) -> Option<moq_net::Timestamp> {
		self.oldest.front().copied()
	}

	pub fn pop(&mut self) -> Option<Frame> {
		let frame = self.frames.pop_front()?;
		self.bytes -= frame.payload.len();
		if self.oldest.front() == Some(&frame.timestamp) {
			self.oldest.pop_front();
		}
		Some(frame)
	}

	/// Return the number of frames evicted when media exceeds the playout budget.
	pub fn push(&mut self, frame: Frame, max_delay: Duration) -> usize {
		let edge = *self.edge.get_or_insert(frame.timestamp);
		// Timestamp has no `Ord`; one that doesn't compare keeps the edge.
		self.edge = Some(if frame.timestamp > edge { frame.timestamp } else { edge });
		if frame.keyframe {
			if self.waiting_keyframe {
				self.floor = Some(frame.timestamp);
			}
			self.waiting_keyframe = false;
		}
		if self.waiting_keyframe || self.below_floor(&frame) {
			return 0;
		}
		self.index(frame);
		let edge = self.edge.unwrap();
		// An unscaled timestamp has no age, so it never goes stale.
		let expired = |oldest: &moq_net::Timestamp, budget: Duration| match (edge.as_micros(), oldest.as_micros()) {
			(Ok(edge), Ok(oldest)) => edge.saturating_sub(oldest) > budget.as_micros(),
			_ => false,
		};
		let stale = |at: &moq_net::Timestamp| expired(at, max_delay);
		let before = self.frames.len();
		if let Some(oldest) = self.oldest.front().filter(|at| stale(at)) {
			// A shorter schedule makes queued references due sooner. Give the decoder
			// time to catch up under the old bound before tightening it.
			if before > 1 && !expired(oldest, self.retention) {
				return 0;
			}
			// Dropping a reference picture invalidates the rest of its GOP. Resume
			// only at a retained keyframe, never feed a broken chain to the codec.
			self.pop();
			while self.frames.front().is_some_and(|frame| !frame.keyframe) || self.oldest.front().is_some_and(stale) {
				self.pop();
			}
			self.generation += 1;
			self.waiting_keyframe = self.frames.is_empty();
			self.floor = self.frames.front().map(|frame| frame.timestamp);
			// The retained keyframe's leading pictures referenced what was just dropped.
			let mut frames = std::mem::take(&mut self.frames);
			frames.retain(|frame| !self.below_floor(frame));
			self.bytes = 0;
			self.oldest.clear();
			for frame in frames {
				self.index(frame);
			}
		}
		self.retention = max_delay;
		before - self.frames.len()
	}

	/// Append a frame, tracking its bytes and the earliest presentation time.
	fn index(&mut self, frame: Frame) {
		while self.oldest.back().is_some_and(|at| *at > frame.timestamp) {
			self.oldest.pop_back();
		}
		self.oldest.push_back(frame.timestamp);
		self.bytes += frame.payload.len();
		self.frames.push_back(frame);
	}

	fn below_floor(&self, frame: &Frame) -> bool {
		self.floor.is_some_and(|floor| frame.timestamp < floor)
	}
}

#[cfg(test)]
#[path = "buffer/test.rs"]
mod test;
