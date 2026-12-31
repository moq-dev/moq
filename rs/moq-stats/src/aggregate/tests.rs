use std::time::Duration;

use super::*;

#[tokio::test(start_paused = true)]
async fn consumer_reads_a_published_totals_frame() {
	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	tokio::spawn(moq_net::clock::run(driver));
	let route = origin
		.route(".stats/node/a", moq_net::origin::RouteOptions::default())
		.unwrap();
	let track = route
		.broadcast()
		.create_track(
			TOTALS_TRACK,
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	let mut writer = moq_json::snapshot::Producer::new(track, Default::default());
	let mut frame = TotalsFrame::new();
	let mut traffic = Traffic::default();
	traffic.bytes = 7;
	frame.insert(
		String::new(),
		Totals {
			publisher: traffic,
			..Totals::default()
		},
	);
	writer
		.update(&frame, moq_net::Timestamp::from_millis(1).unwrap())
		.unwrap();

	let aggregate = Consumer::new(origin.consume(), Config::new()).unwrap();
	let mut totals = aggregate.totals();
	let received = totals.next().await.unwrap().unwrap();
	assert_eq!(received, frame);
}

#[test]
fn aggregate_rejects_zero_grace() {
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let origin = origin.consume();
	let result = Consumer::new(origin, Config::new().with_grace(Duration::ZERO));
	assert!(matches!(result, Err(crate::Error::ZeroGrace)));
}

#[test]
fn cumulative_traffic_merges_and_closes_open_pairs() {
	let mut total = Traffic::default();
	total.announces_started = 3;
	total.bytes = 10;
	let mut next = Traffic::default();
	next.announces_started = 2;
	next.bytes = 4;
	assert!(next.regressed(&total));
	Mergeable::merge(&mut total, next);
	assert_eq!(total.bytes, 14);
	assert_eq!(total.announces_started, 5);
	let retired = Mergeable::retire(total);
	assert_eq!(retired.announces_ended, retired.announces_started);
}

fn bucket_frame(path: &str, bytes: u64) -> BucketFrame {
	let mut paths = BTreeMap::new();
	let mut publisher = Traffic::default();
	publisher.bytes = bytes;
	paths.insert(
		path.to_string(),
		Usage {
			publisher,
			..Usage::default()
		},
	);
	let mut tiers = BTreeMap::new();
	let mut bucket = Bucket::default();
	bucket.publisher.bytes = bytes;
	bucket.paths = paths;
	let _ = tiers.insert(String::new(), bucket);
	BucketFrame {
		epoch: Epoch::mint(),
		tiers,
	}
}

#[test]
fn retired_paths_stay_monotonic_while_another_node_is_live() {
	let mut retired = BTreeMap::new();
	let mut relay_a = Bucketed::default();
	let mut relay_b = Bucketed::default();
	relay_a.observe(bucket_frame("live/cam", 10 * 1024 * 1024 * 1024));
	relay_b.observe(bucket_frame("live/cam", 2 * 1024 * 1024 * 1024));
	relay_a.depart();
	let mut live_paths = BTreeSet::new();
	relay_b.live_keys(&mut live_paths);
	let mut grace = BTreeMap::new();
	relay_a.contribute_live(&mut grace, &live_paths);
	relay_b.contribute_live(&mut grace, &live_paths);
	assert_eq!(grace[""].paths["live/cam"].publisher.bytes, 12 * 1024 * 1024 * 1024);
	relay_a.contribute(&mut retired);
	Bucketed::prune_retired(&mut retired, [&relay_b].into_iter());

	let mut merged = retired.clone();
	let mut live_paths = BTreeSet::new();
	relay_b.live_keys(&mut live_paths);
	relay_b.contribute_live(&mut merged, &live_paths);
	assert_eq!(merged[""].paths["live/cam"].publisher.bytes, 12 * 1024 * 1024 * 1024);
	assert_eq!(retired[""].publisher.bytes, 10 * 1024 * 1024 * 1024);

	// A reader failure makes B stale, but it is still announced and must keep
	// the path monotonic until its next frame arrives.
	relay_b.depart();
	let mut live_paths = BTreeSet::new();
	relay_b.live_keys(&mut live_paths);
	Bucketed::prune_retired(&mut retired, [&relay_b].into_iter());
	let mut merged = retired.clone();
	relay_b.contribute_live(&mut merged, &live_paths);
	assert_eq!(merged[""].paths["live/cam"].publisher.bytes, 12 * 1024 * 1024 * 1024);

	relay_b.observe(BucketFrame {
		epoch: relay_b.epoch.clone().unwrap(),
		tiers: BTreeMap::new(),
	});
	Bucketed::prune_retired(&mut retired, [&relay_b].into_iter());
	assert!(!retired[""].paths.contains_key("live/cam"));
	assert_eq!(retired[""].publisher.bytes, 10 * 1024 * 1024 * 1024);
	let mut merged = retired.clone();
	let mut live_paths = BTreeSet::new();
	relay_b.live_keys(&mut live_paths);
	relay_b.contribute_live(&mut merged, &live_paths);
	assert!(!merged[""].paths.contains_key("live/cam"));
}

#[test]
fn retired_paths_are_bounded_under_distinct_node_churn() {
	let mut retired = BTreeMap::new();
	let mut total = 0;
	for index in 0..500 {
		let mut node = Bucketed::default();
		let path = format!("ended/{index}");
		node.observe(bucket_frame(&path, 1));
		node.depart();
		node.contribute(&mut retired);
		Bucketed::prune_retired(&mut retired, std::iter::empty());
		total += 1;
		assert_eq!(retired.len(), 1);
		assert!(retired[""].paths.is_empty());
		assert_eq!(retired[""].publisher.bytes, total);
	}
}
