use moq_net::frame::Frame;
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

use std::time::Duration;

use moq_net::{Consume, Path, Timestamp, origin, track};

use moq_net::stats::Tier;

use crate::{Producer, produce};

use super::*;

fn test_producer() -> (Producer, origin::Producer) {
	let origin = produce_origin();
	let producer = crate::produce::spawned(Producer::new(
		produce::Config::new(origin.clone(), produce::test_registry()).with_node(Path::from_static("sjc")),
	));
	(producer, origin)
}

/// A tagged egress feed into a producer's registry, holding the handles needed
/// to write more traffic incrementally. Presence is recorded under `label`.
struct Feed {
	track: track::Producer,
	sub: track::Subscriber,
	_announced: origin::Routes,
	_source: origin::Route,
	_ctx: moq_net::stats::Session,
}

impl Feed {
	/// Write one frame of `bytes` bytes into the broadcast and read it out on the
	/// egress side, so the publisher `bytes`/`frames`/`groups` counters advance.
	async fn write(&mut self, bytes: usize) {
		let group = self
			.track
			.append_group(Frame::new(
				Timestamp::from_millis(self.track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				vec![0u8; bytes],
			))
			.unwrap();
		group.finish().unwrap();
		let mut group = self.sub.recv_group().await.unwrap().unwrap();
		while group.read_frame().await.unwrap().is_some() {}
	}
}

async fn feed(producer: &Producer, tier: Tier, label: &str, path: &str) -> Feed {
	let ctx = producer
		.registry()
		.tier(tier)
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::new(label).unwrap()));
	let feed_origin = produce_origin();
	let egress = feed_origin.consume().with_stats(ctx.clone());

	let mut announced = egress.routes();
	let source = feed_origin
		.route(path, moq_net::origin::RouteOptions::default())
		.unwrap();
	let track = source.clone().broadcast().create_track("video", timed()).unwrap();

	let (_, active) = next_update(&mut announced).await.expect("announce");
	assert!(active);
	let consumer = egress.request(path, None).await.expect("resolve");
	let sub = consumer.track("video").unwrap().subscribe(None).await.unwrap();

	Feed {
		track,
		sub,
		_announced: announced,
		_source: source,
		_ctx: ctx,
	}
}

async fn announced(origin: &origin::Producer) -> moq_net::broadcast::Consumer {
	let mut consumer = origin.consume().with_hidden(true).routes();
	tokio::time::advance(Duration::from_millis(1)).await;
	let (update, active) = next_update(&mut consumer).await.expect("expected announce");
	assert!(active);
	origin.consume().request(&update.prefix, None).await.expect("resolve")
}

async fn drive_tick() {
	tokio::time::advance(Duration::from_millis(1100)).await;
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
}

#[tokio::test(start_paused = true)]
async fn every_track_round_trips() {
	// A drain must decode identically off each compressed track, including
	// across an update (the delta path).
	let (producer, origin) = test_producer();
	let tier = Tier::default();
	let mut fed = feed(&producer, tier.clone(), "acme", "foo/bar").await;
	fed.write(42).await;

	drive_tick().await;

	let broadcast = announced(&origin).await;
	let consumer = Consumer::new(broadcast.consume());

	let mut totals = consumer.totals().expect("subscribe totals");
	let frame = totals.next().await.expect("read").expect("frame");
	assert_eq!(frame[""].publisher.bytes, 42);

	// A later drain rides a delta.
	fed.write(8).await;
	drive_tick().await;
	let frame = totals.next().await.expect("read").expect("frame");
	assert_eq!(frame[""].publisher.bytes, 50);
	assert_eq!(frame[""].sessions.active(), 1);

	// At depth 0 the one bucket is the empty one.
	let mut bucket = consumer
		.bucket(moq_net::Path::from_static(""))
		.expect("subscribe bucket");
	let frame = bucket.next().await.expect("read").expect("frame");
	let mut missing = consumer
		.bucket(moq_net::Path::from_static("missing"))
		.expect("follow a bucket");
	assert!(
		futures_util::FutureExt::now_or_never(missing.next()).is_none(),
		"an unlisted bucket waits to be listed"
	);
	let tier = &frame.tiers[""];
	assert_eq!(tier.publisher.bytes, 50);
	assert_eq!(tier.paths["foo/bar"].publisher.bytes, 50);
	assert_eq!(tier.labels["acme"].active(), 1);

	// A presence track is produced once requested, so drive a drain.
	let mut presence = consumer
		.presence(moq_net::Path::from_static("acme"))
		.expect("subscribe presence");
	let mut next = std::pin::pin!(presence.next());
	assert!(futures_util::poll!(next.as_mut()).is_pending());
	drive_tick().await;
	let frame = next.await.expect("read").expect("frame");
	assert_eq!(frame.get("").expect("default tier").active(), 1);

	// So is a prefix track.
	let mut prefix = consumer
		.prefix(moq_net::Path::from_static("foo"))
		.expect("subscribe prefix");
	let mut next = std::pin::pin!(prefix.next());
	assert!(futures_util::poll!(next.as_mut()).is_pending());
	drive_tick().await;
	let frame = next.await.expect("read").expect("frame");
	let tier = frame.get("").expect("default tier");
	assert_eq!(tier.publisher.bytes, 50);
	assert_eq!(tier.children["bar"].publisher.bytes, 50);
}

#[tokio::test(start_paused = true)]
async fn bucket_drains_active_run_before_switch_and_listing_error() {
	let broadcast = broadcast::Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let mut bucket = Consumer::new(broadcast.consume())
		.bucket(Path::from_static(""))
		.unwrap();
	let publish = |epoch: &str| {
		let track = broadcast
			.create_track(format!("bucket.{epoch}.json"), track::Info::default())
			.unwrap();
		moq_json::snapshot::Producer::new(track, Default::default())
	};
	let mut first = publish("one");
	first
		.update(&serde_json::json!({"epoch":"one"}), Timestamp::unscaled(0))
		.unwrap();
	assert!(bucket.next().await.unwrap().unwrap().tiers.is_empty());

	// An unseen run that finishes between reads disappears from the listing.
	let mut skipped = publish("two");
	skipped
		.update(&serde_json::json!({"epoch":"two"}), Timestamp::unscaled(0))
		.unwrap();
	assert!(futures_util::FutureExt::now_or_never(bucket.next()).is_none());
	drop(skipped.finish().unwrap());
	let mut live = publish("three");
	live.update(&serde_json::json!({"epoch":"three"}), Timestamp::unscaled(0))
		.unwrap();

	first
		.update(
			&serde_json::json!({"epoch":"one","tiers":{"":{}}}),
			Timestamp::unscaled(1),
		)
		.unwrap();
	drop(first.finish().unwrap());
	let frame = bucket.next().await.unwrap().unwrap();
	assert_eq!(frame.epoch, "one".parse().unwrap());
	assert!(frame.tiers.contains_key(""));
	assert_eq!(bucket.next().await.unwrap().unwrap().epoch, "three".parse().unwrap());

	lister.abort(moq_net::Error::Closed);
	live.update(
		&serde_json::json!({"epoch":"three","tiers":{"":{}}}),
		Timestamp::unscaled(1),
	)
	.unwrap();
	drop(live.finish().unwrap());
	let frame = bucket.next().await.unwrap().unwrap();
	assert_eq!(frame.epoch, "three".parse().unwrap());
	assert!(frame.tiers.contains_key(""));
	assert!(matches!(
		bucket.next().await,
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
	assert!(bucket.next().await.unwrap().is_none());
}

/// An outcome reader starts at the latest group, never those published before it, and then keeps
/// every later one however far it falls behind.
#[tokio::test(start_paused = true)]
async fn outcomes_start_at_the_latest_group_and_skip_none_after() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("acme/outcomes.json", timed().with_max_age(None))
		.unwrap();
	let publish = |at: u64| {
		let record = serde_json::json!({"type": "refused", "at": at, "reason": "forbidden", "endpoint": null});
		let payload = moq_json::stream::Encoder::new(Default::default())
			.encode(&record)
			.unwrap();
		let group = track
			.append_group(Frame::new(Timestamp::from_millis(at).unwrap(), payload))
			.unwrap();
		group.finish().unwrap();
	};
	let at = |record| match record {
		Some(crate::Outcome::Refused { at, .. }) => at,
		record => panic!("expected a refusal: {record:?}"),
	};
	for retained in [0, 1000, 2000] {
		publish(retained);
	}
	let mut reader = Consumer::new(broadcast.consume())
		.outcomes(Path::from_static("acme"))
		.unwrap();
	assert_eq!(at(reader.next().await.unwrap()), 2000);
	let later = [3000, 4000, 5000, 60_000];
	for key in later {
		publish(key);
	}
	for key in later {
		assert_eq!(at(reader.next().await.unwrap()), key);
	}
}
