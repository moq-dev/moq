use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::clock::Manual;

/// Counts wakes.
struct Wakes {
	count: AtomicUsize,
}

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.count.fetch_add(1, Ordering::SeqCst);
	}
}

fn counter() -> (Arc<Wakes>, crate::Waiter) {
	let wakes = Arc::new(Wakes {
		count: AtomicUsize::new(0),
	});
	let waiter = crate::Waiter::new(std::task::Waker::from(wakes.clone()));
	(wakes, waiter)
}

#[test]
fn fires_only_on_supplied_time() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let at = clock.now().saturating_add(Duration::from_secs(3));
	let mut deadline = Deadline::new(&deadlines);
	deadline.set(Some(at));
	assert_eq!(deadlines.next(), Some(at));
	assert!(deadline.poll(&crate::Waiter::noop()).is_pending());

	clock.advance(Duration::from_secs(3));
	deadlines.advance(clock.now());
	assert!(deadline.poll(&crate::Waiter::noop()).is_ready());
	assert!(
		deadline.poll(&crate::Waiter::noop()).is_ready(),
		"an elapsed deadline stays fused"
	);
	assert_eq!(deadlines.next(), None);
}

#[test]
fn cancellation() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());

	let mut disarmed = Deadline::after(&deadlines, Duration::from_secs(1));
	disarmed.set(None);
	let dropped = Deadline::after(&deadlines, Duration::from_secs(1));
	drop(dropped);
	assert_eq!(deadlines.next(), None, "neither is armed");

	clock.advance(Duration::from_secs(3600));
	deadlines.advance(clock.now());
	assert!(disarmed.poll(&crate::Waiter::noop()).is_pending());

	let mut unrepresentable = Deadline::after(&deadlines, Duration::MAX);
	assert_eq!(unrepresentable.deadline(), None);
	assert!(unrepresentable.poll(&crate::Waiter::noop()).is_pending());
}

#[test]
fn rearming() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let mut deadline = Deadline::after(&deadlines, Duration::from_secs(1));

	deadline.set(Some(clock.now().saturating_add(Duration::from_secs(5))));
	assert_eq!(
		deadlines.next(),
		Some(clock.now().saturating_add(Duration::from_secs(5))),
		"re-armed later"
	);
	clock.advance(Duration::from_secs(1));
	deadlines.advance(clock.now());
	assert!(
		deadline.poll(&crate::Waiter::noop()).is_pending(),
		"the old instant is gone"
	);

	clock.advance(Duration::from_secs(4));
	deadlines.advance(clock.now());
	assert!(deadline.poll(&crate::Waiter::noop()).is_ready());

	deadline.set(Some(clock.now().saturating_add(Duration::from_secs(1))));
	assert!(
		deadline.poll(&crate::Waiter::noop()).is_pending(),
		"an elapsed deadline re-arms"
	);
}

#[test]
fn an_expired_deadline_fires_at_once() {
	let mut clock = Manual::new();
	clock.advance(Duration::from_secs(10));
	let deadlines = Deadlines::new(clock.now());
	let mut deadline = Deadline::new(&deadlines);

	deadline.set(Some(clock.now().saturating_sub(Duration::from_secs(1))));
	assert!(deadline.poll(&crate::Waiter::noop()).is_ready(), "in the past");
	deadline.set(Some(clock.now()));
	assert!(deadline.poll(&crate::Waiter::noop()).is_ready(), "exactly now");
	assert_eq!(deadlines.next(), None, "neither was queued");
}

/// A parked deadline re-armed to an instant already reached wakes its waiter,
/// rather than leaving it parked on the instant it no longer holds.
#[test]
fn rearming_to_a_reached_instant_wakes_the_waiter() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let mut deadline = Deadline::after(&deadlines, Duration::from_secs(5));
	let (wakes, waiter) = counter();
	assert!(deadline.poll(&waiter).is_pending());

	clock.advance(Duration::from_secs(1));
	deadlines.advance(clock.now());
	deadline.set(Some(clock.now()));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1, "the parked waiter was not woken");
	assert!(deadline.poll(&waiter).is_ready());
}

#[test]
fn arming_a_disarmed_deadline_to_a_reached_instant_wakes_the_waiter() {
	let clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let mut deadline = Deadline::new(&deadlines);
	let (wakes, waiter) = counter();
	assert!(deadline.poll(&waiter).is_pending());

	deadline.set(Some(clock.now()));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1, "the parked waiter was not woken");
	assert!(deadline.poll(&waiter).is_ready());
}

#[test]
fn arming_an_unpolled_deadline_to_a_reached_instant_wakes_the_owner() {
	let clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let (wakes, owner) = counter();
	deadlines.advance(clock.now());
	assert_eq!(deadlines.park(&owner), None);

	let mut deadline = Deadline::new(&deadlines);
	deadline.set(Some(clock.now()));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1, "the parked owner was not woken");
}

#[test]
fn equal_deadlines_fire_in_arming_order() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let at = clock.now().saturating_add(Duration::from_secs(1));

	// Created in one order, armed in the other.
	let order = Arc::new(Mutex::new(Vec::new()));
	let mut first = Deadline::new(&deadlines);
	let mut second = Deadline::new(&deadlines);
	second.set(Some(at));
	first.set(Some(at));

	struct Record(Arc<Mutex<Vec<&'static str>>>, &'static str);
	impl std::task::Wake for Record {
		fn wake(self: Arc<Self>) {
			self.0.lock().unwrap().push(self.1);
		}
	}
	// Kept alive: a list holds its waiters weakly.
	let waiter = |name| crate::Waiter::new(std::task::Waker::from(Arc::new(Record(order.clone(), name))));
	let (first_waiter, second_waiter) = (waiter("first"), waiter("second"));
	assert!(first.poll(&first_waiter).is_pending());
	assert!(second.poll(&second_waiter).is_pending());

	clock.advance(Duration::from_secs(1));
	deadlines.advance(clock.now());
	assert_eq!(*order.lock().unwrap(), ["second", "first"]);
}

#[test]
fn advance_wakes_a_parked_waiter() {
	let mut clock = Manual::new();
	let deadlines = Deadlines::new(clock.now());
	let mut deadline = Deadline::after(&deadlines, Duration::from_secs(1));
	let (wakes, waiter) = counter();

	assert!(deadline.poll(&waiter).is_pending());
	clock.advance(Duration::from_secs(1));
	deadlines.advance(clock.now());
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1, "the deadline wake was lost");
	assert!(deadline.poll(&waiter).is_ready());
}

/// A deadline that fires and re-arms inside the owner's poll is that poll's work:
/// neither its wake nor its re-arm asks for another. One armed from outside the
/// poll still wakes the owner.
#[test]
fn a_deadline_costs_the_owner_one_poll() {
	const PERIOD: Duration = Duration::from_secs(1);
	let start = Instant::ZERO;
	let deadlines = Deadlines::new(start);

	// A child that re-arms its deadline every time it fires, like a periodic probe.
	let mut tasks = crate::Tasks::new();
	let mut tick = Deadline::after(&deadlines, PERIOD);
	let ticking = deadlines.clone();
	tasks.push(move |waiter: &crate::Waiter| {
		while tick.poll(waiter).is_ready() {
			tick.set(Some(ticking.now().saturating_add(PERIOD)));
		}
		Poll::Pending
	});

	// `poll(now, waiter)`, minus the protocol.
	let now = std::cell::Cell::new(start);
	let next = std::cell::Cell::new(None);
	let mut owner = std::pin::pin!(crate::wait(|waiter: &crate::Waiter| {
		waiter.batch(|| {
			deadlines.advance(now.get());
			let _ = tasks.poll(waiter);
			next.set(deadlines.park(waiter));
		});
		Poll::<()>::Pending
	}));
	let (wakes, _) = counter();
	let waker = std::task::Waker::from(wakes.clone());
	let mut cx = std::task::Context::from_waker(&waker);

	assert!(owner.as_mut().poll(&mut cx).is_pending());
	for ticks in 1..=3 {
		now.set(start.saturating_add(PERIOD * ticks));
		assert!(owner.as_mut().poll(&mut cx).is_pending());
		assert_eq!(
			next.get(),
			Some(now.get().saturating_add(PERIOD)),
			"the deadline re-armed"
		);
		assert_eq!(wakes.count.load(Ordering::SeqCst), 0, "tick {ticks} woke its own poll");
	}

	let _sooner = Deadline::after(&deadlines, PERIOD / 2);
	assert_eq!(
		wakes.count.load(Ordering::SeqCst),
		1,
		"an earlier deadline armed outside the poll must wake the owner"
	);
}

#[test]
#[should_panic(expected = "time moved backwards")]
fn time_cannot_move_backwards() {
	let deadlines = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(1)));
	deadlines.advance(Instant::ZERO);
}

/// The panic leaves the queue usable, so an armed deadline dropped while
/// unwinding does not panic a second time.
#[test]
fn moving_backwards_leaves_the_queue_unpoisoned() {
	let deadlines = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(1)));
	let deadline = Deadline::after(&deadlines, Duration::from_secs(1));
	let moved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| deadlines.advance(Instant::ZERO)));
	assert!(moved.is_err());
	drop(deadline);
	assert_eq!(deadlines.next(), None);
}

/// An entered queue is the thread's ambient clock: `now` reads the instant it was
/// handed, and the ambient timers arm on it and fire only as it advances.
#[test]
fn an_entered_queue_is_the_ambient_clock() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(10));
	let deadlines = Deadlines::new(start);
	let entered = deadlines.enter();
	assert_eq!(crate::clock::now(), start);

	let mut sleep = std::pin::pin!(crate::clock::sleep(Duration::from_secs(1)));
	assert_eq!(deadlines.next(), Some(start.saturating_add(Duration::from_secs(1))));
	let (wakes, waiter) = counter();
	let waker = waiter.waker().clone();
	let mut cx = Context::from_waker(&waker);
	assert!(sleep.as_mut().poll(&mut cx).is_pending());

	deadlines.advance(start.saturating_add(Duration::from_millis(999)));
	assert_eq!(crate::clock::now(), start.saturating_add(Duration::from_millis(999)));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 0);
	deadlines.advance(start.saturating_add(Duration::from_secs(1)));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1, "the sleep was not woken");
	assert!(sleep.as_mut().poll(&mut cx).is_ready());

	drop(entered);
	assert!(
		crate::clock::now() > start.saturating_add(Duration::from_secs(1)),
		"the host clock is back"
	);
}

/// A sleep that never fires leaves nothing armed for the queue's owner to park on.
#[test]
fn a_never_firing_sleep_arms_nothing() {
	let deadlines = Deadlines::new(Instant::ZERO);
	let _entered = deadlines.enter();
	let mut sleep = crate::clock::sleep(Duration::MAX);
	assert_eq!(deadlines.next(), None);
	sleep.reset(Instant::ZERO.saturating_add(Duration::from_secs(1)));
	assert_eq!(
		deadlines.next(),
		Some(Instant::ZERO.saturating_add(Duration::from_secs(1)))
	);
}

/// A sleep armed behind the earliest deadline leaves the parked owner asleep: it arms
/// its own instant, never the reached `now` it is counted from.
#[test]
fn a_later_sleep_leaves_the_owner_parked() {
	let deadlines = Deadlines::new(Instant::ZERO);
	let _first = Deadline::after(&deadlines, Duration::from_secs(1));
	let (wakes, owner) = counter();
	deadlines.advance(Instant::ZERO);
	assert_eq!(
		deadlines.park(&owner),
		Some(Instant::ZERO.saturating_add(Duration::from_secs(1)))
	);

	let _entered = deadlines.enter();
	let _sleep = crate::clock::sleep(Duration::from_secs(2));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 0, "a later sleep woke the owner");
}

/// Entering nests, and dropping a guard restores the queue entered before it.
#[test]
fn entering_nests() {
	let outer = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(1)));
	let inner = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(2)));
	let _outer = outer.enter();
	{
		let _inner = inner.enter();
		assert_eq!(
			crate::clock::now(),
			Instant::ZERO.saturating_add(Duration::from_secs(2))
		);
	}
	assert_eq!(
		crate::clock::now(),
		Instant::ZERO.saturating_add(Duration::from_secs(1))
	);
	std::thread::spawn(|| {
		assert!(
			crate::clock::now() > Instant::ZERO.saturating_add(Duration::from_secs(2)),
			"other threads keep their own clock"
		)
	})
	.join()
	.unwrap();
}

/// Dropping an outer guard while an inner one is live refuses, rather than let
/// the inner guard's drop bring the outer queue back.
#[test]
#[should_panic(expected = "an Entered guard dropped while a later one is still live")]
fn entered_guards_drop_in_order() {
	let outer = Deadlines::new(Instant::ZERO);
	let inner = Deadlines::new(Instant::ZERO);
	let outer = outer.enter();
	let _inner = inner.enter();
	drop(outer);
}

/// A caught out-of-order drop leaves the clock from before the outer guard,
/// and the retired inner guard's drop does not bring a queue back.
#[test]
fn a_caught_out_of_order_drop_restores_the_clock() {
	let outer = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(1)));
	let inner = Deadlines::new(Instant::ZERO.saturating_add(Duration::from_secs(2)));
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let outer = outer.enter();
		let _inner = inner.enter();
		drop(outer);
	}));
	assert!(result.is_err(), "the out-of-order drop did not panic");
	assert!(super::entered().is_none(), "a dropped queue is still the ambient clock");
	assert!(
		crate::clock::now() > Instant::ZERO.saturating_add(Duration::from_secs(2)),
		"the host clock is back"
	);
}

/// A queue with its own wall time needs no runtime or installed clock: entered, the wall moves
/// with the instants it is handed, the origin stays the starting pair, and a capture reads the
/// queue from anywhere.
#[test]
fn a_queue_keeps_its_own_wall() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(10));
	let deadlines = Deadlines::with_wall(start, Manual::WALL_START);
	let clock = {
		let _entered = deadlines.enter();
		assert_eq!(crate::clock::wall(), Manual::WALL_START);
		deadlines.advance(start.saturating_add(Duration::from_secs(5)));
		assert_eq!(crate::clock::wall(), Manual::WALL_START + Duration::from_secs(5));
		assert_eq!(crate::clock::origin(), (start, Manual::WALL_START), "the origin moved");
		crate::clock::Clock::current()
	};

	deadlines.advance(start.saturating_add(Duration::from_secs(7)));
	std::thread::scope(|scope| {
		scope.spawn(|| {
			assert_eq!(clock.now(), start.saturating_add(Duration::from_secs(7)));
			assert_eq!(clock.wall(), Manual::WALL_START + Duration::from_secs(7));
			assert_eq!(clock.suspended(), Duration::ZERO);
		});
	});
	let _entered = deadlines.enter();
	assert_eq!(crate::clock::Clock::current(), clock);
	assert_ne!(
		{
			let other = Deadlines::with_wall(start, Manual::WALL_START);
			let _other = other.enter();
			crate::clock::Clock::current()
		},
		clock,
		"another queue is another clock"
	);
}

/// A queue's own wall wins over the clock installed on the runtime it is made and entered in,
/// and over a simulator run, so each queue keeps its own timeline.
#[test]
fn a_queue_wall_wins_over_the_ambient_clock() {
	let wall = Manual::WALL_START + Duration::from_secs(3600);
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let installed = Manual::new().install(runtime.handle());
	let _runtime = runtime.enter();
	let deadlines = Deadlines::with_wall(Instant::ZERO, wall);
	{
		let _entered = deadlines.enter();
		assert_eq!(crate::clock::wall(), wall);
		assert_eq!(crate::clock::origin(), (Instant::ZERO, wall));
	}
	assert_eq!(crate::clock::wall(), installed.wall());

	crate::clock::sim::run(async move {
		let _entered = deadlines.enter();
		assert_eq!(crate::clock::wall(), wall);
	});
}

#[test]
fn live_entry_bypasses_other_clocks_and_restores_them() {
	use crate::clock::{self, Clock};
	let outer = Deadlines::with_wall(Instant::ZERO, Manual::WALL_START);
	let _outer = outer.enter();
	let live = LiveDeadlines::new();
	let entered = live.enter();
	let before = clock::runtime::host_now();
	let now = clock::now();
	assert!(before <= now && now <= clock::runtime::host_now());
	let captured = Clock::current();
	{
		let _inner = outer.enter();
		assert_eq!(clock::now(), Instant::ZERO);
		assert!(captured.now() >= now);
	}
	assert!(clock::now() >= now);
	let inner = outer.enter();
	assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(entered))).is_err());
	drop(inner);
	assert_eq!(clock::now(), Instant::ZERO);
	assert_eq!(clock::wall(), Manual::WALL_START);
}

#[test]
fn live_arms_coalesce_until_reparked() {
	use crate::clock::{self, sleep, sleep_until};
	let live = LiveDeadlines::new();
	let _entered = live.enter();
	let (wakes, owner) = counter();
	assert_eq!(live.park(&owner), None);
	let late = sleep(Duration::from_secs(3600));
	let at = late.deadline().saturating_sub(Duration::from_secs(60));
	let mut early = sleep_until(at);
	assert_eq!(live.next(), Some(at));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1);
	assert_eq!(live.park(&owner), Some(at));
	let equal = sleep_until(at);
	let later = sleep(Duration::from_secs(7200));
	drop(equal);
	early.reset(later.deadline());
	assert_eq!(live.next(), Some(late.deadline()));
	drop(late);
	assert_eq!(live.next(), Some(later.deadline()));
	assert_eq!(wakes.count.load(Ordering::SeqCst), 1);
	early.reset(at);
	assert_eq!(wakes.count.load(Ordering::SeqCst), 2);
	drop((early, later));
	let _never = sleep(Duration::MAX);
	assert_eq!(live.park(&owner), None);
	let mut elapsed = sleep_until(clock::now());
	assert_eq!(wakes.count.load(Ordering::SeqCst), 3);
	assert!(
		std::pin::Pin::new(&mut elapsed)
			.poll(&mut Context::from_waker(owner.waker()))
			.is_ready()
	);
	assert_eq!(live.next(), None);
	live.fire();
}

thread_local! {
	static READING: Cell<Instant> = const { Cell::new(Instant::ZERO) };
}

fn mock_live() -> LiveDeadlines {
	LiveDeadlines {
		queue: Deadlines::from_source(Instant::ZERO, Source::Live(|| READING.get())),
	}
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process")]
fn live_fire_drains_only_due_timers() {
	use crate::clock::{now, sleep, sleep_until};
	if !test_env::Env::without(&["KIO_DENY_HOST_TIMERS"]).isolate() {
		return;
	}
	let live = mock_live();
	let _entered = live.enter();
	let mut first = sleep(Duration::from_secs(1));
	let mut second = sleep_until(first.deadline());
	let later = sleep(Duration::from_secs(2));
	let (wakes, waiter) = counter();
	let mut cx = Context::from_waker(waiter.waker());
	for timer in [&mut first, &mut second] {
		assert!(std::pin::Pin::new(timer).poll(&mut cx).is_pending());
	}
	live.fire();
	assert_eq!(wakes.count.load(Ordering::SeqCst), 0);
	READING.set(first.deadline());
	assert_eq!(now(), first.deadline());
	live.fire();
	live.fire();
	assert_eq!(wakes.count.load(Ordering::SeqCst), 2);
	assert_eq!(live.next(), Some(later.deadline()));
	for timer in [&mut first, &mut second] {
		assert!(std::pin::Pin::new(timer).poll(&mut cx).is_ready());
	}
	first.reset(later.deadline());
	drop(later);
	READING.set(first.deadline());
	assert!(std::pin::Pin::new(&mut first).poll(&mut cx).is_ready());
	assert_eq!(live.next(), None);
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process")]
fn live_fire_denies_host_waits() {
	crate::clock::runtime::tests::guard(Some("KIO_DENY_HOST_TIMERS"), || {
		let live = mock_live();
		let _entered = live.enter();
		let sleep = crate::clock::sleep(Duration::from_secs(1));
		READING.set(sleep.deadline());
		live.fire();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process")]
fn live_poll_denies_host_waits_before_fire() {
	crate::clock::runtime::tests::guard(Some("KIO_DENY_HOST_TIMERS"), || {
		let live = mock_live();
		let _entered = live.enter();
		let mut sleep = crate::clock::sleep(Duration::from_secs(1));
		READING.set(sleep.deadline());
		let _ = std::pin::Pin::new(&mut sleep).poll(&mut Context::from_waker(std::task::Waker::noop()));
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process")]
fn live_origin_denies_host_wall_even_in_a_simulation() {
	crate::clock::runtime::tests::guard(Some("KIO_DENY_HOST_WALL"), || {
		crate::clock::sim::run(async {
			let _entered = LiveDeadlines::new().enter();
			let _ = crate::clock::origin();
		});
	});
}
