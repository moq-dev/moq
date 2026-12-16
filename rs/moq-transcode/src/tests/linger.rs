use super::*;
use std::time::Duration;

#[tokio::test]
async fn linger_keeps_encoding_across_gaps_and_finishes_the_last_group() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let second = Duration::from_secs(1);
	let config = Config {
		linger: 2 * second,
		..Default::default()
	};
	let (source, mut ladder) = video(config).await;
	let video = &source._track;
	let demand = video.demand();
	let output = moq_net::broadcast::Info::new().produce();
	let mut requests = output.requests();
	let mut edge = output.consume().track("video/120p").unwrap();
	let subscribing = edge.subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let rung = ladder.rung(request.name()).unwrap();
	let mut active = rung.media.active.consume();
	let rendition = rung.media.rendition.clone();
	// Poll the handler through each change before moving time. The passive
	// largest cursor observes the result without adding demand.
	let mut running = std::pin::pin!(rung::serve(rung, request));
	let viewer = subscribing.await.unwrap();

	let first = media_group(video, Open::Append, frames(0, 1));
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		position = edge.largest() => assert_eq!(position.unwrap().group, 0),
	}
	assert!(active.try_next().unwrap().encoding);
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	clock.advance(second).unwrap();
	first.finish().unwrap();
	let second_group = media_group(video, Open::Append, frames(1, 1));
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = rung::until_wanted(&demand, false) => panic!("dropped the shared decode during linger"),
		position = edge.largest() => assert_eq!(position.unwrap().group, FRAME),
	}
	assert_eq!(rendition.frames(), 2);

	// Return before expiry, then leave again. The original deadline must
	// neither stop this session nor shorten the new idle interval.
	let viewer = edge.subscribe(None).await.unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	clock.advance(second).unwrap();
	second_group.finish().unwrap();
	let mut pictures = frames(2, 2);
	let tail = pictures.pop().unwrap();
	let mut last = media_group(video, Open::Append, pictures);
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = rung::until_wanted(&demand, false) => panic!("the old deadline survived resubscription"),
		position = edge.largest() => assert_eq!(position.unwrap().group, 2 * FRAME),
	}
	assert!(active.try_next().is_none(), "encoder stopped during the gap");

	clock.advance(second).unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	assert!(demand.wanted());
	extend(&mut last, [tail]);
	last.finish().unwrap();
	let _next = media_group(video, Open::Append, frames(4, 1));
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = rung::until_wanted(&demand, false) => {}
		_ = async {
			while edge.largest().await.unwrap().group == 2 * FRAME {}
		} => panic!("opened a new group after expiry"),
	}
	assert!(!active.try_next().unwrap().encoding);
	assert_eq!(rendition.frames(), 4);
	let mut cached = edge.fetch_group(2 * FRAME, None).await.unwrap();
	while cached.read_frame().await.unwrap().is_some() {}
	assert_eq!(cached.finished().await.unwrap(), 2);
}

/// With zero linger or a session budget, the first gap can still be
/// cancelled mid-group. The next gap ends the session at the boundary.
#[tokio::test]
async fn default_and_budgeted_rungs_stop_at_the_open_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let budgeted = Config {
		linger: Duration::from_secs(10),
		sessions: Sessions::new(std::num::NonZeroUsize::MIN),
		..Default::default()
	};
	for config in [Config::default(), budgeted] {
		let (source, mut ladder) = video(config).await;
		let output = moq_net::broadcast::Info::new().produce();
		let mut requests = output.requests();
		let mut edge = output.consume().track("video/120p").unwrap();
		let subscribing = edge.subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let rung = ladder.rung(request.name()).unwrap();
		let mut active = rung.media.active.consume();
		let mut running = std::pin::pin!(rung::serve(rung, request));
		let viewer = subscribing.await.unwrap();
		let first = media_group(&source._track, Open::Append, frames(0, 1));
		tokio::select! {
			_ = &mut running => panic!("live path stopped"),
			position = edge.largest() => assert_eq!(position.unwrap().group, 0),
		}
		assert!(active.try_next().unwrap().encoding);
		drop(viewer);
		assert!(futures::poll!(&mut running).is_pending());
		let viewer = edge.subscribe(None).await.unwrap();
		assert!(futures::poll!(&mut running).is_pending());
		first.finish().unwrap();
		let last = media_group(&source._track, Open::Append, frames(1, 1));
		tokio::select! {
			_ = &mut running => panic!("live path stopped"),
			position = edge.largest() => assert_eq!(position.unwrap().group, FRAME),
		}
		drop(viewer);
		assert!(futures::poll!(&mut running).is_pending());
		assert!(active.try_next().is_none());
		last.finish().unwrap();
		tokio::select! {
			_ = &mut running => panic!("live path stopped"),
			update = active.next() => assert!(!update.unwrap().encoding),
		}
	}
}

async fn video(mut config: Config) -> (Source, pipeline::Pipeline) {
	config.ladder = Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap();
	config.encoder.backend = moq_video::encode::Backend::Software;
	config.decoder.backend = moq_video::decode::Backend::Software;
	live_ladder(config).await
}
