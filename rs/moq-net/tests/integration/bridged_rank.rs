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

/// Bidirectional peer link between `a` and `b` at `version` and `cost` each way.
async fn link_peers(
	a: &origin::Producer,
	b: &origin::Producer,
	version: &str,
	cost_a_to_b: u64,
	cost_b_to_a: u64,
) -> MockPair {
	let mut options = MockConnectOptions::new(version.parse().unwrap());
	options.client_publish = Some(a.consume());
	options.client_subscribe = Some(handle(a, origin::Link::Peer, 0));
	options.server_publish = Some(b.consume());
	options.server_subscribe = Some(handle(b, origin::Link::Peer, 0));
	options.cost = Some(cost_b_to_a);
	options.server_cost = Some(cost_a_to_b);
	connect_mock(options).await
}

/// The best identity currently serving `path` on `relay`.
fn identity_at(relay: &origin::Producer, path: &str) -> Option<moq_net::Identity> {
	let mut routes = relay.consume().routes();
	let mut best = None;
	while let Some(event) = routes.try_next() {
		if event.announce.prefix.as_str() != path {
			continue;
		}
		match event.kind {
			origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart => {
				best = Some(event.announce.route.identity().clone());
			}
			origin::RouteKind::End | origin::RouteKind::Offline => best = None,
			_ => {}
		}
	}
	best
}

/// A lite-07 broadcast echoing through a lite-06 hub to multiple lite-07 border relays
/// produces zero minted claims in the lite-07 mesh, and closing the lite-06 hub emits
/// zero announce churn to downstream lite-07 observers.
#[kio::test]
async fn lite07_broadcast_echoing_through_lite06_hub_produces_no_minted_claims() {
	let r1 = produce_origin(1);
	let h6 = produce_origin(2);
	let n1 = produce_origin(3);
	let n2 = produce_origin(4);
	let observer = produce_origin(5);

	let broadcast = r1.route("live", origin::RouteOptions::default()).unwrap();
	let real_id = broadcast.identity().clone();

	let _r1_n1 = link_peers(&r1, &n1, "moq-lite-07", 50, 50).await;
	let _n1_n2 = link_peers(&n1, &n2, "moq-lite-07", 50, 50).await;

	let registry = moq_net::stats::Registry::new(Default::default());
	let tier = moq_net::stats::Tier::new(moq_net::Path::from_static("mesh"));
	let mut obs_opts = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	obs_opts.client_publish = Some(observer.consume());
	obs_opts.client_subscribe = Some(handle(&observer, origin::Link::Peer, 0));
	obs_opts.server_publish = Some(n2.consume());
	obs_opts.server_subscribe = Some(handle(&n2, origin::Link::Peer, 0));
	obs_opts.cost = Some(1);
	obs_opts.server_cost = Some(1);
	obs_opts.server_stats = registry
		.tier(tier.clone())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("")));
	let _n2_obs = connect_mock(obs_opts).await;

	let h6_r1 = link_peers(&r1, &h6, "moq-lite-06", 1, 1).await;
	let h6_n1 = link_peers(&n1, &h6, "moq-lite-06", 1, 1).await;
	let h6_n2 = link_peers(&n2, &h6, "moq-lite-06", 1, 1).await;
	settle().await;

	assert_eq!(identity_at(&observer, "live"), Some(real_id));

	let announce_tx = || -> u64 {
		registry
			.snapshot()
			.control()
			.into_iter()
			.filter(|(t, c, _)| *t == tier && *c == moq_net::stats::Message::Announce)
			.map(|(_, _, b)| b.tx)
			.sum()
	};
	let before = announce_tx();

	// Rolling the late lite-06 hub causes zero announce bytes on the lite-07 observer link
	// because neither N1 nor N2 advertised minted claims for R1's lite-07 broadcast.
	drop((h6_r1, h6_n1, h6_n2));
	settle().await;
	assert_eq!(
		announce_tx(),
		before,
		"closing the lite-06 hub must not trigger any lite-07 claim withdrawals for R1's broadcast"
	);
}

/// Wave 2 multi-hop lite-06 origin (single routing domain):
/// - A 1-hop bridge (B1, cost 1) suppresses a 2-hop bridge (B_deep, lite-06 cost 2) even
///   when the lite-07 path costs 50.
/// - B1 suppresses a remote expensive 1-hop bridge (B_far, lite-06 cost 250) when B1 reaches
///   B_far cheaper over lite-07 (1 + 50 < 250).
/// - Two same-PoP 1-hop bridges (B1 and B2, cost 1 each) both stay live for local failover.
#[kio::test]
async fn wave2_lite06_origin_one_hop_bridge_suppresses_deeper_and_pricier_bridges() {
	let h1 = produce_origin(10);
	let h2 = produce_origin(11);
	let b1 = produce_origin(21);
	let b2 = produce_origin(22);
	let b_far = produce_origin(23);
	let b_deep = produce_origin(24);
	let obs_b2 = produce_origin(31);
	let obs_far = produce_origin(32);
	let obs_deep = produce_origin(33);

	let _broadcast = h1.route("live", origin::RouteOptions::default()).unwrap();

	let _h1_h2 = link_peers(&h1, &h2, "moq-lite-06", 1, 1).await;
	let _h1_b1 = link_peers(&h1, &b1, "moq-lite-06", 1, 1).await;
	let _h1_b2 = link_peers(&h1, &b2, "moq-lite-06", 1, 1).await;
	let _h1_far = link_peers(&h1, &b_far, "moq-lite-06", 250, 250).await;
	let _h2_deep = link_peers(&h2, &b_deep, "moq-lite-06", 1, 1).await;

	let _b1_b2 = link_peers(&b1, &b2, "moq-lite-07", 5, 5).await;
	let _b1_far = link_peers(&b1, &b_far, "moq-lite-07", 50, 50).await;
	let _b1_deep = link_peers(&b1, &b_deep, "moq-lite-07", 50, 50).await;

	let _obs_b2 = link_peers(&b2, &obs_b2, "moq-lite-07", 1, 1).await;
	let _obs_far = link_peers(&b_far, &obs_far, "moq-lite-07", 1, 1).await;
	let _obs_deep = link_peers(&b_deep, &obs_deep, "moq-lite-07", 1, 1).await;
	settle().await;

	// B2 stays live (cost 1 to H1 + 1 to obs_b2 = 2), rather than detouring through B1 (7).
	assert_eq!(
		cost_to_live(&obs_b2),
		2,
		"same-PoP 1-hop bridge B2 stays live beside B1"
	);
	// B_deep suppressed its own 2-hop lite-06 claim (which would have cost 2 + 1 = 3),
	// so obs_deep receives B1's 1-hop claim at cost 1 + 50 + 1 = 52.
	assert!(
		cost_to_live(&obs_deep) >= 50,
		"2-hop bridge B_deep is suppressed by 1-hop bridge B1 (got {})",
		cost_to_live(&obs_deep)
	);
	// B_far suppressed its expensive 1-hop lite-06 claim (250 + 1 = 251), so obs_far
	// receives B1's claim at cost 1 + 50 + 1 = 52.
	assert!(
		cost_to_live(&obs_far) < 100,
		"expensive 1-hop bridge B_far is suppressed by B1 over lite-07 (got {})",
		cost_to_live(&obs_far)
	);
}

/// When a previously advertised lite-06 fallback claim is suppressed by a returning lite-07
/// route (`Change::Lost`), it stays suppressed while the lite-07 route drains (`GOAWAY`) and
/// unsuppresses immediately on partition without `withdrawn` holds blocking a scoped copy.
#[kio::test]
async fn suppressed_lite06_bridge_unsuppresses_on_partition_across_scoped_copy() {
	let r1 = produce_origin(1);
	let h6 = produce_origin(2);
	let bridge = produce_origin(3);
	let scoped = produce_origin(4);

	let broadcast = r1.route("live", origin::RouteOptions::default()).unwrap();
	let real_id = broadcast.identity().clone();

	let _r1_h6 = link_peers(&r1, &h6, "moq-lite-06", 1, 1).await;
	let _h6_b = link_peers(&h6, &bridge, "moq-lite-06", 1, 1).await;

	// Scoped lite-07 link: `scoped` adopts `bridge`'s claims under its own identity.
	let mut scoped_opts = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	scoped_opts.server_publish = Some(
		bridge
			.consume()
			.scope("", &moq_net::Prefixes::from(moq_net::Prefix::try_from("live").unwrap()))
			.unwrap(),
	);
	scoped_opts.client_subscribe = Some(handle(&scoped, origin::Link::Peer, 0));
	scoped_opts.cost = Some(1);
	let _b_scoped = connect_mock(scoped_opts).await;
	settle().await;

	let minted_id = identity_at(&scoped, "live").expect("scoped sees initial lite-06 fallback");
	assert!(minted_id.is_minted());

	// Now bring up the direct lite-07 link: `bridge` suppresses its minted claim via Lost,
	// and `scoped` moves onto R1's real lite-07 identity.
	let r1_b = link_peers(&r1, &bridge, "moq-lite-07", 10, 10).await;
	settle().await;
	assert_eq!(identity_at(&scoped, "live"), Some(real_id.clone()));

	// Clean GOAWAY on R1 <-> bridge keeps the lite-06 fallback suppressed while R1 is available.
	r1_b.client.goaway(Goaway::new()).unwrap();
	kio::clock::sleep(Duration::from_millis(50)).await;
	assert_eq!(
		identity_at(&scoped, "live"),
		Some(real_id),
		"draining lite-07 route keeps lite-06 fallback suppressed"
	);

	// Partition R1 <-> bridge: bridge unsuppresses its minted claim immediately (well before
	// the 800 ms debounce), and `scoped` sees the same minted identity again with no hold.
	drop(r1_b);
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert_eq!(
		identity_at(&scoped, "live"),
		Some(minted_id),
		"scoped copy receives unsuppressed minted fallback with no withdrawn hold"
	);
}
