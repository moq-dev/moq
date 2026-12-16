//! The local cluster view shared by embedders and the internal `/nodes` endpoint.
//!
//! Lists every peer this relay is configured to dial, whether or not a session
//! is up, with its live sessions, when one last connected and disconnected, and
//! how often it came back. Each change in whether any session serves logs one
//! `state = "up"` or `"down"` event with the peer and its count. A peer's history
//! is keyed by its dial identity, so it survives failed attempts and a dial
//! restarted for a new cost or credential, and is retired only when the peer
//! leaves the dial set. Accepted peer sessions are not listed: a peer declares
//! no URL, so there is nothing to name it by.

use std::{collections::BTreeMap, sync::Arc, task::Poll};

use serde::Serialize;

use crate::cluster::PeerKey;

#[cfg(test)]
mod test;

/// Outbound cluster peers by dial identity.
#[derive(Clone, Default)]
pub(crate) struct Nodes {
	state: kio::Producer<State>,
}

#[derive(Default)]
struct State {
	peers: BTreeMap<PeerKey, Peer>,
	revision: u64,
}

struct Peer {
	/// Only the newest dial's serving leg publishes an address.
	dial: Arc<PeerKey>,
	observed_address: Option<std::net::SocketAddr>,
	/// Each live session by `conn` id.
	connections: BTreeMap<u64, Session>,
	last_connected: Option<kio::clock::Instant>,
	reconnects: u64,
	last_disconnected: Option<kio::clock::Instant>,
}

struct Session {
	/// The dial that owns it.
	dial: Arc<PeerKey>,
	transport: moq_tokio::Transport,
	/// The connection's drop count when last observed.
	disconnects: u64,
}

impl Peer {
	fn up(&self) -> bool {
		!self.connections.is_empty()
	}

	/// Log a change in whether any session serves, counting a return after the first connect.
	fn transition(&mut self, peer: &PeerKey, was_up: bool, connected_before: bool) {
		match (was_up, self.up()) {
			(true, false) => self.went_down(peer),
			(false, true) => self.came_up(peer, connected_before),
			_ => {}
		}
	}

	fn went_down(&mut self, peer: &PeerKey) {
		self.last_disconnected = Some(kio::clock::now());
		tracing::warn!(%peer, state = "down", reconnects = self.reconnects, "cluster peer down");
	}

	fn came_up(&mut self, peer: &PeerKey, reconnect: bool) {
		if reconnect {
			self.reconnects += 1;
		}
		tracing::info!(%peer, state = "up", reconnects = self.reconnects, "cluster peer up");
	}
}

/// A read-only view of configured outbound peers. Clones advance independently.
#[derive(Clone)]
pub struct Peers {
	state: kio::Consumer<State>,
	seen: Option<u64>,
}

impl Peers {
	/// Read the current dial set and mark it seen. Empty after cluster close.
	pub fn snapshot(&mut self) -> PeerSnapshot {
		let state = self.state.read();
		self.seen = Some(state.revision);
		state.snapshot()
	}

	/// Return the latest snapshot on first use and after each change since the
	/// last read. Changes can coalesce. Returns `None` once the cluster closes.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<PeerSnapshot>> {
		self.state
			.poll(waiter, |state| {
				if state.is_closed() || self.seen == Some(state.revision) {
					return Poll::Pending;
				}
				Poll::Ready((state.revision, state.snapshot()))
			})
			.map(|result| {
				let (revision, snapshot) = result.ok()?;
				self.seen = Some(revision);
				Some(snapshot)
			})
	}
}

/// The outbound dial set at one instant, also served at `/nodes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerSnapshot {
	/// Configured peers in canonical URL order, connected or not.
	#[serde(rename = "nodes")]
	pub peers: Vec<PeerState>,
}

/// One configured outbound peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerState {
	/// Canonical dial identity without userinfo, query or fragment. LAN peers
	/// without a node URL use their per-run mDNS instance in URL form.
	#[serde(rename = "node")]
	pub url: String,
	/// Live sessions in id order. Empty while connecting or retrying.
	pub connections: Vec<PeerConnection>,
	/// Latest successful handshake, retained across disconnects until removal.
	#[serde(rename = "last_connected_seconds_ago", serialize_with = "seconds_ago")]
	pub last_connected: Option<kio::clock::Instant>,
	/// Returns to service after the first connect, however the session came back.
	pub reconnects: u64,
	/// When the last live session ended, retained like `last_connected`.
	#[serde(rename = "last_disconnected_seconds_ago", serialize_with = "seconds_ago")]
	pub last_disconnected: Option<kio::clock::Instant>,
}

fn seconds_ago<S: serde::Serializer>(at: &Option<kio::clock::Instant>, serializer: S) -> Result<S::Ok, S::Error> {
	at.map(|at| at.elapsed().as_secs_f64()).serialize(serializer)
}

/// A live outbound cluster session.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerConnection {
	/// Process-local `conn` id matching the session's log span.
	pub id: u64,
	/// The transport the session runs over.
	#[serde_as(as = "serde_with::DisplayFromStr")]
	pub transport: moq_tokio::Transport,
}

impl State {
	fn outbound_links(&self) -> impl Iterator<Item = crate::cluster::OutboundLink> {
		self.peers.iter().map(|(key, peer)| crate::cluster::OutboundLink {
			node: key.to_string(),
			observed_address: peer.observed_address,
		})
	}

	fn snapshot(&self) -> PeerSnapshot {
		let peers = self
			.peers
			.iter()
			.map(|(peer, entry)| PeerState {
				url: peer.to_string(),
				connections: entry
					.connections
					.iter()
					.map(|(&id, session)| PeerConnection {
						id,
						transport: session.transport,
					})
					.collect(),
				last_connected: entry.last_connected,
				reconnects: entry.reconnects,
				last_disconnected: entry.last_disconnected,
			})
			.collect();
		PeerSnapshot { peers }
	}
}

/// One dial's sessions. A replacement shares its key but has its own allocation.
pub(crate) struct Dial {
	nodes: Nodes,
	peer: Arc<PeerKey>,
}

impl Nodes {
	pub(crate) fn observer(&self) -> Peers {
		Peers {
			state: self.state.consume(),
			seen: None,
		}
	}

	pub(crate) fn dial(&self, peer: &PeerKey) -> Dial {
		let dial = Dial {
			nodes: self.clone(),
			peer: Arc::new(peer.clone()),
		};
		if let Ok(mut state) = self.state.write() {
			if let Some(entry) = state.peers.get_mut(peer) {
				entry.dial = dial.peer.clone();
				entry.observed_address = None;
			} else {
				state.peers.insert(
					peer.clone(),
					Peer {
						dial: dial.peer.clone(),
						observed_address: None,
						connections: BTreeMap::new(),
						last_connected: None,
						reconnects: 0,
						last_disconnected: None,
					},
				);
				state.revision += 1;
			}
		}
		dial
	}

	pub(crate) fn outbound_links(&self) -> Vec<crate::cluster::OutboundLink> {
		self.state.read().outbound_links().collect()
	}

	pub(crate) async fn outbound_links_changed(
		&self,
		previous: &[crate::cluster::OutboundLink],
	) -> Vec<crate::cluster::OutboundLink> {
		kio::wait(|waiter| {
			let changed = self.state.poll_ref(waiter, |state| {
				let live = state
					.peers
					.iter()
					.map(|(key, peer)| (key.as_str(), peer.observed_address));
				if live.eq(previous.iter().map(|link| (link.node.as_str(), link.observed_address))) {
					Poll::Pending
				} else {
					Poll::Ready(state.outbound_links().collect())
				}
			});
			// A closed, already-empty set can never differ from the caller's snapshot.
			std::task::ready!(changed).map_or(Poll::Pending, Poll::Ready)
		})
		.await
	}

	/// Retire a peer's history only when it leaves the dial set.
	pub(crate) fn retain(&self, keep: impl Fn(&PeerKey) -> bool) {
		if let Ok(mut state) = self.state.write()
			&& state.peers.keys().any(|peer| !keep(peer))
		{
			state.peers.retain(|peer, _| keep(peer));
			state.revision += 1;
		}
	}

	pub(crate) fn close(&self) {
		if let Ok(mut state) = self.state.write() {
			state.peers.clear();
			state.close();
		}
	}
}

impl Dial {
	/// Apply one lifecycle observation of session `id`, which this dial owns.
	pub(crate) fn observe(&self, id: u64, observation: &moq_tokio::connection::Observation) {
		self.record(id, observation, false);
	}

	pub(crate) fn serving(&self, id: u64, observation: &moq_tokio::connection::Observation) {
		self.record(id, observation, true);
	}

	fn record(&self, id: u64, observation: &moq_tokio::connection::Observation, serving: bool) {
		let Ok(mut state) = self.nodes.state.write() else {
			return;
		};
		let Some(peer) = state.peers.get(self.peer.as_ref()) else {
			return;
		};
		use moq_tokio::connection::Phase;
		let transport = match observation.phase {
			Phase::Connected { transport, .. } | Phase::Migrating { transport, .. } => Some(transport),
			_ => None,
		};
		let last_connected = peer.last_connected.max(observation.last_connected);
		let seen = peer
			.connections
			.get(&id)
			.map(|session| (session.transport, session.disconnects));
		let connectivity_changed = peer.last_connected != last_connected
			|| seen != transport.map(|transport| (transport, observation.disconnects));
		let address_changed =
			serving && Arc::ptr_eq(&peer.dial, &self.peer) && peer.observed_address != observation.observed_address;
		if !connectivity_changed && !address_changed {
			return;
		}
		let peer = state.peers.get_mut(self.peer.as_ref()).unwrap();
		if address_changed {
			peer.observed_address = observation.observed_address;
		}
		if !connectivity_changed {
			return;
		}
		let (was_up, connected_before) = (peer.up(), peer.last_connected.is_some());
		peer.last_connected = last_connected;
		match transport {
			Some(transport) => {
				// Dropped and back between two reads, with no other session serving.
				if seen.is_some_and(|(_, disconnects)| disconnects < observation.disconnects)
					&& peer.connections.len() == 1
				{
					peer.went_down(&self.peer);
					peer.came_up(&self.peer, true);
				}
				let session = Session {
					dial: self.peer.clone(),
					transport,
					disconnects: observation.disconnects,
				};
				peer.connections.insert(id, session);
			}
			None => {
				peer.connections.remove(&id);
			}
		}
		peer.transition(&self.peer, was_up, connected_before);
		state.revision += 1;
	}

	/// Clear the serving leg even if other sessions of this dial still drain.
	pub(crate) fn serving_drained(&self, id: u64) {
		self.clear(|session| session == id);
	}

	/// Clear only this dial's sessions, keeping the peer's history.
	pub(crate) fn disconnected(&self) {
		self.clear(|_| true);
	}

	fn clear(&self, remove: impl Fn(u64) -> bool) {
		let Ok(mut state) = self.nodes.state.write() else {
			return;
		};
		let Some(peer) = state.peers.get_mut(self.peer.as_ref()) else {
			return;
		};
		if Arc::ptr_eq(&peer.dial, &self.peer) {
			peer.observed_address = None;
		}
		let (before, was_up) = (peer.connections.len(), peer.up());
		peer.connections
			.retain(|&id, session| !Arc::ptr_eq(&session.dial, &self.peer) || !remove(id));
		if peer.connections.len() != before {
			peer.transition(&self.peer, was_up, true);
			state.revision += 1;
		}
	}
}

impl Drop for Dial {
	fn drop(&mut self) {
		self.disconnected();
	}
}
