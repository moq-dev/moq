use super::*;

/// A join starts at the oldest group still within [`MAX_DELAY`], never at the history below it.
#[tokio::test(start_paused = true)]
async fn a_join_reaches_back_by_the_delay_alone() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(Duration::from_secs(1));
	let mut video = broadcast.create_track("video", info).unwrap();
	// Group 100 is superseded at the live edge, and group 0 was more than the delay behind it.
	for millis in [0, 100, 300] {
		let timestamp = moq_net::Timestamp::from_millis(millis).unwrap();
		video
			.write_frame(moq_net::frame::Frame::new(timestamp, &b"key"[..]))
			.unwrap();
	}

	let mut groups = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(live())
		.await
		.unwrap()
		.ordered();
	for start in [100, 300] {
		assert_eq!(groups.next_group().await.unwrap().unwrap().start, start);
	}
}
