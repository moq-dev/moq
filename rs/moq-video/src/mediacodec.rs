//! The parts of the Android MediaCodec backends that need no NDK, kept here so
//! host tests cover them: when to give up on a codec (shared by the encoder and
//! decoder), and the encoder's keyframe requests, timestamp pairing, and
//! parameter sets.
//!
//! Every wait on the codec is a loop of short native waits, because collecting
//! its output is what frees its input. [`Stall`] bounds that loop by the codec's
//! silence rather than by the time taken: a slow device or a busy host gets as
//! long as it needs while it keeps answering, and a codec that never answers
//! still fails the call.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use moq_net::Timestamp;

use crate::encode::Codec;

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

/// Track cuts by codec sample time: two frames may share a source timestamp.
/// A retry targets a later input, but any IDR from the original cut on counts.
pub(crate) enum Keyframe {
	Idle,
	Waiting { cut: i64, requested: i64 },
	Retry { cut: i64 },
}

impl Keyframe {
	/// A new cut supersedes the last one. While its picture is still in flight,
	/// repeating the request on each input can force a whole burst of IDRs.
	pub(crate) fn request(&self, cut: bool, sample_time: i64) -> Option<Self> {
		let target = match *self {
			_ if cut => sample_time,
			Self::Retry { cut } => cut,
			_ => return None,
		};
		Some(Self::Waiting {
			cut: target,
			requested: sample_time,
		})
	}

	pub(crate) fn observe(&mut self, sample_time: i64, keyframe: bool) {
		match *self {
			Self::Waiting { cut, .. } | Self::Retry { cut } if keyframe && sample_time >= cut => *self = Self::Idle,
			Self::Waiting { cut, requested } if sample_time > requested => *self = Self::Retry { cut },
			_ => {}
		}
	}
}

/// The timestamp of the frame an output belongs to, found by the sample time the
/// codec echoed back and removed from `pending`.
///
/// Falls back to the oldest frame still outstanding when the sample time matches
/// nothing: the encoder emits access units in the order it was fed (low latency,
/// no reordering), so oldest-first is the right pairing, and dropping the packet
/// or stamping it with the wrong frame would both be worse.
pub(crate) fn take_timestamp(
	pending: &mut VecDeque<(i64, Timestamp)>,
	last: &mut Option<Timestamp>,
	sample_time: i64,
) -> Timestamp {
	// `remove` rather than `pop_front`: without reordering these coincide, but a
	// codec that did reorder would otherwise pair every later packet wrongly.
	let matched = match pending.iter().position(|(fed, _)| *fed == sample_time) {
		Some(index) => pending.remove(index),
		None => {
			let oldest = pending.pop_front();
			if oldest.is_some() {
				tracing::debug!(sample_time, "encoder output did not match a fed sample time");
			}
			oldest
		}
	};

	match matched {
		Some((_, timestamp)) => {
			*last = Some(timestamp);
			timestamp
		}
		// Nothing outstanding: the codec produced more access units than it was fed
		// frames, which shouldn't happen. Repeat the last frame's time so the
		// stream keeps flowing in order rather than jumping backwards.
		None => {
			tracing::warn!("encoder produced output with no frame outstanding");
			last.unwrap_or(Timestamp::ZERO)
		}
	}
}

/// A keyframe with the parameter sets in front of it, so a subscriber joining
/// there can decode without having seen the codec-config buffer.
///
/// Left alone when the codec already prepended them itself, which some devices
/// do whether or not they were asked.
pub(crate) fn with_parameter_sets(sets: Option<&Bytes>, codec: Codec, unit: Bytes) -> Bytes {
	let Some(sets) = sets else { return unit };
	if opens_with_parameter_set(&unit, codec) {
		return unit;
	}
	let mut out = BytesMut::with_capacity(sets.len() + unit.len());
	out.put_slice(sets);
	out.put_slice(&unit);
	out.freeze()
}

/// Whether an Annex-B access unit opens with a parameter set: an H.264 SPS
/// (type 7), or an H.265 VPS or SPS (types 32 and 33).
fn opens_with_parameter_set(unit: &[u8], codec: Codec) -> bool {
	let header = match unit {
		[0, 0, 0, 1, header, ..] | [0, 0, 1, header, ..] => *header,
		_ => return false,
	};
	match codec {
		Codec::H265 => matches!((header >> 1) & 0x3f, 32 | 33),
		_ => header & 0x1f == 7,
	}
}

#[cfg(test)]
mod test;
