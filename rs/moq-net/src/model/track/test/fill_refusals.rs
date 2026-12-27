//! Fills refused, cut, or abandoned, and what their readers are told.

use super::*;

/// Errors by which a fill says serving it failed, rather than that its groups are gone.
#[cfg(feature = "async")]
fn failed_recoveries() -> [Error; 5] {
	[
		Error::Stream(StreamError::Cancel),
		Error::Stream(StreamError::Internal),
		Error::Stream(StreamError::ControlTimeout),
		Error::Stream(StreamError::Unroutable),
		// Its session is ending, which the copy's own abort may only report later.
		Error::IdleTimeout,
	]
}

/// [`started_late`] with its live groups taken, and the fill asked for the two below them.
#[cfg(feature = "async")]
fn owed_history() -> (Producer, Requests, Subscriber, FillGroups) {
	let (producer, dynamic, mut reader) = started_late();
	assert_eq!(drain_groups(&mut reader), [3, 2]);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("below the start is a miss");
	};
	assert_eq!(fill.next_run(), Some(0..2));
	(producer, dynamic, reader, fill)
}

/// A finished track's history a fill failed to bring back is no clean end for the reader owed
/// it, whichever came first: nothing says those groups are gone.
#[test]
#[cfg(feature = "async")]
fn a_finished_track_fails_a_reader_its_recovery_failed() {
	for err in failed_recoveries() {
		for refused_first in [false, true] {
			let (mut producer, dynamic, mut reader, fill) = owed_history();
			let waiter = kio::Waiter::noop();
			if refused_first {
				fill.refuse_groups(0..2, err.clone());
				assert!(
					reader.poll_recv_group(&waiter).is_pending(),
					"the feed may still deliver them"
				);
			}
			producer.finish_at(Position::group(4)).unwrap();
			if !refused_first {
				assert!(reader.poll_recv_group(&waiter).is_pending(), "{err}: still asked");
				fill.refuse_groups(0..2, err.clone());
			}
			let end = reader
				.poll_recv_group(&waiter)
				.map(|res| res.map(|group| group.map(|group| group.start)));
			assert!(
				matches!(&end, Poll::Ready(Err(end)) if end.to_string() == err.to_string()),
				"{err}, refused first {refused_first}: {end:?}"
			);
			assert_eq!(drained_drops(&mut reader), [], "{err}: they may still exist");
			assert!(reader.poll_recv_group(&waiter).is_ready());
			assert!(
				dynamic.poll_requested_fill(&waiter).is_pending(),
				"{err}: not asked again"
			);

			// A reader owed none of them still ends cleanly, and one asking anew is answered anew.
			let mut above = producer.subscribe(replay().with_range(2..));
			assert_eq!(drain_groups(&mut above), [3, 2]);
			assert!(matches!(above.poll_recv_group(&waiter), Poll::Ready(Ok(None))), "{err}");
		}
	}
}

/// A reader in key order is handed what the track holds past the history a fill failed to bring
/// back, then fails too.
#[test]
#[cfg(feature = "async")]
fn a_finished_track_fails_an_ordered_reader_its_recovery_failed() {
	for err in failed_recoveries() {
		let (mut producer, dynamic, reader) = started_late();
		drop(reader);
		producer.finish_at(Position::group(4)).unwrap();
		let mut reader = producer.subscribe(replay().with_range(0..)).ordered();
		assert_eq!(items(&mut reader), ["pending"]);
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("below the start is a miss");
		};
		fill.refuse_groups(0..2, err.clone());
		assert_eq!(items(&mut reader), ["group 2", "group 3", &format!("error ({err})")]);
	}
}

/// A group a finished copy's fill was still writing as its session died is owed the reader yet to
/// take it, though no fill holds it any more.
#[test]
#[cfg(feature = "async")]
fn a_finished_track_fails_a_reader_its_recovery_was_cut() {
	for polled in [false, true] {
		let (mut producer, dynamic, mut reader, fill) = owed_history();
		let waiter = kio::Waiter::noop();
		producer.finish_at(Position::group(4)).unwrap();
		write_filled(fill.accept(0, None), 0);
		assert_eq!(drain_groups(&mut reader), [0]);
		let cut = fill.accept(1, None).unwrap().expect("a fresh group");
		if polled {
			assert!(reader.poll_drop(&waiter).is_pending());
		}
		cut.handle().abort(Error::IdleTimeout).unwrap();
		producer.abort(Error::IdleTimeout).unwrap();
		drop(fill);
		drop(dynamic);
		assert_eq!(drained_drops(&mut reader), [], "polled {polled}");
		let end = reader
			.poll_recv_group(&waiter)
			.map(|res| res.map(|group| group.map(|group| group.start)));
		assert!(
			matches!(end, Poll::Ready(Err(Error::IdleTimeout))),
			"polled {polled}: {end:?}"
		);
	}
}

/// A reader whose ranges leave the history a fill failed to bring back is owed none of it.
#[test]
#[cfg(feature = "async")]
fn a_reader_that_left_the_history_its_recovery_failed_ends_cleanly() {
	let (mut producer, dynamic, mut reader, fill) = owed_history();
	let waiter = kio::Waiter::noop();
	producer.finish_at(Position::group(4)).unwrap();
	fill.refuse_groups(0..2, Error::Stream(StreamError::Cancel));
	assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Err(_))));
	reader.update(replay().with_range(2..)).unwrap();
	assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(None))));

	// Naming it again asks for it afresh.
	reader.update(replay().with_range(0..)).unwrap();
	assert!(reader.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the reader owes it again");
	};
	for key in 0..2 {
		write_filled(fill.accept(key, None), key);
		assert_eq!(drain_groups(&mut reader), [key]);
	}
	assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// A source answering that a finished track's history is gone leaves a gap, as does a handler
/// dropping its fill: the read ends cleanly past it.
#[test]
#[cfg(feature = "async")]
fn a_finished_tracks_lost_history_is_a_gap() {
	for answer in ["not found", "not supported", "drop groups", "drop fill"] {
		let (mut producer, _dynamic, mut reader, fill) = owed_history();
		producer.finish_at(Position::group(4)).unwrap();
		match answer {
			"not found" => fill.refuse_groups(0..2, Error::Stream(StreamError::NotFound)),
			"not supported" => fill.refuse_groups(0..2, Error::Stream(StreamError::NotSupported)),
			"drop groups" => fill.drop_groups(0..2),
			_ => drop(fill),
		}
		assert_eq!(drained_drops(&mut reader), [(0, 2)], "{answer}");
		let end = reader.poll_recv_group(&kio::Waiter::noop());
		assert!(matches!(end, Poll::Ready(Ok(None))), "{answer}");
	}
}

/// Of two groups refused while the feed might still deliver them, only the one whose recovery
/// failed fails the read as the track finishes: the other is a gap, named to the reader.
#[test]
#[cfg(feature = "async")]
fn a_finished_track_tells_a_lost_group_from_a_failed_one() {
	let (mut producer, _dynamic, mut reader, fill) = owed_history();
	let waiter = kio::Waiter::noop();
	fill.refuse_groups(0..1, Error::Stream(StreamError::NotFound));
	fill.refuse_groups(1..2, Error::Stream(StreamError::Internal));
	assert!(reader.poll_recv_group(&waiter).is_pending());
	producer.finish_at(Position::group(4)).unwrap();
	assert_eq!(drained_drops(&mut reader), [(0, 1)]);
	assert!(matches!(
		reader.poll_recv_group(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Internal)))
	));
}

/// A live track passes over history a fill failed to bring back, once its feed gives up on it
/// too, and finishing later does not bring the failure back.
#[test]
#[cfg(feature = "async")]
fn a_live_tracks_failed_recovery_is_a_gap() {
	for err in failed_recoveries() {
		let (mut producer, _dynamic, mut reader, fill) = owed_history();
		fill.refuse_groups(0..2, err.clone());
		assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
		elapse(&producer, Duration::from_secs(31));
		assert_eq!(drained_drops(&mut reader), [(0, 2)], "{err}");
		producer.finish_at(Position::group(4)).unwrap();
		let end = reader.poll_recv_group(&kio::Waiter::noop());
		assert!(matches!(end, Poll::Ready(Ok(None))), "{err}");
	}
}

/// Keys no fill was asked for are no history a finished copy owes once its session dies: a
/// publisher may number its groups sparsely.
#[test]
#[cfg(feature = "async")]
fn an_aborted_finished_copys_sparse_keys_end_cleanly() {
	for ordered in [false, true] {
		let mut producer = received_producer(Info::timed());
		for key in [0, 2, 4] {
			put(&producer, key, Some(key));
		}
		producer.finish_at(Position::group(5)).unwrap();
		elapse(&producer, Duration::from_secs(31));
		assert!(producer.state.read().is_complete(), "the tail gave up on keys 1 and 3");
		producer.clone().abort(Error::IdleTimeout).unwrap();
		let mut reader = producer
			.consume()
			.subscribe(replay().with_range(0..))
			.now_or_never()
			.unwrap()
			.unwrap();
		if ordered {
			let items = items(&mut reader.ordered());
			assert!(items.iter().all(|item| !item.starts_with("error")), "{items:?}");
			assert_eq!(
				items.iter().filter(|item| item.starts_with("group")).count(),
				3,
				"{items:?}"
			);
			continue;
		}
		assert_eq!(drain_groups(&mut reader), [4, 2, 0]);
		assert!(matches!(
			reader.poll_recv_group(&kio::Waiter::noop()),
			Poll::Ready(Ok(None))
		));
	}
}

/// A refused miss is named dropped as soon as the feed ends, since nothing more arrives,
/// and the read ends with it.
#[test]
#[cfg(feature = "async")]
fn a_refused_miss_is_dropped_once_the_feed_ends() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	fill.drop_groups(0..2);
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	assert!(
		drained_drops(&mut subscriber).is_empty(),
		"the feed may still deliver them"
	);
	let _producer = producer.finish().unwrap();
	assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
	assert!(matches!(subscriber.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

/// An end declared ahead of the live edge does not end the feed yet: a group missing
/// below the edge may still arrive, so it is not named dropped.
#[test]
#[cfg(feature = "async")]
fn an_end_ahead_of_the_edge_keeps_a_late_group() {
	let mut producer = track_producer("test", Info::timed());
	// A received copy, whose missing groups may still arrive.
	producer.received();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	for key in [0, 1, 2, 4, 5] {
		write_group(&producer, key);
	}
	producer.finish_at(Position::group(10)).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [5, 4, 2, 1, 0]);
	assert!(drained_drops(&mut subscriber).is_empty(), "group 3 may still arrive");
	write_group(&producer, 3);
	assert_eq!(drain_groups(&mut subscriber), [3]);
	assert!(drained_drops(&mut subscriber).is_empty());
}

/// With no handler to fill it, a miss is named dropped once the feed gives up on it.
#[test]
#[cfg(feature = "async")]
fn a_miss_with_no_handler_is_named_dropped() {
	let (producer, dynamic, mut subscriber) = started_late();
	drop(dynamic);
	let waiter = kio::Waiter::noop();
	assert!(drained_drops(&mut subscriber).is_empty());
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) {
		read.push(group.start);
	}
	assert_eq!(read, [3, 2]);
	assert!(drained_drops(&mut subscriber).is_empty());
	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(0, 2)]);
}

/// A fill whose handler leaves before taking it settles by run: a peer that starts its
/// feed far past the reader's floor makes the miss wide, and walking it group by group
/// would never finish.
#[test]
#[cfg(feature = "async")]
fn a_wide_fill_its_handler_left_settles_by_run() {
	const WIDE: u64 = 1 << 40;
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(WIDE).unwrap();
	write_group(&producer, WIDE);
	assert_eq!(drain_groups(&mut subscriber), [WIDE]);
	drop(dynamic);
	assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
	assert!(
		drained_drops(&mut subscriber).is_empty(),
		"the feed may still deliver them"
	);
	elapse(&producer, Duration::from_secs(31));
	assert_eq!(drained_drops(&mut subscriber), [(0, WIDE)]);
}

/// A handler refusing a wide fill one group at a time, as a FETCH-capable session does,
/// advances after each refusal and coalesces the resolved run, forgetting consumed answers.
/// `track_fill_refusal` benchmarks the cost over refusals and readers.
#[test]
#[cfg(feature = "async")]
fn a_fill_refused_group_by_group_stays_linear() {
	const WIDE: u64 = 1 << 40;
	const REFUSED: u64 = 32;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(WIDE).unwrap();
	write_group(&producer, WIDE);
	assert_eq!(drain_groups(&mut subscriber), [WIDE]);

	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	for refused in 1..=REFUSED {
		let key = fill.wanted().unwrap();
		fill.drop_groups(key..key + 1);
		assert!(subscriber.poll_recv_group(&kio::Waiter::noop()).is_pending());
		assert_eq!(fill.wanted(), Some(WIDE - refused - 1));
		assert_eq!(fill.answers(), 0, "the reader consumed the refusal");
		assert_eq!(
			fill.resolved_runs(),
			vec![WIDE - refused..WIDE],
			"adjacent refusals remain one resolved run"
		);
	}
}

/// A descending reader joining a queued fill makes it newest first, as any descending
/// subscriber does a subscription.
#[test]
fn a_descending_reader_turns_a_queued_fill_newest_first() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut ascending = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	let mut descending = producer.subscribe(replay().with_range(0..));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let _ = ascending.poll_recv_group(&kio::Waiter::noop());
	let _ = descending.poll_recv_group(&kio::Waiter::noop());

	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 4));
	assert_eq!(fill.order(), Order::Descending);
	assert!(
		dynamic.poll_requested_fill(&kio::Waiter::noop()).is_pending(),
		"both readers share the fill"
	);
}

/// A run that passes over a group another request is bringing serves the groups around
/// it, across the runs that answered groups split the fill into, and leaves that group
/// to [`FillGroups::next_run`] once nothing else is owed.
#[test]
#[cfg(feature = "async")]
fn a_run_passes_over_a_skipped_group() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut descending = producer.subscribe(replay().with_range(0..));
	producer.start_at(6).unwrap();
	write_group(&producer, 6);
	let _ = descending.poll_recv_group(&kio::Waiter::noop());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!(fill.order(), Order::Descending);
	assert_eq!(fill.next_run(), Some(0..6));
	assert_eq!(fill.next_run_except(5), Some(0..5));
	assert_eq!(fill.next_run_except(2), Some(3..6));

	fill.drop_groups(3..4);
	assert_eq!(fill.next_run(), Some(4..6));
	assert_eq!(fill.next_run_except(5), Some(4..5));
	assert_eq!(fill.next_run_except(4), Some(5..6));
	fill.drop_groups(4..5);
	assert_eq!(
		fill.next_run_except(5),
		Some(0..3),
		"older runs are served while 5 waits"
	);
	fill.drop_groups(0..3);
	assert_eq!(fill.next_run_except(5), None);
	assert_eq!(fill.next_run(), Some(5..6));
}

/// A reader changing its priority, budget, or order moves the fill it waits on, queued
/// or taken, so the handler serves the rest under the new values, even ones lower than
/// it was asked with.
#[test]
#[cfg(feature = "async")]
fn a_reader_update_reaches_its_fill() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(replay().with_range(0..).ordered(Order::Ascending));
	producer.start_at(4).unwrap();
	write_group(&producer, 4);
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [4]);

	subscriber.update(subscriber.subscription().prioritized(3)).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the miss below the start is asked");
	};
	assert_eq!((fill.start().group, fill.end()), (0, 4));
	assert_eq!(
		(fill.priority(), fill.order()),
		(3, Order::Ascending),
		"refreshed while queued"
	);
	assert_eq!(fill.wanted(), Some(0));
	write_filled(fill.accept(0, None), 0);

	let budget = Duration::from_secs(20);
	let update = subscriber
		.subscription()
		.prioritized(-2)
		.with_max(budget)
		.ordered(Order::Descending);
	subscriber.update(update).unwrap();
	assert_eq!(drain_groups(&mut subscriber), [0]);
	assert_eq!(fill.priority(), -2);
	assert_eq!(fill.order(), Order::Descending);
	assert_eq!(fill.wanted(), Some(3), "the rest is served newest first");
}

/// A reader with many bounded time ranges below the feed's start asks where each later
/// range's time falls, asks that range as a miss once the handler closes the lookup
/// unanswered, and its priority update reaches every one of them.
#[test]
#[cfg(feature = "async")]
fn an_update_reaches_every_lookup_and_miss_below_the_start() {
	const RUNS: u64 = 16;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	producer.start_at(RUNS * 2).unwrap();
	write_group(&producer, RUNS * 2);
	// One single-group range per run, with a key between each that no range holds.
	let ranges = (0..RUNS).map(|run| Range {
		start: Start::Time(run * 2),
		end: Some(run * 2),
		..Default::default()
	});
	let mut subscriber =
		producer.subscribe(Subscription::default().with_ranges(ranges.chain([Range::from(Start::Time(RUNS * 2))])));
	let waiter = kio::Waiter::noop();
	assert_eq!(drain_groups(&mut subscriber), [RUNS * 2]);
	subscriber.update(subscriber.subscription().prioritized(1)).unwrap();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());

	let (mut lookups, mut misses) = (0, 0);
	// The lookups go out first, and the misses they leave behind them.
	for _ in 0..2 {
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			assert_eq!(fill.priority(), 1, "the update reached the fill");
			match fill.floor() < fill.start().group {
				true => lookups += 1,
				false => {
					fill.drop_groups(fill.start().group..fill.end());
					misses += 1;
				}
			}
		}
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
	}
	assert_eq!((lookups, misses), (RUNS - 1, RUNS));
}

/// A reader with many disjoint ranges below the feed's start reads every group the handler
/// fills for them, once it closes each range's time lookup unanswered.
#[test]
#[cfg(feature = "async")]
fn many_ranges_below_the_start_read_every_filled_group() {
	const RANGES: u64 = 16;
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	// A gap before each single-group range keeps it its own fill.
	let start = RANGES * 2 + 1;
	producer.start_at(start).unwrap();
	write_group(&producer, start);
	let ranges = (0..RANGES).map(|i| Range {
		start: Start::Time(i * 2 + 1),
		end: Some(i * 2 + 1),
		..Default::default()
	});
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges(ranges));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending(), "everything is a miss");

	let mut filled = Vec::new();
	for _ in 0..2 {
		while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
			if fill.floor() < fill.start().group {
				continue;
			}
			while let Some(key) = fill.wanted() {
				write_filled(fill.accept(key, None), key);
			}
		}
		filled.extend(drain_groups(&mut subscriber));
	}
	filled.sort();
	assert_eq!(filled, (0..RANGES).map(|i| i * 2 + 1).collect::<Vec<_>>());
}

/// An ordered reader waits on a fill for its miss rather than skipping past it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_on_a_fill() {
	let (_producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	let mut next = || match subscriber.poll_next_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group.start),
		Poll::Pending => None,
		_ => panic!("the read ended"),
	};
	assert_eq!(next(), None, "group 0 is being filled");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("below the start is a miss");
	};
	write_filled(fill.accept(0, None), 0);
	assert_eq!(next(), Some(0));
	assert_eq!(next(), None, "group 1 is being filled");
	fill.drop_groups(1..2);
	assert_eq!(next(), Some(2));
	assert_eq!(next(), Some(3));
}

/// A fill nobody waits on any more is withdrawn: it names nothing dropped, so a later
/// reader can still ask for the same history.
#[test]
#[cfg(feature = "async")]
fn a_withdrawn_fill_names_nothing_dropped() {
	let (producer, dynamic, mut subscriber) = started_late();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(&waiter) {}
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the gap is a miss");
	};
	drop(subscriber);
	assert_eq!(fill.wanted(), None);
	drop(fill);
	assert!(drops(&producer).is_empty());
}

/// Fetch group 3 and drop it through the fill it queues, returning how the fetch ended.
fn drop_through_fill(producer: &Producer, dynamic: &Requests, drop_all: bool) -> Error {
	let consumer = producer.consume();
	let mut fetch = consumer.fetch_group(3, None);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the fill is ready");
	};
	match drop_all {
		true => fill.drop_groups(0..10),
		false => drop(fill),
	}
	match kio::Task::poll(&mut *fetch, &waiter) {
		Poll::Ready(Err(err)) => err,
		_ => panic!("the fetch fails"),
	}
}

/// A newest-first range's ranked pick looks past a group stale for it to an older one still
/// fresh, even where another range still wants the stale one: otherwise that range's lower
/// rank stands for the group the urgent range would send.
#[kio::test]
#[cfg(feature = "async")]
async fn a_ranked_range_looks_past_its_stale_group_another_range_holds() {
	let producer = track_producer("test", Info::timed());
	let live = Range::from(Start::live(Some(Duration::from_secs(1)))).with_priority(9);
	let history = Range::ALL.with_priority(1);
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([live, history]));
	let waiter = kio::Waiter::noop();
	write_group(&producer, 3);
	write_group(&producer, 4);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(None, &waiter) else {
		panic!("the newest group is read");
	};
	assert_eq!(group.start, 4);

	// Group 3 went stale behind group 4 for the live join, while group 2 lands right behind
	// group 1 now. Group 3 waits for credit, ranked by the history range.
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	write_group(&producer, 1);
	write_group(&producer, 2);
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group_above(Some(3), &waiter) else {
		panic!("group 1 still ranks by the live join");
	};
	assert_eq!(group.start, 1);
}

/// A group the source no longer has fails its fetch, and is named dropped for good only
/// once the live feed gave up on it too: a fetch answered before a late group header
/// arrives says nothing about the feed.
#[kio::test]
async fn dropped_fill_group_fails_its_fetch() {
	let producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	write_group(&producer, 5);
	assert!(matches!(
		drop_through_fill(&producer, &dynamic, true),
		Error::Stream(StreamError::NotFound)
	));
	assert!(drops(&producer).is_empty(), "the feed may still deliver 3");

	kio::clock::sim::advance(Duration::from_secs(60)).await;
	assert!(matches!(
		drop_through_fill(&producer, &dynamic, true),
		Error::Stream(StreamError::NotFound)
	));
	assert_eq!(drops(&producer), vec![3..4], "clipped to the fill");
}

/// Dropping a fill a reader still waits on names what it left as dropped.
#[kio::test]
async fn fill_dropped_unanswered_names_the_rest_dropped() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	write_group(&producer, 5);
	kio::clock::sim::advance(Duration::from_secs(60)).await;
	assert!(matches!(
		drop_through_fill(&producer, &dynamic, false),
		Error::Stream(StreamError::NotFound)
	));
	assert_eq!(drops(&producer), vec![3..4]);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_aborts_with_track() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let mut pending = consumer.fetch_group(3, None);
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(pending.await.is_err());
	drop(dynamic);
}
