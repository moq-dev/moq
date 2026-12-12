use std::borrow::Cow;

use crate::coding::*;

use super::{Message, Version};

/// Sent to gracefully shut down a session and optionally redirect to a new URI.
///
/// Lite04+ only.
#[derive(Clone)]
pub struct Goaway<'a> {
	pub uri: Cow<'a, str>,
}

impl std::fmt::Debug for Goaway<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The redirect carries whatever credentials the peer needs to dial it.
		f.debug_struct("Goaway").field("uri_len", &self.uri.len()).finish()
	}
}

impl<'a> Message<'a> for Goaway<'a> {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Goaway);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Lite01 | Version::Lite02 | Version::Lite03 => {
				return Err(DecodeError::Version);
			}
			_ => {}
		}

		// Cap the URI at 8,192 bytes, matching the IETF wire's New Session URI
		// cap. Rejected from the string's length prefix alone, before allocating
		// or validating the payload. (Buffering is bounded separately by the
		// outer message-size prefix that frames every lite control message.)
		if r.clone().varint()? > 8192 {
			return Err(DecodeError::InvalidValue);
		}
		Ok(Self {
			uri: Cow::Borrowed(r.str()?),
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			Version::Lite01 | Version::Lite02 | Version::Lite03 => {
				return Err(EncodeError::Version);
			}
			_ => {}
		}

		w.string(&self.uri)?;
		Ok(())
	}
}

#[cfg(test)]
mod tests;
