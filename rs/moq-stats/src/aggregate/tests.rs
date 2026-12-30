use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::stats::Tier;
use moq_net::{Path, Timestamp, broadcast, origin, track};

use super::*;
use crate::{Producer, produce};

mod lifecycle;

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}

/// The next route and whether it is active.
async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
	match announced.next().await? {
		moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: route,
			..
		} => Some((route, true)),
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
			announce: route,
			..
		} => Some((route, false)),
		other => panic!("unexpected route event {other:?}"),
	}
}

type TrafficFrame = BTreeMap<String, Traffic>;
/// The default tier's egress per path.
fn publisher(tiers: &BTreeMap<String, Bucket>) -> TrafficFrame {
	let paths = tiers.get("").map(|bucket| &bucket.paths).into_iter().flatten();
	paths.map(|(path, usage)| (path.clone(), usage.publisher)).collect()
}

/// The bucket epoch every hand-published bucket frame carries.
fn bucket_epoch() -> Epoch {
	"01900000-0000-7000-8000-0000000000ff".parse().unwrap()
}

/// A stats producer publishing one node's broadcast on `origin`, bucketed at
/// depth 1 (so feeding a broadcast under `<bucket>/...` publishes a
/// `<bucket>/bucket.<epoch>.json` track on `.stats/node/<node>`).
fn node_producer(origin: &origin::Producer, node: &str) -> Producer {
	crate::produce::spawned(Producer::new(
		produce::Config::new(origin.clone(), produce::test_registry())
			.with_node(Path::try_from(node.to_string()).unwrap())
			.with_depth(1),
	))
}

/// Kept-alive handles from [`feed`]: dropping them closes the subscription and
/// announce, bumping the `_closed` counters.
#[expect(dead_code, reason = "held for their drop, never read")]
struct Feed {
	announced: origin::Routes,
	source: origin::Route,
	consumer: broadcast::Consumer,
	sub: track::Subscriber,
	ctx: moq_net::stats::Session,
}

/// Record `bytes` of egress traffic on `path` in `producer`'s registry, from a session
/// labeled `acme`, by driving a throwaway tagged broadcast. The broadcast lives
/// on its own origin so it never lands on the stats origin.
async fn feed(producer: &Producer, path: &str, bytes: usize) -> Feed {
	let ctx = producer
		.registry()
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(Path::from_static("acme")));
	let feed_origin = produce_origin();
	let egress = feed_origin.consume().with_stats(ctx.clone());

	let mut announced = egress.routes();
	let source = feed_origin
		.route(path, moq_net::origin::RouteOptions::default())
		.expect("route");
	let track = source.broadcast().create_track("video", timed()).expect("create_track");

	let (_, active) = next_update(&mut announced).await.expect("announce");
	assert!(active);
	let consumer = egress.request(path, None).await.expect("resolve");
	let mut sub = consumer.track("video").unwrap().subscribe(None).await.unwrap();

	let group = track
		.append_group(Frame::new(Timestamp::ZERO, vec![0u8; bytes]))
		.unwrap();
	group.finish().unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	while group.read_frame().await.unwrap().is_some() {}

	Feed {
		announced,
		source,
		consumer,
		sub,
		ctx,
	}
}

/// Advance past one publish interval so every producer task drains and writes.
async fn drive_tick() {
	tokio::time::advance(Duration::from_millis(1100)).await;
	for _ in 0..8 {
		tokio::task::yield_now().await;
	}
}

/// Each publish opens a new group, including after serving the same track from a new copy.
fn next_stamp(track: &track::Producer) -> Timestamp {
	let now = Timestamp::from(kio::clock::now()).value();
	Timestamp::from_millis(track.largest().map_or(now, |largest| now.max(largest.group + 1))).unwrap()
}

struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::Relaxed);
	}
}

/// A node at `.stats/node/a` listing bucket `acme`'s track, with every
/// subscription answered by hand through an in-process route.
struct ListedNode {
	route: origin::Route,
	driver: origin::Driver,
	requests: broadcast::Requests,
	lister: broadcast::Lister,
	epoch: Epoch,
	name: String,
	traffic: BucketConsumer,
	woken: Arc<Woken>,
	waiter: Waiter,
}

impl ListedNode {
	/// Lists the bucket track, syncing the listing only if `synced`.
	fn new(synced: bool) -> Self {
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		let identity = "node-a".parse().unwrap();
		let route = origin
			.route(
				".stats/node/a",
				origin::RouteOptions::default().with_identity(identity, 0),
			)
			.unwrap();
		let requests = route.broadcast().requests();
		let lister = requests.lister().unwrap();
		let epoch = bucket_epoch();
		let name = crate::bucket_track(Path::from_static("acme"), &epoch);
		lister.add(name.clone(), timed()).unwrap();
		if synced {
			lister.synced();
		}
		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let woken = Arc::new(Woken(false.into()));
		let waiter = Waiter::new(std::task::Waker::from(woken.clone()));
		Self {
			route,
			driver,
			requests,
			lister,
			epoch,
			name,
			traffic: agg.bucket(Path::from_static("acme")),
			woken,
			waiter,
		}
	}

	/// Run both halves of the in-process route until the aggregate has a
	/// frame or waits for the publisher. No time passes between attempts.
	fn poll(&mut self) -> Poll<Result<Option<BTreeMap<String, Bucket>>>> {
		use std::sync::atomic::Ordering;
		loop {
			self.woken.0.store(false, Ordering::Relaxed);
			self.driver.poll(kio::clock::now(), &self.waiter).unwrap();
			let frame = self.traffic.poll_next(&self.waiter);
			if frame.is_ready() || !self.woken.0.load(Ordering::Relaxed) {
				return frame;
			}
		}
	}

	/// The aggregate's next subscription, once it waits for the publisher.
	fn request(&mut self) -> Option<moq_net::track::Request> {
		assert!(self.poll().is_pending());
		match self.requests.poll_requested_track(&self.waiter) {
			Poll::Ready(Ok(request)) => Some(request),
			_ => None,
		}
	}

	/// Refuse the aggregate's next subscription, which must exist.
	fn refuse(&mut self, why: &str) {
		let request = self.request().unwrap_or_else(|| panic!("expected {why}"));
		request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	}

	/// A snapshot of `bytes` egress on `acme/room`.
	fn snapshot(&self, bytes: u64) -> BucketFrame {
		let mut bucket = Bucket::default();
		bucket.paths.entry("acme/room".into()).or_default().publisher.bytes = bytes;
		BucketFrame {
			epoch: self.epoch.clone(),
			tiers: BTreeMap::from([(String::new(), bucket)]),
		}
	}
}

#[kio::test]
async fn a_listed_subscribe_retries_once_until_relisted() {
	let mut node = ListedNode::new(true);
	node.refuse("the first subscription to the listed track");
	node.refuse("one retry of the listed track");
	assert!(node.request().is_none(), "no third attempt");

	node.lister.remove(broadcast::Kind::Track, node.name.clone()).unwrap();
	node.lister.add(node.name.clone(), timed()).unwrap();
	// The relist re-arms one retry. The in-process route resumes a dropped
	// track itself, so refusing that resume is what ends the read and spends
	// the retry. Each newer snapshot re-arms it for one more copy; a copy
	// holding only replays earns none.
	for values in [
		&[(0, 100, true)][..],
		&[(1, 120, true)][..],
		&[(0, 100, false), (1, 120, true)][..],
	] {
		let request = node
			.request()
			.unwrap_or_else(|| panic!("expected a fresh subscription for {values:?}"));
		let track = request.accept(timed());
		let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
		for &(stamp, bytes, yielded) in values {
			writer
				.update(&node.snapshot(bytes), Timestamp::from_millis(stamp).unwrap())
				.unwrap();
			let update = node.poll();
			if yielded {
				let Poll::Ready(Ok(Some(frame))) = update else {
					panic!("expected {bytes} bytes at {stamp}");
				};
				assert_eq!(publisher(&frame)["acme/room"].bytes, bytes);
			} else {
				assert!(update.is_pending(), "replayed {bytes} bytes at {stamp}");
			}
		}
		drop(writer);
		drop(track);
		node.refuse("the route to resume the dropped track");
	}
	assert!(node.request().is_none(), "a replay re-armed the retry");
}

#[kio::test]
async fn a_route_update_keeps_a_cleanly_ended_listed_read() {
	let mut node = ListedNode::new(true);
	let stamp = Timestamp::from_millis(1).unwrap();
	let track = node
		.request()
		.expect("a subscription to the listed track")
		.accept(timed());
	let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
	writer.update(&node.snapshot(100), stamp).unwrap();
	assert!(node.poll().is_ready());
	drop(writer);
	drop(track);
	node.refuse("the route to resume the dropped track");

	// The retry's copy replays the last snapshot, which re-arms nothing, then
	// ends cleanly: the node waits for the listing's next offer, with nothing
	// failed for a route update to recover.
	let track = node.request().expect("one retry of the listed track").accept(timed());
	let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
	writer.update(&node.snapshot(100), stamp).unwrap();
	drop(writer);
	// Release the finished track, so any later subscription is a fresh request.
	drop(track.finish().unwrap());
	assert!(node.request().is_none(), "a clean end retries nothing");

	node.route.set_cost(5).unwrap();
	assert!(node.request().is_none(), "the route update re-resolved a waiting node");
}

#[kio::test]
async fn an_unsynced_listing_offers_a_new_track_with_its_own_retry() {
	let mut node = ListedNode::new(false);
	node.refuse("the first subscription to the listed track");
	node.refuse("one retry of the listed track");
	assert!(node.request().is_none(), "no third attempt");

	// The publisher lists a new epoch's track without ever syncing. It is
	// new evidence, so its failure earns a retry of its own.
	node.epoch = "01900000-0000-7000-8000-000000000100".parse().unwrap();
	node.name = crate::bucket_track(Path::from_static("acme"), &node.epoch);
	node.lister.add(node.name.clone(), timed()).unwrap();
	node.refuse("a subscription to the newly listed track");
	node.refuse("one retry of the newly listed track");
	assert!(node.request().is_none(), "a replay re-armed the retry");
}

/// A node at `.stats/node/a` whose read of bucket `acme`'s listed track
/// just failed with its retry armed, listed by `old` and resolving `a` on `origin`.
fn failed_listed_read(
	origin: &origin::Consumer,
	old: &broadcast::Producer,
) -> (Node<Bucketed>, broadcast::Lister, Arc<str>) {
	let lister = old.requests().lister().unwrap();
	let track: Arc<str> = crate::bucket_track(Path::from_static("acme"), &bucket_epoch()).into();
	lister.add(track.clone(), timed()).unwrap();
	lister.synced();
	let mut tracks = old.consume().tracks().unwrap();
	let waiter = Waiter::noop();
	assert!(matches!(
		tracks.poll_next(&waiter),
		Poll::Ready(Ok(Some(broadcast::TracksEvent::Added { .. })))
	));
	assert!(matches!(
		tracks.poll_next(&waiter),
		Poll::Ready(Ok(Some(broadcast::TracksEvent::Synced)))
	));

	let mut node = Node {
		reader: Reader::Waiting,
		listing: Some(Listing { tracks, offered: None }),
		newest: None,
		path: Path::from_static(".stats/node/a"),
		identity: "a".parse().unwrap(),
		shape: Bucketed::default(),
		departed: None,
		adopted: false,
	};
	let listed = ListedTrack {
		name: track.clone(),
		retry: Retry::Armed,
	};
	node.end_listed(origin, Some(listed), true);
	(node, lister, track)
}

#[test]
fn a_failed_retry_keeps_the_live_listing() {
	// The old broadcast may still be listing while a new route can't serve the path.
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let origin = origin.consume();
	let old = broadcast::Producer::new(broadcast::Info::default());
	let mut requests = old.requests();
	let (mut node, lister, track) = failed_listed_read(&origin, &old);
	let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(matches!(node.reader, Reader::Stalled { .. }));

	lister.remove(broadcast::Kind::Track, track.clone()).unwrap();
	lister.add(track, timed()).unwrap();
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(requests.poll_requested_track(&waiter).is_ready());
}

#[test]
fn an_offer_during_a_retry_is_taken_at_once() {
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	// A claim that never answers keeps the retry's resolution pending.
	let options = origin::RouteOptions::default().with_identity("a".parse().unwrap(), 0);
	let _claim = origin.claim(".stats/node", options).unwrap();
	let origin = origin.consume();
	let old = broadcast::Producer::new(broadcast::Info::default());
	let mut requests = old.requests();
	let (mut node, lister, _) = failed_listed_read(&origin, &old);
	let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(matches!(node.reader, Reader::Retrying { .. }));

	let next: Arc<str> = crate::bucket_track(
		Path::from_static("acme"),
		&"01900000-0000-7000-8000-000000000100".parse().unwrap(),
	)
	.into();
	lister.add(next, timed()).unwrap();
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(
		requests.poll_requested_track(&waiter).is_ready(),
		"the offer waited on the retry"
	);
}

#[test]
fn a_replacement_offered_as_the_retried_track_is_withdrawn_is_taken_at_once() {
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	// A claim that never answers keeps the retry's resolution pending.
	let options = origin::RouteOptions::default().with_identity("a".parse().unwrap(), 0);
	let _claim = origin.claim(".stats/node", options).unwrap();
	let origin = origin.consume();
	let old = broadcast::Producer::new(broadcast::Info::default());
	let mut requests = old.requests();
	let (mut node, lister, track) = failed_listed_read(&origin, &old);
	let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(matches!(node.reader, Reader::Retrying { .. }));

	let next: Arc<str> = crate::bucket_track(
		Path::from_static("acme"),
		&"01900000-0000-7000-8000-000000000100".parse().unwrap(),
	)
	.into();
	lister.add(next, timed()).unwrap();
	lister.remove(broadcast::Kind::Track, track).unwrap();
	advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
	assert!(
		requests.poll_requested_track(&waiter).is_ready(),
		"the replacement waited on the lookup"
	);
}

const GRACE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn a_zero_grace_is_refused() {
	let built = Consumer::new(produce_origin().consume(), Config::new().with_grace(Duration::ZERO));
	assert!(matches!(built, Err(crate::Error::ZeroGrace)));
}

#[tokio::test(start_paused = true)]
async fn a_relisted_bucket_adds_its_new_epoch() {
	// A bucket's track that lingers out and is listed again starts a new epoch
	// counted from zero: the reader follows the listing to it, and its totals
	// add to the old epoch's instead of regressing.
	let origin = produce_origin();
	let node = crate::produce::spawned(Producer::new(
		produce::Config::new(origin.clone(), produce::test_registry())
			.with_node(Path::from_static("a"))
			.with_depth(1)
			.with_linger(Duration::ZERO),
	));
	let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
	let mut bucket = agg.bucket(moq_net::Path::from_static("acme"));

	let open = || {
		let info = moq_net::stats::SessionInfo::new(Path::from_static("acme/live"));
		node.registry().tier(Tier::default()).session(info)
	};
	let session = open();
	drive_tick().await;
	let mut started = 0;
	let mut read_until = async |want: u64, active: u64| loop {
		let frame = bucket.next().await.expect("read").expect("frame");
		let sessions = frame.get("").map(|bucket| bucket.sessions).unwrap_or_default();
		assert!(sessions.sessions_started >= started, "regressed: {sessions:?}");
		started = sessions.sessions_started;
		if (started, sessions.active()) == (want, active) {
			return;
		}
	};
	read_until(1, 1).await;

	// Empty past the zero linger: the track finishes and is unlisted.
	drop(session);
	for _ in 0..3 {
		drive_tick().await;
	}
	// No counter reads lower than the old run's last, so only the epoch tells them apart.
	let _session = open();
	drop(open());
	drive_tick().await;
	read_until(3, 1).await;
}

/// A node announced at `.stats/node/a`, ready to observe frames by hand.
fn hand_merged<V: Mergeable>() -> (Merged<Keyed<V>>, (Path, Identity)) {
	let origin = produce_origin();
	let path = Path::from_static(".stats/node/a");
	let identity: Identity = "a".parse().unwrap();
	let mut merged = Merged::<Keyed<V>>::new(origin.consume(), &Config::new(), "p".into());
	merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), identity.clone(), true);
	(merged, (path, identity))
}

/// Every counter adds up across nodes, and any one of them going down alone is a reset.
#[test]
fn every_counter_merges_and_shows_a_reset() {
	fn check<V: Mergeable + serde::Serialize + std::fmt::Debug>(json: serde_json::Value, gauges: &[&str]) {
		let node: V = serde_json::from_value(json).unwrap();
		let debug = format!("{node:?}");
		assert!(
			!debug.contains(": 0") && !debug.contains("None"),
			"set every counter: {debug}"
		);
		assert!(!node.regressed(&node));
		let mut merged = node.clone();
		V::merge(&mut merged, node.clone());

		let (full, merged) = (
			serde_json::to_value(&node).unwrap(),
			serde_json::to_value(&merged).unwrap(),
		);
		for path in leaves(&full) {
			let before = full.pointer(&path).unwrap().as_u64().unwrap();
			let sum = if path.ends_with("_peak") { before } else { 2 * before };
			assert_eq!(merged.pointer(&path).unwrap(), sum, "{path} merges");
			let mut lower = full.clone();
			*lower.pointer_mut(&path).unwrap() = (before - 1).into();
			let lower: V = serde_json::from_value(lower).unwrap();
			assert_eq!(lower.regressed(&node), !gauges.contains(&path.as_str()), "{path}");
		}
	}
	fn leaves(value: &serde_json::Value) -> Vec<String> {
		match value.as_object() {
			Some(map) => map
				.iter()
				.flat_map(|(key, value)| leaves(value).into_iter().map(move |rest| format!("/{key}{rest}")))
				.collect(),
			None => vec![String::new()],
		}
	}
	let content = serde_json::json!({ "bytes": 4, "frames": 3, "groups": 2 });
	let lateness =
		serde_json::json!({ "50ms": 3, "100ms": 3, "250ms": 3, "500ms": 3, "1s": 3, "2s": 3, "5s": 3, "inf": 3 });
	check::<Traffic>(
		serde_json::json!({
			"announces_started": 9, "announces_ended": 8, "announced_bytes": 7,
			"broadcasts_started": 9, "broadcasts_ended": 8,
			"subscriptions_started": 9, "subscriptions_ended": 8,
			"fetches": 7, "bytes": 7, "frames": 7, "groups": 7, "datagrams": 7, "inflated": 7,
			"stale": content, "dropped": content, "lag": lateness, "drift": lateness,
			"timestamp_regressions": 5, "stalls": 5,
		}),
		&[],
	);

	let withdrawals = serde_json::json!({ "dead": 2, "drain": 2, "unavailable": 2 });
	check::<Presence>(
		serde_json::json!({
			"sessions_refused": {
				"refused": 2, "unavailable": 2, "request": 2, "forbidden": 2, "membership": 2, "expired": 2, "limit": 2,
			},
			"sessions_failed": {
				"idle_timeout": 2, "transport": 2, "application": 2, "expired": 2,
				"protocol_violation": 2, "unauthorized": 2, "too_many_requests": 2,
			},
			"requests": 5, "sessions_started": 5, "sessions_ended": 4, "subscribers": 1,
			"sent_bytes": 5, "received_bytes": 5, "transmitted_bytes": 5,
			"announces_peak": 5, "subscriptions_peak": 5, "tracks_peak": 5,
			"wire_tx": 5, "wire_rx": 5, "wire_lost": 5, "credit_stalls": 5, "credit_stalled_us": 5,
			"credit_held_readers_us": 5, "credit_held_evicted_us": 5, "cwnd_blocked_us": 5, "pacing_blocked_us": 5,
			"routes": {
				"changed": 3, "rewritten": 3, "sent": withdrawals, "received": withdrawals,
				"refused": { "path": 2, "scope": 2, "looped": 2 },
				"closed": { "stalled": 2, "overrun": 2, "malformed": 2, "role": 2, "unasked": 2, "other": 2 },
			},
		}),
		&["/subscribers"],
	);
}

#[test]
fn a_path_announced_on_two_nodes_reads_its_earliest_start() {
	let (mut merged, key) = hand_merged::<Usage>();
	let usage = |since, publishers: &[&str]| {
		let mut usage = Usage::default();
		usage.subscriber.announces_started = 1;
		usage.announced.subscriber = Some(since);
		usage.publishers = publishers.iter().copied().map(String::from).collect();
		usage
	};
	let path = Path::from_static(".stats/node/b");
	merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), "b".parse().unwrap(), true);
	let second = (path, "b".parse().unwrap());
	merged
		.nodes
		.get_mut(&key)
		.unwrap()
		.observe(BTreeMap::from([("live".to_string(), usage(2_000, &["z", "a"]))]));
	merged
		.nodes
		.get_mut(&second)
		.unwrap()
		.observe(BTreeMap::from([("live".to_string(), usage(1_000, &["a", "b"]))]));
	assert_eq!(merged.merged()["live"].announced.subscriber, Some(1_000));
	assert_eq!(merged.merged()["live"].publishers, ["a", "b", "z"]);

	// The earlier node leaves: its start goes with it.
	merged.nodes.get_mut(&second).unwrap().depart();
	assert_eq!(merged.merged()["live"].announced.subscriber, Some(2_000));
	assert_eq!(merged.merged()["live"].publishers, ["a", "z"]);
}

/// A re-resolve or a minted reconnect can land on a relay still behind the node's newest snapshot;
/// its older counters neither fold as a reset nor settle whether the node restarted.
#[test]
fn a_snapshot_behind_the_newest_is_dropped() {
	let origin = produce_origin();
	let mut merged = Merged::<Keyed<Totals>>::new(origin.consume(), &Config::new(), "p".into());
	let path = Path::from_static(".stats/node/a");
	let snapshot = |stamp, bytes| {
		let mut totals = Totals::default();
		totals.publisher.bytes = bytes;
		moq_json::Timed::new(
			TotalsFrame::from([(String::new(), totals)]),
			Timestamp::from_millis(stamp).unwrap(),
		)
	};
	let mut retired = TotalsFrame::new();
	let announce = |merged: &mut Merged<_>| {
		let identity = moq_net::fuzz::minted_identity();
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), identity.clone(), true);
		(path.clone(), identity)
	};

	let first = announce(&mut merged);
	let node = merged.nodes.get_mut(&first).unwrap();
	assert!(node.observe_snapshot(snapshot(5, 100), &mut retired));
	assert!(!node.observe_snapshot(snapshot(3, 60), &mut retired));
	assert!(node.observe_snapshot(snapshot(5, 100), &mut retired), "a replay");

	let second = announce(&mut merged);
	let node = merged.nodes.get_mut(&second).expect("the reconnect adopts the entry");
	assert!(!node.observe_snapshot(snapshot(3, 60), &mut retired));
	assert!(node.observe_snapshot(snapshot(6, 110), &mut retired));
	assert!(retired.is_empty(), "the same node did not restart");
	assert_eq!(merged.merged()[""].publisher.bytes, 110);
}
