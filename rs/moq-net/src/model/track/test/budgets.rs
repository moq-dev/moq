//! A reader's max delay: which groups go stale, and when a parked read hears of it.

use super::*;

#[test]
fn a_missing_group_uses_the_subscription_grace() {
	let producer = track_producer("test", None);
	producer.received();
	let budget = Duration::from_millis(50);
	let _sub = producer.subscribe(Subscription::default().with_max(budget));
	let feed = producer.consume();
	let waiter = kio::Waiter::noop();
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	assert!(feed.poll_group(0, &waiter).is_pending());
	assert!(feed.poll_group(u64::MAX, &waiter).is_pending());
	elapse(&producer, budget / 2);
	assert!(feed.poll_group(0, &waiter).is_pending());
	elapse(&producer, budget / 2);
	assert!(matches!(feed.poll_group(0, &waiter), Poll::Ready(Ok(None))));
}

#[test]
fn max_delay_clamped_to_cache() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));

	// A max delay budget beyond the cache is capped in the aggregate; a group can't be
	// waited for longer than the cache keeps it. The subscriber's own preference
	// is stored verbatim, so what it asked for stays readable.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(subscriber.subscription().max_age(), Some(Duration::from_secs(10)));
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	// A budget within the cache is left alone, and ZERO (skip immediately) stays ZERO.
	subscriber
		.update(Subscription::default().with_max(Duration::from_millis(500)))
		.unwrap();
	assert_eq!(
		producer.subscription().unwrap().max_age(),
		Some(Duration::from_millis(500))
	);

	subscriber
		.update(Subscription::default().with_max(Duration::ZERO))
		.unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::ZERO));
}

#[test]
fn max_delay_clamped_via_every_update_path() {
	let producer = track_producer_capped("test", Info::timed(), Duration::from_secs(2));
	let over = Subscription::default().with_max(Duration::from_secs(10));

	// The clamp lives in the aggregation, so it applies no matter which entry point
	// wrote the raw preference. Previously only `Subscriber::update` clamped.
	let mut subscriber = producer.subscribe(over.clone());
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	subscriber.control().update(over.clone()).unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));

	subscriber.update(over).unwrap();
	assert_eq!(producer.subscription().unwrap().max_age(), Some(Duration::from_secs(2)));
}

#[test]
#[cfg(feature = "async")]
fn real_time_skips_a_backlog_to_the_live_edge() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// The default budget is REAL_TIME: a subscriber joining a track that already
	// holds five seconds of history takes the live edge, not the history. This is
	// the ceiling a takeover backlog runs into.
	let mut subscriber = producer.subscribe(None);
	assert_eq!(drain(&mut subscriber), vec![4]);

	// And it stays caught up: the next group is live when it lands.
	append_at(&mut producer, 5000);
	assert_eq!(drain(&mut subscriber), vec![5]);
}

/// A caught-up reader who pauses gets the whole backlog that landed meanwhile: skipping any of
/// it would save no waiting. Either order, with groups landing out of order too.
#[test]
#[cfg(feature = "async")]
fn a_paused_reader_gets_every_group_that_landed_meanwhile() {
	for (order, want) in [
		(Order::Descending, vec![5, 4, 3, 2, 1]),
		(Order::Ascending, vec![1, 2, 3, 4, 5]),
	] {
		let mut producer = track_producer("test", Info::timed());
		append_at(&mut producer, 0);
		let mut subscriber = producer.subscribe(Subscription::default().ordered(order));
		assert_eq!(drain(&mut subscriber), vec![0]);
		for second in 1..6 {
			append_at(&mut producer, second * 1000);
		}
		let _finished = producer.finish().unwrap();
		for key in want {
			let mut group = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(group.start, key, "{order:?}");
			assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());
			assert!(group.read_frame().now_or_never().unwrap().unwrap().is_none(), "whole");
		}
		assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());
	}
}

/// A wire publisher's budget still sheds the backlog its peer fell behind on.
#[test]
#[cfg(feature = "async")]
fn a_session_sheds_a_backlog_after_catching_up() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let mut subscriber = producer.subscribe(session());
	assert_eq!(drain(&mut subscriber), vec![0]);
	for second in 1..6 {
		append_at(&mut producer, second * 1000);
	}
	assert_eq!(drain(&mut subscriber), vec![5]);
}

/// An overtaken group is given up only where its reader would wait: one with nothing yet is
/// skipped, and one cut short of its end is read as far as it goes, then lost.
#[test]
#[cfg(feature = "async")]
fn an_overtaken_group_is_read_until_it_would_block() {
	for order in [Order::Descending, Order::Ascending] {
		let mut producer = track_producer("test", Info::timed());
		let mut subscriber = producer.subscribe(Subscription::default().ordered(order));
		let _empty = producer.create_empty(group::Info { start: 0 }).unwrap();
		let mut partial = producer.create_empty(group::Info { start: 1 }).unwrap();
		for at in [1, 2] {
			partial
				.write_frame(Frame::new(Timestamp::from_millis(at).unwrap(), &b"x"[..]))
				.unwrap();
		}
		append_at(&mut producer, 1000);

		let mut got = Vec::new();
		while let Some(Ok(Some(mut group))) = subscriber.recv_group().now_or_never() {
			let mut frames = 0;
			let end = loop {
				match group.read_frame().now_or_never().expect("never blocks") {
					Ok(Some(_)) => frames += 1,
					Ok(None) => break None,
					Err(err) => break Some(err),
				}
			};
			assert_eq!(
				matches!(end, Some(Error::Stream(StreamError::Old))),
				group.start == 1,
				"{order:?}"
			);
			got.push((group.start, frames));
		}
		got.sort();
		assert_eq!(got, [(1, 2), (2, 1)], "{order:?}");
	}
}

/// The publisher's max age bounds what a reader gets whatever it takes to read it.
#[test]
#[cfg(feature = "async")]
fn the_publishers_max_age_sheds_a_buffered_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(1500)));
	let mut subscriber = producer.subscribe(None);
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}
	// Group 2 may present until group 3 starts, a second behind the edge.
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

#[test]
#[cfg(feature = "async")]
fn a_newer_edge_changes_an_active_catch_up() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}
	// Oldest first, so the catch-up starts behind the edge.
	let mut subscriber = producer.subscribe(session().with_max(Duration::from_secs(1)).ordered(Order::Ascending));
	assert_eq!(
		subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		3
	);

	// Group 4 was the edge at the first delivery. Advancing twice puts it outside
	// the budget before the subscriber asks for another group.
	append_at(&mut producer, 5000);
	append_at(&mut producer, 10000);
	assert_eq!(drain(&mut subscriber), vec![5, 6]);
}

#[test]
#[cfg(feature = "async")]
fn a_growing_edge_changes_an_active_catch_up() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"a"),
	))
	.unwrap();

	// Oldest first, so the catch-up starts behind the edge.
	let mut subscriber = producer.subscribe(session().with_max(Duration::from_secs(2)).ordered(Order::Ascending));
	assert_eq!(
		subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap().start,
		0
	);

	// The edge is still the same group, but its newest presentation moved far
	// enough that group 1 has fallen out of range.
	edge.write_frame(Frame::new(
		Timestamp::from_millis(5000).unwrap(),
		bytes::Bytes::from_static(b"b"),
	))
	.unwrap();
	assert_eq!(drain(&mut subscriber), vec![2]);
}

#[test]
#[cfg(feature = "async")]
fn a_budget_admits_groups_within_it() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// Two seconds of tolerance keeps the groups presenting within 2s of the live
	// edge (2s, 3s, 4s) and drops the two below it. Group 1 reaches exactly 2s behind
	// the edge, and the reach bound is exclusive, so every frame it could hold is
	// already past the budget.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(2)));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

/// A fetch under the publisher's max age parks on its deadlines even when it returns a
/// cached group at once. Fetches that finish must not leave their deadlines indexed for as
/// long as the track lives.
#[test]
#[cfg(feature = "async")]
fn departed_budgets_leave_no_deadlines_behind() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(1_500)));
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}
	let consumer = producer.consume();
	for _ in 0..1_000 {
		let group = consumer.fetch_group(2, None).now_or_never().unwrap().unwrap();
		assert_eq!(group.start, 2);
	}
	let cache = producer.state.read().cache.clone();
	let (media, wall) = cache.wakes().deadlines_indexed();
	assert!(
		media <= 32 && wall <= 32,
		"{media} media and {wall} wall deadlines indexed"
	);
}

#[test]
#[cfg(feature = "async")]
fn a_budget_reaches_back_over_the_cache() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// The default zero budget calls every non-latest group stale, so a subscription
	// that says nothing joins at the live edge.
	let mut live = producer.subscribe(None);
	assert_eq!(drain(&mut live), vec![4]);

	// Two seconds of tolerance covers the groups presenting within 2s of the live
	// edge, so the same join is handed the head of what it can still use. One bound
	// decides both what is sent and what is expired, so a subscriber is never sent
	// history it would discard on arrival.
	let budget = Subscription::default().with_max(Duration::from_secs(2));
	let mut subscriber = producer.subscribe(budget);
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

#[test]
#[cfg(feature = "async")]
fn a_named_start_delivers_its_history_in_full() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..5 {
		append_at(&mut producer, second * 1000);
	}

	// A named start is a floor for history: every group from it, however far behind the
	// live edge.
	let mut subscriber = producer.subscribe(Subscription::default().with_start(1));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2, 1]);
	let mut subscriber = producer.subscribe(Subscription::default().with_start(3));
	assert_eq!(drain(&mut subscriber), vec![4, 3]);

	// Only a live join's budget decides how far back it reaches.
	let mut subscriber = producer.subscribe(within(Duration::from_secs(2), None));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
}

#[test]
#[cfg(feature = "async")]
fn a_late_lower_group_within_the_budget_is_delivered() {
	let producer = track_producer("test", Info::timed());
	for (key, millis) in [(5, 1000), (6, 2000), (7, 3000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
		group.finish().unwrap();
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(5)));
	assert_eq!(drain(&mut subscriber), vec![7, 6, 5]);

	// Arriving below everything already delivered is not what makes content stale:
	// the budget is the only gate, and this straggler's timestamp is within it. A
	// consumer that needs key order reorders (or drops) it itself.
	let mut late = producer.create_empty(group::Info { start: 4 }).unwrap();
	late.write_frame(Frame::new(
		Timestamp::from_millis(500).unwrap(),
		bytes::Bytes::from_static(b"late"),
	))
	.unwrap();
	late.finish().unwrap();
	assert_eq!(drain(&mut subscriber), vec![4]);
}

#[test]
#[cfg(feature = "async")]
fn drift_is_measured_in_presentation_time_not_arrival_time() {
	let mut producer = track_producer("test", Info::timed());
	// A relay ingesting a backlog creates every group at once, so arrival time says
	// they are all equally fresh. Their timestamps say otherwise, which is the whole
	// point of measuring in presentation time.
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut subscriber), vec![3, 2, 1]);
}

#[test]
#[cfg(feature = "async")]
fn a_stamped_successor_expires_an_unstamped_group() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let _open = producer.append_next().unwrap(); // seq 0 stalls before its first frame

	append_at(&mut producer, 1000); // seq 1 proves the live feed moved on

	// The candidate needs no timestamp of its own: its reach is where its stamped
	// successor begins, which the zero budget already puts out of range.
	assert_eq!(drain(&mut subscriber), vec![1]);
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_group_expires_while_its_first_frame_is_stalled() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let _writer_1 = producer.append_next().unwrap();

	let mut stalled = subscriber.recv_group().await.unwrap().expect("stalled group");
	let pending = kio::clock::sim::spawn(async move { stalled.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(
		!pending.is_finished(),
		"the empty live edge still waits for its first frame"
	);

	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);

	// The producer never finished it, so even an empty prefix is not the group.
	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the held group fails: {result:?}"
	);
}

/// A first timestamp on a *newer* group can convict a held one, so the held reader has
/// to be woken by it. The conviction needs a group beyond the held one's successor:
/// a group is bounded by where its successor begins, so the successor itself never
/// proves it stale.
#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_group_wakes_when_a_newer_group_gets_its_first_timestamp() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), bytes::Bytes::from_static(b"old")))
		.unwrap();

	// Group 1 bounds group 0's reach at 1s.
	append_at(&mut producer, 1000);

	let mut held = subscriber.recv_group().await.unwrap().expect("old group");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut live = producer.append_next().unwrap();
	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "the newer group has no timestamp yet");

	// 2s edge against group 0's 1s reach: a full second past the budget.
	live.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"live"),
	))
	.unwrap();
	kio::clock::sim::yield_now().await;

	assert!(pending.is_finished(), "the new presentation edge wakes the held reader");
	// Drained but never finished, so the budget fails the group.
	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the held group fails: {result:?}"
	);
}

/// A later tail can tighten the bound across an empty group without advancing the edge.
#[test]
fn a_tail_wakes_a_parked_read_across_an_empty_group() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));
	let _head = producer.append_next().unwrap();
	let (flag, waiter) = Flag::waiter();
	let Poll::Ready(Ok(Some(mut held))) = subscriber.poll_recv_group(&waiter) else {
		panic!("missing head")
	};
	producer.append_next().unwrap().finish().unwrap();
	let mut tail = producer.append_next().unwrap();
	tail.start_at(1).unwrap();
	append_at(&mut producer, 2000);
	assert!(held.poll_read_frame(&waiter).is_pending());
	flag.take();
	tail.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]))
		.unwrap();
	assert!(flag.take());
	assert!(matches!(
		held.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
}

/// An appended group wakes only the parked reads whose expiry it crosses, plus the
/// newest, whose successor it is. A 2s audio backlog at 400 groups/s parks ~800 reads,
/// and waking every one per append pins a publisher's runtime.
#[test]
fn an_append_wakes_only_the_parked_reads_it_expires() {
	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}

	const FRAME: u64 = 2500; // micros, one Opus frame per group
	const PARKED: u64 = 64;
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(200))
			.ordered(Order::Ascending),
	);
	// Left open, so every read parks instead of ending.
	let _open: Vec<_> = (0..PARKED)
		.map(|i| {
			let mut group = producer.append_next().unwrap();
			group
				.write_frame(Frame::new(
					Timestamp::from_micros(i * FRAME).unwrap(),
					bytes::Bytes::from_static(b"x"),
				))
				.unwrap();
			group
		})
		.collect();

	let counts: Vec<_> = (0..PARKED)
		.map(|_| Arc::new(Count(std::sync::atomic::AtomicUsize::new(0))))
		.collect();
	let waiters: Vec<_> = counts
		.iter()
		.map(|count| kio::Waiter::new(std::task::Waker::from(count.clone())))
		.collect();
	let mut held: Vec<_> = waiters
		.iter()
		.map(|waiter| {
			let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(waiter) else {
				panic!("every group is cached");
			};
			assert!(matches!(group.poll_read_frame(waiter), Poll::Ready(Ok(Some(_)))));
			group
		})
		.collect();
	for (group, waiter) in held.iter_mut().zip(&waiters) {
		assert!(group.poll_read_frame(waiter).is_pending(), "nothing is stale yet");
	}
	for count in &counts {
		count.0.store(0, Ordering::SeqCst);
	}

	// Read `i` can reach its successor's start, `(i + 1) * FRAME`, so an edge at 210ms
	// puts reads 0..=3 a full 200ms behind and leaves every later one in budget.
	let mut next = producer.append_next().unwrap();
	next.write_frame(Frame::new(
		Timestamp::from_micros(210_000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();

	let woken: Vec<_> = (0..PARKED)
		.filter(|&i| counts[i as usize].0.load(Ordering::SeqCst) > 0)
		.collect();
	assert_eq!(
		woken,
		vec![0, 1, 2, 3, PARKED - 1],
		"only the expired reads and the newest wake"
	);

	for (i, (group, waiter)) in held.iter_mut().zip(&waiters).enumerate() {
		let result = group.poll_read_frame(waiter);
		if i < 4 {
			assert!(
				matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
				"read {i} expired: {result:?}"
			);
		} else {
			assert!(result.is_pending(), "read {i} is in budget: {result:?}");
		}
	}
}

/// A parked read wakes only once the edge reaches its deadline: its successor's start
/// plus its budget. A first frame below the edge moves nothing, and a new edge short of
/// the deadline cannot convict it, so neither wakes it.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_wakes_only_once_the_edge_reaches_its_deadline() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(10))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	let mut between = producer.append_next().unwrap();
	append_at(&mut producer, 3000); // the edge

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	between
		.write_frame(Frame::new(
			Timestamp::from_millis(2000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		!woken.load(Ordering::SeqCst),
		"a first frame below the edge moves neither the reach nor the edge"
	);

	let mut beyond = producer.append_next().unwrap();
	beyond
		.write_frame(Frame::new(
			Timestamp::from_millis(4000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(!woken.load(Ordering::SeqCst), "a new edge short of the deadline");

	// The edge's own later frame reaches the deadline.
	beyond
		.write_frame(Frame::new(
			Timestamp::from_millis(11_000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the edge reaching the deadline wakes the read"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A copy whose readers keep resuming it at groups that never arrive keeps no more than
/// twice the loans its pool bills: those the pool reclaimed are forgotten as loans grow.
#[test]
#[cfg(feature = "async")]
fn reclaimed_loans_leave_the_copy() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(Duration::from_secs(1)));
	let producer = track_producer_pooled("test", pool.clone());
	let consumer = producer.consume();
	let head = |start: u64| {
		let mut prefix = group::Info { start }.produce();
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), bytes::Bytes::new()))
			.unwrap();
		prefix.consume().handoff()
	};
	let lent = |producer: &Producer| {
		producer
			.state
			.read()
			.data
			.copies
			.lent
			.lock()
			.unwrap()
			.loans
			.keys()
			.copied()
			.collect::<Vec<_>>()
	};
	consumer.lend_head(1, &head(1));
	consumer.lend_head(2, &head(2));
	assert_eq!(lent(&producer), [1, 2]);
	pool.step(Duration::from_secs(2));
	pool.sweep();
	assert_eq!(pool.used(), 0, "the sweep reclaimed both");
	// Forgotten once the loans double since the last pass, so a pass costs what was added.
	consumer.lend_head(3, &head(3));
	consumer.lend_head(4, &head(4));
	assert_eq!(lent(&producer), [3, 4]);
}

/// A reader the received group wakes already sees the skip its header passed over: a relay
/// names the skip below a group (a moq-transport Prior Group ID Gap) only as it serves it.
#[test]
#[cfg(feature = "async")]
fn a_received_group_lands_with_its_skip() {
	struct Gap {
		consumer: Consumer,
		seen: std::sync::Mutex<Option<u64>>,
	}
	impl futures_util::task::ArcWake for Gap {
		fn wake_by_ref(gap: &Arc<Self>) {
			*gap.seen.lock().unwrap() = Some(gap.consumer.skipped_below(9));
		}
	}

	let producer = track_producer("test", Info::default());
	let mut subscriber = producer.subscribe(replay());
	let gap = Arc::new(Gap {
		consumer: producer.consume(),
		seen: Default::default(),
	});
	let waiter = kio::Waiter::new(futures_util::task::waker(gap.clone()));
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	let Ok(Received::Group(_group)) = producer.create_group_at(group::Info { start: 9 }, 0, 5..9) else {
		panic!("nothing holds group 9");
	};
	assert_eq!(*gap.seen.lock().unwrap(), Some(4), "woken with the skip below");
}

/// A loan for a group the copy already caches still stands for a copy of it that lands
/// later and displaces the cached one, which adopts it as it lands.
#[test]
#[cfg(feature = "async")]
fn a_displacing_arrival_takes_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let Received::Group(late) = producer.create_group_at(group::Info { start: 5 }, 2, 0..0).unwrap() else {
		panic!("nothing else holds group 5");
	};
	let mut prefix = group::Info { start: 5 }.produce();
	prefix
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), bytes::Bytes::new()))
		.unwrap();
	// One frame does not reach the cached copy's first, so that copy cannot adopt it.
	consumer.lend_head(5, &prefix.consume().handoff());
	assert_eq!(consumer.peek_group(5).expect("cached").first_frame(), 2);

	let Received::Group(wider) = producer.create_group_at(group::Info { start: 5 }, 1, 0..0).unwrap() else {
		panic!("a copy from frame 1 displaces one from frame 2");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop((late, wider));
}

/// An arrival the head does not reach leaves the loan for a later, wider one.
#[test]
#[cfg(feature = "async")]
fn an_arrival_that_cannot_adopt_leaves_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut prefix = group::Info { start: 5 }.produce();
	prefix
		.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), bytes::Bytes::new()))
		.unwrap();
	consumer.lend_head(5, &prefix.consume().handoff());
	let Received::Group(late) = producer.create_group_at(group::Info { start: 5 }, 2, 0..0).unwrap() else {
		panic!("nothing else holds group 5");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		2,
		"one frame does not reach frame 2"
	);
	let Received::Group(wider) = producer.create_group_at(group::Info { start: 5 }, 1, 0..0).unwrap() else {
		panic!("a copy from frame 1 displaces one from frame 2");
	};
	assert_eq!(
		consumer.peek_group(5).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop((late, wider));
}

/// A drop is not final: a group arriving after one still takes the head lent for it.
#[test]
#[cfg(feature = "async")]
fn a_stale_drop_keeps_the_loan() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let mut prefix = group::Info { start: 7 }.produce();
	for _ in 0..2 {
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(7).unwrap(), bytes::Bytes::new()))
			.unwrap();
	}
	consumer.lend_head(7, &prefix.consume().handoff());
	producer.give_up(7..8, Hole::stale(Duration::from_millis(1)));
	let Received::Group(late) = producer.create_group_at(group::Info { start: 7 }, 2, 0..0).unwrap() else {
		panic!("a stale drop does not refuse the group");
	};
	assert_eq!(
		consumer.peek_group(7).expect("cached").first_frame(),
		0,
		"whole once visible"
	);
	drop(late);
}

/// Once a copy has a loan for a group, or the group whole, or no room in its pool, another
/// reader resuming there lends nothing, so the head is not built for it; a longer one is.
#[test]
#[cfg(feature = "async")]
fn a_copy_borrows_only_what_it_would_use() {
	let head = |frames: u64| {
		let mut prefix = group::Info { start: 5 }.produce();
		for _ in 0..frames {
			prefix
				.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), bytes::Bytes::new()))
				.unwrap();
		}
		prefix.consume().handoff()
	};
	let borrows = |producer: &Producer, frames| producer.state.read().borrows(5, &head(frames).extent().unwrap());

	let pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 20));
	let producer = track_producer_pooled("test", pool.clone());
	let consumer = producer.consume();
	assert!(borrows(&producer, 2));
	consumer.lend_head(5, &head(2));
	assert!(!borrows(&producer, 2), "the loan stands");
	assert!(borrows(&producer, 3), "a longer one replaces it");
	pool.resize(1);
	assert!(!borrows(&producer, 3), "no room to hold it");
	pool.resize(None);
	consumer.lend_head(5, &head(2));

	let Received::Group(group) = producer.create_group_at(group::Info { start: 5 }, 2, 0..0).unwrap() else {
		panic!("nothing else holds group 5");
	};
	assert_eq!(consumer.peek_group(5).expect("cached").first_frame(), 0, "adopted");
	assert!(!borrows(&producer, 3), "the group is whole");
	drop(group);
}

/// A copy lent the heads of two groups its readers resumed it at holds each whole as it
/// arrives partway through, from the moment a reader can see it.
#[test]
#[cfg(feature = "async")]
fn lent_heads_complete_each_group_as_it_arrives() {
	let producer = track_producer("test", Info::timed());
	let consumer = producer.consume();
	let head = |start: u64, frames: u64| {
		let mut prefix = group::Info { start }.produce();
		for _ in 0..frames {
			prefix
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), bytes::Bytes::new()))
				.unwrap();
		}
		prefix.consume().handoff()
	};
	consumer.lend_head(7, &head(7, 2));
	consumer.lend_head(9, &head(9, 1));
	// A shorter loan for the same group leaves the longer one standing.
	consumer.lend_head(7, &head(7, 1));
	// A group given up drops its loan.
	consumer.lend_head(8, &head(8, 1));
	producer.skip_groups(8..9);
	assert!(
		!producer
			.modify()
			.unwrap()
			.data
			.copies
			.lent
			.get_mut()
			.unwrap()
			.loans
			.contains_key(&8)
	);
	// So does every one still waiting once the copy tears down.
	let aborted = track_producer("aborted", Info::timed());
	let reader = aborted.consume();
	reader.lend_head(3, &head(3, 1));
	aborted.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(reader.with_state(|state| { state.unwrap().read().data.copies.lent.lock().unwrap().loans.is_empty() }));
	for (key, at) in [(7, 2), (9, 1)] {
		let Received::Group(group) = producer.create_group_at(group::Info { start: key }, at, 0..0).unwrap() else {
			panic!("nothing else holds group {key}");
		};
		let seen = consumer.peek_group(key).expect("cached");
		assert_eq!(seen.first_frame(), 0, "group {key} is whole once visible");
		drop(group);
	}
}

#[test]
#[cfg(feature = "async")]
fn an_adopted_high_pts_wakes_the_group_drift_deadline() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(10))
			.ordered(Order::Ascending),
	);
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), bytes::Bytes::new()))
		.unwrap();
	append_at(&mut producer, 1000);
	let mut edge = producer.append_next().unwrap();
	edge.start_at(2).unwrap();
	edge.write_frame(Frame::new(Timestamp::from_millis(2000).unwrap(), bytes::Bytes::new()))
		.unwrap();
	let mut held = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());
	let mut prefix = group::Info { start: 2 }.produce();
	for ms in [1500, 11_000] {
		prefix
			.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new()))
			.unwrap();
	}
	let head = prefix.consume().handoff().head().unwrap();
	edge.handle().adopt_head(&head);
	assert_eq!(edge.handle().latest(), Some(Timestamp::from_millis(11_000).unwrap()));
	assert!(
		woken.load(Ordering::SeqCst),
		"the adopted prefix reaches the drift deadline"
	);
	assert!(matches!(
		next.as_mut().poll(&mut cx),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	old.finish().unwrap();
	edge.finish().unwrap();
	prefix.finish().unwrap();
}

/// An aborted edge hands the edge to a group between it and the successor, and neither
/// the abort nor that group's frames touch the track, so the read must still wake.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_its_edge_abort() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(5))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	// Received from past its first frame, so never checked against its neighbors.
	let mut between = producer.append_next().unwrap();
	between.start_at(1).unwrap();
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let edge = edge.finish().unwrap();

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	edge.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// Starts between its neighbors, then runs past the deadline.
	for millis in [1500, 10_000] {
		between
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
	assert!(
		woken.load(Ordering::SeqCst),
		"the edge's abort, then a new edge below it, lost the wakeup"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// An aborted successor wakes the parked read, which stays fresh against the edge's own stamp
/// until the group past it presents a first frame below the edge and bounds the reach.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_the_replacement_for_an_aborted_successor() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	let successor = producer.append_next().unwrap();
	let mut replacement = producer.append_next().unwrap();
	append_at(&mut producer, 20_000); // the edge

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(
		held.start, 0,
		"the edge's own stamp bounds the reach, inside the budget"
	);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	successor.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the successor's abort wakes the parked read"
	);
	woken.store(false, Ordering::SeqCst);
	assert!(
		next.as_mut().poll(&mut cx).is_pending(),
		"the edge still bounds the reach and no wall time passed"
	);

	replacement
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(
		woken.load(Ordering::SeqCst),
		"the replacement's first frame bounds the reach"
	);
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// An edge's abort hands the edge back to a lower group whose frames already ran past
/// the deadline. No frame write crosses it afterwards, and the abort never touches the
/// track, so only the read watching the edge's abort sees the head go stale.
#[test]
#[cfg(feature = "async")]
fn a_parked_read_watches_its_overtaken_edge_abort() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_secs(5))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach
	// Starts below the edge but presents past the deadline: received from past its first
	// frame, so never checked against its neighbors.
	let mut long = producer.append_next().unwrap();
	long.start_at(1).unwrap();
	for millis in [1500, 10_000] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(millis).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let edge = edge.finish().unwrap();

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0, "the edge keeps the head within budget");
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	edge.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(woken.load(Ordering::SeqCst), "the edge's abort lost its wakeup");
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A group's header lands before its first frame, which moves no edge. The first frame
/// has to wake a parked read it expires, though the read sits below the group's nearest
/// started predecessor.
#[test]
#[cfg(feature = "async")]
fn revealing_a_presented_group_wakes_a_read_it_expires() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(
		Subscription::default()
			.with_max(Duration::from_millis(500))
			.ordered(Order::Ascending),
	);
	let mut head = producer.append_next().unwrap();
	head.write_frame(Frame::new(head.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	append_at(&mut producer, 1000); // the successor bounds the head's reach

	let mut held = subscriber
		.recv_group()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("head group");
	assert_eq!(held.start, 0);
	assert!(held.read_frame().now_or_never().unwrap().unwrap().is_some());

	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waker = futures_util::task::waker(Arc::new(FlagWake(woken.clone())));
	let mut cx = std::task::Context::from_waker(&waker);
	let mut next = std::pin::pin!(held.read_frame());
	assert!(next.as_mut().poll(&mut cx).is_pending());

	let mut received = producer.create_empty(group::Info { start: 2 }).unwrap();
	woken.store(false, Ordering::SeqCst);
	assert!(
		next.as_mut().poll(&mut cx).is_pending(),
		"the frameless group moves no edge"
	);

	received
		.write_frame(Frame::new(
			Timestamp::from_millis(2000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	assert!(woken.load(Ordering::SeqCst), "the first frame wakes the expired read");
	let result = next.as_mut().poll(&mut cx);
	assert!(
		matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"the head is stale: {result:?}"
	);
}

/// A route can declare the end, then land every group's header before its first frame.
/// Readers reach those groups at once, and the end with them, but nothing counts a
/// frameless group as content: the track shows nothing past the first until it starts.
#[test]
#[cfg(feature = "async")]
fn a_frameless_group_does_not_count_as_content() {
	let mut producer = track_producer("test", crate::track::Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(60)));
	producer.finish_at(Position::group(2)).unwrap();
	let mut received: Vec<_> = (0..2)
		.map(|key| producer.create_empty(group::Info { start: key }).unwrap())
		.collect();
	let mut first = subscriber.assert_group();
	let mut second = subscriber.assert_group();
	assert_eq!((first.start, second.start), (1, 0));
	assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());

	let waiter = kio::Waiter::noop();
	assert!(
		producer.poll_past(0, &waiter).is_pending(),
		"a frameless group is not content"
	);
	for group in &mut received {
		group
			.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
			.unwrap();
	}
	assert!(
		producer.poll_past(0, &waiter).is_ready(),
		"its first frame makes it content"
	);
	assert!(first.read_frame().now_or_never().unwrap().unwrap().is_some());
	assert!(second.read_frame().now_or_never().unwrap().unwrap().is_some());
}

/// A parked `poll_past` wakes when a later group starts, not when its header lands.
#[test]
fn poll_past_wakes_when_a_later_group_starts() {
	use std::sync::atomic::{AtomicBool, Ordering};

	let producer = track_producer("test", Info::timed());
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(producer.poll_past(0, &waiter).is_pending());

	let mut group = producer.create_empty(group::Info { start: 1 }).unwrap();
	woken.store(false, Ordering::SeqCst);
	assert!(
		producer.poll_past(0, &waiter).is_pending(),
		"a frameless header is not content"
	);
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	assert!(woken.load(Ordering::SeqCst), "its first frame wakes the parked poll");
	assert!(producer.poll_past(0, &waiter).is_ready());
}

/// A frameless group whose stream ends with no frame, cleanly or reset, ends its readers
/// with it, and the track's end follows.
#[kio::test]
#[cfg(feature = "async")]
async fn a_frameless_group_that_ends_empty_ends_its_readers() {
	for abort in [false, true] {
		let mut producer = track_producer("test", None);
		let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(60)));
		producer.finish_at(Position::group(1)).unwrap();
		let group = producer.create_empty(group::Info { start: 0 }).unwrap();
		let mut reading = subscriber.assert_group();
		assert_eq!(reading.start, 0);

		let ended = {
			let mut next = std::pin::pin!(reading.read_frame());
			assert!(
				futures_util::poll!(next.as_mut()).is_pending(),
				"the group is still open"
			);
			match abort {
				true => group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap(),
				false => {
					group.finish().unwrap();
				}
			}
			kio::clock::timeout(Duration::from_secs(1), next)
				.await
				.expect("the end wakes the reader")
		};
		match abort {
			true => assert!(matches!(ended, Err(Error::Stream(StreamError::Cancel))), "{ended:?}"),
			false => assert!(matches!(ended, Ok(None)), "{ended:?}"),
		}
		assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());
	}
}

/// The ordinary live case, at the default real-time budget: 2s GOPs produced one at
/// a time and read as they arrive. The budget must take the live edge without
/// shortening the group the reader is already on, so every frame of every group is
/// delivered.
///
/// The reader is parked at its group's end when the successor opens, because the FIN
/// and the next group's first frame are separate events and the wire does not order
/// them. A zero budget gives up there, and the group fails with `Error::Stream(StreamError::Old)` since
/// its producer never finished it, but only after the reader took every frame.
#[kio::test]
#[cfg(feature = "async")]
async fn real_time_reads_a_live_stream_without_truncating_it() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);

	let gop = |n: u64| {
		[
			Timestamp::from_millis(n * 2000).unwrap(),
			Timestamp::from_millis(n * 2000 + 1900).unwrap(),
		]
	};
	let write = |group: &mut group::Producer, timestamp| {
		group
			.write_frame(Frame::new(timestamp, bytes::Bytes::from_static(b"x")))
			.unwrap();
	};

	let mut open = producer.append_next().unwrap();
	write(&mut open, gop(0)[0]);
	write(&mut open, gop(0)[1]);
	let mut reading = subscriber.recv_group().await.unwrap().expect("the live group");

	let mut read = Vec::new();
	for n in 1..5u64 {
		let key = reading.start;
		let mut frames = 0;
		while let Some(res) = reading.read_frame().now_or_never() {
			match res.expect("no truncation while draining") {
				Some(_) => frames += 1,
				None => panic!("group {key} ended early"),
			}
		}
		read.push((key, frames));

		let next = {
			// Parked at the end of the current group: every frame is read and no FIN
			// has landed.
			let mut end = std::pin::pin!(reading.read_frame());
			assert!(futures_util::poll!(end.as_mut()).is_pending(), "parked on the FIN");

			// The next keyframe opens its group. The verdict is taken here, in the
			// window before the previous group's FIN arrives.
			let mut opened = producer.append_next().unwrap();
			write(&mut opened, gop(n)[0]);
			let verdict = futures_util::poll!(end.as_mut());

			open.finish().unwrap();
			let res = match verdict {
				Poll::Ready(res) => res,
				Poll::Pending => end.await,
			};
			assert!(
				matches!(res, Err(Error::Stream(StreamError::Old))),
				"group {key} gives up at the boundary, after its last frame: {res:?}"
			);
			opened
		};
		let mut next = next;
		write(&mut next, gop(n)[1]);

		reading = subscriber.recv_group().await.unwrap().expect("the next live group");
		open = next;
	}

	assert_eq!(read, vec![(0, 2), (1, 2), (2, 2), (3, 2)], "every frame of every group");
}

/// A budget is spent from where the reader stands, not from where its group opened.
///
/// A 2s GOP with a 1s budget: the reader has drained to 1900ms when the next group
/// opens at 2000ms, so it is 100ms behind the live edge and well inside what it
/// asked for. A straggling frame of the old group arriving after the new one opened
/// (which is ordinary, the two are separate streams) must still reach it.
///
/// Measuring from the group's first frame instead makes the drift 2000ms, so a
/// budget shorter than one GOP would drop the tail of every GOP.
#[kio::test]
#[cfg(feature = "async")]
async fn a_budget_is_measured_from_the_readers_position() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(1)));

	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"key")))
		.unwrap();
	open.write_frame(Frame::new(
		Timestamp::from_millis(1900).unwrap(),
		bytes::Bytes::from_static(b"tail"),
	))
	.unwrap();

	let mut reading = subscriber.recv_group().await.unwrap().expect("the live group");
	assert!(reading.read_frame().await.unwrap().is_some());
	assert!(reading.read_frame().await.unwrap().is_some());

	let mut end = std::pin::pin!(reading.read_frame());
	assert!(futures_util::poll!(end.as_mut()).is_pending(), "parked at 1900ms");

	// The next GOP opens. The reader is 100ms behind it, inside its 1s budget.
	let mut next = producer.append_next().unwrap();
	next.write_frame(Frame::new(
		Timestamp::from_millis(2000).unwrap(),
		bytes::Bytes::from_static(b"key"),
	))
	.unwrap();
	assert!(
		futures_util::poll!(end.as_mut()).is_pending(),
		"a reader inside its budget is not expired by the next group opening"
	);

	// A straggler from the old group, still within the budget.
	open.write_frame(Frame::new(
		Timestamp::from_millis(1950).unwrap(),
		bytes::Bytes::from_static(b"late"),
	))
	.unwrap();
	let late = end.await.expect("the straggler is not truncated");
	assert_eq!(
		late.map(|frame| frame.timestamp),
		Some(Timestamp::from_millis(1950).unwrap())
	);
}

/// A history reader's group stale past the publisher's max age is named by the reader's
/// budget, not the bound it was judged under, so its drop says the publisher's max age and
/// no wider reader asks for it again. One a local cache ceiling below that max age decided is
/// named by the ceiling, since upstream may still hold it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_group_stale_past_the_max_age_is_named_by_the_readers_budget() {
	let short = Duration::from_millis(500);
	let published = track_producer("test", Info::timed().with_max_age(short));
	let capped = track_producer_capped("test", Info::timed().with_max_age(Duration::from_secs(60)), short);
	for (mut producer, named) in [(published, Duration::MAX), (capped, short)] {
		assert_eq!(stalled_under(&mut producer).await, Some(named));
	}
}

/// What a history reader's group, left open, is judged stale under once two seconds of groups
/// land above it.
#[cfg(feature = "async")]
async fn stalled_under(producer: &mut Producer) -> Option<Duration> {
	let mut subscriber = producer.subscribe(Subscription::default().with_max(None));
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"a")))
		.unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("group");
	assert!(group.read_frame().await.unwrap().is_some());
	let stalled = kio::clock::sim::spawn(async move {
		let read = group.read_frame().await;
		(read, group.expired_under())
	});
	kio::clock::sim::yield_now().await;

	// Its successor at 1s bounds where it reaches, a second behind the 2s edge.
	append_at(producer, 1000);
	append_at(producer, 2000);

	let (read, under) = stalled.await.unwrap();
	assert!(
		matches!(read, Err(Error::Stream(StreamError::Old))),
		"the group fails: {read:?}"
	);
	under
}

/// A drained group the budget gives up on fails with `Error::Stream(StreamError::Old)` on every probe,
/// including [`group::Consumer::finished`]: the producer never finished it. Capping the reader
/// where it stands afterwards ends no probe cleanly either.
#[kio::test]
#[cfg(feature = "async")]
async fn an_expired_group_stays_old_when_probed_again() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut open = producer.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), bytes::Bytes::from_static(b"a")))
		.unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("group");
	assert!(group.read_frame().await.unwrap().is_some());

	let probes = kio::clock::sim::spawn(async move {
		let first = group.read_frame().await;
		let second = group.read_frame().await;
		let finished = group.finished().await;
		(first, second, finished, group)
	});
	kio::clock::sim::yield_now().await;

	append_at(&mut producer, 1000);

	let (first, second, finished, group) = probes.await.unwrap();
	assert!(
		matches!(first, Err(Error::Stream(StreamError::Old))),
		"the group fails: {first:?}"
	);
	assert!(
		matches!(second, Err(Error::Stream(StreamError::Old))),
		"and stays failed: {second:?}"
	);
	assert!(
		matches!(finished, Err(Error::Stream(StreamError::Old))),
		"never finished: {finished:?}"
	);

	let index = group.index();
	let mut group = group.with_range(..index);
	let read = group.read_frame().await;
	assert!(
		matches!(read, Err(Error::Stream(StreamError::Old))),
		"capped read: {read:?}"
	);
	let next = group.next_frame().await.map(|frame| frame.is_some());
	assert!(
		matches!(next, Err(Error::Stream(StreamError::Old))),
		"capped next: {next:?}"
	);
	let finished = group.finished().await;
	assert!(
		matches!(finished, Err(Error::Stream(StreamError::Old))),
		"capped end: {finished:?}"
	);
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_drained_group_finishes_cleanly_after_the_live_edge_advances() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	append_at(&mut producer, 0);

	let mut group = subscriber.recv_group().await.unwrap().expect("first group");
	assert!(group.read_frame().await.unwrap().is_some());

	append_at(&mut producer, 1000);

	assert!(group.read_frame().await.unwrap().is_none());
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_handed_out_partial_frame_expires_while_its_payload_is_stalled() {
	let mut producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let source = producer.append_next().unwrap();
	let mut writing = source
		.create_frame(frame::Info {
			size: 6,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	writing.write(bytes::Bytes::from_static(b"old")).unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("partial group");
	let mut frame = group.next_frame().await.unwrap().expect("partial frame");
	assert_eq!(
		frame.read_chunk().await.unwrap(),
		Some(bytes::Bytes::from_static(b"old"))
	);
	let pending = kio::clock::sim::spawn(async move { frame.read_chunk().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "the partial payload is still stalled");

	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);

	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"the in-flight frame expires: {result:?}"
	);
	writing.abort_with(Error::Stream(StreamError::Cancel));
}

#[test]
#[cfg(feature = "async")]
fn max_age_bounds_the_budget() {
	// The publisher only keeps a group around for 500ms, so a subscriber asking to
	// wait ten seconds for one still gives up at 500ms: the window the publisher
	// applies to the aggregate, on the subscriber's own side of it.
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);
	append_at(&mut producer, 2000);

	// Group 0 reaches 1s, a full second behind the 2s edge, so the clamped 500ms
	// budget drops it. An unclamped ten seconds would have kept it.
	let mut subscriber = producer.subscribe(Subscription::default().with_max(Duration::from_secs(10)));
	assert_eq!(drain(&mut subscriber), vec![2, 1]);
}

/// An authored track's default zero max age serves only the live edge: a superseded group is
/// stale at once, even to a reader with no budget of its own, while the newest group, a
/// snapshot a late joiner bootstraps from, never goes stale. A longer history is the
/// publisher's explicit choice.
#[test]
#[cfg(feature = "async")]
fn the_default_max_age_serves_only_the_live_edge() {
	let history = || Subscription::default().with_max(None);

	// Timed: a successor at the same instant already supersedes.
	let mut timed = track_producer("timed", Info::default().with_timescale(Timescale::MILLI));
	append_frozen(&mut timed);
	append_frozen(&mut timed);
	assert_eq!(drain(&mut timed.subscribe(history())), vec![1]);

	// Untimed: the wall clock agrees, and an hour on the unchanged newest group still
	// bootstraps a late joiner.
	let mut untimed = track_producer("untimed", Info::default());
	append_untimed(&mut untimed);
	append_untimed(&mut untimed);
	assert_eq!(drain(&mut untimed.subscribe(history())), vec![1]);
	elapse(&untimed, Duration::from_secs(3600));
	assert_eq!(drain(&mut untimed.subscribe(None)), vec![1]);
	assert_eq!(drain(&mut untimed.subscribe(history())), vec![1]);

	// An explicit age keeps superseded groups fresh that long; explicit `None` keeps them all.
	let mut explicit = track_producer(
		"explicit",
		Info::default()
			.with_timescale(Timescale::MILLI)
			.with_max_age(Duration::from_secs(30)),
	);
	let mut unlimited = track_producer("unlimited", Info::timed());
	for millis in [0, 1_000, 31_000] {
		append_at(&mut explicit, millis);
		append_at(&mut unlimited, millis);
	}
	assert_eq!(drain(&mut explicit.subscribe(history())), vec![2, 1]);
	assert_eq!(drain(&mut unlimited.subscribe(history())), vec![2, 1, 0]);
}

/// A group's age is where its content *ends*, not where it began. A long group whose
/// tail is level with the live edge still owes the reader every frame in it, so
/// judging it by its first timestamp would discard exactly the group being filled.
#[test]
#[cfg(feature = "async")]
fn a_long_group_is_not_stale_while_its_tail_reaches_the_edge() {
	let mut producer = track_producer("test", Info::timed());

	// Group 0 spans 0..2000ms; group 1 starts at 2000ms, where group 0 ends.
	let mut long = producer.append_next().unwrap();
	for ms in [0u64, 500, 1000, 1500, 1999] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(ms).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	append_at(&mut producer, 2000);

	// A budget far shorter than the group's own span still keeps it.
	let mut sub = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	assert_eq!(drain(&mut sub), vec![1, 0]);
}

/// The same group, once its tail has fallen behind, is stale like any other.
/// The same long group, once its *successor* has itself fallen behind. A frame's
/// duration is not on the wire, so group 0's own last timestamp proves nothing about
/// where it ends; only group 1's start bounds it. Group 0 is convicted once that bound
/// is further behind the edge than the budget allows.
#[test]
#[cfg(feature = "async")]
fn a_long_group_is_stale_once_its_successor_falls_behind() {
	let mut producer = track_producer("test", Info::timed());

	let mut long = producer.append_next().unwrap();
	for ms in [0u64, 500, 1000] {
		long.write_frame(Frame::new(
			Timestamp::from_millis(ms).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	}
	long.finish().unwrap();
	// Group 0 reaches at most 3s (where group 1 starts), a full second behind the 4s
	// edge and so past the budget. Group 1 reaches the edge itself and is kept.
	append_at(&mut producer, 3000);
	append_at(&mut producer, 4000);

	let mut sub = producer.subscribe(Subscription::default().with_max(Duration::from_millis(500)));
	assert_eq!(drain(&mut sub), vec![2, 1]);
}

/// A frameless successor is not content, so the next started group bounds the group
/// before it. That bound is sound: the frameless group's first frame is checked to start
/// at or below the next group's, so the true reach can only be earlier.
#[test]
#[cfg(feature = "async")]
fn a_frameless_successor_leaves_the_next_started_group_as_the_bound() {
	let mut producer = track_producer("test", Info::timed());
	// Any budget, so only media time judges: the wall clock stands still here.
	let mut subscriber = producer.subscribe(session().with_max(Duration::from_millis(500)));

	append_at(&mut producer, 0); // seq 0
	let _writer_1 = producer.append_next().unwrap(); // seq 1 stalls before its first frame
	append_at(&mut producer, 10_000); // seq 2
	append_at(&mut producer, 11_000); // seq 3

	// Groups 0 and 1 both reach at most group 2's start, a second behind the edge: stale.
	assert_eq!(drain(&mut subscriber), vec![3, 2]);
}

/// A track that declares no timescale is untimed, whether created or accepted, so a
/// timestamped write is refused rather than given an implicit scale.
#[test]
fn an_undeclared_timescale_is_untimed() {
	let broadcast = broadcast::Info::new().produce();
	let mut created = broadcast.create_track("created", None).unwrap();
	let mut accepted = broadcast.reserve_track("accepted").unwrap().accept(None);

	assert_eq!(Info::default().timescale, None);
	for track in [&mut created, &mut accepted] {
		assert!(matches!(
			track.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x"))),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
		let mut group = track.append_empty(Timestamp::unscaled(0)).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
}

/// The wall clock judges an untimed track, so a new subscriber starts at the oldest
/// cached group it doesn't find stale, the way a timed one does: a group is stale once
/// its successor arrived a full budget ago.
#[test]
#[cfg(feature = "async")]
fn an_untimed_subscriber_starts_at_the_oldest_fresh_group() {
	let mut producer = untimed_producer();
	// Group N's successor arrives N + 1 seconds in.
	for _ in 0..5 {
		append_untimed(&mut producer);
		elapse(&producer, Duration::from_secs(1));
	}

	// Four seconds after group 4 arrived, groups 0 to 2 were superseded 4, 3, and 2
	// seconds ago: past a 1.5s budget. Group 3 was superseded 1s ago.
	let mut patient = producer.subscribe(Subscription::default().with_max(Duration::from_millis(1500)));
	assert_eq!(drain(&mut patient), vec![4, 3]);
	// No budget takes the newest group alone, which is never stale.
	let mut live = producer.subscribe(None);
	assert_eq!(drain(&mut live), vec![4]);
	let mut replaying = producer.subscribe(replay());
	assert_eq!(drain(&mut replaying), vec![4, 3, 2, 1, 0]);

	append_untimed(&mut producer);
	assert_eq!(drain(&mut live), vec![5], "every later group is delivered");
}

/// An explicit start on an untimed track is history too: every group from it, where a live
/// join takes only the latest.
#[test]
#[cfg(feature = "async")]
fn an_explicit_start_on_an_untimed_track_is_history() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
	}

	let mut subscriber = producer.subscribe(Subscription::default().with_start(2));
	assert_eq!(drain(&mut subscriber), vec![4, 3, 2]);
	let mut live = producer.subscribe(Subscription::default());
	assert_eq!(drain(&mut live), vec![4]);
}

/// An untimed join with an end is judged from there: under a max age every older group is
/// past, it takes only the newest group below the end.
#[test]
#[cfg(feature = "async")]
fn an_untimed_start_stays_under_the_end() {
	let mut producer = untimed_producer();
	for _ in 0..5 {
		append_untimed(&mut producer);
		elapse(&producer, Duration::from_secs(1));
	}

	let mut subscriber = producer.subscribe(within(Duration::from_millis(500), 2));
	subscriber.set_range(..3);
	assert_eq!(drain(&mut subscriber), vec![2]);
}

/// A refused single-frame write leaves no group behind: an empty open group would hold a
/// subscriber waiting for a frame that never comes.
#[test]
fn a_mismatched_frame_appends_no_group() {
	let mut producer = untimed_producer();
	assert!(matches!(
		producer.write_frame(Frame::new(Timestamp::ZERO, bytes::Bytes::from_static(b"x"))),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(producer.append_next().unwrap().start, 0);
}

/// A bounded time read over a default, zero-max-age track. The last group is
/// fresh, and a range ending just before it gets only the gap.
#[kio::test]
async fn ordered_expiry_yields() {
	let producer = track_producer("test", Info::default().with_timescale(Timescale::MILLI));
	let last = 4097;
	for start in 0..=last {
		let frame = Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice());
		producer.append_group(frame).unwrap().finish_at(start + 1).unwrap();
	}
	for end in [last, last - 1] {
		let range = Range::from(Start::Time(0)).with_end(end).with_order(Order::Ascending);
		let mut reader = producer
			.subscribe(Subscription::default().with_ranges([range]))
			.ordered();
		kio::clock::sim::yield_now().await;
		let mut yielded = false;
		let item = std::future::poll_fn(|cx| {
			let result = reader.poll_next_item(&kio::Waiter::new(cx.waker().clone()));
			yielded |= result.is_pending();
			result
		})
		.await
		.unwrap();
		assert!(yielded);
		let Some(Item::Gap { range, error, .. }) = item else {
			panic!("expected the expired prefix");
		};
		assert_eq!(range, 0..last);
		assert_eq!(error.stream(), Some(&StreamError::Old));
		let waiter = kio::Waiter::noop();
		if end == last {
			assert!(matches!(reader.poll_next_item(&waiter), Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == last));
		}
		assert!(matches!(reader.poll_next_item(&waiter), Poll::Ready(Ok(None))));
	}
}

/// A new live group between each pair of polls must not send a reader back
/// to the start of the backlog every time it catches up.
#[test]
fn ordered_expiry_catches_a_moving_edge() {
	let mut producer = track_producer("test", Info::timed());
	for _ in 0..512 {
		append_frozen(&mut producer);
	}
	let mut reader = producer.subscribe(as_session(superseding(None))).ordered();
	let (woke, waiter) = Flag::waiter();
	let mut latest = 511;
	loop {
		if let Poll::Ready(group) = reader.poll_next_group(&waiter) {
			assert_eq!(group.unwrap().unwrap().start, latest);
			break;
		}
		assert!(woke.take());
		latest = append_frozen(&mut producer);
		assert!(latest < 1024, "the backlog doubled without a delivery");
	}
}

/// A yield passes no key for good. Widening the budget reoffers the whole
/// prefix, and a real wait after the last group still wakes on the next append.
#[test]
fn ordered_expiry_widens_while_yielded() {
	let mut producer = track_producer("test", Info::timed());
	for _ in 0..512 {
		append_frozen(&mut producer);
	}
	let mut reader = producer.subscribe(superseding(None)).ordered();
	let (woke, waiter) = Flag::waiter();
	assert!(reader.poll_next_item(&waiter).is_pending());
	assert!(woke.take());
	reader.update(replay()).unwrap();
	for key in 0..512 {
		assert!(matches!(reader.poll_next_item(&waiter), Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == key));
	}
	woke.take();
	assert!(reader.poll_next_item(&waiter).is_pending());
	assert!(!woke.take());
	append_frozen(&mut producer);
	assert!(woke.take());
	assert!(matches!(reader.poll_next_item(&waiter), Poll::Ready(Ok(Some(Item::Group(g)))) if g.start == 512));
}

/// A cached backlog is not free to deliver: a consumer that stalls and resumes would
/// otherwise replay it at 1x and stay behind forever, since nothing it reads ever
/// blocks. The budget applies as the cursor reads, exactly as on the arrival cursor.
#[test]
#[cfg(feature = "async")]
fn next_group_sheds_a_stale_backlog() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let mut subscriber = producer.subscribe(None).ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![3]);

	// The arrival cursor, which the relay forwarders use, sheds the same backlog.
	let mut arrival = producer.subscribe(None);
	assert_eq!(drain(&mut arrival), vec![3]);
}

/// Only what is provably too old goes. A group is convicted by its *reach* (where its
/// successor begins), so a budget spanning part of the backlog keeps every group that
/// could still present something inside it, and the burst is delivered gap-free.
#[test]
#[cfg(feature = "async")]
fn next_group_keeps_a_backlog_inside_the_budget() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	// Group 0 reaches 1s, a full 2s behind the 3s edge, so it is gone. Group 1
	// reaches 2s and could still present up to it: inside a 1.5s budget.
	let mut subscriber = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(1500)))
		.ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![1, 2, 3]);

	// A budget covering the whole history still bursts it in full.
	let mut replay = producer.subscribe(replay()).ordered();
	assert_eq!(drain_ordered(&mut replay), vec![0, 1, 2, 3]);
}

/// The ordered cursor judges a group past a frameless successor by the next started one.
#[test]
#[cfg(feature = "async")]
fn next_group_judges_past_a_frameless_successor() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0); // seq 0
	let _writer_1 = producer.append_next().unwrap(); // seq 1 stalls before its first frame
	append_at(&mut producer, 10_000); // seq 2
	append_at(&mut producer, 11_000); // seq 3

	// Groups 0 and 1 reach at most 10s, a second behind the edge: convicted.
	let mut subscriber = producer
		.subscribe(Subscription::default().with_max(Duration::from_millis(500)))
		.ordered();
	assert_eq!(drain_ordered(&mut subscriber), vec![2, 3]);
}

#[test]
#[cfg(feature = "async")]
fn real_time_skips_older_keys_with_equal_ages() {
	let mut producer = track_producer("test", Info::timed());
	append_frozen(&mut producer);
	append_frozen(&mut producer);

	let mut subscriber = producer.subscribe(None);
	assert_eq!(drain(&mut subscriber), vec![1]);
}

#[test]
fn fetch_omission_keeps_unbounded_history() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	// Omission adds no reader bound when the publisher declared none.
	let consumer = producer.consume();
	let group = consumer.fetch_group(0, None).now_or_never().unwrap().unwrap();
	assert_eq!(group.start, 0);
}

/// A fetch names its group as history, so only the publisher's max age bounds it.
#[test]
fn fetch_applies_the_publisher_budget() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(1500)));
	for second in 0..4 {
		append_at(&mut producer, second * 1000);
	}

	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(0, None).now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
	assert_eq!(consumer.fetch_group(1, None).now_or_never().unwrap().unwrap().start, 1);
}

#[test]
fn cold_fetch_expires_without_waiting_for_the_upstream_group() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::ZERO));
	let _dynamic = producer.requests();
	let mut successor = producer.create_empty(group::Info { start: 1 }).unwrap();
	successor
		.write_frame(Frame::new(
			Timestamp::from_millis(1000).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	successor.finish().unwrap();
	append_at(&mut producer, 2000);

	assert!(matches!(
		producer.consume().fetch_group(0, None).now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
}

/// A publisher's drop naming OLD or EVICTED is its word on the group, not this node's cache
/// policy: a copy still arriving lends its frames on rather than freeing them.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dropped_arriving_copy_lends_its_frames_on() {
	for code in [StreamError::Old, StreamError::Evicted] {
		let producer = track_producer("test", Info::timed());
		let mut arriving = producer.append_next().unwrap();
		arriving
			.write_frame(Frame::new(arriving.key_time(), bytes::Bytes::from_static(b"first")))
			.unwrap();
		let fetched = producer.consume().fetch_group(0, None).await.unwrap();
		let lends = fetched.lends();
		producer.drop_groups(0..1);
		assert!(lends(), "{code:?}");
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetched_group_keeps_its_budget_while_reading() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_millis(500)));
	let mut old = producer.append_next().unwrap();
	old.write_frame(Frame::new(old.key_time(), bytes::Bytes::from_static(b"first")))
		.unwrap();

	let consumer = producer.consume();
	let mut fetched = consumer.fetch_group(0, None).await.unwrap();
	assert!(fetched.read_frame().await.unwrap().is_some());

	let pending = kio::clock::sim::spawn(async move { fetched.read_frame().await });
	kio::clock::sim::yield_now().await;
	elapse(&producer, Duration::from_secs(1));
	append_at(&mut producer, 1000);
	append_at(&mut producer, 2000);

	let result = pending.await.unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Old))),
		"a drained but unfinished group fails: {result:?}"
	);
}

/// A start requested before the accept holds a reader of the start from the moment the
/// track is visible, while its groups are read as they arrive, until the source
/// resolves it.
#[test]
#[cfg(feature = "async")]
fn a_requested_start_waits_for_the_source() {
	let waiter = kio::Waiter::noop();
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let consumer = request.consume();
	let mut producer = request.request_start(2).accept(None);
	let mut subscriber = consumer.subscribe(None).now_or_never().unwrap().unwrap();
	assert!(
		subscriber.poll_start(&waiter).is_pending(),
		"the floor is not the start"
	);

	// Nothing below the floor is waited for, and a group above it reads at once.
	producer
		.create_empty(group::Info { start: 3 })
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(subscriber.assert_group().start, 3);
	assert!(subscriber.poll_start(&waiter).is_pending());

	producer.start_at(3).unwrap();
	assert_eq!(subscriber.poll_start(&waiter), Poll::Ready(Some(3)));
}

/// A copy accepted idle is never readable as live in between.
#[test]
fn an_idle_accept_is_not_live() {
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let consumer = request.consume();
	let mut producer = request.idle().accept(None);
	assert!(!consumer.is_live(), "idle from the accept");
	producer.set_live(None, Some(false), None).unwrap();
	assert!(consumer.is_live());
}

/// A fetched group installs metadata but never accepts the track's live feed.
#[test]
fn a_fetch_only_cache_is_not_live() {
	let waiter = kio::Waiter::noop();
	let request = Request::new(Arc::new(broadcast::Info::default()), "test");
	let dynamic = request.requests();
	let consumer = request.consume();
	let mut pending = consumer.fetch_group(2, None);
	let Poll::Ready(Ok(req)) = dynamic.poll_requested_fill_group(&waiter) else {
		panic!("fetch request should be ready");
	};
	let mut fetched = req.accept(None).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(crate::Timestamp::unscaled(fetched.start), b"2-0".as_ref()))
		.unwrap();
	fetched.finish().unwrap();
	let Poll::Ready(Ok(mut group)) = kio::Task::poll(&mut *pending, &waiter) else {
		panic!("fetched group should be cached");
	};
	assert_eq!(group.start, 2);
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("fetched frame should be cached");
	};
	assert_eq!(frame.payload.as_ref(), b"2-0");
	assert!(!consumer.is_live(), "a fetch-only cache is not live");

	let mut producer = request.accept(None);
	assert!(consumer.is_live(), "accepting the track starts its live feed");
	producer.set_idle();
	assert!(!consumer.is_live(), "an idle accepted copy is not live");
	producer.set_live(None, Some(false), None).unwrap();
	assert!(consumer.is_live(), "the answered copy is live again");

	// The fetch handler holds the same producer lifetime, so both leave.
	drop(dynamic);
	drop(producer);
	assert!(!consumer.is_live(), "a track whose producer left is not live");
}

/// A received copy's one-shot fetch populates the shared cache but never the live arrival
/// cursor, which only its upstream's subscription feeds, so it cannot make content available
/// to a subscription look stale.
#[kio::test]
#[cfg(feature = "async")]
async fn fetched_group_is_not_a_live_drift_edge() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	append_at(&mut producer, 0);

	let pending = consumer.fetch_group(100, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("fetch request is ready")
		.unwrap();
	let mut fetched = req.accept(Info::timed()).unwrap().expect("a fresh group");
	fetched
		.write_frame(Frame::new(
			Timestamp::from_millis(100_000).unwrap(),
			bytes::Bytes::from_static(b"fetched"),
		))
		.unwrap();
	fetched.finish().unwrap();
	pending.await.unwrap();

	let mut groups = producer.subscribe(None);
	assert_eq!(groups.assert_group().start, 0);
	groups.assert_no_group();
}

/// A publisher's fill answer past every group it produced is its live feed: a subscription
/// delivers it in arrival order, as a group the publisher produces. One below the live edge
/// stays history, served by key to whoever misses it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fill_past_the_live_edge_is_the_live_feed() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut subscriber = producer.subscribe(replay());
	for key in [0, 1] {
		producer
			.create_empty(group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	assert_eq!(drain(&mut subscriber), vec![1, 0]);

	let fill = |key: u64| {
		let pending = consumer.fetch_group(key, None);
		let fill = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("the fetch asks at once")
			.unwrap();
		let mut group = fill.accept(None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		pending
	};
	fill(3).await.unwrap();
	assert_eq!(drain(&mut subscriber), vec![3], "past the edge, live");
	let mut live = producer.subscribe(live_join());
	assert_eq!(drain(&mut live), vec![3], "the live edge");
	// 3 moved the live edge, so 2 lands below it: a replay subscriber with a fill handler asks
	// for hole 2 on demand, while the live-edge subscription ignores history below 3.
	assert_eq!(fill(2).await.unwrap().start, 2);
	assert_eq!(drain(&mut subscriber), vec![2], "filled on demand for replay");
	assert!(drain(&mut live).is_empty(), "below the edge, history");
}

/// A failed fill answer is no verdict on a gap the feed owes: an ordered reader neither takes
/// the failed copy nor moves past it, and gets the feed's group once it lands. Mirrors JS
/// `fill: a failed answer to a gap the feed owes holds the end and the ordered reader`.
#[test]
#[cfg(feature = "async")]
fn a_failed_fill_answer_holds_an_ordered_reader() {
	for error in [Error::Stream(StreamError::Cancel), Error::Stream(StreamError::App(1))] {
		let producer = received_producer(None);
		let dynamic = producer.requests();
		let consumer = producer.consume();
		let mut ordered = producer.subscribe(replay()).ordered();
		put(&producer, 0, None);
		put(&producer, 2, None);
		assert_eq!(drain_ordered(&mut ordered), [0]);

		let pending = consumer.fetch_group(1, None);
		let req = dynamic
			.requested_fill_group()
			.now_or_never()
			.expect("fill request is ready")
			.unwrap();
		req.accept(None)
			.unwrap()
			.expect("a fresh group")
			.handle()
			.abort(error.clone())
			.unwrap();
		drop(pending);
		let waiter = kio::Waiter::noop();
		assert!(
			ordered.poll_next_group(&waiter).is_pending(),
			"{error}: group 1 is still owed"
		);

		put(&producer, 1, None);
		assert_eq!(
			drain_ordered(&mut ordered),
			[1, 2],
			"{error}: the feed's group lands in order"
		);
	}
}

/// The live edge is resolved once per poll and applied to every group that poll
/// walks off, so it has to be revalidated before it convicts anything: an eviction
/// in between would otherwise discard a group on the strength of content that is no
/// longer there to jump to.
#[test]
fn an_evicted_live_edge_convicts_nothing() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	let edge = append_at(&mut producer, 30_000);

	let state = producer.state.read();
	let drift = Drift {
		asked: Budget::uniform(Duration::ZERO),
		budget: Budget::uniform(Duration::ZERO),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	assert!(
		state.is_stale(0, &drift.edge, drift.budget.at(0)),
		"stale against a live edge"
	);
	drop(state);

	// The edge dies between resolving it and judging the candidate.
	let slot = producer.modify().unwrap().remove_slot(edge).unwrap();
	let _ = slot.group.abort(Error::Stream(StreamError::Evicted));

	let state = producer.state.read();
	assert!(
		!state.is_stale(0, &drift.edge, drift.budget.at(0)),
		"a vanished edge is no reason to drop what is left"
	);
}

#[test]
#[cfg(feature = "async")]
fn a_lower_key_is_never_the_live_edge() {
	let producer = track_producer("test", Info::timed());
	// A high timestamp on a lower key is not a live edge: a copy received from past its
	// first frame, never checked against its neighbors, may run past where its successor
	// starts. Only groups above the candidate anchor the measure, so it cannot convict the
	// group that follows it.
	let mut straggler = producer.create_empty(0u64.into()).unwrap();
	straggler.start_at(1).unwrap();
	for millis in [0, 60_000] {
		straggler
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
	}
	straggler.finish().unwrap();

	let mut next = producer.create_empty(1u64.into()).unwrap();
	next.write_frame(Frame::new(next.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	next.finish().unwrap();

	let mut subscriber = producer.subscribe(replay());
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
}

#[test]
#[cfg(feature = "async")]
fn only_a_local_cap_keeps_its_newest_group_behind_the_live_edge() {
	let mut producer = track_producer("test", Info::timed());
	for second in 0..=10 {
		append_at(&mut producer, second * 1000);
	}

	// Drift is measured below a local cap, so with a zero budget the newest group under it
	// is still fresh: the reader has yet to see the groups past it.
	let mut subscriber = producer.subscribe(superseding(None)).with_range(..2);
	assert_eq!(drain(&mut subscriber), vec![1]);
	let mut subscriber = producer.subscribe(superseding(None)).ordered().with_range(..2);
	// Group 0 is stale against it, which the read reports before the group.
	assert_eq!(items(&mut subscriber), ["gap 0..1 (old)", "group 1", "pending"]);

	// The range's own end hides nothing: every group is behind the live edge.
	let mut subscriber = producer.subscribe(superseding(1));
	assert_eq!(drain(&mut subscriber), Vec::<u64>::new());
	let mut subscriber = producer.subscribe(superseding(1)).ordered();
	assert_eq!(items(&mut subscriber), ["gap 0..2 (old)"]);

	// A budget that covers it delivers the range, and nothing above it.
	let mut subscriber = producer.subscribe(within(Duration::from_secs(30), 1));
	assert_eq!(drain(&mut subscriber), vec![1, 0]);
}

/// A bounded range judges its last group against the track's max age past its end, as a
/// fetch of it does: one with no end of its own whose successor puts it past the max age is
/// old, though nothing in the range follows it, even with a later range open past a gap.
/// One within the max age is served.
#[test]
#[cfg(feature = "async")]
fn a_bounded_range_refuses_its_last_group_past_max_age() {
	for (edge, want) in [(2_500, "gap 0..1 (old)"), (1_500, "group 0")] {
		let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
		for millis in [0, 1_000, edge] {
			append_at(&mut producer, millis);
		}
		let mut subscriber = producer
			.subscribe(replay().with_ranges([Range::groups(0..1)]))
			.ordered();
		assert_eq!(items(&mut subscriber), [want], "edge at {edge}ms");
		// A range open past a gap leaves the bounded one before it short: group 1 sits in
		// the gap, so only the whole track puts group 0 past the max age.
		let mut subscriber = producer
			.subscribe(replay().with_ranges([Range::groups(0..1), Range::groups(2..)]))
			.ordered();
		assert_eq!(
			items(&mut subscriber),
			[want, "group 2", "pending"],
			"edge at {edge}ms, an open tail"
		);
		// The reader's own budget judges past its range too, but not past its local cap.
		let mut subscriber = producer.subscribe(superseding(0)).ordered();
		assert_eq!(
			items(&mut subscriber),
			["gap 0..1 (old)"],
			"edge at {edge}ms, a zero budget"
		);
		let mut subscriber = producer.subscribe(superseding(None)).ordered().with_range(..1);
		assert_eq!(
			items(&mut subscriber),
			match edge {
				2_500 => vec!["pending"],
				_ => vec!["group 0", "pending"],
			},
			"edge at {edge}ms, a zero budget under a cap"
		);
	}
}

/// A group the track's max age gave up stays given up when the reader widens its budget,
/// even once the edge that aged it is gone: the publisher's bound, not the reader's budget,
/// judged it. Group 0 is 1.6s behind the edge past the reader's cap, and below the cap only
/// 0.9s behind group 1.
#[test]
#[cfg(feature = "async")]
fn a_capped_reader_keeps_a_group_past_max_age_given_up_on_widening() {
	let mut producer = track_producer("test", Info::timed().with_max_age(Duration::from_secs(1)));
	append_at(&mut producer, 0);
	append_at(&mut producer, 900);
	let mut edge = producer.append_next().unwrap();
	edge.write_frame(Frame::new(
		Timestamp::from_millis(2_500).unwrap(),
		bytes::Bytes::from_static(b"x"),
	))
	.unwrap();
	let mut subscriber = producer
		.subscribe(within(Duration::from_millis(100), None))
		.with_range(..2);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending());
	assert_eq!(drain(&mut subscriber), vec![1]);
	// Named at the max age, so a peer reading it is settled however wide its budget.
	assert_eq!(
		subscriber.poll_drop(&waiter),
		Poll::Ready((0..1, Hole::stale(Duration::from_secs(1))))
	);

	edge.abort();
	subscriber.update(within(Duration::from_secs(10), None)).unwrap();
	assert_eq!(
		drain(&mut subscriber),
		Vec::<u64>::new(),
		"the max age gave it up for good"
	);
}

/// A front takes back all its copy settled, a group the copy wrote off by its own budget
/// included: the front discarded that verdict, so it is judged and reported again.
#[test]
#[cfg(feature = "async")]
fn taking_back_reports_a_stale_group_again() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	append_at(&mut producer, 900);
	append_at(&mut producer, 2_500);
	let mut subscriber = producer.subscribe(within(Duration::from_millis(100), 2));
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_drop(&waiter).is_pending());
	let stale = Poll::Ready((0..1, Hole::stale(Duration::from_millis(100))));
	for _ in 0..2 {
		assert_eq!(drain(&mut subscriber), vec![2, 1]);
		assert_eq!(subscriber.poll_drop(&waiter), stale);
		assert!(subscriber.poll_drop(&waiter).is_pending());
		subscriber.take_back(0..3);
		subscriber.rescan_drops();
	}
}

/// Drift is measured against every group the track holds: one in the gap between two ranges is
/// never read, but it supersedes the group below it all the same.
#[test]
#[cfg(feature = "async")]
fn a_group_in_a_gap_between_ranges_is_a_drift_edge() {
	let mut ranges = Subscription::default().with_ranges([Some(0), None].map(|end| Range {
		start: Start::live(Some(Duration::from_secs(5))),
		end,
		..Default::default()
	}));
	ranges.placed = [(0, 0), (1, 10)].into();
	let producer = track_producer("test", Info::timed());
	let write = |key: u64| {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				Timestamp::from_millis(key * 1000).unwrap(),
				bytes::Bytes::from_static(b"x"),
			))
			.unwrap();
		group.finish().unwrap();
	};
	write(0);
	write(8);
	assert_eq!(
		drain(&mut producer.subscribe(ranges.clone())),
		vec![0],
		"8 s behind, but its reach is 8"
	);
	write(1);
	assert_eq!(
		drain(&mut producer.subscribe(ranges)),
		Vec::<u64>::new(),
		"1 bounds it 7 s behind the edge"
	);
}

/// A group handed out before the ranges moved above it is still judged against every newer
/// group: group 1, which the new run leaves out, puts group 0 18s behind the edge, past the
/// budget, though the run's own group 10 alone would put it 9s behind.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_group_is_judged_against_groups_a_moved_run_leaves_out() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let budget = Subscription::default().with_max(Duration::from_secs(15));
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(budget);
	let mut zero = producer.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(at(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut held = subscriber.recv_group().await.unwrap().expect("group 0");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut ten = producer.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(at(10_000), bytes::Bytes::from_static(b"x")))
		.unwrap();
	ten.finish().unwrap();
	let run = Range {
		start: Start::live(Some(Duration::from_secs(15))),
		end: Some(19),
		..Default::default()
	};
	let mut run = Subscription::default().with_ranges([run]);
	run.placed = [(0, 10)].into();
	subscriber.update(run).unwrap();
	for (key, millis) in [(1, 1000), (19, 19_000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(at(millis), bytes::Bytes::from_static(b"x")))
			.unwrap();
		group.finish().unwrap();
	}

	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(matches!(pending.await.unwrap(), Err(Error::Stream(StreamError::Old))));
}

/// A history read whose ranges passed over a group outside every range offers it once a
/// range covers it again, as any lowered start does. What it holds unread goes in the
/// subscription's order: the buffered groups first read, and the two a widening owes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_widened_history_read_offers_a_group_it_passed_over() {
	for (order, want) in [
		(Order::Descending, [2, 1, 3, 4, 0]),
		(Order::Ascending, [1, 2, 3, 0, 4]),
	] {
		let producer = track_producer("test", Info::timed());
		let _everything = producer.subscribe(Subscription::default().with_ranges([Range::ALL]));
		let subscription = |range| Subscription::default().with_ranges([range]).ordered(order);
		let mut sub = producer.subscribe(subscription(Range::groups(1..3)));
		for key in 0..5 {
			let mut group = producer.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(
					Timestamp::from_millis(key).unwrap(),
					bytes::Bytes::from_static(b"x"),
				))
				.unwrap();
			group.finish().unwrap();
		}
		let mut read = Vec::new();
		let oldest = Range {
			start: Start::Oldest,
			end: Some(4),
			..Default::default()
		};
		for (range, count) in [(None, 2), (Some(Range::groups(3..4)), 1), (Some(oldest), 2)] {
			if let Some(range) = range {
				sub.update(subscription(range)).unwrap();
			}
			for _ in 0..count {
				read.push(sub.recv_group().await.unwrap().expect("a group").start);
			}
			// Each window ends once read.
			assert!(sub.recv_group().await.unwrap().is_none(), "{order:?}: {read:?}");
		}
		assert_eq!(read, want, "{order:?}");
	}
}

/// A drift snapshot taken while the window waits on its first group is taken again once
/// that group settles it. Groups 0 and 1 land between the snapshot and the arrival: the
/// settled join keeps group 0, where it started, though group 1 supersedes it.
#[test]
fn the_first_arrival_retakes_a_pending_drift_snapshot() {
	for ordered in [false, true] {
		let mut producer = track_producer("test", Info::timed());
		// A live join at the first group to arrive, ending at time 0.
		let subscription = Subscription::default().with_ranges([Range {
			start: Start::LATEST,
			end: Some(0),
			..Default::default()
		}]);
		let mut subscriber = producer.subscribe(subscription);
		let Inner::Plain(cursor) = &mut subscriber.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let waiter = kio::Waiter::noop();
		cursor.sync();
		assert!(cursor.filter.window.is_pending());
		let Poll::Ready(Ok(mut drift)) = cursor.poll_drift(&cursor.servable(), &waiter) else {
			unreachable!("a drift snapshot is always ready");
		};

		append_at(&mut producer, 0);
		append_at(&mut producer, 1000);
		let res = match ordered {
			true => cursor.poll_next_with(0, &mut drift, &mut Scan::next(true), &waiter),
			false => cursor.poll_recv_with(&mut drift, Pick::Next, &waiter),
		};
		let Poll::Ready(Ok(Walked::Found(peeked))) = res else {
			panic!("the join starts at group 0 (ordered: {ordered})");
		};
		assert_eq!(peeked.group.start, 0);
	}
}

/// A [`Control`] replacing the ranges and the cursor moving its cap each change only
/// their own part of what handed-out groups are judged by, whichever goes first,
/// and with the cap moving between the ranges being written and republished.
#[test]
fn a_control_update_and_a_cap_never_publish_a_mismatched_pair() {
	let published = |subscriber: &Subscriber| {
		let Inner::Plain(cursor) = &subscriber.inner else {
			unreachable!("a local subscriber reads its own cursor");
		};
		let current = cursor.published.read();
		(current.servable, current.budget.clone())
	};
	let ranges = Subscription::default().with_range(10..20);
	let expected = (Servable { end: Some(5) }, Budget::uniform(Duration::MAX));
	for order in ["ranges first", "cap first", "cap between"] {
		let producer = track_producer("test", Info::timed());
		// Group 10 is held, so the time start names it.
		producer
			.append_empty(Timestamp::from_millis(10).unwrap())
			.unwrap()
			.finish()
			.unwrap();
		let mut subscriber = producer.subscribe(Subscription::default());
		let control = subscriber.control();
		match order {
			"ranges first" => {
				control.update(ranges.clone()).unwrap();
				subscriber.set_range(..5);
			}
			"cap first" => {
				subscriber.set_range(..5);
				control.update(ranges.clone()).unwrap();
			}
			_ => {
				control.subscription.update(ranges.clone()).unwrap();
				subscriber.set_range(..5);
				control.republish.as_ref().unwrap().publish(&control.subscription);
			}
		}
		assert!(published(&subscriber) == expected, "{order}");
		let _ = subscriber.poll_recv_group(&kio::Waiter::noop());
		assert!(published(&subscriber) == expected, "{order}, once the cursor syncs");
	}
}

/// Ranges replaced through a [`Control`] republish the budget a held group is judged under at
/// once, before the cursor next reads: group 0 falls 18s behind, past the budget it was handed
/// out under but within the new one.
#[kio::test]
#[cfg(feature = "async")]
async fn a_control_update_moves_the_budget_a_held_group_is_judged_under() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let budget = Subscription::default().with_max(Duration::from_secs(15));
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(budget);
	let mut zero = producer.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(at(0), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let mut held = subscriber.recv_group().await.unwrap().expect("group 0");
	assert!(held.read_frame().await.unwrap().is_some());

	let mut ten = producer.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(at(10_000), bytes::Bytes::from_static(b"x")))
		.unwrap();
	ten.finish().unwrap();
	let run = Range {
		start: Start::live(Some(Duration::from_secs(20))),
		end: Some(19),
		..Default::default()
	};
	let mut run = Subscription::default().with_ranges([run]);
	run.placed = [(0, 10)].into();
	subscriber.control().update(run).unwrap();
	for (key, millis) in [(1, 1000), (19, 19_000)] {
		let mut group = producer.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(at(millis), bytes::Bytes::from_static(b"x")))
			.unwrap();
		group.finish().unwrap();
	}

	let pending = kio::clock::sim::spawn(async move { held.read_frame().await });
	kio::clock::sim::yield_now().await;
	assert!(!pending.is_finished(), "group 0 is within the new budget");
	drop(subscriber);
}

#[test]
#[cfg(feature = "async")]
fn a_capped_subscriber_measures_drift_against_its_cap() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 0);
	append_at(&mut producer, 1000);

	// Capped at group 0: the route running on past the cap is data this subscriber
	// can never be served, so it isn't a live edge to be late against.
	let mut subscriber = producer.subscribe(within(Duration::from_millis(500), None));
	subscriber.set_range(..1);
	assert_eq!(drain(&mut subscriber), vec![0]);

	// Raising the cap re-offers the parked group, now measured against the wider
	// edge it just admitted.
	subscriber.set_range(..);
	assert_eq!(drain(&mut subscriber), vec![1]);
}
