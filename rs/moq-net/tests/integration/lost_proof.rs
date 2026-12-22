#![cfg(feature = "async")]

//! A lite-07 subscription whose tail forgot which groups it accounted for gives its track back.
//! That says nothing against the route, so a relay with only one asks it again rather than
//! leaving its readers waiting for a route change that never comes.

use crate::support;
use moq_net::frame::Frame;
use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::track::{self, Info, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin};
use support::harness::{peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// How many separate runs of groups a tail holds before it forgets its lowest.
const MAX_RUNS: u64 = 4096;

/// How many groups are written between reads.
const BATCH: u64 = 64;

/// The type byte of a lite Subscribe Stream.
const SUBSCRIBE: u8 = 2;

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

/// Write group `key` whatever the track holds, naming nothing around it, and finish it.
fn create(track: &track::Requests, key: u64) {
	let at = Timestamp::new(key, Timescale::MILLI).unwrap();
	track.create_group(Frame::new(at, &b"x"[..])).unwrap().finish().unwrap();
}

/// The next group `reader` gets, or `None` at the track's end.
async fn next(reader: &mut track::Subscriber) -> Option<u64> {
	kio::clock::timeout(TIMEOUT, reader.recv_group())
		.await
		.expect("the reader hung")
		.unwrap()
		.map(|group| group.start)
}

/// The relay's only route finishes a track whose groups landed in more separate runs than the
/// relay's tail holds. The reader gets every group and the end, on a fresh subscription.
#[kio::test]
async fn a_single_route_relay_recovers_from_lost_proof() {
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let pair = peer("moq-lite-07".parse::<Version>().unwrap(), &publisher, &relay).await;
	let route = publisher.route("room", origin::RouteOptions::hidden()).unwrap();
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let track = route.broadcast().create_track("video", info).unwrap();
	let writer = track.requests();
	route.announce().unwrap();
	let remote = kio::clock::timeout(TIMEOUT, relay.consume().follow("room", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.expect("the broadcast resolves");
	let everything = Subscription::default().with_ranges([support::keys(0..)]);
	let mut reader = kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().subscribe(everything))
		.await
		.expect("subscribe timeout")
		.unwrap();

	// Every even group lands before any odd one, so each is a run of its own.
	let runs = MAX_RUNS + BATCH;
	for parity in [0, 1] {
		let mut got = BTreeSet::new();
		for run in 0..runs {
			create(&writer, 2 * run + parity);
			// Read along, a batch at a time.
			if run % BATCH == BATCH - 1 {
				for _ in 0..BATCH {
					got.insert(next(&mut reader).await.expect("the track is live"));
				}
			}
		}
		assert_eq!(got, (0..runs).map(|run| 2 * run + parity).collect());
	}
	let subscribed = || {
		pair.client_transport
			.bidi_types()
			.iter()
			.chain(&pair.server_transport.bidi_types())
			.filter(|kind| **kind == SUBSCRIBE)
			.count()
	};
	let before = subscribed();
	let _finished = track.finish().unwrap();

	assert_eq!(next(&mut reader).await, None);
	assert!(subscribed() > before, "the tail never lost its proof");
}
