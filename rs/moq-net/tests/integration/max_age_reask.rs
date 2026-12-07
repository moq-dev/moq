#![cfg(feature = "async")]

//! A relay holding only an open group, with neither its GROUP_END nor a successor nor a feed
//! that would bring one, cannot tell whether the publisher's max age has expired it: a fetch
//! asks upstream again rather than answer from cache, so it gets what a cold relay gets.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::Subscription;
use moq_net::{Timestamp, Version, origin, track};

use crate::support;
use crate::support::harness::{peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(5);

/// moq-transport fetches only groups that ended, and lite-06 refuses FETCH.
const VERSIONS: &[&str] = &["moq-lite-07"];

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A publisher and two relays peered to it: one warmed by earlier reads, one cold.
struct Fixture {
	track: track::Producer,
	warm: origin::Producer,
	cold: origin::Producer,
	_route: origin::Route,
	_publisher: origin::Producer,
	_sessions: [support::harness::MockPair; 2],
}

impl Fixture {
	async fn new(version: Version) -> Self {
		let publisher = origin(1);
		let warm = origin(2);
		let cold = origin(3);
		let sessions = [
			peer(version, &publisher, &warm).await,
			peer(version, &publisher, &cold).await,
		];
		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		// The default max age of zero: a group is old as soon as a later one presents.
		let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();
		Self {
			track,
			warm,
			cold,
			_route: route,
			_publisher: publisher,
			_sessions: sessions,
		}
	}
}

async fn remote(relay: &origin::Producer) -> moq_net::broadcast::Consumer {
	kio::clock::timeout(TIMEOUT, relay.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap()
}

fn append(track: &track::Producer, key: u64) -> moq_net::group::Producer {
	track
		.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
		.unwrap()
}

/// The group a fetch of `key` gets, or its error: what a reader can tell apart.
async fn fetch(remote: &moq_net::broadcast::Consumer, key: u64) -> Result<u64, String> {
	kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().fetch_group(key, None))
		.await
		.expect("fetch timed out")
		.map(|group| group.start)
		.map_err(|err| format!("{err:?}"))
}

/// A relay that fetched only group 0 answers a fetch of it once the publisher moved past its
/// max age as a relay holding nothing does, rather than serve its cached copy.
#[kio::test]
async fn a_fetch_asks_again_for_a_group_the_relay_cannot_prove_fresh() {
	for version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let fixture = Fixture::new(version).await;
		let _open = append(&fixture.track, 0);
		let warm = remote(&fixture.warm).await;
		assert_eq!(fetch(&warm, 0).await, Ok(0), "{version}: fresh");

		let _next = append(&fixture.track, 1);
		let warmed = fetch(&warm, 0).await;
		let cold = fetch(&remote(&fixture.cold).await, 0).await;
		assert!(cold.is_err(), "{version}: the publisher still serves it");
		assert_eq!(warmed, cold, "{version}: the cache changed the answer");
	}
}

/// A relay fed live learns of each successor from its feed, so it serves the current group from
/// cache, and refuses it once the feed brought a successor past the max age.
#[kio::test]
async fn a_live_relay_serves_the_current_group_without_asking_again() {
	for version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let fixture = Fixture::new(version).await;
		let _open = append(&fixture.track, 0);
		let warm = remote(&fixture.warm).await;
		let mut live = warm
			.track("video")
			.unwrap()
			.subscribe(Subscription::default())
			.await
			.unwrap();
		let next = async |live: &mut track::Subscriber| {
			let group = kio::clock::timeout(TIMEOUT, live.recv_group()).await;
			group
				.expect("read timed out")
				.expect("recv_group")
				.expect("a group")
				.start
		};
		assert_eq!(next(&mut live).await, 0, "{version}");
		assert_eq!(fetch(&warm, 0).await, Ok(0), "{version}: the current group");

		let _next = append(&fixture.track, 1);
		assert_eq!(next(&mut live).await, 1, "{version}");
		assert!(fetch(&warm, 0).await.is_err(), "{version}: superseded past the max age");
	}
}
