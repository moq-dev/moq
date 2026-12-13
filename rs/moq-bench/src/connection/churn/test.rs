use super::*;
use rand::SeedableRng;

#[tokio::test(start_paused = true)]
async fn zipf_targets_are_reproducible_and_leave_cold_publishers() {
	let plan = Plan::new(32, Duration::ZERO);
	let counts = |seed| {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		let mut counts = [0; 32];
		for i in 32..160 {
			let slot = plan.assign(i, &mut rng);
			assert_eq!(slot.publisher % 2, i % 2);
			counts[slot.publisher as usize] += 1;
		}
		counts
	};
	let placement = counts(42);
	assert_eq!(placement, counts(42));
	assert_ne!(placement, counts(43));
	assert!(placement.contains(&0));
	assert!(placement[0] > placement[30] && placement[1] > placement[31]);
}

#[tokio::test(start_paused = true)]
async fn publisher_and_viewer_rotate_together_and_skip_expired_names() {
	let plan = Plan::new(2, Duration::from_secs(2));
	let mut rng = rand::rngs::StdRng::seed_from_u64(1);
	let publisher = plan.assign(0, &mut rng);
	let viewer = plan.assign(2, &mut rng);
	let start = clock::now();
	let (n, end) = publisher.generation(start, 1000);
	assert_eq!(n, 0);
	assert_eq!(end - start, Duration::from_millis(2500));
	assert_eq!(viewer.generation(start, 1000), (0, end));
	assert_eq!(
		viewer.generation(end, 1000),
		(1, end.saturating_add(Duration::from_secs(1)))
	);
	assert_eq!(
		publisher.generation(end.saturating_add(Duration::from_secs(3)), 1000).0,
		4
	);
}

#[tokio::test(start_paused = true)]
async fn lossless_rejoin_fetches_missing_groups_and_rejects_an_unfillable_gap() {
	let broadcast = broadcast::Info::new().produce();
	let chat = broadcast
		.create_track("chat", track::Info::default().with_max_age(None))
		.unwrap();
	let stats = Stats::default();
	let mut sequence = Sequence::new(&stats);
	sequence.reached(0, true).unwrap();
	for key in [1u64, 2, 3] {
		chat.append_group(Frame::new(
			Timestamp::unscaled(key),
			Bytes::copy_from_slice(&key.to_be_bytes()),
		))
		.unwrap()
		.finish()
		.unwrap();
	}
	let source = chat.consume();
	let _finished = chat.finish().unwrap();
	lossless(source, &mut sequence).await.unwrap();
	assert_eq!(stats.groups_recv.load(Ordering::Relaxed), 3);
	assert_eq!(sequence.last, Some(3));
	assert_eq!(stats.groups_recovered.load(Ordering::Relaxed), 2);
	let mut missing = Sequence::new(&stats);
	let empty = broadcast
		.create_track("missing", track::Info::default().with_max_age(None))
		.unwrap();
	empty
		.append_group(Frame::new(
			Timestamp::unscaled(2),
			Bytes::copy_from_slice(&2u64.to_be_bytes()),
		))
		.unwrap()
		.finish()
		.unwrap();
	missing.reached(0, true).unwrap();
	let source = empty.consume();
	let _finished = empty.finish().unwrap();
	assert!(lossless(source, &mut missing).await.is_err());
}
