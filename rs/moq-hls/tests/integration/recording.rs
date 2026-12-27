//! Playlists over an archive replayed across a session.

use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use futures_util::TryStreamExt;
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory};

use crate::support::*;

/// Every render of a finished recording lists the same playlist, whatever the caches hold by then:
/// gaps where an unreadable object lost groups, and every segment around them that has any.
#[tokio::test(start_paused = true)]
async fn an_unreadable_object_lists_alike_every_time() {
	let memory = Arc::new(InMemory::new());
	let store = moq_archive::Store::new(memory.clone(), "rec");
	let source = Pair::connect().await;
	let mut publisher = Publisher::new(&source.publisher, "live", Default::default());
	let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(4));
	let recorder = moq_archive::Producer::new(store.clone(), publisher.route.broadcast().consume(), config);
	let recorder = tokio::spawn(recorder.run());
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Groups of 6 s on the 4 s grid. The first is an object alone, then each object holds two.
	for second in 1..43 {
		let mut frame = frame(0, 1).with_keyframe(second % 6 == 1);
		frame.timestamp = moq_net::Timestamp::from_secs(second).unwrap();
		// Enough payload that the next group starts a new object.
		if second % 12 == 6 {
			let mut payload = frame.payload.to_vec();
			payload.resize(128 * 1024, 1);
			frame.payload = payload.into();
		}
		publisher.media.as_mut().unwrap().write(frame).unwrap();
	}
	kio::clock::sleep(Duration::from_secs(1)).await;
	publisher.finish();
	kio::clock::sleep(Duration::from_secs(5)).await;
	drop(publisher);
	kio::clock::timeout(TIMEOUT, recorder).await.unwrap().unwrap().unwrap();

	let objects: Vec<_> = memory.list(None).try_collect().await.unwrap();
	let mut objects: Vec<_> = objects.into_iter().map(|object| object.location.to_string()).collect();
	objects.sort();
	// It holds the groups at 19 s and 25 s.
	let lost = objects
		.iter()
		.find(|path| path.contains("/0000000000000019000"))
		.unwrap();
	memory.put(&lost.as_str().into(), "damaged".into()).await.unwrap();

	let pair = Pair::connect().await;
	let replay = pair.publisher.route("live", Default::default()).unwrap();
	let consumer = moq_archive::Consumer::open(store, replay.broadcast().clone(), Default::default());
	let consumer = tokio::spawn(consumer.await.unwrap().run());
	replay.announce().unwrap();

	let app = pair.server().router();
	let media = media_uri(&app, "live").await;
	let list = async |query: &str| {
		let response = get(&app, &format!("{media}?{query}")).await;
		assert_eq!(response.status(), StatusCode::OK);
		String::from_utf8(response.body().to_vec()).unwrap()
	};
	// At once, so each finds the caches as another leaves them.
	let (whole, range, again) = tokio::join!(list("start=0"), list("start=14&end=30"), list("start=0"));
	assert_eq!(whole, again);
	assert_eq!(whole, list("start=0").await);
	assert_eq!(range, list("start=14&end=30").await);

	assert!(whole.ends_with("#EXT-X-ENDLIST\n"), "{whole}");
	assert_eq!(numbers(&whole), (1..=10).collect::<Vec<_>>());
	assert_eq!(numbers(&range), (4..=7).collect::<Vec<_>>());
	// The groups at 1, 7, 13, 31 and 37 s start segments 1, 2, 4, 8 and 10.
	let playable = |body: &str| {
		let lines: Vec<_> = body.lines().collect();
		let gap = |at: usize| lines[..at].iter().rev().take(2).any(|line| *line == "#EXT-X-GAP");
		let media = (0..lines.len()).filter(|at| lines[*at].starts_with("seg/") && !gap(*at));
		media.map(|at| lines[at].to_string()).collect::<Vec<_>>()
	};
	let durations = |body: &str| {
		let durations = body
			.lines()
			.filter_map(|line| line.strip_prefix("#EXTINF:")?.strip_suffix(','));
		durations
			.map(|duration| duration.parse().unwrap())
			.collect::<Vec<f64>>()
	};
	// The loss runs from 19 s, where the last group before it ends, to 31 s.
	assert_eq!(durations(&whole), [6.0, 6.0, 0.0, 6.0, 5.0, 4.0, 3.0, 6.0, 0.0, 6.0]);
	let found = playable(&whole);
	assert_eq!(numbers(&found.join("\n")), [1, 2, 4, 8, 10], "{whole}");
	assert_eq!(playable(&range), found[2..3], "{range}");
	for uri in found {
		let served = get(&app, &media.replace("media.m3u8", &uri)).await;
		assert_eq!(served.status(), StatusCode::OK, "{uri}");
	}
	consumer.abort();
}
