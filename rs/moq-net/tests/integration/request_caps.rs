#![cfg(feature = "async")]

//! A server bounds what one client can make it hold: stream flow control bounds its
//! requests, and a client past [`moq_net::session::Limits::announces`] loses the session
//! with TOO_MANY_REQUESTS. Credit is granted back as requests close, so a client that keeps
//! opening and closing requests never stalls.

use crate::support;

use std::time::Duration;

use moq_net::{Version, session::Limits, track::Subscription};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A moq-transport draft and the lite draft production runs.
const VERSIONS: [&str; 2] = ["moq-transport-18", "moq-lite-06"];

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A server publishing `bcast` with `tracks`, and a client subscribed to its origin.
struct Setup {
	client: moq_net::origin::Producer,
	_server: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	tracks: Vec<moq_net::track::Producer>,
	_pair: MockPair,
}

async fn setup(version: &str, limits: Limits, tracks: usize) -> Setup {
	let version: Version = version.parse().unwrap();
	let server = produce_origin(1);
	let client = produce_origin(2);

	let broadcast = server.route("bcast", moq_net::origin::RouteOptions::hidden()).unwrap();
	let tracks = (0..tracks)
		.map(|i| broadcast.broadcast().create_track(format!("t{i}"), None).unwrap())
		.collect();
	broadcast.announce().unwrap();

	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(server.consume());
	options.client_subscribe = Some(client.clone());
	options.server_limits = Some(limits);
	let pair = connect_mock(options).await;

	Setup {
		client,
		_server: server,
		_broadcast: broadcast,
		tracks,
		_pair: pair,
	}
}

fn limits(announces: usize) -> Limits {
	let mut limits = Limits::default();
	limits.announces = announces;
	limits
}

/// Many more requests than the stream credit admits at once, opened and closed in turn, all
/// succeed: each one that closes is granted back.
#[kio::test]
async fn closed_requests_are_granted_back() {
	const ROUNDS: usize = 64;

	for version in VERSIONS {
		let setup = setup(version, limits(0), ROUNDS).await;
		let broadcast = kio::clock::timeout(
			TIMEOUT,
			setup.client.consume().follow("bcast", None).unwrap().available(),
		)
		.await
		.expect("announce timeout")
		.unwrap()
		.unwrap();

		for round in 0..ROUNDS {
			let track = broadcast.track(&format!("t{round}")).unwrap();
			let subscriber = kio::clock::timeout(TIMEOUT, track.subscribe(None))
				.await
				.unwrap_or_else(|_| panic!("{version}: round {round} stalled"))
				.unwrap_or_else(|err| panic!("{version}: round {round} refused: {err}"));
			drop(subscriber);
			drop(track);

			// Wait for the server to see it end, so the next round is a fresh request.
			let published = &setup.tracks[round];
			kio::clock::timeout(TIMEOUT, crate::support::unwanted(published.demand()))
				.await
				.unwrap_or_else(|_| panic!("{version}: round {round} never ended"))
				.unwrap();
		}
	}
}

/// With no subscription cap, a client asking for more subscriptions than the server admits
/// still holds no more than the stream credit at once. The rest wait rather than close the
/// session.
#[kio::test]
async fn flow_control_bounds_the_subscriptions_a_peer_holds() {
	// 8 bidi streams toward the server.
	const BOUND: usize = 8;
	const TRACKS: usize = 3 * BOUND;

	for version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let server = produce_origin(1);
		let client = produce_origin(2);
		let broadcast = server.route("bcast", moq_net::origin::RouteOptions::hidden()).unwrap();
		let tracks: Vec<_> = (0..TRACKS)
			.map(|i| broadcast.broadcast().create_track(format!("t{i}"), None).unwrap())
			.collect();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_bi_streams = Some(BOUND);
		options.server_publish = Some(server.consume());
		options.client_subscribe = Some(client.clone());
		options.server_limits = Some(limits(0));
		let pair = connect_mock(options).await;

		let remote = kio::clock::timeout(TIMEOUT, client.consume().follow("bcast", None).unwrap().available())
			.await
			.expect("announce timeout")
			.unwrap()
			.unwrap();
		let subscribing: Vec<_> = (0..TRACKS)
			.map(|i| {
				let track = remote.track(&format!("t{i}")).unwrap();
				kio::clock::sim::spawn(async move {
					let _subscriber = track.subscribe(None).await;
					std::future::pending::<()>().await
				})
			})
			.collect();
		kio::clock::sleep(Duration::from_secs(1)).await;

		let held = tracks.iter().filter(|track| track.demand().wanted()).count();
		assert!(held > 0, "{version}: nothing was subscribed");
		assert!(held <= BOUND, "{version}: the server holds {held} subscriptions");
		assert!(
			kio::clock::timeout(Duration::from_millis(100), pair.client.closed())
				.await
				.is_err(),
			"{version}: the session closed"
		);
		for task in subscribing {
			task.abort();
		}
	}
}

/// A broadcast announced past the cap closes the session with TOO_MANY_REQUESTS.
#[kio::test]
async fn an_announce_past_the_cap_closes_the_session() {
	for version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let client = produce_origin(1);
		let server = produce_origin(2);
		let a = client.route("a", moq_net::origin::RouteOptions::hidden()).unwrap();
		let b = client.route("b", moq_net::origin::RouteOptions::hidden()).unwrap();
		a.announce().unwrap();
		b.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.client_publish = Some(client.consume());
		options.server_subscribe = Some(server.clone());
		options.server_limits = Some(limits(1));
		let pair = connect_mock(options).await;

		let err = kio::clock::timeout(TIMEOUT, pair.client.closed())
			.await
			.unwrap_or_else(|_| panic!("{version}: the session stayed open"));
		assert!(
			matches!(err, moq_net::Error::Session(moq_net::SessionError::TooManyRequests)),
			"{version}: closed with {err}"
		);
	}
}

/// A claim filed at two exact paths takes a slot at each, gives both back as it ends, and past
/// the cap closes the session.
#[kio::test]
async fn a_claim_takes_a_slot_at_each_exact_path() {
	for version in ["moq-lite-05", "moq-lite-06", "moq-lite-07", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		for cap in [2, 1] {
			let client = produce_origin(1);
			let server = produce_origin(2);
			let paths = ["r", "r/x/1", "r/x/2"].map(|path| moq_net::Path::new(path).unwrap());
			let mut options = MockConnectOptions::new(version);
			options.client_publish = Some(client.consume());
			options.server_subscribe = Some(server.scope_exact("", &paths).unwrap());
			options.server_limits = Some(limits(cap));
			let pair = connect_mock(options).await;

			for _ in 0..3 {
				let claim = client.claim("r/x", moq_net::origin::RouteOptions::default()).unwrap();
				kio::clock::sleep(Duration::from_secs(1)).await;
				drop(claim);
				kio::clock::sleep(Duration::from_secs(1)).await;
			}
			let closed = futures_util::FutureExt::now_or_never(pair.client.closed());
			match cap {
				2 => assert!(closed.is_none(), "{version}: closed with {closed:?}"),
				_ => assert!(
					matches!(
						closed,
						Some(moq_net::Error::Session(moq_net::SessionError::TooManyRequests))
					),
					"{version}: {closed:?}"
				),
			}
		}
	}
}

/// A grant moving from one claim to another moves the slots of the places they are filed at with
/// it, so one that fits the cap keeps the session, and one that brings back more closes it.
#[kio::test]
async fn a_rotated_grant_moves_slots_between_claims() {
	for version in [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
	] {
		let version: Version = version.parse().unwrap();
		let client = produce_origin(1);
		let server = produce_origin(2);
		// The peer is asked for `a` and `b` apart, on a stream each before moq-lite-07.
		let paths = ["a", "a/x/1", "a/x/2", "b", "b/x/1", "b/x/2"].map(|path| moq_net::Path::new(path).unwrap());
		let mut options = MockConnectOptions::new(version);
		options.client_publish = Some(client.consume());
		options.server_subscribe = Some(server.scope_exact("", &paths).unwrap());
		// Two places for the claim the grant covers, and one for the claim it holds back.
		options.server_limits = Some(limits(3));
		let pair = connect_mock(options).await;
		let authorize = |prefixes: &[&str]| {
			let mut grant = moq_net::auth::Grant::default();
			grant.publish = (prefixes.iter())
				.map(|prefix| moq_net::Prefix::try_from(*prefix).unwrap())
				.collect();
			pair.server.auth().authorize(&grant);
		};
		authorize(&["a"]);
		let _claims = ["a/x", "b/x"].map(|path| {
			let options = moq_net::origin::RouteOptions::default();
			client.claim(path, options).unwrap()
		});
		kio::clock::sleep(Duration::from_secs(1)).await;

		// Back and forth, since which claim moves first is up to chance.
		for round in 0..16 {
			for granted in ["b", "a"] {
				authorize(&[granted]);
				kio::clock::sleep(Duration::from_secs(1)).await;
				let closed = futures_util::FutureExt::now_or_never(pair.client.closed());
				assert!(closed.is_none(), "{version}: round {round} closed with {closed:?}");
				let mut routes = server.consume().routes();
				let mut listed = Vec::new();
				while let Some(event) = futures_util::FutureExt::now_or_never(routes.next()).flatten() {
					listed.push(event.announce.prefix.to_string());
				}
				listed.sort();
				let expected = [1, 2].map(|place| format!("{granted}/x/{place}"));
				assert_eq!(listed, expected, "{version}: round {round}");
			}
		}

		authorize(&["a", "b"]);
		let err = kio::clock::timeout(TIMEOUT, pair.client.closed())
			.await
			.unwrap_or_else(|_| panic!("{version}: a grant past the cap kept the session"));
		assert!(
			matches!(err, moq_net::Error::Session(moq_net::SessionError::TooManyRequests)),
			"{version}: closed with {err}"
		);
	}
}

/// On moq-lite-07 a forwarding peer's route takes a slot as well as each claim under it,
/// so whatever a peer makes the route layer hold stays under the cap: here its route and
/// first claim fill it, and the second claim closes the session.
#[kio::test]
async fn a_lite07_claim_past_the_cap_closes_the_session() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let client = produce_origin(1);
	let server = produce_origin(2);
	let a = client.route("a", moq_net::origin::RouteOptions::hidden()).unwrap();
	let b = client.route("b", moq_net::origin::RouteOptions::hidden()).unwrap();
	a.announce().unwrap();
	b.announce().unwrap();

	let [client, server] = [client, server].map(|node| node.with_link(moq_net::origin::Link::Peer));
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(client.consume());
	options.client_subscribe = Some(client.clone());
	options.server_publish = Some(server.consume());
	options.server_subscribe = Some(server.clone());
	options.server_limits = Some(limits(2));
	let pair = connect_mock(options).await;

	let err = kio::clock::timeout(TIMEOUT, pair.client.closed())
		.await
		.expect("the session stayed open");
	assert!(
		matches!(err, moq_net::Error::Session(moq_net::SessionError::TooManyRequests)),
		"closed with {err}"
	);
}

/// `count` ranges of one group each, none adjacent and all ahead of the live edge, so the
/// subscription stays open listing every one.
fn listing(count: u64) -> Subscription {
	Subscription::default().with_ranges((1..=count).map(|i| support::keys(i * 10..i * 10 + 1)))
}

/// Read until the subscription ends, which must be with `NOT_SUPPORTED`.
async fn refused(reader: moq_net::Result<moq_net::track::Subscriber>) {
	// The refusal may beat the track's info, which the subscribe waits for.
	let err = match reader {
		Ok(mut reader) => kio::clock::timeout(TIMEOUT, reader.recv_group())
			.await
			.expect("the subscription stayed open")
			.err()
			.expect("the subscription was served"),
		Err(err) => err,
	};
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::NotSupported)),
		"refused with {err}"
	);
}

/// A session's subscriptions list up to [`Limits::ranges`] past the first of each. One that goes
/// over, at its SUBSCRIBE or an update, is refused alone, and what a subscription listed is
/// returned as it narrows or ends.
#[kio::test]
async fn a_subscription_past_the_range_cap_is_refused_alone() {
	let mut limits = Limits::default();
	limits.ranges = Some(4);
	let setup = setup("moq-lite-07", limits, 6).await;
	let broadcast = kio::clock::timeout(
		TIMEOUT,
		setup.client.consume().follow("bcast", None).unwrap().available(),
	)
	.await
	.expect("announce timeout")
	.unwrap()
	.unwrap();
	// Long enough for a message to reach the server.
	let settle = || kio::clock::sleep(Duration::from_millis(100));
	let subscribe = async |track: usize, ranges: u64| {
		let track = broadcast.track(&format!("t{track}")).unwrap();
		let reader = kio::clock::timeout(TIMEOUT, track.subscribe(listing(ranges)))
			.await
			.expect("subscribe timeout");
		settle().await;
		reader
	};

	// 3 of the 4, then 2 more: over.
	let mut first = subscribe(0, 4).await.unwrap();
	refused(subscribe(1, 3).await).await;
	// The refused one holds nothing, so exactly the last one fits, beside any that list one range.
	let mut second = subscribe(2, 2).await.unwrap();
	let mut single = subscribe(3, 1).await.unwrap();

	// Widening past the cap ends that subscription, and returns the range it held.
	second.update(listing(3)).unwrap();
	refused(Ok(second)).await;
	let mut third = subscribe(4, 2).await.unwrap();

	// Narrowing returns ranges to the others.
	first.update(listing(2)).unwrap();
	settle().await;
	third.update(listing(4)).unwrap();
	settle().await;

	// Every other subscription still reads, on the same session.
	for (track, reader) in [(0, &mut first), (3, &mut single), (4, &mut third)] {
		let mut group = support::LazyGroup::create(&setup.tracks[track], 10);
		group.write_frame(group.at_start(), b"x".as_slice()).unwrap();
		group.finish().unwrap();
		let read = kio::clock::timeout(TIMEOUT, reader.recv_group())
			.await
			.unwrap_or_else(|_| panic!("t{track} stalled"))
			.unwrap_or_else(|err| panic!("t{track} ended: {err}"));
		assert_eq!(read.expect("a group").start, 10);
	}

	// One more fits only once `first` ends.
	refused(subscribe(5, 2).await).await;
	drop(first);
	settle().await;
	subscribe(5, 2).await.unwrap();
}

over_a_link!(
	a_lite07_claim_past_the_cap_closes_the_session,
	a_subscription_past_the_range_cap_is_refused_alone,
);
