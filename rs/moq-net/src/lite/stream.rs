use crate::coding::*;

use super::Version;

#[derive(Debug, PartialEq, Clone, Copy)]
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

impl TryFrom<u64> for ControlType {
	type Error = DecodeError;

	fn try_from(value: u64) -> Result<Self, Self::Error> {
		Ok(match value {
			0 => Self::Session,
			1 => Self::Announce,
			2 => Self::Subscribe,
			3 => Self::Fetch,
			4 => Self::Probe,
			5 => Self::Goaway,
			6 => Self::Track,
			7 => Self::Auth,
			8 => Self::Tracks,
			9 => Self::Datagrams,
			_ => return Err(DecodeError::InvalidValue),
		})
	}
}

impl From<ControlType> for u64 {
	fn from(kind: ControlType) -> Self {
		kind as u64
	}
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

#[derive(Debug, PartialEq, Clone, Copy)]
#[repr(u64)]
pub enum DataType {
	/// A group of frames (the only data stream on every version).
	Group = 0,
	/// The lite-05+ SETUP stream: one SETUP message, then FIN.
	Setup = 1,
	/// The lite-07+ Announce Stream: everything an endpoint says about routing.
	Announce = 3,
}

impl TryFrom<u64> for DataType {
	type Error = DecodeError;

	fn try_from(value: u64) -> Result<Self, Self::Error> {
		Ok(match value {
			0 => Self::Group,
			1 => Self::Setup,
			3 => Self::Announce,
			_ => return Err(DecodeError::InvalidValue),
		})
	}
}

impl From<DataType> for u64 {
	fn from(kind: DataType) -> Self {
		kind as u64
	}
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

#[cfg(test)]
mod tests;
