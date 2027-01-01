//! The skips a front's route copies declared, kept for its logical track.
//!
//! Every route copy of a front shares one identity, so a skip ("never produced") any copy
//! declared is a fact of the logical track itself: no route will deliver that group. The front
//! keeps the outgoing copy's skips on a switch and readers add later ones as they let go.
//! A reader joining later shares the same record.
//!
//! Billed to the logical track's pool, and paid for out of itself as a track pays the debt its
//! writes accrue: the lowest runs go first, but never the runs a harvest just learned, whose
//! debt waits for the next harvest instead. A pool at capacity is a relay's normal state, so
//! paying at once would shed exactly the skips a switch just kept. A run shed is unknown again,
//! never absent, so a reader that reaches it asks upstream (see `resume::Reader::accounts`).
//! Sharing a revision cursor means another reader polling the same unchanged copy won't
//! immediately add the shed runs back.

use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rangemap::RangeSet;

use super::cache;
use crate::ledger;

/// Heap kept per run: the run and its two entries in [`ledger::Changes`], doubled for half-full
/// `BTreeMap` nodes as the cache's own overheads are.
const RUN_OVERHEAD: u64 =
	2 * (size_of::<Range<u64>>() + size_of::<(u64, (u64, u64))>() + size_of::<(u64, u64)>()) as u64;

/// Hard ceiling on retained skip runs per logical track, matching `TrackState`'s final-drop
/// bound so an under-capacity cache pool never grows `Skips` without bound.
const MAX_RUNS: u64 = 1024;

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
		state.trim(floor);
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
		if !all && *seen == state.changes.revision() {
			return RangeSet::new();
		}
		// A reader already parked before the first harvest also needs just its span.
		let found = match all || *seen == 0 {
			true => clip(&state.runs, span),
			false => (state.changes.since(*seen))
				.map(|run| run.start.max(span.start)..run.end.min(span.end))
				.filter(|run| !run.is_empty())
				.collect(),
		};
		*seen = state.changes.revision();
		found
	}

	/// The first part of `run` still declared skipped: a run shed since is unknown again. Seeks
	/// to it, so a caller walking many runs copies none of the rest.
	pub(super) fn held(&self, run: &Range<u64>) -> Option<Range<u64>> {
		if run.is_empty() {
			return None;
		}
		let state = self.lock();
		let held = state.runs.overlapping(run).next()?;
		Some(held.start.max(run.start)..held.end.min(run.end))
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

	/// Shed the lowest runs past [`MAX_RUNS`] that changed at or before revision `floor`,
	/// never discarding the runs this harvest just learned, keeping billing and debt in step.
	fn trim(&mut self, floor: u64) {
		let excess = self.count.saturating_sub(MAX_RUNS);
		if excess == 0 {
			return;
		}
		let fresh: std::collections::BTreeSet<u64> = self.changes.since(floor).map(|run| run.start).collect();
		let shed: Vec<Range<u64>> = self
			.runs
			.iter()
			.filter(|run| !fresh.contains(&run.start))
			.take(excess.try_into().unwrap_or(usize::MAX))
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
mod test;
