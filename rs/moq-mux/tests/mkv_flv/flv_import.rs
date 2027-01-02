//! Tests for the FLV demuxer.

use crate::support::flv_import::*;
use crate::support::*;
use ::hang::catalog::{AudioCodec, VideoCodec};
use moq_mux::container::flv::Import;
use std::time::Duration;

pub(super) const AV1C: [u8; 20] = [
	0x81, 0x08, 0x0d, 0x00, 0x0a, 0x0e, 0x00, 0x00, 0x00, 0x42, 0xab, 0xbf, 0xc3, 0x70, 0x08, 0x74, 0x40, 0x40, 0x40,
	0x49,
];

const AC3_FRAME: [u8; 7] = [0x0B, 0x77, 0x00, 0x00, 0x1C, 0x40, 0xE1];

const EAC3_FRAME: [u8; 6] = [0x0B, 0x77, 0x00, 0xFF, 0x3F, 0x80];

#[tokio::test(start_paused = true)]
async fn import_populates_catalog() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(synth_flv().as_slice());
	importer.decode(&buf).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	assert_eq!(snap.audio.renditions.len(), 1);

	let v = snap.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::H264(_)));
	assert_eq!(v.description.as_ref().map(|b| b.as_ref()), Some(avcc().as_slice()));

	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::AAC(_)));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.channel_count, 2);
	assert_eq!(a.description.as_ref().map(|b| b.as_ref()), Some(&ASC[..]));
}

#[tokio::test(start_paused = true)]
async fn import_emits_frames() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(synth_flv().as_slice());
	importer.decode(&buf).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let video_name = snap.video.renditions.keys().next().unwrap().clone();

	// Decode the video track back through the Legacy container.
	let track = consumer
		.track(&video_name)
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();
	let mut decoder = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = decoder.read_frame().await.unwrap().expect("a video frame");
	assert!(frame.keyframe);
	// The payload is the length-prefixed NALU, carried through verbatim.
	assert_eq!(frame.payload.as_ref(), &[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);
}

#[tokio::test(start_paused = true)]
async fn public_container_preserves_loc_for_flv() {
	let data = synth_flv();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let reserved = catalog.reserve();
	let mut import =
		moq_mux::container::flv::Import::new(broadcast, reserved).with_container(::hang::catalog::Container::Loc);
	import.decode(&data).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	assert_eq!(config.container, ::hang::catalog::Container::Loc);

	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut media =
		moq_mux::container::Consumer::new(track, moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Data));
	let frame = kio::clock::timeout(std::time::Duration::from_secs(1), media.read_frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(frame.payload.as_ref(), &[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);
}

/// Bytes split across two `decode` calls still reassemble into whole tags.
#[tokio::test(start_paused = true)]
async fn import_handles_split_input() {
	let flv = synth_flv();
	let (head, tail) = flv.split_at(flv.len() / 2);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(head)).unwrap();
	importer.decode(&bytes::BytesMut::from(tail)).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	assert_eq!(snap.audio.renditions.len(), 1);
}

/// A real VP9 key frame (profile 0, 320x240), borrowed from the VP9 parser's
/// own test vector. Bytes after the frame size are irrelevant to the header.
const VP9_KEYFRAME_320X240: &[u8] = &[0x82, 0x49, 0x83, 0x42, 0x20, 0x13, 0xf0, 0x0e, 0xf0, 0x00];

/// Enhanced-RTMP (FourCC) VP9 video configures from the key frame and emits it.
#[tokio::test(start_paused = true)]
async fn import_enhanced_vp9() {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x01); // video only
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Ex-video CodedFrames keyframe: high bit set, frame type 1, packet type 1.
	let first = crate::support::flv::VIDEO_EX_HEADER
		| (crate::support::flv::FRAME_TYPE_KEY << 4)
		| crate::support::flv::VIDEO_PACKET_CODED_FRAMES;
	let mut body = vec![first];
	body.extend_from_slice(b"vp09");
	body.extend_from_slice(VP9_KEYFRAME_320X240);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &body);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	let v = snap.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::VP9(_)));
	assert_eq!(v.coded_width, Some(320));
	assert_eq!(v.coded_height, Some(240));
}

/// Enhanced-RTMP (FourCC) Opus audio configures from the `OpusHead` sequence
/// header and carries the frames through.
#[tokio::test(start_paused = true)]
async fn import_enhanced_opus() {
	// A 44.1 kHz input rate is informational; the catalog still reports the decoder's 48 kHz.
	let head = moq_mux::codec::opus::Config::new(44_100, 2).encode().unwrap();

	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x04); // audio only
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Ex-audio SequenceStart: SoundFormat 9, packet type 0.
	let mut seq = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_SEQUENCE_START];
	seq.extend_from_slice(b"Opus");
	seq.extend_from_slice(&head);
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &seq);

	// Ex-audio CodedFrames: SoundFormat 9, packet type 1.
	let mut frame = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_CODED_FRAMES];
	frame.extend_from_slice(b"Opus");
	frame.extend_from_slice(&[0xfc, 0xff, 0xfe]);
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 20, &frame);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.audio.renditions.len(), 1);
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Opus));
	assert_eq!(a.sample_rate, 48000);
	assert_eq!(a.channel_count, 2);
	assert_eq!(a.description.as_ref().map(|b| b.as_ref()), Some(head.as_ref()));
}

/// Legacy SoundFormat 2 MP3 configures from the first frame's in-band header and
/// carries the frame through verbatim.
#[tokio::test(start_paused = true)]
async fn import_legacy_mp3() {
	// MPEG-1 Layer III, 128 kbps, 44.1 kHz, joint stereo, padded to a plausible frame.
	let mut mp3 = vec![0xFF, 0xFB, 0x90, 0x44];
	mp3.resize(417, 0xAA);

	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x04); // audio only
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Legacy audio tag: SoundFormat 2 (MP3) header byte, then the raw frame.
	let mut tag = vec![crate::support::flv::MP3_AUDIO_TAG_HEADER];
	tag.extend_from_slice(&mp3);
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &tag);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.audio.renditions.len(), 1);
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Mp3));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.channel_count, 2);
	assert!(a.description.is_none(), "MP3 config is in band");
}

/// A legacy MP3 frame header that changes the channel count is a new decoder identity, so the
/// frames after it publish on a new track rather than rewriting the first.
#[tokio::test(start_paused = true)]
async fn legacy_mp3_channel_change_starts_a_new_track() {
	// MPEG-1 Layer III, 128 kbps, 44.1 kHz: joint stereo, then mono.
	let frame = |mode: u8| {
		let mut mp3 = vec![0xFF, 0xFB, 0x90, mode];
		mp3.resize(417, 0xAA);
		let mut tag = vec![crate::support::flv::MP3_AUDIO_TAG_HEADER];
		tag.extend_from_slice(&mp3);
		tag
	};
	let header = || {
		let mut out = Vec::new();
		out.extend_from_slice(b"FLV");
		out.push(1);
		out.push(0x04); // audio only
		out.extend_from_slice(&9u32.to_be_bytes());
		out.extend_from_slice(&0u32.to_be_bytes());
		out
	};

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	let mut out = header();
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &frame(0x44));
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 26, &frame(0x44));
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let first = catalog.snapshot().audio.renditions.keys().next().unwrap().clone();

	let mut out = Vec::new();
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 52, &frame(0xC4));
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let snap = catalog.snapshot();
	let (_, live) = crate::support::media::live_names(&snap);
	assert_eq!(live.len(), 1, "the stereo track is retired");
	assert_ne!(live[0], first, "the mono frames publish under a new name");
	assert_eq!(snap.audio.renditions[&live[0]].channel_count, 1);
	let _finished = importer.finish().unwrap();
}

/// A minimal avcC like [`avcc`], but with a caller-chosen level byte so two video
/// renditions carry distinct codec configs.
fn avcc_level(level: u8) -> Vec<u8> {
	let sps = [0x67u8, 0x42, 0xc0, level];
	let mut out = vec![0x01, 0x42, 0xc0, level, 0xff, 0xe1, 0x00, sps.len() as u8];
	out.extend_from_slice(&sps);
	out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
	out
}

/// Build one enhanced-RTMP multitrack video tag body: the ex-header + framing
/// byte, the shared FourCC (unless per-track), then each track's optional FourCC,
/// one-byte id, UI24 size (omitted for `OneTrack`), and payload.
fn multitrack_video_body(
	frame_type: u8,
	multitrack_type: u8,
	packet_type: u8,
	shared_fourcc: Option<&[u8; 4]>,
	tracks: &[(u8, [u8; 4], Vec<u8>)],
) -> Vec<u8> {
	let mut body =
		vec![crate::support::flv::VIDEO_EX_HEADER | (frame_type << 4) | crate::support::flv::VIDEO_PACKET_MULTITRACK];
	body.push((multitrack_type << 4) | packet_type);
	if let Some(fourcc) = shared_fourcc {
		body.extend_from_slice(fourcc);
	}
	for (track_id, fourcc, payload) in tracks {
		if shared_fourcc.is_none() {
			body.extend_from_slice(fourcc);
		}
		body.push(*track_id);
		if multitrack_type != crate::support::flv::MULTITRACK_ONE_TRACK {
			body.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]); // UI24 size
		}
		body.extend_from_slice(payload);
	}
	body
}

/// A `ManyTracks` multitrack tag (several length-prefixed tracks sharing one
/// codec in a single tag) demuxes into one rendition per track id.
#[tokio::test(start_paused = true)]
async fn import_multitrack_video_many_tracks() {
	let (avcc0, avcc1) = (avcc_level(0x1f), avcc_level(0x1e));

	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x01); // video only
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Two-track SequenceStart sharing the avc1 codec.
	let seq = multitrack_video_body(
		crate::support::flv::FRAME_TYPE_KEY,
		crate::support::flv::MULTITRACK_MANY_TRACKS,
		crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
		Some(b"avc1"),
		&[(0, *b"avc1", avcc0.clone()), (1, *b"avc1", avcc1.clone())],
	);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

	// Two-track CodedFrames: avc1 prefixes a 3-byte composition time (zero here).
	let nalu0 = vec![0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let nalu1 = vec![0, 0, 0, 0, 0, 5, 0x65, 0x11, 0x22, 0x33, 0x44];
	let frames = multitrack_video_body(
		crate::support::flv::FRAME_TYPE_KEY,
		crate::support::flv::MULTITRACK_MANY_TRACKS,
		crate::support::flv::VIDEO_PACKET_CODED_FRAMES,
		Some(b"avc1"),
		&[(0, *b"avc1", nalu0), (1, *b"avc1", nalu1)],
	);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &frames);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	assert_eq!(snap.video.renditions.len(), 2, "one rendition per multitrack track id");
	let mut descriptions: Vec<Vec<u8>> = snap
		.video
		.renditions
		.values()
		.filter_map(|c| c.description.as_ref().map(|b| b.to_vec()))
		.collect();
	descriptions.sort();
	let mut want = vec![avcc0, avcc1];
	want.sort();
	assert_eq!(descriptions, want, "each track keeps its own avcC");
}

/// Feed enhanced video tag bodies to a fresh importer, returning the outcome of the first
/// failure and how many video renditions were published.
fn import_video_bodies(bodies: &[Vec<u8>]) -> (moq_mux::Result<()>, usize) {
	let mut out = flv_header(0x01);
	for body in bodies {
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, body);
	}
	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	let result = importer.decode(&bytes::BytesMut::from(out.as_slice()));
	let renditions = catalog.snapshot().video.renditions.len();
	(result, renditions)
}

/// The literal bytes OBS sends for a second video track: `VideoPacketType` 6 is multitrack, and
/// 5 is `MPEG2TSSequenceStart`, though 5 is multitrack for audio.
#[tokio::test(start_paused = true)]
async fn import_multitrack_video_is_packet_type_6() {
	let session = |first: u8| {
		[
			[&[first, 0x00][..], b"avc1", &[1], &avcc()].concat(),
			[
				&[first, 0x01][..],
				b"avc1",
				&[1, 0, 0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00],
			]
			.concat(),
		]
	};
	let (result, renditions) = import_video_bodies(&session(0x96));
	result.unwrap();
	assert_eq!(renditions, 1);

	// Read as a single track, whose FourCC the framing byte then displaces.
	let (result, renditions) = import_video_bodies(&session(0x95));
	assert!(
		matches!(result, Err(moq_mux::Error::UnknownFormat(_))),
		"type 5 parsed as multitrack: {result:?}"
	);
	assert_eq!(renditions, 0);

	// A real MPEG-2 TS sequence start is well formed but unsupported, so it is skipped.
	let ts = [&[0x95][..], b"hvc1", &[0x00, 0x01, 0x02]].concat();
	let (result, renditions) = import_video_bodies(&[ts]);
	result.unwrap();
	assert_eq!(renditions, 0);
}

/// A `ManyTracksManyCodecs` tag carries a FourCC per track; both are demuxed.
#[tokio::test(start_paused = true)]
async fn import_multitrack_video_many_codecs() {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x01);
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Two tracks, each carrying its own FourCC (both avc1 here for a simple config).
	let seq = multitrack_video_body(
		crate::support::flv::FRAME_TYPE_KEY,
		crate::support::flv::MULTITRACK_MANY_TRACKS_MANY_CODECS,
		crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
		None,
		&[(0, *b"avc1", avcc_level(0x1f)), (1, *b"avc1", avcc_level(0x1e))],
	);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

	// A record publishes at its track's first keyframe.
	let idr = vec![0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let frames = multitrack_video_body(
		crate::support::flv::FRAME_TYPE_KEY,
		crate::support::flv::MULTITRACK_MANY_TRACKS_MANY_CODECS,
		crate::support::flv::VIDEO_PACKET_CODED_FRAMES,
		None,
		&[(0, *b"avc1", idr.clone()), (1, *b"avc1", idr)],
	);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &frames);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	assert_eq!(catalog.snapshot().video.renditions.len(), 2);
}

/// A publisher that keeps changing its audio and video config replaces each track under a fresh
/// name. A replaced track flushes its last frame and ends, and the importer retires it, so the HLS
/// records it holds stay those of the live renditions. Finishing the importer ends those, and dropping
/// it retires them.
#[tokio::test(start_paused = true)]
async fn config_churn_keeps_flat_state() {
	const NALU: [u8; 9] = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	// AAC-LC stereo at 44.1 kHz, then at 48 kHz.
	let ascs = [ASC, [0x11, 0x90]];
	let avccs = [avcc_level(0x1f), avcc_level(0x1e)];
	// One config change on both tracks, each followed by a frame.
	let round = |round: u32| {
		let mut out = Vec::new();
		let config = round as usize % 2;
		let timestamp = round * 40;
		let video = (crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC;

		let mut vseq = vec![video, crate::support::flv::AVC_SEQUENCE_HEADER, 0, 0, 0];
		vseq.extend_from_slice(&avccs[config]);
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, timestamp, &vseq);
		let mut aseq = vec![
			crate::support::flv::AAC_AUDIO_TAG_HEADER,
			crate::support::flv::AAC_SEQUENCE_HEADER,
		];
		aseq.extend_from_slice(&ascs[config]);
		write_tag(&mut out, crate::support::flv::TAG_AUDIO, timestamp, &aseq);

		let mut vframe = vec![video, crate::support::flv::AVC_NALU, 0, 0, 0];
		vframe.extend_from_slice(&NALU);
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, timestamp, &vframe);
		let aframe = [
			crate::support::flv::AAC_AUDIO_TAG_HEADER,
			crate::support::flv::AAC_RAW,
			0x21,
			0x00,
		];
		write_tag(&mut out, crate::support::flv::TAG_AUDIO, timestamp, &aframe);
		out
	};

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	let mut first = flv_header(0x05);
	first.extend_from_slice(&round(0));
	importer.decode(&first).unwrap();
	let replaced = catalog.snapshot().video.renditions.into_keys().next().unwrap();
	let replaced = consumer
		.track(&replaced)
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();

	for n in 1..100 {
		importer.decode(&round(n)).unwrap();
	}
	let snap = catalog.snapshot();
	let (video, audio) = crate::support::media::live_names(&snap);
	assert_eq!((video.len(), audio.len()), (1, 1));
	let listed = snap.video.renditions.len() + snap.audio.renditions.len();
	assert!(listed <= 2 + 64, "{listed} renditions listed");

	let live = consumer
		.track(&video[0])
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();
	drop(importer.finish().unwrap());

	for (track, label) in [(replaced, "replaced"), (live, "finished")] {
		let mut track = moq_mux::container::Consumer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		);
		let frame = track.read_frame().await.unwrap();
		assert_eq!(frame.expect(label).payload.as_ref(), &NALU, "{label}");
		assert!(track.read_frame().await.unwrap().is_none(), "the {label} track ends");
	}
}

#[tokio::test(start_paused = true)]
async fn import_enhanced_av1() {
	let mut out = flv_header(0x01);

	let mut seq = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
	];
	seq.extend_from_slice(b"av01");
	seq.extend_from_slice(&AV1C);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

	let payload = [0x12, 0x00, 0x34, 0x56];
	let mut frame = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_CODED_FRAMES_X,
	];
	frame.extend_from_slice(b"av01");
	frame.extend_from_slice(&payload);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 33, &frame);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let (name, v) = snap.video.renditions.iter().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::AV1(_)));
	assert_eq!(v.description.as_ref().map(|b| b.as_ref()), Some(&AV1C[..]));
	assert_eq!(v.coded_width, Some(1920));
	assert_eq!(v.coded_height, Some(1080));

	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();
	let mut decoder = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = decoder.read_frame().await.unwrap().expect("an AV1 frame");
	assert!(frame.keyframe);
	assert_eq!(frame.payload.as_ref(), payload);
}

#[tokio::test(start_paused = true)]
async fn import_enhanced_av1_without_sequence_header_has_no_dimensions() {
	for config_obus in [vec![], vec![0x80], vec![0x0a, 0xff, 0xff]] {
		let mut av1c = vec![0x81, 0x08, 0x0d, 0x00];
		av1c.extend_from_slice(&config_obus);
		let mut out = flv_header(0x01);
		let mut seq = vec![
			crate::support::flv::VIDEO_EX_HEADER
				| (crate::support::flv::FRAME_TYPE_KEY << 4)
				| crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
		];
		seq.extend_from_slice(b"av01");
		seq.extend_from_slice(&av1c);
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

		let mut producer = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
		let mut importer = Import::new(producer, catalog.reserve());
		importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
		let _finished = importer.finish().unwrap();

		let snap = catalog.snapshot();
		let v = snap.video.renditions.values().next().unwrap();
		assert!(matches!(v.codec, VideoCodec::AV1(_)));
		assert_eq!(v.coded_width, None);
		assert_eq!(v.coded_height, None);
	}
}

/// GStreamer 1.28 `fdkaacenc` output at 48 kHz stereo, remuxed to FLV by ffmpeg 9.0.1, whose
/// AudioSpecificConfig signals SBR (and PS for v2) over a 24 kHz LC core. The catalog names the
/// output, as ffprobe does, not the core.
#[tokio::test(start_paused = true)]
async fn import_explicit_sbr_names_its_output() {
	let fixtures: [(&[u8], u8); 2] = [
		(include_bytes!("../../src/container/ts/test_data/he_aac.flv"), 5),
		(include_bytes!("../../src/container/ts/test_data/he_aac_v2.flv"), 29),
	];
	for (data, profile) in fixtures {
		let mut producer = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
		let mut importer = Import::new(producer, catalog.reserve());
		importer.decode(&bytes::BytesMut::from(data)).unwrap();
		let _finished = importer.finish().unwrap();

		let snap = catalog.snapshot();
		let a = snap.audio.renditions.values().next().expect("an AAC track");
		assert!(matches!(&a.codec, AudioCodec::AAC(aac) if aac.profile == profile));
		assert_eq!(a.sample_rate, 48_000);
		assert_eq!(a.channel_count, 2);
	}
}

#[tokio::test(start_paused = true)]
async fn import_enhanced_ac3() {
	let mut out = flv_header(0x04);
	let mut frame = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_CODED_FRAMES];
	frame.extend_from_slice(b"ac-3");
	frame.extend_from_slice(&AC3_FRAME);
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &frame);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Ac3));
	assert_eq!(a.sample_rate, 48_000);
	assert_eq!(a.channel_count, 6);
	assert!(a.description.is_none());
}

#[tokio::test(start_paused = true)]
async fn import_enhanced_eac3() {
	let mut out = flv_header(0x04);
	let mut frame = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_CODED_FRAMES];
	frame.extend_from_slice(b"ec-3");
	frame.extend_from_slice(&EAC3_FRAME);
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &frame);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Ec3));
	assert_eq!(a.sample_rate, 48_000);
	assert_eq!(a.channel_count, 6);
	assert!(a.description.is_none());
}

#[tokio::test(start_paused = true)]
async fn import_reports_negative_pts_and_can_resume() {
	let mut out = flv_header(0x01);

	let mut seq = vec![
		(crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC,
		crate::support::flv::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	seq.extend_from_slice(&avcc());
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

	let mut negative = vec![
		(crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC,
		crate::support::flv::AVC_NALU,
		0xff,
		0xff,
		0xff,
	];
	negative.extend_from_slice(&[0, 0, 0, 1, 0x65]);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &negative);

	let mut good = vec![
		(crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC,
		crate::support::flv::AVC_NALU,
		0,
		0,
		0,
	];
	good.extend_from_slice(&[0, 0, 0, 1, 0x65]);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 10, &good);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	let err = importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap_err();
	assert!(matches!(
		err,
		moq_mux::Error::Flv(moq_mux::container::flv::Error::NegativePts {
			dts_ms: 0,
			composition_time_ms: -1
		})
	));
	importer.decode(&[]).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let name = snap.video.renditions.keys().next().unwrap();
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();
	let mut decoder = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = decoder.read_frame().await.unwrap().expect("the good frame");
	assert_eq!(frame.timestamp.as_millis().unwrap(), 10);
}

#[tokio::test(start_paused = true)]
async fn import_enhanced_hvc1_applies_composition_time() {
	let mut out = flv_header(0x01);

	// Use avc1 to bootstrap a video track with a tiny config record; the coded
	// frame below uses hvc1, which is the branch this regression covers.
	let mut seq = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
	];
	seq.extend_from_slice(b"avc1");
	seq.extend_from_slice(&avcc());
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);

	let mut coded = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_CODED_FRAMES,
	];
	coded.extend_from_slice(b"hvc1");
	coded.extend_from_slice(&[0, 0, 7]);
	coded.extend_from_slice(&[0, 0, 0, 1, 0x65]);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 10, &coded);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(out.as_slice())).unwrap();
	let _finished = importer.finish().unwrap();

	let snap = catalog.snapshot();
	let name = snap.video.renditions.keys().next().unwrap();
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(crate::support::media::live(Duration::from_secs(1)))
		.await
		.unwrap();
	let mut decoder = moq_mux::container::Consumer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let frame = decoder.read_frame().await.unwrap().expect("a video frame");
	assert_eq!(frame.timestamp.as_millis().unwrap(), 17);
}

#[tokio::test(start_paused = true)]
async fn import_rejects_non_flv() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(&b"NOTFLV\x00\x00\x00"[..]);
	assert!(importer.decode(&buf).is_err());
}

/// A feed an hour into its own timeline publishes its tag timestamps verbatim, and the catalog
/// clock maps its first frame to the arrival time.
#[tokio::test(start_paused = true)]
async fn import_publishes_tag_timestamps_on_an_arrival_clock() {
	let start_ms = 3_600_000;
	let import = import(&[session(true, start_ms, 50)]).await;
	assert!(import.refused.is_none());

	// The first video frame presents 40ms after its decode time.
	let first = import.published[&import.video][0];
	assert_eq!(first, (start_ms as u128 + 40) * 1000, "the source's own timestamp");

	let tick = Duration::from_micros(1);
	let wall = import
		.clock
		.wall_clock(moq_net::Timestamp::from_micros(first as u64).unwrap())
		.unwrap();
	assert!(
		*import.arrival.start() - tick <= wall && wall <= *import.arrival.end() + tick,
		"the first frame is live on arrival"
	);
}

/// An encoder restarting its timestamps is a new epoch: the import refuses the rewind rather than
/// re-anchoring it forward, keeping everything published before it.
#[tokio::test(start_paused = true)]
async fn import_refuses_a_restart() {
	let import = import(&[session(true, 5_000, 50), session(false, 0, 50)]).await;
	let err = import.refused.expect("the restart is refused");
	assert!(matches!(err, moq_mux::Error::TimestampRewind(_)), "{err:?}");
	assert_eq!(
		import.published[&import.video].len(),
		50,
		"the first session stays published"
	);
}

#[test]
fn unsupported_codecs_fail_at_the_public_importer_boundary() {
	let _clock = crate::support::mock();
	let mut cases = vec![
		(crate::support::flv::TAG_VIDEO, vec![0x12, 0]),
		(crate::support::flv::TAG_AUDIO, vec![0xb0, 0]),
	];
	for (tag, multitrack, packets) in [
		(crate::support::flv::TAG_VIDEO, 0x96, &[0, 1, 2, 3, 4][..]),
		(crate::support::flv::TAG_AUDIO, 0x95, &[0, 1, 2, 4][..]),
	] {
		for packet in packets {
			cases.push((tag, vec![0x90 | packet, b'n', b'o', b'p', b'e']));
			// OneTrack enhanced framing carries the same codec after its framing byte.
			cases.push((tag, vec![multitrack, *packet, b'n', b'o', b'p', b'e', 0]));
		}
	}

	for (tag, payload) in cases {
		let mut data = synth_flv();
		write_tag(&mut data, tag, 0, &payload);
		for initial in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let init = moq_mux::import::ContainerInit::new(
				moq_mux::import::ContainerFormat::Flv,
				if initial {
					bytes::Bytes::copy_from_slice(&data)
				} else {
					bytes::Bytes::new()
				},
			);
			let result = (|| -> moq_mux::Result<()> {
				let mut import: moq_mux::import::Demuxer =
					moq_mux::import::Demuxer::new(broadcast, catalog.reserve(), &init)?;
				if !initial {
					for chunk in data.chunks(7) {
						import.decode(chunk)?;
					}
				}
				import.finish().map(drop)
			})();
			assert!(
				matches!(result, Err(moq_mux::Error::UnknownFormat(_))),
				"tag {tag}, initial {initial}: {result:?}"
			);
		}
	}
}

/// A newer sequence header replaces an AVC record still waiting for its keyframe, so the stale
/// record never claims the new codec's keyframe.
#[tokio::test(start_paused = true)]
async fn a_newer_sequence_header_supersedes_a_held_record() {
	let (mut out, _) = avc_session(&[]);
	let mut seq = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_SEQUENCE_START,
	];
	seq.extend_from_slice(b"av01");
	seq.extend_from_slice(&AV1C);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &seq);
	let mut frame = vec![
		crate::support::flv::VIDEO_EX_HEADER
			| (crate::support::flv::FRAME_TYPE_KEY << 4)
			| crate::support::flv::VIDEO_PACKET_CODED_FRAMES_X,
	];
	frame.extend_from_slice(b"av01");
	frame.extend_from_slice(&[0x12, 0x00, 0x34, 0x56]);
	write_tag(&mut out, crate::support::flv::TAG_VIDEO, 0, &frame);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&out).unwrap();
	let _finished = importer.finish().unwrap();

	let codecs: Vec<_> = catalog
		.snapshot()
		.video
		.renditions
		.into_values()
		.map(|v| v.codec)
		.collect();
	assert!(matches!(codecs[..], [VideoCodec::AV1(_)]), "{codecs:?}");
}

/// A changed sequence header on a live track skips the deltas before its keyframe, which can't
/// decode against the old record and whose timestamps the old track never checks.
#[tokio::test(start_paused = true)]
async fn a_changed_sequence_header_waits_for_its_keyframe() {
	let video = |frame_type: u8, nalus: &[u8], ms: u32, cts: i32| {
		let cts = cts.to_be_bytes();
		let mut body = vec![
			(frame_type << 4) | crate::support::flv::VIDEO_CODEC_AVC,
			crate::support::flv::AVC_NALU,
			cts[1],
			cts[2],
			cts[3],
		];
		body.extend_from_slice(nalus);
		let mut out = Vec::new();
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, ms, &body);
		out
	};
	let idr = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let delta = [0, 0, 0, 5, 0x41, 0x9a, 0x02, 0x03, 0x04];
	let (headers, keyframe) = avc_session(&idr);
	let mut changed = vec![
		(crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC,
		crate::support::flv::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	changed.extend_from_slice(&avcc_level(0x28));
	let mut header = Vec::new();
	write_tag(&mut header, crate::support::flv::TAG_VIDEO, 133, &changed);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	let replay = || crate::support::media::live(Duration::from_secs(3600));
	importer.decode(&headers).unwrap();
	importer.decode(&keyframe).unwrap();
	importer.decode(&video(2, &delta, 33, 0)).unwrap();
	importer
		.decode(&video(crate::support::flv::FRAME_TYPE_KEY, &idr, 80, 0))
		.unwrap();
	importer
		.decode(&video(crate::support::flv::FRAME_TYPE_KEY, &idr, 100, 0))
		.unwrap();
	let old = catalog.snapshot().video.renditions.keys().next().unwrap().clone();
	let mut old = consumer.track(&old).unwrap().subscribe(replay()).await.unwrap();

	importer.decode(&header).unwrap();
	// Presented before the old track's 80 ms group, the floor a delta is checked against, which
	// would refuse it as a rewind.
	importer.decode(&video(2, &delta, 133, -60)).unwrap();
	importer
		.decode(&video(crate::support::flv::FRAME_TYPE_KEY, &idr, 200, 0))
		.unwrap();
	let _finished = importer.finish().unwrap();

	let mut deltas = 0;
	while let Some(mut group) = old.recv_group().await.unwrap() {
		while let Some(frame) = group.read_frame().await.unwrap() {
			deltas += usize::from(frame.payload.ends_with(&delta));
		}
	}
	assert_eq!(deltas, 1, "the delta after the new header never reaches the old track");

	let snapshot = catalog.snapshot();
	let name = snapshot.video.renditions.keys().next().unwrap();
	let track_name = snapshot.video.renditions[name].track.as_deref().unwrap_or(name);
	let mut track = consumer.track(track_name).unwrap().subscribe(replay()).await.unwrap();
	let mut starts = Vec::new();
	while let Some(group) = track.recv_group().await.unwrap() {
		starts.push(group.start);
	}
	assert_eq!(starts, [200_000]);
}

/// An audio-only FLV of raw AAC frames at `timestamps` (ms).
fn aac_tags(timestamps: &[u32]) -> Vec<u8> {
	aac_tags_with(&ASC, timestamps)
}

/// Import an audio-only FLV and return its published frame timestamps (µs).
async fn audio_published(data: &[u8]) -> Vec<u128> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	importer.decode(data).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let mut published = crate::support::media::published(&consumer, &snapshot).await;
	let name = snapshot.audio.renditions.keys().next().unwrap().clone();
	published.remove(&name).unwrap()
}

/// An audio-only FLV of 20 ms Opus packets at `timestamps` (ms).
fn opus_tags(timestamps: &[u32]) -> Vec<u8> {
	let mut out = flv_header(0x04);
	let mut seq = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_SEQUENCE_START];
	seq.extend_from_slice(b"Opus");
	seq.extend_from_slice(&moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap());
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, 0, &seq);
	for &timestamp in timestamps {
		out.extend_from_slice(&opus_tag(timestamp));
	}
	out
}

/// One tag of a 20 ms Opus packet at `timestamp` (ms).
fn opus_tag(timestamp: u32) -> Vec<u8> {
	let mut frame = vec![(crate::support::flv::AUDIO_FORMAT_EX << 4) | crate::support::flv::AUDIO_PACKET_CODED_FRAMES];
	frame.extend_from_slice(b"Opus");
	// CELT fullband, one 20 ms frame.
	frame.extend_from_slice(&[0xf8, 0xff, 0xfe]);
	let mut out = Vec::new();
	write_tag(&mut out, crate::support::flv::TAG_AUDIO, timestamp, &frame);
	out
}

/// Dropped packets leave a gap the group's end doesn't extrapolate, so the packet after it keeps
/// its own timestamp rather than moving past an end estimated from the gap.
#[tokio::test(start_paused = true)]
async fn an_audio_gap_keeps_the_next_timestamp() {
	for timestamps in [[0, 20, 80, 100, 120, 140], [0, 80, 100, 120, 140, 160]] {
		let published = audio_published(&opus_tags(&timestamps)).await;
		let expected: Vec<u128> = timestamps.iter().map(|&ms| u128::from(ms) * 1000).collect();
		assert_eq!(published, expected);
	}
}

/// A tag repeating the previous timestamp adds no time, so it is dropped rather than holding a
/// group open while the clock stalls.
#[tokio::test(start_paused = true)]
async fn a_repeated_audio_timestamp_is_dropped() {
	let published = audio_published(&aac_tags(&[0, 20, 20, 20, 40])).await;
	assert_eq!(published, [0, 20_000, 40_000]);
}

/// AudioSpecificConfig for HE-AAC with explicit SBR: a 24 kHz core played at 48 kHz, stereo, so
/// 2048 samples, 42.667 ms, a packet.
const ASC_HE: [u8; 4] = [0x2b, 0x11, 0x88, 0x00];

/// [`ASC_HE`] with its frameLengthFlag set: 1920 samples, 40 ms, a packet.
const ASC_HE_960: [u8; 4] = [0x2b, 0x11, 0x8a, 0x00];

/// AudioSpecificConfig for AAC Main, 48 kHz, stereo: 1024 samples a packet, as AAC-LC.
const ASC_MAIN: [u8; 2] = [0x09, 0x90];

/// AudioSpecificConfig for ER BSAC, 48 kHz, stereo, whose packets this importer states no
/// duration for.
const ASC_BSAC: [u8; 3] = [0xb1, 0x90, 0x00];

/// An audio-only FLV of 24 ms MP3 frames (MPEG-1 Layer III, 48 kHz) at `timestamps` (ms).
fn mp3_tags(timestamps: &[u32]) -> Vec<u8> {
	let mut out = flv_header(0x04);
	for &timestamp in timestamps {
		let header = (crate::support::flv::AUDIO_FORMAT_MP3 << 4) | (3 << 2) | (1 << 1) | 1;
		write_tag(
			&mut out,
			crate::support::flv::TAG_AUDIO,
			timestamp,
			&[header, 0xff, 0xfb, 0x94, 0x44, 0, 0],
		);
	}
	out
}

/// A gap before the first spacing never sets where a group ends: MP3 frames state their duration
/// in their header, AAC packets by their config, and a codec whose packets state none closes its
/// group at the next tag.
#[tokio::test(start_paused = true)]
async fn a_gap_before_the_first_spacing_keeps_the_next_timestamp() {
	let published = audio_published(&mp3_tags(&[0, 72, 96, 120])).await;
	assert_eq!(published, [0, 72_000, 96_000, 120_000]);

	for asc in [&ASC_HE[..], &ASC_MAIN, &ASC_BSAC] {
		let published = audio_published(&aac_tags_with(asc, &[0, 85, 128, 170])).await;
		assert_eq!(published, [0, 85_000, 128_000, 170_000], "{asc:x?}");
	}
}

/// Import an audio-only FLV and return each audio group's start and declared end (µs).
async fn audio_groups(data: &[u8]) -> Vec<(u64, Option<u64>)> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	importer.decode(data).unwrap();
	let _finished = importer.finish().unwrap();
	let name = catalog.snapshot().audio.renditions.keys().next().unwrap().clone();
	groups_of(&consumer, &name).await
}

/// Each group of the track `name`, by start, with its declared end.
async fn groups_of(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<(u64, Option<u64>)> {
	let replay = crate::support::media::live(Duration::from_secs(3600));
	let mut track = consumer.track(name).unwrap().subscribe(replay).await.unwrap();
	let mut groups = Vec::new();
	while let Some(mut group) = track.recv_group().await.unwrap() {
		while group.read_frame().await.unwrap().is_some() {}
		groups.push((group.start, group.end()));
	}
	// The newest group arrives first.
	groups.sort();
	groups
}

/// A group holding a packet whose duration is unknown declares no end, so a gap after it isn't
/// declared as audio. One whose packets state theirs ends where they do, at the end of input too.
#[tokio::test(start_paused = true)]
async fn groups_end_only_where_their_audio_is_known_to() {
	let groups = audio_groups(&aac_tags_with(&ASC_BSAC, &[0, 85, 128])).await;
	assert_eq!(groups, [(0, None), (128_000, None)]);

	// 21.333 ms AAC-LC packets, the last ending at 85 ms, not one 64 ms spacing past it.
	let groups = audio_groups(&aac_tags_with(&ASC_48K, &[0, 64])).await;
	assert_eq!(groups, [(0, Some(85_000))]);
}

/// HE-AAC signaling 960-sample core frames plays 40 ms a packet, so a group closing before the
/// next tag ends where that tag lands.
#[tokio::test(start_paused = true)]
async fn he_aac_honors_its_frame_length() {
	let published = audio_published(&aac_tags_with(&ASC_HE_960, &[0, 40, 80, 120, 160])).await;
	assert_eq!(published, [0, 40_000, 80_000, 120_000, 160_000]);
}

/// A group full of Opus packets, whose durations count 48 kHz samples against FLV's ms clock,
/// closes with the packet that fills it rather than waiting for the next tag.
#[tokio::test(start_paused = true)]
async fn a_full_opus_group_closes_at_once() {
	use futures_util::FutureExt;

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	importer.decode(&opus_tags(&[0, 20, 40, 60, 80])).unwrap();

	let snapshot = catalog.snapshot();
	let name = snapshot.audio.renditions.keys().next().unwrap();
	let replay = crate::support::media::live(Duration::from_secs(3600));
	let mut track = consumer.track(name).unwrap().subscribe(replay).await.unwrap();
	let mut group = track.recv_group().await.unwrap().unwrap();
	for _ in 0..5 {
		group.read_frame().await.unwrap().unwrap();
	}
	let end = group.read_frame().now_or_never();
	assert!(
		matches!(end, Some(Ok(None))),
		"the fifth packet closes its group: {end:?}"
	);
	drop(importer);
}

/// AAC frames whose ms timestamps truncate their 21.333 ms spacing keep them, so a group closing
/// before the next tag never ends past where that tag lands.
#[tokio::test(start_paused = true)]
async fn aac_keeps_its_millisecond_timestamps() {
	let timestamps = [0, 21, 42, 64, 85, 106, 128];
	let published = audio_published(&aac_tags_with(&ASC_48K, &timestamps)).await;
	let expected: Vec<u128> = timestamps.iter().map(|&ms| u128::from(ms) * 1000).collect();
	assert_eq!(published, expected);
}

/// One FLV publisher at `path` on `origin`, and the pool it caches into.
struct Flv {
	route: moq_net::origin::Route,
	importer: Import,
	_catalog: moq_mux::catalog::Producer,
}

impl Flv {
	/// Publish `tracks` video tracks, with no media yet.
	fn new(origin: &moq_net::origin::Producer, path: &str, tracks: u8) -> Self {
		let route = origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
		let catalog =
			moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let importer = Import::new(route.broadcast().clone(), catalog.reserve());
		let mut flv = Self {
			route,
			importer,
			_catalog: catalog,
		};
		flv.importer
			.decode(&bytes::BytesMut::from(&flv_header(0x01)[..]))
			.unwrap();
		let headers: Vec<_> = (0..tracks).map(|id| (id, *b"avc1", avcc())).collect();
		flv.send(crate::support::flv::VIDEO_PACKET_SEQUENCE_START, 0, &headers);
		flv
	}

	fn send(&mut self, packet_type: u8, timestamp: u32, tracks: &[(u8, [u8; 4], Vec<u8>)]) {
		let body = multitrack_video_body(
			crate::support::flv::FRAME_TYPE_KEY,
			crate::support::flv::MULTITRACK_MANY_TRACKS,
			packet_type,
			Some(b"avc1"),
			tracks,
		);
		let mut out = Vec::new();
		write_tag(&mut out, crate::support::flv::TAG_VIDEO, timestamp, &body);
		self.importer.decode(&bytes::BytesMut::from(&out[..])).unwrap();
	}

	/// Write a keyframe holding `size` bytes of slice to each of `ids`, a tag each.
	fn keyframes(&mut self, ids: impl IntoIterator<Item = u8>, timestamp: u32, size: usize) {
		for id in ids {
			let mut payload = vec![0, 0, 0];
			payload.extend_from_slice(&(size as u32).to_be_bytes());
			payload.push(0x65);
			payload.resize(payload.len() + size - 1, 0x88);
			self.send(
				crate::support::flv::VIDEO_PACKET_CODED_FRAMES,
				timestamp,
				&[(id, *b"avc1", payload)],
			);
		}
	}

	/// How many of its tracks still hold their newest group's first frame.
	async fn held(&self) -> usize {
		let broadcast = self.route.broadcast().consume();
		let mut held = 0;
		for name in self._catalog.snapshot().video.renditions.keys() {
			let mut track = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
			let mut group = track.recv_group().await.unwrap().expect("a group");
			held += usize::from(matches!(group.read_frame().await, Ok(Some(_))));
		}
		held
	}
}

/// Every track an FLV publisher opens holds its newest group, which the cache never evicts, so the
/// tracks alone would hold any amount. A handle with a live-edge limit bounds them in all, dropping
/// that publisher's own frames and nobody else's, and the publisher carries on.
#[tokio::test(start_paused = true)]
async fn many_tracks_stay_within_the_live_edge_limit() {
	const TRACKS: u8 = 100;
	const FRAME: usize = 100_000;
	const LIMIT: u64 = 1_000_000;
	// The catalog, init data, and each entry's bookkeeping, far below the media.
	const SLACK: u64 = 200_000;

	for limit in [None, Some(LIMIT)] {
		let mut config = moq_net::origin::Config::default();
		// Far below what the tracks pin.
		config.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(1_000));
		let pool = config.pool.clone();
		let (origin, driver) = moq_net::origin::Producer::new(config);
		tokio::spawn(moq_net::clock::run(driver));

		// A normal publisher under a limit of its own, whose edges are the oldest in the pool.
		let mut normal = Flv::new(&origin.clone().with_live_edges(Some(LIMIT)), "normal", 2);
		normal.keyframes(0..2, 0, FRAME);

		let handle = match limit {
			Some(limit) => origin.clone().with_live_edges(Some(limit)),
			None => origin.clone(),
		};
		let mut flood = Flv::new(&handle, "flood", TRACKS);
		let before = pool.used();
		let mut most = 0;
		for id in 0..TRACKS {
			flood.keyframes([id], 0, FRAME);
			most = most.max(pool.used().saturating_sub(before));
		}
		match limit {
			None => {
				assert!(
					most >= u64::from(TRACKS) * FRAME as u64,
					"unbounded tracks held only {most}"
				);
				assert_eq!(flood.held().await, usize::from(TRACKS));
			}
			Some(limit) => {
				assert!(most <= limit + FRAME as u64 + SLACK, "the publisher held {most}");
				let held = flood.held().await;
				assert!((1..usize::from(TRACKS)).contains(&held), "{held} tracks held");
			}
		}
		assert_eq!(normal.held().await, 2, "another publisher paid");

		// Still publishing: a track whose frames went takes its next group.
		flood.keyframes([0], 1_000, FRAME);
		let name = flood
			._catalog
			.snapshot()
			.video
			.renditions
			.keys()
			.next()
			.unwrap()
			.clone();
		let consumer = flood.route.broadcast().consume();
		let mut track = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
		let mut group = track.recv_group().await.unwrap().expect("a group");
		assert!(group.start > 0, "the track took no new group");
		assert!(group.read_frame().await.unwrap().is_some());
	}
}

/// A publisher past its live-edge limit drops media nobody watches before the catalog a viewer
/// already read, so a later viewer can still join.
#[tokio::test(start_paused = true)]
async fn a_read_catalog_outlasts_unwatched_media() {
	const TRACKS: u8 = 20;
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut flv = Flv::new(&origin.with_live_edges(Some(1_000_000)), "live", TRACKS);
	flv.keyframes(0..TRACKS, 0, 1_000);
	let consumer = flv.route.broadcast().consume();
	let read = async || {
		let track = consumer.track(::hang::catalog::Catalog::DEFAULT_NAME).unwrap();
		let mut track = track.subscribe(None).await.unwrap();
		let mut group = track.recv_group().await.unwrap().expect("a catalog");
		group.read_frame().await
	};
	assert!(read().await.unwrap().is_some());

	flv.keyframes(0..TRACKS, 1_000, 100_000);
	assert!(
		flv.held().await < usize::from(TRACKS),
		"the publisher never passed its limit"
	);
	assert!(matches!(read().await, Ok(Some(_))), "the catalog was evicted");
}

/// Metadata sent ahead of a new sequence header describes the video that header starts.
#[test]
fn new_metadata_describes_the_next_sequence_header() {
	let _clock = crate::support::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	import.decode(&synth_flv()).unwrap();
	let mut data = Vec::new();
	write_tag(&mut data, crate::support::flv::TAG_SCRIPT, 40, &metadata_body());
	let header = |kind| {
		vec![
			(crate::support::flv::FRAME_TYPE_KEY << 4) | crate::support::flv::VIDEO_CODEC_AVC,
			kind,
			0,
			0,
			0,
		]
	};
	let mut sequence = header(crate::support::flv::AVC_SEQUENCE_HEADER);
	sequence.extend_from_slice(&avcc_level(0x28));
	write_tag(&mut data, crate::support::flv::TAG_VIDEO, 40, &sequence);
	let mut keyframe = header(crate::support::flv::AVC_NALU);
	keyframe.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);
	write_tag(&mut data, crate::support::flv::TAG_VIDEO, 40, &keyframe);
	import.decode(&data).unwrap();
	let snapshot = catalog.snapshot();
	let video = snapshot.video.renditions.values().next().unwrap();
	assert_eq!((video.framerate, video.bitrate), (Some(30.0), Some(2_500_000)));
}

/// New metadata alone never rebuilds a track, whose repeated sequence header still matches.
#[test]
fn later_metadata_keeps_the_track() {
	let _clock = crate::support::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	import.decode(&synth_flv()).unwrap();
	let before = catalog.snapshot();
	let mut data = Vec::new();
	write_tag(&mut data, crate::support::flv::TAG_SCRIPT, 40, &metadata_body());
	let mut sequence = vec![
		crate::support::flv::AAC_AUDIO_TAG_HEADER,
		crate::support::flv::AAC_SEQUENCE_HEADER,
	];
	sequence.extend_from_slice(&ASC);
	write_tag(&mut data, crate::support::flv::TAG_AUDIO, 40, &sequence);
	import.decode(&data).unwrap();
	assert_eq!(catalog.snapshot().audio, before.audio);
	assert_eq!(catalog.snapshot().video, before.video);
}

/// A codec change in a file read faster than it plays takes effect in the catalog at its own media
/// time, so an export from the start writes both sides of it whole.
#[tokio::test(start_paused = true)]
async fn a_codec_change_is_stamped_at_its_media_time() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	let mut data = flv_header(0x04);
	for (start, asc) in [(0, ASC), (10_000, ASC_48K)] {
		let mut header = vec![
			crate::support::flv::AAC_AUDIO_TAG_HEADER,
			crate::support::flv::AAC_SEQUENCE_HEADER,
		];
		header.extend_from_slice(&asc);
		write_tag(&mut data, crate::support::flv::TAG_AUDIO, start, &header);
		for index in 0..100 {
			let frame = [
				crate::support::flv::AAC_AUDIO_TAG_HEADER,
				crate::support::flv::AAC_RAW,
				0xde,
				0xad,
			];
			write_tag(&mut data, crate::support::flv::TAG_AUDIO, start + index * 100, &frame);
		}
	}
	// A video track that only joins at the end.
	let mut header = vec![0x17, crate::support::flv::AVC_SEQUENCE_HEADER, 0, 0, 0];
	let sps = bytes::Bytes::from_static(crate::support::h264::SPS_ANAMORPHIC);
	let pps = bytes::Bytes::from_static(crate::support::media::PPS);
	header.extend_from_slice(&crate::support::build_avcc(&[sps], &[pps]).unwrap());
	write_tag(&mut data, crate::support::flv::TAG_VIDEO, 20_000, &header);
	let mut frame = vec![0x17, crate::support::flv::AVC_NALU, 0, 0, 0];
	frame.extend_from_slice(&[0, 0, 0, 2, 0x65, 0x88]);
	write_tag(&mut data, crate::support::flv::TAG_VIDEO, 20_000, &frame);
	importer.decode(&data).unwrap();
	let _finished = importer.finish().unwrap();
	catalog.finish().unwrap();

	let snapshots = crate::support::media::live_snapshots(&consumer).await;
	let changes: Vec<_> = snapshots.iter().filter(|(at, _)| *at > 1_000).collect();
	assert_eq!(changes[..3], [&(9_901, 0), &(10_000, 1), &(20_000, 2)], "{snapshots:?}");
	let mut exported = crate::support::media::exported(&consumer).await;
	exported.sort();
	assert_eq!(exported, [1, 100, 100]);
}

/// A mid-stream sequence header stamped at 0 on a stream that began at a large timestamp leaves the
/// start unset instead of refusing the import.
#[tokio::test(start_paused = true)]
async fn a_zero_stamped_mid_stream_sequence_header_does_not_refuse_import() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	let mut data = flv_header(0x04);
	let mut header = vec![
		crate::support::flv::AAC_AUDIO_TAG_HEADER,
		crate::support::flv::AAC_SEQUENCE_HEADER,
	];
	header.extend_from_slice(&ASC);
	write_tag(&mut data, crate::support::flv::TAG_AUDIO, 5_000_000, &header);
	let frame = [
		crate::support::flv::AAC_AUDIO_TAG_HEADER,
		crate::support::flv::AAC_RAW,
		0xde,
		0xad,
	];
	write_tag(&mut data, crate::support::flv::TAG_AUDIO, 5_000_000, &frame);
	let mut next = vec![
		crate::support::flv::AAC_AUDIO_TAG_HEADER,
		crate::support::flv::AAC_SEQUENCE_HEADER,
	];
	next.extend_from_slice(&ASC_48K);
	write_tag(&mut data, crate::support::flv::TAG_AUDIO, 0, &next);
	write_tag(&mut data, crate::support::flv::TAG_AUDIO, 5_001_000, &frame);
	importer.decode(&data).unwrap();
	assert_eq!(crate::support::media::live_names(&catalog.snapshot()).1.len(), 1);
	let _finished = importer.finish().unwrap();
	catalog.finish().unwrap();
}

/// The sequence header that changes codec declares the new track's start, even
/// when the first frame arrives later. Zero is an unset start in either epoch.
#[tokio::test(start_paused = true)]
async fn sequence_header_timestamp_unwraps_after_coded_wrap() {
	use crate::support::flv::{AAC_AUDIO_TAG_HEADER, AAC_RAW, AAC_SEQUENCE_HEADER, TAG_AUDIO};
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	let mut data = flv_header(0x04);
	let header = |asc: [u8; 2]| [AAC_AUDIO_TAG_HEADER, AAC_SEQUENCE_HEADER, asc[0], asc[1]];
	let sample = [AAC_AUDIO_TAG_HEADER, AAC_RAW, 0xde, 0xad];
	write_tag(&mut data, TAG_AUDIO, 0, &header(ASC));
	write_tag(&mut data, TAG_AUDIO, 0xffff_ff00, &sample);
	write_tag(&mut data, TAG_AUDIO, 0, &header(ASC_48K));
	write_tag(&mut data, TAG_AUDIO, 0xffff_ff80, &sample);
	write_tag(&mut data, TAG_AUDIO, 0x100, &header(ASC));
	write_tag(&mut data, TAG_AUDIO, 0x180, &sample);
	importer.decode(&data).unwrap();
	let _finished = importer.finish().unwrap();
	catalog.finish().unwrap();
	let changes = crate::support::media::live_snapshots(&consumer).await;
	let starts: Vec<_> = changes
		.into_iter()
		.filter_map(|(at, live)| (live == 1).then_some(at))
		.collect();
	assert_eq!(starts[0], 0xffff_ff00);
	assert!(starts[1] < 0x1_0000_0000, "unset header acquired an epoch: {starts:?}");
	assert_eq!(starts[2], 0x1_0000_0100);
}
