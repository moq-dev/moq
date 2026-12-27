use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use super::*;
use crate::input::Control;

const PERIOD: Duration = Duration::from_millis(40);

#[test]
fn movement_tracks_elapsed_time_and_bounds_stalls() {
	assert_eq!(step_seconds(None, PERIOD), 0.04);
	assert_eq!(step_seconds(Some(Duration::from_millis(80)), PERIOD), 0.08);
	assert_eq!(step_seconds(Some(Duration::from_secs(10)), PERIOD), 0.25);
}

#[tokio::test(start_paused = true)]
async fn the_rate_counts_frames_per_second() {
	let start = clock::now();
	let mut rate = Rate::default();
	for frame in 0..25 {
		assert_eq!(rate.tick(start.saturating_add(PERIOD * frame)), None);
	}
	assert_eq!(rate.tick(start.saturating_add(PERIOD * 25)), Some(25.0));
	assert_eq!(rate.tick(start.saturating_add(PERIOD * 26)), None);
}

/// Whether `future` is still waiting.
fn parked(future: std::pin::Pin<&mut impl Future>) -> bool {
	matches!(future.poll(&mut Context::from_waker(Waker::noop())), Poll::Pending)
}

async fn subscribe(broadcast: &moq_net::broadcast::Producer, name: &str) -> moq_net::track::Subscriber {
	broadcast.consume().track(name).unwrap().subscribe(None).await.unwrap()
}

/// The stream sleeps until a viewer subscribes and again once it leaves, and the next viewer starts
/// from the default camera without the drags made meanwhile.
#[tokio::test(start_paused = true)]
async fn renders_only_while_watched() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let inputs = Inputs::default();
	let options = Options {
		fps: NonZeroU16::new(25).unwrap(),
		marker: true,
	};
	let mut stream = Stream::new(broadcast.clone(), inputs.clone(), options).await.unwrap();
	let name = stream.video.demand().name().to_string();

	let viewer = {
		let mut wanted = pin!(stream.wanted());
		assert!(parked(wanted.as_mut()), "rendering for nobody");
		let viewer = subscribe(&broadcast, &name).await;
		wanted.await.unwrap();
		viewer
	};

	let mut control = Control {
		sequence: 1,
		keys: ["KeyW"].into_iter().collect(),
		pointer: [0, 0],
	};
	inputs.update("alice", control);
	let still = World::default().draw(None).to_vec();
	stream.frame(Some(Duration::from_millis(12))).await.unwrap();
	assert_ne!(stream.world.draw(None), still, "the key moved nothing");
	stream.wanted().await.unwrap();
	assert_eq!(stream.recent.len(), 1);
	let timing = serde_json::to_value(&stream.recent[0][0]).unwrap();
	assert_eq!(timing["viewer"], "alice");
	assert_eq!(timing["sequence"], 1);
	assert_eq!(timing["producerRttMs"], 12.0);

	drop(viewer);
	{
		let mut wanted = pin!(stream.wanted());
		assert!(parked(wanted.as_mut()), "rendering after the viewer left");
		control.sequence = 2;
		control.keys = Default::default();
		control.pointer = [400, 0];
		inputs.update("alice", control);
		let _viewer = subscribe(&broadcast, &name).await;
		wanted.await.unwrap();
	}
	assert!(stream.recent.is_empty());
	assert_eq!(stream.previous, None);
	assert_eq!(stream.world.draw(None), still, "the camera was not reset");
	assert_eq!(inputs.take()[0].drag, [0, 0], "a drag nobody saw survived");
}

/// The snapshot spells what `demo/world/README.md` documents, omitting a round trip not measured.
#[test]
fn the_timing_snapshot_matches_its_contract() {
	let snapshot = TimingSnapshot {
		frames: vec![FrameTiming {
			viewer: "abc123".into(),
			sequence: 4,
			timestamp_us: 5,
			wait_ms: 1.0,
			scene_ms: 2.0,
			encode_ms: 3.0,
			producer_rtt_ms: None,
		}],
		video: VideoStats {
			width: 320,
			height: 180,
			target_fps: 25,
			generated_fps: None,
		},
	};
	assert_eq!(
		serde_json::to_value(snapshot).unwrap(),
		serde_json::json!({
			"frames": [{
				"viewer": "abc123", "sequence": 4, "timestampUs": 5,
				"waitMs": 1.0, "sceneMs": 2.0, "encodeMs": 3.0,
			}],
			"video": { "width": 320, "height": 180, "targetFps": 25, "generatedFps": null },
		})
	);
}
