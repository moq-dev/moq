use bytes::Bytes;

use super::{DecodeError, Decoder, EncodeError, Encoder, Message};
use crate::{Path, Prefix, Prefixes};

const OK: u64 = 0x0;
const ERROR: u64 = 0x1;

/// The most bytes an AUTH_ERROR's reason holds.
pub(crate) const MAX_REASON: usize = 8192;

/// The longest an AUTH_OK says its grant lasts, which every language's integers hold.
const MAX_EXPIRES: u64 = (1 << 53) - 1;

/// AUTH: the credential an Auth Stream presents, or none for the one SETUP carried.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Auth {
	pub credential: Option<Bytes>,
}

impl std::fmt::Debug for Auth {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Auth")
			.field("credential_len", &self.credential.as_ref().map(Bytes::len))
			.finish()
	}
}

impl Message for Auth {
	const TYPED: bool = false;

	fn decode(_: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let credential = body.bytes(body.remaining())?;
		Ok(Self {
			credential: (!credential.is_empty()).then(|| Bytes::copy_from_slice(credential)),
		})
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		if let Some(credential) = &self.credential {
			body.bytes(credential);
		}
		Ok(0)
	}
}

/// What an Auth Stream's acceptor answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AuthReply {
	/// AUTH_OK: the grant the credential earns now, replacing any before it.
	Ok {
		publish: Prefixes,
		subscribe: Prefixes,
		dial: Prefixes,
		accept: Prefixes,
		push: Prefixes,
		listen: Prefixes,
		/// Milliseconds until it lapses.
		expires: Option<u64>,
	},
	/// AUTH_ERROR: the credential earns nothing, or no longer does.
	Error { code: u32, reason: String },
}

fn encode_prefixes(body: &mut Encoder, prefixes: &Prefixes) -> Result<(), EncodeError> {
	body.varint(prefixes.len() as u64);
	for prefix in prefixes {
		// A `Prefix` may be longer than any path it could match.
		if prefix.as_str().len() > Path::MAX_BYTES {
			return Err(EncodeError);
		}
		body.blob(prefix.as_str().as_bytes());
	}
	Ok(())
}

fn decode_prefixes(body: &mut Decoder<'_>) -> Result<Prefixes, DecodeError> {
	let count = body.count(1)?;
	(0..count)
		.map(|_| {
			let prefix = body.string(Path::MAX_BYTES)?;
			Prefix::try_from(prefix).map_err(|_| DecodeError::Invalid("an invalid grant prefix"))
		})
		.collect()
}

impl Message for AuthReply {
	const TYPED: bool = true;

	fn decode(typ: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let reply = match typ {
			OK => {
				let [publish, subscribe, dial, accept, push, listen] = [
					decode_prefixes(&mut body)?,
					decode_prefixes(&mut body)?,
					decode_prefixes(&mut body)?,
					decode_prefixes(&mut body)?,
					decode_prefixes(&mut body)?,
					decode_prefixes(&mut body)?,
				];
				let expires = match body.varint()? {
					0 => None,
					expires if expires <= MAX_EXPIRES => Some(expires),
					_ => return Err(DecodeError::Invalid("an Expires past 2^53-1")),
				};
				Self::Ok {
					publish,
					subscribe,
					dial,
					accept,
					push,
					listen,
					expires,
				}
			}
			ERROR => Self::Error {
				code: u32::try_from(body.varint()?).map_err(|_| DecodeError::Invalid("a code past 32 bits"))?,
				reason: body.string(MAX_REASON)?.to_string(),
			},
			_ => return Err(DecodeError::Invalid("an unknown message on an Auth Stream")),
		};
		body.finish()?;
		Ok(reply)
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		match self {
			Self::Ok {
				publish,
				subscribe,
				dial,
				accept,
				push,
				listen,
				expires,
			} => {
				for prefixes in [publish, subscribe, dial, accept, push, listen] {
					encode_prefixes(body, prefixes)?;
				}
				// One lapsing within the millisecond still lapses.
				body.varint(expires.map_or(0, |expires| expires.clamp(1, MAX_EXPIRES)));
				Ok(OK)
			}
			Self::Error { code, reason } => {
				if reason.len() > MAX_REASON {
					return Err(EncodeError);
				}
				body.varint(u64::from(*code));
				body.blob(reason.as_bytes());
				Ok(ERROR)
			}
		}
	}
}
