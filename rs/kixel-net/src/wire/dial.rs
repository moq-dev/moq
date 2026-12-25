use super::{DecodeError, Decoder, EncodeError, Encoder, Message, route};
use crate::{
	Identity, Path, identity,
	route::NodeName,
	stream::{InvalidMetadata, Metadata, RefuseCode},
};

/// The most bytes that name the protocol spoken inside a tunnel.
pub(crate) const MAX_PROTOCOL: usize = 256;

const ACCEPT: u64 = 0x0;
const REFUSE: u64 = 0x1;

/// What a tunnel opens with: where it goes, and what the relays say of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Dial {
	pub path: Path,
	/// The claim to reach, among those covering the path.
	pub identity: Option<Identity>,
	/// The forwarding node whose claim it is.
	pub node: Option<NodeName>,
	pub protocol: String,
	/// `None` from an end that says nothing of who dials. Entries that break a rule spoil this
	/// tunnel alone, so they decode rather than fail the link.
	pub metadata: Result<Option<Metadata>, InvalidMetadata>,
}

impl Message for Dial {
	const TYPED: bool = false;

	fn decode(_: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let path = body.path()?;
		let text = body.string(identity::MAX_LEN)?;
		let identity = match (text.is_empty(), body.bool()?) {
			(true, false) => None,
			(_, minted) => {
				Some(Identity::decoded(text, minted).map_err(|_| DecodeError::Invalid("an invalid Identity"))?)
			}
		};
		Ok(Self {
			path,
			identity,
			node: route::decode_target(&mut body)?,
			protocol: body.string(MAX_PROTOCOL)?.to_owned(),
			// The rest of the message, so entries that break off early end nothing else.
			metadata: decode_metadata(body),
		})
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		let metadata = self.metadata.as_ref().map_err(|_| EncodeError)?;
		if self.protocol.len() > MAX_PROTOCOL {
			return Err(EncodeError);
		}
		body.blob(self.path.as_str().as_bytes());
		body.blob(self.identity.as_ref().map_or("", Identity::as_str).as_bytes());
		body.u8(self.identity.as_ref().is_some_and(Identity::is_minted).into());
		route::encode_target(body, self.node);
		body.blob(self.protocol.as_bytes());
		match metadata {
			None => body.varint(0),
			Some(metadata) => {
				let entries = metadata.iter();
				body.varint(entries.len() as u64 + 1);
				for (key, value) in entries {
					body.blob(key.as_bytes());
					body.blob(value.as_bytes());
				}
			}
		}
		Ok(0)
	}
}

fn decode_metadata(mut body: Decoder<'_>) -> Result<Option<Metadata>, InvalidMetadata> {
	const MALFORMED: InvalidMetadata = InvalidMetadata::malformed();
	let count = body.varint().map_err(|_| MALFORMED)?;
	let Some(count) = count.checked_sub(1) else {
		return body.finish().map(|()| None).map_err(|_| MALFORMED);
	};
	if count > Metadata::MAX_ENTRIES as u64 {
		return Err(MALFORMED);
	}
	let mut entries = Vec::new();
	for _ in 0..count {
		let key = body.string(Metadata::MAX_BYTES).map_err(|_| MALFORMED)?;
		let value = body.string(Metadata::MAX_BYTES).map_err(|_| MALFORMED)?;
		entries.push((key, value));
	}
	body.finish().map_err(|_| MALFORMED)?;
	Metadata::new(entries).map(Some)
}

/// What a datagram flow opens with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DialDatagram {
	/// What names the flow in its datagrams, over this link alone.
	pub flow: u64,
	/// The largest payload the sender delivers to its end of the flow.
	pub max: usize,
	pub dial: Dial,
}

/// The largest [`DialDatagram::max`]: no transport carries a payload past it.
pub(crate) const MAX_DATAGRAM: usize = 65_535;

fn decode_max(body: &mut Decoder<'_>) -> Result<usize, DecodeError> {
	match body.varint()? {
		max if max <= MAX_DATAGRAM as u64 => Ok(max as usize),
		_ => Err(DecodeError::Invalid("a datagram size past 65535 bytes")),
	}
}

impl Message for DialDatagram {
	const TYPED: bool = false;

	fn decode(typ: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		Ok(Self {
			flow: body.varint()?,
			max: decode_max(&mut body)?,
			dial: Dial::decode(typ, body)?,
		})
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		body.varint(self.flow);
		body.varint(self.max as u64);
		self.dial.encode(body)
	}
}

/// The answer to a [`DialDatagram`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DatagramVerdict {
	/// The largest payload the sender delivers to its end of the flow.
	Accept(usize),
	Refuse(RefuseCode),
}

impl Message for DatagramVerdict {
	const TYPED: bool = true;

	fn decode(typ: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		if typ != ACCEPT {
			return Ok(match Verdict::decode(typ, body)? {
				Verdict::Refuse(code) => Self::Refuse(code),
				Verdict::Accept => return Err(DecodeError::Invalid("an ACCEPT of another type")),
			});
		}
		let max = decode_max(&mut body)?;
		body.finish()?;
		Ok(Self::Accept(max))
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		match self {
			Self::Accept(max) => {
				body.varint(*max as u64);
				Ok(ACCEPT)
			}
			Self::Refuse(code) => Verdict::Refuse(*code).encode(body),
		}
	}
}

/// The answer to a [`Dial`], ahead of the first byte the other way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
	Accept,
	Refuse(RefuseCode),
}

impl Message for Verdict {
	const TYPED: bool = true;

	fn decode(typ: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let verdict = match typ {
			ACCEPT => Self::Accept,
			REFUSE => {
				let code = u32::try_from(body.varint()?).map_err(|_| DecodeError::Invalid("a code past 32 bits"))?;
				Self::Refuse(RefuseCode(code))
			}
			_ => return Err(DecodeError::Invalid("an unknown answer to a DIAL")),
		};
		body.finish()?;
		Ok(verdict)
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		Ok(match self {
			Self::Accept => ACCEPT,
			Self::Refuse(code) => {
				body.varint(code.0.into());
				REFUSE
			}
		})
	}
}
