#![cfg(feature = "async")]

//! A session served from a relay's local view ([`origin::Consumer::local`]) announces
//! only what the relay ingested itself, never what a cluster peer forwarded it, on every
//! version and whichever version the mesh speaks.

use crate::support;

use moq_net::{Version, origin};
use support::harness::{MockConnectOptions, MockPair, connect_mock, peer};
use support::{Kind, drain, watch};

use crate::mesh_withdraw::produce_origin as relay;

/// `dialer` reads `relay`'s local view over `version`.
async fn serve_local(version: Version, relay: &origin::Producer, dialer: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume().local());
	options.client_subscribe = Some(dialer.clone());
	connect_mock(options).await
}

/// `client` publishes everything it holds to `relay` over `version`.
async fn push(version: Version, client: &origin::Producer, relay: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(client.consume());
	options.server_subscribe = Some(relay.clone());
	connect_mock(options).await
}

/// Relays `a` and `b` mesh over `mesh`, each ingesting a broadcast of its own, a client
/// pushes one to `a`, and a reader dials `a`'s local view over `dial`: it is announced
/// what `a` ingested, never `b`'s.
async fn local_view_skips_peer_routes(mesh: &str, dial: &str) {
	let (mesh, dial): (Version, Version) = (mesh.parse().unwrap(), dial.parse().unwrap());
	let (a, b) = (relay(1), relay(2));
	let mut held = watch(a.consume().routes());
	let _mesh = peer(mesh, &a, &b).await;
	let _own = a.route("own", origin::RouteOptions::default()).unwrap();
	_own.announce().unwrap();
	let _forwarded = b.route("forwarded", origin::RouteOptions::default()).unwrap();
	_forwarded.announce().unwrap();
	kio::clock::sim::idle().await;
	let held = drain(&mut held);
	assert!(held.contains_key("forwarded"), "the mesh never reached a: {held:?}");

	// A client pushes a broadcast of its own to `a` over the same version.
	let client = relay(4);
	let _pushed = client.route("pushed", origin::RouteOptions::default()).unwrap();
	_pushed.announce().unwrap();
	let _push = push(dial, &client, &a).await;
	kio::clock::sim::idle().await;

	let dialer = relay(3);
	let mut seen = watch(dialer.consume().routes());
	let _dial = serve_local(dial, &a, &dialer).await;
	kio::clock::sim::idle().await;
	let mut seen: Vec<_> = (drain(&mut seen).into_iter())
		.filter(|(_, kinds)| kinds.last() != Some(&Kind::End))
		.map(|(path, _)| path)
		.collect();
	seen.sort();
	assert_eq!(seen, ["own", "pushed"], "mesh {mesh}, dial {dial}");
}

#[kio::test]
async fn local_view_skips_peer_routes_mesh_lite07_dial_lite07() {
	local_view_skips_peer_routes("moq-lite-07", "moq-lite-07").await;
}

#[kio::test]
async fn local_view_skips_peer_routes_mesh_lite07_dial_lite06() {
	local_view_skips_peer_routes("moq-lite-07", "moq-lite-06").await;
}

#[kio::test]
async fn local_view_skips_peer_routes_mesh_lite06_dial_lite07() {
	local_view_skips_peer_routes("moq-lite-06", "moq-lite-07").await;
}

#[kio::test]
async fn local_view_skips_peer_routes_mesh_lite06_dial_lite06() {
	local_view_skips_peer_routes("moq-lite-06", "moq-lite-06").await;
}
