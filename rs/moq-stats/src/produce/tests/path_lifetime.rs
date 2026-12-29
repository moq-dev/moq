//! A path that retires and returns between adjacent drains, with no frame missing it.

use super::*;

const PATH: &str = "foo/bar";

/// One held lifetime of [`PATH`]: a metered publisher and a metered viewer of it.
#[expect(dead_code, reason = "held for their drop, never read")]
struct Lifetime {
	source: origin::Route,
	video: track::Producer,
	announced: origin::Routes,
	sub: track::Subscriber,
}

/// Publish [`PATH`] on an origin of its own and read one `size` byte frame off it.
async fn live(registry: &Registry, size: usize) -> Lifetime {
	let session = |label| {
		registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static(label)))
	};
	let data = produce_origin();
	let egress = data.consume().with_stats(session("viewer"));
	let mut announced = egress.routes();
	let source = data
		.with_stats(session("publisher"))
		.route(PATH, origin::RouteOptions::default())
		.expect("route");
	let video = source.broadcast().create_track("video", timed()).expect("create_track");
	assert!(next_update(&mut announced).await.expect("announce").1);

	let broadcast = egress.request(PATH, None).await.expect("resolve");
	let mut sub = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	video
		.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; size]))
		.expect("group")
		.finish()
		.expect("finish");
	let mut group = sub.recv_group().await.expect("recv").expect("group");
	while group.read_frame().await.expect("read").is_some() {}
	Lifetime {
		source,
		video,
		announced,
		sub,
	}
}

async fn read_default(stats: &broadcast::Consumer) -> crate::Bucket {
	read_bucket(stats, "").await.tiers.remove("").expect("default tier")
}

/// Lifetimes on adjacent drains count on from each other, matching the bucket's
/// totals, so neither a reader of every frame nor one that skipped some loses any.
#[tokio::test(start_paused = true)]
async fn adjacent_lifetimes_count_on() {
	let (producer, origin) = test_producer(None);
	let registry = producer.registry();
	let (_, stats) = announced(&origin).await;

	let mut slow = None;
	for (size, total) in [(148, 148), (1751, 1899), (1751, 3650)] {
		drop(live(registry, size).await);
		drive_tick().await;
		let bucket = read_default(&stats).await;
		let usage = &bucket.paths[PATH];
		assert_eq!((usage.publisher.bytes, usage.subscriber.bytes), (total, total));
		assert_eq!(bucket.publisher.bytes, total);
		assert_eq!(bucket.subscriber.bytes, total);
		assert_eq!(usage.publisher.active_subscriptions(), 0);
		assert_eq!(usage.publisher.active_broadcasts(), 0);
		assert_eq!(usage.publisher.announces_started, usage.publisher.announces_ended);

		if slow.is_none() {
			let name = crate::listed_bucket_track(&stats, &Path::empty())
				.await
				.expect("listed");
			let mut reader = moq_json::snapshot::Consumer::<crate::BucketFrame>::new(
				stats.track(&name).unwrap(),
				Default::default(),
			);
			let first = reader.latest().await.unwrap().unwrap().value;
			assert_eq!(first.tiers[""].paths[PATH].publisher.bytes, 148);
			slow = Some(reader);
		}
	}
	// It saw only the first frame and now the last.
	let last = slow.unwrap().latest().await.unwrap().unwrap().value;
	assert_eq!(last.tiers[""].paths[PATH].publisher.bytes, 3650);

	// One drain without the path forgets it: a return starts from zero, while the
	// totals keep everything.
	drive_tick().await;
	assert!(!read_default(&stats).await.paths.contains_key(PATH));
	drop(live(registry, 10).await);
	drive_tick().await;
	let bucket = read_default(&stats).await;
	assert_eq!(bucket.paths[PATH].publisher.bytes, 10);
	assert_eq!(bucket.publisher.bytes, 3660);
}

/// A closed lifetime folds once into the live one after it, leaving the live one's
/// open counts and announce start alone, and an aggregating reader sees the same row.
#[tokio::test(start_paused = true)]
async fn a_live_path_keeps_its_closed_lifetimes() {
	let (producer, origin) = test_producer(None);
	let registry = producer.registry();
	let (_, stats) = announced(&origin).await;
	let aggregate = crate::aggregate::Consumer::new(origin.consume(), crate::aggregate::Config::new()).unwrap();

	drop(live(registry, 148).await);
	drive_tick().await;
	assert!(read_default(&stats).await.paths[PATH].announced.is_empty());

	let before = unix_millis(kio::clock::wall());
	let held = live(registry, 1751).await;
	let after = unix_millis(kio::clock::wall());
	for _ in 0..3 {
		drive_tick().await;
		let bucket = read_default(&stats).await;
		let usage = &bucket.paths[PATH];
		for side in [usage.publisher, usage.subscriber] {
			assert_eq!(side.bytes, 1899, "folded once, not once per drain");
			assert_eq!((side.subscriptions_started, side.active_subscriptions()), (2, 1));
			assert_eq!((side.announces_started, side.announces_ended), (2, 1));
		}
		let egress = usage.publisher;
		assert_eq!((egress.broadcasts_started, egress.active_broadcasts()), (2, 1));
		for at in [usage.announced.publisher, usage.announced.subscriber] {
			let at = at.expect("held announced");
			assert!((before..=after).contains(&at), "{at} outside {before}..={after}");
		}

		let merged = aggregate.bucket(Path::empty()).next().await.unwrap().unwrap();
		assert_eq!(merged[""].paths[PATH], usage.clone());
	}

	// The held lifetime's own closing readout still carries the earlier one.
	drop(held);
	drive_tick().await;
	let bucket = read_default(&stats).await;
	let usage = &bucket.paths[PATH];
	assert_eq!(usage.publisher.bytes, 1899);
	assert_eq!(usage.publisher.active_subscriptions(), 0);
	assert!(usage.announced.is_empty());
}

/// A viewer back on the next drain that has yet to subscribe has moved nothing, but the path
/// stays listed with what its last lifetime counted.
#[tokio::test(start_paused = true)]
async fn a_returning_path_stays_listed_before_it_moves() {
	let (producer, origin) = test_producer(None);
	let registry = producer.registry();
	let (_, stats) = announced(&origin).await;
	drop(live(registry, 148).await);
	drive_tick().await;
	assert_eq!(read_default(&stats).await.paths[PATH].publisher.bytes, 148);

	let viewer = registry
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(Path::from_static("viewer")));
	let data = produce_origin();
	let _source = data.route(PATH, origin::RouteOptions::default()).expect("route");
	let _resolved = data.consume().with_stats(viewer).request(PATH, None).await.unwrap();
	for _ in 0..3 {
		drive_tick().await;
		let bucket = read_default(&stats).await;
		let usage = bucket.paths.get(PATH).expect("still listed");
		assert_eq!((usage.publisher.bytes, usage.subscriber.bytes), (148, 148));
	}
}
