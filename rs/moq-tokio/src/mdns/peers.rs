//! Which discovered peers a [`Discovery`](super::Discovery) reports.

use std::collections::{HashSet, VecDeque};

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
/// advertises it any more. Until then its latest advertisement counts, since a peer that
/// restarted advertises a fresh instance under the same node URL.
pub(super) struct Peers {
	/// Service instance and the peer it advertises, whether or not that is reported, latest last.
	/// At most [`INSTANCES_PER_PEER`] times `limit`, so a scan is short.
	instances: Vec<(String, Peer)>,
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
			instances: Vec::new(),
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
		match self.position(instance) {
			None if (self.limit).is_some_and(|limit| self.instances.len() >= limit * INSTANCES_PER_PEER) => {
				return self.warn();
			}
			None => {}
			Some(index) if self.instances[index].1.id == peer.id => {
				self.instances.remove(index);
			}
			// Before reporting the replacement, so the caller drops that dial rather than
			// stranding it.
			Some(index) => self.withdraw(index),
		}
		self.instances.push((instance.to_string(), peer.clone()));
		if self.reported.contains(&peer.id) || !self.full() {
			self.report(peer);
		} else {
			self.warn();
		}
		self.fill();
	}

	/// `instance` stopped advertising.
	pub fn removed(&mut self, instance: &str) {
		if let Some(index) = self.position(instance) {
			self.withdraw(index);
			self.fill();
		}
	}

	fn position(&self, instance: &str) -> Option<usize> {
		self.instances.iter().position(|(other, _)| other == instance)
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

	/// Drop the instance at `index`. The caller has the details of its peer's latest
	/// advertisement, so if that was this one, it gets the previous one's back, and with none
	/// left the peer is lost.
	fn withdraw(&mut self, index: usize) {
		let (_, gone) = self.instances.remove(index);
		if !self.reported.contains(&gone.id) {
			return;
		}
		let left = (self.instances.iter().enumerate()).rfind(|(_, (_, other))| other.id == gone.id);
		match left {
			Some((latest, _)) if latest >= index => {}
			Some((_, (_, peer))) => self.pending.push_back(Event::Found(peer.clone())),
			None => {
				self.reported.remove(&gone.id);
				self.pending.push_back(Event::Lost(gone.id));
			}
		}
	}

	/// Report the peers that waited for room, each as last advertised, while there is some.
	fn fill(&mut self) {
		while self.limit.is_some()
			&& !self.full()
			&& let Some((_, peer)) = (self.instances.iter()).rfind(|(_, peer)| !self.reported.contains(&peer.id))
		{
			self.report(peer.clone());
		}
	}
}
