//! An independent history read after a finished live-edge read gets every retained group, whatever
//! wire each hop speaks: the feed that served the live edge has ended, so only a fill brings what
//! it left out. Mirrors `js/net/src/history_after_live.test.ts`.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Info, Item, Order, Range, Start, Subscription};
use moq_net::{Error, StreamError, Timescale, Timestamp, Version, origin, track};

use crate::WithMax as _;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer, spawn};
use crate::support::keys;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Groups of 5 frames, one group every 200 ms, keyed by the microsecond each starts at.
const FIRST: u64 = 60_000_000;
const STEP: u64 = 200_000;
const FRAMES: u64 = 5;

/// 40 s of groups, through key 99_800_000.
const GROUPS: u64 = 200;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A finished track read over a chain of sessions, its catalog still open.
struct Chain {
	/// The origin past each hop, publisher first.
	origins: Vec<origin::Producer>,
	_links: Vec<MockPair>,
	_hold: Vec<Box<dyn std::any::Any>>,
	pending: Option<track::Producer>,
}

/// What a read got: which group it started at, and how many groups and frames followed in order.
#[derive(Debug, PartialEq, Eq)]
struct Got {
	first: Option<u64>,
	groups: u64,
	frames: u64,
}

/// Every frame of the groups from `first` through the last of `groups`.
fn whole(groups: u64, first: u64) -> Got {
	Got {
		first: Some(first),
		groups: groups - first,
		frames: (groups - first) * FRAMES,
	}
}

fn all() -> Subscription {
	Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)])
}

fn latest() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::LATEST)])
}

fn within(max: Duration) -> Subscription {
	all().with_max(max)
}

impl Chain {
	async fn new(hops: &[&str], groups: u64, passthrough: bool, max_age: Option<Duration>) -> Self {
		Self::build(hops, groups, passthrough, max_age, false).await
	}

	/// Build a chain whose source remains open until [`Self::finish`] is called.
	async fn unfinished(hops: &[&str], groups: u64, passthrough: bool, max_age: Option<Duration>) -> Self {
		Self::build(hops, groups, passthrough, max_age, true).await
	}

	async fn build(hops: &[&str], groups: u64, passthrough: bool, max_age: Option<Duration>, empty: bool) -> Self {
		let publisher = origin(1);
		let route = publisher
			.route("live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let scale = (!passthrough).then_some(Timescale::MICRO);
		let info = Info::default().with_timescale(scale).with_max_age(max_age);
		let catalog = route.broadcast().create_track("catalog", Info::default()).unwrap();
		let video = route.broadcast().create_track("video", info).unwrap();
		route.announce().unwrap();
		let (pending, finished) = if empty {
			(Some(video), None)
		} else {
			write_groups(&video, groups, passthrough);
			(None, Some(video.finish().unwrap()))
		};

		let mut origins = vec![publisher];
		let mut links = Vec::new();
		for (hop, version) in hops.iter().enumerate() {
			let version: Version = version.parse().unwrap();
			let from = origins.last().unwrap().clone();
			let to = origin(hop as u64 + 2);
			links.push(match hop {
				0 => {
					let mut options = MockConnectOptions::new(version);
					options.server_publish = Some(from.consume());
					options.client_subscribe = Some(to.clone());
					connect_mock(options).await
				}
				_ => peer(version, &from, &to).await,
			});
			origins.push(to);
		}
		Self {
			origins,
			_links: links,
			_hold: {
				let mut hold: Vec<Box<dyn std::any::Any>> = vec![Box::new(catalog), Box::new(route)];
				if let Some(finished) = finished {
					hold.push(Box::new(finished));
				}
				hold
			},
			pending,
		}
	}

	/// Publish all groups while leaving the source track open.
	fn publish(&self, groups: u64, passthrough: bool) {
		write_groups(self.pending.as_ref().expect("unfinished chain"), groups, passthrough);
	}

	/// Finish a source track after its open-feed behavior has been observed.
	fn finish(&mut self) {
		let video = self.pending.take().expect("unfinished chain");
		self._hold.push(Box::new(video.finish().unwrap()));
	}

	/// Subscribe past `hop` sessions.
	async fn subscribe(&self, hop: usize, subscription: Subscription) -> track::Subscriber {
		let consumer = self.origins[hop].consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		remote.track("video").unwrap().subscribe(subscription).await.unwrap()
	}

	/// Read the ordered `subscription` past `hop` sessions to its end.
	async fn read(&self, hop: usize, subscription: Subscription) -> Got {
		let read = async {
			let mut reader = self.subscribe(hop, subscription).await.ordered();
			drain(&mut reader).await
		};
		kio::clock::timeout(TIMEOUT, read).await.expect("the read stalled")
	}

	/// Read the live edge past every session, waiting on where it started and ended.
	async fn probe(&self) -> Got {
		let read = async {
			let mut probe = self.subscribe(self.origins.len() - 1, latest()).await.ordered();
			assert!(probe.answered().await.unwrap().is_some());
			probe.finished().await.unwrap();
			drain(&mut probe).await
		};
		kio::clock::timeout(TIMEOUT, read).await.expect("the probe stalled")
	}
}

fn write_groups(video: &track::Producer, groups: u64, passthrough: bool) {
	for key in (0..groups).map(|group| FIRST + group * STEP) {
		let at = |frame: u64| match passthrough {
			true => Timestamp::unscaled(key),
			false => Timestamp::new(key + frame * STEP / FRAMES, Timescale::MICRO).unwrap(),
		};
		let mut group = video.append_group(Frame::new(at(0), &b"x"[..])).unwrap();
		for frame in 1..FRAMES {
			group.write_frame(Frame::new(at(frame), &b"x"[..])).unwrap();
		}
		group.finish().unwrap();
	}
}

/// Read `reader` to its end, each group following the last.
async fn drain(reader: &mut track::Ordered) -> Got {
	let mut got = Got {
		first: None,
		groups: 0,
		frames: 0,
	};
	while let Some(mut group) = reader.next_group().await.unwrap() {
		let index = (group.start - FIRST) / STEP;
		let first = *got.first.get_or_insert(index);
		assert_eq!(index, first + got.groups, "a group was skipped");
		got.groups += 1;
		while group.read_frame().await.unwrap().is_some() {
			got.frames += 1;
		}
	}
	got
}

async fn check(hops: &[&str], prewarmed: bool) {
	for passthrough in [false, true] {
		let case = format!("passthrough={passthrough}");
		let chain = Chain::new(hops, GROUPS, passthrough, None).await;
		if prewarmed {
			assert_eq!(
				chain.read(1, all()).await,
				whole(GROUPS, 0),
				"{case}: the relay's own read"
			);
		}
		assert_eq!(chain.probe().await, whole(GROUPS, GROUPS - 1), "{case}: the live edge");
		assert_eq!(chain.read(hops.len(), all()).await, whole(GROUPS, 0), "{case}: history");
	}
}

/// One test per chain, so they run beside each other.
macro_rules! history_after_a_finished_live_edge_read_gets_every_group {
	($($name:ident: $hops:expr, prewarmed = $prewarmed:expr;)*) => {
		mod history_after_a_finished_live_edge_read_gets_every_group {
			$(
				#[kio::test]
				async fn $name() {
					super::check(&$hops, $prewarmed).await;
				}
			)*
		}
	};
}

history_after_a_finished_live_edge_read_gets_every_group! {
	lite06: ["moq-lite-06"], prewarmed = false;
	lite07: ["moq-lite-07"], prewarmed = false;
	draft18: ["moq-transport-18"], prewarmed = false;
	draft22: ["moq-transport-22"], prewarmed = false;
	lite07_cold_lite07: ["moq-lite-07", "moq-lite-07"], prewarmed = false;
	lite07_warm_lite07: ["moq-lite-07", "moq-lite-07"], prewarmed = true;
	lite07_cold_lite06: ["moq-lite-07", "moq-lite-06"], prewarmed = false;
	lite07_warm_lite06: ["moq-lite-07", "moq-lite-06"], prewarmed = true;
	lite07_cold_draft22: ["moq-lite-07", "moq-transport-22"], prewarmed = false;
	lite06_cold_lite06: ["moq-lite-06", "moq-lite-06"], prewarmed = false;
	lite06_warm_lite06: ["moq-lite-06", "moq-lite-06"], prewarmed = true;
	lite06_cold_lite07: ["moq-lite-06", "moq-lite-07"], prewarmed = false;
	lite06_warm_lite07: ["moq-lite-06", "moq-lite-07"], prewarmed = true;
	draft22_warm_draft22: ["moq-transport-22", "moq-transport-22"], prewarmed = true;
}

/// A publisher's max age clamps an unlimited reader's budget to the one a finite reader asks, so
/// only what each asked tells them apart: the finite one stays behind the live edge's start on a
/// wire whose fills cannot carry a budget.
#[kio::test]
async fn a_publishers_max_age_leaves_history_unlimited() {
	const AGE: Duration = Duration::from_secs(10);
	const SHORT: u64 = 25;
	for (version, finite) in [
		("moq-lite-06", SHORT - 1),
		("moq-lite-07", 0),
		("moq-transport-18", SHORT - 1),
		("moq-transport-22", SHORT - 1),
	] {
		let chain = Chain::new(&[version], SHORT, false, Some(AGE)).await;
		assert_eq!(chain.probe().await, whole(SHORT, SHORT - 1), "{version}: the live edge");
		// The finite read is unchanged by the end: IETF drafts keep their declared start here, though
		// `@moq/net` fills what the budget reaches on those.
		assert_eq!(
			chain.read(1, within(AGE)).await,
			whole(SHORT, finite),
			"{version}: finite"
		);
		assert_eq!(chain.read(1, all()).await, whole(SHORT, 0), "{version}: unlimited");
	}
}

/// A bounded history read below every group a finished track holds ends rather than waiting.
#[kio::test]
async fn a_bounded_read_below_a_finished_tracks_groups_ends() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18", "moq-transport-22"] {
		let chain = Chain::new(&[version], 4, false, None).await;
		let below = Subscription::default().with_ranges([keys(0..FIRST)]);
		assert_eq!(chain.read(1, below).await.groups, 0, "{version}");
	}
}

/// A subscription bounded below every group ends having served none, which says nothing of the rest
/// of the track to a wider reader sharing its copy, however long after: past the grace a copy
/// waits for the groups below a declared end too.
#[kio::test]
async fn a_wider_reader_beside_an_empty_bounded_one_gets_the_track() {
	for hops in [
		&["moq-lite-05"][..],
		&["moq-lite-06"],
		&["moq-lite-07"],
		&["moq-transport-18"],
		&["moq-transport-22"],
		&["moq-lite-06", "moq-lite-06"],
		&["moq-lite-06", "moq-lite-07"],
		&["moq-lite-07", "moq-lite-06"],
		&["moq-lite-07", "moq-transport-22"],
		&["moq-transport-22", "moq-lite-06"],
		&["moq-transport-22", "moq-lite-07"],
	] {
		for late in [Duration::ZERO, Duration::from_secs(5)] {
			let case = format!("{hops:?} after {late:?}");
			let chain = Chain::new(hops, 4, false, None).await;
			let read = async {
				let below = Subscription::default().with_ranges([keys(0..FIRST)]);
				let mut bounded = chain.subscribe(hops.len(), below).await.ordered();
				assert!(bounded.next_group().await.unwrap().is_none(), "{case}: bounded");
				kio::clock::sleep(late).await;
				let mut live = chain.subscribe(hops.len(), latest()).await.ordered();
				assert_eq!(drain(&mut live).await, whole(4, 3), "{case}: the live edge");
				drop(live);
				let mut history = chain.subscribe(hops.len(), all()).await.ordered();
				assert_eq!(drain(&mut history).await, whole(4, 0), "{case}: history");
				drop(bounded);
			};
			kio::clock::timeout(TIMEOUT * 2, read).await.expect(&case);
		}
	}
}

#[kio::test]
async fn a_latest_reader_beside_a_nonempty_bounded_one_gets_only_the_latest_group() {
	for (name, hops, retained_cases) in [
		("direct lite-06", &["moq-lite-06"][..], &[false, true][..]),
		("single draft-22", &["moq-transport-22"][..], &[false, true][..]),
		(
			"draft-22 to lite-06",
			&["moq-transport-22", "moq-lite-06"][..],
			&[false, true][..],
		),
		(
			// The reverse chain retains the IETF copy and exercises its bounded recovery path.
			"lite-06 to draft-22",
			&["moq-lite-06", "moq-transport-22"][..],
			&[false, true][..],
		),
	] {
		for &retained in retained_cases {
			let case = format!("{name}, retained={retained}");
			let chain = Chain::new(hops, 4, false, None).await;
			if retained {
				let bounded = Subscription::default().with_ranges([keys(0..=FIRST + STEP)]);
				let mut bounded = chain.subscribe(hops.len(), bounded).await.ordered();
				assert_eq!(drain(&mut bounded).await, whole(2, 0), "{case}: bounded");
				// `subscribe` gets a new consumer handle here, covering the separate-consumer case.
				let mut live = chain.subscribe(hops.len(), latest()).await.ordered();
				assert_eq!(drain(&mut live).await, whole(4, 3), "{case}: latest");
				drop(live);
				drop(bounded);
			} else {
				let mut live = chain.subscribe(hops.len(), latest()).await.ordered();
				assert_eq!(drain(&mut live).await, whole(4, 3), "{case}: latest");
			}
			if retained {
				let mut history = chain.subscribe(hops.len(), all()).await.ordered();
				assert_eq!(drain(&mut history).await, whole(4, 0), "{case}: history");
				drop(history);
			}
		}
	}
}

/// A legacy relay must reopen its bounded feed when two readers share one consumer, so a
/// LATEST join gets the fresh SUBSCRIBE_START edge rather than the retained bounded group.
#[kio::test]
async fn a_shared_legacy_consumer_reopens_for_latest() {
	let chain = Chain::new(&["moq-lite-06"], 4, false, None).await;
	let consumer = chain.origins[1].consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let prefix = Subscription::default().with_ranges([keys(0..=FIRST + STEP)]);
	let mut bounded = remote
		.track("video")
		.unwrap()
		.subscribe(prefix)
		.await
		.unwrap()
		.ordered();
	assert_eq!(drain(&mut bounded).await, whole(2, 0));
	let mut latest = remote
		.track("video")
		.unwrap()
		.subscribe(latest())
		.await
		.unwrap()
		.ordered();
	assert_eq!(drain(&mut latest).await, whole(4, 3));
}

#[kio::test]
async fn a_latest_reader_beside_a_nonempty_bounded_one_gets_a_group_before_an_open_track_ends() {
	let hops = ["moq-lite-06"];
	let mut chain = Chain::unfinished(&hops, 4, false, None).await;
	let bounded = Subscription::default().with_ranges([keys(0..=FIRST + STEP)]);
	let bounded = chain.subscribe(hops.len(), bounded).await.ordered();
	let mut live = chain.subscribe(hops.len(), latest()).await.ordered();
	chain.publish(4, false);
	let mut group = kio::clock::timeout(TIMEOUT, live.next_group())
		.await
		.expect("the open latest read stalled")
		.expect("the open latest read failed")
		.expect("the open latest read ended early");
	assert_eq!(group.start, FIRST + 3 * STEP);
	while group.read_frame().await.unwrap().is_some() {}
	drop(group);
	chain.finish();
	assert!(live.next_group().await.unwrap().is_none());
	drop(live);
	drop(bounded);
}

/// A finite live join still follows the live edge through its declared end on a legacy wire.
#[kio::test]
async fn a_lite06_live_join_with_an_end_follows_the_live_edge() {
	let hops = ["moq-lite-06"];
	let mut chain = Chain::unfinished(&hops, 4, false, None).await;
	let range = Range::from(Start::LATEST).with_end(FIRST + 4 * STEP);
	let mut live = chain
		.subscribe(hops.len(), Subscription::default().with_ranges([range]))
		.await
		.ordered();
	chain.publish(4, false);
	chain.finish();
	assert_eq!(drain(&mut live).await, whole(4, 3));
}

/// A bounded reader on an ended track that never held its groups ends too, over an IETF relay that
/// never learned where the track ends.
#[kio::test]
async fn an_empty_bounded_read_past_an_ietf_relay_ends() {
	let hops = ["moq-transport-22", "moq-transport-22"];
	let chain = Chain::new(&hops, 4, false, None).await;
	let below = Subscription::default().with_ranges([keys(0..FIRST)]);
	assert_eq!(chain.read(hops.len(), below).await.groups, 0);
}

/// A finite lite-07 join over an ended IETF copy may find older groups past its budget, but the
/// publisher names none of what the copy retains missing, so a later read gets it all.
#[kio::test]
async fn a_finite_join_over_an_ended_ietf_copy_loses_no_history() {
	const SHORT: u64 = 25;
	for version in ["moq-transport-18", "moq-transport-22"] {
		for passthrough in [false, true] {
			let case = format!("{version}, passthrough={passthrough}");
			let chain = Chain::new(&[version, "moq-lite-07"], SHORT, passthrough, None).await;
			assert_eq!(chain.probe().await, whole(SHORT, SHORT - 1), "{case}: the live edge");
			let finite = async {
				let mut reader = chain.subscribe(2, within(Duration::from_secs(1))).await.ordered();
				let (mut got, mut missing) = (None, Vec::new());
				while let Some(item) = reader.next_item().await.unwrap() {
					match item {
						Item::Group(group) => got = Some((group.start - FIRST) / STEP),
						Item::Gap {
							range,
							error: Error::Stream(StreamError::NotFound),
							..
						} => {
							missing.extend((0..SHORT).filter(|group| range.contains(&(FIRST + group * STEP))));
						}
						_ => {}
					}
				}
				(got, missing)
			};
			let (got, missing) = kio::clock::timeout(TIMEOUT, finite)
				.await
				.expect("the finite read stalled");
			assert!(missing.is_empty(), "{case}: {missing:?}");
			assert_eq!(got, Some(SHORT - 1), "{case}");
			assert_eq!(chain.read(2, all()).await, whole(SHORT, 0), "{case}: history");
		}
	}
}

/// A reader may take its time between subscribing and its first read, by which point the track
/// ended: the copy still serves the history below where its feed started.
#[kio::test]
async fn a_first_read_after_the_track_ended_gets_its_history() {
	const SHORT: u64 = 25;
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18", "moq-transport-22"] {
		let chain = Chain::new(&[version], SHORT, false, None).await;
		let late = async {
			let mut reader = chain.subscribe(1, all()).await.ordered();
			reader.finished().await.unwrap();
			kio::clock::sleep(Duration::from_secs(5)).await;
			drain(&mut reader).await
		};
		let got = kio::clock::timeout(TIMEOUT, late).await.expect("the late read stalled");
		assert_eq!(got, whole(SHORT, 0), "{version}");
	}
}

/// As groups arrive the live edge comes first, leaving nothing unread while its history is fetched.
#[kio::test]
async fn an_arrival_read_gets_the_history_of_an_ended_track() {
	const SHORT: u64 = 25;
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-18", "moq-transport-22"] {
		for late in [false, true] {
			let chain = Chain::new(&[version], SHORT, false, None).await;
			let read = async {
				let mut reader = chain
					.subscribe(1, Subscription::default().with_ranges([Range::ALL]))
					.await;
				if late {
					reader.finished().await.unwrap();
					kio::clock::sleep(Duration::from_secs(5)).await;
				}
				let mut got = std::collections::BTreeSet::new();
				while let Some(group) = reader.recv_group().await.unwrap() {
					got.insert((group.start - FIRST) / STEP);
				}
				got
			};
			let got = kio::clock::timeout(TIMEOUT, read).await.expect("the read stalled");
			assert_eq!(got.len() as u64, SHORT, "{version}, late={late}");
		}
	}
}
