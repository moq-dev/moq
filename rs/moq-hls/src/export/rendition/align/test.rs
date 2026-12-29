use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;

use super::super::super::{grid, segments};
use super::Bounds;

fn row(segment: u64, start: u64, end: u64, stop: bool) -> segments::Row {
	let pts = moq_net::Timestamp::from_millis(start).unwrap();
	segments::Row {
		index: segment,
		segment,
		tag: Arc::from("tag"),
		groups: grid::Groups::one(start),
		parts: Vec::new(),
		duration: Duration::from_millis(end - start),
		pts,
		media: pts,
		end: Duration::from_millis(end),
		discontinuity: 0,
		broken: false,
		stop,
		complete: true,
		content: None,
		original: None,
	}
}

/// 3 s GOPs opening 1.5 s before each line, from segment 1.
fn early(count: u64) -> Vec<segments::Row> {
	(1..=count)
		.map(|n| row(n, n * 3_000 - 1_500, n * 3_000 + 1_500, false))
		.collect()
}

fn bounds(audio: Option<u64>, front: Option<u64>) -> Bounds {
	Bounds {
		front,
		audio: audio.map(Duration::from_millis),
		slack: Duration::from_secs(3) / grid::SLACK,
		target: Duration::from_secs(6),
		slid: false,
	}
}

fn skip(rows: &[segments::Row], audio: Option<u64>, front: Option<u64>) -> usize {
	bounds(audio, front).skip(&rows.iter().collect::<Vec<_>>())
}

fn waits(rows: &[segments::Row], audio: Option<u64>, front: Option<u64>) -> bool {
	bounds(audio, front).waits(&rows.iter().collect::<Vec<_>>())
}

#[test]
fn opens_at_the_first_covered_segment() {
	let rows = early(5);
	assert_eq!(skip(&rows, None, None), 0, "video alone");
	assert_eq!(skip(&rows, Some(3_000), None), 1);
	assert_eq!(skip(&rows, Some(1_500), None), 0, "covered from the start");
	assert_eq!(skip(&rows, Some(1_600), None), 0, "within the slack");
	assert_eq!(
		skip(&rows, Some(3_000), Some(1)),
		1,
		"a served playlist drops one segment"
	);
}

#[test]
fn an_unserved_playlist_waits_only_for_audio_near_it() {
	assert!(waits(&early(1), Some(3_000), None));
	assert_eq!(skip(&early(1), Some(3_000), None), 0, "rendered before it waited");
	assert!(waits(&early(1), Some(10_000), None));
	assert!(!waits(&early(1), Some(3_600_000), None), "on another timeline");
	assert!(!waits(&early(1), Some(3_000), Some(1)), "already served");
	assert!(!waits(&early(2), Some(3_000), None), "covered");
	assert!(!waits(&early(1), None, None), "video alone");
}

#[test]
fn late_audio_does_not_cut_off_a_served_playlist() {
	let rows = early(5);
	assert_eq!(skip(&rows, Some(12_000), Some(1)), 0);
	assert_eq!(skip(&rows, Some(12_000), None), 4);
}

#[test]
fn a_sliding_playlist_keeps_three_segments() {
	let slid = |rows: &[segments::Row]| {
		let bounds = Bounds {
			slid: true,
			..bounds(Some(3_000), None)
		};
		bounds.skip(&rows.iter().collect::<Vec<_>>())
	};
	assert_eq!(slid(&early(2)), 0);
	assert_eq!(slid(&early(3)), 0);
	assert_eq!(slid(&early(4)), 1);
}

#[test]
fn a_skipped_segment_takes_the_gaps_it_covers() {
	let rows = [
		row(1, 1_500, 4_500, false),
		row(2, 4_500, 4_500, true),
		row(3, 4_500, 7_500, false),
	];
	assert_eq!(skip(&rows, Some(2_000), None), 2);
}

proptest! {
	/// However the two windows slide and whenever a playlist is served, one never opens before the
	/// last, never drops more than a target duration beyond the window's own, and never empties.
	#[test]
	fn a_served_playlist_only_moves_forward(
		steps in proptest::collection::vec((0u64..3, 0u64..3, 0u64..20_000), 1..40),
	) {
		let (mut from, mut to) = (1, 1);
		let mut audio = None;
		let mut front = None;
		for (evict, append, start) in steps {
			to += append;
			from = (from + evict).min(to);
			audio = audio.max(Some(start + from * 1_000));
			let rows: Vec<_> = early(to).split_off(from as usize - 1);
			let skipped = skip(&rows, audio, front);
			prop_assert!(skipped < rows.len(), "the playlist emptied");
			let first = &rows[skipped];
			prop_assert!(front <= Some(first.segment));
			if let Some(front) = front {
				prop_assert!(first.segment <= from.max(front) + 2);
			}
			front = Some(first.segment);
		}
	}
}
