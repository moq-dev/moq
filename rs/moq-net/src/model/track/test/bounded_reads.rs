//! Reads of a closed range: what they wait for, and when they end.

use super::*;

/// Exhaustion stays observable through repeated reads and unchanged or narrower ranges;
/// widening reopens the cursor without replaying groups already handed out.
fn bounded_read_reopens(track: &Consumer, source: &mut Producer) {
	for ordered in [false, true] {
		for parks in [false, true] {
			let subscription = replay()
				.with_ranges([Range::groups(1..2), Range::groups(3..4)])
				.ordered(Order::Ascending);
			let mut subscribing = track.subscribe(subscription.clone());
			let Poll::Ready(Ok(mut reader)) = kio::Task::poll(&mut *subscribing, &kio::Waiter::noop()) else {
				panic!("the track info is available");
			};
			if parks {
				reader = reader.parked();
			}
			let end = if parks { None } else { Some(None) };
			assert_eq!(read_now(&mut reader, ordered), Some(Some(1)));
			assert_eq!(read_now(&mut reader, ordered), Some(Some(3)));
			for _ in 0..3 {
				assert_eq!(read_now(&mut reader, ordered), end, "ordered={ordered}, parks={parks}");
			}
			source.set_idle();
			for _ in 0..2 {
				assert_eq!(read_now(&mut reader, ordered), end, "the source is idle");
			}
			source.set_live(Some(Position::group(5)), Some(false), None).unwrap();
			reader.update(subscription.clone()).unwrap();
			assert_eq!(read_now(&mut reader, ordered), end);
			reader.update(subscription.clone().with_range(3..4)).unwrap();
			assert_eq!(read_now(&mut reader, ordered), end);

			reader.update(subscription.clone().with_range(0..6)).unwrap();
			let newly_covered = if ordered { &[4, 5][..] } else { &[0, 2, 4, 5][..] };
			for key in newly_covered {
				assert_eq!(read_now(&mut reader, ordered), Some(Some(*key)));
			}
			for _ in 0..3 {
				assert_eq!(read_now(&mut reader, ordered), end);
			}
			reader.update(subscription.with_range(0..)).unwrap();
			assert_eq!(
				read_now(&mut reader, ordered),
				None,
				"the open range still owes new groups"
			);
		}
	}
}

#[test]
fn a_bounded_read_stays_ended_until_widened() {
	let mut producer = track_producer("test", Info::timed());
	for key in 0..6 {
		write_group(&producer, key);
	}
	bounded_read_reopens(&producer.consume(), &mut producer);
}

#[test]
fn a_routed_bounded_read_stays_ended_until_widened() {
	let routes = super::super::super::resume::Producer::new();
	let logical =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "test", routes.consume()).accept(Info::timed());
	let mut producer = track_producer("test", Info::timed());
	for key in 0..6 {
		write_group(&producer, key);
	}
	routes.serve(producer.consume());
	bounded_read_reopens(&logical.consume(), &mut producer);
}

/// An open range, or a bounded one still owed a group, parks; a local cap alone bounds
/// nothing, since its reader may raise it again.
#[test]
fn a_read_with_more_to_come_parks() {
	let producer = track_producer("test", Info::timed());
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();

	let mut open = producer.subscribe(replay().with_range(0..));
	assert_eq!(read_now(&mut open, false), Some(Some(0)));
	assert_eq!(read_now(&mut open, false), None);

	let mut capped = producer.subscribe(replay().with_range(0..)).with_range(..1);
	assert_eq!(read_now(&mut capped, false), Some(Some(0)));
	assert_eq!(read_now(&mut capped, false), None);

	let mut owed = producer.subscribe(replay().with_range(0..2));
	assert_eq!(read_now(&mut owed, false), Some(Some(0)));
	assert_eq!(read_now(&mut owed, false), None, "group 1 may still arrive");
	producer.create_empty(1u64.into()).unwrap().finish().unwrap();
	assert_eq!(read_now(&mut owed, false), Some(Some(1)));
	assert_eq!(read_now(&mut owed, false), Some(None));
}

/// A dropped group, or one skipped as stale, accounts for its place in a bounded window
/// as a group handed out does.
#[test]
fn a_bounded_read_ends_past_dropped_and_stale_groups() {
	let producer = track_producer("test", Info::timed());
	let mut dropped = producer.subscribe(replay().with_range(0..2));
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	assert_eq!(read_now(&mut dropped, false), Some(Some(0)));
	assert_eq!(read_now(&mut dropped, false), None);
	producer.drop_groups(1..2);
	for _ in 0..3 {
		assert_eq!(read_now(&mut dropped, false), Some(None));
	}

	let producer = track_producer("test", Info::timed());
	// Group 1 runs on past where group 0 could still present.
	for (key, frames) in [(0u64, &[0u64][..]), (1, &[1_000, 1_100])] {
		let mut group = producer.create_empty(key.into()).unwrap();
		for at in frames {
			group
				.write_frame(Frame::new(
					Timestamp::from_millis(*at).unwrap(),
					bytes::Bytes::from_static(b"f"),
				))
				.unwrap();
		}
		group.finish().unwrap();
	}
	let mut stale = producer.subscribe(within(Duration::from_millis(10), 1).ordered(Order::Ascending));
	assert_eq!(read_now(&mut stale, false), Some(Some(1)), "group 0 is stale");
	for _ in 0..3 {
		assert_eq!(read_now(&mut stale, false), Some(None));
	}
}

/// A wire publisher's read parks past its window's end, since its peer would read the
/// end of the subscription as the track's.
#[test]
fn a_parked_bounded_read_waits_past_its_end() {
	let producer = track_producer("test", Info::timed());
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(replay().with_range(0..1)).parked();
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), None);
}

/// A bounded read waits on the fill its miss asked, and ends once it took the answer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_read_ends_after_its_fill() {
	let (producer, _pool) = pooled_producer(1 << 40);
	// A received copy, whose missing groups may still arrive.
	producer.received();
	let dynamic = producer.requests();
	producer.create_empty(0u64.into()).unwrap().finish().unwrap();
	producer.create_empty(2u64.into()).unwrap().finish().unwrap();
	let producer = producer.finish().unwrap();
	// From group 0, which a time start names without a lookup, through the hole at 1.
	let mut reader = producer.subscribe(replay().ordered(Order::Ascending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the miss asks a fill")
		.unwrap();
	assert_eq!(fill.key(), 1);
	let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"filled")))
		.unwrap();
	group.finish().unwrap();
	assert_eq!(read_now(&mut reader, false), Some(Some(1)));
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A hole the live feed may still deliver is waited for over the arrival grace before
/// it is asked as a miss. With no budget and no publisher max age nothing bounds that
/// grace, so the wait is [`ledger::GRACE`]: a bounded read of a hole below where a live
/// feed started, with no start declared, ends rather than parking for good.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hole_below_an_undeclared_start_is_asked_after_a_bounded_grace() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None, "group 0 may still arrive");
	assert!(dynamic.requested_fill_group().now_or_never().is_none());
	elapse(&producer, ledger::GRACE);
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the hole is asked once the grace passed")
		.unwrap();
	assert_eq!(fill.key(), 0);
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(read_now(&mut reader, false), Some(None), "the refusal is final");

	// With no fill handler on a legacy received copy, the hole is given up once the grace passed.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None);
	elapse(&producer, ledger::GRACE);
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A hole below a declared start is asked at once: on a legacy received copy a refusal is held
/// for [`ledger::GRACE`] while the live feed may still deliver the group late, whereas on a
/// local track the refusal is final at once with no timer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refusal_below_the_start_is_held_for_a_bounded_grace() {
	for received in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		if received {
			producer.received();
		}
		let dynamic = producer.requests();
		producer.start_at(10).unwrap();
		producer.create_empty(10u64.into()).unwrap().finish().unwrap();
		let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
		assert_eq!(read_now(&mut reader, false), None, "received: {received}");
		let fill = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("a hole below the start is asked at once")
			.unwrap();
		assert_eq!(fill.key(), 0, "received: {received}");
		fill.reject(Error::Stream(StreamError::NotFound));
		if received {
			assert_eq!(
				read_now(&mut reader, false),
				None,
				"received: {received}: may still arrive"
			);
			elapse(&producer, ledger::GRACE);
		}
		assert_eq!(read_now(&mut reader, false), Some(None), "received: {received}");
	}
}

/// A copy its session holds no subscription for asks a bounded read's holes as misses
/// at once, though it is idle and its feed produced nothing, and the read ends once the
/// fill answered or refused each, since nothing else will deliver them.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unfed_copy_asks_a_bounded_read_s_holes_at_once() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.set_idle();
	let mut reader = producer.subscribe(replay().ordered(Order::Ascending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), None);
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"an idle copy a feed may still answer asks nothing"
	);

	producer.set_fed(Fed::none());
	assert_eq!(read_now(&mut reader, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the holes are asked at once")
		.unwrap()
		.expect("a live track");
	assert_eq!((fill.start(), fill.end()), (Position::group(0), 2));
	let mut group = fill.accept(0, Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"filled")))
		.unwrap();
	group.finish().unwrap();
	fill.refuse_groups(1..2, Error::Stream(StreamError::NotSupported));
	assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	assert_eq!(read_now(&mut reader, false), Some(None), "the refusal is final");
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_one_shot_old_refusal_leaves_other_groups_of_a_fill_owed() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.set_idle();
	producer.set_fed(Fed::none());
	let mut reader = producer.subscribe(replay().ordered(Order::Descending).with_range(0..2));
	assert_eq!(read_now(&mut reader, false), None);
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the holes are asked at once")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.next_run(), Some(0..2));
	assert_eq!(fill.wanted(), Some(1));

	fill.group(1).reject_old(Duration::from_secs(1));

	assert_eq!(fill.wanted(), Some(0));
}

/// A fetch can ask for a group above the newest held once the live feed drops it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_asks_a_group_its_feed_dropped() {
	for (scoped, pending) in [(false, false), (true, false), (true, true)] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		producer.report_largest(Position::group(2), false);
		producer.set_fed(Fed::Groups(std::iter::once(0..3).collect()));
		if pending {
			producer.request_start(None).unwrap();
		}
		let mut fetch = producer.subscribe(Subscription {
			session: true,
			placed: [(0, 1)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(1),
				end: Some(1),
				..Default::default()
			}])
		});
		assert_eq!(read_now(&mut fetch, false), None, "the feed still brings it");
		assert!(dynamic.requested_fill().now_or_never().is_none());
		if scoped {
			producer.drop_received(1..2, Vec::new());
		} else {
			producer.give_up(1..2, Hole::stale(Duration::from_millis(1)));
		}
		assert_eq!(read_now(&mut fetch, false), None, "the fill is out");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap_or_else(|| panic!("the dropped group is asked: scoped {scoped}, pending {pending}"))
			.unwrap()
			.expect("a live track");
		assert_eq!((fill.start(), fill.end()), (Position::group(1), 2));
	}
}

/// A fetch asks for the groups its feed dropped though the record of the drops is gone, whether
/// a debt or the grace forgot it before the fetch looked: the feed never sends them, so a fetch
/// that awaited one would hang. It still awaits the group between them, which the feed owes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_asks_a_group_its_feed_dropped_even_once_forgotten() {
	for (pending, parked) in [(false, false), (false, true), (true, false), (true, true)] {
		let case = format!("pending {pending}, parked {parked}");
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		producer.proven();
		let dynamic = producer.requests();
		producer.report_largest(Position::group(9), false);
		producer.set_fed(Fed::Groups(std::iter::once(1..4).collect()));
		match pending {
			true => producer.request_start(None).unwrap(),
			false => producer.start_resolved(1).unwrap(),
		};
		let mut fetch = producer.subscribe(Subscription {
			session: true,
			placed: [(0, 1)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(1),
				end: Some(3),
				..Default::default()
			}])
		});
		if parked {
			assert_eq!(read_now(&mut fetch, false), None, "{case}: the feed still brings them");
			assert!(dynamic.requested_fill().now_or_never().is_none(), "{case}");
		}
		producer.drop_received(1..2, Vec::new());
		producer.drop_received(3..4, Vec::new());
		producer.forget_lost();
		assert_eq!(read_now(&mut fetch, false), None, "{case}: the fills are out");
		let mut asked = RangeSet::new();
		let mut fills = Vec::new();
		while let Some(fill) = dynamic.requested_fill().now_or_never() {
			let fill = fill.unwrap().expect("a live track");
			asked.insert(fill.start().group..fill.end());
			fills.push(fill);
		}
		assert_eq!(asked, RangeSet::from_iter([1..2, 3..4]), "{case}");
	}
}

/// An unbounded read of a copy whose feed brought no group asks a fill for the one it dropped,
/// though a full pool forgot the drop before the read: nothing else says a group exists.
#[test]
#[cfg(feature = "async")]
fn a_read_asks_a_group_an_empty_copys_feed_dropped_even_once_forgotten() {
	for forgotten in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		producer.start_resolved(0).unwrap();
		let dynamic = producer.requests();
		producer.drop_received(0..1, Vec::new());
		if forgotten {
			producer.forget_lost();
		}
		let mut reader = producer.subscribe(replay());
		assert_eq!(
			read_now(&mut reader, false),
			None,
			"forgotten {forgotten}: the fill is out"
		);
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap_or_else(|| panic!("forgotten {forgotten}: the dropped group is asked"))
			.unwrap()
			.expect("a live track");
		assert_eq!(
			(fill.start(), fill.end()),
			(Position::group(0), 1),
			"forgotten {forgotten}"
		);
		drop(fill.accept(0, Info::timed()).unwrap().expect("a fresh group"));
	}
}

/// A drop a full pool forgot does not outlive what made it moot: past the track's end nothing
/// exists to ask for, and a new subscription may deliver what its predecessor dropped.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_drop_goes_with_its_feed_and_the_end() {
	for ended in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		producer.start_resolved(0).unwrap();
		let dynamic = producer.requests();
		producer.drop_received(0..4, Vec::new());
		producer.forget_lost();
		if ended {
			producer.finish_at(Position::group(0)).unwrap();
		} else {
			producer.supersede_stale();
		}
		let mut reader = producer.subscribe(replay());
		assert_eq!(read_now(&mut reader, false), ended.then_some(None), "ended {ended}");
		assert!(dynamic.requested_fill().now_or_never().is_none(), "ended {ended}");
	}
}

/// An unbounded read of a sparse track asks a fill for a group its feed dropped above the
/// newest held, though nothing arrives after it: another route can still deliver it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_live_read_asks_a_group_its_quiet_feed_dropped() {
	for scoped in [false, true] {
		let (producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		let mut reader = producer.subscribe(replay());
		write_group(&producer, 0);
		assert_eq!(read_now(&mut reader, false), Some(Some(0)));
		assert_eq!(read_now(&mut reader, false), None, "scoped {scoped}: live");
		assert!(dynamic.requested_fill().now_or_never().is_none());
		if scoped {
			producer.drop_received(1..2, Vec::new());
		} else {
			producer.give_up(1..2, Hole::stale(Duration::from_millis(1)));
		}
		assert_eq!(read_now(&mut reader, false), None, "scoped {scoped}: the fill is out");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap_or_else(|| panic!("scoped {scoped}: the dropped group is asked"))
			.unwrap()
			.expect("a live track");
		assert_eq!((fill.start(), fill.end()), (Position::group(1), 2), "scoped {scoped}");
		let mut group = fill.accept(1, Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"1")))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(
			read_now(&mut reader, false),
			Some(Some(1)),
			"scoped {scoped}: recovered"
		);
	}
}

/// A fetch waiting on a group above the newest held, below the largest the upstream
/// reported, asks for it once the feed stops covering it, though the feed's start stays,
/// even when that start was pending as the feed changed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_asks_a_group_its_feed_stops_covering() {
	for pending in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		producer.report_largest(Position::group(2), false);
		producer.set_fed(Fed::Groups(std::iter::once(0..3).collect()));
		let mut fetch = producer.subscribe(Subscription {
			session: true,
			placed: [(0, 1)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(1),
				end: Some(1),
				..Default::default()
			}])
		});
		assert_eq!(
			read_now(&mut fetch, false),
			None,
			"pending: {pending}: the feed brings it"
		);
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: nothing is asked yet"
		);
		if pending {
			producer.request_start(None).unwrap();
		}
		producer.set_fed(Fed::Groups([0..1, 2..3].into_iter().collect()));
		if pending {
			assert_eq!(read_now(&mut fetch, false), None, "the start is pending");
			producer.start_at(None).unwrap();
		}
		assert_eq!(read_now(&mut fetch, false), None, "pending: {pending}: the fill is out");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.expect("the uncovered group is asked")
			.unwrap()
			.expect("a live track");
		assert_eq!(
			(fill.start(), fill.end()),
			(Position::group(1), 2),
			"pending: {pending}"
		);
	}
}

/// A fetch on a received copy that reached nothing yet, such as a cold relay's, asks no
/// fill while no subscription feeds it: no group is history there, so the subscription the
/// read asks for delivers it, whether or not that subscription's start is still pending.
/// One a subscription already feeds without that group is asked at once.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_on_a_copy_that_reached_nothing_waits_for_its_subscription() {
	for pending in [false, true] {
		let (mut producer, _pool) = pooled_producer(1 << 40);
		producer.received();
		let dynamic = producer.requests();
		if pending {
			producer.request_start(None).unwrap();
		}
		producer.set_fed(Fed::none());
		let mut fetch = producer.subscribe(Subscription {
			session: true,
			placed: [(0, 0)].into(),
			..Subscription::default().with_ranges([Range {
				start: Start::Time(0),
				end: Some(0),
				..Default::default()
			}])
		});
		assert_eq!(read_now(&mut fetch, false), None, "pending: {pending}");
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: nothing is history yet"
		);
		if pending {
			producer.start_at(None).unwrap();
		}
		producer.set_fed(Fed::All);
		let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"0")))
			.unwrap();
		group.finish().unwrap();
		assert_eq!(read_now(&mut fetch, false), Some(Some(0)), "pending: {pending}");
		assert!(
			dynamic.requested_fill().now_or_never().is_none(),
			"pending: {pending}: the subscription delivered it"
		);
	}

	// A subscription that feeds only other groups never delivers it, so it is asked at once.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	let dynamic = producer.requests();
	producer.set_fed(Fed::Groups(std::iter::once(5..u64::MAX).collect()));
	let mut fetch = producer.subscribe(Subscription {
		session: true,
		placed: [(0, 0)].into(),
		..Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: Some(0),
			..Default::default()
		}])
	});
	assert_eq!(read_now(&mut fetch, false), None, "the fill is out");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the unfed group is asked")
		.unwrap()
		.expect("a live track");
	assert_eq!((fill.start(), fill.end()), (Position::group(0), 1));
}

/// On a copy no subscription feeds, a bounded read takes what the cache holds in its
/// window, idle or not, while an open read still waits for a feed to answer.
#[test]
fn an_unfed_copy_serves_a_bounded_read_from_its_cache() {
	let producer = idle_copy();
	producer.set_fed(Fed::none());
	let mut bounded = producer.subscribe(replay().ordered(Order::Ascending).with_range(1..3));
	assert_eq!(read_now(&mut bounded, false), Some(Some(1)));
	assert_eq!(read_now(&mut bounded, false), Some(Some(2)));
	assert_eq!(read_now(&mut bounded, false), Some(None));

	let mut open = producer.subscribe(replay().with_range(1..));
	assert_eq!(read_now(&mut open, false), None, "the cache is not the live edge");
}

/// A bounded read can serve groups held before a placed join's answer reaches the cache, while
/// missing groups remain the feed's to deliver or the fill's to answer.
#[test]
fn a_placed_unanswered_join_does_not_hide_held_bounded_groups() {
	let mut producer = idle_copy();
	producer
		.set_live(Some(Position::group(8)), Some(false), Some(4))
		.unwrap();
	producer.set_fed(Fed::Groups(std::iter::once(0..u64::MAX).collect()));
	let mut bounded = producer.subscribe(replay().ordered(Order::Ascending).with_range(0..2));
	assert_eq!(read_now(&mut bounded, false), Some(Some(0)));
	assert_eq!(read_now(&mut bounded, false), Some(Some(1)));
}

/// A long bounded read that writes a group off as stale between each it hands out
/// remembers a write-off only while its group is cached, since only then can a wider
/// budget offer it again, and still ends.
#[test]
fn a_bounded_read_retires_its_write_offs_as_it_advances() {
	// Small enough that each round evicts the groups before it.
	let (producer, _pool) = pooled_producer(1);
	let mut reader = producer.subscribe(as_session(within(Duration::from_millis(10), 15)).ordered(Order::Ascending));
	for round in 0..8u64 {
		// Group 2k+1 runs on past where group 2k could still present, so 2k is stale.
		let at = 2_000 * round;
		for (key, frames) in [(2 * round, vec![at]), (2 * round + 1, vec![at + 1_000, at + 1_100])] {
			let mut group = producer.create_empty(key.into()).unwrap();
			for at in frames {
				group
					.write_frame(Frame::new(
						Timestamp::from_millis(at).unwrap(),
						bytes::Bytes::from_static(b"f"),
					))
					.unwrap();
			}
			group.finish().unwrap();
		}
		assert_eq!(read_now(&mut reader, false), Some(Some(2 * round + 1)), "round {round}");
		assert!(
			reader.written_off_runs() <= 1,
			"round {round}: {}",
			reader.written_off_runs()
		);
	}
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A read that skipped a group as stale while its window was open, then narrows to a
/// bounded window holding that group, still ends, whether the group is cached or evicted.
#[test]
fn a_read_narrowed_past_a_stale_skip_ends() {
	for evict in [false, true] {
		let (producer, _pool) = pooled_producer(if evict { 1 } else { 1 << 40 });
		let budget = Duration::from_millis(10);
		let mut reader = producer.subscribe(as_session(within(budget, None)).ordered(Order::Ascending));
		for (key, frames) in [(0u64, &[0u64][..]), (1, &[1_000, 1_100])] {
			let mut group = producer.create_empty(key.into()).unwrap();
			for at in frames {
				group
					.write_frame(Frame::new(
						Timestamp::from_millis(*at).unwrap(),
						bytes::Bytes::from_static(b"f"),
					))
					.unwrap();
			}
			group.finish().unwrap();
		}
		assert_eq!(read_now(&mut reader, false), Some(Some(1)), "evict: {evict}");
		reader.update(within(budget, 1).ordered(Order::Ascending)).unwrap();
		assert_eq!(read_now(&mut reader, false), Some(None), "evict: {evict}");
	}
}

/// A hole below the start that no fill handler can take is held as refused while the feed
/// may still deliver it, and the hold ending wakes the parked reader.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unfillable_hole_below_the_start_wakes_its_reader() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.start_at(10).unwrap();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_group(false, &waiter).is_pending());
	flag.take();
	elapse(&producer, ledger::GRACE);
	assert!(flag.take(), "the hold's end woke the reader");
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A proven received copy (lite-07) ends only once its session settles the tail, whatever it
/// holds: only the session knows what its ranges asked, so neither an unasked gap between two
/// disjoint ranges nor every asked group arriving decides it. Settling ends readers cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_proven_copy_ends_once_its_session_settles_its_tail() {
	let (mut producer, _pool) = pooled_producer(1 << 40);
	producer.received();
	producer.proven();
	let mut sub = producer.subscribe(
		Subscription::default()
			.with_ranges([Range::groups(0..2), Range::groups(10..12)])
			.ordered(Order::Ascending),
	);
	producer.start_at(0).unwrap();
	for key in [0u64, 1, 10, 11] {
		producer.create_empty(key.into()).unwrap().finish().unwrap();
	}
	producer.finish_at(Position::group(12)).unwrap();
	for expected in [0, 1, 10, 11] {
		assert_eq!(read_now(&mut sub, false), Some(Some(expected)));
	}
	assert!(!producer.modify().unwrap().is_complete(), "not settled yet");
	producer.finish_shared().unwrap();
	let end = sub
		.poll_recv_group(&kio::Waiter::noop())
		.map(|res| res.map(|opt| opt.map(|group| group.start)));
	assert!(matches!(end, Poll::Ready(Ok(None))), "clean end: {end:?}");
}

/// A lite-07 copy holding a whole burst for a live join still waiting on its upstream,
/// whose publisher declares the end before answering the join, as the draft lets it: each
/// range's SUBSCRIBE_START may come as late as the track's finish. The read is not over at
/// that end, nor placed from the cache, and the answer wakes it. The copy is complete only
/// once its session settles the tail.
#[cfg(feature = "async")]
fn ended_before_answered<R>(
	order: Order,
	open: impl FnOnce(Subscriber) -> R,
	poll: impl Fn(&mut R, &kio::Waiter) -> bool,
) -> R {
	let join = Subscription::default().with_ranges([Range::from(Start::live(None)).with_order(order)]);
	let mut producer = track_producer("test", Info::default().with_max_age(Duration::from_secs(30)));
	producer.received();
	producer.anchored();
	producer.proven();
	producer.await_edge();
	// The SUBSCRIBE asked from the live edge, so where its feed starts waits on the answer.
	producer.request_start(None).unwrap();
	let mut reader = open(producer.subscribe(join));
	for key in 10..13 {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	producer.skip_groups(0..10);
	producer.finish_at(Position::group(13)).unwrap();
	let (woken, waiter) = Flag::waiter();
	assert!(
		poll(&mut reader, &waiter),
		"the end leaves the join waiting on its answer"
	);
	assert!(
		!producer.modify().unwrap().is_complete(),
		"the end alone completes nothing"
	);
	producer.report_oldest(Some(crate::track::Oldest {
		group: 10,
		through: None,
	}));
	producer.start_resolved(10).unwrap();
	assert!(woken.take(), "the answer wakes the read");
	assert!(!producer.modify().unwrap().is_complete(), "nor does the answer");
	producer.finish_shared().unwrap();
	reader
}

/// An arrival read whose live join is answered after the end its publisher declared first
/// reads the join's groups before it ends.
#[test]
#[cfg(feature = "async")]
fn an_arrival_read_takes_a_join_answered_after_the_end() {
	let mut reader = ended_before_answered(
		Order::Descending,
		|reader| reader,
		|reader, waiter| reader.poll_recv_group(waiter).is_pending(),
	);
	assert_eq!(drain_groups(&mut reader), [12, 11, 10]);
	assert!(matches!(
		reader.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// The ordered read of the same order reads the join's groups in key order before it ends.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_takes_a_join_answered_after_the_end() {
	let mut ordered = ended_before_answered(Order::Ascending, Subscriber::ordered, |ordered, waiter| {
		ordered.poll_next_item(waiter).is_pending()
	});
	assert_eq!(items(&mut ordered), ["group 10", "group 11", "group 12"]);
}

/// A copy whose wire names every start never folds a gap in its arrivals: neither paying
/// pool debt nor reclaiming a drop above it gives the gap up, so the group stays owed. Past
/// the arrivals' run bound it forgets its lowest runs instead, and a group below them is
/// asked for rather than waited on, never read as delivered. A copy whose wire does not
/// name every start folds the gap in each case.
#[test]
#[cfg(feature = "async")]
fn a_proven_copy_never_folds_an_arrival_gap() {
	for proven in [true, false] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		producer.start_at(0).unwrap();
		framed(&producer, 0, 1).finish().unwrap();
		framed(&producer, 2, 1).finish().unwrap();
		framed(&producer, 4, 1).finish().unwrap();
		producer.drop_groups(6..7);
		let mut state = producer.modify().unwrap();
		state.data.eviction.debt = u64::MAX;
		state.shed_arrivals(u64::MAX);
		assert_eq!(
			!state.data.production.arrivals.covers(1..2),
			proven,
			"proven={proven}: pool debt"
		);
		state.forget_drops(6..7);
		assert_eq!(
			!state.data.production.arrivals.covers(5..6),
			proven,
			"proven={proven}: a reclaimed drop"
		);
		assert!(
			state.data.production.arrivals.covers(6..7),
			"proven={proven}: the drop stays accounted"
		);
	}

	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.proven();
	producer.start_at(0).unwrap();
	let runs = ledger::MAX_RUNS as u64 + 1;
	for key in 0..runs {
		producer
			.create_empty(group::Info { start: key * 2 })
			.unwrap()
			.finish()
			.unwrap();
	}
	let state = producer.modify().unwrap();
	assert_eq!(state.unproven(), 1, "the lowest run was forgotten");
	assert!(!state.data.production.arrivals.covers(0..1), "forgotten, never claimed");
	let landable = |groups: ops::Range<u64>| state.find_landable(groups, true, Duration::MAX, |open, _| Some(open));
	assert_eq!(
		landable(0..1),
		None,
		"below what it forgot, asked rather than waited on"
	);
	assert_eq!(landable(1..2), Some(1..2), "still owed");
	assert_eq!(
		state.data.production.arrivals.folds_at(0, Duration::MAX),
		Some(crate::clock::Instant::ZERO)
	);
	// A hole across the forgotten key gives up only that key; the feed still owes the next.
	let unfed = state.unfed(0..2, state.cache.pool().now_wall(), false);
	let never: Vec<_> = unfed.never.iter().cloned().collect();
	assert_eq!(never, vec![0..1], "the forgotten key is asked");
	let awaited: Vec<_> = unfed.awaited.iter().map(|(groups, _)| groups.clone()).collect();
	assert_eq!(awaited, vec![1..2], "the feed still owes the next");
}

/// A copy whose wire does not name every start waits for a late group by one timer,
/// whichever bounds it: the readers' max delay, the publisher's max age, or a grace when
/// neither does. The tail gives it up then, and so does a reader's read.
#[test]
#[cfg(feature = "async")]
fn a_legacy_copy_gives_a_gap_up_by_one_timer() {
	let age = Duration::from_millis(300);
	let cases = [
		(None, Some(Duration::from_millis(200)), Duration::from_millis(200)),
		(Some(age), None, age),
		(None, None, ledger::GRACE),
	];
	for (max_age, max_delay, grace) in cases {
		let mut producer = track_producer("test", Info::default().with_max_age(max_age));
		producer.received();
		elapse(&producer, Duration::ZERO);
		let mut reader = producer.subscribe(replay().with_max(max_delay));
		producer.start_at(0).unwrap();
		producer.finish_at(Position::group(2)).unwrap();
		framed(&producer, 1, 1).finish().unwrap();
		assert_eq!(read_now(&mut reader, false), Some(Some(1)));
		elapse(&producer, grace - Duration::from_millis(1));
		assert_eq!(
			read_now(&mut reader, false),
			None,
			"{max_age:?} {max_delay:?}: within the grace"
		);
		assert!(!producer.modify().unwrap().is_complete());
		elapse(&producer, Duration::from_millis(1));
		assert!(
			producer.modify().unwrap().is_complete(),
			"{max_age:?} {max_delay:?}: the tail"
		);
		assert_eq!(
			read_now(&mut reader, false),
			Some(None),
			"{max_age:?} {max_delay:?}: the read"
		);
	}
}

/// A copy that goes idle with a group still open drops it, and the next feed sends it again,
/// so a returning reader waits for it whatever end was declared and in whichever order: one
/// the ended feed declared, pending or settled, or one the next feed declares before the
/// group lands again, however long after the last reader left the next one returns. One that
/// never comes leaves an abort, not a clean end without it.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_waits_for_a_group_it_dropped() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Case {
		EndedPending,
		EndedSettled,
		EndedLater,
		Aborted,
	}
	let cases = [Case::EndedPending, Case::EndedSettled, Case::EndedLater, Case::Aborted];
	for (case, proven) in cases.into_iter().flat_map(|case| [(case, true), (case, false)]) {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		elapse(&producer, Duration::ZERO);
		let open = framed(&producer, 0, 1);
		if case != Case::EndedLater {
			producer.finish_at(Position::group(1)).unwrap();
		}
		if case == Case::EndedSettled {
			producer.finish_shared().unwrap();
		}
		// The last reader left before the group's stream finished.
		producer.set_idle();
		drop(open);
		// The next reader returns long after any grace.
		elapse(&producer, Duration::from_secs(60));

		let mut reader = producer.subscribe(Subscription::default());
		let noop = kio::Waiter::noop();
		if case == Case::Aborted {
			producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
			assert!(
				matches!(reader.poll_recv_group(&noop), Poll::Ready(Err(_))),
				"{case:?} proven={proven}: the copy never held the whole track"
			);
			continue;
		}
		let (woken, waiter) = Flag::waiter();
		assert!(reader.poll_recv_group(&waiter).is_pending(), "{case:?} proven={proven}");

		// The next feed answers and may repeat the end before the group lands again.
		producer
			.set_live(Some(Position::group(0)), Some(true), Some(0))
			.unwrap();
		producer.finish_at(Position::group(1)).unwrap();
		assert!(
			reader.poll_recv_group(&waiter).is_pending(),
			"{case:?} proven={proven}: the end alone"
		);
		framed(&producer, 0, 1).finish().unwrap();
		producer.finish_shared().unwrap();
		assert!(woken.take(), "{case:?} proven={proven}: the group wakes the reader");
		let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&noop) else {
			panic!("{case:?} proven={proven}: group 0 arrives");
		};
		assert_eq!(group.start, 0, "{case:?} proven={proven}");
		assert!(matches!(group.poll_read_frame(&noop), Poll::Ready(Ok(Some(_)))));
		assert!(
			matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))),
			"{case:?} proven={proven}: then the track ends"
		);
	}
}

/// A group an idle copy still owed is not given up while it idles, so a session abort
/// after any grace still reads as an abort: one it dropped below a group that finished,
/// one still in flight when it went idle, and one dropped before a second feed went idle
/// unanswered. The next answer restarts the grace for what is still owed.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_keeps_what_it_owed_across_an_abort() {
	#[derive(Clone, Copy, Debug)]
	enum Case {
		DroppedBelowArrival,
		InFlight,
		IdledTwice,
	}
	for case in [Case::DroppedBelowArrival, Case::InFlight, Case::IdledTwice] {
		for answered in [false, true] {
			let mut producer = track_producer("test", Info::default());
			producer.received();
			elapse(&producer, Duration::ZERO);
			framed(&producer, 0, 1).finish().unwrap();
			let open = match case {
				Case::DroppedBelowArrival => {
					let open = framed(&producer, 1, 1);
					framed(&producer, 2, 1).finish().unwrap();
					producer.finish_at(Position::group(3)).unwrap();
					Some(open)
				}
				Case::InFlight => {
					producer.finish_at(Position::group(2)).unwrap();
					None
				}
				Case::IdledTwice => {
					let open = framed(&producer, 1, 1);
					producer.finish_at(Position::group(2)).unwrap();
					Some(open)
				}
			};
			producer.set_idle();
			drop(open);
			if let Case::IdledTwice = case {
				elapse(&producer, Duration::from_secs(60));
				producer.set_idle();
			}
			elapse(&producer, Duration::from_secs(60));
			let mut reader = producer.subscribe(Subscription::default());
			if answered {
				producer.set_live(Some(Position::group(2)), None, Some(0)).unwrap();
				elapse(&producer, ledger::GRACE - Duration::from_millis(1));
				assert!(
					!producer.modify().unwrap().is_complete(),
					"{case:?}: a grace from the answer"
				);
			}
			producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
			let noop = kio::Waiter::noop();
			loop {
				match reader.poll_recv_group(&noop) {
					Poll::Ready(Ok(Some(group))) => {
						assert_ne!(group.start, 1, "{case:?}: group 1 never arrived whole")
					}
					Poll::Ready(Ok(None)) => panic!("{case:?}: the copy never held group 1"),
					Poll::Ready(Err(_)) => break,
					Poll::Pending => panic!("{case:?}: an aborted track ends its readers"),
				}
			}
		}
	}
}

/// A finish from the feed after an idle copy's, one that delivered no group, settles the
/// tail: the dropped group is not coming.
#[test]
#[cfg(feature = "async")]
fn an_idle_copy_settles_on_a_finish_with_no_group() {
	for proven in [true, false] {
		let mut producer = track_producer("test", Info::default());
		producer.received();
		if proven {
			producer.proven();
		}
		elapse(&producer, Duration::ZERO);
		let open = framed(&producer, 0, 1);
		producer.finish_at(Position::group(1)).unwrap();
		producer.set_idle();
		drop(open);
		assert!(!producer.modify().unwrap().is_settled(), "proven={proven}: still owed");
		producer.finish_shared().unwrap();
		assert!(
			producer.modify().unwrap().is_complete(),
			"proven={proven}: the tail settled"
		);
	}
}

/// On a local track, a fill handler is asked immediately and its refusal is final at once
/// with zero clock advance. With no handler, a hole stays owed past [`ledger::GRACE`] until
/// created, skipped, ended, or a handler attaches.
#[kio::test]
#[cfg(feature = "async")]
async fn local_track_holes_settle_immediately_with_handler_and_wait_without_timer() {
	let (producer, _pool) = pooled_producer(1 << 40);
	let dynamic = producer.requests();
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	assert_eq!(read_now(&mut reader, false), None, "fill is asked immediately");
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("local fill handler asked with zero timer")
		.unwrap();
	assert_eq!(fill.key(), 0);
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(
		read_now(&mut reader, false),
		Some(None),
		"local refusal is final immediately"
	);

	// Without a handler, no timer drops the hole; attaching a handler later wakes the reader.
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.create_empty(10u64.into()).unwrap().finish().unwrap();
	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(0..1));
	let (flag, waiter) = Flag::waiter();
	assert!(reader.poll_group(false, &waiter).is_pending());
	flag.take();
	elapse(&producer, ledger::GRACE * 10);
	assert!(!flag.take(), "no grace timer fires on a local track");
	assert!(reader.poll_group(false, &waiter).is_pending());

	let dynamic = producer.requests();
	assert!(flag.take(), "attaching a fill handler wakes the parked reader");
	assert_eq!(read_now(&mut reader, false), None);
	let fill = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("newly attached handler is asked at once")
		.unwrap();
	fill.reject(Error::Stream(StreamError::NotFound));
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A local group finished whole via `finish_at(end)` proves `(start + 1)..end` empty while
/// cached and preserves that skip when evicted from the cache.
#[kio::test]
#[cfg(feature = "async")]
async fn local_group_finish_at_skips_its_span_while_cached_and_after_eviction() {
	let (producer, _pool) = pooled_producer(1 << 40);
	producer.starts_at_keys();
	let dynamic = producer.requests();
	let group = producer.create_empty(10u64.into()).unwrap();
	group.finish_at(20).unwrap();

	let mut reader = producer.subscribe(Subscription::default().with_max(None).with_range(10..20));
	assert_eq!(read_now(&mut reader, false), Some(Some(10)));
	assert_eq!(
		read_now(&mut reader, false),
		Some(None),
		"whole span 11..20 is skipped without asking a fill"
	);
	assert!(dynamic.requested_fill().now_or_never().is_none());

	evict(&producer, 10);
	let mut after_evict = producer.subscribe(Subscription::default().with_max(None).with_range(10..20));
	assert_eq!(read_now(&mut after_evict, false), None);
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("evicted group 10 is asked")
		.unwrap()
		.expect("a live track");
	assert!(!fill.is_time_start());
	assert_eq!(
		fill.start().group..fill.end(),
		10..11,
		"evicting group 10 preserves 11..20 as skipped"
	);
	fill.drop_groups(10..11);
	drop(fill);
	assert_eq!(
		read_now(&mut after_evict, false),
		Some(None),
		"after dropping 10, skipped 11..20 finishes immediately"
	);
	assert!(dynamic.requested_fill().now_or_never().is_none());
}

/// An arrival reader of a finished track takes a group created below its end as it lands,
/// while the held `Requests` handle still owes the keys between: only key order waits on them.
#[test]
#[cfg(feature = "async")]
fn an_arrival_read_takes_a_group_created_below_a_finished_end() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let at = |millis| Frame::new(Timestamp::from_millis(millis).unwrap(), &b"a"[..]);
	requests.create_group(at(2)).unwrap().finish().unwrap();
	let producer = producer.finish().unwrap();

	let mut arrival = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
	assert_eq!(arrival.assert_group().start, 2);
	arrival.assert_no_group();

	requests.create_group(at(0)).unwrap().finish().unwrap();
	assert_eq!(arrival.assert_group().start, 0, "lands at once");
	arrival.assert_no_group();
}
