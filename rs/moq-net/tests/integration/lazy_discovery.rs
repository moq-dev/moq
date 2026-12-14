#![cfg(feature = "async")]

//! A client session asks its peer to announce only the prefixes its origin's readers
//! watch, keeps a request open while anything at or beneath it is watched, and lets
//! it go once nothing has been for a linger. A relay's link still asks for everything.
//! Lite-07 batches ready changes in one edit on the session's Announce Stream.

use std::time::Duration;

use moq_net::{Error, Prefixes, Version, origin};

use crate::support;
use support::harness::{MockConnectOptions, MockPair, connect_mock};

// Versions that mark where the initial set ends, so a synced read holds all of it.
const VERSIONS: &[&str] = &["moq-lite-05", "moq-lite-06", "moq-lite-07"];

/// Long enough, in virtual time, for anything in flight to reach the far side.
const SETTLE: Duration = Duration::from_millis(500);

/// Past the 2s an announce request outlives its last watcher.
const LINGERED: Duration = Duration::from_secs(3);

/// The first byte of a moq-lite ANNOUNCE stream.
const ANNOUNCE: u8 = 1;

/// The first byte of a lite-07 Announce Stream, and its ANNOUNCE_START and
/// ANNOUNCE_REQUEST messages.
const ANNOUNCE_STREAM: u8 = 3;
const ANNOUNCE_START: u64 = 0;
const ANNOUNCE_REQUEST: u64 = 5;

/// A lite-07 varint off the front of `buf`: as many leading ones as bytes follow.
fn varint(buf: &mut &[u8]) -> Option<u64> {
	let first = *buf.first()?;
	let more = first.leading_ones() as usize;
	let rest = buf.get(1..1 + more)?;
	let lead = match more {
		8 => 0,
		more => u64::from(first & (0xff >> (more + 1))),
	};
	let value = rest.iter().fold(lead, |value, byte| (value << 8) | u64::from(*byte));
	*buf = &buf[1 + more..];
	Some(value)
}

/// How many messages of `kind` `transport`'s side has sent on its lite-07 Announce Stream.
fn sent(transport: &support::mock::MockSession, kind: u64) -> usize {
	let mut count = 0;
	for stream in transport.uni_writes(ANNOUNCE_STREAM) {
		let mut buf = stream.as_slice();
		while let (Some(typ), Some(size)) = (varint(&mut buf), varint(&mut buf)) {
			let Some(rest) = buf.get(size as usize..) else {
				break;
			};
			buf = rest;
			count += usize::from(typ == kind);
		}
	}
	count
}

/// How many requests `transport`'s side has made of its peer: the announce streams it
/// opened, or on lite-07 the edits it sent on its one Announce Stream.
fn requests(transport: &support::mock::MockSession) -> usize {
	let streams = (transport.bidi_types().into_iter())
		.filter(|kind| *kind == ANNOUNCE)
		.count();
	streams + sent(transport, ANNOUNCE_REQUEST)
}

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A server publishing `a/x` and `b/y`, and a client fed into `subscriber` asking
/// only about what its readers watch.
struct Lazy {
	subscriber: origin::Producer,
	pair: MockPair,
	_broadcasts: Vec<moq_net::origin::Route>,
}

impl Lazy {
	async fn new(version: &str) -> Self {
		Self::with(version, produce_origin(2)).await
	}

	async fn with(version: &str, subscriber: origin::Producer) -> Self {
		let publisher = produce_origin(1);
		let broadcasts = ["a/x", "b/y"]
			.into_iter()
			.map(|path| {
				let broadcast = publisher.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
				broadcast.announce().unwrap();
				broadcast
			})
			.collect();

		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		options.client_discovers_all = false;
		let pair = connect_mock(options).await;
		kio::clock::sleep(SETTLE).await;
		Self {
			subscriber,
			pair,
			_broadcasts: broadcasts,
		}
	}

	/// How many announce requests the client has made.
	fn requests(&self) -> usize {
		requests(&self.pair.client_transport)
	}

	/// Watch everything under `prefix`.
	fn watch(&self, prefix: &str) -> origin::Routes {
		self.subscriber
			.consume()
			.scope(prefix, &Prefixes::all())
			.unwrap()
			.routes()
	}

	/// Inspect the current table without running discovery for the observation itself:
	/// whether a route sits at exactly `path`.
	async fn routes(&self, path: &str) -> bool {
		let consumer = self.subscriber.consume().scope(path, &Prefixes::all()).unwrap();
		let mut announced = consumer.routes();
		std::iter::from_fn(|| announced.try_next())
			.any(|event| event.kind == origin::RouteKind::Start && event.announce.prefix.is_empty())
	}
}

/// Read until the stream syncs, returning the prefixes it then holds.
async fn synced(announced: &mut origin::Routes) -> Vec<String> {
	let mut seen = Vec::new();
	while !announced.poll_synced(&kio::Waiter::noop()).is_ready() {
		let event = kio::clock::timeout(SETTLE, announced.next())
			.await
			.expect("synced in time")
			.expect("the stream stays open");
		match event {
			origin::RouteEvent {
				kind: origin::RouteKind::Start | origin::RouteKind::Restart,
				announce,
				..
			} => seen.push(announce.prefix.to_string()),
			origin::RouteEvent {
				kind: origin::RouteKind::End | origin::RouteKind::Offline,
				announce,
				..
			} => seen.retain(|prefix| *prefix != announce.prefix.as_str()),
			origin::RouteEvent {
				kind: origin::RouteKind::Update,
				..
			} => {}
			other => panic!("unexpected route event {other:?}"),
		}
	}
	seen.sort();
	seen
}

/// Nothing watched, nothing asked: the peer's broadcasts stay undiscovered.
#[kio::test]
async fn asks_nothing_until_watched() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		assert_eq!(lazy.requests(), 0, "{version}");
		assert!(!lazy.routes("a/x").await, "{version}");
	}
}

/// A watch asks about its own prefix and nothing else.
#[kio::test]
async fn asks_only_about_the_watched_prefix() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut watch = lazy.watch("a");
		assert_eq!(synced(&mut watch).await, ["x"], "{version}");
		assert_eq!(lazy.requests(), 1, "{version}");
		assert!(lazy.routes("a/x").await, "{version}");
		assert!(!lazy.routes("b/y").await, "{version}");
	}
}

/// A watch made before the session exists is asked about once it connects.
#[kio::test]
async fn a_new_session_asks_about_existing_watches() {
	let subscriber = produce_origin(2);
	let mut watch = subscriber.consume().scope("b", &Prefixes::all()).unwrap().routes();
	let lazy = Lazy::with("moq-lite-07", subscriber).await;
	assert_eq!(synced(&mut watch).await, ["y"]);
	assert_eq!(lazy.requests(), 1);
	assert!(!lazy.routes("a/x").await);
}

/// Sibling interests in the same poll share a round trip.
#[kio::test]
async fn lite07_batches_ready_watches() {
	let lazy = Lazy::new("moq-lite-07").await;
	let mut a = lazy.watch("a");
	let mut b = lazy.watch("b");
	assert_eq!(synced(&mut a).await, ["x"]);
	assert_eq!(synced(&mut b).await, ["y"]);
	assert_eq!(lazy.requests(), 1);
}

/// The request outlives its last watcher by the linger, then closes and retracts.
#[kio::test]
async fn lingers_after_the_last_watcher() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut watch = lazy.watch("a");
		synced(&mut watch).await;
		drop(watch);

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(lazy.routes("a/x").await, "{version}: still lingering");

		// Watched again within the linger: the same request carries on.
		let again = lazy.watch("a");
		kio::clock::sleep(LINGERED).await;
		assert!(lazy.routes("a/x").await, "{version}: rewatched");
		assert_eq!(lazy.requests(), 1, "{version}");

		drop(again);
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("a/x").await, "{version}: closed");
	}
}

/// A narrower watch rides an open broader request, which stays open while it does.
#[kio::test]
async fn a_narrower_watch_rides_the_broader_request() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut root = lazy.watch("");
		assert_eq!(synced(&mut root).await, ["a/x", "b/y"], "{version}");
		let mut narrower = lazy.watch("a");
		assert_eq!(synced(&mut narrower).await, ["x"], "{version}");
		assert_eq!(lazy.requests(), 1, "{version}");

		drop(root);
		kio::clock::sleep(LINGERED).await;
		assert_eq!(lazy.requests(), 1, "{version}: nothing reopened");
		assert!(lazy.routes("a/x").await, "{version}");
		assert!(narrower.try_next().is_none(), "{version}: nothing retracted");
	}
}

/// A narrower request open before a broader one stays until the broader one goes.
#[kio::test]
async fn a_broader_request_holds_the_narrower_open() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut narrower = lazy.watch("a");
		synced(&mut narrower).await;
		let mut root = lazy.watch("");
		assert_eq!(synced(&mut root).await, ["a/x", "b/y"], "{version}");
		assert_eq!(lazy.requests(), 2, "{version}");

		drop(narrower);
		kio::clock::sleep(LINGERED).await;
		assert!(root.try_next().is_none(), "{version}: nothing retracted");

		// The broader request lingers out, then the narrower one it held does.
		drop(root);
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("b/y").await, "{version}");
		assert!(lazy.routes("a/x").await, "{version}");
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("a/x").await, "{version}");
	}
}

/// A narrower request still lingering when a broader one opens is held like one still
/// watched, rather than lingering out on its own timer.
#[kio::test]
async fn a_broader_request_holds_a_lingering_narrower_open() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut narrower = lazy.watch("a");
		synced(&mut narrower).await;
		drop(narrower);

		kio::clock::sleep(Duration::from_secs(1)).await;
		let mut root = lazy.watch("");
		assert_eq!(synced(&mut root).await, ["a/x", "b/y"], "{version}");
		assert_eq!(lazy.requests(), 2, "{version}");

		// Past the narrower request's own linger: it is held, not closed.
		kio::clock::sleep(LINGERED).await;
		assert!(root.try_next().is_none(), "{version}: nothing retracted");

		// The broader request lingers out, then the narrower one it held does.
		drop(root);
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("b/y").await, "{version}");
		assert!(lazy.routes("a/x").await, "{version}");
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("a/x").await, "{version}");
	}
}

/// Lite-07 swaps a narrower request for a broader one, and back, in one edit each. Both
/// ends drop what the removed prefix covered at the edit's answer and the peer tells it
/// again under the added one, so a reader never sees the claim both sets cover retracted,
/// and the narrowing drops only what it uncovers.
#[kio::test]
async fn a_swap_edit_retracts_nothing_both_sets_cover() {
	let lazy = Lazy::new("moq-lite-07").await;
	let server = &lazy.pair.server_transport;
	let mut narrower = lazy.watch("a");
	assert_eq!(synced(&mut narrower).await, ["x"]);
	assert_eq!(lazy.requests(), 1);
	assert_eq!(sent(server, ANNOUNCE_START), 1);

	let mut root = lazy.watch("");
	assert_eq!(synced(&mut root).await, ["a/x", "b/y"]);
	assert_eq!(lazy.requests(), 2, "one edit swaps the narrower prefix for the broader");
	assert_eq!(sent(server, ANNOUNCE_START), 3, "a/x is told again, and b/y is new");
	assert!(narrower.try_next().is_none(), "nothing retracted");

	// The broader request holds the narrower one open, and lingers out first.
	drop(narrower);
	kio::clock::sleep(LINGERED).await;
	assert!(root.try_next().is_none(), "nothing retracted");
	drop(root);
	kio::clock::sleep(LINGERED).await;
	assert_eq!(lazy.requests(), 3, "one edit swaps back");
	assert!(!lazy.routes("b/y").await);
	assert!(lazy.routes("a/x").await);
	assert_eq!(sent(server, ANNOUNCE_START), 4, "a/x is told again");
	assert_eq!(lazy.pair.client_transport.close_reason(), None);
	assert_eq!(server.close_reason(), None);
}

/// A broadcast resolved through a discovered route keeps it discovered after the
/// listing that found it closes.
#[kio::test]
async fn a_resolved_broadcast_keeps_its_route() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let mut watch = lazy.watch("a");
		synced(&mut watch).await;
		let broadcast = lazy.subscriber.consume().request("a/x", None).await.unwrap();
		drop(watch);

		kio::clock::sleep(LINGERED).await;
		assert!(lazy.routes("a/x").await, "{version}");
		assert!(!lazy.routes("b/y").await, "{version}");

		drop(broadcast);
	}
}

/// Waiting on a path asks about it.
#[kio::test]
async fn waiting_on_a_path_asks_about_it() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let consumer = lazy.subscriber.consume();
		kio::clock::timeout(SETTLE, consumer.follow("a/x", None).unwrap().available())
			.await
			.expect("routed in time")
			.unwrap()
			.unwrap();
		let mut followed = consumer.follow("b/y", None).unwrap();
		kio::clock::timeout(SETTLE, followed.available())
			.await
			.expect("announced in time")
			.unwrap()
			.unwrap();
		assert_eq!(lazy.requests(), 2, "{version}");
	}
}

/// A relay's link asks for everything, watched or not, so discovery never narrows
/// what a relay learns.
#[kio::test]
async fn a_relay_link_asks_for_everything() {
	for version in VERSIONS {
		for upstream in [false, true] {
			let relay = produce_origin(2);
			let link = match upstream {
				true => relay.clone().with_link(moq_net::origin::Link::Upstream),
				false => relay.clone().with_link(moq_net::origin::Link::Peer),
			};
			let lazy = Lazy::with(version, link).await;
			assert_eq!(lazy.requests(), 1, "{version}");
			// Read through a plain handle: one taken from an upstream link hides its routes.
			for path in ["a/x", "b/y"] {
				relay.consume().request(path, None).await.unwrap();
			}
		}
	}
}

/// A server asks a client for everything it may, so a relay ingests what clients publish.
#[kio::test]
async fn a_server_asks_for_everything() {
	for version in VERSIONS {
		let publisher = produce_origin(1);
		let broadcast = publisher.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		let relay = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(relay.clone());
		let _pair = connect_mock(options).await;
		kio::clock::sleep(SETTLE).await;
		relay.consume().request("a/x", None).await.unwrap();
	}
}

/// Serving the peer's own request is no local reader: a client publishing and
/// consuming through one origin still asks about only what its readers watch.
#[kio::test]
async fn serving_the_peer_asks_nothing() {
	for version in VERSIONS {
		let local = produce_origin(2);
		let remote = produce_origin(1);
		let broadcast = remote.route("a/x", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_publish = Some(local.consume());
		options.client_subscribe = Some(local.clone());
		options.client_discovers_all = false;
		options.server_publish = Some(remote.consume());
		options.server_subscribe = Some(remote.clone());
		let pair = connect_mock(options).await;
		kio::clock::sleep(SETTLE).await;

		assert_eq!(requests(&pair.client_transport), 0, "{version}");
		// An application request is a reader, unlike the peer's serving view.
		let _read = local.consume().request("a/x", None).await.unwrap();
		assert_eq!(
			requests(&pair.client_transport),
			1,
			"{version}: only the application request starts discovery"
		);
	}
}

/// Resolving a path owns the discovery that makes the peer's announcement visible.
#[kio::test]
async fn requesting_an_unwatched_path_discovers_its_identity() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		assert_eq!(lazy.requests(), 0, "{version}");
		let broadcast = lazy
			.subscriber
			.consume()
			.request("a/x", None)
			.await
			.expect("request discovers the announced identity without a separate watcher");
		assert_eq!(broadcast.info().path.as_str(), "a/x");
		assert_eq!(lazy.requests(), 1, "{version}");
	}
}

/// Absence is answered by the peer's sync boundary, without a timer in resolution.
#[kio::test]
async fn an_unwatched_missing_path_is_unroutable_after_sync() {
	for version in VERSIONS {
		let lazy = Lazy::new(version).await;
		let result = kio::clock::timeout(SETTLE, lazy.subscriber.consume().request("missing", None))
			.await
			.expect("the peer synced");
		assert!(
			matches!(result, Err(Error::Stream(moq_net::StreamError::Unroutable))),
			"{version}"
		);
		assert_eq!(lazy.requests(), 1, "{version}");
		let broadcast = lazy.subscriber.consume().request("a/x", None).await.unwrap();
		kio::clock::sleep(LINGERED).await;
		assert!(
			lazy.routes("a/x").await,
			"{version}: request ownership keeps discovery alive"
		);
		drop(broadcast);
		kio::clock::sleep(LINGERED).await;
		assert!(
			!lazy.routes("a/x").await,
			"{version}: dropping the last reader releases discovery"
		);
	}
}

/// Every moq-transport draft. These read what arrived once everything in flight has.
const IETF: &[&str] = &["moq-transport-18", "moq-transport-22", "moq-transport-23"];

/// Apply what `announced` reports once everything in flight has arrived to `held`, and
/// say whether any of it ended a prefix.
async fn settled(announced: &mut origin::Routes, held: &mut Vec<String>) -> bool {
	kio::clock::sleep(SETTLE).await;
	let mut ended = false;
	while let Some(event) = announced.try_next() {
		match event {
			origin::RouteEvent {
				kind: origin::RouteKind::Start | origin::RouteKind::Restart,
				announce,
				..
			} => held.push(announce.prefix.to_string()),
			origin::RouteEvent {
				kind: origin::RouteKind::End | origin::RouteKind::Offline,
				announce,
				..
			} => {
				ended = true;
				held.retain(|prefix| *prefix != announce.prefix.as_str())
			}
			origin::RouteEvent {
				kind: origin::RouteKind::Update,
				..
			} => {}
			other => panic!("unexpected route event {other:?}"),
		}
	}
	held.sort();
	held.dedup();
	ended
}

/// Nothing watched, nothing asked: the peer's broadcasts stay undiscovered.
#[kio::test]
async fn ietf_asks_nothing_until_watched() {
	for version in IETF {
		let lazy = Lazy::new(version).await;
		assert!(!lazy.routes("a/x").await, "{version}");
	}
}

/// A watch asks about its own prefix and nothing else.
#[kio::test]
async fn ietf_asks_only_about_the_watched_prefix() {
	for version in IETF {
		let lazy = Lazy::new(version).await;
		let mut watch = lazy.watch("a");
		let mut held = Vec::new();
		settled(&mut watch, &mut held).await;
		assert_eq!(held, ["x"], "{version}");
		assert!(lazy.routes("a/x").await, "{version}");
		assert!(!lazy.routes("b/y").await, "{version}");
	}
}

/// The request outlives its last watcher by the linger, then ends, and what it reported
/// goes with it.
#[kio::test]
async fn ietf_lingers_after_the_last_watcher() {
	for version in IETF {
		let lazy = Lazy::new(version).await;
		let mut watch = lazy.watch("a");
		settled(&mut watch, &mut Vec::new()).await;
		drop(watch);

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(lazy.routes("a/x").await, "{version}: still lingering");

		let again = lazy.watch("a");
		kio::clock::sleep(LINGERED).await;
		assert!(lazy.routes("a/x").await, "{version}: rewatched");

		drop(again);
		kio::clock::sleep(LINGERED).await;
		assert!(!lazy.routes("a/x").await, "{version}: ended");
	}
}

/// Exclusive discovery ends the narrow request before opening its replacement.
/// The broader request restores the route and keeps serving the narrow watch.
#[kio::test]
async fn ietf_a_broader_watch_replaces_the_narrower_request() {
	for version in IETF {
		let lazy = Lazy::new(version).await;
		let mut narrower = lazy.watch("a");
		let mut held = Vec::new();
		settled(&mut narrower, &mut held).await;
		assert_eq!(held, ["x"], "{version}");

		let mut root = lazy.watch("");
		let mut all = Vec::new();
		settled(&mut root, &mut all).await;
		assert_eq!(all, ["a/x", "b/y"], "{version}");
		assert!(
			settled(&mut narrower, &mut held).await,
			"{version}: narrow request stayed open"
		);
		assert_eq!(held, ["x"], "{version}: replacement did not restore the route");

		drop(root);
		kio::clock::sleep(LINGERED).await;
		assert!(lazy.routes("a/x").await, "{version}: the narrower watch still holds it");
		assert!(
			!settled(&mut narrower, &mut held).await,
			"{version}: retracted {held:?}"
		);

		drop(narrower);
		kio::clock::sleep(LINGERED * 2).await;
		assert!(!lazy.routes("a/x").await, "{version}");
		assert!(!lazy.routes("b/y").await, "{version}");
	}
}

/// Waiting on a path asks about it.
#[kio::test]
async fn ietf_waiting_on_a_path_asks_about_it() {
	for version in IETF {
		let lazy = Lazy::new(version).await;
		let consumer = lazy.subscriber.consume();
		kio::clock::timeout(SETTLE, consumer.follow("a/x", None).unwrap().available())
			.await
			.expect("routed in time")
			.unwrap()
			.unwrap();
		assert!(!lazy.routes("b/y").await, "{version}");
	}
}

/// A relay's link still asks for everything it may.
#[kio::test]
async fn ietf_a_relay_link_asks_for_everything() {
	for version in IETF {
		let relay = produce_origin(2);
		let _lazy = Lazy::with(version, relay.clone().with_link(moq_net::origin::Link::Peer)).await;
		for path in ["a/x", "b/y"] {
			relay.consume().request(path, None).await.unwrap();
		}
	}
}
