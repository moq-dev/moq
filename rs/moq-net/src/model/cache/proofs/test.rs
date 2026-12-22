use super::*;

/// A proven copy a session serves, billing `excess` past its allowance.
struct Copy {
	proof: Proof,
	watch: Unproven,
}

impl Copy {
	fn new(pool: &Pool, session: &Edges, excess: u64) -> Self {
		let track = Track::new(pool.clone(), Default::default(), session.clone(), kio::Weak::new());
		let mut copy = Self {
			proof: track.prove(),
			watch: track.unproven(),
		};
		copy.grow(excess);
		copy
	}

	fn grow(&mut self, excess: u64) {
		self.proof.set(ALLOWANCE + excess);
	}

	fn ended(&self) -> bool {
		self.watch.poll(&kio::Waiter::noop()).is_ready()
	}
}

#[derive(Default)]
struct Woken(AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// A pool with `room` bytes beside the allowances of `copies` copies.
fn pool(copies: u64, room: u64) -> Pool {
	Pool::new(Config::default().with_capacity(copies * ALLOWANCE + room))
}

/// Two proofs past the target end only the costlier subscription, and the pool fits again once
/// it lets go.
#[test]
fn the_costlier_subscription_ends() {
	let pool = pool(2, 1000);
	let session = Edges::new(None);
	let small = Copy::new(&pool, &session, 400);
	let mut large = Copy::new(&pool, &session, 600);
	assert!(!small.ended() && !large.ended(), "both fit");

	// Parked, as the session serving it is with nothing else on the wire.
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(woken.clone().into());
	assert!(large.watch.poll(&waiter).is_pending());
	large.grow(601);
	assert!(woken.0.load(Ordering::Relaxed), "its session is told");
	assert!(large.ended(), "the costlier one ends");
	assert!(!small.ended(), "one overrun ends one subscription");
	assert_eq!(pool.proven(), 400, "it stops counting before it lets go");

	drop(large);
	assert!(pool.used() <= pool.target());
	drop(small);
	let raw = pool.raw_counters();
	assert_eq!((raw.used, raw.pinned, pool.proven()), (0, 0, 0));
}

/// A session spreading its excess over many small tails pays with them, never with another
/// session's larger one.
#[test]
fn many_small_tails_never_end_another_sessions() {
	const SMALL: u64 = 100;
	let pool = pool(SMALL + 1, 1500);
	let honest = Copy::new(&pool, &Edges::new(None), 500);
	let hostile = Edges::new(None);
	let copies: Vec<_> = (0..SMALL).map(|_| Copy::new(&pool, &hostile, 20)).collect();
	assert!(!honest.ended());
	assert_eq!(
		copies.iter().filter(|copy| copy.ended()).count(),
		50,
		"only the overrun ends"
	);
}

/// A few gaps are part of what a live copy costs: they end nothing, even with no capacity at all.
#[test]
fn the_allowance_outlasts_any_shrink() {
	let pool = pool(1, 1000);
	let session = Edges::new(None);
	let few = Copy::new(&pool, &session, 0);
	let many = Copy::new(&pool, &session, 1);
	pool.resize(0);
	assert!(!few.ended());
	assert!(many.ended(), "a shrink ends what no longer fits");
	assert!(pool.pinned() >= 2 * ALLOWANCE);
}

/// Both ledgers of one copy share its allowance and its rank.
#[test]
fn a_copys_ledgers_rank_together() {
	let pool = pool(1, 0);
	let track = Track::new(pool.clone(), Default::default(), Edges::new(None), kio::Weak::new());
	let (mut tail, mut arrivals) = (track.prove(), track.prove());
	tail.set(ALLOWANCE);
	assert_eq!(pool.proven(), 0);
	arrivals.bill(10);
	assert_eq!(pool.proven(), 10);
	tail.set(ALLOWANCE - 4);
	assert_eq!(pool.proven(), 6);
}

/// The ranking agrees with a scan of every copy after each of a run of random changes.
#[test]
fn the_ranking_matches_a_scan() {
	let mut state = 0x9e37_79b9_7f4a_7c15u64;
	let mut random = move |below: u64| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		state % below
	};
	// Unbounded, so nothing ends but by hand.
	let pool = Pool::unbounded();
	let sessions: Vec<_> = (0..4).map(|_| Edges::new(None)).collect();
	let mut copies: Vec<(usize, u64, Copy)> = Vec::new();
	for _ in 0..if cfg!(miri) { 50 } else { 2000 } {
		match random(4) {
			0 => {
				let (session, excess) = (random(4) as usize, random(50));
				copies.push((session, excess, Copy::new(&pool, &sessions[session], excess)));
			}
			1 if !copies.is_empty() => {
				let at = random(copies.len() as u64) as usize;
				copies.swap_remove(at);
			}
			_ if !copies.is_empty() => {
				let at = random(copies.len() as u64) as usize;
				copies[at].1 = random(50);
				let excess = copies[at].1;
				copies[at].2.grow(excess);
			}
			_ => {}
		}
		let total = |of: usize| {
			copies
				.iter()
				.filter(|copy| copy.0 == of)
				.map(|copy| copy.1)
				.sum::<u64>()
		};
		let ranking = pool.inner.proofs.lock();
		assert_eq!(pool.proven(), (0..4).map(total).sum::<u64>());
		let Some(victim) = ranking.costliest() else {
			assert_eq!(pool.proven(), 0);
			continue;
		};
		let (session, excess, _) = copies
			.iter()
			.find(|copy| Arc::ptr_eq(&copy.2.proof.track, &victim))
			.expect("ranks only live copies");
		assert!(
			(0..4).all(|other| total(other) <= total(*session)),
			"the costliest session pays"
		);
		assert!(
			copies
				.iter()
				.filter(|copy| copy.0 == *session)
				.all(|copy| copy.1 <= *excess),
			"with its costliest copy"
		);
	}
}
