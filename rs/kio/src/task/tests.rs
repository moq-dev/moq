use super::*;
use std::sync::{Mutex, atomic::AtomicUsize};

/// A task counting its polls, finishing when its gate opens. A factory
/// returning `impl FnMut` mints one closure type, so every task from it
/// shares a set without boxing.
fn gated(gate: crate::Consumer<bool>, polls: Arc<AtomicUsize>) -> impl FnMut(&Waiter) -> Poll<()> {
	move |waiter| {
		polls.fetch_add(1, Ordering::SeqCst);
		match gate.poll(waiter, |open| match **open {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}
}

fn open(gate: &crate::Producer<bool>) {
	let Ok(mut state) = gate.write() else {
		panic!("gate closed")
	};
	*state = true;
}

/// A wake aimed at one task polls only that task.
#[test]
fn a_wake_polls_only_its_task() {
	let mut tasks = Tasks::new();
	let (a_gate, a_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
	tasks.push(gated(a_gate.consume(), a_polls.clone()));
	let (_b_gate, b_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
	tasks.push(gated(_b_gate.consume(), b_polls.clone()));

	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!((a_polls.load(Ordering::SeqCst), b_polls.load(Ordering::SeqCst)), (1, 1));

	// Waking a's gate must re-poll a alone.
	open(&a_gate);
	assert!(tasks.poll(&waiter).is_pending(), "b is still live");
	assert_eq!(a_polls.load(Ordering::SeqCst), 2, "a was woken");
	assert_eq!(b_polls.load(Ordering::SeqCst), 1, "b was not");
}

/// Finished tasks retire, their slots are reused, and an empty set is Ready.
#[test]
fn finished_tasks_retire_and_slots_recycle() {
	let mut tasks = Tasks::new();
	let a_gate = crate::Producer::new(false);
	tasks.push(gated(a_gate.consume(), Arc::new(AtomicUsize::new(0))));
	let b_gate = crate::Producer::new(false);
	tasks.push(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert_eq!(tasks.len(), 2);

	let waiter = Waiter::noop();
	open(&a_gate);
	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(tasks.len(), 1);

	// The freed slot is reused without growing the slab.
	let c_gate = crate::Producer::new(false);
	tasks.push(gated(c_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert_eq!(tasks.children.len(), 2);

	open(&b_gate);
	open(&c_gate);
	assert!(tasks.poll(&waiter).is_ready(), "an empty set is Ready");
	assert!(tasks.is_empty());
}

/// A set that only ever holds one task reserves room for one, and grows past it as usual.
#[test]
fn a_single_task_reserves_one_slot() {
	let mut tasks = Tasks::new();
	let gate = crate::Producer::new(false);
	tasks.push(gated(gate.consume(), Arc::new(AtomicUsize::new(0))));
	// `Vec` would otherwise round a first push up to four.
	assert!(tasks.children.capacity() < 4);
	assert!(tasks.wakers.capacity() < 4);
	assert!(tasks.chunks.capacity() < 4);

	tasks.push(gated(gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert!(tasks.children.capacity() >= 2);
	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());
	open(&gate);
	assert!(tasks.poll(&waiter).is_ready());
}

/// A removed task is gone at once, and its key never names the task that
/// reuses its slot.
#[test]
fn removed_tasks_free_their_slot_and_key() {
	let mut tasks = Tasks::new();
	let (a_gate, a_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
	let a = tasks.insert(gated(a_gate.consume(), a_polls.clone()));
	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());

	assert!(tasks.remove(a).is_some());
	assert!(tasks.is_empty());
	// Its pending wake is dropped with it.
	open(&a_gate);
	assert!(tasks.poll(&waiter).is_ready());
	assert_eq!(a_polls.load(Ordering::SeqCst), 1);

	let b_gate = crate::Producer::new(false);
	let b = tasks.insert(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert_eq!(tasks.children.len(), 1, "b reuses a's slot");
	assert!(tasks.remove(a).is_none(), "a stale key names nothing");
	assert!(tasks.remove(b).is_some());
	assert!(tasks.remove(b).is_none());
}

/// `poll_each` hands back each task that resolves, with its output.
#[test]
fn poll_each_hands_back_outputs() {
	/// Resolves to ten times its id once the gate opens.
	struct Tagged {
		id: usize,
		gate: crate::Consumer<bool>,
	}
	impl Task for Tagged {
		type Output = usize;

		fn poll(&mut self, waiter: &Waiter) -> Poll<usize> {
			match self.gate.poll(waiter, |open| match **open {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(_) => Poll::Ready(self.id * 10),
				Poll::Pending => Poll::Pending,
			}
		}
	}

	let mut tasks = Tasks::new();
	let gate = crate::Producer::new(false);
	for id in 0..3 {
		tasks.push(Tagged {
			id,
			gate: gate.consume(),
		});
	}

	let waiter = Waiter::noop();
	let mut done = Vec::new();
	assert!(
		tasks
			.poll_each(&waiter, |task, out| done.push((task.id, out)))
			.is_pending()
	);
	assert!(done.is_empty());

	open(&gate);
	assert!(
		tasks
			.poll_each(&waiter, |task, out| done.push((task.id, out)))
			.is_ready()
	);
	done.sort();
	assert_eq!(done, [(0, 0), (1, 10), (2, 20)]);
}

/// A boxed set mixes shapes: a plain closure and an adapted future.
#[test]
fn boxed_tasks_mix_closures_and_futures() {
	type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

	let ran = Arc::new(AtomicUsize::new(0));
	let mut tasks: Tasks<Boxed> = Tasks::new();

	let counted = ran.clone();
	tasks.push(Box::new(move |_waiter| {
		counted.fetch_add(1, Ordering::SeqCst);
		Poll::Ready(())
	}));

	let counted = ran.clone();
	let mut fut = Box::pin(async move {
		counted.fetch_add(1, Ordering::SeqCst);
	});
	tasks.push(Box::new(move |waiter: &Waiter| waiter.poll_future(fut.as_mut())));

	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_ready());
	assert_eq!(ran.load(Ordering::SeqCst), 2);
}

/// The owner is woken by a task wake and by a push, so neither is lost when
/// it happens between polls. A burst of edges before the next poll coalesces
/// into one nudge; the outstanding nudge covers them all.
#[test]
fn task_wakes_and_pushes_reach_the_owner() {
	struct Flag(AtomicBool);
	impl Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let mut tasks = Tasks::new();
	let gate = crate::Producer::new(false);
	tasks.push(gated(gate.consume(), Arc::new(AtomicUsize::new(0))));

	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = Waiter::new(Waker::from(flag.clone()));
	assert!(tasks.poll(&waiter).is_pending());

	open(&gate);
	assert!(flag.0.swap(false, Ordering::SeqCst), "the task wake missed the owner");

	// A second edge before the poll is covered by the outstanding nudge.
	let b_gate = crate::Producer::new(false);
	tasks.push(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert!(!flag.0.load(Ordering::SeqCst), "coalesced into the outstanding nudge");

	// Once the owner polls, the next edge nudges again.
	assert!(tasks.poll(&waiter).is_pending());
	let c_gate = crate::Producer::new(false);
	tasks.push(gated(c_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert!(flag.0.load(Ordering::SeqCst), "the push missed the owner");
}

/// A wake landing mid-pass runs in the NEXT owner poll, wherever the woken
/// slot sits: the snapshot is taken in full before any task runs, so a task
/// in an early slot waking one in a later slot (here, across a word
/// boundary) cannot chain execution into a single pass.
#[test]
fn a_mid_pass_wake_lands_in_the_next_pass() {
	type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

	let mut tasks: Tasks<Boxed> = Tasks::new();

	// Slot 0: when its gate opens, it opens B's gate and finishes.
	let a_gate = crate::Producer::new(false);
	let b_gate = crate::Producer::new(false);
	let a_consumer = a_gate.consume();
	let b_opener = b_gate.clone();
	tasks.push(Box::new(move |waiter: &Waiter| {
		match a_consumer.poll(waiter, |open| match **open {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}) {
			Poll::Ready(_) => {
				if let Ok(mut open) = b_opener.write() {
					*open = true;
				}
				Poll::Ready(())
			}
			Poll::Pending => Poll::Pending,
		}
	}));

	// Fillers so B lands in the next bitset word (slot 64).
	let fillers: Vec<_> = (1..WORD_BITS)
		.map(|_| {
			let gate = crate::Producer::new(false);
			let mut task = gated(gate.consume(), Arc::new(AtomicUsize::new(0)));
			tasks.push(Box::new(move |waiter: &Waiter| task(waiter)));
			gate
		})
		.collect();

	let b_polls = Arc::new(AtomicUsize::new(0));
	let mut b = gated(b_gate.consume(), b_polls.clone());
	tasks.push(Box::new(move |waiter: &Waiter| b(waiter)));

	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(b_polls.load(Ordering::SeqCst), 1, "the initial poll parks B");

	// Fire A: its pass opens B's gate, but B runs next pass, not this one.
	open(&a_gate);
	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(b_polls.load(Ordering::SeqCst), 1, "B's wake lands in the next pass");

	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(b_polls.load(Ordering::SeqCst), 2, "the next pass runs B");
	drop(fillers);
}

/// A pass budget runs a forward wake chain up to the budget in one call and
/// no further: each pass still snapshots before running anything, so the
/// step past the budget lands in the next call and wakes the owner.
#[test]
fn a_pass_budget_bounds_a_wake_chain() {
	type Gates = Vec<crate::Producer<bool>>;
	type Set = Tasks<Box<dyn FnMut(&Waiter) -> Poll<()>>>;

	/// A chain of parked tasks a word apart, each opening the next gate when its
	/// own opens, with the first gate open.
	fn chain(tasks: &mut Set, links: usize) -> (Gates, Vec<Arc<AtomicUsize>>) {
		let gates: Gates = (0..=links).map(|_| crate::Producer::new(false)).collect();
		let mut polls = Vec::new();
		for link in 0..links {
			let consumer = gates[link].consume();
			let next = gates[link + 1].clone();
			let count = Arc::new(AtomicUsize::new(0));
			polls.push(count.clone());
			tasks.push(Box::new(move |waiter: &Waiter| {
				count.fetch_add(1, Ordering::SeqCst);
				match consumer.poll(waiter, |open| match **open {
					true => Poll::Ready(()),
					false => Poll::Pending,
				}) {
					Poll::Ready(_) => {
						open(&next);
						Poll::Ready(())
					}
					Poll::Pending => Poll::Pending,
				}
			}));
			// Fillers so each link sits in a later word than the one before.
			for _ in 1..WORD_BITS {
				tasks.push(Box::new(|_: &Waiter| Poll::Pending));
			}
		}
		assert!(tasks.poll(&Waiter::noop()).is_pending(), "every link parks");
		open(&gates[0]);
		(gates, polls)
	}

	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waiter = Waiter::new(Waker::from(wakes.clone()));
	let budget = NonZeroUsize::new(3).unwrap();

	// Within the budget: the whole chain runs in one call, which then finds
	// nothing left to run.
	let mut tasks = Tasks::new();
	let (_gates, polls) = chain(&mut tasks, 2);
	assert_eq!(tasks.poll_passes(&waiter, budget), 2, "two links, then quiet");
	let counts: Vec<_> = polls.iter().map(|count| count.load(Ordering::SeqCst)).collect();
	assert_eq!(counts, [2, 2], "the woken link ran in the same call");

	// Past it: the fourth link waits for the next call, and the owner is told.
	let mut tasks = Tasks::new();
	let (_gates, polls) = chain(&mut tasks, 4);
	wakes.0.store(0, Ordering::SeqCst);
	assert_eq!(tasks.poll_passes(&waiter, budget), 3, "the budget");
	let counts: Vec<_> = polls.iter().map(|count| count.load(Ordering::SeqCst)).collect();
	assert_eq!(counts, [2, 2, 2, 1], "three steps of the chain, no more");
	assert!(wakes.0.load(Ordering::SeqCst) > 0, "the step left over woke the owner");
	assert_eq!(tasks.poll_passes(&waiter, budget), 1, "the last step, then quiet");
	assert_eq!(polls[3].load(Ordering::SeqCst), 2);
}

/// A task waking itself on every poll runs once per pass, so a budget bounds
/// it rather than letting it spin the call.
#[test]
fn a_self_waking_task_spends_the_budget_and_stops() {
	let mut tasks = Tasks::new();
	let polls = Arc::new(AtomicUsize::new(0));
	let counted = polls.clone();
	tasks.push(move |waiter: &Waiter| {
		counted.fetch_add(1, Ordering::SeqCst);
		waiter.waker().wake_by_ref();
		Poll::Pending
	});

	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waiter = Waiter::new(Waker::from(wakes.clone()));
	let references = Arc::strong_count(&tasks.shared);
	let ran = waiter.batch(|| tasks.poll_passes(&waiter, NonZeroUsize::new(4).unwrap()));
	assert_eq!(ran, 4);
	assert_eq!(polls.load(Ordering::SeqCst), 4, "once per pass");
	assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "one wake for the work left over");
	assert_eq!(Arc::strong_count(&tasks.shared), references, "a batch retained a wake");
}

/// A retired occupant's leftover waker firing into a reused slot costs at
/// most one spurious poll of the new occupant, never a double poll: the
/// slot's single bit coalesces the stale wake with any real one.
#[test]
fn a_stale_wake_costs_at_most_one_spurious_poll() {
	let mut tasks = Tasks::new();

	// The first occupant parks, capturing its slot waker, then finishes.
	let a_gate = crate::Producer::new(false);
	tasks.push(gated(a_gate.consume(), Arc::new(AtomicUsize::new(0))));
	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());
	let stale = tasks.wakers[0].clone();
	open(&a_gate);
	assert!(tasks.poll(&waiter).is_ready(), "the first occupant retired");

	// The slot is reused; the stale waker fires alongside the push.
	let b_gate = crate::Producer::new(false);
	let b_polls = Arc::new(AtomicUsize::new(0));
	tasks.push(gated(b_gate.consume(), b_polls.clone()));
	stale.wake();

	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(b_polls.load(Ordering::SeqCst), 1, "one poll, not two");
}

/// A removed task's leftover waker firing into its reused slot costs the new
/// occupant at most one spurious poll; the occupant keeps its own key and
/// still finishes on its own wake.
#[test]
fn a_removed_tasks_wake_into_a_reused_slot_is_harmless() {
	let mut tasks = Tasks::new();
	let waiter = Waiter::noop();

	// Two occupants park, so each slot's waker was handed out, then are removed.
	let (_a_gate, _c_gate) = (crate::Producer::new(false), crate::Producer::new(false));
	let a = tasks.insert(gated(_a_gate.consume(), Arc::new(AtomicUsize::new(0))));
	let c = tasks.insert(gated(_c_gate.consume(), Arc::new(AtomicUsize::new(0))));
	assert!(tasks.poll(&waiter).is_pending());
	let stale = tasks.wakers.clone();
	assert!(tasks.remove(a).is_some());
	assert!(tasks.remove(c).is_some());

	// Both slots are reused, and the new occupants take their first polls.
	let (b_gate, b_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
	let b = tasks.insert(gated(b_gate.consume(), b_polls.clone()));
	let (_d_gate, d_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
	let d = tasks.insert(gated(_d_gate.consume(), d_polls.clone()));
	assert_eq!(tasks.children.len(), 2, "b and d reuse the removed slots");
	assert!(tasks.poll(&waiter).is_pending());

	// The removed tasks' wakers fire: one spurious poll each, then nothing.
	for waker in &stale {
		waker.wake_by_ref();
	}
	assert!(tasks.poll(&waiter).is_pending());
	assert!(tasks.poll(&waiter).is_pending());
	let polls = |polls: &AtomicUsize| polls.load(Ordering::SeqCst);
	assert_eq!((polls(&b_polls), polls(&d_polls)), (2, 2), "one spurious poll each");

	// Keys still name the live occupants, never the removed ones.
	assert!(tasks.remove(a).is_none());
	assert!(tasks.remove(c).is_none());
	assert!(tasks.remove(d).is_some());

	// b finishes on its own wake and is handed back.
	open(&b_gate);
	let mut finished = 0;
	assert!(tasks.poll_each(&waiter, |_, ()| finished += 1).is_ready());
	assert_eq!((finished, polls(&b_polls)), (1, 3));
	assert!(tasks.remove(b).is_none(), "a finished task's key names nothing");
}

/// Counts the owner's wakes.
struct Wakes(AtomicUsize);

impl Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

/// A task woken by a thread-local's destructor, after the batch scope's own
/// thread-local is gone, still wakes the owner rather than panicking there.
#[test]
fn a_wake_during_thread_teardown_reaches_the_owner() {
	type Set = Tasks<Box<dyn FnMut(&Waiter) -> Poll<()>>>;
	struct Teardown {
		gate: crate::Producer<bool>,
		_tasks: Set,
	}
	impl Drop for Teardown {
		fn drop(&mut self) {
			open(&self.gate);
		}
	}
	std::thread_local! {
		static TEARDOWN: RefCell<Option<Teardown>> = const { RefCell::new(None) };
	}

	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waker = Waker::from(wakes.clone());
	std::thread::spawn(move || {
		// Touched before the batch scope, so destroyed after it: destructors run LIFO.
		TEARDOWN.with(|_| {});
		let gate = crate::Producer::new(false);
		let mut tasks: Set = Tasks::new();
		tasks.push(Box::new(gated(gate.consume(), Arc::new(AtomicUsize::new(0)))));
		let waiter = Waiter::new(waker);
		assert!(waiter.batch(|| tasks.poll(&waiter)).is_pending());
		TEARDOWN.with(|teardown| *teardown.borrow_mut() = Some(Teardown { gate, _tasks: tasks }));
	})
	.join()
	.unwrap();
	assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the teardown wake was lost");
}

/// A task running a batch of its own inside its owner's batch still has its
/// wakes of the owner's set held for the owner: a later pass that takes them
/// leaves the owner unwoken, and one the budget leaves over wakes it on return.
#[test]
fn a_nested_batch_holds_wakes_for_the_outer_batch() {
	type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

	for (budget, b_ran, owner_wakes) in [(2, 1, 0), (1, 0, 1)] {
		let mut tasks: Tasks<Boxed> = Tasks::new();
		let a_gate = crate::Producer::new(false);
		let a_consumer = a_gate.consume();
		let b_gate = crate::Producer::new(false);
		let b_opener = b_gate.clone();
		// When its gate opens, A opens B's from inside a batch of its own, the
		// way a session driver polls its children.
		tasks.push(Box::new(move |waiter: &Waiter| {
			waiter.batch(|| {
				match a_consumer.poll(waiter, |open| match **open {
					true => Poll::Ready(()),
					false => Poll::Pending,
				}) {
					Poll::Ready(_) => {
						open(&b_opener);
						Poll::Ready(())
					}
					Poll::Pending => Poll::Pending,
				}
			})
		}));
		let b_polls = Arc::new(AtomicUsize::new(0));
		tasks.push(Box::new(gated(b_gate.consume(), b_polls.clone())));

		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waiter = Waiter::new(Waker::from(wakes.clone()));
		assert!(tasks.poll(&waiter).is_pending(), "both park");
		open(&a_gate);
		wakes.0.store(0, Ordering::SeqCst);

		let budget = NonZeroUsize::new(budget).unwrap();
		let references = Arc::strong_count(&tasks.shared);
		let ran = waiter.batch(|| tasks.poll_passes(&waiter, budget));
		assert_eq!(Arc::strong_count(&tasks.shared), references, "a batch retained a wake");
		assert_eq!(ran, budget.get());
		assert_eq!(b_polls.load(Ordering::SeqCst), 1 + b_ran, "budget {budget}");
		assert_eq!(wakes.0.load(Ordering::SeqCst), owner_wakes, "budget {budget}");
	}
}

/// An owner whose poll wakes a task in its own set, then polls the set, took that
/// wake in the same pass: the executor must not be asked to poll it again.
#[test]
fn a_wake_from_the_owners_own_poll_is_not_redelivered() {
	let mut tasks = Tasks::new();
	let gate = crate::Producer::new(false);
	let polls = Arc::new(AtomicUsize::new(0));
	tasks.push(gated(gate.consume(), polls.clone()));
	let _parked = crate::Producer::new(false);
	tasks.push(gated(_parked.consume(), Arc::new(AtomicUsize::new(0))));

	let opening = std::cell::Cell::new(false);
	let mut owner = std::pin::pin!(crate::wait(|waiter: &Waiter| {
		waiter.batch(|| {
			if opening.take() {
				open(&gate);
			}
			tasks.poll(waiter)
		})
	}));
	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waker = Waker::from(wakes.clone());
	let mut cx = Context::from_waker(&waker);

	assert!(owner.as_mut().poll(&mut cx).is_pending());
	opening.set(true);
	assert!(owner.as_mut().poll(&mut cx).is_pending());
	assert_eq!(polls.load(Ordering::SeqCst), 2, "the woken task ran in that pass");
	assert_eq!(
		wakes.0.load(Ordering::SeqCst),
		0,
		"the owner was woken for a wake it took"
	);
}

/// The same wake, when the owner's poll returns without polling the set again,
/// still reaches the owner as it returns.
#[test]
fn a_held_wake_lands_when_the_set_is_not_polled() {
	let mut tasks = Tasks::new();
	let gate = crate::Producer::new(false);
	let polls = Arc::new(AtomicUsize::new(0));
	tasks.push(gated(gate.consume(), polls.clone()));

	let mut first = true;
	let mut owner = std::pin::pin!(crate::wait(|waiter: &Waiter| {
		waiter.batch(|| {
			if std::mem::take(&mut first) {
				let _ = tasks.poll(waiter);
				open(&gate);
				return Poll::Pending;
			}
			tasks.poll(waiter)
		})
	}));
	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waker = Waker::from(wakes.clone());
	let mut cx = Context::from_waker(&waker);

	assert!(owner.as_mut().poll(&mut cx).is_pending());
	assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the held wake was lost");
	assert!(owner.as_mut().poll(&mut cx).is_ready());
	assert_eq!(polls.load(Ordering::SeqCst), 2);
}

/// A task is allowed to self-wake before returning Pending. Such a task must
/// be polled once per owner poll, not spun on inside it, or it starves the
/// caller's other arms; the re-queue instead wakes the owner for the next
/// round.
#[test]
fn a_self_waking_task_yields_to_the_owner() {
	struct Flag(AtomicBool);
	impl Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let mut tasks = Tasks::new();
	let polls = Arc::new(AtomicUsize::new(0));
	let counted = polls.clone();
	tasks.push(move |waiter: &Waiter| {
		counted.fetch_add(1, Ordering::SeqCst);
		waiter.waker().wake_by_ref();
		Poll::Pending
	});

	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = Waiter::new(Waker::from(flag.clone()));

	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(polls.load(Ordering::SeqCst), 1, "one poll per owner poll");
	assert!(flag.0.swap(false, Ordering::SeqCst), "the re-queue must wake the owner");

	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(
		polls.load(Ordering::SeqCst),
		2,
		"the next owner poll runs the task again"
	);
}

/// Wake-all resources must not always hand the first chance to the lowest
/// task slot. Rotating the leading task lets every contender make progress.
#[test]
fn self_waking_tasks_rotate_the_leading_slot() {
	fn task(id: usize, order: Arc<Mutex<Vec<usize>>>) -> impl FnMut(&Waiter) -> Poll<()> {
		move |waiter| {
			order.lock().unwrap().push(id);
			waiter.waker().wake_by_ref();
			Poll::Pending
		}
	}

	let order = Arc::new(Mutex::new(Vec::new()));
	let mut tasks = Tasks::new();
	for id in 0..3 {
		tasks.push(task(id, order.clone()));
	}

	let waiter = Waiter::noop();
	for _ in 0..3 {
		assert!(tasks.poll(&waiter).is_pending());
	}
	assert_eq!(*order.lock().unwrap(), [0, 1, 2, 1, 2, 0, 2, 0, 1]);
}

/// Past 64 chunks a bit of the top index word stands for every 64th chunk:
/// each woken task still runs exactly once, in rotated slot order, and a
/// chunk sharing a woken chunk's bit is not polled for it.
#[test]
#[cfg_attr(miri, ignore = "65 chunks of tasks take too long to interpret")]
fn wakes_past_64_chunks_run_in_slot_order() {
	fn task(id: usize, order: Arc<Mutex<Vec<usize>>>) -> impl FnMut(&Waiter) -> Poll<()> {
		move |_| {
			order.lock().unwrap().push(id);
			Poll::Pending
		}
	}

	let order = Arc::new(Mutex::new(Vec::new()));
	let mut tasks = Tasks::new();
	let slots = 66 * CHUNK_SLOTS;
	for id in 0..slots {
		tasks.push(task(id, order.clone()));
	}
	let waiter = Waiter::noop();
	assert!(tasks.poll(&waiter).is_pending());
	assert_eq!(order.lock().unwrap().len(), slots, "every new task ran once");
	order.lock().unwrap().clear();

	// Chunks 1 and 65 share a top bit, as do 0 and 64; chunk 2 has its own.
	let woken = [
		65 * CHUNK_SLOTS + 3,
		CHUNK_SLOTS + 7,
		2 * CHUNK_SLOTS,
		64 * CHUNK_SLOTS,
		5,
	];
	for &slot in &woken {
		tasks.wakers[slot].wake_by_ref();
	}
	assert!(tasks.poll(&waiter).is_pending());
	let mut sorted = woken;
	sorted.sort();
	assert_eq!(
		*order.lock().unwrap(),
		sorted,
		"ascending slot order from the rotation point"
	);
	order.lock().unwrap().clear();

	// The rotation point moved past the first slot run, which now runs last.
	for &slot in &woken {
		tasks.wakers[slot].wake_by_ref();
	}
	assert!(tasks.poll(&waiter).is_pending());
	let mut rotated = sorted[1..].to_vec();
	rotated.push(sorted[0]);
	assert_eq!(*order.lock().unwrap(), rotated);

	order.lock().unwrap().clear();
	assert!(tasks.poll(&waiter).is_pending());
	assert!(order.lock().unwrap().is_empty(), "nothing was woken");
}

/// Wakes from other threads racing the owner's polls are never lost: every
/// task woken after its last poll runs again.
#[test]
fn concurrent_wakes_are_never_lost() {
	const TASKS: usize = 3 * CHUNK_SLOTS;
	const THREADS: usize = 4;
	const ROUNDS: usize = if cfg!(miri) { 16 } else { 2_000 };

	// Each task records the highest wake count it has observed.
	let counts: Arc<Vec<AtomicUsize>> = Arc::new((0..TASKS).map(|_| AtomicUsize::new(0)).collect());
	let seen: Arc<Vec<AtomicUsize>> = Arc::new((0..TASKS).map(|_| AtomicUsize::new(0)).collect());
	let mut tasks = Tasks::new();
	for id in 0..TASKS {
		let (counts, seen) = (counts.clone(), seen.clone());
		tasks.push(move |_: &Waiter| {
			seen[id].store(counts[id].load(Ordering::SeqCst), Ordering::SeqCst);
			Poll::Pending
		});
	}

	let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
	let waiter = Waiter::new(Waker::from(wakes.clone()));
	assert!(tasks.poll(&waiter).is_pending());
	let wakers: Arc<Vec<Waker>> = Arc::new(tasks.wakers.clone());

	let threads: Vec<_> = (0..THREADS)
		.map(|thread| {
			let (counts, wakers) = (counts.clone(), wakers.clone());
			std::thread::spawn(move || {
				// Spread each thread's wakes over every word and chunk.
				let mut slot = thread * 997;
				for _ in 0..ROUNDS {
					for _ in 0..8 {
						slot = (slot + 4099) % TASKS;
						counts[slot].fetch_add(1, Ordering::SeqCst);
						wakers[slot].wake_by_ref();
					}
				}
			})
		})
		.collect();
	// Poll while the wakers run: a wake that marks a word or chunk the
	// running poll already passed must stay indexed for a later one.
	while !threads.iter().all(|thread| thread.is_finished()) {
		assert!(tasks.poll(&waiter).is_pending());
	}
	for thread in threads {
		thread.join().unwrap();
	}
	assert!(wakes.0.load(Ordering::SeqCst) > 0, "no wake reached the owner");

	// Every wake is in; one more poll must run each task woken since its last.
	assert!(tasks.poll(&waiter).is_pending());
	for id in 0..TASKS {
		assert_eq!(
			seen[id].load(Ordering::SeqCst),
			counts[id].load(Ordering::SeqCst),
			"task {id} lost a wake"
		);
	}
}

/// Drive a set to completion as a future. Generic on purpose: the two tests
/// below hand this same code to `tokio::spawn` (which demands `Send`) and to
/// `spawn_local` with `!Send` tasks. Send-ness is inferred from the task
/// type, never demanded by kio; if either test stops compiling, we failed.
async fn drive<T: FnMut(&Waiter) -> Poll<()> + Unpin>(mut tasks: Tasks<T>) {
	crate::wait(move |waiter| tasks.poll(waiter)).await
}

/// `Send` tasks make a `Send` set: `tokio::spawn` accepts it.
#[tokio::test]
async fn send_tasks_drive_on_spawn() {
	let done = Arc::new(AtomicUsize::new(0));

	let mut tasks = Tasks::new();
	let counted = done.clone();
	tasks.push(move |_: &Waiter| {
		counted.fetch_add(1, Ordering::SeqCst);
		Poll::Ready(())
	});

	tokio::spawn(drive(tasks)).await.unwrap();
	assert_eq!(done.load(Ordering::SeqCst), 1);
}

/// `!Send` tasks (an `Rc` capture) make a `!Send` set: `spawn_local` drives
/// the exact same code.
#[tokio::test]
async fn local_tasks_drive_on_spawn_local() {
	use std::{cell::Cell, rc::Rc};

	let local = tokio::task::LocalSet::new();
	local
		.run_until(async {
			let done = Rc::new(Cell::new(0));

			let mut tasks = Tasks::new();
			let counted = done.clone();
			tasks.push(move |_: &Waiter| {
				counted.set(counted.get() + 1);
				Poll::Ready(())
			});

			tokio::task::spawn_local(drive(tasks)).await.unwrap();
			assert_eq!(done.get(), 1);
		})
		.await;
}
