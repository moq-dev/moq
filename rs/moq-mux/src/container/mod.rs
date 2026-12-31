//! Container formats.
//!
//! A container decides how a media frame is laid out inside a moq-lite
//! frame: framing overhead, whether multiple samples can share one moq
//! frame, and whether the same encoding doubles as a file format on disk.
//!
//! Each submodule implements one format. The wire-level ones implement
//! the [`Container`] trait, so [`Producer<C>`] and [`Consumer<C>`] can
//! be generic over the choice. The catalog announces a container per
//! track; [`catalog::hang::Wire`](crate::catalog::hang::Wire)
//! dispatches the right implementation at runtime.

use bytes::Bytes;

mod auto;
pub(crate) mod captions;
pub(crate) mod consumer;
mod declared;
pub use declared::ReorderError;
pub(crate) mod decode;
#[cfg(test)]
mod decode_test;
#[cfg(test)]
mod end_test;
mod group;
mod input;
mod join;
#[cfg(any(feature = "mkv", feature = "mp4", feature = "ts"))]
mod lang;
mod merge;
mod name;
mod producer;
#[cfg(test)]
mod record_test;
mod source;
#[cfg(test)]
pub(crate) mod test_util;
#[cfg(test)]
mod ticks_test;
#[cfg(feature = "xml")]
mod ttml;
mod writer;

pub mod cts;
pub mod export;
#[cfg(feature = "flv")]
pub mod flv;
#[cfg(feature = "mp4")]
pub mod fmp4;
#[cfg(feature = "mp4")]
pub mod isobmff;
pub mod legacy;
pub mod loc;
#[cfg(feature = "mkv")]
pub mod mkv;
#[cfg(feature = "mp4")]
pub mod mp4;
pub mod raw;
pub(crate) mod rotation;
pub mod srt;
pub mod text;
#[cfg(feature = "ts")]
pub mod ts;
pub mod vtt;

pub use consumer::{Consumer, DELAY_MAX, Delay, Playout};
pub use group::GroupConsumer;
pub(crate) use input::Input;
pub use join::Join;
pub use producer::{Finished, Guard, Producer};
pub(crate) use source::{ExportSource, Resume};
pub use writer::Writer;

// Every use of a producer's catalog rendition goes through `&mut self`, so a `!Sync` rendition
// would cost these their `Sync` for nothing.
const _: () = {
	const fn assert_sync<T: Sync>() {}
	assert_sync::<Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>>();
	#[cfg(feature = "mp4")]
	assert_sync::<fmp4::Import>();
	#[cfg(feature = "mkv")]
	assert_sync::<mkv::Import>();
	#[cfg(feature = "flv")]
	assert_sync::<flv::Import>();
	#[cfg(feature = "ts")]
	assert_sync::<ts::Import>();
};

/// The largest text sample the [fMP4 import](fmp4::Import) holds whole, and the largest video Block
/// the [MKV import](mkv::Import) does.
///
/// A text sample is rewritten only once its last byte arrives, so a larger one is refused before
/// any of it is staged. It matches moq-net's 32 MiB frame bound,
/// which the rewritten sample must fit.
/// An MKV video Block is held when fields after it decide whether it is a keyframe.
/// Other media samples stream into their frames and have no such bound.
pub(crate) const MAX_HELD_BYTES: usize = 32 * 1024 * 1024;

/// The media role that determines how a container represents frame durations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// Audio packets carry codec-defined durations.
	Audio,
	/// The group's end can time its last video frame.
	Video,
	/// Opaque data has no sample-duration semantics.
	Data,
}

/// One item of a [`Consumer`] read, in delivery order.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Read {
	/// A media frame from `group`.
	#[non_exhaustive]
	Frame {
		/// The group's sequence number. Only equality means anything: numbers may skip.
		group: u64,
		/// The media frame delivered by the group.
		frame: Frame,
	},
	/// Media after an item already read will never reach this reader: a group was skipped,
	/// evicted, or never arrived. A decoder resumes from here without the references or
	/// state that media built. Joining mid-track is not a gap: nothing was read before it.
	///
	/// The span is an upper bound, and `timestamp` is in the scale of the item that follows.
	#[non_exhaustive]
	Gap {
		/// The furthest presentation point already read. Without a per-frame duration this
		/// is the last frame's timestamp, one frame early.
		timestamp: moq_net::Timestamp,
		/// How long until the next item resumes, so it also covers any declared pause.
		duration: std::time::Duration,
	},
	/// The publisher declared that its media stops at `end`: it paused, switched source, or
	/// finished. Frames that follow from the same `group` are the stopped encoder's final
	/// packets (an audio codec's drain), whose output at or past `end` is padding. The next
	/// group starts fresh.
	#[non_exhaustive]
	End {
		/// The group's sequence number. Only equality means anything: numbers may skip.
		group: u64,
		/// Where the media stops, at the scale the marker was encoded with.
		end: moq_net::Timestamp,
	},
}

/// A decoded media frame: timestamp, payload bytes, keyframe flag.
///
/// `payload` is the raw codec bitstream that gets handed to the decoder.
/// The exact shape depends on the codec (Annex B for H.264/H.265, OBU for
/// AV1, and so on). Build one with [`Frame::new`] and its `with_*` setters.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Frame {
	/// Presentation timestamp.
	///
	/// Each container picks its own native scale: fmp4 uses the source
	/// `mdhd.timescale`, mkv uses nanoseconds, legacy is fixed at microseconds.
	/// LOC defaults to microseconds but a decoded frame keeps whatever per-frame
	/// timescale the wire carried, so an exporter can re-emit without forcing
	/// micros. Frames within a track must be in *decode* order, not display
	/// order. B-frames may have non-monotonic presentation timestamps.
	pub timestamp: moq_net::Timestamp,

	/// Decode timestamp, when it differs from [`timestamp`](Self::timestamp), or `None` when the
	/// frame decodes at its presentation time.
	///
	/// A [decode-order](Container::decode_order) container writes each frame to the transport at
	/// its decode time and groups by it: `raw`, which therefore refuses a reordered frame, and
	/// `cts`, which this build still only reads (a decoded `cts` frame reports it). Other
	/// containers ignore it: they carry the presentation time in the payload and stamp the
	/// transport with the newest one so far in the group, since a group's timestamps never
	/// decrease.
	pub decode: Option<moq_net::Timestamp>,

	/// Sample duration in the frame's own scale, when the container reports it.
	///
	/// CMAF carries a per-sample duration (trun sample-duration). Legacy and LOC
	/// can fill it from a group end or legacy marker that has already landed when a
	/// [`GroupConsumer`] reads the frame, as in a fetched group. Streaming
	/// muxers receive the later endpoint separately, so media stays immediately available.
	/// The [`Consumer`] adds it to `timestamp` to learn how far a group has
	/// presented, so it can advance to a newer group as soon as the gap is
	/// covered instead of waiting out the max delay budget.
	pub duration: Option<moq_net::Timestamp>,

	/// Encoded codec payload.
	pub payload: Bytes,

	/// Whether this frame opens a group, or is a video keyframe.
	///
	/// Containers that carry the bit on the wire (CMAF reads it from
	/// trun sample-flags) set it for video; containers that don't (Legacy,
	/// LOC) leave it `false`. The wrapping [`Consumer`] still asserts
	/// "first frame in a group is a keyframe" as a fallback, so the
	/// Legacy/LOC case lands correctly without anyone having to know. For
	/// audio, whose samples are all independently decodable, that fallback
	/// is the only source: the bit marks the group boundary the publisher
	/// drew, never a per-sample sync flag.
	pub keyframe: bool,
}

impl Frame {
	/// A frame presented and decoded at `timestamp`, with no known duration, that opens no group.
	pub fn new(timestamp: moq_net::Timestamp, payload: impl Into<Bytes>) -> Self {
		Self {
			timestamp,
			decode: None,
			duration: None,
			payload: payload.into(),
			keyframe: false,
		}
	}

	/// Set whether this frame opens a group, or is a video keyframe.
	pub fn with_keyframe(mut self, keyframe: bool) -> Self {
		self.keyframe = keyframe;
		self
	}

	/// Set the decode timestamp, when it differs from the presentation one.
	pub fn with_decode(mut self, decode: impl Into<Option<moq_net::Timestamp>>) -> Self {
		self.decode = decode.into();
		self
	}

	/// Set the sample duration, in the frame's own scale.
	pub fn with_duration(mut self, duration: impl Into<Option<moq_net::Timestamp>>) -> Self {
		self.duration = duration.into();
		self
	}
}

/// A media timestamp's time since its track's zero, or `None` when [unscaled](moq_net::Timestamp::unscaled).
///
/// A [`Consumer`] refuses an unscaled frame as it decodes, so every frame an export reads has a
/// time; where nothing can return the error, skipping one only has to never panic.
pub(crate) fn time(timestamp: moq_net::Timestamp) -> Option<std::time::Duration> {
	std::time::Duration::try_from(timestamp).ok()
}

/// The 90 kHz clock MPEG-TS stamps a PTS and DTS in, which the TS and Matroska exporters'
/// decode clocks count in too.
pub(crate) const NINETY_KHZ: moq_net::Timescale = match moq_net::Timescale::new(90_000) {
	Ok(scale) => scale,
	Err(_) => unreachable!(),
};

/// `timestamp` counted in `scale`'s ticks, rounded down: the clock an exporter's container
/// stamps (90 kHz for MPEG-TS, milliseconds for FLV).
///
/// Refuses an [unscaled](moq_net::Timestamp::unscaled) timestamp and one whose ticks pass what a
/// timestamp holds, rather than truncating a hostile publisher's time into another.
pub(crate) fn ticks(timestamp: moq_net::Timestamp, scale: moq_net::Timescale) -> Result<u64, moq_net::TimeOverflow> {
	Ok(timestamp.convert(scale)?.value())
}

/// `timestamp` in microseconds for a message, or its debug form when unscaled.
fn micros(timestamp: moq_net::Timestamp) -> String {
	match timestamp.as_micros() {
		Ok(micros) => format!("{micros} µs"),
		Err(_) => format!("{timestamp:?}"),
	}
}

/// Greatest common divisor for reducing exact timestamp ratios.
pub(crate) fn gcd(mut a: u128, mut b: u128) -> u128 {
	while b != 0 {
		(a, b) = (b, a % b);
	}
	a
}

/// The later of two timestamps, `a` when they don't compare: [`moq_net::Timestamp`] has no
/// [`Ord`], since an unscaled one orders against no scaled one.
pub(crate) fn later(a: moq_net::Timestamp, b: moq_net::Timestamp) -> moq_net::Timestamp {
	if b > a { b } else { a }
}

/// The earlier of two timestamps, `a` when they don't compare; see [`later`].
pub(crate) fn earlier(a: moq_net::Timestamp, b: moq_net::Timestamp) -> moq_net::Timestamp {
	if b < a { b } else { a }
}

/// The decode time `delay` before `presentation`, in its scale, or the timeline's zero for a
/// picture that decodes before it, so decode times stay in order and never pass a presentation time.
pub(crate) fn decode_time(
	presentation: moq_net::Timestamp,
	delay: moq_net::Timestamp,
) -> Result<moq_net::Timestamp, moq_net::Error> {
	let scale = presentation.scale().ok_or(moq_net::TimestampError::Unscaled)?;
	let delay = delay.convert(scale).map_err(|_| moq_net::TimestampError::Overflow)?;
	moq_net::Timestamp::new(presentation.value().saturating_sub(delay.value()), scale)
		.map_err(|_| moq_net::TimestampError::Overflow.into())
}

/// Whether `left` is before `right` at full precision, a tie across scales included as not
/// before; false when either is unscaled.
fn timestamp_before(left: moq_net::Timestamp, right: moq_net::Timestamp) -> bool {
	match (left.scale(), right.scale()) {
		(Some(lhs), Some(rhs)) => {
			(left.value() as u128) * (rhs.as_u64() as u128) < (right.value() as u128) * (lhs.as_u64() as u128)
		}
		_ => false,
	}
}

/// A group's highest presentation timestamp. On a decode-order track with composition
/// offsets the transport end is a decode time, so it cannot time a picture.
#[derive(Default)]
struct Presentation {
	highest: Option<moq_net::Timestamp>,
	shifted: bool,
}

impl Presentation {
	fn observe(&mut self, format: &impl Container, frame: &Frame) {
		self.shifted |= format.decode_order() && frame.decode.is_some();
		// Keep the last picture on a tie, even when LOC encoded the same instant at two scales.
		if self.highest.is_none_or(|at| !timestamp_before(frame.timestamp, at)) {
			self.highest = Some(frame.timestamp);
		}
	}

	fn end(&self, group: &moq_net::group::Consumer) -> Option<moq_net::Timestamp> {
		if self.shifted { None } else { group_end(group) }
	}
}

/// A whole group's exclusive end in its own timescale.
fn group_end(group: &moq_net::group::Consumer) -> Option<moq_net::Timestamp> {
	let end = group.end()?;
	// A range can return EOF before the picture this end belongs to.
	if group.index() < group.frame_count() as u64 {
		return None;
	}
	moq_net::Timestamp::new(end, group.timescale()?).ok()
}

/// Stamp `frame` with the duration that ends at `bound`, unless it already has one.
pub(crate) fn close_duration(frame: &mut Frame, bound: moq_net::Timestamp) {
	if frame.duration.is_some() {
		return;
	}
	let (Some(end), Some(start)) = (bound.scale(), frame.timestamp.scale()) else {
		return;
	};
	// Subtract before rounding, then express the gap in the finer of the two scales.
	let until = u128::from(bound.value()) * u128::from(start.as_u64());
	let from = u128::from(frame.timestamp.value()) * u128::from(end.as_u64());
	let ticks = until.saturating_sub(from) / u128::from(start.min(end).as_u64());
	if ticks > 0
		&& let Ok(value) = u64::try_from(ticks)
	{
		frame.duration = moq_net::Timestamp::new(value, start.max(end)).ok();
	}
}

/// A non-keyframe frame arrived with no open group.
///
/// A track must open with a keyframe (and so must the frame after
/// [`cut`](Producer::cut)).
/// [`Producer::write`] returns this so a caller joining mid-stream can skip
/// frames until the first keyframe instead of treating it as fatal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("missing keyframe: a group must open on a keyframe")]
pub struct MissingKeyframe;

/// An explicit endpoint precedes a frame of the group it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("group endpoint precedes a frame of its own")]
pub struct InvalidEnd;

/// A group starts before the previous group did: the source restarted, which is a new broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
	"frame timestamp {} is below the previous group's start {}",
	micros(*.timestamp),
	micros(*.floor)
)]
pub struct TimestampRewind {
	/// The refused frame's timestamp.
	pub timestamp: moq_net::Timestamp,
	/// The lowest allowed timestamp: the previous group's start.
	pub floor: moq_net::Timestamp,
}

/// Encode and decode media frames over a moq-lite group.
///
/// Implementors decide how many [`Frame`]s map onto one moq-lite frame:
/// Legacy and LOC write one media frame per moq-lite frame; CMAF can
/// pack many samples into a single moof+mdat fragment.
pub trait Container {
	/// Container-specific error. Must be convertible from [`moq_net::Error`]
	/// (so IO errors propagate), [`MissingKeyframe`], [`InvalidEnd`], and
	/// [`TimestampRewind`] (so the producer can reject invalid group boundaries).
	type Error: std::error::Error
		+ Send
		+ Sync
		+ Unpin
		+ From<moq_net::Error>
		+ From<MissingKeyframe>
		+ From<InvalidEnd>
		+ From<TimestampRewind>;

	/// Encode one or more frames into moq-lite frames written to `group`, whose first frame
	/// creates it on the track.
	fn write(&self, group: &mut Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error>;

	/// Decode one moq-lite frame read from a group into media frames.
	///
	/// A single moq-lite frame may carry several media frames (e.g. all samples in a
	/// CMAF fragment), or none (a CMAF fragment with zero samples), which is not the
	/// end of the group.
	///
	/// On a data track an empty batch is the discontinuity marker, so a data
	/// container returns one only for an object with no bytes, and refuses any
	/// other object that decodes to no frames.
	fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error>;

	/// Return the endpoint timestamp when `frame` carries empty-payload metadata.
	///
	/// For video this bounds the preceding frame; for audio it bounds source samples
	/// before terminal codec packets. A consumer never submits the marker to a decoder.
	/// Formats without endpoint metadata use the default.
	fn end(&self, _frame: &Frame) -> Option<moq_net::Timestamp> {
		None
	}

	/// The media role, when this format represents an audio or video track.
	fn kind(&self) -> Kind {
		Kind::Data
	}

	/// Whether the transport carries each frame's [`decode`](Frame::decode) time, so a
	/// [`Producer`] groups frames by it. Otherwise the producer ignores decode times and the
	/// payload carries each frame's presentation time.
	fn decode_order(&self) -> bool {
		false
	}

	/// Refuse a format this build can read but not write, before a producer is built for it.
	///
	/// A catalog checks this before advertising a rendition, so a consumer never sees one whose
	/// first write would fail.
	fn writable(&self) -> Result<(), Self::Error> {
		Ok(())
	}

	/// Refuse a frame this format has no encoding for, by default any frame of an unwritable format.
	///
	/// A [`Producer`] checks each frame on entry, before it cuts a group or buffers anything, so a
	/// refused frame leaves the open group and the buffered frames as they were.
	fn check(&self, _frame: &Frame) -> Result<(), Self::Error> {
		self.writable()
	}

	/// Write any format-specific endpoint before the producer closes the group.
	fn finish_group(
		&self,
		_group: &mut crate::container::Writer<'_>,
		_end: Option<moq_net::Timestamp>,
	) -> Result<(), Self::Error> {
		Ok(())
	}
}
