//! Observe the dial set from an embedder, including a partial outage and recovery.
use futures_util::{FutureExt, StreamExt};
use moq_relay::{cluster::Peer, sim};

use crate::{logs::Logs, memory};

#[test]
fn outbound_peer_changes() {
	memory::run(outbound_peer_changes_inner);
}

async fn outbound_peer_changes_inner() {
	let logs = Logs::default();
	let _logging = logs.capture();
	let net = sim::Net::new();
	let _healthy = net.upstream("healthy", &sim::origin());
	let cluster =
		memory::spawn_cluster(net.options("edge", &["healthy"])).with_connect(Default::default(), Default::default());
	let mut peers = cluster.peers();
	assert!(peers.snapshot().peers.is_empty());
	let started = cluster.clone().start().await.unwrap();
	let running = kio::clock::sim::spawn(started.run());
	kio::clock::sim::idle().await;
	let snapshot = peers.changed().await.unwrap();
	let [healthy] = snapshot.peers.as_slice() else {
		panic!("{snapshot:?}")
	};
	assert_eq!(healthy.url, net.url("healthy"));
	assert_eq!(healthy.connections.len(), 1);

	// Hold the first handshake, then refuse it. A retry without a successful
	// handshake must not look like a change in connectivity.
	let url = net.url("dynamic");
	let mut attempts = net.black_hole("dynamic");
	let registration = cluster.connect(Peer::new(format!("{url}?jwt=private"))).unwrap();
	let first = attempts.next().await.unwrap();
	let initial = peers.changed().await.unwrap();
	assert_eq!(initial.peers.len(), 2);
	assert_eq!(&initial.peers[0], healthy);
	assert_eq!(initial.peers[1].url, url);
	assert!(initial.peers[1].connections.is_empty());
	assert!(initial.peers[1].last_connected.is_none());
	drop(first);
	let retry = attempts.next().await.unwrap();
	assert!(peers.changed().now_or_never().is_none());

	net.down("dynamic");
	let _dynamic = net.upstream("dynamic", &sim::origin());
	drop(retry);
	let connected = peers.changed().await.unwrap();
	assert_eq!(&connected.peers[0], healthy);
	assert_eq!(connected.peers[1].connections.len(), 1);
	assert_eq!(
		connected.peers[1].reconnects, 0,
		"a first connect after retries is no reconnect"
	);
	assert!(connected.peers[1].last_disconnected.is_none());
	let at = connected.peers[1].last_connected.unwrap();

	net.link_down("edge", "dynamic");
	let offline = peers.changed().await.unwrap();
	assert_eq!(&offline.peers[0], healthy);
	assert!(offline.peers[1].connections.is_empty());
	assert_eq!(offline.peers[1].last_connected, Some(at));
	assert_eq!(offline.peers[1].reconnects, 0);
	let down = offline.peers[1].last_disconnected.unwrap();
	assert!(down >= at);

	net.link_up("edge", "dynamic");
	let recovered = peers.changed().await.unwrap();
	assert_eq!(&recovered.peers[0], healthy);
	assert_eq!(recovered.peers[1].connections.len(), 1);
	assert!(recovered.peers[1].last_connected.unwrap() > down);
	assert_eq!(recovered.peers[1].reconnects, 1);
	assert_eq!(recovered.peers[1].last_disconnected, Some(down));
	assert_eq!(healthy.reconnects, 0);

	// One event per change, none for the refused attempts or the healthy peer.
	let text = logs.text();
	let events: Vec<&str> = text
		.lines()
		.filter_map(|line| Some(line.split_once("moq_relay::nodes: ")?.1))
		.collect();
	let healthy_url = &healthy.url;
	assert_eq!(
		events,
		[
			format!("cluster peer up peer={healthy_url} state=\"up\" reconnects=0"),
			format!("cluster peer up peer={url} state=\"up\" reconnects=0"),
			format!("cluster peer down peer={url} state=\"down\" reconnects=0"),
			format!("cluster peer up peer={url} state=\"up\" reconnects=1"),
		],
		"{text}"
	);

	drop(registration);
	assert_eq!(peers.changed().await.unwrap().peers, std::slice::from_ref(healthy));
	let closed = kio::clock::sim::spawn(async move { peers.changed().await });
	kio::clock::sim::idle().await;
	assert!(!closed.is_finished());
	cluster.close().await;
	assert!(closed.await.unwrap().is_none());
	running.await.unwrap().unwrap();
	assert!(cluster.peers().snapshot().peers.is_empty());
}
