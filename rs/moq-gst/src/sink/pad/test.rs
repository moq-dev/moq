use super::*;
use std::str::FromStr;
use std::time::Duration;

const H264: &str = "video/x-h264,stream-format=byte-stream,alignment=au";
const OPAQUE: &str = "application/octet-stream";
const TEXT: &str = "text/x-raw,format=utf8";

/// An H.264 delta slice.
static DELTA: Bytes = Bytes::from_static(&[0, 0, 0, 1, 0x61, 0xe0, 0x12, 0x34]);

fn caps(caps: &str) -> gst::Caps {
	gst::init().unwrap();
	gst::Caps::from_str(caps).unwrap()
}

fn ms(ms: u64) -> Option<gst::ClockTime> {
	Some(gst::ClockTime::from_mseconds(ms))
}

fn segment(start_ms: u64, base_ms: u64) -> gst::Segment {
	gst::init().unwrap();
	let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
	segment.set_start(gst::ClockTime::from_mseconds(start_ms));
	segment.set_base(gst::ClockTime::from_mseconds(base_ms));
	segment.upcast()
}

fn push(pad: &mut Pad, data: Bytes, at: u64) -> PushOutcome {
	pad.push_buffer(data, ms(at), None, None).unwrap()
}

fn active(track: &str) -> CapsOutcome {
	CapsOutcome::Active(track.to_string())
}

/// What the element holds, with no network: a broadcast, its catalog, and the names it handed out.
struct Rig {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	names: Names,
}

impl Rig {
	fn new() -> Self {
		gst::init().unwrap();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::test::catalog(&mut broadcast);
		Self::over(broadcast, catalog)
	}

	/// A rig whose catalog keeps the runtime's own clock.
	fn with_config(config: moq_mux::catalog::Config) -> Self {
		gst::init().unwrap();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		Self::over(broadcast, catalog)
	}

	fn over(broadcast: moq_net::broadcast::Producer, catalog: moq_mux::catalog::Producer) -> Self {
		Self {
			broadcast,
			catalog,
			names: Names::default(),
		}
	}

	/// A pad sharing the run's names and wall clock, before any caps.
	fn reserve(&self) -> Pad {
		let mut pad = Pad::new();
		pad.reserve(&self.catalog, super::super::wall::Wall::new(&self.catalog), &self.names);
		pad
	}

	fn observe(&self, pad: &mut Pad, caps: &gst::Caps, track: Option<&str>) -> CapsOutcome {
		let options = ProducerOptions::new(caps);
		let options = match track {
			Some(track) => options.with_track(track),
			None => options,
		};
		pad.observe_caps(&self.broadcast, &self.catalog, options)
	}

	/// A pad publishing `caps` on `track`, on a timeline starting at zero.
	fn publish(&self, caps: &gst::Caps, track: &str) -> Pad {
		let mut pad = Pad::new();
		assert_eq!(self.observe(&mut pad, caps, Some(track)), active(track));
		pad.observe_segment(segment(0, 0));
		pad
	}

	async fn subscribe(&self, track: &str) -> moq_net::track::Subscriber {
		// Live from a second back, so a reader that arrives late still sees every group.
		let live = moq_net::track::Range::from(moq_net::track::Start::Live {
			min: None,
			max: Some(Duration::from_secs(1)),
		})
		.with_order(moq_net::track::Order::Ascending);
		let options = moq_net::track::Subscription::default().with_ranges([live]);
		let track = self.broadcast.consume().track(track).unwrap();
		track.subscribe(options).await.unwrap()
	}

	fn opus(&self, track: &str) -> (hang::catalog::AudioConfig, moq_mux::codec::opus::Config) {
		let audio = self.catalog.snapshot().audio.renditions.get(track).unwrap().clone();
		let description = audio.description.clone().expect("opus description");
		let parsed = moq_mux::codec::opus::Config::parse(&mut description.as_ref()).unwrap();
		(audio, parsed)
	}
}

/// A buffer at `pts`, captured at `wall`.
fn captured(data: Bytes, pts: gst::ClockTime, wall: kio::clock::Wall) -> gst::Buffer {
	let mut buffer = gst::Buffer::from_slice(data);
	let b = buffer.get_mut().unwrap();
	b.set_pts(pts);
	let unix = wall.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
	gst::ReferenceTimestampMeta::add(
		b,
		&gst::Caps::builder("timestamp/x-unix").build(),
		gst::ClockTime::from_nseconds(unix.as_nanos() as u64),
		None,
	);
	buffer
}

/// Assert `wall` is `expected`, within the microsecond the catalog clock counts in.
fn assert_lands(wall: kio::clock::Wall, expected: kio::clock::Wall) {
	let error = wall.saturating_duration_since(expected) + expected.saturating_duration_since(wall);
	assert!(error < Duration::from_micros(1), "landed {error:?} off");
}

/// An Opus packet stamped just before the segment starts publishes inside it once its pre-skip
/// moves it onto hang's timeline, so it places the run rather than anchoring it on arrival, and
/// the next one's placement holds. Its reference timestamp describes its own PTS, which every
/// pad's running time shares, so the run's zero lands by that, not by the pre-skip.
#[tokio::test(start_paused = true)]
async fn an_opus_run_is_placed_on_its_published_timestamp() {
	let rig = Rig::with_config(Default::default());
	let mut pad = rig.reserve();
	// A 312-sample (6.5 ms) pre-skip.
	let head = moq_mux::codec::opus::Config::new(48_000, 1).with_pre_skip(312);
	let caps = opus_caps(1, None, Some(&head.encode().unwrap()));
	assert_eq!(rig.observe(&mut pad, &caps, Some("audio")), active("audio"));
	pad.observe_segment(segment(1_000, 0));

	let sample = super::super::wall::Sample {
		running: Some(gst::ClockTime::ZERO),
		wall: kio::clock::wall(),
	};
	// The first packet's own PTS, 3 ms before the segment, was captured a second ago.
	let first = kio::clock::wall() - Duration::from_secs(1);
	for micros in [997_000, 1_017_000] {
		let at = first + Duration::from_micros(micros - 997_000);
		let packet = Bytes::from_static(&[0xf8]);
		let buffer = captured(packet.clone(), gst::ClockTime::from_useconds(micros), at);
		let pts = pad.timeline_pts(&buffer).unwrap();
		pad.place_wall(&buffer, pts, sample).unwrap();
		let pushed = pad.push_buffer(packet, pts, None, None);
		assert_eq!(pushed, Ok(PushOutcome::Published), "the packet at {micros} µs");
	}
	let zero = rig.catalog.clock().wall_clock(moq_net::Timestamp::ZERO).unwrap();
	assert_lands(zero, first + Duration::from_millis(3));
}

/// A run on a catalog whose clock was fixed before it, as by `Config::with_clock`, shifts its
/// running times onto that clock: a buffer lands where its reference timestamp says.
#[tokio::test(start_paused = true)]
async fn a_fixed_clock_is_shifted_onto() {
	let rig = Rig::with_config(moq_mux::catalog::Config::default().with_clock(moq_mux::Clock::new()));
	let mut pad = rig.reserve();
	assert_eq!(rig.observe(&mut pad, &caps(H264), Some("camera")), active("camera"));
	pad.observe_segment(segment(0, 0));

	// Captured a second ago, at running time 3 s.
	let at = kio::clock::wall() - Duration::from_secs(1);
	let buffer = captured(h264_keyframe_au(), gst::ClockTime::from_seconds(3), at);
	let sample = super::super::wall::Sample {
		running: None,
		wall: kio::clock::wall(),
	};
	pad.place_wall(&buffer, buffer.pts(), sample).unwrap();
	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let mut consumer = moq_mux::container::Consumer::new(rig.subscribe("camera").await, wire);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 3_000), PushOutcome::Published);

	let std::task::Poll::Ready(Ok(Some(moq_mux::container::Read::Frame { frame, .. }))) =
		consumer.poll_read(&kio::Waiter::noop())
	else {
		panic!("published media frame")
	};
	assert_lands(rig.catalog.clock().wall_clock(frame.timestamp).unwrap(), at);
}

// Each pad reports the name it reserved, requested or generated, or its own reason for failing.
// A failure costs only that pad: it drops what follows, and the sibling's producer survives.
#[test]
fn caps_reserve_a_track_or_fail_only_their_own_pad() {
	gst::init().unwrap();
	// The header is 5.1 (4 streams, 2 coupled). The fields claim six mono streams.
	let mut head = moq_mux::codec::opus::Config::new(48_000, 6);
	head.mapping = Some(opus_mapping(1, 4, 2, &[0, 4, 1, 2, 3, 5]));
	let contradicted = opus_caps(6, Some((1, 6, 0, &[0, 1, 2, 3, 4, 5])), Some(&head.encode().unwrap()));

	let unnamed = "an opaque data pad requires a track name";
	for (offered, requested, expected) in [
		(caps(H264), Some("camera"), Ok("camera")),
		(caps(H264), None, Ok("0.avc3")),
		(caps(OPAQUE), Some("levels"), Ok("levels")),
		(caps(H264), Some("taken"), Err("the track taken already exists")),
		// Opaque data is absent from the catalog, so nobody could find a generated name.
		(caps(OPAQUE), None, Err(unnamed)),
		(caps("video/x-raw"), None, Err("")),
		// The config and layout of these are never guessed.
		(caps("audio/mpeg,mpegversion=4,stream-format=raw"), None, Err("")),
		(caps("audio/x-opus,rate=48000"), None, Err("")),
		(opus_caps(6, None, None), None, Err("omit")),
		(contradicted, None, Err("contradict")),
	] {
		let rig = Rig::new();
		let mut sibling = rig.publish(&caps(H264), "taken");
		let mut pad = Pad::new();
		let outcome = rig.observe(&mut pad, &offered, requested);
		match expected {
			Ok(track) => {
				assert_eq!(outcome, active(track), "{offered}");
				assert!(!pad.is_failed());
				assert!(pad.finalize().unwrap(), "a producer was built");
				assert!(!pad.finalize().unwrap(), "second finalize is a no-op");
			}
			Err(reason) => {
				let CapsOutcome::Failed(failure) = outcome else {
					panic!("{offered} must be refused, got {outcome:?}")
				};
				assert!(failure.contains(reason), "{offered}: {failure}");
				assert!(pad.is_failed());
				pad.observe_segment(segment(0, 0));
				assert_eq!(push(&mut pad, Bytes::from_static(b"x"), 0), PushOutcome::Dropped);
			}
		}
		assert!(!sibling.is_failed());
		assert!(sibling.finalize().unwrap(), "the sibling's producer is still live");
	}
}

/// Caps the importer does not configure from keep the track live, so a reader subscribed before
/// the renegotiation reads on into the new caps. A new codec config is new content: the old track
/// ends on its name, and the replacement takes a fresh one.
#[tokio::test]
async fn renegotiation_keeps_the_track_until_the_codec_changes() {
	let rig = Rig::new();
	let mut pad = rig.publish(&caps(H264), "camera");
	let mut subscriber = rig.subscribe("camera").await;
	for at in [0, 40] {
		assert_eq!(push(&mut pad, h264_keyframe_au(), at), PushOutcome::Published);
	}

	let wider = caps(&format!("{H264},width=1280"));
	assert_eq!(rig.observe(&mut pad, &wider, Some("camera")), CapsOutcome::Unchanged);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 80), PushOutcome::Published);

	let vp8 = caps("video/x-vp8");
	assert_eq!(rig.observe(&mut pad, &vp8, Some("camera")), active("camera/1"));
	let mut last = None;
	while let Some(group) = subscriber.recv_group().await.unwrap() {
		let start = moq_net::Timestamp::new(group.start, group.timescale().unwrap()).unwrap();
		last = Some(start.as_millis().unwrap());
	}
	assert_eq!(last, Some(80), "the old track ended after the renegotiated media");
}

/// A run never publishes a name it ended again, whoever asks for it next, and skips one another
/// pad publishes rather than colliding with it.
#[test]
fn an_ended_name_is_replaced_by_the_next_free_one() {
	let rig = Rig::new();
	let publish = |name| {
		let mut pad = rig.reserve();
		let outcome = rig.observe(&mut pad, &caps(OPAQUE), Some(name));
		(pad, outcome)
	};
	let _live = publish("levels/2");
	for expected in ["levels", "levels/1", "levels/3"] {
		let (mut pad, outcome) = publish("levels");
		assert_eq!(outcome, active(expected));
		assert!(pad.finalize().unwrap());
	}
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

fn opus_caps(channels: i32, mapping: Option<(i32, i32, i32, &[i32])>, head: Option<&[u8]>) -> gst::Caps {
	let mut builder = gst::Caps::builder("audio/x-opus")
		.field("rate", 48_000i32)
		.field("channels", channels);
	if let Some((family, streams, coupled, table)) = mapping {
		builder = builder
			.field("channel-mapping-family", family)
			.field("stream-count", streams)
			.field("coupled-count", coupled)
			.field("channel-mapping", gst::Array::new(table.iter().copied()));
	}
	if let Some(head) = head {
		let head = gst::Buffer::from_slice(head.to_vec());
		builder = builder.field("streamheader", gst::Array::new([head]));
	}
	builder.build()
}

/// The buffer that brings a group to 100 ms closes it, timed by the packet itself whether or not
/// the buffer states its duration.
#[tokio::test(start_paused = true)]
async fn audio_groups_carry_one_hundred_milliseconds() {
	for duration in [Some(gst::ClockTime::from_useconds(2_500)), None] {
		let rig = Rig::new();
		let mut pad = rig.publish(&opus_caps(1, None, None), "audio");
		let mut track = rig.subscribe("audio").await;
		for index in 0..90 {
			let packet = Bytes::from_static(&[0x80, 0xff, 0xfe]);
			let pts = gst::ClockTime::from_useconds(100_000 + index * 2_500);
			let pushed = pad.push_buffer(packet, Some(pts), duration, None);
			assert_eq!(pushed, Ok(PushOutcome::Published));
		}
		pad.finalize().unwrap();
		let mut counts = Vec::new();
		while let Some(mut group) = track.recv_group().await.unwrap() {
			let mut count = 0;
			while group.read_frame().await.unwrap().is_some() {
				count += 1;
			}
			counts.push(count);
		}
		assert_eq!(counts, [40, 40, 10], "{duration:?}");
	}
}

// The published head is the table the caps named, not the Vorbis layout a channel count would imply.
#[test]
fn surround_opus_publishes_the_mapping_its_caps_name() {
	gst::init().unwrap();
	let rig = Rig::new();
	let table = [0, 1, 2, 3, 4, 5];
	let _pad = rig.publish(&opus_caps(6, Some((1, 6, 0, &table)), None), "discrete");

	let (audio, head) = rig.opus("discrete");
	assert_eq!(audio.channel_count, 6);
	let mapping = head.mapping.expect("family 1 mapping");
	assert_eq!(mapping.family(), 1);
	assert_eq!((mapping.streams(), mapping.coupled()), (6, 0));
	assert_eq!(mapping.table(), &[0, 1, 2, 3, 4, 5]);

	let decoder = moq_audio::decode::Decoder::new(&audio, &moq_audio::decode::Config::new()).unwrap();
	assert_eq!(decoder.layout().channels(), 6);
}

// RFC 7845: a later minor version may append fields. The head still publishes, byte for byte.
#[test]
fn opus_head_with_a_newer_minor_version_publishes_unchanged() {
	gst::init().unwrap();
	let rig = Rig::new();
	let mut head = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap().to_vec();
	head[8] = 2;
	head.extend_from_slice(&[0xAA, 0xBB]);
	let _pad = rig.publish(&opus_caps(2, None, Some(&head)), "extended");
	assert_eq!(rig.opus("extended").0.description.as_deref(), Some(head.as_slice()));
}

/// Three 20 ms buffers of `raw` through `opusenc frame-size=<frame_size>`: its caps, plus the
/// packets it produced.
fn opusenc(raw: &str, frame_size: &str) -> (gst::Caps, Vec<gst::Buffer>) {
	use gst::prelude::*;

	gst::init().unwrap();
	let pipeline = gst::parse::launch(&format!(
		"audiotestsrc num-buffers=3 samplesperbuffer=960 ! {raw} ! opusenc name=enc frame-size={frame_size} ! fakesink"
	))
	.expect("opusenc pipeline")
	.downcast::<gst::Pipeline>()
	.expect("pipeline");
	let src = pipeline.by_name("enc").unwrap().static_pad("src").unwrap();

	let (packet, packets) = std::sync::mpsc::channel();
	src.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
		let _ = packet.send((pad.current_caps(), info.buffer().unwrap().copy()));
		gst::PadProbeReturn::Ok
	})
	.expect("probe");

	pipeline.set_state(gst::State::Playing).expect("play");
	let ended = pipeline.bus().expect("bus").timed_pop_filtered(
		gst::ClockTime::from_seconds(5),
		&[gst::MessageType::Eos, gst::MessageType::Error],
	);
	let _ = pipeline.set_state(gst::State::Null);
	match ended.expect("opusenc pipeline timed out").view() {
		gst::MessageView::Eos(_) => {}
		other => panic!("opusenc pipeline: {other:?}"),
	}

	let (caps, packets): (Vec<_>, Vec<_>) = packets.try_iter().unzip();
	let caps = caps.into_iter().next().expect("opusenc produced no packets");
	(caps.expect("opusenc caps"), packets)
}

/// opusenc stamps each packet where its first kept sample plays, saturating at zero, and clips
/// the pre-skip; restoring hang's timeline lays its packets back to back from zero, both when
/// the pre-skip fits in the first packet and when it clips several whole.
#[test]
fn opusenc_packets_land_back_to_back_on_hang_timeline() {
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
			let b = buffer.get_mut().unwrap();
			b.set_pts(gst::ClockTime::from_useconds(pts));
			let start = gst::format::Default::from_u64(clip);
			gst_audio::AudioClippingMeta::add(b, start, gst::format::Default::ZERO);
			let restored = pre_skip.pts(&buffer).ok().flatten();
			let expected = expected.map(gst::ClockTime::from_useconds);
			assert_eq!(restored, expected, "clip {clip} at {pts}us");
		}
	}
}

// The regression: a real 5.1 opusenc stream publishes the family 1 head its caps
// carry, and moq-audio decodes that head to six channels.
#[test]
fn opusenc_surround_publishes_a_family_1_head_that_decodes_to_six_channels() {
	let (caps, buffers) = opusenc(
		"audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=6,channel-mask=(bitmask)0x3f",
		"20",
	);
	let structure = caps.structure(0).expect("structure");
	assert_eq!(structure.get::<i32>("channels").unwrap(), 6);
	assert_eq!(structure.get::<i32>("channel-mapping-family").unwrap(), 1);

	let rig = Rig::new();
	let mut pad = rig.publish(&caps, "surround");
	let (audio, head) = rig.opus("surround");
	let headers: gst::Array = structure.get("streamheader").expect("streamheader");
	let buffer: gst::Buffer = headers.first().unwrap().get().unwrap();
	assert_eq!(
		audio.description.as_deref(),
		Some(buffer.map_readable().unwrap().as_slice()),
		"the published OpusHead is the caps streamheader, not a synthesized one"
	);
	let mapping = head.mapping.expect("family 1");
	assert_eq!(mapping.family(), 1);
	assert_eq!(audio.channel_count, 6);
	assert_eq!(mapping.table().len(), 6);

	let mut decoder = moq_audio::decode::Decoder::new(&audio, &moq_audio::decode::Config::new()).unwrap();
	assert_eq!(decoder.layout().channels(), 6);
	let mut decoded_samples = false;
	for (index, buffer) in buffers.iter().enumerate() {
		let packet = Bytes::copy_from_slice(buffer.map_readable().unwrap().as_slice());
		assert_eq!(
			push(&mut pad, packet.clone(), 20 * index as u64),
			PushOutcome::Published
		);
		decoder.decode(&packet).expect("decode the published opus packet");
		while let Some(decoded) = decoder.receive().expect("receive the decoded opus packet") {
			assert_eq!(decoded.samples.len() % 6, 0);
			decoded_samples |= !decoded.samples.is_empty();
		}
	}
	assert!(decoded_samples, "the 5.1 packets decoded to silence");
}

// The data-track contract: bytes out untouched, one buffer per group, stamped with the PTS the TIME
// segment maps, or the pipeline's current running time without one. MSF defines no packaging for raw
// bytes, so the track is not advertised and never holds the catalog back.
#[tokio::test]
async fn an_opaque_pad_publishes_raw_bytes_outside_the_catalog() {
	let rig = Rig::new();
	let mut video = rig.publish(&caps(H264), "camera");
	let mut pad = Pad::new();
	// Select LOC deliberately: opaque pads must still publish the original bytes.
	let opaque = caps(OPAQUE);
	let options = ProducerOptions::new(&opaque)
		.with_container(hang::catalog::Container::Loc)
		.with_track("audiolevels");
	assert_eq!(
		pad.observe_caps(&rig.broadcast, &rig.catalog, options),
		active("audiolevels")
	);
	pad.observe_segment(segment(0, 0));
	// Opens with a zero byte and carries a non-UTF-8 one: nothing here may be reinterpreted.
	let raw = Bytes::from_static(b"\x00\xffLEVELS");
	assert_eq!(push(&mut pad, raw.clone(), 40), PushOutcome::Published);
	let unstamped = Bytes::from_static(b"no pts");
	let pushed = pad.push_buffer(unstamped.clone(), None, None, ms(80));
	assert_eq!(pushed, Ok(PushOutcome::Published));
	assert!(
		pad.push_buffer(unstamped.clone(), None, None, None).is_err(),
		"no timestamp at all is a hard error instead of a silent drop"
	);
	assert_eq!(push(&mut video, h264_keyframe_au(), 0), PushOutcome::Published);

	let mut subscriber = rig.subscribe("audiolevels").await;
	assert_eq!(subscriber.info().timescale, Some(moq_net::Timescale::MICRO));
	// The media helper keeps 30s for a segmented egress reading history, which a data track never is.
	assert_eq!(subscriber.info().max_age, Some(Duration::from_secs(5)));
	for (payload, micros) in [(raw, 40_000), (unstamped, 80_000)] {
		let mut group = subscriber.recv_group().await.unwrap().expect("a group");
		let frame = group.read_frame().await.unwrap().expect("a frame");
		assert_eq!(frame.payload, payload);
		assert_eq!(frame.timestamp.as_micros().unwrap(), micros);
		assert!(group.read_frame().await.unwrap().is_none(), "one buffer, one group");
	}
	let snapshot = rig.catalog.snapshot();
	assert!(
		snapshot.video.renditions.keys().eq(["camera"]),
		"only the media pad is advertised"
	);
}

#[tokio::test(start_paused = true)]
async fn a_loc_media_pad_reaches_the_wire_and_the_catalog() {
	let rig = Rig::new();
	let mut pad = Pad::new();
	let h264 = caps(H264);
	let options = ProducerOptions::new(&h264)
		.with_container(hang::catalog::Container::Loc)
		.with_track("camera");
	assert_eq!(
		pad.observe_caps(&rig.broadcast, &rig.catalog, options),
		active("camera")
	);
	pad.observe_segment(segment(0, 0));
	assert_eq!(push(&mut pad, h264_keyframe_au(), 0), PushOutcome::Published);

	let config = rig.catalog.snapshot().video.renditions.get("camera").cloned().unwrap();
	assert_eq!(config.container, hang::catalog::Container::Loc);
	let wire = moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Data);
	let mut media = moq_mux::container::Consumer::new(rig.subscribe("camera").await, wire);
	let frame = kio::clock::timeout(Duration::from_secs(1), media.read())
		.await
		.expect("LOC media read timed out")
		.unwrap();
	assert!(frame.is_some());
}

// An H.265 camera whose SPS VUI zeroes the colour fields on 4:2:0 (`matrix_coeffs` 0, which
// ITU-T H.265 E.3.1 forbids there; a Viewtron IP-PTZ-440 sends it) still resolves its rendition
// instead of failing the pad with "h265: failed to parse SPS NAL unit".
#[test]
fn h265_with_zeroed_vui_colour_resolves_the_rendition() {
	let rig = Rig::new();
	let mut pad = rig.publish(&caps("video/x-h265,stream-format=byte-stream,alignment=au"), "camera");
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
	assert_eq!(push(&mut pad, Bytes::from(au), 0), PushOutcome::Published);
	assert!(!pad.is_failed());
	let config = rig.catalog.snapshot().video.renditions.get("camera").cloned().unwrap();
	assert_eq!((config.coded_width, config.coded_height), (Some(1920), Some(1080)));
}

// A pad with caps but no TIME segment drops buffers and reports the missing timeline exactly once,
// so the element surfaces it on the bus instead of dropping every frame in silence.
#[test]
fn no_time_segment_reports_once() {
	let rig = Rig::new();
	let mut pad = Pad::new();
	rig.observe(&mut pad, &caps(H264), None);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 0), PushOutcome::NoSegment);
	assert_eq!(push(&mut pad, h264_keyframe_au(), 0), PushOutcome::Dropped);
}

// A rewinding base is a discontinuity: the pad drops until a segment that advances again, however
// often the sticky rewound one is observed. A flush re-anchors, so any segment may follow it. The
// mapping follows the latest segment's start, and never clamps what came before it.
#[test]
fn segments_anchor_the_timeline_until_the_base_rewinds() {
	enum Step {
		Segment(u64, u64),
		Flush,
	}
	use PadState::*;
	use Step::*;

	type Case<'a> = (&'a [(Step, PadState)], &'a [(u64, Option<u64>)]);
	let cases: [Case; 6] = [
		(&[], &[(5, None)]),
		// Decode order, not PTS order: B-frames all map.
		(
			&[(Segment(0, 0), Active)],
			&[(0, Some(0)), (160, Some(160)), (40, Some(40)), (80, Some(80))],
		),
		(&[(Segment(10_000, 0), Active)], &[(5_000, None), (12_000, Some(2_000))]),
		// The start moves with an advancing base, and with an equal one.
		(
			&[
				(Segment(0, 0), Active),
				(Segment(30_000, 5_000), Active),
				(Segment(3_000, 5_000), Active),
			],
			&[(6_000, Some(8_000))],
		),
		(
			&[
				(Segment(0, 5_000), Active),
				(Segment(0, 0), Invalid),
				(Segment(0, 0), Invalid),
			],
			&[(0, None)],
		),
		(
			&[
				(Segment(0, 5_000), Active),
				(Segment(0, 0), Invalid),
				(Segment(0, 10_000), Active),
				(Flush, NoSegment),
				(Segment(0, 0), Active),
			],
			&[(0, Some(0))],
		),
	];
	for (index, (steps, mapped)) in cases.into_iter().enumerate() {
		let mut pad = Pad::new();
		assert_eq!(pad.state, NoSegment);
		for (step, (action, state)) in steps.iter().enumerate() {
			match action {
				Segment(start, base) => pad.observe_segment(segment(*start, *base)),
				Flush => pad.flush(),
			}
			assert_eq!(&pad.state, state, "case {index}, step {step}");
		}
		for &(pts, expected) in mapped {
			let mapped = pad.frame_timestamp(ms(pts)).ok();
			assert_eq!(mapped, expected.map(|at| at * 1_000), "case {index} at {pts} ms");
		}
	}
}

// FLUSH is not EOS: the producer survives a flush, and a pad that never saw CAPS has none to lose.
#[test]
fn flush_keeps_the_producer() {
	let mut empty = Pad::new();
	empty.flush();
	assert!(!empty.is_failed());
	assert!(!empty.finalize().unwrap(), "no producer to finalize");

	let mut pad = Rig::new().publish(&caps(H264), "camera");
	pad.flush();
	assert!(pad.finalize().unwrap());
}

// A subtitle pad declares a complete rendition up front, since nothing about a cue track is detected
// from the payload. Failing retires it, so it never points at a producer that is gone.
#[test]
fn a_text_pad_advertises_its_rendition_until_it_fails() {
	let rig = Rig::new();
	let mut pad = Pad::new();
	rig.observe(&mut pad, &caps(TEXT), None);
	pad.observe_segment(segment(0, 0));

	// Two cues 500ms apart, then one with no duration, which would pin on screen forever: the buffer
	// is dropped, not the pad.
	let cue = Bytes::from_static(b"hello");
	for (start, duration) in [(0, ms(400)), (500, ms(400)), (1_000, None)] {
		pad.push_buffer(cue.clone(), ms(start), duration, None).unwrap();
	}
	assert!(!pad.is_failed());
	let snapshot = rig.catalog.snapshot();
	let (name, config) = snapshot.text.renditions.iter().next().expect("a text rendition");
	assert!(name.ends_with(".vtt"), "unexpected track name: {name}");
	assert_eq!(config.format, hang::catalog::TextFormat::Vtt);
	// Not `Caption`: a demuxed text track carries no evidence that it transcribes non-speech audio.
	assert_eq!(config.role, hang::catalog::TextRole::Subtitle);
	// Cue spacing is not a buffering requirement: as `jitter` it would inflate every consumer's shared
	// playback buffer, so toggling captions on would re-anchor audio and video.
	assert_eq!(config.jitter, None);

	let invalid = Bytes::from_static(&[0xff, 0xfe]);
	pad.push_buffer(invalid, ms(1_500), ms(400), None).unwrap();
	assert!(pad.is_failed(), "invalid UTF-8 fails the pad");
	assert!(rig.catalog.snapshot().text.renditions.is_empty());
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

// Deltas drop until a keyframe past the live edge opens a group, at the start and after any break,
// and never fail the pad.
#[test]
fn video_deltas_drop_until_the_next_keyframe() {
	use PushOutcome::{Dropped, Published};

	let key = h264_keyframe_au();
	// The SPS and PPS of the keyframe AU, without its IDR slice: no frame, so no group opens.
	let headers = key.slice(..key.len() - 9);
	/// The buffer pushed at a time and its outcome, or a discontinuity.
	type Step<'a> = Option<(&'a Bytes, u64, PushOutcome)>;
	let rewound = |rewind| -> Vec<Step> {
		vec![
			Some((&key, 1000, Published)),
			Some((&DELTA, 1033, Published)),
			Some((&key, 1100, Published)),
			Some((&DELTA, 1133, Published)),
			// Below the previous group's start, so not a reordered frame the producer tolerates.
			Some((rewind, 16, Dropped)),
			Some((&DELTA, 1166, Dropped)),
			Some((&key, 1066, Dropped)),
			Some((&key, 1200, Published)),
			Some((&DELTA, 1233, Published)),
		]
	};
	for (case, steps) in [
		(
			"start",
			vec![
				Some((&DELTA, 0, Dropped)),
				Some((&DELTA, 33, Dropped)),
				Some((&key, 66, Published)),
				Some((&DELTA, 100, Published)),
			],
		),
		(
			"pause",
			vec![
				Some((&key, 0, Published)),
				Some((&DELTA, 33, Published)),
				None,
				Some((&DELTA, 66, Dropped)),
				Some((&DELTA, 100, Dropped)),
				Some((&key, 133, Published)),
				Some((&DELTA, 166, Published)),
			],
		),
		(
			"headers after a pause",
			vec![
				Some((&key, 0, Published)),
				None,
				Some((&headers, 33, Published)),
				Some((&DELTA, 66, Dropped)),
				Some((&key, 100, Published)),
				Some((&DELTA, 133, Published)),
			],
		),
		("delta rewind", rewound(&DELTA)),
		("keyframe rewind", rewound(&key)),
	] {
		let rig = Rig::new();
		let mut pad = rig.publish(&caps(H264), "video");
		for step in steps {
			let Some((data, at, expected)) = step else {
				pad.discontinuity();
				continue;
			};
			assert_eq!(push(&mut pad, data.clone(), at), expected, "{case} at {at} ms");
			assert!(!pad.is_failed(), "{case} at {at} ms");
		}
	}
}
