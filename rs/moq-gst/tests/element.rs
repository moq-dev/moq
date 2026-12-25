//! Hermetic element-boundary tests: behaviour reachable without a live MoQ session.
//!
//! Flows that need a connected session (multipad EOS aggregation, per-pad error propagation, remote
//! close) are validated against a real relay, separately from this hermetic suite.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use gst::prelude::*;

fn init() {
	static INIT: Once = Once::new();
	INIT.call_once(|| {
		gst::init().unwrap();
		gstmoq::plugin_register_static().expect("register moq plugin");
	});
}

/// A `moqsink` pointed at a relay that cannot answer, closing its broadcast at the end of stream.
/// Connect runs in the background, so the element still reaches PAUSED and creates its producers,
/// which is all these tests need.
struct Sink(gst::Element);

impl std::ops::Deref for Sink {
	type Target = gst::Element;

	fn deref(&self) -> &gst::Element {
		&self.0
	}
}

impl Drop for Sink {
	fn drop(&mut self) {
		let _ = self.0.set_state(gst::State::Null);
	}
}

impl Sink {
	fn new() -> Self {
		init();
		let sink = gst::ElementFactory::make("moqsink")
			.property("url", "https://127.0.0.1:1")
			.property("broadcast", "test")
			.property("linger", 0u64)
			.build();
		Self(sink.expect("create moqsink"))
	}

	/// A sink in `state` with the pads `sink_0` to `sink_N`, none of which has seen CAPS.
	fn with_pads<const N: usize>(state: gst::State) -> (Self, [gst::Pad; N]) {
		let sink = Self::new();
		let pads = std::array::from_fn(|index| sink.pad(&format!("sink_{index}")));
		sink.go(state);
		(sink, pads)
	}

	/// [`Self::with_pads`], every one publishing H.264.
	fn publishing<const N: usize>(state: gst::State) -> (Self, [gst::Pad; N]) {
		let (sink, pads) = Self::with_pads(state);
		for pad in &pads {
			assert!(send_caps(pad), "the CAPS event is accepted");
		}
		(sink, pads)
	}

	fn go(&self, state: gst::State) {
		assert_eq!(
			self.set_state(state),
			Ok(gst::StateChangeSuccess::Success),
			"{state:?} never goes async"
		);
	}

	fn pad(&self, name: &str) -> gst::Pad {
		self.request_pad_simple(name).expect("request a sink pad")
	}

	/// A pad whose template takes any caps, so a refusal comes from the element.
	fn unrestricted_pad(&self) -> gst::Pad {
		let any = gst::Caps::new_any();
		let (direction, presence) = (gst::PadDirection::Sink, gst::PadPresence::Request);
		let template = gst::PadTemplate::new("sink_%u", direction, presence, &any).unwrap();
		self.request_pad(&template, Some("sink_0"), None)
			.expect("request unrestricted sink_0")
	}

	/// Collect every message the element posts, so a test can assert what reached the bus and what
	/// did not.
	fn record(&self) -> Posted {
		let posted = Posted::default();
		let recorder = posted.clone();
		let bus = gst::Bus::new();
		bus.set_sync_handler(move |_, message| {
			recorder.0.lock().unwrap().push(message.type_());
			gst::BusSyncReply::Drop
		});
		self.set_bus(Some(&bus));
		posted
	}
}

#[derive(Clone, Default)]
struct Posted(Arc<Mutex<Vec<gst::MessageType>>>);

impl Posted {
	fn eos(&self) -> usize {
		let posted = self.0.lock().unwrap();
		posted.iter().filter(|kind| **kind == gst::MessageType::Eos).count()
	}
}

/// The `track-status` nick, read the way an application without this crate's types would: through
/// the enum class rather than by naming the Rust enum.
fn status(pad: &impl IsA<gst::glib::Object>) -> &'static str {
	let value = pad.property_value("track-status");
	let (_, variant) = gst::glib::EnumValue::from_value(&value).expect("status is an enum property");
	// Enum classes are never unloaded, so neither are their nicks.
	["pending", "active", "ended", "error"]
		.into_iter()
		.find(|nick| *nick == variant.nick())
		.expect("a known status")
}

fn track(pad: &gst::Pad) -> Option<String> {
	pad.property("track")
}

fn track_error(pad: &gst::Pad) -> Option<String> {
	pad.property("track-error")
}

fn container(pad: &gst::Pad) -> gstmoq::MediaContainer {
	pad.property("container")
}

fn h264_caps() -> gst::Caps {
	gst::Caps::builder("video/x-h264")
		.field("stream-format", "byte-stream")
		.field("alignment", "au")
		.build()
}

fn opaque_caps() -> gst::Caps {
	gst::Caps::new_empty_simple("application/octet-stream")
}

fn h264_keyframe() -> gst::Buffer {
	let sps: &[u8] = &[
		0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07, 0xd0, 0x00,
		0x01, 0xd4, 0xc0, 0x80,
	];
	let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
	let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x21];
	let mut au = Vec::new();
	for nal in [sps, pps, idr] {
		au.extend_from_slice(&[0, 0, 0, 1]);
		au.extend_from_slice(nal);
	}
	let mut buffer = gst::Buffer::from_mut_slice(au);
	buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
	buffer
}

/// Drive one pad to the point where it reserves its track: STREAM_START keeps the sticky events in
/// order, CAPS builds the producer.
fn send_caps(pad: &gst::Pad) -> bool {
	negotiate(pad, &h264_caps())
}

fn negotiate(pad: &gst::Pad, caps: &gst::Caps) -> bool {
	pad.send_event(gst::event::StreamStart::new("test")) && pad.send_event(gst::event::Caps::new(caps))
}

fn send_segment(pad: &gst::Pad) -> bool {
	pad.send_event(gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new()))
}

fn send_eos(pad: &gst::Pad) -> bool {
	pad.send_event(gst::event::Eos::new())
}

/// A buffer of `size` zeroed bytes at zero.
fn buffer(size: usize) -> gst::Buffer {
	let mut buffer = gst::Buffer::with_size(size).expect("allocate a buffer");
	buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
	buffer
}

/// Publish one frame on `pad`, so its track has media to drain.
fn send_frame(pad: &gst::Pad) {
	assert!(send_segment(pad));
	assert_eq!(pad.chain(h264_keyframe()), Ok(gst::FlowSuccess::Ok));
}

/// Record that something a test hands to a callback ran.
fn flag() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
	let flag = Arc::new(AtomicBool::new(false));
	(flag.clone(), flag)
}

// READY -> PAUSED is synchronous: the element creates its session without waiting for a buffer, which
// is the preroll policy it inherits from deriving on GstElement rather than a sink base class.
// Starting is not publishing, and no timeout invents a failure: a pad with no CAPS has reserved
// nothing and stays pending. Once it does, an unnamed pad reports its generated name.
#[test]
fn a_pad_stays_pending_until_its_caps() {
	let (sink, [pad]) = Sink::with_pads(gst::State::Paused);
	assert_eq!((status(&pad), track(&pad), track_error(&pad)), ("pending", None, None));
	assert!(send_caps(&pad));
	assert_eq!((status(&pad), track(&pad).as_deref()), ("active", Some("0.avc3")));

	// Settings are validated synchronously: a missing url fails the state change, not the bus.
	drop(sink);
	let sink = gst::ElementFactory::make("moqsink").build().expect("create moqsink");
	assert!(sink.set_state(gst::State::Paused).is_err());
	let _ = sink.set_state(gst::State::Null);
}

/// A pad added to `sink` that refuses to become `refused` until the flag clears.
fn blocker(sink: &Sink, refused: bool) -> Arc<AtomicBool> {
	let enabled = Arc::new(AtomicBool::new(true));
	let refuse = enabled.clone();
	let pad = gst::Pad::builder(gst::PadDirection::Sink)
		.name("state-change-blocker")
		.activatemode_function(move |_, _, _, active| {
			if refuse.load(Ordering::SeqCst) && active == refused {
				return Err(gst::loggable_error!(gst::CAT_DEFAULT, "forced state-change failure"));
			}
			Ok(())
		})
		.build();
	sink.add_pad(&pad).expect("add the activation blocker");
	enabled
}

#[test]
fn a_failed_ready_to_paused_rolls_back_the_publication() {
	let sink = Sink::new();
	let pad = sink.pad("sink_0");
	let _enabled = blocker(&sink, true);
	assert!(sink.set_state(gst::State::Paused).is_err());

	pad.set_active(true).expect("activate the pad for the probe");
	assert_eq!(
		pad.chain(gst::Buffer::new()),
		Err(gst::FlowError::Flushing),
		"the failed transition left no publication attached to the pad"
	);
	pad.set_active(false).expect("deactivate the probe pad");
}

// A failed parent leaves the element in PAUSED, so the session stays with it. Tearing it down would
// leave a PAUSED element publishing nothing and no transition left to build a replacement.
#[test]
fn a_failed_paused_to_ready_keeps_the_publication() {
	let sink = Sink::new();
	let pad = sink.pad("sink_0");
	let enabled = blocker(&sink, false);
	sink.go(gst::State::Paused);
	pad.set_active(true).expect("activate the pad");
	assert!(send_caps(&pad));

	assert!(sink.set_state(gst::State::Ready).is_err());
	assert!(
		track(&pad).is_some(),
		"still in PAUSED, so its publication is still live"
	);

	// The retry succeeds and is what releases it.
	enabled.store(false, Ordering::SeqCst);
	sink.go(gst::State::Ready);
	assert_eq!(track(&pad), None, "reaching READY released the reservation");
}

// The teardown ordering: the parent is what deactivates the pads and waits for the streaming functions
// to return, so the publication has to outlive that. Finalizing first lets a chain function still in
// flight write into a finalized producer. Observed from inside pad deactivation, where a streaming
// function would be.
#[test]
fn the_publication_outlives_pad_deactivation() {
	let (sink, [pad]) = Sink::publishing(gst::State::Paused);
	let reserved = track(&pad);
	assert!(reserved.is_some());

	let seen = Arc::new(Mutex::new(None));
	let record = seen.clone();
	let probe = gst::Pad::builder(gst::PadDirection::Sink)
		.name("deactivation-probe")
		.activatemode_function(move |_, _, _, active| {
			if !active {
				*record.lock().unwrap() = track(&pad);
			}
			Ok(())
		})
		.build();
	sink.add_pad(&probe).expect("add the probe");
	probe.set_active(true).expect("activate the probe");
	sink.go(gst::State::Ready);
	assert_eq!(*seen.lock().unwrap(), reserved);
}

// A sink posts EOS only in PLAYING. Reaching it below still finalizes the pad; the message waits for
// the next entry, whether or not the element played before. There is one per publication, not one per
// entry: re-posting exists for a player that pauses at the end of a file and resumes without seeking,
// while here the publication is already consumed and only a resumed stream opens another.
#[test]
fn the_eos_is_posted_once_per_publication_in_playing() {
	use gst::State::{Paused, Playing};
	for before in [&[Playing][..], &[Paused], &[Playing, Paused]] {
		let (sink, [pad]) = Sink::publishing(before[0]);
		let posted = sink.record();
		for state in &before[1..] {
			sink.go(*state);
		}
		assert!(send_eos(&pad));
		assert_eq!(status(&pad), "ended");
		let playing = before.last() == Some(&Playing);
		assert_eq!(posted.eos(), usize::from(playing), "after {before:?}");
		for state in [Playing, Paused, Playing] {
			sink.go(state);
			assert_eq!(posted.eos(), 1, "{state:?} after {before:?}");
		}
	}
}

/// Start `sink` playing and publish one frame on `sink_0`, so its track has media to drain.
fn play_one_frame(sink: &Sink) -> gst::Pad {
	let pad = sink.pad("sink_0");
	// A running time places the wall clock, which the first published frame needs.
	let clock = gst::SystemClock::obtain();
	sink.set_clock(Some(&clock)).expect("use the system clock");
	sink.set_base_time(clock.time());
	sink.go(gst::State::Playing);
	assert!(send_caps(&pad));
	send_frame(&pad);
	pad
}

// By default, published media is served for the linger, so the EOS that ends `gst-launch` waits for
// it. Stopping the pipeline is the interrupt: it closes the broadcast at once, and the run it ended
// owes no EOS.
#[test]
fn a_lingering_sink_holds_the_eos_until_the_pipeline_stops() {
	let sink = Sink::new();
	sink.set_property("linger", 30_000u64);
	let posted = sink.record();
	let pad = play_one_frame(&sink);
	assert!(send_eos(&pad));
	assert_eq!(status(&pad), "ended");
	assert_eq!(posted.eos(), 0, "the finished broadcast is still serving its tail");
	sink.go(gst::State::Null);
	assert_eq!(posted.eos(), 0, "the stopped run owes no EOS");
}

// GStreamer resumes data flow at FLUSH_STOP after EOS, as a seek back into a finished file does. The
// usual restart sequence (flush, a fresh segment, data, with no new CAPS) publishes again, building
// from the sticky caps at the SEGMENT, since new CAPS could still come before it, and the new
// publication ends with its own EOS. With no linger each is posted at once, even with media a late
// subscriber could still have drained.
#[test]
fn a_flush_after_the_end_publishes_and_ends_again() {
	let sink = Sink::new();
	let posted = sink.record();
	let pad = play_one_frame(&sink);
	assert!(send_eos(&pad));
	assert_eq!((posted.eos(), status(&pad)), (1, "ended"));

	assert!(pad.send_event(gst::event::FlushStart::new()));
	assert!(pad.send_event(gst::event::FlushStop::new(true)));
	assert_eq!(status(&pad), "pending", "the flush joined the new publication");
	assert!(send_segment(&pad));
	assert_eq!(status(&pad), "active", "the sticky caps rebuilt the producer");
	assert_eq!(pad.chain(h264_keyframe()), Ok(gst::FlowSuccess::Ok));
	assert!(send_eos(&pad));
	assert_eq!(posted.eos(), 2, "the new publication posts its own EOS");
}

// The authorization is the claim, taken while the element was playing. A handler that drops the
// element to PAUSED between the notifications and the post does not revoke it: holding anything across
// post_message() to make it revocable is the re-entrancy this element avoids by design.
#[test]
fn an_eos_claimed_while_playing_survives_a_handler_that_pauses() {
	let (sink, [pad]) = Sink::publishing(gst::State::Playing);
	let (paused, pausing) = flag();
	let (after_pause, observed) = flag();
	let bus = gst::Bus::new();
	bus.set_sync_handler(move |_, message| {
		if message.type_() == gst::MessageType::Eos {
			observed.store(paused.load(Ordering::SeqCst), Ordering::SeqCst);
		}
		gst::BusSyncReply::Drop
	});
	sink.set_bus(Some(&bus));
	let element = sink.0.clone();
	pad.connect_notify(Some("track-status"), move |pad, _| {
		if status(pad) == "ended" {
			let changed = element.set_state(gst::State::Paused);
			pausing.store(changed == Ok(gst::StateChangeSuccess::Success), Ordering::SeqCst);
		}
	});

	assert!(send_eos(&pad));
	assert_eq!(sink.current_state(), gst::State::Paused);
	assert!(
		after_pause.load(Ordering::SeqCst),
		"the EOS was posted only after that transition completed"
	);
}

// Finalization settles the pad before notifying it. A handler can therefore stop that run and start
// another before the deferred EOS reaches the bus; the old run must not complete its replacement.
#[test]
fn replacing_the_session_from_eos_notify_discards_the_old_eos() {
	let (sink, [pad]) = Sink::publishing(gst::State::Playing);
	let posted = sink.record();
	let (restarted, done) = flag();
	let element = sink.0.clone();
	pad.connect_notify(Some("track-status"), move |pad, _| {
		if status(pad) == "ended" && !done.swap(true, Ordering::SeqCst) {
			element.set_state(gst::State::Ready).expect("stop the completed run");
			element.set_state(gst::State::Playing).expect("start its replacement");
		}
	});
	assert!(send_eos(&pad));
	assert!(restarted.load(Ordering::SeqCst));
	assert_eq!(posted.eos(), 0, "the completed session posted EOS into its replacement");
}

// A bus sync handler runs on the thread that posts, and reading `status` there is the point of the
// property. The EOS message must therefore go out with no pad lock held, and with the status already
// settled: this hangs if the finalize pass posts while it still holds the pad it is reporting on.
#[test]
fn a_sync_bus_handler_can_read_the_status_on_eos() {
	let (sink, [pad]) = Sink::publishing(gst::State::Playing);
	let seen = Arc::new(Mutex::new(None));
	let (recorder, reading) = (seen.clone(), pad.clone());
	let bus = gst::Bus::new();
	bus.set_sync_handler(move |_, message| {
		if message.type_() == gst::MessageType::Eos {
			*recorder.lock().unwrap() = Some(status(&reading));
		}
		gst::BusSyncReply::Drop
	});
	sink.set_bus(Some(&bus));
	assert!(send_eos(&pad));
	assert_eq!(*seen.lock().unwrap(), Some("ended"));
}

// A pipeline seek reaches every sink element, which has to send it upstream on each of its pads for
// the sources to act on it; a seek back after EOS is what resumes a finished publication.
#[test]
fn a_seek_goes_upstream_on_every_sink_pad() {
	let (sink, pads) = Sink::with_pads::<2>(gst::State::Paused);
	let seen = Arc::new(Mutex::new(Vec::new()));
	let _upstream = pads.each_ref().map(|pad| {
		let record = seen.clone();
		let source = gst::Pad::builder(gst::PadDirection::Src)
			.event_function(move |pad, _, event| {
				if event.type_() == gst::EventType::Seek {
					record.lock().unwrap().push(pad.name().to_string());
				}
				true
			})
			.build();
		source.set_active(true).expect("activate the upstream pad");
		source.link(pad).expect("link upstream");
		source
	});
	let seek = gst::event::Seek::new(
		1.0,
		gst::SeekFlags::FLUSH,
		gst::SeekType::Set,
		gst::ClockTime::ZERO,
		gst::SeekType::None,
		gst::ClockTime::NONE,
	);
	assert!(sink.send_event(seek), "the seek was handled upstream");
	let seen = seen.lock().unwrap();
	assert!(
		matches!(&seen[..], [first, second] if first != second),
		"one seek per pad: {seen:?}"
	);
}

// A late pad does not reopen a finished publication: a resumed stream or a cycle through READY does.
#[test]
fn a_pad_requested_after_the_end_is_refused() {
	let (sink, [pad]) = Sink::publishing(gst::State::Playing);
	assert!(send_eos(&pad));
	assert!(sink.request_pad_simple("sink_1").is_none());
	sink.go(gst::State::Ready);
	sink.go(gst::State::Paused);
	assert!(
		sink.request_pad_simple("sink_1").is_some(),
		"a new run admits pads again"
	);
}

// EOS ends the tracks only when the producers are actually finalized, which is once every pad ended.
// A pad that flows again (a new stream, or a flush from its very start, before FLUSH_STOP) no longer
// counts, or the next pad's EOS would cut a track that is still live. Releasing the last pad still
// flowing completes the element too.
#[test]
fn the_element_ends_once_every_pad_ended() {
	type Between = fn(&Sink, &[gst::Pad; 2]);
	let cases: [(&str, Between, [&str; 2]); 5] = [
		(
			"both end",
			|_, [_, second]| assert!(send_eos(second)),
			["ended", "ended"],
		),
		(
			"the other is released",
			|sink, [_, second]| sink.release_request_pad(second),
			["ended", "pending"],
		),
		(
			"a flush starts",
			|_, [first, second]| {
				assert!(first.send_event(gst::event::FlushStart::new()));
				assert!(send_eos(second));
			},
			["active", "active"],
		),
		(
			"a flush stops",
			|_, [first, second]| {
				assert!(first.send_event(gst::event::FlushStart::new()));
				assert!(first.send_event(gst::event::FlushStop::new(true)));
				assert!(send_eos(second));
			},
			["active", "active"],
		),
		(
			"a new stream starts",
			|_, [first, second]| {
				assert!(first.send_event(gst::event::StreamStart::new("restart")));
				assert!(send_eos(second));
			},
			["active", "active"],
		),
	];
	for (case, between, expected) in cases {
		let (sink, pads) = Sink::publishing(gst::State::Playing);
		let posted = sink.record();
		assert!(send_eos(&pads[0]));
		assert_eq!(
			status(&pads[0]),
			"active",
			"its track stays open while the other pad runs"
		);
		assert_eq!(posted.eos(), 0);
		between(&sink, &pads);
		assert_eq!(pads.each_ref().map(status), expected, "{case}");
		assert_eq!(posted.eos(), usize::from(expected[0] == "ended"), "{case}");
	}
}

// Request pads appear and disappear through the real GObject boundary, with no session attached. They
// are children, so an application or a pipeline description can name the track each one publishes.
// With nothing reserved yet, the property reads back what was asked for, and an empty name is not a
// track name: it selects the generated one.
#[test]
fn request_pads_are_children_named_through_child_proxy() {
	init();
	let sink = gst::ElementFactory::make("moqsink").build().expect("create moqsink");
	let proxy = sink
		.dynamic_cast_ref::<gst::ChildProxy>()
		.expect("moqsink implements GstChildProxy");
	let pads = ["sink_0", "sink_1"].map(|name| {
		let pad = sink.request_pad_simple(name).expect("request a sink pad");
		assert_eq!(pad.name(), name);
		pad
	});
	assert_eq!((sink.num_sink_pads(), proxy.children_count()), (2, 2));
	let child = proxy.child_by_name("sink_0").expect("sink_0 is a child");
	for (name, read) in [("camera", Some("camera")), ("", None)] {
		child.set_property("track", name);
		assert_eq!(child.property::<Option<String>>("track").as_deref(), read);
	}
	for (index, pad) in pads.iter().enumerate() {
		sink.release_request_pad(pad);
		assert_eq!(usize::from(sink.num_sink_pads()), 1 - index);
		assert!(
			proxy.child_by_name(&pad.name()).is_none(),
			"a released pad is no longer a child"
		);
	}

	// The template announces opaque data, so a data branch negotiates instead of failing to link.
	let template = sink
		.element_class()
		.pad_template("sink_%u")
		.expect("the sink_%u template");
	assert!(template.caps().can_intersect(&opaque_caps()));
}

// The announced syntax, through the parser that users actually type. The pad does not exist when the
// description is parsed, so its values land on it as delayed child-proxy sets once it is requested.
#[test]
fn a_pipeline_description_configures_the_sink_and_its_pads() {
	init();
	let sink = gst::parse::launch(
		"moqsink url=https://127.0.0.1:1 broadcast=test cache-expiry=3000 \
		 sink_0::track=camera sink_0::container=loc sink_0::bandwidth-ceiling=4000000",
	)
	.expect("parse the description");
	assert_eq!(sink.property::<u64>("cache-expiry"), 3_000);
	let pad = sink.request_pad_simple("sink_0").expect("request sink_0");
	assert_eq!(track(&pad).as_deref(), Some("camera"));
	assert_eq!(container(&pad), gstmoq::MediaContainer::Loc);
	assert_eq!(pad.property::<u64>("bandwidth-ceiling"), 4_000_000);
}

#[test]
fn pipeline_idle_timeouts_round_trip_through_both_factories() {
	init();
	for factory in ["moqsink", "moqsrc"] {
		for (argument, expected) in [
			("", None),
			(" connect-idle-timeout=none", Some("none")),
			(" connect-idle-timeout=10s", Some("10s")),
		] {
			let element = gst::parse::launch(&format!("{factory} quic-ping-interval=2000{argument}"))
				.expect("parse the description");
			assert_eq!(element.property::<u64>("quic-ping-interval"), 2_000);
			let property = "connect-idle-timeout";
			let saved = element.property_value(property);
			assert_eq!(saved.get::<Option<String>>().unwrap().as_deref(), expected);

			let restored = gst::ElementFactory::make(factory)
				.build()
				.expect("create fresh element");
			restored.set_property_from_value(property, &saved);
			assert_eq!(restored.property::<Option<String>>(property).as_deref(), expected);
			restored.set_property(property, None::<&str>);
			assert_eq!(restored.property::<Option<String>>(property), None);
		}
	}
}

// The acceptance criterion: once CAPS reserves the track, its name and container are fixed for that
// pad alone, and a write is ignored rather than stored; stopping the element makes both configurable
// again.
#[test]
fn a_reserved_name_reads_back_and_is_released_on_ready() {
	use gstmoq::MediaContainer::{Legacy, Loc};
	let (sink, pads) = Sink::with_pads(gst::State::Ready);
	let [camera, other] = &pads;
	camera.set_property("track", "camera");
	camera.set_property("container", Loc);
	assert_eq!(container(other), Legacy, "each pad starts with its own Legacy default");

	let rewrite = || {
		camera.set_property("track", "other");
		camera.set_property("container", Legacy);
		other.set_property("container", Loc);
	};
	sink.go(gst::State::Paused);
	assert!(pads.iter().all(send_caps));
	rewrite();
	assert_eq!(track(camera).as_deref(), Some("camera"));
	assert_eq!([container(camera), container(other)], [Loc, Legacy]);

	sink.go(gst::State::Ready);
	rewrite();
	assert_eq!(track(camera).as_deref(), Some("other"));
	assert_eq!([container(camera), container(other)], [Legacy, Loc]);
}

// Releasing an active pad emits notify::track after its producer is removed but before GStreamer
// detaches the pad. Re-enter CAPS handling from that exact window: it must be rejected, and a new pad
// with the same GStreamer name must build a fresh producer instead of finding a ghost one in the map.
// The released pad itself is left inactive, detached and pending.
#[test]
fn release_rejects_pad_traffic_before_detach() {
	let (sink, [pad]) = Sink::publishing(gst::State::Paused);
	let accepted = Arc::new(Mutex::new(None));
	let recorder = accepted.clone();
	pad.connect_notify(Some("track"), move |pad, _| {
		let mut recorder = recorder.lock().unwrap();
		if recorder.is_none() {
			let caps = pad.send_event(gst::event::Caps::new(&h264_caps()));
			*recorder = Some([caps, send_eos(pad), pad.chain(gst::Buffer::new()).is_ok()]);
		}
	});
	sink.release_request_pad(&pad);
	assert_eq!(
		*accepted.lock().unwrap(),
		Some([false; 3]),
		"release began before the notify, so CAPS, EOS and a buffer are all refused"
	);
	assert_eq!((pad.is_active(), pad.parent(), status(&pad)), (false, None, "pending"));

	let replacement = sink.pad("sink_0");
	assert!(send_caps(&replacement));
	assert!(track(&replacement).is_some(), "no ghost producer under sink_0");
}

// The CAPS event is the synchronous gate: caps admitted by the template but lacking required codec
// configuration are refused there, not published, and a failed pad stays terminal.
#[test]
fn invalid_caps_are_refused_at_the_caps_event() {
	let (_sink, [pad]) = Sink::with_pads(gst::State::Paused);
	pad.set_property("track", "audiolevels");
	assert!(negotiate(&pad, &opaque_caps()));
	assert_eq!(status(&pad), "active");
	pad.set_property("track", "other");
	assert_eq!(track(&pad).as_deref(), Some("audiolevels"));

	let invalid = gst::Caps::builder("audio/mpeg")
		.field("mpegversion", 4i32)
		.field("stream-format", "raw")
		.build();
	assert!(!pad.send_event(gst::event::Caps::new(&invalid)));
	assert_eq!(status(&pad), "error");
	assert!(track_error(&pad).is_some());

	assert!(pad.send_event(gst::event::Caps::new(&h264_caps())));
	assert_eq!(status(&pad), "error");
	assert_eq!(
		track(&pad).as_deref(),
		Some("audiolevels"),
		"the requested name remains visible while the failed pad is retained"
	);
}

// Types neither the media importer nor the opaque-data path supports fail the pad synchronously at
// CAPS, through an unrestricted pad so the refusal comes from the element and not from its template.
// That needs no session, and a new stream after the end opens the next publication, which is open
// again. CAPS reaching a finished publication is one GStreamer's own EOS check stops first, so the
// unit tests drive it.
#[test]
fn unsupported_caps_mark_the_pad() {
	init();
	for refused in ["application/json", "video/x-raw"] {
		let refused = gst::Caps::new_empty_simple(refused);
		for restarted in [None, Some(false), Some(true)] {
			let sink = Sink::new();
			let pad = sink.unrestricted_pad();
			match restarted {
				None => {
					sink.go(gst::State::Ready);
					pad.set_active(true).expect("activate the pad without a session");
				}
				Some(false) => sink.go(gst::State::Paused),
				Some(true) => {
					sink.go(gst::State::Playing);
					assert!(send_caps(&pad) && send_eos(&pad));
					assert_eq!(status(&pad), "ended");
				}
			}
			assert!(!negotiate(&pad, &refused));
			assert_eq!(status(&pad), "error", "{refused}, restarted {restarted:?}");
			pad.set_active(false).expect("deactivate the pad");
		}
	}
}

// The acceptance criterion: a failed pad names its own reason, and the failure is isolated to it.
#[test]
fn a_refused_track_name_fails_only_its_own_pad() {
	init();
	for (name, caps, reason) in [
		(None, opaque_caps(), "an opaque data pad requires a track name"),
		(Some("camera"), h264_caps(), "the track camera already exists"),
	] {
		let (_sink, [camera, refused]) = Sink::with_pads(gst::State::Paused);
		camera.set_property("track", "camera");
		refused.set_property("track", name);
		assert!(send_caps(&camera));
		assert!(!negotiate(&refused, &caps));
		assert_eq!(
			(status(&refused), track_error(&refused).as_deref()),
			("error", Some(reason))
		);
		assert_eq!((status(&camera), track_error(&camera)), ("active", None));
	}
}

// The first notify of the finalize pass runs application code, which may release a pad and request
// the same name again. The session is already finalized by then, so the request is refused.
#[test]
fn a_pad_requested_from_the_eos_notify_is_refused() {
	let (sink, [first, second]) = Sink::publishing(gst::State::Paused);
	assert!(send_eos(&second));

	// Swap sink_1 out from under the pass, from inside the first status notify it emits.
	let (swapped, swap) = flag();
	let (element, old) = (sink.0.clone(), second.clone());
	first.connect_notify(Some("track-status"), move |_, _| {
		if !swap.swap(true, Ordering::SeqCst) {
			element.release_request_pad(&old);
			assert!(element.request_pad_simple("sink_1").is_none());
		}
	});
	assert!(send_eos(&first));
	assert!(swapped.load(Ordering::SeqCst), "the swap ran inside the notify");
	assert_eq!(sink.num_sink_pads(), 1, "the refused pad left nothing attached");
	assert_eq!(
		status(&second),
		"pending",
		"the released pad kept its reset instead of taking a stale ended"
	);
}

// A write that the producer rejects is the failure the property exists for. A frame past
// moq-net's 32 MiB frame bound is the deterministic way to cause one: moq-net refuses it before reserving a group.
#[test]
fn a_rejected_write_moves_the_pad_to_error() {
	let (_sink, [pad]) = Sink::with_pads(gst::State::Paused);
	pad.set_property("track", "audiolevels");
	assert!(negotiate(&pad, &opaque_caps()) && send_segment(&pad));
	assert_eq!(status(&pad), "active");

	let notifies = Arc::new(Mutex::new(Vec::new()));
	let recorder = notifies.clone();
	pad.connect_notify(None, move |_, spec| {
		recorder.lock().unwrap().push(spec.name().to_string())
	});
	let oversized = buffer(32 * 1024 * 1024 + 1);
	assert!(pad.chain(oversized).is_ok(), "a per-pad failure is not a flow error");

	assert_eq!(
		(status(&pad), track_error(&pad).as_deref()),
		("error", Some("frame too large"))
	);
	let notifies = notifies.lock().unwrap();
	for property in ["track-status", "track-error"] {
		let count = notifies.iter().filter(|name| *name == property).count();
		assert_eq!(count, 1, "{property} is announced once");
	}
}

// A live request pad accepts data before CAPS and drops it locally. Once released, GStreamer rejects
// the same operation because release deactivated the pad.
#[test]
fn a_registered_pad_takes_data_before_caps() {
	let (sink, [pad]) = Sink::with_pads(gst::State::Paused);
	assert!(pad.send_event(gst::event::StreamStart::new("test")) && send_segment(&pad));
	assert_eq!(pad.chain(buffer(4)), Ok(gst::FlowSuccess::Ok));
	assert_eq!(status(&pad), "pending");
	sink.release_request_pad(&pad);
	assert_eq!(pad.chain(buffer(4)), Err(gst::FlowError::Flushing));
}

// pad-added runs before the request returns, and can drive the new pad through any part of its
// lifecycle: a SEGMENT must bind it to the live session, so a pre-CAPS buffer is dropped locally
// rather than flushed; a whole stream lands on it while its admission is still open; and releasing
// detaches it before the request can hand it out.
#[test]
fn a_pad_is_live_from_pad_added() {
	type Added = fn(&gst::Element, &gst::Pad);
	let cases: [(&str, Added, Option<&str>); 4] = [
		(
			"segment",
			|_, pad| {
				assert!(pad.send_event(gst::event::StreamStart::new("test")) && send_segment(pad));
				assert_eq!(pad.chain(buffer(4)), Ok(gst::FlowSuccess::Ok));
			},
			Some("pending"),
		),
		(
			"publish",
			|_, pad| {
				assert!(send_caps(pad));
				send_frame(pad);
				assert!(send_eos(pad));
			},
			Some("ended"),
		),
		("eos", |_, pad| assert!(send_caps(pad) && send_eos(pad)), Some("ended")),
		("release", |sink, pad| sink.release_request_pad(pad), None),
	];
	for (case, added, expected) in cases {
		let sink = Sink::new();
		sink.go(gst::State::Paused);
		let (ran, done) = flag();
		sink.connect_pad_added(move |sink, pad| {
			added(sink, pad);
			done.store(true, Ordering::SeqCst);
		});
		let pad = sink.request_pad_simple("sink_0");
		assert!(ran.load(Ordering::SeqCst), "{case}");
		assert_eq!(pad.as_ref().map(status), expected, "{case}");
		let parent = pad.and_then(|pad| pad.parent());
		assert_eq!(parent, expected.map(|_| sink.0.clone().upcast()), "{case}");
		assert_eq!(sink.num_sink_pads(), u16::from(expected.is_some()), "{case}");
	}
}

// A pad is a member as soon as GStreamer lists it. EOS delivered from its pad-added callback must not
// finalize past it while request_new_pad is still running.
#[test]
fn a_pad_the_element_already_lists_holds_the_aggregation() {
	let (sink, [ended]) = Sink::publishing(gst::State::Paused);
	let first = ended.clone();
	let (signalled, done) = flag();
	sink.connect_pad_added(move |_, _| {
		assert!(send_eos(&first));
		done.store(true, Ordering::SeqCst);
	});
	let _quiet = sink.pad("sink_1");
	assert!(signalled.load(Ordering::SeqCst));
	assert_eq!(status(&ended), "active");
}

// Notify handlers run without lifecycle or control locks, so releasing from the pad's own transition
// returns instead of deadlocking.
#[test]
fn releasing_a_pad_from_its_own_notify_returns() {
	let (sink, [pad]) = Sink::with_pads(gst::State::Paused);
	let (released, done) = flag();
	let (element, target) = (sink.0.clone(), pad.clone());
	pad.connect_notify(Some("track-status"), move |_, _| {
		if !done.swap(true, Ordering::SeqCst) {
			element.release_request_pad(&target);
		}
	});
	let _ = send_caps(&pad);
	assert!(released.load(Ordering::SeqCst));
	assert!(!pad.is_active());
}

// A retained request pad is reset at READY and can reserve and publish again in the next run. An
// application learns each move once, through notify rather than by asking on a timer.
#[test]
fn a_pad_kept_across_runs_notifies_each_transition() {
	let (sink, [pad]) = Sink::with_pads(gst::State::Ready);
	let seen = Arc::new(Mutex::new(Vec::new()));
	let recorder = seen.clone();
	pad.connect_notify(Some("track-status"), move |pad, _| {
		recorder.lock().unwrap().push(status(pad))
	});
	for _ in 0..2 {
		sink.go(gst::State::Paused);
		assert!(send_caps(&pad));
		send_frame(&pad);
		assert!(send_eos(&pad));
		sink.go(gst::State::Ready);
		let seen = std::mem::take(&mut *seen.lock().unwrap());
		assert_eq!(seen, ["active", "ended", "pending"]);
	}
}

// A first connect that reaches no session posts a fatal ERROR instead of retrying, so a
// misconfigured relay URL, certificate, or version surfaces at once; a supervisor restarts the
// pipeline once the relay is reachable. Reconnecting with backoff is only for a session that
// once worked. The "relay" accepts each dial and hangs up at once. Watchers read `Failed` before the
// ERROR goes out, since a bus handler that stops the pipeline clears the session.
#[test]
fn a_failed_first_connect_errors_without_retrying() {
	init();
	let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
	let addr = listener.local_addr().expect("local address");
	let (dialed, dials) = std::sync::mpsc::channel();
	std::thread::spawn(move || {
		for stream in listener.incoming() {
			drop(stream);
			if dialed.send(()).is_err() {
				break;
			}
		}
	});

	let pipeline = gst::Pipeline::new();
	let sink = gst::ElementFactory::make("moqsink")
		.property("url", format!("tcp://{addr}"))
		.property("broadcast", "test")
		.build()
		.expect("create moqsink");
	pipeline.add(&sink).expect("add sink to pipeline");
	let watched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	sink.connect_notify(Some("status"), {
		let watched = watched.clone();
		move |sink, _| {
			if sink.property::<gstmoq::ConnectionStatus>("status") == gstmoq::ConnectionStatus::Failed {
				watched.store(true, std::sync::atomic::Ordering::SeqCst);
			}
		}
	});
	let watched_before_error = std::sync::Arc::new(std::sync::OnceLock::new());
	let bus = pipeline.bus().expect("pipeline bus");
	bus.set_sync_handler({
		let watched = watched.clone();
		let watched_before_error = watched_before_error.clone();
		move |_, message| {
			if let gst::MessageView::Error(_) = message.view() {
				let _ = watched_before_error.set(watched.load(std::sync::atomic::Ordering::SeqCst));
			}
			gst::BusSyncReply::Pass
		}
	});

	assert!(
		pipeline.set_state(gst::State::Playing).is_ok(),
		"a valid url + broadcast must let the Ready->Playing change start (connect runs in the background)"
	);
	let msg = bus.timed_pop_filtered(gst::ClockTime::from_seconds(30), &[gst::MessageType::Error]);
	let connected = sink.property::<bool>("connected");
	let status = sink.property::<gstmoq::ConnectionStatus>("status");
	let _ = pipeline.set_state(gst::State::Null);

	assert!(msg.is_some(), "a failed first connect must post an ERROR");
	assert!(!connected);
	assert_eq!(status, gstmoq::ConnectionStatus::Failed);
	assert_eq!(
		watched_before_error.get(),
		Some(&true),
		"the ERROR went out before watchers read the failed status"
	);
	dials.recv().expect("the sink dialed");
	assert!(
		dials.try_recv().is_err(),
		"the sink redialed after its first connect failed"
	);
}

// Both element factories refuse invalid connection settings
// before opening a transport rather than silently offering the defaults.
#[test]
fn parsed_connection_properties_are_shared_and_validated() {
	init();
	for factory in ["moqsink", "moqsrc"] {
		for setting in ["connect-version=moq-lite-99", "connect-idle-timeout=15000"] {
			let element = gst::parse::launch(&format!("{factory} url=https://127.0.0.1:1 broadcast=test {setting}"))
				.expect("parse the shared property syntax");
			assert_eq!(element.set_state(gst::State::Paused), Err(gst::StateChangeError));
			element.set_state(gst::State::Null).unwrap();
		}
	}
}
