//! moq-lite datagrams: QUIC datagram bodies, and lite-07's request for a datagram track.
//!
//! Lite-05/06 carry `subscribe (i) | sequence (i) | timestamp (i) | payload (b)`; lite-07
//! prefixes `type (i) = 0x0 | subscribe (i) | timestamp (i) | payload (b)`, its only datagram
//! type, and has no sequence.
//! The payload runs to the datagram boundary, so unlike a [`super::Message`] there is no
//! inner length prefix.
//!
//! On lite-05/06 a body is a single-frame group on a SUBSCRIBE subscription, its sequence
//! the group's. On lite-07 it is a datagram of a datagram track, subscribed through a
//! Datagrams Stream ([`Datagrams`]), keyed by its timestamp alone. The model counterpart is
//! [`crate::datagram::Datagram`].

use std::borrow::Cow;

use bytes::Bytes;

use crate::{
	Path, Timescale,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
};

use super::{Message, Version};

/// The type lite-07's only datagram begins with, which a Kixel link reads as its context.
const DATAGRAM: u64 = 0x0;

/// A decoded QUIC datagram body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
	/// Subscribe ID this datagram is delivered on.
	pub subscribe: u64,
	/// The datagram's group on lite-05/06, which carry one. Lite-07 has none: `None` on
	/// decode, and ignored on encode.
	pub sequence: Option<u64>,
	/// The datagram's key in the track's wire timescale. A scale-less track's is the bare
	/// value its producer gave (see [`Version::wire_timescale`]).
	pub timestamp: u64,
	/// The payload, delimited by the datagram boundary.
	pub payload: Bytes,
}

impl Encode<Version> for Datagram {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.encode_header(w, version)?;
		// Payload runs to the datagram boundary: written raw, no length prefix.
		w.slice(&self.payload);
		Ok(())
	}
}

impl Datagram {
	/// Exactly three varints on both layouts.
	pub(super) fn encode_header(
		&self,
		w: &mut Encoder<'_, impl bytes::BufMut>,
		version: Version,
	) -> Result<(), EncodeError> {
		if !version.has_datagrams() {
			return Err(EncodeError::Version);
		}

		if version.has_datagram_tracks() {
			w.varint(version.stream_type(DATAGRAM))?;
		}
		w.varint(self.subscribe)?;
		if !version.has_datagram_tracks() {
			w.varint(self.sequence.ok_or(EncodeError::Version)?)?;
		}
		w.varint(self.timestamp)?;
		Ok(())
	}

	/// The largest encoded datagram body a lite hop carries.
	pub(super) const MAX_SIZE: usize = 1200;

	/// Decode a datagram without copying its payload.
	///
	/// An unknown lite-07 type is an error, so the caller discards it.
	pub(crate) fn decode(buf: Bytes, version: Version) -> Result<Self, DecodeError> {
		if !version.has_datagrams() {
			return Err(DecodeError::Version);
		}

		let mut r = Decoder::new(&buf, version.into());
		if version.has_datagram_tracks() && version.read_stream_type(r.varint()?) != Some(DATAGRAM) {
			return Err(DecodeError::InvalidValue);
		}
		let subscribe = r.varint()?;
		let sequence = match version.has_datagram_tracks() {
			true => None,
			false => Some(r.varint()?),
		};
		let timestamp = r.varint()?;

		// Everything remaining is the payload (the datagram boundary delimits it).
		let payload = buf.slice(buf.len() - r.remaining()..);

		Ok(Self {
			subscribe,
			sequence,
			timestamp,
			payload,
		})
	}
}

/// Sent by the subscriber on a Datagrams Stream (0x9) to subscribe to a datagram track,
/// live from now.
///
/// Lite07+ only.
#[derive(Clone, Debug)]
pub struct Datagrams<'a> {
	/// The Subscribe ID its datagrams carry, from the same space as SUBSCRIBE's.
	pub id: u64,
	pub broadcast: Path,
	/// The identity the subscriber expects; see [`crate::origin::Route::identity`].
	pub identity: Option<crate::Identity>,
	/// The forwarding node whose claim the request follows, or `None` for whichever the
	/// publisher selects. Lite07+ only.
	pub node: Option<crate::route::NodeName>,
	pub track: Cow<'a, str>,
	/// The subscriber's priority.
	pub priority: i8,
}

impl Datagrams<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Datagrams<'static> {
		Datagrams {
			id: self.id,
			broadcast: self.broadcast,
			identity: self.identity,
			node: self.node,
			track: Cow::Owned(self.track.into_owned()),
			priority: self.priority,
		}
	}
}

impl<'a> Message<'a> for Datagrams<'a> {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_datagram_tracks() {
			return Err(DecodeError::Version);
		}
		let id = r.varint()?;
		let broadcast = Path::decode(r, version)?;
		let identity = super::identity::decode_pin(r, version)?;
		let node = super::identity::decode_node(r, version)?;
		let track = Cow::Borrowed(r.str()?);
		let priority = super::priority::from_wire(r.u8()?);
		Ok(Self {
			id,
			broadcast,
			identity,
			node,
			track,
			priority,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_datagram_tracks() {
			return Err(EncodeError::Version);
		}
		w.varint(self.id)?;
		self.broadcast.encode(w, version)?;
		super::identity::encode_pin(w, version, self.identity.as_ref())?;
		super::identity::encode_node(w, version, self.node)?;
		w.string(&self.track)?;
		w.u8(super::priority::to_wire(self.priority));
		Ok(())
	}
}

/// Sent by the subscriber on a Datagrams Stream to change its priority.
///
/// Lite07+ only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatagramsUpdate {
	pub priority: i8,
}

impl<'a> Message<'a> for DatagramsUpdate {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_datagram_tracks() {
			return Err(DecodeError::Version);
		}
		let priority = super::priority::from_wire(r.u8()?);
		Ok(Self { priority })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_datagram_tracks() {
			return Err(EncodeError::Version);
		}
		w.u8(super::priority::to_wire(self.priority));
		Ok(())
	}
}

/// The publisher's answer on a Datagrams Stream: the datagram track's properties, which a
/// subscriber needs to read its datagrams.
///
/// Lite07+ only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatagramsInfo {
	/// The publisher's tie-break priority for this track.
	pub priority: i8,
	/// Units per second of each datagram's timestamp, or `None` when datagrams carry none.
	pub timescale: Option<Timescale>,
}

impl From<crate::datagram::Info> for DatagramsInfo {
	fn from(info: crate::datagram::Info) -> Self {
		Self {
			priority: info.priority,
			timescale: info.timescale,
		}
	}
}

impl From<DatagramsInfo> for crate::datagram::Info {
	fn from(info: DatagramsInfo) -> Self {
		Self::default()
			.with_priority(info.priority)
			.with_timescale(info.timescale)
	}
}

impl<'a> Message<'a> for DatagramsInfo {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::TrackInfo);

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_datagram_tracks() {
			return Err(DecodeError::Version);
		}
		let priority = super::priority::from_wire(r.u8()?);
		let timescale = match r.varint()? {
			0 => None,
			scale => Some(Timescale::new(scale).map_err(|_| DecodeError::InvalidValue)?),
		};
		Ok(Self { priority, timescale })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_datagram_tracks() {
			return Err(EncodeError::Version);
		}
		w.u8(super::priority::to_wire(self.priority));
		w.varint(self.timescale.map_or(0, u64::from))?;
		Ok(())
	}
}

#[cfg(test)]
mod test;
