//! Where time starts and ends fall among the groups held, received, and given up.

use super::*;

/// The runs of a range outside every whole group's span: a span that reaches past the
/// range's end leaves nothing of it, rather than a range read backwards.
#[test]
fn outside_spans_stops_at_a_span_past_the_range() {
	let producer = Producer::new(Arc::new(broadcast::Info::default()), "test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 10 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"x".as_slice()))
		.unwrap();
	group.finish_at(20).unwrap();
	let state = producer.state.read();
	assert_eq!(state.outside_spans(15..16), Vec::<ops::Range<u64>>::new());
	assert_eq!(state.outside_spans(0..25), vec![0..11, 20..25]);
}

proptest::proptest! {
	/// The times a track reports unplaced are only those its `containing` can't place, but
	/// for the ones a copy's reported time starts place, after each step: through groups
	/// arriving and leaving, and every way keys are given up. A time it leaves out lies
	/// between two held groups, which the window tries each time. A reported start places its
	/// time until the group it names is skipped, and one naming none at or before it for good.
	#[test]
	fn unplaced_holds_only_what_containing_cant_place(
		ops in proptest::collection::vec((0u8..6, 0u64..40, 1u64..8), 0..24),
		wire: bool,
		starts in proptest::collection::vec((0u64..48, proptest::option::of(0u64..48)), 0..3),
	) {
		let producer = track_producer("test", Info::default());
		if wire {
			producer.received();
			producer.anchored();
			producer.time_starts(starts.iter().copied());
		}
		// Answered under the widest budget, every reported start places its time.
		// The lowest group named for each, and whether an answer says none is at or before it.
		let mut reported: BTreeMap<u64, (Option<u64>, bool)> = BTreeMap::new();
		for &(time, start) in &starts {
			let (lowest, none) = reported.entry(time).or_default();
			let placed = start.filter(|start| *start <= time);
			*none |= placed.is_none();
			*lowest = (*lowest).into_iter().chain(placed).min();
		}
		let check = |producer: &Producer, reported: &BTreeMap<u64, (Option<u64>, bool)>| -> std::result::Result<(), proptest::test_runner::TestCaseError> {
			let state = producer.state.read();
			let unplaced = state.unplaced().expect("a track always tells");
			let held = |range: ops::Range<u64>| state.data.lookup.range(range).next().is_some();
			for time in (0..64).chain([u64::MAX - 1, u64::MAX]) {
				let inside = unplaced.runs.iter().any(|run| run.contains(&time));
				let unknown = state.containing(time, Duration::MAX) == Containing::Unknown;
				if wire && reported.contains_key(&time) {
					proptest::prop_assert!(!unknown, "a reported start places {}", time);
				} else if inside {
					proptest::prop_assert!(unknown, "{} is unplaced but placed", time);
				} else if unknown {
					let between = held(0..time) && time.checked_add(1).is_some_and(|next| held(next..u64::MAX));
					proptest::prop_assert!(wire && between, "{} is left out", time);
				}
			}
			Ok(())
		};
		check(&producer, &reported)?;
		for (op, start, len) in ops {
			let groups = start..start + len;
			match op {
				0 => producer.drop_groups(groups),
				1 => {
					reported.retain(|_, (start, none)| *none || start.is_none_or(|start| !groups.contains(&start)));
					producer.skip_groups(groups);
				}
				2 => drop(producer.create_empty(group::Info { start })),
				3 => producer.modify().unwrap().forget_drops(groups),
				// Evict the first group held from `start`, as expiry does.
				4 => {
					let held = producer.state.read().data.lookup.range(start..).next().map(|(&key, _)| key);
					if let Some(key) = held {
						producer.modify().unwrap().evict_group(key, group::Abort::Evicted);
					}
				}
				// A group at the last key that can start one, past every time but the last.
				_ => drop(producer.create_empty(group::Info { start: u64::MAX - 1 })),
			}
			check(&producer, &reported)?;
		}
	}

	/// The coalesced drop set answers coverage as a walk of the drop runs would, through
	/// every way a run is given up, split, replaced, or forgotten.
	#[test]
	fn dropped_cover_matches_a_walk_of_the_drops(
		ops in proptest::collection::vec((0u8..6, 0u64..40, 1u64..8), 1..40),
		probes in proptest::collection::vec((0u64..48, 0u64..48), 16),
	) {
		let producer = track_producer("test", Info::default());
		for (op, start, len) in ops {
			let groups = start..start + len;
			match op {
				0 => producer.drop_groups(groups),
				1 => {
					producer.give_up(groups, Hole::superseded());
				}
				2 => producer.skip_groups(groups),
				3 => producer.modify().unwrap().forget_drops(groups),
				_ => {
					let budget = if op == 4 { 500 } else { 2000 };
					producer.give_up(groups, Hole::stale(Duration::from_millis(budget)));
				}
			}
			let state = producer.state.read();
			let mut union = RangeSet::new();
			for (run, _) in state.data.drops.map.iter() {
				union.insert(run.clone());
			}
			for &(start, _) in &probes {
				proptest::prop_assert_eq!(union.get(&start).cloned(), state.data.drops.cover(start));
				proptest::prop_assert_eq!(union.contains(&start), state.data.drops.map.contains_key(&start));
			}
			let mut gone = RangeSet::new();
			for (run, hole) in state.data.drops.map.iter() {
				if hole.stale_budget().is_none() {
					gone.insert(run.clone());
				}
			}
			proptest::prop_assert!(gone.iter().eq(state.data.drops.gone.iter()));
			let mut old = RangeSet::new();
			for (run, hole) in state.data.drops.map.iter() {
				if hole.stale_budget().is_some() {
					old.insert(run.clone());
				}
			}
			proptest::prop_assert!(old.iter().eq(state.data.drops.old.iter()));
			let finals = state.data.drops.map.iter().filter(|(_, hole)| hole.stale_budget().is_none()).count();
			proptest::prop_assert_eq!(finals, state.data.drops.finals);
			let stale = state.data.drops.map.len() - finals;
			let billed = stale as u64 * RUN_OVERHEAD + old.len() as u64 * BORN_OVERHEAD;
			proptest::prop_assert_eq!(state.data.drops.bill.size(), billed);
			for &(start, len) in &probes {
				let keys = start..start + len;
				let walk = |kind: &dyn Fn(&Hole) -> bool| {
					if keys.is_empty() {
						return true;
					}
					let mut at = keys.start;
					for (run, hole) in state.data.drops.map.overlapping(&keys) {
						if !kind(hole) || run.start > at {
							return false;
						}
						at = run.end;
					}
					at >= keys.end
				};
				proptest::prop_assert_eq!(state.dropped_cover(keys.clone()), walk(&|_| true));
				proptest::prop_assert_eq!(
					state.gone_cover(keys.clone()),
					walk(&|hole| hole.stale_budget().is_none())
				);
				for budget in [Duration::from_millis(50), Duration::from_secs(5)] {
					proptest::prop_assert_eq!(
						state.given_up_for(keys.clone(), budget),
						walk(&|hole| hole.stale_budget().is_none_or(|stale| budget <= stale))
					);
				}
				proptest::prop_assert_eq!(state.never_produced(keys.clone()), walk(&|hole| *hole == Hole::Skip));
			}
		}
	}
}

/// A time end between two created groups ends neither read while the track's own
/// publisher may still create a key below it, even once it created a group past it: a
/// relayed read waits the same. Once it skips the keys left, both end (see the next test for
/// an appending publisher, which skips them as it goes).
#[test]
fn a_time_end_between_created_groups_waits_for_the_keys_below_it() {
	let producer = track_producer("test", None);
	// Held, so the publisher may still create a key below its newest group.
	let _requests = producer.requests();
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let bounded = || producer.subscribe(replay().with_ranges([range]));
	let mut ordered = bounded().ordered();
	let mut arrival = bounded();
	let _first = framed(&producer, 1_000, 1).finish().unwrap();
	let noop = kio::Waiter::noop();
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));

	let _past = framed(&producer, 2_000, 1).finish().unwrap();
	assert!(ordered.poll_next_group(&noop).is_pending(), "1001 may still be created");
	assert!(arrival.poll_recv_group(&noop).is_pending(), "1500 may still be created");
	let _between = framed(&producer, 1_500, 1).finish().unwrap();
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_500));
	assert!(ordered.poll_next_group(&noop).is_pending(), "1001 may still be created");

	producer.skip_groups(1_001..1_500);
	producer.skip_groups(1_501..2_000);
	// A live waiter, since the skip settles the fill the reader asked as it polls.
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken))));
	assert!(matches!(ordered.poll_next_group(&waiter), Poll::Ready(Ok(Some(group))) if group.start == 1_500));
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
	assert!(matches!(arrival.poll_recv_group(&noop), Poll::Ready(Ok(None))));
}

/// An appending publisher says it will not go back, so the starts between its groups are
/// skipped and a time end between two of them ends a read in either order at once.
#[test]
fn a_time_end_between_appended_groups_ends_either_read() {
	let producer = track_producer("test", None);
	for key in [1_000, 2_000] {
		let mut group = producer.append_empty(crate::Timestamp::unscaled(key)).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(key), &b"x"[..]))
			.unwrap();
		group.finish().unwrap();
	}
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let bounded = || producer.subscribe(replay().with_ranges([range]));
	let want = vec![(1_000, vec![0])];
	let mut arrival = bounded();
	assert_eq!(read_groups(|waiter| arrival.poll_recv_group(waiter)), want);
	assert!(matches!(
		arrival.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	let mut ordered = bounded().ordered();
	assert_eq!(read_groups(|waiter| ordered.poll_next_group(waiter)), want);
	assert!(matches!(
		ordered.poll_next_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A received copy places and ends an ordered read between two groups only on what its feed
/// proves: a hole it may still land waits, and the starts between skipped, as a
/// SUBSCRIBE_SKIP says, place its start at the lower group and end it.
#[cfg(feature = "async")]
#[test]
fn a_time_end_between_received_groups_ends_only_once_proven() {
	let producer = received_producer(None);
	producer.anchored();
	let _groups: Vec<_> = [1_000, 2_000]
		.into_iter()
		.map(|key| framed(&producer, key, 1).finish().unwrap())
		.collect();
	let range = Range {
		start: crate::track::Start::Time(1_500),
		end: Some(1_999),
		..Default::default()
	};
	let mut ordered = producer.subscribe(replay().with_ranges([range])).ordered();
	let noop = kio::Waiter::noop();
	assert!(
		ordered.poll_next_group(&noop).is_pending(),
		"the feed may still land 1500"
	);
	producer.skip_groups(1_001..2_000);
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(Some(group))) if group.start == 1_000));
	assert!(matches!(ordered.poll_next_group(&noop), Poll::Ready(Ok(None))));
}

/// A start past the live edge is a time, which the newest group contains until a later
/// one starts: the cursor reads that group, then each one after it.
#[test]
#[cfg(feature = "async")]
fn a_start_past_the_live_edge_reads_the_group_containing_it() {
	let producer = track_producer("test", Info::timed());
	for key in [0, 1000, 2000] {
		write_group(&producer, key);
	}

	let resumed = Subscription::default()
		.with_start(7000)
		.with_max(Duration::from_secs(10));
	let mut subscriber = producer.subscribe(resumed);
	assert_eq!(drain(&mut subscriber), vec![2000]);
	for key in [3000, 4000] {
		write_group(&producer, key);
	}
	assert_eq!(drain(&mut subscriber), vec![4000, 3000]);
}

/// A lite-07 copy holds only part of the track, so it places a time start only once it
/// knows which group contains it: one starting there, one before it once the keys between
/// are skipped, or where its publisher reported starting the range asked from that time. A
/// later group arriving says nothing of one between. Meanwhile the reader reads the groups
/// from the time, and the demand asks its upstream to place each time still waiting.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_a_time_start_once_it_knows() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let placed = |subscriber: &mut Subscriber| {
		subscriber
			.resolved_range(0)
			.map(|resolved| (resolved.start, resolved.floored))
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	// A group between 1000 and the time may still arrive.
	let mut later = producer.subscribe(from(1500));
	let mut answered = producer.subscribe(from(1700));
	let mut skipped = producer.subscribe(from(1800));
	let mut before = producer.subscribe(from(500));
	let mut at = producer.subscribe(from(1000));
	assert_eq!(placed(&mut at), Some((1000, true)), "a group starts there");
	for subscriber in [&mut later, &mut answered, &mut skipped, &mut before] {
		assert_eq!(placed(subscriber), None);
	}
	assert_eq!(drain(&mut before), vec![1000], "reads from the time meanwhile");
	assert_eq!(drain(&mut later), Vec::<u64>::new());
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	assert_eq!(asks(&producer), [500, 1500, 1700, 1800]);

	// The publisher started the range asked from 1700 at 1000, and the one from 500 at 1000
	// too, past it: nothing at or before 500 is served.
	producer.time_starts([(1700, Some(1000)), (500, Some(1000))]);
	assert_eq!(placed(&mut answered), Some((1000, true)));
	assert_eq!(placed(&mut before), Some((1000, true)), "where its range started");
	assert_eq!(placed(&mut later), None);
	assert_eq!(asks(&producer), [1500, 1800]);

	// Skipped keys between say nothing arrives there.
	producer.skip_groups(1001..1801);
	assert_eq!(placed(&mut skipped), Some((1000, true)));
	assert_eq!(placed(&mut later), Some((1000, true)));
	assert_eq!(asks(&producer), Vec::<u64>::new());

	// A group past the time says nothing of one between.
	let mut past = producer.subscribe(from(2500));
	write_group(&producer, 3000);
	assert_eq!(placed(&mut past), None);
	assert_eq!(asks(&producer), [2500]);
	producer.time_starts([(2500, Some(2000))]);
	assert_eq!(placed(&mut past), Some((2000, true)));
	drop(past);
	assert_eq!(asks(&producer), Vec::<u64>::new());
}

/// Upstream refusing to place a time start fails only the readers waiting on it then, with
/// its error, and they stop asking for it; a reader waiting on it later asks again.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_fails_only_the_readers_waiting_then() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut waiting = [producer.subscribe(from(1500)), producer.subscribe(from(1500))];
	let mut other = producer.subscribe(from(1700));
	for subscriber in waiting.iter_mut().chain([&mut other]) {
		assert!(subscriber.refused().is_none());
	}
	assert_eq!(asks(&producer), [1500, 1700]);

	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	assert_eq!(asks(&producer), [1700], "its readers stop asking at once");
	for subscriber in &mut waiting {
		assert!(
			matches!(subscriber.refused(), Some(Error::Stream(StreamError::NotFound))),
			"fails with its error"
		);
	}
	assert!(other.refused().is_none(), "another time still waits");

	let mut later = producer.subscribe(from(1500));
	assert!(later.refused().is_none(), "a later reader waits");
	assert_eq!(asks(&producer), [1500, 1700], "and asks again");
	drop(waiting);
	assert_eq!(
		asks(&producer),
		[1500, 1700],
		"the failed readers leaving takes no other ask"
	);
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(matches!(later.refused(), Some(Error::Stream(StreamError::Cancel))));
	assert_eq!(asks(&producer), [1700]);
	drop(later);
	assert_eq!(asks(&producer), [1700]);
}

/// Each refusal of a time start fails its own readers with its own error: a reader the
/// first failed reads that error even after a later refusal of the same time fails another
/// reader, and each leaving takes only its own count.
#[test]
#[cfg(feature = "async")]
fn a_second_refusal_of_a_time_start_keeps_the_first_ones_error() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let asks = |producer: &Producer| -> Vec<u64> {
		let asks = producer.subscription().map(|aggregate| aggregate.asks);
		asks.unwrap_or_default()
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut first = producer.subscribe(from(1500));
	assert!(first.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	// `first` reads its refusal only after the second.
	let mut second = producer.subscribe(from(1500));
	assert!(second.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(
		matches!(first.refused(), Some(Error::Stream(StreamError::NotFound))),
		"keeps its own error"
	);
	assert!(matches!(second.refused(), Some(Error::Stream(StreamError::Cancel))));

	let mut third = producer.subscribe(from(1500));
	assert_eq!(asks(&producer), [1500]);
	drop(second);
	drop(first);
	assert_eq!(asks(&producer), [1500], "the failed readers leaving takes no other ask");
	assert!(third.refused().is_none());
	drop(third);
	assert_eq!(asks(&producer), Vec::<u64>::new());
}

/// A copy whose keys past a group are given up places a time start inside that group once a
/// later frame passes the time or the group ends, which changes only the group: the start,
/// an arrival read, and an ordered read parked on it all wake then and take the group.
#[test]
#[cfg(feature = "async")]
fn a_frame_or_end_placing_a_time_start_wakes_its_reads() {
	enum Place {
		Frame,
		Finish,
		FinishAt,
	}
	for place in [Place::Frame, Place::Finish, Place::FinishAt] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		producer.skip_groups(1001..2000);
		let from = || {
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None)
		};
		let mut start = producer.subscribe(from());
		let mut arrival = producer.subscribe(from());
		let mut ordered = producer.subscribe(from()).ordered();
		let flags = [Flag::waiter(), Flag::waiter(), Flag::waiter()];
		assert!(start.poll_start(&flags[0].1).is_pending());
		assert!(arrival.poll_recv_group(&flags[1].1).is_pending());
		assert!(ordered.poll_next_group(&flags[2].1).is_pending());
		for (flag, _) in &flags {
			flag.take();
		}
		// Ending before the time leaves it in the skipped keys past the group, which reads none.
		let (_finished, taken) = match place {
			Place::Frame => {
				group
					.write_frame(Frame::new(Timestamp::from_millis(1600).unwrap(), &b"x"[..]))
					.unwrap();
				(None, Some(1000))
			}
			Place::Finish => (Some(group.finish().unwrap()), Some(1000)),
			Place::FinishAt => (Some(group.finish_at(1001).unwrap()), None),
		};
		for (flag, _) in &flags {
			assert!(flag.take(), "placing the start wakes each read");
		}
		let start_of = |polled: Poll<Result<Option<group::Consumer>>>| match polled {
			Poll::Ready(Ok(Some(group))) => Some(group.start),
			Poll::Pending => None,
			Poll::Ready(other) => panic!("unexpected read: {:?}", other.map(|_| ())),
		};
		assert!(start.poll_start(&flags[0].1).is_ready());
		assert_eq!(start_of(arrival.poll_recv_group(&flags[1].1)), taken);
		assert_eq!(start_of(ordered.poll_next_group(&flags[2].1)), taken);
	}
}

/// A refused time start places its reader's start, so a publisher waiting on that start
/// goes on to the read, which fails with the refusal, finished copy or not.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_places_its_readers_start() {
	for finish in [false, true] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		write_group(&producer, 1000);
		let _finished = finish.then(|| producer.clone().finish().unwrap());
		let mut waiting = producer.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		);
		let waiter = kio::Waiter::noop();
		assert!(waiting.poll_start(&waiter).is_pending(), "finish={finish}");
		producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
		assert!(waiting.poll_start(&waiter).is_ready(), "finish={finish}");
		assert!(
			matches!(
				waiting.poll_recv_group(&waiter),
				Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
			),
			"finish={finish}"
		);
	}
}

/// A reader replacing its ranges asks again for a time start upstream refused, even one it
/// names again before its reads took the refusal.
#[test]
#[cfg(feature = "async")]
fn new_ranges_ask_again_for_a_refused_time_start() {
	let from = |time, end| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end,
				..Default::default()
			}])
			.with_max(None)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut reader = producer.subscribe(from(1500, None));
	assert!(reader.refused().is_none());
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	reader.update(from(1500, Some(5000))).unwrap();
	assert!(reader.refused().is_none(), "the new ranges ask afresh");
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks.unwrap_or_default(), [1500]);
	producer.refuse_time(1500, Error::Stream(StreamError::Cancel));
	assert!(
		matches!(reader.refused(), Some(Error::Stream(StreamError::Cancel))),
		"only a refusal since fails them"
	);
	drop(reader);
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks.unwrap_or_default(), Vec::<u64>::new());
}

/// A time start's refusal wakes the demand's watchers with its lock released, since a
/// watcher may read the demand inline from its wake.
#[test]
#[cfg(feature = "async")]
fn a_refused_time_start_wakes_its_watchers_unlocked() {
	struct Reenter {
		subscriptions: SubscriptionsLock,
		unlocked: std::sync::atomic::AtomicBool,
	}
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			// Re-entering the lock this thread holds would deadlock the test instead of failing it.
			let unlocked = !self.subscriptions.is_held();
			self.unlocked.store(unlocked, std::sync::atomic::Ordering::SeqCst);
		}
	}

	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	let mut waiting = producer.subscribe(
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(1500),
				end: None,
				..Default::default()
			}])
			.with_max(None),
	);
	assert!(waiting.refused().is_none());
	let reenter = Arc::new(Reenter {
		subscriptions: producer.state.read().subscriptions.clone(),
		unlocked: Default::default(),
	});
	let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
	watch_combined(&producer.state, &waiter);
	producer.refuse_time(1500, Error::Stream(StreamError::NotFound));
	assert!(
		reenter.unlocked.load(std::sync::atomic::Ordering::SeqCst),
		"woke under the demand's lock"
	);
}

/// A lite-07 copy holding a whole group places a time inside its span from that group
/// alone, with no successor, since its GROUP_END gave up the starts there. A time past its
/// End waits until the publisher skips the pause up to it, then starts at that End, so at
/// the next group: the whole group never contains it. The End proves the span even once
/// expiry forgets the skip its GROUP_END recorded.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_a_time_from_a_whole_groups_span() {
	let from = |time| {
		Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}])
	};
	let start = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	// As a GROUP_END arrives: the group ends whole at 1400 and the starts inside it are given up.
	let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(1400).unwrap();
	producer.skip_groups(1001..1400);

	let mut inside = producer.subscribe(from(1300));
	let mut paused = producer.subscribe(from(1700));
	assert_eq!(start(&mut inside), Some(1000), "the span proves it");
	assert_eq!(start(&mut paused), None, "a group may still start in 1400..=1700");
	assert_eq!(drain(&mut paused), Vec::<u64>::new(), "reads from the time meanwhile");

	// The publisher's skip proves the pause empty.
	producer.skip_groups(1400..2000);
	assert_eq!(start(&mut paused), Some(1400));
	write_group(&producer, 2000);
	assert_eq!(drain(&mut paused), vec![2000]);
	assert_eq!(drain(&mut inside), vec![2000, 1000]);

	// Expiry forgets the skips while the group stays held: its End alone still proves a time
	// inside the span, with nothing to ask upstream.
	producer.forget_drops(1001..2000);
	let mut later = producer.subscribe(from(1300));
	assert_eq!(start(&mut later), Some(1000), "the End proves it");
	assert_eq!(drain(&mut later), vec![2000, 1000]);
	assert_eq!(
		start(&mut producer.subscribe(from(1700))),
		None,
		"the pause is unproven again"
	);
}

/// A lite-07 copy holding an open group whose successor already arrived places a time past
/// the group's frames only once a frame passes the time or the group ends: its End may yet
/// leave the time in a pause, where its upstream starts at the successor instead.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_waits_for_an_open_group_to_reach_a_time() {
	let start = |producer: &Producer, time| {
		let from = Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}]);
		producer
			.subscribe(from)
			.resolved_range(0)
			.map(|resolved| resolved.start)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut group = producer.create_empty(group::Info { start: 1000 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	// As the successor's Previous Start links it to 1000, while 1000 is still open.
	producer.skip_groups(1001..3000);
	write_group(&producer, 3000);
	assert_eq!(start(&producer, 1000), Some(1000), "its own start");
	assert_eq!(start(&producer, 1700), None, "its End may leave 1700 in a pause");
	let mut ordered = producer
		.subscribe(Subscription::default().with_ranges([Range::from(Start::Time(1700))]))
		.ordered();
	assert_eq!(held_next(&mut ordered), None, "the skip cannot settle the open group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(1800).unwrap(), &b"x"[..]))
		.unwrap();
	assert_eq!(start(&producer, 1700), Some(1000), "a frame past it");
	assert_eq!(held_next(&mut ordered), Some(Ok(1000)));
	assert_eq!(held_next(&mut ordered), Some(Ok(3000)));
	assert_eq!(start(&producer, 1900), None);
	group.finish_at(1900).unwrap();
	assert_eq!(start(&producer, 1950), Some(1900), "past its End");
}

/// A time start an answer places at once, whatever bounds the copy's cache: a time start is
/// history, which no budget judges. An answer past the time starts it there: the time lies in
/// a pause past a whole group, or no group at or before it was left.
#[test]
fn an_answered_time_start_places_whatever_the_budget() {
	let from = Subscription::default().with_ranges([Range {
		start: crate::track::Start::Time(1500),
		end: None,
		..Default::default()
	}]);
	let placed = |subscriber: &mut Subscriber| {
		subscriber
			.resolved_range(0)
			.map(|resolved| (resolved.start, resolved.floored))
	};
	for bound in [None, Some(Duration::from_millis(100))] {
		let producer = match bound {
			Some(bound) => track_producer_capped("test", Info::timed(), bound),
			None => track_producer("test", Info::timed()),
		};
		producer.received();
		producer.anchored();
		write_group(&producer, 2000);
		let mut reader = producer.subscribe(from.clone());
		// The publisher started the range asked from 1500 past it.
		producer.time_starts([(1500, Some(2000))]);
		assert_eq!(placed(&mut reader), Some((2000, true)), "{bound:?}");
	}
}

/// A stale verdict places no time start past a held group: only a publisher skip does.
#[test]
fn a_stale_drop_places_no_time_start_past_a_held_group() {
	let from = Subscription::default().with_ranges([Range {
		start: crate::track::Start::Time(1500),
		end: None,
		..Default::default()
	}]);
	let placed = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	write_group(&producer, 2000);
	producer.skip_groups(1001..1400);
	producer.give_up(1400..1401, Hole::stale(Duration::from_millis(100)));
	producer.skip_groups(1401..2000);
	let mut reader = producer.subscribe(from.clone());
	assert_eq!(placed(&mut reader), None, "a history read may still get 1400");
	producer.skip_groups(1400..1401);
	assert_eq!(placed(&mut producer.subscribe(from)), Some(1000));
}

/// An ordered read of a lite-07 copy hands out no group past a time start still waiting to
/// be placed, since the group containing the time may still land below it: it reads that
/// group first, with no gap, once the publisher's answer and the group arrive.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_for_its_time_start_to_be_placed() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	};
	assert_eq!(next(), None, "2000 waits on the start");
	// A session's tail holds the read at the answered start's group until it lands, and
	// says nothing lies between it and 2000.
	producer.time_starts([(1500, Some(1000))]);
	write_group(&producer, 1000);
	producer.skip_groups(1001..2000);
	assert_eq!(next(), Some(Ok(1000)));
	assert_eq!(next(), Some(Ok(2000)));
}

/// A group held behind a gap whose end is unknown waits while an update's time start may
/// still place at it: neither it nor a gap past it goes out until the start places, then
/// it is handed out if the start lands at it, else passed.
#[test]
#[cfg(feature = "async")]
fn a_held_group_waits_for_a_time_start_that_may_place_at_it() {
	for (placed, gap) in [(2, false), (4, true)] {
		let producer = track_producer("test", Info::timed());
		producer.received();
		producer.anchored();
		let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
		write_group(&producer, 0);
		producer.drop_groups(1..2);
		write_group(&producer, 2);
		assert_eq!(held_next(&mut ordered), Some(Ok(0)));
		assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
		if gap {
			producer.drop_groups(3..4);
		}
		ordered
			.update(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(5),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.unwrap();
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(
			ordered.poll_next_item(&waiter).is_pending(),
			"placed at {placed}: group 2 may contain time 5"
		);
		producer.time_starts([(5, Some(placed))]);
		assert!(
			woken.load(Ordering::SeqCst),
			"placed at {placed}: the answer wakes the read"
		);
		if placed == 2 {
			assert_eq!(held_next(&mut ordered), Some(Ok(2)), "the start landed at it");
		} else {
			assert_eq!(held_next(&mut ordered), None, "the start placed past it");
			producer.skip_groups(3..4);
			write_group(&producer, 4);
			assert_eq!(held_next(&mut ordered), Some(Ok(4)));
		}
	}
}

/// A group held behind a gap fails with a refusal of an update's time start, as every
/// read does until the ranges change, rather than being handed out, and stays held for them.
#[test]
#[cfg(feature = "async")]
fn a_held_group_fails_with_a_time_starts_refusal() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	ordered
		.update(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.unwrap();
	assert!(ordered.inner.refused().is_none(), "counted as an ask");
	producer.refuse_time(5, Error::Stream(StreamError::NotFound));
	assert!(matches!(
		ordered.next_item().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	// Ranges that no longer refuse take it up again.
	ordered.update(Subscription::default().with_max(None)).unwrap();
	assert_eq!(
		held_next(&mut ordered),
		Some(Ok(2)),
		"the held group survives the refusal"
	);
}

/// Cache a finished one-frame group a received copy fetched, which marks no live edge.
#[cfg(feature = "async")]
fn write_fetched(producer: &Producer, key: u64) {
	let handler = producer.requests();
	let _fetching = producer.consume().fetch_group(key, None);
	let fill = handler.requested_fill_group().now_or_never().expect("asked").unwrap();
	let mut group = fill.accept(None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(key), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// A held group whose live join never places ends the read once the track closes: no live
/// group can place it any more, so the read neither hands it out nor waits forever.
#[test]
#[cfg(feature = "async")]
fn a_held_group_ends_the_read_once_the_track_closes_unplaced() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_fetched(&producer, 0);
	producer.drop_groups(1..2);
	write_fetched(&producer, 2);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let join = Range::from(Start::LATEST);
	ordered.update(Subscription::default().with_ranges([join])).unwrap();
	assert_eq!(held_next(&mut ordered), None, "the join may start at group 2");
	drop(producer.finish().unwrap());
	assert!(matches!(ordered.next_item().now_or_never(), Some(Ok(None))));
}

/// A publisher's skip records its group skipped for good, while one given after the copy
/// already ended, such as by eviction, is a no-op, as in JS.
#[test]
fn a_skip_records_its_group_unless_the_copy_already_ended() {
	let producer = untimed_producer();
	framed(&producer, 0, 1).skip();
	assert_eq!(producer.skipped(0..1).iter().cloned().collect::<Vec<_>>(), vec![0..1]);
	assert!(matches!(
		producer.create_empty(group::Info { start: 0 }),
		Err(Error::Skipped)
	));

	let evicted = framed(&producer, 1, 1);
	evicted.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	evicted.skip();
	assert!(producer.skipped(1..2).is_empty());
}

/// Once the track closes, a held group's unplaced live join holds back none of the groups
/// another range covers past it: nothing places the join any more.
#[test]
#[cfg(feature = "async")]
fn a_closed_track_releases_groups_past_a_held_group_its_join_never_placed() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_fetched(&producer, 0);
	producer.drop_groups(1..2);
	write_fetched(&producer, 2);
	producer.skip_groups(3..4);
	write_fetched(&producer, 4);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let join = Range::from(Start::LATEST);
	let four = Range {
		start: Start::Time(4),
		end: None,
		..Default::default()
	};
	ordered
		.update(Subscription::default().with_ranges([join, four]))
		.unwrap();
	// The read registers before it judges, so the close wakes it whenever it lands.
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(
		ordered.poll_next_item(&waiter).is_pending(),
		"the join may start at group 2"
	);
	drop(producer.finish().unwrap());
	assert!(woken.load(Ordering::SeqCst), "the close wakes the read");
	assert_eq!(held_next(&mut ordered), Some(Ok(4)));
}

/// A held group whose only range is a live join fills never placed, on a track dropped
/// unfinished rather than finished, ends the read as the drop did: the join is open-ended, so it
/// reaches past where the drop cut the track (see `TrackState::read_end`), and never ends cleanly.
#[test]
#[cfg(feature = "async")]
fn a_held_group_its_fills_never_placed_ends_the_read_with_a_drop() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range::from(Start::Oldest)])
				.with_max(None),
		)
		.ordered();
	for key in [0, 2, 4] {
		write_fetched(&producer, key);
	}
	producer.drop_groups(1..2);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let join = Range::from(Start::LATEST);
	ordered.update(Subscription::default().with_ranges([join])).unwrap();
	drop(producer);
	assert!(matches!(ordered.next_item().now_or_never(), Some(Err(Error::Dropped))));
	assert!(
		!ordered.inner.record().delivered.contains(4),
		"group 4 stays unread behind group 2"
	);
}

/// A held group whose only range is a live join fills never placed, on a closed track,
/// takes no group buffered past it: fetched groups set no live edge, so the join still names
/// every key. The read ends as the track did, keeping the held group for a widening to read
/// ahead of the later one.
#[test]
#[cfg(feature = "async")]
fn a_closed_track_keeps_a_held_group_its_fills_never_placed() {
	let producer = untimed_producer();
	producer.received();
	producer.anchored();
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range::from(Start::Oldest)])
				.with_max(None),
		)
		.ordered();
	for key in [0, 2, 4] {
		write_fetched(&producer, key);
	}
	producer.drop_groups(1..2);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let join = Range::from(Start::LATEST);
	ordered.update(Subscription::default().with_ranges([join])).unwrap();
	drop(producer.finish().unwrap());
	assert!(matches!(ordered.next_item().now_or_never(), Some(Ok(None))));
	assert!(
		!ordered.inner.record().delivered.contains(4),
		"group 4 stays unread behind group 2"
	);
	ordered
		.update(
			Subscription::default()
				.with_ranges([Range::from(Start::Oldest)])
				.with_max(None),
		)
		.unwrap();
	assert_eq!(items(&mut ordered), ["group 2", "gap 3..4 (not found)", "group 4"]);
}

/// A group an ordered read peeks and parks on, owing a group below it, stays owed to the
/// read: ingest paces on it rather than shedding the front frames the read will take.
#[test]
#[cfg(feature = "async")]
fn a_group_an_ordered_read_parks_before_stays_owed() {
	let producer = received_producer(None);
	let mut ordered = producer
		.subscribe(Subscription::default().with_max(Duration::from_secs(10)))
		.ordered();
	framed(&producer, 0, 1).finish().unwrap();
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	let two = framed(&producer, 2, 2);
	assert_eq!(held_next(&mut ordered), None, "group 1 is owed");
	assert!(
		two.poll_paced(&kio::Waiter::noop(), 0, 1).is_pending(),
		"the read still owes group 2 from its first frame"
	);
}

#[test]
#[cfg(feature = "async")]
fn given_back_group_stays_paced() {
	let producer = received_producer(None);
	let mut reader = producer.subscribe(replay());
	let group = framed(&producer, 0, 2);
	let waiting = reader.recv_group().now_or_never().unwrap().unwrap().unwrap();
	reader.give_back(waiting.start);
	drop(waiting);

	let (wake, waiter) = Flag::waiter();
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());
	assert!(!group.handle().abort_unwanted(Error::Stream(StreamError::Cancel)));
	assert!(group.handle().poll_unwanted(&waiter).is_pending());
	assert_eq!(group.room(0, 1), Some(0));
	let mut again = reader.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert!(matches!(again.read_frame().now_or_never(), Some(Ok(Some(_)))));
	drop(again);
	assert!(wake.take());
	assert!(group.poll_paced(&waiter, 0, 1).is_ready());
}

#[test]
#[cfg(feature = "async")]
fn given_back_group_stays_paced_after_another_reader_leaves() {
	let producer = received_producer(None);
	let mut first = producer.subscribe(replay());
	let mut second = producer.subscribe(replay());
	let mut group = framed(&producer, 0, 1);
	let mut read = first.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert!(matches!(read.read_frame().now_or_never(), Some(Ok(Some(_)))));
	drop(read);
	for _ in 0..2 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
	}
	let waiting = second.recv_group().now_or_never().unwrap().unwrap().unwrap();
	second.give_back(waiting.start);
	drop(waiting);

	let (wake, waiter) = Flag::waiter();
	assert_eq!(group.room(0, 1), Some(0));
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());
	drop(second);
	assert!(wake.take());
	assert!(group.poll_paced(&waiter, 0, 1).is_ready());
}

#[test]
#[cfg(feature = "async")]
fn given_back_group_waits_for_each_returning_reader() {
	let producer = received_producer(None);
	let mut first = producer.subscribe(replay());
	let mut second = producer.subscribe(replay());
	let group = framed(&producer, 0, 2);
	for reader in [&mut first, &mut second] {
		let waiting = reader.recv_group().now_or_never().unwrap().unwrap().unwrap();
		reader.give_back(waiting.start);
	}

	let (wake, waiter) = Flag::waiter();
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());
	drop(first.recv_group().now_or_never().unwrap().unwrap().unwrap());
	assert!(group.poll_paced(&waiter, 0, 1).is_pending());
	wake.take();
	second.set_range(1..);
	assert!(wake.take());
	assert!(group.poll_paced(&waiter, 0, 1).is_ready());
}

/// A group an arrival read skips as stale is owed to no reader that passed it: ingest stops
/// pacing on it rather than waiting for a read that will never come.
#[test]
#[cfg(feature = "async")]
fn a_group_an_arrival_read_skips_as_stale_stops_pacing() {
	let producer = received_producer(Info::timed());
	let mut reader = producer.subscribe(session().with_max(Duration::from_millis(500)));
	let mut zero = producer.create_empty(group::Info { start: 0 }).unwrap();
	for _ in 0..2 {
		zero.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), &b"x"[..]))
			.unwrap();
	}
	// Group 0 reaches as far as group 2000 starts, 1000ms behind the edge.
	write_group(&producer, 2000);
	write_group(&producer, 3000);
	assert!(!drain_groups(&mut reader).contains(&0), "group 0 is stale");
	assert!(
		zero.poll_paced(&kio::Waiter::noop(), 0, 1).is_ready(),
		"nobody is owed group 0"
	);
}

/// An ordered read owed a missing group, with only frameless headers above it, wakes on the
/// first frame that puts the group past its budget in media time, the wall clock held still.
#[test]
#[cfg(feature = "async")]
fn a_successors_first_frame_wakes_an_ordered_read_owed_a_gap() {
	// Group 0 evicted leaves the owed group below the oldest group cached.
	for evicted in [false, true] {
		let producer = received_producer(Info::timed());
		producer.anchored();
		let mut ordered = producer
			.subscribe(Subscription::default().with_max(Duration::from_millis(500)))
			.ordered();
		write_group(&producer, 0);
		assert_eq!(held_next(&mut ordered), Some(Ok(0)));
		if evicted {
			evict(&producer, 0);
		}
		let mut two = producer.create_empty(group::Info { start: 2 }).unwrap();
		let mut three = producer.create_empty(group::Info { start: 3 }).unwrap();
		let woken = Arc::new(AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(ordered.poll_next_item(&waiter).is_pending(), "group 1 is owed");
		// The edge moves to 2000, but group 1 reaches as far as group 3 starts: still in budget.
		three
			.write_frame(Frame::new(Timestamp::from_millis(2000).unwrap(), &b"x"[..]))
			.unwrap();
		assert!(ordered.poll_next_item(&waiter).is_pending(), "group 1 is still owed");
		woken.store(false, Ordering::SeqCst);
		// Group 2 starting at 100 ends group 1 there, 1900ms behind the edge.
		two.write_frame(Frame::new(Timestamp::from_millis(100).unwrap(), &b"x"[..]))
			.unwrap();
		assert!(
			woken.load(Ordering::SeqCst),
			"the first frame wakes the read (evicted: {evicted})"
		);
		// It should report group 1 as an old gap, as JS does: https://github.com/moq-dev/moq/issues/12280.
		assert_eq!(
			held_next(&mut ordered),
			Some(Err(1..2)),
			"the read reports group 1 as old"
		);
		assert_eq!(held_next(&mut ordered), Some(Ok(2)), "the read moves past group 1");
	}
}

/// A later group's start rules out a time start past it for a held group with no end of
/// its own, so the held group is passed rather than holding back a group another range
/// covers.
#[test]
#[cfg(feature = "async")]
fn a_held_groups_successor_rules_out_a_time_start_past_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	write_group(&producer, 2);
	producer.skip_groups(3..4);
	write_group(&producer, 4);
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	let both = Subscription::default()
		.with_ranges([4, 5].map(|time| Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}))
		.with_max(None);
	ordered.update(both).unwrap();
	// Group 4 starts at time 4, so time 5 lies in it or later, never in group 2.
	assert_eq!(held_next(&mut ordered), Some(Ok(4)));
}

/// A group held behind a gap is passed once an update's time start, still waiting, lies
/// at or past where the group is known to end: it falls in a later group.
#[test]
#[cfg(feature = "async")]
fn a_held_group_a_waiting_time_start_lies_past_is_passed() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let mut ordered = producer.subscribe(Subscription::default().with_max(None)).ordered();
	write_group(&producer, 0);
	producer.drop_groups(1..2);
	let mut group = producer.create_empty(group::Info { start: 2 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(3).unwrap();
	assert_eq!(held_next(&mut ordered), Some(Ok(0)));
	assert_eq!(held_next(&mut ordered), Some(Err(1..2)));
	ordered
		.update(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(5),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.unwrap();
	assert_eq!(held_next(&mut ordered), None, "group 2 ends at 3, below time 5");
	producer.skip_groups(3..10);
	write_group(&producer, 10);
	assert_eq!(held_next(&mut ordered), Some(Ok(10)));
}

/// A subscription of one range starting at `time`, held without a max delay.
#[cfg(feature = "async")]
fn from_time(time: u64) -> Subscription {
	Subscription::default()
		.with_ranges([Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}])
		.with_max(None)
}

/// A range its publisher answered with no group to deliver places its time before every
/// group, so an ordered read from it holds no later group back. A time folded into the
/// range keeps waiting, since the range says nothing of it.
#[test]
#[cfg(feature = "async")]
fn an_empty_range_holds_back_no_later_group() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	producer.time_starts([(1000, None)]);
	{
		let state = producer.state.read();
		assert_eq!(state.containing(1000, Duration::MAX), Containing::Before);
		assert_eq!(
			state.containing(1500, Duration::MAX),
			Containing::Unknown,
			"folded into it"
		);
	}
	let read = |time: u64| {
		let mut ordered = producer
			.subscribe(Subscription::default().with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}]))
			.ordered();
		match ordered.next_item().now_or_never() {
			Some(Ok(Some(Item::Group(group)))) => Some(group.start),
			None => None,
			Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
		}
	};
	assert_eq!(read(1000), Some(2000));
	assert_eq!(read(1500), None, "folded into it");
}

/// A local track places a time start at the group containing it even once the cache
/// evicted that group: an older group the cache happens to keep never stands in for it.
#[test]
#[cfg(feature = "async")]
fn a_local_time_start_ignores_an_older_group_kept_past_an_evicted_one() {
	let read = |evicted: &[u64]| -> Vec<u64> {
		let mut producer = track_producer("test", Info::timed());
		for millis in [1000, 2000, 3000] {
			producer
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
		}
		for &key in evicted {
			evict(&producer, key);
		}
		let mut ordered = producer
			.subscribe(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(2500),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.ordered();
		let mut groups = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			if let Item::Group(group) = item {
				groups.push(group.start);
			}
		}
		groups
	};
	assert_eq!(read(&[]), [2000, 3000]);
	assert_eq!(read(&[2000]), [3000], "1000 holds no time past 2000");
	assert_eq!(read(&[1000, 2000]), [3000]);
}

/// A group stays stale once the cache evicts its successor: the evicted one still bounds
/// its reach, rather than the next group the cache happens to keep.
#[test]
#[cfg(feature = "async")]
fn an_evicted_successor_still_bounds_the_reach() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		for key in [0, 1000, 5000, 6000] {
			write_group(&producer, key);
		}
		if evicted {
			evict(&producer, 1000);
		}
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Oldest,
					end: None,
					..Default::default()
				}])
				.with_max(Duration::from_secs(2)),
		);
		drain_groups(&mut subscriber)
	};
	assert!(!read(false).contains(&0), "1000 bounds it: {:?}", read(false));
	assert!(!read(true).contains(&0), "the evicted 1000 bounds it: {:?}", read(true));
}

/// A reader whose runs skip a cached group is bounded by its own successor once the cache
/// evicts it, past an evicted group it does not serve.
#[test]
#[cfg(feature = "async")]
fn an_evicted_successor_past_an_unserved_one_still_bounds_the_reach() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		for key in [0, 1000, 2000, 3000, 4000] {
			write_group(&producer, key);
		}
		if evicted {
			evict(&producer, 1000);
			evict(&producer, 3000);
		}
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([
					Range {
						start: crate::track::Start::Oldest,
						end: Some(0),
						..Default::default()
					},
					Range {
						start: crate::track::Start::Time(3000),
						end: None,
						..Default::default()
					},
				])
				.with_max(Duration::from_millis(500)),
		);
		drain_groups(&mut subscriber)
	};
	assert!(!read(false).contains(&0), "3000 bounds it: {:?}", read(false));
	assert!(!read(true).contains(&0), "the evicted 3000 bounds it: {:?}", read(true));
}

/// An evicted empty group does not hide the stamped group the cache let go of above it, in
/// either eviction order: the index keeps the lowest stamped group in the gap. That holds
/// whether or not the reader's ranges cover the evicted group.
#[test]
#[cfg(feature = "async")]
fn an_evicted_empty_group_keeps_the_start_evicted_above_it() {
	let read = |order: [u64; 2], ends: &[Option<u64>]| {
		let producer = track_producer("test", Info::timed());
		write_group(&producer, 0);
		producer
			.create_empty(group::Info { start: 500 })
			.unwrap()
			.finish()
			.unwrap();
		write_group(&producer, 1000);
		write_group(&producer, 3000);
		for key in order {
			evict(&producer, key);
		}
		let mut subscription = Subscription::default().with_ranges(ends.iter().map(|&end| Range {
			start: Start::live(Some(Duration::from_secs(1))),
			end,
			..Default::default()
		}));
		subscription.placed = [(0, 0), (1, 3000)].into_iter().take(ends.len()).collect();
		drain_groups(&mut producer.subscribe(subscription))
	};
	for order in [[500, 1000], [1000, 500]] {
		for ends in [&[None][..], &[Some(500), None]] {
			let groups = read(order, ends);
			assert_eq!(groups, [3000], "the evicted 1000 bounds group 0 under {ends:?}");
		}
	}
}

/// Joining cache gaps retains the lowest departed stamp in either eviction order.
#[test]
#[cfg(feature = "async")]
fn a_gap_keeps_the_lowest_departed_stamp_in_any_order() {
	let read = |producer: &Producer, max: Duration| {
		let mut subscriber = producer.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Oldest,
					end: None,
					..Default::default()
				}])
				.with_max(max),
		);
		drain_groups(&mut subscriber)
	};
	let empty = |producer: &Producer, key: u64| {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	};

	// 800 leaving joins the gaps containing 500 and 1000.
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	empty(&producer, 500);
	empty(&producer, 800);
	write_group(&producer, 1000);
	write_group(&producer, 3000);
	for key in [500, 1000, 800] {
		evict(&producer, key);
	}
	let merged = read(&producer, Duration::from_secs(1));
	assert!(!merged.contains(&0), "the evicted 1000 still bounds it: {merged:?}");

	// 700 leaving replaces 1000 as the lowest departed stamp.
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	empty(&producer, 500);
	write_group(&producer, 700);
	write_group(&producer, 1000);
	write_group(&producer, 3000);
	for key in [500, 1000, 700] {
		evict(&producer, key);
	}
	let lowered = read(&producer, Duration::from_millis(2200));
	assert!(
		!lowered.contains(&0),
		"the evicted 700 bounds it, not 1000: {lowered:?}"
	);
}

#[test]
fn teardown_keeps_a_departed_stamp_above_two_open_groups() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	let _open = [10, 20].map(|start| {
		let mut group = producer.create_empty(group::Info { start }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		group
	});
	write_group(&producer, 25);
	write_group(&producer, 30);
	evict(&producer, 25);
	producer.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(
		producer.state.read().successor(0, &Servable::ALL, None),
		Some((25, Timestamp::from_millis(25).unwrap()))
	);
}

/// Compare indexed media bounds and reused wall clocks with independent scans across
/// late arrivals, failures, departures, and disjoint windows.
#[test]
fn a_walk_finds_what_a_fresh_search_does() {
	let seed = std::cell::Cell::new(0x9e37_79b9_7f4a_7c15_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	const KEYS: u64 = 24;
	let mut found = 0;
	for round in 0..300 {
		let producer = track_producer("walk", Info::timed());
		let mut gone = BTreeMap::new();
		let mut open = Vec::new();
		for _ in 0..48 {
			let key = next(KEYS);
			match next(6) {
				0..=2 => {
					let Ok(mut group) = producer.create_empty(group::Info { start: key }) else {
						continue;
					};
					gone.remove(&key);
					match next(4) {
						0 => drop(group.finish().unwrap()),
						1 => open.push(group),
						_ => {
							let frame = Frame::new(Timestamp::from_millis(key * 10).unwrap(), &b"x"[..]);
							group.write_frame(frame).unwrap();
							open.push(group);
						}
					}
				}
				3 if producer.state.read().data.lookup.contains_key(&key) => {
					{
						let state = producer.state.read();
						let slot = &state.data.lookup[&key];
						if slot.is_shown()
							&& let Some(stamp) = state.started_at(slot)
						{
							gone.insert(key, stamp);
						}
					}
					evict(&producer, key);
					let state = producer.state.read();
					let mut previous = None;
					gone.retain(|&at, _| {
						let keep = previous.is_none_or(|prev| state.data.lookup.range(prev..at).next().is_some());
						previous = Some(at);
						keep
					});
					drop(state);
					open.retain(|group| group.start != key);
				}
				4 => {
					if let Some(index) = open.iter().position(|group| group.start == key) {
						let _ = open
							.swap_remove(index)
							.handle()
							.abort(Error::Stream(StreamError::Cancel));
					}
				}
				_ => {}
			}
		}
		let servable = Servable {
			end: (next(2) == 0).then(|| KEYS - next(8)),
		};
		let state = producer.state.read();
		let mut walk = Walk::new(&state, &servable);
		let mut key = next(KEYS);
		for step in 0..40 {
			key = match next(4) {
				0 => key.saturating_add(next(6)),
				1 => key.saturating_sub(next(6)),
				2 => next(KEYS + 2),
				_ => key,
			};
			walk.key = key;
			let fresh = state.successor(key, &servable, None);
			found += usize::from(fresh.is_some());
			let held = state.live(key + 1..).find_map(|(&at, slot)| {
				if !slot.succeeds() || !servable.contains(at) {
					return None;
				}
				Some((at, state.started_at(slot)?))
			});
			let departed = gone
				.range(key + 1..)
				.find(|(at, _)| servable.contains(**at))
				.map(|(&at, &stamp)| (at, stamp));
			assert_eq!(
				held.into_iter().chain(departed).min_by_key(|&(at, _)| at),
				fresh,
				"round {round} step {step}: key {key}"
			);
			let arrived = state.arrived_above(key, &servable).map(|(_, arrived)| arrived);
			assert_eq!(walk.arrived(), arrived, "round {round} step {step}: key {key}");
		}
	}
	assert!(found > 1000, "only {found} successors found");
}

/// A live join measures the edge by the newest group, so evicting an older group whose
/// later frames run past it, a copy received from past its first frame and so never checked
/// against its neighbors, moves the start nowhere.
#[test]
#[cfg(feature = "async")]
fn a_join_ignores_an_evicted_older_group_running_past_the_edge() {
	let read = |evicted: bool| {
		let producer = track_producer("test", Info::timed());
		let mut old = producer.create_empty(group::Info { start: 1000 }).unwrap();
		old.start_at(1).unwrap();
		old.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
			.unwrap();
		for millis in [2000, 3000] {
			let mut group = producer.create_empty(group::Info { start: millis }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
				.unwrap();
			group.finish().unwrap();
		}
		// Created, not appended: the producer says the keys between were never produced.
		producer.skip_groups(1001..2000);
		producer.skip_groups(2001..3000);
		old.write_frame(Frame::new(Timestamp::from_millis(10_000).unwrap(), &b"x"[..]))
			.unwrap();
		old.finish().unwrap();
		if evicted {
			evict(&producer, 1000);
		}
		let mut ordered = producer.subscribe(within(Duration::from_millis(500), None)).ordered();
		let mut groups = Vec::new();
		while let Some(Ok(Some(item))) = ordered.next_item().now_or_never() {
			if let Item::Group(group) = item {
				groups.push(group.start);
			}
		}
		groups
	};
	assert_eq!(read(false), [2000, 3000]);
	assert_eq!(read(true), [2000, 3000], "the same start");
}

/// A fetched copy of a departed group keeps its departure, so letting that copy go leaves
/// only the lowest departure in the merged gap.
#[kio::test]
#[cfg(feature = "async")]
async fn evicting_a_refetched_departure_compacts_its_gap() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	for key in [0, 1000, 2000, 3000] {
		write_group(&producer, key);
	}
	evict(&producer, 1000);
	let pending = consumer.fetch_group(1000, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("fetch request is ready")
		.unwrap();
	write_filled(req.accept(Info::timed()), 1000);
	pending.await.unwrap();
	evict(&producer, 2000);
	evict(&producer, 1000);
	let departed: Vec<u64> = producer.state.read().data.eviction.departed.keys().copied().collect();
	assert_eq!(departed, [1000]);
}

/// A range answered empty releases a reader within its budget whatever that reader's own
/// bounds: the range's wire end, or none past it, leaves it no group to wait for. Here the
/// publisher holds only 66, so a reader asking `Time(10)..Time(20)` and `Time(66)..` reads it.
#[test]
#[cfg(feature = "async")]
fn an_empty_bounded_range_holds_back_no_later_range() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 66);
	producer.time_starts([(10, None), (66, Some(66))]);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([
					Range {
						start: crate::track::Start::Time(10),
						end: Some(20),
						..Default::default()
					},
					Range {
						start: crate::track::Start::Time(66),
						end: None,
						..Default::default()
					},
				])
				.with_max(None),
		)
		.ordered();
	match ordered.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => assert_eq!(group.start, 66),
		None => panic!("the empty range holds back 66"),
		Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
	}
}

/// A disjoint drop before an unknown feed's first arrival does not lower its tail floor.
#[test]
#[cfg(feature = "async")]
fn a_drop_does_not_lower_an_unknown_feed_floor() {
	let producer = received_producer(Info::timed());
	write_group(&producer, 4000);
	producer.drop_received(0..3000, Vec::new());
	assert_eq!(producer.state.read().tail_floor(), 4000);
}

/// A new upstream subscription forgets the drops its predecessor made for itself alone:
/// the new one may deliver those groups.
#[test]
#[cfg(feature = "async")]
fn a_new_subscription_forgets_its_predecessors_drops() {
	let producer = received_producer(Info::timed());
	write_group(&producer, 0);
	producer.drop_received(1..3, Vec::new());
	assert!(producer.state.read().data.eviction.lost.holds(1..=2));
	producer.supersede_stale();
	assert!(!producer.state.read().data.eviction.lost.holds(1..=2));
}

/// An answer below the requested time may name a key the subscription then drops.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_passes_its_dropped_time_start() {
	let mut producer = received_producer(Info::timed());
	producer.anchored();
	producer.proven();
	producer.start_resolved(4000).unwrap();
	write_group(&producer, 4000);
	let mut ordered = producer.subscribe(from_time(2500)).ordered();
	assert_eq!(held_next(&mut ordered), None, "waits for the time answer");
	// The publisher can give up keys before the pending time range's START
	// reaches the relay and lowers the feed's requested floor.
	producer.request_start(Some(2500)).unwrap();
	producer.drop_received(0..3000, Vec::new());
	producer.start_resolved(0).unwrap();
	producer.time_starts([(2500, Some(0))]);
	producer.skip_received(3000..4000);
	assert_eq!(held_next(&mut ordered), Some(Err(0..3000)));
	assert_eq!(held_next(&mut ordered), Some(Ok(4000)));
}

/// Before lite-07 the floor is the requested key, even if a previous group is cached.
/// A second bounded lookup can miss too, without waiting on the later live group.
#[test]
#[cfg(feature = "async")]
fn a_key_only_copy_settles_both_ticks_of_a_pause() {
	let mut producer = received_producer(Info::timed());
	producer.starts_at_keys();
	producer.start_resolved(1000).unwrap();
	write_group(&producer, 1000);
	producer.skip_groups(1001..2000);
	write_group(&producer, 2000);
	for key in [1500, 1499] {
		let mut read = producer.subscribe(from_time(key).with_end(key + 1)).ordered();
		assert!(read.next_group().now_or_never().unwrap().unwrap().is_none());
		assert_eq!(read.floor(), Some(key));
	}
}

/// A lite-07 copy that evicted the group containing a time start places it where its
/// upstream answers the range asked from that time: an ordered read goes on rather than
/// wait for a group that came and went.
#[test]
#[cfg(feature = "async")]
fn an_evicted_start_group_still_places_a_time_start() {
	let (mut producer, _pool) = pooled_producer(2_000);
	producer.received();
	producer.anchored();
	producer.start_resolved(1000).unwrap();
	let mut big = producer.create_empty(group::Info { start: 1000 }).unwrap();
	big.write_frame(Frame::new(
		Timestamp::from_millis(1000).unwrap(),
		bytes::Bytes::from(vec![0u8; 10_000]),
	))
	.unwrap();
	big.finish().unwrap();
	for (key, below) in [(2000, 1001), (3000, 2001)] {
		producer.skip_groups(below..key);
		write_group(&producer, key);
	}
	assert!(producer.consume().peek_group(1000).is_none(), "1000 is evicted");
	producer.time_starts([(1500, Some(1000))]);

	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut groups = Vec::new();
	while let Some(item) = ordered.next_item().now_or_never() {
		if let Item::Group(group) = item.unwrap().expect("an item") {
			groups.push(group.start);
		}
	}
	assert_eq!(groups.last(), Some(&3000), "the read goes on past the evicted group");
	assert_eq!(ordered.floor(), Some(1000), "eviction does not move the placement");
}

/// A time start is history, so no clock gives up on the group a waiting one resolves to: an
/// ordered read holds until the copy places the time, however old the later group it holds.
#[kio::test]
#[cfg(feature = "async")]
async fn a_waiting_time_start_holds_a_read_whatever_its_age() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.proven();
	elapse(&producer, Duration::ZERO);
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(Subscription::default().with_ranges([Range {
			start: crate::track::Start::Time(1500),
			end: None,
			..Default::default()
		}]))
		.ordered();

	let waiter = kio::Waiter::noop();
	assert!(
		ordered.poll_next_item(&waiter).is_pending(),
		"the group at 1500 may land"
	);
	elapse(&producer, Duration::from_secs(60));
	assert!(ordered.poll_next_item(&waiter).is_pending(), "no budget gives up on it");
	producer.time_starts([(1500, None)]);
	let mut read = Vec::new();
	while let Poll::Ready(item) = ordered.poll_next_item(&waiter) {
		if let Item::Group(group) = item.unwrap().expect("an item") {
			read.push(group.start);
			break;
		}
	}
	assert_eq!(read, [2000]);
}

/// A waiting time start below an ordered read's own floor holds nothing: the group
/// containing its time starts at or before it, which the read never hands out.
#[test]
#[cfg(feature = "async")]
fn a_waiting_time_start_below_the_read_floor_holds_nothing() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.with_range(2000..)
		.ordered();
	match ordered.next_item().now_or_never() {
		Some(Ok(Some(Item::Group(group)))) => assert_eq!(group.start, 2000),
		other => panic!("2000 waited: {:?}", other.map(|res| res.map(|item| item.is_some()))),
	}
}

/// A waiting time start whose time the read's floor reaches holds no gap once every key from
/// the floor through the time is accounted for: the group containing it lies below the floor,
/// which the read never hands out.
#[test]
#[cfg(feature = "async")]
fn a_waiting_time_start_holds_no_gap_once_nothing_past_the_floor_may_contain_it() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);
	write_group(&producer, 2000);
	let ordered = |producer: &Producer| {
		producer
			.subscribe(
				Subscription::default()
					.with_ranges([Range {
						start: crate::track::Start::Time(1500),
						end: None,
						..Default::default()
					}])
					.with_max(None),
			)
			.with_range(1500..1600)
			.ordered()
	};
	let next = |ordered: &mut Ordered| match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(range),
		Some(res) => panic!("not a gap: {:?}", res.map(|item| item.is_some())),
	};
	producer.drop_groups(1501..1600);
	let mut waiting = ordered(&producer);
	assert_eq!(next(&mut waiting), None, "1500 may still land");
	producer.drop_groups(1500..1501);
	assert_eq!(next(&mut waiting).map(|gap| gap.start), Some(1500));
	assert_eq!(next(&mut ordered(&producer)).map(|gap| gap.start), Some(1500));
}

/// Upstream's answer naming a group places no time once that group is retracted: a reader asks
/// again, and the session hears of it though the demand reads the same.
#[kio::test]
#[cfg(feature = "async")]
async fn a_retracted_answer_places_no_time() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	producer.proven();
	let open = producer.create_empty(group::Info { start: 1000 }).unwrap();
	producer.time_starts([(1500, Some(1000)), (500, Some(1000))]);
	let from = |time| {
		let range = Range {
			start: crate::track::Start::Time(time),
			end: Some(time + 100),
			..Default::default()
		};
		producer
			.subscribe(Subscription::default().with_ranges([range]))
			.ordered()
	};
	let waiter = kio::Waiter::noop();
	let (_placed, _below) = (from(1500), from(500));
	let asks = |producer: &Producer| producer.subscription().unwrap().asks;
	assert!(asks(&producer).is_empty());
	let mut session = producer.clone();
	assert!(session.poll_subscription_changed(&waiter).is_ready());
	assert!(session.poll_subscription_changed(&waiter).is_pending());

	producer.skip_groups(1000..1001);
	assert!(open.poll_closed(&waiter).is_ready());
	assert!(session.poll_subscription_changed(&waiter).is_ready(), "asked again");
	let mut later = from(1500);
	assert_eq!(asks(&producer), [1500]);
	// A range asked before the skip may still name the group, but not one asked since.
	let asked = producer.drops_revision();
	assert!(producer.skipped_since(1000, asked - 1) && !producer.skipped_since(1000, asked));

	// A range asked afresh may name the same start: where the group below ends.
	producer.time_starts([(1500, Some(1000))]);
	assert!(later.poll_next_item(&waiter).is_pending());
	assert!(asks(&producer).is_empty());
}

/// A stale verdict under a narrower budget than an ordered read's settles none of its keys for
/// it, so the group containing a waiting time start may still land there, and a gap above
/// the time waits for it. A group landing among those keys places nothing either: the rest of
/// them may still hold a later one, so the time waits for its upstream's answer.
#[test]
#[cfg(feature = "async")]
fn a_narrower_stale_verdict_leaves_a_time_start_waiting() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 2000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_millis(100)));
	producer.drop_groups(1500..1600);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.with_range(1000..1600)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	};
	assert_eq!(next(), None, "the group containing 1500 may still land");
	write_group(&producer, 1200);
	assert_eq!(next(), None, "a group between 1200 and 1500 may still land");
	producer.time_starts([(1500, Some(1200))]);
	assert_eq!(next(), Some(Ok(1200)));
	// Passed as a gap, so nothing the read may still take can contain 1500.
	assert_eq!(next(), Some(Err(1201..1500)));
	assert_eq!(next(), Some(Err(1500..1600)));
}

/// A stale verdict within a capped live join's budget settles none of its keys either: the
/// cap keeps it from the newer groups the verdict rests on. The read asks the run again, and
/// a gap above it holds until that answer comes.
#[test]
#[cfg(feature = "async")]
fn a_capped_read_asks_a_stale_run_again_before_passing_a_gap_above() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	write_group(&producer, 900);
	write_group(&producer, 2000);
	producer.skip_groups(901..1000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_secs(10)));
	producer.drop_groups(1500..1600);
	let mut ordered = producer
		.subscribe(within(Duration::from_secs(1), None))
		.with_range(900..1600)
		.ordered();
	let mut read = || {
		let mut items = Vec::new();
		loop {
			match ordered.next_item().now_or_never() {
				None => return items,
				Some(Ok(Some(Item::Group(group)))) => items.push(Ok(group.start)),
				Some(Ok(Some(Item::Gap { range, .. }))) => items.push(Err(range)),
				Some(res) => panic!("ended: {:?}", res.map(|_| ())),
			}
		}
	};
	assert_eq!(read(), [Ok(900)], "the read asks the stale run again");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.start().group..fill.end(), 1000..1500);
	fill.accept(1200, None)
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	fill.refuse_groups(1000..1200, Error::Stream(StreamError::Old));
	fill.refuse_groups(1201..1500, Error::Stream(StreamError::Old));
	assert_eq!(read(), [Err(1000..1200), Ok(1200), Err(1201..1500), Err(1500..1600)]);
}

/// A fill asks under no subscriber budget, so a run it refused as stale stays given up for
/// the read waiting on it once that read widens its budget, even while the gap is still
/// queued behind an owed group: nothing is asked again.
#[test]
#[cfg(feature = "async")]
fn a_widened_read_keeps_its_fills_stale_refusal() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	let dynamic = producer.requests();
	write_group(&producer, 900);
	write_group(&producer, 2000);
	producer.give_up(1000..1500, Hole::stale(Duration::from_secs(10)));
	let mut ordered = producer
		.subscribe(Subscription::default().with_max(Some(Duration::from_secs(1))))
		.with_range(900..1600)
		.ordered();
	let read = |ordered: &mut Ordered| {
		let mut items = Vec::new();
		loop {
			match ordered.next_item().now_or_never() {
				None => return items,
				Some(Ok(Some(Item::Group(group)))) => items.push(Ok(group.start)),
				Some(Ok(Some(Item::Gap { range, .. }))) => items.push(Err(range)),
				Some(res) => panic!("ended: {:?}", res.map(|_| ())),
			}
		}
	};
	assert_eq!(read(&mut ordered), [Ok(900)], "901..1000 is still owed");
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked")
		.unwrap()
		.expect("a live track");
	assert_eq!(fill.start().group..fill.end(), 1000..1500);
	fill.refuse_groups(1000..1500, Error::Stream(StreamError::Old));
	assert_eq!(read(&mut ordered), [], "the gap waits behind 901..1000");

	ordered.update(ordered.subscription().with_max(None)).unwrap();
	producer.skip_groups(901..1000);
	assert_eq!(read(&mut ordered), [Err(1000..1500)]);
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"nothing is asked again"
	);
}

/// A skip forgotten into the feed's accounting no longer links the groups on either side,
/// so a time start between them waits for its upstream's answer even once both are held.
#[test]
#[cfg(feature = "async")]
fn a_forgotten_skip_is_no_group_to_place_a_time_start_from() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	// Asked from the live edge, so the feed's accounting starts wherever it lands.
	producer.request_start(None).unwrap();
	// GROUP 2000 says the group before it is 1000, which is still on its way.
	producer.skip_groups(1001..2000);
	write_group(&producer, 2000);
	producer.forget_drops(1001..2000);
	assert_eq!(
		producer.state.read().data.production.arrivals.first(),
		Some(1001),
		"the skip is accounted"
	);
	assert_eq!(
		producer.state.read().containing(1500, Duration::MAX),
		Containing::Unknown
	);
	let mut ordered = producer
		.subscribe(
			Subscription::default()
				.with_ranges([Range {
					start: crate::track::Start::Time(1500),
					end: None,
					..Default::default()
				}])
				.with_max(None),
		)
		.ordered();
	let mut next = || match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(group.start),
		Some(res) => panic!("not a group: {:?}", res.map(|item| item.is_some())),
	};
	assert_eq!(next(), None, "1000 may still land");
	write_group(&producer, 1000);
	assert_eq!(next(), None, "a group between may have come and gone");
	producer.time_starts([(1500, Some(1000))]);
	assert_eq!(next(), Some(1000));
	assert_eq!(next(), Some(2000));
}

/// A range asked from another time says nothing of a reader's time start, even the oldest
/// group's starting past it: the publisher may have expired a group at or before the time
/// under that range's budget, or the copy may have evicted it. The reader keeps asking for
/// a range of its own until its answer places it.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_places_no_time_start_by_another_range() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	let mut before = producer.subscribe(
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(500),
				end: None,
				..Default::default()
			}])
			.with_max(None),
	);
	let placed = |subscriber: &mut Subscriber| {
		subscriber.resolved_keys([0])[0].map(|resolved| (resolved.start, resolved.floored))
	};
	producer.time_starts([(0, Some(1000)), (300, Some(1000))]);
	assert_eq!(placed(&mut before), None);
	assert!(before.poll_start(&kio::Waiter::noop()).is_pending());
	let asks = producer.subscription().map(|aggregate| aggregate.asks);
	assert_eq!(asks, Some(vec![500]));

	producer.time_starts([(500, Some(1000))]);
	assert_eq!(placed(&mut before), Some((1000, true)));
	assert!(before.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(drain(&mut before), vec![1000]);
	assert_eq!(
		producer.subscription().map(|aggregate| aggregate.asks),
		Some(Vec::new())
	);
}

/// A floor at or past a time start, as a pre-lite-07 wire's start sets, keeps out the group
/// containing that time unless it starts there, so where the range starts waits on nothing
/// a lite-07 copy has yet to place. Without the floor, it waits.
#[test]
#[cfg(feature = "async")]
fn a_floor_at_a_time_start_waits_on_no_placing() {
	let from = |time| {
		Subscription::default()
			.with_ranges([Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let producer = track_producer("test", Info::timed());
	producer.received();
	producer.anchored();
	write_group(&producer, 1000);

	let mut open = producer.subscribe(from(500));
	assert!(open.poll_start(&kio::Waiter::noop()).is_pending());
	let mut floored = producer.subscribe(from(500)).with_range(500..);
	assert!(floored.poll_start(&kio::Waiter::noop()).is_ready());
	let mut below = producer.subscribe(from(500)).with_range(499..);
	assert!(below.poll_start(&kio::Waiter::noop()).is_pending());
	assert_eq!(drain(&mut floored), vec![1000]);
}

/// An upstream answer that lands after a lite-07 copy's end was declared still places the
/// join: the end stops further answers, not one already given. A group below the end is
/// still missing, so nothing says what is older, and without it the join would wait.
#[test]
#[cfg(feature = "async")]
fn a_received_copy_takes_an_answer_landing_after_its_end() {
	let past = Subscription::default().with_ranges([Range::from(Start::live(Some(Duration::from_secs(1))))]);
	let mut producer = track_producer("test", Info::default());
	producer.received();
	producer.anchored();
	producer.await_edge();
	let mut reader = producer.subscribe(past);
	let start = Timestamp::unscaled(0);
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(start, &b"x"[..])).unwrap();
	group.finish().unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	assert_eq!(drain_groups(&mut reader), Vec::<u64>::new(), "waits on its upstream");

	producer.report_oldest(Some(crate::track::Oldest {
		group: 0,
		through: None,
	}));
	assert_eq!(drain_groups(&mut reader), vec![0]);
}

/// A time start is the group containing it, the newest starting at or before it, and a
/// time end includes the group containing it.
#[test]
#[cfg(feature = "async")]
fn time_anchors_resolve_against_the_keys() {
	let producer = track_producer("test", Info::timed());
	for key in [0, 1000, 2000, 3000] {
		write_group(&producer, key);
	}
	let time = |start, end| {
		replay().with_ranges([Range {
			start: crate::track::Start::Time(start),
			end: Some(end),
			..Default::default()
		}])
	};

	let mut seek = producer.subscribe(time(1500, 2000));
	assert_eq!(drain(&mut seek), vec![2000, 1000]);

	let mut early = producer.subscribe(time(0, 500));
	assert_eq!(drain(&mut early), vec![0]);

	// Past the newest start: open for the groups that start inside the end.
	let mut live = producer.subscribe(time(3000, 4500));
	assert_eq!(drain(&mut live), vec![3000]);
	for key in [4000, 5000, 6000] {
		write_group(&producer, key);
	}
	assert_eq!(drain(&mut live), vec![4000]);
}

/// A whole group's span runs from its start to its End: a time inside it starts at that
/// group, and a time in the pause past it belongs to no group, so a time start there starts
/// at the next group, even before that group exists, and a time end there stops after the
/// whole group. A group with no End spans up to the next start, as before.
#[test]
#[cfg(feature = "async")]
fn time_anchors_resolve_against_group_spans() {
	let producer = track_producer("test", Info::timed());
	let append = |start: u64, end: Option<u64>| {
		let mut group = producer.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
			.unwrap();
		match end {
			Some(end) => drop(group.finish_at(end).unwrap()),
			None => drop(group.finish().unwrap()),
		}
	};
	let time = |start, end: Option<u64>| {
		replay().with_ranges([Range {
			start: crate::track::Start::Time(start),
			end,
			..Default::default()
		}])
	};
	let start = |subscriber: &mut Subscriber| subscriber.resolved_range(0).map(|resolved| resolved.start);
	append(0, Some(1000));
	append(1000, Some(1400));

	let mut inside = producer.subscribe(time(1200, None));
	assert_eq!(start(&mut inside), Some(1000), "inside the span");
	let mut paused = producer.subscribe(time(1700, None));
	assert_eq!(start(&mut paused), Some(1400), "in the pause: at the next group");
	let mut at_end = producer.subscribe(time(1400, None));
	assert_eq!(start(&mut at_end), Some(1400), "an End is past the span");
	assert_eq!(drain(&mut inside), vec![1000]);
	assert_eq!(drain(&mut paused), Vec::<u64>::new(), "1000 ended before 1700");
	assert_eq!(drain(&mut at_end), Vec::<u64>::new());

	append(2000, None);
	assert_eq!(drain(&mut inside), vec![2000]);
	assert_eq!(drain(&mut paused), vec![2000]);
	assert_eq!(drain(&mut at_end), vec![2000]);

	// Its own start names a group whatever its End.
	assert_eq!(start(&mut producer.subscribe(time(1000, None))), Some(1000));
	let mut through = producer.subscribe(time(0, Some(1700)));
	assert_eq!(
		drain(&mut through),
		vec![1000, 0],
		"a time end in the pause stops after 1000"
	);
	// 2000 has no End, so it spans up to the next start.
	let mut open = producer.subscribe(time(2500, None));
	assert_eq!(start(&mut open), Some(2000));
}

/// A group joined mid-group still starts at its key, whatever its first frame held says:
/// a time start inside it names it. The range is open, since a bounded read takes whole
/// groups only.
#[test]
#[cfg(feature = "async")]
fn a_partial_group_starts_at_its_key() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 1000);
	let mut partial = producer.create_empty(group::Info { start: 2000 }).unwrap();
	partial.start_at(1).unwrap();
	partial
		.write_frame(Frame::new(
			Timestamp::from_millis(2500).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	partial.finish().unwrap();

	let mut seek = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(2200),
		end: None,
		..Default::default()
	}]));
	assert_eq!(drain(&mut seek), vec![2000]);
}

/// A time start resolves on keys alone: groups opened before their first frames are read
/// from the one containing it.
#[test]
#[cfg(feature = "async")]
fn a_time_start_needs_no_frame() {
	for order in [Order::Ascending, Order::Descending] {
		let producer = track_producer("test", Info::timed());
		let _groups: Vec<_> = (2..10)
			.map(|second| producer.create_empty(group::Info { start: second * 1000 }).unwrap())
			.collect();
		let since = [Range {
			start: crate::track::Start::Time(2500),
			end: None,
			..Default::default()
		}];
		let mut subscriber = producer.subscribe(replay().with_ranges(since).ordered(order));
		let mut read = drain(&mut subscriber);
		read.sort_unstable();
		assert_eq!(
			read,
			(2..10).map(|second| second * 1000).collect::<Vec<_>>(),
			"{order:?}"
		);
	}
}

/// A time end settles on keys alone: a group opened before its first frame is inside the
/// end or past it by its key.
#[test]
#[cfg(feature = "async")]
fn a_time_end_needs_no_frame() {
	let producer = track_producer("test", Info::timed());
	let _groups: Vec<_> = [0, 400, 600]
		.into_iter()
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(0),
		end: Some(500),
		..Default::default()
	}]));
	assert_eq!(drain(&mut subscriber), vec![400, 0]);
	assert_eq!(
		subscriber.resolved_keys([0]),
		vec![Some(Resolved {
			start: 0,
			end: Some(501),
			floored: true
		})]
	);
}

/// A scale-less track's keys are bare units, so a time anchor reads them as they are.
#[test]
#[cfg(feature = "async")]
fn an_untimed_track_reads_time_anchors_as_keys() {
	let producer = untimed_producer();
	for key in [0, 5, 10, 15] {
		producer
			.append_empty(Timestamp::unscaled(key))
			.unwrap()
			.finish()
			.unwrap();
	}
	let mut subscriber = producer.subscribe(replay().with_ranges([Range {
		start: crate::track::Start::Time(7),
		end: Some(10),
		..Default::default()
	}]));
	assert_eq!(drain(&mut subscriber), vec![10, 5]);
}
