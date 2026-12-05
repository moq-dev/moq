//! Low Overhead Container.
//!
//! The IETF draft replacement for hang's Legacy format. Each moq frame
//! holds a small property block (timestamp, optional per-frame
//! timescale) followed by the codec bitstream. Defaults to microsecond
//! timestamps. See [draft-ietf-moq-loc-04](https://www.ietf.org/archive/id/draft-ietf-moq-loc-04.html).
//!
//! [`Wire`] is the container a track reads and writes; [`encode`] and [`decode`] handle one
//! [`Frame`] on its own.
//!
//! # Wire format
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

use moq_net::{Timescale, Timestamp};

use crate::container::{self, Container, Kind};

mod frame;

pub use frame::{Error, Frame, decode, encode};

/// LOC's catalog convention: timestamps are in microseconds when no per-frame
/// 0x08 timescale property is present.
const DEFAULT_TIMESCALE: Timescale = Timescale::MICRO;

/// LOC wire format configured for the track's media role.
pub struct Wire(
	/// The kind of content carried by the track.
	pub Kind,
);

impl Wire {
	/// The bytes preceding a frame's payload: its property block.
	pub(crate) fn prefix(&self, timestamp: Timestamp) -> crate::Result<bytes::Bytes> {
		let timestamp = timestamp.convert(DEFAULT_TIMESCALE).map_err(hang::Error::from)?;
		Ok(encode(&Frame::new(timestamp.value(), bytes::Bytes::new()))?)
	}
}

impl Container for Wire {
	type Error = crate::Error;

	fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[container::Frame]) -> Result<(), Self::Error> {
		for frame in frames {
			// LOC's wire format omits per-frame timescale by convention; the catalog
			// default is microseconds, so convert at the boundary.
			let timestamp = frame.timestamp.convert(DEFAULT_TIMESCALE).map_err(hang::Error::from)?;
			let data = encode(&Frame::new(timestamp.value(), frame.payload.clone()))?;

			// The property carries the presentation time, and the transport the newest so far
			// (converted to the track's timescale), which never decreases within a group.
			let transport = match group.latest() {
				Some(latest) if frame.timestamp < latest => latest,
				_ => frame.timestamp,
			};
			group.write_frame(transport, data)?;
		}
		Ok(())
	}

	fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<container::Frame>, Self::Error> {
		// On a data track an object with no bytes is its discontinuity marker, not a frame.
		// Elsewhere it is malformed, so it fails to decode below.
		if self.0 == Kind::Data && frame.payload.is_empty() {
			return Ok(Vec::new());
		}

		let loc = decode(frame.payload)?;
		let scale = loc.timescale.unwrap_or(DEFAULT_TIMESCALE);
		let timestamp = Timestamp::new(loc.timestamp, scale).map_err(hang::Error::from)?;

		Ok(vec![container::Frame {
			timestamp,
			decode: None,
			payload: loc.payload,
			// LOC doesn't carry the keyframe bit on the wire; the
			// wrapping Consumer fills it in from group position.
			keyframe: false,
			// LOC carries no per-frame duration.
			duration: None,
		}])
	}

	fn kind(&self) -> Kind {
		self.0
	}

	fn end(&self, frame: &container::Frame) -> Option<moq_net::Timestamp> {
		(self.0 != Kind::Data && frame.payload.is_empty()).then_some(frame.timestamp)
	}

	fn finish_group(
		&self,
		group: &mut crate::container::Writer<'_>,
		end: Option<moq_net::Timestamp>,
	) -> Result<(), Self::Error> {
		if self.0 == Kind::Video
			&& let Some(timestamp) = end
		{
			self.write(
				group,
				&[container::Frame {
					timestamp,
					decode: None,
					payload: bytes::Bytes::new(),
					keyframe: false,
					duration: None,
				}],
			)?;
		}
		Ok(())
	}
}
