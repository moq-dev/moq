#![cfg(feature = "async")]

//! A timed track keeps every frame's timestamp, ties and gaps included, across relays that
//! speak any mix of moq-transport drafts and moq-lite-07: every draft carries the time in its
//! Object IDs (moq-timestamp), so no hop depends on which draft its neighbors speak.

use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::{Timescale, Timestamp, Version, origin, track};
use support::harness::peer;

const TIMEOUT: Duration = Duration::from_secs(10);

const MOQT: [&str; 4] = [
	"moq-transport-18",
	"moq-transport-20",
	"moq-transport-22",
	"moq-transport-23",
];

/// One group's frame times in milliseconds: a run tied at the start, gaps of several ticks,
/// and a tie mid-group, which take sparse Object IDs and TIMESTAMP_TIE on the wire.
const TIMES: [u64; 7] = [1000, 1000, 1000, 1033, 1066, 1066, 1100];

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// The frames of the group `TIMES` describes, from `start`, each payload naming its index.
fn frames(range: std::ops::Range<usize>) -> impl Iterator<Item = Frame> {
	range.map(|index| {
		Frame::new(
			Timestamp::from_millis(TIMES[index]).unwrap(),
			format!("frame {index}").into_bytes(),
		)
	})
}

/// Publish the group through `hops`, its first `head` frames before the last node subscribes
/// from the group, and read back each frame's time and payload.
async fn through(hops: &[&str], head: usize) -> Vec<(Timestamp, Vec<u8>)> {
	let nodes: Vec<_> = (1..=hops.len() as u64 + 1).map(produce_origin).collect();
	let mut pairs = Vec::new();
	for (pair, version) in nodes.windows(2).zip(hops) {
		pairs.push(peer(version.parse::<Version>().unwrap(), &pair[0], &pair[1]).await);
	}

	let route = nodes[0].route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
	let producer = route
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	route.announce().unwrap();
	let mut written = frames(0..head);
	let mut group = producer.append_group(written.next().unwrap()).unwrap();
	for frame in written {
		group.write_frame(frame).unwrap();
	}

	// Wait for the announcement to cross every hop: a request before then is unroutable.
	let consumer = nodes.last().unwrap().consume();
	let broadcast = consumer
		.follow("room", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.expect("the broadcast resolves");
	let mut subscriber = broadcast
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_ranges([support::keys(1000..)]))
		.await
		.unwrap();
	support::harness::subscribed(&producer).await;
	for frame in frames(head..TIMES.len()) {
		group.write_frame(frame).unwrap();
	}
	group.finish_at(1133).unwrap();

	assert_eq!(subscriber.info().timescale, Some(Timescale::MILLI), "{hops:?}: untimed");
	let mut reading = subscriber.recv_group().await.unwrap().expect("a group");
	assert_eq!(reading.start, 1000, "{hops:?}");
	let mut read = Vec::new();
	while let Some(frame) = reading.read_frame().await.unwrap() {
		read.push((
			frame.timestamp.convert(Timescale::MILLI).unwrap(),
			frame.payload.to_vec(),
		));
	}
	assert_eq!(reading.end(), Some(1133), "{hops:?}");
	drop(pairs);
	read
}

/// What the publisher wrote, for comparison.
fn published() -> Vec<(Timestamp, Vec<u8>)> {
	frames(0..TIMES.len())
		.map(|frame| (frame.timestamp, frame.payload.to_vec()))
		.collect()
}

/// Every pair of moq-transport drafts across a relay, whether the subscriber joined the
/// group live or after its head was written.
#[kio::test]
async fn timestamps_survive_a_relay_between_any_two_drafts() {
	for upstream in MOQT {
		for downstream in MOQT {
			for head in [1, 4] {
				let hops = [upstream, downstream];
				let read = kio::clock::timeout(TIMEOUT, through(&hops, head))
					.await
					.unwrap_or_else(|_| panic!("{hops:?} head {head}: the group never arrived"));
				assert_eq!(read, published(), "{hops:?} head {head}");
			}
		}
	}
}

/// Relays linked over moq-lite-07 carry the time between moq-transport edges on different
/// drafts, and a chain of moq-transport relays on mixed drafts keeps it too.
#[kio::test]
async fn timestamps_survive_mixed_relay_chains() {
	for hops in [
		["moq-transport-18", "moq-lite-07", "moq-transport-23"],
		["moq-transport-23", "moq-lite-07", "moq-transport-18"],
		["moq-transport-20", "moq-lite-07", "moq-transport-22"],
		["moq-transport-22", "moq-transport-23", "moq-transport-18"],
		["moq-lite-07", "moq-transport-20", "moq-lite-07"],
	] {
		for head in [1, 4] {
			let read = kio::clock::timeout(TIMEOUT, through(&hops, head))
				.await
				.unwrap_or_else(|_| panic!("{hops:?} head {head}: the group never arrived"));
			assert_eq!(read, published(), "{hops:?} head {head}");
		}
	}
}
