//! The peer addresses one session teaches ICE, at most [`MAX_CANDIDATES`] of them.
//!
//! str0m keeps every candidate it learns, so an address stays held for the whole session. A real
//! peer offers a handful of candidates and, even behind an address-remapping NAT, moves through
//! only a few.

use std::collections::HashSet;
use std::net::SocketAddr;

/// The most distinct peer addresses one session teaches ICE: RFC 8445 section 6.1.2.5 has an agent
/// check at most 100 candidate pairs by default, as str0m does.
pub(crate) const MAX_CANDIDATES: usize = 100;

/// The distinct peer addresses a session has taught ICE.
#[derive(Default)]
pub(crate) struct Sources {
	held: HashSet<SocketAddr>,
}

impl Sources {
	/// Whether to hand a datagram from `src` to ICE. A source it learned already always passes, so
	/// an established peer keeps flowing. A new one whose datagram is `learnable` (a binding
	/// request str0m accepts, the one thing it learns a remote candidate from) is held from then on,
	/// and refused once [`MAX_CANDIDATES`] are, even if the peer's description offered it. Any other
	/// datagram passes without counting, since str0m drops what it cannot place.
	pub(crate) fn admit(&mut self, src: SocketAddr, learnable: bool) -> bool {
		if self.held.contains(&src) {
			return true;
		}
		if learnable {
			if self.held.len() >= MAX_CANDIDATES {
				return false;
			}
			self.held.insert(src);
		}
		true
	}

	/// How many distinct peer addresses are held, for tests that check what takes a slot.
	#[cfg(test)]
	pub(crate) fn len(&self) -> usize {
		self.held.len()
	}
}

#[cfg(test)]
mod test;
