//! A subscription survives its route changing, end to end over real sessions.
//!
//! A publisher `P` is pulled by two relays `A` and `B`, both of which re-advertise
//! it to the subscribing relay `R`. Both routes carry `P`'s identity, so `R` may resume
//! a subscription served through one onto the other. The reader on `R` must see
//! every frame exactly once, in order, whether the route changes between groups or
//! in the middle of one, and however it changes.
//!
//! Only lite-07 carries the identity. Older lite versions and moq-transport carry none,
//! so `R` mints one per route and cannot tell the two serve the same bytes: its
//! subscription stays on its route and ends with it, while a better route restarts the
//! path for new requests.
//!
//! Two publishers sharing one stable identity, a redundant pair, are one source the
//! same way.

use crate::WithMax as _;
use crate::support;
use moq_net::frame::Frame;
use support::AppendNext;
use support::AtStart;

use std::collections::BTreeMap;
use std::time::Duration;

use futures_channel::mpsc;
use futures_util::StreamExt;
use moq_net::{Error, Timestamp, Version, group, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track with no publisher max age: the frames written here carry timestamps,
/// and superseded groups stay readable.
pub(super) fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Frames per group.
const FRAMES: u64 = 4;

pub(super) fn produce_origin(hop: u64) -> origin::Producer {
	produce(hop, true)
}

/// An origin that never forwards what it learned, as an application's.
pub(super) fn produce_app(hop: u64) -> origin::Producer {
	produce(hop, false)
}

fn produce(hop: u64, proxy: bool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = proxy;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Have `to` pull everything `from` publishes.
pub(super) async fn link(version: Version, from: &origin::Producer, to: &origin::Producer) -> MockPair {
	priced_link(version, from, to, None).await
}

/// [`link`], with `to` pricing the link at `cost` when given.
pub(super) async fn priced_link(
	version: Version,
	from: &origin::Producer,
	to: &origin::Producer,
	cost: Option<u64>,
) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.cost = cost;
	connect_mock(options).await
}

pub(super) fn payload(group: u64, frame: u64) -> Vec<u8> {
	format!("{group}.{frame}").into_bytes()
}

/// [`payload`], prefixed with the publisher that wrote it.
fn tagged(name: &str, group: u64, frame: u64) -> Vec<u8> {
	format!("{name}:{group}.{frame}").into_bytes()
}

/// Let every task settle. Time is paused, so this returns once the runtime is idle.
pub(super) async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// How the serving route goes away (or is beaten).
#[derive(Clone, Copy, Debug)]
enum Trigger {
	/// The session to `A` dies abruptly.
	Disconnect,
	/// `A` loses the broadcast and withdraws it, while its session to `R` stays up.
	Unannounce,
	/// `R` gains a direct (shorter) route to `P` while `A` stays healthy.
	BetterRoute,
	/// The direct route from [`Trigger::BetterRoute`] dies, sending the track back.
	BetterRouteDies,
}

/// Where in the stream the route changes.
#[derive(Clone, Copy, Debug)]
enum Position {
	/// After a group finished, before the next one starts.
	BetweenGroups,
	/// After the reader saw half of an open group.
	MidGroup,
}

struct Topology {
	version: Version,
	publisher: origin::Producer,
	relay_b: origin::Producer,
	subscriber: origin::Producer,
	_broadcast: moq_net::origin::Route,
	track: track::Producer,
	p_to_a: Option<MockPair>,
	a_to_r: Option<MockPair>,
	direct: Option<MockPair>,
	_links: Vec<MockPair>,
}

impl Topology {
	/// `P -> A -> R` serving, with `P -> B` pulled and `B -> R` connected after the
	/// subscription started on `A`, so `A` is the incumbent.
	async fn new(version: Version) -> (Self, track::Subscriber) {
		let publisher = produce_origin(1);
		let relay_a = produce_origin(2);
		let relay_b = produce_origin(3);
		let subscriber = produce_origin(4);

		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();

		let p_to_a = link(version, &publisher, &relay_a).await;
		let p_to_b = link(version, &publisher, &relay_b).await;
		let a_to_r = link(version, &relay_a, &subscriber).await;

		let consumer = subscriber.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
		let sub = remote.track("video").unwrap().subscribe(prefs).await.unwrap();

		let topology = Self {
			version,
			publisher,
			relay_b,
			subscriber,
			_broadcast: broadcast,
			track,
			p_to_a: Some(p_to_a),
			a_to_r: Some(a_to_r),
			direct: None,
			_links: vec![p_to_b],
		};
		(topology, sub)
	}

	/// Connect the standby route `B -> R`, priced strictly worse than `A`'s so it
	/// never wins while `A`'s stands.
	async fn standby(&mut self) {
		let b_to_r = priced_link(self.version, &self.relay_b, &self.subscriber, Some(1_000)).await;
		self._links.push(b_to_r);
		settle().await;
	}

	async fn trigger(&mut self, trigger: Trigger) {
		match trigger {
			Trigger::Disconnect => {
				let pair = self.a_to_r.take().unwrap();
				pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
				pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
			}
			Trigger::Unannounce => {
				let pair = self.p_to_a.take().unwrap();
				pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
				pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
			}
			Trigger::BetterRoute => {
				self.direct = Some(link(self.version, &self.publisher, &self.subscriber).await);
			}
			Trigger::BetterRouteDies => {
				let pair = self.direct.take().unwrap();
				pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
				pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
			}
		}
		settle().await;
	}
}

/// A frame as the reader saw it: its group, then its timestamp and payload.
pub(super) type Delivery = (u64, moq_net::Result<(Timestamp, Vec<u8>)>);

/// Read every group in full, one after another, reporting each frame as it arrives.
pub(super) fn read(sub: track::Subscriber) -> mpsc::UnboundedReceiver<Delivery> {
	read_groups(sub, false, None)
}

/// [`read`], reading each group in its own task so the reader keeps up: a newest-first
/// subscription hands a sequential reader only the live edge once it lands, leaving a
/// backlog behind it to age out.
pub(super) fn read_concurrently(sub: track::Subscriber) -> mpsc::UnboundedReceiver<Delivery> {
	read_groups(sub, true, None)
}

pub(super) fn read_groups(
	mut sub: track::Subscriber,
	concurrently: bool,
	mut first: Option<mpsc::UnboundedSender<group::Consumer>>,
) -> mpsc::UnboundedReceiver<Delivery> {
	let (tx, rx) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		loop {
			let group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				// Group tasks still hold senders: close the channel so a clean end reads as one.
				Ok(None) => return tx.close_channel(),
				Err(err) => {
					let _ = tx.unbounded_send((u64::MAX, Err(err)));
					return;
				}
			};
			if tx.is_closed() {
				return;
			}
			if let Some(first) = first.take() {
				first.unbounded_send(group.clone()).unwrap();
			}
			let forward = forward_group(group, tx.clone());
			if concurrently {
				kio::clock::sim::spawn(async move {
					forward.await;
				});
			} else if !forward.await {
				return;
			}
		}
	});
	rx
}

/// Report each frame of `group` until it ends or fails, returning whether the reader still listens.
async fn forward_group(mut group: group::Consumer, tx: mpsc::UnboundedSender<Delivery>) -> bool {
	loop {
		let frame = match group.read_frame().await {
			Ok(Some(frame)) => Ok((frame.timestamp, frame.payload.to_vec())),
			Ok(None) => return true,
			Err(err) => Err(err),
		};
		let failed = frame.is_err();
		if tx.unbounded_send((group.start, frame)).is_err() {
			return false;
		}
		if failed {
			return true;
		}
	}
}

/// Wait for the next frame the reader reports, failing on an error or a hang.
pub(super) async fn next(rx: &mut mpsc::UnboundedReceiver<Delivery>) -> (u64, Vec<u8>) {
	let (group, _, payload) = next_timed(rx).await;
	(group, payload)
}

/// [`next`], keeping the frame's timestamp.
async fn next_timed(rx: &mut mpsc::UnboundedReceiver<Delivery>) -> (u64, Timestamp, Vec<u8>) {
	let (group, frame) = kio::clock::timeout(Duration::from_secs(10), rx.next())
		.await
		.expect("reader hung")
		.expect("reader ended");
	let (timestamp, payload) = frame.unwrap_or_else(|err| panic!("group {group} failed: {err}"));
	(group, timestamp, payload)
}

async fn route_change(version: &str, trigger: Trigger, position: Position) {
	let version: Version = version.parse().unwrap();
	let (mut topology, sub) = Topology::new(version).await;
	let mut rx = read(sub);
	topology.standby().await;

	let mut expected = Vec::new();
	let mut seen = Vec::new();

	// Group 0 in full through `A`.
	let mut group = support::LazyGroup::append(&topology.track);
	for frame in 0..FRAMES {
		group.write_frame(group.at_start(), payload(0, frame)).unwrap();
		expected.push((0, payload(0, frame)));
		seen.push(next(&mut rx).await);
	}
	group.finish().unwrap();

	// Group 1: half through `A`, then the route changes. Between groups, the change
	// lands before the group starts at all.
	let split = match position {
		Position::BetweenGroups => 0,
		Position::MidGroup => FRAMES / 2,
	};
	if split == 0 {
		topology.trigger(trigger).await;
	}
	let mut group = support::LazyGroup::append(&topology.track);
	for frame in 0..FRAMES {
		if frame == split && split != 0 {
			topology.trigger(trigger).await;
		}
		group.write_frame(group.at_start(), payload(1, frame)).unwrap();
		expected.push((1, payload(1, frame)));
		seen.push(next(&mut rx).await);
	}
	group.finish().unwrap();

	// Group 2 entirely through the replacement.
	let mut group = support::LazyGroup::append(&topology.track);
	for frame in 0..FRAMES {
		group.write_frame(group.at_start(), payload(2, frame)).unwrap();
		expected.push((2, payload(2, frame)));
		seen.push(next(&mut rx).await);
	}
	group.finish().unwrap();

	let render = |frames: &[(u64, Vec<u8>)]| {
		frames
			.iter()
			.map(|(group, frame)| format!("{group}:{}", String::from_utf8_lossy(frame)))
			.collect::<Vec<_>>()
			.join(" ")
	};
	assert_eq!(render(&seen), render(&expected), "{version} {trigger:?} {position:?}");

	// Nothing trails: no duplicate group or frame arrives later.
	settle().await;
	assert!(
		rx.try_recv().is_err(),
		"{version} {trigger:?} {position:?}: trailing delivery"
	);
}

/// The route changes again and again in one stream, each time mid-group: a direct
/// route beats `A`, then dies, then `A`'s session dies too, leaving `B`. The reader
/// still sees every frame exactly once.
async fn route_flaps(version: &str) {
	let version: Version = version.parse().unwrap();
	let (mut topology, sub) = Topology::new(version).await;
	let mut rx = read(sub);
	topology.standby().await;

	let triggers = [Trigger::BetterRoute, Trigger::BetterRouteDies, Trigger::Disconnect];
	let mut expected = Vec::new();
	let mut seen = Vec::new();
	let mut group = support::LazyGroup::append(&topology.track);
	for frame in 0..FRAMES * (triggers.len() as u64 + 1) {
		if frame % FRAMES == FRAMES / 2
			&& let Some(trigger) = triggers.get((frame / FRAMES) as usize)
		{
			topology.trigger(*trigger).await;
		}
		group.write_frame(group.at_start(), payload(0, frame)).unwrap();
		expected.push((0, payload(0, frame)));
		seen.push(next(&mut rx).await);
	}
	group.finish().unwrap();

	assert_eq!(seen, expected, "{version}");
	settle().await;
	assert!(rx.try_recv().is_err(), "{version}: trailing delivery");
}

/// A wire without identities: the subscription stays on `A` while `B` stands by, and
/// ends when `A`'s route goes instead of resuming through `B`. A re-request then
/// lands on `B`.
async fn route_dies_without_identities(version: &str, trigger: Trigger) {
	let version: Version = version.parse().unwrap();
	let (mut topology, sub) = Topology::new(version).await;
	let mut rx = read(sub);
	topology.standby().await;

	let mut group = support::LazyGroup::append(&topology.track);
	for frame in 0..FRAMES {
		group.write_frame(group.at_start(), payload(0, frame)).unwrap();
		assert_eq!(next(&mut rx).await, (0, payload(0, frame)), "{version}");
	}
	group.finish().unwrap();

	topology.trigger(trigger).await;
	let mut group = topology.track.append_next(payload(1, 0)).unwrap();
	settle().await;
	match kio::clock::timeout(Duration::from_secs(10), rx.next())
		.await
		.expect("reader hung")
	{
		Some((_, Err(_))) => {}
		None => panic!("{version} {trigger:?}: route loss ended the subscription cleanly"),
		Some((group, Ok((_, frame)))) => panic!(
			"{version} {trigger:?}: resumed through another route at {group}:{}",
			String::from_utf8_lossy(&frame)
		),
	}

	let remote = topology
		.subscriber
		.consume()
		.request("live", None)
		.await
		.expect("B serves a re-request");
	let sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
	let mut rx = read(sub);
	group.write_frame(Frame::new(group.at_start(), payload(1, 1))).unwrap();
	group.finish().unwrap();
	let _group = topology.track.append_next(payload(2, 0)).unwrap();
	while next(&mut rx).await != (2, payload(2, 0)) {}
}

/// `P1 -> A -> R` serves `live`, while `P2 -> B -> R` stands by under another
/// identity. A follower on `D`, one wire hop beyond `R`, sees the version's restart
/// when `A`'s session dies or it withdraws the route after losing `P1`. Its old
/// subscription fails, and a fresh request reads `P2`'s own bytes.
async fn route_dies_across_identities(version: &str, trigger: Trigger) {
	let version: Version = version.parse().unwrap();
	let publisher_a = produce_origin(1);
	let publisher_b = produce_origin(2);
	let relay_a = produce_origin(3);
	let relay_b = produce_origin(4);
	let relay = produce_origin(5);
	let downstream = produce_origin(6);
	let broadcast_a = publisher_a
		.route("live", moq_net::origin::RouteOptions::default())
		.unwrap();
	let broadcast_b = publisher_b
		.route("live", moq_net::origin::RouteOptions::default())
		.unwrap();
	let track_a = broadcast_a.broadcast().create_track("video", timed()).unwrap();
	let track_b = broadcast_b.broadcast().create_track("video", timed()).unwrap();
	assert_ne!(broadcast_a.identity(), broadcast_b.identity());

	let p_to_a = link(version, &publisher_a, &relay_a).await;
	let _p_to_b = link(version, &publisher_b, &relay_b).await;
	let a_to_r = link(version, &relay_a, &relay).await;
	let _r_to_d = link(version, &relay, &downstream).await;
	let consumer = downstream.consume();
	// Restart versus end and start is wire-level, which only the route stream shows.
	let mut announced = consumer.routes();
	match announced.next().await.expect("announced") {
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} => assert_eq!(announce.prefix.as_str(), "live"),
		other => panic!("{version}: expected the initial start, got {other:?}"),
	}
	let mut follow = consumer.follow("live", None).unwrap();
	let first = follow
		.available()
		.await
		.unwrap()
		.expect("the first change is an identity");
	let sub = first.track("video").unwrap().subscribe(None).await.unwrap();
	let mut rx = read(sub);

	// A local preference keeps `B` on standby even on versions that carry no
	// cost, where equal-length routes of different identities rank by a hash.
	let standby = relay.clone().with_priority(origin::Priority::new(-1));
	let _b_to_r = link(version, &relay_b, &standby).await;
	settle().await;

	let group = track_a.append_next(tagged("A", 0, 0)).unwrap();
	group.finish().unwrap();
	assert_eq!(next(&mut rx).await, (0, tagged("A", 0, 0)), "{version}");

	match trigger {
		Trigger::Disconnect => {
			a_to_r.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			a_to_r.client.abort(Error::Stream(moq_net::StreamError::Cancel));
		}
		Trigger::Unannounce => {
			p_to_a.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			p_to_a.client.abort(Error::Stream(moq_net::StreamError::Cancel));
		}
		other => panic!("unexpected loss trigger: {other:?}"),
	}

	// Inspect the downstream cursor, not R's model: older wires carry end/start,
	// while lite-07 starts the next identity before ending the last. An in-place
	// update must fail here.
	if version.alpn() == "moq-lite-07" {
		match announced.next().await.expect("announced") {
			origin::RouteEvent {
				kind: origin::RouteKind::Restart,
				announce,
				..
			} => {
				assert_eq!(announce.prefix.as_str(), "live");
				assert_eq!(
					announce.route.identity(),
					&broadcast_b.identity(),
					"{version} {trigger:?}: restarted onto the wrong identity"
				);
			}
			other => panic!("{version} {trigger:?}: expected a restart, got {other:?}"),
		}
	} else {
		match announced.next().await.expect("announced") {
			origin::RouteEvent {
				kind: origin::RouteKind::End,
				announce,
				..
			} => assert_eq!(announce.prefix.as_str(), "live"),
			other => panic!("{version} {trigger:?}: expected an end, got {other:?}"),
		}
		match announced.next().await.expect("announced") {
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce,
				..
			} => assert_eq!(announce.prefix.as_str(), "live"),
			other => panic!("{version} {trigger:?}: expected a fresh start, got {other:?}"),
		}
	}

	assert!(
		matches!(rx.next().await, Some((_, Err(_)))),
		"{version} {trigger:?}: the old subscription must fail"
	);
	// Older wires carry the switch as an end then a start, which the follower reports as the
	// path going offline before B.
	if version.alpn() != "moq-lite-07" {
		let ended = follow.available().await.expect("the follow stays open");
		assert!(ended.is_none(), "{version} {trigger:?}: expected the end first");
	}
	let second = follow
		.available()
		.await
		.expect("B serves a re-request")
		.expect("B, not an end");
	assert!(!second.is_clone(&first), "{version}: joined the replaced broadcast");
	let sub = second.track("video").unwrap().subscribe(None).await.unwrap();
	let mut rx = read(sub);
	let group = track_b.append_next(tagged("B", 0, 0)).unwrap();
	group.finish().unwrap();
	assert_eq!(next(&mut rx).await, (0, tagged("B", 0, 0)), "{version} {trigger:?}");
}

/// A wire without identities: a better route is another source. `R` restarts the path, the
/// subscription already on `A` stays there, and a re-request lands on the better route.
async fn better_route_restarts(version: &str) {
	let version: Version = version.parse().unwrap();
	let (mut topology, sub) = Topology::new(version).await;
	let mut rx = read(sub);
	topology.standby().await;
	let consumer = topology.subscriber.consume();
	let mut announced = consumer.routes();
	match announced.next().await.expect("announced") {
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} => assert_eq!(announce.prefix.as_str(), "live"),
		other => panic!("{version}: expected the route, got {other:?}"),
	}

	let mut group = topology.track.append_next(payload(0, 0)).unwrap();
	assert_eq!(next(&mut rx).await, (0, payload(0, 0)), "{version}");
	let incumbent = consumer.request("live", None).await.unwrap();

	topology.trigger(Trigger::BetterRoute).await;
	match announced.next().await.expect("announced") {
		origin::RouteEvent {
			kind: origin::RouteKind::Restart,
			announce,
			..
		} => assert_eq!(announce.prefix.as_str(), "live"),
		other => panic!("{version}: expected a restart, got {other:?}"),
	}

	// The incumbent's subscription carries on through `A`.
	group.write_frame(Frame::new(group.at_start(), payload(0, 1))).unwrap();
	assert_eq!(next(&mut rx).await, (0, payload(0, 1)), "{version}");

	// A re-request resolves the better route on a fresh broadcast.
	let replaced = consumer.request("live", None).await.unwrap();
	assert!(!replaced.is_clone(&incumbent), "{version}: joined the replaced front");
	let sub = replaced.track("video").unwrap().subscribe(None).await.unwrap();
	let mut fresh = read(sub);
	group.finish().unwrap();
	let _group = topology.track.append_next(payload(1, 0)).unwrap();
	while next(&mut fresh).await != (1, payload(1, 0)) {}
	assert_eq!(
		next(&mut rx).await,
		(1, payload(1, 0)),
		"{version}: the incumbent stays"
	);
}

macro_rules! route_change_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			mod $name {
				use super::*;

				async fn run(trigger: Trigger, position: Position) {
					kio::clock::timeout(TEST_TIMEOUT, route_change($version, trigger, position))
						.await
						.expect("timed out");
				}

				#[kio::test]
				async fn disconnect_restarts_another_identity() {
					kio::clock::timeout(TEST_TIMEOUT, route_dies_across_identities($version, Trigger::Disconnect))
						.await
						.expect("timed out");
				}

				#[kio::test]
				async fn unannounce_restarts_another_identity() {
					kio::clock::timeout(TEST_TIMEOUT, route_dies_across_identities($version, Trigger::Unannounce))
						.await
						.expect("timed out");
				}

				#[kio::test]
				async fn disconnect_between_groups() {
					run(Trigger::Disconnect, Position::BetweenGroups).await;
				}

				#[kio::test]
				async fn disconnect_mid_group() {
					run(Trigger::Disconnect, Position::MidGroup).await;
				}

				/// `B` still reaches `P`, so the subscription moves at once.
				#[kio::test]
				async fn unannounce_between_groups() {
					run(Trigger::Unannounce, Position::BetweenGroups).await;
				}

				#[kio::test]
				async fn unannounce_mid_group() {
					run(Trigger::Unannounce, Position::MidGroup).await;
				}

				#[kio::test]
				async fn better_route_between_groups() {
					run(Trigger::BetterRoute, Position::BetweenGroups).await;
				}

				#[kio::test]
				async fn better_route_mid_group() {
					run(Trigger::BetterRoute, Position::MidGroup).await;
				}

			}
		)*
	};
}

route_change_tests! {
	lite_07: "moq-lite-07",
}

macro_rules! pinned_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			mod $name {
				use super::*;

				async fn run(trigger: Trigger) {
					kio::clock::timeout(TEST_TIMEOUT, route_dies_across_identities($version, trigger))
						.await
						.expect("timed out");
				}

				#[kio::test]
				async fn disconnect_restarts_another_identity() {
					run(Trigger::Disconnect).await;
				}

				#[kio::test]
				async fn unannounce_restarts_another_identity() {
					run(Trigger::Unannounce).await;
				}

				/// Two routes to one publication are still different identities on these wires.
				#[kio::test]
				async fn disconnect_ends_the_subscription() {
					kio::clock::timeout(TEST_TIMEOUT, route_dies_without_identities($version, Trigger::Disconnect))
						.await
						.expect("timed out");
				}

				#[kio::test]
				async fn unannounce_ends_the_subscription() {
					kio::clock::timeout(TEST_TIMEOUT, route_dies_without_identities($version, Trigger::Unannounce))
						.await
						.expect("timed out");
				}

				/// A better route under another identity wins new requests and announces as a
				/// restart, while the incumbent's subscriptions continue.
				#[kio::test]
				async fn better_route_keeps_the_incumbent() {
					kio::clock::timeout(TEST_TIMEOUT, better_route_restarts($version))
						.await
						.expect("timed out");
				}
			}
		)*
	};
}

pinned_tests! {
	ietf_18: "moq-transport-18",
	ietf_20: "moq-transport-20",
	ietf_22: "moq-transport-22",
	lite_06: "moq-lite-06",
	lite_05: "moq-lite-05",
	lite_04: "moq-lite-04",
}

/// `P` feeds `A` slowly and `B` promptly, and `R` reads through `A` until that route dies
/// partway through group 1: `A` has handed on (1, 0) and (1, 1) while `P` has already
/// moved on to group 2. `B` (warmed by another reader on `W`) holds everything, so `R`
/// resumes there from (1, 2).
async fn lagging_route_dies(version: Version) {
	async fn lagged(version: Version, from: &origin::Producer, to: &origin::Producer, lag: Duration) -> MockPair {
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(from.consume());
		options.client_subscribe = Some(to.clone());
		options.latency = lag;
		connect_mock(options).await
	}
	async fn subscribe(origin: &origin::Producer) -> track::Subscriber {
		let consumer = origin.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let preferences = track::Subscription::default().with_max(Duration::from_secs(60));
		remote.track("video").unwrap().subscribe(preferences).await.unwrap()
	}
	// A group is keyed by its frame 0's millisecond.
	fn start(key: u64) -> u64 {
		1_000 + key * 100
	}
	fn write(group: &mut support::LazyGroup, key: u64, frame: u64) {
		let timestamp = Timestamp::from_millis(start(key) + frame).unwrap();
		group.write_frame(timestamp, payload(key, frame)).unwrap();
	}

	let (p, a, b, r, w) = (
		produce_origin(1),
		produce_origin(2),
		produce_origin(3),
		produce_origin(4),
		produce_origin(5),
	);
	let broadcast = p.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let p_a = lagged(version, &p, &a, Duration::from_millis(300)).await;
	let p_b = lagged(version, &p, &b, Duration::ZERO).await;
	let a_r = lagged(version, &a, &r, Duration::ZERO).await;
	let b_w = lagged(version, &b, &w, Duration::ZERO).await;
	let warm = read(subscribe(&w).await);
	let mut rx = read(subscribe(&r).await);
	let b_r = lagged(version, &b, &r, Duration::ZERO).await;
	settle().await;

	let mut group = support::LazyGroup::append(&track);
	for frame in 0..4 {
		write(&mut group, 0, frame);
	}
	group.finish().unwrap();
	for frame in 0..4 {
		assert_eq!(next(&mut rx).await, (start(0), payload(0, frame)), "{version}");
	}

	let mut group = support::LazyGroup::append(&track);
	write(&mut group, 1, 0);
	write(&mut group, 1, 1);
	assert_eq!(next(&mut rx).await, (start(1), payload(1, 0)), "{version}");
	assert_eq!(next(&mut rx).await, (start(1), payload(1, 1)), "{version}");
	// P moves on while A is still behind.
	write(&mut group, 1, 2);
	write(&mut group, 1, 3);
	group.finish().unwrap();
	let mut group = support::LazyGroup::append(&track);
	for frame in 0..FRAMES {
		write(&mut group, 2, frame);
	}
	let group = group.finish().unwrap();

	a_r.server.abort(Error::Stream(moq_net::StreamError::Cancel));
	a_r.client.abort(Error::Stream(moq_net::StreamError::Cancel));
	settle().await;
	for (key, frame) in (2..FRAMES)
		.map(|frame| (1, frame))
		.chain((0..FRAMES).map(|frame| (2, frame)))
	{
		let timestamp = Timestamp::from_millis(start(key) + frame).unwrap();
		assert_eq!(
			next_timed(&mut rx).await,
			(start(key), timestamp, payload(key, frame)),
			"{version}"
		);
	}
	settle().await;
	assert!(
		matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
		"{version}: trailing delivery, or the subscription ended"
	);
	let _keep = (broadcast, track, group, p_a, p_b, b_w, b_r, warm, a_r, p, a, b, r, w);
}

#[kio::test]
async fn lite_resumes_after_a_lagging_route_dies() {
	lagging_route_dies("moq-lite-07".parse().unwrap()).await;
}

/// `P` publishes through the relay `O`, which `M1` and `M2` both pull from, and `E`
/// reads through `M1` with `budget`, leaving `M2` cold. `P` writes a one-second group of
/// ten frames every second. `M1` is killed partway through group 4: it falls silent
/// without a close, and each peer notices only at its own idle timeout. `O` notices
/// after group 6, so its copy of the track goes idle and the cancel resets group 7 in
/// flight, which `P` never gave up. `E` notices a quarter second past group 9 and resumes
/// on `M2`, which asks `O` again.
///
/// Returns every frame `E` read after the kill, by group.
async fn undetected_outage(budget: Duration) -> BTreeMap<u64, Vec<String>> {
	const FRAMES: u64 = 10;
	const STEP: Duration = Duration::from_millis(100);
	const KILLED: u64 = 4;
	const O_NOTICES: u64 = 6;
	const E_NOTICES: u64 = 9;

	let version: Version = "moq-lite-07".parse().unwrap();
	let (p, o, m1, m2, e) = (
		produce_origin(1),
		produce_origin(2),
		produce_origin(3),
		produce_origin(4),
		produce_origin(5),
	);
	let broadcast = p.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let p_o = link(version, &p, &o).await;
	let o_m1 = link(version, &o, &m1).await;
	let o_m2 = link(version, &o, &m2).await;
	let m1_e = link(version, &m1, &e).await;

	let consumer = e.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let prefs = track::Subscription::default().with_max(budget);
	let mut rx = read_concurrently(remote.track("video").unwrap().subscribe(prefs).await.unwrap());
	let m2_e = priced_link(version, &m2, &e, Some(1_000)).await;
	settle().await;

	let mut after = BTreeMap::<u64, Vec<String>>::new();
	for key in 0..=E_NOTICES + 3 {
		// Each group starts at its first frame, a second after the last.
		let mut group = support::LazyGroup::append(&track);
		for frame in 0..FRAMES {
			let timestamp = Timestamp::from_millis(key * 1_000 + frame * STEP.as_millis() as u64).unwrap();
			group.write_frame(timestamp, payload(key, frame)).unwrap();
			if key < KILLED || (key, frame) == (KILLED, 0) {
				assert_eq!(next(&mut rx).await, (key * 1_000, payload(key, frame)));
			}
			if (key, frame) == (KILLED, 0) {
				for pair in [&o_m1, &m1_e] {
					pair.client_transport.set_latency(Duration::from_secs(3600));
				}
			}
			kio::clock::sleep(STEP).await;
			if (key, frame) == (E_NOTICES + 1, 0) {
				// Include group 10 in the descending burst. O can receive group 6 anew,
				// restarting its arrival clock. At 9.9 s the media edge is still only
				// 3.9 s past group 5's exclusive end.
				assert!(
					p_o.server_transport.held_unis() > 1,
					"expected a backlog behind group 10"
				);
				p_o.server_transport.release_unis_by_priority();
			}
		}
		group.finish().unwrap();
		if key == O_NOTICES {
			o_m1.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			o_m1.client.abort(Error::Stream(moq_net::StreamError::Cancel));
		}
		if key == E_NOTICES {
			// Off the group boundary, so no group's age sits on the budget.
			kio::clock::sleep(STEP * 5 / 2).await;
			// The groups `O` asks for again reach it newest first, as a congested `P` sends
			// a descending track.
			p_o.server_transport.hold_unis();
			m1_e.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			m1_e.client.abort(Error::Stream(moq_net::StreamError::Cancel));
		}
		while let Ok((group, frame)) = rx.try_recv() {
			let (_, payload) = frame.unwrap_or_else(|err| panic!("group {group} failed: {err}"));
			after
				.entry(group / 1_000)
				.or_default()
				.push(String::from_utf8(payload).unwrap());
		}
	}
	drop((broadcast, p_o, o_m1, o_m2, m1_e, m2_e));
	after
}

/// The rest of group 4 from the frame `E` lacks, then each group in `groups` whole.
fn resumed(groups: std::ops::RangeInclusive<u64>) -> BTreeMap<u64, Vec<String>> {
	let mut expected = BTreeMap::from([(4, (1..10).map(|frame| format!("4.{frame}")).collect())]);
	for group in groups {
		expected.insert(group, (0..10).map(|frame| format!("{group}.{frame}")).collect());
	}
	expected
}

/// A budget that outlasts the outage gets every group it held back.
#[kio::test]
async fn resume_delivers_an_outage_within_the_budget() {
	let after = kio::clock::timeout(TEST_TIMEOUT, undetected_outage(Duration::from_secs(10)))
		.await
		.expect("timed out");
	assert_eq!(after, resumed(5..=12));
}

/// At the 10 s edge, group 5 ends a full budget behind. Group 4 is already being read,
/// so it continues regardless.
#[kio::test]
async fn resume_delivers_the_outage_tail_within_the_budget() {
	outage_tail().await;
}

/// With random scheduling and probing, seed 36 let O serve group 5 before group 10
/// joined the burst. Keep the seed alongside the sweep's changing schedules.
#[test]
fn outage_tail_seed_36() {
	kio::clock::sim::run_seeded(36, outage_tail());
}

async fn outage_tail() {
	let after = kio::clock::timeout(TEST_TIMEOUT, undetected_outage(Duration::from_secs(4)))
		.await
		.expect("timed out");
	assert_eq!(after, resumed(6..=12));
}

macro_rules! route_flap_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, route_flaps($version))
					.await
					.expect("timed out");
			}
		)*
	};
}

route_flap_tests! {
	flaps_lite_07: "moq-lite-07",
}

/// How the incumbent of a redundant pair goes away.
#[derive(Clone, Copy, Debug)]
enum Loss {
	/// Its session to `R` dies abruptly.
	Unreachable,
	/// It ends the broadcast, while its session to `R` stays up.
	Ends,
}

/// One publisher of a redundant pair, writing its own copy of `live`.
struct Replica {
	/// Tags its payloads, so the reader shows which replica served each frame.
	name: &'static str,
	origin: origin::Producer,
	broadcast: moq_net::origin::Route,
	track: track::Producer,
	group: Option<support::LazyGroup>,
	link: Option<MockPair>,
}

/// A redundant pair: `P1` and `P2` publish `live`, each its own stream under its own
/// identity, priced so `R` starts on `P1`. Each writes frames tagged with its name. When
/// `P1` goes, its broadcast ends rather than stitching `P2`'s groups onto what the reader
/// already has, and `follow` hands out `P2`'s broadcast next.
async fn redundant_pair_follows_the_next_identity(version: &str, loss: Loss) {
	let version: Version = version.parse().unwrap();
	let subscriber = produce_origin(4);
	let mut replicas = Vec::new();
	for (name, hop, cost) in [("P1", 1, 1), ("P2", 2, 5)] {
		let publisher = produce_origin(hop);
		let broadcast = publisher
			.route("live", origin::RouteOptions::hidden().with_cost(cost))
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let link = link(version, &publisher, &subscriber).await;
		replicas.push(Replica {
			name,
			origin: publisher,
			broadcast,
			track,
			group: None,
			link: Some(link),
		});
	}
	settle().await;

	let mut follow = subscriber.consume().follow("live", None).unwrap();
	let first = follow.available().await.unwrap().unwrap();
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let mut rx = read(first.track("video").unwrap().subscribe(prefs.clone()).await.unwrap());
	let write = |replicas: &mut Vec<Replica>, key: u64| {
		for replica in replicas.iter_mut() {
			let group = replica
				.track
				.append_group(Frame::new(replica.track.key_time(key), tagged(replica.name, key, 0)))
				.unwrap();
			group.finish().unwrap();
		}
	};
	write(&mut replicas, 0);
	assert_eq!(next(&mut rx).await, (0, tagged("P1", 0, 0)), "{version} {loss:?}");

	let Replica {
		origin,
		broadcast,
		link,
		..
	} = replicas.remove(0);
	let link = link.unwrap();
	let kept = match loss {
		Loss::Unreachable => {
			link.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			link.client.abort(Error::Stream(moq_net::StreamError::Cancel));
			None
		}
		// Keep the session and its origin up: only the broadcast goes.
		Loss::Ends => Some((link, origin)),
	};
	drop(broadcast);
	settle().await;

	let second = follow.available().await.unwrap().unwrap();
	assert!(
		!second.is_clone(&first),
		"{version} {loss:?}: handed out the old broadcast"
	);
	assert_ne!(second.info().identity, first.info().identity, "{version} {loss:?}");
	// A fresh subscription on `P2`'s own stream, starting from its latest group.
	let mut next_rx = read(second.track("video").unwrap().subscribe(prefs).await.unwrap());
	assert_eq!(next(&mut next_rx).await, (0, tagged("P2", 0, 0)), "{version} {loss:?}");
	write(&mut replicas, 1);
	assert_eq!(next(&mut next_rx).await, (1, tagged("P2", 1, 0)), "{version} {loss:?}");

	// Nothing of `P2` was stitched onto the first broadcast.
	settle().await;
	while let Ok((group, frame)) = rx.try_recv() {
		if let Ok((_, frame)) = frame {
			panic!(
				"{version} {loss:?}: stitched onto the first broadcast at {group}:{}",
				String::from_utf8_lossy(&frame)
			);
		}
	}
	drop(kept);
}

#[kio::test]
async fn redundant_pair_follows_the_next_identity_when_unreachable() {
	for version in ["moq-lite-07", "moq-lite-06", "moq-transport-22", "moq-transport-23"] {
		kio::clock::timeout(
			TEST_TIMEOUT,
			redundant_pair_follows_the_next_identity(version, Loss::Unreachable),
		)
		.await
		.expect("timed out");
	}
}

#[kio::test]
async fn redundant_pair_follows_the_next_identity_when_the_incumbent_ends() {
	for version in ["moq-lite-07", "moq-lite-06", "moq-transport-22", "moq-transport-23"] {
		kio::clock::timeout(
			TEST_TIMEOUT,
			redundant_pair_follows_the_next_identity(version, Loss::Ends),
		)
		.await
		.expect("timed out");
	}
}

/// `P1` and `P2` both publish `live` to the relay `R`, each under its own identity, `P2`
/// priced to stand by, and `D` reads through `R`. `P1`'s session to `R` dies mid-group.
/// `D`'s track ends with the error: a re-request through `R` would be answered by `P2`,
/// another stream, stitched onto what `D` already read.
async fn replaced_behind_a_relay(version: &str) {
	let version: Version = version.parse().unwrap();
	let relay = produce_origin(3);
	let downstream = produce_origin(4);
	let mut replicas = Vec::new();
	for (name, hop, cost) in [("P1", 1, None), ("P2", 2, Some(1_000))] {
		let publisher = produce_origin(hop);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let link = priced_link(version, &publisher, &relay, cost).await;
		replicas.push(Replica {
			name,
			origin: publisher,
			broadcast,
			track,
			group: None,
			link: Some(link),
		});
	}
	let _r_to_d = link(version, &relay, &downstream).await;
	// `D` has to know of both, or it may start on `P2`, whose claim can come first.
	settle().await;

	let consumer = downstream.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let mut rx = read(remote.track("video").unwrap().subscribe(prefs).await.unwrap());

	let mut dead = None;
	for key in 0..3 {
		for replica in &mut replicas {
			replica.group = Some(support::LazyGroup::append(&replica.track));
		}
		for frame in 0..FRAMES {
			if key == 1 && frame == FRAMES / 2 {
				let replica = replicas.remove(0);
				let link = replica.link.as_ref().unwrap();
				link.server.abort(Error::Stream(moq_net::StreamError::Cancel));
				link.client.abort(Error::Stream(moq_net::StreamError::Cancel));
				dead = Some(replica);
				settle().await;
			}
			for replica in &mut replicas {
				let group = replica.group.as_mut().unwrap();
				group
					.write_frame(group.at_start(), tagged(replica.name, key, frame))
					.unwrap();
			}
			if dead.is_none() {
				let expected = (key, tagged(replicas[0].name, key, frame));
				assert_eq!(next(&mut rx).await, expected, "{version}");
			}
		}
		for replica in &mut replicas {
			replica.group.take().unwrap().finish().unwrap();
		}
	}
	settle().await;

	let mut failed = false;
	while let Ok((group, frame)) = rx.try_recv() {
		match frame {
			Ok((_, frame)) => panic!(
				"{version}: stitched onto the replacement at {group}:{}",
				String::from_utf8_lossy(&frame)
			),
			Err(_) => failed = true,
		}
	}
	assert!(failed, "{version}: the track did not end with the upstream error");
	drop((dead, replicas));
}

#[kio::test]
async fn replaced_under_another_identity_ends_lite_06() {
	kio::clock::timeout(TEST_TIMEOUT, replaced_behind_a_relay("moq-lite-06"))
		.await
		.expect("timed out");
}

#[kio::test]
async fn replaced_under_another_identity_ends_lite_07() {
	kio::clock::timeout(TEST_TIMEOUT, replaced_behind_a_relay("moq-lite-07"))
		.await
		.expect("timed out");
}

/// `P1` publishes a compressed `video` to the relay `R`, and so does `P2` under the same
/// identity, compressed only when `compress` is set. `D` reads through `R` over lite-07,
/// which forwards the compressed bytes. `P1`'s session to `R` dies between groups. A copy
/// that frames the track the same way resumes. One that doesn't is refused: `D` never
/// reads `P2`'s groups under `P1`'s framing, and the track ends with the refusal. `D`
/// holds a route to each origin node through `R`, so `D` itself moves to `P2`'s and
/// refuses it.
async fn compression_changes_behind_a_relay(compress: bool) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let identity = moq_net::Identity::random();
	let relay = produce_origin(3);
	let downstream = produce_origin(4);
	let mut replicas = Vec::new();
	for (name, hop, cost, compress) in [("P1", 1, None, true), ("P2", 2, Some(1_000), compress)] {
		let publisher = produce_origin(hop);
		let broadcast = publisher
			.route(
				"live",
				origin::RouteOptions::hidden().with_identity(identity.clone(), 0),
			)
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"video",
				timed().with_compression(match compress {
					true => moq_net::track::Compression::Deflate,
					false => moq_net::track::Compression::None,
				}),
			)
			.unwrap();
		broadcast.announce().unwrap();
		let link = priced_link(version, &publisher, &relay, cost).await;
		replicas.push(Replica {
			name,
			origin: publisher,
			broadcast,
			track,
			group: None,
			link: Some(link),
		});
	}
	let _r_to_d = link(version, &relay, &downstream).await;

	let consumer = downstream.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let mut rx = read(remote.track("video").unwrap().subscribe(prefs).await.unwrap());

	let mut dead = None;
	for key in 0..3 {
		if key == 1 {
			let replica = replicas.remove(0);
			let link = replica.link.as_ref().unwrap();
			link.server.abort(Error::Stream(moq_net::StreamError::Cancel));
			link.client.abort(Error::Stream(moq_net::StreamError::Cancel));
			dead = Some(replica);
			settle().await;
		}
		for replica in &mut replicas {
			let mut group = support::LazyGroup::append(&replica.track);
			for frame in 0..FRAMES {
				group
					.write_frame(group.at_start(), tagged(replica.name, key, frame))
					.unwrap();
			}
			group.finish().unwrap();
		}
		if compress || dead.is_none() {
			for frame in 0..FRAMES {
				let expected = (key, tagged(replicas[0].name, key, frame));
				assert_eq!(next(&mut rx).await, expected, "compress {compress}");
			}
		}
	}
	settle().await;

	// The refusal ends the track: no group of `P2`'s reaches the reader, not even
	// one that fails to decode.
	let rest: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
	if compress {
		assert!(rest.is_empty(), "trailing delivery: {rest:?}");
	} else {
		// The relay holds both copies and refuses the second itself as unsupported, which
		// reaches the reader as the reset of its subscription.
		assert!(
			matches!(
				rest.as_slice(),
				[(u64::MAX, Err(Error::Stream(moq_net::StreamError::NotSupported)))]
			),
			"the track did not end with the refusal: {rest:?}"
		);
	}
	drop((dead, replicas));
}

#[kio::test]
async fn same_compression_resumes_behind_a_relay() {
	kio::clock::timeout(TEST_TIMEOUT, compression_changes_behind_a_relay(true))
		.await
		.expect("timed out");
}

#[kio::test]
async fn different_compression_is_refused_behind_a_relay() {
	kio::clock::timeout(TEST_TIMEOUT, compression_changes_behind_a_relay(false))
		.await
		.expect("timed out");
}

/// `P` serves `video` on demand and replaces its producer partway through the broadcast,
/// the way a publisher restarts an encoder. The identity lets `P`'s own front resume the
/// logical track onto the replacement, so `A` and `R` never see the abort. The
/// replacement continues the track's keys explicitly, so its first group reaches
/// `R` at once instead of being skipped as one `R` already read.
async fn producer_replaced(version: &str) {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let subscriber = produce_origin(3);

	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();
	let (tx, mut producers) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		while let Ok(request) = dynamic.requested_track().await {
			if tx.unbounded_send(request.accept(timed())).is_err() {
				return;
			}
		}
	});

	let _p_to_a = link(version, &publisher, &relay).await;
	let _a_to_r = link(version, &relay, &subscriber).await;

	let consumer = subscriber.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let sub = remote.track("video").unwrap().subscribe(prefs).await.unwrap();
	let mut rx = read(sub);

	let first = producers.next().await.unwrap();
	for key in 0..2 {
		let mut group = support::LazyGroup::append(&first);
		assert_eq!(group.at_start(), first.key_time(key), "{version}");
		for frame in 0..FRAMES {
			group.write_frame(group.at_start(), payload(key, frame)).unwrap();
			assert_eq!(next(&mut rx).await, (key, payload(key, frame)), "{version}");
		}
		group.finish_at(key + 1).unwrap();
	}

	// The encoder restarts: the old producer goes away mid-broadcast, and the resumed
	// subscription asks for the track again.
	drop(first);
	let second = kio::clock::timeout(Duration::from_secs(10), producers.next())
		.await
		.expect("the track was not requested again")
		.unwrap();

	// The application owns where the replacement starts, so it continues explicitly.
	let mut group = support::LazyGroup::create(&second, 2);
	for frame in 0..FRAMES {
		group.write_frame(group.at_start(), payload(2, frame)).unwrap();
		assert_eq!(next(&mut rx).await, (2, payload(2, frame)), "{version}");
	}
	group.finish_at(3).unwrap();

	settle().await;
	assert!(
		matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
		"{version}: trailing delivery, or the subscription ended"
	);
	drop((second, broadcast));
}

macro_rules! producer_replaced_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, producer_replaced($version))
					.await
					.expect("timed out");
			}
		)*
	};
}

producer_replaced_tests! {
	replaced_lite_07: "moq-lite-07",
	replaced_lite_06: "moq-lite-06",
	replaced_lite_05: "moq-lite-05",
	replaced_lite_04: "moq-lite-04",
	replaced_ietf_18: "moq-transport-18",
	replaced_ietf_22: "moq-transport-22",
}
