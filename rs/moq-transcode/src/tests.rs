mod decoded;
mod deinterlace;
mod demand;
mod export;
mod framerate;
#[cfg(not(target_os = "linux"))]
mod hardware;
#[cfg(all(target_os = "linux", feature = "v4l2"))]
mod jetson;
mod linger;
mod lost;
#[cfg(all(target_os = "linux", feature = "nvidia"))]
#[path = "tests/hardware.rs"]
mod nvidia;
mod passthrough;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
mod vaapi_gpu;
mod warm;

use moq_net::frame::Frame;
use std::num::NonZeroUsize;
use std::time::Duration;

use super::*;
use crate::testing::{self, *};

/// Long enough for anything but a hang.
const WAIT: Duration = Duration::from_secs(5);

/// Constructing a transcoder registers its catalog synchronously, so even an unpolled
/// run future owns published state, which it drops unfinished when abandoned. The
/// output itself stays open while the caller holds it.
#[tokio::test(start_paused = true)]
async fn an_unpolled_run_drops_its_registered_catalog() {
	let source = moq_net::broadcast::Info::new().produce();
	let output = moq_net::broadcast::Info::new().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.consume(), output.clone(), Default::default()).unwrap();
	let mut catalog = consumer
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	drop(transcoder.run());
	assert!(matches!(catalog.recv_group().await, Err(moq_net::Error::Dropped)));
	assert!(
		!consumer.is_closed(),
		"the caller's handle decides the output's lifetime"
	);
	drop(output);
	assert!(consumer.is_closed());
}

/// A source whose catalog ends before advertising media is an outcome, not an error, and one that
/// served finishes: a caller following identities waits on the first rather than failing.
#[tokio::test(start_paused = true)]
async fn run_reports_whether_media_appeared() {
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut run = Running::start(&broadcast, Config::default());
	catalog.finish().unwrap();
	assert_eq!(run.ended().await.unwrap(), RunOutcome::NoSource);

	let mut source = source_catalog(320, 240);
	let mut run = Running::serving(&source.broadcast, software(&[120])).await;
	source.catalog.finish().unwrap();
	assert_eq!(run.ended().await.unwrap(), RunOutcome::Finished);
}

/// A config no rung could serve under fails the constructor, rather than every rung's encoder
/// once a source arrives: here, quantizer bounds no encoder opens with.
#[test]
fn a_config_no_rung_could_serve_is_refused() {
	let source = moq_net::broadcast::Info::new().produce();
	let output = moq_net::broadcast::Info::new().produce();
	let mut crossed = Config::default();
	crossed.encoder.qp = moq_video::encode::Qp::default().with_min(30).with_max(20);
	let err = Transcoder::new(source.consume(), output, crossed)
		.err()
		.expect("refused");
	assert!(
		matches!(err, Error::Video(moq_video::Error::UnsupportedConfig(_))),
		"{err:?}"
	);
}

/// A live source broadcast, whose producers keep its tracks open.
struct Source {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
	_track: moq_net::track::Producer,
}

impl Source {
	/// Publish the source video rendition at `width`x`height`, replacing
	/// whatever the catalog said before. An importer does exactly this when
	/// the picture changes size: the next keyframe's SPS is republished.
	fn resize(&mut self, width: u32, height: u32) {
		self.publish("video", picture(width, height));
	}

	/// Replace the catalog's video with `video` alone, under `name`.
	fn publish(&mut self, name: &str, video: hang::catalog::VideoConfig) {
		let mut guard = self.catalog.modify(None).unwrap();
		guard.video = hang::catalog::Video::default();
		guard.video.insert(name, video).unwrap();
	}

	/// The video rendition the catalog offers now, for a test to edit and [`publish`](Self::publish).
	fn video(&self) -> hang::catalog::VideoConfig {
		self.catalog.snapshot().video.renditions["video"].clone()
	}

	/// Republish the rendition as read from the track `name`.
	fn move_to(&mut self, name: &str) {
		let mut video = self.video();
		video.track = Some(name.into());
		self.publish("video", video);
	}
}

/// A source broadcast carrying a catalog and an empty video track: enough to
/// resolve a ladder, since no rung encodes until someone asks.
fn source_catalog(width: u32, height: u32) -> Source {
	source_catalog_on(moq_net::broadcast::Info::default().produce(), width, height)
}

fn source_catalog_on(broadcast: moq_net::broadcast::Producer, width: u32, height: u32) -> Source {
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	source_of(broadcast, info, picture(width, height))
}

/// A source broadcast offering `video` from an empty `video` track described by `info`.
fn source_of(
	mut broadcast: moq_net::broadcast::Producer,
	info: moq_net::track::Info,
	video: hang::catalog::VideoConfig,
) -> Source {
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let track = broadcast.create_track("video", info).unwrap();
	let mut source = Source {
		broadcast,
		catalog,
		_track: track,
	};
	source.publish("video", video);
	source
}

/// Build a 320x240 avc3 source broadcast: a catalog plus a video track with
/// `groups` groups of `frames` gray frames each, encoded with openh264.
fn source_broadcast(groups: u64, frames: u64) -> Source {
	source_broadcast_on(
		groups,
		frames,
		hang::container::track_info(hang::catalog::PRIORITY.video),
	)
}

/// [`source_broadcast`] on a track described by `info`.
fn source_broadcast_on(groups: u64, frames: u64, info: moq_net::track::Info) -> Source {
	let source = source_of(moq_net::broadcast::Info::default().produce(), info, picture(320, 240));
	for sequence in 0..groups {
		media_group(&source._track, Open::Append, testing::frames(sequence * frames, frames))
			.finish()
			.unwrap();
	}
	source
}

/// A transcoder at work, cancelled when dropped.
struct Running {
	output: moq_net::broadcast::Consumer,
	catalogs: moq_mux::catalog::Consumer<()>,
	active: active::Consumer,
	task: tokio::task::JoinHandle<Result<RunOutcome, Error>>,
}

impl Drop for Running {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl Running {
	/// Transcode `source`, without waiting for its ladder.
	fn start(source: &moq_net::broadcast::Producer, config: Config) -> Self {
		Self::start_with(source.consume(), config, |_| ()).0
	}

	/// [`Self::start`], with what `observe` takes from the transcoder before it runs.
	fn start_with<T>(
		source: moq_net::broadcast::Consumer,
		config: Config,
		observe: impl FnOnce(&Transcoder) -> T,
	) -> (Self, T) {
		let output = moq_net::broadcast::Info::default().produce();
		let consumer = output.consume();
		let transcoder = Transcoder::new(source, output, config).unwrap();
		let observed = observe(&transcoder);
		let running = Self {
			catalogs: moq_mux::catalog::Consumer::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap()),
			output: consumer,
			active: transcoder.active(),
			task: tokio::spawn(transcoder.run()),
		};
		(running, observed)
	}

	/// Transcode `source`, with its ladder published.
	async fn serving(source: &moq_net::broadcast::Producer, config: Config) -> Self {
		let mut running = Self::start(source, config);
		running.until(|catalog| !catalog.video.renditions.is_empty()).await;
		running
	}

	/// The next derived catalog that is `ready`.
	async fn until(
		&mut self,
		ready: impl Fn(&moq_mux::catalog::hang::Catalog) -> bool,
	) -> moq_mux::catalog::hang::Catalog {
		self.until_timed(ready).await.value
	}

	async fn until_timed(
		&mut self,
		ready: impl Fn(&moq_mux::catalog::hang::Catalog) -> bool,
	) -> moq_json::Timed<moq_mux::catalog::hang::Catalog> {
		await_timed(&mut self.catalogs, &mut self.task, ready).await
	}

	fn rung(&self, name: &str) -> moq_net::track::Consumer {
		self.output.track(name).unwrap()
	}

	/// The transcoder's own end, which must come promptly.
	async fn ended(&mut self) -> Result<RunOutcome, Error> {
		kio::clock::timeout(WAIT, &mut self.task)
			.await
			.expect("the transcoder kept running")
			.unwrap()
	}
}

/// Read derived catalog snapshots until one satisfies `ready`, so a test
/// doesn't race the transcoder's own catalog writes.
async fn await_timed(
	catalogs: &mut moq_mux::catalog::Consumer<()>,
	task: &mut tokio::task::JoinHandle<Result<RunOutcome, Error>>,
	ready: impl Fn(&moq_mux::catalog::hang::Catalog) -> bool,
) -> moq_json::Timed<moq_mux::catalog::hang::Catalog> {
	loop {
		let next = match catalogs.next().await {
			Ok(Some(next)) => next,
			end => {
				// The output can disappear before the task publishes its result.
				// A paused runtime can advance through any deadline while a native
				// codec thread is shutting down. Join to report the actual result.
				let outcome = task.await.unwrap();
				panic!("Transcoder::run returned {outcome:?} before the requested catalog (read {end:?})");
			}
		};
		if ready(&next.value) {
			return next;
		}
	}
}

/// A retired rung is refused as NotFound, so its reader reselects rather than stalling: only its
/// source finishing finishes it, and the ladder no longer serves its name.
async fn retired(mut viewer: moq_net::track::Subscriber) {
	let ended = kio::clock::timeout(WAIT, viewer.recv_group())
		.await
		.expect("the retired rung never ended its track");
	assert!(
		matches!(ended, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
		"{:?}",
		ended.err()
	);
}

/// Read a rung's whole group: when its frames present, in microseconds.
async fn presented(group: &mut moq_net::group::Consumer) -> Vec<u64> {
	let mut timestamps = Vec::new();
	while let Some(payload) = group.read_frame().await.unwrap() {
		let frame = hang::container::Frame::decode(payload.payload).unwrap();
		timestamps.push(frame.timestamp.as_micros().unwrap() as u64);
	}
	timestamps
}

/// The derivative mirrors the `sync.clock` its source opened with, be it none or ahead of this
/// host, with no wall clock invented for it, and keeps it as the source later declares, changes, or
/// drops its own: a published clock does not change, and the run follows on. It republishes the
/// source's media timestamps, so each change is stamped where the source stamped it, never on the
/// derivative's own clock.
///
/// The catalogs are written by hand: a [`moq_mux::catalog::Producer`] refuses to change its clock
/// once published, which is exactly what a misbehaving publisher does.
#[tokio::test(start_paused = true)]
async fn the_derivative_keeps_the_clock_its_source_opened_with() {
	let clock = |secs| Some(hang::catalog::Clock::new(moq_net::Timestamp::from_secs(secs).unwrap()).unwrap());
	for clocks in [
		[None, None, clock(1_000_000)],
		[None, clock(1_000_000), clock(1_000_000)],
		[clock(1_000_000); 3],
		[clock(1_000_000), clock(2_000_000), None],
		[clock(1_000_000_000); 3],
	] {
		let broadcast = moq_net::broadcast::Info::default().produce();
		let catalogs = broadcast
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let _track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut run = None;
		for (index, clock) in clocks.into_iter().enumerate() {
			// A new size each time, so the update that follows it is the proof the run lives.
			let width = 640 - 160 * index as u32;
			let mut catalog = hang::Catalog::<()>::default();
			catalog.video.insert("video", picture(width, width * 9 / 16)).unwrap();
			catalog.sync.clock = clock;
			let at = moq_net::Timestamp::from_millis(index as u64 + 1).unwrap();
			let group = catalogs
				.append_group(Frame::new(at, catalog.to_json().unwrap()))
				.unwrap();
			group.finish().unwrap();

			let run = run.get_or_insert_with(|| {
				let config = Config {
					source: Some(moq_net::path::Relative::new(".").unwrap()),
					..software(&[120])
				};
				Running::start(&broadcast, config)
			});
			let derived = run
				.until_timed(|snapshot| {
					snapshot.video.renditions.get("video").and_then(|v| v.coded_width) == Some(width)
				})
				.await;
			assert_eq!(derived.value.sync.clock, clocks[0], "update {index} of {clocks:?}");
			assert_eq!(derived.at, at, "update {index} of {clocks:?} moved");
			assert!(!run.task.is_finished(), "the clock ended the transcoder");
		}
	}
}

/// Subscribe to a derived track, waiting for the transcoder to register it.
async fn subscribe(consumer: &moq_net::broadcast::Consumer, name: &str) -> moq_net::track::Subscriber {
	consumer.track(name).unwrap().subscribe(None).await.unwrap()
}

/// H.264 NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
fn nal_types(annexb: &[u8]) -> Vec<u8> {
	let mut types = Vec::new();
	let mut i = 0;
	while i + 3 < annexb.len() {
		if annexb[i..i + 3] == [0, 0, 1] {
			types.push(annexb[i + 3] & 0x1f);
			i += 3;
		} else {
			i += 1;
		}
	}
	types
}

/// Write one gray 320x240 keyframe into `group`, so a fetch of it has something
/// to decode while the group is still open.
fn write_keyframe(group: &mut moq_net::group::Producer) {
	for mut frame in frames(0, 1) {
		// At the group's start, the source's microseconds: a group's first frame starts it.
		frame.timestamp = moq_net::Timestamp::from_micros(group.start).unwrap();
		frame.write_to(group).unwrap();
	}
}

async fn live_ladder(config: Config) -> (Source, pipeline::Pipeline) {
	let source = source_catalog(320, 240);
	// Probe as the transcoder does. Without a decoder, a live rung would
	// wait for a decodable group that this fixture will never publish.
	let mut decoders = catalog::Decoders::new(config.decoder());
	let (name, rendition) = catalog::choose_source(&source.catalog.snapshot().video, &mut decoders)
		.await
		.expect("decode the live source")
		.expect("a usable source");
	let ladder = pipeline::Pipeline::new(
		source.broadcast.consume(),
		config,
		pipeline::Outputs::default(),
		decoders,
		name,
		rendition,
		hang::container::TIMESCALE,
		Default::default(),
	)
	.await
	.unwrap();

	(source, ladder)
}

/// Fetch one group of a 120p rung of a five-frame source through `config`'s codecs, every
/// frame of which has to come through.
#[cfg_attr(
	all(target_os = "linux", not(any(feature = "nvidia", feature = "v4l2"))),
	expect(dead_code, reason = "only the hardware codecs' tests fetch a rung")
)]
async fn fetch_rung(config: Config) {
	let source = source_broadcast(2, 5);
	let config = Config {
		ladder: Ladder::new([rung(120, 100_000)]).unwrap(),
		..config
	};

	let run = Running::serving(&source.broadcast, config).await;

	// Fetch a specific group: runs a one-shot pipeline to completion, so all
	// 5 source frames must come through the GPU path.
	let mut fetched = run.rung("video/120p").fetch_group(0, None).await.unwrap();
	let payload = fetched.read_frame().await.unwrap().unwrap();
	let frame = hang::container::Frame::decode(payload.payload).unwrap();
	assert!(
		frame.payload.starts_with(&[0, 0, 0, 1]) || frame.payload.starts_with(&[0, 0, 1]),
		"hardware rung output is not Annex-B"
	);
	while fetched.read_frame().await.unwrap().is_some() {}
	assert_eq!(fetched.frame_count(), 5, "hardware transcode dropped frames");
}

/// Drive the real ladder's live handlers one source group at a time. Native
/// codec threads don't participate in tokio's paused-clock idle detection, so
/// only the test may advance time or publish the next group.
async fn live_groups(config: Config, names: &[&str]) {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (source, mut ladder) = live_ladder(config).await;
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let mut requests = output.requests();
	let mut tasks = tokio::task::JoinSet::new();
	let mut subscribers = Vec::new();
	for &name in names {
		let track = consumer.track(name).unwrap();
		let mut subscribing = std::pin::pin!(track.subscribe(None));
		assert!(futures_util::poll!(&mut subscribing).is_pending());
		let request = requests.requested_track().await.unwrap();
		assert_eq!(request.name(), name);
		let mut serving = Box::pin(rung::serve(ladder.rung(name).unwrap(), request));
		subscribers.push((name, subscribing.await.unwrap().ordered()));
		// With demand present and no source group, this poll attaches the rung
		// to the shared feed before parking. No startup sleep can guarantee that.
		assert!(futures_util::poll!(&mut serving).is_pending());
		tasks.spawn(serving);
	}

	for sequence in 0..3 {
		let group = media_group(&source._track, Open::Append, frames(sequence * 5, 5));
		let timestamps: Vec<_> = (0..5).map(|index| (sequence * 5 + index) * FRAME).collect();
		group.finish().unwrap();

		for (name, subscriber) in &mut subscribers {
			let mut group = subscriber.next_group().await.unwrap().unwrap();
			assert_eq!(group.start, timestamps[0], "{name} changed the group start");
			let mut received = Vec::new();
			while let Some(payload) = group.read_frame().await.unwrap() {
				let frame = hang::container::Frame::decode(payload.payload).unwrap();
				assert!(
					frame.payload.starts_with(&[0, 0, 0, 1]) || frame.payload.starts_with(&[0, 0, 1]),
					"{name} output is not Annex-B"
				);
				received.push(frame.timestamp.as_micros().unwrap() as u64);
			}
			assert_eq!(group.frame_count(), 5, "{name} dropped frames");
			assert_eq!(received, timestamps, "{name} changed frame timestamps");
		}
		// Both rungs reached FIN. A newer group may now supersede this one
		// without invalidating a read or overrunning the bounded live feed.
		clock.advance(Duration::from_micros(5 * 33_333)).unwrap();
	}

	tasks.abort_all();
	while let Some(result) = tasks.join_next().await {
		assert!(result.unwrap_err().is_cancelled());
	}
}

/// Two rungs subscribed at once ride one shared live decode (the feed):
/// both must produce complete groups mirroring the source sequences.
#[tokio::test(start_paused = true)]
async fn live_multi_rung() {
	live_groups(software(&[120, 60]), &["video/120p", "video/60p"]).await;
}

/// Serving encoders share the session budget: a rung's live encoder holds one while it
/// serves, and a second rung waits for it rather than opening a session past the budget.
#[tokio::test(start_paused = true)]
async fn encoders_share_the_session_budget() {
	let source = source_broadcast(2, 5);
	let sessions = Sessions::new(NonZeroUsize::MIN);
	let config = Config {
		lifecycle: Lifecycle::Limited(sessions.clone()),
		..software(&[120, 60])
	};
	let run = Running::serving(&source.broadcast, config).await;
	assert_eq!(sessions.available(), 1, "a catalog probe took a serving session");

	let mut first = subscribe(&run.output, "video/120p").await;
	let mut group = first.recv_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
	assert_eq!(sessions.available(), 0, "the serving encoder holds no session");

	// The second rung's viewer waits for the session the first one's encoder holds.
	let mut second = subscribe(&run.output, "video/60p").await;
	drop(group);
	drop(first);
	let mut group = second.recv_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
	assert_eq!(sessions.available(), 0);

	drop(group);
	drop(second);
}

/// History takes no live encode. A fetch alone, or beside a subscription over past groups as a
/// lite-07 relay sends for a run of fills, leaves the only session free for the fill's encoder,
/// whether a newer source group is open or the source is paused with no group to place the edge by.
/// A live encode would hold the session, and hang the fetch.
#[tokio::test(start_paused = true)]
async fn history_leaves_the_only_session_to_its_fills() {
	for (subscribed, open) in [(false, false), (true, true), (true, false)] {
		let source = source_catalog(320, 240);
		let fills = source._track.requests();
		// The live edge, never ended: a live encode that opened its copy would never let go.
		let _live = open.then(|| media_group(&source._track, Open::Create(&fills), frames(9, 1)));
		let config = Config {
			lifecycle: Lifecycle::Limited(Sessions::new(NonZeroUsize::MIN)),
			..software(&[120])
		};
		let rung = Running::serving(&source.broadcast, config).await;
		let track = rung.rung("video/120p");
		let past = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(3)).with_end(4)]);
		let _subscriber = match subscribed {
			true => Some(track.subscribe(past).await.unwrap()),
			false => None,
		};
		tokio::spawn(async move {
			while let Ok(Some(request)) = fills.requested_fill().await {
				let mut group = request
					.accept(request.start().group, None)
					.unwrap()
					.expect("a fresh group");
				write_keyframe(&mut group);
				group.finish().unwrap();
			}
		});

		let mut fetched = track.fetch_group(3, None).await.unwrap();
		assert_eq!(
			presented(&mut fetched).await,
			[3],
			"subscribed {subscribed}, open {open}"
		);
		assert!(
			source._track.subscription().is_none(),
			"history started a live encode: subscribed {subscribed}, open {open}"
		);
	}
}

/// A source whose catalog finishes cleanly is ending, not gone: a rung mid-group finishes
/// that group and then its track with its source track, rather than being cut off with the
/// catalog. An idle rung ends at once, and the derivative catalog finishes, so the transcoder
/// ends with its last serving rung even if the source goes offline mid-group.
#[tokio::test(start_paused = true)]
async fn a_finished_catalog_lets_the_rungs_drain() {
	let mut source = source_catalog(320, 240);
	let mut run = Running::serving(&source.broadcast, software(&[60, 120])).await;

	// A viewer who came and went leaves its rung idle.
	drop(subscribe(&run.output, "video/60p").await);
	let mut rung = subscribe(&run.output, "video/120p").await;
	let group = media_group(&source._track, Open::Append, frames(0, 1));
	let mut output = rung.recv_group().await.unwrap().expect("the rung's first group");

	// The source ends its catalog while its media is still mid-group.
	source.catalog.finish().unwrap();
	while run
		.catalogs
		.next()
		.await
		.expect("the derivative catalog failed")
		.is_some()
	{}
	source.broadcast.close();
	tokio::task::yield_now().await;

	group.finish().unwrap();
	drop(source._track.clone().finish().unwrap());
	assert_eq!(presented(&mut output).await, [0], "the open group was cut short");
	assert!(
		rung.recv_group().await.expect("the rung was cut off").is_none(),
		"the rung finishes with its source"
	);
	run.ended().await.unwrap();
}

/// The derivative catalog appears before anything is encoded, with the rung sized against the
/// source beside a reference to it. The rung then transcodes the source's groups under their own
/// keys, live and fetched.
#[tokio::test]
async fn end_to_end() {
	kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
	let source = source_broadcast(2, 5);
	let config = Config {
		source: Some(moq_net::path::Relative::new(".").unwrap()),
		..software(&[120])
	};

	// The passthrough reference (`..`) resolves against the output broadcast's path, so
	// the output must be minted through an origin: a standalone producer has no path, and
	// `..` from it would escape, failing the catalog read below.
	let origin = moq_tokio::origin::spawn();
	let output = origin
		.route("room/transcode", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let consumer = output.broadcast().consume();
	let mut transcoder = tokio::spawn(run(source.broadcast.consume(), output.broadcast().clone(), config));

	// Yield until the spawned transcoder has registered its tracks, before its first await.
	let track = loop {
		match consumer.track(hang::Catalog::DEFAULT_NAME) {
			Ok(track) => break track,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
			Err(err) => panic!("catalog track: {err}"),
		}
	};
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
	let derived = await_timed(&mut catalogs, &mut transcoder, |snapshot| {
		!snapshot.video.renditions.is_empty()
	})
	.await;
	let renditions = derived.value.video.renditions;
	let rung = &renditions["video/120p"];
	assert_eq!((rung.coded_width, rung.coded_height), (Some(160), Some(120)));
	assert_eq!(rung.bitrate, Some(100_000));
	assert!(rung.codec.to_string().starts_with("avc3."));
	assert_eq!(renditions["video"].broadcast.as_ref().map(|b| b.as_ref()), Some("."));

	// Subscribing to the rung starts the live loop, which mirrors source group keys 1:1.
	let track = consumer.track("video/120p").unwrap();
	let mut subscriber = track.subscribe(None).await.unwrap().ordered();
	let mut group = subscriber.next_group().await.unwrap().unwrap();
	assert!(group.start <= 5 * FRAME, "unexpected key {}", group.start);
	assert!(group.read_frame().await.unwrap().is_some());

	// Fetching a specific past group transcodes source group 0 on demand.
	let mut fetched = track.fetch_group(0, None).await.unwrap();
	let first = fetched.read_frame().await.unwrap().unwrap();
	let first = hang::container::Frame::decode(first.payload).unwrap();
	assert!(first.timestamp.is_zero());

	// The group has to open on an IDR, or a subscriber starting here decodes
	// nothing: the rung asks its encoder for one at every group boundary. An
	// Annex-B start code alone doesn't prove it, since a delta frame has one too,
	// so check the NAL types: SPS (7) and PPS (8) inline ahead of an IDR (5),
	// which is what avc3 promises.
	let types = nal_types(&first.payload);
	for nal in [7, 8, 5] {
		assert!(types.contains(&nal), "group does not open with a {nal}: {types:?}");
	}
	// Each output frame keeps the presentation time of the source frame it was transcoded from,
	// including the tail the encoder drains at the end of the group. Collapsing them onto one
	// instant would stall playback here.
	assert_eq!(presented(&mut fetched).await, [1, 2, 3, 4].map(|index| index * FRAME));
	transcoder.abort();
}

/// A source rendition keyed apart from its track is read from the track, on
/// both the live path and the fetch path.
#[tokio::test(start_paused = true)]
async fn a_source_keyed_apart_from_its_track() {
	let mut source = source_broadcast(2, 5);
	let mut video = source.video();
	video.track = Some("video".to_string());
	source.publish("main", video);
	let run = Running::serving(&source.broadcast, software(&[120])).await;

	let mut fetched = run.rung("video/120p").fetch_group(0, None).await.unwrap();
	assert_eq!(presented(&mut fetched).await.len(), 5);

	let mut live = subscribe(&run.output, "video/120p").await.ordered();
	let mut group = live.next_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
}

/// The whole point of [`active`]: a caller metering or pricing the work is
/// handed the ladder, sees each rendition start and stop, and can bill the
/// seconds in between. Nothing else distinguishes a transcoder publishing a
/// catalog from one saturating a GPU.
#[tokio::test(start_paused = true)]
async fn reports_active_rungs() {
	let source = source_broadcast(2, 5);
	let mut run = Running::start(&source.broadcast, software(&[120]));

	// The ladder arrives once resolved, before anyone has asked for a rung.
	let update = run.active.next().await.unwrap();
	let rendition = update.rendition;
	assert_eq!(rendition.name(), "video/120p");
	assert_eq!(rendition.size().height, 120);
	assert_eq!(rendition.bitrate(), moq_net::bandwidth::Rate::from_bps(100_000));
	assert!(!update.encoding, "encoding before anyone asked");
	assert_eq!(rendition.frames(), 0);

	let mut subscriber = subscribe(&run.output, "video/120p").await.ordered();
	let update = run.active.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/120p");
	assert!(update.encoding);

	// Real frames, so the counters are counting encoding rather than intent.
	let mut group = subscriber.next_group().await.unwrap().unwrap();
	presented(&mut group).await;
	assert_eq!(rendition.frames(), 5);
	assert_eq!(rendition.lateness().p99(), None, "cached join");
	assert!(rendition.bytes() > 0);

	media_group(&source._track, Open::Append, frames(10, 5))
		.finish()
		.unwrap();
	let mut group = subscriber.next_group().await.unwrap().unwrap();
	presented(&mut group).await;
	assert_eq!(rendition.frames(), 10);
	assert!(rendition.lateness().p99().is_some(), "live after catch-up");

	// Demand gone: the rung stops encoding and the cursor reports the edge.
	drop(group);
	drop(subscriber);
	let update = run.active.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/120p");
	assert!(!update.encoding);

	// The rendition is idle, but the totals survive for the final bill.
	assert_eq!(rendition.frames(), 10);
	assert!(rendition.bytes() > 0);
}

/// A rung whose shape or decode changes retires, and its replacement at the same height takes a
/// fresh name: it is a different picture, or at least a different stream, and a name always means the
/// same content. A new aspect ratio moves every rung width while keeping its height; new out-of-band
/// parameter sets rebuild the shared decode though the picture may not have moved at all.
///
/// The probe for the fresh rung never waits on the serving encoders: a viewer holds the whole session
/// budget here, on a rung that retires only once that probe has resolved the new ladder.
#[tokio::test(start_paused = true)]
async fn a_replaced_rung_takes_a_fresh_name() {
	let mut described = picture(320, 240);
	described.description = Some(bytes::Bytes::from_static(&[0x01, 0x42, 0x00, 0x1e]));
	for (before, after, widths) in [
		(picture(640, 360), picture(480, 360), [212, 160]),
		(picture(320, 240), described, [160, 160]),
	] {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let mut source = source_of(moq_net::broadcast::Info::default().produce(), info, before);
		let sessions = Sessions::new(NonZeroUsize::MIN);
		let config = Config {
			lifecycle: Lifecycle::Limited(sessions.clone()),
			..software(&[120])
		};
		let mut run = Running::start(&source.broadcast, config);
		let derived = run.until(|catalog| !catalog.video.renditions.is_empty()).await;
		assert_eq!(derived.video.renditions["video/120p"].coded_width, Some(widths[0]));

		let viewer = subscribe(&run.output, "video/120p").await;
		while sessions.available() > 0 {
			tokio::task::yield_now().await;
		}

		source.publish("video", after);
		let derived = run
			.until(|catalog| !catalog.video.renditions.contains_key("video/120p"))
			.await;
		let replacement = &derived.video.renditions["video/120p.2"];
		assert_eq!(
			(replacement.coded_width, replacement.coded_height),
			(Some(widths[1]), Some(120))
		);
		retired(viewer).await;
		subscribe(&run.output, "video/120p.2").await;
	}
}

/// capture derives its geometry from the window on each open, so the picture a
/// transcoder advertises a ladder for is routinely not the one it ends up
/// carrying. The rungs that no longer fit have to retire, the ones that still
/// do have to keep serving, and the passthrough entry has to follow.
#[tokio::test]
async fn ladder_follows_a_source_resize() {
	kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
	let mut source = source_catalog(640, 360);
	// 360p is admitted at 640x360 only because its bitrate undercuts the
	// source's; 240p and 120p fit outright.
	let config = Config {
		source: Some(moq_net::path::Relative::new(".").unwrap()),
		..software(&[360, 240, 120])
	};
	let widths = |catalog: &moq_mux::catalog::hang::Catalog| -> Vec<_> {
		let renditions = catalog.video.renditions.iter();
		renditions
			.map(|(name, video)| (name.clone(), video.coded_width.unwrap()))
			.collect()
	};
	let named = |entries: &[(&str, u32)]| -> Vec<_> {
		entries.iter().map(|(name, width)| (name.to_string(), *width)).collect()
	};
	let mut run = Running::start(&source.broadcast, config);
	let derived = run.until(|catalog| catalog.video.renditions.len() > 1).await;
	assert_eq!(
		widths(&derived),
		named(&[
			("video", 640),
			("video/120p", 212),
			("video/240p", 426),
			("video/360p", 640)
		])
	);

	// Two live subscribers: one on a rung the smaller picture has no room for,
	// one on a rung that survives it unchanged.
	let gone = subscribe(&run.output, "video/240p").await;
	let mut kept = subscribe(&run.output, "video/120p").await;

	// 320x180 keeps the source aspect ratio, so 120p stays 212x120 while 360p
	// and 240p are now taller than the source.
	source.resize(320, 180);
	let derived = run
		.until(|catalog| !catalog.video.renditions.contains_key("video/360p"))
		.await;
	assert_eq!(widths(&derived), named(&[("video", 320), ("video/120p", 212)]));
	retired(gone).await;

	// The rung the new picture still fits keeps serving: its subscriber sees
	// nothing at all, since the source has no media. Paused, so the timeout
	// fires only once every task has run; no codec works without media.
	tokio::time::pause();
	assert!(
		kio::clock::timeout(Duration::from_millis(100), kept.recv_group())
			.await
			.is_err(),
		"a rung that still fits was retired anyway"
	);
}

/// A fetch dropped before its group is encoded never opens that encode, and
/// the request goes with it. A later fetch of the same group is a new
/// request: the abandoned one must not still be encoding into the cache,
/// where this accept would come back `None`.
#[tokio::test]
async fn an_abandoned_fetch_encodes_nothing() {
	kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
	let source = source_catalog(320, 240);
	// Held, not served, until the abandoned fetch has let go of it.
	let fills = source._track.requests();
	let run = Running::serving(&source.broadcast, software(&[120])).await;
	let requested = async || {
		let fill = kio::clock::timeout(WAIT, fills.requested_fill())
			.await
			.expect("the fetch never reached the source")
			.expect("the source track closed")
			.expect("a live track");
		assert_eq!(fill.start().group, 7);
		fill
	};

	// No live groups, so group 7 misses and reaches the fetch handler.
	let rung = run.rung("video/120p");
	rung.info().await.unwrap();
	let fetching = rung.fetch_group(7, None);
	let mut abandoned = requested().await;

	// Leave before a single source frame exists. Encoding can only happen
	// if the handler keeps this fetch.
	drop(fetching);
	kio::clock::timeout(WAIT, async { while abandoned.wanted_changed().await.is_some() {} })
		.await
		.expect("the abandoned fetch kept its source fetch");

	// The handler dropped the output request with the caller, so this is a
	// fresh request rather than a join of the one still encoding.
	let retry = rung.fetch_group(7, None);
	let fresh = requested().await;
	drop(abandoned);
	let mut group = fresh
		.accept(7, None)
		.expect("the fresh request lost to the abandoned encode")
		.expect("a fresh group");
	write_keyframe(&mut group);
	group.finish().unwrap();

	let mut fetched = kio::clock::timeout(WAIT, retry)
		.await
		.expect("the retry stalled")
		.expect("the retry was answered by the abandoned fetch");
	assert_eq!(presented(&mut fetched).await, [7]);
}

/// A source group the subscription loses mid-stream costs the rungs that
/// group alone. A relay gives up a superseded group it could not deliver in
/// time, which a moq-lite-06 peer reads as `Old`; the shared decode carries
/// on at the next group instead of ending every rung with it.
///
/// A rung declares the starts its source skipped between media-timed groups, across a pause past a
/// whole group's End and past the lost group, so a lite-07 reader of the rung never waits on them,
/// and ends each group where its source group ended.
#[tokio::test(start_paused = true)]
async fn a_lost_source_group_costs_only_that_group() {
	let source = source_catalog(320, 240);
	let run = Running::serving(&source.broadcast, software(&[120])).await;

	// A viewer is the rung's demand, so its live path attaches to the feed.
	let viewer = subscribe(&run.output, "video/120p").await;
	let mut source_demand = source._track.demand();
	while !source_demand.wanted_changed().await.unwrap() {}
	// What the hop upstream acts on: a cold start begins at the live edge, never in the
	// publisher's history.
	let asks = |start: moq_net::track::Start| {
		let asked = source._track.subscription().expect("the feed's subscription");
		assert_eq!(
			asked.ranges.iter().map(|range| range.start).collect::<Vec<_>>(),
			[start]
		);
	};
	asks(moq_net::track::Start::LATEST);
	let rung = run.rung("video/120p");
	let mut edge = rung.clone();
	let mut reach = async |first: u64| loop {
		let position = edge.largest().await.expect("the rung ended with its lost source group");
		if (position.group, position.frame) == (first * FRAME, 1) {
			break;
		}
	};

	// Two frames, then a pause: the group ends whole two seconds before the next one starts.
	let first = media_group(&source._track, Open::Append, frames(0, 2));
	reach(0).await;
	// A superseded group is still worth delivering, so its tail is not given up just
	// because the next one began.
	asks(moq_net::track::Start::Time(0));
	first.finish_at(2 * FRAME).unwrap();

	// The group is lost before its end. The rung aborts its copy right away
	// rather than at a next group that may never come, and never finishes it
	// short: a group name always means the same content.
	let lost = media_group(&source._track, Open::Append, frames(60, 2));
	reach(60).await;
	lost.abort();
	let partial = async {
		let mut partial = rung.fetch_group(60 * FRAME, None).await?;
		while partial.read_frame().await?.is_some() {}
		moq_net::Result::Ok(())
	};
	assert!(partial.await.is_err(), "the lost group was finished short");

	media_group(&source._track, Open::Append, frames(150, 2))
		.finish()
		.unwrap();
	reach(150).await;
	for (first, end) in [(0, Some(2 * FRAME)), (150, None)] {
		let mut whole = rung.fetch_group(first * FRAME, None).await.unwrap();
		assert_eq!(presented(&mut whole).await, [first * FRAME, (first + 1) * FRAME]);
		if end.is_some() {
			assert_eq!(whole.end(), end, "the rung's group ends where its source's did");
		}
	}

	assert!(viewer.is_skipped(1..60 * FRAME), "the pause after the whole group");
	assert!(viewer.is_skipped(60 * FRAME + 1..150 * FRAME), "past the lost group");
	assert!(
		!viewer.is_skipped(60 * FRAME..60 * FRAME + 1),
		"the lost group is still a group"
	);
}

/// Rungs mirror the source's timescale, group keys, and timestamps rather than anything numbered
/// per instance, so a cold fetch on another instance transcodes the source group live serves at the
/// same key.
#[tokio::test(start_paused = true)]
async fn instances_mirror_source_groups() {
	for (timescale, tick) in [(moq_net::Timescale::MICRO, 1), (moq_net::Timescale::NANO, 1_000)] {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(timescale);
		let source = source_broadcast_on(2, 5, info);
		let expected = |sequence: u64| {
			let timestamps: Vec<_> = (0..5).map(|index| (sequence * 5 + index) * FRAME).collect();
			(timestamps[0] * tick, timestamps)
		};

		// The live loop serves the latest source group, at its key.
		let live = Running::serving(&source.broadcast, software(&[120])).await;
		let rung = live.rung("video/120p");
		assert_eq!(rung.info().await.unwrap().timescale, Some(timescale));
		let latest = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::LATEST)]);
		let mut subscriber = rung.subscribe(latest).await.unwrap().ordered();
		let mut group = subscriber.next_group().await.unwrap().unwrap();
		assert_eq!((group.start, presented(&mut group).await), expected(1));

		// Fresh instances have neither group cached, so each fetch fills from the source.
		for _ in 0..2 {
			let cold = Running::serving(&source.broadcast, software(&[120])).await;
			for sequence in [1, 0] {
				let (start, timestamps) = expected(sequence);
				let mut fetched = cold.rung("video/120p").fetch_group(start, None).await.unwrap();
				assert_eq!(
					(fetched.start, presented(&mut fetched).await),
					(start, timestamps),
					"group {sequence} at {timescale:?}"
				);
			}
		}
	}
}

/// A source moving onto a track that never answers keeps the transcoder serving: rung requests
/// are still answered, and a newer catalog snapshot drops the move.
#[tokio::test(start_paused = true)]
async fn an_unanswered_source_track_leaves_the_ladder_serving() {
	let mut source = source_catalog(320, 240);
	// Serves any track nothing created, and answers none of them.
	let _withheld = source.broadcast.requests();
	let config = Config {
		source: Some(moq_net::path::Relative::new(".").unwrap()),
		..software(&[120])
	};
	let mut run = Running::start(&source.broadcast, config);
	run.until(|catalog| catalog.video.renditions.contains_key("video/120p"))
		.await;

	let track = |catalog: &moq_mux::catalog::hang::Catalog| catalog.video.renditions["video"].track.clone();
	source.move_to("withheld");
	let derived = kio::clock::timeout(WAIT, run.until(|catalog| track(catalog).is_some()))
		.await
		.expect("the transcoder follows the snapshot");
	assert!(
		derived.video.renditions.contains_key("video/120p"),
		"the ladder keeps serving until the move resolves"
	);
	kio::clock::timeout(WAIT, run.rung("video/120p").info())
		.await
		.expect("a rung request is answered while the move waits")
		.unwrap();

	source.resize(320, 240);
	kio::clock::timeout(WAIT, run.until(|catalog| track(catalog).is_none()))
		.await
		.expect("a newer snapshot drops the move");
}

/// A source that closes while the transcoder waits on its track's timescale ends the
/// transcoder, even though its catalog track stays open.
#[tokio::test]
async fn a_source_closed_before_its_timescale_ends_the_transcoder() {
	kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
	let mut source = source_catalog(320, 240);
	let mut withheld = source.broadcast.requests();
	source.move_to("withheld");
	let mut run = Running::start(&source.broadcast, software(&[120]));

	let request = kio::clock::timeout(WAIT, withheld.requested_track())
		.await
		.expect("the transcoder asks for the source track")
		.unwrap();
	assert_eq!(request.name(), "withheld");
	source.broadcast.close();
	assert!(
		run.ended().await.is_err(),
		"a source gone before its ladder is no clean end"
	);
	drop(request);
}

/// A source broadcast whose catalog offers a 1080p H.265 rendition next to a
/// 360p H.264 one, the way a simulcasting publisher would. The tracks exist
/// but carry no media, since no rung encodes until someone asks.
fn mixed_codec_source() -> (Source, moq_net::track::Producer) {
	let mut hevc = hang::catalog::VideoConfig::new(hang::catalog::H265 {
		in_band: true,
		profile_space: 0,
		profile_idc: 1,
		profile_compatibility_flags: [0x60, 0, 0, 0],
		tier: hang::catalog::Tier::Main,
		level_idc: 120,
		constraint_flags: [0x90, 0, 0, 0, 0, 0],
	});
	hevc.coded_width = Some(1920);
	hevc.coded_height = Some(1080);
	hevc.bitrate = Some(6_000_000);
	let mut source = source_catalog(640, 360);
	source.catalog.modify(None).unwrap().video.insert("hevc", hevc).unwrap();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let track = source.broadcast.create_track("hevc", info).unwrap();
	(source, track)
}

/// A larger rendition this host can't decode must not win the source. With
/// only the software decoder, the 1080p H.265 entry would be chosen, sized a
/// ladder the H.264 one can't serve, and failed the moment a rung was asked for.
#[tokio::test(start_paused = true)]
async fn an_undecodable_larger_rendition_is_not_the_source() {
	let (source, _hevc) = mixed_codec_source();
	let mut run = Running::start(&source.broadcast, software(&[720, 120]));
	let derived = run.until(|catalog| !catalog.video.renditions.is_empty()).await;
	// Sized against the 640x360 H.264 rendition: no room for 720p, and 120p is
	// 212 wide either way.
	let names: Vec<_> = derived.video.renditions.keys().map(String::as_str).collect();
	assert_eq!(
		names,
		["video/120p"],
		"the ladder was sized against the H.265 rendition"
	);
}

/// A decoder forced by name that this build doesn't have leaves nothing to
/// transcode from, and `run` has to say so rather than wait forever.
#[tokio::test]
async fn a_missing_decoder_is_refused() {
	kio::clock::host_time(); // real encoder and decoder threads, timed on the host clock
	let (source, _hevc) = mixed_codec_source();
	let mut config = software(&[120]);
	config.decoder.backend = moq_video::decode::Backend::Named("missing".to_string());
	match Running::start(&source.broadcast, config).ended().await {
		// Why the largest rendition's decoder refused.
		Err(Error::Video(moq_video::Error::UnknownDecoder { name, codec, .. })) => {
			assert_eq!(name, "missing");
			assert_eq!(codec, moq_video::decode::Codec::H265);
		}
		other => panic!("expected the decoder's refusal, got {other:?}"),
	}
}

/// Losing the catalog on startup must report the codec failure that ended the run.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "UnknownDecoder")]
async fn serving_reports_the_decoder_failure() {
	let source = source_catalog(320, 240);
	let mut config = software(&[120]);
	config.decoder.backend = moq_video::decode::Backend::Named("missing".into());
	Running::serving(&source.broadcast, config).await;
}

/// A serving transcoder terminates, rather than hang in its shutdown drain with a rung that was never
/// subscribed, once its source is gone, closes with its catalog track still open, or drops that
/// catalog alone. None of them is a catalog FIN, so the derivative is left unfinished.
#[tokio::test(start_paused = true)]
async fn a_source_going_offline_ends_the_transcoder() {
	enum End {
		Drop,
		Close,
		Catalog,
	}
	for end in [End::Drop, End::Close, End::Catalog] {
		let source = source_broadcast(1, 3);
		let mut run = Running::serving(&source.broadcast, software(&[120])).await;
		let _held = match end {
			End::Drop => {
				drop(source);
				None
			}
			End::Close => {
				source.broadcast.close();
				Some((source.broadcast, Some(source.catalog)))
			}
			End::Catalog => {
				drop(source.catalog);
				Some((source.broadcast, None))
			}
		};
		run.ended().await.unwrap();
		assert!(run.catalogs.next().await.is_err(), "offline is not a catalog FIN");
	}
}

/// A rung finishes only when its source track finishes. Any other end, here
/// the source dropping, drops the rung: a finish would declare an end that a
/// later serve of the same name, starting over, could fall below.
#[tokio::test(start_paused = true)]
async fn a_rung_finishes_only_with_its_source() {
	for finish in [true, false] {
		let source = source_catalog(320, 240);
		let run = Running::serving(&source.broadcast, software(&[120])).await;
		let mut rung = subscribe(&run.output, "video/120p").await;
		let group = media_group(&source._track, Open::Append, frames(0, 1));
		group.finish().unwrap();
		match finish {
			true => drop(source._track.clone().finish().unwrap()),
			false => drop(source._track),
		}

		let ended = loop {
			match rung.recv_group().await {
				Ok(Some(_)) => continue,
				ended => break ended,
			}
		};
		assert_eq!(ended.is_ok(), finish, "{:?}", ended.err());
	}
}

// These tests run on a current-thread runtime. Capture the tasks that drive
// both sides of the codec boundary without changing another test's filter.
fn hardware_logs() -> tracing::subscriber::DefaultGuard {
	let subscriber = tracing_subscriber::fmt()
		.with_test_writer()
		.with_env_filter("moq_video=trace,moq_transcode=trace")
		.finish();
	tracing::subscriber::set_default(subscriber)
}

#[test]
fn hardware_logs_include_both_codec_and_transcoder() {
	let _logs = hardware_logs();
	assert!(tracing::enabled!(target: "moq_transcode::rung", tracing::Level::WARN));
	assert!(tracing::enabled!(target: "moq_video::decode", tracing::Level::WARN));
}

/// The catalog can close while a codec thread still owns the task's final result.
/// Simulated time passing in between must not replace that result with a timeout.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "Transcoder::run returned Ok(NoSource)")]
async fn catalog_end_reports_the_task_even_after_the_clock_advances() {
	let source = moq_net::broadcast::Info::default().produce();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.consume(), output.clone(), Default::default()).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::hang(output.consume().track(hang::Catalog::DEFAULT_NAME).unwrap());
	drop(transcoder);
	let (release, wait) = tokio::sync::oneshot::channel();
	let mut task = tokio::spawn(async move {
		wait.await.unwrap();
		Ok(RunOutcome::NoSource)
	});
	let mut reading = std::pin::pin!(await_timed(&mut catalogs, &mut task, |_| false));
	assert!(futures_util::poll!(&mut reading).is_pending());
	tokio::time::advance(WAIT).await;
	assert!(futures_util::poll!(&mut reading).is_pending());
	release.send(()).unwrap();
	reading.await;
}
