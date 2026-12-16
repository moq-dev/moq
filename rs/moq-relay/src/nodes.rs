//! The local cluster view behind the internal `/nodes` endpoint.
//!
//! Lists every peer this relay is configured to dial, whether or not a session
//! is up, with its live sessions and when one last connected. A peer's history
//! is keyed by its dial identity, so it survives failed attempts and a dial
//! restarted for a new cost or credential, and is retired only when the peer
//! leaves the dial set. Accepted peer sessions are not listed: a peer declares
//! no URL, so there is nothing to name it by.

use std::{collections::BTreeMap, task::Poll};

use serde::Serialize;

use crate::cluster::PeerKey;

/// Outbound cluster peers by dial identity.
#[derive(Clone, Default)]
pub(crate) struct Nodes {
	state: kio::Shared<State>,
}

#[derive(Default)]
struct State {
	/// Keyed by the dial set's peer identity.
	peers: BTreeMap<PeerKey, Peer>,
	/// Distinguishes the dials of one peer, so a replaced dial clears only its own session.
	next_dial: u64,
}

#[derive(Default)]
struct Peer {
	/// Only the newest dial's live leg publishes the address.
	dial: u64,
	observed_address: Option<std::net::SocketAddr>,
	/// Live sessions by `conn` id, each with the dial that owns it.
	connections: BTreeMap<u64, (u64, moq_tokio::Transport)>,
	/// The latest successful handshake of any dial of this peer.
	last_connected: Option<kio::clock::Instant>,
}

/// The JSON document returned by the internal `/nodes` endpoint.
#[derive(Debug, Default, Serialize)]
pub(crate) struct Snapshot {
	/// Configured outbound peers, connected or not.
	pub nodes: Vec<Node>,
}

/// One configured outbound peer.
#[derive(Debug, Serialize)]
pub(crate) struct Node {
	/// The peer's canonical identity, with query, userinfo, and repeated slashes
	/// removed: its dial URL, or for a LAN peer that advertised no node URL, its
	/// per-run mDNS instance in URL form.
	pub node: String,
	/// Live sessions to this peer; empty while it connects or retries.
	pub connections: Vec<Connection>,
	/// Seconds since a session to this peer last connected, including sessions
	/// already closed. Null until the first successful handshake.
	pub last_connected_seconds_ago: Option<f64>,
}

/// A live outbound cluster session.
#[serde_with::serde_as]
#[derive(Debug, Serialize)]
pub(crate) struct Connection {
	/// The session's `conn` id, matching the `conn{id}` span its log lines carry.
	/// Process-local, and only meaningful while the session lasts.
	pub id: u64,
	/// The transport the session runs over.
	#[serde_as(as = "serde_with::DisplayFromStr")]
	pub transport: moq_tokio::Transport,
}

/// One dial task's handle on its peer's entry. Dropping it clears the session it
/// holds, but keeps the peer's history: [`Nodes::retain`] retires that.
pub(crate) struct Dial {
	nodes: Nodes,
	peer: PeerKey,
	id: u64,
}

impl Nodes {
	/// Register a dial of `peer`, the dial set's identity for it, keeping any
	/// history an earlier dial of the same peer left.
	pub(crate) fn dial(&self, peer: &PeerKey) -> Dial {
		let mut state = self.state.lock();
		let id = state.next_dial;
		state.next_dial += 1;
		let peer_state = state.peers.entry(peer.clone()).or_default();
		peer_state.dial = id;
		peer_state.observed_address = None;
		Dial {
			nodes: self.clone(),
			peer: peer.clone(),
			id,
		}
	}

	/// Retire the history of every peer `keep` rejects, once it leaves the dial set.
	pub(crate) fn retain(&self, mut keep: impl FnMut(&PeerKey) -> bool) {
		self.state.lock().peers.retain(|peer, _| keep(peer));
	}

	pub(crate) fn outbound_links(&self) -> Vec<crate::cluster::OutboundLink> {
		self.state.read().outbound_links().collect()
	}

	pub(crate) async fn outbound_links_changed(
		&self,
		previous: &[crate::cluster::OutboundLink],
	) -> Vec<crate::cluster::OutboundLink> {
		self.state
			.wait(|state| {
				let live = state
					.peers
					.iter()
					.map(|(key, peer)| (key.as_str(), peer.observed_address));
				if live.eq(previous.iter().map(|link| (link.node.as_str(), link.observed_address))) {
					Poll::Pending
				} else {
					Poll::Ready(())
				}
			})
			.await
			.outbound_links()
			.collect()
	}

	pub(crate) fn snapshot(&self) -> Snapshot {
		let state = self.state.read();
		let nodes = state
			.peers
			.iter()
			.map(|(peer, entry)| Node {
				node: peer.to_string(),
				// Sorted already: the map is keyed by `conn` id.
				connections: entry
					.connections
					.iter()
					.map(|(&id, &(_, transport))| Connection { id, transport })
					.collect(),
				last_connected_seconds_ago: entry.last_connected.map(|at| at.elapsed().as_secs_f64()),
			})
			.collect();
		Snapshot { nodes }
	}
}

impl State {
	fn outbound_links(&self) -> impl Iterator<Item = crate::cluster::OutboundLink> {
		self.peers.iter().map(|(key, peer)| crate::cluster::OutboundLink {
			node: key.to_string(),
			observed_address: peer.observed_address,
		})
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
		let mut state = self.nodes.state.lock();
		// A retired peer's dial is being cancelled; it records nothing more.
		let Some(peer) = state.peers.get_mut(&self.peer) else {
			return;
		};
		if self.id == peer.dial && serving {
			peer.observed_address = observation.observed_address;
		}
		if let Some(at) = observation.last_connected {
			peer.last_connected = Some(peer.last_connected.map_or(at, |prev| prev.max(at)));
		}
		use moq_tokio::connection::Phase;
		match observation.phase {
			Phase::Connected { transport, .. } | Phase::Migrating { transport, .. } => {
				peer.connections.insert(id, (self.id, transport));
			}
			// Whatever else a phase may be, nothing serves through it.
			_ => {
				peer.connections.remove(&id);
			}
		}
	}

	/// Clear the serving leg even if other sessions of this dial still drain.
	pub(crate) fn serving_drained(&self, id: u64) {
		if let Some(peer) = self.nodes.state.lock().peers.get_mut(&self.peer) {
			if peer.dial == self.id {
				peer.observed_address = None;
			}
			peer.connections.remove(&id);
		}
	}

	/// Clear this dial's session once it ends, keeping the peer's history.
	pub(crate) fn disconnected(&self) {
		if let Some(peer) = self.nodes.state.lock().peers.get_mut(&self.peer) {
			if peer.dial == self.id {
				peer.observed_address = None;
			}
			peer.connections.retain(|_, (dial, _)| *dial != self.id);
		}
	}
}

impl Drop for Dial {
	fn drop(&mut self) {
		self.disconnected();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn key(peer: &str) -> PeerKey {
		PeerKey::canonicalize(peer)
	}

	fn observation(transport: Option<moq_tokio::Transport>) -> moq_tokio::connection::Observation {
		match transport {
			Some(transport) => moq_tokio::connection::Observation::connected(transport, moq_net::Version::ALL[0]),
			None => moq_tokio::connection::Observation::disconnected(),
		}
	}

	#[kio::test]
	async fn only_the_live_leg_changes_the_observed_address() {
		let nodes = Nodes::default();
		let peer = key("https://peer.example");
		let dial = nodes.dial(&peer);
		let before = nodes.outbound_links();
		let mut changed = std::pin::pin!(nodes.outbound_links_changed(&before));
		let mut observation = observation(Some(moq_tokio::Transport::Quic));
		observation.observed_address = Some("192.0.2.1:443".parse().unwrap());
		dial.observe(2, &observation);
		assert!(futures::poll!(changed.as_mut()).is_pending());
		dial.serving(2, &observation);
		let Poll::Ready(links) = futures::poll!(changed.as_mut()) else {
			panic!("no serving report")
		};
		assert_eq!(links[0].observed_address, observation.observed_address);
		dial.observe(1, &observation);
		dial.serving_drained(2);
		assert_eq!(nodes.outbound_links_changed(&links).await, before);
		assert_eq!(nodes.snapshot().nodes[0].connections.len(), 1);
		let _new = nodes.dial(&peer);
		dial.serving(2, &observation);
		assert_eq!(nodes.outbound_links(), before);
	}

	#[test]
	fn configured_peers_list_before_they_connect_without_credentials() {
		let nodes = Nodes::default();
		let _dial = nodes.dial(&key("https://user:secret@peer.example//relay/"));
		let links = nodes.outbound_links();
		assert_eq!(links.len(), 1);
		assert_eq!(links[0].node, "https://peer.example/relay");
		assert_eq!(links[0].observed_address, None);

		assert_eq!(
			serde_json::to_value(nodes.snapshot()).unwrap(),
			serde_json::json!({
				"nodes": [{ "node": "https://peer.example/relay", "connections": [], "last_connected_seconds_ago": null }]
			}),
		);
	}

	#[test]
	fn history_survives_disconnects_and_a_replaced_dial() {
		let nodes = Nodes::default();
		let dial = nodes.dial(&key("https://peer.example/"));
		dial.observe(2, &observation(Some(moq_tokio::Transport::WebSocket)));
		assert_eq!(
			serde_json::to_value(&nodes.snapshot().nodes[0].connections).unwrap(),
			serde_json::json!([{ "id": 2, "transport": "websocket" }]),
		);

		// A connect and disconnect may both happen before the observer polls.
		dial.observe(2, &observation(None));
		dial.disconnected();
		let snapshot = nodes.snapshot();
		assert!(snapshot.nodes[0].connections.is_empty());
		assert!(snapshot.nodes[0].last_connected_seconds_ago.is_some());

		// A new cost or credential replaces the dial: the new one starts before
		// the old one is dropped or after, and the history stays either way.
		let replacement = nodes.dial(&key("https://peer.example/"));
		replacement.observe(4, &observation(Some(moq_tokio::Transport::Quic)));
		drop(dial);
		let snapshot = nodes.snapshot();
		assert_eq!(snapshot.nodes.len(), 1);
		assert_eq!(
			snapshot.nodes[0].connections.len(),
			1,
			"dropping one dial keeps the other's session"
		);
		assert_eq!(snapshot.nodes[0].connections[0].id, 4);

		drop(replacement);
		let snapshot = nodes.snapshot();
		assert!(snapshot.nodes[0].connections.is_empty());
		assert!(snapshot.nodes[0].last_connected_seconds_ago.is_some());
	}

	#[test]
	fn retired_peers_drop_their_history() {
		let nodes = Nodes::default();
		let kept = nodes.dial(&key("https://kept.example/"));
		let retired = nodes.dial(&key("https://retired.example/"));
		retired.observe(1, &observation(Some(moq_tokio::Transport::Quic)));

		drop(retired);
		nodes.retain(|peer| peer == &key("https://kept.example/"));
		let snapshot = nodes.snapshot();
		assert_eq!(snapshot.nodes.len(), 1);
		assert_eq!(snapshot.nodes[0].node, "https://kept.example/");

		// A dial cancelled after its peer retired records nothing.
		kept.observe(2, &observation(Some(moq_tokio::Transport::Quic)));
		nodes.retain(|_| false);
		kept.observe(3, &observation(Some(moq_tokio::Transport::Quic)));
		assert!(nodes.snapshot().nodes.is_empty());
	}
}
