use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use hang::catalog::{AudioCodec, AudioConfig, Container, H264, VideoCodec, VideoConfig};
use moq_net::origin::RouteKind;
use tokio::sync::watch;

use super::{
	DEFAULT_MAX_DELAY, NEXT_AUDIO_PAD_ID, NEXT_VIDEO_PAD_ID, Pads, ResolvedSettings, Session, SessionController,
	TrackKind,
};

type Wire = moq_mux::catalog::hang::Wire;
type Media = moq_mux::container::Producer<Wire>;

/// The longest any wait may take; only a regression reaches it.
const WAIT: Duration = Duration::from_secs(10);

/// The pad-id counters are process-global, so a test reading one has to be the only test
/// allocating while it runs. `cargo test` shares a process across tests (nextest doesn't),
/// and a panic elsewhere shouldn't cascade, hence the poison recovery.
static PAD_IDS: Mutex<()> = Mutex::new(());

fn pad_ids() -> std::sync::MutexGuard<'static, ()> {
	PAD_IDS.lock().unwrap_or_else(|err| err.into_inner())
}

/// Outlast the healthy bar, so losing the session redials rather than ending it.
#[expect(
	clippy::disallowed_methods,
	reason = "the connection's own timers run on the element's runtime, on the host clock"
)]
fn outlast_healthy() {
	std::thread::sleep(crate::connection::TEST_HEALTHY * 2);
}

/// Block on the element's runtime, which is where the readers and sessions run.
fn block_on<T>(what: &str, future: impl Future<Output = T>) -> T {
	super::RUNTIME
		.block_on(async { kio::clock::timeout(WAIT, future).await })
		.unwrap_or_else(|_| panic!("{what}"))
}

/// The readers push from their own tasks, so the element only has to exist and own pads.
fn element() -> super::super::MoqSrc {
	gst::init().unwrap();
	glib::Object::new()
}

/// An origin on the element's runtime, standing in for a relay's.
fn origin() -> moq_net::origin::Producer {
	let _rt = super::RUNTIME.enter();
	moq_tokio::origin::spawn()
}

fn video_rendition() -> VideoConfig {
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0x00,
		level: 0x1f,
		in_band: false,
	});
	config.container = Container::Legacy;
	config
}

fn audio_rendition() -> AudioConfig {
	let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	config.container = Container::Legacy;
	config
}

/// The rendition every [`Publisher`] serves.
fn rendition() -> super::Rendition {
	(TrackKind::Video, "video".to_string())
}

/// The shape of the rendition a reader built by hand plays.
fn shape(warmup: Duration) -> super::Shape {
	super::Shape {
		caps: gst::Caps::new_empty_simple("video/x-h264"),
		container: Container::Legacy,
		track: "video".into(),
		broadcast: None,
		warmup,
	}
}

fn legacy() -> Wire {
	Wire::legacy(moq_mux::container::Kind::Video)
}

/// What reached the element's pads, in order.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
	Pad(String),
	/// A new stream on a kept pad.
	Start(String),
	/// A kept pad's caps, by media type.
	Caps(String, String),
	/// A buffer, by its tag.
	Buffer(String, u8),
	Eos(String),
	/// A segment, by its start.
	Segment(String, i64),
	Removed(String),
}

/// Records what reaches the element's pads, swallowing the buffers since no pad has a peer. A new
/// pad's first stream-start and caps precede its pad-added, so only a kept pad's later ones show.
#[derive(Clone, Default)]
struct Recorder(Arc<(Mutex<Vec<Seen>>, std::sync::Condvar)>);

impl Recorder {
	/// Record `element`'s pads, tagging each buffer as `tag` reads it.
	fn attach(element: &super::super::MoqSrc, tag: fn(&gst::BufferRef) -> u8) -> Self {
		let recorder = Self::default();
		let added = recorder.clone();
		element.connect_pad_added(move |_, pad| {
			let name = pad.name().to_string();
			added.push(Seen::Pad(name.clone()));
			let seen = added.clone();
			pad.add_probe(
				gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
				move |_, info| {
					let name = name.clone();
					match &info.data {
						Some(gst::PadProbeData::Buffer(buffer)) => {
							seen.push(Seen::Buffer(name, tag(buffer)));
							return gst::PadProbeReturn::Drop;
						}
						Some(gst::PadProbeData::Event(event)) => match event.view() {
							gst::EventView::StreamStart(_) => seen.push(Seen::Start(name)),
							gst::EventView::Caps(caps) => {
								let media = caps.caps().structure(0).unwrap().name().to_string();
								seen.push(Seen::Caps(name, media));
							}
							gst::EventView::Eos(_) => seen.push(Seen::Eos(name)),
							gst::EventView::Segment(segment) => {
								seen.push(Seen::Segment(name, segment.segment().start().value()))
							}
							_ => {}
						},
						_ => {}
					}
					gst::PadProbeReturn::Ok
				},
			);
		});
		let removed = recorder.clone();
		element.connect_pad_removed(move |_, pad| removed.push(Seen::Removed(pad.name().to_string())));
		recorder
	}

	fn push(&self, seen: Seen) {
		let (recorded, changed) = &*self.0;
		recorded.lock().unwrap().push(seen);
		changed.notify_all();
	}

	fn seen(&self) -> Vec<Seen> {
		self.0.0.lock().unwrap().clone()
	}

	fn count(&self, matches: impl Fn(&Seen) -> bool) -> usize {
		self.seen().iter().filter(|seen| matches(seen)).count()
	}

	/// Block until what reached the pads gives `done` an answer, returning it. Bounded so a
	/// run that never delivers fails the test with what it saw.
	fn wait<T>(&self, what: &str, done: impl Fn(&[Seen]) -> Option<T>) -> T {
		let (recorded, changed) = &*self.0;
		let (seen, _) = changed
			.wait_timeout_while(recorded.lock().unwrap(), WAIT, |seen| done(seen).is_none())
			.unwrap();
		done(&seen).unwrap_or_else(|| panic!("{what}: {seen:?}"))
	}

	fn await_seen(&self, wanted: Seen) {
		self.wait(&format!("never saw {wanted:?}"), |seen| {
			seen.contains(&wanted).then_some(())
		});
	}

	/// Block until the first pad of `kind` is added, returning its name. Matched by prefix because
	/// the `%u` suffix comes from a process-global counter, so a pad's number depends on what else
	/// the test binary has run.
	fn pad(&self, kind: &str) -> String {
		self.wait(&format!("no {kind} pad ever appeared"), |seen| {
			seen.iter().find_map(|seen| match seen {
				Seen::Pad(pad) if pad.starts_with(kind) => Some(pad.clone()),
				_ => None,
			})
		})
	}

	/// Write `tag` once and block until it reaches a pad, returning that pad. A track keeps
	/// its newest group for a late subscriber, so one write reaches the run whenever it
	/// subscribes, and a pad never sees `tag` twice unless the run replays it.
	fn written(&self, publisher: &mut Publisher, tag: u8) -> String {
		publisher.write(tag);
		self.wait(&format!("{tag} never reached a pad"), |seen| {
			seen.iter().find_map(|seen| match seen {
				Seen::Buffer(pad, buffer) if *buffer == tag => Some(pad.clone()),
				_ => None,
			})
		})
	}

	/// One video pad, never ended: the session held it throughout.
	fn assert_one_pad_held(&self) {
		let seen = self.seen();
		let video = |pad: &String| pad.starts_with("video_");
		assert_eq!(
			self.count(|seen| matches!(seen, Seen::Pad(pad) if video(pad))),
			1,
			"{seen:?}"
		);
		assert_eq!(
			self.count(|seen| matches!(seen, Seen::Eos(pad) if video(pad))),
			0,
			"{seen:?}"
		);
	}

	/// Nothing tagged `old` reached a pad once `new` had: what it came from was let go.
	fn assert_switched(&self, old: u8, new: u8) {
		let seen = self.seen();
		let tagged = |tag: u8| move |seen: &Seen| matches!(seen, Seen::Buffer(_, buffer) if *buffer == tag);
		let last = seen.iter().rposition(tagged(old));
		assert!(
			last < seen.iter().position(tagged(new)),
			"{old} kept playing after {new}: {seen:?}"
		);
	}
}

/// An element, what its pads saw, and at most one run or session feeding them.
struct Rig {
	element: super::super::MoqSrc,
	recorder: Recorder,
	pads: Pads,
	origin: moq_net::origin::Producer,
	max_delay: Duration,
	running: Option<(watch::Sender<bool>, tokio::task::JoinHandle<anyhow::Result<()>>)>,
	_pad_ids: std::sync::MutexGuard<'static, ()>,
}

impl Rig {
	fn new() -> Self {
		Self::tagging(|buffer| buffer.map_readable().unwrap()[0])
	}

	fn tagging(tag: fn(&gst::BufferRef) -> u8) -> Self {
		let _pad_ids = pad_ids();
		let element = element();
		Self {
			recorder: Recorder::attach(&element, tag),
			element,
			pads: Pads::default(),
			origin: origin(),
			max_delay: DEFAULT_MAX_DELAY,
			running: None,
			_pad_ids,
		}
	}

	fn session(&self, shutdown: watch::Receiver<bool>) -> Session {
		Session {
			max_delay: self.max_delay,
			element: self.element.downgrade(),
			pads: self.pads.clone(),
			shutdown,
		}
	}

	fn spawn<F>(&mut self, run: impl FnOnce(Session, watch::Receiver<bool>) -> F)
	where
		F: Future<Output = anyhow::Result<()>> + Send + 'static,
	{
		let (shutdown, stopping) = watch::channel(false);
		let running = super::RUNTIME.spawn(run(self.session(stopping.clone()), stopping));
		self.running = Some((shutdown, running));
	}

	/// Follow `broadcast`'s catalog as one run of a session would.
	fn play(&mut self, broadcast: &moq_net::broadcast::Producer) {
		let source = moq_mux::Source::new(self.origin.consume(), broadcast.consume());
		self.spawn(|session, mut cancel| async move {
			session.follow_catalog(source, Default::default(), &mut cancel).await
		});
	}

	/// Follow `path` on the rig's origin, in place of a relay's.
	fn follow(&mut self, path: &'static str) {
		let origin = self.origin.consume();
		self.spawn(|session, _| async move { session.follow_path(&origin, path, std::future::pending()).await });
	}

	/// The run ends on its own, returning what it did.
	fn ended(&mut self) -> anyhow::Result<()> {
		let (_shutdown, task) = self.running.take().expect("nothing is running");
		block_on("the run never ended", task).unwrap()
	}

	fn stop(&mut self) {
		let (shutdown, _) = self.running.as_ref().expect("nothing is running");
		let _ = shutdown.send(true);
		self.ended().unwrap();
	}

	/// Block until the video reader handed its pad back, having pushed its whole track.
	fn settled(&self) {
		block_on("the reader kept its pad", self.pads.settled(&rendition()));
	}

	/// A reader of `publisher`'s video for `session`, as its follower starts one.
	fn reader(
		&self,
		publisher: &Publisher,
		session: Session,
		stop: watch::Receiver<bool>,
		cancel: watch::Receiver<bool>,
	) -> super::Reader {
		let identity = publisher.broadcast.consume();
		super::Reader {
			playback: super::Playback {
				session,
				broadcast: identity.clone(),
				timelines: Arc::default(),
				stop,
			},
			rendition: rendition(),
			shape: shape(Duration::ZERO),
			identity,
			attached: super::Attached { serial: 1, start: 1 },
			timeline: Arc::default(),
			finished: super::Finished::default(),
			live: Arc::default(),
			cancel,
		}
	}

	/// `publisher`'s catalog changes as `edit` says, and the run acted on it. The catalog consumer
	/// only yields the newest snapshot, so the same update lists another audio rendition: its pad
	/// appears only after the rest was reconciled.
	fn edit(&self, publisher: &mut Publisher, edit: impl FnOnce(&mut moq_mux::catalog::hang::Catalog)) {
		let audio = |seen: &[Seen]| {
			let added = |seen: &&Seen| matches!(seen, Seen::Pad(pad) if pad.starts_with("audio_"));
			seen.iter().filter(added).count()
		};
		let before = audio(&self.recorder.seen());
		// A kept pad would not be added again, so every update takes a name of its own.
		static MARKS: AtomicUsize = AtomicUsize::new(0);
		let mark = format!("mark-{}", MARKS.fetch_add(1, Ordering::Relaxed));
		let track = publisher.track(&mark);
		publisher.edit(|catalog| {
			edit(catalog);
			catalog.audio.renditions.insert(mark, audio_rendition());
		});
		self.recorder.wait("the catalog update never applied", |seen| {
			(audio(seen) > before).then_some(())
		});
		publisher.marks.push(track);
	}
}

/// A broadcast with one video rendition, and what feeds it.
struct Publisher {
	route: Option<moq_net::origin::Route>,
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	/// Taken by [`Self::finish_video`] or an abort.
	video: Option<Media>,
	/// The tracks kept served since they finished.
	finished: Vec<moq_mux::container::Finished<Wire>>,
	/// The tracks [`Rig::edit`] listed.
	marks: Vec<Media>,
	/// What frames are stamped from: the system clock, or the test clock [`rendered`] moves it to.
	clock: gst::Clock,
	/// The `clock` time of timestamp zero.
	start: gst::ClockTime,
}

impl Publisher {
	/// Publish at `room` on `origin` under a fresh identity.
	fn new(origin: &moq_net::origin::Producer) -> Self {
		Self::routed(origin, "room", video_rendition())
	}

	/// The `cam` broadcast a rendition of `room` references as `./cam`.
	fn sibling(origin: &moq_net::origin::Producer) -> Self {
		Self::routed(origin, "cam", video_rendition())
	}

	/// A `room` whose video rendition references the `cam` sibling.
	fn referencing(origin: &moq_net::origin::Producer) -> Self {
		let mut config = video_rendition();
		config.broadcast = Some(moq_net::path::Relative::new("./cam").unwrap());
		Self::routed(origin, "room", config)
	}

	/// Announce `path` once its catalog is built.
	fn routed(origin: &moq_net::origin::Producer, path: &str, config: VideoConfig) -> Self {
		let route = origin.route(path, moq_net::origin::RouteOptions::hidden()).unwrap();
		Self::announced(route, config)
	}

	fn announced(route: moq_net::origin::Route, config: VideoConfig) -> Self {
		let mut publisher = Self::build(route.broadcast().clone(), config);
		route.announce().unwrap();
		publisher.route = Some(route);
		publisher
	}

	/// A broadcast on no origin.
	fn local() -> Self {
		Self::build(moq_net::broadcast::Info::new().produce(), video_rendition())
	}

	fn build(mut broadcast: moq_net::broadcast::Producer, config: VideoConfig) -> Self {
		gst::init().unwrap();
		let clock = gst::SystemClock::obtain();
		let catalog = crate::test::catalog(&mut broadcast);
		let mut publisher = Self {
			route: None,
			broadcast,
			catalog,
			video: None,
			finished: Vec::new(),
			marks: Vec::new(),
			start: clock.time(),
			clock,
		};
		publisher.video = Some(publisher.track("video"));
		publisher.edit(|catalog| {
			catalog.video.renditions.insert("video".into(), config);
		});
		publisher
	}

	fn track(&self, name: &str) -> Media {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		Media::new(self.broadcast.create_track(name, info).unwrap(), legacy())
	}

	fn edit<T>(&mut self, edit: impl FnOnce(&mut moq_mux::catalog::hang::Catalog) -> T) -> T {
		edit(&mut self.catalog.modify(None).unwrap())
	}

	/// Edit the video rendition.
	fn configure(&mut self, edit: impl FnOnce(&mut VideoConfig)) {
		self.edit(|catalog| edit(catalog.video.renditions.get_mut("video").unwrap()));
	}

	/// Write a keyframe whose every byte is `tag`, stamped with the time since publishing so a
	/// synced sink renders it on time, and return that timestamp.
	fn write(&mut self, tag: u8) -> gst::ClockTime {
		let frame = self.frame(tag);
		let pts = gst::ClockTime::from_useconds(frame.timestamp.as_micros().unwrap() as u64);
		self.video.as_mut().unwrap().write(frame).unwrap();
		pts
	}

	/// The keyframe [`Self::write`] writes for `tag`.
	fn frame(&self, tag: u8) -> moq_mux::container::Frame {
		let elapsed = (self.clock.time() - self.start).useconds();
		moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(elapsed).unwrap(),
			bytes::Bytes::from(vec![tag; 64]),
		)
		.with_keyframe(true)
	}

	/// Stamp later frames from `clock`, starting over at zero, unless they already are.
	fn follow(&mut self, clock: &gst::Clock) {
		if self.clock != *clock {
			self.clock = clock.clone();
			self.start = clock.time();
		}
	}

	/// Move the timestamps of later frames `by` ahead.
	fn skip(&mut self, by: Duration) {
		self.start = self.start.saturating_sub(by.try_into().unwrap());
	}

	/// Finish the video track, keeping it served.
	fn finish_video(&mut self) {
		let video = self.video.take().unwrap();
		self.finished.push(video.finish().unwrap());
	}

	/// Finish the catalog and every track it lists.
	fn finish(&mut self) {
		if self.video.is_some() {
			self.finish_video();
		}
		for mark in self.marks.drain(..) {
			self.finished.push(mark.finish().unwrap());
		}
		self.catalog.finish().unwrap();
	}

	/// Block until the video track reads to its end, as a reader reading it does.
	fn await_finished(&self) {
		let broadcast = self.broadcast.consume();
		block_on("the track never finished", async {
			let subscriber = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
			let mut track = moq_mux::container::Consumer::new(subscriber, legacy());
			while track.read().await.unwrap().is_some() {}
		});
	}

	fn withdraw(&self) {
		self.route.as_ref().unwrap().withdraw();
	}

	fn announce(&self) {
		self.route.as_ref().unwrap().announce().unwrap();
	}
}

/// The announcements covering one path, since before anything a test does next.
struct Announced(moq_net::origin::Routes);

impl Announced {
	fn new(origin: &moq_net::origin::Producer, path: &str) -> Self {
		let prefix = moq_net::Prefixes::from(moq_net::Prefix::try_from(path).unwrap());
		Self(origin.consume().scope("", &prefix).unwrap().routes())
	}

	/// Block until the path reports `kind`.
	fn wait(&mut self, kind: RouteKind) {
		block_on("the announcement never arrived", async {
			while self.0.next().await.expect("the origin closed").kind != kind {}
		});
	}
}

/// Block until a consumer asks the broadcast for a track, returning the request unanswered so
/// its subscriber stays parked.
fn requested(dynamic: &mut moq_net::broadcast::Requests) -> moq_net::track::Request {
	block_on("no track was ever requested", dynamic.requested_track()).expect("broadcast closed")
}

/// Block until nothing subscribes to what `demand` follows.
fn unwanted(mut demand: moq_net::track::Demand) {
	block_on("the subscription was never dropped", async {
		while demand.wanted_changed().await.expect("the track is still open") {}
	});
}

/// A refusal or malformed input fails the session, wherever it was judged. A session ending,
/// whatever its code, is the source going away: the connection decides whether it returns.
#[test]
fn a_verdict_is_not_a_lost_source() {
	for err in [
		moq_net::Error::ProtocolViolation,
		moq_net::Error::WrongSize,
		moq_net::Error::Stream(moq_net::StreamError::NotFound),
		moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
		moq_net::Error::Stream(moq_net::StreamError::MalformedTrack),
		moq_net::Error::Stream(moq_net::StreamError::App(1)),
	] {
		assert!(!super::source_lost(&err), "{err:?}");
	}
	for err in [
		moq_net::Error::Closed,
		moq_net::Error::Stream(moq_net::StreamError::Cancel),
		moq_net::Error::Stream(moq_net::StreamError::Unroutable),
		moq_net::Error::Stream(moq_net::StreamError::Session(moq_net::SessionError::Cancel)),
		moq_net::Error::Session(moq_net::SessionError::ProtocolViolation),
		moq_net::Error::Session(moq_net::SessionError::from_code(0x6)),
	] {
		assert!(super::source_lost(&err), "{err:?}");
	}
}

/// A disabled rendition drops out of its reader's plan, each kind on its own, and an enable
/// brings it back. Reconcile against a plan receiver without starting readers.
#[test]
fn disabled_renditions_leave_the_plan() {
	let element = element();
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (_stop, stopped) = watch::channel(false);
	let playback = super::Playback {
		session: Session::new(element.downgrade(), stopped.clone(), DEFAULT_MAX_DELAY),
		broadcast: broadcast.consume(),
		timelines: Arc::default(),
		stop: stopped.clone(),
	};
	let (plan, received) = watch::channel(super::Plan::default());
	let (_empty, empty) = watch::channel(false);
	let mut followers =
		std::collections::HashMap::from([(source.resolve_reference(None).unwrap(), super::Followed { plan, empty })]);
	let mut tasks = tokio::task::JoinSet::new();
	let emptied = Arc::default();
	let mut check = |catalog: &moq_mux::catalog::hang::Catalog, expected: &[(TrackKind, &str)]| {
		super::reconcile(
			catalog,
			&source,
			&playback,
			&mut followers,
			&mut tasks,
			&emptied,
			&stopped,
		);
		assert!(tasks.is_empty(), "the existing follower owns every plan");
		assert_eq!(
			received.borrow().renditions.keys().cloned().collect::<HashSet<_>>(),
			expected.iter().map(|(kind, name)| (*kind, name.to_string())).collect(),
		);
	};
	let mut catalog = moq_mux::catalog::hang::Catalog::default();
	let mut video = video_rendition();
	video.enabled = false;
	let mut audio = audio_rendition();
	audio.enabled = false;
	catalog.video.renditions.insert("main".into(), video);
	catalog.audio.renditions.insert("main".into(), audio);
	check(&catalog, &[]);

	catalog.video.renditions.get_mut("main").unwrap().enabled = true;
	catalog.audio.renditions.get_mut("main").unwrap().enabled = true;
	check(&catalog, &[(TrackKind::Video, "main"), (TrackKind::Audio, "main")]);
	catalog.audio.renditions.get_mut("main").unwrap().enabled = false;
	check(&catalog, &[(TrackKind::Video, "main")]);
	// Its pad ends rather than waiting for a re-enable, and its reader stops without a drain.
	let audio = (TrackKind::Audio, "main".to_string());
	assert!(!playback.session.pads.is_listed(&audio));
	assert!(received.borrow().disabled.contains(&audio));
}

/// A changed warmup alone is the same shape, so it never restarts the reader playing the
/// rendition, while the shape a plan carries holds the new value for the next reader.
#[test]
fn a_warmup_is_not_part_of_the_shape() {
	gst::init().unwrap();
	assert!(shape(Duration::from_millis(300)) == shape(Duration::from_millis(600)));
}

/// Real wire consumers and source pads, with each write acknowledged by a pad probe.
/// No arrival-time guesses: the first acknowledgement fixes which reader won the run.
#[test]
fn audio_and_video_share_a_run_timeline_across_scales_and_restarts() {
	let _pad_ids = pad_ids();
	let element = element();
	let pads = Pads::default();
	let (tx, rx) = mpsc::channel();
	element.connect_pad_added(move |_, pad| {
		let name = pad.name().to_string();
		let tx = tx.clone();
		let segment = Mutex::new(gst::FormattedSegment::<gst::ClockTime>::new());
		pad.add_probe(
			gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
			move |_, info| {
				if let Some(event) = info.event()
					&& let gst::EventView::Segment(event) = event.view()
				{
					*segment.lock().unwrap() = event.segment().downcast_ref::<gst::ClockTime>().unwrap().clone();
				}
				if let Some(buffer) = info.buffer() {
					tx.send((name.clone(), buffer.pts().unwrap(), segment.lock().unwrap().clone()))
						.unwrap();
					return gst::PadProbeReturn::Drop;
				}
				gst::PadProbeReturn::Ok
			},
		);
	});

	for cmaf in [false, true] {
		for audio_first in [false, true] {
			for other_earlier in [false, true] {
				// A second broadcast uses the held pads but must choose a new reference.
				for reference in [10, 100] {
					let mut broadcast = moq_net::broadcast::Info::new().produce();
					let mut catalog = crate::test::catalog(&mut broadcast);
					let mut video = VideoConfig::new(VideoCodec::VP8);
					video.coded_width = Some(16);
					video.coded_height = Some(16);
					let mut audio = audio_rendition();
					let scales = if cmaf { [90_000, 48_000] } else { [1_000_000; 2] };
					if cmaf {
						use moq_mux::container::fmp4::Muxer;
						video.container = Container::Cmaf {
							init: Muxer::video(&video)
								.unwrap()
								.with_timescale(moq_net::Timescale::new(scales[0]).unwrap())
								.unwrap()
								.init()
								.unwrap()
								.unwrap(),
						};
						audio.container = Container::Cmaf {
							init: Muxer::audio(&audio).unwrap().init().unwrap().unwrap(),
						};
					}
					let containers = [
						(&video.container, moq_mux::container::Kind::Video),
						(&audio.container, moq_mux::container::Kind::Audio),
					];
					let mut tracks: Vec<_> = ["video", "audio"]
						.into_iter()
						.zip(containers)
						.zip(scales)
						.map(|((name, (container, kind)), scale)| {
							let track = broadcast
								.create_track(
									name,
									hang::container::track_info(0)
										.with_timescale(moq_net::Timescale::new(scale).unwrap()),
								)
								.unwrap();
							moq_mux::container::Producer::new(
								track,
								moq_mux::catalog::hang::Wire::new(container, kind).unwrap(),
							)
						})
						.collect();
					{
						let mut guard = catalog.modify(None).unwrap();
						guard.video.renditions.insert("video".into(), video);
						guard.audio.renditions.insert("audio".into(), audio);
					}
					let (_shutdown, shutdown) = watch::channel(false);
					let (cancel, mut cancelled) = watch::channel(false);
					let weak = element.downgrade();
					let pads = pads.clone();
					let source = moq_mux::Source::new(origin().consume(), broadcast.consume());
					let session = Session {
						max_delay: DEFAULT_MAX_DELAY,
						element: weak,
						pads,
						shutdown,
					};
					let task = super::RUNTIME
						.spawn(async move { session.follow_catalog(source, Default::default(), &mut cancelled).await });
					let first = usize::from(audio_first);
					let other = 1 - first;
					let mut write = |index: usize, seconds: u64| {
						tracks[index]
							.write(
								moq_mux::container::Frame::new(
									moq_net::Timestamp::from_scale(seconds * scales[index], scales[index]).unwrap(),
									bytes::Bytes::from_static(&[0xf8]),
								)
								.with_keyframe(true)
								.with_duration(Some(
									moq_net::Timestamp::from_scale(scales[index] / 50, scales[index]).unwrap(),
								)),
							)
							.unwrap();
						rx.recv_timeout(Duration::from_secs(10))
							.expect("reader did not deliver frame")
					};
					let (name, pts, segment) = write(first, reference);
					assert!(name.starts_with(if audio_first { "audio" } else { "video" }));
					assert_eq!(pts, gst::ClockTime::from_seconds(reference));
					assert_eq!(segment.start(), Some(pts));
					let other_time = if other_earlier { reference - 1 } else { reference + 1 };
					let (_, other_pts, other_segment) = write(other, other_time);
					assert_eq!(other_pts, gst::ClockTime::from_seconds(other_time));
					assert_eq!(other_segment, segment, "pads chose different run timing");
					if other_earlier {
						assert!(other_pts < other_segment.start().unwrap());
						assert_eq!(other_segment.to_running_time(other_pts), None);
					}
					let (_, a, a_segment) = write(0, reference + 2);
					let (_, b, b_segment) = write(1, reference + 2);
					assert_eq!(a_segment.to_running_time(a), b_segment.to_running_time(b));
					cancel.send(true).unwrap();
					super::RUNTIME.block_on(task).unwrap().unwrap();
				}
			}
		}
	}
}

#[test]
fn rendition_subscribes_on_its_referenced_broadcast() {
	let mut rig = Rig::new();
	let [room, left, right] = ["room", "left", "right"].map(|name| {
		let options = moq_net::origin::RouteOptions::hidden();
		rig.origin.route(name, options).unwrap()
	});
	let [mut local, mut remote, mut replacement] = [&room, &left, &right].map(|route| route.broadcast().requests());
	let mut catalog = crate::test::catalog(&mut room.broadcast().clone());
	let mut reference = |path: &str| {
		let mut config = video_rendition();
		config.broadcast = Some(moq_net::path::Relative::new(path).unwrap());
		config.track = Some("encoded".into());
		let mut guard = catalog.modify(None).unwrap();
		guard.video.renditions.insert("view".into(), config);
	};
	reference("./left");
	for route in [&room, &left, &right] {
		route.announce().unwrap();
	}
	rig.follow("room");
	let (path, request) = block_on("no track was ever requested", async {
		tokio::select! {
			request = local.requested_track() => ("room", request.unwrap()),
			request = remote.requested_track() => ("left", request.unwrap()),
		}
	});
	assert_eq!((path, request.name()), ("left", "encoded"));
	// The ID and wire track stay the same; only its broadcast changes.
	reference("./right");
	assert_eq!(requested(&mut replacement).name(), "encoded");
	rig.stop();
}

/// A catalog can name a rendition its publisher never serves: the browser announces audio a
/// beat before its video encoder configures, and a subscription only resolves once the track
/// info arrives. Such a rendition, whether it parks or is refused by name, must not hold up the
/// ones that do arrive, nor the catalog updates that announce them. Nor may it claim their pad
/// name: pipelines link `moqsrc`'s pads by name, so the first video rendition that actually
/// arrives has to be `video_0`, or `s.video_0 ! ...` never links.
#[test]
fn an_unserved_rendition_does_not_hold_up_the_others() {
	for refused in [false, true] {
		let mut rig = Rig::new();
		let first = NEXT_VIDEO_PAD_ID.load(Ordering::Relaxed);
		let mut publisher = Publisher::local();
		// A live handler is what makes an unserved name park rather than resolve `NotFound`,
		// which is how it behaves over the wire: the publisher just never answers.
		let _parked = (!refused).then(|| publisher.broadcast.requests());
		publisher.configure(|config| config.track = Some("stalled".into()));
		rig.play(&publisher.broadcast);
		rig.edit(&mut publisher, |_| {});

		rig.edit(&mut publisher, |catalog| {
			catalog.video.renditions.insert("served".into(), {
				let mut config = video_rendition();
				config.track = Some("video".into());
				config
			});
		});
		assert_eq!(rig.recorder.written(&mut publisher, 1), format!("video_{first}"));
		rig.stop();
		rig.recorder.assert_one_pad_held();
	}
}

/// A join reaches back as far as the max delay keeps, plus an audio rendition's catalog warmup, so
/// the publisher keeps the media its decoder needs before the start.
#[test]
fn a_rendition_subscribes_with_the_max_delay_and_its_warmup() {
	let warmup = Duration::from_millis(300);
	let mut rig = Rig::new();
	rig.max_delay = Duration::from_secs(5);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let mut catalog = crate::test::catalog(&mut broadcast);
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut audio = audio_rendition();
		audio.warmup = Some(warmup);
		guard.audio.renditions.insert("audio".into(), audio);
		guard.video.renditions.insert("video".into(), video_rendition());
	}
	rig.play(&broadcast);
	let subscribed = [(); 2].map(|_| {
		let request = requested(&mut dynamic);
		let ranges = request.subscription().unwrap().ranges.to_vec();
		(request.name().to_string(), ranges)
	});
	let live = |max| {
		vec![moq_net::track::Range::from(moq_net::track::Start::Live {
			min: None,
			max: Some(max),
		})]
	};
	assert_eq!(
		BTreeMap::from(subscribed),
		BTreeMap::from([
			("audio".to_string(), live(rig.max_delay + warmup)),
			("video".to_string(), live(rig.max_delay)),
		])
	);
	rig.stop();
}

/// A rendition delisted while its reader is still subscribing ends that reader, and answering
/// the subscription afterwards must not resurrect it into a pad. Listing it again starts it
/// anew, since the reader that left is no longer the rendition's.
#[test]
fn a_rendition_delisted_while_subscribing_takes_no_pad_until_relisted() {
	let mut rig = Rig::new();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let mut catalog = crate::test::catalog(&mut broadcast);
	let mut list = |listed: bool| {
		let renditions = listed.then(|| ("stalled".to_string(), video_rendition()));
		catalog.modify(None).unwrap().video.renditions = renditions.into_iter().collect();
	};
	list(true);
	rig.play(&broadcast);

	// Hold the subscription pending, then delist it. The cancelled reader returns out of its
	// subscribe, dropping the only consumer this request has: that edge says the session
	// reconciled the removal.
	let request = requested(&mut dynamic);
	list(false);
	unwanted(request.demand());

	// Only now answer it. The reader is gone, so no later scheduling can produce a pad.
	let _serving = request.accept(moq_net::track::Info::default());
	assert_eq!(rig.recorder.seen(), [], "a cancelled reader still took a pad");

	list(true);
	rig.recorder.pad("video_");
	rig.stop();
}

/// A publisher can name its tracks and then finish the catalog, which reaches the session as a
/// snapshot immediately followed by the track closing. What that snapshot named still has to
/// stream, whether it is the first one or adds to what plays already: a closing catalog must not
/// be read as a reason to drop a subscription that has yet to resolve.
#[test]
fn a_closing_catalog_keeps_the_renditions_it_named() {
	for playing in [false, true] {
		let mut rig = Rig::new();
		let mut publisher = Publisher::local();
		if playing {
			rig.play(&publisher.broadcast);
			rig.recorder.written(&mut publisher, 1);
		}
		let _audio = publisher.track("audio");
		publisher.edit(|catalog| {
			catalog.audio.renditions.insert("audio".into(), audio_rendition());
		});
		publisher.catalog.finish().unwrap();
		if !playing {
			rig.play(&publisher.broadcast);
		}
		rig.recorder.pad("audio_");
		rig.recorder.written(&mut publisher, 2);
		rig.stop();
	}
}

/// The flip side of the test above: a rendition the publisher reserved and never served is
/// answerable once the publisher ends the broadcast, which resolves every name it never
/// filled. That reader must end on its own so the run ends on the media it was serving, and the
/// session can follow the path to its next start. The pad it served is held, not ended: the
/// broadcast is offline, not retired.
#[test]
fn a_rendition_nobody_served_ends_with_the_broadcast() {
	let mut rig = Rig::new();
	let mut publisher = Publisher::local();
	let _reserved = publisher.broadcast.reserve_track("audio").unwrap();
	publisher.edit(|catalog| {
		catalog.audio.renditions.insert("audio".into(), audio_rendition());
	});
	rig.play(&publisher.broadcast);
	rig.recorder.pad("video_");

	publisher.finish();
	publisher.broadcast.close();
	rig.ended().unwrap();
	rig.recorder.assert_one_pad_held();
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Removed(_))), 0);
}

/// A publisher that ends one rendition finishes its track and retires it from the catalog,
/// which is what `moqsink` does on EOS. The two travel on different tracks, so the catalog
/// update can reach the subscriber before the tail of the media does. It must not cut the reader
/// short: the pad owes downstream every frame of the track and an EOS.
///
/// The subscriber's view of that arrival order is reproduced exactly: the head of the track,
/// then the catalog update, then the tail and the clean end. A second update lands while the
/// rendition drains, which must leave it draining.
#[test]
fn a_retired_rendition_drains_to_eos() {
	let mut rig = Rig::new();
	let mut publisher = Publisher::local();
	rig.play(&publisher.broadcast);
	let pad = rig.recorder.written(&mut publisher, 1);
	// The catalog and the broadcast stay open, so nothing else can end the reader.
	rig.edit(&mut publisher, |catalog| catalog.video.renditions.clear());
	rig.edit(&mut publisher, |_| {});
	// The tail continues the group the reader is in.
	for tag in [2, 3] {
		let delta = publisher.frame(tag).with_keyframe(false);
		publisher.video.as_mut().unwrap().write(delta).unwrap();
		rig.recorder.await_seen(Seen::Buffer(pad.clone(), tag));
	}
	publisher.finish_video();
	rig.recorder.await_seen(Seen::Removed(pad.clone()));
	rig.stop();

	let mut video = rig.recorder.seen();
	video.retain(|seen| match seen {
		Seen::Buffer(..) => true,
		Seen::Eos(ended) => *ended == pad,
		_ => false,
	});
	let buffers = [1, 2, 3].map(|tag| Seen::Buffer(pad.clone(), tag));
	assert_eq!(video[..3], buffers);
	assert_eq!(video[3..], [Seen::Eos(pad)]);
}

/// A publisher that delists a rendition without finishing its track and lists it again later
/// (the browser toggling a source) is resuming the same track. The reader that is still reading
/// it carries on under the same pad, and a track that ends while listed keeps its pad without
/// an EOS, since the announcements say whether the broadcast comes back.
#[test]
fn a_relisted_rendition_keeps_its_pad() {
	let mut rig = Rig::new();
	let mut publisher = Publisher::local();
	rig.play(&publisher.broadcast);
	let pad = rig.recorder.written(&mut publisher, 1);
	let listed = publisher.edit(|catalog| catalog.video.renditions.clone());
	rig.edit(&mut publisher, |catalog| catalog.video.renditions.clear());
	rig.edit(&mut publisher, |catalog| catalog.video.renditions = listed);
	assert_eq!(rig.recorder.written(&mut publisher, 2), pad);

	// Everything ends while listed, so the run ends on its own with the pads held.
	publisher.finish();
	rig.ended().unwrap();
	rig.recorder.assert_one_pad_held();
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Buffer(..))), 2);
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Removed(_))), 0);
}

/// A new subscription to a track that is over can replay what the pad already played: a finished
/// one serves its last group, and so does one that failed on an identity still up, as when a relay's
/// copy is cut off by its publisher's session closing. A later catalog update, even one reshaping
/// the rendition, must not start it again. A new rendition over the same track still joins it on a
/// pad of its own.
#[test]
fn a_track_that_is_over_is_not_replayed_after_a_catalog_update() {
	for failed in [false, true] {
		let mut rig = Rig::new();
		let mut publisher = Publisher::local();
		rig.play(&publisher.broadcast);
		let pad = rig.recorder.written(&mut publisher, 1);
		if failed {
			// A drop discards what its readers have yet to take, so it waits for the frame above.
			drop(publisher.video.take());
			rig.settled();
			publisher.video = Some(publisher.track("video"));
			publisher.write(1);
		} else {
			publisher.finish_video();
			rig.settled();
		}

		rig.edit(&mut publisher, |catalog| {
			let mut again = video_rendition();
			again.track = Some("video".into());
			catalog.video.renditions.insert("again".into(), again);
			let video = catalog.video.renditions.get_mut("video").unwrap();
			video.description = Some(bytes::Bytes::from_static(&[1]));
		});
		// The run ends only once every reader drains, a replaying one included.
		publisher.finish();
		rig.ended().unwrap();

		let seen = rig.recorder.seen();
		let started = Seen::Start(pad.clone());
		assert!(!seen.contains(&started), "failed={failed}: {seen:?}");
		let played = |pad: &String| rig.recorder.count(|seen| *seen == Seen::Buffer(pad.clone(), 1));
		assert_eq!(played(&pad), 1, "failed={failed}: {seen:?}");
		let joined = seen.iter().find_map(|seen| match seen {
			Seen::Pad(joined) if joined.starts_with("video_") && *joined != pad => Some(joined),
			_ => None,
		});
		assert_eq!(played(joined.expect("the new rendition took no pad")), 1);
	}
}

/// Settings whose dial goes nowhere, so a stop catches it in flight.
fn unreachable() -> ResolvedSettings {
	ResolvedSettings {
		url: "https://127.0.0.1:1".parse().unwrap(),
		broadcast: "test".into(),
		max_delay: DEFAULT_MAX_DELAY,
		connect: crate::connection::Settings::default().resolve().unwrap().0,
		quic: Default::default(),
	}
}

/// The source retries without a budget, so an outage of any length is ridden out
/// (`relay_loss_reconnects_after_refused_redials` covers the redial itself).
#[test]
fn the_source_retries_without_a_budget() {
	let config = super::connect_config(&unreachable());
	assert_eq!(config.backoff.timeout, Some(moq_tokio::cli::Bound::NONE), "no give-up");
}

/// `quic-keylog` reaches the client's QUIC config, which refuses it without `SSLKEYLOGFILE`.
#[test]
fn keylog_reaches_the_client() {
	if !test_env::Env::without(&["SSLKEYLOGFILE"]).isolate() {
		return;
	}
	let mut connection = crate::connection::Settings::default();
	connection.set("quic-keylog", &true.to_value());
	let keylog = ResolvedSettings {
		quic: connection.resolve().unwrap().1,
		..unreachable()
	};
	let err = super::connect(&keylog)
		.err()
		.expect("a keylog without SSLKEYLOGFILE must be refused");
	assert!(err.to_string().contains("SSLKEYLOGFILE"), "{err}");
	assert!(super::connect(&unreachable()).is_ok());
}

fn is_closed(monitor: &moq_tokio::connection::Monitor) -> bool {
	matches!(monitor.state().phase, moq_tokio::connection::Phase::Closed { .. })
}

/// A session following `room` on the rig's origin in place of a relay's, beside a dial for stop to
/// end.
fn serve(
	element: &super::super::MoqSrc,
	origin: &moq_net::origin::Producer,
) -> (SessionController, moq_tokio::connection::Monitor) {
	let (client, connection, _) = super::connect(&unreachable()).unwrap();
	let monitor = connection.monitor();
	let weak = element.downgrade();
	let origin = origin.consume();
	let session = SessionController::spawn(client, connection, element.downgrade(), move |shutdown| async move {
		Session::new(weak, shutdown, DEFAULT_MAX_DELAY)
			.follow_path(&origin, "room", std::future::pending())
			.await
	});
	(session, monitor)
}

/// A dial still running once the element reached NULL would outlive the state change an application
/// waits on before it exits, wherever that application stops it from.
#[test]
fn stop_returns_after_the_connection_closes() {
	let stopped = |stop: fn(SessionController, super::super::MoqSrc)| {
		let element = element();
		let session = SessionController::start(unreachable(), element.downgrade()).unwrap();
		let connection = session.connection.monitor();
		stop(session, element);
		assert!(is_closed(&connection));
	};
	stopped(|session, element| session.stop(&element));

	// An application driving its own executor can reach NULL from inside it, and executors refuse
	// to nest.
	stopped(|session, element| futures::executor::block_on(async { session.stop(&element) }));

	// A notify or bus sync handler can stop the element from a runtime worker. With the tasks
	// parked, their wakeups land in that worker's own LIFO slot, which no other worker can steal, so
	// blocking the worker outright would never let them run.
	stopped(|session, element| {
		let metrics = super::RUNTIME.metrics();
		// An odd count means that worker is parked.
		while metrics.global_queue_depth() > 0
			|| (0..metrics.num_workers()).any(|worker| metrics.worker_park_unpark_count(worker).is_multiple_of(2))
		{
			std::thread::yield_now();
		}
		let stopping = super::RUNTIME.spawn(async move { session.stop(&element) });
		super::RUNTIME.block_on(stopping).unwrap();
	});

	// The state change itself is what an application waits on, so it has to be the one that stops.
	let element = element();
	element.set_property("url", "https://127.0.0.1:1");
	element.set_property("broadcast", "test");
	element.set_state(gst::State::Paused).expect("start the source");
	let session = |element: &super::super::MoqSrc| {
		let session = element.imp().session.lock().unwrap();
		session.as_ref().unwrap().connection.monitor()
	};
	let connection = session(&element);
	element.set_state(gst::State::Ready).expect("stop the source");
	assert!(is_closed(&connection));
}

/// Block every buffer pushed on `pad`, reporting each as it arrives.
fn block_pushes(pad: &gst::Pad) -> (gst::PadProbeId, mpsc::Receiver<()>) {
	let (blocked, reached) = mpsc::channel();
	let probe = pad.add_probe(gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER, move |_, _| {
		let _ = blocked.send(());
		gst::PadProbeReturn::Ok
	});
	(probe.unwrap(), reached)
}

/// Stop waits for every reader to remove its pad, so a reader held in a push has to be let go
/// first, or stop never returns.
#[test]
fn stop_releases_a_blocked_push() {
	let rig = Rig::new();
	let mut publisher = Publisher::new(&rig.origin);
	let (session, connection) = serve(&rig.element, &rig.origin);
	let pad = rig.element.static_pad(&rig.recorder.pad("video_")).unwrap();
	let (_probe, reached) = block_pushes(&pad);
	publisher.write(0);
	reached.recv_timeout(WAIT).expect("the frame never reached the pad");

	session.stop(&rig.element);
	assert!(pad.parent().is_none(), "the pad outlived stop");
	assert!(is_closed(&connection));
}

/// A reader whose subscription resolves while stop flushes the pads adds its own just after,
/// with its cancel still on the way. A push on that pad must not block stop either.
#[test]
fn a_pad_added_after_stop_flushed_does_not_block() {
	let rig = Rig::new();
	let mut publisher = Publisher::local();
	rig.element.connect_pad_added(|_, pad| {
		block_pushes(pad);
	});
	publisher.write(0);

	let (_cancel, cancel) = watch::channel(false);
	let (_shutdown, shutdown) = watch::channel(true);
	let (_stop, stop) = watch::channel(false);
	rig.pads.list(HashSet::from([rendition()]), &HashSet::new(), &cancel);
	let reader = rig.reader(&publisher, rig.session(shutdown), stop, cancel);
	block_on(
		"a push on a pad added after the flush blocked",
		super::RUNTIME.spawn(reader.run()),
	)
	.unwrap();
}

/// A disable ends the pad even when its reader never hears of it, as when the follower takes
/// the disable and a re-enable as one plan. The reader reports its pad lost, so its follower
/// starts it again on a new pad.
#[test]
fn a_disable_its_reader_missed_cuts_its_play() {
	let rig = Rig::new();
	let mut publisher = Publisher::local();
	let (cancelling, cancel) = watch::channel(false);
	let (_shutdown, shutdown) = watch::channel(false);
	let (_stop, stop) = watch::channel(false);
	let (listed, none) = (HashSet::from([rendition()]), HashSet::new());
	rig.pads.list(listed.clone(), &none, &cancel);
	let reader = rig.reader(&publisher, rig.session(shutdown), stop, cancel);
	let run = super::RUNTIME.spawn(reader.run());
	let pad = rig.recorder.written(&mut publisher, 1);

	rig.pads.list(none.clone(), &listed, &cancelling.subscribe());
	rig.pads.list(listed, &none, &cancelling.subscribe());
	let exit = block_on("the disable never cut the play", run).unwrap();
	assert!(
		matches!(exit, super::Exit::Unlisted),
		"the reader took its pad's end as done"
	);
	rig.recorder.await_seen(Seen::Eos(pad));
}

/// A bus sync or pad handler can stop the element from inside a reader's push. Waiting for the
/// session there would wait on that reader, so stop settles for the connection closing.
#[test]
fn stop_from_its_own_reader_does_not_deadlock() {
	let _pad_ids = pad_ids();
	let element = element();
	let origin = origin();
	let (stopped, returned) = mpsc::channel();
	element.connect_pad_added(move |element, pad| {
		let (weak, stopped) = (element.downgrade(), stopped.clone());
		pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
			weak.upgrade().unwrap().imp().stop_session();
			let _ = stopped.send(());
			gst::PadProbeReturn::Drop
		});
	});
	let mut publisher = Publisher::new(&origin);
	let (session, connection) = serve(&element, &origin);
	*element.imp().session.lock().unwrap() = Some(session);
	publisher.write(0);
	returned
		.recv_timeout(WAIT)
		.expect("stop from the reader never returned");
	assert!(is_closed(&connection));
}

/// A publisher restarted while the old one stays up switches at once, on the same pad, and nothing
/// more from the old broadcast gets through. So does a restart of whatever else serves the media: a
/// prefix route covering the path, here the root, or the sibling a rendition references without
/// naming an identity. One onto another codec sends the pad its new caps, so a pipeline that can't
/// take them fails as not-negotiated instead of going quiet.
#[test]
fn a_restart_switches_on_the_same_pad() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Restart {
		Path,
		Codec,
		Covering,
		Sibling,
	}
	for restart in [Restart::Path, Restart::Codec, Restart::Covering, Restart::Sibling] {
		let mut rig = Rig::new();
		let origin = rig.origin.clone();
		let (path, _room) = match restart {
			Restart::Sibling => ("cam", Some(Publisher::referencing(&origin))),
			_ => ("room", None),
		};
		let options = moq_net::origin::RouteOptions::default();
		let claim = (restart == Restart::Covering).then(|| origin.claim("", options).unwrap());
		let mut old = if let Some(claim) = &claim {
			rig.follow("room");
			block_on("the claim was never asked", async {
				let request = claim.requested().await.unwrap();
				let route = request.route(moq_net::origin::RouteOptions::hidden()).unwrap();
				Publisher::announced(route, video_rendition())
			})
		} else {
			let old = Publisher::routed(&origin, path, video_rendition());
			rig.follow("room");
			old
		};
		let pad = rig.recorder.written(&mut old, 1);

		let mut config = video_rendition();
		if restart == Restart::Codec {
			config = VideoConfig::new(VideoCodec::VP8);
			config.container = Container::Legacy;
		}
		let mut new = Publisher::routed(&origin, path, config);
		assert_eq!(
			rig.recorder.written(&mut new, 2),
			pad,
			"{restart:?} moved to another pad"
		);
		// The old broadcast still writes, but nothing reads it any more.
		old.write(1);
		rig.recorder.written(&mut new, 3);
		rig.stop();

		rig.recorder.assert_switched(1, 2);
		rig.recorder.assert_one_pad_held();
		if restart == Restart::Codec {
			rig.recorder.await_seen(Seen::Caps(pad, "video/x-vp8".into()));
		}
	}
}

/// A claim that never answers must not hold the reader on a stale resolution once a
/// replacement serves the path. Its late refusal cannot end the chosen run.
#[test]
fn a_replacement_supersedes_a_pending_broadcast_request() {
	let mut rig = Rig::new();
	let options = moq_net::origin::RouteOptions::default();
	let pool = rig.origin.claim("", options).unwrap();
	rig.follow("room");
	let pending = block_on("the claim was never asked", pool.requested()).unwrap();
	let mut new = Publisher::new(&rig.origin);
	rig.recorder.written(&mut new, 2);
	pending.reject(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
	rig.recorder.written(&mut new, 3);
	rig.stop();
	rig.recorder.assert_one_pad_held();
}

/// A sibling announced after the catalog starts its rendition, and however it leaves holds the pad:
/// its next identity starts a new stream there.
#[test]
fn a_late_siblings_next_identity_plays_on_the_same_pad() {
	#[derive(Clone, Copy, Debug)]
	enum Leave {
		Ended,
		/// Its track finished while the identity stays up, whether or not the reader got there yet.
		Finishing,
		Finished,
	}
	for leave in [Leave::Ended, Leave::Finishing, Leave::Finished] {
		let mut rig = Rig::new();
		let _room = Publisher::referencing(&rig.origin);
		rig.follow("room");
		let mut announced = Announced::new(&rig.origin, "cam");
		let mut first = Publisher::sibling(&rig.origin);
		let pad = rig.recorder.written(&mut first, 1);
		let _held = match leave {
			Leave::Ended => {
				announced.wait(RouteKind::Start);
				drop(first);
				announced.wait(RouteKind::End);
				None
			}
			Leave::Finishing => {
				first.finish_video();
				Some(first)
			}
			Leave::Finished => {
				first.finish_video();
				first.await_finished();
				Some(first)
			}
		};

		let mut second = Publisher::sibling(&rig.origin);
		assert_eq!(
			rig.recorder.written(&mut second, 2),
			pad,
			"{leave:?} moved to another pad"
		);
		rig.stop();
		assert_eq!(
			rig.recorder.count(|seen| *seen == Seen::Start(pad.clone())),
			1,
			"{leave:?}"
		);
		rig.recorder.assert_one_pad_held();
	}
}

/// A rendition that joins a sibling identity after another started on it shares that identity's
/// timeline, so both map the identity's timestamps to one running time.
#[test]
fn a_rendition_joining_a_sibling_identity_shares_its_timeline() {
	let mut rig = Rig::new();
	let mut room = Publisher::referencing(&rig.origin);
	rig.follow("room");

	// A replacement starts a timeline of its own, which its first frame on `first` fixes.
	let mut old = Publisher::sibling(&rig.origin);
	old.skip(Duration::from_secs(10));
	let first = rig.recorder.written(&mut old, 1);
	let mut new = Publisher::sibling(&rig.origin);
	assert_eq!(rig.recorder.written(&mut new, 2), first);
	let recorder = rig.recorder.clone();
	let segment = |pad: &String| {
		recorder.seen().into_iter().rev().find_map(|seen| match seen {
			Seen::Segment(segmented, start) if segmented == *pad => Some(start),
			_ => None,
		})
	};
	let before = segment(&first);
	// The catalog returns while the replacement camera keeps publishing. Its new
	// follower must keep the camera's segment, well before the original camera's.
	room.withdraw();
	block_on("the source never went offline", rig.element.imp().offline.notified());
	room.announce();
	recorder.wait("the camera never resumed", |seen| {
		(seen.iter().filter(|event| matches!(event, Seen::Start(_))).count() >= 2).then_some(())
	});
	// Media past the subscription's one second of delay makes the groups before it stale, so
	// the joining rendition starts on a later frame than `first` did.
	recorder.written(&mut new, 3);
	new.skip(Duration::from_secs(2));
	recorder.written(&mut new, 4);

	room.edit(|catalog| {
		let mut again = catalog.video.renditions["video"].clone();
		again.track = Some("video".into());
		catalog.video.renditions.insert("again".into(), again);
	});
	new.write(5);
	let second = recorder.wait("the joining rendition never played", |seen| {
		seen.iter().find_map(|seen| match seen {
			Seen::Buffer(pad, 5) if *pad != first => Some(pad.clone()),
			_ => None,
		})
	});
	rig.stop();
	assert_eq!(segment(&first), before, "the catalog return reset the camera");
	assert_eq!(
		segment(&second),
		segment(&first),
		"the joining rendition mapped the identity on its own: {:?}",
		recorder.seen()
	);
	drop(old);
}

/// The same sibling identity announced again resumes its state, whether or not its end reached
/// the follower first: a track it finished does not replay on its pad.
#[test]
fn a_reannounced_sibling_identity_does_not_replay_its_finish() {
	let mut rig = Rig::new();
	let _room = Publisher::referencing(&rig.origin);
	rig.follow("room");
	let mut announced = Announced::new(&rig.origin, "cam");
	let mut first = Publisher::sibling(&rig.origin);
	let pad = rig.recorder.written(&mut first, 1);
	first.finish_video();
	first.await_finished();
	announced.wait(RouteKind::Start);
	first.withdraw();
	announced.wait(RouteKind::End);
	first.announce();
	announced.wait(RouteKind::Start);

	let mut second = Publisher::sibling(&rig.origin);
	assert_eq!(rig.recorder.written(&mut second, 2), pad);
	rig.stop();
	assert_eq!(
		rig.recorder.count(|seen| *seen == Seen::Start(pad.clone())),
		1,
		"only the next identity starts a stream on the pad"
	);
	rig.recorder.assert_one_pad_held();
}

/// A track's end read after its identity closed is still recorded, with or without a cancel
/// alongside it: the same identity announced again would replay its last group to a new
/// subscription.
#[test]
fn an_end_read_after_its_identity_closed_is_recorded() {
	let element = element();
	for cancelled in [false, true] {
		let mut publisher = Publisher::local();
		let video = publisher.video.as_ref().unwrap();
		let track = moq_mux::container::Consumer::new(video.consume(), legacy());
		publisher.finish_video();
		let identity = publisher.broadcast.consume();
		publisher.broadcast.close();
		assert!(identity.is_closed());

		let finished = super::Finished::default();
		let (_cancelling, cancel) = watch::channel(cancelled);
		let (_shutdown, shutdown) = watch::channel(false);
		let play = super::Play {
			element: element.downgrade(),
			shape: shape(Duration::ZERO),
			track,
			identity,
			attached: super::Attached { serial: 1, start: 1 },
			timeline: Arc::default(),
			finished: finished.clone(),
			live: Arc::default(),
			cancel,
			shutdown,
		};
		let pad = gst::Pad::builder(gst::PadDirection::Src).build();
		super::RUNTIME.block_on(play.stream(&pad, &rendition(), &mut None));
		assert!(
			finished.contains(&rendition(), "video", super::Attached { serial: 1, start: 2 }),
			"the end was not recorded for the identity's next start (cancelled: {cancelled})"
		);
	}
}

/// A track failing may be its identity going away before the identity reports closed, as a
/// relay's copy does when its publisher's session closes, so the same identity announced again
/// plays the track's later groups on its pad.
#[test]
fn a_reannounced_sibling_identity_plays_a_track_that_failed() {
	let mut rig = Rig::new();
	let _room = Publisher::referencing(&rig.origin);
	rig.follow("room");
	let mut announced = Announced::new(&rig.origin, "cam");
	let mut cam = Publisher::sibling(&rig.origin);
	let pad = rig.recorder.written(&mut cam, 1);
	announced.wait(RouteKind::Start);
	// The pad plays out the failure while the identity is still announced.
	drop(cam.video.take());
	rig.settled();
	cam.withdraw();
	announced.wait(RouteKind::End);

	// The returning identity serves the track again, from a later group.
	cam.video = Some(cam.track("video"));
	cam.announce();
	assert_eq!(rig.recorder.written(&mut cam, 2), pad);
	rig.stop();
	rig.recorder.assert_one_pad_held();
}

/// A sibling the catalog stopped reading is let go: once the catalog closes, the run ends while
/// both broadcasts stay up.
#[test]
fn a_sibling_no_rendition_reads_does_not_outlive_its_catalog() {
	let mut rig = Rig::new();
	let mut room = Publisher::referencing(&rig.origin);
	rig.play(&room.broadcast);
	let mut cam = Publisher::sibling(&rig.origin);
	let pad = rig.recorder.written(&mut cam, 1);
	// The delisted rendition plays out its track before its pad retires.
	room.edit(|catalog| catalog.video.renditions.clear());
	cam.finish_video();
	rig.recorder.await_seen(Seen::Removed(pad));

	room.catalog.finish().unwrap();
	rig.ended().unwrap();
}

/// A catalog finished while its broadcast stays up still follows its siblings: the next
/// identity plays on the same pad, until the catalog's broadcast ends.
#[test]
fn a_sibling_is_followed_past_its_catalogs_close() {
	let mut rig = Rig::new();
	let mut room = Publisher::referencing(&rig.origin);
	rig.follow("room");
	let mut announced = Announced::new(&rig.origin, "cam");
	let mut first = Publisher::sibling(&rig.origin);
	let pad = rig.recorder.written(&mut first, 1);
	room.catalog.finish().unwrap();
	announced.wait(RouteKind::Start);
	drop(first);
	announced.wait(RouteKind::End);

	let mut second = Publisher::sibling(&rig.origin);
	assert_eq!(rig.recorder.written(&mut second, 2), pad);

	// The catalog's broadcast ending lets go of the sibling it read.
	let demand = second.video.as_ref().unwrap().demand();
	drop(room);
	unwanted(demand);
	rig.stop();
	rig.recorder.assert_one_pad_held();
}

/// A sibling rendition delisted while it plays and listed again before its track finishes stays
/// with the reader that drained it: the finished track does not replay on its pad, and the
/// next identity plays there.
#[test]
fn a_sibling_rendition_relisted_while_draining_does_not_replay_its_finish() {
	let mut rig = Rig::new();
	let mut room = Publisher::referencing(&rig.origin);
	rig.follow("room");
	let mut first = Publisher::sibling(&rig.origin);
	let pad = rig.recorder.written(&mut first, 1);
	let listed = room.edit(|catalog| catalog.video.renditions.clone());
	rig.edit(&mut room, |catalog| catalog.video.renditions.clear());
	rig.edit(&mut room, |catalog| catalog.video.renditions = listed);

	first.finish_video();
	first.await_finished();
	let mut second = Publisher::sibling(&rig.origin);
	assert_eq!(rig.recorder.written(&mut second, 2), pad);
	rig.stop();
	assert_eq!(rig.recorder.count(|seen| *seen == Seen::Start(pad.clone())), 1);
	rig.recorder.assert_one_pad_held();
}

/// A rendition delisted while its sibling is offline ends its idle pad, and the sibling's next
/// identity plays nothing on it. Listed again, before or after that identity starts, it follows it
/// on a new pad.
#[test]
fn a_delisted_sibling_rendition_follows_the_next_identity_only_once_relisted() {
	for relisted_first in [false, true] {
		let mut rig = Rig::new();
		let mut room = Publisher::referencing(&rig.origin);
		rig.follow("room");
		let mut announced = Announced::new(&rig.origin, "cam");
		let mut first = Publisher::sibling(&rig.origin);
		let pad = rig.recorder.written(&mut first, 1);
		announced.wait(RouteKind::Start);
		drop(first);
		announced.wait(RouteKind::End);

		let listed = room.edit(|catalog| std::mem::take(&mut catalog.video.renditions));
		rig.recorder.await_seen(Seen::Eos(pad.clone()));
		if relisted_first {
			room.edit(|catalog| catalog.video.renditions = listed.clone());
		}
		let mut second = Publisher::sibling(&rig.origin);
		announced.wait(RouteKind::Start);
		if !relisted_first {
			second.write(2);
			rig.edit(&mut room, |_| {});
			assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Buffer(_, 2))), 0);
			room.edit(|catalog| catalog.video.renditions = listed);
		}
		assert_ne!(rig.recorder.written(&mut second, 3), pad, "the ended pad came back");
		rig.stop();
	}
}

/// A rendition the catalog moves to another track, in its broadcast and then in a sibling one,
/// plays on from it on the same pad, and nothing more from the track it left gets through.
#[test]
fn a_moved_rendition_plays_on_the_same_pad() {
	let mut rig = Rig::new();
	let mut room = Publisher::new(&rig.origin);
	rig.follow("room");
	let pad = rig.recorder.written(&mut room, 1);

	// Moved to another track of the broadcast, which the publisher writes from now on.
	let mut left = room.video.replace(room.track("moved")).unwrap();
	room.configure(|config| config.track = Some("moved".into()));
	assert_eq!(rig.recorder.written(&mut room, 2), pad, "the move took another pad");
	left.write(room.frame(1)).unwrap();
	rig.recorder.written(&mut room, 3);

	// Moved to a sibling broadcast on the same clock.
	let mut cam = Publisher::sibling(&rig.origin);
	cam.start = room.start;
	room.configure(|config| {
		config.track = None;
		config.broadcast = Some(moq_net::path::Relative::new("./cam").unwrap());
	});
	assert_eq!(rig.recorder.written(&mut cam, 4), pad, "the move took another pad");
	room.write(3);
	rig.recorder.written(&mut cam, 5);
	rig.stop();

	rig.recorder.assert_switched(1, 2);
	rig.recorder.assert_switched(3, 4);
	rig.recorder.assert_one_pad_held();
}

/// Re-pricing the same identity is an update, which the run rides out without a new stream.
#[test]
fn an_update_keeps_the_run() {
	let mut rig = Rig::new();
	let mut publisher = Publisher::new(&rig.origin);
	let mut announced = Announced::new(&rig.origin, "room");
	announced.wait(RouteKind::Start);
	rig.follow("room");
	rig.recorder.written(&mut publisher, 1);
	publisher.route.as_ref().unwrap().set_cost(5).unwrap();
	announced.wait(RouteKind::Update);
	rig.recorder.written(&mut publisher, 2);
	rig.stop();
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Start(_))), 0);
	rig.recorder.assert_one_pad_held();
}

/// Disabling a rendition ends its reader and its pad with an EOS, holding nothing for a
/// re-enable, which takes a new pad from a fresh subscription like any added rendition. That holds
/// even when the rendition is re-enabled while a push on the pad is still blocked downstream, so its
/// actor takes both catalog updates only once the push returns.
#[test]
fn a_disabled_rendition_ends_its_pad() {
	for blocked in [false, true] {
		let mut rig = Rig::new();
		let mut publisher = Publisher::new(&rig.origin);
		rig.follow("room");
		let pad = rig.recorder.written(&mut publisher, 1);
		let set = |publisher: &mut Publisher, enabled: bool| {
			rig.edit(publisher, |catalog| {
				catalog.video.renditions.get_mut("video").unwrap().enabled = enabled;
			});
			assert_eq!(rig.pads.is_listed(&rendition()), enabled);
		};
		if blocked {
			let blocking = rig.element.static_pad(&pad).unwrap();
			let (probe, reached) = block_pushes(&blocking);
			publisher.write(2);
			reached.recv_timeout(WAIT).expect("the frame never reached the pad");
			set(&mut publisher, false);
			set(&mut publisher, true);
			blocking.remove_probe(probe);
		} else {
			set(&mut publisher, false);
		}
		rig.recorder.await_seen(Seen::Eos(pad.clone()));
		rig.recorder.await_seen(Seen::Removed(pad.clone()));
		if !blocked {
			set(&mut publisher, true);
		}
		let next = rig.recorder.written(&mut publisher, 3);
		assert_ne!(next, pad, "the re-enable reused the ended pad");
		rig.stop();

		let seen = rig.recorder.seen();
		let started = Seen::Start(pad);
		assert!(!seen.contains(&started), "the ended pad started again: {seen:?}");
	}
}

/// However a publisher leaves, its pad is held without an EOS until the path is announced again, and
/// the next broadcast resumes on it. One that stops ends its media, a beat later its catalog, then
/// its announcement. Or the announcement ends first: the route goes while its tracks carry on, and
/// the source goes later without finishing them.
#[test]
fn the_next_broadcast_resumes_on_the_same_pad() {
	for finished in [true, false] {
		let mut rig = Rig::new();
		let mut old = Publisher::new(&rig.origin);
		let mut announced = Announced::new(&rig.origin, "room");
		announced.wait(RouteKind::Start);
		rig.follow("room");
		let pad = rig.recorder.written(&mut old, 1);
		if finished {
			old.finish_video();
			rig.settled();
			old.catalog.finish().unwrap();
			drop(old);
			announced.wait(RouteKind::End);
		} else {
			old.withdraw();
			announced.wait(RouteKind::End);
			drop(old);
		}

		let mut new = Publisher::new(&rig.origin);
		assert_eq!(rig.recorder.written(&mut new, 2), pad, "finished={finished}");
		rig.stop();
		rig.recorder.assert_one_pad_held();
	}
}

/// Restarts, reconnects, and catalog churn interleave on one pad. Each round a new publisher
/// takes over while the last is still up, its rendition is delisted and listed again, and its
/// route drops and returns as across a reconnect. The pad's actor takes each play, idle, and
/// retirement in turn, so every round lands on the first pad and none ends it.
#[test]
fn restarts_under_reconnects_interleave_on_one_pad() {
	let mut rig = Rig::new();
	let mut current = Publisher::new(&rig.origin);
	rig.follow("room");
	let pad = rig.recorder.written(&mut current, 1);
	for round in 0..4u8 {
		let tag = 2 + round * 3;
		let mut next = Publisher::new(&rig.origin);
		let written = rig.recorder.written(&mut next, tag);
		assert_eq!(written, pad, "round {round}: the restart moved pads");
		drop(current);

		let listed = next.edit(|catalog| std::mem::take(&mut catalog.video.renditions));
		rig.edit(&mut next, |catalog| catalog.video.renditions = listed);
		let written = rig.recorder.written(&mut next, tag + 1);
		assert_eq!(written, pad, "round {round}: the relist moved pads");

		let mut announced = Announced::new(&rig.origin, "room");
		announced.wait(RouteKind::Start);
		next.withdraw();
		announced.wait(RouteKind::End);
		next.announce();
		let written = rig.recorder.written(&mut next, tag + 2);
		assert_eq!(written, pad, "round {round}: the reconnect moved pads");
		current = next;
	}
	rig.stop();
	rig.recorder.assert_one_pad_held();
}

/// A replaced publisher can disappear after resolution but before the run subscribes to its
/// catalog. Losing it here holds the pads just like losing it during a catalog read.
#[test]
fn a_broadcast_ending_before_catalog_subscribe_is_a_lost_source() {
	let rig = Rig::new();
	let publisher = Publisher::new(&rig.origin);
	let source = moq_mux::Source::new(rig.origin.consume(), publisher.broadcast.consume());
	drop(publisher);
	let (_shutdown, mut shutdown) = watch::channel(false);
	let session = rig.session(shutdown.clone());
	let result = super::RUNTIME.block_on(session.follow_catalog(source, Default::default(), &mut shutdown));
	assert!(result.is_ok(), "{result:?}");
}

/// A broadcast with no catalog refuses it, which no restart fixes, so the session fails
/// loudly instead of holding its pads.
#[test]
fn a_refused_catalog_fails_the_session() {
	let mut rig = Rig::new();
	let options = moq_net::origin::RouteOptions::default();
	let _route = rig.origin.route("room", options).unwrap();
	rig.follow("room");
	let err = rig.ended().expect_err("the refusal did not fail the session");
	// The catalog consumer subscribes itself, so the refusal surfaces from its first read.
	assert!(
		matches!(
			err.downcast_ref::<moq_mux::Error>(),
			Some(moq_mux::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::NotFound
			)))
		),
		"{err:?}"
	);
}

/// What a [`Relay`] does with each new session.
#[derive(Clone, Copy)]
enum Admit {
	Serve,
	/// Drop the connection unanswered, as a relay that is down would.
	Down,
	/// Reject the session as forbidden.
	Refuse,
}

/// A relay on loopback: an origin served over plain TCP to every session, which may also
/// publish into it.
struct Relay {
	origin: moq_net::origin::Producer,
	url: url::Url,
	task: tokio::task::JoinHandle<()>,
	close: tokio::sync::mpsc::UnboundedSender<moq_net::Error>,
	/// Set before a `close` so the redial meets it. The listener stays bound throughout:
	/// rebinding a freed port races its release and other tests binding port 0.
	admit: Arc<Mutex<Admit>>,
	/// Dials dropped while [`Admit::Down`] or refused while [`Admit::Refuse`], and a wakeup for each.
	dropped: watch::Sender<usize>,
}

impl Relay {
	fn new() -> Self {
		kio::clock::host_time();
		super::RUNTIME.block_on(async {
			// A relay carries what one session publishes to another, which lite-07 does only
			// from a proxying origin.
			let mut origin_config = moq_net::origin::Config::default();
			origin_config.proxy = true;
			let origin = moq_tokio::origin::spawn_config(origin_config);
			let mut config = moq_tokio::listen::Config::default();
			config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
			let mut server = config.init(Default::default()).unwrap().listen().await.unwrap();
			let port = server.tcp_local_addr().unwrap().port();
			let serving = origin.clone();
			let admit = Arc::new(Mutex::new(Admit::Serve));
			let admitting = admit.clone();
			let dropped = watch::Sender::new(0);
			let dropping = dropped.clone();
			let (close, mut closing) = tokio::sync::mpsc::unbounded_channel::<moq_net::Error>();
			let task = tokio::spawn(async move {
				let mut sessions: Vec<moq_net::Session> = Vec::new();
				loop {
					tokio::select! {
						Some(err) = closing.recv() => {
							for session in &sessions { session.abort(err.clone()); }
						}
						request = server.accept() => {
							let Ok(request) = request else { break };
							let admit = *admitting.lock().unwrap();
							match admit {
								Admit::Serve => {
									if let Ok(session) = request.with_publisher(&serving).with_subscriber(serving.clone()).ok().await {
										sessions.push(session);
									}
								}
								Admit::Down => {
									drop(request);
									dropping.send_modify(|dropped| *dropped += 1);
								}
								Admit::Refuse => {
									request.reject(moq_net::SessionError::Unauthorized);
									dropping.send_modify(|dropped| *dropped += 1);
								}
							}
						}
					}
				}
			});
			Self {
				origin,
				url: format!("tcp://127.0.0.1:{port}/").parse().unwrap(),
				task,
				close,
				admit,
				dropped,
			}
		})
	}

	fn admit(&self, admit: Admit) {
		*self.admit.lock().unwrap() = admit;
	}

	/// End every session with `err`, and meet the redials as `admit` says.
	fn interrupt(&self, admit: Admit, err: moq_net::Error) {
		self.admit(admit);
		self.close.send(err).unwrap();
	}

	/// Block until `count` dials were dropped or refused.
	fn turned_away(&self, count: usize) {
		let mut dropped = self.dropped.subscribe();
		let dropped = dropped.wait_for(|dropped| *dropped >= count);
		let _ = super::RUNTIME
			.block_on(async { kio::clock::timeout(Duration::from_secs(30), dropped).await })
			.expect("the elements stopped redialing")
			.unwrap();
	}

	fn stop(mut self) {
		self.task.abort();
		let _ = super::RUNTIME.block_on(&mut self.task);
	}
}

impl Drop for Relay {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Makes both elements available to pipeline descriptions.
fn register() {
	static REGISTER: std::sync::Once = std::sync::Once::new();
	gst::init().unwrap();
	REGISTER.call_once(|| {
		gst::Element::register(None, "moqsrc", gst::Rank::NONE, super::super::MoqSrc::static_type()).unwrap();
		gst::Element::register(None, "moqsink", gst::Rank::NONE, crate::sink::MoqSink::static_type()).unwrap();
	});
}

/// `moqsrc` playing `room` from `url`, its first video pad linked by name to a synced sink
/// that drops anything more than 100ms late, posting a QoS message for each drop, on a test
/// clock that moves only when the test moves it.
fn pipeline(url: &url::Url) -> (gst::Pipeline, gst::Element) {
	register();
	let first = NEXT_VIDEO_PAD_ID.load(Ordering::Relaxed);
	let pipeline = gst::parse::launch(&format!(
		"moqsrc name=src url={url} broadcast=room \
		 src.video_{first} ! appsink name=sink sync=true max-lateness=100000000 qos=true"
	))
	.unwrap()
	.downcast::<gst::Pipeline>()
	.unwrap();
	pipeline.use_clock(Some(&gst_check::TestClock::new()));
	let sink = pipeline.by_name("sink").unwrap();
	pipeline.set_state(gst::State::Playing).unwrap();
	(pipeline, sink)
}

/// The test clock [`pipeline`] runs `sink` on.
fn test_clock(sink: &gst::Element) -> gst_check::TestClock {
	sink.parent()
		.and_downcast::<gst::Pipeline>()
		.unwrap()
		.pipeline_clock()
		.downcast()
		.unwrap()
}

/// What the sink did with a buffer the test clock released.
enum Outcome {
	Rendered { tagged: bool, pts: Option<gst::ClockTime> },
	Dropped { pts: Option<gst::ClockTime> },
}

/// Keep writing `tag` until the sink renders it, then check it renders every frame after.
/// A sink renders a late frame when nothing rendered for a second, so one frame proves
/// nothing about lateness.
///
/// The publisher stamps frames from the pipeline's test clock, which stands still while a
/// frame travels, so a frame is late only when moqsrc placed it wrong, however long it took
/// to arrive. A wait past the current stamp would add playback delay.
fn rendered(sink: &gst::Element, publisher: &mut Publisher, tag: u8) {
	const FRAMES: usize = 10;
	let clock = test_clock(sink);
	publisher.follow(clock.upcast_ref());

	// A test clock holds every wait, even a late one, until the test releases it, and the
	// sink then renders the buffer or drops it as late. Each release waits for that outcome:
	// a sample awaited for a fixed time is missed whenever the host is slow, which pairs every
	// later release with the sample before its own.
	let (outcome, outcomes) = mpsc::channel();
	let rendering = outcome.clone();
	sink.set_property("emit-signals", true);
	let samples = sink.connect("new-sample", false, move |args| {
		let sink = args[0].get::<gst::Element>().unwrap();
		let sample = sink.emit_by_name::<Option<gst::Sample>>("pull-sample", &[]).unwrap();
		let buffer = sample.buffer().unwrap();
		let tagged = buffer.map_readable().unwrap()[0] == tag;
		let _ = rendering.send(Outcome::Rendered {
			tagged,
			pts: buffer.pts(),
		});
		Some(gst::FlowReturn::Ok.to_value())
	});
	let bus = sink.parent().and_downcast::<gst::Pipeline>().unwrap().bus().unwrap();
	let dropping = sink.clone();
	bus.set_sync_handler(move |_, message| {
		if let gst::MessageView::Qos(qos) = message.view()
			&& qos.src() == Some(dropping.upcast_ref())
		{
			let (_, _, _, pts, _) = qos.get();
			let _ = outcome.send(Outcome::Dropped { pts });
		}
		gst::BusSyncReply::Pass
	});

	// Release the clock wait the next buffer starts, then report what the sink did with it.
	let release = |timeout: Duration| {
		let (waiting, _) = clock.timed_wait_for_multiple_pending_ids(1, timeout.as_millis() as u32);
		if !waiting {
			return None;
		}
		let due = clock.next_entry_time().unwrap();
		assert!(due <= clock.time(), "sink waits until {due} at {}", clock.time());
		clock.process_next_clock_id().unwrap();
		let outcome = outcomes
			.recv_timeout(Duration::from_secs(10))
			.expect("the sink neither rendered nor dropped a released buffer");
		Some(outcome)
	};

	let mut reached = false;
	for _ in 0..200 {
		publisher.write(tag);
		while let Some(outcome) = release(Duration::from_millis(50)) {
			reached |= matches!(outcome, Outcome::Rendered { tagged: true, .. });
		}
		if reached {
			break;
		}
	}
	assert!(reached, "{tag} never rendered");

	for frame in 0..FRAMES {
		clock.set_time(clock.time() + gst::ClockTime::from_mseconds(50));
		let pts = Some(publisher.write(tag));
		// Earlier frames still arriving reach the sink before it, rendered or dropped.
		loop {
			match release(Duration::from_secs(10)) {
				None => panic!("{tag} never reached the sink: {frame} of {FRAMES} rendered"),
				Some(Outcome::Rendered { tagged: true, pts: at }) if at == pts => break,
				Some(Outcome::Dropped { pts: at }) if at == pts => {
					panic!("the sink dropped {tag} as late: {frame} of {FRAMES} rendered")
				}
				Some(_) => {}
			}
		}
	}

	bus.unset_sync_handler();
	sink.disconnect(samples);
	sink.set_property("emit-signals", false);
}

/// The pipeline played on one video pad with nothing on the bus.
fn assert_played_cleanly(pipeline: gst::Pipeline) {
	let error = pipeline.bus().unwrap().pop_filtered(&[gst::MessageType::Error]);
	let video = pipeline
		.by_name("src")
		.unwrap()
		.src_pads()
		.into_iter()
		.filter(|pad| pad.name().starts_with("video_"))
		.count();
	pipeline.set_state(gst::State::Null).unwrap();
	assert!(error.is_none(), "{error:?}");
	assert_eq!(video, 1, "the switch took another pad");
}

/// A `moqsink` publishing `room` to `relay`.
struct Sink(crate::sink::MoqSink);

impl Sink {
	fn new(relay: &Relay) -> Self {
		let sink = glib::Object::builder::<crate::sink::MoqSink>()
			.property("url", relay.url.as_str())
			.property("broadcast", "room")
			.build();
		Self(sink)
	}

	fn pad(&self, track: &str) -> gst::Pad {
		let pad = self.0.request_pad_simple("sink_%u").unwrap();
		pad.set_property("track", track);
		pad
	}

	/// Start a stream of `caps` on `pad`.
	fn negotiate(pad: &gst::Pad, caps: gst::Caps) {
		let segment = gst::FormattedSegment::<gst::ClockTime>::new();
		assert!(pad.send_event(gst::event::StreamStart::new("stream")));
		assert!(pad.send_event(gst::event::Caps::new(&caps)));
		assert!(pad.send_event(gst::event::Segment::new(&segment)));
	}

	fn push(pad: &gst::Pad, data: bytes::Bytes, pts: gst::ClockTime) {
		let mut frame = gst::Buffer::from_slice(data);
		frame.get_mut().unwrap().set_pts(pts);
		assert_eq!(pad.chain(frame), Ok(gst::FlowSuccess::Ok));
	}

	fn h264() -> gst::Caps {
		gst::Caps::builder("video/x-h264")
			.field("stream-format", "byte-stream")
			.field("alignment", "au")
			.build()
	}
}

/// Both elements keep their sessions alive across an outage that refuses several redials.
/// `the_source_retries_without_a_budget` and the sink's `startup_properties_reach_the_session` pin
/// that no budget ever ends the retrying.
#[test]
fn relay_loss_reconnects_after_refused_redials() {
	let _pad_ids = pad_ids();
	let relay = Relay::new();
	let (pipeline, output) = pipeline(&relay.url);
	// This checks reconnecting, not timing, and moqsink stamps from the wall clock, which the
	// pipeline's test clock never reaches.
	output.set_property("sync", false);
	let sink = Sink::new(&relay);
	let video = sink.pad("video");
	sink.0.set_state(gst::State::Paused).unwrap();
	Sink::negotiate(&video, Sink::h264());
	let start = kio::clock::now();
	let pull =
		|wait: Duration| output.emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&(wait.as_nanos() as u64)]);
	let play = || {
		for _ in 0..200 {
			let pts = gst::ClockTime::from_nseconds(start.elapsed().as_nanos() as u64);
			Sink::push(&video, crate::sink::h264_keyframe_au(), pts);
			if pull(Duration::from_millis(50)).is_some() {
				return;
			}
		}
		panic!("moqsink frames never reached moqsrc");
	};
	play();
	outlast_healthy();
	let held = pipeline.by_name("src").unwrap().src_pads();
	// Two refused redials from each element, so each retried past a failed attempt.
	relay.interrupt(Admit::Down, moq_net::Error::GoingAway);
	relay.turned_away(4);
	while pull(Duration::ZERO).is_some() {}
	relay.admit(Admit::Serve);
	play();
	assert_eq!(
		pipeline.by_name("src").unwrap().src_pads(),
		held,
		"reconnect replaced the linked pad"
	);
	sink.0.set_state(gst::State::Null).unwrap();
	assert_played_cleanly(pipeline);
	relay.stop();
}

/// A refused redial is retried like any other failure once the source has played: the
/// reconnect loop does not judge the refusal's kind, so new credentials can still land.
#[test]
fn a_refused_redial_keeps_redialing_after_playback() {
	let _pad_ids = pad_ids();
	let relay = Relay::new();
	let mut publisher = Publisher::new(&relay.origin);
	let (pipeline, sink) = pipeline(&relay.url);
	rendered(&sink, &mut publisher, 1);
	outlast_healthy();
	relay.interrupt(Admit::Refuse, moq_net::Error::GoingAway);
	relay.turned_away(2);
	assert_played_cleanly(pipeline);
	relay.stop();
}

/// A session the relay closes for a protocol violation ends like any other: the connection
/// redials, which is its call rather than the source's, and the pads play on.
#[test]
fn a_protocol_violation_redials_after_playback() {
	let _pad_ids = pad_ids();
	let relay = Relay::new();
	let mut publisher = Publisher::new(&relay.origin);
	let (pipeline, sink) = pipeline(&relay.url);
	rendered(&sink, &mut publisher, 1);
	// A quick redial can leave the original reader running. Keep the relay down until
	// the source sees the path go offline, forcing a new catalog run on its return.
	let src = pipeline.by_name("src").and_downcast::<super::super::MoqSrc>().unwrap();
	relay.interrupt(Admit::Down, moq_net::Error::ProtocolViolation);
	block_on("the source never went offline", src.imp().offline.notified());

	// Count even the buffers a synced sink would drop as late.
	let (sent, tags) = mpsc::channel();
	sink.static_pad("sink")
		.unwrap()
		.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
			let _ = sent.send(info.buffer().unwrap().map_readable().unwrap()[0]);
			gst::PadProbeReturn::Ok
		});
	// The first new frame is already 50 ms old when the relay returns. Rebasing
	// the timeline there would put the next frame 50 ms into the future.
	let clock = test_clock(&sink);
	clock.set_time(clock.time() + gst::ClockTime::from_mseconds(50));
	publisher.write(2);
	clock.set_time(clock.time() + gst::ClockTime::from_mseconds(50));
	relay.admit(Admit::Serve);
	rendered(&sink, &mut publisher, 2);
	assert!(tags.try_iter().all(|tag| tag == 2), "a group played twice");
	assert_played_cleanly(pipeline);
	relay.stop();
}

/// End to end through a relay: a publisher restarted under a new identity, the old one still up.
/// The pad linked by name keeps flowing into a synced sink, which renders the new broadcast on
/// time even though its timestamps start over.
#[test]
fn a_restart_renders_through_a_synced_sink() {
	let _pad_ids = pad_ids();
	let relay = Relay::new();
	let mut old = Publisher::new(&relay.origin);
	let (pipeline, sink) = pipeline(&relay.url);
	rendered(&sink, &mut old, 1);

	// Long enough that a restarted run placed at the old segment would be a second late.
	let clock = test_clock(&sink);
	clock.set_time(clock.time() + gst::ClockTime::SECOND);
	let mut new = Publisher::new(&relay.origin);
	rendered(&sink, &mut new, 2);
	assert_played_cleanly(pipeline);
}

/// A real moqsink restart negotiates audio after video, keeping both held moqsrc pads, and one
/// that drops the audio ends its pad alone. Each generation's frames carry their own pts range, which
/// tells them apart: a stream-start count would not, since moqsink redialing mid-generation is a new
/// stream on every pad.
#[test]
fn a_moqsink_restart_keeps_pads_when_caps_arrive_at_different_times() {
	// Each generation's pts start here times its number.
	const GENERATION: u64 = 10;
	let mut rig = Rig::tagging(|buffer| (buffer.pts().unwrap().seconds() / GENERATION) as u8);
	let relay = Relay::new();
	rig.origin = relay.origin.clone();
	rig.follow("room");
	let sink = Sink::new(&relay);
	let [video, audio] = ["video", "audio"].map(|track| sink.pad(track));
	let opus = gst::Caps::builder("audio/x-opus")
		.field("rate", 48_000i32)
		.field("channels", 2i32)
		.build();
	for generation in 0..3u64 {
		if generation == 2 {
			sink.0.release_request_pad(&audio);
		}
		sink.0.set_state(gst::State::Paused).unwrap();
		let push = |pad: &gst::Pad, data: bytes::Bytes| {
			for ms in [0, 20, 40] {
				let pts = gst::ClockTime::from_mseconds(generation * GENERATION * 1_000 + ms);
				Sink::push(pad, data.clone(), pts);
			}
		};
		Sink::negotiate(&video, Sink::h264());
		push(&video, crate::sink::h264_keyframe_au());
		if generation < 2 {
			Sink::negotiate(&audio, opus.clone());
			push(&audio, bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]));
		}
		let tag = generation as u8;
		let [video, audio] = ["video_", "audio_"].map(|kind| rig.recorder.pad(kind));
		rig.recorder.await_seen(Seen::Buffer(video, tag));
		if generation < 2 {
			rig.recorder.await_seen(Seen::Buffer(audio, tag));
			assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Eos(_))), 0);
		} else {
			rig.recorder.await_seen(Seen::Eos(audio));
		}
		sink.0.set_state(gst::State::Ready).unwrap();
	}
	sink.0.set_state(gst::State::Null).unwrap();
	rig.stop();
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Pad(_))), 2);
	assert_eq!(rig.recorder.count(|seen| matches!(seen, Seen::Eos(_))), 1);
}

/// End to end through a relay: the publisher's session closes without finishing its
/// broadcast, so the relay loses the source. The pads hold until the path is announced again,
/// and the next broadcast renders on the same pad.
#[test]
fn a_closed_publisher_session_resumes_on_the_next_start() {
	let _pad_ids = pad_ids();
	let relay = Relay::new();
	let local = origin();
	let mut old = Publisher::new(&local);
	let session = {
		let _rt = super::RUNTIME.enter();
		moq_tokio::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.with_publisher(local.consume())
			.with_reconnect(false)
			.connect(relay.url.clone())
	};
	let session = super::RUNTIME.block_on(session.into_future()).unwrap();
	let (pipeline, sink) = pipeline(&relay.url);
	rendered(&sink, &mut old, 1);

	let mut announced = Announced::new(&relay.origin, "room");
	announced.wait(RouteKind::Start);
	// Not an application code: a relay forwards one to its readers as the publisher's
	// verdict, which fails the source.
	session.abort(moq_net::SessionError::Internal.into());
	announced.wait(RouteKind::Offline);

	let mut new = Publisher::new(&relay.origin);
	rendered(&sink, &mut new, 2);
	assert_played_cleanly(pipeline);
}

/// The surround path end to end: `opusenc` 5.1 through moqsink, a relay, moqsrc, and
/// `opusdec` decodes six channels, each carrying its own tone, so a mapping that drops,
/// duplicates, or swaps a channel fails. The LFE tone sits low enough to survive the band
/// limit libopus applies to that channel.
#[test]
fn surround_opus_plays_every_channel_through_a_relay() {
	const RATE: usize = 48_000;
	// GStreamer's order for channel-mask 0x3f: FL, FR, FC, LFE, RL, RR. Every tone completes
	// whole cycles in the analysis window.
	const TONES: [f64; 6] = [440.0, 660.0, 880.0, 60.0, 1_100.0, 1_320.0];
	const CHANNELS: usize = TONES.len();
	const AMPLITUDE: f64 = 8_000.0;
	// Analyze the last half second of the first second decoded, past the encoder's warm-up.
	const FRAMES: usize = RATE;
	const WINDOW: usize = RATE / 2;
	// 10 ms per pushed buffer.
	const CHUNK: usize = RATE / 100;

	let _pad_ids = pad_ids();
	let relay = Relay::new();
	register();
	let launch = |description: String| {
		gst::parse::launch(&description)
			.unwrap()
			.downcast::<gst::Pipeline>()
			.unwrap()
	};
	// The identity paces the source to the clock, like a live capture.
	let publisher = launch(format!(
		"appsrc name=raw is-live=true format=time block=true \
		 caps=audio/x-raw,format=S16LE,layout=interleaved,rate={RATE},channels={CHANNELS},channel-mask=(bitmask)0x3f \
		 ! identity sync=true ! opusenc bitrate=256000 ! moqsink url={} broadcast=room",
		relay.url
	));
	let first = NEXT_AUDIO_PAD_ID.load(Ordering::Relaxed);
	let subscriber = launch(format!(
		"moqsrc name=src url={} broadcast=room src.audio_{first} ! opusdec ! appsink name=sink sync=false",
		relay.url
	));
	let sink = subscriber.by_name("sink").unwrap();
	publisher.set_state(gst::State::Playing).unwrap();
	subscriber.set_state(gst::State::Playing).unwrap();

	// Push tones until the pipeline stops taking buffers.
	let raw = publisher.by_name("raw").unwrap();
	let feeder = std::thread::spawn(move || {
		for chunk in 0u64.. {
			let start = chunk as usize * CHUNK;
			let mut data = Vec::with_capacity(CHUNK * CHANNELS * 2);
			for frame in start..start + CHUNK {
				let time = frame as f64 / RATE as f64;
				for tone in TONES {
					let sample = (AMPLITUDE * (std::f64::consts::TAU * tone * time).sin()) as i16;
					data.extend_from_slice(&sample.to_le_bytes());
				}
			}
			let mut buffer = gst::Buffer::from_mut_slice(data);
			{
				let buffer = buffer.get_mut().unwrap();
				buffer.set_pts(gst::ClockTime::SECOND.mul_div_floor(start as u64, RATE as u64));
				buffer.set_duration(gst::ClockTime::SECOND.mul_div_floor(CHUNK as u64, RATE as u64));
			}
			if raw.emit_by_name::<gst::FlowReturn>("push-buffer", &[&buffer]) != gst::FlowReturn::Ok {
				break;
			}
		}
	});

	let errors =
		|| [&publisher, &subscriber].map(|pipeline| pipeline.bus().unwrap().pop_filtered(&[gst::MessageType::Error]));
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(30));
	let mut samples = Vec::new();
	while samples.len() < FRAMES * CHANNELS {
		assert!(
			kio::clock::now() < deadline,
			"{} of {FRAMES} frames decoded; errors: {:?}",
			samples.len() / CHANNELS,
			errors()
		);
		let Some(sample) = sink.emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&100_000_000u64]) else {
			continue;
		};
		let info = gst_audio::AudioInfo::from_caps(sample.caps().unwrap()).unwrap();
		assert_eq!(info.channels() as usize, CHANNELS, "opusdec decoded {info:?}");
		assert_eq!(info.format(), gst_audio::AudioFormat::S16le);
		let buffer = sample.buffer().unwrap().map_readable().unwrap();
		samples.extend(
			buffer
				.as_chunks::<2>()
				.0
				.iter()
				.map(|&sample| f64::from(i16::from_le_bytes(sample))),
		);
	}
	subscriber.set_state(gst::State::Null).unwrap();
	publisher.set_state(gst::State::Null).unwrap();
	feeder.join().unwrap();
	relay.stop();
	let errors = errors();
	assert!(errors.iter().all(Option::is_none), "{errors:?}");

	// Each tone's amplitude in a channel, by the Goertzel algorithm.
	let window = &samples[(FRAMES - WINDOW) * CHANNELS..FRAMES * CHANNELS];
	let amplitude = |channel: usize, tone: f64| {
		let coeff = 2.0 * (std::f64::consts::TAU * tone / RATE as f64).cos();
		let (mut prev, mut prev2) = (0.0, 0.0);
		for &sample in window.iter().skip(channel).step_by(CHANNELS) {
			(prev, prev2) = (sample + coeff * prev - prev2, prev);
		}
		2.0 * (prev * prev + prev2 * prev2 - coeff * prev * prev2).sqrt() / WINDOW as f64
	};
	for (channel, own) in TONES.into_iter().enumerate() {
		let heard = TONES.map(|tone| amplitude(channel, tone).round());
		assert!(
			heard[channel] > AMPLITUDE / 2.0,
			"channel {channel} lost its {own} Hz tone: {heard:?}"
		);
		for (other, &level) in heard.iter().enumerate() {
			assert!(
				other == channel || level < AMPLITUDE / 20.0,
				"channel {channel} carries channel {other}'s {} Hz tone: {heard:?}",
				TONES[other]
			);
		}
	}
}
