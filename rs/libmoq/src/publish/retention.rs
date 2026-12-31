use super::*;

fn create(state: &mut State) -> Id {
	state
		.publish
		.create((moq_net::broadcast::Info::new().produce(), Default::default()))
		.unwrap()
}

fn finish(publish: &mut Publish, broadcast: Id) -> moq_net::track::Demand {
	let head = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap();
	let init = import::AudioInit::new(import::AudioFormat::Opus, head);
	let media = publish.audio(broadcast, init, None).unwrap();
	let demand = publish.media_demand(media).unwrap();
	// A 20 ms Opus packet gives the catalog a known end.
	publish
		.media_frame(media, &[8, 0, 0], moq_net::Timestamp::from_micros(0).unwrap())
		.unwrap();
	publish.media_finish(media).unwrap();
	demand
}

async fn drain(mut reader: moq_net::track::Subscriber) {
	let mut group = reader.recv_group().await.unwrap().unwrap();
	let frame = group.read_frame().await.unwrap().unwrap();
	assert!(frame.payload.ends_with(&[8, 0, 0]));
	assert!(group.read_frame().await.unwrap().is_none());
	assert!(reader.recv_group().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn eviction_releases_the_name_and_demand_but_readers_drain() {
	let mut state = State::new();
	let id = create(&mut state);
	let publish = &mut state.publish;
	let viewer = publish.producer(id).unwrap().consume();
	let mut demand = finish(publish, id);
	let name = demand.name().to_owned();
	assert!(
		publish
			.catalog_snapshot(id)
			.unwrap()
			.audio
			.renditions
			.contains_key(&name)
	);
	assert!(publish.track(id, &name, None).is_err());
	let subscribe = || viewer.track(&name).unwrap().subscribe(None);
	drain(subscribe().await.unwrap()).await;
	let reading = subscribe().await.unwrap();
	let info = reading.info().clone();
	assert!(demand.wanted());
	for _ in 0..64 {
		finish(publish, id);
	}
	assert!(
		!publish
			.catalog_snapshot(id)
			.unwrap()
			.audio
			.renditions
			.contains_key(&name)
	);
	assert!(demand.wanted_changed().await.is_err());
	drain(subscribe().await.unwrap()).await;
	drain(reading).await;
	let replay = publish.track(id, &name, Some(info)).unwrap();
	publish.track_free(replay).unwrap();
	state.publish_close(id).unwrap().run().unwrap();
}

#[tokio::test(start_paused = true)]
async fn finished_producers_are_bounded_by_catalog_history() {
	let mut state = State::new();
	let id = create(&mut state);
	let demands: Vec<_> = (0..2_000).map(|_| finish(&mut state.publish, id)).collect();
	let mut live = 0;
	for mut demand in demands {
		if demand.wanted_changed().await.is_ok() {
			live += 1;
		}
	}
	assert_eq!(live, 64);
	let children = state.publish.children(id).unwrap();
	assert!(matches!(&*children.lock(), Family::Open { open, kept } if open.is_empty() && kept.is_empty()));
	state.publish_close(id).unwrap().run().unwrap();
}

#[tokio::test(start_paused = true)]
async fn age_eviction_routes_live_joins_but_keeps_raw_tracks() {
	let mut state = State::new();
	let id = create(&mut state);
	let publish = &mut state.publish;
	let viewer = publish.producer(id).unwrap().consume();
	let raw = publish.track(id, "raw", None).unwrap();
	let mut parked = publish.track_demand(raw).unwrap();
	let group = publish
		.track_group(raw, moq_net::Timestamp::unscaled(0), b"tail")
		.unwrap();
	publish.group_finish(group).unwrap();
	publish.track_finish(raw).unwrap();
	let mut old = finish(publish, id);
	let head = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap();
	let next = publish
		.audio(id, import::AudioInit::new(import::AudioFormat::Opus, head), None)
		.unwrap();
	publish
		.media_frame(next, &[8, 0, 0], moq_net::Timestamp::from_millis(31_000).unwrap())
		.unwrap();
	publish.media_finish(next).unwrap();
	assert!(old.wanted_changed().await.is_err());
	let mut requests = publish.producer(id).unwrap().requests();
	let join = viewer.track(old.name()).unwrap().subscribe(None);
	let request = tokio::select! {
		request = requests.requested_track() => request.unwrap(),
		_ = join => panic!("the evicted producer answered a live join"),
	};
	assert_eq!(request.name(), old.name());
	let mut reader = viewer.track("raw").unwrap().subscribe(None).await.unwrap();
	let mut group = reader.recv_group().await.unwrap().unwrap();
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"tail");
	assert!(reader.recv_group().await.unwrap().is_none());
	assert!(parked.wanted_changed().await.is_ok());
	state.publish_close(id).unwrap().run().unwrap();
	assert!(parked.wanted_changed().await.is_err());
}
