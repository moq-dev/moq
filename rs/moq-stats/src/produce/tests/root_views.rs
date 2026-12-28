//! A root's view is listed while the root has a session, and costs a track only while read.

use super::*;

/// A drain publishing each root's view on `origin`, a bucket per `depth` leading segments.
fn root_drain(registry: &Registry, origin: &origin::Producer, depth: usize, linger: Duration) -> Drain {
	Drain::new(Task {
		registry: registry.clone(),
		origin: origin.clone(),
		prefix: Path::from_static(".stats"),
		node: None,
		depth,
		linger,
		interval: Duration::from_secs(1),
		observer: None,
		hold: None,
	})
}

fn info(root: &str) -> moq_net::stats::SessionInfo {
	let root = Path::new(root).unwrap();
	moq_net::stats::SessionInfo::new(root.clone()).with_root(root)
}

fn session(registry: &Registry, root: &str) -> moq_net::stats::Session {
	registry.tier(Tier::default()).session(info(root))
}

/// Drain at the current time, then move on one interval.
async fn tick(drain: &mut Drain) {
	drain.collect();
	drain.publish(Instant::now());
	tokio::time::advance(drain.task.interval).await;
}

async fn view(origin: &origin::Producer, root: &str) -> Option<broadcast::Consumer> {
	let path = format!("{root}/.stats/node");
	origin.consume().request(path.as_str(), None).await.ok()
}

/// Views nobody reads hold no cached frame or encoder, so they add nothing to the pool.
#[tokio::test(start_paused = true)]
async fn unread_views_hold_no_cache() {
	for depth in [0, 1] {
		let registry = Registry::new(moq_net::stats::Config::new());
		let (origin, pool) = relay();
		let mut drain = root_drain(&registry, &origin, depth, DEFAULT_LINGER);
		let label = |root: String| {
			let root = Path::new(&root).unwrap();
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::from_static("x")).with_root(root))
		};
		let _first = label("r".to_string());
		tick(&mut drain).await;
		let before = pool.used();
		let _sessions: Vec<_> = (0..50).map(|i| label(format!("r{i}"))).collect();
		for _ in 0..3 {
			tick(&mut drain).await;
		}
		assert_eq!(drain.views.len(), 51, "every root is announced");
		let grown = pool.used().saturating_sub(before);
		// Less than a frame per view, however many drains passed.
		assert!(grown < 16 * 1024, "depth {depth}: 50 unread views hold {grown} bytes");

		// Reading one pays for its tracks, and letting go gives them back.
		let broadcast = view(&origin, "r7").await.expect("announced");
		let mut totals = crate::Consumer::new(broadcast).totals().unwrap();
		pumping(&mut drain, totals.next()).await.unwrap().unwrap();
		let read = pool.used();
		assert!(read > before + grown, "a read view holds its track");
		drop(totals);
		for _ in 0..3 {
			tokio::task::yield_now().await;
			tick(&mut drain).await;
		}
		assert!(
			drain.views["r7"].node.as_ref().unwrap().totals.output.is_none(),
			"the track went with its reader"
		);
	}
}

/// A view's counters run from the root's first session whether or not anyone reads them, so a
/// late or returning reader sees everything the view counted, in the same bucket epoch.
#[tokio::test(start_paused = true)]
async fn counters_run_while_unread() {
	for version in ["moq-lite-06", "moq-lite-07"] {
		let registry = Registry::new(moq_net::stats::Config::new());
		let origin = produce_origin();
		let mut drain = root_drain(&registry, &origin, 0, DEFAULT_LINGER);
		let (edge, _cache) = relay();
		let _link = link(&origin, &edge, version.parse().unwrap()).await;

		let _held = session(&registry, "a");
		drop(session(&registry, "a"));
		drop(registry.tier(Tier::default()).request(info("a")));
		for _ in 0..3 {
			tick(&mut drain).await;
		}
		let path = "a/.stats/node";
		let follow = edge.consume().with_hidden(true);
		let broadcast = pumping(&mut drain, follow.follow(path, None).unwrap().available())
			.await
			.unwrap()
			.unwrap();
		let stats = crate::Consumer::new(broadcast.clone());
		let mut epoch = None;
		for hold in 1..=3 {
			let mut totals = stats.totals().unwrap();
			let frame = pumping(&mut drain, totals.next()).await.unwrap().unwrap();
			let sessions = frame[""].sessions;
			assert_eq!(
				(sessions.sessions_started, sessions.sessions_ended, sessions.requests),
				(1 + hold, hold, 1),
				"{version}: hold {hold} starts from the current counters"
			);
			// An older session has no listing to find the bucket by.
			let bucket = match version {
				"moq-lite-07" => {
					let mut bucket = stats.bucket(Path::empty()).unwrap();
					let frame = pumping(&mut drain, bucket.next()).await.unwrap().unwrap();
					assert_eq!(frame.tiers[""].sessions.sessions_started, 1 + hold);
					assert_eq!(
						*epoch.get_or_insert(frame.epoch.clone()),
						frame.epoch,
						"one run across holds"
					);
					Some(bucket)
				}
				_ => None,
			};
			drop((totals, bucket));

			// Released, then counted while nobody reads.
			for _ in 0..100 {
				tokio::task::yield_now().await;
				tick(&mut drain).await;
				let node = drain.views["a"].node.as_ref().unwrap();
				if node.totals.output.is_none() && node.buckets[""].snapshot.is_none() {
					break;
				}
			}
			let node = drain.views["a"].node.as_ref().unwrap();
			assert!(node.totals.output.is_none() && node.buckets[""].snapshot.is_none());
			drop(session(&registry, "a"));
			tick(&mut drain).await;
		}
	}
}

/// A view nobody reads ends with its root's last session rather than lingering, and a session
/// or request that ended before the drain announces none. The whole node still counts them all.
#[tokio::test(start_paused = true)]
async fn an_unread_view_ends_with_its_sessions() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	hold_whole(&registry);
	let mut drain = root_drain(&registry, &origin, 0, DEFAULT_LINGER);
	for i in 0..20 {
		drop(session(&registry, &format!("s{i}")));
		drop(registry.tier(Tier::default()).request(info(&format!("q{i}"))));
	}
	tick(&mut drain).await;
	assert!(drain.views.is_empty(), "nothing live names a root");

	let sessions: Vec<_> = (0..20).map(|i| session(&registry, &format!("s{i}"))).collect();
	tick(&mut drain).await;
	assert_eq!(drain.views.len(), 20);
	assert!(view(&origin, "s3").await.is_some());
	drop(sessions);
	// One drain publishes the last counters, the next retires the view.
	tick(&mut drain).await;
	tick(&mut drain).await;
	assert!(drain.views.is_empty(), "{} unread views linger", drain.views.len());
	assert!(view(&origin, "s3").await.is_none(), "unannounced");

	let node = node(&mut drain.top).totals.sums.tiers[&Tier::default()]
		.current
		.sessions;
	assert_eq!((node.sessions_started, node.requests), (40, 20));
}

/// A view being read outlasts its root's last session by the linger, keeping its counters for a
/// root that returns, and ends early once its reader leaves. Waiting on the listing for a
/// bucket counts as reading.
#[tokio::test(start_paused = true)]
async fn a_read_view_lingers() {
	let linger = Duration::from_secs(10);
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 1, linger);

	let first = session(&registry, "a");
	tick(&mut drain).await;
	let stats = crate::Consumer::new(view(&origin, "a").await.unwrap());
	let mut totals = stats.totals().unwrap();
	pumping(&mut drain, totals.next()).await.unwrap().unwrap();
	drop(first);
	for _ in 0..5 {
		tick(&mut drain).await;
	}
	let frame = totals.next().await.unwrap().unwrap();
	assert_eq!(frame[""].sessions.sessions_ended, 1, "the last counters are published");

	// Back within the linger: the same view counts on.
	let second = session(&registry, "a");
	tick(&mut drain).await;
	let frame = totals.next().await.unwrap().unwrap();
	assert_eq!(frame[""].sessions.sessions_started, 2);

	// Gone for the whole linger, the view ends its reader cleanly.
	drop(second);
	for _ in 0..12 {
		tick(&mut drain).await;
	}
	assert!(drain.views.is_empty());
	while let Some(frame) = totals.next().await.unwrap() {
		assert_eq!(frame[""].sessions.sessions_ended, 2);
	}

	// A reader of the listing alone holds the view too, until it leaves.
	let third = session(&registry, "a");
	tick(&mut drain).await;
	let broadcast = view(&origin, "a").await.unwrap();
	let tracks = broadcast.tracks().unwrap();
	drop(third);
	for _ in 0..5 {
		tick(&mut drain).await;
	}
	assert_eq!(drain.views.len(), 1, "a listing reader holds the view");
	drop(tracks);
	// The origin releases its own listing behind the reader.
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
	tick(&mut drain).await;
	assert!(drain.views.is_empty(), "nobody is left");
}

/// A view's frame outgrowing the cache ends that track's reader rather than leaving it on the
/// last snapshot, and the view's other tracks still serve.
#[tokio::test(start_paused = true)]
async fn an_oversize_view_bucket_ends_its_reader() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 0, DEFAULT_LINGER);
	let _a = session(&registry, "a");
	tick(&mut drain).await;
	let stats = crate::Consumer::new(view(&origin, "a").await.unwrap());
	let mut bucket = stats.bucket(Path::empty()).unwrap();
	assert!(pumping(&mut drain, bucket.next()).await.unwrap().is_some());

	let _huge: Vec<_> = oversized_paths("a/")
		.into_iter()
		.map(|path| {
			let info = moq_net::stats::SessionInfo::new(path).with_root(Path::from_static("a"));
			registry.tier(Tier::default()).session(info)
		})
		.collect();
	let (end, _) = pumping(&mut drain, drain_bucket(&mut bucket)).await;
	assert!(end.is_err(), "{end:?}");
	// The totals, a track of their own, still serve.
	let mut totals = stats.totals().unwrap();
	assert!(pumping(&mut drain, totals.next()).await.unwrap().is_some());
}

/// An unread view gives back what closing rows took once they are gone.
#[tokio::test(start_paused = true)]
async fn an_unread_view_forgets_a_burst_of_closed_rows() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 0, DEFAULT_LINGER);
	let _a = session(&registry, "a");
	tick(&mut drain).await;
	for i in 0..1000 {
		let path = Path::new(&format!("a/{i}")).unwrap();
		moq_net::fuzz::bump_publisher_bytes(&registry, path.clone(), &Tier::default(), 1);
		let info = moq_net::stats::SessionInfo::new(path).with_root(Path::from_static("a"));
		drop(registry.tier(Tier::default()).session(info));
	}
	for _ in 0..3 {
		tick(&mut drain).await;
	}
	let node = drain.views["a"].node.as_ref().unwrap();
	for (_, tier) in &node.buckets[""].body.tiers.entries {
		assert_eq!(tier.folded.publisher.bytes, 1000, "still counted");
		let held =
			tier.ending.capacity() + tier.ending_paths.capacity() + tier.ended.capacity() + tier.ended_paths.capacity();
		assert_eq!(held, 0);
	}
}

/// An unread view keeps no copy of its rows, but a path or label that ended and returned
/// meanwhile still counts on from what it had, so its counters never go back within an epoch.
#[tokio::test(start_paused = true)]
async fn an_unread_view_keeps_only_what_ended() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 0, DEFAULT_LINGER);
	let labelled = |root: &'static str| {
		registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static("x")).with_root(Path::from_static(root)))
	};
	let _a = labelled("a");
	let nested = labelled("a/b");
	// Each bump is a lifetime of its own, back on every drain.
	let bump = || moq_net::fuzz::bump_publisher_bytes(&registry, Path::from_static("a/cam"), &Tier::default(), 1);
	for _ in 0..3 {
		bump();
		tick(&mut drain).await;
	}
	drop(nested);
	for _ in 0..2 {
		bump();
		tick(&mut drain).await;
	}
	let view_a = &drain.views["a"];
	assert_eq!(view_a.report.traffic.capacity() + view_a.report.sessions.capacity(), 0);
	for (_, tier) in &view_a.node.as_ref().unwrap().buckets[""].body.tiers.entries {
		assert_eq!(tier.paths.entries.capacity() + tier.labels.entries.capacity(), 0);
	}

	let stats = crate::Consumer::new(view(&origin, "a").await.unwrap());
	let mut bucket = stats.bucket(Path::empty()).unwrap();
	let mut bumps = 5;
	let frame = loop {
		if let Some(frame) = futures_util::FutureExt::now_or_never(bucket.next()) {
			break frame.unwrap().unwrap();
		}
		assert!(bumps < 20, "never served");
		bump();
		bumps += 1;
		tick(&mut drain).await;
	};
	let tier = &frame.tiers[""];
	assert_eq!(tier.publisher.bytes, bumps);
	assert_eq!(tier.paths["cam"].publisher.bytes, bumps, "every lifetime while listed");
	let x = tier.labels["x"];
	assert_eq!((x.sessions_started, x.sessions_ended), (2, 1));
}

/// Only the levels held get a view: none covers the whole node unless asked, and a level beneath a
/// session's root has its own for as long as it is held, whoever publishes there.
#[tokio::test(start_paused = true)]
async fn each_held_level_has_its_own_view() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 1, DEFAULT_LINGER);
	let _a = session(&registry, "a");
	let room = registry.level(Path::from_static("a/room"));
	tick(&mut drain).await;
	let mut announced: Vec<_> = take_identities(&mut origin.consume().with_hidden(true).routes())
		.into_iter()
		.map(|(path, ..)| path)
		.collect();
	announced.sort();
	assert_eq!(announced, ["a/.stats/node", "a/room/.stats/node"]);

	for path in ["a/room/cam", "a/other/cam"] {
		moq_net::fuzz::bump_publisher_bytes(&registry, Path::new(path).unwrap(), &Tier::default(), 1);
	}
	let stats = crate::Consumer::new(view(&origin, "a/room").await.unwrap());
	let mut bucket = stats.bucket(Path::empty()).unwrap();
	let mut frame = pumping(&mut drain, bucket.next()).await.unwrap().unwrap();
	while frame.tiers.is_empty() {
		frame = pumping(&mut drain, bucket.next()).await.unwrap().unwrap();
	}
	let tier = &frame.tiers[""];
	assert_eq!(tier.publisher.bytes, 1, "nothing beside the level");
	assert!(tier.labels.is_empty(), "nor the session above it");

	drop((bucket, stats, room));
	for _ in 0..4 {
		tokio::task::yield_now().await;
	}
	tick(&mut drain).await;
	tick(&mut drain).await;
	assert!(view(&origin, "a/room").await.is_none());
	assert!(view(&origin, "a").await.is_some());
}

/// The counters that moved in a level's last interval reach its reader before the view ends, even
/// one that does not linger.
#[tokio::test(start_paused = true)]
async fn a_released_level_publishes_its_last_counters() {
	let registry = Registry::new(moq_net::stats::Config::new());
	let origin = produce_origin();
	let mut drain = root_drain(&registry, &origin, 0, Duration::ZERO);
	let first = session(&registry, "a");
	tick(&mut drain).await;
	let mut totals = crate::Consumer::new(view(&origin, "a").await.unwrap())
		.totals()
		.unwrap();
	pumping(&mut drain, totals.next()).await.unwrap().unwrap();
	drop(first);
	tick(&mut drain).await;
	tick(&mut drain).await;
	assert!(drain.views.is_empty());
	let mut last = None;
	while let Some(frame) = totals.next().await.unwrap() {
		last = Some(frame[""].sessions.sessions_ended);
	}
	assert_eq!(last, Some(1));
}
