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

/// A paused publisher's open group holds the relay's upstream subscription only while that
/// group has readers: a reader of another group in the same track never keeps it.
#[kio::test]
async fn a_relay_releases_a_paused_group_once_its_readers_leave() {
	let version: Version = "moq-lite-07-wip".parse().unwrap();

	// Group 0 stays open, its publisher paused after one frame; group 1 is whole.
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
	let _paused = track.append_group(Frame::new(at(0), b"paused".as_slice())).unwrap();
	track
		.append_group(Frame::new(at(1), b"whole".as_slice()))
		.unwrap()
		.finish()
		.unwrap();

	let relay = produce_origin(2);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay.clone());
	let _upstream = connect_mock(options).await;

	let client = produce_origin(3);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(client.clone());
	let _downstream = connect_mock(options).await;

	// The viewer's fetch rides the relay's upstream subscription into the paused group.
	let viewer = follow(&client).await;
	let mut paused = kio::clock::timeout(TIMEOUT, viewer.track("tail").unwrap().fetch_group(0, None))
		.await
		.expect("the paused group never arrived")
		.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, paused.read_frame())
		.await
		.expect("the paused group's frame never arrived")
		.unwrap()
		.unwrap();
	assert_eq!(frame.payload.as_ref(), b"paused");

	// A reader of the other group, on the relay itself, keeps the track wanted there.
	let local = follow(&relay).await;
	let _other = kio::clock::timeout(TIMEOUT, local.track("tail").unwrap().fetch_group(1, None))
		.await
		.expect("the whole group never arrived")
		.unwrap();

	assert!(
		track.demand().wanted(),
		"the relay cut the paused group while the viewer still read it"
	);

	// The paused group's only reader leaves, so the relay cancels upstream.
	drop(paused);
	kio::clock::timeout(TIMEOUT, support::unwanted(track.demand()))
		.await
		.expect("the relay kept the upstream subscription for a group nobody reads")
		.unwrap();
}

async fn follow(origin: &moq_net::origin::Producer) -> moq_net::broadcast::Consumer {
	let consumer = origin.consume();
	kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.unwrap()
}
