//! The keys a feed has accounted for, and how long each gap between them is waited for.
//!
//! A subscription's tail (the session's `tail::Tail`) and a track's record of live arrivals
//! both keep one, so they give up on a missing group by the same rule.

use std::{
	collections::{BTreeMap, BTreeSet},
	ops::Range,
	time::Duration,
};

use crate::clock::Instant;

/// How long a subscriber waits for a group stream it cannot account for once the
/// publisher has ended the subscription.
///
/// Bounds the wait on IETF, and on moq-lite when the subscription has no max delay to bound
/// it with. Matches `@moq/net`, so a reader cannot tell which side it is talking to.
pub(crate) const GRACE: Duration = Duration::from_secs(1);

/// The grace for a subscription with `max_delay`: how long the subscriber was willing to
/// wait for a late group anyway, or [`GRACE`] without one or with no limit, so a wire that
/// never names a start still gives every gap up in finite time.
pub(crate) fn grace(max_delay: Duration) -> Duration {
	match max_delay {
		Duration::ZERO | Duration::MAX => GRACE,
		max_delay => max_delay,
	}
}

/// Maximum number of disjoint runs retained in a single [`Ledger`], bounding memory even when
/// no grace expires gaps. Past it, an unproven ledger folds its oldest gap and a
/// [proven](Ledger::proven) one forgets its lowest run (see [`Ledger::forgotten`]).
pub(crate) const MAX_RUNS: usize = 4096;

/// Heap a ledger keeps per run: the run, its age entry, and its two entries in [`Changes`].
/// Doubled for half-full `BTreeMap` nodes, as the cache's own overheads are. A track bills
/// its arrivals at this per run, so a peer fragmenting them costs what the cache would hold.
pub(crate) const RUN_OVERHEAD: u64 = 2
	* (size_of::<(u64, Run)>() + size_of::<(Instant, u64)>() + size_of::<(u64, (u64, u64))>() + size_of::<(u64, u64)>())
		as u64;

/// A run of accounted keys, keyed by its inclusive start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
	end: u64,
	/// When the gap below this run opened, which is when its missing groups became late.
	since: Instant,
}

/// The keys accounted for, and how late each gap between them is.
#[derive(Debug)]
pub(crate) struct Ledger {
	// Disjoint, sorted, non-adjacent runs of accounted keys. A gap older than the grace
	// can no longer be waited for, so it folds into the runs around it, which bounds this by
	// the gaps opened within the grace rather than every gap ever seen. A fold is final: a
	// later, longer grace or a lowered floor cannot reopen it.
	runs: BTreeMap<u64, Run>,
	// Demand can restart a gap below an older one, so key order is not age order.
	// Index both: one due gap must not make every arrival scan all the younger ones.
	ages: BTreeSet<(Instant, u64)>,
	grace: Duration,
	// Lite-07: the publisher names every start, so a gap is never given up on. Folding one
	// would claim groups were accounted for that never were.
	proven: bool,
	// Below this, a proven ledger forgot runs to stay within MAX_RUNS, or lost the proof an
	// evicted stream carried, so a key there it does not cover may still have been accounted for.
	forgotten: Option<u64>,
	// The lowest key ever accounted for, which neither a forgotten run nor a forgotten key
	// raises: where a feed that declared no start began.
	lowest: Option<u64>,
	changes: Changes,
}

/// Revisions of the current runs, indexed in both orders. Coalescing or removing a run
/// removes its revision too, so an idle reader never retains a history of mutations.
#[derive(Debug, Default)]
pub(crate) struct Changes {
	runs: BTreeMap<u64, (u64, u64)>,
	changed: BTreeMap<u64, u64>,
	revision: u64,
}

impl Changes {
	pub fn revision(&self) -> u64 {
		self.revision
	}

	pub fn remove(&mut self, start: u64) {
		if let Some((_, revision)) = self.runs.remove(&start) {
			self.changed.remove(&revision);
		}
	}

	/// Drop every run, keeping the revision, which never goes back.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	fn clear(&mut self) {
		self.runs.clear();
		self.changed.clear();
	}

	pub fn insert(&mut self, run: Range<u64>) {
		self.revision = self.revision.checked_add(1).expect("run revisions exhausted");
		let revision = self.revision;
		match self.runs.entry(run.start) {
			std::collections::btree_map::Entry::Occupied(mut entry) => {
				let old_rev = entry.get().1;
				entry.insert((run.end, revision));
				self.changed.remove(&old_rev);
			}
			std::collections::btree_map::Entry::Vacant(entry) => {
				entry.insert((run.end, revision));
			}
		}
		self.changed.insert(revision, run.start);
	}

	pub fn since(&self, revision: u64) -> impl Iterator<Item = Range<u64>> + '_ {
		self.changed
			.range((std::ops::Bound::Excluded(revision), std::ops::Bound::Unbounded))
			.map(|(_, start)| {
				let (end, _) = self.runs.get(start).expect("a changed run stays indexed");
				*start..*end
			})
	}
}

impl Default for Ledger {
	fn default() -> Self {
		Self::new(GRACE)
	}
}

impl Ledger {
	/// A ledger that gives up on a missing group after `grace`.
	pub fn new(grace: Duration) -> Self {
		Self {
			runs: BTreeMap::new(),
			ages: BTreeSet::new(),
			grace,
			proven: false,
			forgotten: None,
			lowest: None,
			changes: Changes::default(),
		}
	}

	/// Change the grace, for a subscription whose max delay changed. A proven ledger keeps none.
	pub fn set_grace(&mut self, grace: Duration) {
		if !self.proven {
			self.grace = grace;
		}
	}

	fn remove(&mut self, start: u64) -> Run {
		self.changes.remove(start);
		let run = self.runs.remove(&start).expect("an indexed run");
		self.ages.remove(&(run.since, start));
		run
	}

	/// Record `groups` as accounted for. Gaps fold only on [`Self::expire`], or past
	/// [`MAX_RUNS`] on an unproven ledger; a proven one forgets its lowest run there instead.
	pub fn account(&mut self, groups: Range<u64>, now: Instant) {
		if groups.is_empty() {
			return;
		}
		self.lowest = Some(self.lowest.map_or(groups.start, |lowest| lowest.min(groups.start)));
		// Fast path for monotonic tail appends (extending or opening above the highest run).
		if let Some(mut last) = self.runs.last_entry() {
			let last_start = *last.key();
			let last_end = last.get().end;
			if groups.start >= last_start {
				if groups.start <= last_end {
					if groups.end <= last_end {
						return;
					}
					last.get_mut().end = groups.end;
					self.changes.insert(last_start..groups.end);
					return;
				}
				// Disjoint arrival above every existing run.
				self.ages.insert((now, groups.start));
				self.runs.insert(
					groups.start,
					Run {
						end: groups.end,
						since: now,
					},
				);
				self.changes.insert(groups);
				while self.runs.len() > MAX_RUNS && self.give_up_oldest() {}
				return;
			}
		}
		// Keep the lower run in place when extending it: the in-order path changes
		// only its end, without reallocating either index or changing its gap's age.
		let below = self
			.runs
			.range(..=groups.start)
			.next_back()
			.filter(|(_, run)| run.end >= groups.start)
			.map(|(&start, run)| (start, run.end));
		if below.is_some_and(|(_, end)| groups.end <= end) {
			return;
		}
		let first = below.map_or(groups.start, |(start, _)| start);
		// Splitting a gap inherits the upper run's age; only an arrival above every
		// run opens a fresh gap.
		let since = self.runs.range(first..).next().map_or(now, |(_, run)| run.since);
		let mut end = groups.end.max(below.map_or(groups.end, |(_, end)| end));
		let from = match below {
			Some(_) => std::ops::Bound::Excluded(first),
			None => std::ops::Bound::Included(first),
		};
		while let Some((&start, run)) = self.runs.range((from, std::ops::Bound::Included(end))).next() {
			end = end.max(run.end);
			self.remove(start);
		}
		match below {
			Some(_) => self.runs.get_mut(&first).expect("the lower run stayed indexed").end = end,
			None => {
				self.ages.insert((since, first));
				self.runs.insert(first, Run { end, since });
			}
		}
		self.changes.insert(first..end);
		while self.runs.len() > MAX_RUNS && self.give_up_oldest() {}
	}

	/// [`Self::account`] `groups`, of which only the keys from `began` on may mark where the
	/// feed began ([`Self::lowest`]): those under it are keys under the feed's start that its
	/// publisher accounted for, which a feed declaring no start must not take for its beginning.
	pub fn account_under(&mut self, groups: Range<u64>, began: u64, now: Instant) {
		let lowest = self.lowest;
		self.account(groups.clone(), now);
		let began = began.max(groups.start);
		self.lowest = match began < groups.end {
			true => Some(lowest.map_or(began, |lowest| lowest.min(began))),
			false => lowest,
		};
	}

	/// Account a live arrival, refreshing a cached incarnation even if its key was
	/// accounted before. Its gap ages stay unchanged, but readers must revisit a refusal.
	pub fn arrive(&mut self, key: u64, now: Instant) {
		let revision = self.changes.revision();
		self.account(key..key.saturating_add(1), now);
		if self.changes.revision() == revision
			&& let Some((&start, run)) = self.runs.range(..=key).next_back()
			&& key < run.end
		{
			self.changes.insert(start..run.end);
		}
	}

	/// Stop counting `key` as accounted for: a group that left before it was whole, which a
	/// later feed sends again. The gap it leaves is as late as `now`, and so is any gap it
	/// joins, since a gap keeps one age. Returns whether `key` was counted.
	pub fn forget(&mut self, key: u64, now: Instant) -> bool {
		let Some((&start, run)) = self.runs.range(..=key).next_back() else {
			return false;
		};
		if key >= run.end {
			return false;
		}
		let (end, since) = (run.end, run.since);
		self.remove(start);
		if start < key {
			self.ages.insert((since, start));
			self.runs.insert(start, Run { end: key, since });
			self.changes.insert(start..key);
		}
		match key.checked_add(1).filter(|&next| next < end) {
			Some(next) => {
				self.ages.insert((now, next));
				self.runs.insert(next, Run { end, since: now });
				self.changes.insert(next..end);
			}
			// The gap above it now reaches down to `key`, so it ages from now too.
			None => self.demand(key..end, now),
		}
		while self.runs.len() > MAX_RUNS && self.give_up_oldest() {}
		true
	}

	/// Fold every gap older than the grace into the runs around it.
	pub fn expire(&mut self, now: Instant) {
		let Some((&first, _)) = self.runs.first_key_value() else {
			return;
		};
		// There is no lower run to fold the leading gap into. Keep its age for a
		// later lowered floor, but do not let it hide due gaps elsewhere in the index.
		while let Some(&(since, start)) = self.ages.iter().find(|(_, start)| *start != first) {
			if now.duration_since(since) < self.grace {
				break;
			}
			let run = self.remove(start);
			let (&lower, previous) = self.runs.range_mut(..start).next_back().expect("not the first run");
			previous.end = run.end;
			self.changes.insert(lower..run.end);
		}
	}

	/// Shed one run to bound the ledger, returning whether it did: fold the oldest gap, giving
	/// up on it early, or on a proven ledger, which never gives up on a gap, forget the lowest
	/// run, claiming less than it was told rather than more.
	fn give_up_oldest(&mut self) -> bool {
		if !self.proven {
			return self.fold_oldest().is_some();
		}
		if self.runs.len() < 2 {
			return false;
		}
		let (&start, _) = self.runs.first_key_value().expect("two runs");
		let run = self.remove(start);
		self.forgotten = Some(self.forgotten.map_or(run.end, |below| below.max(run.end)));
		true
	}

	/// Fold the oldest gap into the runs around it however young, giving up on it early,
	/// and return the keys it held; `None` when no gap is left to fold, or the ledger is
	/// proven.
	pub fn fold_oldest(&mut self) -> Option<Range<u64>> {
		if self.proven {
			return None;
		}
		let first = self.first()?;
		let &(_, start) = self.ages.iter().find(|(_, start)| *start != first)?;
		let run = self.remove(start);
		let (&lower, previous) = self.runs.range_mut(..start).next_back().expect("not the first run");
		let gap = previous.end..start;
		previous.end = run.end;
		self.changes.insert(lower..run.end);
		Some(gap)
	}

	/// Whether a gap separates two runs, so [`Self::expire`] has anything to fold.
	pub fn has_gaps(&self) -> bool {
		self.runs.len() > 1
	}

	/// How many runs it holds: one more than its gaps.
	pub fn len(&self) -> usize {
		self.runs.len()
	}

	/// What the runs bill a cache pool: the first is the feed's own, so one in order bills nothing.
	pub fn bill(&self) -> u64 {
		self.len().saturating_sub(1) as u64 * RUN_OVERHEAD
	}

	/// The lowest key accounted for.
	pub fn first(&self) -> Option<u64> {
		self.runs.first_key_value().map(|(start, _)| *start)
	}

	/// The lowest key ever accounted for, even one since forgotten.
	pub fn lowest(&self) -> Option<u64> {
		self.lowest
	}

	/// The exclusive end of the accounted run holding `key`, `None` while it is not.
	pub fn run_end(&self, key: u64) -> Option<u64> {
		self.runs
			.range(..=key)
			.next_back()
			.filter(|(_, run)| key < run.end)
			.map(|(_, run)| run.end)
	}

	/// The next accounted run starting at or above `key`.
	#[cfg(feature = "async")]
	pub fn next_run_start(&self, key: u64) -> Option<u64> {
		self.runs.range(key..).next().map(|(&start, _)| start)
	}

	/// The exclusive end of the highest accounted run starting at or below `key`.
	pub fn end_below(&self, key: u64) -> Option<u64> {
		self.runs.range(..=key).next_back().map(|(_, run)| run.end)
	}

	/// The accounted runs overlapping `groups`, clipped to it, lowest first.
	pub fn accounted(&self, groups: Range<u64>) -> impl Iterator<Item = Range<u64>> + '_ {
		// From the run holding the first group, if one does.
		let lower = self
			.runs
			.range(..=groups.start)
			.next_back()
			.filter(|(_, run)| groups.start < run.end)
			.map_or(groups.start, |(&start, _)| start);
		self.runs
			.range(lower..)
			.take_while(move |(start, _)| **start < groups.end)
			.map(move |(&start, run)| start.max(groups.start)..run.end.min(groups.end))
	}

	pub fn changes(&self) -> &Changes {
		&self.changes
	}

	/// Whether every group in `groups` is accounted for.
	pub fn covers(&self, groups: Range<u64>) -> bool {
		groups.is_empty() || self.run_end(groups.start).is_some_and(|end| groups.end <= end)
	}
}

// What only a subscription tail and its track's live arrivals use: gap timing, and a proven tail.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Ledger {
	/// A lite-07 ledger, whose publisher names every start: no gap ever folds, whatever the
	/// grace or pool pressure, so it never claims a group it did not account for.
	pub fn proven() -> Self {
		let mut ledger = Self::new(Duration::MAX);
		ledger.prove();
		ledger
	}

	/// Make this a [proven](Self::proven) ledger from now on, keeping what it accounted for.
	pub fn prove(&mut self) {
		self.proven = true;
		self.grace = Duration::MAX;
	}

	/// The exclusive end of what a proven ledger forgot, `None` while it forgot nothing: a key
	/// below it that the ledger does not cover may have been accounted for, so nothing proves it
	/// is still owed. It forgets its lowest runs to stay within [`MAX_RUNS`], and whatever
	/// [`Self::forget_below`] says.
	pub fn forgotten(&self) -> Option<u64> {
		self.forgotten
	}

	/// Drop every run of a proven ledger nobody waits on any more, claiming nothing of what it
	/// was told.
	pub fn clear(&mut self) {
		if self.proven {
			if let Some((_, last)) = self.runs.last_key_value() {
				self.forget_below(last.end);
			}
			self.runs.clear();
			self.ages.clear();
			self.changes.clear();
		}
	}

	pub fn is_proven(&self) -> bool {
		self.proven
	}

	/// Forget whether a proven ledger was told of the keys below `end` it does not cover: what
	/// accounted for them is gone unread. An unproven ledger waits out its grace instead.
	pub fn forget_below(&mut self, end: u64) {
		if self.proven {
			self.forgotten = Some(self.forgotten.map_or(end, |below| below.max(end)));
		}
	}

	/// How long a gap is waited for once a later group opened it.
	pub fn grace(&self) -> Duration {
		self.grace
	}

	/// Restart the age of every gap reaching into `groups`, which the demand newly asks for.
	pub fn demand(&mut self, groups: Range<u64>, now: Instant) {
		if groups.is_empty() {
			return;
		}
		let mut below = 0;
		for (&start, run) in &mut self.runs {
			if below < groups.end && groups.start < start {
				self.ages.remove(&(run.since, start));
				run.since = now;
				self.ages.insert((now, start));
				self.changes.insert(start..run.end);
			}
			below = run.end;
		}
	}

	/// When the ledger gives up on a missing `group`: once the grace has passed since a later
	/// group opened the gap below it. `None` while it is accounted for, or while no later
	/// group has arrived, since nothing says it is late yet.
	///
	/// Below what a proven ledger [forgot](Self::forgotten), a group it does not cover is
	/// given up already: it may have been accounted for, so it is asked again rather than
	/// waited for.
	pub fn folds_at(&self, group: u64, grace: Duration) -> Option<Instant> {
		if self.run_end(group).is_some() {
			return None;
		}
		if self.forgotten.is_some_and(|below| group < below) {
			return Some(Instant::ZERO);
		}
		self.runs.range(group..).next()?.1.since.checked_add(grace)
	}

	/// The gaps within `groups`, each with when a later arrival opened it: `None` for the
	/// one past the last run, which nothing has opened yet.
	pub fn gaps(&self, groups: Range<u64>) -> impl Iterator<Item = (Range<u64>, Option<Instant>)> + '_ {
		let first = self
			.runs
			.range(..=groups.start)
			.next_back()
			.filter(|(_, run)| run.end > groups.start)
			.map_or(groups.start, |(start, _)| *start);
		let mut below = groups.start;
		self.runs
			.range(first..)
			.map(|(&start, run)| (start..run.end, Some(run.since)))
			.chain(std::iter::once((u64::MAX..u64::MAX, None)))
			.map_while(move |(run, since)| {
				let gap = below..run.start.min(groups.end);
				below = below.max(run.end);
				(gap.start < groups.end).then_some((gap, since))
			})
			.filter(|(gap, _)| !gap.is_empty())
	}

	/// Gaps whose age bounds a held fetch, including the gap before the first arrival.
	pub fn folds(&self, grace: Duration) -> impl Iterator<Item = (Range<u64>, Instant)> + '_ {
		let mut below = 0;
		self.runs.iter().filter_map(move |(&start, run)| {
			let gap = below..start;
			below = run.end;
			if gap.is_empty() {
				return None;
			}
			Some((gap, run.since.checked_add(grace)?))
		})
	}
}

#[cfg(test)]
mod tests;
