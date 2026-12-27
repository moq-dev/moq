use super::*;

#[test]
fn a_failed_final_flush_cannot_be_reopened_by_a_cut() {
	let track = track_producer("video", hang::container::track_info(hang::catalog::PRIORITY.video));
	let mut producer = Producer::new(track, RejectAt(0)).with_buffer(std::time::Duration::from_secs(1));
	producer.write(frame(0, true)).unwrap();
	assert!(producer.finish_in_place().is_err());

	// An owner may still cut and end the track during cleanup.
	producer.cut(None).unwrap();
	producer.end().unwrap();
	assert!(producer.write(frame(40_000, true)).is_err());
	assert!(producer.finish_in_place().is_err());
	assert!(producer.track().finished().is_none());
}

#[test]
fn a_streamed_commit_cannot_reopen_a_failed_track() {
	let track = track_producer("video", hang::container::track_info(hang::catalog::PRIORITY.video));
	let mut producer = Producer::new(track, Wire::legacy(Kind::Video));
	let mut streamed = producer.open(frame(0, true), 2).unwrap();
	streamed.write(&[1, 2]).unwrap();
	producer.fail();
	assert!(producer.commit(streamed).is_err());
	assert!(producer.needs_keyframe());
	assert!(producer.open(frame(40_000, true), 2).is_err());
	assert!(producer.write(frame(40_000, true)).is_err());
}

#[tokio::test]
async fn a_cut_keeps_skipping_deltas_after_a_dropped_keyframe() {
	let track = track_producer("video", hang::container::track_info(hang::catalog::PRIORITY.video));
	let consumer = track.subscribe(replay());
	let mut producer = Producer::new(track, Wire::legacy(Kind::Video));
	producer.write(frame(0, true)).unwrap();
	producer.cut(None).unwrap();
	producer.write(frame(0, true)).unwrap();
	producer.cut(None).unwrap();
	producer.write(frame(40_000, false)).unwrap();
	assert!(producer.needs_keyframe());
	producer.write(frame(80_000, true)).unwrap();
	let _finished = producer.finish().unwrap();
	assert_eq!(
		media(collect_payloads(consumer, Wire::legacy(Kind::Video)).await),
		[vec![0], vec![80_000]]
	);
}

#[test]
fn losing_a_group_between_the_last_chunk_and_commit_skips_its_deltas() {
	const SIZE: usize = 10_000;
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let route = origin
		.with_live_edges(Some(SIZE as u64))
		.route("live", moq_net::origin::RouteOptions::default())
		.unwrap();
	let create = |name: &str| {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let track = route.broadcast().create_track(name, info).unwrap();
		Producer::new(track, Wire::legacy(Kind::Video))
	};
	let mut producer = create("video");
	producer.write(frame(0, true)).unwrap();
	let mut streamed = producer.open(frame(40_000, false), SIZE).unwrap();
	streamed.write(&vec![0; SIZE]).unwrap();
	// No further chunk arrives to notice the eviction. The commit has to handle it.
	let mut other = create("other");
	other.write(sized_frame(0, true, 2 * SIZE)).unwrap();
	producer.commit(streamed).unwrap();
	producer.write(frame(80_000, false)).unwrap();
	assert!(producer.needs_keyframe());
	producer.write(frame(120_000, true)).unwrap();
	assert!(!producer.needs_keyframe());
	let _finished = producer.finish().unwrap();
}
