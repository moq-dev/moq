#![cfg_attr(
	not(feature = "openh264"),
	expect(dead_code, unused_imports, reason = "only the `openh264` feature uses it")
)]

use moq_mux::catalog::Stream as _;
use moq_net::Timestamp;

use super::*;
use crate::Frame;
use crate::encode::{Codec, Config, Encoder};

/// Encode a handful of synthetic frames for `codec` and publish them through a real
/// [`Publisher`], returning the catalog rendition's track name and config.
///
/// Asserts the property the whole design rests on: the rendition published before anything is
/// encoded is the one the first keyframe resolves. A guessed codec string would be corrected
/// here; a probed one is confirmed, so the catalog is written once.
///
/// `kind` is explicit so the test picks a deterministic encoder rather than `Auto`, which on
/// Linux CI would try the NVENC backend and panic in cudarc on a GPU-less runner.
async fn roundtrip_rendition(codec: Codec, kind: encoder::Backend) -> hang::catalog::VideoConfig {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.codec = codec;
	config.backend = kind;

	let mut producer = Publisher::new(
		broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap(),
		catalog.reserve().with_interval(config.effective_join()),
		config.probe().await.unwrap(),
	)
	.unwrap();
	let advertised = rendition(&catalog).expect("the rendition publishes before any frame").1;

	let mut encoder = Encoder::new(&config).unwrap();
	assert_eq!(encoder.codec(), codec);

	let rgba = vec![0x80u8; 320 * 240 * 4];
	for i in 0..10u64 {
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(320, 240)).unwrap();
		let frame = Frame::new(Timestamp::from_micros(i * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			producer.publish(&encoded).unwrap();
		}
	}
	for encoded in encoder.flush_all().unwrap() {
		producer.publish(&encoded).unwrap();
	}

	let (_, resolved) = rendition(&catalog).expect("the importer should have registered a video rendition");
	// Jitter and delay aside, which are measured from the frames rather than declared by either.
	let (mut before, mut after) = (advertised, resolved.clone());
	(before.jitter, before.delay) = (None, None);
	(after.jitter, after.delay) = (None, None);
	assert_eq!(
		before, after,
		"the first keyframe should confirm the advertised rendition, not correct it"
	);
	resolved
}

/// The catalog's single video rendition, if it has one yet.
fn rendition(catalog: &moq_mux::catalog::Producer) -> Option<(String, hang::catalog::VideoConfig)> {
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next()?;
	Some((name.clone(), config.clone()))
}

async fn collect_groups(mut consumer: moq_net::track::Subscriber) -> Vec<usize> {
	let mut groups = Vec::new();
	while let Some(mut group) = consumer.recv_group().await.unwrap() {
		let mut frames = 0;
		while group.next_frame().await.unwrap().is_some() {
			frames += 1;
		}
		groups.push(frames);
	}
	groups
}

/// An on-demand capture resumes on the same wall clock after releasing its camera and encoder,
/// so the idle transition must publish a marker group between the two runs. This uses synthetic
/// frames and the software encoder to exercise the transition without capture hardware.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn idle_capture_publishes_a_discontinuity_before_resume() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	// The synthetic clock jumps ten seconds. Keep every fixture group readable until the
	// assertion instead of letting the default five-second publisher window evict the marker.
	let replay = std::time::Duration::from_secs(11);
	let track = broadcast
		.create_track(
			"video",
			catalog.track_info(hang::catalog::PRIORITY.video).with_max_age(replay),
		)
		.unwrap();
	let consumer = track.subscribe(
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(replay),
			},
		)]),
	);

	let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.backend = encoder::Backend::Software;
	let mut producer = Publisher::new(
		track,
		catalog.reserve().with_interval(config.effective_join()),
		config.probe().await.unwrap(),
	)
	.unwrap();
	let mut encoder = Encoder::new(&config).unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];

	for timestamp in [0, 10_000_000] {
		if timestamp > 0 {
			producer.discontinuity().unwrap();
		}
		encoder.cut().unwrap();
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(320, 240)).unwrap();
		let frame = Frame::new(Timestamp::from_micros(timestamp).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			producer.publish(&encoded).unwrap();
		}
	}
	let _finished = producer.finish(None).unwrap();

	assert_eq!(collect_groups(consumer).await, vec![1, 1, 1]);
}

#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn source_resize_publishes_a_new_track() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut initial = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	initial.backend = encoder::Backend::Software;
	let mut producer = Publisher::new(
		broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap(),
		catalog.reserve().with_interval(initial.effective_join()),
		initial.probe().await.unwrap(),
	)
	.unwrap();

	for (timestamp, config) in [
		(0, initial),
		(33_333, Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())),
	] {
		let mut config = config;
		config.backend = encoder::Backend::Software;
		let mut encoder = Encoder::new(&config).unwrap();
		encoder.cut().unwrap();
		let rgba = vec![0x80u8; usize::try_from(config.width * config.height * 4).unwrap()];
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(config.width, config.height)).unwrap();
		let frame = Frame::new(Timestamp::from_micros(timestamp).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			producer.publish(&encoded).unwrap();
		}
		producer.discontinuity().unwrap();
	}

	// 640x360 takes a higher level than the probed 320x240, so the stable rendition moves to a new track.
	let (name, rendition) = rendition(&catalog).expect("the resized rendition should be published");
	assert_eq!(name, "video", "the rendition ID stays stable");
	assert_eq!(rendition.track.as_deref(), Some("video/1"), "the resize is a new track");
	assert_eq!(rendition.coded_width, Some(640));
	assert_eq!(rendition.coded_height, Some(360));
}

/// Regression: a caller's container and preference have to survive the config -> hint conversion.
///
/// [`VideoHint::container`](moq_mux::catalog::VideoHint::container) is authoritative for both the
/// track writer and the published rendition, so a conversion that drops it silently downgrades
/// the caller's selection to Legacy while the catalog still claims whatever it defaulted to. A
/// dropped preference would turn a compatibility transcode into a peer of its source.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_selected_container_and_preference_survive_the_rendition_hint() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	// Software (openh264) so the test is deterministic and never touches a hardware backend.
	config.backend = encoder::Backend::Software;
	let mut selected = config.probe().await.unwrap();
	selected.container = hang::catalog::Container::Loc;
	selected.preference = -1;

	let track = broadcast.unique_track(".avc3", catalog.track_info(hang::catalog::PRIORITY.video));
	let _producer = Publisher::new(track, catalog.reserve(), selected).unwrap();

	let (_, published) = rendition(&catalog).expect("the rendition publishes before any frame");
	assert_eq!(published.container, hang::catalog::Container::Loc);
	assert_eq!(published.preference, -1);
}

/// Regression: the rendition has to reach the wire before anything is encoded.
///
/// A catalog reservation is held until the rendition resolves, and an unresolved one withholds
/// the whole catalog from the broadcast. An encoder that runs only while watched then closes a
/// cycle: the catalog waits on a keyframe, the keyframe waits on a subscriber, and the
/// subscriber waits on the catalog. Nothing errors on either side; the publisher simply serves
/// nothing, forever.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn the_rendition_reaches_the_wire_before_the_first_frame() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut config = Config::new(1920, 1080, crate::FrameRate::new(30, 1).unwrap());
	config.bitrate = Some(moq_net::bandwidth::Rate::from_mbps(6));
	// Software (openh264) so the test is deterministic and never touches a hardware backend.
	config.backend = encoder::Backend::Software;
	let _producer = Publisher::new(
		broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap(),
		catalog.reserve().with_interval(config.effective_join()),
		config.probe().await.unwrap(),
	)
	.unwrap();

	// Published, not merely staged: this reads the catalog track a subscriber would.
	let mut stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let snapshot = stream.next().await.unwrap().expect("a catalog before any frame").value;

	let (_, rendition) = snapshot
		.video
		.renditions
		.iter()
		.next()
		.expect("the track must be discoverable before it has encoded anything");

	// Read out of the encoder rather than guessed: the avc3 shape (parameter sets in band) and
	// the geometry it was opened at, which is what its first keyframe will carry.
	let hang::catalog::VideoCodec::H264(h264) = &rendition.codec else {
		panic!("expected H.264, got {}", rendition.codec)
	};
	assert!(h264.in_band, "an avc3 track carries its parameter sets in band");
	assert_eq!(rendition.coded_width, Some(1920));
	assert_eq!(rendition.coded_height, Some(1080));
	// Neither is in the bitstream, so both come from the config that was probed.
	assert_eq!(rendition.framerate, Some(30.0));
	assert_eq!(rendition.bitrate, Some(6_000_000));
}

/// A finished track keeps its clean end once its handle drops.
#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn a_dropped_finish_keeps_the_clean_end() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.backend = encoder::Backend::Software;
	let track = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut subscriber = track.subscribe(None);
	let mut producer = Publisher::new(
		track,
		catalog.reserve().with_interval(config.effective_join()),
		config.probe().await.unwrap(),
	)
	.unwrap();
	let mut encoder = Encoder::new(&config).unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];
	let surface = crate::Surface::rgba(&rgba, crate::Size::new(320, 240)).unwrap();
	let frame = Frame::new(Timestamp::from_micros(0).unwrap(), surface);
	for encoded in encoder.encode_all(&frame).unwrap() {
		producer.publish(&encoded).unwrap();
	}

	let finished = producer.finish(None).unwrap();
	assert!(subscriber.recv_group().await.unwrap().is_some());
	drop(finished);
	assert!(subscriber.recv_group().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn h264_roundtrip_publishes_avc3() {
	// Software (openh264) so the test is deterministic and never touches a
	// hardware backend.
	let config = roundtrip_rendition(Codec::H264, encoder::Backend::Software).await;
	assert_eq!(config.reorder, Some(0));
	assert_eq!(config.coded_width, Some(320));
	assert_eq!(config.coded_height, Some(240));
}

/// H.265 has no software encoder, so this only runs where a hardware one
/// exists (VideoToolbox on macOS, the only hardware backend on this target).
#[cfg(apple)]
#[tokio::test(start_paused = true)]
async fn h265_roundtrip_publishes_hev1() {
	let config = roundtrip_rendition(Codec::H265, encoder::Backend::Hardware).await;
	assert_eq!(config.coded_width, Some(320));
	assert_eq!(config.coded_height, Some(240));
}

/// AV1 access units publish as an av01 track: each keyframe's sequence header stays in band and
/// opens a group, and the first confirms the advertised rendition rather than replacing it.
#[tokio::test(start_paused = true)]
async fn av1_units_publish_av01_groups() {
	// libaom at 320x240, each frame OBU cut short: a temporal delimiter, a sequence header and a
	// key frame, then a delimiter and an inter frame.
	const KEY: &[u8] = &[
		0x12, 0x00, 0x0a, 0x20, 0x24, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x29, 0x78, 0x00, 0x00, 0x00, 0x0a,
		0x53, 0x00, 0x00, 0x03, 0x5f, 0x91, 0x5f, 0x90, 0xbc, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x20, 0x21, 0xa0, 0x04,
		0x32, 0x10, 0x10, 0x01, 0x00, 0x40, 0x01, 0x18, 0x41, 0x83, 0x8e, 0x39, 0x82, 0x4b, 0x82, 0x80, 0xb4, 0x5c,
	];
	const DELTA: &[u8] = &[0x12, 0x00, 0x32, 0x02, 0x30, 0x00];

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let name = format!("video{}", super::super::producer::suffix(Codec::Av1));
	let track = broadcast
		.create_track(name.as_str(), catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let rendition = moq_mux::codec::av1::config(KEY).unwrap();
	let mut producer = Publisher::new(track, catalog.reserve(), rendition).unwrap();
	let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();

	for group in 0..2 {
		for (index, unit) in [KEY, DELTA].into_iter().enumerate() {
			let timestamp = Timestamp::from_micros((group * 2 + index as u64) * 33_333).unwrap();
			let encoded = Encoded::new(timestamp, bytes::Bytes::from_static(unit), unit == KEY);
			producer.publish(&encoded).unwrap();
		}
		let mut group = subscriber.recv_group().await.unwrap().expect("a group per keyframe");
		let first = group.read_frame().await.unwrap().expect("the keyframe");
		let first = hang::container::Frame::decode(first.payload).unwrap();
		assert_eq!(first.payload, KEY, "the sequence header stays in band");
	}
	let _finished = producer.finish(None).unwrap();

	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.video.renditions.keys().collect::<Vec<_>>(), ["video.av01"]);
	let config = &snapshot.video.renditions["video.av01"];
	assert!(
		matches!(config.codec, hang::catalog::VideoCodec::AV1(_)),
		"{}",
		config.codec
	);
	assert_eq!((config.coded_width, config.coded_height), (Some(320), Some(240)));
}
