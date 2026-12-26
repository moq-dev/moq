//! Bitstream-shape tests that don't need a live WebRTC peer.
//!
//! The H.264 Annex-B -> AVCC conversion is provided by `moq_mux::codec::h264`,
//! but the WHIP path depends on the importer parsing the SPS for the catalog
//! and accepting Annex-B input via the bridge. These tests guard against
//! regressions in the contract the moq-webrtc bridge depends on.
//!
//! Inline (rather than under `tests/`) because they exercise the crate-private
//! `codec` module directly.

use bytes::Bytes;
use moq_mux::catalog::Stream as _;

use crate::codec::{self, Bridge, Frame, Track};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// An Opus packet.
const OPUS: &[u8] = &[0xfc, 0xff, 0xfe];

/// A broadcast and its catalog, for a bridge to publish to.
fn publish() -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, Default::default()).expect("catalog");
	(producer, catalog)
}

fn push(bridge: &mut impl Bridge, timestamp_us: u64, payload: &'static [u8]) {
	let payload = Bytes::from_static(payload);
	bridge.push(Frame { timestamp_us, payload }).expect("push");
}

/// The track `name` as an egress reads it.
async fn subscribe(producer: &moq_net::broadcast::Producer, name: &str) -> moq_net::track::Subscriber {
	let track = producer.consume().track(name).expect("track");
	track.subscribe(None).await.expect("subscribe")
}

/// An H.264 frame is cataloged by the SPS inside it, and an egress sends that Annex-B as is.
#[tokio::test(start_paused = true)]
async fn h264_is_cataloged_and_egressed_as_sent() {
	// A real SPS and PPS lifted from moq-mux's avc3 catalog test, as the SPS parser reads through
	// vui_parameters, and an IDR.
	const FRAME: &[u8] = &[
		0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07,
		0xd0, 0x00, 0x01, 0xd4, 0xc0, 0x80, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
	];
	let (producer, catalog) = publish();
	let mut bridge = codec::h264::Bridge::new(producer.clone(), catalog.clone()).expect("bridge");
	push(&mut bridge, 0, FRAME);

	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.video.renditions.len(), 1);
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	let hang::catalog::VideoCodec::H264(h264) = &config.codec else {
		panic!("expected H.264 video config, got {:?}", config.codec);
	};
	assert!(h264.in_band, "WHIP path uses Avc3 (inline SPS/PPS)");
	assert_eq!((h264.profile, h264.level), (0x42, 0x1f), "the SPS's own");

	let mut track = Track::video(subscribe(&producer, name).await, config).expect("h264 track");
	let frame = track.next().await.expect("ok").expect("frame");
	assert_eq!(frame.payload.as_ref(), FRAME);
}

/// An Opus packet is cataloged as negotiated, and an egress sends it as is.
#[tokio::test(start_paused = true)]
async fn opus_is_cataloged_and_egressed_as_sent() {
	let (producer, catalog) = publish();
	let mut bridge = codec::opus::Bridge::new(producer.clone(), catalog.clone(), 48_000, 2).expect("bridge");
	push(&mut bridge, 20_000, OPUS);

	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.audio.renditions.len(), 1);
	let (name, config) = snapshot.audio.renditions.iter().next().unwrap();
	assert_eq!((config.sample_rate, config.channel_count), (48_000, 2));
	assert!(matches!(config.codec, hang::catalog::AudioCodec::Opus));

	let mut track = Track::opus(subscribe(&producer, name).await, config).expect("opus track");
	let frame = track.next().await.expect("ok").expect("frame");
	assert_eq!(frame.timestamp_us, 20_000);
	assert_eq!(frame.payload.as_ref(), OPUS);
}

/// VP8 and VP9 are cataloged by their first keyframe, with its dimensions, and an interframe
/// after it extends the group.
#[tokio::test(start_paused = true)]
async fn vpx_is_cataloged_by_its_first_keyframe() {
	fn check(
		bridge: &mut impl Bridge,
		catalog: &moq_mux::catalog::Producer,
		keyframe: &'static [u8],
		delta: &'static [u8],
	) {
		assert!(catalog.snapshot().video.renditions.is_empty());
		push(bridge, 0, keyframe);
		push(bridge, 33_000, delta);
		let snapshot = catalog.snapshot();
		let sizes: Vec<_> = (snapshot.video.renditions.values())
			.map(|config| (config.coded_width, config.coded_height))
			.collect();
		assert_eq!(sizes, [(Some(320), Some(240))]);
	}

	let (producer, catalog) = publish();
	let mut vp8 = codec::vp8::Bridge::new(producer, catalog.clone()).expect("vp8 bridge");
	let keyframe = &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00];
	check(&mut vp8, &catalog, keyframe, &[0x11, 0x00, 0x00]);

	let (producer, catalog) = publish();
	let mut vp9 = codec::vp9::Bridge::new(producer, catalog.clone()).expect("vp9 bridge");
	// Profile 0: a keyframe header, then frame_marker=10, show_existing=0, frame_type=1.
	let keyframe = &[0x82, 0x49, 0x83, 0x42, 0x20, 0x13, 0xf0, 0x0e, 0xf0, 0x00];
	check(&mut vp9, &catalog, keyframe, &[0x84, 0x00, 0x00]);
}

/// A video bridge that never gets a frame holds back no other's catalog.
#[tokio::test(start_paused = true)]
async fn idle_video_bridges_do_not_gate_audio_catalog() {
	let (producer, catalog) = publish();
	let mut updates = catalog.consume().expect("catalog consumer");

	let _vp8 = codec::vp8::Bridge::new(producer.clone(), catalog.clone()).expect("vp8 bridge");
	let _vp9 = codec::vp9::Bridge::new(producer.clone(), catalog.clone()).expect("vp9 bridge");
	let mut opus = codec::opus::Bridge::new(producer, catalog, 48_000, 2).expect("opus bridge");
	push(&mut opus, 0, OPUS);

	let snapshot = kio::clock::timeout(std::time::Duration::from_millis(1), updates.next())
		.await
		.expect("idle video must not gate active audio")
		.expect("catalog update")
		.expect("catalog snapshot")
		.value;
	assert_eq!(snapshot.audio.renditions.len(), 1);
	assert!(snapshot.video.renditions.is_empty());
}

/// An Opus rendition in LOC is read as LOC, not as the legacy varint-timestamp format.
#[tokio::test(start_paused = true)]
async fn egress_opus_reads_the_rendition_container() {
	let producer = moq_net::broadcast::Info::new().produce();
	let mut writer = moq_mux::container::Producer::new(
		producer.create_track("audio", timed()).expect("track"),
		moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Audio),
	);
	let payload = Bytes::from_static(OPUS);
	writer
		.write(
			moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(20_000).unwrap(), payload.clone())
				.with_keyframe(true),
		)
		.expect("write");

	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	config.container = hang::catalog::Container::Loc;
	let track = subscribe(&producer, "audio").await;
	let mut track = Track::opus(track, &config).expect("opus track");

	let frame = track.next().await.expect("ok").expect("frame");
	assert_eq!(frame.timestamp_us, 20_000);
	assert_eq!(frame.payload.as_ref(), payload.as_ref());
}

/// An avc1 keyframe goes out as Annex-B with the parameter sets prepended, but counts only
/// the payload it was read with.
#[tokio::test(start_paused = true)]
async fn egress_h264_avc1_counts_the_payload_as_read() {
	let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
	let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
	let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
	let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
	avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
	avcc.extend_from_slice(sps);
	avcc.push(1);
	avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
	avcc.extend_from_slice(pps);
	let mut stored = (idr.len() as u32).to_be_bytes().to_vec();
	stored.extend_from_slice(idr);

	let producer = moq_net::broadcast::Info::new().produce();
	let mut writer = moq_mux::container::Producer::new(
		producer.create_track("video", timed()).expect("track"),
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);
	writer
		.write(
			moq_mux::container::Frame::new(moq_net::Timestamp::ZERO, Bytes::from(stored.clone())).with_keyframe(true),
		)
		.expect("write");

	let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: false,
		profile: sps[1],
		constraints: sps[2],
		level: sps[3],
	});
	config.description = Some(Bytes::from(avcc));
	config.container = hang::catalog::Container::Legacy;
	let track = subscribe(&producer, "video").await;
	let mut track = Track::video(track, &config).expect("h264 track");

	let frame = track.next().await.expect("ok").expect("frame");
	assert!(
		frame.payload.windows(sps.len()).any(|w| w == sps),
		"SPS prepended to the keyframe"
	);
	assert_eq!(frame.charge.1, stored.len() as u64);
}
