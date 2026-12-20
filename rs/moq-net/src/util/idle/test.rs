use super::*;

/// A parked read stays parked until a list it parked on wakes it, a read for another
/// task parks anew, and a disarmed one walks again.
#[test]
fn a_read_stays_parked_until_woken_or_disarmed() {
	let task = kio::Waiter::noop();
	let mut slot: Option<Box<Idle>> = None;
	assert!(!Idle::parked(&slot, (), &task), "nothing parked yet");

	let mut list = kio::WaiterList::new();
	let mut idle = Idle::start(&mut slot, &task);
	idle.with_waiter(|waiter| waiter.register(&mut list));
	idle.finish(&mut slot, (), true);
	assert!(Idle::parked(&slot, (), &task));

	list.wake();
	assert!(!Idle::parked(&slot, (), &task), "a wake reopens the read");

	let mut idle = Idle::start(&mut slot, &task);
	idle.with_waiter(|waiter| waiter.register(&mut list));
	idle.finish(&mut slot, (), true);
	assert!(Idle::parked(&slot, (), &task));
	Idle::disarm(&mut slot);
	assert!(!Idle::parked(&slot, (), &task), "a disarm reopens the read");

	let idle = Idle::start(&mut slot, &task);
	idle.finish(&mut slot, (), false);
	assert!(
		!Idle::parked(&slot, (), &task),
		"a read that got something is not parked"
	);

	let other = kio::Waiter::new(Waker::from(Arc::new(Woken {
		woken: AtomicBool::new(false),
		task: Waker::noop().clone(),
	})));
	let idle = Idle::start(&mut slot, &task);
	idle.finish(&mut slot, (), true);
	assert!(!Idle::parked(&slot, (), &other), "another task reads anew");
}

/// A reopen reaches the gate the read nests in, which parked on this one and would
/// otherwise answer `Pending` again without reading through it. A disarm does not.
#[test]
fn a_reopen_reaches_the_gates_the_read_nests_in() {
	for reopen in [false, true] {
		let task = Arc::new(Woken {
			woken: AtomicBool::new(false),
			task: Waker::noop().clone(),
		});
		let waiter = kio::Waiter::new(Waker::from(task.clone()));
		let mut outer_slot: Option<Box<Idle>> = None;
		let mut inner_slot: Option<Box<Idle>> = None;

		// The outer read parks through the inner one, as an ordered read parks on its cursor.
		let mut outer = Idle::start(&mut outer_slot, &waiter);
		outer.with_waiter(|waiter| {
			let inner = Idle::start(&mut inner_slot, waiter);
			inner.finish(&mut inner_slot, (), true);
		});
		outer.finish(&mut outer_slot, (), true);
		assert!(Idle::parked(&outer_slot, (), &waiter));

		match reopen {
			true => Idle::reopen(&mut inner_slot),
			false => Idle::disarm(&mut inner_slot),
		}
		assert!(!Idle::parked(&inner_slot, (), &kio::Waiter::noop()));
		assert_eq!(
			Idle::parked(&outer_slot, (), &waiter),
			!reopen,
			"reopen {reopen}: the outer gate reads through"
		);
		assert_eq!(
			task.woken.load(Ordering::Acquire),
			reopen,
			"reopen {reopen}: the task wakes"
		);
	}
}

/// A gate keyed by read answers only for the read that parked.
#[test]
fn a_parked_read_says_nothing_about_another() {
	let task = kio::Waiter::noop();
	let mut slot = None;
	let idle = Idle::start(&mut slot, &task);
	idle.finish(&mut slot, 1u8, true);
	assert!(Idle::parked(&slot, 1, &task));
	assert!(!Idle::parked(&slot, 2, &task), "another read walks");
}

/// The waiter reads park on is kept across reads, but retired once it parked on more
/// lists than it records, so re-parking cannot stack entries those lists never collect.
#[test]
fn a_waiter_parked_past_its_records_is_retired() {
	let task = kio::Waiter::noop();
	let mut slot: Option<Box<Idle>> = None;
	for (lists, retired) in [(1, false), (17, true)] {
		let mut idle = Idle::start(&mut slot, &task);
		let mut parked: Vec<_> = (0..lists).map(|_| kio::WaiterList::new()).collect();
		idle.with_waiter(|waiter| {
			for list in &mut parked {
				waiter.register(list);
			}
		});
		idle.finish(&mut slot, (), true);
		assert!(Idle::parked(&slot, (), &task));

		let mut idle = Idle::start(&mut slot, &task);
		idle.with_waiter(|_| ());
		assert_eq!(parked.iter().all(kio::WaiterList::is_empty), retired);
		idle.finish(&mut slot, (), false);
	}
}
