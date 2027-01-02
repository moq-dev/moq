//! What producers sharing a [`Budget`](budget::Budget) hold, in bytes charged and in bytes the
//! store sees them hold, never in process memory.

use object_store::path::Path;

use super::budget::{Budget, Limits, MIN};
use super::*;
use crate::mock::Op;
use crate::store::PART;

const MIB: usize = 1024 * 1024;

/// In the key of every media object, and no other.
const OBJECT: &str = "-";

/// A budget that the bytes `store` sees held must be charged to, and never past its total.
fn audited(store: &Store<Mock>, limits: Limits) -> Budget {
	let budget = Budget::new(limits).unwrap();
	audit(store, &budget, limits);
	budget
}

fn audit(store: &Store<Mock>, budget: &Budget, limits: Limits) {
	let budget = budget.clone();
	store.inner().audit(move |held| {
		let used = budget.used();
		assert!(used <= limits.total, "{used} bytes charged");
		// `.info`, markers, and group ends are not charged, and take a few bytes each.
		let held = held.saturating_sub(64 * 1024);
		assert!(held <= used, "{held} bytes held, {used} charged");
	});
}

/// A track's objects, read past the audit.
async fn stored(store: &Store<Mock>, track: &str) -> BTreeMap<String, Object> {
	objects(&Store::new(store.inner().fork(), "rec"), track, true).await
}

/// A broadcast whose cache holds little, so what its recorder keeps is the recorder's own.
fn source() -> broadcast::Producer {
	let mut info = broadcast::Info::new();
	info.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(8 * MIB as u64));
	info.produce()
}

/// A group of one frame of `size` bytes, which compresses to almost nothing.
fn large(track: &track::Producer, pts: u64, size: usize) {
	let group = track.append_group(Frame::new(ms(pts), vec![7u8; size])).unwrap();
	group.finish_at(pts + 1).unwrap();
}

/// A track of compressed frames, as a source too large for memory sends them.
fn compressed(broadcast: &broadcast::Producer, name: &str) -> track::Producer {
	let info = timed().with_compression(track::Compression::Deflate);
	broadcast.create_track(name, info).unwrap()
}

/// Many tracks with far more to record than the budget holds, on a store slower than they are,
/// stay within their producer's share. Another producer records live and finishes meanwhile.
#[tokio::test(start_paused = true)]
async fn many_large_tracks_stay_within_the_budget_beside_another_producer() {
	const TRACKS: usize = 1000;
	let (store, other) = (store(), store());
	store.inner().discard().delay_puts(OBJECT, SECOND);
	let limits = Limits::new(2 * MIN).with_group(MIN);
	let budget = audited(&store, limits);

	let broadcast = source();
	let tracks: Vec<_> = (0..TRACKS)
		.map(|index| {
			let track = compressed(&broadcast, &format!("track{index}"));
			large(&track, 0, MIB / 2);
			track.finish().unwrap()
		})
		.collect();
	let config = config().with_flush(SECOND);
	let many = spawn(&store, &broadcast, config.clone().with_budget(budget.group("many")));
	settle().await;
	assert!(budget.used() > MIN / 2, "the share is used: {}", budget.used());

	let live_broadcast = broadcast::Info::new().produce();
	let video = live_broadcast.create_track("video", timed()).unwrap();
	let single = spawn(&other, &live_broadcast, config.with_budget(budget.group("single")));
	subscribed(&video).await;
	for second in 0..5 {
		group(&video, &[(second * 1000, "a")]);
		sleep(SECOND).await;
		assert!(budget.used() <= limits.total);
	}
	let _video = video.finish().unwrap();
	live_broadcast.close();
	finished(single).await;
	assert!(!many.is_finished(), "the other finished while this one waited");
	assert_eq!(stored_frames(&other, "video").await.len(), 5);
	assert!(complete(&other).await);

	broadcast.close();
	let summary = finished(many).await;
	assert_eq!(summary.tracks().filter(|(_, end)| end.is_some()).count(), TRACKS);
	// Each stored its whole frame, and nothing stays charged.
	let stored = keys(&store).await;
	for index in 0..TRACKS {
		let key = format!("track{index}/{}", key(0, 0));
		assert!(stored.contains(&key), "{key}");
	}
	assert_eq!(budget.used(), 0);
	drop(tracks);
}

/// The largest frame MoQ carries fits the smallest share.
#[tokio::test(start_paused = true)]
async fn the_largest_frame_fits_the_smallest_share() {
	let store = store();
	store.inner().discard();
	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let tracks = ["a", "b"].map(|name| {
		let track = compressed(&broadcast, name);
		large(&track, 0, 32 * MIB);
		track.finish().unwrap()
	});
	let task = spawn(&store, &broadcast, config().with_budget(budget.group("a")));
	settle().await;
	broadcast.close();
	let summary = finished(task).await;
	assert_eq!(summary.tracks().filter(|(_, end)| end.is_some()).count(), tracks.len());
	assert_eq!(budget.used(), 0);
}

/// A track whose next frame finds no room stores what it holds at once, rather than at its flush
/// deadline, so the track waiting for that room gets it.
#[tokio::test(start_paused = true)]
async fn a_track_without_room_stores_its_object_early() {
	let store = store();
	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let (first, second) = (compressed(&broadcast, "first"), compressed(&broadcast, "second"));
	let task = spawn(&store, &broadcast, config().with_budget(budget.group("a")));
	subscribed(&first).await;
	subscribed(&second).await;
	large(&first, 0, 20 * MIB);
	settle().await;
	large(&second, 0, 20 * MIB);
	settle().await;
	assert!(stored(&store, "first").await.is_empty(), "within its flush");
	assert!(budget.used() < 21 * MIB as u64, "the second waits without its frame");

	large(&first, 1000, 1);
	settle().await;
	assert_eq!(stored(&store, "first").await.len(), 1);
	sleep(100 * SECOND).await;
	let _tracks = (first.finish().unwrap(), second.finish().unwrap());
	broadcast.close();
	finished(task).await;
	for (track, sizes) in [("first", vec![20 * MIB, 1]), ("second", vec![20 * MIB])] {
		let objects = stored(&store, track).await;
		let frames = objects
			.values()
			.flat_map(|object| &object.entries)
			.flat_map(|entry| &entry.frames);
		assert_eq!(
			frames.map(|frame| frame.payload.len()).collect::<Vec<_>>(),
			sizes,
			"{track}"
		);
	}
	assert_eq!(budget.used(), 0);
}

/// A PUT that fails returns its bytes like one that succeeds, so the tracks waiting for them go on.
#[tokio::test(start_paused = true)]
async fn a_failed_put_returns_its_bytes() {
	const TRACKS: usize = 10;
	let store = store();
	store.inner().discard().delay_puts(OBJECT, SECOND);
	for index in (0..TRACKS).step_by(2) {
		store.inner().fail_puts(&format!("track{index}/{}", key(0, 0)));
	}
	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let _tracks: Vec<_> = (0..TRACKS)
		.map(|index| {
			let track = compressed(&broadcast, &format!("track{index}"));
			large(&track, 0, 20 * MIB);
			track.finish().unwrap()
		})
		.collect();
	let task = spawn(
		&store,
		&broadcast,
		config().with_flush(SECOND).with_budget(budget.group("a")),
	);
	settle().await;
	broadcast.close();
	let summary = finished(task).await;
	for index in 0..TRACKS {
		let end = summary.end(&format!("track{index}"));
		assert_eq!(end.is_some(), index % 2 == 1, "track{index}");
	}
	assert_eq!(budget.used(), 0);
}

/// Tracks that fall due together each read their object back within the budget.
#[tokio::test(start_paused = true)]
async fn refreshes_due_together_read_back_within_the_budget() {
	const TRACKS: usize = 40;
	const SIZE: usize = 2 * MIB;
	let store = store();
	let limits = Limits::new(MIN);
	let budget = audited(&store, limits);
	let broadcast = source();
	let config = config()
		.with_flush(SECOND)
		.with_info_refresh(100 * SECOND)
		.with_budget(budget.group("a"));
	let task = spawn(&store, &broadcast, config);
	let tracks: Vec<_> = (0..TRACKS)
		.map(|index| {
			let track = compressed(&broadcast, &format!("track{index}"));
			large(&track, 0, SIZE);
			track
		})
		.collect();
	// Half stay subscribed, and half only keep what they stored.
	let (live, retired): (Vec<_>, Vec<_>) = tracks.into_iter().enumerate().partition(|(index, _)| index % 2 == 0);
	sleep(50 * SECOND).await;
	assert_eq!(budget.used(), 0, "nothing is kept for the refresh");
	drop(retired);

	for round in 0..2 {
		store.inner().delay_puts(OBJECT, SECOND).downloads();
		store.inner().take();
		sleep(100 * SECOND).await;
		let read: Vec<_> = store.inner().downloads();
		let bytes: u64 = read.iter().map(|(_, range)| range.end - range.start).sum();
		assert_eq!(read.len(), TRACKS, "round {round}: one GET per track");
		assert!(
			bytes > limits.total && bytes >= (TRACKS * SIZE) as u64,
			"{bytes} bytes read back"
		);
		let ops = store.inner().take();
		for index in 0..TRACKS {
			assert_eq!(puts(&ops, &format!("track{index}/{}", key(0, 0))), 1, "track{index}");
		}
		assert_eq!(budget.used(), 0);
	}
	let _live: Vec<_> = live.into_iter().map(|(_, track)| track.finish().unwrap()).collect();
	broadcast.close();
	finished(task).await;
}

/// A resumed producer reads each track's newest object back within the budget too.
#[tokio::test(start_paused = true)]
async fn a_resume_waits_for_room() {
	let store = store();
	let broadcast = source();
	let video = compressed(&broadcast, "video");
	let task = spawn(&store, &broadcast, config().with_flush(SECOND));
	subscribed(&video).await;
	large(&video, 0, 20 * MIB);
	sleep(2 * SECOND).await;
	assert_eq!(stored(&store, "video").await.len(), 1);
	// Stopped short of its markers, so the prefix resumes.
	task.abort();
	let _ = task.await;

	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let share = budget::Share::new(Some(&budget.group("a")));
	// A part of the object is read at a time, so that much room is enough.
	let held = share.try_charge(MIN as usize - PART as usize + 1).unwrap();
	store.inner().take();
	let object = format!("rec/video/{}", key(0, 0));
	let broadcast = source();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config().with_budget(budget.group("b")));
	settle().await;
	assert!(!task.is_finished());
	finisher.finish();
	settle().await;
	assert!(task.is_finished(), "finish interrupts the budget wait");
	let error = task.await.unwrap().expect_err("resume was interrupted");
	assert!(
		error.to_string().starts_with("Finisher::finish interrupted resume"),
		"{error}"
	);
	assert!(!error.to_string().contains("object store"), "{error}");
	assert!(!store.inner().gets().contains(&object), "no room to read it");
	assert!(!complete(&store).await);
	assert!(end(&store, "video").await.is_none());
	drop(held);
	assert_eq!(budget.used(), 0);
}

/// Records `sizes`, one group of one frame each, then stops short of the markers, so the prefix
/// resumes.
async fn interrupted(store: &Store<Mock>, track: &str, sizes: &[usize]) {
	let broadcast = source();
	let producer = compressed(&broadcast, track);
	let task = spawn(store, &broadcast, config().with_flush(SECOND));
	subscribed(&producer).await;
	for (group, size) in sizes.iter().enumerate() {
		large(&producer, group as u64 * 1000, *size);
		sleep(2 * SECOND).await;
	}
	task.abort();
	let _ = task.await;
}

/// A resumed DVR producer reads skip records back within the budget.
#[tokio::test(start_paused = true)]
async fn resumed_skip_records_wait_for_room() {
	let store = store();
	interrupted(&store, "video", &[10]).await;
	let skips = (0..1000).map(|run| 1000 + run * 3..1001 + run * 3).collect();
	let record = SkipRecord { skips }.encode(crate::VERSION).unwrap();
	let path = Path::from(format!("rec/.skips/video/{}", layout::skip_name(0).unwrap()));
	store.inner().put(&path, record.into()).await.unwrap();

	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let share = budget::Share::new(Some(&budget.group("a")));
	let held = share.try_charge(MIN as usize - 1000).unwrap();
	store.inner().take();
	let broadcast = source();
	let config = config()
		.with_dvr(Dvr::new(1000 * SECOND, Duration::ZERO))
		.with_budget(budget.group("b"));
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	settle().await;
	assert!(!task.is_finished());
	finisher.finish();
	settle().await;
	assert!(task.is_finished(), "finish interrupts the budget wait");
	let summary = finished(task).await;
	assert_eq!(summary.end("video"), Some(Position::group(1)));
	assert!(complete(&store).await);
	assert!(!store.inner().gets().contains(&path.to_string()), "no room to read it");
	drop(held);
	assert_eq!(budget.used(), 0);
}

/// Earlier releases stored objects with no ceiling. A prefix holding them, the newest included,
/// still resumes and refreshes within the smallest budget: a resume reads the newest one's table
/// alone, and each refresh copies it a part at a time.
#[tokio::test(start_paused = true)]
async fn objects_over_the_ceiling_resume_and_refresh_in_parts() {
	let store = store();
	interrupted(&store, "video", &[10]).await;
	let mut originals = Vec::new();
	for group in [1000, 2000] {
		// No two parts alike.
		let frame = |index| layout::Frame {
			timestamp: Some(group + index),
			payload: (0..17 * MIB).map(|at| (at >> 16) as u8 ^ index as u8).collect(),
		};
		let object = Object {
			frame_start: 0,
			entries: vec![layout::Entry {
				sequence: group,
				frames: vec![frame(0), frame(1)],
				end: Some(group + 2),
			}],
			skips: Some(Vec::new()),
		};
		let bytes = object.encode(crate::VERSION, true).unwrap();
		assert!(bytes.len() as u64 > MIN);
		let path = Path::from(format!("rec/video/{}", key(group, 0)));
		store.inner().put(&path, bytes.clone().into()).await.unwrap();
		originals.push((key(group, 0), bytes));
	}

	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let video = compressed(&broadcast, "video");
	let config = config()
		.with_flush(SECOND)
		.with_info_refresh(100 * SECOND)
		.with_budget(budget.group("a"));
	store.inner().take();
	let task = spawn(&store, &broadcast, config);
	subscribed(&video).await;
	settle().await;
	// A resumed object's age is unknown, so it is refreshed at once. Then a refresh fails midway,
	// and the next one makes up for it.
	let newest = format!("video/{}", key(2000, 0));
	for (wait, fails, rewritten) in [(50, false, 1), (100, true, 0), (100, false, 1)] {
		store.inner().heal_puts();
		if fails {
			store.inner().fail_puts(&newest);
		}
		sleep(wait * SECOND).await;
		let read = store.inner().downloads();
		let read: Vec<_> = read.into_iter().filter(|(path, _)| path.ends_with(&newest)).collect();
		assert!(!read.is_empty());
		for (_, range) in &read {
			assert!(range.end - range.start <= 8 * MIB as u64, "{range:?}");
		}
		let ops = store.inner().take();
		assert_eq!(puts(&ops, &newest), rewritten, "fails: {fails}");
		let aborts = ops
			.iter()
			.filter(|op| **op == Op::Abort(format!("rec/{newest}")))
			.count();
		assert_eq!(aborts, usize::from(fails), "only a failed upload is aborted");
		for (key, bytes) in &originals {
			let path = Path::from(format!("rec/video/{key}"));
			let stored = store.inner().fork().get(&path).await.unwrap().bytes().await.unwrap();
			assert!(stored == *bytes, "{key} is unchanged");
		}
	}
	// A lifecycle rule as long as the run so far expires all but what was refreshed since.
	store.inner().expire(200 * SECOND).await;
	let left = keys(&store).await;
	assert!(
		left.contains(&newest) && left.contains(&"video/.info".to_string()),
		"{left:?}"
	);
	assert!(!left.contains(&format!("video/{}", key(1000, 0))), "{left:?}");

	large(&video, 3000, 10);
	let _video = video.finish().unwrap();
	broadcast.close();
	assert_eq!(finished(task).await.end("video"), Some(Position::group(3001)));
	assert_eq!(budget.used(), 0);
}

/// Stores `bytes` as the object of `group` of an untimed track, beside its `.info`.
async fn untimed(store: &Store<Mock>, group: u64, bytes: Bytes) {
	let info = crate::Info::new(0, None).unwrap();
	store.put_info("video", &info, PutMode::Create).await.unwrap();
	let path = Path::from(format!("rec/video/{}", key(group, 0)));
	store.inner().put(&path, bytes.into()).await.unwrap();
}

/// Resumes a prefix holding an untimed track, and finishes at once.
async fn resumed(store: &Store<Mock>) -> Result<Summary> {
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let broadcast = source();
	let config = config().with_budget(budget.group("a"));
	let (finisher, task) = spawn_finishable(store, &broadcast, config);
	finisher.finish();
	let res = task.await.unwrap();
	assert_eq!(budget.used(), 0);
	res
}

/// A table of more bytes than the ceiling, or of one byte frames that would take many times its
/// bytes once decoded, resumes within the smallest budget a part at a time.
#[tokio::test(start_paused = true)]
async fn dense_tables_resume_in_parts() {
	// A zero as an eight-byte varint, so that few frames make a long table.
	const WIDE: [u8; 8] = [0xc0, 0, 0, 0, 0, 0, 0, 0];
	for (frames, size) in [(MIN as usize / 8 + 1, &WIDE[..]), (1 << 20, &[1])] {
		// Version 2, from frame 0, one entry: group 5, without an end.
		let mut bytes = vec![2, 0, 1, 5, 0];
		bytes.extend_from_slice(&(frames as u32 | 0x8000_0000).to_be_bytes());
		bytes.extend(size.repeat(frames));
		if size == [1] {
			bytes.resize(bytes.len() + frames, 7);
		} else {
			assert!(bytes.len() as u64 > MIN);
		}
		let store = store();
		untimed(&store, 5, bytes.into()).await;
		store.inner().downloads();
		let end = resumed(&store).await.unwrap().end("video");
		assert_eq!(end, Some(Position::new(5, frames as u64)));
		for (_, range) in store.inner().downloads() {
			assert!(range.end - range.start <= PART, "{range:?}");
		}
	}
}

/// An object of another size than it was listed with is refused by the first read of it, whether or
/// not its table still decodes.
#[tokio::test(start_paused = true)]
async fn a_resumed_object_of_another_size_is_refused() {
	let store = store();
	let object = |len: u8| Bytes::from([&[2, 0, 1, 5, 0, 1, len][..], &vec![7; len as usize]].concat());
	untimed(&store, 5, object(3)).await;
	store.inner().snapshot().await;
	untimed(&store, 5, object(60)).await;
	store.inner().take();
	let path = format!("rec/video/{}", key(5, 0));
	let err = resumed(&store).await.unwrap_err();
	assert!(matches!(&err, Error::Conflict(at) if *at == path), "{err:?}");
	let gets = store.inner().gets();
	assert_eq!(gets.iter().filter(|at| **at == path).count(), 1);
}

/// Table slots are charged as they are allocated, not as frames fill them, so a track of tiny
/// frames stores its object before the slots to come overrun its share.
#[tokio::test(start_paused = true)]
async fn allocated_slots_are_charged() {
	const SLOT: u64 = size_of::<layout::Frame>() as u64;
	const ENTRY: u64 = size_of::<layout::Entry>() as u64;
	let store = store();
	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_budget(budget.group("a")));
	subscribed(&video).await;
	let groups = [1, 3, 1025, 1, 600];
	let (mut slots, mut payload) = (0, 0);
	for (index, frames) in (0u64..).zip(groups) {
		let frame = || Frame::new(ms(index), vec![7u8]);
		let mut group = video.append_group(frame()).unwrap();
		for _ in 1..frames {
			group.write_frame(frame()).unwrap();
		}
		group.finish_at(index + 1).unwrap();
		settle().await;
		// Each list doubles, from one.
		slots += u64::next_power_of_two(frames) * SLOT;
		payload += frames;
		let entries = (index + 1).next_power_of_two() * ENTRY;
		let charged = size_of::<Object>() as u64 + slots + entries + payload;
		assert_eq!(budget.used(), charged, "group {index}");
	}

	// Room for a few frames more, but not for the slots after the ones left.
	let share = budget::Share::new(Some(&budget.group("b")));
	let held = share.try_charge((MIN - budget.used() - 1000 * SLOT) as usize).unwrap();
	assert!(stored(&store, "video").await.is_empty(), "within its flush");
	let frame = || Frame::new(ms(5), vec![7u8]);
	let mut group = video.append_group(frame()).unwrap();
	for _ in 1..600 {
		group.write_frame(frame()).unwrap();
	}
	group.finish_at(6).unwrap();
	settle().await;
	assert_eq!(stored(&store, "video").await.len(), 1, "stored for want of room");
	drop(held);
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
	let stored = stored(&store, "video").await;
	let entries = stored.values().flat_map(|object| &object.entries);
	let frames: usize = entries.map(|entry| entry.frames.len()).sum();
	assert_eq!(frames as u64, groups.iter().sum::<u64>() + 600);
	assert_eq!(budget.used(), 0);
}

/// Tracks whose refresh comes due while they wait for room keep their place, so each goes on
/// recording even when the line is longer than the interval.
#[tokio::test(start_paused = true)]
async fn a_refresh_keeps_a_waiting_frames_place() {
	const TRACKS: usize = 8;
	const SIZE: usize = 20 * MIB;
	let store = store();
	// Only one object fits at a time, so a turn of the line takes far longer than the interval.
	store.inner().delay_puts(OBJECT, SECOND);
	let budget = audited(&store, Limits::new(MIN));
	let broadcast = source();
	let config = config()
		.with_flush(SECOND)
		.with_info_refresh(4 * SECOND)
		.with_budget(budget.group("a"));
	let task = spawn(&store, &broadcast, config);
	let tracks: Vec<_> = (0..TRACKS)
		.map(|index| compressed(&broadcast, &format!("track{index}")))
		.collect();
	for round in 0..3 {
		for track in &tracks {
			large(track, round * 1000, SIZE);
		}
		// A turn to store each group and one to refresh after it, with some to spare.
		sleep(SECOND * (2 * TRACKS as u32) * 2).await;
		for index in 0..TRACKS {
			let stored = stored(&store, &format!("track{index}")).await;
			let entries = stored.values().flat_map(|object| &object.entries);
			let frames: usize = entries.map(|entry| entry.frames.len()).sum();
			assert_eq!(frames as u64, round + 1, "track{index}");
		}
	}
	let _tracks: Vec<_> = tracks.into_iter().map(|track| track.finish().unwrap()).collect();
	broadcast.close();
	finished(task).await;
	assert_eq!(budget.used(), 0);
}

/// A finish ends a track that waits for room, whoever holds it and however long their store takes.
#[tokio::test(start_paused = true)]
async fn a_finish_does_not_wait_for_room() {
	let (stuck, store) = (store(), store());
	stuck.inner().hold_puts(&key(0, 0));
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);

	// Stores one frame, then waits for room both to read on and to refresh it.
	let broadcast = source();
	let (live, idle) = (compressed(&broadcast, "live"), compressed(&broadcast, "idle"));
	let (finisher, task) = spawn_finishable(&store, &broadcast, config.clone().with_budget(budget.group("b")));
	subscribed(&live).await;
	subscribed(&idle).await;
	large(&live, 0, MIB);
	large(&idle, 0, MIB);
	settle().await;
	drop(idle);
	sleep(2 * SECOND).await;

	let other = source();
	let hog = compressed(&other, "hog");
	large(&hog, 0, 32 * MIB);
	let hogging = spawn(&stuck, &other, config.with_budget(budget.group("a")));
	sleep(2 * SECOND).await;
	large(&live, 1000, MIB);
	sleep(20 * SECOND).await;
	assert!(budget.used() > 32 * MIB as u64, "all of it is held by the stuck store");

	finisher.finish();
	let summary = finished(task).await;
	assert_eq!(summary.end("live"), Some(Position::group(1)));
	assert_eq!(summary.end("idle"), Some(Position::group(1)));

	stuck.inner().release();
	drop(hog);
	other.close();
	finished(hogging).await;
	assert_eq!(budget.used(), 0);
}

/// A frame lost while its track waited for room gives that room up, even if no other frame comes.
#[tokio::test(start_paused = true)]
async fn a_frame_lost_while_waiting_holds_no_room() {
	let (stuck, store) = (store(), store());
	stuck.inner().hold_puts(OBJECT);
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let config = config().with_flush(SECOND);
	let (other, broadcast) = (source(), source());
	let hog = compressed(&other, "hog");
	large(&hog, 0, 32 * MIB);
	let hogging = spawn(&stuck, &other, config.clone().with_budget(budget.group("a")));
	sleep(2 * SECOND).await;
	let held = budget.used();

	let video = compressed(&broadcast, "video");
	let task = spawn(&store, &broadcast, config.with_budget(budget.group("b")));
	subscribed(&video).await;
	let lost = video.append_group(Frame::new(ms(0), vec![7u8; MIB])).unwrap();
	settle().await;
	assert_eq!(budget.used(), held, "the frame waits");
	lost.abort();
	stuck.inner().release();
	settle().await;
	assert_eq!(budget.used(), 0, "nothing is left to hold");

	drop(hog);
	other.close();
	finished(hogging).await;
	let _video = video.finish().unwrap();
	broadcast.close();
	finished(task).await;
}

/// A skip at track end needs credit even if there is nothing else to flush.
#[tokio::test(start_paused = true)]
async fn a_trailing_skip_waits_for_room_then_stores_on_track_end() {
	let store = store();
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let share = budget::Share::new(Some(&budget.group("holder")));
	let held = share.try_charge(MIN as usize).unwrap();
	let broadcast = source();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let task = spawn(&store, &broadcast, config().with_budget(budget.group("a")));
	subscribed(&video).await;
	video.requests().skip_groups(0..10);
	video.finish_at(Position::group(10)).unwrap();
	broadcast.close();
	settle().await;
	assert!(!task.is_finished());
	assert!(skip_records(&store, "video").await.is_empty());
	drop(held);
	let summary = finished(task).await;
	assert_eq!(summary.end("video"), Some(Position::group(10)));
	let records = skip_records(&store, "video").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![0..10]);
	assert_eq!(budget.used(), 0);
}

#[tokio::test(start_paused = true)]
async fn finish_interrupts_an_ended_tracks_skip_wait() {
	let store = store();
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let share = budget::Share::new(Some(&budget.group("holder")));
	let held = share.try_charge(MIN as usize).unwrap();
	let broadcast = source();
	let mut video = broadcast.create_track("video", timed()).unwrap();
	let (finisher, task) = spawn_finishable(&store, &broadcast, config().with_budget(budget.group("a")));
	subscribed(&video).await;
	video.requests().skip_groups(0..10);
	video.finish_at(Position::group(10)).unwrap();
	settle().await;
	finisher.finish();
	settle().await;
	assert!(task.is_finished(), "no store or budget release is needed to finish");
	assert_eq!(finished(task).await.end("video"), Some(Position::group(0)));
	assert!(skip_records(&store, "video").await.is_empty());
	drop(held);
	assert_eq!(budget.used(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_late_skip_beside_an_idle_group_wakes_when_room_returns() {
	let store = store();
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let broadcast = source();
	let video = broadcast.create_track("video", timed()).unwrap();
	let req = video.requests();
	let config = config().with_flush(SECOND).with_budget(budget.group("a"));
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	subscribed(&video).await;
	req.drop_groups(0..10).unwrap();
	let _open = req.create_group(Frame::new(ms(10), "a")).unwrap();
	sleep(2 * SECOND).await;
	assert_eq!(stored(&store, "video").await.len(), 1);
	let share = budget::Share::new(Some(&budget.group("holder")));
	let held = share.try_charge(MIN as usize).unwrap();
	req.skip_groups(0..10);
	sleep(2 * SECOND).await;
	assert!(skip_records(&store, "video").await.is_empty());
	drop(held);
	sleep(2 * SECOND).await;
	let records = skip_records(&store, "video").await;
	assert_eq!(records[&layout::skip_name(0).unwrap()].skips, vec![0..10]);
	finisher.finish();
	finished(task).await;
	assert_eq!(budget.used(), 0);
}

/// A claim may already own the bytes by the time its track wakes. Do not spend them
/// on a skip or a due DVR delete while the frame waits.
#[tokio::test(start_paused = true)]
async fn a_waiting_frame_defers_pruning_and_skips() {
	let store = store();
	let budget = Budget::new(Limits::new(MIN)).unwrap();
	let broadcast = source();
	let video = broadcast.create_track("video", timed()).unwrap();
	let config = config()
		.with_flush(SECOND)
		.with_dvr(Dvr::new(10 * SECOND, Duration::ZERO))
		.with_budget(budget.group("a"));
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	subscribed(&video).await;
	let req = video.requests();
	for pts in [0, 1] {
		req_group(&req, &[(pts, "a")]);
		sleep(2 * SECOND).await;
	}
	assert_eq!(stored(&store, "video").await.len(), 2);
	let share = budget::Share::new(Some(&budget.group("holder")));
	let held = share.try_charge(MIN as usize).unwrap();
	req_group(&req, &[(2, "b")]);
	settle().await;
	req.skip_groups(3..10);
	sleep(12 * SECOND).await;
	assert!(!task.is_finished());
	assert_eq!(stored(&store, "video").await.len(), 2, "no prune");
	assert!(skip_records(&store, "video").await.is_empty());
	drop(held);
	sleep(2 * SECOND).await;
	assert!(!stored(&store, "video").await.contains_key(&key(0, 0)));
	assert_eq!(skip_records(&store, "video").await.len(), 1);
	finisher.finish();
	finished(task).await;
	assert_eq!(budget.used(), 0);
}

#[tokio::test(start_paused = true)]
async fn refresh_without_dvr_rewrites_every_piece_of_the_newest_group() {
	let store = store();
	let broadcast = source();
	let video = broadcast.create_track("video", timed()).unwrap();
	let config = config().with_flush(SECOND).with_info_refresh(10 * SECOND);
	let (finisher, task) = spawn_finishable(&store, &broadcast, config);
	subscribed(&video).await;
	group(&video, &[(0, "old")]);
	sleep(2 * SECOND).await;
	let mut open = video.append_group(Frame::new(ms(1), "head")).unwrap();
	sleep(2 * SECOND).await;
	for pts in [2, 3] {
		open.write_frame(Frame::new(ms(pts), "next")).unwrap();
		sleep(2 * SECOND).await;
	}
	store.inner().take();
	sleep(4 * SECOND).await;
	let ops = store.inner().take();
	assert_eq!(puts(&ops, &format!("video/{}", key(0, 0))), 0);
	for frame in 0..3 {
		assert_eq!(puts(&ops, &format!("video/{}", key(1, frame))), 1, "{ops:?}");
	}
	finisher.finish();
	finished(task).await;
}

/// However frames, skips, and failures interleave, two producers sharing the smallest budget store
/// every byte their tracks published, or refuse just the tracks whose PUT failed.
#[tokio::test(start_paused = true)]
async fn random_tracks_sharing_a_budget_store_everything() {
	for seed in 1..=6u64 {
		let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
		let mut random = move |below: u64| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state % below
		};
		let store = store();
		store.inner().discard().delay_puts(OBJECT, SECOND / 2);
		store.inner().fail_puts("b1/0");
		let budget = audited(&store, Limits::new(MIN));
		let config = config()
			.with_flush(SECOND)
			.with_info_refresh(None)
			.with_budget(budget.group("a"));

		let mut producers = Vec::new();
		let mut published = BTreeMap::new();
		for name in ["a", "b"] {
			let broadcast = broadcast::Info::new().produce();
			let recorded = Store::new(store.inner().clone(), format!("rec/{name}"));
			let task = spawn(&recorded, &broadcast, config.clone());
			let tracks: Vec<_> = (0..4)
				.map(|index| {
					let name = format!("{name}{index}");
					(compressed(&broadcast, &name), name)
				})
				.collect();
			for (track, _) in &tracks {
				subscribed(track).await;
			}
			producers.push((broadcast, tracks, task));
		}
		for round in 0..6u64 {
			for (_, tracks, _) in &producers {
				for (track, name) in tracks {
					let pts = round * 1000;
					if random(4) == 0 {
						track.requests().skip_groups(pts..pts + 1);
						continue;
					}
					let sizes = (0..1 + random(3)).map(|_| [1, 1000, MIB, 6 * MIB][random(4) as usize]);
					let sizes: Vec<_> = sizes.collect();
					let frame = |index: u64, size: usize| Frame::new(ms(pts + index), vec![7u8; size]);
					let mut group = track.append_group(frame(0, sizes[0])).unwrap();
					for (index, size) in (1..).zip(&sizes[1..]) {
						group.write_frame(frame(index, *size)).unwrap();
					}
					group.finish_at(pts + 10).unwrap();
					*published.entry(name.clone()).or_insert(0) += sizes.iter().sum::<usize>();
				}
			}
			sleep(SECOND * random(3) as u32).await;
		}
		for (broadcast, tracks, task) in producers {
			let _tracks: Vec<_> = tracks.into_iter().map(|(track, _)| track.finish().unwrap()).collect();
			broadcast.close();
			finished(task).await;
		}
		assert_eq!(budget.used(), 0, "seed {seed}");

		let fork = Store::new(store.inner().fork(), "rec");
		for (name, bytes) in published {
			let mut held = 0;
			for key in keys(&fork).await {
				if key.starts_with(&format!("{}/{name}/0", &name[..1])) {
					// The store kept each object's size in its place.
					let size = String::from_utf8(get(&fork, &key).await.unwrap().to_vec()).unwrap();
					held += size.parse::<usize>().unwrap();
				}
			}
			match name.as_str() {
				"b1" => assert_eq!(held, 0, "seed {seed}"),
				// Each object adds its table.
				_ => assert!(
					(bytes..bytes + 4096).contains(&held),
					"seed {seed} {name}: {held} of {bytes}"
				),
			}
		}
	}
}
