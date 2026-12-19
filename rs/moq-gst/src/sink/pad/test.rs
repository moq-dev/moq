use super::*;
use std::time::Duration;

/// Local producers, no network: a broadcast plus its catalog, exactly what the element holds.
fn producers() -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::test::catalog(&mut broadcast);
	(broadcast, catalog)
}

fn h264_caps() -> gst::Caps {
	gst::Caps::builder("video/x-h264")
		.field("stream-format", "byte-stream")
		.field("alignment", "au")
		.build()
}

fn opaque_caps() -> gst::Caps {
	gst::Caps::builder("application/octet-stream").build()
}

fn producer_options<'a>(caps: &'a gst::Caps, requested: Option<&'a str>) -> ProducerOptions<'a> {
	let options = ProducerOptions::new(caps);
	match requested {
		Some(track) => options.with_track(track),
		None => options,
	}
}

fn time_segment() -> gst::Segment {
	let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
	segment.set_start(gst::ClockTime::ZERO);
	segment.upcast()
}

fn time_segment_at(start_ms: u64, base_ms: u64) -> gst::Segment {
	let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
	segment.set_start(gst::ClockTime::from_mseconds(start_ms));
	segment.set_base(gst::ClockTime::from_mseconds(base_ms));
	segment.upcast()
}

// A supported caps builds a producer; finalize is attempt-once.
#[test]
fn supported_caps_builds_a_producer() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), None));
	assert!(!pad.is_failed());
	assert!(pad.finalize().unwrap(), "a producer was built");
	assert!(!pad.finalize().unwrap(), "second finalize is a no-op");
}

/// An Opus packet stamped just before the segment starts publishes inside it once its pre-skip
/// moves it onto hang's timeline, so it places the run rather than anchoring it on arrival, and
/// the next one's placement holds. Its reference timestamp describes its own PTS, which every
/// pad's running time shares, so the run's zero lands by that, not by the pre-skip.
#[tokio::test(start_paused = true)]
async fn an_opus_run_is_placed_on_its_published_timestamp() {
	gst::init().unwrap();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut pad = Pad::new();
	pad.reserve(&catalog, super::super::wall::Wall::new(&catalog), &Names::default());
	// A mono OpusHead with a 312-sample (6.5 ms) pre-skip.
	let mut head = b"OpusHead".to_vec();
	head.extend([1, 1]);
	head.extend(312u16.to_le_bytes());
	head.extend(48_000u32.to_le_bytes());
	head.extend([0, 0, 0]);
	let caps = opus_caps(1, None, Some(gst::Buffer::from_slice(head)));
	pad.observe_caps(&broadcast, &catalog, producer_options(&caps, Some("audio")));
	pad.observe_segment(time_segment_at(1_000, 0));

	let sample = super::super::wall::Sample {
		running: Some(gst::ClockTime::ZERO),
		wall: kio::clock::wall(),
	};
	// The first packet's own PTS, 3 ms before the segment, was captured a second ago.
	let captured = kio::clock::wall() - Duration::from_secs(1);
	for micros in [997_000, 1_017_000] {
		let mut buffer = gst::Buffer::from_slice([0xf8]);
		let b = buffer.get_mut().unwrap();
		b.set_pts(gst::ClockTime::from_useconds(micros));
		gst::ReferenceTimestampMeta::add(
			b,
			&gst::Caps::builder("timestamp/x-unix").build(),
			gst::ClockTime::from_nseconds(
				(captured + Duration::from_micros(micros - 997_000))
					.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH)
					.as_nanos() as u64,
			),
			None,
		);
		let pts = pad.timeline_pts(&buffer).unwrap();
		pad.place_wall(&buffer, pts, sample).unwrap();
		let pushed = pad.push_buffer(Bytes::from_static(&[0xf8]), pts, None, None);
		assert_eq!(pushed, Ok(PushOutcome::Published), "the packet at {micros} µs");
	}
	let zero = catalog.clock().wall_clock(moq_net::Timestamp::ZERO).unwrap();
	let expected = captured + Duration::from_millis(3);
	let error = zero.saturating_duration_since(expected) + expected.saturating_duration_since(zero);
	assert!(
		error < Duration::from_micros(1),
		"running-time zero landed {error:?} off"
	);
}

/// A run on a catalog whose clock was fixed before it, as by `Config::with_clock`, shifts its
/// running times onto that clock: a buffer lands where its reference timestamp says.
#[tokio::test(start_paused = true)]
async fn a_fixed_clock_is_shifted_onto() {
	gst::init().unwrap();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = moq_mux::catalog::Config::default().with_clock(moq_mux::Clock::new());
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut pad = Pad::new();
	pad.reserve(&catalog, super::super::wall::Wall::new(&catalog), &Names::default());
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")));
	pad.observe_segment(time_segment());

	// Captured a second ago, at running time 3 s.
	let captured = kio::clock::wall() - Duration::from_secs(1);
	let mut buffer = gst::Buffer::from_slice(h264_keyframe_au());
	let b = buffer.get_mut().unwrap();
	b.set_pts(gst::ClockTime::from_seconds(3));
	gst::ReferenceTimestampMeta::add(
		b,
		&gst::Caps::builder("timestamp/x-unix").build(),
		gst::ClockTime::from_nseconds(
			captured
				.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH)
				.as_nanos() as u64,
		),
		None,
	);
	let sample = super::super::wall::Sample {
		running: None,
		wall: kio::clock::wall(),
	};
	pad.place_wall(&buffer, buffer.pts(), sample).unwrap();
	let mut consumer = moq_mux::container::Consumer::new(
		futures::executor::block_on(broadcast.consume().track("camera").unwrap().subscribe(None)).unwrap(),
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);
	let pushed = pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::from_seconds(3)), None, None);
	assert_eq!(pushed, Ok(PushOutcome::Published));

	let std::task::Poll::Ready(Ok(Some(moq_mux::container::Read::Frame { frame, .. }))) =
		consumer.poll_read(&kio::Waiter::noop())
	else {
		panic!("published media frame")
	};
	let wall = catalog.clock().wall_clock(frame.timestamp).unwrap();
	// Within the microsecond the catalog clock counts in.
	let error = wall.saturating_duration_since(captured) + captured.saturating_duration_since(wall);
	assert!(error < Duration::from_micros(1), "landed {error:?} from its capture");
}

// A named pad reserves that track instead of the generated one, and the catalog advertises the same
// name (the rendition resolves off the SPS, so it needs one AU).
#[test]
fn an_explicit_name_reaches_the_broadcast_and_the_catalog() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	assert_eq!(
		pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")),),
		CapsOutcome::Active("camera".to_string()),
		"the reserved name is the requested one"
	);
	pad.observe_segment(time_segment());
	pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();

	let snapshot = catalog.snapshot();
	let renditions: Vec<String> = snapshot.video.renditions.keys().map(|name| name.to_string()).collect();
	assert_eq!(renditions, ["camera"], "the catalog advertises the explicit name");
}

// Without a name the generated one is kept, and it is reported so the element can publish it.
#[test]
fn a_generated_name_is_reported_too() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	assert_eq!(
		pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), None)),
		CapsOutcome::Active("0.avc3".to_string())
	);
}

// A name another pad already holds invalidates only the second pad: the broadcast, the catalog and
// the first pad's producer survive.
#[test]
fn a_colliding_name_invalidates_only_that_pad() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut first = Pad::new();
	let mut second = Pad::new();
	assert_eq!(
		first.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")),),
		CapsOutcome::Active("camera".to_string())
	);
	assert_eq!(
		second.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")),),
		CapsOutcome::Failed("the track camera already exists".to_string()),
		"the duplicate reservation is rejected"
	);
	assert!(second.is_failed(), "the collision fails the second pad");
	assert!(!first.is_failed(), "the first pad keeps its producer");
	assert!(first.finalize().unwrap(), "the first producer is still live");
}

/// Caps the importer does not configure from keep the track live, so a reader subscribed before
/// the renegotiation reads on into the new caps rather than seeing the track end.
#[tokio::test]
async fn renegotiation_keeps_an_established_reader() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")));
	pad.observe_segment(time_segment());
	let mut subscriber = broadcast
		.consume()
		.track("camera")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	for ms in [0, 40] {
		let pushed = pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::from_mseconds(ms)), None, None);
		assert_eq!(pushed, Ok(PushOutcome::Published));
	}

	let renegotiated = gst::Caps::builder("video/x-h264")
		.field("stream-format", "byte-stream")
		.field("alignment", "au")
		.field("width", 1280i32)
		.build();
	assert_eq!(
		pad.observe_caps(&broadcast, &catalog, producer_options(&renegotiated, Some("camera"))),
		CapsOutcome::Unchanged
	);
	let pushed = pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::from_mseconds(80)), None, None);
	assert_eq!(pushed, Ok(PushOutcome::Published));

	// The reader may skip to the latest group, but never sees the track end before the new caps.
	loop {
		let group = subscriber.recv_group().await.unwrap().expect("the track continues");
		let start = moq_net::Timestamp::new(group.start, group.timescale().unwrap()).unwrap();
		if start.as_millis().unwrap() == 80 {
			break;
		}
	}
}

/// A new codec config is new content: the old track ends on its name, and the replacement takes a
/// fresh one rather than reusing it.
#[tokio::test]
async fn a_new_codec_config_takes_a_fresh_name() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")));
	pad.observe_segment(time_segment());
	let mut subscriber = broadcast
		.consume()
		.track("camera")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let pushed = pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None);
	assert_eq!(pushed, Ok(PushOutcome::Published));

	let vp8 = gst::Caps::builder("video/x-vp8").build();
	assert_eq!(
		pad.observe_caps(&broadcast, &catalog, producer_options(&vp8, Some("camera"))),
		CapsOutcome::Active("camera/1".to_string())
	);
	assert_eq!(subscriber.recv_group().await.unwrap().expect("a group").start, 0);
	assert!(subscriber.recv_group().await.unwrap().is_none(), "the old track ended");
}

/// A run never publishes a name it ended again, whoever asks for it next: each replacement mints
/// the next free name.
#[test]
fn an_ended_name_is_never_published_again() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let names = Names::default();
	let publish = || {
		let mut pad = Pad::new();
		pad.reserve(&catalog, super::super::wall::Wall::new(&catalog), &names);
		let outcome = pad.observe_caps(&broadcast, &catalog, producer_options(&opaque_caps(), Some("levels")));
		assert!(pad.finalize().unwrap());
		outcome
	};

	assert_eq!(publish(), CapsOutcome::Active("levels".to_string()));
	assert_eq!(publish(), CapsOutcome::Active("levels/1".to_string()));
	assert_eq!(publish(), CapsOutcome::Active("levels/2".to_string()));
}

/// A fresh name skips one another pad publishes, rather than colliding with it.
#[test]
fn a_fresh_name_skips_a_live_one() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let names = Names::default();
	let publish = |name| {
		let mut pad = Pad::new();
		pad.reserve(&catalog, super::super::wall::Wall::new(&catalog), &names);
		let outcome = pad.observe_caps(&broadcast, &catalog, producer_options(&opaque_caps(), Some(name)));
		(pad, outcome)
	};

	let (mut levels, _) = publish("levels");
	let (_live, outcome) = publish("levels/1");
	assert_eq!(outcome, CapsOutcome::Active("levels/1".to_string()));
	assert!(levels.finalize().unwrap());
	let (_again, outcome) = publish("levels");
	assert_eq!(outcome, CapsOutcome::Active("levels/2".to_string()));
}

// AAC carries its config in caps; without codec_data the producer cannot be built.
#[test]
fn aac_without_codec_data_fails_the_pad() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let caps = gst::Caps::builder("audio/mpeg")
		.field("mpegversion", 4i32)
		.field("stream-format", "raw")
		.build();
	pad.observe_caps(&broadcast, &catalog, producer_options(&caps, None));
	assert!(pad.is_failed(), "AAC without codec_data fails the pad");
}

// Opus caps must carry channels/rate; a missing field fails the pad rather than silently defaulting
// to stereo/48k (which would misadvertise the stream).
#[test]
fn opus_caps_without_channels_fails_the_pad() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let caps = gst::Caps::builder("audio/x-opus").field("rate", 48_000i32).build();
	pad.observe_caps(&broadcast, &catalog, producer_options(&caps, None));
	assert!(pad.is_failed(), "Opus without channels fails the pad");
}

fn opus_mapping(family: u8, streams: u8, coupled: u8, table: &[u8]) -> moq_mux::codec::opus::Mapping {
	moq_mux::codec::opus::Mapping::new(moq_mux::codec::opus::mapping::Config {
		family,
		streams,
		coupled,
		table,
	})
	.unwrap()
}

fn opus_caps(channels: i32, mapping: Option<(i32, i32, i32, gst::Array)>, head: Option<gst::Buffer>) -> gst::Caps {
	let mut builder = gst::Caps::builder("audio/x-opus")
		.field("rate", 48_000i32)
		.field("channels", channels);
	if let Some((family, streams, coupled, table)) = mapping {
		builder = builder
			.field("channel-mapping-family", family)
			.field("stream-count", streams)
			.field("coupled-count", coupled)
			.field("channel-mapping", table);
	}
	if let Some(head) = head {
		builder = builder.field("streamheader", gst::Array::new([head]));
	}
	builder.build()
}

/// The buffer that brings a group to 100 ms closes it, timed by the packet itself whether or not
/// the buffer states its duration.
#[tokio::test(start_paused = true)]
async fn audio_groups_carry_one_hundred_milliseconds() {
	gst::init().unwrap();
	for (duration, expected) in [
		(Some(gst::ClockTime::from_useconds(2_500)), [40, 40, 10]),
		(None, [40, 40, 10]),
	] {
		let (broadcast, catalog) = producers();
		let consumer = broadcast.consume();
		let mut pad = Pad::new();
		pad.observe_caps(
			&broadcast,
			&catalog,
			producer_options(&opus_caps(1, None, None), Some("audio")),
		);
		pad.observe_segment(time_segment());
		let mut track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(Duration::from_secs(1)),
					},
				)
				.with_order(moq_net::track::Order::Ascending)]),
			)
			.await
			.unwrap();
		for index in 0..90 {
			assert_eq!(
				pad.push_buffer(
					Bytes::from_static(&[0x80, 0xff, 0xfe]),
					Some(gst::ClockTime::from_useconds(100_000 + index * 2_500)),
					duration,
					None
				)
				.unwrap(),
				PushOutcome::Published
			);
		}
		pad.finalize().unwrap();
		for expected in expected {
			let mut group = track.recv_group().await.unwrap().unwrap();
			let mut count = 0;
			while group.read_frame().await.unwrap().is_some() {
				count += 1;
			}
			assert_eq!(count, expected, "{duration:?}");
		}
		assert!(track.recv_group().await.unwrap().is_none());
	}
}

fn published_opus(
	catalog: &moq_mux::catalog::Producer,
	track: &str,
) -> (hang::catalog::AudioConfig, moq_mux::codec::opus::Config) {
	let audio = catalog.snapshot().audio.renditions.get(track).unwrap().clone();
	let description = audio.description.clone().expect("opus description");
	let parsed = moq_mux::codec::opus::Config::parse(&mut description.as_ref()).unwrap();
	(audio, parsed)
}

// Six channels with no mapping is not a guessable layout. The pad refuses it.
#[test]
fn surround_opus_without_a_mapping_fails_the_pad() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let outcome = pad.observe_caps(&broadcast, &catalog, producer_options(&opus_caps(6, None, None), None));
	assert!(
		matches!(outcome, CapsOutcome::Failed(ref reason) if reason.contains("omit")),
		"missing mapping fields are refused, got {outcome:?}"
	);
	assert!(pad.is_failed());
}

// The published head is the table the caps named, not the Vorbis layout a channel count would imply.
#[test]
fn surround_opus_publishes_the_mapping_its_caps_name() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let table = gst::Array::new([0i32, 1, 2, 3, 4, 5]);
	let outcome = pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opus_caps(6, Some((1, 6, 0, table)), None), Some("discrete")),
	);
	assert!(matches!(outcome, CapsOutcome::Active(_)), "{outcome:?}");

	let (audio, head) = published_opus(&catalog, "discrete");
	assert_eq!(audio.channel_count, 6);
	let mapping = head.mapping.expect("family 1 mapping");
	assert_eq!(mapping.family(), 1);
	assert_eq!((mapping.streams(), mapping.coupled()), (6, 0));
	assert_eq!(mapping.table(), &[0, 1, 2, 3, 4, 5]);

	let decoder = moq_audio::decode::Decoder::new(&audio, &moq_audio::decode::Config::new()).unwrap();
	assert_eq!(decoder.layout().channels(), 6);
}

// A header and fields that disagree would publish one layout and decode another.
#[test]
fn surround_opus_refuses_a_mapping_that_contradicts_the_header() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let vorbis = opus_mapping(1, 4, 2, &[0, 4, 1, 2, 3, 5]);
	let mut config = moq_mux::codec::opus::Config::new(48_000, 6);
	config.mapping = Some(vorbis);
	let head = gst::Buffer::from_slice(config.encode().unwrap());
	// The header is 5.1 (4 streams, 2 coupled). The fields claim six mono streams.
	let table = gst::Array::new([0i32, 1, 2, 3, 4, 5]);
	let outcome = pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opus_caps(6, Some((1, 6, 0, table)), Some(head)), None),
	);
	assert!(
		matches!(outcome, CapsOutcome::Failed(ref reason) if reason.contains("contradict")),
		"a mapping that disagrees with the OpusHead is refused, got {outcome:?}"
	);
}

// RFC 7845: a later minor version may append fields. The head still publishes, byte for byte.
#[test]
fn opus_head_with_a_newer_minor_version_publishes_unchanged() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let mut bytes = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap().to_vec();
	bytes[8] = 2;
	bytes.extend_from_slice(&[0xAA, 0xBB]);
	let head = gst::Buffer::from_slice(bytes.clone());
	let outcome = pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opus_caps(2, None, Some(head)), Some("extended")),
	);
	assert!(matches!(outcome, CapsOutcome::Active(_)), "{outcome:?}");
	let (audio, _) = published_opus(&catalog, "extended");
	assert_eq!(audio.description.as_deref(), Some(bytes.as_slice()));
}

/// `opusenc` 5.1 caps, plus the packets it produced.
fn opusenc_surround() -> (gst::Caps, Vec<Bytes>) {
	let (caps, buffers) = opusenc(
		"audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=6,channel-mask=(bitmask)0x3f",
		"20",
	);
	let packets = buffers
		.iter()
		.map(|buffer| Bytes::copy_from_slice(buffer.map_readable().expect("map opus packet").as_slice()))
		.collect();
	(caps, packets)
}

/// Three 20 ms buffers of `raw` through `opusenc frame-size=<frame_size>`: its caps, plus the
/// packets it produced.
fn opusenc(raw: &str, frame_size: &str) -> (gst::Caps, Vec<gst::Buffer>) {
	use gst::prelude::*;
	use std::sync::{Arc, Mutex};

	let pipeline = gst::parse::launch(&format!(
		"audiotestsrc num-buffers=3 samplesperbuffer=960 ! {raw} ! opusenc name=enc frame-size={frame_size} ! fakesink"
	))
	.expect("opusenc pipeline")
	.downcast::<gst::Pipeline>()
	.expect("pipeline");
	let src = pipeline
		.by_name("enc")
		.expect("opusenc")
		.static_pad("src")
		.expect("opusenc src");

	let caps = Arc::new(Mutex::new(None));
	let packets = Arc::new(Mutex::new(Vec::new()));
	let caps_probe = caps.clone();
	let packets_probe = packets.clone();
	src.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
		if caps_probe.lock().unwrap().is_none() {
			*caps_probe.lock().unwrap() = pad.current_caps();
		}
		if let Some(buffer) = info.buffer() {
			packets_probe.lock().unwrap().push(buffer.copy());
		}
		gst::PadProbeReturn::Ok
	})
	.expect("probe");

	pipeline.set_state(gst::State::Playing).expect("play");
	let msg = pipeline.bus().expect("bus").timed_pop_filtered(
		gst::ClockTime::from_seconds(5),
		&[gst::MessageType::Eos, gst::MessageType::Error],
	);
	let _ = pipeline.set_state(gst::State::Null);
	let Some(msg) = msg else {
		panic!("opusenc pipeline timed out");
	};
	if let gst::MessageView::Error(err) = msg.view() {
		panic!("opusenc pipeline: {} ({:?})", err.error(), err.debug());
	}
	assert_eq!(
		msg.type_(),
		gst::MessageType::Eos,
		"opusenc pipeline ended on {:?}",
		msg.type_()
	);

	let caps = caps.lock().unwrap().clone().expect("opusenc caps");
	let packets = packets.lock().unwrap().clone();
	assert!(!packets.is_empty(), "opusenc produced no packets");
	(caps, packets)
}

/// opusenc stamps each packet where its first kept sample plays, saturating at zero, and clips
/// the pre-skip; restoring hang's timeline lays its packets back to back from zero, both when
/// the pre-skip fits in the first packet and when it clips several whole.
#[test]
fn opusenc_packets_land_back_to_back_on_hang_timeline() {
	gst::init().unwrap();
	for (frame_size, micros) in [("20", 20_000), ("2.5", 2_500)] {
		let (caps, buffers) = opusenc("audio/x-raw,rate=48000,channels=1", frame_size);
		let config = opus_catalog(caps.structure(0).unwrap()).unwrap();
		let mut pre_skip = PreSkip::new(&config).unwrap().expect("opusenc sets a pre-skip");
		assert!(buffers[0].meta::<gst_audio::AudioClippingMeta>().is_some());
		for (index, buffer) in buffers.iter().enumerate() {
			assert_eq!(
				pre_skip.pts(buffer).unwrap(),
				Some(gst::ClockTime::from_useconds(index as u64 * micros)),
				"packet {index} of {frame_size} ms, stamped {:?}",
				buffer.pts()
			);
		}

		// Clipping past the pre-skip (a seek, an edit) lands the packet earlier instead, so its
		// kept samples still play at its PTS, and refuses to reach before zero.
		let clip = pre_skip.total + 48;
		for (pts, expected) in [(10_000, Some(9_000)), (500, None)] {
			let mut buffer = gst::Buffer::from_slice([0xf8]);
			let buffer_mut = buffer.get_mut().unwrap();
			buffer_mut.set_pts(gst::ClockTime::from_useconds(pts));
			gst_audio::AudioClippingMeta::add(
				buffer_mut,
				gst::format::Default::from_u64(clip),
				gst::format::Default::ZERO,
			);
			let restored = pre_skip.pts(&buffer).ok().flatten();
			assert_eq!(
				restored,
				expected.map(gst::ClockTime::from_useconds),
				"clip {clip} at {pts}us"
			);
		}
	}
}

// The regression: a real 5.1 opusenc stream publishes the family 1 head its caps
// carry, and moq-audio decodes that head to six channels.
#[test]
fn opusenc_surround_publishes_a_family_1_head_that_decodes_to_six_channels() {
	gst::init().unwrap();
	let (caps, packets) = opusenc_surround();
	let structure = caps.structure(0).expect("structure");
	assert_eq!(structure.get::<i32>("channels").unwrap(), 6);
	assert_eq!(structure.get::<i32>("channel-mapping-family").unwrap(), 1);

	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let outcome = pad.observe_caps(&broadcast, &catalog, producer_options(&caps, Some("surround")));
	assert!(matches!(outcome, CapsOutcome::Active(_)), "{outcome:?}");

	let (audio, head) = published_opus(&catalog, "surround");
	let headers: gst::Array = structure.get("streamheader").expect("streamheader");
	let buffer: gst::Buffer = headers.first().unwrap().get().unwrap();
	let map = buffer.map_readable().unwrap();
	assert_eq!(
		audio.description.as_deref(),
		Some(map.as_slice()),
		"the published OpusHead is the caps streamheader, not a synthesized one"
	);
	let mapping = head.mapping.expect("family 1");
	assert_eq!(mapping.family(), 1);
	assert_eq!(audio.channel_count, 6);
	assert_eq!(mapping.table().len(), 6);

	pad.observe_segment(time_segment());
	for (index, packet) in packets.iter().enumerate() {
		assert_eq!(
			pad.push_buffer(
				packet.clone(),
				Some(gst::ClockTime::from_mseconds(20 * index as u64)),
				None,
				None,
			)
			.unwrap(),
			PushOutcome::Published
		);
	}

	let mut decoder = moq_audio::decode::Decoder::new(&audio, &moq_audio::decode::Config::new()).unwrap();
	assert_eq!(decoder.layout().channels(), 6);
	let mut decoded_samples = false;
	for packet in &packets {
		decoder.decode(packet).expect("decode the published opus packet");
		while let Some(decoded) = decoder.receive().expect("receive the decoded opus packet") {
			assert_eq!(decoded.samples.len() % 6, 0);
			decoded_samples |= !decoded.samples.is_empty();
		}
	}
	assert!(decoded_samples, "the 5.1 packets decoded to silence");
}

// A pad with caps but no TIME segment drops buffers and reports the missing timeline exactly once,
// so the element surfaces it on the bus instead of dropping every frame in silence.
#[test]
fn no_time_segment_reports_once() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), None));
	// No observe_segment: the pad stays in NoSegment.
	assert_eq!(
		pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
			.unwrap(),
		PushOutcome::NoSegment,
		"first no-segment buffer is reported"
	);
	assert_eq!(
		pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
			.unwrap(),
		PushOutcome::Dropped,
		"subsequent no-segment buffers are not re-reported"
	);
}

// An opaque track nobody can name is unfindable: it is absent from the catalog by design, so a
// generated name would publish bytes no consumer could ask for.
#[test]
fn an_opaque_pad_requires_a_name() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	assert_eq!(
		pad.observe_caps(&broadcast, &catalog, producer_options(&opaque_caps(), None)),
		CapsOutcome::Failed("an opaque data pad requires a track name".to_string())
	);
	assert!(
		pad.is_failed(),
		"an unnamed opaque pad fails instead of generating a name"
	);
}

// MSF defines no packaging for raw bytes, so the opaque track is not advertised. The media pad's
// rendition still resolves, which also shows the opaque pad never reserved a catalog slot: an
// unresolved reservation would hold the snapshot back.
#[test]
fn an_opaque_pad_stays_out_of_the_catalog() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut video = Pad::new();
	let mut data = Pad::new();
	video.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("camera")));
	data.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opaque_caps(), Some("audiolevels")),
	);
	assert!(!data.is_failed());
	video.observe_segment(time_segment());
	video
		.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();

	let snapshot = catalog.snapshot();
	let renditions: Vec<String> = snapshot.video.renditions.keys().map(|name| name.to_string()).collect();
	assert_eq!(renditions, ["camera"], "only the media pad is advertised");
}

// The data-track contract: bytes out untouched, one buffer per group, stamped with the PTS the TIME
// segment maps.
#[tokio::test]
async fn an_opaque_pad_ignores_the_media_container_and_publishes_raw_bytes() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	// Select LOC deliberately: opaque pads must still publish the original bytes.
	assert_eq!(
		pad.observe_caps(
			&broadcast,
			&catalog,
			ProducerOptions::new(&opaque_caps())
				.with_container(hang::catalog::Container::Loc)
				.with_track("audiolevels"),
		),
		CapsOutcome::Active("audiolevels".to_string())
	);
	pad.observe_segment(time_segment());
	// Opens with a zero byte and carries a non-UTF-8 one: nothing here may be reinterpreted.
	pad.push_buffer(
		Bytes::from_static(b"\x00\xffLEVELS"),
		Some(gst::ClockTime::from_mseconds(40)),
		None,
		None,
	)
	.unwrap();
	pad.push_buffer(
		Bytes::from_static(b"second"),
		Some(gst::ClockTime::from_mseconds(80)),
		None,
		None,
	)
	.unwrap();

	let mut subscriber = broadcast
		.consume()
		.track("audiolevels")
		.expect("the opaque track is published")
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: Some(std::time::Duration::from_secs(1)),
					max: Some(std::time::Duration::from_secs(1)),
				},
			)]),
		)
		.await
		.expect("subscribe to the opaque track")
		.ordered();

	let mut group = subscriber.next_group().await.unwrap().expect("a first group");
	let frame = group.read_frame().await.unwrap().expect("a frame in the first group");
	assert_eq!(
		frame.payload.as_ref(),
		b"\x00\xffLEVELS",
		"the payload goes out untouched"
	);
	assert_eq!(
		std::time::Duration::try_from(frame.timestamp).unwrap().as_micros(),
		40_000,
		"the frame carries the PTS mapped through the segment"
	);
	assert!(
		group.read_frame().await.unwrap().is_none(),
		"one buffer produces one group with one frame"
	);

	let mut group = subscriber.next_group().await.unwrap().expect("a second group");
	let frame = group.read_frame().await.unwrap().expect("a frame in the second group");
	assert_eq!(frame.payload.as_ref(), b"second");
	assert_eq!(
		std::time::Duration::try_from(frame.timestamp).unwrap().as_micros(),
		80_000
	);
}

#[tokio::test(start_paused = true)]
async fn a_loc_media_pad_reaches_the_wire_and_the_catalog() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	assert_eq!(
		pad.observe_caps(
			&broadcast,
			&catalog,
			ProducerOptions::new(&h264_caps())
				.with_container(hang::catalog::Container::Loc)
				.with_track("camera"),
		),
		CapsOutcome::Active("camera".to_string())
	);
	pad.observe_segment(time_segment());
	pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();

	let config = catalog.snapshot().video.renditions.get("camera").cloned().unwrap();
	assert_eq!(config.container, hang::catalog::Container::Loc);
	let subscriber = broadcast
		.consume()
		.track("camera")
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut media = moq_mux::container::Consumer::new(
		subscriber,
		moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Data),
	);
	let frame = kio::clock::timeout(std::time::Duration::from_secs(1), media.read())
		.await
		.expect("LOC media read timed out")
		.unwrap();
	assert!(frame.is_some());
}

// The opaque track declares microseconds so the PTS maps 1:1, and a short explicit max age: the
// media helper uses 30s for a segmented egress reading history, which a data track never is.
#[tokio::test]
async fn an_opaque_track_declares_micros_and_a_short_max_age() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opaque_caps(), Some("audiolevels")),
	);

	let subscriber = broadcast
		.consume()
		.track("audiolevels")
		.expect("the opaque track is published")
		.subscribe(None)
		.await
		.expect("subscribe to the opaque track");
	assert_eq!(subscriber.info().timescale, Some(moq_net::Timescale::MICRO));
	assert_eq!(
		subscriber.info().max_age,
		Some(std::time::Duration::from_secs(5)),
		"an opaque track declares a short max age"
	);
}

// A buffer with no PTS uses the pipeline's current running time, preserving the data and the media
// timeline's epoch.
#[tokio::test]
async fn an_opaque_pad_stamps_a_buffer_without_pts_with_current_running_time() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opaque_caps(), Some("audiolevels")),
	);
	pad.observe_segment(time_segment());
	pad.push_buffer(
		Bytes::from_static(b"no pts"),
		None,
		None,
		Some(gst::ClockTime::from_mseconds(25)),
	)
	.unwrap();
	assert!(!pad.is_failed(), "a missing PTS uses the supplied running time");

	let mut subscriber = broadcast
		.consume()
		.track("audiolevels")
		.expect("the opaque track is published")
		.subscribe(None)
		.await
		.expect("subscribe to the opaque track")
		.ordered();
	let mut group = subscriber.next_group().await.unwrap().expect("a group");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	assert_eq!(frame.payload.as_ref(), b"no pts", "the unstamped buffer was published");
	assert_eq!(
		std::time::Duration::try_from(frame.timestamp).unwrap().as_micros(),
		25_000
	);
}

#[test]
fn an_unstamped_opaque_buffer_requires_a_current_running_time() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&opaque_caps(), Some("audiolevels")),
	);
	pad.observe_segment(time_segment());

	assert!(
		pad.push_buffer(Bytes::from_static(b"no timestamp"), None, None, None)
			.is_err(),
		"the caller gets a hard error instead of a silent drop"
	);
}

// A failed pad drops further buffers (and never panics) instead of writing them.
// An unsupported media type fails the pad rather than the session.
#[test]
fn failed_pad_drops_buffers() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(
		&broadcast,
		&catalog,
		producer_options(&gst::Caps::builder("video/x-raw").build(), None),
	);
	assert!(pad.is_failed());
	pad.observe_segment(time_segment());
	pad.push_buffer(Bytes::from_static(b"x"), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();
}

// An H.265 camera whose SPS VUI zeroes the colour fields on 4:2:0 (`matrix_coeffs` 0, which
// ITU-T H.265 E.3.1 forbids there; a Viewtron IP-PTZ-440 sends it) still resolves its rendition
// instead of failing the pad with "h265: failed to parse SPS NAL unit".
#[test]
fn h265_with_zeroed_vui_colour_resolves_the_rendition() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	let caps = gst::Caps::builder("video/x-h265")
		.field("stream-format", "byte-stream")
		.field("alignment", "au")
		.build();
	pad.observe_caps(&broadcast, &catalog, producer_options(&caps, Some("camera")));
	pad.observe_segment(time_segment());
	let vps: &[u8] = &[
		0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
		0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
	];
	let sps: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
		0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x8a, 0xad, 0x3b, 0xa2, 0x4b, 0xb9, 0x08, 0x00, 0x00, 0x03,
		0x00, 0x20, 0x05, 0x26, 0x5c, 0x00, 0x33, 0x7f, 0x98, 0x01,
	];
	let pps: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
	let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa];
	let mut au = Vec::new();
	for nal in [vps, sps, pps, idr] {
		au.extend_from_slice(&[0, 0, 0, 1]);
		au.extend_from_slice(nal);
	}
	let outcome = pad
		.push_buffer(Bytes::from(au), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();
	assert_eq!(outcome, PushOutcome::Published);
	assert!(!pad.is_failed());
	let config = catalog.snapshot().video.renditions.get("camera").cloned().unwrap();
	assert_eq!((config.coded_width, config.coded_height), (Some(1920), Some(1080)));
}

// A real IDR AU emits a frame to the published track (not just a rendition off the SPS).
#[tokio::test]
async fn frame_through_h264_emits_a_frame() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), None));
	pad.observe_segment(time_segment());
	pad.push_buffer(h264_keyframe_au(), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();

	let snapshot = catalog.snapshot();
	let track = snapshot.video.renditions.keys().next().expect("a video rendition");
	let mut subscriber = broadcast
		.consume()
		.track(track)
		.expect("the rendition track is published")
		.subscribe(None)
		.await
		.expect("subscribe to the rendition track");
	assert!(
		subscriber.largest().await.is_some(),
		"the IDR AU emitted a frame to the track"
	);
}

// Running time is shared, so two pads keep their A/V offset through real segments.
#[test]
fn two_pads_keep_av_aligned_through_real_segments() {
	gst::init().unwrap();
	let mut video = Pad::new();
	let mut audio = Pad::new();
	video.observe_segment(time_segment());
	audio.observe_segment(time_segment());
	assert_eq!(video.frame_timestamp(Some(gst::ClockTime::from_mseconds(7))), Ok(7_000));
	assert_eq!(audio.frame_timestamp(Some(gst::ClockTime::from_mseconds(5))), Ok(5_000));
}

// A pad with no SEGMENT drops buffers (NoSegment), distinct from an invalidated timeline.
#[test]
fn pad_without_segment_drops_buffers() {
	let pad = Pad::new();
	assert_eq!(pad.state, PadState::NoSegment);
	assert!(pad.frame_timestamp(Some(gst::ClockTime::from_mseconds(5))).is_err());
}

// A moved media start stays continuous as long as the running-time base advances.
#[test]
fn moved_start_with_advancing_base_stays_continuous() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(0, 0));
	assert_eq!(pad.state, PadState::Active);
	pad.observe_segment(time_segment_at(30_000, 5_000));
	assert_eq!(pad.state, PadState::Active);
}

// A new SEGMENT with the same base/rate but a moved `start` must refresh the cached segment, since
// `SegmentInfo` (the dedup key) omits `start` and the PTS -> running-time mapping depends on it.
#[test]
fn moved_start_with_equal_base_refreshes_timestamp_mapping() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(0, 5_000));
	pad.observe_segment(time_segment_at(3_000, 5_000));
	assert_eq!(
		pad.frame_timestamp(Some(gst::ClockTime::from_mseconds(6_000))),
		Ok(8_000_000)
	);
}

// A buffer before the segment start yields a negative running time: drop it, never clamp to zero.
#[test]
fn frame_before_segment_start_is_dropped_not_clamped() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(10_000, 0));
	assert!(pad.frame_timestamp(Some(gst::ClockTime::from_mseconds(5_000))).is_err());
	assert_eq!(
		pad.frame_timestamp(Some(gst::ClockTime::from_mseconds(12_000))),
		Ok(2_000_000)
	);
}

// A discontinuity invalidates the pad (drops), and the next valid SEGMENT re-anchors it to Active.
#[test]
fn invalid_segment_drops_then_a_valid_one_recovers() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(0, 5_000));
	assert_eq!(pad.state, PadState::Active);

	pad.observe_segment(time_segment_at(0, 0));
	assert_eq!(pad.state, PadState::Invalid, "a rewinding base is discontinuous");

	pad.observe_segment(time_segment_at(0, 10_000));
	assert_eq!(pad.state, PadState::Active, "a valid SEGMENT re-anchors");
}

// observe_segment runs on every buffer, so a sticky rewound segment is re-observed repeatedly. Once
// it has invalidated the pad, re-seeing the SAME segment must keep it Invalid (not flap back to
// Active); only a genuinely new, valid SEGMENT recovers it.
#[test]
fn invalidated_pad_stays_invalid_on_a_resent_segment() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(0, 5_000));
	assert_eq!(pad.state, PadState::Active);

	pad.observe_segment(time_segment_at(0, 0));
	assert_eq!(pad.state, PadState::Invalid);

	// The same rewound segment, as the next buffer would carry it, must not recover the pad.
	pad.observe_segment(time_segment_at(0, 0));
	assert_eq!(pad.state, PadState::Invalid, "a re-sent rewound segment keeps dropping");
	assert!(pad.frame_timestamp(Some(gst::ClockTime::ZERO)).is_err());
}

// FLUSH re-anchors to NoSegment, so a rewinding post-flush segment is accepted fresh, not rejected.
#[test]
fn flush_reanchors_so_a_rewinding_segment_recovers() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment_at(0, 5_000));
	assert_eq!(pad.state, PadState::Active);

	pad.flush();
	assert_eq!(pad.state, PadState::NoSegment, "flush re-anchors to NoSegment");

	pad.observe_segment(time_segment_at(0, 0));
	assert_eq!(pad.state, PadState::Active, "post-flush rewinding segment is accepted");
	assert_eq!(pad.frame_timestamp(Some(gst::ClockTime::ZERO)), Ok(0));
}

// FLUSH is not EOS: the producer survives a flush; only the timeline re-anchors.
#[test]
fn flush_keeps_the_producer() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), None));
	pad.observe_segment(time_segment());

	pad.flush();
	assert_eq!(pad.state, PadState::NoSegment, "the timeline re-anchored");
	assert!(pad.finalize().unwrap(), "flush keeps the producer");
}

// Flushing a pad that never saw CAPS is a no-op, not a panic.
#[test]
fn flush_before_caps_is_a_noop() {
	let mut pad = Pad::new();
	pad.flush();
	assert!(!pad.is_failed());
	assert!(!pad.finalize().unwrap(), "no producer to finalize");
}

fn text_caps() -> gst::Caps {
	gst::Caps::builder("text/x-raw").field("format", "utf8").build()
}

// A subtitle pad declares a complete rendition up front, since nothing about a cue track is
// detected from the payload.
#[test]
fn text_caps_declares_a_subtitle_rendition() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&text_caps(), None));
	assert!(!pad.is_failed());

	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.text.renditions.iter().next().expect("a text rendition");
	assert!(name.ends_with(".vtt"), "unexpected track name: {name}");
	assert_eq!(config.format, hang::catalog::TextFormat::Vtt);
	// Not `Caption`: a demuxed text track carries no evidence that it transcribes non-speech audio.
	assert_eq!(config.role, hang::catalog::TextRole::Subtitle);
}

// Dropping the pad retires the rendition, so a failed or finished subtitle track stops being
// advertised instead of pointing at a producer that is gone.
#[test]
fn failed_text_pad_retires_its_rendition() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&text_caps(), None));
	pad.observe_segment(time_segment());
	assert_eq!(catalog.snapshot().text.renditions.len(), 1);

	// Invalid UTF-8 fails the pad, which finalizes and drops the producer.
	pad.push_buffer(
		Bytes::from_static(&[0xff, 0xfe]),
		Some(gst::ClockTime::ZERO),
		Some(gst::ClockTime::from_seconds(1)),
		None,
	)
	.unwrap();
	assert!(pad.is_failed());
	assert!(
		catalog.snapshot().text.renditions.is_empty(),
		"failed pad left a phantom rendition"
	);
}

// Cue spacing is not a buffering requirement. Publishing it as `jitter` would inflate every
// consumer's shared playback buffer, so toggling captions on would re-anchor audio and video.
#[test]
fn text_rendition_declares_no_jitter() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&text_caps(), None));
	pad.observe_segment(time_segment());

	// Two cues 500ms apart: the estimator's minimum-gap heuristic would report 500ms here.
	for (start_ms, dur_ms) in [(0u64, 400u64), (500, 400)] {
		pad.push_buffer(
			Bytes::from_static(b"hello"),
			Some(gst::ClockTime::from_mseconds(start_ms)),
			Some(gst::ClockTime::from_mseconds(dur_ms)),
			None,
		)
		.unwrap();
	}
	assert!(!pad.is_failed());

	let snapshot = catalog.snapshot();
	let config = snapshot.text.renditions.values().next().expect("a text rendition");
	assert_eq!(config.jitter, None, "cue spacing leaked into the catalog as jitter");
}

// A cue with no duration has no end, so it would pin on screen forever: drop it instead.
#[test]
fn text_cue_without_duration_is_dropped() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&text_caps(), None));
	pad.observe_segment(time_segment());
	pad.push_buffer(Bytes::from_static(b"hello"), Some(gst::ClockTime::ZERO), None, None)
		.unwrap();
	assert!(!pad.is_failed(), "a durationless cue drops the buffer, not the pad");
}

#[test]
fn vtt_timestamps_are_hms() {
	assert_eq!(format_timestamp(0), "00:00:00.000");
	assert_eq!(format_timestamp(1_500_000), "00:00:01.500");
	assert_eq!(format_timestamp(3_661_042_000), "01:01:01.042");
}

// Cue text is arbitrary demuxer output: markup characters must not open a WebVTT tag, and a
// blank line must not truncate the cue at the first paragraph break.
#[test]
fn cue_text_is_escaped() {
	assert_eq!(escape_cue("<i>hi</i>"), "&lt;i&gt;hi&lt;/i&gt;");
	assert_eq!(escape_cue("Tom & Jerry"), "Tom &amp; Jerry");
	// `&` is escaped first, so the ampersand it introduces isn't escaped again.
	assert_eq!(escape_cue("a & <b"), "a &amp; &lt;b");
	assert_eq!(escape_cue("first\n\nsecond"), "first\nsecond");
	// An arrow in the text would otherwise read as another cue's timing.
	assert!(!escape_cue("00:01 --> 00:02").contains("-->"));
	// Nothing but whitespace leaves no cue to publish.
	assert_eq!(escape_cue(" \n\n \n"), "");
}

// All decode-order frames, including B-frames, emit: frame_timestamp must not gate on PTS monotonicity.
#[test]
fn bframes_in_decode_order_all_emit() {
	gst::init().unwrap();
	let mut pad = Pad::new();
	pad.observe_segment(time_segment());
	let decode_order_pts_ms = [0u64, 160, 40, 80, 120];
	let emitted = decode_order_pts_ms
		.into_iter()
		.filter(|&ms| pad.frame_timestamp(Some(gst::ClockTime::from_mseconds(ms))).is_ok())
		.count();
	assert_eq!(emitted, 5, "all five decode-order frames must emit (got {emitted})");
}

#[test]
fn video_start_drops_deltas_until_the_first_keyframe() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("video")));
	pad.observe_segment(time_segment());
	let delta = Bytes::from_static(&[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]);
	let push = |pad: &mut Pad, data: Bytes, pts: u64| {
		pad.push_buffer(data, Some(gst::ClockTime::from_mseconds(pts)), None, None)
			.unwrap()
	};
	assert_eq!(push(&mut pad, delta.clone(), 0), PushOutcome::Dropped);
	assert!(!pad.is_failed());
	assert_eq!(push(&mut pad, delta.clone(), 33), PushOutcome::Dropped);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 66), PushOutcome::Published);
	assert_eq!(push(&mut pad, delta, 100), PushOutcome::Published);
}

#[test]
fn video_rewind_drops_deltas_until_a_keyframe_clears_the_live_edge() {
	gst::init().unwrap();
	let delta = Bytes::from_static(&[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]);
	for rewind in [delta.clone(), h264_keyframe_au()] {
		let (broadcast, catalog) = producers();
		let mut pad = Pad::new();
		pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("video")));
		pad.observe_segment(time_segment());
		let push = |pad: &mut Pad, data: Bytes, pts: u64| {
			pad.push_buffer(data, Some(gst::ClockTime::from_mseconds(pts)), None, None)
				.unwrap()
		};
		assert_eq!(push(&mut pad, h264_keyframe_au(), 1000), PushOutcome::Published);
		assert_eq!(push(&mut pad, delta.clone(), 1033), PushOutcome::Published);
		assert_eq!(push(&mut pad, h264_keyframe_au(), 1100), PushOutcome::Published);
		assert_eq!(push(&mut pad, delta.clone(), 1133), PushOutcome::Published);
		// Below the previous group's start, so not a reordered frame the producer tolerates.
		assert_eq!(push(&mut pad, rewind, 16), PushOutcome::Dropped);
		assert!(!pad.is_failed());
		assert_eq!(push(&mut pad, delta.clone(), 1166), PushOutcome::Dropped);
		assert_eq!(push(&mut pad, h264_keyframe_au(), 1066), PushOutcome::Dropped);
		assert_eq!(push(&mut pad, h264_keyframe_au(), 1200), PushOutcome::Published);
		assert_eq!(push(&mut pad, delta.clone(), 1233), PushOutcome::Published);
	}
}

// A pause resumes mid-GOP: the break closed the group, so deltas drop until the next keyframe
// instead of invalidating the pad.
#[test]
fn video_pause_drops_deltas_until_the_next_keyframe() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("video")));
	pad.observe_segment(time_segment());
	let delta = Bytes::from_static(&[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]);
	let push = |pad: &mut Pad, data: Bytes, pts: u64| {
		pad.push_buffer(data, Some(gst::ClockTime::from_mseconds(pts)), None, None)
			.unwrap()
	};
	assert_eq!(push(&mut pad, h264_keyframe_au(), 0), PushOutcome::Published);
	assert_eq!(push(&mut pad, delta.clone(), 33), PushOutcome::Published);
	pad.discontinuity();
	assert_eq!(push(&mut pad, delta.clone(), 66), PushOutcome::Dropped);
	assert_eq!(push(&mut pad, delta.clone(), 100), PushOutcome::Dropped);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 133), PushOutcome::Published);
	assert_eq!(push(&mut pad, delta, 166), PushOutcome::Published);
}

// A header-only buffer after a break publishes no frame, so no group opens and the deltas that
// follow must still drop rather than invalidate the pad.
#[test]
fn video_header_only_buffer_keeps_waiting_for_the_keyframe() {
	gst::init().unwrap();
	let (broadcast, catalog) = producers();
	let mut pad = Pad::new();
	pad.observe_caps(&broadcast, &catalog, producer_options(&h264_caps(), Some("video")));
	pad.observe_segment(time_segment());
	// The SPS and PPS of the keyframe AU, without its IDR slice.
	let keyframe = h264_keyframe_au();
	let headers = keyframe.slice(..keyframe.len() - 9);
	let delta = Bytes::from_static(&[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]);
	let push = |pad: &mut Pad, data: Bytes, pts: u64| {
		pad.push_buffer(data, Some(gst::ClockTime::from_mseconds(pts)), None, None)
			.unwrap()
	};
	assert_eq!(push(&mut pad, keyframe.clone(), 0), PushOutcome::Published);
	pad.discontinuity();
	assert_eq!(push(&mut pad, headers, 33), PushOutcome::Published);
	assert_eq!(push(&mut pad, delta.clone(), 66), PushOutcome::Dropped);
	assert_eq!(push(&mut pad, keyframe, 100), PushOutcome::Published);
	assert_eq!(push(&mut pad, delta, 133), PushOutcome::Published);
}
