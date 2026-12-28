use super::*;

/// Longer than any segment here stays served once it leaves the default window's playlist.
const GRACE: Duration = Duration::from_secs(30);

// Listing the segment that slides a predecessor's last one out drops that identity, and closing its
// claim under the listing one's nests two locks of one class, which `KIO_LOCK_ORDER=1` (set by
// `just rs test`) refuses. Resized twice, since the first identity's claim is made elsewhere and so
// is another class.
#[tokio::test(start_paused = true)]
async fn listing_releases_a_replaced_replacement() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 0..3 {
		media.gop(sequence);
	}
	test.listed("video0", 1).await;
	resize(&mut test, 1280);
	for sequence in 3..6 {
		media.gop(sequence);
	}
	test.listed("video0", 4).await;
	let replaced = Arc::downgrade(&test.rendition("video0"));
	resize(&mut test, 1920);
	assert!(replaced.upgrade().is_some(), "its segments are still listed");

	// Nothing renders until it is gone: a snapshot would release it too, without the claim held.
	for sequence in 6..23 {
		media.gop(sequence);
	}
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(replaced.upgrade().is_some(), "players may still fetch its segments");
	kio::clock::sleep(GRACE).await;
	media.gop(23);
	for _ in 0..500 {
		if replaced.strong_count() == 0 {
			break;
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	assert_eq!(replaced.strong_count(), 0, "none of its segments is left to serve");
	assert!(test.listed("video0", 22).await.media_sequence > 5);
}

// A new generation releases each replacement's predecessor while it holds the feed, often the last
// reference to it, whose drop must wait for the feed: it takes the claim a watcher holds to stamp.
#[tokio::test(start_paused = true)]
async fn a_new_generation_releases_the_last_hold_on_a_predecessor() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	test.renditions.fanout().set_generation(Some("run-1".into()));
	let old = Arc::downgrade(&test.rendition("video0"));
	test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(1280);
	test.sync();
	assert!(old.upgrade().is_some(), "the replacement still lists its predecessor");

	test.renditions.fanout().set_generation(Some("run-2".into()));
	assert!(old.upgrade().is_none(), "the new run kept the old one's rendition");
}

// A replacement reading a track behind the segments already listed opens only segments it will skip.
// Replaced again, it never lists one, so it must not outlast the update that replaced it.
#[tokio::test(start_paused = true)]
async fn replacements_listing_nothing_are_released() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 100..103 {
		media.gop(sequence);
	}
	test.listed("video0", 101).await;
	let mut behind = test.publish("behind");
	test.catalog.video.renditions.get_mut("video0").unwrap().track = Some("behind".into());
	let mut replaced = Vec::new();
	for index in 0..20 {
		replaced.push(Arc::downgrade(&test.rendition("video0")));
		resize(&mut test, 1280 + index);
		// The first identity lists its last segment, and each replacement completes one it skips.
		media.gop(103 + u64::from(index));
		behind.gop(u64::from(index));
		// Nothing renders in between: only the updates may release them.
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	let held = replaced.iter().filter(|identity| identity.strong_count() > 0).count();
	assert_eq!(held, 1, "only the first identity lists segments");
	assert_eq!(numbers(&test.rendition("video0").snapshot()), [100, 101, 102]);
}

// A group off the grid may still open a segment its replacement would list, so it keeps an identity
// waiting on it, but only until it closes without listing that segment.
#[tokio::test(start_paused = true)]
async fn replacements_that_waited_in_vain_are_released() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 0..3 {
		media.gop(sequence);
	}
	test.listed("video0", 1).await;
	let mut replaced = Vec::new();
	for index in 0..20 {
		replaced.push(Arc::downgrade(&test.rendition("video0")));
		let track = format!("next{index}");
		test.catalog.video.renditions.get_mut("video0").unwrap().track = Some(track.clone());
		test.sync();
		// Ends the replaced identity, whose group stays in segment 2, before this one reads its own.
		media.finish();
		media = test.publish(&track);
		media.at(5_000);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	let held = replaced.iter().filter(|identity| identity.strong_count() > 0).count();
	assert!(
		held <= 2,
		"{held} held: the one listing segments and the one still waiting"
	);
	assert_eq!(numbers(&test.rendition("video0").snapshot()), [0, 1, 2]);
}

// Players may hold segments an identity listed before its timestamps went back and cleared them, so
// whatever is listed next under another init starts a discontinuity, though that identity is gone.
#[tokio::test(start_paused = true)]
async fn a_replacement_starts_a_discontinuity_after_a_cleared_window() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 10..13 {
		media.gop(sequence);
	}
	test.listed("video0", 11).await;
	// As a rewind does, which moq-net refuses on a timed track such as this one.
	let cleared = test.rendition("video0");
	cleared.live().clear();

	// Replaced twice: the first replacement never reads any media.
	let read = |test: &mut Groups, track: &str| {
		test.catalog.video.renditions.get_mut("video0").unwrap().track = Some(track.into());
		test.sync();
	};
	read(&mut test, "unread");
	media.cut();
	kio::clock::sleep(Duration::from_millis(10)).await;
	let window = cleared.live().window();
	assert!(window.closed && window.segments.is_empty(), "it listed another");
	read(&mut test, "next");
	let mut next = test.publish("next");
	for sequence in 13..16 {
		next.gop(sequence);
	}
	let snapshot = test.listed("video0", 14).await;
	assert_eq!(numbers(&snapshot), [13, 14]);
	let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
	let sequence = snapshot.discontinuity_sequence;
	assert!(breaks[0] || sequence > 0, "{breaks:?} at {sequence}");
}

// A group still waiting to be placed has no segment number to hand over, yet the segment it may list
// is under another init than the newest identity's.
#[tokio::test(start_paused = true)]
async fn a_replaced_replacement_starts_a_discontinuity_after_an_unplaced_group() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	// Off the grid and past the next line, so once its successor starts it is segment 1.
	let mut group = media.open(500);
	kio::clock::sleep(Duration::from_millis(10)).await;
	resize(&mut test, 1280);
	resize(&mut test, 1920);
	let frame = vp8_frame(2_300_000, false);
	hang::container::Frame {
		timestamp: frame.timestamp,
		payload: frame.payload,
	}
	.write_to(&mut group)
	.unwrap();
	group.finish().unwrap();
	for sequence in 2..5 {
		media.gop(sequence);
	}
	let snapshot = test.listed("video0", 3).await;
	assert_eq!(numbers(&snapshot), [1, 2, 3]);
	let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
	assert_eq!(breaks, [false, true, false]);
}

// A rendition replaced once per segment never lists one while it is current, so with nobody
// rendering only the updates can release the identities the window slid past.
#[tokio::test(start_paused = true)]
async fn replacements_listing_a_segment_each_slide_out() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	let mut replaced = Vec::new();
	media.gop(0);
	for sequence in 1..100 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		replaced.push(Arc::downgrade(&test.rendition("video0")));
		resize(&mut test, 1280 + sequence as u32);
		media.gop(sequence);
	}
	kio::clock::sleep(GRACE).await;
	media.gop(100);
	kio::clock::sleep(Duration::from_millis(10)).await;
	let held = replaced.iter().filter(|identity| identity.strong_count() > 0).count();
	// Each lists one segment, and the newest may not have listed its own yet.
	let listed = test.rendition("video0").snapshot().segments.len();
	assert!(listed > 1);
	assert!(held <= listed + 2, "{held} held for {listed} segments");
}

// A request in flight on a replacement outlives its own replacement: the playlist it renders still
// lists every segment, so the media sequence never goes back on the next reload.
#[tokio::test(start_paused = true)]
async fn a_replaced_replacement_still_lists_its_predecessors_segments() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 0..3 {
		media.gop(sequence);
	}
	test.listed("video0", 1).await;
	resize(&mut test, 1280);
	for sequence in 3..5 {
		media.gop(sequence);
	}
	let listed = numbers(&test.listed("video0", 3).await);
	let replaced = test.rendition("video0");
	resize(&mut test, 1920);
	assert_eq!(numbers(&replaced.snapshot()), listed);
	assert_eq!(numbers(&test.rendition("video0").snapshot()), listed);
}

// Replacements piling up behind a predecessor's stuck group each go with the update that replaced
// them, watch included. The one the catalog then removes ends only after the predecessor's last
// segment, whether or not its watch had started by then.
#[tokio::test(start_paused = true)]
async fn a_retired_replacement_waits_for_its_predecessor_alone() {
	for started in [true, false] {
		let mut test = Groups::with(&["video0"], &[]);
		let mut media = test.publish("video0");
		media.gop(0);
		let group = media.open(2_000);
		test.listed("video0", 0).await;
		kio::clock::sleep(Duration::from_millis(10)).await;

		let first = test.rendition("video0");
		let mut replaced = Vec::new();
		let mut holds = Vec::new();
		for index in 0..20 {
			test.catalog.video.renditions.get_mut("video0").unwrap().track = Some(format!("next{index}"));
			test.sync();
			if started || index < 19 {
				kio::clock::sleep(Duration::from_millis(10)).await;
				holds.push(Arc::strong_count(&first));
			}
			replaced.push(Arc::downgrade(&test.rendition("video0")));
		}
		let held = replaced.iter().filter(|identity| identity.strong_count() > 0).count();
		assert_eq!(held, 1, "started {started}: only the newest is left");
		assert!(
			holds.iter().all(|count| *count == holds[0]),
			"started {started}: replaced watches still wait on the predecessor: {holds:?}"
		);

		let last = test.rendition("video0");
		test.catalog.video.renditions.clear();
		test.sync();
		kio::clock::sleep(Duration::from_millis(100)).await;
		let snapshot = last.snapshot();
		assert_eq!(numbers(&snapshot), [0], "started {started}");
		assert!(!snapshot.finished, "started {started}: segment 1 is still to come");

		group.finish_at(4_000).unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		let snapshot = last.snapshot();
		assert_eq!(numbers(&snapshot), [0, 1], "started {started}");
		assert!(snapshot.finished, "started {started}: nothing is left to list");
	}
}

// However fast a rendition is replaced, the predecessors kept only for players still fetching hold
// no more rows than one window does.
#[tokio::test(start_paused = true)]
async fn unlisted_predecessors_are_bounded() {
	const EACH: u64 = 100;
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	let mut replaced = Vec::new();
	for index in 0..5 {
		for sequence in index * EACH..(index + 1) * EACH {
			media.gop(sequence);
			// Let the live watcher keep up, whose feed holds 30 seconds.
			if sequence % 10 == 9 {
				kio::clock::sleep(Duration::from_millis(10)).await;
			}
		}
		replaced.push(Arc::downgrade(&test.rendition("video0")));
		resize(&mut test, 1280 + index as u32);
	}
	media.gop(5 * EACH);
	kio::clock::sleep(Duration::from_millis(10)).await;
	let held: Vec<_> = replaced.iter().map(|identity| identity.strong_count() > 0).collect();
	assert_eq!(held, [false, false, true, true, true], "the last still lists its own");
}

// A timeline that goes back may number its segments as a predecessor's, so none outlasts it,
// whether the playlist still lists the predecessor or only its players are served.
#[tokio::test(start_paused = true)]
async fn a_rewind_releases_every_predecessor() {
	for (newest, listed) in [(5, true), (23, false)] {
		let mut test = Groups::with(&["video0"], &[]);
		let mut media = test.publish("video0");
		for sequence in 0..3 {
			media.gop(sequence);
		}
		test.listed("video0", 1).await;
		let old = test.rendition("video0");
		resize(&mut test, 1280);
		for sequence in 3..=newest {
			media.gop(sequence);
		}
		let snapshot = test.listed("video0", newest - 1).await;
		assert_eq!(numbers(&snapshot).contains(&0), listed);
		let new = test.rendition("video0");
		let id = segments::Id {
			generation: None,
			tag: old.tag().to_string(),
			at: segments::At::Sequence(0),
		};
		assert!(new.start_segment(&id).unwrap().is_some());
		assert!(new.segment(&id).await.unwrap().is_some());
		new.rewind();
		assert!(new.start_segment(&id).unwrap().is_none(), "listed {listed}");
		assert_eq!(Arc::strong_count(&old), 1, "listed {listed}");
	}
}
