use moq_net::frame::Frame;
use std::collections::BTreeMap;

use bytes::Bytes;
use futures::TryStreamExt;
use kio::clock::sleep;
use moq_net::track::Position;
use moq_net::{Timescale, Timestamp, broadcast, track};
use object_store::ObjectStoreExt;
use tokio::task::JoinHandle;

use super::*;
use crate::Info;
use crate::layout::{At, Object, SkipRecord};
use crate::mock::Mock;

const SECOND: Duration = Duration::from_secs(1);

fn store() -> Store<Mock> {
	Store::new(Mock::memory(), "rec")
}

/// No flush or gap verdict lands unless a test waits for it.
fn config() -> Config {
	Config::default().with_duration(2 * SECOND).with_flush(100 * SECOND)
}

fn spawn(store: &Store<Mock>, broadcast: &broadcast::Producer, config: Config) -> JoinHandle<Result<()>> {
	tokio::spawn(Producer::new(store.clone(), broadcast.consume(), config).run())
}

/// A millisecond source track with no publisher max age, so the recorder reaches superseded
/// groups and only the publisher's verdict ends the wait for a missing one.
fn timed() -> track::Info {
	track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(None)
}

fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

/// Write a whole group of `(pts, payload)` frames, which starts at its first frame's pts.
fn group(track: &track::Producer, frames: &[(u64, &str)]) {
	let ((pts, payload), rest) = frames.split_first().expect("a group holds a frame");
	let mut group = track.append_group(Frame::new(ms(*pts), payload.to_string())).unwrap();
	for (pts, payload) in rest {
		group.write_frame(Frame::new(ms(*pts), payload.to_string())).unwrap();
	}
	group.finish().unwrap();
}

/// Let the producer catch up without moving time far.
async fn settle() {
	for _ in 0..10 {
		sleep(Duration::from_millis(1)).await;
	}
}

/// Wait for the producer to subscribe to `track`.
async fn subscribed(track: &track::Producer) {
	while track.subscription().is_none() {
		sleep(Duration::from_millis(1)).await;
	}
}

async fn finished(task: JoinHandle<Result<()>>) {
	kio::clock::timeout(Duration::from_secs(1000), task)
		.await
		.expect("the producer ends with its broadcast")
		.unwrap()
		.expect("the producer succeeds");
}

/// Every stored key under the prefix, relative to it.
async fn keys(store: &Store<Mock>) -> Vec<String> {
	let mut keys: Vec<String> = store
		.inner()
		.list(Some(store.prefix()))
		.map_ok(|meta| meta.location.as_ref().strip_prefix("rec/").unwrap().to_string())
		.try_collect()
		.await
		.unwrap();
	keys.sort();
	keys
}

async fn get(store: &Store<Mock>, key: &str) -> Option<Bytes> {
	let path = object_store::path::Path::parse(format!("rec/{key}")).unwrap();
	match store.inner().get(&path).await {
		Ok(got) => Some(got.bytes().await.unwrap()),
		Err(object_store::Error::NotFound { .. }) => None,
		Err(err) => panic!("{err}"),
	}
}

/// A track's objects by key name, in key order.
async fn objects(store: &Store<Mock>, track: &str, timed: bool) -> BTreeMap<String, Object> {
	let dir = format!("{}/", crate::path::encode_track(track).unwrap());
	let mut objects = BTreeMap::new();
	for key in keys(store).await {
		let Some(name) = key.strip_prefix(&dir) else {
			continue;
		};
		if name == layout::TRACK_INFO || name == layout::TRACK_END {
			continue;
		}
		let object = Object::decode(get(store, &key).await.unwrap(), timed).unwrap();
		objects.insert(name.to_string(), object);
	}
	objects
}

/// A track's skip-only records under `.skips/<track>/` by key name, in key order.
async fn skip_records(store: &Store<Mock>, track: &str) -> BTreeMap<String, SkipRecord> {
	let dir = format!("{}/{}/", layout::SKIPS_DIR, crate::path::encode_track(track).unwrap());
	let mut records = BTreeMap::new();
	for key in keys(store).await {
		let Some(name) = key.strip_prefix(&dir) else {
			continue;
		};
		let record = SkipRecord::decode(get(store, &key).await.unwrap()).unwrap();
		records.insert(name.to_string(), record);
	}
	records
}

/// Each object's entries as `(sequence, frames)`, where a frame is `pts/payload`.
fn contents(objects: &BTreeMap<String, Object>) -> Vec<Vec<(u64, Vec<String>)>> {
	objects
		.values()
		.map(|object| {
			object
				.entries
				.iter()
				.map(|entry| {
					let frames = entry
						.frames
						.iter()
						.map(|frame| {
							let payload = String::from_utf8(frame.payload.to_vec()).unwrap();
							match frame.timestamp {
								Some(pts) => format!("{pts}/{payload}"),
								None => payload,
							}
						})
						.collect();
					(entry.sequence, frames)
				})
				.collect()
		})
		.collect()
}

fn key(group: u64, frame: u64) -> String {
	format!("{group:019}-{frame:019}")
}

async fn end(store: &Store<Mock>, track: &str) -> Option<End> {
	let key = format!("{}/end", crate::path::encode_track(track).unwrap());
	get(store, &key).await.map(|bytes| End::decode(&bytes).unwrap())
}

async fn complete(store: &Store<Mock>) -> bool {
	get(store, layout::BROADCAST_END).await.is_some()
}

#[tokio::test(start_paused = true)]
async fn timed_objects_cut_at_group_boundaries_by_duration() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	for sequence in 0..5 {
		let pts = sequence * 1000;
		group(&video, &[(pts, "a"), (pts + 500, "b")]);
	}
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	settle().await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let objects = objects(&store, "video", true).await;
	assert_eq!(
		objects.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0), key(2000, 0), key(4000, 0)]
	);
	assert_eq!(
		contents(&objects)[0],
		[
			(0, vec!["0/a".to_string(), "500/b".to_string()]),
			(1000, vec!["1000/a".to_string(), "1500/b".to_string()]),
		]
	);
	let info = Info::decode(&get(&store, "video/.info").await.unwrap()).unwrap();
	assert_eq!(info.timescale, Some(Timescale::MILLI));
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 4001, frame: 0 }))
	);
	assert!(complete(&store).await);
}

/// A group created below one already stored is a gap, and never stalls the groups after it: the
/// recorder reads in key order, and the publisher's handler names what it lacks between the
/// groups it holds dropped.
#[tokio::test(start_paused = true)]
async fn a_late_group_is_a_gap_that_never_stalls_later_groups() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	// Held, so a group below the newest may still be created; it answers every miss as dropped.
	let writer = video.requests();
	let handler = writer.clone();
	tokio::spawn(async move {
		while let Ok(Some(fill)) = handler.requested_fill().await {
			fill.drop_groups(fill.start().group..fill.end());
		}
	});
	let group = |frames: &[(u64, &str)]| {
		let ((pts, payload), rest) = frames.split_first().unwrap();
		let mut group = writer.create_group(Frame::new(ms(*pts), payload.to_string())).unwrap();
		for (pts, payload) in rest {
			group.write_frame(Frame::new(ms(*pts), payload.to_string())).unwrap();
		}
		group.finish().unwrap();
	};
	let config = config().with_flush(SECOND);
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;

	group(&[(0, "a")]);
	group(&[(2000, "c")]);
	group(&[(3000, "d")]);
	settle().await;
	// Nothing waits on 1000, so every group is stored within the flush.
	sleep(SECOND + SECOND / 2).await;
	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [key(0, 0), key(2000, 0)]);
	assert_eq!(
		contents(&stored)[1],
		[(2000, vec!["2000/c".to_string()]), (3000, vec!["3000/d".to_string()]),]
	);

	// A group below the stored ones arrives too late and stays a gap.
	group(&[(1000, "b")]);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.len(), 2);
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 3001, frame: 0 }))
	);
}

#[tokio::test(start_paused = true)]
async fn an_oversized_timed_group_splits_into_ordered_unique_keys() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	// Timestamps repeat, as decode order allows; a group's never decrease.
	let frames = [
		(0, "0"),
		(1000, "1"),
		(2000, "2"),
		(2000, "3"),
		(2000, "4"),
		(4000, "5"),
		(4000, "6"),
	];
	group(&video, &frames);
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	settle().await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let objects = objects(&store, "video", true).await;
	assert_eq!(
		objects.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0), key(0, 2), key(0, 5)]
	);
	let stored: Vec<String> = contents(&objects)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	let expected: Vec<String> = frames.iter().map(|(pts, payload)| format!("{pts}/{payload}")).collect();
	assert_eq!(stored, expected);
	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 1, frame: 0 })));
}

/// An open untimed group is cut at each flush, so it never holds more than a flush of frames in
/// memory, and a stored object is never rewritten.
#[tokio::test(start_paused = true)]
async fn an_open_untimed_group_is_cut_at_each_flush() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let data = broadcast.create_track("data", track::Info::default()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&data).await;

	let mut open = data
		.append_group(Frame::new(moq_net::Timestamp::unscaled(0), "a"))
		.unwrap();
	settle().await;
	sleep(SECOND).await;
	let head = key(0, 0);
	let first = get(&store, &format!("data/{head}")).await.unwrap();

	open.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), "b"))
		.unwrap();
	settle().await;
	sleep(SECOND).await;
	assert_eq!(get(&store, &format!("data/{head}")).await.unwrap(), first);
	let stored = objects(&store, "data", false).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [head, key(0, 1)]);
	assert_eq!(
		contents(&stored),
		[[(0, vec!["a".to_string()])], [(0, vec!["b".to_string()])]]
	);

	open.finish().unwrap();
	let _data = data.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert_eq!(end(&store, "data").await, Some(End::Finish(At { group: 1, frame: 0 })));
	let info = Info::decode(&get(&store, "data/.info").await.unwrap()).unwrap();
	assert_eq!(info.timescale, None);
}

/// Without a flush due, an untimed group splits once its own run in an object lasts the duration
/// of wall clock, and the next group starts the next object past the duration.
#[tokio::test(start_paused = true)]
async fn an_untimed_group_splits_by_wall_clock() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let data = broadcast.create_track("data", track::Info::default()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&data).await;

	let mut open = data
		.append_group(Frame::new(moq_net::Timestamp::unscaled(0), "a"))
		.unwrap();
	for payload in ["b", "c", "d", "e"] {
		settle().await;
		sleep(SECOND / 2).await;
		open.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), payload))
			.unwrap();
	}
	settle().await;
	sleep(SECOND / 2).await;
	open.finish().unwrap();
	settle().await;
	sleep(2 * SECOND).await;
	data.append_group(Frame::new(moq_net::Timestamp::unscaled(1), "f"))
		.unwrap()
		.finish()
		.unwrap();
	settle().await;
	let _data = data.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "data", false).await;
	assert_eq!(
		stored.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0), key(0, 4), key(1, 0)]
	);
	let strings = |frames: &[&str]| frames.iter().map(|frame| frame.to_string()).collect::<Vec<_>>();
	assert_eq!(
		contents(&stored),
		[
			vec![(0, strings(&["a", "b", "c", "d"]))],
			vec![(0, strings(&["e"]))],
			vec![(1, strings(&["f"]))],
		]
	);
}

#[tokio::test(start_paused = true)]
async fn an_idle_track_is_flushed_within_the_bound() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;

	let mut open = video.append_group(Frame::new(ms(0), "a")).unwrap();
	settle().await;
	sleep(SECOND / 2).await;
	assert!(objects(&store, "video", true).await.is_empty());
	sleep(SECOND / 2).await;
	assert_eq!(
		objects(&store, "video", true).await.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0)]
	);

	// The open group continues in the next object.
	open.write_frame(Frame::new(ms(100), "b")).unwrap();
	open.finish().unwrap();
	settle().await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert_eq!(
		objects(&store, "video", true).await.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0), key(0, 1)]
	);
}

#[tokio::test(start_paused = true)]
async fn a_restart_mid_group_loses_and_duplicates_nothing() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let data = broadcast.create_track("data", track::Info::default()).unwrap();
	let config = config().with_flush(SECOND);
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;
	subscribed(&data).await;

	let mut timed_group = video.append_group(Frame::new(ms(0), "a")).unwrap();
	let mut untimed_group = data
		.append_group(Frame::new(moq_net::Timestamp::unscaled(0), "a"))
		.unwrap();
	timed_group.write_frame(Frame::new(ms(100), "b")).unwrap();
	untimed_group
		.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), "b"))
		.unwrap();
	settle().await;
	sleep(SECOND).await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());

	// Both groups grow while nothing records them.
	timed_group.write_frame(Frame::new(ms(200), "c")).unwrap();
	untimed_group
		.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), "c"))
		.unwrap();
	let task = spawn(&store, &broadcast, config);
	settle().await;
	timed_group.write_frame(Frame::new(ms(300), "d")).unwrap();
	untimed_group
		.write_frame(Frame::new(moq_net::Timestamp::unscaled(0), "d"))
		.unwrap();
	timed_group.finish().unwrap();
	untimed_group.finish().unwrap();
	settle().await;
	let _video = video.finish().unwrap();
	let _data = data.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [key(0, 0), key(0, 2)]);
	let frames: Vec<String> = contents(&stored)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["0/a", "100/b", "200/c", "300/d"]);

	// The untimed group continues in its own object too.
	let stored = objects(&store, "data", false).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [key(0, 0), key(0, 2)]);
	let frames: Vec<String> = contents(&stored)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["a", "b", "c", "d"]);
	assert!(complete(&store).await);
}

#[tokio::test(start_paused = true)]
async fn changed_properties_fail_the_resume() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(0, "a")]);
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	let video = video.finish().unwrap();
	drop(video);
	broadcast.close();
	finished(task).await;

	// Another identity, recorded under the same prefix, which only a missing `.end` allows.
	let store = Store::new(store.inner().fork(), "rec");
	store
		.inner()
		.delete(&object_store::path::Path::from("rec/.end"))
		.await
		.unwrap();
	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast
		.create_track("video", track::Info::default().with_timescale(Timescale::MICRO))
		.unwrap();
	let err = spawn(&store, &broadcast, config()).await.unwrap().unwrap_err();
	assert!(
		matches!(
			err,
			Error::TimescaleMismatch {
				existing: Some(Timescale::MILLI),
				intended: Some(Timescale::MICRO)
			}
		),
		"{err}"
	);
	// The refused run recorded nothing, so the stored end still stands.
	assert!(end(&store, "video").await.is_some());
}

/// A prefix in another format version, such as one a main build wrote before the format shipped,
/// is refused before anything is written to it.
#[tokio::test(start_paused = true)]
async fn another_version_fails_the_resume() {
	let store = store();
	let info = object_store::path::Path::from("rec/video/.info");
	let v4 = br#"{"version":4,"priority":0,"timescale":1000}"#;
	store.inner().put(&info, v4.as_ref().into()).await.unwrap();
	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast.create_track("video", timed()).unwrap();
	let err = spawn(&store, &broadcast, config()).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Version(4)), "{err}");
	assert_eq!(get(&store, "video/.info").await.as_deref(), Some(&v4[..]));
}

/// A foreign object beside the broadcast's `.end` is refused, even when the listing puts the
/// `.end` first.
#[tokio::test(start_paused = true)]
async fn a_foreign_object_beside_the_end_fails_the_resume() {
	let store = store();
	for key in ["rec/.end", "rec/stray"] {
		let path = object_store::path::Path::from(key);
		store.inner().put(&path, Vec::new().into()).await.unwrap();
	}
	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast.create_track("video", timed()).unwrap();
	let err = spawn(&store, &broadcast, config()).await.unwrap().unwrap_err();
	assert!(matches!(&err, Error::Path(path) if path.ends_with("stray")), "{err}");
}

#[tokio::test(start_paused = true)]
async fn track_names_stay_one_segment_through_a_resume() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let names = ["a/b", ".hidden", "end"];
	let tracks: Vec<_> = names
		.iter()
		.map(|name| broadcast.create_track(*name, track::Info::default()).unwrap())
		.collect();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	for track in &tracks {
		subscribed(track).await;
		track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(0), "x"))
			.unwrap()
			.finish()
			.unwrap();
	}
	settle().await;
	sleep(SECOND).await;
	task.abort();
	let _ = task.await;

	let stored = keys(&store).await;
	for dir in ["a%2Fb", "%2Ehidden", "end"] {
		assert!(stored.contains(&format!("{dir}/{}", key(0, 0))), "{stored:?}");
		assert!(stored.contains(&format!("{dir}/.info")), "{stored:?}");
	}

	// The resume parses each one back to its name and continues after its stored group.
	let task = spawn(&store, &broadcast, config());
	for track in &tracks {
		subscribed(track).await;
		drop(track.clone().finish().unwrap());
	}
	broadcast.close();
	finished(task).await;
	for name in names {
		assert_eq!(end(&store, name).await, Some(End::Finish(At { group: 1, frame: 0 })));
		assert_eq!(objects(&store, name, false).await.len(), 1);
	}
}

#[tokio::test(start_paused = true)]
async fn a_dvr_prunes_superseded_objects_after_its_window_and_grace() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let dvr = Dvr::new(2 * SECOND, SECOND);
	let task = spawn(&store, &broadcast, config().with_duration(SECOND).with_dvr(dvr));
	subscribed(&video).await;

	// Each group is its own object, closed when the next group starts.
	for sequence in 0..4 {
		group(&video, &[(sequence * 1000, "x")]);
		settle().await;
		sleep(SECOND).await;
	}
	// Object 0 was superseded when object 1 was stored, at 2s: it stays through 5s.
	let names =
		|objects: BTreeMap<String, Object>| objects.values().map(|o| o.start().unwrap().group).collect::<Vec<_>>();
	assert_eq!(names(objects(&store, "video", true).await), [0, 1000, 2000]);
	sleep(SECOND).await;
	settle().await;
	assert_eq!(names(objects(&store, "video", true).await), [1000, 2000]);
	sleep(3 * SECOND).await;
	settle().await;
	// The newest stored object is always kept.
	assert_eq!(names(objects(&store, "video", true).await), [2000]);

	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert_eq!(names(objects(&store, "video", true).await), [2000, 3000]);
	assert!(end(&store, "video").await.is_some());
}

#[tokio::test(start_paused = true)]
async fn dvr_keeps_the_last_media_and_its_late_end_across_restart() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let dvr = Dvr::new(2 * SECOND, SECOND);
	let config = config().with_flush(SECOND).with_dvr(dvr);
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;

	group(&video, &[(0, "old")]);
	sleep(2 * SECOND).await;
	let open = video.append_group(Frame::new(ms(1000), "a")).unwrap();
	sleep(2 * SECOND).await;
	let media = format!("video/{}", key(1000, 0));
	let bytes = get(&store, &media).await.unwrap();
	open.finish_at(1250).unwrap();

	let retained = [key(1000, 0), key(1000, 1)];
	sleep(4 * SECOND).await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&retained));
	assert_eq!(get(&store, &media).await.unwrap(), bytes);
	assert!(stored[&retained[1]].is_end_only());
	assert_eq!(stored[&retained[1]].entries[0].end, Some(1250));

	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	store.inner().take();
	let task = spawn(&store, &broadcast, config);
	sleep(4 * SECOND).await;
	assert!(objects(&store, "video", true).await.keys().eq(&retained));
	assert!(
		!store
			.inner()
			.take()
			.iter()
			.any(|op| matches!(op, crate::mock::Op::Put(_)))
	);

	group(&video, &[(2000, "b")]);
	sleep(5 * SECOND).await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&[key(2000, 0)]));
	assert_eq!(contents(&stored), [[(2000, vec!["2000/b".to_string()])]]);

	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_track_added_mid_recording_is_recorded() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	group(&video, &[(0, "v")]);
	settle().await;

	let audio = broadcast.create_track("audio", timed()).unwrap();
	subscribed(&audio).await;
	group(&audio, &[(0, "a")]);
	settle().await;
	let _video = video.finish().unwrap();
	let _audio = audio.finish().unwrap();
	broadcast.close();
	finished(task).await;

	assert_eq!(objects(&store, "audio", true).await.len(), 1);
	assert_eq!(objects(&store, "video", true).await.len(), 1);
	assert!(end(&store, "audio").await.is_some());
	assert!(complete(&store).await);
}

/// An archive records stream tracks only: a datagram track of the same name leaves no trace.
#[tokio::test(start_paused = true)]
async fn a_datagram_track_is_not_recorded() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let mut datagrams = broadcast
		.create_datagrams(
			"video",
			moq_net::datagram::Info::default().with_timescale(Timescale::MILLI),
		)
		.unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	datagrams
		.write(moq_net::datagram::Datagram::new(ms(0), "datagram"))
		.unwrap();
	group(&video, &[(0, "a")]);
	settle().await;
	datagrams.finish();
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	// The stream track's lone frame, and nothing of the datagram's.
	let video = objects(&store, "video", true).await;
	assert_eq!(contents(&video), [vec![(0, vec!["0/a".to_string()])]]);
}

#[tokio::test(start_paused = true)]
async fn markers_wait_for_the_listing_to_end() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	subscribed(&audio).await;

	group(&video, &[(0, "a")]);
	let mut last = video.append_group(Frame::new(ms(1000), "b")).unwrap();
	last.write_frame(Frame::new(ms(1100), "c")).unwrap();
	// A mid-group end: frames 0 and 1 of group 1000.
	video.finish_at(Position::new(1000, 2)).unwrap();
	last.finish().unwrap();
	settle().await;
	sleep(SECOND).await;
	// Ended, but a track re-added under the name would continue it.
	assert_eq!(end(&store, "video").await, None);
	assert!(!complete(&store).await);

	drop(audio);
	settle().await;
	assert_eq!(end(&store, "audio").await, None);

	broadcast.close();
	finished(task).await;
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 1000, frame: 2 }))
	);
	// A drop stores no end, and the broadcast still completes.
	assert_eq!(end(&store, "audio").await, None);
	assert!(complete(&store).await);
}

/// A track that drops unfinished keeps every group it stored, and stores no end.
#[tokio::test(start_paused = true)]
async fn a_dropped_run_stores_no_end() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	group(&video, &[(0, "a")]);
	group(&video, &[(1000, "b")]);
	settle().await;
	drop(video);
	settle().await;
	broadcast.close();
	finished(task).await;

	let frames: Vec<String> = contents(&objects(&store, "video", true).await)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["0/a", "1000/b"]);
	assert_eq!(end(&store, "video").await, None);
	assert!(complete(&store).await);
}

/// A run whose subscription is refused records nothing, so it keeps the end the track already
/// had.
#[tokio::test(start_paused = true)]
async fn a_refused_run_keeps_the_end_it_had() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	// The first run stays busy storing its group while the track is re-added.
	store.inner().hold_puts("video/0");
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	group(&video, &[(0, "a")]);
	let video = video.finish().unwrap();
	settle().await;
	drop(video);
	settle().await;

	// Listed again, but gone before the recorder subscribes to it.
	let video = broadcast.create_track("video", timed()).unwrap();
	settle().await;
	drop(video);
	settle().await;
	store.inner().release();
	settle().await;
	broadcast.close();
	finished(task).await;
	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 1, frame: 0 })));
	assert!(complete(&store).await);
}

#[tokio::test(start_paused = true)]
async fn a_re_added_track_continues_and_its_marker_records_the_last_run() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let first = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&first).await;
	group(&first, &[(0, "a")]);
	group(&first, &[(1000, "b")]);
	let first = first.finish().unwrap();
	settle().await;
	drop(first);
	settle().await;

	let second = broadcast.create_track("video", timed()).unwrap();
	subscribed(&second).await;
	group(&second, &[(2000, "c")]);
	settle().await;
	drop(second);
	settle().await;
	broadcast.close();
	finished(task).await;

	let frames: Vec<String> = contents(&objects(&store, "video", true).await)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["0/a", "1000/b", "2000/c"]);
	// The last run dropped, so the first run's end no longer stands.
	assert_eq!(end(&store, "video").await, None);
}

/// A re-added track that still holds the last group stored whole hands it back, since the next
/// run asks from one past it and a time start names the group containing that: it is passed
/// over rather than stored again.
#[tokio::test(start_paused = true)]
async fn a_re_added_track_holding_the_last_stored_group_stores_it_once() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let first = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&first).await;
	group(&first, &[(0, "a")]);
	group(&first, &[(1000, "b")]);
	let first = first.finish().unwrap();
	settle().await;
	drop(first);
	settle().await;

	let second = broadcast.create_track("video", timed()).unwrap();
	group(&second, &[(1000, "b")]);
	subscribed(&second).await;
	group(&second, &[(2000, "c")]);
	settle().await;
	let _second = second.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let frames: Vec<String> = contents(&objects(&store, "video", true).await)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["0/a", "1000/b", "2000/c"]);
}

/// A track re-added with other properties after it was listed is refused before any of its
/// frames is stored under the listed properties.
#[tokio::test(start_paused = true)]
async fn a_re_added_track_is_stored_under_its_own_properties() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let first = broadcast.create_track("video", timed().with_priority(1)).unwrap();
	store.inner().hold_puts("video/.info");
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	settle().await;
	drop(first);
	settle().await;

	let second = broadcast.create_track("video", timed().with_priority(2)).unwrap();
	group(&second, &[(0, "x")]);
	store.inner().release();
	settle().await;
	sleep(SECOND).await;
	settle().await;
	assert!(objects(&store, "video", true).await.is_empty());

	let _second = second.finish().unwrap();
	broadcast.close();
	let err = kio::clock::timeout(Duration::from_secs(1000), task)
		.await
		.unwrap()
		.unwrap()
		.unwrap_err();
	assert!(
		matches!(
			err,
			Error::Priority {
				existing: 1,
				intended: 2
			}
		),
		"{err}"
	);
	assert!(objects(&store, "video", true).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stopped_producer_writes_no_marker() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	group(&video, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	task.abort();
	let _ = task.await;
	let _video = video.finish().unwrap();
	broadcast.close();

	assert_eq!(objects(&store, "video", true).await.len(), 1);
	assert_eq!(end(&store, "video").await, None);
	assert!(!complete(&store).await);
}

#[tokio::test(start_paused = true)]
async fn a_completed_broadcast_records_nothing() {
	let store = store();
	store
		.inner()
		.put(&object_store::path::Path::from("rec/.end"), Default::default())
		.await
		.unwrap();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(0, "a")]);
	finished(spawn(&store, &broadcast, config())).await;
	assert_eq!(keys(&store).await, [".end"]);
	assert!(video.subscription().is_none());
}

/// A track that runs again no longer stands on the end an earlier session stored: when that run's
/// recorder stops before writing its own, a later session that never sees the track must not seal
/// the archive short of what it holds.
#[tokio::test(start_paused = true)]
async fn a_resumed_track_drops_its_stored_end() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	subscribed(&audio).await;
	group(&video, &[(0, "a")]);
	let _video = video.finish().unwrap();
	let _audio = audio.finish().unwrap();
	settle().await;
	broadcast.close();
	finished(task).await;
	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 1, frame: 0 })));
	// Reopened, as a broadcast that continues under the prefix.
	store
		.inner()
		.delete(&object_store::path::Path::from("rec/.end"))
		.await
		.unwrap();

	// Video grows past its stored end, then its recorder stops.
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	group(&video, &[(1000, "b")]);
	settle().await;
	task.abort();
	let _ = task.await;
	assert_eq!(end(&store, "video").await, None);

	// Audio finishes while video is never listed again, which leaves the archive open.
	let broadcast = broadcast::Info::new().produce();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&audio).await;
	let _audio = audio.finish().unwrap();
	settle().await;
	broadcast.close();
	finished(task).await;
	assert!(end(&store, "audio").await.is_some());
	assert!(!complete(&store).await);
}

#[tokio::test(start_paused = true)]
async fn a_track_that_ended_unseen_leaves_the_broadcast_open() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	subscribed(&audio).await;
	group(&audio, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	task.abort();
	let _ = task.await;

	// Audio ends while nothing records, so the resume never sees how.
	let audio = audio.finish().unwrap();
	drop(audio);
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert!(end(&store, "video").await.is_some());
	assert_eq!(end(&store, "audio").await, None);
	assert!(!complete(&store).await);
}

#[tokio::test(start_paused = true)]
async fn a_failed_put_fails_the_recording() {
	let store = store();
	store.inner().fail_puts("video/0");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(0, "a")]);
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	let err = task.await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Store(_)), "{err}");
	assert_eq!(keys(&store).await, ["video/.info"]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_resume_listing_writes_nothing() {
	let store = store();
	store
		.put_info(
			"video",
			&Info::new(0, Some(Timescale::MILLI)).unwrap(),
			object_store::PutMode::Create,
		)
		.await
		.unwrap();
	store.inner().fail_lists();
	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast.create_track("video", timed()).unwrap();
	store.inner().take();
	let err = spawn(&store, &broadcast, config()).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Store(_)), "{err}");
	let ops = store.inner().take();
	assert!(!ops.iter().any(|op| matches!(op, crate::mock::Op::Put(_))), "{ops:?}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_prune_fails_the_dvr() {
	let store = store();
	store.inner().fail_deletes("video/");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let dvr = Dvr::new(SECOND, Duration::ZERO);
	let task = spawn(&store, &broadcast, config().with_duration(SECOND).with_dvr(dvr));
	subscribed(&video).await;
	for sequence in 0..3 {
		group(&video, &[(sequence * 1000, "x")]);
	}
	settle().await;
	sleep(2 * SECOND).await;
	let err = task.await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Store(_)), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_stalled_put_holds_only_its_track() {
	let store = store();
	store.inner().hold_puts("video/0");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	subscribed(&audio).await;
	group(&video, &[(0, "v")]);
	group(&audio, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	settle().await;
	assert_eq!(objects(&store, "audio", true).await.len(), 1);
	assert!(objects(&store, "video", true).await.is_empty());

	store.inner().release();
	let _video = video.finish().unwrap();
	let _audio = audio.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert_eq!(objects(&store, "video", true).await.len(), 1);
	assert!(complete(&store).await);
}

/// On a store without conditional create, which refuses a missing key's GET rather than report it
/// Not Found, an exclusive producer records and resumes, never rewriting the stored `.info`, while
/// a create-only one fails rather than fall back.
#[tokio::test(start_paused = true)]
async fn an_exclusive_producer_records_and_resumes_without_conditional_create() {
	let store = store();
	store.inner().no_create().deny_missing();
	// Shares the objects but reports a missing key as Not Found.
	let view = Store::new(store.inner().fork(), "rec");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(0, "a")]);

	let err = spawn(&store, &broadcast, config()).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Store(_)), "{err}");
	assert!(keys(&store).await.is_empty());

	let config = config().with_flush(SECOND).with_exclusive(true);
	let task = spawn(&store, &broadcast, config.clone());
	settle().await;
	sleep(SECOND).await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	assert_eq!(
		keys(&store).await,
		["video/.info".to_string(), format!("video/{}", key(0, 0))]
	);

	// A member a newer writer added survives the resume.
	let info = br#"{"version":2,"priority":0,"timescale":1000,"added":true}"#;
	let info_path = object_store::path::Path::from("rec/video/.info");
	store
		.inner()
		.fork()
		.put(&info_path, info.to_vec().into())
		.await
		.unwrap();

	group(&video, &[(1000, "b")]);
	let task = spawn(&store, &broadcast, config);
	settle().await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [key(0, 0), key(1000, 0)]);
	let frames: Vec<String> = contents(&stored)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect();
	assert_eq!(frames, ["0/a", "1000/b"]);
	assert_eq!(get(&view, "video/.info").await.unwrap(), &info[..]);
	assert_eq!(
		end(&view, "video").await,
		Some(End::Finish(At { group: 1001, frame: 0 }))
	);
	assert!(complete(&view).await);
}

/// Write a whole group through `requests`, leaving surrounding keys untouched.
fn req_group(req: &track::Requests, frames: &[(u64, &str)]) {
	let ((pts, payload), rest) = frames.split_first().expect("a group holds a frame");
	let mut group = req.create_group(Frame::new(ms(*pts), payload.to_string())).unwrap();
	for (pts, payload) in rest {
		group.write_frame(Frame::new(ms(*pts), payload.to_string())).unwrap();
	}
	group.finish().unwrap();
}

/// Default producers still write v2 objects and no skip-only records during the expand-before-contract rollout.
#[tokio::test(start_paused = true)]
async fn default_writer_stays_v2_and_writes_no_skip_records() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;

	req.skip_groups(0..100);
	req_group(&req, &[(100, "a")]);
	req.skip_groups(101..200);
	req_group(&req, &[(200, "b")]);
	req.skip_groups(201..300);
	video.finish_at(Position::group(300)).unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.len(), 1);
	for (name, object) in &stored {
		assert_eq!(object.skips, None, "default object must encode as v2");
		let raw = get(&store, &format!("video/{name}")).await.unwrap();
		assert_eq!(raw[0], 2);
	}
	assert!(skip_records(&store, "video").await.is_empty());
}

/// A v3 producer stores inline skip runs inside media objects, including multiple runs interrupted by a drop.
#[tokio::test(start_paused = true)]
async fn v3_inline_skips_preserve_runs_interrupted_by_drops() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let task = spawn(&store, &broadcast, config().with_version(3));
	subscribed(&video).await;

	req.skip_groups(0..100);
	req_group(&req, &[(100, "a")]);
	req.skip_groups(101..150);
	req.drop_groups(150..160).unwrap();
	req.skip_groups(160..200);
	req_group(&req, &[(200, "b")]);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.len(), 1);
	let object = stored.values().next().unwrap();
	assert_eq!(object.skips, Some(vec![0..100, 101..150, 160..200]));
	assert!(skip_records(&store, "video").await.is_empty());
}

/// Trailing skips batch into one skip-only record per flush interval and flush at track end,
/// including a track with only skips and no media objects.
#[tokio::test(start_paused = true)]
async fn v3_trailing_skips_flush_on_idle_and_track_end() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let video_req = video.requests();
	let mut empty = broadcast.create_track("empty", timed()).unwrap();
	let empty_req = empty.requests();
	let cfg = config().with_flush(2 * SECOND).with_version(3);
	let task = spawn(&store, &broadcast, cfg);
	subscribed(&video).await;
	subscribed(&empty).await;

	req_group(&video_req, &[(0, "a")]);
	settle().await;
	sleep(2 * SECOND).await;
	assert_eq!(objects(&store, "video", true).await.len(), 1);

	// Several skip messages within one flush interval batch into a single skip-only record,
	// leaving an intervening drop out of the skip table.
	video_req.skip_groups(1..20);
	video_req.skip_groups(20..50);
	video_req.drop_groups(50..55).unwrap();
	video_req.skip_groups(55..60);
	settle().await;
	assert!(skip_records(&store, "video").await.is_empty());
	sleep(2 * SECOND).await;

	let first = skip_records(&store, "video").await;
	assert_eq!(first.len(), 1);
	assert_eq!(first[&layout::skip_name(0).unwrap()].skips, vec![1..50, 55..60]);

	// Trailing skips right before track end flush into the next skip-only record.
	video_req.skip_groups(60..100);
	video.finish_at(Position::group(100)).unwrap();

	// A track with only skips and no media groups persists its skips too.
	empty_req.skip_groups(0..10);
	empty.finish_at(Position::group(10)).unwrap();

	broadcast.close();
	finished(task).await;

	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 2);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![1..50, 55..60]);
	assert_eq!(records[&layout::skip_name(1).unwrap()].skips, vec![60..100]);
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 100, frame: 0 }))
	);

	assert!(objects(&store, "empty", true).await.is_empty());
	let empty_skips = skip_records(&store, "empty").await;
	assert_eq!(empty_skips.len(), 1);
	assert_eq!(empty_skips[&layout::skip_name(0).unwrap()].skips, vec![0..10]);
	assert_eq!(
		end(&store, "empty").await,
		Some(End::Finish(At { group: 10, frame: 0 }))
	);
}

/// A late skip overriding an earlier drop below an already-flushed group is persisted in a
/// skip-only record even while a later group is still open and being read.
#[tokio::test(start_paused = true)]
async fn v3_late_skip_after_flush_persists_while_group_open() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let cfg = config().with_duration(SECOND).with_flush(2 * SECOND).with_version(3);
	let task = spawn(&store, &broadcast, cfg);
	subscribed(&video).await;

	req_group(&req, &[(0, "a")]);
	req.drop_groups(1..500).unwrap();
	req_group(&req, &[(500, "b")]);
	req.drop_groups(501..2000).unwrap();
	// Group 2000 exceeds the 1s object duration, cutting and flushing the object holding [0, 500].
	let mut open = req.create_group(Frame::new(ms(2000), "c0")).unwrap();
	settle().await;
	assert_eq!(objects(&store, "video", true).await.len(), 1);

	// While group 2000 is still open, a late skip overrides part of the earlier drop below 500.
	req.skip_groups(100..300);
	settle().await;
	sleep(2 * SECOND).await;

	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![100..300]);

	open.write_frame(Frame::new(ms(2100), "c1")).unwrap();
	open.finish().unwrap();
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(
		stored.keys().cloned().collect::<Vec<_>>(),
		[key(0, 0), key(2000, 0), key(2000, 1)]
	);
	for object in stored.values() {
		assert_eq!(object.skips, Some(Vec::new()));
	}
}

/// A skip below a continuation object (`frame_start > 0`) cannot ride inline on that object and is
/// written to a skip-only record instead, while skips after its first entry still ride inline.
#[tokio::test(start_paused = true)]
async fn v3_skip_below_continuation_writes_skip_record() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let cfg = config().with_duration(5 * SECOND).with_flush(SECOND).with_version(3);
	let task = spawn(&store, &broadcast, cfg);
	subscribed(&video).await;

	req.drop_groups(0..100).unwrap();
	let mut open = req.create_group(Frame::new(ms(100), "a0")).unwrap();
	settle().await;
	// Flush frame 0 of group 100 so frame 1 opens a continuation object (`frame_start = 1`).
	sleep(SECOND).await;
	assert_eq!(objects(&store, "video", true).await.len(), 1);

	// Late skip below 100, then frame 1 of group 100, then in-order skip 101..200 and group 200.
	req.skip_groups(20..80);
	open.write_frame(Frame::new(ms(150), "a1")).unwrap();
	open.finish().unwrap();
	req.skip_groups(101..200);
	req_group(&req, &[(200, "b0")]);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.keys().cloned().collect::<Vec<_>>(), [key(100, 0), key(100, 1)]);
	assert_eq!(stored[&key(100, 0)].skips, Some(Vec::new()));
	assert_eq!(stored[&key(100, 1)].frame_start, 1);
	assert_eq!(stored[&key(100, 1)].skips, Some(std::iter::once(101..200).collect()));

	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![20..80]);
}

/// Restarting a v3 producer continues skip-only sequence numbers past stored ones without conflict.
#[tokio::test(start_paused = true)]
async fn v3_restart_continues_skip_sequence_without_conflict() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let cfg = config().with_flush(SECOND).with_version(3);

	let task = spawn(&store, &broadcast, cfg.clone());
	subscribed(&video).await;
	req_group(&req, &[(0, "a")]);
	req.skip_groups(1..10);
	settle().await;
	sleep(SECOND).await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	assert_eq!(
		skip_records(&store, "video").await[&layout::skip_name(0).unwrap()].skips,
		vec![1..10]
	);

	// Resume on the same store: new skips take sequence 1 without colliding with sequence 0.
	let task = spawn(&store, &broadcast, cfg);
	settle().await;
	req.skip_groups(10..20);
	video.finish_at(Position::group(20)).unwrap();
	broadcast.close();
	finished(task).await;

	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 2);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![1..10]);
	assert_eq!(records[&layout::skip_name(1).unwrap()].skips, vec![1..20]);
}

/// DVR ties each skip-only record's retention to the media timeline it covers rather than
/// superseding it at write time or on unrelated media closes.
#[tokio::test(start_paused = true)]
async fn v3_dvr_ties_skip_retention_to_media_timeline() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let dvr = Dvr::new(2 * SECOND, SECOND);
	let cfg = config()
		.with_duration(SECOND)
		.with_flush(SECOND)
		.with_dvr(dvr)
		.with_version(3);
	let task = spawn(&store, &broadcast, cfg);
	subscribed(&video).await;

	// Flush M0 at group 0.
	req_group(&req, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	assert_eq!(objects(&store, "video", true).await.len(), 1);

	// Trailing skip 500..900 (high = 899) flushes as skip record 0.
	req.skip_groups(500..900);
	settle().await;
	sleep(SECOND).await;
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(0).unwrap()]
	);

	// Media M1 (group 100) closes (superseding M0 at last=0) and does NOT pass high=899.
	// Skip record 0 must stay retained even well past window + grace.
	req.drop_groups(1..100).unwrap();
	req_group(&req, &[(100, "b")]);
	settle().await;
	sleep(SECOND).await;
	sleep(5 * SECOND).await;
	assert_eq!(
		objects(&store, "video", true).await.keys().cloned().collect::<Vec<_>>(),
		[key(100, 0)]
	);
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(0).unwrap()]
	);

	// Media M2 (group 1500) closes (superseding M1 at last=100); M2 is now `newest`, covering the
	// hole 500..900 right before M2, so skip record 0 is STILL not superseded!
	req.drop_groups(101..500).unwrap();
	req.drop_groups(900..1500).unwrap();
	req_group(&req, &[(1500, "c")]);
	settle().await;
	sleep(SECOND).await;

	// A late skip 200..400 (high = 399) arrives while M2 (last=1500) is `newest` and flushes as
	// skip record 1. Neither record 0 nor record 1 is superseded while M2 stays `newest`!
	req.skip_groups(200..400);
	settle().await;
	sleep(SECOND).await;
	sleep(5 * SECOND).await;
	assert_eq!(
		objects(&store, "video", true).await.keys().cloned().collect::<Vec<_>>(),
		[key(1500, 0)]
	);
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(0).unwrap(), layout::skip_name(1).unwrap()]
	);

	// Media M3 (group 3000) closes, superseding M2 (last = 1500 > 899 and > 399).
	// After window + grace, M2 and skip record 0 are pruned, while skip record 1 stays as the
	// highest-sequence high-water mark so `next_skip` cannot wrap.
	req.drop_groups(1501..3000).unwrap();
	req_group(&req, &[(3000, "d")]);
	settle().await;
	sleep(SECOND).await;
	sleep(4 * SECOND).await;
	assert_eq!(
		objects(&store, "video", true).await.keys().cloned().collect::<Vec<_>>(),
		[key(3000, 0)]
	);
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(1).unwrap()]
	);

	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}

/// DVR retains the highest-sequence skip-only record after pruning older ones, so restarting the
/// producer continues `next_skip` monotonically and never reuses sequence 0.
#[tokio::test(start_paused = true)]
async fn v3_dvr_retains_highest_skip_sequence_across_pruning_and_restart() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let dvr = Dvr::new(2 * SECOND, SECOND);
	let cfg = config()
		.with_duration(SECOND)
		.with_flush(SECOND)
		.with_dvr(dvr)
		.with_version(3);
	let task = spawn(&store, &broadcast, cfg.clone());
	subscribed(&video).await;

	// Produce three skip-only records (0, 1, 2), each followed by media that later supersedes it.
	req_group(&req, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	req.skip_groups(1..10);
	settle().await;
	sleep(SECOND).await;

	req.drop_groups(10..1000).unwrap();
	req_group(&req, &[(1000, "b")]);
	settle().await;
	sleep(SECOND).await;
	req.skip_groups(1001..1010);
	settle().await;
	sleep(SECOND).await;

	req.drop_groups(1010..2000).unwrap();
	req_group(&req, &[(2000, "c")]);
	settle().await;
	sleep(SECOND).await;
	req.skip_groups(2001..2010);
	settle().await;
	sleep(SECOND).await;

	// Media at 3000 and 4000 supersede all earlier media including the object past 2010.
	req.drop_groups(2010..3000).unwrap();
	req_group(&req, &[(3000, "d")]);
	settle().await;
	sleep(SECOND).await;
	req.drop_groups(3001..4000).unwrap();
	req_group(&req, &[(4000, "e")]);
	settle().await;
	sleep(SECOND).await;

	// Wait past DVR window + grace: skip records 0 and 1 are pruned, while record 2 stays as the
	// sequence high-water mark.
	sleep(5 * SECOND).await;
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(2).unwrap()]
	);

	// Restart the producer on the same prefix.
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());

	let task = spawn(&store, &broadcast, cfg);
	settle().await;
	req.skip_groups(4001..4050);
	settle().await;
	sleep(SECOND).await;

	// New skip record takes sequence 3 (never wrapping to 0), and once newer media supersedes the
	// resumed `newest` (4000), old record 2 is pruned after the DVR window while record 3 stays.
	assert!(
		skip_records(&store, "video")
			.await
			.contains_key(&layout::skip_name(3).unwrap())
	);
	req.drop_groups(4050..5000).unwrap();
	req_group(&req, &[(5000, "f")]);
	settle().await;
	sleep(SECOND).await;
	sleep(5 * SECOND).await;
	assert_eq!(
		skip_records(&store, "video").await.keys().cloned().collect::<Vec<_>>(),
		[layout::skip_name(3).unwrap()]
	);

	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}
