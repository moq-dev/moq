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

/// One large proof from a direct client ends before the many small ones a cluster link carries,
/// though they come to more in all.
#[test]
fn a_large_copy_ends_before_a_links_many_small_ones() {
	const SMALL: u64 = 100;
	let pool = pool(SMALL + 1, 2500);
	let link = Edges::new(None).with_link(Link::Peer);
	let viewers: Vec<_> = (0..SMALL).map(|_| Copy::new(&pool, &link, 20)).collect();
	let mut direct = Copy::new(&pool, &Edges::new(None), 500);
	assert!(!direct.ended(), "all fit");
	direct.grow(501);
	assert!(direct.ended(), "the costliest copy ends");
	assert!(viewers.iter().all(|copy| !copy.ended()), "the link's cheaper ones stay");
	assert_eq!(pool.proven(), SMALL * 20);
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
	let mut copies: Vec<(u64, Copy)> = Vec::new();
	for _ in 0..if cfg!(miri) { 50 } else { 2000 } {
		match random(4) {
			0 => {
				let (session, excess) = (random(4) as usize, random(50));
				copies.push((excess, Copy::new(&pool, &sessions[session], excess)));
			}
			1 if !copies.is_empty() => {
				let at = random(copies.len() as u64) as usize;
				copies.swap_remove(at);
			}
			_ if !copies.is_empty() => {
				let at = random(copies.len() as u64) as usize;
				let excess = random(50);
				copies[at].0 = excess;
				copies[at].1.grow(excess);
			}
			_ => {}
		}
		let ranking = pool.inner.proofs.lock();
		assert_eq!(pool.proven(), copies.iter().map(|copy| copy.0).sum::<u64>());
		let Some(victim) = ranking.costliest() else {
			assert_eq!(pool.proven(), 0);
			continue;
		};
		let (excess, _) = copies
			.iter()
			.find(|copy| Arc::ptr_eq(&copy.1.proof.track, &victim))
			.expect("ranks only live copies");
		assert!(
			copies.iter().all(|copy| copy.0 <= *excess),
			"the costliest copy pays, whichever session serves it"
		);
	}
}
