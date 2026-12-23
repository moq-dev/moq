//! The warnings for rungs a frame rate cap withholds.

use std::time::Duration;

use super::*;
use crate::{Ladder, Rung};

const UNKNOWN_RATE: &str = "the source declares no frame rate";
const SHORT_GROUPS: &str = "the source's groups are too short";

/// A 360p H.264 source declaring `fps`.
fn video(fps: Option<f64>) -> VideoConfig {
	let mut video = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	video.coded_width = Some(640);
	video.coded_height = Some(360);
	video.bitrate = Some(1_000_000);
	video.framerate = fps;
	video
}

fn interval(millis: u64) -> catalog::Context {
	catalog::Context {
		interval: Some(Duration::from_millis(millis)),
		..Default::default()
	}
}

/// A ladder over `video(fps)`: 120p and 720p rungs capped at 30 fps, the taller one larger than
/// the source, beside an uncapped 180p rung.
async fn pipeline(fps: Option<f64>, context: catalog::Context) -> Pipeline {
	let source = moq_net::broadcast::Info::default().produce();
	let rung = |side, bps, cap: Option<u32>| {
		let mut rung = Rung::new(side, moq_net::bandwidth::Rate::from_bps(bps));
		rung.max_framerate = cap.map(|fps| moq_video::FrameRate::new(fps, 1).unwrap());
		rung
	};
	let config = Config {
		ladder: Ladder::new([
			rung(120, 100_000, Some(30)),
			rung(180, 200_000, None),
			rung(720, 900_000, Some(30)),
		])
		.unwrap(),
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		source: None,
		..Default::default()
	};
	let decoders = catalog::Decoders::new(config.decoder());
	Pipeline::new(
		source.consume(),
		config,
		Outputs::default(),
		decoders,
		"video".into(),
		video(fps),
		hang::container::TIMESCALE,
		context,
	)
	.await
	.unwrap()
}

/// Follow a snapshot of the same stream declaring `fps`.
async fn follow(pipeline: &mut Pipeline, fps: Option<f64>) {
	let mut snapshot = Video::default();
	snapshot.insert("video", video(fps)).unwrap();
	assert!(pipeline.follow(&snapshot).await.is_none(), "the stream is the same");
}

fn sides(pipeline: &Pipeline) -> Vec<u32> {
	pipeline
		.rungs()
		.iter()
		.map(|published| published.rung.short_side)
		.collect()
}

/// Check that the withheld warnings so far are exactly `expected`, in order, each for the 120p
/// rung: never the uncapped rung, nor the capped one the source is too small for.
fn check(lines: &[&str], expected: &[&str]) -> Result<(), String> {
	let warnings: Vec<_> = lines
		.iter()
		.filter(|line| line.contains("withholding a rung"))
		.collect();
	let matches = warnings.len() == expected.len()
		&& warnings
			.iter()
			.zip(expected)
			.all(|(line, reason)| line.contains("WARN") && line.contains("rung=video/120p ") && line.contains(reason));
	matches
		.then_some(())
		.ok_or_else(|| format!("expected {expected:?}, got {warnings:#?}"))
}

/// A capped rung waiting on the source's frame rate is warned about once, and again only after
/// the rate came and went.
#[tracing_test::traced_test]
#[tokio::test]
async fn an_unknown_rate_warns_once_until_it_is_declared() {
	let mut pipeline = pipeline(None, Default::default()).await;
	assert_eq!(sides(&pipeline), [180]);
	logs_assert(|lines| check(lines, &[UNKNOWN_RATE]));

	// Zero is hang's unknown rate too, so neither snapshot changes anything.
	follow(&mut pipeline, None).await;
	follow(&mut pipeline, Some(0.0)).await;
	logs_assert(|lines| check(lines, &[UNKNOWN_RATE]));

	follow(&mut pipeline, Some(60.0)).await;
	assert_eq!(sides(&pipeline), [120, 180]);
	logs_assert(|lines| check(lines, &[UNKNOWN_RATE]));

	follow(&mut pipeline, None).await;
	assert_eq!(sides(&pipeline), [180]);
	logs_assert(|lines| check(lines, &[UNKNOWN_RATE, UNKNOWN_RATE]));
}

/// A source that declares its rate and groups long enough to divide withholds nothing.
#[tracing_test::traced_test]
#[tokio::test]
async fn an_offered_rung_never_warns() {
	let pipeline = pipeline(Some(60.0), interval(2_000)).await;
	assert_eq!(sides(&pipeline), [120, 180]);
	logs_assert(|lines| check(lines, &[]));
}

/// Groups too short to divide have a warning of their own, once, and a rung withheld for one
/// reason is warned about again when it is withheld for the other.
#[tracing_test::traced_test]
#[tokio::test]
async fn short_groups_warn_apart_from_an_unknown_rate() {
	let mut pipeline = pipeline(Some(60.0), interval(17)).await;
	assert_eq!(sides(&pipeline), [180]);
	logs_assert(|lines| check(lines, &[SHORT_GROUPS]));

	follow(&mut pipeline, Some(60.0)).await;
	logs_assert(|lines| check(lines, &[SHORT_GROUPS]));

	follow(&mut pipeline, None).await;
	logs_assert(|lines| check(lines, &[SHORT_GROUPS, UNKNOWN_RATE]));

	follow(&mut pipeline, Some(60.0)).await;
	logs_assert(|lines| check(lines, &[SHORT_GROUPS, UNKNOWN_RATE, SHORT_GROUPS]));
}
