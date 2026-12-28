use super::*;

fn recv(consumer: &mut Consumer) -> Poll<Result<Option<Datagram>>> {
	consumer.poll_recv(&kio::Waiter::noop())
}

/// A scale-less datagram's timestamp: its sequence.
fn seq(sequence: u64) -> Timestamp {
	Timestamp::unscaled(sequence)
}

fn ms(millis: u64) -> Timestamp {
	Timestamp::from_millis(millis).unwrap()
}

fn sequence(consumer: &mut Consumer) -> u64 {
	match recv(consumer) {
		Poll::Ready(Ok(Some(datagram))) => datagram.timestamp.value(),
		other => panic!("expected a datagram, got {other:?}"),
	}
}

#[test]
fn passive_forwarding_keeps_the_tail_without_adding_demand() {
	let mut producer = Info::default().produce("audio");
	let mut observer = producer.weak().observe(stats::Scope::default()).unwrap();
	let mut copy = observer.clone();
	assert_eq!(producer.priority(), None);
	let mut reader = producer.consume();
	reader.set_priority(-7);
	assert_eq!(producer.priority(), Some(-7));
	drop(reader);
	assert_eq!(producer.priority(), None);
	producer.write(Datagram::new(seq(0), &b"tail"[..])).unwrap();
	producer.finish();
	for consumer in [&mut observer, &mut copy] {
		let Poll::Ready(Ok(Some(datagram))) = consumer.poll_recv(&kio::Waiter::noop()) else {
			panic!("tail lost");
		};
		assert_eq!(datagram.payload.as_ref(), b"tail");
		assert!(matches!(
			consumer.poll_recv(&kio::Waiter::noop()),
			Poll::Ready(Ok(None))
		));
	}
}

#[test]
fn datagrams_are_delivered_in_arrival_order_whatever_their_key() {
	let mut producer = Info::default().with_timescale(Timescale::MILLI).produce("dg");
	let mut consumer = producer.consume();
	for millis in [0, 10, 3, 11] {
		producer.write(Datagram::new(ms(millis), "x")).unwrap();
	}
	let got: Vec<u64> = (0..4).map(|_| sequence(&mut consumer)).collect();
	assert_eq!(got, [0, 10, 3, 11]);
	assert!(recv(&mut consumer).is_pending());
}

#[test]
fn a_legacy_key_rides_beside_the_datagram() {
	let mut producer = Info::default().with_timescale(Timescale::MILLI).produce("dg");
	let mut consumer = producer.consume();
	producer.write_received(Datagram::new(ms(5), "a"), Some(42)).unwrap();
	producer.write(Datagram::new(ms(5), "b")).unwrap();
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some((first, wire)))) = consumer.poll_recv_wire(&waiter) else {
		panic!("expected a datagram");
	};
	assert_eq!((first.payload.as_ref(), wire), (&b"a"[..], Some(42)));
	let Poll::Ready(Ok(Some((_, wire)))) = consumer.poll_recv_wire(&waiter) else {
		panic!("expected a datagram");
	};
	assert_eq!(wire, None);
}

#[test]
fn a_consumer_starts_live() {
	let mut producer = Info::default().produce("dg");
	producer.write(Datagram::new(seq(0), "old")).unwrap();
	let mut consumer = producer.consume();
	assert!(recv(&mut consumer).is_pending());
	producer.write(Datagram::new(seq(1), "new")).unwrap();
	assert_eq!(sequence(&mut consumer), 1);
}

#[test]
fn a_keyframe_burst_is_held_whole() {
	let mut producer = Info::default().produce("dg");
	let mut consumer = producer.consume();
	// A 180 KB keyframe in path-sized datagrams, written before the reader runs.
	for sequence in 0..150 {
		producer.write(Datagram::new(seq(sequence), vec![0; 1200])).unwrap();
	}
	for expected in 0..150 {
		assert_eq!(sequence(&mut consumer), expected);
	}
}

/// A reader that stalls past [`MAX_AGE`] resumes live: what expired is skipped and
/// dropped, never queued ahead of fresh datagrams.
#[kio::test]
async fn a_stalled_consumer_resumes_live() {
	let mut producer = Info::default().produce("dg");
	let mut stalled = producer.consume();
	let mut fresh = producer.consume();
	for sequence in 0..3 {
		producer.write(Datagram::new(seq(sequence), "old")).unwrap();
	}
	assert_eq!(sequence(&mut fresh), 0);
	kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
	// Nothing fresh is held, so both wait.
	assert!(recv(&mut stalled).is_pending());
	assert!(recv(&mut fresh).is_pending());
	producer.write(Datagram::new(seq(3), "new")).unwrap();
	assert_eq!(
		producer.state.read().held.borrow().buffer.len(),
		1,
		"the expired ones went"
	);
	assert_eq!(sequence(&mut stalled), 3);
	assert_eq!(sequence(&mut fresh), 3);
	// Within the age, a write survives the wait.
	producer.write(Datagram::new(seq(4), "x")).unwrap();
	kio::clock::sleep(MAX_AGE).await;
	assert_eq!(sequence(&mut stalled), 4);
}

/// A writer on a worker whose ambient clock is a stale `Deadlines` sample still stamps a
/// fresh datagram: the track stamps and ages on the clock it captured, read live.
#[kio::test]
async fn a_stale_worker_clock_never_ages_a_fresh_datagram() {
	let mut producer = Info::default().produce("dg");
	let mut consumer = producer.consume();
	let live = kio::clock::Clock::current();
	let worker = kio::clock::Deadlines::new(kio::clock::now());
	kio::clock::sleep(MAX_AGE * 2).await;
	{
		let _entered = worker.enter();
		assert!(
			live.now().duration_since(kio::clock::now()) > MAX_AGE,
			"the worker's clock is stale"
		);
		producer.write(Datagram::new(seq(0), "fresh")).unwrap();
	}
	assert_eq!(sequence(&mut consumer), 0);
}

/// A read that finds nothing fresh still drops an expired burst, so an idle track with
/// readers doesn't hold it until its next write, and wakes no parked reader doing so.
#[kio::test]
async fn a_read_finding_nothing_fresh_drops_the_expired_burst() {
	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		}
	}
	let held = |producer: &Producer| producer.state.read().held.borrow().buffer.len();

	let mut producer = Info::default().produce("dg");
	let mut idle = producer.consume();
	let mut parked = producer.consume();
	for sequence in 0..3 {
		producer.write(Datagram::new(seq(sequence), "x")).unwrap();
	}
	for expected in 0..3 {
		assert_eq!(sequence(&mut parked), expected);
	}
	let count = Arc::new(Count(Default::default()));
	let waiter = kio::Waiter::new(std::task::Waker::from(count.clone()));
	assert!(parked.poll_recv(&waiter).is_pending());

	kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
	assert_eq!(held(&producer), 3, "nothing trims on its own");
	assert!(recv(&mut idle).is_pending());
	assert_eq!(held(&producer), 0, "the pending read dropped the expired burst");
	assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 0, "nobody was woken");

	// Likewise on a finished track, where the read ends instead.
	for sequence in 3..6 {
		producer.write(Datagram::new(seq(sequence), "x")).unwrap();
	}
	for expected in 3..6 {
		assert_eq!(sequence(&mut parked), expected);
	}
	producer.clone().finish();
	kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
	assert_eq!(held(&producer), 3);
	assert!(matches!(recv(&mut idle), Poll::Ready(Ok(None))));
	assert_eq!(held(&producer), 0, "the final read dropped the expired burst");
}

#[test]
fn a_stalled_consumer_holds_a_bounded_number_of_bytes() {
	for (size, written) in [(MAX_PAYLOAD, 40), (0, MAX_BUFFERED_BYTES / ENTRY_COST + 5)] {
		let mut producer = Info::default().produce("dg");
		let mut consumer = producer.consume();
		for sequence in 0..written as u64 {
			producer.write(Datagram::new(seq(sequence), vec![0; size])).unwrap();
		}
		// The newest that fit stayed; the stalled reader skips to the oldest of them.
		let held = MAX_BUFFERED_BYTES / (size + ENTRY_COST);
		assert_eq!(sequence(&mut consumer), (written - held) as u64, "{size}-byte payloads");
	}
}

#[test]
fn a_track_holds_only_what_a_consumer_has_yet_to_read() {
	let held = |producer: &Producer| producer.state.read().held.borrow().buffer.len();

	// Nobody to read it.
	let mut producer = Info::default().produce("dg");
	producer.write(Datagram::new(seq(0), "x")).unwrap();
	assert_eq!(held(&producer), 0);

	// Read by every consumer, it goes with the next write.
	let mut fast = producer.consume();
	let mut slow = producer.consume();
	for sequence in 0..3 {
		producer.write(Datagram::new(seq(sequence), "x")).unwrap();
	}
	for _ in 0..3 {
		sequence(&mut fast);
	}
	producer.write(Datagram::new(seq(3), "x")).unwrap();
	assert_eq!(held(&producer), 4, "the slow reader has read none");
	for expected in 0..4 {
		assert_eq!(sequence(&mut slow), expected);
	}
	sequence(&mut fast);
	producer.write(Datagram::new(seq(4), "x")).unwrap();
	assert_eq!(held(&producer), 1);

	// A clone counts in from its original's position, and leaving counts it out.
	let mut copy = slow.clone();
	let observer = slow.observe();
	assert_eq!(sequence(&mut slow), 4);
	assert_eq!(sequence(&mut fast), 4);
	assert_eq!(held(&producer), 1, "the copy and the observer have yet to read it");
	assert_eq!(sequence(&mut copy), 4);
	drop(observer);
	assert_eq!(held(&producer), 0);
}

#[test]
fn timestamps_must_match_the_track() {
	let mut timed = Info::default().with_timescale(Timescale::MILLI).produce("dg");
	let mut consumer = timed.consume();
	assert!(matches!(
		timed.write(Datagram::new(seq(0), "x")),
		Err(Error::Timestamp(_))
	));
	timed
		.write(Datagram::new(Timestamp::from_secs(1).unwrap(), "x"))
		.unwrap();
	let Poll::Ready(Ok(Some(datagram))) = recv(&mut consumer) else {
		panic!("expected a datagram");
	};
	// Converted into the track's scale.
	assert_eq!(datagram.timestamp, Timestamp::from_millis(1000).unwrap());
	let mut untimed = Info::default().produce("dg");
	assert!(matches!(
		untimed.write(Datagram::new(Timestamp::from_secs(1).unwrap(), "x")),
		Err(Error::Timestamp(_))
	));
	untimed.write(Datagram::new(seq(4), "x")).unwrap();
}

#[test]
fn the_end_reaches_consumers() {
	let mut producer = Info::default().produce("dg");
	let mut finished = producer.consume();
	producer.clone().finish();
	assert!(matches!(recv(&mut finished), Poll::Ready(Ok(None))));
	assert!(matches!(producer.write(Datagram::new(seq(0), "x")), Err(Error::Closed)));

	let producer = Info::default().produce("dg");
	let mut dropped = producer.consume();
	drop(producer);
	assert!(matches!(recv(&mut dropped), Poll::Ready(Err(Error::Dropped))));
}

#[test]
fn a_finish_delivers_what_is_buffered() {
	let mut producer = Info::default().produce("dg");
	let mut consumer = producer.consume();
	producer.write(Datagram::new(seq(0), "a")).unwrap();
	producer.write(Datagram::new(seq(1), "b")).unwrap();
	producer.finish();
	assert_eq!(sequence(&mut consumer), 0);
	assert_eq!(sequence(&mut consumer), 1);
	assert!(matches!(recv(&mut consumer), Poll::Ready(Ok(None))));

	// A consumer arriving after the finish never reads them.
	let mut producer = Info::default().produce("dg");
	let _reading = producer.consume();
	producer.write(Datagram::new(seq(0), "a")).unwrap();
	producer.clone().finish();
	let mut late = producer.consume();
	assert!(matches!(recv(&mut late), Poll::Ready(Ok(None))));

	// Nobody left to read them, they go: on a finish with no consumer, or with the last
	// consumer of a finished track.
	let mut producer = Info::default().produce("dg");
	producer.write(Datagram::new(seq(0), "a")).unwrap();
	producer.clone().finish();
	assert!(producer.state.read().held.borrow().buffer.is_empty());
	let mut producer = Info::default().produce("dg");
	let reading = producer.consume();
	producer.write(Datagram::new(seq(0), "a")).unwrap();
	producer.clone().finish();
	assert_eq!(producer.state.read().held.borrow().buffer.len(), 1);
	drop(reading);
	assert!(producer.state.read().held.borrow().buffer.is_empty());
	assert_eq!(producer.state.read().held.borrow().bytes, 0);

	// An abort drops them.
	let mut producer = Info::default().produce("dg");
	let mut consumer = producer.consume();
	producer.write(Datagram::new(seq(0), "a")).unwrap();
	producer.abort(Error::Stream(crate::StreamError::Cancel));
	assert!(matches!(
		recv(&mut consumer),
		Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
	));
}

#[test]
fn the_publisher_sees_the_highest_priority() {
	let producer = Info::default().produce("dg");
	assert_eq!(producer.priority(), None);
	let mut low = producer.consume();
	let mut high = low.clone();
	high.set_priority(5);
	low.set_priority(-3);
	assert_eq!(producer.priority(), Some(5));
	assert!(producer.poll_priority(&kio::Waiter::noop(), Some(5)).is_pending());
	drop(high);
	assert_eq!(
		producer.poll_priority(&kio::Waiter::noop(), Some(5)),
		Poll::Ready(Some(-3))
	);
	assert!(!producer.close_unused());
	drop(low);
	assert!(producer.close_unused());
}

#[test]
fn priority_changed_reports_the_current_value_then_each_change() {
	let waiter = kio::Waiter::noop();
	let mut producer = Info::default().produce("dg");
	assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(None));
	assert!(producer.poll_priority_changed(&waiter).is_pending());
	let mut consumer = producer.consume();
	consumer.set_priority(4);
	assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(Some(4)));
	assert!(producer.poll_priority_changed(&waiter).is_pending());
	// A clone watches on its own, starting from the current value.
	let mut clone = producer.clone();
	assert_eq!(clone.poll_priority_changed(&waiter), Poll::Ready(Some(4)));
	drop(consumer);
	assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(None));
}

#[test]
fn a_request_resolves_its_consumers() {
	let request = Request::new("dg".into());
	let consumer = request
		.weak()
		.try_consume(stats::Scope::default(), DEFAULT_PRIORITY, true)
		.unwrap();
	assert!(consumer.poll_info(&kio::Waiter::noop()).is_pending());
	let info = Info::default().with_priority(3);
	let _producer = request.accept(info);
	assert!(matches!(consumer.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));

	let request = Request::new("dg".into());
	let mut consumer = request
		.weak()
		.try_consume(stats::Scope::default(), DEFAULT_PRIORITY, true)
		.unwrap();
	request.reject(Error::Stream(crate::StreamError::NotFound));
	assert!(matches!(
		recv(&mut consumer),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
	));
	assert!(matches!(
		consumer.poll_info(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
	));
}

/// A peer's datagram that does not fit the track keeps the wire code, unlike a local write.
#[test]
fn a_received_mismatch_keeps_its_wire_code() {
	let mut untimed = Info::default().produce("dg");
	for wire in [None, Some(7)] {
		let datagram = Datagram::new(Timestamp::from_secs(1).unwrap(), "x");
		assert!(matches!(
			untimed.write_received(datagram, wire),
			Err(Error::Stream(crate::StreamError::TimestampMismatch))
		));
	}
}
