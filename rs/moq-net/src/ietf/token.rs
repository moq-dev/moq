//! The `AUTHORIZATION TOKEN` Setup Option (draft-ietf-moq-transport-22 section 9.1.4) and
//! Message Parameter.
//!
//! The value is the Token structure of section 8.9: an Alias Type, then fields that
//! type selects. We advertise no `MAX_AUTH_TOKEN_CACHE_SIZE`, so its default of 0 means
//! no alias is ever registered and every token arrives by value.

use crate::coding::Stream;
use crate::driver::Transport;

use crate::{
	DecodeError, Error, SessionError,
	coding::{Decoder, EncodeError, Encoder},
	setup::Token,
};

use super::{Param, ParameterBytes, Parameters, Version, error::request};

/// Retire a registered alias.
const DELETE: u64 = 0x0;
/// Register an alias for this type and value, then use them.
const REGISTER: u64 = 0x1;
/// Use the type and value a registered alias names.
const USE_ALIAS: u64 = 0x2;
/// Use the type and value carried inline.
const USE_VALUE: u64 = 0x3;

/// The token the peer's SETUP presented, if any.
///
/// A second token is already refused as a duplicate option by [`Parameters`]: one
/// credential per connection.
pub fn from_setup(params: &Parameters, version: Version) -> Result<Option<Token>, Error> {
	params
		.get_bytes(ParameterBytes::AuthorizationToken)
		.map(|value| decode(value, version, true).map_err(Error::Session))
		.transpose()
}

/// Present `token` in our SETUP, by value.
pub fn into_setup(params: &mut Parameters, token: &Token, version: Version) -> Result<(), EncodeError> {
	params.set_bytes(ParameterBytes::AuthorizationToken, encode(token, version)?);
	Ok(())
}

/// An `AUTHORIZATION TOKEN` parameter on a request message, decoded by the SETUP option's
/// rules except that a registration overflows the cache instead of falling back to a value.
///
/// The parameter may repeat, so a request decodes it as a `Vec` and every identity is checked.
#[derive(Clone, PartialEq, Eq)]
pub struct RequestToken(pub Token);

// A request message is logged with `Debug`, so the credential shows only its type and length.
impl std::fmt::Debug for RequestToken {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "RequestToken(kind={}, <{} bytes>)", self.0.kind, self.0.value.len())
	}
}

impl Param for RequestToken {
	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.bytes(&encode(&self.0, version)?)
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		let value = r.bytes()?;
		Ok(Self(decode(value, version, false).map_err(DecodeError::Session)?))
	}
}

/// The one token a request carries, if any.
///
/// Section 8.9 lets a token repeat only with a different type or value, after resolving
/// aliases, of which we accept none, so a repeat is [`DecodeError::MalformedAuthToken`].
/// Distinct tokens are legal, but authorizing on one would silently ignore the rest, so more
/// than one is refused as [`DecodeError::MultipleAuthTokens`]. Checked once every parameter
/// decoded, so a token that closes the session wins over either.
pub fn single(tokens: Vec<RequestToken>) -> Result<Option<RequestToken>, DecodeError> {
	for (i, token) in tokens.iter().enumerate() {
		if tokens[..i].contains(token) {
			return Err(DecodeError::MalformedAuthToken);
		}
	}
	let mut tokens = tokens.into_iter();
	match (tokens.next(), tokens.next()) {
		(token, None) => Ok(token),
		_ => Err(DecodeError::MultipleAuthTokens),
	}
}

/// Whether a decode error refuses only the request whose tokens caused it, leaving the
/// session alone: a repeat (section 8.9), or more than one token.
// scan:allow(error-branch, wire): maps a refused token to its code and reason
pub(super) fn refuses_request(err: &DecodeError) -> bool {
	matches!(err, DecodeError::MalformedAuthToken | DecodeError::MultipleAuthTokens)
}

/// The reason phrase for a refusal [`refuses_request`] accepts.
// scan:allow(error-branch, wire): maps a refused token to its code and reason
pub(super) fn reason(err: &DecodeError) -> &'static str {
	match err {
		DecodeError::MultipleAuthTokens => "more than one AUTHORIZATION TOKEN",
		_ => "repeated AUTHORIZATION TOKEN",
	}
}

/// Refuse a request whose tokens decoded to `err`, one [`refuses_request`] accepts, ending
/// its stream.
///
/// Section 8.9 rejects the message rather than the session.
pub(super) fn rejection(
	mut stream: Stream<Transport, Version>,
	kind: request::Kind,
	err: DecodeError,
	version: Version,
) -> super::request_stream::Reject {
	let reason = reason(&err);
	let buffered = super::request_stream::buffer_error(&mut stream.writer, kind, &Error::Decode(err), reason, version);
	super::request_stream::Reject::buffered(stream, buffered)
}

/// Encode `token` by value.
fn encode(token: &Token, version: Version) -> Result<Vec<u8>, EncodeError> {
	let mut value = Vec::new();
	let mut w = Encoder::new(&mut value, version.into());
	w.varint(USE_VALUE)?;
	w.varint(token.kind)?;
	w.slice(&token.value);
	Ok(value)
}

/// Decode a Token structure, refusing what this endpoint cannot accept.
fn decode(buf: &[u8], version: Version, setup: bool) -> Result<Token, SessionError> {
	// Section 8.9: a structure that cannot be decoded closes with KEY_VALUE_FORMATTING_ERROR.
	let malformed = |_| crate::ietf::error::session::KEY_VALUE_FORMATTING;
	let mut r = Decoder::new(buf, version.into());

	// Every field an alias type names decodes before its meaning applies, so a truncated
	// structure is malformed whatever its type.
	match r.varint().map_err(malformed)? {
		USE_VALUE => {}
		REGISTER => {
			r.varint().map_err(malformed)?;
			// Section 8.9: a registration past the cache size of 0 closes the session. With no
			// cache, section 9.1.4 treats one in SETUP as a value and the alias is unused.
			if !setup {
				r.varint().map_err(malformed)?;
				return Err(crate::ietf::error::session::AUTH_TOKEN_CACHE_OVERFLOW);
			}
		}
		DELETE | USE_ALIAS => {
			r.varint().map_err(malformed)?;
			if !r.is_empty() {
				return Err(crate::ietf::error::session::KEY_VALUE_FORMATTING);
			}
			// Section 9.1.4: nothing can have been registered before SETUP.
			if setup {
				return Err(SessionError::ProtocolViolation);
			}
			// Section 9.1.3: a cache size of 0 prohibits aliases, so none was ever registered.
			// Section 8.9 rejects the message, but 0x17 is only a session code (section 12.2),
			// so the session closes; rs/moq-net/INTEROP.md records the deviation.
			return Err(crate::ietf::error::session::UNKNOWN_AUTH_TOKEN_ALIAS);
		}
		_ => return Err(crate::ietf::error::session::KEY_VALUE_FORMATTING),
	}

	let kind = r.varint().map_err(malformed)?;
	Ok(Token {
		kind,
		value: r.rest().to_vec(),
	})
}

#[cfg(test)]
mod tests;
