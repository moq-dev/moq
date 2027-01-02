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

#[tokio::test(start_paused = true)]
async fn closed_paths_leave_on_departure() {
	check_path_removal("depart").await;
}

#[tokio::test(start_paused = true)]
async fn closed_paths_leave_on_finish() {
	check_path_removal("finish").await;
}

#[tokio::test(start_paused = true)]
async fn closed_paths_leave_on_unlist() {
	check_path_removal("unlist").await;
}

async fn check_path_removal(end: &str) {
	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	tokio::spawn(moq_net::clock::run(driver));
	let route = origin.route(".stats/node/a", Default::default()).unwrap();
	let frame = bucket_frame("live/cam", 42);
	let tenant = Path::new("tenant").unwrap();
	let name = crate::bucket_track(&tenant, &frame.epoch);
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let listing = route.broadcast().requests().lister().unwrap();
	let track = route
		.broadcast()
		.reserve_unlisted_track(name.clone())
		.unwrap()
		.accept(info.clone());
	listing.add(name.clone(), info).unwrap();
	listing.synced();
	let mut writer = moq_json::snapshot::Producer::new(track, Default::default());
	writer.update(&frame, Timestamp::from_millis(1).unwrap()).unwrap();
	let aggregate = Consumer::new(origin.consume(), Config::new()).unwrap();
	let mut bucket = aggregate.bucket(tenant);
	let first = bucket.next().await.unwrap().unwrap();
	assert_eq!(first[""].paths["live/cam"].publisher.bytes, 42);
	let _finished = match end {
		"finish" => Some(writer.finish().unwrap()),
		"unlist" => {
			// The origin forwards listings asynchronously. Observe the withdrawal
			// at the same broadcast as the aggregator, while the writer stays live.
			let front = origin.consume().request(".stats/node/a", None).await.unwrap();
			let mut tracks = front.tracks().unwrap();
			assert!(matches!(
				tracks.next().await.unwrap(),
				Some(broadcast::TracksEvent::Added { .. })
			));
			assert!(matches!(
				tracks.next().await.unwrap(),
				Some(broadcast::TracksEvent::Synced)
			));
			listing.remove(broadcast::Kind::Track, name).unwrap();
			assert!(matches!(
				tracks.next().await.unwrap(),
				Some(broadcast::TracksEvent::Removed { .. })
			));
			None
		}
		_ => {
			drop(route);
			None
		}
	};
	let Poll::Ready(Ok(Some(next))) = bucket.poll_next(&Waiter::noop()) else {
		panic!("{end} did not publish the removal");
	};
	assert!(next[""].paths.is_empty(), "{end}");
	assert_eq!(next[""].publisher.bytes, 42);
}

#[tokio::test(start_paused = true)]
async fn a_node_returning_in_the_same_poll_still_pins_retired_paths() {
	let mut previous = Bucketed::default();
	previous.observe(bucket_frame("live/cam", 10));
	previous.depart();
	let mut retired = BTreeMap::new();
	previous.contribute(&mut retired);
	let mut node = Node {
		reader: Reader::Ended,
		listing: None,
		newest: None,
		path: Path::new("a").unwrap(),
		identity: Identity::random(),
		shape: Bucketed::default(),
		departed: Some(kio::clock::now()),
		adopted: false,
	};
	node.shape.observe(bucket_frame("live/cam", 2));
	assert!(node.depart());
	// A restart adopts the node before pruning, without a fresh snapshot.
	node.departed = None;
	node.depart();
	Bucketed::prune_retired(&mut retired, [&node.shape].into_iter());
	let mut live = BTreeSet::new();
	node.shape.live_keys(&mut live);
	node.shape.contribute_live(&mut retired, &live);
	assert_eq!(retired[""].paths["live/cam"].publisher.bytes, 12);

	// The bucket left while the node was offline. Its new listing has no
	// removal to report, but its first complete inventory proves absence.
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let route = origin.route(".stats/node/a", Default::default()).unwrap();
	let lister = route.broadcast().requests().lister().unwrap();
	node.listing = Some(Listing {
		tracks: route.broadcast().consume().tracks().unwrap(),
		offered: None,
	});
	node.reader = Reader::Waiting;
	let mut poll = |node: &mut Node<Bucketed>| {
		advance(
			node,
			&origin.consume(),
			&Default::default(),
			"tenant",
			&Waiter::noop(),
			&mut retired,
		)
	};
	assert!(!poll(&mut node));
	assert!(node.shape.has_paths());
	lister.synced();
	assert!(poll(&mut node));
	assert!(!node.shape.has_paths());
	Bucketed::prune_retired(&mut retired, [&node.shape].into_iter());
	assert!(retired[""].paths.is_empty());
}

#[test]
fn unlisting_before_the_last_frame_does_not_reopen_pairs() {
	let mut bucket = Bucketed::default();
	let mut frame = bucket_frame("live/cam", 42);
	frame.tiers.get_mut("").unwrap().publisher.announces_started = 5;
	bucket.observe(frame.clone());
	assert!(bucket.unlist());
	let mut before_end = BTreeMap::new();
	bucket.contribute_live(&mut before_end, &BTreeSet::new());
	assert!(before_end[""].paths.is_empty());
	assert_eq!(before_end[""].publisher.announces_ended, 0);
	frame.tiers.get_mut("").unwrap().publisher.bytes += 1;
	bucket.observe(frame);
	bucket.unlist();
	bucket.depart();
	let mut merged = BTreeMap::new();
	bucket.contribute_live(&mut merged, &BTreeSet::new());
	assert_eq!(merged[""].publisher.bytes, 43);
	assert_eq!(merged[""].publisher.announces_started, 5);
	assert_eq!(merged[""].publisher.announces_ended, 5);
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
