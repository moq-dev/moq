use super::*;
use crate::ietf::GroupOrder;

/// Objects 0 through 4 of group 100 are published.
const LARGEST: Option<Location> = Some(Location { group: 100, object: 4 });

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
		FillServe::Group {
			key: 100,
			skip: 0,
			until: Some(5),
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
		fill_range(fill(Filter::Relative(1)), Filter::NextObject, None),
		FillServe::Empty
	);
	assert_eq!(
		fill_range(fill(Filter::Unfiltered), Filter::NextObject, None),
		FillServe::Empty
	);
}

/// A fill of a past group is refused even when it names only one group.
#[test]
fn a_past_group_fill_is_unsupported() {
	assert_eq!(
		fill_range(
			fill(Filter::Absolute {
				start: Location { group: 7, object: 0 },
				end: Some(EndLocation { group: 7, object: None }),
			}),
			Filter::NextObject,
			LARGEST
		),
		FillServe::Unsupported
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
		FillServe::Group {
			key: 100,
			skip: 2,
			until: Some(4),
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
		FillServe::Group {
			key: 100,
			skip: 0,
			until: Some(5),
		}
	);
}

/// A fill never promises history spanning several groups, regardless of group order.
#[test]
fn a_multi_group_fill_is_unsupported() {
	for filter in [
		Filter::Unfiltered,
		Filter::Relative(3),
		Filter::Absolute {
			start: Location { group: 7, object: 2 },
			end: Some(EndLocation { group: 9, object: None }),
		},
	] {
		for order in [GroupOrder::Ascending, GroupOrder::Descending] {
			let mut request = fill(filter);
			request.group_order = Some(order);
			assert_eq!(fill_range(request, Filter::NextObject, LARGEST), FillServe::Unsupported);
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
		FillServe::Group {
			key: 100,
			skip: 0,
			until: Some(5),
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
			Some(Location { group: 0, object: 9 })
		),
		FillServe::Group {
			key: 0,
			skip: 0,
			until: Some(10),
		}
	);
}
