use super::*;
use crate::testing::*;
use moq_net::frame::Frame;
use moq_video::Output;

#[test]
fn an_ambiguous_timestamp_does_not_pollute_other_frame_timings() {
	use std::time::Duration;

	let duplicate = moq_net::Timestamp::from_millis(20).unwrap();
	let other = moq_net::Timestamp::from_millis(10).unwrap();
	let first = Instant::ZERO;
	let second = first.saturating_add(Duration::from_millis(1));
	let third = second.saturating_add(Duration::from_millis(1));
	let encoded = |timestamp| moq_video::encode::Encoded::new(timestamp, Bytes::new(), false);

	let mut encoder = Encoder::default();
	encoder.remember(duplicate, Some(first));
	encoder.remember(other, Some(second));
	encoder.remember(duplicate, Some(third));
	assert_eq!(encoder.stamp(encoded(other)).ready, Some(second));
	// Only one of the two pictures made it through. We cannot tell which.
	assert_eq!(encoder.stamp(encoded(duplicate)).ready, None);

	// A buffered catch-up picture can share a timestamp with the first live one.
	encoder.remember(other, None);
	encoder.remember(other, Some(third));
	assert_eq!(encoder.stamp(encoded(other)).ready, None);
}

#[test]
fn a_shared_timestamp_keeps_a_shared_ready_time() {
	let timestamp = moq_net::Timestamp::from_millis(20).unwrap();
	let ready = Instant::ZERO;
	let mut encoder = Encoder::default();
	encoder.remember(timestamp, Some(ready));
	encoder.remember(timestamp, Some(ready));
	for _ in 0..2 {
		let output = moq_video::encode::Encoded::new(timestamp, Bytes::new(), false);
		assert_eq!(encoder.stamp(output).ready, Some(ready));
	}
}

/// A 160x120 software rung of an idle source, with the source and the
/// retirement trigger that keep it alive.
fn idle_rung() -> (Rung, moq_net::broadcast::Producer, tokio::sync::watch::Sender<bool>) {
	let source = moq_net::broadcast::Info::default().produce();
	let broadcast = source.consume();
	let config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let (trigger, retire) = Retire::channel();
	// A catalog that never finishes: a dropped sender fires, so this one lives for the test.
	let (catalog, ending) = Retire::channel();
	std::mem::forget(catalog);
	let info = Resolved {
		name: "video/120p".into(),
		short_side: 120,
		size: moq_video::Size::new(160, 120),
		bitrate: moq_net::bandwidth::Rate::from_bps(100_000),
		codec: moq_video::encode::Codec::H264,
		framerate: None,
		cadence: crate::catalog::Cadence::All,
		fallback: false,
	};
	let active = crate::active::Producer::default();
	let rung = Rung {
		linger: Duration::ZERO,
		source: "video".into(),
		feed: Feed::new(
			broadcast.clone(),
			"video".into(),
			config.clone(),
			crate::feed::VideoOptions {
				decoder: moq_video::decode::Config::new(),
				latest: None,
			},
		),
		broadcast,
		scale: hang::container::TIMESCALE,
		media: Video {
			rendition: active.rendition(&info),
			anchor: Default::default(),
			info,
			config,
			transcode: crate::Config {
				encoder: crate::Encoder {
					backend: moq_video::encode::Backend::Software,
					..Default::default()
				},
				decoder: crate::Decoder {
					backend: moq_video::decode::Backend::Software,
					..Default::default()
				},
				..Default::default()
			},
			active,
		},
		retire,
		ending,
	};
	(rung, source, trigger)
}

/// A transcoded frame 0 rides at the source group's key, which a fill's group requires,
/// even when a composition offset puts its picture later; the prefix keeps the picture's time.
#[tokio::test(start_paused = true)]
async fn frame_0_rides_at_the_source_key() {
	let (rung, _source, _retire) = idle_rung();
	let timed = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(moq_net::Timescale::MILLI);
	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", timed).unwrap();
	let fills = track.requests();
	let mut reader = track.subscribe(
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(5))]),
	);
	// A live group past it, so the reader asks for the history before it.
	fills
		.create_group(Frame::new(moq_net::Timestamp::from_millis(10).unwrap(), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
	// Reading is what asks.
	let _ = reader.poll_recv_group(&kio::Waiter::noop());
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	let mut group = fill.accept(5, None).unwrap().expect("a fresh group");
	let active = rung.media.active.attach(&rung.media.rendition);
	let encoded = |ms| Encoded {
		ready: None,
		frame: moq_video::encode::Encoded::new(
			moq_net::Timestamp::from_millis(ms).unwrap(),
			bytes::Bytes::from_static(b"x"),
			false,
		),
	};
	write(&mut group, &active, encoded(7)).unwrap();
	write(&mut group, &active, encoded(6)).unwrap();
	let millis = |ts: moq_net::Timestamp| ts.convert(moq_net::Timescale::MILLI).unwrap().value();
	assert_eq!(
		group.latest().map(millis),
		Some(6),
		"a later frame never rides below the key"
	);

	let mut read = group.consume();
	group.finish().unwrap();
	let mut stamps = Vec::new();
	while let Some(frame) = read.read_frame().await.unwrap() {
		let prefix = hang::container::Frame::decode(frame.payload).unwrap().timestamp;
		stamps.push((millis(frame.timestamp), millis(prefix)));
	}
	assert_eq!(stamps, [(5, 7), (6, 6)]);
}

/// A group every reader narrowed past releases the fill's one-at-a-time fetch rather than
/// holding it until the group is transcoded.
#[tokio::test(start_paused = true)]
async fn a_group_nobody_reads_releases_its_fill() {
	use std::task::Poll;
	let (rung, source, _retire) = idle_rung();
	// A rung's media max age, as `serve` accepts it, so its history is still fresh to fill.
	let timed = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(moq_net::Timescale::MILLI);
	// Held, so the source track stays live: a fill handler alone keeps none open.
	let source_track = source.create_track("video", timed.clone()).unwrap();
	let source_fills = source_track.requests();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", timed).unwrap();
	let fills = track.requests();
	let ascending = |from| {
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(from))
				.with_order(moq_net::track::Order::Ascending)])
	};
	let mut reader = track.subscribe(ascending(7));
	let live = fills
		.create_group(Frame::new(moq_net::Timestamp::from_millis(10).unwrap(), &b"x"[..]))
		.unwrap();
	live.finish().unwrap();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	// The reader first asks for the group containing 7. A group starting at 6 covers it, so
	// the reader starts there and asks for the groups after it.
	let start = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((start.start().group, start.floor()), (7, 0));
	start.accept(6, None).unwrap().expect("a fresh group").finish().unwrap();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (7, 10));

	let mut tasks = tokio::task::JoinSet::new();
	let (_drainer, draining) = Retire::channel();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let wait = std::time::Duration::from_secs(5);
	let first = kio::clock::timeout(wait, source_fills.requested_fill())
		.await
		.expect("group 7 is fetched from the source")
		.unwrap()
		.expect("a live track");
	assert_eq!(first.start().group, 7);

	// The reader narrows to the live group. A group starting anywhere after 7 could still be
	// group 7's, so only a start the cache holds narrows past it.
	reader.update(ascending(10)).unwrap();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	kio::clock::timeout(wait, tasks.join_next())
		.await
		.expect("the fill waited behind group 7, which nobody reads")
		.unwrap()
		.unwrap();
	assert!(
		kio::clock::timeout(wait, source_fills.requested_fill()).await.is_err(),
		"nothing the fill owed is still wanted"
	);
}

/// A fill spanning a long stretch without source groups drops it in one go, rather than
/// asking the source for every key in it.
#[tokio::test(start_paused = true)]
async fn a_fill_drops_a_gap_between_source_groups_at_once() {
	fill_across_a_gap(moq_net::track::Order::Ascending, false).await;
}

/// Filling newest first, the miss is the gap's top, and the span below it goes at once too.
#[tokio::test(start_paused = true)]
async fn a_descending_fill_drops_a_gap_between_source_groups_at_once() {
	fill_across_a_gap(moq_net::track::Order::Descending, false).await;
}

/// A retired rung's drain drops the gap at once too, rather than a key at a time.
#[tokio::test(start_paused = true)]
async fn a_retired_fill_drops_a_gap_between_source_groups_at_once() {
	fill_across_a_gap(moq_net::track::Order::Ascending, true).await;
}

/// A fill whose source holds no group yet can't place the gap after a miss, so it waits for
/// the source's next group, as any reader of the source would, and then drops the gap.
#[tokio::test(start_paused = true)]
async fn a_fill_over_an_empty_source_drops_the_gap_once_the_source_has_a_group() {
	fill_across(moq_net::track::Order::Ascending, false, Held::Empty).await;
}

/// Filling newest first past a source group that ended whole long before the miss, no group
/// contains the miss. Its floor still places the gap above the preceding group.
#[tokio::test(start_paused = true)]
async fn a_descending_fill_drops_a_gap_past_a_paused_group_at_once() {
	fill_across(moq_net::track::Order::Descending, false, Held::Paused).await;
}

async fn fill_across_a_gap(order: moq_net::track::Order, retired: bool) {
	fill_across(order, retired, Held::Groups).await;
}

/// What the source holds below the fill's live group.
#[derive(PartialEq)]
enum Held {
	/// A group at 0.
	Groups,
	/// A group at 0 that ended whole a second in, long before the gap's top.
	Paused,
	/// Nothing, until the fill has waited on the source.
	Empty,
}

/// A one-group fetch the source answers with a miss is answered at once, even from a source
/// holding nothing to place a gap by: the fill has no other group to look for.
#[tokio::test(start_paused = true)]
async fn a_missing_group_fetched_alone_is_answered_at_once() {
	let (rung, source, _retire) = idle_rung();
	let video = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let fills = track.requests();
	let consumer = track.consume();
	let fetching = tokio::spawn(async move { consumer.fetch_group(1, None).await.map(drop) });
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (1, 2));

	let mut tasks = tokio::task::JoinSet::new();
	let (_drainer, draining) = Retire::channel();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let wait = std::time::Duration::from_secs(5);
	let fetched = kio::clock::timeout(wait, fetching)
		.await
		.expect("the miss is answered at once")
		.unwrap();
	assert!(fetched.is_err(), "the source doesn't have it");
	kio::clock::timeout(wait, tasks.join_next())
		.await
		.expect("the fill is done")
		.unwrap()
		.unwrap();
	drop(video);
}

/// A fetch of a key past the source's newest group waits for the source to produce it, but a
/// retired rung's drain can't: the fetch is refused as never produced (NotFound, not a cancel
/// a reader would take for a failure), not named lost, and the drain finishes.
#[tokio::test(start_paused = true)]
async fn a_retired_fill_refuses_a_group_past_the_source_edge() {
	let (rung, source, retire) = idle_rung();
	let video = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	// The source's handler leaves a group it has yet to produce unanswered, as a recording does.
	let source_fills = video.requests();
	video
		.append_group(Frame::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			bytes::Bytes::new(),
		))
		.unwrap()
		.finish()
		.unwrap();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let fills = track.requests();
	let consumer = track.consume();
	let fetching = tokio::spawn(async move { consumer.fetch_group(1, None).await.map(drop) });
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (1, 2));

	let (drainer, draining) = Retire::channel();
	let mut tasks = tokio::task::JoinSet::new();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let asked = source_fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!(asked.start().group, 1);
	let wait = std::time::Duration::from_secs(5);
	assert!(
		kio::clock::timeout(wait, tasks.join_next()).await.is_err(),
		"the fill waits for the source's group"
	);

	retire.send(true).unwrap();
	drainer.send(true).unwrap();
	kio::clock::timeout(wait, tasks.join_next())
		.await
		.expect("the drain finishes")
		.unwrap()
		.unwrap();
	let fetched = kio::clock::timeout(wait, fetching)
		.await
		.expect("the fetch is answered")
		.unwrap();
	assert!(
		matches!(fetched, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
		"refused as never produced: {fetched:?}"
	);
	drop((asked, video));
}

/// With the source's edge unknown, a retired rung's drain keeps waiting on a fetch's source
/// group only while a reader still wants it: once the viewer leaves, the lookup ends, the
/// source's fill is withdrawn, and the drain finishes.
#[tokio::test(start_paused = true)]
async fn a_retired_fill_waiting_on_an_unknown_source_edge_ends_once_its_reader_leaves() {
	let (rung, source, retire) = idle_rung();
	// The source holds nothing yet, so its edge is unknown, and its handler leaves a group it
	// has yet to produce unanswered.
	let video = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let source_fills = video.requests();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let fills = track.requests();
	let consumer = track.consume();
	let fetching = tokio::spawn(async move { consumer.fetch_group(25, None).await.map(drop) });
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (25, 26));

	let (drainer, draining) = Retire::channel();
	let mut tasks = tokio::task::JoinSet::new();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let mut asked = source_fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!(asked.start().group, 25);

	retire.send(true).unwrap();
	drainer.send(true).unwrap();
	let wait = std::time::Duration::from_secs(60);
	assert!(
		kio::clock::timeout(wait, tasks.join_next()).await.is_err(),
		"the drain waits for the source's group while the viewer wants it"
	);

	fetching.abort();
	assert!(fetching.await.unwrap_err().is_cancelled());
	kio::clock::timeout(wait, tasks.join_next())
		.await
		.expect("the drain finishes once the viewer leaves")
		.unwrap()
		.unwrap();
	let withdrawn = async { while asked.wanted_changed().await.is_some() {} };
	kio::clock::timeout(wait, withdrawn)
		.await
		.expect("the source's fill is withdrawn");
	drop(video);
}

#[tokio::test]
async fn stalled_fetch_releases_the_session_and_retries_the_group() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (mut rung, source, _retire) = idle_rung();
	rung.media.transcode.sessions = crate::Sessions::new(std::num::NonZeroUsize::MIN);
	let mut activity = rung.media.active.consume();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	let mut group = media_group(&video, Open::Append, frames(0, 1));
	let track = source.create_track("out", info).unwrap();
	let fills = track.requests();
	let limit = Semaphore::new(1);

	let (mut serving, reader) = open_fetch(&rung, &track, &fills, &limit).await;
	assert!(activity.try_next().unwrap().encoding);
	assert_eq!(limit.available_permits(), 0);
	assert_eq!(rung.media.transcode.sessions.available(), 0);
	drop(reader);
	assert!(futures::poll!(&mut serving).is_pending());
	clock.advance(GROUP_STALL * 2).unwrap();
	assert!(matches!(futures::poll!(&mut serving), std::task::Poll::Ready(Ok(()))));
	assert!(!activity.try_next().unwrap().encoding);

	// Retry the same key. A cached partial group would never request another fill.
	let (mut serving, mut reader) = open_fetch(&rung, &track, &fills, &limit).await;
	assert!(activity.try_next().unwrap().encoding);
	clock.advance(GROUP_STALL * 2).unwrap();
	assert!(futures::poll!(&mut serving).is_pending(), "a reader holds the group");
	extend(&mut group, frames(1, 1));
	group.finish().unwrap();
	serving.await.unwrap();
	assert!(reader.read_frame().await.unwrap().is_some());
	assert!(reader.read_frame().await.unwrap().is_none());
	assert_eq!(reader.finished().await.unwrap(), 2);
}

/// A reader's time start inside a source group gets that whole group, from its start, rather
/// than a drop because no group starts at the time itself, which would start it past the group.
#[tokio::test]
async fn a_time_start_inside_a_group_serves_the_group_containing_it() {
	use moq_net::track::{Order, Range, Start, Subscription};
	let (rung, source, _retire) = idle_rung();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	// Media-timed groups: three frames at 0, then the live group two seconds on.
	let first = media_group(&video, Open::Append, frames(0, 3));
	first.finish().unwrap();
	let live = media_group(&video, Open::Append, frames(60, 1));
	live.finish().unwrap();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", info).unwrap();
	let fills = track.requests();
	// Between the first group's second and third frames.
	let time = FRAME + FRAME / 2;
	let mut reader = track.subscribe(
		Subscription::default().with_ranges([Range::from(Start::Time(time))
			.with_end(None)
			.with_order(Order::Ascending)]),
	);
	let waiter = kio::Waiter::noop();
	while let std::task::Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert!(fill.is_time_start());
	assert_eq!((fill.start().group, fill.floor(), fill.end()), (time, 0, time + 1));

	let mut tasks = tokio::task::JoinSet::new();
	let (_drainer, draining) = Retire::channel();
	let rendition = rung.media.rendition.clone();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let mut group = reader
		.recv_group()
		.await
		.unwrap()
		.expect("the group containing the time");
	assert_eq!(group.start, 0, "starts at the source group containing the time");
	let mut timestamps = Vec::new();
	while let Some(frame) = group.read_frame().await.unwrap() {
		let frame = hang::container::Frame::decode(frame.payload).unwrap();
		timestamps.push(frame.timestamp.as_micros().unwrap() as u64);
	}
	assert_eq!(
		timestamps,
		[0, FRAME, 2 * FRAME],
		"the whole group, from its first frame"
	);
	assert_eq!(rendition.frames(), 3);
	assert!(rendition.bytes() > 0);
	assert_eq!(rendition.lateness().p99(), None, "on-demand fetch");
	drop(video);
}

/// Only the first and live groups are cached. The handler knows the predecessor, and
/// must never be asked to walk the uncached history between it and the first group.
#[tokio::test(start_paused = true)]
async fn a_cold_pause_never_walks_history() {
	for time in [1_200, 1_500] {
		let (_, source, _retire) = idle_rung();
		let video = source
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let requests = video.requests();
		stand_in(&video, &requests, 0).finish_at(100).unwrap();
		stand_in(&video, &requests, 2000).finish().unwrap();
		let track = video.consume();
		let seek = newest(&track, 0, time, 0);
		tokio::pin!(seek);
		let fill = tokio::select! {
			_ = &mut seek => panic!("seek ended before placement"),
			fill = requests.requested_fill() => fill.unwrap().unwrap(),
		};
		assert!(fill.is_time_start());
		assert_eq!(fill.start().group, time);
		fill.accept(1000, None).unwrap().unwrap().finish_at(1200).unwrap();
		requests.skip_groups(1200..2000);
		drop(fill);
		let lookup = tokio::select! {
			_ = &mut seek => panic!("seek ended before the predecessor lookup"),
			fill = requests.requested_fill() => fill.unwrap().unwrap(),
		};
		assert!(lookup.is_time_start());
		assert_eq!((lookup.start().group, lookup.end()), (1199, 1200));
		// The predecessor is now cached, with no newer group through its last tick.
		lookup.drop_groups(1199..1200);
		drop(lookup);
		tokio::select! {
			biased;
			result = seek => assert_eq!(result.unwrap().unwrap().0.start, 1000),
			fill = requests.requested_fill() => panic!("unexpected history read at {}", fill.unwrap().unwrap().start().group),
		}
	}
}

/// A reader's time start in a pause after a whole source group is answered with that group,
/// so the reader starts at its End, rather than with a drop, which would start it at the
/// older group its cache holds below the floor and replay it.
#[tokio::test]
async fn a_time_start_in_a_pause_starts_at_the_end_of_the_group_before_it() {
	use moq_net::track::{Order, Range, Start, Subscription};
	let (rung, source, _retire) = idle_rung();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	// A group a second in, ending whole two frames later, then the live group at two seconds.
	let paused = media_group(&video, Open::Append, frames(30, 2));
	paused.finish_at(32 * FRAME).unwrap();
	let live = media_group(&video, Open::Append, frames(60, 1));
	live.finish().unwrap();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", info).unwrap();
	let fills = track.requests();
	// The reader's cache already holds an older group at 0.
	stand_in(&track, &fills, 0).finish().unwrap();
	let time = 40 * FRAME;
	stand_in(&track, &fills, 60 * FRAME).finish().unwrap();
	let mut reader = track
		.subscribe(
			Subscription::default().with_ranges([Range::from(Start::Time(time))
				.with_end(None)
				.with_order(Order::Ascending)]),
		)
		.ordered();
	let waiter = kio::Waiter::noop();
	let _ = reader.poll_next_group(&waiter);
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert!(fill.is_time_start());
	assert_eq!((fill.start().group, fill.floor()), (time, 1));

	let mut tasks = tokio::task::JoinSet::new();
	let (_drainer, draining) = Retire::channel();
	spawn_fill(&mut tasks, rung.clone(), fill, Arc::new(Semaphore::new(1)), draining);
	// The fills that follow, as the pause past the group's End.
	let (_finished, mut finishing) = tokio::sync::watch::channel(None);
	let serving = tokio::spawn(async move { fetches(&rung, fills, &mut finishing).await });
	let first = reader.next_group().await.unwrap().expect("a group past the time");
	assert_eq!(first.start, 60 * FRAME, "starts past the paused group, never back at 0");
	serving.abort();
	drop(video);
}

/// Filling newest first, the gap below a miss is placed from the source group containing the
/// miss, rather than by reading the fill's history up from its first group: the source's
/// handler is never asked for what lies below that group before the fill reaches it.
#[tokio::test]
async fn a_descending_gap_is_placed_from_the_miss() {
	use moq_net::track::{Order, Range, Start, Subscription};
	use std::task::Poll;
	const HOUR: u64 = 3_600_000_000;
	let (rung, source, _retire) = idle_rung();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	let source_fills = video.requests();
	// Media-timed groups at two seconds and an hour, with nothing below two seconds held.
	let held = media_group(&video, Open::Create(&source_fills), frames(60, 1));
	held.finish().unwrap();
	stand_in(&video, &source_fills, HOUR).finish().unwrap();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", info).unwrap();
	let fills = track.requests();
	let mut reader = track.subscribe(
		Subscription::default().with_ranges([Range::from(Start::Time(1)).with_end(None).with_order(Order::Descending)]),
	);
	stand_in(&track, &fills, HOUR).finish().unwrap();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let start = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((start.start().group, start.floor()), (1, 0));
	start.accept(0, None).unwrap().expect("a fresh group").finish().unwrap();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!(
		(fill.start().group, fill.end(), fill.order()),
		(1, HOUR, Order::Descending)
	);

	let mut tasks = tokio::task::JoinSet::new();
	let (_drainer, draining) = Retire::channel();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let miss = source_fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((miss.start().group, miss.is_time_start()), (HOUR - 1, false));
	miss.drop_groups(HOUR - 1..HOUR);

	// The span down to the group at two seconds is dropped at once, and that group is next.
	// Placing the miss asks the source only between its group at two seconds and the miss, which
	// its handler answers with nothing there.
	let place = source_fills.requested_fill().await.unwrap().expect("a live track");
	assert!(place.is_time_start());
	assert_eq!((place.start().group, place.floor()), (HOUR - 2, 60 * FRAME + 1));
	place.drop_groups(HOUR - 2..HOUR - 1);
	let next = reader
		.recv_group()
		.await
		.unwrap()
		.expect("the source's group below the miss");
	assert_eq!(next.start, 60 * FRAME);
	drop(video);
}

/// Fill output starts 1 to an hour, with source groups at 0 and an hour, or, when `held` is
/// empty, none until the fill has waited on the source.
async fn fill_across(order: moq_net::track::Order, retired: bool, held: Held) {
	use std::task::Poll;
	const HOUR: u64 = 3_600_000_000;
	let (rung, source, retire) = idle_rung();
	let video = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let empty = held == Held::Empty;
	if !empty {
		let first = video
			.append_group(Frame::new(
				moq_net::Timestamp::from_micros(0).unwrap(),
				bytes::Bytes::new(),
			))
			.unwrap();
		match held {
			Held::Paused => drop(first.finish_at(1_000_000).unwrap()),
			_ => drop(first.finish().unwrap()),
		}
		video
			.append_group(Frame::new(
				moq_net::Timestamp::from_micros(HOUR).unwrap(),
				bytes::Bytes::new(),
			))
			.unwrap()
			.finish()
			.unwrap();
	}

	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let fills = track.requests();
	let mut reader = track.subscribe(
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(1)).with_order(order)]),
	);
	stand_in(&track, &fills, HOUR).finish().unwrap();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let start = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((start.start().group, start.floor()), (1, 0));
	start.accept(0, None).unwrap().expect("a fresh group").finish().unwrap();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	let fill = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (1, HOUR));
	assert_eq!(fill.order(), order);

	// A retired rung's fetches drain too.
	let (drainer, draining) = Retire::channel();
	if retired {
		retire.send(true).unwrap();
		drainer.send(true).unwrap();
	}
	let mut tasks = tokio::task::JoinSet::new();
	spawn_fill(&mut tasks, rung, fill, Arc::new(Semaphore::new(1)), draining);
	let wait = std::time::Duration::from_secs(5);
	if empty {
		assert!(
			kio::clock::timeout(wait, tasks.join_next()).await.is_err(),
			"nothing places the gap yet"
		);
		// Appended, as a media producer's first group is, saying nothing came before it.
		video
			.append_group(Frame::new(
				moq_net::Timestamp::from_micros(HOUR + 1).unwrap(),
				bytes::Bytes::new(),
			))
			.unwrap()
			.finish()
			.unwrap();
	}
	kio::clock::timeout(wait, tasks.join_next())
		.await
		.expect("the gap is dropped whole")
		.unwrap()
		.unwrap();
	drop(video);
}

/// Retirement's drain finishes a fill whose reader stopped reading: the groups still owed
/// are served without waiting for that reader to pick up the last one.
#[tokio::test(start_paused = true)]
async fn retirement_serves_a_fill_past_a_reader_that_stopped() {
	drain_past_a_reader_that_stopped(false).await;
}

/// The source catalog ending drains a fill the same way once the live path is done, or the
/// rung would wait on that reader before its track could end. Until then the fill keeps
/// pace with its readers, or a wide fill would evict groups a slow reader has yet to read.
#[tokio::test(start_paused = true)]
async fn a_finished_catalog_serves_a_fill_past_a_reader_that_stopped() {
	drain_past_a_reader_that_stopped(true).await;
}

/// Drain a fill whose reader stopped, on retirement or, when `ending`, the catalog's end.
async fn drain_past_a_reader_that_stopped(ending: bool) {
	use std::task::Poll;
	let (mut rung, source, retire) = idle_rung();
	let (catalog, signal) = Retire::channel();
	rung.ending = signal;
	let timed = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(moq_net::Timescale::MILLI);
	// Held, so the source track stays live: a fill handler alone keeps none open.
	let source_track = source.create_track("video", timed.clone()).unwrap();
	let source_fills = source_track.requests();

	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", timed).unwrap();
	let fills = track.requests();
	let mut reader = track.subscribe(moq_net::track::Subscription::default().with_ranges([
		moq_net::track::Range::from(moq_net::track::Start::Time(7)).with_order(moq_net::track::Order::Ascending),
	]));
	let live = fills
		.create_group(Frame::new(moq_net::Timestamp::from_millis(10).unwrap(), &b"x"[..]))
		.unwrap();
	live.finish().unwrap();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}
	// The reader first asks for the group containing 7. A group starting at 6 covers it, so
	// the reader starts there and asks for the groups after it.
	let start = fills.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((start.start().group, start.floor()), (7, 0));
	start.accept(6, None).unwrap().expect("a fresh group").finish().unwrap();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&waiter) {}

	// The live path delivers group 7, and the reader never reads again to pick it up.
	let seven = fills
		.create_group(Frame::new(moq_net::Timestamp::from_millis(7).unwrap(), &b"x"[..]))
		.unwrap();
	seven.finish().unwrap();

	let (finished, mut finishing) = tokio::sync::watch::channel(None);
	let mut running = tokio::spawn(async move { fetches(&rung, fills, &mut finishing).await });
	let wait = std::time::Duration::from_secs(5);
	assert!(
		kio::clock::timeout(wait, source_fills.requested_fill()).await.is_err(),
		"group 8 waits for a reader to pick up group 7"
	);

	match ending {
		true => {
			catalog.send(true).unwrap();
			assert!(
				kio::clock::timeout(wait, source_fills.requested_fill()).await.is_err(),
				"group 8 still waits while the live path serves"
			);
			finished.send(Some(Ended::Unfinished)).unwrap();
		}
		false => retire.send(true).unwrap(),
	}
	let requested = kio::clock::timeout(wait, source_fills.requested_fill())
		.await
		.expect("a draining rung serves what its fill still owes")
		.unwrap()
		.expect("a live track");
	assert_eq!(requested.start().group, 8);
	if ending {
		// The source's media is still there to transcode, which is the drain's business from here.
		running.abort();
		return;
	}
	// The source no longer has it. It holds no group to place the gap after it by, and the
	// drain can't wait for one, so the rest of the fill is refused with it, not named lost.
	requested.drop_groups(8..9);
	// The live path ends too, as it does beside the drain in `serve`, which ends the refusals.
	finished.send(Some(Ended::Retired)).unwrap();
	kio::clock::timeout(wait, &mut running)
		.await
		.expect("the drain finishes")
		.unwrap()
		.unwrap();
	assert!(
		kio::clock::timeout(wait, source_fills.requested_fill()).await.is_err(),
		"the rest of the fill is refused at once, not fetched a group at a time"
	);
	drop(finished);
}

/// Poll the departure before finishing the source group. A later fetch must
/// get the whole group from cache without an opportunity to re-encode it.
#[tokio::test]
async fn ended_demand_finishes_the_open_live_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (rung, source, _retire) = idle_rung();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	let output = moq_net::broadcast::Info::new().produce();
	let track = output.create_track("out", info).unwrap();
	let claims = track.requests();
	let viewer = track.subscribe(None);
	let mut running = std::pin::pin!(live(&rung, &track, &claims));
	let group = media_group(&video, Open::Append, frames(0, 2));
	let mut edge = track.consume();
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = async { while edge.largest().await.unwrap().frame != 1 {} } => {}
	}
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	assert!(rung.feed.has_listeners(), "the live path left mid-group");
	group.finish().unwrap();
	let demand = video.demand();
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		result = until_wanted(&demand, false) => result.unwrap(),
	}
	let mut fetched = edge.fetch_group(0, None).await.unwrap();
	while fetched.read_frame().await.expect("group 0 was aborted").is_some() {}
	assert_eq!(fetched.finished().await.unwrap(), 2);
}

/// Queue the next group before the viewer leaves, so both events are ready
/// on the same poll. The live path must leave without opening the group.
#[tokio::test]
async fn ended_demand_opens_no_new_live_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (rung, source, _retire) = idle_rung();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	let output = moq_net::broadcast::Info::new().produce();
	let track = output.create_track("out", info).unwrap();
	let claims = track.requests();
	let mut viewer = track.subscribe(None);
	let mut running = std::pin::pin!(live(&rung, &track, &claims));
	media_group(&video, Open::Append, frames(0, 1)).finish().unwrap();
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = async { viewer.newest_group().await.unwrap().unwrap().finished().await.unwrap() } => {}
	}

	// A second listener observes the exact moment the next group reaches the feed.
	let mut observer = rung.feed.listen();
	let _next = media_group(&video, Open::Append, frames(1, 1));
	while !matches!(observer.recv().await.unwrap(), Item::Group(FRAME)) {}
	drop(observer);
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	assert!(!rung.feed.has_listeners());
	assert_eq!(rung.media.rendition.frames(), 1);
}

#[tokio::test]
async fn a_cached_fetch_neither_starts_nor_prolongs_live_encoding() {
	non_live_demand(|track| {
		let mut fetch = track.consume().fetch_group(0, None);
		assert!(matches!(
			kio::Task::poll(&mut *fetch, &kio::Waiter::noop()),
			std::task::Poll::Ready(Ok(_))
		));
		fetch
	})
	.await;
}

#[tokio::test]
async fn a_query_neither_starts_nor_prolongs_live_encoding() {
	non_live_demand(|track| track.consume().info()).await;
}

#[tokio::test]
async fn a_past_subscription_neither_starts_nor_prolongs_live_encoding() {
	use moq_net::track::{Range, Start, Subscription};
	non_live_demand(|track| {
		track.subscribe(Subscription::default().with_ranges([Range::from(Start::Time(0)).with_end(1)]))
	})
	.await;
}

async fn non_live_demand<T>(request: impl Fn(&moq_net::track::Producer) -> T) {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (mut rung, source, _retire) = idle_rung();
	rung.linger = Duration::from_secs(2);
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let video = source.create_track("video", info.clone()).unwrap();
	let output = moq_net::broadcast::Info::new().produce();
	let track = output.create_track("out", info).unwrap();
	let claims = track.requests();
	stand_in(&track, &claims, 0).finish().unwrap();
	let mut running = std::pin::pin!(live(&rung, &track, &claims));

	media_group(&video, Open::Append, frames(1, 1)).finish().unwrap();
	let held = request(&track);
	assert!(track.demand().wanted());
	assert!(futures::poll!(&mut running).is_pending());
	let started = rung.feed.has_listeners();
	drop(held);
	assert!(futures::poll!(&mut running).is_pending());
	assert_eq!(rung.media.rendition.frames(), 0);

	// Put the live edge beyond the cached group, then leave and start the idle timer.
	let viewer = track.subscribe(None);
	let mut edge = track.consume();
	tokio::select! {
		_ = &mut running => panic!("live path stopped"),
		_ = async {
			while edge.largest().await.unwrap().group != FRAME {}
			edge.fetch_group(FRAME, None).await.unwrap().finished().await.unwrap()
		} => {}
	}
	assert_eq!(rung.media.rendition.frames(), 1);
	drop(viewer);
	assert!(futures::poll!(&mut running).is_pending());
	clock.advance(rung.linger / 2).unwrap();
	let _held = request(&track);
	assert!(track.demand().wanted());
	assert!(futures::poll!(&mut running).is_pending());
	assert!(rung.feed.has_listeners());
	clock.advance(rung.linger / 2).unwrap();
	assert!(futures::poll!(&mut running).is_pending());
	let prolonged = rung.feed.has_listeners();
	assert_eq!((started, prolonged), (false, false));
	until_wanted(&video.demand(), false).await.unwrap();
}

#[tokio::test]
async fn linger_ends_without_another_frame() {
	#[derive(Debug)]
	enum Stop {
		Expiry,
		Retire,
		Catalog,
		Broadcast,
		Source,
		Output,
	}
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	for stop in [
		Stop::Expiry,
		Stop::Retire,
		Stop::Catalog,
		Stop::Broadcast,
		Stop::Source,
		Stop::Output,
	] {
		let (mut rung, source, retire) = idle_rung();
		let (catalog, ending) = Retire::channel();
		rung.ending = ending;
		rung.linger = Duration::from_secs(10);
		let video = source.create_track("video", None).unwrap();
		let demand = video.demand();
		let output = moq_net::broadcast::Info::new().produce();
		let track = output.create_track("out", None).unwrap();
		let close = track.clone();
		let claims = track.requests();
		let viewer = track.subscribe(None);
		let mut running = std::pin::pin!(live(&rung, &track, &claims));
		assert!(futures::poll!(&mut running).is_pending());
		until_wanted(&demand, true).await.unwrap();
		drop(viewer);
		assert!(futures::poll!(&mut running).is_pending());
		match stop {
			Stop::Expiry => {
				clock.advance(rung.linger).unwrap();
				assert!(futures::poll!(&mut running).is_pending());
				until_wanted(&demand, false).await.unwrap();
				continue;
			}
			Stop::Retire => retire.send(true).unwrap(),
			Stop::Catalog => catalog.send(true).unwrap(),
			Stop::Broadcast => source.close(),
			Stop::Source => {
				let _held = video.finish().unwrap();
				assert!(matches!(running.await, Ok(Ended::Finished)));
				continue;
			}
			Stop::Output => drop(close.finish().unwrap()),
		}
		let std::task::Poll::Ready(Ok(ended)) = futures::poll!(&mut running) else {
			panic!("{stop:?} did not end the session immediately");
		};
		match stop {
			Stop::Retire => assert!(matches!(ended, Ended::Retired)),
			_ => assert!(matches!(ended, Ended::Unfinished), "{stop:?}"),
		}
		until_wanted(&demand, false).await.unwrap();
	}
}

/// A session freed as the catalog ends goes unused by a rung waiting for one: it ends
/// rather than attach a feed the source no longer stands behind. Which ready branch the
/// wait takes is random, so the race runs many times.
#[tokio::test(start_paused = true)]
async fn a_session_freed_as_the_catalog_ends_attaches_no_feed() {
	use std::future::Future;
	for _ in 0..64 {
		let (mut rung, source, _retire) = idle_rung();
		let (catalog, ending) = Retire::channel();
		rung.ending = ending;
		rung.media.transcode.sessions = crate::Sessions::new(std::num::NonZeroUsize::MIN);
		let held = rung.media.transcode.sessions.serve().await;
		let video = source.create_track("video", None).unwrap();

		let output = moq_net::broadcast::Info::default().produce();
		let track = output.create_track("video/120p", None).unwrap();
		let _viewer = track.subscribe(None);
		let claims = track.requests();
		let mut running = std::pin::pin!(live(&rung, &track, &claims));
		assert!(
			running
				.as_mut()
				.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
				.is_pending(),
			"the rung waits for the held session"
		);

		drop(held);
		catalog.send(true).unwrap();
		let ended = kio::clock::timeout(std::time::Duration::from_secs(5), running)
			.await
			.expect("an ending rung does not serve");
		assert!(matches!(ended, Ok(Ended::Unfinished)));
		assert!(!video.demand().wanted(), "no feed subscribed to the source");
		assert_eq!(rung.media.transcode.sessions.available(), 1);
	}
}

/// A restarted source cancels the serving future even while a rung waits for media. Its
/// track drops unfinished, and a subscriber still reading it asks the handler for it again
/// rather than stalling on the cancelled serve.
#[tokio::test(start_paused = true)]
async fn cancelling_an_idle_rung_asks_for_it_again() {
	let (rung, source, _retire) = idle_rung();
	// The subscriber below starts the live path. Without a source track its feed fails
	// on its own and ends the serve before the cancel lands.
	let video = source.create_track("video", None).unwrap();
	let output = moq_net::broadcast::Info::default().produce();
	let mut dynamic = output.requests();
	let view = output.consume();
	let subscribing = tokio::spawn(async move { view.track("rung").unwrap().subscribe(None).await.unwrap() });
	let request = dynamic.requested_track().await.unwrap();
	let running = tokio::spawn(serve(rung, request));
	let mut track = subscribing.await.unwrap();
	// The track is admitted before `serve` is polled; the feed's subscription proves the
	// live path is parked waiting for media rather than never started.
	let mut demand = video.demand();
	while !demand.wanted_changed().await.unwrap() {}
	running.abort();
	assert!(running.await.unwrap_err().is_cancelled());
	let again = dynamic.requested_track().await.unwrap();
	assert_eq!(again.name(), "rung");
	// Refusing the renewal reaches the reader still waiting on the track.
	again.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	assert!(matches!(
		track.recv_group().await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
}

/// A source ending while the rung idles ends the live path unfinished, leaving the track for
/// `serve` to drop rather than finishing it.
#[tokio::test(start_paused = true)]
async fn an_idle_source_end_leaves_the_rung_unfinished() {
	use std::future::Future;
	let (rung, source, _retire) = idle_rung();
	let output = moq_net::broadcast::Info::default().produce();
	let track = output.create_track("video/120p", None).unwrap();
	let claims = track.requests();
	let ended = {
		let mut running = std::pin::pin!(live(&rung, &track, &claims));
		assert!(
			running
				.as_mut()
				.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
				.is_pending()
		);
		source.close();
		running.await
	};
	assert!(matches!(ended, Ok(Ended::Unfinished)));
	assert!(track.finished().is_none(), "an idle source end finishes nothing");
}

/// A fetch arriving after retirement is refused at once, retryably, rather than waiting on
/// a live path that may never write its group.
#[tokio::test(start_paused = true)]
async fn a_retired_rung_refuses_a_late_fetch_at_once() {
	let (rung, _source, retire) = idle_rung();
	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let fills = track.requests();
	retire.send(true).unwrap();
	let (finished, mut finishing) = tokio::sync::watch::channel(None);
	let mut running = tokio::spawn(async move { fetches(&rung, fills, &mut finishing).await });
	// Past the drain's pass over what was already queued.
	kio::clock::sleep(std::time::Duration::from_millis(10)).await;

	let consumer = track.consume();
	let wait = std::time::Duration::from_secs(5);
	let fetched = kio::clock::timeout(wait, consumer.fetch_group(5, None))
		.await
		.expect("refused while the live path still runs")
		.map(drop);
	assert!(
		matches!(fetched, Err(moq_net::Error::Stream(moq_net::StreamError::Cancel))),
		"refused retryably: {fetched:?}"
	);

	finished.send(Some(Ended::Retired)).unwrap();
	kio::clock::timeout(wait, &mut running)
		.await
		.expect("the drain finishes")
		.unwrap()
		.unwrap();
}

/// A retired rung drops its track, and the handler refuses the retired name when the reader
/// asks for it again, so a reader (an HLS segment) answers what it never produced as missing
/// rather than as a server error.
#[tokio::test(start_paused = true)]
async fn a_retired_rung_ends_its_track_as_not_found() {
	let (rung, source, retire) = idle_rung();
	// Held open with no groups, so the shared feed waits on it rather than dying with NotFound
	// as soon as its decoder opens, which would end the rung before it is retired.
	let _video = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let output = moq_net::broadcast::Info::default().produce();
	let mut dynamic = output.requests();
	let view = output.consume();
	let subscribing = tokio::spawn(async move { view.track("rung").unwrap().subscribe(None).await.unwrap() });
	let request = dynamic.requested_track().await.unwrap();
	let running = tokio::spawn(serve(rung, request));
	let mut track = subscribing.await.unwrap();
	retire.send(true).unwrap();
	let wait = std::time::Duration::from_secs(5);
	kio::clock::timeout(wait, running)
		.await
		.expect("a retired rung ends")
		.unwrap()
		.unwrap();
	// As the ladder answers a name it retired.
	let again = dynamic.requested_track().await.unwrap();
	again.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	assert!(matches!(
		track.recv_group().await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
}

/// The track is admitted before the serving future is spawned, so it also owns cleanup
/// when its caller abandons that future without polling it at all: the track drops, and a
/// subscriber still reading it asks the handler for it again.
#[tokio::test(start_paused = true)]
async fn an_unpolled_rung_asks_for_it_again() {
	let (rung, _source, _retire) = idle_rung();
	let output = moq_net::broadcast::Info::default().produce();
	let mut dynamic = output.requests();
	let view = output.consume();
	let subscribing = tokio::spawn(async move { view.track("rung").unwrap().subscribe(None).await.unwrap() });
	let request = dynamic.requested_track().await.unwrap();
	let running = serve(rung, request);
	let mut track = subscribing.await.unwrap();
	drop(running);
	let again = dynamic.requested_track().await.unwrap();
	assert_eq!(again.name(), "rung");
	drop(dynamic);
	drop(again);
	assert!(matches!(track.recv_group().await, Err(moq_net::Error::Dropped)));
}

#[tokio::test]
async fn live_lateness_counts_backlog_after_open() {
	use std::time::Duration;

	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (rung, _source, _retire) = idle_rung();
	let active = rung.media.active.attach(&rung.media.rendition);
	let output = moq_net::broadcast::Info::default().produce();
	let track = output
		.create_track("out", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut group = stand_in(&track, &track.requests(), 0);
	let mut encoder = Encoder::default();
	let size = rung.media.info.size;
	let queued = Instant::now();
	clock.advance(Duration::from_secs(1)).unwrap();
	for index in 1..=12 {
		let pixels = moq_video::I420::new(size, vec![128; size.pixels() as usize * 3 / 2]).unwrap();
		let frame = moq_video::Frame::new(
			moq_net::Timestamp::from_micros(index * FRAME).unwrap(),
			moq_video::Surface::I420(pixels),
		);
		// Two pictures queued before open, then one per ms against a two-ms encoder.
		let ready = if index <= 2 {
			queued
		} else {
			queued.saturating_add(Duration::from_millis(1001 + index))
		};
		// Draining the second pre-open picture leaves 300 ms of inherited delay.
		if index == 2 {
			clock.advance(Duration::from_millis(300)).unwrap();
		}
		clock.advance(Duration::from_millis(2)).unwrap();
		encoder.encode_live(&rung, frame, Some(ready)).await.unwrap();
		drain(&mut group, &active, &mut encoder).unwrap();
		if index == 2 {
			assert_eq!(rung.media.rendition.frames(), 2);
			assert_eq!(rung.media.rendition.lateness().p99(), None);
		}
	}
	encoder.flush().await.unwrap();
	drain(&mut group, &active, &mut encoder).unwrap();
	assert_eq!(rung.media.rendition.frames(), 12);
	assert_eq!(rung.media.rendition.lateness().p99(), Some(Duration::from_millis(10)));
}

/// A source switching color space mid-stream (an SDR insert in an HDR
/// stream) reopens the rung encoder rather than failing on the mismatch, and
/// the new space starts on an IDR so a decoder sees its parameter sets.
#[tokio::test]
#[cfg(feature = "openh264")]
async fn a_color_switch_reopens_the_encoder() {
	use moq_video::Color;
	use moq_video::color::{Matrix, Primaries, Range, Transfer};

	let (rung, _source, _retire) = idle_rung();
	let size = rung.media.info.size;
	let frame = |color: Color, micros| {
		let i420 = moq_video::I420::new(size, vec![128; size.pixels() as usize * 3 / 2]).unwrap();
		moq_video::Frame::new(
			moq_net::Timestamp::from_micros(micros).unwrap(),
			moq_video::Surface::I420(i420.with_color(color)),
		)
	};
	let pq = Color {
		matrix: Matrix::Bt2020,
		range: Range::Limited,
		primaries: Primaries::Bt2020,
		transfer: Transfer::Pq,
	};

	let mut encoder = Encoder::default();
	encoder.cut().await.unwrap();
	let first = Instant::now();
	let second = first.saturating_add(std::time::Duration::from_millis(1));
	let third = second.saturating_add(std::time::Duration::from_millis(1));
	encoder
		.encode(&rung, frame(Color::BT709, 0), Some(first))
		.await
		.unwrap();
	encoder
		.encode(&rung, frame(Color::BT709, 33_333), Some(second))
		.await
		.unwrap();
	encoder.encode(&rung, frame(pq, 66_666), Some(third)).await.unwrap();
	encoder.flush().await.unwrap();
	let mut encoded = Vec::new();
	while let Some(unit) = encoder.receive().unwrap() {
		encoded.push(unit);
	}

	let timestamps: Vec<u64> = encoded
		.iter()
		.map(|e| e.frame.timestamp.as_micros().unwrap() as u64)
		.collect();
	assert_eq!(
		timestamps,
		[0, 33_333, 66_666],
		"the old tail comes out ahead of the switch"
	);
	assert!(encoded[0].frame.keyframe);
	assert!(encoded[2].frame.keyframe, "the switched frame");
	assert_eq!(
		encoded.iter().map(|e| e.ready.unwrap()).collect::<Vec<_>>(),
		[first, second, third]
	);
}

/// An unlabelled HD frame means BT.709, and scaling it to an SD rung keeps
/// that label. The rung's encoder has to signal it too, rather than the
/// BT.601 its own size implies, or it refuses the frame it scaled.
#[tokio::test]
#[cfg(feature = "openh264")]
async fn an_unlabelled_hd_frame_encodes_on_an_sd_rung() {
	let (rung, _source, _retire) = idle_rung();
	let hd = moq_video::Size::new(1280, 720);
	let i420 = moq_video::I420::new(hd, vec![128; hd.pixels() as usize * 3 / 2]).unwrap();
	let frame = moq_video::Frame::new(
		moq_net::Timestamp::from_micros(0).unwrap(),
		moq_video::Surface::I420(i420),
	);

	let mut encoder = Encoder::default();
	encoder.cut().await.unwrap();
	assert_eq!(rung.media.rendition.applied(), None);
	encoder.encode(&rung, frame, Some(Instant::now())).await.unwrap();
	encoder.flush().await.unwrap();
	assert!(encoder.receive().unwrap().expect("the frame").frame.keyframe);
	// The rendition reports the opened encoder's preset, the one the caller requested by default.
	let applied = rung.media.rendition.applied().expect("the encoder opened");
	assert_eq!(applied.preset, Some(moq_video::encode::Preset::LowLatency));
}

/// Before the feed has placed the edge, a range reaches it only if it is open or joins live:
/// a bounded history range would hold a session through a paused source.
#[test]
fn before_any_group_only_open_ranges_and_live_joins_reach_live() {
	use moq_net::track::{Range, Start, Subscription};
	let reaches = |start, end, edge| {
		reaches_live(
			&Subscription::default().with_ranges([Range::from(start).with_end(end)]),
			edge,
		)
	};
	let live = Start::Live { min: None, max: None };
	assert!(reaches(Start::Time(3), None, None));
	assert!(!reaches(Start::Time(3), Some(4), None));
	assert!(reaches(live, Some(4), None));
	assert!(reaches(Start::Time(3), Some(4), Some(4)));
	assert!(!reaches(Start::Time(3), Some(4), Some(5)));
}

/// A fetched NVDEC group reaches the encoder at native size when
/// CPU output is forced, rather than being resized in the decoder first.
#[test]
fn forced_cpu_skips_the_decoder_scaler() {
	let size = moq_video::Size::new(160, 120);

	assert_eq!(scale_hint(size, Output::Cpu), None);
	assert_eq!(scale_hint(size, Output::Native), Some(size));
}

/// A frame that reached the group is billable even when a later frame in the
/// same batch fails: it is on the track and a consumer may already have read
/// it, so the meters must not lose it with the error.
#[kio::test]
async fn write_banks_the_frames_that_reached_the_group() {
	let rung = Resolved {
		name: "video/120p".to_string(),
		short_side: 120,
		size: moq_video::Size::new(160, 120),
		bitrate: moq_net::bandwidth::Rate::from_bps(100_000),
		codec: moq_video::encode::Codec::H264,
		framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
		cadence: crate::catalog::Cadence::All,
		fallback: false,
	};

	let active = crate::active::Producer::default();
	active.publish(std::slice::from_ref(&rung), []);
	let mut cursor = active.consume();
	let rendition = cursor.try_next().expect("ladder").rendition;

	let broadcast = moq_net::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("video/120p", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut group = stand_in(&track, &track.requests(), 0);
	let guard = active.attach(&active.rendition(&rung));

	// The second frame cannot be expressed in the container's timescale, so it
	// fails to write while the first is already on the group.
	let good = Encoded {
		ready: Some(Instant::now()),
		frame: moq_video::encode::Encoded::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			Bytes::from_static(b"hello"),
			true,
		),
	};
	let bad = Encoded {
		ready: Some(Instant::ZERO),
		frame: moq_video::encode::Encoded::new(
			moq_net::Timestamp::from_secs(1 << 60).unwrap(),
			Bytes::from_static(b"world"),
			false,
		),
	};

	kio::clock::sleep(std::time::Duration::from_millis(6)).await;
	write(&mut group, &guard, good).unwrap();
	kio::clock::sleep(std::time::Duration::from_millis(50)).await;
	assert!(write(&mut group, &guard, bad).is_err());
	assert_eq!(rendition.frames(), 1);
	assert_eq!(rendition.lateness().p99(), Some(std::time::Duration::from_millis(7)));
	assert_eq!(rendition.bytes(), 5);
	// One frame is still a start, so the rendition reads as encoding.
	assert!(cursor.try_next().expect("edge").encoding);
}
