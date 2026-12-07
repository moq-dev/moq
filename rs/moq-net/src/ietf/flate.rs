//! Negotiation for DEFLATE-compressed tracks (draft-lcurley-moq-flate).

use crate::coding::DecodeError;

use super::{ParameterVarInt, Parameters, Version};

/// FLATE Setup Option, whose value 1 offers the group-scoped DEFLATE format.
pub(super) const OPTION: u64 = 0x40B6A;
/// DEFLATE track codec, in the MOQ Properties registry.
pub(super) const COMPRESSION: u64 = 0x40B6C;
/// Inflated Size object property, in the MOQ Properties registry.
pub(super) const INFLATED: u64 = 0x40B6E;

pub(crate) fn into_setup(parameters: &mut Parameters) {
	parameters.set_varint(ParameterVarInt::Flate, 1);
}

pub(crate) fn from_setup(parameters: &Parameters) -> Result<bool, DecodeError> {
	match parameters.get_varint(ParameterVarInt::Flate) {
		None => Ok(false),
		Some(1) => Ok(true),
		Some(_) => Err(DecodeError::InvalidValue),
	}
}

/// A sealed declaration cannot accompany the plain fallback for an incompatible peer.
pub(crate) fn egress(info: &crate::track::Info, compression: bool) -> Result<(), crate::Error> {
	if !compression
		&& info
			.properties
			.as_ref()
			.is_some_and(|p| p.sealed().any(|id| id == COMPRESSION))
	{
		return Err(crate::Error::Stream(crate::StreamError::NotSupported));
	}
	Ok(())
}

/// A sealed object size cannot describe a plain fallback on another protocol either.
pub(crate) fn egress_object(
	properties: &crate::model::object::Properties,
	source: Option<Version>,
	compression: bool,
) -> Result<(), crate::Error> {
	let Some(block) = properties.block.as_ref().filter(|b| !compression && b.immutable) else {
		return Ok(());
	};
	super::object::compression(block.bytes.to_vec(), source.ok_or(crate::Error::MalformedTrack)?, None)?;
	Ok(())
}

#[cfg(test)]
mod tests;
