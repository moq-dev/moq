//! Tracks counting whole seconds, whose timestamps reach past what a `u64` of milliseconds holds.

use super::*;

/// The last whole second a `u64` of milliseconds holds.
const LAST: u64 = u64::MAX / 1_000;

/// Publish `name` on a one-second timescale: a group every two seconds from `start`, `count` in all.
fn publish(
	broadcast: &moq_net::broadcast::Producer,
	name: &str,
	start: u64,
	count: u64,
	max_age: Option<Duration>,
) -> moq_net::track::Producer {
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::SECOND)
		.with_max_age(max_age);
	let track = broadcast.create_track(name, info).unwrap();
	for index in 0..count {
		let mut payload = bytes::BytesMut::new();
		// The container's own micros cannot reach these times; the export goes by the track's.
		hang::container::Frame {
			timestamp: moq_net::Timestamp::ZERO,
			payload: bytes::Bytes::from_static(KEYFRAME),
		}
		.encode(&mut payload)
		.unwrap();
		let timestamp = moq_net::Timestamp::from_secs(start + index * 2).unwrap();
		let group = track.append_group(Frame::new(timestamp, payload.freeze())).unwrap();
		group.finish().unwrap();
	}
	track
}

/// Export `count` groups from `start`, returning the rendition once it lists the last complete one.
async fn export(start: u64, count: u64, max_age: Option<Duration>) -> (Groups, Arc<Rendition>) {
	let test = Groups::with(&["video0"], &[]);
	let track = publish(&test.broadcast, "video0", start, count, max_age);
	let rendition = test.rendition("video0");
	kio::clock::timeout(Duration::from_secs(60), rendition.playable())
		.await
		.expect("listed");
	kio::clock::sleep(Duration::from_secs(5)).await;
	drop(track);
	(test, rendition)
}

// HLS numbers segments even when their timestamps exceed a `u64` of milliseconds.
#[tokio::test(start_paused = true)]
async fn a_timeline_past_u64_milliseconds_stays_numbered() {
	for max_age in [None, Some(Duration::from_secs(6))] {
		for start in [LAST - 5, LAST + 1, (1 << 61) - 100] {
			let (_test, rendition) = export(start, 8, max_age).await;
			let snapshot = rendition.snapshot();
			assert!(!snapshot.segments.is_empty(), "{start}");
			assert!(snapshot.segments[0].segment >= start / 2, "{start}");
		}
	}
}
