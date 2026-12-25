use std::time::Duration;

use bytes::Bytes;
use futures::TryStreamExt;
use kio::clock::{sleep, timeout};
use moq_net::track::{Order, Position, Subscription};
use moq_net::{Timescale, Timestamp, broadcast, track};
use object_store::{ObjectStoreExt, PutMode};
use tokio::task::JoinHandle;

use super::*;
use crate::Info;
use crate::layout::{At, Entry, Frame, Object, SkipRecord};
use crate::mock::{Mock, Op};

mod traffic;

const REFRESH: Duration = Duration::from_secs(1);

/// Writes a prefix the way a [`crate::Producer`] lays it out, object by object.
struct Archive {
	store: Store<Mock>,
}

impl Archive {
	fn new() -> Self {
		Self {
			store: Store::new(Mock::memory(), "rec"),
		}
	}

	/// A timed track, timescale 1000, or an untimed one.
	async fn track(&self, track: &str, priority: i8, timed: bool) {
		let info = Info::new(priority, timed.then_some(Timescale::MILLI)).unwrap();
		self.store.put_info(track, &info, PutMode::Create).await.unwrap();
	}

	/// Store one object whose first entry starts at `frame_start`.
	async fn object(&self, track: &str, frame_start: u64, entries: Vec<Entry>) {
		self.store_object(track, frame_start, entries, None).await;
	}

	/// Store one version 3 object, which records the skip runs `skips` inline.
	async fn object_v3(&self, track: &str, entries: Vec<Entry>, skips: Vec<std::ops::Range<u64>>) {
		self.store_object(track, 0, entries, Some(skips)).await;
	}

	async fn store_object(
		&self,
		track: &str,
		frame_start: u64,
		entries: Vec<Entry>,
		skips: Option<Vec<std::ops::Range<u64>>>,
	) {
		let timed = self.store.get_info(track).await.unwrap().timescale.is_some();
		let version = if skips.is_some() { 3 } else { 2 };
		let object = Object {
			frame_start,
			entries,
			skips,
		};
		let name = object.start().unwrap().name().unwrap();
		let path = crate::path::push(&self.dir(track), &name).unwrap();
		let bytes = object.encode(version, timed).unwrap();
		self.store.inner().put(&path, bytes.into()).await.unwrap();
	}

	/// Store one skip-only record under `.skips/<track>/<19-digit-seq>`.
	async fn skip_record(&self, track: &str, seq: u64, skips: Vec<std::ops::Range<u64>>) {
		let record = SkipRecord { skips };
		let dir = layout::track_skips_dir(self.store.prefix(), track).unwrap();
		let path = crate::path::push(&dir, &layout::skip_name(seq).unwrap()).unwrap();
		let bytes = record.encode(3).unwrap();
		self.store.inner().put(&path, bytes.into()).await.unwrap();
	}

	async fn end(&self, track: &str, end: End) {
		let path = crate::path::push(&self.dir(track), layout::TRACK_END).unwrap();
		let bytes = end.encode().unwrap();
		self.store.inner().put(&path, bytes.into()).await.unwrap();
	}

	/// Write the broadcast's `.end`, after every track's `end`.
	async fn complete(&self) {
		self.raw(layout::BROADCAST_END, b"").await;
	}

	async fn raw(&self, key: &str, bytes: &'static [u8]) {
		let path = object_store::path::Path::parse(format!("rec/{key}")).unwrap();
		self.store
			.inner()
			.put(&path, Bytes::from_static(bytes).into())
			.await
			.unwrap();
	}

	/// Delete the object starting group `sequence`, as retention would.
	async fn prune(&self, track: &str, sequence: u64) {
		let name = layout::Start {
			group: sequence,
			frame: 0,
		}
		.name()
		.unwrap();
		let path = crate::path::push(&self.dir(track), &name).unwrap();
		self.store.inner().delete(&path).await.unwrap();
	}

	fn dir(&self, track: &str) -> object_store::path::Path {
		layout::track_dir(self.store.prefix(), track).unwrap()
	}
}

/// Adjacent groups have one tick each. The payload still identifies each frame.
fn frame(timed: bool, sequence: u64, index: u64) -> Frame {
	Frame {
		timestamp: timed.then_some(sequence),
		payload: Bytes::from(format!("{sequence}/{index}")),
	}
}

/// Group `sequence`'s frames `frames`.
fn frames(timed: bool, sequence: u64, frames: std::ops::Range<u64>) -> Entry {
	Entry {
		sequence,
		end: None,
		frames: frames.map(|index| frame(timed, sequence, index)).collect(),
	}
}

/// What a reader sees of `frames(timed, sequence, indices)`.
fn expected(timed: bool, sequence: u64, indices: std::ops::Range<u64>) -> Vec<String> {
	indices.map(|index| describe(&frame(timed, sequence, index))).collect()
}

fn describe(frame: &Frame) -> String {
	let payload = String::from_utf8(frame.payload.to_vec()).unwrap();
	match frame.timestamp {
		Some(pts) => format!("{pts}@{payload}"),
		None => payload,
	}
}

fn read(timestamp: Timestamp, payload: Bytes) -> String {
	describe(&Frame {
		timestamp: timestamp.scale().map(|_| timestamp.value()),
		payload,
	})
}

async fn serve(store: &Store<Mock>) -> (broadcast::Producer, JoinHandle<Result<()>>) {
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_refresh(REFRESH);
	let consumer = Consumer::open(store.clone(), broadcast.clone(), config).await.unwrap();
	(broadcast, tokio::spawn(consumer.run()))
}

/// FETCH group `sequence`.
async fn fetch(broadcast: &broadcast::Producer, track: &str, sequence: u64) -> moq_net::Result<Vec<String>> {
	let track = broadcast.consume().track(track)?;
	let mut group = timeout(Duration::from_secs(10), track.fetch_group(sequence, None))
		.await
		.expect("the fetch is answered")?;
	let mut frames = Vec::new();
	while let Some(frame) = timeout(Duration::from_secs(10), group.read_frame())
		.await
		.expect("the group ends")?
	{
		frames.push(read(frame.timestamp, frame.payload));
	}
	Ok(frames)
}

/// Follow `track`'s live edge, which keeps a growing archive refreshing.
async fn follow(broadcast: &broadcast::Producer, track: &str) -> track::Ordered {
	let track = broadcast.consume().track(track).unwrap();
	track.subscribe(None).await.unwrap().ordered()
}

/// Read every group from 0 on, in order, with no age limit.
async fn subscribe(broadcast: &broadcast::Producer, track: &str) -> track::Ordered {
	let track = broadcast.consume().track(track).unwrap();
	let subscription = Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
	track.subscribe(subscription).await.unwrap().ordered()
}

/// Every group from the one starting at `start` on.
fn from(start: u64) -> track::Range {
	track::Range::from(track::Start::Time(start))
}

/// The next group, past the gaps the read reports for what the archive never held.
async fn group(reader: &mut track::Ordered) -> Option<moq_net::group::Consumer> {
	timeout(Duration::from_secs(10), reader.next_group())
		.await
		.expect("a group arrives")
		.unwrap()
}

/// The next group's start, without waiting for it to end.
async fn sequence(reader: &mut track::Ordered) -> Option<u64> {
	group(reader).await.map(|group| group.start)
}

/// The next group and every frame in it, once the group ends.
async fn next(reader: &mut track::Ordered) -> Option<(u64, Vec<String>)> {
	let mut group = group(reader).await?;
	let mut frames = Vec::new();
	while let Some(frame) = timeout(Duration::from_secs(10), group.read_frame())
		.await
		.expect("the group ends")
		.unwrap()
	{
		frames.push(read(frame.timestamp, frame.payload));
	}
	Some((group.start, frames))
}

fn not_found(result: moq_net::Result<Vec<String>>) {
	assert!(
		matches!(result, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
		"{result:?}"
	);
}

/// Whether the archive serves no track `name`: its lookup finds nothing.
async fn unserved(broadcast: &broadcast::Producer, name: &str) -> bool {
	matches!(
		broadcast.consume().track(name).unwrap().info().await,
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	)
}

/// Run `consumer` just until `read` completes, then hand it back to refresh step by step.
async fn answer<T>(consumer: &mut Consumer<Mock>, read: impl Future<Output = T>) -> T {
	use futures::future::{Either, select};
	match select(std::pin::pin!(read), std::pin::pin!(consumer.serve())).await {
		Either::Left((read, _)) => read,
		Either::Right((run, _)) => panic!("stopped before the read completed: {run:?}"),
	}
}

/// Run `consumer` along `read`, both polled in turn, until it GETs a key containing `key`.
async fn until_get<T: std::fmt::Debug>(
	mock: &Mock,
	mut read: std::pin::Pin<&mut impl Future<Output = T>>,
	mut run: std::pin::Pin<&mut impl Future<Output = Result<()>>>,
	key: &str,
) {
	for _ in 0..100 {
		assert!(futures::poll!(&mut read).is_pending());
		assert!(futures::poll!(&mut run).is_pending());
		if mock.gets().last().is_some_and(|get| get.contains(key)) {
			return;
		}
	}
	panic!("never read {key}");
}

/// Recorded through the real producer, served back with every group, frame, form, and
/// property it had, byte for byte.
#[tokio::test(start_paused = true)]
async fn a_recording_round_trips() {
	let store = Store::new(Mock::memory(), "rec");
	let source = broadcast::Info::new().produce();
	// The source keeps a second: the archive outlives it.
	let timed = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_priority(3)
		.with_max_age(Duration::from_secs(1));
	let video = source.create_track("video", timed).unwrap();
	let log = source
		.create_track("log", track::Info::default().with_priority(9))
		.unwrap();
	let config = crate::producer::Config::default()
		.with_duration(Duration::from_secs(2))
		.with_flush(Duration::from_secs(100));
	let recording = tokio::spawn(crate::Producer::new(store.clone(), source.consume(), config).run());
	while video.subscription().is_none() || log.subscription().is_none() {
		sleep(Duration::from_millis(1)).await;
	}
	for sequence in 0..6 {
		let pts = |index: u64| Timestamp::from_millis(sequence * 10_000 + index).unwrap();
		let payload = |index: u64| Bytes::from(vec![sequence as u8, index as u8, 0xff]);
		let mut group = video
			.append_group(moq_net::frame::Frame::new(pts(0), payload(0)))
			.unwrap();
		for index in 1..3 {
			group
				.write_frame(moq_net::frame::Frame::new(pts(index), payload(index)))
				.unwrap();
		}
		if sequence == 1 {
			group.finish().unwrap();
		} else {
			group.finish_at(pts(250).value()).unwrap();
		}
		sleep(Duration::from_millis(10)).await;
	}
	log.append_group(moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), "a"))
		.unwrap()
		.finish()
		.unwrap();
	sleep(Duration::from_millis(10)).await;
	let _video = video.finish().unwrap();
	let _log = log.finish().unwrap();
	sleep(Duration::from_millis(10)).await;
	source.close();
	recording.await.unwrap().unwrap();

	let (broadcast, _run) = serve(&store).await;
	let served = broadcast.consume().track("video").unwrap();
	let info = served.info().await.unwrap();
	assert_eq!(info.priority, 3);
	assert_eq!(info.timescale, Some(Timescale::MILLI));
	assert_eq!(info.max_age, None);

	let mut reader = subscribe(&broadcast, "video").await;
	for sequence in 0..6 {
		let mut group = reader.next_group().await.unwrap().unwrap();
		assert_eq!(group.start, sequence * 10_000);
		for index in 0..3 {
			let frame = group.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.timestamp.value(), sequence * 10_000 + index);
			assert_eq!(&frame.payload[..], &[sequence as u8, index as u8, 0xff]);
		}
		assert!(group.read_frame().await.unwrap().is_none());
		assert_eq!(group.end(), (sequence != 1).then_some(sequence * 10_000 + 250));
	}
	assert!(reader.next_group().await.unwrap().is_none());
	assert_eq!(reader.finished().await.unwrap(), Position::group(50_001));

	let info = broadcast.consume().track("log").unwrap().info().await.unwrap();
	assert_eq!((info.priority, info.timescale), (9, None));
	assert_eq!(fetch(&broadcast, "log", 0).await.unwrap(), ["a"]);
}

/// An end arriving during a pause closes the live group without another media object.
#[tokio::test(start_paused = true)]
async fn a_late_group_end_replays_live_and_from_history() {
	let store = Store::new(Mock::memory(), "rec");
	let source = broadcast::Info::new().produce();
	let video = source
		.create_track("video", track::Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	let config = crate::producer::Config::default().with_flush(REFRESH);
	let recording = tokio::spawn(crate::Producer::new(store.clone(), source.consume(), config).run());
	while video.subscription().is_none() {
		sleep(Duration::from_millis(1)).await;
	}

	let open = video
		.append_group(moq_net::frame::Frame::new(Timestamp::from_millis(1000).unwrap(), "a"))
		.unwrap();
	sleep(2 * REFRESH).await;
	let (broadcast, _run) = serve(&store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut live = group(&mut reader).await.unwrap();
	assert_eq!(live.read_frame().await.unwrap().unwrap().payload, "a");
	assert_eq!(live.end(), None);

	open.finish_at(1250).unwrap();
	assert!(
		timeout(5 * REFRESH, live.read_frame())
			.await
			.unwrap()
			.unwrap()
			.is_none()
	);
	assert_eq!(live.end(), Some(1250));

	video
		.append_group(moq_net::frame::Frame::new(Timestamp::from_millis(2000).unwrap(), "b"))
		.unwrap()
		.finish()
		.unwrap();
	let _video = video.finish().unwrap();
	source.close();
	recording.await.unwrap().unwrap();

	// A fresh replay starts its live feed at 2000, so the earlier group comes from a fill.
	let (broadcast, _run) = serve(&store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut history = group(&mut reader).await.unwrap();
	assert_eq!(history.start, 1000);
	assert_eq!(history.read_frame().await.unwrap().unwrap().payload, "a");
	assert!(history.read_frame().await.unwrap().is_none());
	assert_eq!(history.end(), Some(1250));
	assert_eq!(sequence(&mut reader).await, Some(2000));

	// A seek inside the pause skips the group whose presentation already ended.
	let (broadcast, _run) = serve(&store).await;
	assert_eq!(read_range(&broadcast, "video", from(1500)).await, [2000]);
}

/// Indexing the newest group before applying a refresh must not let a fetch close it early.
#[tokio::test(start_paused = true)]
async fn a_fetch_during_refresh_waits_for_the_live_groups_end() {
	let archive = Archive::new();
	for name in ["a", "b"] {
		archive.track(name, 0, true).await;
		archive.object(name, 0, vec![timed(0, 0..1)]).await;
	}
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_refresh(REFRESH);
	let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), config)
		.await
		.unwrap();
	let mut names = consumer.tracks.keys();
	let video = names.next().unwrap().clone();
	let another = names.next().unwrap().clone();
	let _run = tokio::spawn(consumer.run());
	let _reader = follow(&broadcast, &another).await;

	archive.object(&video, 0, vec![timed(1, 0..1)]).await;
	archive.object(&another, 0, vec![timed(1, 0..1)]).await;
	let first = layout::Start { group: 1000, frame: 0 }.name().unwrap();
	let blocked = format!("rec/{another}/{first}");
	let mock = archive.store.inner();
	let gate = mock.stall_gets(&blocked);
	sleep(2 * REFRESH).await;
	assert!(
		mock.gets().contains(&blocked),
		"the refresh is loading the second track"
	);

	let track = broadcast.consume().track(&video).unwrap();
	let fetched = tokio::spawn(async move { track.fetch_group(1000, None).await });
	sleep(REFRESH).await;
	assert!(!fetched.is_finished(), "the live group has yet to be fed");
	gate.add_permits(1);

	let mut fetched = timeout(3 * REFRESH, fetched).await.unwrap().unwrap().unwrap();
	assert_eq!(fetched.read_frame().await.unwrap().unwrap().timestamp.value(), 1000);
	assert_eq!(fetched.end(), None);
	archive
		.object(
			&video,
			1,
			vec![Entry {
				sequence: 1000,
				frames: Vec::new(),
				end: Some(1250),
			}],
		)
		.await;
	assert!(
		timeout(3 * REFRESH, fetched.read_frame())
			.await
			.unwrap()
			.unwrap()
			.is_none()
	);
	assert_eq!(fetched.end(), Some(1250));
}

/// A late fetch can recover frames the open live group has shed before an end arrives.
#[tokio::test(start_paused = true)]
async fn a_fetch_fills_the_shed_head_of_an_open_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	let payload = Bytes::from(vec![42; 9 * 1024 * 1024]);
	for index in 0..5 {
		let mut entry = timed(1, index..index + 1);
		entry.frames[0].payload = payload.clone();
		archive.object("video", index, vec![entry]).await;
	}

	// No room for what a reader took, so a later fetch of the head asks the archive rather
	// than riding a copy that still holds it.
	let mut info = broadcast::Info::new();
	info.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(0));
	let broadcast = info.produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	let track = broadcast.consume().track("video").unwrap();
	let mut fetched = timeout(3 * REFRESH, track.fetch_group(1000, None))
		.await
		.expect("the stored head is available before the group ends")
		.unwrap();
	for index in 0..5 {
		let frame = timeout(3 * REFRESH, fetched.read_frame())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.timestamp.value(), 1000 + index);
		assert_eq!(frame.payload.len(), payload.len());
	}
	assert_eq!(fetched.end(), None);

	// A later fill learns that retention removed the head. It reconciles the index without
	// disturbing the reader that already has those frames.
	archive.prune("video", 1000).await;
	let mut missing = track.fetch_group(1000, None).await.unwrap();
	let missing = timeout(3 * REFRESH, missing.read_frame()).await.unwrap();
	assert!(missing.is_err());
	assert_eq!(indexes["video"].lock().unwrap().len(), 4);

	archive.object("video", 5, vec![timed(1, 5..6)]).await;
	let frame = timeout(3 * REFRESH, fetched.read_frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(frame.timestamp.value(), 1005);
	archive
		.object(
			"video",
			6,
			vec![Entry {
				sequence: 1000,
				frames: Vec::new(),
				end: Some(1250),
			}],
		)
		.await;
	assert!(
		timeout(3 * REFRESH, fetched.read_frame())
			.await
			.unwrap()
			.unwrap()
			.is_none()
	);
	assert_eq!(fetched.end(), Some(1250));
}

/// History older than the source's max age relative to the newest group is still served.
#[tokio::test(start_paused = true)]
async fn history_older_than_any_max_age_is_served() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..2)]).await;
	// Hours of media later.
	archive.object("video", 0, vec![frames(true, 10_000, 0..2)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(fetch(&broadcast, "video", 0).await.unwrap(), expected(true, 0, 0..2));
	let mut reader = subscribe(&broadcast, "video").await;
	assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..2)));
}

/// One GET serves every group of an object, and a group split across objects is served whole.
#[tokio::test(start_paused = true)]
async fn groups_come_from_cached_objects_and_span_them() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive
		.object(
			"video",
			0,
			vec![frames(true, 0, 0..2), frames(true, 1, 0..2), frames(true, 2, 0..3)],
		)
		.await;
	archive.object("video", 3, vec![frames(true, 2, 3..5)]).await;
	archive.object("video", 0, vec![frames(true, 3, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mock = archive.store.inner().clone();
	// The first read of the track also reads its newest group.
	let mut live = follow(&broadcast, "video").await;
	assert_eq!(sequence(&mut live).await, Some(3));
	mock.take();
	assert_eq!(fetch(&broadcast, "video", 0).await.unwrap(), expected(true, 0, 0..2));
	assert_eq!(fetch(&broadcast, "video", 1).await.unwrap(), expected(true, 1, 0..2));
	assert_eq!(mock.gets().len(), 1, "both groups come from one object");

	assert_eq!(fetch(&broadcast, "video", 2).await.unwrap(), expected(true, 2, 0..5));
}

/// A stored group whose timestamps decrease, recorded before groups refused it, is refused
/// with `TimestampMismatch`, live and fetched alike, while the track goes on to its end.
#[tokio::test(start_paused = true)]
async fn a_decreasing_stored_group_is_refused() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	// Stamped in decode order with presentation times, as a `legacy` B-frame track was.
	let stored = |start: u64| Entry {
		sequence: start,
		end: None,
		frames: [(0, "a"), (2000, "b"), (1000, "c"), (3000, "d")]
			.map(|(pts, payload)| Frame {
				timestamp: Some(start + pts),
				payload: Bytes::from_static(payload.as_bytes()),
			})
			.into(),
	};
	// Group 0 is filled on request; group 4000, the newest, is the live feed's.
	archive.object("video", 0, vec![stored(0), stored(4000)]).await;
	archive.end("video", End::Finish(At { group: 4001, frame: 0 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	let fetched = fetch(&broadcast, "video", 0).await;
	assert!(refused(&fetched), "{fetched:?}");

	// The live feed gives up its copy of group 4000 for now, so a fill asked for it again
	// refuses it too, and a subscription moves past both to the track's end.
	let fetched = fetch(&broadcast, "video", 4000).await;
	assert!(refused(&fetched), "{fetched:?}");
	let mut reader = subscribe(&broadcast, "video").await;
	assert!(next(&mut reader).await.is_none());
	assert_eq!(reader.finished().await.unwrap(), Position::group(4001));
}

/// A live group whose head was pruned has no frame 0 to create it from, so it reads as gone.
#[tokio::test(start_paused = true)]
async fn a_live_group_with_a_pruned_head_is_dropped() {
	for timed in [true, false] {
		let archive = Archive::new();
		archive.track("video", 0, timed).await;
		archive.object("video", 2, vec![frames(timed, 5, 2..4)]).await;
		archive.object("video", 0, vec![frames(timed, 6, 0..2)]).await;
		archive.end("video", End::Finish(At { group: 7, frame: 0 })).await;
		archive.complete().await;

		// A group is created from its frame 0, so one without it reads as missing and the reader
		// moves on past it.
		let (broadcast, _run) = serve(&archive.store).await;
		let mut reader = subscribe(&broadcast, "video").await;
		assert_eq!(
			next(&mut reader).await,
			Some((6, expected(timed, 6, 0..2))),
			"timed {timed}"
		);
		assert!(next(&mut reader).await.is_none(), "timed {timed}");
		assert_eq!(reader.finished().await.unwrap(), Position::group(7));
	}
}

/// Whether a read failed because its group's timestamps decrease.
fn refused(result: &moq_net::Result<Vec<String>>) -> bool {
	matches!(
		result,
		Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))
	)
}

/// A group every reader narrowed past stops its GET, so the groups the fill still owes are read
/// rather than waiting behind it.
#[tokio::test(start_paused = true)]
async fn a_narrowed_read_skips_the_group_it_left() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	for sequence in 0..4 {
		archive.object("video", 0, vec![timed(sequence, 0..1)]).await;
	}

	let (broadcast, _run) = serve(&archive.store).await;
	let mut live = follow(&broadcast, "video").await;
	assert_eq!(sequence(&mut live).await, Some(3000));
	let mock = archive.store.inner().clone();
	mock.take();
	let gate = mock.stall_gets("rec/video/");
	let ascending = |start| Subscription::default().with_ranges([from(start).with_order(Order::Ascending)]);
	let mut subscriber = broadcast
		.consume()
		.track("video")
		.unwrap()
		.subscribe(ascending(0))
		.await
		.unwrap();
	let waiter = kio::Waiter::noop();
	let _ = subscriber.poll_recv_group(&waiter);
	assert!(object_read(&mock, 0).await, "group 0 is read from its object");

	subscriber.update(ascending(1_000)).unwrap();
	let _ = subscriber.poll_recv_group(&waiter);
	assert!(
		object_read(&mock, 1_000).await,
		"group 1000 waited behind group 0, which nobody reads"
	);
	gate.add_permits(16);
}

/// Whether the video object starting at `sequence` is requested once the runtime settles.
/// Bounded by yields rather than time, so the paused clock stays put.
async fn object_read(mock: &Mock, sequence: u64) -> bool {
	let prefix = format!("rec/video/{sequence:019}-");
	for _ in 0..1000 {
		if mock.gets().iter().any(|get| get.starts_with(&prefix)) {
			return true;
		}
		tokio::task::yield_now().await;
	}
	false
}

#[tokio::test(start_paused = true)]
async fn a_gap_reads_as_dropped() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive
		.object("video", 0, vec![frames(true, 0, 0..1), frames(true, 2, 0..1)])
		.await;
	archive.object("video", 0, vec![frames(true, 5, 0..1)]).await;
	archive.object("video", 0, vec![frames(true, 6, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	// Inside an object, and between two.
	not_found(fetch(&broadcast, "video", 1).await);
	not_found(fetch(&broadcast, "video", 3).await);
	not_found(fetch(&broadcast, "video", 4).await);

	let mut reader = subscribe(&broadcast, "video").await;
	for expected in [0, 2, 5, 6] {
		assert_eq!(sequence(&mut reader).await, Some(expected));
	}
}

/// A pruned start answers with what remains: the groups below it, and a group's pruned head,
/// read as dropped.
#[tokio::test(start_paused = true)]
async fn a_pruned_start_reads_as_dropped() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive
		.object("video", 2, vec![frames(true, 5, 2..4), frames(true, 6, 0..2)])
		.await;
	archive.object("video", 0, vec![frames(true, 7, 0..2)]).await;
	archive.object("video", 0, vec![frames(true, 8, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	not_found(fetch(&broadcast, "video", 0).await);
	not_found(fetch(&broadcast, "video", 4).await);
	not_found(fetch(&broadcast, "video", 5).await);
	assert_eq!(fetch(&broadcast, "video", 6).await.unwrap(), expected(true, 6, 0..2));

	// An object pruned after it was listed reads as dropped too, though a store scoped to a
	// prefix refuses its GET rather than reporting it missing.
	archive.store.inner().deny_missing();
	archive.prune("video", 7).await;
	not_found(fetch(&broadcast, "video", 7).await);
}

/// A GET that fails while the store still lists the object refuses its group only for now, so
/// a later read asks again once the store recovers. The object stays indexed, found by one
/// listing from the indexed object before it rather than a listing of the whole track, or of
/// its key as a prefix, which some stores list as a directory.
#[tokio::test(start_paused = true)]
async fn a_failed_get_refuses_its_group_for_now() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;
	archive.object("video", 0, vec![frames(true, 1, 0..2)]).await;
	archive.object("video", 0, vec![frames(true, 2, 0..1)]).await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	let mock = archive.store.inner().clone();
	mock.fail_gets("rec/video/0000000000000000001-");
	mock.take();
	let err = fetch(&broadcast, "video", 1).await.unwrap_err();
	assert!(
		!matches!(err, moq_net::Error::Stream(moq_net::StreamError::NotFound)),
		"{err}"
	);
	assert_eq!(indexes["video"].lock().unwrap().len(), 3, "the object stays indexed");
	let listings: Vec<_> = mock
		.take()
		.into_iter()
		.filter_map(|op| match op {
			crate::mock::Op::List { prefix, offset } => Some((prefix, offset.unwrap_or_default())),
			_ => None,
		})
		.collect();
	assert_eq!(
		listings,
		[(
			"rec/video".to_string(),
			"rec/video/0000000000000000000-0000000000000000000".to_string()
		)],
		"one listing from the object before it"
	);

	mock.heal_gets();
	assert_eq!(fetch(&broadcast, "video", 1).await.unwrap(), expected(true, 1, 0..2));
}

/// An object of a finished recording that can't be read is asked for once, however many keys it
/// covers, each a timestamp, and once more for the skips it records of the hole below it. The read
/// hands over every other group, whose starts and ends bound the span
/// missing, then fails rather than ending as if it were whole.
#[tokio::test(start_paused = true)]
async fn an_unreadable_object_is_not_read_per_key() {
	for v3 in [false, true] {
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		for pair in [[0, 1], [2, 3], [4, 5], [6, 7], [8, 9]] {
			let entries = pair.map(|sequence| Entry {
				end: Some(sequence * 1_000 + 900),
				..timed(sequence, 0..3)
			});
			let skips = v3.then(Vec::new);
			archive.store_object("video", 0, entries.into(), skips).await;
		}
		let bad = "rec/video/0000000000000004000-0000000000000000000";
		archive.store.inner().fail_gets(bad);

		let config = Config::default().with_finished(true);
		let consumer = async || {
			let broadcast = broadcast::Info::new().produce();
			let served = open(&archive.store, &broadcast, config.clone()).await;
			archive.store.inner().take();
			(broadcast, served)
		};
		let all = || Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
		let found = [0, 1, 2, 3, 6, 7, 8, 9].map(|sequence| (sequence * 1_000, Some(sequence * 1_000 + 900)));
		let gets = || {
			let gets = archive.store.inner().gets();
			gets.iter().filter(|path| *path == bad).count()
		};

		let (broadcast, _served) = consumer().await;
		let track = broadcast.consume().track("video").unwrap();
		let mut reader = track.subscribe(all()).await.unwrap().ordered();
		let mut groups = Vec::new();
		let err = loop {
			match timeout(5 * REFRESH, reader.next_group()).await.expect("answered") {
				Ok(Some(mut group)) => {
					while group.read_frame().await.unwrap().is_some() {}
					groups.push((group.start, group.end()));
				}
				Ok(None) => panic!("a clean end hides the loss"),
				Err(err) => break err,
			}
		};
		assert!(
			matches!(err, moq_net::Error::Stream(moq_net::StreamError::Internal)),
			"{err}"
		);
		assert_eq!(groups, found, "v3 {v3}");
		assert_eq!(gets(), 1 + usize::from(v3), "v3 {v3}");

		let (broadcast, _served) = consumer().await;
		let track = broadcast.consume().meta("video").unwrap();
		let mut reader = track.subscribe(all()).await.unwrap().ordered();
		let mut groups = Vec::new();
		let err = loop {
			match timeout(5 * REFRESH, reader.next_group()).await.expect("answered") {
				Ok(Some(mut group)) => {
					group.finished().await.unwrap();
					groups.push((group.start, group.end()));
				}
				Ok(None) => panic!("a clean end hides the loss"),
				Err(err) => break err,
			}
		};
		assert!(
			matches!(err, moq_net::Error::Stream(moq_net::StreamError::Internal)),
			"{err}"
		);
		assert_eq!(groups, found, "v3 {v3} metadata");
		assert_eq!(gets(), 1 + usize::from(v3), "v3 {v3} metadata");
	}
}

/// A track whose newest object can't be read when a reader picks it ends that reader alone: the
/// others keep reading, and a later reader gets the track once the store recovers.
#[tokio::test(start_paused = true)]
async fn a_track_that_cannot_start_ends_its_readers_alone() {
	for finished in [false, true] {
		let archive = Archive::new();
		for track in ["360p", "1080p"] {
			archive.track(track, 0, true).await;
			for sequence in 0..3 {
				archive.object(track, 0, vec![frames(true, sequence, 0..2)]).await;
			}
			if finished {
				archive.end(track, End::Finish(At { group: 3, frame: 0 })).await;
			}
		}
		let mock = archive.store.inner();
		let broadcast = broadcast::Info::new().produce();
		let config = Config::default().with_finished(finished);
		let (_, run) = open(&archive.store, &broadcast, config).await;
		let all = || Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
		let track = |name: &str| broadcast.consume().track(name).unwrap();
		let mut watching = track("360p").subscribe(all()).await.unwrap().ordered();
		assert_eq!(next(&mut watching).await, Some((0, expected(true, 0, 0..2))));

		mock.fail_gets("rec/1080p/0000000000000000002-");
		let mut refused = track("1080p").subscribe(all()).await.unwrap().ordered();
		// Nothing newer is coming, so a finished one still serves what it can read.
		if finished {
			for sequence in 0..2 {
				assert_eq!(
					next(&mut refused).await,
					Some((sequence, expected(true, sequence, 0..2)))
				);
			}
		}
		let read = timeout(5 * REFRESH, refused.next_group()).await.expect("answered");
		assert!(read.is_err(), "finished {finished}");
		assert_eq!(next(&mut watching).await, Some((1, expected(true, 1, 0..2))));
		assert!(!run.is_finished());

		mock.heal_gets();
		let mut retried = track("1080p").subscribe(all()).await.unwrap().ordered();
		// A growing archive leaves its newest group open.
		for sequence in 0..2 {
			let group = Some((sequence, expected(true, sequence, 0..2)));
			assert_eq!(next(&mut retried).await, group, "finished {finished}");
		}
	}
}

/// A growing archive is followed through each track's own cursor, a key sorting before
/// another track's cursor included, and a track added mid-recording joins.
#[tokio::test(start_paused = true)]
async fn a_growing_archive_is_followed() {
	let archive = Archive::new();
	archive.track("a", 0, true).await;
	archive.track("b", 0, true).await;
	archive.object("a", 0, vec![frames(true, 0, 0..1)]).await;
	archive.object("b", 0, vec![frames(true, 50, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut a = subscribe(&broadcast, "a").await;
	let mut b = subscribe(&broadcast, "b").await;
	assert_eq!(sequence(&mut b).await, Some(50));

	// `a/1-...` sorts before `b/50-...`: one prefix-wide cursor would skip it.
	archive.object("a", 0, vec![frames(true, 1, 0..2)]).await;
	archive.object("b", 0, vec![frames(true, 51, 0..1)]).await;
	// A new object continuing the open group 51.
	archive
		.object("b", 1, vec![frames(true, 51, 1..2), frames(true, 52, 0..1)])
		.await;
	assert_eq!(next(&mut a).await.unwrap(), (0, expected(true, 0, 0..1)));
	assert_eq!(sequence(&mut a).await, Some(1));
	assert_eq!(next(&mut b).await.unwrap(), (51, expected(true, 51, 0..2)));

	assert!(unserved(&broadcast, "c").await);
	archive.track("c", 0, false).await;
	archive.object("c", 0, vec![frames(false, 0, 0..1)]).await;
	sleep(2 * REFRESH).await;
	let mut c = subscribe(&broadcast, "c").await;
	archive.object("c", 0, vec![frames(false, 1, 0..1)]).await;
	assert_eq!(next(&mut c).await.unwrap(), (0, expected(false, 0, 0..1)));
}

/// A fetch past the newest group a growing archive stored waits for the recording to reach it
/// rather than finding it not found. One the recording passes over, or ends before, is then not
/// found.
#[tokio::test(start_paused = true)]
async fn a_fetch_past_a_growing_archive_waits_for_its_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let fetching = |sequence| {
		let broadcast = broadcast.clone();
		tokio::spawn(async move { fetch(&broadcast, "video", sequence).await })
	};
	let (next, passed, ended) = (fetching(1), fetching(2), fetching(4));
	sleep(3 * REFRESH).await;
	assert!(
		!next.is_finished() && !passed.is_finished() && !ended.is_finished(),
		"each waits for the recording"
	);

	// Group 3 closes group 1, and the recording never stored group 2.
	archive.object("video", 0, vec![frames(true, 1, 0..2)]).await;
	archive.object("video", 0, vec![frames(true, 3, 0..1)]).await;
	assert_eq!(next.await.unwrap().unwrap(), expected(true, 1, 0..2));
	assert!(matches!(
		passed.await.unwrap(),
		Err(moq_net::Error::Stream(moq_net::StreamError::Skip))
	));
	sleep(3 * REFRESH).await;
	assert!(!ended.is_finished(), "group 4 still waits for the recording");

	// The recording ends past group 4 without storing it.
	archive.end("video", End::Finish(At { group: 6, frame: 0 })).await;
	archive.complete().await;
	assert!(matches!(
		ended.await.unwrap(),
		Err(moq_net::Error::Stream(moq_net::StreamError::Skip))
	));
}

/// Retention pruning a growing archive's newest object before the reader lists again leaves a
/// fetch past it waiting for the recording, rather than reading the pruned object as the
/// group's absence.
#[tokio::test(start_paused = true)]
async fn a_fetch_past_a_pruned_newest_object_waits_for_its_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let broadcast = broadcast::Info::new().produce();
	let (_indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	archive.prune("video", 0).await;
	let fetching = {
		let broadcast = broadcast.clone();
		tokio::spawn(async move { fetch(&broadcast, "video", 1).await })
	};
	sleep(3 * REFRESH).await;
	assert!(!fetching.is_finished(), "group 1 waits for the recording");

	// Group 2 closes group 1.
	archive.object("video", 0, vec![frames(true, 1, 0..1)]).await;
	archive.object("video", 0, vec![frames(true, 2, 0..1)]).await;
	assert_eq!(fetching.await.unwrap().unwrap(), expected(true, 1, 0..1));
}

/// Without markers, an archive whose producer stopped stays live.
#[tokio::test(start_paused = true)]
async fn an_archive_without_markers_stays_open() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive
		.object("video", 0, vec![frames(true, 0, 0..1), frames(true, 1, 0..1)])
		.await;
	// A track `end` alone is not final: the broadcast never wrote `.end`.
	archive.end("video", End::Finish(At { group: 2, frame: 0 })).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..1)));
	let mut group = reader.next_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
	let track = broadcast.consume().track("video").unwrap();
	let mut fetched = track.fetch_group(group.start, None).await.unwrap();
	assert!(fetched.read_frame().await.unwrap().is_some());
	assert!(
		timeout(30 * REFRESH, group.read_frame()).await.is_err(),
		"the newest group stays open"
	);
	assert!(
		timeout(30 * REFRESH, fetched.read_frame()).await.is_err(),
		"a fetch also follows the open group"
	);
}

/// Closing the broadcast ends a followed archive and the tracks it still served live, the open
/// newest group included, as unroutable: a reader looks for another route.
#[tokio::test(start_paused = true)]
async fn closing_the_broadcast_ends_the_live_tracks_as_unroutable() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let (broadcast, run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut group = reader.next_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());

	broadcast.close();
	run.await.unwrap().unwrap();
	let err = group.read_frame().await.unwrap_err();
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
		"{err}"
	);
}

/// A continuation that skips frames of the open group fails the replay, and the open group ends
/// short with the track, unroutable once the replay closed its broadcast.
#[tokio::test(start_paused = true)]
async fn a_gapped_continuation_drops_the_open_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let (broadcast, run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut group = reader.next_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());

	// Frame 1 of group 0 is missing.
	archive.object("video", 2, vec![frames(true, 0, 2..3)]).await;
	assert!(matches!(run.await.unwrap(), Err(Error::Sequence)));
	let err = group.read_frame().await.unwrap_err();
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
		"{err}"
	);
}

/// A store failure ends the replay, closes the broadcast, then drops every served track, the
/// open newest group included: a reader looks for another route.
#[tokio::test(start_paused = true)]
async fn a_store_failure_drops_the_served_tracks() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let (broadcast, run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut group = reader.next_group().await.unwrap().unwrap();
	assert!(group.read_frame().await.unwrap().is_some());

	archive.store.inner().fail_lists();
	assert!(run.await.unwrap().is_err());
	let err = group.read_frame().await.unwrap_err();
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
		"{err}"
	);
	let Err(err) = reader.next_group().await else {
		panic!("the track is dropped");
	};
	assert!(
		matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
		"{err}"
	);
}

/// A completed archive ends each track at its recorded end, mid-group included (even when the
/// last group lost its frame 0 and is dropped), and a track with none just past its newest
/// stored group.
#[tokio::test(start_paused = true)]
async fn a_completed_archive_ends_as_recorded() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.track("audio", 0, true).await;
	archive.track("dropped", 0, true).await;
	archive.track("tail", 0, true).await;
	archive.track("headless", 0, true).await;
	archive
		.object("video", 0, vec![frames(true, 0, 0..2), frames(true, 1, 0..2)])
		.await;
	archive
		.object("audio", 0, vec![frames(true, 0, 0..2), frames(true, 1, 0..2)])
		.await;
	archive
		.object("dropped", 0, vec![frames(true, 0, 0..1), frames(true, 1, 0..1)])
		.await;
	archive.end("video", End::Finish(At { group: 2, frame: 0 })).await;
	archive.end("audio", End::Finish(At { group: 1, frame: 2 })).await;
	// Empty groups store no object, only the end past them.
	archive.object("tail", 0, vec![frames(true, 0, 0..1)]).await;
	archive.end("tail", End::Finish(At { group: 4, frame: 0 })).await;
	// The last group's head was pruned, so replay drops it, then ends inside it as recorded.
	archive.object("headless", 0, vec![frames(true, 0, 0..1)]).await;
	archive.object("headless", 2, vec![frames(true, 1, 2..4)]).await;
	archive.end("headless", End::Finish(At { group: 1, frame: 4 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	for (track, end) in [("video", Position::group(2)), ("audio", Position::new(1, 2))] {
		let mut reader = subscribe(&broadcast, track).await;
		assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..2)));
		assert_eq!(next(&mut reader).await.unwrap(), (1, expected(true, 1, 0..2)));
		assert!(next(&mut reader).await.is_none());
		assert_eq!(reader.finished().await.unwrap(), end, "{track}");
	}

	// A track that never recorded its end replays every stored group, then ends cleanly just past
	// the newest.
	let mut reader = subscribe(&broadcast, "dropped").await;
	assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..1)));
	assert_eq!(next(&mut reader).await.unwrap(), (1, expected(true, 1, 0..1)));
	assert!(next(&mut reader).await.is_none());
	assert_eq!(reader.finished().await.unwrap(), Position::group(2));
	assert_eq!(read_range(&broadcast, "dropped", from(0)).await, [0, 1]);
	assert_eq!(fetch(&broadcast, "dropped", 0).await.unwrap(), expected(true, 0, 0..1));

	// The sequences the archive holds nothing for are skipped, and the end settles over them.
	let mut reader = subscribe(&broadcast, "tail").await;
	assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..1)));
	assert!(next(&mut reader).await.is_none());
	assert_eq!(reader.finished().await.unwrap(), Position::group(4));

	let mut reader = subscribe(&broadcast, "headless").await;
	assert_eq!(reader.finished().await.unwrap(), Position::new(1, 4));
	assert_eq!(fetch(&broadcast, "headless", 0).await.unwrap(), expected(true, 0, 0..1));
}

/// A completed archive's track that stopped without finishing stays listed while its replay
/// serves it, so a late recorder re-exporting the broadcast still finds it.
#[tokio::test(start_paused = true)]
async fn an_unfinished_track_stays_listed() {
	let archive = Archive::new();
	for track in ["video", "dropped"] {
		archive.track(track, 0, true).await;
		archive.object(track, 0, vec![frames(true, 0, 0..1)]).await;
	}
	archive.end("video", End::Finish(At { group: 1, frame: 0 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut tracks = broadcast.consume().tracks().unwrap();
	let mut listed = Vec::new();
	loop {
		match tracks.next().await.unwrap().unwrap() {
			broadcast::TracksEvent::Added { name, .. } => listed.push(name.to_string()),
			broadcast::TracksEvent::Synced => break,
			_ => panic!("only additions before the listing syncs"),
		}
	}
	listed.sort();
	assert_eq!(listed, ["dropped", "video"]);
	sleep(2 * REFRESH).await;
	assert!(
		tracks.next().now_or_never().is_none(),
		"nothing leaves while replay serves it"
	);
}

/// A track without a recorded end stays live while the archive grows, and ends past its newest
/// stored group only once the archive completes.
#[tokio::test(start_paused = true)]
async fn an_unended_track_ends_only_once_the_archive_completes() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	assert_eq!(group(&mut reader).await.unwrap().start, 0);
	assert!(
		timeout(10 * REFRESH, reader.next_group()).await.is_err(),
		"still growing"
	);
	archive.object("video", 0, vec![frames(true, 1, 0..1)]).await;
	assert_eq!(group(&mut reader).await.unwrap().start, 1);
	assert!(
		timeout(10 * REFRESH, reader.next_group()).await.is_err(),
		"still growing"
	);

	archive.complete().await;
	assert!(next(&mut reader).await.is_none());
	assert_eq!(reader.finished().await.unwrap(), Position::group(2));
}

/// Markers written while the consumer follows end the tracks then.
#[tokio::test(start_paused = true)]
async fn markers_end_a_followed_archive() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..2)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	archive.object("video", 2, vec![frames(true, 0, 2..3)]).await;
	archive.end("video", End::Finish(At { group: 1, frame: 0 })).await;
	archive.complete().await;
	assert_eq!(next(&mut reader).await.unwrap(), (0, expected(true, 0, 0..3)));
	assert!(next(&mut reader).await.is_none());
}

fn assert_read_only(mock: &Mock) {
	assert!(mock.take().iter().all(|op| !matches!(op, Op::Put(_) | Op::Delete(_))));
}

#[tokio::test(start_paused = true)]
async fn external_finish_opens_a_read_only_archive() {
	let archive = Archive::new();
	archive.track("video", 0, false).await;
	archive.object("video", 0, vec![frames(false, 0, 0..1)]).await;
	archive.object("video", 0, vec![frames(false, 1, 0..2)]).await;
	let mock = archive.store.inner().fork();
	mock.fail_puts("").fail_deletes("");
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_finished(true);
	let consumer = Consumer::open(Store::new(mock.clone(), "rec"), broadcast.clone(), config)
		.await
		.unwrap();
	let _run = tokio::spawn(consumer.run());
	let mut reader = subscribe(&broadcast, "video").await;
	for (seq, count) in [(0, 1), (1, 2)] {
		assert_eq!(next(&mut reader).await, Some((seq, expected(false, seq, 0..count))));
	}
	assert!(next(&mut reader).await.is_none());
	assert_read_only(&mock);
	sleep(2 * REFRESH).await;
	assert!(mock.take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn external_finish_relists_after_an_in_flight_refresh() {
	let archive = Archive::new();
	archive.track("video", 0, false).await;
	archive.object("video", 0, vec![frames(false, 0, 0..1)]).await;
	let mock = archive.store.inner().fork();
	mock.fail_puts("").fail_deletes("");
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_refresh(20 * REFRESH);
	let consumer = Consumer::open(Store::new(mock.clone(), "rec"), broadcast.clone(), config)
		.await
		.unwrap();
	let finish = consumer.finisher();
	let _run = tokio::spawn(consumer.run());
	let mut reader = subscribe(&broadcast, "video").await;
	let mut first = group(&mut reader).await.unwrap();
	assert!(first.read_frame().await.unwrap().is_some());

	// The listing has advanced the index through group 1, but its GET hasn't returned.
	archive.object("video", 0, vec![frames(false, 1, 0..1)]).await;
	let key = format!("rec/video/{:019}-", 1);
	let gate = mock.stall_gets(&key);
	sleep(21 * REFRESH).await;
	assert!(mock.gets().iter().any(|get| get.starts_with(&key)));
	archive.object("video", 0, vec![frames(false, 2, 0..1)]).await;
	finish.finish();
	gate.add_permits(1);

	assert!(first.read_frame().await.unwrap().is_none());
	for seq in 1..=2 {
		assert_eq!(next(&mut reader).await, Some((seq, expected(false, seq, 0..1))));
	}
	assert!(next(&mut reader).await.is_none());
	let mut late = subscribe(&broadcast, "video").await;
	for seq in 0..=2 {
		assert_eq!(next(&mut late).await, Some((seq, expected(false, seq, 0..1))));
	}
	assert!(next(&mut late).await.is_none());
	assert_read_only(&mock);
	sleep(21 * REFRESH).await;
	assert!(mock.take().is_empty());
}

/// A track removed and re-added under its name replays both runs in sequence.
#[tokio::test(start_paused = true)]
async fn a_re_added_track_replays_both_runs() {
	let store = Store::new(Mock::memory(), "rec");
	let source = broadcast::Info::new().produce();
	// Each run is written before the recorder reads it, so superseded groups must stay fresh.
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(None);
	let config = crate::producer::Config::default().with_flush(Duration::from_secs(1));
	let recording = tokio::spawn(crate::Producer::new(store.clone(), source.consume(), config).run());

	for (run, sequences) in [(0, 0..2), (1, 2..4)] {
		let track = source.create_track("video", info.clone()).unwrap();
		while track.subscription().is_none() {
			sleep(Duration::from_millis(1)).await;
		}
		for sequence in sequences {
			let pts = Timestamp::from_millis(sequence * 1000).unwrap();
			track
				.append_group(moq_net::frame::Frame::new(pts, format!("run{run}/{sequence}")))
				.unwrap()
				.finish()
				.unwrap();
		}
		let track = track.finish().unwrap();
		sleep(Duration::from_secs(2)).await;
		drop(track);
		sleep(Duration::from_millis(10)).await;
	}
	source.close();
	recording.await.unwrap().unwrap();

	let (broadcast, _run) = serve(&store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	let mut read = Vec::new();
	while let Some((_, frames)) = next(&mut reader).await {
		read.extend(frames);
	}
	assert_eq!(read, ["0@run0/0", "1000@run0/1", "2000@run1/2", "3000@run1/3"]);
}

#[tokio::test(start_paused = true)]
async fn an_empty_or_unrecognized_prefix_is_refused() {
	let open = |store: Store<Mock>| async move {
		let broadcast = broadcast::Info::new().produce();
		Consumer::open(store, broadcast, Config::default()).await.err()
	};

	let archive = Archive::new();
	assert!(matches!(open(archive.store.clone()).await, Some(Error::NotFound(_))));

	// A key the layout does not name, at the root or under a track.
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.raw("stray", b"x").await;
	assert!(matches!(open(archive.store.clone()).await, Some(Error::Path(_))));

	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.raw("video/segments/0000000000000000000", b"x").await;
	assert!(matches!(open(archive.store.clone()).await, Some(Error::Path(_))));

	// Release's version 1 layout and an older main build's version 4 are refused by version,
	// before any of their keys is read.
	for (info, key, version) in [
		(
			&br#"{"version":1,"priority":0,"timescale":1000}"#[..],
			"video/segments/0000000000000000000",
			1,
		),
		(
			br#"{"version":4,"priority":0,"timescale":1000}"#,
			"video/0000000000000000000-0000000000000000000-0000000000000000000",
			4,
		),
	] {
		let archive = Archive::new();
		archive.raw("video/.info", info).await;
		archive.raw(key, b"x").await;
		assert!(matches!(open(archive.store.clone()).await, Some(Error::Version(v)) if v == version));
	}

	// A directory that is not a canonical track name.
	let archive = Archive::new();
	archive
		.raw("catalog.json/.info", br#"{"version":2,"priority":0}"#)
		.await;
	assert!(matches!(open(archive.store.clone()).await, Some(Error::Track)));
}

/// Object stores promise no listing order.
#[tokio::test(start_paused = true)]
async fn an_unordered_listing_is_sorted() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	for sequence in 0..4 {
		archive.object("video", 0, vec![frames(true, sequence, 0..1)]).await;
	}
	archive.store.inner().unordered();

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "video").await;
	for sequence in 0..3 {
		assert_eq!(
			next(&mut reader).await.unwrap(),
			(sequence, expected(true, sequence, 0..1))
		);
	}
	assert_eq!(super::tests::sequence(&mut reader).await, Some(3));
}

/// Read `range` in order with no age limit: the starts of the groups it delivers before
/// it stops delivering. A range ending before the live edge parks once read, as on any live
/// track.
async fn read_range(broadcast: &broadcast::Producer, track: &str, range: track::Range) -> Vec<u64> {
	let track = broadcast.consume().track(track).unwrap();
	let subscription = Subscription::default().with_ranges([range.with_order(Order::Ascending)]);
	let mut reader = track.subscribe(subscription).await.unwrap().ordered();
	let mut read = Vec::new();
	while let Ok(group) = timeout(5 * REFRESH, reader.next_group()).await {
		match group.unwrap() {
			Some(group) => read.push(group.start),
			None => break,
		}
	}
	read
}

/// A time on a millisecond track.
fn at(millis: u64) -> Option<u64> {
	Some(millis)
}

/// Group `sequence`'s frames `frames` on a timed track, keyed by its first frame's time:
/// `sequence` seconds.
fn timed(sequence: u64, frames: std::ops::Range<u64>) -> Entry {
	let start = sequence * 1000;
	let mut entry = self::frames(true, start, frames.clone());
	for (frame, index) in entry.frames.iter_mut().zip(frames) {
		frame.timestamp = Some(start + index);
	}
	entry
}

/// Groups `sequences` of a timed track, two to an object, each group starting at its
/// sequence in seconds.
async fn stored(archive: &Archive, sequences: impl IntoIterator<Item = u64>) {
	let sequences: Vec<u64> = sequences.into_iter().collect();
	for pair in sequences.chunks(2) {
		let entries = pair.iter().map(|sequence| timed(*sequence, 0..3)).collect();
		archive.object("video", 0, entries).await;
	}
}

/// A time range older than the newest group resolves from the archive's keys, not from
/// the one group its cache holds: the start reaches the group containing it, and the end
/// stops just after the group containing it.
#[tokio::test(start_paused = true)]
async fn a_time_range_resolves_from_the_archive() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, 0..10).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = |start, end| track::Range::from(track::Start::Time(start)).with_end(end);
	assert_eq!(
		read_range(&broadcast, "video", range(4_500, at(6_500))).await,
		[4_000, 5_000, 6_000]
	);
	// A start on the first frame of its group, in the second object of a pair.
	assert_eq!(read_range(&broadcast, "video", range(3_000, at(3_001))).await, [3_000]);
	// An end alone, from the oldest group.
	assert_eq!(read_range(&broadcast, "video", range(0, at(1_200))).await, [0, 1_000]);
	// The cache now holds groups 6 and 9, but not what lies between: still looked up.
	assert_eq!(read_range(&broadcast, "video", range(8_500, at(8_600))).await, [8_000]);

	// A start alone reads on through the live edge.
	let track = broadcast.consume().track("video").unwrap();
	let subscription = Subscription::default().with_ranges([range(7_002, None).with_order(Order::Ascending)]);
	let mut reader = track.subscribe(subscription).await.unwrap().ordered();
	for expected in 7..10 {
		assert_eq!(sequence(&mut reader).await, Some(expected * 1000));
	}
}

/// A time start asked before the archive feeds its first object waits for that object,
/// which may hold the group containing the time, rather than starting past it.
#[tokio::test(start_paused = true)]
async fn a_time_start_before_the_first_object_waits_for_it() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let track = broadcast.consume().track("video").unwrap();
	let subscription = Subscription::default()
		.with_ranges([track::Range::from(track::Start::Time(4_500)).with_order(Order::Ascending)]);
	let mut reader = track.subscribe(subscription).await.unwrap().ordered();
	kio::clock::sleep(2 * REFRESH).await;
	stored(&archive, 0..10).await;
	assert_eq!(
		sequence(&mut reader).await,
		Some(4_000),
		"the group containing the time"
	);
}

/// A time start whose lookup fails at the store, by a failing GET or an object that doesn't
/// decode, fails the subscription with that failure, rather than starting where the groups
/// cached happen to say.
#[tokio::test(start_paused = true)]
async fn a_failed_time_lookup_fails_the_subscription() {
	for malformed in [false, true] {
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		stored(&archive, 0..10).await;

		let (broadcast, _run) = serve(&archive.store).await;
		// The object holding groups 4 and 5.
		let object = "video/0000000000000004000-0000000000000000000";
		match malformed {
			true => archive.raw(object, b"x").await,
			false => drop(archive.store.inner().fail_gets(&format!("rec/{object}"))),
		}
		let track = broadcast.consume().track("video").unwrap();
		let subscription = Subscription::default()
			.with_ranges([track::Range::from(track::Start::Time(4_500)).with_order(Order::Ascending)]);
		let mut reader = track.subscribe(subscription).await.unwrap().ordered();
		let read = timeout(5 * REFRESH, reader.next_group()).await.expect("answered");
		let err = read.map(|group| group.map(|group| group.start)).unwrap_err();
		assert!(
			matches!(err, moq_net::Error::Stream(moq_net::StreamError::Internal)),
			"malformed {malformed}: {err}"
		);
	}
}

/// A completed archive's track ends only once a time range's lookup answers, so the range
/// still reads its history.
#[tokio::test(start_paused = true)]
async fn a_completed_archive_reads_a_time_range() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, 0..6).await;
	archive.end("video", End::Finish(At { group: 6_000, frame: 0 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(2_500));
	assert_eq!(
		read_range(&broadcast, "video", range).await,
		[2_000, 3_000, 4_000, 5_000]
	);
}

// Raw Opus packets and pictures for the Player's test codecs, one second per object.
async fn media(archive: &Archive, name: &str, start: u64) {
	let step = if name == "audio" { 20 } else { 40 };
	let frames = (start..start + 1000)
		.step_by(step)
		.map(|time| Frame {
			timestamp: Some(time),
			payload: if name == "audio" {
				Bytes::from_static(&[0xf8])
			} else {
				Bytes::from(vec![108, 1, u8::from(time == start)])
			},
		})
		.collect();
	let group = Entry {
		sequence: start,
		end: Some(start + 1000),
		frames,
	};
	archive.object(name, 0, vec![group]).await;
}

/// Play a pruned archive across multiple windows on one lite-07 session, with both
/// a stored end and a Finisher triggered by the player's first picture.
#[tokio::test]
#[ignore = "requires Bun; run by just test js-peers"]
async fn dvr_interop() {
	use std::process::Stdio;
	use tokio::io::{AsyncBufReadExt, BufReader};

	for sealed in [true, false] {
		let archive = Archive::new();
		let tracks = ["audio", "video"];
		for name in tracks {
			archive.track(name, 0, true).await;
			for start in (0..6000).step_by(1000) {
				media(&archive, name, start).await;
			}
			for start in [0, 1000, 2000] {
				archive.prune(name, start).await;
			}
			if sealed {
				media(&archive, name, 6000).await;
				archive.end(name, End::Finish(At { group: 6001, frame: 0 })).await;
			}
		}
		if sealed {
			archive.complete().await;
		}
		let origin = moq_tokio::origin::spawn();
		let route = origin
			.route("recording", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let consumer = Consumer::open(archive.store.clone(), route.broadcast().clone(), Config::default())
			.await
			.unwrap();
		let finish = consumer.finisher();
		let _run = tokio::spawn(consumer.run());
		route.announce().unwrap();

		let ws = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap();
		let url = format!("ws://{}", ws.local_addr().unwrap());
		let mut config = moq_tokio::server::Config::default();
		config.listen.version = vec!["moq-lite-07".parse().unwrap()];
		config.websocket = Some(ws);
		let mut server = config.init_streams().unwrap().listen().await.unwrap();
		let player = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
			.join("../../test/interop/watch.ts");
		let mut child = tokio::process::Command::new("bun")
			.arg(player)
			.arg(url)
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		let request = tokio::select! {
			request = server.accept() => request.unwrap(),
			status = child.wait() => panic!("player exited before connecting: {status:?}"),
		};
		let _session = request.with_publisher(&origin).ok().await.unwrap();
		let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
		assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("playing"));
		if !sealed {
			for name in tracks {
				media(&archive, name, 6000).await;
			}
			finish.finish();
		}
		assert!(child.wait().await.unwrap().success());
	}
}

/// A time older than every stored object reaches back to the oldest stored group.
#[tokio::test(start_paused = true)]
async fn a_time_before_the_archive_starts_at_its_oldest_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	// Groups 0 to 2 were pruned.
	stored(&archive, 3..8).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(500)).with_end(at(4_500));
	assert_eq!(read_range(&broadcast, "video", range).await, [3_000, 4_000]);
}

/// A time older than an archive whose oldest object continues a pruned group reaches back to
/// the oldest group stored whole.
#[tokio::test(start_paused = true)]
async fn a_time_before_a_pruned_head_starts_at_the_oldest_whole_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 2, vec![timed(5, 2..4), timed(6, 0..2)]).await;
	archive.object("video", 0, vec![timed(7, 0..2)]).await;
	archive.object("video", 0, vec![timed(8, 0..1)]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(500)).with_end(at(7_500));
	assert_eq!(read_range(&broadcast, "video", range).await, [6_000, 7_000]);
}

/// A time in a gap the archive never stored starts at the group before the gap, the newest
/// starting before it, and the gap reads as missing.
#[tokio::test(start_paused = true)]
async fn a_time_in_a_gap_starts_before_it() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, [0, 1, 2, 3, 6, 7, 8, 9]).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(4_500)).with_end(at(6_500));
	assert_eq!(read_range(&broadcast, "video", range).await, [3_000, 6_000]);
}

/// A continuation's first frame bounds no group start: an object continuing group 0 at a
/// later timestamp than the group at 500 it then starts still holds the group containing a
/// time between the two.
#[tokio::test(start_paused = true)]
async fn a_continuation_does_not_bound_a_group_start() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	let frame = |sequence: u64, index: u64, pts: u64| Frame {
		timestamp: Some(pts),
		payload: Bytes::from(format!("{sequence}/{index}")),
	};
	archive
		.object(
			"video",
			0,
			vec![Entry {
				sequence: 0,
				end: None,
				frames: vec![frame(0, 0, 0)],
			}],
		)
		.await;
	archive
		.object(
			"video",
			1,
			vec![
				Entry {
					sequence: 0,
					end: None,
					frames: vec![frame(0, 1, 1_000)],
				},
				Entry {
					sequence: 500,
					end: None,
					frames: vec![frame(1, 0, 500)],
				},
			],
		)
		.await;
	stored(&archive, 2..4).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(600)).with_end(at(700));
	assert_eq!(read_range(&broadcast, "video", range).await, [500]);
}

/// A group starts at its frame 0, so a stored group whose first frame is elsewhere, as an
/// earlier release's seek recorded one, is refused rather than served under the wrong key.
#[tokio::test(start_paused = true)]
async fn a_group_whose_first_frame_is_not_at_its_key_is_refused() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	let frame = |sequence: u64, pts: u64| Frame {
		timestamp: Some(pts),
		payload: Bytes::from(format!("{sequence}")),
	};
	for (sequence, pts) in [(1_000, 1_000), (2_000, 2_500), (3_000, 3_000)] {
		let entry = Entry {
			sequence,
			end: None,
			frames: vec![frame(sequence, pts)],
		};
		archive.object("video", 0, vec![entry]).await;
	}
	archive.end("video", End::Finish(At { group: 3_001, frame: 0 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(fetch(&broadcast, "video", 1_000).await.unwrap(), ["1000@1000"]);
	assert!(refused(&fetch(&broadcast, "video", 2_000).await));
	assert_eq!(fetch(&broadcast, "video", 3_000).await.unwrap(), ["3000@3000"]);
}

/// A scale-less track's times are bare starts, which the archive looks up by key.
#[tokio::test(start_paused = true)]
async fn a_scale_less_track_looks_up_a_time_by_key() {
	let archive = Archive::new();
	archive.track("log", 0, false).await;
	for sequence in [0, 2, 5, 7] {
		archive.object("log", 0, vec![frames(false, sequence, 0..1)]).await;
	}

	let (broadcast, _run) = serve(&archive.store).await;
	let range = track::Range::from(track::Start::Time(3)).with_end(at(5));
	assert_eq!(read_range(&broadcast, "log", range).await, [2, 5]);
}

/// Serve `store` on `broadcast` with `config`, returning each track's index.
async fn open(
	store: &Store<Mock>,
	broadcast: &broadcast::Producer,
	config: Config,
) -> (HashMap<String, Arc<Mutex<Index>>>, JoinHandle<Result<()>>) {
	let consumer = Consumer::open(store.clone(), broadcast.clone(), config.with_refresh(REFRESH))
		.await
		.unwrap();
	let indexes = consumer
		.tracks
		.iter()
		.map(|(name, track)| (name.clone(), track.index.clone()))
		.collect();
	(indexes, tokio::spawn(consumer.run()))
}

/// A reader attached to a rolling archive indexes about what the store retains, however many
/// retention rotations pass without it reading history.
#[tokio::test(start_paused = true)]
async fn a_rolling_archive_index_tracks_retention() {
	const RETAINED: u64 = 4;
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	for sequence in 0..RETAINED {
		archive.object("video", 0, vec![timed(sequence, 0..1)]).await;
	}

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	let _attached = follow(&broadcast, "video").await;
	let index = &indexes["video"];
	for sequence in RETAINED..RETAINED + 100 {
		archive.object("video", 0, vec![timed(sequence, 0..1)]).await;
		archive.prune("video", timed(sequence - RETAINED, 0..1).sequence).await;
		sleep(REFRESH).await;
		let held = index.lock().unwrap().len();
		// Twice the retained objects, plus the one a refresh adds before it lists them all.
		assert!(
			held <= 2 * RETAINED as usize + 1,
			"{held} objects indexed after {sequence}, {RETAINED} retained"
		);
	}
}

/// A time older than what retention kept reaches the oldest retained group, though the reader
/// still indexes the pruned objects and caches none of them, with one listing rather than a GET
/// per pruned object.
#[tokio::test(start_paused = true)]
async fn a_seek_across_pruned_history_reaches_the_oldest_retained_group() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, 0..10).await;

	let broadcast = broadcast::Info::new().produce();
	let (_indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	// Retention deletes the three oldest objects after the reader listed them.
	for sequence in [0, 2, 4] {
		archive.prune("video", sequence * 1000).await;
	}
	let mock = archive.store.inner().clone();
	mock.take();
	let range = |start| track::Range::from(track::Start::Time(start)).with_end(at(6_500));
	assert_eq!(read_range(&broadcast, "video", range(4_500)).await, [6_000]);
	let pruned = mock
		.gets()
		.into_iter()
		.filter(|get| {
			["0000000000000000000-", "0000000000000002000-", "0000000000000004000-"]
				.iter()
				.any(|key| get.contains(key))
		})
		.count();
	assert_eq!(pruned, 1, "one pruned GET lists the track again");
	assert_eq!(read_range(&broadcast, "video", range(500)).await, [6_000]);
}

/// Retention that replaced everything the reader indexed before it refreshed leaves a seek the
/// newer objects the store holds, which the listing the pruned GET starts adds to the index.
#[tokio::test(start_paused = true)]
async fn a_seek_finds_objects_retention_replaced_the_index_with() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, 0..2).await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	stored(&archive, 2..6).await;
	archive.prune("video", 0).await;
	let mock = archive.store.inner().clone();
	mock.take();

	let track = broadcast.consume().track("video").unwrap();
	let subscription = Subscription::default().with_ranges([from(500).with_order(Order::Ascending)]);
	let mut reader = track.subscribe(subscription).await.unwrap().ordered();
	assert!(sequence(&mut reader).await.is_some());
	// Before any refresh lists after the cursor: yields, not time.
	for _ in 0..1000 {
		if indexes["video"].lock().unwrap().len() == 2 {
			break;
		}
		tokio::task::yield_now().await;
	}
	assert_eq!(
		indexes["video"].lock().unwrap().len(),
		2,
		"both retained objects are indexed"
	);
	assert!(
		!mock
			.take()
			.iter()
			.any(|op| matches!(op, crate::mock::Op::List { offset: Some(offset), .. } if !offset.ends_with(".info"))),
		"no refresh listed after the cursor"
	);
}

/// An object retention deleted after the reader listed it costs a seek one GET, though a store
/// scoped to a prefix refuses it rather than reporting it missing: the listing that confirms it
/// gone never adds it back, so the lookup moves on to what the store serves instead of reading
/// it again.
#[tokio::test(start_paused = true)]
async fn a_seek_reads_a_refused_pruned_object_once() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	stored(&archive, 0..10).await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	let mock = archive.store.inner().clone();
	const PRUNED: &str = "rec/video/0000000000000002000-";
	mock.deny_missing();
	archive.prune("video", 2_000).await;
	// Room for a second read, which a lookup that relisted it back would take and then wait on.
	let gate = mock.stall_gets(PRUNED);
	gate.add_permits(2);
	mock.take();

	let range = track::Range::from(track::Start::Time(2_500)).with_end(at(4_500));
	// The newest group the store serves at or before the time, then the range's end.
	assert_eq!(read_range(&broadcast, "video", range).await, [1_000, 4_000]);
	let pruned = mock.gets().iter().filter(|get| get.contains(PRUNED)).count();
	assert_eq!(pruned, 1, "the pruned object is read once");
	assert_eq!(
		indexes["video"].lock().unwrap().len(),
		4,
		"only the pruned object is dropped"
	);
}

/// Recorded through a real DVR producer while a reader stays attached for many rotations: its
/// index stays about the size of what the store retains, and a seek to the start of time
/// reaches the oldest group the store holds, as a direct listing finds it.
#[tokio::test(start_paused = true)]
async fn a_reader_follows_a_real_dvr_through_its_rotations() {
	let store = Store::new(Mock::memory(), "rec");
	let source = broadcast::Info::new().produce();
	let video = source
		.create_track("video", track::Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	let dvr = crate::producer::Dvr::new(Duration::from_secs(2), Duration::from_secs(1));
	let config = crate::producer::Config::default()
		.with_duration(Duration::from_secs(1))
		.with_flush(Duration::from_secs(100))
		.with_dvr(dvr);
	let _recording = tokio::spawn(crate::Producer::new(store.clone(), source.consume(), config).run());
	while video.subscription().is_none() {
		sleep(Duration::from_millis(1)).await;
	}
	let write = |sequence: u64| {
		let pts = Timestamp::from_millis(sequence * 1000).unwrap();
		video
			.append_group(moq_net::frame::Frame::new(pts, Bytes::from(format!("{sequence}"))))
			.unwrap()
			.finish()
			.unwrap();
	};
	// Each group is its own object, stored once the next one starts.
	for sequence in 0..2 {
		write(sequence);
		sleep(Duration::from_secs(1)).await;
	}

	// Groups nobody reads leave memory a second after their last write, as an origin expires
	// them, so the seek reaches the store.
	let mut info = broadcast::Info::new();
	info.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_expiry(Duration::from_secs(1)));
	let pool = info.pool.clone();
	let broadcast = info.produce();
	let (indexes, _run) = open(&store, &broadcast, Config::default().with_cache(0)).await;
	let _attached = follow(&broadcast, "video").await;
	let index = &indexes["video"];
	let dir = layout::track_dir(store.prefix(), "video").unwrap();
	let mut retained = Vec::new();
	for sequence in 2..300 {
		write(sequence);
		sleep(Duration::from_secs(1)).await;
		pool.poll(kio::clock::now(), &kio::Waiter::noop());

		let listed = index::list(store.inner(), &dir, &dir.clone().join(layout::TRACK_INFO), false)
			.await
			.unwrap();
		retained.push(listed.objects.len());
		// Relisting halves the index back to what the store held at that listing, so the bound
		// follows the most it retained.
		let most = retained.iter().max().unwrap();
		let held = index.lock().unwrap().len();
		assert!(
			held <= 2 * most + 1,
			"{held} objects indexed after {sequence}, at most {most} retained"
		);

		if sequence % 50 == 0 {
			let oldest = listed.objects.first().unwrap().0.0;
			let track = broadcast.consume().track("video").unwrap();
			let subscription = Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
			let mut reader = track.subscribe(subscription).await.unwrap().ordered();
			assert_eq!(
				super::tests::sequence(&mut reader).await,
				Some(oldest),
				"seek after {sequence}"
			);
		}
	}
	// Retention really rotated: the store held a few objects at a time, not all of them.
	assert!(retained.iter().all(|count| *count <= 5), "{retained:?}");
}

/// A consumer decodes v3 media objects, ignores sibling `.skips/` during broadcast discovery,
/// keeps `<track>/` media-only so live refreshes do not re-list skip records, and refuses a
/// foreign `skip-*` key inside `<track>/`.
#[tokio::test(start_paused = true)]
async fn consumer_serves_v3_objects_and_keeps_media_listing_skip_free() {
	let store = Store::new(Mock::memory(), "rec");
	let source = broadcast::Info::new().produce();
	let mut video = source
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	let cfg = crate::producer::Config::default()
		.with_duration(Duration::from_secs(1))
		.with_flush(Duration::from_secs(2))
		.with_version(3);
	let recording = tokio::spawn(crate::Producer::new(store.clone(), source.consume(), cfg).run());
	while video.subscription().is_none() {
		sleep(Duration::from_millis(1)).await;
	}

	let req = video.requests();
	let write = |pts: u64| {
		req.create_group(moq_net::frame::Frame::new(
			Timestamp::from_millis(pts).unwrap(),
			Bytes::from(format!("{pts}")),
		))
		.unwrap()
		.finish()
		.unwrap();
	};
	req.skip_groups(0..1000);
	write(1000);
	req.skip_groups(1001..2000);
	write(2000);
	req.skip_groups(2001..3000);
	video.finish_at(Position::group(3000)).unwrap();
	source.close();
	recording.await.unwrap().unwrap();

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&store, &broadcast, Config::default().with_cache(0)).await;
	assert_eq!(indexes["video"].lock().unwrap().len(), 2);
	assert_eq!(
		read_range(&broadcast, "video", moq_net::track::Range::ALL).await,
		[1000, 2000]
	);
	// Every key the source skipped replays as skipped, through the end.
	let mut reader = subscribe(&broadcast, "video").await;
	let verdicts = verdicts(&mut reader, 0, None).await;
	let skipped: Vec<_> = (0..3000)
		.filter(|key| *key != 1000 && *key != 2000)
		.map(|key| (key, Verdict::Skipped))
		.collect();
	assert_eq!(verdicts, skipped);

	// Skip-only records live under `.skips/<track>/`, so incremental media listing returns zero
	// keys even when many skip records exist.
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![timed(0, 0..1)]).await;
	for seq in 0..20 {
		archive
			.skip_record("video", seq, std::iter::once(seq + 1..seq + 2).collect())
			.await;
	}
	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	assert_eq!(indexes["video"].lock().unwrap().len(), 1);
	let dir = archive.dir("video");
	let newest = indexes["video"].lock().unwrap().newest(None).unwrap().1;
	let listed_after_media: Vec<_> = archive
		.store
		.inner()
		.list_with_offset(Some(&dir), &newest)
		.try_collect()
		.await
		.unwrap();
	assert!(listed_after_media.is_empty());

	// A foreign `skip-*` key inside `<track>/` is rejected rather than mixed with media.
	let bogus = Archive::new();
	bogus.track("video", 0, true).await;
	bogus.raw("video/skip-0000000000000000000", b"\x03\x01\x00\x00").await;
	let broadcast = broadcast::Info::new().produce();
	let err = Consumer::open(bogus.store, broadcast, Config::default())
		.await
		.err()
		.unwrap();
	assert!(matches!(err, Error::Path(_)), "{err:?}");
}

/// A completed track that only recorded skips and no media objects opens and finishes cleanly.
#[tokio::test(start_paused = true)]
async fn consumer_opens_skip_only_track_without_media() {
	let archive = Archive::new();
	archive.track("empty", 0, true).await;
	archive.skip_record("empty", 0, std::iter::once(0..50).collect()).await;
	archive.end("empty", End::Finish(At { group: 50, frame: 0 })).await;
	archive.complete().await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	assert_eq!(indexes["empty"].lock().unwrap().len(), 0);
	assert_eq!(
		read_range(&broadcast, "empty", moq_net::track::Range::ALL).await,
		Vec::<u64>::new()
	);
}

/// Under a lifecycle rule, a track's directory expires on its own schedule: one reduced to its
/// `end`, and one whose `.info` expired before its objects, are skipped at open and on the
/// refresh that first lists them, while every other track is served. A skipped track is served
/// once its `.info` is back. The store refuses a missing key's GET, so only a listing confirms
/// one gone, and a track already confirmed is rechecked by GET alone.
#[tokio::test(start_paused = true)]
async fn a_track_without_its_info_is_skipped_until_it_returns() {
	let archive = Archive::new();
	let mock = archive.store.inner().clone();
	mock.deny_missing();
	let info = |track: &str| crate::path::push(&archive.dir(track), layout::TRACK_INFO).unwrap();
	archive.track("video", 0, true).await;
	archive.object("video", 0, vec![frames(true, 0, 0..1)]).await;
	archive.end("early", End::Finish(At { group: 1, frame: 0 })).await;
	archive.track("orphan", 0, true).await;
	archive.object("orphan", 0, vec![frames(true, 0, 0..1)]).await;
	mock.delete(&info("orphan")).await.unwrap();

	let (broadcast, _run) = serve(&archive.store).await;
	let mut video = subscribe(&broadcast, "video").await;
	assert_eq!(sequence(&mut video).await, Some(0));
	for track in ["early", "orphan"] {
		assert!(unserved(&broadcast, track).await, "{track}");
	}

	// Rechecked by GET alone; a track new to this refresh is confirmed by a listing.
	archive.end("late", End::Finish(At { group: 1, frame: 0 })).await;
	mock.take();
	sleep(REFRESH + REFRESH / 2).await;
	let ops = mock.take();
	let listed = |track: &str| {
		let dir = archive.dir(track).to_string();
		ops.iter()
			.any(|op| matches!(op, crate::mock::Op::List { prefix, offset: None } if *prefix == dir))
	};
	assert!(listed("late"));
	assert!(!listed("early") && !listed("orphan"));
	for track in ["early", "orphan", "late"] {
		assert!(ops.contains(&crate::mock::Op::Get(info(track).to_string())), "{track}");
	}

	// A producer rewrites `.info` before the track's next object.
	archive.track("orphan", 0, true).await;
	sleep(2 * REFRESH).await;
	let mut orphan = subscribe(&broadcast, "orphan").await;
	assert_eq!(sequence(&mut orphan).await, Some(0));
}

/// An archive whose every track lost its `.info` holds nothing to serve.
#[tokio::test(start_paused = true)]
async fn an_archive_of_expired_tracks_is_refused() {
	let archive = Archive::new();
	archive.end("early", End::Finish(At { group: 1, frame: 0 })).await;
	let broadcast = broadcast::Info::new().produce();
	let err = Consumer::open(archive.store.clone(), broadcast, Config::default())
		.await
		.err();
	assert!(matches!(err, Some(Error::NotFound(_))), "{err:?}");
}

/// How an ordered read answers a key the archive holds no group for.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Verdict {
	Skipped,
	NotFound,
}

/// Read `reader` through the group at `last`, or to the track's end with `None`, answering each
/// key from `from` that held no group: a gap the read reports, which must be not found, or one
/// the track declared skipped.
async fn verdicts(reader: &mut track::Ordered, from: u64, last: Option<u64>) -> Vec<(u64, Verdict)> {
	let mut groups = Vec::new();
	let mut lost = Vec::new();
	let end = loop {
		let item = timeout(Duration::from_secs(10), reader.next_item())
			.await
			.expect("an item arrives")
			.unwrap();
		match item {
			Some(track::Item::Group(group)) if Some(group.start) == last => break group.start,
			Some(track::Item::Group(group)) => groups.push(group.start),
			Some(track::Item::Gap { range, error, .. }) => {
				assert!(
					matches!(error, moq_net::Error::Stream(moq_net::StreamError::NotFound)),
					"{range:?}: {error:?}"
				);
				lost.extend(range);
			}
			None => break reader.finished().await.unwrap().group,
			Some(_) => unreachable!(),
		}
	};
	(from..end)
		.filter(|key| !groups.contains(key))
		.map(|key| match lost.contains(&key) {
			true => (key, Verdict::NotFound),
			false => {
				assert!(reader.is_skipped(key..key + 1), "key {key} is unanswered");
				(key, Verdict::Skipped)
			}
		})
		.collect()
}

/// Fetch each key of `expected` and check it ends with its verdict.
async fn fetch_verdicts(broadcast: &broadcast::Producer, track: &str, expected: &[(u64, Verdict)]) {
	for (key, verdict) in expected {
		let fetched = fetch(broadcast, track, *key).await;
		match verdict {
			Verdict::Skipped => assert!(
				matches!(fetched, Err(moq_net::Error::Stream(moq_net::StreamError::Skip))),
				"{key}: {fetched:?}"
			),
			Verdict::NotFound => not_found(fetched),
		}
	}
}

/// Single-frame untimed groups at `sequences`.
fn groups(sequences: &[u64]) -> Vec<Entry> {
	sequences
		.iter()
		.map(|sequence| frames(false, *sequence, 0..1))
		.collect()
}

/// A hole a version 3 object bounds reads the same from the live feed as from a fill, and from
/// a fetch: the keys recorded skipped, inline or in a skip-only record, as skipped, and every
/// other key as not found. That holds inside an object, between two, below the oldest, and past
/// the newest up to the end.
#[tokio::test(start_paused = true)]
async fn v3_holes_read_alike_live_and_historical() {
	use Verdict::{NotFound, Skipped};
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;

	let (live, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&live, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(0));
	// Fed live: a hole spanning two objects, whose skips a record holds, then one inside an
	// object, whose skip it holds inline.
	archive.skip_record("t", 0, std::iter::once(3..5).collect()).await;
	archive
		.object_v3("t", groups(&[5, 9]), std::iter::once(8..9).collect())
		.await;
	let expected = vec![
		(1, NotFound),
		(2, NotFound),
		(3, Skipped),
		(4, Skipped),
		(6, NotFound),
		(7, NotFound),
		(8, Skipped),
	];
	assert_eq!(verdicts(&mut reader, 1, Some(9)).await, expected, "live");

	// Past the newest group up to the end, as the end settles it.
	archive.skip_record("t", 1, std::iter::once(11..12).collect()).await;
	archive.end("t", End::Finish(At { group: 13, frame: 0 })).await;
	archive.complete().await;
	let tail = vec![(10, NotFound), (11, Skipped), (12, NotFound)];
	assert_eq!(verdicts(&mut reader, 10, None).await, tail, "live tail");

	// Every key from a fill, as a reader arriving later finds them.
	let (historical, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&historical, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(0));
	assert_eq!(verdicts(&mut reader, 1, Some(9)).await, expected, "historical");
	assert_eq!(verdicts(&mut reader, 10, None).await, tail, "historical tail");
	// A fetch of each key ends the same way, from a fresh archive or the one already read.
	let (fresh, _run) = serve(&archive.store).await;
	for broadcast in [&fresh, &historical] {
		fetch_verdicts(broadcast, "t", &expected).await;
	}

	// Below the oldest object, from its inline runs and the records.
	let archive = Archive::new();
	archive.track("oldest", 0, false).await;
	archive.skip_record("oldest", 0, std::iter::once(0..1).collect()).await;
	archive
		.object_v3("oldest", groups(&[4, 5]), std::iter::once(2..3).collect())
		.await;
	let (historical, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&historical, "oldest").await;
	let expected = vec![(0, Skipped), (1, NotFound), (2, Skipped), (3, NotFound)];
	assert_eq!(verdicts(&mut reader, 0, Some(4)).await, expected);
	fetch_verdicts(&historical, "oldest", &expected).await;
}

/// A hole a version 2 object bounds keeps the verdicts it read before version 3, skipped live
/// and not found from a fill, including the hole between the last version 2 object and the
/// first version 3 one of a track recorded across the switch.
#[tokio::test(start_paused = true)]
async fn holes_a_v2_object_bounds_keep_their_verdicts() {
	use Verdict::{NotFound, Skipped};
	for v3_upper in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object("t", 0, groups(&[0])).await;

		let (live, _run) = serve(&archive.store).await;
		let mut reader = subscribe(&live, "t").await;
		assert_eq!(sequence(&mut reader).await, Some(0));
		archive.skip_record("t", 0, std::iter::once(2..3).collect()).await;
		match v3_upper {
			true => {
				archive
					.object_v3("t", groups(&[4]), std::iter::once(1..2).collect())
					.await
			}
			false => archive.object("t", 0, groups(&[2, 4])).await,
		}
		let holes: &[u64] = if v3_upper { &[1, 2, 3] } else { &[1, 3] };
		let verdict = |verdict| holes.iter().map(|key| (*key, verdict)).collect::<Vec<_>>();
		assert_eq!(verdicts(&mut reader, 1, Some(4)).await, verdict(Skipped), "{v3_upper}");

		let (historical, _run) = serve(&archive.store).await;
		let mut reader = subscribe(&historical, "t").await;
		assert_eq!(sequence(&mut reader).await, Some(0));
		assert_eq!(verdicts(&mut reader, 1, Some(4)).await, verdict(NotFound), "{v3_upper}");
		fetch_verdicts(&historical, "t", &verdict(NotFound)).await;
	}
}

/// A time start exactly at a key a version 3 object records as skipped starts at the group
/// before it, as one in a hole no record covers does, rather than failing the reader.
#[tokio::test(start_paused = true)]
async fn a_time_start_on_a_recorded_skip_starts_before_it() {
	for recorded in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		let skips = || match recorded {
			true => std::iter::once(1..2).collect(),
			false => Vec::new(),
		};
		archive.object_v3("t", groups(&[0]), vec![]).await;
		archive.object_v3("t", groups(&[2]), skips()).await;
		archive.object_v3("t", groups(&[5]), vec![]).await;

		let (broadcast, _run) = serve(&archive.store).await;
		// The read of group 0 leaves it cached, so the time start's floor is the time itself.
		assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), expected(false, 0, 0..1));
		let range = track::Range::from(track::Start::Time(1)).with_end(Some(2));
		assert_eq!(read_range(&broadcast, "t", range).await, [0, 2], "{recorded}");
	}
}

/// A fetch past the newest stored group of a finished version 3 track answers from the tail
/// hole, as the live feed's end does: skipped where a record covers it, otherwise not found.
#[tokio::test(start_paused = true)]
async fn a_fetch_past_the_newest_group_of_a_finished_track_reads_its_tail() {
	use Verdict::{NotFound, Skipped};
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;
	archive.skip_record("t", 0, std::iter::once(2..3).collect()).await;
	archive.end("t", End::Finish(At { group: 4, frame: 0 })).await;
	archive.complete().await;

	let tail = [(1, NotFound), (2, Skipped), (3, NotFound)];
	let (broadcast, _run) = serve(&archive.store).await;
	fetch_verdicts(&broadcast, "t", &tail).await;
	let mut reader = subscribe(&broadcast, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(0));
	assert_eq!(verdicts(&mut reader, 1, None).await, tail);
}

/// A skip-only record the store lists but fails to serve fails the refresh, so a finished
/// archive, which never refreshes again, never serves its keys as not found. One retention
/// deleted after the listing is passed over.
#[tokio::test(start_paused = true)]
async fn a_failed_skip_record_read_fails_unless_the_record_is_gone() {
	use Verdict::{NotFound, Skipped};
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object_v3("t", groups(&[0, 4]), vec![]).await;
	archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
	archive.skip_record("t", 1, std::iter::once(2..3).collect()).await;
	archive.end("t", End::Finish(At { group: 5, frame: 0 })).await;
	archive.complete().await;

	let mock = archive.store.inner().clone();
	mock.fail_gets(".skips/");
	let broadcast = broadcast::Info::new().produce();
	let opened = Consumer::open(archive.store.clone(), broadcast, Config::default()).await;
	assert!(opened.is_err(), "the refresh fails");
	mock.heal_gets();

	// Retention deletes the first record between the listing and its read.
	let gate = mock.stall_gets(".skips/t/0000000000000000000");
	let broadcast = broadcast::Info::new().produce();
	let opening = tokio::spawn(Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default(),
	));
	sleep(Duration::from_millis(1)).await;
	let dir = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
	let path = crate::path::push(&dir, &layout::skip_name(0).unwrap()).unwrap();
	archive.store.inner().delete(&path).await.unwrap();
	gate.add_permits(1);
	let _run = tokio::spawn(opening.await.unwrap().unwrap().run());
	fetch_verdicts(&broadcast, "t", &[(1, NotFound), (2, Skipped), (3, NotFound)]).await;
}

/// Once retention prunes objects and skip-only records, a consumer that read them answers as one
/// opened after, and keeps no skip run of a pruned record.
#[tokio::test(start_paused = true)]
async fn pruned_skip_records_read_as_a_reopened_consumer_does() {
	use Verdict::{NotFound, Skipped};
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;
	archive.object_v3("t", groups(&[3]), vec![]).await;
	archive.skip_record("t", 1, std::iter::once(6..7).collect()).await;
	archive.object_v3("t", groups(&[5, 8]), vec![]).await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	let _reader = follow(&broadcast, "t").await;
	assert!(indexes["t"].lock().unwrap().skips.within(1..2).next().is_some());
	archive.prune("t", 0).await;
	archive.prune("t", 3).await;
	let dir = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
	let path = crate::path::push(&dir, &layout::skip_name(0).unwrap()).unwrap();
	archive.store.inner().delete(&path).await.unwrap();
	// A read finding the object gone lists the whole track, and the next refresh its records.
	not_found(fetch(&broadcast, "t", 3).await);
	sleep(REFRESH * 2).await;
	assert!(indexes["t"].lock().unwrap().skips.within(0..5).next().is_none());

	let expected = [(1, NotFound), (2, NotFound), (4, NotFound), (6, Skipped), (7, NotFound)];
	let (fresh, _run) = serve(&archive.store).await;
	for broadcast in [&broadcast, &fresh] {
		fetch_verdicts(broadcast, "t", &expected).await;
	}
}

/// A skip-only record written after the live feed or a fill answered its keys as not found
/// turns them skipped for every later read, as a consumer opened after reads them, including a
/// reader attached before the record that had yet to reach them.
#[tokio::test(start_paused = true)]
async fn a_late_skip_record_supersedes_the_drops_it_covers() {
	use Verdict::{NotFound, Skipped};
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;

	let (live, _run) = serve(&archive.store).await;
	let mut passed = subscribe(&live, "t").await;
	let mut lagging = subscribe(&live, "t").await;
	assert_eq!(sequence(&mut passed).await, Some(0));
	assert_eq!(sequence(&mut lagging).await, Some(0));
	archive.object_v3("t", groups(&[3]), vec![]).await;
	assert_eq!(verdicts(&mut passed, 1, Some(3)).await, [(1, NotFound), (2, NotFound)]);
	// A fill answers a hole below the live feed's start as not found too.
	archive.object_v3("t", groups(&[6]), vec![]).await;
	let (historical, _run) = serve(&archive.store).await;
	let mut filled = subscribe(&historical, "t").await;
	assert_eq!(sequence(&mut filled).await, Some(0));
	let mut held = subscribe(&historical, "t").await;
	assert_eq!(sequence(&mut held).await, Some(0));
	assert_eq!(
		verdicts(&mut filled, 1, Some(6)).await,
		[(1, NotFound), (2, NotFound), (4, NotFound), (5, NotFound)]
	);

	archive.skip_record("t", 0, vec![1..2, 4..5]).await;
	sleep(REFRESH * 2).await;
	let expected = [(1, Skipped), (2, NotFound), (4, Skipped), (5, NotFound)];
	assert_eq!(verdicts(&mut lagging, 1, Some(6)).await, expected, "live");
	assert_eq!(verdicts(&mut held, 1, Some(6)).await, expected, "historical");
	let (fresh, _run) = serve(&archive.store).await;
	for broadcast in [&live, &historical, &fresh] {
		fetch_verdicts(broadcast, "t", &expected).await;
	}
}

/// A group whose head is gone, continued by a later object, drops only itself: the groups that
/// object holds whole stay readable.
#[tokio::test(start_paused = true)]
async fn a_continued_group_without_its_head_drops_only_itself() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[5])).await;
	archive
		.object("t", 3, vec![frames(false, 7, 3..4), frames(false, 8, 0..1)])
		.await;
	archive.object("t", 0, groups(&[9])).await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = subscribe(&broadcast, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(5));
	assert_eq!(next(&mut reader).await, Some((8, expected(false, 8, 0..1))));
}

/// Pruning a single object, as the first read to find it gone does, still drops the runs of the
/// skip-only records retention deleted with it.
#[tokio::test(start_paused = true)]
async fn a_single_pruned_object_drops_its_pruned_skip_records() {
	use Verdict::NotFound;
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;
	archive.skip_record("t", 1, std::iter::once(6..7).collect()).await;
	archive.object_v3("t", groups(&[3, 8]), vec![]).await;

	let broadcast = broadcast::Info::new().produce();
	let (indexes, _run) = open(&archive.store, &broadcast, Config::default()).await;
	let _reader = follow(&broadcast, "t").await;
	archive.prune("t", 0).await;
	let dir = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
	let path = crate::path::push(&dir, &layout::skip_name(0).unwrap()).unwrap();
	archive.store.inner().delete(&path).await.unwrap();
	not_found(fetch(&broadcast, "t", 0).await);
	sleep(REFRESH * 2).await;
	assert!(indexes["t"].lock().unwrap().skips.within(0..3).next().is_none());
	fetch_verdicts(&broadcast, "t", &[(1, NotFound)]).await;
}

/// A finished replay whose newest stored group is dropped, its head pruned or its first frame
/// off its key, still settles: arrival readers see the end, and fills serve the history below.
#[tokio::test(start_paused = true)]
async fn a_finished_replay_settles_past_a_dropped_newest_group() {
	let archive = Archive::new();
	for track in ["finished", "unfinished", "offkey"] {
		archive.track(track, 0, true).await;
		archive.object(track, 0, vec![frames(true, 0, 0..1)]).await;
	}
	archive.object("finished", 2, vec![frames(true, 2, 2..3)]).await;
	archive.end("finished", End::Finish(At { group: 4, frame: 0 })).await;
	archive.object("unfinished", 2, vec![frames(true, 2, 2..3)]).await;
	let mut offkey = frames(true, 2, 0..1);
	offkey.frames[0].timestamp = Some(3);
	archive.object("offkey", 0, vec![offkey]).await;
	archive.end("offkey", End::Finish(At { group: 3, frame: 0 })).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	// The track that never recorded its end ends past its newest stored group, whose head was
	// pruned.
	for (track, end) in [
		("finished", Position::group(4)),
		("unfinished", Position::group(3)),
		("offkey", Position::group(3)),
	] {
		let consumer = broadcast.consume().track(track).unwrap();
		let subscription = Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
		let mut subscriber = consumer.subscribe(subscription).await.unwrap();
		let mut arrived = Vec::new();
		while let Some(group) = timeout(Duration::from_secs(10), subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{track}: the arrivals end"))
			.unwrap()
		{
			arrived.push(group.start);
		}
		assert_eq!(arrived, [0], "{track}: the history is filled");
		let mut reader = subscribe(&broadcast, track).await;
		assert_eq!(next(&mut reader).await, Some((0, expected(true, 0, 0..1))), "{track}");
		assert!(next(&mut reader).await.is_none(), "{track}");
		assert_eq!(reader.finished().await.unwrap(), end, "{track}");
		assert_eq!(read_range(&broadcast, track, from(0).with_end(2)).await, [0], "{track}");
		assert_eq!(
			fetch(&broadcast, track, 0).await.unwrap(),
			expected(true, 0, 0..1),
			"{track}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn retention_racing_refresh_keeps_following() {
	for started in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		if started {
			archive.object_v3("t", groups(&[0]), vec![]).await;
		}
		let broadcast = broadcast::Info::new().produce();
		let mut consumer = Consumer::open(archive.store.clone(), broadcast.clone(), Config::default())
			.await
			.unwrap();
		let mut reader = answer(&mut consumer, follow(&broadcast, "t")).await;
		if started {
			assert_eq!(answer(&mut consumer, sequence(&mut reader)).await, Some(0));
		}
		archive.object_v3("t", groups(&[1]), vec![]).await;
		let gate = archive.store.inner().stall_gets("rec/t/");
		let mut pending = Box::pin(refresh(
			consumer.shared.clone(),
			consumer.snapshots(),
			HashSet::new(),
			false,
		));
		assert!(futures::poll!(&mut pending).is_pending());
		archive.prune("t", 1).await;
		gate.add_permits(4);
		consumer.apply(pending.await.unwrap()).unwrap();
		archive.object_v3("t", groups(&[2]), vec![]).await;
		archive.end("t", End::Finish(At { group: 3, frame: 0 })).await;
		archive.complete().await;
		let next = refresh(consumer.shared.clone(), consumer.snapshots(), HashSet::new(), false)
			.await
			.unwrap();
		consumer.apply(next).unwrap();
		assert_eq!(
			consumer.tracks["t"].index.lock().unwrap().newest(None).unwrap().0,
			(2, 0)
		);
		let _run = tokio::spawn(consumer.run());
		assert_eq!(fetch(&broadcast, "t", 2).await.unwrap(), expected(false, 2, 0..1));
	}
}

#[tokio::test(start_paused = true)]
async fn stale_deletes_fail_until_confirmation_catches_up() {
	for deny in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object_v3("t", groups(&[0]), vec![]).await;
		archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
		let mock = archive.store.inner();
		if deny {
			mock.deny_missing();
		}
		let dir = archive.dir("t");
		let skips = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
		let index = Mutex::new(Index::new(dir.clone(), skips.clone(), &Info::new(0, None).unwrap()).unwrap());
		index::refresh(mock, &index, false).await.unwrap();
		mock.snapshot().await;
		archive.prune("t", 0).await;
		mock.delete(&crate::path::push(&dir, layout::TRACK_INFO).unwrap())
			.await
			.unwrap();
		mock.delete(&crate::path::push(&skips, &layout::skip_name(0).unwrap()).unwrap())
			.await
			.unwrap();
		assert!(
			mock.list_with_delimiter(Some(archive.store.prefix()))
				.await
				.unwrap()
				.common_prefixes
				.contains(&dir)
		);
		assert!(index::info(mock, &dir, false).await.is_err());
		assert!(index::refresh_skips(mock, &index).await.is_err());
		assert!(!index::pruned(mock, &index, (0, 0)).await.unwrap());
		assert_eq!(index.lock().unwrap().len(), 1);
		mock.catch_up();
		assert!(index::info(mock, &dir, false).await.unwrap().is_none());
		assert!(index::refresh_skips(mock, &index).await.unwrap().is_empty());
		assert!(index::pruned(mock, &index, (0, 0)).await.unwrap());
		assert_eq!(index.lock().unwrap().len(), 0);
		mock.take();
		mock.fail_delimiter();
		let broadcast = broadcast::Info::new().produce();
		assert!(
			Consumer::open(archive.store.clone(), broadcast, Config::default())
				.await
				.is_err()
		);
		assert!(mock.take().contains(&Op::Delimiter("rec".into())));
	}
}

#[tokio::test(start_paused = true)]
async fn cancelled_relist_still_expires_skip_records() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for seq in [0, 2] {
		archive.object_v3("t", groups(&[seq]), vec![]).await;
	}
	archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
	let mock = archive.store.inner();
	let skips = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
	let index = Mutex::new(Index::new(archive.dir("t"), skips.clone(), &Info::new(0, None).unwrap()).unwrap());
	index::refresh(mock, &index, false).await.unwrap();
	index::refresh_skips(mock, &index).await.unwrap();
	archive.prune("t", 2).await;
	mock.delete(&crate::path::push(&skips, &layout::skip_name(0).unwrap()).unwrap())
		.await
		.unwrap();
	mock.stall_offset(crate::path::push(&archive.dir("t"), layout::TRACK_INFO).unwrap());
	assert!(index::pruned(mock, &index, (2, 0)).now_or_never().is_none());
	assert_eq!(index.lock().unwrap().len(), 1);
	index::refresh_skips(mock, &index).await.unwrap();
	assert!(index.lock().unwrap().skips.is_empty());
}

#[tokio::test(start_paused = true)]
async fn cold_replay_reselects_the_newest_survivor() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for i in [3, 8] {
		archive.object_v3("t", groups(&[i]), vec![]).await;
	}
	archive.complete().await;
	clock.advance(2 * HOUR).unwrap();
	let gate = archive.store.inner().stall_gets("0000000000000000008-");
	let broadcast = broadcast::Info::new().produce();
	let mut open = Box::pin(Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(HOUR),
	));
	assert!(futures::poll!(&mut open).is_pending());
	archive.prune("t", 8).await;
	gate.add_permits(1);
	let _run = tokio::spawn(open.await.unwrap().run());
	assert_eq!(fetch(&broadcast, "t", 3).await.unwrap(), expected(false, 3, 0..1));
}

#[tokio::test(start_paused = true)]
async fn losing_a_continuation_aborts_only_that_group() {
	for more in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object("t", 0, groups(&[0])).await;
		let broadcast = broadcast::Info::new().produce();
		let mut consumer = Consumer::open(archive.store.clone(), broadcast.clone(), Config::default())
			.await
			.unwrap();
		let mut reader = answer(&mut consumer, subscribe(&broadcast, "t")).await;
		let mut group = answer(&mut consumer, group(&mut reader)).await.unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
		archive.object("t", 1, vec![frames(false, 0, 1..2)]).await;
		if more {
			archive.object("t", 2, vec![frames(false, 0, 2..3)]).await;
		}
		archive.object("t", 0, groups(&[1])).await;
		archive.complete().await;
		let key = layout::Start { group: 0, frame: 1 }.name().unwrap();
		let gate = archive.store.inner().stall_gets(&key);
		let mut pending = Box::pin(refresh(
			consumer.shared.clone(),
			consumer.snapshots(),
			HashSet::new(),
			false,
		));
		assert!(futures::poll!(&mut pending).is_pending());
		archive.store.inner().delete(&archive.dir("t").join(key)).await.unwrap();
		gate.add_permits(1);
		consumer.apply(pending.await.unwrap()).unwrap();
		let _run = tokio::spawn(consumer.run());
		assert!(group.read_frame().await.is_err());
		assert_eq!(fetch(&broadcast, "t", 1).await.unwrap(), expected(false, 1, 0..1));
		not_found(fetch(&broadcast, "t", 0).await);
	}
}

#[tokio::test(start_paused = true)]
async fn a_fill_can_confirm_a_missing_continuation_before_the_live_cursor() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for sequence in [0, 1] {
		archive.object("t", 0, groups(&[sequence])).await;
	}
	let broadcast = broadcast::Info::new().produce();
	let mut consumer = Consumer::open(archive.store.clone(), broadcast.clone(), Config::default())
		.await
		.unwrap();
	let mut reader = answer(&mut consumer, follow(&broadcast, "t")).await;
	let mut group = answer(&mut consumer, group(&mut reader)).await.unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
	let index = &consumer.tracks["t"].index;
	archive.object("t", 1, vec![frames(false, 1, 1..2)]).await;
	archive.prune("t", 0).await;
	// A fill's reconciliation sees the new continuation without advancing the feed.
	assert!(index::pruned(archive.store.inner(), index, (0, 0)).await.unwrap());
	let path = index.lock().unwrap().newest(None).unwrap().1;
	archive.store.inner().delete(&path).await.unwrap();
	assert!(index::pruned(archive.store.inner(), index, (1, 1)).await.unwrap());
	archive.complete().await;
	let last = refresh(consumer.shared.clone(), consumer.snapshots(), HashSet::new(), false)
		.await
		.unwrap();
	consumer.apply(last).unwrap();
	assert!(group.read_frame().await.is_err());
}

#[test]
fn retention_preserves_unwind_safety() {
	fn check<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	check::<Config>();
	check::<broadcast::Producer>();
	check::<track::Requests>();
}

const HOUR: Duration = Duration::from_secs(3600);

#[tokio::test(start_paused = true)]
async fn rolling_retention_on_finished_history() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("catalog", 0, false).await;
	archive.object("catalog", 0, groups(&[1])).await;
	archive.track("video", 0, true).await;
	for hour in 0..36 {
		clock.advance(HOUR).unwrap();
		archive.object("video", 0, vec![timed(hour, 0..2)]).await;
	}
	archive
		.end(
			"video",
			End::Finish(At {
				group: 36_000,
				frame: 0,
			}),
		)
		.await;
	archive.complete().await;
	archive.store.inner().unordered();

	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_retention(24 * HOUR);
	let (_indexes, _run) = open(&archive.store, &broadcast, config).await;
	let mut viewer = subscribe(&broadcast, "video").await;
	let mut playing = group(&mut viewer).await.unwrap();
	assert_eq!(playing.start, 12_000);
	let mut warm = subscribe(&broadcast, "video").await;
	for hour in 12..=16 {
		assert_eq!(sequence(&mut warm).await, Some(hour * 1000));
	}
	drop(warm);
	clock.step_wall(clock.wall() + 4 * HOUR);
	not_found(fetch(&broadcast, "video", 12_000).await);
	assert_eq!(playing.read_frame().await.unwrap().unwrap().payload, "12000/0");
	not_found(fetch(&broadcast, "video", 13_000).await);
	assert_eq!(sequence(&mut viewer).await, Some(16_000));
	let mut rewind = subscribe(&broadcast, "video").await;
	assert_eq!(sequence(&mut rewind).await, Some(16_000));
	assert_eq!(
		read_range(&broadcast, "video", from(12_000).with_end(15_999)).await,
		Vec::<u64>::new()
	);
	clock.advance(24 * HOUR).unwrap();
	assert_eq!(fetch(&broadcast, "catalog", 1).await.unwrap(), ["1/0"]);
	assert_eq!(sequence(&mut rewind).await, Some(35_000));
	assert_eq!(sequence(&mut rewind).await, None);
	assert_eq!(rewind.finished().await.unwrap(), Position::group(36_000));
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_follows_new_media_on_the_same_track() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object_v3("t", groups(&[0]), vec![]).await;
	archive.skip_record("t", 0, std::iter::once(1..2).collect()).await;
	clock.advance(36 * HOUR).unwrap();
	let broadcast = broadcast::Info::new().produce();
	let consumer = Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(24 * HOUR),
	)
	.await
	.unwrap();
	let mut run = Box::pin(consumer.run());
	assert!(futures::poll!(&mut run).is_pending());
	let _run = tokio::spawn(run);
	let mut viewer = subscribe(&broadcast, "t").await;
	let mut playing = group(&mut viewer).await.unwrap();
	assert_eq!(playing.start, 0);
	assert_eq!(playing.read_frame().await.unwrap().unwrap().payload, "0/0");
	archive
		.store_object("t", 1, vec![frames(false, 0, 1..2)], Some(vec![]))
		.await;
	archive.object_v3("t", groups(&[2]), vec![]).await;
	clock.advance(REFRESH).unwrap();
	assert_eq!(sequence(&mut viewer).await, Some(2));
	assert_eq!(playing.read_frame().await.unwrap().unwrap().payload, "0/1");
	assert!(playing.read_frame().await.unwrap().is_none());
	not_found(fetch(&broadcast, "t", 0).await);
	fetch_verdicts(&broadcast, "t", &[(1, Verdict::Skipped)]).await;
	archive.object_v3("t", groups(&[3]), vec![]).await;
	clock.advance(REFRESH).unwrap();
	assert_eq!(sequence(&mut viewer).await, Some(3));
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_only_keeps_the_split_newest_group_from_an_old_object() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0, 1])).await;
	archive.object("t", 1, vec![frames(false, 1, 1..2)]).await;
	archive.complete().await;
	let broadcast = broadcast::Info::new().produce();
	let (_indexes, _run) = open(&archive.store, &broadcast, Config::default().with_retention(HOUR)).await;
	assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), ["0/0"]);
	clock.advance(HOUR).unwrap();
	not_found(fetch(&broadcast, "t", 0).await);
	assert_eq!(fetch(&broadcast, "t", 1).await.unwrap(), ["1/0", "1/1"]);
	assert_eq!(read_range(&broadcast, "t", from(0)).await, [1]);
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_expires_a_pending_get() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for i in [0, 1] {
		archive.object("t", 0, groups(&[i])).await;
	}
	archive.complete().await;
	let broadcast = broadcast::Info::new().produce();
	let consumer = Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(HOUR),
	)
	.await
	.unwrap();
	let mock = archive.store.inner();
	let gate = mock.stall_gets("rec/t/");
	let mut run = Box::pin(consumer.run());
	let mut read = std::pin::pin!(fetch(&broadcast, "t", 0));
	until_get(mock, read.as_mut(), run.as_mut(), "0000000000000000000-").await;
	clock.step_wall(clock.wall() + HOUR);
	gate.add_permits(16);
	let _run = tokio::spawn(run);
	not_found(read.await);
	assert_eq!(fetch(&broadcast, "t", 1).await.unwrap(), ["1/0"]);
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_uses_a_recorders_refreshed_timestamp() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0])).await;
	let broadcast = broadcast::Info::new().produce();
	let mut consumer = Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(HOUR),
	)
	.await
	.unwrap();
	clock.advance(2 * HOUR).unwrap();
	archive.object("t", 0, groups(&[0])).await;
	archive.object("t", 0, groups(&[1])).await;
	archive.complete().await;
	let update = refresh(consumer.shared.clone(), consumer.snapshots(), HashSet::new(), true)
		.await
		.unwrap();
	consumer.apply(update).unwrap();
	let _run = tokio::spawn(consumer.run());
	assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), ["0/0"]);
	clock.advance(HOUR).unwrap();
	not_found(fetch(&broadcast, "t", 0).await);
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_expires_the_head_during_a_time_seek() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, true).await;
	archive.object("t", 0, vec![timed(1, 0..1)]).await;
	clock.advance(HOUR / 2).unwrap();
	for i in [1, 2] {
		archive.object("t", i, vec![timed(1, i..i + 1)]).await;
	}
	archive.object("t", 0, vec![timed(2, 0..1)]).await;
	archive.complete().await;
	let broadcast = broadcast::Info::new().produce();
	let consumer = Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(HOUR),
	)
	.await
	.unwrap();
	let mock = archive.store.inner();
	let key = layout::Start { group: 1000, frame: 1 }.name().unwrap();
	let gate = mock.stall_gets(&key);
	let mut run = Box::pin(consumer.run());
	let mut read = std::pin::pin!(read_range(&broadcast, "t", from(1500)));
	until_get(mock, read.as_mut(), run.as_mut(), &key).await;
	clock.step_wall(clock.wall() + HOUR / 2);
	gate.add_permits(1);
	let _run = tokio::spawn(run);
	assert_eq!(read.await, [2000]);
}

#[tokio::test(start_paused = true)]
async fn rolling_retention_replays_continuations_already_indexed_by_a_fill() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for sequence in [0, 1] {
		archive.object("t", 0, groups(&[sequence])).await;
	}
	let broadcast = broadcast::Info::new().produce();
	let mut consumer = Consumer::open(
		archive.store.clone(),
		broadcast.clone(),
		Config::default().with_retention(HOUR),
	)
	.await
	.unwrap();
	let track = broadcast.consume().track("t").unwrap();
	let mut playing = answer(&mut consumer, track.fetch_group(1, None)).await.unwrap();
	assert_eq!(playing.read_frame().await.unwrap().unwrap().payload, "1/0");
	archive.object("t", 1, vec![frames(false, 1, 1..2)]).await;
	for sequence in [2, 3] {
		archive.object("t", 0, groups(&[sequence])).await;
	}
	archive.prune("t", 0).await;
	let index = &consumer.tracks["t"].index;
	assert!(index::pruned(archive.store.inner(), index, (0, 0)).await.unwrap());
	let update = refresh(consumer.shared.clone(), consumer.snapshots(), HashSet::new(), false)
		.await
		.unwrap();
	consumer.apply(update).unwrap();
	assert_eq!(playing.read_frame().await.unwrap().unwrap().payload, "1/1");
	assert!(playing.read_frame().await.unwrap().is_none());
}

/// How many times `ops` list the prefix, which every refresh does once, and in total.
fn lists(ops: &[Op]) -> (usize, usize) {
	let refreshes = ops.iter().filter(|op| matches!(op, Op::Delimiter(_))).count();
	let tracks = ops.iter().filter(|op| matches!(op, Op::List { .. })).count();
	(refreshes, refreshes + tracks)
}

/// Every media object GET in `ops`.
fn object_gets(ops: Vec<Op>) -> Vec<String> {
	ops.into_iter()
		.filter_map(|op| match op {
			Op::Get(path) if !path.ends_with(layout::TRACK_INFO) => Some(path),
			_ => None,
		})
		.collect()
}

/// Nobody reading, a growing archive is not listed, and readers coming and going faster than
/// the refresh interval never raise its rate.
#[tokio::test(start_paused = true)]
async fn an_unread_archive_is_not_listed() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0, 1])).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mock = archive.store.inner();
	mock.take();
	sleep(100 * REFRESH).await;
	assert_eq!(lists(&mock.take()), (0, 0));

	for _ in 0..40 {
		assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), expected(false, 0, 0..1));
		sleep(REFRESH / 4).await;
	}
	let (refreshes, _) = lists(&mock.take());
	assert!((1..=11).contains(&refreshes), "{refreshes} in 10 intervals");
	sleep(100 * REFRESH).await;
	assert!(lists(&mock.take()).0 <= 1);
	sleep(100 * REFRESH).await;
	assert_eq!(lists(&mock.take()), (0, 0));

	let reader = follow(&broadcast, "t").await;
	sleep(10 * REFRESH + REFRESH / 2).await;
	assert_eq!(lists(&mock.take()).0, 11, "one at once, then one per interval");
	drop(reader);
	sleep(REFRESH).await;
	mock.take();
	sleep(100 * REFRESH).await;
	assert_eq!(lists(&mock.take()), (0, 0));
}

/// A live reader arriving after a pause gets the newest group stored during it, not the copy
/// from before, for one listing and no GET of what it passed over. Everything passed over stays readable.
#[tokio::test(start_paused = true)]
async fn a_live_reader_after_a_pause_starts_at_the_newest_stored_group() {
	for (closed, read) in [(false, false), (false, true), (true, false), (true, true)] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object("t", 0, groups(&[0])).await;
		let mut edge = frames(false, 1, 0..1);
		edge.end = closed.then_some(1);
		archive.object("t", 0, vec![edge]).await;
		let (broadcast, run) = serve(&archive.store).await;
		let mock = archive.store.inner();
		if read {
			let mut reader = follow(&broadcast, "t").await;
			assert_eq!(sequence(&mut reader).await, Some(1));
		}
		sleep(10 * REFRESH).await;
		if !closed {
			archive.object("t", 1, vec![frames(false, 1, 1..2)]).await;
		}
		for sequence in 2..50 {
			archive.object("t", 0, groups(&[sequence])).await;
		}
		archive.track("added", 0, false).await;
		archive.object("added", 0, groups(&[0])).await;
		mock.take();

		let mut reader = follow(&broadcast, "t").await;
		assert_eq!(sequence(&mut reader).await, Some(49), "closed {closed}, read {read}");
		let ops = mock.take();
		assert_eq!(lists(&ops).0, 1);
		let gets = object_gets(ops);
		let passed = |get: &&String| (2..49).any(|group| get.contains(&format!("rec/t/{group:019}-")));
		assert_eq!(
			gets.iter().find(passed),
			None,
			"a group passed over is only read when asked for"
		);

		let whole = if closed { 0..1 } else { 0..2 };
		assert_eq!(fetch(&broadcast, "t", 1).await.unwrap(), expected(false, 1, whole));
		assert_eq!(fetch(&broadcast, "t", 20).await.unwrap(), expected(false, 20, 0..1));
		assert!(!unserved(&broadcast, "added").await);

		for expected in 50..53 {
			archive.object("t", 0, groups(&[expected])).await;
			assert_eq!(sequence(&mut reader).await, Some(expected));
		}
		drop(reader);
		sleep(2 * REFRESH).await;
		mock.take();
		sleep(100 * REFRESH).await;
		assert_eq!(lists(&mock.take()), (0, 0));
		assert!(!run.is_finished());
	}
}

/// With nothing newer stored, a reader after a pause gets the same newest group again, and
/// follows it as it continues.
#[tokio::test(start_paused = true)]
async fn a_live_reader_after_a_pause_resumes_the_same_group() {
	for (closed, continued) in [(true, false), (false, false), (false, true)] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object("t", 0, groups(&[0])).await;
		let mut edge = frames(false, 1, 0..1);
		edge.end = closed.then_some(1);
		archive.object("t", 0, vec![edge]).await;
		let (broadcast, run) = serve(&archive.store).await;
		for _ in 0..3 {
			sleep(10 * REFRESH).await;
			let mut reader = follow(&broadcast, "t").await;
			let mut group = group(&mut reader).await.unwrap();
			assert_eq!(group.start, 1);
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload, "1/0");
		}
		sleep(10 * REFRESH).await;
		if continued {
			archive.object("t", 1, vec![frames(false, 1, 1..2)]).await;
		}
		let mut reader = follow(&broadcast, "t").await;
		let mut group = group(&mut reader).await.unwrap();
		assert_eq!(group.start, 1);
		if !closed {
			let last = if continued { 2 } else { 1 };
			archive.object("t", last, vec![frames(false, 1, last..last + 1)]).await;
			archive.object("t", 0, groups(&[2])).await;
			for index in 0..=last {
				let frame = timeout(3 * REFRESH, group.read_frame()).await.unwrap();
				assert_eq!(frame.unwrap().unwrap().payload, format!("1/{index}"));
			}
			assert!(group.read_frame().await.unwrap().is_none());
			assert_eq!(sequence(&mut reader).await, Some(2));
		}
		assert!(!run.is_finished());
	}
}

/// What a read asks for at or past the group a pause let go of waits for the listing its
/// arrival triggers, while older history is served without it.
#[tokio::test(start_paused = true)]
async fn a_read_past_a_pause_waits_for_its_listing() {
	let archive = Archive::new();
	archive.track("t", 0, true).await;
	for start in [1, 2] {
		let mut entry = timed(start, 0..1);
		entry.end = Some((start + 1) * 1000);
		archive.object("t", 0, vec![entry]).await;
	}
	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(sequence(&mut follow(&broadcast, "t").await).await, Some(2000));
	sleep(10 * REFRESH).await;
	for start in [3, 4, 5] {
		archive.object("t", 0, vec![timed(start, 0..1)]).await;
	}
	let key = layout::Start { group: 5000, frame: 0 }.name().unwrap();
	let gate = archive.store.inner().stall_gets(&key);
	let seek = |pts: u64| {
		let broadcast = broadcast.clone();
		tokio::spawn(async move {
			let track = broadcast.consume().track("t").unwrap();
			let range = from(pts).with_order(Order::Ascending);
			let subscription = Subscription::default().with_ranges([range]);
			let mut reader = track.subscribe(subscription).await.unwrap().ordered();
			sequence(&mut reader).await
		})
	};
	let (old, edge, new) = (seek(1500), seek(2500), seek(4500));
	sleep(REFRESH).await;
	assert!(old.is_finished() && !edge.is_finished() && !new.is_finished());
	gate.add_permits(1);
	assert_eq!(old.await.unwrap(), Some(1000));
	assert_eq!(edge.await.unwrap(), Some(2000));
	assert_eq!(new.await.unwrap(), Some(4000));
}

/// Retention pruning the open group's head, or a continuation nobody listed, during a pause
/// loses that group alone.
#[tokio::test(start_paused = true)]
async fn a_group_pruned_during_a_pause_drops_alone() {
	// A head still in the consumer's object cache meets the gap where the continuation was.
	for (pruned, cache) in [(0, 0), (1, 0), (1, 1 << 20)] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object("t", 0, groups(&[0])).await;
		archive.object("t", 0, groups(&[1])).await;
		let broadcast = broadcast::Info::new().produce();
		let (_indexes, run) = open(&archive.store, &broadcast, Config::default().with_cache(cache)).await;
		sleep(10 * REFRESH).await;
		for index in 1..4 {
			archive
				.object("t", index, vec![frames(false, 1, index..index + 1)])
				.await;
		}
		for frame in 0..=pruned {
			let name = layout::Start { group: 1, frame }.name().unwrap();
			archive
				.store
				.inner()
				.delete(&archive.dir("t").join(name))
				.await
				.unwrap();
		}
		let mut reader = follow(&broadcast, "t").await;
		sleep(2 * REFRESH).await;
		assert!(!run.is_finished(), "pruned {pruned}, cache {cache}");
		archive.object("t", 4, vec![frames(false, 1, 4..5)]).await;
		archive.object("t", 0, groups(&[2])).await;
		assert_eq!(sequence(&mut reader).await, Some(2), "pruned {pruned}, cache {cache}");
		not_found(fetch(&broadcast, "t", 1).await);
		assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), expected(false, 0, 0..1));
		assert!(!run.is_finished());
	}
}

/// Everything stored pruned during a pause, the group let go of is gone and the track follows on.
#[tokio::test(start_paused = true)]
async fn a_track_emptied_during_a_pause_follows_on() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0])).await;
	archive.object("t", 0, groups(&[1])).await;
	let broadcast = broadcast::Info::new().produce();
	let (_indexes, _run) = open(&archive.store, &broadcast, Config::default().with_cache(0)).await;
	assert_eq!(sequence(&mut follow(&broadcast, "t").await).await, Some(1));
	for emptied in [false, true] {
		sleep(10 * REFRESH).await;
		archive.prune("t", if emptied { 0 } else { 1 }).await;
		not_found(fetch(&broadcast, "t", 1).await);
	}
	archive.object("t", 0, groups(&[2])).await;
	let mut reader = follow(&broadcast, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(2));
}

/// Finishing an unread archive takes one last listing, then ends its tracks for later readers.
#[tokio::test(start_paused = true)]
async fn finishing_an_unread_archive_lists_it_once() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0])).await;
	let broadcast = broadcast::Info::new().produce();
	let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), Config::default())
		.await
		.unwrap();
	let finisher = consumer.finisher();
	let _run = tokio::spawn(consumer.run());
	sleep(10 * REFRESH).await;
	archive.object("t", 0, groups(&[1])).await;
	let mock = archive.store.inner();
	mock.take();
	finisher.finish();
	sleep(100 * REFRESH).await;
	assert_eq!(lists(&mock.take()).0, 1);
	let mut reader = subscribe(&broadcast, "t").await;
	for sequence in [0, 1] {
		assert_eq!(
			next(&mut reader).await,
			Some((sequence, expected(false, sequence, 0..1)))
		);
	}
	assert!(next(&mut reader).await.is_none());
	assert_eq!(lists(&mock.take()), (0, 0));
}

/// Read as groups arrive too, nothing older than the newest stored group reaches a live reader.
#[tokio::test(start_paused = true)]
async fn an_arrival_reader_after_a_pause_never_sees_the_old_edge() {
	for closed in [false, true] {
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		let mut edge = timed(1, 0..1);
		edge.end = closed.then_some(2000);
		archive.object("video", 0, vec![edge]).await;
		let (broadcast, _run) = serve(&archive.store).await;
		sleep(10 * REFRESH).await;
		stored(&archive, 2..50).await;
		let track = broadcast.consume().track("video").unwrap();
		let mut reader = track.subscribe(None).await.unwrap();
		let first = timeout(REFRESH, reader.recv_group()).await.unwrap();
		assert_eq!(first.unwrap().unwrap().start, 49_000);
		assert!(timeout(5 * REFRESH, reader.recv_group()).await.is_err());
	}
}

/// The newest object known before a pause is exempt from retention only while it is the newest,
/// so none of its groups, cached or stored, is served before the listing that says.
#[tokio::test(start_paused = true)]
async fn a_pause_never_serves_media_past_retention() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	archive.object("t", 0, groups(&[0, 1, 2])).await;
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_retention(HOUR);
	let (_indexes, _run) = open(&archive.store, &broadcast, config).await;
	assert_eq!(fetch(&broadcast, "t", 0).await.unwrap(), expected(false, 0, 0..1));
	for _ in 0..3 {
		clock.advance(REFRESH).unwrap();
		// Let the consumer take each interval in turn, on a clock only this test moves.
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	}
	clock.advance(2 * HOUR).unwrap();
	archive.object("t", 0, groups(&[3])).await;
	for sequence in 0..3 {
		not_found(fetch(&broadcast, "t", sequence).await);
	}
	let mut reader = follow(&broadcast, "t").await;
	assert_eq!(sequence(&mut reader).await, Some(3));
}

/// A finished archive whose newest object can't be read serves every group before it, then fails
/// rather than claim they were all, on both copies. The track still says where it ends.
#[tokio::test(start_paused = true)]
async fn a_finished_track_with_an_unreadable_end_serves_the_rest() {
	for v3 in [false, true] {
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		for pair in [[0, 1], [2, 3], [4, 5]] {
			let entries = pair.map(|sequence| Entry {
				end: Some(sequence * 1_000 + 900),
				..timed(sequence, 0..3)
			});
			archive
				.store_object("video", 0, entries.into(), v3.then(Vec::new))
				.await;
		}
		archive.end("video", End::Finish(At { group: 6_000, frame: 0 })).await;
		archive.complete().await;
		let bad = "rec/video/0000000000000004000-0000000000000000000";
		archive.store.inner().fail_gets(bad);

		let broadcast = broadcast::Info::new().produce();
		let _served = open(&archive.store, &broadcast, Config::default()).await;
		let all = || Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);

		let track = broadcast.consume().meta("video").unwrap();
		let mut reader = track.subscribe(all()).await.unwrap().ordered();
		for sequence in 0..4 {
			let group = timeout(5 * REFRESH, reader.next_group()).await.expect("answered");
			assert_eq!(group.unwrap().unwrap().start, sequence * 1_000, "v3 {v3} metadata");
		}
		let end = timeout(5 * REFRESH, reader.next_group()).await.expect("answered");
		assert!(end.is_err(), "v3 {v3} metadata");

		let track = broadcast.consume().track("video").unwrap();
		let mut reader = track.subscribe(all()).await.unwrap().ordered();
		for sequence in 0..4 {
			let group = timeout(5 * REFRESH, reader.next_group()).await.expect("answered");
			assert_eq!(group.unwrap().unwrap().start, sequence * 1_000, "v3 {v3}");
		}
		let end = timeout(5 * REFRESH, reader.next_group()).await.expect("answered");
		assert!(end.is_err(), "v3 {v3}");
		assert_eq!(reader.finished().await.unwrap().group, 6_000);
		assert_eq!(
			archive.store.inner().gets().iter().filter(|path| *path == bad).count(),
			// Each copy's feed, then each reader's, which in v3 also asks it what the hole below holds.
			4 + 2 * usize::from(v3),
			"v3 {v3}"
		);

		// The next reader asks the store again.
		archive.store.inner().heal_gets();
		assert_eq!(
			read_range(&broadcast, "video", from(0)).await,
			[0, 1_000, 2_000, 3_000, 4_000, 5_000],
			"v3 {v3}"
		);
	}
}

/// A track that never recorded its end can't say what an unreadable newest object holds, so its
/// readers fail rather than end before it, and the next one reads it all once the store recovers.
#[tokio::test(start_paused = true)]
async fn an_unended_track_never_ends_before_its_unreadable_newest_object() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	for pair in [[0, 1], [2, 3], [4, 5]] {
		let entries = pair.map(|sequence| timed(sequence, 0..3));
		archive.object("video", 0, entries.into()).await;
	}
	archive.complete().await;
	archive.store.inner().fail_gets("rec/video/0000000000000004000-");

	let broadcast = broadcast::Info::new().produce();
	let _served = open(&archive.store, &broadcast, Config::default()).await;
	let all = || Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
	let payload = async {
		let track = broadcast.consume().track("video")?;
		let mut reader = track.subscribe(all()).await?.ordered();
		while reader.next_group().await?.is_some() {}
		Ok::<_, moq_net::Error>(())
	};
	assert!(timeout(5 * REFRESH, payload).await.expect("answered").is_err());
	let headers = async {
		let track = broadcast.consume().meta("video")?;
		let mut reader = track.subscribe(all()).await?.ordered();
		while reader.next_group().await?.is_some() {}
		Ok::<_, moq_net::Error>(())
	};
	assert!(timeout(5 * REFRESH, headers).await.expect("answered").is_err());

	archive.store.inner().heal_gets();
	assert_eq!(
		read_range(&broadcast, "video", from(0)).await,
		[0, 1_000, 2_000, 3_000, 4_000, 5_000]
	);
}

/// A group whose end is in an unreadable object fails rather than end at what the object before it
/// holds, on both copies.
#[tokio::test(start_paused = true)]
async fn an_unreadable_continuation_never_cuts_its_group_short() {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	let ended = |sequence: u64, frames| Entry {
		end: Some(sequence * 1_000 + 900),
		..timed(sequence, frames)
	};
	archive.object("video", 0, vec![ended(0, 0..3), timed(1, 0..2)]).await;
	archive.object("video", 2, vec![ended(1, 2..4)]).await;
	archive.end("video", End::Finish(At { group: 2_000, frame: 0 })).await;
	archive.complete().await;
	let torn = "rec/video/0000000000000001000-0000000000000000002";
	archive.store.inner().fail_gets(torn);

	let broadcast = broadcast::Info::new().produce();
	let _served = open(&archive.store, &broadcast, Config::default()).await;
	let all = || Subscription::default().with_ranges([from(0).with_order(Order::Ascending)]);
	let wait = 5 * REFRESH;

	let track = broadcast.consume().track("video").unwrap();
	let mut reader = track.subscribe(all()).await.unwrap().ordered();
	let mut first = timeout(wait, reader.next_group()).await.unwrap().unwrap().unwrap();
	assert_eq!(first.start, 0);
	while timeout(wait, first.read_frame()).await.unwrap().unwrap().is_some() {}
	let ended = async {
		let Some(mut group) = reader.next_group().await? else {
			return Ok(());
		};
		while group.read_frame().await?.is_some() {}
		Ok::<_, moq_net::Error>(())
	};
	assert!(timeout(wait, ended).await.unwrap().is_err());

	let track = broadcast.consume().meta("video").unwrap();
	let mut reader = track.subscribe(all()).await.unwrap().ordered();
	assert_eq!(
		timeout(wait, reader.next_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap()
			.start,
		0
	);
	let ended = async {
		let Some(mut group) = reader.next_group().await? else {
			return Ok(());
		};
		while group.next_header().await?.is_some() {}
		Ok::<_, moq_net::Error>(())
	};
	assert!(timeout(wait, ended).await.unwrap().is_err());
}

/// A finished track's reader hears of an unreadable object in its range, wherever the object and
/// the range start, through an origin as well as directly, and reads all the others.
#[tokio::test(start_paused = true)]
async fn every_range_over_an_unreadable_object_fails_once_read() {
	for (bad, origin) in [(0, false), (0, true), (4_000, false), (4_000, true)] {
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		for pair in [[0, 1], [2, 3], [4, 5]] {
			let entries = pair.map(|sequence| Entry {
				end: Some(sequence * 1_000 + 1_000),
				..timed(sequence, 0..3)
			});
			archive.store_object("video", 0, entries.into(), Some(Vec::new())).await;
		}
		archive.end("video", End::Finish(At { group: 5_001, frame: 0 })).await;
		archive.complete().await;
		let object = format!("rec/video/{bad:019}-0000000000000000000");
		archive.store.inner().fail_gets(&object);

		let (origins, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let _driver = tokio::spawn(moq_net::clock::run(driver));
		let route = origins.route("rec", moq_net::origin::RouteOptions::hidden()).unwrap();
		let broadcast = route.broadcast().clone();
		let _served = open(&archive.store, &broadcast, Config::default()).await;
		route.announce().unwrap();
		let broadcast = match origin {
			true => origins.consume().request("rec", None).await.unwrap(),
			false => broadcast.consume(),
		};
		let lost = bad..bad + 2_000;
		for (start, from) in [
			(track::Start::Oldest, 0),
			(track::Start::Time(2_000), 2_000),
			(track::Start::Time(3_000), 3_000),
		] {
			let subscription =
				Subscription::default().with_ranges([track::Range::from(start).with_order(Order::Ascending)]);
			let track = broadcast.meta("video").unwrap();
			let mut reader = track.subscribe(subscription).await.unwrap().ordered();
			let mut read = Vec::new();
			let end = loop {
				match timeout(5 * REFRESH, reader.next_group()).await.expect("answered") {
					Ok(Some(group)) => read.push(group.start),
					end => break end.map(drop),
				}
			};
			let expected: Vec<_> = (from / 1_000..6)
				.map(|sequence| sequence * 1_000)
				.filter(|start| !lost.contains(start))
				.collect();
			assert_eq!(read, expected, "{bad} from {from}, origin {origin}");
			assert_eq!(end.is_err(), lost.end > from, "{bad} from {from}, origin {origin}");
		}
	}
}
