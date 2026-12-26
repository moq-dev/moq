//! SUBSCRIBE_PATH and DATAGRAMS_PATH: over a link, the relays a track comes through.

use kixel_net::route::MAX_HOPS;

use super::{Message, Version};
use crate::{
	NodeId,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
	model::via::Relays,
};

/// The relays a track comes through, the sender last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayPath(pub Relays);

impl<'a> Message<'a> for RelayPath {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.is_link() {
			return Err(DecodeError::Version);
		}
		let count = match usize::try_from(r.varint()?) {
			Ok(count @ 1..=MAX_HOPS) => count,
			Ok(0) => return Err(DecodeError::InvalidValue),
			_ => return Err(DecodeError::TooMany),
		};
		let mut relays = Vec::with_capacity(count);
		for _ in 0..count {
			let relay = NodeId::new(r.varint()?).ok_or(DecodeError::InvalidValue)?;
			if relays.contains(&relay) {
				return Err(DecodeError::Duplicate);
			}
			relays.push(relay);
		}
		Ok(Self(relays.into()))
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.is_link() {
			return Err(EncodeError::Version);
		}
		w.varint(self.0.len() as u64)?;
		for relay in self.0.iter() {
			w.varint(relay.get())?;
		}
		Ok(())
	}
}

/// What a Datagrams Stream answers over a link: a path may come before and after its one
/// DATAGRAMS_INFO.
#[derive(Clone, Debug)]
pub enum DatagramsResponse {
	Info(super::DatagramsInfo),
	Path(RelayPath),
}

impl Encode<Version> for DatagramsResponse {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			// Off a link, DATAGRAMS_INFO is the only answer, so it has no type.
			Self::Info(info) if !version.is_link() => info.encode(w, version),
			Self::Info(info) => {
				w.varint(0)?;
				info.encode(w, version)
			}
			Self::Path(path) => {
				w.varint(1)?;
				path.encode(w, version)
			}
		}
	}
}

impl<'a> Decode<'a, Version> for DatagramsResponse {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.is_link() {
			return super::DatagramsInfo::decode(r, version).map(Self::Info);
		}
		match r.varint()? {
			0 => super::DatagramsInfo::decode(r, version).map(Self::Info),
			1 => RelayPath::decode(r, version).map(Self::Path),
			typ => Err(DecodeError::InvalidMessage(typ)),
		}
	}
}

#[cfg(test)]
mod tests;
