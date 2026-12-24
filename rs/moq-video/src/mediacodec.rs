//! When to give up on Android's MediaCodec, shared by its encoder and decoder.
//!
//! Every wait on the codec is a loop of short native waits, because collecting
//! its output is what frees its input. [`Stall`] bounds that loop by the codec's
//! silence rather than by the time taken: a slow device or a busy host gets as
//! long as it needs while it keeps answering, and a codec that never answers
//! still fails the call.

use std::time::Duration;

/// How long to wait on a silent codec before calling it stuck.
///
/// Not a latency budget: a working codec is waited on only until it answers.
/// It has to exceed the longest a slow one takes over a single picture, since
/// it says nothing until that picture is out.
pub(crate) const STUCK: Duration = Duration::from_secs(10);

/// What one drain of the codec's output found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Drained {
	/// Nothing: the codec said nothing for the whole wait.
	Nothing,
	/// The codec answered, and may have more to come.
	Output,
	/// The codec reported end of stream, so nothing more is coming.
	Ended,
}

/// How long a codec has been silent, summed from the waits that ran out.
///
/// Counting waits rather than reading a clock leaves out time the caller spent
/// descheduled or suspended, when nobody was there to see an answer.
pub(crate) struct Stall {
	limit: Duration,
	silent: Duration,
}

impl Stall {
	pub(crate) fn new(limit: Duration) -> Self {
		Self {
			limit,
			silent: Duration::ZERO,
		}
	}

	/// Count a wait of `wait` by what it found: only output starts the limit over.
	pub(crate) fn waited(&mut self, wait: Duration, found: Drained) {
		self.silent = match found {
			Drained::Output => Duration::ZERO,
			Drained::Nothing | Drained::Ended => self.silent.saturating_add(wait),
		};
	}

	/// Whether the codec has been silent for the whole limit.
	pub(crate) fn stuck(&self) -> bool {
		self.silent >= self.limit
	}
}

#[cfg(test)]
mod test;
