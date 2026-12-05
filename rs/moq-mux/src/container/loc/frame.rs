//! Frame encoding for the Low Overhead Container (LOC) defined in
//! [draft-ietf-moq-loc-04](https://www.ietf.org/archive/id/draft-ietf-moq-loc-04.html).
//!
//! A LOC frame is laid out as:
//!
//! ```text
//! [varint: properties_length]
//! [properties_block: properties_length bytes of KVPs]
//! [codec_bitstream: remaining bytes]
//! ```
//!
//! Each KVP starts with a delta-encoded type id, so properties are serialized in
//! ascending type order. Even types carry a single varint value, odd types carry
//! length-prefixed bytes. Recognized types:
//!
//! | ID   | Name        | Decoded into       |
//! |------|-------------|--------------------|
//! | 0x08 | Timescale   | [`Frame::timescale`] (optional, per-frame override) |
//! | 0x0d | Video Config | Skipped. The hang catalog's `description` is authoritative. |
//! | 0x10 | Timestamp   | [`Frame::timestamp`] (required) |
//!
//! Any other property is silently skipped on decode and never emitted on
//! encode. Public properties are not handled here. They belong in the MoQ
//! object header and are stripped by the transport layer.
//!
//! Varint encoding is QUIC-style throughout via [`moq_net::varint`].

use bytes::{Buf, Bytes, BytesMut};
use moq_net::{BoundsExceeded, DecodeError, EncodeError, Timescale, varint};

/// Property IDs recognized by this implementation.
const PROP_TIMESCALE: u64 = 0x08;
const PROP_TIMESTAMP: u64 = 0x10;

/// The Timestamp id from draft-03, accepted on decode so frames from an older
/// peer (including our own releases) still carry a timestamp.
///
/// Only the value from draft-03's IANA table is honored. Draft-03's body text
/// disagreed with its own table and said 0x0A, which draft-04 assigns to Secure
/// Objects private properties, so decoding 0x0A as a timestamp would misread
/// somebody else's property.
const PROP_TIMESTAMP_DRAFT03: u64 = 0x06;

/// A decoded LOC frame.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Frame {
	/// Presentation timestamp, in units determined by the active timescale.
	pub timestamp: u64,

	/// Per-frame timescale override (property 0x08).
	///
	/// `Some` when the frame carries an explicit timescale, `None` when it
	/// relies on the catalog's default.
	pub timescale: Option<Timescale>,

	/// Codec bitstream payload (the bytes after the properties block).
	pub payload: Bytes,
}

impl Frame {
	/// A frame at `timestamp` in the catalog's default timescale, with no per-frame override.
	pub fn new(timestamp: u64, payload: Bytes) -> Self {
		Self {
			timestamp,
			timescale: None,
			payload,
		}
	}
}

/// Errors from LOC frame encode/decode.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The frame's property block did not contain a 0x10 (Timestamp) entry.
	#[error("loc frame missing required timestamp property")]
	MissingTimestamp,

	/// The property block ran past `properties_length` or was otherwise malformed.
	#[error("malformed loc properties")]
	MalformedProperties,

	/// A varint did not fit in the buffer.
	#[error("short buffer")]
	ShortBuffer,

	/// A value exceeds the 62-bit varint range.
	#[error("value out of range: {0}")]
	OutOfRange(#[from] BoundsExceeded),
}

// DecodeError / EncodeError intentionally collapse into ShortBuffer vs the
// caller's catch-all variant, so they stay as manual From impls; #[from] can't
// express that mapping.
impl From<DecodeError> for Error {
	fn from(err: DecodeError) -> Self {
		match err {
			DecodeError::Short => Self::ShortBuffer,
			_ => Self::MalformedProperties,
		}
	}
}

impl From<EncodeError> for Error {
	fn from(err: EncodeError) -> Self {
		match err {
			EncodeError::Short => Self::ShortBuffer,
			_ => Self::OutOfRange(BoundsExceeded),
		}
	}
}

/// Decode a LOC frame.
///
/// Consumes the properties_length prefix, walks the bounded property block,
/// and returns the remainder as `payload`.
pub fn decode(mut buf: Bytes) -> Result<Frame, Error> {
	let properties_length = varint::decode_quic(&mut buf)?;
	let properties_length: usize = properties_length.try_into().map_err(|_| Error::MalformedProperties)?;

	if properties_length > buf.remaining() {
		return Err(Error::MalformedProperties);
	}

	let mut props = buf.split_to(properties_length);

	let mut timestamp: Option<u64> = None;
	let mut timescale: Option<Timescale> = None;
	let mut prev_type: u64 = 0;
	let mut first = true;

	while props.has_remaining() {
		let delta = varint::decode_quic(&mut props)?;
		let abs = if first {
			first = false;
			delta
		} else {
			prev_type.checked_add(delta).ok_or(Error::MalformedProperties)?
		};
		prev_type = abs;

		if abs % 2 == 0 {
			let value = varint::decode_quic(&mut props)?;
			match abs {
				PROP_TIMESTAMP | PROP_TIMESTAMP_DRAFT03 => timestamp = Some(value),
				// A zero timescale would divide by zero.
				PROP_TIMESCALE => timescale = Some(Timescale::new(value).map_err(|_| Error::MalformedProperties)?),
				_ => {}
			}
		} else {
			let len = varint::decode_quic(&mut props)?;
			let len: usize = len.try_into().map_err(|_| Error::MalformedProperties)?;
			if len > props.remaining() {
				return Err(Error::MalformedProperties);
			}
			// We don't care about any odd-typed property today; PROP_VIDEO_CONFIG
			// (0x0d) and any unknown ID are skipped.
			props.advance(len);
		}
	}

	let timestamp = timestamp.ok_or(Error::MissingTimestamp)?;

	Ok(Frame {
		timestamp,
		timescale,
		payload: buf,
	})
}

/// Encode a LOC frame: its 0x10 Timestamp property, preceded by a 0x08 Timescale
/// property when [`Frame::timescale`] is set.
pub fn encode(frame: &Frame) -> Result<Bytes, Error> {
	// Properties are delta-encoded in ascending type order.
	let mut props = BytesMut::with_capacity(16);
	let mut prev_type = 0;
	if let Some(timescale) = frame.timescale {
		varint::encode_quic(PROP_TIMESCALE, &mut props)?;
		varint::encode_quic(timescale.as_u64(), &mut props)?;
		prev_type = PROP_TIMESCALE;
	}
	varint::encode_quic(PROP_TIMESTAMP - prev_type, &mut props)?;
	varint::encode_quic(frame.timestamp, &mut props)?;

	let mut out = BytesMut::with_capacity(props.len() + frame.payload.len() + 8);
	varint::encode_quic(props.len() as u64, &mut out)?;
	out.extend_from_slice(&props);
	out.extend_from_slice(&frame.payload);

	Ok(out.freeze())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Test helper: write a u64 as a QUIC varint into `buf`.
	fn write_varint(buf: &mut BytesMut, value: u64) {
		varint::encode_quic(value, buf).unwrap();
	}

	fn frame(timestamp: u64, timescale: Option<u64>, payload: &'static [u8]) -> Frame {
		Frame {
			timestamp,
			timescale: timescale.map(|scale| Timescale::new(scale).unwrap()),
			payload: Bytes::from_static(payload),
		}
	}

	#[test]
	fn roundtrip() {
		for timescale in [None, Some(1), Some(48_000), Some(90_000)] {
			let input = frame(12345, timescale, b"hello world");
			let decoded = decode(encode(&input).unwrap()).unwrap();
			assert_eq!(decoded.timestamp, input.timestamp);
			assert_eq!(decoded.timescale, input.timescale);
			assert_eq!(decoded.payload, input.payload);
		}
	}

	#[test]
	fn encode_timescale_before_timestamp() {
		// 0x08 then a delta of 8 to reach 0x10, matching the hand-built frame below.
		let encoded = encode(&frame(96_000, Some(48_000), b"payload")).unwrap();

		let mut props = BytesMut::new();
		write_varint(&mut props, PROP_TIMESCALE);
		write_varint(&mut props, 48_000);
		write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE);
		write_varint(&mut props, 96_000);
		let mut expected = BytesMut::new();
		write_varint(&mut expected, props.len() as u64);
		expected.extend_from_slice(&props);
		expected.extend_from_slice(b"payload");

		assert_eq!(encoded, expected.freeze());
	}

	#[test]
	fn decode_per_frame_timescale() {
		// Manually craft: properties = [delta=0x08 timescale=48000, delta=0x08 (abs=0x10) timestamp=96000]
		let mut props = BytesMut::new();
		write_varint(&mut props, PROP_TIMESCALE);
		write_varint(&mut props, 48_000);
		write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE); // delta = 8
		write_varint(&mut props, 96_000);

		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		frame.extend_from_slice(b"payload");

		let decoded = decode(frame.freeze()).unwrap();
		assert_eq!(decoded.timestamp, 96_000);
		assert_eq!(decoded.timescale, Some(Timescale::new(48_000).unwrap()));
		assert_eq!(decoded.payload, Bytes::from_static(b"payload"));
	}

	#[test]
	fn decode_skips_video_config() {
		// properties = [delta=0x0d (video config) bytes=[1,2,3], delta=0x03 (abs=0x10) timestamp=10]
		let mut props = BytesMut::new();
		write_varint(&mut props, 0x0d);
		write_varint(&mut props, 3); // length
		props.extend_from_slice(&[0x01, 0x02, 0x03]);
		write_varint(&mut props, PROP_TIMESTAMP - 0x0d); // delta = 3
		write_varint(&mut props, 10);

		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		frame.extend_from_slice(b"data");

		let decoded = decode(frame.freeze()).unwrap();
		assert_eq!(decoded.timestamp, 10);
		assert_eq!(decoded.timescale, None);
		assert_eq!(decoded.payload, Bytes::from_static(b"data"));
	}

	#[test]
	fn decode_missing_timestamp_errors() {
		// properties = [delta=0x08 timescale=1000], no timestamp
		let mut props = BytesMut::new();
		write_varint(&mut props, PROP_TIMESCALE);
		write_varint(&mut props, 1000);

		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		frame.extend_from_slice(b"x");

		assert!(matches!(decode(frame.freeze()), Err(Error::MissingTimestamp)));
	}

	#[test]
	fn decode_empty_properties_errors() {
		let mut frame = BytesMut::new();
		write_varint(&mut frame, 0);
		frame.extend_from_slice(b"payload");

		assert!(matches!(decode(frame.freeze()), Err(Error::MissingTimestamp)));
	}

	#[test]
	fn decode_rejects_zero_timescale() {
		// Per-frame 0x08 timescale of 0 is invalid (would divide by zero).
		let mut props = BytesMut::new();
		write_varint(&mut props, PROP_TIMESCALE);
		write_varint(&mut props, 0);
		write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE);
		write_varint(&mut props, 10);

		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		frame.extend_from_slice(b"x");

		assert!(matches!(decode(frame.freeze()), Err(Error::MalformedProperties)));
	}

	#[test]
	fn decode_overflowing_properties_length_errors() {
		let mut frame = BytesMut::new();
		write_varint(&mut frame, 100); // claims 100 bytes of properties
		frame.extend_from_slice(&[0x10]); // only 1 byte follows

		assert!(matches!(decode(frame.freeze()), Err(Error::MalformedProperties)));
	}

	#[test]
	fn decode_accepts_draft03_timestamp() {
		// A draft-03 peer wrote the Timestamp at 0x06 instead of 0x10.
		let mut props = BytesMut::new();
		write_varint(&mut props, PROP_TIMESTAMP_DRAFT03);
		write_varint(&mut props, 4242);

		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		frame.extend_from_slice(b"payload");

		let decoded = decode(frame.freeze()).unwrap();
		assert_eq!(decoded.timestamp, 4242);
		assert_eq!(decoded.payload, Bytes::from_static(b"payload"));
	}

	#[test]
	fn encode_uses_draft04_timestamp() {
		// The encoder emits 0x10, never the draft-03 id: the compat is decode-only.
		let encoded = encode(&frame(7, None, b"x")).unwrap();
		let props_len = encoded[0] as usize;
		assert_eq!(encoded[1..=props_len][0], PROP_TIMESTAMP as u8);
	}
}
