use super::*;

/// Smaller shares than [`Budget::new`] takes, so the sums stay readable.
fn budget(total: u64, group: u64, producer: u64) -> Budget {
	let mut ledger = Ledger::default();
	ledger.open(TOTAL, None, total);
	Budget {
		shared: Arc::new(Shared {
			limits: Limits { total, group, producer },
			state: kio::Mutex::new(State {
				ledger,
				next: TOTAL + 1,
				waiting: HashMap::new(),
				groups: HashMap::new(),
			}),
		}),
	}
}

fn poll(claim: &mut Claim) -> Option<Charge> {
	match claim.poll(&kio::Waiter::noop()) {
		Poll::Ready(charge) => Some(charge),
		Poll::Pending => None,
	}
}

#[test]
fn a_share_below_the_minimum_is_refused() {
	let limits = Limits::new(4 * MIN);
	assert!(Budget::new(limits).is_ok());
	for small in [
		Limits::new(MIN - 1),
		limits.with_group(MIN - 1),
		limits.with_producer(MIN - 1),
	] {
		assert!(matches!(Budget::new(small), Err(Error::Budget(share)) if share == MIN - 1));
	}
}

#[test]
fn producers_of_a_group_share_it_by_name() {
	let budget = budget(100, 10, 8);
	let (a, b) = (budget.group("a"), budget.group("b"));
	let (first, second) = (Share::new(Some(&a)), Share::new(Some(&budget.group("a"))));
	let held = first.try_charge(8).unwrap();
	assert!(first.try_charge(1).is_none(), "past the producer's share");
	assert!(second.try_charge(3).is_none(), "past the group's share");
	let rest = second.try_charge(2).unwrap();
	let other = Share::new(Some(&b)).try_charge(8).unwrap();
	assert_eq!(budget.used(), 18);

	// A group lives on in its producers, then starts afresh once they are gone.
	drop((a, first, second));
	assert!(Share::new(Some(&budget.group("a"))).try_charge(1).is_none());
	drop((held, rest, other));
	assert_eq!(budget.used(), 0);
	assert!(Share::new(Some(&budget.group("a"))).try_charge(8).is_some());
	drop(b);
	let state = budget.shared.state.lock();
	assert_eq!((state.groups.len(), state.ledger.levels.len()), (0, 1), "all closed");
}

#[test]
fn room_goes_to_whoever_waited_longest() {
	let budget = budget(10, 10, 10);
	let share = Share::new(Some(&budget.group("a")));
	let held = share.try_charge(6).unwrap();
	let (mut large, mut small) = (share.claim(8), share.claim(1));
	assert!(poll(&mut large).is_none());
	assert!(poll(&mut small).is_none(), "behind the large one");
	assert!(share.try_charge(1).is_none(), "nor past either");

	drop(held);
	let large = poll(&mut large).unwrap();
	let small = poll(&mut small).unwrap();
	assert_eq!((large.bytes(), small.bytes(), budget.used()), (8, 1, 9));
}

#[test]
fn a_full_share_holds_up_no_other() {
	let budget = budget(20, 10, 10);
	let (a, b) = (
		Share::new(Some(&budget.group("a"))),
		Share::new(Some(&budget.group("b"))),
	);
	let held = a.try_charge(10).unwrap();
	let mut waiting = a.claim(10);
	assert!(poll(&mut waiting).is_none());
	assert!(b.try_charge(10).is_some());
	drop((held, waiting));
	assert_eq!(budget.used(), 0);
}

/// A claim dropped while waiting, at any level, or once admitted but never polled, frees its place.
#[test]
fn a_dropped_claim_gives_up_its_place() {
	let budget = budget(10, 10, 10);
	let group = budget.group("a");
	let (a, b) = (Share::new(Some(&group)), Share::new(Some(&group)));
	let held = a.try_charge(6).unwrap();
	// `b` has room of its own, so this one waits at the group.
	let (first, mut second) = (b.claim(5), b.claim(4));
	assert!(poll(&mut second).is_none());
	drop(first);
	let second = poll(&mut second).unwrap();
	assert_eq!(budget.used(), 10);

	let (admitted, mut last) = (b.claim(3), b.claim(10));
	drop(held);
	assert_eq!(budget.used(), 7, "admitted without a poll");
	drop(admitted);
	assert!(poll(&mut last).is_none());
	drop(second);
	assert_eq!(poll(&mut last).unwrap().bytes(), 10);
	assert_eq!(budget.used(), 0);
}

#[test]
fn a_charge_splits_and_joins_without_changing_the_total() {
	let budget = budget(10, 10, 10);
	let share = Share::new(Some(&budget.group("a")));
	let mut held = share.try_charge(4).unwrap();
	assert!(held.try_grow(5));
	assert!(!held.try_grow(2));
	let mut part = held.split(6);
	assert_eq!((held.bytes(), part.bytes(), budget.used()), (3, 6, 9));
	part.shrink_to(2);
	part.shrink_to(5);
	assert_eq!((part.bytes(), budget.used()), (2, 5));
	held.join(part);
	assert_eq!((held.bytes(), budget.used()), (5, 5));
	drop(held);
	assert_eq!(budget.used(), 0);
}

/// No budget still counts what is held, which the recorder checks itself against.
#[test]
fn without_a_budget_everything_is_admitted() {
	let share = Share::new(None);
	let mut held = share.try_charge(1 << 40).unwrap();
	assert!(held.try_grow(1));
	assert_eq!(held.bytes(), (1 << 40) + 1);
	assert_eq!(poll(&mut share.claim(7)).unwrap().bytes(), 7);
}

#[test]
fn replacing_an_admitted_frame_claim_releases_it_before_requesting_room() {
	let budget = budget(10, 10, 10);
	let share = Share::new(Some(&budget.group("a")));
	let mut slot = Some(share.claim(6));
	assert_eq!(budget.used(), 6);
	Claim::for_frame(&mut slot, 6, |_| panic!("lost our place"));
	let claim = Claim::for_frame(&mut slot, 8, |bytes| {
		assert_eq!(budget.used(), 0, "still holding the first reservation");
		share.claim(bytes)
	});
	assert_eq!(poll(claim).unwrap().bytes(), 8);
	assert_eq!(budget.used(), 0);
}
