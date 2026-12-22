#![cfg(feature = "async")]

//! A relay passes on the timestamps it receives over lite-07 and moq-transport, with their
//! values, even for a group that arrives after a later one.

use crate::WithMax as _;
use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::Version;
use moq_net::track::{Info, Subscription};
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A group's key and its first frame's timestamp, or the error reading it.
type Read = (u64, Result<moq_net::Timestamp, moq_net::Error>);

fn millis(ms: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(ms).unwrap()
}

/// Long enough that both groups are fresh.
const BUDGET: Duration = Duration::from_secs(60);

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A group starting at `key` milliseconds.
fn write_group(writer: &moq_net::track::Requests, key: u64) {
	let group = writer.create_group(Frame::new(millis(key), &b"x"[..])).unwrap();
	group.finish().unwrap();
}

/// The groups at one second then at zero of a millisecond track, into a relay over
/// `upstream` and out over `downstream`. Returns the scale the subscriber learned and, per
/// group read, its key and its first frame's timestamp or the error reading it.
async fn relay(upstream: &str, downstream: &str) -> (Option<moq_net::Timescale>, Vec<Read>) {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut track = broadcast
		.broadcast()
		.create_track(
			"data",
			Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	broadcast.announce().unwrap();

	let relay_origin = produce_origin(2);
	let mut options = MockConnectOptions::new(upstream.parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay_origin.clone());
	let upstream = connect_mock(options).await;

	let subscriber = produce_origin(3);
	let mut options = MockConnectOptions::new(downstream.parse::<Version>().unwrap());
	options.server_publish = Some(relay_origin.consume());
	options.client_subscribe = Some(subscriber.clone());
	let pair = connect_mock(options).await;

	let consumer = subscriber.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();

	let subscription = Subscription::default()
		.with_ranges([moq_net::track::Range::ALL])
		.with_max(BUDGET);
	let mut sub = kio::clock::timeout(TIMEOUT, remote.track("data").unwrap().subscribe(subscription))
		.await
		.expect("subscribe timed out")
		.expect("subscribe");
	let timescale = sub.info().timescale;
	let mut got = Vec::new();

	// An IETF live join first attaches the route, then resolves its filter. Wait
	// until it asks from zero on the empty track, before 1000 can become its floor.
	kio::clock::timeout(TIMEOUT, async {
		loop {
			if let Some(demand) = track.subscription_changed().await.unwrap()
				&& demand.ranges.iter().any(|range| {
					matches!(
						range.start,
						moq_net::track::Start::Time(0) | moq_net::track::Start::Oldest
					)
				}) {
				break;
			}
		}
	})
	.await
	.expect("no subscription from zero");
	// Held while a group may still be created below the newest one.
	let writer = track.requests();
	write_group(&writer, 1000);
	got.push(read(&mut sub).await.expect("first group"));
	write_group(&writer, 0);
	drop(writer);
	// Lite-06 promises delivery only from its live start (1000). An end on the
	// control stream can overtake a rewind below that floor and close the reader.
	if downstream == "moq-lite-06" {
		got.push(read(&mut sub).await.expect("legacy rewind"));
	}
	let track = track.finish().unwrap();
	while let Some(group) = read(&mut sub).await {
		got.push(group);
	}
	drop((track, pair, upstream, relay_origin, broadcast, publisher, subscriber));
	(timescale, got)
}

async fn read(sub: &mut moq_net::track::Subscriber) -> Option<Read> {
	let mut group = kio::clock::timeout(TIMEOUT, sub.recv_group())
		.await
		.expect("recv_group timed out")
		.expect("recv_group")?;
	let read = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("read_frame timed out")
		.map(|frame| frame.expect("a frame").timestamp);
	Some((group.start, read))
}

/// A timed track's timestamps cross a moq-transport hop between two origins with their
/// values, and the relay serves them on over lite-07 and moq-transport. Lite-06 drops them on
/// receipt, so its subscriber reads each group's key with no timescale. A moq-transport
/// subscriber fetches the late, older group by key, which a lite-06 copy cannot hold.
#[kio::test]
async fn a_timed_track_keeps_its_timestamps_through_a_relay() {
	let mut failures = Vec::new();
	for upstream in ["moq-transport-22", "moq-transport-23"] {
		for downstream in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
			let (timescale, got) = relay(upstream, downstream).await;
			let ok = match downstream {
				"moq-lite-06" => {
					timescale.is_none()
						&& matches!(
							got.as_slice(),
							[(1000, Ok(one)), (0, Ok(zero))]
								if *one == moq_net::Timestamp::unscaled(1000) && *zero == moq_net::Timestamp::unscaled(0)
						)
				}
				_ => {
					timescale == Some(moq_net::Timescale::MILLI)
						&& matches!(
							got.as_slice(),
							[(1000, Ok(one)), (0, Ok(zero))] if *one == millis(1000) && *zero == millis(0)
						)
				}
			};
			if !ok {
				failures.push(format!("{upstream} -> {downstream}: {timescale:?} {got:?}"));
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}
