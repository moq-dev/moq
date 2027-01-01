use moq_net::frame::Frame;
use std::collections::BTreeMap;

use bytes::Bytes;
use futures_util::TryStreamExt;
use kio::clock::sleep;
use moq_net::track::Position;
use moq_net::{Timescale, Timestamp, broadcast, track};
use object_store::ObjectStoreExt;
use tokio::task::JoinHandle;

use super::track::{CEILING, TARGET};
use super::*;
use crate::Info;
use crate::layout::{At, Object, SkipRecord};
use crate::mock::Mock;

const SECOND: Duration = Duration::from_secs(1);

mod memory;

fn store() -> Store<Mock> {
	Store::new(Mock::memory(), "rec")
}

/// No flush or gap verdict lands unless a test waits for it, and the tightest budget changes
/// nothing for tracks that fit in it.
fn config() -> Config {
	let budget = budget::Budget::new(budget::Limits::new(budget::MIN)).unwrap();
	Config::default()
		.with_duration(2 * SECOND)
		.with_flush(100 * SECOND)
		.with_budget(budget.group("test"))
}

fn spawn(store: &Store<Mock>, broadcast: &broadcast::Producer, config: Config) -> JoinHandle<Result<Summary>> {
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

async fn finished(task: JoinHandle<Result<Summary>>) -> Summary {
	kio::clock::timeout(Duration::from_secs(1000), task)
		.await
		.expect("the producer ends with its broadcast")
		.unwrap()
		.expect("the producer succeeds")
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
		let record = SkipRecord::decode(&get(store, &key).await.unwrap()).unwrap();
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
async fn tiny_groups_batch_past_duration_until_the_wall_clock_flush() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_flush(4 * SECOND));
	subscribed(&video).await;
	for sequence in 0..5 {
		let pts = sequence * 1000;
		group(&video, &[(pts, "a"), (pts + 500, "b")]);
	}
	settle().await;
	sleep(2 * SECOND).await;
	assert!(objects(&store, "video", true).await.is_empty());
	sleep(2 * SECOND).await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&[key(0, 0)]));
	assert_eq!(stored[&key(0, 0)].entries.len(), 5);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;

	let info = Info::decode(&get(&store, "video/.info").await.unwrap()).unwrap();
	assert_eq!(info.timescale, Some(Timescale::MILLI));
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 4001, frame: 0 }))
	);
	assert!(complete(&store).await);
}

/// A configured start skips every earlier group of its track, also after a restart that found
/// only its `.info`, and leaves other tracks recording every group.
#[tokio::test(start_paused = true)]
async fn a_started_track_skips_the_groups_before_its_start() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	for sequence in 0..2 {
		let pts = sequence * 1000;
		group(&video, &[(pts, "v")]);
		group(&audio, &[(pts, "a")]);
	}
	let config = config().with_start("video", 2000);
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;
	settle().await;
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	assert!(
		get(&store, "video/.info").await.is_some(),
		"the restart resumes the track"
	);

	let task = spawn(&store, &broadcast, config);
	for sequence in 2..4 {
		let pts = sequence * 1000;
		group(&video, &[(pts, "v")]);
		group(&audio, &[(pts, "a")]);
	}
	settle().await;
	let (_video, _audio) = (video.finish().unwrap(), audio.finish().unwrap());
	broadcast.close();
	finished(task).await;

	let frames = |objects: BTreeMap<String, Object>| -> Vec<String> {
		contents(&objects)
			.into_iter()
			.flatten()
			.flat_map(|(_, frames)| frames)
			.collect()
	};
	assert_eq!(frames(objects(&store, "video", true).await), ["2000/v", "3000/v"]);
	assert_eq!(
		frames(objects(&store, "audio", true).await),
		["0/a", "1000/a", "2000/a", "3000/a"]
	);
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
	assert!(stored.keys().eq(&[key(0, 0)]));
	assert_eq!(
		contents(&stored)[0],
		[
			(0, vec!["0/a".to_string()]),
			(2000, vec!["2000/c".to_string()]),
			(3000, vec!["3000/d".to_string()])
		]
	);

	// A group below the stored ones arrives too late and stays a gap.
	group(&[(1000, "b")]);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let stored = objects(&store, "video", true).await;
	assert_eq!(stored.len(), 1);
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 3001, frame: 0 }))
	);
}

#[tokio::test(start_paused = true)]
async fn a_timed_group_past_the_duration_waits_for_the_next_group() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	// Timestamps repeat, as decode order allows; a group's never decrease.
	let large = "x".repeat(TARGET);
	let frames = [
		(0, large.as_str()),
		(1000, "1"),
		(2000, large.as_str()),
		(2000, "3"),
		(4000, "4"),
		(4000, "5"),
	];
	group(&video, &frames);
	group(&video, &[(5000, "next")]);
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	settle().await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&[key(0, 0)]), "the next group cuts at once");
	let expected: Vec<String> = frames.iter().map(|(pts, payload)| format!("{pts}/{payload}")).collect();
	assert_eq!(stored_frames(&store, "video").await, expected);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert!(
		objects(&store, "video", true)
			.await
			.keys()
			.eq(&[key(0, 0), key(5000, 0)])
	);
}

/// Frames arrive up to 200 ms late, so the wall clock never lines up with a keyframe and often
/// runs the duration out mid-group. Every object still holds whole groups.
#[tokio::test(start_paused = true)]
async fn jittered_arrivals_never_split_a_group() {
	const FPS: u64 = 30;
	const GROUPS: u64 = 12;
	// Untimed groups have only the jittered clock to cut by.
	for (timescale, seconds) in [(true, 2), (true, 1), (false, 1)] {
		for seed in 1..=8u64 {
			let store = store();
			let broadcast = broadcast::Info::new().produce();
			let info = if timescale { timed() } else { track::Info::default() };
			let video = broadcast.create_track("video", info).unwrap();
			let task = spawn(&store, &broadcast, Config::default());
			subscribed(&video).await;

			let payload = Bytes::from(vec![1; TARGET / FPS as usize + 1]);
			let base = kio::clock::now();
			let mut random = seed;
			let mut open: Option<moq_net::group::Producer> = None;
			for i in 0..GROUPS * seconds * FPS {
				let pts = i * 1000 / FPS;
				random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
				let late = (random >> 33) % 200;
				kio::clock::sleep_until(base.saturating_add(Duration::from_millis(pts + late))).await;
				let at = if timescale {
					ms(pts)
				} else {
					Timestamp::unscaled(i / (seconds * FPS))
				};
				let frame = Frame::new(at, payload.clone());
				if i % (seconds * FPS) == 0 {
					if let Some(open) = open.take() {
						open.finish().unwrap();
					}
					open = Some(video.append_group(frame).unwrap());
				} else {
					open.as_mut().unwrap().write_frame(frame).unwrap();
				}
			}
			open.unwrap().finish().unwrap();
			let _video = video.finish().unwrap();
			broadcast.close();
			finished(task).await;

			let case = format!("timed {timescale}, {seconds} s groups, seed {seed}");
			let stored = objects(&store, "video", timescale).await;
			let groups: usize = stored.values().map(|object| object.entries.len()).sum();
			assert_eq!(groups as u64, GROUPS, "{case}: a group spans objects");
			for object in stored.values() {
				assert_eq!(object.frame_start, 0, "{case}");
				assert!(
					object.entries.len() as u64 * seconds <= 3,
					"{case}: cut near the duration"
				);
				for entry in &object.entries {
					assert_eq!(entry.frames.len() as u64, seconds * FPS, "{case}");
				}
			}
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_frame_that_fills_an_overdue_object_keeps_its_group_end_inline() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	let mut open = video.append_group(Frame::new(ms(0), "x")).unwrap();
	open.write_frame(Frame::new(ms(2000), vec![1; TARGET - 1])).unwrap();
	open.finish_at(2001).unwrap();
	group(&video, &[(2001, "next")]);
	settle().await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&[key(0, 0)]));
	assert_eq!(stored[&key(0, 0)].entries[0].frames.len(), 2);
	assert_eq!(stored[&key(0, 0)].entries[0].end, Some(2001));
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}

/// A 60-frame GOP at 29.97 fps ends just after the default target duration.
#[tokio::test(start_paused = true)]
async fn the_duration_does_not_race_a_timed_group_end() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, Config::default());
	subscribed(&video).await;
	let open = video.append_group(Frame::new(ms(0), vec![1; TARGET])).unwrap();
	settle().await;
	sleep(Duration::from_millis(2002)).await;
	assert!(objects(&store, "video", true).await.is_empty());
	open.finish_at(2002).unwrap();
	group(&video, &[(2002, "next")]);
	settle().await;
	let stored = objects(&store, "video", true).await;
	assert!(stored.keys().eq(&[key(0, 0)]));
	assert_eq!(stored[&key(0, 0)].entries[0].end, Some(2002));
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}

/// The last frame would fit if we counted payloads alone. Charge the table too,
/// and use the inflated length even though these frames compress down to a few KiB.
#[tokio::test(start_paused = true)]
async fn compressed_frames_with_frozen_time_cut_before_the_ceiling() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let track = broadcast
		.create_track("data", timed().with_compression(track::Compression::Deflate))
		.unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&track).await;
	let payload = Bytes::from(vec![7; 2 * 1024 * 1024]);
	let frame = || Frame::new(ms(0), payload.clone());
	let mut open = track.append_group(frame()).unwrap();
	for _ in 1..16 {
		open.write_frame(frame()).unwrap();
	}
	settle().await;
	let first = get(&store, &format!("data/{}", key(0, 0))).await.unwrap();
	assert!(first.len() <= CEILING);
	let object = Object::decode(first, true).unwrap();
	assert_eq!(object.entries[0].frames.len(), 15);
	assert!(object.entries[0].frames.iter().all(|frame| frame.payload == payload));
	assert_eq!(object.entries[0].end, None);

	open.finish_at(1).unwrap();
	let _track = track.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let stored = objects(&store, "data", true).await;
	assert!(stored.keys().eq(&[key(0, 0), key(0, 15)]));
	let last = &stored[&key(0, 15)].entries[0];
	assert_eq!(last.frames.len(), 1);
	assert_eq!(last.frames[0].payload, payload);
	assert_eq!(last.end, Some(1));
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

/// Wall time past the duration leaves an open untimed group whole: the next group cuts it, and
/// one that never ends splits only at the flush deadline.
#[tokio::test(start_paused = true)]
async fn a_large_untimed_group_waits_for_the_next_group_or_the_flush() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let data = broadcast.create_track("data", track::Info::default()).unwrap();
	let task = spawn(&store, &broadcast, Config::default());
	subscribed(&data).await;
	let at = Timestamp::unscaled(0);
	let mut open = data.append_group(Frame::new(at, vec![1; TARGET])).unwrap();
	settle().await;
	sleep(3 * SECOND).await;
	open.write_frame(Frame::new(at, "tail")).unwrap();
	settle().await;
	assert!(objects(&store, "data", false).await.is_empty());
	open.finish().unwrap();
	let at = Timestamp::unscaled(1);
	let mut open = data.append_group(Frame::new(at, vec![1; TARGET])).unwrap();
	settle().await;
	let stored = objects(&store, "data", false).await;
	assert!(stored.keys().eq(&[key(0, 0)]));
	assert_eq!(stored[&key(0, 0)].entries[0].frames.len(), 2);

	sleep(3 * SECOND).await;
	open.write_frame(Frame::new(at, "held")).unwrap();
	settle().await;
	assert_eq!(objects(&store, "data", false).await.len(), 1);
	sleep(SECOND).await;
	open.write_frame(Frame::new(at, "tail")).unwrap();
	open.finish().unwrap();
	let _data = data.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let stored = objects(&store, "data", false).await;
	assert!(stored.keys().eq(&[key(0, 0), key(1, 0), key(1, 2)]));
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
	let task = spawn(&store, &broadcast, config().with_flush(SECOND).with_dvr(dvr));
	subscribed(&video).await;

	// Each group flushes after a second.
	for sequence in 0..3 {
		group(&video, &[(sequence * 1000, "x")]);
		settle().await;
		sleep(SECOND).await;
	}
	// Object 0 was superseded when object 1 was stored, at 2s: it stays through 5s.
	let names =
		|objects: BTreeMap<String, Object>| objects.values().map(|o| o.start().unwrap().group).collect::<Vec<_>>();
	assert_eq!(names(objects(&store, "video", true).await), [0, 1000, 2000]);
	sleep(2 * SECOND).await;
	settle().await;
	assert_eq!(names(objects(&store, "video", true).await), [1000, 2000]);
	sleep(3 * SECOND).await;
	settle().await;
	// The newest stored object is always kept.
	assert_eq!(names(objects(&store, "video", true).await), [2000]);

	group(&video, &[(3000, "x")]);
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
	assert!(stored[&retained[1]].entries[0].frames.is_empty());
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
	assert!(complete(&store).await);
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
async fn a_refused_track_stops_alone_even_when_readded_or_finished() {
	for rejected in ["video/.info", "video/0", "video/end"] {
		let store = store();
		store.inner().fail_puts(rejected);
		let broadcast = broadcast::Info::new().produce();
		let video = broadcast.create_track("video", timed()).unwrap();
		let audio = broadcast.create_track("audio", timed()).unwrap();
		let (finish, task) = spawn_finishable(&store, &broadcast, config().with_flush(SECOND));
		subscribed(&audio).await;
		group(&video, &[(0, "v")]);
		group(&audio, &[(0, "a")]);
		settle().await;
		sleep(SECOND).await;
		drop(video);
		settle().await;
		let next = broadcast.create_track("video", timed()).unwrap();
		group(&next, &[(1000, "v2")]);
		group(&audio, &[(1000, "b")]);
		settle().await;
		finish.finish();
		finished(task).await;

		let ops = store.inner().take();
		// A refused create is sent once more, and nothing of its track after that.
		assert_eq!(puts(&ops, "video/.info"), 1 + usize::from(rejected == "video/.info"));
		assert_eq!(puts(&ops, "video/end"), 2 * usize::from(rejected == "video/end"));
		assert_eq!(end(&store, "video").await, None);
		assert_eq!(stored_frames(&store, "audio").await, ["0/a", "1000/b"]);
		assert!(end(&store, "audio").await.is_some());
		assert!(complete(&store).await);
		if rejected == "video/end" {
			assert_eq!(stored_frames(&store, "video").await, ["0/v", "1000/v2"]);
		} else {
			assert!(objects(&store, "video", true).await.is_empty());
			assert_eq!(
				puts(&ops, &format!("video/{}", key(0, 0))),
				2 * usize::from(rejected == "video/0")
			);
		}
	}
}

/// A requested finish still seals a nonempty prefix when its only track failed.
#[tokio::test(start_paused = true)]
async fn a_finish_never_marks_a_refused_tracks_unwritten_tail() {
	let store = store();
	store.inner().fail_puts(&format!("video/{}", key(1000, 0)));
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let (finish, task) = spawn_finishable(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	group(&video, &[(0, "stored")]);
	settle().await;
	sleep(SECOND).await;
	group(&video, &[(1000, "refused")]);
	settle().await;
	finish.finish();
	finished(task).await;
	assert_eq!(stored_frames(&store, "video").await, ["0/stored"]);
	assert_eq!(puts(&store.inner().take(), "video/end"), 0);
	assert_eq!(end(&store, "video").await, None);
	assert!(complete(&store).await);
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

/// A refused delete is tried once, and the track keeps recording and pruning. A restart lists what
/// was left and prunes it.
#[tokio::test(start_paused = true)]
async fn a_failed_prune_keeps_recording_and_pruning() {
	let store = store();
	let media = format!("video/{}", key(0, 0));
	let skip = format!(".skips/video/{}", layout::skip_name(0).unwrap());
	store.inner().fail_deletes(&media).fail_deletes(&skip);
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let config = config().with_flush(SECOND).with_dvr(Dvr::new(SECOND, Duration::ZERO));
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;
	// Each group and each skip run after it is stored on its own.
	for sequence in 0..6 {
		let start = sequence * 1000;
		req_group(&req, &[(start, "x")]);
		sleep(2 * SECOND).await;
		req.skip_groups(start + 1..start + 1000);
		sleep(2 * SECOND).await;
	}
	// Idle for long after everything is due: a delete left queued would never let time pass.
	sleep(100 * SECOND).await;
	assert!(video.subscription().is_some());
	let ops = store.inner().take();
	let deletes = |key: &str| {
		let op = crate::mock::Op::Delete(format!("rec/{key}"));
		ops.iter().filter(|found| **found == op).count()
	};
	assert_eq!(deletes(&media), 1);
	assert_eq!(deletes(&skip), 1);
	for sequence in 1..5 {
		assert_eq!(deletes(&format!("video/{}", key(sequence * 1000, 0))), 1);
	}
	assert!(
		objects(&store, "video", true)
			.await
			.keys()
			.eq(&[key(0, 0), key(5000, 0)])
	);
	let records = skip_records(&store, "video").await;
	assert!(records.contains_key(&layout::skip_name(0).unwrap()));
	assert!(!records.contains_key(&layout::skip_name(1).unwrap()));

	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	let store = Store::new(store.inner().fork(), "rec");
	let task = spawn(&store, &broadcast, config);
	sleep(2 * SECOND).await;
	assert!(objects(&store, "video", true).await.keys().eq(&[key(5000, 0)]));
	// A resumed skip record waits for the resumed newest object to be superseded.
	req_group(&req, &[(6000, "x")]);
	sleep(3 * SECOND).await;
	let records = skip_records(&store, "video").await;
	assert!(!records.contains_key(&layout::skip_name(0).unwrap()));
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert!(end(&store, "video").await.is_some());
}

/// A refused `.info` rewrite is tried once an interval while every group is still stored, and
/// neither the interval's nor the final one withholds the track's end.
#[tokio::test(start_paused = true)]
async fn a_failed_info_refresh_keeps_recording_and_waits_an_interval() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;
	settle().await;
	store.inner().take();
	store.inner().fail_puts("video/.info");
	for sequence in 0..35 {
		group(&video, &[(sequence * 1000, "x")]);
		sleep(SECOND).await;
	}
	sleep(SECOND).await;
	assert_eq!(puts(&store.inner().take(), "video/.info"), 3);
	assert_eq!(stored_frames(&store, "video").await.len(), 35);

	store.inner().heal_puts();
	sleep(10 * SECOND).await;
	let newest = objects(&store, "video", true).await.into_keys().last().unwrap();
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 1);
	assert_eq!(puts(&ops, &format!("video/{newest}")), 1);

	store.inner().fail_puts("video/.info");
	group(&video, &[(35_000, "x")]);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	assert_eq!(puts(&store.inner().take(), "video/.info"), 1);
	assert_eq!(stored_frames(&store, "video").await.len(), 36);
	assert!(end(&store, "video").await.is_some());
	assert!(complete(&store).await);
}

/// A newest object that cannot be rewritten, or read back once its track retired, is also tried
/// once an interval, and its track still records what comes next.
#[tokio::test(start_paused = true)]
async fn a_failed_object_refresh_waits_an_interval() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let retired = broadcast.create_track("retired", timed()).unwrap();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;
	subscribed(&retired).await;
	group(&video, &[(0, "a")]);
	group(&retired, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	drop(retired);
	settle().await;

	let [video_object, retired_object] = ["video", "retired"].map(|track| format!("{track}/{}", key(0, 0)));
	store.inner().fail_puts(&video_object).fail_gets(&retired_object);
	store.inner().take();
	sleep(100 * SECOND).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 10);
	assert_eq!(puts(&ops, &video_object), 10);
	let get = crate::mock::Op::Get(format!("rec/{retired_object}"));
	assert_eq!(ops.iter().filter(|op| **op == get).count(), 10);
	// The subscribed track reads its own back too, and never PUTs the retired one's.
	assert_eq!(ops.len(), 50, "{ops:?}");

	// The interval runs from the failure, so one that took longer leaves time to record.
	let gate = store.inner().stall_gets(&retired_object);
	sleep(25 * SECOND).await;
	store.inner().take();
	gate.add_permits(100);
	sleep(9 * SECOND).await;
	assert!(!store.inner().take().contains(&get));
	sleep(2 * SECOND).await;
	assert!(store.inner().take().contains(&get));

	store.inner().heal_puts().heal_gets();
	let again = broadcast.create_track("retired", timed()).unwrap();
	for track in [&video, &again] {
		group(track, &[(1000, "b")]);
	}
	sleep(10 * SECOND).await;
	let (_video, _again) = (video.finish().unwrap(), again.finish().unwrap());
	broadcast.close();
	finished(task).await;
	for track in ["video", "retired"] {
		assert_eq!(stored_frames(&store, track).await, ["0/a", "1000/b"]);
		assert!(end(&store, track).await.is_some());
	}
}

#[tokio::test(start_paused = true)]
async fn a_stalled_put_holds_only_its_track() {
	let store = store();
	store.inner().hold_puts("video/0");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let (finish, task) = spawn_finishable(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	subscribed(&audio).await;
	group(&video, &[(0, "v")]);
	group(&audio, &[(0, "a")]);
	settle().await;
	sleep(SECOND).await;
	settle().await;
	assert_eq!(objects(&store, "audio", true).await.len(), 1);
	assert!(objects(&store, "video", true).await.is_empty());

	// Finish stores everything already read. A recorder reading ahead during the
	// blocked PUT would also store the second video group.
	group(&video, &[(1000, "unread")]);
	group(&audio, &[(1000, "b")]);
	settle().await;
	finish.finish();
	store.inner().release();
	finished(task).await;
	assert_eq!(stored_frames(&store, "video").await, ["0/v"]);
	assert_eq!(stored_frames(&store, "audio").await, ["0/a", "1000/b"]);
	assert!(complete(&store).await);
}

/// A create whose connection drops, before or after the store commits it, is sent once more, so
/// the track records on. The store's own client never resends one.
#[tokio::test(start_paused = true)]
async fn a_create_lost_once_does_not_refuse_its_track() {
	for committed in [false, true] {
		for key in ["video/.info", "video/0", "video/end"] {
			let store = store();
			match committed {
				true => store.inner().lose_reply(key),
				false => store.inner().lose_put(key),
			}
			let broadcast = broadcast::Info::new().produce();
			let video = broadcast.create_track("video", timed()).unwrap();
			let (finish, task) = spawn_finishable(&store, &broadcast, config().with_flush(SECOND));
			subscribed(&video).await;
			for sequence in 0..3 {
				group(&video, &[(sequence * 1000, "v")]);
				settle().await;
				sleep(SECOND).await;
			}
			finish.finish();
			finished(task).await;
			assert_eq!(stored_frames(&store, "video").await, ["0/v", "1000/v", "2000/v"]);
			assert!(end(&store, "video").await.is_some(), "{key}, committed {committed}");
		}
	}
}

/// Natural completion and an explicit finish both report the refusal, and leave the prefix
/// available for a new recording, if every track's initial write was refused.
#[tokio::test(start_paused = true)]
async fn refusing_all_tracks_fails_without_sealing_an_empty_prefix() {
	for requested in [false, true] {
		let store = store();
		store.inner().no_create();
		let broadcast = broadcast::Info::new().produce();
		let video = broadcast.create_track("video", timed()).unwrap();
		group(&video, &[(0, "a")]);
		let (finish, task) = spawn_finishable(&store, &broadcast, config());
		settle().await;
		if requested {
			finish.finish();
		} else {
			broadcast.close();
		}
		let result = kio::clock::timeout(Duration::from_secs(1000), task)
			.await
			.expect("the producer ends with its broadcast")
			.unwrap();
		assert!(matches!(result, Err(Error::Store(_))), "{result:?}");
		// Sent once more, then refused for good.
		assert_eq!(puts(&store.inner().take(), "video/.info"), 2);
		assert!(keys(&store).await.is_empty());
	}
}

/// An exclusive producer records and resumes on a store without conditional
/// create, which refuses a missing key's GET, preserving the stored `.info`.
#[tokio::test(start_paused = true)]
async fn an_exclusive_producer_records_and_resumes_without_conditional_create() {
	let store = store();
	store.inner().no_create().deny_missing();
	// Shares the objects but reports a missing key as Not Found.
	let view = Store::new(store.inner().fork(), "rec");
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(0, "a")]);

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

/// A default producer writes version 3, storing every skip inline or in a skip-only record.
#[tokio::test(start_paused = true)]
async fn default_writer_stores_every_skip() {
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
		assert_eq!(object.skips, Some(vec![0..100, 101..200]));
		let raw = get(&store, &format!("video/{name}")).await.unwrap();
		assert_eq!(raw[0], 3);
	}
	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![201..300]);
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
	let cfg = config().with_flush(2 * SECOND);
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

/// Pending skips are bounded even when no media or wall time advances.
#[tokio::test(start_paused = true)]
async fn v3_skip_only_records_cut_by_size() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let (finish, task) = spawn_finishable(&store, &broadcast, config());
	subscribed(&video).await;
	let count = (TARGET / size_of::<std::ops::Range<u64>>()) as u64;
	let expected: Vec<_> = (0..=count).map(|n| 2 * n..2 * n + 1).collect();
	for run in &expected {
		req.skip_groups(run.clone());
	}
	settle().await;
	assert_eq!(skip_records(&store, "video").await.len(), 1);
	finish.finish();
	finished(task).await;
	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 2);
	assert!(records.into_values().flat_map(|record| record.skips).eq(expected));
}

/// A late skip overriding an earlier drop below an already-flushed group is persisted in a
/// skip-only record even while a later group is still open and being read.
#[tokio::test(start_paused = true)]
async fn v3_late_skip_after_flush_persists_while_group_open() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let cfg = config().with_duration(SECOND).with_flush(2 * SECOND);
	let task = spawn(&store, &broadcast, cfg);
	subscribed(&video).await;

	req_group(&req, &[(0, "a")]);
	req.drop_groups(1..500).unwrap();
	req_group(&req, &[(500, &"b".repeat(TARGET))]);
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
	let cfg = config().with_duration(5 * SECOND).with_flush(SECOND);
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

/// DVR ties each skip-only record's retention to the media timeline it covers rather than
/// superseding it at write time or on unrelated media closes.
#[tokio::test(start_paused = true)]
async fn v3_dvr_ties_skip_retention_to_media_timeline() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let dvr = Dvr::new(2 * SECOND, SECOND);
	let cfg = config().with_duration(SECOND).with_flush(SECOND).with_dvr(dvr);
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
	let cfg = config().with_duration(SECOND).with_flush(SECOND).with_dvr(dvr);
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

/// A broadcast whose TRACKS is refused, even as not found, fails the recording rather than
/// returning as if there were nothing to record.
#[tokio::test(start_paused = true)]
async fn a_refused_listing_fails_the_recording() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let task = spawn(&store, &broadcast, config());
	settle().await;
	lister.abort(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	let result = kio::clock::timeout(Duration::from_secs(1000), task)
		.await
		.expect("the producer ends with its listing")
		.unwrap();
	assert!(result.is_err(), "{result:?}");
	assert!(!complete(&store).await);
}

/// Start a producer whose finisher the test holds.
fn spawn_finishable(
	store: &Store<Mock>,
	broadcast: &broadcast::Producer,
	config: Config,
) -> (Finisher, JoinHandle<Result<Summary>>) {
	let producer = Producer::new(store.clone(), broadcast.consume(), config);
	let finisher = producer.finisher();
	(finisher, tokio::spawn(producer.run()))
}

/// How many PUTs of `key` are among `ops`.
fn puts(ops: &[crate::mock::Op], key: &str) -> usize {
	let path = crate::mock::Op::Put(format!("rec/{key}"));
	ops.iter().filter(|op| **op == path).count()
}

/// Where the first `op` is among `ops`.
fn position(ops: &[crate::mock::Op], op: crate::mock::Op) -> usize {
	ops.iter().position(|found| *found == op).expect("the store took it")
}

/// Every frame of a track's objects, in key order.
async fn stored_frames(store: &Store<Mock>, track: &str) -> Vec<String> {
	contents(&objects(store, track, true).await)
		.into_iter()
		.flatten()
		.flat_map(|(_, frames)| frames)
		.collect()
}

/// A finish mid-group, well before the flush is due, stores every frame read, ends the track
/// mid-group where storage reached, and seals the prefix while the broadcast stays live. A
/// reader replays exactly that.
#[tokio::test(start_paused = true)]
async fn a_finish_mid_group_stores_every_frame_and_seals_the_prefix() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	subscribed(&video).await;
	group(&video, &[(0, "a"), (500, "b")]);
	let mut open = video.append_group(Frame::new(ms(1000), "c")).unwrap();
	open.write_frame(Frame::new(ms(1100), "d")).unwrap();
	open.write_frame(Frame::new(ms(1200), "e")).unwrap();
	settle().await;
	finisher.finish();
	finished(task).await;

	assert_eq!(
		stored_frames(&store, "video").await,
		["0/a", "500/b", "1000/c", "1100/d", "1200/e"]
	);
	assert_eq!(
		end(&store, "video").await,
		Some(End::Finish(At { group: 1000, frame: 3 }))
	);
	assert!(complete(&store).await);

	let output = broadcast::Info::new().produce();
	let consumer = crate::Consumer::open(store.clone(), output.clone(), Default::default())
		.await
		.unwrap();
	let _serve = tokio::spawn(consumer.run());
	let subscription = track::Subscription::default()
		.with_ranges([track::Range::from(track::Start::Time(0)).with_order(track::Order::Ascending)]);
	let mut reader = output
		.consume()
		.track("video")
		.unwrap()
		.subscribe(subscription)
		.await
		.unwrap()
		.ordered();
	let mut frames = Vec::new();
	while let Some(mut group) = reader.next_group().await.unwrap() {
		while let Some(frame) = group.read_frame().await.unwrap() {
			frames.push(String::from_utf8(frame.payload.to_vec()).unwrap());
		}
	}
	assert_eq!(frames, ["a", "b", "c", "d", "e"]);
	assert_eq!(reader.finished().await.unwrap(), Position::new(1000, 3));
	drop(open);
}

/// A finish racing the source's end writes each marker once, whichever the recorder sees first.
#[tokio::test(start_paused = true)]
async fn a_finish_racing_the_source_end_marks_once() {
	for settled in [false, true] {
		let store = store();
		let broadcast = broadcast::Info::new().produce();
		let video = broadcast.create_track("video", timed()).unwrap();
		let (finisher, task) = spawn_finishable(&store, &broadcast, config());
		subscribed(&video).await;
		group(&video, &[(0, "a")]);
		settle().await;
		let _video = video.finish().unwrap();
		broadcast.close();
		if settled {
			settle().await;
		}
		finisher.finish();
		finished(task).await;

		let ops = store.inner().take();
		assert_eq!(puts(&ops, "video/end"), 1);
		assert_eq!(puts(&ops, ".end"), 1);
		let end = end(&store, "video").await;
		match settled {
			// The source's end, already returned, stays.
			true => assert_eq!(end, Some(End::Finish(At { group: 1, frame: 0 }))),
			false => assert!(end.is_some()),
		}
		assert!(complete(&store).await);
	}
}

/// A finish while the recorder waits on a group the publisher never resolves returns at once,
/// ending the track just past what it stored, not past the group it waits on.
#[tokio::test(start_paused = true)]
async fn a_finish_while_waiting_on_a_gap_returns_at_once() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	// Held, so group 1000 is owed but never answered.
	let writer = video.requests();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	subscribed(&video).await;
	let first = writer.create_group(Frame::new(ms(0), "a")).unwrap();
	first.finish().unwrap();
	let later = writer.create_group(Frame::new(ms(2000), "c")).unwrap();
	later.finish().unwrap();
	settle().await;
	finisher.finish();
	kio::clock::timeout(Duration::from_millis(1), task)
		.await
		.expect("the finish does not wait on the gap")
		.unwrap()
		.unwrap();
	assert_eq!(stored_frames(&store, "video").await, ["0/a"]);
	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 0, frame: 1 })));
	assert!(complete(&store).await);
}

/// Record `video` and `chat` into `store` and stop without markers, then give `chat` an `end`
/// past what it stored, as a run that wrote it and lost an object to a lifecycle rule could.
async fn unsealed(store: &Store<Mock>, config: Config) {
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let chat = broadcast.create_track("chat", timed()).unwrap();
	let task = spawn(store, &broadcast, config.with_flush(SECOND));
	subscribed(&video).await;
	subscribed(&chat).await;
	let mut open = video.append_group(Frame::new(ms(0), "a")).unwrap();
	open.write_frame(Frame::new(ms(100), "b")).unwrap();
	group(&chat, &[(0, "x")]);
	settle().await;
	sleep(SECOND).await;
	task.abort();
	let _ = task.await;
	let path = object_store::path::Path::from("rec/chat/end");
	let past = End::Finish(At { group: 50, frame: 0 }).encode().unwrap();
	store.inner().put(&path, past.into()).await.unwrap();
	store.inner().take();
}

/// A finish asked before the run lists anything still seals the stored tracks, even once the
/// broadcast is gone: one without an `end` gets one where its storage reached, and an `end`
/// already stored stays, even past it.
#[tokio::test(start_paused = true)]
async fn a_finish_seals_tracks_the_listing_never_names() {
	let store = store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	finisher.finish();
	finished(task).await;

	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 0, frame: 2 })));
	assert_eq!(end(&store, "chat").await, Some(End::Finish(At { group: 50, frame: 0 })));
	assert!(complete(&store).await);
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "chat/end"), 0);
	assert_eq!(puts(&ops, "video/.info"), 0, "no refresh asked");

	// Sealed: a later producer records nothing.
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(1000, "c")]);
	finished(spawn(&store, &broadcast, config())).await;
	assert_eq!(stored_frames(&store, "video").await, ["0/a", "100/b"]);
}

/// A finish that restarts a producer only to seal a prefix rewrites each stored track's `.info`
/// before its `end` when refresh is on, since an earlier run may have stored objects after its
/// last rewrite.
#[tokio::test(start_paused = true)]
async fn a_sealing_finish_rewrites_info_when_refreshing() {
	let store = store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	let config = config().with_info_refresh(100 * SECOND);
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	finisher.finish();
	finished(task).await;

	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 1);
	assert!(
		position(&ops, crate::mock::Op::Put("rec/video/.info".into()))
			< position(&ops, crate::mock::Op::Put("rec/video/end".into()))
	);
	// Kept its `end`, so it is not rewritten.
	assert_eq!(puts(&ops, "chat/.info"), 0);
}

/// A finish with nothing stored leaves an empty prefix, which a reader refuses anyway.
#[tokio::test(start_paused = true)]
async fn a_finish_on_an_empty_prefix_writes_nothing() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	finisher.finish();
	finished(task).await;
	assert!(keys(&store).await.is_empty());
}

/// A broadcast of only datagrams has nothing to archive, so it ends without failing.
#[tokio::test(start_paused = true)]
async fn a_datagram_only_broadcast_writes_nothing() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let mut datagrams = broadcast
		.create_datagrams(
			"video",
			moq_net::datagram::Info::default().with_timescale(Timescale::MILLI),
		)
		.unwrap();
	let task = spawn(&store, &broadcast, config());
	datagrams
		.write(moq_net::datagram::Datagram::new(ms(0), "datagram"))
		.unwrap();
	settle().await;
	datagrams.finish();
	broadcast.close();
	finished(task).await;
	assert!(keys(&store).await.is_empty());
}

/// `.info` is rewritten once per interval while objects flow, and with the newest object while
/// the track idles, which leaves its clean end nothing to rewrite. A resumed `.info`, of unknown age, is rewritten before the
/// first object, byte for byte, keeping a member a newer writer added. A resumed track holding
/// objects that ends before storing one still rewrites it.
#[tokio::test(start_paused = true)]
async fn info_is_refreshed_while_objects_flow_and_before_the_end() {
	let store = store();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;
	// One group a second, so an object is stored every two seconds.
	for sequence in 0..25 {
		group(&video, &[(sequence * 1000, "a")]);
		sleep(SECOND).await;
	}
	sleep(SECOND).await;
	let ops = store.inner().take();
	// Created, then rewritten at 10 and 20 seconds.
	assert_eq!(puts(&ops, "video/.info"), 3);
	assert!(objects(&store, "video", true).await.len() >= 12);

	// Idle, `.info` and the newest object are rewritten together each interval, and nothing else is.
	let newest = objects(&store, "video", true).await.into_keys().last().unwrap();
	store.inner().take();
	sleep(100 * SECOND).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 10);
	assert_eq!(puts(&ops, &format!("video/{newest}")), 10);
	let read = crate::mock::Op::Get(format!("rec/video/{newest}"));
	assert_eq!(ops.iter().filter(|op| **op == read).count(), 10, "read back each time");
	assert_eq!(ops.len(), 30, "{ops:?}");

	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 0, "the idle rewrites left nothing owed");
	assert_eq!(puts(&ops, "video/end"), 1);

	// Reopened, with a member a newer writer added.
	let info = br#"{"version":2,"priority":0,"timescale":1000,"added":true}"#;
	for key in ["rec/.end", "rec/video/end"] {
		store.inner().delete(&key.into()).await.unwrap();
	}
	let info_path = object_store::path::Path::from("rec/video/.info");
	store.inner().put(&info_path, info.to_vec().into()).await.unwrap();
	store.inner().take();

	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	group(&video, &[(30_000, "b")]);
	let task = spawn(&store, &broadcast, config.clone());
	subscribed(&video).await;
	settle().await;
	sleep(SECOND).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 1);
	assert!(
		position(&ops, crate::mock::Op::Put("rec/video/.info".into()))
			< position(&ops, crate::mock::Op::Put(format!("rec/video/{}", key(30_000, 0))))
	);
	assert_eq!(get(&store, "video/.info").await.unwrap(), &info[..]);
	task.abort();
	let _ = task.await;
	store.inner().take();

	// Resumed holding objects, ending before it stores another.
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 1);
	assert_eq!(get(&store, "video/.info").await.unwrap(), &info[..]);
	assert!(end(&store, "video").await.is_some());
}

/// A finish of a resumed track holding objects rewrites `.info` before marking it, though it
/// stored nothing this run.
#[tokio::test(start_paused = true)]
async fn a_finish_of_a_resumed_track_rewrites_info() {
	let store = store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config().with_info_refresh(100 * SECOND));
	subscribed(&video).await;
	settle().await;
	finisher.finish();
	finished(task).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, "video/.info"), 1);
	assert_eq!(end(&store, "video").await, Some(End::Finish(At { group: 0, frame: 2 })));
}

/// Under a lifecycle rule a track directory expires on its own schedule. Resume skips one reduced
/// to its `end` and one whose `.info` expired before its objects: neither holds back `.end` nor
/// gets an `end` from a finish. A run listing the second fails, since a fresh `.info` cannot
/// vouch for its objects. A returning first track deletes its stale `end` before it creates
/// `.info`.
#[tokio::test(start_paused = true)]
async fn expired_track_directories_are_skipped_on_resume() {
	let store = store();
	unsealed(&store, config()).await;
	let path = |key: &str| object_store::path::Path::from(format!("rec/{key}"));
	// `chat` keeps only its `end`; `video` keeps its objects without `.info`.
	for key in [
		"chat/.info".to_string(),
		format!("chat/{}", key(0, 0)),
		"video/.info".to_string(),
	] {
		store.inner().delete(&path(&key)).await.unwrap();
	}
	let audio = broadcast::Info::new().produce();
	let track = audio.create_track("audio", timed()).unwrap();
	group(&track, &[(0, "z")]);
	let _track = track.finish().unwrap();
	let task = spawn(&store, &audio, config());
	settle().await;
	audio.close();
	finished(task).await;
	assert!(complete(&store).await, "an expired track holds back nothing");
	assert_eq!(get(&store, "video/end").await, None);
	assert_eq!(get(&store, "video/.info").await, None);
	store.inner().delete(&path(".end")).await.unwrap();

	// The same with a finish.
	let broadcast = broadcast::Info::new().produce();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	finisher.finish();
	finished(task).await;
	assert!(complete(&store).await);
	assert_eq!(get(&store, "video/end").await, None);
	assert_eq!(get(&store, "video/.info").await, None);
	store.inner().delete(&path(".end")).await.unwrap();

	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast.create_track("video", timed()).unwrap();
	let err = kio::clock::timeout(Duration::from_secs(1000), spawn(&store, &broadcast, config()))
		.await
		.unwrap()
		.unwrap()
		.unwrap_err();
	assert!(matches!(err, Error::NotFound(_)), "{err}");
	assert_eq!(get(&store, "video/.info").await, None);

	let broadcast = broadcast::Info::new().produce();
	let chat = broadcast.create_track("chat", timed()).unwrap();
	store.inner().take();
	let task = spawn(&store, &broadcast, config());
	subscribed(&chat).await;
	settle().await;
	let ops = store.inner().take();
	assert!(
		position(&ops, crate::mock::Op::Delete("rec/chat/end".into()))
			< position(&ops, crate::mock::Op::Put("rec/chat/.info".into()))
	);
	drop(chat);
	settle().await;
	broadcast.close();
	finished(task).await;
	assert_eq!(end(&store, "chat").await, None, "the stale end never returns");
}

/// Each second for `seconds`, publish a one-frame group on `video` from second `from` on, then
/// expire what a lifecycle rule of `lifecycle` would.
async fn live(store: &Store<Mock>, video: &track::Producer, from: u64, seconds: u64, lifecycle: Duration) {
	for second in from..from + seconds {
		group(video, &[(second * 1000, "v")]);
		sleep(SECOND).await;
		store.inner().expire(lifecycle).await;
	}
}

/// The payload of the first frame a reader replays of `track` from time 0.
async fn replay_first(store: &Store<Mock>, track: &str) -> String {
	let output = broadcast::Info::new().produce();
	let consumer = crate::Consumer::open(store.clone(), output.clone(), Default::default())
		.await
		.unwrap();
	let serve = tokio::spawn(consumer.run());
	let subscription = track::Subscription::default()
		.with_ranges([track::Range::from(track::Start::Time(0)).with_order(track::Order::Ascending)]);
	let mut reader = output
		.consume()
		.track(track)
		.unwrap()
		.subscribe(subscription)
		.await
		.unwrap()
		.ordered();
	let mut group = reader.next_group().await.unwrap().expect("a stored group");
	let frame = group.read_frame().await.unwrap().expect("a stored frame");
	serve.abort();
	String::from_utf8(frame.payload.to_vec()).unwrap()
}

/// Under a lifecycle rule that expires each object by its own upload age, every recorded track
/// keeps `.info` and its newest object while the broadcast is live: a catalog published once and
/// subscribed since, and a track that ended while the broadcast continues. An active track keeps
/// its recent window while its superseded objects expire. A subscribed track rewrites its newest
/// object from memory, an ended one reads it back each time. A resumed producer reads each newest
/// object back once, then rewrites it from memory. Once a finish seals the archive, it expires.
#[tokio::test(start_paused = true)]
async fn idle_tracks_outlive_a_lifecycle_rule_while_the_broadcast_is_live() {
	const LIFECYCLE: Duration = Duration::from_secs(30);
	let store = store();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let catalog = crate::path::encode_track("catalog.json").unwrap();
	let first = key(0, 0);

	let broadcast = broadcast::Info::new().produce();
	let catalog_track = broadcast.create_track("catalog.json", timed()).unwrap();
	let ended = broadcast.create_track("ended", timed()).unwrap();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config.clone());
	for track in [&catalog_track, &ended, &video] {
		subscribed(track).await;
	}
	group(&catalog_track, &[(0, "c")]);
	group(&ended, &[(0, "e")]);
	let _ended = ended.finish().unwrap();
	live(&store, &video, 0, 120, LIFECYCLE).await;
	// Each rewrite reads the object back, subscribed or ended.
	let gets = store.inner().gets();
	for track in [catalog.as_str(), "ended"] {
		let path = format!("rec/{track}/{first}");
		let gets = gets.iter().filter(|get| **get == path).count();
		assert!(gets >= 10, "{track}: {gets}");
	}

	for track in [catalog.as_str(), "ended"] {
		assert!(get(&store, &format!("{track}/.info")).await.is_some(), "{track}");
		assert!(get(&store, &format!("{track}/{first}")).await.is_some(), "{track}");
	}
	assert_eq!(replay_first(&store, "catalog.json").await, "c");
	assert_eq!(replay_first(&store, "ended").await, "e");
	assert!(get(&store, "video/.info").await.is_some());
	let held = contents(&objects(&store, "video", true).await);
	let oldest = held.first().unwrap().first().unwrap().0;
	assert!(
		(85_000..95_000).contains(&oldest),
		"superseded objects expire: {oldest}"
	);
	assert!(held.last().unwrap().iter().any(|(sequence, _)| *sequence >= 118_000));

	// A restart, listing every track again with nothing new on the idle ones.
	task.abort();
	let _ = task.await;
	let broadcast = broadcast::Info::new().produce();
	let catalog_track = broadcast.create_track("catalog.json", timed()).unwrap();
	let ended = broadcast.create_track("ended", timed()).unwrap();
	let video = broadcast.create_track("video", timed()).unwrap();
	store.inner().take();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	for track in [&catalog_track, &ended, &video] {
		subscribed(track).await;
	}
	live(&store, &video, 120, 60, LIFECYCLE).await;
	let ops = store.inner().take();
	for track in [catalog.as_str(), "ended"] {
		let path = format!("rec/{track}/{first}");
		let gets = ops
			.iter()
			.filter(|op| **op == crate::mock::Op::Get(path.clone()))
			.count();
		let puts = puts(&ops, &format!("{track}/{first}"));
		assert!(puts >= 6, "{track}");
		assert_eq!(gets, 1 + puts, "{track}: read by resume, then for each rewrite");
		assert!(get(&store, &format!("{track}/.info")).await.is_some(), "{track}");
		assert!(get(&store, &format!("{track}/{first}")).await.is_some(), "{track}");
	}
	assert_eq!(replay_first(&store, "catalog.json").await, "c");

	// Sealed, nothing is rewritten anymore, so the archive expires on schedule.
	finisher.finish();
	finished(task).await;
	assert!(complete(&store).await);
	for _ in 0..LIFECYCLE.as_secs() {
		sleep(SECOND).await;
		store.inner().expire(LIFECYCLE).await;
	}
	assert_eq!(keys(&store).await, Vec::<String>::new());
	drop((catalog_track, ended, video));
}

/// Tracks that churn through the broadcast, each finishing or dropping after one group, hold no
/// payload once retired: every refresh reads each one's newest object back from the store, and
/// each survives a lifecycle rule and replays. So does one still subscribed or listed again.
#[tokio::test(start_paused = true)]
async fn retired_tracks_release_payloads_and_reread_on_refresh() {
	const LIFECYCLE: Duration = Duration::from_secs(30);
	const CHURN: u64 = 6;
	let store = store();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let first = key(0, 0);

	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;
	let mut finished_tracks = Vec::new();
	for i in 0..CHURN {
		let name = format!("churn{i}");
		let track = broadcast.create_track(name.as_str(), timed()).unwrap();
		subscribed(&track).await;
		group(&track, &[(0, &name)]);
		settle().await;
		// Half finish cleanly, half leave the broadcast unfinished.
		match i % 2 {
			0 => finished_tracks.push(track.finish().unwrap()),
			_ => drop(track),
		}
		live(&store, &video, i * 5, 5, LIFECYCLE).await;
	}
	store.inner().take();
	live(&store, &video, CHURN * 5, 60, LIFECYCLE).await;
	let ops = store.inner().take();
	for i in 0..CHURN {
		let key = format!("churn{i}/{first}");
		let gets = ops
			.iter()
			.filter(|op| **op == crate::mock::Op::Get(format!("rec/{key}")))
			.count();
		assert!(gets >= 5, "{key}: read back at each rewrite, got {gets}");
		assert_eq!(puts(&ops, &key), gets, "{key}: each rewrite reads it back");
		assert!(get(&store, &format!("churn{i}/.info")).await.is_some(), "churn{i}");
		assert_eq!(replay_first(&store, &format!("churn{i}")).await, format!("churn{i}"));
	}
	let reads = |ops: &[crate::mock::Op], track: &str| {
		let prefix = format!("rec/{track}/");
		ops.iter()
			.filter(|op| matches!(op, crate::mock::Op::Get(path) if path.starts_with(&prefix)))
			.count()
	};
	assert!(reads(&ops, "video") >= 5, "a subscribed track reads its own back too");

	// Listed again, a dropped track goes on reading its newest object back.
	let again = broadcast.create_track("churn1", timed()).unwrap();
	subscribed(&again).await;
	store.inner().take();
	live(&store, &video, CHURN * 5 + 60, 60, LIFECYCLE).await;
	let ops = store.inner().take();
	assert!(reads(&ops, "churn1") >= 5);
	assert_eq!(puts(&ops, &format!("churn1/{first}")), reads(&ops, "churn1"));
	assert_eq!(replay_first(&store, "churn1").await, "churn1");

	drop((again, video, finished_tracks));
	broadcast.close();
	finished(task).await;
}

/// A zero refresh interval, which would rewrite without pause, fails the run before it writes.
#[tokio::test(start_paused = true)]
async fn a_zero_info_refresh_fails_the_run() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let _video = broadcast.create_track("video", timed()).unwrap();
	let config = config().with_info_refresh(Duration::ZERO);
	let err = spawn(&store, &broadcast, config).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::InfoRefresh), "{err}");
	assert!(store.inner().take().is_empty());
}

#[tokio::test(start_paused = true)]
async fn lost_create_reply_resends_against_the_durable_info() {
	let store = store();
	let info = Info::new(0, None).unwrap();
	store.inner().lose_reply(".info");
	let (bytes, created) = store.put_info("t", &info, PutMode::Create).await.unwrap();
	assert!(!created);
	assert_eq!(Info::decode(&bytes).unwrap(), info);
}

#[tokio::test(start_paused = true)]
async fn restart_after_broadcast_marker_failure_preserves_track_end() {
	let store = store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();
	store.inner().fail_puts("rec/.end");
	let (finish, task) = spawn_finishable(&store, &broadcast, config());
	finish.finish();
	assert!(task.await.unwrap().is_err());
	assert!(!complete(&store).await);
	let durable = end(&store, "video").await.unwrap();
	let reopened = Store::new(store.inner().fork(), "rec");
	let (finish, task) = spawn_finishable(&reopened, &broadcast, config());
	finish.finish();
	finished(task).await;
	assert!(complete(&reopened).await);
	assert_eq!(end(&reopened, "video").await, Some(durable));
	assert_eq!(puts(&reopened.inner().take(), "video/end"), 0);
}

#[tokio::test(start_paused = true)]
async fn stale_finish_cannot_replace_an_unlisted_durable_end() {
	let store = store();
	store
		.put_info("video", &Info::new(0, None).unwrap(), PutMode::Create)
		.await
		.unwrap();
	store.inner().snapshot().await;
	let path = object_store::path::Path::from("rec/video/end");
	let durable = End::Finish(At { group: 5, frame: 0 });
	store
		.inner()
		.put(&path, durable.encode().unwrap().into())
		.await
		.unwrap();
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();
	let (finish, task) = spawn_finishable(&store, &broadcast, config());
	finish.finish();
	let result = task.await.unwrap();
	assert_eq!(end(&store, "video").await, Some(durable));
	assert!(result.is_err());
	assert!(!complete(&store).await);
	store.inner().catch_up();
	let (finish, task) = spawn_finishable(&store, &broadcast, config());
	finish.finish();
	finished(task).await;
	assert!(complete(&store).await);
	assert_eq!(end(&store, "video").await, Some(durable));
}

#[tokio::test(start_paused = true)]
async fn matching_hidden_end_is_an_idempotent_finish() {
	let store = store();
	store
		.put_info("video", &Info::new(0, None).unwrap(), PutMode::Create)
		.await
		.unwrap();
	store.inner().snapshot().await;
	let path = object_store::path::Path::from("rec/video/end");
	let end = End::Finish(At { group: 0, frame: 0 });
	store.inner().put(&path, end.encode().unwrap().into()).await.unwrap();
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();
	let (finish, task) = spawn_finishable(&store, &broadcast, config());
	finish.finish();
	finished(task).await;
	assert!(complete(&store).await);
}

/// Every track a summary covers, with its clean end.
fn ends(summary: &Summary) -> Vec<(&str, Option<Position>)> {
	summary.tracks().collect()
}

/// Append a group whose end is declared, so storage reaches past it rather than its last frame.
fn whole_group(track: &track::Producer, pts: u64, payload: &str) {
	let group = track.append_group(Frame::new(ms(pts), payload.to_string())).unwrap();
	let _group = group.finish_at(pts + 1000).unwrap();
}

/// A broadcast's end reports each track's own, and none for a track dropped unfinished. A retry
/// of the finished producer reports the same from the store, omitting a track whose `.info`
/// expired and reading no object.
#[tokio::test(start_paused = true)]
async fn a_summary_reports_each_end_and_survives_a_retry() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video/hd", timed()).unwrap();
	let audio = broadcast.create_track("audio", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	subscribed(&audio).await;
	whole_group(&video, 0, "v");
	group(&audio, &[(0, "a")]);
	settle().await;
	let _video = video.finish().unwrap();
	drop(audio);
	settle().await;
	broadcast.close();
	let summary = finished(task).await;

	let expected = [("audio", None), ("video/hd", Some(Position::group(1)))];
	assert_eq!(ends(&summary), expected);
	assert_eq!(summary.end("video/hd"), Some(Position::group(1)));
	assert_eq!(summary.end("audio"), None);
	assert_eq!(summary.end("missing"), None);
	assert!(complete(&store).await);

	store.inner().take();
	let retried = finished(spawn(&store, &broadcast, config())).await;
	assert_eq!(ends(&retried), expected);
	let gets: Vec<_> = (store.inner().take().into_iter())
		.filter(|op| matches!(op, crate::mock::Op::Get(_)))
		.collect();
	assert_eq!(gets, [crate::mock::Op::Get("rec/video%2Fhd/end".into())]);

	// Nor does it rely on the order a store lists in.
	store.inner().unordered();
	let retried = finished(spawn(&store, &broadcast, config())).await;
	assert_eq!(ends(&retried), expected);

	let info = object_store::path::Path::parse("rec/video%2Fhd/.info").unwrap();
	store.inner().delete(&info).await.unwrap();
	let retried = finished(spawn(&store, &broadcast, config())).await;
	assert_eq!(ends(&retried), [("audio", None)]);
}

/// A run covers stored tracks its broadcast never lists: one with an `end` keeps it, and one
/// without has none, until a finish seals it where storage reached.
#[tokio::test(start_paused = true)]
async fn a_summary_covers_tracks_the_listing_never_names() {
	let store = store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();

	let producer = Producer::new(store.clone(), broadcast.consume(), config());
	producer.finisher().finish();
	let sealed = finished(tokio::spawn(producer.run())).await;
	assert_eq!(
		ends(&sealed),
		[
			("chat", Some(Position::group(50))),
			("video", Some(Position::new(0, 2)))
		]
	);

	let store = self::store();
	unsealed(&store, config()).await;
	let broadcast = broadcast::Info::new().produce();
	let task = spawn(&store, &broadcast, config());
	settle().await;
	broadcast.close();
	assert_eq!(
		ends(&finished(task).await),
		[("chat", Some(Position::group(50))), ("video", None)]
	);
}

/// A track whose `end` the store refused reports none, since nothing in the prefix says so.
#[tokio::test(start_paused = true)]
async fn a_summary_omits_an_end_the_store_refused() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config());
	subscribed(&video).await;
	whole_group(&video, 0, "v");
	settle().await;
	store.inner().fail_puts("video/end");
	let _video = video.finish().unwrap();
	broadcast.close();
	assert_eq!(ends(&finished(task).await), [("video", None)]);
}

/// A resumed track the store refuses before its earlier `end` is deleted recorded nothing past
/// it, so it reports that `end`, as a retry of the sealed prefix does.
#[tokio::test(start_paused = true)]
async fn a_summary_keeps_an_end_the_store_would_not_delete() {
	let store = store();
	unsealed(&store, config()).await;
	store.inner().fail_deletes("chat/end");
	let broadcast = broadcast::Info::new().produce();
	let chat = broadcast.create_track("chat", timed()).unwrap();
	whole_group(&chat, 60_000, "y");
	let (finisher, task) = spawn_finishable(&store, &broadcast, config());
	settle().await;
	finisher.finish();
	let expected = [
		("chat", Some(Position::group(50))),
		("video", Some(Position::new(0, 2))),
	];
	assert_eq!(ends(&finished(task).await), expected);
	assert_eq!(stored_frames(&store, "chat").await, ["0/x"]);
	assert!(complete(&store).await);
	assert_eq!(ends(&finished(spawn(&store, &broadcast, config())).await), expected);
}

/// Nothing stored, nothing summarized.
#[tokio::test(start_paused = true)]
async fn an_empty_prefix_has_an_empty_summary() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	broadcast.close();
	let producer = Producer::new(store.clone(), broadcast.consume(), config());
	producer.finisher().finish();
	assert!(ends(&finished(tokio::spawn(producer.run())).await).is_empty());
}

/// A recorder finished while its broadcast stays live hands each track to a successor on a fresh
/// prefix. A track sealed between groups repeats nothing, though its start falls within the last
/// recorded group's time, and one sealed mid-group is recorded
/// again from that group's first frame, so neither recording leaves a gap.
#[tokio::test(start_paused = true)]
async fn a_successor_starts_where_the_summary_ends() {
	let first = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	let chat = broadcast.create_track("chat", timed()).unwrap();
	let (finisher, task) = spawn_finishable(&first, &broadcast, config());
	subscribed(&video).await;
	subscribed(&chat).await;
	whole_group(&video, 0, "a");
	whole_group(&video, 1000, "b");
	whole_group(&chat, 0, "x");
	let mut open = chat.append_group(Frame::new(ms(1000), "y")).unwrap();
	settle().await;
	finisher.finish();
	let summary = finished(task).await;
	assert_eq!(
		ends(&summary),
		[
			("chat", Some(Position::new(1000, 1))),
			("video", Some(Position::group(1001)))
		]
	);

	let second = Store::new(Mock::memory(), "rec");
	let task = spawn(&second, &broadcast, config().with_starts(&summary));
	settle().await;
	open.write_frame(Frame::new(ms(1100), "z")).unwrap();
	let _open = open.finish_at(2000).unwrap();
	whole_group(&video, 2000, "c");
	settle().await;
	let (_video, _chat) = (video.finish().unwrap(), chat.finish().unwrap());
	broadcast.close();
	finished(task).await;

	assert_eq!(stored_frames(&first, "video").await, ["0/a", "1000/b"]);
	assert_eq!(stored_frames(&second, "video").await, ["2000/c"]);
	assert_eq!(stored_frames(&first, "chat").await, ["0/x", "1000/y"]);
	assert_eq!(stored_frames(&second, "chat").await, ["1000/y", "1100/z"]);
}

/// A successor finished before its track produced anything leaves the start it was given, so the
/// next one does not go back to groups an earlier archive holds.
#[tokio::test(start_paused = true)]
async fn an_idle_handoff_keeps_its_start() {
	let store = store();
	let broadcast = broadcast::Info::new().produce();
	let video = broadcast.create_track("video", timed()).unwrap();
	whole_group(&video, 0, "a");
	let config = config().with_start("video", 1000).with_start("audio", 7);
	let (finisher, task) = spawn_finishable(&store, &broadcast, config.clone());
	subscribed(&video).await;
	settle().await;
	finisher.finish();
	let summary = finished(task).await;
	assert_eq!(ends(&summary), [("video", Some(Position::group(0)))]);

	let next = config.with_starts(&summary);
	assert_eq!(next.starts["video"], 1000);
	assert_eq!(next.starts["audio"], 7, "a track the run never held keeps its start");
}
