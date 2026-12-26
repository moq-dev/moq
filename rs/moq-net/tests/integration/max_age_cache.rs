#![cfg(feature = "async")]

//! A relay's cache trusts the publisher's max age: a group it holds is served without asking
//! upstream while the max age says it is fresh. One it cannot judge, held with neither a
//! successor nor a live feed that would bring one, expires by its arrival
//! at the relay into a miss, which asks upstream and gets the publisher's current verdict. A
//! relay fed live judges by the feed instead and asks nothing. Both for `fetch_group` and for
//! a bounded subscription, and for one overlapping the other.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Order, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin, stats, track};

use crate::WithMax as _;
use crate::support;
use crate::support::EveryRange as _;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

const TIMEOUT: Duration = Duration::from_secs(5);

/// The relay reads under test.
#[derive(Clone, Copy, Debug)]
enum Read {
	Fetch,
	Range,
}

/// The wires a relay learns the publisher's max age over and reads bounded ranges and fetches
/// on: moq-transport egress never sends a max age (see `track::Info::max_age`), and older
/// moq-lite wires have neither ranges nor FETCH.
fn versions() -> impl Iterator<Item = Version> {
	const OLDER: &[&str] = &[
		"moq-lite-01",
		"moq-lite-02",
		"moq-lite-03",
		"moq-lite-04",
		"moq-lite-05",
		"moq-lite-06",
	];
	support::every_version()
		.into_iter()
		.filter(|version| version.is_lite() && !OLDER.contains(&version.as_str()))
}

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A publisher and two relays fed by it: a warm one whose asks upstream are counted, and a
/// cold one, which holds nothing and so answers as the publisher does.
struct Fixture {
	track: track::Producer,
	warm: moq_net::broadcast::Consumer,
	cold: moq_net::broadcast::Consumer,
	registry: stats::Registry,
	_held: (origin::Route, [origin::Producer; 3], [MockPair; 2]),
}

impl Fixture {
	async fn new(version: Version, max_age: Duration) -> Self {
		let publisher = origin(1);
		let warm = origin(2);
		let cold = origin(3);
		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.client_subscribe = Some(warm.clone());
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let counted = connect_mock(options).await;
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume().with_hidden(true));
		options.client_subscribe = Some(cold.clone());
		let uncounted = connect_mock(options).await;

		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let info = track::Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(max_age);
		let track = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();
		Self {
			track,
			warm: remote(&warm).await,
			cold: remote(&cold).await,
			registry,
			_held: (route, [publisher, warm, cold], [counted, uncounted]),
		}
	}

	/// Write group `key`, finished with no timed end: nothing but a successor judges its age.
	fn write(&self, key: u64) {
		self.append(key).finish().unwrap();
	}

	/// Write group `key`, finished whole at the next key: its GROUP_END span lets a relay
	/// resolve a bounded read's time start to it.
	fn write_whole(&self, key: u64) {
		self.append(key).finish_at(key + 1).unwrap();
	}

	fn append(&self, key: u64) -> moq_net::group::Producer {
		self.track
			.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap()
	}

	/// How often the warm relay asked the publisher for a group: the fetches it sent, and the
	/// groups the publisher sent it. A bounded read whose time start the relay cannot place
	/// subscribes upstream to resolve it (see `Subscription::exact_bounded`), and that alone
	/// asks for no group the relay holds.
	async fn asks(&self) -> u64 {
		// A delivered group counts once its stream settles.
		kio::clock::sleep(Duration::from_millis(500)).await;
		self.registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.fetches + traffic.groups)
			.sum()
	}
}

async fn remote(relay: &origin::Producer) -> moq_net::broadcast::Consumer {
	kio::clock::timeout(TIMEOUT, relay.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap()
}

/// What `read` of group `key` gets from `relay`: the groups it reads, or its error.
async fn read(read: Read, relay: &moq_net::broadcast::Consumer, key: u64) -> Result<Vec<u64>, String> {
	match read {
		Read::Fetch => kio::clock::timeout(TIMEOUT, relay.track("video").unwrap().fetch_group(key, None))
			.await
			.expect("fetch timed out")
			.map(|group| vec![group.start])
			.map_err(|err| format!("{err:?}")),
		Read::Range => range(relay, key..key + 1).await,
	}
}

/// The groups a bounded read of `keys` from `relay` gets, or its error.
async fn range(relay: &moq_net::broadcast::Consumer, keys: std::ops::Range<u64>) -> Result<Vec<u64>, String> {
	let range = Subscription::default()
		.with_ranges([support::keys(keys)])
		.with_max(None)
		.ordered(Order::Ascending);
	let mut sub = kio::clock::timeout(TIMEOUT, relay.track("video").unwrap().subscribe(range))
		.await
		.expect("subscribe timed out")
		.map_err(|err| format!("{err:?}"))?;
	let mut groups = Vec::new();
	loop {
		match kio::clock::timeout(TIMEOUT, sub.recv_group())
			.await
			.expect("the read neither ended nor got a group")
		{
			Ok(Some(group)) => groups.push(group.start),
			Ok(None) => return Ok(groups),
			Err(err) => return Err(format!("{err:?}")),
		}
	}
}

/// Run `case` for `read` on each of its versions in its own simulation, naming the failures.
async fn each(read: Read, case: impl AsyncFn(Read, Version) + Copy + Send + 'static) {
	let mut failures: Vec<Version> = Vec::new();
	for version in versions() {
		if kio::clock::sim::spawn(async move { case(read, version).await })
			.await
			.is_err()
		{
			failures.push(version);
		}
	}
	assert!(failures.is_empty(), "{read:?} failed on {failures:?}");
}

/// While the max age says a held group is fresh, the relay serves it without asking upstream,
/// however often it is read, though the publisher already holds its successor: a hit never
/// extends its life past the max age. Once that passes, the relay answers as the publisher now
/// does, which a cold relay shows.
///
/// A GROUP_END span places a bounded time start, but cannot tell the relay whether
/// the publisher moved on. Like a fetch, an unfed range must ask again past max age.
async fn fresh(read_: Read, version: Version) {
	let fixture = Fixture::new(version, Duration::from_secs(10)).await;
	for key in 0..2 {
		match read_ {
			Read::Fetch => fixture.write(key),
			Read::Range => fixture.write_whole(key),
		}
	}
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		Ok(vec![0]),
		"{version}: first read"
	);
	let asked = fixture.asks().await;
	assert!(asked > 0, "{version}: the first read asks upstream");

	for _ in 0..3 {
		kio::clock::sleep(Duration::from_secs(3)).await;
		assert_eq!(
			read(read_, &fixture.warm, 0).await,
			Ok(vec![0]),
			"{version}: a fresh hit"
		);
	}
	assert_eq!(fixture.asks().await, asked, "{version}: a fresh hit asks nothing");

	kio::clock::sleep(Duration::from_secs(2)).await;
	let cold = read(read_, &fixture.cold, 0).await;
	assert_ne!(cold, Ok(vec![0]), "{version}: the publisher no longer serves it");
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		cold,
		"{version}: the cache changed the answer"
	);
	assert!(fixture.asks().await > asked, "{version}: asks again past the max age");
}

#[kio::test]
async fn a_fresh_fetch_is_served_from_cache_until_its_max_age() {
	each(Read::Fetch, fresh).await;
}

#[kio::test]
async fn a_fresh_range_is_served_from_cache_until_its_max_age() {
	each(Read::Range, fresh).await;
}

/// Under a max age of zero, a held group the relay cannot judge is past it at once: each read
/// asks upstream, so once the publisher moved on, the relay answers as a cold one does.
async fn expired(read_: Read, version: Version) {
	let fixture = Fixture::new(version, Duration::ZERO).await;
	fixture.write(0);
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		Ok(vec![0]),
		"{version}: first read"
	);
	let asked = fixture.asks().await;
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		Ok(vec![0]),
		"{version}: asked again"
	);
	assert!(
		fixture.asks().await > asked,
		"{version}: a zero max age asks every time"
	);

	fixture.write(1);
	kio::clock::sleep(Duration::from_millis(100)).await;
	let cold = read(read_, &fixture.cold, 0).await;
	assert_ne!(cold, Ok(vec![0]), "{version}: the publisher no longer serves it");
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		cold,
		"{version}: the cache changed the answer"
	);
}

#[kio::test]
async fn an_expired_fetch_asks_upstream() {
	each(Read::Fetch, expired).await;
}

#[kio::test]
async fn an_expired_range_asks_upstream() {
	each(Read::Range, expired).await;
}

/// A relay fed live learns of each successor from its feed, so it serves the current group from
/// cache under a max age of zero without asking upstream, however long it has held it.
async fn live(read_: Read, version: Version) {
	let fixture = Fixture::new(version, Duration::ZERO).await;
	fixture.write(0);
	let mut live = kio::clock::timeout(
		TIMEOUT,
		fixture.warm.track("video").unwrap().subscribe(Subscription::default()),
	)
	.await
	.expect("subscribe timed out")
	.expect("subscribe");
	let group = kio::clock::timeout(TIMEOUT, live.recv_group())
		.await
		.expect("read timed out")
		.expect("recv_group")
		.expect("a group");
	assert_eq!(group.start, 0, "{version}");
	let asked = fixture.asks().await;

	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(
		read(read_, &fixture.warm, 0).await,
		Ok(vec![0]),
		"{version}: the current group"
	);
	assert_eq!(fixture.asks().await, asked, "{version}: a live feed asks nothing");
}

#[kio::test]
async fn a_live_relay_fetches_the_current_group_without_asking() {
	each(Read::Fetch, live).await;
}

#[kio::test]
async fn a_live_relay_reads_a_range_of_the_current_group_without_asking() {
	each(Read::Range, live).await;
}

/// How long the relays below hold groups fresh for.
const MAX_AGE: Duration = Duration::from_secs(10);

/// When the publisher moves past group 0, which it then serves for [`MAX_AGE`] more.
const MOVED_ON: Duration = Duration::from_secs(5);

/// What the relays below learn of the groups after group 0.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Feed {
	/// Nothing: their copies of group 0 expire by their arrival, sooner than the publisher's.
	Idle,
	/// It resumed past group 1, which they never held, at group 2: a successor to group 0 that
	/// does not say when it was superseded.
	Resumed,
}

/// A viewer behind the warm relay refetches group 0 at `at`, over links `latency` long each way,
/// by every one of `reads` at once.
///
/// Whatever the relays' feed told them, it is no proof the publisher stopped serving group 0:
/// they serve their copies while fresh and ask upstream after, never answering for the publisher
/// that the group is gone.
async fn refetched(version: Version, feed: Feed, reads: &[Read], at: Duration, latency: Duration) {
	let fixture = Fixture::new(version, MAX_AGE).await;
	let (_, [_, warm, _], [counted, uncounted]) = &fixture._held;
	let viewer = origin(4);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(warm.consume().with_hidden(true));
	options.client_subscribe = Some(viewer.clone());
	options.latency = latency;
	let _behind = connect_mock(options).await;
	counted.client_transport.set_latency(latency);
	uncounted.client_transport.set_latency(latency);
	let viewer = remote(&viewer).await;

	let began = kio::clock::now();
	fixture.write_whole(0);
	assert_eq!(
		read(Read::Range, &viewer, 0).await,
		Ok(vec![0]),
		"{version}: first read"
	);

	kio::clock::sleep_until(began.saturating_add(MOVED_ON)).await;
	fixture.write_whole(1);
	fixture.write_whole(2);
	if feed == Feed::Resumed {
		assert_eq!(
			read(Read::Range, &viewer, 2).await,
			Ok(vec![2]),
			"{version}: a later group"
		);
	}
	let asked = fixture.asks().await;

	kio::clock::sleep_until(began.saturating_add(at)).await;
	let (warm, cold) = futures_util::future::join(
		futures_util::future::join_all(reads.iter().map(|&kind| read(kind, &viewer, 0))),
		read(Read::Fetch, &fixture.cold, 0),
	)
	.await;
	// A range the publisher no longer serves ends empty where a fetch fails.
	let served = |read: Result<Vec<u64>, String>| read.is_ok_and(|groups| groups == [0]);
	let cold = served(cold);
	assert_eq!(
		cold,
		at < MOVED_ON + MAX_AGE,
		"{version}: the publisher serves it until its max age"
	);
	for (kind, warm) in reads.iter().zip(warm) {
		assert_eq!(served(warm), cold, "{version}: {kind:?} at {at:?} over {latency:?}");
	}
	// The viewer's own copy, the last to expire, arrived once its ask crossed both links and back.
	if feed == Feed::Idle && at > MAX_AGE + 4 * latency {
		assert!(
			fixture.asks().await > asked,
			"{version}: an expired copy asks upstream at {at:?} over {latency:?}"
		);
	}
}

/// Run [`refetched`] across the instants the copies of group 0 expire: the relays' own, by
/// [`MAX_AGE`] since each arrived, and the later one its publisher stops serving it.
async fn sweep(feed: Feed) {
	let mut failures = Vec::new();
	for version in versions() {
		for reads in [&[Read::Range][..], &[Read::Fetch], &[Read::Range, Read::Fetch]] {
			for at in [
				6_000, 9_999, 10_000, 10_001, 10_003, 10_070, 10_100, 12_000, 15_100, 16_000,
			] {
				for latency in [0, 1, 20] {
					let (at, latency) = (Duration::from_millis(at), Duration::from_millis(latency));
					let run = refetched(version, feed, reads, at, latency);
					if kio::clock::sim::spawn(run).await.is_err() {
						failures.push((version, reads, at, latency));
					}
				}
			}
		}
	}
	assert!(failures.is_empty(), "{feed:?} failed on {failures:?}");
}

#[kio::test]
async fn a_relay_refetches_an_expired_group_its_publisher_still_serves() {
	sweep(Feed::Idle).await;
}

#[kio::test]
async fn a_resumed_relay_serves_an_older_group_its_publisher_still_serves() {
	sweep(Feed::Resumed).await;
}
