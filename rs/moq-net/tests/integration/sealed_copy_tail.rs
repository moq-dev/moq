#![cfg(feature = "async")]

//! A relay copy that a bounded subscription sealed never saw the track's tail, though the
//! publisher declared its end: a viewer joining live starts at the track's final group, as on
//! a relay holding nothing, not at the newest group the copy happens to hold.

use crate::support;
use moq_net::frame::Frame;

use std::task::{Poll, ready};
use std::time::Duration;

use moq_net::track::{Order, Position, Range, Start, Subscription};
use moq_net::{Timestamp, Version, broadcast, cache, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// The groups the relay's copy holds, each ending where the next starts.
const WARM: [u64; 3] = [0, 1000, 2000];

const TIMEOUT: Duration = Duration::from_secs(10);

fn relay(hop: u64) -> origin::Producer {
	node(hop, cache::Pool::unbounded())
}

fn node(hop: u64, pool: cache::Pool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	config.pool = pool;
	let (origin, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	origin
}

/// Connect `client` to read from `server`, with the broadcast it finds there.
async fn connect(server: &origin::Producer, client: &origin::Producer) -> (MockPair, broadcast::Consumer) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(server.consume());
	options.client_subscribe = Some(client.clone());
	let session = connect_mock(options).await;
	let remote = kio::clock::timeout(TIMEOUT, client.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("the broadcast resolves")
		.unwrap();
	(session, remote)
}

fn frame(key: u64) -> Frame {
	Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..])
}

/// A publisher holding [`WARM`], and a relay whose only subscription is bounded below
/// what comes next.
struct Sealed {
	publisher: origin::Producer,
	track: track::Producer,
	relay: origin::Producer,
	upstream: MockPair,
	remote: broadcast::Consumer,
	/// The rest of what keeps the copy up.
	_held: (origin::Route, track::Subscriber),
}

impl Sealed {
	async fn new() -> Self {
		Self::published(relay(1)).await
	}

	async fn published(publisher: origin::Producer) -> Self {
		let route = publisher.route("bcast", origin::RouteOptions::hidden()).unwrap();
		let track = route
			.broadcast()
			.create_track(
				"video",
				track::Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(None),
			)
			.unwrap();
		route.announce().unwrap();
		for key in WARM {
			track.append_group(frame(key)).unwrap().finish().unwrap();
		}
		let relay = relay(2);
		let (upstream, remote) = connect(&publisher, &relay).await;
		let mut bounded = remote
			.track("video")
			.unwrap()
			.subscribe(Subscription::default().with_ranges([support::keys(..=2500).with_order(Order::Ascending)]))
			.await
			.unwrap();
		for key in WARM {
			let group = kio::clock::timeout(TIMEOUT, bounded.recv_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("a warm group");
			assert_eq!(group.start, key);
		}
		Self {
			publisher,
			track,
			relay,
			upstream,
			remote,
			_held: (route, bounded),
		}
	}
}

/// SUBSCRIBE's lite-07 stream type, one varint byte (the crate's `ControlType` is private).
const SUBSCRIBE: u8 = 2;

/// How many SUBSCRIBE streams the relay opened to its upstream.
fn asked(upstream: &MockPair) -> usize {
	let opened = upstream.client_transport.bidi_types();
	opened.into_iter().filter(|kind| *kind == SUBSCRIBE).count()
}

/// The groups a viewer joining `remote` live under `max` reads to the end, with the largest it
/// was told of.
async fn join(remote: &broadcast::Consumer, max: Option<Duration>) -> (Vec<u64>, Option<Position>) {
	let live = Range::from(Start::Live { min: None, max }).with_order(Order::Ascending);
	let mut track = kio::clock::timeout(
		TIMEOUT,
		remote
			.track("video")
			.unwrap()
			.subscribe(Subscription::default().with_ranges([live])),
	)
	.await
	.expect("subscribe timeout")
	.unwrap();
	let mut groups = Vec::new();
	loop {
		let group = kio::clock::timeout(TIMEOUT, track.recv_group())
			.await
			.unwrap_or_else(|_| panic!("max {max:?}: the join hangs after {groups:?}"))
			.unwrap();
		let Some(mut group) = group else { break };
		while group.read_frame().await.unwrap().is_some() {}
		groups.push(group.start);
	}
	let largest = kio::clock::timeout(TIMEOUT, track.largest())
		.await
		.expect("largest timeout");
	(groups, largest)
}

/// The final group `last` ends at 8001, whether it starts just below that or well before.
#[kio::test]
async fn a_live_join_starts_at_the_final_group() {
	for last in [8000, 7000] {
		for max in [Some(0), Some(1000), Some(6500), None].map(|max| max.map(Duration::from_millis)) {
			let mut sealed = Sealed::new().await;
			sealed.track.append_group(frame(last)).unwrap().finish_at(8001).unwrap();
			sealed.track.finish_at(Position::group(8001)).unwrap();
			kio::clock::sleep(Duration::from_millis(100)).await;

			// What a relay holding nothing answers.
			let cold = relay(4);
			let (reference, remote) = connect(&sealed.publisher, &cold).await;
			let expected = join(&remote, max).await;
			assert_eq!(expected.0.last(), Some(&last));
			assert_eq!(expected.1.map(|largest| largest.group), Some(last));
			// Through a second relay holding nothing, then beside the copy itself.
			let edge = relay(3);
			let (session, remote) = connect(&sealed.relay, &edge).await;
			for (hop, remote) in [("downstream", &remote), ("relay", &sealed.remote)] {
				let read = join(remote, max).await;
				assert_eq!(read, expected, "{hop}, last {last}, max {max:?}");
			}
			drop((session, reference, sealed));
		}
	}
}

/// The relay's only subscription asked past the track's end, so its copy learned the end without
/// a single group: a viewer joining live still starts at the final group, or ends where the
/// publisher skipped it, as on a relay holding nothing.
#[kio::test]
async fn a_live_join_starts_at_the_final_group_of_an_empty_copy() {
	for skipped in [false, true] {
		for max in [Some(0), Some(1000), None].map(|max| max.map(Duration::from_millis)) {
			let publisher = relay(1);
			let route = publisher.route("bcast", origin::RouteOptions::hidden()).unwrap();
			let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
			let track = (route.broadcast())
				.create_track("video", info.with_max_age(None))
				.unwrap();
			route.announce().unwrap();
			let last = track.append_group(frame(0)).unwrap();
			match skipped {
				true => last.skip(),
				false => drop(last.finish_at(8001).unwrap()),
			}
			let _finished = track.finish().unwrap();

			let warm = relay(2);
			let (upstream, remote) = connect(&publisher, &warm).await;
			let mut past = remote
				.track("video")
				.unwrap()
				.subscribe(Subscription::default().with_ranges([support::keys(9000..=9500)]))
				.await
				.unwrap();
			let ended = kio::clock::timeout(TIMEOUT, past.recv_group()).await.expect("no end");
			assert!(ended.unwrap().is_none(), "nothing exists past the end");

			let cold = relay(4);
			let (reference, cold) = connect(&publisher, &cold).await;
			let expected = join(&cold, max).await;
			assert_eq!(expected.0, if skipped { vec![] } else { vec![0] });
			let edge = relay(3);
			let (session, downstream) = connect(&warm, &edge).await;
			for (hop, remote) in [("downstream", &downstream), ("relay", &remote)] {
				let read = join(remote, max).await;
				assert_eq!(read.0, expected.0, "{hop}, skipped {skipped}, max {max:?}");
			}
			drop((session, reference, upstream));
		}
	}
}

/// The final group's header lands before its first frame: until that frame, nothing says the
/// groups below it are too old for the join, so none is delivered.
#[kio::test]
async fn a_live_join_waits_for_the_final_groups_first_frame() {
	let mut sealed = Sealed::new().await;
	sealed.track.append_group(frame(8000)).unwrap().finish_at(8001).unwrap();
	sealed.track.finish_at(Position::group(8001)).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	sealed.upstream.server_transport.split_unis();
	let remote = sealed.remote.clone();
	let read = kio::clock::sim::spawn(async move { join(&remote, Some(Duration::ZERO)).await });
	kio::clock::sleep(Duration::from_millis(100)).await;
	sealed.upstream.server_transport.release_split();
	let (groups, _) = read.await.unwrap();
	assert_eq!(groups, [8000]);
}

/// The publisher skipped everything past the copy's newest group: that group is the final one,
/// which the copy proves without asking.
#[kio::test]
async fn a_live_join_starts_at_the_held_group_before_a_skipped_tail() {
	for (max, expected) in [
		(Duration::ZERO, vec![2000]),
		(Duration::from_millis(500), vec![1000, 2000]),
	] {
		let mut sealed = Sealed::new().await;
		sealed.track.append_group(frame(8000)).unwrap().skip();
		sealed.track.finish_at(Position::group(8001)).unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		let (groups, _) = join(&sealed.remote, Some(max)).await;
		assert_eq!(groups, expected, "max {max:?}");
	}
}

/// Upstream going away while the copy asks it for the tail ends the join rather than leaving it
/// waiting.
#[kio::test]
async fn a_live_join_ends_with_its_unreachable_upstream() {
	let mut sealed = Sealed::new().await;
	sealed.track.append_group(frame(8000)).unwrap().finish_at(8001).unwrap();
	sealed.track.finish_at(Position::group(8001)).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	sealed.upstream.client_transport.hold_bidis();
	let mut track = sealed
		.remote
		.track("video")
		.unwrap()
		.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]))
		.await
		.unwrap();
	let waited = kio::clock::timeout(Duration::from_secs(1), track.recv_group()).await;
	assert!(waited.is_err(), "the join waits on upstream");
	let _ = sealed.upstream.client.close().await;
	let _ = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("the join ends with its upstream");
}

/// The final group ends short of the track's end, and upstream lost what follows it, so its
/// answer names no group but reports the largest: the join reads that group, through a second
/// relay too.
#[kio::test]
async fn a_live_join_reads_a_final_group_short_of_the_end() {
	let mut sealed = Sealed::new().await;
	sealed.track.append_group(frame(7000)).unwrap().finish_at(7500).unwrap();
	sealed.track.finish_at(Position::group(8001)).unwrap();
	// Nothing more is produced below the end.
	drop(sealed.track);
	kio::clock::sleep(Duration::from_millis(100)).await;
	let edge = relay(3);
	let (session, remote) = connect(&sealed.relay, &edge).await;
	for (hop, remote) in [("downstream", &remote), ("relay", &sealed.remote)] {
		let (groups, largest) = join(remote, Some(Duration::ZERO)).await;
		assert_eq!(groups, [7000], "{hop}");
		assert_eq!(largest.map(|largest| largest.group), Some(7000), "{hop}");
	}
	drop(session);
}

/// Once the copy holds the final group, later joins are placed without asking upstream.
#[kio::test]
async fn a_recovered_tail_places_later_joins() {
	let mut sealed = Sealed::new().await;
	sealed.track.append_group(frame(7000)).unwrap().finish_at(8001).unwrap();
	sealed.track.finish_at(Position::group(8001)).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	let before = asked(&sealed.upstream);
	for join_index in 0..4 {
		let (groups, _) = join(&sealed.remote, Some(Duration::ZERO)).await;
		assert_eq!(groups, [7000]);
		assert_eq!(asked(&sealed.upstream), before + 1, "join {join_index}");
	}
}

/// A reader following the track's largest on the copy hears of the final group its own join
/// has upstream name, rather than being told the largest is final before that.
#[kio::test]
async fn the_largest_is_not_final_while_a_join_asks_for_the_tail() {
	let mut sealed = Sealed::new().await;
	sealed.track.append_group(frame(8000)).unwrap().finish_at(8001).unwrap();
	sealed.track.finish_at(Position::group(8001)).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	let mut track = sealed
		.remote
		.track("video")
		.unwrap()
		.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]))
		.await
		.unwrap();
	let (mut last, mut groups, mut ended) = (None, Vec::new(), false);
	let followed = kio::wait(|waiter| {
		while !ended && let Poll::Ready(largest) = track.poll_largest(waiter) {
			match largest {
				Some(largest) => last = Some(largest.group),
				None => ended = true,
			}
		}
		while let Some(group) = ready!(track.poll_recv_group(waiter)).unwrap() {
			groups.push(group.start);
		}
		Poll::Ready(())
	});
	kio::clock::timeout(TIMEOUT, followed).await.expect("the reader hangs");
	assert_eq!(groups, [8000]);
	assert_eq!(last, Some(8000));
}

/// Upstream refusing to name the tail fails the join with its error, rather than leaving it
/// waiting or answering it with the newest group held, and the copy serves on.
#[kio::test]
async fn a_live_join_fails_with_the_refusal_of_the_tail() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	let sealed = Sealed::published(node(1, pool)).await;
	sealed.track.append_group(frame(8000)).unwrap().finish_at(8001).unwrap();
	let demand = sealed.track.demand();
	// Upstream keeps a finished track until the relay let go of it and its groups expired.
	let finished = sealed.track.finish().unwrap();
	kio::clock::timeout(TIMEOUT, support::unwanted(demand))
		.await
		.expect("the relay keeps its finished subscription")
		.unwrap();
	drop(finished);
	kio::clock::sleep(cache::DEFAULT_EXPIRY * 2 + Duration::from_secs(2)).await;
	let subscribe = |range: Range| {
		let track = sealed.remote.track("video").unwrap();
		async move {
			track
				.subscribe(Subscription::default().with_ranges([range]))
				.await
				.unwrap()
		}
	};
	let mut live = subscribe(Range::from(Start::LATEST)).await;
	let refused = kio::clock::timeout(TIMEOUT, live.recv_group())
		.await
		.expect("the join hangs");
	assert!(refused.is_err(), "upstream's refusal fails the join");
	let history = Range::from(Start::Live { min: None, max: None }).with_order(Order::Ascending);
	for (range, expected) in [(support::keys(2000..=2000), &WARM[2..]), (history, &WARM)] {
		let mut held = subscribe(range).await;
		for key in expected {
			let group = kio::clock::timeout(TIMEOUT, held.recv_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("a held group");
			assert_eq!(group.start, *key);
		}
	}
}
