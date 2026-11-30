#![cfg(feature = "async")]

//! A downstream reader of a time-keyed track, through a chain of relays.
//!
//! The track's groups are keyed by their start in milliseconds since the epoch, so its first
//! group sits far above 0. A reader asking from the oldest group, in key order, must read that
//! group first: no group below it ever existed, so no relay may start the reader below it, nor
//! report the keys under it as lost.
//!
//! The same holds behind two relays once a `Live` reader warmed the downstream relay's copy at
//! that group: a reader of every group, in key order, joining after it still moves past key 0.

use crate::support::EveryRange;
use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::track::{Item, Order, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin, track};

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer, spawn};
use crate::support::schedule::{self, Schedule};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A wall-clock key: milliseconds since the epoch.
const KEY: u64 = 1_795_510_341_688;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Write the track's first item as a live publisher does: appended at its wall-clock time.
fn write(track: &mut track::Producer, key: u64) {
	track
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
}

/// What a key-order reader from the oldest group reads first across `links` sessions, with
/// the only group written before (`early`) or after it subscribes.
async fn first_item(links: u64, early: bool) -> String {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let publisher = origin(1);
	let mut hops = vec![publisher.clone()];
	let mut pairs = Vec::new();
	for hop in 1..=links {
		let next = origin(hop + 1);
		pairs.push(peer(version, hops.last().unwrap(), &next).await);
		hops.push(next);
	}
	let reader = hops.last().unwrap().clone();

	let route = publisher.route("agent", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Some(Duration::from_secs(30)));
	let mut source = route.broadcast().create_track("text", info).unwrap();
	route.announce().unwrap();
	if early {
		write(&mut source, KEY);
	}

	let item = kio::clock::timeout(TIMEOUT, async {
		let remote = reader.consume().follow("agent", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		let subscription = Subscription::default()
			.with_ranges([Range {
				start: Start::Oldest,
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending);
		let mut ordered = remote
			.track("text")
			.unwrap()
			.subscribe(subscription)
			.await
			.unwrap()
			.ordered();
		if !early {
			write(&mut source, KEY);
		}
		match ordered.next_item().await.unwrap() {
			Some(Item::Group(group)) => format!("group {}", group.start),
			Some(Item::Gap { range, error, .. }) => format!("gap {range:?} {error}"),
			Some(_) => "another item".to_string(),
			None => "end".to_string(),
		}
	})
	.await
	.unwrap_or_else(|_| "hang".to_string());
	drop(pairs);
	item
}

/// Read over one session or through a relay, with the group written before or after the
/// reader subscribes, the reader's first item is the track's first group.
#[kio::test]
async fn a_time_keyed_track_starts_at_its_first_group() {
	let mut wrong = Vec::new();
	for links in [1, 2] {
		for early in [true, false] {
			let item = first_item(links, early).await;
			if item != format!("group {KEY}") {
				wrong.push(format!("{links} links, early {early}: {item}"));
			}
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
}

/// How the readers of [`warmed_first_item`] reach the downstream relay.
#[derive(Clone, Copy, Debug)]
enum Readers {
	/// In-process at the downstream relay, on its own copy.
	Local,
	/// Through one client session, whose copy both read.
	Shared,
	/// Each through a client session of its own.
	Apart,
}

impl Readers {
	const ALL: [Self; 3] = [Self::Local, Self::Shared, Self::Apart];
}

/// A client session reading from `relay`, into an origin of its own.
async fn client(version: Version, relay: &origin::Producer) -> (origin::Producer, MockPair) {
	let reader = origin(4);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(reader.clone());
	let pair = connect_mock(options).await;
	(reader, pair)
}

/// What a reader of every group, in key order, reads first behind two relays, once a holder's
/// live join warmed the downstream relay's copy at the track's only group. Both read ascending,
/// the holder joining 30 s behind the live edge, as a viewer joining a stream another already
/// follows does. `early`: the group is written before the holder subscribes.
async fn warmed_first_item(readers: Readers, early: bool) -> String {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let publisher = origin(1);
	let upstream = origin(2);
	let downstream = origin(3);
	let first = peer(version, &publisher, &upstream).await;
	let second = peer(version, &upstream, &downstream).await;
	let (holder_at, reader_at, clients) = match readers {
		Readers::Local => (downstream.clone(), downstream.clone(), Vec::new()),
		Readers::Shared => {
			let (reader, pair) = client(version, &downstream).await;
			(reader.clone(), reader, vec![pair])
		}
		Readers::Apart => {
			let (holder, a) = client(version, &downstream).await;
			let (reader, b) = client(version, &downstream).await;
			(holder, reader, vec![a, b])
		}
	};

	let route = publisher.route("agent", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Some(Duration::from_secs(30)));
	let mut source = route.broadcast().create_track("text", info).unwrap();
	route.announce().unwrap();
	if early {
		write(&mut source, KEY);
	}

	let stage = std::cell::Cell::new("the holder's broadcast resolving");
	let item = kio::clock::timeout(TIMEOUT, async {
		let remote = holder_at.consume().follow("agent", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		stage.set("the holder reading the group");
		let join = Range::from(Start::Live {
			min: Some(Duration::from_secs(30)),
			max: None,
		});
		let join = Subscription::default().with_ranges([join.with_order(Order::Ascending)]);
		let mut holder = remote.track("text").unwrap().subscribe(join).await.unwrap();
		if !early {
			crate::support::harness::subscribed(&source).await;
			write(&mut source, KEY);
		}
		holder.recv_group().await.unwrap().expect("the holder reads the group");

		stage.set("the reader's broadcast resolving");
		let remote = reader_at.consume().follow("agent", None).unwrap().available().await;
		let remote = remote.unwrap().expect("the broadcast resolves");
		stage.set("the reader waiting at key 0");
		let every = Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]);
		let mut ordered = remote.track("text").unwrap().subscribe(every).await.unwrap().ordered();
		let mut item = describe(ordered.next_item().await.unwrap());
		if item.starts_with("gap ") {
			stage.set("the reader waiting for the group past the gap");
			item = format!("{item}, then {}", describe(ordered.next_item().await.unwrap()));
		}
		drop(holder);
		item
	})
	.await
	.unwrap_or_else(|_| format!("hang: {}", stage.get()));
	drop((first, second, clients));
	item
}

/// A key-order reader's item, as [`moves_past_zero`] reads it.
fn describe(item: Option<Item>) -> String {
	match item {
		Some(Item::Group(group)) => format!("group {}", group.start),
		Some(Item::Gap { range, error, .. }) => format!("gap {range:?} {error}"),
		Some(_) => "another item".to_string(),
		None => "end".to_string(),
	}
}

/// Whether a key-order reader moved past key 0 to the first group: at once, or past the gap
/// that says no group sits below it.
fn moves_past_zero(item: &str) -> bool {
	let group = format!("group {KEY}");
	item == group || (item.starts_with(&format!("gap 0..{KEY} ")) && item.ends_with(&format!(", then {group}")))
}

/// Behind two relays whose downstream copy a live join warmed first, a key-order reader of
/// every group reads the first group, at once or past the gap below it, whether it reads there, through one client session with the
/// holder, or through its own.
#[kio::test]
async fn a_reader_behind_a_warmed_relay_moves_past_key_zero() {
	let mut wrong = Vec::new();
	for readers in Readers::ALL {
		for early in [true, false] {
			let item = warmed_first_item(readers, early).await;
			if !moves_past_zero(&item) {
				wrong.push(format!("{readers:?}, early {early}: {item}"));
			}
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
}

/// [`a_reader_behind_a_warmed_relay_moves_past_key_zero`] with every session and origin driver
/// held back now and then, as descheduled threads would, under a few seeded schedules.
#[test]
fn a_reader_behind_a_warmed_relay_moves_past_key_zero_under_any_schedule() {
	let mut wrong = Vec::new();
	for readers in Readers::ALL {
		for early in [true, false] {
			for seed in 0..SEEDS {
				let item = kio::clock::sim::run_seeded(seed, async {
					let _schedule = schedule::install(Schedule {
						chance: 300,
						longest: 16,
					});
					warmed_first_item(readers, early).await
				});
				if !moves_past_zero(&item) {
					wrong.push(format!("{readers:?}, early {early}, seed {seed}: {item}"));
				}
			}
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
}

/// How many seeded schedules each case runs under.
const SEEDS: u64 = 8;
