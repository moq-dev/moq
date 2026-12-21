#![cfg(feature = "async")]

//! A relay that backfilled a reader's backlog serves the same backlog to the next reader
//! from its cache.
//!
//! Where the upstream starts the copy at its live edge, as moq-transport and moq-lite 05
//! do, the backlog a reader's floor names below that start arrives through fills, outside
//! the live feed's arrival walk. A newcomer finds those groups cached, so it neither walks
//! nor asks for them, and read only the live edge until it took the cached backfill as
//! filled.

use crate::WithMax as _;
use moq_net::frame::Frame;
use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::track::{Info, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin, track};

use crate::support::harness::{peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

const GROUPS: u64 = 10;

/// Reaches every group, however long the readers take.
const BUDGET: Duration = Duration::from_secs(100);

const VERSIONS: &[&str] = &[
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-20",
	"moq-transport-22",
	"moq-transport-23",
];

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

async fn subscribe(relay: &origin::Producer) -> track::Subscriber {
	let consumer = relay.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	remote
		.track("video")
		.unwrap()
		.subscribe(
			Subscription::default()
				.with_ranges([crate::support::keys(0..)])
				.with_max(BUDGET),
		)
		.await
		.unwrap()
}

/// Every group `subscriber` receives until it goes quiet.
async fn received(subscriber: &mut track::Subscriber) -> BTreeSet<u64> {
	let mut got = BTreeSet::new();
	while let Ok(group) = kio::clock::timeout(Duration::from_secs(1), subscriber.recv_group()).await {
		let group = group.unwrap().expect("the track is live");
		assert!(got.insert(group.start), "group {} delivered twice", group.start);
	}
	got
}

#[kio::test]
async fn a_newcomer_on_a_warm_relay_gets_the_backfill() {
	for &version in VERSIONS {
		let publisher = origin(1);
		let relay = origin(2);
		let _link = peer(version.parse::<Version>().unwrap(), &publisher, &relay).await;
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let source = broadcast
			.broadcast()
			.create_track(
				"video",
				Info::default().with_timescale(Timescale::MILLI).with_max_age(None),
			)
			.unwrap();
		for key in 0..GROUPS {
			let group = source
				.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		broadcast.announce().unwrap();

		let mut first = kio::clock::timeout(TIMEOUT, subscribe(&relay)).await.unwrap();
		let cold = kio::clock::timeout(TIMEOUT, received(&mut first)).await.unwrap();
		assert_eq!(cold, (0..GROUPS).collect(), "{version}: cold");

		// The same subscription changes nothing upstream, so only the cache can serve it.
		let mut second = kio::clock::timeout(TIMEOUT, subscribe(&relay)).await.unwrap();
		let warm = kio::clock::timeout(TIMEOUT, received(&mut second)).await.unwrap();
		assert_eq!(warm, cold, "{version}: warm");
	}
}

/// A moq-transport backfill arrives as one range FETCH beside its live subscription,
/// which keeps delivering after it.
#[kio::test]
async fn a_transport_backfill_keeps_delivering_live() {
	for version in [
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let publisher = origin(1);
		let relay = origin(2);
		let _link = peer(version.parse::<Version>().unwrap(), &publisher, &relay).await;
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let source = broadcast
			.broadcast()
			.create_track("video", Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		for key in 0..GROUPS {
			let group = source
				.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		broadcast.announce().unwrap();
		let mut subscriber = kio::clock::timeout(TIMEOUT, subscribe(&relay)).await.unwrap();
		let got = kio::clock::timeout(TIMEOUT, received(&mut subscriber)).await.unwrap();
		assert_eq!(got, (0..GROUPS).collect::<BTreeSet<_>>(), "{version}: the backlog");
		let group = source
			.append_group(Frame::new(Timestamp::from_millis(GROUPS).unwrap(), &b"live"[..]))
			.unwrap();
		group.finish().unwrap();
		let got = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(got.start, GROUPS, "{version}: still live after the backfill");
	}
}
