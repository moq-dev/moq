//! Two relays sharing one `cluster.connect` list dial each other, so they hold two
//! sessions. Losing either one, the newer included, never black-holes a relay that
//! reaches them only through one of the two.
//!
//! Three lite-07 relays on kio's simulator: A and B list each other, C lists only A,
//! and B publishes. One direction's dials are then refused for good, so its session
//! stays closed while the other carries the routes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_net::origin::RouteKind;

use moq_relay::sim::Net;
use moq_relay::{cluster, shutdown};

use crate::memory;

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(15);

/// Well past the reader's debounce, after which a claim with no route shows offline.
const SETTLE: Duration = Duration::from_secs(5);

/// A lite-07 relay named `name`, dialing each of `peers` at its link cost.
async fn clustered(net: &Net, name: &str, peers: &[(&str, u64)]) -> cluster::Cluster {
	let mut connect = moq_tokio::connect::Config::default();
	connect.version = vec!["moq-lite-07".parse().unwrap()];
	let mut options = net.options(name, &[]);
	options.stats = moq_net::stats::Registry::aggregate(Default::default());
	options.config.connect = (peers.iter())
		.map(|(peer, cost)| cluster::Peer::new(format!("{}?cost={cost}", net.url(peer))))
		.collect();
	let cluster = memory::start(memory::spawn_cluster(options), connect).await;
	drop(net.relay(name, &cluster, &peers_auth(name), &shutdown::Observer::disabled()));
	cluster
}

/// Admits every session as a peer, as a deployment's auth grants its relays: only a
/// peer exchanges routes.
fn peers_auth(name: &str) -> moq_relay::auth::Auth {
	let (auth, mut admissions) = moq_relay::auth::Auth::embedded(name);
	drop(kio::clock::sim::spawn(async move {
		let mut leases = Vec::new();
		while let Some(admission) = admissions.next().await {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = Some(moq_auth::Link::Peer);
			let (lease, consumer) = moq_auth::lease::Producer::new(grant);
			admission.grant(consumer);
			leases.push(lease);
		}
	}));
	auth
}

/// Each way round, the cheaper of the two sessions carries A's route to B, and the
/// session closing is A's own dial or B's: one of the four closes the newer session at
/// A while its route crosses it.
#[test]
fn losing_either_of_two_sessions_keeps_the_route() {
	memory::run(|| losing_one_session_keeps_the_route(1, 5, ("a", "b")));
	memory::run(|| losing_one_session_keeps_the_route(1, 5, ("b", "a")));
	memory::run(|| losing_one_session_keeps_the_route(5, 1, ("a", "b")));
	memory::run(|| losing_one_session_keeps_the_route(5, 1, ("b", "a")));
}

/// A dials B at `a_cost` and B dials A at `b_cost`; then the dialer `cut.0` loses its
/// session to `cut.1` for good.
async fn losing_one_session_keeps_the_route(a_cost: u64, b_cost: u64, cut: (&'static str, &'static str)) {
	let net = Net::new();
	let a = clustered(&net, "a", &[("b", a_cost)]).await;
	let b = clustered(&net, "b", &[("a", b_cost)]).await;
	let c = clustered(&net, "c", &[("a", 1)]).await;
	let _route = b
		.origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let mut follow = c.origin.consume().follow("live", None).unwrap();
	kio::clock::timeout(TIMEOUT, follow.available())
		.await
		.expect("C learns B's broadcast")
		.expect("resolves");
	kio::clock::sleep(SETTLE).await;
	assert_eq!(
		net.accepted("a") + net.accepted("b"),
		3,
		"A and B dialed each other, C dialed A"
	);
	let shown = record(c.origin.consume().routes());

	let (from, to) = cut;
	net.dial_down(from, to);
	kio::clock::sleep(SETTLE).await;
	let lost: Vec<_> = (shown.lock().unwrap().iter())
		.filter(|(_, usable)| !usable)
		.cloned()
		.collect();
	assert!(lost.is_empty(), "{from}'s session to {to} closing lost {lost:?} at C");
	drop((a, b, c));
}

/// Each route change `routes` delivers, and whether it leaves the route usable: live and
/// available.
fn record(mut routes: moq_net::origin::Routes) -> Arc<Mutex<Vec<(String, bool)>>> {
	let shown = Arc::<Mutex<Vec<(String, bool)>>>::default();
	let recorded = shown.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(event) = routes.next().await {
			let live = !matches!(event.kind, RouteKind::End | RouteKind::Offline);
			let usable = live && event.announce.route.available();
			let prefix = event.announce.prefix.as_str().to_string();
			recorded.lock().unwrap().push((prefix, usable));
		}
	}));
	shown
}

/// Each direction of a single peer link carries one claim. Changing its cost keeps
/// the same announcement open until withdrawal or loss of the session.
#[test]
fn routed_announce_metrics() {
	memory::run(|| async {
		let net = Net::new();
		let a = clustered(&net, "a", &[]).await;
		let b = clustered(&net, "b", &[("a", 1)]).await;
		let left = a.origin.route("left", Default::default()).unwrap();
		let right = b.origin.route("live", Default::default()).unwrap();
		let mut at_b = b.origin.consume().routes();
		let mut at_a = a.origin.consume().routes();
		let next = async |routes: &mut moq_net::origin::Routes, path: &str| {
			loop {
				let event = kio::clock::timeout(TIMEOUT, routes.next()).await.unwrap().unwrap();
				if event.announce.prefix.as_str() == path {
					break event.kind;
				}
			}
		};
		assert_eq!(next(&mut at_b, "left").await, RouteKind::Start);
		assert_eq!(next(&mut at_a, "live").await, RouteKind::Start);
		for relay in [&a, &b] {
			check_announces(relay, 0).await;
		}

		left.set_cost(2).unwrap();
		assert_eq!(next(&mut at_b, "left").await, RouteKind::Update);
		check_announces(&a, 0).await;

		left.withdraw();
		assert_eq!(next(&mut at_b, "left").await, RouteKind::End);
		check_announces(&a, 1).await;
		net.link_down("a", "b");
		// Losing the only hop marks the route unavailable before the offline debounce.
		assert_eq!(next(&mut at_a, "live").await, RouteKind::Update);
		assert_eq!(next(&mut at_a, "live").await, RouteKind::Offline);
		assert!(right.is_announced());
		check_announces(&b, 1).await;
	});
}

async fn check_announces(relay: &cluster::Cluster, ended: u64) {
	use axum::{body, http::Request};
	use tower_service::Service;

	let mut router = moq_relay::internal::Internal::new(Default::default(), relay.stats.clone()).routes();
	let request = Request::get("/metrics").body(body::Body::empty()).unwrap();
	let response = router.call(request).await.unwrap();
	assert!(response.status().is_success());
	let bytes = body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	let metrics = std::str::from_utf8(&bytes).unwrap();
	for (event, count) in [("started", 1), ("ended", ended)] {
		let line = format!(r#"moq_relay_announces_{event}_total{{tier="",role="publisher"}} {count}"#);
		assert!(metrics.lines().any(|row| row == line), "missing {line}\n{metrics}");
	}
	let (_, _, traffic) = relay
		.stats
		.snapshot()
		.traffic()
		.into_iter()
		.find(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
		.unwrap();
	assert_eq!(traffic.announced_bytes, 4 * (1 + ended));
}
