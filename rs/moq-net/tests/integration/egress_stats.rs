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

#[kio::test]
async fn excluded_egress_counts_only_delivered_frames_outside_reports() {
	for &version in VERSIONS {
		let publisher = produce_origin(1);
		let downstream = produce_origin(2);
		let mut config = stats::Config::new().with_tracks(true);
		let running = config.track_excluded_egress(".stats".parse().unwrap(), stats::Tier::default());
		let total = config.track_excluded_egress(".stats".parse().unwrap(), stats::Tier::default());
		let registry = stats::Registry::new(config);
		let session = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("peer")));
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_stats = session.clone();
		let _pair = connect_mock(options).await;

		for (path, size) in [(".stats/node", FRAME), (".stats/other", 23), ("room", 17)] {
			let broadcast = publisher.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
			let track = broadcast
				.broadcast()
				.create_track("data", Info::default().with_timescale(Timescale::MILLI))
				.unwrap();
			broadcast.announce().unwrap();
			let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow(path, None).unwrap().available())
				.await
				.expect("broadcast timeout")
				.unwrap()
				.unwrap();
			let mut live = remote
				.track("data")
				.unwrap()
				.subscribe(Subscription::default())
				.await
				.unwrap();
			subscribed(&track).await;
			let mut open = track
				.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; size]))
				.unwrap();
			let mut group = live.recv_group().await.unwrap().unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), size);
			// Reading the frame wakes the writer waiting on the memory stream's offset.
			kio::clock::sim::yield_now().await;
			assert_eq!(total.bytes(), FRAME as u64, "{version}: {path}");
			if path == ".stats/node" {
				assert_eq!(running.bytes(), FRAME as u64);
				total.clone().stop();
				open.write_frame(Frame::new(Timestamp::from_micros(1000).unwrap(), vec![b'y'; 31]))
					.unwrap();
				assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 31);
				kio::clock::sim::yield_now().await;
				assert_eq!(running.bytes(), FRAME as u64 + 31, "{version}");
				assert_eq!(total.bytes(), FRAME as u64, "{version}: open group");
			}
			open.finish().unwrap();
			assert!(session.tracks().iter().all(|entry| entry.path.as_str() == "room"));
		}
		assert_eq!(running.bytes(), FRAME as u64 + 31 + 23, "{version}");
		let mut report = stats::Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(report.traffic.len(), 1, "{version}");
		assert_eq!(report.traffic[0].path.as_str(), "room");
		assert_eq!(report.sessions[0].presence.sent_bytes, 17);
		assert_eq!(sent(&registry), (17, 1), "{version}");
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

/// A subscriber whose origin has no media budget reads every group whole. The session
/// counts exactly the groups, frames and bytes it delivered. Even lite-06 keeps the
/// publisher's budgetless drops across eviction, so the gap before each live group
/// is already accounted for and needs no fill subscription.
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
		assert_eq!(requests(&registry).1, 1, "{version}");
	}
}

/// What `session` reports it sent on the track `name` of `room`, once some handle holds it:
/// subscriptions, bytes, frames, groups, and datagrams.
fn egress(session: &stats::Session, name: &str) -> Option<(u64, u64, u64, u64, u64)> {
	session.track(&moq_net::Path::from_static("room"), name).map(|entry| {
		let egress = entry.egress;
		(
			egress.subscriptions,
			egress.bytes,
			egress.frames,
			egress.groups,
			egress.datagrams,
		)
	})
}

/// A registry whose sessions keep their egress tracks apart.
fn tracked() -> stats::Registry {
	stats::Registry::new(stats::Config::new().with_tracks(true))
}

/// Two sessions served from one publisher, each subscribed to a different track of one
/// broadcast, each report only the track they carry and the payload sent on it, until the
/// peer unsubscribes, which drops the entry, so a later subscription counts from zero.
/// Without tracks kept apart, the sessions list nothing and the broadcast counts the same.
#[kio::test]
async fn each_session_reports_the_tracks_it_carries() {
	for &version in VERSIONS {
		let totals = carries(version, true).await;
		let untracked = carries(version, false).await;
		assert_eq!(untracked, totals, "{version}: totals without tracks kept apart");
	}
}

/// Run [`each_session_reports_the_tracks_it_carries`], keeping tracks apart if `kept`, and
/// return the broadcast's egress totals after the first send.
async fn carries(version: &str, kept: bool) -> (u64, u64) {
	let publisher = produce_origin(1);
	let registry = stats::Registry::new(stats::Config::new().with_tracks(kept));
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

	let mut remotes = Vec::new();
	for downstream in &downstreams {
		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		remotes.push(remote);
	}
	let subscribe = |remote: &moq_net::broadcast::Consumer, name: &str| {
		let pending = remote.track(name).unwrap().subscribe(Subscription::default());
		async move {
			kio::clock::timeout(TIMEOUT, pending)
				.await
				.expect("subscribe timeout")
				.expect("subscribe")
		}
	};
	let mut readers = Vec::new();
	for (remote, name) in remotes.iter().zip(["one", "two"]) {
		readers.push(subscribe(remote, name).await);
	}
	for track in &tracks {
		subscribed(track).await;
	}

	// Track "two" carries twice the payload of "one".
	let send = async |readers: &mut Vec<moq_net::track::Subscriber>, timestamp: Timestamp| {
		for ((track, reader), size) in tracks.iter().zip(readers.iter_mut()).zip([FRAME, 2 * FRAME]) {
			track
				.append_group(Frame::new(timestamp, vec![b'x'; size]))
				.unwrap()
				.finish()
				.unwrap();
			let mut group = kio::clock::timeout(TIMEOUT, reader.recv_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("a group");
			assert!(group.read_frame().await.unwrap().is_some(), "{version}");
		}
	};
	send(&mut readers, Timestamp::ZERO).await;

	kio::clock::sleep(Duration::from_secs(1)).await;
	let totals = sent(&registry);
	assert_eq!(totals, (3 * FRAME as u64, 2), "{version}");
	if !kept {
		for session in &sessions {
			assert_eq!(session.tracks(), Vec::new(), "{version}: tracks not kept apart");
			assert_eq!(egress(session, "one"), None, "{version}");
		}
		drop(readers);
		drop(pairs);
		return totals;
	}
	let expected = |size: usize| (1, size as u64, 1, 1, 0);
	for (session, (carried, other, size)) in sessions.iter().zip([("one", "two", FRAME), ("two", "one", 2 * FRAME)]) {
		assert_eq!(egress(session, carried), Some(expected(size)), "{version}: {carried}");
		assert_eq!(egress(session, other), None, "{version}: {other}");
		let entries = session.tracks();
		assert_eq!(entries.len(), 1, "{version}: {entries:?}");
		assert_eq!((entries[0].path.as_str(), &*entries[0].name), ("room", carried));
	}

	drop(readers);
	kio::clock::sleep(Duration::from_secs(1)).await;
	for session in &sessions {
		assert_eq!(session.tracks(), Vec::new(), "{version}: after unsubscribe");
	}

	// Resubscribing starts the track's counters again.
	let mut readers = Vec::new();
	for (remote, name) in remotes.iter().zip(["one", "two"]) {
		readers.push(subscribe(remote, name).await);
	}
	for track in &tracks {
		subscribed(track).await;
	}
	send(&mut readers, Timestamp::from_millis(1000).unwrap()).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	// A version may also replay the group from before, which counts toward the new entry.
	for (session, (name, size)) in sessions.iter().zip([("one", FRAME), ("two", 2 * FRAME)]) {
		let (subscriptions, bytes, frames, groups, _) = egress(session, name).expect("subscribed again");
		assert_eq!(subscriptions, 1, "{version}: {name} again");
		assert!((1..=2).contains(&groups), "{version}: {name} again: {groups} groups");
		assert_eq!(
			(frames, bytes),
			(groups, groups * size as u64),
			"{version}: {name} again"
		);
	}
	drop(readers);
	drop(pairs);
	totals
}

/// A peer fetching from an open group has its track listed with the payload sent, but no
/// subscription. Only lite-07 fetches an open group: moq-transport fetches finished groups
/// alone, which the session lets go of once delivered, and lite-06 can't fetch by key.
#[kio::test]
async fn a_fetch_lists_its_track_without_a_subscription() {
	let version = "moq-lite-07";
	let publisher = produce_origin(1);
	let downstream = produce_origin(2);
	let registry = tracked();
	let session = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.client_subscribe = Some(downstream.clone());
	options.server_publish = Some(publisher.consume().with_hidden(true));
	options.server_stats = session.clone();
	let _pair = connect_mock(options).await;

	let broadcast = publisher
		.route("room", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast
		.broadcast()
		.create_track("data", Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	broadcast.announce().unwrap();
	let _open = track
		.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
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

	kio::clock::sleep(Duration::from_secs(1)).await;
	let expected = (0, FRAME as u64, 1, 1, 0);
	assert_eq!(egress(&session, "data"), Some(expected), "{version}");
}

/// A peer's datagram track lists under its name with the datagrams sent on it, its reader
/// counted as a subscription, on every version that carries one.
#[kio::test]
async fn a_datagram_track_lists_with_its_datagrams() {
	const PAYLOAD: &[u8] = b"datagram";
	for &version in VERSIONS {
		let publisher = produce_origin(1);
		let downstream = produce_origin(2);
		let registry = tracked();
		let session = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_stats = session.clone();
		let _pair = connect_mock(options).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = moq_net::datagram::Info::default().with_timescale(Timescale::MILLI);
		let mut producer = broadcast.broadcast().create_datagrams("audio", info).unwrap();
		broadcast.announce().unwrap();

		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let mut consumer = remote.datagrams("audio").unwrap();
		consumer.set_priority(3);
		kio::clock::timeout(TIMEOUT, support::datagram_priority(&producer, Some(3)))
			.await
			.expect("the request never reached the publisher");
		kio::clock::timeout(TIMEOUT, consumer.info())
			.await
			.expect("info timeout")
			.expect("the publisher answered");

		producer
			.write(moq_net::datagram::Datagram::new(
				Timestamp::from_millis(1).unwrap(),
				PAYLOAD,
			))
			.unwrap();
		let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
			.await
			.expect("recv timeout")
			.unwrap()
			.expect("a datagram");
		assert_eq!(&datagram.payload[..], PAYLOAD, "{version}");

		kio::clock::sleep(Duration::from_secs(1)).await;
		let expected = (1, PAYLOAD.len() as u64, 0, 0, 1);
		assert_eq!(egress(&session, "audio"), Some(expected), "{version}");
		assert_eq!(session.tracks().len(), 1, "{version}");

		drop(consumer);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(egress(&session, "audio"), None, "{version}: after the reader left");
	}
}

/// Lite-05/06: a TRACK lookup of a datagram-only name holds the datagram track to answer it,
/// adding demand but listing nothing while the peer holds its TRACK stream. The track lists
/// with one subscription only once the SUBSCRIBE beside it arrives.
#[kio::test]
async fn a_legacy_datagram_lookup_lists_only_once_subscribed() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		let publisher = produce_origin(1);
		let downstream = produce_origin(2);
		let registry = tracked();
		let session = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_subscribe = Some(downstream.clone());
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.server_stats = session.clone();
		let _pair = connect_mock(options).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let info = moq_net::datagram::Info::default().with_timescale(Timescale::MILLI);
		let producer = broadcast.broadcast().create_datagrams("audio", info).unwrap();
		broadcast.announce().unwrap();

		let remote = kio::clock::timeout(TIMEOUT, downstream.consume().follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let lookup = remote.track("audio").unwrap();
		kio::clock::timeout(TIMEOUT, lookup.info())
			.await
			.expect("info timeout")
			.expect("TRACK_INFO answered by the datagram track");
		assert!(
			producer.priority().is_some(),
			"{version}: the TRACK stream holds the track"
		);
		assert_eq!(session.tracks(), Vec::new(), "{version}: a lookup lists nothing");

		let _subscriber = kio::clock::timeout(
			TIMEOUT,
			lookup.subscribe(Subscription::from(moq_net::track::Range::default().with_priority(3))),
		)
		.await
		.expect("subscribe timeout")
		.expect("subscribed");
		kio::clock::timeout(TIMEOUT, support::datagram_priority(&producer, Some(3)))
			.await
			.expect("the SUBSCRIBE never reached the publisher");
		assert_eq!(
			egress(&session, "audio").map(|egress| egress.0),
			Some(1),
			"{version}: the SUBSCRIBE is the only subscription"
		);
		drop(lookup);
	}
}

/// Only payload subscriptions list a track: a held lookup, as answering a peer's question
/// about the track holds, and a metadata subscription list nothing.
#[kio::test]
async fn lookups_and_metadata_subscriptions_list_nothing() {
	let publisher = produce_origin(1);
	let registry = tracked();
	let session = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
	let route = publisher
		.route("room", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = route
		.broadcast()
		.create_track("data", Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	route.announce().unwrap();
	let broadcast = kio::clock::timeout(
		TIMEOUT,
		publisher.consume().with_stats(session.clone()).request("room", None),
	)
	.await
	.expect("resolve timeout")
	.expect("broadcast resolves");

	let lookup = broadcast.track("data").unwrap();
	let info = kio::clock::timeout(TIMEOUT, lookup.info())
		.await
		.expect("info timeout")
		.unwrap();
	assert_eq!(info.timescale, Some(Timescale::MILLI));
	let mut meta = kio::clock::timeout(TIMEOUT, broadcast.meta("data").unwrap().subscribe(None))
		.await
		.expect("subscribe timeout")
		.unwrap();
	track
		.append_group(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
		.unwrap()
		.finish()
		.unwrap();
	kio::clock::timeout(TIMEOUT, meta.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("a group");
	assert_eq!(session.tracks(), Vec::new());

	let _subscriber = kio::clock::timeout(TIMEOUT, lookup.subscribe(Subscription::default()))
		.await
		.expect("subscribe timeout")
		.unwrap();
	assert_eq!(egress(&session, "data").map(|egress| egress.0), Some(1));
}

/// Checking a dialed session's grant reads what it publishes, which is not a second
/// announcement. The origins are plain ones: a cluster link never checks.
#[kio::test]
async fn a_dialing_publisher_counts_each_announcement_once() {
	for &version in VERSIONS {
		let publisher = produce_origin(1).with_link(moq_net::origin::Link::Local);
		let downstream = produce_origin(2).with_link(moq_net::origin::Link::Local);
		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(downstream.clone());
		options.client_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let _pair = connect_mock(options).await;
		let _discovery = downstream.consume().routes();

		let announces = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == stats::Role::Publisher)
				.fold((0, 0), |(started, ended), (_, _, traffic)| {
					(started + traffic.announces_started, ended + traffic.announces_ended)
				})
		};

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::default())
			.unwrap();
		broadcast.announce().unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(announces(), (1, 0), "{version}");

		drop(broadcast);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(announces(), (1, 1), "{version}");
	}
}
