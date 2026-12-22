#![cfg(feature = "async")]

//! A peer granting few streams still gets everything asked of it, on each protocol: opens
//! wait their turn for credit rather than failing. Lite-07 alone gives a subscription up once
//! that credit stops returning, since its TRACK, held until the SUBSCRIBE answers, can take
//! the stream the SUBSCRIBE waits for.

use crate::WithMax as _;
use crate::support::EveryRange;
use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::{Version, origin, track};

use crate::support::AppendNext;
use crate::support::AtStart;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

/// Shorter than lite-07 waits on credit that may still return.
const WAITING: Duration = Duration::from_secs(1);
/// Longer than lite-07 waits on credit that stopped returning.
const STALLED: Duration = Duration::from_secs(60);

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

#[kio::test]
async fn one_stream_credit_serves_every_backlogged_group() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let tracks: Vec<_> = (0..2)
			.map(|i| {
				broadcast
					.broadcast()
					.create_track(format!("{i}"), info.clone())
					.unwrap()
			})
			.collect();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		// One for groups, past the stream the session keeps open.
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default().with_max(Duration::from_secs(30));
		let mut subscribers = Vec::new();
		for i in 0..tracks.len() {
			let track = remote.track(&format!("{i}")).unwrap();
			subscribers.push(track.subscribe(prefs.clone()).await.unwrap());
		}

		for _ in 0..4 {
			for track in &tracks {
				let group = track.append_next(b"x".as_slice()).unwrap();
				group.finish().unwrap();
			}
		}
		for subscriber in &mut subscribers {
			// Both tracks rank alike, so the order across them is the line's arrival order.
			let mut received = Vec::new();
			while received.len() < 4 {
				let group = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
					.await
					.unwrap_or_else(|_| panic!("{version}: only {received:?} arrived"))
					.unwrap()
					.unwrap();
				received.push(group.start);
			}
			received.sort();
			assert_eq!(received, [0, 1, 2, 3], "{version}");
		}
	}
}

/// Out of credit, a newer group resets an older one still being written rather than waiting
/// for it to finish, on each protocol.
#[kio::test]
async fn a_newer_group_resets_an_unfinished_older_one() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		// One for groups, past the stream the session keeps open.
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Descending)
			.with_max(Duration::from_secs(30));
		let mut subscriber = remote.track("0").unwrap().subscribe(prefs).await.unwrap();

		// Never finished, so its stream holds the only credit.
		let older = track.append_next(b"old".as_slice()).unwrap();
		let first = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{version}: the older group arrives"))
			.unwrap()
			.unwrap();
		assert_eq!(first.start, 0, "{version}");

		let newer = track.append_next(b"new".as_slice()).unwrap();
		newer.finish().unwrap();
		let group = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{version}: the newer group waits behind the older one"))
			.unwrap()
			.unwrap();
		assert_eq!(group.start, 1, "{version}");
		drop(older);
	}
}

/// A newer group takes the only credit. The ordered reader recovers the missing suffix.
#[kio::test]
async fn a_reset_group_is_fetched_whole() {
	for (version, ietf) in [
		("moq-lite-07", false),
		("moq-lite-07", true),
		("moq-lite-06", false),
		("moq-lite-05", false),
	] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.client_extensions.ietf = ietf;
		options.server_extensions.ietf = ietf;
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Descending)
			.with_max(Duration::from_secs(30));
		let remote = remote.track("0").unwrap();
		let mut subscriber = remote.subscribe(prefs).await.unwrap().ordered();

		// Unfinished, so its stream holds the only credit until the newer group resets it.
		let mut older = track.append_next(b"a".as_slice()).unwrap();
		let mut reset = kio::clock::timeout(Duration::from_secs(5), subscriber.next_group())
			.await
			.unwrap_or_else(|_| panic!("{version} ietf: {ietf}: the older group arrives"))
			.unwrap()
			.unwrap();
		assert_eq!(reset.start, 0);
		let first = kio::clock::timeout(Duration::from_secs(5), reset.read_frame())
			.await
			.expect("its first frame arrives")
			.unwrap();
		assert_eq!(first.map(|frame| frame.payload), Some(bytes::Bytes::from_static(b"a")));

		let newer = track.append_next(b"new".as_slice()).unwrap();
		newer.finish().unwrap();
		let group = kio::clock::timeout(Duration::from_secs(5), subscriber.next_group())
			.await
			.expect("the newer group takes the older one's credit")
			.unwrap()
			.unwrap();
		assert_eq!(group.start, 1);

		older
			.write_frame(Frame::new(older.at_start(), b"b".as_slice()))
			.unwrap();
		older.finish().unwrap();
		let frame = kio::clock::timeout(Duration::from_secs(5), reset.read_frame())
			.await
			.unwrap_or_else(|_| panic!("{version} ietf: {ietf}: missing suffix"))
			.unwrap_or_else(|err| panic!("{version} {ietf} {err:?}"))
			.unwrap();
		assert_eq!(frame.payload, b"b".as_slice(), "{version} ietf: {ietf}");
		let end = kio::clock::timeout(Duration::from_secs(5), reset.read_frame())
			.await
			.unwrap_or_else(|_| panic!("{version} ietf: {ietf}: missing recovered end"))
			.unwrap();
		assert!(end.is_none());
	}
}

/// A relay's upstream session out of request credit waits for it rather than refusing: a
/// subscription past the publisher's credit is served once an earlier one leaves.
#[kio::test]
async fn a_subscription_past_the_credit_is_served_once_credit_returns() {
	// lite-07 needs 3: session-long AUTH plus TRACK held until SUBSCRIBE answers, which a
	// live join on an empty track leaves for its first group.
	// moq-transport needs 2: SUBSCRIBE_NAMESPACE and the first SUBSCRIBE. The second
	// subscription waits for the first's credit.
	for (version, credit) in [("moq-lite-07", 3), ("moq-transport-22", 2)] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let first = broadcast.broadcast().create_track("first", info.clone()).unwrap();
		let second = broadcast.broadcast().create_track("second", info).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_bi_streams = Some(credit);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default().with_max(Duration::from_secs(30));
		let join = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(30)),
		})]);
		let held = remote.track("first").unwrap().subscribe(join).await.unwrap();
		let mut waiting = std::pin::pin!(remote.track("second").unwrap().subscribe(prefs));
		assert!(
			kio::clock::timeout(WAITING, waiting.as_mut()).await.is_err(),
			"{version}: the second subscription had no credit to wait for"
		);

		drop(held);
		drop(first);
		let mut subscriber = kio::clock::timeout(Duration::from_secs(60), waiting)
			.await
			.unwrap_or_else(|_| panic!("{version}: the waiting subscription never got credit"))
			.unwrap_or_else(|err| panic!("{version}: the waiting subscription failed: {err}"));
		let group = second.append_next(b"x".as_slice()).unwrap();
		group.finish().unwrap();
		let group = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{version}: no group after credit returned"))
			.unwrap()
			.unwrap();
		assert_eq!(group.start, 0, "{version}");
	}
}

/// Abandoning setup returns credit without ending earlier publishers or their route, and a
/// subscription taking the place of one just dropped waits for its credit to return.
#[kio::test]
async fn an_abandoned_setup_returns_credit_with_the_publisher_still_live() {
	// lite-07 needs 3: session-long AUTH plus TRACK held until SUBSCRIBE answers, which a
	// live join on an empty track leaves for its first group.
	for (version, credit) in [("moq-lite-07", 3)] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let first = broadcast.broadcast().create_track("first", info.clone()).unwrap();
		let second = broadcast.broadcast().create_track("second", info.clone()).unwrap();
		let third = broadcast.broadcast().create_track("third", info).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_bi_streams = Some(credit);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default().with_max(Duration::from_secs(30));
		let join = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: Some(Duration::ZERO),
			max: Some(Duration::from_secs(30)),
		})]);
		let held = remote.track("first").unwrap().subscribe(join).await.unwrap();
		let mut waiting = Box::pin(remote.track("second").unwrap().subscribe(prefs.clone()));
		assert!(
			kio::clock::timeout(WAITING, waiting.as_mut()).await.is_err(),
			"{version}: the second subscription had no credit to wait for"
		);

		drop(waiting);
		drop(held);
		let waiting = remote.track("third").unwrap().subscribe(prefs);
		let mut subscriber = kio::clock::timeout(Duration::from_secs(60), waiting)
			.await
			.unwrap_or_else(|_| panic!("{version}: the waiting subscription never got credit"))
			.unwrap_or_else(|err| panic!("{version}: the waiting subscription failed: {err}"));
		let group = third.append_next(b"x".as_slice()).unwrap();
		group.finish().unwrap();
		let group = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{version}: no group after credit returned"))
			.unwrap()
			.unwrap();
		assert_eq!(group.start, 0, "{version}");
		drop(group);
		drop(subscriber);
		let mut resumed = remote.track("second").unwrap().subscribe(None).await.unwrap();
		let group = second.append_next(b"still live".as_slice()).unwrap();
		group.finish().unwrap();
		let group = kio::clock::timeout(Duration::from_secs(5), resumed.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(group.start, 0);
		// Keep the first publisher alive through the resumed wire request too.
		drop(first);
	}
}

/// Out of credit, a late group that ranks below the stream holding it waits for credit
/// without holding back a newer group that outranks that stream: the newer group still
/// resets it, on each protocol.
#[kio::test]
async fn a_waiting_late_group_lets_a_newer_group_through() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		// Held, so a late group may still be created below the newest one.
		let writer = track.requests();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Descending)
			.with_max(Duration::from_secs(30));
		let mut subscriber = remote.track("0").unwrap().subscribe(prefs).await.unwrap();
		macro_rules! next {
			($what:literal) => {
				kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
					.await
					.unwrap_or_else(|_| panic!("{version}: {}", $what))
					.unwrap()
					.unwrap()
			};
		}

		// Unfinished, so its stream holds the only credit.
		let held = writer
			.create_group(Frame::new(track.key_time(2), b"held".as_slice()))
			.unwrap();
		assert_eq!(next!("the held group arrives").start, 2, "{version}");

		// Late and below the held stream: it waits for credit it cannot make room for.
		let late = writer
			.create_group(Frame::new(track.key_time(0), b"late".as_slice()))
			.unwrap();
		late.finish().unwrap();

		let newer = writer
			.create_group(Frame::new(track.key_time(3), b"new".as_slice()))
			.unwrap();
		newer.finish().unwrap();
		// Lite-07 drops the late group as OLD when the newer one takes its place, and this
		// reader, whose budget still covers it, asks for it again on a request of its own. That
		// copy can land once the reset returns the credit, and the reader takes the lowest
		// group across copies first.
		let mut next = next!("the newer group waits behind the late one");
		if next.start == 0 && version.to_string() == "moq-lite-07" {
			next = next!("the newer group waits behind the late one");
		}
		assert_eq!(next.start, 3, "{version}");
		drop(held);
	}
}

/// Newest first sheds the backlog: under a late group waiting for credit, a later late group
/// ranked below it is given up rather than holding back a newer group behind it, on each
/// protocol.
#[kio::test]
async fn a_shed_late_group_lets_a_newer_group_through() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		// Held, so a late group may still be created below the newest one.
		let writer = track.requests();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Descending)
			.with_max(Duration::from_secs(30));
		let mut subscriber = remote.track("0").unwrap().subscribe(prefs).await.unwrap();
		macro_rules! next {
			($what:literal) => {
				kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
					.await
					.unwrap_or_else(|_| panic!("{version}: {}", $what))
					.unwrap()
					.unwrap()
			};
		}

		// Unfinished, so its stream holds the only credit.
		let held = writer
			.create_group(Frame::new(track.key_time(3), b"held".as_slice()))
			.unwrap();
		assert_eq!(next!("the held group arrives").start, 3, "{version}");

		// Group 1 waits for credit it cannot make room for, and group 0 ranks below it.
		for key in [1, 0] {
			let late = writer
				.create_group(Frame::new(track.key_time(key), b"late".as_slice()))
				.unwrap();
			late.finish().unwrap();
		}

		let newer = writer
			.create_group(Frame::new(track.key_time(4), b"new".as_slice()))
			.unwrap();
		newer.finish().unwrap();
		assert_eq!(
			next!("the newer group waits behind the late ones").start,
			4,
			"{version}"
		);
		drop(held);
	}
}

/// Oldest first, a backlog behind a group waiting for credit stays in the cache rather than
/// giving it up: a newer group ranks below the waiting one, so every group still arrives once
/// the stream holding the credit finishes, on each protocol.
#[kio::test]
async fn an_ascending_backlog_waits_behind_a_waiting_group() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_uni_streams = Some(1 + crate::support::held_uni_streams(version));
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Ascending)
			.with_max(Duration::from_secs(30));
		let mut subscriber = remote.track("0").unwrap().subscribe(prefs).await.unwrap();
		macro_rules! next {
			($what:literal) => {
				kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
					.await
					.unwrap_or_else(|_| panic!("{version}: {}", $what))
					.unwrap()
					.unwrap()
			};
		}

		// Unfinished, so its stream holds the only credit, and outranks every newer group.
		let held = track.append_next(b"held".as_slice()).unwrap();
		assert_eq!(next!("the held group arrives").start, 0, "{version}");

		for _ in 0..3 {
			let group = track.append_next(b"x".as_slice()).unwrap();
			group.finish().unwrap();
		}
		// Let the publisher take what it would before credit returns.
		kio::clock::sleep(Duration::from_millis(100)).await;
		held.finish().unwrap();

		let mut received = Vec::new();
		while received.len() < 3 {
			received.push(next!("the backlog arrives").start);
		}
		assert_eq!(received, [1, 2, 3], "{version}");
	}
}

/// A finished stream still waiting for its acknowledgement holds credit that no group can
/// take over, so it doesn't count when ranking a waiting group: a late group ranked above it
/// but below the stream still serving waits, and a newer group resets that stream rather than
/// waiting behind the late one, on each protocol.
#[kio::test]
async fn a_closing_stream_does_not_rank_a_waiting_group() {
	const LATENCY: Duration = Duration::from_millis(100);
	const SETTLE: Duration = Duration::from_millis(10);

	for version in ["moq-lite-06", "moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let viewer = origin(2);
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let track = broadcast.broadcast().create_track("0", info).unwrap();
		// Held, so a late group may still be created below the newest one.
		let writer = track.requests();
		broadcast.announce().unwrap();

		let mut options = MockConnectOptions::new(version);
		options.transport.max_concurrent_uni_streams = Some(2 + crate::support::held_uni_streams(version));
		options.transport.latency = LATENCY;
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let _pair = connect_mock(options).await;

		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default()
			.ordered(track::Order::Descending)
			.with_max(None);
		let mut subscriber = remote.track("0").unwrap().subscribe(prefs).await.unwrap();

		// Group 7 finishes while 10 is still serving. Its FIN lands first, so the
		// preferred group takes that credit and the other waits for the reset of 10.
		let held = writer
			.create_group(Frame::new(track.key_time(10), b"held".as_slice()))
			.unwrap();
		assert_eq!(subscriber.recv_group().await.unwrap().unwrap().start, 10, "{version}");
		let closing = writer
			.create_group(Frame::new(track.key_time(7), b"closing".as_slice()))
			.unwrap();
		closing.finish().unwrap();
		kio::clock::sleep(SETTLE).await;

		// Ranked above group 7 but below group 10: it can only wait for group 7's credit.
		let late = writer
			.create_group(Frame::new(track.key_time(8), b"late".as_slice()))
			.unwrap();
		late.finish().unwrap();
		kio::clock::sleep(SETTLE).await;

		let newer = writer
			.create_group(Frame::new(track.key_time(11), b"new".as_slice()))
			.unwrap();
		newer.finish().unwrap();

		let mut newer_at = None;
		loop {
			let group = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group())
				.await
				.unwrap_or_else(|_| panic!("{version}: expected groups 11 then 8"))
				.unwrap()
				.unwrap();
			match group.start {
				11 => newer_at = Some(kio::clock::now()),
				8 => {
					assert!(
						newer_at.is_some_and(|at| at < kio::clock::now()),
						"{version}: group 11 must arrive strictly before 8"
					);
					break;
				}
				_ => {}
			}
		}
		drop(held);
	}
}

/// A direct request queued behind the stream limit sees the session end.
#[kio::test]
async fn direct_consume_closing_before_credit() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.transport.max_concurrent_bi_streams = Some(0);
		let pair = connect_mock(options).await;
		let direct = pair.client.consume_broadcast("live").unwrap();
		let mut waiting = std::pin::pin!(direct.track("video").unwrap().subscribe(None));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		kio::clock::sim::yield_now().await;
		pair.client
			.abort(moq_net::Error::Session(moq_net::SessionError::Cancel));
		let err = waiting.await.err().unwrap();
		assert_eq!(
			moq_net::SessionError::from(&err),
			moq_net::SessionError::Cancel,
			"{version}: {err:?}"
		);
	}
}

/// A lite-07 viewer of tracks `t0` onward, whose publisher grants `grant` bidi streams over a
/// link with a one-way `latency`.
struct Lite07 {
	remote: moq_net::broadcast::Consumer,
	tracks: Vec<track::Producer>,
	_route: origin::Route,
	_pair: MockPair,
}

impl Lite07 {
	async fn new(grant: usize, tracks: usize, latency: Duration) -> Self {
		let publisher = origin(1);
		let viewer = origin(2);
		let route = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let tracks = (0..tracks)
			.map(|i| route.broadcast().create_track(format!("t{i}"), info.clone()).unwrap())
			.collect();
		route.announce().unwrap();

		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.transport.max_concurrent_bi_streams = Some(grant);
		options.latency = latency;
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(viewer.clone());
		let pair = connect_mock(options).await;
		let remote = viewer
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		Self {
			remote,
			tracks,
			_route: route,
			_pair: pair,
		}
	}

	/// Write a group to each track.
	fn append(&self) {
		for track in &self.tracks {
			track.append_next(b"x".as_slice()).unwrap().finish().unwrap();
		}
	}

	/// Subscribe to `t{i}` and read its first group: the subscription, or why it failed, which
	/// lite-07 says at the subscribe or at that group. Panics if neither comes.
	async fn first_group(&self, i: usize) -> moq_net::Result<track::Subscriber> {
		let subscribe = async {
			let mut subscriber = self.remote.track(&format!("t{i}"))?.subscribe(None).await?;
			subscriber.recv_group().await?.expect("the track ended");
			Ok(subscriber)
		};
		kio::clock::timeout(STALLED, subscribe)
			.await
			.unwrap_or_else(|_| panic!("subscription {i} waited for good"))
	}
}

/// Whether lite-07 gave the subscription up for stream credit.
fn refused(result: &moq_net::Result<track::Subscriber>) -> bool {
	matches!(result, Err(moq_net::Error::StreamCredit))
}

/// AUTH holds one of the peer's bidi streams and each subscription another, and a TRACK one
/// more until its SUBSCRIBE answers, so subscriptions past `grant - 2` fail on lite-07. Each
/// reads its first group before the next asks, so its TRACK has retired.
#[kio::test]
async fn lite07_subscription_grant_boundary() {
	// The four-stream case exercises the same handoff without 10,000 live tasks in debug builds.
	let grant = if std::env::var_os("MOQ_FULL_STREAM_GRANT").is_some() {
		10_000
	} else {
		4
	};
	let lite = Lite07::new(grant, grant, Duration::ZERO).await;
	lite.append();
	let mut held = Vec::new();
	for i in 0..grant {
		let result = lite.first_group(i).await;
		match i < grant - 2 {
			true => held.push(result.unwrap_or_else(|err| panic!("subscription {i}: {err}"))),
			false => assert!(refused(&result), "subscription {i}: {:?}", result.err()),
		}
	}
}

/// A burst of lite-07 subscriptions takes returning credit in waves as each TRACK retires: as
/// many as the grant holds succeed, and only the rest fail. On a slow link the burst outlasts
/// the stall, which each wave restarts.
#[kio::test]
async fn a_lite07_burst_fills_the_grant() {
	const GRANT: usize = 8;
	for (burst, latency) in [
		(GRANT - 2, Duration::ZERO),
		(GRANT, Duration::ZERO),
		(GRANT, Duration::from_secs(2)),
	] {
		let lite = Lite07::new(GRANT, burst, latency).await;
		lite.append();
		let results = futures::future::join_all((0..burst).map(|i| lite.first_group(i))).await;
		let served = results.iter().filter(|result| result.is_ok()).count();
		assert_eq!(served, GRANT - 2, "burst of {burst} over {latency:?}");
		for result in &results {
			assert!(result.is_ok() || refused(result), "{:?}", result.as_ref().err());
		}
	}
}

/// A lite-07 subscription waiting on credit that stopped returning fails: a live join on an
/// empty track holds its TRACK open for the first group. That group retires the TRACK, whose
/// credit serves a later subscription.
#[kio::test]
async fn a_lite07_subscription_fails_once_credit_stops_returning() {
	// AUTH, the first subscription's SUBSCRIBE and TRACK, and the second's TRACK.
	let lite = Lite07::new(4, 3, Duration::ZERO).await;
	let mut first = lite.remote.track("t0").unwrap().subscribe(None).await.unwrap();
	let result = lite.first_group(1).await;
	assert!(refused(&result), "{:?}", result.err());

	lite.append();
	let group = kio::clock::timeout(WAITING, first.recv_group())
		.await
		.expect("the held subscription delivers")
		.unwrap()
		.unwrap();
	assert_eq!(group.start, 0);
	lite.first_group(2).await.unwrap();
}

/// A lite-07 subscription to a track whose info a reader holds opens only its SUBSCRIBE, while
/// that info's TRACK holds a stream: it too fails once credit stops returning.
#[kio::test]
async fn a_lite07_subscription_after_its_info_fails_once_credit_stops_returning() {
	// AUTH, the first subscription, and the TRACK held for the info.
	let lite = Lite07::new(3, 2, Duration::ZERO).await;
	lite.append();
	let _first = lite.first_group(0).await.unwrap();
	let _info = lite.remote.track("t1").unwrap().info().await.unwrap();
	let result = lite.first_group(1).await;
	assert!(refused(&result), "{:?}", result.err());
}

/// Each catalog revision replaces an empty auxiliary track. The relay must return the
/// viewer's SUBSCRIBE credit even though the publisher never sent a SUBSCRIBE_START.
#[kio::test]
async fn lite07_empty_revisions_return_stream_credit() {
	let version = "moq-lite-07".parse::<Version>().unwrap();
	let publisher = origin(1);
	let relay = origin(2);
	let viewer = origin(3);
	let broadcast = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let mut upstream = MockConnectOptions::new(version);
	upstream.server_publish = Some(publisher.consume());
	upstream.client_subscribe = Some(relay.clone());
	let _upstream = connect_mock(upstream).await;
	let mut downstream = MockConnectOptions::new(version);
	// AUTH plus exactly one TRACK and SUBSCRIBE pair.
	downstream.transport.max_concurrent_bi_streams = Some(3);
	downstream.server_publish = Some(relay.consume());
	downstream.client_subscribe = Some(viewer.clone());
	let _downstream = connect_mock(downstream).await;
	let remote = viewer
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();

	for revision in 0..4 {
		let name = format!("{revision}.ts");
		let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.broadcast().create_track(name.clone(), info).unwrap();
		let join = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: Some(WAITING),
			max: Some(WAITING),
		})]);
		let mut sub = remote.track(&name).unwrap().subscribe(join).await.unwrap();
		crate::support::harness::subscribed(&track).await;
		let _finished = track.finish().unwrap();
		assert!(sub.recv_group().await.unwrap().is_none());
	}
}
