use super::*;

/// A published software rung, with its catalog cursor for observing retirement.
async fn serve(
	source: moq_net::broadcast::Consumer,
) -> (
	moq_net::track::Consumer,
	moq_mux::catalog::Consumer<()>,
	tokio::task::JoinHandle<Result<(), Error>>,
) {
	let config = Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		encoder: Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		source: None,
		..Default::default()
	};
	let output = moq_net::broadcast::Info::new().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source, output, config).unwrap();
	let task = tokio::spawn(transcoder.run());
	let mut catalogs = moq_mux::catalog::Consumer::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	await_catalog(&mut catalogs, |snapshot| {
		snapshot.video.renditions.contains_key("video/120p")
	})
	.await;
	(consumer.track("video/120p").unwrap(), catalogs, task)
}

/// A newest-group fetch holds its subscription while it reads the open live group.
#[tokio::test]
async fn retirement_rides_out_an_open_live_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let group = media_group(&source._track, Open::Append, frames(0, 1));
	let (rung, mut catalogs, task) = serve(source.broadcast.consume()).await;
	let mut viewer = rung.subscribe(None).await.unwrap();
	let mut fetched = viewer.newest_group().await.unwrap().unwrap();
	assert_eq!(fetched.start, 0);

	source.resize(160, 90);
	await_catalog(&mut catalogs, |snapshot| {
		!snapshot.video.renditions.contains_key("video/120p")
	})
	.await;
	group.finish().unwrap();
	while fetched.read_frame().await.unwrap().is_some() {}
	assert_eq!(fetched.finished().await.unwrap(), 1);
	task.abort();
}

/// An idle rung stays available without holding its source open.
#[tokio::test]
async fn an_idle_rung_leaves_its_source_unused() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let source = source_catalog(320, 240);
	let demand = source._track.demand();
	let (rung, _catalogs, task) = serve(source.broadcast.consume()).await;
	assert!(!demand.wanted(), "the published ladder holds its source");
	let viewer = rung.subscribe(None).await.unwrap();
	rung::until_wanted(&demand, true).await.unwrap();
	drop(viewer);
	rung::until_wanted(&demand, false).await.unwrap();
	task.abort();
}

/// A fetch blocked on its source has yet to claim its output group. Retiring the
/// live session must leave the track writable until the fetch drains.
#[tokio::test]
async fn retirement_waits_for_an_unclaimed_fetch() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let source_fetches = source._track.requests();
	let (rung, mut catalogs, task) = serve(source.broadcast.consume()).await;
	let _viewer = rung.subscribe(None).await.unwrap();
	assert!(source._track.subscription_changed().await.unwrap().is_some());

	let fetching = rung.fetch_group(7, None);
	let request = source_fetches.requested_fill().await.unwrap().unwrap();
	assert_eq!(request.start().group, 7);
	source.resize(160, 90);
	await_catalog(&mut catalogs, |snapshot| {
		!snapshot.video.renditions.contains_key("video/120p")
	})
	.await;
	assert!(source._track.subscription_changed().await.unwrap().is_none());

	let mut group = request.accept(7, None).unwrap().expect("a fresh group");
	write_keyframe(&mut group);
	group.finish().unwrap();
	let mut fetched = fetching
		.await
		.expect("retirement ended the track before the fetch claimed its group");
	while fetched.read_frame().await.unwrap().is_some() {}
	assert!(fetched.finished().await.unwrap() > 0);
	task.abort();
}

/// A publisher may finish its media before its catalog. The live path then ends the rung
/// with the catalog still live, and a fetch it accepted beforehand still gets its group.
#[tokio::test]
async fn a_media_finish_before_the_catalog_drains_a_fetch() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let source_fetches = source._track.requests();
	let (rung, _catalogs, task) = serve(source.broadcast.consume()).await;
	let mut viewer = rung.subscribe(None).await.unwrap();
	assert!(source._track.subscription_changed().await.unwrap().is_some());

	let fetching = rung.fetch_group(7, None);
	let request = source_fetches.requested_fill().await.unwrap().unwrap();
	assert_eq!(request.start().group, 7);

	// The source's last group, live, then the media track's end, the catalog left open.
	media_group(&source._track, Open::Create(&source_fetches), frames(1, 1))
		.finish()
		.unwrap();
	drop(source._track.clone().finish().unwrap());
	let mut live = viewer.recv_group().await.unwrap().expect("the live group");
	while live.read_frame().await.unwrap().is_some() {}
	live.finished().await.unwrap();
	// Let the rung act on the media's end before the source answers the fetch.
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}

	let mut group = request.accept(7, None).unwrap().expect("a fresh group");
	write_keyframe(&mut group);
	group.finish().unwrap();
	let mut fetched = fetching
		.await
		.expect("the media's end cancelled a fetch it had accepted");
	while fetched.read_frame().await.unwrap().is_some() {}
	assert!(fetched.finished().await.unwrap() > 0);
	task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_dropped_catalog_does_not_finish_the_derivative() {
	let source = source_catalog(320, 240);
	let (_, mut catalogs, task) = serve(source.broadcast.consume()).await;
	drop(source.catalog);
	task.await.unwrap().unwrap();
	assert!(catalogs.next().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_local_close_preserves_a_queued_catalog_end() {
	let mut source = source_catalog(320, 240);
	let (_, mut catalogs, task) = serve(source.broadcast.consume()).await;
	source.catalog.modify(None).unwrap().video.flip = Some(true);
	source.catalog.finish().unwrap();
	source.broadcast.close();
	assert_eq!(catalogs.next().await.unwrap().unwrap().value.video.flip, Some(true));
	assert!(catalogs.next().await.unwrap().is_none());
	task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_retracted_route_preserves_the_in_flight_catalog_outcome() {
	for finish in [false, true] {
		let relay = moq_tokio::origin::spawn();
		let route = relay.route("live", Default::default()).unwrap();
		let mut source = source_catalog_on(route.broadcast().clone(), 320, 240);
		let front = relay.consume().request("live", None).await.unwrap();
		let (rung, mut catalogs, task) = serve(front.clone()).await;
		source.broadcast.close();
		front.closed().await;
		// Prove the existing subscription still carries data after the route is gone.
		source.catalog.modify(None).unwrap().video.flip = Some(true);
		assert_eq!(catalogs.next().await.unwrap().unwrap().value.video.flip, Some(true));
		assert!(matches!(
			rung.info().await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
		));
		if finish {
			source.catalog.finish().unwrap();
			assert!(catalogs.next().await.unwrap().is_none());
		} else {
			drop(source.catalog);
			assert!(catalogs.next().await.is_err());
		}
		task.await.unwrap().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn a_retracted_route_cannot_hold_the_derivative_open() {
	let relay = moq_tokio::origin::spawn();
	let route = relay.route("live", Default::default()).unwrap();
	let source = source_catalog_on(route.broadcast().clone(), 320, 240);
	let front = relay.consume().request("live", None).await.unwrap();
	let (_, mut catalogs, task) = serve(front.clone()).await;
	source.broadcast.close();
	front.closed().await;
	kio::clock::timeout(std::time::Duration::from_secs(5), task)
		.await
		.expect("a withdrawn route cannot hold the derivative open")
		.unwrap()
		.unwrap();
	assert!(catalogs.next().await.is_err());
	drop(source);
}
