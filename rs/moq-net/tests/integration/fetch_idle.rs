#![cfg(feature = "async")]

//! A cold relay sends a fetch's SUBSCRIBE upstream with its TRACK, before it knows the track. Once
//! the TRACK answer shows the fetched group is history, the fetch must not leave the relay's
//! demand while that subscription is still delivering the group: the relay would cancel it as
//! idle under the fetch, cut the group mid-stream, and only ask again once the cut stream ended.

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

fn frames(group: u64) -> Vec<Vec<u8>> {
	(0..3).map(|frame| format!("{group}-{frame}").into_bytes()).collect()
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

	// The group streams land well after the TRACK answer, as over a slow link.
	upstream.server_transport.hold_unis();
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
	upstream.server_transport.release_unis();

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
