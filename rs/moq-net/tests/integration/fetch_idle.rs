#![cfg(feature = "async")]

//! A cold relay sends a fetch's SUBSCRIBE upstream with its TRACK, before it knows the track. Once
//! the TRACK answer shows the fetched group is history, the fetch leaves the relay's demand, but
//! the relay must not cancel that subscription while it is still delivering the group: it would
//! cut the group mid-stream and ask again only once the cut stream ended.

use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::Version;
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);
/// The stream type of a lite SUBSCRIBE.
const SUBSCRIBE: u8 = 2;

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Three 64 KiB frames, as the interop FETCH lane writes, each with its own bytes.
fn frames(group: u64) -> Vec<Vec<u8>> {
	(0..3)
		.map(|frame| vec![(group * 16 + frame) as u8; 64 * 1024])
		.collect()
}

fn at(group: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(group).unwrap()
}

#[kio::test]
async fn a_relay_keeps_the_subscription_a_pending_fetch_rides() {
	let version: Version = "moq-lite-07-wip".parse().unwrap();

	// A finished track of four groups, all written before anyone asks, as the interop FETCH
	// lane publishes it.
	let publisher = produce_origin(1);
	let route = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut track = route
		.broadcast()
		.create_track(
			"tail",
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	route.announce().unwrap();
	track.finish_at(moq_net::track::Position::group(4)).unwrap();
	for group in 0..4 {
		let mut frames = frames(group).into_iter();
		let mut producer = track
			.append_group(Frame::new(at(group), frames.next().unwrap()))
			.unwrap();
		for frame in frames {
			producer.write_frame(Frame::new(at(group), frame)).unwrap();
		}
		producer.finish().unwrap();
	}

	let relay = produce_origin(2);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay.clone());
	// Smaller than a frame, so the publisher is still writing the group when it arrives.
	options.transport.stream_buffer = 16 * 1024;
	let upstream = connect_mock(options).await;

	let client = produce_origin(3);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(client.clone());
	let _downstream = connect_mock(options).await;

	let broadcast = kio::clock::timeout(TIMEOUT, client.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.unwrap();

	// Each group stream's header lands, but its frames only well after the TRACK answer, as
	// over a slow link.
	upstream.server_transport.split_unis();
	let fetch = kio::clock::sim::spawn(async move {
		let mut group = broadcast.track("tail").unwrap().fetch_group(1, None).await?;
		let mut got = Vec::new();
		while let Some(frame) = group.read_frame().await? {
			got.push(frame.payload.to_vec());
		}
		moq_net::Result::Ok(got)
	});
	kio::clock::timeout(TIMEOUT, upstream.client_transport.bidi_count(SUBSCRIBE, 1))
		.await
		.expect("the relay never subscribed upstream");
	kio::clock::sleep(Duration::from_millis(100)).await;
	upstream.server_transport.release_split();

	let got = kio::clock::timeout(TIMEOUT, fetch)
		.await
		.expect("the fetch waited out its timeout")
		.unwrap()
		.expect("fetch");
	assert_eq!(got, frames(1));
	let subscribes = (upstream.client_transport.bidi_types().iter())
		.filter(|kind| **kind == SUBSCRIBE)
		.count();
	assert_eq!(
		subscribes, 1,
		"the relay asked upstream again for the group it was receiving"
	);
}

/// A publisher paused after group 0's first frame, with group 1 whole, behind a relay, and a
/// viewer behind that relay whose fetch of group 0 rode the relay's upstream subscription into
/// the paused group and read that frame.
struct Paused {
	track: moq_net::track::Producer,
	group: moq_net::group::Producer,
	relay: moq_net::origin::Producer,
	viewer: moq_net::group::Consumer,
	// Dropping the last route retracts the broadcast.
	_route: moq_net::origin::Route,
	_sessions: [support::harness::MockPair; 2],
}

impl Paused {
	async fn new() -> Self {
		let version: Version = "moq-lite-07-wip".parse().unwrap();

		let publisher = produce_origin(1);
		let route = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = route
			.broadcast()
			.create_track(
				"tail",
				moq_net::track::Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(None),
			)
			.unwrap();
		route.announce().unwrap();
		let group = track.append_group(Frame::new(at(0), b"paused".as_slice())).unwrap();
		track
			.append_group(Frame::new(at(1), b"whole".as_slice()))
			.unwrap()
			.finish()
			.unwrap();

		let relay = produce_origin(2);
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		let upstream = connect_mock(options).await;

		let client = produce_origin(3);
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(relay.consume());
		options.client_subscribe = Some(client.clone());
		let downstream = connect_mock(options).await;

		let viewer = follow(&client).await;
		let mut viewer = kio::clock::timeout(TIMEOUT, viewer.track("tail").unwrap().fetch_group(0, None))
			.await
			.expect("the paused group never arrived")
			.unwrap();
		let frame = kio::clock::timeout(TIMEOUT, viewer.read_frame())
			.await
			.expect("the paused group's frame never arrived")
			.unwrap()
			.unwrap();
		assert_eq!(frame.payload.as_ref(), b"paused");

		Self {
			track,
			group,
			relay,
			viewer,
			_route: route,
			_sessions: [upstream, downstream],
		}
	}

	/// Group `key`, fetched by a reader on the relay itself that never reads it.
	async fn hold(&self, key: u64) -> moq_net::group::Consumer {
		let local = follow(&self.relay).await;
		kio::clock::timeout(TIMEOUT, local.track("tail").unwrap().fetch_group(key, None))
			.await
			.expect("the relay never handed out the group")
			.unwrap()
	}
}

/// Wait for the relay to cancel its upstream subscription to `track`.
async fn cancelled(track: &moq_net::track::Producer, why: &str) {
	kio::clock::timeout(TIMEOUT, support::unwanted(track.demand()))
		.await
		.expect(why)
		.unwrap();
}

/// A paused publisher's open group holds the relay's upstream subscription only while that
/// group has readers: a reader of another group in the same track never keeps it.
#[kio::test]
async fn a_relay_releases_a_paused_group_once_its_readers_leave() {
	let paused = Paused::new().await;
	let _other = paused.hold(1).await;
	assert!(
		paused.track.demand().wanted(),
		"the relay cut the paused group while the viewer still read it"
	);

	// The paused group's only reader leaves, so the relay cancels upstream.
	drop(paused.viewer);
	cancelled(
		&paused.track,
		"the relay kept the upstream subscription for a group nobody reads",
	)
	.await;
}

/// A paused group that finishes upstream holds the relay's upstream subscription no longer,
/// though a reader still holds it: nothing more arrives for it.
#[kio::test]
async fn a_relay_releases_a_held_group_once_it_finishes() {
	let paused = Paused::new().await;
	let _slow = paused.hold(0).await;
	drop(paused.viewer);
	assert!(
		paused.track.demand().wanted(),
		"the relay cut the paused group while a reader still held it"
	);

	paused.group.finish().unwrap();
	cancelled(
		&paused.track,
		"the relay kept the upstream subscription for a finished group",
	)
	.await;
}

async fn follow(origin: &moq_net::origin::Producer) -> moq_net::broadcast::Consumer {
	let consumer = origin.consume();
	kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.unwrap()
}
