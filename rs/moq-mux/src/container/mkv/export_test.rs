//! Tests for the MKV/WebM exporter.
//!
//! Round-trip tests: ingest a synthetic WebM via the importer, re-export via the
//! exporter, and assert that the re-exported bytes parse back into the same catalog
//! shape.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

pub(crate) use crate::test_support::mkv_export::*;
use std::io::Cursor;

use bytes::Bytes;
use hang::catalog::{AudioCodec, VideoCodec};
use webm_iterable::WebmIterator;
use webm_iterable::matroska_spec::{Master, MatroskaSpec, SimpleBlock};

use super::Export;
use crate::container::test_util::{IDR, LateVideo, Live, PPS, SPS, raw_frame, video_frame};

#[tokio::test(start_paused = true)]
async fn a_declared_depth_bounds_malformed_video_by_count_and_payload() {
	for backwards in [false, true] {
		for count in [16, 128, 1024] {
			for size in [256, 16_384] {
				let mut live = declared_avc();
				for index in 0..count {
					let mut frame = raw_frame(1_000_000 - if backwards { index } else { 0 }, b"", index == 0);
					let mut bytes = vec![0; size];
					bytes[..4].copy_from_slice(&((size - 4) as u32).to_be_bytes());
					bytes[4] = if index == 0 { 0x65 } else { 0x41 };
					frame.payload = bytes.into();
					live.track.write(frame).unwrap();
				}
				live.track.finish_in_place().unwrap();
				live.catalog.finish().unwrap();
				let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
					.with_fragment_duration(std::time::Duration::ZERO)
					.with_replay();
				export.next().await.unwrap().unwrap();
				let mut refused = false;
				loop {
					match export.next().await {
						Err(err) => {
							assert!(err.to_string().contains("video"), "{err}");
							refused = true;
							break;
						}
						Ok(None) => break,
						Ok(Some(_)) => {}
					}
					assert!(export.held() <= 2, "a depth-two clock");
				}
				assert_eq!(refused, backwards, "count={count} size={size}");
				assert!(export.held() <= 2 && export.buffered() <= 4);
			}
		}
	}
}

/// MKV retains PTS while signed, group-local DTS orders video against audio.
#[tokio::test(start_paused = true)]
async fn declared_reorder_starts_before_zero_and_resets_each_group() {
	let mut live = declared_avc();
	let mut audio = live.add_track("audio", |catalog, name| {
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = hang::catalog::Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	for start in [0, 400_000] {
		for (index, offset) in [0, 160_000, 80_000, 40_000, 120_000, 120_000].into_iter().enumerate() {
			let payload = if index == 0 {
				&b"\x00\x00\x00\x01\x65"[..]
			} else {
				&b"\x00\x00\x00\x01\x41"[..]
			};
			live.track
				.write(raw_frame(start + offset, payload, index == 0))
				.unwrap();
		}
		audio.write(raw_frame(start, b"audio", true)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	let _finished = audio.finish().unwrap();
	live.catalog.finish().unwrap();
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(
			crate::container::Delay::default()
				.with_min(std::time::Duration::from_secs(5))
				.with_max(std::time::Duration::from_secs(5)),
		)
		.with_fragment_duration(std::time::Duration::ZERO)
		.with_replay();
	export.next().await.unwrap().unwrap();
	let mut timestamps = Vec::new();
	while let Some(chunk) = export.next().await.unwrap() {
		let mut cursor = Cursor::new(chunk);
		let mut base = 0;
		for tag in WebmIterator::new(&mut cursor, &[]) {
			match tag.unwrap() {
				MatroskaSpec::Timestamp(timestamp) => base = timestamp as i64,
				MatroskaSpec::SimpleBlock(bytes) => {
					let block = SimpleBlock::try_from(bytes.as_slice()).unwrap();
					timestamps.push(base + i64::from(block.timestamp));
				}
				_ => {}
			}
		}
	}
	assert_eq!(
		timestamps,
		[0, 160, 80, 0, 40, 120, 120, 400, 560, 480, 400, 440, 520, 520]
	);
}

/// A rendition whose catalog declares no reorder, presenting from PTS zero, decodes its leading
/// frames the SPS's reorder delay before zero, so audio at zero orders after them rather than
/// between frames bunched at zero.
#[tokio::test(start_paused = true)]
async fn inferred_reorder_starts_before_zero() {
	let mut live = pyramid_avc(None);
	let mut audio = add_aac(&mut live);
	for (index, timestamp) in [0, 160, 80, 40, 120].into_iter().enumerate() {
		live.track.write(video_frame(timestamp * 1_000, index == 0)).unwrap();
	}
	for timestamp in [0, 40_000] {
		audio.write(raw_frame(timestamp, b"audio", true)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	let _finished = audio.finish().unwrap();
	live.catalog.finish().unwrap();
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(
			crate::container::Delay::default()
				.with_min(std::time::Duration::from_secs(5))
				.with_max(std::time::Duration::from_secs(5)),
		)
		.with_fragment_duration(std::time::Duration::ZERO)
		.with_replay();
	export.next().await.unwrap().unwrap();
	let mut blocks = Vec::new();
	while let Some(chunk) = export.next().await.unwrap() {
		let mut cursor = Cursor::new(chunk);
		let mut base = 0;
		for tag in WebmIterator::new(&mut cursor, &[]) {
			match tag.unwrap() {
				MatroskaSpec::Timestamp(timestamp) => base = timestamp as i64,
				MatroskaSpec::SimpleBlock(bytes) => {
					let block = SimpleBlock::try_from(bytes.as_slice()).unwrap();
					let kind = if block.raw_frame_data() == b"audio" { 'a' } else { 'v' };
					blocks.push((kind, base + i64::from(block.timestamp)));
				}
				_ => {}
			}
		}
	}
	// The SPS's depth of two at 40 ms: the video decodes at -80, -40, 0, 40 and 80 ms.
	assert_eq!(
		blocks,
		[
			('v', 0),
			('v', 160),
			('v', 80),
			('a', 0),
			('v', 40),
			('a', 40),
			('v', 120),
		]
	);
}

/// A FLAC rendition exports as an `A_FLAC` track whose CodecPrivate is the catalog
/// description (the `fLaC` header), which round-trips back through the importer.
#[test]
fn build_flac_audio_track_entry() {
	let description = crate::codec::flac::Config {
		min_block_size: 4096,
		max_block_size: 4096,
		min_frame_size: 0,
		max_frame_size: 0,
		sample_rate: 48_000,
		channel_count: 2,
		bits_per_sample: 16,
		total_samples: 0,
		md5: [0; 16],
	}
	.description();

	let mut config = hang::catalog::AudioConfig::new(AudioCodec::Flac, 48_000, 2);
	config.description = Some(description.clone());

	let entry = super::export::build_audio_track_entry(2, &config).expect("build A_FLAC entry");
	let MatroskaSpec::TrackEntry(Master::Full(children)) = entry else {
		panic!("expected a TrackEntry");
	};

	let codec_id = children
		.iter()
		.find_map(|c| {
			if let MatroskaSpec::CodecID(s) = c {
				Some(s.clone())
			} else {
				None
			}
		})
		.expect("codec id");
	assert_eq!(codec_id, "A_FLAC");

	let private = children
		.iter()
		.find_map(|c| {
			if let MatroskaSpec::CodecPrivate(p) = c {
				Some(p.clone())
			} else {
				None
			}
		})
		.expect("codec private");
	// CodecPrivate is the FLAC header verbatim, ready for the importer to parse.
	assert_eq!(private, description.to_vec());
	crate::codec::flac::Config::parse(&mut private.as_slice()).expect("valid FLAC header");
}

/// The catalog names HE-AAC's output rate; Matroska wants the SBR core's rate as
/// SamplingFrequency and the output as OutputSamplingFrequency.
#[test]
fn build_he_aac_audio_track_entry() {
	// fdkaacenc HE-AAC at 48 kHz stereo: SBR over a 24 kHz LC core.
	let mut config = hang::catalog::AudioConfig::new(AudioCodec::AAC(hang::catalog::AAC { profile: 5 }), 48_000, 2);
	config.description = Some(Bytes::from_static(&[0x2B, 0x11, 0x88, 0x00]));
	assert_eq!(audio_rates(&config), (24_000.0, Some(48_000.0)));

	// HE-AACv2: the same rates over a mono PS core.
	config.codec = AudioCodec::AAC(hang::catalog::AAC { profile: 29 });
	config.description = Some(Bytes::from_static(&[0xEB, 0x09, 0x88, 0x00]));
	assert_eq!(audio_rates(&config), (24_000.0, Some(48_000.0)));

	// AAC-LC 48 kHz stereo plays at its own rate.
	config.codec = AudioCodec::AAC(hang::catalog::AAC { profile: 2 });
	config.description = Some(Bytes::from_static(&[0x11, 0x90]));
	assert_eq!(audio_rates(&config), (48_000.0, None));

	// AAC-LC keeps the catalog's rate without parsing its description (a reserved rate index here).
	config.description = Some(Bytes::from_static(&[0x16, 0x90]));
	assert_eq!(audio_rates(&config), (48_000.0, None));
}

/// The SamplingFrequency and OutputSamplingFrequency of an exported audio track entry.
fn audio_rates(config: &hang::catalog::AudioConfig) -> (f64, Option<f64>) {
	let entry = super::export::build_audio_track_entry(1, config).expect("build audio entry");
	let MatroskaSpec::TrackEntry(Master::Full(children)) = entry else {
		panic!("expected a TrackEntry");
	};
	let audio = children
		.into_iter()
		.find_map(|c| match c {
			MatroskaSpec::Audio(Master::Full(audio)) => Some(audio),
			_ => None,
		})
		.expect("an Audio element");
	let sampling = audio.iter().find_map(|c| match c {
		MatroskaSpec::SamplingFrequency(rate) => Some(*rate),
		_ => None,
	});
	let output = audio.iter().find_map(|c| match c {
		MatroskaSpec::OutputSamplingFrequency(rate) => Some(*rate),
		_ => None,
	});
	(sampling.expect("SamplingFrequency"), output)
}

/// A catalog may publish a codec before its optional dimensions. The MKV
/// header is immutable, so derive geometry from the first keyframe before
/// writing `PixelWidth` and `PixelHeight`.
#[tokio::test(start_paused = true)]
async fn export_derives_video_geometry_before_header() {
	use hang::catalog::{Container, VideoConfig};

	let mut live = Live::new(".vp8", |catalog, name| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	// Geometry-less startup frames must not park the source before the keyframe.
	live.track.write(raw_frame(0, &[0x31, 0x00, 0x00], true)).unwrap();
	live.track
		.write(raw_frame(
			33_000,
			&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00],
			true,
		))
		.unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
	let header = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected header bytes");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut importer = crate::container::mkv::Import::new(broadcast, catalog.reserve());
	importer.decode(&bytes::BytesMut::from(header.as_ref())).unwrap();
	let video = catalog.snapshot().video.renditions.values().next().unwrap().clone();
	assert_eq!(video.coded_width, Some(320));
	assert_eq!(video.coded_height, Some(240));
}

#[tokio::test(start_paused = true)]
async fn export_emits_blocks_for_each_frame() {
	// Import a WebM that contains 3 video frames + 2 audio frames, export it,
	// and assert that the exported byte stream parses back into the same number
	// of SimpleBlock elements with the right track assignments.
	let import_bytes = synth_webm_with_frames();

	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut importer = crate::container::mkv::Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(import_bytes.as_slice());
	importer.decode(&buf).unwrap();
	let importer = importer.finish().unwrap();

	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = crate::container::mkv::Export::new(crate::source::announced(&consumer).await, catalog_stream)
		// A cluster per frame; sharing one is exercised in a dedicated test below.
		.with_fragment_duration(std::time::Duration::ZERO)
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let mut exported: Vec<u8> = Vec::new();

	let mut importer = Some(importer);
	for _ in 0..32 {
		let next = kio::clock::timeout(std::time::Duration::from_millis(100), exporter.next()).await;
		match next {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => break,
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => {
				if let Some(deadline) = exporter.next_deadline() {
					tokio::time::advance(deadline.saturating_duration_since(kio::clock::now())).await;
				} else {
					importer = None;
				}
			}
		}
	}
	drop(importer);
	drop(exporter);

	// Parse exported bytes and count SimpleBlock occurrences per track.
	let mut cursor = Cursor::new(exported.as_slice());
	let iter = WebmIterator::new(&mut cursor, &[]);
	let mut blocks_per_track: std::collections::HashMap<u64, usize> = Default::default();
	for tag in iter {
		if let Ok(MatroskaSpec::SimpleBlock(data)) = tag
			&& let Ok(sb) = SimpleBlock::try_from(data.as_slice())
		{
			*blocks_per_track.entry(sb.track).or_default() += 1;
		}
	}

	assert_eq!(blocks_per_track.values().sum::<usize>(), 5, "expected 5 total blocks");
	assert_eq!(blocks_per_track.len(), 2, "expected 2 tracks with blocks");

	// Round-trip verification: feed the exported bytes back through the importer
	// and check the catalog repopulates with the same codecs.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = crate::container::mkv::Import::new(bcast2, cat2.reserve());
	let rt = bytes::BytesMut::from(exported.as_slice());
	imp2.decode(&rt).unwrap();
	let _finished = imp2.finish().unwrap();
	let snap = cat2.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	assert_eq!(snap.audio.renditions.len(), 1);
	assert!(matches!(
		snap.video.renditions.values().next().unwrap().codec,
		VideoCodec::VP9(_)
	));
	assert!(matches!(
		snap.audio.renditions.values().next().unwrap().codec,
		AudioCodec::Opus
	));
}

#[tokio::test(start_paused = true)]
async fn export_avc3_source_synthesizes_avcc_and_length_prefixes() {
	// Avc3-shape source: frames in Annex-B with inline SPS+PPS before keyframes.
	// The exporter must (a) defer the header until SPS+PPS arrive, (b) emit avcC
	// in CodecPrivate, (c) length-prefix the sample bytes in each SimpleBlock.

	// P-slice (0x61) behind an Annex-B start code.
	const PSLICE_ANNEXB: &[u8] = &[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34];
	let pslice = &PSLICE_ANNEXB[4..];

	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(raw_frame(33_000, PSLICE_ANNEXB, false)).unwrap();
	live.track.finish_in_place().unwrap();
	live.catalog.finish().unwrap();

	let mut exporter = crate::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	let mut exported: Vec<u8> = Vec::new();

	let mut live = Some(live);
	for _ in 0..32 {
		let next = kio::clock::timeout(std::time::Duration::from_millis(100), exporter.next()).await;
		match next {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => break,
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => {
				// Drop the producers to close the broadcast so the exporter can EOS.
				live = None;
			}
		}
	}
	drop(live);
	drop(exporter);

	// Parse the exported MKV and inspect the Tracks element and SimpleBlocks.
	let mut cursor = Cursor::new(exported.as_slice());
	let iter = WebmIterator::new(
		&mut cursor,
		&[
			MatroskaSpec::Tracks(Master::Start),
			MatroskaSpec::TrackEntry(Master::Start),
		],
	);

	let mut codec_id: Option<String> = None;
	let mut codec_private: Option<Vec<u8>> = None;
	let mut sample_payloads: Vec<Vec<u8>> = Vec::new();

	for tag in iter {
		match tag.expect("parse exported") {
			MatroskaSpec::Tracks(Master::Full(entries)) => {
				for entry in entries {
					if let MatroskaSpec::TrackEntry(Master::Full(children)) = entry {
						for c in children {
							match c {
								MatroskaSpec::CodecID(s) => codec_id = Some(s),
								MatroskaSpec::CodecPrivate(p) => codec_private = Some(p),
								_ => {}
							}
						}
					}
				}
			}
			MatroskaSpec::SimpleBlock(data) => {
				let sb = SimpleBlock::try_from(data.as_slice()).expect("parse SimpleBlock");
				sample_payloads.push(sb.raw_frame_data().to_vec());
			}
			_ => {}
		}
	}

	assert_eq!(codec_id.as_deref(), Some("V_MPEG4/ISO/AVC"));

	// avcC layout: configurationVersion=1, AVCProfileIndication, profile_compat,
	// AVCLevelIndication, lengthSizeMinusOne=3, numSPS=1, SPS_len(u16), SPS,
	// numPPS=1, PPS_len(u16), PPS.
	let avcc = codec_private.expect("avcC in CodecPrivate");
	assert_eq!(avcc[0], 1, "configurationVersion");
	assert_eq!(avcc[1], SPS[1], "AVCProfileIndication");
	assert_eq!(avcc[2], SPS[2], "profile_compatibility");
	assert_eq!(avcc[3], SPS[3], "AVCLevelIndication");
	assert_eq!(avcc[4] & 0x03, 3, "lengthSizeMinusOne");

	// SPS should be embedded after the 5+1=6 byte header.
	let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
	assert_eq!(sps_len, SPS.len());
	assert_eq!(&avcc[8..8 + sps_len], SPS);

	// PPS follows: 1 byte numPPS + 2 byte length + PPS bytes.
	let pps_offset = 8 + sps_len + 3;
	assert_eq!(&avcc[pps_offset..pps_offset + PPS.len()], PPS);

	// Both frames should be length-prefixed (no Annex-B start codes).
	assert_eq!(sample_payloads.len(), 2, "expected 2 sample blocks");

	// First frame: keyframe contained SPS+PPS+IDR. SPS/PPS are stripped, only
	// IDR makes it through as length-prefixed.
	let first = &sample_payloads[0];
	let idr_len = u32::from_be_bytes([first[0], first[1], first[2], first[3]]) as usize;
	assert_eq!(idr_len, IDR.len(), "IDR length prefix");
	assert_eq!(&first[4..4 + idr_len], IDR, "IDR payload");

	// Second frame: P-slice, length-prefixed.
	let second = &sample_payloads[1];
	let pslice_len = u32::from_be_bytes([second[0], second[1], second[2], second[3]]) as usize;
	assert_eq!(pslice_len, pslice.len(), "P-slice length prefix");
	assert_eq!(&second[4..4 + pslice_len], pslice, "P-slice payload");

	// Round-trip: feed the exported MKV back through the Mkv importer and
	// verify the catalog rebuilds as an H264 (avc1-shape) rendition with the
	// avcC carried through as `description`. This catches subtle structural
	// mistakes in the avcC layout that the slot-by-slot check above might
	// pass even when the record as a whole is malformed.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = crate::catalog::Producer::new(&mut bcast2, crate::catalog::Config::default()).unwrap();
	let mut imp2 = crate::container::mkv::Import::new(bcast2, cat2.reserve());
	let rt = bytes::BytesMut::from(exported.as_slice());
	imp2.decode(&rt).unwrap();
	let _finished = imp2.finish().unwrap();
	let snap = cat2.snapshot();
	assert_eq!(snap.video.renditions.len(), 1);
	let v = snap.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, hang::catalog::VideoCodec::H264(_)));
	assert_eq!(
		v.description.as_ref().map(|b| b.as_ref()),
		Some(avcc.as_slice()),
		"re-imported description should equal the avcC we wrote"
	);
}

#[tokio::test(start_paused = true)]
async fn export_fragment_duration_batches_blocks() {
	// With fragment_duration = 2s and 5 frames within 100ms, all 5 SimpleBlocks
	// should land in ONE Cluster (vs 5 separate Clusters in per-frame mode).
	let import_bytes = synth_webm_with_frames();

	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let mut catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut importer = crate::container::mkv::Import::new(producer, catalog.reserve());
	let buf = bytes::BytesMut::from(import_bytes.as_slice());
	importer.decode(&buf).unwrap();
	let importer = importer.finish().unwrap();
	catalog.finish().unwrap();

	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = crate::container::mkv::Export::new(crate::source::announced(&consumer).await, catalog_stream)
		.with_fragment_duration(std::time::Duration::from_secs(2))
		.with_delay(
			crate::container::Delay::default()
				.with_min(RECORDING_MAX_DELAY)
				.with_max(RECORDING_MAX_DELAY),
		)
		.with_replay();
	let mut exported: Vec<u8> = Vec::new();

	let mut importer = Some(importer);
	for _ in 0..32 {
		let next = kio::clock::timeout(std::time::Duration::from_millis(100), exporter.next()).await;
		match next {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => break,
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => {
				if let Some(deadline) = exporter.next_deadline() {
					tokio::time::advance(deadline.saturating_duration_since(kio::clock::now())).await;
				} else {
					importer = None;
				}
			}
		}
	}
	drop(importer);
	drop(catalog);
	drop(exporter);

	// Count Clusters and SimpleBlocks in the export.
	let mut cursor = Cursor::new(exported.as_slice());
	let iter = WebmIterator::new(&mut cursor, &[]);
	let mut cluster_count = 0;
	let mut block_count = 0;
	for tag in iter {
		match tag.expect("parse") {
			MatroskaSpec::Cluster(Master::Start) => cluster_count += 1,
			MatroskaSpec::SimpleBlock(_) => block_count += 1,
			_ => {}
		}
	}

	assert_eq!(block_count, 5, "all blocks should be emitted");
	assert_eq!(cluster_count, 1, "all blocks should batch into one cluster");
}

/// Blocks whose size takes one byte more to state than the one before parse back whole, alone and
/// sharing a cluster.
#[tokio::test(start_paused = true)]
async fn blocks_around_each_size_width_parse_back() {
	// A block adds four bytes to its payload, and a width's last value is reserved.
	let sizes = [
		1, 122, 123, 124, 16_378, 16_379, 16_380, 2_097_146, 2_097_147, 2_097_148,
	];
	for duration in [None, Some(std::time::Duration::ZERO)] {
		let mut live = declared_avc();
		let mut expected = Vec::new();
		for (index, size) in sizes.into_iter().enumerate() {
			let mut frame = raw_frame(index as u64 * 40_000, b"", index == 0);
			frame.payload = vec![index as u8; size].into();
			expected.push(frame.payload.to_vec());
			live.track.write(frame).unwrap();
		}
		live.track.finish_in_place().unwrap();
		live.catalog.finish().unwrap();
		let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
			.with_fragment_duration(duration);
		let mut mkv = Vec::new();
		while let Some(chunk) = export.next().await.unwrap() {
			mkv.extend_from_slice(&chunk);
		}
		let payloads: Vec<_> = blocks(mkv).into_iter().map(|(_, payload)| payload).collect();
		assert!(payloads == expected, "duration={duration:?}");
	}
}

/// Build a small WebM with VP9 video + Opus audio and several frames per track.
fn synth_webm_with_frames() -> Vec<u8> {
	use webm_iterable::WebmWriter;

	let mut opus_head = Vec::new();
	opus_head.extend_from_slice(b"OpusHead");
	opus_head.push(1);
	opus_head.push(2);
	opus_head.extend_from_slice(&0u16.to_le_bytes());
	opus_head.extend_from_slice(&48000u32.to_le_bytes());
	opus_head.extend_from_slice(&0i16.to_le_bytes());
	opus_head.push(0);

	let simple_block = |track: u64, rel_ts: i16, keyframe: bool, payload: &[u8]| -> MatroskaSpec {
		SimpleBlock::new_uncheked(payload, track, rel_ts, false, None, false, keyframe).into()
	};

	let tags: Vec<MatroskaSpec> = vec![
		MatroskaSpec::Ebml(Master::Full(vec![
			MatroskaSpec::DocType("webm".to_string()),
			MatroskaSpec::DocTypeVersion(2),
			MatroskaSpec::DocTypeReadVersion(2),
		])),
		MatroskaSpec::Segment(Master::Start),
		MatroskaSpec::Info(Master::Full(vec![MatroskaSpec::TimestampScale(1_000_000)])),
		MatroskaSpec::Tracks(Master::Full(vec![
			MatroskaSpec::TrackEntry(Master::Full(vec![
				MatroskaSpec::TrackNumber(1),
				MatroskaSpec::TrackUID(1),
				MatroskaSpec::TrackType(1),
				MatroskaSpec::CodecID("V_VP9".to_string()),
				MatroskaSpec::Video(Master::Full(vec![
					MatroskaSpec::PixelWidth(320),
					MatroskaSpec::PixelHeight(240),
				])),
			])),
			MatroskaSpec::TrackEntry(Master::Full(vec![
				MatroskaSpec::TrackNumber(2),
				MatroskaSpec::TrackUID(2),
				MatroskaSpec::TrackType(2),
				MatroskaSpec::CodecID("A_OPUS".to_string()),
				MatroskaSpec::CodecPrivate(opus_head),
				MatroskaSpec::Audio(Master::Full(vec![
					MatroskaSpec::SamplingFrequency(48000.0),
					MatroskaSpec::Channels(2),
				])),
			])),
		])),
		MatroskaSpec::Cluster(Master::Start),
		MatroskaSpec::Timestamp(0),
		simple_block(1, 0, true, b"v0"),
		simple_block(2, 0, true, b"a0"),
		simple_block(1, 33, false, b"v1"),
		simple_block(2, 20, true, b"a1"),
		simple_block(1, 66, false, b"v2"),
		MatroskaSpec::Cluster(Master::End),
		MatroskaSpec::Segment(Master::End),
	];

	let mut dest = Cursor::new(Vec::new());
	{
		let mut writer = WebmWriter::new(&mut dest);
		for tag in &tags {
			writer.write(tag).unwrap();
		}
		writer.flush().unwrap();
	}
	dest.into_inner()
}

#[tokio::test(start_paused = true)]
async fn reordered_video_uses_decode_deadlines_but_keeps_block_pts() {
	let timestamps = export_reordered(Live::avc3(), crate::codec::h264::fixtures::SPS_IPB).await;
	assert_eq!(timestamps, [1000, 1120, 1040, 1060, 1080]);
}

/// A catalog that omits the coded size still bounds the reordering by the level, at the size the
/// SPS carries.
#[tokio::test(start_paused = true)]
async fn a_level_bounds_reordering_without_a_catalog_size() {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.codec = hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1e,
			in_band: true,
		}
		.into();
		(config.coded_width, config.coded_height) = (None, None);
		config.framerate = None;
	}
	// Level 3.0 holds six pictures of this size, so every frame decodes before the audio is due.
	let timestamps = export_reordered(live, crate::codec::h264::fixtures::SPS_NO_VUI).await;
	assert_eq!(timestamps, [1000, 1120, 1040, 1080, 1060]);
}

/// The PTS in ms of each block exported of B-frames under `sps` on `live`, beside an audio frame
/// at 1060.
async fn export_reordered(mut live: Live, sps: &'static [u8]) -> Vec<i64> {
	use crate::container::test_util::{raw_frame, sps_frame};
	use hang::catalog::{AAC, AudioConfig, Container};
	let mut audio = live.add_track("audio", |catalog, name| {
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	for (index, timestamp) in [1000, 1120, 1040, 1080].into_iter().enumerate() {
		live.track.write(sps_frame(sps, timestamp * 1000, index == 0)).unwrap();
	}
	audio.write(raw_frame(1_060_000, b"audio", true)).unwrap();
	live.track.finish_in_place().unwrap();
	let _finished = audio.finish().unwrap();
	live.catalog.finish().unwrap();
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(
			crate::container::Delay::default()
				.with_min(std::time::Duration::from_secs(5))
				.with_max(std::time::Duration::from_secs(5)),
		)
		.with_fragment_duration(std::time::Duration::ZERO)
		.with_replay();
	export.next().await.unwrap().unwrap();
	let mut timestamps = Vec::new();
	while let Some(chunk) = export.next().await.unwrap() {
		let mut cursor = Cursor::new(chunk);
		let mut base = 0;
		for tag in WebmIterator::new(&mut cursor, &[]) {
			match tag.unwrap() {
				MatroskaSpec::Timestamp(timestamp) => base = timestamp as i64,
				MatroskaSpec::SimpleBlock(bytes) => {
					let block = SimpleBlock::try_from(bytes.as_slice()).unwrap();
					timestamps.push(base + i64::from(block.timestamp));
				}
				_ => {}
			}
		}
	}
	timestamps
}

/// A `jitter` as long as a source's 2 s fragments, on video that declares no `reorder`, holds no
/// frame past the export's delay.
#[tokio::test(start_paused = true)]
async fn a_batch_jitter_holds_no_video() {
	use crate::container::test_util::{Live, video_frame};
	let (step, delay) = (
		std::time::Duration::from_millis(40),
		std::time::Duration::from_millis(100),
	);
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.jitter = Some(std::time::Duration::from_secs(2));
	}
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(std::time::Duration::ZERO);
	live.track.write(video_frame(0, true)).unwrap();
	chunk_now(&mut export).await;
	for index in 1..100 {
		tokio::time::advance(step).await;
		live.track.write(video_frame(index * 40_000, false)).unwrap();
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			chunk.unwrap().unwrap();
		}
		// What arrived within the delay, the frame just read, and one due to go out.
		assert!(export.buffered() <= 4, "frame {index}: {} buffered", export.buffered());
	}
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
			.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay))
			.with_fragment_duration(std::time::Duration::ZERO);
		export.next().await.unwrap().unwrap();
		live.track.write(raw_frame(0, b"first", true)).unwrap();
		export.next().await.unwrap().unwrap();
		for index in 1..=50 {
			tokio::time::advance(std::time::Duration::from_millis(20)).await;
			live.track.write(raw_frame(index * 20_000, b"backlog", false)).unwrap();
		}
		for _ in 1..=50 {
			let cluster = export.next().await.unwrap().unwrap();
			assert!(cluster.windows(7).any(|part| part == b"backlog"));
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
		.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay))
		.with_fragment_duration(std::time::Duration::ZERO);
	export.next().await.unwrap().unwrap();
	export.next().await.unwrap().unwrap();
	// What is left spans no more than the delay: five 20 ms frames.
	assert!(export.buffered() <= 5, "{} frames buffered", export.buffered());
}

/// Video whose PTS stops advancing past the reorder lookahead in an open group: the export
/// holds no more than what arrives within the lookahead and the delay. Flat PTS waits the
/// SPS's depth in time; PTS running backward reads as reordering up to the deepest supported.
#[tokio::test(start_paused = true)]
async fn stalled_presentation_time_keeps_the_export_bounded() {
	use crate::codec::h264::fixtures::SPS_PYRAMID;
	use crate::container::test_util::sps_frame;
	use std::time::Duration;
	let step = Duration::from_millis(20);
	let delay = Duration::from_millis(100);
	let declared = Duration::from_millis(160);
	let deepest = Duration::from_secs(2);
	let flat: fn(u64) -> u64 = |_| 10_000_000;
	let backward: fn(u64) -> u64 = |index| 10_000_000 - index * 10_000;
	for (name, pts, lookahead) in [("flat", flat, declared), ("backward", backward, deepest)] {
		let mut live = Live::avc3();
		let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_min(delay).with_max(delay))
			.with_fragment_duration(Duration::ZERO);
		live.track.write(sps_frame(SPS_PYRAMID, pts(0), true)).unwrap();
		export.next().await.unwrap().unwrap();
		let mut most = 0;
		for index in 1..500 {
			tokio::time::advance(step).await;
			live.track.write(sps_frame(SPS_PYRAMID, pts(index), false)).unwrap();
			while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
				chunk.unwrap().unwrap();
			}
			most = most.max(export.buffered());
		}
		// What arrived within the wait, the frame just read, and one due to go out.
		let bound = ((lookahead + delay).as_millis() / step.as_millis()) as usize + 2;
		assert!(most <= bound, "{name}: {most} frames buffered, over {bound}");
	}
}

/// A display aspect that differs from the coded picture's survives exactly, as a size in pixels no
/// smaller than the picture.
#[tokio::test(start_paused = true)]
async fn display_aspect_round_trips() {
	for (aspect, display) in [
		(Some((16, 11)), Some((352, 242))),
		(Some((16, 9)), Some((432, 243))),
		(Some((1, 1)), Some((320, 320))),
		// The coded 320x240 itself, in any terms, has square samples.
		(Some((4, 3)), None),
		(Some((640, 480)), None),
		(None, None),
	] {
		let mut live = Live::avc3();
		{
			let mut catalog = live.catalog.modify(None).unwrap();
			let config = catalog.video.renditions.values_mut().next().unwrap();
			config.display_aspect_width = aspect.map(|(width, _)| width);
			config.display_aspect_height = aspect.map(|(_, height)| height);
		}
		live.track.write(video_frame(0, true)).unwrap();
		live.track.finish_in_place().unwrap();
		live.catalog.finish().unwrap();
		let mut exporter = crate::container::mkv::Export::new(live.source().await, live.catalog_stream().await);
		let mkv = drain_now(&mut exporter).await.unwrap();

		let entries = track_entries(&mkv);
		let video = entries[0]
			.iter()
			.find_map(|field| match field {
				MatroskaSpec::Video(Master::Full(video)) => Some(video),
				_ => None,
			})
			.expect("a Video element");
		let width = video.iter().find_map(|field| match field {
			MatroskaSpec::DisplayWidth(v) => Some(*v),
			_ => None,
		});
		let height = video.iter().find_map(|field| match field {
			MatroskaSpec::DisplayHeight(v) => Some(*v),
			_ => None,
		});
		assert_eq!(width.zip(height), display, "{aspect:?}");

		let catalog = reimport(&mkv);
		let config = catalog.video.renditions.values().next().unwrap();
		assert_eq!(
			config.display_aspect_width.zip(config.display_aspect_height),
			aspect.filter(|_| display.is_some()),
			"{aspect:?}"
		);
	}
}

/// Every audio block is a seek point, whichever frames open a group, while only a video keyframe is.
#[tokio::test(start_paused = true)]
async fn every_audio_block_is_a_seek_point() {
	for fragment in [None, Some(std::time::Duration::ZERO)] {
		let mut live = Live::avc3();
		let mut audio = add_aac(&mut live);
		for i in 0..6 {
			live.track.write(video_frame(i * 20_000, i == 0)).unwrap();
			audio.write(raw_frame(i * 20_000, b"aac", i % 5 == 0)).unwrap();
		}
		live.track.finish_in_place().unwrap();
		let _finished = audio.finish().unwrap();
		live.catalog.finish().unwrap();
		let mut exporter = crate::container::mkv::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
			.with_fragment_duration(fragment);
		let mkv = drain_now(&mut exporter).await.unwrap();

		let (mut audio, mut video) = (Vec::new(), Vec::new());
		for tag in WebmIterator::new(&mut Cursor::new(mkv), &[]) {
			if let MatroskaSpec::SimpleBlock(data) = tag.unwrap() {
				let block = SimpleBlock::try_from(&data).unwrap();
				match block.raw_frame_data() {
					b"aac" => audio.push(block.keyframe),
					_ => video.push(block.keyframe),
				}
			}
		}
		assert_eq!(audio, [true; 6], "{fragment:?}");
		assert_eq!(video, [true, false, false, false, false, false], "{fragment:?}");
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
