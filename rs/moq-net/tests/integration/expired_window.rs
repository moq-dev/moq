#![cfg(feature = "async")]

//! A reader asking a relay for a window its publisher expired whole reads to the window's end in a
//! few requests, however many groups expired there: DVR playback looks for the oldest group still
//! held one window at a time. The browser client's share is js/net/src/lite/drop_burst.test.ts.

use crate::support;
use moq_net::frame::Frame;
use std::{ops::Range, time::Duration};

use moq_net::track::{Info, Order, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin};
use support::harness::{MockPair, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// How long the publisher holds a group.
const MAX_AGE: Duration = Duration::from_secs(2);

/// Milliseconds between groups, whose keys are their media time.
const INTERVAL: u64 = 100;

/// The type byte of a lite Subscribe Stream.
const SUBSCRIBE: u8 = 2;

fn node(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = cache::Pool::unbounded();
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

fn subscribes(pair: &MockPair) -> usize {
	pair.client_transport
		.bidi_types()
		.iter()
		.chain(&pair.server_transport.bidi_types())
		.filter(|kind| **kind == SUBSCRIBE)
		.count()
}

/// Expire `groups` groups at the publisher, then read them back through a relay until the window
/// ends. Returns how many SUBSCRIBEs each hop cost.
async fn read_expired(groups: u64) -> [usize; 2] {
	let version = || "moq-lite-07".parse::<Version>().unwrap();
	let [publisher, relay, viewer] = [1, 2, 3].map(node);
	let upstream = peer(version(), &publisher, &relay).await;
	let downstream = peer(version(), &relay, &viewer).await;

	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(MAX_AGE);
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	for key in (0..groups * INTERVAL + 2 * MAX_AGE.as_millis() as u64).step_by(INTERVAL as usize) {
		let at = Timestamp::new(key, Timescale::MILLI).unwrap();
		let group = source.append_group(Frame::new(at, &b"x"[..])).unwrap();
		group.finish().unwrap();
		kio::clock::sleep(Duration::from_millis(INTERVAL)).await;
	}

	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.unwrap()
		.expect("the broadcast resolves");
	let range = support::keys(0..groups * INTERVAL).with_order(Order::Ascending);
	let wanted = Subscription::default().with_ranges([range]);
	let mut window = kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().subscribe(wanted))
		.await
		.expect("subscribe timeout")
		.unwrap()
		.ordered();
	let next = kio::clock::timeout(TIMEOUT, window.next_group())
		.await
		.unwrap_or_else(|_| panic!("the reader waits on {groups} expired groups"));
	assert!(next.unwrap().is_none(), "every group of the window expired");
	[subscribes(&upstream), subscribes(&downstream)]
}

#[kio::test]
async fn a_window_of_expired_groups_drains() {
	let few = 16;
	// Past how many verdicts a track records.
	for groups in [few, 1100] {
		let asked = read_expired(groups).await;
		assert!(
			asked.iter().all(|asked| *asked < few as usize),
			"{groups} expired groups are asked for one at a time: {asked:?}"
		);
	}
}

/// One read of the groups under `keys`, by index, through viewer `viewer` of a relay.
#[derive(Clone, Debug)]
struct Read {
	viewer: usize,
	/// How many groups were published when it began.
	at: u64,
	keys: Range<u64>,
	/// How many groups later it leaves, whatever it still waits on.
	leaves: Option<u64>,
}

impl Read {
	/// Read to the end, or until it leaves. An error once it waits past every group it asked for.
	async fn run(self, viewer: origin::Consumer) -> Result<(), String> {
		let remote = viewer.follow("live", None).unwrap().available().await.unwrap().unwrap();
		let range = support::keys(self.keys.clone()).with_order(Order::Ascending);
		let wanted = Subscription::default().with_ranges([range]);
		let mut reader = remote
			.track("video")
			.unwrap()
			.subscribe(wanted)
			.await
			.unwrap()
			.ordered();
		let read = async { while reader.next_group().await.unwrap().is_some() {} };
		let groups = self.leaves.unwrap_or(self.keys.end / INTERVAL + 30);
		let limit = Duration::from_millis(groups * INTERVAL + INTERVAL / 2);
		match kio::clock::timeout(limit, read).await {
			Err(_) if self.leaves.is_none() => Err(format!("{self:?} waits on a group the relay gave up")),
			_ => Ok(()),
		}
	}
}

/// Publish `groups` groups, each held for `held` more, while viewers of one relay make `reads`.
async fn play(held: u64, groups: u64, reads: &[Read]) -> Result<(), String> {
	let version = || "moq-lite-07".parse::<Version>().unwrap();
	let [publisher, relay, first, second] = [1, 2, 3, 4].map(node);
	let _upstream = peer(version(), &publisher, &relay).await;
	let _first = peer(version(), &relay, &first).await;
	let _second = peer(version(), &relay, &second).await;
	let viewers = [first, second];

	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Duration::from_millis(held * INTERVAL));
	let source = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	let mut reading = Vec::new();
	for index in 0..groups {
		for read in reads.iter().filter(|read| read.at == index) {
			let viewer = viewers[read.viewer].consume();
			reading.push(kio::clock::sim::spawn(read.clone().run(viewer)));
		}
		let at = Timestamp::new(index * INTERVAL, Timescale::MILLI).unwrap();
		let group = source.append_group(Frame::new(at, &b"x"[..])).unwrap();
		group.finish().unwrap();
		kio::clock::sleep(Duration::from_millis(INTERVAL)).await;
	}
	for read in reading {
		read.await.unwrap()?;
	}
	Ok(())
}

/// Every read of a stretch the publisher got past ends, whichever groups expired at the relay
/// while it served another: a group it gave up is told, not left for the viewer to wait on.
#[kio::test]
async fn every_read_of_the_past_ends() {
	let read = |viewer, at, keys, leaves| Read {
		viewer,
		at,
		keys,
		leaves,
	};
	// Each once waited forever, shrunk from a longer random history.
	let found = [
		(
			2,
			5,
			vec![
				read(0, 0, 0..1, None),
				read(1, 1, 100..401, None),
				read(1, 4, 0..1, None),
			],
		),
		(
			2,
			7,
			vec![
				read(0, 1, 100..401, None),
				read(1, 1, 101..102, None),
				read(1, 4, 0..1, None),
				read(1, 4, 0..301, None),
			],
		),
		(
			2,
			7,
			vec![
				read(0, 1, 101..402, Some(4)),
				read(1, 3, 0..1, None),
				read(1, 5, 0..1, None),
				read(1, 5, 0..401, None),
			],
		),
		(
			3,
			10,
			vec![
				read(0, 2, 100..800, None),
				read(0, 6, 500..600, Some(2)),
				read(1, 7, 400..700, Some(2)),
				read(1, 8, 0..700, None),
			],
		),
	];
	let mut state = 0x9E37_79B9_7F4A_7C15_u64;
	let mut below = |limit: u64| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		state % limit
	};
	let random = (0..200).map(|_| {
		let (held, groups) = (2 + below(3), 5 + below(6));
		let reads = (0..2 + below(3)).map(|_| {
			let start = below(groups - 2);
			let end = start + 1 + below(groups - 2 - start);
			Read {
				viewer: below(2) as usize,
				at: below(groups - 1),
				keys: start * INTERVAL..end * INTERVAL,
				leaves: (below(4) == 0).then(|| below(3)),
			}
		});
		(held, groups, reads.collect::<Vec<_>>())
	});
	for (held, groups, reads) in found.into_iter().chain(random) {
		if let Err(err) = play(held, groups, &reads).await {
			panic!("{err}: {groups} groups held for {held}, reads {reads:?}");
		}
	}
}
