//! Time starts and live joins a handler looks up in the history.

use super::*;

/// Group `key`, open with one frame presenting at that millisecond.
fn framed_at(producer: &Producer, key: u64) -> group::Producer {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	let frame = Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]);
	group.write_frame(frame).unwrap();
	group
}

/// A time start before every group held asks a fill for the group containing its time,
/// one key wide from the time and floored at 0, which no other reader joins: a handler
/// knowing only keys drops it, saying no group starts at or before the time, so the
/// reader asks no fill below the time itself: every key from there is in range. Another
/// range still asks for its own misses.
#[test]
fn a_time_start_before_the_cache_asks_nothing_below_it() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let since = Range {
		start: crate::track::Start::Time(5),
		end: None,
		..Default::default()
	};
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range::groups(0..2), since])
			.ordered(Order::Ascending),
	);
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"the time start waits on its fill"
	);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start(), start.floor(), start.end()), (Position::group(5), 0, 6));
	assert_eq!(start.wanted(), Some(5), "a handler knowing only keys serves the time's");
	start.drop_groups(5..6);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(asked, [(0, 2), (5, 10)], "nothing below 5 for the time start");
	assert_eq!(read, [10, 0, 1, 5, 6, 7, 8, 9]);
}

/// A time start before every group held starts at the group its fill answers, whose key
/// says where it starts, asking nothing below it; the misses past it through the time end
/// are filled.
#[test]
fn a_looked_up_time_range_reads_the_history() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(5),
		end: Some(7),
		..Default::default()
	}]));
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"nothing reads until it is found"
	);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	let found = start.accept(5, None);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	assert_eq!(read, [5], "the group found is read at once: its key is its start");
	write_filled(found, 5);
	// The misses past the start, through the end.
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		while let Some(key) = fill.wanted() {
			assert!(key >= 5, "group {key} is below the looked-up start");
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	// The misses come newest first, as the reader orders them.
	assert_eq!(read, [5, 7, 6]);
}

/// Answer every fill asked for so far as `answer` does.
fn answer_fills(requests: &Requests, answer: impl Fn(&FillGroups)) {
	while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) {
		answer(&fill);
	}
}

/// A live join with history behind it looks up the group containing its cutoff, whatever the
/// cache holds, and reads nothing below it.
#[test]
fn a_live_join_starts_at_the_group_containing_its_cutoff() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		write_group(&producer, 90_000);
		write_group(&producer, 100_000);
		let mut reader = producer.subscribe(within(Duration::from_secs(30), None));
		let mut read = read_all(&mut reader, ordered);
		// The groups after the cutoff are in range whichever group it falls in.
		assert_eq!(read, if ordered { vec![] } else { vec![90_000, 100_000] });

		let Poll::Ready(Ok(Some(lookup))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("ordered: {ordered}: the cutoff is looked up");
		};
		assert_eq!(
			(lookup.start().group, lookup.floor()),
			(70_000, 0),
			"ordered: {ordered}"
		);
		// Still open, so its key alone says it contains the cutoff.
		let mut found = lookup.accept(65_000, None).unwrap().unwrap();
		for at in [65_000, 71_000] {
			found
				.write_frame(Frame::new(Timestamp::from_millis(at).unwrap(), &b"x"[..]))
				.unwrap();
		}
		drop(lookup);
		for _ in 0..3 {
			read.extend(read_all(&mut reader, ordered));
			answer_fills(&requests, |fill| {
				assert!(fill.start().group >= 65_000, "ordered: {ordered}: {:?}", fill.start());
				fill.drop_groups(fill.start().group..fill.end());
			});
		}
		read.extend(read_all(&mut reader, ordered));
		read.sort_unstable();
		assert_eq!(read, [65_000, 90_000, 100_000], "ordered: {ordered}");
	}
}

/// Where a test's group from 1000 through 2000 is found, a pause before the live edge at 100 s.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ended {
	/// The history answers with it, whole.
	Whole,
	/// The history answers with it, still streaming in: its End comes last.
	Streaming,
	/// The cache holds it, and the producer skipped the pause.
	Skipped,
	/// The cache holds it, and the history has nothing past it.
	Dropped,
	/// The cache holds it, and the history refuses to say what lies past it.
	Refused,
	/// The cache holds it, and nobody reads the history.
	Unread,
}

/// A group that ended before a live join's cutoff is stale however long ago the next one starts,
/// so the join starts past it, asking for none of the pause.
#[test]
fn a_live_join_passes_a_group_that_ended_before_its_cutoff() {
	let max = Duration::from_secs(2);
	let first = || Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]);
	for case in [
		Ended::Whole,
		Ended::Streaming,
		Ended::Skipped,
		Ended::Dropped,
		Ended::Refused,
		Ended::Unread,
	] {
		for ordered in [false, true] {
			let context = format!("{case:?}, ordered: {ordered}");
			let producer = track_producer("test", Info::timed());
			let requests = producer.requests();
			let stored = matches!(case, Ended::Whole | Ended::Streaming);
			if !stored {
				let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
				group.write_frame(first()).unwrap();
				group.finish_at(2000).unwrap();
			}
			if case == Ended::Skipped {
				requests.skip_groups(2000..100_000);
			}
			write_group(&producer, 100_000);

			let mut reader = producer.subscribe(within(max, None));
			let mut read = read_all(&mut reader, ordered);
			let (mut looked_up, mut streaming) = (0, None);
			for _ in 0..4 {
				while case != Ended::Unread
					&& let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop())
				{
					let (start, end) = (fill.start().group, fill.end());
					assert!(start >= 98_000, "{context}: asked for {start} in the pause");
					if fill.floor() == start {
						fill.drop_groups(start..end);
						continue;
					}
					looked_up += 1;
					assert_eq!(
						(start, fill.floor()),
						(98_000, if stored { 0 } else { 2000 }),
						"{context}"
					);
					match case {
						Ended::Whole | Ended::Streaming => {
							let mut group = fill.accept(1000, None).unwrap().unwrap();
							group.write_frame(first()).unwrap();
							match case {
								Ended::Whole => drop(group.finish_at(2000).unwrap()),
								_ => streaming = Some(group),
							}
						}
						Ended::Refused => fill.refuse_groups(start..end, Error::Stream(StreamError::Internal)),
						_ => fill.drop_groups(start..end),
					}
				}
				read.extend(read_all(&mut reader, ordered));
				if let Some(group) = streaming.take() {
					assert_eq!(reader.floor(), None, "{context}: its End is still to come");
					group.finish_at(2000).unwrap();
				}
			}
			assert_eq!(
				looked_up,
				usize::from(!matches!(case, Ended::Skipped | Ended::Unread)),
				"{context}"
			);
			// Nobody says what the pause holds, so an ordered read waits out its budget.
			if ordered && matches!(case, Ended::Refused | Ended::Unread) {
				assert!(read.is_empty(), "{context}: {read:?}");
				elapse(&producer, max);
				read.extend(read_all(&mut reader, ordered));
			}
			assert_eq!(read, [100_000], "{context}");
		}
	}
}

/// One still streaming in is held back only until a frame says it contains the cutoff.
#[test]
fn a_live_join_reads_an_answer_once_it_reaches_the_cutoff() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		write_group(&producer, 100_000);
		let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
		let mut read = read_all(&mut reader, ordered);
		let Poll::Ready(Ok(Some(lookup))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("the cutoff is looked up");
		};
		let frame = |at| Frame::new(Timestamp::from_millis(at).unwrap(), &b"x"[..]);
		let mut group = lookup.accept(1000, None).unwrap().unwrap();
		group.write_frame(frame(1000)).unwrap();
		drop(lookup);
		read.extend(read_all(&mut reader, ordered));
		assert_eq!(read, if ordered { vec![] } else { vec![100_000] }, "ordered: {ordered}");
		group.write_frame(frame(99_000)).unwrap();
		for _ in 0..3 {
			read.extend(read_all(&mut reader, ordered));
			answer_fills(&requests, |fill| fill.drop_groups(fill.start().group..fill.end()));
		}
		read.sort_unstable();
		assert_eq!(read, [1000, 100_000], "ordered: {ordered}");
	}
}

/// A group the history answers with and never ends holds a live join no longer than its budget.
#[test]
fn a_stalled_answer_holds_a_live_join_within_its_budget() {
	let max = Duration::from_secs(2);
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	write_group(&producer, 100_000);
	let mut reader = producer.subscribe(within(max, None));
	assert!(read_all(&mut reader, true).is_empty());
	let Poll::Ready(Ok(Some(lookup))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the cutoff is looked up");
	};
	let mut stalled = lookup.accept(1000, None).unwrap().unwrap();
	stalled
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(lookup);
	assert!(read_all(&mut reader, true).is_empty());
	elapse(&producer, max);
	assert_eq!(read_all(&mut reader, true), [100_000]);
}

/// The cutoff lies behind the newest frame, as expiry judges, not where the newest group starts,
/// wherever the range ends.
#[test]
fn a_live_joins_cutoff_lies_behind_the_newest_frame() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let mut open = producer.create_empty(group::Info { start: 20_000 }).unwrap();
	for at in [20_000, 28_000] {
		open.write_frame(Frame::new(Timestamp::from_millis(at).unwrap(), &b"x"[..]))
			.unwrap();
	}
	let max = Duration::from_secs(2);
	let mut reader = producer.subscribe(within(max, None));
	assert_eq!(read_all(&mut reader, true), [20_000]);
	answer_fills(&requests, |fill| panic!("asked from {:?}", fill.start()));

	// All of it expired, so it ends with no history asked.
	let mut bounded = producer.subscribe(within(max, 10_000));
	assert_eq!(read_now(&mut bounded, true), Some(None));
	answer_fills(&requests, |fill| panic!("asked from {:?}", fill.start()));
}

/// A session's live join reaches back to the oldest group whatever its budget: its peer reads
/// its start as the oldest group held, for readers asking for more too.
#[test]
fn a_sessions_live_join_has_no_cutoff() {
	let producer = track_producer("test", Info::timed());
	let _requests = producer.requests();
	write_group(&producer, 100_000);
	for max in [2, 30] {
		let mut reader = producer.subscribe(as_session(within(Duration::from_secs(max), None)));
		let resolved = reader.resolved_keys([0])[0].expect("placed at once");
		assert_eq!(resolved.start, 0, "max: {max}");
	}
}

/// A refused lookup costs a live join only the history it asked for: it reads on.
#[test]
fn a_refused_cutoff_leaves_the_live_groups_readable() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		write_group(&producer, 90_000);
		write_group(&producer, 100_000);
		let mut reader = producer.subscribe(within(Duration::from_secs(30), None));
		let mut read = Vec::new();
		for _ in 0..3 {
			read.extend(read_all(&mut reader, ordered));
			answer_fills(&requests, |fill| {
				assert!(fill.start().group >= 70_000, "nothing below the cutoff");
				fill.refuse_groups(fill.start().group..fill.end(), Error::Stream(StreamError::Internal));
			});
		}
		if ordered {
			// The feed may still deliver what a fill refused, until the budget gives up on it.
			assert!(read.is_empty());
			elapse(&producer, Duration::from_secs(30));
		}
		read.extend(read_all(&mut reader, ordered));
		assert_eq!(read, [90_000, 100_000], "ordered: {ordered}");
	}
}

/// A handler nobody reads holds a live join no longer than its budget, by either clock, and an
/// arrival read not at all.
#[test]
fn an_unread_handler_holds_a_live_join_within_its_budget() {
	let max = Duration::from_millis(1500);
	for live in [false, true] {
		let producer = track_producer("test", Info::timed());
		let _requests = producer.requests();
		for key in 1..=10 {
			write_group(&producer, key * 1000);
		}
		let mut arrival = producer.subscribe(within(max, None));
		let mut ordered = producer.subscribe(within(max, None));
		assert_eq!(read_all(&mut arrival, false), [8000, 9000, 10_000]);
		// No answer falls below the group held under the cutoff, so only the next one waits.
		assert_eq!(read_all(&mut ordered, true), [8000]);
		match live {
			true => {
				write_group(&producer, 10_500);
				// Fresh when the join was made, so kept.
				assert_eq!(read_all(&mut ordered, true), [9000]);
			}
			false => {
				elapse(&producer, max);
				assert_eq!(read_all(&mut ordered, true).last(), Some(&10_000));
			}
		}
	}
}

/// A newest group given up moves the cutoff no more than the live edge, whether or not the
/// history is looked up.
#[test]
fn an_aborted_newest_group_moves_no_cutoff() {
	let producer = half_second_groups();
	let requests = producer.requests();
	let aborted = producer.create_empty(group::Info { start: 10_000 }).unwrap();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(ready_groups(&mut reader).last(), Some(&3000));
	drop(requests);
	assert_eq!(reader.floor(), Some(3000));
}

/// A live join made before the first group measures its cutoff from there, not from what landed
/// before it read.
#[test]
fn a_late_read_measures_the_cutoff_from_where_it_joined() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let mut reader = producer.subscribe(within(Duration::from_secs(2), None));
		requests.skip_groups(0..1000);
		for key in 1..=10 {
			write_group(&producer, key * 1000);
		}
		assert_eq!(
			read_all(&mut reader, ordered).first(),
			Some(&1000),
			"ordered: {ordered}"
		);
	}
}

/// A bounded live join whose lookup nobody answers ends once its budget passes.
#[test]
fn a_bounded_live_join_ends_once_its_lookup_lapses() {
	let max = Duration::from_millis(1500);
	let producer = track_producer("test", Info::timed());
	let _requests = producer.requests();
	write_group(&producer, 8000);
	write_group(&producer, 10_000);
	let mut reader = producer.subscribe(within(max, 8000));
	assert_eq!(read_all(&mut reader, false), [8000]);
	assert_eq!(read_now(&mut reader, false), None);
	elapse(&producer, max);
	assert_eq!(read_now(&mut reader, false), Some(None));
}

/// A cutoff looked up reaches back, and is waited for, no further than the track's max age.
#[test]
fn the_max_age_bounds_a_live_joins_lookup() {
	let max = Duration::from_millis(1500);
	let producer = track_producer("test", Info::timed().with_max_age(max));
	let _requests = producer.requests();
	for key in 1..=10 {
		write_group(&producer, key * 1000);
	}
	let mut reader = producer.subscribe(within(Duration::from_secs(60), None));
	assert_eq!(read_all(&mut reader, true), [8000]);
	elapse(&producer, max);
	assert_eq!(read_all(&mut reader, true).last(), Some(&10_000));
}

/// A history range beside a live join looking its cutoff up lends its groups no wider budget:
/// neither range reads one stale between them.
#[test]
fn a_history_range_widens_no_pending_live_join() {
	let producer = track_producer("test", Info::timed());
	let _requests = producer.requests();
	for key in 1..=10 {
		write_group(&producer, key * 1000);
	}
	let live = within(Duration::from_millis(1500), None);
	let ranges = [Range::from(Start::Time(2000)).with_end(3000)]
		.into_iter()
		.chain(live.ranges.iter().copied())
		.collect::<Vec<_>>();
	let mut reader = producer.subscribe(live.with_ranges(ranges));
	let got = read_all(&mut reader, false);
	assert!(
		got.iter().all(|key| !(3001..8000).contains(key) && *key >= 2000),
		"{got:?}"
	);
	assert!(got.contains(&8000), "{got:?}");
}

/// What the handler wrote or dropped below the live edge places a live join, whatever becomes of
/// its lookup: at the last group to start by its cutoff, even one that ended before, since the
/// next group's start keeps it fresh.
#[test]
fn the_history_held_places_a_live_join_without_an_answer() {
	for filled in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let mut reader = producer.subscribe(within(Duration::from_millis(500), None));
		match filled {
			true => {
				requests.skip_groups(4401..5000);
				write_group(&producer, 5000);
				assert!(read_all(&mut reader, true).is_empty(), "a group may cover the cutoff");
				let first = Frame::new(Timestamp::from_millis(4400).unwrap(), &b"x"[..]);
				requests.create_group(first).unwrap().finish().unwrap();
				assert_eq!(read_all(&mut reader, true), [4400, 5000]);
			}
			false => {
				requests.drop_groups(0..5000).unwrap();
				write_group(&producer, 5000);
				assert_eq!(read_all(&mut reader, true), [5000]);
			}
		}
	}
}

/// A group accepted below the eviction watermark before any handler serves the
/// track's history still places a time range over it once one registers, as with the handler
/// registered first: a time start resolves against group keys, never a start indexed when the
/// group's first frame landed. Its key floors the lookup for a time inside its span, and a
/// handler dropping that lookup starts the reader at it.
#[test]
fn a_late_handler_places_a_time_range_over_a_group_below_the_watermark() {
	for late in [false, true] {
		let producer = track_producer("test", Info::timed());
		let early = (!late).then(|| producer.requests());
		for key in (0..100).step_by(10) {
			write_group(&producer, key);
		}
		for key in [50, 60, 70, 80] {
			evict(&producer, key);
		}
		// Back below the watermark at 80, spanning 60 through 68.
		let mut group = producer.create_empty(group::Info { start: 60 }).unwrap();
		for millis in [60, 68] {
			group
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
		}
		assert_eq!(
			group.handle().timestamp(),
			Some(Timestamp::from_millis(60).unwrap()),
			"its key proves its start"
		);
		group.finish().unwrap();
		let dynamic = early.unwrap_or_else(|| producer.requests());
		let waiter = kio::Waiter::noop();
		let lookup = |time: u64| {
			let mut reader = producer.subscribe(replay().with_ranges([Range::from(Start::Time(time)).with_end(time)]));
			assert_eq!(
				drain_groups(&mut reader),
				Vec::<u64>::new(),
				"late {late}: waits on its lookup"
			);
			let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
				panic!("late {late}: the time start asks for its group");
			};
			assert_eq!((start.start().group, start.floor()), (time, 61), "late {late}");
			(reader, start)
		};

		// The index holds nothing from 61 through 65, so the group held below holds the time.
		let (mut inside, start) = lookup(65);
		start.drop_groups(61..66);
		drop(start);
		assert_eq!(drain_groups(&mut inside), [60], "late {late}");
		// Then the keys past it through the time, an ordinary miss the index holds none of.
		let Poll::Ready(Ok(Some(rest))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("late {late}: the keys past the held group are missed");
		};
		assert_eq!((rest.start().group, rest.end(), rest.is_time_start()), (61, 66, false));
		rest.drop_groups(61..66);
		drop(rest);
		assert!(
			matches!(inside.poll_recv_group(&waiter), Poll::Ready(Ok(None))),
			"late {late}"
		);

		let (mut past, start) = lookup(75);
		write_filled(start.accept(70, None), 70);
		drop(start);
		assert_eq!(drain_groups(&mut past), [70], "late {late}");
	}
}

/// An ordered read beside an overlapping live join with no `max` waits on a history range's
/// lookup, and hands out the group it answers, which that join alone would long have given up:
/// the lookup may answer with any group from its floor, so none of them goes stale for the
/// join's budget first, nor on the poll the answer lands.
#[test]
fn a_pending_lookup_keeps_its_group_from_an_overlapping_live_join() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	write_group(&producer, 10);
	write_group(&producer, 11);
	let edge = Range::from(Start::live(Some(Duration::from_millis(1))));
	let history = Range::from(Start::Time(5)).with_end(7);
	let mut ordered = producer
		.subscribe(Subscription::default().with_ranges([edge, history]))
		.ordered();
	let noop = kio::Waiter::noop();
	assert!(ordered.poll_next_group(&noop).is_pending(), "waits on the lookup");
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&noop) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	write_filled(start.accept(5, None), 5);
	drop(start);
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 5));
}

/// Even when the live join already examined the entire range, its lookup can fill a hole.
#[test]
fn unordered_history_beside_a_live_join() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	write_group(&producer, 10);
	write_group(&producer, 11);
	let edge = Range::from(Start::live(None));
	let history = Range::from(Start::Time(5)).with_end(7);
	let mut reader = producer.subscribe(Subscription::default().with_ranges([edge, history]));
	let noop = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut reader), [11, 10]);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&noop) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	write_filled(start.accept(5, None), 5);
	drop(start);
	assert!(matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 5));
	assert_eq!(reader.resolved_range(1).unwrap().start, 5);
	assert!(reader.poll_recv_group(&noop).is_pending());
}

/// The pending lookup protects 2 as a possible start. Once 5 answers, only the live
/// join covers 2, and its zero budget skips it on the very same read.
#[test]
fn unordered_history_uses_the_answered_budget() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	write_group(&producer, 2);
	write_group(&producer, 11);
	let history = Range::from(Start::Time(5)).with_end(7);
	let mut subscription = session()
		.with_ranges([Range::from(Start::LATEST), history])
		.ordered(Order::Ascending);
	subscription.placed = [(0, 0)].into();
	let mut reader = producer.subscribe(subscription);
	let noop = kio::Waiter::noop();
	reader.poll_place_anchors(&noop);
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&noop) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.start().group, 5);
	write_filled(start.accept(5, None), 5);
	drop(start);
	assert!(matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 5));
}

/// A time start on a track's own publisher holding no group yet asks its handler from 0
/// rather than wait for a live group, while a received copy, whose upstream places the
/// time, keeps waiting on it.
#[test]
fn a_time_start_on_an_empty_track_asks_its_handler() {
	for received in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		if received {
			producer.received();
			producer.anchored();
		}
		let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(5)).with_end(5)]));
		let waiter = kio::Waiter::noop();
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
		let fill = dynamic.poll_requested_fill(&waiter);
		if received {
			assert!(fill.is_pending(), "a copy waits on its upstream");
			continue;
		}
		let Poll::Ready(Ok(Some(start))) = fill else {
			panic!("the time start asks for its group");
		};
		assert_eq!((start.start(), start.floor(), start.end()), (Position::group(5), 0, 6));
		write_filled(start.accept(4, None), 4);
		drop(start);
		assert_eq!(drain_groups(&mut subscriber), [4], "the group containing the time");
	}
}

/// A live group placing an empty track's time start before its lookup answers places it as
/// with no handler, open or not, and the lookup is no longer wanted.
#[test]
fn a_live_group_places_an_empty_tracks_time_start_first() {
	// Finished below the time, open with a frame below it, and open starting at it.
	for (key, finished) in [(4, true), (4, false), (5, false)] {
		let waiter = kio::Waiter::noop();
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(5)).with_end(5)]));
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
		let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the time start asks for its group");
		};
		let _open = match finished {
			true => {
				write_group(&producer, key);
				None
			}
			false => {
				let mut group = producer.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
					.unwrap();
				Some(group)
			}
		};
		assert_eq!(drain_groups(&mut subscriber), [key], "key {key}, finished {finished}");
		assert_eq!(start.wanted(), None, "the live group answered it");
	}
}

#[test]
fn a_time_start_on_an_empty_finished_track_needs_no_answer() {
	let producer = track_producer("test", Info::timed());
	let _dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(5))]));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let _finished = producer.finish().unwrap();
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(subscriber.resolved_range(0).unwrap().start, 5);
}

/// A live group may land after the lookup checked the cache but before the read parks.
#[test]
fn a_live_group_wakes_a_time_start_before_the_read_parks() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(5)).with_end(5)]));
	let Inner::Plain(cursor) = &mut subscriber.inner else {
		unreachable!()
	};
	let (woken, waiter) = Flag::waiter();
	cursor.look_up(&waiter);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the time start asks for its group");
	};
	woken.take();
	write_group(&producer, 4);
	assert!(woken.take());
	assert_eq!(drain_groups(&mut subscriber), [4]);
	assert_eq!(fill.wanted(), None);
}

/// A handler answering an empty track's time start with a group below the time, still open,
/// places the start only once that group's frames or End say where it ends: one ending whole
/// before the time starts the reader at its End, never at the group.
#[test]
fn an_open_group_answering_an_empty_tracks_time_start_waits_for_its_end() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(1700))]));
	let start = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "its end is unknown");
	assert_eq!(start(&mut subscriber), None);
	group.finish_at(1400).unwrap();
	drop(fill);
	assert_eq!(
		drain_groups(&mut subscriber),
		Vec::<u64>::new(),
		"the time lies past it"
	);
	assert_eq!(start(&mut subscriber), Some(1400));
}

/// Closing before the reader polls must not discard the lookup's answer in a pause.
#[test]
fn a_time_start_keeps_its_answer_when_the_producer_closes_before_the_next_poll() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range::from(Start::Time(1700))]));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(1400).unwrap();
	drop(fill);
	drop(producer.finish().unwrap());
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(subscriber.resolved_range(0).unwrap().start, 1400);
}

/// A handler that can tell which group holds a time, as from an index, answers a time
/// start with a group starting below it, down to the floor: the reader starts there and
/// asks the keys after it as misses. Below the floor is outside the fill, since the
/// cache holds a newer group at or before the time there.
#[test]
fn a_time_start_is_answered_by_the_group_below_it() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(7),
				end: Some(8),
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	producer.start_at(10).unwrap();
	write_group(&producer, 10);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 0));
	write_filled(start.accept(4, None), 4);
	assert!(start.accept(7, None).unwrap().is_none(), "the start is answered");
	assert_eq!(start.wanted(), None);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	let mut asked = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		asked.push((fill.start().group, fill.end()));
		// The index says 5 through 7 hold none, as the answer did.
		fill.drop_groups(5..8);
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(asked, [(5, 9)]);
	assert_eq!(read, [4, 8]);

	// Past a group held below the time, the floor is past it too.
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(7),
		..Default::default()
	}]));
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 5));
	assert!(matches!(start.accept(4, None), Err(Error::InvalidRange)));
	write_filled(start.accept(6, None), 6);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), [6]);

	// The group the floor was past evicted while the start was out, a drop still starts the
	// reader there, the group holding the time, which it asks back as a miss rather than
	// starting wherever the groups still held say.
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(7),
		..Default::default()
	}]));
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(start.floor(), 5);
	evict(&producer, 4);
	// The index says 4 holds the time, below the floor: nothing from 5 does.
	start.drop_groups(5..8);
	drop(start);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the start's group is a miss");
	};
	assert_eq!((fill.start().group, fill.floor()), (4, 4), "a miss, not the time again");
	write_filled(fill.accept(4, None), 4);
	fill.drop_groups(5..8);
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [4]);
}

/// A time in the pause past an evicted whole group starts where it would with that group
/// cached: the handler answers with the group, the reader waits for it to end, and its End
/// places the time past it, so the group is never read, even once the cache let the answer
/// go before the reader took it.
#[test]
fn a_looked_up_group_ending_before_the_time_starts_past_it() {
	for (cached, evicted) in [(true, false), (false, false), (false, true)] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let append = |start: u64, end: u64| {
			let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
				.unwrap();
			drop(group.finish_at(end).unwrap());
		};
		append(0, 400);
		append(1000, 1400);
		append(3000, 3400);
		if !cached {
			evict(&producer, 1000);
		}
		let mut subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(1700),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		let waiter = kio::Waiter::noop();
		if !cached {
			assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
			let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
				panic!("the time start asks for its group");
			};
			// From 0's End, where a group may start.
			assert_eq!((start.start().group, start.floor()), (1700, 400));
			let mut group = start.accept(1000, None).unwrap().expect("a fresh group");
			group
				.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
				.unwrap();
			assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "waits for its End");
			drop(group.finish_at(1400).unwrap());
			drop(start);
			if evicted {
				evict(&producer, 1000);
			}
		}
		assert_eq!(
			drain_groups(&mut subscriber),
			[3000],
			"cached: {cached}, evicted: {evicted}"
		);
		assert_eq!(
			subscriber.resolved_range(0).map(|resolved| resolved.start),
			Some(1400),
			"cached: {cached}, evicted: {evicted}"
		);
	}
}

/// A looked-up group aborting before it reaches the time proves nothing of where it ends, so
/// the read fails rather than start at it: a refill may yet show it ended before the time.
#[test]
fn a_looked_up_group_aborting_before_the_time_fails_the_read() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 400), (1000, 1400), (3000, 3400)] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1700),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = start.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(start);
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "waits for its End");
	group.handle().abort(Error::Timeout).unwrap();
	assert!(
		matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Err(Error::Timeout))),
		"not group 1000, which may end before the time"
	);
}

/// A looked-up group still open is read once it holds a frame past the time, which puts its
/// End past the time too: a handler streaming the group from storage need not finish it first.
#[test]
fn a_looked_up_group_with_a_frame_past_the_time_is_read_before_it_ends() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	for (time, read) in [(1000, Vec::<u64>::new()), (1300, Vec::new()), (1350, vec![1000, 3000])] {
		group
			.write_frame(Frame::new(Timestamp::from_millis(time).unwrap(), &b"x"[..]))
			.unwrap();
		let mut drained = drain_groups(&mut subscriber);
		drained.sort();
		assert_eq!(drained, read, "a frame at {time}");
	}
	assert_eq!(subscriber.resolved_range(0).map(|resolved| resolved.start), Some(1000));
	drop(group.finish_at(1400).unwrap());
}

/// A looked-up group whose frames before the time outgrow the group's retained tail sheds
/// its head before the reader may take it. With its handler gone, nothing can serve that
/// head again, so the read fails with an error rather than waiting or delivering short.
#[test]
fn a_looked_up_group_shedding_its_head_before_the_time_fails_the_read() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	drop(dynamic);
	// Past the retained tail, all at or before the time.
	let chunk = bytes::Bytes::from(vec![0u8; 1 << 20]);
	let chunks = group::MAX_CACHE_BYTES / chunk.len() as u64 + 2;
	for _ in 0..chunks {
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), chunk.clone()))
			.unwrap();
	}
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "still waiting");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1350).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	let mut reads = BTreeMap::new();
	while let Poll::Ready(Ok(Some(mut read))) = subscriber.poll_recv_group(&waiter) {
		let first = read.read_frame().now_or_never().expect("never waits");
		reads.insert(read.start, first.is_ok());
	}
	assert_eq!(
		reads,
		BTreeMap::from([(1000, false), (3000, true)]),
		"1000's shed head fails"
	);
}

/// A time past a held group's End, where the cache let the next group go, is looked up from
/// that End itself: a group may start there, and its own span places the time, so ordinary
/// fill never delivers it whole when it ends before the time.
#[test]
fn a_time_past_a_held_groups_end_looks_up_a_group_starting_there() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 1000), (1000, 1400), (3000, 3400)] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1700),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!(
		(fill.start().group, fill.floor()),
		(1700, 1000),
		"looked up from the End"
	);
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), [3000]);
	assert_eq!(subscriber.resolved_range(0).map(|resolved| resolved.start), Some(1400));
}

/// A lookup no group answers from its floor places the time by the span of the group the
/// floor is past: it waits for that group to reach the time, and keeps its End once the cache
/// lets it go.
#[test]
fn a_dropped_lookup_places_the_time_by_the_group_below_its_floor() {
	for evicted in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		let mut open = producer.create_empty(group::Info { start: 1000 }).unwrap();
		open.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		let mut later = producer.create_empty(group::Info { start: 3000 }).unwrap();
		later
			.write_frame(Frame::new(Timestamp::from_millis(3000).unwrap(), &b"x"[..]))
			.unwrap();
		drop(later.finish_at(3400).unwrap());
		let mut subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(1700),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the time start asks for its group");
		};
		assert_eq!((fill.start().group, fill.floor()), (1700, 1001));
		fill.drop_groups(fill.floor()..fill.end());
		drop(fill);
		assert_eq!(
			drain_groups(&mut subscriber),
			Vec::<u64>::new(),
			"1000 may yet end before 1700"
		);
		drop(open.finish_at(1400).unwrap());
		if evicted {
			evict(&producer, 1000);
		}
		assert_eq!(drain_groups(&mut subscriber), [3000], "evicted: {evicted}");
		assert_eq!(
			subscriber.resolved_range(0).map(|resolved| resolved.start),
			Some(1400),
			"evicted: {evicted}"
		);
	}
}

/// A lookup whose group turns out never to exist asks for its time again rather than fail the
/// read, and starts wherever the second answer says.
#[test]
fn a_lookup_asks_again_once_its_group_is_retracted() {
	for (lower, start, read) in [(false, 1700, vec![3000]), (true, 500, vec![500, 3000])] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		framed_at(&producer, 3000).finish().unwrap();
		let mut subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(1700),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		let waiter = kio::Waiter::noop();
		let ask = |subscriber: &mut Subscriber| {
			assert_eq!(drain_groups(subscriber), Vec::<u64>::new());
			let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
				panic!("the time start asks for its group");
			};
			assert_eq!((fill.start().group, fill.floor()), (1700, 0));
			fill
		};
		let fill = ask(&mut subscriber);
		let open = fill.accept(1000, None).unwrap().expect("a fresh group");
		drop(fill);
		assert_eq!(
			drain_groups(&mut subscriber),
			Vec::<u64>::new(),
			"1000 may end before 1700"
		);
		open.skip();

		let fill = ask(&mut subscriber);
		match lower {
			true => {
				let mut group = fill.accept(500, None).unwrap().expect("a fresh group");
				let frame = Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]);
				group.write_frame(frame).unwrap();
				drop(group.finish_at(1800).unwrap());
			}
			false => fill.drop_groups(fill.floor()..fill.end()),
		}
		drop(fill);
		assert_eq!(drain_groups(&mut subscriber), read, "lower: {lower}");
		assert_eq!(
			subscriber.resolved_range(0).map(|resolved| resolved.start),
			Some(start),
			"lower: {lower}"
		);
	}
}

/// A group its upstream named for a time while open no longer places it once it ends short of the
/// time: the range starts past its span, as a fresh answer would say.
#[test]
fn an_answered_group_that_ended_short_places_no_time() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let open = framed_at(&producer, 1000);
	producer.time_starts([(1700, Some(1000))]);
	let from = || {
		producer
			.subscribe(replay().with_ranges([Range::from(Start::Time(1700))]))
			.resolved_range(0)
			.map(|resolved| resolved.start)
	};
	assert_eq!(from(), Some(1000), "1000 contains the time while open");
	drop(open.finish_at(1400).unwrap());
	assert_eq!(from(), Some(1400), "1000 ended before the time");
}

/// A copy whose upstream names its newest group, then gives it up, waits for nothing to show it:
/// its readers take what it holds.
#[test]
fn an_answered_edge_given_up_shows_the_cache() {
	type GiveUp = fn(&Producer);
	let ways: [GiveUp; 4] = [
		|producer| drop(producer.skip_received(2..3)),
		|producer| producer.drop_received(2..3, Vec::new()),
		|producer| drop(producer.give_up(2..3, Hole::Drop)),
		|producer| drop(producer.give_up(2..3, Hole::superseded())),
	];
	for give_up in ways {
		let mut producer = track_producer("test", None);
		producer.received();
		framed(&producer, 0, 1).finish().unwrap();
		producer.set_idle();
		producer.set_live(Some(Position::group(2)), Some(false), None).unwrap();
		let mut reader = producer.subscribe(Subscription::default().with_range(0..).with_max(None));
		assert_eq!(read_now(&mut reader, false), None, "2 is still to come");
		give_up(&producer);
		assert_eq!(read_now(&mut reader, false), Some(Some(0)));
	}
}

/// A history handler pacing on its readers (see [`group::Producer::poll_ready`]) writes the
/// group a lookup waits on: the lookup reads it, so neither waits on the other.
#[test]
fn a_looked_up_group_is_read_while_its_writer_paces_on_readers() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for start in [0, 1000, 3000] {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(start + 400).unwrap());
	}
	evict(&producer, 1000);
	let mut subscriber = producer.subscribe(
		replay()
			.with_ranges([Range {
				start: crate::track::Start::Time(1300),
				end: None,
				..Default::default()
			}])
			.ordered(Order::Ascending),
	);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	let mut group = fill.accept(1000, None).unwrap().expect("a fresh group");
	drop(fill);
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new(), "waits on 1000");
	for time in [1000, 1350] {
		let info = frame::Info {
			size: 1,
			timestamp: Timestamp::from_millis(time).unwrap(),
		};
		assert!(
			group.poll_ready(&waiter, &info).is_ready(),
			"a reader holds it at {time}"
		);
		group.write_frame(Frame::new(info.timestamp, &b"x"[..])).unwrap();
	}
	let mut drained = drain_groups(&mut subscriber);
	drained.sort();
	assert_eq!(drained, [1000, 3000]);
	drop(group.finish_at(1400).unwrap());
}

/// Two readers look up the same time in a pause: the second handler's accept finds the group
/// the first created already cached, and the cache lets it go before the second reader takes
/// the answer. The answer still holds the group, so its End places that reader past it too.
#[test]
fn a_cached_lookup_answer_keeps_its_end_once_evicted() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for (start, end) in [(0, 400), (3000, 3400)] {
		let mut group = producer.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		drop(group.finish_at(end).unwrap());
	}
	let from = replay()
		.with_ranges([Range {
			start: crate::track::Start::Time(1700),
			end: None,
			..Default::default()
		}])
		.ordered(Order::Ascending);
	let mut first = producer.subscribe(from.clone());
	let mut second = producer.subscribe(from);
	assert_eq!(drain_groups(&mut first), Vec::<u64>::new());
	assert_eq!(drain_groups(&mut second), Vec::<u64>::new());
	let waiter = kio::Waiter::noop();
	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	assert_eq!(fills.len(), 2, "each reader looks its time up");
	let mut group = fills[0].accept(1000, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	drop(group.finish_at(1400).unwrap());
	assert!(fills[1].accept(1000, None).unwrap().is_none(), "already cached");
	drop(fills);
	assert_eq!(drain_groups(&mut first), [3000]);
	evict(&producer, 1000);
	assert_eq!(drain_groups(&mut second), [3000]);
	assert_eq!(second.resolved_range(0).map(|resolved| resolved.start), Some(1400));
}

/// A time start just past a held group asks only the time's own key, from a floor at the
/// time itself: still a time start, which a drop starts at the held group below.
#[test]
fn a_time_start_just_past_a_held_group_drops_to_it() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let dynamic = producer.requests();
		write_group(&producer, 4);
		write_group(&producer, 10);
		let subscriber = producer.subscribe(
			replay()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.ordered(Order::Ascending),
		);
		let waiter = kio::Waiter::noop();
		let (mut arrival, mut keyed) = match ordered {
			true => (None, Some(subscriber.ordered())),
			false => (Some(subscriber), None),
		};
		let mut read = || match (&mut arrival, &mut keyed) {
			(Some(subscriber), _) => drain_groups(subscriber),
			(_, Some(ordered)) => drain_ordered(ordered),
			_ => unreachable!("one reader"),
		};
		assert_eq!(read(), Vec::<u64>::new());
		let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
			panic!("the time start asks for its group");
		};
		assert_eq!(
			(start.start().group, start.floor(), start.is_time_start()),
			(5, 5, true)
		);
		start.drop_groups(5..6);
		drop(start);
		let mut got = read();
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			assert!(!fill.is_time_start(), "a miss");
			fill.drop_groups(fill.start().group..fill.end());
			drop(fill);
			got.extend(read());
		}
		assert_eq!(got, [4, 10], "ordered {ordered}");
	}
}

/// A handler refusing a time start fails its reader with that refusal, rather than
/// starting where the groups held happen to say, until its ranges change, which asks again.
#[test]
fn a_refused_time_start_fails_its_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in 5..9 {
		evict(&producer, key);
	}
	let since = replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: None,
		..Default::default()
	}]);
	let mut subscriber = producer.subscribe(since);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (7, 5));
	start.refuse_groups(7..8, Error::Timeout);
	drop(start);
	for _ in 0..2 {
		assert!(
			matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Err(Error::Timeout))),
			"not group 4, which the cache holds below the time"
		);
	}

	subscriber
		.update(replay().with_ranges([Range {
			start: crate::track::Start::Time(6),
			end: None,
			..Default::default()
		}]))
		.unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start asks again");
	};
	write_filled(start.accept(6, None), 6);
	drop(start);
	// In arrival order: 9 was cached before the fill brought 6.
	assert_eq!(drain_groups(&mut subscriber), [9, 6]);
}

/// A time end walking the history a handler serves takes no group the live feed
/// delivered and the cache evicted as gone: the history still holds it, and it may start
/// inside the end, so the end settles on what the history answers.
#[test]
fn a_time_end_walks_evicted_arrivals_through_the_history() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	for key in 0..10 {
		write_group(&producer, key);
	}
	for key in [0, 1, 2, 3, 5, 6, 7, 8] {
		evict(&producer, key);
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(5),
		end: Some(6),
		..Default::default()
	}]));
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), Vec::<u64>::new());
	let Poll::Ready(Ok(Some(start))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the time start in the evicted gap asks for its group");
	};
	assert_eq!((start.start().group, start.floor()), (5, 5));
	write_filled(start.accept(5, None), 5);
	drop(start);
	let mut read = drain_groups(&mut subscriber);
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		while let Some(key) = fill.wanted() {
			write_filled(fill.accept(key, None), key);
		}
		drop(fill);
		read.extend(drain_groups(&mut subscriber));
	}
	assert_eq!(read, [5, 6], "groups 7 and 8 start past the end");
}
