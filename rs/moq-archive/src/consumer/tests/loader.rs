//! What a replay reads and holds stays within one budget while the store stalls or fails.

use super::*;
use crate::consumer::loader::{Line, Loader, TURNS};

/// Untimed track `t` with one group per object, `count` of them besides the newest.
async fn singles(count: u64) -> Archive {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	for sequence in 0..=count {
		archive.object("t", 0, groups(&[sequence])).await;
	}
	archive
}

fn key(sequence: u64, frame: u64) -> String {
	let start = layout::Start { group: sequence, frame };
	format!("rec/t/{}", start.name().unwrap())
}

/// Serve `store` as [`serve`] does, keeping at most `cache` bytes of objects.
async fn serve_cached(store: &Store<Mock>, cache: u64) -> (broadcast::Producer, JoinHandle<Result<()>>) {
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_refresh(REFRESH).with_cache(cache);
	let consumer = Consumer::open(store.clone(), broadcast.clone(), config).await.unwrap();
	(broadcast, tokio::spawn(consumer.run()))
}

fn spawn_fetch(broadcast: &broadcast::Producer, sequence: u64) -> JoinHandle<moq_net::Result<Vec<String>>> {
	let track = broadcast.consume().track("t").unwrap();
	tokio::spawn(async move {
		let mut group = track.fetch_group(sequence, None).await?;
		let mut frames = Vec::new();
		while let Some(frame) = group.read_frame().await? {
			frames.push(read(frame.timestamp, frame.payload));
		}
		Ok(frames)
	})
}

/// Let everything that can run without the clock do so.
async fn settle() {
	sleep(Duration::from_millis(1)).await;
}

fn object_lists(ops: &[Op]) -> usize {
	let of_track = |op: &&Op| matches!(op, Op::List { prefix, .. } if prefix == "rec/t");
	ops.iter().filter(of_track).count()
}

/// However many fills want one object, they share a GET, though no cache keeps it for them, and
/// one GET and one listing answer for all of them when it fails.
#[tokio::test(start_paused = true)]
async fn fills_for_one_object_share_a_read() {
	for fail in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		let sequences: Vec<u64> = (0..200).collect();
		archive.object("t", 0, groups(&sequences)).await;
		archive.object("t", 0, groups(&[200])).await;
		let (broadcast, _run) = serve_cached(&archive.store, 0).await;
		let mock = archive.store.inner().clone();
		let gate = mock.stall_gets(&key(0, 0));
		if fail {
			mock.fail_gets(&key(0, 0));
		}
		mock.take();

		let fetches: Vec<_> = sequences.iter().map(|&i| spawn_fetch(&broadcast, i)).collect();
		settle().await;
		gate.add_permits(1000);
		settle().await;
		for (sequence, fetch) in fetches.into_iter().enumerate() {
			let fetched = fetch.await.unwrap();
			match fail {
				true => assert!(fetched.is_err()),
				false => assert_eq!(fetched.unwrap(), expected(false, sequence as u64, 0..1)),
			}
		}
		let ops = mock.take();
		assert_eq!(object_lists(&ops), usize::from(fail), "fail {fail}");
		assert_eq!(object_gets(ops).len(), 1, "fail {fail}");
	}
}

/// Fills take a fixed number of turns, and the live feed reads beside them: a stalled history
/// delays neither the refresh nor what it finds.
#[tokio::test(start_paused = true)]
async fn waiting_fills_leave_the_live_feed_its_turn() {
	let count = 5 * TURNS as u64;
	let archive = singles(count).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut live = follow(&broadcast, "t").await;
	assert_eq!(next_open(&mut live).await, count);
	let mock = archive.store.inner().clone();
	let gates: Vec<_> = (0..count).map(|sequence| mock.stall_gets(&key(sequence, 0))).collect();
	let fetches: Vec<_> = (0..count).map(|sequence| spawn_fetch(&broadcast, sequence)).collect();
	settle().await;
	assert_eq!(mock.reading().0, TURNS);

	for sequence in count + 1..count + 4 {
		archive.object("t", 0, groups(&[sequence])).await;
		let arrived = timeout(2 * REFRESH, next_open(&mut live)).await;
		assert_eq!(arrived.expect("the live feed is not held back"), sequence);
	}
	assert_eq!(mock.reading(), (TURNS, TURNS + 1));

	for gate in gates {
		gate.add_permits(1);
	}
	for (sequence, fetch) in fetches.into_iter().enumerate() {
		assert_eq!(fetch.await.unwrap().unwrap(), expected(false, sequence as u64, 0..1));
	}
	assert!(mock.reading().1 <= TURNS + 1);
}

/// The next group's start, however long its content stays open.
async fn next_open(reader: &mut track::Ordered) -> u64 {
	reader.next_group().await.unwrap().unwrap().start
}

/// A range replaced again and again while the store stalls leaves only its last read behind:
/// each earlier one stops if it started, and leaves the line if it had not.
#[tokio::test(start_paused = true)]
async fn a_replaced_range_leaves_no_read_behind() {
	for busy in [false, true] {
		let archive = Archive::new();
		archive.track("t", 0, true).await;
		for sequence in 0..=100 {
			archive.object("t", 0, vec![timed(sequence, 0..1)]).await;
		}
		let (broadcast, _run) = serve(&archive.store).await;
		let mock = archive.store.inner().clone();
		let gate = mock.stall_gets("rec/t/");
		let others = if busy { TURNS as u64 } else { 0 };
		let _others: Vec<_> = (0..others).map(|i| spawn_fetch(&broadcast, i * 1000)).collect();
		settle().await;
		mock.take();

		// Each start is a time inside a group, which only a look through the archive places.
		let range = |sequence: u64| {
			let start = track::Start::Time(sequence * 1000 + 500);
			Subscription::default().with_ranges([track::Range::from(start).with_order(Order::Ascending)])
		};
		let track = broadcast.consume().track("t").unwrap();
		let mut reader = track.subscribe(range(20)).await.unwrap();
		let waiter = kio::Waiter::noop();
		for sequence in 20..=90 {
			reader.update(range(sequence)).unwrap();
			let _ = reader.poll_recv_group(&waiter);
			settle().await;
			let reading = mock.reading().0;
			assert!(reading <= (others as usize + 1).min(TURNS), "{reading} reads run");
		}
		if busy {
			assert!(object_gets(mock.take()).is_empty(), "every turn was taken");
		}
		mock.take();
		gate.add_permits(1000);
		settle().await;
		let gets = object_gets(mock.take());
		let abandoned = (20..90).find(|sequence| gets.contains(&key(sequence * 1000, 0)));
		assert_eq!(abandoned, None, "busy {busy}");
	}
}

/// A group split across objects waits for its turn before it reads any, so however many are asked
/// for, only as many as have a turn hold one while waiting for the next.
#[tokio::test(start_paused = true)]
async fn split_groups_hold_objects_only_in_their_turn() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	let count = 3 * TURNS as u64;
	for sequence in 0..count {
		archive.object("t", 0, vec![frames(false, sequence, 0..1)]).await;
		archive.object("t", 1, vec![frames(false, sequence, 1..2)]).await;
	}
	archive.object("t", 0, groups(&[count])).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mock = archive.store.inner().clone();
	let gates: Vec<_> = (0..count).map(|sequence| mock.stall_gets(&key(sequence, 1))).collect();
	// Every group is asked for before the first head arrives.
	let head = mock.stall_gets("-0000000000000000000");
	mock.take();
	let fetches: Vec<_> = (0..count).map(|sequence| spawn_fetch(&broadcast, sequence)).collect();
	settle().await;
	head.add_permits(count as usize);
	settle().await;
	let heads = object_gets(mock.take())
		.iter()
		.filter(|get| get.ends_with("-0000000000000000000"))
		.count();
	assert!((1..=TURNS).contains(&heads), "{heads} groups hold their head");
	for gate in gates {
		gate.add_permits(1);
	}
	for (sequence, fetch) in fetches.into_iter().enumerate() {
		assert_eq!(fetch.await.unwrap().unwrap(), expected(false, sequence as u64, 0..2));
	}
	assert!(mock.reading().1 <= TURNS + 1);
}

/// A split group the cache holds is served at once, however long the store stalls for others.
#[tokio::test(start_paused = true)]
async fn a_cached_split_group_waits_for_no_turn() {
	let archive = singles(TURNS as u64).await;
	let split = 50;
	archive.object("t", 0, vec![frames(false, split, 0..1)]).await;
	archive.object("t", 1, vec![frames(false, split, 1..2)]).await;
	archive.object("t", 0, groups(&[60])).await;
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_refresh(REFRESH);
	let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), config)
		.await
		.unwrap();
	// Cache its objects apart from the track, which would answer from its own copy.
	for frame in 0..2 {
		let (index, path) = (&consumer.tracks["t"].index, key(split, frame).into());
		let object = consumer.loader.object(index, &path, (split, frame), false, Line::Live);
		assert!(object.await.unwrap().is_some());
	}
	let _run = tokio::spawn(consumer.run());

	let mock = archive.store.inner().clone();
	let _gate = mock.stall_gets("rec/t/");
	let _stalled: Vec<_> = (0..TURNS as u64)
		.map(|sequence| spawn_fetch(&broadcast, sequence))
		.collect();
	settle().await;
	assert_eq!(mock.reading().0, TURNS);
	let fetched = timeout(REFRESH, spawn_fetch(&broadcast, split)).await;
	assert_eq!(
		fetched.expect("nothing is read").unwrap().unwrap(),
		expected(false, split, 0..2)
	);
}

/// Split groups pruned while their fills wait for a turn give it up before reading what bounds the
/// hole they leave, so they never hold every turn while waiting for one.
#[tokio::test(start_paused = true)]
async fn split_groups_pruned_in_line_give_up_their_turn() {
	let blockers = TURNS as u64;
	let archive = singles(blockers).await;
	let splits = blockers + 1..3 * blockers;
	for sequence in splits.clone() {
		archive.object("t", 0, vec![frames(false, sequence, 0..1)]).await;
		archive.object("t", 1, vec![frames(false, sequence, 1..2)]).await;
	}
	archive.object("t", 0, groups(&[100])).await;
	archive.object("t", 0, groups(&[101])).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mock = archive.store.inner().clone();
	let gate = mock.stall_gets("rec/t/");
	let blocked: Vec<_> = (0..blockers)
		.map(|sequence| spawn_fetch(&broadcast, sequence))
		.collect();
	settle().await;
	let waiting: Vec<_> = splits
		.clone()
		.map(|sequence| spawn_fetch(&broadcast, sequence))
		.collect();
	settle().await;

	for sequence in 0..=splits.end - 1 {
		for frame in 0..1 + u64::from(sequence > blockers) {
			let path = object_store::path::Path::from(key(sequence, frame));
			mock.delete(&path).await.unwrap();
		}
	}
	gate.add_permits(1000);
	for fetch in blocked.into_iter().chain(waiting) {
		let fetched = timeout(REFRESH, fetch).await.expect("no fill holds up the others");
		not_found(fetched.unwrap());
	}
	assert_eq!(fetch(&broadcast, "t", 100).await.unwrap(), expected(false, 100, 0..1));
}

/// Reads that fail together share the listing that says whether their objects are gone.
#[tokio::test(start_paused = true)]
async fn failed_reads_share_a_confirming_listing() {
	for gone in [false, true] {
		let count = TURNS as u64;
		let archive = singles(count).await;
		let (broadcast, _run) = serve(&archive.store).await;
		let mock = archive.store.inner().clone();
		let gate = mock.stall_gets("rec/t/");
		if !gone {
			mock.fail_gets("rec/t/");
		}
		let fetches: Vec<_> = (0..count).map(|sequence| spawn_fetch(&broadcast, sequence)).collect();
		settle().await;
		if gone {
			for sequence in 0..count {
				archive.prune("t", sequence).await;
			}
		}
		mock.take();
		let listing = mock.stall_lists();
		gate.add_permits(100);
		settle().await;
		assert_eq!(object_lists(&mock.take()), 1, "one is in flight, gone {gone}");
		listing.add_permits(100);
		settle().await;
		// The first failure started one, and those that failed since share the next.
		let lists = object_lists(&mock.take());
		assert!(lists <= 1, "{lists} more, gone {gone}");
		for fetch in fetches {
			let fetched = fetch.await.unwrap();
			match gone {
				true => not_found(fetched),
				false => assert!(fetched.is_err()),
			}
		}
	}
}

/// A refresh that joins a read waiting in line starts it, and a caller who holds a turn starts
/// its own, but abandoning those starts nothing more: reads stay within the turns.
#[tokio::test(start_paused = true)]
async fn started_reads_stay_within_the_turns() {
	let archive = singles(100).await;
	let mock = archive.store.inner().clone();
	let _gate = mock.stall_gets("rec/t/");
	let info = Info::new(0, None).unwrap();
	let skips = layout::track_skips_dir(archive.store.prefix(), "t").unwrap();
	let index = Arc::new(index::Shared::new(Index::new(archive.dir("t"), skips, &info).unwrap()));
	let loader = Arc::new(Loader::new(archive.store.clone(), 0, None));
	let load = |sequence: u64, line: Line| {
		let (loader, index) = (loader.clone(), index.clone());
		let path = object_store::path::Path::from(key(sequence, 0));
		tokio::spawn(async move { loader.object(&index, &path, (sequence, 0), false, line).await })
	};

	let waiting: Vec<_> = (0..50).map(|sequence| load(sequence, Line::Back)).collect();
	settle().await;
	assert_eq!(mock.reading().0, TURNS);
	mock.take();

	let live = load(49, Line::Live);
	settle().await;
	assert_eq!(object_gets(mock.take()), [key(49, 0)]);
	live.abort();
	settle().await;
	assert_eq!(mock.reading().0, TURNS + 1, "a fill still waits for it");

	// Every turn is given up but the live feed's read, then taken by fills that start the reads
	// others wait for and leave.
	for fill in &waiting[..TURNS] {
		fill.abort();
	}
	settle().await;
	for sequence in 15..45 {
		let turn = timeout(Duration::from_millis(1), loader.turn()).await;
		if let Ok(_turn) = turn {
			let held = load(sequence, Line::Held);
			settle().await;
			held.abort();
		}
		settle().await;
		assert!(mock.reading().0 <= TURNS + 1);
	}

	for fill in waiting {
		fill.abort();
	}
	settle().await;
	assert_eq!(mock.reading().0, 0, "nobody waits for any");
}

/// The cache keeps an object as large as its whole capacity.
#[tokio::test(start_paused = true)]
async fn an_object_of_the_whole_cache_is_kept() {
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	let mut entries = groups(&[0, 1]);
	entries[0].frames[0].payload = Bytes::from(vec![0; 1024 * 1024]);
	archive.object("t", 0, entries.clone()).await;
	archive.object("t", 0, groups(&[2])).await;
	let weight = Object {
		frame_start: 0,
		entries,
		skips: None,
	}
	.weight();
	for (cache, gets) in [(weight, 1), (weight - 1, 2)] {
		let (broadcast, _run) = serve_cached(&archive.store, cache).await;
		let mock = archive.store.inner();
		mock.take();
		for sequence in [0, 1] {
			fetch(&broadcast, "t", sequence).await.unwrap();
		}
		assert_eq!(object_gets(mock.take()).len(), gets, "a cache of {cache}");
	}
}

/// A reader slower than an open group's stored head keeps the object it reads from while few do.
/// Past that the object is let go of and read again, and the reader gets every frame either way.
#[tokio::test(start_paused = true)]
async fn slow_readers_of_open_groups_hold_few_objects() {
	const FRAMES: u64 = 160;
	let archive = Archive::new();
	archive.track("t", 0, false).await;
	let payload = |index: u64| Bytes::from(vec![index as u8; 256 * 1024]);
	let mut entry = frames(false, 0, 0..FRAMES);
	for (index, frame) in (0..).zip(&mut entry.frames) {
		frame.payload = payload(index);
	}
	archive.object("t", 0, vec![entry]).await;
	archive
		.object("t", FRAMES, vec![frames(false, 0, FRAMES..FRAMES + 1)])
		.await;

	for others in [0, TURNS] {
		// The group is over what an open one keeps, so the fetch asks the archive for its head.
		let broadcast = broadcast::Info::new().produce();
		let config = Config::default().with_refresh(REFRESH).with_cache(0);
		let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), config)
			.await
			.unwrap();
		let _holds: Vec<_> = (0..others).map(|_| consumer.loader.hold().unwrap()).collect();
		assert_eq!(consumer.loader.hold().is_some(), others == 0);
		let _run = tokio::spawn(consumer.run());
		let mock = archive.store.inner().clone();
		mock.take();
		let track = broadcast.consume().track("t").unwrap();
		let mut group = track.fetch_group(0, None).await.unwrap();
		for index in 0..FRAMES {
			let frame = timeout(REFRESH, group.read_frame()).await.unwrap().unwrap().unwrap();
			assert_eq!(frame.payload, payload(index));
			settle().await;
		}
		let last = timeout(REFRESH, group.read_frame()).await.unwrap().unwrap().unwrap();
		assert_eq!(last.payload, frame(false, 0, FRAMES).payload);
		let head = key(0, 0);
		let gets = object_gets(mock.take()).iter().filter(|get| **get == head).count();
		match others {
			0 => assert_eq!(gets, 1),
			// Once for every run of small frames, of a mebibyte or more, rather than each frame.
			_ => assert!((2..=FRAMES as usize / 4).contains(&gets), "read {gets} times"),
		}
	}
}

/// A listing the store fails once, of the archive, a track, or its skip records, is tried again a
/// refresh later: the replay goes on, and answers what it missed as if it had never failed.
#[tokio::test(start_paused = true)]
async fn a_failed_listing_is_tried_again() {
	for failing in ["rec", "rec/t", "rec/.skips/t"] {
		let archive = Archive::new();
		archive.track("t", 0, false).await;
		archive.object_v3("t", groups(&[0]), vec![]).await;
		archive.skip_record("t", 0, std::iter::once(5..6).collect()).await;
		let (broadcast, run) = serve(&archive.store).await;
		let mut live = follow(&broadcast, "t").await;
		assert_eq!(next_open(&mut live).await, 0);

		let mock = archive.store.inner();
		mock.take();
		mock.fail_next_list(failing);
		archive.object_v3("t", groups(&[3]), vec![]).await;
		archive.skip_record("t", 1, std::iter::once(1..3).collect()).await;
		sleep(REFRESH + Duration::from_millis(1)).await;
		let (tracks, _) = lists(&mock.take());
		assert_eq!(tracks, 1, "{failing}: tried again only at the next refresh");
		assert!(!run.is_finished(), "{failing}");

		assert_eq!(timeout(REFRESH, next_open(&mut live)).await.unwrap(), 3, "{failing}");
		fetch_verdicts(&broadcast, "t", &[(1, Verdict::Skipped), (2, Verdict::Skipped)]).await;

		// The end waits for a listing that succeeds, asked for or stored alike.
		mock.fail_next_list(failing);
		archive.end("t", End::Finish(At { group: 4, frame: 0 })).await;
		archive.complete().await;
		assert!(
			timeout(4 * REFRESH, live.next_group())
				.await
				.unwrap()
				.unwrap()
				.is_none()
		);
		assert_eq!(live.finished().await.unwrap(), Position::group(4));
	}
}

/// A host's finish whose listing fails is tried again a refresh later rather than at once, read or
/// not. Opening has no listing to fall back on, so there it fails.
#[tokio::test(start_paused = true)]
async fn a_failed_final_listing_is_tried_again() {
	for failing in ["rec", "rec/t"] {
		let archive = singles(1).await;
		let mock = archive.store.inner().clone();
		mock.fail_next_list(failing);
		let broadcast = broadcast::Info::new().produce();
		let config = Config::default().with_refresh(REFRESH);
		let opened = Consumer::open(archive.store.clone(), broadcast.clone(), config.clone()).await;
		assert!(opened.is_err(), "{failing}");

		let broadcast = broadcast::Info::new().produce();
		let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), config)
			.await
			.unwrap();
		let finisher = consumer.finisher();
		let _run = tokio::spawn(consumer.run());
		settle().await;
		mock.fail_next_list(failing);
		mock.take();
		finisher.finish();
		sleep(REFRESH / 2).await;
		assert_eq!(lists(&mock.take()).0, 1, "{failing}");
		sleep(REFRESH).await;
		assert_eq!(lists(&mock.take()).0, 1, "{failing}");
		let mut reader = subscribe(&broadcast, "t").await;
		assert_eq!(next(&mut reader).await.unwrap().0, 0);
		assert_eq!(next(&mut reader).await.unwrap().0, 1);
		assert!(next(&mut reader).await.is_none(), "{failing}: the replay ended");
	}
}
