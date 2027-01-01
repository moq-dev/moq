use super::*;

/// Skips billed to an account against a pool of `capacity` bytes.
fn bound(capacity: impl Into<Option<u64>>) -> (Skips, cache::Pool) {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let skips = Skips::default();
	skips.bind(&account);
	(skips, pool)
}

fn runs(runs: impl IntoIterator<Item = Range<u64>>) -> RangeSet<u64> {
	runs.into_iter().collect()
}

/// Nothing is kept for a front with no logical track to bill.
#[test]
fn an_unbound_record_keeps_nothing() {
	let skips = Skips::default();
	skips.learn(&runs([1..3]));
	assert_eq!(skips.hole_end(1), None);
}

/// Runs coalesce as they touch, bill per run, and answer what lies inside them.
#[test]
fn runs_coalesce_and_bill_per_run() {
	let (skips, pool) = bound(None);
	skips.learn(&runs([1..3, 5..6]));
	assert_eq!(skips.billed(), 2 * RUN_OVERHEAD);
	skips.learn(&runs([3..5]));
	assert_eq!(skips.billed(), RUN_OVERHEAD, "one run once they touch");
	assert_eq!(pool.used(), RUN_OVERHEAD);
	assert_eq!(skips.hole_end(2), Some(6));
	assert_eq!(skips.skipped_below(6), 5);
	assert_eq!(skips.held(&(0..10)), Some(1..6));
}

/// A reader folds in only what changed since it looked, and everything when asked to.
#[test]
fn a_reader_folds_in_only_what_changed() {
	let (skips, _pool) = bound(None);
	let mut seen = 0;
	skips.learn(&runs([1..3]));
	let waiter = kio::Waiter::noop();
	assert_eq!(skips.since(&mut seen, false, &(0..10), &waiter), runs([1..3]));
	assert_eq!(skips.since(&mut seen, false, &(0..10), &waiter), runs([]));
	skips.learn(&runs([7..9]));
	assert_eq!(
		skips.since(&mut seen, false, &(0..8), &waiter),
		runs([7..8]),
		"clipped to the span"
	);
	assert_eq!(skips.since(&mut seen, true, &(0..10), &waiter), runs([1..3, 7..9]));
}

/// A peer declaring sparse skips without end holds no more than the pool: past its
/// capacity, the record pays its own debt by shedding its lowest runs, which are unknown
/// again.
#[test]
fn sparse_skips_stay_within_the_pool() {
	let capacity = 64 * RUN_OVERHEAD;
	let (skips, pool) = bound(capacity);
	for key in 0..10_000u64 {
		skips.learn(&runs([2 * key..2 * key + 1]));
	}
	assert!(
		pool.used() <= capacity + RUN_OVERHEAD,
		"{} past {capacity}",
		pool.used()
	);
	assert_eq!(skips.billed(), pool.used());
	assert_eq!(skips.hole_end(0), None, "the lowest run was shed");
	assert_eq!(skips.hole_end(2 * 9_999), Some(2 * 9_999 + 1), "the newest is kept");
}

/// Even without cache-pool pressure, retained skip runs stay capped at [`MAX_RUNS`], shedding the
/// oldest runs first and keeping billing in step.
#[test]
fn sparse_skips_stay_bounded_without_pool_pressure() {
	let (skips, pool) = bound(None);
	let total = MAX_RUNS + 200;
	for key in 0..total {
		skips.learn(&runs([2 * key..2 * key + 1]));
	}
	assert_eq!(skips.billed(), MAX_RUNS * RUN_OVERHEAD);
	assert_eq!(pool.used(), MAX_RUNS * RUN_OVERHEAD);
	assert_eq!(skips.hole_end(0), None, "oldest run shed past MAX_RUNS");
	assert_eq!(
		skips.hole_end(2 * (total - 1)),
		Some(2 * (total - 1) + 1),
		"newest run retained"
	);
}

/// A low-key harvest (such as a backfill or floor harvest) into a full [`Skips`] keeps the runs
/// it just learned and sheds older runs instead.
#[test]
fn a_low_harvest_into_full_skips_keeps_fresh_runs() {
	let (skips, pool) = bound(None);
	let base = 10_000u64;
	for i in 0..MAX_RUNS {
		skips.learn(&runs([base + 2 * i..base + 2 * i + 1]));
	}
	assert_eq!(skips.billed(), MAX_RUNS * RUN_OVERHEAD);
	skips.learn(&runs([1..2, 5..6]));
	assert_eq!(skips.billed(), MAX_RUNS * RUN_OVERHEAD);
	assert_eq!(pool.used(), MAX_RUNS * RUN_OVERHEAD);
	assert_eq!(skips.hole_end(1), Some(2), "fresh low run kept");
	assert_eq!(skips.hole_end(5), Some(6), "fresh low run kept");
	assert_eq!(skips.hole_end(base), None, "oldest prior run shed");
	assert_eq!(skips.hole_end(base + 2), None, "second oldest prior run shed");
}

/// A pool at capacity, a relay's normal state, sheds older runs for a harvest's debt but
/// keeps the runs that harvest just learned until the next one.
#[test]
fn a_full_pool_keeps_the_runs_just_harvested() {
	let (skips, pool) = bound(4 * RUN_OVERHEAD);
	pool.add(4 * RUN_OVERHEAD);
	skips.learn(&runs([1..3]));
	assert_eq!(skips.hole_end(1), Some(3), "the harvest is kept");
	skips.learn(&runs([5..6, 8..9]));
	assert_eq!(skips.hole_end(1), None, "the older run paid the debt");
	assert_eq!(skips.hole_end(5), Some(6));
	assert_eq!(skips.hole_end(8), Some(9));
}

/// Harvesting what the record already holds writes nothing, so it wakes no reader.
#[test]
fn learning_known_runs_wakes_nobody() {
	let (skips, _pool) = bound(None);
	skips.learn(&runs([1..5]));
	let woken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(waker(woken.clone()));
	let mut seen = 0;
	skips.since(&mut seen, false, &(0..10), &waiter);
	skips.learn(&runs([2..4]));
	assert!(!woken.load(std::sync::atomic::Ordering::Relaxed));
	skips.learn(&runs([6..7]));
	assert!(woken.load(std::sync::atomic::Ordering::Relaxed));
}

fn waker(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> std::task::Waker {
	struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::Relaxed);
		}
	}
	std::task::Waker::from(Arc::new(Flag(flag)))
}
