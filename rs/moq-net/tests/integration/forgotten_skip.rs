#![cfg(feature = "async")]

//! A relay whose live readers folded, or which forgot, what a wider reader asks back hands it over
//! rather than leaving an ordered reader waiting until the track ends. Mirrored in
//! js/net/src/lite/forgotten_skip.test.ts.

use crate::support;
use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::track::{Info, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin, track};
use support::harness::{MockPair, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// How long relay 0 keeps what nobody touches.
const EXPIRY: Duration = Duration::from_secs(5);

/// Milliseconds between groups, whose keys are their media time.
const INTERVAL: u64 = 500;

/// The first group, and the first one read back.
const FIRST: u64 = 10_000;
const WIDE: u64 = 11_000;

/// The type byte of a lite Subscribe Stream.
const SUBSCRIBE: u8 = 2;

fn node(hop: u64, pool: cache::Pool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = pool;
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

/// Append the group at `key`, which skips every key since the group below, and finish it.
fn append(source: &track::Producer, key: u64) {
	let at = Timestamp::new(key, Timescale::MILLI).unwrap();
	source
		.append_group(Frame::new(at, &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
}

async fn subscribe(origin: &origin::Producer, range: Range) -> track::Subscriber {
	let remote = kio::clock::timeout(TIMEOUT, origin.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.expect("the broadcast resolves");
	let wanted = Subscription::default().with_ranges([range]);
	kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().subscribe(wanted))
		.await
		.expect("subscribe timeout")
		.unwrap()
}

fn subscribes(pair: &MockPair) -> usize {
	pair.client_transport
		.bidi_types()
		.iter()
		.chain(&pair.server_transport.bidi_types())
		.filter(|kind| **kind == SUBSCRIBE)
		.count()
}

/// The publisher's groups land every [`INTERVAL`] while a live reader keeps relay 0's one
/// subscription open, until relay 0 forgot the early groups and the skips between them. A reader
/// behind relay 1 then reads in order from [`WIDE`] while the track goes on. Returns how many
/// SUBSCRIBEs that cost upstream of relay 0.
async fn read_back(groups: u64) -> usize {
	let version = || "moq-lite-07".parse::<Version>().unwrap();
	let publisher = node(1, cache::Pool::unbounded());
	let relay0 = node(2, cache::Pool::new(cache::Config::default().with_expiry(EXPIRY)));
	let relay1 = node(3, cache::Pool::unbounded());
	let upstream = peer(version(), &publisher, &relay0).await;

	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	append(&source, FIRST);

	// Both relays follow the live edge throughout.
	let live = Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::ZERO),
	});
	let _feed0 = subscribe(&relay0, live).await;
	let mut newest = FIRST;
	let mut beat = async || {
		newest += INTERVAL;
		append(&source, newest);
		kio::clock::sleep(Duration::from_millis(INTERVAL)).await;
		newest
	};
	for _ in 0..groups {
		beat().await;
	}
	let _downstream = peer(version(), &relay0, &relay1).await;
	let mut feed1 = subscribe(&relay1, live).await;
	for _ in 0..4 {
		beat().await;
		while kio::clock::timeout(Duration::from_millis(1), feed1.recv_group())
			.await
			.is_ok()
		{}
	}

	let before = subscribes(&upstream);
	let mut wide = subscribe(&relay1, support::keys(WIDE..)).await.ordered();
	let edge = beat().await;
	for want in (WIDE..=edge).step_by(INTERVAL as usize) {
		let read = async {
			let mut next = std::pin::pin!(wide.next_group());
			// The track goes on, so only its end would release a reader stuck at a gap.
			for _ in 0..20 {
				if let Ok(group) = kio::clock::timeout(Duration::from_millis(1), next.as_mut()).await {
					return Some(group);
				}
				beat().await;
			}
			None
		};
		let group = (read.await).unwrap_or_else(|| panic!("the reader waits at {want} for the track's end"));
		assert_eq!(group.unwrap().unwrap().start, want);
	}
	subscribes(&upstream) - before
}

#[kio::test]
async fn an_ordered_reader_passes_a_skip_its_relay_forgot() {
	let short = read_back(16).await;
	let long = read_back(40).await;
	assert_eq!(long, short, "recovery is asked by the run, never by the gap");
}
