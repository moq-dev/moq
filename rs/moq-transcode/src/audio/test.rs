use super::*;
use moq_net::track;

#[test]
fn coalescing_seals_only_the_first_smallest_gap() {
	let mut history = History::default();
	for i in 0..MAX_LIVE_SPANS as u64 {
		let key = i * 10;
		assert!(history.begin(key, false));
		history.extend_end(key + if i == 3 || i == 5 { 9 } else { 2 });
	}
	assert_eq!(history.sealed_span(39), None);
	assert!(history.begin(MAX_LIVE_SPANS as u64 * 10, false));
	assert_eq!(history.live.len(), MAX_LIVE_SPANS);
	assert_eq!(history.sealed_span(39), Some(30..42));
	assert_eq!(history.sealed_span(59), None);
	assert_eq!(history.sealed_span(2), None);
}

#[test]
fn churn_never_reopens_a_live_key() {
	let mut history = History {
		last_fill: Some(1),
		..Default::default()
	};
	assert!(!history.begin(1, false));
	for i in 1..=3 * MAX_LIVE_SPANS as u64 {
		let key = i * 10;
		assert!(history.begin(key, false));
		assert!(history.begin(key + 3, true));
		history.extend_end(key + 6);
		assert!(history.live.len() <= MAX_LIVE_SPANS);
		for old in 1..=i {
			for offset in 0..6 {
				assert!(history.sealed_span(old * 10 + offset).is_some());
			}
		}
	}
}

#[tokio::test(start_paused = true)]
async fn one_fetch_refuses_the_entire_expired_live_span() {
	let output = broadcast::Info::new().produce();
	let track = output
		.create_track("opus", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let fills = track.requests();
	let mut reader = track.subscribe(
		track::Subscription::default()
			.with_ranges([track::Range::from(track::Start::Time(1)).with_order(track::Order::Ascending)]),
	);
	crate::testing::stand_in(&track, &fills, 5_000_000).finish().unwrap();
	let waiter = kio::Waiter::noop();
	while let std::task::Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let start = fills.requested_fill().await.unwrap().unwrap();
	start.accept(0, None).unwrap().unwrap().finish().unwrap();
	while let std::task::Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let fill = fills.requested_fill().await.unwrap().unwrap();
	assert_eq!((fill.start().group, fill.end()), (1, 5_000_000));

	let broadcast = output.consume();
	let input = Arc::new(Input::new(&broadcast, "pcm", &AudioConfig::new(AudioCodec::Pcm, 48_000, 1)).unwrap());
	let mut history = History::default();
	assert!(history.begin(1, false));
	history.extend_end(4_000_000);
	let (_trigger, retire) = Retire::channel();
	let rung = rung::Rung {
		linger: Duration::ZERO,
		source: input.track.clone(),
		feed: input.feed.clone(),
		media: Target {
			input,
			config: AudioRung::new(encode::Codec::Opus).config(Layout::Mono).unwrap(),
			history: Arc::new(Mutex::new(history)),
		},
		broadcast,
		scale: hang::container::TIMESCALE,
		ending: retire.clone(),
		retire,
	};
	assert_eq!(fill.wanted(), Some(1));
	rung::fetch(&rung, &fill, 1, &tokio::sync::Semaphore::new(1))
		.await
		.unwrap();
	assert_eq!(fill.wanted(), Some(4_000_000));
}
