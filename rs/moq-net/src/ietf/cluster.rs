//! The MoQ Cluster extension (draft-lcurley-moq-cluster).
//!
//! moq-transport carries no routing information, so a mesh of relays gossiping
//! namespaces loops forever and has no basis for choosing between two peers
//! advertising the same namespace. This extension adds it:
//!
//! - each endpoint declares its own [`Hop`](crate::Hop) (Hop ID) via the
//!   HOP_ID Setup Option, which is also what negotiates the extension;
//! - each endpoint prices what subscribing from it costs via the RELAY_COST Setup
//!   Option, so the two directions are priced independently;
//! - every advertisement carries the HOP_PATH it traversed and the accumulated
//!   ROUTE_COST of that path, as Key-Value-Pair message parameters.
//!
//! The semantics are the same ones moq-lite carries natively (see
//! [`crate::origin::RouteInfo`]); this module is only the moq-transport binding.

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};
use crate::{Hop, Hops};

use super::{Param, Version};

/// HOP_ID Setup Option: the sender's own Hop ID, and the signal that it speaks this
/// extension. Even, so the value is a bare varint.
pub const HOP_ID: u64 = 0x40B54;

/// RELAY_COST Setup Option: what subscribing from the sender costs. Even, so the value
/// is a bare varint. Directional, so each endpoint declares its own.
pub const RELAY_COST: u64 = 0x40B56;

/// HOP_PATH message parameter: the ordered Hop IDs an advertisement traversed.
/// Odd, so the value is a length-prefixed byte string of varints.
pub const HOP_PATH: u64 = 0x40B57;

/// ROUTE_COST message parameter: the accumulated cost of the advertised path.
/// Even, so the value is a bare varint.
pub const ROUTE_COST: u64 = 0x40B58;

/// The cost of pulling across a direction nobody priced.
///
/// One, so an unpriced mesh accumulates a route cost equal to the hop count and
/// ranks routes by shortest path. Zero is meaningful and distinct from absent: it
/// makes that direction free, which is how a deployment describes two relays in the
/// same datacenter.
pub const DEFAULT_COST: u64 = 1;

/// The ordered list of Hop IDs an advertisement has traversed, from the original
/// publisher to the relay immediately upstream of the receiver.
///
/// The HOP_PATH parameter value: bare varints filling the parameter length, with no
/// count of their own. That is the only thing separating this from the moq-lite hop
/// chain, which counts its entries; the list itself is the same
/// [`Hops`](crate::Hops).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HopPath(Hops);

impl HopPath {
	/// Wrap a hop chain.
	///
	/// [`Hops`] already refuses a repeated non-zero entry, so the only wire rule
	/// left to check is that the list is non-empty; [`Self::validate`] does that on
	/// decode, where an empty parameter can arrive.
	pub fn new(hops: Hops) -> Self {
		Self(hops)
	}

	/// Borrow the hop chain.
	pub fn hops(&self) -> &Hops {
		&self.0
	}

	/// Reject a path that cannot have come from a conforming sender.
	///
	/// Only the empty list is left to catch: the other rule, that a non-zero Hop ID may
	/// not appear twice, is enforced by [`Hops`] wherever a chain is built, so it
	/// holds on the outbound path too rather than only where one was parsed.
	fn validate(&self) -> Result<(), DecodeError> {
		match self.0.is_empty() {
			true => Err(DecodeError::InvalidValue),
			false => Ok(()),
		}
	}
}

impl Param for HopPath {
	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		// The entries fill the value, so they are written with no count and framed by
		// the parameter's own length prefix.
		let mut buf = Vec::new();
		let mut inner = Encoder::new(&mut buf, w.form());
		for hop in &self.0 {
			hop.encode(&mut inner, version)?;
		}
		w.bytes(&buf)
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		let mut buf = Decoder::new(r.bytes()?, r.form());

		let mut hops = Hops::new();
		while !buf.is_empty() {
			// A short read here means the entries did not exactly fill the length.
			hops.push(Hop::decode(&mut buf, version)?)?;
		}

		let path = Self(hops);
		path.validate()?;
		Ok(path)
	}
}

/// The cluster parameters carried on one advertisement.
///
/// Present on every PUBLISH_NAMESPACE and NAMESPACE of a session that negotiated the
/// extension, and on none of a session that did not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Advert {
	/// HOP_PATH: the path this advertisement traversed, publisher first.
	pub hops: HopPath,

	/// ROUTE_COST: the marginal cost of subscribing via this advertisement. Absent on
	/// the wire means 0, so an endpoint that prices nothing sends nothing.
	pub cost: u64,
}

impl Advert {
	/// Build the advertisement to send for a route, appending our own Hop ID.
	///
	/// A relay's own ID is always the last entry, so a receiver reconstructs the full
	/// path without the sender restating it.
	///
	/// Fails for a chain this cannot be legally appended to: one already at
	/// [`MAX_HOPS`](crate::InvalidHop::TooMany), which a real path never reaches and a
	/// loop does, or one that already names us. Either is a loop, and the caller's job
	/// is to advertise a different route rather than send this one: a receiver must
	/// close the session over a repeated Hop ID, so a malformed chain we build costs
	/// someone else their session rather than degrading our own routing.
	pub fn forward(hops: &Hops, cost: u64, self_hop: Hop) -> Result<Self, crate::InvalidHop> {
		let mut hops = hops.clone();
		hops.push(self_hop)?;
		Ok(Self {
			hops: HopPath::new(hops),
			cost,
		})
	}

	/// Whether this advertisement looped back through `self_hop`.
	///
	/// A receiver discards such an advertisement: forwarding it would extend the loop,
	/// and subscribing through it would route the receiver back to itself. Hop ID 0
	/// identifies nothing, so a receiver that withheld its own identity detects nothing.
	pub fn loops(&self, self_hop: Hop) -> bool {
		self_hop != Hop::UNKNOWN && self.hops.hops().contains(&self_hop)
	}

	/// The route this advertisement describes, after charging the link it arrived on.
	///
	/// The addition saturates rather than wraps, so an absurd upstream value ranks last
	/// instead of overflowing to best.
	///
	/// Add the arriving link price to the peer's static route cost.
	pub fn route(&self, link_cost: u64) -> crate::origin::RouteInfo {
		let advertised = crate::origin::Cost::new(self.cost);
		// The prefix travels separately: it is stamped where the advertisement
		// attaches (the namespace).
		crate::origin::RouteInfo::new()
			.with_hops(self.hops.hops().clone())
			.with_cost(advertised.charged(link_cost))
	}
}

/// What the peer declared in its SETUP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Peer {
	/// What the peer put in HOP_ID, or `None` when it did not negotiate the
	/// extension. Read [`Self::identity`] for the identity; this field answers whether
	/// the extension is on, which is a different question when the peer declared 0.
	pub hop: Option<Hop>,

	/// What the peer said subscribing from it costs, or `None` when it priced nothing
	/// (meaning [`DEFAULT_COST`]). Directional: this prices what we pull from the peer,
	/// while our own declaration prices the other way, and the two need not match.
	pub cost: Option<u64>,
}

impl Peer {
	/// Whether the peer negotiated the extension, which is what decides the NAMESPACE
	/// encoding. True even for a peer that declared the reserved 0.
	pub fn negotiated(&self) -> bool {
		self.hop.is_some()
	}

	/// The identity the peer declared, or `None` when it declared none.
	///
	/// Declaring the reserved 0 turns the extension on while withholding an identity,
	/// which reads here exactly like declaring nothing at all. The receiver may assign
	/// one as local selection state (`Route.via`); it is never written into HOP_PATH.
	pub fn identity(&self) -> Option<Hop> {
		self.hop.filter(|hop| *hop != Hop::UNKNOWN)
	}
}

/// What pulling content across this link costs, added to the route cost of every
/// advertisement received over it.
///
/// RELAY_COST is directional: each endpoint declares what subscribing from *it* costs,
/// so the peer's declaration is what prices this direction. `local` overrides it, since
/// what we charge our own routing is local policy and a peer should not be able to
/// reprice our mesh unilaterally. Falls back to [`DEFAULT_COST`] when neither priced it.
pub fn link_cost(local: Option<u64>, peer: &Peer) -> u64 {
	local.or(peer.cost).unwrap_or(DEFAULT_COST)
}

/// Read the cluster Setup Options out of a decoded SETUP parameter block.
pub fn peer_from_setup(params: &super::Parameters) -> Result<Peer, DecodeError> {
	// 0 is legal here: the peer speaks the extension but withholds its identity.
	let hop = params.get_varint(super::ParameterVarInt::HopId).map(Hop::from_wire);

	Ok(Peer {
		hop,
		cost: params.get_varint(super::ParameterVarInt::RelayCost),
	})
}

/// Write our cluster Setup Options into a SETUP parameter block.
///
/// `cost` is the price we put on this link, which either side may declare.
pub fn peer_into_setup(params: &mut super::Parameters, self_hop: Hop, cost: Option<u64>) {
	params.set_varint(super::ParameterVarInt::HopId, self_hop.id());

	if let Some(cost) = cost {
		params.set_varint(super::ParameterVarInt::RelayCost, cost);
	}
}

#[cfg(test)]
mod tests;
