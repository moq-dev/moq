use super::*;
use std::time::Duration;

#[tokio::test]
async fn stalled_open_group_releases_the_unwatched_encoder_and_decode() {
	use moq_net::track::{Range, Start, Subscription};

	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	for linger in [Duration::from_secs(2), Duration::ZERO] {
		let (source, mut ladder) = video(Config {
			linger,
			..Default::default()
		})
		.await;
		let demand = source._track.demand();
		let output = moq_net::broadcast::Info::new().produce();
		let mut requests = output.requests();
		let mut edge = output.consume().track("video/120p").unwrap();
		let subscribing = edge.subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let rung = ladder.rung(request.name()).unwrap();
		let mut active = rung.media.active.consume();
		let mut running = std::pin::pin!(rung::serve(rung, request));
		let viewer = subscribing.await.unwrap();
		let _open = media_group(&source._track, Open::Append, frames(1, 1));
		tokio::select! {
			_ = &mut running => panic!("live path stopped"),
			position = edge.largest() => assert_eq!(position.unwrap().group, FRAME),
		}
		let update = active.try_next().unwrap();
		assert!(update.encoding);
		assert_eq!(update.rendition.frames(), 1);

		// A subscription below the live edge must not keep a stalled encoder alive.
		let _past = edge
			.subscribe(Subscription::default().with_ranges([Range::from(Start::Time(0)).with_end(1)]))
			.await
			.unwrap();
		drop(viewer);
		assert!(futures::poll!(&mut running).is_pending());
		clock.advance(linger).unwrap();
		assert!(futures::poll!(&mut running).is_pending());
		assert!(demand.wanted());
		assert!(active.try_next().is_none());
		clock.advance(Duration::from_secs(8)).unwrap();
		assert!(futures::poll!(&mut running).is_pending());
		assert!(!active.try_next().expect("stalled encoder still active").encoding);
		rung::until_wanted(&demand, false).await.unwrap();
	}
}

#[tokio::test]
async fn a_budgeted_group_reader_can_finish_after_retirement() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (source, mut ladder) = video(Config {
		sessions: Sessions::new(std::num::NonZeroUsize::MIN),
		..Default::default()
	})
	.await;
	let output = moq_net::broadcast::Info::new().produce();
	let mut requests = output.requests();
	let edge = output.consume().track("video/120p").unwrap();
	let subscribing = edge.subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let mut rung = ladder.rung(request.name()).unwrap();
	let (retire, signal) = rung::Retire::channel();
	rung.retire = signal;
	let mut running = std::pin::pin!(rung::serve(rung, request));
	let mut viewer = subscribing.await.unwrap();
	let mut pictures = frames(0, 2);
	let tail = pictures.pop().unwrap();
	let mut open = media_group(&source._track, Open::Append, pictures);
	let mut group = tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		group = viewer.recv_group() => group.unwrap().unwrap(),
	};
	retire.send(true).unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	clock.advance(Duration::from_secs(10)).unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	extend(&mut open, [tail]);
	open.finish().unwrap();
	running.await.unwrap();
	while group.read_frame().await.unwrap().is_some() {}
	assert_eq!(group.finished().await.unwrap(), 2);
}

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
	// The group can outlast the stall interval as long as frames keep arriving.
	clock.advance(5 * second).unwrap();
	extend(&mut last, [tail]);
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		position = edge.largest() => assert_eq!(position.unwrap().frame, 1),
	}
	clock.advance(5 * second).unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	assert!(active.try_next().is_none(), "abandoned a progressing group");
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

#[tokio::test]
async fn a_metadata_reader_neither_starts_nor_extends_the_encoder() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (source, mut ladder) = video(Config {
		linger: Duration::from_secs(5),
		..Default::default()
	})
	.await;
	let output = moq_net::broadcast::Info::new().produce();
	output.serve_timestamps();
	let mut requests = output.requests();
	let consumer = output.consume();
	let name = "video/120p";
	let pending = consumer.meta(name).unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	assert!(request.meta());
	let rung = ladder.rung(name).unwrap();
	let mut active = rung.media.active.consume();
	let mut timing = std::pin::pin!(rung::serve(rung, request));
	let mut metadata = pending.await.unwrap();
	media_group(&source._track, Open::Append, frames(0, 1))
		.finish_at(FRAME)
		.unwrap();
	tokio::select! {
		_ = &mut timing => panic!("metadata ended"),
		group = metadata.recv_group() => assert_eq!(group.unwrap().unwrap().start, 0),
	}
	assert!(!active.try_next().unwrap().encoding);
	let pending = consumer.track(name).unwrap().subscribe(None);
	let request = requests.requested_track().await.unwrap();
	assert!(!request.meta());
	let mut live = std::pin::pin!(rung::serve(ladder.rung(name).unwrap(), request));
	let mut viewer = pending.await.unwrap();
	tokio::select! {
		_ = &mut live => panic!("payload ended"),
		_ = &mut timing => panic!("metadata ended"),
		_ = async {
			let mut group = viewer.recv_group().await.unwrap().unwrap();
			while group.read_frame().await.unwrap().is_some() {}
		} => {}
	}
	assert!(active.try_next().unwrap().encoding);
	drop(viewer);
	assert!(futures::poll!(&mut live).is_pending());
	clock.advance(Duration::from_secs(4)).unwrap();
	assert!(futures::poll!(&mut live).is_pending());
	assert!(active.try_next().is_none());
	clock.advance(Duration::from_secs(1)).unwrap();
	tokio::select! {
		_ = &mut live => panic!("payload ended"),
		_ = &mut timing => panic!("metadata ended"),
		update = active.next() => assert!(!update.unwrap().encoding),
	}
	media_group(&source._track, Open::Append, frames(1, 1))
		.finish_at(2 * FRAME)
		.unwrap();
	tokio::select! {
		_ = &mut live => panic!("payload ended"),
		_ = &mut timing => panic!("metadata ended"),
		group = metadata.recv_group() => assert_eq!(group.unwrap().unwrap().start, FRAME),
	}
	assert!(active.try_next().is_none());
}
