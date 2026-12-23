#![cfg(feature = "async")]

//! A live join starts at the newest group through a relay whose publisher can't say which that
//! is: before lite-07 a SUBSCRIBE_START names only where the feed starts, which is as far back
//! as the max age reaches, so neither it nor the first group to land is the live edge.

use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{self, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin};

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Longer than every group, one per second, so the publisher's feed starts at group 0.
const MAX: Duration = Duration::from_secs(30);
const GROUPS: u64 = 10;

/// Every wire with a TRACK stream. Lite-07's SUBSCRIBE_START names the largest group itself.
const VERSIONS: [&str; 3] = ["moq-lite-05", "moq-lite-06", "moq-lite-07"];

/// The order the publisher's group streams reach the relay in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Landing {
	OldestFirst,
	NewestFirst,
}

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// The latest group, from which a viewer may fall [`MAX`] behind.
fn live() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(MAX),
	})])
}

fn oldest() -> Subscription {
	Subscription::default().with_ranges([Range::ALL])
}

/// A publisher on `version`, through `relays` relays on lite-07, to a viewer.
struct Chain {
	source: track::Producer,
	viewer: origin::Producer,
	/// The publisher's own link.
	upstream: MockPair,
	_hold: Vec<Box<dyn std::any::Any>>,
}

impl Chain {
	async fn new(version: &str, relays: u64) -> Self {
		Self::to(version, relays, "moq-lite-07").await
	}

	/// [`Self::new`], to a viewer on `last`.
	async fn to(version: &str, relays: u64, last: &str) -> Self {
		let publisher = origin(1);
		let mut relay = origin(2);
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		let upstream = connect_mock(options).await;
		let newest: Version = "moq-lite-07".parse().unwrap();
		let mut hold: Vec<Box<dyn std::any::Any>> = Vec::new();
		for hop in 1..=relays {
			let next = origin(2 + hop);
			let version = if hop == relays { last.parse().unwrap() } else { newest };
			hold.push(Box::new(peer(version, &relay, &next).await));
			hold.push(Box::new(std::mem::replace(&mut relay, next)));
		}
		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let info = track::Info::default()
			.with_timescale(Timescale::SECOND)
			.with_max_age(None);
		let source = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();
		hold.push(Box::new((publisher, route)));
		Self {
			source,
			viewer: relay,
			upstream,
			_hold: hold,
		}
	}

	fn append(&self, groups: std::ops::Range<u64>) {
		for key in groups {
			let time = Timestamp::new(key, Timescale::SECOND).unwrap();
			let group = self.source.append_group(Frame::new(time, &b"x"[..])).unwrap();
			group.finish().unwrap();
		}
	}

	async fn video(&self) -> track::Consumer {
		let consumer = self.viewer.consume();
		let remote = consumer.follow("live", None).unwrap().available().await;
		remote.unwrap().expect("the broadcast resolves").track("video").unwrap()
	}

	/// Deliver one held group stream: the publisher opens the newest group's first.
	fn land_one(&self, landing: Landing) {
		let wire = &self.upstream.server_transport;
		match landing {
			Landing::OldestFirst => drop(wire.release_newest_uni()),
			Landing::NewestFirst => wire.release_oldest_uni(),
		}
	}

	/// Deliver every group stream the publisher opens, one at a time in `landing`'s order.
	async fn land(&self, landing: Landing) {
		let wire = &self.upstream.server_transport;
		settle().await;
		while wire.held_unis() > 0 {
			self.land_one(landing);
			settle().await;
		}
	}
}

/// Let everything in flight arrive.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(5)).await;
}

/// Subscribe in the background, so a test can steer what the join waits on, and collect every
/// group received until the track goes quiet.
fn join(track: &track::Consumer, subscription: Subscription) -> impl Future<Output = BTreeSet<u64>> + use<> {
	let track = track.clone();
	let reading = kio::clock::sim::spawn(async move {
		let mut reader = track.subscribe(subscription).await.unwrap();
		let mut got = BTreeSet::new();
		while let Ok(group) = kio::clock::timeout(Duration::from_secs(1), reader.recv_group()).await {
			let Some(group) = group.unwrap() else { break };
			assert!(got.insert(group.start), "group {} delivered twice", group.start);
		}
		got
	});
	async {
		kio::clock::timeout(TIMEOUT, reading)
			.await
			.expect("the join hung")
			.unwrap()
	}
}

/// Every wire, relay count and landing order a join runs under.
fn cases() -> impl Iterator<Item = (&'static str, u64, Landing)> {
	VERSIONS.into_iter().flat_map(|version| {
		[1, 2].into_iter().flat_map(move |relays| {
			[Landing::OldestFirst, Landing::NewestFirst].map(move |landing| (version, relays, landing))
		})
	})
}

/// A viewer that asks for the track's info first, as one picking how to decode it does, joins
/// at the newest group, whichever group lands first: nothing older is sent.
#[kio::test]
async fn a_live_join_after_the_info_starts_at_the_newest_group() {
	let mut failures = Vec::new();
	for (version, relays, landing) in cases() {
		let chain = Chain::new(version, relays).await;
		chain.append(0..GROUPS);
		let track = chain.video().await;
		track.info().await.unwrap();
		chain.upstream.server_transport.hold_unis();
		let joined = join(&track, live());
		chain.land(landing).await;
		// Nothing newer comes, so the join settles on a quiet track too.
		let got = joined.await;
		if got != BTreeSet::from([GROUPS - 1]) {
			failures.push(format!("{version} relays={relays} {landing:?}: received {got:?}"));
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// The same join when the first groups, or all of them, beat the track's info to the relay.
#[kio::test]
async fn a_live_join_before_the_info_starts_at_the_newest_group() {
	let mut failures = Vec::new();
	for ((version, relays, landing), ahead) in cases().flat_map(|case| [1, GROUPS].map(|ahead| (case, ahead))) {
		let chain = Chain::new(version, relays).await;
		chain.append(0..GROUPS);
		let track = chain.video().await;
		let wire = &chain.upstream;
		wire.client_transport.hold_bidis();
		wire.server_transport.hold_unis();
		let joined = join(&track, live());
		settle().await;
		// The TRACK opened first, so everything but it reaches the publisher.
		while wire.client_transport.held_bidis() > 1 {
			wire.client_transport.release_newest_bidi();
		}
		settle().await;
		for _ in 0..ahead {
			chain.land_one(landing);
			settle().await;
		}
		wire.client_transport.release_bidis();
		chain.land(landing).await;
		let got = joined.await;
		if got != BTreeSet::from([GROUPS - 1]) {
			failures.push(format!(
				"{version} relays={relays} {landing:?} ahead={ahead}: received {got:?}"
			));
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// A moq-transport viewer, whose own SUBSCRIBE is answered before its relay knows the live
/// edge, joins no earlier either.
#[kio::test]
async fn a_moq_transport_viewer_joins_at_the_newest_group() {
	let mut failures = Vec::new();
	let viewers = ["moq-transport-18", "moq-transport-22"];
	for ((version, relays, landing), viewer) in cases().flat_map(|case| viewers.map(|viewer| (case, viewer))) {
		let chain = Chain::to(version, relays, viewer).await;
		chain.append(0..GROUPS);
		let track = chain.video().await;
		track.info().await.unwrap();
		chain.upstream.server_transport.hold_unis();
		let joined = join(&track, Subscription::default());
		chain.land(landing).await;
		let got = joined.await;
		if got != BTreeSet::from([GROUPS - 1]) {
			failures.push(format!(
				"{version} relays={relays} {landing:?} {viewer}: received {got:?}"
			));
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// A join on a track with no group yet waits for the first, and misses none after it.
#[kio::test]
async fn a_live_join_on_an_empty_track_starts_at_its_first_group() {
	for (version, relays, landing) in cases() {
		let chain = Chain::new(version, relays).await;
		let track = chain.video().await;
		track.info().await.unwrap();
		let joined = join(&track, live());
		settle().await;
		chain.append(0..1);
		settle().await;
		chain.upstream.server_transport.hold_unis();
		chain.append(1..3);
		chain.land(landing).await;
		let got = joined.await;
		assert_eq!(got, (0..3).collect(), "{version} relays={relays} {landing:?}");
	}
}

/// A viewer asking for history gets all of it beside a live join, whichever came first, and
/// the live join still starts at the newest group.
#[kio::test]
async fn history_is_served_beside_a_live_join() {
	let mut failures = Vec::new();
	for (version, relays, landing) in cases() {
		for history_first in [false, true] {
			let chain = Chain::new(version, relays).await;
			chain.append(0..GROUPS);
			let track = chain.video().await;
			track.info().await.unwrap();
			chain.upstream.server_transport.hold_unis();
			let (first, second) = match history_first {
				true => (oldest(), live()),
				false => (live(), oldest()),
			};
			let first = join(&track, first);
			settle().await;
			let second = join(&track, second);
			chain.land(landing).await;
			let (first, second) = (first.await, second.await);
			let (joined, history) = match history_first {
				true => (second, first),
				false => (first, second),
			};
			if joined != BTreeSet::from([GROUPS - 1]) || history != (0..GROUPS).collect() {
				failures.push(format!(
					"{version} relays={relays} {landing:?} history_first={history_first}: \
					 the join received {joined:?}, history {history:?}"
				));
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// A live join on a feed that served only a bounded read of history until then starts at the
/// newest group, not at the newest of that history.
#[kio::test]
async fn a_live_join_after_bounded_history_starts_at_the_newest_group() {
	let mut failures = Vec::new();
	for (version, relays, landing) in cases() {
		let chain = Chain::new(version, relays).await;
		chain.append(0..GROUPS);
		let track = chain.video().await;
		let history = Subscription::default().with_ranges([crate::support::keys(0..3)]);
		let mut history = track.subscribe(history).await.unwrap();
		for _ in 0..3 {
			history.recv_group().await.unwrap().expect("a group");
		}
		chain.upstream.server_transport.hold_unis();
		let joined = join(&track, live());
		chain.land(landing).await;
		let got = joined.await;
		if got != BTreeSet::from([GROUPS - 1]) {
			failures.push(format!("{version} relays={relays} {landing:?}: received {got:?}"));
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}
