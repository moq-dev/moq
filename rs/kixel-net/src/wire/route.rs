use super::{
	DecodeError, Decoder, EncodeError, Encoder, Message,
	setup::{priority_from_wire, priority_to_wire},
};
use crate::{
	Identity, NodeId, Path, identity,
	link::Service,
	route::{
		self,
		node::{Attr, Claim},
		relay::{Hop, NodeName, Offer, Reach},
	},
};

const CLAIM_START: u64 = 0x0;
const CLAIM_END: u64 = 0x1;
const CLAIM_UPDATE: u64 = 0x2;
const CLAIM_FLOOR: u64 = 0x3;
const SYNCED: u64 = 0x4;
const CLAIM_REQUEST: u64 = 0x5;
const CLAIM_OK: u64 = 0x6;
const ROUTE: u64 = 0x7;
const ROUTE_END: u64 = 0x8;
const DEAD: u64 = 0x9;
const CLAIM_REACH: u64 = 0xa;

/// Route flag: a marked link is on the path.
const ROUTE_MARKED: u8 = 0x1;
/// Route and claim flag: the way crosses a session being drained.
const DRAINING: u8 = 0x2;
/// Claim flag: no route reaches it from the node that told it.
const UNAVAILABLE: u8 = 0x1;
/// Claim flag: a marked link lies on the way to it.
const CLAIM_MARKED: u8 = 0x4;

/// The most prefixes one end of a Route Stream asks for at once.
pub(crate) const MAX_PREFIXES: usize = 1024;

/// The most bytes they take as the adds of a CLAIM_REQUEST. An edit of a set within both
/// limits always fits one message, whatever it removes.
pub(crate) const MAX_PREFIX_BYTES: usize = 32_768;

/// The bytes `prefix` takes as an add of a CLAIM_REQUEST.
pub(crate) fn prefix_size(prefix: &Path) -> usize {
	super::varint_size(prefix.len() as u64) + prefix.len() + 1
}

/// What a Route Stream opens with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
	/// The service whose claims the stream carries.
	pub service: Service,
	/// The sender forwards, and both grants cover the whole tree: it would exchange routes.
	pub routing: bool,
}

impl Header {
	/// `None` for a service this build does not know.
	pub fn decode(body: &mut Decoder<'_>) -> Result<Option<Self>, DecodeError> {
		let service = body.varint()?;
		let routing = body.bool()?;
		Ok(Service::from_id(service).map(|service| Self { service, routing }))
	}

	pub fn encode(&self, out: &mut Encoder) {
		out.varint(self.service.id());
		out.u8(self.routing.into());
	}
}

/// A message on a Route Stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Route {
	/// A claim, which takes the next Claim ID.
	Start {
		path: Path,
		identity: Identity,
		claim: Claim,
	},
	/// The claim stands otherwise.
	Update { id: u64, claim: Claim },
	/// The claim is gone, unless `lost` because its publisher withdrew it.
	End { id: u64, lost: bool },
	/// The claims since the last floor are all of a route's, as of `revision`.
	Floor { route: u64, revision: route::Rev },
	/// Every claim within a requested prefix has been sent.
	Synced { prefix: u64 },
	/// Edit what the sender asks for: each add takes the next Prefix ID.
	Request { remove: Vec<u64>, add: Vec<(Path, bool)> },
	/// The receiver's edit takes effect here.
	Ok,
	/// A route to the node its path begins with, which takes the next Route ID if new.
	Offer(Offer),
	/// The route is gone, and every claim under it.
	OfferEnd { id: u64 },
	/// A session on routes the sender offered closed.
	Dead { hop: Hop, far: NodeName },
	/// Whether a request that the receiver sends for the claim has a way from the sender.
	Reach { id: u64, reach: Reach },
}

fn encode_node(body: &mut Encoder, node: NodeName) {
	body.varint(node.relay.get());
	body.u8(node.marked.into());
}

fn decode_id(body: &mut Decoder<'_>) -> Result<NodeId, DecodeError> {
	NodeId::new(body.varint()?).ok_or(DecodeError::Invalid("Node ID 0"))
}

fn decode_node(body: &mut Decoder<'_>) -> Result<NodeName, DecodeError> {
	Ok(NodeName {
		relay: decode_id(body)?,
		marked: body.bool()?,
	})
}

/// A forwarding node a request names, or none.
pub(super) fn encode_target(body: &mut Encoder, node: Option<NodeName>) {
	match node {
		Some(node) => encode_node(body, node),
		None => body.varint(0),
	}
}

pub(super) fn decode_target(body: &mut Decoder<'_>) -> Result<Option<NodeName>, DecodeError> {
	Ok(match body.varint()? {
		0 => None,
		id => Some(NodeName {
			relay: NodeId::new(id).ok_or(DecodeError::Invalid("an invalid Node ID"))?,
			marked: body.bool()?,
		}),
	})
}

/// A node that holds sessions, which a marked one never does.
fn decode_session_node(body: &mut Decoder<'_>) -> Result<NodeName, DecodeError> {
	match decode_node(body)? {
		node if node.marked => Err(DecodeError::Invalid("a marked node holds no session")),
		node => Ok(node),
	}
}

fn encode_reach(reach: Reach) -> u8 {
	match reach {
		Reach::Open => 0,
		Reach::Detour => 1,
		Reach::Shut => 2,
	}
}

fn decode_reach(body: &mut Decoder<'_>) -> Result<Reach, DecodeError> {
	Ok(match body.u8()? {
		0 => Reach::Open,
		1 => Reach::Detour,
		2 => Reach::Shut,
		_ => return Err(DecodeError::Invalid("an unknown reach")),
	})
}

fn encode_rtt(body: &mut Encoder, min_rtt: Option<u64>) {
	body.varint(min_rtt.map_or(0, |ms| ms.min(route::MAX_COST) + 1));
}

fn decode_rtt(body: &mut Decoder<'_>) -> Result<Option<u64>, DecodeError> {
	Ok(body.varint()?.checked_sub(1).map(|ms| ms.min(route::MAX_COST)))
}

fn encode_offer(body: &mut Encoder, offer: &Offer) -> Result<(), EncodeError> {
	if offer.path.is_empty() || offer.path.len() > route::MAX_HOPS {
		return Err(EncodeError);
	}
	body.varint(offer.path.len() as u64);
	for hop in offer.path.iter() {
		encode_node(body, hop.node);
		body.varint(hop.session);
	}
	let mut flags = 0;
	if offer.marked {
		flags |= ROUTE_MARKED;
	}
	if offer.draining {
		flags |= DRAINING;
	}
	body.u8(flags);
	body.u8(priority_to_wire(offer.priority));
	body.varint(offer.cost);
	encode_rtt(body, offer.min_rtt);
	Ok(())
}

fn decode_offer(body: &mut Decoder<'_>) -> Result<Offer, DecodeError> {
	let count = body.count(3)?;
	if count == 0 || count > route::MAX_HOPS {
		return Err(DecodeError::Invalid("a route of no hops, or more than 32"));
	}
	let path = (0..count)
		.map(|at| {
			let node = match at {
				0 => decode_node(body)?,
				_ => decode_session_node(body)?,
			};
			let session = body.varint()?;
			Ok(Hop { node, session })
		})
		.collect::<Result<_, DecodeError>>()?;
	let flags = body.u8()?;
	if flags & !(ROUTE_MARKED | DRAINING) != 0 {
		return Err(DecodeError::Invalid("an unknown route flag"));
	}
	let offer = Offer {
		path,
		draining: flags & DRAINING != 0,
		priority: priority_from_wire(body.u8()?),
		cost: body.varint()?,
		marked: flags & ROUTE_MARKED != 0,
		min_rtt: decode_rtt(body)?,
	};
	if count == 1 && (offer.cost != 0 || offer.min_rtt.is_some_and(|ms| ms != 0)) {
		return Err(DecodeError::Invalid("a nonzero cost or RTT on a self-route"));
	}
	Ok(offer)
}

fn encode_claim(body: &mut Encoder, claim: &Claim) -> Result<(), EncodeError> {
	if claim.chain.len() >= route::MAX_HOPS || claim.hops.is_some_and(|n| usize::from(n) > route::MAX_HOPS) {
		return Err(EncodeError);
	}
	body.varint(claim.item.epoch);
	body.varint(claim.cost);
	body.varint(claim.item.above);
	let mut flags = 0;
	if claim.unavailable {
		flags |= UNAVAILABLE;
	}
	if claim.draining {
		flags |= DRAINING;
	}
	if claim.marked {
		flags |= CLAIM_MARKED;
	}
	body.u8(flags);
	body.u8(priority_to_wire(claim.priority));
	body.varint(claim.chain.len() as u64);
	for relay in &claim.chain {
		body.varint(relay.get());
	}
	body.varint(claim.hops.map_or(0, |n| u64::from(n) + 1));
	encode_rtt(body, claim.min_rtt);
	Ok(())
}

fn decode_claim(body: &mut Decoder<'_>) -> Result<Claim, DecodeError> {
	let epoch = body.varint()?;
	// A cost saturates, so one past the ceiling reads as the ceiling.
	let cost = body.varint()?.min(route::MAX_COST);
	let above = body.varint()?;
	if above > Path::MAX_PARTS as u64 {
		return Err(DecodeError::Invalid("a claim above the root"));
	}
	let flags = body.u8()?;
	if flags & !(UNAVAILABLE | DRAINING | CLAIM_MARKED) != 0 {
		return Err(DecodeError::Invalid("an unknown claim flag"));
	}
	let priority = priority_from_wire(body.u8()?);
	let count = body.count(1)?;
	if count >= route::MAX_HOPS {
		return Err(DecodeError::Invalid("a chain of more than 31 relays"));
	}
	Ok(Claim {
		item: Attr::new(epoch).with_above(above),
		cost,
		priority,
		draining: flags & DRAINING != 0,
		unavailable: flags & UNAVAILABLE != 0,
		chain: (0..count).map(|_| decode_id(body)).collect::<Result<_, _>>()?,
		marked: flags & CLAIM_MARKED != 0,
		hops: match body.varint()?.checked_sub(1) {
			None => None,
			Some(n) if n <= route::MAX_HOPS as u64 => Some(n as u8),
			Some(_) => return Err(DecodeError::Invalid("a claim of more than 32 hops")),
		},
		min_rtt: decode_rtt(body)?,
	})
}

impl Message for Route {
	const TYPED: bool = true;

	fn decode(typ: u64, mut body: Decoder<'_>) -> Result<Self, DecodeError> {
		let msg = match typ {
			CLAIM_START => {
				let path = body.path()?;
				let text = body.string(identity::MAX_LEN)?;
				let minted = body.bool()?;
				let identity =
					Identity::decoded(text, minted).map_err(|_| DecodeError::Invalid("an invalid Identity"))?;
				let claim = decode_claim(&mut body)?;
				if claim.item.above > path.parts().count() as u64 {
					return Err(DecodeError::Invalid("a claim above the root"));
				}
				Self::Start { path, identity, claim }
			}
			CLAIM_UPDATE => Self::Update {
				id: body.varint()?,
				claim: decode_claim(&mut body)?,
			},
			CLAIM_END => Self::End {
				id: body.varint()?,
				lost: body.bool()?,
			},
			CLAIM_FLOOR => Self::Floor {
				route: body.varint()?,
				revision: body.varint()?,
			},
			SYNCED => Self::Synced { prefix: body.varint()? },
			CLAIM_REQUEST => {
				let removes = body.count(1)?;
				let remove = (0..removes).map(|_| body.varint()).collect::<Result<Vec<_>, _>>()?;
				let adds = body.count(2)?;
				let add = (0..adds)
					.map(|_| Ok((body.path()?, body.bool()?)))
					.collect::<Result<Vec<_>, DecodeError>>()?;
				Self::Request { remove, add }
			}
			CLAIM_OK => Self::Ok,
			ROUTE => Self::Offer(decode_offer(&mut body)?),
			ROUTE_END => Self::OfferEnd { id: body.varint()? },
			DEAD => Self::Dead {
				hop: Hop {
					node: decode_session_node(&mut body)?,
					session: body.varint()?,
				},
				far: decode_session_node(&mut body)?,
			},
			CLAIM_REACH => Self::Reach {
				id: body.varint()?,
				reach: decode_reach(&mut body)?,
			},
			_ => return Err(DecodeError::Invalid("an unknown message on a Route Stream")),
		};
		body.finish()?;
		Ok(msg)
	}

	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError> {
		Ok(match self {
			Self::Start { path, identity, claim } => {
				body.blob(path.as_str().as_bytes());
				body.blob(identity.as_str().as_bytes());
				body.u8(identity.is_minted().into());
				encode_claim(body, claim)?;
				CLAIM_START
			}
			Self::Update { id, claim } => {
				body.varint(*id);
				encode_claim(body, claim)?;
				CLAIM_UPDATE
			}
			Self::End { id, lost } => {
				body.varint(*id);
				body.u8((*lost).into());
				CLAIM_END
			}
			Self::Floor { route, revision } => {
				body.varint(*route);
				body.varint(*revision);
				CLAIM_FLOOR
			}
			Self::Synced { prefix } => {
				body.varint(*prefix);
				SYNCED
			}
			Self::Request { remove, add } => {
				body.varint(remove.len() as u64);
				remove.iter().for_each(|id| body.varint(*id));
				body.varint(add.len() as u64);
				for (prefix, hidden) in add {
					body.blob(prefix.as_str().as_bytes());
					body.u8((*hidden).into());
				}
				CLAIM_REQUEST
			}
			Self::Ok => CLAIM_OK,
			Self::Offer(offer) => {
				encode_offer(body, offer)?;
				ROUTE
			}
			Self::OfferEnd { id } => {
				body.varint(*id);
				ROUTE_END
			}
			Self::Dead { hop, far } => {
				encode_node(body, hop.node);
				body.varint(hop.session);
				encode_node(body, *far);
				DEAD
			}
			Self::Reach { id, reach } => {
				body.varint(*id);
				body.u8(encode_reach(*reach));
				CLAIM_REACH
			}
		})
	}
}
