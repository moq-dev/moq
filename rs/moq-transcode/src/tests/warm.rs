use super::*;

/// A one-rung software ladder of a 320x240 source, warming its encoders or not.
async fn ladder(warm: bool) -> (Source, pipeline::Pipeline) {
	let mut config = Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		..Default::default()
	};
	config.encoder.backend = moq_video::encode::Backend::Software;
	if warm {
		config.lifecycle = Lifecycle::Warm { linger: Duration::ZERO };
	}
	config.decoder.backend = moq_video::decode::Backend::Software;
	live_ladder(config).await
}

/// The published rung's name and the slot of a task serving it.
fn published(ladder: &mut pipeline::Pipeline) -> (String, Option<crate::warm::Slot>) {
	let name = ladder.rungs()[0].rung.name.clone();
	let warm = ladder.rung(&name).unwrap().media.warm;
	(name, warm)
}

/// The ladder opens an encoder for every rung it publishes, on its first resolve and on a later
/// one alike, and closes a retired rung's though a task still serves the rung.
#[tokio::test(start_paused = true)]
async fn a_warm_encoder_lives_as_long_as_its_rung_is_published() {
	let (mut source, mut ladder) = ladder(true).await;
	let (first, slot) = published(&mut ladder);
	let old = slot.expect("a warm ladder keeps an encoder per rung");
	old.settled().await;
	assert!(old.is_ready(), "opened when the rung was first published");

	source.resize(480, 240);
	let snapshot = source.catalog.snapshot().video.clone();
	assert!(ladder.follow(&snapshot).await.is_none(), "a resize keeps the stream");
	let (second, slot) = published(&mut ladder);
	assert_ne!(second, first, "the resize retired the rung");
	assert!(old.is_retired());
	let new = slot.expect("the fresh rung keeps one too");
	new.settled().await;
	assert!(new.is_ready(), "opened when the ladder resolved again");

	// An edit that changes nothing leaves the rung its encoder.
	assert!(ladder.follow(&snapshot).await.is_none());
	assert!(new.is_ready());
	drop(ladder);
	assert!(new.is_retired(), "a dropped ladder closes its encoders");
}

/// A refused probe closes an idle encoder and tries again, since that encoder may hold the only
/// session left. The rung it was kept for stays published here, and warms another.
#[tokio::test(start_paused = true)]
async fn a_refused_probe_takes_an_idle_encoders_session() {
	let (source, mut ladder) = ladder(true).await;
	let (name, slot) = published(&mut ladder);
	let slot = slot.expect("a warm ladder keeps an encoder per rung");
	slot.settled().await;
	assert!(slot.is_ready());

	// A 120p rung of this source is past the software encoder's largest picture.
	let mut snapshot = source.catalog.snapshot().video.clone();
	let video = snapshot.renditions.get_mut("video").unwrap();
	(video.coded_width, video.coded_height) = (Some(38400), Some(960));
	assert!(ladder.follow(&snapshot).await.is_none());
	assert!(!slot.is_ready(), "the probe left the idle encoder its session");
	assert_eq!(
		published(&mut ladder).0,
		name,
		"the refused ladder replaced the working one"
	);

	slot.settled().await;
	assert!(slot.is_ready(), "the rung lost its warm encoder");
}

/// A warm encoder signals the space the catalog declares, not the one the source's size suggests,
/// so the first viewer's frames fit it.
#[tokio::test(start_paused = true)]
async fn a_warm_encoder_opens_in_the_declared_color() {
	let (mut source, mut ladder) = ladder(true).await;
	source.resize(480, 240);
	{
		let mut color = hang::catalog::Color::default();
		(color.primaries, color.transfer, color.matrix) = (Some(1), Some(1), Some(1));
		let mut guard = source.catalog.modify(None).unwrap();
		guard.video.renditions.get_mut("video").unwrap().color = Some(color);
	}
	let snapshot = source.catalog.snapshot().video.clone();
	assert!(ladder.follow(&snapshot).await.is_none(), "a resize keeps the stream");
	let slot = published(&mut ladder).1.unwrap();
	slot.settled().await;
	let (_, color) = slot.claim().await.expect("the warm encoder");
	assert_eq!(color, moq_video::Color::BT709);
}

/// By default an idle rung holds nothing.
#[tokio::test(start_paused = true)]
async fn a_cold_ladder_keeps_no_encoder() {
	let (_source, mut ladder) = ladder(false).await;
	assert!(published(&mut ladder).1.is_none());
}

/// A viewer arriving while its rung's encoder opens waits for that one rather than opening a
/// second, the encoder is reported as the rung's, and it goes back for the next viewer.
#[tokio::test(start_paused = true)]
async fn a_viewer_takes_the_encoder_being_opened_and_leaves_it() {
	let (source, mut ladder) = ladder(false).await;
	let video = &source._track;
	let slot = crate::warm::Slot::new();
	assert!(slot.begin());

	let output = moq_net::broadcast::Info::new().produce();
	let mut requests = output.requests();
	let mut edge = output.consume().track("video/120p").unwrap();
	let subscribing = edge.subscribe(None);
	let request = requests.requested_track().await.unwrap();
	let mut rung = ladder.rung(request.name()).unwrap();
	rung.media.warm = Some(slot.clone());
	let rendition = rung.media.rendition.clone();
	let color = moq_video::Color::infer(moq_video::Size::new(320, 240));
	let config = rung::encoder_config(&rung.media.transcode, &rung.media.info, color);
	let mut running = std::pin::pin!(rung::serve(rung, request));
	let viewer = subscribing.await.unwrap();

	media_group(video, Open::Append, frames(0, 2)).finish().unwrap();
	// Polled until its first picture asks for the encoder.
	while !slot.is_awaited() {
		assert!(futures_util::poll!(&mut running).is_pending());
		tokio::task::yield_now().await;
	}
	assert_eq!(rendition.applied(), None);
	let sink = moq_video::encode::Sink::open(&config).await.unwrap();
	assert!(slot.opened(sink, color).is_none(), "the session opened another");
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		position = edge.largest() => assert_eq!(position.unwrap().group, 0),
	}
	assert!(!slot.is_ready(), "the session encoded with another");
	assert!(rendition.applied().is_some());

	// Left between groups, so the session ends at once.
	drop(viewer);
	while !slot.is_ready() {
		assert!(futures_util::poll!(&mut running).is_pending());
		tokio::task::yield_now().await;
	}

	// The next viewer's group opens on a keyframe from the same encoder.
	let mut viewer = edge.subscribe(None).await.unwrap();
	media_group(video, Open::Append, frames(2, 1)).finish().unwrap();
	let mut group = loop {
		let group = tokio::select! {
			_ = &mut running => panic!("live path stopped"),
			group = viewer.recv_group() => group.unwrap().unwrap(),
		};
		if group.start == 2 * FRAME {
			break group;
		}
	};
	let frame = group.read_frame().await.unwrap().unwrap();
	let frame = hang::container::Frame::decode(frame.payload).unwrap();
	assert_eq!(frame.payload[4] & 0x1f, 7, "opens on parameter sets");
}
