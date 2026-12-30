//! A live join reaches back to the oldest group its max age still delivers, through relays that
//! hold nothing yet, and through a relay copy that holds less than it reaches back for: the copy
//! asks its upstream, whose one answer places every such join. One with a max age of zero starts
//! at the latest group instead, and a range with no start reads from the oldest.

use crate::support::EveryRange;
use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::{Timestamp, Version, cache, origin, track};

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Keep each fresh mesh probe below the track front's idle linger, as production does.
const MESH_PROBE_PERIOD: Duration = Duration::from_secs(25);

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Append the 500 ms group starting at `start`, presenting there.
fn append(source: &track::Producer, start: u64) {
	let start = Timestamp::from_millis(start).unwrap();
	let group = source.append_group(Frame::new(start, &b"x"[..])).unwrap();
	group.finish().unwrap();
}

/// A viewer joining through two relays that hold nothing gets the groups its 2 s max age still
/// delivers, oldest first, then plays on to live with no gap.
#[kio::test]
async fn a_cold_relay_chain_reaches_back_by_the_max_age() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = origin(1);
	let edge = origin(2);
	let inner = origin(3);
	let viewer = origin(4);
	let _a = peer(version, &publisher, &inner).await;
	let _b = peer(version, &inner, &edge).await;
	let _c = peer(version, &edge, &viewer).await;

	let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let source = broadcast.broadcast().create_track("video", info).unwrap();
	for start in (0..=5000).step_by(500) {
		append(&source, start);
	}
	broadcast.announce().unwrap();

	let joining = joining(Some(REACH));
	kio::clock::timeout(TIMEOUT, async {
		let remote = viewer.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		let mut subscriber = remote.track("video").unwrap().subscribe(joining).await.unwrap();
		let mut starts = Vec::new();
		while starts.len() < 5 {
			starts.push(subscriber.recv_group().await.unwrap().expect("a group").start);
		}
		assert_eq!(starts, [3000, 3500, 4000, 4500, 5000]);
		append(&source, 5500);
		assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 5500);
	})
	.await
	.expect("the viewer read its reach back");
}

/// A publisher with groups every 500 ms from 0 through 5 s, one relay peered from it over
/// lite-07, and the publisher's own track to watch what it is asked for.
struct Chain {
	publisher: origin::Producer,
	relay: origin::Producer,
	source: track::Producer,
	_route: origin::Route,
	_peer: MockPair,
}

impl Chain {
	async fn new() -> Self {
		let version: Version = "moq-lite-07".parse().unwrap();
		let publisher = origin(1);
		let relay = origin(2);
		let peer = peer(version, &publisher, &relay).await;
		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let source = route.broadcast().create_track("video", info).unwrap();
		for start in (0..=5000).step_by(500) {
			append(&source, start);
		}
		route.announce().unwrap();
		Self {
			publisher,
			relay,
			source,
			_route: route,
			_peer: peer,
		}
	}

	/// A reader of the relay's copy.
	async fn relay(&self, subscription: track::Subscription) -> track::Ordered {
		let remote = self.relay.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		remote
			.track("video")
			.unwrap()
			.subscribe(subscription)
			.await
			.unwrap()
			.ordered()
	}

	/// A reader of the publisher's own track.
	async fn origin(&self, subscription: track::Subscription) -> track::Ordered {
		let remote = self.publisher.consume().request("live", None).await;
		let remote = remote.expect("the broadcast resolves");
		remote
			.track("video")
			.unwrap()
			.subscribe(subscription)
			.await
			.unwrap()
			.ordered()
	}

	/// Wait until the publisher is asked for a live join under `max`.
	async fn asked(&self, max: Duration) {
		let join = live(max).with_order(track::Order::Ascending);
		let mut source = self.source.clone();
		while source
			.subscription()
			.is_none_or(|subscription| !subscription.ranges.contains(&join))
		{
			source.subscription_changed().await.unwrap();
		}
	}
}

/// The max age of a join reaching back: over the last five groups of a [`Chain`].
const REACH: Duration = Duration::from_secs(2);

/// A live join under `max`, at the latest group for zero.
fn live(max: Duration) -> track::Range {
	track::Range::from(match max {
		Duration::ZERO => track::Start::LATEST,
		max => track::Start::Live {
			min: None,
			max: Some(max),
		},
	})
}

/// [`live`] under `max`, or a range from the oldest group for `None`.
fn joining(max: Option<Duration>) -> track::Subscription {
	track::Subscription::default()
		.with_ranges([max.map_or(track::Range::ALL, live)])
		.ordered(track::Order::Ascending)
}

fn latest() -> track::Subscription {
	joining(Some(Duration::ZERO))
}

/// The first group `reader` reads in key order.
async fn first(reader: &mut track::Ordered) -> u64 {
	reader.next_group().await.unwrap().expect("a group").start
}

/// A live join reaching past what a relay copy holds reads the same groups from the copy as
/// from the origin: the copy, live since a reader joining at the latest group, holds only that
/// one, so it asks the publisher for the join reaching back and waits for its answer instead of
/// starting at what it happens to hold.
#[kio::test]
async fn a_join_past_what_a_relay_copy_holds_reads_as_the_origin_does() {
	let chain = Chain::new().await;
	kio::clock::timeout(TIMEOUT, async {
		let mut live = chain.relay(joining(Some(Duration::ZERO))).await;
		assert_eq!(
			first(&mut live).await,
			5000,
			"the live reader starts at the latest group"
		);
		chain.asked(Duration::ZERO).await;

		let mut relayed = chain.relay(joining(Some(REACH))).await;
		chain.asked(REACH).await;
		let relayed = first(&mut relayed).await;

		let mut direct = chain.origin(joining(Some(REACH))).await;
		let direct = first(&mut direct).await;
		assert_eq!(relayed, direct, "the copy starts the join where the origin does");
		assert_eq!(direct, 3000, "2 s behind the live edge at 5 s");
	})
	.await
	.expect("both joins read their start");
}

/// A long-running sparse track keeps mesh live joins usable while a peer repeatedly probes below
/// the front's idle linger. This is the two-relay production failure shape from #15031.
#[kio::test]
async fn a_sparse_mesh_live_join_survives_repeated_probes_past_5126_groups() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let ingest = origin(1);
	let relay = origin(2);
	let _first_hop = peer(version, &ingest, &relay).await;
	let viewer = origin(3);
	let _second_hop = peer(version, &relay, &viewer).await;
	let route = ingest.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MICRO)
		.with_max_age(None);
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();

	let local = ingest
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut local = local
		.track("video")
		.unwrap()
		.subscribe(latest())
		.await
		.unwrap()
		.ordered();
	let _local_reader = kio::clock::sim::spawn(async move {
		while let Some(mut group) = local.next_group().await.unwrap() {
			while group.read_frame().await.unwrap().is_some() {}
		}
	});

	let mut newest = 0;
	for index in 0..6_000u64 {
		newest = index * 1_000_000;
		let at = Timestamp::new(newest, moq_net::Timescale::MICRO).unwrap();
		source
			.append_group(moq_net::frame::Frame::new(at, &b"x"[..]))
			.unwrap()
			.finish_at(newest + 1)
			.unwrap();
		kio::clock::sleep(MESH_PROBE_PERIOD / 25).await;
		if index % 25 == 24 {
			let remote = viewer
				.consume()
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let mut probe = remote
				.track("video")
				.unwrap()
				.subscribe(latest())
				.await
				.unwrap()
				.ordered();
			let Some(mut group) = probe.next_group().await.unwrap() else {
				panic!("mesh probe ended at group {index}");
			};
			while group.read_frame().await.unwrap().is_some() {}
		}
	}

	let remote = viewer
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut mesh = remote
		.track("video")
		.unwrap()
		.subscribe(latest())
		.await
		.unwrap()
		.ordered();
	let mesh = mesh.next_group().await.unwrap().expect("mesh probe remains live").start;
	let remote = ingest
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut direct = remote
		.track("video")
		.unwrap()
		.subscribe(latest())
		.await
		.unwrap()
		.ordered();
	let direct = direct
		.next_group()
		.await
		.unwrap()
		.expect("direct probe remains live")
		.start;
	assert_eq!(mesh, direct, "mesh and direct probes agree after 6,000 groups");
	assert_eq!(direct, newest, "both probes reach the live edge");
}

/// An oldest reader, a range with no start, and a live reader joining at the latest group on
/// one relay each get their own start, whichever subscribes first: the oldest group held and
/// the latest one. The live reader doesn't cut the oldest reader's backlog off.
#[kio::test]
async fn an_oldest_and_a_live_reader_on_one_relay_each_get_their_own_start() {
	for oldest_first in [true, false] {
		let chain = Chain::new().await;
		kio::clock::timeout(TIMEOUT, async {
			let (mut oldest, mut live) = match oldest_first {
				true => {
					let oldest = chain.relay(joining(None)).await;
					(oldest, chain.relay(joining(Some(Duration::ZERO))).await)
				}
				false => {
					let live = chain.relay(joining(Some(Duration::ZERO))).await;
					(chain.relay(joining(None)).await, live)
				}
			};
			assert_eq!(
				first(&mut oldest).await,
				0,
				"oldest_first={oldest_first}: the oldest reader"
			);
			assert_eq!(
				first(&mut live).await,
				5000,
				"oldest_first={oldest_first}: the live reader"
			);
		})
		.await
		.expect("both readers read their start");
	}
}

/// A live join whose range ends before the group it joins at reads nothing and ends, through a
/// relay copy as at the origin: the publisher answers the copy's range empty, which says the
/// join starts past its end.
#[kio::test]
async fn a_join_ending_before_its_start_ends_empty_through_a_relay() {
	let chain = Chain::new().await;
	let bounded = || joining(None).with_ranges([track::Range::from(track::Start::LATEST).with_end(1000)]);
	kio::clock::timeout(TIMEOUT, async {
		let mut direct = chain.origin(bounded()).await;
		assert!(
			direct.next_group().await.unwrap().is_none(),
			"the origin delivers nothing"
		);
		let mut relayed = chain.relay(bounded()).await;
		assert!(relayed.next_group().await.unwrap().is_none(), "nor does the copy");

		// That empty answer places no reader whose range reaches past its end: one unbounded
		// joins where the origin does.
		let mut open = chain.relay(joining(Some(Duration::ZERO))).await;
		assert_eq!(first(&mut open).await, 5000, "the latest group");
		drop(relayed);
	})
	.await
	.expect("both bounded joins end");
}

/// A live join on a relay copy reopened while idle reaches back by its max age, as at the origin:
/// reopening asks the publisher for the join, not just the newest group the copy kept.
#[kio::test]
async fn a_join_on_an_idle_copy_reaches_back_by_its_max_age() {
	let chain = Chain::new().await;
	kio::clock::timeout(TIMEOUT, async {
		let mut live = chain.relay(joining(Some(Duration::ZERO))).await;
		assert_eq!(first(&mut live).await, 5000);
		drop(live);
		// The copy goes idle once its upstream subscription ends, keeping what it cached.
		let mut source = chain.source.clone();
		while source.subscription().is_some() {
			source.subscription_changed().await.unwrap();
		}
		let mut relayed = chain.relay(joining(Some(REACH))).await;
		assert_eq!(first(&mut relayed).await, 3000, "2 s behind the live edge at 5 s");
	})
	.await
	.expect("the join read its start");
}

/// A live join on a relay copy reopened while idle reaches back by its max age beside an
/// oldest reader, opening it together or joining later, on a track that writes nothing more:
/// the oldest reader's range covers the join's in the aggregate and reopens the copy from just
/// the newest group it kept, so both fill the history below.
#[kio::test]
async fn a_join_on_an_idle_copy_opened_with_an_oldest_reader_reaches_back() {
	for together in [true, false] {
		let chain = Chain::new().await;
		kio::clock::timeout(TIMEOUT, async {
			let mut live = chain.relay(joining(Some(Duration::ZERO))).await;
			assert_eq!(first(&mut live).await, 5000);
			drop(live);
			let mut source = chain.source.clone();
			while source.subscription().is_some() {
				source.subscription_changed().await.unwrap();
			}
			let (mut oldest, mut joined) = match together {
				// Both subscribe before the session reads the demand, so one SUBSCRIBE opens for both.
				true => {
					let remote = chain.relay.consume().follow("live", None).unwrap().available().await;
					let remote = remote.unwrap().expect("the broadcast resolves");
					let track = remote.track("video").unwrap();
					let (oldest, joined) = futures_util::future::join(
						track.subscribe(joining(None)),
						track.subscribe(joining(Some(REACH))),
					)
					.await;
					(oldest.unwrap().ordered(), joined.unwrap().ordered())
				}
				false => {
					let mut oldest = chain.relay(joining(None)).await;
					assert_eq!(first(&mut oldest).await, 0);
					(
						chain.relay(joining(None)).await,
						chain.relay(joining(Some(REACH))).await,
					)
				}
			};
			assert_eq!(first(&mut joined).await, 3000, "2 s behind the live edge at 5 s");
			assert_eq!(first(&mut oldest).await, 0, "the oldest reader reads from the oldest");
		})
		.await
		.unwrap_or_else(|_| panic!("together {together}: both readers read their start"));
	}
}

/// A live join on a relay copy that went idle measures the live edge from its publisher's
/// answer, not from the groups the ended feed left: the publisher moved on meanwhile, and the
/// groups the copy missed would leave a hole after its stale ones.
#[kio::test]
async fn a_join_on_an_idle_copy_waits_for_the_live_edge() {
	let chain = Chain::new().await;
	kio::clock::timeout(TIMEOUT, async {
		let mut oldest = chain.relay(joining(None)).await;
		for start in (0..=5000).step_by(500) {
			assert_eq!(first(&mut oldest).await, start);
		}
		drop(oldest);
		let mut source = chain.source.clone();
		while source.subscription().is_some() {
			source.subscription_changed().await.unwrap();
		}
		for start in (5500..=8000).step_by(500) {
			append(&chain.source, start);
		}
		let mut relayed = chain.relay(joining(Some(REACH))).await;
		for start in (6000..=8000).step_by(500) {
			assert_eq!(first(&mut relayed).await, start, "2 s behind the live edge at 8 s");
		}
	})
	.await
	.expect("the join read on to live");
}

/// A relay copy whose last live reader left while another still holds a bounded range keeps its
/// upstream subscription, but no longer follows the live edge: the next live join measures from
/// where its publisher says the edge is now, not from the newest group held.
#[kio::test]
async fn a_join_on_a_copy_that_stopped_following_the_edge_waits_for_it() {
	for (max, want) in [(Duration::ZERO, 8000), (REACH, 6000)] {
		let chain = Chain::new().await;
		kio::clock::timeout(TIMEOUT, async {
			let bounded = track::Subscription::default()
				.with_ranges([track::Range::from(track::Start::Time(1000)).with_end(1000)]);
			let mut history = chain.relay(bounded).await;
			assert_eq!(first(&mut history).await, 1000);
			let mut live = chain.relay(joining(Some(max))).await;
			while first(&mut live).await != 5000 {}
			drop(live);
			let mut source = chain.source.clone();
			while source.subscription().is_some_and(|asked| follows(&asked)) {
				source.subscription_changed().await.unwrap();
			}
			for start in (5500..=8000).step_by(500) {
				append(&chain.source, start);
			}
			let mut late = chain.relay(joining(Some(max))).await;
			assert_eq!(first(&mut late).await, want, "max {max:?}");
			drop(history);
		})
		.await
		.expect("the join read its start");
	}
}

/// Whether any range of `subscription` follows the live edge.
fn follows(subscription: &track::Subscription) -> bool {
	subscription.ranges.iter().any(|range| range.end.is_none())
}

/// moq-transport joins at the latest group, so a relay serving its live SUBSCRIBE asks the route
/// for just that: the publisher replays nothing it retains, and the viewer starts at the
/// live group.
#[kio::test]
async fn a_moq_transport_live_join_asks_the_route_for_no_backlog() {
	let publisher = origin(1);
	let relay = origin(2);
	let viewer = origin(3);
	let _upstream = peer("moq-lite-07".parse().unwrap(), &publisher, &relay).await;
	let mut options = MockConnectOptions::new("moq-transport-22".parse().unwrap());
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(viewer.clone());
	let _downstream = connect_mock(options).await;

	let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let source = broadcast.broadcast().create_track("video", info).unwrap();
	for start in (0..=5000).step_by(500) {
		append(&source, start);
	}
	broadcast.announce().unwrap();

	let joining = joining(Some(Duration::ZERO));
	kio::clock::timeout(TIMEOUT, async {
		let remote = viewer.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		let mut subscriber = remote.track("video").unwrap().subscribe(joining).await.unwrap();
		assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 5000);
		// Asked as a live join, which the publisher pins where it started: nothing below it.
		let joined = |ranges: &[track::Range]| {
			ranges.iter().all(|range| match range.start {
				track::Start::Live { max, .. } => max == Some(Duration::ZERO),
				track::Start::Time(start) => start >= 5000,
				_ => false,
			})
		};
		let asked = source.subscription().expect("the relay subscribes");
		assert!(joined(&asked.ranges), "{asked:?}");
		append(&source, 5500);
		assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 5500);
		let asked = source.subscription().expect("still subscribed");
		assert!(joined(&asked.ranges), "{asked:?}");
	})
	.await
	.expect("the viewer joined live");
}

/// A relay copy that went idle still holds the group it read last. A live join returning to it
/// asks the route for a live join, not for everything since that stale group, so the groups
/// published while nobody read are never replayed.
#[kio::test]
async fn a_live_join_reopening_an_idle_copy_stays_a_live_join() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = origin(1);
	let relay = origin(2);
	let viewer = origin(3);
	let _a = peer(version, &publisher, &relay).await;
	let _b = peer(version, &relay, &viewer).await;

	let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let source = broadcast.broadcast().create_track("video", info).unwrap();
	append(&source, 0);
	append(&source, 500);
	broadcast.announce().unwrap();

	let joining = joining(Some(Duration::ZERO));
	kio::clock::timeout(TIMEOUT, async {
		let remote = viewer.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		let mut subscriber = remote.track("video").unwrap().subscribe(joining.clone()).await.unwrap();
		assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 500);
		drop(subscriber);
		crate::support::unwanted(source.demand()).await.unwrap();

		for start in (1000..=3000).step_by(500) {
			append(&source, start);
		}
		let mut subscriber = remote.track("video").unwrap().subscribe(joining).await.unwrap();
		assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 3000);
		let asked = source.subscription().expect("the relay subscribes again");
		assert_eq!(
			asked.ranges,
			[track::Range::from(track::Start::LATEST).with_order(track::Order::Ascending)]
		);
	})
	.await
	.expect("the viewer joined live again");
}

/// A live reader whose join a relay copy asked, but the publisher hasn't answered yet, is still
/// placed when an oldest reader joins meanwhile: the oldest reader's range hides the live one, so
/// the update retires it with its answer, and the answer to the oldest range places both.
#[kio::test]
async fn a_join_asked_but_unanswered_is_placed_when_an_oldest_reader_hides_it() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = origin(1);
	let relay = origin(2);
	let _peer = peer(version, &publisher, &relay).await;
	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	// Nothing written yet, so no live edge answers the join.
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();

	kio::clock::timeout(TIMEOUT, async {
		let remote = relay.consume().follow("live", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		let track = remote.track("video").unwrap();
		let mut joined = track.subscribe(joining(Some(REACH))).await.unwrap().ordered();
		let join = live(REACH).with_order(track::Order::Ascending);
		let mut asked = source.clone();
		while asked
			.subscription()
			.is_none_or(|subscription| !subscription.ranges.contains(&join))
		{
			asked.subscription_changed().await.unwrap();
		}

		// An oldest reader hides the unanswered live range before any group answers it.
		let mut oldest = track.subscribe(joining(None)).await.unwrap().ordered();
		while asked.subscription().is_none_or(|subscription| {
			!subscription
				.ranges
				.contains(&track::Range::ALL.with_order(track::Order::Ascending))
		}) {
			asked.subscription_changed().await.unwrap();
		}
		// The first group answers both, wherever the publisher is by the time it does.
		append(&source, 0);
		assert_eq!(first(&mut oldest).await, 0, "the oldest reader reads from the oldest");
		for start in (500..=5000).step_by(500) {
			append(&source, start);
		}
		kio::clock::sleep(Duration::from_millis(100)).await;
		// It joined before any group, and those that arrived since take no waiting.
		assert_eq!(first(&mut joined).await, 0, "the first group since it joined");
	})
	.await
	.expect("both readers read their start");
}
