//! What readers ask of a track: aggregated subscriptions, updates, and departures.

use super::*;

/// A session's read of history the track already reached asks nothing of the publisher, and still
/// doesn't once it asks for less. Only asking for more joins the demand.
#[test]
fn a_history_read_asking_for_less_stays_out_of_the_demand() {
	let producer = track_producer("test", Info::timed());
	producer
		.create_empty(group::Info { start: 10 })
		.unwrap()
		.finish()
		.unwrap();
	let history = |start: u64, end: u64| {
		let range = Range {
			start: Start::Time(start),
			end: Some(end),
			..Default::default()
		};
		as_session(Subscription {
			placed: [(0, start)].into(),
			..Subscription::default().with_ranges([range])
		})
	};
	let mut reader = producer.subscribe(history(2, 5));
	assert!(producer.subscription().is_none());
	reader.update(history(5, 5)).unwrap();
	assert!(producer.subscription().is_none(), "narrowing asked the publisher");
	reader.update(history(5, 12)).unwrap();
	assert!(
		producer.subscription().is_some(),
		"a group past the newest is the publisher's to make"
	);
}

/// A group a cursor admits is owed to it before the cursor picks it up, and to nobody once
/// the cursor took it and let it go.
#[test]
fn a_group_a_cursor_waits_for_is_owed_until_taken_and_left() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_ranges([Range::groups(1..2)]));
	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	assert_eq!(
		producer.owed_groups(0..3).len(),
		1,
		"the cursor has not picked it up yet"
	);

	let Poll::Ready(Ok(Some(taken))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("the cursor never took the group");
	};
	assert_eq!(producer.owed_groups(0..3).len(), 1, "its reader holds it");
	drop(taken);
	assert!(producer.owed_groups(0..3).is_empty(), "its reader left");
}

/// A finished group is owed to nobody, though a reader still holds it: nothing more
/// arrives for it.
#[test]
fn a_finished_group_is_owed_to_nobody() {
	let producer = track_producer("test", Info::timed());
	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
		.unwrap();
	let _reader = group.consume();
	assert_eq!(producer.owed_groups(0..3).len(), 1, "its reader holds it");
	group.finish().unwrap();
	assert!(producer.owed_groups(0..3).is_empty(), "it finished");
}

#[test]
fn optional_age_keeps_publisher_metadata_and_local_policy_separate() {
	assert_eq!(Info::default().max_age, Some(Duration::ZERO));
	assert_eq!(Info::timed().max_age, None);
	for age in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))] {
		let producer = track_producer_capped("optional", Info::timed().with_max_age(age), Duration::from_secs(1));
		assert_eq!(producer.info.max_age, age);
		assert_eq!(producer.subscribe(None).info().max_age, age);
		assert_eq!(
			producer.state.read().max_age_bound(),
			Some(age.unwrap_or(Duration::MAX).min(Duration::from_secs(1)))
		);
	}
}

#[test]
fn origin_cache_duration_clamps_max_age() {
	// A publisher asking to keep groups for a minute is capped to the origin's 1s
	// ceiling; a publisher already below the ceiling is left alone (it's a min).
	let capped = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_secs(60)),
		Duration::from_secs(1),
	);
	assert_eq!(capped.state.read().max_age_bound(), Some(Duration::from_secs(1)));
	assert_eq!(capped.subscribe(None).info().max_age, Some(Duration::from_secs(60)));

	let under = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_millis(500)),
		Duration::from_secs(1),
	);
	assert_eq!(under.state.read().max_age_bound(), Some(Duration::from_millis(500)));
}

/// The origin ceiling clamps the media-timestamp budget only; wall-clock
/// reclamation belongs to the pool's LRU window, not the ceiling.
#[test]
fn origin_cache_duration_does_not_wall_evict() {
	let producer = track_producer_capped(
		"test",
		Info::timed().with_max_age(Duration::from_secs(60)),
		Duration::from_secs(1),
	);
	producer.append_next().unwrap().finish().unwrap(); // seq 0

	// Far past the ceiling in wall time, but inside the pool's LRU window.
	elapse(&producer, Duration::from_secs(2));
	producer.append_next().unwrap().finish().unwrap(); // seq 1

	let state = producer.state.read();
	assert_eq!(live_groups(&state), 2);
}

#[test]
fn max_delay_aggregate_clamps_across_subscribers() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));

	// The aggregate takes the max, then clamps once. Equivalent to clamping each
	// subscriber first, since `min` distributes over `max`.
	let _a = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	let _b = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));

	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));
}

/// The publisher enforces its own max age, so the demand asked of it is the subscribers'
/// own, and a request asks for the same before and after its info lands.
#[kio::test]
#[cfg(feature = "async")]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
async fn the_aggregate_is_not_clamped_to_the_publisher_max_age() {
	let broadcast = broadcast::Info {
		cache_duration: Some(Duration::from_secs(30)),
		..Default::default()
	}
	.produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut waiting = std::pin::pin!(
		consumer
			.track("test")
			.unwrap()
			.subscribe(Subscription::default().with_max(Duration::from_secs(60)))
	);
	assert!(futures_util::poll!(waiting.as_mut()).is_pending());
	let request = dynamic.requested_track().await.unwrap();
	// Capped by the local ceiling alone.
	let before = request.subscription().unwrap().max_age();
	assert_eq!(before, Some(Duration::from_secs(30)));

	let producer = request.accept(Info::timed().with_max_age(Duration::from_secs(2)));
	assert_eq!(producer.subscription().unwrap().max_age(), before);
	assert_eq!(producer.state.read().max_age_bound(), Some(Duration::from_secs(2)));
	// A session's tail still waits for a late group no longer than the publisher keeps it,
	// even for a subscriber that defers to the max age alone.
	assert_eq!(producer.tail_grace(Duration::from_secs(60)), Duration::from_secs(2));
	assert_eq!(producer.tail_grace(Duration::MAX), Duration::from_secs(2));
	waiting.await.unwrap();
}

/// A ceiling that doesn't lower an unbounded demand leaves it unbounded: a huge one
/// (`Some(Duration::MAX)`) must not reach the wire as a value no version can carry.
#[kio::test]
#[cfg(feature = "async")]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
async fn a_huge_ceiling_keeps_an_unbounded_demand_unbounded() {
	let broadcast = broadcast::Info {
		cache_duration: Some(Duration::MAX),
		..Default::default()
	}
	.produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let unbounded = Subscription::default().with_max(None);
	let mut waiting = std::pin::pin!(consumer.track("test").unwrap().subscribe(unbounded));
	assert!(futures_util::poll!(waiting.as_mut()).is_pending());
	let request = dynamic.requested_track().await.unwrap();
	assert_eq!(request.subscription().unwrap().max_age(), None);
	let _ = request.accept(Info::timed());
	waiting.await.unwrap();
}

#[test]
fn churned_subscribers_do_not_accumulate() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let _steady = producer.subscribe(None);

	// Departures remove their contribution even when nobody polls the aggregate.
	for _ in 0..100 {
		drop(producer.subscribe(None));
		drop(consumer.subscribe(None));
	}

	// Only the steady reader remains registered.
	let subs = producer.state.read().subscriptions.clone();
	let len = subs.lock().len();
	assert_eq!(len, 1, "departed subscribers accumulated");
}

#[test]
fn departures_release_demand_after_a_peak() {
	let mut producer = track_producer("test", Info::timed());
	let waiter = kio::Waiter::noop();
	let _steady = producer.subscribe(None);
	assert!(producer.poll_subscription_changed(&waiter).is_ready());

	// A departed burst leaves no demand, even when its preferences matched the steady reader.
	drop((0..1000).map(|_| producer.subscribe(None)).collect::<Vec<_>>());
	for _ in 0..100 {
		drop(producer.subscribe(None));
		assert!(producer.poll_subscription_changed(&waiter).is_pending());

		let subs = producer.state.read().subscriptions.clone();
		assert_eq!(subs.lock().len(), 1, "departed demand survived");
	}
}

#[test]
#[cfg(feature = "async")]
fn subscriber_control_updates_while_read_future_is_pending() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let control = subscriber.control();

	let mut recv = Box::pin(subscriber.recv_group());
	assert!(recv.as_mut().now_or_never().is_none());

	control.update(Subscription::default().prioritized(7)).unwrap();

	let aggregate = producer.subscription().expect("expected an active subscription");
	assert_eq!(aggregate.policy().priority, 7);
}

#[test]
fn dropped_subscriber_leaves_no_ghost_in_aggregate() {
	// Regression (#2351): a departed subscriber must not keep contributing its
	// last subscription to the aggregate. When it did, a relay's linger loop
	// never observed the track going idle, and an identical viewer reconnecting
	// within the linger window was reset when the stale timer fired.
	let mut producer = track_producer("test", Info::timed());
	let a = producer.subscribe(Subscription::default().prioritized(5));

	// Prime the change cursor: the aggregate currently has one subscriber.
	let waiter = kio::Waiter::noop();
	assert!(
		matches!(producer.poll_subscription_changed(&waiter), Poll::Ready(Ok(Some(_)))),
		"one live subscriber should aggregate to Some",
	);

	// The only subscriber leaves.
	drop(a);

	// The aggregate must report the drop to None, not the ghost's last value.
	assert!(
		matches!(producer.poll_subscription_changed(&waiter), Poll::Ready(Ok(None))),
		"a dropped subscriber must not linger in the aggregate",
	);

	// And the snapshot used by the linger loop must agree.
	assert!(
		producer.subscription().is_none(),
		"snapshot must exclude a dropped subscriber",
	);
}

#[test]
fn dropped_subscriber_wakes_the_aggregate() {
	// The value being right isn't enough: nothing re-polls the aggregate on its
	// own, so the drop has to wake the waiter. A subscriber contributing demand
	// takes `kio::Consumer::poll`'s Ready path, which registers no waiter, so
	// the departure needs the closed waiter armed explicitly. Without it a relay
	// never learns the last viewer left and holds the upstream subscription (and
	// the upstream's viewer count) open forever.
	use std::sync::atomic::{AtomicBool, Ordering};

	let mut producer = track_producer("test", Info::timed());
	let a = producer.subscribe(Subscription::default().prioritized(5));

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));

	// Prime the cursor, then confirm the next poll parks.
	assert!(matches!(
		producer.poll_subscription_changed(&waiter),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(
		producer.poll_subscription_changed(&waiter).is_pending(),
		"the aggregate is unchanged, so this poll must park",
	);
	assert!(!woken.load(Ordering::SeqCst), "nothing happened yet");

	drop(a);
	assert!(
		woken.load(Ordering::SeqCst),
		"the last subscriber leaving must wake the aggregate watcher",
	);
}

#[test]
fn widest_subscriber_update_wakes_the_aggregate() {
	// The value counterpart of the drop above. A subscriber that widens the
	// fold takes the Ready path too, so its next update registered no waiter.
	// A relay whose upstream cap came from a downstream reader then never
	// learned that the reader lifted it, and the groups parked upstream never
	// resumed: every session stayed up and nothing flowed.
	use std::sync::atomic::{AtomicBool, Ordering};

	let mut producer = track_producer("test", Info::timed());
	let _narrow = producer.subscribe(Subscription::default().with_end(4));
	let mut wide = producer.subscribe(Subscription::default());

	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));

	assert!(matches!(
		producer.poll_subscription_changed(&waiter),
		Poll::Ready(Ok(Some(_)))
	));
	assert!(producer.poll_subscription_changed(&waiter).is_pending());
	assert!(!woken.load(Ordering::SeqCst), "nothing happened yet");

	wide.update(Subscription::default().with_end(6)).unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the widest subscriber changing must wake the aggregate watcher",
	);
	match producer.poll_subscription_changed(&waiter) {
		Poll::Ready(Ok(Some(sub))) => assert_eq!(sub.end(), Some(6)),
		other => panic!("expected the narrowed aggregate, got {other:?}"),
	}
}

#[test]
#[cfg(feature = "async")]
fn request_and_dynamic_share_weak_track_demand() {
	let request = Request::new(Arc::new(broadcast::Info::default()), "demand");
	let dynamic = request.requests();
	let demand = request.demand();
	let consumer = request.consume();
	assert!(!demand.is_wanted(), "a bare handle is not demand");
	let query = consumer.info();
	assert!(demand.is_wanted());
	assert!(dynamic.demand().is_wanted());
	drop(query);
	assert!(!demand.is_wanted());
	let producer = request.accept(Info::timed());
	assert_eq!(producer.demand().name(), demand.name());
	drop(producer);
	drop(dynamic);
	assert!(matches!(
		demand.clone().wanted_changed().now_or_never(),
		Some(Err(Error::Dropped))
	));
}

/// Every fetch that joined a fill counts as its demand, and the last to leave
/// withdraws it.
#[test]
fn fill_demand_counts_every_joined_caller() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let first = consumer.fetch_group(3, None);
	let second = consumer.fetch_group(3, None);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("one fill for both fetches");
	};
	assert!(dynamic.poll_requested_fill(&waiter).is_pending(), "the second joined");
	assert_eq!((fill.start(), fill.end()), (Position::group(3), 4));
	assert_eq!(fill.wanted(), Some(3));
	drop(first);
	assert!(fill.poll_withdrawn(&waiter).is_pending());
	drop(second);
	assert!(fill.poll_withdrawn(&waiter).is_ready());
	assert_eq!(fill.wanted(), None);
	drop(fill);
	assert!(
		!producer.state.read().data.drops.map.contains_key(&3),
		"a withdrawn fill records nothing"
	);
}
