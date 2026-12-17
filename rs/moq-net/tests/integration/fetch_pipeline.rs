#![cfg(feature = "async")]

//! A fetch-only reader's first FETCH goes upstream with the request for the track's info
//! (TRACK on moq-lite, TRACK_STATUS on moq-transport) at every hop, rather than a round trip
//! after it. The fetched group still waits for that info before it is handed out; see
//! `model::resume`'s staged copies. On lite-07 the fetch is a bounded SUBSCRIBE, which reaches
//! the publisher as subscription demand until its info is answered, then as a fill.

use crate::WithMax as _;
use crate::support;
use moq_net::frame::Frame;
use support::AppendNext;
use support::AtStart;

use std::time::Duration;

use moq_net::{Error, Version};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);

const VERSIONS: &[&str] = &[
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-22",
	"moq-transport-23",
];

fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

async fn link(version: Version, from: &moq_net::origin::Producer, to: &moq_net::origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

/// What keeps the publisher and the hops to the reader up.
struct Held {
	_publisher: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	_links: Vec<MockPair>,
}

/// How the fetch reached the publisher before its info was answered: as a fill, or on
/// lite-07 as a bounded SUBSCRIBE, whose fill follows the info once the publisher's fill
/// handler, `Requests`, is known to serve the track.
enum Ask {
	Fill(moq_net::track::FillGroups),
	Subscribed(moq_net::track::Requests),
}

impl Ask {
	/// The fill for the fetched group, once the info is answered.
	async fn fill(self, version: &str) -> moq_net::track::FillGroups {
		match self {
			Self::Fill(fill) => fill,
			Self::Subscribed(requests) => kio::clock::timeout(TIMEOUT, requests.requested_fill())
				.await
				.unwrap_or_else(|_| panic!("{version}: the fill never followed the info"))
				.unwrap()
				.expect("a live track"),
		}
	}
}

/// A publisher whose track is requested on demand, so the test decides when its info goes
/// out; a reader `relays` hops away fetches its group 0. Returns the publisher's pending
/// request once the fetch reached it, before anything answered the info.
async fn fetch_ahead(
	version: &str,
	relays: u64,
) -> (
	moq_net::track::Request,
	Ask,
	kio::clock::sim::JoinHandle<Result<moq_net::group::Consumer, Error>>,
	Held,
) {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();

	let mut links = Vec::new();
	let mut upstream = publisher.clone();
	for hop in 0..=relays {
		let next = produce_origin(hop + 2);
		links.push(link(version, &upstream, &next).await);
		upstream = next;
	}
	let remote = kio::clock::timeout(TIMEOUT, upstream.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	let fetching = kio::clock::sim::spawn(async move { remote.track("video").unwrap().fetch_group(0, None).await });

	let mut request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("the info request arrives")
		.unwrap();
	let requests = request.requests();
	let ask = match version == "moq-lite-07".parse::<Version>().unwrap() {
		true => {
			while request.subscription().is_none() {
				kio::clock::timeout(TIMEOUT, request.subscription_changed())
					.await
					.unwrap_or_else(|_| panic!("{version}: the SUBSCRIBE waited for the info"));
			}
			Ask::Subscribed(requests)
		}
		false => Ask::Fill(
			kio::clock::timeout(TIMEOUT, requests.requested_fill())
				.await
				.unwrap_or_else(|_| panic!("{version}: the FETCH waited for the info"))
				.unwrap()
				.expect("a live track"),
		),
	};
	let held = Held {
		_publisher: publisher,
		_broadcast: broadcast,
		_links: links,
	};
	(request, ask, fetching, held)
}

/// The FETCH is on the wire before the info is answered, at every hop, and the group comes
/// back once it is.
#[kio::test]
async fn the_first_fetch_goes_out_with_the_info_request() {
	for version in VERSIONS {
		for relays in [0, 1] {
			let (request, ask, fetching, _held) = fetch_ahead(version, relays).await;
			let _track = request.accept(timed());
			let fill = ask.fill(version).await;
			let mut group = fill.accept(0, timed()).unwrap().expect("a fresh group");
			group
				.write_frame(Frame::new(group.at_start(), b"early".as_ref()))
				.unwrap();
			group.finish().unwrap();
			let mut fetched = kio::clock::timeout(TIMEOUT, fetching)
				.await
				.expect("the fetch resolves")
				.expect("fetch panicked")
				.unwrap_or_else(|err| panic!("{version}, {relays} relays: {err:?}"));
			let frame = kio::clock::timeout(TIMEOUT, fetched.read_frame())
				.await
				.expect("read timeout")
				.unwrap()
				.expect("a frame");
			assert_eq!(&frame.payload[..], b"early", "{version}, {relays} relays");
		}
	}
}

/// A refused info fails the fetch sent alongside it rather than leaving it waiting.
#[kio::test]
async fn a_refused_info_fails_the_fetch_sent_with_it() {
	for version in VERSIONS {
		for relays in [0, 1] {
			let (request, ask, fetching, _held) = fetch_ahead(version, relays).await;
			request.reject(Error::Stream(moq_net::StreamError::NotFound));
			let res = kio::clock::timeout(TIMEOUT, fetching)
				.await
				.unwrap_or_else(|_| panic!("{version}, {relays} relays: the fetch never ended"))
				.expect("fetch panicked");
			assert!(res.is_err(), "{version}, {relays} relays: fetched past a refused info");
			drop(ask);
		}
	}
}

/// At the origin, with no session: a bounded subscription joining after the origin already
/// asked the publisher for the track's info reaches the publisher before that info is
/// answered, as one joining first does. This is the handoff a lite-07 publisher session
/// relies on when a SUBSCRIBE lands behind its TRACK; the cases above cover the wire.
#[kio::test]
async fn a_subscription_behind_the_info_request_reaches_the_publisher() {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();
	let local = kio::clock::timeout(TIMEOUT, publisher.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();

	// The info request alone, as TRACK asks it.
	let _info = local.track("video").unwrap().info();
	let mut request = kio::clock::timeout(TIMEOUT, dynamic.requested_track())
		.await
		.expect("the info request arrives")
		.unwrap();
	assert!(request.subscription().is_none(), "nothing subscribed yet");

	// Then the bounded SUBSCRIBE sent with it, while the info is still unanswered.
	let _subscribing = local.track("video").unwrap().subscribe(
		moq_net::track::Subscription::default()
			.with_ranges([support::keys(0..1)])
			.with_max(None),
	);
	while request.subscription().is_none() {
		kio::clock::timeout(TIMEOUT, request.subscription_changed())
			.await
			.expect("the subscription waited for the info")
			.unwrap();
	}
}

/// How long a fetch-only reader `relays` hops from a publisher waits for its first fetched
/// group over links of `rtt`, counted from the fetch once the broadcast resolved.
async fn first_fetch(version: &str, relays: u64, rtt: Duration) -> Duration {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let group = track.append_next(b"frame".as_ref()).unwrap();
	group.finish().unwrap();

	let mut links = Vec::new();
	let mut upstream = publisher.clone();
	for hop in 0..=relays {
		let next = produce_origin(hop + 2);
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(upstream.consume());
		options.client_subscribe = Some(next.clone());
		options.latency = rtt / 2;
		links.push(connect_mock(options).await);
		upstream = next;
	}
	let remote = kio::clock::timeout(TIMEOUT, upstream.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	let start = kio::clock::now();
	let mut fetched = kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().fetch_group(0, None))
		.await
		.expect("fetch timeout")
		.unwrap_or_else(|err| panic!("{version}: {err:?}"));
	kio::clock::timeout(TIMEOUT, fetched.read_frame())
		.await
		.expect("read timeout")
		.unwrap()
		.expect("a frame");
	let elapsed = kio::clock::now() - start;
	drop((links, track, broadcast, publisher));
	elapsed
}

/// The first fetch costs one round trip per hop, not the two of asking for the track's info
/// first: the info and the fetch travel together.
#[kio::test]
async fn the_first_fetch_takes_one_round_trip_per_hop() {
	const RTT: Duration = Duration::from_millis(100);
	for version in VERSIONS {
		for relays in [0, 1, 2] {
			let elapsed = first_fetch(version, relays, RTT).await;
			let hops = u32::try_from(relays + 1).unwrap();
			assert!(elapsed <= RTT * hops, "{version}, {relays} relays: {elapsed:?}");
		}
	}
}
