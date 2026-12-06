use std::fmt;
use std::num::NonZeroU64;

use rand::RngExt;

/// Names one node: an origin, or the peer at the other end of a session.
///
/// Every node id in the API has this type. An origin has one
/// ([`origin::Producer::node`](crate::origin::Producer::node)), a session assigns one to
/// its peer (`Session::peer_node`), a route reports the one of the session it entered
/// through ([`RouteInfo::peer_node`](crate::origin::RouteInfo::peer_node)), and a peer may
/// declare its own in the handshake. A node id is never 0, which the wire reserves for
/// "no identity".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU64);

impl NodeId {
	/// Returns the node id for `id`, or `None` for 0, which names no node.
	pub const fn new(id: u64) -> Option<Self> {
		match NonZeroU64::new(id) {
			Some(id) => Some(Self(id)),
			None => None,
		}
	}

	/// Returns a fresh random node id, which names one run of an origin or one session's
	/// peer.
	///
	/// Older `@moq/lite` clients decode an exclude hop as a JavaScript number and reject
	/// values above 2^53-1, so generated ids stay in that range.
	pub fn random() -> Self {
		Self(NonZeroU64::MIN.saturating_add(kio::clock::rng().random_range(0..(1u64 << 53) - 1)))
	}

	/// Returns the id as a plain integer.
	pub const fn get(self) -> u64 {
		self.0.get()
	}
}

#[cfg(test)]
impl NodeId {
	/// The node a test session assigns its peer when the test doesn't care which: far from
	/// the small ids tests give origins and hops, so it never excludes one of theirs.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) const TEST_PEER: Self = Self(NonZeroU64::new(0x7e57_9ee2).unwrap());
}

impl From<NonZeroU64> for NodeId {
	fn from(id: NonZeroU64) -> Self {
		Self(id)
	}
}

impl From<NodeId> for NonZeroU64 {
	fn from(node: NodeId) -> Self {
		node.0
	}
}

impl From<NodeId> for u64 {
	fn from(node: NodeId) -> Self {
		node.get()
	}
}

impl fmt::Display for NodeId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn zero_names_no_node() {
		assert_eq!(NodeId::new(0), None);
		assert_eq!(NodeId::new(7).map(NodeId::get), Some(7));
	}
}
