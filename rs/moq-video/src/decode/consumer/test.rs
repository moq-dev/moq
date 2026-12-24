#![cfg_attr(
	not(feature = "openh264"),
	expect(dead_code, unused_imports, reason = "only the `openh264` feature uses it")
)]

use bytes::Bytes;
use moq_net::Timestamp;

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}
use super::*;
use crate::decode::Backend;
use crate::decode::backend::probe;
use crate::encode::{Backend as EncodeBackend, Config as EncodeConfig, Encoder, Publisher as EncodePublisher};
use moq_mux::container::Container as _;

#[tokio::test(start_paused = true)]
#[cfg(feature = "openh264")]
async fn reads_cmaf_container_declared_by_catalog() {
	let mut source_broadcast = moq_net::broadcast::Info::new().produce();
	let source_subscriber = source_broadcast.consume();
	let source_catalog =
		moq_mux::catalog::Producer::new(&mut source_broadcast, moq_mux::catalog::Config::default()).unwrap();
	let config = EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let rendition = config.probe().await.unwrap();
	let reserved = source_catalog.reserve().with_interval(config.effective_join());
	let track = source_broadcast.unique_track(".avc3", reserved.track_info(hang::catalog::PRIORITY.video));
	let mut producer = EncodePublisher::new(track, reserved, rendition).unwrap();
	let mut encoder = Encoder::new(&config).unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];
	for index in 0..2 {
		encoder.cut().unwrap();
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(320, 240)).unwrap();
		let frame = crate::Frame::new(moq_net::Timestamp::from_micros(index * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			producer.publish(&encoded).unwrap();
		}
	}

	let origin = produce_origin();
	let catalog = moq_mux::catalog::Consumer::<()>::new(&source_subscriber, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let source = moq_mux::Source::new(origin.consume(), source_subscriber.clone());
	// Both frames are encoded before the export runs, so the exporter needs a budget
	// wide enough to read them: its REAL_TIME default keeps only the live edge, and
	// the second `next()` would then block forever waiting for a group that was
	// skipped.
	let mut export = moq_mux::container::fmp4::Export::new(source, catalog)
		.with_delay(moq_mux::container::Delay::default().with_max(std::time::Duration::from_secs(30)));
	let init = export.next().await.unwrap().expect("CMAF init");
	let fragment = export.next().await.unwrap().expect("CMAF fragment");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let subscriber = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(true);
	import.decode(&init).unwrap();
	import.decode(&fragment).unwrap();

	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.video.renditions.iter().next().expect("video rendition");
	assert!(matches!(config.container, hang::catalog::Container::Cmaf { .. }));
	let mut consumer = Consumer::new(
		&subscriber,
		config,
		name,
		Options {
			decoder: Config {
				backend: Backend::Software,
				..Config::new()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let frame = consumer.next_frame().await.unwrap().expect("decoded frame");
	assert_eq!(frame.size(), crate::Size::new(320, 240));
}

/// A decoder opened on a track that already holds groups starts at the
/// group covering the live edge minus its target.
///
/// A player rebuilding its decoder (a backend change, a rendition pin) opens
/// a second consumer while the first still holds the groups it has not
/// released. Starting those at sequence zero replays the whole retention at
/// decode speed before the picture reaches live media.
#[tokio::test]
async fn a_second_consumer_starts_at_the_live_edge() {
	for estimate in [true, false] {
		live_join(estimate).await;
	}
}

async fn live_join(estimate: bool) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	// Kept so the aggregated subscription can be read back below.
	let published = track.clone();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	// A keyframe opens a group, so this is three groups a second apart.
	for index in 0..3u64 {
		producer
			.write(
				moq_mux::container::Frame::new(
					Timestamp::from_micros(index * 1_000_000).unwrap(),
					Bytes::from_static(b"access unit"),
				)
				.with_keyframe(true),
			)
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			start: Start::Latest,
			estimate,
			// Wide enough to keep every group fresh: the age budget on its own
			// delivers only the live edge, which would pass this test without
			// `Start::Latest` doing anything.
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	// The buffered probe stamps each picture with the access unit's own
	// timestamp, so this says which group the read started from. It is the
	// backend to use here rather than the plain probe, whose event log is
	// process-wide and belongs to the thread-affinity test.
	let frame = consumer.next_frame().await.unwrap().expect("a decoded frame");
	assert_eq!(
		frame.timestamp,
		Timestamp::from_micros(if estimate { 1_000_000 } else { 2_000_000 }).unwrap(),
		"a fresh consumer replayed the groups an earlier reader still holds",
	);

	// The skip names no cached group. The ranges are aggregated across every live
	// subscriber and tell the publisher what to send, so a start at a cached group would
	// rewind the track for everyone reading it. A rendition switched away from and back to
	// is the case that bites, because its cached groups are stale by then and the publisher
	// resends the broadcast from them. The live join starts from each hop's live edge.
	assert_eq!(
		published.subscription().map(|sub| sub.ranges),
		Some(vec![
			moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_millis(if estimate { 100 } else { 0 })),
				max: Some(std::time::Duration::from_secs(10)),
			})
			.with_priority(hang::catalog::PRIORITY.video)
		]),
		"the publisher was asked to rewind the track",
	);
}

/// The default start reads every cached group within the configured delay budget.
#[tokio::test]
async fn the_default_reads_every_cached_group() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	for index in 0..3u64 {
		producer
			.write(
				moq_mux::container::Frame::new(
					Timestamp::from_micros(index * 1_000_000).unwrap(),
					Bytes::from_static(b"access unit"),
				)
				.with_keyframe(true),
			)
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				// The buffered probe rather than the plain one: the plain probe's
				// event log is process-wide and belongs to the thread-affinity test.
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			// A budget that keeps every group fresh, so the start policy is the
			// only thing deciding what is read.
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let mut seen = Vec::new();
	while let Some(frame) = consumer.next_frame().await.unwrap() {
		seen.push(frame.timestamp);
	}
	assert_eq!(
		seen,
		vec![
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(1_000_000).unwrap(),
			Timestamp::from_micros(2_000_000).unwrap(),
		],
		"the default dropped groups the caller never asked to drop",
	);
}

/// The priority reaches the publisher's aggregate subscription at hang's video default, and a
/// change while a read waits moves that subscription in place: the waiting read still gets
/// the next picture.
#[tokio::test]
async fn priority_reaches_the_subscription_and_moves_in_place() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let published = track.clone();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let options = Options {
		decoder: Config {
			backend: Backend::Named(probe::BUFFERED_NAME.into()),
			..Config::new()
		},
		..Options::new()
	};
	let mut consumer = Consumer::new(&subscriber, &catalog, "video", options).await.unwrap();
	assert_eq!(
		published.subscription().map(|sub| sub.ranges[0].priority),
		Some(hang::catalog::PRIORITY.video)
	);

	consumer.set_priority(10);
	assert_eq!(published.subscription().map(|sub| sub.ranges[0].priority), Some(10));
	assert_eq!(consumer.options().priority, 10);

	// Park a read on the empty track, so the reader is held by the read in flight.
	{
		let read = consumer.read();
		tokio::pin!(read);
		assert!(futures::poll!(read.as_mut()).is_pending());
	}
	consumer.set_priority(-20);
	assert_eq!(published.subscription().map(|sub| sub.ranges[0].priority), Some(-20));

	producer
		.write(
			moq_mux::container::Frame::new(Timestamp::from_micros(0).unwrap(), Bytes::from_static(b"access unit"))
				.with_keyframe(true),
		)
		.unwrap();
	let _finished = producer.finish().unwrap();
	let frame = consumer
		.next_frame()
		.await
		.unwrap()
		.expect("the waiting read's picture");
	assert_eq!(frame.timestamp, Timestamp::from_micros(0).unwrap());
}

/// A moved max delay reaches the subscription, clamped to the max age, and one moved while a
/// cancelled read holds the reader reaches it on the next read, before that read waits.
#[tokio::test]
async fn a_moved_max_delay_reaches_the_subscription() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			"video",
			hang::container::track_info(hang::catalog::PRIORITY.video).with_max_age(std::time::Duration::from_secs(5)),
		)
		.unwrap();
	let published = track.clone();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let options = Options {
		decoder: Config {
			backend: Backend::Named(probe::BUFFERED_NAME.into()),
			..Config::new()
		},
		delay: Delay {
			max: Some(std::time::Duration::from_millis(500)),
			..Delay::default()
		},
		..Options::new()
	};
	let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "video", options)
		.await
		.unwrap();
	let live_max = || match published.subscription().unwrap().ranges[..] {
		[
			moq_net::track::Range {
				start: moq_net::track::Start::Live { max, .. },
				..
			},
		] => max,
		ref ranges => panic!("expected one live join, got {ranges:?}"),
	};
	assert_eq!(consumer.max_delay(), std::time::Duration::from_millis(500));

	consumer.set_max_delay(std::time::Duration::from_secs(2));
	assert_eq!(consumer.max_delay(), std::time::Duration::from_secs(2));
	assert_eq!(consumer.options().delay.max, Some(std::time::Duration::from_secs(2)));
	assert_eq!(live_max(), Some(std::time::Duration::from_secs(2)));

	consumer.set_max_delay(std::time::Duration::from_secs(9));
	assert_eq!(
		consumer.max_delay(),
		std::time::Duration::from_secs(5),
		"past the max age"
	);

	// Park a read on the empty track, so the reader is held by the read in flight.
	{
		let read = consumer.read();
		tokio::pin!(read);
		assert!(futures::poll!(read.as_mut()).is_pending());
	}
	consumer.set_max_delay(std::time::Duration::from_secs(3));
	{
		let read = consumer.read();
		tokio::pin!(read);
		assert!(futures::poll!(read.as_mut()).is_pending());
	}
	assert_eq!(
		live_max(),
		Some(std::time::Duration::from_secs(3)),
		"the next read retunes before it waits"
	);

	producer
		.write(
			moq_mux::container::Frame::new(Timestamp::from_micros(0).unwrap(), Bytes::from_static(b"access unit"))
				.with_keyframe(true),
		)
		.unwrap();
	let _finished = producer.finish().unwrap();
	consumer
		.next_frame()
		.await
		.unwrap()
		.expect("the waiting read's picture");
}

/// A history subscription reads every group in order, so a moved max delay leaves it, and the
/// budget it reports, as they were.
#[tokio::test]
async fn a_history_subscription_ignores_a_moved_max_delay() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let published = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let options = Options {
		decoder: Config {
			backend: Backend::Named(probe::BUFFERED_NAME.into()),
			..Config::new()
		},
		start: Start::Oldest,
		delay: Delay {
			max: None,
			..Delay::default()
		},
		..Options::new()
	};
	let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "video", options)
		.await
		.unwrap();
	let before = published.subscription().unwrap();
	let budget = consumer.max_delay();
	consumer.set_max_delay(std::time::Duration::ZERO);
	assert_eq!(consumer.options().delay.max, None);
	assert_eq!(consumer.max_delay(), budget);
	assert_eq!(published.subscription().unwrap(), before);
}

/// A read the container's error ends lets go of the subscription, so the handle kept for
/// priority changes pins no demand on the publisher once nothing more is read.
#[tokio::test]
async fn an_ended_read_releases_the_subscription() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let options = Options {
		decoder: Config {
			backend: Backend::Named(probe::BUFFERED_NAME.into()),
			..Config::new()
		},
		..Options::new()
	};
	let mut consumer = Consumer::new(&subscriber, &catalog, "video", options).await.unwrap();
	assert!(track.subscription().is_some());

	// A truncated varint where the legacy frame's timestamp belongs.
	let group = track
		.append_group(moq_net::frame::Frame::new(
			Timestamp::from_micros(0).unwrap(),
			Bytes::from_static(&[0xFF]),
		))
		.unwrap();
	let _group = group.finish().unwrap();

	assert!(consumer.read().await.is_err(), "the malformed frame decoded");
	assert!(track.subscription().is_none(), "the ended consumer still subscribes");
}

/// The age budget is the subscription's and not the decoder's: it reaches
/// the publisher through the track subscription, while the decoder opens
/// with exactly the config it was handed.
///
/// Driven by `pollster` rather than tokio: the probe's guard is a plain
/// mutex, and holding one across an `.await` is what clippy rightly flags.
#[test]
fn max_delay_reaches_the_subscription_and_not_the_decoder() {
	let _probe = probe::native_exclusive();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let published = track.clone();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	producer
		.write(
			moq_mux::container::Frame::new(Timestamp::from_micros(0).unwrap(), Bytes::from_static(b"access unit"))
				.with_keyframe(true),
		)
		.unwrap();
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let decoder = Config {
		backend: Backend::Named(probe::NATIVE_NAME.into()),
		output: crate::Output::Cpu,
		scale_hint: Some(crate::Size::new(160, 120)),
		..Default::default()
	};
	let max_delay = std::time::Duration::from_secs(10);
	let mut consumer = pollster::block_on(Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: decoder.clone(),
			delay: Delay {
				max: Some(max_delay),
				..Delay::default()
			},
			..Options::new()
		},
	))
	.unwrap();

	let subscription = published.subscription().expect("the consumer subscribed");
	let max = match subscription.ranges[..] {
		[
			moq_net::track::Range {
				start: moq_net::track::Start::Live { max, .. },
				..
			},
		] => max,
		ref ranges => panic!("expected one live join, got {ranges:?}"),
	};
	assert_eq!(max, Some(max_delay), "the age budget did not reach the publisher");

	let opened = probe::native_opened().expect("the decoder opened");
	assert_eq!(opened.output, decoder.output);
	assert_eq!(opened.scale_hint, decoder.scale_hint);

	let frame = pollster::block_on(consumer.next_frame())
		.unwrap()
		.expect("a decoded frame");
	assert!(
		matches!(frame.surface, crate::Surface::I420(_)),
		"CPU output was not enforced"
	);
}

#[tokio::test]
async fn leading_pictures_require_a_continuous_previous_group() {
	tokio::time::pause();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();
	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let write = |stamps: &[u64]| {
		let mut group = None;
		let frames: Vec<_> = stamps
			.iter()
			.enumerate()
			.map(|(index, stamp)| {
				moq_mux::container::Frame::new(
					Timestamp::from_micros(*stamp).unwrap(),
					Bytes::from_static(b"access unit"),
				)
				.with_keyframe(index == 0)
			})
			.collect();
		wire.write(&mut moq_mux::container::Writer::new(&track, &mut group), &frames)
			.unwrap();
		group.unwrap().finish().unwrap();
	};
	write(&[1000, 800, 900, 1100]);
	write(&[2000, 1800, 1900, 2100]);
	let mut got = Vec::new();
	for _ in 0..5 {
		got.push(
			consumer
				.next_frame()
				.await
				.unwrap()
				.unwrap()
				.timestamp
				.as_micros()
				.unwrap(),
		);
	}
	assert_eq!(
		got,
		[1000, 1100, 2000, 1800, 1900],
		"join trims, continuous delivery keeps every leading picture"
	);
	consumer.reader().track.set_delay(Delay::default());
	write(&[3000]);
	write(&[4000, 3800, 3900, 4100]);
	let _track = track.finish().unwrap();
	got.clear();
	while let Some(frame) = consumer.next_frame().await.unwrap() {
		got.push(frame.timestamp.as_micros().unwrap());
	}
	assert_eq!(
		got,
		[2100, 4000, 4100],
		"a later latency skip must trim its recovery group too"
	);
}

/// A track that ends inside a picture costs that picture, not the read.
#[tokio::test(start_paused = true)]
async fn track_end_loses_a_partial_picture() {
	use crate::decode::conformance::{BUFFERED_IDR, PARTIAL_P};

	let (broadcast, track) = live_track();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	for (index, payload) in [BUFFERED_IDR, PARTIAL_P].into_iter().enumerate() {
		let timestamp = Timestamp::from_micros(index as u64 * 33_333).unwrap();
		producer
			.write(moq_mux::container::Frame::new(timestamp, Bytes::from_static(payload)).with_keyframe(index == 0))
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let options = Options {
		decoder: Config {
			backend: Backend::Named("kodecs-h264".into()),
			..Config::new()
		},
		..Options::new()
	};
	let mut consumer = Consumer::new(&subscriber, &catalog(), "video", options).await.unwrap();
	assert_eq!(read_all(&mut consumer).await, ["frame 0"]);
}

/// A track ends before a decoder that reorders pictures does. The consumer
/// drains the backend once and returns its tail before reporting the end,
/// each picture with the arrival of its own access unit rather than of the
/// access unit that pushed it out.
#[tokio::test(start_paused = true)]
async fn track_end_drains_buffered_decoder() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut written = Vec::new();
	for index in 0..2u64 {
		written.push(Instant::now());
		producer
			.write(
				moq_mux::container::Frame::new(
					Timestamp::from_micros(index * 33_333).unwrap(),
					Bytes::from_static(b"access unit"),
				)
				.with_keyframe(index == 0),
			)
			.unwrap();
		tokio::time::advance(std::time::Duration::from_millis(10)).await;
	}
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	assert_eq!(consumer.arrival(), None, "nothing read yet");
	let mut timestamps = Vec::new();
	let mut arrivals = Vec::new();
	while let Some(frame) = consumer.next_frame().await.unwrap() {
		timestamps.push(frame.timestamp.as_micros().unwrap());
		arrivals.push(consumer.arrival());
	}
	assert_eq!(timestamps, vec![0, 33_333]);
	assert_eq!(arrivals, written.into_iter().map(Some).collect::<Vec<_>>());
	assert!(
		consumer.next_frame().await.unwrap().is_none(),
		"the decoder was drained twice"
	);
}

/// A decoder that reorders returns pictures in presentation order, so each one's
/// arrival is looked up by its timestamp rather than taken in decode order.
#[tokio::test(start_paused = true)]
async fn arrival_follows_a_reordered_picture() {
	let (shown, landed) = decode_bframes(probe::REORDER_NAME).await;
	let expected: Vec<_> = [0, 1, 2, 3].map(|index| (index, Some(landed[&index]))).into();
	assert_eq!(shown, expected);
}

/// A pipelined decoder that returns pictures in decode order, so a B-frame's access
/// unit is fed before the P-frame ahead of it comes out, still maps each picture
/// to its own access unit.
#[tokio::test(start_paused = true)]
async fn arrival_follows_a_picture_in_decode_order() {
	let (shown, landed) = decode_bframes(probe::BUFFERED_NAME).await;
	let expected: Vec<_> = [0, 3, 1, 2].map(|index| (index, Some(landed[&index]))).into();
	assert_eq!(shown, expected);
}

/// Decode I0 P3 B1 B2 with the decoder named `decoder`, each access unit landing
/// 10 ms after the last. Returns each picture shown, by frame index, with its
/// reported arrival, and when each access unit landed.
async fn decode_bframes(decoder: &str) -> (Vec<(u64, Option<Instant>)>, std::collections::BTreeMap<u64, Instant>) {
	let (broadcast, track) = live_track();
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(decoder.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let mut group = None;
	let mut landed = std::collections::BTreeMap::new();
	for (index, frame) in [0u64, 3, 1, 2].into_iter().enumerate() {
		landed.insert(frame, Instant::now());
		wire.write(
			&mut moq_mux::container::Writer::new(&track, &mut group),
			&[moq_mux::container::Frame::new(
				Timestamp::from_micros(frame * 33_333).unwrap(),
				Bytes::from_static(b"access unit"),
			)
			.with_keyframe(index == 0)],
		)
		.unwrap();
		tokio::time::advance(std::time::Duration::from_millis(10)).await;
	}
	group.unwrap().finish().unwrap();
	let _track = track.finish().unwrap();

	let mut shown = Vec::new();
	while let Some(frame) = consumer.next_frame().await.unwrap() {
		let index = u64::try_from(frame.timestamp.as_micros().unwrap()).unwrap() / 33_333;
		shown.push((index, consumer.arrival()));
	}
	(shown, landed)
}

/// A decoder holding more access units than the queue keeps drops the oldest
/// arrivals, so their pictures report none rather than a guess.
#[tokio::test(start_paused = true)]
async fn arrivals_are_bounded() {
	const FRAMES: u64 = ARRIVALS as u64 + 8;
	let (broadcast, track) = live_track();
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::HOLDING_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let mut group = None;
	let frames: Vec<_> = (0..FRAMES)
		.map(|index| {
			moq_mux::container::Frame::new(
				Timestamp::from_micros(index * 33_333).unwrap(),
				Bytes::from_static(b"access unit"),
			)
			.with_keyframe(index == 0)
		})
		.collect();
	wire.write(&mut moq_mux::container::Writer::new(&track, &mut group), &frames)
		.unwrap();
	group.unwrap().finish().unwrap();
	let _track = track.finish().unwrap();

	let mut sourced = Vec::new();
	while consumer.next_frame().await.unwrap().is_some() {
		assert!(consumer.reader().arrivals.len() <= ARRIVALS);
		sourced.push(consumer.arrival().is_some());
	}
	let mut expected = vec![false; FRAMES as usize - ARRIVALS];
	expected.extend(vec![true; ARRIVALS]);
	assert_eq!(sourced, expected);
}

/// A declared end drains the decoder, so the stopped encoder's last picture
/// comes out ahead of the end while the publisher is still paused, rather
/// than when the fresh encoder's first picture pushes it through.
#[tokio::test]
async fn an_end_drains_the_pictures_before_it() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);
	let picture = |micros: u64, payload: &'static [u8]| {
		moq_mux::container::Frame::new(Timestamp::from_micros(micros).unwrap(), Bytes::from_static(payload))
			.with_keyframe(true)
			.with_duration(Some(Timestamp::from_micros(33_333).unwrap()))
	};
	producer.write(picture(100_000, b"old access unit")).unwrap();
	producer.cut(None).unwrap();
	producer.discontinuity().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let mut reads = Vec::new();
	let mut read = async |consumer: &mut Consumer| {
		reads.push(match consumer.read().await.unwrap() {
			Some(Read::Frame(frame)) => format!("frame {}", frame.timestamp.as_micros().unwrap()),
			Some(Read::Gap { timestamp, duration }) => {
				format!("gap {}+{}", timestamp.as_micros().unwrap(), duration.as_micros())
			}
			Some(Read::End { end }) => format!("end {}", end.as_micros().unwrap()),
			None => "none".to_string(),
		});
	};
	// Nothing follows the end yet.
	read(&mut consumer).await;
	read(&mut consumer).await;

	producer.write(picture(200_000, b"new access unit")).unwrap();
	let _finished = producer.finish().unwrap();
	read(&mut consumer).await;
	read(&mut consumer).await;
	// The cut ended the group whole at the content's end, where the discontinuity marker starts.
	assert_eq!(reads, ["frame 100000", "end 133333", "frame 200000", "none"]);
}

/// Every read until the track is done, as text: a codec error is one read too.
async fn read_all(consumer: &mut Consumer) -> Vec<String> {
	let mut reads = Vec::new();
	loop {
		reads.push(match consumer.read().await {
			Ok(Some(Read::Frame(frame))) => format!("frame {}", frame.timestamp.as_micros().unwrap()),
			Ok(Some(Read::Gap { timestamp, .. })) => format!("gap {}", timestamp.as_micros().unwrap()),
			Ok(Some(Read::End { end })) => format!("end {}", end.as_micros().unwrap()),
			Ok(None) => return reads,
			Err(_) => "error".to_string(),
		});
	}
}

/// A drain that fails at an end still delivers the pictures it readied ahead
/// of the end, and the end itself, after reporting the error.
#[tokio::test]
async fn a_failed_drain_keeps_its_end() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);
	let picture = |micros: u64| {
		moq_mux::container::Frame::new(
			Timestamp::from_micros(micros).unwrap(),
			Bytes::from_static(b"access unit"),
		)
		.with_keyframe(true)
		.with_duration(Some(Timestamp::from_micros(33_333).unwrap()))
	};
	producer.write(picture(100_000)).unwrap();
	producer.cut(None).unwrap();
	producer.discontinuity().unwrap();
	producer.write(picture(200_000)).unwrap();
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::FAILING_FLUSH_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	assert_eq!(
		read_all(&mut consumer).await,
		["error", "frame 100000", "end 133333", "error", "frame 200000"]
	);
}

/// A drain that fails at a gap still delivers the gap after the pictures it
/// readied, and still trims the leading pictures of the recovery group.
#[tokio::test(start_paused = true)]
async fn a_failed_drain_keeps_its_gap_and_recovery() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::FAILING_FLUSH_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();
	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let write = |stamps: &[u64]| {
		let mut group = None;
		let frames: Vec<_> = stamps
			.iter()
			.enumerate()
			.map(|(index, stamp)| {
				moq_mux::container::Frame::new(
					Timestamp::from_micros(*stamp).unwrap(),
					Bytes::from_static(b"access unit"),
				)
				.with_keyframe(index == 0)
			})
			.collect();
		wire.write(&mut moq_mux::container::Writer::new(&track, &mut group), &frames)
			.unwrap();
		group.unwrap().finish().unwrap();
	};
	write(&[1000, 1100]);
	let first = consumer.next_frame().await.unwrap().unwrap();
	assert_eq!(first.timestamp.as_micros().unwrap(), 1000);

	consumer.reader().track.set_delay(Delay::default());
	write(&[2000]);
	write(&[3000, 2800, 2900, 3100]);
	assert!(consumer.read().await.is_err(), "the drain did not fail");
	// A codec error leaves the subscription reading, and its priority adjustable.
	consumer.set_priority(-20);
	assert_eq!(track.subscription().map(|sub| sub.ranges[0].priority), Some(-20));
	let _track = track.finish().unwrap();
	let reads = read_all(&mut consumer).await;
	assert_eq!(
		reads[..2],
		["frame 1100", "gap 1100"],
		"the drained picture, then its gap: {reads:?}"
	);
	assert_eq!(
		reads[2..],
		["frame 3000", "error", "frame 3100"],
		"recovery trims the leading pictures: {reads:?}"
	);
}

/// A read dropped while a threaded flush is in flight loses nothing: the
/// next read finishes that same flush rather than issuing another into a
/// poisoned sink, and only then reports the end.
#[tokio::test]
async fn a_cancelled_read_resumes_the_flush_in_flight() {
	probe::prepare_blocking_flush();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let _finished = producer.finish().unwrap();

	let catalog = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut consumer = Consumer::new(
		&subscriber,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BLOCKING_FLUSH_NAME.into()),
				..Config::new()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let mut read = Box::pin(consumer.next_frame());
	let entered = async {
		tokio::select! {
			_result = &mut read => panic!("flush returned before cancellation"),
			_ = probe::flush_entered() => {}
		}
	};
	if kio::clock::timeout(std::time::Duration::from_secs(1), entered)
		.await
		.is_err()
	{
		probe::release_flush();
		panic!("flush never reached the codec thread");
	}
	drop(read);
	probe::release_flush();

	assert!(
		consumer.next_frame().await.unwrap().is_none(),
		"the cancelled read's flush was not resumed"
	);
	assert!(consumer.next_frame().await.unwrap().is_none());
}

/// VAAPI returns its buffered tail before the consumer reports track end.
#[cfg(all(target_os = "linux", feature = "vaapi", feature = "openh264"))]
#[tokio::test]
async fn the_track_ending_drains_the_decoder() {
	const FRAMES: u64 = 5;
	let config = EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let catalog = config.probe().await.expect("probe the software encoder");

	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = broadcast.consume();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);

	let mut encoder = Encoder::new(&config).unwrap();
	let rgba = vec![0x80u8; 320 * 240 * 4];
	// When each access unit was written, bracketing when it landed.
	let mut written = Vec::new();
	for index in 0..FRAMES {
		if index == 0 {
			encoder.cut().unwrap();
		}
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(320, 240)).unwrap();
		let frame = crate::Frame::new(moq_net::Timestamp::from_micros(index * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			let before = Instant::now();
			producer
				.write(moq_mux::container::Frame::new(encoded.timestamp, encoded.payload).with_keyframe(index == 0))
				.unwrap();
			written.push((before, Instant::now()));
		}
	}
	let _finished = producer.finish().unwrap();

	let decode = Options {
		decoder: Config {
			backend: Backend::Named("vaapi".into()),
			..Config::new()
		},
		..Options::new()
	};
	// The hardware gate: no libva, no render node, or no H.264 decode
	// entrypoint and the named backend refuses to open.
	let Ok(mut consumer) = Consumer::new(&subscriber, &catalog, "video", decode).await else {
		return;
	};

	let mut timestamps = Vec::new();
	let mut arrivals = Vec::new();
	while let Some(frame) = consumer.next_frame().await.unwrap() {
		timestamps.push(frame.timestamp.as_micros().unwrap());
		arrivals.push(consumer.arrival().expect("the picture kept its arrival"));
	}
	let expected: Vec<u128> = (0..FRAMES as u128).map(|index| index * 33_333).collect();
	assert_eq!(timestamps, expected, "the track ended before the stream did");
	for (index, (arrived, (before, after))) in arrivals.iter().zip(&written).enumerate() {
		assert!(
			before <= arrived && arrived <= after,
			"picture {index} reports another access unit's arrival"
		);
	}

	// The end stays the end: the drain runs once, so a caller that keeps
	// reading past it does not get the tail a second time.
	assert!(consumer.next_frame().await.unwrap().is_none());
}

/// One frame per second.
const SECOND: u64 = 1_000_000;

fn catalog() -> VideoConfig {
	VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	})
}

fn live_track() -> (moq_net::broadcast::Producer, moq_net::track::Producer) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	(broadcast, track)
}

/// The first request already states the min delay: a latest start waits for the live edge
/// with its subscription open, before the container could update it.
#[tokio::test]
async fn the_first_subscription_states_the_min_delay() {
	let (broadcast, mut track) = live_track();
	let delay = Delay {
		min: Some(std::time::Duration::from_millis(300)),
		max: Some(std::time::Duration::from_millis(500)),
	};
	let consume = broadcast.consume();
	let catalog = catalog();
	let mut open = Box::pin(Consumer::new(
		&consume,
		&catalog,
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::IMMEDIATE_NAME.into()),
				..Config::new()
			},
			start: Start::Latest,
			delay,
			..Options::new()
		},
	));
	// The open waits for the live edge with its subscription open, so the first aggregate
	// the publisher sees is the request itself.
	let first = tokio::select! {
		opened = &mut open => panic!("the open finished with no live edge (ok: {})", opened.is_ok()),
		first = track.subscription_changed() => first.unwrap(),
	};
	assert_eq!(
		first.map(|sub| sub.ranges),
		Some(vec![
			moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_millis(300)),
				max: delay.max,
			})
			.with_priority(hang::catalog::PRIORITY.video)
		])
	);
}

/// A device that cannot decode the stream refuses the rendition, so a caller
/// can pick another one, the same as for a codec this build lacks.
#[tokio::test]
async fn a_device_refusal_is_an_unsupported_config() {
	let (broadcast, _track) = live_track();
	let result = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::REFUSING_NAME.into()),
				..Config::new()
			},
			..Options::new()
		},
	)
	.await;
	match result {
		Err(Error::UnsupportedConfig(reason)) => assert!(reason.contains("cannot decode"), "{reason}"),
		Err(other) => panic!("expected UnsupportedConfig, got {other:?}"),
		Ok(_) => panic!("the consumer opened a decoder its device refused"),
	}
}

/// A decoder that refuses an access unit never returns its picture, so a later
/// access unit at the same timestamp reports its own arrival, not the refused one's.
#[tokio::test(start_paused = true)]
async fn a_refused_access_unit_does_not_lend_its_arrival() {
	let (broadcast, track) = live_track();
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::IMMEDIATE_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	// A group's first frame is its keyframe, and a decoder that refused one drops the
	// deltas behind it, so each access unit opens a group of its own.
	let mut landed = Vec::new();
	for (sequence, payload) in [probe::CORRUPT, b"access unit".as_slice()].into_iter().enumerate() {
		landed.push(Instant::now());
		let mut group = None;
		wire.write(
			&mut moq_mux::container::Writer::new(&track, &mut group),
			// Group starts strictly increase, so each access unit presents a second later.
			&[moq_mux::container::Frame::new(
				Timestamp::from_micros(sequence as u64 * SECOND).unwrap(),
				Bytes::from_static(payload),
			)
			.with_keyframe(true)],
		)
		.unwrap();
		group.unwrap().finish().unwrap();
		tokio::time::advance(std::time::Duration::from_millis(10)).await;
	}
	let _track = track.finish().unwrap();

	let Err(err) = consumer.next_frame().await else {
		panic!("the refused access unit did not fail the read");
	};
	assert!(err.to_string().contains("corrupt"), "unexpected error: {err}");
	consumer
		.next_frame()
		.await
		.unwrap()
		.expect("the next access unit decodes");
	assert_eq!(consumer.arrival(), Some(landed[1]));
	assert_eq!(consumer.reader().arrivals.len(), 0, "nothing stays queued");
}

/// An access unit that fails still hands over the picture that came due before it, with its
/// own arrival, on the read after the error rather than once a later one decodes.
#[tokio::test(start_paused = true)]
async fn a_failed_access_unit_delivers_the_pictures_before_it() {
	let (broadcast, track) = live_track();
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::BUFFERED_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let landed = Instant::now();
	for (sequence, payload) in [b"access unit".as_slice(), probe::CORRUPT].into_iter().enumerate() {
		let mut group = None;
		wire.write(
			&mut moq_mux::container::Writer::new(&track, &mut group),
			&[moq_mux::container::Frame::new(
				Timestamp::from_micros(sequence as u64 * SECOND).unwrap(),
				Bytes::from_static(payload),
			)
			.with_keyframe(true)],
		)
		.unwrap();
		group.unwrap().finish().unwrap();
		tokio::time::advance(std::time::Duration::from_millis(10)).await;
	}

	assert!(consumer.next_frame().await.is_err(), "the corrupt access unit decoded");
	// The track is still live and holds nothing more to decode.
	let mut read = Box::pin(consumer.next_frame());
	let std::task::Poll::Ready(frame) = futures::poll!(read.as_mut()) else {
		panic!("the picture waits for another access unit");
	};
	drop(read);
	assert_eq!(frame.unwrap().unwrap().timestamp.as_micros().unwrap(), 0);
	assert_eq!(consumer.arrival(), Some(landed));
}

/// A timestamp two access units share, both still held by the decoder, matches either
/// of them, so the picture reports none rather than a guess.
#[tokio::test(start_paused = true)]
async fn a_repeated_timestamp_reports_no_arrival() {
	let (broadcast, track) = live_track();
	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog(),
		"video",
		Options {
			decoder: Config {
				backend: Backend::Named(probe::HOLDING_NAME.into()),
				..Config::new()
			},
			delay: Delay {
				max: Some(std::time::Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		},
	)
	.await
	.unwrap();

	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let mut group = None;
	for keyframe in [true, false] {
		wire.write(
			&mut moq_mux::container::Writer::new(&track, &mut group),
			&[
				moq_mux::container::Frame::new(Timestamp::ZERO, Bytes::from_static(b"access unit"))
					.with_keyframe(keyframe),
			],
		)
		.unwrap();
		tokio::time::advance(std::time::Duration::from_millis(10)).await;
	}
	group.unwrap().finish().unwrap();
	let _track = track.finish().unwrap();

	let mut shown = 0;
	while consumer.next_frame().await.unwrap().is_some() {
		assert_eq!(consumer.arrival(), None, "picture {shown} guessed an arrival");
		shown += 1;
	}
	assert!(shown > 0, "the decoder returned no picture");
}

#[tokio::test(start_paused = true)]
async fn video_arrivals_move_the_shared_clock() {
	let (broadcast, track) = live_track();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	let mut config = catalog();
	config.framerate = Some(15.0);
	let mut options = Options::new();
	options.decoder.backend = Backend::Named(probe::IMMEDIATE_NAME.into());
	options.delay.max = Some(Duration::from_secs(2));
	let mut consumer = Consumer::new(&broadcast.consume(), &config, "video", options)
		.await
		.unwrap();
	let clock = moq_mux::sync::Producer::new(Duration::ZERO);
	let role = clock.track(moq_mux::container::Kind::Video);
	let schedule = clock.consume();
	assert_eq!(consumer.delay(), Duration::from_millis(100));
	// Ten seconds paced, then 400 ms flushes. Each access unit is 100 ms apart
	// on the media timeline, regardless of the catalog's nominal frame rate.
	for index in 0..200 {
		let elapsed = if index < 100 {
			100
		} else if index % 4 == 0 {
			400
		} else {
			0
		};
		tokio::time::advance(Duration::from_millis(elapsed)).await;
		let timestamp = Timestamp::from_micros(index * 100_000).unwrap();
		producer
			.write(moq_mux::container::Frame::new(timestamp, Bytes::from_static(b"picture")).with_keyframe(index == 0))
			.unwrap();
		let frame = consumer.next_frame().await.unwrap().unwrap();
		role.received(frame.timestamp, consumer.arrival().unwrap());
		role.set_delay(moq_mux::sync::Delay {
			network: consumer.delay(),
			extra: Duration::ZERO,
		});
		if index == 99 {
			assert_eq!(schedule.delay(), Duration::from_millis(67));
		}
	}
	assert!(schedule.delay() >= Duration::from_millis(300), "{:?}", schedule.delay());
	let held = consumer.delay();
	assert!(futures::poll!(Box::pin(consumer.read())).is_pending());
	consumer.set_max_delay(Duration::from_secs(1));
	assert_eq!(consumer.delay(), held);
}

#[tokio::test(start_paused = true)]
async fn video_delay_floors_and_retention() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _track = broadcast
		.create_track(
			"video",
			hang::container::track_info(hang::catalog::PRIORITY.video).with_max_age(Duration::from_millis(500)),
		)
		.unwrap();
	let mut config = catalog();
	config.framerate = Some(2.0);
	config.jitter = Some(Duration::from_millis(150));
	let mut options = Options::new();
	options.decoder.backend = Backend::Named(probe::IMMEDIATE_NAME.into());
	let subscriber = broadcast.consume();
	for (min, estimate, expected) in [(0, true, 150), (200, true, 200), (40, false, 40)] {
		options.delay.min = Some(Duration::from_millis(min));
		options.estimate = estimate;
		let consumer = Consumer::new(&subscriber, &config, "video", options.clone())
			.await
			.unwrap();
		assert_eq!(consumer.delay(), Duration::from_millis(expected));
	}
	options.delay.min = Some(Duration::from_millis(501));
	assert!(Consumer::new(&subscriber, &config, "video", options).await.is_err());
}

mod history;
