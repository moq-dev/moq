//! Tests for the fMP4 exporter.

use crate::support::fmp4_export::*;
use crate::support::media::{IDR, Live, PPS, SPS, Woken, raw_frame, video_frame};
use bytes::{Bytes, BytesMut};
use mp4_atom::{DecodeMaybe, Encode};
use std::future::Future;
use std::io::Cursor;
use std::sync::Arc;

/// If codec data cannot reveal geometry yet, the exporter waits for a later
/// catalog snapshot instead of freezing zero dimensions into the init segment.
#[tokio::test(start_paused = true)]
async fn dimensionless_video_waits_for_catalog_geometry() {
	use ::hang::catalog::{Container, VideoCodec, VideoConfig};

	let mut live = Live::new(".vp8", |catalog, name| {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let name = live.track.name().to_string();
	// A VP8 interframe carries no geometry. Mark it as the group boundary only
	// so the synthetic producer accepts it before the catalog update arrives.
	live.track.write(raw_frame(0, &[0x31, 0x00, 0x00], true)).unwrap();

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
	use ::hang::catalog::{Container, H264, VideoConfig};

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

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let error = exporter.next().await.expect_err("malformed fixed description");
	assert!(matches!(
		error,
		moq_mux::Error::H264(moq_mux::codec::h264::Error::AvccTooShort)
	));
}

/// CMAF source (catalog `Container::Cmaf`) → fMP4 export should keep using
/// the passthrough init path: existing init bytes are merged into the moov.
///
/// Regression check that adding the Avc3 path didn't break the existing one.
#[tokio::test(start_paused = true)]
async fn cmaf_source_to_cmaf_export_passthrough() {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");

	let broadcast = moq_net::broadcast::Info::new();
	let mut producer = broadcast.produce();
	let consumer = producer.consume();

	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(producer, catalog.reserve());
	let buf = BytesMut::from(data.as_slice());
	let _ = importer.decode(&buf);

	let catalog_stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let mut exporter =
		moq_mux::container::fmp4::Export::new(crate::support::announced(&consumer).await, catalog_stream);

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
	use moq_mux::catalog::Stream;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();

	let catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut importer = moq_mux::container::fmp4::Import::new(producer, catalog.reserve());
	importer.decode(crate::support::fmp4_import::BBB_COMPLETE).unwrap();

	// Audio only: unselected video is dropped, so this is a single-track export.
	let catalog_stream = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog consumer");
	let selected =
		catalog_stream.select(moq_mux::select::Broadcast::default().audio(moq_mux::select::Audio::default()));
	let mut exporter = moq_mux::container::fmp4::Export::new(crate::support::announced(&consumer).await, selected)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));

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

/// `Chunk::data` reaches the bytes of either variant, so a consumer that only wants
/// to write the stream out doesn't have to match. `next` is that consumer.
#[tokio::test(start_paused = true)]
async fn chunk_data_reaches_both_variants() {
	use moq_mux::container::fmp4::Chunk;

	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();

	live.track
		.cut(Some(moq_net::Timestamp::from_micros(33_000).unwrap()))
		.unwrap();

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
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
		let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_fragment_duration(std::time::Duration::ZERO);
		chunk_now(&mut exporter).await.init().expect("init");
		let first = chunk_now(&mut exporter).await.fragment().expect("first sample");
		assert_eq!(first.duration, expected, "reorder {reorder:?}");
	}
}

/// An audio group the publisher filled with several packets comes out as one fragment,
/// not one per packet: the boundary in the file is the one on the wire.
#[tokio::test(start_paused = true)]
async fn audio_fragment_is_the_publisher_group() {
	use ::hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// Three 20 ms packets in one group, then a packet opening the next.
	for i in 0..4u64 {
		live.track
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i % 3 == 0))
			.unwrap();
	}

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY))
		.with_fragment_duration(std::time::Duration::ZERO);
	chunk_now(&mut exporter).await.init().expect("init");
	let fragment = chunk_now(&mut exporter).await.fragment().expect("a media fragment");
	assert_eq!(traf_samples(&fragment.data), vec![(1, 1)]);
}

/// A closed group is complete even when the live publisher pauses before its successor.
#[tokio::test(start_paused = true)]
async fn closed_audio_group_flushes_without_a_successor() {
	use ::hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	live.track.write(raw_frame(0, &[0x08, 0xaa], true)).unwrap();
	live.track.write(raw_frame(20_000, &[0x08, 0xbb], false)).unwrap();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
	use ::hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// Two seconds of 20 ms packets in one group.
	for i in 0..100u64 {
		live.track
			.write(raw_frame(i * 20_000, &[0x08, 0xaa, 0xbb, 0xcc], i == 0))
			.unwrap();
	}

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");
	assert!(
		drain_now(&mut exporter).await.is_empty(),
		"an open group is not a fragment yet"
	);

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY))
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
	use ::hang::catalog::{AudioCodec, AudioConfig};

	let mut live = Live::audio(AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	// TOC 0x08: config 1 (SILK 20 ms), code 0 (one frame) = 960 samples at 48 kHz.
	live.track.write(raw_frame(0, &[0x08, 0xaa, 0xbb, 0xcc], true)).unwrap();
	// The next group closes the first packet's fragment.
	live.track
		.write(raw_frame(20_000, &[0x08, 0xaa, 0xbb, 0xcc], true))
		.unwrap();

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
					moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
						.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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

#[tokio::test(start_paused = true)]
async fn synthesized_init_has_empty_chunk_offsets() {
	use mp4_atom::Decode;

	let (mut live, mut audio) = live_av();
	let _text = live.add_track(".text", |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
		config.container = hang::catalog::Container::Legacy;
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	});
	live.track.write(video_frame(0, true)).unwrap();
	audio.write(raw_frame(0, &[0x08, 0xaa], true)).unwrap();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	let mut data = init.as_ref();
	mp4_atom::Ftyp::decode(&mut data).unwrap();
	let moov = mp4_atom::Moov::decode(&mut data).unwrap();
	assert_eq!(moov.trak.len(), 3);
	for trak in moov.trak {
		let stbl = trak.mdia.minf.stbl;
		assert!(stbl.stco.expect("missing stco").entries.is_empty());
		assert!(stbl.co64.is_none());
	}
}

#[tokio::test(start_paused = true)]
async fn video_cut_preserves_the_exact_duration_without_a_successor() {
	let mut live = Live::avc3();
	live.track.write(video_frame(0, true)).unwrap();
	live.track.write(video_frame(10_000, false)).unwrap();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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

/// Write `count` 20 ms Opus packets from `start_us`, in 100 ms groups.
fn write_audio(audio: &mut moq_mux::container::Producer<moq_mux::catalog::hang::Wire>, start_us: u64, count: u64) {
	for i in 0..count {
		audio.write(raw_frame(start_us + i * 20_000, OPUS, i % 5 == 0)).unwrap();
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(std::time::Duration::from_millis(500)));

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

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
fn add_opus(live: &mut Live) -> (moq_mux::container::Producer<moq_mux::catalog::hang::Wire>, String) {
	use ::hang::catalog::{AudioCodec, AudioConfig, Container};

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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	let (_audio, name) = add_opus(&mut live);
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackAdded(added)) if *added == name),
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
		let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
	let mut config = ::hang::catalog::AudioConfig::new(::hang::catalog::AudioCodec::Opus, 48_000, 2);
	config.container = ::hang::catalog::Container::Legacy;
	let mut live = Live::audio(config);
	write_audio(&mut live.track, 0, 6);
	// One fragment per frame, so nothing of the failed track is left to write when it fails.
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY))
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	let (_spare, name) = add_opus(&mut live);
	drain_now(&mut exporter).await;
	let _finished = audio.finish().unwrap();
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackAdded(added)) if *added == name),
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drop(live.track);
	let err = error_now(&mut exporter).await;
	assert!(matches!(err, moq_mux::Error::Moq(moq_net::Error::Dropped)), "{err:?}");
}

/// Catalog hints that don't reach the sample entry may churn; a change that does fails
/// the export instead of writing samples the moov misdescribes.
#[tokio::test(start_paused = true)]
async fn a_changed_sample_entry_fails() {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// An OpusHead for `channels` channels with `pre_skip`, as a catalog description. Its
/// input rate is 44.1 kHz: metadata the 48 kHz guess has no way to know.
fn opus_head(channels: u32, pre_skip: u16) -> Bytes {
	moq_mux::codec::opus::Config::new(44_100, channels)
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init");
	assert_eq!(init_pre_skip(&init), 0, "the init carries the guess");
	drain_now(&mut exporter).await;

	describe_audio(&mut live, &name, opus_head(2, 312));
	write_audio(&mut audio, 120_000, 5);
	assert!(!drain_now(&mut exporter).await.is_empty(), "the audio keeps flowing");

	describe_audio(&mut live, &name, opus_head(2, 120));
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
	let mut head = moq_mux::codec::opus::Config::new(44_100, 2).with_pre_skip(312);
	head.output_gain = output_gain;
	head.encode().unwrap()
}

/// Declare stereo Opus without a head, write the init, then fail on `head` for `channels`.
async fn an_opus_head_fails(channels: u32, head: Bytes) {
	let (mut live, mut audio) = live_av();
	let name = audio.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	write_audio(&mut audio, 0, 6);
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");
	drain_now(&mut exporter).await;

	let mut catalog = live.catalog.modify(None).unwrap();
	let config = catalog.audio.renditions.get_mut(&name).unwrap();
	config.channel_count = channels;
	config.description = Some(head);
	drop(catalog);
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// An out-of-band H.264 rendition whose catalog swaps its avcC would write samples the
/// moov misdescribes, so the export fails.
#[tokio::test(start_paused = true)]
async fn a_changed_catalog_description_fails() {
	use ::hang::catalog::{Container, H264, VideoConfig};

	let avcc = |pps: &'static [u8]| {
		crate::support::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(pps)]).unwrap()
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// An avc3 init lists no parameter sets, so a keyframe that has none to carry would be
/// undecodable. The export fails instead of writing it.
#[tokio::test(start_paused = true)]
async fn an_in_band_keyframe_without_parameter_sets_fails() {
	let mut live = Live::avc3();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	live.track.write(annexb_frame(0, &[IDR])).unwrap();
	drop(live.track.finish().unwrap());
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(
			&err,
			moq_mux::Error::Annexb(moq_mux::codec::annexb::Error::MissingParameterSet("SPS"))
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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

/// A lone track that only sends a parameter set its transform absorbs still starts the
/// wait, though no frame comes out; until it reads anything, the export waits unbounded.
#[tokio::test(start_paused = true)]
async fn an_absorbed_parameter_set_starts_the_wait() {
	async fn pending(exporter: &mut moq_mux::container::fmp4::Export<moq_mux::catalog::Consumer>) -> bool {
		kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk())
			.await
			.is_err()
	}

	let mut live = Live::avc3();
	let video = live.track.name().to_string();
	wait_for_sps(&mut live);
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));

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
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackUndescribed(names)) if *names == [video]),
		"{err:?}"
	);
}

/// An HEVC Main 10 source: the catalog's codec string carries no chroma format or bit
/// depth, so the track waits for its SPS and declares the depth the SPS states. Its
/// parameter sets move into that record, so the sample entry is hvc1.
#[tokio::test(start_paused = true)]
async fn hevc_main10_is_described_from_its_sps() {
	use ::hang::catalog::{Container, H265, VideoConfig};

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
			tier: ::hang::catalog::Tier::Main,
			level_idc: 0x1e,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before the SPS: {pending:?}");

	let mut keyframe = BytesMut::new();
	for nal in [VPS, SPS, PPS, IDR] {
		keyframe.extend_from_slice(&[0, 0, 0, 1]);
		keyframe.extend_from_slice(nal);
	}
	live.track
		.write({
			let mut value =
				moq_mux::container::Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), keyframe.freeze());
			value.keyframe = true;
			value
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
	let mp4_atom::Codec::Hvc1(hvc1) = &trak.mdia.minf.stbl.stsd.codecs[0] else {
		panic!("expected an hvc1 sample entry");
	};
	assert_eq!((hvc1.visual.width, hvc1.visual.height), (64, 64));
	assert_eq!(hvc1.hvcc.general_profile_idc, 2, "Main 10");
	assert_eq!(hvc1.hvcc.chroma_format_idc, 1, "4:2:0");
	assert_eq!(hvc1.hvcc.bit_depth_luma_minus8, 2, "10-bit luma");
	assert_eq!(hvc1.hvcc.bit_depth_chroma_minus8, 2, "10-bit chroma");
	let sets: Vec<_> = (hvc1.hvcc.arrays.iter()).flat_map(|array| &array.nalus).collect();
	assert_eq!(sets, [VPS, SPS, PPS], "the sets move out of the samples");
}

/// The catalog codec string and dimensions are enough, so the init is written
/// before any media frame arrives.
#[tokio::test(start_paused = true)]
async fn annexb_init_is_written_before_the_first_keyframe() {
	let live = Live::avc3();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let init = chunk_now(&mut exporter).await.init().expect("init before any frame");
	let mp4_atom::Codec::Avc3(avc3) = video_codec(&init) else {
		panic!("expected an avc3 sample entry");
	};
	assert!(avc3.avcc.sequence_parameter_sets.is_empty());
	assert_eq!((avc3.visual.width, avc3.visual.height), (320, 240));
	assert!(drain_now(&mut exporter).await.is_empty(), "no media has been published");
}

/// Changing the catalog profile changes the sample entry the moov declared.
#[tokio::test(start_paused = true)]
async fn a_changed_catalog_profile_fails() {
	let mut live = Live::avc3();
	let name = live.track.name().to_string();
	live.track.write(video_frame(0, true)).unwrap();
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	chunk_now(&mut exporter).await.init().expect("init");

	{
		use ::hang::catalog::VideoCodec;
		let mut catalog = live.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.get_mut(&name).unwrap();
		let VideoCodec::H264(h264) = &mut config.codec else {
			panic!("expected H.264");
		};
		h264.profile = 0x4d;
	}
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(changed)) if *changed == name),
		"{err:?}"
	);
}

/// High 10 cannot be described from the codec string, so the init waits for the
/// SPS and then declares avc1 with that SPS inside the avcC.
#[tokio::test(start_paused = true)]
async fn high10_waits_for_its_sps() {
	let mut live = Live::avc3();
	wait_for_sps(&mut live);
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before the SPS: {pending:?}");

	live.track.write(video_frame(0, true)).unwrap();
	drop(live.track.finish().unwrap());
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
		use ::hang::catalog::VideoCodec;
		let mut catalog = live.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.values_mut().next().unwrap();
		let VideoCodec::H264(h264) = &mut config.codec else {
			panic!("expected H.264");
		};
		h264.profile = 100;
		h264.constraints = 0;
		h264.level = 0x1f;
	}
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
	use ::hang::catalog::{Container, H264, VideoConfig};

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
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
	let pending = kio::clock::timeout(std::time::Duration::from_millis(1), exporter.next_chunk()).await;
	assert!(pending.is_err(), "an init before dimensions: {pending:?}");

	let sps = crate::support::h264::SPS_IPB;
	let pps = crate::support::h264::PPS;
	live.track.write(annexb_frame(0, &[sps, pps, IDR])).unwrap();
	drop(live.track.finish().unwrap());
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
	use ::hang::catalog::{Container, H265, VideoConfig};

	let live = Live::new(".hevc", |catalog, name| {
		let mut config = VideoConfig::new(H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: ::hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		config.container = Container::Legacy;
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	});
	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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

	let mut exporter = moq_mux::container::fmp4::Export::new(live.source().await, live.catalog_stream().await);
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
	use crate::support::media::{Moving, marked_frame, marks};

	for (track, broadcast) in [("b", None), ("a", Some("other"))] {
		let mut moving = Moving::new();
		for i in 0..45 {
			moving.a.write(marked_frame(i, 0xa1)).unwrap();
		}
		let mut exporter = moq_mux::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await)
			.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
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
	use crate::support::media::{Moving, marked_frame};

	let mut moving = Moving::new();
	for i in 0..30 {
		moving.a.write(marked_frame(i, 0xa1)).unwrap();
	}
	let mut exporter = moq_mux::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await)
		.with_delay(moq_mux::container::Delay::default().with_max(RECORDING_MAX_DELAY));
	chunk_now(&mut exporter).await.init().expect("init");

	moving.point("b", None, Moving::MAIN_SPS);
	for i in 30..60 {
		moving.b.write(marked_frame(i, 0xb1)).unwrap();
	}
	let err = error_now(&mut exporter).await;
	assert!(
		matches!(&err, moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::TrackChanged(name)) if name == Moving::RENDITION),
		"{err:?}"
	);
}

/// HLS fetches each segment independently. The first two pictures fit before
/// the earliest slot without consulting an earlier request. GROUP_END times
/// only the last presentation slot, even if the decode run ends earlier.
#[test]
fn fetched_declared_segment_keeps_the_stall_and_ends_on_its_boundary() {
	let mut config = ::hang::catalog::VideoConfig::new("avc1.64001f".parse::<::hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(30.0);
	config.container = ::hang::catalog::Container::Legacy;
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let frames: Vec<_> = [0, 160, 80, 40, 120, 440, 360, 320, 400]
		.into_iter()
		.map(|ms| video_frame(ms * 1000, ms == 0))
		.collect();
	let end = moq_net::Timestamp::from_millis(480).unwrap();
	let fragment = muxer.fragment(0, &frames, Some(end)).unwrap();
	let traf = crate::support::first_traf(&fragment);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time;
	let mut decode = Vec::new();
	for sample in traf.trun[0].samples.iter() {
		decode.push(dts);
		dts += u64::from(sample.duration.unwrap());
	}
	assert_eq!(decode, [0, 1, 2, 1202, 2402, 3602, 4802, 9602, 10802]);
	assert!(dts <= 14400);
	assert_eq!(crate::support::sample_durations(&fragment).last(), Some(&Some(1200)));
}

#[test]
fn fetched_declared_groups_resume_at_cadence() {
	for depth in [0, 2] {
		let mut config =
			::hang::catalog::VideoConfig::new("avc1.64001f".parse::<::hang::catalog::VideoCodec>().unwrap());
		config.reorder = Some(depth);
		config.framerate = Some(25.0);
		config.container = ::hang::catalog::Container::Legacy;
		let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
		let frames = [0, 40, 600, 640].map(|ms| video_frame(ms * 1000, ms == 0 || ms == 600));
		for len in [4, 3] {
			let end = moq_net::Timestamp::from_millis(if len == 4 { 680 } else { 640 }).unwrap();
			let bytes = muxer.fragment(0, &frames[..len], Some(end)).unwrap();
			assert_eq!(
				&crate::support::sample_durations(&bytes)[2..],
				vec![Some(1000); len - 2],
				"depth {depth}"
			);
		}
	}
}

#[test]
fn fetched_declared_pyramid_fits_presentation_boundary() {
	let mut config = ::hang::catalog::VideoConfig::new("avc1.64001f".parse::<::hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(25.0);
	config.container = ::hang::catalog::Container::Legacy;
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let frames = [0, 160, 80, 40, 120].map(|ms| video_frame(ms * 1000, ms == 0));
	let end = moq_net::Timestamp::from_millis(200).unwrap();
	let bytes = muxer.fragment(0, &frames, Some(end)).unwrap();
	let traf = crate::support::first_traf(&bytes);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time as i64;
	for sample in &traf.trun[0].samples {
		dts += i64::from(sample.duration.unwrap());
		assert!(dts + sample.cts.unwrap_or(0) <= 200 * 25);
	}
}

#[test]
fn declared_segment_does_not_extend_samples_across_a_pause() {
	let mut config = ::hang::catalog::VideoConfig::new(::hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = ::hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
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
	assert_eq!(
		crate::support::sample_durations(&bytes),
		[Some(500), Some(1000), Some(250)]
	);
	let bytes = muxer
		.fragment(0, &frames, Some(moq_net::Timestamp::from_millis(1005).unwrap()))
		.unwrap();
	assert_eq!(
		crate::support::sample_durations(&bytes),
		[Some(500), Some(1000), Some(125)]
	);
}

#[tokio::test(start_paused = true)]
async fn declared_move_drains_lookahead_and_keeps_decode_time() {
	use crate::support::media::{Moving, marked_frame, marks};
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
	let mut export = moq_mux::container::fmp4::Export::new(moving.source().await, moving.catalog_stream().await)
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
	drop(moving.b.finish().unwrap());
	fragments.extend(drain_now(&mut export).await);
	assert_eq!(
		fragments.iter().flat_map(|f| marks(&f.data)).collect::<Vec<_>>(),
		[0xa1, 0xa1, 0xb1, 0xb1, 0xb1]
	);
	assert!(
		fragments
			.windows(2)
			.all(|pair| crate::support::timeline(&pair[0].data).0 < crate::support::timeline(&pair[1].data).0)
	);
}

#[test]
fn declared_open_gop_starts_at_the_segment_keyframe() {
	let mut config = ::hang::catalog::VideoConfig::new("avc1.64001f".parse::<::hang::catalog::VideoCodec>().unwrap());
	config.reorder = Some(2);
	config.framerate = Some(25.0);
	config.container = ::hang::catalog::Container::Legacy;
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let boundary = moq_net::Timestamp::from_millis(2080).unwrap();
	let prior = muxer
		.fragment(0, &[video_frame(1_960_000, true)], Some(boundary))
		.unwrap();
	let frames = [2080, 2000, 2040, 2120].map(|ms| video_frame(ms * 1000, ms == 2080));
	let bytes = muxer
		.fragment(1, &frames, Some(moq_net::Timestamp::from_millis(2160).unwrap()))
		.unwrap();
	let traf = crate::support::first_traf(&bytes);
	let mut dts = traf.tfdt.unwrap().base_media_decode_time;
	assert_eq!(dts, 2080 * 25);
	assert_eq!(
		dts,
		1960 * 25 + u64::from(crate::support::sample_durations(&prior)[0].unwrap())
	);
	for (sample, pts) in traf.trun[0].samples.iter().zip([2080, 2000, 2040, 2120]) {
		assert_eq!(dts as i64 + sample.cts.unwrap_or(0), pts * 25);
		dts += u64::from(sample.duration.unwrap());
	}
	assert_eq!(dts, 2160 * 25);
}

#[test]
fn declared_segment_keeps_a_tick_when_boundaries_round_together() {
	let mut config = ::hang::catalog::VideoConfig::new(::hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = ::hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let end = moq_net::Timestamp::from_micros(40_001).unwrap();
	for count in 1..=2 {
		let frames = [video_frame(40_000, true), video_frame(40_000, false)];
		let bytes = muxer.fragment(0, &frames[..count], Some(end)).unwrap();
		assert_eq!(crate::support::sample_durations(&bytes), vec![Some(1); count]);
	}
}

#[test]
fn declared_segment_caps_accumulated_durations() {
	let mut config = ::hang::catalog::VideoConfig::new(::hang::catalog::VideoCodec::VP8);
	config.reorder = Some(0);
	config.container = ::hang::catalog::Container::Legacy;
	config.framerate = Some(25.0);
	let muxer = moq_mux::container::fmp4::Muxer::video(&config).unwrap();
	let mut frames = [video_frame(0, true), video_frame(40_000, false)];
	frames[0].duration = Some(moq_net::Timestamp::from_millis(60).unwrap());
	let bytes = muxer
		.fragment(0, &frames, Some(moq_net::Timestamp::from_millis(100).unwrap()))
		.unwrap();
	assert_eq!(crate::support::sample_durations(&bytes), [Some(1500), Some(1000)]);
}
