#![cfg(feature = "async")]

//! A read of a whole subscription failing with SKIP, one group's verdict, names no other group
//! skipped: a relay sharing its upstream subscription between viewers keeps serving the rest.

use crate::support;

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Info, Range, Start, Subscription};
use moq_net::{Error, StreamError, Timescale, Timestamp, Version, broadcast, group, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);
const LATENCY: Duration = Duration::from_millis(5);

/// The first byte of a lite-07 Subscribe Stream.
const SUBSCRIBE: u8 = 2;

/// The group still being written throughout.
const OPEN: u64 = 1000;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

async fn link(from: &origin::Producer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.latency = LATENCY;
	connect_mock(options).await
}

fn frame(ms: u64) -> Frame {
	Frame::new(Timestamp::from_millis(ms).unwrap(), b"x".as_slice())
}

async fn subscribe(broadcast: &broadcast::Consumer, range: Range) -> track::Subscriber {
	let wanted = Subscription::default().with_ranges([range]);
	let subscribing = broadcast.track("video").unwrap().subscribe(wanted);
	kio::clock::timeout(TIMEOUT, subscribing).await.unwrap().unwrap()
}

/// Read `group` to its end, returning how many frames it held.
async fn read(mut group: group::Consumer) -> Result<usize, Error> {
	let mut frames = 0;
	while kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("the group ends")?
		.is_some()
	{
		frames += 1;
	}
	Ok(frames)
}

#[kio::test]
async fn a_subscription_refused_with_skip_skips_no_open_group() {
	let (publisher, relay, near, far) = (origin(1), origin(2), origin(3), origin(4));
	let route = publisher.route("bcast", origin::RouteOptions::hidden()).unwrap();
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	let requests = source.requests();
	let refusing = kio::clock::sim::spawn(async move {
		while let Ok(Some(fill)) = requests.requested_fill().await {
			fill.refuse_groups(fill.start().group..fill.end(), Error::Stream(StreamError::Skip));
		}
	});

	let upstream = link(&publisher, &relay).await;
	let _links = [link(&relay, &near).await, link(&relay, &far).await];
	let mut viewers = Vec::new();
	for viewer in [&near, &far] {
		let mut follow = viewer.consume().follow("bcast", None).unwrap();
		let remote = kio::clock::timeout(TIMEOUT, follow.available()).await.unwrap();
		viewers.push(remote.unwrap().unwrap());
	}

	let mut open = source.append_group(frame(OPEN)).unwrap();
	let mut live = subscribe(&viewers[0], Range::from(Start::LATEST)).await;
	let held = kio::clock::timeout(TIMEOUT, live.recv_group())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(held.start, OPEN);

	// Before every group held, so the publisher's handler is asked for the time, and refuses.
	let _refused = subscribe(&viewers[1], Range::from(Start::Time(500))).await;
	kio::clock::sleep(LATENCY * 20).await;
	let asked = upstream.client_transport.bidi_types();
	let asked = asked.into_iter().filter(|kind| *kind == SUBSCRIBE).count();
	assert!(
		asked < 20,
		"a refused subscription was asked {asked} times in {LATENCY:?} * 20"
	);

	open.write_frame(frame(OPEN + 1)).unwrap();
	open.finish().unwrap();
	let fetched = viewers[1].track("video").unwrap().fetch_group(OPEN, None);
	let fetched = kio::clock::timeout(TIMEOUT, fetched).await.expect("the fetch resolves");
	assert_eq!(read(fetched.expect("the group exists")).await.unwrap(), 2);
	let held = read(held).await;
	assert!(!matches!(held, Err(Error::Stream(StreamError::Skip))), "{held:?}");
	refusing.abort();
}
