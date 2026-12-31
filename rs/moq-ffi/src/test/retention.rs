//! A finished media producer lives exactly as long as its catalog history entry.

use super::*;

fn audio(broadcast: &MoqBroadcastProducer, name: &str) -> Result<Arc<MoqMediaTrackProducer>, MoqError> {
	MoqMediaTrackProducer::audio(
		broadcast,
		MoqMediaTarget::Named {
			name: Some(name.into()),
		},
		audio_init(MoqAudioFormat::opus(), opus_head()),
	)
}

fn finish(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<crate::demand::MoqTrackDemand> {
	let media = audio(broadcast, name).unwrap();
	let demand = media.demand().unwrap();
	// One 20 ms Opus packet gives the catalog an exact end.
	media.write_frame(frame(us(0), &[8, 0, 0])).unwrap();
	media.finish().unwrap();
	demand
}

#[tokio::test(start_paused = true)]
async fn eviction_releases_the_name_and_demand_but_readers_drain() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let listed = || {
		broadcast
			.with_state(|state| Ok(state.catalog.snapshot().audio.renditions.contains_key("first")))
			.unwrap()
	};
	let demand = finish(&broadcast, "first");
	assert!(listed());
	assert!(matches!(audio(&broadcast, "first"), Err(MoqError::Duplicate)));
	let late = subscribe(&broadcast, "first").await;
	let reading = subscribe(&broadcast, "first").await;
	let first = late.read_frame().await.unwrap().unwrap();
	assert!(late.read_frame().await.unwrap().is_none());
	assert!(demand.wanted());
	for index in 0..64 {
		finish(&broadcast, &format!("next-{index}"));
	}
	assert!(!listed());
	assert!(matches!(demand.wanted_changed().await, Err(MoqError::Closed)));
	// A lookup by name can still drain cached groups held by an existing reader.
	let cached = subscribe(&broadcast, "first").await;
	for reader in [reading, cached] {
		assert_eq!(reader.read_frame().await.unwrap().unwrap().payload, first.payload);
		assert!(reader.read_frame().await.unwrap().is_none());
	}
	// The same identity can be replayed, with the same content and end.
	finish(&broadcast, "first");
	broadcast.close().unwrap();
}

#[tokio::test(start_paused = true)]
async fn finished_producers_are_bounded_by_catalog_history() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let demands: Vec<_> = (0..2_000).map(|index| finish(&broadcast, &index.to_string())).collect();
	let mut live = 0;
	for demand in demands {
		if demand.wanted_changed().await.is_ok() {
			live += 1;
		}
	}
	assert_eq!(live, 64);
	assert_eq!(broadcast.owner.parked(), 0);
	broadcast.close().unwrap();
}

#[tokio::test(start_paused = true)]
async fn age_eviction_routes_live_joins_but_keeps_unknown_ends() {
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let unknown = audio(&broadcast, "unknown").unwrap();
	let parked = unknown.demand().unwrap();
	unknown.finish().unwrap();
	let old = finish(&broadcast, "old");
	let next = audio(&broadcast, "next").unwrap();
	next.write_frame(frame(us(31_000_000), &[8, 0, 0])).unwrap();
	next.finish().unwrap();
	assert!(matches!(old.wanted_changed().await, Err(MoqError::Closed)));
	assert_eq!(broadcast.owner.parked(), 1);
	let requests = broadcast.requests().unwrap();
	let viewer = broadcast.consume().unwrap();
	let join = viewer.subscribe_track_ordered("old".into(), None);
	let request = tokio::select! {
		request = requests.requested_track() => request.unwrap().unwrap(),
		_ = join => panic!("the evicted producer answered a live join"),
	};
	assert_eq!(request.name().unwrap(), "old");
	assert!(
		subscribe(&broadcast, "unknown")
			.await
			.read_frame()
			.await
			.unwrap()
			.is_none()
	);
	assert!(parked.wanted_changed().await.is_ok());
	broadcast.close().unwrap();
	assert!(matches!(parked.wanted_changed().await, Err(MoqError::Closed)));
}
