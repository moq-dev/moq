#![cfg(feature = "async")]

//! A lite-07 publisher that resets one group's stream each time it serves it. The viewer
//! recovers the group once, then gives it up, rather than asking again every round trip. A
//! reset that beats the TRACK_INFO its subscription waits for is no different.

use crate::support;

use std::{num::NonZeroU64, time::Duration};

use moq_net::{
	Timescale, Timestamp, Version, broadcast,
	frame::Frame,
	origin,
	track::{self, Info, Item, Range, Subscription},
};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// The first byte of a lite-07 Subscribe Stream.
const SUBSCRIBE: u8 = 2;

/// One way, so a recovery each round trip would ask a hundred times a second.
const LATENCY: Duration = Duration::from_millis(5);

/// The group the publisher keeps resetting.
const CUT: u64 = 1000;

/// More resets than any bounded viewer reaches.
const ALWAYS: usize = 1_000_000;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	origin
}

/// A route publishing `tracks`, each keeping its history.
fn publish(origin: &origin::Producer, path: &str, tracks: &[&str]) -> (origin::Route, Vec<track::Producer>) {
	let route = origin.route(path, origin::RouteOptions::hidden()).unwrap();
	let info = || Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let tracks = tracks
		.iter()
		.map(|name| route.broadcast().create_track(*name, info()).unwrap())
		.collect();
	route.announce().unwrap();
	(route, tracks)
}

/// Write one finished group at `ms`, which is also its start key.
fn write(track: &track::Producer, ms: u64) {
	let frame = Frame::new(Timestamp::from_millis(ms).unwrap(), b"x".as_slice());
	track.append_group(frame).unwrap().finish().unwrap();
}

async fn connect(publisher: &origin::Producer, viewer: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(viewer.clone());
	options.latency = LATENCY;
	connect_mock(options).await
}

async fn follow(viewer: &origin::Producer, path: &str) -> broadcast::Consumer {
	let mut follow = viewer.consume().follow(path, None).unwrap();
	follow.available().await.unwrap().unwrap()
}

async fn ordered(broadcast: &broadcast::Consumer, track: &str) -> track::Ordered {
	let all = Subscription::default().with_ranges([Range::ALL]);
	broadcast.track(track).unwrap().subscribe(all).await.unwrap().ordered()
}

/// The next group's start, or the range a gap covers, within a few round trips.
async fn next(reader: &mut track::Ordered) -> Result<u64, std::ops::Range<u64>> {
	let item = kio::clock::timeout(LATENCY * 20, reader.next_item());
	match item.await.expect("the reader is not left waiting").unwrap().unwrap() {
		Item::Group(mut group) => {
			assert!(group.read_frame().await.unwrap().is_some());
			Ok(group.start)
		}
		Item::Gap { range, .. } => Err(range),
		_ => panic!("neither a group nor a gap"),
	}
}

fn subscribes(pair: &MockPair) -> usize {
	let kinds = pair.client_transport.bidi_types();
	kinds.into_iter().filter(|kind| *kind == SUBSCRIBE).count()
}

/// A live reader and one reaching back later each recover the group once, then read on past a
/// gap. The session's other track and broadcast deliver throughout.
#[kio::test]
async fn a_group_reset_every_time_is_recovered_once_per_reader() {
	let (publisher, viewer) = (origin(1), origin(2));
	let (_cam, cam) = publish(&publisher, "cam", &["video", "audio"]);
	let (_other, other) = publish(&publisher, "other", &["video"]);
	let pair = connect(&publisher, &viewer).await;
	pair.server_transport.cut_group(CUT, ALWAYS);
	let (video, others) = (&cam[0], [&cam[1], &other[0]]);

	let (cam, other) = (follow(&viewer, "cam").await, follow(&viewer, "other").await);
	let mut live = ordered(&cam, "video").await;
	let mut beside = [ordered(&cam, "audio").await, ordered(&other, "video").await];
	write(video, 0);
	assert_eq!(next(&mut live).await, Ok(0));

	let before = subscribes(&pair);
	write(video, CUT);
	assert_eq!(next(&mut live).await, Err(CUT..CUT + 1));
	// Hundreds of round trips, in which nothing else would end a repeated recovery.
	// The transport cuts by key on any track, so the others' keys never reach the one cut.
	for ms in 0..30 {
		for (track, reader) in others.iter().zip(&mut beside) {
			write(track, ms);
			assert_eq!(next(reader).await, Ok(ms));
		}
		kio::clock::sleep(Duration::from_millis(100)).await;
	}
	assert_eq!(
		ALWAYS - pair.server_transport.cuts_left(CUT),
		2,
		"the live copy and one recovery"
	);
	assert_eq!(subscribes(&pair) - before, 1, "one recovery");

	write(video, 2000);
	assert_eq!(next(&mut live).await, Ok(2000));

	// One reader giving the group up records nothing for the next, which asks for itself.
	let left = pair.server_transport.cuts_left(CUT);
	let mut late = ordered(&cam, "video").await;
	assert_eq!(next(&mut late).await, Ok(0));
	assert_eq!(next(&mut late).await, Err(CUT..CUT + 1));
	assert_eq!(next(&mut late).await, Ok(2000));
	kio::clock::sleep(Duration::from_secs(3)).await;
	let asked = left - pair.server_transport.cuts_left(CUT);
	assert!((1..=2).contains(&asked), "the late reader asked {asked} times");
}

/// A group reset once arrives by its recovery, and one given up arrives for a later reader
/// once the publisher serves it.
#[kio::test]
async fn a_group_its_publisher_serves_again_still_arrives() {
	for cuts in [1, 2] {
		let (publisher, viewer) = (origin(1), origin(2));
		let (_cam, tracks) = publish(&publisher, "cam", &["video"]);
		let pair = connect(&publisher, &viewer).await;
		pair.server_transport.cut_group(CUT, cuts);

		let cam = follow(&viewer, "cam").await;
		let mut live = ordered(&cam, "video").await;
		write(&tracks[0], 0);
		assert_eq!(next(&mut live).await, Ok(0));
		write(&tracks[0], CUT);
		let recovered = if cuts == 1 { Ok(CUT) } else { Err(CUT..CUT + 1) };
		assert_eq!(next(&mut live).await, recovered, "{cuts} resets");

		let mut late = ordered(&cam, "video").await;
		assert_eq!(next(&mut late).await, Ok(0));
		assert_eq!(next(&mut late).await, Ok(CUT), "{cuts} resets");
	}
}

/// Several groups reset every time cost at most a recovery each, and one between them when no
/// group served lies between, though a fill holds one group at a time and the reader, busy with
/// another group, fronts one fill at most.
#[kio::test]
async fn several_groups_reset_every_time_cost_at_most_a_recovery_each() {
	const RUN: u64 = 8;
	for apart in [false, true] {
		for busy in [false, true] {
			let (publisher, viewer) = (origin(1), origin(2));
			let (_cam, tracks) = publish(&publisher, "cam", &["video"]);
			let pair = connect(&publisher, &viewer).await;
			let cam = follow(&viewer, "cam").await;
			// Holds the copy, so the history below is what a later reader asks for.
			let _live = cam
				.track("video")
				.unwrap()
				.subscribe(Subscription::default())
				.await
				.unwrap();
			write(&tracks[0], 0);
			kio::clock::sleep(LATENCY * 4).await;

			// Each cut group follows another, or a group the publisher serves.
			let cut: Vec<u64> = (1..=RUN).map(|n| n * CUT).collect();
			for &key in &cut {
				pair.server_transport.cut_group(key, ALWAYS);
				write(&tracks[0], key);
				if apart {
					write(&tracks[0], key + CUT / 2);
				}
				kio::clock::sleep(LATENCY * 4).await;
			}
			let resets = || {
				cut.iter()
					.map(|&key| ALWAYS - pair.server_transport.cuts_left(key))
					.sum::<usize>()
			};
			write(&tracks[0], (RUN + 1) * CUT);
			kio::clock::sleep(LATENCY * 4).await;

			let (before, asked) = (resets(), subscribes(&pair));
			let all = Subscription::default().with_ranges([Range::ALL]);
			let mut late = cam.track("video").unwrap().subscribe(all).await.unwrap();
			let mut got = 0;
			while let Ok(Ok(Some(_group))) = kio::clock::timeout(LATENCY * 60, late.recv_group()).await {
				got += 1;
				if busy {
					kio::clock::sleep(Duration::from_secs(1)).await;
				}
			}
			let case = format!("apart {apart}, busy {busy}");
			assert_eq!(
				got,
				if apart { 2 + RUN } else { 2 },
				"{case}: what the publisher serves arrives"
			);
			assert_eq!(resets() - before, cut.len(), "{case}: resets");
			// Nothing served lies between adjacent ones, so one SUBSCRIBE recovers them all.
			let recoveries = if apart { cut.len() } else { 1 };
			assert_eq!(subscribes(&pair) - asked, recoveries, "{case}: recoveries");
		}
	}
}

/// How many groups a publisher resets faster than its TRACK_INFO arrives, past any bound on what
/// a viewer remembers of them.
const FLOOD: u64 = 5000;

/// A publisher holding groups 0, [`CUT`] and 2000, whose first stream for [`CUT`] is reset before
/// the viewer reads its TRACK_INFO.
async fn cut_before_info() -> (origin::Route, Vec<track::Producer>, MockPair, broadcast::Consumer) {
	let (publisher, viewer) = (origin(1), origin(2));
	let (route, tracks) = publish(&publisher, "cam", &["video"]);
	for ms in [0, CUT, 2000] {
		write(&tracks[0], ms);
	}
	let pair = connect(&publisher, &viewer).await;
	pair.server_transport.cut_group(CUT, 1);
	let cam = follow(&viewer, "cam").await;
	(route, tracks, pair, cam)
}

/// When TRACK_INFO arrives.
#[derive(Clone, Copy, Debug)]
enum TrackInfo {
	/// Before any group.
	First,
	/// Long after every group and reset.
	Last,
}

/// Deliver one of the TRACK and SUBSCRIBE streams sent together long after the other.
fn arrive(pair: &MockPair, info: TrackInfo) {
	let client = pair.client_transport.clone();
	client.hold_bidis();
	kio::clock::sim::spawn(async move {
		kio::clock::sleep(Duration::from_millis(1)).await;
		match info {
			TrackInfo::First => client.release_oldest_bidi(),
			TrackInfo::Last => client.release_newest_bidi(),
		}
		kio::clock::sleep(LATENCY * 4).await;
		client.release_bidis();
	});
}

#[kio::test]
async fn an_ordered_reader_recovers_a_group_reset_before_track_info() {
	for info in [TrackInfo::First, TrackInfo::Last] {
		let (_route, _tracks, pair, cam) = cut_before_info().await;
		arrive(&pair, info);
		let mut reader = ordered(&cam, "video").await;
		for ms in [0, CUT, 2000] {
			assert_eq!(next(&mut reader).await, Ok(ms), "{info:?}");
		}
		assert_eq!(pair.server_transport.cuts_left(CUT), 0);
	}
}

#[kio::test]
async fn an_unordered_reader_recovers_a_group_reset_before_track_info() {
	for info in [TrackInfo::First, TrackInfo::Last] {
		let (_route, _tracks, pair, cam) = cut_before_info().await;
		arrive(&pair, info);
		let all = Subscription::default().with_ranges([Range::ALL]);
		let mut reader = cam.track("video").unwrap().subscribe(all).await.unwrap();
		let mut got = Vec::new();
		for _ in 0..3 {
			let group = kio::clock::timeout(LATENCY * 20, reader.recv_group()).await;
			got.push(group.expect("no group goes missing").unwrap().unwrap().start);
		}
		got.sort_unstable();
		assert_eq!(got, [0, CUT, 2000], "{info:?}");
		assert_eq!(pair.server_transport.cuts_left(CUT), 0);
	}
}

/// A fetch whose one group is reset before TRACK_INFO is answered as one reset after it is.
#[kio::test]
async fn a_fetch_reset_before_track_info_is_answered() {
	let mut errors = Vec::new();
	for info in [TrackInfo::First, TrackInfo::Last] {
		let (_route, _tracks, pair, cam) = cut_before_info().await;
		arrive(&pair, info);
		let track = cam.track("video").unwrap();
		let fetch = async {
			let mut group = track.fetch_group(CUT, None).await?;
			while group.read_frame().await?.is_some() {}
			Ok::<_, moq_net::Error>(())
		};
		let res = kio::clock::timeout(LATENCY * 20, fetch).await.expect("answered");
		errors.push(res.expect_err("the only copy was reset").to_string());
		assert_eq!(pair.server_transport.cuts_left(CUT), 0);
	}
	assert_eq!(errors[0], errors[1]);
}

/// Resets return stream credit, so only the viewer bounds how many it remembers. One past the
/// bound fails the track for its reader, and the session carries on.
#[kio::test]
async fn a_flood_of_resets_before_track_info_fails_the_track() {
	let (publisher, viewer) = (origin(1), origin(2));
	let (_cam, tracks) = publish(&publisher, "cam", &["video", "audio"]);
	write(&tracks[1], 0);
	let pair = connect(&publisher, &viewer).await;
	for ms in 1..=FLOOD {
		pair.server_transport.cut_group(ms, 1);
		write(&tracks[0], ms);
	}
	let cam = follow(&viewer, "cam").await;
	arrive(&pair, TrackInfo::Last);
	let all = Subscription::default().with_ranges([Range::ALL]);
	let read = async {
		let mut reader = cam.track("video").unwrap().subscribe(all).await?;
		while reader.recv_group().await?.is_some() {}
		Ok(())
	};
	let res = kio::clock::timeout(Duration::from_secs(5), read)
		.await
		.expect("answered");
	assert!(matches!(res, Err(moq_net::Error::TooManyRequests)), "{res:?}");
	assert_eq!(next(&mut ordered(&cam, "audio").await).await, Ok(0));
}
