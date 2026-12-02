use super::MAX_AGE;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use derive_more::Debug;

use crate::Error;

pub use moq_net::{Timescale, Timestamp};

/// Canonical timescale for the hang legacy wire format: microseconds.
///
/// The legacy container's on-wire timestamp is a single varint with no scale tag,
/// so encoders normalize to this scale and decoders attach it.
pub const TIMESCALE: Timescale = Timescale::MICRO;

/// Track properties for creating a track that carries [`Frame`]s, via
/// [`create_track`](moq_net::broadcast::Producer::create_track) or
/// [`accept`](moq_net::track::Request::accept).
///
/// Pins the track's timescale to [`TIMESCALE`], since `moq_net::track::Info::default()` is
/// untimed and refuses timestamped frames. Microseconds match the container prefix, so the
/// net-level frame timestamps that moq-lite-05 and later delta-encode on the wire aren't
/// quantized. Chain
/// [`with_timescale`](moq_net::track::Info::with_timescale) for a container that carries the
/// source's own scale instead (CMAF and Matroska both do).
///
/// Also declares [`MAX_AGE`], long enough for a segmented egress to serve a full playlist window,
/// which is why every media track should start here rather than at `Info::default()`, whose max
/// age is zero. It bounds how long a superseded group stays fresh and caps what a subscriber may
/// ask to wait for, so it never makes anyone play further behind live: the default subscription
/// joins at [`Start::LATEST`](moq_net::track::Start::LATEST), whose `max` is zero (skip the moment
/// a newer group arrives).
///
/// `priority` is the publisher's tie-break priority, and should come from
/// [`PRIORITY`](crate::catalog::PRIORITY) so every publisher orders its kinds the
/// same way (`PRIORITY.video` for a video track, and so on). It's a parameter
/// rather than a default because there is no correct value for "some media
/// track": leaving it at the unset 0 is what puts audio and video in one undifferentiated
/// tier, both on the wire and in
/// [`bandwidth::Allocator`](moq_net::bandwidth::Allocator).
pub fn track_info(priority: i8) -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(TIMESCALE)
		.with_max_age(MAX_AGE)
		.with_priority(priority)
}

/// A media frame with a timestamp and codec-specific payload.
///
/// Frames are the fundamental unit of media data in hang. Each frame contains:
/// - A timestamp when they should be rendered.
/// - A codec-specific payload.
#[derive(Clone, Debug)]
pub struct Frame {
	/// The presentation timestamp for this frame.
	///
	/// This indicates when the frame should be displayed relative to the
	/// start of the stream or some other reference point.
	/// This is NOT a wall clock time.
	pub timestamp: Timestamp,

	/// The encoded media data for this frame.
	///
	/// The format depends on the codec being used (H.264, AV1, Opus, etc.).
	/// The debug implementation shows only the payload length for brevity.
	#[debug("{} bytes", payload.len())]
	pub payload: Bytes,
}

impl Frame {
	/// Encode the frame: varint timestamp prefix followed by the raw codec payload.
	///
	/// The timestamp is normalized to [`TIMESCALE`] (microseconds) so peers using a
	/// different source scale (e.g. nanoseconds from MKV) can decode without knowing
	/// the producer's internal scale. Inverse of [`Self::decode`].
	pub fn encode(&self, buf: &mut impl BufMut) -> Result<(), Error> {
		self.encode_header(buf)?;
		buf.put_slice(&self.payload);
		Ok(())
	}

	/// Decode a frame from raw bytes (varint timestamp prefix + payload).
	///
	/// Attaches [`TIMESCALE`] (microseconds) to the decoded timestamp, matching what
	/// [`Self::encode`] writes. Inverse of [`Self::encode`].
	pub fn decode(mut buf: impl Buf) -> Result<Self, Error> {
		let value: u64 = moq_net::varint::decode_quic(&mut buf).map_err(moq_net::Error::from)?;
		let timestamp = Timestamp::new(value, TIMESCALE)?;
		let payload = buf.copy_to_bytes(buf.remaining());

		Ok(Self { timestamp, payload })
	}

	/// Write the frame to `group` as a single moq-lite frame, in the [`Self::encode`] format.
	///
	/// Prefer this over [`Self::encode`] when writing to a group: it stamps the moq-net frame
	/// timestamp so moq-lite-05 and later can delta-encode it on the wire independently of the
	/// container-level prefix.
	pub fn write_to(&self, group: &mut moq_net::group::Producer) -> Result<(), Error> {
		// The header and payload share one buffer: a frame written in chunks is copied into
		// one anyway, so building it here costs the same copy.
		let mut buf = BytesMut::with_capacity(8 + self.payload.len());
		self.encode_header(&mut buf)?;
		buf.extend_from_slice(&self.payload);

		// The prefix keeps the presentation time, while the transport time never decreases within
		// a group: a B-frame rides at the newest time so far. `write_frame` converts it into the
		// track's timescale.
		let transport = match group.latest() {
			Some(latest) if self.timestamp < latest => latest,
			_ => self.timestamp,
		};
		group.write_frame(moq_net::frame::Frame::new(transport, buf.freeze()))?;
		Ok(())
	}

	/// Write the varint timestamp prefix, normalized to [`TIMESCALE`].
	fn encode_header(&self, buf: &mut impl BufMut) -> Result<(), Error> {
		let timestamp = self.timestamp.convert(TIMESCALE)?;
		moq_net::varint::encode_quic(timestamp.value(), buf).map_err(moq_net::Error::from)?;

		Ok(())
	}
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn encode_decode_roundtrip() {
		let frame = Frame {
			timestamp: Timestamp::from_micros(1_234_567).expect("timestamp"),
			payload: Bytes::from_static(b"hello"),
		};

		let mut buf = BytesMut::new();
		frame.encode(&mut buf).expect("encode");

		let decoded = Frame::decode(buf.freeze()).expect("decode");
		assert_eq!(decoded.timestamp, frame.timestamp);
		assert_eq!(decoded.payload, frame.payload);
	}

	#[test]
	fn encode_normalizes_timescale() {
		// A nanosecond-scale source (e.g. MKV) still lands on the wire as microseconds.
		let frame = Frame {
			timestamp: Timestamp::new(1_234_567_000, Timescale::NANO).expect("timestamp"),
			payload: Bytes::from_static(b"hello"),
		};

		let mut buf = BytesMut::new();
		frame.encode(&mut buf).expect("encode");

		let decoded = Frame::decode(buf.freeze()).expect("decode");
		assert_eq!(decoded.timestamp, Timestamp::from_micros(1_234_567).expect("timestamp"));
	}

	#[test]
	fn media_tracks_declare_their_max_age() {
		// A media track is read as history (a segmented egress FETCHes segments a playlist
		// advertised), so it declares a finite max age, kept through a retimescale.
		let max_age = Some(MAX_AGE);
		assert_eq!(track_info(crate::catalog::PRIORITY.video).max_age, max_age);
		let at = track_info(crate::catalog::PRIORITY.video).with_timescale(Timescale::MILLI);
		assert_eq!(at.timescale, Some(Timescale::MILLI));
		assert_eq!(at.max_age, max_age);
	}
}
