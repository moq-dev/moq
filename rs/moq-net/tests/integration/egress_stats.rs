#![cfg(feature = "async")]

//! A session counts egress payload as the transport delivers it, so a frame counts once its
//! subscriber has it, even while its group stays open with nothing more to send.

use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::track::{Info, Subscription};
use moq_net::{Timescale, Timestamp, Version, stats};
use support::harness::{MockConnectOptions, connect_mock, subscribed};

const TIMEOUT: Duration = Duration::from_secs(10);

const VERSIONS: &[&str] = &[
	"moq-lite-06",
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-22",
	"moq-transport-23",
];

const FRAME: usize = 1000;

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer.with_link(moq_net::origin::Link::Peer)
}

/// The payload bytes and frames `registry`'s sessions sent as publisher.
fn sent(registry: &stats::Registry) -> (u64, u64) {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| *role == stats::Role::Publisher)
		.fold((0, 0), |(bytes, frames), (_, _, traffic)| {
			(bytes + traffic.bytes, frames + traffic.frames)
		})
}

#[kio::test]
async fn an_open_group_s_last_frame_counts_once_delivered() {
	for &version in VERSIONS {
		let publisher = produce_origin(1);
		let downstream = produce_origin(2);
		// The server publishes, so its session meters what goes downstream.
		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_publish = Some(downstream.consume().with_hidden(true));
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_subscribe = Some(publisher.clone());
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let _pair = connect_mock(options).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("data", Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		broadcast.announce().unwrap();

		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let mut live = kio::clock::timeout(
			TIMEOUT,
			remote.track("data").unwrap().subscribe(Subscription::default()),
		)
		.await
		.expect("subscribe timeout")
		.expect("subscribe");
		subscribed(&track).await;

		// One frame, in a group left open.
		let _open = track
			.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
			.unwrap();
		let mut group = kio::clock::timeout(TIMEOUT, live.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("group 0");
		assert!(group.read_frame().await.unwrap().is_some(), "{version}");

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(sent(&registry), (FRAME as u64, 1), "{version}");
	}
}

/// The track counters `registry`'s sessions keep as publisher: fetches, subscriptions opened,
/// and viewers opened.
fn requests(registry: &stats::Registry) -> (u64, u64, u64) {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| *role == stats::Role::Publisher)
		.fold((0, 0, 0), |(fetches, subscriptions, viewers), (_, _, traffic)| {
			(
				fetches + traffic.fetches,
				subscriptions + traffic.subscriptions_started,
				viewers + traffic.broadcasts_started,
			)
		})
}

/// A peer's fetch of a group counts as one fetch on every version, never as a subscription or
/// a viewer, though lite-07 carries it as a subscription naming the group.
#[kio::test]
async fn a_fetch_counts_as_a_fetch_not_a_viewer() {
	// Lite-06 can't fetch by key.
	for &version in VERSIONS.iter().filter(|version| **version != "moq-lite-06") {
		let publisher = produce_origin(1);
		let downstream = produce_origin(2);
		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let _pair = connect_mock(options).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("data", Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		broadcast.announce().unwrap();
		track
			.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
			.unwrap()
			.finish()
			.unwrap();

		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let fetching = remote.track("data").unwrap().fetch_group(0, None);
		let mut group = kio::clock::timeout(TIMEOUT, fetching)
			.await
			.expect("fetch timeout")
			.unwrap_or_else(|err| panic!("{version}: group 0: {err}"));
		assert!(group.read_frame().await.unwrap().is_some(), "{version}");
		drop(group);

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(requests(&registry), (1, 0, 0), "{version}");
	}
}

/// The groups, frames and payload bytes `registry`'s sessions sent as publisher.
fn sent_content(registry: &stats::Registry) -> (u64, u64, u64) {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| *role == stats::Role::Publisher)
		.fold((0, 0, 0), |(groups, frames, bytes), (_, _, traffic)| {
			(groups + traffic.groups, frames + traffic.frames, bytes + traffic.bytes)
		})
}

/// A subscriber whose origin caches nothing reads every group whole, and the publisher's
/// session counts exactly the groups, frames and bytes it delivered. Without a cache, a
/// lite-06 subscriber also asks for a group already on its way through a fill subscription,
/// which ends before the publisher sends it anything: that group counts once, not per
/// subscription it was handed to.
///
/// That fill is the gap below the first live group, so lite-06 opens two subscriptions and
/// every other version one. Only the first gap is asked: the publisher's drop naming it lands
/// on a track whose zero-capacity pool sheds it before the reader judges it, so the gap
/// reads as unaccounted for. The drop naming each later gap is still held when
/// `Misses::judge` takes it as the reader's verdict (`adopt_drops`), so no fill is asked.
#[kio::test]
async fn egress_counts_each_delivered_group_once_without_a_downstream_cache() {
	const GROUPS: u64 = 4;
	const FRAMES: u64 = 3;
	for &version in VERSIONS {
		let publisher = produce_origin(1);
		let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
		config.proxy = true;
		config.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(0));
		let (downstream, driver) = moq_net::origin::Producer::new(config);
		support::harness::spawn(driver);
		let downstream = downstream.with_link(moq_net::origin::Link::Peer);

		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let _pair = connect_mock(options).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"data",
				Info::default()
					.with_timescale(Timescale::MICRO)
					.with_max_age(Duration::from_secs(30)),
			)
			.unwrap();
		broadcast.announce().unwrap();

		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let all = moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending);
		let mut reader = kio::clock::timeout(
			TIMEOUT,
			remote
				.track("data")
				.unwrap()
				.subscribe(Subscription::default().with_ranges([all])),
		)
		.await
		.expect("subscribe timeout")
		.expect("subscribe")
		.ordered();
		subscribed(&track).await;

		// Each frame is written once the subscriber took the one before it, after a
		// one-frame group the subscriber read whole.
		let mut read = (0, 0, 0);
		for g in 0..=GROUPS {
			let ts = |f: u64| Timestamp::from_micros(g * 2_000_000 + f * 33_333).unwrap();
			let frames = if g == 0 { 1 } else { FRAMES };
			let mut group = track.append_group(Frame::new(ts(0), vec![b'x'; FRAME])).unwrap();
			let mut consumer = kio::clock::timeout(TIMEOUT, reader.next_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("a group");
			for f in 0..frames {
				if f > 0 {
					group.write_frame(Frame::new(ts(f), vec![b'x'; FRAME])).unwrap();
				}
				let frame = kio::clock::timeout(TIMEOUT, consumer.read_frame())
					.await
					.expect("frame timeout")
					.unwrap()
					.expect("a frame");
				read.1 += 1;
				read.2 += frame.payload.len() as u64;
			}
			group.finish().unwrap();
			assert!(consumer.read_frame().await.unwrap().is_none(), "{version}");
			read.0 += 1;
		}
		assert_eq!(
			read,
			(GROUPS + 1, GROUPS * FRAMES + 1, (GROUPS * FRAMES + 1) * FRAME as u64)
		);

		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(sent_content(&registry), read, "{version}");
		let subscriptions = match version {
			"moq-lite-06" => 2,
			_ => 1,
		};
		assert_eq!(requests(&registry).1, subscriptions, "{version}");
	}
}

/// Two sessions served from one publisher, each subscribed to a different track of one
/// broadcast, each report only the track they carry and the payload sent on it.
#[kio::test]
async fn each_session_reports_the_tracks_it_carries() {
	let room = moq_net::Path::from_static("room");
	for &version in VERSIONS {
		let publisher = produce_origin(1);
		let registry = stats::Registry::new(Default::default());
		let mut pairs = Vec::new();
		let mut sessions = Vec::new();
		let mut downstreams = Vec::new();
		for (hop, label) in [(2, "a"), (3, "b")] {
			let downstream = produce_origin(hop);
			let session = registry
				.tier(stats::Tier::default())
				.session(stats::SessionInfo::new(moq_net::Path::from_static(label)));
			let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
			options.client_subscribe = Some(downstream.clone());
			options.server_publish = Some(publisher.consume().with_hidden(true));
			options.server_stats = session.clone();
			pairs.push(connect_mock(options).await);
			sessions.push(session);
			downstreams.push(downstream);
		}

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = Info::default().with_timescale(Timescale::MILLI);
		let tracks = [
			broadcast.broadcast().create_track("one", info.clone()).unwrap(),
			broadcast.broadcast().create_track("two", info).unwrap(),
		];
		broadcast.announce().unwrap();

		let mut readers = Vec::new();
		for (downstream, name) in downstreams.iter().zip(["one", "two"]) {
			let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
				.await
				.expect("resolve timeout")
				.expect("broadcast resolves")
				.unwrap();
			let reader = kio::clock::timeout(TIMEOUT, remote.track(name).unwrap().subscribe(Subscription::default()))
				.await
				.expect("subscribe timeout")
				.expect("subscribe");
			readers.push(reader);
		}
		for track in &tracks {
			subscribed(track).await;
		}

		// Track "two" carries twice the payload of "one".
		for ((track, reader), size) in tracks.iter().zip(&mut readers).zip([FRAME, 2 * FRAME]) {
			track
				.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; size]))
				.unwrap()
				.finish()
				.unwrap();
			let mut group = kio::clock::timeout(TIMEOUT, reader.recv_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("group 0");
			assert!(group.read_frame().await.unwrap().is_some(), "{version}");
		}

		kio::clock::sleep(Duration::from_secs(1)).await;
		for (session, (carried, other, size)) in sessions.iter().zip([("one", "two", FRAME), ("two", "one", 2 * FRAME)])
		{
			assert!(session.carries(&room, carried), "{version}: {carried}");
			assert!(!session.carries(&room, other), "{version}: {other}");
			let entries = session.tracks();
			assert_eq!(entries.len(), 1, "{version}: {entries:?}");
			let entry = &entries[0];
			assert_eq!((entry.path.as_str(), &*entry.name), ("room", carried), "{version}");
			assert_eq!(
				(entry.sent.groups, entry.sent.frames, entry.sent.bytes),
				(1, 1, size as u64),
				"{version}: {carried}"
			);
		}

		drop(readers);
		kio::clock::sleep(Duration::from_secs(1)).await;
		for (session, name) in sessions.iter().zip(["one", "two"]) {
			assert!(!session.carries(&room, name), "{version}: {name} after unsubscribe");
		}
		drop(pairs);
	}
}
