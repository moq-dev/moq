//! Arrival and group order over one track, and peeking ahead of either.

use super::*;

#[test]
#[cfg(feature = "async")]
fn next_group_skips_late_arrivals() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(superseding(None)).ordered();

	// Seq 5 arrives first.
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();
	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 5);

	// Seq 3 arrives late, skipped because 3 <= 5.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	// Seq 4 arrives late and is also skipped.
	producer
		.create_empty(group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	// Seq 7 arrives and is returned, after the groups it passed are reported.
	producer
		.create_empty(group::Info { start: 7 })
		.unwrap()
		.finish()
		.unwrap();

	assert_eq!(items(&mut consumer), ["gap 3..5 (old)", "group 7", "pending"]);
}

#[test]
#[cfg(feature = "async")]
fn next_group_returns_arrivals_in_order() {
	let producer = track_producer("test", Info::timed());
	let mut consumer = producer.subscribe(replay()).ordered();
	// The keys around them were never produced.
	producer.skip_groups(0..3);
	producer.skip_groups(4..5);

	// Seq 3 arrives first, then seq 5. Both should be returned in key order.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	producer
		.create_empty(group::Info { start: 5 })
		.unwrap()
		.finish()
		.unwrap();

	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 3);

	let group = consumer
		.next_group()
		.now_or_never()
		.expect("should not block")
		.expect("would have errored")
		.expect("track should not be closed");
	assert_eq!(group.start, 5);
}

#[test]
fn skipping_another_copys_groups_preserves_arrival_bounds_and_the_last_key() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay());
	for key in [u64::MAX - 2, u64::MAX - 1] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let _finished = producer.finish().unwrap();
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(Some(u64::MAX - 2)));
	subscriber.skip_ordered(u64::MAX - 1);
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(Some(u64::MAX - 1)));
	subscriber.skip_ordered(u64::MAX);
	subscriber.skip_ordered(0);
	assert_eq!(peek(&mut subscriber, true), Poll::Ready(None));
	assert_eq!(subscriber.record().delivered.runs(), 0, "skips are not deliveries");
	assert_eq!(subscriber.take_stale().groups, 0, "duplicates are not stale skips");
	let Inner::Plain(cursor) = &subscriber.inner else {
		unreachable!()
	};
	assert_eq!(cursor.min_key, 0);
	assert_eq!(cursor.end_key, None);
	assert_eq!(cursor.index, 0);
	// Both still held, the newer first.
	assert_eq!(peek(&mut subscriber, false), Poll::Ready(Some(u64::MAX - 1)));
}

#[test]
fn an_ordered_skip_counts_only_convictions_not_delivered_elsewhere() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}
	let mut subscriber = producer.subscribe(superseding(None));
	let Poll::Ready(Ok(Some(reserved))) = subscriber.poll_peek_group(&mut Scan::next(true), &kio::Waiter::noop())
	else {
		panic!("group 3 is servable");
	};
	assert_eq!(reserved.key(), 3);
	subscriber.skip_ordered(2);
	assert_eq!(subscriber.take(reserved).unwrap().start, 3);
	assert_eq!(subscriber.take_stale().groups, 1, "only group 2 was skipped for age");
	assert_eq!(subscriber.take_stale().groups, 0, "counted once");
}

/// A peek moves no cursor, so the bounds in force at the next read decide it.
#[test]
fn changed_bounds_after_a_peek_decide_the_next_read() {
	for ordered in [false, true] {
		for raise_floor in [false, true] {
			let producer = track_producer("test", Info::timed());
			let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
			producer.skip_groups(0..1);
			for key in [1, 2] {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}
			let waiter = kio::Waiter::noop();
			assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(1)));
			if raise_floor {
				subscriber.set_range(2..);
				let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
					panic!("group 2 is inside the new floor");
				};
				assert_eq!(group.start, 2);
			} else {
				subscriber.set_range(..0);
				assert!(subscriber.poll_group(ordered, &waiter).is_pending());
				subscriber.set_range(..);
				let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
					panic!("group 1 was parked, not consumed");
				};
				assert_eq!(group.start, 1);
			}
		}
	}
}

#[test]
fn taking_a_peeked_group_does_not_substitute_after_eviction() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
		producer.skip_groups(0..1);
		producer.skip_groups(2..3);
		for key in [1, 3] {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let Poll::Ready(Ok(Some(reserved))) =
			subscriber.poll_peek_group(&mut Scan::next(ordered), &kio::Waiter::noop())
		else {
			panic!("group 1 is servable");
		};
		evict(&producer, 1);
		assert_eq!(
			subscriber.take(reserved).unwrap().start,
			1,
			"ordered={ordered}: eviction must not substitute group 3"
		);
	}
}

/// A group a widening re-offers stays owed while it is only peeked.
#[test]
fn peeking_keeps_a_re_offered_group_owed() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(replay().ordered(Order::Ascending));
	subscriber.set_range(..0);
	for key in [1, 2] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_group(false, &waiter).is_pending());
	subscriber.set_range(..);
	for _ in 0..2 {
		assert_eq!(peek(&mut subscriber, false), Poll::Ready(Some(1)));
	}
	let mut read = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(false, &waiter) {
		read.push(group.start);
	}
	assert_eq!(read, [1, 2]);
}

#[test]
fn peeking_keeps_each_orders_cursor_and_rechecks_bounds() {
	for ordered in [false, true] {
		let producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(replay());
		producer.skip_groups(0..1);
		for key in [2, 1] {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let waiter = kio::Waiter::noop();
		let first = if ordered { 1 } else { 2 };
		for _ in 0..2 {
			assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(first)));
		}
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_group(ordered, &waiter) else {
			panic!("the peeked group is still available");
		};
		assert_eq!(group.start, first);
		let second = if ordered { 2 } else { 1 };
		subscriber.set_range(..0);
		assert!(
			subscriber
				.poll_peek_group(&mut Scan::next(ordered), &waiter)
				.is_pending()
		);
		subscriber.set_range(..);
		assert_eq!(peek(&mut subscriber, ordered), Poll::Ready(Some(second)));
	}
}

/// The ordered cursor reads in key order and the arrival cursor in the subscription's
/// Group Order, each from what it holds, whichever group arrived first.
#[test]
#[cfg(feature = "async")]
fn ordered_and_arrival_cursors_are_independent() {
	for (order, first) in [(Order::Descending, 5), (Order::Ascending, 3)] {
		for arrivals in [[5, 3], [3, 5]] {
			let producer = track_producer("test", Info::timed());
			let mut ordered = producer.subscribe(replay().ordered(order)).ordered();
			let mut arrival = producer.subscribe(replay().ordered(order));
			producer.skip_groups(0..3);
			producer.skip_groups(4..5);
			for key in arrivals {
				producer
					.create_empty(group::Info { start: key })
					.unwrap()
					.finish()
					.unwrap();
			}

			let group = ordered
				.next_group()
				.now_or_never()
				.expect("should not block")
				.expect("would have errored")
				.expect("track should not be closed");
			assert_eq!(group.start, 3, "{order:?} {arrivals:?}");
			assert_eq!(arrival.assert_group().start, first, "{order:?} {arrivals:?}");
		}
	}
}

#[test]
#[cfg(feature = "async")]
fn ordered_after_arrival_reads() {
	for arrivals in [[1, 2], [2, 0]] {
		let producer = track_producer("test", Info::timed());
		let mut sub = producer.subscribe(replay());
		let write = |key| {
			producer
				.create_empty(group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap()
		};
		for key in arrivals {
			write(key);
			assert_eq!(sub.assert_group().start, key);
		}
		let mut ordered = sub.ordered();
		if !arrivals.contains(&1) {
			write(1);
		}
		producer.drop_groups(3..4);
		write(4);
		assert_eq!(held_next(&mut ordered), Some(Err(3..4)));
		assert_eq!(held_next(&mut ordered), Some(Ok(4)));
	}
}

#[test]
#[cfg(feature = "async")]
fn ordered_after_arrival_preserves_a_gap_before_a_retired_stale_group() {
	let producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
	let mut sub = producer.subscribe(replay().with_range(0..3));
	write_group(&producer, 0);
	assert_eq!(sub.assert_group().start, 0);
	producer.drop_groups(1..2);
	// Group 3 ends group 2, and the live edge puts it past max age outside the window.
	for key in [2, 3, 2000] {
		write_group(&producer, key);
	}
	assert!(drain_groups(&mut sub).is_empty());
	assert_eq!(held_next(&mut sub.ordered()), Some(Err(1..2)));
}
