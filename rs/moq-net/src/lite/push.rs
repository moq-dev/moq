//! The messages of a link's push service: PUBLISH, its answers, what its publisher says of the
//! groups it sent, and the header of the Group Streams it carries, whose frames are a Kixel link's
//! own.

use std::time::Duration;

use kixel_net::stream::{InvalidMetadata, Metadata};

use super::{Message, Version, identity, priority, subscribe};
use crate::{
	Identity, Path, Timescale,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
	link::push::{RefuseCode, Tune},
	route::NodeName,
	track,
};

/// The type of a Publish Stream.
pub(crate) const PUBLISH: u64 = 0x32;

/// The type of a Publish Group Stream, whose header is a [`super::Group`] naming the Publish ID.
pub(crate) const GROUP: u64 = 0x30;

/// Offers one track to whichever listener its path leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Publish {
	pub path: Path,
	pub track: String,
	/// Who publishes, and which of their runs this is.
	pub identity: Identity,
	pub epoch: u64,
	/// The claim it follows, and the forwarding node that claim is announced by.
	pub listener: Option<Identity>,
	pub node: Option<NodeName>,
	pub priority: i8,
	pub max_age: Option<Duration>,
	pub timescale: Option<Timescale>,
	/// Names the track on this hop's Publish Group Streams.
	pub id: u64,
	/// `None` from an end that says nothing of who publishes. Entries that break a rule spoil this
	/// push alone, so they decode rather than fail the link.
	pub metadata: Result<Option<Metadata>, InvalidMetadata>,
}

impl Publish {
	/// The track's properties, as a hop holds them.
	pub fn info(&self) -> track::Info {
		track::Info::default()
			.with_priority(self.priority)
			.with_max_age(self.max_age)
			.with_timescale(self.timescale)
	}
}

/// A duration that may be absent, in milliseconds plus one.
fn encode_age(w: &mut Encoder<'_>, age: Option<Duration>) -> Result<(), EncodeError> {
	w.varint(match age {
		None => 0,
		Some(age) => track::live_millis(age)
			.checked_add(1)
			.ok_or(EncodeError::BoundsExceeded)?,
	})
}

fn decode_age(r: &mut Decoder<'_>) -> Result<Option<Duration>, DecodeError> {
	Ok(r.varint()?.checked_sub(1).map(Duration::from_millis))
}

impl<'a> Message<'a> for Publish {
	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		let metadata = self.metadata.as_ref().map_err(|_| EncodeError::InvalidState)?;
		self.path.encode(w, version)?;
		w.string(&self.track)?;
		identity::encode_route(w, version, Some(&self.identity), self.epoch)?;
		identity::encode_pin(w, version, self.listener.as_ref())?;
		identity::encode_node(w, version, self.node)?;
		w.u8(priority::to_wire(self.priority));
		encode_age(w, self.max_age)?;
		w.varint(self.timescale.map_or(0, u64::from))?;
		w.varint(self.id)?;
		w.slice(&Metadata::to_wire(metadata.as_ref()));
		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let path = Path::decode(r, version)?;
		let track = r.str()?.to_owned();
		let (identity, epoch) = identity::decode_forwarded(r)?;
		let listener = identity::decode_pin(r, version)?;
		let node = identity::decode_node(r, version)?;
		let priority = priority::from_wire(r.u8()?);
		let max_age = decode_age(r)?;
		let timescale = match r.varint()? {
			0 => None,
			scale => Some(Timescale::new(scale).map_err(|_| DecodeError::InvalidValue)?),
		};
		let id = r.varint()?;
		Ok(Self {
			path,
			track,
			identity,
			epoch,
			listener,
			node,
			priority,
			max_age,
			timescale,
			id,
			// The rest of the message, so entries that break off early end nothing else.
			metadata: Metadata::from_wire(r.rest()),
		})
	}
}

/// PUBLISH_UPDATE, and what PUBLISH_OK carries.
impl<'a> Message<'a> for Tune {
	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.u8(priority::to_wire(self.priority));
		subscribe::encode_order(w, version, self.order)?;
		encode_age(w, self.max_delay)
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		Ok(Self {
			priority: priority::from_wire(r.u8()?),
			order: subscribe::decode_order(r, version)?,
			max_delay: decode_age(r)?,
		})
	}
}

/// PUBLISH_REFUSE.
#[derive(Clone, Copy, Debug)]
struct Refuse(RefuseCode);

impl<'a> Message<'a> for Refuse {
	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.0.0.into())
	}

	fn decode_msg(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let code = u32::try_from(r.varint()?).map_err(|_| DecodeError::InvalidValue)?;
		Ok(Self(RefuseCode(code)))
	}
}

/// The first message a PUBLISH is answered with. Only a [`Tune`] may follow, and only an `Ok`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	Ok(Tune),
	Refuse(RefuseCode),
}

impl Encode<Version> for Answer {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			Self::Ok(tune) => {
				w.varint(0)?;
				tune.encode(w, version)
			}
			Self::Refuse(code) => {
				w.varint(1)?;
				Refuse(*code).encode(w, version)
			}
		}
	}
}

impl<'a> Decode<'a, Version> for Answer {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match r.varint()? {
			0 => Tune::decode(r, version).map(Self::Ok),
			1 => Refuse::decode(r, version).map(|refuse| Self::Refuse(refuse.0)),
			typ => Err(DecodeError::InvalidMessage(typ)),
		}
	}
}

/// The one number PUBLISH_END and PUBLISH_DROP each carry.
#[derive(Clone, Copy, Debug)]
struct Number(u64);

impl<'a> Message<'a> for Number {
	fn encode_msg(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.0)
	}

	fn decode_msg(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		r.varint().map(Self)
	}
}

/// What a publisher says of the groups it sent, after its PUBLISH was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
	/// PUBLISH_END: it is done, and opened so many Publish Group Streams. Only the FIN follows.
	End(u64),
	/// PUBLISH_DROP: the stream of the group that starts here ended, perhaps before the peer could
	/// read which group it carried.
	Drop(u64),
}

impl Encode<Version> for Report {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		let (typ, number) = match *self {
			Self::End(count) => (0, count),
			Self::Drop(start) => (1, start),
		};
		w.varint(typ)?;
		Number(number).encode(w, version)
	}
}

impl<'a> Decode<'a, Version> for Report {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let end = match r.varint()? {
			0 => true,
			1 => false,
			typ => return Err(DecodeError::InvalidMessage(typ)),
		};
		let Number(number) = Number::decode(r, version)?;
		Ok(match end {
			true => Self::End(number),
			false => Self::Drop(number),
		})
	}
}

#[cfg(test)]
mod test;
