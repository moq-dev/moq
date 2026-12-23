#![cfg(feature = "async")]

//! A relay that already got every group a bounded time range covers, and changed routes since,
//! answers the range at once, as a relay that never held anything does.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::goaway::Goaway;
use moq_net::track::{self, Info, Order, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin};

use crate::support::EveryRange as _;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

/// Longer than any exchange here takes, all without latency.
const SETTLE: Duration = Duration::from_secs(2);

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

async fn link(from: &origin::Producer, to: &origin::Producer, cost: u64) -> MockPair {
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.server_publish = Some(from.consume().with_hidden(true));
	options.client_subscribe = Some(to.clone());
	options.cost = Some(cost);
	connect_mock(options).await
}

/// Append a group holding only the frame it starts at.
fn append(track: &track::Producer, start: u64) {
	let frame = Frame::new(Timestamp::from_millis(start).unwrap(), b"x");
	track.append_group(frame).unwrap().finish_at(start + 1).unwrap();
}

async fn subscribe(viewer: &origin::Producer, ranges: impl IntoIterator<Item = Range>) -> track::Subscriber {
	let mut follow = viewer.consume().follow("live", None).unwrap();
	let broadcast = follow.available().await.unwrap().unwrap();
	let subscription = Subscription::default().with_ranges(ranges).ordered(Order::Ascending);
	broadcast.track("video").unwrap().subscribe(subscription).await.unwrap()
}

/// Every group `subscriber` gets, and whether it ended rather than waited.
async fn read(subscriber: &mut track::Subscriber) -> (Vec<u64>, bool) {
	let mut groups = Vec::new();
	while let Ok(next) = kio::clock::timeout(SETTLE, subscriber.recv_group()).await {
		match next.unwrap() {
			Some(group) => groups.push(group.start),
			None => return (groups, true),
		}
	}
	(groups, false)
}

struct Script {
	/// Relays between the publisher and the viewers.
	relays: u64,
	/// Whether the first relay changes routes once it got group 4000.
	drain: bool,
	max_age: Duration,
	/// The time the bounded range starts at.
	from: u64,
}

/// The sequence that hung: the first relay placed the range itself, and nothing woke it to say so.
const HUNG: Script = Script {
	relays: 2,
	drain: true,
	max_age: Duration::ZERO,
	from: 5,
};

impl Script {
	/// What a viewer gets of the range ending on group 4000, after a live one warmed the relays.
	async fn run(self) -> (Vec<u64>, bool) {
		let publisher = origin(1);
		let mut relays = vec![origin(2)];
		let mut links = vec![
			link(&publisher, &relays[0], 1).await,
			link(&publisher, &relays[0], 5).await,
		];
		for hop in 1..self.relays {
			let relay = origin(2 + hop);
			links.push(link(relays.last().unwrap(), &relay, 1).await);
			relays.push(relay);
		}
		let mut viewers = Vec::new();
		for hop in [10, 11] {
			let viewer = origin(hop);
			links.push(link(relays.last().unwrap(), &viewer, 1).await);
			viewers.push(viewer);
		}

		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let info = Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(self.max_age);
		let track = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();

		// The history range beside its live join is what has the relays account for the groups the
		// bounded range covers: without it, none of this hung.
		append(&track, 0);
		let ranges = [Range::from(Start::LATEST), Range::from(Start::Time(0))];
		let mut live = subscribe(&viewers[0], ranges).await;
		assert_eq!(read(&mut live).await, (vec![0], false));

		track.requests().drop_groups(2..4000).unwrap();
		append(&track, 4000);
		assert_eq!(read(&mut live).await, (vec![4000], false));

		if self.drain {
			links[0].server.goaway(Goaway::new()).unwrap();
			assert_eq!(read(&mut live).await, (vec![], false));
		}

		append(&track, 8000);
		assert_eq!(read(&mut live).await, (vec![8000], false));

		let range = Range::from(Start::Time(self.from)).with_end(4000);
		read(&mut subscribe(&viewers[1], [range]).await).await
	}
}

#[kio::test]
async fn a_relay_that_changed_routes_settles_a_range_ending_on_an_expired_group() {
	assert_eq!(HUNG.run().await, (vec![], true));
}

/// Changing any one part of [`HUNG`] always settled it.
#[kio::test]
async fn without_a_route_change() {
	assert_eq!(Script { drain: false, ..HUNG }.run().await, (vec![], true));
}

#[kio::test]
async fn through_one_relay() {
	assert_eq!(Script { relays: 1, ..HUNG }.run().await, (vec![], true));
}

#[kio::test]
async fn before_the_group_expires() {
	let max_age = Duration::from_secs(60);
	assert_eq!(Script { max_age, ..HUNG }.run().await, (vec![4000], true));
}

#[kio::test]
async fn from_the_start_of_the_group() {
	assert_eq!(Script { from: 4000, ..HUNG }.run().await, (vec![], true));
}
