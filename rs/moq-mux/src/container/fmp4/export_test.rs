//! Tests for the fMP4 exporter.

pub(crate) use crate::test_support::fmp4_export::*;
use std::io::Cursor;

use crate::container::test_util::Lazy;

use bytes::{Bytes, BytesMut};
use mp4_atom::{DecodeMaybe, Encode};

use crate::container::test_util::{IDR, Live, PPS, SPS, raw_frame, video_frame};

/// Avc3-shape source (catalog `Container::Legacy`, `H264 { in_band: true }`,
/// `description: None`) → fMP4 export writes an avc3 init from the catalog codec
/// string and leaves the parameter sets in the sample.
#[tokio::test(start_paused = true)]
async fn avc3_source_to_cmaf_export_roundtrip() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let mut cursor = Cursor::new(init.as_ref());
	let mut saw_ftyp = false;
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		match atom {
			mp4_atom::Any::Ftyp(_) => saw_ftyp = true,
			mp4_atom::Any::Moov(m) => moov = Some(m),
			_ => {}
		}
	}
	assert!(saw_ftyp, "init segment missing ftyp");
	let moov = moov.expect("init segment missing moov");
	assert_eq!(moov.trak.len(), 1, "expected single track in moov");

	let trak = &moov.trak[0];
	let stsd = &trak.mdia.minf.stbl.stsd;
	assert_eq!(stsd.codecs.len(), 1, "expected single sample entry");
	let avc3 = match &stsd.codecs[0] {
		mp4_atom::Codec::Avc3(avc3) => avc3,
		other => panic!("expected Avc3 sample entry, got {:?}", other),
	};
	assert_eq!(avc3.avcc.avc_profile_indication, 0x42);
	assert_eq!(avc3.avcc.profile_compatibility, 0xc0);
	assert_eq!(avc3.avcc.avc_level_indication, 0x1f);
	assert_eq!(avc3.avcc.length_size, 4);
	assert!(avc3.avcc.ext.is_none());
	assert!(avc3.avcc.sequence_parameter_sets.is_empty());
	assert!(avc3.avcc.picture_parameter_sets.is_empty());
	assert_eq!(avc3.visual.width, 320);
	assert_eq!(avc3.visual.height, 240);

	let mvex = moov.mvex.as_ref().expect("init segment missing mvex");
	assert_eq!(mvex.trex.len(), 1);
	assert_eq!(mvex.trex[0].track_id, trak.tkhd.track_id);

	let fragments = drain_now(&mut exporter).await;
	assert_eq!(fragments.len(), 1, "the finished keyframe is one fragment");
	assert_eq!(
		video_payloads(&fragments[0]),
		vec![Bytes::from(length_prefixed(&[SPS, PPS, IDR]))]
	);
}

/// Legacy AAC source (catalog `Container::Legacy`, codec `mp4a.40.2`, with a
/// `description` carrying the AudioSpecificConfig - the shape an MPEG-TS import
/// produces) → fMP4 export must synthesize an mp4a sample entry whose esds
/// carries that AudioSpecificConfig, instead of bailing with UnsupportedSynthesis.
#[tokio::test(start_paused = true)]
async fn legacy_aac_source_to_cmaf_export_synthesizes_esds() {
	use hang::catalog::{AAC, AudioConfig};

	// AAC-LC (profile 2), 44100 Hz, stereo. The TS importer sets `description`
	// via aac::Config::encode; mirror that here.
	let description = crate::codec::aac::Config {
		profile: 2,
		sample_rate: 44100,
		channel_count: 2,
	}
	.encode()
	.unwrap();
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(description);

	let mut live = Live::audio(config);
	live.track.write(raw_frame(0, &[0x01, 0x02, 0x03, 0x04], true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(m) = atom {
			moov = Some(m);
		}
	}
	let moov = moov.expect("init segment missing moov");
	assert_eq!(moov.trak.len(), 1, "expected single track in moov");

	let trak = &moov.trak[0];
	let stsd = &trak.mdia.minf.stbl.stsd;
	assert_eq!(stsd.codecs.len(), 1, "expected single sample entry");
	let mp4a = match &stsd.codecs[0] {
		mp4_atom::Codec::Mp4a(mp4a) => mp4a,
		other => panic!("expected Mp4a sample entry, got {:?}", other),
	};

	assert_eq!(mp4a.audio.channel_count, 2);
	assert_eq!(mp4a.audio.sample_rate.integer(), 44100);

	let dec_config = &mp4a.esds.es_desc.dec_config;
	assert_eq!(dec_config.object_type_indication, 0x40, "MPEG-4 AAC");
	assert_eq!(dec_config.stream_type, 0x05, "audio stream");

	let dec_specific = dec_config.dec_specific.as_ref().expect("AAC DecoderSpecificInfo");
	assert_eq!(dec_specific.profile, 2, "AAC-LC");
	assert_eq!(dec_specific.freq_index, 4, "44100 Hz");
	assert_eq!(dec_specific.chan_conf, 2, "stereo");

	// The synthesized init must round-trip through encode (esds included).
	let mut buf = Vec::new();
	moov.encode(&mut buf).expect("encode synthesized moov");
}

/// VP8 source (catalog `Container::Legacy`, codec `vp8`, no dimensions or
/// `description`) → fMP4 export derives geometry from the keyframe and
/// synthesizes a `vp08` sample entry. VP8 carries no out-of-band config, so
/// this exercises the dimensionless startup and description-less synthesis paths.
#[tokio::test(start_paused = true)]
async fn vp8_source_to_cmaf_export_synthesizes_vp08() {
	use hang::catalog::{Container, VideoCodec, VideoConfig};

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

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(m) = atom {
			moov = Some(m);
		}
	}
	let moov = moov.expect("init segment missing moov");
	assert_eq!(moov.trak.len(), 1, "expected single track in moov");

	let trak = &moov.trak[0];
	let stsd = &trak.mdia.minf.stbl.stsd;
	assert_eq!(stsd.codecs.len(), 1, "expected single sample entry");
	let vp08 = match &stsd.codecs[0] {
		mp4_atom::Codec::Vp08(vp08) => vp08,
		other => panic!("expected Vp08 sample entry, got {:?}", other),
	};
	assert_eq!(vp08.visual.width, 320);
	assert_eq!(vp08.visual.height, 240);
	assert_eq!(vp08.vpcc.bit_depth, 8);

	// The synthesized init (vpcC included) must round-trip through encode.
	let mut buf = Vec::new();
	moov.encode(&mut buf).expect("encode synthesized moov");
}

/// VP9 source (catalog `Container::Legacy`, codec `vp09`, no `description`) →
/// fMP4 export must synthesize a `vp09` sample entry whose `vpcC` round-trips
/// the catalog's VP9 parameters.
#[tokio::test(start_paused = true)]
async fn vp9_source_to_cmaf_export_synthesizes_vp09() {
	use hang::catalog::{Container, VP9, VideoConfig};

	let mut live = Live::new(".vp9", |catalog, name| {
		let mut config = VideoConfig::new(VP9 {
			profile: 0,
			level: 20,
			bit_depth: 8,
			chroma_subsampling: 1,
			color_primaries: 2,
			transfer_characteristics: 2,
			matrix_coefficients: 5,
			full_range: false,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	live.track.write(raw_frame(0, &[0x82, 0x49, 0x83, 0x42], true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(m) = atom {
			moov = Some(m);
		}
	}
	let moov = moov.expect("init segment missing moov");
	assert_eq!(moov.trak.len(), 1, "expected single track in moov");

	let trak = &moov.trak[0];
	let stsd = &trak.mdia.minf.stbl.stsd;
	let vp09 = match &stsd.codecs[0] {
		mp4_atom::Codec::Vp09(vp09) => vp09,
		other => panic!("expected Vp09 sample entry, got {:?}", other),
	};
	assert_eq!(vp09.visual.width, 320);
	assert_eq!(vp09.visual.height, 240);
	assert_eq!(vp09.vpcc.profile, 0);
	assert_eq!(vp09.vpcc.bit_depth, 8);
	assert_eq!(vp09.vpcc.matrix_coefficients, 5);

	// The synthesized init (vpcC included) must round-trip through encode.
	let mut buf = Vec::new();
	moov.encode(&mut buf).expect("encode synthesized moov");
}

/// AV1 source (catalog `Container::Legacy`, codec `av01`, no `description`) →
/// fMP4 export must synthesize an `av01` sample entry whose `av1C` round-trips
/// the catalog's AV1 parameters. AV1 publishes its sequence header in-band
/// (like `hev1`/`avc3`), so there is no out-of-band config and `config_obus`
/// stays empty.
#[tokio::test(start_paused = true)]
async fn av1_source_to_cmaf_export_synthesizes_av01() {
	use hang::catalog::{AV1, Container, VideoConfig};

	let mut live = Live::new(".av01", |catalog, name| {
		let mut config = VideoConfig::new(AV1 {
			profile: 0,
			level: 8,
			tier: hang::catalog::Tier::Main,
			bit_depth: 10,
			mono_chrome: false,
			chroma_subsampling_x: true,
			chroma_subsampling_y: true,
			chroma_sample_position: 2,
			color_primaries: 9,
			transfer_characteristics: 16,
			matrix_coefficients: 9,
			full_range: false,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	live.track.write(raw_frame(0, &[0x12, 0x00, 0x0a, 0x0b], true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(m) = atom {
			moov = Some(m);
		}
	}
	let moov = moov.expect("init segment missing moov");
	assert_eq!(moov.trak.len(), 1, "expected single track in moov");

	let trak = &moov.trak[0];
	let stsd = &trak.mdia.minf.stbl.stsd;
	assert_eq!(stsd.codecs.len(), 1, "expected single sample entry");
	let av01 = match &stsd.codecs[0] {
		mp4_atom::Codec::Av01(av01) => av01,
		other => panic!("expected Av01 sample entry, got {:?}", other),
	};
	assert_eq!(av01.visual.width, 320);
	assert_eq!(av01.visual.height, 240);

	let av1c = &av01.av1c;
	assert_eq!(av1c.seq_profile, 0);
	assert_eq!(av1c.seq_level_idx_0, 8);
	assert!(!av1c.seq_tier_0, "Main tier");
	assert!(av1c.high_bitdepth, "10-bit");
	assert!(!av1c.twelve_bit);
	assert!(av1c.chroma_subsampling_x);
	assert!(av1c.chroma_subsampling_y);
	assert_eq!(av1c.chroma_sample_position, 2);
	assert!(av1c.config_obus.is_empty(), "sequence header stays in-band");

	// The synthesized init (av1C included) must round-trip through encode.
	let mut buf = Vec::new();
	moov.encode(&mut buf).expect("encode synthesized moov");
}

/// `next_chunk` emits the init segment first, then fragments reporting sync-sample
/// independence and a positive duration. With a sub-GOP fragment cap, a part in the
/// middle of a GOP is reported as non-independent while the GOP's leading part stays
/// independent. This is the metadata an HLS/LL-HLS packager consumes.
#[tokio::test(start_paused = true)]
async fn next_chunk_reports_segment_metadata() {
	let mut live = Live::avc3();
	// GOP 0: keyframe@0 (SPS+PPS+IDR), delta@33ms. GOP 1: keyframe@66ms.
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(33_000, false)).unwrap();
	live.track.write(video_frame(66_000, true)).unwrap();
	live.track.finish_in_place().unwrap();

	// Sub-GOP cap so GOP 0 splits into two parts (the trailing part non-independent).
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::from_millis(20))
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));

	// First emit is the init segment, which carries no segmenting metadata to assert on.
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	// The track is finished, so its three media fragments are all available. The
	// catalog stays open, so the exporter never reaches a clean end. Read the
	// known fragment count rather than looping to `None`.
	let mut independents = Vec::new();
	for _ in 0..3 {
		let frag = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
		assert!(
			frag.duration > std::time::Duration::ZERO,
			"media fragment duration should be positive"
		);
		independents.push(frag.independent);
	}

	// GOP 0 leading part (independent), GOP 0 trailing part (dependent),
	// GOP 1 leading part (independent).
	assert_eq!(independents, vec![true, false, true]);
}

#[tokio::test(start_paused = true)]
async fn ntsc_tail_uses_a_representable_catalog_cadence() {
	use hang::catalog::{Container, H264, VideoConfig};

	let mut live = Live::new(".ntsc", |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30_000.0 / 1001.0);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	live.track.write(video_frame(0, true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");
	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert_eq!(super::sample_durations(&fragment.data), vec![Some(1001)]);
}

#[tokio::test(start_paused = true)]
async fn unusable_framerate_uses_the_standard_fallback_rate() {
	use hang::catalog::{Container, VideoCodec, VideoConfig};

	let mut live = Live::new(".vp8", |catalog, name| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(0.0005);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	live.track.write(raw_frame(0, &[0x82, 0x00], true)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert_eq!(fragment.duration, std::time::Duration::from_secs_f64(1.0 / 30.0));
	let timescale = moq_net::Timescale::new(90_000).unwrap();
	let decoded = super::decode(
		fragment.data,
		None,
		super::Track::new(timescale, crate::container::fmp4::Kind::Video),
	)
	.unwrap();
	assert_eq!(decoded[0].duration.unwrap().as_scale(timescale).unwrap(), 3_000);
}

/// Write a whole group that declares no end, unlike [`crate::container::Producer`]'s, which
/// estimates one that times the last frame.
fn write_endless(live: &Live, frames: &[crate::container::Frame]) {
	use crate::container::Container as _;

	let wire = crate::catalog::hang::Wire::legacy(crate::container::Kind::Video);
	let mut group = Lazy::new(live.track.track());
	for frame in frames {
		wire.write(&mut group.writer(), std::slice::from_ref(frame)).unwrap();
	}
	group.finish().unwrap();
}

/// The sample durations, in 90 kHz ticks, of each fragment of finished VP8 `groups` (in
/// milliseconds) whose catalog has the given framerate and reorder depth.
async fn vp8_durations(
	framerate: Option<f64>,
	reorder: Option<u8>,
	cap: Option<std::time::Duration>,
	groups: &[&[u64]],
) -> Vec<Vec<Option<u32>>> {
	use hang::catalog::{Container, VideoCodec, VideoConfig};

	let mut live = Live::new(".vp8", |catalog, name| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = framerate;
		config.reorder = reorder;
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	for group in groups {
		let frames: Vec<_> = (group.iter().enumerate())
			.map(|(index, ms)| raw_frame(ms * 1000, &[0x82, 0x00], index == 0))
			.collect();
		write_endless(&live, &frames);
	}
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	if let Some(cap) = cap {
		exporter = exporter.with_fragment_duration(cap);
	}
	chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;
	fragments.iter().map(|f| super::sample_durations(&f.data)).collect()
}

/// Without a catalog framerate, a group's last frame lasts as long as the ones before it.
#[tokio::test(start_paused = true)]
async fn last_frame_without_a_framerate_repeats_the_spacing() {
	for reorder in [None, Some(0)] {
		// 25 fps, then 50 fps.
		let durations = vp8_durations(None, reorder, None, &[&[0, 40, 80], &[120, 140, 160]]).await;
		assert_eq!(durations, [[Some(3600); 3], [Some(1800); 3]], "reorder {reorder:?}");
		// One gap may be a pause, which must not push the decode time past the next group.
		let durations = vp8_durations(None, reorder, None, &[&[0, 5000], &[5040]]).await;
		assert_eq!(
			durations,
			[vec![Some(450_000), Some(3000)], vec![Some(3000)]],
			"reorder {reorder:?}"
		);
		// Nor is a pause right before the last frame its cadence.
		let durations = vp8_durations(None, reorder, None, &[&[0, 40, 5040]]).await;
		assert_eq!(
			durations,
			[[Some(3600), Some(450_000), Some(3600)]],
			"reorder {reorder:?}"
		);
	}
}

/// The spacing carries across fragments, down to one sample each.
#[tokio::test(start_paused = true)]
async fn last_frame_spacing_carries_across_fragments() {
	let durations = vp8_durations(None, None, Some(std::time::Duration::ZERO), &[&[0, 40, 80], &[120]]).await;
	// The next group starts over.
	assert_eq!(durations, [[Some(3600)], [Some(3600)], [Some(3600)], [Some(3000)]]);
}

/// The catalog framerate wins, and a lone frame with neither lasts 1/30 s.
#[tokio::test(start_paused = true)]
async fn last_frame_prefers_the_catalog_and_defaults_to_30_fps() {
	let durations = vp8_durations(None, None, None, &[&[0]]).await;
	assert_eq!(durations, [[Some(3000)]]);
	// A 50 fps catalog writes a 50 kHz timescale.
	let durations = vp8_durations(Some(50.0), None, None, &[&[0, 40, 80]]).await;
	assert_eq!(durations, [[Some(2000), Some(2000), Some(1000)]]);
}

/// Reordered video's decode-order gaps span several frames, so they never time its last frame.
#[tokio::test(start_paused = true)]
async fn reordered_video_without_a_framerate_keeps_the_default() {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.framerate = None;
	}
	write_endless(&live, &[0, 80, 40, 160, 120].map(|ms| video_frame(ms * 1000, ms == 0)));
	live.track.finish_in_place().unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert_eq!(super::sample_durations(&fragment.data), [Some(3000); 5]);
}

/// A one-packet audio group is a one-sample fragment, timed by the catalog cadence
/// rather than by the next group, which may sit across a pause.
#[tokio::test(start_paused = true)]
async fn one_packet_audio_group_is_timed_by_the_catalog() {
	use hang::catalog::{AAC, AudioConfig};

	let aac = crate::codec::aac::Config {
		profile: 2,
		sample_rate: 44100,
		channel_count: 2,
	};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(aac.encode().unwrap());

	let mut live = Live::audio(config);
	live.track.write(raw_frame(0, &[0x01, 0x02, 0x03, 0x04], true)).unwrap();
	// The next group opens well past one frame, as it would after a pause.
	live.track
		.write(raw_frame(500_000, &[0x01, 0x02, 0x03, 0x04], true))
		.unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert!(fragment.independent, "audio fragments are always independent");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 1)]);
	// An AAC frame is 1024 samples, so the catalog fallback is the real duration.
	assert!(
		(fragment.duration.as_secs_f64() - 1024.0 / 44100.0).abs() < 1e-4,
		"expected one AAC frame of duration, got {:?}",
		fragment.duration
	);
}

#[test]
fn synthesize_opus_trak_preserves_pre_skip() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let head = crate::codec::opus::Config::new(48_000, 2)
		.with_pre_skip(312)
		.encode()
		.unwrap();
	let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	config.description = Some(head);

	let trak = super::synthesize_audio_trak(1, 48_000, &config).expect("synthesize Opus trak");
	let opus = match &trak.mdia.minf.stbl.stsd.codecs[0] {
		mp4_atom::Codec::Opus(opus) => opus,
		other => panic!("expected Opus sample entry, got {other:?}"),
	};
	assert_eq!(opus.dops.pre_skip, 312);
}

/// An OpusHead that contradicts the catalog's channel count is refused rather than
/// written beside it, so the sample entry and dOps can't disagree.
#[test]
fn synthesize_opus_trak_refuses_a_contradicting_head() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	config.description = Some(crate::codec::opus::Config::new(48_000, 1).encode().unwrap());

	let err = super::synthesize_audio_trak(1, 48_000, &config).unwrap_err();
	assert!(matches!(err, super::Error::OpusChannelCount { catalog: 2, head: 1 }));
}

/// A family 3 head carries a demixing matrix that dOps has no room for, so it is refused
/// rather than written as a channel table.
#[test]
fn synthesize_opus_trak_refuses_mapping_family_three() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut head = crate::codec::opus::Config::new(48_000, 2).encode().unwrap().to_vec();
	head[18] = 3; // channel mapping family
	head.extend_from_slice(&[1, 1, 0, 1]); // read as a table: one coupled stream feeding both channels
	let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	config.description = Some(head.into());

	let err = super::synthesize_audio_trak(1, 48_000, &config).unwrap_err();
	assert!(matches!(
		err,
		super::Error::Opus(crate::codec::opus::Error::UnsupportedMappingFamily(3))
	));
}

/// Without a description, surround writes the family 1 Vorbis mapping the TS importer
/// assumes, since family 0 covers only mono and stereo. Past family 1's 8 channels, or a
/// declared layout such as ambisonics, is refused rather than mapped to speakers.
#[test]
fn synthesize_opus_trak_without_a_head_maps_surround_in_vorbis_order() {
	use hang::catalog::{AudioCodec, AudioConfig};

	for channels in 1..=8u8 {
		let config = AudioConfig::new(AudioCodec::Opus, 48_000, channels as u32);
		let trak = super::synthesize_audio_trak(1, 48_000, &config).expect("synthesize Opus trak");
		let opus = match &trak.mdia.minf.stbl.stsd.codecs[0] {
			mp4_atom::Codec::Opus(opus) => opus,
			other => panic!("expected Opus sample entry, got {other:?}"),
		};
		assert_eq!(opus.dops.output_channel_count, channels);
		let expected = (channels > 2).then(|| {
			let mapping = crate::codec::opus::Mapping::vorbis(channels).unwrap();
			mp4_atom::OpusChannelMapping {
				family: 1,
				stream_count: mapping.streams(),
				coupled_count: mapping.coupled(),
				channel_mapping: mapping.table().to_vec(),
			}
		});
		assert_eq!(opus.dops.channel_mapping, expected, "{channels} channels");
	}

	let ambisonic = |channels| {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, channels);
		config.layout = Some(hang::catalog::AudioLayout::Ambisonic);
		config
	};
	for (channels, config) in [
		(9, AudioConfig::new(AudioCodec::Opus, 48_000, 9)),
		(256, AudioConfig::new(AudioCodec::Opus, 48_000, 256)),
		(4, ambisonic(4)),
	] {
		let err = super::synthesize_audio_trak(1, 48_000, &config).unwrap_err();
		assert!(
			matches!(err, super::Error::Opus(crate::codec::opus::Error::UnsupportedChannelCount(c)) if c == channels),
			"{config:?}"
		);
	}
}

/// A legacy FLAC rendition (no init segment) synthesizes a `fLaC` sample entry
/// whose `dfLa` STREAMINFO is rebuilt from the catalog description.
#[test]
fn synthesize_flac_trak() {
	let description = crate::codec::flac::Config {
		min_block_size: 4096,
		max_block_size: 4096,
		min_frame_size: 0,
		max_frame_size: 0,
		sample_rate: 96_000,
		channel_count: 2,
		bits_per_sample: 24,
		total_samples: 0,
		md5: [0; 16],
	}
	.description();

	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Flac, 96_000, 2);
	config.description = Some(description);

	let trak = super::synthesize_audio_trak(1, 96_000, &config).expect("synthesize FLAC trak");
	let codec = &trak.mdia.minf.stbl.stsd.codecs[0];
	let mp4_atom::Codec::Flac(flac) = codec else {
		panic!("expected a FLAC sample entry, got {codec:?}");
	};

	let stream_info = flac
		.dfla
		.blocks
		.iter()
		.find_map(|b| match b {
			mp4_atom::FlacMetadataBlock::StreamInfo {
				sample_rate,
				num_channels_minus_one,
				..
			} => Some((*sample_rate, *num_channels_minus_one)),
			_ => None,
		})
		.expect("STREAMINFO block");
	// STREAMINFO carries the real 96 kHz rate even though the 16.16 audio box can't.
	assert_eq!(stream_info, (96_000, 1));
}

/// Three GOPs of three 30 fps frames and twelve 20 ms Opus packets cut into groups of
/// `group` packets, exported whole: the `(track, samples)` of every fragment, with the
/// init's `(video, audio)` track ids.
async fn export_av(group: u64) -> (Vec<(u32, usize)>, (u32, u32)) {
	let (mut live, mut audio) = live_av();
	for i in 0..9u64 {
		live.track.write(video_frame(i * 33_000, i % 3 == 0)).unwrap();
	}
	for i in 0..12u64 {
		audio
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i % group == 0))
			.unwrap();
	}
	live.track.finish_in_place().unwrap();
	let _finished = audio.finish().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let ids = track_ids(&init);

	let fragments = drain_now(&mut exporter).await;
	assert_each_track_ascends(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);
	let counts = fragments
		.iter()
		.map(|fragment| {
			let trafs = traf_samples(&fragment.data);
			assert_eq!(trafs.len(), 1, "expected one traf per fragment");
			trafs[0]
		})
		.collect();
	(counts, ids)
}

/// A publisher that cut its audio groups on the video GOP gets a file whose audio
/// fragments line up with the video ones, and the exporter did nothing to arrange it.
#[tokio::test(start_paused = true)]
async fn aligned_audio_groups_give_aligned_fragments() {
	let (counts, (video, audio)) = export_av(5).await;
	let mut per_track: std::collections::BTreeMap<u32, Vec<usize>> = std::collections::BTreeMap::new();
	for (id, samples) in counts {
		per_track.entry(id).or_default().push(samples);
	}
	assert_eq!(per_track[&video], vec![3, 3, 3]);
	assert_eq!(per_track[&audio], vec![5, 5, 2]);
}

/// A live encoder cuts one group per packet, so its file carries one audio fragment
/// per packet: the wire's boundaries, not ones the exporter made up, and nothing left
/// buffered behind the video.
#[tokio::test(start_paused = true)]
async fn per_packet_audio_groups_give_per_packet_fragments() {
	let (counts, (video, audio)) = export_av(1).await;
	let video_fragments: Vec<usize> = counts.iter().filter(|(id, _)| *id == video).map(|(_, n)| *n).collect();
	let audio_fragments: Vec<usize> = counts.iter().filter(|(id, _)| *id == audio).map(|(_, n)| *n).collect();
	assert_eq!(video_fragments, vec![3, 3, 3]);
	assert_eq!(audio_fragments, vec![1; 12]);
}

/// A video track that ends while the audio plays on must not leave its last GOP
/// behind the whole rest of the audio.
///
/// A source with another packet always ready (a recording, a fetch) hands back a
/// fragment on every poll, so the exporter never reaches the idle step that drains a
/// finished track's buffer. The video's tail would then land after every audio
/// fragment, however long the audio runs on: a `tfdt` inversion with no bound on it.
#[tokio::test(start_paused = true)]
async fn video_that_ends_first_writes_its_tail_in_order() {
	let (mut live, mut audio) = live_av();

	// Two 30 fps GOPs of three frames each, and then the video ends.
	for i in 0..6u64 {
		live.track.write(video_frame(i * 33_000, i % 3 == 0)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	// The audio runs on for another half second in 100 ms groups, always ready.
	for i in 0..30u64 {
		audio
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i % 5 == 0))
			.unwrap();
	}

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let (video_id, audio_id) = track_ids(&init);

	let fragments = drain_now(&mut exporter).await;
	assert_ascending_starts(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);

	let counts: Vec<(u32, usize)> = fragments
		.iter()
		.map(|fragment| traf_samples(&fragment.data)[0])
		.collect();
	// The video tail goes out as soon as the video ends, right after the audio group
	// that overlaps its first GOP; the open audio group at the end stays buffered.
	assert_eq!(
		counts,
		vec![
			(video_id, 3),
			(audio_id, 5),
			(video_id, 3),
			(audio_id, 5),
			(audio_id, 5),
			(audio_id, 5),
			(audio_id, 5),
		],
		"the video tail must not trail the audio",
	);
}

/// Assert the fragments' start times never go backwards, across every track.
fn assert_ascending_starts(init: &Bytes, fragments: &[crate::container::fmp4::Fragment]) {
	let starts = fragment_starts(init, fragments);
	for pair in starts.windows(2) {
		let [(previous_id, previous), (id, start)] = pair else {
			unreachable!();
		};
		assert!(
			start >= previous,
			"track {id} starts at {start}s after track {previous_id} started at {previous}s: {starts:?}",
		);
	}
}

/// Length-prefix each NAL with a 4-byte big-endian length.
fn length_prefixed(nals: &[&[u8]]) -> Vec<u8> {
	let mut out = Vec::new();
	for nal in nals {
		out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
		out.extend_from_slice(nal);
	}
	out
}

/// Sample payloads of one video fragment. The timescale only converts timestamps.
fn video_payloads(fragment: &crate::container::fmp4::Fragment) -> Vec<Bytes> {
	super::decode(
		fragment.data.clone(),
		None,
		super::Track::new(moq_net::Timescale::new(30_000).unwrap(), super::Kind::Video),
	)
	.expect("decode fragment")
	.into_iter()
	.map(|frame| frame.payload)
	.collect()
}

/// An AAC catalog's `bitrate` lands in the esds as a hint decoders ignore, so changing it
/// keeps the track.
#[tokio::test(start_paused = true)]
async fn aac_bitrate_churn_keeps_the_track() {
	use hang::catalog::{AAC, AudioConfig};

	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(
		crate::codec::aac::Config {
			profile: 2,
			sample_rate: 44100,
			channel_count: 2,
		}
		.encode()
		.unwrap(),
	);
	let mut live = Live::audio(config);
	let name = live.track.name().to_string();
	live.track.write(raw_frame(0, &[0x01, 0x02, 0x03, 0x04], true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.get_mut(&name)
		.unwrap()
		.bitrate = Some(64_000);
	live.track
		.write(raw_frame(23_000, &[0x01, 0x02, 0x03, 0x04], true))
		.unwrap();
	live.track
		.write(raw_frame(46_000, &[0x01, 0x02, 0x03, 0x04], true))
		.unwrap();
	assert!(!drain_now(&mut exporter).await.is_empty(), "the audio keeps flowing");
}

/// An Annex-B keyframe with new parameter sets stays on the catalog-derived sample
/// entry. The new SPS goes out in the sample, beside the PPS this GOP kept.
#[tokio::test(start_paused = true)]
async fn a_new_parameter_set_stays_in_band() {
	let mut live = Live::avc3();
	let sps2: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xee];
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(annexb_frame(33_000, &[sps2, PPS, IDR])).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mp4_atom::Codec::Avc3(avc3) = video_codec(&init) else {
		panic!("expected an avc3 sample entry");
	};
	assert!(avc3.avcc.sequence_parameter_sets.is_empty());

	let fragments = drain_now(&mut exporter).await;
	let payloads: Vec<Bytes> = fragments.iter().flat_map(video_payloads).collect();
	assert_eq!(
		payloads,
		vec![
			Bytes::from(length_prefixed(&[SPS, PPS, IDR])),
			Bytes::from(length_prefixed(&[sps2, PPS, IDR])),
		]
	);
}

/// A group that opens with its parameter sets as their own frame still yields a sync
/// sample carrying them: the absorbed frame's keyframe flag moves to the picture after it.
/// When that picture is a keyframe anyway (it opened the next group), the flag is spent
/// there and the delta after it stays a delta.
async fn split_parameter_sets_keep_the_sync_point(
	live: impl Fn() -> Live,
	aud: &[u8],
	sets: &[&[u8]],
	idr: &[u8],
	delta: &[u8],
) {
	for idr_opens_group in [false, true] {
		split_parameter_sets_case(live(), idr_opens_group, aud, sets, idr, delta).await;
	}
}

async fn split_parameter_sets_case(
	mut live: Live,
	idr_opens_group: bool,
	aud: &[u8],
	sets: &[&[u8]],
	idr: &[u8],
	delta: &[u8],
) {
	let frame = |timestamp_us, nals: &[&[u8]], keyframe| crate::container::Frame {
		keyframe,
		..annexb_frame(timestamp_us, nals)
	};
	let mut leading = vec![aud];
	leading.extend_from_slice(sets);
	live.track.write(frame(0, &leading, true)).unwrap();
	live.track.write(frame(0, &[idr], idr_opens_group)).unwrap();
	live.track.write(frame(33_000, &[delta], false)).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	let samples: Vec<(Bytes, bool)> = drain_now(&mut exporter)
		.await
		.iter()
		.flat_map(|fragment| {
			super::decode(
				fragment.data.clone(),
				None,
				super::Track::new(moq_net::Timescale::new(30_000).unwrap(), super::Kind::Video),
			)
			.expect("decode fragment")
		})
		.map(|frame| (frame.payload, frame.keyframe))
		.collect();

	// The delimiter is not a parameter set, so it leaves with the absorbed frame.
	let mut keyframe = sets.to_vec();
	keyframe.push(idr);
	assert_eq!(
		samples,
		vec![
			(Bytes::from(length_prefixed(&keyframe)), true),
			(Bytes::from(length_prefixed(&[delta])), false),
		],
		"idr_opens_group: {idr_opens_group}"
	);
}

#[tokio::test(start_paused = true)]
async fn split_h264_parameter_sets_keep_the_sync_point() {
	const AUD: &[u8] = &[0x09, 0xf0];
	const DELTA: &[u8] = &[0x61, 0xe0, 0x12, 0x34];
	split_parameter_sets_keep_the_sync_point(Live::avc3, AUD, &[SPS, PPS], IDR, DELTA).await;
}

#[tokio::test(start_paused = true)]
async fn split_h265_parameter_sets_keep_the_sync_point() {
	use crate::codec::h265::fixtures::{PPS, SPS, VPS};
	use hang::catalog::{Container, H265, VideoConfig};

	const AUD: &[u8] = &[0x46, 0x01];
	const IDR: &[u8] = &[0x26, 0x01, 0xaf, 0x08];
	const DELTA: &[u8] = &[0x02, 0x01, 0xd0, 0x11];

	let live = || {
		Live::new(".hevc", |catalog, name| {
			let mut config = VideoConfig::new(H265 {
				in_band: true,
				profile_space: 0,
				profile_idc: 1,
				profile_compatibility_flags: [0x60, 0, 0, 0],
				tier: hang::catalog::Tier::Main,
				level_idc: 93,
				constraint_flags: [0x90, 0, 0, 0, 0, 0],
			});
			config.coded_width = Some(320);
			config.coded_height = Some(240);
			config.container = Container::Legacy;
			catalog.modify(None).unwrap().video.renditions.insert(name, config);
		})
	};
	split_parameter_sets_keep_the_sync_point(live, AUD, &[VPS, SPS, PPS], IDR, DELTA).await;
}

/// A source that never sends its parameter sets can't make the other tracks' media pile up:
/// each holds at most its share and leaves the rest to the transport, and the export fails,
/// naming the track, once the local clock passes the wait. Publisher timestamps play no
/// part, so frozen ones and an audio group that never closes fail the same way.
#[tokio::test(start_paused = true)]
async fn a_track_that_never_describes_itself_fails() {
	const IDR_ONLY: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
	// Two packets a second, so the audio passes its share before the wait runs out.
	const PACKET: usize = 1 << 20;
	let share = crate::container::consumer::DEFAULT_MAX_BUFFER;

	for (frozen, cut) in [(false, true), (true, true), (false, false)] {
		let (mut live, mut audio) = live_av();
		let video = live.track.name().to_string();
		// The baseline catalog would init before this IDR, which carries no SPS.
		wait_for_sps(&mut live);
		live.track.write(raw_frame(0, IDR_ONLY, true)).unwrap();
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));

		// Live audio, one second at a time, up to the wait.
		let mut held = 0;
		for second in 0..30u64 {
			for i in 0..2u64 {
				let at = if frozen { 0 } else { second * 1_000_000 + i * 500_000 };
				let keyframe = cut || (second == 0 && i == 0);
				let mut frame = raw_frame(at, OPUS, keyframe);
				let mut payload = vec![0; PACKET];
				payload[..OPUS.len()].copy_from_slice(OPUS);
				frame.payload = payload.into();
				audio.write(frame).unwrap();
			}
			assert!(
				kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
					.await
					.is_err(),
				"a chunk or an error before the wait ran out (second {second}, frozen {frozen}, cut {cut})"
			);
			held = exporter.held();
			assert!(held <= share + 2 * PACKET, "the export held {held} bytes");
			tokio::time::advance(std::time::Duration::from_secs(1)).await;
		}
		assert!(
			held + 2 * PACKET > share,
			"the audio never reached its share: {held} bytes"
		);

		let err = error_now(&mut exporter).await;
		assert!(
			matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackUndescribed(names)) if *names == [video]),
			"{err:?}"
		);
	}
}

/// The exporter re-fragments decoded samples, so a passthrough CMAF fragment whose `tfdt`
/// still carries its source PTS exports at its moq-lite frame timestamp, B-frame order kept.
#[tokio::test(start_paused = true)]
async fn cmaf_source_exports_at_the_frame_timestamp() {
	// A long interior decode delta doesn't extend the last presentation slot.
	check_cmaf_timing(100_000, 20_000, 140).await;
	check_cmaf_timing(40_000, 100_000, 220).await;
}

async fn check_cmaf_timing(interior: u64, tail: u64, end_ms: u64) {
	use hang::catalog::{Container, VideoCodec, VideoConfig};

	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	let trak = super::synthesize_video_trak(1, 1_000_000, &config, None).unwrap();
	let trex = mp4_atom::Trex {
		track_id: 1,
		default_sample_description_index: 1,
		..Default::default()
	};
	config.container = Container::Cmaf {
		init: super::encode_init(None, vec![trak], vec![trex]).unwrap(),
	};

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast.create_track("video", timed()).unwrap();
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("video".into(), config);

	let source = 3_600_000_000;
	let sample = |micros: u64, duration, keyframe: bool| crate::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(micros).unwrap(),
		decode: None,
		payload: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
		keyframe,
		duration: Some(moq_net::Timestamp::from_micros(duration).unwrap()),
	};
	let samples = [
		sample(source, 40_000, true),
		sample(source + 120_000, interior, false),
		sample(source + 40_000, 40_000, false),
		sample(source + 80_000, tail, false),
	];
	let info = super::FragmentInfo {
		timescale: moq_net::Timescale::MICRO,
		track_id: 1,
		sequence_number: 0,
		kind: super::Kind::Video,
	};
	let fragment = super::encode_fragment(info, &samples).unwrap();

	let mut group = Lazy::new(&track);
	group
		.write_frame(moq_net::Timestamp::from_secs(10).unwrap(), fragment)
		.unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();

	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = crate::container::fmp4::Export::new(crate::source::announced(&consumer).await, catalog_stream)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;

	let scale = moq_net::Timescale::new(timescale(&init).into()).unwrap();
	let presented: Vec<u128> = fragments
		.into_iter()
		.flat_map(|fragment| super::decode(fragment.data, None, super::Track::new(scale, super::Kind::Video)).unwrap())
		.map(|sample| sample.timestamp.as_micros().unwrap())
		.collect();
	assert_eq!(presented, [10_000_000, 10_120_000, 10_040_000, 10_080_000]);

	let stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut mp4 = crate::container::mp4::Export::new(crate::source::announced(&consumer).await, stream);
	let mut file = mp4.next().await.unwrap().unwrap().to_vec();
	file.extend_from_slice(&mp4.next().await.unwrap().unwrap());
	let mut repaired = file.clone();
	crate::container::mp4::repair(&mut Cursor::new(&file), &[])
		.unwrap()
		.unwrap()
		.write_to(&mut repaired)
		.unwrap();
	mp4.finish(&[]).unwrap().unwrap().write_to(&mut file).unwrap();
	assert_eq!(file, repaired);
	let mut cursor = Cursor::new(file.as_slice());
	let movie = loop {
		if let mp4_atom::Any::Moov(movie) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap().unwrap() {
			break movie;
		}
	};
	assert_eq!(
		movie.mvhd.duration.unwrap() * 1000,
		end_ms * u64::from(movie.mvhd.timescale)
	);
}

/// A later keyframe that omits its parameter sets gets the cached set length-prefixed
/// back in front of the slice.
#[tokio::test(start_paused = true)]
async fn a_bare_keyframe_is_prefixed_with_cached_parameter_sets() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(annexb_frame(33_000, &[IDR])).unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	let fragments = drain_now(&mut exporter).await;
	let payloads: Vec<Bytes> = fragments.iter().flat_map(video_payloads).collect();
	assert_eq!(
		payloads,
		vec![
			Bytes::from(length_prefixed(&[SPS, PPS, IDR])),
			Bytes::from(length_prefixed(&[SPS, PPS, IDR])),
		]
	);
}

/// A returning Annex-B rendition is matched on the catalog record, so a restarted
/// encoder's new SPS does not end the export.
#[tokio::test(start_paused = true)]
async fn a_returning_rendition_may_restart_its_sps() {
	let mut live = Live::avc3();
	let name = live.track.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	let config = live
		.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.remove(&name)
		.unwrap();
	drain_now(&mut exporter).await;
	let sps2: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xee];
	live.track.write(annexb_frame(1_000_000, &[sps2, PPS, IDR])).unwrap();
	live.catalog.modify(None).unwrap().video.renditions.insert(name, config);
	drain_now(&mut exporter).await;
	// The next keyframe flushes the restarted one.
	live.track.write(video_frame(1_033_000, true)).unwrap();
	let fragments = drain_now(&mut exporter).await;
	assert!(
		fragments.iter().any(|fragment| video_payloads(fragment)
			.iter()
			.any(|payload| payload.as_ref() == length_prefixed(&[sps2, PPS, IDR]))),
		"the restarted SPS is written"
	);
}

/// A Legacy avc3 track with a full avcC, as the fMP4 import publishes an avc3 sample entry,
/// passes its samples through with their in-band parameter sets, so it exports as avc3 again.
#[tokio::test(start_paused = true)]
async fn avc3_with_a_record_exports_as_avc3() {
	use hang::catalog::{Container, H264, VideoConfig};

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let description = avcc.clone();
	let mut live = Live::new(".avc3", move |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		config.container = Container::Legacy;
		config.description = Some(description);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	live.track
		.write(crate::container::Frame {
			timestamp: moq_net::Timestamp::from_micros(0).unwrap(),
			decode: None,
			payload: length_prefixed(&[SPS, PPS, IDR]).into(),
			keyframe: true,
			duration: None,
		})
		.unwrap();
	live.track.finish_in_place().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mp4_atom::Codec::Avc3(avc3) = video_codec(&init) else {
		panic!("expected an avc3 sample entry");
	};
	assert_eq!(avc3.avcc.sequence_parameter_sets[0].as_slice(), SPS);
}

/// Export `bbb5s_cbr.ts` (HEVC with B-pyramids, and Opus) cut at `cap`, returning the init
/// segment and every fragment it writes.
async fn export_reordered_clip(cap: Option<std::time::Duration>) -> (Bytes, Vec<crate::container::fmp4::Fragment>) {
	let data = include_bytes!("../ts/test_data/bbb5s_cbr.ts");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = crate::container::fmp4::Export::new(crate::source::announced(&consumer).await, catalog_stream)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_fragment_duration(cap);
	let mut init = None;
	let mut fragments = Vec::new();
	// The tracks finished, but the broadcast stays up: the export is done once it goes quiet.
	while let Ok(next) = kio::clock::timeout(RECORDING_MAX_DELAY * 4, exporter.next_chunk()).await {
		let Some(chunk) = next.expect("exporter failed") else {
			break;
		};
		match chunk {
			crate::container::fmp4::Chunk::Init(bytes) => init = Some(bytes),
			crate::container::fmp4::Chunk::Fragment(fragment) => fragments.push(fragment),
		}
	}
	(init.expect("an init segment"), fragments)
}

/// Every track's media timescale, by track id, from an init segment.
fn track_scales(init: &Bytes) -> std::collections::BTreeMap<u32, moq_net::Timescale> {
	let mut cursor = Cursor::new(init.as_ref());
	let mut scales = std::collections::BTreeMap::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			for trak in &moov.trak {
				let scale = moq_net::Timescale::new(trak.mdia.mdhd.timescale.into()).unwrap();
				scales.insert(trak.tkhd.track_id, scale);
			}
		}
	}
	scales
}

/// Every sample's presentation time in microseconds, by track id, in decode order.
fn presentation_times(
	init: &Bytes,
	fragments: &[crate::container::fmp4::Fragment],
) -> std::collections::BTreeMap<u32, Vec<u128>> {
	let scales = track_scales(init);
	let mut times: std::collections::BTreeMap<u32, Vec<u128>> = Default::default();
	for fragment in fragments {
		let id = super::first_traf(&fragment.data).tfhd.track_id;
		let kind = if id == 1 {
			super::Kind::Video
		} else {
			super::Kind::Audio
		};
		let track = super::Track::new(scales[&id], kind);
		let samples = super::decode(fragment.data.clone(), None, track).expect("decode fragment");
		times
			.entry(id)
			.or_default()
			.extend(samples.iter().map(|sample| sample.timestamp.as_micros().unwrap()));
	}
	times
}

/// The warnings ffprobe prints reading every packet of an fMP4 file.
fn ffprobe_warnings(file: Vec<u8>) -> String {
	use std::io::Write;

	let mut child = std::process::Command::new("ffprobe")
		.args([
			"-v",
			"warning",
			"-show_entries",
			"packet=pts,dts",
			"-of",
			"csv",
			"-i",
			"pipe:0",
		])
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.expect("ffprobe is in the dev shell");
	let mut stdin = child.stdin.take().unwrap();
	let writer = std::thread::spawn(move || stdin.write_all(&file));
	let output = child.wait_with_output().unwrap();
	writer.join().unwrap().expect("feed ffprobe");
	assert!(output.status.success(), "ffprobe failed");
	String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Fragments shorter than a GOP of B-frame video continue the decode timeline instead of
/// anchoring at a reference frame that presents after the B-frames decoded next, and time each
/// sample by the cadence rather than the gap to that reference. Each track's `tfdt` then starts
/// at or after where its previous fragment ended, every sample presents when it does in the
/// whole-GOP export, and ffprobe reads the file without complaint.
#[tokio::test(start_paused = true)]
async fn reordered_video_cut_inside_a_gop_keeps_decode_times_increasing() {
	let video = |fragments: &[crate::container::fmp4::Fragment]| {
		fragments
			.iter()
			.filter(|fragment| super::first_traf(&fragment.data).tfhd.track_id == 1)
			.count()
	};
	let (init, whole) = export_reordered_clip(None).await;
	let reference = presentation_times(&init, &whole);
	assert!(
		reference[&1].windows(2).any(|pair| pair[1] < pair[0]),
		"the clip's video must reorder"
	);

	for cap in [std::time::Duration::ZERO, std::time::Duration::from_millis(100)] {
		let (init, fragments) = export_reordered_clip(Some(cap)).await;
		assert!(video(&fragments) > video(&whole), "{cap:?} must cut inside a GOP");

		let mut ends = std::collections::BTreeMap::new();
		for fragment in &fragments {
			let traf = super::first_traf(&fragment.data);
			let start = traf.tfdt.expect("a tfdt").base_media_decode_time;
			let span: u64 = traf.trun[0]
				.samples
				.iter()
				.map(|sample| u64::from(sample.duration.expect("a sample duration")))
				.sum();
			if let Some(end) = ends.insert(traf.tfhd.track_id, start + span) {
				assert!(
					start >= end,
					"{cap:?}: track {} decodes from {start} before its previous fragment ended at {end}",
					traf.tfhd.track_id,
				);
			}
		}

		assert_eq!(
			presentation_times(&init, &fragments),
			reference,
			"{cap:?}: every sample presents as in the whole-GOP export"
		);

		let mut file = init.to_vec();
		for fragment in &fragments {
			file.extend_from_slice(&fragment.data);
		}
		assert_eq!(ffprobe_warnings(file), "", "{cap:?}");
	}
}

/// A recorder may fall a long way behind without losing anything, yet starts at the live edge:
/// [`Delay::min`](crate::container::Delay::min) places the start and
/// [`Delay::max`](crate::container::Delay::max) only bounds the skips. Leaving the min unstated
/// starts as far back as the max reaches.
#[tokio::test(start_paused = true)]
#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
async fn the_start_follows_the_min_delay_apart_from_the_skip_budget() {
	for (min, expected) in [(Some(std::time::Duration::ZERO), 3), (None, 30)] {
		let mut live = Live::avc3();
		for i in 0..30u64 {
			live.track.write(video_frame(i * 33_000, i % 3 == 0)).unwrap();
		}
		live.track.end().unwrap();

		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(
				crate::container::Delay::default()
					.with_min(min)
					.with_max(RECORDING_MAX_DELAY),
			);
		chunk_now(&mut exporter).await.init().expect("init");
		assert!(exporter.stats().tracks.is_empty(), "the init writes no samples");
		let fragments = drain_now(&mut exporter).await;
		let samples: usize = samples_per_track(&fragments).values().sum();
		assert_eq!(samples, expected, "min {min:?}");
		assert_stats_match(&exporter, &fragments);
	}
}

#[tokio::test(start_paused = true)]
async fn declared_departure_skips_only_forced_groups() {
	check_departure(&[160, 240], &[80, 120, 200], &[160, 240, 320]).await;
	check_departure(&[0, 160, 80], &[120, 200], &[0, 160, 80, 120, 200, 320]).await;
}

async fn check_departure(before: &[u64], after: &[u64], expected: &[u64]) {
	let mut live = Live::avc3();
	let name = live.track.name().to_string();
	live.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut(&name)
		.unwrap()
		.reorder = Some(2);
	for (i, ms) in before.iter().enumerate() {
		live.track.write(video_frame(ms * 1000, i == 0)).unwrap();
	}
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut export).await.init().unwrap();
	let mut fragments = drain_now(&mut export).await;
	let config = live
		.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.remove(&name)
		.unwrap();
	fragments.extend(drain_now(&mut export).await);
	assert_eq!(presentation_times(&init, &fragments)[&1].len(), before.len());
	live.catalog.modify(None).unwrap().video.renditions.insert(name, config);
	for ms in after {
		live.track.write(video_frame(ms * 1000, false)).unwrap();
	}
	fragments.extend(drain_now(&mut export).await);
	live.track.write(video_frame(320_000, true)).unwrap();
	live.track.finish_in_place().unwrap();
	fragments.extend(drain_now(&mut export).await);
	let mut end = 0;
	for fragment in &fragments {
		let traf = super::first_traf(&fragment.data);
		let start = traf.tfdt.unwrap().base_media_decode_time;
		assert!(start >= end);
		end = start
			+ traf.trun[0]
				.samples
				.iter()
				.map(|s| u64::from(s.duration.unwrap()))
				.sum::<u64>();
	}
	assert_eq!(
		presentation_times(&init, &fragments)[&1],
		expected.iter().map(|&ms| u128::from(ms) * 1000).collect::<Vec<_>>()
	);
}

/// A 160 ms stall survives even one-sample fragments at a catalog cadence of 33 ms.
/// The first two slots put DTS 160 ms before zero. Only decode time moves.
#[tokio::test(start_paused = true)]
async fn declared_slots_survive_a_stall_and_an_exact_repeat() {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = Some(2);
	}
	for (index, ms) in [0, 160, 80, 40, 120, 440, 360, 320, 400, 400, 600, 680, 640]
		.into_iter()
		.enumerate()
	{
		live.track
			.write(video_frame(ms * 1000, index == 0 || index == 10))
			.unwrap();
	}
	live.track.finish_in_place().unwrap();
	live.catalog.finish().unwrap();
	let mut export = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_secs(1)))
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut export).await.init().unwrap();
	let fragments = drain_now(&mut export).await;
	let mut timing = Vec::new();
	for fragment in fragments {
		let traf = super::first_traf(&fragment.data);
		let dts = traf.tfdt.unwrap().base_media_decode_time as i64;
		let sample = traf.trun[0].samples.iter().next().unwrap();
		timing.push((dts, dts + sample.cts.unwrap_or(0), sample.duration.unwrap()));
	}
	let decode = [0, 80, 160, 200, 240, 280, 320, 480, 520, 560, 680, 720, 760];
	let present = [0, 160, 80, 40, 120, 440, 360, 320, 400, 400, 600, 680, 640];
	assert_eq!(timing.len(), decode.len());
	for (i, &(dts, pts, duration)) in timing.iter().enumerate() {
		assert_eq!(pts, present[i] * 30 + i64::from(i == 9));
		assert_eq!(dts, decode[i] * 30, "sample {i}");
		if let Some(next) = timing.get(i + 1) {
			assert!(dts + i64::from(duration) <= next.0);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn declared_mp4_ends_one_picture_after_the_last_presentation() {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = Some(1);
		config.framerate = Some(25.0);
	}
	for ms in [0, 120, 40, 80, 1200, 1120, 1160] {
		live.track.write(video_frame(ms * 1000, ms == 0)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	live.catalog.finish().unwrap();
	let mut export = crate::container::mp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	let mut file = Vec::new();
	while let Some(bytes) = export.next().await.unwrap() {
		file.extend_from_slice(&bytes);
	}
	export.finish(&[]).unwrap().unwrap().write_to(&mut file).unwrap();
	let mut cursor = Cursor::new(file.as_slice());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		if let mp4_atom::Any::Moov(moov) = atom {
			assert_eq!(
				moov.mvhd.duration.unwrap() * 1000 / u64::from(moov.mvhd.timescale),
				1240
			);
			return;
		}
	}
	panic!("missing moov");
}

#[tokio::test(start_paused = true)]
async fn declared_gop_tails_do_not_accumulate_drift() {
	for (depth, period, jitter) in [(1, 16667, 0), (0, 33000, 1000)] {
		let mut live = Live::avc3();
		for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
			config.reorder = Some(depth);
			config.framerate = None;
		}
		for i in 0..32 {
			live.track
				.write(video_frame(
					i * period + if i % 4 == 3 { jitter } else { 0 },
					i % 4 == 0,
				))
				.unwrap();
			if i % 4 == 3 {
				live.track.cut_unended().unwrap();
			}
		}
		live.track.finish_in_place().unwrap();
		live.catalog.finish().unwrap();
		let mut export = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_secs(2)))
			.with_fragment_duration(std::time::Duration::ZERO);
		chunk_now(&mut export).await.init().unwrap();
		let fragments = drain_now(&mut export).await;
		assert_eq!(fragments.len(), 32);
		for (i, fragment) in fragments.iter().enumerate() {
			let traf = super::first_traf(&fragment.data);
			let offset = traf.trun[0].samples.iter().next().unwrap().cts.unwrap_or(0);
			// At 90 kHz the only overshoot can be the previous group's
			// one millisecond of jitter. The next slot absorbs it.
			let allowed = if depth == 0 && i % 4 == 0 { 90 } else { 1 };
			assert!(offset.abs() <= allowed, "depth {depth} frame {i} offset {offset}");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn marker_times_only_the_trailing_presentation_slot() {
	check_marker(Some(1)).await;
	check_marker(None).await;
}

async fn check_marker(depth: Option<u8>) {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = depth;
		config.framerate = Some(25.0);
	}
	let mut subscriber = live.track.track().subscribe(None).ordered();
	let mut muxer = super::Muxer::video(
		live.catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.values()
			.next()
			.unwrap(),
	)
	.unwrap();
	for ms in [0, 120, 40, 80] {
		live.track.write(video_frame(ms * 1000, ms == 0)).unwrap();
	}
	// Equal-time markers leave the duration open. The later bound must still
	// use the highest PTS from before the read parked, not the last B-frame.
	let mut group = subscriber.next_group().await.unwrap().unwrap();
	let mut read = Box::pin(muxer.read(&mut group));
	assert!(futures_util::poll!(&mut read).is_pending());
	for us in [120_000, 120_000, 160_000] {
		let mut marker = video_frame(us, false);
		marker.payload = Default::default();
		live.track.write(marker).unwrap();
	}
	live.track.finish_in_place().unwrap();
	live.catalog.finish().unwrap();
	let frames = read.await.unwrap();
	assert_eq!(frames.last().unwrap().duration.unwrap().as_micros().unwrap(), 40_000);
	let fetched = muxer.fragment(0, &frames, None).unwrap();
	assert_eq!(super::sample_durations(&fetched).last(), Some(&Some(1000)));
	let mut export = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut export).await.init().unwrap();
	let fragments = drain_now(&mut export).await;
	assert_eq!(super::sample_durations(&fragments[0].data).last(), Some(&Some(1000)));
}

#[tokio::test(start_paused = true)]
async fn video_group_start_respects_the_previous_decode_end() {
	check_group_start(Live::avc3(), video_frame).await;
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = Some(0);
	}
	check_group_start(live, video_frame).await;
}

#[tokio::test(start_paused = true)]
async fn audio_group_start_respects_the_previous_decode_end() {
	use hang::catalog::{AudioCodec, AudioConfig};
	check_group_start(Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2)), |us, key| {
		raw_frame(us, &[0x08, 0xaa], key)
	})
	.await;
}

async fn check_group_start(mut live: Live, frame: impl Fn(u64, bool) -> crate::container::Frame) {
	// The next keyframe presents later, but rounds to the previous sample's tick.
	for (us, key) in [(0, true), (20_000, false), (20_001, true), (1_000_000, true)] {
		live.track.write(frame(us, key)).unwrap();
	}
	live.track.end().unwrap();
	let mut export = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut export).await.init().unwrap();
	let fragments = drain_now(&mut export).await;
	assert_eq!(fragments.len(), 3);
	let scale = track_scales(&init)[&1].as_u64();
	let mut producer = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::fmp4::Import::new(producer, catalog.reserve());
	import.decode(&init).unwrap();
	let mut end = 0;
	for (fragment, pts) in fragments.iter().zip([0, scale / 50, scale]) {
		let traf = super::first_traf(&fragment.data);
		let start = traf.tfdt.unwrap().base_media_decode_time;
		assert_eq!(start, pts.max(end));
		let offset = traf.trun[0].samples.iter().next().unwrap().cts.unwrap_or_default();
		assert_eq!(i128::from(start) + i128::from(offset), i128::from(pts));
		end = start
			+ traf.trun[0]
				.samples
				.iter()
				.map(|s| u64::from(s.duration.unwrap()))
				.sum::<u64>();
		import.decode(&fragment.data).unwrap();
	}
	let _finished = import.finish().unwrap();
}

/// The `mdhd` language states the catalog's, or else a passed-through source's own, and `und`
/// rather than the zero that reads as English.
#[tokio::test(start_paused = true)]
async fn mdhd_states_the_catalog_language() {
	use hang::catalog::{AudioCodec, AudioConfig, Container, VideoCodec, VideoConfig};

	fn language(init: &Bytes) -> String {
		let mut cursor = Cursor::new(init.as_ref());
		while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
			if let mp4_atom::Any::Moov(moov) = atom {
				return moov.trak[0].mdia.mdhd.language.clone();
			}
		}
		panic!("no moov");
	}
	let cmaf = |mut trak: mp4_atom::Trak, language: &str| {
		trak.mdia.mdhd.language = language.into();
		Container::Cmaf {
			init: super::encode_init(None, vec![trak], Vec::new()).unwrap(),
		}
	};

	// The source's `mdhd` when the rendition is CMAF, the catalog's `lang`, and what is written.
	for (source, lang, written) in [
		(None, Some("en"), "eng"),
		(None, Some("es"), "spa"),
		(None, Some("es-419"), "spa"),
		(None, None, "und"),
		(Some("ger"), Some("es-419"), "spa"),
		(Some("ger"), None, "ger"),
		(Some("und"), None, "und"),
		(Some(""), None, "und"),
		(Some(""), Some("fr"), "fra"),
		(Some("eng"), Some("x-dub"), "und"),
	] {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		if let Some(source) = source {
			config.container = cmaf(super::synthesize_audio_trak(1, 48_000, &config).unwrap(), source);
		}
		config.lang = lang.map(str::to_owned);

		let muxed = super::Muxer::audio(&config).unwrap().init().unwrap().unwrap();
		assert_eq!(language(&muxed), written, "muxer: {source:?} {lang:?}");

		let live = Live::new(".audio", |catalog, name| {
			catalog.modify(None).unwrap().audio.renditions.insert(name, config);
		});
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
		let init = chunk_now(&mut exporter).await.init().expect("the init comes first");
		assert_eq!(language(&init), written, "export: {source:?} {lang:?}");
	}

	// Video has no catalog language.
	for (source, written) in [(None, "und"), (Some(""), "und"), (Some("jpn"), "jpn")] {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		(config.coded_width, config.coded_height) = (Some(320), Some(240));
		if let Some(source) = source {
			config.container = cmaf(super::synthesize_video_trak(1, 90_000, &config, None).unwrap(), source);
		}
		let init = super::Muxer::video(&config).unwrap().init().unwrap().unwrap();
		assert_eq!(language(&init), written, "{source:?}");
	}
}

/// A passed-through source's `elng` supersedes its `mdhd`, so it stands only until the catalog
/// names a language.
#[test]
fn a_catalog_language_replaces_the_source_elng() {
	use hang::catalog::{AudioCodec, AudioConfig, Container};

	for (lang, mdhd, elng) in [(None, "por", Some("pt-BR")), (Some("es-419"), "spa", None)] {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		let mut trak = super::synthesize_audio_trak(1, 48_000, &config).unwrap();
		trak.mdia.mdhd.language = "por".into();
		trak.mdia.elng = Some(mp4_atom::Elng {
			extended_language: "pt-BR".into(),
		});
		config.container = Container::Cmaf {
			init: super::encode_init(None, vec![trak], Vec::new()).unwrap(),
		};
		config.lang = lang.map(str::to_owned);

		let init = super::Muxer::audio(&config).unwrap().init().unwrap().unwrap();
		let (mut ftyp, mut traks, mut trexs) = (None, Vec::new(), Vec::new());
		super::export::extract_init(&init, 1, None, &mut ftyp, &mut traks, &mut trexs).unwrap();
		let mdia = &traks[0].mdia;
		assert_eq!(mdia.mdhd.language, mdhd, "{lang:?}");
		assert_eq!(
			mdia.elng.as_ref().map(|elng| elng.extended_language.as_str()),
			elng,
			"{lang:?}"
		);
	}
}

/// The `pasp` of an init segment's video track.
fn pasp(init: &Bytes) -> Option<(u32, u32)> {
	let mut codec = video_codec(init);
	let (_, pasp) = super::visual_pasp(&mut codec).expect("a video sample entry");
	pasp.as_ref().map(|pasp| (pasp.h_spacing, pasp.v_spacing))
}

fn set_aspect(config: &mut hang::catalog::VideoConfig, aspect: Option<(u32, u32)>) {
	(config.display_aspect_width, config.display_aspect_height) = aspect.unzip();
}

/// Every codec's sample entry states the catalog's display aspect as a reduced `pasp`, and none for
/// square samples.
#[test]
fn pasp_states_the_catalog_aspect_for_every_codec() {
	use hang::catalog::{AV1, H264, H265, VP9, VideoCodec, VideoConfig};

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let mut hvcc = BytesMut::new();
	mp4_atom::Atom::encode_body(&mp4_atom::Hvcc::new(), &mut hvcc).unwrap();
	let hvcc = hvcc.freeze();
	let h264 = |in_band| {
		VideoCodec::from(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band,
		})
	};
	let h265 = |in_band| {
		VideoCodec::from(H265 {
			in_band,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0; 6],
		})
	};
	for (codec, description) in [
		(h264(false), Some(&avcc)),
		(h264(true), Some(&avcc)),
		(h265(false), Some(&hvcc)),
		(h265(true), Some(&hvcc)),
		(AV1::default().into(), None),
		(VideoCodec::VP8, None),
		(VP9::default().into(), None),
	] {
		for (aspect, written) in [
			(Some((20, 11)), Some((16, 11))),
			(Some((40, 22)), Some((16, 11))),
			// The coded 720x576 itself, in any terms, has square samples.
			(Some((5, 4)), None),
			(Some((720, 576)), None),
			(Some((0, 11)), None),
			(Some((20, 0)), None),
			(None, None),
		] {
			let mut config = VideoConfig::new(codec.clone());
			(config.coded_width, config.coded_height) = (Some(720), Some(576));
			config.description = description.cloned();
			set_aspect(&mut config, aspect);
			let trak = super::synthesize_video_trak(1, 90_000, &config, description.map(|d| d.as_ref())).unwrap();
			let init = super::encode_init(None, vec![trak], Vec::new()).unwrap();
			assert_eq!(pasp(&init), written, "{codec:?} {aspect:?}");
		}
	}
}

/// The exporter and the muxer write the catalog's display aspect, into a passed-through init only
/// where it has no `pasp` of its own.
#[tokio::test(start_paused = true)]
async fn pasp_fills_an_init_without_one() {
	use hang::catalog::{Container, VP9, VideoConfig};

	// Whether the rendition is CMAF, the aspect its init was made with, the catalog's, and what is written.
	for (cmaf, source, aspect, written) in [
		(false, None, Some((20, 11)), Some((16, 11))),
		(false, None, Some((5, 4)), None),
		(true, None, Some((20, 11)), Some((16, 11))),
		(true, None, Some((5, 4)), None),
		(true, None, None, None),
		(true, Some((16, 9)), Some((20, 11)), Some((64, 45))),
		(true, Some((16, 9)), None, Some((64, 45))),
	] {
		let mut config = VideoConfig::new(VP9::default());
		(config.coded_width, config.coded_height) = (Some(720), Some(576));
		if cmaf {
			set_aspect(&mut config, source);
			let trak = super::synthesize_video_trak(1, 90_000, &config, None).unwrap();
			config.container = Container::Cmaf {
				init: super::encode_init(None, vec![trak], Vec::new()).unwrap(),
			};
		}
		set_aspect(&mut config, aspect);

		let muxed = super::Muxer::video(&config).unwrap().init().unwrap().unwrap();
		assert_eq!(pasp(&muxed), written, "muxer: {cmaf} {source:?} {aspect:?}");

		let live = Live::new(".video", |catalog, name| {
			catalog.modify(None).unwrap().video.renditions.insert(name, config);
		});
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
		let init = chunk_now(&mut exporter).await.init().expect("the init comes first");
		assert_eq!(pasp(&init), written, "export: {cmaf} {source:?} {aspect:?}");
	}
}

/// A move to a track with another display aspect continues the recording, and a finished MP4 states
/// the last one, which its import reads back.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_may_change_its_display_aspect() {
	use crate::container::test_util::{Moving, marked_frame, marks};

	let delay = crate::container::Delay::default().with_max(RECORDING_MAX_DELAY);
	// The import takes an avc1 picture's size from its SPS, so the catalog declares that one.
	let sps = crate::codec::h264::Sps::parse(SPS).unwrap();
	let mut moving = Moving::new();
	let point = |moving: &mut Moving, track, aspect| {
		let mut config = Moving::config(track, None, SPS);
		(config.coded_width, config.coded_height) = (Some(sps.coded_width), Some(sps.coded_height));
		set_aspect(&mut config, Some(aspect));
		let mut catalog = moving.catalog.modify(None).unwrap();
		catalog.video.renditions.insert(Moving::RENDITION.to_string(), config);
	};
	point(&mut moving, "a", (16, 9));
	let mut fmp4 =
		crate::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await).with_delay(delay);
	let mut mp4 =
		crate::container::mp4::Export::new(moving.source().await, moving.catalog_stream().await).with_delay(delay);
	let mut file = Vec::new();
	macro_rules! record {
		() => {
			while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), mp4.next()).await {
				match next.expect("export failed") {
					Some(data) => file.extend_from_slice(&data),
					None => break,
				}
			}
		};
	}

	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
	}
	let init = chunk_now(&mut fmp4).await.init().expect("init");
	assert_eq!(pasp(&init), Some((16, 9)), "the SPS is square");
	let mut fragments = drain_now(&mut fmp4).await;
	record!();

	point(&mut moving, "b", (2, 1));
	fragments.extend(drain_now(&mut fmp4).await);
	record!();
	for i in 30..90 {
		moving.b.write(marked_frame(i, 0xb1)).unwrap();
		fragments.extend(drain_now(&mut fmp4).await);
		record!();
	}
	assert!(
		fragments.iter().any(|fragment| marks(&fragment.data).contains(&0xb1)),
		"the moved track continues"
	);

	mp4.finish(&[]).unwrap().unwrap().write_to(&mut file).unwrap();
	assert!(marks(&file).contains(&0xb1), "the moved track continues");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let mut import = crate::container::mp4::Import::new(broadcast, catalog.reserve());
	import.decode(&file).unwrap();
	let snapshot = catalog.snapshot();
	let config = snapshot.video.renditions.values().next().expect("a video rendition");
	assert_eq!(
		config.display_aspect_width.zip(config.display_aspect_height),
		Some((2, 1))
	);
}

/// A live join with no advance notice of the newest group. The first stream
/// starts delivering before the other arrives. Once the new group is 500 ms
/// along, the old one expires even if it is still open.
#[tokio::test(start_paused = true)]
async fn live_join_starts_whole_in_either_arrival_order() {
	use crate::catalog::hang::Wire;
	use crate::container::{Container as _, Delay, Kind};
	use std::time::Duration;

	for older_first in [true, false] {
		let live = Live::avc3();
		let track = live.track.track();
		let requests = track.requests();
		let wire = Wire::legacy(Kind::Video);
		let open = |start| {
			let mut group = Lazy::creating(track, &requests);
			wire.write(&mut group.writer(), &[video_frame(start, true)]).unwrap();
			group
		};
		let first = open(if older_first { 0 } else { 2_000_000 });
		let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(Delay::default().with_max(Duration::from_millis(500)));
		let init = chunk_now(&mut export).await.init().expect("init");
		assert!(export.poll_next_chunk(&kio::Waiter::noop()).is_pending());

		let (_older, mut newer) = if older_first {
			requests.drop_groups(1..2_000_000).unwrap();
			(first, open(2_000_000))
		} else {
			(open(0), first)
		};
		wire.write(&mut newer.writer(), &[video_frame(2_500_000, false)])
			.unwrap();
		newer.finish().unwrap();
		let fragments = drain_now(&mut export).await;
		assert_eq!(
			presentation_times(&init, &fragments)[&1],
			[2_000_000, 2_500_000],
			"older first: {older_first}"
		);
	}
}

/// A group that fits the budget still goes out in full.
#[tokio::test(start_paused = true)]
async fn live_join_keeps_a_complete_first_group() {
	let live = Live::avc3();
	write_endless(&live, &[video_frame(0, true), video_frame(33_000, false)]);
	write_endless(&live, &[video_frame(2_000_000, true)]);
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_secs(5)));
	let init = chunk_now(&mut export).await.init().expect("init");
	let fragments = drain_now(&mut export).await;
	assert_eq!(presentation_times(&init, &fragments)[&1], [0, 33_000, 2_000_000]);
}

/// Even a link that cuts every group must start playing on the second.
#[tokio::test(start_paused = true)]
async fn live_join_skips_only_one_expiring_group() {
	use crate::catalog::hang::Wire;
	use crate::container::{Container as _, Delay, Kind};
	use std::time::Duration;

	let live = Live::avc3();
	let track = live.track.track();
	let requests = track.requests();
	let wire = Wire::legacy(Kind::Video);
	let open = |start| {
		let mut group = Lazy::creating(track, &requests);
		wire.write(&mut group.writer(), &[video_frame(start, true)]).unwrap();
		group
	};
	let _first = open(0);
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(Delay::default().with_max(Duration::from_millis(500)));
	let init = chunk_now(&mut export).await.init().expect("init");
	let waiter = kio::Waiter::noop();
	assert!(export.poll_next_chunk(&waiter).is_pending());
	requests.drop_groups(1..2_000_000).unwrap();
	let mut second = open(2_000_000);
	wire.write(&mut second.writer(), &[video_frame(2_500_000, false)])
		.unwrap();
	assert!(export.poll_next_chunk(&waiter).is_pending());
	requests.drop_groups(2_000_001..4_000_000).unwrap();
	let mut third = open(4_000_000);
	wire.write(&mut third.writer(), &[video_frame(4_500_000, false)])
		.unwrap();
	let fragment = chunk_now(&mut export).await.fragment().unwrap();
	assert_eq!(presentation_times(&init, &[fragment])[&1], [2_000_000, 2_500_000]);
}

/// An abort alone gives the viewer nowhere else to start.
#[tokio::test(start_paused = true)]
async fn live_join_keeps_an_aborted_group_without_a_successor() {
	use crate::container::Container as _;

	let live = Live::avc3();
	let mut first = Lazy::new(live.track.track());
	let wire = crate::catalog::hang::Wire::legacy(crate::container::Kind::Video);
	wire.write(&mut first.writer(), &[video_frame(0, true)]).unwrap();
	let mut export = super::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut export).await.init().expect("init");
	assert!(export.poll_next_chunk(&kio::Waiter::noop()).is_pending());
	first.abort();
	let fragment = chunk_now(&mut export).await.fragment().unwrap();
	assert_eq!(presentation_times(&init, &[fragment])[&1], [0]);
}

/// A Legacy text rendition in `format` beside `live`'s video, tagged English.
fn add_text(
	live: &mut Live,
	format: hang::catalog::TextFormat,
) -> crate::container::Producer<crate::catalog::hang::Wire> {
	live.add_track(".text", |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(format);
		config.container = hang::catalog::Container::Legacy;
		config.lang = Some("en".into());
		config.label = Some("English".into());
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	})
}

/// A text frame opening its own group at `ms`.
fn text_frame(ms: u64, payload: &[u8]) -> crate::container::Frame {
	crate::container::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), payload.to_vec()).with_keyframe(true)
}

/// The only `trak` with `handler` in an init segment.
fn handler_trak(init: &Bytes, handler: &[u8; 4]) -> mp4_atom::Trak {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			let mut traks = moov
				.trak
				.into_iter()
				.filter(|trak| trak.mdia.hdlr.handler == handler.into());
			let trak = traks.next().expect("a trak with the handler");
			assert!(traks.next().is_none(), "one trak with the handler");
			return trak;
		}
	}
	panic!("no moov in the init");
}

/// Every sample track `id` carries across `fragments`: its decode time, duration, and bytes.
fn track_samples(fragments: &[crate::container::fmp4::Fragment], id: u32) -> Vec<(u64, u32, Bytes)> {
	let mut samples = Vec::new();
	for fragment in fragments {
		let mut cursor = Cursor::new(fragment.data.as_ref());
		let mut moof = None;
		while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
			match atom {
				mp4_atom::Any::Moof(atom) => moof = Some(atom),
				mp4_atom::Any::Mdat(mdat) => {
					let moof: mp4_atom::Moof = moof.take().expect("a moof before its mdat");
					let [traf] = moof.traf.as_slice() else {
						panic!("one traf per fragment");
					};
					if traf.tfhd.track_id != id {
						continue;
					}
					let mut decode = traf.tfdt.as_ref().expect("a tfdt").base_media_decode_time;
					let mut data = Bytes::from(mdat.data);
					for entry in traf.trun.iter().flat_map(|trun| trun.samples.iter()) {
						let duration = entry.duration.expect("a sample duration");
						let bytes = data.split_to(entry.size.expect("a sample size") as usize);
						samples.push((decode, duration, bytes));
						decode += u64::from(duration);
					}
				}
				_ => {}
			}
		}
	}
	samples
}

/// An ISOBMFF box of `kind` around `body`.
fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
	[&((body.len() + 8) as u32).to_be_bytes()[..], kind, body].concat()
}

/// A `wvtt` sample showing one cue with `text`.
fn vttc(text: &str) -> Bytes {
	boxed(b"vttc", &boxed(b"payl", text.as_bytes())).into()
}

/// Each cue a broadcast's only text rendition carries, read back as `(start ms, end ms, text)`.
async fn imported_cues(file: &[u8]) -> Vec<(u128, u128, String)> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = super::Import::new(broadcast, catalog.reserve());
	importer.decode(file).unwrap();
	let _finished = importer.finish().unwrap();
	let snapshot = catalog.snapshot();
	let mut renditions = snapshot.text.renditions.iter();
	let (name, config) = renditions.next().expect("a text rendition");
	assert!(renditions.next().is_none(), "one text rendition");
	assert_eq!(config.format, hang::catalog::TextFormat::Vtt);
	assert_eq!(config.lang.as_deref(), Some("en"));
	assert_eq!(config.label.as_deref(), Some("English"));
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(crate::container::test_util::within(RECORDING_MAX_DELAY))
		.await
		.unwrap();
	let mut reader =
		crate::container::Consumer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Data));
	let mut decoder = crate::container::text::Decoder::new(&hang::catalog::TextFormat::Vtt).unwrap();
	let mut cues = Vec::new();
	while let Some(frame) = reader.read_frame().await.unwrap() {
		for cue in decoder.decode(&frame).unwrap() {
			cues.push((cue.start.as_millis().unwrap(), cue.end.as_millis().unwrap(), cue.text));
		}
	}
	cues
}

/// A `utf8` rendition beside video becomes a `wvtt` track: its cues tile the timeline as samples,
/// with an empty one where none shows, and an fMP4 import reads the same cues back.
#[tokio::test(start_paused = true)]
async fn text_renditions_are_written_as_wvtt() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	for i in 0..5u64 {
		live.track.write(video_frame(i * 1_000_000, true)).unwrap();
	}
	text.write(text_frame(1000, b"hello")).unwrap();
	text.write(text_frame(2000, b"a < b")).unwrap();
	// An empty cue clears the caption.
	text.write(text_frame(2500, b"")).unwrap();
	text.write(text_frame(3000, b"last")).unwrap();
	// A cue lasts until the next, so the last one needs a clearing frame to end.
	text.write(text_frame(3500, b"")).unwrap();
	live.track.finish_in_place().unwrap();
	let _finished = text.finish().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let trak = handler_trak(&init, b"text");
	assert_eq!(trak.mdia.mdhd.timescale, 1000);
	assert_eq!(trak.mdia.mdhd.language, "eng");
	assert_eq!(trak.mdia.hdlr.name, "English");
	assert!(trak.mdia.minf.nmhd.is_some(), "a WebVTT track has a null media header");
	let [mp4_atom::Codec::Wvtt(wvtt)] = trak.mdia.minf.stbl.stsd.codecs.as_slice() else {
		panic!("a wvtt sample entry: {:?}", trak.mdia.minf.stbl.stsd);
	};
	assert_eq!(wvtt.config.config, "WEBVTT");
	assert_eq!(wvtt.plaintext.data_reference_index, 1);
	let video = handler_trak(&init, b"vide");
	assert!(video.tkhd.track_id < trak.tkhd.track_id, "video is declared first");

	let fragments = drain_now(&mut exporter).await;
	assert_each_track_ascends(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);
	assert_stats_match(&exporter, &fragments);
	assert_eq!(
		track_samples(&fragments, trak.tkhd.track_id),
		[
			(1000, 1000, vttc("hello")),
			(2000, 500, vttc("a &lt; b")),
			(2500, 500, boxed(b"vtte", b"").into()),
			(3000, 500, vttc("last")),
		]
	);
	assert_eq!(track_samples(&fragments, video.tkhd.track_id).len(), 5);

	let mut file = init.to_vec();
	for fragment in &fragments {
		file.extend_from_slice(&fragment.data);
	}
	assert_eq!(
		imported_cues(&file).await,
		[
			(1000, 2000, "hello".to_string()),
			(2000, 2500, "a &lt; b".to_string()),
			(3000, 3500, "last".to_string()),
		]
	);
}

/// A text track is described from its catalog entry, so the init does not wait for its first
/// cue, and a cue it cannot settle yet holds back none of the video.
#[tokio::test(start_paused = true)]
async fn sparse_text_holds_back_nothing() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Transcript);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	live.track.write(video_frame(0, true)).unwrap();
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let id = handler_trak(&init, b"text").tkhd.track_id;

	// A final segment the transcriber may still precede with another: nothing settles it.
	let revision = |id: u64, start: f64, end: f64, text: &str| {
		format!(r#"{{"id":{id},"final":true,"start":{start},"end":{end},"text":"{text}"}}"#).into_bytes()
	};
	text.write(text_frame(500, &revision(0, 0.5, 2.0, "hello"))).unwrap();
	for i in 1..4u64 {
		live.track.write(video_frame(i * 1_000_000, true)).unwrap();
	}
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(samples_per_track(&fragments).get(&id), None);
	assert_eq!(fragments.len(), 3, "every closed video group is written");

	// A later frame settles the cue and the gap before the next, which waits on a later frame
	// in turn.
	text.write(text_frame(2500, &revision(1, 2.5, 3.0, "next"))).unwrap();
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(
		track_samples(&fragments, id),
		[(500, 1500, vttc("hello")), (2000, 500, boxed(b"vtte", b"").into())]
	);
}

/// A text rendition sharing its name with a media one, as English audio and English captions both
/// named `en` may, still gets its own `wvtt` track: tracks are keyed by medium and name.
#[tokio::test(start_paused = true)]
async fn a_text_rendition_named_like_a_media_one_keeps_its_track() {
	let mut live = Live::avc3();
	let video = live.track.name().to_string();
	let mut text = live.add_track(".captions", |catalog, track| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
		config.track = Some(track);
		config.container = hang::catalog::Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.text
			.renditions
			.insert(video.clone(), config);
	});
	for i in 0..3u64 {
		live.track.write(video_frame(i * 1_000_000, true)).unwrap();
	}
	text.write(text_frame(500, b"hello")).unwrap();
	text.write(text_frame(1500, b"")).unwrap();
	live.track.finish_in_place().unwrap();
	let _finished = text.finish().unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let text = handler_trak(&init, b"text").tkhd.track_id;
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(track_samples(&fragments, text), [(500, 1000, vttc("hello"))]);
	assert_eq!(track_samples(&fragments, video).len(), 3);
}

/// A frame the text format refuses fails the text track alone, and the video plays on.
#[tokio::test(start_paused = true)]
async fn a_malformed_text_frame_fails_only_its_track() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	text.write(text_frame(0, b"\xff")).unwrap();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(1_000_000, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(samples_per_track(&fragments).keys().collect::<Vec<_>>(), [&video]);
}

/// A text frame whose Legacy timestamp prefix is cut short fails the text track alone, like a
/// frame its format refuses, and the video plays on.
#[tokio::test(start_paused = true)]
async fn a_truncated_text_frame_fails_only_its_track() {
	let mut live = Live::avc3();
	// A raw producer writes no prefix, so the Legacy reader takes `0xff` as an 8-byte varint.
	let raw = crate::catalog::hang::Wire::raw(crate::container::Kind::Data);
	let mut text = live.add_track_in(".text", raw, |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
		config.container = hang::catalog::Container::Legacy;
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	});
	text.write(text_frame(0, b"\xff")).unwrap();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(1_000_000, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(samples_per_track(&fragments).keys().collect::<Vec<_>>(), [&video]);
}

/// A caption failing after the video ended still lets the last fragment out: captions never cost
/// the media.
#[tokio::test(start_paused = true)]
async fn a_caption_failing_after_the_video_ends_keeps_the_last_fragment() {
	let mut live = Live::avc3();
	let raw = crate::catalog::hang::Wire::raw(crate::container::Kind::Data);
	let mut text = live.add_track_in(".text", raw, |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
		config.container = hang::catalog::Container::Legacy;
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	});
	for ms in [0, 1000, 2000] {
		live.track.write(video_frame(ms * 1000, true)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut fragments = drain_now(&mut exporter).await;

	text.write(text_frame(2500, b"\xff")).unwrap();
	let _finished = text.finish().unwrap();
	live.catalog.finish().unwrap();
	fragments.extend(drain_now(&mut exporter).await);
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(samples_per_track(&fragments)[&video], 3, "every video frame");
}

/// A caption track that fails once the video has drained and the catalog has ended still writes
/// the cue it accepted but hadn't settled before the export ends.
#[tokio::test(start_paused = true)]
async fn a_caption_failing_after_the_video_ends_keeps_its_held_cue() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	for ms in [0, 1000, 2000] {
		live.track.write(video_frame(ms * 1000, true)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut fragments = drain_now(&mut exporter).await;

	// The cue outlasts the latest text frame, so it is still held when the next frame fails.
	text.write(text_frame(2500, b"WEBVTT\n\n00:00:02.500 --> 00:00:04.000\nlast\n"))
		.unwrap();
	text.write(text_frame(3000, b"\xff")).unwrap();
	let _finished = text.finish().unwrap();
	live.catalog.finish().unwrap();
	fragments.extend(drain_now(&mut exporter).await);
	let end = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(matches!(end, Ok(Ok(None))), "the export ends: {end:?}");

	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(samples_per_track(&fragments)[&video], 3, "every video frame");
	let captions = handler_trak(&init, b"text").tkhd.track_id;
	assert_eq!(
		track_samples(&fragments, captions),
		[(2500, 1500, vttc("last"))],
		"the held cue is written"
	);
}

/// A `vtt` rendition in a CMAF container, whose init the fMP4 wire refuses, is left out instead of
/// failing the catalog update and with it the video.
#[tokio::test(start_paused = true)]
async fn a_cmaf_text_rendition_is_ignored() {
	let mut live = Live::avc3();
	let _text = live.add_track(".text", |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
		config.container = hang::catalog::Container::Cmaf {
			init: Bytes::from_static(b"not an init"),
		};
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	});
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(1_000_000, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(samples_per_track(&fragments).keys().collect::<Vec<_>>(), [&video]);
}

/// The init is out, so a text rendition that joins later has no track; it is ignored rather than
/// failing the export.
#[tokio::test(start_paused = true)]
async fn a_text_rendition_joining_after_the_init_is_ignored() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	text.write(text_frame(500, b"late")).unwrap();
	live.track.write(video_frame(1_000_000, true)).unwrap();
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(samples_per_track(&fragments).len(), 1, "only the video is written");
}

/// The marker has no later frame timestamp. The preceding group's end
/// completes the cue while both the publisher and its track stay live.
#[tokio::test(start_paused = true)]
async fn held_text_emits_at_the_marker_without_a_successor() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	text.write(text_frame(1000, b"held")).unwrap();
	text.cut(Some(moq_net::Timestamp::from_millis(4000).unwrap())).unwrap();
	assert!(drain_now(&mut exporter).await.is_empty());
	text.discontinuity().unwrap();
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(1000, 3000, vttc("held"))]
	);
}

/// Loss between groups must not extend the first cue to the next frame.
#[tokio::test(start_paused = true)]
async fn a_cut_keeps_only_the_declared_extent_of_held_text() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	text.write(text_frame(1000, b"held")).unwrap();
	text.cut(Some(moq_net::Timestamp::from_millis(2000).unwrap())).unwrap();
	assert!(drain_now(&mut exporter).await.is_empty());
	text.track().requests().drop_groups(2_000_000..4_000_000).unwrap();
	text.write(text_frame(4000, b"next")).unwrap();
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(track_samples(&fragments, id), [(1000, 1000, vttc("held"))]);
}

/// A long cue repeated by a succession of short ones stops at the output
/// limit even during the final drain. The video continues independently.
#[tokio::test(start_paused = true)]
async fn repeated_text_is_bounded_without_losing_video() {
	use std::fmt::Write;
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	let mut document = String::from("WEBVTT\n\n00:00:00.000 --> 10:00:00.000\nlong\n");
	for i in 0..256 {
		writeln!(document, "\n00:00:00.{i:03} --> 00:00:00.{:03}\nshort", i + 1).unwrap();
	}
	text.write(text_frame(0, document.as_bytes())).unwrap();
	let _finished = text.finish().unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(track_samples(&fragments, id).len(), 256);
	live.track.write(video_frame(1_000_000, true)).unwrap();
	live.track.finish_in_place().unwrap();
	let video = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(track_samples(&drain_now(&mut exporter).await, video).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stale_captions_do_not_prepend_a_blank_movie() {
	for max in [Some(std::time::Duration::ZERO), None] {
		let mut live = Live::avc3();
		let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
		text.write(text_frame(
			1000,
			b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nold\n\n00:00:03.000 --> 00:10:01.000\nstill\n",
		))
		.unwrap();
		let _finished = text.finish().unwrap();
		live.track.write(video_frame(600_000_000, true)).unwrap();
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(max));
		let init = chunk_now(&mut exporter).await.init().unwrap();
		let id = handler_trak(&init, b"text").tkhd.track_id;
		assert_eq!(
			track_samples(&drain_now(&mut exporter).await, id),
			[(600_000, 1000, vttc("still"))],
			"max={max:?}"
		);
	}
}

/// Audio is still in flight when live joining discards the first video group.
#[tokio::test(start_paused = true)]
async fn captions_ignore_a_live_join_prefix_discarded_on_a_later_poll() {
	use crate::catalog::hang::Wire;
	use crate::container::{Container as _, Delay, Kind};

	let (mut live, audio) = live_av();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	text.write(text_frame(0, b"WEBVTT\n\n00:00:00.000 --> 00:00:03.000\nhello\n"))
		.unwrap();
	let _text = text.finish().unwrap();
	let timestamp = moq_net::Timestamp::from_millis(2000).unwrap();
	let mut data = BytesMut::new();
	hang::container::Frame {
		timestamp,
		payload: Bytes::from_static(OPUS),
	}
	.encode(&mut data)
	.unwrap();
	let mut pending = audio
		.track()
		.append_frame(moq_net::frame::Info {
			timestamp,
			size: data.len() as u64,
		})
		.unwrap();
	let track = live.track.track();
	let requests = track.requests();
	let wire = Wire::legacy(Kind::Video);
	let mut first = Lazy::creating(track, &requests);
	wire.write(&mut first.writer(), &[video_frame(0, true)]).unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(Delay::default().with_max(std::time::Duration::from_millis(500)));
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	assert!(drain_now(&mut exporter).await.is_empty());
	requests.drop_groups(1..2_000_000).unwrap();
	let mut newer = Lazy::creating(track, &requests);
	wire.write(
		&mut newer.writer(),
		&[video_frame(2_000_000, true), video_frame(2_500_000, false)],
	)
	.unwrap();
	newer.finish().unwrap();
	pending.write(data.freeze()).unwrap();
	let _group = pending.finish().unwrap();
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(2000, 1000, vttc("hello"))]
	);
}

/// Declared lookahead reads past the opening caption before releasing any video.
#[tokio::test(start_paused = true)]
async fn captions_start_at_the_earliest_reordered_picture() {
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.reorder = Some(2);
	}
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	for (index, ms) in [0, 160, 80].into_iter().enumerate() {
		live.track.write(video_frame(ms * 1000, index == 0)).unwrap();
	}
	live.track.finish_in_place().unwrap();
	text.write(text_frame(0, b"WEBVTT\n\n00:00:00.000 --> 00:00:00.080\nopening\n"))
		.unwrap();
	let _text = text.finish().unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(track_samples(&fragments, id), [(0, 80, vttc("opening"))]);
}

#[tokio::test(start_paused = true)]
async fn captions_wait_for_the_first_media_subscription_to_answer() {
	let mut live = Live::avc3();
	let mut requests = live.broadcast.requests();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.track = Some("camera".into());
	}
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	text.write(text_frame(
		1000,
		b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nold\n\n00:00:03.000 --> 00:10:01.000\nstill\n",
	))
	.unwrap();
	let _text = text.finish().unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	let request = requests.requested_track().await.unwrap();
	assert_eq!(request.name(), "camera");
	assert!(drain_now(&mut exporter).await.is_empty());

	let track = request.accept(hang::container::track_info(hang::catalog::PRIORITY.video));
	let mut camera =
		crate::container::Producer::new(track, crate::catalog::hang::Wire::legacy(crate::container::Kind::Video));
	camera.write(video_frame(600_000_000, true)).unwrap();
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(600_000, 1000, vttc("still"))]
	);
}

#[tokio::test(start_paused = true)]
async fn captions_continue_while_another_media_source_is_unresolved() {
	for unannounced in [true, false] {
		let (mut live, _audio) = live_av();
		let mut requests = live.broadcast.requests();
		for config in live.catalog.modify(None).unwrap().audio.renditions.values_mut() {
			if unannounced {
				config.broadcast = Some(moq_net::path::Relative::new("missing").unwrap());
			} else {
				config.track = Some("unanswered".into());
			}
		}
		let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
		live.track.write(video_frame(0, true)).unwrap();
		text.write(text_frame(0, b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nhello\n"))
			.unwrap();
		let _text = text.finish().unwrap();
		let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
		let init = chunk_now(&mut exporter).await.init().unwrap();
		handler_trak(&init, b"soun");
		let _pending = if unannounced {
			None
		} else {
			let request = requests.requested_track().await.unwrap();
			assert_eq!(request.name(), "unanswered");
			Some(request)
		};
		let id = handler_trak(&init, b"text").tkhd.track_id;
		assert_eq!(
			track_samples(&drain_now(&mut exporter).await, id),
			[(0, 1000, vttc("hello"))]
		);
	}
}

#[tokio::test(start_paused = true)]
async fn captions_do_not_start_the_camera_description_deadline() {
	let mut live = Live::avc3();
	wait_for_sps(&mut live);
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	text.write(text_frame(0, b"held")).unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
	assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
	tokio::time::advance(std::time::Duration::from_secs(31)).await;
	assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
	live.track.write(annexb_frame(0, &[SPS, PPS, IDR])).unwrap();
	let init = chunk_now(&mut exporter).await.init().unwrap();
	handler_trak(&init, b"vide");
	handler_trak(&init, b"text");
}

#[tokio::test(start_paused = true)]
async fn captions_finish_at_a_decoder_format_change() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await).with_late_tracks();
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	text.write(text_frame(1000, b"held")).unwrap();
	text.cut(Some(moq_net::Timestamp::from_millis(4000).unwrap())).unwrap();
	live.track.write(video_frame(2_000_000, true)).unwrap();
	assert!(track_samples(&drain_now(&mut exporter).await, id).is_empty());
	live.catalog
		.modify(None)
		.unwrap()
		.text
		.renditions
		.get_mut(text.name())
		.unwrap()
		.format = hang::catalog::TextFormat::Vtt;
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(1000, 1000, vttc("held"))]
	);
}

/// The first keyframe is announced, but its bytes arrive after several
/// audio groups. Both the earlier video and the earlier audio must count.
#[tokio::test(start_paused = true)]
async fn captions_start_at_the_first_media_even_when_video_is_in_flight() {
	for (video_ms, audio_ms) in [(9000, 10000), (10000, 9000)] {
		let (mut live, mut audio) = live_av();
		let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
		text.write(text_frame(9000, b"WEBVTT\n\n00:00:09.000 --> 00:00:09.500\nearly\n"))
			.unwrap();
		let _text = text.finish().unwrap();
		let video = video_frame(video_ms * 1000, true);
		let mut data = BytesMut::new();
		let timestamp = video.timestamp;
		hang::container::Frame {
			timestamp,
			payload: video.payload,
		}
		.encode(&mut data)
		.unwrap();
		let mut frame = live
			.track
			.track()
			.append_frame(moq_net::frame::Info {
				timestamp,
				size: data.len() as u64,
			})
			.unwrap();
		for at in [audio_ms, audio_ms + 1000, audio_ms + 2000] {
			audio.write(raw_frame(at * 1000, OPUS, true)).unwrap();
		}
		let _audio = audio.finish().unwrap();
		let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(None));
		let init = chunk_now(&mut exporter).await.init().unwrap();
		let id = handler_trak(&init, b"text").tkhd.track_id;
		let fragments = drain_now(&mut exporter).await;
		assert_eq!(
			track_samples(&fragments, handler_trak(&init, b"soun").tkhd.track_id).len(),
			3
		);
		assert!(track_samples(&fragments, id).is_empty());
		frame.write(data.freeze()).unwrap();
		let _group = frame.finish().unwrap();
		assert_eq!(
			track_samples(&drain_now(&mut exporter).await, id),
			[(9000, 500, vttc("early"))]
		);
	}
}

#[tokio::test(start_paused = true)]
async fn stopping_clips_a_held_caption_after_its_group_ends() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await).with_late_tracks();
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	text.write(text_frame(1000, b"held")).unwrap();
	text.cut(Some(moq_net::Timestamp::from_millis(4000).unwrap())).unwrap();
	live.track.write(video_frame(2_000_000, true)).unwrap();
	assert!(track_samples(&drain_now(&mut exporter).await, id).is_empty());
	exporter.stop();
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(1000, 1000, vttc("held"))]
	);
}

#[tokio::test(start_paused = true)]
async fn an_invalid_final_caption_does_not_discard_video_or_the_previous_sample() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Vtt);
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().unwrap();
	text.write(text_frame(
		0,
		b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nfirst\n\n00:00:01.000 --> 1200:00:00.000\ntoo long\n",
	))
	.unwrap();
	assert!(drain_now(&mut exporter).await.is_empty());
	live.catalog.modify(None).unwrap().text.renditions.clear();
	let fragments = drain_now(&mut exporter).await;
	assert_eq!(
		track_samples(&fragments, handler_trak(&init, b"text").tkhd.track_id),
		[(0, 1000, vttc("first"))]
	);
	live.track.write(video_frame(2_000_000, true)).unwrap();
	live.track.finish_in_place().unwrap();
	assert_eq!(
		track_samples(
			&drain_now(&mut exporter).await,
			handler_trak(&init, b"vide").tkhd.track_id
		)
		.len(),
		1
	);
}

#[tokio::test(start_paused = true)]
async fn an_empty_caption_listing_leaves_room_for_the_camera() {
	for max in [Some(std::time::Duration::ZERO), None] {
		let mut live = Live::text(hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8));
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(max));
		assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
		tokio::time::advance(std::time::Duration::from_secs(31)).await;
		assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
		let _camera = live.add_track(".camera", Live::insert_avc3);
		let init = chunk_now(&mut exporter).await.init().unwrap();
		handler_trak(&init, b"text");
		handler_trak(&init, b"vide");
	}
}

#[tokio::test(start_paused = true)]
async fn a_live_caption_can_start_the_export_without_a_camera() {
	let mut live = Live::text(hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8));
	let mut exporter = super::Export::new(live.source().await, live.catalog_stream().await);
	assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
	live.track.write(text_frame(0, b"hello")).unwrap();
	assert!(exporter.poll_next_chunk(&kio::Waiter::noop()).is_pending());
	live.track.write(text_frame(1000, b"")).unwrap();
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let id = handler_trak(&init, b"text").tkhd.track_id;
	assert_eq!(
		track_samples(&drain_now(&mut exporter).await, id),
		[(0, 1000, vttc("hello"))]
	);
}

#[tokio::test(start_paused = true)]
async fn an_oversized_cue_at_removal_does_not_stop_video() {
	let mut live = Live::avc3();
	let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let init = chunk_now(&mut exporter).await.init().unwrap();
	text.write(text_frame(1000, &vec![b'x'; super::MAX_HELD_BYTES / super::MAX_TRACKS]))
		.unwrap();
	text.cut(Some(moq_net::Timestamp::from_millis(2000).unwrap())).unwrap();
	assert!(drain_now(&mut exporter).await.is_empty());
	live.catalog.modify(None).unwrap().text.renditions.clear();
	live.track.write(video_frame(2_000_000, true)).unwrap();
	live.track.finish_in_place().unwrap();
	let id = handler_trak(&init, b"vide").tkhd.track_id;
	assert_eq!(track_samples(&drain_now(&mut exporter).await, id).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_language_split_finishes_the_held_caption_on_the_old_track() {
	use crate::container::test_util::Recording;

	let mut recording = Recording::new();
	let mut text = recording.track("cc", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
		config.container = hang::catalog::Container::Legacy;
		config.lang = Some("en".into());
		catalog.text.renditions.insert("cc".into(), config);
	});
	let mut exporter = super::Export::new(recording.source().await, recording.history().await)
		.with_delay(crate::container::Delay::default().with_max(None))
		.with_late_tracks();
	let init = chunk_now(&mut exporter).await.init().unwrap();
	let english = handler_trak(&init, b"text").tkhd.track_id;
	text.write(text_frame(1000, b"one")).unwrap();
	text.cut(Some(Recording::ms(4000))).unwrap();
	assert!(drain_now(&mut exporter).await.is_empty());
	recording.at(2000, |catalog| {
		catalog.text.renditions.get_mut("cc").unwrap().lang = Some("es".into());
	});
	text.write(text_frame(4000, b"dos")).unwrap();
	text.write(text_frame(5000, b"")).unwrap();
	let fragments = drain_now(&mut exporter).await;
	let spanish = exporter
		.declarations()
		.find(|(_, trak, _)| trak.mdia.mdhd.language == "spa")
		.unwrap()
		.0;
	assert_ne!(english, spanish);
	assert_eq!(track_samples(&fragments, english), [(1000, 1000, vttc("one"))]);
	assert_eq!(
		track_samples(&fragments, spanish).last(),
		Some(&(4000, 1000, vttc("dos")))
	);
}

#[tokio::test(start_paused = true)]
async fn a_live_caption_relabel_keeps_the_video_and_caption_track() {
	for late in [false, true] {
		let mut live = Live::avc3();
		let mut text = add_text(&mut live, hang::catalog::TextFormat::Utf8);
		live.track.write(video_frame(0, true)).unwrap();
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
		if late {
			exporter = exporter.with_late_tracks();
		}
		let init = chunk_now(&mut exporter).await.init().unwrap();
		text.write(text_frame(500, b"hello")).unwrap();
		assert!(drain_now(&mut exporter).await.is_empty());
		live.catalog
			.modify(None)
			.unwrap()
			.text
			.renditions
			.get_mut(text.name())
			.unwrap()
			.label = Some("English CC".into());
		text.write(text_frame(1500, b"")).unwrap();
		live.track.write(video_frame(2_000_000, true)).unwrap();
		let fragments = drain_now(&mut exporter).await;
		let old_text = handler_trak(&init, b"text").tkhd.track_id;
		let video = handler_trak(&init, b"vide").tkhd.track_id;
		let mut counts = samples_per_track(&fragments);
		assert_eq!(counts.remove(&video), Some(1));
		assert_eq!(counts.len(), 1);
		let id = *counts.first_key_value().unwrap().0;
		assert_eq!(id != old_text, late);
		if late {
			assert_eq!(exporter.declaration(id).unwrap().0.mdia.hdlr.name, "English CC");
		}
		assert_eq!(track_samples(&fragments, id), [(500, 1000, vttc("hello"))]);
	}
}
