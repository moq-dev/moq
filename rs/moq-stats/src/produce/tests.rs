use super::*;
use moq_net::stats::{SessionInfo, Tier};

fn drain(registry: Registry, origin: origin::Producer) -> Drain {
	drain_with_linger(registry, origin, Duration::from_secs(300))
}

fn drain_with_linger(registry: Registry, origin: origin::Producer, linger: Duration) -> Drain {
	Drain::new(Task {
		registry,
		origin,
		prefix: Path::from_static(".stats"),
		node: None,
		linger,
		interval: Duration::from_secs(1),
		observer: None,
	})
}

/// Keep unit encoders small and deterministic while exercising the producer's
/// bounded snapshot path in test builds.
pub(super) const MAX_GROUP_BYTES: u64 = 64 * 1024;

#[test]
fn node_path_is_single_node_view() {
	assert_eq!(
		advertised_path(&Path::from_static(".stats"), None).unwrap(),
		Path::from_static(".stats/node")
	);
	assert_eq!(
		advertised_path(&Path::from_static(".stats"), Some(&Path::from_static("sjc/1"))).unwrap(),
		Path::from_static(".stats/node/sjc/1")
	);
}

#[kio::test]
async fn prefix_tracks_are_reclaimed_when_the_reader_leaves() {
	let registry = Registry::new(moq_net::stats::Config::new().with_exclude(".stats".parse().unwrap()));
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry, origin);
	let now = kio::clock::now();
	drain.collect_at(now, false);
	let stamp = drain.stamp(now);
	let node = drain.node.as_mut().expect("node announced");
	node.adopt_prefix(&drain.report, Path::from_static("tenant"), None, drain.tick, stamp);
	assert_eq!(node.prefixes.len(), 1);
	node.serve_requests(&drain.report, drain.tick, stamp);
	assert!(node.prefixes.is_empty(), "unwanted prefix tracks must be reclaimed");
}

#[kio::test]
async fn prefix_tracks_respect_the_bucket_cap() {
	let registry = Registry::new(
		moq_net::stats::Config::new()
			.with_exclude(".stats".parse().unwrap())
			.with_max_buckets(1),
	);
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry, origin);
	let now = kio::clock::now();
	drain.collect_at(now, false);
	let stamp = drain.stamp(now);
	let node = drain.node.as_mut().expect("node announced");
	node.adopt_prefix(&drain.report, Path::from_static("first"), None, drain.tick, stamp);
	node.adopt_prefix(&drain.report, Path::from_static("second"), None, drain.tick, stamp);
	assert_eq!(node.prefixes.len(), 1);
	assert!(node.prefixes.contains_key("first"));
}

#[kio::test]
async fn depth_zero_bucket_track_lives_through_idle_drains() {
	let registry = Registry::new(moq_net::stats::Config::new().with_exclude(".stats".parse().unwrap()));
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry, origin);
	let first = kio::clock::now();
	drain.collect_at(first, false);
	drain.publish(first);
	assert!(drain.node.as_ref().unwrap().buckets.contains_key(""));
	let later = first.saturating_add(Duration::from_secs(301));
	drain.collect_at(later, false);
	drain.publish(later);
	assert!(drain.node.as_ref().unwrap().buckets.contains_key(""));
}

#[kio::test]
async fn bucket_churn_evicts_an_empty_track_before_admitting_the_next() {
	let registry = Registry::new(
		moq_net::stats::Config::new()
			.with_exclude(".stats".parse().unwrap())
			.with_bucket_depth(1)
			.with_max_buckets(1),
	);
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry.clone(), origin);
	let first = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("a/live")));
	let now = kio::clock::now();
	drain.collect_at(now, false);
	drain.publish(now);
	assert!(drain.node.as_ref().unwrap().buckets.contains_key("a"));
	drop(first);
	let ended = now.saturating_add(Duration::from_secs(1));
	drain.collect_at(ended, false);
	drain.publish(ended);
	let second = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("b/live")));
	let next = ended.saturating_add(Duration::from_secs(1));
	drain.collect_at(next, false);
	drain.publish(next);
	let buckets = &drain.node.as_ref().unwrap().buckets;
	assert!(buckets.contains_key("b"));
	assert!(!buckets.contains_key("a"));
	assert!(!buckets.contains_key(""));
	drop(second);
}

#[kio::test]
async fn live_bucket_keeps_its_epoch_during_same_drain_admission() {
	let registry = Registry::new(
		moq_net::stats::Config::new()
			.with_exclude(".stats".parse().unwrap())
			.with_bucket_depth(1)
			.with_max_buckets(2),
	);
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry.clone(), origin);
	let a = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("a/live")));
	let c = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("c/live")));
	let now = kio::clock::now();
	drain.collect_at(now, false);
	drain.publish(now);
	let epochs = |drain: &Drain| {
		drain
			.node
			.as_ref()
			.unwrap()
			.buckets
			.iter()
			.map(|(name, track)| (name.clone(), track.body.epoch.clone()))
			.collect::<std::collections::HashMap<_, _>>()
	};
	let before = epochs(&drain);
	drop(a);
	let ended = now.saturating_add(Duration::from_secs(1));
	drain.collect_at(ended, false);
	drain.publish(ended);
	let b = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("b/live")));
	let next = ended.saturating_add(Duration::from_secs(1));
	drain.collect_at(next, false);
	drain.publish(next);
	let after = epochs(&drain);
	assert_eq!(after.get("c"), before.get("c"), "live bucket keeps its run");
	assert!(after.contains_key("b"));
	drop((b, c));
}

#[kio::test]
async fn depth_bucket_lingers_then_rolls_to_a_new_epoch() {
	let registry = Registry::new(
		moq_net::stats::Config::new()
			.with_exclude(".stats".parse().unwrap())
			.with_bucket_depth(1)
			.with_max_buckets(2),
	);
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain_with_linger(registry.clone(), origin, Duration::from_secs(2));
	let first_row = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("a/live")));
	let first = kio::clock::now();
	drain.collect_at(first, false);
	drain.publish(first);
	let first_epoch = drain
		.node
		.as_ref()
		.unwrap()
		.buckets
		.get("a")
		.unwrap()
		.body
		.epoch
		.clone();
	drop(first_row);

	let closed = first.saturating_add(Duration::from_secs(1));
	drain.collect_at(closed, false);
	drain.publish(closed);
	let during_linger = first.saturating_add(Duration::from_secs(2));
	drain.collect_at(during_linger, false);
	drain.publish(during_linger);
	assert_eq!(
		drain.node.as_ref().unwrap().buckets.get("a").unwrap().body.epoch,
		first_epoch,
		"an empty bucket keeps its track during linger",
	);

	let expired = first.saturating_add(Duration::from_secs(4));
	drain.collect_at(expired, false);
	drain.publish(expired);
	assert!(!drain.node.as_ref().unwrap().buckets.contains_key("a"));

	let second_row = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::from_static("a/live")));
	let relisted = expired.saturating_add(Duration::from_secs(1));
	drain.collect_at(relisted, false);
	drain.publish(relisted);
	let second_epoch = drain
		.node
		.as_ref()
		.unwrap()
		.buckets
		.get("a")
		.unwrap()
		.body
		.epoch
		.clone();
	assert_ne!(second_epoch, first_epoch, "a relisted bucket starts a new epoch");
	drop(second_row);
}

#[kio::test]
async fn failed_node_announcement_does_not_panic_the_drain() {
	let registry = Registry::new(moq_net::stats::Config::new().with_exclude(".stats".parse().unwrap()));
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut drain = drain(registry, origin);
	drain.task.node = Some(Path::new(&vec!["x"; Path::MAX_PARTS].join("/")).unwrap());
	let now = kio::clock::now();
	drain.collect_at(now, false);
	assert!(drain.node.is_none());
	assert!(drain.node_failed);
	drain.collect_at(now.saturating_add(Duration::from_secs(1)), false);
}
