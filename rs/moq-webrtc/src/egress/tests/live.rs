use super::*;

#[tokio::test(start_paused = true)]
async fn joins_at_the_latest_keyframe() {
	let origin = produce_origin();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(Duration::from_secs(1));
	let mut video = broadcast.create_track("video", info).unwrap();
	// Both groups are inside the window for delivering a superseded group's tail.
	for millis in [0, 50] {
		let timestamp = moq_net::Timestamp::from_millis(millis).unwrap();
		video
			.write_frame(moq_net::frame::Frame::new(timestamp, &b"key"[..]))
			.unwrap();
	}

	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let mut groups = subscribe_live(&source, None, "video").await.unwrap().ordered();
	assert_eq!(groups.next_group().await.unwrap().unwrap().start, 50);
}
