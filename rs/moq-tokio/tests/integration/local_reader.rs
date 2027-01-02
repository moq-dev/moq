//! An in-process reader of a published track, such as a recorder of the publisher's own
//! broadcast, wants the track but claims none of a connection's bandwidth: only the
//! subscriptions a connection serves activate a reservation on its allocator.

use std::{net::SocketAddr, time::Duration};

use moq_net::bandwidth::{self, Allocator, Consumer, Rate};
use moq_net::{Version, track};
use moq_tokio::quic::driver::{self, sim::Network};
use moq_tokio::quic::web;

use super::sim::{endpoint, origin_producer, spawn, tls};

const RELAY: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1)), 443);
const PUBLISHER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)), 4433);

/// The connection's estimate, fixed so every slice is exact.
const ESTIMATE: Rate = Rate::from_mbps(2);
/// Each track's ceiling, above the estimate so the division alone sets each slice.
const CEILING: Rate = Rate::from_mbps(4);
/// KBR probes, leaving 20% of the estimate for overhead and bursts.
const BUDGET: Rate = Rate::from_kbps(1_600);
/// Each of two demanded tracks' even split of [`BUDGET`].
const HALF: Rate = Rate::from_kbps(800);

#[test]
fn a_local_reader_claims_no_bandwidth() {
	for version in ["moq-lite-06", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		kio::clock::sim::run(async move {
			kio::clock::timeout(Duration::from_secs(30), run(version))
				.await
				.unwrap_or_else(|_| panic!("{version}: the slices never settled"));
		});
	}
}

async fn run(version: Version) {
	let network = Network::new(1);
	let (server_config, client_config) = tls(version.alpn());

	let publisher = origin_producer();
	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let watched = broadcast
		.broadcast()
		.create_track("watched", track::Info::default())
		.unwrap();
	let recorded = broadcast
		.broadcast()
		.create_track("recorded", track::Info::default())
		.unwrap();
	broadcast.announce().unwrap();

	let estimate = bandwidth::Producer::new();
	estimate.set(Some(ESTIMATE)).unwrap();
	let allocator = Allocator::new(estimate.consume());

	let server =
		driver::endpoint::Endpoint::new(endpoint(1, 1).with_server(server_config), network.bind(RELAY)).unwrap();
	let client = driver::endpoint::Endpoint::new(endpoint(1, 2), network.bind(PUBLISHER)).unwrap();
	let relay = origin_producer();
	let accept = async {
		let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let (session, driver) = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(relay.clone())
			.accept(kio::clock::now(), web::Session::raw(conn))
			.await
			.unwrap();
		spawn(driver);
		session
	};
	let connect = async {
		let conn = client
			.connect(&client_config, RELAY, "localhost")
			.unwrap()
			.await
			.unwrap();
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(publisher.consume())
			.with_allocator(allocator.clone())
			.connect(kio::clock::now(), web::Session::raw(conn))
			.await
			.unwrap();
		spawn(driver);
		session
	};
	let (_relay_session, _session) = futures_util::future::join(accept, connect).await;

	let watched_share = allocator.reserve(&watched.demand(), CEILING);
	let recorded_share = allocator.reserve(&recorded.demand(), CEILING);

	// The recorder reads its own broadcast through the publisher's origin, in-process.
	let local = publisher.consume().request("live", None).await.unwrap();
	let _recorder = local.track("recorded").unwrap().subscribe(None).await.unwrap();
	assert!(
		recorded.demand().wanted(),
		"{version}: the recorder still wants the track, so an on-demand encoder starts"
	);
	assert_eq!(
		watched_share.rate(),
		Some(BUDGET),
		"{version}: the recorder claims nothing from the other track"
	);

	// A viewer on the relay reads the watched track over the connection, and takes it all.
	let remote = relay.consume().request("live", None).await.unwrap();
	let _viewer = remote.track("watched").unwrap().subscribe(None).await.unwrap();
	settle(watched_share.consume(), BUDGET).await;
	assert_eq!(
		recorded_share.rate(),
		Some(HALF),
		"{version}: the recorded track reads what it would get back"
	);

	// The relay reads the recorded track too, and the split happens.
	let _also = remote.track("recorded").unwrap().subscribe(None).await.unwrap();
	settle(watched_share.consume(), HALF).await;
	assert_eq!(recorded_share.rate(), Some(HALF), "{version}: an even split");
}

/// Wait until the slice reads `expected`.
async fn settle(mut slice: Consumer, expected: Rate) {
	while slice.peek() != Some(expected) {
		slice.changed().await.expect("the reservation stays open");
	}
}
