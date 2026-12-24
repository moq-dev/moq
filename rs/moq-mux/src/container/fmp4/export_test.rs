//! Tests for the fMP4 exporter.

use std::future::Future;
use std::io::Cursor;
use std::sync::Arc;

use crate::container::test_util::Lazy;

use bytes::{Bytes, BytesMut};
use mp4_atom::{DecodeMaybe, Encode};

use crate::container::test_util::{IDR, Live, PPS, SPS, Woken, raw_frame, video_frame};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// The media track's full max age, so an exporter started after publishing
/// can still read every fresh group. These tests write or import a whole broadcast
/// and only then export it, which the
/// exporter's default [`std::time::Duration::ZERO`](std::time::Duration::ZERO) collapses to the
/// live edge: completeness has to be asked for, exactly as a real recorder does.
const RECORDING_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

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

/// If codec data cannot reveal geometry yet, the exporter waits for a later
/// catalog snapshot instead of freezing zero dimensions into the init segment.
#[tokio::test(start_paused = true)]
async fn dimensionless_video_waits_for_catalog_geometry() {
	use hang::catalog::{Container, VideoCodec, VideoConfig};

	let mut live = Live::new(".vp8", |catalog, name| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let name = live.track.name().to_string();
	// A VP8 interframe carries no geometry. Mark it as the group boundary only
	// so the synthetic producer accepts it before the catalog update arrives.
	live.track.write(raw_frame(0, &[0x31, 0x00, 0x00], true)).unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next()).await;
	assert!(
		pending.is_err(),
		"exporter emitted an init without geometry: {pending:?}"
	);

	{
		let mut catalog = live.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.get_mut(&name).unwrap();
		config.coded_width = Some(320);
		config.coded_height = Some(240);
	}

	let init = chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");
	let mut cursor = Cursor::new(init.as_ref());
	let mut moov = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(value) = atom {
			moov = Some(value);
		}
	}
	let trak = &moov.expect("init segment missing moov").trak[0];
	let mp4_atom::Codec::Vp08(vp08) = &trak.mdia.minf.stbl.stsd.codecs[0] else {
		panic!("expected vp08 sample entry");
	};
	assert_eq!((vp08.visual.width, vp08.visual.height), (320, 240));
}

/// A fixed codec description cannot recover on a later frame, so malformed
/// metadata must fail instead of leaving the exporter pending for geometry.
#[tokio::test(start_paused = true)]
async fn dimensionless_video_rejects_a_malformed_description() {
	use hang::catalog::{Container, H264, VideoConfig};

	let live = Live::new(".avc1", |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		config.description = Some(bytes::Bytes::from_static(&[1]));
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let error = exporter.next().await.expect_err("malformed fixed description");
	assert!(matches!(
		error,
		crate::Error::H264(crate::codec::h264::Error::AvccTooShort)
	));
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

/// CMAF source (catalog `Container::Cmaf`) → fMP4 export should keep using
/// the passthrough init path: existing init bytes are merged into the moov.
///
/// Regression check that adding the Avc3 path didn't break the existing one.
#[tokio::test(start_paused = true)]
async fn cmaf_source_to_cmaf_export_passthrough() {
	let data = include_bytes!("test_data/bbb.mp4");

	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut importer = crate::container::fmp4::Import::new(producer, catalog.reserve());
	let buf = BytesMut::from(data.as_slice());
	let _ = importer.decode(&buf);

	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter = crate::container::fmp4::Export::new(crate::source::announced(&consumer).await, catalog_stream);

	let init = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected init bytes");

	drop(importer);

	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	let mut saw_ftyp = false;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		match atom {
			mp4_atom::Any::Ftyp(_) => saw_ftyp = true,
			mp4_atom::Any::Moov(m) => moov = Some(m),
			_ => {}
		}
	}
	assert!(saw_ftyp);
	let moov = moov.expect("moov");
	// bbb.mp4 has one video + one audio track.
	assert_eq!(moov.trak.len(), 2, "expected two tracks (one video, one audio)");
	let mvex = moov.mvex.as_ref().expect("mvex");
	assert_eq!(mvex.trex.len(), 2);

	// Sanity check: the merged moov must round-trip cleanly through encode.
	let mut buf = Vec::new();
	moov.encode(&mut buf).expect("encode merged moov");
}

/// Per-rendition export (a single non-first source track, e.g. moq-hls exporting
/// the audio rendition alone) must give the init moov the SAME track id its
/// re-encoded fragments carry.
///
/// bbb.mp4's audio is the second track, so its source CMAF init declares track id
/// 2, but an audio-only export re-encodes fragments as track 1 (the exporter's own
/// per-export numbering). If the moov kept the source id (2) while the moof said 1,
/// a player would reject every segment ("no tfhd for track") and stall -- the VOD
/// audio-playback bug this guards against.
#[tokio::test(start_paused = true)]
async fn single_track_export_init_matches_fragment_track_id() {
	use crate::catalog::Stream;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();

	let catalog = crate::catalog::Producer::new(&mut producer, crate::catalog::Config::default()).unwrap();
	let mut importer = crate::container::fmp4::Import::new(producer, catalog.reserve());
	importer.decode(super::import_test::BBB_COMPLETE).unwrap();

	// Audio only: unselected video is dropped, so this is a single-track export.
	let catalog_stream = crate::catalog::Consumer::<()>::new(&consumer, crate::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let selected = catalog_stream.select(crate::select::Broadcast::default().audio(crate::select::Audio::default()));
	let mut exporter = crate::container::fmp4::Export::new(crate::source::announced(&consumer).await, selected)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));

	let init = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected init bytes");

	// A fragment is a group, and ending the track is what closes the last one. The
	// next non-init fragment is a moof+mdat for the same (only) track.
	let importer = importer.finish().unwrap();
	let fragment = kio::clock::timeout(std::time::Duration::from_secs(1), exporter.next())
		.await
		.expect("exporter timed out")
		.expect("exporter result")
		.expect("expected a fragment");
	drop(importer);

	// init moov: exactly one trak, whose id must equal its trex id.
	let mut cursor = Cursor::new(init.as_ref());
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(m) = atom {
			moov = Some(m);
		}
	}
	let moov = moov.expect("moov");
	assert_eq!(moov.trak.len(), 1, "audio-only export has one track");
	let init_id = moov.trak[0].tkhd.track_id;
	let mvex = moov.mvex.as_ref().expect("mvex");
	assert_eq!(mvex.trex[0].track_id, init_id, "trex id must match its trak");

	// fragment moof: the tfhd track id must match the init.
	let mut cursor = Cursor::new(fragment.as_ref());
	let mut moof: Option<mp4_atom::Moof> = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
		if let mp4_atom::Any::Moof(m) = atom {
			moof = Some(m);
		}
	}
	let moof = moof.expect("moof");
	assert_eq!(
		moof.traf[0].tfhd.track_id, init_id,
		"fragment track id must match the init moov, or players reject the segment"
	);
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

/// `Chunk::data` reaches the bytes of either variant, so a consumer that only wants
/// to write the stream out doesn't have to match. `next` is that consumer.
#[tokio::test(start_paused = true)]
async fn chunk_data_reaches_both_variants() {
	use crate::container::fmp4::Chunk;

	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();

	live.track
		.cut(Some(moq_net::Timestamp::from_micros(33_000).unwrap()))
		.unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);

	let init = chunk_now(&mut exporter).await;
	assert!(matches!(init, Chunk::Init(_)), "the init segment comes first");
	assert_eq!(&init.data()[4..8], b"ftyp");
	assert_eq!(init.data().clone(), init.into_data());

	let fragment = chunk_now(&mut exporter).await;
	assert!(matches!(fragment, Chunk::Fragment(_)));
	assert_eq!(&fragment.data()[4..8], b"moof");
	assert_eq!(fragment.data().clone(), fragment.into_data());
}

#[tokio::test(start_paused = true)]
async fn zero_fragment_duration_waits_for_the_exact_video_endpoint() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(drain_now(&mut exporter).await.is_empty(), "unknown duration must wait");
	live.track
		.cut(Some(moq_net::Timestamp::from_micros(15_000).unwrap()))
		.unwrap();
	let fragment = chunk_now(&mut exporter).await.fragment().expect("media fragment");
	assert!(fragment.independent);
	assert_eq!(fragment.duration, std::time::Duration::from_micros(15_000));
	assert_eq!(traf_samples(&fragment.data), vec![(1, 1)]);
	assert!(drain_now(&mut exporter).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn zero_fragment_duration_uses_the_successor_then_the_cut() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(drain_now(&mut exporter).await.is_empty());
	live.track.write(video_frame(10_000, false)).unwrap();
	let first = chunk_now(&mut exporter).await.fragment().expect("first sample");
	assert_eq!(first.duration, std::time::Duration::from_micros(10_000));
	assert!(drain_now(&mut exporter).await.is_empty());
	live.track
		.cut(Some(moq_net::Timestamp::from_micros(15_000).unwrap()))
		.unwrap();
	let last = chunk_now(&mut exporter).await.fragment().expect("last sample");
	assert_eq!(last.duration, std::time::Duration::from_micros(5_000));
	assert!(drain_now(&mut exporter).await.is_empty());
}

/// One sample per fragment hides the B-frames a reference frame's successor gap spans, so H.264
/// whose catalog declares no `reorder` takes no more than the 30 fps cadence. Declaring
/// `reorder: 0` says it presents in decode order, so the 50 ms gap is a real duration.
#[tokio::test(start_paused = true)]
async fn zero_fragment_duration_trusts_a_long_gap_only_without_reordering() {
	let cadence = moq_net::Timestamp::from_scale(1_000, 30_000)
		.unwrap()
		.try_into()
		.unwrap();
	for (reorder, expected) in [(None, cadence), (Some(0), std::time::Duration::from_millis(50))] {
		let mut live = Live::avc3();
		for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
			config.reorder = reorder;
		}
		live.track.write(video_frame(0, true)).unwrap();
		live.track.write(video_frame(50_000, false)).unwrap();
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_fragment_duration(std::time::Duration::ZERO);
		chunk_now(&mut exporter).await.init().expect("init");
		let first = chunk_now(&mut exporter).await.fragment().expect("first sample");
		assert_eq!(first.duration, expected, "reorder {reorder:?}");
	}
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

/// An audio group the publisher filled with several packets comes out as one fragment,
/// not one per packet: the boundary in the file is the one on the wire.
#[tokio::test(start_paused = true)]
async fn audio_fragment_is_the_publisher_group() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// Three 20 ms packets in one group, then a packet opening the next.
	for i in 0..4u64 {
		live.track
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i % 3 == 0))
			.unwrap();
	}

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert!(fragment.independent, "audio fragments are always independent");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 3)]);
	assert!(
		(fragment.duration.as_secs_f64() - 0.06).abs() < 1e-4,
		"expected three 20 ms packets, got {:?}",
		fragment.duration
	);
	// The one-frame-per-fragment mode is the explicit way back to per-packet output.
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut exporter).await.init().expect("init");
	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 1)]);
}

/// A closed group is complete even when the live publisher pauses before its successor.
#[tokio::test(start_paused = true)]
async fn closed_audio_group_flushes_without_a_successor() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	live.track.write(raw_frame(0, &[0x08, 0xaa], true)).unwrap();
	live.track.write(raw_frame(20_000, &[0x08, 0xbb], false)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(
		drain_now(&mut exporter).await.is_empty(),
		"an open group stays buffered"
	);

	live.track.cut(None).unwrap();
	let fragment = chunk_now(&mut exporter).await.fragment().expect("closed group");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 2)]);
	assert!(drain_now(&mut exporter).await.is_empty(), "the track is still live");

	live.track.write(raw_frame(500_000, &[0x08, 0xcc], true)).unwrap();
	live.track.cut(None).unwrap();
	let fragment = chunk_now(&mut exporter).await.fragment().expect("resumed group");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 1)]);
}

/// An audio track nobody cuts buffers until something does. The explicit cap is that
/// something, and it says out loud how much latency the caller accepts.
#[tokio::test(start_paused = true)]
async fn uncut_audio_waits_for_the_explicit_cap() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// Two seconds of 20 ms packets in one group.
	for i in 0..100u64 {
		live.track
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i == 0))
			.unwrap();
	}

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(
		drain_now(&mut exporter).await.is_empty(),
		"an open group is not a fragment yet"
	);

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_fragment_duration(std::time::Duration::from_millis(200));
	chunk_now(&mut exporter).await.init().expect("init");
	let fragments = drain_now(&mut exporter).await;
	// Ten packets per cap; the last ten wait for a successor that never comes.
	let counts: Vec<usize> = fragments.iter().map(|f| traf_samples(&f.data)[0].1).collect();
	assert_eq!(counts, vec![10; 9]);
	for fragment in &fragments {
		assert_eq!(fragment.duration, std::time::Duration::from_millis(200));
	}
}

#[tokio::test(start_paused = true)]
async fn opus_frame_duration_from_toc() {
	use hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// TOC 0x08: config 1 (SILK 20 ms), code 0 (one frame) = 960 samples at 48 kHz.
	live.track.write(raw_frame(0, &[0x08, 0xaa, 0xbb, 0xcc], true)).unwrap();
	// The next group closes the first packet's fragment.
	live.track
		.write(raw_frame(20_000, &[0x08, 0xaa, 0xbb, 0xcc], true))
		.unwrap();

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter)
		.await
		.init()
		.expect("the init segment comes first");

	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert!(
		(fragment.duration.as_secs_f64() - 0.02).abs() < 1e-4,
		"expected the 20 ms TOC duration, got {:?}",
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

/// A long GOP must not cost a stack frame per sample.
///
/// Appending a frame to a track's buffer restarts the search for work, and
/// doing that by calling back into the poll leaves one stack frame behind per
/// buffered sample. A track buffers a whole GOP, so ten seconds of 60 fps video
/// overflows the stack rather than emitting a fragment.
///
/// The thread is given a small stack on purpose. The default is large enough to
/// need thousands of frames before it fails, which is more video than a test
/// should have to build; 1 MiB fails on the recursive version at this GOP
/// length and is ample for the iterative one.
#[test]
fn a_long_gop_does_not_cost_a_stack_frame_per_sample() {
	let run = std::thread::Builder::new()
		.stack_size(1024 * 1024)
		.spawn(|| {
			let rt = tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.expect("runtime");

			rt.block_on(async {
				let mut live = Live::avc3();
				// Ten seconds of 60 fps in one GOP, closed by the next keyframe.
				for i in 0..600u64 {
					live.track.write(video_frame(i * 16_666, i == 0)).unwrap();
				}
				live.track.write(video_frame(600 * 16_666, true)).unwrap();

				let mut exporter =
					crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
						.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
				assert!(
					chunk_now(&mut exporter).await.init().is_some(),
					"first chunk must be the init segment"
				);

				// The whole GOP in one fragment, which is also what says the
				// loop kept appending rather than emitting early.
				let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
				assert!(fragment.independent, "a GOP opens on a keyframe");
				// All 600 frames, so an exporter that emitted a partial fragment
				// early would fail here rather than pass on any positive duration.
				// A lower bound rather than an exact figure: the trailing sample's
				// duration is the exporter's to infer, and one frame either way is
				// not what this test is about.
				let gop = std::time::Duration::from_micros(600 * 16_666);
				assert!(
					fragment.duration >= gop && fragment.duration < gop + std::time::Duration::from_millis(50),
					"the fragment holds {:?} of a {:?} GOP",
					fragment.duration,
					gop
				);
			});
		})
		.expect("spawn");

	run.join().expect("a long GOP overflowed the stack");
}

/// A live A/V broadcast: one Legacy Opus track beside the H.264 one.
fn live_av() -> (Live, crate::container::Producer<crate::catalog::hang::Wire>) {
	use hang::catalog::{AudioCodec, AudioConfig, Container};

	let mut live = Live::avc3();
	let audio = live.add_track(".opus", |catalog, name| {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	(live, audio)
}

#[tokio::test(start_paused = true)]
async fn synthesized_init_has_empty_chunk_offsets() {
	use mp4_atom::Decode;

	let (mut live, mut audio) = live_av();
	live.track.write(video_frame(0, true)).unwrap();
	audio.write(raw_frame(0, &[0x08, 0xaa], true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut data = init.as_ref();
	mp4_atom::Ftyp::decode(&mut data).unwrap();
	let moov = mp4_atom::Moov::decode(&mut data).unwrap();
	assert_eq!(moov.trak.len(), 2);
	for trak in moov.trak {
		let stbl = trak.mdia.minf.stbl;
		assert!(stbl.stco.expect("missing stco").entries.is_empty());
		assert!(stbl.co64.is_none());
	}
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

/// The `(video, audio)` track ids declared by an init segment.
fn track_ids(init: &Bytes) -> (u32, u32) {
	let mut cursor = Cursor::new(init.as_ref());
	let mut video = None;
	let mut audio = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		let mp4_atom::Any::Moov(moov) = atom else {
			continue;
		};
		for trak in &moov.trak {
			let id = trak.tkhd.track_id;
			let slot = match trak.mdia.hdlr.handler.to_string().as_str() {
				"vide" => &mut video,
				"soun" => &mut audio,
				other => panic!("unexpected handler {other}"),
			};
			assert!(
				slot.replace(id).is_none(),
				"several traks of one kind: ids are ambiguous"
			);
		}
	}
	(video.expect("a video trak"), audio.expect("an audio trak"))
}

/// The `(track_id, sample count)` of every `traf` in a media fragment.
fn traf_samples(fragment: &Bytes) -> Vec<(u32, usize)> {
	let mut cursor = Cursor::new(fragment.as_ref());
	let mut trafs = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
		let mp4_atom::Any::Moof(moof) = atom else {
			continue;
		};
		for traf in moof.traf {
			let samples = traf.trun.iter().map(|trun| trun.samples.len()).sum();
			trafs.push((traf.tfhd.track_id, samples));
		}
	}
	trafs
}

/// The presentation time each fragment starts at (its `tfdt`), in seconds, read
/// at the timescale its track declares in the init segment.
fn fragment_starts(init: &Bytes, fragments: &[crate::container::fmp4::Fragment]) -> Vec<(u32, f64)> {
	let mut cursor = Cursor::new(init.as_ref());
	let mut scales = std::collections::BTreeMap::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			for trak in &moov.trak {
				scales.insert(trak.tkhd.track_id, f64::from(trak.mdia.mdhd.timescale));
			}
		}
	}
	fragments
		.iter()
		.map(|fragment| {
			let traf = super::first_traf(&fragment.data);
			let track_id = traf.tfhd.track_id;
			let tfdt = traf.tfdt.expect("a tfdt").base_media_decode_time;
			(track_id, tfdt as f64 / scales[&track_id])
		})
		.collect()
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

/// Every track's own fragments must ascend in start time, whatever the order
/// they are interleaved in.
fn assert_each_track_ascends(init: &Bytes, fragments: &[crate::container::fmp4::Fragment]) {
	let starts = fragment_starts(init, fragments);
	let mut previous: std::collections::BTreeMap<u32, f64> = std::collections::BTreeMap::new();
	for (id, start) in &starts {
		if let Some(previous) = previous.insert(*id, *start) {
			assert!(
				*start > previous,
				"track {id} starts at {start}s after starting at {previous}s: {starts:?}",
			);
		}
	}
}

/// The `mfhd` sequence numbers must ascend from one fragment to the next, which
/// is what ISO/IEC 14496-12 section 8.8.5 asks of a file.
fn assert_ascending_sequence_numbers(fragments: &[crate::container::fmp4::Fragment]) {
	let numbers: Vec<u32> = fragments
		.iter()
		.map(|fragment| {
			let mut cursor = Cursor::new(fragment.data.as_ref());
			while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode fragment") {
				if let mp4_atom::Any::Moof(moof) = atom {
					return moof.mfhd.sequence_number;
				}
			}
			panic!("a fragment with no moof");
		})
		.collect();
	for pair in numbers.windows(2) {
		assert!(
			pair[1] > pair[0],
			"sequence numbers must ascend in file order, got {numbers:?}",
		);
	}
}

/// Every media fragment the exporter can produce without waiting for more input.
async fn drain_now(
	exporter: &mut crate::container::fmp4::Export<crate::catalog::Consumer>,
) -> Vec<crate::container::fmp4::Fragment> {
	let mut fragments = Vec::new();
	while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await {
		match next.expect("exporter failed") {
			Some(chunk) => fragments.push(chunk.fragment().expect("a media fragment after the init")),
			None => break,
		}
	}
	fragments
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

/// One Annex-B access unit at `timestamp_us`.
fn annexb_frame(timestamp_us: u64, nals: &[&[u8]]) -> crate::container::Frame {
	let mut payload = BytesMut::new();
	for nal in nals {
		payload.extend_from_slice(&[0, 0, 0, 1]);
		payload.extend_from_slice(nal);
	}
	crate::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(timestamp_us).unwrap(),
		decode: None,
		payload: payload.freeze(),
		keyframe: true,
		duration: None,
	}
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

/// The video sample entry declared by an init segment.
fn video_codec(init: &Bytes) -> mp4_atom::Codec {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		let mp4_atom::Any::Moov(moov) = atom else {
			continue;
		};
		for trak in &moov.trak {
			if trak.mdia.hdlr.handler.to_string() == "vide" {
				return trak.mdia.minf.stbl.stsd.codecs[0].clone();
			}
		}
	}
	panic!("no video trak in the init");
}

/// High 10: chroma format and bit depth are not in the codec string, so fMP4
/// export keeps waiting for the SPS.
fn wait_for_sps(live: &mut Live) {
	use hang::catalog::VideoCodec;

	let mut catalog = live.catalog.modify(None).unwrap();
	let config = catalog.video.renditions.values_mut().next().expect("video");
	let VideoCodec::H264(h264) = &mut config.codec else {
		panic!("expected H.264");
	};
	h264.profile = 110;
}

/// The next chunk, required to be ready without another frame arriving.
async fn chunk_now(
	exporter: &mut crate::container::fmp4::Export<crate::catalog::Consumer>,
) -> crate::container::fmp4::Chunk {
	kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
		.await
		.expect("waited for a successor frame")
		.expect("exporter failed")
		.expect("expected a chunk")
}

#[tokio::test(start_paused = true)]
async fn video_cut_preserves_the_exact_duration_without_a_successor() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(10_000, false)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(drain_now(&mut exporter).await.is_empty());
	live.track
		.cut(Some(moq_net::Timestamp::from_micros(15_000).unwrap()))
		.unwrap();
	let fragment = chunk_now(&mut exporter).await.fragment().expect("closed video group");
	assert_eq!(fragment.duration, std::time::Duration::from_micros(15_000));
	assert_eq!(traf_samples(&fragment.data), vec![(1, 2)]);
	assert!(drain_now(&mut exporter).await.is_empty());
}

/// A 20 ms Opus packet (TOC config 1, one frame).
const OPUS: &[u8] = &[0x08, 0xaa, 0xbb, 0xcc];

/// Write `count` 20 ms Opus packets from `start_us`, in 100 ms groups.
fn write_audio(audio: &mut crate::container::Producer<crate::catalog::hang::Wire>, start_us: u64, count: u64) {
	for i in 0..count {
		audio.write(raw_frame(start_us + i * 20_000, OPUS, i % 5 == 0)).unwrap();
	}
}

/// The samples each track id carries across `fragments`.
fn samples_per_track(fragments: &[crate::container::fmp4::Fragment]) -> std::collections::BTreeMap<u32, usize> {
	let mut samples = std::collections::BTreeMap::new();
	for fragment in fragments {
		for (id, count) in traf_samples(&fragment.data) {
			*samples.entry(id).or_default() += count;
		}
	}
	samples
}

/// [`Export::stats`](crate::container::fmp4::Export::stats) counts each track's samples as the
/// fragments handed out carry them.
fn assert_stats_match<S: crate::catalog::Stream>(
	exporter: &crate::container::fmp4::Export<S>,
	fragments: &[crate::container::fmp4::Fragment],
) -> crate::container::fmp4::stats::Export {
	let stats = exporter.stats();
	let counted: std::collections::BTreeMap<u32, usize> = stats
		.tracks
		.iter()
		.map(|(id, track)| (*id, track.samples as usize))
		.collect();
	assert_eq!(counted, samples_per_track(fragments), "{stats:?}");
	stats
}

/// The first error the exporter returns, skipping any chunks before it.
async fn error_now(exporter: &mut crate::container::fmp4::Export<crate::catalog::Consumer>) -> crate::Error {
	loop {
		match kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
			.await
			.expect("the exporter stalled instead of failing")
		{
			Ok(Some(_)) => continue,
			Ok(None) => panic!("the export ended instead of failing"),
			Err(err) => return err,
		}
	}
}

/// A track the catalog cannot describe yet holds the init. Audio published meanwhile
/// is read as it arrives and written right after the init, rather than parked on one
/// packet until the max delay skips the rest (moq-dev/moq#4770).
#[tokio::test(start_paused = true)]
async fn audio_before_the_first_keyframe_is_kept() {
	let (mut live, mut audio) = live_av();
	// High 10: the codec string does not carry chroma or bit depth, so the init
	// still waits for the SPS. A baseline catalog would be described immediately.
	wait_for_sps(&mut live);
	// The CLI's default max delay: a parked reader falls behind it within a second.
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_millis(500)));

	// Two seconds of audio, published live with no video yet.
	for i in 0..20u64 {
		write_audio(&mut audio, i * 100_000, 5);
		let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
		assert!(pending.is_err(), "a chunk before the video could be described");
	}
	live.track.write(video_frame(2_000_000, true)).unwrap();
	write_audio(&mut audio, 2_000_000, 1);

	let init = chunk_now(&mut exporter).await.init().expect("init");
	let (_, audio_id) = track_ids(&init);
	let fragments = drain_now(&mut exporter).await;
	assert_each_track_ascends(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);

	let starts = fragment_starts(&init, &fragments);
	assert_eq!(
		starts.first(),
		Some(&(audio_id, 0.0)),
		"the file starts with the first audio"
	);
	assert_eq!(
		samples_per_track(&fragments)[&audio_id],
		100,
		"every closed audio group is written"
	);
	// The audio cut while the init waited counts once it is handed out, not before.
	assert_stats_match(&exporter, &fragments);
}

/// A rendition that leaves the catalog after the init and returns with the same sample
/// entry is written under the track the moov declared (moq-dev/moq#4769). The video goes
/// first in the moov, so a fresh id for it would be one the moov never declared.
#[tokio::test(start_paused = true)]
async fn returning_rendition_keeps_its_track_id() {
	let (mut live, mut audio) = live_av();
	let name = live.track.name().to_string();
	for i in 0..3u64 {
		live.track.write(video_frame(i * 33_000, i == 0)).unwrap();
	}
	write_audio(&mut audio, 0, 6);

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let (video_id, audio_id) = track_ids(&init);
	let mut fragments = drain_now(&mut exporter).await;

	// The camera turns off, then back on a second later.
	let config = live
		.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.remove(&name)
		.unwrap();
	fragments.extend(drain_now(&mut exporter).await);
	live.track.write(video_frame(1_000_000, true)).unwrap();
	live.catalog.modify(None).unwrap().video.renditions.insert(name, config);
	fragments.extend(drain_now(&mut exporter).await);
	live.track.write(video_frame(1_033_000, false)).unwrap();
	live.track.write(video_frame(1_066_000, true)).unwrap();
	fragments.extend(drain_now(&mut exporter).await);

	assert_each_track_ascends(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);
	let starts = fragment_starts(&init, &fragments);
	assert!(
		starts.iter().all(|(id, _)| [video_id, audio_id].contains(id)),
		"every fragment belongs to a declared track: {starts:?}"
	);
	assert!(
		starts.contains(&(video_id, 1.0)),
		"the returning video is written: {starts:?}"
	);
}

/// Add an Opus rendition to `live`, returning its producer and name.
fn add_opus(live: &mut Live) -> (crate::container::Producer<crate::catalog::hang::Wire>, String) {
	use hang::catalog::{AudioCodec, AudioConfig, Container};

	let audio = live.add_track(".opus", |catalog, name| {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name, config);
	});
	let name = audio.name().to_string();
	(audio, name)
}

/// The moov is out, so a rendition that joins later has no track to write to.
#[tokio::test(start_paused = true)]
async fn a_rendition_joining_after_the_init_fails() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	let (_audio, name) = add_opus(&mut live);
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackAdded(added)) if *added == name),
		"{err:?}"
	);
}

/// A capture that loses its microphone fails the audio track, keeps it listed while it drains,
/// and lists the reopened one under a new name, either before or after a reader sees the failure.
/// The replacement continues the declared audio track while the video plays on.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_continues_on_its_replacement() {
	for (listed_first, retired_unread) in [(false, false), (true, false), (false, true)] {
		let (mut live, audio) = live_av();
		let failed = audio.name().to_string();
		let mut audio = audio;
		live.track.write(video_frame(0, true)).unwrap();
		write_audio(&mut audio, 0, 6);
		let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
		let ids = track_ids(&chunk_now(&mut exporter).await.init().expect("init"));
		let mut fragments = drain_now(&mut exporter).await;

		let mut replacement = None;
		if listed_first {
			replacement = Some(add_opus(&mut live).0);
			fragments.extend(drain_now(&mut exporter).await);
		}
		drop(audio);
		live.track.write(video_frame(100_000, true)).unwrap();
		// Unless the publisher retires the failed rendition in the snapshot that lists its
		// replacement, before the export reads the failure.
		if !retired_unread {
			fragments.extend(drain_now(&mut exporter).await);
		}
		let mut replacement = replacement.unwrap_or_else(|| add_opus(&mut live).0);
		if retired_unread {
			live.catalog.modify(None).unwrap().audio.renditions.remove(&failed);
		}
		// A replacement is new content, read from its live edge, as a moved rendition is.
		fragments.extend(drain_now(&mut exporter).await);
		write_audio(&mut replacement, 1_000_000, 5);
		fragments.extend(drain_now(&mut exporter).await);
		write_audio(&mut replacement, 1_100_000, 1);
		live.track.write(video_frame(1_100_000, true)).unwrap();
		live.catalog.modify(None).unwrap().audio.renditions.remove(&failed);
		live.track.write(video_frame(1_200_000, true)).unwrap();
		let replacement_name = replacement.name().to_string();
		let _finished = replacement.finish().unwrap();
		fragments.extend(drain_now(&mut exporter).await);

		let samples = samples_per_track(&fragments);
		assert_eq!(
			samples.get(&ids.1),
			Some(&12),
			"listed first: {listed_first}: {samples:?}"
		);
		assert!(samples[&ids.0] >= 3, "the video played on: {samples:?}");
		assert_eq!(samples.len(), 2, "no track beyond the init's: {samples:?}");
		let stats = assert_stats_match(&exporter, &fragments);
		assert_eq!(stats.tracks[&ids.1].rendition, replacement_name, "{stats:?}");
	}
}

/// An audio-only export whose replacement was listed before the failure reads it from the poll
/// that continues the failed track: nothing else would wake the export for its first frames.
#[tokio::test(start_paused = true)]
async fn a_continued_track_wakes_the_export() {
	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	config.container = hang::catalog::Container::Legacy;
	let mut live = Live::audio(config);
	write_audio(&mut live.track, 0, 6);
	// One fragment per frame, so nothing of the failed track is left to write when it fails.
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;
	let (mut replacement, _) = add_opus(&mut live);
	drain_now(&mut exporter).await;

	let woken = Arc::new(Woken::default());
	let waker = std::task::Waker::from(woken.clone());
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = Box::pin(exporter.next_chunk());
	assert!(next.as_mut().poll(&mut cx).is_pending());
	drop(live.track);
	// The failure wakes the export, whose next poll continues the track on the replacement.
	assert!(woken.take(), "the failure woke the export");
	assert!(next.as_mut().poll(&mut cx).is_pending());
	write_audio(&mut replacement, 1_000_000, 6);
	kio::clock::sleep(std::time::Duration::from_millis(10)).await;
	assert!(woken.take(), "the replacement's frames woke the export");
	let chunk = kio::clock::timeout(std::time::Duration::from_secs(1), next)
		.await
		.expect("the export wrote the replacement")
		.expect("exporter failed")
		.expect("a chunk");
	let samples = samples_per_track(&[chunk.fragment().expect("a fragment")]);
	assert_eq!(
		samples.keys().copied().collect::<Vec<_>>(),
		[1],
		"the declared track: {samples:?}"
	);
}

/// A rendition that joins after the init waits only while a declared track of its medium could
/// still fail: once that one ends cleanly, it is a track the init never declared.
#[tokio::test(start_paused = true)]
async fn a_spare_rendition_fails_once_its_medium_ends_cleanly() {
	let (mut live, mut audio) = live_av();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	let (_spare, name) = add_opus(&mut live);
	drain_now(&mut exporter).await;
	let _finished = audio.finish().unwrap();
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackAdded(added)) if *added == name),
		"{err:?}"
	);
}

/// A video that fails before supplying its codec configuration leaves the init to the audio,
/// which plays on without it. While the publisher keeps the failed video listed, a later catalog
/// update neither reads it again nor takes it for a rendition the init never declared.
#[tokio::test(start_paused = true)]
async fn a_track_failing_before_its_config_leaves_the_init_to_the_rest() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	// The baseline catalog would describe the video without its SPS.
	wait_for_sps(&mut live);
	write_audio(&mut audio, 0, 5);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	let early = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(early.is_err(), "the init waits on the video's config: {early:?}");
	drop(live.track);
	write_audio(&mut audio, 100_000, 5);

	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut fragments = drain_now(&mut exporter).await;
	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.get_mut(&name)
		.unwrap()
		.bitrate = Some(64_000);
	write_audio(&mut audio, 200_000, 5);
	let _finished = audio.finish().unwrap();
	live.catalog.finish().unwrap();
	let mut cursor = Cursor::new(init.as_ref());
	let mut handlers = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			handlers.extend(moov.trak.iter().map(|trak| trak.mdia.hdlr.handler.to_string()));
		}
	}
	assert_eq!(handlers, ["soun"], "only the audio is declared");
	fragments.extend(drain_now(&mut exporter).await);
	assert_eq!(
		samples_per_track(&fragments).values().sum::<usize>(),
		15,
		"the audio went out"
	);
}

/// With nothing else reading, a track dropped unfinished still fails the export.
#[tokio::test(start_paused = true)]
async fn the_last_dropped_track_fails_the_export() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drop(live.track);
	let err = error_now(&mut exporter).await;
	assert!(matches!(err, crate::Error::Moq(moq_net::Error::Dropped)), "{err:?}");
}

/// Catalog hints that don't reach the sample entry may churn; a change that does fails
/// the export instead of writing samples the moov misdescribes.
#[tokio::test(start_paused = true)]
async fn a_changed_sample_entry_fails() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.get_mut(&name)
		.unwrap()
		.bitrate = Some(64_000);
	drain_now(&mut exporter).await;

	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.get_mut(&name)
		.unwrap()
		.channel_count = 1;
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// An OpusHead for `channels` channels with `pre_skip`, as a catalog description. Its
/// input rate is 44.1 kHz: metadata the 48 kHz guess has no way to know.
fn opus_head(channels: u32, pre_skip: u16) -> Bytes {
	crate::codec::opus::Config::new(44_100, channels)
		.with_pre_skip(pre_skip)
		.encode()
		.unwrap()
}

/// Set the catalog description of the audio rendition `name`.
fn describe_audio(live: &mut Live, name: &str, description: Bytes) {
	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.get_mut(name)
		.unwrap()
		.description = Some(description);
}

/// The pre-skip of the Opus sample entry in `init`.
fn init_pre_skip(init: &Bytes) -> u16 {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		let mp4_atom::Any::Moov(moov) = atom else {
			continue;
		};
		for trak in &moov.trak {
			if let mp4_atom::Codec::Opus(opus) = &trak.mdia.minf.stbl.stsd.codecs[0] {
				return opus.dops.pre_skip;
			}
		}
	}
	panic!("no Opus trak in the init");
}

/// A browser declares Opus before its encoder reports the OpusHead. The head that follows
/// settles the guessed pre-skip rather than failing the export, and binds it from then on.
#[tokio::test(start_paused = true)]
async fn a_later_opus_head_settles_the_guess() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	assert_eq!(init_pre_skip(&init), 0, "the init carries the guess");
	drain_now(&mut exporter).await;

	describe_audio(&mut live, &name, opus_head(2, 312));
	write_audio(&mut audio, 120_000, 5);
	assert!(!drain_now(&mut exporter).await.is_empty(), "the audio keeps flowing");

	describe_audio(&mut live, &name, opus_head(2, 120));
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// An OpusHead that settles the guess before the init is written lands in the init.
#[tokio::test(start_paused = true)]
async fn an_opus_head_before_the_init_is_written() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	// The video codec string cannot describe this profile, so the init waits.
	wait_for_sps(&mut live);
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	assert!(
		kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
			.await
			.is_err(),
		"the init waits for the video"
	);

	describe_audio(&mut live, &name, opus_head(2, 312));
	live.track.write(video_frame(0, true)).unwrap();
	let init = chunk_now(&mut exporter).await.init().expect("init");
	assert_eq!(init_pre_skip(&init), 312);
}

/// An OpusHead with another channel count or gain is a different track, not a settled
/// guess: the gain changes every sample, so a written init can't keep a guessed one.
#[tokio::test(start_paused = true)]
async fn an_opus_head_that_disagrees_fails() {
	an_opus_head_fails(1, opus_head(1, 312)).await;
	an_opus_head_fails(2, opus_head_gain(-1536)).await;
}

/// A browser that reconnects returns without its head, then sends the same head again.
/// The settled entry holds through both.
#[tokio::test(start_paused = true)]
async fn a_settled_opus_head_survives_a_return() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	describe_audio(&mut live, &name, opus_head(2, 312));
	drain_now(&mut exporter).await;

	let mut config = live
		.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.remove(&name)
		.unwrap();
	drain_now(&mut exporter).await;
	write_audio(&mut audio, 1_000_000, 5);
	config.description = None;
	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(name.clone(), config);
	drain_now(&mut exporter).await;
	describe_audio(&mut live, &name, opus_head(2, 312));
	write_audio(&mut audio, 1_100_000, 5);
	assert!(!drain_now(&mut exporter).await.is_empty(), "the audio keeps flowing");
}

/// An OpusHead for stereo with `output_gain`.
fn opus_head_gain(output_gain: i16) -> Bytes {
	let mut head = crate::codec::opus::Config::new(44_100, 2).with_pre_skip(312);
	head.output_gain = output_gain;
	head.encode().unwrap()
}

/// Declare stereo Opus without a head, write the init, then fail on `head` for `channels`.
async fn an_opus_head_fails(channels: u32, head: Bytes) {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	let mut catalog = live.catalog.modify(None).unwrap();
	let config = catalog.audio.renditions.get_mut(&name).unwrap();
	config.channel_count = channels;
	config.description = Some(head);
	drop(catalog);
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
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

/// An out-of-band H.264 rendition whose catalog swaps its avcC would write samples the
/// moov misdescribes, so the export fails.
#[tokio::test(start_paused = true)]
async fn a_changed_catalog_description_fails() {
	use hang::catalog::{Container, H264, VideoConfig};

	let avcc = |pps: &'static [u8]| {
		crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(pps)]).unwrap()
	};
	let mut live = Live::new(".avc1", |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		config.container = Container::Legacy;
		config.description = Some(avcc(PPS));
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let name = live.track.name().to_string();
	live.track
		.write(raw_frame(0, &[0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21], true))
		.unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	live.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut(&name)
		.unwrap()
		.description = Some(avcc(&[0x68, 0xce, 0x3c, 0x81]));
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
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

/// An avc3 init lists no parameter sets, so a keyframe that has none to carry would be
/// undecodable. The export fails instead of writing it.
#[tokio::test(start_paused = true)]
async fn an_in_band_keyframe_without_parameter_sets_fails() {
	let mut live = Live::avc3();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	live.track.write(annexb_frame(0, &[IDR])).unwrap();
	live.track.finish_in_place().unwrap();
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(
			&err,
			crate::Error::Annexb(crate::codec::annexb::Error::MissingParameterSet("SPS"))
		),
		"{err:?}"
	);
}

/// A returning rendition whose sample entry differs can't reuse its track.
#[tokio::test(start_paused = true)]
async fn an_incompatible_return_fails() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	let mut config = live
		.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.remove(&name)
		.unwrap();
	drain_now(&mut exporter).await;
	config.sample_rate = 24_000;
	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(name.clone(), config);
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// A returning rendition is resubscribed after the last group read, so the group the
/// publisher still caches is not written twice, and its new groups follow.
#[tokio::test(start_paused = true)]
async fn a_return_resumes_after_its_last_group() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 11);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	let config = live
		.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.remove(&name)
		.unwrap();
	drain_now(&mut exporter).await;
	live.catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(name.clone(), config);
	assert!(
		drain_now(&mut exporter).await.is_empty(),
		"the cached group was replayed"
	);

	write_audio(&mut audio, 220_000, 6);
	assert!(
		!drain_now(&mut exporter).await.is_empty(),
		"the new group was not written"
	);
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

/// A lone track that only sends a parameter set its transform absorbs still starts the
/// wait, though no frame comes out; until it reads anything, the export waits unbounded.
#[tokio::test(start_paused = true)]
async fn an_absorbed_parameter_set_starts_the_wait() {
	async fn pending(exporter: &mut crate::container::fmp4::Export<crate::catalog::Consumer>) -> bool {
		kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
			.await
			.is_err()
	}

	let mut live = Live::avc3();
	let video = live.track.name().to_string();
	wait_for_sps(&mut live);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));

	assert!(
		pending(&mut exporter).await,
		"an export that read nothing ended or failed"
	);
	tokio::time::advance(std::time::Duration::from_secs(60)).await;
	assert!(
		pending(&mut exporter).await,
		"the wait started before anything was read"
	);

	// A PPS alone, its group left open: absorbed, since it can't describe the track.
	live.track.write(annexb_frame(0, &[PPS])).unwrap();
	assert!(pending(&mut exporter).await, "a chunk or an error from a lone PPS");
	tokio::time::advance(std::time::Duration::from_secs(29)).await;
	assert!(pending(&mut exporter).await, "the wait ran out early");
	tokio::time::advance(std::time::Duration::from_secs(1)).await;

	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackUndescribed(names)) if *names == [video]),
		"{err:?}"
	);
}

/// An HEVC Main 10 source: the catalog's codec string carries no chroma format or bit
/// depth, so the track waits for its SPS and declares the depth the SPS states.
#[tokio::test(start_paused = true)]
async fn hevc_main10_is_described_from_its_sps() {
	use hang::catalog::{Container, H265, VideoConfig};

	// One keyframe of a 64x64 4:2:0 10-bit stream from x265 (`-profile:v main10`).
	const VPS: &[u8] = &[
		0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
		0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
	];
	const SPS: &[u8] = &[
		0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e,
		0xa0, 0x20, 0x81, 0x04, 0xd9, 0x65, 0x66, 0x92, 0x4c, 0xaf, 0x01, 0x68, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08,
		0x00, 0x00, 0x03, 0x00, 0xf0, 0x40,
	];
	const PPS: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x22, 0x40];
	const IDR: &[u8] = &[0x28, 0x01, 0xaf, 0x08, 0x60, 0xf9, 0x2a, 0x5c, 0xf3, 0x65, 0x62, 0xe8];

	let mut live = Live::new(".hevc", |catalog, name| {
		let mut config = VideoConfig::new(H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 2,
			profile_compatibility_flags: [0x20, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 0x1e,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before the SPS: {pending:?}");

	let mut keyframe = BytesMut::new();
	for nal in [VPS, SPS, PPS, IDR] {
		keyframe.extend_from_slice(&[0, 0, 0, 1]);
		keyframe.extend_from_slice(nal);
	}
	live.track
		.write(crate::container::Frame {
			timestamp: moq_net::Timestamp::from_micros(0).unwrap(),
			decode: None,
			payload: keyframe.freeze(),
			keyframe: true,
			duration: None,
		})
		.unwrap();

	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut cursor = Cursor::new(init.as_ref());
	let mut moov = None;
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(value) = atom {
			moov = Some(value);
		}
	}
	let trak = &moov.expect("init segment missing moov").trak[0];
	let mp4_atom::Codec::Hev1(hev1) = &trak.mdia.minf.stbl.stsd.codecs[0] else {
		panic!("expected an hev1 sample entry");
	};
	assert_eq!((hev1.visual.width, hev1.visual.height), (64, 64));
	assert_eq!(hev1.hvcc.general_profile_idc, 2, "Main 10");
	assert_eq!(hev1.hvcc.chroma_format_idc, 1, "4:2:0");
	assert_eq!(hev1.hvcc.bit_depth_luma_minus8, 2, "10-bit luma");
	assert_eq!(hev1.hvcc.bit_depth_chroma_minus8, 2, "10-bit chroma");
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

/// The single track's media timescale, from an init segment.
fn timescale(init: &Bytes) -> u32 {
	let mut cursor = Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			return moov.trak[0].mdia.mdhd.timescale;
		}
	}
	panic!("no moov");
}

/// The catalog codec string and dimensions are enough, so the init is written
/// before any media frame arrives.
#[tokio::test(start_paused = true)]
async fn annexb_init_is_written_before_the_first_keyframe() {
	let live = Live::avc3();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init before any frame");
	let mp4_atom::Codec::Avc3(avc3) = video_codec(&init) else {
		panic!("expected an avc3 sample entry");
	};
	assert!(avc3.avcc.sequence_parameter_sets.is_empty());
	assert_eq!((avc3.visual.width, avc3.visual.height), (320, 240));
	assert!(drain_now(&mut exporter).await.is_empty(), "no media has been published");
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

/// Changing the catalog profile changes the sample entry the moov declared.
#[tokio::test(start_paused = true)]
async fn a_changed_catalog_profile_fails() {
	let mut live = Live::avc3();
	let name = live.track.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	{
		use hang::catalog::VideoCodec;
		let mut catalog = live.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.get_mut(&name).unwrap();
		let VideoCodec::H264(h264) = &mut config.codec else {
			panic!("expected H.264");
		};
		h264.profile = 0x4d;
	}
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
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

/// High 10 cannot be described from the codec string, so the init waits for the
/// SPS and then declares avc1 with that SPS inside the avcC.
#[tokio::test(start_paused = true)]
async fn high10_waits_for_its_sps() {
	let mut live = Live::avc3();
	wait_for_sps(&mut live);
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before the SPS: {pending:?}");

	live.track.write(video_frame(0, true)).unwrap();
	live.track.finish_in_place().unwrap();
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mp4_atom::Codec::Avc1(avc1) = video_codec(&init) else {
		panic!("expected an avc1 sample entry");
	};
	assert_eq!(avc1.avcc.sequence_parameter_sets[0].as_slice(), SPS);
	assert_eq!(avc1.avcc.picture_parameter_sets[0].as_slice(), PPS);
	assert_eq!((avc1.visual.width, avc1.visual.height), (320, 240));
}

/// High is 4:2:0 8-bit, so the catalog inits an avc3 entry and states that in the
/// avcC extension. The SPS is not in the record.
#[tokio::test(start_paused = true)]
async fn high_profile_inits_from_the_catalog() {
	let mut live = Live::avc3();
	{
		use hang::catalog::VideoCodec;
		let mut catalog = live.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.values_mut().next().unwrap();
		let VideoCodec::H264(h264) = &mut config.codec else {
			panic!("expected H.264");
		};
		h264.profile = 100;
		h264.constraints = 0;
		h264.level = 0x1f;
	}
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init before any frame");
	let mp4_atom::Codec::Avc3(avc3) = video_codec(&init) else {
		panic!("expected an avc3 sample entry");
	};
	assert_eq!(avc3.avcc.avc_profile_indication, 100);
	assert!(avc3.avcc.sequence_parameter_sets.is_empty());
	let ext = avc3.avcc.ext.as_ref().expect("High requires the avcC extension");
	assert_eq!(ext.chroma_format, 1);
	assert_eq!(ext.bit_depth_luma, 8);
	assert_eq!(ext.bit_depth_chroma, 8);
}

/// Dimensions are not in the codec string. Without them the init waits, then takes
/// width and height from the SPS.
#[tokio::test(start_paused = true)]
async fn annexb_without_dimensions_waits_for_the_sps() {
	use hang::catalog::{Container, H264, VideoConfig};

	let mut live = Live::new(".avc3", |catalog, name| {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.container = Container::Legacy;
		config.framerate = Some(30.0);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before dimensions: {pending:?}");

	let sps = crate::codec::h264::fixtures::SPS_IPB;
	let pps = crate::codec::h264::fixtures::PPS;
	live.track.write(annexb_frame(0, &[sps, pps, IDR])).unwrap();
	live.track.finish_in_place().unwrap();
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mp4_atom::Codec::Avc1(avc1) = video_codec(&init) else {
		panic!("expected an avc1 sample entry built from the SPS");
	};
	assert_eq!((avc1.visual.width, avc1.visual.height), (64, 64));
	assert_eq!(avc1.avcc.sequence_parameter_sets[0].as_slice(), sps);
}

/// HEVC Main is fixed 8-bit 4:2:0, so the init is hev1 before the first keyframe
/// and the hvcC lists no parameter sets.
#[tokio::test(start_paused = true)]
async fn hevc_main_inits_from_the_catalog() {
	use hang::catalog::{Container, H265, VideoConfig};

	let live = Live::new(".hevc", |catalog, name| {
		let mut config = VideoConfig::new(H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		config.container = Container::Legacy;
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init before any frame");
	let mp4_atom::Codec::Hev1(hev1) = video_codec(&init) else {
		panic!("expected an hev1 sample entry");
	};
	assert_eq!(hev1.hvcc.general_profile_idc, 1);
	assert_eq!(hev1.hvcc.chroma_format_idc, 1);
	assert_eq!(hev1.hvcc.bit_depth_luma_minus8, 0);
	assert_eq!(hev1.hvcc.bit_depth_chroma_minus8, 0);
	assert!(hev1.hvcc.arrays.is_empty());
	assert_eq!((hev1.visual.width, hev1.visual.height), (320, 240));
}

/// Set whether the catalog enables rendition `name`, video or audio.
fn set_enabled(live: &mut Live, name: &str, enabled: bool) {
	let mut catalog = live.catalog.modify(None).unwrap();
	if let Some(config) = catalog.video.renditions.get_mut(name) {
		config.enabled = enabled;
	} else {
		catalog.audio.renditions.get_mut(name).expect("rendition").enabled = enabled;
	}
}

/// The traks an init segment declares, by handler.
fn handlers(init: &Bytes) -> Vec<String> {
	let mut cursor = Cursor::new(init.as_ref());
	let mut handlers = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).expect("decode init") {
		if let mp4_atom::Any::Moov(moov) = atom {
			handlers.extend(moov.trak.iter().map(|trak| trak.mdia.hdlr.handler.to_string()));
		}
	}
	handlers
}

/// A disabled rendition is left out of the init, as if the catalog did not list it.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_is_left_out_of_the_init() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	set_enabled(&mut live, &name, false);
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 5);

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	assert_eq!(handlers(&init), vec!["vide"]);
}

/// A rendition disabled after the init keeps its declared track, idle, and the export
/// carries on with the rest. Re-enabled, it resumes under the same track, even when the
/// catalog flips back before the publisher's next group.
#[tokio::test(start_paused = true)]
async fn a_rendition_disabled_after_the_init_idles_and_resumes() {
	let (mut live, mut audio) = live_av();
	let name = live.track.name().to_string();
	for i in 0..3u64 {
		live.track.write(video_frame(i * 33_000, i == 0)).unwrap();
	}
	write_audio(&mut audio, 0, 5);

	let mut exporter = crate::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let (video_id, audio_id) = track_ids(&init);
	let mut fragments = drain_now(&mut exporter).await;

	// The top rung is disabled: no more video, while audio keeps flowing.
	set_enabled(&mut live, &name, false);
	fragments.extend(drain_now(&mut exporter).await);
	write_audio(&mut audio, 100_000, 10);
	fragments.extend(drain_now(&mut exporter).await);

	// Re-enabled before its next group, then the encoder resumes.
	set_enabled(&mut live, &name, true);
	fragments.extend(drain_now(&mut exporter).await);
	live.track.write(video_frame(1_000_000, true)).unwrap();
	fragments.extend(drain_now(&mut exporter).await);
	live.track.write(video_frame(1_033_000, false)).unwrap();
	live.track.write(video_frame(1_066_000, true)).unwrap();
	write_audio(&mut audio, 300_000, 5);
	fragments.extend(drain_now(&mut exporter).await);

	assert_each_track_ascends(&init, &fragments);
	assert_ascending_sequence_numbers(&fragments);
	let starts = fragment_starts(&init, &fragments);
	assert!(
		starts.iter().all(|(id, _)| [video_id, audio_id].contains(id)),
		"every fragment belongs to a declared track: {starts:?}"
	);
	assert!(
		starts.contains(&(audio_id, 0.2)),
		"audio flows while the video is disabled: {starts:?}"
	);
	assert!(
		starts.contains(&(video_id, 1.0)),
		"the re-enabled video resumes: {starts:?}"
	);
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, writes
/// that track's media from then on under the track id the moov declared, and none of the
/// track it left. The track it left goes out whole first, and neither the timeline nor the
/// sequence numbers step back.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_continues_on_its_new_track() {
	use crate::container::test_util::{Moving, marked_frame, marks};

	for (track, broadcast) in [("b", None), ("a", Some("other"))] {
		let mut moving = Moving::new();
		for i in 0..45 {
			moving.a.write(marked_frame(i, 0xa1)).unwrap();
		}
		let mut exporter = crate::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
		let init = chunk_now(&mut exporter).await.init().expect("init");
		let mut fragments = drain_now(&mut exporter).await;

		moving.point(track, broadcast, SPS);
		fragments.extend(drain_now(&mut exporter).await);
		let next = match broadcast {
			None => &mut moving.b,
			Some(_) => &mut moving.other,
		};
		// Live, so the new track is read from the group it is writing when the move lands.
		for i in 45..120 {
			moving.a.write(marked_frame(i, 0xa2)).unwrap();
			if i >= 60 {
				next.write(marked_frame(i, 0xb1)).unwrap();
			}
			fragments.extend(drain_now(&mut exporter).await);
		}

		let written: Vec<u8> = fragments.iter().flat_map(|fragment| marks(&fragment.data)).collect();
		let expected: Vec<u8> = [vec![0xa1; 45], vec![0xb1; 30]].concat();
		assert_eq!(written, expected, "moved to {track} in {broadcast:?}");
		assert_each_track_ascends(&init, &fragments);
		assert_ascending_sequence_numbers(&fragments);
		let ids: std::collections::HashSet<u32> =
			fragment_starts(&init, &fragments).iter().map(|(id, _)| *id).collect();
		assert_eq!(ids.len(), 1, "every fragment is written under the declared track");
	}
}

/// The moov declared the rendition with its first track's parameter sets, which a move to a
/// track described by another SPS cannot change mid-file.
#[tokio::test(start_paused = true)]
async fn a_rendition_moved_to_another_sample_entry_fails() {
	use crate::container::test_util::{Moving, marked_frame};

	let mut moving = Moving::new();
	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
	}
	let mut exporter = crate::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await)
		.with_delay(crate::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	moving.point("b", None, Moving::MAIN_SPS);
	for i in 30..60 {
		moving.b.write(marked_frame(i, 0xb1)).unwrap();
	}
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, crate::Error::Cmaf(crate::container::fmp4::Error::TrackChanged(name)) if name == Moving::RENDITION),
		"{err:?}"
	);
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
		.with_delay(
			crate::container::Delay::default()
				.with_min(std::time::Duration::from_secs(1))
				.with_max(std::time::Duration::from_secs(1)),
		)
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

/// HLS fetches each segment independently. The first two pictures fit before
/// the earliest slot without consulting an earlier request. GROUP_END times
/// only the last presentation slot, even if the decode run ends earlier.
#[test]
fn fetched_declared_segment_keeps_the_stall_and_ends_on_its_boundary() {
	let mut config = hang::catalog::VideoConfig::new("avc1.64001f".parse::<hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(30.0);
	config.container = hang::catalog::Container::Legacy;
	let muxer = super::Muxer::video(&config).unwrap();
	let frames: Vec<_> = [0, 160, 80, 40, 120, 440, 360, 320, 400]
		.into_iter()
		.map(|ms| video_frame(ms * 1000, ms == 0))
		.collect();
	let end = moq_net::Timestamp::from_millis(480).unwrap();
	let fragment = muxer.fragment(0, &frames, Some(end)).unwrap();
	let traf = super::first_traf(&fragment);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time;
	let mut decode = Vec::new();
	for sample in traf.trun[0].samples.iter() {
		decode.push(dts);
		dts += u64::from(sample.duration.unwrap());
	}
	assert_eq!(decode, [0, 1, 2, 1202, 2402, 3602, 4802, 9602, 10802]);
	assert!(dts <= 14400);
	assert_eq!(super::sample_durations(&fragment).last(), Some(&Some(1200)));
}

#[test]
fn fetched_declared_groups_resume_at_cadence() {
	for depth in [0, 2] {
		let mut config = hang::catalog::VideoConfig::new("avc1.64001f".parse::<hang::catalog::VideoCodec>().unwrap());
		config.reorder = Some(depth);
		config.framerate = Some(25.0);
		config.container = hang::catalog::Container::Legacy;
		let muxer = super::Muxer::video(&config).unwrap();
		let frames = [0, 40, 600, 640].map(|ms| video_frame(ms * 1000, ms == 0 || ms == 600));
		for len in [4, 3] {
			let end = moq_net::Timestamp::from_millis(if len == 4 { 680 } else { 640 }).unwrap();
			let bytes = muxer.fragment(0, &frames[..len], Some(end)).unwrap();
			assert_eq!(
				&super::sample_durations(&bytes)[2..],
				vec![Some(1000); len - 2],
				"depth {depth}"
			);
		}
	}
}

#[test]
fn fetched_declared_pyramid_fits_presentation_boundary() {
	let mut config = hang::catalog::VideoConfig::new("avc1.64001f".parse::<hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(25.0);
	config.container = hang::catalog::Container::Legacy;
	let muxer = super::Muxer::video(&config).unwrap();
	let frames = [0, 160, 80, 40, 120].map(|ms| video_frame(ms * 1000, ms == 0));
	let end = moq_net::Timestamp::from_millis(200).unwrap();
	let bytes = muxer.fragment(0, &frames, Some(end)).unwrap();
	let traf = super::first_traf(&bytes);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time as i64;
	for sample in &traf.trun[0].samples {
		dts += i64::from(sample.duration.unwrap());
		assert!(dts + sample.cts.unwrap_or(0) <= 200 * 25);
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

#[test]
fn declared_segment_does_not_extend_samples_across_a_pause() {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = super::Muxer::video(&config).unwrap();
	let mut frames = [
		video_frame(0, true),
		video_frame(100_000, false),
		video_frame(1_000_000, true),
	];
	frames[0].duration = Some(moq_net::Timestamp::from_millis(20).unwrap());
	frames[2].duration = Some(moq_net::Timestamp::from_millis(10).unwrap());
	let bytes = muxer
		.fragment(0, &frames, Some(moq_net::Timestamp::from_millis(1020).unwrap()))
		.unwrap();
	assert_eq!(super::sample_durations(&bytes), [Some(500), Some(1000), Some(250)]);
	let bytes = muxer
		.fragment(0, &frames, Some(moq_net::Timestamp::from_millis(1005).unwrap()))
		.unwrap();
	assert_eq!(super::sample_durations(&bytes), [Some(500), Some(1000), Some(125)]);
}

#[tokio::test(start_paused = true)]
async fn declared_move_drains_lookahead_and_keeps_decode_time() {
	use crate::container::test_util::{Moving, marked_frame, marks};
	let mut moving = Moving::new();
	let point = |moving: &mut Moving, name| {
		let mut config = Moving::config(name, None, SPS);
		config.reorder = Some(2);
		moving
			.catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(Moving::RENDITION.to_string(), config);
	};
	point(&mut moving, "a");
	for i in [0, 4] {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
	}
	let mut export = super::Export::new(moving.source().await, moving.catalog_stream().await)
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut export).await.init().unwrap();
	assert!(drain_now(&mut export).await.is_empty());
	point(&mut moving, "b");
	let mut fragments = drain_now(&mut export).await;
	for i in [30, 60, 45] {
		let mut frame = marked_frame(i, 0xb1);
		frame.keyframe = i == 30;
		moving.b.write(frame).unwrap();
	}
	moving.b.finish_in_place().unwrap();
	fragments.extend(drain_now(&mut export).await);
	assert_eq!(
		fragments.iter().flat_map(|f| marks(&f.data)).collect::<Vec<_>>(),
		[0xa1, 0xa1, 0xb1, 0xb1, 0xb1]
	);
	assert!(
		fragments
			.windows(2)
			.all(|pair| super::timeline(&pair[0].data).0 < super::timeline(&pair[1].data).0)
	);
}

#[test]
fn declared_open_gop_starts_at_the_segment_keyframe() {
	let mut config = hang::catalog::VideoConfig::new("avc1.64001f".parse::<hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(25.0);
	config.container = hang::catalog::Container::Legacy;
	let muxer = super::Muxer::video(&config).unwrap();
	let boundary = moq_net::Timestamp::from_millis(2080).unwrap();
	let prior = muxer
		.fragment(0, &[video_frame(1_960_000, true)], Some(boundary))
		.unwrap();
	let frames = [2080, 2000, 2040, 2120].map(|ms| video_frame(ms * 1000, ms == 2080));
	let bytes = muxer
		.fragment(1, &frames, Some(moq_net::Timestamp::from_millis(2160).unwrap()))
		.unwrap();
	let traf = super::first_traf(&bytes);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time;
	assert_eq!(dts, 2080 * 25);
	assert_eq!(dts, 1960 * 25 + u64::from(super::sample_durations(&prior)[0].unwrap()));
	for (sample, pts) in traf.trun[0].samples.iter().zip([2080, 2000, 2040, 2120]) {
		assert_eq!(dts as i64 + sample.cts.unwrap_or(0), pts * 25);
		dts += u64::from(sample.duration.unwrap());
	}
	assert_eq!(dts, 2160 * 25);
}

#[test]
fn declared_segment_keeps_a_tick_when_boundaries_round_together() {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = super::Muxer::video(&config).unwrap();
	let end = moq_net::Timestamp::from_micros(40_001).unwrap();
	for count in 1..=2 {
		let frames = [video_frame(40_000, true), video_frame(40_000, false)];
		let bytes = muxer.fragment(0, &frames[..count], Some(end)).unwrap();
		assert_eq!(super::sample_durations(&bytes), vec![Some(1); count]);
	}
}

#[test]
fn declared_segment_caps_accumulated_durations() {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = super::Muxer::video(&config).unwrap();
	let mut frames = [video_frame(0, true), video_frame(40_000, false)];
	frames[0].duration = Some(moq_net::Timestamp::from_millis(60).unwrap());
	let bytes = muxer
		.fragment(0, &frames, Some(moq_net::Timestamp::from_millis(100).unwrap()))
		.unwrap();
	assert_eq!(super::sample_durations(&bytes), [Some(1500), Some(1000)]);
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
			.with_delay(
				crate::container::Delay::default()
					.with_max(std::time::Duration::from_secs(2))
					.with_min(std::time::Duration::from_secs(2)),
			)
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
	assert!(futures::poll!(&mut read).is_pending());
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
