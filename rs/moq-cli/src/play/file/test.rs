use std::time::Duration;

use futures_util::FutureExt;
use hang::catalog::VideoCodec;
use moq_mux::catalog::hang::Wire;
use moq_net::bandwidth::{Rate, Viewers};

use super::*;
use crate::wav::test::{LEAD_IN, PLAYBACK_DELAY, PLAYBACK_STRETCH, Playback};

type VideoManifest = crate::metrics::Video;
type VideoRendition = crate::metrics::VideoRendition;
const MAX_RENDITIONS: usize = 64;

/// Each payload leaves out what it doesn't know. The shared envelope adds its kind.
#[test]
fn records_are_tagged() {
	let frame = serde_json::to_value(Record::Frame {
		index: 2,
		pts: 66.666,
		wall: 1.0,
		at: 5.0,
		width: 320,
		height: 180,
	})
	.unwrap();
	assert_eq!(
		frame,
		serde_json::json!({"index": 2, "pts": 66.666, "wall": 1.0, "at": 5.0, "width": 320, "height": 180})
	);

	let mut video = VideoManifest {
		frames: Some(3),
		..Default::default()
	};
	for name in ["video/sd", "video/hd", "video/sd"] {
		video.playing(rendition(name, Some("vp8")));
	}
	let manifest = Manifest {
		moq: "1.0.0",
		implementation: "moq-rs",
		start: 7.0,
		video: Some(video),
		..Default::default()
	};
	let manifest = serde_json::to_value(manifest).unwrap();
	assert_eq!(
		manifest,
		serde_json::json!({
			"moq": "1.0.0",
			"implementation": "moq-rs",
			"start": 7.0,
			"video": {
				"rendition": "video/sd",
				"codec": "vp8",
				"decoder": "fake",
				"renditions": [
					{"rendition": "video/sd", "codec": "vp8", "decoder": "fake"},
					{"rendition": "video/hd", "codec": "vp8", "decoder": "fake"},
				],
				"frames": 3,
			},
		})
	);
}

fn rendition(name: &str, codec: Option<&str>) -> VideoRendition {
	VideoRendition {
		rendition: name.into(),
		codec: codec.map(Into::into),
		decoder: "fake".into(),
	}
}

/// A rendition the catalog drops while it plays keeps its codec, and one listing it never
/// says none, rather than another's.
#[test]
fn a_dropped_rendition_keeps_its_codec() {
	let mut video = VideoManifest::default();
	video.playing(rendition("hd", Some("vp8")));
	video.playing(rendition("hd", None));
	assert!(video.last == Some(rendition("hd", Some("vp8"))));
	video.playing(rendition("sd", None));
	assert!(video.last == Some(rendition("sd", None)));
	assert_eq!(video.renditions.len(), 2);
}

/// A publisher that keeps renaming its renditions cannot grow the manifest without end.
#[test]
fn the_renditions_listed_are_bounded() {
	let mut video = VideoManifest::default();
	for index in 0..2 * MAX_RENDITIONS {
		video.playing(rendition(&index.to_string(), None));
	}
	assert_eq!(video.renditions.len(), MAX_RENDITIONS);
	let last = (2 * MAX_RENDITIONS - 1).to_string();
	assert!(video.last == Some(rendition(&last, None)));
}

/// A rendition's coded sides and preference.
type Rung = (u32, u32, i32);

/// The size a file whose first picture is `first` gets from a catalog of `rungs`, the first
/// playing, of which `name` alone may play when given. It is the same whether or not the
/// publisher has disabled the others for now.
fn canvas_of(first: (u32, u32), rungs: &[Rung], name: Option<&str>) -> (u32, u32) {
	let [enabled, disabled] = [true, false].map(|others| canvas_with(first, rungs, name, others));
	assert_eq!(enabled, disabled);
	enabled
}

fn canvas_with(first: (u32, u32), rungs: &[Rung], name: Option<&str>, others: bool) -> (u32, u32) {
	let mut catalog = Catalog::default();
	for (index, (width, height, preference)) in rungs.iter().enumerate() {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		(config.coded_width, config.coded_height) = (Some(*width), Some(*height));
		config.preference = *preference;
		config.enabled = index == 0 || others;
		catalog.video.insert(&index.to_string(), config).unwrap();
	}
	let mut video = moq_mux::select::Video::default();
	if let Some(name) = name {
		video = video.name(name);
	}
	let listing = Listing {
		select: moq_mux::select::Broadcast::default().video(video),
		catalog: Some(Arc::new(catalog)),
		rendition: Some("0".into()),
	};
	let size = listing.header(first.into()).unwrap().size;
	(size.width, size.height)
}

/// The file takes the largest size playback may switch to.
#[test]
fn the_canvas_is_the_largest_rendition_in_reach() {
	let ladder = [(320, 180, 0), (1280, 720, 0), (640, 360, 0)];
	assert_eq!(canvas_of((320, 180), &ladder, None), (1280, 720));
	// One rendition named is the only size.
	assert_eq!(canvas_of((320, 180), &ladder, Some("0")), (320, 180));
	// Bandwidth never switches to another preference, such as the portrait ladder.
	assert_eq!(
		canvas_of((320, 180), &[(320, 180, 0), (1280, 720, 0), (1080, 1920, -1)], None),
		(1280, 720)
	);
	// A tie stays turned like the first picture.
	assert_eq!(
		canvas_of((320, 180), &[(320, 180, 0), (720, 1280, 0), (1280, 720, 0)], None),
		(1280, 720)
	);
	// The first picture is never scaled down to a catalog that says less.
	assert_eq!(canvas_of((640, 360), &[(320, 180, 0)], None), (640, 360));
	// Sizes no 4:2:0 file can hold: rounded down to even, or left out.
	assert_eq!(canvas_of((320, 180), &[(853, 481, 0)], None), (852, 480));
	for impossible in [(1, 1080), (0, 0), (y4m::MAX_SIDE + 2, 1080), (u32::MAX, u32::MAX)] {
		assert_eq!(
			canvas_of((320, 180), &[(impossible.0, impossible.1, 0)], None),
			(320, 180)
		);
	}
}

/// Pictures the file's size are written untouched, and others scaled to it either way, each
/// recorded at the size it was decoded.
#[tokio::test]
async fn pictures_are_scaled_to_the_file() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let directory = tempfile::tempdir().unwrap();
	let (video, metrics) = (directory.path().join("out.y4m"), directory.path().join("out.ndjson"));
	let mut writers = Writers {
		video: Some(Video::Pending(video.clone())),
		audio: None,
		progress: None,
		metrics: Some(crate::metrics::Writer::create(&metrics, "play").unwrap()),
	};
	let header = y4m::Header {
		size: moq_video::Size::new(8, 4),
		framerate: moq_video::FrameRate::new(30, 1).unwrap(),
	};
	let sizes = [(4, 2), (8, 4), (16, 8), (8, 4)];
	let native: Vec<u8> = (0..48).collect();
	for (index, (width, height)) in sizes.into_iter().enumerate() {
		let size = moq_video::Size::new(width, height);
		let data = match size == header.size {
			true => native.clone(),
			false => vec![100; moq_video::I420::len(size).unwrap()],
		};
		let surface = moq_video::Surface::I420(moq_video::I420::new(size, data).unwrap());
		let timestamp = moq_net::Timestamp::from_micros(index as u64).unwrap();
		writers
			.picture(
				moq_video::Frame::new(timestamp, surface),
				Stamp { wall: 0.0, at: 0.0 },
				header,
			)
			.unwrap();
	}
	writers.finish(Manifest::default(), "ok").unwrap();

	let mut reader = y4m::Reader::new(std::io::BufReader::new(File::open(video).unwrap())).unwrap();
	assert_eq!(reader.header(), header);
	for expected in [vec![100; 48], native.clone(), vec![100; 48], native] {
		assert_eq!(reader.next().unwrap().unwrap().data(), expected);
	}
	assert!(reader.next().unwrap().is_none());
	let (frames, _) = lines(&metrics);
	assert_eq!(decoded(&frames), sizes);
}

const FRAME_DURATION: Duration = Duration::from_millis(40);
/// Pictures sent before the track ends or fails.
const PICTURES: u64 = 10;
/// How far playback trails the publisher: short enough that each picture is decoded as it
/// arrives, and past the moments a test waits after the last one, so that one is decoded but
/// not yet written when the player learns how the track ended.
const DELAY: Duration = Duration::from_millis(100);
const MOMENT: Duration = Duration::from_millis(10);

/// A published broadcast with one video track.
struct Published {
	origin: moq_net::origin::Producer,
	route: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	video: moq_mux::container::Producer<Wire, VideoConfig>,
}

impl Published {
	fn new(origin: moq_net::origin::Producer) -> Self {
		let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let track = route
			.broadcast()
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let config = VideoConfig::new(VideoCodec::VP8);
		let video = catalog
			.video(track, Wire::legacy(moq_mux::container::Kind::Video), config)
			.unwrap();
		Self {
			origin,
			route,
			catalog,
			video,
		}
	}

	/// Publish at `room` on `origin`, and send every picture in real time.
	async fn send(origin: moq_net::origin::Producer) -> Self {
		let mut published = Self::new(origin);
		for index in 0..PICTURES {
			let timestamp = moq_net::Timestamp::from_micros(index * FRAME_DURATION.as_micros() as u64).unwrap();
			let picture = moq_mux::container::Frame::new(timestamp, bytes::Bytes::from_static(b"picture"));
			published.video.write(picture.with_keyframe(index == 0)).unwrap();
			kio::clock::sleep(FRAME_DURATION).await;
		}
		published
	}
}

/// The `--metrics` lines at `path`: each picture's, and the manifest.
fn lines(path: &Path) -> (Vec<serde_json::Value>, serde_json::Value) {
	let mut lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
		.unwrap()
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let summary = lines.pop().expect("no metrics");
	assert_eq!(summary["type"], "summary", "{summary}");
	assert_eq!(summary["schema"]["version"], 1, "{summary}");
	assert_eq!(summary["schema"]["command"], "play", "{summary}");
	assert!(
		matches!(
			summary["schema"]["session"]["status"].as_str(),
			Some("ok" | "error" | "aborted")
		),
		"{summary}"
	);
	(lines, summary["schema"]["media"].clone())
}

/// The size each picture was decoded at.
fn decoded(frames: &[serde_json::Value]) -> Vec<(u32, u32)> {
	let side = |frame: &serde_json::Value, side: &str| u32::try_from(frame[side].as_u64().unwrap()).unwrap();
	frames
		.iter()
		.map(|frame| (side(frame, "width"), side(frame, "height")))
		.collect()
}

/// What a recording wrote.
struct Recorded {
	/// The Y4M file's size, which every picture in it has.
	size: moq_video::Size,
	frames: Vec<serde_json::Value>,
	manifest: serde_json::Value,
	/// When playback ended, in microseconds since it started, before the writer caught up.
	ended: u64,
	writing: Writing,
}

/// How the host schedules the thread writing the files.
#[derive(Clone, Copy, Debug)]
enum Writing {
	/// As it comes, normally keeping up with playback.
	Free,
	/// Not at all until the publisher is done, so every picture waits in the queue.
	Held,
}

/// Record what `publish` sends to files in virtual time, checking that every picture and the
/// manifest reach the disk however playback ends.
async fn recorded(publish: impl AsyncFnOnce(moq_net::origin::Producer)) -> anyhow::Result<()> {
	record_within(None, Writing::Free, publish).await.0
}

/// [`recorded`], within `viewers`' slice of a receive estimate, returning what was written too.
async fn record_within(
	viewers: Option<Viewers>,
	writing: Writing,
	publish: impl AsyncFnOnce(moq_net::origin::Producer),
) -> (anyhow::Result<()>, Recorded) {
	let (result, recorded) = record_until(std::future::pending(), viewers, writing, publish).await;
	recorded.check_complete();
	(result, recorded)
}

impl Recorded {
	fn pts(&self) -> Vec<u64> {
		let pts = |frame: &serde_json::Value| (frame["pts"].as_f64().unwrap() * 1_000.0).round() as u64;
		self.frames.iter().map(pts).collect()
	}

	/// Assert that every picture sent was written once, in order, saying how one was lost.
	fn check_complete(&self) {
		let pts = self.pts();
		if pts == sent() {
			return;
		}
		let Self {
			frames,
			manifest,
			ended,
			writing,
			..
		} = self;
		let context = format!("writer {writing:?}, ended at {ended} us: {manifest}\n{frames:#?}");
		let missing = sent()[pts.len().min(sent().len() - 1)];
		let Some(last) = frames.last().filter(|_| sent().starts_with(&pts)) else {
			panic!("lost or repeated a picture that later ones followed, wrote {pts:?}, {context}");
		};
		let due = (last["at"].as_f64().unwrap() * 1_000.0).round() as u64 + missing
			- (last["pts"].as_f64().unwrap() * 1_000.0).round() as u64;
		if *ended < due {
			panic!("playback ended before picture {missing} was due at {due} us, {context}");
		}
		panic!("playback went on without picture {missing}, due at {due} us, {context}");
	}
}

/// The timestamp of every picture a test sends, in microseconds.
fn sent() -> Vec<u64> {
	(0..PICTURES)
		.map(|index| index * FRAME_DURATION.as_micros() as u64)
		.collect()
}

/// Notes when it drops, in microseconds since `start`.
struct Dropped<'a> {
	start: kio::clock::Instant,
	at: &'a std::cell::Cell<u64>,
}

impl Drop for Dropped<'_> {
	fn drop(&mut self) {
		self.at.set(self.start.elapsed().as_micros() as u64);
	}
}

/// Record what `publish` sends until `stop`, checking only that the files agree on what they hold.
async fn record_until(
	stop: impl Future<Output = anyhow::Result<()>>,
	viewers: Option<Viewers>,
	writing: Writing,
	publish: impl AsyncFnOnce(moq_net::origin::Producer),
) -> (anyhow::Result<()>, Recorded) {
	let directory = tempfile::tempdir().unwrap();
	let start = kio::clock::Instant::now();
	let (release, hold) = std::sync::mpsc::channel();
	let outputs = Outputs {
		video: Some(directory.path().join("out.y4m")),
		audio: None,
		metrics: Some(directory.path().join("out.ndjson")),
		format: Default::default(),
		start,
		audio_trace: None,
		hold: matches!(writing, Writing::Held).then_some(hold),
	};
	let (video, metrics) = (outputs.video.clone().unwrap(), outputs.metrics.clone().unwrap());

	let origin = moq_tokio::origin::spawn();
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(Default::default()));
	config.delay = moq_watch::Delay::Fixed(DELAY);
	config.viewers = viewers;
	let select = config.select.clone();
	let path = moq_net::Path::new("room").unwrap();
	let (player, driver) = moq_watch::Player::test(origin.consume(), path, config).unwrap();
	tokio::spawn(driver.run());

	let mut feedback = Feedback::new(None, Default::default());
	// Playback drops what stops it as it ends.
	let ended = std::cell::Cell::new(0);
	let dropped = Dropped { start, at: &ended };
	let stop = async move {
		let _dropped = dropped;
		stop.await
	};
	let play = async {
		let network = tokio::task::JoinSet::new();
		let play = record(
			player,
			select,
			outputs,
			None,
			&mut feedback,
			network,
			stop,
			Arc::new(std::sync::atomic::AtomicBool::new(false)),
		);
		let publish = async {
			publish(origin).await;
			if matches!(writing, Writing::Held) {
				assert!(!video.exists(), "the held writer wrote");
			}
			drop(release);
		};
		tokio::join!(play, publish).0
	};
	let result = tokio::select! {
		biased;
		result = play => result,
		// The file writer's thread holds the paused clock still, so it is advanced by hand.
		// Nothing else runs on a thread of its own, and the writer hands nothing back until it
		// is done, so the host's scheduling changes nothing that plays.
		() = async {
			loop {
				tokio::time::advance(Duration::from_millis(1)).await;
				tokio::task::yield_now().await;
			}
		} => unreachable!("it advances until the player exits"),
	};

	let (frames, manifest) = lines(&metrics);
	assert_eq!(manifest["video"]["frames"], frames.len() as u64, "{manifest}");
	// Both clocks pace the pictures alike, from the start of playback.
	let start = manifest["start"].as_f64().unwrap();
	for frame in &frames {
		let (wall, at) = (frame["wall"].as_f64().unwrap(), frame["at"].as_f64().unwrap());
		assert!(
			(wall - (start + at)).abs() <= 0.001,
			"{frame} on a playback from {start}"
		);
	}
	let mut reader = y4m::Reader::new(std::io::BufReader::new(File::open(video).unwrap())).unwrap();
	let mut pictures = 0;
	while reader.next().unwrap().is_some() {
		pictures += 1;
	}
	assert_eq!(pictures, frames.len());
	let size = reader.header().size;
	let recorded = Recorded {
		size,
		frames,
		manifest,
		ended: ended.get(),
		writing,
	};
	(result, recorded)
}

/// Assert that playback failed for the track that was cut short.
fn cut_short(result: anyhow::Result<()>) {
	let err = format!("{:#}", result.expect_err("a truncated track exited cleanly"));
	assert!(err.starts_with("playback was cut short: "), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_exits_cleanly() {
	recorded(async |origin| {
		let mut published = Published::send(origin).await;
		let _finished = published.video.finish().unwrap();
		published.catalog.finish().unwrap();
		kio::clock::sleep(DELAY * 2).await;
	})
	.await
	.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_closes_before_a_second_subscription() {
	finish_without_linger(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_exits_even_when_online_was_coalesced() {
	finish_without_linger(false).await;
}

/// Drive the player and file presenter separately. The origin stays open to reconnect,
/// and no spawned task gets a turn between seeing Online and the publisher leaving.
async fn finish_without_linger(present_online: bool) {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut published = Published::new(moq_tokio::origin::spawn());
	let track = published
		.route
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut audio = published
		.catalog
		.audio(
			track,
			Wire::legacy(moq_mux::container::Kind::Audio),
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, wav::SAMPLE_RATE, 1),
		)
		.unwrap();
	let directory = tempfile::tempdir().unwrap();
	let metrics = directory.path().join("out.ndjson");
	let wav = directory.path().join("out.wav");
	let outputs = Outputs {
		video: Some(directory.path().join("out.y4m")),
		audio: Some(wav.clone()),
		metrics: Some(metrics.clone()),
		format: Default::default(),
		start: Instant::now(),
		audio_trace: None,
		hold: None,
	};
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(outputs.format));
	config.delay = moq_watch::Delay::Fixed(Duration::ZERO);
	config.stretch = Duration::ZERO;
	let select = config.select.clone();
	let (player, mut driver) =
		moq_watch::Player::test(published.origin.consume(), moq_net::Path::new("room").unwrap(), config).unwrap();
	let mut feedback = Feedback::new(None, Default::default());
	let play = record(
		player,
		select,
		outputs,
		None,
		&mut feedback,
		tokio::task::JoinSet::new(),
		std::future::pending(),
		Arc::new(std::sync::atomic::AtomicBool::new(false)),
	);
	tokio::pin!(play);
	// Attach both readers while still offline.
	assert!(play.as_mut().now_or_never().is_none());
	tokio::select! {
		() = kio::wait(|waiter| driver.poll_run(waiter)) => panic!("player stopped before subscribing"),
		() = async {
			for mut demand in [audio.demand(), published.video.demand()] {
				while !demand.wanted_changed().await.unwrap() {}
			}
		} => {}
	}
	// One mix block, due after the publisher has already left.
	let samples = (u128::from(wav::SAMPLE_RATE) * MOMENT.as_millis() / 1000) as usize;
	let packet = moq_mux::container::Frame::new(moq_net::Timestamp::ZERO, 0.25f32.to_le_bytes().repeat(samples));
	audio.write(packet.with_keyframe(true)).unwrap();
	published.video.write(keyframe(0)).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(driver.poll_run(&waiter).is_pending());
	if present_online {
		assert!(play.as_mut().now_or_never().is_none());
	}
	let _audio = audio.finish().unwrap();
	let _video = published.video.finish().unwrap();
	published.catalog.finish().unwrap();
	published.route.broadcast().close();
	assert!(published.route.broadcast().consume().is_closed());
	assert!(driver.poll_run(&waiter).is_pending());
	clock.advance(MOMENT).unwrap();
	assert!(driver.poll_run(&waiter).is_pending());

	// A single poll must reach the drain and drop the player, releasing the driver.
	assert!(play.as_mut().now_or_never().is_none());
	assert!(driver.poll_run(&waiter).is_ready(), "still waiting for the publisher");
	play.await.unwrap();
	let (frames, _) = lines(&metrics);
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0]["pts"], 0.0);
	let playback = Playback::read(&wav, moq_audio::Layout::Stereo, "zero linger");
	assert_eq!(playback.frames, samples as u64);
	assert_eq!(playback.first_signal, Some(0));
}

#[tokio::test(start_paused = true)]
async fn a_track_failing_after_the_catalog_finishes_is_an_error() {
	cut_short(
		recorded(async |origin| {
			let mut published = Published::send(origin).await;
			published.catalog.finish().unwrap();
			kio::clock::sleep(MOMENT).await;
			drop(published.video);
			kio::clock::sleep(DELAY * 2).await;
		})
		.await,
	);
}

#[tokio::test(start_paused = true)]
async fn a_track_failing_before_the_catalog_finishes_is_an_error() {
	cut_short(
		recorded(async |origin| {
			let mut published = Published::send(origin).await;
			drop(published.video);
			kio::clock::sleep(MOMENT).await;
			published.catalog.finish().unwrap();
			kio::clock::sleep(DELAY * 2).await;
		})
		.await,
	);
}

/// A publisher that drops may come back, so its failure is reported only once nothing can.
#[tokio::test(start_paused = true)]
async fn an_origin_closing_after_a_failure_is_an_error() {
	cut_short(
		recorded(async |origin| {
			let Published {
				origin,
				route,
				catalog,
				video,
			} = Published::send(origin).await;
			drop(video);
			kio::clock::sleep(MOMENT).await;
			drop((route, catalog));
			kio::clock::sleep(MOMENT).await;
			drop(origin);
		})
		.await,
	);
}

/// Stopping a recording early finishes its files with every picture it had, including those
/// decoded but not yet due.
#[tokio::test(start_paused = true)]
async fn a_stopped_recording_keeps_every_picture_it_had() {
	const HAD: usize = 6;
	for writing in [Writing::Free, Writing::Held] {
		let stop = async {
			// Between two pictures.
			kio::clock::sleep(FRAME_DURATION * HAD as u32 - FRAME_DURATION / 2).await;
			Ok(())
		};
		let (result, recorded) = record_until(stop, None, writing, async |origin| {
			Published::send(origin).await;
		})
		.await;
		result.unwrap();
		assert_eq!(recorded.pts(), sent()[..HAD], "{writing:?}: {}", recorded.manifest);
	}
}

/// A signal another test raises reaches every listener in the process, and must not stop a
/// recording that was not told to listen: #14404 lost its tail to one.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_signal_for_another_test_leaves_a_recording_whole() {
	let _signals = crate::tests::SIGNALS.lock().await;
	// Its handler keeps the signal from killing the process.
	let mut listener = crate::Signals::new().unwrap();
	let publish = async |origin| {
		// Midway, with pictures still to come.
		let raise = async {
			kio::clock::sleep(FRAME_DURATION * 5).await;
			crate::tests::raise(libc::SIGTERM);
			listener.recv().await;
		};
		let (mut published, ()) = tokio::join!(Published::send(origin), raise);
		let _finished = published.video.finish().unwrap();
		published.catalog.finish().unwrap();
		kio::clock::sleep(DELAY * 2).await;
	};
	record_within(None, Writing::Free, publish).await.0.unwrap();
}

/// One picture of its own group, so playback can switch at any.
fn keyframe(index: u64) -> moq_mux::container::Frame {
	let timestamp = moq_net::Timestamp::from_micros(index * FRAME_DURATION.as_micros() as u64).unwrap();
	moq_mux::container::Frame::new(timestamp, bytes::Bytes::from_static(b"picture")).with_keyframe(true)
}

/// What keeps playback on the low rendition at first.
#[derive(Clone, Copy, PartialEq)]
enum Held {
	/// The player's share of its receive estimate.
	Viewer,
	/// The publisher, which disables what it cannot afford to send.
	Publisher,
}

/// Bandwidth moves playback up a ladder and back down, all into one file at the size of the
/// ladder's top, with each picture's own size beside it.
#[tokio::test(start_paused = true)]
async fn a_file_holds_every_rendition_played() {
	climb(Held::Viewer, Writing::Free).await;
	climb(Held::Viewer, Writing::Held).await;
}

/// A rendition disabled when the file starts still sizes it, as it plays once enabled again,
/// and not before.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_sizes_the_file() {
	climb(Held::Publisher, Writing::Free).await;
	climb(Held::Publisher, Writing::Held).await;
}

/// Record a ladder that plays low, then high, then low again, `held` low at first.
async fn climb(held: Held, writing: Writing) {
	const SCARCE: Rate = Rate::from_bps(300_000);
	const PLENTY: Rate = Rate::from_bps(10_000_000);
	const LOW: (u32, u32) = (320, 180);
	const HIGH: (u32, u32) = (1280, 720);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(if held == Held::Viewer { SCARCE } else { PLENTY }))
		.unwrap();
	let viewers = Viewers::new(estimate.weak());

	let (result, recorded) = record_within(Some(viewers), writing, async |origin| {
		let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let mut ladder: Vec<_> = [
			("low", LOW, 200_000, 0),
			("high", HIGH, 2_000_000, 0),
			("tall", (1080, 1920), 100_000, -1),
		]
		.into_iter()
		.map(|(name, (width, height), bitrate, preference)| {
			let track = route
				.broadcast()
				.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
				.unwrap();
			let mut config = VideoConfig::new(VideoCodec::VP8);
			(config.coded_width, config.coded_height) = (Some(width), Some(height));
			config.bitrate = Some(bitrate);
			config.preference = preference;
			config.enabled = name != "high" || held == Held::Viewer;
			catalog
				.video(track, Wire::legacy(moq_mux::container::Kind::Video), config)
				.unwrap()
		})
		.collect();
		for index in 0..PICTURES {
			match index {
				3 => {
					estimate.set(Some(PLENTY)).unwrap();
					let enable =
						|catalog: &mut Catalog| catalog.video.renditions.get_mut("high").unwrap().enabled = true;
					catalog.mutate(enable, None).unwrap();
				}
				6 => estimate.set(Some(SCARCE)).unwrap(),
				_ => {}
			}
			for (rung, rendition) in ladder.iter_mut().enumerate() {
				// Nothing encodes a disabled rendition.
				if rung != 1 || held == Held::Viewer || index >= 3 {
					rendition.write(keyframe(index)).unwrap();
				}
			}
			kio::clock::sleep(FRAME_DURATION).await;
		}
		// Present the tail first: once a rendition ends, playback moves to the next one listed,
		// which would hand out what is still queued at its own size.
		kio::clock::sleep(DELAY * 2).await;
		let _finished: Vec<_> = ladder
			.into_iter()
			.map(|rendition| rendition.finish().unwrap())
			.collect();
		catalog.finish().unwrap();
		kio::clock::sleep(DELAY * 2).await;
	})
	.await;
	result.unwrap();

	assert_eq!(recorded.size, moq_video::Size::from(HIGH));
	let mut sizes = decoded(&recorded.frames);
	sizes.dedup();
	assert_eq!(sizes, [LOW, HIGH, LOW], "{:?}", recorded.frames);
	let played: Vec<_> = recorded.manifest["video"]["renditions"]
		.as_array()
		.unwrap()
		.iter()
		.map(|played| played["rendition"].as_str().unwrap())
		.collect();
	assert_eq!(played, ["low", "high"], "{}", recorded.manifest);
}

/// A mono file is pulled, written, and described as one channel, beside when it started and what a
/// stall longer than the delay cost it.
#[tokio::test(start_paused = true)]
async fn a_mono_file_records_what_its_audio_gave_up() {
	const PACKET: u64 = 960;
	const PACKET_DURATION: Duration = Duration::from_millis(20);
	let directory = tempfile::tempdir().unwrap();
	let (audio, metrics) = (directory.path().join("out.wav"), directory.path().join("out.ndjson"));
	let mut format = moq_watch::audio::Format::default();
	format.layout = moq_audio::Layout::Mono;
	let outputs = Outputs {
		video: None,
		audio: Some(audio.clone()),
		metrics: Some(metrics.clone()),
		format,
		start: kio::clock::Instant::now(),
		audio_trace: None,
		hold: None,
	};
	kio::clock::sleep(MOMENT).await;

	let origin = moq_tokio::origin::spawn();
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(format));
	config.delay = moq_watch::Delay::Fixed(DELAY);
	let select = config.select.clone();
	let path = moq_net::Path::new("room").unwrap();
	let (player, driver) = moq_watch::Player::test(origin.consume(), path, config).unwrap();
	tokio::spawn(driver.run());

	let publish = async {
		let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let track = route
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let codec = hang::catalog::AudioCodec::Pcm;
		let config = hang::catalog::AudioConfig::new(codec, wav::SAMPLE_RATE, 1);
		let mut audio = catalog
			.audio(track, Wire::legacy(moq_mux::container::Kind::Audio), config)
			.unwrap();
		let start = kio::clock::Instant::now();
		for index in 0..75 {
			// A stall holds ten packets back, then delivers them at once.
			let due = if (25..35).contains(&index) { 35 } else { index };
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * due as u32)).await;
			let timestamp = moq_net::Timestamp::from_scale(index * PACKET, u64::from(wav::SAMPLE_RATE)).unwrap();
			let payload = 0.25f32.to_le_bytes().repeat(PACKET as usize);
			let packet = moq_mux::container::Frame::new(timestamp, bytes::Bytes::from(payload));
			audio.write(packet.with_keyframe(true)).unwrap();
		}
		let _finished = audio.finish().unwrap();
		catalog.finish().unwrap();
		kio::clock::sleep(DELAY * 4).await;
	};
	let mut feedback = Feedback::new(None, Default::default());
	let play = record(
		player,
		select,
		outputs,
		None,
		&mut feedback,
		tokio::task::JoinSet::new(),
		std::future::pending(),
		Arc::new(std::sync::atomic::AtomicBool::new(false)),
	);
	tokio::select! {
		biased;
		(result, ()) = async { tokio::join!(play, publish) } => result.unwrap(),
		// The file writer's thread holds the paused clock still, so it is advanced by hand.
		() = async {
			loop {
				tokio::time::advance(Duration::from_millis(1)).await;
				tokio::task::yield_now().await;
			}
		} => unreachable!("it advances until the player exits"),
	}

	let reader = wav::Reader::new(File::open(audio).unwrap()).unwrap();
	assert_eq!(reader.header().layout, moq_audio::Layout::Mono);
	let (_, manifest) = lines(&metrics);
	let audio = &manifest["audio"];
	assert_eq!(audio["channels"], 1, "{manifest}");
	assert_eq!(audio["at"], MOMENT.as_secs_f64() * 1000.0, "{manifest}");
	let start = manifest["start"].as_f64().unwrap() + MOMENT.as_secs_f64() * 1000.0;
	assert!(
		(audio["start"].as_f64().unwrap() - start).abs() <= 0.001,
		"both clocks agree: {manifest}"
	);
	assert_eq!(audio["underruns"], 1, "{manifest}");
	assert!(audio["accelerated"].as_f64().unwrap() > 0.0, "{manifest}");
	assert_eq!(audio["skips"], 0, "{manifest}");
	assert_eq!(audio["trimmed"], 0.0, "{manifest}");
}

/// Deschedule the file presenter for a whole clip plus the PCM reader's 200 ms history.
/// A second reader stays current to prove what the mixer played during the stall.
#[tokio::test(start_paused = true)]
async fn a_post_start_stall_keeps_audio_in_the_wav() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	for buffered in [false, true] {
		stalled(&clock, buffered).await;
	}
}

async fn stalled(clock: &kio::clock::Installed, buffered: bool) {
	const PACKET: u64 = 960;
	const PACKETS: u64 = 100;
	const STALL: Duration = Duration::from_millis(2400);
	let directory = tempfile::tempdir().unwrap();
	let (wav, metrics) = (directory.path().join("out.wav"), directory.path().join("out.ndjson"));
	let trace = Arc::new(std::sync::Mutex::new(Vec::new()));
	let mut format = moq_watch::audio::Format::default();
	format.layout = moq_audio::Layout::Mono;
	let outputs = Outputs {
		video: Some(directory.path().join("out.y4m")),
		audio: Some(wav.clone()),
		metrics: Some(metrics.clone()),
		format,
		start: Instant::now(),
		audio_trace: Some(trace.clone()),
		hold: None,
	};

	let origin = moq_tokio::origin::spawn();
	let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
	let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let track = |name, priority| {
		route
			.broadcast()
			.create_track(name, hang::container::track_info(priority))
			.unwrap()
	};
	let mut audio = catalog
		.audio(
			track("audio", hang::catalog::PRIORITY.audio),
			Wire::legacy(moq_mux::container::Kind::Audio),
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, wav::SAMPLE_RATE, 1),
		)
		.unwrap();
	let mut video = catalog
		.video(
			track("video", hang::catalog::PRIORITY.video),
			Wire::legacy(moq_mux::container::Kind::Video),
			VideoConfig::new(VideoCodec::VP8),
		)
		.unwrap();
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(format));
	if buffered {
		config.delay = moq_watch::Delay::Fixed(PLAYBACK_DELAY);
		config.stretch = PLAYBACK_STRETCH;
	}
	let select = config.select.clone();
	let (player, driver) =
		moq_watch::Player::test(origin.consume(), moq_net::Path::new("room").unwrap(), config).unwrap();
	let mut witness = player.pcm().unwrap();
	tokio::spawn(driver.run());
	let mut feedback = Feedback::new(None, Default::default());
	let play = record(
		player,
		select,
		outputs,
		None,
		&mut feedback,
		tokio::task::JoinSet::new(),
		std::future::pending(),
		Arc::new(std::sync::atomic::AtomicBool::new(false)),
	);
	tokio::pin!(play);

	let send = |index: u64| {
		let timestamp = moq_net::Timestamp::from_scale(index * PACKET, u64::from(wav::SAMPLE_RATE)).unwrap();
		let payload: Vec<u8> = (index * PACKET..(index + 1) * PACKET)
			.flat_map(|n| wav::test::tone(n).to_le_bytes())
			.collect();
		moq_mux::container::Frame::new(timestamp, bytes::Bytes::from(payload)).with_keyframe(true)
	};
	tokio::select! {
		biased;
		result = &mut play => panic!("ended before the stall: {result:?}"),
		() = async {
			for mut demand in [audio.demand(), video.demand()] {
				while !demand.wanted_changed().await.unwrap() {}
			}
			audio.write(send(0)).unwrap();
			video.write(keyframe(0)).unwrap();
			tokio::task::yield_now().await;
			clock.advance(MOMENT).unwrap();
			let block = witness.read().await.unwrap();
			assert_eq!(block.position, 0);
		} => {}
	}
	// Keep publishing and mixing, but do not poll the presenting loop.
	let mut heard_during_stall = false;
	for tick in 1..=u64::try_from(STALL.as_millis() / MOMENT.as_millis()).unwrap() {
		if tick < 2 * PACKETS && tick % 2 == 0 {
			audio.write(send(tick / 2)).unwrap();
			if tick % 4 == 0 {
				video.write(keyframe(tick / 4)).unwrap();
			}
		}
		clock.advance(MOMENT).unwrap();
		let block = witness.read().await.unwrap();
		heard_during_stall |= block.data.iter().any(|&sample| sample != 0.0);
	}
	let _audio = audio.finish().unwrap();
	let _video = video.finish().unwrap();
	catalog.finish().unwrap();
	tokio::select! {
		biased;
		result = &mut play => result.unwrap(),
		() = async {
			// One packet per tick leaves room for all remaining blocks and pictures in
			// QUEUE even if the host has yet to schedule the writer thread.
			loop {
				clock.advance(MOMENT * 2).unwrap();
				tokio::task::yield_now().await;
			}
		} => unreachable!(),
	}

	let (pictures, manifest) = lines(&metrics);
	assert!(!pictures.is_empty(), "expected combined playback: {manifest}");
	let playback = Playback::read(&wav, format.layout, "paused-clock combined");
	assert_eq!(manifest["audio"]["frames"], playback.frames, "{manifest}");
	assert_eq!(manifest["audio"]["skips"], 0, "{manifest}");
	assert_eq!(manifest["audio"]["trimmed"], 0.0, "{manifest}");
	let blocks = trace.lock().unwrap();
	let mut next = 0;
	let mut gap = None;
	for block in blocks.iter() {
		assert_eq!(
			block.position,
			next + block.skipped,
			"inconsistent writer position: {block:?}"
		);
		if block.skipped > 0 {
			assert!(gap.is_none(), "unexpected second gap: {block:?}");
			gap = Some(next..block.position);
		}
		next = block.position + block.frames;
	}
	let gap = gap.expect("the presenter stall should exhaust the reader's 200 ms history");
	assert_eq!(next, playback.frames, "writer trace did not cover the WAV");
	assert!(
		gap.end - gap.start >= PACKETS * PACKET,
		"gap shorter than the clip: {gap:?}"
	);
	if buffered {
		assert!(!heard_during_stall, "played audio during the {STALL:?} stall");
		playback.check(PACKETS * PACKET, "paused-clock combined");
		let first = playback.first_signal.unwrap();
		assert!(
			gap.end <= LEAD_IN && LEAD_IN <= first,
			"gap {gap:?} reached the tone at {first}"
		);
	} else {
		assert!(
			heard_during_stall,
			"the mixer should have played the tone during the {STALL:?} stall"
		);
		assert!(playback.frames >= PACKETS * PACKET, "{playback:?}");
		assert_eq!(
			playback.loudest, 0,
			"expected the default schedule to lose the tone: {playback:?}"
		);
	}
}

/// A complete silent WAV must fail the same check as either CLI player.
#[test]
#[should_panic(expected = "the audio peaks at 0")]
fn silent_audio_fails_the_loudness_check() {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("silent.wav");
	let sent = 2 * u64::from(wav::SAMPLE_RATE);
	let mut writer = wav::Writer::new(File::create(&path).unwrap(), 1).unwrap();
	writer.silence(LEAD_IN + sent).unwrap();
	writer.finish().unwrap();
	Playback::read(&path, moq_audio::Layout::Mono, "silent control").check(sent, "silent control");
}
