use std::task::Poll;
use std::time::Duration;

use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};

use super::hang::{Catalog, Wire};
use super::{Config, Consumer, Producer, Stream};
use crate::container::{Frame, Kind};

type Video = crate::container::Producer<Wire, VideoConfig>;
type Audio = crate::container::Producer<Wire, AudioConfig>;

/// Longer than any track here takes to measure.
const TIMEOUT: Duration = Duration::from_secs(5);

struct Test {
	broadcast: moq_net::broadcast::Producer,
	catalog: Producer,
	consumer: Consumer,
}

impl Test {
	fn new(wait: Option<Duration>) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default().with_estimate_wait(wait)).unwrap();
		let consumer = catalog.consume().unwrap();
		Self {
			broadcast,
			catalog,
			consumer,
		}
	}

	fn track(&mut self, name: &str) -> moq_net::track::Producer {
		let info = self.catalog.track_info(0);
		self.broadcast.create_track(name, info).unwrap()
	}

	fn video(&mut self, config: VideoConfig) -> Video {
		let track = self.track("video");
		let reserved = self.catalog.reserve();
		reserved.video(track, Wire::legacy(Kind::Video), config).unwrap()
	}

	fn audio(&mut self) -> Audio {
		let track = self.track("audio");
		let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		let reserved = self.catalog.reserve();
		reserved.audio(track, Wire::legacy(Kind::Audio), config).unwrap()
	}

	/// The next catalog on the wire.
	fn published(&mut self) -> Option<Catalog> {
		match self.consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(next) => next.unwrap().map(|next| next.value),
			Poll::Pending => None,
		}
	}
}

fn vp8() -> VideoConfig {
	VideoConfig::new(VideoCodec::VP8)
}

/// Write `frames` of 25 fps video in groups of ten, from frame `start`, 1000 bytes each.
fn write<R: Clone + Send + 'static>(track: &mut crate::container::Producer<Wire, R>, frames: std::ops::Range<u64>) {
	for frame in frames {
		track
			.write(Frame {
				timestamp: moq_net::Timestamp::from_millis(frame * 40).unwrap(),
				decode: None,
				duration: None,
				payload: bytes::Bytes::from_static(&[0; 1000]),
				keyframe: frame % 10 == 0,
			})
			.unwrap();
	}
}

#[test]
fn nothing_waits_by_default() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(None);
	let mut video = test.video(vp8());
	let first = test.published().expect("published before any media");
	assert_eq!(first.video.renditions["video"], vp8());
	write(&mut video, 0..60);
	assert_eq!(video.estimate().framerate, Some(25.0));
	// Only the join interval follows, once the window closed.
	let mut later = first;
	later.sync.interval = Some(Duration::from_millis(400));
	assert_eq!(test.published(), Some(later), "a measured rate never republishes");
	assert_eq!(test.published(), None);
}

/// The initial catalog is withheld until every track closed its window, and carries what they
/// measured. It is static from then on.
#[test]
fn the_catalog_waits_for_every_measurement() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(TIMEOUT));
	let mut video = test.video(vp8());
	let mut audio = test.audio();
	video.reorder(Duration::from_millis(80));
	write(&mut video, 0..41);
	assert!(video.estimate().bitrate.is_some());
	assert!(test.published().is_none(), "the audio is still measuring");
	write(&mut audio, 0..41);
	let first = test.published().expect("both are measured");
	let config = &first.video.renditions["video"];
	assert_eq!((config.framerate, config.bitrate), (Some(25.0), Some(200_000)));
	assert_eq!(config.jitter, Some(Duration::from_millis(80)));
	assert_eq!(first.audio.renditions["audio"].bitrate, Some(200_000));
	assert_eq!(
		first.sync.interval,
		Some(Duration::from_millis(400)),
		"measured over the same windows"
	);

	write(&mut video, 41..200);
	assert!(test.published().is_none());
	video.set(vp8()).unwrap();
	assert!(
		test.published().is_none(),
		"a config stating less keeps what was measured"
	);
	let mut config = vp8();
	config.jitter = Some(Duration::from_millis(40));
	video.set(config.clone()).unwrap();
	video.set(config).expect("the caller lowered nothing");
	assert!(test.published().is_none());
}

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

/// A caller's own rates stand, and a track declaring them all has nothing to wait for.
#[test]
fn a_declared_track_does_not_wait() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(TIMEOUT));
	let mut config = vp8();
	config.framerate = Some(30.0);
	config.bitrate = Some(9);
	let _video = test.video(config.clone());
	assert_eq!(test.published().unwrap().video.renditions["video"], config);
}

/// A clip shorter than the window goes out when its track ends, and one abandoned stops holding the
/// others back.
#[test]
fn an_ended_track_stops_the_wait() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(TIMEOUT));
	let mut video = test.video(vp8());
	let audio = test.audio();
	video.reorder(Duration::from_millis(40));
	write(&mut video, 0..5);
	let _video = video.finish().unwrap();
	assert!(test.published().is_none());
	drop(audio);
	let first = test.published().expect("nothing is left to measure");
	assert_eq!(
		first.video.renditions["video"].jitter,
		Some(Duration::from_millis(40)),
		"what the clip did measure"
	);
	assert!(first.audio.renditions.is_empty());
}

#[test]
fn finishing_the_catalog_stops_the_wait() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(TIMEOUT));
	let _video = test.video(vp8());
	test.catalog.finish().unwrap();
	assert_eq!(test.published().unwrap().video.renditions["video"], vp8());
}

/// A sparse track holds the others for the timeout's worth of their media, however fast it is read,
/// and never holds a reservation open.
#[test]
fn a_sparse_track_holds_at_most_the_timeout_of_media() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(Duration::from_secs(2)));
	let mut video = test.video(vp8());
	let _audio = test.audio();
	let reserved = test.catalog.reserve();
	write(&mut video, 0..50);
	assert!(test.published().is_none());
	write(&mut video, 50..71);
	assert!(test.published().is_none(), "a reservation outlasts the wait");
	drop(reserved);
	let first = test.published().expect("two seconds of video passed");
	assert_eq!(first.video.renditions["video"].framerate, Some(25.0));
	assert_eq!(first.audio.renditions["audio"].bitrate, None);
}

/// The timeout passes in the middle of a group as well, whether or not the frames are buffered.
#[test]
fn an_open_group_counts_toward_the_timeout() {
	let _clock = crate::clock::mock();
	for buffer in [Duration::ZERO, Duration::from_secs(60)] {
		let mut test = Test::new(Some(Duration::from_secs(2)));
		let mut video = test.video(vp8()).with_buffer(buffer);
		for frame in 0..=50 {
			assert!(test.published().is_none(), "frame {frame}");
			video
				.write(Frame {
					timestamp: moq_net::Timestamp::from_millis(frame * 40).unwrap(),
					decode: None,
					duration: None,
					payload: bytes::Bytes::from_static(&[0; 1000]),
					keyframe: frame == 0,
				})
				.unwrap();
		}
		assert!(test.published().is_some(), "two seconds of video passed");
	}
}

/// A track with nothing to measure holds nothing back, but its media still counts toward the timeout
/// from when that starts.
#[test]
fn a_declared_track_counts_toward_the_timeout() {
	let _clock = crate::clock::mock();
	let mut test = Test::new(Some(Duration::from_secs(2)));
	let mut config = vp8();
	config.framerate = Some(25.0);
	config.bitrate = Some(200_000);
	let reserved = test.catalog.reserve();
	let mut video = test.video(config);
	write(&mut video, 0..71);
	let _audio = test.audio();
	drop(reserved);
	write(&mut video, 71..120);
	assert!(
		test.published().is_none(),
		"the media before the first measured track started no timeout"
	);
	write(&mut video, 120..121);
	assert!(test.published().is_some(), "two seconds of video passed since");
}

/// A refused initial publish leaves the wait on for the next one.
#[test]
fn a_refused_publish_keeps_waiting() {
	let _clock = crate::clock::mock();
	let duplicate = |catalog: &mut Catalog| {
		let audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		catalog.video.renditions.insert("main".to_string(), vp8());
		catalog.audio.renditions.insert("main".to_string(), audio);
	};
	for commit in [false, true] {
		let mut test = Test::new(Some(TIMEOUT));
		if commit {
			let mut guard = test.catalog.modify(None).unwrap();
			duplicate(&mut guard);
			assert!(guard.commit().is_err());
			let mut guard = test.catalog.modify(None).unwrap();
			guard.video.renditions.clear();
			guard.audio.renditions.clear();
			guard.commit().unwrap();
		} else {
			assert!(test.catalog.mutate(duplicate, None).is_err());
		}
		let mut video = test.video(vp8());
		assert!(test.published().is_none(), "commit: {commit}");
		write(&mut video, 0..41);
		let first = test.published().expect("measured");
		assert_eq!(first.video.renditions["video"].framerate, Some(25.0));
	}
}

/// A stalled source is bounded by the clock alone: nothing is written or polled when it fires. The
/// timeout counts from the first track, not the catalog's creation.
#[kio::test]
async fn a_stalled_source_waits_out_the_clock() {
	let mut test = Test::new(Some(Duration::from_secs(2)));
	kio::clock::sleep(Duration::from_secs(10)).await;
	let mut video = test.video(vp8());
	write(&mut video, 0..1);
	kio::clock::sleep(Duration::from_millis(1_900)).await;
	assert!(test.published().is_none());
	let start = kio::clock::now();
	let first = test.consumer.next().await.unwrap().unwrap().value;
	assert_eq!(kio::clock::now() - start, Duration::from_millis(100));
	assert_eq!(first.video.renditions["video"], vp8());
}

/// The same on a tokio runtime, whose timer driver runs the wake.
#[tokio::test(start_paused = true)]
async fn a_stalled_source_waits_out_a_tokio_clock() {
	let mut test = Test::new(Some(Duration::from_secs(2)));
	let _video = test.video(vp8());
	let first = kio::clock::timeout(Duration::from_secs(3), test.consumer.next()).await;
	assert_eq!(first.unwrap().unwrap().unwrap().value.video.renditions["video"], vp8());
}

/// A catalog dropped mid-wait leaves its timer with nothing to publish.
#[kio::test]
async fn a_dropped_catalog_cancels_the_wait() {
	let mut test = Test::new(Some(Duration::from_secs(1)));
	drop(test.video(vp8()));
	drop(test);
	kio::clock::sleep(Duration::from_secs(2)).await;
}
