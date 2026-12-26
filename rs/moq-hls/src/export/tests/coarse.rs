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

// Milliseconds up to the last a `u64` holds are listed as they are.
#[tokio::test(start_paused = true)]
async fn the_last_whole_milliseconds_are_listed() {
	let (_test, rendition) = export(LAST - 6, 4, None).await;
	let dash = rendition.representation().unwrap().expect("an out-of-band init");
	let starts: Vec<_> = dash.segments.iter().map(|(t, _)| *t).collect();
	assert_eq!(starts[0], (LAST - 6) * 1_000);
	assert!(starts.is_sorted(), "{starts:?}");
}

// Past them the timeline would wrap to its start, so DASH leaves the rendition out while HLS,
// which names segments by number, keeps serving it.
#[tokio::test(start_paused = true)]
async fn a_timeline_past_u64_milliseconds_is_not_represented() {
	for max_age in [None, Some(Duration::from_secs(6))] {
		for start in [LAST - 5, LAST + 1, (1 << 61) - 100] {
			let (_test, rendition) = export(start, 8, max_age).await;
			assert!(!rendition.snapshot().segments.is_empty(), "{start}");
			let dash = rendition.representation().unwrap();
			assert!(dash.is_none(), "{start}: {:?}", dash.map(|dash| dash.segments));
		}
	}
}

// A rendition DASH cannot address leaves its sibling in the manifest.
#[tokio::test(start_paused = true)]
async fn a_sibling_past_u64_milliseconds_leaves_the_manifest() {
	let origin = produce_origin();
	let route = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	settle().await;
	let mut catalog = hls_catalog(&mut route.broadcast().clone());
	catalog
		.mutate(
			|catalog| {
				for name in ["video0", "video1"] {
					catalog.video.renditions.insert(name.into(), video_config());
				}
			},
			None,
		)
		.unwrap();
	let _tracks =
		[("video0", 0), ("video1", LAST - 5)].map(|(name, start)| publish(route.broadcast(), name, start, 8, None));
	let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, Config::default());
	kio::clock::sleep(Duration::from_secs(5)).await;
	// The first render starts building the inits.
	broadcaster.manifest(None).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	let coarse = broadcaster.rendition(Kind::Video, "video1").unwrap();
	assert!(!coarse.snapshot().segments.is_empty());
	let manifest = broadcaster.manifest(None).unwrap().expect("listed");
	assert!(manifest.contains("id=\"video/video0\""), "{manifest}");
	assert!(!manifest.contains("id=\"video/video1\""), "{manifest}");
}
