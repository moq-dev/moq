//! Tests for the FLV muxer.
//!
//! Round-trip: ingest a synthetic FLV via the importer, re-export via the
//! exporter, and assert the bytes parse back into the same catalog shape.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

pub(crate) use crate::test_support::flv_export::*;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, VideoCodec};

use super::{Export, Import};
use crate::container::test_util::LateVideo;

/// A drift budget no test timeline comes close to, so the exporter reads every group.
///
/// The media track's full max age, so an exporter started after publishing
/// can still read every fresh group. These tests write or import a whole broadcast
/// and only then export it, which the
/// exporter's default [`Duration::ZERO`] collapses to the
/// live edge: completeness has to be asked for, exactly as a real recorder does.
const RECORDING_MAX_DELAY: Duration = Duration::from_secs(30);

const AV1C: [u8; 4] = [0x81, 0x08, 0x0c, 0x00];
const AC3_FRAME: [u8; 7] = [0x0B, 0x77, 0x00, 0x00, 0x1C, 0x40, 0xE1];
const EAC3_FRAME: [u8; 6] = [0x0B, 0x77, 0x00, 0xFF, 0x3F, 0x80];

fn flv_header(flags: u8) -> Vec<u8> {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(flags);
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());
	out
}

fn write_tag(out: &mut Vec<u8>, tag_type: u8, timestamp: u32, body: &[u8]) {
	out.push(tag_type);
	out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
	out.extend_from_slice(&timestamp.to_be_bytes()[1..]);
	out.push((timestamp >> 24) as u8);
	out.extend_from_slice(&[0, 0, 0]);
	out.extend_from_slice(body);
	out.extend_from_slice(&(11 + body.len() as u32).to_be_bytes());
}

/// Build an FLV with AVC + AAC sequence headers and a couple of frames each.
fn synth_flv() -> Vec<u8> {
	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x05);
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	let mut vseq = vec![
		(super::FRAME_TYPE_KEY << 4) | super::VIDEO_CODEC_AVC,
		super::AVC_SEQUENCE_HEADER,
		0,
		0,
		0,
	];
	vseq.extend_from_slice(&avcc());
	write_tag(&mut out, super::TAG_VIDEO, 0, &vseq);

	let mut aseq = vec![super::AAC_AUDIO_TAG_HEADER, super::AAC_SEQUENCE_HEADER];
	aseq.extend_from_slice(&ASC);
	write_tag(&mut out, super::TAG_AUDIO, 0, &aseq);

	// Video keyframe at t=0, inter frame at t=33ms.
	let idr = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let mut vkey = vec![
		(super::FRAME_TYPE_KEY << 4) | super::VIDEO_CODEC_AVC,
		super::AVC_NALU,
		0,
		0,
		0,
	];
	vkey.extend_from_slice(&idr);
	write_tag(&mut out, super::TAG_VIDEO, 0, &vkey);

	let p = [0, 0, 0, 4, 0x41, 0xe0, 0x12, 0x34];
	let mut vinter = vec![
		(super::FRAME_TYPE_INTER << 4) | super::VIDEO_CODEC_AVC,
		super::AVC_NALU,
		0,
		0,
		0,
	];
	vinter.extend_from_slice(&p);
	write_tag(&mut out, super::TAG_VIDEO, 33, &vinter);

	// Audio frames at t=0 and t=23ms.
	let mut a0 = vec![super::AAC_AUDIO_TAG_HEADER, super::AAC_RAW];
	a0.extend_from_slice(&[0xde, 0xad]);
	write_tag(&mut out, super::TAG_AUDIO, 0, &a0);

	let mut a1 = vec![super::AAC_AUDIO_TAG_HEADER, super::AAC_RAW];
	a1.extend_from_slice(&[0xbe, 0xef]);
	write_tag(&mut out, super::TAG_AUDIO, 23, &a1);

	out
}

/// Drive the exporter to completion, dropping an already-finished importer to signal EOS.
async fn drain_export<S: crate::catalog::Stream>(mut exporter: Export<S>, importer: super::Finished) -> Vec<u8> {
	let mut exported = Vec::new();
	let mut importer = Some(importer);
	for _ in 0..64 {
		match kio::clock::timeout(Duration::from_millis(100), exporter.next()).await {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => break,
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => {
				if let Some(deadline) = exporter.next_deadline() {
					tokio::time::advance(deadline.saturating_duration_since(kio::clock::now())).await;
				} else {
					importer = None; // No scheduled frames remain; close the broadcast.
				}
			}
		}
	}
	drop(importer);
	exported
}

#[tokio::test(start_paused = true)]
async fn export_roundtrips_through_import() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(synth_flv().as_slice())).unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;

	// The export must be a real FLV stream.
	assert_eq!(&exported[0..3], b"FLV");

	// Re-import the exported bytes and confirm the catalog rebuilds identically.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	assert_eq!(snap.audio.renditions.len(), 1);

	let v = snap.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::H264(_)));
	assert_eq!(v.description.as_ref().map(|b| b.as_ref()), Some(avcc().as_slice()));

	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::AAC(_)));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.description.as_ref().map(|b| b.as_ref()), Some(&ASC[..]));
}

#[tokio::test(start_paused = true)]
async fn export_emits_sequence_headers_and_frames() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(synth_flv().as_slice())).unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let exported = drain_export(exporter, importer).await;

	let tags = parse_tags(&exported);

	// One AVC sequence header, one AAC sequence header.
	let avc_seq = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_VIDEO && t.body[1] == super::AVC_SEQUENCE_HEADER)
		.count();
	let aac_seq = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_SEQUENCE_HEADER)
		.count();
	assert_eq!(avc_seq, 1, "expected one AVC sequence header");
	assert_eq!(aac_seq, 1, "expected one AAC sequence header");

	// Two video NALU frames and two raw AAC frames.
	let video_frames = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_VIDEO && t.body[1] == super::AVC_NALU)
		.count();
	let audio_frames = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
		.count();
	assert_eq!(video_frames, 2, "expected two video frames");
	assert_eq!(audio_frames, 2, "expected two audio frames");
}

/// A real VP9 key frame (profile 0, 320x240) from the VP9 parser's test vector.
const VP9_KEYFRAME: &[u8] = &[0x82, 0x49, 0x83, 0x42, 0x20, 0x13, 0xf0, 0x0e, 0xf0, 0x00];

/// Build an enhanced-RTMP FLV: VP9 video + Opus audio via the FourCC payloads.
fn synth_enhanced_flv() -> Vec<u8> {
	let head = crate::codec::opus::Config::new(48_000, 2).encode().unwrap();

	let mut out = Vec::new();
	out.extend_from_slice(b"FLV");
	out.push(1);
	out.push(0x05);
	out.extend_from_slice(&9u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Opus sequence start.
	let mut aseq = vec![(super::AUDIO_FORMAT_EX << 4) | super::AUDIO_PACKET_SEQUENCE_START];
	aseq.extend_from_slice(b"Opus");
	aseq.extend_from_slice(&head);
	write_tag(&mut out, super::TAG_AUDIO, 0, &aseq);

	// VP9 key frame (enhanced CodedFrames, no composition time).
	let mut vkey = vec![super::VIDEO_EX_HEADER | (super::FRAME_TYPE_KEY << 4) | super::VIDEO_PACKET_CODED_FRAMES];
	vkey.extend_from_slice(b"vp09");
	vkey.extend_from_slice(VP9_KEYFRAME);
	write_tag(&mut out, super::TAG_VIDEO, 0, &vkey);

	// One Opus frame.
	let mut a0 = vec![(super::AUDIO_FORMAT_EX << 4) | super::AUDIO_PACKET_CODED_FRAMES];
	a0.extend_from_slice(b"Opus");
	a0.extend_from_slice(&[0xfc, 0xff, 0xfe]);
	write_tag(&mut out, super::TAG_AUDIO, 20, &a0);

	out
}

/// Enhanced codecs (VP9 video, Opus audio) survive an import -> export -> import
/// round trip as enhanced-RTMP FourCC payloads.
#[tokio::test(start_paused = true)]
async fn export_roundtrips_enhanced() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer
		.decode(&bytes::BytesMut::from(synth_enhanced_flv().as_slice()))
		.unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;

	let tags = parse_tags(&exported);
	// The video frame is an enhanced (FourCC) vp09 tag.
	assert!(
		tags.iter().any(|t| t.tag_type == super::TAG_VIDEO
			&& t.body[0] & super::VIDEO_EX_HEADER != 0
			&& &t.body[1..5] == b"vp09"),
		"expected an enhanced vp09 video tag"
	);
	// The audio carries an enhanced Opus sequence header.
	assert!(
		tags.iter().any(|t| t.tag_type == super::TAG_AUDIO
			&& (t.body[0] >> 4) == super::AUDIO_FORMAT_EX
			&& &t.body[1..5] == b"Opus"),
		"expected an enhanced Opus audio tag"
	);

	// Re-import the exported bytes and confirm the codecs rebuild.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	assert!(matches!(
		snap.video.renditions.values().next().unwrap().codec,
		VideoCodec::VP9(_)
	));
	assert!(matches!(
		snap.audio.renditions.values().next().unwrap().codec,
		AudioCodec::Opus
	));
}

/// Legacy MP3 audio survives an import -> export -> import round trip, muxed back
/// out as the legacy SoundFormat 2 tag with the config still in band.
#[tokio::test(start_paused = true)]
async fn export_roundtrips_mp3() {
	// MPEG-1 Layer III, 44.1 kHz, joint stereo.
	let mut mp3 = vec![0xFF, 0xFB, 0x90, 0x44];
	mp3.resize(417, 0xAA);

	let mut flv = Vec::new();
	flv.extend_from_slice(b"FLV");
	flv.push(1);
	flv.push(0x04); // audio only
	flv.extend_from_slice(&9u32.to_be_bytes());
	flv.extend_from_slice(&0u32.to_be_bytes());
	let mut tag = vec![super::MP3_AUDIO_TAG_HEADER];
	tag.extend_from_slice(&mp3);
	write_tag(&mut flv, super::TAG_AUDIO, 0, &tag);

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(flv.as_slice())).unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;

	// The audio is muxed as a legacy SoundFormat 2 (MP3) tag, no sequence header.
	let tags = parse_tags(&exported);
	assert!(
		tags.iter()
			.any(|t| t.tag_type == super::TAG_AUDIO && (t.body[0] >> 4) == super::AUDIO_FORMAT_MP3),
		"expected a legacy MP3 audio tag"
	);

	// Re-import and confirm the codec rebuilds.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	let a = snap.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Mp3));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.channel_count, 2);
}

fn synth_av1_flv() -> Vec<u8> {
	let mut out = flv_header(0x01);

	let mut seq = vec![super::VIDEO_EX_HEADER | (super::FRAME_TYPE_KEY << 4) | super::VIDEO_PACKET_SEQUENCE_START];
	seq.extend_from_slice(b"av01");
	seq.extend_from_slice(&AV1C);
	write_tag(&mut out, super::TAG_VIDEO, 0, &seq);

	let mut frame = vec![super::VIDEO_EX_HEADER | (super::FRAME_TYPE_KEY << 4) | super::VIDEO_PACKET_CODED_FRAMES_X];
	frame.extend_from_slice(b"av01");
	frame.extend_from_slice(&[0x12, 0x00, 0x34, 0x56]);
	write_tag(&mut out, super::TAG_VIDEO, 0, &frame);

	out
}

#[tokio::test(start_paused = true)]
async fn export_roundtrips_av1() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer
		.decode(&bytes::BytesMut::from(synth_av1_flv().as_slice()))
		.unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;
	let tags = parse_tags(&exported);

	assert!(
		tags.iter().any(|t| t.tag_type == super::TAG_VIDEO
			&& t.body[0] & super::VIDEO_EX_HEADER != 0
			&& (t.body[0] & 0x0f) == super::VIDEO_PACKET_SEQUENCE_START
			&& &t.body[1..5] == b"av01"),
		"expected an AV1 enhanced sequence header"
	);
	assert!(
		tags.iter().any(|t| t.tag_type == super::TAG_VIDEO
			&& t.body[0] & super::VIDEO_EX_HEADER != 0
			&& (t.body[0] & 0x0f) == super::VIDEO_PACKET_CODED_FRAMES
			&& &t.body[1..5] == b"av01"),
		"expected an AV1 enhanced frame"
	);

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	assert!(matches!(
		snap.video.renditions.values().next().unwrap().codec,
		VideoCodec::AV1(_)
	));
}

fn synth_enhanced_audio_flv(fourcc: &[u8; 4], frame: &[u8]) -> Vec<u8> {
	let mut out = flv_header(0x04);
	let mut tag = vec![(super::AUDIO_FORMAT_EX << 4) | super::AUDIO_PACKET_CODED_FRAMES];
	tag.extend_from_slice(fourcc);
	tag.extend_from_slice(frame);
	write_tag(&mut out, super::TAG_AUDIO, 0, &tag);
	out
}

#[tokio::test(start_paused = true)]
async fn export_roundtrips_ac3() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer
		.decode(&bytes::BytesMut::from(
			synth_enhanced_audio_flv(b"ac-3", &AC3_FRAME).as_slice(),
		))
		.unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;
	let tags = parse_tags(&exported);
	assert!(
		tags.iter()
			.any(|t| t.tag_type == super::TAG_AUDIO && &t.body[1..5] == b"ac-3"),
		"expected an enhanced AC-3 audio tag"
	);

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();
	assert!(matches!(
		cat2.snapshot().audio.renditions.values().next().unwrap().codec,
		AudioCodec::Ac3
	));
}

#[tokio::test(start_paused = true)]
async fn export_roundtrips_eac3() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer
		.decode(&bytes::BytesMut::from(
			synth_enhanced_audio_flv(b"ec-3", &EAC3_FRAME).as_slice(),
		))
		.unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;
	let tags = parse_tags(&exported);
	assert!(
		tags.iter()
			.any(|t| t.tag_type == super::TAG_AUDIO && &t.body[1..5] == b"ec-3"),
		"expected an enhanced E-AC-3 audio tag"
	);

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();
	assert!(matches!(
		cat2.snapshot().audio.renditions.values().next().unwrap().codec,
		AudioCodec::Ec3
	));
}

/// A frame's presentation timestamp must survive as DTS plus composition time.
#[tokio::test(start_paused = true)]
async fn export_preserves_timestamps() {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();

	let mut importer = Import::new(producer, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(synth_flv().as_slice())).unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let exported = drain_export(exporter, importer).await;

	let tags = parse_tags(&exported);
	let video_pts: Vec<i64> = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_VIDEO && t.body[1] == super::AVC_NALU)
		.map(|t| i64::from(t.timestamp) + i64::from(super::read_i24(&t.body[2..5])))
		.collect();
	assert_eq!(video_pts, vec![0, 33]);
}

/// A Legacy High profile H.264 rendition at `level`, under the avcC `description`, that declares
/// neither its size nor any timing.
fn high_config(level: u8, description: Bytes) -> hang::catalog::VideoConfig {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		profile: 0x64,
		constraints: 0,
		level,
		in_band: false,
	});
	config.container = hang::catalog::Container::Legacy;
	config.description = Some(description);
	config
}

/// The `(DTS, PTS)` in ms of each frame exported of video under `config`: `groups` of PTS in
/// decode order.
async fn export_groups(config: hang::catalog::VideoConfig, groups: &[&[u64]]) -> Vec<(i64, i64)> {
	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	(catalog.modify(None).unwrap().video.renditions).insert(track.name().to_string(), config);
	let mut video =
		crate::container::Producer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	for group in groups {
		for (index, &pts) in group.iter().enumerate() {
			video
				.write(crate::container::Frame {
					timestamp: moq_net::Timestamp::from_millis(pts).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(if index == 0 {
						b"\0\0\0\x01\x65"
					} else {
						b"\0\0\0\x01\x41"
					}),
					keyframe: index == 0,
				})
				.unwrap();
		}
	}
	let _finished = video.finish().unwrap();
	catalog.finish().unwrap();
	let delay = crate::container::Delay::default()
		.with_min(RECORDING_MAX_DELAY)
		.with_max(RECORDING_MAX_DELAY);
	let exporter = open_export(crate::source::announced(&consumer).await).await;
	let mut exporter = exporter.with_delay(delay).with_replay();
	let mut exported = Vec::new();
	assert!(
		drain_until_idle(&mut exporter, &mut exported)
			.await
			.is_none_or(|end| end.is_ok())
	);
	parse_tags(&exported)
		.iter()
		.filter(|tag| tag.tag_type == super::TAG_VIDEO && tag.body[1] == super::AVC_NALU)
		.map(|tag| {
			let dts = i64::from(tag.timestamp);
			(dts, dts + i64::from(super::read_i24(&tag.body[2..5])))
		})
		.collect()
}

/// The `jitter` a fragmented source declares is no reordering: the composition offsets come from
/// the depth the SPS declares and its picture period, or the catalog's, or else from a count of
/// pictures. Every frame decodes after the last, from zero, and no later than it presents.
#[tokio::test(start_paused = true)]
async fn a_batch_jitter_authors_no_composition_offset() {
	use crate::codec::h264::fixtures::{SPS_IPB, SPS_IPB_VARIABLE};

	// Groups of 50, without B-frames, one per reference, then three in a row.
	let group = |run: u64, start: u64| -> Vec<u64> {
		std::iter::once(0)
			.chain((0..48 / run).flat_map(|at| std::iter::once(run).chain(1..run).map(move |i| at * run + i)))
			.chain([49])
			.map(|index| (start + index) * 40)
			.collect()
	};
	for (name, sps, framerate, runs, most) in [
		("the SPS's period", sps_avcc(SPS_IPB), None, &[1, 2][..], 80),
		("the catalog's", sps_avcc(SPS_IPB_VARIABLE), Some(25.0), &[1, 2], 80),
		("no period", sps_avcc(SPS_IPB_VARIABLE), None, &[1, 2, 4], 280),
		// Level 3.1 holds five 720p pictures.
		("no depth", Bytes::from(avcc()), None, &[1, 2, 4], 320),
	] {
		for &run in runs {
			let groups = [group(run, 0), group(run, 50)];
			let order: Vec<i64> = groups.iter().flatten().map(|&pts| pts as i64).collect();
			let mut config = high_config(0x1f, sps.clone());
			(config.coded_width, config.coded_height) = (Some(1280), Some(720));
			config.framerate = framerate;
			// The span of the source's fragments.
			config.jitter = Some(Duration::from_secs(2));
			let frames = export_groups(config, &[&groups[0], &groups[1]]).await;
			let case = format!("{name}, {run}: {frames:?}");
			assert_eq!(frames.iter().map(|&(_, pts)| pts).collect::<Vec<_>>(), order, "{case}");
			assert_eq!(frames[0].0, 0, "{case}");
			assert!(frames.windows(2).all(|pair| pair[0].0 < pair[1].0), "{case}");
			assert!(
				frames.iter().all(|(dts, pts)| (0..=most).contains(&(pts - dts))),
				"{case}"
			);
		}
	}
}

/// A catalog that omits the coded size still bounds the reordering by the level, at the size the
/// SPS carries: no B-frame decodes after it presents.
#[tokio::test(start_paused = true)]
async fn a_level_bounds_reordering_without_a_catalog_size() {
	let config = high_config(0x1e, sps_avcc(crate::codec::h264::fixtures::SPS_NO_VUI));
	let frames = export_groups(config, &[&[0, 80, 40]]).await;
	assert_eq!(frames.iter().map(|&(_, pts)| pts).collect::<Vec<_>>(), [0, 80, 40]);
	assert!(frames.iter().all(|(dts, pts)| dts <= pts), "{frames:?}");
}

/// The `(DTS, PTS)` of every AVC frame tag, and the audio tag timestamps, an export renders of
/// a broadcast that declares `reorder` and carries a group of `stamps` (µs, decode order) for
/// each entry, plus one audio frame at 20 ms. With `open`, the last group is cut but the video
/// track stays open.
async fn export_declared(reorder: u8, groups: &[&[u64]], open: bool) -> anyhow::Result<(Vec<(u32, i64)>, Vec<u32>)> {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let video_track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let audio_track = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();
	let mut video_config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	video_config.container = Container::Legacy;
	video_config.description = Some(Bytes::from(avcc()));
	video_config.reorder = Some(reorder);
	let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	audio_config.container = Container::Legacy;
	audio_config.description = Some(Bytes::from_static(&ASC));
	{
		let mut catalog = catalog.modify(None).unwrap();
		catalog
			.video
			.renditions
			.insert(video_track.name().to_string(), video_config);
		catalog
			.audio
			.renditions
			.insert(audio_track.name().to_string(), audio_config);
	}
	let frame = |micros: u64, payload: &'static [u8], keyframe| crate::container::Frame {
		timestamp: Timestamp::from_micros(micros).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(payload),
		keyframe,
	};
	let mut video = crate::container::Producer::new(
		video_track,
		crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
	);
	for stamps in groups {
		for (index, &micros) in stamps.iter().enumerate() {
			let payload: &'static [u8] = if index == 0 {
				&[0, 0, 0, 1, 0x65]
			} else {
				&[0, 0, 0, 1, 0x41]
			};
			video.write(frame(micros, payload, index == 0)).unwrap();
		}
	}
	match open {
		true => video.cut(None).unwrap(),
		false => video.finish_in_place().unwrap(),
	}
	let mut audio = crate::container::Producer::new(
		audio_track,
		crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
	);
	audio.write(frame(20_000, &[0xde, 0xad], true)).unwrap();
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let mut exported = Vec::new();
	if let Some(Err(err)) = drain_until_idle(&mut exporter, &mut exported).await {
		return Err(err.into());
	}
	drop(video);
	let tags = parse_tags(&exported);
	let video = tags
		.iter()
		.filter(|tag| tag.tag_type == super::TAG_VIDEO && tag.body[1] == super::AVC_NALU)
		.map(|tag| {
			let pts = i64::from(tag.timestamp) + i64::from(super::read_i24(&tag.body[2..5]));
			(tag.timestamp, pts)
		})
		.collect();
	let audio = tags
		.iter()
		.filter(|tag| tag.tag_type == super::TAG_AUDIO && tag.body[1] == super::AAC_RAW)
		.map(|tag| tag.timestamp)
		.collect();
	Ok((video, audio))
}

/// A rendition that declares its reorder depth decodes each group from that group's frames: its
/// first frames a frame period apart below its earliest presentation, and the rest at its
/// presentation slots. The whole stream shifts by the depth, and the first group's leading frames
/// step a millisecond apart, so those fit FLV's unsigned clock.
#[tokio::test(start_paused = true)]
async fn export_declared_reorder_decodes_each_group_from_its_frames() {
	let groups: [&[u64]; 2] = [
		&[0, 160_000, 80_000, 40_000, 120_000],
		&[400_000, 560_000, 480_000, 440_000, 520_000],
	];
	let (video, audio) = export_declared(2, &groups, false).await.unwrap();
	assert_eq!(
		video,
		[
			(0, 2),
			(1, 162),
			(2, 82),
			(42, 42),
			(82, 122),
			(322, 402),
			(362, 562),
			(402, 482),
			(442, 442),
			(482, 522)
		]
	);
	assert_eq!(audio, [22]);

	// A first group cut short shows no frame period, so the next one's leading frames step a
	// millisecond apart above it, and the group after decodes where it would have.
	let third: &[u64] = &[800_000, 960_000, 880_000, 840_000, 920_000];
	let (whole, _) = export_declared(2, &[groups[0], groups[1], third], false).await.unwrap();
	let cut: [&[u64]; 3] = [&[0, 160_000, 80_000], groups[1], third];
	let (cut, _) = export_declared(2, &cut, false).await.unwrap();
	assert_eq!(cut[3..5], [(400, 402), (401, 562)]);
	assert_eq!(cut[8..], whole[10..]);

	// A depth of zero decodes at presentation, and refuses a frame that reorders.
	let (video, _) = export_declared(0, &[&[0, 40_000, 80_000]], false).await.unwrap();
	assert_eq!(video, [(0, 0), (40, 40), (80, 80)]);
	let err = export_declared(0, &[&[0, 80_000, 40_000]], false).await.unwrap_err();
	assert!(err.to_string().contains("declared depth"), "{err}");

	// Sub-millisecond and exact ties both present a tick apart.
	let (video, _) = export_declared(0, &[&[0, 40_000, 40_011, 80_000]], false)
		.await
		.unwrap();
	assert_eq!(video, [(0, 0), (40, 40), (41, 41), (80, 80)]);
	let (video, _) = export_declared(0, &[&[0, 40_000, 40_000]], false).await.unwrap();
	assert_eq!(video, [(0, 0), (40, 40), (41, 41)]);

	// A group that ends goes out whole while the track stays open, though fewer frames than the
	// depth settle nothing.
	let (video, _) = export_declared(2, &[&[0, 80_000]], true).await.unwrap();
	assert_eq!(video, [(0, 2), (1, 82)]);
}

/// A depth the catalog declares only after the header raises the shift for the groups it clocks,
/// rather than put their first DTS before zero.
#[tokio::test(start_paused = true)]
async fn a_reorder_declared_after_the_header_raises_the_shift() {
	use hang::catalog::{Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let video_track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let name = video_track.name().to_string();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	config.container = Container::Legacy;
	config.description = Some(Bytes::from(avcc()));
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(name.clone(), config);
	let frame = |ms: u64, keyframe| crate::container::Frame {
		timestamp: Timestamp::from_millis(ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(if keyframe {
			&[0, 0, 0, 1, 0x65]
		} else {
			&[0, 0, 0, 1, 0x41]
		}),
		keyframe,
	};
	let mut video = crate::container::Producer::new(
		video_track,
		crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
	);
	video.write(frame(0, true)).unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let mut exported = exporter.next().await.unwrap().expect("the header").to_vec();

	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut(&name)
		.unwrap()
		.reorder = Some(2);
	for (ms, keyframe) in [(1, true), (5, false), (3, false)] {
		video.write(frame(ms, keyframe)).unwrap();
	}
	let _finished = video.finish().unwrap();
	catalog.finish().unwrap();
	drain_until_idle(&mut exporter, &mut exported).await.unwrap().unwrap();

	let video: Vec<_> = parse_tags(&exported)
		.iter()
		.filter(|tag| tag.tag_type == super::TAG_VIDEO && tag.body[1] == super::AVC_NALU)
		.map(|tag| {
			let pts = i64::from(tag.timestamp) + i64::from(super::read_i24(&tag.body[2..5]));
			(tag.timestamp, pts)
		})
		.collect();
	assert_eq!(video, [(0, 2), (1, 3), (2, 7), (3, 5)]);
}

/// Poll `exporter` into `out` until it ends or goes idle; `None` if it went idle.
async fn drain_until_idle<S: crate::catalog::Stream>(
	exporter: &mut Export<S>,
	out: &mut Vec<u8>,
) -> Option<crate::Result<()>> {
	loop {
		match kio::clock::timeout(Duration::from_millis(100), exporter.next()).await {
			Ok(Ok(Some(chunk))) => out.extend_from_slice(&chunk),
			Ok(Ok(None)) => return Some(Ok(())),
			Ok(Err(e)) => return Some(Err(e)),
			Err(_) => {
				let deadline = exporter.next_deadline()?;
				tokio::time::advance(deadline.saturating_duration_since(kio::clock::now())).await;
			}
		}
	}
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, goes on
/// as the same FLV video with that track's media and none of the one it left. A new track
/// described by another SPS is announced by a new sequence-header tag ahead of its first frame.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_continues_on_its_new_track() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};

	for (track, broadcast, sps) in [("b", None, Moving::MAIN_SPS), ("a", Some("other"), SPS)] {
		let mut moving = Moving::new();
		let mut exporter = Export::new(moving.source().await, moving.catalog_stream().await);
		let mut out = Vec::new();
		for i in 0..45 {
			moving.a.write(marked_frame(i, 0xa1)).unwrap();
			assert!(drain_until_idle(&mut exporter, &mut out).await.is_none());
		}

		moving.point(track, broadcast, sps);
		assert!(drain_until_idle(&mut exporter, &mut out).await.is_none());
		let next = match broadcast {
			None => &mut moving.b,
			Some(_) => &mut moving.other,
		};
		for i in 45..120 {
			moving.a.write(marked_frame(i, 0xa2)).unwrap();
			if i >= 60 {
				next.write(marked_frame(i, 0xb1)).unwrap();
			}
			assert!(drain_until_idle(&mut exporter, &mut out).await.is_none());
		}

		let expected: Vec<u8> = [vec![0xa1; 45], vec![0xb1; 60]].concat();
		assert_eq!(marks(&out), expected, "moved to {track} in {broadcast:?}");
		// Each sequence header's record, and the mark of the frame after it.
		let tags = parse_tags(&out);
		let headers: Vec<(bool, Option<u8>)> = tags
			.iter()
			.enumerate()
			.filter(|(_, tag)| tag.tag_type == 9 && tag.body[1] == 0)
			.map(|(index, tag)| {
				let main = tag.body.windows(4).any(|w| w == &Moving::MAIN_SPS[..4]);
				(
					main,
					tags.get(index + 1).and_then(|tag| marks(&tag.body).first().copied()),
				)
			})
			.collect();
		let mut announced = vec![(false, Some(0xa1))];
		if sps == Moving::MAIN_SPS {
			announced.push((true, Some(0xb1)));
		}
		assert_eq!(headers, announced, "moved to {track} in {broadcast:?}");
		let timestamps: Vec<u32> = tags.iter().map(|tag| tag.timestamp).collect();
		assert!(timestamps.is_sorted(), "{timestamps:?}");
	}
}

/// A bound track that leaves the catalog is read to its own end, not refused as removed:
/// a publisher retires a rendition as its track ends, and the catalog update can land first.
#[tokio::test(start_paused = true)]
async fn a_track_leaving_the_catalog_is_read_to_its_end() {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();

	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let video_track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let audio_track = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();
	let audio_name = audio_track.name().to_string();

	let mut video_config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	video_config.container = Container::Legacy;
	video_config.description = Some(Bytes::from(avcc()));
	let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	audio_config.container = Container::Legacy;
	audio_config.description = Some(Bytes::from_static(&ASC));
	{
		let mut catalog = catalog.modify(None).unwrap();
		catalog
			.video
			.renditions
			.insert(video_track.name().to_string(), video_config);
		catalog.audio.renditions.insert(audio_name.clone(), audio_config);
	}

	let legacy = || crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
	let mut video = crate::container::Producer::new(video_track, legacy());
	let mut audio = crate::container::Producer::new(audio_track, legacy());
	let frame = |timestamp_ms: u64, payload: &'static [u8], keyframe| crate::container::Frame {
		timestamp: Timestamp::from_millis(timestamp_ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(payload),
		keyframe,
	};
	video.write(frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
	audio.write(frame(0, &[0xde, 0xad], true)).unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let mut exported = Vec::new();
	// Consume the header and the two initial frames without advancing past
	// their release deadline before publishing the next live frames.
	for _ in 0..3 {
		exported.extend_from_slice(&exporter.next().await.unwrap().unwrap());
	}

	// The audio rendition retires before its tail lands; the video carries on.
	catalog.modify(None).unwrap().audio.renditions.remove(&audio_name);
	audio.write(frame(23, &[0xbe, 0xef], true)).unwrap();
	let _finished = audio.finish().unwrap();
	video.write(frame(33, &[0, 0, 0, 1, 0x41], false)).unwrap();
	let _finished = video.finish().unwrap();
	catalog.finish().unwrap();

	let end = drain_until_idle(&mut exporter, &mut exported).await;
	assert!(
		matches!(end, Some(Ok(()))),
		"a track leaving the catalog is not a layout change: {end:?}"
	);
	let tags = parse_tags(&exported);
	let audio_frames = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
		.count();
	assert_eq!(audio_frames, 2, "the leaving track's tail went out");
}

/// A capture that loses its microphone fails the audio track, keeps it listed while it drains,
/// and lists the reopened one under a new name, either before or after a reader sees the failure.
/// The FLV audio goes on with the replacement while the video plays on.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_continues_on_its_replacement() {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	for listed_first in [false, true] {
		let mut producer = moq_net::broadcast::Info::new().produce();
		let consumer = producer.consume();
		let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		video_config.container = Container::Legacy;
		video_config.description = Some(Bytes::from(avcc()));
		let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		audio_config.container = Container::Legacy;
		audio_config.description = Some(Bytes::from_static(&ASC));

		let legacy = || crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
		let mut add = |name: &str, video: bool| {
			let track = producer.create_track(producer.unique_name(name), timed()).unwrap();
			let mut modify = catalog.modify(None).unwrap();
			if video {
				modify
					.video
					.renditions
					.insert(track.name().to_string(), video_config.clone());
			} else {
				modify
					.audio
					.renditions
					.insert(track.name().to_string(), audio_config.clone());
			}
			crate::container::Producer::new(track, legacy())
		};
		let mut video = add(".avc1", true);
		let mut audio = add(".aac", false);
		let failed = audio.name().to_string();
		let frame = |timestamp_ms: u64, payload: &'static [u8], keyframe| crate::container::Frame {
			timestamp: Timestamp::from_millis(timestamp_ms).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from_static(payload),
			keyframe,
		};
		video.write(frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
		audio.write(frame(0, &[0xde, 0xad], true)).unwrap();

		let mut exporter = open_export(crate::source::announced(&consumer).await)
			.await
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
			.with_replay();
		let mut exported = Vec::new();
		assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());

		let mut replacement = None;
		if listed_first {
			replacement = Some(add(".aac", false));
			assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
		}
		drop(audio);
		video.write(frame(33, &[0, 0, 0, 1, 0x41], false)).unwrap();
		assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
		let mut replacement = replacement.unwrap_or_else(|| add(".aac", false));
		assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
		for ms in [100, 123] {
			replacement.write(frame(ms, &[0xbe, 0xef], true)).unwrap();
			assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
		}
		catalog.modify(None).unwrap().audio.renditions.remove(&failed);
		video.write(frame(166, &[0, 0, 0, 1, 0x41], false)).unwrap();
		let _finished = replacement.finish().unwrap();
		let _finished = video.finish().unwrap();
		catalog.finish().unwrap();

		let end = drain_until_idle(&mut exporter, &mut exported).await;
		assert!(matches!(end, Some(Ok(()))), "listed first: {listed_first}: {end:?}");
		let tags = parse_tags(&exported);
		let audio: Vec<&[u8]> = tags
			.iter()
			.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
			.map(|t| &t.body[2..])
			.collect();
		assert_eq!(
			audio,
			[&[0xde, 0xad][..], &[0xbe, 0xef], &[0xbe, 0xef]],
			"listed first: {listed_first}"
		);
		let video = tags.iter().filter(|t| t.tag_type == super::TAG_VIDEO).count();
		assert!(video >= 3, "the video played on: {video} tags");
	}
}

/// A publisher whose decoder config changes lists the new rendition, finishes the old track and
/// delists it. The FLV video goes on with the new one under its own sequence header, whether the
/// catalog update or the old track's end is read first. A change of codec fails the export, and
/// a video that just ends leaves the audio playing to a clean end. A rendition of either codec
/// that ran beside the old one is no successor, even listed later and still playing.
#[tokio::test(start_paused = true)]
async fn a_finished_rendition_continues_on_its_successor() {
	use hang::catalog::{AAC, AudioConfig, Container, H264, H265, VideoCodec, VideoConfig};
	use moq_net::Timestamp;

	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Next {
		Avc,
		Hevc,
		/// Nothing follows; one more rendition that ran beside the old one is listed instead.
		Nothing,
	}

	let avc = |level: u8| {
		VideoCodec::from(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level,
			in_band: false,
		})
	};
	let hevc = || {
		VideoCodec::from(H265 {
			in_band: false,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0; 6],
		})
	};
	let legacy = || crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
	let frame = |timestamp_ms: u64, payload: &'static [u8], keyframe| crate::container::Frame {
		timestamp: Timestamp::from_millis(timestamp_ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(payload),
		keyframe,
	};

	for next in [Next::Avc, Next::Hevc, Next::Nothing] {
		for (listed_first, max) in [false, true]
			.into_iter()
			.flat_map(|listed_first| [(listed_first, RECORDING_MAX_DELAY), (listed_first, Duration::ZERO)])
		{
			let case = format!("{next:?}, listed first: {listed_first}, max delay {max:?}");
			let mut producer = moq_net::broadcast::Info::new().produce();
			let consumer = producer.consume();
			let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
			let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
			audio_config.container = Container::Legacy;
			audio_config.description = Some(Bytes::from_static(&ASC));
			let track = producer.create_track("audio", timed()).unwrap();
			let mut audio = crate::container::Producer::new(track, legacy());
			catalog
				.modify(None)
				.unwrap()
				.audio
				.renditions
				.insert("audio".to_string(), audio_config);
			let mut add = |name: &str, codec: VideoCodec, description: Vec<u8>, width: u32| {
				let track = producer.create_track(name, timed()).unwrap();
				let mut config = VideoConfig::new(codec);
				config.container = Container::Legacy;
				config.description = Some(Bytes::from(description));
				(config.coded_width, config.coded_height) = (Some(width), Some(width));
				(catalog.modify(None).unwrap().video.renditions).insert(name.to_string(), config);
				crate::container::Producer::new(track, legacy())
			};
			let mut old = add("old", avc(0x1e), avcc_level(0x1e), 640);
			let mut siblings = [
				add("low", avc(0x1f), avcc_level(0x1f), 320),
				add("low-hevc", hevc(), vec![1; 23], 320),
			];
			for sibling in &mut siblings {
				sibling.write(frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
			}
			old.write(frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
			audio.write(frame(0, &[0xde, 0xad], true)).unwrap();

			let mut exporter = open_export(crate::source::announced(&consumer).await)
				.await
				.with_delay(crate::container::Delay::default().with_max(max))
				.with_replay();
			let mut exported = Vec::new();
			assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none(), "{case}");

			let mut list = || match next {
				Next::Avc => add("new", avc(0x1f), avcc_level(0x1f), 1280),
				Next::Hevc => add("new", hevc(), vec![1; 23], 1280),
				Next::Nothing => {
					let mut late = add("late", hevc(), vec![1; 23], 1280);
					late.write(frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
					late
				}
			};
			let mut new = None;
			if listed_first {
				new = Some(list());
				assert!(
					drain_until_idle(&mut exporter, &mut exported).await.is_none(),
					"{case}: nothing changes while the old track reads"
				);
			}
			// Past the old track's end before it is read, beside the frame that overlaps it.
			for sibling in &mut siblings {
				sibling.write(frame(40, &[0, 0, 0, 1, 0x65], true)).unwrap();
			}
			let _finished = old.finish().unwrap();
			let mut end = drain_until_idle(&mut exporter, &mut exported).await;
			if !listed_first {
				assert!(end.is_none(), "{case}: an ended video alone is no failure: {end:?}");
				new = Some(list());
				end = drain_until_idle(&mut exporter, &mut exported).await;
			}
			assert!(end.is_none(), "{case}: {end:?}");

			catalog.modify(None).unwrap().video.renditions.remove("old");
			// More than a group is already there when the export next reads.
			for track in new.iter_mut().chain(&mut siblings) {
				track.write(frame(100, &[0, 0, 0, 1, 0x65], true)).unwrap();
				track.write(frame(133, &[0, 0, 0, 1, 0x41], false)).unwrap();
				track.write(frame(166, &[0, 0, 0, 1, 0x65], true)).unwrap();
			}
			if next == Next::Hevc {
				let end = drain_until_idle(&mut exporter, &mut exported).await;
				assert!(
					matches!(
						&end,
						Some(Err(crate::Error::Flv(super::Error::CodecChanged(name)))) if name == "old"
					),
					"{case}: {end:?}"
				);
				continue;
			}
			audio.write(frame(200, &[0xbe, 0xef], true)).unwrap();
			for track in new.into_iter().chain(siblings) {
				let _finished = track.finish().unwrap();
			}
			let _finished = audio.finish().unwrap();
			catalog.finish().unwrap();
			let end = drain_until_idle(&mut exporter, &mut exported).await;
			assert!(matches!(end, Some(Ok(()))), "{case}: {end:?}");

			let tags = parse_tags(&exported);
			let audio = (tags.iter())
				.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
				.count();
			assert_eq!(audio, 2, "{case}");
			let video: Vec<_> = (tags.iter())
				.filter(|t| t.tag_type == super::TAG_VIDEO)
				.map(|t| match t.body[1] {
					super::AVC_SEQUENCE_HEADER => format!("config {:#x}", t.body[5 + 3]),
					_ => (i64::from(t.timestamp) + i64::from(super::read_i24(&t.body[2..5]))).to_string(),
				})
				.collect();
			let expected: &[&str] = match next {
				Next::Avc => &["config 0x1e", "0", "config 0x1f", "100", "133", "166"],
				_ => &["config 0x1e", "0"],
			};
			assert_eq!(video, expected, "{case}");
		}
	}
}

/// While a sibling is read to see whether it continues a video that ended, the ended video is still
/// what the export follows: a move of its own rendition is taken, a failure of the last other track
/// is the export's, and the sibling's own failure costs nothing.
#[tokio::test(start_paused = true)]
async fn a_rendition_on_trial_leaves_the_export_alone() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};
	use hang::catalog::{AAC, AudioConfig, Container};

	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Then {
		Moved,
		AudioFails,
		SiblingBroken,
	}

	for then in [Then::Moved, Then::AudioFails, Then::SiblingBroken] {
		let mut moving = Moving::new();
		let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		audio_config.container = Container::Legacy;
		audio_config.description = Some(Bytes::from_static(&ASC));
		let live = moving.routes[0].broadcast().clone();
		let track = live.create_track("audio", timed()).unwrap();
		let legacy = crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
		let mut audio = crate::container::Producer::new(track, legacy);
		let broken = live.create_track("broken", timed()).unwrap();
		{
			let mut catalog = moving.catalog.modify(None).unwrap();
			(catalog.audio.renditions).insert("audio".to_string(), audio_config);
			let track = if then == Then::SiblingBroken { "broken" } else { "b" };
			(catalog.video.renditions).insert("sibling".to_string(), Moving::config(track, None, SPS));
			// The export picks the larger one.
			let main = catalog.video.renditions.get_mut(Moving::RENDITION).unwrap();
			(main.coded_width, main.coded_height) = (Some(640), Some(480));
		}
		moving.a.write(marked_frame(0, 1)).unwrap();
		audio.write(marked_frame(0, 9)).unwrap();

		let mut exporter = open_export(moving.source().await)
			.await
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
			.with_replay();
		let mut exported = Vec::new();
		assert!(
			drain_until_idle(&mut exporter, &mut exported).await.is_none(),
			"{then:?}"
		);
		let _finished = moving.a.finish().unwrap();
		let end = drain_until_idle(&mut exporter, &mut exported).await;
		assert!(end.is_none(), "{then:?}: the sibling has sent nothing yet: {end:?}");

		let expected: &[u8] = match then {
			Then::Moved => {
				let config = Moving::config("a", Some("other"), SPS);
				let mut catalog = moving.catalog.modify(None).unwrap();
				(catalog.video.renditions).insert(Moving::RENDITION.to_string(), config);
				drop(catalog);
				assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
				moving.other.write(marked_frame(30, 3)).unwrap();
				let _finished = moving.other.finish().unwrap();
				&[1, 9, 3, 9]
			}
			Then::AudioFails => {
				drop(audio);
				let end = drain_until_idle(&mut exporter, &mut exported).await;
				assert!(matches!(end, Some(Err(_))), "nothing else reads: {end:?}");
				continue;
			}
			Then::SiblingBroken => {
				// A timestamp cut short, so the container cannot be parsed.
				let frame =
					moq_net::frame::Frame::new(moq_net::Timestamp::from_secs(1).unwrap(), Bytes::from_static(&[0xff]));
				broken.append_group(frame).unwrap().finish().unwrap();
				&[1, 9, 9]
			}
		};
		let end = drain_until_idle(&mut exporter, &mut exported).await;
		assert!(end.is_none(), "{then:?}: {end:?}");
		audio.write(marked_frame(60, 9)).unwrap();
		let _finished = audio.finish().unwrap();
		let _finished = moving.b.finish().unwrap();
		moving.catalog.finish().unwrap();
		let end = drain_until_idle(&mut exporter, &mut exported).await;
		assert!(matches!(end, Some(Ok(()))), "{then:?}: {end:?}");
		assert_eq!(marks(&exported), expected, "{then:?}");
	}
}

/// A video replacement that declares a reorder depth deepens the shift before its first DTS, so
/// a group presenting from just past zero still decodes at or after it.
#[tokio::test(start_paused = true)]
async fn a_replacement_declaring_reorder_raises_the_shift() {
	// Its leading frames fit a millisecond apart above the old track's last tag.
	assert_eq!(
		replace_declaring(&[0], &[1, 5, 3]).await,
		[(0, 0), (1, 3), (2, 7), (3, 5)]
	);
	// Presenting within the depth of the old track's last tag, the least spacing of its frames
	// held, two milliseconds, would decode at that tag: the step narrows so the track's DTS never
	// rewinds.
	assert_eq!(
		replace_declaring(&[0, 40], &[41, 45, 43]).await,
		[(0, 0), (40, 40), (41, 43), (42, 47), (43, 45)]
	);
}

/// The `(DTS, PTS)` of every AVC tag of a video track presenting at `old` (ms, one group in decode
/// order), replaced by one declaring a reorder depth of 2 presenting at `frames`.
async fn replace_declaring(old: &[u64], frames: &[u64]) -> Vec<(u32, i64)> {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut video_config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	video_config.container = Container::Legacy;
	video_config.description = Some(Bytes::from(avcc()));
	let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	audio_config.container = Container::Legacy;
	audio_config.description = Some(Bytes::from_static(&ASC));

	let legacy = || crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);
	let add_video =
		|producer: &mut moq_net::broadcast::Producer, catalog: &mut crate::catalog::Producer, config: &VideoConfig| {
			let track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
			catalog
				.modify(None)
				.unwrap()
				.video
				.renditions
				.insert(track.name().to_string(), config.clone());
			crate::container::Producer::new(track, legacy())
		};
	let mut video = add_video(&mut producer, &mut catalog, &video_config);
	let audio_track = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();
	let mut audio = crate::container::Producer::new(audio_track, legacy());
	let frame = |ms: u64, payload: &'static [u8], keyframe| crate::container::Frame {
		timestamp: Timestamp::from_millis(ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(payload),
		keyframe,
	};
	for (index, &ms) in old.iter().enumerate() {
		let payload: &'static [u8] = if index == 0 {
			&[0, 0, 0, 1, 0x65]
		} else {
			&[0, 0, 0, 1, 0x41]
		};
		video.write(frame(ms, payload, index == 0)).unwrap();
	}
	audio.write(frame(0, &[0xde, 0xad], true)).unwrap();
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(audio.name().to_string(), audio_config);

	let mut exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_replay();
	let mut exported = Vec::new();
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());

	drop(video);
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
	video_config.reorder = Some(2);
	let mut replacement = add_video(&mut producer, &mut catalog, &video_config);
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
	for (index, &ms) in frames.iter().enumerate() {
		let keyframe = index == 0;
		let payload: &'static [u8] = if keyframe {
			&[0, 0, 0, 1, 0x65]
		} else {
			&[0, 0, 0, 1, 0x41]
		};
		replacement.write(frame(ms, payload, keyframe)).unwrap();
	}
	let _finished = replacement.finish().unwrap();
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();

	let end = drain_until_idle(&mut exporter, &mut exported).await;
	assert!(matches!(end, Some(Ok(()))), "{end:?}");
	parse_tags(&exported)
		.iter()
		.filter(|tag| tag.tag_type == super::TAG_VIDEO && tag.body[1] == super::AVC_NALU)
		.map(|tag| {
			let pts = i64::from(tag.timestamp) + i64::from(super::read_i24(&tag.body[2..5]));
			(tag.timestamp, pts)
		})
		.collect()
}

/// An audio-only export binds the best-ranked of two listed renditions. When that one fails it
/// continues on the other with no catalog update, reading it from the poll that continues the
/// failed track: nothing else would wake the export for its first frames.
#[tokio::test(start_paused = true)]
async fn a_continued_track_wakes_the_export() {
	use std::future::Future;

	use hang::catalog::{AAC, AudioConfig, Container};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut add = |name: &str, bitrate: u64| {
		let track = producer.create_track(name, timed()).unwrap();
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.container = Container::Legacy;
		config.description = Some(Bytes::from_static(&ASC));
		config.bitrate = Some(bitrate);
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(name.to_string(), config);
		crate::container::Producer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data))
	};
	// Named so the name order alone would bind the other one.
	let mut low = add("a.aac", 64_000);
	let mut high = add("b.aac", 128_000);
	let frame = |timestamp_ms: u64, payload: &'static [u8]| crate::container::Frame {
		timestamp: Timestamp::from_millis(timestamp_ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(payload),
		keyframe: true,
	};
	high.write(frame(0, &[0xde, 0xad])).unwrap();
	low.write(frame(0, &[0x10, 0x01])).unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await)
		.await
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_replay();
	let mut exported = Vec::new();
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());

	let woken = std::sync::Arc::new(crate::container::test_util::Woken::default());
	let waker = std::task::Waker::from(woken.clone());
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = Box::pin(exporter.next());
	assert!(next.as_mut().poll(&mut cx).is_pending());
	drop(high);
	assert!(woken.take(), "the failure woke the export");
	assert!(next.as_mut().poll(&mut cx).is_pending());
	low.write(frame(200, &[0xbe, 0xef])).unwrap();
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(woken.take(), "the continued rendition's frames woke the export");
	drop(next);

	let _finished = low.finish().unwrap();
	catalog.finish().unwrap();
	let end = drain_until_idle(&mut exporter, &mut exported).await;
	assert!(matches!(end, Some(Ok(()))), "{end:?}");
	let tags = parse_tags(&exported);
	let audio: Vec<&[u8]> = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
		.map(|t| &t.body[2..])
		.collect();
	assert_eq!(audio, [&[0xde, 0xad][..], &[0xbe, 0xef]]);
}

/// A video that fails before supplying its codec configuration leaves the header to the audio,
/// which plays on without it, and no replacement can add the video the header left out.
#[tokio::test(start_paused = true)]
async fn a_track_failing_before_its_config_leaves_the_header_to_the_rest() {
	use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let legacy = || crate::catalog::hang::Wire::legacy(crate::container::Kind::Data);

	let video = producer.create_track(producer.unique_name(".avc3"), timed()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: true,
	});
	config.container = Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(video.name().to_string(), config);
	let video = crate::container::Producer::new(video, legacy());

	let audio = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.container = Container::Legacy;
	config.description = Some(Bytes::from_static(&ASC));
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(audio.name().to_string(), config);
	let mut audio = crate::container::Producer::new(audio, legacy());
	let frame = |timestamp_ms: u64| crate::container::Frame {
		timestamp: Timestamp::from_millis(timestamp_ms).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from_static(&[0xde, 0xad]),
		keyframe: true,
	};
	audio.write(frame(0)).unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await).await;
	let mut exported = Vec::new();
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());
	assert!(exported.is_empty(), "the header waits on the video's config");

	drop(video);
	audio.write(frame(20)).unwrap();
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());

	// The header declared no video, so a compatible replacement can't add it.
	let replacement = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	config.container = Container::Legacy;
	config.description = Some(Bytes::from(avcc()));
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(replacement.name().to_string(), config);
	let mut replacement = crate::container::Producer::new(replacement, legacy());
	replacement
		.write(crate::container::Frame {
			timestamp: Timestamp::from_millis(40).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
			keyframe: true,
		})
		.unwrap();
	assert!(drain_until_idle(&mut exporter, &mut exported).await.is_none());

	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	let end = drain_until_idle(&mut exporter, &mut exported).await;
	assert!(matches!(end, Some(Ok(()))), "{end:?}");
	assert_eq!(exported[4], 0x04, "the header declares only audio");
	let tags = parse_tags(&exported);
	let audio = tags
		.iter()
		.filter(|t| t.tag_type == super::TAG_AUDIO && t.body[1] == super::AAC_RAW)
		.count();
	assert_eq!(audio, 2, "the audio went out");
	assert!(
		tags.iter().all(|t| t.tag_type != super::TAG_VIDEO),
		"no video was declared"
	);
}

/// A backlog the source already holds, as after the sink stalls, goes out a frame at a time
/// as each falls due, rather than being read into the export whole first.
#[tokio::test(start_paused = true)]
async fn a_backlog_stays_in_the_source_until_due() {
	use crate::container::test_util::{Live, raw_frame};
	use hang::catalog::{AAC, AudioConfig};
	for delay in [std::time::Duration::ZERO, std::time::Duration::from_millis(100)] {
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		let mut live = Live::audio(config);
		let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay));
		export.next().await.unwrap().unwrap();
		live.track.write(raw_frame(0, b"first", true)).unwrap();
		export.next().await.unwrap().unwrap();
		for index in 1..=50 {
			tokio::time::advance(std::time::Duration::from_millis(20)).await;
			live.track.write(raw_frame(index * 20_000, b"backlog", false)).unwrap();
		}
		for _ in 1..=50 {
			let tag = export.next().await.unwrap().unwrap();
			assert!(tag.windows(7).any(|part| part == b"backlog"));
			assert!(
				export.buffered() <= 1,
				"{delay:?}: {} frames buffered",
				export.buffered()
			);
		}
	}
}

/// A joiner reads the retained group to its live edge to anchor the clock, then holds no
/// more than the delay of it.
#[tokio::test(start_paused = true)]
async fn a_retained_group_trims_to_the_delay() {
	use crate::container::test_util::{Live, raw_frame};
	use hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	for index in 0..50 {
		live.track
			.write(raw_frame(index * 20_000, b"retained", index == 0))
			.unwrap();
		tokio::time::advance(std::time::Duration::from_millis(20)).await;
	}
	let delay = std::time::Duration::from_millis(100);
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay));
	export.next().await.unwrap().unwrap();
	export.next().await.unwrap().unwrap();
	// What is left spans no more than the delay: five 20 ms frames.
	assert!(export.buffered() <= 5, "{} frames buffered", export.buffered());
}

/// A frame waiting to go out counts the config record it was read under against the track's byte
/// budget.
#[tokio::test(start_paused = true)]
async fn waiting_frames_are_charged_their_config_records() {
	use crate::container::record_test::{LARGE_SPS, changing_records};
	for reorder in [Some(0), None] {
		let live = changing_records(reorder);
		let mut export = open_export(live.source().await).await.with_delay(
			crate::container::Delay::default()
				.with_min(Duration::from_secs(1))
				.with_max(Duration::from_secs(1)),
		);
		let mut most = 0;
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			chunk.unwrap().unwrap();
			most = most.max(export.buffered());
		}
		most = most.max(export.buffered());
		let held = most * LARGE_SPS;
		let budget = crate::jitter::MAX_BYTES;
		assert!(held <= budget + LARGE_SPS, "{reorder:?}: {held} bytes held");
		assert!(held >= budget / 2, "{reorder:?}: {held} bytes held");
	}
}

/// Video that never arrives holds the audio back only until the audio fills the buffer, which then
/// goes out as more is read.
#[tokio::test(start_paused = true)]
async fn a_stalled_track_holds_no_more_than_the_buffer() {
	let late = LateVideo::new().await;
	let budget = 16 * 1024;
	let mut export = Export::new(late.source(), late.catalog_stream().await)
		.with_delay(from_start())
		.with_max_bytes(budget);
	let seen = late_video(&mut export, &late, &[]).await;
	let (written, held) = (seen[0].len(), export.buffered());
	assert!(written > 0, "the audio went out");
	assert!(held * LateVideo::AUDIO.len() < budget, "{held} frames held");
	assert_eq!(
		(written + held) as u64,
		LateVideo::SECONDS * LateVideo::AUDIO_RATE,
		"none dropped"
	);
	assert!(seen[0].is_sorted());
}

fn measure_flv_frames_and_update(
	count: usize,
	name_len: usize,
	frames: usize,
) -> (crate::allocation::Usage, crate::allocation::Usage) {
	use crate::catalog::hang::Wire;
	use crate::container::{Frame, Kind};
	use hang::catalog::{AAC, AudioConfig};
	use moq_net::Timestamp;

	let rt = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap();

	let (mut export, catalog_snapshot, _keep) = rt.block_on(async {
		let (origin, driver) = moq_net::origin::Producer::new(Default::default());
		let driver = tokio::spawn(moq_net::clock::run(driver));
		let route = origin
			.route("alloc-test", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let mut catalog = crate::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let stream = catalog.consume().unwrap();
		let reserved = catalog.reserve();
		let pad = "n".repeat(name_len - 5);
		let mut tracks = Vec::with_capacity(count);
		for index in 0..count {
			let info = catalog.track_info(hang::catalog::PRIORITY.audio);
			let track = route
				.broadcast()
				.create_track(format!("{pad}{index:05}"), info)
				.unwrap();
			let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
			config.description = Some(Bytes::from_static(&[0x12, 0x10]));
			tracks.push(reserved.audio(track, Wire::legacy(Kind::Audio), config).unwrap());
		}
		drop(reserved);
		for index in 0..frames {
			for track in &mut tracks {
				let timestamp = Timestamp::from_millis(index as u64 * 20).unwrap();
				let frame = Frame::new(timestamp, Bytes::from_static(b"audio-frame"));
				track.write(frame.with_keyframe(index == 0)).unwrap();
			}
		}
		let snapshot = catalog.snapshot();
		let ended: Vec<_> = tracks.into_iter().map(|track| track.finish().unwrap()).collect();
		catalog.finish().unwrap();
		route.announce().unwrap();
		let resolved = origin.consume().request("alloc-test", None).await.unwrap();
		let source = crate::Source::new(origin.consume(), resolved);
		let mut export = Export::new(source, stream).with_multitrack(count > 1);
		// Emit the FLV header + sequence headers before measuring per-frame and update heap traffic.
		let header = export.next().await.unwrap().expect("FLV header");
		assert!(header.starts_with(b"FLV"));
		(export, snapshot, (ended, catalog, route, origin, driver))
	});

	let ((), update_usage) = crate::allocation::measure(|| {
		let _runtime = rt.enter();
		export.update_catalog_for_test(catalog_snapshot).unwrap();
	});

	let (emitted, frame_usage) = crate::allocation::measure(|| {
		rt.block_on(async {
			let mut tags = 0usize;
			while export.next().await.unwrap().is_some() {
				tags += 1;
			}
			tags
		})
	});
	assert_eq!(emitted, count * frames);
	_keep.4.abort();
	(frame_usage, update_usage)
}

#[test]
fn flv_update_and_frame_allocations_do_not_grow_with_rendition_name_length() {
	// Measure the marginal cost of extra frames so one-time catalog close/update
	// deserialization cancels out, and measure `update_catalog` directly to verify it
	// moves the catalog instead of cloning it.
	let marginal_frames = |count: usize, name_len: usize, extra_frames: usize| {
		let (base, update) = measure_flv_frames_and_update(count, name_len, 1);
		let (more, _) = measure_flv_frames_and_update(count, name_len, 1 + extra_frames);
		(more.allocated.saturating_sub(base.allocated), update.allocated)
	};

	let (short_frames, short_update) = marginal_frames(1, 16, 32);
	let (long_frames, long_update) = marginal_frames(1, 900_000, 32);
	assert!(
		long_frames <= short_frames + 16 * 1024,
		"single-track FLV 900 KiB name marginal cost {long_frames} B vs {short_frames} B baseline for frames",
	);
	assert!(
		long_update <= short_update + 16 * 1024,
		"single-track FLV 900 KiB name allocated {long_update} B vs {short_update} B baseline for catalog update",
	);

	let (short_multi_frames, short_multi_update) = marginal_frames(32, 16, 4);
	let (long_multi_frames, long_multi_update) = marginal_frames(32, 25_000, 4);
	assert!(
		long_multi_frames <= short_multi_frames + 64 * 1024,
		"multi-track FLV 32x25 KiB names marginal cost {long_multi_frames} B vs {short_multi_frames} B baseline for frames",
	);
	assert!(
		long_multi_update <= short_multi_update + 64 * 1024,
		"multi-track FLV 32x25 KiB names allocated {long_multi_update} B vs {short_multi_update} B baseline for catalog update",
	);
}

#[tokio::test(start_paused = true)]
async fn flv_prunes_unreferenced_interned_names_on_catalog_update() {
	use crate::container::test_util::Live;
	use hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let live = Live::audio(config);
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	let name = live.track.name().to_string();
	export.update_catalog_for_test(live.catalog.snapshot()).unwrap();
	assert!(export.has_interned_name(&name));

	export.update_catalog_for_test(hang::Catalog::default()).unwrap();
	assert!(
		!export.has_interned_name(&name),
		"unreferenced name should be pruned from the interning table"
	);
}
