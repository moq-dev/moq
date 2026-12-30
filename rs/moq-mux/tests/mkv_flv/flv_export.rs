//! Tests for the FLV muxer.
//!
//! Round-trip: ingest a synthetic FLV via the importer, re-export via the
//! exporter, and assert the bytes parse back into the same catalog shape.
use crate::support::flv_export::*;
use crate::support::media::{LateVideo, Moving, marked_frame, raw_frame};
use bytes::Bytes;
use moq_mux::container::flv::{Export, Import};
use std::time::Duration;

/// Producer handles that keep a built broadcast open (and its finished tracks
/// subscribable) until dropped, which then lets the exporter reach end-of-stream.
type Keepalive = (
	moq_net::broadcast::Producer,
	moq_mux::catalog::Producer,
	Vec<moq_mux::container::Finished<moq_mux::catalog::hang::Wire>>,
);

/// Build a broadcast with two H.264 video renditions plus one AAC audio rendition,
/// each with a single keyframe, so multitrack export has several tracks to mux.
///
/// The first description's rendition is the smaller and sorts first by name, so
/// name order alone would pick the wrong one.
fn build_multitrack_broadcast() -> (moq_net::broadcast::Consumer, Vec<Vec<u8>>, Keepalive) {
	use ::hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	use moq_mux::container::Producer;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	// A finished track stays subscribable only while its producer is alive, so keep
	// each one until the exporter has drained.
	let mut tracks = Vec::new();

	let descriptions: Vec<Vec<u8>> = vec![avcc_level(0x1f), avcc_level(0x1e)];
	for (description, (width, height)) in descriptions.iter().zip([(640, 360), (1920, 1080)]) {
		let track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: description[3],
			in_band: false,
		});
		config.container = Container::Legacy;
		config.description = Some(Bytes::from(description.clone()));
		config.coded_width = Some(width);
		config.coded_height = Some(height);
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), config);

		let mut video = Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		);
		video
			.write({
				let mut value = moq_mux::container::Frame::new(
					Timestamp::from_millis(0).unwrap(),
					Bytes::from_static(&[0, 0, 0, 1, 0x65]),
				);
				value.keyframe = true;
				value
			})
			.unwrap();
		let video = video.finish().unwrap();
		tracks.push(video);
	}

	let audio_track = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();
	let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	audio_config.container = Container::Legacy;
	audio_config.description = Some(Bytes::from_static(&ASC));
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(audio_track.name().to_string(), audio_config);
	let mut audio = moq_mux::container::Producer::new(
		audio_track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	audio
		.write({
			let mut value =
				moq_mux::container::Frame::new(Timestamp::from_millis(0).unwrap(), Bytes::from_static(&[0xde, 0xad]));
			value.keyframe = true;
			value
		})
		.unwrap();
	let audio = audio.finish().unwrap();
	tracks.push(audio);
	catalog.finish().unwrap();

	// Keep the broadcast, catalog, and track producers alive so the exporter can
	// subscribe; the caller drops them mid-drain to signal end-of-stream.
	(consumer, descriptions, (producer, catalog, tracks))
}

/// Drive the exporter to completion, dropping the producer handles on the first
/// stall so it can reach end-of-stream (the already-published groups stay readable).
async fn drain_to_end<S: moq_mux::catalog::Stream>(mut exporter: Export<S>, keepalive: Keepalive) -> Vec<u8> {
	let mut exported = Vec::new();
	let mut keepalive = Some(keepalive);
	for _ in 0..64 {
		match kio::clock::timeout(Duration::from_millis(100), exporter.next()).await {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => break,
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => keepalive = None, // close the broadcast so the exporter can EOS
		}
	}
	drop(keepalive);
	exported
}

/// With multitrack enabled, every rendition is muxed as an enhanced-RTMP
/// multitrack track and survives an export -> import round trip.
#[tokio::test(start_paused = true)]
async fn export_multitrack_roundtrips_all_renditions() {
	let (consumer, descriptions, keepalive) = build_multitrack_broadcast();

	let exporter = open_export(crate::support::announced(&consumer).await)
		.await
		.with_multitrack(true);
	let exported = drain_to_end(exporter, keepalive).await;

	assert_eq!(&exported[0..3], b"FLV");

	// Every video tag is a keyframe or sequence start in multitrack framing: `VideoPacketType` 6,
	// not audio's 5. Literal, so a wrong constant can't agree with itself.
	let tags = parse_tags(&exported);
	for tag in &tags {
		match tag.tag_type {
			crate::support::flv::TAG_VIDEO => assert_eq!(tag.body[0], 0x96),
			crate::support::flv::TAG_AUDIO => assert_eq!(tag.body[0], 0x95),
			_ => {}
		}
	}

	// Both track ids show up.
	let mut video_track_ids: Vec<u8> = tags
		.iter()
		.filter(|t| {
			t.tag_type == crate::support::flv::TAG_VIDEO
				&& t.body[0] & crate::support::flv::VIDEO_EX_HEADER != 0
				&& t.body[0] & 0x0f == crate::support::flv::VIDEO_PACKET_MULTITRACK
				&& t.body[1] & 0x0f == crate::support::flv::VIDEO_PACKET_CODED_FRAMES
				&& &t.body[2..6] == b"avc1"
		})
		.map(|t| t.body[6])
		.collect();
	video_track_ids.sort_unstable();
	video_track_ids.dedup();
	assert_eq!(video_track_ids, vec![0, 1], "expected two multitrack video track ids");

	// Re-import and confirm both video renditions plus the audio rebuild.
	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = moq_mux::catalog::Producer::new(&mut bcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	assert_eq!(
		snap.video.renditions.len(),
		2,
		"both video renditions should round-trip"
	);
	assert_eq!(snap.audio.renditions.len(), 1);

	// Both distinct avcC descriptions survive.
	let mut got: Vec<Vec<u8>> = snap
		.video
		.renditions
		.values()
		.filter_map(|c| c.description.as_ref().map(|b| b.to_vec()))
		.collect();
	got.sort();
	let mut want = descriptions.clone();
	want.sort();
	assert_eq!(got, want, "each rendition should keep its own avcC");
}

/// Without multitrack, a multi-rendition broadcast exports only the best video
/// rendition (the single-track fallback for a legacy player), not the first by name.
#[tokio::test(start_paused = true)]
async fn export_without_multitrack_keeps_best_rendition() {
	let (consumer, descriptions, keepalive) = build_multitrack_broadcast();

	let exporter = open_export(crate::support::announced(&consumer).await).await;
	let exported = drain_to_end(exporter, keepalive).await;

	// No multitrack framing: the single video track is a legacy AVC tag.
	let tags = parse_tags(&exported);
	assert!(
		tags.iter().all(|t| !(t.tag_type == crate::support::flv::TAG_VIDEO
			&& t.body[0] & 0x0f == crate::support::flv::VIDEO_PACKET_MULTITRACK)),
		"single-track export must not use multitrack framing"
	);

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = moq_mux::catalog::Producer::new(&mut bcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	let renditions: Vec<_> = snap.video.renditions.values().collect();
	assert_eq!(renditions.len(), 1, "only one rendition without multitrack");
	assert_eq!(
		renditions[0].description.as_deref(),
		Some(descriptions[1].as_slice()),
		"the larger rendition wins"
	);
}

/// Single-track FLV serves the best audio rendition it can carry, not the first by name.
///
/// The weaker rendition sorts first. A higher sample rate at a lower bitrate loses to the
/// higher bitrate, and an uncarryable rendition does not hide the one FLV can mux.
#[tokio::test(start_paused = true)]
async fn export_without_multitrack_keeps_best_audio_rendition() {
	use ::hang::catalog::{AAC, AudioCodec, AudioConfig, Container};
	use moq_net::Timestamp;

	use moq_mux::container::Producer;

	// AAC-LC, 48000 Hz, stereo. Higher rate, lower bitrate.
	const WEAK_ASC: [u8; 2] = [0x11, 0x90];
	// AAC-LC, 44100 Hz, stereo. Lower rate, higher bitrate.
	const STRONG_ASC: [u8; 2] = [0x12, 0x10];

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut tracks = Vec::new();

	{
		let mut publish = |name: &str, config: AudioConfig| {
			let track = producer.create_track(name, timed()).unwrap();
			catalog
				.modify(None)
				.unwrap()
				.audio
				.renditions
				.insert(track.name().to_string(), config);
			let mut audio = Producer::new(
				track,
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
			);
			audio
				.write({
					let mut value = moq_mux::container::Frame::new(
						Timestamp::from_millis(0).unwrap(),
						Bytes::from_static(&[0xde, 0xad]),
					);
					value.keyframe = true;
					value
				})
				.unwrap();
			let audio = audio.finish().unwrap();
			tracks.push(audio);
		};

		// Name order is the uncarryable rendition, then the higher-rate lower-bitrate one.
		let mut flac = AudioConfig::new(AudioCodec::Flac, 48_000, 2);
		flac.container = Container::Legacy;
		flac.bitrate = Some(256_000);
		publish("a", flac);

		let mut weak = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		weak.container = Container::Legacy;
		weak.bitrate = Some(64_000);
		weak.description = Some(Bytes::from_static(&WEAK_ASC));
		publish("m", weak);

		let mut strong = AudioConfig::new(AAC { profile: 2 }, 44_100, 2);
		strong.container = Container::Legacy;
		strong.bitrate = Some(128_000);
		strong.description = Some(Bytes::from_static(&STRONG_ASC));
		publish("z", strong);
	}

	catalog.finish().unwrap();
	let exporter = open_export(crate::support::announced(&consumer).await).await;
	let exported = drain_to_end(exporter, (producer, catalog, tracks)).await;

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = moq_mux::catalog::Producer::new(&mut bcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	assert_eq!(
		snap.audio.renditions.len(),
		1,
		"only one audio rendition without multitrack"
	);
	let audio = snap.audio.renditions.values().next().unwrap();
	assert_eq!(
		audio.sample_rate, 44_100,
		"the higher bitrate wins over the higher sample rate"
	);
	assert_eq!(audio.description.as_deref(), Some(&STRONG_ASC[..]));
}

/// A selection narrows what the export may carry, and a single-track export
/// picks the best rendition among what remains.
#[tokio::test(start_paused = true)]
async fn export_picks_the_best_selected_rendition() {
	use moq_mux::catalog::Stream;

	let (consumer, descriptions, keepalive) = build_multitrack_broadcast();

	// Select only the smaller rendition, so the larger one is off the table.
	let snapshot = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap()
		.next()
		.await
		.unwrap()
		.unwrap()
		.value;
	let small = snapshot
		.video
		.renditions
		.iter()
		.find(|(_, config)| config.coded_height == Some(360))
		.map(|(name, _)| name.clone())
		.unwrap();

	let select = moq_mux::select::Broadcast::default()
		.video(moq_mux::select::Video::default().name(small))
		.audio(moq_mux::select::Audio::default());
	let source = crate::support::announced(&consumer).await;
	let catalog = source
		.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap()
		.select(select);
	let exporter = Export::new(source, catalog);
	let exported = drain_to_end(exporter, keepalive).await;

	let mut bcast2 = moq_net::broadcast::Info::new().produce();
	let cat2 = moq_mux::catalog::Producer::new(&mut bcast2, moq_mux::catalog::Config::default()).unwrap();
	let mut imp2 = Import::new(bcast2, cat2.reserve());
	imp2.decode(&bytes::BytesMut::from(exported.as_slice())).unwrap();
	let _finished = imp2.finish().unwrap();

	let snap = cat2.snapshot();
	let renditions: Vec<_> = snap.video.renditions.values().collect();
	assert_eq!(renditions.len(), 1);
	assert_eq!(renditions[0].description.as_deref(), Some(descriptions[0].as_slice()));
	assert_eq!(snap.audio.renditions.len(), 1, "audio is selected too");
}

/// A selected CMAF rendition fails the export, rather than leaving it waiting for media.
#[tokio::test(start_paused = true)]
async fn export_refuses_a_selected_cmaf_rendition() {
	use ::hang::catalog::{Container, H264, VideoConfig};
	use moq_mux::catalog::Stream;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	config.container = Container::Cmaf { init: Bytes::new() };
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("video".to_string(), config);

	let source = crate::support::announced(&consumer).await;
	let stream = source
		.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap()
		.select(moq_mux::select::Broadcast::default().video(moq_mux::select::Video::default()));
	let refused = Export::new(source, stream).next().await;
	assert!(
		matches!(
			refused,
			Err(moq_mux::Error::Flv(
				moq_mux::container::flv::Error::UnsupportedContainer { .. }
			))
		),
		"{refused:?}"
	);
}

/// A single-track export whose first snapshot lacks the best rendition switches to
/// it when it appears before the header goes out.
#[tokio::test(start_paused = true)]
async fn export_rebinds_to_a_better_rendition_before_the_header() {
	use ::hang::catalog::{Container, H264, VideoConfig};
	use moq_net::Timestamp;

	use moq_mux::container::Producer;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	// The small rendition is Annex-B (no description), so its header can't resolve
	// until a keyframe arrives, which keeps the stream header pending.
	let small = producer.create_track(producer.unique_name(".avc3"), timed()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: true,
	});
	config.container = Container::Legacy;
	config.coded_width = Some(640);
	config.coded_height = Some(360);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(small.name().to_string(), config);
	let _small = Producer::new(
		small,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	let mut exporter = open_export(crate::support::announced(&consumer).await).await;
	assert!(
		kio::clock::timeout(Duration::from_millis(100), exporter.next())
			.await
			.is_err(),
		"the header waits on the small rendition's config"
	);

	// The best rendition shows up before any header went out.
	let description = avcc_level(0x1e);
	let large = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1e,
		in_band: false,
	});
	config.container = Container::Legacy;
	config.description = Some(Bytes::from(description.clone()));
	config.coded_width = Some(1920);
	config.coded_height = Some(1080);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(large.name().to_string(), config);
	let mut large = Producer::new(
		large,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	large
		.write({
			let mut value = moq_mux::container::Frame::new(
				Timestamp::from_millis(0).unwrap(),
				Bytes::from_static(&[0, 0, 0, 1, 0x65]),
			);
			value.keyframe = true;
			value
		})
		.unwrap();

	let header = kio::clock::timeout(Duration::from_millis(100), exporter.next())
		.await
		.expect("the header follows the better rendition")
		.unwrap()
		.unwrap();
	assert!(
		header.windows(description.len()).any(|w| w == description.as_slice()),
		"the sequence header carries the better rendition's avcC"
	);

	let frame = kio::clock::timeout(Duration::from_millis(100), exporter.next())
		.await
		.expect("the better rendition's frame follows")
		.unwrap()
		.unwrap();
	assert_eq!(frame[0], crate::support::flv::TAG_VIDEO);
	assert!(frame.windows(5).any(|w| w == [0, 0, 0, 1, 0x65]));
}

/// Before the header, a rendition disabled in the catalog is unbound, so a keyframe it still
/// carries doesn't put it in the header, and the export waits for one that is enabled.
#[tokio::test(start_paused = true)]
async fn export_unbinds_a_rendition_disabled_before_the_header() {
	use ::hang::catalog::{Container, H264, VideoConfig};
	use moq_net::Timestamp;

	use moq_mux::container::Producer;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	// The small rendition is Annex-B (no description), so it holds the header until its
	// keyframe arrives.
	let small = producer.create_track(producer.unique_name(".avc3"), timed()).unwrap();
	let small_name = small.name().to_string();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: true,
	});
	config.container = Container::Legacy;
	config.coded_width = Some(640);
	config.coded_height = Some(360);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(small_name.clone(), config);
	let mut small = Producer::new(
		small,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	// The large rendition starts disabled.
	let description = avcc_level(0x1e);
	let large = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let large_name = large.name().to_string();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1e,
		in_band: false,
	});
	config.container = Container::Legacy;
	config.description = Some(Bytes::from(description.clone()));
	config.coded_width = Some(1920);
	config.coded_height = Some(1080);
	config.enabled = false;
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(large_name.clone(), config);
	let mut large = Producer::new(
		large,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	let mut exporter = open_export(crate::support::announced(&consumer).await).await;
	assert!(
		kio::clock::timeout(Duration::from_millis(100), exporter.next())
			.await
			.is_err(),
		"the header waits on the small rendition's config"
	);

	// The small rendition is disabled before its keyframe lands, so the keyframe is no reason
	// to write a header.
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut(&small_name)
		.unwrap()
		.enabled = false;
	assert!(
		kio::clock::timeout(Duration::from_millis(100), exporter.next())
			.await
			.is_err(),
		"nothing enabled"
	);
	small.write(crate::support::media::video_frame(0, true)).unwrap();
	assert!(
		kio::clock::timeout(Duration::from_millis(100), exporter.next())
			.await
			.is_err(),
		"the disabled rendition's keyframe writes no header"
	);

	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut(&large_name)
		.unwrap()
		.enabled = true;
	large
		.write({
			let mut value = moq_mux::container::Frame::new(
				Timestamp::from_millis(100).unwrap(),
				Bytes::from_static(&[0, 0, 0, 1, 0x65]),
			);
			value.keyframe = true;
			value
		})
		.unwrap();
	let header = kio::clock::timeout(Duration::from_millis(100), exporter.next())
		.await
		.expect("the header follows the enabled rendition")
		.unwrap()
		.unwrap();
	assert!(
		header.windows(description.len()).any(|w| w == description.as_slice()),
		"the sequence header carries the enabled rendition's avcC"
	);
}

/// A single-track export switches to a better audio rendition that appears before the
/// header goes out.
#[tokio::test(start_paused = true)]
async fn export_rebinds_to_a_better_audio_rendition_before_the_header() {
	use ::hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};

	use moq_mux::container::Producer;

	// AAC-LC, 48000 Hz, stereo, at a low bitrate.
	const WEAK_ASC: [u8; 2] = [0x11, 0x90];
	// AAC-LC, 44100 Hz, stereo, at a higher bitrate.
	const STRONG_ASC: [u8; 2] = [0x12, 0x10];

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();

	fn audio(
		producer: &mut moq_net::broadcast::Producer,
		catalog: &mut moq_mux::catalog::Producer,
		name: &str,
		asc: &'static [u8],
		sample_rate: u32,
		bitrate: u64,
	) -> Producer<moq_mux::catalog::hang::Wire> {
		let track = producer.create_track(name, timed()).unwrap();
		let mut config = AudioConfig::new(AAC { profile: 2 }, sample_rate, 2);
		config.container = Container::Legacy;
		config.bitrate = Some(bitrate);
		config.description = Some(Bytes::from_static(asc));
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), config);
		Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		)
	}

	// The weak rendition sorts first by name, so only the ranking can pick the strong one.
	let _weak = audio(&mut producer, &mut catalog, "a", &WEAK_ASC, 48_000, 64_000);

	// Annex-B video (no description) keeps the header pending until its keyframe.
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
	let _video = Producer::new(
		video,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	let mut exporter = open_export(crate::support::announced(&consumer).await).await;
	assert!(
		kio::clock::timeout(Duration::from_millis(100), exporter.next())
			.await
			.is_err(),
		"the header waits on the video config"
	);

	// The better audio rendition shows up before any header went out, then video resolves.
	let _strong = audio(&mut producer, &mut catalog, "z", &STRONG_ASC, 44_100, 128_000);
	let description = avcc_level(0x1e);
	let large = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1e,
		in_band: false,
	});
	config.container = Container::Legacy;
	config.description = Some(Bytes::from(description));
	config.coded_width = Some(1920);
	config.coded_height = Some(1080);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(large.name().to_string(), config);
	let _large = Producer::new(
		large,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	let header = kio::clock::timeout(Duration::from_millis(100), exporter.next())
		.await
		.expect("the header resolves")
		.unwrap()
		.unwrap();
	let audio: Vec<_> = parse_tags(&header)
		.into_iter()
		.filter(|tag| tag.tag_type == crate::support::flv::TAG_AUDIO)
		.collect();
	assert_eq!(audio.len(), 1, "one audio sequence header");
	assert!(
		audio[0].body.ends_with(&STRONG_ASC),
		"the sequence header carries the better rendition's config"
	);
}

#[tokio::test(start_paused = true)]
async fn export_authors_dts_and_composition_time_for_reordered_avc() {
	use ::hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
	use moq_net::Timestamp;

	let mut producer = moq_net::broadcast::Info::new().produce();
	let consumer = producer.consume();

	let mut catalog = moq_mux::catalog::Producer::new(&mut producer, moq_mux::catalog::Config::default()).unwrap();
	let video_track = producer.create_track(producer.unique_name(".avc1"), timed()).unwrap();
	let audio_track = producer.create_track(producer.unique_name(".aac"), timed()).unwrap();

	let mut video_config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	video_config.container = Container::Legacy;
	video_config.description = Some(sps_avcc(crate::support::h264::SPS_IPB));
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert(video_track.name().to_string(), video_config);

	let mut audio_config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	audio_config.container = Container::Legacy;
	audio_config.description = Some(Bytes::from_static(&ASC));
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(audio_track.name().to_string(), audio_config);

	let mut video = moq_mux::container::Producer::new(
		video_track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let video_frame = |timestamp_ms: u64, payload: &'static [u8], keyframe| {
		let mut value = moq_mux::container::Frame::new(
			Timestamp::from_millis(timestamp_ms).unwrap(),
			Bytes::from_static(payload),
		);
		value.keyframe = keyframe;
		value
	};
	video.write(video_frame(0, &[0, 0, 0, 1, 0x65], true)).unwrap();
	video.write(video_frame(80, &[0, 0, 0, 1, 0x41], false)).unwrap();
	video.write(video_frame(40, &[0, 0, 0, 1, 0x01], false)).unwrap();
	video.write(video_frame(120, &[0, 0, 0, 1, 0x41], false)).unwrap();
	let _finished = video.finish().unwrap();

	let mut audio = moq_mux::container::Producer::new(
		audio_track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	audio
		.write({
			let mut value =
				moq_mux::container::Frame::new(Timestamp::from_millis(20).unwrap(), Bytes::from_static(&[0xde, 0xad]));
			value.keyframe = true;
			value
		})
		.unwrap();
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();

	let exporter = open_export(crate::support::announced(&consumer).await).await;
	let exported = drain_exporter_chunks(exporter, 6).await;
	let tags = parse_tags(&exported);

	let tag_timestamps: Vec<u32> = tags.iter().map(|tag| tag.timestamp).collect();
	assert!(
		tag_timestamps.windows(2).all(|pair| pair[1] >= pair[0]),
		"FLV tag timestamps must not go backwards: {tag_timestamps:?}"
	);

	let video_frames: Vec<(u32, i32)> = tags
		.iter()
		.filter(|tag| tag.tag_type == crate::support::flv::TAG_VIDEO && tag.body[1] == crate::support::flv::AVC_NALU)
		.map(|tag| (tag.timestamp, crate::support::flv::read_i24(&tag.body[2..5])))
		.collect();
	assert_eq!(
		video_frames.iter().map(|(dts, _)| *dts).collect::<Vec<_>>(),
		vec![0, 1, 40, 80],
		"video tag timestamps should be authored DTS"
	);
	assert_eq!(
		video_frames
			.iter()
			.map(|(dts, cts)| i64::from(*dts) + i64::from(*cts))
			.collect::<Vec<_>>(),
		vec![0, 80, 40, 120],
		"composition time should recover the source PTS"
	);
}

/// Live B-frames whose SPS and catalog declare nothing of their timing, paced at 25 fps behind a
/// 100 ms delay, all go out: the clock knows the reordering before the first frame anchors the
/// jitter buffer, a second in or at zero, where the opening frames decode before the
/// timeline's start.
#[tokio::test(start_paused = true)]
async fn live_untimed_reordering_drops_nothing() {
	for start in [1_000_000, 0] {
		live_untimed_reordering(start).await;
	}
}

async fn live_untimed_reordering(start: u64) {
	use crate::support::media::{Live, video_frame};
	let mut live = Live::avc3();
	for config in live.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.codec = ::hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: true,
		}
		.into();
		(config.coded_width, config.coded_height) = (Some(1280), Some(720));
		config.framerate = None;
	}
	let delay = Duration::from_millis(100);
	let mut export = open_export(live.source().await)
		.await
		.with_delay(moq_mux::container::export::Delay::Fixed(delay));
	let mut out = Vec::new();
	let order: Vec<u64> = (0..10u64)
		.flat_map(|group| [0, 4, 2, 1, 3, 8, 6, 5, 7].map(|at| group * 9 + at))
		.collect();
	for (index, at) in order.iter().enumerate() {
		tokio::time::advance(Duration::from_millis(40)).await;
		live.track
			.write(video_frame(start + at * 40_000, index % 9 == 0))
			.unwrap();
		tokio::task::yield_now().await;
		while let std::task::Poll::Ready(chunk) = export.poll_next(&kio::Waiter::noop()) {
			out.extend_from_slice(&chunk.unwrap().unwrap());
		}
	}
	drop(live.track.finish().unwrap());
	live.catalog.finish().unwrap();
	while let Some(chunk) = export.next().await.unwrap() {
		out.extend_from_slice(&chunk);
	}
	let offsets: Vec<i32> = parse_tags(&out)
		.iter()
		.filter(|tag| tag.tag_type == crate::support::flv::TAG_VIDEO && tag.body[1] == crate::support::flv::AVC_NALU)
		.map(|tag| crate::support::flv::read_i24(&tag.body[2..5]))
		.collect();
	assert_eq!(offsets.len(), order.len(), "starting at {start}");
	assert!(offsets.iter().all(|&offset| offset >= 0), "{offsets:?}");
}

async fn drain_exporter_chunks<S: moq_mux::catalog::Stream>(mut exporter: Export<S>, chunks: usize) -> Vec<u8> {
	let mut exported = Vec::new();
	for _ in 0..chunks {
		match kio::clock::timeout(Duration::from_millis(100), exporter.next()).await {
			Ok(Ok(Some(chunk))) => exported.extend_from_slice(&chunk),
			Ok(Ok(None)) => panic!("exporter ended early"),
			Ok(Err(e)) => panic!("exporter error: {e}"),
			Err(_) => panic!("exporter timed out"),
		}
	}
	exported
}

/// A live container export holds a frame for the configured release delay.
#[tokio::test(start_paused = true)]
async fn configured_delay_holds_live_frames() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let mut export = moq_mux::container::flv::Export::new(live.source().await, live.catalog_stream().await).with_delay(
		moq_mux::container::export::Delay::Fixed(std::time::Duration::from_millis(100)),
	);
	assert!(export.next().await.unwrap().is_some(), "container header");
	live.track.write(raw_frame(0, &[0xde, 0xad], true)).unwrap();
	assert!(
		kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
			.await
			.is_err(),
		"the release delay must hold a live frame instead of emitting on arrival"
	);
}

/// Release deadlines survive source EOS, and expired frames never reach the container.
#[tokio::test(start_paused = true)]
async fn delay_drops_late_frames_and_drains_the_final_frame() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let delay = std::time::Duration::from_millis(100);
	let mut export = moq_mux::container::flv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::export::Delay::Fixed(delay));
	export.next().await.unwrap().unwrap();
	let start = kio::clock::now();
	live.track.write(raw_frame(0, b"first", true)).unwrap();
	let first = export.next().await.unwrap().unwrap();
	assert!(first.windows(5).any(|part| part == b"first"));
	assert!(start.elapsed() >= delay);

	// This frame's 120ms deadline has already passed.
	tokio::time::advance(std::time::Duration::from_millis(200)).await;
	assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
	live.track.write(raw_frame(20_000, b"expired", true)).unwrap();
	// Sent a delay ahead: any further would be a step in its timeline, which re-acquires.
	live.track.write(raw_frame(300_000, b"final", true)).unwrap();
	drop(live.track.finish().unwrap());
	live.catalog.finish().unwrap();
	let final_frame = export.next().await.unwrap().unwrap();
	assert!(final_frame.windows(5).any(|part| part == b"final"));
	assert!(!final_frame.windows(7).any(|part| part == b"expired"));
	assert!(start.elapsed() >= std::time::Duration::from_millis(400));
	assert!(export.next().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn decode_order_is_independent_of_cross_track_arrival_order() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig, Container};
	for reversed in [false, true] {
		let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
		config.container = Container::Legacy;
		let mut live = Live::audio(config.clone());
		let mut other = live.add_track("other", |catalog, name| {
			catalog.modify(None).unwrap().audio.renditions.insert(name, config);
		});
		let mut export = moq_mux::container::flv::Export::new(live.source().await, live.catalog_stream().await)
			.with_delay(moq_mux::container::export::Delay::Fixed(
				std::time::Duration::from_millis(100),
			))
			.with_multitrack(true);
		export.next().await.unwrap().unwrap();
		live.track.write(raw_frame(0, b"initial-a", true)).unwrap();
		other.write(raw_frame(0, b"initial-b", true)).unwrap();
		export.next().await.unwrap().unwrap();
		export.next().await.unwrap().unwrap();
		if reversed {
			other.write(raw_frame(100_000, b"earlier", true)).unwrap();
		} else {
			live.track.write(raw_frame(200_000, b"later", true)).unwrap();
		}
		assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
		tokio::time::advance(std::time::Duration::from_millis(20)).await;
		if reversed {
			live.track.write(raw_frame(200_000, b"later", true)).unwrap();
		} else {
			other.write(raw_frame(100_000, b"earlier", true)).unwrap();
		}
		let first = export.next().await.unwrap().unwrap();
		let second = export.next().await.unwrap().unwrap();
		assert!(first.windows(7).any(|part| part == b"earlier"));
		assert!(second.windows(5).any(|part| part == b"later"));
	}
}

/// A viewer joining partway into a group counts only the payload it is sent: not the retained
/// frames the join trims, the frames before the next keyframe, nor what the delay still holds.
#[tokio::test(start_paused = true)]
async fn a_joiner_counts_only_the_payload_it_is_sent() {
	use crate::support::media::{Metered, video_frame};
	let frame = |index: u64| {
		let mut frame = video_frame(index * 33_333, index.is_multiple_of(60));
		let mut payload = bytes::BytesMut::from(frame.payload.as_ref());
		payload.extend_from_slice(&[0x55; 1000]);
		frame.payload = payload.freeze();
		frame
	};
	let mut metered = Metered::avc3();
	for index in 0..45 {
		metered.live.track.write(frame(index)).unwrap();
		tokio::time::advance(Duration::from_micros(33_333)).await;
	}
	let delay = Duration::from_millis(500);
	let mut export = open_export(metered.source().await)
		.await
		.with_delay(moq_mux::container::export::Delay::Fixed(delay));
	let mut out = export.next().await.unwrap().unwrap().to_vec();
	// Only the catalog counts by the header: the frames it read wait to go out.
	let catalog = metered.billed();

	let mut tick = kio::clock::interval(Duration::from_micros(33_333));
	tick.tick().await;
	let mut index = 45;
	while index < 165 {
		tokio::select! {
			chunk = export.next() => out.extend_from_slice(&chunk.unwrap().unwrap()),
			_ = tick.tick() => {
				metered.live.track.write(frame(index)).unwrap();
				index += 1;
			}
		}
	}
	let sent: usize = (parse_tags(&out).iter())
		.filter(|tag| tag.tag_type == crate::support::flv::TAG_VIDEO && tag.body[1] == crate::support::flv::AVC_NALU)
		.map(|tag| tag.body.len() - 5)
		.sum();
	assert!(
		sent > 60 * 1000,
		"the frames from the second keyframe on go out: {sent} bytes"
	);
	assert_eq!(metered.billed() - catalog, sent as u64);
}

/// A source that never runs dry, because its backlog is read only as each frame falls due, is
/// judged on when each frame landed, not on when the export last found it empty: the stale time
/// reads each frame as sent further ahead of its predecessor than the source sent it, which is
/// a step in the timeline, not a frame to send.
#[tokio::test(start_paused = true)]
async fn a_gated_backlog_is_judged_on_when_each_frame_landed() {
	use crate::support::media::{Live, raw_frame};
	use ::hang::catalog::{AAC, AudioConfig};
	let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
	config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	let mut live = Live::audio(config);
	let delay = Duration::from_millis(100);
	let mut export = moq_mux::container::flv::Export::new(live.source().await, live.catalog_stream().await)
		.with_delay(moq_mux::container::export::Delay::Fixed(delay));
	export.next().await.unwrap().unwrap();
	live.track.write(raw_frame(0, b"first", true)).unwrap();
	export.next().await.unwrap().unwrap();
	// A frame a second the export reads only once it is gated on the one before, so it never
	// finds the source empty after the first.
	for index in 1..=20 {
		tokio::time::advance(Duration::from_secs(1)).await;
		live.track
			.write(raw_frame(index * 1_000_000, b"backlog", false))
			.unwrap();
	}
	for index in 1..=20 {
		let tag = kio::clock::timeout(Duration::from_secs(5), export.next())
			.await
			.unwrap_or_else(|_| panic!("frame {index} of the backlog never went out"))
			.unwrap()
			.unwrap();
		assert!(tag.windows(7).any(|part| part == b"backlog"));
	}
}

/// How many media frames `out`, cut from the middle of an export, holds.
fn media_count(out: &[u8]) -> usize {
	out.windows(LateVideo::AUDIO.len())
		.filter(|part| *part == LateVideo::AUDIO)
		.count()
}

/// An export from the start waits for video on its way instead of running its audio ahead, and
/// writes every frame of both in decode order.
#[tokio::test(start_paused = true)]
async fn from_the_start_audio_waits_for_late_video() {
	let mut late = LateVideo::new().await;
	late.catalog.finish().unwrap();
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(from_start());
	let seen = late_video(&mut export, &late, &[5, 1, 100]).await;
	assert_eq!(seen[0], [], "the video has yet to arrive");
	for (step, groups) in [(1, 5), (2, 6)] {
		let last = seen[step].last().unwrap().1;
		assert!(last <= groups * 1000, "{groups} s of video arrived, not {last} ms");
		assert!(
			last >= groups * 1000 - 100,
			"{groups} s of video arrived, only {last} ms went out"
		);
	}
	let all = seen.last().unwrap();
	assert!(all.is_sorted_by_key(|(_, at)| *at), "out of decode order: {all:?}");
	let count = |video| all.iter().filter(|(kind, _)| *kind == video).count() as u64;
	assert_eq!(count(true), LateVideo::SECONDS * LateVideo::RATE);
	assert_eq!(count(false), LateVideo::SECONDS * LateVideo::AUDIO_RATE);
	assert!(export.next().await.unwrap().is_none(), "the recording ended");
}

/// Joining live without a delay never waits for the other track.
#[tokio::test(start_paused = true)]
async fn a_zero_delay_waits_for_no_other_track() {
	let late = LateVideo::new().await;
	let delay = moq_mux::container::export::Delay::Fixed(Duration::ZERO);
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(delay);
	let seen = late_video(&mut export, &late, &[]).await;
	assert!(!seen[0].is_empty(), "the audio went out alone");
}

/// A rendition the catalog disables holds nothing back, though its media never arrived.
#[tokio::test(start_paused = true)]
async fn a_disabled_track_holds_nothing_back() {
	let mut late = LateVideo::new().await;
	let mut export = Export::new(late.source(), late.catalog_stream().await).with_delay(from_start());
	assert_eq!(late_video(&mut export, &late, &[]).await[0], []);
	for config in late.catalog.modify(None).unwrap().video.renditions.values_mut() {
		config.enabled = false;
	}
	let audio = media_count(&drain_ready(&mut export).await);
	assert_eq!(audio as u64, LateVideo::SECONDS * LateVideo::AUDIO_RATE);
}

/// Live video gone quiet at its live edge, with frames sent or none ever, holds nothing back, read
/// in-process or across a session.
#[tokio::test(start_paused = true)]
async fn an_idle_live_track_holds_nothing_back() {
	for (sent, linked) in [(0, false), (0, true), (45, false), (45, true)] {
		let mut moving = Moving::new();
		let mut audio = moving.add_audio();
		for index in 0..sent {
			moving.a.write(marked_frame(index, 0xb1)).unwrap();
		}
		let (_link, source) = match linked {
			true => {
				let (link, source) = moving.linked().await;
				(Some(link), source)
			}
			false => (None, moving.source().await),
		};
		let catalog = source
			.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export = Export::new(source, catalog).with_delay(from_start());
		drain_ready(&mut export).await;
		for index in 0..20 {
			audio
				.write(raw_frame(1_500_000 + index * 100_000, LateVideo::AUDIO, true))
				.unwrap();
			let chunk = kio::clock::timeout(Duration::from_millis(1), export.next()).await;
			assert!(
				chunk.is_ok(),
				"audio frame {index} waited on video that sent {sent}, linked: {linked}"
			);
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
	}
}

/// Live B-frames wait in their decode clock, and the audio read meanwhile waits for them rather
/// than going out ahead with later timestamps: from the tag clock's zero, which the first decode
/// times precede, or later, sent as they play or in bursts further apart than a clock may hold them.
#[tokio::test(start_paused = true)]
async fn from_the_start_live_audio_waits_for_held_video() {
	for (start, burst) in [(0, 1), (1000, 1), (0, 20), (1000, 20)] {
		let (mut moving, mut audio) = Moving::reordering();
		let mut export = Export::new(moving.source().await, moving.catalog_stream().await).with_delay(from_start());
		let next = async || export.next().await.unwrap().unwrap();
		let out = moving.send_reordered(&mut audio, (start, burst), next).await;
		let times = media_times(&out);
		assert_eq!(times.len(), 80, "start {start}, burst {burst}");
		assert!(
			times.is_sorted_by_key(|(_, at)| *at),
			"start {start}, burst {burst}, out of decode order: {times:?}"
		);
	}
}
