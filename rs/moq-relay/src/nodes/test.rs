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
	use futures::FutureExt;

	let nodes = Nodes::default();
	let peer = key("https://peer.example");
	let dial = nodes.dial(&peer);
	let mut peers = nodes.observer();
	let before = nodes.outbound_links();
	let mut changed = std::pin::pin!(nodes.outbound_links_changed(&before));
	let mut observation = observation(Some(moq_tokio::Transport::Quic));
	observation.observed_address = Some("192.0.2.1:443".parse().unwrap());
	dial.observe(2, &observation);
	assert!(futures::poll!(changed.as_mut()).is_pending());
	assert_eq!(peers.snapshot().peers[0].connections.len(), 1);
	dial.serving(2, &observation);
	let Poll::Ready(links) = futures::poll!(changed.as_mut()) else {
		panic!("no serving report")
	};
	assert_eq!(links[0].observed_address, observation.observed_address);
	assert!(peers.changed().now_or_never().is_none());
	dial.observe(1, &observation);
	assert_eq!(peers.changed().await.unwrap().peers[0].connections.len(), 2);
	dial.serving_drained(2);
	assert_eq!(nodes.outbound_links_changed(&links).await, before);
	let remaining = peers.changed().await.unwrap();
	assert_eq!(remaining.peers[0].connections.len(), 1);
	assert_eq!(remaining.peers[0].connections[0].id, 1);
	let replacement = nodes.dial(&peer);
	dial.serving(2, &observation);
	assert_eq!(nodes.outbound_links(), before);
	replacement.serving(3, &observation);
	drop(dial);
	assert_eq!(nodes.outbound_links(), links);
	assert_eq!(peers.changed().await.unwrap().peers[0].connections.len(), 1);
	nodes.close();
	assert!(nodes.outbound_links_changed(&links).await.is_empty());
	assert!(nodes.outbound_links_changed(&[]).now_or_never().is_none());
	assert!(peers.changed().await.is_none());
}

#[test]
fn configured_peers_list_before_they_connect_without_credentials() {
	let nodes = Nodes::default();
	let _dial = nodes.dial(&key("https://user:secret@peer.example//relay/?jwt=private#fragment"));
	let links = nodes.outbound_links();
	assert_eq!(links.len(), 1);
	assert_eq!(links[0].node, "https://peer.example/relay");
	assert_eq!(links[0].observed_address, None);

	assert_eq!(
		serde_json::to_value(nodes.observer().snapshot()).unwrap(),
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
		serde_json::to_value(&nodes.observer().snapshot().peers[0].connections).unwrap(),
		serde_json::json!([{ "id": 2, "transport": "websocket" }]),
	);

	// A connect and disconnect may both happen before the observer polls.
	dial.observe(2, &observation(None));
	dial.disconnected();
	let snapshot = nodes.observer().snapshot();
	assert!(snapshot.peers[0].connections.is_empty());
	assert!(snapshot.peers[0].last_connected.is_some());

	// A new cost or credential replaces the dial: the new one starts before
	// the old one is dropped or after, and the history stays either way.
	let replacement = nodes.dial(&key("https://peer.example/"));
	replacement.observe(4, &observation(Some(moq_tokio::Transport::Quic)));
	drop(dial);
	let snapshot = nodes.observer().snapshot();
	assert_eq!(snapshot.peers.len(), 1);
	assert_eq!(
		snapshot.peers[0].connections.len(),
		1,
		"dropping one dial keeps the other's session"
	);
	assert_eq!(snapshot.peers[0].connections[0].id, 4);

	drop(replacement);
	let snapshot = nodes.observer().snapshot();
	assert!(snapshot.peers[0].connections.is_empty());
	assert!(snapshot.peers[0].last_connected.is_some());
}

#[test]
fn retired_peers_drop_their_history() {
	let nodes = Nodes::default();
	let kept = nodes.dial(&key("https://kept.example/"));
	let retired = nodes.dial(&key("https://retired.example/"));
	retired.observe(1, &observation(Some(moq_tokio::Transport::Quic)));

	drop(retired);
	nodes.retain(|peer| peer == &key("https://kept.example/"));
	let snapshot = nodes.observer().snapshot();
	assert_eq!(snapshot.peers.len(), 1);
	assert_eq!(snapshot.peers[0].url, "https://kept.example/");

	// A dial cancelled after its peer retired records nothing.
	kept.observe(2, &observation(Some(moq_tokio::Transport::Quic)));
	nodes.retain(|_| false);
	kept.observe(3, &observation(Some(moq_tokio::Transport::Quic)));
	assert!(nodes.observer().snapshot().peers.is_empty());
}

#[kio::test]
async fn overlapping_dials_only_publish_visible_changes() {
	use futures::FutureExt;

	let nodes = Nodes::default();
	let mut peers = nodes.observer();
	assert!(peers.changed().await.unwrap().peers.is_empty());
	let key = key("https://peer.example/");
	let first = nodes.dial(&key);
	let connected = observation(Some(moq_tokio::Transport::Quic));
	first.observe(1, &connected);
	let mut other = peers.clone();
	let one = peers.changed().await.unwrap();
	assert_eq!(one, other.changed().await.unwrap());
	assert_eq!(one.peers[0].last_connected, connected.last_connected);

	first.observe(1, &connected);
	let replacement = nodes.dial(&key);
	nodes.retain(|_| true);
	assert!(peers.changed().now_or_never().is_none());
	replacement.observe(2, &connected);
	assert_eq!(peers.changed().await.unwrap().peers[0].connections.len(), 2);
	drop(first);
	let remaining = peers.changed().await.unwrap();
	assert_eq!(remaining.peers[0].connections.len(), 1);
	assert_eq!(remaining.peers[0].connections[0].id, 2);
	assert_eq!(other.changed().await.unwrap(), remaining);

	drop(replacement);
	assert!(peers.changed().await.unwrap().peers[0].connections.is_empty());
	nodes.retain(|_| false);
	assert!(peers.changed().await.unwrap().peers.is_empty());
	drop(nodes);
	assert!(peers.changed().await.is_none());
}
