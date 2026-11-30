#![cfg(feature = "async")]

//! An endpoint linked to two CDNs uses its preferred one and fails over to the next.
//!
//! A publisher `P` pushes one broadcast, under one identity, to CDN relays `A` and `B`. A
//! subscriber `S` links to both, ranking `A` first by demoting `B` with
//! [`origin::Producer::with_priority`] while pricing `B` cheaper, so only the
//! preference puts `A` ahead. A lite-07 route ranks by the lowest preference on its path,
//! and `P`'s links to both CDNs are neutral, so promoting `A` instead would gain nothing. Losing `A` moves `S` to `B`, and `A` returning moves it
//! back. Between lite-07 routes, which carry the identity, each move resumes the
//! subscription. A moq-transport `B` carries none, so `S` mints one for it, and the move
//! onto it is a restart that ends the subscription rather than stitching onto it.

use crate::WithMax as _;
use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use futures::{StreamExt, channel::mpsc};
use moq_net::{Error, Timestamp, Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> track::Info {
	track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Frames per group.
const FRAMES: u64 = 4;

/// The preferred CDN's hop.
const A: u64 = 2;

/// What `S` pays for its link to `A`, which costs every route through it at least this.
const A_COST: u64 = 100;

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Let every task settle. Time is paused, so this returns once the runtime is idle.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// `P` pushes everything it publishes to `cdn`.
async fn push(version: Version, publisher: &origin::Producer, cdn: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(cdn.clone());
	connect_mock(options).await
}

/// `S` dials `cdn`, ranking it `preference` and pricing it `cost`.
async fn dial(
	version: Version,
	cdn: &origin::Producer,
	subscriber: &origin::Producer,
	preference: i8,
	cost: u64,
) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(cdn.consume());
	options.client_subscribe = Some(subscriber.clone().with_priority(origin::Priority::new(preference)));
	options.cost = Some(cost);
	connect_mock(options).await
}

fn kill(pair: MockPair) {
	pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
	pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
}

fn payload(group: u64, frame: u64) -> Vec<u8> {
	format!("{group}.{frame}").into_bytes()
}

fn timestamp(group: u64, frame: u64) -> Timestamp {
	Timestamp::from_micros(1_000_000 + group * 100_000 + frame * 1_000).unwrap()
}

/// A frame as the reader saw it.
type Delivery = (u64, moq_net::Result<(Timestamp, Vec<u8>)>);

/// Read every group in full, reporting each frame as it arrives.
fn read(mut sub: track::Subscriber) -> mpsc::UnboundedReceiver<Delivery> {
	let (tx, rx) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		loop {
			let mut group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				Ok(None) => return,
				Err(err) => {
					let _ = tx.unbounded_send((u64::MAX, Err(err)));
					return;
				}
			};
			loop {
				match group.read_frame().await {
					Ok(Some(frame)) => {
						if tx
							.unbounded_send((group.start, Ok((frame.timestamp, frame.payload.to_vec()))))
							.is_err()
						{
							return;
						}
					}
					Ok(None) => break,
					Err(err) => {
						let _ = tx.unbounded_send((group.start, Err(err)));
						break;
					}
				}
			}
		}
	});
	rx
}

/// The next frame the reader reports, failing on an error or a hang.
async fn next(rx: &mut mpsc::UnboundedReceiver<Delivery>) -> (u64, Timestamp, Vec<u8>) {
	let (group, frame) = kio::clock::timeout(Duration::from_secs(10), rx.next())
		.await
		.expect("reader hung")
		.expect("reader ended");
	let (timestamp, payload) = frame.unwrap_or_else(|err| panic!("group {group} failed: {err}"));
	(group, timestamp, payload)
}

/// Whether the route passes through the preferred CDN, the only link priced at
/// [`A_COST`]: a lite-07 route names its origin node rather than the relays between.
fn via_a(announce: &origin::RouteEvent) -> bool {
	let route = match announce {
		origin::RouteEvent {
			kind: origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart,
			announce: a,
			..
		} => &a.route,
		origin::RouteEvent {
			kind: origin::RouteKind::End | origin::RouteKind::Offline,
			..
		} => return false,
		other => panic!("unexpected route event {other:?}"),
	};
	route.cost().value() >= A_COST
}

struct Topology {
	publisher: origin::Producer,
	cdn_a: origin::Producer,
	cdn_b: origin::Producer,
	subscriber: origin::Producer,
	track: track::Producer,
	_broadcast: moq_net::origin::Route,
	_pushes: Vec<MockPair>,
	s_to_a: Option<MockPair>,
	s_to_b: MockPair,
	key: u64,
}

impl Topology {
	/// `P` pushes `live` to `A` over lite-07 and to `B` over `secondary`; `S` dials both,
	/// preferring `A` but pricing `B` cheaper.
	async fn new(secondary: Version) -> Self {
		let lite: Version = "moq-lite-07-wip".parse().unwrap();
		let publisher = produce_origin(1);
		let cdn_a = produce_origin(A);
		let cdn_b = produce_origin(3);
		let subscriber = produce_origin(4);

		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();

		let pushes = vec![
			push(lite, &publisher, &cdn_a).await,
			push(secondary, &publisher, &cdn_b).await,
		];
		let s_to_a = dial(lite, &cdn_a, &subscriber, 0, A_COST).await;
		let s_to_b = dial(secondary, &cdn_b, &subscriber, -1, 1).await;
		settle().await;

		Self {
			publisher,
			cdn_a,
			cdn_b,
			subscriber,
			track,
			_broadcast: broadcast,
			_pushes: pushes,
			s_to_a: Some(s_to_a),
			s_to_b,
			key: 0,
		}
	}

	async fn subscribe(&self) -> mpsc::UnboundedReceiver<Delivery> {
		let remote = self.subscriber.consume().request("live", None).await.unwrap();
		let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
		read(remote.track("video").unwrap().subscribe(prefs).await.unwrap())
	}

	/// Write one full group, returning what the reader should see.
	fn group(&mut self) -> Vec<(u64, Vec<u8>)> {
		let key = self.key;
		self.key += 1;
		let mut group = self
			.track
			.append_group(Frame::new(timestamp(key, 0), payload(key, 0)))
			.unwrap();
		let mut written = vec![(group.start, payload(key, 0))];
		for frame in 1..FRAMES {
			group
				.write_frame(Frame::new(timestamp(key, frame), payload(key, frame)))
				.unwrap();
			written.push((group.start, payload(key, frame)));
		}
		group.finish().unwrap();
		written
	}

	/// Write a group while `B` holds back everything it sends `S`: it arrives only if
	/// `A` serves it.
	async fn group_through_a(&mut self, rx: &mut mpsc::UnboundedReceiver<Delivery>) -> Vec<(u64, Vec<u8>, Timestamp)> {
		self.s_to_b.server_transport.hold_unis();
		let written = self.group();
		let mut seen = Vec::new();
		for _ in &written {
			let (group, timestamp, payload) = next(rx).await;
			seen.push((group, payload, timestamp));
		}
		self.s_to_b.server_transport.release_unis();
		seen
	}

	/// Write a group and read it back, whichever CDN serves it.
	async fn group_anywhere(&mut self, rx: &mut mpsc::UnboundedReceiver<Delivery>) -> Vec<(u64, Vec<u8>, Timestamp)> {
		let written = self.group();
		let mut seen = Vec::new();
		for _ in &written {
			let (group, timestamp, payload) = next(rx).await;
			seen.push((group, payload, timestamp));
		}
		seen
	}

	async fn lose_a(&mut self) {
		kill(self.s_to_a.take().unwrap());
		settle().await;
	}

	async fn restore_a(&mut self) {
		let lite: Version = "moq-lite-07-wip".parse().unwrap();
		self.s_to_a = Some(dial(lite, &self.cdn_a, &self.subscriber, 0, A_COST).await);
		settle().await;
	}
}

/// Every frame once, in order, with no timestamp rewinding. Each group is keyed by its frame
/// 0's millisecond.
fn assert_continuous(seen: &[(u64, Vec<u8>, Timestamp)], groups: u64) {
	let expected: Vec<_> = (0..groups)
		.flat_map(|group| (0..FRAMES).map(move |frame| (1_000 + group * 100, payload(group, frame))))
		.collect();
	let frames: Vec<_> = seen.iter().map(|(group, frame, _)| (*group, frame.clone())).collect();
	assert_eq!(frames, expected);
	for pair in seen.windows(2) {
		assert!(pair[0].2 < pair[1].2, "timestamp rewound at {pair:?}");
	}
}

/// Two CDNs under one identity, `B` over `secondary`: `S` reads through `A` although `B` is
/// cheaper, resumes on `B` when `A` goes, and moves back once `A` returns, every frame once.
async fn fails_over_and_back(secondary: &str) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let mut topology = Topology::new(secondary.parse().unwrap()).await;
		let mut announced = topology.subscriber.consume().routes();
		let start = announced.next().await.expect("announced");
		assert!(
			matches!(
				start,
				origin::RouteEvent {
					kind: origin::RouteKind::Start,
					..
				}
			) && via_a(&start),
			"the preferred CDN wins over the cheaper one: {start:?}"
		);

		let mut rx = topology.subscribe().await;
		let mut seen = topology.group_through_a(&mut rx).await;

		topology.lose_a().await;
		let update = announced.next().await.expect("announced");
		assert!(
			matches!(
				update,
				origin::RouteEvent {
					kind: origin::RouteKind::Update,
					..
				}
			) && !via_a(&update),
			"same identity over B: {update:?}"
		);
		seen.extend(topology.group_anywhere(&mut rx).await);

		topology.restore_a().await;
		let update = announced.next().await.expect("announced");
		assert!(
			matches!(
				update,
				origin::RouteEvent {
					kind: origin::RouteKind::Update,
					..
				}
			) && via_a(&update),
			"back on A: {update:?}"
		);
		seen.extend(topology.group_through_a(&mut rx).await);

		assert_continuous(&seen, 3);
		settle().await;
		assert!(rx.try_recv().is_err(), "trailing delivery");
		drop((topology.publisher, topology.cdn_b));
	})
	.await
	.expect("timed out");
}

#[kio::test]
async fn preferred_cdn_fails_over_and_back() {
	fails_over_and_back("moq-lite-07-wip").await;
}

/// A moq-transport `B` carries no identity, so `S` mints one for its route and losing `A`
/// is a restart onto another stream: the track ends with no frame of `B`'s.
async fn restarts_across_protocols(secondary: &str) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let mut topology = Topology::new(secondary.parse().unwrap()).await;
		let mut announced = topology.subscriber.consume().routes();
		let start = announced.next().await.expect("announced");
		assert!(via_a(&start), "{start:?}");

		let mut rx = topology.subscribe().await;
		let seen = topology.group_through_a(&mut rx).await;
		assert_continuous(&seen, 1);

		topology.lose_a().await;
		let update = announced.next().await.expect("announced");
		assert!(
			matches!(
				update,
				origin::RouteEvent {
					kind: origin::RouteKind::Restart,
					..
				}
			) && !via_a(&update),
			"another identity over B: {update:?}"
		);
		topology.group();
		settle().await;
		let rest: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
		assert!(
			matches!(
				rest.as_slice(),
				[(u64::MAX, Err(Error::Session(moq_net::SessionError::Cancel)))]
			),
			"the old route did not end its track: {rest:?}"
		);
		let mut fresh = topology.subscribe().await;
		let (key, _, bytes) = next(&mut fresh).await;
		// Group 1 starts at its first frame, 1.1s in.
		assert_eq!(key, 1_100, "the fresh subscription joins the current group");
		assert_eq!(bytes, payload(1, 0));
		drop((topology.publisher, topology.cdn_b));
	})
	.await
	.expect("timed out");
}

#[kio::test]
async fn transport_secondary_restarts() {
	restarts_across_protocols("moq-transport-22").await;
}

/// The same over the oldest supported moq-transport draft.
#[kio::test]
async fn transport_18_secondary_restarts() {
	restarts_across_protocols("moq-transport-18").await;
}
