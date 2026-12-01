//! The skips a front's route copies declared, kept for its logical track.
//!
//! Every route copy of a front shares one identity, so a skip ("never produced") any copy
//! declared is a fact of the logical track itself: no route will deliver that group. A reader
//! keeps each skip a copy declared here before it stops holding that copy, so neither a route
//! switch nor a reader joining later turns one into a group nobody accounts for, which a relay
//! would otherwise name not found once the track ends.
//!
//! Billed to the logical track's pool, and paid for out of itself as a track pays the debt its
//! writes accrue: the lowest runs go first, but never the runs a harvest just learned, whose
//! debt waits for the next harvest instead. A pool at capacity is a relay's normal state, so
//! paying at once would shed exactly the skips a switch just kept. A run shed is unknown again,
//! never absent, so a reader that reaches it asks upstream (see `resume::Reader::accounts`).

use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rangemap::RangeSet;

use super::cache;
use crate::ledger;

/// Heap kept per run: the run and its two entries in [`ledger::Changes`], doubled for half-full
/// `BTreeMap` nodes as the cache's own overheads are.
const RUN_OVERHEAD: u64 =
	2 * (size_of::<Range<u64>>() + size_of::<(u64, (u64, u64))>() + size_of::<(u64, u64)>()) as u64;

/// The skips any route copy of one logical track declared. Shared by the front and every reader.
#[derive(Default)]
pub(super) struct Skips(Mutex<State>);

#[derive(Default)]
struct State {
	/// Coalesced runs of keys declared skipped.
	runs: RangeSet<u64>,
	/// How many runs [`Self::runs`] holds, which the bill counts.
	count: u64,
	/// A revision per run, so a reader folds in only what changed since it last looked.
	changes: ledger::Changes,
	/// What the runs bill to the logical track's account, and its pool, which the runs pay
	/// debt to. `None` until bound: nothing is kept for a front with no logical track.
	bill: Option<(cache::Extra, cache::Pool)>,
	/// Eviction debt the runs accrued and have yet to pay, carried past the runs it was
	/// accrued for.
	debt: u64,
	/// Readers parked until a run is added.
	changed: kio::WaiterList,
}

impl Skips {
	fn lock(&self) -> MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Bill the runs to `cache`, the logical track's account. Only the first call counts.
	pub(super) fn bind(&self, cache: &Arc<cache::Track>) {
		let mut state = self.lock();
		if state.bill.is_none() {
			state.bill = Some((cache.extra(), cache.pool().clone()));
		}
	}

	/// Keep `runs` as declared skipped. Only what is new is written, so harvesting a copy again
	/// wakes nobody.
	pub(super) fn learn(&self, runs: &RangeSet<u64>) {
		let mut state = self.lock();
		if state.bill.is_none() {
			return;
		}
		let before = state.count;
		let floor = state.changes.revision();
		let mut learned = false;
		for run in runs.iter() {
			if state.runs.gaps(run).next().is_some() {
				state.insert(run.clone());
				learned = true;
			}
		}
		if !learned {
			return;
		}
		if let Some((bill, pool)) = &state.bill {
			let grown = state.count.saturating_sub(before) * RUN_OVERHEAD;
			let shrunk = before.saturating_sub(state.count) * RUN_OVERHEAD;
			bill.add_paid(grown);
			bill.sub(shrunk);
			// The debt these bytes accrue is paid out of the older runs, lowest first; a pool
			// back under its target owes nothing, whatever an earlier harvest left unpaid.
			state.debt = match pool.accrue(grown) {
				Some(debt) => state.debt.saturating_add(debt),
				None => 0,
			};
		}
		state.pay(floor);
		let mut changed = state.changed.take();
		drop(state);
		changed.wake();
	}

	/// The exclusive end of the skipped run holding `key`, if one does.
	pub(super) fn hole_end(&self, key: u64) -> Option<u64> {
		self.lock().runs.get(&key).map(|run| run.end)
	}

	/// The parts of `groups` declared skipped. Parks `waiter` until a run is added while some
	/// of `groups` is not.
	pub(super) fn skipped_in(&self, groups: Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut state = self.lock();
		let found = clip(&state.runs, &groups);
		if found.gaps(&groups).next().is_some() {
			waiter.register(&mut state.changed);
		}
		found
	}

	/// How many keys just below `key` were declared skipped.
	pub(super) fn skipped_below(&self, key: u64) -> u64 {
		let Some(below) = key.checked_sub(1) else {
			return 0;
		};
		self.lock().runs.get(&below).map_or(0, |run| key - run.start)
	}

	/// The runs of `span` a reader that last looked at revision `seen` has yet to fold in: every
	/// one when `all`. Moves `seen` to now, and parks `waiter` until a run is added.
	pub(super) fn since(&self, seen: &mut u64, all: bool, span: &Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut state = self.lock();
		waiter.register(&mut state.changed);
		let found = match all {
			true => clip(&state.runs, span),
			false => (state.changes.since(*seen))
				.map(|run| run.start.max(span.start)..run.end.min(span.end))
				.filter(|run| !run.is_empty())
				.collect(),
		};
		*seen = state.changes.revision();
		found
	}

	/// The parts of `span` declared skipped.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn clipped(&self, span: &Range<u64>) -> RangeSet<u64> {
		clip(&self.lock().runs, span)
	}

	/// The first part of `run` still declared skipped: a run shed since is unknown again.
	pub(super) fn held(&self, run: &Range<u64>) -> Option<Range<u64>> {
		clip(&self.lock().runs, run).iter().next().cloned()
	}

	/// Shed every run, as pool pressure would.
	#[cfg(test)]
	pub(super) fn forget(&self) {
		let mut state = self.lock();
		state.debt = u64::MAX;
		let revision = state.changes.revision();
		state.pay(revision);
	}

	/// How many bytes the runs bill.
	#[cfg(test)]
	pub(super) fn billed(&self) -> u64 {
		self.lock().bill.as_ref().map_or(0, |(bill, _)| bill.size())
	}
}

impl State {
	/// Add `run`, keeping [`Self::count`] and the run revisions in step with the runs it
	/// coalesces with.
	fn insert(&mut self, run: Range<u64>) {
		let touching = run.start.saturating_sub(1)..run.end.saturating_add(1);
		let merged: Vec<_> = self.runs.overlapping(&touching).map(|run| run.start).collect();
		for start in &merged {
			self.changes.remove(*start);
		}
		self.count -= merged.len() as u64;
		self.runs.insert(run.clone());
		self.count += 1;
		let joined = self.runs.get(&run.start).expect("just inserted").clone();
		self.changes.insert(joined);
	}

	/// Pay the debt by forgetting the lowest runs that changed at or before revision `floor`,
	/// carrying what they cannot pay.
	fn pay(&mut self, floor: u64) {
		if self.debt == 0 {
			return;
		}
		let fresh: std::collections::BTreeSet<u64> = self.changes.since(floor).map(|run| run.start).collect();
		let shed: Vec<Range<u64>> = (self.runs.iter())
			.filter(|run| !fresh.contains(&run.start))
			.take(self.debt.div_ceil(RUN_OVERHEAD).try_into().unwrap_or(usize::MAX))
			.cloned()
			.collect();
		for run in shed {
			self.runs.remove(run.clone());
			self.changes.remove(run.start);
			self.count -= 1;
			if let Some((bill, _)) = &self.bill {
				bill.sub(RUN_OVERHEAD);
			}
			self.debt = self.debt.saturating_sub(RUN_OVERHEAD);
		}
	}
}

/// The parts of `runs` within `span`.
fn clip(runs: &RangeSet<u64>, span: &Range<u64>) -> RangeSet<u64> {
	if span.is_empty() {
		return RangeSet::new();
	}
	(runs.overlapping(span))
		.map(|run| run.start.max(span.start)..run.end.min(span.end))
		.collect()
}

#[cfg(test)]
#[expect(clippy::single_range_in_vec_init, reason = "runs are sets, often of one")]
mod test {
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
}
