use bytes::Bytes;
use moq_mux::catalog::hang::Wire;
use moq_mux::container::{Frame, Kind};
use std::time::Duration;

fn frame(timestamp: u64) -> Frame {
	Frame::new(
		moq_net::Timestamp::from_micros(timestamp).unwrap(),
		Bytes::from_static(&[0]),
	)
	.with_keyframe(true)
}

fn mock_clock() -> kio::clock::Entered {
	kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter()
}

#[test]
fn video_reconfigure_rotates_identity_and_finishes_previous_track() {
	let _clock = mock_clock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let old = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let old_handle = old.clone();
	let config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	let mut producer = catalog.video(old, Wire::legacy(Kind::Video), config).unwrap();
	for i in 0..40 {
		producer.write(frame(i * 40_000)).unwrap();
	}
	producer.cut(None).unwrap();
	assert_eq!(catalog.snapshot().sync.interval, Some(Duration::from_millis(40)));

	let next = hang::catalog::VideoConfig::new("avc1.42c01e".parse::<hang::catalog::VideoCodec>().unwrap());
	producer.reconfigure(next).unwrap();

	assert!(old_handle.finished().is_some());
	assert_eq!(producer.name(), "video");
	assert_eq!(producer.demand().name(), "video/1");
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.sync.interval, Some(Duration::from_millis(40)));
	assert!(!snapshot.video.renditions.contains_key("video/1"));
	assert_eq!(snapshot.video.renditions["video"].track.as_deref(), Some("video/1"));
	let json = serde_json::to_value(&snapshot).unwrap();
	assert_eq!(json["video"]["renditions"]["video"]["version"], 4);
}

#[test]
fn audio_reconfigure_rotates_identity_and_finishes_previous_track() {
	let _clock = mock_clock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let old = broadcast
		.create_track("audio", catalog.track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let old_handle = old.clone();
	let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	let mut producer = catalog.audio(old, Wire::legacy(Kind::Audio), config).unwrap();
	for i in 0..80 {
		producer.write(frame(i * 20_000)).unwrap();
	}
	producer.cut(None).unwrap();
	assert_eq!(catalog.snapshot().sync.interval, Some(Duration::from_millis(20)));

	let next = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 44_100, 2);
	producer.reconfigure(next).unwrap();

	assert!(old_handle.finished().is_some());
	assert_eq!(producer.name(), "audio");
	assert_eq!(producer.demand().name(), "audio/1");
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.sync.interval, Some(Duration::from_millis(20)));
	assert!(!snapshot.audio.renditions.contains_key("audio/1"));
	assert_eq!(snapshot.audio.renditions["audio"].track.as_deref(), Some("audio/1"));
	let json = serde_json::to_value(&snapshot).unwrap();
	assert_eq!(json["audio"]["renditions"]["audio"]["version"], 4);
}

#[test]
fn repeated_reconfigure_keeps_rendition_id_and_rejects_same_track_identity_change() {
	let _clock = mock_clock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let track = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	let mut producer = catalog.video(track, Wire::legacy(Kind::Video), config).unwrap();

	for (codec, name) in [("avc1.42c01e", "video/1"), ("vp09.00.10.08", "video/2")] {
		let next = hang::catalog::VideoConfig::new(codec.parse::<hang::catalog::VideoCodec>().unwrap());
		producer.reconfigure(next).unwrap();
		assert_eq!(producer.name(), "video");
		assert_eq!(producer.demand().name(), name);
		assert_eq!(
			catalog.snapshot().video.renditions["video"].track.as_deref(),
			Some(name)
		);
	}

	let mut changed = hang::catalog::VideoConfig::new("avc1.42c01e".parse::<hang::catalog::VideoCodec>().unwrap());
	changed.track = Some("video/2".into());
	let err = producer.set(changed).unwrap_err();
	assert!(matches!(err, moq_mux::Error::IdentityChanged(name) if name == "video"));
}
