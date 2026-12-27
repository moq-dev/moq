//! What a widened budget takes back from the groups a reader skipped as stale.

use super::*;

/// A widened budget re-offers the cached groups the cursor skipped as stale, newest
/// first by default, and never a group it already handed out.
#[test]
fn a_widened_budget_reoffers_what_it_skipped_as_stale() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = session().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge.
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		vec![2, 1],
		"newest first, never 0, 3, or 4 again"
	);
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
}

/// A group skipped as stale under the current budget is not one the subscriber may still
/// hand out, until the budget widens past the one it was judged under.
#[test]
fn a_stale_skip_may_be_taken_only_once_the_budget_widens() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = session().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	assert!(!subscriber.taking().may_take(0), "handed out");
	assert!(!subscriber.taking().may_take(1), "skipped as stale under this budget");
	assert!(subscriber.taking().may_take(5), "not arrived yet");

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert!(subscriber.taking().may_take(1), "a wider budget offers it again");
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
	assert!(!subscriber.taking().may_take(1), "handed out");
}

/// A stale skip stays one the subscriber may not hand out once the groups that convicted
/// it leave the cache: the walk passed it, and only a widening offers it again.
#[test]
fn a_stale_skip_may_not_be_taken_once_its_successors_leave() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = session().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	evict(&producer, 3);
	evict(&producer, 4);
	assert!(!subscriber.taking().may_take(1), "skipped, and no wider budget yet");
	assert!(!subscriber.taking().may_take(2), "skipped, and no wider budget yet");

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert!(subscriber.taking().may_take(1), "a wider budget offers it again");
}

/// A widening owes a stale skip whether or not the pool evicted it meanwhile: one it lost
/// is asked of the fills, as any lost group a reader has yet to take is.
#[test]
fn a_widening_asks_again_for_a_lost_stale_skip() {
	let read = |lost: bool, forgotten: bool| {
		let mut producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let narrow = session().with_max(Duration::from_millis(1500));
		let mut subscriber = producer.subscribe(narrow.clone());
		append_at(&mut producer, 0);
		assert_eq!(drain(&mut subscriber), vec![0]);
		for millis in [1000, 2000, 3000, 6000] {
			append_at(&mut producer, millis);
		}
		assert_eq!(drain(&mut subscriber), vec![4, 3]);
		if lost {
			producer.evict(1);
			producer.evict(2);
			if forgotten {
				producer.forget_lost();
			}
		}
		// A hand-out can fold the gap even when the eviction log forgot it.
		append_at(&mut producer, 7000);
		assert_eq!(drain(&mut subscriber), vec![5]);
		subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
		let mut fills = Vec::new();
		let mut read = drain(&mut subscriber);
		while serve_fills(&requests, &mut fills, 1) > 0 {
			read.extend(drain(&mut subscriber));
		}
		read.sort();
		read
	};
	assert_eq!(read(false, false), [1, 2]);
	assert_eq!(read(true, false), [1, 2], "the lost skip is asked again");
	assert_eq!(read(true, true), [1, 2], "even after the pool forgets it");
}

/// Re-offered under a budget the track's max age bounds, a group still stale there is
/// final: the subscriber may not hand it out, though its skip is no longer recorded, nor
/// once the groups that convicted it leave the cache.
#[test]
fn a_stale_skip_at_the_max_age_bound_may_not_be_taken() {
	let info = Info::timed().with_max_age(Duration::from_millis(1500));
	let mut producer = track_producer("test", info);
	let narrow = Subscription::default().with_max(Duration::from_secs(1));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new(), "still stale at the bound");
	assert!(!subscriber.taking().may_take(1));
	assert!(!subscriber.taking().may_take(2));
	evict(&producer, 3);
	evict(&producer, 4);
	assert!(!subscriber.taking().may_take(1));
	assert!(!subscriber.taking().may_take(2));
}

/// An ascending subscription gets the re-offer lowest first.
#[test]
fn an_ascending_widening_reoffers_lowest_first() {
	let mut producer = track_producer("test", Info::timed());
	for millis in [0, 1000, 2000, 5000] {
		append_at(&mut producer, millis);
	}
	let narrow = Subscription::default()
		.with_max(Duration::from_millis(1500))
		.ordered(Order::Ascending);
	let mut subscriber = producer.subscribe(narrow.clone());
	assert_eq!(drain(&mut subscriber), vec![2, 3]);
	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![0, 1]);
}

/// A widening that covers only the newer of two skipped groups hands it out without
/// folding the older one into the delivered floor: a further widening still owes it.
#[test]
fn a_partial_widening_keeps_the_older_skip_owed() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = session().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 4000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![3, 2]);
	for millis in [5000, 6000, 9000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![6, 5]);

	// Group 4 reaches 6s, 3s behind the 9s edge; group 1 reaches 2s, 7s behind.
	subscriber
		.update(narrow.clone().with_max(Duration::from_secs(4)))
		.unwrap();
	assert_eq!(drain(&mut subscriber), vec![4]);
	subscriber.update(narrow.with_max(Duration::from_secs(10))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![1]);
}

/// Handing out the newest group a widened range owes never folds the older ones it still
/// owes into the delivered floor before they are judged: a later budget widening gets the
/// ones judged stale.
#[test]
fn a_newest_first_range_reoffer_keeps_the_older_owed_groups() {
	let mut producer = track_producer("test", Info::timed());
	for millis in [0, 1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	let narrow = Subscription::default().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	subscriber.set_range(3..5);
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	for millis in [20_000, 40_000] {
		append_at(&mut producer, millis);
	}

	subscriber.set_range(0..);
	// Groups 0 through 2 reach 3s at most, far behind the 40s edge.
	assert_eq!(drain(&mut subscriber), vec![6, 5]);
	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![2, 1, 0]);
}

/// How many runs of skipped groups `subscriber` holds.
fn skipped_runs(subscriber: &Subscriber) -> usize {
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	cursor.record.skipped.runs()
}

/// The groups handed out around a skipped one aging past the budget does not fold it in
/// with them: a widening still owes it.
#[test]
fn a_skipped_group_outlives_the_fold_of_its_neighbours() {
	let mut producer = track_producer("test", Info::timed());
	let narrow = session().with_max(Duration::from_millis(1500));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), vec![0]);
	for millis in [1000, 2000, 3000, 6000] {
		append_at(&mut producer, millis);
	}
	assert_eq!(drain(&mut subscriber), vec![4, 3]);
	// Groups 3 and 4 are past the budget now, which would write off the gap below them.
	for millis in [20_000, 40_000] {
		append_at(&mut producer, millis);
		assert_eq!(drain(&mut subscriber).len(), 1);
	}
	assert_eq!(subscriber.delivered_runs(), 1, "the fold can pass dormant skips");

	subscriber.update(narrow.with_max(Duration::from_secs(60))).unwrap();
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
}

/// A group skipped at the track's max age bound is final: no widening passes the bound, so
/// the cursor keeps no record of it and its gap folds as the groups above it age out.
#[test]
fn a_skip_at_the_max_age_bound_folds_into_the_floor() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	for millis in [0, 1000, 2000] {
		append_at(&mut producer, millis);
	}
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
	assert_eq!(skipped_runs(&subscriber), 0);
	append_at(&mut producer, 3000);
	assert_eq!(drain(&mut subscriber), vec![3]);
	assert_eq!(subscriber.delivered_runs(), 1, "the gap at group 0 folded");
}

/// The run limit retires only old exceptions. A widening must not replay
/// the interleaved keys that were really handed out.
#[test]
fn a_widening_past_the_skip_limit_retries_only_exact_exceptions() {
	let mut producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let narrow = Subscription::default().with_max(Duration::from_millis(1));
	let mut subscriber = producer.subscribe(narrow.clone());
	append_at(&mut producer, 0);
	assert_eq!(drain(&mut subscriber), [0]);
	let Inner::Plain(cursor) = &mut subscriber.inner else {
		unreachable!()
	};
	// Seed the same sparse verdicts a long-lived reader accumulates, with no
	// cache or eviction history left. Keep the widening small.
	for i in 0..crate::ledger::MAX_RUNS as u64 + 2 {
		cursor
			.record
			.skipped
			.insert(2 * i + 1, Duration::from_millis(if i < 4 { 1 } else { 50 }));
		cursor.record.delivered.insert(2 * i + 2);
	}
	cursor.record.delivered.fold_below(10, cursor.filter.window.groups());
	assert_eq!(skipped_runs(&subscriber), crate::ledger::MAX_RUNS);
	write_sized(producer.create_empty(group::Info { start: 10 }).map(Some), 10, 1);
	subscriber.update(narrow.with_max(Duration::from_millis(10))).unwrap();
	let mut read = drain(&mut subscriber);
	let mut fills = Vec::new();
	while serve_fills(&requests, &mut fills, 1) > 0 {
		read.extend(drain(&mut subscriber));
	}
	read.sort();
	assert_eq!(read, [5, 7]);
}
