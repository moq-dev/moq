use super::*;

/// A live join with a range starting at or after the group it joined keeps its bounds, so
/// the copy sends no update widening it from group zero; a range below that group, or one
/// beside a range from the oldest group, widens the span to group zero.
#[test]
fn a_live_join_keeps_its_bounds_for_a_range_it_already_delivers() {
	let live = |min: Option<Duration>, start: u64| {
		let first = match min {
			Some(min) => track::Range::from(track::Start::Live {
				min: Some(min),
				max: Some(std::time::Duration::ZERO),
			}),
			None => track::Range::ALL,
		};
		track::Subscription::default().with_ranges([
			first,
			track::Range {
				start: crate::track::Start::Time(start),
				end: None,
				..Default::default()
			},
		])
	};
	let joined = Some(10);
	assert_eq!(wire_bounds(&live(Some(Duration::ZERO), 10), joined), (None, None));
	assert_eq!(wire_bounds(&live(Some(Duration::ZERO), 19), joined), (None, None));
	assert_eq!(wire_bounds(&live(Some(Duration::ZERO), 9), joined), (Some(0), None));
	assert_eq!(wire_bounds(&live(Some(Duration::ZERO), 19), None), (Some(0), None));
	// A range from the oldest group is history, which reaches back to group zero.
	assert_eq!(wire_bounds(&live(None, 19), joined), (Some(0), None));
}

/// A range from the oldest group, history, asks from group zero, alone or beside a live
/// join, before and after the join is placed, so the publisher delivers the backlog it holds.
#[test]
fn an_oldest_range_asks_from_group_zero() {
	let oldest = track::Range::from(track::Start::Oldest);
	let live = track::Range::from(track::Start::LATEST);
	let asking = |ranges: &[track::Range]| track::Subscription::default().with_ranges(ranges.iter().copied());
	for ranges in [vec![oldest], vec![oldest, live], vec![live, oldest]] {
		let subscription = asking(&ranges);
		assert_eq!(wire_start(&subscription), Some(0), "{ranges:?}");
		for joined in [None, Some(10)] {
			assert_eq!(
				wire_bounds(&subscription, joined),
				(Some(0), None),
				"{ranges:?} {joined:?}"
			);
		}
	}
	let bounded = [track::Range {
		start: track::Start::Oldest,
		end: Some(4),
		..Default::default()
	}];
	assert_eq!(wire_bounds(&asking(&bounded), None), (Some(0), Some(5)));
	// A live join alone asks from the live edge, whatever its max.
	let patient = track::Range::from(track::Start::Live {
		min: Some(Duration::ZERO),
		max: Some(Duration::from_secs(10)),
	});
	for subscription in [asking(&[live]), asking(&[patient])] {
		assert_eq!(wire_start(&subscription), None, "{subscription:?}");
		assert_eq!(wire_bounds(&subscription, Some(10)), (None, None), "{subscription:?}");
	}
}

/// A start at the group the live join began keeps the join: a from-oldest reader on a join
/// answered with no Largest, which began at group 0, sends no update. Any other start still
/// bounds the span.
#[test]
fn a_start_at_the_joined_group_keeps_the_live_join() {
	let from = |start: u64| track::Subscription::default().with_start(Some(start));
	assert_eq!(wire_bounds(&from(0), Some(0)), (None, None));
	assert_eq!(wire_bounds(&from(10), Some(10)), (None, None));
	assert_eq!(wire_bounds(&from(0), Some(10)), (Some(0), None));
	assert_eq!(wire_bounds(&from(12), Some(10)), (Some(12), None));
	assert_eq!(wire_bounds(&from(0), None), (Some(0), None));
	// A range from the oldest group reaches no further back than a join that began at group 0.
	let oldest = track::Subscription::default()
		.with_ranges([track::Range::from(track::Start::Oldest)])
		.with_max(None);
	assert_eq!(wire_bounds(&oldest, Some(0)), (None, None));
	assert_eq!(wire_bounds(&oldest, Some(10)), (Some(0), None));
}

/// The live join is the draft's own: the subscription starts after the live edge and a
/// `StartGroup=1` fill covers the current group's head, so every object arrives exactly
/// once and the group still starts at a decodable point.
#[test]
fn live_joins_the_current_group_with_a_fill() {
	assert_eq!(
		subscribe_join(None, None, Version::Draft22),
		Join {
			filter: Filter::NextObject,
			fill: Some(ietf::Fill {
				group_order: None,
				filter: Some(Filter::Relative(1)),
				range_filters: false,
			}),
			fetch: false,
		}
	);
}

/// A start we can name absolutely is inside the subscription's own range, so there is no
/// head outside it to fill.
#[test]
fn a_past_start_is_absolute() {
	assert_eq!(
		subscribe_join(Some(7), Some(10), Version::Draft22),
		Join {
			filter: Filter::Absolute {
				start: ietf::Location { group: 7, object: 0 },
				end: Some(ietf::EndLocation { group: 9, object: None }),
			},
			fill: None,
			fetch: false,
		}
	);
}

/// The whole track joins live with no filter on every draft, and fetches what came before.
#[test]
fn the_whole_track_is_unfiltered() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		assert_eq!(
			subscribe_join(Some(0), None, version),
			Join {
				filter: Filter::Unfiltered,
				fill: None,
				fetch: false,
			}
		);
	}
}

/// A draft-18 live join gets its current group's head through a joining FETCH.
#[test]
fn older_drafts_join_live_without_an_absolute_start() {
	let version = Version::Draft18;
	for (start, end) in [(None, None), (None, Some(10))] {
		assert_eq!(
			subscribe_join(start, end, version),
			Join {
				filter: Filter::NextObject,
				fill: None,
				fetch: true,
			},
			"{version} from {start:?} to {end:?}"
		);
	}
}
