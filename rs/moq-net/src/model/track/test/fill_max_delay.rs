//! The max delay a fill declares for the readers waiting on it.

use super::*;

#[test]
fn fill_max_delay_sparse_track_refuse_preserves_history() {
	struct Flag(std::sync::atomic::AtomicBool);
	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::Release);
		}
	}
	let flag = Arc::new(Flag(std::sync::atomic::AtomicBool::new(false)));
	let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
	let poll_ordered = |live: &mut Ordered| loop {
		flag.0.store(false, std::sync::atomic::Ordering::Release);
		match live.poll_next_item(&waiter) {
			Poll::Ready(item) => return Poll::Ready(item),
			Poll::Pending if flag.0.load(std::sync::atomic::Ordering::Acquire) => continue,
			Poll::Pending => return Poll::Pending,
		}
	};

	let producer = track_producer("video", Info::timed().with_max_age(None));
	let requests = producer.requests();
	requests
		.create_group(Frame::new(Timestamp::from_millis(0).unwrap(), b"0".as_slice()))
		.unwrap()
		.finish_at(1_000)
		.unwrap();

	let mut live = producer
		.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
			min: None,
			max: Some(Duration::from_secs(3)),
		})]))
		.ordered();
	let noop = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(Item::Group(first)))) = poll_ordered(&mut live) else {
		panic!("expected initial live group");
	};
	assert_eq!(first.start, 0);

	requests
		.create_group(Frame::new(Timestamp::from_millis(41_000).unwrap(), b"41".as_slice()))
		.unwrap()
		.finish_at(42_000)
		.unwrap();

	// Polling advances the live reader across the 1 s..41 s gap and queues its fill.
	assert!(poll_ordered(&mut live).is_pending(), "waits on the missing span");

	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&noop) else {
		panic!("expected fill for sparse gap");
	};
	assert_eq!((fill.start().group, fill.end()), (1_000, 41_000));
	assert_eq!(fill.max_delay(), Some(Duration::from_secs(3)));

	fill.refuse_groups(1_000..41_000, Error::Stream(StreamError::Old));
	drop(fill);

	assert!(matches!(
		poll_ordered(&mut live),
		Poll::Ready(Ok(Some(Item::Gap { range, .. }))) if range == (1_000..41_000)
	));
	let Poll::Ready(Ok(Some(Item::Group(latest)))) = poll_ordered(&mut live) else {
		panic!("expected live group after refusing stale gap");
	};
	assert_eq!(latest.start, 41_000);
	assert!(poll_ordered(&mut live).is_pending());

	// Refusing did not mark the groups lost, so a later history reader still asks for them.
	let mut history = producer.subscribe(Subscription::default().with_ranges([Range::groups(1_000..41_000)]));
	assert!(history.poll_recv_group(&noop).is_pending());
	let Poll::Ready(Ok(Some(refill))) = requests.poll_requested_fill(&noop) else {
		panic!("expected fresh fill for later history reader");
	};
	assert_eq!((refill.start().group, refill.end()), (1_000, 41_000));
	assert_eq!(refill.max_delay(), None);
}

#[test]
fn fill_max_delay_widens_when_history_or_unlimited_reader_joins() {
	let noop = kio::Waiter::noop();
	for wider in [
		Range::groups(1_000..41_000),
		Range::from(Start::Live { min: None, max: None }),
	] {
		let producer = track_producer("video", Info::timed().with_max_age(None));
		let requests = producer.requests();
		requests
			.create_group(Frame::new(Timestamp::from_millis(0).unwrap(), b"0".as_slice()))
			.unwrap()
			.finish_at(1_000)
			.unwrap();

		let mut live = producer
			.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
				min: None,
				max: Some(Duration::from_secs(3)),
			})]))
			.ordered();
		let Poll::Ready(Ok(Some(Item::Group(_)))) = live.poll_next_item(&noop) else {
			panic!("expected initial live group");
		};

		requests
			.create_group(Frame::new(Timestamp::from_millis(41_000).unwrap(), b"41".as_slice()))
			.unwrap()
			.finish_at(42_000)
			.unwrap();

		assert!(live.poll_next_item(&noop).is_pending());

		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&noop) else {
			panic!("expected fill for sparse gap");
		};
		assert_eq!(fill.max_delay(), Some(Duration::from_secs(3)));

		let mut joiner = producer.subscribe(Subscription::default().with_ranges([wider]));
		let _ = joiner.poll_recv_group(&noop);
		assert_eq!(fill.max_delay(), None);
	}
}

#[test]
fn fill_max_delay_mixed_range_subscription_is_conservative() {
	let noop = kio::Waiter::noop();
	let producer = track_producer("video", Info::timed().with_max_age(None));
	let requests = producer.requests();
	requests
		.create_group(Frame::new(Timestamp::from_millis(0).unwrap(), b"0".as_slice()))
		.unwrap()
		.finish_at(1_000)
		.unwrap();

	let mut mixed = producer
		.subscribe(Subscription::default().with_ranges([
			Range::groups(0..1),
			Range::from(Start::Live {
				min: None,
				max: Some(Duration::from_secs(3)),
			}),
		]))
		.ordered();
	let Poll::Ready(Ok(Some(Item::Group(_)))) = mixed.poll_next_item(&noop) else {
		panic!("expected group 0");
	};

	requests
		.create_group(Frame::new(Timestamp::from_millis(41_000).unwrap(), b"41".as_slice()))
		.unwrap()
		.finish_at(42_000)
		.unwrap();

	assert!(mixed.poll_next_item(&noop).is_pending());

	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&noop) else {
		panic!("expected fill for sparse gap");
	};
	assert_eq!((fill.start().group, fill.end()), (1_000, 41_000));
	assert_eq!(fill.max_delay(), None);
}
