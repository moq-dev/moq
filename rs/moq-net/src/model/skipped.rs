//! The groups a reader gave up as stale, so a wider budget can offer them again.

use std::ops::RangeInclusive;
use std::time::Duration;

use rangemap::{RangeInclusiveMap, RangeInclusiveSet};

use super::delivered::Delivered;
use super::subscription::Budget;
use crate::ledger::MAX_RUNS;

/// The budget a group was skipped as stale under, clamped to the track's max age: a wider one
/// reverses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Verdict {
	budget: Duration,
	/// It was below the cache's floor, which binds every finite budget: an unlimited one reverses
	/// it too, whatever max age clamps both. A front may read on from a copy without that floor, so
	/// a wider finite one still does.
	floor: bool,
}

impl Verdict {
	/// This verdict once a reader asking for `budget`, on a track that keeps groups for `bound`,
	/// reverses it, judged under that budget instead. `None` when it stands.
	fn reversed(self, budget: Duration, bound: Option<Duration>) -> Option<Self> {
		let unlimited = budget == Duration::MAX;
		let budget = bound.map_or(budget, |bound| budget.min(bound));
		(self.budget < budget || self.floor && unlimited).then_some(Self {
			budget,
			floor: self.floor && !unlimited,
		})
	}
}

/// The groups a reader skipped as stale and never handed out, with the verdict each was
/// skipped by, as runs of consecutive keys.
///
/// Only a widening reverses a stale verdict, so a run comes back once the budget grows
/// past the one it was judged under. The exact exceptions survive both cache eviction
/// and a delivery fold. Beyond the run limit retire the lowest ones: reopening a span
/// between them would also replay groups already handed out.
///
/// Boxed on the first skip: most readers never skip one, and the cursor holding it is hot.
#[derive(Default)]
pub(super) struct Skipped(Option<Box<Runs>>);

#[derive(Default)]
struct Runs {
	runs: RangeInclusiveMap<u64, Verdict>,
	/// Bounding range of new verdicts to pass up to a containing front.
	changed: Option<RangeInclusive<u64>>,
	/// At most the narrowest budget any run was judged under, so a poll whose budget did
	/// not widen past it skips the scan.
	narrowest: Duration,
	/// Whether any run may have been skipped below the cache's floor.
	floor: bool,
	/// Keys whose verdict may have become final since [`Skipped::take_released`]: no
	/// longer skipped, or never were. A reader settles only these, so a hand-out costs
	/// what changed rather than every run, which sparse keys never merge.
	released: RangeInclusiveSet<u64>,
}

impl Runs {
	fn bound(&mut self) {
		while self.runs.len() > MAX_RUNS {
			let run = self.runs.first_range_value().unwrap().0.clone();
			self.runs.remove(run.clone());
			self.released.insert(run);
		}
	}
}

impl Skipped {
	/// Record `key` as skipped under `budget`.
	pub fn insert(&mut self, key: u64, budget: Duration) {
		self.insert_run(key..=key, Verdict { budget, floor: false });
	}

	/// Record `key` as skipped under `budget` for being below the cache's floor.
	pub fn insert_floor(&mut self, key: u64, budget: Duration) {
		self.insert_run(key..=key, Verdict { budget, floor: true });
	}

	/// Record the parts of `run` not skipped yet as skipped under `budget`: a verdict already
	/// held stands.
	pub fn insert_gaps(&mut self, run: RangeInclusive<u64>, budget: Duration) {
		for gap in self.gaps(run) {
			self.insert_run(gap, Verdict { budget, floor: false });
		}
	}

	fn insert_run(&mut self, run: RangeInclusive<u64>, verdict: Verdict) {
		let skipped = self.0.get_or_insert_default();
		let fresh = skipped.runs.is_empty();
		if fresh || verdict.budget < skipped.narrowest {
			skipped.narrowest = verdict.budget;
		}
		skipped.floor = verdict.floor || skipped.floor && !fresh;
		skipped.changed = Some(match skipped.changed.take() {
			None => run.clone(),
			Some(old) => *old.start().min(run.start())..=*old.end().max(run.end()),
		});
		skipped.runs.insert(run, verdict);
		skipped.bound();
	}

	/// Keep a copy's new stale verdicts at the logical reader too, even if the copy
	/// leaves before a widening. A sibling may already have delivered some of them.
	pub fn forward(&mut self, parent: &mut Self, delivered: &Delivered) {
		let Some(skipped) = &mut self.0 else { return };
		let Some(changed) = skipped.changed.take() else { return };
		for (run, verdict) in skipped.runs.overlapping(&changed) {
			let start = *run.start().max(changed.start());
			let end = run.end().min(changed.end()).saturating_add(1);
			for gap in delivered.gaps(start..end) {
				parent.insert_run(gap.start..=gap.end - 1, *verdict);
			}
		}
		// The logical reader has no cursor write-offs to retire.
		parent.take_released();
	}

	/// Forget `key`, now handed out or final.
	pub fn remove(&mut self, key: u64) {
		if let Some(skipped) = &mut self.0
			&& skipped.runs.contains_key(&key)
		{
			skipped.runs.remove(key..=key);
			skipped.bound();
			skipped.released.insert(key..=key);
		}
	}

	/// Mark `key` as one whose verdict may be final, whether or not it is skipped.
	pub fn release(&mut self, key: u64) {
		self.0.get_or_insert_default().released.insert(key..=key);
	}

	/// The keys released since the last call: removed or retired, or marked by
	/// [`Self::release`]. Each may still be skipped again since.
	pub fn take_released(&mut self) -> RangeInclusiveSet<u64> {
		match &mut self.0 {
			Some(skipped) => std::mem::take(&mut skipped.released),
			None => RangeInclusiveSet::new(),
		}
	}

	/// The runs whose verdict a reader asking for `budget` reverses, on a track that keeps groups
	/// for `bound`, lowest first, now judged under it. Each stays until its group is handed out
	/// or retired.
	pub fn widened(&mut self, budget: &Budget, bound: Option<Duration>) -> Vec<RangeInclusive<u64>> {
		let Some(skipped) = self.0.as_mut().filter(|skipped| !skipped.runs.is_empty()) else {
			return Vec::new();
		};
		let lowest = Verdict {
			budget: skipped.narrowest,
			floor: skipped.floor,
		};
		if lowest.reversed(budget.widest(), bound).is_none() {
			return Vec::new();
		}
		let widened: Vec<_> = (skipped.runs.iter())
			.flat_map(|(run, verdict)| {
				let verdict = *verdict;
				budget
					.runs(*run.start()..run.end().saturating_add(1))
					.into_iter()
					.filter_map(move |(run, now)| Some((run.start..=run.end - 1, verdict.reversed(now, bound)?)))
			})
			.collect();
		for (run, now) in &widened {
			skipped.runs.insert(run.clone(), *now);
		}
		skipped.bound();
		// Every run left stands for this budget.
		let left = || skipped.runs.iter().map(|(_, verdict)| verdict);
		skipped.narrowest = left().map(|verdict| verdict.budget).min().unwrap_or_default();
		skipped.floor = left().any(|verdict| verdict.floor);
		widened.into_iter().map(|(run, _)| run).collect()
	}

	/// Whether `key` is skipped by a verdict that widening to `budget`, on a track that keeps
	/// groups for `bound`, reverses.
	pub fn widens(&self, key: u64, budget: Duration, bound: Option<Duration>) -> bool {
		self.0
			.as_ref()
			.and_then(|skipped| skipped.runs.get(&key))
			.is_some_and(|verdict| verdict.reversed(budget, bound).is_some())
	}

	/// Whether no run is recorded.
	pub fn is_empty(&self) -> bool {
		self.0.as_ref().is_none_or(|skipped| skipped.runs.is_empty())
	}

	/// The parts of `groups` not skipped, which no wider budget offers again.
	pub fn gaps(&self, groups: RangeInclusive<u64>) -> Vec<RangeInclusive<u64>> {
		match &self.0 {
			Some(skipped) => skipped.runs.gaps(&groups).collect(),
			None => vec![groups],
		}
	}

	/// One past the last key of the run holding `key`, if it was skipped.
	pub fn run_end(&self, key: u64) -> Option<u64> {
		let skipped = self.0.as_ref()?;
		skipped
			.runs
			.get_key_value(&key)
			.map(|(run, _)| run.end().saturating_add(1))
	}

	/// The lowest key from `key` on that was skipped.
	pub fn next_from(&self, key: u64) -> Option<u64> {
		let skipped = self.0.as_ref()?;
		skipped
			.runs
			.overlapping(&(key..=u64::MAX))
			.next()
			.map(|(run, _)| (*run.start()).max(key))
	}

	/// Forget every run in `groups`, which a fold settled.
	pub fn forget(&mut self, groups: std::ops::Range<u64>) {
		if let Some(skipped) = &mut self.0
			&& let Some(last) = groups.end.checked_sub(1)
			&& !groups.is_empty()
			&& !skipped.runs.is_empty()
		{
			skipped.runs.remove(groups.start..=last);
			skipped.bound();
		}
	}

	/// How many runs it holds.
	pub fn runs(&self) -> usize {
		self.0.as_ref().map_or(0, |skipped| skipped.runs.len())
	}
}

#[cfg(test)]
mod test;
