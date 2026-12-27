#![cfg(feature = "async")]

//! A relay a narrow reader warmed serves a newcomer with a wider max age the groups a cold
//! relay would: the widened SUBSCRIBE_UPDATE has the publisher re-offer the cached groups
//! it skipped as stale, below where the copy started.
//!
//! While live, lite-06 relies on that re-offer alone: its FETCH carries no max age, so a reader asks no
//! fills below the start the publisher resolved from the budget.

use crate::{WithMax as _, support::keys};
use moq_net::frame::Frame;
use std::collections::BTreeSet;
use std::time::Duration;

use moq_net::track::{Info, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, origin, track};

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Groups 0 through 9 present one per second, so a budget picks how far back a reader reaches.
const GROUPS: u64 = 10;

/// Reaches groups 6 and up: group 5 ends at 6s, a full 3s behind the 9s edge.
const NARROW: Duration = Duration::from_millis(2500);

/// Reaches groups 2 and up.
const WIDE: Duration = Duration::from_millis(6500);

/// The wires whose publisher resolves the start from the budget. Lite-05 and moq-transport
/// start at the live edge, below which a reader fills only the floor its ranges name.
const VERSIONS: &[&str] = &["moq-lite-06", "moq-lite-07"];

/// The wire for the tests on one version: only lite-07 fills below the start, so only it can
/// pull a group twice.
const VERSION: &str = "moq-lite-07";

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A track in seconds with no publisher max age, so only a reader's budget skips its groups.
fn timed() -> Info {
	Info::default().with_timescale(Timescale::SECOND).with_max_age(None)
}

/// A publisher holding every group, a relay, and a viewer behind it.
struct Chain {
	source: track::Producer,
	viewer: origin::Producer,
	links: Vec<MockPair>,
	source_gate: kio::Producer<bool>,
	_hold: Vec<Box<dyn std::any::Any>>,
}

impl Chain {
	/// Without `relay`, the viewer reads the publisher directly.
	async fn new(version: &str, relay: bool) -> Self {
		let chain = Self::empty(version, relay).await;
		chain.populate();
		chain
	}

	async fn empty(version: &str, relay: bool) -> Self {
		Self::wired([version; 2], relay).await
	}

	/// Each hop's wire, publisher first.
	async fn wired(versions: [&str; 2], relay: bool) -> Self {
		Self::tracked(versions, relay, timed()).await
	}

	async fn tracked(versions: [&str; 2], relay: bool, info: Info) -> Self {
		let [version, downstream]: [Version; 2] = versions.map(|version| version.parse().unwrap());
		let publisher = origin(1);
		let relay = relay.then(|| origin(2));
		let viewer = origin(3);
		let mut links = Vec::new();
		let source_gate = kio::Producer::new(true);
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.as_ref().unwrap_or(&viewer).clone());
		options.server_gate = Some(source_gate.consume());
		links.push(connect_mock(options).await);
		if let Some(relay) = &relay {
			links.push(peer(downstream, relay, &viewer).await);
		}
		let broadcast = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let source = broadcast.broadcast().create_track("video", info).unwrap();
		broadcast.announce().unwrap();
		Self {
			source,
			viewer,
			links,
			source_gate,
			_hold: vec![Box::new(publisher), Box::new(relay), Box::new(broadcast)],
		}
	}

	fn populate(&self) {
		self.append(0..GROUPS);
	}

	fn append(&self, keys: std::ops::Range<u64>) {
		for key in keys {
			let group = self
				.source
				.append_group(Frame::new(Timestamp::new(key, Timescale::SECOND).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
	}

	/// The FETCH streams opened on any lite link, by their stream type 3.
	fn fetches(&self) -> usize {
		self.links
			.iter()
			.flat_map(|link| [link.client_transport.bidi_types(), link.server_transport.bidi_types()])
			.flatten()
			.filter(|kind| *kind == 3)
			.count()
	}

	/// Subscribe from the viewer with `budget`, reading from the oldest group still around.
	async fn subscribe(&self, budget: Duration) -> track::Subscriber {
		self.read(Subscription::default().with_ranges([Range::ALL]).with_max(budget))
			.await
	}

	async fn read(&self, subscription: Subscription) -> track::Subscriber {
		let consumer = self.viewer.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		remote.track("video").unwrap().subscribe(subscription).await.unwrap()
	}
}

/// Every group `subscriber` receives until it goes quiet.
async fn received(subscriber: &mut track::Subscriber) -> BTreeSet<u64> {
	let mut got = BTreeSet::new();
	while let Ok(group) = kio::clock::timeout(Duration::from_secs(1), subscriber.recv_group()).await {
		let group = group.unwrap().expect("the track is live");
		assert!(got.insert(group.start), "group {} delivered twice", group.start);
	}
	got
}

/// A fresh reader asks no fill for the history below where its feed starts, through a relay
/// or not: below a start resolved from a budget no tighter than its own, every group is
/// stale by its media time, and below a live edge start it names no floor under, none was
/// asked for.
#[kio::test]
async fn a_fresh_reader_fills_nothing_below_its_start() {
	for (version, want) in [
		// Starts at the live edge.
		("moq-lite-04", GROUPS - 1..GROUPS),
		("moq-lite-05", GROUPS - 1..GROUPS),
		("moq-lite-06", 6..GROUPS),
		("moq-lite-07", 6..GROUPS),
		("moq-transport-18", GROUPS - 1..GROUPS),
		("moq-transport-22", GROUPS - 1..GROUPS),
	] {
		for relay in [false, true] {
			let chain = Chain::new(version, relay).await;
			let mut reader = kio::clock::timeout(TIMEOUT, chain.subscribe(NARROW)).await.unwrap();
			let got = kio::clock::timeout(TIMEOUT, received(&mut reader)).await.unwrap();
			assert_eq!(got, want.clone().collect(), "{version} relay={relay}");
			if version.starts_with("moq-lite") {
				assert_eq!(chain.fetches(), 0, "{version} relay={relay}: fetched below the start");
			}
		}
	}
}

/// A live probe that discovers the recording ended must not pin a new history
/// reader to the same last group. The feed has ended, so only a fill can go back.
#[kio::test]
async fn history_after_a_finished_live_join_reads_from_the_start() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18", "moq-transport-22"] {
		for relay in [false, true] {
			let chain = Chain::new(version, relay).await;
			let _finished = chain.source.clone().finish().unwrap();
			let mut probe = chain.read(Subscription::default()).await.ordered();
			assert_eq!(probe.answered().await.unwrap().unwrap().group, GROUPS - 1);
			assert_eq!(probe.finished().await.unwrap().group, GROUPS);
			drop(probe);
			let mut history = chain
				.read(Subscription::default().with_ranges([Range::ALL]))
				.await
				.ordered();
			let mut keys = Vec::new();
			while let Some(mut group) = history.next_group().await.unwrap() {
				keys.push(group.start);
				assert!(group.read_frame().await.unwrap().is_some());
				assert!(group.read_frame().await.unwrap().is_none());
			}
			assert_eq!(keys, (0..GROUPS).collect::<Vec<_>>(), "{version} relay={relay}");
		}
	}
}

/// Tighten while no start is selectable, then ask for a budget between the old and
/// selected ones: the copy leaves the history below its start fillable rather than giving
/// it up. Lite-07 asks for it as a range on the subscription the publisher's re-offer
/// serves too, so only the groups the reader gets tell the two apart from a give-up.
#[kio::test]
async fn a_tightened_start_leaves_history_fillable_by_an_intermediate_reader() {
	for relay in [false, true] {
		let chain = Chain::empty(VERSION, relay).await;
		let mut first = chain.subscribe(WIDE).await;
		let mut source = chain.source.clone();
		while source.subscription_changed().await.unwrap().is_none() {}
		first
			.update(Subscription::default().with_ranges([Range::ALL]).with_max(NARROW))
			.unwrap();
		let narrowed = |s: &Subscription| {
			(s.ranges.iter()).all(|range| matches!(range.start, Start::Live { max: Some(max), .. } if max == NARROW))
		};
		while !source
			.subscription_changed()
			.await
			.unwrap()
			.is_some_and(|s| narrowed(&s))
		{}
		chain.populate();
		assert_eq!(received(&mut first).await, (6..GROUPS).collect());

		*chain.source_gate.write().ok().unwrap() = false;
		let mut intermediate = chain.subscribe(Duration::from_millis(4500)).await;
		// Drive the reader's miss walk too, with the upstream deliberately parked.
		let reading = kio::clock::sim::spawn(async move {
			let mut got = BTreeSet::new();
			while got.len() < 6 {
				got.insert(intermediate.recv_group().await.unwrap().unwrap().start);
			}
			got
		});
		*chain.source_gate.write().ok().unwrap() = true;
		let got = kio::clock::timeout(TIMEOUT, reading)
			.await
			.expect("the history below the start is fillable");
		assert_eq!(got.unwrap(), (4..GROUPS).collect(), "relay={relay}");
		assert_eq!(chain.fetches(), 0, "relay={relay}: the history rides the subscription");
	}
}

/// What the subscriber reads after widening its own max age, through a relay or not.
#[kio::test]
async fn a_widened_reader_gets_what_was_skipped() {
	for &version in VERSIONS {
		for relay in [false, true] {
			let chain = Chain::new(version, relay).await;
			let mut reader = kio::clock::timeout(TIMEOUT, chain.subscribe(NARROW)).await.unwrap();
			let first = kio::clock::timeout(TIMEOUT, received(&mut reader)).await.unwrap();
			assert_eq!(first, (6..GROUPS).collect(), "{version} relay={relay}");

			let wide = Subscription::default().with_ranges([Range::ALL]).with_max(WIDE);
			reader.update(wide).unwrap();
			let widened = kio::clock::timeout(TIMEOUT, received(&mut reader)).await.unwrap();
			assert_eq!(
				widened,
				(2..6).collect(),
				"{version} relay={relay}: only what was skipped"
			);
		}
	}
}

/// Drive each pending read before releasing the next Group Stream. Simulated time advances
/// only when all tasks have parked, well within the recovery grace.
async fn drain(reader: &mut track::Subscriber, got: &mut BTreeSet<u64>) {
	while let Ok(group) = kio::clock::timeout(Duration::from_millis(1), reader.recv_group()).await {
		let Some(group) = group.unwrap() else { break };
		assert!(got.insert(group.start), "duplicate group {}", group.start);
	}
}

/// The end bounds what is delivered, not what ages it: the budget still reaches back from group 9.
#[kio::test]
async fn a_bounded_live_join_expires_against_newer_groups_beyond_its_end() {
	let chain = Chain::new(VERSION, false).await;
	let mut live = chain.subscribe(NARROW).await;
	assert_eq!(received(&mut live).await, (6..GROUPS).collect());
	let mut bounded = chain
		.read(Subscription::default().with_ranges([keys(..=7)]).with_max(NARROW))
		.await;
	let mut got = BTreeSet::new();
	drain(&mut bounded, &mut got).await;
	assert_eq!(got, (6..8).collect());
	assert!(bounded.recv_group().await.unwrap().is_none());
}

#[kio::test]
async fn shared_recovery_lands_one_group_at_a_time() {
	for history in [false, true] {
		for reversed in [false, true] {
			let chain = Chain::new(VERSION, false).await;
			let range = if history {
				Range::ALL.with_end(GROUPS - 1)
			} else {
				Range::ALL
			};
			let mut first = chain.subscribe(NARROW).await;
			assert_eq!(received(&mut first).await, (6..GROUPS).collect());
			let wire = &chain.links[0].server_transport;
			wire.hold_unis();
			first
				.update(
					Subscription::default()
						.with_ranges([range])
						.with_max(Duration::from_millis(4500)),
				)
				.unwrap();
			let mut got = BTreeSet::new();
			drain(&mut first, &mut got).await;
			assert!(wire.held_unis() > 0);
			let mut other = if history {
				chain.read(Subscription::default().with_ranges([keys(0..6)])).await
			} else {
				chain.subscribe(WIDE).await
			};
			let mut shared = BTreeSet::new();
			drain(&mut other, &mut shared).await;
			while wire.held_unis() > 0 {
				if reversed {
					wire.release_newest_uni();
				} else {
					wire.release_oldest_uni();
				}
				drain(&mut first, &mut got).await;
				drain(&mut other, &mut shared).await;
			}
			wire.release_unis();
			assert_eq!(got, (4..6).collect(), "history={history}, reversed={reversed}");
			assert_eq!(
				shared,
				if history {
					(0..6).collect()
				} else {
					(2..GROUPS).collect()
				}
			);
		}
	}
}

/// How [`a_live_reader_sharing_a_cold_copy_with_history_gets_only_fresh_groups`] ends each group.
#[derive(Clone, Copy, Debug)]
enum End {
	/// Where the next one starts.
	Next,
	/// Shortly after its frame.
	Short,
	/// Without saying.
	Unsaid,
}

/// A live reader sharing a cold copy with a reader of all history gets only the groups within
/// its max age of the largest its upstream reported, however the older ones land: each is the
/// newest held when it lands oldest first. One that does not say where it ends is delivered
/// rather than held for a successor to say.
#[kio::test]
async fn a_live_reader_sharing_a_cold_copy_with_history_gets_only_fresh_groups() {
	const STARTS: [u64; 5] = [0, 1000, 2000, 3000, 4000];
	for end in [End::Next, End::Short, End::Unsaid] {
		for relay in [false, true] {
			for burst in [false, true] {
				for live_first in [false, true] {
					let case = format!("{end:?}, relay={relay}, burst={burst}, live_first={live_first}");
					let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
					let chain = Chain::tracked([VERSION; 2], relay, info).await;
					for start in STARTS {
						let frame = Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]);
						let group = chain.source.append_group(frame).unwrap();
						match end {
							End::Next => group.finish_at(start + 1000).unwrap(),
							End::Short => group.finish_at(start + 10).unwrap(),
							End::Unsaid => group.finish().unwrap(),
						};
					}
					let wire = &chain.links[0].server_transport;
					// The sessions' own streams go through first.
					kio::clock::sleep(Duration::from_secs(1)).await;
					wire.hold_unis();
					let history = Subscription::default().with_ranges([Range::ALL.with_order(track::Order::Ascending)]);
					let live = history.clone().with_max(Duration::from_millis(1500));
					let (mut live, mut history) = match live_first {
						true => {
							let live = chain.read(live).await;
							(live, chain.read(history).await)
						}
						false => {
							let history = chain.read(history).await;
							(chain.read(live).await, history)
						}
					};
					let (mut fresh, mut all) = (BTreeSet::new(), BTreeSet::new());
					drain(&mut live, &mut fresh).await;
					drain(&mut history, &mut all).await;
					while !burst && wire.held_unis() > 0 {
						wire.release_oldest_uni();
						drain(&mut live, &mut fresh).await;
						drain(&mut history, &mut all).await;
					}
					wire.release_unis();
					fresh.append(&mut received(&mut live).await);
					all.append(&mut received(&mut history).await);
					let want: BTreeSet<u64> = match end {
						End::Short => [3000, 4000].into(),
						// History lands first, one group at a time, and none waits for the next to bound it.
						End::Unsaid if !burst && !live_first => STARTS.into(),
						End::Next | End::Unsaid => [2000, 3000, 4000].into(),
					};
					assert_eq!(fresh, want, "{case}: live");
					assert_eq!(all, STARTS.into(), "{case}: history");
				}
			}
		}
	}
}

#[kio::test]
async fn a_warm_relay_serves_a_wider_newcomer_what_a_cold_one_would() {
	// Groups land on a lite-07 copy at their media time and on a lite-06 one as they arrive.
	let mixed = ["moq-lite-06", VERSION];
	for versions in VERSIONS.iter().map(|&version| [version; 2]).chain([mixed]) {
		let version = versions.join(" then ");
		let chain = async || {
			let chain = Chain::wired(versions, true).await;
			chain.populate();
			chain
		};
		let cold = chain().await;
		let mut wide = kio::clock::timeout(TIMEOUT, cold.subscribe(WIDE)).await.unwrap();
		let want = kio::clock::timeout(TIMEOUT, received(&mut wide)).await.unwrap();
		assert_eq!(want, (2..GROUPS).collect(), "{version}: cold");

		let warm = chain().await;
		let mut narrow = kio::clock::timeout(TIMEOUT, warm.subscribe(NARROW)).await.unwrap();
		let first = kio::clock::timeout(TIMEOUT, received(&mut narrow)).await.unwrap();
		assert_eq!(
			first,
			(6..GROUPS).collect(),
			"{version}: the narrow reader warms the relay"
		);

		// The widened max age lowers the start the publisher resolved, and its re-offer
		// serves what lies between.
		let mut wide = kio::clock::timeout(TIMEOUT, warm.subscribe(WIDE)).await.unwrap();
		let got = kio::clock::timeout(TIMEOUT, received(&mut wide)).await.unwrap();
		assert_eq!(got, want, "{version}: warm");
		// Lite-07's copy keeps the publisher's media time, so the narrow reader finds the
		// re-offered groups stale and takes none of them. A lite-06 copy carries none and ages a
		// group by when it arrived, which was just now.
		let late = kio::clock::timeout(TIMEOUT, received(&mut narrow)).await.unwrap();
		let expected = match versions[0] {
			VERSION => BTreeSet::new(),
			_ => (2..6).collect(),
		};
		assert_eq!(late, expected, "{version}: what the narrow reader takes late");

		// A newcomer after the re-offer landed reads what a cold relay gives it too.
		let mut after = kio::clock::timeout(TIMEOUT, warm.subscribe(WIDE)).await.unwrap();
		let got = kio::clock::timeout(TIMEOUT, received(&mut after)).await.unwrap();
		assert_eq!(got, want, "{version}: a later newcomer");
	}
}

/// A lite-06 upstream starts at the oldest group its max age leaves and names none below it, so a
/// relay reports its viewers a lower start. A viewer reading in order still waits on nothing below
/// the first group it wants, whether the publisher left those out as stale or never held them.
#[kio::test]
async fn an_ordered_viewer_behind_a_lite_06_upstream_waits_on_nothing_below_its_first_group() {
	for (held, budget, want) in [
		(0..GROUPS, NARROW, 6),
		(0..GROUPS, WIDE, 2),
		(4..GROUPS, NARROW, 6),
		(4..GROUPS, WIDE, 4),
	] {
		let case = format!("{held:?} under {budget:?}");
		let chain = Chain::wired(["moq-lite-06", VERSION], true).await;
		chain.append(held);
		let ordered = Range::ALL.with_order(track::Order::Ascending);
		let joining = Subscription::default().with_ranges([ordered]).with_max(budget);
		let joined = moq_net::clock::Instant::now();
		let mut reader = chain.read(joining).await.ordered();
		for want in want..GROUPS {
			let group = kio::clock::timeout(TIMEOUT, reader.next_group())
				.await
				.expect("a group");
			assert_eq!(group.unwrap().expect("the track is live").start, want, "{case}");
		}
		assert_eq!(
			joined.elapsed(),
			Duration::ZERO,
			"{case}: waited on a group nobody sends"
		);
	}
}

/// A reader joining with the max age the relay already asks for changes nothing upstream.
#[kio::test]
async fn the_same_max_age_sends_no_update() {
	let mut chain = Chain::new(VERSION, true).await;
	let mut narrow = kio::clock::timeout(TIMEOUT, chain.subscribe(NARROW)).await.unwrap();
	kio::clock::timeout(TIMEOUT, received(&mut narrow)).await.unwrap();
	while kio::clock::timeout(Duration::from_secs(1), chain.source.subscription_changed())
		.await
		.is_ok()
	{}

	let mut same = kio::clock::timeout(TIMEOUT, chain.subscribe(NARROW)).await.unwrap();
	assert_eq!(
		kio::clock::timeout(TIMEOUT, received(&mut same)).await.unwrap(),
		(6..GROUPS).collect()
	);
	let changed = kio::clock::timeout(Duration::from_secs(1), chain.source.subscription_changed()).await;
	assert!(changed.is_err(), "the publisher saw {changed:?}");
}

/// The groups `registry`'s sessions sent as publisher.
fn sent_groups(registry: &moq_net::stats::Registry) -> u64 {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
		.map(|(_, _, traffic)| traffic.groups)
		.sum()
}

/// Only the newcomer that widens the relay's max age pulls a re-offer upstream; the ones
/// after it are served from what the relay cached, however many there are.
#[kio::test]
async fn wider_newcomers_after_the_first_pull_nothing_upstream() {
	let version: Version = VERSION.parse().unwrap();
	let publisher = origin(1);
	let relay = origin(2);
	// The publisher accepts the relay, so its session meters what goes upstream.
	let registry = moq_net::stats::Registry::new(Default::default());
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(relay.consume().with_hidden(true));
	options.client_subscribe = Some(relay.clone());
	options.server_publish = Some(publisher.consume().with_hidden(true));
	options.server_subscribe = Some(publisher.clone());
	options.server_stats = registry
		.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("upstream")))
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("")));
	let _upstream = connect_mock(options).await;
	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let source = broadcast.broadcast().create_track("video", timed()).unwrap();
	for key in 0..GROUPS {
		let group = source
			.append_group(Frame::new(Timestamp::new(key, Timescale::SECOND).unwrap(), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	broadcast.announce().unwrap();

	let mut links = Vec::new();
	let mut readers = Vec::new();
	let mut join = async |budget| {
		let viewer = origin(3);
		links.push(peer(version, &relay, &viewer).await);
		let consumer = viewer.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let subscription = Subscription::default().with_ranges([Range::ALL]).with_max(budget);
		let mut reader = remote.track("video").unwrap().subscribe(subscription).await.unwrap();
		let got = received(&mut reader).await;
		readers.push((viewer, reader));
		got
	};
	let narrow = kio::clock::timeout(TIMEOUT, join(NARROW)).await.unwrap();
	assert_eq!(narrow, (6..GROUPS).collect());
	let wide = kio::clock::timeout(TIMEOUT, join(WIDE)).await.unwrap();
	assert_eq!(wide, (2..GROUPS).collect());
	let widened = sent_groups(&registry);
	for newcomer in 0..3 {
		let got = kio::clock::timeout(TIMEOUT, join(WIDE)).await.unwrap();
		assert_eq!(got, wide, "newcomer {newcomer}");
	}
	assert_eq!(sent_groups(&registry), widened, "later newcomers pull nothing upstream");
}

/// A moq-transport viewer that joined live widens into history while a lite-07 upstream has
/// only reported the newest group: it reads every group from its new start once, up to and
/// including the one still in flight.
#[kio::test]
async fn a_transport_viewer_widens_below_a_group_still_in_flight() {
	for downstream in [
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let publisher = origin(1);
		let relay = origin(2);
		let viewer = origin(3);
		let mut options = MockConnectOptions::new(VERSION.parse().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		let upstream = connect_mock(options).await;
		let _downstream = peer(downstream.parse().unwrap(), &relay, &viewer).await;
		let route = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let source = route.broadcast().create_track("video", timed()).unwrap();
		route.announce().unwrap();
		for key in 0..GROUPS {
			let group = source
				.append_group(Frame::new(Timestamp::new(key, Timescale::SECOND).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		let consumer = viewer.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.expect("broadcast resolves");
		upstream.server_transport.hold_unis();
		let live = Subscription::default().with_max(WIDE);
		let subscribing = remote.track("video").unwrap().subscribe(live);
		let mut reader = kio::clock::timeout(TIMEOUT, subscribing).await.unwrap().unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		let widened = Subscription::default()
			.with_ranges([crate::support::keys(1..)])
			.with_max(Duration::from_secs(100));
		reader.update(widened).unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		upstream.server_transport.release_unis();
		let got = kio::clock::timeout(TIMEOUT, received(&mut reader)).await.unwrap();
		assert_eq!(got, (1..GROUPS).collect(), "{downstream}");
	}
}

/// A viewer whose wire names no start beats a relay's cold copy of a lite-07 broadcast: its
/// request resolves before the feed's groups land, or before the feed says where it is at all.
/// It starts at the largest group upstream reports, and one whose wire carries no max age
/// either has the relay pull no history.
#[kio::test]
async fn a_legacy_viewer_beating_a_relay_copy_joins_at_the_live_edge() {
	let mut failures = Vec::new();
	for (legacy, budgeted) in [
		("moq-lite-01", false),
		("moq-lite-02", false),
		("moq-lite-03", true),
		("moq-lite-04", true),
		("moq-lite-05", true),
		("moq-transport-18", false),
		("moq-transport-20", false),
		("moq-transport-22", false),
		("moq-transport-23", false),
	] {
		for answered in [true, false] {
			// A wire with a max age still reaches that far back when the edge is unknown.
			if budgeted && !answered {
				continue;
			}
			let publisher = origin(1);
			let relay = origin(2);
			let viewer = origin(3);
			let mut options = MockConnectOptions::new(VERSION.parse().unwrap());
			options.server_publish = Some(publisher.consume());
			options.client_subscribe = Some(relay.clone());
			let upstream = connect_mock(options).await;
			let _downstream = peer(legacy.parse().unwrap(), &relay, &viewer).await;
			let route = publisher
				.route("live", moq_net::origin::RouteOptions::hidden())
				.unwrap();
			let source = route.broadcast().create_track("video", timed()).unwrap();
			route.announce().unwrap();
			for key in 0..GROUPS {
				let group = source
					.append_group(Frame::new(Timestamp::new(key, Timescale::SECOND).unwrap(), &b"x"[..]))
					.unwrap();
				group.finish().unwrap();
			}

			let consumer = viewer.consume();
			let remote = consumer
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.expect("broadcast resolves");
			upstream.server_transport.hold_unis();
			if !answered {
				upstream.client_transport.hold_bidis();
			}
			let subscription = Subscription::default().with_max(WIDE);
			let subscribing =
				kio::clock::sim::spawn(
					async move { remote.track("video").unwrap().subscribe(subscription).await.unwrap() },
				);
			let settle = || kio::clock::sleep(Duration::from_millis(100));
			settle().await;
			if !answered {
				// The TRACK, whose answer accepts the copy, ahead of the SUBSCRIBE.
				upstream.client_transport.release_oldest_bidi();
				settle().await;
				upstream.client_transport.release_bidis();
				settle().await;
			}
			let mut reader = kio::clock::timeout(TIMEOUT, subscribing).await.unwrap().unwrap();
			// The groups the relay pulled. A viewer with a max age has it reach that far back too.
			let pulled = upstream.server_transport.held_unis();
			upstream.server_transport.release_unis();
			let got = kio::clock::timeout(TIMEOUT, received(&mut reader)).await.unwrap();
			if (!budgeted && pulled != 1) || got != BTreeSet::from([GROUPS - 1]) {
				failures.push(format!(
					"{legacy} answered={answered}: received {got:?}, the relay pulled {pulled} groups"
				));
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}

/// A group starting at `ms`, in milliseconds as [`old_run_chain`]'s track counts.
fn append_millis(source: &track::Producer, ms: u64) {
	let frame = Frame::new(Timestamp::from_millis(ms).unwrap(), &b"x"[..]);
	source.append_group(frame).unwrap().finish().unwrap();
}

/// A lite-07 relay between a publisher holding groups 1000, 2000, and 7000 and a viewer, and the
/// live join under `ranges` that reads 2000 and 7000 within 5 s. Upstream gives 1000 up as `OLD`.
/// A `warm` relay held 2000 already, so its reader hands it out rather than starts there.
async fn old_run_chain(relay: bool, warm: bool, range: Range) -> (Chain, track::Subscriber, Vec<track::Subscriber>) {
	let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
	let chain = Chain::tracked([VERSION; 2], relay, info).await;
	for ms in [1000, 2000, 7000] {
		append_millis(&chain.source, ms);
	}
	let mut warming = Vec::new();
	if warm {
		let mut reader = chain
			.read(Subscription::default().with_ranges([keys(2000..=2000)]))
			.await;
		let group = kio::clock::timeout(TIMEOUT, reader.recv_group()).await.unwrap();
		assert_eq!(group.unwrap().expect("a group").start, 2000);
		warming.push(reader);
	}
	let live = Subscription::default()
		.with_ranges([range])
		.with_max(Duration::from_secs(5));
	let mut viewer = kio::clock::timeout(TIMEOUT, chain.read(live)).await.unwrap();
	assert_eq!(
		received(&mut viewer).await,
		[2000, 7000].into(),
		"relay={relay} warm={warm}"
	);
	// Past the budget of both, so handing it out folds what lies below 2000.
	append_millis(&chain.source, 14_000);
	assert_eq!(
		received(&mut viewer).await,
		[14_000].into(),
		"relay={relay} warm={warm}"
	);
	(chain, viewer, warming)
}

/// A group upstream gave up as `OLD` under a live join's max delay comes back once the join
/// widens, though the reader handed out a group above it and folded what lies below since: a warm
/// relay serves what a cold one does.
#[kio::test]
async fn a_widened_reader_gets_an_old_group_it_folded_past() {
	for relay in [false, true] {
		for warm in [false, true] {
			for (budget, want) in [
				(None, [1000].into()),
				(Some(Duration::from_secs(60)), [1000].into()),
				// No wider than what gave it up.
				(Some(Duration::from_secs(5)), BTreeSet::new()),
				(Some(Duration::from_secs(3)), BTreeSet::new()),
			] {
				let case = format!("relay={relay} warm={warm} {budget:?}");
				let (_chain, mut viewer, _warming) = old_run_chain(relay, warm, Range::ALL).await;
				let update = Subscription::default().with_ranges([Range::ALL]);
				let update = match budget {
					Some(budget) => update.with_max(budget),
					None => update,
				};
				viewer.update(update).unwrap();
				assert_eq!(received(&mut viewer).await, want, "{case}");
			}
		}
	}
}

/// A reader that widens and goes back before the group it folded past answers folds it again, and
/// the next widening still asks for it.
#[kio::test]
async fn a_reader_widened_twice_gets_an_old_group_it_folded_past() {
	let live = || Subscription::default().with_ranges([Range::ALL]);
	for relay in [false, true] {
		for warm in [false, true] {
			let case = format!("relay={relay} warm={warm}");
			let (chain, mut viewer, _warming) = old_run_chain(relay, warm, Range::ALL).await;
			viewer.update(live()).unwrap();
			assert!(viewer.poll_recv_group(&kio::Waiter::noop()).is_pending(), "{case}");
			viewer.update(live().with_max(Duration::from_secs(5))).unwrap();
			append_millis(&chain.source, 21_000);
			assert_eq!(received(&mut viewer).await, [21_000].into(), "{case}");
			viewer.update(live()).unwrap();
			assert_eq!(received(&mut viewer).await, [1000].into(), "{case}");
		}
	}
}
