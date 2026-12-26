#![cfg(feature = "async")]

//! A client asks for what it wants in its first flight: a lite-07 endpoint's first
//! ANNOUNCE_REQUEST and an IETF SUBSCRIBE go out without waiting on the server's SETUP
//! or the AUTH_OK to the connection's own credential. Joining a stream that is already live
//! takes an exact number of round trips.

use std::time::Duration;

use moq_net::{Version, frame::Frame, origin, track};

use crate::support;
use support::AppendNext;
use support::harness::{MockConnectOptions, MockPair, connect_mock};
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

/// When a viewer reached each step of its startup, from opening the transport.
#[derive(Debug, PartialEq)]
struct Startup {
	connected: Duration,
	discovered: Duration,
	catalog: Duration,
	media: Duration,
}

/// A viewer that joined, still holding its session and subscriptions.
struct Viewer {
	startup: Startup,
	_origin: origin::Producer,
	_pair: MockPair,
	_tracks: [track::Subscriber; 2],
}

/// The first frame of the first group `name` delivers.
async fn first_frame(broadcast: &moq_net::broadcast::Consumer, name: &str) -> (track::Subscriber, Frame) {
	let mut track = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
	let mut group = track.recv_group().await.unwrap().expect("a live track");
	let frame = group.read_frame().await.unwrap().expect("a group with a frame");
	(track, frame)
}

/// Join `relay` the way a player does: ask for the broadcast before the session is up, read
/// its catalog, and only then subscribe to the media the catalog names.
async fn join(relay: &origin::Producer, version: Version) -> Viewer {
	let origin = spawn_origin();
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(origin.clone());
	options.client_discovers_all = false;
	options.latency = RTT / 2;

	let start = kio::clock::now();
	let elapsed = || kio::clock::now() - start;
	let connect = async {
		let pair = connect_mock(options).await;
		let mut grant = pair.client.auth().grant();
		while grant.read().is_none() {
			grant.changed().await.unwrap();
		}
		(pair, elapsed())
	};
	let watch = async {
		let mut follow = origin.consume().follow("live", None).unwrap();
		let broadcast = follow.available().await.unwrap().expect("the broadcast is live");
		let discovered = elapsed();
		let (catalog_track, catalog) = first_frame(&broadcast, "catalog.json").await;
		assert_eq!(catalog.payload.as_ref(), b"video");
		let catalog = elapsed();
		let (media_track, media) = first_frame(&broadcast, "video").await;
		assert_eq!(media.payload.as_ref(), b"live key", "not the live group");
		(discovered, catalog, elapsed(), [catalog_track, media_track])
	};
	let ((pair, connected), (discovered, catalog, media, tracks)) =
		kio::clock::timeout(TIMEOUT, async { futures_util::future::join(connect, watch).await })
			.await
			.expect("startup stalled");
	Viewer {
		startup: Startup {
			connected,
			discovered,
			catalog,
			media,
		},
		_origin: origin,
		_pair: pair,
		_tracks: tracks,
	}
}

/// A viewer joining a broadcast its relay already carries for another viewer pays an exact
/// number of round trips on its own link, and none on the relay's uplink: the relay serves
/// discovery from its table, and places the viewer's live joins by what its upstream already
/// answered the first viewer's.
#[kio::test]
async fn lite07_warm_join_through_a_relay() {
	const UPLINK: Duration = Duration::from_millis(30);
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = spawn_origin();
	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	// Retained long past the test, so an expired cache never explains a trip upstream.
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(Duration::from_secs(30));
	let catalog = route.broadcast().create_track("catalog.json", info.clone()).unwrap();
	catalog.append_next(b"video".to_vec()).unwrap().finish().unwrap();
	let video = route.broadcast().create_track("video", info).unwrap();
	video.append_next(b"past key".to_vec()).unwrap().finish().unwrap();
	// Nothing is written after this open group, so no later frame can stand in for it.
	let _live = video.append_next(b"live key".to_vec()).unwrap();
	route.announce().unwrap();

	let mut config = origin::Config::default();
	config.proxy = true;
	let (relay, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay.clone());
	options.latency = UPLINK / 2;
	let _uplink = connect_mock(options).await;

	let _watching = join(&relay, version).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(
		join(&relay, version).await.startup,
		Startup {
			connected: RTT,
			discovered: RTT * 2,
			catalog: RTT * 3,
			media: RTT * 4,
		}
	);
}

/// A viewer waiting for a track's first group plays it the moment it crosses the link, though its
/// max age moved while it waited: the publisher's one answer places the retuned join.
#[kio::test]
async fn lite07_a_join_retuned_before_the_first_group_starts_on_its_answer() {
	let publisher = spawn_origin();
	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(Duration::from_secs(30));
	let audio = route.broadcast().create_track("audio", info).unwrap();
	route.announce().unwrap();

	let viewer = spawn_origin();
	let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(viewer.clone());
	options.latency = RTT / 2;
	let _pair = connect_mock(options).await;
	let within = |millis| {
		track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: None,
			max: Some(Duration::from_millis(millis)),
		})])
	};
	kio::clock::timeout(TIMEOUT, async {
		let mut follow = viewer.consume().follow("live", None).unwrap();
		let broadcast = follow.available().await.unwrap().expect("the broadcast is live");
		let mut reader = broadcast
			.track("audio")
			.unwrap()
			.subscribe(within(10_000))
			.await
			.unwrap();
		kio::clock::sleep(RTT * 2).await;
		reader.update(within(10_140)).unwrap();
		kio::clock::sleep(RTT * 10).await;

		let published = kio::clock::now();
		let _live = audio.append_next(b"first".to_vec()).unwrap();
		let mut group = reader.recv_group().await.unwrap().expect("a live track");
		let frame = group.read_frame().await.unwrap().expect("a group with a frame");
		assert_eq!(frame.payload.as_ref(), b"first");
		assert_eq!(kio::clock::now() - published, RTT / 2);
	})
	.await
	.expect("startup stalled");
}

over_a_link!(
	lite07_asks_in_the_first_flight,
	lite07_warm_join_through_a_relay,
	lite07_a_join_retuned_before_the_first_group_starts_on_its_answer,
);
