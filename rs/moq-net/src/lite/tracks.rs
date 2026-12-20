use std::borrow::Cow;

use crate::{
	Path,
	broadcast::Kind,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
};

use super::{DatagramsInfo, Message, TrackInfo, Version, message::MAX_MESSAGE_SIZE, message::decode_size};

const TRACKS_ADD: u64 = 0x0;
const TRACKS_REMOVE: u64 = 0x1;
const TRACKS_FINISH: u64 = 0x2;
// The same event the announce stream marks its initial set with.
const SYNCED: u64 = 0x4;
const TRACKS_INCOMPLETE: u64 = 0x5;

const KIND_TRACK: u64 = 0x0;
const KIND_DATAGRAMS: u64 = 0x1;

/// Sent by the subscriber on a Tracks Stream (0x8) to list one broadcast's tracks.
///
/// Lite07+ only.
#[derive(Clone, Debug)]
pub struct Tracks {
	pub broadcast: Path,
	/// The identity the subscriber expects; see [`crate::origin::RouteInfo::identity`].
	pub identity: Option<crate::Identity>,
	/// The forwarding node whose claim the request follows, or `None` for whichever the
	/// publisher selects. Lite07+ only.
	pub node: Option<crate::route::NodeName>,
}

impl<'a> Message<'a> for Tracks {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::TrackInfo);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_tracks() {
			return Err(DecodeError::Version);
		}
		let broadcast = Path::decode(r, version)?;
		let identity = super::identity::decode_pin(r, version)?;
		let node = super::identity::decode_node(r, version)?;
		Ok(Self {
			broadcast,
			identity,
			node,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_tracks() {
			return Err(EncodeError::Version);
		}
		self.broadcast.encode(w, version)?;
		super::identity::encode_pin(w, version, self.identity.as_ref())?;
		super::identity::encode_node(w, version, self.node)
	}
}

/// A listed track's info on a Tracks Stream, whose variant is its kind: what the request
/// for that kind of track would answer.
#[derive(Clone, Debug)]
pub enum Listed {
	/// A track of groups, with the TRACK_INFO a Track Stream would answer.
	Track(TrackInfo),
	/// A datagram track, with the DATAGRAMS_INFO a Datagrams Stream would answer.
	Datagrams(DatagramsInfo),
}

impl Listed {
	/// The kind of track this info is for.
	pub fn kind(&self) -> Kind {
		match self {
			Self::Track(_) => Kind::Track,
			Self::Datagrams(_) => Kind::Datagrams,
		}
	}
}

fn encode_kind(w: &mut Encoder<'_>, kind: Kind) -> Result<(), EncodeError> {
	w.varint(match kind {
		Kind::Track => KIND_TRACK,
		Kind::Datagrams => KIND_DATAGRAMS,
	})
}

fn decode_kind(r: &mut Decoder<'_>) -> Result<Kind, DecodeError> {
	match r.varint()? {
		KIND_TRACK => Ok(Kind::Track),
		KIND_DATAGRAMS => Ok(Kind::Datagrams),
		_ => Err(DecodeError::InvalidValue),
	}
}

/// One event the publisher sends on a Tracks Stream, each a type, then a size-prefixed body.
/// A name is listed at most once per kind.
///
/// Lite07+ only.
#[derive(Clone, Debug)]
pub enum TracksEvent<'a> {
	/// TRACKS_ADD: a listed track, with its kind and info.
	Added { name: Cow<'a, str>, info: Listed },
	/// TRACKS_REMOVE: a track named by an earlier TRACKS_ADD is no longer listed, unfinished.
	Removed { kind: Kind, name: Cow<'a, str> },
	/// TRACKS_FINISH: a track named by an earlier TRACKS_ADD is no longer listed because it
	/// finished.
	Finished { kind: Kind, name: Cow<'a, str> },
	/// SYNCED: every track this hop listed once its listing was complete, and still lists, was
	/// sent; a relay's listing completes on its moq-lite upstream's SYNCED, while one over a
	/// moq-transport upstream completes at once with the tracks this hop already knows.
	Synced,
	/// TRACKS_INCOMPLETE: keep the listed names until reconciliation.
	Incomplete,
}

impl Encode<Version> for TracksEvent<'_> {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.control = Some(crate::stats::Message::TrackInfo);
		if !version.has_tracks() {
			return Err(EncodeError::Version);
		}
		w.varint(match self {
			Self::Added { .. } => TRACKS_ADD,
			Self::Removed { .. } => TRACKS_REMOVE,
			Self::Finished { .. } => TRACKS_FINISH,
			Self::Synced => SYNCED,
			Self::Incomplete => TRACKS_INCOMPLETE,
		})?;
		let prefix = w.prefix_varint();
		match self {
			Self::Added { name, info } => {
				encode_kind(w, info.kind())?;
				w.string(name)?;
				match info {
					Listed::Track(info) => info.encode(w, version)?,
					Listed::Datagrams(info) => info.encode(w, version)?,
				}
			}
			Self::Removed { kind, name } | Self::Finished { kind, name } => {
				encode_kind(w, *kind)?;
				w.string(name)?;
			}
			Self::Synced | Self::Incomplete => {}
		}
		if w.since(&prefix) > MAX_MESSAGE_SIZE {
			w.discard(prefix);
			return Err(EncodeError::TooLarge);
		}
		w.fill(prefix)
	}
}

impl<'a> Decode<'a, Version> for TracksEvent<'a> {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		r.control = Some(crate::stats::Message::TrackInfo);
		if !version.has_tracks() {
			return Err(DecodeError::Version);
		}
		let typ = r.varint()?;
		let size = decode_size(r, MAX_MESSAGE_SIZE)?;
		let mut body = r.sub(size)?;
		// The body is complete, so running short inside it is malformed, not a wait for more.
		let msg = (|| {
			Ok(match typ {
				TRACKS_ADD => {
					let kind = decode_kind(&mut body)?;
					let name = Cow::Borrowed(body.str()?);
					let info = match kind {
						Kind::Track => Listed::Track(TrackInfo::decode(&mut body, version)?),
						Kind::Datagrams => Listed::Datagrams(DatagramsInfo::decode(&mut body, version)?),
					};
					Self::Added { name, info }
				}
				TRACKS_REMOVE => Self::Removed {
					kind: decode_kind(&mut body)?,
					name: Cow::Borrowed(body.str()?),
				},
				TRACKS_FINISH => Self::Finished {
					kind: decode_kind(&mut body)?,
					name: Cow::Borrowed(body.str()?),
				},
				SYNCED => Self::Synced,
				TRACKS_INCOMPLETE => Self::Incomplete,
				_ => return Err(DecodeError::InvalidValue),
			})
		})()
		.map_err(DecodeError::complete)?;
		match body.is_empty() {
			true => Ok(msg),
			false => Err(DecodeError::Long),
		}
	}
}

#[cfg(test)]
mod test;
