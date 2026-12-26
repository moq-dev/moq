//! Tests for the FLV demuxer.

pub(crate) use crate::test_support::flv_import::*;
use hang::catalog::{AudioCodec, VideoCodec};

use super::Import;

/// An avcC whose keyframes repeat the SPS in band lands as `avc3`; one whose keyframes don't stays
/// `avc1`. The record holds the catalog until the keyframe, even past an earlier audio frame.
#[tokio::test(start_paused = true)]
async fn avc_keyframe_decides_where_parameter_sets_live() {
	let idr = [0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
	let mut in_band = vec![0, 0, 0, 4, 0x67, 0x42, 0xc0, 0x1f];
	in_band.extend_from_slice(&idr);

	for (nalus, inline) in [(idr.to_vec(), false), (in_band, true)] {
		let (headers, keyframe) = avc_session(&nalus);
		let mut audio = Vec::new();
		write_tag(
			&mut audio,
			super::TAG_AUDIO,
			0,
			&[super::AAC_AUDIO_TAG_HEADER, super::AAC_RAW, 0xde, 0xad],
		);

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut clocks = crate::container::test_util::Clocks::subscribe(&consumer).await;
		let mut importer = Import::new(broadcast, catalog.reserve());

		importer.decode(&headers).unwrap();
		importer.decode(&audio).unwrap();
		assert_eq!(
			clocks.drain(),
			vec![],
			"the record withholds the catalog until its keyframe"
		);

		importer.decode(&keyframe).unwrap();
		assert!(!clocks.drain().is_empty(), "the keyframe publishes the catalog");
		let _finished = importer.finish().unwrap();

		let snap = catalog.snapshot();
		assert_eq!(snap.audio.renditions.len(), 1);
		let video = snap.video.renditions.values().next().expect("a video rendition");
		let VideoCodec::H264(codec) = &video.codec else {
			panic!("{:?}", video.codec);
		};
		assert_eq!(codec.in_band, inline, "{}", video.codec);
		assert_eq!(video.description.as_deref(), Some(avcc().as_slice()));
	}
}

/// The catalog is first published at the first frame, carrying the clock that frame anchors,
/// rather than at the sequence headers on a provisional clock a copy-once reader would keep.
#[tokio::test(start_paused = true)]
async fn first_catalog_carries_the_anchored_clock() {
	let start_ms = 3_600_000;
	let data = session(true, start_ms, 10);
	let (headers, frames) = data.split_at(session(true, start_ms, 0).len());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let provisional = catalog.snapshot().sync.clock.expect("a clock");
	let mut clocks = crate::container::test_util::Clocks::subscribe(&consumer).await;
	let mut importer = Import::new(broadcast, catalog.reserve());

	importer.decode(headers).unwrap();
	assert_eq!(clocks.drain(), vec![], "the sequence headers alone publish nothing");

	importer.decode(frames).unwrap();
	let anchored = catalog.snapshot().sync.clock.expect("a clock");
	assert_ne!(anchored, provisional, "the first frame anchors the clock");
	let published = clocks.drain();
	assert!(!published.is_empty(), "the first frame publishes the catalog");
	assert!(published.iter().all(|clock| *clock == Some(anchored)), "{published:?}");

	let _finished = importer.finish().unwrap();
	assert!(clocks.drain().iter().all(|clock| *clock == Some(anchored)));
}

#[test]
#[tracing_test::traced_test]
fn script_metadata_drops_warn_once() {
	let _clock = crate::clock::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	let mut data = synth_flv();
	for _ in 0..2 {
		write_tag(
			&mut data,
			super::TAG_SCRIPT,
			0,
			b"\x02\x00\x0aonMetaData\x08\x00\x00\x00\x00\x00\x00\x09",
		);
	}
	import.decode(&data).unwrap();
	assert_eq!(import.dropped_metadata(), 2);
	let _import = import.finish().unwrap();
	assert_eq!(catalog.snapshot().audio.renditions.len(), 1);
	logs_assert(|lines| {
		let warnings = lines
			.iter()
			.filter(|line| line.contains("discarding FLV script metadata"))
			.count();
		if warnings == 1 {
			Ok(())
		} else {
			Err(format!("expected one metadata warning, got {warnings}"))
		}
	});
}

/// A restart that cannot shift onto a shared catalog clock, because another source anchored it
/// behind this one, is a publish failure like a rewind: it refuses all later input.
#[tokio::test(start_paused = true)]
async fn an_unmappable_restart_refuses_later_input() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	catalog
		.timebase()
		.anchor(moq_net::Timestamp::from_secs(1).unwrap())
		.unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());

	importer.decode(&session(true, 3_600_000, 5)).unwrap();
	// The sequence headers and first video frame of a session: a tag header, a 14-byte body, and
	// its trailing size.
	let first_frame = |start_ms| {
		let mut data = session(false, start_ms, 1);
		data.truncate(session(false, start_ms, 0).len() + 11 + 14 + 4);
		data
	};
	let err = importer.decode(&first_frame(0)).unwrap_err();
	assert!(matches!(err, crate::Error::UnmappableTimestamp(_)), "{err:?}");
	let err = importer.decode(&first_frame(3_700_000)).unwrap_err();
	assert!(
		matches!(err, crate::Error::UnmappableTimestamp(_)),
		"refused with the cause: {err:?}"
	);
}

/// An AAC import into a microsecond CMAF track publishes, though no whole count of microseconds
/// holds a packet's 1024/48000 s.
#[tokio::test(start_paused = true)]
async fn aac_imports_to_a_microsecond_cmaf_track() {
	let mut config = hang::catalog::AudioConfig::new(AudioCodec::AAC(hang::catalog::AAC { profile: 2 }), 48_000, 2);
	config.description = Some(bytes::Bytes::copy_from_slice(&ASC_48K));
	let trak = crate::container::fmp4::synthesize_audio_trak(1, 1_000_000, &config).unwrap();
	let trex = mp4_atom::Trex {
		track_id: 1,
		default_sample_description_index: 1,
		..Default::default()
	};
	let init = crate::container::fmp4::encode_init(None, vec![trak], vec![trex]).unwrap();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer =
		Import::new(broadcast, catalog.reserve()).with_container(hang::catalog::Container::Cmaf { init });
	importer
		.decode(&aac_tags_with(&ASC_48K, &[0, 21, 42, 64, 85, 106]))
		.unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let mut published = crate::container::test_util::published(&consumer, &snapshot).await;
	let name = snapshot.audio.renditions.keys().next().unwrap().clone();
	assert_eq!(
		published.remove(&name).unwrap(),
		[0, 21_000, 42_000, 64_000, 85_000, 106_000]
	);
}

/// An AVC tag of one length-prefixed access unit: an SEI carrying `pairs` as A/53 `cc_data`, then
/// a slice.
fn captioned_tag(out: &mut Vec<u8>, ms: u32, keyframe: bool, pairs: &[(u8, [u8; 2])]) {
	let sei = crate::codec::cea608::sei(pairs);
	let slice: &[u8] = match keyframe {
		true => &[0x65, 0x88, 0x84, 0x21],
		false => &[0x41, 0x9a, 0x02, 0x03],
	};
	let frame_type = match keyframe {
		true => super::FRAME_TYPE_KEY,
		false => super::FRAME_TYPE_INTER,
	};
	let mut body = vec![(frame_type << 4) | super::VIDEO_CODEC_AVC, super::AVC_NALU, 0, 0, 0];
	for nal in [&sei[..], slice] {
		body.extend_from_slice(&(nal.len() as u32).to_be_bytes());
		body.extend_from_slice(nal);
	}
	write_tag(out, super::TAG_VIDEO, ms, &body);
}

/// FLV video's SEI captions publish as a `cea608` track per channel, while the video keeps them.
#[tokio::test(start_paused = true)]
async fn avc_sei_captions_become_cea608_tracks() {
	let (mut input, _) = avc_session(&[]);
	captioned_tag(&mut input, 0, true, &[(0, [0x94, 0x20]), (1, [0x15, 0x20])]);
	captioned_tag(&mut input, 33, false, &[(0, [0xc8, 0x49]), (0, [0x80, 0x80])]);
	captioned_tag(&mut input, 66, false, &[(0, [0x94, 0x2f])]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();

	let snapshot = catalog.snapshot();
	let tracks = crate::container::captions::read_cea608(&consumer, &snapshot.text).await;
	assert_eq!(tracks.keys().collect::<Vec<_>>(), ["CC1", "CC3"]);
	let start = tracks["CC1"][0].0;
	let cc1: Vec<_> = tracks["CC1"]
		.iter()
		.map(|(at, payload)| (at - start, payload.clone()))
		.collect();
	assert_eq!(
		cc1,
		[
			(0, vec![0x94, 0x20]),
			(33_000, vec![0xc8, 0x49]),
			(66_000, vec![0x94, 0x2f])
		]
	);
	assert_eq!(tracks["CC3"], [(start, vec![0x15, 0x20])]);
}

/// A truncated `cc_data` SEI between good ones costs only its own captions: every video frame
/// still arrives, and the caption track keeps the good pairs.
#[tokio::test(start_paused = true)]
async fn truncated_cc_data_keeps_media_flowing() {
	let (mut input, _) = avc_session(&[]);
	captioned_tag(&mut input, 0, true, &[(0, [0x94, 0x20])]);
	let mut bad = Vec::new();
	captioned_tag(&mut bad, 33, false, &[(0, [0xc1, 0xc2])]);
	crate::codec::cea608::truncate(&mut bad);
	input.extend_from_slice(&bad);
	captioned_tag(&mut input, 66, false, &[(0, [0xc8, 0x49])]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = Import::new(broadcast, catalog.reserve());
	importer.decode(&input).unwrap();
	let _finished = importer.finish().unwrap();

	let snapshot = catalog.snapshot();
	let tracks = crate::container::captions::read_cea608(&consumer, &snapshot.text).await;
	let payloads: Vec<_> = tracks["CC1"].iter().map(|(_, payload)| payload.clone()).collect();
	assert_eq!(payloads, [vec![0x94, 0x20], vec![0xc8, 0x49]]);
	assert_eq!(
		crate::container::captions::count_video_frames(&consumer, &snapshot).await,
		3
	);
}

/// `onMetaData` ahead of the sequence headers is in the first catalog, which waits for nothing but
/// the first frame.
#[test]
fn metadata_fills_the_first_catalog() {
	let _clock = crate::clock::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut consumer = catalog.consume().unwrap();
	let mut import = Import::new(broadcast, catalog.reserve());
	let mut data = flv_header(0x05);
	write_tag(&mut data, super::TAG_SCRIPT, 0, &metadata_body());
	data.extend_from_slice(&synth_flv()[13..]);
	import.decode(&data).unwrap();
	assert_eq!(import.dropped_metadata(), 0);

	let std::task::Poll::Ready(first) = crate::catalog::Stream::poll_next(&mut consumer, &kio::Waiter::noop()) else {
		panic!("the first keyframe publishes the catalog");
	};
	let first = first.unwrap().unwrap().value;
	let video = first.video.renditions.values().next().unwrap();
	assert_eq!((video.framerate, video.bitrate), (Some(30.0), Some(2_500_000)));
	let audio = first.audio.renditions.values().next().unwrap();
	assert_eq!(audio.bitrate, Some(128_000));
}

/// A sequence header over the parameter set limit ends the import with its error, since no export
/// takes the track, whether it opens the video or replaces a header.
#[tokio::test(start_paused = true)]
async fn a_sequence_header_over_the_parameter_set_limit_refuses_later_input() {
	use crate::codec::annexb::{InBandCodec, test::records};
	use crate::container::record_test::assert_too_large;
	let (headers, _) = avc_session(&[]);
	for (codec, _, over) in records() {
		let mut seq = match codec {
			InBandCodec::H264 => vec![
				(super::FRAME_TYPE_KEY << 4) | super::VIDEO_CODEC_AVC,
				super::AVC_SEQUENCE_HEADER,
				0,
				0,
				0,
			],
			InBandCodec::H265 => {
				let packet = super::VIDEO_EX_HEADER | (super::FRAME_TYPE_KEY << 4) | super::VIDEO_PACKET_SEQUENCE_START;
				[&[packet][..], b"hvc1"].concat()
			}
		};
		seq.extend_from_slice(&over);
		let mut tag = Vec::new();
		write_tag(&mut tag, super::TAG_VIDEO, 0, &seq);
		for opening in [flv_header(0x01), headers.clone()] {
			let mut producer = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
			let mut importer = Import::new(producer, catalog.reserve());
			importer.decode(&opening).unwrap();
			assert_too_large(importer.decode(&tag));
			assert_too_large(importer.decode(&[]));
		}
	}
}
