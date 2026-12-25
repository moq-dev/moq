use super::*;

fn combine(subscriptions: &[Subscription]) -> Option<Subscription> {
	let mut combined = Combined::default();
	for sub in subscriptions {
		combined.add(sub);
	}
	combined.finish()
}

/// Groups from `start` up to the exclusive `end`, or onward for `None`.
fn groups(start: u64, end: impl Into<Option<u64>>) -> Range {
	Range {
		start: Start::Time(start),
		end: end.into().map(|end| end - 1),
		..Default::default()
	}
}

fn range(start: impl Into<Option<u64>>, end: impl Into<Option<u64>>) -> Range {
	Range {
		start: start.into().map_or(Start::Oldest, Start::Time),
		end: end.into(),
		..Default::default()
	}
}

fn ranges(subscriptions: &[Subscription]) -> Vec<Range> {
	combine(subscriptions).unwrap().ranges
}

fn joining(max: Option<Duration>) -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::live(max))])
}

/// A legacy span becomes inclusive times: an exclusive end of 0 holds nothing, whatever
/// the start, and an end of 1 holds group 0.
#[test]
fn legacy_spans_become_inclusive_time_ranges() {
	assert_eq!(Range::span(Some(2), Some(6)), Some(range(2, 5)));
	assert_eq!(Range::span(None, Some(6)), Some(range(None, 5)));
	assert_eq!(Range::span(Some(2), None), Some(range(2, None)));
	assert_eq!(Range::span(None, None), Some(Range::ALL));
	assert_eq!(Range::span(Some(0), Some(0)), None);
	assert_eq!(Range::span(None, Some(0)), None);
	assert_eq!(Range::span(Some(5), Some(5)), None);
	assert_eq!(Range::span(Some(0), Some(1)), Some(range(0, 0)));
	assert!(Range::EMPTY.is_empty());
}

#[test]
fn cursor_bounds_are_total_at_the_extremes() {
	// A cursor cap is the first index it withholds; an inclusive bound at the last
	// index withholds nothing.
	assert_eq!(key_bounds(..0), (0, Some(0)));
	assert_eq!(key_bounds(..=5), (0, Some(6)));
	assert_eq!(key_bounds(..=u64::MAX), (0, None));
	assert_eq!(key_bounds(..), (0, None));
	assert_eq!(key_bounds((Bound::Unbounded, Bound::Included(5))), key_bounds(..6));
}

/// The bounds a wire without ranges carries: the lowest start and the highest exclusive
/// end, either one lost to a range without it.
#[test]
fn bounds_project_the_ranges_for_older_wires() {
	let sub = Subscription::default();
	assert_eq!((sub.start(), sub.end()), (None, None));

	let sub = Subscription::default().with_ranges([groups(2, 4), groups(7, 9)]);
	assert_eq!((sub.start(), sub.end()), (Some(2), Some(9)));

	// An explicit start at 0 is a floor, unlike the default.
	let sub = Subscription::default().with_ranges([groups(0, None)]);
	assert_eq!((sub.start(), sub.end()), (Some(0), None));

	let sub = Subscription::default().with_ranges([groups(2, 4), Range::ALL]);
	assert_eq!((sub.start(), sub.end()), (None, None));

	// Nothing asked for is the empty range.
	let sub = Subscription::default().with_ranges([]);
	assert_eq!(sub.end(), Some(0));

	let sub = Subscription::default().with_start(5).with_end(10);
	assert_eq!((sub.start(), sub.end()), (Some(5), Some(10)));
	// No start and no end is every group, which a wire without ranges can't tell from no
	// start at all.
	assert_eq!(
		sub.with_start(None).with_end(None),
		Subscription::default().with_ranges([Range::ALL])
	);
}

/// `subscribe` takes `None`, a [`Subscription`] with or without `Some`, a [`Range`], or a
/// [`Start`], directly and through a generic forwarder.
#[test]
fn subscribe_accepts_every_short_form() {
	fn forward(track: &crate::track::Producer, sub: impl Into<Option<Subscription>>) -> Subscription {
		track.subscribe(sub).subscription()
	}

	let broadcast = crate::broadcast::Info::new().produce();
	let track = broadcast.create_track("track", None).unwrap();
	let sub = Subscription::default().with_ranges([groups(2, 5)]);
	assert_eq!(forward(&track, None), Subscription::default());
	assert_eq!(forward(&track, Some(sub.clone())), sub);
	assert_eq!(forward(&track, sub.clone()), sub);
	assert_eq!(forward(&track, groups(2, 5)), sub);
	assert_eq!(
		forward(&track, Start::Time(2)),
		Subscription::default().with_ranges([groups(2, None)])
	);
	assert_eq!(track.subscribe(Range::ALL).subscription().ranges, [Range::ALL]);
}

/// The aggregate is the union: overlapping and adjacent time ranges merge, an open range
/// absorbs what starts inside it, a range from the oldest group absorbs everything, and
/// live joins of one end merge under their widest `max`.
#[test]
fn combined_ranges_are_the_union() {
	let sub = |ranges: &[Range]| Subscription::default().with_ranges(ranges.iter().copied());

	assert_eq!(
		ranges(&[sub(&[groups(2, 5)]), sub(&[groups(4, 8)])]),
		vec![groups(2, 8)]
	);
	assert_eq!(
		ranges(&[sub(&[groups(2, 5)]), sub(&[groups(5, 8)])]),
		vec![groups(2, 8)],
		"adjacent ranges merge"
	);
	assert_eq!(
		ranges(&[sub(&[groups(2, 5)]), sub(&[groups(6, 8)])]),
		vec![groups(2, 5), groups(6, 8)],
		"a gap stays a gap"
	);
	assert_eq!(
		ranges(&[sub(&[groups(2, 5), groups(9, None)]), sub(&[groups(4, None)])]),
		vec![groups(2, None)]
	);
	assert_eq!(ranges(&[sub(&[groups(2, 5)]), sub(&[Range::ALL])]), vec![Range::ALL]);

	// A live join gives up groups past its `max`, so the history beside it stays asked. The
	// joins merge under the widest, and no limit is the widest of all.
	let two = Duration::from_secs(2);
	let latest = Range::from(Start::LATEST);
	assert_eq!(
		ranges(&[
			sub(&[groups(2, 5)]),
			joining(Some(Duration::ZERO)),
			joining(Some(Duration::ZERO))
		]),
		vec![groups(2, 5), latest]
	);
	assert_eq!(
		ranges(&[
			joining(Some(Duration::ZERO)),
			joining(Some(two)),
			joining(Some(two / 2))
		]),
		vec![Range::from(Start::live(Some(two)))]
	);
	assert_eq!(
		ranges(&[joining(Some(two)), joining(None)]),
		vec![Range::from(Start::live(None))]
	);
	// The deprecated `min` keeps none apart.
	let lagging = |min, max| Range::from(Start::Live { min: Some(min), max });
	assert_eq!(
		ranges(&[
			sub(&[lagging(two, Some(two))]),
			sub(&[lagging(Duration::ZERO, Some(two / 2))])
		]),
		vec![Range::from(Start::live(Some(two)))]
	);
	// Unless another reader starts at the oldest group.
	assert_eq!(
		ranges(&[sub(&[groups(2, 5)]), joining(Some(two)), sub(&[Range::ALL])]),
		vec![Range::ALL]
	);
	// A join's end keeps it apart from an open one.
	let ended = Range {
		end: Some(9),
		..Range::from(Start::live(Some(two)))
	};
	assert_eq!(
		ranges(&[sub(&[ended]), joining(Some(Duration::ZERO))]),
		vec![ended, latest]
	);

	// A range from the oldest group with an end takes in every one ending before it.
	let oldest = |end| Range {
		start: Start::Oldest,
		end: Some(end),
		..Default::default()
	};
	assert_eq!(
		ranges(&[sub(&[oldest(5)]), sub(&[oldest(3)]), sub(&[oldest(5)])]),
		vec![oldest(5)]
	);

	// Empty ranges ask for nothing.
	assert_eq!(ranges(&[sub(&[groups(5, 5)])]), Vec::<Range>::new());
	assert_eq!(ranges(&[sub(&[]), sub(&[groups(1, 2)])]), vec![groups(1, 2)]);
}

/// A copy asked from a floor gets a resolved live join with a `max` as a live join taking
/// every group within it, so its groups still go stale there; one with no `max`, and
/// history, are asked from where they resolved.
#[test]
fn a_resolved_live_join_is_asked_placed_with_its_max() {
	let max = Duration::from_secs(2);
	let join = |max, end| Range {
		start: Start::live(max),
		end,
		..Default::default()
	};
	let at = |start, end| {
		Some(Resolved {
			start,
			end,
			floored: true,
		})
	};
	// Placed at the floor it is raised to, still the join it was.
	assert_eq!(
		join(Some(max), None).asked(Some(10), None, at(8, None)),
		(join(Some(max), None), Some(10))
	);
	assert_eq!(
		join(Some(max), None).asked(Some(6), None, at(8, None)),
		(join(Some(max), None), Some(8))
	);
	// Its end where it resolved, as a placed one's.
	assert_eq!(
		join(Some(max), Some(500)).asked(Some(10), None, at(8, Some(12))),
		(join(Some(max), Some(11)), Some(10))
	);
	// With no max too.
	let (asked, placed) = join(None, None).asked(Some(10), None, at(8, None));
	assert_eq!((asked, placed), (join(None, None), Some(10)));
	assert_eq!(
		groups(8, None).asked(Some(10), None, at(8, None)),
		(groups(10, None), None)
	);
	// Not yet resolved: asked as it is, for the copy to place.
	assert_eq!(
		join(Some(max), None).asked(Some(10), None, None),
		(join(Some(max), None), None)
	);
	// Capped at where it resolved: nothing, whatever its `max`.
	assert!(join(Some(max), None).asked(None, Some(8), at(8, None)).0.is_empty());
}

/// Combining is order-independent and stops changing once it covers everyone.
#[test]
fn combined_ranges_settle() {
	let a = Subscription::default().with_ranges([groups(2, 5), Range::ALL]);
	let b = Subscription::default().with_ranges([groups(4, 9)]);
	assert_eq!(combine(&[a.clone(), b.clone()]), combine(&[b.clone(), a.clone()]));

	let combined = combine(&[a.clone(), b]);
	assert_eq!(
		combine(&[combined.clone().unwrap(), a]),
		combined,
		"a subset adds nothing"
	);
}

/// The policy a set of ranges asks as a whole: the highest priority, and newest first if
/// any range at it is.
#[test]
fn the_top_policy_is_the_highest_priority_newest_first() {
	let at = |priority, order| Range::ALL.with_priority(priority).with_order(order);
	let policy = |ranges: &[Range]| {
		let policy = Policy::of(ranges);
		(policy.priority, policy.order)
	};
	assert_eq!(policy(&[]), (0, Order::Descending));
	assert_eq!(policy(&[at(0, Order::Ascending)]), (0, Order::Ascending));
	assert_eq!(
		policy(&[at(0, Order::Ascending), at(0, Order::Descending)]),
		(0, Order::Descending)
	);
	assert_eq!(
		policy(&[at(0, Order::Descending), at(0, Order::Ascending)]),
		(0, Order::Descending)
	);
	assert_eq!(
		policy(&[at(-1, Order::Descending), at(2, Order::Ascending)]),
		(2, Order::Ascending)
	);
}

/// A covered range folds only into one at a policy covering its own: a higher priority,
/// or the same one newest first or in its order. Otherwise both stay, so neither the
/// priority nor the order of the covered one is lost upstream.
#[test]
fn a_range_folds_only_into_a_covering_policy() {
	let sub = |ranges: &[Range]| Subscription::default().with_ranges(ranges.iter().copied());
	let live = Range::default().with_priority(5);
	let all = |priority, order| Range::ALL.with_priority(priority).with_order(order);

	// A live join under a lower-priority ALL stays, so its priority is still asked.
	assert_eq!(
		ranges(&[sub(&[live]), sub(&[all(0, Order::Descending)])]),
		vec![all(0, Order::Descending), live]
	);
	// Under a higher-priority one it adds nothing.
	assert_eq!(
		ranges(&[sub(&[live]), sub(&[all(9, Order::Ascending)])]),
		vec![all(9, Order::Ascending)]
	);
	// At one priority, newest first covers oldest first but not the reverse.
	assert_eq!(
		ranges(&[
			sub(&[groups(2, 5).with_order(Order::Ascending)]),
			sub(&[all(0, Order::Descending)])
		]),
		vec![all(0, Order::Descending)]
	);
	assert_eq!(
		ranges(&[sub(&[groups(2, 5)]), sub(&[all(0, Order::Ascending)])]),
		vec![all(0, Order::Ascending), groups(2, 5)]
	);
	// Time spans of one policy merge; across policies a span only partly
	// covered stays whole.
	assert_eq!(
		ranges(&[
			sub(&[groups(2, 5).with_priority(1), groups(4, 8).with_priority(1)]),
			sub(&[groups(3, 7), groups(6, 9)])
		]),
		vec![groups(2, 8).with_priority(1), groups(3, 9)]
	);
	// Ranges of several covering policies together cover a span.
	assert_eq!(
		ranges(&[
			sub(&[groups(2, 5).with_priority(2), groups(5, 8).with_priority(1)]),
			sub(&[groups(3, 7)])
		]),
		vec![groups(2, 5).with_priority(2), groups(5, 8).with_priority(1)]
	);
}
