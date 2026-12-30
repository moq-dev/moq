use std::collections::BTreeMap;

use moq_net::stats::{Registry, Tier};
use moq_net::{Identity, Timestamp, broadcast, track};

use super::*;
use crate::{PrefixFrame, PresenceFrame, TotalsFrame};

mod finish;
mod path_lifetime;
mod rollup;
mod root_views;

/// The group budget every stats track has under test, small enough that a test
/// overflows it with a handful of paths.
pub(super) const MAX_GROUP_BYTES: u64 = 64 * 1024;

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// A drain at the current instant in interval `group`, of a second each.
fn stamp(group: u64) -> Stamp {
	Stamp {
		at: kio::clock::now(),
		timestamp: Timestamp::from_secs(group).unwrap(),
		group,
	}
}

/// A session labeled `label` on the default tier.
fn session(registry: &Registry, label: &'static str) -> moq_net::stats::Session {
	let info = moq_net::stats::SessionInfo::new(Path::from_static(label));
	registry.tier(Tier::default()).session(info)
}

/// The publisher of the whole node's view.
fn node(top: &mut Option<View>) -> &mut NodePublisher {
	top.as_mut()
		.expect("the empty level is held")
		.node
		.as_mut()
		.expect("announced")
}

/// A drain of `registry` to `.stats/node` on `origin` at depth 0, unless `edit` changes the task,
/// with that broadcast announced.
fn new_drain(registry: Registry, origin: origin::Producer, edit: impl FnOnce(&mut Task)) -> Drain {
	let mut task = Task {
		_whole: registry.level(Path::empty()),
		registry,
		origin,
		prefix: Path::from_static(".stats"),
		node: None,
		depth: 0,
		linger: DEFAULT_LINGER,
		interval: Duration::from_secs(1),
		observer: None,
	};
	edit(&mut task);
	let mut drain = Drain::new(task);
	drain.collect();
	drain
}

/// Dropping a track nobody wants ends it cleanly, and a reader that joined a served track
/// before the drop is handed to the broadcast's handler as a fresh request rather than failing.
#[kio::test]
async fn dropping_an_unwanted_track_serves_a_late_reader_again() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut requests = broadcast.requests();
	let consumer = broadcast.consume();
	let frame = |n| Frame {
		entries: vec![(Path::from_static("a"), n)],
	};

	let mut snapshot = Snapshot::<Frame<u64>>::new(broadcast.create_track("t.json", info()).unwrap(), config());
	snapshot.update(&frame(1), stamp(1)).unwrap();
	assert!(snapshot.unwanted(), "nobody reads it yet");
	let demand = snapshot.track.as_ref().unwrap().demand();
	drop(snapshot);
	assert!(matches!(demand.closed().await, Ok(())));

	// Served from a request, as only such a track is asked for again once dropped while read.
	let first = consumer.track("t.json").unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let mut snapshot = Snapshot::<Frame<u64>>::new(request.accept(info()), config());
	drop(first.await.unwrap());
	snapshot.update(&frame(1), stamp(1)).unwrap();
	assert!(snapshot.unwanted());
	// Joins after the unwanted reading the drain acted on.
	let reader = consumer.track("t.json").unwrap().subscribe(None).await.unwrap();
	drop(snapshot);
	let again = requests.requested_track().await.unwrap();
	assert_eq!(again.name(), "t.json");
	drop(reader);
}

/// A joiner once the deltas outweigh the track's ratio gets a fresh snapshot group in
/// the next interval, even of an unchanged value, and deltas resume in it.
#[test]
fn a_joiner_over_the_ratio_gets_a_snapshot_next_interval() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	// Uncompressed, so the refresh ratio is judged on the plain frame sizes below.
	let track = broadcast
		.create_track("t.json", info().with_compression(moq_net::track::Compression::None))
		.unwrap();
	let mut snapshot = Snapshot::<Frame<u64>>::new(track.clone(), moq_json::snapshot::Config::default());
	let frame = |n| Frame {
		entries: vec![(Path::from_static("a"), n)],
	};
	let mut cursor = track.subscribe(None);
	let refreshing = |track: &track::Producer| track.demand().poll_refresh(&kio::Waiter::noop()).is_ready();

	// A 7 byte snapshot and nine 7 byte deltas: past eight snapshots.
	for n in 0..10 {
		snapshot.update(&frame(n), stamp(5)).unwrap();
	}
	assert_eq!(snapshot.largest, Some(5_000));
	let Poll::Ready(Ok(Some(first))) = cursor.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("expected the first group");
	};
	let _late = track.subscribe(None);
	assert!(refreshing(&track), "the join asks for a fresh group");

	// The interval already has its group, so the snapshot waits for the next one.
	assert!(snapshot.update(&frame(9), stamp(5)).unwrap().is_none());
	assert_eq!(snapshot.largest, Some(5_000));

	assert!(
		snapshot.update(&frame(9), stamp(6)).unwrap().is_some(),
		"restated though unchanged"
	);
	assert_eq!(snapshot.largest, Some(6_000), "started at its drain's timestamp");
	assert_eq!(
		first.end(),
		Some(6_000),
		"a lite-07 reader accounts the span between them"
	);
	assert!(snapshot.update(&frame(10), stamp(6)).unwrap().is_some());
	assert_eq!(snapshot.largest, Some(6_000), "the next change is a delta");
}

#[test]
fn an_unusable_config_is_refused() {
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	for micros in [0, 999] {
		let built =
			Producer::new(Config::new(origin.clone(), test_registry()).with_interval(Duration::from_micros(micros)));
		assert!(matches!(built, Err(crate::Error::ShortInterval)));
	}
	let built = Producer::new(Config::new(origin.clone(), test_registry()).with_prefix(moq_net::Prefix::all()));
	assert!(matches!(built, Err(crate::Error::EmptyPrefix)));
	for registry in [Registry::disabled(), Registry::aggregate(Default::default())] {
		let built = Producer::new(Config::new(origin.clone(), registry));
		assert!(matches!(built, Err(crate::Error::NotFull)));
	}
	let registry = Registry::new(moq_net::stats::Config::new().with_exclude(".stats/other".parse().unwrap()));
	let built = Producer::new(Config::new(origin, registry));
	assert!(matches!(built, Err(crate::Error::MeteredPrefix)));
}

/// The advertised path appends a multi-segment node and drops an empty one.
#[tokio::test(start_paused = true)]
async fn the_node_names_its_broadcast() {
	for (node, path) in [
		(None, ".stats/node"),
		(Some(""), ".stats/node"),
		(Some("sjc/1"), ".stats/node/sjc/1"),
	] {
		let (_producer, origin) = test_producer(node);
		assert_eq!(announced(&origin).await.0, path);
	}
}

/// A name no track could have is refused, as is a prefix deeper than any path.
#[tokio::test(start_paused = true)]
async fn an_unknown_track_is_refused() {
	let (_producer, origin) = test_producer(None);
	let (_, broadcast) = announced(&origin).await;
	let deep = ["a"; Path::MAX_PARTS + 1].join("/");
	// No `Path` holds it, so the name is spelled as `prefix_track` would.
	let deep = format!("{deep}/{}", prefix_track(Path::empty()));
	for name in ["bogus.json", "publisher.json", &deep] {
		let subscribing = broadcast.track(name).unwrap().subscribe(None);
		let (refused, ()) = tokio::join!(subscribing, drive_tick());
		assert!(
			matches!(refused, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			"{name}"
		);
	}
}

/// A relay origin, and the cache pool its copies are billed to.
fn relay() -> (origin::Producer, moq_net::cache::Pool) {
	let mut config = origin::Config::default();
	// A relay carries what it learned on to its other peers (moq-lite-07).
	config.proxy = true;
	let pool = config.pool.clone();
	let (origin, driver) = origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	(origin, pool)
}

/// Drive `drain` until `future` resolves.
async fn pumping<T>(drain: &mut Drain, future: impl std::future::Future<Output = T>) -> T {
	pumping_at(drain, Instant::now(), future).await
}

/// Drive `drain` at `now` until `future` resolves, one interval of frame time
/// per drain, as the publish task would.
async fn pumping_at<T>(drain: &mut Drain, now: Instant, future: impl std::future::Future<Output = T>) -> T {
	let mut future = std::pin::pin!(future);
	for _ in 0..1000 {
		drain.collect();
		drain.publish(now);
		if let Some(result) = futures_util::FutureExt::now_or_never(future.as_mut()) {
			return result;
		}
		tokio::time::advance(drain.task.interval).await;
	}
	panic!("protocol request did not settle while pumping the stats producer");
}

/// Serve `upstream` to `downstream` over an in-memory `version` session.
async fn link(
	upstream: &origin::Producer,
	downstream: &origin::Producer,
	version: moq_net::Version,
) -> [moq_net::Session; 2] {
	metered_link(upstream, downstream, version, Default::default()).await
}

async fn metered_link(
	upstream: &origin::Producer,
	downstream: &origin::Producer,
	version: moq_net::Version,
	session: moq_net::stats::Session,
) -> [moq_net::Session; 2] {
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = moq_net::transport::memory::pair(config);
	let client = moq_net::Client::new()
		.with_versions(version.into())
		.with_subscriber(downstream.clone().with_link(origin::Link::Peer));
	let server = moq_net::Server::new()
		.with_stats(session)
		.with_versions(version.into())
		.with_publisher(upstream.consume().with_hidden(true));
	let client = async {
		let (session, driver) = client.connect(kio::clock::now(), client_transport).await.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		session
	};
	let server = async {
		let (session, driver) = server
			.accept(kio::clock::now(), std::sync::Arc::new(server_transport))
			.await
			.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		session
	};
	let (a, b) = tokio::join!(client, server);
	[a, b]
}

/// Real protocol relays keep their idle track cache while upstream presence
/// is reclaimed. A re-hold must refresh that cache before exposing any frame.
#[tokio::test(start_paused = true)]
async fn reheld_wire_presence_refreshes_two_relay_caches() {
	for version in ["moq-lite-06", "moq-lite-07"].map(|value| value.parse().unwrap()) {
		let registry = Registry::new(moq_net::stats::Config::new());
		let origin = produce_origin();
		let mut drain = new_drain(registry.clone(), origin.clone(), |task| {
			task.interval = Duration::from_millis(10);
		});
		let (middle, middle_cache) = relay();
		let (edge, edge_cache) = relay();
		let _links = [
			link(&origin, &middle, version).await,
			link(&middle, &edge, version).await,
		];
		let session = session(&registry, "room");
		let counters = moq_net::transport::Wire::new();
		let _wire = session.wire(counters.clone());
		let store = |n: u64| {
			counters.set_sent_bytes(n);
			counters.set_received_bytes(n * 2);
		};
		store(40);
		drain.collect();
		drain.publish(Instant::now());
		let consumer = edge.consume().with_hidden(true);
		let mut events = consumer.routes();
		let (route, active) = next_update(&mut events).await.unwrap();
		assert!(active);
		assert_eq!(route.prefix.as_str(), ".stats/node");
		let broadcast = consumer.request(".stats/node", None).await.unwrap();
		let name = presence_track(moq_net::Path::from_static("room"));
		let mut previous = None;
		// The earlier hold's first group, which it finished.
		let mut earlier = None;
		for (reading, delta) in [(40, 11), (1_000, 7)] {
			store(reading);
			let track = broadcast.track(&name).unwrap();
			let mut reader = moq_json::snapshot::Consumer::<PresenceFrame>::new(track.clone(), Default::default());
			pumping(&mut drain, track.info()).await.unwrap();
			let mut cursor = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(None))
				.await
				.unwrap();
			let group = pumping(&mut drain, cursor.recv_group()).await.unwrap().unwrap();
			if let Some(old) = previous {
				assert!(group.start > old, "re-hold must have a fresh group identity");
			}
			// lite-06 carries a drop as OLD, which no history reader is owed.
			if let Some(old) = earlier.replace(group.start)
				&& version.to_string() != "moq-lite-06"
			{
				// The edge still caches the earlier hold's finished groups. The re-hold drops
				// the keys below its first group rather than skipping them, so a history reader
				// still gets one, and no skip contradicts it.
				let history = track::Subscription::default()
					.with_ranges([track::Range::from(track::Start::Time(old)).with_order(track::Order::Ascending)]);
				let mut ordered = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(history))
					.await
					.unwrap()
					.ordered();
				let item = match pumping(&mut drain, ordered.next_item()).await.unwrap().unwrap() {
					track::Item::Group(cached) => format!("group {}", cached.start),
					track::Item::Gap { range, error, .. } => format!("gap {range:?} {error}"),
					_ => "another item".to_string(),
				};
				assert_eq!(
					item,
					format!("group {old}"),
					"{version}: the earlier hold's cached group"
				);
			}
			drop(group);
			drop(cursor);
			let initial = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
			assert_eq!(
				(initial[""].wire_tx, initial[""].wire_rx),
				(0, 0),
				"a cache exposed an earlier hold's bytes"
			);
			store(reading + delta);
			drain.collect();
			drain.publish(Instant::now());
			let next = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
			assert_eq!((next[""].wire_tx, next[""].wire_rx), (delta, delta * 2));
			// Cross the codec's group budget naturally, leaving a completed
			// group cached when unsubscribe aborts the still-open last group.
			for extra in 1..=300 {
				store(reading + delta + extra);
				let next = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
				assert_eq!(
					(next[""].wire_tx, next[""].wire_rx),
					(delta + extra, (delta + extra) * 2)
				);
			}
			let mut cursor = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(None))
				.await
				.unwrap();
			previous = Some(pumping(&mut drain, cursor.recv_group()).await.unwrap().unwrap().start);
			drop(cursor);
			drop(reader);
			for _ in 0..100 {
				tokio::task::yield_now().await;
				drain.collect();
				drain.publish(Instant::now());
				if node(&mut drain.top).presence.is_empty() {
					break;
				}
			}
			assert!(
				node(&mut drain.top).presence.is_empty(),
				"relays must release upstream demand while retaining their idle cache"
			);
			assert!(
				middle_cache.used() > 0 && edge_cache.used() > 0,
				"idle cache: middle={} edge={}",
				middle_cache.used(),
				edge_cache.used()
			);
		}
		let total = node(&mut drain.top).totals.sums.tiers[&Tier::default()]
			.current
			.sessions;
		assert_eq!(
			(total.wire_tx, total.wire_rx),
			(1_307, 2_614),
			"broadcast totals never reset on re-hold"
		);
	}
}

/// A reader that waits for late groups reads a stats group to its end even when the next
/// group lands first, as it can on a relay when the group's finish trails the next
/// group's stream. A cut there would drop the deltas a counter's reader needs.
#[tokio::test(start_paused = true)]
async fn a_patient_reader_waits_for_a_finish_behind_the_next_group() {
	for version in ["moq-lite-06", "moq-lite-07"].map(|value| value.parse().unwrap()) {
		let origin = produce_origin();
		let route = origin
			.route(Path::from_static(".stats/node"), origin::RouteOptions::default())
			.unwrap();
		let track = route.broadcast().create_track("t.json", info()).unwrap();
		let (middle, _middle_cache) = relay();
		let (edge, _edge_cache) = relay();
		let _links = [
			link(&origin, &middle, version).await,
			link(&middle, &edge, version).await,
		];
		let at = |secs| Timestamp::from_secs(secs).unwrap();
		let mut first = track
			.append_group(moq_net::frame::Frame::new(at(1), b"{}".to_vec()))
			.unwrap();

		let consumer = edge.consume().with_hidden(true);
		let remote = consumer.request(".stats/node", None).await.unwrap();
		let patient = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
			min: None,
			max: Some(Duration::from_secs(10)),
		})]);
		let mut ordered = remote
			.track("t.json")
			.unwrap()
			.subscribe(patient)
			.await
			.unwrap()
			.ordered();
		// Keys below where the subscription began were never this reader's.
		let mut reading = ordered.next_group().await.unwrap().unwrap();
		assert_eq!(reading.read_frame().await.unwrap().unwrap().payload, b"{}".as_slice());
		first
			.write_frame(moq_net::frame::Frame::new(at(2), b"{\"a\":1}".to_vec()))
			.unwrap();
		assert_eq!(
			reading.read_frame().await.unwrap().unwrap().payload,
			b"{\"a\":1}".as_slice()
		);

		let second = track
			.append_group(moq_net::frame::Frame::new(at(3), b"{\"a\":1}".to_vec()))
			.unwrap();
		// A latest-only reader at the edge sees the next group arrive there.
		let mut latest = remote.track("t.json").unwrap().subscribe(None).await.unwrap();
		while latest.recv_group().await.unwrap().unwrap().start != second.start {}
		let after_first = first.start + 1;
		first.finish().unwrap();
		assert!(
			reading.read_frame().await.unwrap().is_none(),
			"{version}: the group ends cleanly"
		);
		// Lite-06 has no SUBSCRIBE_SKIP, so its publisher names the keys between the two groups
		// with a drop, which reads as superseded: a gap before the next group, never over the
		// first.
		if version == "moq-lite-06".parse().unwrap() {
			match ordered.next_item().await.unwrap().unwrap() {
				track::Item::Gap { range, .. } => assert_eq!(range, after_first..second.start, "{version}"),
				track::Item::Group(group) => panic!("{version}: group {} with no gap before it", group.start),
				_ => panic!("{version}: unexpected item"),
			}
		}
		match ordered.next_item().await.unwrap().unwrap() {
			track::Item::Group(group) => assert_eq!(group.start, second.start, "{version}"),
			track::Item::Gap { range, error, .. } => panic!("{version}: groups {range:?} given up: {error}"),
			_ => panic!("{version}: unexpected item"),
		}
	}
}

/// Distinct paths under `prefix` whose JSON overflows [`MAX_GROUP_BYTES`], since
/// one path holds at most [`Path::MAX_BYTES`].
fn oversized_paths(prefix: &str) -> Vec<Path> {
	let filler = "a".repeat(Path::MAX_BYTES - 16);
	(0..=MAX_GROUP_BYTES as usize / filler.len())
		.map(|i| Path::new(&format!("{prefix}{i}/{filler}")).unwrap())
		.collect()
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

fn test_producer(node: Option<&str>) -> (Producer, origin::Producer) {
	let origin = produce_origin();
	let producer = crate::produce::spawned(Producer::new(
		Config::new(origin.clone(), test_registry()).with_node(node.map(|s| Path::try_from(s.to_string()).unwrap())),
	));
	(producer, origin)
}

/// Kept-alive handles from [`feed`]: dropping them closes the subscription and the
/// announce (bumping the `_closed` counters).
#[expect(dead_code, reason = "held for their drop, never read")]
struct Feed {
	announced: origin::Routes,
	source: origin::Route,
	consumer: broadcast::Consumer,
	sub: Option<track::Subscriber>,
}

/// Drive a tagged egress broadcast so `registry` records publisher-side traffic on
/// `path` under `tier`. The local publisher (ingress) is left untagged, so only the
/// egress (publisher) counters move, matching how a relay bills read-out traffic.
///
/// Announces the broadcast; if `subscribe`, opens one subscription and reads a group
/// of `frames` frames of `frame_size` bytes each (so `bytes`/`frames`/`groups` move).
async fn feed(registry: &Registry, tier: Tier, path: &str, subscribe: bool, frames: usize, frame_size: usize) -> Feed {
	let ctx = registry
		.tier(tier)
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("feed")));
	let origin = produce_origin();
	// Egress (publisher side) is tagged; the local publisher stays untagged.
	let egress = origin.consume().with_stats(ctx);

	let mut announced = egress.routes();
	let source = origin
		.route(path, moq_net::origin::RouteOptions::default())
		.expect("route");
	let producer = source.broadcast().create_track("video", timed()).expect("create_track");

	let (_, active) = next_update(&mut announced).await.expect("announce");
	assert!(active);
	let consumer = egress.request(path, None).await.expect("resolve");

	let sub = if subscribe {
		let mut sub = consumer
			.track("video")
			.expect("track")
			.subscribe(None)
			.await
			.expect("subscribe");

		if frames > 0 {
			let mut group = producer
				.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; frame_size]))
				.expect("group");
			for _ in 1..frames {
				group
					.write_frame(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; frame_size]))
					.expect("write");
			}
			group.finish().expect("close");

			let mut group = sub.recv_group().await.expect("recv").expect("group");
			while group.read_frame().await.expect("read").is_some() {}
		}
		Some(sub)
	} else {
		None
	};

	Feed {
		announced,
		source,
		consumer,
		sub,
	}
}

/// Awaits the stats announce and returns its broadcast.
async fn announced(origin: &origin::Producer) -> (String, moq_net::broadcast::Consumer) {
	let mut consumer = origin.consume().with_hidden(true).routes();
	tokio::time::advance(Duration::from_millis(1)).await;
	let (update, active) = next_update(&mut consumer).await.expect("expected announce");
	assert!(active);
	let broadcast = origin.consume().request(&update.prefix, None).await.expect("resolve");
	(update.prefix.as_str().to_string(), broadcast)
}

/// Advance past one publish interval so the task drains and writes frames.
async fn drive_tick() {
	tokio::time::advance(Duration::from_millis(1100)).await;
	// Yield several times to let the task wake, drain the registry, write
	// the frames, and re-await the next tick.
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
}

/// The latest buffered frame on bucket `bucket`'s track.
async fn read_bucket(broadcast: &moq_net::broadcast::Consumer, bucket: &str) -> crate::BucketFrame {
	let track = broadcast
		.track(
			&crate::listed_bucket_track(broadcast, &moq_net::Path::new(bucket).unwrap())
				.await
				.expect("listed"),
		)
		.expect("track");
	let mut reader = moq_json::snapshot::Consumer::<crate::BucketFrame>::new(track, Default::default());
	reader.latest().await.expect("read").expect("frame").value
}

/// The default tier's egress per path on the depth-0 bucket's latest frame.
async fn read_egress(broadcast: &moq_net::broadcast::Consumer) -> BTreeMap<String, Traffic> {
	let mut frame = read_bucket(broadcast, "").await;
	let bucket = frame.tiers.remove("").unwrap_or_default();
	bucket
		.paths
		.into_iter()
		.map(|(path, usage)| (path, usage.publisher))
		.collect()
}

/// A snapshot reader over a stats track, polled without blocking.
struct Reader<T>(moq_json::snapshot::Consumer<T>);

impl<T: serde::de::DeserializeOwned + Unpin> Reader<T> {
	fn new(track: track::Consumer) -> Self {
		Self(moq_json::snapshot::Consumer::new(track, Default::default()))
	}

	/// The next reconstructed state, `None` once nothing more is buffered.
	fn try_next(&mut self) -> Option<T> {
		match self.0.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(value))) => Some(value.value),
			Poll::Ready(Err(err)) => panic!("read: {err}"),
			Poll::Ready(Ok(None)) | Poll::Pending => None,
		}
	}

	/// The newest buffered state, `None` when nothing is buffered.
	fn try_last(&mut self) -> Option<T> {
		let mut last = None;
		while let Some(value) = self.try_next() {
			last = Some(value);
		}
		last
	}
}

async fn reader<T: serde::de::DeserializeOwned + Unpin>(
	broadcast: &moq_net::broadcast::Consumer,
	name: &str,
) -> Reader<T> {
	let track = broadcast.track(name).expect("track");
	let reader = Reader::new(track.clone());
	track.info().await.expect("subscribe");
	reader
}

/// The latest buffered totals frame.
async fn read_totals(broadcast: &moq_net::broadcast::Consumer) -> TotalsFrame {
	let track = broadcast.track(crate::TOTALS_TRACK).expect("track");
	let mut reader = moq_json::snapshot::Consumer::<TotalsFrame>::new(track, Default::default());
	reader.latest().await.expect("read").expect("frame").value
}

/// The default tier's totals in the latest buffered totals frame.
async fn default_totals(broadcast: &moq_net::broadcast::Consumer) -> Totals {
	read_totals(broadcast).await.get("").cloned().unwrap_or_default()
}

/// The next presence state off a track, `None` once nothing more is buffered.
fn try_presence(track: &mut Reader<PresenceFrame>) -> Option<PresenceFrame> {
	track.try_next()
}

async fn subscribe(broadcast: &moq_net::broadcast::Consumer, name: &str) -> track::Ordered {
	broadcast
		.track(name)
		.expect("track")
		.subscribe(None)
		.await
		.expect("subscribe")
		.ordered()
}

/// The same, without blocking: `None` once nothing more is buffered.
fn try_next_frame(track: &mut track::Ordered) -> Option<moq_net::frame::Frame> {
	use futures_util::FutureExt;
	let mut group = track.next_group().now_or_never()?.expect("ok")?;
	group.read_frame().now_or_never()?.expect("ok")
}

/// A drain that runs late is numbered by its schedule, so the next on-time
/// drain still opens its own group and publishes its readout on the plain
/// track, which writes every frame as a fresh group.
#[tokio::test(start_paused = true)]
async fn a_late_drain_leaves_the_next_its_own_interval() {
	// Schedule the drains a millisecond before an interval boundary.
	let phase = since_epoch(kio::clock::now()).as_millis() % 1000;
	tokio::time::advance(Duration::from_millis(((1999 - phase) % 1000) as u64)).await;

	let origin = produce_origin();
	let producer = node_producer(&origin);
	let session = session(producer.registry(), "acme/live");
	let counters = moq_net::transport::Wire::new();
	let _wire = session.wire(counters.clone());
	let step = async |millis: u64| {
		tokio::time::advance(Duration::from_millis(millis)).await;
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
	};
	// The first drain announces the broadcast.
	step(0).await;
	let broadcast = origin
		.consume()
		.request(".stats/node/sjc", None)
		.await
		.expect("resolve");
	let mut totals = reader::<TotalsFrame>(&broadcast, crate::TOTALS_TRACK).await;
	let mut sent = |bytes: u64| {
		counters.set_sent_bytes(bytes);
		totals
			.try_last()
			.map(|frame| frame.get("").expect("the default tier").sessions.wire_tx)
	};

	sent(1);
	// Two milliseconds late, past the boundary into the next drain's interval.
	step(1002).await;
	assert_eq!(sent(2), Some(1));
	step(998).await;
	assert_eq!(sent(3), Some(2), "the on-time drain publishes its readout");
}

/// Group numbers count intervals at full resolution: drains an interval apart
/// get consecutive numbers whatever the phase, even for an interval that is not
/// a whole number of the timestamp's milliseconds.
#[tokio::test(start_paused = true)]
async fn drains_an_interval_apart_never_share_a_number() {
	let interval = Duration::from_micros(1500);
	let drain = new_drain(Registry::new(moq_net::stats::Config::new()), produce_origin(), |task| {
		task.interval = interval;
	});
	let start = kio::clock::now();
	for phase in (0..1500).step_by(100) {
		let at = start.saturating_add(Duration::from_micros(phase));
		assert_eq!(
			drain.stamp(at.saturating_add(interval)).group,
			drain.stamp(at).group + 1,
			"phase {phase}us"
		);
	}
}

/// A producer on `origin` publishing as node `sjc` at depth 0.
fn node_producer(origin: &origin::Producer) -> Producer {
	crate::produce::spawned(Producer::new(
		Config::new(origin.clone(), test_registry()).with_node(Path::from_static("sjc")),
	))
}

/// A restart while the old identity is still announced (a route the mesh
/// has not withdrawn yet) takes the path at once: the newer identity restarts
/// it, so a reader re-requests the new broadcast instead of stalling on the
/// old one, while the old subscription stays on the old identity.
#[tokio::test(start_paused = true)]
async fn restart_replaces_a_still_announced_identity() {
	let origin = produce_origin();
	let mut events = origin.consume().with_hidden(true).routes();

	let first = node_producer(&origin);
	let _f1 = feed(first.registry(), Tier::default(), "foo/bar", true, 1, 100).await;
	drive_tick().await;
	let [(path, true, before)] = &take_identities(&mut events)[..] else {
		panic!("expected one announce");
	};
	let stats = origin.consume().request(path.as_str(), None).await.expect("resolve");
	let mut old = subscribe(
		&stats,
		&crate::listed_bucket_track(&stats, &moq_net::Path::from_static(""))
			.await
			.expect("listed"),
	)
	.await;
	while try_next_frame(&mut old).is_some() {}

	let second = node_producer(&origin);
	let _f2 = feed(second.registry(), Tier::default(), "foo/bar", true, 1, 30).await;
	drive_tick().await;
	let [(started, true, after)] = &take_identities(&mut events)[..] else {
		panic!("expected the new identity to restart the path");
	};
	assert_eq!(started, path);
	assert_ne!(after, before);
	drop(old);

	let stats = origin.consume().request(path.as_str(), None).await.expect("resolve");
	assert_eq!(read_egress(&stats).await["foo/bar"].bytes, 30);
}

/// A publisher first run after every producer clone dropped announces
/// nothing, so it cannot take the path from a newer producer.
#[tokio::test(start_paused = true)]
async fn a_publisher_run_after_its_producer_dropped_announces_nothing() {
	let origin = produce_origin();
	let mut events = origin.consume().with_hidden(true).routes();

	let (stale, publisher) =
		Producer::new(Config::new(origin.clone(), test_registry()).with_node(Path::from_static("sjc"))).unwrap();
	drop(stale);

	let _newer = node_producer(&origin);
	drive_tick().await;
	let [(_, true, _)] = &take_identities(&mut events)[..] else {
		panic!("expected the newer producer's announce");
	};

	publisher.run().await;
	drive_tick().await;
	assert_eq!(take_identities(&mut events), []);
}

/// Cancelling a running publisher ends its tracks deliberately, so a reader
/// sees the track finish rather than drop.
#[tokio::test(start_paused = true)]
async fn a_cancelled_publisher_finishes_its_tracks() {
	let origin = produce_origin();
	let (_producer, publisher) =
		Producer::new(Config::new(origin.clone(), test_registry()).with_node(Path::from_static("sjc"))).unwrap();
	let task = tokio::spawn(publisher.run());
	drive_tick().await;
	let (_, broadcast) = announced(&origin).await;
	let mut totals = subscribe(&broadcast, crate::TOTALS_TRACK).await;
	while try_next_frame(&mut totals).is_some() {}

	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	while let Some(group) = totals.next_group().await.expect("a finished track, not a dropped one") {
		drop(group);
	}
}

#[tokio::test(start_paused = true)]
async fn short_lived_sub_is_surfaced_alongside_activity_windows() {
	// A subscription that opens AND closes within a single drain window
	// must still surface as a complete broadcasts start/end cycle. The
	// cumulative counters retain broadcasts_started=1/broadcasts_ended=1, and the
	// entry surfaces because it moved, even though it's net-idle by drain time.
	let origin = produce_origin();
	let registry = moq_net::stats::Config::new().with_activity_windows([Tier::default()], 1);
	let producer = spawned(Producer::new(Config::new(
		origin.clone(),
		Registry::new(registry.with_exclude(".stats".parse().unwrap())),
	)));
	let activity = producer.registry().activity_windows().unwrap();
	{
		// Subscribe, read one 123-byte frame, then drop everything within the
		// first interval so the open and close both land before the drain.
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 123).await;
		assert_eq!(activity.snapshot().unwrap().windows[0].end, None);
	}

	// A read between close and the publisher tick must leave the final traffic row intact.
	let closed = activity.snapshot().unwrap();
	assert_eq!(closed.windows[0].end, Some(Instant::now()));
	drive_tick().await;
	assert_eq!(activity.snapshot().unwrap().windows[0].end, closed.windows[0].end);

	let (_, broadcast) = announced(&origin).await;
	let frame = read_egress(&broadcast).await;
	let snap = frame.get("foo/bar").expect("foo/bar entry");
	// One session opened then closed a subscription within the drain.
	assert_eq!(snap.subscriptions_started, 1);
	assert_eq!(snap.subscriptions_ended, 1);
	assert_eq!(snap.broadcasts_started, 1, "one session subscribed");
	assert_eq!(snap.broadcasts_ended, 1);
	assert_eq!(snap.bytes, 123);
	assert_eq!(snap.frames, 1);
}

#[tokio::test(start_paused = true)]
async fn a_path_stays_in_the_frame_while_its_counters_live() {
	// The publisher holds `foo/bar` throughout while viewers come and go, so
	// the registry keeps its egress counters between them. A reader diffing
	// frames must see the path the whole time: if it vanished, its return
	// (carrying the first viewer's bytes) would look like a fresh entry.
	let (producer, origin) = test_producer(Some("sjc"));
	let registry = producer.registry();
	let data = produce_origin();
	let source = data
		.clone()
		.with_stats(session(registry, "publisher"))
		.route("foo/bar", moq_net::origin::RouteOptions::default())
		.expect("publish");
	let mut video = source.broadcast().create_track("video", timed()).expect("create_track");
	let egress = data.consume().with_stats(session(registry, "viewer"));

	async fn view(egress: &origin::Consumer, video: &mut track::Producer, size: usize) {
		let broadcast = egress.request("foo/bar", None).await.expect("resolve");
		let mut sub = broadcast
			.track("video")
			.expect("track")
			.subscribe(None)
			.await
			.expect("subscribe");
		let group = video
			.append_group(moq_net::frame::Frame::new(
				Timestamp::from_millis(video.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				vec![0u8; size],
			))
			.expect("group");
		group.finish().expect("close");
		let mut group = sub.recv_group().await.expect("recv").expect("group");
		while group.read_frame().await.expect("read").is_some() {}
	}

	view(&egress, &mut video, 1000).await;
	let (_, stats) = announced(&origin).await;
	for _ in 0..3 {
		drive_tick().await;
		let frame = read_egress(&stats).await;
		let snap = frame.get("foo/bar").expect("kept while its counters live");
		assert_eq!(snap.bytes, 1000);
		assert!(snap.is_idle(), "the viewer left");
	}

	view(&egress, &mut video, 500).await;
	drive_tick().await;
	let frame = read_egress(&stats).await;
	assert_eq!(frame["foo/bar"].bytes, 1500, "resumed, not restarted");

	// Once nothing holds the path the registry drops it, and so does the frame.
	drop((video, source));
	drive_tick().await;
	drive_tick().await;
	let frame = read_egress(&stats).await;
	assert!(
		!frame.contains_key("foo/bar"),
		"dropped with its counters, got {frame:?}"
	);

	// The totals keep its tail, so a reader that missed every frame while
	// the path lived still reads all of its traffic.
	let totals = default_totals(&stats).await;
	assert_eq!(totals.publisher.bytes, 1500);
	assert_eq!(totals.publisher.subscriptions_started, 2);
	assert_eq!(totals.publisher.active_subscriptions(), 0);
	assert_eq!(totals.subscriber.bytes, 1500, "the publisher's ingress");
	assert_eq!(
		totals.subscriber.announces_started, totals.subscriber.announces_ended,
		"the publisher left"
	);
	assert_eq!(totals.sessions.sessions_started, 2);
	assert_eq!(totals.sessions.active(), 1, "the publisher's session left with it");
}

/// A producer publishing each first path segment as a bucket track of
/// `.stats/node/sjc`.
fn bucketed_producer(linger: Duration) -> (Producer, origin::Producer) {
	let origin = produce_origin();
	let producer = crate::produce::spawned(Producer::new(
		Config::new(origin.clone(), test_registry())
			.with_node(Path::from_static("sjc"))
			.with_depth(1)
			.with_linger(linger),
	));
	(producer, origin)
}

/// Each root's view carries only the traffic under the root, named relative to
/// it, and the sessions scoped to it or beneath it, merging one label's rows.
#[tokio::test(start_paused = true)]
async fn each_root_sees_only_its_own_subtree() {
	let origin = produce_origin();
	let producer = crate::produce::spawned(Producer::new(
		Config::new(origin.clone(), test_registry()).with_linger(Duration::ZERO),
	));
	let registry = producer.registry();
	let session = |root: &'static str, label: &'static str| {
		registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static(label)).with_root(Path::from_static(root)))
	};
	let _a = session("a", "x");
	let _ab = session("a/b", "x");
	let c = session("c", "y");
	let _top = session("", "z");
	drive_tick().await;

	let view = |root: &str| format!("{root}/.stats/node");
	let follow = async |path: String| {
		let broadcast = origin.consume().request(path.as_str(), None).await.expect("announced");
		let mut bucket = crate::Consumer::new(broadcast).bucket(Path::empty()).unwrap();
		bucket.next().await.unwrap().expect("a first frame");
		bucket
	};
	let mut a = follow(view("a")).await;
	let mut ab = follow(view("a/b")).await;
	let mut c_view = follow(view("c")).await;
	// The empty level's view sees everything.
	let mut top = follow(".stats/node".to_string()).await;
	for (path, bytes) in [("a/live", 1), ("a/b/cam", 2), ("c/live", 4), ("d/live", 8)] {
		moq_net::fuzz::bump_publisher_bytes(registry, Path::from_static(path), &Tier::default(), bytes);
	}
	drive_tick().await;

	let read = async |bucket: &mut crate::consume::BucketConsumer| {
		let mut frame = bucket.next().await.unwrap().expect("a frame");
		frame.tiers.remove("").unwrap_or_default()
	};

	let a = read(&mut a).await;
	let paths: BTreeMap<_, _> = a
		.paths
		.iter()
		.map(|(path, usage)| (path.as_str(), usage.publisher.bytes))
		.collect();
	assert_eq!(
		paths,
		BTreeMap::from([("live", 1), ("b/cam", 2)]),
		"relative, nested root included"
	);
	assert_eq!(a.publisher.bytes, 3);
	assert_eq!(a.labels.len(), 1, "one label across two roots");
	assert_eq!(a.labels["x"].sessions_started, 2);

	let ab = read(&mut ab).await;
	let paths: Vec<_> = ab.paths.keys().map(String::as_str).collect();
	assert_eq!(paths, ["cam"]);
	assert_eq!(ab.labels["x"].sessions_started, 1, "a parent's session stays out");

	let c_view = read(&mut c_view).await;
	assert_eq!(c_view.publisher.bytes, 4);
	assert_eq!(c_view.labels.keys().collect::<Vec<_>>(), ["y"]);

	let top = read(&mut top).await;
	assert_eq!(top.publisher.bytes, 15);
	assert_eq!(
		top.labels["x"].sessions_started, 2,
		"the node merges one label across roots"
	);

	// A root whose last session leaves ends its broadcast once it lingers.
	let mut routes = origin.consume().with_hidden(true).routes();
	let live = |routes: &mut origin::Routes| {
		let mut live = None;
		while let Some(Some((update, active))) = futures_util::FutureExt::now_or_never(next_update(routes)) {
			if update.prefix.as_str() == view("c") {
				live = Some(active);
			}
		}
		live
	};
	assert_eq!(live(&mut routes), Some(true));
	drop(c);
	drive_tick().await;
	drive_tick().await;
	let ended = live(&mut routes) == Some(false);
	assert!(ended, "root c's view ended");
}

/// A label's sessions in two roots are two rows; one ending keeps its counts on
/// the label while the other stays, so a reader never sees the label go back.
#[tokio::test(start_paused = true)]
async fn a_label_keeps_an_ended_roots_counts() {
	let origin = produce_origin();
	let producer = crate::produce::spawned(Producer::new(Config::new(origin.clone(), test_registry())));
	let session = |root: &'static str| {
		producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static("x")).with_root(Path::from_static(root)))
	};
	let a = session("a");
	let _b = session("b");
	drive_tick().await;
	let broadcast = origin.consume().request(".stats/node", None).await.expect("node");
	let label = |frame: crate::BucketFrame| frame.tiers[""].labels["x"];
	let started = label(read_bucket(&broadcast, "").await);
	assert_eq!((started.sessions_started, started.sessions_ended), (2, 0));

	drop(a);
	for _ in 0..3 {
		drive_tick().await;
		let x = label(read_bucket(&broadcast, "").await);
		assert_eq!(
			(x.sessions_started, x.sessions_ended),
			(2, 1),
			"root a's row ended, not reset"
		);
	}
}

/// The announce events buffered so far in delivery order, as
/// `(path, active, identity)`.
fn take_identities(events: &mut origin::Routes) -> Vec<(String, bool, Identity)> {
	use futures_util::FutureExt;
	let mut out = Vec::new();
	while let Some(Some((update, active))) = next_update(events).now_or_never() {
		let identity = update.route.identity().clone();
		out.push((update.prefix.as_str().to_string(), active, identity));
	}
	out
}

/// A label held only by requests has no live session, but it stays in every
/// frame until its last request ends: dropping out would read as a reset, and
/// the next admission would then count the earlier ones twice.
#[tokio::test(start_paused = true)]
async fn request_root_stays_in_the_frame_while_held() {
	let (producer, origin) = test_producer(Some("sjc"));
	let first = producer
		.registry()
		.tier(Tier::default())
		.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
	drive_tick().await;
	let (_, broadcast) = announced(&origin).await;
	let handle = broadcast
		.track(
			&crate::listed_bucket_track(&broadcast, &moq_net::Path::from_static(""))
				.await
				.expect("listed"),
		)
		.expect("track");
	let mut track = moq_json::snapshot::Consumer::<crate::BucketFrame>::new(handle.clone(), Default::default());
	handle.info().await.expect("subscribe");
	let drain = |track: &mut moq_json::snapshot::Consumer<crate::BucketFrame>| {
		use futures_util::FutureExt;
		let mut frames = Vec::new();
		while let Some(frame) = track.next().now_or_never() {
			let frame = frame.expect("read").expect("frame").value;
			let labels = frame.tiers.get("").map(|bucket| &bucket.labels);
			frames.push(
				labels
					.and_then(|labels| labels.get("acme"))
					.map(|presence| presence.requests),
			);
		}
		frames
	};
	assert_eq!(drain(&mut track).last(), Some(&Some(1)));

	drive_tick().await;
	drive_tick().await;
	assert!(!drain(&mut track).contains(&None), "an idle request stays");

	let second = producer
		.registry()
		.tier(Tier::default())
		.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
	drive_tick().await;
	assert_eq!(drain(&mut track), [Some(2)]);

	drop(first);
	drop(second);
	drive_tick().await;
	drive_tick().await;
	assert_eq!(drain(&mut track), [None], "gone once the last request ends");
}

/// Subscribe to `label`'s presence track on `broadcast`, driving a tick so
/// the producer adopts the request.
async fn hold_presence(broadcast: &moq_net::broadcast::Consumer, label: &str) -> Reader<PresenceFrame> {
	let reader = Reader::new(
		broadcast
			.track(&presence_track(moq_net::Path::new(label).unwrap()))
			.expect("track"),
	);
	drive_tick().await;
	reader
}

/// Compare the actual JSON record bytes with the same flood sent individually.
#[tokio::test(start_paused = true)]
async fn outcome_flood_matches_counters() {
	use futures_util::FutureExt;
	use moq_net::stats::{Endpoint, Outcome, Refusal, RefusalKind};
	let (producer, origin) = test_producer(None);
	drive_tick().await;
	let (_, broadcast) = announced(&origin).await;
	let label = Path::from_static("acme");
	let mut reader = crate::Consumer::new(broadcast).outcomes(&label).unwrap();
	drive_tick().await;
	let handle = producer.registry().tier(Tier::default());
	let endpoint = Endpoint::new("/live", "quic");
	let refused = Refusal::new(&label, RefusalKind::Forbidden).with_endpoint(endpoint.clone());
	handle.refuse(Refusal::new(Path::empty(), RefusalKind::Expired));
	for _ in 0..10_000 {
		handle.refuse(refused.clone());
	}
	let mut codec = moq_json::stream::Encoder::new(Default::default());
	let mut bytes = 0;
	let mut unbounded = 0;
	for _ in 0..32 {
		let event = reader.next().await.unwrap().unwrap();
		assert!(
			matches!(&event, Outcome::Refused { reason: RefusalKind::Forbidden, endpoint: Some(got), .. } if got == &endpoint)
		);
		let size = codec.encode(&event).unwrap().len();
		bytes += size;
		unbounded = size * 10_000;
	}
	assert!(reader.next().now_or_never().is_none());
	drive_tick().await;
	let summary = reader.next().await.unwrap().unwrap();
	bytes += codec.encode(&summary).unwrap().len();
	let Outcome::Summary { refused: counts, .. } = summary else {
		panic!("expected overflow")
	};
	let total = producer.registry().snapshot().sessions()[0]
		.1
		.sessions_refused
		.forbidden;
	assert_eq!(total, 10_000);
	assert_eq!(counts.forbidden + 32, total);
	assert_eq!(counts.expired, 0);
	eprintln!("10,000 refusals: {bytes} bytes bounded, {} bytes unbounded", unbounded);
	assert!(bytes < unbounded);
	handle.refuse(refused);
	assert!(matches!(reader.next().await.unwrap(), Some(Outcome::Refused { .. })));
	assert!(reader.next().now_or_never().is_none());
	drop(producer);
	assert_eq!(reader.next().await.unwrap(), None);
}

/// A `limit` refusal keeps its reason on records, overflow summaries, and every counter.
#[tokio::test(start_paused = true)]
async fn limit_refusals_keep_their_reason() {
	use moq_net::stats::{Outcome, Refusal, RefusalKind};
	let (producer, origin) = test_producer(None);
	drive_tick().await;
	let (_, broadcast) = announced(&origin).await;
	let label = Path::from_static("acme");
	let consumer = crate::Consumer::new(broadcast.clone());
	let mut reader = consumer.outcomes(&label).unwrap();
	let mut totals = consumer.totals().unwrap();
	let mut presence = hold_presence(&broadcast, "acme").await;
	let mut local = producer.registry().outcomes(&label).unwrap();
	let handle = producer.registry().tier(Tier::default());
	for _ in 0..40 {
		handle.refuse(Refusal::new(&label, RefusalKind::Limit));
	}
	assert!(matches!(
		local.next().await,
		Outcome::Refused {
			reason: RefusalKind::Limit,
			..
		}
	));
	for _ in 0..32 {
		let event = reader.next().await.unwrap().unwrap();
		assert!(
			matches!(
				event,
				Outcome::Refused {
					reason: RefusalKind::Limit,
					..
				}
			),
			"{event:?}"
		);
	}
	drive_tick().await;
	let Some(Outcome::Summary { refused, .. }) = reader.next().await.unwrap() else {
		panic!("expected overflow")
	};
	assert_eq!((refused.limit, refused.refused), (8, 0));

	let mut last = None;
	while let Some(frame) = try_presence(&mut presence) {
		last = Some(frame);
	}
	let counts = last.expect("a presence frame")[""].sessions_refused;
	assert_eq!((counts.limit, counts.refused), (40, 0));
	loop {
		let frame = totals.next().await.unwrap().expect("a totals frame");
		let Some(total) = frame.get("") else { continue };
		let counts = total.sessions.sessions_refused;
		assert_eq!(counts.refused, 0);
		if counts.limit == 40 {
			break;
		}
	}
}

/// A label with no sessions and a prefix with no members are held open at zero, and reclaimed
/// once their last consumer leaves.
#[tokio::test(start_paused = true)]
async fn an_idle_presence_or_prefix_track_is_held_then_reclaimed() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = new_drain(registry.clone(), origin.clone(), |_| {});
	let mut tick = || {
		drain.collect();
		drain.publish(kio::clock::now());
		(node(&mut drain.top).presence.len(), node(&mut drain.top).prefixes.len())
	};
	let broadcast = origin.consume().request(".stats/node", None).await.expect("resolve");

	// Let the request reach the stats broadcast's queue before the drain.
	let handle = broadcast
		.track(&presence_track(moq_net::Path::from_static("")))
		.expect("track");
	let mut track = Reader::new(handle.clone());
	let beneath = broadcast
		.track(&prefix_track(Path::from_static("acme")))
		.expect("track");
	let mut prefix = Reader::new(beneath.clone());
	for _ in 0..8 {
		tokio::task::yield_now().await;
	}
	assert_eq!(tick(), (1, 1), "held");
	handle.info().await.expect("held");
	beneath.info().await.expect("held");
	assert_eq!(try_presence(&mut track), Some(PresenceFrame::new()), "held at zero");
	assert_eq!(last_prefix(&mut prefix), Some(PrefixFrame::new()), "held at zero");

	// Both record while held: the same subscription carries it.
	let _session = session(&registry, "");
	tokio::time::advance(Duration::from_secs(1)).await;
	tick();
	assert_eq!(try_presence(&mut track).expect("recorded")[""].active(), 1);
	moq_net::fuzz::bump_publisher_bytes(&registry, Path::from_static("acme/live"), &Tier::default(), 7);
	tokio::time::advance(Duration::from_secs(1)).await;
	tick();
	let frame = last_prefix(&mut prefix).expect("recorded");
	assert_eq!(frame[""].children["live"].publisher.bytes, 7);

	// The consumers leave: once the origin releases its copies (the track
	// linger), the next drain reclaims the holds.
	drop((track, prefix));
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
	tokio::time::advance(Duration::from_secs(31)).await;
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
	assert_eq!(tick(), (0, 0), "reclaimed");

	// A hold of the name adopted in the drain that released it, as when a reader joins just
	// as the drain drops the track, shares that drain's timestamp: it opens no group there,
	// rather than reuse the released hold's identity.
	let label = moq_net::Path::from_static("");
	let last = node(&mut drain.top).retired[&presence_track(label.clone())];
	let mut stamp = drain.stamp(kio::clock::now());
	stamp.timestamp = Timestamp::from_millis(last).unwrap();
	node(&mut drain.top).adopt_presence(&drain.report, label.clone(), None, stamp);
	let held = &node(&mut drain.top).presence[&label].output.snapshot;
	assert_eq!((held.largest, held.opened), (Some(last), None), "no group yet");

	// The next drain opens its group, and drops rather than skips the keys below it, where a
	// relay may still serve the released hold's groups.
	let history = track::Subscription::default()
		.with_ranges([track::Range::from(track::Start::Time(0)).with_order(track::Order::Ascending)]);
	let mut reader = broadcast
		.track(&presence_track(label.clone()))
		.expect("track")
		.subscribe(history)
		.await
		.expect("subscribe")
		.ordered();
	tokio::time::advance(Duration::from_secs(1)).await;
	drain.collect();
	drain.publish(kio::clock::now());
	let first = node(&mut drain.top).presence[&label]
		.output
		.snapshot
		.largest
		.expect("a group");
	assert!(first > last);
	let mut items = Vec::new();
	for _ in 0..2 {
		let item = kio::clock::timeout(Duration::from_secs(10), reader.next_item()).await;
		items.push(match item.expect("an item").unwrap().unwrap() {
			track::Item::Group(group) => format!("group {}", group.start),
			track::Item::Gap { range, error, .. } => format!("gap {}..{} {error}", range.start, range.end),
			_ => "another item".to_string(),
		});
	}
	assert_eq!(items, [format!("gap 0..{first} not found"), format!("group {first}")]);
}

/// Subscribe to `path`'s prefix track on `broadcast`, driving a tick so the
/// producer adopts the request.
async fn hold_prefix(broadcast: &moq_net::broadcast::Consumer, path: &str) -> Reader<PrefixFrame> {
	let reader = Reader::new(
		broadcast
			.track(&prefix_track(moq_net::Path::new(path).unwrap()))
			.expect("track"),
	);
	drive_tick().await;
	reader
}

/// The latest buffered prefix frame, `None` when nothing is buffered.
fn last_prefix(track: &mut Reader<PrefixFrame>) -> Option<PrefixFrame> {
	track.try_last()
}

#[test]
fn ancestors_walk_from_the_root() {
	let walk = |path| ancestors(path).collect::<Vec<_>>();
	assert_eq!(walk(""), [("", None)]);
	assert_eq!(walk("a"), [("", Some("a")), ("a", None)]);
	assert_eq!(
		walk("a/bc/d"),
		[
			("", Some("a")),
			("a", Some("bc")),
			("a/bc", Some("d")),
			("a/bc/d", None)
		]
	);
	// An escaped `/` is content of its segment, never a level of its own.
	assert_eq!(
		walk(r"a\/b/c\\"),
		[("", Some(r"a\/b")), (r"a\/b", Some(r"c\\")), (r"a\/b/c\\", None)]
	);
}

/// Counters follow presence: a prefix held while 300 subscriptions are
/// live counts all 300 as active, and every one leaving reads as ended.
/// The child leaves the map after its closing readout; its tail stays in
/// the rollup.
#[tokio::test(start_paused = true)]
async fn prefix_held_mid_stream_counts_active_exactly() {
	let (producer, origin) = test_producer(Some("sjc"));
	let registry = producer.registry();
	let data = produce_origin();
	let source = data
		.clone()
		.with_stats(session(registry, "publisher"))
		.route("acme/live", moq_net::origin::RouteOptions::default())
		.expect("publish");
	let video = source.broadcast().create_track("video", timed()).expect("create_track");
	let egress = data.consume().with_stats(session(registry, "viewer"));
	let broadcast = egress.request("acme/live", None).await.expect("resolve");
	let mut subs = Vec::new();
	for _ in 0..300 {
		let track = broadcast.track("video").expect("track");
		subs.push(track.subscribe(None).await.expect("subscribe"));
	}
	{
		let group = video
			.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; 10]))
			.expect("group");
		group.finish().expect("close");
	}
	drive_tick().await;
	let (_, stats) = announced(&origin).await;

	let mut track = hold_prefix(&stats, "acme").await;
	let frame = last_prefix(&mut track).expect("answered at once");
	assert_eq!(frame[""].publisher.active_subscriptions(), 300);
	assert_eq!(frame[""].children["live"].publisher.active_subscriptions(), 300);

	drop(subs);
	drive_tick().await;
	let frame = last_prefix(&mut track).expect("the leave");
	assert_eq!(frame[""].publisher.subscriptions_started, 300);
	assert_eq!(frame[""].publisher.active_subscriptions(), 0);

	// The broadcast ends: once its counters are dropped the child leaves the
	// map, and the rollup keeps everything.
	let before = frame[""].publisher;
	drop((video, source, broadcast));
	for _ in 0..3 {
		drive_tick().await;
	}
	let frame = last_prefix(&mut track).expect("the child leaves");
	assert!(frame[""].children.is_empty(), "{frame:?}");
	assert_eq!(frame[""].publisher.subscriptions_started, before.subscriptions_started);
	assert_eq!(frame[""].publisher.bytes, before.bytes);
	assert_eq!(frame[""].publisher.active_subscriptions(), 0);
}

#[test]
fn bucket_key_uses_leading_segments() {
	let key = |path, depth| bucket_key(&Path::from_static(path), depth);
	assert_eq!(key("acme/room/cam", 0), Path::empty());
	assert_eq!(key("acme/room/cam", 1), Path::from_static("acme"));
	assert_eq!(key("acme/room/cam", 2), Path::from_static("acme/room"));
	assert_eq!(key("acme/room", 3), Path::from_static("acme/room"));
}

#[test]
fn frame_serializes_like_a_btreemap() {
	// The producer's reused frame must stay byte-identical to the
	// `BTreeMap` consumers parse, including key order.
	let traffic = |bytes| {
		let mut traffic = Traffic::default();
		traffic.bytes = bytes;
		traffic
	};
	let mut frame = Frame::default();
	let mut map = BTreeMap::new();
	for (path, bytes) in [("room/b", 2), ("room/a", 1), ("other", 3), ("room/a/cam", 4)] {
		frame.entries.push((Path::try_from(path).unwrap(), traffic(bytes)));
		map.insert(path.to_string(), traffic(bytes));
	}
	frame.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
	assert_eq!(serde_json::to_vec(&frame).unwrap(), serde_json::to_vec(&map).unwrap());
	assert_eq!(serde_json::to_vec(&Frame::<Traffic>::default()).unwrap(), b"{}");
}

#[test]
fn bucket_body_serializes_like_a_bucket_frame() {
	let mut usage = Usage::default();
	usage.subscriber.bytes = 5;
	let mut presence = Presence::default();
	presence.sessions_started = 2;
	let mut tier = BucketTier::default();
	tier.folded.publisher.bytes = 99;
	tier.totals.publisher.bytes = 7;
	tier.totals.sessions.sessions_started = 2;
	usage.announced.subscriber = Some(1_735_689_600_000);
	let side = PathUsage {
		publisher: None,
		subscriber: Some(usage.subscriber),
		publishers: None,
		announced: usage.announced.clone(),
	};
	tier.paths.entries.push((Path::from_static("acme/live"), side));
	tier.labels.entries.push((Path::from_static("acme"), presence));
	let body = BucketBody {
		epoch: Epoch::mint(),
		tiers: Frame {
			entries: vec![(Path::from_static(""), tier)],
		},
	};

	let mut bucket = crate::Bucket::default();
	bucket.publisher.bytes = 7;
	bucket.sessions.sessions_started = 2;
	bucket.paths.insert("acme/live".into(), usage);
	bucket.labels.insert("acme".into(), presence);
	let json: serde_json::Value = serde_json::to_value(&body).unwrap();
	let frame: crate::BucketFrame = serde_json::from_value(json.clone()).unwrap();
	assert_eq!(frame.epoch, body.epoch);
	assert_eq!(frame.tiers, BTreeMap::from([(String::new(), bucket)]));
	let tier = &json["tiers"][""];
	assert!(tier.get("folded").is_none(), "folded totals are left out");
	assert!(
		tier["paths"]["acme/live"].get("publisher").is_none(),
		"a side that never moved is left out"
	);
}

/// Counts this thread's allocations, so the test below measures only its
/// own drain while other tests run in parallel.
mod counting {
	use std::alloc::{GlobalAlloc, Layout, System};
	use std::cell::Cell;

	thread_local! {
		static ALLOCS: Cell<usize> = const { Cell::new(0) };
	}

	struct Counting;

	unsafe impl GlobalAlloc for Counting {
		unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
			let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
			unsafe { System.alloc(layout) }
		}

		unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
			unsafe { System.dealloc(ptr, layout) }
		}

		unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
			let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
			unsafe { System.realloc(ptr, layout, new_size) }
		}
	}

	#[global_allocator]
	static GLOBAL: Counting = Counting;

	pub fn allocs() -> usize {
		ALLOCS.with(Cell::get)
	}
}

#[tokio::test(start_paused = true)]
async fn steady_drain_collects_without_allocating() {
	// Once every group, track, and buffer exists, draining the registry
	// into the pending frames allocates nothing, however many broadcasts
	// and tiers there are, or whether a prefix is held. Encoding the frames
	// (moq-json) is out of scope.
	for (depth, hold) in [(0, false), (1, false), (0, true), (1, true)] {
		for (broadcasts, tiers) in [(1, 1), (16, 1), (1, 4), (16, 4)] {
			let registry = Registry::new(moq_net::stats::Config::new());
			let mut feeds = Vec::new();
			for t in 0..tiers {
				let tier = match t {
					0 => Tier::default(),
					t => Tier::new(moq_net::Path::new(&format!("tier{t}")).unwrap()),
				};
				for b in 0..broadcasts {
					feeds.push(feed(&registry, tier.clone(), &format!("room{b}/cam"), true, 1, 8).await);
				}
			}

			let mut drain = new_drain(registry, produce_origin(), |task| {
				task.depth = depth;
			});

			// Warm up: create the groups and tracks and grow every buffer.
			for _ in 0..3 {
				drain.collect();
				drain.publish(kio::clock::now());
			}
			// Hold a prefix with a child per tier, as a reader would.
			let _held = hold.then(|| {
				let tick = drain.tick;
				let stamp = drain.stamp(kio::clock::now());
				node(&mut drain.top).adopt_prefix(&drain.report, Path::from_static("room0"), None, tick, stamp);
				node(&mut drain.top).prefixes["room0"]
					.output
					.snapshot
					.track
					.as_ref()
					.unwrap()
					.subscribe(None)
			});
			drain.collect();
			drain.publish(kio::clock::now());

			let before = counting::allocs();
			drain.collect();
			let allocs = counting::allocs() - before;
			drain.publish(kio::clock::now());

			assert!(!drain.report.traffic.is_empty(), "the drain carried entries");
			assert_eq!(
				allocs, 0,
				"depth {depth}, {broadcasts} broadcasts x {tiers} tiers, held prefix {hold}"
			);
			if hold {
				assert_eq!(node(&mut drain.top).prefixes.len(), 1, "still held");
			}
		}
	}
}

/// Read `reader` until its track ends, returning how it ended and the last
/// frame before that.
async fn drain_bucket(reader: &mut crate::consume::BucketConsumer) -> (crate::Result<()>, Option<crate::BucketFrame>) {
	let mut last = None;
	loop {
		match reader.next().await {
			Ok(Some(frame)) => last = Some(frame),
			Ok(None) => return (Ok(()), last),
			Err(err) => return (Err(err), last),
		}
	}
}

/// The next listing change to a bucket track, as `(bucket, listed)`, skipping
/// every other track.
async fn next_listed(drain: &mut Drain, now: Instant, tracks: &mut broadcast::Tracks) -> (String, bool) {
	loop {
		let event = pumping_at(drain, now, tracks.next())
			.await
			.expect("listing")
			.expect("live");
		let (name, listed) = match event {
			broadcast::TracksEvent::Added {
				name,
				info: broadcast::Listed::Track(_),
				..
			} => (name, true),
			broadcast::TracksEvent::Removed {
				kind: broadcast::Kind::Track,
				name,
				..
			}
			| broadcast::TracksEvent::Finished {
				kind: broadcast::Kind::Track,
				name,
				..
			} => (name, false),
			_ => continue,
		};
		if let Some((bucket, _)) = crate::parse_bucket_track(&name) {
			return (bucket.as_str().to_string(), listed);
		}
	}
}

/// Buckets are listed through a relay as they gain entries, stay listed for
/// the linger once empty, and are unlisted after it, all on one broadcast
/// whose announcement never changes.
#[tokio::test(start_paused = true)]
async fn bucket_tracks_list_and_unlist_through_a_relay() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = new_drain(registry.clone(), origin.clone(), |task| {
		task.depth = 1;
		task.linger = Duration::from_secs(10);
	});
	let (edge, _cache) = relay();
	let _link = link(&origin, &edge, "moq-lite-07".parse().unwrap()).await;
	let start = Instant::now();

	let acme = session(&registry, "acme/live");
	drain.collect();
	drain.publish(start);
	let consumer = edge.consume().with_hidden(true);
	let mut announced = consumer.routes();
	let (route, active) = next_update(&mut announced).await.unwrap();
	assert!(active);
	assert_eq!(route.prefix.as_str(), ".stats/node");
	let broadcast = consumer.request(".stats/node", None).await.unwrap();
	let mut tracks = broadcast.tracks().unwrap();
	assert_eq!(next_listed(&mut drain, start, &mut tracks).await, ("acme".into(), true));

	let beta = session(&registry, "beta");
	assert_eq!(next_listed(&mut drain, start, &mut tracks).await, ("beta".into(), true));

	// Empty, acme lingers: still listed, its totals keeping the ended session.
	drop(acme);
	let lingering = start.saturating_add(Duration::from_secs(9));
	let stats = crate::Consumer::new(broadcast.clone());
	let mut acme = stats.bucket(moq_net::Path::from_static("acme")).unwrap();
	let mut frame = pumping_at(&mut drain, lingering, acme.next()).await.unwrap().unwrap();
	while !frame.tiers[""].labels.is_empty() {
		frame = pumping_at(&mut drain, lingering, acme.next()).await.unwrap().unwrap();
	}
	assert_eq!(frame.tiers[""].sessions.sessions_ended, 1);
	let old_epoch = frame.epoch.clone();

	// Past the linger, acme alone is unlisted: its reader reads the run's end and waits for the
	// next run rather than ending.
	let lingered = start.saturating_add(Duration::from_secs(20));
	assert_eq!(
		next_listed(&mut drain, lingered, &mut tracks).await,
		("acme".into(), false)
	);
	while let Some(read) = futures_util::FutureExt::now_or_never(acme.next()) {
		read.unwrap().expect("the broadcast lives on");
	}
	let mut beta_reader = stats.bucket(moq_net::Path::from_static("beta")).unwrap();
	let frame = pumping_at(&mut drain, lingered, beta_reader.next())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(frame.tiers[""].labels.keys().collect::<Vec<_>>(), ["beta"]);

	// A return is listed again on the same broadcast, with no announce.
	let _acme = session(&registry, "acme/live");
	assert_eq!(
		next_listed(&mut drain, lingered, &mut tracks).await,
		("acme".into(), true)
	);
	// The same reader follows the bucket into its new run, counted from zero.
	let frame = pumping_at(&mut drain, lingered, acme.next()).await.unwrap().unwrap();
	assert_ne!(frame.epoch, old_epoch, "a returning bucket is a new run");
	assert_eq!(frame.tiers[""].sessions.sessions_started, 1);
	drop(beta);
	assert!(
		futures_util::FutureExt::now_or_never(next_update(&mut announced)).is_none(),
		"bucket churn costs no announce"
	);
}

/// A bucket that returns after its linger starts a new counter run: a new
/// epoch counted from zero under its own track name, so a reader summing each
/// epoch never counts the old one twice, and its first MoQ group is where its
/// counters start.
#[tokio::test(start_paused = true)]
async fn a_relisted_bucket_starts_a_new_epoch_from_zero() {
	let (producer, origin) = bucketed_producer(Duration::ZERO);
	let registry = producer.registry();
	let (_, broadcast) = announced(&origin).await;
	let stats = crate::Consumer::new(broadcast.clone());
	// The listed run's name, and the start of its first group, which nothing comes before.
	let run = async |broadcast: &moq_net::broadcast::Consumer| {
		let name = crate::listed_bucket_track(broadcast, &moq_net::Path::from_static("acme"))
			.await
			.expect("listed");
		let mut track = subscribe(broadcast, &name).await;
		let mut first = None;
		while let Some(group) = futures_util::FutureExt::now_or_never(track.next_group()) {
			let start = group.unwrap().unwrap().start;
			first = Some(first.map_or(start, |first: u64| first.min(start)));
		}
		let first = first.expect("a run's first group is listed");
		assert!(
			track.is_skipped(0..first),
			"a run says nothing precedes its first group"
		);
		(name, Some(first))
	};

	let first_session = session(registry, "acme/live");
	drive_tick().await;
	let mut reader = stats.bucket(moq_net::Path::from_static("acme")).expect("follow acme");
	let first = reader.next().await.unwrap().unwrap();
	assert_eq!(first.tiers[""].sessions.sessions_started, 1);
	let (old_name, old_first) = run(&broadcast).await;
	assert!(old_first.is_some(), "a run's first group is listed");

	drop(first_session);
	for _ in 0..3 {
		drive_tick().await;
	}
	// The run's last counters, read without error, before the reader waits for the next run.
	let mut last = first.clone();
	while let Some(read) = futures_util::FutureExt::now_or_never(reader.next()) {
		last = read.unwrap().expect("the broadcast lives on");
	}
	assert_eq!(last.epoch, first.epoch);
	assert_eq!(last.tiers[""].sessions.sessions_ended, 1);

	let _session = session(registry, "acme/live");
	drive_tick().await;
	// The same reader follows the bucket into its next run.
	let mut second = reader.next().await.unwrap().unwrap();
	while second.epoch == first.epoch {
		second = reader.next().await.unwrap().unwrap();
	}
	assert!(
		second.epoch.as_str() > first.epoch.as_str(),
		"a returning bucket mints a newer UUIDv7"
	);
	assert_eq!(
		second.tiers[""].sessions.sessions_started, 1,
		"a new epoch counts from zero"
	);
	let (new_name, new_first) = run(&broadcast).await;
	assert_ne!(new_name, old_name, "a run never reuses a track name");
	assert!(new_first > old_first, "the new run starts at its own first drain");
	assert_eq!(
		default_totals(&broadcast).await.sessions.sessions_started,
		2,
		"the node totals carry both epochs"
	);
}

/// One bucket's frame outgrowing the cache drops that bucket's track alone: a bucket track is
/// created upfront, so its reader reads it dropped rather than asking for it again.
#[tokio::test(start_paused = true)]
async fn an_oversize_bucket_leaves_other_buckets_readable() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let mut drain = new_drain(registry.clone(), produce_origin(), |task| {
		task.depth = 1;
		task.linger = Duration::ZERO;
	});
	let stats = crate::Consumer::new(node(&mut drain.top).route.broadcast().consume());

	let _acme = session(&registry, "acme");
	let _big = session(&registry, "big");
	let mut acme = stats.bucket(moq_net::Path::from_static("acme")).unwrap();
	let mut big = stats.bucket(moq_net::Path::from_static("big")).unwrap();
	assert!(pumping(&mut drain, acme.next()).await.unwrap().is_some());
	assert!(pumping(&mut drain, big.next()).await.unwrap().is_some());

	let _huge: Vec<_> = oversized_paths("big/")
		.into_iter()
		.map(|path| {
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(path))
		})
		.collect();
	let (end, _) = pumping(&mut drain, drain_bucket(&mut big)).await;
	assert!(
		matches!(
			end,
			Err(crate::Error::Json(moq_json::Error::Net(moq_net::Error::Dropped)))
		),
		"{end:?}"
	);

	let _more = session(&registry, "acme/more");
	let mut frame = pumping(&mut drain, acme.next()).await.unwrap().unwrap();
	while frame.tiers[""].labels.len() < 2 {
		frame = pumping(&mut drain, acme.next()).await.unwrap().unwrap();
	}
	assert_eq!(frame.tiers[""].labels.keys().collect::<Vec<_>>(), ["acme", "acme/more"]);
}

/// How late egress was read and ingress arrived reaches the totals, the prefix tracks and a
/// bucket's totals, while the bucket's per-path rows leave both out.
#[tokio::test(start_paused = true)]
async fn lateness_reaches_totals_and_prefixes_but_not_path_rows() {
	for &version in moq_net::Version::ALL {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let (_, stats) = announced(&origin).await;
		let session = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::empty()));
		let source = produce_origin().with_stats(session.clone());
		let route = source.route("demo/live", Default::default()).unwrap();
		let video = route.broadcast().create_track("video", timed()).unwrap();
		let (edge, _cache) = relay();
		let _link = metered_link(&source, &edge, version, session).await;
		let consumer = edge.consume();
		let mut routes = consumer.routes();
		let (_, active) = next_update(&mut routes).await.unwrap();
		assert!(active);
		let broadcast = consumer.request("demo/live", None).await.unwrap();
		let mut viewer = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
		let mut open = video
			.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0; 10]))
			.unwrap();
		let mut group = viewer.recv_group().await.unwrap().unwrap();
		for total in [10, 20] {
			if total > 10 {
				open.write_frame(moq_net::frame::Frame::new(
					Timestamp::from_millis(100).unwrap(),
					vec![0; 10],
				))
				.unwrap();
			}
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 10);
			drive_tick().await;
			let totals = default_totals(&stats).await;
			assert_eq!(totals.subscriber.drift.total(), total, "{version}");
			let traffic = totals.publisher;
			assert_eq!(traffic.lag.total(), total, "{version}");
			assert_eq!(traffic.lag.buckets()[0], total, "{version}");
			assert_eq!(traffic.dropped.frames, 0);
		}
		let mut track = hold_prefix(&stats, "demo").await;
		let frame = last_prefix(&mut track).unwrap();
		assert_eq!(frame[""].publisher.lag.total(), 20);
		assert_eq!(frame[""].children["live"].publisher.lag.total(), 20);
		assert_eq!(frame[""].subscriber.drift.total(), 20);
		assert_eq!(frame[""].children["live"].subscriber.drift.total(), 20);
		let bucket = read_bucket(&stats, "demo").await;
		let tier = &bucket.tiers[""];
		assert_eq!((tier.publisher.lag.total(), tier.subscriber.drift.total()), (20, 20));
		let row = &tier.paths["demo/live"];
		assert_eq!((row.publisher.bytes, row.subscriber.bytes), (20, 20));
		assert!(row.publisher.lag.is_empty() && row.subscriber.drift.is_empty());
	}
}

#[tokio::test(start_paused = true)]
async fn bucket_counts_a_publisher_watching_two_broadcasts_once() {
	let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
	let (_, stats) = announced(&origin).await;
	let tier = producer.registry().tier(Tier::default());
	let session = || tier.session(moq_net::stats::SessionInfo::new(Path::from_static("room")));
	let a = session();
	let b = session();
	let data = produce_origin().with_stats(a.clone());
	let mut sources = Vec::new();
	let mut readers = Vec::new();
	for path in ["room/one", "room/two"] {
		let source = data.route(path, Default::default()).unwrap();
		let track = source.broadcast().create_track("audio", timed()).unwrap();
		let broadcast = data.consume().with_stats(a.clone()).request(path, None).await.unwrap();
		readers.push(broadcast.track("audio").unwrap().subscribe(None).await.unwrap());
		sources.push((source, track));
	}
	let check = async |want| {
		drive_tick().await;
		let frame = read_bucket(&stats, "room").await;
		let row = &frame.tiers[""];
		assert_eq!(row.labels["room"].active(), 2);
		assert_eq!(row.labels["room"].subscribers, Some(want));
		assert_eq!(row.sessions.subscribers, Some(want));
	};
	check(1).await;
	let broadcast = data.consume().with_stats(b).request("room/two", None).await.unwrap();
	let second = broadcast.track("audio").unwrap().subscribe(None).await.unwrap();
	check(2).await;
	drop(readers);
	check(1).await;
	drop(second);
	check(0).await;
}
