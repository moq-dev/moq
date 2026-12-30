//! Whether the source's clock stepped onto another timeline, or its PAT named another
//! program, either of which ends the import's identity.
//!
//! A contribution switched between two encoders whose clocks were never locked steps every
//! timestamp at once without `discontinuity_indicator`. Splicing the two would put two sources
//! on one timeline, and a step back would break the rule that group starts never go
//! backwards within an identity, so the import ends its identity at the step and hands the
//! input from there to a caller that republishes it under a new identity.
//!
//! The step is judged the way ffmpeg infers an unflagged one: the program clock and every
//! elementary stream that keeps a timestamp cadence step together, forward by more than
//! [`LEAP`] or back by any amount short of the 33-bit wrap. TR 101 290's 100 ms bound would
//! read SRT loss as a step. One clock stepping alone, such as a corrupt PCR or a stream whose
//! PTS jumps, is not a new source and is left to the import. After a flagged break, the
//! streams stepping back is a rewind; one stepping forward splices as before.
//!
//! A PAT naming another `transport_stream_id` or program number is another source too, even
//! when it arrives before the new source's first clock reading. The new identity reads from
//! the packet that completes that PAT, so one spanning packets is read at its next repetition.

use std::time::Duration;

use bytes::Bytes;

use super::error::{Result, malformed};

/// The source's clock stepped onto another timeline, or its PAT named another program, so the
/// [`Import`](super::Import) ended its identity there.
///
/// Only [`Republish`](super::Republish) sees it, and reads [`remainder`](Self::remainder) into a
/// new identity on the same path; a raw import fails with [`Error::Restarted`](super::Error::Restarted).
#[derive(Clone, Debug)]
pub(super) struct Restart {
	/// How the source changed.
	pub step: Step,
	/// The input from the step on, which this import did not read, in the chunks it came in, each
	/// with when the transport says it was sent, for the clock of the identity that reads it.
	pub remainder: Vec<(Bytes, Option<kio::clock::Wall>)>,
}

impl Restart {
	/// What the engine judged, with the input it left unread.
	pub fn new(
		step: kodecs_mpegts::step::Step,
		remainder: Vec<(Bytes, kodecs_mpegts::demux::Arrival)>,
	) -> Result<Self> {
		Ok(Self {
			step: published(step)?,
			// The sent time came from a `Wall`, so it goes back into one.
			remainder: (remainder.into_iter())
				.map(|(chunk, time)| (chunk, time.sent.and_then(|sent| sent.try_into().ok())))
				.collect(),
		})
	}

	#[cfg(test)]
	/// The remainder's bytes, joined.
	pub fn rest(&self) -> Vec<u8> {
		self.remainder
			.iter()
			.flat_map(|(chunk, _)| chunk.iter().copied())
			.collect()
	}
}

/// How the source changed, ending an import's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
	/// Back by `by`, after a `discontinuity_indicator` when `flagged`.
	Rewind {
		/// How far back.
		by: Duration,
		/// Whether the clock PID flagged the break.
		flagged: bool,
	},
	/// Forward by `by`, more than 10 s, without a `discontinuity_indicator`.
	Leap {
		/// How far forward.
		by: Duration,
	},
	/// The PAT named another `transport_stream_id` or program number for the imported program.
	Identity {
		/// The new `transport_stream_id`.
		transport_stream_id: u16,
		/// The new program number.
		program_number: u16,
	},
}

impl std::fmt::Display for Step {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Rewind { by, flagged: true } => write!(f, "clock went back {by:?} after a flagged break"),
			Self::Rewind { by, flagged: false } => {
				write!(f, "clock went back {by:?} without a discontinuity_indicator")
			}
			Self::Leap { by } => write!(f, "clock jumped forward {by:?} without a discontinuity_indicator"),
			Self::Identity {
				transport_stream_id,
				program_number,
			} => write!(
				f,
				"PAT named transport_stream_id {transport_stream_id} program {program_number}"
			),
		}
	}
}

/// The engine's `step` as the published [`Step`]. A function, as a `From` impl would publish the
/// engine's type.
fn published(step: kodecs_mpegts::step::Step) -> Result<Step> {
	use kodecs_mpegts::step::Step as Engine;
	Ok(match step {
		Engine::Rewind { by, flagged } => Step::Rewind { by, flagged },
		Engine::Leap { by } => Step::Leap { by },
		Engine::Identity {
			transport_stream_id,
			program_number,
		} => Step::Identity {
			transport_stream_id,
			program_number,
		},
		// A way to step a later engine adds still ends the identity.
		step => return Err(malformed!("the source changed: {step}")),
	})
}
