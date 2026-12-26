#![cfg(feature = "async")]

//! How each reader's disposition record settles drops, skips, and evictions through a relay:
//! a publisher origin, a relay origin, and a viewer origin joined with lite sessions.

use crate::WithMax as _;
use moq_net::frame::Frame;
use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::track::{Info, Order, Range, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, origin, track};

use crate::support;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Groups 0 through 9 present one per second.
const GROUPS: u64 = 10;

/// Reaches groups 6 and up: group 5 ends at 6s, a full 3s behind the 9s edge.
const NARROW: Duration = Duration::from_millis(2500);

const LITE06: &str = "moq-lite-06";
const LITE07: &str = "moq-lite-07";

fn origin(hop: u64, pool: cache::Pool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = pool;
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A track in seconds with no publisher max age, so only a reader's budget skips its groups.
fn timed() -> Info {
	Info::default().with_timescale(Timescale::SECOND).with_max_age(None)
}

/// Group `key`, presented `key` seconds in.
fn at(key: u64) -> Timestamp {
	Timestamp::new(key, Timescale::SECOND).unwrap()
}

/// Write group `key` below the newest group or not, and finish it.
fn create(writer: &track::Requests, key: u64) {
	writer
		.create_group(Frame::new(at(key), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
}

/// Write group `key` past every group the track holds, and finish it.
fn write(source: &track::Producer, key: u64) {
	source
		.append_group(Frame::new(at(key), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
}

/// A publisher, a relay subscribing to it, and a viewer subscribing to the relay.
struct Chain {
	source: track::Producer,
	relay: origin::Producer,
	viewer: origin::Producer,
	/// The relay's session to the publisher: the client is the relay.
	upstream: MockPair,
	/// The viewer's session to the relay: the server is the relay.
	downstream: MockPair,
	_hold: Vec<Box<dyn std::any::Any>>,
}

impl Chain {
	/// Each hop's wire, and each origin's pool, publisher first.
	async fn new(versions: [&str; 2], pools: [cache::Pool; 3]) -> Self {
		Self::with_credit(versions, pools, None).await
	}

	/// [`Self::new`], with the publisher granted `credit` uni streams open toward the relay.
	async fn with_credit(versions: [&str; 2], pools: [cache::Pool; 3], credit: Option<usize>) -> Self {
		let [publisher, relay, viewer] = pools;
		let publisher = origin(1, publisher);
		let relay = origin(2, relay);
		let viewer = origin(3, viewer);
		let mut options = MockConnectOptions::new(versions[0].parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		options.transport.max_concurrent_uni_streams = credit;
		let upstream = connect_mock(options).await;
		let mut options = MockConnectOptions::new(versions[1].parse::<Version>().unwrap());
		options.server_publish = Some(relay.consume());
		options.client_subscribe = Some(viewer.clone());
		let downstream = connect_mock(options).await;
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let source = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		Self {
			source,
			relay,
			viewer,
			upstream,
			downstream,
			_hold: vec![Box::new(publisher), Box::new(broadcast)],
		}
	}

	/// Groups 0 through 9, one per second.
	fn populate(&self) {
		for key in 0..GROUPS {
			write(&self.source, key);
		}
	}

	/// The relay's SUBSCRIBE and FETCH streams to the publisher, by their stream types 2 and 3.
	fn asked_upstream(&self) -> (usize, usize) {
		asked(&self.upstream)
	}

	/// The SUBSCRIBE and FETCH streams on both hops.
	fn asked(&self) -> [(usize, usize); 2] {
		[asked(&self.upstream), asked(&self.downstream)]
	}

	async fn track(origin: &origin::Producer) -> track::Consumer {
		let remote = kio::clock::timeout(TIMEOUT, origin.consume().follow("live", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.unwrap()
			.expect("the broadcast resolves");
		remote.track("video").unwrap()
	}

	/// No session on either hop has closed.
	fn assert_open(&self, name: &str) {
		for (hop, pair) in [("upstream", &self.upstream), ("downstream", &self.downstream)] {
			assert_eq!(
				pair.client_transport.close_reason(),
				None,
				"{name}: the {hop} session closed"
			);
		}
	}

	/// Subscribe from the viewer.
	async fn subscribe(&self, subscription: Subscription) -> track::Subscriber {
		let track = Self::track(&self.viewer).await;
		kio::clock::timeout(TIMEOUT, track.subscribe(subscription))
			.await
			.expect("subscribe timeout")
			.unwrap()
	}

	/// Subscribe on the relay's own cache.
	async fn subscribe_relay(&self, subscription: Subscription) -> track::Subscriber {
		let track = Self::track(&self.relay).await;
		kio::clock::timeout(TIMEOUT, track.subscribe(subscription))
			.await
			.expect("subscribe timeout")
			.unwrap()
	}
}

/// The SUBSCRIBE and FETCH streams `pair`'s client opened, by their stream types 2 and 3.
fn asked(pair: &MockPair) -> (usize, usize) {
	let types = pair.client_transport.bidi_types();
	let count = |kind| types.iter().filter(|opened| **opened == kind).count();
	(count(2), count(3))
}

/// A reader of `ranges` under `budget`: a range from the oldest group takes every group still
/// within it, and a time start stays history (see [`crate::WithMax`]).
fn reading(budget: impl Into<Option<Duration>>, ranges: impl IntoIterator<Item = Range>) -> Subscription {
	Subscription::default().with_ranges(ranges).with_max(budget)
}

/// Every group `subscriber` receives until it goes quiet for a second, or ends.
async fn received(subscriber: &mut track::Subscriber) -> BTreeSet<u64> {
	let mut got = BTreeSet::new();
	while let Ok(group) = kio::clock::timeout(Duration::from_secs(1), subscriber.recv_group()).await {
		let Some(group) = group.expect("the reader runs on") else {
			break;
		};
		assert!(got.insert(group.start), "group {} delivered twice", group.start);
	}
	got
}

/// A pool with no byte target that keeps every group for good.
fn forever() -> cache::Pool {
	cache::Pool::unbounded()
}

/// A pool that reclaims what nobody touched for `expiry`.
fn expiring(expiry: Duration) -> cache::Pool {
	cache::Pool::new(cache::Config::default().with_expiry(expiry))
}

/// Only the publisher has seen this history when the readers join after expiry.
#[kio::test]
async fn publisher_skip_boundary_reaches_late_readers() {
	let pool = expiring(Duration::from_secs(1));
	let chain = Chain::new([LITE07, LITE07], [pool, forever(), forever()]).await;
	write(&chain.source, 0);
	write(&chain.source, 3);
	kio::clock::sleep(Duration::from_secs(3)).await;
	let history = reading(None, [support::keys(0..4)]);
	let direct = chain.source.subscribe(history.clone());
	let relayed = chain.subscribe(history).await;
	for mut reader in [direct.ordered(), relayed.ordered()] {
		let Some(track::Item::Gap { range, error, .. }) = reader.next_item().await.unwrap() else {
			panic!("the evicted group is missing");
		};
		assert_eq!(range, 0..1);
		assert!(matches!(error, moq_net::Error::Stream(moq_net::StreamError::NotFound)));
		assert_eq!(reader.next_group().await.unwrap().unwrap().start, 3);
		assert_eq!(reader.next_skip().await, Some(1..3));
	}
}

/// A group a relay evicted while its publisher still holds it is never reported dropped: a
/// new reader, a reader that widens its budget, and a reader still owed it each fill it by
/// range from the publisher.
#[kio::test]
async fn a_relay_eviction_is_filled_by_range_for_every_reader() {
	const EXPIRY: Duration = Duration::from_secs(10);
	kio::clock::timeout(TIMEOUT * 10, async {
		let chain = Chain::new([LITE07, LITE07], [forever(), expiring(EXPIRY), expiring(EXPIRY)]).await;
		chain.populate();

		// A reader with no budget warms the relay with every group, then leaves.
		let mut warm = chain.subscribe(reading(None, [Range::ALL])).await;
		assert_eq!(received(&mut warm).await, (0..GROUPS).collect());
		drop(warm);

		let mut widened = chain.subscribe(reading(NARROW, [Range::ALL])).await;
		assert_eq!(received(&mut widened).await, (6..GROUPS).collect());
		// Owed every group from 0, on the relay's own cache, and reading none of them yet.
		let mut owed = chain.subscribe_relay(reading(None, [support::keys(0..)])).await;

		// Nobody touches them, so the relay and the viewer reclaim all but the live edge. Every
		// group is stale by the wall clock now, so only a reader with no budget wants them.
		kio::clock::sleep(EXPIRY * 3).await;
		let (subscribes, _) = chain.asked_upstream();

		widened.update(reading(None, [Range::ALL])).unwrap();
		assert_eq!(received(&mut widened).await, (0..6).collect(), "the widened reader");

		let mut new = chain.subscribe(reading(None, [support::keys(1..4)])).await;
		assert_eq!(received(&mut new).await, (1..4).collect(), "the new reader");

		assert_eq!(received(&mut owed).await, (0..GROUPS).collect(), "the owed reader");
		let (filled, fetches) = chain.asked_upstream();
		assert!(
			filled > subscribes,
			"the relay filled what it evicted from the publisher"
		);
		assert_eq!(fetches, 0, "every fill rides a subscription");
	})
	.await
	.expect("timed out");
}

/// History the relay evicted is filled around the groups its publisher expired too: a
/// moq-transport publisher refuses a FETCH spanning one whole, so the relay asks no wider than
/// the skips between groups.
#[kio::test]
async fn a_relay_fills_what_its_publisher_still_holds() {
	const EXPIRY: Duration = Duration::from_secs(5);
	const CAPACITY: u64 = 8 * 1024;
	for version in ["moq-transport-18", "moq-transport-22", LITE07] {
		for order in [Order::Ascending, Order::Descending] {
			kio::clock::timeout(TIMEOUT * 30, async {
				// Room for a few groups.
				let small = cache::Pool::new(cache::Config::default().with_capacity(CAPACITY));
				let pools = [expiring(EXPIRY * 6), small, forever()];
				let chain = Chain::new([version, LITE07], pools).await;
				// Every other key, so the publisher skips the ones between.
				let mut live = chain.subscribe_relay(reading(None, [Range::ALL])).await;
				for key in (0..60).step_by(2) {
					write(&chain.source, key);
					assert_eq!(received(&mut live).await, [key].into(), "{version}: the live reader");
				}

				// The publisher expires what nobody reads there.
				for _ in 0..4 {
					let mut read = chain.source.subscribe(reading(None, [support::keys(10..18)]));
					assert_eq!(received(&mut read).await, [10, 12, 14, 16].into(), "{version}");
					kio::clock::sleep(EXPIRY * 4).await;
				}

				// The publisher holds the second half alone, and the relay only the live edge.
				let past = support::keys(0..18).with_order(order);
				let mut late = chain.subscribe_relay(reading(None, [past])).await;
				assert_eq!(
					received(&mut late).await,
					[10, 12, 14, 16].into(),
					"{version} {order:?}"
				);
			})
			.await
			.unwrap_or_else(|_| panic!("{version} {order:?}: timed out"));
		}
	}
}

/// What settles the run between group 0 and the far group in [`a_huge_run_settles_in_one_step`].
#[derive(Clone, Copy, Debug)]
enum Huge {
	/// The publisher never produces it, which its end names as one drop.
	Dropped,
	/// The publisher skips it.
	Skipped,
	/// Dropped, then forgotten by the relay and the viewer, so a later reader asks again.
	Forgotten,
}

/// A single run spanning 2^40 keys is settled by each cursor in one step, whether it is
/// dropped, skipped, or forgotten and judged again: every reader, narrow or wide, gets the
/// groups on either side and ends at once, on mock time, rather than walking the run.
#[kio::test]
async fn a_huge_run_settles_in_one_step() {
	const FAR: u64 = 1 << 40;
	const EXPIRY: Duration = Duration::from_secs(10);
	for huge in [Huge::Dropped, Huge::Skipped, Huge::Forgotten] {
		kio::clock::timeout(TIMEOUT * 10, async {
			let chain = Chain::new([LITE07, LITE07], [forever(), expiring(EXPIRY), expiring(EXPIRY)]).await;
			let everything = || reading(None, [support::keys(0..)]);
			let mut narrow = chain.subscribe(reading(NARROW, [support::keys(0..)])).await;
			let mut wide = chain.subscribe(everything()).await;
			write(&chain.source, 0);
			if let Huge::Skipped = huge {
				chain.source.requests().skip_groups(1..FAR);
			}
			// Presented at its key, as a lite-07 group starts at its first frame.
			write(&chain.source, FAR);
			let _finished = chain.source.clone().finish().unwrap();

			let started = kio::clock::now();
			for (name, reader) in [("narrow", &mut narrow), ("wide", &mut wide)] {
				assert_eq!(drain(reader).await, [0, FAR].into(), "{huge:?}: the {name} reader");
			}
			assert!(
				kio::clock::now() - started < Duration::from_secs(1),
				"{huge:?}: ended after {:?}",
				kio::clock::now() - started
			);

			if let Huge::Forgotten = huge {
				drop((narrow, wide));
				kio::clock::sleep(EXPIRY * 3).await;
				let (subscribes, _) = chain.asked_upstream();
				let started = kio::clock::now();
				let mut late = chain.subscribe(everything()).await;
				assert_eq!(drain(&mut late).await, [0, FAR].into(), "the later reader");
				assert!(
					kio::clock::now() - started < Duration::from_secs(1),
					"judged again after {:?}",
					kio::clock::now() - started
				);
				assert!(chain.asked_upstream().0 > subscribes, "the relay asked again");
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{huge:?}: timed out"));
	}
}

/// Every group `subscriber` receives until the track ends cleanly.
async fn drain(subscriber: &mut track::Subscriber) -> BTreeSet<u64> {
	let mut got = BTreeSet::new();
	while let Some(group) = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
		.await
		.expect("the reader stalled")
		.expect("the reader runs on")
	{
		assert!(got.insert(group.start), "group {} delivered twice", group.start);
	}
	got
}

/// A group the publisher reported dropped stays dropped on its subscription, but the stale
/// report was judged under that subscription's budget: the widened reader still gets the group,
/// which a request of the relay's own fetches from the publisher. A shrink sends no drops: what
/// an update narrows away is still there for a later reader. A lite-05/06 hop can't carry it:
/// its drops name sequence numbers, which key nothing in a copy.
#[kio::test]
async fn a_reported_drop_is_fetched_for_a_widened_reader() {
	reported_drop_through([LITE07, LITE07]).await;
}

async fn reported_drop_through(versions: [&str; 2]) {
	// Reaches groups 5 and up by media time.
	const B1: Duration = Duration::from_millis(3500);
	// Reaches every group, by media time and by the wall clock this test spends.
	const B2: Duration = Duration::from_secs(60);
	let name = format!("{} then {}", versions[0], versions[1]);
	kio::clock::timeout(TIMEOUT * 10, async {
		let chain = Chain::new(versions, [forever(), forever(), forever()]).await;
		// Held while group 7 may still be created below the newest group.
		let writer = chain.source.requests();
		for key in (0..GROUPS).filter(|key| *key != 7) {
			create(&writer, key);
		}
		let mut first = chain.subscribe(reading(B1, [Range::ALL])).await;
		assert_eq!(received(&mut first).await, [5, 6, 8, 9].into(), "{name}");

		// Group 7 lands once its successor is older than B1 by the wall clock, so the
		// publisher reports it stale under B1.
		kio::clock::sleep(B1 + Duration::from_secs(1)).await;
		create(&writer, 7);
		drop(writer);
		assert_eq!(received(&mut first).await, BTreeSet::new(), "{name}");

		// The widened reader still wants the stale group, which a request of its own fills
		// from upstream.
		let want: BTreeSet<u64> = (0..GROUPS).collect();
		// The join started at the oldest group, so widening takes back every group B1 expired.
		let widened: BTreeSet<u64> = (0..5).chain([7]).collect();
		first.update(reading(B2, [Range::ALL])).unwrap();
		assert_eq!(received(&mut first).await, widened, "{name}: the widened reader");
		let mut second = chain.subscribe(reading(B2, [Range::ALL])).await;
		assert_eq!(received(&mut second).await, want, "{name}: the later reader");

		let _finished = chain.source.clone().finish().unwrap();
		for (reader, which) in [(&mut first, "first"), (&mut second, "second")] {
			assert_eq!(drain(reader).await, BTreeSet::new(), "{name}: the {which} reader ends");
		}
		chain.assert_open(&name);
	})
	.await
	.unwrap_or_else(|_| panic!("{name}: timed out"));

	// The shrink reaches the publisher before any group it narrows away exists.
	kio::clock::timeout(TIMEOUT * 10, async {
		let chain = Chain::new(versions, [forever(), forever(), forever()]).await;
		let mut shrunk = chain.subscribe(reading(None, [support::keys(0..)])).await;
		shrunk.update(reading(None, [support::keys(8..)])).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		chain.populate();
		assert_eq!(received(&mut shrunk).await, [8, 9].into(), "{name}: the shrunk reader");

		let mut later = chain.subscribe(reading(None, [support::keys(0..)])).await;
		assert_eq!(
			received(&mut later).await,
			(0..GROUPS).collect(),
			"{name}: the later reader"
		);
		chain.assert_open(&name);
	})
	.await
	.unwrap_or_else(|_| panic!("{name}: shrink timed out"));
}

/// An origin's own eviction and retention expiry of a group it still owed a subscriber is a
/// final drop (EVICTED, not OLD), which the relay forwards as it is: the viewer's reader settles
/// on it and ends at once, and neither a widening update nor a later reader reopens it, so
/// nothing asks for the group again on either hop.
#[kio::test]
async fn an_origin_eviction_drop_is_forwarded_final() {
	const EXPIRY: Duration = Duration::from_secs(10);
	const PAYLOAD: usize = 16 * 1024;
	for expiry in [true, false] {
		kio::clock::timeout(TIMEOUT * 10, async {
			let pool = match expiry {
				true => expiring(EXPIRY),
				false => cache::Pool::new(cache::Config::default().with_capacity(4 * PAYLOAD as u64)),
			};
			// One stream of credit past the Announce Stream: group 0's, held from the
			// relay, so the rest queue.
			let chain = Chain::with_credit([LITE07, LITE07], [pool, forever(), forever()], Some(2)).await;
			let mut reader = chain.subscribe(reading(None, [support::keys(0..)])).await;
			chain.upstream.server_transport.hold_unis();
			let write = |key: u64| {
				let group = chain
					.source
					.append_group(Frame::new(
						Timestamp::from_millis(key * 1000).unwrap(),
						vec![0u8; PAYLOAD],
					))
					.unwrap();
				group.finish().unwrap();
			};
			for key in 0..4 {
				write(key);
			}
			let last = match expiry {
				// Nobody reads the queued groups, so the origin reclaims all but the newest.
				true => {
					kio::clock::sleep(EXPIRY * 3).await;
					3
				}
				// The newer groups push the queued ones out.
				false => {
					for key in 4..8 {
						write(key);
					}
					7
				}
			};
			chain.upstream.server_transport.release_unis();
			let got = received(&mut reader).await;
			assert!(got.contains(&last), "expiry={expiry}: {got:?}");
			assert!(got.len() <= last as usize, "expiry={expiry}: nothing evicted: {got:?}");
			let finished = chain.source.clone().finish().unwrap();
			let started = kio::clock::now();
			assert_eq!(drain(&mut reader).await, BTreeSet::new(), "expiry={expiry}");
			assert!(
				kio::clock::now() - started < Duration::from_secs(1),
				"expiry={expiry}: the evicted groups held the end for {:?}",
				kio::clock::now() - started
			);

			// A later reader may subscribe afresh once the finished track's copies are gone,
			// so only the update is held to asking nothing again.
			let mut later = chain.subscribe(reading(None, [support::keys(0..)])).await;
			assert_eq!(drain(&mut later).await, got, "expiry={expiry}: the later reader");
			let asked = chain.asked();
			reader
				.update(reading(Duration::from_secs(3600), [support::keys(0..)]))
				.unwrap();
			assert_eq!(
				drain(&mut reader).await,
				BTreeSet::new(),
				"expiry={expiry}: the updated reader"
			);
			assert_eq!(
				chain.asked(),
				asked,
				"expiry={expiry}: an evicted group was asked again"
			);
			drop(finished);
		})
		.await
		.unwrap_or_else(|_| panic!("expiry={expiry}: timed out"));
	}
}

/// A group the publisher's origin reclaimed before it was sent reaches an ordered reader on
/// the far side of a relay as a gap, so the groups it receives plus the spans it is told of
/// cover every group written, with nothing held waiting for one that will not come.
#[kio::test]
async fn an_ordered_reader_is_told_of_every_group_the_origin_evicted() {
	const EXPIRY: Duration = Duration::from_secs(10);
	const PAYLOAD: usize = 16 * 1024;
	const WRITTEN: u64 = 4;
	for versions in [[LITE07, LITE07], [LITE06, LITE06]] {
		kio::clock::timeout(TIMEOUT * 10, async {
			// One stream of credit past the Announce Stream that lite-07 holds, taken by whichever
			// group the origin serves first and held from the relay, so the rest queue. On
			// lite-06 the relay reads the evicted groups as superseded, under no budget.
			let credit = 2;
			let chain = Chain::with_credit(versions, [expiring(EXPIRY), forever(), forever()], Some(credit)).await;
			// A budget bounds the wait on a group a hop judged stale; none would fill it instead.
			let mut reader = chain
				.subscribe(reading(Duration::from_secs(3600), [support::keys(0..)]))
				.await
				.ordered();
			chain.upstream.server_transport.hold_unis();
			for key in 0..WRITTEN {
				let group = chain
					.source
					.append_group(Frame::new(
						Timestamp::from_millis(key * 1000).unwrap(),
						vec![0u8; PAYLOAD],
					))
					.unwrap();
				group.finish().unwrap();
			}
			// Nobody reads the queued groups, so the origin reclaims all but the newest.
			kio::clock::sleep(EXPIRY * 3).await;
			chain.upstream.server_transport.release_unis();
			let finished = chain.source.clone().finish().unwrap();

			let mut got = BTreeSet::new();
			let mut told = BTreeSet::new();
			while let Some(item) = kio::clock::timeout(TIMEOUT, reader.next_item())
				.await
				.expect("the reader stalled on a group that will not come")
				.expect("the reader runs on")
			{
				match item {
					track::Item::Group(group) => assert!(got.insert(group.start), "group {} twice", group.start),
					track::Item::Gap { range, .. } => {
						for key in range {
							assert!(told.insert(key), "group {key} reported twice");
						}
					}
					_ => panic!("unexpected item"),
				}
			}
			assert!(got.is_disjoint(&told), "{versions:?}: {got:?} also reported {told:?}");
			assert!(
				got.contains(&(WRITTEN - 1)),
				"{versions:?}: the newest is delivered: {got:?}"
			);
			assert_eq!(
				got.union(&told).copied().collect::<Vec<_>>(),
				(0..WRITTEN).collect::<Vec<_>>(),
				"{versions:?}: delivered {got:?} and reported {told:?}"
			);
			drop(finished);
		})
		.await
		.unwrap_or_else(|_| panic!("{versions:?}: timed out"));
	}
}

/// A run dropped before the track's first group is settled through a relay for a later
/// reader whose range covers it: the reader gets the group after it and ends, as one reading the
/// relay's own cache does.
#[kio::test]
async fn a_run_dropped_before_the_first_group_settles_a_later_range() {
	let chain = Chain::new([LITE07, LITE07], [forever(), forever(), forever()]).await;
	let mut reader = chain.subscribe(reading(None, [support::keys(0..)])).await;
	for key in 0..2 {
		let group = chain.source.append_group(Frame::new(at(key), &b"x"[..])).unwrap();
		group.abort();
	}
	write(&chain.source, 2);
	assert_eq!(received(&mut reader).await, [2].into());

	let mut viewer = chain.subscribe(reading(None, [support::keys(0..3)])).await;
	assert_eq!(drain(&mut viewer).await, [2].into(), "on the viewer");
	let mut relayed = chain.subscribe_relay(reading(None, [support::keys(0..3)])).await;
	assert_eq!(drain(&mut relayed).await, [2].into(), "on the relay");
}

/// Under pool pressure on the relay, a reader folds the runs its record holds into its floor
/// and reads on, whether they are drops no budget changes or lite-07 stale reports: every
/// report is final.
#[kio::test]
async fn relay_pool_pressure_folds_every_reported_run() {
	/// The relay's readers each record this many disjoint dropped runs.
	const RUNS: u64 = 200;
	/// The groups that land on the relay one by one once its pool shrinks: enough to leave the
	/// records a debt. A reader with a debt gives up a group evicted before it took it, so each
	/// reader takes each group as it lands.
	const BURST: u64 = 100;
	// Wider than every group written, one per second, so only the wall clock makes one stale.
	let budget = Duration::from_secs(4 * RUNS);
	for stale in [false, true] {
		kio::clock::timeout(TIMEOUT * 10 + budget * 2, async {
			let pool = cache::Pool::new(cache::Config::default().with_expiry(None));
			let chain = Chain::new([LITE07, LITE07], [forever(), pool.clone(), forever()]).await;
			let mut local = chain.subscribe_relay(reading(budget, [Range::ALL])).await;
			let mut remote = chain.subscribe(reading(budget, [Range::ALL])).await;
			// Held while the even keys may still be created below the odd ones.
			let writer = chain.source.requests();
			let odd = write_odd(&writer, RUNS);
			for (reader, name) in [(&mut local, "local"), (&mut remote, "remote")] {
				assert_eq!(received(reader).await, odd, "stale={stale}: the {name} reader");
			}
			settle_even(&writer, RUNS, stale.then_some(budget * 2)).await;
			drop(writer);
			for (reader, name) in [(&mut local, "local"), (&mut remote, "remote")] {
				assert_eq!(
					received(reader).await,
					BTreeSet::new(),
					"stale={stale}: the {name} reader"
				);
			}

			// The pool shrinks, and a burst of groups accrues the relay's debt: its own groups
			// and drop set go first, then its readers' records. Each reader takes each group as
			// it lands, since the relay evicts what a reader leaves behind once it ages.
			pool.resize(4 * 1024);
			let mut read = [0, 0];
			let mut ended = [None, None];
			for key in 2 * RUNS..2 * RUNS + BURST {
				write(&chain.source, key);
				for (index, reader) in [&mut local, &mut remote].into_iter().enumerate() {
					if ended[index].is_some() {
						continue;
					}
					match kio::clock::timeout(Duration::from_secs(1), reader.recv_group()).await {
						Ok(Ok(Some(_))) => read[index] += 1,
						Ok(Ok(None)) => panic!("stale={stale}: reader {index} ended cleanly"),
						Ok(Err(err)) => ended[index] = Some(err),
						Err(_) => {}
					}
				}
			}
			assert!(
				ended.iter().all(Option::is_none),
				"stale={stale}: the runs fold: {ended:?}"
			);
			// Under this much pressure the relay may evict a burst group before serving it, so
			// only the local reader's count is exact.
			assert_eq!(read[0], BURST, "stale={stale}: the local reader reads on");
			assert!(read[1] > 0, "stale={stale}: the remote reader reads on");
			chain.assert_open(&format!("stale={stale}"));
		})
		.await
		.unwrap_or_else(|_| panic!("stale={stale}: timed out"));
	}
}

/// Write the odd keys below `2 * runs`, presented a millisecond apart so only the wall
/// clock makes one stale, and return them.
fn write_odd(writer: &track::Requests, runs: u64) -> BTreeSet<u64> {
	for run in 0..runs {
		create(writer, 2 * run + 1);
	}
	(0..runs).map(|run| 2 * run + 1).collect()
}

/// Settle the even keys below `2 * runs` as disjoint runs. With `stale`, each group lands
/// that long after its successor, so a reader with a shorter budget drops it as stale; without,
/// each is aborted, a drop no budget changes.
async fn settle_even(writer: &track::Requests, runs: u64, stale: Option<Duration>) {
	match stale {
		Some(late) => {
			kio::clock::sleep(late).await;
			for run in 0..runs {
				create(writer, 2 * run);
			}
		}
		None => {
			for run in 0..runs {
				let group = writer.create_group(Frame::new(at(2 * run), &b"x"[..])).unwrap();
				group.abort();
			}
		}
	}
}

/// A viewer's live join placed at the track's first group learns the skip below it, though the
/// relay learns that skip only after serving the group: a skip rides the subscribe stream and a
/// group its own, so either may land first. The viewer tells the track's first group by it.
#[kio::test]
async fn a_skip_below_the_first_group_learned_after_the_join_reaches_the_viewer() {
	let chain = Chain::new([LITE07, LITE07], [forever(), forever(), forever()]).await;
	let mut viewer = chain.subscribe(Subscription::default()).await;
	let writer = chain.source.requests();
	create(&writer, 5);
	assert_eq!(received(&mut viewer).await, [5].into());
	assert!(!viewer.is_skipped(0..5), "nothing declared the skip yet");
	writer.skip_groups(0..5);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(viewer.is_skipped(0..5), "the viewer learned the skip");
	chain.assert_open("late skip");
}

/// A relay whose pool has no room still carries the open live group whole. A lite-06 hop has no
/// request for part of a group, so a front frame shed before the viewer's session took it is
/// gone for good, and an idle publisher sends the viewer nothing else.
#[kio::test]
async fn a_relay_without_cache_room_carries_the_open_group() {
	const FRAMES: u64 = 8;
	const PAYLOAD: usize = 4 * 1024;
	for version in [LITE06, LITE07, "moq-transport-18"] {
		let pool = cache::Pool::new(cache::Config::default().with_capacity(0));
		let chain = Chain::new([version, version], [forever(), pool, forever()]).await;
		let frame = |index: u64| {
			let at = Timestamp::from_millis(index * 10).unwrap();
			Frame::new(at, vec![index as u8; PAYLOAD])
		};
		// Written before the viewer joins, so the relay receives every frame at once.
		let mut open = chain.source.append_group(frame(0)).unwrap();
		for index in 1..FRAMES {
			open.write_frame(frame(index)).unwrap();
		}
		let mut reader = chain.subscribe(Subscription::default()).await;
		let mut group = kio::clock::timeout(TIMEOUT, reader.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{version}: the open group never arrived"))
			.unwrap()
			.expect("the track is live");
		for index in 0..=FRAMES {
			if index == FRAMES {
				// The group carries on once the viewer caught up.
				open.write_frame(frame(index)).unwrap();
			}
			let read = kio::clock::timeout(TIMEOUT, group.read_frame())
				.await
				.unwrap_or_else(|_| panic!("{version}: frame {index} never arrived"))
				.unwrap_or_else(|err| panic!("{version}: frame {index}: {err}"))
				.expect("the group is open");
			assert_eq!(
				read.payload[..],
				vec![index as u8; PAYLOAD][..],
				"{version}: frame {index}"
			);
		}
		chain.assert_open(version);
	}
}
