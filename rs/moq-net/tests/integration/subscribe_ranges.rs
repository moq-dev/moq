#![cfg(feature = "async")]

//! Subscribers asking for different ranges of one track share a single upstream
//! subscription, and each still gets the groups its own range asks for.

use crate::WithMax as _;
use crate::support;
use crate::support::EveryRange;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::track::{Info, Order, Range, Start, Subscription};
use moq_net::{Timestamp, Version, cache};
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Lite-05/06 copies refuse a range naming a key, which their upstream numbers by sequence.
const LITE: &[&str] = &["moq-lite-07"];

const TRANSPORT: &[&str] = &["moq-transport-18", "moq-transport-22", "moq-transport-23"];

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A millisecond track with no publisher max age, so ranges reach its superseded groups.
fn timed() -> Info {
	Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

fn write_group(track: &moq_net::track::Producer, key: u64) {
	let group = track
		.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// A live join at the latest group.
fn live() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::LATEST)])
}

/// The next group's key, or `None` once the track ends or nothing arrives in time.
async fn next(sub: &mut moq_net::track::Subscriber) -> Option<u64> {
	let group = kio::clock::timeout(TIMEOUT, sub.recv_group()).await.ok()?;
	group.expect("recv_group").map(|group| group.start)
}

async fn read_all(sub: &mut moq_net::track::Subscriber) -> Vec<u64> {
	let mut got = Vec::new();
	while let Some(key) = next(sub).await {
		got.push(key);
	}
	got
}

async fn subscribe(remote: &moq_net::broadcast::Consumer, subscription: Subscription) -> moq_net::track::Subscriber {
	remote
		.track("quiet")
		.unwrap()
		.subscribe(subscription)
		.await
		.expect("subscribe")
}

/// What a subscriber from group 4 and a live one each read from a quiet track whose
/// newest group is 3, then from group 4 once it arrives. `version` connects them to the
/// publisher, through a relay hop when `relay` is set; `None` reads in-process. The one
/// from group 4 subscribes first, and its request reaches the publisher before the live
/// one joins.
async fn ahead_then_live(version: Option<&str>, relay: bool) -> (Vec<u64>, Vec<u64>) {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("quiet", timed()).unwrap();
	broadcast.announce().unwrap();
	for key in 0..=3 {
		write_group(&track, key);
	}

	let relay_origin = produce_origin(2);
	let subscriber = produce_origin(3);
	let mut sessions = Vec::new();
	let remote = match version {
		None => broadcast.broadcast().consume(),
		Some(version) => {
			let version: Version = version.parse().unwrap();
			if relay {
				let mut options = MockConnectOptions::new(version);
				options.server_publish = Some(publisher.consume());
				options.client_subscribe = Some(relay_origin.clone());
				sessions.push(connect_mock(options).await);
			}
			let mut options = MockConnectOptions::new(version);
			options.server_publish = Some(match relay {
				true => relay_origin.consume(),
				false => publisher.consume(),
			});
			options.client_subscribe = Some(subscriber.clone());
			sessions.push(connect_mock(options).await);

			let consumer = subscriber.consume();
			kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
				.await
				.expect("resolve timeout")
				.expect("broadcast resolves")
				.unwrap()
		}
	};

	let mut ahead = subscribe(&remote, Subscription::default().with_ranges([support::keys(4..)])).await;
	kio::clock::timeout(TIMEOUT, crate::support::wanted(track.demand()))
		.await
		.expect("no subscriber appeared")
		.unwrap();
	kio::clock::sleep(Duration::from_millis(10)).await;
	let mut live = subscribe(&remote, live()).await;

	// The live subscriber reads group 3 before group 4 supersedes it.
	let mut live_got: Vec<u64> = next(&mut live).await.into_iter().collect();
	write_group(&track, 4);
	let track = track.finish().unwrap();

	live_got.extend(read_all(&mut live).await);
	let ahead_got = read_all(&mut ahead).await;
	drop((track, sessions, relay_origin, subscriber, broadcast, publisher));
	(ahead_got, live_got)
}

/// Lite-07 carries every range a subscriber asks for, so the publisher is asked for only
/// the groups they name; an older wire carries the one span covering them. Either way the
/// subscriber reads just its own groups.
#[kio::test]
async fn sparse_ranges_reach_the_publisher_on_lite07() {
	let sparse = [support::keys(0..1), support::keys(3..4)];
	for version in LITE {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("quiet", timed()).unwrap();
		broadcast.announce().unwrap();

		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		let session = connect_mock(options).await;
		let consumer = subscriber.consume();
		let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();

		let subscription = Subscription::default()
			.with_ranges(sparse)
			.with_max(Duration::from_secs(60));
		let mut reader = subscribe(&remote, subscription).await;
		kio::clock::timeout(TIMEOUT, crate::support::wanted(track.demand()))
			.await
			.expect("no subscriber appeared")
			.unwrap();
		let asked = track.subscription().expect("the publisher holds the demand").ranges;
		match *version {
			"moq-lite-07" => assert_eq!(asked, sparse, "{version}"),
			_ => assert_eq!(asked.len(), 1, "{version}: one span, got {asked:?}"),
		}

		// Written once the demand is read: lite-07 ends the subscription once it covers them.
		for key in 0..=4 {
			write_group(&track, key);
		}
		let track = track.finish().unwrap();
		let mut got = read_all(&mut reader).await;
		got.sort_unstable();
		assert_eq!(got, [0, 3], "{version}");
		drop((track, session, subscriber, broadcast, publisher));
	}
}

/// A live viewer's fresh lite-07 copy, cached nothing yet, asks its upstream for the live
/// edge, not every group from the oldest, directly or through a relay.
#[kio::test]
async fn a_live_viewer_asks_lite07_upstream_for_the_live_edge() {
	let version: Version = "moq-lite-07".parse().unwrap();
	for relay in [false, true] {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("quiet", timed()).unwrap();
		broadcast.announce().unwrap();

		let relay_origin = produce_origin(2);
		let subscriber = produce_origin(3);
		let mut sessions = Vec::new();
		if relay {
			let mut options = MockConnectOptions::new(version);
			options.server_publish = Some(publisher.consume());
			options.client_subscribe = Some(relay_origin.clone());
			sessions.push(connect_mock(options).await);
		}
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(match relay {
			true => relay_origin.consume(),
			false => publisher.consume(),
		});
		options.client_subscribe = Some(subscriber.clone());
		sessions.push(connect_mock(options).await);

		let consumer = subscriber.consume();
		let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();

		let _live = subscribe(&remote, live()).await;
		kio::clock::timeout(TIMEOUT, crate::support::wanted(track.demand()))
			.await
			.expect("no subscriber appeared")
			.unwrap();
		let asked = track.subscription().expect("the publisher holds the demand").ranges;
		assert_eq!(asked, [Range::from(Start::LATEST)], "relay={relay}: a live join");
		drop((track, sessions, relay_origin, subscriber, broadcast, publisher));
	}
}

/// A subscriber from group 4 merged with a live one doesn't floor the shared subscription
/// at 4: the live one still gets group 3.
#[kio::test]
async fn a_live_subscriber_merged_with_one_ahead_still_gets_the_newest_group() {
	let want = (vec![4], vec![3, 4]);
	let mut failures = Vec::new();

	// In-process the start is time 4, which lies in group 3 until group 4 starts, and a time
	// start is history, so that reader gets group 3 too, after group 4 since it holds both. A
	// wire carries it as group 4.
	let got = ahead_then_live(None, false).await;
	if got != (vec![4, 3], vec![3, 4]) {
		failures.push(format!("in-process: {got:?}"));
	}
	for version in LITE.iter().chain(TRANSPORT) {
		for relay in [false, true] {
			let got = ahead_then_live(Some(version), relay).await;
			if got != want {
				failures.push(format!("{version} relay={relay}: {got:?}"));
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// A timed draft-22 track, with or without a forwarding hop.
struct RangeFixture {
	track: moq_net::track::Producer,
	remote: moq_net::broadcast::Consumer,
	_sessions: Vec<support::harness::MockPair>,
	_origins: [moq_net::origin::Producer; 3],
	_broadcast: moq_net::origin::Route,
}

impl RangeFixture {
	/// The forwarding hop's own view of the broadcast, which reads its cache directly.
	fn relay(&self) -> moq_net::origin::Consumer {
		self._origins[1].consume()
	}
}

async fn range_fixture(relay: bool) -> RangeFixture {
	range_fixture_version("moq-transport-22", relay).await
}

async fn range_fixture_version(version: &str, relay: bool) -> RangeFixture {
	range_fixture_history(version, relay, 6).await
}

async fn range_fixture_history(version: &str, relay: bool, history: u64) -> RangeFixture {
	range_fixture_from(produce_origin(1), version, relay, history).await
}

async fn range_fixture_from(
	publisher: moq_net::origin::Producer,
	version: &str,
	relay: bool,
	history: u64,
) -> RangeFixture {
	let broadcast = publisher
		.route("ranges", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("quiet", timed()).unwrap();
	broadcast.announce().unwrap();
	for key in 0..history {
		let group = track
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
	let relay_origin = produce_origin(2);
	let subscriber = produce_origin(3);
	let version = version.parse().unwrap();
	let mut sessions = Vec::new();
	if relay {
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay_origin.clone());
		sessions.push(connect_mock(options).await);
	}
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(if relay {
		relay_origin.consume()
	} else {
		publisher.consume()
	});
	options.client_subscribe = Some(subscriber.clone());
	sessions.push(connect_mock(options).await);
	let consumer = subscriber.consume();
	let remote = consumer
		.follow("ranges", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	RangeFixture {
		track,
		remote,
		_sessions: sessions,
		_origins: [publisher, relay_origin, subscriber],
		_broadcast: broadcast,
	}
}

/// Mixed fixed and live ranges retain history for both live and finished cached sources.
#[kio::test]
async fn initial_mixed_ranges_keep_the_absolute_history() {
	for version in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		for relay in [false, true] {
			for finished in [false, true] {
				let fixture = range_fixture_version(version, relay).await;
				let mut _finished = None;
				if finished {
					// Warmed at the live edge only.
					let live_only = Subscription::default().with_ranges([Range::from(Start::LATEST)]);
					let mut warm = subscribe(&fixture.remote, live_only).await;
					assert_eq!(next(&mut warm).await, Some(5));
					_finished = Some(fixture.track.clone().finish().unwrap());
					assert_eq!(next(&mut warm).await, None);
				}
				let subscription =
					Subscription::default().with_ranges([support::keys(1..2), Range::from(Start::LATEST)]);
				let mut reader = subscribe(&fixture.remote, subscription).await;
				let mut got = Vec::new();
				for _ in 0..2 {
					got.push(next(&mut reader).await.unwrap_or_else(|| {
						panic!(
							"{version} relay={relay} finished={finished}: a mixed range group is missing; got {got:?}"
						)
					}));
				}
				got.sort_unstable();
				assert_eq!(got, [1, 5], "{version} relay={relay} finished={finished}");
			}
		}
	}
}

/// A widening fill crosses cached groups without replacing them or losing the groups
/// after them. A later narrowing reaches the publisher and can be widened again.
#[kio::test]
async fn draft22_updates_both_bounds_across_cached_groups() {
	for relay in [false, true] {
		let mut fixture = range_fixture(relay).await;
		// Reaching the live group 5, so the copy subscribes: history alone is fetched.
		let initial = Subscription::default()
			.with_ranges([support::keys(2..4), support::keys(5..6)])
			.with_max(None)
			.ordered(moq_net::track::Order::Ascending);
		let mut reader = subscribe(&fixture.remote, initial.clone()).await;
		let mut seen = Vec::new();
		for _ in 0..3 {
			seen.push(next(&mut reader).await.unwrap());
		}
		seen.sort_unstable();
		assert_eq!(seen, [2, 3, 5]);
		reader
			.update(initial.clone().with_ranges([support::keys(0..6)]))
			.unwrap();
		let mut got = Vec::new();
		for _ in 0..3 {
			let seen = next(&mut reader).await;
			got.push(seen.expect("a widened group never arrived"));
		}
		got.sort_unstable();
		assert_eq!(got, [0, 1, 4], "relay={relay}");
		reader
			.update(initial.clone().with_ranges([support::keys(4..5)]))
			.unwrap();
		kio::clock::timeout(
			TIMEOUT,
			kio::wait(|waiter| {
				assert!(
					matches!(reader.poll_recv_group(waiter), std::task::Poll::Ready(Ok(None))),
					"the narrowed reader read its range"
				);
				loop {
					if fixture.track.subscription().is_some_and(|subscription| {
						subscription.ranges == [support::keys(4..5).with_order(moq_net::track::Order::Ascending)]
					}) {
						return std::task::Poll::Ready(());
					}
					if fixture.track.poll_subscription_changed(waiter).is_pending() {
						return std::task::Poll::Pending;
					}
				}
			}),
		)
		.await
		.expect("the narrowed range never reached the publisher");
		reader.update(initial.with_ranges([support::keys(0..)])).unwrap();
		let group = fixture
			.track
			.append_group(Frame::new(Timestamp::from_millis(6).unwrap(), b"later".as_slice()))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(next(&mut reader).await, Some(6), "relay={relay}");
	}
}

/// Draft 22 names groups by ID, and a time anchor is the group ID with that key, so a time
/// end goes upstream as is, whether or not the copy holds the group it names.
#[kio::test]
async fn draft22_carries_time_ends_as_group_ids() {
	for relay in [false, true] {
		let mut fixture = range_fixture(relay).await;
		// Reaching the live group 5, so the copy subscribes: history alone is fetched.
		let initial = Subscription::default()
			.with_ranges([support::keys(2..4), support::keys(5..6)])
			.with_max(None)
			.ordered(moq_net::track::Order::Ascending);
		let mut reader = subscribe(&fixture.remote, initial.clone()).await;
		let mut seen = Vec::new();
		for _ in 0..3 {
			seen.push(next(&mut reader).await.unwrap());
		}
		seen.sort_unstable();
		assert_eq!(seen, [2, 3, 5]);
		reader
			.update(initial.with_ranges([Range::from(moq_net::track::Start::Time(0)).with_end(2)]))
			.unwrap();
		let mut got = vec![next(&mut reader).await.unwrap(), next(&mut reader).await.unwrap()];
		got.sort_unstable();
		assert_eq!(got, [0, 1], "relay={relay}");
		kio::clock::timeout(TIMEOUT, async {
			loop {
				if fixture.track.subscription().is_some_and(|subscription| {
					subscription.ranges == [support::keys(0..3).with_order(moq_net::track::Order::Ascending)]
				}) {
					break;
				}
				fixture.track.subscription_changed().await.unwrap();
			}
		})
		.await
		.expect("the group end never reached the publisher");
	}
	// A cold copy holds none of the groups the end names.
	let fixture = range_fixture(false).await;
	let requested = Subscription::default()
		.with_ranges([Range::from(moq_net::track::Start::Time(0)).with_end(2)])
		.with_max(None);
	let mut reader = subscribe(&fixture.remote, requested).await;
	let mut got = read_all(&mut reader).await;
	got.sort_unstable();
	assert_eq!(got, [0, 1, 2]);
}

/// A quiet current group does not hold its filled head while a later range update
/// asks for older history; the subgroup header transfers ownership before any tail byte.
#[kio::test]
async fn draft22_can_widen_while_the_current_group_is_quiet() {
	for relay in [false, true] {
		let fixture = range_fixture(relay).await;
		let quiet = fixture
			.track
			.append_group(Frame::new(Timestamp::from_millis(6).unwrap(), b"head".as_slice()))
			.unwrap();
		let mut live = subscribe(&fixture.remote, live()).await;
		let mut current = kio::clock::timeout(TIMEOUT, live.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(current.start, 6);
		assert_eq!(
			kio::clock::timeout(TIMEOUT, current.read_frame())
				.await
				.unwrap()
				.unwrap()
				.unwrap()
				.payload,
			b"head".as_slice()
		);
		let mut history = subscribe(
			&fixture.remote,
			Subscription::default()
				.with_ranges([support::keys(0..2)])
				.with_max(None),
		)
		.await;
		let mut got = [next(&mut history).await.unwrap(), next(&mut history).await.unwrap()];
		got.sort_unstable();
		assert_eq!(got, [0, 1], "relay={relay}");
		quiet.finish().unwrap();
		assert!(
			kio::clock::timeout(TIMEOUT, current.read_frame())
				.await
				.unwrap()
				.unwrap()
				.is_none()
		);
	}
}

/// Draft-18 peers already join live and fetch the head. Their filters can narrow that
/// established subscription and widen it over groups published meanwhile.
#[kio::test]
async fn draft18_updates_narrow_then_widen() {
	let version = "moq-transport-18";
	for relay in [false, true] {
		let mut fixture = range_fixture_version(version, relay).await;
		let initial = Subscription::default().with_ranges([support::keys(5..)]).with_max(None);
		let mut reader = subscribe(&fixture.remote, initial.clone()).await;
		let mut seen = Vec::new();
		for _ in 0..1 {
			seen.push(next(&mut reader).await.expect("initial history"));
		}
		seen.sort_unstable();
		assert_eq!(seen, [5], "{version} relay={relay}");
		reader
			.update(initial.clone().with_ranges([support::keys(6..7)]))
			.unwrap();
		// Group 5 is the newest, so until a later one starts it holds time 6: the narrowed
		// range still asks from it.
		let narrowed = Range::from(moq_net::track::Start::Time(5)).with_end(6);
		kio::clock::timeout(
			TIMEOUT,
			kio::wait(|waiter| {
				assert!(reader.poll_recv_group(waiter).is_pending());
				loop {
					if fixture
						.track
						.subscription()
						.is_some_and(|subscription| subscription.ranges == [narrowed])
					{
						return std::task::Poll::Ready(());
					}
					if fixture.track.poll_subscription_changed(waiter).is_pending() {
						return std::task::Poll::Pending;
					}
				}
			}),
		)
		.await
		.unwrap_or_else(|_| panic!("{version} relay={relay}: narrowing did not reach the publisher"));
		for key in 6..8 {
			let group = fixture
				.track
				.append_group(Frame::new(
					Timestamp::from_millis(key).unwrap(),
					key.to_be_bytes().as_slice(),
				))
				.unwrap();
			group.finish().unwrap();
		}
		reader.update(initial).unwrap();
		let mut seen = Vec::new();
		for _ in 0..2 {
			let mut group = kio::clock::timeout(TIMEOUT, reader.recv_group())
				.await
				.unwrap_or_else(|_| panic!("{version} relay={relay}: widening lost history; got {seen:?}"))
				.unwrap()
				.unwrap();
			seen.push(group.start);
			let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.unwrap()
				.unwrap()
				.unwrap();
			assert_eq!(frame.payload, group.start.to_be_bytes().as_slice());
			assert!(
				kio::clock::timeout(TIMEOUT, group.read_frame())
					.await
					.unwrap()
					.unwrap()
					.is_none()
			);
		}
		seen.sort_unstable();
		assert_eq!(seen, [6, 7], "{version} relay={relay}");
	}
}

/// Empty ranges end the read and retire only demand no other reader holds. A later
/// widening reuses the copy and joins the new live group, without disturbing a sibling
/// reader.
#[kio::test]
async fn empty_ranges_retire_the_wire_and_can_widen_again() {
	for version in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		for relay in [false, true] {
			let mut fixture = range_fixture_version(version, relay).await;
			let live = live();
			let mut reader = subscribe(&fixture.remote, live.clone()).await;
			let mut sibling = subscribe(&fixture.remote, live.clone()).await;
			assert_eq!(next(&mut reader).await, Some(5));
			assert_eq!(next(&mut sibling).await, Some(5));
			reader.update(live.clone().with_ranges([])).unwrap();
			assert!(matches!(
				reader.poll_recv_group(&kio::Waiter::noop()),
				std::task::Poll::Ready(Ok(None))
			));
			let group = fixture
				.track
				.append_group(Frame::new(Timestamp::from_millis(6).unwrap(), b"sibling".as_slice()))
				.unwrap();
			group.finish().unwrap();
			assert_eq!(next(&mut sibling).await, Some(6), "{version} relay={relay}");
			reader.update(live.clone()).unwrap();
			assert_eq!(next(&mut reader).await, Some(6));
			drop(sibling);
			reader.update(live.clone().with_ranges([])).unwrap();
			kio::clock::timeout(
				TIMEOUT,
				kio::wait(|waiter| {
					assert!(matches!(
						reader.poll_recv_group(waiter),
						std::task::Poll::Ready(Ok(None))
					));
					loop {
						if fixture.track.subscription().is_none() {
							return std::task::Poll::Ready(());
						}
						if fixture.track.poll_subscription_changed(waiter).is_pending() {
							return std::task::Poll::Pending;
						}
					}
				}),
			)
			.await
			.unwrap_or_else(|_| panic!("{version} relay={relay}: empty demand retained a wire subscription"));
			let group = fixture
				.track
				.append_group(Frame::new(Timestamp::from_millis(7).unwrap(), b"resumed".as_slice()))
				.unwrap();
			group.finish().unwrap();
			reader.update(live).unwrap();
			assert_eq!(next(&mut reader).await, Some(7), "{version} relay={relay}");
		}
	}
}

/// A largest-group fill finishes its snapshot before the publisher produces another group.
#[kio::test]
async fn draft22_cold_widening_finishes_the_largest_group() {
	for relay in [false, true] {
		let mut fixture = range_fixture_history("moq-transport-22", relay, 0).await;
		let initial = Subscription::default().with_ranges([support::keys(2..)]).with_max(None);
		let mut reader = subscribe(&fixture.remote, initial.clone()).await;
		for start in [0, 1, 2] {
			let future = start + 1;
			reader
				.update(initial.clone().with_ranges([support::keys(future..)]))
				.unwrap();
			// Only the narrowing itself says it landed: what the last step left the publisher
			// holding may still be there, or still be on its way.
			let narrowed = support::keys(future..);
			kio::clock::timeout(
				TIMEOUT,
				kio::wait(|waiter| {
					assert!(reader.poll_recv_group(waiter).is_pending());
					loop {
						if fixture
							.track
							.subscription()
							.is_some_and(|subscription| subscription.ranges == [narrowed])
						{
							return std::task::Poll::Ready(());
						}
						if fixture.track.poll_subscription_changed(waiter).is_pending() {
							return std::task::Poll::Pending;
						}
					}
				}),
			)
			.await
			.unwrap_or_else(|_| panic!("relay={relay}: narrowing to {future} stalled"));
			for key in start..future {
				let group = fixture
					.track
					.append_group(Frame::new(
						Timestamp::from_millis(key).unwrap(),
						key.to_be_bytes().as_slice(),
					))
					.unwrap();
				group.finish().unwrap();
			}
			reader
				.update(initial.clone().with_ranges([support::keys(start..)]))
				.unwrap();
			let mut keys = Vec::new();
			for _ in start..future {
				let mut group = kio::clock::timeout(TIMEOUT, reader.recv_group())
					.await
					.unwrap_or_else(|_| {
						panic!("relay={relay}: a filled group from {start} did not arrive; got {keys:?}")
					})
					.unwrap()
					.unwrap();
				keys.push(group.start);
				let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
					.await
					.unwrap()
					.unwrap()
					.unwrap();
				assert_eq!(frame.payload, group.start.to_be_bytes().as_slice());
				assert!(
					kio::clock::timeout(TIMEOUT, group.read_frame())
						.await
						.unwrap_or_else(|_| panic!("relay={relay}: group {} never finished", group.start))
						.unwrap()
						.is_none()
				);
			}
			keys.sort_unstable();
			assert_eq!(keys, [start]);
		}
	}
}

/// A covered bounded subscription stays open on every version: a lite-07 publisher keeps
/// the stream open for an update rather than FIN it, and older ones park, since their
/// subscriber reads a FIN as the track's end. The track does not end, the same range reads
/// again from the cache, and a wider one reaches upstream for the rest, past a group that
/// never existed. The demand goes once the readers do.
#[kio::test]
async fn a_covered_bounded_subscription_stays_open() {
	for version in LITE {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("quiet", timed()).unwrap();
		broadcast.announce().unwrap();
		for key in [0, 1, 2, 4, 5] {
			write_group(&track, key);
		}

		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		let session = connect_mock(options).await;
		let consumer = subscriber.consume();
		let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();

		let bounded = |range: std::ops::Range<u64>| {
			Subscription::default()
				.with_max(Duration::from_secs(60))
				.with_ranges([support::keys(range)])
				.ordered(moq_net::track::Order::Ascending)
		};
		let mut reader = subscribe(&remote, bounded(1..3)).await;
		assert_eq!(next(&mut reader).await, Some(1), "{version}");
		assert_eq!(next(&mut reader).await, Some(2), "{version}");

		let released = kio::clock::timeout(TIMEOUT, crate::support::unwanted(track.demand())).await;
		assert!(released.is_err(), "{version}: the covered subscription stays open");
		assert!(
			kio::clock::timeout(TIMEOUT, reader.finished()).await.is_err(),
			"{version}: the track goes on"
		);

		let mut again = subscribe(&remote, bounded(1..3)).await;
		assert_eq!(next(&mut again).await, Some(1), "{version}");
		assert_eq!(next(&mut again).await, Some(2), "{version}");

		let mut wider = subscribe(&remote, bounded(1..6)).await;
		let mut got = Vec::new();
		for _ in 0..4 {
			got.extend(next(&mut wider).await);
		}
		// Before lite-07 the wire carries no order, so the upstream serves newest first.
		got.sort();
		assert_eq!(got, [1, 2, 4, 5], "{version}");

		drop((reader, again, wider));
		kio::clock::timeout(Duration::from_secs(60), crate::support::unwanted(track.demand()))
			.await
			.unwrap_or_else(|_| panic!("{version}: the demand leaves with the readers"))
			.unwrap();
		drop((track, session, subscriber, broadcast, publisher));
	}
}

/// A gap that opens after the live join must reach the publisher under the reader's bound.
#[kio::test]
async fn a_relay_preserves_the_max_delay_of_a_live_gap_fill() {
	let fixture = range_fixture_history("moq-lite-07", true, 0).await;
	let requests = fixture.track.requests();
	let write = |key, end| {
		requests
			.create_group(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
			.unwrap()
			.finish_at(end)
			.unwrap();
	};
	write(0, 1000);
	let max = Some(Duration::from_secs(3));
	let live = Range::from(Start::Live { min: None, max }).with_order(Order::Ascending);
	let mut reader = subscribe(&fixture.remote, Subscription::default().with_ranges([live]))
		.await
		.ordered();
	assert_eq!(reader.next_group().await.unwrap().unwrap().start, 0);

	write(41_000, 42_000);
	let fill = kio::wait(|waiter| {
		assert!(reader.poll_next_group(waiter).is_pending());
		requests.poll_requested_fill(waiter)
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(fill.start().group..fill.end(), 1000..41_000);
	assert_eq!(fill.max_delay(), max);
}

/// A relay whose cache holds only some of a track's history answers one subscription for a
/// past range wider than it holds plus the live edge, newest or oldest first: it serves what
/// it caches and fills the rest from the publisher. Every sequence in range is delivered once
/// or skipped, so the read ends with the track instead of waiting on a hole.
#[kio::test]
async fn a_relay_with_holes_answers_a_wide_past_range_plus_live() {
	// With no budget only SUBSCRIBE_DROP settles the holes, so that path is tested on its own.
	for budget in [None, Some(BUDGET)] {
		holes_through_a_relay("moq-lite-07", budget).await;
	}
}

/// A budget the past range stays inside while it's read, and the live group then leaves behind.
const BUDGET: Duration = Duration::from_secs(60);

async fn holes_through_a_relay(version: &str, budget: Option<Duration>) {
	// The publisher drops group 4 and never produces group 7. Group 8 lies outside both ranges.
	const DROPPED: u64 = 4;
	const ABSENT: u64 = 7;
	const WANT: [u64; 8] = [0, 1, 2, 3, 5, 6, 9, LIVE_MILLIS];
	// History is stamped within a second, so the whole past range is fresh when read. The
	// live group lands far past the budget, which then rules both holes out.
	const LIVE_MILLIS: u64 = 100_000;
	let mut failures = Vec::new();
	for order in [Order::Ascending, Order::Descending] {
		let name = format!("{version} {order:?} budget={budget:?}");
		let fixture = range_fixture_history(version, true, 0).await;
		for key in (0..=9).filter(|key| *key != ABSENT) {
			let group = fixture
				.track
				.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
				.unwrap();
			if key == DROPPED {
				group.abort();
				continue;
			}
			group.finish().unwrap();
		}

		// Warm the relay's cache with groups 1 and 5 alone, one-group runs every wire fills.
		let relay = kio::clock::timeout(TIMEOUT, fixture.relay().follow("ranges", None).unwrap().available())
			.await
			.expect("relay resolve timeout")
			.unwrap()
			.expect("the relay resolves the broadcast");
		let mut warm = subscribe(
			&relay,
			Subscription::default()
				.with_ranges([keys(1..2), keys(5..6)])
				.with_max(None),
		)
		.await;
		let mut warmed = read_all(&mut warm).await;
		warmed.sort_unstable();
		assert_eq!(warmed, [1, 5], "{name}: the warm reader");
		drop(warm);

		let mut reader = subscribe(
			&fixture.remote,
			Subscription::default()
				.with_max(budget)
				.with_ranges([keys(0..8), Range::from(Start::LATEST)])
				.ordered(order),
		)
		.await;
		// Everything in range that exists now, before the live edge moves.
		let mut got = Vec::new();
		for _ in 0..WANT.len() - 1 {
			got.extend(next(&mut reader).await);
		}
		let group = fixture
			.track
			.append_group(Frame::new(
				Timestamp::from_millis(LIVE_MILLIS).unwrap(),
				b"x".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
		let _finished = fixture.track.clone().finish().unwrap();
		// The read ends only once every key in range was delivered or skipped.
		loop {
			match kio::clock::timeout(TIMEOUT, reader.recv_group()).await {
				Ok(Ok(Some(group))) => got.push(group.start),
				Ok(Ok(None)) => break,
				Ok(Err(err)) => {
					failures.push(format!("{name}: {err} after {got:?}"));
					break;
				}
				Err(_) => {
					failures.push(format!("{name}: stalled after {got:?}"));
					break;
				}
			}
		}
		let mut sorted = got.clone();
		sorted.sort_unstable();
		if sorted != WANT {
			failures.push(format!("{name}: {got:?}"));
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// The groups keyed in `range`, as a time range: a time end is the last key it holds.
fn keys(range: std::ops::Range<u64>) -> Range {
	Range::from(moq_net::track::Start::Time(range.start)).with_end(range.end - 1)
}

/// A viewer reading each round's finished groups as one bounded span through a relay gets every
/// group whole. Each round's subscription widens the last one, then narrows once that reader
/// leaves, and the upstream serves the newest group again for each update.
#[kio::test]
async fn a_bounded_span_over_cached_groups_arrives_whole() {
	const BURST: u64 = 2;
	const FRAMES: usize = 4;
	// A pool that expires groups only when the test polls it, so each round misses the last's.
	let pooled = |hop: u64| {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
		config.pool = pool.clone();
		config.proxy = true;
		let (producer, driver) = moq_net::origin::Producer::new(config);
		support::harness::spawn(driver);
		(producer, pool)
	};
	for version in LITE.iter().chain(TRANSPORT) {
		let (publisher, publisher_pool) = pooled(1);
		let (relay, relay_pool) = pooled(2);
		let (viewer, viewer_pool) = pooled(3);
		let route = publisher
			.route("ranges", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = route.broadcast().create_track("quiet", timed()).unwrap();
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(relay.clone());
		let _upstream = connect_mock(options).await;
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_publish = Some(relay.consume());
		options.client_subscribe = Some(viewer.clone());
		let _downstream = connect_mock(options).await;
		let remote = viewer
			.consume()
			.follow("ranges", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();

		let mut now = moq_net::clock::Instant::now();
		for round in 0..8 {
			now = now.saturating_add(cache::DEFAULT_EXPIRY);
			for pool in [&publisher_pool, &relay_pool, &viewer_pool] {
				pool.poll(now, &kio::Waiter::noop());
			}
			let keys = round * BURST..(round + 1) * BURST;
			for key in keys.clone() {
				let frame = || Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice());
				let mut group = track.append_group(frame()).unwrap();
				for _ in 1..FRAMES {
					group.write_frame(frame()).unwrap();
				}
				group.finish().unwrap();
			}
			let range = Range::from(Start::Time(keys.start))
				.with_end(keys.end - 1)
				.with_order(Order::Ascending);
			let mut span = subscribe(&remote, Subscription::from(range)).await;
			let mut got = Vec::new();
			for _ in keys.clone() {
				let group = kio::clock::timeout(TIMEOUT, span.recv_group()).await;
				let mut group = group
					.unwrap_or_else(|_| panic!("{version} round {round}: stalled after {got:?}"))
					.unwrap()
					.unwrap_or_else(|| panic!("{version} round {round}: ended after {got:?}"));
				let mut frames = 0;
				while group.read_frame().await.unwrap().is_some() {
					frames += 1;
				}
				got.push((group.start, frames));
			}
			got.sort_unstable();
			let whole: Vec<_> = keys.map(|key| (key, FRAMES)).collect();
			assert_eq!(got, whole, "{version} round {round}");
		}
	}
}

/// Moving a bounded range wholly past its old end asks the publisher for the new range alone,
/// not for its history, which it may no longer hold and would then refuse with the rest.
#[kio::test]
async fn a_range_moved_past_its_end_leaves_history_alone() {
	for version in LITE.iter().chain(TRANSPORT) {
		for relay in [false, true] {
			let mut fixture = range_fixture_history(version, relay, 2).await;
			let bounded = |range| Subscription::default().with_ranges([keys(range)]).with_max(None);
			let mut reader = subscribe(&fixture.remote, bounded(0..2)).await;
			let mut got = vec![next(&mut reader).await, next(&mut reader).await];
			got.sort_unstable();
			assert_eq!(got, [Some(0), Some(1)], "{version} relay={relay}");

			reader.update(bounded(4..6)).unwrap();
			kio::clock::timeout(
				TIMEOUT,
				kio::wait(|waiter| {
					assert!(reader.poll_recv_group(waiter).is_pending());
					loop {
						let demand = fixture.track.subscription().map_or(Vec::new(), |demand| demand.ranges);
						assert!(
							demand.iter().all(|range| range.start != Start::Oldest),
							"{version} relay={relay}: {demand:?}"
						);
						if demand.iter().any(|range| range.end == Some(5)) {
							return std::task::Poll::Ready(());
						}
						if fixture.track.poll_subscription_changed(waiter).is_pending() {
							return std::task::Poll::Pending;
						}
					}
				}),
			)
			.await
			.unwrap_or_else(|_| panic!("{version} relay={relay}: the move never reached the publisher"));
			for key in 2..=6 {
				write_group(&fixture.track, key);
			}
			let mut got = vec![next(&mut reader).await, next(&mut reader).await];
			got.sort_unstable();
			assert_eq!(got, [Some(4), Some(5)], "{version} relay={relay}");
		}
	}
}

/// How the publisher lost a group of its history.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lost {
	Aborted,
	Evicted,
}

/// Widening a bounded range over history the publisher lost some of delivers every group it
/// still holds, wherever in the range the lost one sits.
#[kio::test]
async fn widening_over_a_lost_group_delivers_the_rest() {
	const LAST: u64 = 4;
	let mut failures = Vec::new();
	for version in TRANSPORT {
		for relay in [false, true] {
			for loss in [Lost::Aborted, Lost::Evicted] {
				for (lost, first, wide) in [
					// Inside the widened history.
					(1, 3..5, 0..5),
					// At its start.
					(0, 3..5, 0..5),
					// The newest group of a range ending below the track's.
					(3, 1..3, 0..4),
					// The newest group of the track.
					(4, 2..4, 0..5),
				] {
					let name = format!("{version} relay={relay} {loss:?} {lost} of {wide:?}");
					let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
					let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(1).unwrap());
					config.pool = pool;
					config.proxy = true;
					let (publisher, driver) = moq_net::origin::Producer::new(config);
					support::harness::spawn(driver);
					let fixture = range_fixture_from(publisher, version, relay, 0).await;
					// Gone before the read, or a miss would be asked of it rather than named.
					let writer = fixture.track.requests();
					let create = |key| {
						writer
							.create_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
							.unwrap()
					};
					let group = create(lost);
					let mut newest = None;
					match loss {
						Lost::Aborted => group.abort(),
						// The cache never expires a track's newest group.
						Lost::Evicted if lost == LAST => continue,
						Lost::Evicted => {
							group.finish().unwrap();
							create(LAST).finish().unwrap();
							newest = Some(LAST);
							kio::clock::sleep(cache::DEFAULT_EXPIRY * 3).await;
							assert!(!writer.has_group(lost), "{name}: still held");
						}
					}
					for key in (0..=LAST).filter(|key| *key != lost && Some(*key) != newest) {
						create(key).finish().unwrap();
					}
					drop(writer);

					let bounded = |range| Subscription::default().with_ranges([keys(range)]).with_max(None);
					let mut reader = subscribe(&fixture.remote, bounded(first.clone())).await;
					let held =
						|range: &std::ops::Range<u64>| range.clone().filter(|key| *key != lost).collect::<Vec<_>>();
					let mut got = Vec::new();
					for _ in held(&first) {
						got.extend(next(&mut reader).await);
					}
					got.sort_unstable();
					assert_eq!(got, held(&first), "{name}: before widening");

					reader.update(bounded(wide.clone())).unwrap();
					while got.len() < held(&wide).len() {
						let Some(key) = next(&mut reader).await else { break };
						got.push(key);
					}
					// The read ends once the lost group is accounted for, rather than waiting on it. The
					// track's newest may yet be produced again, and draft-18 has no fill to say the
					// last group asked for is lost.
					let told = lost != LAST && (lost != wide.end - 1 || *version != "moq-transport-18");
					let ended = matches!(kio::clock::timeout(TIMEOUT, reader.recv_group()).await, Ok(Ok(None)));
					got.sort_unstable();
					if got != held(&wide) || (told && !ended) {
						failures.push(format!("{name}: {got:?} ended={ended}"));
					}
				}
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

over_a_link!(
	a_bounded_span_over_cached_groups_arrives_whole,
	a_covered_bounded_subscription_stays_open,
	a_live_subscriber_merged_with_one_ahead_still_gets_the_newest_group,
	a_live_viewer_asks_lite07_upstream_for_the_live_edge,
	a_range_moved_past_its_end_leaves_history_alone,
	a_relay_with_holes_answers_a_wide_past_range_plus_live,
	sparse_ranges_reach_the_publisher_on_lite07,
);
