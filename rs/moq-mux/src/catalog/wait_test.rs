pub(crate) use crate::test_support::wait::*;
use std::time::Duration;

use hang::catalog::{VideoCodec, VideoConfig};

/// A measurement below what the caller declared never becomes the floor for a later config.
#[test]
fn an_unset_jitter_keeps_a_declaration_above_the_measurement() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(TIMEOUT));
	let mut config = vp8();
	config.jitter = Some(Duration::from_millis(100));
	let mut video = test.video(config.clone());
	video.reorder(Duration::from_millis(80));
	write(&mut video, 0..41);
	assert!(test.published().is_some());
	video.set(vp8()).unwrap();
	assert_eq!(video.config().unwrap().jitter, config.jitter);
}

/// A decoder change mid-wait measures the successor afresh: nothing the outgoing track measured
/// settles the wait or reaches the moved entry.
#[test]
fn a_decoder_change_measures_the_successor() {
	let _clock = crate::clock::mock();
	// Before any frame, before the outgoing track measured, and after it did.
	for written in [0, 5, 41] {
		let mut test = Test::new(Some(TIMEOUT));
		let mut video = test.video(vp8());
		// Holds the catalog back once the video is measured.
		let audio = test.audio();
		video.reorder(Duration::from_millis(80));
		write(&mut video, 0..written);

		let next = VideoConfig::new("avc1.42c01e".parse::<VideoCodec>().unwrap());
		video.reconfigure(next.clone()).unwrap();
		let mut moved = next;
		moved.track = Some("video/1".into());
		assert_eq!(video.config().unwrap(), moved, "{written} frames");
		drop(audio);
		assert!(test.published().is_none(), "{written} frames: still measuring");

		write(&mut video, 50..91);
		let first = test.published().expect("the successor is measured");
		let config = &first.video.renditions["video"];
		assert_eq!(config.track.as_deref(), Some("video/1"));
		assert_eq!((config.framerate, config.bitrate), (Some(25.0), Some(200_000)));
		assert_eq!(config.jitter, None, "the outgoing track's jitter");
	}
}
