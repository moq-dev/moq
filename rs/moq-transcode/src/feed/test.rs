use super::*;
use crate::testing::*;
use moq_net::frame::Frame;

/// A feed of a 320x240 avc3 source track named `video`, decoded in software.
fn feed(source: &moq_net::broadcast::Producer) -> Feed {
	video_feed(source, None)
}

/// Read one group off `listener`: its key, how many frames it carried, and whether it
/// ended whole rather than lost.
async fn read_group(listener: &mut Listener) -> (u64, usize, bool) {
	let Some(Item::Group(key)) = listener.recv().await else {
		panic!("expected a group to start");
	};
	let mut frames = 0;
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => frames += 1,
			Item::End(_) => return (key, frames, true),
			Item::Lost => return (key, frames, false),
			Item::Skip(_) | Item::Group(_) | Item::Finished => panic!("group {key} never ended"),
		}
	}
}

#[tokio::test]
async fn the_reported_join_can_be_ahead_of_local_frames() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut pictures = frames(0, 5);
	let rest = pictures.split_off(1);
	let mut writer = media_group(&track, Open::Append, pictures);
	let mut group = writer.consume();
	let subscriber = Groups::Independent(Box::new(track.subscribe(None)));
	let feed = feed(&source);
	let inner = &feed.inner;
	let container = moq_mux::catalog::hang::Wire::try_from(&inner.config).unwrap();
	let mut decoder = inner.config.open(&inner.decoder).await.unwrap();
	let (sender, mut receiver) = broadcast::channel(CAPACITY);
	let mut skips = Skips::default();
	// The publisher reported frame 2, but only frame 0 has arrived here.
	let decoding = decode_group::<VideoConfig>(
		&container,
		&mut decoder,
		&mut group,
		Position::new(0, 2),
		&mut skips,
		&subscriber,
		&sender,
	);
	tokio::pin!(decoding);
	assert!(futures::poll!(&mut decoding).is_pending());
	extend(&mut writer, rest);
	writer.finish().unwrap();
	assert!(decoding.await.unwrap().is_some());
	for index in 0..5 {
		let Item::Frame { ready, .. } = receiver.try_recv().unwrap() else {
			panic!("expected picture")
		};
		assert_eq!(ready.is_some(), index > 2);
	}
}

/// A cold start decodes the cached current group as fast as the decoder runs, while a rung
/// reads nothing until its encoder opens. A whole GOP waits for it rather than lagging it
/// out of the very group a viewer joined on.
#[tokio::test]
async fn a_cold_start_keeps_a_whole_cached_gop_for_a_slow_rung() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	// Reads nothing until the decode is through the burst, as a rung opening its encoder.
	let mut slow = feed.listen();
	// Reads eagerly, which tells when that is.
	let mut eager = feed.listen();

	// Two seconds at 30 fps, cached whole by the time the feed reads it.
	let group = media_group(&track, Open::Append, frames(0, 60));
	group.finish().unwrap();

	assert_eq!(read_group(&mut eager).await, (0, 60, true));
	assert_eq!(read_group(&mut slow).await, (0, 60, true), "the slow rung lost the GOP");
}

/// What the feed says around a source's groups, its frames left out.
#[derive(Debug, PartialEq)]
enum Seen {
	Skip(std::ops::Range<u64>),
	Group(u64),
	End(Option<u64>),
	Lost,
}

/// The next item that isn't a frame.
async fn next_seen(listener: &mut Listener) -> Seen {
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => {}
			Item::Skip(groups) => return Seen::Skip(groups),
			Item::Group(key) => return Seen::Group(key),
			Item::End(end) => return Seen::End(end),
			Item::Lost => return Seen::Lost,
			Item::Finished => panic!("the source ended"),
		}
	}
}

/// The starts a source skips between its media-timed groups reach every listener ahead of the
/// group above them, across a pause past a whole group's End and past a lost group too.
#[tokio::test]
async fn the_source_skips_reach_the_listeners() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	// Held, so a group can be created without skipping below it, and a skip can land late.
	let requests = track.requests();

	// Two frames, then a pause: the group ends whole well before the next one starts.
	let first = media_group(&track, Open::Append, frames(0, 2));
	first.finish_at(2 * FRAME).unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
	assert_eq!(next_seen(&mut listener).await, Seen::End(Some(2 * FRAME)));

	// Appending says nothing starts since the previous group, which the feed names in full.
	let lost = media_group(&track, Open::Append, frames(60, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(1..60 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(60 * FRAME));
	lost.abort();
	assert_eq!(next_seen(&mut listener).await, Seen::Lost);

	let last = media_group(&track, Open::Append, frames(150, 2));
	last.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(60 * FRAME + 1..150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A group the source created without skipping below it may still have neighbors there.
	let unproven = media_group(&track, Open::Create(&requests), frames(200, 2));
	unproven.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(200 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A skip landing after the group above it, while the source pauses, is named at once.
	requests.skip_groups(150 * FRAME + 1..200 * FRAME);
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(150 * FRAME + 1..200 * FRAME));
	let next = media_group(&track, Open::Append, frames(250, 2));
	next.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(200 * FRAME + 1..250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// One landing while the group above it is still arriving is named with its next frame,
	// not held until a group that may never come.
	let mut open = media_group(&track, Open::Create(&requests), frames(300, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(300 * FRAME));
	requests.skip_groups(250 * FRAME + 1..300 * FRAME);
	extend(&mut open, frames(302, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(250 * FRAME + 1..300 * FRAME));
	open.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));
}

/// A source packet that fails to decode costs its own group: every listener hears it lost,
/// and the next group decodes whole on a fresh decoder rather than the feed dying with it.
#[tokio::test]
async fn a_corrupt_packet_costs_only_its_group() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();

	let mut corrupt = media_group(&track, Open::Append, frames(0, 2));
	// A truncated container timestamp: no hang frame at all.
	corrupt
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(66_666).unwrap(),
			&[0xffu8][..],
		))
		.unwrap();
	extend(&mut corrupt, frames(3, 2));
	corrupt.finish().unwrap();
	let (key, _, whole) = read_group(&mut listener).await;
	assert_eq!((key, whole), (0, false), "the corrupt group ended whole");

	let clean = media_group(&track, Open::Append, frames(5, 2));
	clean.finish().unwrap();
	// The append skips the starts between, which the feed names ahead of the group.
	assert!(matches!(listener.recv().await, Some(Item::Skip(range)) if range.end == 5 * FRAME));
	assert_eq!(read_group(&mut listener).await, (5 * FRAME, 2, true));
}

/// A pull handle's demand rides the listeners' decode rather than opening its own: it reads the
/// very pictures they do. Alone it keeps the source subscribed and decoding with no queue behind
/// it, and dropping it lets the source go.
#[tokio::test]
async fn a_demand_shares_the_listeners_decode() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	let wanted = track.demand();

	// The slot holds the feed's demand while the handle is open.
	writer.bind(&feed);
	crate::rung::until_wanted(&wanted, true).await.unwrap();
	let mut listener = feed.listen();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	let mut listened = Vec::new();
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { frame, .. } => listened.push(frame),
			Item::End(_) => break,
			Item::Group(_) | Item::Skip(_) => {}
			Item::Lost | Item::Finished => panic!("the group never ended"),
		}
	}
	assert_eq!(listened.len(), 3);
	let pulled = pull.next().await.unwrap();
	assert!(
		listened.iter().any(|frame| Arc::ptr_eq(frame, &pulled)),
		"the pull handle decoded on its own"
	);

	// The demand alone keeps decoding once the listener goes.
	drop(listener);
	media_group(&track, Open::Append, frames(3, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 5 * FRAME as u128 {}

	drop(pull);
	crate::rung::until_wanted(&wanted, false).await.unwrap();
}

/// A session that fails, here on a source track that does not exist yet, leaves the pull hold in
/// place, and [`Feed::revive`] starts a fresh one once there is something to read.
#[tokio::test]
async fn a_revived_feed_restarts_a_failed_session() {
	let source = moq_net::broadcast::Info::default().produce();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	writer.bind(&feed);
	// Attached to the session the hold started, so it sees that session die.
	let mut failed = feed.listen();
	assert!(failed.recv().await.is_none(), "the session outlived a missing track");
	drop(failed);

	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	feed.revive();
	crate::rung::until_wanted(&track.demand(), true).await.unwrap();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 2 * FRAME as u128 {}
}

/// Asked for the source's rate, the feed measures it once from the whole groups it reads,
/// without a subscription of its own: here one group, unended and longer than a second.
#[tokio::test]
async fn the_feed_measures_the_source_rate_once() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut measured = feed.measure();
	let mut listener = feed.listen();

	let group = media_group(&track, Open::Append, frames(0, 40));
	group.finish().unwrap();
	assert_eq!(read_group(&mut listener).await, (0, 40, true));

	// 39 frame periods are timed, the last frame's own being unknown.
	assert_eq!(measured.try_recv().unwrap(), Measured { framerate: Some(30.0) });
}
