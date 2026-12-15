//! The tagged reads encoded and decoded media consumers deliver.
//!
//! Encoded media and both decoders hand over the same three kinds of read, so a C player
//! handles loss and encoder ends alike for every media type.

use crate::{Error, moq_timestamp};

/// Which kind of media read was delivered: a frame, or a break between frames.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_decode_read_kind {
	/// A media frame.
	MOQ_DECODE_READ_FRAME = 0,
	/// Media after what was already read was lost: a group was skipped or never arrived.
	/// What follows does not continue what came before.
	MOQ_DECODE_READ_GAP = 1,
	/// The publisher stopped its encoder: it paused, switched source, or finished. What
	/// follows comes from a fresh encoder.
	MOQ_DECODE_READ_END = 2,
}

/// Where a decoder starts on a track that already holds groups.
///
/// Exposed in the header for readability; the field that carries it is typed `u32`, so an
/// unknown discriminant fails with `Error::InvalidCode` instead of being UB.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_decode_start {
	/// Reach back by the maximum delay (zero by default) plus any audio warmup.
	/// Set `delay.max_unlimited = true` and leave `delay.min_stated` false
	/// to decode every cached group.
	MOQ_DECODE_START_OLDEST = 0,
	/// The group covering the live edge less the playout delay (and an audio track's warmup),
	/// as far back as the max delay and the track's max age keep groups, skipping the older
	/// cached backlog. What a live player wants. A reopened decoder reaches back over media it
	/// may already have played, which a player switching renditions trims at what it played
	/// last. Opening waits for the track's live edge, or its end.
	MOQ_DECODE_START_LATEST = 1,
}

impl moq_decode_start {
	/// Validate a start code from C.
	pub(crate) fn from_u32(value: u32) -> Result<Self, Error> {
		Ok(match value {
			v if v == Self::MOQ_DECODE_START_OLDEST as u32 => Self::MOQ_DECODE_START_OLDEST,
			v if v == Self::MOQ_DECODE_START_LATEST as u32 => Self::MOQ_DECODE_START_LATEST,
			_ => return Err(Error::InvalidCode),
		})
	}
}

/// Lost media, for a [moq_decode_read_kind::MOQ_DECODE_READ_GAP] read.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct moq_decode_gap {
	/// The furthest presentation point already read.
	pub timestamp: moq_timestamp,
	/// An upper bound on how long until the next frame resumes, in microseconds.
	pub duration_us: u64,
}

/// A delivered read held by its id.
#[derive(Clone)]
pub(crate) enum Read<F> {
	Frame(F),
	Gap(moq_decode_gap),
	End(moq_timestamp),
}

impl<F> Read<F> {
	pub(crate) fn gap(timestamp: moq_net::Timestamp, duration: std::time::Duration) -> Result<Self, Error> {
		Ok(Self::Gap(moq_decode_gap {
			timestamp: timestamp.into(),
			duration_us: duration
				.as_micros()
				.try_into()
				.map_err(|_| Error::TimestampOverflow(moq_net::TimeOverflow))?,
		}))
	}

	pub(crate) fn end(end: moq_net::Timestamp) -> Self {
		Self::End(end.into())
	}

	/// The C kind, plus the gap and end fields a non-frame read fills.
	pub(crate) fn info(&self) -> (moq_decode_read_kind, moq_decode_gap, moq_timestamp) {
		match self {
			Self::Frame(_) => (
				moq_decode_read_kind::MOQ_DECODE_READ_FRAME,
				moq_decode_gap::default(),
				moq_timestamp::default(),
			),
			Self::Gap(gap) => (
				moq_decode_read_kind::MOQ_DECODE_READ_GAP,
				*gap,
				moq_timestamp::default(),
			),
			Self::End(end) => (
				moq_decode_read_kind::MOQ_DECODE_READ_END,
				moq_decode_gap::default(),
				*end,
			),
		}
	}
}
