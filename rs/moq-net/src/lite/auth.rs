use std::time::Duration;

use bytes::Bytes;

use crate::Prefixes;
use crate::coding::*;

use super::{Message, Version};

/// The first message on an Auth Stream: the token the opener presents. Lite07+.
///
/// An empty token means the credential the connection already presented (the
/// URL, a client certificate), or nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct Auth {
	pub token: Bytes,
}

impl std::fmt::Debug for Auth {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Auth").field("token_len", &self.token.len()).finish()
	}
}

impl<'a> Message<'a> for Auth {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Auth);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_auth() {
			return Err(DecodeError::Version);
		}
		Ok(Self {
			token: Bytes::copy_from_slice(r.bytes()?),
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_auth() {
			return Err(EncodeError::Version);
		}
		w.bytes(&self.token)
	}
}

/// The grant a token earns, as the acceptor writes it on the Auth Stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthOk {
	/// What the opener may publish to the acceptor.
	pub publish: Prefixes,
	/// What the opener may subscribe to from the acceptor.
	pub subscribe: Prefixes,
	/// How long until the grant lapses, or `None` for never.
	pub expires: Option<Duration>,
}

/// Largest millisecond count every implementation carries losslessly.
const MAX_EXPIRES_MS: u64 = (1 << 53) - 1;

impl<'a> Message<'a> for AuthOk {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Auth);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_auth() {
			return Err(DecodeError::Version);
		}
		let publish = Prefixes::decode(r, version)?;
		let subscribe = Prefixes::decode(r, version)?;
		let expires = match r.varint()? {
			0 => None,
			ms if ms <= MAX_EXPIRES_MS => Some(Duration::from_millis(ms)),
			_ => return Err(DecodeError::InvalidValue),
		};
		Ok(Self {
			publish,
			subscribe,
			expires,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_auth() {
			return Err(EncodeError::Version);
		}
		self.publish.encode(w, version)?;
		self.subscribe.encode(w, version)?;
		// 0 means never, so a grant that has already lapsed rounds up to the
		// smallest value that still reads as an expiry.
		let expires = match self.expires {
			None => 0,
			Some(expires) => (expires.as_nanos().div_ceil(1_000_000).min(MAX_EXPIRES_MS as u128) as u64).max(1),
		};
		w.varint(expires)
	}
}

/// The acceptor refusing a token (as its first reply) or revoking it (after an
/// AUTH_OK). The acceptor closes the stream afterward.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
	/// A code from the session error registry.
	pub code: u32,
	pub reason: String,
}

impl AuthError {
	/// Whether the code says the acceptor failed to decide (INTERNAL_ERROR, TOO_MANY_REQUESTS,
	/// or CONTROL_MESSAGE_TIMEOUT), so the presenter presents the token again after a backoff.
	/// Any other code is the acceptor's verdict.
	pub(crate) fn undecided(&self) -> bool {
		use crate::SessionError;
		[
			SessionError::Internal,
			SessionError::TooManyRequests,
			SessionError::Timeout,
		]
		.iter()
		.any(|undecided| undecided.to_code() == self.code)
	}
}

/// Longest AUTH_ERROR reason, in bytes. Matches the GOAWAY URI cap: generous for a
/// human-readable reason, and rejected from the length prefix alone.
const MAX_REASON: usize = 8192;

impl<'a> Message<'a> for AuthError {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Auth);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_auth() {
			return Err(DecodeError::Version);
		}
		let code = u32::try_from(r.varint()?).map_err(|_| DecodeError::InvalidValue)?;
		let len = r.varint()?;
		if len > MAX_REASON as u64 {
			return Err(DecodeError::InvalidValue);
		}
		let reason = String::from_utf8(r.slice(len as usize)?.to_vec())?;
		Ok(Self { code, reason })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_auth() {
			return Err(EncodeError::Version);
		}
		if self.reason.len() > MAX_REASON {
			return Err(EncodeError::TooLarge);
		}
		w.varint(self.code.into())?;
		w.string(&self.reason)
	}
}

/// A message the acceptor writes on the Auth Stream, prefixed with its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthReply {
	Ok(AuthOk),
	Error(AuthError),
}

const AUTH_OK: u64 = 0;
const AUTH_ERROR: u64 = 1;

/// Write a `type` varint followed by the size-prefixed message body.
fn encode_typed<'m, M: Message<'m>>(
	w: &mut Encoder<'_>,
	typ: u64,
	msg: &M,
	version: Version,
) -> Result<(), EncodeError> {
	w.varint(typ)?;
	msg.encode(w, version)
}

impl Encode<Version> for AuthReply {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			Self::Ok(ok) => encode_typed(w, AUTH_OK, ok, version),
			Self::Error(err) => encode_typed(w, AUTH_ERROR, err, version),
		}
	}
}

impl<'a> Decode<'a, Version> for AuthReply {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match r.varint()? {
			AUTH_OK => Ok(Self::Ok(AuthOk::decode(r, version)?)),
			AUTH_ERROR => Ok(Self::Error(AuthError::decode(r, version)?)),
			typ => Err(DecodeError::InvalidMessage(typ)),
		}
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
