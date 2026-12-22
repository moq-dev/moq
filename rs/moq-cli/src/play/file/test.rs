use super::*;

/// Each line is tagged by its kind, and the manifest leaves out what it doesn't know.
#[test]
fn records_are_tagged() {
	let frame = serde_json::to_value(Record::Frame {
		index: 2,
		pts: 66_666,
		wall: 1,
	})
	.unwrap();
	assert_eq!(
		frame,
		serde_json::json!({"type": "frame", "index": 2, "pts": 66_666, "wall": 1})
	);

	let manifest = Manifest {
		moq: "1.0.0",
		implementation: "moq-rs",
		video: Some(VideoManifest {
			rendition: Some("video/hd".into()),
			frames: 3,
			..Default::default()
		}),
		..Default::default()
	};
	let manifest = serde_json::to_value(Record::Manifest(Box::new(manifest))).unwrap();
	assert_eq!(
		manifest,
		serde_json::json!({
			"type": "manifest",
			"moq": "1.0.0",
			"implementation": "moq-rs",
			"video": {"rendition": "video/hd", "frames": 3},
		})
	);
}

use std::time::Duration;

use hang::catalog::{VideoCodec, VideoConfig};
use moq_mux::catalog::hang::Wire;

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

/// Record what `publish` sends to files in virtual time, checking that every picture and the
/// manifest reach the disk however playback ends.
async fn recorded(publish: impl AsyncFnOnce(moq_net::origin::Producer)) -> anyhow::Result<()> {
	let directory = tempfile::tempdir().unwrap();
	let outputs = Outputs {
		video: Some(directory.path().join("out.y4m")),
		audio: None,
		metrics: Some(directory.path().join("out.ndjson")),
	};
	let (video, metrics) = (outputs.video.clone().unwrap(), outputs.metrics.clone().unwrap());

	let origin = moq_tokio::origin::spawn();
	let mut config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(Default::default()));
	config.delay = moq_watch::Delay::Fixed(DELAY);
	let path = moq_net::Path::new("room").unwrap();
	let (player, driver) = moq_watch::Player::test(origin.consume(), path, config).unwrap();
	tokio::spawn(driver.run());

	let mut feedback = Feedback::new(None, Default::default());
	let play = async {
		let play = record(player, outputs, None, &mut feedback, tokio::task::JoinSet::new());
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

	let metrics = std::fs::read_to_string(metrics).unwrap();
	let lines: Vec<serde_json::Value> = metrics
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let (manifest, frames) = lines.split_last().expect("no metrics");
	assert_eq!(manifest["type"], "manifest", "{manifest}");
	assert_eq!(manifest["video"]["frames"], frames.len() as u64, "{manifest}");
	let last = (PICTURES - 1) * FRAME_DURATION.as_micros() as u64;
	assert_eq!(
		frames.last().expect("no pictures")["pts"],
		last,
		"the tail was cut: {metrics}"
	);
	let mut reader = y4m::Reader::new(std::io::BufReader::new(File::open(video).unwrap())).unwrap();
	let mut pictures = 0;
	while reader.next().unwrap().is_some() {
		pictures += 1;
	}
	assert_eq!(pictures, frames.len());
	result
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
