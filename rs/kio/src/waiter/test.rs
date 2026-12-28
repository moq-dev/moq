use test_env::schedule::{Scenario, Signal};

use super::*;

#[test]
fn poll_future_bridges_a_std_future() {
	let waiter = Waiter::noop();

	// A ready future resolves through the waiter.
	let fut = std::pin::pin!(std::future::ready(7u8));
	assert_eq!(waiter.poll_future(fut), Poll::Ready(7));

	// A never-ready future stays pending.
	let fut = std::pin::pin!(std::future::pending::<u8>());
	assert_eq!(waiter.poll_future(fut), Poll::Pending);

	// A type-erased future works too (the `?Sized` bound).
	let mut boxed: Pin<Box<dyn Future<Output = u8>>> = Box::pin(std::future::ready(9u8));
	assert_eq!(waiter.poll_future(boxed.as_mut()), Poll::Ready(9));
}

// `Waiter` is shared behind `&self` across threads, so the lazily allocated
// `shared` handle must use a thread-safe cell. A `!Sync` waiter silently
// infects `Pending` and `Shared`, and through them every type that holds one.
const fn assert_sync<T: Sync>() {}

const _: () = {
	assert_sync::<Waiter>();
	assert_sync::<crate::Pending<crate::Consumer<u32>>>();
	assert_sync::<crate::Shared<u32>>();
};

/// Three lists sit inside every kio channel's state cell, and every channel pays
/// for that cell whether or not anything ever parks. Growing either is invisible at the call site, so bound
/// them: a diff that has to raise these numbers should say why.
///
/// kio enables `smallvec/union`, which drops the inline array's enum tag, so the
/// list costs the same whatever else is in the build graph.
#[test]
#[cfg(target_pointer_width = "64")]
fn the_list_stays_small() {
	let list = std::mem::size_of::<WaiterList>();
	let state = std::mem::size_of::<crate::channel::Channel<()>>();
	assert!(list <= 56, "WaiterList grew to {list} B");
	// The version counter, the value list's tag mirror (8 B each), and the waiter
	// lists' own mutex keep parking off the value's lock. Measured where a `Mutex` is
	// 8 B; Darwin boxes its pthread mutex behind a 16 B one, once per lock, and a
	// smaller one (2 B on Windows) leaves room.
	let mutexes = 2 * std::mem::size_of::<std::sync::Mutex<()>>().saturating_sub(8);
	// The lock-order checker's construction site, which only debug builds keep.
	let site = std::mem::size_of::<crate::order::Site>();
	// The pointer to the waiters by level is 8 B more on every channel, for the few that have any.
	assert!(state <= 208 + mutexes + site, "Channel<()> grew to {state} B");
}

struct Count(std::sync::atomic::AtomicUsize);
impl std::task::Wake for Count {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

/// Wakes made under a hold go out when the outermost hold drops, never before.
#[test]
fn a_hold_delivers_its_wakes_when_the_outermost_drops() {
	let count = Arc::new(Count(Default::default()));
	let woken = || count.0.load(Ordering::SeqCst);
	let waiter = Waiter::new(Waker::from(count.clone()));
	let mut list = WaiterList::new();

	let outer = hold();
	let inner = hold();
	waiter.register(&mut list);
	list.wake();
	drop(inner);
	assert_eq!(woken(), 0, "an inner hold delivered");
	drop(outer);
	assert_eq!(woken(), 1, "the outermost hold lost the wake");

	waiter.register(&mut list);
	list.wake();
	assert_eq!(woken(), 2, "a wake with no hold open waited");

	// A lone waker's wake waits the same way.
	let outer = hold();
	wake(Waker::from(count.clone()));
	assert_eq!(woken(), 2, "a held lone wake went out");
	drop(outer);
	assert_eq!(woken(), 3, "the hold lost the lone wake");
	wake(Waker::from(count.clone()));
	assert_eq!(woken(), 4, "a lone wake with no hold open waited");
}

#[test]
fn park_survives_a_poll_that_returns_early() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut list = WaiterList::new();

	// A poll body that bails out the moment a nested poll is pending (the `ready!`
	// idiom) never runs any bookkeeping of its own after registering, so retention
	// has to be in place already or the wakeup is lost forever.
	fn poll_step(park: &mut Park, cx: &Context<'_>, list: &mut WaiterList, nested: Poll<u8>) -> Poll<u8> {
		park.poll(cx, |waiter| {
			waiter.register(list);
			let value = std::task::ready!(nested);
			Poll::Ready(value + 1)
		})
	}

	assert!(poll_step(&mut park, &cx, &mut list, Poll::Pending).is_pending());
	assert_eq!(
		list.entries[0].strong_count(),
		1,
		"an early return must leave the registration live"
	);

	// The wakeup still reaches it.
	list.wake();
}

#[test]
fn partial_wakes_retire_registrations_across_many_lists() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut lists: Vec<_> = (0..32).map(|_| WaiterList::new()).collect();
	for _ in 0..100 {
		let waiter = park.prepare(&cx);
		for list in &mut lists {
			waiter.register(list);
		}
		let previous = Arc::downgrade(waiter.shared());
		lists[0].wake();
		park.prepare(&cx);
		assert!(previous.upgrade().is_none(), "partial wake retained old registrations");
		for list in &lists {
			assert!(list.entries.len() <= 2, "abandoned registrations accumulated");
		}
	}
}

#[test]
fn drained_waiter_is_reused() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut list = WaiterList::new();
	let waiter = park.prepare(&cx);
	waiter.register(&mut list);
	let first = waiter.shared().clone();
	list.wake();
	assert!(Arc::ptr_eq(&first, park.prepare(&cx).shared()));
}

#[test]
fn abandoned_waiters_do_not_grow_the_list() {
	let mut list = WaiterList::new();
	for _ in 0..1_000 {
		Waiter::new(Waker::noop().clone()).register(&mut list);
	}
	assert!(list.entries.len() <= 2);
}

#[test]
fn a_list_is_empty_once_its_waiters_drop() {
	let mut list = WaiterList::new();
	assert!(list.is_empty());
	let waiter = Waiter::new(Waker::noop().clone());
	waiter.register(&mut list);
	assert!(!list.is_empty());
	drop(waiter);
	assert!(list.is_empty());
}

/// A peek through a no-op waiter allocates no handle and takes no slot, clone or not.
#[test]
fn a_noop_waiter_registers_nothing() {
	let mut list = WaiterList::new();
	let waiter = Waiter::noop();
	waiter.register(&mut list);
	assert!(waiter.shared.get().is_none(), "a no-op registration allocated a handle");
	waiter.clone().register(&mut list);
	assert!(list.entries.is_empty());
}

/// Tasks parked on one list are retired and re-register in whatever order they
/// wake, while the list itself is never woken (a rarely-changing value many tasks
/// watch). The probe window alone let such a list grow without bound.
#[test]
fn retired_live_waiters_do_not_grow_the_list() {
	const LIVE: usize = 64;
	let mut list = WaiterList::new();
	let mut waiters: Vec<Waiter> = (0..LIVE).map(|_| Waiter::new(Waker::noop().clone())).collect();
	for waiter in &waiters {
		waiter.register(&mut list);
	}

	// Miri takes over twenty minutes for the full run; a thousand rounds still far
	// outnumber the bound.
	let rounds = if cfg!(miri) { 1_000 } else { 100_000 };
	let mut seed = 1u64;
	for _ in 0..rounds {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		let i = (seed >> 33) as usize % LIVE;
		waiters[i] = Waiter::new(Waker::noop().clone());
		waiters[i].register(&mut list);
	}

	let len = list.entries.len();
	assert!(len <= 4 * LIVE, "{len} slots for {LIVE} live waiters");
}

#[test]
fn register_is_idempotent_until_the_list_drains() {
	let mut list = WaiterList::new();
	let waiter = Waiter::new(Waker::noop().clone());
	waiter.register(&mut list);
	waiter.register(&mut list);
	assert_eq!(list.entries.len(), 1, "a waiter the list holds must not stack");

	list.wake();
	waiter.register(&mut list);
	assert_eq!(list.entries.len(), 1, "a drained waiter must register again");
}

/// Entries on `list` that wake `waiter`.
fn held(waiter: &Waiter, list: &WaiterList) -> usize {
	let shared = Arc::as_ptr(waiter.shared());
	list.entries.iter().filter(|entry| entry.as_ptr() == shared).count()
}

/// A standalone waiter past its records is still on each list at most once, whichever
/// lists it recorded and however many it has seen.
#[test]
fn a_waiter_past_its_records_registers_once_per_list() {
	let waiter = Waiter::new(Waker::noop().clone());
	let mut lists: Vec<_> = (0..4 * PARKED).map(|_| WaiterList::new()).collect();
	for round in 0..3 {
		for _ in 0..3 {
			for list in &mut lists {
				waiter.register(list);
			}
		}
		for list in &lists {
			assert_eq!(held(&waiter, list), 1, "round {round}");
		}
		for list in lists.iter_mut().step_by(3) {
			list.wake();
		}
	}
}

/// One task waiting on two values with a waiter that has already seen many lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Worn {
	/// Park on this many lists that then go away, before the first poll.
	Wear(usize),
	/// Write a value and wake its list.
	Write(usize),
	/// Write a value, wake its list, and put a new list in its place.
	Swap(usize),
	/// The woken task registers on both lists, twice, then reads both values.
	Poll,
}

/// Writes to each value.
const WRITES: usize = if cfg!(miri) { 1 } else { 2 };

impl Scenario for Worn {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		use Worn::*;
		let (task, waker) = Signal::new();
		let waiter = Waiter::new(waker);
		let other = Waiter::new(Waker::noop().clone());
		let mut lists = [WaiterList::new(), WaiterList::new()];
		let mut values = [0; 2];
		let mut seen = [0; 2];
		let mut started = false;
		for &step in trace {
			match step {
				Wear(count) => {
					for _ in 0..count {
						waiter.register(&mut WaiterList::new());
					}
				}
				Write(i) | Swap(i) => {
					let parked = held(&waiter, &lists[i]) > 0;
					values[i] += 1;
					let mut list = match step {
						Swap(_) => std::mem::take(&mut lists[i]),
						_ => lists[i].take(),
					};
					list.wake();
					let woken = task.take();
					assert!(woken || !parked, "a parked task missed a wake");
					if woken {
						waiter.waker().wake_by_ref();
					}
				}
				Poll => {
					assert_eq!(task.take(), started, "polled without a wake");
					started = true;
					for list in &mut lists {
						other.register(list);
						waiter.register(list);
						waiter.register(list);
						assert_eq!(held(&waiter, list), 1);
					}
					seen = values;
				}
			}
		}
		if trace.is_empty() {
			// Every record free, one left, none left, and every list presumed seen before.
			enabled.extend([0, PARKED - 1, PARKED, PARKED + 32].map(Wear));
			return false;
		}
		for (i, &value) in values.iter().enumerate() {
			if value < WRITES {
				enabled.extend([Write(i), Swap(i)]);
			}
		}
		if !started || task.take() {
			enabled.push(Poll);
		}
		seen == [WRITES; 2]
	}
}

#[test]
fn a_worn_waiter_misses_no_wake() {
	use Worn::*;
	let mut path = vec![Wear(PARKED), Poll];
	for _ in 0..WRITES {
		path.extend([Swap(0), Write(1), Poll]);
	}
	Worn::check(&path, &[]);
}

/// Threads registering one waiter on lists of their own never cost each other an entry
/// or a wake, as the records they share run out.
#[test]
fn threads_share_a_waiter_past_its_records() {
	struct Tally(AtomicU64);
	impl std::task::Wake for Tally {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::Relaxed);
		}
	}

	const THREADS: usize = 3;
	const ROUNDS: usize = if cfg!(miri) { 8 } else { 200 };
	let tally = Arc::new(Tally(AtomicU64::new(0)));
	let waiter = Waiter::new(Waker::from(tally.clone()));
	std::thread::scope(|scope| {
		for _ in 0..THREADS {
			scope.spawn(|| {
				let mut kept = WaiterList::new();
				for round in 0..ROUNDS {
					let mut fresh = WaiterList::new();
					for list in [&mut kept, &mut fresh] {
						waiter.register(list);
						waiter.register(list);
						assert_eq!(held(&waiter, list), 1);
					}
					fresh.wake();
					// Mostly left parked, for the other threads to take its record.
					if round % 4 == 3 {
						kept.wake();
					}
				}
			});
		}
	});
	assert_eq!(
		tally.0.load(Ordering::Relaxed),
		(THREADS * (ROUNDS + ROUNDS / 4)) as u64
	);
}

/// A task parks on a few lists, one of them wakes it, and the rest stay quiet.
/// Retiring the waiter there would cost an `Arc` per poll.
#[test]
fn partial_wakes_reuse_the_waiter() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut lists: Vec<_> = (0..PARKED).map(|_| WaiterList::new()).collect();
	let first = park.prepare(&cx).shared().clone();
	for round in 0..100 {
		let waiter = park.prepare(&cx);
		assert!(Arc::ptr_eq(&first, waiter.shared()), "retired a recorded waiter");
		for list in &mut lists {
			waiter.register(list);
		}
		lists[round % PARKED].wake();
	}
	for list in &lists {
		assert!(list.entries.len() <= 1, "re-registration stacked a duplicate");
	}
}

/// A park that lost count of its lists is kept once every list let go, and starts
/// its records over, so the lists it parks on next stay idempotent.
#[test]
fn an_overflowed_park_starts_over_once_its_lists_let_go() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let first = park.prepare(&cx).shared().clone();
	{
		let waiter = park.prepare(&cx);
		let mut lists: Vec<_> = (0..=PARKED).map(|_| WaiterList::new()).collect();
		for list in &mut lists {
			waiter.register(list);
		}
	}

	let waiter = park.prepare(&cx);
	assert!(Arc::ptr_eq(&first, waiter.shared()), "retired a waiter no list holds");
	let mut lists: Vec<_> = (0..PARKED).map(|_| WaiterList::new()).collect();
	for _ in 0..3 {
		for list in &mut lists {
			waiter.register(list);
		}
	}
	for list in &lists {
		assert_eq!(list.entries.len(), 1, "a stale record stacked a duplicate");
	}
}

/// The tag moves with the list, so a list that moved still recognizes its waiter.
#[test]
fn a_moved_list_still_holds_its_waiter() {
	let waiter = Waiter::new(Waker::noop().clone());
	let mut list = WaiterList::new();
	waiter.register(&mut list);

	let mut moved = std::mem::take(&mut list);
	waiter.register(&mut moved);
	assert_eq!(moved.entries.len(), 1);

	// The emptied original is a different list now.
	waiter.register(&mut list);
	assert_eq!(list.entries.len(), 1);
}

/// A `take` snapshot has no serial, and waking it must not invent one: every
/// snapshot would share it, and a reused one would skip a real registration.
#[test]
fn a_woken_snapshot_draws_a_fresh_serial() {
	let waiter = Waiter::new(Waker::noop().clone());
	let mut snapshots = [WaiterList::new(), WaiterList::new()].map(|mut list| {
		Waiter::new(Waker::noop().clone()).register(&mut list);
		let mut snapshot = list.take();
		snapshot.wake();
		snapshot
	});
	for snapshot in &mut snapshots {
		waiter.register(snapshot);
		assert_eq!(snapshot.entries.len(), 1, "a snapshot skipped a real registration");
	}
}

/// A tag must never repeat, or a stale record would skip a registration the list
/// no longer holds and the wakeup would be lost.
#[test]
fn a_wrapped_round_takes_a_fresh_serial() {
	let stale = Waiter::new(Waker::noop().clone());
	let mut list = WaiterList::new();
	stale.register(&mut list);
	list.wake();

	// Skip ahead to the last round, then drain once more.
	list.tag |= (1 << ROUND_BITS) - 1;
	let other = Waiter::new(Waker::noop().clone());
	other.register(&mut list);
	list.wake();

	stale.register(&mut list);
	assert_eq!(list.entries.len(), 1, "a wrapped round matched a stale record");
}

#[test]
fn park_retires_a_waiter_for_another_task() {
	struct Nop;
	// Not `Waker::noop()`, which clippy suggests: that is a singleton, so the two
	// wakers below would name the same task and the assertion would pass without
	// testing anything. What this needs is two wakers that do nothing and differ.
	#[expect(clippy::manual_noop_waker, reason = "the two wakers must not be identical")]
	impl std::task::Wake for Nop {
		fn wake(self: Arc<Self>) {}
	}

	let waker_a = Waker::from(Arc::new(Nop));
	let waker_b = Waker::from(Arc::new(Nop));
	let mut park = Park::default();

	let first = park.prepare(&Context::from_waker(&waker_a)).shared().clone();

	// A different task must not inherit the parked waiter, or its wakeup goes to
	// whoever polled last.
	let waiter = park.prepare(&Context::from_waker(&waker_b));
	assert!(
		!Arc::ptr_eq(&first, waiter.shared()),
		"a waiter for another task was reused"
	);
}

#[test]
fn park_new_starts_holding() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut list = WaiterList::new();

	let waiter = Waiter::new(cx.waker().clone());
	waiter.register(&mut list);
	let mut park = Park::new(waiter);
	assert_eq!(list.entries[0].strong_count(), 1, "a constructed park must hold");

	// A wakeup drains the entry, so the next poll picks that same waiter back up
	// rather than allocating another.
	let shared = park.0.as_ref().unwrap().shared().clone();
	list.wake();
	assert!(
		Arc::ptr_eq(&shared, park.prepare(&cx).shared()),
		"the constructed waiter was not reused"
	);
}

#[test]
fn park_clone_is_idle() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	park.prepare(&cx);
	assert!(park.0.is_some());

	// An in-progress registration belongs to the original handle.
	assert!(park.clone().0.is_none(), "a cloned park must start idle");
}

#[test]
fn waiter_clone_shares_identity() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut list = WaiterList::new();

	let waiter = Waiter::new(cx.waker().clone());
	let clone = waiter.clone();
	assert!(Arc::ptr_eq(waiter.shared(), clone.shared()));

	// A registration made through the clone belongs to the shared identity, so
	// dropping the clone alone must not kill it.
	clone.register(&mut list);
	drop(clone);
	assert_eq!(list.entries[0].strong_count(), 1, "the original must keep it live");

	drop(waiter);
	assert_eq!(list.entries[0].strong_count(), 0, "the last handle must release it");
}

#[test]
fn wait_output_need_not_be_unpin() {
	struct NotUnpin(std::marker::PhantomPinned);

	let mut fut = std::pin::pin!(crate::wait(|_| Poll::Ready(NotUnpin(std::marker::PhantomPinned))));
	let mut cx = Context::from_waker(Waker::noop());
	assert!(fut.as_mut().poll(&mut cx).is_ready());
}

#[test]
fn pending_reuses_registration() {
	let waker = Waker::noop().clone();
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut list = WaiterList::new();
	let mut poll = |list: &mut WaiterList| {
		park.poll(&cx, |waiter| {
			waiter.register(list);
			Poll::<()>::Pending
		})
	};
	assert!(poll(&mut list).is_pending());
	let first = list.entries[0].clone();
	assert!(poll(&mut list).is_pending());
	assert!(first.upgrade().is_some());
	assert_eq!(list.entries.len(), 1);
}

#[test]
fn ready_releases_registration() {
	let count = Arc::new(Count(Default::default()));
	let waker = Waker::from(count.clone());
	let cx = Context::from_waker(&waker);
	let mut park = Park::default();
	let mut list = WaiterList::new();
	assert!(
		park.poll(&cx, |waiter| {
			waiter.register(&mut list);
			Poll::<()>::Pending
		})
		.is_pending()
	);
	assert!(!list.is_empty());
	assert_eq!(park.poll(&cx, |_| Poll::Ready(42)), Poll::Ready(42));
	assert!(list.is_empty());
	drop(waker);
	assert_eq!(Arc::strong_count(&count), 1);
}
