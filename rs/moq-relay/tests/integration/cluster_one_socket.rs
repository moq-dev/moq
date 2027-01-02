//! A relay dials its cluster peers from its listening socket when it has one.
//!
//! Most NATs admit inbound packets only from where the inside socket last sent,
//! so the address a peer observes for a relay's dial has to be the one other
//! peers reach it at. Each test reads that address off the far side of the
//! dial and compares it with the relay's listener.

use std::net::SocketAddr;
use std::time::Duration;

use moq_relay::{Config, Relay};
use moq_tokio::quic::driver;

use crate::peer_limits::bare_server;

/// Only a hang reaches it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A relay on `listen` dialing each URL in `peers`, admitting every session.
fn relay_config(dir: &std::path::Path, listen: SocketAddr, peers: Vec<moq_relay::cluster::Peer>) -> Config {
	let (cert, key) = crate::certificate(dir);
	let mut config = Config::default();
	config.listen.config.bind = Some(moq_tokio::listen::Bind::Addr(listen));
	config.listen.config.tls.cert = vec![cert];
	config.listen.config.tls.key = vec![key];
	config.connect.tls.insecure = Some(true);
	config.connect.websocket.enabled = Some(false);
	// Redial at once, so the test sees a second dial well inside its timeout.
	config.connect.backoff.initial = Some(Duration::from_millis(50).into());
	config.connect.backoff.max = Some(Duration::from_millis(50).into());
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.cluster.connect = peers;
	config
}

async fn start(config: Config) -> (SocketAddr, Relay) {
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let addr = relay.quic_addr().expect("a QUIC listener");
	(addr, relay)
}

async fn accept(server: &driver::endpoint::Endpoint) -> driver::connection::Connection {
	kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("no dial arrived")
		.expect("incoming")
		.accept()
		.expect("accept")
		.await
		.expect("handshake")
}

/// The relay's dial arrives from its listener, and so does every redial.
async fn dials_from_the_listener(mut config: Config) {
	let _ = rind_rustls::default_provider().install_default();
	let server = bare_server(&config.connect);
	let peer = server.local_addr();
	config.cluster.connect = vec![moq_relay::cluster::Peer::new(format!("moql://{peer}/"))];

	let (listener, relay) = start(config).await;
	let running = tokio::spawn(relay.run());

	// A closed link is redialed: the dial before and after each leave from the listener.
	for dial in 0..3 {
		let conn = accept(&server).await;
		assert_eq!(
			conn.remote_address(),
			listener,
			"dial {dial} left from another socket than the listener"
		);
		conn.close(driver::VarInt::from_u32(1), "redial");
	}
	running.abort();
}

#[tokio::test]
async fn a_shared_relay_dials_and_redials_from_its_listener() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = relay_config(dir.path(), "127.0.0.1:0".parse().unwrap(), Vec::new());
	config.runtime.workers = moq_relay::runtime::Workers::Shared;
	dials_from_the_listener(config).await;
}

/// Each worker serves its own socket in one reuseport group, and the replies to a
/// dial must steer back to the worker that sent it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_worker_relay_dials_and_redials_from_its_listener() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = relay_config(dir.path(), "127.0.0.1:0".parse().unwrap(), Vec::new());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = Some(false);
	dials_from_the_listener(config).await;
}

/// A configured dial socket would be ignored, so it is refused instead.
#[tokio::test]
async fn a_relay_refuses_a_dial_bind_it_cannot_use() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let peers = vec![moq_relay::cluster::Peer::new("moql://127.0.0.1:1/")];
	let mut config = relay_config(dir.path(), "127.0.0.1:0".parse().unwrap(), peers);
	config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
	let err = Relay::load(config)
		.await
		.err()
		.expect("a dial bind beside a QUIC listener is refused");
	assert!(format!("{err:#}").contains("connect.bind"), "{err:#}");
}

/// A peer that only exports `name`, so a broadcast reaching the other side proves
/// this dial carried it.
fn exporting(url: String, name: &str) -> moq_relay::cluster::Peer {
	serde_json::from_value(serde_json::json!({ "url": url, "import": [], "export": [name] })).expect("peer")
}

/// An outbound-only relay exports a broadcast to a cluster-only relay over mTLS.
/// Both shared accept loops must stay out of the way until shutdown.
#[tokio::test]
async fn headless_relays_exchange_a_broadcast() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = crate::certificate(dir.path());
	let (root, client_cert, client_key) = crate::signed_client(dir.path());
	let mut base = crate::relay_config();
	base.listen.config.enabled = Some(false);
	base.runtime.workers = moq_relay::runtime::Workers::Auto;
	base.drain_timeout = Some(Duration::ZERO.into());

	let mut config = base.clone();
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec![cert];
	config.cluster.listen.key = vec![key];
	config.cluster.listen.root = vec![root];
	let mut hub = Relay::load(config).await.unwrap().with_signals(false);
	let addr = hub.cluster_addr().unwrap();
	let mut admissions = hub.admissions().unwrap();
	let mut received = hub.cluster().origin.consume().follow("live", None).unwrap();

	let mut config = base;
	config.auth.public = vec![moq_auth::Prefix::all()];
	config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
	config.connect.tls.insecure = Some(true);
	config.connect.tls.cert = Some(client_cert);
	config.connect.tls.key = Some(client_key);
	config.cluster.connect = vec![exporting(format!("moql://{addr}/"), "live")];
	let edge = Relay::load(config).await.unwrap().with_signals(false);
	assert_eq!(edge.cluster_addr(), None);
	let _route = edge.cluster().origin.route("live", Default::default()).unwrap();
	for relay in [&hub, &edge] {
		assert_eq!(relay.config().runtime.workers, moq_relay::runtime::Workers::Shared);
		assert_eq!(relay.quic_addr(), None);
		assert_eq!(relay.tcp_addr(), None);
	}

	let stop = [hub.shutdown_trigger().clone(), edge.shutdown_trigger().clone()];
	let mut hub = Box::pin(hub.run());
	let mut edge = Box::pin(edge.run());
	let exchange = async {
		let admission = admissions.next().await.expect("cluster dial");
		assert!(admission.request.tls.is_some());
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		grant.link = Some(moq_auth::Link::Peer);
		admission.grant(moq_auth::lease::Consumer::fixed(grant));
		received.available().await.unwrap().expect("broadcast arrived");
	};
	tokio::select! {
		result = &mut hub => panic!("cluster listener exited: {result:?}"),
		result = &mut edge => panic!("outbound relay exited: {result:?}"),
		result = kio::clock::timeout(TIMEOUT, exchange) => result.expect("cluster broadcast"),
	}
	for trigger in stop {
		trigger.start();
	}
	tokio::try_join!(hub, edge).unwrap();
}

/// Two relays that dial each other at once each hold both links, and each link
/// arrives from the dialer's listener.
#[tokio::test]
async fn relays_dialing_each_other_hold_their_links_on_their_listeners() {
	kio::clock::host_time();
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let a_dir = dir.path().join("a");
	let b_dir = dir.path().join("b");
	std::fs::create_dir_all(&a_dir).expect("dir");
	std::fs::create_dir_all(&b_dir).expect("dir");
	let listen = "127.0.0.1:0".parse().unwrap();
	let (a_addr, a_relay) = start(relay_config(&a_dir, listen, Vec::new())).await;
	let (b_addr, b_relay) = start(relay_config(&b_dir, listen, Vec::new())).await;

	// Each names the other's bound address, so they dial only once both listen.
	let dial = |relay: &Relay, addr: SocketAddr, name: &str| {
		let peer = exporting(format!("moql://{addr}/"), name);
		relay.cluster().connect(peer).expect("dial")
	};
	let _a_dial = dial(&a_relay, b_addr, "a");
	let _b_dial = dial(&b_relay, a_addr, "b");

	let cluster = a_relay.cluster().clone();
	let (a_origin, b_origin) = (a_relay.cluster().origin.clone(), b_relay.cluster().origin.clone());
	let (a_sessions, b_sessions) = (a_relay.sessions().clone(), b_relay.sessions().clone());
	let _a_route = a_origin
		.route("a", moq_net::origin::RouteOptions::default())
		.expect("publish a");
	let _b_route = b_origin
		.route("b", moq_net::origin::RouteOptions::default())
		.expect("publish b");
	let a_running = tokio::spawn(a_relay.run());
	let b_running = tokio::spawn(b_relay.run());

	// Each broadcast crosses only the link its relay dialed, which the other admitted.
	for (origin, name) in [(&b_origin, "a"), (&a_origin, "b")] {
		kio::clock::timeout(TIMEOUT, origin.consume().follow(name, None).unwrap().available())
			.await
			.unwrap_or_else(|_| panic!("{name} never crossed its link"))
			.expect("resolves");
	}

	for (sessions, dialer, name) in [(&b_sessions, a_addr, "a"), (&a_sessions, b_addr, "b")] {
		let remotes: Vec<_> = sessions
			.list(&Default::default())
			.into_iter()
			.filter(|view| view.closed.is_none())
			.map(|view| view.remote)
			.collect();
		assert_eq!(
			remotes,
			vec![Some(dialer)],
			"{name}'s link arrived from another socket than its listener"
		);
	}
	kio::clock::timeout(TIMEOUT, async {
		let mut peers = cluster.peers();
		let mut snapshot = peers.changed().await.unwrap();
		while !snapshot.peers.iter().any(|peer| peer.observed_address.is_some()) {
			snapshot = peers.changed().await.unwrap();
		}
		assert_eq!(snapshot.peers.len(), 1);
		assert_eq!(snapshot.peers[0].observed_address, Some(a_addr));
	})
	.await
	.expect("no peer observation for the outbound link");
	a_running.abort();
	b_running.abort();
}
