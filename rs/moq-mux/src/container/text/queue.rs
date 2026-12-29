use std::collections::BTreeMap;

use super::{Cue, Error, decode::micros};

/// Cues waiting to be written, in start order and then the order they were queued.
///
/// A publisher picks how far ahead of its frames cues start, so the queue is an ordered map, whose
/// cost per cue stays logarithmic, and it refuses to hold more than [`MAX_BYTES`](Self::MAX_BYTES).
#[derive(Default)]
pub(crate) struct Queue {
	/// By start in microseconds, then arrival.
	cues: BTreeMap<(u64, u64), Cue>,
	/// Cues ever queued, which orders equal starts.
	queued: u64,
	bytes: usize,
}

impl Queue {
	/// What the queue may hold, each cue's fixed size included: moq-net's bound on one frame, which
	/// is hundreds of hours of captions.
	pub const MAX_BYTES: usize = 32 * 1024 * 1024;

	pub fn push(&mut self, cue: Cue) -> Result<(), Error> {
		let start = micros(cue.start)?.value();
		let bytes = self.bytes.saturating_add(cost(&cue));
		if bytes > Self::MAX_BYTES {
			return Err(Error::TooManyCues);
		}
		self.bytes = bytes;
		self.cues.insert((start, self.queued), cue);
		self.queued += 1;
		Ok(())
	}

	/// The earliest cue.
	pub fn first(&self) -> Option<&Cue> {
		self.cues.first_key_value().map(|(_, cue)| cue)
	}

	/// Drop every cue starting at or after `at`.
	pub fn truncate(&mut self, at: std::time::Duration) {
		let Ok(at) = u64::try_from(at.as_nanos().div_ceil(1000)) else {
			return;
		};
		for cue in self.cues.split_off(&(at, 0)).values() {
			self.bytes -= cost(cue);
		}
	}

	/// Take the earliest cue.
	pub fn pop(&mut self) -> Option<Cue> {
		let (_, cue) = self.cues.pop_first()?;
		self.bytes -= cost(&cue);
		Some(cue)
	}
}

/// The memory a queued cue holds. Its strings never change while queued.
fn cost(cue: &Cue) -> usize {
	std::mem::size_of::<((u64, u64), Cue)>() + cue.id.capacity() + cue.settings.capacity() + cue.text.capacity()
}

#[cfg(test)]
mod test;
