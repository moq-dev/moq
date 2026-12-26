use super::*;
use crate::ietf::GroupOrder;

/// Objects 0 through 4 of group 100 are published.
const LARGEST: LiveEdge = LiveEdge {
	latest: Some(100),
	largest: Some(Location { group: 100, object: 4 }),
	next: Some(Location { group: 100, object: 5 }),
	reported: None,
};

/// A fill with an explicit Location Filter and no range filters.
fn fill(filter: Filter) -> ietf::Fill {
	ietf::Fill {
		group_order: None,
		filter: Some(filter),
		range_filters: false,
	}
}

/// The canonical current-group join: a fill one group back covers the published head
/// of the current group, capped at the Largest Object snapshot.
#[test]
fn current_group_fill() {
	assert_eq!(
		fill_range(fill(Filter::Relative(1)), Filter::NextObject, LARGEST),
		FillServe::Range {
			start: Location { group: 100, object: 0 },
			last: 100,
			until: Some(5)
		}
	);
}

/// A fill of the next group starts past the Largest Object, which for a Fetch is
/// always empty, as is an explicit Next Object.
#[test]
fn a_future_fill_is_empty() {
	assert_eq!(
		fill_range(fill(Filter::Relative(0)), Filter::NextObject, LARGEST),
		FillServe::Empty
	);
	assert_eq!(
		fill_range(fill(Filter::NextObject), Filter::NextObject, LARGEST),
		FillServe::Empty
	);
}

/// Nothing published means every fill range is empty; no stream is owed.
#[test]
fn no_content_means_no_fill() {
	assert_eq!(
		fill_range(fill(Filter::Relative(1)), Filter::NextObject, LiveEdge::default()),
		FillServe::Empty
	);
	assert_eq!(
		fill_range(fill(Filter::Unfiltered), Filter::NextObject, LiveEdge::default()),
		FillServe::Empty
	);
}

/// A fill of a past group is served whole.
#[test]
fn a_past_group_fill_is_served_whole() {
	assert_eq!(
		fill_range(
			fill(Filter::Absolute {
				start: Location { group: 7, object: 0 },
				end: Some(EndLocation { group: 7, object: None }),
			}),
			Filter::NextObject,
			LARGEST
		),
		FillServe::Range {
			start: Location { group: 7, object: 0 },
			last: 7,
			until: None
		}
	);
}

/// Object bounds inside the group carry through to the served slice.
#[test]
fn object_bounds_trim_the_group() {
	assert_eq!(
		fill_range(
			fill(Filter::Absolute {
				start: Location { group: 100, object: 2 },
				end: Some(EndLocation {
					group: 100,
					object: Some(3)
				}),
			}),
			Filter::NextObject,
			LARGEST
		),
		FillServe::Range {
			start: Location { group: 100, object: 2 },
			last: 100,
			until: Some(4)
		}
	);
}

/// An end past the edge is capped at the Largest Object, per the Fetch rules.
#[test]
fn the_end_is_capped_at_the_largest_object() {
	assert_eq!(
		fill_range(
			fill(Filter::Absolute {
				start: Location { group: 100, object: 0 },
				end: Some(EndLocation {
					group: 100,
					object: Some(1000),
				}),
			}),
			Filter::NextObject,
			LARGEST
		),
		FillServe::Range {
			start: Location { group: 100, object: 0 },
			last: 100,
			until: Some(5)
		}
	);
}

/// A fill spanning several groups is served oldest first, capped at Largest Object, and
/// refused only newest first. Counting groups back from Largest is still refused.
#[test]
fn a_multi_group_fill_is_served_ascending() {
	let whole = Filter::Absolute {
		start: Location { group: 7, object: 2 },
		end: Some(EndLocation { group: 9, object: None }),
	};
	for (filter, served) in [
		(
			Filter::Unfiltered,
			Some(FillServe::Range {
				start: Location { group: 0, object: 0 },
				last: 100,
				until: Some(5),
			}),
		),
		(Filter::Relative(3), None),
		(
			whole,
			Some(FillServe::Range {
				start: Location { group: 7, object: 2 },
				last: 9,
				until: None,
			}),
		),
	] {
		for order in [GroupOrder::Ascending, GroupOrder::Descending] {
			let mut request = fill(filter);
			request.group_order = Some(order);
			let want = match order {
				GroupOrder::Ascending => served.unwrap_or(FillServe::Unsupported),
				_ => FillServe::Unsupported,
			};
			assert_eq!(
				fill_range(request, Filter::NextObject, LARGEST),
				want,
				"{filter:?} {order:?}"
			);
		}
	}
}

/// A Range Filter narrows which objects pass; refusing beats serving objects the
/// peer excluded.
#[test]
fn a_range_filtered_fill_is_unsupported() {
	let fill = ietf::Fill {
		group_order: None,
		filter: Some(Filter::Relative(1)),
		range_filters: true,
	};
	assert_eq!(fill_range(fill, Filter::NextObject, LARGEST), FillServe::Unsupported);
}

/// An omitted Location Filter inherits the subscription's, per the draft: a fill
/// scope carries only the settings that differ.
#[test]
fn an_omitted_filter_inherits_the_subscription() {
	let empty = ietf::Fill::default();
	// A Next Object subscription inherited into a Fetch is always empty.
	assert_eq!(fill_range(empty, Filter::NextObject, LARGEST), FillServe::Empty);
	// A current-group subscription inherited into the fill covers its head.
	assert_eq!(
		fill_range(empty, Filter::Relative(1), LARGEST),
		FillServe::Range {
			start: Location { group: 100, object: 0 },
			last: 100,
			until: Some(5)
		}
	);
}

/// A backwards range is empty, not an error.
#[test]
fn a_backwards_range_is_empty() {
	assert_eq!(
		fill_range(
			fill(Filter::Absolute {
				start: Location { group: 7, object: 5 },
				end: Some(EndLocation {
					group: 7,
					object: Some(2)
				}),
			}),
			Filter::NextObject,
			LARGEST
		),
		FillServe::Empty
	);
}

/// The whole track fits in one group only when the track has exactly one group.
#[test]
fn unfiltered_with_one_group_is_the_canonical_fill() {
	assert_eq!(
		fill_range(
			fill(Filter::Unfiltered),
			Filter::NextObject,
			LiveEdge {
				latest: Some(0),
				largest: Some(Location { group: 0, object: 9 }),
				next: Some(Location { group: 0, object: 10 }),
				reported: None,
			}
		),
		FillServe::Range {
			start: Location { group: 0, object: 0 },
			last: 0,
			until: Some(10)
		}
	);
}

/// A moq-lite upstream reported group 9 past what is held: a fill reaches every group before
/// it and the live tail takes that group whole, so nothing is missed or sent twice.
#[test]
fn a_fill_ends_before_a_reported_group() {
	let edge = LiveEdge {
		latest: Some(9),
		largest: None,
		next: Some(Location { group: 9, object: 0 }),
		reported: Some(9),
	};
	let from = |group| Location { group, object: 0 };
	let absolute = |start, end| Filter::Absolute {
		start: from(start),
		end,
	};
	let through = |group, object| Some(EndLocation { group, object });
	let range = |start, last, until| FillServe::Range {
		start: from(start),
		last,
		until,
	};
	for (filter, want, tail) in [
		(Filter::Unfiltered, range(0, 8, None), Some(from(9))),
		(absolute(1, None), range(1, 8, None), Some(from(9))),
		(absolute(1, through(12, None)), range(1, 8, None), Some(from(9))),
		(absolute(1, through(8, Some(3))), range(1, 8, Some(4)), None),
		(absolute(1, through(5, None)), range(1, 5, None), None),
		(absolute(9, None), FillServe::Empty, None),
		// The current group is the reported one, which the tail carries from its first object.
		(Filter::Relative(1), FillServe::Empty, None),
		(Filter::NextObject, FillServe::Empty, None),
	] {
		let served = fill_range(fill(filter), Filter::NextObject, edge);
		assert_eq!(served, want, "{filter:?}");
		let requested = ServeRange {
			start: Some(from(1)),
			end: None,
		};
		assert_eq!(requested.fill_tail(Some(served), edge), tail, "{filter:?}");
	}
	let first = LiveEdge {
		latest: Some(0),
		next: Some(from(0)),
		reported: Some(0),
		..Default::default()
	};
	assert_eq!(
		fill_range(fill(Filter::Unfiltered), Filter::NextObject, first),
		FillServe::Empty
	);
}
