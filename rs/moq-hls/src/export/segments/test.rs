use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

fn media_row(segment: u64, group: u64, pts_ms: u64, duration_ms: u64) -> Row {
	let pts = moq_net::Timestamp::from_millis(pts_ms).unwrap();
	Row {
		index: segment,
		segment,
		tag: Arc::from(tag("video.hls", b"")),
		groups: super::super::grid::Groups::one(group),
		parts: Vec::new(),
		duration: Duration::from_millis(duration_ms),
		pts,
		media: pts,
		end: Duration::try_from(pts).unwrap() + Duration::from_millis(duration_ms),
		discontinuity: 0,
		broken: false,
		stop: false,
		complete: true,
		content: None,
		original: None,
	}
}

fn gap_row(segment: u64, pts_ms: u64, duration_ms: u64) -> Row {
	Row {
		stop: true,
		groups: Default::default(),
		..media_row(segment, segment, pts_ms, duration_ms)
	}
}

fn assert_consecutive(window: &Window) {
	for (i, row) in window.segments.iter().enumerate() {
		assert_eq!(
			row.segment,
			window.sequence + i as u64,
			"non-consecutive window: sequence={} at index {i} had segment {}",
			window.sequence,
			row.segment
		);
	}
}

/// A post-pause gap jump emits a full `MAX_SEGMENTS` burst of gaps starting past the
/// pre-jump rows. Committing the burst under one write lock keeps every concurrent
/// playlist snapshot consecutive (`rows[i].segment == sequence + i`).
#[test]
fn push_all_commits_post_pause_gap_burst_atomically() {
	let live = Producer::new(0);
	// Larger than MAX_SEGMENTS * 2 s so the pre-jump row only evicts once the full
	// MAX_SEGMENTS burst lands, maximizing the mid-burst inconsistency window if pushed one by one.
	let window = Duration::from_secs(600);
	live.push(media_row(0, 0, 0, 2_000), window);

	let ready = Barrier::new(2);
	let done = AtomicBool::new(false);
	let mut base = 1_000u64;

	std::thread::scope(|scope| {
		let reader = scope.spawn(|| {
			ready.wait();
			loop {
				let snapshot = live.window();
				assert_consecutive(&snapshot);
				if done.load(Ordering::Acquire) {
					break;
				}
			}
		});

		ready.wait();
		for round in 0..32u64 {
			let first = base + round * (MAX_SEGMENTS as u64 + 1_000);
			let burst = (first..first + MAX_SEGMENTS as u64).map(|seg| gap_row(seg, seg * 2_000, 2_000));
			live.push_all(burst, window, None);
		}
		base += 31 * (MAX_SEGMENTS as u64 + 1_000);
		done.store(true, Ordering::Release);
		reader.join().unwrap();
	});

	let snapshot = live.window();
	assert_consecutive(&snapshot);
	assert_eq!(snapshot.sequence, base);
	assert_eq!(snapshot.segments.len(), MAX_SEGMENTS);
}

/// A lone group ages from its GROUP_END, so ahead of a pause it leaves the playlist before its
/// row's later end would expire it.
#[test]
fn a_group_ending_before_a_pause_expires_from_its_end() {
	let expiry = Some(Expiry {
		max_age: Duration::from_millis(7_500),
		segment: Duration::from_secs(2),
	});
	let listed = |content| {
		let live = Producer::new(0);
		let first = Row {
			content,
			..media_row(0, 0, 0, 2_000)
		};
		let rows = [first, gap_row(1, 2_000, 2_000), media_row(2, 2, 4_000, 2_000)];
		live.push_all(rows, Duration::from_secs(50), expiry);
		live.window().sequence
	};
	assert_eq!(listed(Some(Duration::from_millis(500))), 1);
	// Content running to the row's end or past it ages from the row's end.
	assert_eq!(listed(None), 0);
	assert_eq!(listed(Some(Duration::from_millis(2_500))), 0);
}

/// Unlisted media is bounded however fast it leaves the playlist, dropping the oldest first.
#[test]
fn grace_is_bounded() {
	let live = Producer::new(0);
	let last = 2 * MAX_SEGMENTS as u64;
	// Long enough that none expires while the test runs.
	const MINUTE: u64 = 60_000;
	for segment in 0..=last {
		live.push(
			media_row(segment, segment, segment * MINUTE, MINUTE),
			Duration::from_millis(MINUTE),
		);
	}
	let tag = tag("video.hls", b"");
	let first = live.window().sequence;
	assert!(first > MAX_SEGMENTS as u64);
	let served: Vec<_> = (0..first)
		.filter(|segment| live.row(&tag, *segment).is_some())
		.collect();
	assert_eq!(served, (first - MAX_SEGMENTS as u64..first).collect::<Vec<_>>());
}
