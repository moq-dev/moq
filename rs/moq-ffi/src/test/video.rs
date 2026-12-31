//! Encoding and decoding video tracks, and the rungs of a ladder.

use super::*;

#[tokio::test]
async fn video_publish_named_track() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let init = || video_init(MoqVideoFormat::h264(), h264_init());
	let hd = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("hd".into()),
		},
		init(),
	)
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd");
	let sd = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("sd".into()),
		},
		init(),
	)
	.unwrap();
	assert_eq!(sd.demand().unwrap().name(), "sd");
	sd.finish().unwrap();
	assert!(matches!(sd.demand(), Err(MoqError::Closed)));
	drop(sd);

	// A name is the caller's contract, so a duplicate fails rather than being made unique.
	assert!(matches!(
		MoqMediaTrackProducer::video(
			&broadcast,
			MoqMediaTarget::Named {
				name: Some("hd".into())
			},
			init()
		),
		Err(MoqError::Duplicate)
	));

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out waiting for catalog")
		.unwrap()
		.expect("expected a catalog");
	assert!(catalog.video.contains_key("hd"), "catalog: {:?}", catalog.video.keys());
}

/// A pre-encoded rung above a lower rendition sits one priority below it, so an allocator
/// funds the lower one first, and disables in the catalog without leaving it.
#[tokio::test]
async fn video_rung_sits_below_its_lower_and_disables() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	let low = MoqMediaTrackProducer::video(
		&broadcast,
		named("low"),
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let high = MoqMediaTrackProducer::video(
		&broadcast,
		named("high"),
		MoqVideoInit {
			lower: Some(MoqMediaProducer::Track { producer: low.clone() }),
			..video_init(MoqVideoFormat::h264(), h264_init())
		},
	)
	.unwrap();

	let priority = |name: &str| {
		let consumer = consumer.clone();
		let name = name.to_string();
		async move {
			consumer
				.subscribe_track_ordered(name, None)
				.await
				.unwrap()
				.info()
				.priority
		}
	};
	assert_eq!(priority("low").await, hang::catalog::PRIORITY.video);
	assert_eq!(priority("high").await, hang::catalog::PRIORITY.video - 1);

	high.set_enabled(false).unwrap();
	let disabled = loop {
		let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
			.await
			.expect("timed out waiting for catalog")
			.unwrap()
			.expect("expected a catalog");
		if catalog.video.get("high").is_some_and(|high| !high.enabled) {
			break catalog;
		}
	};
	assert!(disabled.video["low"].enabled);
}

/// A byte-stream rung above another sits one priority below it, so a grant short of both funds
/// the lower one first. Disabled, it drops what is written to it, and enabled again it resumes at
/// the next keyframe in the stream.
#[tokio::test]
async fn stream_rung_is_funded_after_its_lower_and_resumes_at_a_keyframe() {
	let _runtime = crate::ffi::enter();
	let clock = crate::ffi::test_clock().unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = crate::bandwidth::MoqAllocator::new(moq_net::bandwidth::Allocator::new(estimate.consume()));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();

	let named = |name: &str| MoqMediaTarget::Named {
		name: Some(name.into()),
	};
	let low = MoqMediaTrackStreamProducer::video(
		&broadcast,
		named("low"),
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let high = MoqMediaTrackStreamProducer::video(
		&broadcast,
		named("high"),
		MoqVideoInit {
			lower: Some(MoqMediaProducer::Stream { producer: low.clone() }),
			..video_init(MoqVideoFormat::h264(), h264_init())
		},
	)
	.unwrap();

	let low_track = consumer.subscribe_track_ordered("low".into(), None).await.unwrap();
	let high_track = consumer.subscribe_track_ordered("high".into(), None).await.unwrap();
	assert_eq!(low_track.info().priority, hang::catalog::PRIORITY.video);
	assert_eq!(high_track.info().priority, hang::catalog::PRIORITY.video - 1);

	// The higher rung asks for more, but strict priority fills the lower one first.
	let low_reservation = bandwidth.reserve(&low.demand().unwrap(), 2_000_000);
	let high_reservation = bandwidth.reserve(&high.demand().unwrap(), 4_000_000);
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(low_reservation.rate(), Some(2_000_000));
	assert_eq!(high_reservation.rate(), Some(1_000_000));

	// Each keyframe ends in its own slice bytes, to tell which one went out.
	let keyframe = |last: u8| {
		let mut bytes = h264_init();
		bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, last]);
		bytes
	};
	let delta = [0, 0, 0, 1, 0x41, 0x9a, 0x21, 0x22];
	// The splitter emits an access unit once the next one starts, hence the trailing deltas.
	let write = |bytes: &[&[u8]]| {
		for bytes in bytes {
			clock.advance(Duration::from_millis(33)).unwrap();
			high.write(bytes.to_vec()).unwrap();
		}
	};
	let next_frame = async || {
		loop {
			let frame = kio::clock::timeout(TIMEOUT, high_track.read_frame())
				.await
				.expect("timed out waiting for a frame")
				.unwrap()
				.expect("the track ended");
			// The discontinuity marker is empty.
			if !frame.payload.is_empty() {
				return frame.payload;
			}
		}
	};
	let high_enabled = async |enabled: bool| loop {
		let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
			.await
			.expect("timed out waiting for catalog")
			.unwrap()
			.expect("expected a catalog");
		if catalog.video.get("high").is_some_and(|high| high.enabled == enabled) {
			assert!(catalog.video["low"].enabled);
			break;
		}
	};

	write(&[&keyframe(0x21), &delta, &delta]);
	assert!(next_frame().await.ends_with(&[0x21]));

	high.set_enabled(false).unwrap();
	high_enabled(false).await;
	// The stream keeps flowing, but none of it goes out, the keyframe included.
	write(&[&delta, &keyframe(0x23), &delta, &delta]);

	high.set_enabled(true).unwrap();
	write(&[&delta, &keyframe(0x24), &delta, &delta]);
	high_enabled(true).await;
	// What went out before the disable is read first, then the track resumes.
	loop {
		let frame = next_frame().await;
		assert!(!frame.ends_with(&[0x23]), "the disabled rung's keyframe went out");
		if frame.ends_with(&[0x24]) {
			break;
		}
	}
}

/// A keyframe whose SPS names another level is a new decoder identity, so the track producer moves
/// to a new track, and its demand follows rather than watching the one that ended.
#[tokio::test]
async fn video_track_demand_follows_a_new_level() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let hd = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("hd".into()),
		},
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let keyframe = |level: u8| {
		let mut bytes = h264_init();
		// The SPS's level_idc, after its NAL header, profile, and constraint bytes.
		bytes[7] = level;
		bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
		bytes
	};
	hd.write_frame(MoqFrame {
		payload: keyframe(0x1f),
		timestamp: us(0),
	})
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd");
	hd.write_frame(MoqFrame {
		payload: keyframe(0x28),
		timestamp: us(40_000),
	})
	.unwrap();
	assert_eq!(hd.demand().unwrap().name(), "hd/1");
	hd.finish(None).unwrap();
}

/// The raw-stream producer frames Annex-B written in arbitrary chunks, and
/// `finish` publishes the last access unit even with no start code after it.
#[tokio::test]
async fn track_stream_producer_publishes_its_last_access_unit() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let consumer = broadcast.consume().unwrap();
	let stream = MoqMediaTrackStreamProducer::video(
		&broadcast,
		MoqMediaTarget::Named {
			name: Some("video".into()),
		},
		video_init(MoqVideoFormat::h264(), Vec::new()),
	)
	.unwrap();
	let track = consumer.subscribe_track_ordered("video".into(), None).await.unwrap();

	let idr = [0x65, 0x88, 0x84, 0x21];
	let mut bytes = h264_init();
	bytes.extend_from_slice(&[0, 0, 0, 1]);
	bytes.extend_from_slice(&idr);
	for chunk in bytes.chunks(5) {
		stream.write(chunk.to_vec()).unwrap();
	}
	stream.finish().unwrap();

	let frame = kio::clock::timeout(TIMEOUT, track.read_frame())
		.await
		.expect("timed out waiting for the access unit")
		.unwrap()
		.expect("finish dropped the last access unit");
	assert!(frame.payload.ends_with(&idr), "{:02x?}", frame.payload);
}

#[tokio::test]
async fn video_publish_consume() {
	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-test");
	let init = h264_init();
	let media = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		video_init(MoqVideoFormat::h264(), init),
	)
	.unwrap();

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();

	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();

	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");

	assert_eq!(catalog.video.len(), 1);
	let (track_name, video) = catalog.video.iter().next().unwrap();
	assert!(
		video.codec.starts_with("avc1.") || video.codec.starts_with("avc3."),
		"codec should be avc1/avc3, got {}",
		video.codec
	);
	let coded = video.coded.as_ref().expect("coded dimensions should be set");
	assert_eq!(coded.width, 1280);
	assert_eq!(coded.height, 720);
	assert!(catalog.audio.is_empty());

	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: track_name.clone(),
				config: video.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	let keyframe = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC];
	media
		.write_frame(MoqFrame {
			payload: keyframe,
			timestamp: us(0),
		})
		.unwrap();

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");

	assert_eq!(micros(frame.timestamp), 0);
	assert!(!frame.payload.is_empty(), "frame should have payload data");

	broadcast.close().unwrap();
}

/// Read the VUI from the first encoded keyframe. At this size inferring the
/// matrix would give BT.601 limited, even for a caller supplying BT.709.
#[tokio::test]
async fn video_encoder_signals_color_and_reports_effective_preset() {
	use crate::video::*;
	use MoqVideoPreset::{Balanced, LowLatency, Quality};
	use hang::catalog::ColorRange;

	let sd = MoqVideoColor {
		matrix: MoqVideoMatrix::Bt601,
		range: MoqVideoRange::Limited,
		primaries: MoqVideoPrimaries::Smpte170m,
		transfer: MoqVideoTransfer::Bt709,
	};
	let hd = MoqVideoColor {
		matrix: MoqVideoMatrix::Bt709,
		primaries: MoqVideoPrimaries::Bt709,
		..sd
	};
	let full = |color| MoqVideoColor {
		range: MoqVideoRange::Full,
		..color
	};
	for (color, code, range, preset, effective) in [
		(None, 6, ColorRange::Limited, None, LowLatency),
		(Some(full(sd)), 6, ColorRange::Full, Some(LowLatency), LowLatency),
		(Some(hd), 1, ColorRange::Limited, Some(Balanced), Balanced),
		// OpenH264 maps Quality to the same complexity as Balanced.
		(Some(full(hd)), 1, ColorRange::Full, Some(Quality), Balanced),
	] {
		let mut camera = super::on_demand::camera(None);
		camera.input.color = color;
		camera.output.preset = preset;
		let encoder = MoqVideoEncoder::open(camera.input, camera.output).await.unwrap();
		assert_eq!(encoder.name().unwrap(), "openh264");
		let applied = encoder.applied().unwrap();
		assert_eq!(applied.preset, Some(effective));
		assert!(!applied.controls.is_empty());
		assert!(applied.cut);
		assert_eq!(applied.frame_drops, MoqVideoFrameDrops::Allowed);

		encoder
			.encode(MoqVideoFrame {
				timestamp: us(0),
				data: [255, 0, 0, 255].repeat(320 * 240),
			})
			.await
			.unwrap();
		encoder.flush().await.unwrap();
		let packet = encoder.receive().unwrap().unwrap();
		let vui = moq_mux::codec::h264::config(&packet.data).unwrap().color.unwrap();
		assert_eq!(vui.matrix, Some(code));
		assert_eq!(vui.range, Some(range));
		assert_eq!(vui.primaries, Some(code));
		assert_eq!(vui.transfer, Some(1));
	}

	let mut camera = super::on_demand::camera(None);
	camera.output.preset = Some(MoqVideoPreset::Unknown);
	assert!(matches!(
		MoqVideoEncoder::open(camera.input, camera.output).await,
		Err(MoqError::UnsupportedConfig { .. })
	));
}

/// The raw-video publish path: hand mid-gray RGBA to `MoqVideoProducer` and check
/// that the encoder's own output reaches a subscriber, described by a catalog
/// rendition the importer built from the encoded keyframe.
#[tokio::test]
async fn video_raw_publish_consume() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-test");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30_000,
					denominator: 1001,
				},
				color: Some(MoqVideoColor {
					matrix: MoqVideoMatrix::Bt601,
					range: MoqVideoRange::Full,
					primaries: MoqVideoPrimaries::Bt709,
					transfer: MoqVideoTransfer::Bt709,
				}),
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				// Software so the test is deterministic everywhere: `Auto` would
				// reach for a hardware backend that CI runners don't have.
				backend: Some(MoqVideoBackend::Software),
				preset: Some(MoqVideoPreset::Quality),
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();
	assert_eq!(video.demand().unwrap().name(), "camera");
	assert_eq!(video.name().unwrap().as_deref(), Some("openh264"));
	let applied = video.applied().unwrap().unwrap();
	assert_eq!(applied.preset, Some(MoqVideoPreset::Balanced));
	let local_consumer = broadcast.consume().unwrap();
	let demand_consumer = local_consumer
		.subscribe_track_ordered("camera".into(), None)
		.await
		.unwrap();
	kio::clock::timeout(TIMEOUT, video.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for video demand")
		.unwrap();
	drop(demand_consumer);
	kio::clock::timeout(TIMEOUT, video.demand().unwrap().until_unwanted())
		.await
		.expect("timed out waiting for video demand to clear")
		.unwrap();

	// Writes while unwatched leave the rendition discoverable.
	video.cut().await.unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];
	for i in 0..5u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 1_001_000 / 30),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	assert_eq!(video.name().unwrap(), None);
	assert_eq!(video.applied().unwrap(), None);

	let consumer = origin.consume();
	let announced = consumer.announced(MoqAnnounceConfig::default()).unwrap();
	let announcement = next_announced(&announced).await;

	let broadcast_consumer = await_announced(&consumer, &announcement.prefix).await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");

	assert_eq!(catalog.video.len(), 1);
	let (track_name, rendition) = catalog.video.iter().next().unwrap();
	assert_eq!(track_name, "camera");
	assert!(
		rendition.codec.starts_with("avc3."),
		"codec should be avc3, got {}",
		rendition.codec
	);
	let coded = rendition.coded.as_ref().expect("coded dimensions should be set");
	assert_eq!(coded.width, 320);
	assert_eq!(coded.height, 240);
	assert!(catalog.audio.is_empty());
	assert!((rendition.framerate.unwrap() - 30_000.0 / 1001.0).abs() < 0.001);

	let media_consumer = MoqMediaTrackConsumer::subscribe(
		&broadcast_consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: track_name.clone(),
				config: rendition.clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();

	// Keep feeding the encoder so the subscriber has frames to read after it
	// joins, whatever the group boundary it landed on.
	for i in 5..20u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 1_001_000 / 30),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let frame = kio::clock::timeout(TIMEOUT, next_encoded_frame(&media_consumer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");
	assert!(!frame.payload.is_empty(), "frame should carry encoded video");
	assert_eq!(video.name().unwrap().as_deref(), Some("openh264"));
	assert_eq!(video.applied().unwrap(), Some(applied));
	let vui = moq_mux::codec::h264::config(&frame.payload).unwrap().color.unwrap();
	assert_eq!(vui.matrix, Some(6));
	assert_eq!(vui.primaries, Some(1));
	assert_eq!(vui.range, Some(hang::catalog::ColorRange::Full));

	video.finish(None).await.unwrap();
	assert!(matches!(video.name(), Err(MoqError::Closed)));
	assert!(matches!(video.applied(), Err(MoqError::Closed)));
	broadcast.close().unwrap();
}

/// A simulcast rung written while nobody watches it stays in the catalog and publishes nothing;
/// its first viewer starts at the first frame written after it joined, on a keyframe.
#[tokio::test]
async fn an_unwatched_video_rung_publishes_nothing() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-rung-test");
	let media = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
	let bandwidth = std::sync::Arc::new(crate::bandwidth::MoqAllocator::new(
		moq_net::bandwidth::Allocator::unlimited(),
	));
	let publish = |track: &str, bitrate, lower| {
		MoqVideoProducer::open(
			&media,
			MoqVideoProducerOptions {
				input: MoqVideoEncoderInput {
					format: MoqVideoPixelFormat::rgba(),
					width: 320,
					height: 240,
					framerate: MoqVideoFrameRate {
						numerator: 30,
						denominator: 1,
					},
					color: None,
				},
				output: MoqVideoEncoderOutput {
					codec: MoqVideoCodec::h264(),
					bitrate: Some(bitrate),
					join: None,
					backend: Some(MoqVideoBackend::Software),
					preset: None,
				},
				track: Some(track.into()),
				bandwidth: Some(bandwidth.clone()),
				lower,
			},
		)
	};
	let low = publish("low", 500_000, None).await.unwrap();
	let high = publish("high", 1_000_000, Some(low.clone())).await.unwrap();
	let write = async |index: u64| {
		let frame = MoqVideoFrame {
			timestamp: us(index * 33_333),
			data: vec![0x80u8; 320 * 240 * 4],
		};
		high.write(frame).await.unwrap();
	};
	for index in 0..5 {
		write(index).await;
	}

	let consumer = await_announced(&origin.consume(), "video-rung-test").await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	assert!(catalog.video["high"].enabled, "an unwatched rung stays advertised");
	let viewer = MoqMediaTrackConsumer::subscribe(
		&consumer,
		MoqMediaTrackConfig {
			rendition: MoqRendition::Video {
				id: "high".into(),
				config: catalog.video["high"].clone(),
			},
			subscription: None,
		},
	)
	.await
	.unwrap();
	kio::clock::timeout(TIMEOUT, high.demand().unwrap().until_wanted())
		.await
		.expect("timed out waiting for video demand")
		.unwrap();
	for index in 5..10 {
		write(index).await;
	}

	let first = kio::clock::timeout(TIMEOUT, next_encoded_frame(&viewer))
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected frame");
	assert_eq!(micros(first.timestamp), 5 * 33_333, "an unwatched frame was published");
	assert!(first.keyframe);

	high.finish(None).await.unwrap();
	low.finish(None).await.unwrap();
	broadcast.close().unwrap();
}

/// A decoded frame owns its surface and converts on demand: one frame yields
/// both CPU layouts, a portable decode has no surface view, and the frame stays
/// readable after its consumer is cancelled and dropped and the track is gone.
/// A surface decode keeps the decoder's pixel buffer and still downloads on
/// demand, where the platform has one (macOS) and is refused where it has none.
#[tokio::test]
async fn video_decode_frame_ownership() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-decode-frame");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
				color: None,
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				// Software so the encode is deterministic everywhere.
				backend: Some(MoqVideoBackend::Software),
				preset: None,
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	// The decoder joins after unwatched writes closed the encoder.
	let rgba = vec![0x80u8; 320 * 240 * 4];
	video.cut().await.unwrap();
	for i in 0..10u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let consumer = origin.consume();
	let broadcast_consumer = await_announced(&consumer, "video-decode-frame").await;
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	let (track, rendition) = catalog.video.iter().next().unwrap();

	let portable = crate::video::MoqVideoConsumer::subscribe(
		&broadcast_consumer,
		crate::video::MoqVideoTrackConfig {
			id: track.clone(),
			rendition: rendition.clone(),
			output: MoqVideoDecoderOutput::default(),
		},
	)
	.await
	.unwrap();
	assert!(MoqVideoDecoderOutput::default().estimate, "video estimates by default");
	assert!(
		portable.delay() > Duration::ZERO,
		"the default estimate has a frame floor"
	);
	let fixed = crate::video::MoqVideoConsumer::subscribe(
		&broadcast_consumer,
		crate::video::MoqVideoTrackConfig {
			id: track.clone(),
			rendition: rendition.clone(),
			output: MoqVideoDecoderOutput {
				delay: Some(MoqDelay {
					min: Some(Duration::from_millis(80)),
					max: None,
				}),
				estimate: false,
				..Default::default()
			},
		},
	)
	.await
	.unwrap();
	assert_eq!(fixed.delay(), Duration::from_millis(80));
	let surface_output = MoqVideoDecoderOutput {
		surface: true,
		..Default::default()
	};
	let retaining = crate::video::MoqVideoConsumer::subscribe(
		&broadcast_consumer,
		crate::video::MoqVideoTrackConfig {
			id: track.clone(),
			rendition: rendition.clone(),
			output: surface_output,
		},
	)
	.await;
	// A platform with no surface variant refuses the opt-in up front, rather than
	// decoding to a surface the caller can neither view nor always download.
	let retaining = if cfg!(any(target_os = "macos", target_os = "ios")) {
		Some(retaining.unwrap())
	} else {
		assert!(matches!(retaining, Err(MoqError::Unsupported)));
		None
	};

	// Keep the encoder fed so both decoders see frames after they joined.
	for i in 10..40u64 {
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	let next = async |decoder: &MoqVideoConsumer| {
		let read = kio::clock::timeout(TIMEOUT, decoder.next())
			.await
			.expect("timed out")
			.unwrap();
		match read {
			Some(MoqVideoRead::Frame { frame }) => frame,
			_ => panic!("expected a frame"),
		}
	};
	let frame = next(&portable).await;
	let fixed_frame = next(&fixed).await;
	assert_eq!(fixed.delay(), Duration::from_millis(80));
	assert!(
		portable.delay() > Duration::ZERO,
		"the default estimate remains positive after a read"
	);
	let retained = match &retaining {
		Some(decoder) => Some(next(decoder).await),
		None => None,
	};

	// Release everything upstream of the frames before reading them.
	portable.cancel();
	fixed.cancel();
	if let Some(decoder) = &retaining {
		decoder.cancel();
	}
	drop((portable, fixed, retaining, fixed_frame));
	video.finish(None).await.unwrap();
	broadcast.close().unwrap();

	if let Some(retained) = retained {
		assert_eq!((retained.width(), retained.height()), (320, 240));
		assert!(
			matches!(retained.surface().unwrap(), Some(MoqVideoSurface::PixelBuffer { pointer }) if pointer != 0),
			"a surface decode on macOS retains the pixel buffer"
		);
		assert_eq!(
			retained.pixels(MoqVideoPixelFormat::i420()).unwrap().len(),
			320 * 240 * 3 / 2
		);
	}

	assert_eq!((frame.width(), frame.height()), (320, 240));
	assert!(frame.surface().unwrap().is_none(), "a portable decode holds CPU pixels");

	let i420 = frame.pixels(MoqVideoPixelFormat::i420()).unwrap();
	assert_eq!(i420.len(), 320 * 240 * 3 / 2);

	let packed = frame.pixels(MoqVideoPixelFormat::rgba()).unwrap();
	assert_eq!(packed.len(), 320 * 240 * 4);
	// Every fourth byte is alpha, so an opaque frame proves the conversion ran rather than handing back planes.
	assert!(
		packed.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
		"RGBA output should be opaque"
	);

	// Converting again reads the same retained surface.
	assert_eq!(frame.pixels(MoqVideoPixelFormat::i420()).unwrap(), i420);

	// Closing releases the surface, keeping what was read off it.
	frame.close();
	frame.close();
	assert!(matches!(
		frame.pixels(MoqVideoPixelFormat::i420()),
		Err(MoqError::Closed)
	));
	assert!(matches!(frame.surface(), Err(MoqError::Closed)));
	assert_eq!((frame.width(), frame.height()), (320, 240));
}

/// The default start decodes a cached track from its oldest group, while
/// `Latest` skips that backlog and joins at the newest group.
#[tokio::test]
async fn video_decode_start() {
	use crate::media::MoqDecodeStart;
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-decode-start");
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
				color: None,
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: None,
				join: None,
				backend: Some(MoqVideoBackend::Software),
				preset: None,
			},
			track: Some("camera".into()),
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	let consumer = origin.consume();
	let broadcast_consumer = await_announced(&consumer, "video-decode-start").await;
	// Keep the camera encoding while the two groups accumulate for late decoders.
	let raw = broadcast_consumer
		.subscribe_track_ordered("camera".into(), None)
		.await
		.unwrap();

	// Two groups, the second starting at frame 10.
	const NEWEST_US: u64 = 10 * 33_333;
	let rgba = vec![0x80u8; 320 * 240 * 4];
	for i in 0..20u64 {
		if i % 10 == 0 {
			video.cut().await.unwrap();
		}
		video
			.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.clone(),
			})
			.await
			.unwrap();
	}

	// The newest group must be cached before `Latest` subscribes, or it would join the first.
	while kio::clock::timeout(TIMEOUT, raw.next_group())
		.await
		.expect("timed out")
		.unwrap()
		.expect("the track ended early")
		.start()
		== 0
	{}
	let catalog_consumer = MoqMediaCatalogConsumer::subscribe(&broadcast_consumer, Duration::ZERO)
		.await
		.unwrap();
	let catalog = kio::clock::timeout(TIMEOUT, catalog_consumer.next())
		.await
		.expect("timed out")
		.unwrap()
		.expect("expected catalog");
	let rendition = catalog.video["camera"].clone();

	let subscribe = async |start| {
		crate::video::MoqVideoConsumer::subscribe(
			&broadcast_consumer,
			crate::video::MoqVideoTrackConfig {
				id: "camera".into(),
				rendition: rendition.clone(),
				output: MoqVideoDecoderOutput {
					start,
					// The track's whole max age, so a slow host does not skip the first group.
					delay: Some(MoqDelay {
						min: Some(Duration::ZERO),
						max: Some(Duration::from_secs(30)),
					}),
					..Default::default()
				},
			},
		)
		.await
		.unwrap()
	};
	let oldest = subscribe(None).await;
	let latest = subscribe(Some(MoqDecodeStart::Latest)).await;
	video.finish(None).await.unwrap();

	let timestamps = async |decoder: Arc<MoqVideoConsumer>| {
		let mut timestamps = Vec::new();
		while let Some(read) = kio::clock::timeout(TIMEOUT, decoder.next()).await.unwrap().unwrap() {
			match read {
				MoqVideoRead::Frame { frame } => timestamps.push(micros(frame.timestamp())),
				MoqVideoRead::End { .. } => break,
				MoqVideoRead::Gap { .. } | MoqVideoRead::Unknown => panic!("nothing was lost"),
			}
		}
		timestamps
	};
	assert_eq!(
		timestamps(oldest).await.first(),
		Some(&0),
		"the default starts at the oldest group"
	);
	assert_eq!(
		timestamps(latest).await.first(),
		Some(&NEWEST_US),
		"latest joins at the newest group"
	);
	broadcast.close().unwrap();
}

/// Regression: a `MoqVideoProducer` is shared, so its calls land on whichever
/// thread the caller is on, and none of them need be the thread that published.
/// Holding a bare `Encoder` made that unsound on Windows, where the codec's COM
/// apartment is per-thread: it was opened on the publishing thread and closed on
/// whichever thread dropped the object. The confinement itself is asserted in
/// moq-video (`encode::sink`); this pins that the binding supports the usage
/// end to end, including the drain on `finish`.
#[tokio::test]
async fn video_raw_publish_from_many_threads() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-threads");

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
				color: None,
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				// An explicit ceiling so the retunes below stay under the rate the
				// encoder opened at, which openh264 requires.
				bitrate: Some(1_000_000),
				join: None,
				backend: Some(MoqVideoBackend::Software),
				preset: None,
			},
			track: None,
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	let reader = spawn_subscribe(&broadcast, &video.demand().unwrap().name())
		.await
		.unwrap();
	// A fresh caller thread per frame, never the one that published.
	let rgba = std::sync::Arc::new(vec![0x80u8; 320 * 240 * 4]);
	for i in 0..8u64 {
		let video = video.clone();
		let rgba = rgba.clone();
		// Blocked on there, as a host without an executor does.
		std::thread::spawn(move || {
			if i == 0 {
				pollster::block_on(video.cut()).unwrap();
			}
			pollster::block_on(video.write(MoqVideoFrame {
				timestamp: us(i * 33_333),
				data: rgba.as_ref().clone(),
			}))
			.unwrap();
			pollster::block_on(video.set_bitrate(900_000 - i)).unwrap();
		})
		.join()
		.unwrap();
	}

	// ...and finished, so the encoder is drained and dropped, from yet another.
	let closer = video.clone();
	std::thread::spawn(move || pollster::block_on(closer.finish(None)))
		.join()
		.unwrap()
		.unwrap();

	next_group(&reader, "video").await;
	broadcast.close().unwrap();
}

/// A raw video producer rejects a buffer that isn't one picture at the
/// configured resolution, rather than reinterpreting it, and rejects any write
/// after `finish`.
#[tokio::test]
async fn video_raw_publish_rejects_bad_frames() {
	use crate::video::*;

	let origin = MoqOriginProducer::new(MoqOriginConfig::default());
	let broadcast = create_announced(&origin, "video-raw-reject-test");

	let input = |width, height| MoqVideoEncoderInput {
		format: MoqVideoPixelFormat::rgba(),
		width,
		height,
		framerate: crate::video::MoqVideoFrameRate {
			numerator: 30,
			denominator: 1,
		},
		color: None,
	};
	let output = || MoqVideoEncoderOutput {
		codec: MoqVideoCodec::h264(),
		bitrate: None,
		join: None,
		backend: Some(MoqVideoBackend::Software),
		preset: None,
	};

	// A zero framerate is rejected before any track is advertised.
	assert!(
		crate::video::MoqVideoProducer::open(
			&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
			crate::video::MoqVideoProducerOptions {
				input: MoqVideoEncoderInput {
					framerate: crate::video::MoqVideoFrameRate {
						numerator: 0,
						denominator: 1
					},
					..input(320, 240)
				},
				output: output(),
				track: None,
				bandwidth: None,
				lower: None,
			}
		)
		.await
		.is_err()
	);

	// So is a zero join, which would open no group.
	assert!(
		crate::video::MoqVideoProducer::open(
			&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
			crate::video::MoqVideoProducerOptions {
				input: input(320, 240),
				output: MoqVideoEncoderOutput {
					join: Some(std::time::Duration::ZERO),
					..output()
				},
				track: None,
				bandwidth: None,
				lower: None,
			}
		)
		.await
		.is_err()
	);

	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: input(320, 240),
			output: output(),
			track: None,
			bandwidth: None,
			lower: None,
		},
	)
	.await
	.unwrap();

	// A 640x480 buffer against a 320x240 encoder: the frame carries no dimensions
	// of its own, so this is caught as a wrong-sized picture.
	assert!(
		video
			.write(MoqVideoFrame {
				timestamp: us(0),
				data: vec![0x80u8; 640 * 480 * 4],
			})
			.await
			.is_err()
	);

	video.finish(None).await.unwrap();
	assert!(matches!(
		video
			.write(MoqVideoFrame {
				timestamp: us(0),
				data: vec![0x80u8; 320 * 240 * 4],
			})
			.await,
		Err(MoqError::Closed)
	));

	broadcast.close().unwrap();
}

#[tokio::test]
async fn video_subscribe_configuration_boundary() {
	use crate::video::{MoqVideoBackend, MoqVideoConsumer, MoqVideoDecoderOutput};
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let _track = broadcast.publish_track("video".into(), None).unwrap();
	let consumer = broadcast.consume().unwrap();
	for (codec, description, supported) in [
		("avc1.42001e", None, true),
		// An empty description is no description: Annex-B framing.
		("avc1.42001e", Some(vec![]), true),
		("avc1.42001e", Some(vec![1, 0x42, 0, 0x1e]), false),
		// A malformed hvcC is refused before any backend is opened, even on HEVC-capable hosts.
		("hvc1.1.6.L93.B0", Some(vec![1, 2, 3]), false),
		("vp09.02.10.10", None, false),
		("avc1.invalid", None, false),
		("unknown", None, false),
	] {
		let config = MoqVideo {
			start: None,
			end: None,
			timescale: 1000,
			codec: codec.into(),
			description,
			enabled: true,
			container: MoqContainer::Legacy,
			preference: 0,
			label: None,
			broadcast: None,
			track: None,
			coded: None,
			display_aspect: None,
			bitrate: None,
			framerate: None,
			jitter: None,
		};
		let result = MoqVideoConsumer::subscribe(
			&consumer,
			crate::video::MoqVideoTrackConfig {
				id: "video".into(),
				rendition: config.clone(),
				output: MoqVideoDecoderOutput::default(),
			},
		)
		.await;
		if supported {
			result.unwrap().cancel();
			// The named choice must reach the decoder even when automatic selection would work.
			let named = MoqVideoConsumer::subscribe(
				&consumer,
				crate::video::MoqVideoTrackConfig {
					id: "video".into(),
					rendition: config.clone(),
					output: MoqVideoDecoderOutput {
						backend: Some(MoqVideoBackend::Named {
							name: "unknown-decoder".into(),
						}),
						..Default::default()
					},
				},
			)
			.await;
			assert!(matches!(named, Err(MoqError::Video { .. })), "{codec}");
			let missing = MoqVideoConsumer::subscribe(
				&consumer,
				crate::video::MoqVideoTrackConfig {
					id: "missing".into(),
					rendition: config,
					output: MoqVideoDecoderOutput::default(),
				},
			)
			.await;
			assert!(matches!(missing, Err(MoqError::NotFound)), "{:?}", missing.err());
		} else {
			assert!(matches!(result, Err(MoqError::UnsupportedConfig { .. })), "{codec}");
		}
	}
	broadcast.close().unwrap();
}

/// An encoded frame below the previous group is the caller's mistake, not a bitstream failure.
#[tokio::test]
async fn an_encoded_rewind_is_invalid() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = MoqMediaTrackProducer::video(
		&broadcast,
		MoqMediaTarget::Named { name: None },
		video_init(MoqVideoFormat::h264(), h264_init()),
	)
	.unwrap();
	let keyframe = |value| {
		let mut payload = h264_init();
		payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
		MoqFrame {
			payload,
			timestamp: MoqTimestamp {
				value,
				scale: Some(1_000_000),
			},
		}
	};
	track.write_frame(keyframe(2_000_000)).unwrap();
	let err = track.write_frame(keyframe(1_000_000)).unwrap_err();
	assert!(
		matches!(&err, MoqError::Invalid { reason } if reason.contains("stamp it later")),
		"{err:?}"
	);
}
