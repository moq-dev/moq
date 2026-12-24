//! The relay's hop limit refuses a route whose chain is already too long and never
//! forwards one it has no room to stamp.
//!
//! Only a peer's route arrives with hops, so the routes under test land through the
//! `fuzz` module as a session lands them.

use crate::support::{
	Kind, drain,
	harness::{MockConnectOptions, connect_mock, peer, spawn},
	watch,
};

use moq_net::{cache, origin};
use std::num::NonZeroUsize;

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

/// Land a peer's route at `path` on `origin`, as its session does.
fn forward(origin: &origin::Producer, path: &str, route: origin::RouteInfo) -> origin::Claim {
	moq_net::fuzz::requests_route(origin, moq_net::Path::new(path).unwrap(), route).unwrap()
}

/// A permissive source sends an over-limit path to prove ingress refusal; an
/// accepted boundary path then proves egress counts the relay's own stamp. Lite-07
/// carries no hop chain: its routes are loop-free by feasibility instead.
#[kio::test]
async fn hop_limit_bounds_receive_and_send() {
	for name in [
		"moq-lite-03",
		"moq-lite-04",
		"moq-lite-05",
		"moq-lite-06",
		"moq-transport-18",
		"moq-transport-22",
	] {
		let version = name.parse().unwrap();
		let source = produce_origin(1);
		let mut config = origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
		config.max_hops = NonZeroUsize::new(2).unwrap();
		config.pool = cache::Pool::unbounded();
		config.proxy = true;
		let (relay, driver) = origin::Producer::new(config);
		spawn(driver);
		let sink = produce_origin(3);
		let _upstream = peer(version, &source, &relay).await;
		let _downstream = peer(version, &relay, &sink).await;
		let mut received = watch(relay.consume().routes());
		let mut sent = watch(sink.consume().routes());
		kio::clock::sim::idle().await;
		let route = |count: u64| moq_net::fuzz::route_info(100..100 + count, 0, None);
		let _long = forward(&source, "long", route(2));
		let _boundary = forward(&source, "boundary", route(1));
		let short = forward(&source, "short", route(0));
		kio::clock::sim::idle().await;
		let received = drain(&mut received);
		assert!(!received.contains_key("long"), "{name}: accepted over-limit path");
		assert!(received.contains_key("boundary"), "{name}: refused boundary path");
		assert!(received.contains_key("short"), "{name}: refused short path");
		let sent_initial = drain(&mut sent);
		assert_eq!(sent_initial.len(), 1, "{name}: {sent_initial:?}");
		assert!(sent_initial.contains_key("short"), "{name}: forwarded over-limit path");

		if matches!(name, "moq-lite-03" | "moq-lite-04") {
			// These wires have no route metadata update: withdraw, then replace it.
			drop(short);
			kio::clock::sim::idle().await;
			assert_eq!(
				drain(&mut sent).get("short").and_then(|kinds| kinds.last()),
				Some(&Kind::End),
				"{name}"
			);
			let _replacement = forward(&source, "short", route(1));
			kio::clock::sim::idle().await;
			assert!(drain(&mut sent).is_empty(), "{name}: forwarded over-limit replacement");
			continue;
		}
		moq_net::fuzz::update_route(&short, route(1)).unwrap();
		kio::clock::sim::idle().await;
		let ended = drain(&mut sent);
		assert_eq!(
			ended.get("short").and_then(|kinds| kinds.last()),
			Some(&Kind::End),
			"{name}: {ended:?}"
		);
	}
}

/// A cheaper route at the cap wins locally but cannot be forwarded, so the relay
/// advertises the pricier in-cap route instead of withdrawing the prefix, and
/// withdraws only once no in-cap route is left.
#[kio::test]
async fn hop_limit_falls_back_to_a_forwardable_route() {
	// Only wires carrying a route cost can rank a longer route first, and only those
	// carrying a hop chain cap it: lite-07 carries none.
	for name in ["moq-lite-06", "moq-transport-18", "moq-transport-22"] {
		let version = name.parse().unwrap();
		let near = produce_origin(1);
		let far = produce_origin(4);
		let mut config = origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
		config.max_hops = NonZeroUsize::new(3).unwrap();
		config.pool = cache::Pool::unbounded();
		config.proxy = true;
		let (relay, driver) = origin::Producer::new(config);
		spawn(driver);
		let sink = produce_origin(3);
		let _near = peer(version, &near, &relay).await;
		let _far = peer(version, &far, &relay).await;
		let _downstream = peer(version, &relay, &sink).await;
		let mut sent = watch(sink.consume().routes());
		kio::clock::sim::idle().await;

		let route = |first: u64, count: u64, cost: u64| moq_net::fuzz::route_info(first..first + count, cost, None);
		// Three hops at the relay once the sender is appended: in the cap, but full.
		let _cheap = forward(&far, "room", route(100, 2, 1));
		// Two hops at the relay, so it has room for the relay's own.
		let pricey = forward(&near, "room", route(200, 1, 50));
		kio::clock::sim::idle().await;
		let started = drain(&mut sent);
		assert_eq!(
			started.get("room").and_then(|kinds| kinds.last()),
			Some(&Kind::Start),
			"{name}: withdrew a prefix an in-cap route reaches: {started:?}"
		);

		drop(pricey);
		kio::clock::sim::idle().await;
		let ended = drain(&mut sent);
		assert_eq!(
			ended.get("room").and_then(|kinds| kinds.last()),
			Some(&Kind::End),
			"{name}: forwarded a route at the cap: {ended:?}"
		);
	}
}

/// A client's lite-07 broadcast costs a relay one hop past the one its client connected to,
/// which counts as the last however its claim names it: a lite-06 peer reads the publisher
/// first and the relay it came from last.
#[kio::test]
async fn a_clients_broadcast_reads_from_its_publisher() {
	let version = "moq-lite-07".parse().unwrap();
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let mut config = origin::Config::new(std::num::NonZeroU64::new(3).unwrap());
	config.max_hops = NonZeroUsize::new(2).unwrap();
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (far, driver) = origin::Producer::new(config);
	spawn(driver);
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(relay.clone());
	let _client = connect_mock(options).await;
	let _peers = peer(version, &relay, &far).await;

	let room = publisher.route("room", origin::RouteOptions::default()).unwrap();
	room.announce().unwrap();
	kio::clock::sim::idle().await;
	let mut routes = far.consume().routes();
	let shown = routes.try_next().expect("within the hop limit");
	assert_eq!(moq_net::fuzz::route_hops(&shown.announce.route), [1, 2]);
}
