//! The group keys a reader handed out, so it never hands one out twice.

use std::{collections::BTreeMap, time::Duration};

use rangemap::RangeSet;

use super::subscription::{Cover, minus};
use crate::ledger::MAX_RUNS;

/// The group keys a reader handed out, as runs of consecutive keys.
///
/// A reader stops expecting a group once it is past its budget, and counts everything
/// below it as handed out (see [`Self::forget_below`]). The run starting at 0 is that
/// floor, so only the gaps above it cost memory. It never holds the reserved group
/// key `u64::MAX`, so one past any run fits.
#[derive(Default)]
pub(super) struct Delivered {
	/// First to last key, inclusive, never adjacent to each other.
	runs: BTreeMap<u64, u64>,
	/// Span covering keys closed into `runs` by budget retirement ([`Self::fold_below`]) or
	/// debt skip compaction ([`Self::compact_skip`]) without having been handed out or reported.
	/// Kept as one bounding range (zero heap overhead) so debt folding never promotes unreported
	/// keys into the report floor.
	unreported: std::ops::Range<u64>,
	/// Span covering every key counted as handed out without having been: folded, passed, skipped,
	/// or settled as a run. One bounding range too, so [`Self::read_at`] may miss a group handed
	/// out inside it, but never names one that was not.
	unread: std::ops::Range<u64>,
	/// The keys a fold counted as handed out that no range held then, so no budget judged
	/// them: a range added later owes each it holds (see [`Self::reopen`]). Always within `runs`,
	/// and bounded by [`Self::fold_below`], which joins the lowest past [`MAX_RUNS`].
	unjudged: RangeSet<u64>,
	/// What each fold passed of the keys the reader's ranges hold, and the budget that gave them
	/// up, until its record takes them (see [`Record::settle_passed`](super::record::Record::settle_passed)).
	/// `None` for a reader that tells no wire, which nothing waits on.
	passed: Option<Vec<(std::ops::Range<u64>, Duration)>>,
	/// The parts of the gaps each fold closed that the upstream publisher gave up as stale, and
	/// the budget it judged each under, until its record takes them (see
	/// [`Record::settle_passed`](super::record::Record::settle_passed)).
	outdated: Vec<(std::ops::Range<u64>, Duration)>,
}

impl Delivered {
	/// Whether `key` was handed out, or is below the floor.
	pub fn contains(&self, key: u64) -> bool {
		self.runs
			.range(..=key)
			.next_back()
			.is_some_and(|(_, last)| key <= *last)
	}

	/// The first key above the handed-out prefix.
	pub fn floor(&self) -> u64 {
		self.runs.get(&0).map_or(0, |last| last + 1)
	}

	/// Whether every key in `groups` was handed out, or is below the floor.
	pub fn covers(&self, groups: std::ops::Range<u64>) -> bool {
		groups.is_empty()
			|| self
				.runs
				.range(..=groups.start)
				.next_back()
				.is_some_and(|(_, last)| groups.end - 1 <= *last)
	}

	/// Whether a new time range can skip placement without overlooking folded history.
	pub fn judged(&self, groups: std::ops::Range<u64>) -> bool {
		groups.is_empty() || (self.covers(groups.clone()) && !self.unjudged.overlaps(&groups))
	}

	/// Record `key` as handed out; `false` when it already was.
	pub fn insert(&mut self, key: u64) -> bool {
		if self.contains(key) {
			return false;
		}
		let first = key
			.checked_sub(1)
			.and_then(|below| self.runs.range(..=below).next_back())
			.filter(|(_, last)| **last + 1 == key)
			.map_or(key, |(first, _)| *first);
		let last = self.runs.remove(&(key + 1)).unwrap_or(key);
		self.runs.insert(first, last);
		true
	}

	/// Record every key in `groups` as handed out, joining the runs it touches.
	pub fn insert_run(&mut self, groups: std::ops::Range<u64>) {
		if groups.is_empty() {
			return;
		}
		if !self.unjudged.is_empty() {
			self.unjudged.remove(groups.clone());
		}
		widen(&mut self.unread, groups.clone());
		self.merge_run(groups);
	}

	/// Join `groups` into `runs` without clearing `unjudged` on keys already present.
	fn merge_run(&mut self, groups: std::ops::Range<u64>) {
		let Some(mut last) = groups.end.checked_sub(1).filter(|_| !groups.is_empty()) else {
			return;
		};
		let mut first = groups.start;
		// A run ending at or just below the first key joins it.
		let mut extended = false;
		if let Some((&start, &end)) = self.runs.range(..=first).next_back()
			&& end + 1 >= first
		{
			first = start;
			last = last.max(end);
			extended = true;
		}
		// So does every run starting inside it or just past it.
		let from = if extended {
			std::ops::Bound::Excluded(first)
		} else {
			std::ops::Bound::Included(first)
		};
		while let Some((&start, &end)) = self.runs.range((from, std::ops::Bound::Included(last + 1))).next() {
			self.runs.remove(&start);
			last = last.max(end);
		}
		self.runs.insert(first, last);
	}

	/// Compact a declared-skip gap `groups` into `runs`, preserving `unjudged` on surrounding
	/// runs and extending `unreported` so debt folding never promotes compacted skips into the
	/// report floor.
	pub fn compact_skip(&mut self, groups: std::ops::Range<u64>) {
		if groups.is_empty() {
			return;
		}
		self.merge_run(groups.clone());
		widen(&mut self.unread, groups.clone());
		widen(&mut self.unreported, groups);
	}

	/// Forget that any key in `groups` was handed out, splitting the runs it cuts.
	pub fn remove(&mut self, groups: std::ops::Range<u64>) {
		let Some(last) = groups.end.checked_sub(1).filter(|_| !groups.is_empty()) else {
			return;
		};
		self.unjudged.remove(groups.clone());
		// Runs are disjoint and sorted, so the ones reaching into `groups` are the last few
		// starting at or below its last key.
		let cut: Vec<(u64, u64)> = (self.runs.range(..=last).rev())
			.take_while(|(_, end)| **end >= groups.start)
			.map(|(start, end)| (*start, *end))
			.collect();
		for (start, end) in cut {
			self.runs.remove(&start);
			if start < groups.start {
				self.runs.insert(start, groups.start - 1);
			}
			if end > last {
				self.runs.insert(last + 1, end);
			}
		}
		// Shrink both ends of each span past any keys `remove` just vacated in `runs`, so
		// keys later handed out there are not permanently blocked from debt folding, and are
		// known handed out.
		self.unreported = self.shrunk(&self.unreported);
		self.unread = self.shrunk(&self.unread);
	}

	/// `span` without the keys at either end that no run holds.
	fn shrunk(&self, span: &std::ops::Range<u64>) -> std::ops::Range<u64> {
		if span.is_empty() {
			return 0..0;
		}
		let end = self.last_at(span.end - 1).map(|last| last + 1);
		match (self.next_from(span.start), end) {
			(Some(start), Some(end)) if start < end => start..end,
			_ => 0..0,
		}
	}

	/// The parts of `groups` not handed out, in order, found as they are read.
	pub fn gaps(&self, groups: std::ops::Range<u64>) -> impl Iterator<Item = std::ops::Range<u64>> + '_ {
		let mut next = groups.start;
		let from = self
			.runs
			.range(..=groups.start)
			.next_back()
			.map_or(next, |(start, _)| *start);
		let mut runs = self.runs.range(from..);
		std::iter::from_fn(move || {
			while next < groups.end {
				let Some((first, last)) = runs.next() else {
					let gap = next..groups.end;
					next = groups.end;
					return Some(gap);
				};
				let gap = next..(*first).min(groups.end);
				next = next.max(last + 1);
				if !gap.is_empty() {
					return Some(gap);
				}
			}
			None
		})
	}

	/// The parts of `groups` none of `taken` handed out, in order.
	pub fn gaps_in_all(taken: &[&Self], groups: std::ops::Range<u64>) -> Vec<std::ops::Range<u64>> {
		let mut gaps = Vec::from([groups]);
		for taken in taken {
			gaps = gaps.into_iter().flat_map(|gap| taken.gaps(gap)).collect();
		}
		gaps
	}

	/// Count every key below `floor` as handed out, as a fold past the reader's budget does:
	/// each gap it closes that `judged` doesn't hold, or every one while the ranges are still
	/// being placed, a range added later that holds it owes again.
	///
	/// A group handed out between two such gaps stays out of them, so no range hands it out
	/// again. Only past [`MAX_RUNS`] of them, which takes a reader narrowed or moved past as many
	/// scattered groups, does the lower half join over what `judged` doesn't hold: a range added
	/// there may then include a group handed out before, rather than miss one never handed out.
	pub fn fold_below(&mut self, floor: u64, judged: Option<&Cover>) {
		let prev = self.floor();
		// When `judged` already covers the whole span being folded, no gap in it is unjudged.
		let covered = judged.is_some_and(|judged| {
			prev < floor
				&& judged
					.first(prev, floor - 1)
					.is_some_and(|run| *run.start() <= prev && *run.end() >= floor - 1)
		});
		let mut added = false;
		if !covered && prev < floor {
			let mut next = prev;
			let from = self.runs.range(..=prev).next_back().map_or(next, |(start, _)| *start);
			for (&first, &last) in self.runs.range(from..) {
				if next >= floor {
					break;
				}
				let end = first.min(floor);
				if next < end {
					added = true;
					match judged {
						Some(judged) => {
							for run in minus(next..=end - 1, judged) {
								self.unjudged.insert(*run.start()..*run.end() + 1);
							}
						}
						None => self.unjudged.insert(next..end),
					}
				}
				next = next.max(last + 1);
			}
			if next < floor {
				added = true;
				match judged {
					Some(judged) => {
						for run in minus(next..=floor - 1, judged) {
							self.unjudged.insert(*run.start()..*run.end() + 1);
						}
					}
					None => self.unjudged.insert(next..floor),
				}
			}
		}
		if prev < floor {
			widen(&mut self.unreported, prev..floor);
		}
		self.forget_below(floor);
		if !added || self.unjudged.len() <= MAX_RUNS {
			return;
		}
		let (Some(lowest), Some(highest)) = (
			self.unjudged.iter().next(),
			self.unjudged.iter().nth(self.unjudged.len() / 2 - 1),
		) else {
			return;
		};
		let span = lowest.start..=highest.end - 1;
		let joined = match judged {
			Some(judged) => minus(span, judged),
			None => vec![span],
		};
		for run in joined {
			let run = *run.start()..*run.end() + 1;
			self.unjudged.insert(run.clone());
			// Not what a reopen gave back since, which is owed rather than counted handed out.
			let owed: Vec<std::ops::Range<u64>> = self.gaps(run).collect();
			for gap in owed {
				self.unjudged.remove(gap);
			}
		}
	}

	/// Before a fold below `floor`, keep the gaps it closes that `missable` holds and the `budget`
	/// giving them up, for [`Self::take_passed`]. Only from the group a range `named` on, or where
	/// none does, from the lowest handed out: the wire says where such a range starts.
	pub fn keep_folded(&mut self, floor: u64, missable: Option<&Cover>, named: Option<u64>, budget: Duration) {
		let (Some(missable), Some(lowest)) = (missable, self.runs.keys().next()) else {
			return;
		};
		let from = named.unwrap_or(*lowest).max(self.floor());
		let Some(mut passed) = self.passed.take() else { return };
		for gap in self.gaps(from..floor) {
			let held = missable.within(gap.start, gap.end - 1);
			passed.extend(held.map(|run| (*run.start()..*run.end() + 1, budget)));
		}
		self.passed = Some(passed);
	}

	/// Keep what each fold passes from now on, for [`Self::take_passed`].
	pub fn keep_passed(&mut self) {
		self.passed.get_or_insert_default();
	}

	/// What folds passed since the last call, and the budget that gave each run up.
	pub fn take_passed(&mut self) -> Vec<(std::ops::Range<u64>, Duration)> {
		self.passed.as_mut().map(std::mem::take).unwrap_or_default()
	}

	/// Before a fold closes `run`, part of a gap, keep that the upstream publisher gave it up as
	/// stale under `budget`, for [`Self::take_outdated`].
	pub fn keep_outdated(&mut self, run: std::ops::Range<u64>, budget: Duration) {
		self.outdated.push((run, budget));
	}

	/// The stale runs folds closed since the last call, each with the budget that judged it.
	pub fn take_outdated(&mut self) -> Vec<(std::ops::Range<u64>, Duration)> {
		std::mem::take(&mut self.outdated)
	}

	/// Bounding span covering keys closed by budget retirement or skip compaction without
	/// having been reported.
	pub fn unreported(&self) -> std::ops::Range<u64> {
		self.unreported.clone()
	}

	/// One past the contiguous settled run in `delivered` starting at `key`, stopping before
	/// `unreported` so debt folding never promotes unreported keys.
	pub fn settled_run_end(&self, key: u64) -> Option<u64> {
		if self.unreported.contains(&key) {
			return None;
		}
		let end = self.run_end(key)?;
		if !self.unreported.is_empty() && key < self.unreported.start && end > self.unreported.start {
			Some(self.unreported.start)
		} else {
			Some(end)
		}
	}

	/// The lowest key from `key` on that is in `delivered` and outside `unreported`.
	pub fn next_settled_from(&self, key: u64) -> Option<u64> {
		let start = self.next_from(key)?;
		if self.unreported.contains(&start) {
			self.next_from(self.unreported.end)
		} else {
			Some(start)
		}
	}

	/// Whether a fold counted `key` as handed out while no range held it.
	pub fn is_unjudged(&self, key: u64) -> bool {
		self.unjudged.contains(&key)
	}

	/// The unjudged run from `key` on: its lowest key, and one past its last.
	pub fn next_unjudged(&self, key: u64) -> Option<std::ops::Range<u64>> {
		(self.unjudged.overlapping(key..u64::MAX).next()).map(|run| run.start.max(key)..run.end)
	}

	/// Take back each key a fold counted as handed out unjudged that `judged` now holds, so it
	/// is owed again, returning the runs taken back.
	pub fn reopen(&mut self, judged: &Cover) -> Vec<std::ops::Range<u64>> {
		if self.unjudged.is_empty() {
			return Vec::new();
		}
		let mut held = Vec::new();
		for run in self.unjudged.iter() {
			for hit in judged.within(run.start, run.end - 1) {
				held.push(*hit.start()..*hit.end() + 1);
			}
		}
		for run in &held {
			self.remove(run.clone());
		}
		held
	}

	/// Count every key below `floor` as handed out for good: none is owed again, whatever
	/// range is added later.
	pub fn settle_below(&mut self, floor: u64) {
		self.forget_below(floor);
		if !self.unjudged.is_empty() {
			self.unjudged.remove(0..floor);
		}
		if self.unreported.end <= floor {
			self.unreported = 0..0;
		} else if self.unreported.start < floor {
			self.unreported.start = floor;
		}
	}

	/// Count every key below `floor` as handed out and judged, as an ordered read handing out
	/// `floor` passes them: it never goes back, so no range added later owes one again.
	pub fn pass_below(&mut self, floor: u64) {
		if floor == 0 {
			return;
		}
		self.forget_below(floor);
		if !self.unjudged.is_empty() {
			self.unjudged.remove(0..floor);
		}
	}

	/// Count every key below `floor` as handed out.
	pub fn forget_below(&mut self, floor: u64) {
		let Some(below) = floor.checked_sub(1) else {
			return;
		};
		// From the first gap closed through the last: a run reaching the floor closes none.
		let end = match self.runs.range(..floor).next_back() {
			Some((first, last)) if *last >= below => *first,
			_ => floor,
		};
		let closed = self.floor()..end;
		widen(&mut self.unread, closed);
		// Every run starting at or below the floor joins it, including one starting right at it.
		// Pop in place rather than `split_off` so the common few-run map allocates nothing.
		let mut last = below;
		while let Some(entry) = self.runs.first_entry() {
			if *entry.key() <= floor {
				last = last.max(entry.remove());
			} else {
				break;
			}
		}
		self.runs.insert(0, last);
	}

	/// The lowest key handed out above a gap.
	pub fn above_gap(&self) -> Option<u64> {
		let mut runs = self.runs.keys();
		match runs.next()? {
			0 => runs.next().copied(),
			first => Some(*first),
		}
	}

	/// The highest key up to `key` that was handed out, or is below the floor.
	pub fn last_at(&self, key: u64) -> Option<u64> {
		self.runs.range(..=key).next_back().map(|(_, last)| (*last).min(key))
	}

	/// The highest group up to `key` this knows a reader was really given, rather than counted
	/// as handed out. `None` when it can't tell, or when a range added later owes it again.
	pub fn read_at(&self, key: u64) -> Option<u64> {
		let last = self.last_at(key)?;
		let read = match self.unread.contains(&last) {
			true => self.last_at(self.unread.start.checked_sub(1)?)?,
			false => last,
		};
		(!self.unjudged.contains(&read)).then_some(read)
	}

	/// The last run starting below `key`.
	pub fn last_before(&self, key: u64) -> Option<u64> {
		self.runs.range(..key).next_back().map(|(start, _)| *start)
	}

	/// The gap immediately below the run holding `key` when both runs start strictly above `0`
	/// (so bridging it never raises `delivered.floor()`).
	pub fn gap_before(&self, key: u64) -> Option<std::ops::Range<u64>> {
		let (&run_start, _) = self.runs.range(..=key).next_back().filter(|(_, last)| key <= **last)?;
		let (&prev_start, &prev_last) = self.runs.range(..run_start).next_back()?;
		(prev_start > 0 && prev_last + 1 < run_start).then_some(prev_last + 1..run_start)
	}

	/// The gap immediately above the run holding `key` when that run starts strictly above `0`.
	pub fn gap_after(&self, key: u64) -> Option<std::ops::Range<u64>> {
		let (&run_start, &run_last) = self.runs.range(..=key).next_back().filter(|(_, last)| key <= **last)?;
		if run_start == 0 {
			return None;
		}
		let (&next_start, _) = self.runs.range(run_last + 1..).next()?;
		(run_last + 1 < next_start).then_some(run_last + 1..next_start)
	}

	/// One past the last key of the run holding `key`, if it was handed out.
	pub fn run_end(&self, key: u64) -> Option<u64> {
		self.runs
			.range(..=key)
			.next_back()
			.filter(|(_, last)| key <= **last)
			.map(|(_, last)| last + 1)
	}

	/// The lowest key from `key` on that was handed out.
	pub fn next_from(&self, key: u64) -> Option<u64> {
		match self.contains(key) {
			true => Some(key),
			false => self.runs.range(key..).next().map(|(first, _)| *first),
		}
	}

	/// One past the highest key handed out.
	pub fn end(&self) -> Option<u64> {
		self.runs.last_key_value().map(|(_, last)| last + 1)
	}

	/// How many runs it holds: one per gap, plus the floor, plus one per run folded unjudged.
	pub fn runs(&self) -> usize {
		self.runs.len() + self.unjudged.len()
	}

	/// Count distinct runs overlapping `groups`, stopping at `limit`.
	pub fn count_runs_in(&self, groups: std::ops::Range<u64>, limit: usize) -> usize {
		if groups.is_empty() || limit == 0 {
			return 0;
		}
		let from = self
			.runs
			.range(..=groups.start)
			.next_back()
			.filter(|(_, last)| **last >= groups.start)
			.map_or(groups.start, |(start, _)| *start);
		self.runs.range(from..groups.end).take(limit).count()
	}
}

/// Widen `bounds` to cover `span` too.
fn widen(bounds: &mut std::ops::Range<u64>, span: std::ops::Range<u64>) {
	if span.is_empty() {
		return;
	}
	*bounds = match bounds.is_empty() {
		true => span,
		false => bounds.start.min(span.start)..bounds.end.max(span.end),
	};
}

#[cfg(test)]
mod test;
