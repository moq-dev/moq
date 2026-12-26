use std::time::Duration;

use hang::catalog::VideoCodec;
use moq_mux::catalog::hang::Wire;
use moq_net::bandwidth::{Rate, Viewers};

use super::*;

/// Each line is tagged by its kind, and the manifest leaves out what it doesn't know.
#[test]
fn records_are_tagged() {
	let frame = serde_json::to_value(Record::Frame {
		index: 2,
		pts: 66_666,
		wall: 1,
		at: 5,
		width: 320,
		height: 180,
	})
	.unwrap();
	assert_eq!(
		frame,
		serde_json::json!({"type": "frame", "index": 2, "pts": 66_666, "wall": 1, "at": 5, "width": 320, "height": 180})
	);

	let mut video = VideoManifest {
		frames: 3,
		..Default::default()
	};
	for name in ["video/sd", "video/hd", "video/sd"] {
		video.playing(rendition(name, Some("vp8")));
	}
	let manifest = Manifest {
		moq: "1.0.0",
		implementation: "moq-rs",
		start: 7,
		peer_implementation: Some("relay/2".into()),
		video: Some(video),
		..Default::default()
	};
	let manifest = serde_json::to_value(Record::Manifest(Box::new(manifest))).unwrap();
	assert_eq!(
		manifest,
		serde_json::json!({
			"type": "manifest",
			"moq": "1.0.0",
			"implementation": "moq-rs",
			"start": 7,
			"peer_implementation": "relay/2",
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
#[test]
fn pictures_are_scaled_to_the_file() {
	let directory = tempfile::tempdir().unwrap();
	let (video, metrics) = (directory.path().join("out.y4m"), directory.path().join("out.ndjson"));
	let mut writers = Writers {
		video: Some(Video::Pending(video.clone())),
		audio: None,
		metrics: Some(create(&metrics).unwrap()),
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
				Stamp { wall: 0, at: 0 },
				header,
			)
			.unwrap();
	}
	writers.finish(Manifest::default()).unwrap();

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
	/// Publish at `room` on `origin`, and send every picture in real time.
	async fn send(origin: moq_net::origin::Producer) -> Self {
		let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let track = route
			.broadcast()
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let config = VideoConfig::new(VideoCodec::VP8);
		let mut video = catalog
			.video(track, Wire::legacy(moq_mux::container::Kind::Video), config)
			.unwrap();
		for index in 0..PICTURES {
			let timestamp = moq_net::Timestamp::from_micros(index * FRAME_DURATION.as_micros() as u64).unwrap();
			let picture = moq_mux::container::Frame::new(timestamp, bytes::Bytes::from_static(b"picture"));
			video.write(picture.with_keyframe(index == 0)).unwrap();
			kio::clock::sleep(FRAME_DURATION).await;
		}
		Self {
			origin,
			route,
			catalog,
			video,
		}
	}
}

/// The `--metrics` lines at `path`: each picture's, and the manifest.
fn lines(path: &Path) -> (Vec<serde_json::Value>, serde_json::Value) {
	let mut lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
		.unwrap()
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let manifest = lines.pop().expect("no metrics");
	assert_eq!(manifest["type"], "manifest", "{manifest}");
	(lines, manifest)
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
}

/// Record what `publish` sends to files in virtual time, checking that every picture and the
/// manifest reach the disk however playback ends.
async fn recorded(publish: impl AsyncFnOnce(moq_net::origin::Producer)) -> anyhow::Result<()> {
	record_within(None, publish).await.0
}

/// [`recorded`], within `viewers`' slice of a receive estimate, returning what was written too.
async fn record_within(
	viewers: Option<Viewers>,
	publish: impl AsyncFnOnce(moq_net::origin::Producer),
) -> (anyhow::Result<()>, Recorded) {
	let directory = tempfile::tempdir().unwrap();
	let outputs = Outputs {
		video: Some(directory.path().join("out.y4m")),
		audio: None,
		metrics: Some(directory.path().join("out.ndjson")),
		format: Default::default(),
		start: kio::clock::Instant::now(),
		audio_trace: None,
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
	let play = async {
		let play = record(
			player,
			select,
			outputs,
			None,
			&mut feedback,
			tokio::task::JoinSet::new(),
		);
		tokio::join!(play, publish(origin)).0
	};
	let result = tokio::select! {
		biased;
		result = play => result,
		// The file writer's thread holds the paused clock still, so it is advanced by hand.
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
	let start = manifest["start"].as_u64().unwrap();
	for frame in &frames {
		let (wall, at) = (frame["wall"].as_u64().unwrap(), frame["at"].as_u64().unwrap());
		assert!(wall.abs_diff(start + at) <= 1, "{frame} on a playback from {start}");
	}
	let last = (PICTURES - 1) * FRAME_DURATION.as_micros() as u64;
	assert_eq!(
		frames.last().expect("no pictures")["pts"],
		last,
		"the tail was cut: {frames:?}"
	);
	let mut reader = y4m::Reader::new(std::io::BufReader::new(File::open(video).unwrap())).unwrap();
	let mut pictures = 0;
	while reader.next().unwrap().is_some() {
		pictures += 1;
	}
	assert_eq!(pictures, frames.len());
	let size = reader.header().size;
	(result, Recorded { size, frames, manifest })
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
	climb(Held::Viewer).await;
}

/// A rendition disabled when the file starts still sizes it, as it plays once enabled again,
/// and not before.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_sizes_the_file() {
	climb(Held::Publisher).await;
}

/// Record a ladder that plays low, then high, then low again, `held` low at first.
async fn climb(held: Held) {
	const SCARCE: Rate = Rate::from_bps(300_000);
	const PLENTY: Rate = Rate::from_bps(10_000_000);
	const LOW: (u32, u32) = (320, 180);
	const HIGH: (u32, u32) = (1280, 720);
	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(if held == Held::Viewer { SCARCE } else { PLENTY }))
		.unwrap();
	let viewers = Viewers::new(estimate.weak());

	let (result, recorded) = record_within(Some(viewers), async |origin| {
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
	let pts: Vec<_> = recorded
		.frames
		.iter()
		.map(|frame| frame["pts"].as_u64().unwrap())
		.collect();
	let sent: Vec<_> = (0..PICTURES)
		.map(|index| index * FRAME_DURATION.as_micros() as u64)
		.collect();
	assert_eq!(pts, sent, "a switch lost or repeated a picture");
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
	assert_eq!(audio["at"], MOMENT.as_micros() as u64, "{manifest}");
	let start = manifest["start"].as_u64().unwrap() + MOMENT.as_micros() as u64;
	assert!(
		audio["start"].as_u64().unwrap().abs_diff(start) <= 1,
		"both clocks agree: {manifest}"
	);
	assert_eq!(audio["underruns"], 1, "{manifest}");
	assert!(audio["accelerated"].as_u64().unwrap() > 0, "{manifest}");
	assert_eq!(audio["skips"], 0, "{manifest}");
	assert_eq!(audio["trimmed"], 0, "{manifest}");
}

/// A deterministic post-start stall stays inside the file player's delay and stretch margins.
/// The writer sees contiguous block positions, so any silence in the WAV is an actual audio
/// failure rather than a late-media gap padded by the file writer.
#[tokio::test(start_paused = true)]
async fn a_post_start_stall_keeps_audio_in_the_wav() {
	const PACKET: u64 = 960;
	const PACKET_DURATION: Duration = Duration::from_millis(20);
	const DELAY: Duration = Duration::from_millis(500);
	const STRETCH: Duration = Duration::from_millis(500);
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let directory = tempfile::tempdir().unwrap();
	let (audio, metrics) = (directory.path().join("out.wav"), directory.path().join("out.ndjson"));
	let trace = Arc::new(std::sync::Mutex::new(Vec::new()));
	let mut format = moq_watch::audio::Format::default();
	format.layout = moq_audio::Layout::Mono;
	let outputs = Outputs {
		video: None,
		audio: Some(audio.clone()),
		metrics: Some(metrics.clone()),
		format,
		start: kio::clock::Instant::now(),
		audio_trace: Some(trace.clone()),
	};

	let origin = moq_tokio::origin::spawn();
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(format));
	config.delay = moq_watch::Delay::Fixed(DELAY);
	config.stretch = STRETCH;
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
		let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, wav::SAMPLE_RATE, 1);
		let mut audio = catalog
			.audio(track, Wire::legacy(moq_mux::container::Kind::Audio), config)
			.unwrap();
		let start = kio::clock::Instant::now();
		for index in 0..75 {
			// Hold ten packets for 200ms after startup, then deliver them in one burst.
			let due = if (25..35).contains(&index) { 35 } else { index };
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * due as u32)).await;
			let timestamp = moq_net::Timestamp::from_scale(index * PACKET, u64::from(wav::SAMPLE_RATE)).unwrap();
			let payload = 0.25f32.to_le_bytes().repeat(PACKET as usize);
			audio
				.write(moq_mux::container::Frame::new(timestamp, bytes::Bytes::from(payload)).with_keyframe(true))
				.unwrap();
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
	);
	tokio::select! {
		biased;
		(result, ()) = async { tokio::join!(play, publish) } => result.unwrap(),
		() = async {
			loop {
				clock.advance(Duration::from_millis(1));
				tokio::time::advance(Duration::from_millis(1)).await;
				tokio::task::yield_now().await;
			}
		} => unreachable!("it advances until the player exits"),
	}

	let mut reader = wav::Reader::new(File::open(audio).unwrap()).unwrap();
	let mut frames = 0u64;
	let mut loudest = 0i16;
	while let Some(block) = reader.next(4800).unwrap() {
		frames += (block.len() / reader.header().frame_len()) as u64;
		for sample in block.as_chunks::<2>().0 {
			loudest = loudest.max(i16::from_le_bytes(*sample).saturating_abs());
		}
	}
	assert!(frames >= 75 * PACKET, "{frames} frames, short of the published tone");
	assert_loud(loudest);
	let blocks = trace.lock().unwrap();
	assert!(!blocks.is_empty(), "the WAV writer received no audio blocks");
	for pair in blocks.windows(2) {
		assert_eq!(
			pair[1].position,
			pair[0].position + pair[0].frames,
			"the stall introduced a dropped-media gap: {blocks:?}"
		);
		assert_eq!(pair[1].skipped, 0, "the writer padded an unexpected gap: {blocks:?}");
	}
}

fn assert_loud(loudest: i16) {
	assert!(loudest > i16::MAX / 8, "the audio peaks at {loudest}");
}

/// The negative control keeps the loudness invariant meaningful if the output is muted.
#[test]
fn silent_audio_fails_the_loudness_check() {
	assert!(std::panic::catch_unwind(|| assert_loud(0)).is_err());
}
