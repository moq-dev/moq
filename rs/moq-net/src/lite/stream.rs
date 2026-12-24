use crate::coding::*;

use super::Version;

use num_enum::{IntoPrimitive, TryFromPrimitive};

#[derive(Debug, PartialEq, Clone, Copy, IntoPrimitive, TryFromPrimitive)]
#[repr(u64)]
pub enum ControlType {
	Session = 0,
	Announce = 1,
	Subscribe = 2,
	/// Lite-05/06 only, served but never sent.
	Fetch = 3,
	Probe = 4,
	Goaway = 5,
	Track = 6,
	Auth = 7,
	Tracks = 8,
	Datagrams = 9,
}

impl ControlType {
	/// The stream a peer opened with the type `wire`, if this version has one.
	pub fn read(wire: u64, version: Version) -> Option<Self> {
		version.read_stream_type(wire)?.try_into().ok()
	}
}

impl<'a> Decode<'a, Version> for ControlType {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		Self::read(r.varint()?, version).ok_or(DecodeError::InvalidValue)
	}
}

impl Encode<Version> for ControlType {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.varint(version.stream_type((*self).into()))?;
		Ok(())
	}
}

#[derive(Debug, PartialEq, Clone, Copy, IntoPrimitive, TryFromPrimitive)]
#[repr(u64)]
pub enum DataType {
	/// A group of frames (the only data stream on every version).
	Group = 0,
	/// The lite-05+ SETUP stream: one SETUP message, then FIN.
	Setup = 1,
	/// The lite-07+ Announce Stream: everything an endpoint says about routing.
	Announce = 3,
}

impl DataType {
	/// The stream a peer opened with the type `wire`, if this version has one.
	pub fn read(wire: u64, version: Version) -> Option<Self> {
		version.read_stream_type(wire)?.try_into().ok()
	}
}

impl<'a> Decode<'a, Version> for DataType {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		Self::read(r.varint()?, version).ok_or(DecodeError::InvalidValue)
	}
}

impl Encode<Version> for DataType {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.varint(version.stream_type((*self).into()))?;
		Ok(())
	}
}
