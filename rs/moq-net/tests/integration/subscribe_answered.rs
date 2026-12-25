#![cfg(feature = "async")]

//! A subscriber hears its publisher's answer, such as `SUBSCRIBE_OK`, on a track with no group yet,
//! which nothing else tells from groups on their way.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Position, Range, Start};
use moq_net::{Timestamp, Version, cache, origin, track};

use crate::support::harness::{MockPair, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A live track read across `hops`, one session each.
struct Chain {
	source: track::Producer,
	viewer: origin::Producer,
	_hold: (Vec<MockPair>, Vec<origin::Producer>, origin::Route),
}

impl Chain {
	async fn new(hops: &[&str]) -> Self {
		let origins: Vec<_> = (1..).take(hops.len() + 1).map(origin).collect();
		let mut sessions = Vec::new();
		for (pair, version) in origins.windows(2).zip(hops) {
			let version: Version = version.parse().unwrap();
			sessions.push(peer(version, &pair[0], &pair[1]).await);
		}
		let route = origins[0].route("live", origin::RouteOptions::hidden()).unwrap();
		let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let source = route.broadcast().create_track("audio", info).unwrap();
		route.announce().unwrap();
		Self {
			source,
			viewer: origins.last().unwrap().clone(),
			_hold: (sessions, origins, route),
		}
	}

	async fn subscribe(&self, start: Start) -> track::Ordered {
		let remote = self.viewer.consume().follow("live", None).unwrap().available().await;
		let track = remote.unwrap().expect("the broadcast resolves").track("audio").unwrap();
		track.subscribe(Range::from(start)).await.unwrap().ordered()
	}

	fn write(&self, start: u64) {
		let start = Timestamp::from_millis(start).unwrap();
		let group = self.source.append_group(Frame::new(start, &b"x"[..])).unwrap();
		group.finish().unwrap();
	}
}

/// The answer to `reader`, or `None` while none came in a second.
async fn answer(reader: &mut track::Ordered) -> Option<Option<Position>> {
	(kio::clock::timeout(Duration::from_secs(1), reader.answered())
		.await
		.ok())
	.map(|answer| answer.unwrap())
}

#[kio::test]
async fn an_empty_track_is_answered_from_the_oldest_group() {
	for hops in [
		&["moq-lite-07"][..],
		&["moq-transport-18"],
		&["moq-transport-22"],
		&["moq-transport-23"],
		&["moq-lite-07", "moq-lite-07"],
		&["moq-transport-18", "moq-lite-07"],
		&["moq-lite-07", "moq-transport-23"],
	] {
		kio::clock::timeout(TIMEOUT, async {
			let chain = Chain::new(hops).await;
			let mut reader = chain.subscribe(Start::Oldest).await;
			assert_eq!(answer(&mut reader).await, Some(None), "{hops:?}: no group yet");
			chain.write(40);
			let largest = reader.largest().await;
			assert_eq!(largest, Some(Position::group(40)), "{hops:?}");
			assert_eq!(answer(&mut reader).await, Some(largest), "{hops:?}");
		})
		.await
		.unwrap_or_else(|_| panic!("{hops:?} timed out"));
	}
}

/// A track holding a group is never answered as empty, whichever way it is joined.
#[kio::test]
async fn a_track_with_a_group_is_answered_with_its_largest() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18", "moq-transport-23"] {
		for start in [Start::Oldest, Start::LATEST] {
			let chain = Chain::new(&[version, version]).await;
			chain.write(40);
			let mut reader = chain.subscribe(start).await;
			let group = answer(&mut reader).await.map(|largest| largest.map(|at| at.group));
			assert_eq!(group, Some(Some(40)), "{version} from {start:?}");
		}
	}
}

/// moq-lite says nothing of an empty track before lite-07, nor to a live join on it, so its first
/// group answers.
#[kio::test]
async fn a_first_group_answers_where_the_wire_says_nothing() {
	for (hops, start) in [
		(&["moq-lite-05"][..], Start::Oldest),
		(&["moq-lite-06"], Start::Oldest),
		(&["moq-lite-06", "moq-lite-07"], Start::Oldest),
		(&["moq-lite-07"], Start::LATEST),
	] {
		let chain = Chain::new(hops).await;
		let mut reader = chain.subscribe(start).await;
		assert_eq!(answer(&mut reader).await, None, "{hops:?} from {start:?}");
		chain.write(40);
		let group = answer(&mut reader).await.map(|largest| largest.map(|at| at.group));
		assert_eq!(group, Some(Some(40)), "{hops:?} from {start:?}");
	}
}
