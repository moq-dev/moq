use super::*;

async fn serve(source: moq_net::broadcast::Consumer) -> (moq_net::track::Consumer, Running) {
	let (mut run, ()) = Running::start_with(source, software(&[120]), |_| ());
	run.until(|catalog| !catalog.video.renditions.is_empty()).await;
	(run.rung("video/120p"), run)
}

/// A newest-group fetch holds its subscription while it reads the open live group.
#[tokio::test]
async fn retirement_rides_out_an_open_live_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let group = media_group(&source._track, Open::Append, frames(0, 1));
	let (rung, mut run) = serve(source.broadcast.consume()).await;
	let mut viewer = rung.subscribe(None).await.unwrap();
	let mut fetched = viewer.newest_group().await.unwrap().unwrap();
	assert_eq!(fetched.start, 0);

	source.resize(160, 90);
	run.until(|catalog| catalog.video.renditions.is_empty()).await;
	group.finish().unwrap();
	while fetched.read_frame().await.unwrap().is_some() {}
	assert_eq!(fetched.finished().await.unwrap(), 1);
}

/// An idle rung stays available without holding its source open.
#[tokio::test]
async fn an_idle_rung_leaves_its_source_unused() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let source = source_catalog(320, 240);
	let demand = source._track.demand();
	let (rung, _run) = serve(source.broadcast.consume()).await;
	assert!(!demand.wanted(), "the published ladder holds its source");
	let viewer = rung.subscribe(None).await.unwrap();
	rung::until_wanted(&demand, true).await.unwrap();
	drop(viewer);
	rung::until_wanted(&demand, false).await.unwrap();
}

/// A fetch blocked on its source has yet to claim its output group. Retiring the
/// live session must leave the track writable until the fetch drains.
#[tokio::test]
async fn retirement_waits_for_an_unclaimed_fetch() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let source_fetches = source._track.requests();
	let (rung, mut run) = serve(source.broadcast.consume()).await;
	let _viewer = rung.subscribe(None).await.unwrap();
	assert!(source._track.subscription_changed().await.unwrap().is_some());

	let fetching = rung.fetch_group(7, None);
	let request = source_fetches.requested_fill().await.unwrap().unwrap();
	assert_eq!(request.start().group, 7);
	source.resize(160, 90);
	run.until(|catalog| catalog.video.renditions.is_empty()).await;
	assert!(source._track.subscription_changed().await.unwrap().is_none());

	let mut group = request.accept(7, None).unwrap().expect("a fresh group");
	write_keyframe(&mut group);
	group.finish().unwrap();
	let mut fetched = fetching
		.await
		.expect("retirement ended the track before the fetch claimed its group");
	while fetched.read_frame().await.unwrap().is_some() {}
	assert!(fetched.finished().await.unwrap() > 0);
}

/// A publisher may finish its media before its catalog. The live path then ends the rung
/// with the catalog still live, and a fetch it accepted beforehand still gets its group.
#[tokio::test]
async fn a_media_finish_before_the_catalog_drains_a_fetch() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut source = source_catalog(320, 240);
	let source_fetches = source._track.requests();
	let (rung, _run) = serve(source.broadcast.consume()).await;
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
}

#[tokio::test(start_paused = true)]
async fn a_local_close_preserves_a_queued_catalog_end() {
	let mut source = source_catalog(320, 240);
	let (_, mut run) = serve(source.broadcast.consume()).await;
	source.catalog.modify(None).unwrap().video.flip = Some(true);
	source.catalog.finish().unwrap();
	source.broadcast.close();
	assert_eq!(run.catalogs.next().await.unwrap().unwrap().value.video.flip, Some(true));
	assert!(run.catalogs.next().await.unwrap().is_none());
	run.ended().await.unwrap();
}

/// A route retracted under the transcoder leaves the catalog it already reads to carry its data and
/// outcome through: a FIN finishes the derivative, and an abort does not. A catalog that says nothing
/// more cannot hold the derivative open.
#[tokio::test(start_paused = true)]
async fn a_retracted_route_preserves_the_in_flight_catalog_outcome() {
	enum Outcome {
		Fin,
		Abort,
		Silent,
	}
	for outcome in [Outcome::Fin, Outcome::Abort, Outcome::Silent] {
		let relay = moq_tokio::origin::spawn();
		let route = relay.route("live", Default::default()).unwrap();
		let mut source = source_catalog_on(route.broadcast().clone(), 320, 240);
		let front = relay.consume().request("live", None).await.unwrap();
		let (rung, mut run) = serve(front.clone()).await;
		source.broadcast.close();
		front.closed().await;
		if let Outcome::Silent = outcome {
			run.ended().await.unwrap();
			assert!(run.catalogs.next().await.is_err());
			continue;
		}
		// Prove the existing subscription still carries data after the route is gone.
		source.catalog.modify(None).unwrap().video.flip = Some(true);
		assert_eq!(run.catalogs.next().await.unwrap().unwrap().value.video.flip, Some(true));
		assert!(matches!(
			rung.info().await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
		));
		if let Outcome::Fin = outcome {
			source.catalog.finish().unwrap();
			assert!(run.catalogs.next().await.unwrap().is_none());
		} else {
			drop(source.catalog);
			assert!(run.catalogs.next().await.is_err());
		}
		run.ended().await.unwrap();
	}
}
