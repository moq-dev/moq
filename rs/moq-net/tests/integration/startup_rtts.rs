#![cfg(feature = "async")]

//! A client asks for what it wants in its first flight: a lite-07 endpoint's first
//! ANNOUNCE_REQUEST and an IETF SUBSCRIBE go out without waiting on the server's SETUP
//! or the AUTH_OK to the connection's own credential.

use std::time::Duration;

use moq_net::{Version, origin, track};

use crate::support;
use support::harness::{MockConnectOptions, connect_mock};
use support::lite07::{ANNOUNCE_REQUEST, sent};

const TIMEOUT: Duration = Duration::from_secs(5);
const RTT: Duration = Duration::from_millis(100);

fn spawn_origin() -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::default());
	support::harness::spawn(driver);
	producer
}

/// A lite-07 client's first ANNOUNCE_REQUEST goes out before the server's SETUP or its
/// AUTH_OK could arrive.
///
/// End to end, discovery still takes two round trips against a moq-net server, which reads
/// the request only once the client's AUTH_OK to its own credential arrives, 1.5 round
/// trips in.
#[kio::test]
async fn lite07_asks_in_the_first_flight() {
	let server = spawn_origin();
	let route = server.route("room", origin::RouteOptions::hidden()).unwrap();
	route.announce().unwrap();
	let client = spawn_origin();

	let start = kio::clock::now();
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.server_publish = Some(server.consume());
	options.client_subscribe = Some(client.clone());
	options.latency = RTT / 2;
	let pair = connect_mock(options).await;
	// Everything runs before the sim clock moves on, and the server's SETUP lands a round
	// trip in at the earliest.
	kio::clock::sleep((RTT * 3 / 4).saturating_sub(kio::clock::now() - start)).await;
	assert_eq!(
		sent(&pair.client_transport, ANNOUNCE_REQUEST),
		1,
		"not asked in the first flight"
	);
	kio::clock::timeout(TIMEOUT, client.consume().follow("room", None).unwrap().available())
		.await
		.expect("discovery stalled")
		.expect("the broadcast resolves")
		.unwrap();
}

/// An IETF client's SUBSCRIBE is answered one round trip after it is sent, even while the
/// server's SETUP is still in flight.
#[kio::test]
async fn ietf_subscribe_takes_one_round_trip() {
	for version in [
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let server = spawn_origin();
		let route = server.route("live/cam", origin::RouteOptions::hidden()).unwrap();
		let _track = route
			.broadcast()
			.create_track(
				"video",
				track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		route.announce().unwrap();

		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_publish = Some(server.consume());
		options.latency = RTT / 2;
		// Returns once the server accepted, while the server's SETUP is still on its way.
		let pair = connect_mock(options).await;
		let start = kio::clock::now();
		let remote = pair.client.consume_broadcast("live/cam").expect("direct consume");
		kio::clock::timeout(
			TIMEOUT,
			remote.track("video").unwrap().subscribe(track::Subscription::default()),
		)
		.await
		.expect("subscribe stalled")
		.expect("subscribe ok");
		let elapsed = kio::clock::now() - start;
		assert!(elapsed <= RTT, "{version}: subscribe took {elapsed:?}");
	}
}
