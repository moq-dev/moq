#![cfg(feature = "async")]

//! A route a lite-07 relay learns from a client over lite-06 keeps its link priority
//! and its drain when the relay announces it on, end to end over real sessions.
//!
//! A publisher `P` pushes one broadcast to relays `A` and `B` over lite-06. A subscriber
//! `S` dials both over lite-07, pricing `A` far cheaper, so `S` reads through `A` while
//! the two rank alike. `A` demoting its link to `P`, or `P` sending `A` a GOAWAY, ranks
//! `A`'s claim below `B`'s, which `S` sees only if `A` announces the claim as it ranks.
//!
//! A peer or upstream link negotiating lite-06 ranks one step below its configured
//! priority (at most `-1`): any pure lite-07 path wins over a cheaper detour through it,
//! while a broadcast reachable only that way still bridges, the configured order among
//! such links stays, and a client publishing directly over lite-06 keeps its rank.

use crate::support;

use std::time::Duration;

use moq_net::{Version, goaway::Goaway, origin};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// What `S` pays for its link to `B`, which costs every route through it at least this.
const B_COST: u64 = 100;

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Let every task settle, past the hold a lite-06 update waits out. Time is paused, so
/// this returns once the runtime is idle.
async fn settle() {
	kio::clock::sleep(Duration::from_secs(5)).await;
}

/// `P` pushes everything it publishes to `relay` over lite-06, which `relay` ranks at
/// `priority`.
async fn push(publisher: &origin::Producer, relay: &origin::Producer, priority: i8) -> MockPair {
	let mut options = MockConnectOptions::new("moq-lite-06".parse().unwrap());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(relay.clone().with_priority(origin::Priority::new(priority)));
	connect_mock(options).await
}

/// `S` dials `relay` over lite-07, pricing the link at `cost`.
async fn dial(relay: &origin::Producer, subscriber: &origin::Producer, cost: u64) -> MockPair {
	let lite: Version = "moq-lite-07".parse().unwrap();
	let mut options = MockConnectOptions::new(lite);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(subscriber.clone());
	options.cost = Some(cost);
	connect_mock(options).await
}

/// Whether `S` reaches `live` through `B`, the only link priced at [`B_COST`].
async fn via_b(subscriber: &origin::Producer) -> bool {
	let mut routes = subscriber.consume().routes();
	let mut via = None;
	while let Some(event) = routes.try_next() {
		if let origin::RouteEvent {
			kind: origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart,
			announce,
			..
		} = event && announce.prefix.as_str() == "live"
		{
			via = Some(announce.route.cost().value() >= B_COST);
		}
	}
	via.expect("S has a route to live")
}

/// `P`'s push to `A`, ranked `a_priority` there, and everything else of the topology.
async fn topology(a_priority: i8) -> (Vec<MockPair>, MockPair, origin::Producer, origin::Route) {
	let publisher = produce_origin(1);
	let (a, b, subscriber) = (produce_origin(2), produce_origin(3), produce_origin(4));
	let broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let to_a = push(&publisher, &a, a_priority).await;
	let rest = vec![
		push(&publisher, &b, 0).await,
		dial(&a, &subscriber, 1).await,
		dial(&b, &subscriber, B_COST).await,
	];
	settle().await;
	(rest, to_a, subscriber, broadcast)
}

#[kio::test]
async fn a_bridged_route_keeps_its_link_priority() {
	let (_rest, _to_a, subscriber, _broadcast) = topology(0).await;
	assert!(
		!via_b(&subscriber).await,
		"S reads through the cheaper A while both rank alike"
	);

	let (_rest, _to_a, subscriber, _broadcast) = topology(-5).await;
	assert!(
		via_b(&subscriber).await,
		"A's demoted link ranks its claim below B's, however cheap"
	);
}

#[kio::test]
async fn a_bridged_route_keeps_its_drain() {
	let (_rest, to_a, subscriber, _broadcast) = topology(0).await;
	assert!(
		!via_b(&subscriber).await,
		"S reads through the cheaper A while both rank alike"
	);

	to_a.client.goaway(Goaway::new()).unwrap();
	settle().await;
	assert!(via_b(&subscriber).await, "A's draining route ranks its claim below B's");
}

/// What every route through the pricier link costs at least.
const PRICEY: u64 = 100;

/// `from` pushes everything it holds to `to`, which lands it through `to`'s handle (its
/// link and priority) at `cost`.
async fn feed(from: &origin::Producer, to: origin::Producer, version: &str, cost: u64) -> MockPair {
	let mut options = MockConnectOptions::new(version.parse().unwrap());
	options.client_publish = Some(from.consume());
	options.server_subscribe = Some(to);
	options.server_cost = Some(cost);
	connect_mock(options).await
}

/// `relay`'s handle for a link of kind `link` ranked `priority`.
fn handle(relay: &origin::Producer, link: origin::Link, priority: i8) -> origin::Producer {
	relay
		.clone()
		.with_link(link)
		.with_priority(origin::Priority::new(priority))
}

/// What `relay`'s best route to `live` costs.
fn cost_to_live(relay: &origin::Producer) -> u64 {
	let mut routes = relay.consume().routes();
	let mut cost = None;
	while let Some(event) = routes.try_next() {
		if let origin::RouteEvent {
			kind: origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart,
			announce,
			..
		} = event && announce.prefix.as_str() == "live"
		{
			cost = Some(announce.route.cost().value());
		}
	}
	cost.expect("relay has a route to live")
}

/// `P` publishes `live` and reaches relay `R` twice: once over a cheap moq-lite-06 link
/// `R` takes as `old`, and once over a `version` peer link ranked `priority` and priced
/// [`PRICEY`]. Returns what `R`'s chosen route costs.
async fn rank(old: (origin::Link, i8), (version, priority): (&str, i8)) -> u64 {
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let _broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let _old = feed(&publisher, handle(&relay, old.0, old.1), "moq-lite-06", 1).await;
	let _pricey = feed(
		&publisher,
		handle(&relay, origin::Link::Peer, priority),
		version,
		PRICEY,
	)
	.await;
	settle().await;
	cost_to_live(&relay)
}

#[kio::test]
async fn a_pre_lite07_relay_link_ranks_below_a_lite07_peer() {
	for link in [origin::Link::Peer, origin::Link::Upstream] {
		for priority in [0, 1] {
			assert!(
				rank((link, priority), ("moq-lite-07", 0)).await >= PRICEY,
				"a {link:?} moq-lite-06 link at {priority} ranks below the pricier moq-lite-07 peer"
			);
		}
	}
}

#[kio::test]
async fn a_pre_lite07_relay_link_keeps_a_stronger_demotion() {
	assert!(
		rank((origin::Link::Peer, -5), ("moq-lite-07", -2)).await >= PRICEY,
		"a moq-lite-06 peer demoted to -5 ranks below a moq-lite-07 peer at -2"
	);
}

#[kio::test]
async fn pre_lite07_relay_links_keep_their_order() {
	assert!(
		rank((origin::Link::Upstream, -1), ("moq-lite-06", 0)).await >= PRICEY,
		"a moq-lite-06 primary at 0 still outranks a cheaper moq-lite-06 backup at -1"
	);
}

#[kio::test]
async fn a_pre_lite07_client_publisher_keeps_its_rank() {
	assert!(
		rank((origin::Link::Local, 0), ("moq-lite-07", 0)).await < PRICEY,
		"a client publishing over moq-lite-06 ranks alike, so its cheaper link wins"
	);
}

/// A client `P` publishes `live` to relay `A` over moq-lite-07. `A` forwards it over
/// moq-lite-06 to an older relay `O`, which forwards it over moq-lite-06 to relay `G`,
/// bridging it back into moq-lite-07 for the downstream relay `S` over a cheap link.
/// With `direct`, `S` also links straight to `A` over a pricier moq-lite-07 link.
/// Returns what `S`'s chosen route costs.
async fn detour(direct: bool) -> u64 {
	let publisher = produce_origin(1);
	let (a, old, bridge, subscriber) = (
		produce_origin(2),
		produce_origin(3),
		produce_origin(4),
		produce_origin(5),
	);
	let _broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let mut pairs = vec![
		feed(&publisher, a.clone(), "moq-lite-07", 1).await,
		feed(&a, handle(&old, origin::Link::Peer, 0), "moq-lite-06", 1).await,
		feed(&old, handle(&bridge, origin::Link::Peer, 0), "moq-lite-06", 1).await,
		feed(&bridge, handle(&subscriber, origin::Link::Peer, 0), "moq-lite-07", 1).await,
	];
	if direct {
		pairs.push(feed(&a, handle(&subscriber, origin::Link::Peer, 0), "moq-lite-07", PRICEY).await);
	}
	settle().await;
	cost_to_live(&subscriber)
}

#[kio::test]
async fn a_lite07_path_beats_a_cheaper_detour_through_lite06() {
	assert!(
		detour(true).await >= PRICEY,
		"S keeps the pure moq-lite-07 path, however cheap the detour"
	);
}

#[kio::test]
async fn a_broadcast_behind_lite06_still_bridges() {
	assert!(
		detour(false).await < PRICEY,
		"S reaches live through the moq-lite-06 bridge when no moq-lite-07 path exists"
	);
}
