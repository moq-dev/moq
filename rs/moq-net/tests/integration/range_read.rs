#![cfg(feature = "async")]

//! A one-range read is how a past group is fetched: it gets each group of its range, then
//! ends, on every wire, from the publisher directly or through a relay. A range reaching
//! past the live edge ends once the groups up to its end arrive. Lite01/02 carry no range, so
//! there a read ends all the same, with only the groups from the newest at its join.

use crate::WithMax as _;
use crate::support;
use crate::support::EveryRange;
use moq_net::frame::Frame;
use support::AppendNext;

use std::time::Duration;

use moq_net::track::{Order, Subscription};
use moq_net::{Timestamp, Version};
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn write_group(track: &mut moq_net::track::Producer, key: u64) {
	let mut group = track.append_next(payload(key, 0)).unwrap();
	assert_eq!(group.start, key);
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), payload(key, 1)))
		.unwrap();
	group.finish().unwrap();
}

fn payload(key: u64, frame: u64) -> Vec<u8> {
	format!("{key}-{frame}").into_bytes()
}

/// Each group a one-range read of `range` gets, read whole, until it ends.
async fn read(sub: &mut moq_net::track::Subscriber) -> Vec<u64> {
	let mut read = Vec::new();
	while let Some(mut group) = kio::clock::timeout(TIMEOUT, sub.recv_group())
		.await
		.expect("the read neither ended nor got a group")
		.expect("recv group")
	{
		let mut frames = Vec::new();
		while let Some(frame) = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("read timed out")
			.expect("read frame")
		{
			frames.push(frame.payload.to_vec());
		}
		assert_eq!(frames, [payload(group.start, 0), payload(group.start, 1)]);
		read.push(group.start);
	}
	read
}

/// A live track with groups 0 to 2 written, read on `version` through a relay hop when
/// `relay` is set, as the reader's broadcast and the publisher's track.
async fn fixture(
	version: Version,
	relay: bool,
) -> (moq_net::broadcast::Consumer, moq_net::track::Producer, impl Sized) {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut track = broadcast
		.broadcast()
		.create_track(
			"video",
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	broadcast.announce().unwrap();
	for key in 0..3 {
		write_group(&mut track, key);
	}

	let middle = produce_origin(2);
	let client = produce_origin(3);
	let mut sessions = Vec::new();
	if relay {
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(middle.clone());
		sessions.push(connect_mock(options).await);
	}
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(match relay {
		true => middle.consume(),
		false => publisher.consume(),
	});
	options.client_subscribe = Some(client.clone());
	sessions.push(connect_mock(options).await);

	let remote = kio::clock::timeout(TIMEOUT, client.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	(remote, track, (sessions, broadcast, publisher, middle, client))
}

fn one_range(groups: std::ops::Range<u64>) -> Subscription {
	Subscription::default()
		.with_ranges([support::keys(groups)])
		.with_max(None)
		.ordered(Order::Ascending)
}

/// Which of `groups` a read of [`fixture`]'s track gets on `version`.
fn served(version: Version, groups: &[u64]) -> Vec<u64> {
	(groups.iter().copied())
		.filter(|group| support::carries_ranges(version) || *group >= 2)
		.collect()
}

async fn history(version: Version, relay: bool, finished: bool) {
	let (remote, track, _held) = fixture(version, relay).await;
	let _finished = finished.then(|| track.clone().finish().unwrap());
	let mut sub = remote.track("video").unwrap().subscribe(one_range(1..2)).await.unwrap();
	let want = served(version, &[1]);
	assert_eq!(
		read(&mut sub).await,
		want,
		"{version} relay={relay} finished={finished}"
	);
}

/// A range wholly below the live edge reads its group and ends, live or finished.
#[kio::test]
async fn a_range_of_history_reads_its_groups_and_ends() {
	let mut failures = Vec::new();
	for version in support::every_version() {
		for relay in [false, true] {
			for finished in [false, true] {
				if kio::clock::sim::spawn(history(version, relay, finished)).await.is_err() {
					failures.push((version, relay, finished));
				}
			}
		}
	}
	assert!(failures.is_empty(), "failed: {failures:?}");
}

async fn straddling(version: Version, relay: bool) {
	let (remote, mut track, _held) = fixture(version, relay).await;
	let mut sub = remote.track("video").unwrap().subscribe(one_range(1..5)).await.unwrap();
	let reading = kio::clock::sim::spawn(async move { read(&mut sub).await });
	kio::clock::sleep(Duration::from_millis(50)).await;
	for key in 3..6 {
		write_group(&mut track, key);
	}
	// Arrival order: an older wire sends a backlog in no particular order.
	let mut read = reading.await.unwrap();
	read.sort_unstable();
	assert_eq!(read, served(version, &[1, 2, 3, 4]), "{version} relay={relay}");
}

/// A range from below the live edge to past it reads the history and the live groups up
/// to its end, then ends. Draft-18 has no bounded SUBSCRIBE, so it joins live and the
/// reader stops at its own end.
#[kio::test]
async fn a_range_across_the_live_edge_reads_up_to_its_end() {
	let mut failures = Vec::new();
	for version in support::every_version() {
		for relay in [false, true] {
			if kio::clock::sim::spawn(straddling(version, relay)).await.is_err() {
				failures.push((version, relay));
			}
		}
	}
	assert!(failures.is_empty(), "failed: {failures:?}");
}

async fn back_to_back(version: Version, relay: bool, groups: &[u64], hold: bool) {
	let (remote, _track, _held) = fixture(version, relay).await;
	let track = remote.track("video").unwrap();
	let mut readers = Vec::new();
	for &group in groups {
		let mut sub = track.subscribe(one_range(group..group + 1)).await.unwrap();
		assert_eq!(
			read(&mut sub).await,
			served(version, &[group]),
			"{version} relay={relay} groups={groups:?} hold={hold}"
		);
		if hold {
			readers.push(sub);
		}
	}
}

/// One-range reads of one track through one session complete back to back, ascending or
/// descending, whether each earlier reader is still held or gone. On lite-07 the second
/// read widens the open subscription with an update, which the publisher reads, since a
/// covered subscription stays open.
#[kio::test]
async fn one_range_reads_back_to_back_each_complete() {
	let mut failures = Vec::new();
	for version in support::every_version() {
		for relay in [false, true] {
			for groups in [&[1, 2][..], &[2, 1, 0][..]] {
				for hold in [false, true] {
					if kio::clock::sim::spawn(back_to_back(version, relay, groups, hold))
						.await
						.is_err()
					{
						failures.push((version, relay, groups, hold));
					}
				}
			}
		}
	}
	assert!(failures.is_empty(), "failed: {failures:?}");
}

async fn moved_off(version: Version, relay: bool) {
	let (remote, mut track, _held) = fixture(version, relay).await;
	let mut open = track
		.append_group(Frame::new(Timestamp::from_millis(3).unwrap(), payload(3, 0)))
		.unwrap();
	let mut sub = remote
		.track("video")
		.unwrap()
		.subscribe(one_range(3..10))
		.await
		.unwrap();
	let mut held = kio::clock::timeout(TIMEOUT, sub.recv_group())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(held.start, 3);
	let first = kio::clock::timeout(TIMEOUT, held.read_frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(first.payload.to_vec(), payload(3, 0));
	for key in 4..6 {
		write_group(&mut track, key);
	}
	sub.update(one_range(5..6)).unwrap();
	kio::clock::sleep(Duration::from_millis(50)).await;
	open.write_frame(Frame::new(Timestamp::from_millis(3).unwrap(), payload(3, 1)))
		.unwrap();
	open.finish().unwrap();
	let mut rest = Vec::new();
	while let Some(frame) = kio::clock::timeout(TIMEOUT, held.read_frame())
		.await
		.expect("read timed out")
		.unwrap_or_else(|err| panic!("{version} relay={relay}: {err}"))
	{
		rest.push(frame.payload.to_vec());
	}
	assert_eq!(rest, [payload(3, 1)], "{version} relay={relay}");
}

/// A group a history read holds stays owed in full once its ranges move off it.
#[kio::test]
async fn a_held_history_group_outlives_its_ranges_moving_off_it() {
	let mut failures = Vec::new();
	for version in support::every_version() {
		for relay in [false, true] {
			if kio::clock::sim::spawn(moved_off(version, relay)).await.is_err() {
				failures.push((version, relay));
			}
		}
	}
	assert!(failures.is_empty(), "failed: {failures:?}");
}
