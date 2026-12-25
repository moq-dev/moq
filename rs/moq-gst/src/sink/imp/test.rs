use std::sync::Arc;
use std::sync::mpsc;
use std::task::Poll;

use moq_net::frame::Frame;

use super::super::request_pad::Status;
use super::super::session::{self, CompletionState};
use super::super::{MediaContainer, MoqSink as Element};
use super::*;

const OPUS_PACKET: Bytes = Bytes::from_static(&[0xf8, 0xff, 0xfe]);
const VP8_KEYFRAME: Bytes = Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]);

/// 2025-01-01T00:00:00Z, in Unix seconds.
const NEW_YEAR: u64 = 1_735_689_600;

/// A sink that closes its broadcast at the end of stream, for tests not about the linger.
fn sink() -> Element {
	gst::init().unwrap();
	glib::Object::builder::<Element>().property("linger", 0u64).build()
}

/// A sink whose dial hangs for the whole test: a first dial that failed would end the session, and
/// the broadcast with it.
struct Run {
	sink: Element,
	bus: gst::Bus,
	_silent: std::net::TcpListener,
}

impl Run {
	fn new() -> Self {
		// The kernel completes the TCP handshake, but nothing ever answers the session's.
		let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let sink = sink();
		sink.set_property("url", format!("tcp://{}", silent.local_addr().unwrap()));
		sink.set_property("broadcast", "catalog-test");
		let bus = gst::Bus::new();
		sink.set_bus(Some(&bus));
		Self {
			sink,
			bus,
			_silent: silent,
		}
	}

	fn pad(&self, name: &str) -> gst::Pad {
		let pad = self.sink.request_pad_simple("sink_%u").unwrap();
		pad.set_property("track", name);
		pad
	}

	fn pads<const N: usize>(&self, names: [&str; N]) -> [gst::Pad; N] {
		names.map(|name| self.pad(name))
	}

	fn set_state(&self, state: gst::State) {
		self.sink.set_state(state).unwrap();
	}

	/// Start a run whose wall clock is already placed, so CAPS alone can resolve a rendition.
	fn start(&self) -> moq_mux::catalog::Consumer {
		let catalog = self.start_unplaced();
		let sample = super::super::wall::Sample {
			running: Some(gst::ClockTime::ZERO),
			wall: kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(NEW_YEAR),
		};
		let zero = gst::Signed::Positive(gst::ClockTime::ZERO);
		self.live(|state| state.generation.wall.place(&gst::Buffer::new(), zero, sample))
			.unwrap();
		catalog
	}

	fn start_unplaced(&self) -> moq_mux::catalog::Consumer {
		self.set_state(gst::State::Paused);
		self.catalog()
	}

	fn live<T>(&self, read: impl FnOnce(&mut State) -> T) -> T {
		let mut control = self.sink.imp().control.lock().unwrap();
		read(control.live.as_mut().expect("live session"))
	}

	fn broadcast(&self) -> moq_net::broadcast::Consumer {
		self.live(|state| state.generation.route.broadcast().consume())
	}

	fn catalog(&self) -> moq_mux::catalog::Consumer {
		let format = moq_mux::catalog::CatalogFormat::Hang;
		futures::executor::block_on(moq_mux::catalog::Consumer::new(&self.broadcast(), format)).unwrap()
	}

	fn snapshot(&self) -> moq_mux::catalog::hang::Catalog {
		self.live(|state| match &state.generation.stage {
			Stage::Open(catalog)
			| Stage::Failed {
				catalog: Some(catalog), ..
			} => catalog.snapshot(),
			_ => panic!("the generation has no catalog"),
		})
	}

	/// When this generation's running time was zero, in microseconds since the MoQ epoch.
	fn zero(&self) -> u128 {
		self.snapshot().sync.clock.unwrap().wall().as_micros().unwrap()
	}

	/// The live publication's completion, for a test that needs to race it.
	fn completion(&self) -> CompletionHandle {
		self.live(|state| state.generation.completion.clone())
	}

	fn session(&self) -> Arc<session::Status> {
		self.live(|state| state.session.status().clone())
	}

	/// Share `bps` between the pads instead of what the session, never connected, estimates.
	fn estimate(&self, bps: u64) -> moq_net::bandwidth::Producer {
		let estimate = moq_net::bandwidth::Producer::new();
		estimate.set(Some(moq_net::bandwidth::Rate::from_bps(bps))).unwrap();
		let allocator = moq_net::bandwidth::Allocator::new(estimate.consume());
		self.live(|state| state.session.replace_bandwidth(allocator));
		estimate
	}

	/// Fail `session` as its status task does once the reconnect loop gives up.
	fn fail(&self, session: &Arc<session::Status>, error: &str) {
		if let Some(failed) = self.sink.imp().fail_session(session, error.to_string()) {
			self.sink.imp().publish_finished(failed);
		}
	}

	/// Mark `pad` as still being admitted, as while `add_pad` notifies.
	fn admit(&self, pad: &MoqSinkPad) {
		self.sink.imp().control.lock().unwrap().admissions.insert(pad.clone());
	}

	fn confirm(&self, pad: &MoqSinkPad) -> bool {
		let (admission, finished) = self.sink.imp().confirm_admission(pad);
		self.sink.imp().publish_finished(finished);
		matches!(admission, Admission::Accepted)
	}

	/// The messages of `kind` posted so far, dropping every other.
	fn posted(&self, kind: gst::MessageType) -> Vec<gst::Message> {
		std::iter::from_fn(|| self.bus.pop())
			.filter(|message| message.type_() == kind)
			.collect()
	}
}

impl Drop for Run {
	fn drop(&mut self) {
		let _ = self.sink.set_state(gst::State::Null);
	}
}

fn opus_caps(channels: i32) -> gst::Caps {
	gst::Caps::builder("audio/x-opus")
		.field("rate", 48_000i32)
		.field("channels", channels)
		.build()
}

fn h264_caps() -> gst::Caps {
	gst::Caps::builder("video/x-h264")
		.field("stream-format", "byte-stream")
		.field("alignment", "au")
		.build()
}

fn text_caps() -> gst::Caps {
	gst::Caps::builder("text/x-raw").field("format", "utf8").build()
}

fn opaque_caps() -> gst::Caps {
	gst::Caps::new_empty_simple("application/octet-stream")
}

fn send(pad: &gst::Pad, event: impl Into<gst::Event>) {
	assert!(pad.send_event(event));
}

fn negotiate(pad: &gst::Pad, caps: &gst::Caps) -> bool {
	send(pad, gst::event::StreamStart::new(pad.name().as_str()));
	pad.send_event(gst::event::Caps::new(caps))
}

fn segment(pad: &gst::Pad) {
	let segment = gst::FormattedSegment::<gst::ClockTime>::new();
	send(pad, gst::event::Segment::new(&segment));
}

fn buffer(data: Bytes, pts: gst::ClockTime) -> gst::Buffer {
	let mut buffer = gst::Buffer::from_slice(data);
	buffer.get_mut().unwrap().set_pts(pts);
	buffer
}

/// Stamp `buffer` as captured at `unix` seconds.
fn captured(mut buffer: gst::Buffer, unix: u64) -> gst::Buffer {
	let caps = gst::Caps::builder("timestamp/x-unix").build();
	let at = gst::ClockTime::from_seconds(unix);
	gst::ReferenceTimestampMeta::add(buffer.get_mut().unwrap(), &caps, at, None);
	buffer
}

fn frame(pad: &gst::Pad, data: Bytes) {
	segment(pad);
	assert_eq!(pad.chain(buffer(data, gst::ClockTime::ZERO)), Ok(gst::FlowSuccess::Ok));
}

fn video_frame(pad: &gst::Pad) {
	frame(pad, super::super::pad::h264_keyframe_au());
}

fn flush(pad: &gst::Pad) {
	send(pad, gst::event::FlushStart::new());
	send(pad, gst::event::FlushStop::new(true));
}

fn eos(pad: &gst::Pad) {
	send(pad, gst::event::Eos::new());
}

/// How GStreamer restarts data flow on a pad that reached its EOS.
#[derive(Debug, Clone, Copy)]
enum Resume {
	Flush,
	Stream,
}

impl Resume {
	const ALL: [Self; 2] = [Self::Flush, Self::Stream];

	fn send(self, pad: &gst::Pad) {
		match self {
			Self::Flush => flush(pad),
			Self::Stream => send(pad, gst::event::StreamStart::new("resumed")),
		}
	}
}

fn moq_pad(pad: &gst::Pad) -> &MoqSinkPad {
	pad.downcast_ref().expect("MoqSinkPad")
}

/// The generation `pad` publishes into.
fn linked(pad: &gst::Pad) -> CompletionHandle {
	let completion = moq_pad(pad).lifecycle().completion.clone();
	completion.expect("linked to a generation")
}

fn status(pad: &gst::Pad) -> Status {
	pad.property("track-status")
}

fn track(pad: &gst::Pad) -> Option<String> {
	pad.property("track")
}

fn error(pad: &gst::Pad) -> Option<String> {
	pad.property("track-error")
}

fn demand(pad: &gst::Pad) -> Option<gst::Structure> {
	pad.property("track-demand")
}

fn wanted(demand: &gst::Structure) -> bool {
	demand.get("wanted").unwrap()
}

fn grant(pad: &gst::Pad) -> u64 {
	demand(pad).expect("active demand").get("grant-bps").unwrap()
}

/// Wait for `track-demand` to satisfy `ready`, woken by its notification rather than a timer.
///
/// The catalog watch reports from the runtime, so a published catalog reaches the pad shortly after
/// the call that published it. The timeout only bounds a regression.
fn await_demand(pad: &gst::Pad, ready: impl Fn(&gst::Structure) -> bool) -> gst::Structure {
	let (tx, rx) = mpsc::channel();
	let handler = pad.connect_notify(Some("track-demand"), move |_, _| {
		let _ = tx.send(());
	});
	let state = loop {
		if let Some(state) = demand(pad).filter(&ready) {
			break state;
		}
		rx.recv_timeout(Duration::from_secs(10))
			.expect("track-demand never reached the expected state");
	};
	pad.disconnect(handler);
	state
}

/// Wait for the catalog listing `pad`'s track to expose its demand.
fn listed_demand(pad: &gst::Pad) -> gst::Structure {
	await_demand(pad, |_| true)
}

/// The next catalog, if one is already published.
fn poll_catalog(catalog: &mut moq_mux::catalog::Consumer) -> Option<moq_mux::catalog::hang::Catalog> {
	use moq_mux::catalog::Stream;
	match catalog.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(next) => Some(next.unwrap().expect("the catalog ended").value),
		Poll::Pending => None,
	}
}

/// The first frame published on `track`, which must already be there.
fn first_frame(broadcast: &moq_net::broadcast::Consumer, track: &str) -> moq_net::frame::Frame {
	use futures::FutureExt;
	async {
		let track = broadcast.track(track).unwrap().subscribe(None).await.unwrap();
		let group = track.ordered().next_group().await.unwrap();
		let frame = group.expect("a group").read_frame().await.unwrap();
		frame.expect("a frame")
	}
	.now_or_never()
	.expect("a frame is ready")
}

fn micros(wall: kio::clock::Wall) -> u128 {
	wall.saturating_duration_since(moq_net::clock::EPOCH).as_micros()
}

/// CAPS alone wait for the wall clock, which the first buffer's reference timestamp places. Each run
/// takes one for every pad, whatever the second pad's says, and running times go out verbatim.
#[test]
fn pads_keep_one_wall_clock_and_verbatim_running_times_each_run() {
	let run = Run::new();
	let [video, audio] = run.pads(["video", "audio"]);
	for zero in [NEW_YEAR, NEW_YEAR + 60] {
		let mut catalog = run.start_unplaced();
		assert!(negotiate(&video, &h264_caps()));
		assert!(negotiate(&audio, &opus_caps(2)));
		assert!(
			poll_catalog(&mut catalog).is_none(),
			"CAPS must wait for the wall clock"
		);
		for (pad, origin, pts, payload, reference) in [
			(&video, 10, 13, super::super::pad::h264_keyframe_au(), zero + 3),
			(&audio, 100, 105, OPUS_PACKET, zero + 500),
		] {
			let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
			segment.set_start(gst::ClockTime::from_seconds(origin));
			send(pad, gst::event::Segment::new(&segment));
			let buffer = captured(buffer(payload, gst::ClockTime::from_seconds(pts)), reference);
			assert_eq!(pad.chain(buffer), Ok(gst::FlowSuccess::Ok));
		}
		let clock = poll_catalog(&mut catalog).expect("first catalog").sync.clock.unwrap();
		assert_eq!(
			clock.wall().as_micros().unwrap(),
			micros(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(zero))
		);
		let broadcast = run.broadcast();
		for (name, kind, expected) in [
			("video", moq_mux::container::Kind::Video, 3),
			("audio", moq_mux::container::Kind::Audio, 5),
		] {
			let subscriber = futures::executor::block_on(broadcast.track(name).unwrap().subscribe(None)).unwrap();
			let mut consumer =
				moq_mux::container::Consumer::new(subscriber, moq_mux::catalog::hang::Wire::legacy(kind));
			let Poll::Ready(Ok(Some(moq_mux::container::Read::Frame { frame, .. }))) =
				consumer.poll_read(&kio::Waiter::noop())
			else {
				panic!("published media frame")
			};
			assert_eq!(frame.timestamp.as_micros().unwrap(), expected * 1_000_000, "{name}");
		}
		run.set_state(gst::State::Null);
	}
}

/// A flushing restart places its wall clock at the restart, not at the run's elapsed running time in
/// the past. Playing on, moqsink never waits on the clock, so the pipeline's running time counts on
/// while the resumed stream's restarts at zero. Paused across the seek, a pipeline hands its saved
/// running time back to every element on resume, so the restart posts RESET_TIME, as a base sink does.
#[test]
fn a_restart_that_resets_time_places_its_wall_clock_at_the_restart() {
	for paused in [false, true] {
		let run = Run::new();
		let video = run.pad("video");
		let pipeline = gst::Pipeline::new();
		pipeline.add(&run.sink).unwrap();
		let clock = gst_check::TestClock::new();
		pipeline.use_clock(Some(&clock));
		pipeline.set_state(gst::State::Playing).unwrap();
		assert!(negotiate(&video, &h264_caps()));
		video_frame(&video);
		clock.set_time(gst::ClockTime::from_seconds(120));
		eos(&video);

		if paused {
			pipeline.set_state(gst::State::Paused).unwrap();
		}
		let mut before = kio::clock::wall();
		flush(&video);
		if paused {
			before = kio::clock::wall();
			pipeline.set_state(gst::State::Playing).unwrap();
		}
		video_frame(&video);
		let placed = micros(before)..=micros(kio::clock::wall());
		assert!(
			placed.contains(&run.zero()),
			"running-time zero placed at {}, not within the restart's {placed:?} (paused={paused})",
			run.zero()
		);
		if paused {
			assert_eq!(run.sink.current_running_time(), Some(gst::ClockTime::ZERO));
		}
		pipeline.set_state(gst::State::Null).unwrap();
	}
}

#[test]
fn first_catalog_waits_for_late_audio_caps_each_run() {
	let run = Run::new();
	let [video, audio] = run.pads(["video", "audio"]);
	for _ in 0..2 {
		let mut catalog = run.start();
		assert!(negotiate(&video, &h264_caps()));
		video_frame(&video);
		assert!(poll_catalog(&mut catalog).is_none(), "video alone must not publish");
		assert!(negotiate(&audio, &opus_caps(2)));
		let first = poll_catalog(&mut catalog).expect("complete first catalog");
		assert!(first.video.renditions.contains_key("video"));
		assert!(first.audio.renditions.contains_key("audio"));
		run.set_state(gst::State::Ready);
	}
}

/// A pad that will never resolve stops gating the first catalog, however it got there.
#[test]
fn an_unresolved_terminal_pad_releases_the_first_catalog() {
	type Terminate = fn(&Run, &gst::Pad);
	let terminals: [(&str, Terminate); 8] = [
		("release", |run, pad| run.sink.release_request_pad(pad)),
		("eos", |_, pad| eos(pad)),
		("opaque", |_, pad| assert!(negotiate(pad, &opaque_caps()))),
		("failed", |_, pad| {
			let caps = gst::Caps::builder("audio/mpeg")
				.field("mpegversion", 4i32)
				.field("stream-format", "raw")
				.build();
			assert!(!negotiate(pad, &caps));
		}),
		("duplicate", |_, pad| {
			pad.set_property("track", "audio");
			assert!(!negotiate(pad, &opus_caps(2)));
		}),
		("unsupported", |run, pad| {
			let caps = gst::Caps::new_empty_simple("video/x-raw");
			assert!(!run.sink.imp().handle_event(pad, gst::event::Caps::new(&caps)));
		}),
		("h264-eos", |_, pad| {
			assert!(negotiate(pad, &h264_caps()));
			eos(pad);
		}),
		("bitstream", |_, pad| {
			assert!(negotiate(pad, &h264_caps()));
			frame(pad, Bytes::from_static(&[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65]));
		}),
	];
	for (terminal, terminate) in terminals {
		let run = Run::new();
		let [audio, pending] = run.pads(["audio", "pending"]);
		let mut catalog = run.start();
		assert!(negotiate(&audio, &opus_caps(2)));
		assert!(
			poll_catalog(&mut catalog).is_none(),
			"{terminal}: pad still owes its config"
		);
		terminate(&run, &pending);
		let first = poll_catalog(&mut catalog).unwrap_or_else(|| panic!("{terminal} kept the first catalog gated"));
		assert!(first.audio.renditions.contains_key("audio"));
		assert!(first.video.renditions.is_empty());
		assert!(run.completion().is_open(), "sibling keeps streaming after {terminal}");
	}
}

/// A pad that resolved and then ended keeps its rendition while a sibling still owes its own. Once
/// the first catalog is out, pads come and go without gating the next.
#[test]
fn only_the_first_catalog_waits_for_every_pad() {
	let run = Run::new();
	let [audio, pending] = run.pads(["audio", "pending"]);
	let mut catalog = run.start();
	assert!(negotiate(&audio, &opus_caps(2)));
	eos(&audio);
	assert!(poll_catalog(&mut catalog).is_none());
	assert!(negotiate(&pending, &h264_caps()));
	video_frame(&pending);
	let first = poll_catalog(&mut catalog).expect("both resolved renditions");
	assert!(first.audio.renditions.contains_key("audio"));
	assert!(first.video.renditions.contains_key("pending"));
	assert!(run.completion().is_open());

	let [_quiet, text] = run.pads(["quiet", "text"]);
	assert!(negotiate(&text, &text_caps()));
	let next = poll_catalog(&mut catalog).expect("later catalogs must not wait");
	assert!(next.text.renditions.contains_key("text"));
	run.sink.release_request_pad(&text);
	let next = poll_catalog(&mut catalog).expect("a live release publishes the removal");
	assert!(next.text.renditions.is_empty());
	assert!(next.video.renditions.contains_key("pending"));
}

/// A pad gates the first catalog from its admission, before the element lists it, and only once.
#[test]
fn an_admitted_pad_is_reserved_until_it_is_confirmed_or_cancelled() {
	for (visible, confirmed) in [(false, true), (true, true), (false, false)] {
		let run = Run::new();
		let [audio, video] = run.pads(["audio", "video"]);
		let pending = moq_pad(&video);
		if !visible {
			run.sink.remove_pad(pending).unwrap();
		}
		run.admit(pending);
		let mut catalog = run.start();
		assert!(negotiate(&audio, &opus_caps(2)));
		assert!(
			poll_catalog(&mut catalog).is_none(),
			"admitted pad was missed (visible={visible})"
		);
		if confirmed {
			if !visible {
				run.sink.add_pad(pending).unwrap();
				pending.set_active(true).unwrap();
			}
			// CAPS can be reentrant from child_added, before confirm_admission.
			assert!(negotiate(&video, &h264_caps()));
			video_frame(&video);
			assert!(run.confirm(pending));
		} else {
			run.sink.imp().cancel_admission(pending);
		}
		let first = poll_catalog(&mut catalog).expect("a settled admission kept the first catalog gated");
		assert!(first.audio.renditions.contains_key("audio"));
		assert_eq!(first.video.renditions.contains_key("video"), confirmed);
		assert!(poll_catalog(&mut catalog).is_none(), "one complete first catalog");
		assert!(run.sink.imp().control.lock().unwrap().admissions.is_empty());
	}
}

/// The startup trap: an encoder that waits for `wanted` before its first frame would never publish
/// the catalog that viewers need to want it. Demand stays null until that catalog is out, however
/// the track is subscribed, and a sibling still owing its config holds it for both. Opaque data has
/// no catalog entry, by design, so it reports its demand from negotiation.
#[test]
fn demand_waits_for_the_published_catalog_to_list_the_track() {
	let run = Run::new();
	let [video, text, levels] = run.pads(["camera", "subtitles", "levels"]);
	let mut catalog = run.start();
	assert!(negotiate(&video, &h264_caps()));
	assert!(negotiate(&text, &text_caps()));
	assert!(negotiate(&levels, &opaque_caps()));
	assert!(!wanted(&demand(&levels).unwrap()));

	let broadcast = run.broadcast();
	let _readers = ["camera", "levels"].map(|track| broadcast.track(track).unwrap().subscribe(None));
	await_demand(&levels, wanted);
	assert!(poll_catalog(&mut catalog).is_none(), "the video config is still owed");
	assert!(
		demand(&video).is_none(),
		"a direct subscriber does not expose unlisted media"
	);
	assert!(
		demand(&text).is_none(),
		"listed text still waits for the gated first catalog"
	);

	video_frame(&video);
	let first = poll_catalog(&mut catalog).expect("the keyframe publishes the first catalog");
	assert!(first.video.renditions.contains_key("camera"));
	assert!(wanted(&listed_demand(&video)));
	assert!(!wanted(&listed_demand(&text)));
}

#[test]
fn codec_renegotiation_rebinds_bandwidth_to_the_new_track() {
	let run = Run::new();
	let video = run.pad("camera");
	video.set_property("bandwidth-ceiling", 4_000_000u64);
	let _catalog = run.start();
	let _estimate = run.estimate(4_000_000);

	// VP8 first: its rendition can be listed at CAPS, while H.264 byte-stream owes its SPS, so the
	// replacement below stays unlisted until its keyframe.
	assert!(negotiate(&video, &gst::Caps::builder("video/x-vp8").build()));
	let broadcast = run.broadcast();
	let _old_reader = broadcast.track("camera").unwrap().subscribe(None);
	frame(&video, VP8_KEYFRAME);
	assert!(wanted(&listed_demand(&video)));

	send(&video, gst::event::Caps::new(&h264_caps()));
	let _new_reader = broadcast.track("camera/1").unwrap().subscribe(None);
	assert!(
		demand(&video).is_none(),
		"a replacement reports nothing until a catalog lists camera/1, even to a direct subscriber"
	);
	video_frame(&video);
	assert!(wanted(&listed_demand(&video)));
	assert_eq!(grant(&video), 4_000_000);
}

/// A pad's EOS hands its share to its live sibling until it resumes, and a session that fails for
/// good retires every pad.
#[test]
fn a_pads_bandwidth_follows_its_stream_and_ends_with_the_session() {
	let run = Run::new();
	let pads @ [first, second] = &run.pads(["first", "second"]);
	for pad in pads {
		pad.set_property("bandwidth-ceiling", 4_000_000u64);
	}
	let _catalog = run.start();
	let _estimate = run.estimate(4_000_000);
	for pad in pads {
		assert!(negotiate(pad, &h264_caps()));
	}
	let broadcast = run.broadcast();
	let _readers = ["first", "second"].map(|track| broadcast.track(track).unwrap().subscribe(None));
	for pad in pads {
		video_frame(pad);
	}
	for pad in pads {
		listed_demand(pad);
	}
	assert_eq!([grant(first), grant(second)], [2_000_000; 2]);

	eos(first);
	assert!(demand(first).is_none());
	assert_eq!(grant(second), 4_000_000, "the live sibling receives the released share");

	Resume::Stream.send(first);
	video_frame(first);
	let resumed = demand(first).expect("the resumed track restores demand reporting");
	assert!(wanted(&resumed), "the retained producer keeps its subscriber");
	assert_eq!([grant(first), grant(second)], [2_000_000; 2]);

	run.fail(&run.session(), "authentication refused");
	assert_eq!(run.completion().get(), Completion::Failed);
	for pad in pads {
		assert!(demand(pad).is_none());
		assert_eq!(status(pad), Status::Error);
		assert_eq!(error(pad).as_deref(), Some("session failed: authentication refused"));
	}
}

/// GStreamer keeps CAPS sticky across a flush, so a resumed pad gets no new CAPS event. EOS ended its
/// track, so the resumed one takes a fresh name.
#[test]
fn an_unresolved_pad_resumed_after_eos_publishes_without_new_caps() {
	for resume in Resume::ALL {
		let run = Run::new();
		let [audio, video] = run.pads(["audio", "video"]);
		let mut catalog = run.start();
		assert!(negotiate(&audio, &opus_caps(2)));
		assert!(negotiate(&video, &h264_caps()));
		eos(&video);
		let first = poll_catalog(&mut catalog).expect("the ended pad releases the first catalog");
		assert!(first.video.renditions.is_empty());

		resume.send(&video);
		video_frame(&video);
		let next = poll_catalog(&mut catalog).expect("the resumed pad publishes its rendition");
		assert!(next.video.renditions.contains_key("video/1"), "{resume:?}");
		assert!(
			!first_frame(&run.broadcast(), "video/1").payload.is_empty(),
			"{resume:?}"
		);
	}
}

/// A pad that resumed before its caps owes a rendition again, even one resolved by a sibling inside
/// the flush window, where the pad already counts as live.
#[test]
fn a_pad_resumed_before_its_caps_gates_the_first_catalog_again() {
	for resume in Resume::ALL {
		let run = Run::new();
		let [audio, video] = run.pads(["audio", "video"]);
		let mut catalog = run.start();
		eos(&video);
		match resume {
			Resume::Flush => send(&video, gst::event::FlushStart::new()),
			Resume::Stream => resume.send(&video),
		}
		assert!(negotiate(&audio, &opus_caps(2)));
		if matches!(resume, Resume::Flush) {
			send(&video, gst::event::FlushStop::new(true));
		}
		assert!(
			poll_catalog(&mut catalog).is_none(),
			"the resumed pad still owes its rendition ({resume:?})"
		);
		assert!(negotiate(&video, &h264_caps()));
		video_frame(&video);
		let first = poll_catalog(&mut catalog).expect("the resumed pad resolves the first catalog");
		assert!(first.audio.renditions.contains_key("audio"), "{resume:?}");
		assert!(first.video.renditions.contains_key("video"), "{resume:?}");
	}
}

/// New caps may follow a restart before its SEGMENT, as from a playlist whose next item is mono. A
/// joining pad builds from those, keeping its configured track name, however it joined: by opening
/// the restart, by flushing when a sibling opened it, or by flushing after. With no new CAPS, its
/// SEGMENT builds from the sticky ones.
#[test]
fn a_restarted_pad_builds_from_the_caps_that_follow_it() {
	#[derive(Debug, PartialEq)]
	enum Join {
		Opens,
		Flushing,
		Late,
	}
	for join in [Join::Opens, Join::Flushing, Join::Late] {
		let run = Run::new();
		let [video, audio] = run.pads(["video", "audio"]);
		let _catalog = run.start();
		assert!(negotiate(&video, &h264_caps()));
		assert!(negotiate(&audio, &opus_caps(2)));
		for pad in [&video, &audio] {
			segment(pad);
			eos(pad);
		}
		match join {
			Join::Opens => flush(&audio),
			Join::Flushing => {
				send(&audio, gst::event::FlushStart::new());
				flush(&video);
				send(&audio, gst::event::FlushStop::new(true));
			}
			Join::Late => {
				flush(&video);
				flush(&audio);
			}
		}
		assert_eq!(status(&audio), Status::Pending, "{join:?}");
		send(&audio, gst::event::Caps::new(&opus_caps(1)));
		assert_eq!(status(&audio), Status::Active, "{join:?}");
		assert_eq!(track(&audio).as_deref(), Some("audio"), "{join:?}");

		if join != Join::Opens {
			assert_eq!(status(&video), Status::Pending, "{join:?}");
			segment(&video);
			assert_eq!(status(&video), Status::Active, "{join:?}");
			assert_eq!(track(&video).as_deref(), Some("video"), "{join:?}");
		}
	}

	// A new stream does the same without a flush.
	let run = Run::new();
	let audio = run.pad("audio");
	let _catalog = run.start();
	assert!(negotiate(&audio, &opus_caps(2)));
	eos(&audio);
	assert!(negotiate(&audio, &opus_caps(1)));
	assert_eq!(status(&audio), Status::Active);
	eos(&audio);
	Resume::Stream.send(&audio);
	assert_eq!(status(&audio), Status::Pending);
	segment(&audio);
	assert_eq!(status(&audio), Status::Active);
	assert_eq!(track(&audio).as_deref(), Some("audio"));
}

/// GStreamer resumes data flow at FLUSH_STOP after EOS. The finished generation's producers are never
/// written again: the first pad to resume opens a new broadcast under a new identity, with its own
/// catalog and its own EOS, and the pads already flushing join it, so its first catalog waits for
/// their renditions, built at their own SEGMENT, as at the start of a run.
#[test]
fn a_flushing_restart_after_eos_publishes_a_new_generation() {
	let run = Run::new();
	let identity = || run.live(|state| state.generation.route.identity());
	let pads @ [video, audio] = &run.pads(["video", "audio"]);
	let _catalog = run.start();
	assert!(negotiate(video, &h264_caps()));
	assert!(negotiate(audio, &opus_caps(2)));
	video_frame(video);
	frame(audio, OPUS_PACKET);
	let (first, first_identity, first_broadcast) = (run.completion(), identity(), run.broadcast());
	pads.iter().for_each(eos);
	run.set_state(gst::State::Playing);
	assert_eq!(run.posted(gst::MessageType::Eos).len(), 1, "the first generation ended");
	run.set_state(gst::State::Paused);

	// A flushing seek flushes every pad before any of them resumes.
	for pad in pads {
		send(pad, gst::event::FlushStart::new());
	}
	send(video, gst::event::FlushStop::new(true));
	let second = run.completion();
	assert!(!Arc::ptr_eq(&first, &second), "the flush opened a new generation");
	assert_eq!(first.get(), Completion::Eos, "the finished generation keeps its end");
	assert!(first_broadcast.is_closed(), "and its broadcast closed");
	assert_ne!(identity(), first_identity, "new content, new identity");
	assert!(Arc::ptr_eq(&linked(audio), &second), "the flushing sibling joined");

	let mut catalog = run.catalog();
	video_frame(video);
	assert!(
		poll_catalog(&mut catalog).is_none(),
		"the first catalog waits for the flushing sibling"
	);

	send(audio, gst::event::FlushStop::new(true));
	assert!(
		Arc::ptr_eq(&run.completion(), &second),
		"the second FLUSH_STOP joins, it does not open a third"
	);
	frame(audio, OPUS_PACKET);
	let published = poll_catalog(&mut catalog).expect("the new generation publishes its own first catalog");
	assert!(
		published.video.renditions.contains_key("video"),
		"a new broadcast starts its names afresh"
	);
	assert!(published.audio.renditions.contains_key("audio"));
	for track in ["video", "audio"] {
		assert!(!first_frame(&run.broadcast(), track).payload.is_empty());
	}

	pads.iter().for_each(eos);
	assert_eq!(second.get(), Completion::Eos);
	run.set_state(gst::State::Playing);
	assert_eq!(
		run.posted(gst::MessageType::Eos).len(),
		1,
		"the second generation posts its own EOS"
	);
}

/// A pad still at its EOS when a sibling reopened the publication joins that generation once its own
/// stream resumes, rebuilt from its sticky caps, rather than opening a third.
#[test]
fn a_pad_that_resumes_late_joins_the_current_generation() {
	for resume in Resume::ALL {
		let run = Run::new();
		let [video, audio] = run.pads(["video", "audio"]);
		let _catalog = run.start();
		assert!(negotiate(&video, &h264_caps()));
		assert!(negotiate(&audio, &opus_caps(2)));
		eos(&video);
		eos(&audio);
		let first = run.completion();

		flush(&video);
		let second = run.completion();
		assert!(!Arc::ptr_eq(&first, &second), "{resume:?}");
		assert!(
			Arc::ptr_eq(&linked(&audio), &first),
			"a pad still at its EOS has not joined ({resume:?})"
		);
		video_frame(&video);

		resume.send(&audio);
		assert!(Arc::ptr_eq(&run.completion(), &second), "{resume:?}");
		assert!(Arc::ptr_eq(&linked(&audio), &second), "{resume:?}");
		// A new stream builds at its SEGMENT when no CAPS came first.
		frame(&audio, OPUS_PACKET);
		assert_eq!(status(&audio), Status::Active, "{resume:?}");
		assert!(!first_frame(&run.broadcast(), "audio").payload.is_empty(), "{resume:?}");
	}
}

/// Without a flush or a new stream nothing reopens, and a finished pad stays as it ended. GStreamer's
/// own pad check refuses what follows an EOS first, so this calls the pad functions directly.
#[test]
fn a_finished_publication_takes_nothing_without_a_restart() {
	let run = Run::new();
	let video = run.pad("video");
	let _catalog = run.start();
	assert!(negotiate(&video, &h264_caps()));
	video_frame(&video);
	eos(&video);
	let ended = run.completion();

	let late = buffer(super::super::pad::h264_keyframe_au(), gst::ClockTime::from_seconds(1));
	assert_eq!(run.sink.imp().forward_buffer(&video, late), Err(gst::FlowError::Eos));
	let unsupported = gst::Caps::new_empty_simple("video/x-raw");
	assert!(!run.sink.imp().handle_event(&video, gst::event::Caps::new(&unsupported)));
	let _ = run
		.sink
		.imp()
		.handle_event(&video, gst::event::Caps::new(&opus_caps(2)));
	assert_eq!(status(&video), Status::Ended);
	assert_eq!(error(&video), None);
	assert!(Arc::ptr_eq(&run.completion(), &ended));
}

/// A session that gave up after the publication ended had nothing to fail then. A restart opens the
/// next generation already failed and says so once, rather than publishing into a dead session.
#[test]
fn a_restart_after_the_session_gave_up_fails_loudly() {
	let run = Run::new();
	let pads @ [video, audio] = &run.pads(["video", "audio"]);
	// The status task records the hanging dial once on start; the give-up below must come after,
	// or that first record overwrites it.
	let (observed, first_status) = mpsc::channel();
	run.sink.connect_notify(Some("status"), move |_, _| {
		let _ = observed.send(());
	});
	let _catalog = run.start();
	first_status
		.recv_timeout(Duration::from_secs(10))
		.expect("the status task observed the session");
	assert!(negotiate(video, &h264_caps()));
	assert!(negotiate(audio, &opus_caps(2)));
	pads.iter().for_each(eos);
	let session = run.session();
	session.fail();
	run.fail(&session, "gave up");
	assert!(
		run.posted(gst::MessageType::Error).is_empty(),
		"the ended generation keeps its clean end"
	);

	for pad in pads {
		let (notify, changes) = mpsc::channel();
		pad.connect_notify(None, move |_, property| {
			if matches!(property.name(), "track-status" | "track-error") {
				let _ = notify.send(property.name().to_owned());
			}
		});
		flush(pad);
		assert_eq!(status(pad), Status::Error);
		assert_eq!(
			error(pad).as_deref(),
			Some("the session failed before the publication restarted")
		);
		let mut changes = changes.try_iter().collect::<Vec<_>>();
		changes.sort();
		assert_eq!(changes, ["track-error", "track-status"]);
	}
	assert_eq!(run.completion().get(), Completion::Failed);
	assert_eq!(
		run.posted(gst::MessageType::Error).len(),
		1,
		"the restart reported it once"
	);
	segment(video);
	let refused = buffer(super::super::pad::h264_keyframe_au(), gst::ClockTime::ZERO);
	assert_eq!(video.chain(refused), Err(gst::FlowError::Error));
}

/// Confirming a pad links it to whichever publication is live now. A pad marked for release is still
/// the element's until it is removed, so the confirmation has to say it refused: inferring it from
/// `owns_pad` would hand the caller a pad already on its way out.
#[test]
fn confirming_an_admission_relinks_the_pad_or_refuses_a_releasing_one() {
	let run = Run::new();
	let video = run.pad("video");
	let pad = moq_pad(&video);
	let _catalog = run.start();
	let stale = CompletionState::new();
	stale.fail();
	pad.lifecycle().completion = Some(stale.clone());
	run.admit(pad);
	assert!(run.confirm(pad));
	assert!(Arc::ptr_eq(&linked(&video), &run.completion()));

	run.set_state(gst::State::Ready);
	pad.lifecycle().completion = Some(stale);
	run.admit(pad);
	run.confirm(pad);
	assert!(pad.lifecycle().completion.is_none(), "no session, no link");

	run.set_state(gst::State::Paused);
	pad.lifecycle().phase = Phase::Released;
	run.admit(pad);
	assert!(!run.confirm(pad));
	assert!(run.sink.imp().owns_pad(pad), "it refused a pad still on the element");
	run.sink.release_request_pad(&video);
	assert!(run.sink.imp().owns_pad(pad), "a second release leaves it to the first");
}

/// The transition is a compare-exchange, not a store: whoever arrives second changes nothing and is
/// told so. A store would let a late session error rewrite an EOS the element already earned.
#[test]
fn only_the_first_terminal_transition_wins() {
	let completion = CompletionState::new();
	assert!(completion.finish(), "the first transition wins");
	assert!(!completion.fail(), "the second is refused");
	assert_eq!(completion.get(), Completion::Eos);
	assert!(!completion.is_open());

	let completion = CompletionState::new();
	assert!(completion.fail());
	assert!(!completion.finish(), "a clean end cannot follow a failure");
	assert_eq!(completion.get(), Completion::Failed);
}

/// A pad admitted while the publication was open must not be handed back once it failed underneath:
/// it would only refuse every buffer. A clean EOS is the opposite case, covered by the pad-added
/// tests that let a pad end the publication and still read its own status.
#[test]
fn a_pad_is_withdrawn_when_the_publication_fails_while_it_is_admitted() {
	let run = Run::new();
	let _catalog = run.start();
	let completion = run.completion();
	run.sink.connect_pad_added(move |_, _| {
		completion.fail();
	});
	assert!(run.sink.request_pad_simple("sink_0").is_none());
	assert_eq!(run.sink.num_sink_pads(), 0, "and it is not left on the element");
}

#[test]
fn an_admission_defers_finalization_until_membership_is_stable() {
	let run = Run::new();
	let video = run.pad("video");
	let _catalog = run.start();
	assert!(negotiate(&video, &h264_caps()));
	run.admit(moq_pad(&video));
	eos(&video);
	assert_eq!(status(&video), Status::Active);

	let sink = run.sink.imp();
	let finished = sink.finish_admission_locked(&mut sink.control.lock().unwrap(), moq_pad(&video));
	sink.publish_finished(finished);
	assert_eq!(status(&video), Status::Ended);
}

#[test]
fn internal_release_tolerates_an_already_detached_pad() {
	let sink = sink();
	let pad = sink.request_pad_simple("sink_0").expect("request sink_0");
	for _ in 0..2 {
		sink.imp().release_pad(&pad);
		assert!(pad.parent().is_none());
	}
	assert_eq!(status(&pad), Status::Pending);
}

/// A finalize pass can apply clean and failed outcomes before notifying either pad: a producer that
/// would not close leaves its pad in error, not ended.
#[test]
fn a_partial_finalization_reports_both_outcomes() {
	let sink = sink();
	let [ended, failed] = ["sink_0", "sink_1"].map(|name| sink.request_pad_simple(name).unwrap());
	let closed = "finalize sink_1: closed";
	let updates = [
		(&ended, moq_pad(&ended).lifecycle().end()),
		(&failed, moq_pad(&failed).lifecycle().fail(closed.to_string())),
	];
	let updates = updates.map(|(pad, changes)| PadUpdate {
		pad: moq_pad(pad).clone(),
		changes,
	});
	sink.imp().notify_updates(updates.into());

	assert_eq!((status(&ended), error(&ended)), (Status::Ended, None));
	assert_eq!(
		(status(&failed), error(&failed)),
		(Status::Error, Some(closed.to_string()))
	);
}

/// A clean end keeps the broadcast up for subscribers that arrive late, and the EOS waits for it:
/// `gst-launch` exits on that message, which would close the broadcast under them. The real sink
/// lingers on its own runtime, so this drives the same task on a paused clock over a stand-in track.
#[tokio::test(start_paused = true)]
async fn the_eos_waits_for_the_linger() {
	let run = Run::new();
	run.set_state(gst::State::Playing);
	let broadcast = run.live(|state| state.generation.route.broadcast().clone());
	let consumer = broadcast.consume();
	let track = broadcast.create_track("video", None).unwrap();
	track
		.append_group(Frame::new(moq_net::Timestamp::unscaled(0), Bytes::new()))
		.unwrap()
		.finish()
		.unwrap();
	let track = track.finish().unwrap();
	let completion = run.completion();
	assert!(completion.finish());

	let linger = Duration::from_secs(30);
	let start = kio::clock::now();
	let finished = moq_mux::Linger::new([broadcast], track, linger);
	let lingering = tokio::spawn(linger_task(finished, run.sink.downgrade(), completion));
	run.live(|state| state.generation.stage = Stage::Lingering(lingering.abort_handle()));

	kio::clock::sleep(linger - Duration::from_secs(1)).await;
	let mut late = consumer.track("video").unwrap().subscribe(None).await.unwrap();
	assert!(
		late.recv_group().await.unwrap().is_some(),
		"a late subscriber drains the tail"
	);
	assert!(run.posted(gst::MessageType::Eos).is_empty(), "the EOS waits");

	lingering.await.unwrap();
	assert_eq!(kio::clock::now() - start, linger);
	assert!(consumer.is_closed());
	assert_eq!(run.posted(gst::MessageType::Eos).len(), 1, "the EOS follows the linger");
}

/// A task outliving its session writes into the handle nobody reads any more, so nothing it does
/// reaches the next run. The current one's failures reach the bus, reason and all.
#[test]
fn errors_are_scoped_to_the_session_that_produced_them() {
	let run = Run::new();
	let video = run.pad("video");
	let _catalog = run.start();
	let stale = (run.completion(), run.session());
	run.set_state(gst::State::Ready);
	run.set_state(gst::State::Paused);
	assert!(negotiate(&video, &h264_caps()));
	let current = (run.completion(), run.session());

	let finalize = |generation: &CompletionHandle, error: &str| {
		run.sink.imp().post_current(Posted::Message {
			generation: generation.clone(),
			kind: MessageKind::FinalizeError(error.to_string()),
		});
	};
	let errors = || {
		let errors = run.posted(gst::MessageType::Error).into_iter();
		let debug = errors.map(|message| match message.view() {
			gst::MessageView::Error(error) => error.debug().unwrap().to_string(),
			_ => unreachable!(),
		});
		debug.collect::<Vec<_>>()
	};
	errors();

	finalize(&stale.0, "old finalization failed");
	run.fail(&stale.1, "old session failed");
	assert!(stale.0.fail(), "the old task still owns its own handle");
	assert_eq!(errors(), [""; 0]);
	assert!(Arc::ptr_eq(&linked(&video), &current.0), "the pad was relinked");
	assert!(current.0.is_open());
	assert_eq!(status(&video), Status::Active);

	finalize(&current.0, "current finalization failed");
	assert!(matches!(&errors()[..], [error] if error.contains("current finalization failed")));
	run.fail(&current.1, "current session failed");
	assert!(matches!(&errors()[..], [error] if error.contains("current session failed")));
	assert_eq!(status(&video), Status::Error);
}

fn spec(element: &Element, name: &str) -> glib::ParamSpec {
	element.find_property(name).unwrap()
}

#[test]
fn startup_properties_declare_their_window() {
	let sink = sink();
	for name in [
		"url",
		"broadcast",
		"linger",
		"cache-expiry",
		"connect-tls-insecure",
		"connect-idle-timeout",
		"quic-ping-interval",
		"quic-keylog",
	] {
		assert!(
			spec(&sink, name).flags().contains(gst::PARAM_FLAG_MUTABLE_READY),
			"{name} does not declare MUTABLE_READY"
		);
	}
	assert_eq!(spec(&sink, "connect-idle-timeout").value_type(), String::static_type());
	assert_eq!(sink.property::<Option<String>>("connect-idle-timeout"), None);
	assert_eq!(spec(&sink, "quic-ping-interval").value_type(), u64::static_type());
	assert_eq!(sink.property::<u64>("quic-ping-interval"), 0);
	assert_eq!(spec(&sink, "linger").default_value().get::<u64>(), Ok(30_000));
	assert_eq!(
		sink.property::<u64>("cache-expiry"),
		crate::connection::duration_millis(moq_net::cache::DEFAULT_EXPIRY)
	);
	assert_eq!(crate::connection::duration_millis(Duration::MAX), u64::MAX);
	for name in [
		"status",
		"connected",
		"moq-version",
		"estimated-send-rate",
		"estimated-recv-rate",
		"connection-stats",
		"sessions",
	] {
		assert!(
			!spec(&sink, name).flags().contains(glib::ParamFlags::WRITABLE),
			"{name} is writable"
		);
	}
	assert!(sink.property::<Option<gst::Structure>>("connection-stats").is_none());
	let sessions = sink.property::<gst::Structure>("sessions");
	assert_eq!(sessions.get::<u64>("started"), Ok(0));
	assert_eq!(sessions.get::<u64>("ended"), Ok(0));
}

#[test]
fn startup_properties_reach_the_session() {
	let sink = sink();
	sink.set_property("url", "https://relay.example.com/anon");
	sink.set_property("broadcast", "test");
	let resolved = || ResolvedSettings::try_from(sink.imp().settings.lock().unwrap().clone()).unwrap();
	let expiry = || session::origin_config(&resolved()).pool.expiry();

	// Unset, the origin caches like any other, and an outage of any length is ridden out.
	assert_eq!(expiry(), Some(moq_net::cache::DEFAULT_EXPIRY));
	assert_eq!(expiry(), moq_net::origin::Config::default().pool.expiry());
	let backoff = session::connect_config(&resolved()).backoff;
	assert_eq!(backoff.timeout, Some(moq_tokio::cli::Bound::NONE), "no give-up");

	sink.set_property("cache-expiry", 3_000u64);
	assert_eq!(sink.property::<u64>("cache-expiry"), 3_000);
	assert_eq!(expiry(), Some(Duration::from_secs(3)));

	sink.set_property("connect-idle-timeout", "15s");
	sink.set_property("quic-ping-interval", 3_000u64);
	let quic = session::quic_config(&resolved()).resolve();
	assert_eq!(quic.idle_timeout, Some(Duration::from_secs(15)));
	assert_eq!(quic.ping_interval, Some(Duration::from_secs(3)));
	assert!(!sink.property::<bool>("quic-keylog"));
	assert!(quic.keylog.is_none());

	sink.set_property("quic-ping-interval", 0u64);
	sink.set_property("connect-idle-timeout", "none");
	sink.set_property("quic-keylog", true);
	let quic = session::quic_config(&resolved()).resolve();
	assert_eq!(quic.idle_timeout, None);
	assert_eq!(quic.ping_interval, None);
	assert!(quic.keylog.is_some());
}

/// Every accepted window is one the cache applies as written: neither rounded up to its tick nor read
/// as "never reclaim".
#[test]
fn cache_expiry_refuses_zero() {
	let pspec = spec(&sink(), "cache-expiry");
	let bounds = pspec.downcast_ref::<glib::ParamSpecUInt64>().unwrap();
	assert!(bounds.minimum() > 0, "zero is refused");
	assert_eq!(bounds.minimum(), CACHE_EXPIRY_MIN_MS);
	assert_eq!(bounds.maximum(), CACHE_EXPIRY_MAX_MS);
	for ms in [bounds.minimum(), bounds.maximum()] {
		let expiry = Duration::from_millis(ms);
		let pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_expiry(expiry));
		assert_eq!(pool.expiry(), Some(expiry));
	}
}

/// A write above READY must not be stored: it would read back without taking effect. MUTABLE_READY
/// means configurable on every run, not just before the first.
#[test]
fn a_started_element_keeps_its_startup_properties() {
	let run = Run::new();
	let sink = &run.sink;
	let set = |broadcast: &str, idle: &str, ms: u64| {
		sink.set_property("broadcast", broadcast);
		sink.set_property("connect-idle-timeout", idle);
		sink.set_property("quic-ping-interval", ms);
		sink.set_property("cache-expiry", ms);
	};
	let assert_set = |broadcast: &str, idle: &str, ms: u64| {
		assert_eq!(sink.property::<String>("broadcast"), broadcast);
		assert_eq!(sink.property::<String>("connect-idle-timeout"), idle);
		assert_eq!(sink.property::<u64>("quic-ping-interval"), ms);
		assert_eq!(sink.property::<u64>("cache-expiry"), ms);
	};
	set("before", "15s", 3_000);
	run.set_state(gst::State::Paused);
	set("after", "20s", 4_000);
	assert_set("before", "15s", 3_000);
	run.set_state(gst::State::Ready);
	set("after", "20s", 4_000);
	assert_set("after", "20s", 4_000);
}

#[test]
fn pad_containers_reach_the_catalog_through_caps() {
	let run = Run::new();
	let [camera, legacy] = run.pads(["camera", "legacy"]);
	camera.set_property("container", MediaContainer::Loc);
	let _catalog = run.start();
	for pad in [&camera, &legacy] {
		assert!(negotiate(pad, &h264_caps()));
		video_frame(pad);
	}
	let snapshot = run.snapshot();
	let container = |track: &str| snapshot.video.renditions.get(track).unwrap().container.clone();
	assert_eq!(container("camera"), hang::catalog::Container::Loc);
	assert_eq!(container("legacy"), hang::catalog::Container::Legacy);
}
