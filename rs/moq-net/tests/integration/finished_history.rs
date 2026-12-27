#![cfg(feature = "async")]

//! A publisher that caches only its newest group and serves the rest from its history, as an
//! archive does: a live join reaching back reads that history over a session as it does beside
//! the publisher, rather than starting at the first group cached.

use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::track::{Order, Position, Range, Start, Subscription};
use moq_net::{Timestamp, Version, broadcast, cache, origin, track};
use support::harness::{MockPair, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);
/// The stored groups, each ending where the next starts.
const GROUPS: [u64; 8] = [0, 2000, 4000, 6000, 8000, 10000, 12000, 14000];
const END: u64 = 16000;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

fn frame(key: u64) -> Frame {
	Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..])
}

/// Answer the fill of a stored track that lost `lost`, a group at a time and a hole at once.
async fn serve(mut fill: track::FillGroups, lost: Option<u64>) {
	while let Some(key) = fill.wanted_changed().await {
		// A lookup in the store.
		kio::clock::sleep(Duration::from_millis(5)).await;
		let time = fill.is_time_start() && key == fill.start().group;
		let stored = GROUPS
			.into_iter()
			.rfind(|group| if time { *group <= key } else { *group == key });
		match stored.filter(|stored| Some(*stored) != lost) {
			Some(stored) => {
				if let Some(mut group) = fill.accept(stored, None).unwrap() {
					group.write_frame(frame(stored)).unwrap();
					group.finish_at(stored + 2000).unwrap();
				}
			}
			None => {
				let below = GROUPS.into_iter().rfind(|group| *group < key);
				let above = GROUPS.into_iter().find(|group| *group > key);
				fill.drop_groups(below.map_or(0, |group| group + 1)..above.unwrap_or(END));
			}
		}
	}
}

/// A publisher of the stored track, read over a chain of sessions.
struct Published {
	remote: broadcast::Consumer,
	/// The live track, `None` once finished.
	live: Option<track::Producer>,
	_held: (origin::Route, Vec<MockPair>, Vec<origin::Producer>),
}

impl Published {
	/// Publish the track with its newest `cached` groups in cache and `lost` gone from the
	/// store, `finished` or still live, `sessions` away from the reader.
	async fn new(sessions: u64, finished: bool, cached: usize, lost: Option<u64>) -> Self {
		let version: Version = "moq-lite-07".parse().unwrap();
		let publisher = origin(1);
		let route = publisher.route("vod", origin::RouteOptions::hidden()).unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let mut track = route.broadcast().create_track("video", info).unwrap();
		let requests = track.requests();
		for key in &GROUPS[GROUPS.len() - cached..] {
			requests
				.create_group(frame(*key))
				.unwrap()
				.finish_at(key + 2000)
				.unwrap();
		}
		let live = match finished {
			true => {
				track.finish_at(Position::group(END)).unwrap();
				drop(track);
				None
			}
			false => Some(track),
		};
		kio::clock::sim::spawn(async move {
			while let Ok(Some(fill)) = requests.requested_fill().await {
				kio::clock::sim::spawn(serve(fill, lost));
			}
		});
		route.announce().unwrap();

		let mut links = Vec::new();
		let mut origins = vec![publisher];
		for hop in 0..sessions {
			let next = origin(hop + 2);
			links.push(peer(version, &origins[hop as usize], &next).await);
			origins.push(next);
		}
		let edge = origins.last().unwrap().consume();
		let remote = kio::clock::timeout(TIMEOUT, edge.follow("vod", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.unwrap()
			.unwrap();
		Self {
			remote,
			live,
			_held: (route, links, origins),
		}
	}

	async fn subscribe(&self, range: Range) -> track::Subscriber {
		let subscription = Subscription::default().with_ranges([range]);
		self.remote
			.track("video")
			.unwrap()
			.subscribe(subscription)
			.await
			.unwrap()
	}

	/// The groups a reader of `range` gets: to the end of a finished track, or until a live one
	/// has no more.
	async fn read(&self, range: Range) -> Vec<u64> {
		let mut reader = self.subscribe(range).await.ordered();
		let mut groups = Vec::new();
		loop {
			match kio::clock::timeout(TIMEOUT, reader.next_group()).await {
				Ok(group) => {
					let Some(mut group) = group.unwrap() else { break };
					while group.read_frame().await.unwrap().is_some() {}
					groups.push(group.start);
				}
				Err(_) => {
					assert!(self.live.is_some(), "the read hangs after {groups:?}");
					break;
				}
			}
		}
		groups
	}
}

/// Every group a live join reaches back for arrives over any number of sessions, on a finished
/// track, which then ends, and on one still live.
#[kio::test]
async fn a_live_join_reads_the_history_its_publisher_serves() {
	let secs = |secs| Some(Duration::from_secs(secs));
	for (max, expected) in [
		(secs(30), &GROUPS[..]),
		(None, &GROUPS[..]),
		// 5 s behind the newest group lies in the one starting at 8 s.
		(secs(5), &GROUPS[4..]),
		(secs(0), &GROUPS[7..]),
	] {
		for order in [Order::Ascending, Order::Descending] {
			let start = match max {
				Some(Duration::ZERO) => Start::LATEST,
				max => Start::Live { min: None, max },
			};
			let range = Range::from(start).with_order(order);
			for finished in [true, false] {
				for sessions in 0..=3 {
					let groups = Published::new(sessions, finished, 1, None).await.read(range).await;
					assert_eq!(
						groups, expected,
						"{sessions} sessions, finished {finished}, max {max:?}, {order:?}"
					);
				}
			}
		}
	}
}

/// A group the publisher lost is passed over, not waited for: the join reads the rest and ends.
#[kio::test]
async fn a_live_join_ends_past_a_lost_group() {
	let max = Some(Duration::from_secs(30));
	let range = Range::from(Start::Live { min: None, max }).with_order(Order::Ascending);
	for lost in [GROUPS[0], GROUPS[3]] {
		let expected: Vec<u64> = GROUPS.into_iter().filter(|group| *group != lost).collect();
		for sessions in 0..=3 {
			let groups = Published::new(sessions, true, 1, Some(lost)).await.read(range).await;
			assert_eq!(groups, expected, "{sessions} sessions, lost {lost}");
		}
	}
}

/// A viewer joining live leaves while the publisher still looks its history up: the relay serves
/// the others' fetches rather than waiting on what that viewer's subscription was promised.
#[kio::test]
async fn a_fetch_outlives_a_live_join_reading_history() {
	for sessions in 1..=2 {
		for max in [0, 1, 5000, 30000] {
			for cached in [1, 3] {
				let published = Published::new(sessions, false, cached, None).await;
				let max = Some(Duration::from_millis(max));
				let fetch = |key| {
					let track = published.remote.track("video").unwrap();
					async move {
						let group = kio::clock::timeout(TIMEOUT, track.fetch_group(key, None))
							.await
							.unwrap_or_else(|_| {
								panic!("{sessions} sessions, max {max:?}, {cached} cached: fetching {key} hangs")
							});
						assert_eq!(group.unwrap().start, key);
					}
				};
				let mut joined = published.subscribe(Range::from(Start::Live { min: None, max })).await;
				let newest = joined.recv_group().await.unwrap().expect("a group");
				assert_eq!(newest.start, GROUPS[GROUPS.len() - 1]);
				let fetching = kio::clock::sim::spawn(fetch(GROUPS[2]));
				kio::clock::sleep(Duration::from_millis(2)).await;
				drop(joined);
				kio::clock::sleep(Duration::from_millis(1)).await;
				fetch(GROUPS[1]).await;
				fetching.await.unwrap();
			}
		}
	}
}

/// A viewer reaching further back than one already reading gets the history that one left out:
/// the relay places both on one subscription.
#[kio::test]
async fn a_later_join_reads_the_history_an_earlier_one_left_out() {
	let join = |max| {
		Range::from(Start::Live {
			min: None,
			max: Some(Duration::from_secs(max)),
		})
	};
	for sessions in 1..=3 {
		for first in [0, 5, 30] {
			for live in [0, 1, 4] {
				let mut published = Published::new(sessions, false, 1, None).await;
				let mut early = published.subscribe(join(first)).await;
				assert_eq!(early.recv_group().await.unwrap().unwrap().start, GROUPS[7]);
				let mut track = published.live.take().unwrap();
				let mut expected = GROUPS.to_vec();
				for key in (0..live).map(|index| END + index * 2000) {
					let group = track.requests().create_group(frame(key)).unwrap();
					group.finish_at(key + 2000).unwrap();
					expected.push(key);
					kio::clock::sleep(Duration::from_millis(100)).await;
				}
				track.finish_at(Position::group(END + live * 2000)).unwrap();
				drop(track);
				let mut late = published.subscribe(join(30)).await;
				let mut groups = Vec::new();
				let read = async {
					while let Some(group) = late.recv_group().await.unwrap() {
						groups.push(group.start);
					}
				};
				let ended = kio::clock::timeout(TIMEOUT, read).await;
				groups.sort_unstable();
				let case = format!("{sessions} sessions, max {first} first, {live} live");
				assert_eq!(groups, expected, "{case}");
				assert!(ended.is_ok(), "{case}: the read hangs");
			}
		}
	}
}

/// The live join and the historical FETCH run independently. A cold relay can ask
/// for the prefix before it learns the skip below the live group from Object 0.
#[kio::test]
async fn sparse_history_crosses_two_hops() {
	for wire in [
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-23",
		"moq-transport-22",
	] {
		for count in [5, 200] {
			let version = wire.parse().unwrap();
			let (publisher, relay, viewer) = (origin(1), origin(2), origin(3));
			let route = publisher.route("vod", origin::RouteOptions::hidden()).unwrap();
			let info = track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None);
			let source = route.broadcast().create_track("video", info).unwrap();
			let starts = (0..count).map(|i| 60_000 + i * 200);
			for key in starts.clone() {
				let mut group = source.append_group(frame(key)).unwrap();
				group.write_frame(frame(key + 40)).unwrap();
				group.finish_at(key + 200).unwrap();
			}
			let _finished = source.finish().unwrap();
			route.announce().unwrap();
			let _upstream = peer(version, &publisher, &relay).await;
			let _downstream = peer(version, &relay, &viewer).await;
			if wire == "moq-transport-22" {
				// Until draft-22 publishers extend FETCH_OK, the join fill alone tells
				// the relay that the group preceding the latest is separated by a skip.
				let copy = relay
					.consume()
					.follow("vod", None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap();
				let latest = Subscription::default().with_ranges([Range::from(Start::LATEST)]);
				let mut warm = copy.track("video").unwrap().subscribe(latest).await.unwrap().ordered();
				let last = starts.clone().next_back().unwrap();
				assert_eq!(warm.next_group().await.unwrap().unwrap().start, last);
				assert!(warm.next_group().await.unwrap().is_none());
				assert!(warm.is_skipped(last - 199..last));
			}
			let remote = viewer
				.consume()
				.follow("vod", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let history = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
			let mut reader = remote
				.track("video")
				.unwrap()
				.subscribe(history)
				.await
				.unwrap()
				.ordered();
			for key in starts {
				let item = kio::clock::timeout(TIMEOUT, reader.next_item()).await.unwrap().unwrap();
				let mut group = match item {
					Some(track::Item::Group(group)) => group,
					Some(track::Item::Gap { range, error, .. }) => panic!("{wire} {count}: gap {range:?}: {error}"),
					_ => panic!("{wire} {count}: missing {key}"),
				};
				assert_eq!(group.start, key, "{wire} {count}");
				for at in [key, key + 40] {
					assert_eq!(
						group.read_frame().await.unwrap().unwrap().timestamp,
						frame(at).timestamp
					);
				}
				assert!(group.read_frame().await.unwrap().is_none());
			}
			assert!(reader.next_item().await.unwrap().is_none());
		}
	}
}
