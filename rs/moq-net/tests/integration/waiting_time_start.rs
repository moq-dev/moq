#![cfg(feature = "async")]

//! A lite-07 publisher, a relay, and two viewers, the way the interop replacement round
//! drives them: the publisher writes group 66, a viewer fetches group 67, which the publisher
//! serves only from a fill, and a viewer then subscribes from time 66. Some cases feed the
//! relay over an older wire instead.

use crate::WithMax as _;
use crate::support;
use crate::support::EveryRange;

use std::time::Duration;

use moq_net::track::{Item, Order, Range, Subscription};
use moq_net::{Timestamp, Version};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);

/// The group only a fill serves.
const FILLED: u64 = 67;
/// The group the time start resolves to, written live.
const LIVE: u64 = 66;

fn origin(hop: u64) -> moq_net::origin::Producer {
	caching_origin(hop, None)
}

/// An origin at `hop` keeping no group longer than `cache_duration`.
fn caching_origin(hop: u64, cache_duration: Option<Duration>) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	config.cache_duration = cache_duration;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

async fn link(from: &moq_net::origin::Producer, to: &moq_net::origin::Producer) -> MockPair {
	link_over("moq-lite-07-wip", from, to).await
}

async fn link_over(version: &str, from: &moq_net::origin::Producer, to: &moq_net::origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

fn write(mut group: moq_net::group::Producer) {
	let key = group.start;
	group
		.write_frame(Timestamp::unscaled(key), key.to_string().into_bytes())
		.unwrap();
	group.finish().unwrap();
}

struct Fixture {
	track: moq_net::track::Producer,
	viewers: [moq_net::broadcast::Consumer; 2],
	serving: kio::clock::sim::JoinHandle<()>,
	_broadcast: moq_net::origin::Route,
	_links: Vec<MockPair>,
	_origins: Vec<moq_net::origin::Producer>,
}

impl Fixture {
	/// A publisher whose scale-less track holds nothing, serving [`FILLED`] from a fill and
	/// dropping every other fill, a relay, and two viewers of it.
	async fn new() -> Self {
		Self::over("moq-lite-07-wip", None).await
	}

	/// The same, with the relay's copy coming over `upstream` and the relay keeping no group
	/// longer than `cache_duration`.
	async fn over(upstream: &str, cache_duration: Option<Duration>) -> Self {
		let publisher = origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("value", moq_net::track::Info::default().with_max_age(None))
			.unwrap();
		broadcast.announce().unwrap();
		let requests = track.requests();
		let serving = kio::clock::sim::spawn(async move {
			while let Ok(fill) = requests.requested_fill().await {
				if (fill.start().group..fill.end()).contains(&FILLED)
					&& let Ok(Some(group)) = fill.accept(FILLED, None)
				{
					write(group);
				}
			}
		});

		let relay = caching_origin(2, cache_duration);
		let mut links = vec![link_over(upstream, &publisher, &relay).await];
		let mut viewers = Vec::new();
		let mut origins = vec![publisher, relay.clone()];
		for hop in 3..5 {
			let viewer = origin(hop);
			links.push(link(&relay, &viewer).await);
			let remote = kio::clock::timeout(TIMEOUT, viewer.consume().follow("bcast", None).unwrap().available())
				.await
				.expect("resolve timeout")
				.expect("broadcast resolves")
				.unwrap();
			viewers.push(remote);
			origins.push(viewer);
		}
		Self {
			track,
			viewers: viewers.try_into().map_err(drop).unwrap(),
			serving,
			_broadcast: broadcast,
			_links: links,
			_origins: origins,
		}
	}

	/// Fetch [`FILLED`] on viewer `index` and read it whole.
	async fn fetch(&self, index: usize) {
		let mut fetched = kio::clock::timeout(
			TIMEOUT,
			self.viewers[index].track("value").unwrap().fetch_group(FILLED, None),
		)
		.await
		.expect("fetch timeout")
		.unwrap();
		let frame = kio::clock::timeout(TIMEOUT, fetched.read_frame())
			.await
			.expect("read timeout")
			.unwrap()
			.expect("a frame");
		assert_eq!(&frame.payload[..], FILLED.to_string().as_bytes());
	}

	/// An ordered reader on viewer `index` from time [`LIVE`], with no budget.
	async fn subscribe(&self, index: usize) -> moq_net::track::Ordered {
		let subscription = Subscription::default()
			.with_max(None)
			.with_ranges([Range {
				start: moq_net::track::Start::Time(LIVE),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending);
		self.read_on(index, subscription).await
	}

	/// An ordered reader of `subscription` on viewer `index`.
	async fn read_on(&self, index: usize, subscription: Subscription) -> moq_net::track::Ordered {
		kio::clock::timeout(
			TIMEOUT,
			self.viewers[index].track("value").unwrap().subscribe(subscription),
		)
		.await
		.expect("subscribe timeout")
		.unwrap()
		.ordered()
	}

	/// Write [`LIVE`] at the publisher.
	fn write_live(&self) {
		write(self.track.create_group(moq_net::group::Info { start: LIVE }).unwrap());
	}
}

/// The keys of the next `count` items `reader` returns, a gap as its range.
async fn read(reader: &mut moq_net::track::Ordered, count: usize) -> Vec<Result<u64, std::ops::Range<u64>>> {
	let mut items = Vec::new();
	while items.len() < count {
		let item = kio::clock::timeout(TIMEOUT, reader.next_item())
			.await
			.unwrap_or_else(|_| panic!("timed out after {items:?}"))
			.unwrap()
			.expect("an item");
		items.push(match item {
			Item::Group(group) => Ok(group.start),
			Item::Gap { range, .. } => Err(range),
			_ => panic!("unexpected item"),
		});
	}
	items
}

/// The items `reader` returns through the group starting at `last`, a gap as its range.
async fn read_through(reader: &mut moq_net::track::Ordered, last: u64) -> Vec<Result<u64, std::ops::Range<u64>>> {
	let mut items = Vec::new();
	while items.last() != Some(&Ok(last)) {
		items.extend(read(reader, 1).await);
	}
	items
}

/// The starts of the next `count` groups `reader` returns, past any gap.
async fn read_groups(reader: &mut moq_net::track::Ordered, count: usize) -> Vec<u64> {
	let mut groups = Vec::new();
	while groups.len() < count {
		if let Ok(group) = read(reader, 1).await.remove(0) {
			groups.push(group);
		}
	}
	groups
}

/// A viewer that holds [`FILLED`] from its own fetch reads the group its time start resolves
/// to first, though its copy can't place the start until the publisher answers.
#[kio::test]
async fn a_waiting_time_start_reads_its_group_before_a_held_later_one() {
	let fixture = Fixture::new().await;
	fixture.write_live();
	fixture.fetch(0).await;
	let mut reader = fixture.subscribe(0).await;
	assert_eq!(read(&mut reader, 2).await, [Ok(LIVE), Ok(FILLED)]);
	fixture.serving.abort();
}

/// A group the publisher accepted from another viewer's fetch, past the live edge, reaches a
/// subscription covering it.
#[kio::test]
async fn a_filled_group_past_the_live_edge_reaches_a_subscription() {
	let fixture = Fixture::new().await;
	fixture.write_live();
	fixture.fetch(1).await;
	let mut reader = fixture.subscribe(0).await;
	assert_eq!(read(&mut reader, 2).await, [Ok(LIVE), Ok(FILLED)]);
	fixture.serving.abort();
}

/// Ranges from a time before every group through a time before the only one, and from that
/// group on: no group starts at or before the time, so the first range reads from past it.
fn before_every_group() -> Subscription {
	Subscription::default()
		.with_max(None)
		.with_ranges([
			Range {
				start: moq_net::track::Start::Time(10),
				end: Some(20),
				..Default::default()
			},
			Range {
				start: moq_net::track::Start::Time(LIVE),
				end: None,
				..Default::default()
			},
		])
		.ordered(Order::Ascending)
}

/// The publisher's drops of the first range, read through to the group, as at the publisher.
const BEFORE_EVERY_GROUP: [Result<u64, std::ops::Range<u64>>; 2] = [Err(11..21), Ok(LIVE)];

/// An unlimited reader asking from a time before every group reads the same items through a
/// relay as at the publisher, once the publisher recorded the drops of the range it asked.
#[kio::test]
async fn a_range_before_every_group_reads_past_it() {
	let fixture = Fixture::new().await;
	fixture.write_live();
	let mut direct = fixture.track.subscribe(before_every_group()).ordered();
	assert_eq!(read_through(&mut direct, LIVE).await, BEFORE_EVERY_GROUP);
	let mut reader = fixture.read_on(0, before_every_group()).await;
	assert_eq!(read_through(&mut reader, LIVE).await, BEFORE_EVERY_GROUP);
	fixture.serving.abort();
}

/// The same through a relay first, before the publisher asked its handler for the range: the
/// publisher answers the range with its start, so the relay waits for the drops to come.
#[kio::test]
async fn a_relayed_range_before_every_group_waits_for_its_drops() {
	let fixture = Fixture::new().await;
	fixture.write_live();
	let mut reader = fixture.read_on(0, before_every_group()).await;
	assert_eq!(read_through(&mut reader, LIVE).await, BEFORE_EVERY_GROUP);
	let mut direct = fixture.track.subscribe(before_every_group()).ordered();
	assert_eq!(read_through(&mut direct, LIVE).await, BEFORE_EVERY_GROUP);
	fixture.serving.abort();
}

/// How long a relay keeps a group, bounding how long its copy over a wire that may never name a
/// start below delivery waits for one.
const CEILING: Duration = Duration::from_secs(3);

/// What a viewer reads of [`before_every_group`] through a relay whose copy comes over
/// `upstream` and keeps no group longer than [`CEILING`], and how long after subscribing it
/// read the last item.
async fn read_relayed_over(upstream: &str) -> (Vec<Result<u64, std::ops::Range<u64>>>, Duration) {
	let fixture = Fixture::over(upstream, Some(CEILING)).await;
	fixture.write_live();
	let mut direct = fixture.track.subscribe(before_every_group()).ordered();
	assert_eq!(read_through(&mut direct, LIVE).await, BEFORE_EVERY_GROUP);
	let start = kio::clock::now();
	let mut reader = fixture.read_on(0, before_every_group()).await;
	let items = read_through(&mut reader, LIVE).await;
	let elapsed = kio::clock::now() - start;
	fixture.serving.abort();
	(items, elapsed)
}

/// A lite-06 publisher names drops only from the group it resolves a time to, past the key the
/// relay's copy places that time at, so the relay names that key itself once its copy's reader
/// no longer waits for it: at once, as the publisher's drops past it reach the copy.
#[kio::test]
async fn a_range_before_every_group_relayed_from_lite_06_reads_past_it_at_once() {
	let (items, elapsed) = read_relayed_over("moq-lite-06").await;
	assert_eq!(items, [Err(10..11), Ok(LIVE)]);
	assert_eq!(elapsed, Duration::ZERO);
}

/// The same for a range an update adds once the first ranges lowered where delivery starts: the
/// reader reads past what the copy's feed never names, waiting on nothing, then the next group.
#[kio::test]
async fn a_range_added_before_every_group_relayed_from_lite_06_reads_past_it_at_once() {
	let fixture = Fixture::over("moq-lite-06", Some(CEILING)).await;
	fixture.write_live();
	let mut direct = fixture.track.subscribe(before_every_group()).ordered();
	assert_eq!(read_through(&mut direct, LIVE).await, BEFORE_EVERY_GROUP);
	let mut reader = fixture.read_on(0, before_every_group()).await;
	assert_eq!(read_through(&mut reader, LIVE).await, [Err(10..11), Ok(LIVE)]);
	let start = kio::clock::now();
	let mut added = before_every_group();
	added.ranges.insert(
		1,
		Range {
			start: moq_net::track::Start::Time(30),
			end: Some(40),
			..Default::default()
		},
	);
	reader.update(added).unwrap();
	write(fixture.track.create_group(moq_net::group::Info { start: 70 }).unwrap());
	assert_eq!(read_through(&mut reader, 70).await, [Ok(FILLED), Err(68..70), Ok(70)]);
	assert_eq!(kio::clock::now() - start, Duration::ZERO);
	fixture.serving.abort();
}

/// A lite-05 publisher names no drop, so the relay's copy waits for the range's groups as long
/// as the relay keeps one, then reads past them.
#[kio::test]
async fn a_range_before_every_group_relayed_from_lite_05_reads_past_it_after_the_ceiling() {
	let (items, elapsed) = read_relayed_over("moq-lite-05").await;
	assert_eq!(items, BEFORE_EVERY_GROUP);
	assert_eq!(elapsed, CEILING);
}

/// The same from a moq-transport publisher.
#[kio::test]
async fn a_range_before_every_group_relayed_from_moq_transport_reads_past_it_after_the_ceiling() {
	let (items, elapsed) = read_relayed_over("moq-transport-18").await;
	assert_eq!(items, [Ok(LIVE)]);
	assert_eq!(elapsed, CEILING);
}

/// An ordered reader at the publisher waits for the history lookup of a time start before
/// every group held, and reads the group the lookup finds before the later one held.
#[kio::test]
async fn a_looked_up_time_start_reads_before_a_held_later_group() {
	let publisher = origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast
		.broadcast()
		.create_track("value", moq_net::track::Info::default().with_max_age(None))
		.unwrap();
	let requests = track.requests();
	let serving = kio::clock::sim::spawn(async move {
		while let Ok(fill) = requests.requested_fill().await {
			if (fill.start().group..fill.end()).contains(&10)
				&& let Ok(Some(group)) = fill.accept(10, None)
			{
				write(group);
			}
		}
	});
	write(track.create_group(moq_net::group::Info { start: LIVE }).unwrap());
	let subscription = Subscription::default()
		.with_max(None)
		.with_ranges([
			Range {
				start: moq_net::track::Start::Time(10),
				end: Some(20),
				..Default::default()
			},
			Range {
				start: moq_net::track::Start::Time(LIVE),
				end: None,
				..Default::default()
			},
		])
		.ordered(Order::Ascending);
	let mut reader = track.subscribe(subscription).ordered();
	assert_eq!(read(&mut reader, 1).await, [Ok(10)]);
	serving.abort();
}

/// A copy holding the groups on either side of a time, from fetches, says nothing of a group
/// between them: a reader asking from that time starts where the publisher would.
#[kio::test]
async fn a_time_between_held_groups_starts_where_the_publisher_would() {
	let publisher = origin(1);
	let route = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let track = route.broadcast().create_track("value", info).unwrap();
	for start in [10, 15, 20] {
		let start = Timestamp::from_millis(start).unwrap();
		let mut group = track.append_group(start).unwrap();
		group.write_frame(start, &b"x"[..]).unwrap();
		group.finish().unwrap();
	}
	route.announce().unwrap();

	let (relay, viewer) = (origin(2), origin(3));
	let links = [link(&publisher, &relay).await, link(&relay, &viewer).await];
	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	for key in [10, 20] {
		let fetched = remote.track("value").unwrap().fetch_group(key, None);
		let mut fetched = kio::clock::timeout(TIMEOUT, fetched)
			.await
			.expect("fetch timeout")
			.unwrap();
		kio::clock::timeout(TIMEOUT, fetched.read_frame())
			.await
			.expect("read timeout")
			.unwrap()
			.expect("a frame");
	}

	let from = Subscription::default()
		.with_max(None)
		.with_ranges([Range {
			start: moq_net::track::Start::Time(18),
			end: None,
			..Default::default()
		}])
		.ordered(Order::Ascending);
	let mut direct = track.subscribe(from.clone()).ordered();
	assert_eq!(read_groups(&mut direct, 2).await, [15, 20]);
	let subscribing = remote.track("value").unwrap().subscribe(from);
	let mut reader = kio::clock::timeout(TIMEOUT, subscribing)
		.await
		.expect("subscribe timeout")
		.unwrap()
		.ordered();
	assert_eq!(read_groups(&mut reader, 2).await, [15, 20]);
	drop((links, viewer, relay, route, publisher));
}
