use std::borrow::Cow;

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

use super::active_count::ACTIVE_COUNT_PARAM;
use super::{Location, Message};

use super::Version;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

impl RequestId {
	/// Returns the previous request ID and advances by 2.
	///
	/// IDs increment by 2 so peers keep parity separation:
	/// clients use even IDs and servers use odd IDs.
	pub fn increment(&mut self) -> RequestId {
		let prev = self.0;
		self.0 += 2;
		RequestId(prev)
	}
}

impl std::fmt::Display for RequestId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl Encode<Version> for RequestId {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.0)?;
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for RequestId {
	fn decode(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let request_id = r.varint()?;
		Ok(Self(request_id))
	}
}

/// REQUEST_OK (0x07): the generic success response for any request, on its own stream.
#[derive(Clone, Debug)]
pub struct RequestOk {
	/// MoQ Active Count: how many NAMESPACE messages follow before the subscription is
	/// synced. Only on the answer to a SUBSCRIBE_NAMESPACE, when negotiated.
	pub active: Option<u64>,
	/// LARGEST_OBJECT: on the answer to a REQUEST_UPDATE that resumed forwarding, where the
	/// subscription now joins (draft-18 section 5.1). Absent before the track has objects.
	pub largest: Option<Location>,
}

impl<'a> Message<'a> for RequestOk {
	const ID: u64 = 0x07;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		encode_params!(w, version,
			0x09 => self.largest,
			ACTIVE_COUNT_PARAM => self.active,
		);
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		// A REQUEST_UPDATE_OK may refresh EXPIRES, which is ignored like SUBSCRIBE_OK's.
		// LARGEST_OBJECT is a MUST on a REQUEST_UPDATE_OK or TRACK_STATUS_OK once the track
		// has objects.
		decode_params!(r, version,
			0x08 => _expires: Option<u64>,
			0x09 => largest: Option<Location>,
			ACTIVE_COUNT_PARAM => active: Option<u64>,
		);
		Ok(Self { active, largest })
	}
}

/// REQUEST_ERROR (0x05): the generic error response for any request, on its own stream.
#[derive(Clone, Debug)]
pub struct RequestError<'a> {
	pub error_code: u64,
	pub reason_phrase: Cow<'a, str>,
	/// Retry interval in milliseconds.
	pub retry_interval: u64,
}

impl<'a> RequestError<'a> {
	/// The REQUEST_ERROR refusing a `kind` request with `err`.
	pub(crate) fn refuse(
		err: &crate::Error,
		kind: super::error::request::Kind,
		reason: impl Into<Cow<'a, str>>,
		version: Version,
	) -> Self {
		let error_code = super::error::request::to_code(err, kind, version);
		Self {
			error_code,
			reason_phrase: reason.into(),
			retry_interval: super::error::request::retry_interval(err, error_code),
		}
	}
}

impl RequestError<'_> {
	/// Whether Error Details follow the Reason Phrase (draft-23 section 9.4.2).
	fn has_details(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}

	/// Read past the Error Details: Key-Value-Pairs running to the end of the message.
	///
	/// We act on none of them (a REDIRECT is not followed), and unknown ones must be
	/// ignored, so each only has to be a well-formed pair: an even type is a varint, an odd
	/// one length-prefixed bytes. A type may repeat, and nothing is kept, so the framed
	/// message bounds the walk.
	fn skip_details(r: &mut Decoder<'_>) -> Result<(), DecodeError> {
		let mut kind = 0u64;
		while !r.is_empty() {
			// The first Delta Type counts from 0, so one sum covers every pair.
			kind = kind.checked_add(r.varint()?).ok_or(DecodeError::BoundsExceeded)?;
			match kind % 2 {
				0 => {
					r.varint()?;
				}
				_ => {
					r.bytes()?;
				}
			}
		}
		Ok(())
	}
}

impl<'a> Message<'a> for RequestError<'a> {
	const ID: u64 = 0x05;

	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.error_code)?;
		w.varint(self.retry_interval)?;
		w.string(&self.reason_phrase)?;
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let error_code = r.varint()?;
		let retry_interval = r.varint()?;
		let reason_phrase = Cow::Borrowed(r.str()?);
		if Self::has_details(version) {
			Self::skip_details(r)?;
		}
		Ok(Self {
			error_code,
			reason_phrase,
			retry_interval,
		})
	}
}

#[cfg(test)]
mod tests;
