use super::{super::Tail, *};
use crate::{clock::Instant, ledger::MAX_RUNS};

fn is_cut(share: &Share) -> bool {
	share.poll_cut(&kio::Waiter::noop()).is_ready()
}

/// Account for `count` groups from `from`, each leaving a gap below the next.
fn gaps(tail: &mut Tail, from: u64, count: u64) {
	for i in 0..count {
		let key = from + 2 * i;
		tail.account(key..key + 1, Instant::ZERO);
	}
}

#[test]
fn only_the_costliest_subscription_of_the_session_is_cut() {
	let (budget, other) = (Budget::new(100), Budget::new(100));
	let [cheap, costly, elsewhere] = [budget.open(), budget.open(), other.open()];
	let [mut a, mut b, mut c] = [&cheap, &costly, &elsewhere].map(Tail::shared);
	gaps(&mut c, 0, 101);
	gaps(&mut b, 0, 61);
	gaps(&mut a, 0, 41);
	assert_eq!(budget.runs(), 100);
	assert!(!is_cut(&cheap) && !is_cut(&costly), "within the cap");

	gaps(&mut a, 1000, 1);
	assert!(is_cut(&costly) && !is_cut(&cheap));
	assert_eq!(budget.runs(), 41);

	// It counts nothing while it winds down, so it never cuts another.
	gaps(&mut b, 1000, 200);
	assert_eq!(budget.runs(), 41);
	drop((a, b));
	assert_eq!(budget.runs(), 0);
	assert!(!is_cut(&cheap) && !is_cut(&elsewhere));
	assert_eq!(other.runs(), 100);
}

/// A recovery's runs count on the copy it fills, and go once it does.
#[test]
fn a_subscription_counts_every_tail_of_its_copy() {
	let budget = Budget::new(100);
	let [split, whole] = [budget.open(), budget.open()];
	let [mut live, mut recovery, mut single] = [&split, &split, &whole].map(Tail::shared);
	gaps(&mut live, 0, 31);
	gaps(&mut recovery, 0, 31);
	gaps(&mut single, 0, 41);
	drop(recovery);
	assert_eq!(budget.runs(), 70);
	let mut recovery = Tail::shared(&split);
	gaps(&mut recovery, 0, 32);
	assert!(is_cut(&split) && !is_cut(&whole));
}

/// Closing the gaps lets go of the runs, so tails in order count nothing, however many.
#[test]
fn tails_in_order_count_nothing() {
	let budget = Budget::new(1);
	let share = budget.open();
	let mut tails: Vec<_> = (0..100).map(|_| Tail::shared(&share)).collect();
	for tail in &mut tails {
		gaps(tail, 0, 1);
		tail.account(1..10, Instant::ZERO);
	}
	assert_eq!(budget.runs(), 0);
	gaps(&mut tails[0], 11, 1);
	assert_eq!(budget.runs(), 1);
	tails[0].account(10..11, Instant::ZERO);
	assert_eq!(budget.runs(), 0);
	assert!(!is_cut(&share));
}

/// One tail forgets its lowest runs at its own bound, which a lone subscription's live tail and
/// a recovery reach within the session's cap.
#[test]
fn a_lone_subscription_is_never_cut() {
	let budget = Budget::default();
	let share = budget.open();
	let mut tails = [Tail::shared(&share), Tail::shared(&share)];
	for tail in &mut tails {
		gaps(tail, 0, 2 * MAX_RUNS as u64);
	}
	assert_eq!(budget.runs(), 2 * (MAX_RUNS - 1));
	assert!(!is_cut(&share));
}

/// The ranking against a scan of every subscription after each of many random changes.
#[test]
fn the_ranking_matches_a_scan() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(7);
	let budget = Budget::new(20);
	let mut shares: Vec<_> = (0..8).map(|_| budget.open()).collect();
	let mut runs: Vec<_> = shares.iter().map(|share| [share.count(), share.count()]).collect();
	let mut model: Vec<Option<[usize; 2]>> = vec![Some([0, 0]); 8];
	let held = |model: &[Option<[usize; 2]>], i: usize| model[i].map_or(0, |held| held.iter().sum::<usize>());
	for _ in 0..2_000 {
		let (i, tail, size) = (
			rng.random_range(0..8usize),
			rng.random_range(0..2usize),
			rng.random_range(0..9usize),
		);
		// One cut comes back as a fresh subscription.
		if model[i].is_none() {
			shares[i] = budget.open();
			runs[i] = [shares[i].count(), shares[i].count()];
			model[i] = Some([0, 0]);
		}
		runs[i][tail].set(size);
		model[i].as_mut().unwrap()[tail] = size;
		while (0..8).map(|i| held(&model, i)).sum::<usize>() > 20 {
			let costliest = (0..8).max_by_key(|&i| (held(&model, i), shares[i].0.id)).unwrap();
			model[costliest] = None;
		}
		assert_eq!(budget.runs(), (0..8).map(|i| held(&model, i)).sum::<usize>());
		for (share, model) in shares.iter().zip(&model) {
			assert_eq!(is_cut(share), model.is_none());
		}
	}
}
