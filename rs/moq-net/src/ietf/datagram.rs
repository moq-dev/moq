//! OBJECT_DATAGRAM: one Object carried in a QUIC datagram (draft-22 section 11.2.1).
//!
//! Public [`crate::datagram::Datagram`] writers emit Object ID 0; private relay metadata preserves
//! other IDs, properties, and status. The Type is a set of flags.

use bytes::Bytes;

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

use super::Version;

/// The bits of an OBJECT_DATAGRAM Type.
mod flag {
	pub const PROPERTIES: u64 = 0x01;
	pub const END_OF_GROUP: u64 = 0x02;
	pub const ZERO_OBJECT_ID: u64 = 0x04;
	pub const DEFAULT_PRIORITY: u64 = 0x08;
	pub const STATUS: u64 = 0x20;
	/// Every defined bit. Anything else, including the reserved 0x10, is invalid.
	pub const ALL: u64 = PROPERTIES | END_OF_GROUP | ZERO_OBJECT_ID | DEFAULT_PRIORITY | STATUS;
}

/// What follows an OBJECT_DATAGRAM's header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatagramBody {
	/// The Object Payload, delimited by the datagram boundary.
	Payload(Bytes),
	/// The Object Status of an Object without a payload.
	Status(u64),
}

/// A decoded OBJECT_DATAGRAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDatagram {
	pub track_alias: u64,
	pub group_id: u64,
	/// The Object ID, or `None` when the ZERO_OBJECT_ID bit omits it (Object 0).
	pub object_id: Option<u64>,
	/// The Publisher Priority, or `None` to inherit the subscription's.
	pub publisher_priority: Option<u8>,
	/// No Object past this one exists in the group.
	pub end_of_group: bool,
	/// The Object Properties block without its length prefix, which carries the Timestamp.
	pub properties: Option<Vec<u8>>,
	pub body: DatagramBody,
}

impl ObjectDatagram {
	/// Whether `kind` is a defined Type. A status cannot also end the group.
	fn valid(kind: u64) -> bool {
		kind & !flag::ALL == 0 && !(kind & flag::STATUS != 0 && kind & flag::END_OF_GROUP != 0)
	}

	/// The Type bits this datagram's fields set.
	fn kind(&self) -> u64 {
		let mut kind = 0;
		if self.properties.is_some() {
			kind |= flag::PROPERTIES;
		}
		if self.end_of_group {
			kind |= flag::END_OF_GROUP;
		}
		if self.object_id.is_none() {
			kind |= flag::ZERO_OBJECT_ID;
		}
		if self.publisher_priority.is_none() {
			kind |= flag::DEFAULT_PRIORITY;
		}
		if matches!(self.body, DatagramBody::Status(_)) {
			kind |= flag::STATUS;
		}
		kind
	}

	/// The one-byte type, up to three varints and one priority byte, before any properties.
	pub(super) fn encode_header(&self, w: &mut Encoder<'_, impl bytes::BufMut>) -> Result<(), EncodeError> {
		let kind = self.kind();
		if !Self::valid(kind) {
			return Err(EncodeError::InvalidState);
		}

		w.varint(kind)?;
		w.varint(self.track_alias)?;
		w.varint(self.group_id)?;
		if let Some(object_id) = self.object_id {
			w.varint(object_id)?;
		}
		if let Some(priority) = self.publisher_priority {
			w.u8(priority);
		}
		Ok(())
	}
}

impl Encode<Version> for ObjectDatagram {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		self.encode_header(w)?;
		if let Some(properties) = &self.properties {
			// A present but empty block is a protocol violation for the peer.
			if properties.is_empty() {
				return Err(EncodeError::InvalidState);
			}
			w.bytes(properties)?;
		}

		match &self.body {
			DatagramBody::Status(status) => {
				// Only a Normal Object may carry properties.
				if self.properties.is_some() && *status != 0 {
					return Err(EncodeError::InvalidState);
				}
				w.varint(*status)?
			}
			DatagramBody::Payload(payload) => {
				// Runs to the datagram boundary: written raw, no length prefix.
				w.slice(payload);
			}
		}
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for ObjectDatagram {
	fn decode(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let kind = r.varint()?;
		if !Self::valid(kind) {
			return Err(DecodeError::InvalidValue);
		}

		let track_alias = r.varint()?;
		let group_id = r.varint()?;
		let object_id = match kind & flag::ZERO_OBJECT_ID != 0 {
			true => None,
			false => Some(r.varint()?),
		};
		let publisher_priority = match kind & flag::DEFAULT_PRIORITY != 0 {
			true => None,
			false => Some(r.u8()?),
		};
		let properties = match kind & flag::PROPERTIES != 0 {
			true => {
				let properties = r.bytes()?.to_vec();
				if properties.is_empty() {
					return Err(DecodeError::InvalidValue);
				}
				Some(properties)
			}
			false => None,
		};

		let body = match kind & flag::STATUS != 0 {
			true => {
				let status = r.varint()?;
				if properties.is_some() && status != 0 {
					return Err(DecodeError::InvalidValue);
				}
				if !r.is_empty() {
					return Err(DecodeError::TrailingBytes);
				}
				DatagramBody::Status(status)
			}
			false => DatagramBody::Payload(Bytes::copy_from_slice(r.rest())),
		};

		Ok(Self {
			track_alias,
			group_id,
			object_id,
			publisher_priority,
			end_of_group: kind & flag::END_OF_GROUP != 0,
			properties,
			body,
		})
	}
}

#[cfg(test)]
mod tests;
