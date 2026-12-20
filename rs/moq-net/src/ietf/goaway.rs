//! The moq-transport GOAWAY message.

use std::borrow::Cow;

use crate::coding::*;

use super::{Message, RequestId};

use super::Version;

/// GoAway message (0x10)
#[derive(Clone)]
pub struct GoAway<'a> {
	pub new_session_uri: Cow<'a, str>,
	/// Timeout in milliseconds before closing the session.
	pub timeout: u64,
	/// Draft-18 only: the smallest of the receiver's Request IDs the sender has not
	/// processed. Decoded when present; no caller checks it.
	pub request_id: Option<RequestId>,
}

impl std::fmt::Debug for GoAway<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The new session URI carries whatever credentials the peer needs to dial it.
		f.debug_struct("GoAway")
			.field("new_session_uri_len", &self.new_session_uri.len())
			.field("timeout", &self.timeout)
			.field("request_id", &self.request_id)
			.finish()
	}
}

impl<'a> Message<'a> for GoAway<'a> {
	const ID: u64 = 0x10;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.string(&self.new_session_uri)?;
		w.varint(self.timeout)?;
		// Draft-18 (#1559) added the Request ID; draft-22 removed it again (#1623).
		if version == Version::Draft18
			&& let Some(request_id) = self.request_id
		{
			request_id.encode(w, version)?;
		}
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let new_session_uri = Cow::Borrowed(r.str()?);
		// All drafts cap the New Session URI at 8,192 bytes; a longer one is a
		// protocol violation.
		if new_session_uri.len() > 8192 {
			return Err(DecodeError::InvalidValue);
		}
		let (timeout, request_id) = match version {
			// The draft puts the Request ID only on the control stream; whichever stream
			// carries it, it is decoded when present and otherwise ignored.
			Version::Draft18 => {
				let timeout = r.varint()?;
				let request_id = match r.is_empty() {
					true => None,
					false => Some(RequestId::decode(r, version)?),
				};
				(timeout, request_id)
			}
			_ => (r.varint()?, None),
		};
		Ok(Self {
			new_session_uri,
			timeout,
			request_id,
		})
	}
}

#[cfg(test)]
mod tests;
