//! Kept out of `decode.rs`, which the `decode_clock` bench compiles on its own.

use std::time::Duration;

use kio::clock::Instant;
use proptest::prelude::*;

use super::decode::{Bound, DecodeClock, MAX_HELD_FRAMES, MAX_REORDER, Settle};

const DELAY: Duration = Duration::from_millis(500);

/// The deepest lookahead, with no declared decode delay.
const DEEPEST: Bound = Bound::Ticks {
	floor: 0,
	lookahead: MAX_REORDER,
};

/// One frame read: its PTS, how long after the last it arrived, and its payload size.
type Read = (u64, Duration, usize);

/// Each frame and its DTS in the order released, settling as an exporter does after every read
/// and flushing at the end. `rescan` scans every held pair again on each release.
fn decode_times(reads: &[Read], bound: Bound, max_bytes: usize, rescan: bool) -> Vec<(usize, i128)> {
	let mut clock = DecodeClock::default();
	let mut latest = Instant::ZERO;
	let mut out = Vec::new();
	let mut drain = |clock: &mut DecodeClock<usize>, latest: Option<Instant>| {
		loop {
			let settle = latest.map_or(Settle::All, |latest| clock.settle(bound, latest, DELAY, max_bytes));
			if rescan {
				clock.rescan();
			}
			let Some(released) = clock.pop(bound, settle) else {
				break;
			};
			out.push(released);
		}
	};
	for (index, &(pts, after, bytes)) in reads.iter().enumerate() {
		latest = latest.saturating_add(after);
		clock.push(index, pts, latest, bytes);
		drain(&mut clock, Some(latest));
	}
	drain(&mut clock, None);
	out
}

fn bounds() -> impl Strategy<Value = Bound> {
	prop_oneof![
		(0..20_000u64, 0..=MAX_REORDER).prop_map(|(floor, lookahead)| Bound::Ticks { floor, lookahead }),
		(1..=33u32).prop_map(Bound::Pictures),
	]
}

proptest! {
	/// Scanning each pair once gives every frame the decode time a full rescan does, in any order
	/// and through every way a frame settles: a later PTS, a count, an overdue wait, the byte
	/// budget and the final flush.
	#[test]
	fn scanning_each_pair_once_keeps_every_decode_time(
		reads in proptest::collection::vec(
			(0..400_000u64, (0..200u64).prop_map(Duration::from_millis), 0..1_000usize),
			1..200,
		),
		bound in bounds(),
		max_bytes in prop_oneof![Just(usize::MAX), 0..40_000usize],
	) {
		prop_assert_eq!(
			decode_times(&reads, bound, max_bytes, false),
			decode_times(&reads, bound, max_bytes, true)
		);
	}
}

/// Frames read at once in one PTS shape, settled as an exporter does: the most a drained clock
/// held, and the pairs it examined.
fn burst(frames: u64, pts: Pts, max_bytes: usize) -> (usize, usize) {
	let mut clock = DecodeClock::default();
	let mut most = 0;
	for index in 0..frames {
		clock.push((), pts(index), Instant::ZERO, 0);
		while clock
			.pop(DEEPEST, clock.settle(DEEPEST, Instant::ZERO, DELAY, max_bytes))
			.is_some()
		{}
		most = most.max(clock.len());
	}
	while clock.pop(DEEPEST, Settle::All).is_some() {}
	(most, clock.examined())
}

/// A frame's PTS, by its index in decode order.
type Pts = fn(u64) -> u64;

/// PTS shapes that never settle by a later PTS: stuck, running backward, and shuffled.
const SHAPES: [(&str, Pts); 3] = [
	("flat", |_| 1_000_000),
	("backward", |index| 1_000_000 - index),
	("shuffled", |index| 1_000_000 + index * 7_919 % 100_003),
];

/// The pairs examined grow with the frames read, not with the frames held, whether the byte
/// budget or the count settles them.
#[test]
fn pairs_examined_are_linear_in_the_frames_read() {
	for (name, pts) in SHAPES {
		for frames in [2_000u64, 8_000, 32_000] {
			for max_bytes in [50_000, usize::MAX] {
				let (_, examined) = burst(frames, pts, max_bytes);
				// Each pair once, and at most one unsettled pair ending each release's scan.
				let most = 2 * frames as usize;
				assert!(examined <= most, "{name}: {examined} pairs for {frames} frames");
			}
		}
	}
}

/// Frames too small to fill the byte budget still settle by count, at the decode times a full
/// rescan gives.
#[test]
fn a_drained_clock_holds_a_bounded_count_of_frames() {
	for (name, pts) in SHAPES {
		let (most, _) = burst(8_000, pts, usize::MAX);
		assert_eq!(most, MAX_HELD_FRAMES, "{name}");

		let reads: Vec<Read> = (0..3_000).map(|index| (pts(index), Duration::ZERO, 0)).collect();
		let [once, rescanned] = [false, true].map(|rescan| decode_times(&reads, DEEPEST, usize::MAX, rescan));
		assert_eq!(once, rescanned, "{name}");
	}
}

/// The fastest pictures any level allows, reordered across the whole span, never reach the count:
/// only a later PTS settles them.
#[test]
fn the_fastest_conforming_stream_settles_by_time() {
	let slot = |rank: u64| 1_000_000 + rank * 90_000 / 960;
	let last = MAX_HELD_FRAMES as u64 - 1;
	let mut clock = DecodeClock::default();
	for rank in [0, last].into_iter().chain(1..last) {
		clock.push(rank, slot(rank), Instant::ZERO, 0);
		assert!(clock.settle(DEEPEST, Instant::ZERO, DELAY, usize::MAX) == Settle::Due);
		assert_eq!(clock.pop(DEEPEST, Settle::Due), None);
	}
	assert_eq!(clock.len(), MAX_HELD_FRAMES);
	clock.push(last + 1, slot(last + 1), Instant::ZERO, 0);
	assert_eq!(clock.pop(DEEPEST, Settle::Due).map(|(rank, _)| rank), Some(0));
}
