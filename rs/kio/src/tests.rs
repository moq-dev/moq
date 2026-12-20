//! Regression tests for the value/closed/consumer waiter split.
//!
//! Each non-close event must wake only the waiters that care about it: a value
//! modification wakes neither `closed()` nor `wanted_changed`, and consumer
//! create/drop wakes neither value nor `closed()` waiters. We drive the public
//! async futures by hand with a counting waker so we can assert that a waiter
//! was *not* notified.

use std::{
	future::Future,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll, Wake, Waker},
};

use crate::Producer;

#[test]
fn handles_accept_send_only_state() {
	use std::cell::Cell;

	fn require_send_sync<T: Send + Sync>() {}
	require_send_sync::<Producer<Cell<()>>>();
	require_send_sync::<crate::Consumer<Cell<()>>>();
	require_send_sync::<crate::Shared<Cell<()>>>();
	require_send_sync::<crate::Weak<Cell<()>>>();
	require_send_sync::<crate::ProducerPassive<Cell<()>>>();
	require_send_sync::<crate::ConsumerPassive<Cell<()>>>();
}

/// A waker that counts how many times it was woken.
struct CountWaker(AtomicUsize);

impl CountWaker {
	fn new() -> Arc<Self> {
		Arc::new(Self(AtomicUsize::new(0)))
	}

	fn count(&self) -> usize {
		self.0.load(Ordering::SeqCst)
	}
}

impl Wake for CountWaker {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

/// Bundle a counting waker with a `Context` borrowing it.
fn counting() -> (Arc<CountWaker>, Waker) {
	let waker = CountWaker::new();
	let w = Waker::from(waker.clone());
	(waker, w)
}

#[test]
fn value_modification_does_not_wake_consumer() {
	let producer = Producer::new(0u32);
	let consumer = producer.consume();

	let (waker, w) = counting();
	let mut cx = Context::from_waker(&w);

	let mut fut = Box::pin(producer.wanted_changed(true));
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

	// `wanted_changed()` only cares about the consumer count, so value churn shouldn't wake it.
	for i in 1..=100 {
		*producer.write().ok().expect("open") = i;
	}
	assert_eq!(waker.count(), 0, "value modification spuriously woke wanted_changed()");
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

	// Dropping the last consumer is what should wake it.
	drop(consumer);
	assert!(
		waker.count() >= 1,
		"dropping the last consumer did not wake wanted_changed()"
	);
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(false))));
}

#[test]
fn value_modification_does_not_wake_closed() {
	let producer = Producer::new(0u32);
	let _consumer = producer.consume();

	let (waker, w) = counting();
	let mut cx = Context::from_waker(&w);

	let mut fut = Box::pin(producer.closed());
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

	// The hot path: a parked `closed()` must survive per-modification churn untouched.
	for i in 1..=100 {
		*producer.write().ok().expect("open") = i;
	}
	assert_eq!(waker.count(), 0, "value modification spuriously woke closed()");
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

	// Closing is what should wake it.
	producer.close().expect("open");
	assert!(waker.count() >= 1, "close did not wake closed()");
	assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(())));
}

#[test]
fn consumer_churn_does_not_wake_value_or_closed() {
	let producer = Producer::new(0u32);

	let (value_waker, vw) = counting();
	let mut value_cx = Context::from_waker(&vw);
	let (closed_waker, cw) = counting();
	let mut closed_cx = Context::from_waker(&cw);

	// Wait for a value we never set, so the future stays pending throughout.
	let mut value_fut = Box::pin(producer.wait(|m| if **m == 99 { Poll::Ready(()) } else { Poll::Pending }));
	let mut closed_fut = Box::pin(producer.closed());
	assert!(matches!(value_fut.as_mut().poll(&mut value_cx), Poll::Pending));
	assert!(matches!(closed_fut.as_mut().poll(&mut closed_cx), Poll::Pending));

	// Cross the 0<->1 consumer boundary repeatedly. Each transition wakes the
	// consumer-count waiters, but must leave the value and closed waiters alone.
	for _ in 0..100 {
		let consumer = producer.consume();
		drop(consumer);
	}
	assert_eq!(value_waker.count(), 0, "consumer churn spuriously woke a value waiter");
	assert_eq!(
		closed_waker.count(),
		0,
		"consumer churn spuriously woke a closed waiter"
	);
	assert!(matches!(value_fut.as_mut().poll(&mut value_cx), Poll::Pending));
	assert!(matches!(closed_fut.as_mut().poll(&mut closed_cx), Poll::Pending));

	// A real value change still wakes the value waiter. `wait` hands back a writable
	// `Mut` on success, so just match `Ok(_)`.
	*producer.write().ok().expect("open") = 99;
	assert!(value_waker.count() >= 1, "value change did not wake the value waiter");
	assert!(matches!(value_fut.as_mut().poll(&mut value_cx), Poll::Ready(Ok(_))));
}

#[test]
fn close_wakes_value_closed_and_consumer() {
	let producer = Producer::new(0u32);
	let _consumer = producer.consume();

	let (value_waker, vw) = counting();
	let mut value_cx = Context::from_waker(&vw);
	let (closed_waker, cw) = counting();
	let mut closed_cx = Context::from_waker(&cw);
	let (unused_waker, uw) = counting();
	let mut unused_cx = Context::from_waker(&uw);

	let mut value_fut = Box::pin(producer.wait(|m| if **m == 99 { Poll::Ready(()) } else { Poll::Pending }));
	let mut closed_fut = Box::pin(producer.closed());
	let mut unused_fut = Box::pin(producer.wanted_changed(true));
	assert!(matches!(value_fut.as_mut().poll(&mut value_cx), Poll::Pending));
	assert!(matches!(closed_fut.as_mut().poll(&mut closed_cx), Poll::Pending));
	assert!(matches!(unused_fut.as_mut().poll(&mut unused_cx), Poll::Pending));

	// Closing resolves all three: value/wanted_changed with `Err`, closed with `()`.
	producer.close().expect("open");
	assert!(value_waker.count() >= 1, "close did not wake the value waiter");
	assert!(closed_waker.count() >= 1, "close did not wake the closed waiter");
	assert!(
		unused_waker.count() >= 1,
		"close did not wake the consumer-count waiter"
	);
	assert!(matches!(value_fut.as_mut().poll(&mut value_cx), Poll::Ready(Err(_))));
	assert!(matches!(closed_fut.as_mut().poll(&mut closed_cx), Poll::Ready(())));
	assert!(matches!(unused_fut.as_mut().poll(&mut unused_cx), Poll::Ready(Err(_))));
}

/// The three states `write_unwanted` distinguishes, since a teardown branches on all
/// of them: commit, keep going, already gone.
#[test]
fn write_unwanted_reports_wanted_closed_and_idle() {
	let producer = Producer::new(0u32);

	let consumer = producer.consume();
	assert!(
		matches!(producer.write_unwanted(), crate::Unwanted::Wanted),
		"a live consumer must decline the write"
	);

	drop(consumer);
	let crate::Unwanted::Idle(mut guard) = producer.write_unwanted() else {
		panic!("the last consumer left, so the write is owed");
	};
	*guard = 1;
	guard.close();

	assert!(
		matches!(producer.write_unwanted(), crate::Unwanted::Closed),
		"a closed channel has nothing left to write"
	);
}

/// A write after close lands, and the channel stays closed: a consumer reads the new value
/// without parking on it.
#[test]
fn write_any_writes_a_closed_channel_and_leaves_it_closed() {
	let producer = Producer::new(0u32);
	let consumer = producer.consume();
	producer.close().expect("open");
	assert!(producer.write().is_err(), "a plain write refuses a closed channel");

	*producer.write_any() = 7;
	assert!(producer.is_closed());
	assert_eq!(*consumer.read(), 7);
	let waiter = crate::Waiter::noop();
	assert!(matches!(
		consumer.poll(&waiter, |value| match **value {
			7 => Poll::Ready(()),
			_ => Poll::Pending,
		}),
		Poll::Ready(Ok(()))
	));
}

/// A weak handle writes a closed channel while another handle keeps it allocated, and nothing
/// once the last one went.
#[test]
fn weak_write_any_writes_a_closed_channel_while_allocated() {
	let producer = Producer::new(0u32);
	let consumer = producer.consume();
	let weak = producer.downgrade();
	drop(producer);
	assert!(consumer.is_closed());

	assert_eq!(weak.write_any(|mut value| *value = 7), Some(()));
	assert!(consumer.is_closed());
	assert_eq!(*consumer.read(), 7);

	drop(consumer);
	assert_eq!(weak.write_any(|mut value| *value = 8), None);
}

/// The deal the guard makes: a consumer minted before it declines the teardown,
/// and one asked for after the teardown committed is never handed out. Single
/// threaded here, so this pins the ordering rather than the race.
#[test]
fn a_consumer_minted_before_the_guard_declines_it() {
	let producer = Producer::new(0u32);
	let passive = producer.passive();

	// The wake a teardown acts on.
	assert!(matches!(producer.write_unwanted(), crate::Unwanted::Idle(_)));

	// Demand returns in the gap between that wake and the commit.
	let consumer = passive.try_consume().expect("the channel is open");
	assert!(matches!(producer.write_unwanted(), crate::Unwanted::Wanted));

	// Once the teardown does commit, the passive handle mints nothing more.
	drop(consumer);
	let crate::Unwanted::Idle(guard) = producer.write_unwanted() else {
		panic!("unwanted again");
	};
	guard.close();
	assert!(passive.try_consume().is_none(), "a closed channel minted a consumer");
}

#[test]
fn passive_consumers_can_read_the_final_value() {
	let producer = Producer::new(7u32);
	let passive = producer.passive();
	let consumer = passive.try_consume().expect("open channel");
	assert_eq!(*consumer.read(), 7);
	drop(consumer);
	producer.close().expect("open channel");

	assert!(passive.try_consume().is_none());
	let consumer = passive.consume();
	assert!(consumer.is_closed());
	assert_eq!(*consumer.read(), 7);
}

#[test]
fn consumer_creation_with_existing_demand_does_not_relock() {
	let (done, result) = std::sync::mpsc::channel();
	let worker = std::thread::spawn(move || {
		let producer = Producer::new(7);
		let consumer = producer.consume();
		let producer_passive = producer.passive();
		let consumer_passive = consumer.passive();
		let guard = producer.read();
		let one = producer.consume();
		let two = producer_passive.consume();
		let three = consumer_passive.consume();
		drop(guard);
		assert_eq!(*one.read(), 7);
		assert_eq!(*two.read(), 7);
		assert_eq!(*three.read(), 7);
		done.send(()).unwrap();
	});
	result
		.recv_timeout(std::time::Duration::from_secs(5))
		.expect("consumer creation reacquired the held lock");
	worker.join().unwrap();
}

/// Unlike `wanted_changed`, a held change counts the consumers still draining a closed
/// channel, and wakes when the last of them leaves.
#[test]
fn held_changed_outlives_the_close() {
	let producer = Producer::new(0u32);
	let passive = producer.passive();
	let consumer = producer.consume();

	let (waker, w) = counting();
	let waiter = crate::Waiter::new(w);
	producer.close().expect("open");
	assert!(
		passive.poll_wanted_changed(&waiter, true).is_ready(),
		"wanted_changed stops at the close"
	);
	assert!(
		passive.poll_held_changed(&waiter, true).is_pending(),
		"a draining consumer holds it"
	);

	drop(consumer);
	assert!(waker.count() >= 1, "the last consumer leaving did not wake it");
	assert_eq!(passive.poll_held_changed(&waiter, true), Poll::Ready(false));
	assert_eq!(passive.poll_held_changed(&waiter, false), Poll::Pending);
}
