//! The per-origin route layer, as one node's state machine.
//!
//! A forwarding node routes to other forwarding nodes by path vector, and each one
//! versions its own claims with a revision, so no stale copy revives a withdrawal a node
//! already knows ([`relay::Router`]). [`node::Node`] drives it for every routing session of
//! one origin.
//!
//! The router does no I/O: the caller feeds it what each neighbour sent and drains its
//! messages and reader [`Event`]s. Neighbour keys `N` and claim attributes `A` are opaque
//! to it.

pub mod node;
pub mod prefix;
pub mod reader;
pub mod relay;

#[cfg(test)]
mod tests;

use std::fmt;

use crate::Path;

pub use node::Node;
pub use prefix::{ancestors, below, below_except, heads, within, within_any, within_set};
pub use relay::{NodeName, Router};

/// Per-session routing metrics observer supplied to [`node::Stream::with_stats`], which reports
/// refused loops and route changes. A link reports the rest.
pub trait Stats: Send + Sync {
	/// Record a claim the peer is told at the absolute `path`, until the returned guard drops.
	fn announce(&self, path: &Path) -> Option<Box<dyn Send + Sync>> {
		let _ = path;
		None
	}

	/// Record each change in the number of routes and claims held across all services on the link.
	/// `held` never exceeds the link's claim limit.
	fn claims(&self, held: usize) {
		let _ = held;
	}

	/// Record a notice that a session between two relays closed, sent to the peer or `received`
	/// from it.
	fn withdrawal_dead(&self, received: bool) {
		let _ = received;
	}

	/// Record the session closing for its route layer.
	fn route_closed(&self, reason: Close) {
		let _ = reason;
	}

	/// Record `count` claims refused for naming a path this node cannot hold.
	fn refuse_path(&self, count: u64) {
		let _ = count;
	}

	/// Record `count` route offers refused due to loops.
	fn refuse_looped(&self, count: u64);

	/// Record `count` claims refused where the session may make none.
	fn refuse_scoped(&self, count: u64) {
		let _ = count;
	}

	/// Record `rewritten` broadcasts affected by a route change caused by this session.
	fn route_changed(&self, rewritten: u64);
}

/// A claim's attributes as the router carries them down a stream.
pub trait Item: Clone + Eq + fmt::Debug {
	/// The claim as a stream answering a prefix `by` segments below the claim's own shows
	/// it. A claim covering the prefix is presented at the prefix itself, which hides how
	/// much broader it is, so the claim keeps that distance: a claim exactly at a prefix
	/// outranks every broader one there. `lowered(0)` is the claim itself.
	fn lowered(&self, by: u64) -> Self;

	/// How many segments the claim's own prefix lacks of the path it is shown at, as
	/// [`Self::lowered`] counts them: 0 for a claim exactly there, which outranks every
	/// broader one whatever their epochs or routes.
	fn above(&self) -> u64;

	/// Which run of its Identity the publisher is on: among claims of one Identity at one
	/// path and distance, a higher epoch supersedes a lower one whatever either's route
	/// costs, or whether a route reaches it, as `model::origin` ranks them. 0 for
	/// attributes that carry none.
	fn epoch(&self) -> u64;
}

/// Opaque attributes that cover nothing broader than their own path.
#[cfg(any(test, feature = "_fuzz"))]
macro_rules! opaque {
	($($ty:ty),*) => {$(
		impl Item for $ty {
			fn lowered(&self, _: u64) -> Self {
				self.clone()
			}

			fn above(&self) -> u64 {
				0
			}

			fn epoch(&self) -> u64 {
				0
			}
		}
	)*};
}

#[cfg(any(test, feature = "_fuzz"))]
opaque!((), u8, u32, u64);

/// A tag no other session in this process holds, for [`node::Node::connect`]. The streams of one
/// session share it.
pub fn session_tag() -> u64 {
	static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
	NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A relay's routing identity.
pub type Id = crate::NodeId;

/// A route metric: the sum of configured link costs.
pub type Metric = u64;

/// The highest cost a claim carries: every sum saturates here.
pub const MAX_COST: Metric = (1 << 62) - 1;

/// A forwarding node's claim revision, advancing on every change to its own claims.
pub type Rev = u64;

/// A neighbor key.
pub trait Key: Copy + Ord + fmt::Debug {}

impl Key for usize {}

impl Key for u64 {}

/// The most nodes a route crosses, its origin included: the longest hop list a
/// message carries.
pub const MAX_HOPS: usize = 32;

/// How a node's reader sees one announced claim.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(test, derive(Hash))]
pub struct Shown<A> {
	/// Claim attributes reported by the announcer.
	pub item: A,
	/// Whether the node has a usable route to the claim's origin through a
	/// neighbor certifying it.
	pub available: bool,
	/// Whether the claim sits at the root of a region its view was presented at,
	/// where it stands for whichever claim covers that region.
	pub presented: bool,
}

/// A change a node's announcement reader sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
	/// A new claim became visible.
	Start,
	/// The claim's attributes changed.
	Update,
	/// The origin withdrew the claim, as far as this node knows.
	End,
	/// The node let go of the claim: no usable or recovering route certifies it.
	Offline,
	/// The node stopped watching the claim.
	Unwatched,
	/// A previously unavailable claim gained a usable route.
	Available,
	/// A previously available claim lost its usable routes.
	Unavailable,
}

/// A change the reader sees: `id` is the Identity the claim serves.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Event<A, K = Id> {
	/// Identity the claim serves.
	pub id: K,
	/// Path the claim covers.
	pub claim: Path,
	/// Kind of visibility or availability change.
	pub kind: Kind,
	/// Current claim attributes.
	pub item: A,
}

/// A refused input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
	/// Link cost was zero.
	#[error("zero-cost link")]
	ZeroCost,
	/// Neighbor key was not registered on the router.
	#[error("unknown neighbor")]
	UnknownNeighbor,
	/// An interest prefix overlapped another on the same neighbor.
	#[error("one interest prefix inside another")]
	Nested,
	/// An edit named an interest prefix not currently watched.
	#[error("no such interest prefix")]
	UnknownPrefix,
	/// A neighbor key was connected twice, or beside a stream that exchanges routes.
	#[error("a neighbor connected twice")]
	Duplicate,
	/// A routing neighbor asked for only part of the tree.
	#[error("a routing neighbor asked for part of the tree")]
	Partial,
	/// A claim arrived outside the watched prefixes or before the answer began.
	#[error("a claim outside what was asked, or anything before the answer began")]
	Unasked,
	/// Claims or news arrived for a node the neighbor never offered a route to.
	#[error("claims or news about no route the neighbor offered")]
	Unrouted,
	/// A route path or claim chain violated wire invariants.
	#[error("a route or chain the rule never builds")]
	Malformed,
	/// A message arrived that the neighbor's role cannot send.
	#[error("a message the neighbor's role never sends")]
	Role,
}

/// Why a session closed for its route layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Close {
	/// The peer stopped reading its route stream.
	Stalled,
	/// The peer sent what the rule never builds, or broke its route stream.
	Malformed,
	/// The peer sent what its role never sends.
	Role,
	/// The peer's stream fell out of step: a claim outside what was asked, or under a route it
	/// never offered.
	Unasked,
	/// Any other reason, such as the peer claiming past the session's cap.
	Other,
}

impl From<Error> for Close {
	// scan:allow(error-branch, wire): the reason each error closes a route session with
	fn from(err: Error) -> Self {
		match err {
			Error::Malformed | Error::Nested | Error::UnknownPrefix => Self::Malformed,
			Error::Role | Error::Partial => Self::Role,
			Error::Unasked | Error::Unrouted => Self::Unasked,
			Error::ZeroCost | Error::UnknownNeighbor | Error::Duplicate => Self::Other,
		}
	}
}
