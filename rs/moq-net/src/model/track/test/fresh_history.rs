//! Reads below the cache floor: what is still fresh, and what stays stale.

use super::*;

/// A rejoined copy judges the route's answer by the groups that survived the leave.
///
/// The cancel that idles a copy resets the group in flight. The route then answers past
/// it, so the newest group still cached is two behind: a gap, which the cached group
/// cannot be measured across. Judged by the group the copy held when it went idle, the
/// answer would read as contiguous, and the cached group would reach all the way to the
/// answer, fresh to any positive budget.
#[test]
fn an_answer_past_a_reset_group_skips_the_cache() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(400)));
	append_at(&mut producer, 0);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(500).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	producer.set_idle();
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let mut answer = producer.create_empty(group::Info { start: 2 }).unwrap();
	producer.set_live(Some(Position::group(2)), Some(false), None).unwrap();
	answer
		.write_frame(Frame::new(
			Timestamp::from_millis(533).unwrap(),
			bytes::Bytes::from_static(b""),
		))
		.unwrap();

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(400)));
	assert_eq!(drain(&mut subscriber), vec![2]);
	// A one-shot fetch still serves that cache: an unknown reach is no proof
	// that the requested group exceeded the publisher's max age.
	let mut fetched = producer
		.consume()
		.fetch_group(0, group::Fetch::default())
		.now_or_never()
		.expect("the cache answers")
		.expect("cached fetch");
	assert!(fetched.read_frame().now_or_never().unwrap().unwrap().is_some());
}

/// An old gap below a resumed cache's floor never hides a fresh group still owed
/// above it: an ordered finite-budget reader must wait for that fresh group.
#[test]
fn an_unjudgeable_gap_does_not_hide_a_fresh_ordered_gap() {
	let mut producer = track_producer("test", None);
	producer.received();
	for key in [0, 4] {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	let mut reader = producer.subscribe(within(Duration::from_millis(400), None));
	producer.set_live(Some(Position::group(8)), Some(false), None).unwrap();
	for key in [6, 8] {
		framed(&producer, key, 1).finish().unwrap();
	}
	assert_eq!(read_now(&mut reader, true), None, "group 5 is still owed");
	framed(&producer, 5, 1).finish().unwrap();
	assert_eq!(read_now(&mut reader, true), Some(Some(5)));
	assert_eq!(read_now(&mut reader, true), Some(Some(6)));
}

/// Cache pressure can make one missing run span the old cache floor. A finite
/// reader gives up only the unjudgeable prefix, keeping the fresh suffix's fill.
#[test]
fn a_fill_crossing_the_cache_floor_keeps_its_fresh_suffix() {
	let budget = Duration::from_millis(400);
	for cached in [false, true] {
		// A max age as long as the budget: the default zero one refuses the history as old,
		// as a fetch of it does, once the live group past the reader's cap arrived.
		let mut producer = track_producer("test", Info::default().with_max_age(budget));
		let requests = producer.requests();
		producer.received();
		for key in 0..3 {
			framed(&producer, key, 1).finish().unwrap();
		}
		producer.set_idle();
		producer.start_at(6).unwrap();
		producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
		framed(&producer, 6, 1).finish().unwrap();
		// The oldest group held places the join below the floor.
		if !cached {
			for key in 1..3 {
				evict(&producer, key);
			}
		}
		let mut reader = producer.subscribe(within(budget, 5));
		let waiter = kio::Waiter::noop();
		assert_eq!(read_now(&mut reader, false), None);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
			panic!("cached: {cached}: missing history must be requested");
		};
		assert_eq!(
			(fill.start().group, fill.end()),
			(3, 6),
			"only fresh history is fetched"
		);
		assert_eq!(read_now(&mut reader, false), None, "the fill is still owed");
		assert_eq!(fill.wanted(), Some(5), "the fresh suffix stays wanted");
		for key in 3..6 {
			let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		let mut got = Vec::new();
		loop {
			match read_now(&mut reader, false) {
				Some(Some(key)) => got.push(key),
				Some(None) => break,
				None => panic!("cached: {cached}: the bounded read still owes history"),
			}
		}
		got.sort_unstable();
		assert_eq!(got, [3, 4, 5], "cached: {cached}");
	}
}

/// A live join's budget narrowed in place while a fill is outstanding raises the cache floor
/// through the fill's wanted run. Only the unjudgeable prefix is given up; the fresh suffix
/// stays wanted and is delivered once the fill answers.
#[test]
fn a_floor_raised_under_an_asked_fill_keeps_its_fresh_suffix() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	let requests = producer.requests();
	producer.received();
	for key in 0..3 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer.start_at(6).unwrap();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	for key in 1..3 {
		evict(&producer, key);
	}
	// A join reaching back past every group lands at the oldest held, group 0.
	let narrow = within(Duration::from_millis(400), 5);
	let mut reader = producer.subscribe(narrow.clone().with_max(None));
	let waiter = kio::Waiter::noop();
	assert_eq!(read_now(&mut reader, true), Some(Some(0)));
	assert_eq!(read_now(&mut reader, true), None);
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
		panic!("missing history must be requested");
	};
	assert_eq!(
		(fill.start().group, fill.end()),
		(1, 6),
		"an unlimited join fetches the rest whole"
	);
	assert!(reader.poll_drop(&waiter).is_pending());

	reader.update(narrow).unwrap();
	assert_eq!(read_now(&mut reader, true), None, "the fresh suffix is still owed");
	assert_eq!(
		reader.poll_drop(&waiter),
		Poll::Ready((1..3, Hole::Drop)),
		"the unjudgeable prefix is given up"
	);
	assert!(fill.wanted().is_some(), "the fresh suffix stays wanted");
	for key in 3..6 {
		let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	for key in 3..6 {
		assert_eq!(read_now(&mut reader, true), Some(Some(key)));
	}
	assert_eq!(read_now(&mut reader, true), Some(None));
}

/// A finite budget skips the cache below the floor at once, so a copy handing over
/// waits on none of it; a history read still owes it.
#[test]
fn the_cache_below_the_floor_is_unread_only_to_unlimited_reads() {
	let mut producer = track_producer("test", Info::default().with_max_age(None));
	producer.received();
	for key in 0..3 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	let delivered = Delivered::default();
	let unread = Unread {
		after_expiry: None,
		start: 0,
		end: Some(6),
		delivered: &delivered,
	};
	for (max, owed) in [(Some(Duration::from_millis(400)), false), (None, true)] {
		let reader = producer.subscribe(Subscription::default().with_max(max));
		assert_eq!(reader.has_unread_group(&unread), owed, "max {max:?}");
	}
}

/// A finite reader selects a group below the floor, then judges it with the lock
/// released in between. An eviction in that window must not turn the skip into a delivery.
#[test]
fn an_evicted_group_below_the_floor_stays_stale() {
	let mut producer = track_producer("test", Info::default());
	producer.received();
	framed(&producer, 0, 1).finish().unwrap();
	producer.set_idle();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	evict(&producer, 0);
	let state = producer.state.read();
	let edge = state.drift_edge(&Servable::ALL);
	assert!(state.is_stale(0, &edge, Duration::from_millis(400)));
	assert!(
		!state.is_stale(0, &edge, Duration::MAX),
		"unlimited history still owes it"
	);
}

/// A copy holding groups `0..4`, each a second long and keyed by it, whose feed resumed at
/// group 8, past a gap: its cache floor is 4, and its max age 30 seconds.
fn resumed_past_a_gap() -> Producer {
	let info = Info::default()
		.with_timescale(crate::Timescale::SECOND)
		.with_max_age(Duration::from_secs(30));
	let mut producer = track_producer("test", info);
	producer.received();
	for key in 0..4 {
		write_second(&producer, key);
	}
	producer.set_idle();
	producer.start_at(8).unwrap();
	producer.set_live(Some(Position::group(8)), Some(false), None).unwrap();
	write_second(&producer, 8);
	assert_eq!(producer.state.read().data.upstream.live_floor, Some(4));
	producer
}

/// Write group `key` whole, presenting at that second.
fn write_second(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group.write_frame(second(key)).unwrap();
	group.finish().unwrap();
}

/// The track's max age clamps every reader's budget, but only a reader that asked for a
/// finite one skips the cache below the floor: a bounded read is served the history still
/// fresh there, whichever order it reads in.
#[test]
fn a_bounded_read_below_the_floor_serves_the_fresh_history_held() {
	for ordered in [false, true] {
		let producer = resumed_past_a_gap();
		let mut reader = producer.subscribe(Subscription::default().with_range(0..3));
		assert_eq!(read_all(&mut reader, ordered), [0, 1, 2], "ordered: {ordered}");
		assert_eq!(read_now(&mut reader, ordered), Some(None), "ordered: {ordered}");

		// A finite budget still skips it all, even one as wide as the max age or wider.
		for max in [20, 30, 60] {
			let mut reader = producer.subscribe(within(Duration::from_secs(max), 2));
			assert_eq!(
				read_now(&mut reader, ordered),
				Some(None),
				"ordered: {ordered}, max: {max}"
			);
		}
	}
}

/// A session reader does not establish a local live-join floor, so a whole fresh group below the
/// relay's resumed cache floor remains readable while its max-age budget still holds.
#[test]
fn a_session_read_below_the_floor_serves_a_fresh_held_group() {
	let producer = resumed_past_a_gap();
	let mut reader = producer.subscribe(as_session(Subscription::default().with_ranges([Range {
		start: Start::live(Some(Duration::from_secs(9))),
		end: None,
		priority: 1,
		order: Order::Ascending,
	}])));
	let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group_above(None, &kio::Waiter::noop()) else {
		panic!("the fresh held group must remain eligible to ranked delivery");
	};
	assert_eq!(group.start, 0);
}

/// The groups a finite reader skips below the floor come back once it widens to an unlimited
/// budget, as an unlimited reader is served them, even when the max age clamps both alike. No
/// finite widening brings them back, nor does an ordered read go back for them.
#[test]
fn a_reader_widened_to_unlimited_gets_what_the_floor_skipped() {
	for finite in [&[20][..], &[30], &[60], &[20, 40], &[20, 30, 60]] {
		// Bounded, and following a live edge the groups below the floor stay fresh by.
		for (last, live) in [(Some(2), vec![]), (None, vec![8])] {
			for ordered in [false, true] {
				let case = format!("finite: {finite:?}, last: {last:?}, ordered: {ordered}");
				let producer = resumed_past_a_gap();
				let mut reader = producer.subscribe(within(Duration::from_secs(finite[0]), last));
				assert_eq!(read_all(&mut reader, ordered), live, "{case}");
				for &max in &finite[1..] {
					reader.update(within(Duration::from_secs(max), last)).unwrap();
					assert_eq!(
						read_all(&mut reader, ordered),
						Vec::<u64>::new(),
						"{case}: widened to {max}"
					);
				}
				let unlimited = within(Duration::ZERO, last).with_max(None);
				reader.update(unlimited).unwrap();
				let below = match (ordered, last) {
					(false, Some(_)) => vec![0, 1, 2],
					(false, None) => vec![0, 1, 2, 3],
					(true, _) => vec![],
				};
				assert_eq!(read_all(&mut reader, ordered), below, "{case}: unlimited");
			}
		}
	}
}

/// Widening to an unlimited budget brings back what the floor skipped only while the track's max
/// age keeps it, and never what a budget at the max age gave up.
#[test]
fn a_reader_widened_to_unlimited_gets_nothing_past_the_max_age() {
	// Group 0 reaches up to second 1, which 31 leaves the whole max age behind.
	for (edge, fresh) in [(30, vec![0, 1, 2]), (31, vec![1, 2]), (60, vec![])] {
		let producer = resumed_past_a_gap();
		let mut reader = producer.subscribe(within(Duration::from_secs(30), 2));
		assert_eq!(read_all(&mut reader, false), Vec::<u64>::new(), "edge: {edge}");
		write_second(&producer, edge);
		reader.update(within(Duration::ZERO, 2).with_max(None)).unwrap();
		assert_eq!(read_all(&mut reader, false), fresh, "edge: {edge}");
	}

	// Above the floor, a budget at the max age is as final as the max age.
	let producer = resumed_past_a_gap();
	write_second(&producer, 9);
	write_second(&producer, 40);
	let mut reader = producer.subscribe(within(Duration::from_secs(60), None));
	assert_eq!(read_all(&mut reader, false), [9, 40], "group 8 ends 31 seconds behind");
	reader.update(within(Duration::ZERO, None).with_max(None)).unwrap();
	assert_eq!(read_all(&mut reader, false), Vec::<u64>::new());
}

/// A group the floor skipped and the cache then let go stays given up as `OLD` through a finite
/// widening, never as `DROPPED`, which would be final: an unlimited one takes that back and asks
/// upstream for it. Nor does the finite one skip, or count, anything twice.
#[test]
fn an_evicted_floor_skip_stays_old_until_an_unlimited_widening() {
	let noop = kio::Waiter::noop();
	let (narrow, wide) = (Duration::from_secs(5), Duration::from_secs(20));
	let drops = |reader: &mut Subscriber| {
		let mut runs = Vec::new();
		while let Poll::Ready(run) = reader.poll_drop(&noop) {
			runs.push(run);
		}
		runs
	};
	for unlimited in [false, true] {
		let producer = resumed_past_a_gap();
		let requests = producer.requests();
		let mut reader = producer.subscribe(within(narrow, 2));
		assert_eq!(drops(&mut reader), [], "unlimited: {unlimited}: nothing given up yet");
		assert_eq!(read_all(&mut reader, false), Vec::<u64>::new());
		assert_eq!(reader.take_stale().groups, 3);
		evict(&producer, 1);
		reader.update(within(wide, 2)).unwrap();
		assert_eq!(read_all(&mut reader, false), Vec::<u64>::new());
		assert!(requests.poll_requested_fill(&noop).is_pending(), "the floor holds it");
		if !unlimited {
			assert_eq!(drops(&mut reader), [(0..3, Hole::stale(narrow))]);
			assert_eq!(reader.take_stale().groups, 0, "counted once");
			continue;
		}
		reader.update(Subscription::default().with_range(0..3)).unwrap();
		assert_eq!(read_all(&mut reader, false), [0, 2]);
		assert_eq!(drops(&mut reader), [], "taken back");
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&noop) else {
			panic!("the evicted group must be requested");
		};
		assert_eq!((fill.start().group, fill.end()), (1, 2));
		let mut group = fill.accept(1, None).unwrap().expect("a fresh group");
		group.write_frame(second(1)).unwrap();
		group.finish().unwrap();
		assert_eq!(read_all(&mut reader, false), [1]);
		assert_eq!(drops(&mut reader), [], "nor given up once read");
		assert_eq!(reader.take_stale().groups, 0, "counted once");
	}
}

/// A fresh group missing from the history below the floor is asked upstream, never passed
/// in silence, and read once its fill answers.
#[test]
fn a_bounded_read_below_the_floor_refills_what_the_cache_let_go() {
	for ordered in [false, true] {
		let producer = resumed_past_a_gap();
		let requests = producer.requests();
		evict(&producer, 1);
		let mut reader = producer.subscribe(Subscription::default().with_range(0..3));
		let mut got = read_all(&mut reader, ordered);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("ordered: {ordered}: the evicted group must be requested");
		};
		assert_eq!((fill.start().group, fill.end()), (1, 2), "ordered: {ordered}");
		assert_eq!(read_now(&mut reader, ordered), None, "ordered: {ordered}: still owed");
		let mut group = fill.accept(1, None).unwrap().expect("a fresh group");
		group.write_frame(second(1)).unwrap();
		group.finish().unwrap();
		got.extend(read_all(&mut reader, ordered));
		if !ordered {
			got.sort_unstable();
		}
		assert_eq!(got, [0, 1, 2], "ordered: {ordered}");
		assert_eq!(read_now(&mut reader, ordered), Some(None), "ordered: {ordered}");
	}
}

/// The max age still expires the history below the floor, whatever the reader asked: once the
/// live edge moves on, only the groups reaching within it are served.
#[test]
fn a_bounded_read_below_the_floor_keeps_the_max_age() {
	for ordered in [false, true] {
		// Group 0 reaches up to second 1, which 31 leaves the whole max age behind.
		for (edge, fresh) in [(30, vec![0, 1, 2]), (31, vec![1, 2]), (60, vec![])] {
			let producer = resumed_past_a_gap();
			write_second(&producer, edge);
			let mut reader = producer.subscribe(Subscription::default().with_range(0..3));
			assert_eq!(
				read_all(&mut reader, ordered),
				fresh,
				"ordered: {ordered}, edge: {edge}"
			);
			assert_eq!(
				read_now(&mut reader, ordered),
				Some(None),
				"ordered: {ordered}, edge: {edge}"
			);
		}
	}
}

/// A history range beside a finite live join keeps its own budget, though the max age clamps
/// both alike: only the groups the join alone covers fall below the floor.
#[test]
fn history_beside_a_live_join_reads_below_the_floor() {
	let producer = resumed_past_a_gap();
	let ranges = [Range::groups(0..2)]
		.into_iter()
		.chain(within(Duration::from_secs(60), None).ranges);
	let mut reader = producer.subscribe(Subscription::default().with_ranges(ranges));
	assert_eq!(read_all(&mut reader, false), [0, 1, 8]);

	// A miss the join alone covers is given up there: only the ones above the floor are asked.
	for ordered in [false, true] {
		let producer = resumed_past_a_gap();
		let requests = producer.requests();
		evict(&producer, 3);
		let ranges = [Range::groups(0..2)]
			.into_iter()
			.chain(within(Duration::from_secs(60), None).ranges);
		let mut reader = producer.subscribe(Subscription::default().with_ranges(ranges));
		read_all(&mut reader, ordered);
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("ordered: {ordered}: the misses above the floor must be requested");
		};
		assert_eq!((fill.start().group, fill.end()), (4, 8), "ordered: {ordered}");
	}
}

/// Everything that asks whether a held group is still wanted agrees below the floor: it is to
/// an unlimited reader, and to no finite one, however the max age clamps both.
#[test]
fn the_max_age_makes_no_reader_below_the_floor_finite() {
	let producer = resumed_past_a_gap();
	let delivered = Delivered::default();
	let unread = Unread {
		after_expiry: None,
		start: 0,
		end: Some(3),
		delivered: &delivered,
	};
	for (max, wanted) in [(None, true), (Some(Duration::from_secs(30)), false)] {
		let reader = producer.subscribe(within(Duration::from_secs(1), 2).with_max(max));
		assert_eq!(reader.has_unread_group(&unread), wanted, "max: {max:?}");
		assert_eq!(reader.taking().may_take(0), wanted, "max: {max:?}");
		let start = if wanted { 0 } else { 8 };
		assert_eq!(
			reader.fresh_start(0, max.unwrap_or(Duration::MAX), None),
			start,
			"max: {max:?}"
		);
	}
	// A finite reader may widen, so a group no budget reads as stale stays owed to it.
	let mut reader = producer.subscribe(within(Duration::from_secs(30), 2));
	assert_eq!(reader.lowest_owed(0, &delivered), Some(0));
}

/// Narrowing an unlimited join to a finite budget no narrower than the max age leaves the
/// clamped budget as it was, but raises the floor over the fill it still waits on.
#[test]
fn a_budget_narrowed_to_the_max_age_gives_up_a_fill_below_the_floor() {
	let max_age = Duration::from_secs(30);
	let mut producer = track_producer("test", Info::default().with_max_age(max_age));
	let requests = producer.requests();
	producer.received();
	for key in 0..3 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer.start_at(6).unwrap();
	producer.set_live(Some(Position::group(6)), Some(false), None).unwrap();
	framed(&producer, 6, 1).finish().unwrap();
	evict(&producer, 1);
	let narrow = within(max_age, 2);
	let mut reader = producer.subscribe(narrow.clone().with_max(None));
	assert_eq!(read_all(&mut reader, false), [0, 2]);
	let Poll::Ready(Ok(Some(_fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the evicted group must be requested");
	};
	assert_eq!(read_now(&mut reader, false), None, "the fill is still owed");
	reader.update(narrow).unwrap();
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// An idle cache's old groups and the holes after them stay owed by unlimited reads.
/// A refused run reports every missing key and releases a bounded reader, while
/// an open reader keeps receiving the live feed. Both cursor orders use the same rule.
#[test]
fn a_resumed_history_read_accounts_for_cached_and_refused_groups() {
	for ordered in [false, true] {
		for bounded in [false, true] {
			let mut producer = track_producer("test", Info::default().with_max_age(None));
			let requests = producer.requests();
			producer.received();
			framed(&producer, 0, 1).finish().unwrap();
			producer.set_idle();
			let subscription = Subscription::default().with_max(None).with_range((
				Bound::Included(0),
				if bounded { Bound::Excluded(3) } else { Bound::Unbounded },
			));
			let mut reader = producer.subscribe(subscription);
			let waiter = kio::Waiter::noop();
			assert!(reader.poll_drop(&waiter).is_pending());
			assert_eq!(read_now(&mut reader, ordered), None, "the copy is idle");

			producer.start_at(3).unwrap();
			producer.set_live(Some(Position::group(3)), Some(false), None).unwrap();
			framed(&producer, 3, 1).finish().unwrap();
			// An arrival read holding the live group too takes it before the history.
			let newest_first = !bounded && !ordered;
			let first = if newest_first { 3 } else { 0 };
			assert_eq!(read_now(&mut reader, ordered), Some(Some(first)), "cached history");
			if newest_first {
				assert_eq!(read_now(&mut reader, ordered), Some(Some(0)));
			}
			assert_eq!(read_now(&mut reader, ordered), None, "the missing run is owed");
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				panic!("the missing history was never requested");
			};
			assert_eq!((fill.start(), fill.end()), (Position::group(1), 3));
			fill.refuse_groups(1..3, Error::Stream(StreamError::NotSupported));
			assert!(
				reader.poll_drop(&waiter).is_pending(),
				"a late live arrival may still answer"
			);
			elapse(&producer, ledger::GRACE);
			assert_eq!(reader.poll_drop(&waiter), Poll::Ready((1..3, Hole::Drop)));
			assert!(reader.poll_drop(&waiter).is_pending(), "each drop is reported once");
			if bounded {
				assert_eq!(read_now(&mut reader, ordered), Some(None), "nothing remains owed");
			} else {
				if ordered {
					assert_eq!(read_now(&mut reader, ordered), Some(Some(3)));
				}
				framed(&producer, 4, 1).finish().unwrap();
				assert_eq!(read_now(&mut reader, ordered), Some(Some(4)), "the feed survives");
			}
		}
	}
}

/// The cancel that idles a copy resets the group in flight, which the publisher never
/// gave up: no reader hears it dropped, and the next feed sends it again.
#[test]
fn a_reset_group_is_not_dropped_and_comes_again() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(1000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	producer.set_idle();
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let mut subscriber = producer.subscribe(replay());
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending(), "nothing was given up");

	let mut again = producer.create_empty(group::Info { start: 1 }).unwrap();
	producer.set_live(Some(Position::group(1)), Some(false), None).unwrap();
	again
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
	assert!(subscriber.poll_drop(&waiter).is_pending(), "nothing was given up");
}
