//! Tests for the MKV/WebM importer.
//!
//! These tests synthesize small WebM files via webm-iterable's writer (no external
//! tooling required) and feed them through [`crate::container::mkv::Import`], then assert that
//! the resulting catalog and frame stream are well-formed.

pub(crate) use crate::test_support::mkv_import::*;

use hang::catalog::{AudioCodec, Container, VideoCodec};
use webm_iterable::matroska_spec::{Master, MatroskaSpec};

fn track_entry_audio_flac(number: u64, sample_rate: u32, channels: u32) -> MatroskaSpec {
	// A_FLAC CodecPrivate is the FLAC header: the `fLaC` marker plus the STREAMINFO
	// metadata block. Reuse the codec helper so the bytes match what the importer parses.
	let private = crate::codec::flac::Config {
		min_block_size: 4096,
		max_block_size: 4096,
		min_frame_size: 0,
		max_frame_size: 0,
		sample_rate,
		channel_count: channels,
		bits_per_sample: 16,
		total_samples: 0,
		md5: [0; 16],
	}
	.description()
	.to_vec();

	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(number),
		MatroskaSpec::TrackUID(number),
		MatroskaSpec::TrackType(2),
		MatroskaSpec::CodecID("A_FLAC".to_string()),
		MatroskaSpec::CodecPrivate(private),
		MatroskaSpec::Audio(Master::Full(vec![
			MatroskaSpec::SamplingFrequency(sample_rate as f64),
			MatroskaSpec::Channels(channels as u64),
		])),
	]))
}

#[test]
fn numeric_range_validates_fields_without_overriding_codec_config() {
	use crate::codec::h264;
	use MatroskaSpec::*;
	use bytes::Bytes;

	let avcc = h264::build_avcc(
		&[Bytes::from_static(h264::fixtures::SPS_IPB)],
		&[Bytes::from_static(h264::fixtures::PPS)],
	)
	.unwrap();
	let video = TrackEntry(Master::Full(vec![
		TrackNumber(2),
		TrackType(1),
		CodecID("V_MPEG4/ISO/AVC".into()),
		CodecPrivate(avcc.to_vec()),
		Video(Master::Full(vec![PixelWidth(1920), PixelHeight(1080)])),
	]));
	let aac = TrackEntry(Master::Full(vec![
		TrackNumber(2),
		TrackType(2),
		CodecID("A_AAC".into()),
		CodecPrivate(vec![0x11, 0x90]),
		Audio(Master::Full(vec![])),
	]));
	for (track, is_video) in [
		(video, true),
		(track_entry_audio_opus(2, 48_000.0, 2), false),
		(track_entry_audio_flac(2, 48_000, 2), false),
		(aac, false),
	] {
		let cases = if is_video {
			vec![
				(vec![PixelWidth(1920), PixelHeight(1080)], None),
				(vec![PixelWidth(u64::MAX), PixelHeight(1080)], Some("PixelWidth")),
				(vec![PixelWidth(1920), PixelHeight(u64::MAX)], Some("PixelHeight")),
			]
		} else {
			vec![
				(vec![SamplingFrequency(44_100.0), Channels(6)], None),
				(
					vec![SamplingFrequency(f64::INFINITY), Channels(2)],
					Some("SamplingFrequency"),
				),
				(vec![SamplingFrequency(48_000.0), Channels(u64::MAX)], Some("Channels")),
			]
		};
		for (fields, error) in cases {
			let mut track = track.clone();
			let TrackEntry(Master::Full(children)) = &mut track else {
				unreachable!()
			};
			for child in children {
				if let Video(Master::Full(value)) | Audio(Master::Full(value)) = child {
					*value = fields.clone();
				}
			}
			if let Some(field) = error {
				assert_out_of_range(track, field);
				continue;
			}
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(vec![track])
				.segment_end()
				.build();
			let catalog = run(&data);
			if is_video {
				let video = catalog.video.renditions.values().next().unwrap();
				assert_eq!((video.coded_width, video.coded_height), (Some(64), Some(64)));
			} else {
				let audio = catalog.audio.renditions.values().next().unwrap();
				assert_eq!((audio.sample_rate, audio.channel_count), (48_000, 2));
			}
		}
	}
}

#[test]
fn codec_private_resolves_display_aspect() {
	use crate::codec::{h264, h265};
	use bytes::Bytes;
	for (avc, hevc, expected) in [
		(h264::fixtures::SPS_IPB, h265::fixtures::SPS_NVENC, (None, None)),
		(
			h264::fixtures::SPS_ANAMORPHIC,
			h265::fixtures::SPS_ANAMORPHIC,
			(Some(16), Some(9)),
		),
	] {
		let avcc = h264::build_avcc(&[Bytes::from_static(avc)], &[Bytes::from_static(h264::fixtures::PPS)]).unwrap();
		let hvcc = h265::build_hvcc(
			&[Bytes::from_static(h265::fixtures::VPS)],
			&[Bytes::from_static(hevc)],
			&[Bytes::from_static(h265::fixtures::PPS)],
		)
		.unwrap();
		for (codec_id, private) in [("V_MPEG4/ISO/AVC", avcc), ("V_MPEGH/ISO/HEVC", hvcc)] {
			let (width, height) = match expected {
				(None, None) if codec_id == "V_MPEG4/ISO/AVC" => (64, 64),
				(None, None) => (1280, 720),
				_ => (1440, 1080),
			};
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(vec![MatroskaSpec::TrackEntry(Master::Full(vec![
					MatroskaSpec::TrackNumber(1),
					MatroskaSpec::TrackUID(1),
					MatroskaSpec::TrackType(1),
					MatroskaSpec::CodecID(codec_id.into()),
					MatroskaSpec::CodecPrivate(private.to_vec()),
					MatroskaSpec::Video(Master::Full(vec![
						MatroskaSpec::PixelWidth(width),
						MatroskaSpec::PixelHeight(height),
					])),
				]))])
				.segment_end()
				.build();
			let catalog = run(&data);
			let config = catalog.video.renditions.values().next().unwrap();
			assert_eq!(
				(config.display_aspect_width, config.display_aspect_height),
				expected,
				"{codec_id}"
			);
		}
	}
}

#[test]
#[tracing_test::traced_test]
fn container_aspect_matroska_keeps_sps() {
	use crate::codec::{h264, h265};
	use bytes::Bytes;
	let avcc = h264::build_avcc(
		&[Bytes::from_static(h264::fixtures::SPS_ANAMORPHIC)],
		&[Bytes::from_static(h264::fixtures::PPS)],
	)
	.unwrap();
	let hvcc = h265::build_hvcc(
		&[Bytes::from_static(h265::fixtures::VPS)],
		&[Bytes::from_static(h265::fixtures::SPS_ANAMORPHIC)],
		&[Bytes::from_static(h265::fixtures::PPS)],
	)
	.unwrap();
	for (codec, private) in [("V_MPEG4/ISO/AVC", avcc), ("V_MPEGH/ISO/HEVC", hvcc)] {
		let catalog = run(&aspect_file(
			codec,
			Some(private.to_vec()),
			vec![MatroskaSpec::DisplayWidth(1080), MatroskaSpec::DisplayHeight(1080)],
		));
		let config = catalog.video.renditions.values().next().unwrap();
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(Some(16), Some(9))
		);
	}
	logs_assert(|lines| {
		let conflicts = lines
			.iter()
			.filter(|line| line.contains("display aspect disagrees") && line.contains("Matroska"))
			.count();
		if conflicts == 2 {
			Ok(())
		} else {
			Err(format!("expected two SPS conflicts, got {conflicts}"))
		}
	});
}

#[test]
fn test_flac_catalog() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_flac(1, 48000, 2)])
		.cluster(0, || vec![simple_block(1, 0, true, b"flac-frame-0")])
		.segment_end()
		.build();

	let catalog = run(&data);
	assert_eq!(catalog.audio.renditions.len(), 1);

	let a = catalog.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Flac));
	assert_eq!(a.sample_rate, 48000);
	assert_eq!(a.channel_count, 2);
	assert!(matches!(a.container, Container::Legacy));
	// The description is the WebCodecs FLAC config: the `fLaC` marker + STREAMINFO.
	let desc = a.description.as_ref().expect("flac description");
	assert_eq!(&desc[..4], b"fLaC");
}

/// A BlockDuration arrives after its Block's frame went out, so it still ends a track whose last
/// group never filled.
#[test]
fn a_trailing_block_duration_ends_the_track() {
	let _clock = crate::clock::mock();
	let end = |after: Vec<MatroskaSpec>| {
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![track_entry_audio_flac(1, 48000, 2)])
			.cluster(0, || {
				vec![
					block_group(1, 0, b"flac-frame-0", vec![], vec![MatroskaSpec::BlockDuration(20)]),
					block_group(1, 20, b"flac-frame-1", vec![], after.clone()),
				]
			})
			.segment_end()
			.build();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = super::Import::new(broadcast, catalog.reserve());
		import.decode(&data).unwrap();
		drop(import.finish().unwrap());
		let audio = catalog.snapshot().audio.renditions;
		audio
			.into_values()
			.next()
			.map(|config| config.end.unwrap() - config.start.unwrap())
	};
	assert_eq!(end(vec![MatroskaSpec::BlockDuration(25)]), Some(45));
	assert_eq!(end(vec![]), None, "nothing says where it ends");
}

/// The catalog is first published at the first block, carrying the clock that block anchors,
/// rather than at the Tracks element on a provisional clock a copy-once reader would keep.
#[tokio::test(start_paused = true)]
async fn first_catalog_carries_the_anchored_clock() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![
			track_entry_video_vp9(1, 16, 16),
			track_entry_audio_opus(2, 48_000.0, 2),
		])
		.cluster(3_600_000, || {
			vec![simple_block(2, 0, true, b"a0"), simple_block(1, 0, true, b"k0")]
		})
		.segment_end()
		.build();
	// The writer sizes the Segment at its end, so split at the Cluster's element ID.
	const CLUSTER_ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
	let split = data.windows(4).position(|w| w == CLUSTER_ID).expect("a cluster");
	let (header, cluster) = data.split_at(split);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let provisional = catalog.snapshot().sync.clock.expect("a clock");
	let mut clocks = crate::container::test_util::Clocks::subscribe(&consumer).await;
	let mut mkv = crate::container::mkv::Import::new(broadcast, catalog.reserve());

	mkv.decode(header).unwrap();
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.video.renditions.len(), 1, "the VP9 rendition was read");
	let audio: Vec<_> = snapshot.audio.renditions.values().collect();
	assert!(
		matches!(audio.as_slice(), [rendition] if matches!(rendition.codec, AudioCodec::Opus)),
		"the Opus rendition was read: {audio:?}"
	);
	assert_eq!(clocks.drain(), vec![], "the Tracks element alone publishes nothing");

	mkv.decode(cluster).unwrap();
	let anchored = catalog.snapshot().sync.clock.expect("a clock");
	assert_ne!(anchored, provisional, "the first block anchors the clock");
	let published = clocks.drain();
	assert!(!published.is_empty(), "the first block publishes the catalog");
	assert!(published.iter().all(|clock| *clock == Some(anchored)), "{published:?}");

	let _finished = mkv.finish().unwrap();
	assert!(clocks.drain().iter().all(|clock| *clock == Some(anchored)));
}

/// The SPS outranks the Colour element, which still fills what the SPS leaves unsaid: here the
/// static HDR metadata.
#[test]
fn sps_color_outranks_colour_which_fills_its_gaps() {
	use crate::codec::h264::fixtures::{PPS, SPS_BT709};

	let hdr = crate::codec::color::test::hdr10();
	let mut container = crate::codec::color::cicp(9, 16, 9, Some(true)).unwrap();
	container.mastering = hdr.mastering;
	container.content_light = hdr.content_light;
	let colour = super::export::matroska_colour(&container).unwrap();

	let avcc = crate::codec::h264::build_avcc(
		&[bytes::Bytes::from_static(SPS_BT709)],
		&[bytes::Bytes::from_static(PPS)],
	)
	.unwrap();
	let entry = MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(1),
		MatroskaSpec::TrackUID(1),
		MatroskaSpec::TrackType(1),
		MatroskaSpec::CodecID("V_MPEG4/ISO/AVC".to_string()),
		MatroskaSpec::CodecPrivate(avcc.to_vec()),
		MatroskaSpec::Video(Master::Full(vec![
			MatroskaSpec::PixelWidth(64),
			MatroskaSpec::PixelHeight(64),
			colour,
		])),
	]));
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![entry])
		.segment_end()
		.build();

	let catalog = run(&data);
	let color = catalog.video.renditions.values().next().unwrap().color.clone().unwrap();
	assert_eq!(
		(color.primaries, color.transfer, color.matrix, color.range),
		(Some(1), Some(1), Some(1), Some(hang::catalog::ColorRange::Limited))
	);
	assert_eq!(
		(color.mastering, color.content_light),
		(hdr.mastering, hdr.content_light)
	);
}

/// Every catalog colour field survives a Matroska Colour element.
#[test]
fn colour_element_round_trips() {
	let hdr = crate::codec::color::test::hdr10();
	let mut color = crate::codec::color::cicp(9, 18, 9, Some(true)).unwrap();
	color.mastering = hdr.mastering;
	color.content_light = hdr.content_light;
	let MatroskaSpec::Colour(Master::Full(children)) = super::export::matroska_colour(&color).unwrap() else {
		panic!("expected a full Colour element");
	};
	assert_eq!(super::import::matroska_color(&children).unwrap(), Some(color));
	assert_eq!(super::export::matroska_colour(&hang::catalog::Color::default()), None);
}

/// A Colour value with no catalog representation is refused rather than clamped or dropped.
#[test]
fn unrepresentable_colour_is_refused() {
	for child in [
		MatroskaSpec::MaxCLL(70_000),
		MatroskaSpec::MaxFALL(65_536),
		MatroskaSpec::Primaries(300),
		MatroskaSpec::MasteringMetadata(Master::Full(vec![MatroskaSpec::LuminanceMax(f64::NAN)])),
		MatroskaSpec::MasteringMetadata(Master::Full(vec![MatroskaSpec::LuminanceMin(-1.0)])),
		MatroskaSpec::MasteringMetadata(Master::Full(vec![MatroskaSpec::PrimaryRChromaticityX(1.5)])),
	] {
		assert!(super::import::matroska_color(&[child]).is_err());
	}
}

/// A Block too large to hold is refused at its header, but streams when nothing after it matters.
#[tokio::test(start_paused = true)]
async fn an_oversized_held_block_is_refused_before_its_payload() {
	use MatroskaSpec::{BlockDuration, ReferenceBlock};
	let size = crate::container::fmp4::MAX_HELD_BYTES + 1;
	let payload = vec![0xab; size];
	let refused = |before, after| {
		let mut data = vp9_file(vec![block_group(1, 0, &payload, before, after)]);
		// Only the headers arrive.
		let start = data.windows(8).position(|bytes| bytes == [0xab; 8]).unwrap();
		data.truncate(start);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		super::Import::new(broadcast, catalog.reserve()).decode(&data).err()
	};
	for after in [vec![BlockDuration(33)], vec![ReferenceBlock(-33)]] {
		let err = refused(vec![], after);
		assert!(
			matches!(err, Some(crate::Error::Mkv(super::Error::HeldBlockTooLarge(bytes))) if bytes == size as u64),
			"{err:?}"
		);
	}
	// Streamed, so only the frame's own bound applies.
	let err = refused(vec![ReferenceBlock(-33)], vec![BlockDuration(33)]);
	assert!(
		!matches!(err, Some(crate::Error::Mkv(super::Error::HeldBlockTooLarge(_)))),
		"{err:?}"
	);
}

/// An avcC or hvcC track whose first keyframe carries a parameter set in band lands as
/// `avc3`/`hev1`; one whose keyframe doesn't stays `avc1`/`hvc1`. The keyframe decides even when it
/// streams in a byte at a time behind an earlier audio block, and the catalog waits for it: the
/// first one published already lists the video.
#[tokio::test(start_paused = true)]
async fn keyframe_decides_where_parameter_sets_live() {
	use crate::codec::{h264, h265};
	use bytes::Bytes;

	let avcc = h264::build_avcc(
		&[Bytes::from_static(h264::fixtures::SPS_IPB)],
		&[Bytes::from_static(h264::fixtures::PPS)],
	)
	.unwrap();
	let hvcc = h265::build_hvcc(
		&[Bytes::from_static(h265::fixtures::VPS)],
		&[Bytes::from_static(h265::fixtures::SPS_NVENC)],
		&[Bytes::from_static(h265::fixtures::PPS)],
	)
	.unwrap();
	let prefixed = |nals: &[&[u8]]| -> Vec<u8> {
		nals.iter()
			.flat_map(|nal| [&(nal.len() as u32).to_be_bytes()[..], nal].concat())
			.collect()
	};
	let h264_idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
	let h265_idr: &[u8] = &[0x26, 0x01, 0xaf, 0x10];

	for (codec_id, private, sps, idr) in [
		("V_MPEG4/ISO/AVC", avcc, h264::fixtures::SPS_IPB, h264_idr),
		("V_MPEGH/ISO/HEVC", hvcc, h265::fixtures::SPS_NVENC, h265_idr),
	] {
		for in_band in [false, true] {
			let keyframe = match in_band {
				true => prefixed(&[sps, idr]),
				false => prefixed(&[idr]),
			};
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(vec![
					track_entry_audio_opus(1, 48_000.0, 2),
					MatroskaSpec::TrackEntry(Master::Full(vec![
						MatroskaSpec::TrackNumber(2),
						MatroskaSpec::TrackUID(2),
						MatroskaSpec::TrackType(1),
						MatroskaSpec::CodecID(codec_id.into()),
						MatroskaSpec::CodecPrivate(private.to_vec()),
					])),
				])
				.cluster(0, || {
					vec![
						simple_block(1, 0, true, &[0xfc, 0x00]),
						simple_block(2, 0, true, &keyframe),
					]
				})
				.segment_end()
				.build();

			for chunk in [1, data.len()] {
				let mut broadcast = moq_net::broadcast::Info::new().produce();
				let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
				let mut published = crate::catalog::hang::Consumer::<()>::new(
					broadcast.consume().track(hang::Catalog::DEFAULT_NAME).unwrap(),
				);
				let mut mkv = crate::container::mkv::Import::new(broadcast, catalog.reserve());
				let waiter = kio::Waiter::noop();
				let mut first = None;
				for chunk in data.chunks(chunk) {
					mkv.decode(chunk).unwrap();
					if first.is_none()
						&& let std::task::Poll::Ready(snapshot) = published.poll_next(&waiter)
					{
						first = snapshot.unwrap().map(|timed| timed.value);
					}
				}
				let first = first.expect("the keyframe publishes the catalog");
				assert_eq!(
					first.video.renditions.len(),
					1,
					"{codec_id}: the first catalog lists the video"
				);
				let snapshot = catalog.snapshot();
				assert_eq!(snapshot.audio.renditions.len(), 1);
				let config = snapshot
					.video
					.renditions
					.values()
					.next()
					.expect("the keyframe publishes the record");
				let detected = match &config.codec {
					VideoCodec::H264(codec) => codec.in_band,
					VideoCodec::H265(codec) => codec.in_band,
					other => panic!("{other:?}"),
				};
				assert_eq!(detected, in_band, "{codec_id} {}", config.codec);
				assert_eq!(config.description.as_deref(), Some(private.as_ref()));
				let _finished = mkv.finish().unwrap();
			}
		}
	}
}

/// An H.264 video track numbered 1, with B-frames.
fn avc_track() -> MatroskaSpec {
	avc_track_with(crate::codec::h264::fixtures::SPS_IPB)
}

/// An H.264 track whose CodecPrivate carries `sps`.
fn avc_track_with(sps: &'static [u8]) -> MatroskaSpec {
	use crate::codec::h264;
	use bytes::Bytes;
	let avcc = h264::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(h264::fixtures::PPS)]).unwrap();
	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(1),
		MatroskaSpec::TrackUID(1),
		MatroskaSpec::TrackType(1),
		MatroskaSpec::CodecID("V_MPEG4/ISO/AVC".into()),
		MatroskaSpec::CodecPrivate(avcc.to_vec()),
		MatroskaSpec::Video(Master::Full(vec![
			MatroskaSpec::PixelWidth(320),
			MatroskaSpec::PixelHeight(240),
		])),
	]))
}

/// A length-prefixed H.264 access unit whose SEI carries `pairs`, each with its field.
fn captioned_sample(keyframe: bool, pairs: &[(u8, [u8; 2])]) -> Vec<u8> {
	let sei = crate::codec::cea608::sei(pairs);
	let slice: &[u8] = match keyframe {
		true => &[0x65, 0x88, 0x84, 0x21],
		false => &[0x41, 0x9a, 0x02, 0x03],
	};
	let mut out = Vec::new();
	for nal in [&sei[..], slice] {
		out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
		out.extend_from_slice(nal);
	}
	out
}

/// An H.264 MKV track's SEI captions publish as a `cea608` track per channel, the block's bytes
/// streaming in pieces.
#[tokio::test(start_paused = true)]
async fn avc_sei_captions_become_cea608_tracks() {
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![avc_track()])
		.cluster(0, || {
			vec![
				simple_block(
					1,
					0,
					true,
					&captioned_sample(true, &[(0, [0x94, 0x20]), (1, [0x15, 0x20])]),
				),
				simple_block(1, 33, false, &captioned_sample(false, &[(0, [0xc8, 0x49])])),
				simple_block(1, 66, false, &captioned_sample(false, &[(0, [0x94, 0x2f])])),
			]
		})
		.segment_end()
		.build();

	for chunk in [data.len(), 1] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut mkv = crate::container::mkv::Import::new(broadcast, catalog.reserve());
		for piece in data.chunks(chunk) {
			mkv.decode(piece).unwrap();
		}
		let _finished = mkv.finish().unwrap();

		let snapshot = catalog.snapshot();
		let tracks = crate::container::captions::read_cea608(&consumer, &snapshot.text).await;
		assert_eq!(tracks.keys().collect::<Vec<_>>(), ["CC1", "CC3"], "chunk {chunk}");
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
			],
			"chunk {chunk}"
		);
		assert_eq!(tracks["CC3"], [(start, vec![0x15, 0x20])], "chunk {chunk}");
	}
}

/// MKV gives no decode times, so captions whose SPS declares no reorder depth (a field-capable
/// one) wait out the deepest reordering seen. B-frames reordered deeper than the initial bound
/// still publish every caption in presentation order.
#[tokio::test(start_paused = true)]
async fn captions_reordered_deeper_than_the_initial_bound_keep_presentation_order() {
	// Decode order; each block's presentation time and its CC1 pair.
	let blocks: [(i16, [u8; 2]); 5] = [
		(0, [0x94, 0x20]),
		(160, [0x94, 0x2f]),
		(120, [0xc1, 0x20]),
		(80, [0xc8, 0x49]),
		(40, [0xc1, 0xc2]),
	];
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![avc_track_with(crate::codec::h264::fixtures::SPS_FIELD)])
		.cluster(0, || {
			blocks
				.iter()
				.map(|(ms, pair)| simple_block(1, *ms, *ms == 0, &captioned_sample(*ms == 0, &[(0, *pair)])))
				.collect()
		})
		.segment_end()
		.build();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut mkv = crate::container::mkv::Import::new(broadcast, catalog.reserve());
	mkv.decode(&data).unwrap();
	let _finished = mkv.finish().unwrap();

	let snapshot = catalog.snapshot();
	let tracks = crate::container::captions::read_cea608(&consumer, &snapshot.text).await;
	let start = tracks["CC1"][0].0;
	let cc1: Vec<_> = tracks["CC1"]
		.iter()
		.map(|(at, payload)| (at - start, payload.clone()))
		.collect();
	let mut expected: Vec<_> = blocks
		.iter()
		.map(|(ms, pair)| (*ms as u64 * 1_000, pair.to_vec()))
		.collect();
	expected.sort();
	assert_eq!(cc1, expected);
}

/// A truncated `cc_data` SEI between good ones costs only its own captions: every video frame
/// still arrives, and the caption track keeps the good pairs.
#[tokio::test(start_paused = true)]
async fn truncated_cc_data_keeps_media_flowing() {
	let mut bad = captioned_sample(false, &[(0, [0xc1, 0xc2])]);
	crate::codec::cea608::truncate(&mut bad);
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![avc_track()])
		.cluster(0, || {
			vec![
				simple_block(1, 0, true, &captioned_sample(true, &[(0, [0x94, 0x20])])),
				simple_block(1, 33, false, &bad),
				simple_block(1, 66, false, &captioned_sample(false, &[(0, [0xc8, 0x49])])),
			]
		})
		.segment_end()
		.build();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut mkv = crate::container::mkv::Import::new(broadcast, catalog.reserve());
	mkv.decode(&data).unwrap();
	let _finished = mkv.finish().unwrap();

	let snapshot = catalog.snapshot();
	let tracks = crate::container::captions::read_cea608(&consumer, &snapshot.text).await;
	let payloads: Vec<_> = tracks["CC1"].iter().map(|(_, payload)| payload.clone()).collect();
	assert_eq!(payloads, [vec![0x94, 0x20], vec![0xc8, 0x49]]);
	assert_eq!(
		crate::container::captions::count_video_frames(&consumer, &snapshot).await,
		3
	);
}

/// A track that ended is removed from the catalog at its own media time, however fast the file was
/// read.
#[tokio::test(start_paused = true)]
async fn a_removal_is_stamped_at_its_media_time() {
	let mut data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_flac(1, 48_000, 2)]);
	for second in 0..60 {
		data = data.cluster(second * 1_000, || vec![simple_block(1, 0, true, b"flac")]);
	}
	let data = data.segment_end().build();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());
	import.decode(&data).unwrap();
	drop(import.finish().unwrap());

	let snapshots = crate::container::test_util::snapshots(&consumer).await;
	assert_eq!(snapshots.last(), Some(&(59_001, 0)), "{snapshots:?}");
}
