//! Which discovered peers a [`Discovery`](super::Discovery) reports.

use std::collections::{HashMap, HashSet, VecDeque};

use super::{Event, Peer};

#[cfg(test)]
mod test;

/// How many instances are held for each peer that may be reported, when that has a limit: room for
/// peers that wait, and for the old instance of one that restarted.
const INSTANCES_PER_PEER: usize = 4;

/// The peers advertised on the LAN, and the events the caller has yet to see.
///
/// A service instance is not a peer's identity: the identity is the advertised node URL
/// when there is one. Callers key their dials by it, so it is lost only once no instance
/// advertises it any more.
pub(super) struct Peers {
	/// Service instance -> the peer it advertises, whether or not that is reported. At most
	/// [`INSTANCES_PER_PEER`] times `limit`, so a scan is short.
	instances: HashMap<String, Peer>,
	/// Every id the caller was told of and not yet lost.
	reported: HashSet<String>,
	/// The most ids reported at once, for peers that prove no membership.
	limit: Option<usize>,
	/// Whether reaching a limit was logged.
	warned: bool,
	pending: VecDeque<Event>,
}

impl Peers {
	pub fn new(limit: Option<usize>) -> Self {
		Self {
			instances: HashMap::new(),
			reported: HashSet::new(),
			limit,
			warned: false,
			pending: VecDeque::new(),
		}
	}

	/// The next event to report.
	pub fn next(&mut self) -> Option<Event> {
		self.pending.pop_front()
	}

	/// `instance` advertises `peer`, for the first time or again.
	pub fn resolved(&mut self, instance: &str, peer: Peer) {
		if !self.instances.contains_key(instance)
			&& (self.limit).is_some_and(|limit| self.instances.len() >= limit * INSTANCES_PER_PEER)
		{
			return self.warn();
		}
		let previous = self.instances.insert(instance.to_string(), peer.clone());
		// Before reporting the replacement, so the caller drops that dial rather than
		// stranding it.
		if let Some(previous) = previous
			&& previous.id != peer.id
		{
			self.retire(&previous.id);
		}
		if self.reported.contains(&peer.id) || !self.full() {
			self.report(peer);
		} else {
			self.warn();
		}
		self.fill();
	}

	/// `instance` stopped advertising.
	pub fn removed(&mut self, instance: &str) {
		if let Some(peer) = self.instances.remove(instance) {
			self.retire(&peer.id);
			self.fill();
		}
	}

	/// Log, once, that a peer is not reported because of the limit.
	fn warn(&mut self) {
		if !std::mem::replace(&mut self.warned, true) {
			tracing::warn!(limit = ?self.limit, "too many LAN peers without a secret; not reporting the rest");
		}
	}

	fn full(&self) -> bool {
		self.limit.is_some_and(|limit| self.reported.len() >= limit)
	}

	fn report(&mut self, peer: Peer) {
		self.reported.insert(peer.id.clone());
		self.pending.push_back(Event::Found(peer));
	}

	/// Report `id` lost, unless another instance advertises it: a peer that restarted
	/// advertises a fresh instance under the same node URL.
	fn retire(&mut self, id: &str) {
		if self.instances.values().all(|other| other.id != id) && self.reported.remove(id) {
			self.pending.push_back(Event::Lost(id.to_string()));
		}
	}

	/// Report the peers that waited for room, while there is some.
	fn fill(&mut self) {
		while self.limit.is_some()
			&& !self.full()
			&& let Some(peer) = (self.instances.values()).find(|peer| !self.reported.contains(&peer.id))
		{
			self.report(peer.clone());
		}
	}
}
