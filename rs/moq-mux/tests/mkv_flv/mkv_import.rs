//! Tests for the MKV/WebM importer.
//!
//! These tests synthesize small WebM files via webm-iterable's writer (no external
//! tooling required) and feed them through [`moq_mux::container::mkv::Import`], then assert that
//! the resulting catalog and frame stream are well-formed.

use crate::support::mkv_import::*;
use crate::support::*;
use ::hang::catalog::{AudioCodec, Container, VideoCodec};
use webm_iterable::matroska_spec::{Master, MatroskaSpec, SimpleBlock};

fn track_entry_audio_mp3(number: u64, sample_rate: f64, channels: u64) -> MatroskaSpec {
	// MP3 has no codec private; config comes from the track header.
	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(number),
		MatroskaSpec::TrackUID(number),
		MatroskaSpec::TrackType(2),
		MatroskaSpec::CodecID("A_MPEG/L3".to_string()),
		MatroskaSpec::Audio(Master::Full(vec![
			MatroskaSpec::SamplingFrequency(sample_rate),
			MatroskaSpec::Channels(channels),
		])),
	]))
}

#[test]
fn numeric_range_pixel_width() {
	for value in [u64::from(u32::MAX) + 1, u64::MAX] {
		assert_out_of_range(track_entry_video_vp9(2, value, 1080), "PixelWidth");
	}
}

#[test]
fn numeric_range_pixel_height() {
	for value in [u64::from(u32::MAX) + 1, u64::MAX] {
		assert_out_of_range(track_entry_video_vp9(2, 1920, value), "PixelHeight");
	}
}

#[test]
fn numeric_range_channels() {
	for value in [u64::from(u32::MAX) + 1, u64::MAX] {
		assert_out_of_range(track_entry_audio_mp3(2, 48_000.0, value), "Channels");
	}
}

#[test]
fn numeric_range_sampling_frequency() {
	for value in [
		f64::from(u32::MAX) + 0.5,
		f64::from(u32::MAX) + 1.0,
		-1.0,
		f64::NAN,
		f64::INFINITY,
		f64::NEG_INFINITY,
	] {
		assert_out_of_range(track_entry_audio_mp3(2, value, 2), "SamplingFrequency");
	}
}

#[test]
fn numeric_range_representable_values_keep_existing_conversion() {
	for (size, rate, channels) in [(u32::MAX, f64::from(u32::MAX), u32::MAX), (1920, 44_100.5, 2)] {
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![
				track_entry_video_vp9(1, u64::from(size), u64::from(size)),
				track_entry_audio_mp3(2, rate, u64::from(channels)),
			])
			.segment_end()
			.build();
		let catalog = run(&data);
		let video = catalog.video.renditions.values().next().unwrap();
		assert_eq!((video.coded_width, video.coded_height), (Some(size), Some(size)));
		let audio = catalog.audio.renditions.values().next().unwrap();
		assert_eq!((audio.sample_rate, audio.channel_count), (rate as u32, channels));
	}

	// Zero converts, but a catalog no reader would decode is refused rather than published. Each
	// alone, so one track's refusal can't mask another's.
	for (track, what) in [
		(track_entry_video_vp9(1, 0, 0), "a zero coded size"),
		(track_entry_audio_mp3(1, 0.0, 2), "a zero sample rate"),
		(track_entry_audio_mp3(1, 44_100.0, 0), "a zero channel count"),
	] {
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![track])
			.segment_end()
			.build();
		try_run(&data).expect_err(what);
	}
	// The same lone audio track with both fields set imports, so the refusals above are the zero.
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_mp3(1, 44_100.0, 2)])
		.segment_end()
		.build();
	assert_eq!(run(&data).audio.renditions.len(), 1);
}

#[test]
fn numeric_range_unsupported_codecs_are_refused() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	for (kind, codec, fields) in [
		(
			1,
			"V_UNKNOWN",
			Video(Master::Full(vec![PixelWidth(u64::MAX), PixelHeight(u64::MAX)])),
		),
		(
			2,
			"A_UNKNOWN",
			Audio(Master::Full(vec![Channels(u64::MAX), SamplingFrequency(f64::INFINITY)])),
		),
	] {
		let unsupported = TrackEntry(Master::Full(vec![
			TrackNumber(2),
			TrackType(kind),
			CodecID(codec.into()),
			fields,
		]));
		for reverse in [false, true] {
			let mut tracks = vec![track_entry_audio_opus(1, 48_000.0, 2), unsupported.clone()];
			if reverse {
				tracks.reverse();
			}
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(tracks)
				.segment_end()
				.build();
			for initial in [false, true] {
				let error = import_result(&data, initial).unwrap_err();
				assert!(
					matches!(&error,
						moq_mux::Error::Mkv(moq_mux::container::mkv::Error::UnsupportedVideoCodec(name) | moq_mux::container::mkv::Error::UnsupportedAudioCodec(name)) if name == codec
					),
					"{codec}, reverse {reverse}, initial {initial}: {error:?}"
				);
			}
		}
	}
}

#[test]
fn av1_sequence_dimensions_override_matroska_pixel_dimensions() {
	let file = aspect_file("V_AV1", Some(super::flv_import::AV1C.to_vec()), vec![]);
	let catalog = run(&file);
	let video = catalog.video.renditions.values().next().unwrap();
	assert_eq!((video.coded_width, video.coded_height), (Some(1920), Some(1080)));
}

#[test]
fn container_aspect_display_dimensions_and_crop() {
	use MatroskaSpec::*;
	let cases = [
		(vec![DisplayWidth(1920), DisplayHeight(1080)], (Some(16), Some(9))),
		(vec![DisplayWidth(1080), DisplayHeight(1080)], (Some(1), Some(1))),
		(vec![DisplayWidth(1920)], (Some(16), Some(9))),
		(vec![DisplayHeight(810)], (Some(16), Some(9))),
		(vec![], (None, None)),
		(vec![DisplayWidth(2880), DisplayHeight(2160)], (None, None)),
		// The catalog has no crop, so a crop with default display dimensions keeps square samples
		// and the whole picture keeps its shape instead of being squeezed into the cropped ratio.
		(vec![PixelCropRight(360)], (None, None)),
		(vec![PixelCropLeft(180), PixelCropRight(180)], (None, None)),
		(vec![PixelCropTop(135), PixelCropBottom(135)], (None, None)),
		(vec![PixelCropRight(720), PixelCropBottom(540)], (None, None)),
		(
			vec![PixelCropRight(360), DisplayWidth(1080), DisplayHeight(1080)],
			(None, None),
		),
		// A 1080x1080 crop displayed at 1440x1080 has 4:3 samples, so the whole 1440x1080 is 16:9.
		(
			vec![PixelCropRight(360), DisplayWidth(1440), DisplayHeight(1080)],
			(Some(16), Some(9)),
		),
		(vec![PixelCropRight(360), DisplayWidth(1440)], (Some(16), Some(9))),
		(
			vec![PixelCropRight(360), DisplayWidth(1920), DisplayHeight(1080)],
			(Some(64), Some(27)),
		),
	];
	for (extra, expected) in cases {
		// AV1 has no SPS aspect; VP9 uses the same container metadata path.
		for (codec, private) in [("V_AV1", Some(vec![0x81, 0, 0, 0])), ("V_VP9", None)] {
			let catalog = run(&aspect_file(codec, private, extra.clone()));
			let config = catalog.video.renditions.values().next().unwrap();
			assert_eq!(
				(config.display_aspect_width, config.display_aspect_height),
				expected,
				"{codec} {extra:?}"
			);
		}
	}
	for unit in 1..=4 {
		let data = aspect_file(
			"V_VP9",
			None,
			vec![DisplayUnit(unit), DisplayWidth(16), DisplayHeight(9)],
		);
		let catalog = run(&data);
		let config = catalog.video.renditions.values().next().unwrap();
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(Some(16), Some(9)),
			"unit {unit}"
		);
	}
}

fn assert_invalid_aspect(data: &[u8], context: &str) {
	let _clock = crate::support::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	let result = import.decode(data).and_then(|()| import.finish().map(drop));
	assert!(
		matches!(
			result,
			Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::InvalidAspect(_)))
		),
		"{context}: {result:?}"
	);
}

#[test]
fn container_aspect_refuses_missing_nonpixel_dimensions() {
	use MatroskaSpec::*;
	for unit in 1..=4 {
		for extra in [vec![], vec![DisplayWidth(16)], vec![DisplayHeight(9)]] {
			let mut fields = vec![DisplayUnit(unit)];
			fields.extend(extra);
			assert_invalid_aspect(&aspect_file("V_VP9", None, fields), &format!("unit {unit}"));
		}
	}
}

#[test]
fn container_aspect_malformed_track_is_not_skipped() {
	use MatroskaSpec::*;
	for reverse in [false, true] {
		let mut tracks = vec![
			track_entry_audio_opus(1, 48000.0, 2),
			TrackEntry(Master::Full(vec![
				TrackNumber(2),
				TrackUID(2),
				TrackType(1),
				CodecID("V_VP9".into()),
				Video(Master::Full(vec![
					PixelWidth(1440),
					PixelHeight(1080),
					DisplayUnit(1),
					DisplayWidth(16),
				])),
			])),
		];
		if reverse {
			tracks.reverse();
		}
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(tracks)
			.segment_end()
			.build();
		assert_invalid_aspect(&data, &format!("reverse {reverse}"));
	}
}

#[tokio::test(start_paused = true)]
async fn container_aspect_unsupported_role_keeps_audio() {
	use MatroskaSpec::*;
	for reverse in [false, true] {
		let mut tracks = vec![
			track_entry_audio_opus(1, 48000.0, 2),
			TrackEntry(Master::Full(vec![
				TrackNumber(2),
				TrackUID(2),
				TrackType(18),
				CodecID("V_UNKNOWN".into()),
				Video(Master::Full(vec![PixelWidth(0), PixelHeight(1080)])),
			])),
		];
		if reverse {
			tracks.reverse();
		}
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(tracks)
			.cluster(0, || vec![simple_block(1, 0, true, b"opus")])
			.segment_end()
			.build();
		let catalog = run(&data);
		assert_eq!(catalog.audio.renditions.len(), 1);
		assert!(catalog.video.renditions.is_empty());
		let imported = import_chunked(&data, data.len()).await;
		assert!(imported.refused.is_none());
		assert_eq!(imported.published.len(), 1);
		assert_eq!(imported.published.values().next().unwrap(), &[0]);
	}
}

#[test]
fn container_aspect_absent_preserves_pixel_dimensions() {
	use MatroskaSpec::*;
	for (fields, expected) in [
		(vec![], (None, None)),
		(vec![PixelWidth(1440)], (Some(1440), None)),
		// A crop with default display dimensions is never read, so it is not validated.
		(
			vec![PixelWidth(1440), PixelHeight(1080), PixelCropRight(u64::MAX)],
			(Some(1440), Some(1080)),
		),
	] {
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![TrackEntry(Master::Full(vec![
				TrackNumber(1),
				TrackUID(1),
				TrackType(1),
				CodecID("V_VP9".into()),
				Video(Master::Full(fields)),
			]))])
			.segment_end()
			.build();
		let catalog = run(&data);
		let config = catalog.video.renditions.values().next().unwrap();
		assert_eq!((config.coded_width, config.coded_height), expected);
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(None, None)
		);
	}
}

#[test]
fn container_aspect_uncropped_display_needs_no_pixel_size() {
	use MatroskaSpec::*;
	for fields in [
		vec![DisplayWidth(16), DisplayHeight(9)],
		vec![DisplayUnit(1), DisplayWidth(16), DisplayHeight(9)],
	] {
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![TrackEntry(Master::Full(vec![
				TrackNumber(1),
				TrackUID(1),
				TrackType(1),
				CodecID("V_VP9".into()),
				Video(Master::Full(fields)),
			]))])
			.segment_end()
			.build();
		let catalog = run(&data);
		let config = catalog.video.renditions.values().next().unwrap();
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(Some(16), Some(9))
		);
	}
}

#[test]
fn container_aspect_matroska_rejects_invalid_dimensions() {
	use MatroskaSpec::*;
	for fields in [
		vec![DisplayWidth(0)],
		vec![DisplayHeight(0)],
		vec![DisplayWidth(u64::MAX), DisplayHeight(1)],
		vec![DisplayUnit(5), DisplayWidth(16), DisplayHeight(9)],
		// A crop read to scale explicit display dimensions must leave a picture.
		vec![PixelCropRight(1440), DisplayWidth(16)],
		vec![PixelCropLeft(1), PixelCropRight(u64::MAX), DisplayWidth(16)],
		vec![PixelCropTop(1081), DisplayHeight(9)],
		vec![PixelCropBottom(1080), DisplayHeight(9)],
		vec![
			DisplayUnit(1),
			PixelCropRight(u64::MAX),
			DisplayWidth(16),
			DisplayHeight(9),
		],
	] {
		assert_invalid_aspect(&aspect_file("V_VP9", None, fields.clone()), &format!("{fields:?}"));
	}
	let data = aspect_file("V_VP9", None, vec![DisplayWidth(u64::MAX), DisplayHeight(u64::MAX)]);
	let catalog = run(&data);
	let config = catalog.video.renditions.values().next().unwrap();
	assert_eq!(
		(config.display_aspect_width, config.display_aspect_height),
		(Some(1), Some(1))
	);
}

#[test]
fn test_vp9_only_catalog() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 1280, 720)
		.cluster(0, || vec![simple_block(1, 0, true, b"\x00\x00\x00\x01vp9-frame")])
		.segment_end()
		.build();

	let catalog = run(&data);
	assert_eq!(catalog.video.renditions.len(), 1);
	assert_eq!(catalog.audio.renditions.len(), 0);

	let v = catalog.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::VP9(_)), "codec: {:?}", v.codec);
	assert_eq!(v.coded_width, Some(1280));
	assert_eq!(v.coded_height, Some(720));
	assert!(matches!(v.container, Container::Legacy));
}

#[tokio::test(start_paused = true)]
async fn public_container_preserves_loc_for_mkv() {
	let payload = b"vp9-key";
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 320, 240)
		.cluster(0, || vec![simple_block(1, 0, true, payload)])
		.segment_end()
		.build();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let reserved = catalog.reserve();
	let mut import =
		moq_mux::container::mkv::Import::new(broadcast, reserved).with_container(::hang::catalog::Container::Loc);
	import.decode(&data).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	assert_eq!(config.container, Container::Loc);

	let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut media =
		moq_mux::container::Consumer::new(track, moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Data));
	let frame = kio::clock::timeout(std::time::Duration::from_secs(1), media.read_frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(frame.payload.as_ref(), payload);
}

#[test]
fn test_vp9_opus_catalog() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![
			track_entry_video_vp9(1, 640, 480),
			track_entry_audio_opus(2, 48000.0, 2),
		])
		.cluster(0, || {
			vec![
				simple_block(1, 0, true, b"vp9-key"),
				simple_block(2, 0, true, b"opus-pkt-0"),
				simple_block(2, 20, true, b"opus-pkt-1"),
				simple_block(1, 33, false, b"vp9-p"),
			]
		})
		.segment_end()
		.build();

	let catalog = run(&data);
	assert_eq!(catalog.video.renditions.len(), 1);
	assert_eq!(catalog.audio.renditions.len(), 1);

	let v = catalog.video.renditions.values().next().unwrap();
	assert!(matches!(v.codec, VideoCodec::VP9(_)));

	let a = catalog.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Opus));
	assert_eq!(a.sample_rate, 48000);
	assert_eq!(a.channel_count, 2);
}

#[test]
fn test_opus_catalog_rate_is_decoder_rate() {
	// A 44.1 kHz input rate is informational; the catalog still reports the decoder's 48 kHz.
	for header in [true, false] {
		let MatroskaSpec::TrackEntry(Master::Full(mut fields)) = track_entry_audio_opus(1, 44100.0, 2) else {
			unreachable!()
		};
		if !header {
			fields.retain(|field| !matches!(field, MatroskaSpec::CodecPrivate(_)));
		}
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![MatroskaSpec::TrackEntry(Master::Full(fields))])
			.cluster(0, || vec![simple_block(1, 0, true, b"opus")])
			.segment_end()
			.build();

		let catalog = run(&data);
		let a = catalog.audio.renditions.values().next().unwrap();
		assert_eq!(a.sample_rate, 48000);
		assert_eq!(a.channel_count, 2);
		assert_eq!(a.description.is_some(), header);
		assert_eq!(a.warmup, Some(std::time::Duration::from_millis(80)));
	}
}

#[test]
fn test_mp3_catalog() {
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_mp3(1, 44100.0, 2)])
		.cluster(0, || vec![simple_block(1, 0, true, b"mp3-frame")])
		.segment_end()
		.build();

	let catalog = run(&data);
	assert_eq!(catalog.audio.renditions.len(), 1);
	let a = catalog.audio.renditions.values().next().unwrap();
	assert!(matches!(a.codec, AudioCodec::Mp3));
	assert_eq!(a.sample_rate, 44100);
	assert_eq!(a.channel_count, 2);
	assert!(a.description.is_none(), "MP3 config is in band");
}

#[test]
fn unsupported_audio_codec_is_refused() {
	let _clock = crate::support::mock();
	// Mix of supported (Opus) and unsupported (Vorbis) audio tracks. The Vorbis track
	// must refuse the import, including when a usable Opus track precedes it.
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![
			track_entry_audio_opus(1, 48000.0, 2),
			MatroskaSpec::TrackEntry(Master::Full(vec![
				MatroskaSpec::TrackNumber(2),
				MatroskaSpec::TrackUID(2),
				MatroskaSpec::TrackType(2),
				MatroskaSpec::CodecID("A_VORBIS".to_string()),
			])),
		])
		.cluster(0, || vec![simple_block(1, 0, true, b"opus")])
		.segment_end()
		.build();

	for initial in [false, true] {
		assert!(
			matches!(import_result(&data, initial), Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::UnsupportedAudioCodec(name))) if name == "A_VORBIS")
		);
	}
}

/// What an MKV import published, and the wall-clock window its input arrived in.
struct Imported {
	published: std::collections::BTreeMap<String, Vec<u128>>,
	/// The root clock the catalog advertised.
	clock: ::hang::catalog::Clock,
	arrival: std::ops::RangeInclusive<kio::clock::Wall>,
	/// Why a chunk was refused, if one was.
	refused: Option<moq_mux::Error>,
}

/// Import `data` in `chunk`-byte pieces on a catalog with the default clock, stopping at the
/// first refused piece.
async fn import_chunked(data: &[u8], chunk: usize) -> Imported {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut mkv = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());

	let before = kio::clock::wall();
	let mut refused = None;
	for piece in data.chunks(chunk) {
		if let Err(err) = mkv.decode(piece) {
			refused = Some(err);
			break;
		}
	}
	let after = kio::clock::wall();
	let _finished = mkv.finish().unwrap();

	let snapshot = catalog.snapshot();
	Imported {
		published: crate::support::media::published(&consumer, &snapshot).await,
		clock: snapshot.sync.clock.expect("the catalog advertises a clock"),
		arrival: before..=after,
		refused,
	}
}

/// Incomplete elements span chunks, and each completed block publishes exactly once.
#[tokio::test(start_paused = true)]
async fn chunked_decode_publishes_each_block_once() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 320, 240)
		.cluster(0, || {
			vec![
				simple_block(1, 0, true, b"k0"),
				simple_block(1, 33, false, b"p1"),
				simple_block(1, 66, false, b"p2"),
			]
		})
		.cluster(100, || {
			vec![simple_block(1, 0, true, b"k1"), simple_block(1, 33, false, b"p3")]
		})
		.segment_end()
		.build();

	let import = import_chunked(&data, 16).await;
	assert!(import.refused.is_none());
	let video = import.published.values().next().unwrap();
	assert_eq!(video, &[0, 33_000, 66_000, 100_000, 133_000]);
}

/// A feed an hour into its own timeline publishes its block timestamps verbatim, and the
/// catalog clock maps its first block to the arrival time.
#[tokio::test(start_paused = true)]
async fn import_publishes_block_timestamps_on_an_arrival_clock() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 16, 16)
		.cluster(3_600_000, || {
			vec![simple_block(1, 0, true, b"k0"), simple_block(1, 33, false, b"p1")]
		})
		.segment_end()
		.build();

	let import = import_chunked(&data, data.len()).await;
	assert!(import.refused.is_none());
	let first = import.published.values().next().unwrap()[0];
	assert_eq!(first, 3_600_000_000, "the source's own timestamp");

	let tick = std::time::Duration::from_micros(1);
	let wall = import
		.clock
		.wall_clock(moq_net::Timestamp::from_micros(first as u64).unwrap())
		.unwrap();
	assert!(
		*import.arrival.start() - tick <= wall && wall <= *import.arrival.end() + tick,
		"the first block is live on arrival"
	);
}

/// A cluster that restarts the timeline is a new epoch: the import refuses the rewind rather
/// than dropping it, keeping everything published before it.
#[tokio::test(start_paused = true)]
async fn import_refuses_a_restart() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 16, 16)
		.cluster(5_000, || {
			vec![simple_block(1, 0, true, b"k0"), simple_block(1, 33, false, b"p1")]
		})
		.cluster(0, || vec![simple_block(1, 0, true, b"k1")])
		.segment_end()
		.build();

	let import = import_chunked(&data, data.len()).await;
	let err = import.refused.expect("the restart is refused");
	assert!(matches!(err, moq_mux::Error::TimestampRewind(_)), "{err:?}");
	assert_eq!(import.published.values().next().unwrap().len(), 2);
}

fn text_entry(number: u64, codec: &str, language: &str, name: &str) -> MatroskaSpec {
	MatroskaSpec::TrackEntry(Master::Full(vec![
		MatroskaSpec::TrackNumber(number),
		MatroskaSpec::TrackUID(number),
		MatroskaSpec::TrackType(17),
		MatroskaSpec::CodecID(codec.into()),
		MatroskaSpec::Language(language.into()),
		MatroskaSpec::Name(name.into()),
	]))
}

/// Opus packets packed like mkvmerge's laced audio blocks retain their boundaries and times.
#[tokio::test(start_paused = true)]
async fn laced_opus_frames() {
	use webm_iterable::matroska_spec::{BlockLacing, Frame};
	for lacing in [BlockLacing::Xiph, BlockLacing::Ebml, BlockLacing::FixedSize] {
		for grouped in [false, true] {
			let packets: Vec<&[u8]> = if matches!(lacing, BlockLacing::FixedSize) {
				vec![b"\xf8\xff\xfe", b"\xf8\xff\xfd", b"\xf8\xff\xfc"]
			} else {
				vec![b"\xf8\xff\xfe", b"\xf8\xff", b"\xf8\xff\xfc\x00"]
			};
			let mut block = SimpleBlock::new_uncheked(&[], 1, 7, false, Some(lacing), false, true);
			block.set_frame_data(&packets.iter().map(|data| Frame { data }).collect());
			let MatroskaSpec::SimpleBlock(raw) = block.into() else {
				unreachable!()
			};
			let tag = if grouped {
				MatroskaSpec::BlockGroup(Master::Full(vec![MatroskaSpec::Block(raw)]))
			} else {
				MatroskaSpec::SimpleBlock(raw)
			};
			let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
			let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
				unreachable!()
			};
			children.push(MatroskaSpec::DefaultDuration(20_000_000));
			let data = MkvBuilder::new()
				.header("webm")
				.segment_start()
				.info(1_000_000)
				.tracks(vec![entry])
				.cluster(100, || vec![tag])
				.segment_end()
				.build();
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
			for piece in data.chunks(11) {
				importer.decode(piece).unwrap();
			}
			let _finished = importer.finish().unwrap();
			let snapshot = catalog.snapshot();
			let (name, config) = snapshot.audio.renditions.iter().next().unwrap();
			let track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
			let mut reader =
				moq_mux::container::Consumer::new(track, moq_mux::catalog::hang::Wire::try_from(config).unwrap());
			for (index, packet) in packets.iter().enumerate() {
				let frame = reader.read_frame().await.unwrap().expect("one frame per packet");
				assert_eq!(frame.payload.as_ref(), *packet, "{lacing:?}, grouped={grouped}");
				assert_eq!(frame.timestamp.as_micros().unwrap(), 107_000 + index as u128 * 20_000);
			}
			assert!(reader.read_frame().await.unwrap().is_none());
		}
	}
}

#[tokio::test(start_paused = true)]
async fn lacing_requires_default_duration() {
	use webm_iterable::matroska_spec::BlockLacing;
	for duration in [None, Some(0)] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		if let Some(duration) = duration {
			let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
				unreachable!()
			};
			children.push(MatroskaSpec::DefaultDuration(duration));
		}
		let block = SimpleBlock::new_uncheked(&[1, 0xf8, 0xf8], 1, 0, false, Some(BlockLacing::FixedSize), false, true);
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.cluster(0, || vec![block.into()])
			.segment_end()
			.build();
		let imported = import_chunked(&data, data.len()).await;
		let error = imported.refused.expect("laced timing must be known").to_string();
		assert!(error.contains("lacing") && error.contains("DefaultDuration"), "{error}");
		assert!(imported.published.values().all(Vec::is_empty));
	}
}

#[tokio::test(start_paused = true)]
async fn malformed_lacing_is_refused() {
	use webm_iterable::matroska_spec::BlockLacing;
	for (lacing, payload) in [
		(BlockLacing::FixedSize, &[][..]),
		(BlockLacing::FixedSize, &[0, 0xf8][..]),
		(BlockLacing::FixedSize, &[2, 0xf8, 0xf8][..]),
		(BlockLacing::Xiph, &[1, 255][..]),
		(BlockLacing::Xiph, &[1, 10, 0xf8][..]),
		(BlockLacing::Ebml, &[2, 0x81, 0x80, 0xf8][..]), // Negative second size.
		(BlockLacing::Ebml, &[1, 0x01][..]),             // Truncated eight-byte VINT.
		(BlockLacing::Ebml, &[1, 0][..]),                // Invalid VINT marker.
	] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
			unreachable!()
		};
		children.push(MatroskaSpec::DefaultDuration(20_000_000));
		let block = SimpleBlock::new_uncheked(payload, 1, 0, false, Some(lacing), false, true);
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.cluster(0, || vec![block.into()])
			.segment_end()
			.build();
		let imported = import_chunked(&data, data.len()).await;
		let error = imported.refused.expect("malformed lace is refused").to_string();
		assert!(error.contains("lacing"), "{error}");
		assert!(imported.published.values().all(Vec::is_empty));
	}
}

/// An audio block a rewind puts before its group's start closes the group past its furthest frame,
/// rather than failing the import by cutting it below its own frames.
#[tokio::test(start_paused = true)]
async fn a_rewound_audio_block_closes_past_its_group() {
	let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
	let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
		unreachable!()
	};
	children.push(MatroskaSpec::DefaultDuration(20_000_000));
	let payload = [0xf8; 4];
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![entry])
		.cluster(0, || {
			[100, 120, 140, 90, 160]
				.map(|at| simple_block(1, at, true, &payload))
				.into()
		})
		.segment_end()
		.build();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	importer.decode(&data).unwrap();
	let _finished = importer.finish().unwrap();
}

/// Each group's start, frame timestamps, and declared end, replaying the track's whole history.
async fn audio_groups(data: &[u8]) -> Vec<(u64, Vec<u128>, Option<u64>)> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	importer.decode(data).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let name = snapshot.audio.renditions.keys().next().unwrap();
	let mut track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
	let mut groups = Vec::new();
	while let Some(mut group) = track.recv_group().await.unwrap() {
		let mut frames = Vec::new();
		while let Some(frame) = group.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(frame.payload).unwrap();
			frames.push(frame.timestamp.as_micros().unwrap());
		}
		groups.push((group.start, frames, group.end()));
	}
	groups
}

/// Audio with no BlockDuration or DefaultDuration that jumps ahead starts a group at the jump,
/// rather than taking the gap as its packet spacing and moving the block after it. A group ends
/// at its spacing's estimate, or where the next starts when that estimate runs past it.
#[tokio::test(start_paused = true)]
async fn unsized_audio_after_a_gap_keeps_its_timestamps() {
	// A 5 s gap, whose group before it ends a packet past its last, and a 70 ms jump whose
	// spacing would estimate its group's end past the next block, so that group ends there.
	for (blocks, starts, first_end) in [
		(vec![0i16, 20, 5000, 5020], [0, 5_000_000], Some(40_000)),
		(vec![0, 20, 90, 110, 130], [0, 110_000], Some(110_000)),
	] {
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
			.cluster(0, || {
				blocks
					.iter()
					.map(|at| simple_block(1, *at, true, b"\xf8\xff\xfe"))
					.collect()
			})
			.segment_end()
			.build();
		let groups = audio_groups(&data).await;
		let frames: Vec<u128> = groups.iter().flat_map(|(_, frames, _)| frames.clone()).collect();
		let expected: Vec<u128> = blocks.iter().map(|at| *at as u128 * 1_000).collect();
		assert_eq!(frames, expected, "{groups:?}");
		for (index, (start, frames, end)) in groups.iter().enumerate() {
			assert_eq!(u128::from(*start), frames[0], "{groups:?}");
			if let (Some(end), Some((next, _, _))) = (end, groups.get(index + 1)) {
				assert!(end <= next, "{groups:?}");
			}
		}
		// The block a span past its group's start opens the next, so no group spans a gap.
		let opened: Vec<u64> = groups.iter().map(|(start, _, _)| *start).collect();
		assert_eq!(opened, starts, "{groups:?}");
		assert_eq!(groups[0].2, first_end, "{groups:?}");
	}
}

/// A gap closes an audio group at its last block's own BlockDuration, before or after the block,
/// rather than the track default's estimate.
#[tokio::test(start_paused = true)]
async fn a_gap_ends_audio_at_its_block_duration() {
	use MatroskaSpec::BlockDuration;
	for before in [true, false] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
			unreachable!()
		};
		children.push(MatroskaSpec::DefaultDuration(20_000_000));
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.cluster(0, || {
				let (front, back) = match before {
					true => (vec![BlockDuration(5)], vec![]),
					false => (vec![], vec![BlockDuration(5)]),
				};
				vec![
					block_group(1, 0, b"\xf8\xff\xfe", front, back),
					block_group(1, 100, b"\xf8\xff\xfe", vec![], vec![]),
				]
			})
			.segment_end()
			.build();
		let groups = audio_groups(&data).await;
		let summary: Vec<(u64, Option<u64>)> = groups.iter().map(|(start, _, end)| (*start, *end)).collect();
		assert_eq!(summary[0], (0, Some(5_000)), "before {before}: {groups:?}");
		assert_eq!(summary[1].0, 100_000, "before {before}: {groups:?}");
	}
}

/// An unlaced block's duration follows its cadence, not an unparsed track default.
#[tokio::test(start_paused = true)]
async fn unlaced_block_duration_does_not_use_track_default() {
	let mut entry = track_entry_video_vp9(1, 16, 16);
	let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
		unreachable!()
	};
	children.push(MatroskaSpec::DefaultDuration(20_000_000));
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![entry])
		.cluster(0, || {
			[0, 40]
				.into_iter()
				.map(|timestamp| {
					let MatroskaSpec::SimpleBlock(raw) = simple_block(1, timestamp, true, b"frame") else {
						unreachable!()
					};
					// A video Block streams once a ReferenceBlock precedes it or it ends its group.
					let mut children = vec![MatroskaSpec::BlockDuration(40)];
					if timestamp != 0 {
						children.push(MatroskaSpec::ReferenceBlock(-40));
					}
					children.push(MatroskaSpec::Block(raw));
					MatroskaSpec::BlockGroup(Master::Full(children))
				})
				.collect()
		})
		.segment_end()
		.build();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	importer.decode(&data).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	assert_eq!((config.start, config.end), (Some(0), Some(80)));
	let mut track = consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut last = None;
	while let Some(mut group) = track.recv_group().await.unwrap() {
		while let Some(frame) = group.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(frame.payload).unwrap();
			last = Some((frame.timestamp.as_micros().unwrap(), frame.payload.len()));
		}
		assert_eq!(group.end(), Some(80_000));
	}
	assert_eq!(last, Some((40_000, 5)));
}

/// Container entry points must preserve importer failures, both in the constructor's
/// initial data and in arbitrarily split subsequent chunks.
fn import_result(data: &[u8], initial: bool) -> moq_mux::Result<()> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let init = moq_mux::import::ContainerInit::new(
		moq_mux::import::ContainerFormat::Mkv,
		if initial {
			bytes::Bytes::copy_from_slice(data)
		} else {
			bytes::Bytes::new()
		},
	);
	let mut import: moq_mux::import::Demuxer = moq_mux::import::Demuxer::new(broadcast, catalog.reserve(), &init)?;
	if !initial {
		for chunk in data.chunks(7) {
			import.decode(chunk)?;
		}
	}
	import.finish().map(drop)
}

#[test]
fn malformed_track_metadata_fails_through_the_container() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	let cases = [
		TrackEntry(Master::Full(vec![TrackType(2), CodecID("A_OPUS".into())])),
		TrackEntry(Master::Full(vec![
			TrackNumber(2),
			TrackType(2),
			CodecID("A_AAC".into()),
		])),
		TrackEntry(Master::Full(vec![
			TrackNumber(2),
			TrackType(1),
			CodecID("V_MPEG4/ISO/AVC".into()),
			CodecPrivate(vec![0]),
		])),
		TrackEntry(Master::Full(vec![
			TrackNumber(2),
			TrackType(1),
			CodecID("V_VP9".into()),
			Video(Master::Full(vec![
				PixelWidth(320),
				PixelHeight(240),
				Colour(Master::Full(vec![MaxCLL(70_000)])),
			])),
		])),
	];
	for (index, invalid) in cases.into_iter().enumerate() {
		for reverse in [false, true] {
			let mut tracks = vec![track_entry_audio_opus(1, 48_000.0, 2), invalid.clone()];
			if reverse {
				tracks.reverse();
			}
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(tracks)
				.segment_end()
				.build();
			for initial in [false, true] {
				assert!(
					import_result(&data, initial).is_err(),
					"case {index}, reverse {reverse}, initial {initial}"
				);
			}
		}
	}
}

#[test]
fn duplicate_track_numbers_fail_even_for_skipped_roles() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	for second in [
		track_entry_audio_opus(1, 44_100.0, 1),
		TrackEntry(Master::Full(vec![
			TrackNumber(1),
			TrackType(18),
			CodecID("B_BUTTONS".into()),
		])),
	] {
		for reverse in [false, true] {
			let mut tracks = vec![track_entry_audio_opus(1, 48_000.0, 2), second.clone()];
			if reverse {
				tracks.reverse();
			}
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(tracks)
				.segment_end()
				.build();
			for initial in [false, true] {
				let result = import_result(&data, initial);
				assert!(
					matches!(&result, Err(moq_mux::Error::Moq(moq_net::Error::Duplicate))),
					"reverse {reverse}, initial {initial}: {result:?}"
				);
			}
		}
	}
}

#[test]
fn invalid_timestamp_scales_are_refused() {
	let _clock = crate::support::mock();
	for initial in [false, true] {
		let zero = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(0)
			.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
			.cluster(0, || vec![simple_block(1, 0, true, b"opus")])
			.segment_end()
			.build();
		assert!(matches!(
			import_result(&zero, initial),
			Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::ValueOutOfRange(
				"TimestampScale"
			)))
		));
	}
}

#[test]
fn block_tick_overflow_is_refused_before_timestamp_conversion() {
	let _clock = crate::support::mock();
	for (cluster, relative, scale) in [(u64::MAX, 1, 1), (u64::MAX, 0, 2)] {
		for initial in [false, true] {
			let data = MkvBuilder::new()
				.header("webm")
				.segment_start()
				.info(scale)
				.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
				.cluster(cluster, || vec![simple_block(1, relative, true, b"opus")])
				.segment_end()
				.build();
			let outcome = std::panic::catch_unwind(|| import_result(&data, initial));
			assert!(matches!(
				outcome,
				Ok(Err(moq_mux::Error::Mkv(
					moq_mux::container::mkv::Error::TimestampOverflow
				)))
			));
		}
	}
	let negative = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1)
		.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
		.cluster(0, || vec![simple_block(1, -1, true, b"opus")])
		.segment_end()
		.build();
	for initial in [false, true] {
		assert!(matches!(
			import_result(&negative, initial),
			Err(moq_mux::Error::Mkv(
				moq_mux::container::mkv::Error::NegativeBlockTimestamp
			))
		));
	}
}

/// A subtitle cue's WebVTT length depends on its content, so no subtitle track is advertised.
#[test]
fn subtitle_tracks_are_refused_before_their_rendition() {
	let _clock = crate::support::mock();
	for codec in ["S_TEXT/UTF8", "S_TEXT/WEBVTT", "S_TEXT/ASS"] {
		for reverse in [false, true] {
			let mut tracks = vec![
				track_entry_audio_opus(1, 48_000.0, 2),
				text_entry(2, codec, "de", "German"),
			];
			if reverse {
				tracks.reverse();
			}
			let data = MkvBuilder::new()
				.header("matroska")
				.segment_start()
				.info(1_000_000)
				.tracks(tracks)
				.segment_end()
				.build();
			for initial in [false, true] {
				assert!(
					matches!(import_result(&data, initial), Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::SubtitleTrack(id))) if id == codec)
				);
			}
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
			assert!(importer.decode(&data).is_err());
			assert!(catalog.snapshot().text.renditions.is_empty());
		}
	}
}

#[tokio::test(start_paused = true)]
async fn tiny_chunks_preserve_tracks_and_skip_only_unsupported_roles() {
	use MatroskaSpec::*;
	let data = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![
			track_entry_audio_opus(1, 48_000.0, 2),
			track_entry_audio_opus(2, 48_000.0, 1),
			TrackEntry(Master::Full(vec![
				TrackNumber(3),
				TrackType(18),
				CodecID("B_BUTTONS".into()),
				Video(Master::Full(vec![PixelWidth(u64::MAX)])),
			])),
		])
		.cluster(0, || {
			vec![
				simple_block(1, 0, true, b"stereo"),
				simple_block(2, 20, true, b"mono"),
				simple_block(3, 0, true, b"ignored"),
			]
		})
		.segment_end()
		.build();
	for chunk in [1, 2, 7, 16, data.len()] {
		let imported = import_chunked(&data, chunk).await;
		assert!(imported.refused.is_none(), "chunk {chunk}: {:?}", imported.refused);
		assert_eq!(imported.published.len(), 2, "chunk {chunk}");
		let mut timestamps: Vec<_> = imported.published.into_values().collect();
		timestamps.sort();
		assert_eq!(timestamps, [vec![0], vec![20_000]], "chunk {chunk}");
	}
}

#[test]
fn partial_track_metadata_is_refused_at_eof() {
	let _clock = crate::support::mock();
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
		.segment_end()
		.build();
	for missing in 1..=8 {
		for initial in [false, true] {
			assert!(
				matches!(
					import_result(&data[..data.len() - missing], initial),
					Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::Truncated))
				),
				"missing {missing}, initial {initial}"
			);
		}
	}
	for initial in [false, true] {
		import_result(&data, initial).unwrap();
	}
}

#[test]
fn block_ticks_above_the_signed_range_are_not_misreported_as_negative() {
	let _clock = crate::support::mock();
	for (cluster, relative) in [(i64::MAX as u64, 1i16), (u64::MAX, -1)] {
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1)
			.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
			.cluster(cluster, || vec![simple_block(1, relative, true, b"frame")])
			.segment_end()
			.build();
		// The addition fits u64, but exceeds MoQ's existing timestamp value range.
		for initial in [false, true] {
			assert!(
				matches!(import_result(&data, initial), Err(moq_mux::Error::TimestampOverflow(_))),
				"{cluster}+{relative}, initial {initial}"
			);
		}
	}
}

#[test]
fn invalid_track_number_fields_are_refused() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	for (fields, duplicate) in [
		(vec![TrackNumber(0)], false),
		(vec![TrackNumber(1), TrackNumber(2)], true),
	] {
		let mut entry = fields;
		entry.extend([TrackType(2), CodecID("A_OPUS".into())]);
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![TrackEntry(Master::Full(entry))])
			.segment_end()
			.build();
		for initial in [false, true] {
			let error = import_result(&data, initial).unwrap_err();
			if duplicate {
				assert!(matches!(error, moq_mux::Error::Moq(moq_net::Error::Duplicate)));
			} else {
				assert!(matches!(
					error,
					moq_mux::Error::Mkv(moq_mux::container::mkv::Error::ValueOutOfRange("TrackNumber"))
				));
			}
		}
	}
}

/// ffmpeg's live WebM uses an unknown-size Segment and real Opus packet metadata.
/// The encoded fixture needs no ffmpeg installation when this gate runs.
#[tokio::test(start_paused = true)]
async fn real_live_webm_imports_across_chunk_boundaries() {
	let data = include_bytes!("../../src/container/mkv/test_data/opus.webm");
	for initial in [false, true] {
		import_result(data, initial).unwrap();
	}
	for chunk in [1, 7, 64, data.len()] {
		let imported = import_chunked(data, chunk).await;
		assert!(imported.refused.is_none(), "chunk {chunk}: {:?}", imported.refused);
		assert_eq!(imported.published.len(), 1);
		let timestamps = imported.published.into_values().next().unwrap();
		assert_eq!(timestamps.len(), 6);
		assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
	}
}

/// The groups an import of `data` published on its one video track, each frame as its microseconds
/// and payload, and why a chunk was refused, if one was.
async fn video_groups(data: &[u8], chunk: usize) -> (Vec<Vec<(u128, Vec<u8>)>>, Option<moq_mux::Error>) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut mkv = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
	let refused = data.chunks(chunk).find_map(|piece| mkv.decode(piece).err());
	// Subscribe first: a finish that fails, as on input cut short, retires the rendition.
	let snapshot = catalog.snapshot();
	let mut reader = None;
	if let Some((name, config)) = snapshot.video.renditions.iter().next() {
		let track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
		let wire = moq_mux::catalog::hang::Wire::try_from(config).unwrap();
		reader = Some(moq_mux::container::Consumer::new(track, wire));
	}
	let finished = mkv.finish();
	let refused = refused.or(finished.as_ref().err().cloned());

	let mut groups = Vec::new();
	if let Some(mut reader) = reader {
		while let Some(frame) = reader.read_frame().await.unwrap() {
			if frame.keyframe {
				groups.push(Vec::new());
			}
			let group = groups.last_mut().expect("a track opens with a keyframe");
			group.push((frame.timestamp.as_micros().unwrap(), frame.payload.to_vec()));
		}
	}
	(groups, refused)
}

/// A video Block's BlockGroup decides whether it starts a group, whether its ReferenceBlock comes
/// before the Block or after, and whatever other fields surround it.
#[tokio::test(start_paused = true)]
async fn video_block_groups_follow_their_reference_block() {
	use MatroskaSpec::{BlockDuration, ReferenceBlock};
	let data = vp9_file(vec![
		block_group(1, 0, b"key0", vec![], vec![]),
		block_group(1, 10, b"delta1", vec![ReferenceBlock(-10)], vec![BlockDuration(10)]),
		block_group(1, 20, b"delta2", vec![], vec![ReferenceBlock(-10)]),
		block_group(1, 30, b"key3", vec![], vec![BlockDuration(40)]),
		block_group(1, 70, b"delta4", vec![], vec![BlockDuration(10), ReferenceBlock(-40)]),
		block_group(1, 80, b"delta5", vec![], vec![ReferenceBlock(-10), BlockDuration(5)]),
		block_group(1, 85, b"key6", vec![BlockDuration(5)], vec![]),
		simple_block(1, 90, false, b"delta7"),
	]);
	let frame = |ms: u128, payload: &[u8]| (ms * 1_000, payload.to_vec());
	for chunk in [1, 5, data.len()] {
		let (groups, refused) = video_groups(&data, chunk).await;
		assert!(refused.is_none(), "{refused:?}");
		assert_eq!(
			groups,
			[
				vec![frame(0, b"key0"), frame(10, b"delta1"), frame(20, b"delta2")],
				vec![frame(30, b"key3"), frame(70, b"delta4"), frame(80, b"delta5")],
				vec![frame(85, b"key6"), frame(90, b"delta7")],
			],
			"chunk {chunk}"
		);
	}
}

/// `ffmpeg -c copy` remuxes variable-frame-rate video into BlockGroups whose BlockDuration and
/// ReferenceBlock follow the Block. The groups and times are the ones ffprobe lists.
#[tokio::test(start_paused = true)]
async fn ffmpeg_variable_frame_rate_remux_imports() {
	let data = include_bytes!("../../src/container/mkv/test_data/vfr.mkv");
	for chunk in [1, 1000, data.len()] {
		let (groups, refused) = video_groups(data, chunk).await;
		assert!(refused.is_none(), "{refused:?}");
		let times: Vec<Vec<u128>> = groups
			.iter()
			.map(|group| group.iter().map(|(micros, _)| micros / 1_000).collect())
			.collect();
		assert_eq!(
			times,
			[
				vec![0u128, 167, 100, 200, 300, 333],
				vec![400, 600, 500, 700, 667, 800],
				vec![833, 900]
			],
			"chunk {chunk}"
		);
	}
}

/// A held laced Block spaces its frames by the BlockDuration after it.
#[tokio::test(start_paused = true)]
async fn held_laced_video_uses_a_trailing_block_duration() {
	use MatroskaSpec::{BlockDuration, ReferenceBlock};
	use webm_iterable::matroska_spec::{BlockLacing, Frame};
	for lacing in [BlockLacing::Xiph, BlockLacing::Ebml, BlockLacing::FixedSize] {
		let laced = |timestamp, after: Vec<MatroskaSpec>| {
			let mut block = SimpleBlock::new_uncheked(&[], 1, timestamp, false, Some(lacing), false, false);
			block.set_frame_data(&vec![Frame { data: b"one" }, Frame { data: b"two" }]);
			let MatroskaSpec::SimpleBlock(raw) = block.into() else {
				unreachable!()
			};
			let mut children = vec![MatroskaSpec::Block(raw)];
			children.extend(after);
			MatroskaSpec::BlockGroup(Master::Full(children))
		};
		let data = vp9_file(vec![
			block_group(1, 0, b"key", vec![], vec![]),
			laced(10, vec![BlockDuration(40), ReferenceBlock(-10)]),
		]);
		for chunk in [1, data.len()] {
			let (groups, refused) = video_groups(&data, chunk).await;
			assert!(refused.is_none(), "{refused:?}");
			assert_eq!(
				groups,
				[vec![
					(0, b"key".to_vec()),
					(10_000, b"one".to_vec()),
					(30_000, b"two".to_vec())
				]],
				"{lacing:?}, chunk {chunk}"
			);
		}

		let data = vp9_file(vec![laced(0, vec![ReferenceBlock(-10)])]);
		let (groups, refused) = video_groups(&data, data.len()).await;
		assert!(
			matches!(
				refused,
				Some(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::LacingDuration))
			),
			"{refused:?}"
		);
		assert!(groups.is_empty());
	}
}

/// A held Block publishes only once its BlockGroup ends well formed.
#[tokio::test(start_paused = true)]
async fn a_held_block_waits_for_its_block_group_to_end() {
	use MatroskaSpec::BlockDuration;
	let key = || simple_block(1, 0, true, b"key");
	let published = [vec![(0, b"key".to_vec())]];

	// The input ends inside the BlockGroup, past the Block.
	let mut data = vp9_file(vec![
		key(),
		block_group(1, 33, b"held", vec![], vec![BlockDuration(33)]),
	]);
	data.pop();
	let (groups, refused) = video_groups(&data, 5).await;
	assert!(
		matches!(
			refused,
			Some(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::Truncated))
		),
		"{refused:?}"
	);
	assert_eq!(groups, published);

	// A second Block can't displace the first.
	let MatroskaSpec::BlockGroup(Master::Full(second)) = block_group(1, 40, b"second", vec![], vec![]) else {
		unreachable!()
	};
	let data = vp9_file(vec![key(), block_group(1, 33, b"first", vec![], second)]);
	let (groups, refused) = video_groups(&data, 5).await;
	assert!(
		matches!(
			refused,
			Some(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::InvalidBlock))
		),
		"{refused:?}"
	);
	assert_eq!(groups, published);
}

/// Audio ignores a BlockGroup's trailing fields, so its Block streams whatever follows it.
#[tokio::test(start_paused = true)]
async fn audio_block_groups_stream_with_trailing_fields() {
	use MatroskaSpec::{BlockDuration, ReferenceBlock};
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![track_entry_audio_opus(1, 48_000.0, 2)])
		.cluster(0, || {
			vec![
				block_group(1, 0, b"\xf8\xff\xfe", vec![], vec![BlockDuration(20)]),
				block_group(1, 20, b"\xf8\xff\xfe", vec![], vec![ReferenceBlock(-20)]),
			]
		})
		.segment_end()
		.build();
	let imported = import_chunked(&data, 3).await;
	assert!(imported.refused.is_none(), "{:?}", imported.refused);
	assert_eq!(imported.published.values().next().unwrap(), &[0, 20_000]);
}

/// A block header's variable-length track number may split anywhere.
#[tokio::test(start_paused = true)]
async fn multibyte_track_numbers_split_anywhere() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(300, "V_VP9", 16, 16)
		.cluster(0, || {
			vec![simple_block(300, 0, true, b"k0"), simple_block(300, 33, false, b"p1")]
		})
		.segment_end()
		.build();
	for chunk in 1..=9 {
		let imported = import_chunked(&data, chunk).await;
		assert!(imported.refused.is_none(), "{:?}", imported.refused);
		assert_eq!(
			imported.published.values().next().unwrap(),
			&[0, 33_000],
			"chunk {chunk}"
		);
	}
}

/// A CMAF `moof` describes a payload before it, so MKV import refuses CMAF before any rendition.
#[test]
fn cmaf_output_is_refused_before_its_rendition() {
	let _clock = crate::support::mock();
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.track_video(1, "V_VP9", 16, 16)
		.segment_end()
		.build();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer =
		moq_mux::container::mkv::Import::new(broadcast, catalog.reserve()).with_container(Container::Cmaf {
			init: bytes::Bytes::from_static(&[0; 32]),
		});
	assert!(matches!(
		importer.decode(&data),
		Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::StreamedCmaf))
	));
	assert!(catalog.snapshot().video.renditions.is_empty());
}

/// A WebM with one VP9 track whose `Video` element holds `children` beside its dimensions.
fn spatial_webm(children: Vec<MatroskaSpec>) -> Vec<u8> {
	use MatroskaSpec::*;
	let mut video = vec![PixelWidth(320), PixelHeight(240)];
	video.extend(children);
	MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![TrackEntry(Master::Full(vec![
			TrackNumber(1),
			TrackType(1),
			CodecID("V_VP9".into()),
			Video(Master::Full(video)),
		]))])
		.segment_end()
		.build()
}

/// An equirectangular `Projection` whose private data is an `equi` body with these bounds.
fn equirectangular(bounds: [u32; 4], pose: [f64; 3]) -> MatroskaSpec {
	use MatroskaSpec::*;
	let mut private = vec![0; 4];
	for bound in bounds {
		private.extend(bound.to_be_bytes());
	}
	Projection(Master::Full(vec![
		ProjectionType(1),
		ProjectionPrivate(private),
		ProjectionPoseYaw(pose[0]),
		ProjectionPosePitch(pose[1]),
		ProjectionPoseRoll(pose[2]),
	]))
}

#[test]
fn projection_and_stereo_mode_fill_the_catalog() {
	use ::hang::catalog::{Projection as Proj, Stereo};
	use MatroskaSpec::*;
	let quarter = 1 << 30;
	for (children, projection, stereo) in [
		(vec![], None, None),
		(
			vec![StereoMode(0), equirectangular([0; 4], [0.0; 3])],
			Some(Proj::Equirectangular { fov: None }),
			None,
		),
		// VR180, side by side.
		(
			vec![StereoMode(1), equirectangular([0, 0, quarter, quarter], [0.0; 3])],
			Some(Proj::Equirectangular { fov: Some(180.0) }),
			Some(Stereo::LeftRight),
		),
		// Equirectangular without private data covers the whole sphere.
		(
			vec![StereoMode(3), Projection(Master::Full(vec![ProjectionType(1)]))],
			Some(Proj::Equirectangular { fov: None }),
			Some(Stereo::TopBottom),
		),
		(vec![Projection(Master::Full(vec![ProjectionType(0)]))], None, None),
	] {
		let catalog = run(&spatial_webm(children));
		let video = catalog.video.renditions.values().next().unwrap();
		assert_eq!((&video.projection, &video.stereo), (&projection, &stereo));
	}
}

#[test]
fn projection_and_stereo_mode_the_catalog_cannot_describe_are_refused() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	let quarter = 1 << 30;
	let mut short = vec![0; 4];
	short.extend([0; 12]);
	for (name, child) in [
		("cubemap", Projection(Master::Full(vec![ProjectionType(2)]))),
		("mesh", Projection(Master::Full(vec![ProjectionType(3)]))),
		("unknown projection", Projection(Master::Full(vec![ProjectionType(4)]))),
		("asymmetric bounds", equirectangular([0, 0, quarter, 0], [0.0; 3])),
		("vertical crop", equirectangular([quarter, 0, 0, 0], [0.0; 3])),
		("yawed", equirectangular([0; 4], [90.0, 0.0, 0.0])),
		("pitched", equirectangular([0; 4], [0.0, -10.0, 0.0])),
		("rolled", equirectangular([0; 4], [0.0, 0.0, f64::NAN])),
		("a quarter turn of a sphere", equirectangular([0; 4], [0.0, 0.0, 90.0])),
		(
			"yawed and flat",
			Projection(Master::Full(vec![ProjectionPoseYaw(180.0), ProjectionPoseRoll(90.0)])),
		),
		(
			"pitched and flat",
			Projection(Master::Full(vec![ProjectionPosePitch(1.0)])),
		),
		(
			"short private data",
			Projection(Master::Full(vec![ProjectionType(1), ProjectionPrivate(short)])),
		),
		("top-bottom right eye first", StereoMode(2)),
		("checkerboard", StereoMode(5)),
		("row interleaved", StereoMode(7)),
		("anaglyph", StereoMode(10)),
		("side by side right eye first", StereoMode(11)),
		("laced eyes", StereoMode(13)),
	] {
		let data = spatial_webm(vec![child]);
		for initial in [false, true] {
			assert!(
				matches!(
					import_result(&data, initial),
					Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::UnsupportedSpatial(
						_
					)))
				),
				"{name}"
			);
		}
	}
}

/// An OpusHead in channel mapping family 2 with `channels` channels, each its own stream.
fn ambisonic_head(channels: u8) -> Vec<u8> {
	let mut head = b"OpusHead".to_vec();
	head.extend([1, channels, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 2, channels, 0]);
	head.extend(0..channels);
	head
}

fn opus_webm(head: Vec<u8>) -> Vec<u8> {
	use MatroskaSpec::*;
	MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![TrackEntry(Master::Full(vec![
			TrackNumber(1),
			TrackType(2),
			CodecID("A_OPUS".into()),
			CodecPrivate(head),
		]))])
		.segment_end()
		.build()
}

#[test]
fn opus_family_two_is_ambisonic() {
	let _clock = crate::support::mock();
	let catalog = run(&opus_webm(ambisonic_head(4)));
	let audio = catalog.audio.renditions.values().next().unwrap();
	assert_eq!(audio.layout, Some(::hang::catalog::AudioLayout::Ambisonic));
	assert_eq!(audio.channel_count, 4);

	// Zeroth order, first order with a non-diegetic stereo pair, and a count RFC 8486 forbids.
	for channels in [1, 6, 5] {
		let data = opus_webm(ambisonic_head(channels));
		for initial in [false, true] {
			assert!(
				matches!(
					import_result(&data, initial),
					Err(moq_mux::Error::Opus(moq_mux::codec::opus::Error::UnsupportedChannelCount(c))) if c == channels as u32
				),
				"{channels} channels"
			);
		}
	}
}

/// Opus, AV1, and AAC decoder configurations hold only what their supported layout defines.
#[test]
fn decoder_config_extras_are_refused() {
	let _clock = crate::support::mock();
	use MatroskaSpec::*;
	let mut extended = ambisonic_head(4);
	extended.push(0);
	let mut stereo = ambisonic_head(4);
	stereo.truncate(19);
	stereo[9] = 2;
	stereo[18] = 0;
	stereo.push(0);
	// An av1C whose configOBUs hold ITU-T T.35 metadata.
	let t35 = vec![0x81, 0, 0, 0, (5 << 3) | 0x02, 4, 4, 0xb5, 0, 0x3c];
	let av1 = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![TrackEntry(Master::Full(vec![
			TrackNumber(1),
			TrackType(1),
			CodecID("V_AV1".into()),
			CodecPrivate(t35),
		]))])
		.segment_end()
		.build();
	for data in [opus_webm(extended), opus_webm(stereo), av1] {
		for initial in [false, true] {
			let result = import_result(&data, initial);
			assert!(
				matches!(
					result,
					Err(moq_mux::Error::Mkv(
						moq_mux::container::mkv::Error::UnsupportedCodecPrivate(_)
					))
				),
				"{result:?}"
			);
		}
	}

	// An AAC-LC AudioSpecificConfig followed by a byte no field reads.
	let aac = MkvBuilder::new()
		.header("matroska")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![TrackEntry(Master::Full(vec![
			TrackNumber(1),
			TrackType(2),
			CodecID("A_AAC".into()),
			CodecPrivate(vec![0x12, 0x10, 0x00]),
		]))])
		.segment_end()
		.build();
	for initial in [false, true] {
		let result = import_result(&aac, initial);
		assert!(
			matches!(
				result,
				Err(moq_mux::Error::Aac(moq_mux::codec::aac::Error::TrailingBytes(1)))
			),
			"{result:?}"
		);
	}
}

/// A source that re-initializes (a new EBML header, as a restarted encoder sends) replaces its
/// importer on the same catalog each time. Every dropped generation retires its HLS records along
/// with its renditions, finished or not, so the catalog holds only the live generation's state.
#[test]
fn repeated_reinit_keeps_flat_state() {
	let _clock = crate::support::mock();
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![
			track_entry_video_vp9(1, 640, 480),
			track_entry_audio_opus(2, 48000.0, 2),
		])
		.cluster(0, || {
			vec![
				simple_block(1, 0, true, b"vp9-key"),
				simple_block(2, 0, true, b"opus-pkt-0"),
				simple_block(2, 20, true, b"opus-pkt-1"),
				simple_block(1, 33, false, b"vp9-p"),
			]
		})
		// The writer sizes the Segment at its end, so it writes nothing of an open one.
		.segment_end()
		.build();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	for generation in 0..50 {
		let label = format!("generation {generation}");
		let mut mkv = moq_mux::container::mkv::Import::new(broadcast.clone(), catalog.reserve());
		mkv.decode(&bytes::BytesMut::from(data.as_slice())).unwrap();
		let snapshot = catalog.snapshot();
		assert_eq!(snapshot.video.renditions.len(), 1, "{label}");
		assert_eq!(snapshot.audio.renditions.len(), 1, "{label}");
		match generation % 2 == 1 {
			true => drop(mkv.finish().unwrap()),
			false => drop(mkv),
		}
		let snapshot = catalog.snapshot();
		assert!(snapshot.video.renditions.is_empty(), "{label}");
		assert!(snapshot.audio.renditions.is_empty(), "{label}");
	}
}

/// An audio Block's own BlockDuration, before or after it, overrides the track default, so its
/// group closes where its packets end instead of the default's estimate.
#[tokio::test(start_paused = true)]
async fn audio_block_duration_overrides_the_default() {
	use MatroskaSpec::BlockDuration;
	for before in [true, false] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
			unreachable!()
		};
		children.push(MatroskaSpec::DefaultDuration(20_000_000));
		// 5 ms packets in a track that defaults to 20 ms.
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.cluster(0, || {
				(0..40i16)
					.map(|index| {
						let (front, back) = match before {
							true => (vec![BlockDuration(5)], vec![]),
							false => (vec![], vec![BlockDuration(5)]),
						};
						block_group(1, index * 5, b"\xf8\xff\xfe", front, back)
					})
					.collect()
			})
			.segment_end()
			.build();

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
		importer.decode(&data).unwrap();
		let _finished = importer.finish().unwrap();

		let snapshot = catalog.snapshot();
		let published = crate::support::media::published(&consumer, &snapshot).await;
		let expected: Vec<u128> = (0..40).map(|index| index * 5_000).collect();
		assert_eq!(published.values().next().unwrap(), &expected, "before {before}");

		let name = snapshot.audio.renditions.keys().next().unwrap();
		assert_eq!(
			groups(&consumer, name).await,
			[(0, 20), (100_000, 20)],
			"before {before}"
		);
	}
}

/// A subscription to a track's whole history, from its first group.
fn replay() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(std::time::Duration::from_secs(3600)),
	})
	.with_order(moq_net::track::Order::Ascending)])
}

/// Each group's start and frame count, replaying the track's whole history.
async fn groups(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<(u64, usize)> {
	let mut track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
	let mut groups = Vec::new();
	while let Some(mut group) = track.recv_group().await.unwrap() {
		let mut frames = 0;
		while group.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
		groups.push((group.start, frames));
	}
	groups
}

/// An Opus track whose packets default to `default_duration` nanoseconds.
fn opus_track(default_duration: u64) -> MatroskaSpec {
	let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
	let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
		unreachable!()
	};
	children.push(MatroskaSpec::DefaultDuration(default_duration));
	entry
}

/// An import joining a catalog clock another source already placed shifts where its groups end
/// along with its frames.
#[tokio::test(start_paused = true)]
async fn a_shifted_clock_cuts_where_its_frames_end() {
	let data = MkvBuilder::new()
		.header("webm")
		.segment_start()
		.info(1_000_000)
		.tracks(vec![opus_track(20_000_000)])
		.cluster(0, || {
			(0..10i16)
				.map(|index| simple_block(1, index * 20, true, b"\xf8\xff\xfe"))
				.collect()
		})
		.segment_end()
		.build();
	let wall = kio::clock::wall();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	catalog
		.timebase()
		.place(moq_net::Timestamp::from_secs(10).unwrap(), wall)
		.unwrap();
	// This source's zero lands 10 s into the catalog clock.
	let timebase = catalog.timebase();
	timebase.place(moq_net::Timestamp::ZERO, wall).unwrap();
	let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve()).with_timebase(timebase);
	importer.decode(&data).unwrap();
	let _finished = importer.finish().unwrap();

	let snapshot = catalog.snapshot();
	let name = snapshot.audio.renditions.keys().next().unwrap();
	assert_eq!(groups(&consumer, name).await, [(10_000_000, 5), (10_100_000, 5)]);
}

/// A laced block's BlockDuration spaces its packets when it precedes them. One that follows them
/// comes too late to, so the block ends a default past its last packet rather than below it.
#[tokio::test(start_paused = true)]
async fn laced_audio_with_a_block_duration() {
	use webm_iterable::matroska_spec::{BlockLacing, Frame};
	for before in [true, false] {
		// Twenty 5 ms packets a block, in a track that defaults to 20 ms.
		let packets = vec![b"\xf8\xff\xfe".as_slice(); 20];
		let (step, spacing) = match before {
			true => (5_000, 100),
			false => (20_000, 400),
		};
		let data = MkvBuilder::new()
			.header("webm")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![opus_track(20_000_000)])
			.cluster(0, || {
				(0..2i16)
					.map(|index| {
						let mut block = SimpleBlock::new_uncheked(
							&[],
							1,
							index * spacing,
							false,
							Some(BlockLacing::Xiph),
							false,
							true,
						);
						block.set_frame_data(&packets.iter().map(|data| Frame { data }).collect());
						let MatroskaSpec::SimpleBlock(raw) = block.into() else {
							unreachable!()
						};
						let mut children = vec![MatroskaSpec::Block(raw)];
						let duration = MatroskaSpec::BlockDuration(100);
						match before {
							true => children.insert(0, duration),
							false => children.push(duration),
						}
						MatroskaSpec::BlockGroup(Master::Full(children))
					})
					.collect()
			})
			.segment_end()
			.build();

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::mkv::Import::new(broadcast, catalog.reserve());
		importer.decode(&data).unwrap();
		let _finished = importer.finish().unwrap();

		let snapshot = catalog.snapshot();
		let published = crate::support::media::published(&consumer, &snapshot).await;
		let start = spacing as u128 * 1_000;
		let expected: Vec<u128> = (0..2)
			.flat_map(|block| (0..20).map(move |index| block * start + index * step))
			.collect();
		assert_eq!(published.values().next().unwrap(), &expected, "before {before}");
		let name = snapshot.audio.renditions.keys().next().unwrap();
		assert_eq!(
			groups(&consumer, name).await,
			[(0, 20), (start as u64, 20)],
			"before {before}"
		);
	}
}

/// `LanguageIETF` replaces `Language`, and a language that names none, or is no tag, publishes none.
#[test]
fn audio_lang_from_the_track_entry() {
	let long = "a".repeat(36);
	for (language, ietf, published) in [
		(Some("ger"), None, Some("de")),
		(Some("deu"), None, Some("de")),
		(Some("fre-ca"), None, Some("fr")),
		(Some("yue"), None, Some("yue")),
		(Some("und"), None, None),
		(Some(""), None, None),
		(Some("eng\0\0"), None, Some("en")),
		(Some("spa"), Some("es-419"), Some("es-419")),
		(None, Some("pt-BR"), Some("pt-BR")),
		(Some("eng"), Some("und"), None),
		// An empty, malformed, or overlong tag leaves the Language to state it.
		(Some("spa"), Some(""), Some("es")),
		(Some("spa"), Some("not a tag"), Some("es")),
		(Some("spa"), Some(long.as_str()), Some("es")),
		(Some(long.as_str()), None, None),
		(None, None, None),
	] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
			unreachable!()
		};
		children.extend(language.map(|v| MatroskaSpec::Language(v.into())));
		children.extend(ietf.map(|v| MatroskaSpec::LanguageIETF(v.into())));
		let data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.segment_end()
			.build();
		let catalog = run(&data);
		let config = catalog.audio.renditions.values().next().unwrap();
		assert_eq!(config.lang.as_deref(), published, "{language:?} {ietf:?}");
	}
}

/// A language that is not UTF-8 is no language, on any track, rather than a failed import.
#[test]
fn undecodable_language_keeps_the_track() {
	for ietf in [false, true] {
		let mut entry = track_entry_audio_opus(1, 48_000.0, 2);
		let MatroskaSpec::TrackEntry(Master::Full(children)) = &mut entry else {
			unreachable!()
		};
		children.push(match ietf {
			false => MatroskaSpec::Language("QQQ".into()),
			true => MatroskaSpec::LanguageIETF("QQQ".into()),
		});
		let mut data = MkvBuilder::new()
			.header("matroska")
			.segment_start()
			.info(1_000_000)
			.tracks(vec![entry])
			.segment_end()
			.build();
		let at = data.windows(3).position(|window| window == b"QQQ").unwrap();
		data[at..at + 3].fill(0xff);
		let catalog = run(&data);
		assert_eq!(catalog.audio.renditions.values().next().unwrap().lang, None);
	}
}

/// The catalog holds one rotation for every video track, so tracks that disagree are refused, in
/// either order.
#[test]
fn video_tracks_must_share_one_rotation() {
	use MatroskaSpec::*;
	let track = |number, roll: Option<f64>| {
		let mut video = vec![PixelWidth(320), PixelHeight(240)];
		video.extend(roll.map(|roll| Projection(Master::Full(vec![ProjectionPoseRoll(roll)]))));
		TrackEntry(Master::Full(vec![
			TrackNumber(number),
			TrackType(1),
			CodecID("V_VP9".into()),
			Video(Master::Full(video)),
		]))
	};
	let import = |rolls: [Option<f64>; 2]| {
		try_run(
			&MkvBuilder::new()
				.header("webm")
				.segment_start()
				.info(1_000_000)
				.tracks(vec![track(1, rolls[0]), track(2, rolls[1])])
				.segment_end()
				.build(),
		)
	};
	for rolls in [[None, Some(90.0)], [Some(90.0), None], [Some(90.0), Some(-90.0)]] {
		assert!(
			matches!(
				import(rolls),
				Err(moq_mux::Error::Mkv(moq_mux::container::mkv::Error::RotationMismatch))
			),
			"{rolls:?}"
		);
	}
	// Both name the same half turn.
	let catalog = import([Some(180.0), Some(-180.0)]).unwrap();
	assert_eq!(catalog.video.rotation, Some(180.0));
	assert_eq!(import([None, Some(0.0)]).unwrap().video.rotation, None);
}
