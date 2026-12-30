//! What one reader did with each group key, as runs: handed out, skipped as stale, given
//! up, and what its wire was told.

use std::ops::Range;
use std::sync::Arc;

use rangemap::{RangeMap, RangeSet};

use super::cache;
use super::delivered::Delivered;
use super::skipped::Skipped;
use super::subscription::{Accounted, Cover, minus};
use super::track::Hole;
use crate::ledger::MAX_RUNS;
use crate::{Error, StreamError};

/// Heap a record keeps per run: its widest entry, doubled for half-full `BTreeMap` nodes as
/// the cache's own overheads are. Billed to the pool, so a peer fragmenting what a reader
/// settles costs what the cache would hold, never more.
pub(super) const RUN_OVERHEAD: u64 = 2 * size_of::<(Range<u64>, Pending)>() as u64;

/// Runs a reporting reader's record holds before it folds what can never change without a
/// debt, so an unpressed pool still bounds a long-lived reader.
const FOLD_RUNS: u64 = 64;

/// [`Gap::Open`] gaps between the keys a reader settled past which it ends. A publisher that names
/// what it skips leaves none.
pub(super) const MAX_GAPS: usize = MAX_RUNS;

/// One reader's record of every key it settled, as runs.
#[derive(Default)]
pub(crate) struct Record {
	/// Keep delivered and wire-reported runs across range moves for a wire publisher.
	/// In-process readers leave this disabled so retirement can reclaim obsolete history.
	wire_history: bool,
	/// The groups handed out, so none is handed out twice: not when its key is re-created,
	/// nor when another route delivers it too.
	pub(super) delivered: Delivered,
	/// Groups skipped as stale, which a wider budget owes again.
	pub(super) skipped: Skipped,
	/// Groups skipped as stale, which account for a bounded window as handed out would, until a
	/// wider budget owes them again. Kept under an open window too, which a reader may narrow to
	/// a bounded one.
	pub(super) written_off: RangeSet<u64>,
	/// Keys given up and not reported yet, with why: stale skips, cuts, and upstream skips
	/// and drops.
	pub(super) pending: RangeMap<u64, Pending>,
	/// Every key already reported, with how.
	pub(super) reported: RangeMap<u64, Report>,
	/// Everything below was settled for good and folded away, under pool pressure or past
	/// [`FOLD_RUNS`]: handed out, or reported final, so none is handed out or reported again.
	floor: u64,
	/// What the runs above the floor bill to the track's account, opened on the first run.
	bill: Option<cache::Reader>,
	/// The ranges the last retirement judged the gaps against (see [`Self::retire`]).
	retired: Option<Cover>,
	/// A fold forgot the runs copied from the track's drop set, which the next drop scan
	/// folds in again in full.
	pub(super) rescan: bool,
	/// Run count at which a non-reporting reader next attempts skip compaction (doubles when
	/// nothing compacts so unskipped sparse feeds pay O(1) amortized work).
	compact_at: usize,
	/// Run count at which a reporting reader next folds what can never change without a debt
	/// (twice what the last such fold left, so a record that cannot fold pays O(1) amortized).
	fold_at: u64,
	/// Settles under a debt left before the next fold for it: one per [`FOLD_RUNS`] runs the last
	/// such fold walked, so a debt no fold can pay costs each settle a bounded walk.
	fold_wait: u64,
	/// Whether the reader is still within [`MAX_GAPS`].
	room: Room,
	/// A limit below [`MAX_GAPS`], so a test passes it without thousands of groups.
	#[cfg(test)]
	few_gaps: Option<usize>,
	/// Conservative hint that `reported` may hold a `Report::Stale` entry, letting hot reads
	/// skip scanning `reported` when none exists.
	stale_reports: bool,
}

/// What a reader's track says of a gap between two keys the reader settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gap {
	/// Nothing accounts for it: a group may still land there, so no fold closes it.
	Open,
	/// The reader gave it up, or the track accounted for it, forgot the verdict before the reader
	/// heard it, and has no fill to ask: nothing more is owed.
	Given,
	/// Held for the reader elsewhere: a group it has yet to read or ask a fill for, or a verdict
	/// it has yet to report.
	Held,
}

/// Whether a reader's record is within [`MAX_GAPS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
	/// It was when last counted. The gaps are counted again once it holds this many runs.
	Within { count_at: usize },
	/// It passed the limit, which ends the reader for good.
	Exceeded,
}

impl Default for Room {
	fn default() -> Self {
		Self::Within { count_at: MAX_GAPS }
	}
}

/// A run a reader has yet to report, and whether it was copied from the track's runs, which a
/// rescan folds in afresh: one the track forgot, such as a stale run a new upstream
/// subscription superseded, leaves nothing behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
	pub hole: Hole,
	pub received: bool,
}

impl Pending {
	/// A verdict this reader reached itself.
	pub fn own(hole: Hole) -> Self {
		Self { hole, received: false }
	}
}

/// How a reader reported a run, and what its wire was told. Every wire report is final once
/// sent: served, skipped, or dropped (stale `OLD` included), so adjacent final runs coalesce in
/// `reported`. An ordered reader's unreturned stale gap, and a lite-05/06 publisher's history
/// drop still queued, stay [`Self::Stale`], so a wider budget can take them back when the record is pulled again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
	/// Served, skipped, dropped on the wire, or returned as a gap.
	Final,
	/// Not yet returned or sent: a key-order reader's buffered stale gap, which a wider budget
	/// may withdraw, or a publisher's queued history drop, which a later pull judges again.
	Stale(std::time::Duration),
}

impl Record {
	/// Report the first part of `range` nothing reported already, as `hole` says. `None`
	/// when every part was. `withdrawable` is true only for a key-order reader that may take
	/// back an unreturned stale gap on a budget widening.
	pub fn report(&mut self, range: Range<u64>, hole: &Hole, withdrawable: bool) -> Option<Range<u64>> {
		let range = range.start.max(self.floor)..range.end;
		if range.is_empty() {
			return None;
		}
		let gap = self.reported.gaps(&range).next()?;
		let report = match withdrawable {
			true => hole.stale_budget().map_or(Report::Final, Report::Stale),
			false => Report::Final,
		};
		if matches!(report, Report::Stale(_)) {
			self.stale_reports = true;
		}
		self.reported.insert(gap.clone(), report);
		Some(gap)
	}

	/// Account for what the folds of `delivered` passed. What the wire was told nothing of is
	/// given up: a group landing there would be too old to hand out, and nothing else would tell a
	/// subscriber waiting on it. A verdict already pending stands. What the upstream publisher gave
	/// up as stale is skipped as if this reader had, so a budget wider than the one it was judged
	/// under still offers it again.
	pub fn settle_passed(&mut self) {
		for (run, budget) in self.delivered.take_outdated() {
			self.skipped.insert_narrower(run.start..=run.end - 1, budget);
		}
		for (run, budget) in self.delivered.take_passed() {
			for untold in self.untold(run).iter() {
				let gaps: Vec<_> = self.pending.gaps(untold).collect();
				for gap in gaps {
					self.pending.insert(gap, Pending::own(Hole::stale(budget)));
				}
			}
		}
	}

	/// The lowest pending run's first part nothing reported already, now reported, with why;
	/// the rest of that run waits its turn.
	pub fn next_pending(&mut self, withdrawable: bool) -> Option<(Range<u64>, Hole)> {
		while let Some((range, pending)) = self
			.pending
			.iter()
			.next()
			.map(|(range, pending)| (range.clone(), pending.clone()))
		{
			self.pending.remove(range.clone());
			if let Some(gap) = self.report(range.clone(), &pending.hole, withdrawable) {
				if gap.end < range.end {
					self.pending.insert(gap.end..range.end, pending.clone());
				}
				return Some((gap, pending.hole));
			}
		}
		None
	}
}

/// What a publisher told the wire about a reader's keys.
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
impl Record {
	/// Retain delivered and reported runs when ranges move, as a wire publisher must.
	pub(crate) fn retain_wire_history(&mut self) {
		self.wire_history = true;
	}

	/// Whether the wire was told of `key`: served, or given up.
	pub fn told(&self, key: u64) -> bool {
		key < self.floor || self.reported.contains_key(&key)
	}

	/// Whether `key` was folded into the settled prefix, so it stays told for good.
	pub fn folded(&self, key: u64) -> bool {
		key < self.floor
	}

	/// The parts of `range` the wire was told nothing of.
	pub fn untold(&self, range: Range<u64>) -> RangeSet<u64> {
		let range = range.start.max(self.floor)..range.end;
		match range.is_empty() {
			true => RangeSet::new(),
			false => self.reported.gaps(&range).collect(),
		}
	}

	/// Record that the wire was told `report` of `range`.
	pub fn tell(&mut self, range: Range<u64>, report: Report) {
		let range = range.start.max(self.floor)..range.end;
		if !range.is_empty() {
			if matches!(report, Report::Stale(_)) {
				self.stale_reports = true;
			}
			self.reported.insert(range, report);
		}
	}

	/// The first run of `range` the wire was told nothing of, found by a seek.
	pub fn first_untold(&self, range: Range<u64>) -> Option<Range<u64>> {
		let range = range.start.max(self.floor)..range.end;
		if range.is_empty() {
			return None;
		}
		self.reported.gaps(&range).next()
	}

	/// Forget every report of `range`, which the wire was never told: a run given up below
	/// where delivery starts, which a later widening may still serve or report.
	pub fn untell(&mut self, range: Range<u64>) {
		if !range.is_empty() {
			self.reported.remove(range);
		}
	}

	/// Whether this record may hold a stale pending or withdrawable reported run to rejudge.
	pub(super) fn has_stale(&self, withdrawable: bool) -> bool {
		!self.pending.is_empty() || (withdrawable && self.stale_reports)
	}

	/// Reopen stale pending runs (and, when `withdrawable`, stale reports) whose judged max age
	/// is narrower than `budget`, evaluated piecewise over each range. Final reports, including
	/// returned gaps, stay told and are excluded from the returned reopened set. So does a pending
	/// run whose keys count as delivered, as a fold leaves them (see [`Self::settle_passed`]):
	/// nothing hands those out any more, so withdrawing it would leave them unanswered.
	pub(super) fn rejudge(&mut self, budget: &super::subscription::Budget, withdrawable: bool) -> RangeSet<u64> {
		let mut reopened = RangeSet::new();
		if withdrawable && self.stale_reports {
			let mut has_stale = false;
			let mut reports = Vec::new();
			for (range, report) in self.reported.iter() {
				let Report::Stale(judged) = *report else {
					continue;
				};
				for (part, within) in budget.runs(range.clone()) {
					if within > judged {
						reports.push(part);
					} else {
						has_stale = true;
					}
				}
			}
			self.stale_reports = has_stale;
			for range in reports {
				self.reported.remove(range.clone());
				reopened.insert(range);
			}
		}
		if !self.pending.is_empty() {
			let pending: Vec<_> = self
				.pending
				.iter()
				.filter_map(|(range, pending)| {
					(!pending.received)
						.then(|| pending.hole.stale_budget().map(|judged| (range.clone(), judged)))
						.flatten()
				})
				.flat_map(|(range, judged)| {
					budget
						.runs(range)
						.into_iter()
						.filter(move |(_, within)| *within > judged)
						.flat_map(|(part, _)| self.delivered.gaps(part))
				})
				.collect();
			for range in pending {
				self.pending.remove(range.clone());
				for untold in self.untold(range) {
					reopened.insert(untold);
				}
			}
		}
		reopened
	}
}

impl Accounted for Record {
	fn first_gap(&self, range: &Range<u64>) -> Option<u64> {
		self.first_untold(range.clone()).map(|gap| gap.start)
	}
}

/// Where a reader stands, which shapes what its record's fold settles.
#[derive(Clone, Default)]
pub(super) struct Standing<'a> {
	/// The lowest key the reader's ranges name now.
	pub from: u64,
	/// The group this read hands out, which its publisher has yet to tell its wire of.
	pub handed: Option<u64>,
	/// A group handed out earlier that its publisher holds while it waits for stream credit,
	/// and may still give back unread, which then takes back what it told its wire.
	pub held: Option<u64>,
	/// The groups the reader's ranges hold, once nothing in them is left to place: `None`
	/// while a live join waits or a start is still being looked up, when no gap can be known
	/// to lie outside them.
	pub ranges: Option<std::borrow::Cow<'a, Cover>>,
	/// Whether the reader reports what it gives up to its wire, as a drop poll does: a run
	/// given up beside the record is then settled only once reported, never by a debt.
	pub reports: bool,
}

/// One past the declared skip run holding `key`, if `key` was declared skipped.
pub(super) type SkipEnd<'a> = &'a dyn Fn(u64) -> Option<u64>;

/// Declared-skip lookup used under a single lock acquisition when pool debt compacts a
/// non-reporting reader's `delivered` runs.
pub(super) trait SkipLookup {
	fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>));
}

/// Runs a reader keeps beside its record, billed with it and settled by its fold: the
/// misses it gave up, which it never asks a fill for again.
pub(super) trait Beside {
	/// How many runs it holds.
	fn runs(&self) -> u64;
	/// One past the run holding `key` that this reader gave up for good, if it did.
	fn given_up_end(&self, key: u64) -> Option<u64>;
	/// The lowest key from `key` on that it gave up, or still asks or awaits a fill for.
	fn next_held(&self, key: u64) -> Option<u64>;
	/// The lowest key from `key` on that a wider budget or range could still ask a fill for
	/// again: what [`Self::next_held`] finds, less what it gave up for good.
	fn next_open(&self, key: u64) -> Option<u64> {
		self.next_held(key)
	}
	/// One past the run holding `key` that [`Self::next_open`] finds, when it knows it.
	fn open_end(&self, key: u64) -> Option<u64> {
		self.given_up_end(key)
	}
	/// Forget every run within `folded`, which the record folded as settled or forgot.
	fn forget(&mut self, folded: std::ops::Range<u64>);
}

impl Beside for () {
	fn runs(&self) -> u64 {
		0
	}

	fn given_up_end(&self, _key: u64) -> Option<u64> {
		None
	}

	fn next_held(&self, _key: u64) -> Option<u64> {
		None
	}

	fn forget(&mut self, _folded: std::ops::Range<u64>) {}
}

/// A final stretch of keys a fold may settle, or a retirement forget.
struct Stretch {
	/// One past its last key.
	end: u64,
	/// How many runs it spans.
	runs: usize,
	/// Where each gap it passes through that the reader's ranges left behind starts.
	gaps: Vec<u64>,
}

/// What a walk through the gaps the reader's ranges left behind found, and forgot.
#[derive(Default)]
struct Walk {
	gaps: Vec<u64>,
	forgot: Vec<std::ops::Range<u64>>,
}

/// Which keys a fold may settle.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fold {
	/// Under a debt: every final key, a stale skip and what `beside` gave up included, which
	/// costs a wider budget the offer of them again.
	Debt,
	/// After the ranges moved: only groups handed out, reports, and the gaps left outside the
	/// ranges that start below `below`, so a stale skip stays for a wider budget to offer
	/// again. What it passes is forgotten, not settled.
	Retire { below: u64 },
	/// Without a debt, past [`FOLD_RUNS`]: only groups handed out and final reports, stopping
	/// before any key a wider budget or range could still offer again (see
	/// [`Record::reofferable`]), so folding loses nothing the record would otherwise owe.
	Immutable,
}

/// What a record bills, and the debt its track left to its readers.
impl Record {
	/// How many runs it holds above its floor, each billed [`RUN_OVERHEAD`]: the handed-out
	/// prefix is one run that bills nothing.
	pub(super) fn runs(&self) -> u64 {
		(self.delivered.runs().saturating_sub(1)
			+ self.skipped.runs()
			+ self.written_off.len()
			+ self.pending.len()
			+ self.reported.len()) as u64
	}

	/// Whether the track left this reader a debt to pay: what its record holds back, such as
	/// the misses its allowance left unasked, is then its own to settle.
	pub(super) fn owes(&self) -> bool {
		self.bill.as_ref().is_some_and(|bill| bill.debt() > 0)
	}

	/// Bill this record to `account`, opened on its first run. Once the reader's ranges
	/// moved, retire the gaps they left behind (see [`Self::retire`]); under a debt the track
	/// left its readers, pay what it can by folding what it settled for good into its floor.
	/// Without one, past [`FOLD_RUNS`], fold only what can never change (see [`Fold::Immutable`]).
	///
	/// A record is its reader's owed gaps, not cached media, so a debt never ends its reader:
	/// what is left after both is owed for a moment, a drop not reported yet or a miss still
	/// asked, or lies in the ranges the reader asks for now. Only more than [`MAX_GAPS`] open
	/// gaps do (see [`Self::judge_gaps`]).
	///
	/// Call with no track lock held: a growing bill settles the track's debt.
	#[cfg(test)]
	pub(super) fn settle(
		&mut self,
		account: impl FnOnce() -> Arc<cache::Track>,
		beside: &mut dyn Beside,
		reader: Standing<'_>,
	) {
		self.settle_with(account, beside, reader, None);
	}

	/// Like [`Self::settle`], passing a declared-skip lookup so a non-reporting reader under
	/// pool debt compacts fragmented `delivered` runs across declared skips without touching the
	/// report floor or `reported`.
	pub(super) fn settle_with(
		&mut self,
		account: impl FnOnce() -> Arc<cache::Track>,
		beside: &mut dyn Beside,
		reader: Standing<'_>,
		skips: Option<&dyn SkipLookup>,
	) {
		let moved = reader
			.ranges
			.as_deref()
			.is_some_and(|ranges| self.retired.as_ref() != Some(ranges));
		if moved {
			self.retired = reader.ranges.as_deref().cloned();
			// What a fold counted as handed out before any range held it, the ranges now owe.
			if let Some(ranges) = reader.ranges.as_deref() {
				self.delivered.reopen(ranges);
			}
		}
		let bytes = (self.runs() + beside.runs()) * RUN_OVERHEAD;
		let bill = match &mut self.bill {
			Some(bill) => bill,
			None if bytes == 0 => return,
			None => self.bill.insert(account().reader()),
		};
		bill.set(bytes);
		let owed = bill.debt() > 0;
		let non_reporting = skips.is_some() && self.reported.is_empty() && self.pending.is_empty();
		let threshold = match owed {
			true => self.compact_at.max(2),
			false => self.compact_at.max(16),
		};
		let full_compact = non_reporting && self.delivered.runs() >= threshold;
		let tail_candidate = non_reporting && !full_compact && reader.handed.is_some() && self.delivered.runs() >= 2;
		let immutable = !owed && !self.reported.is_empty() && self.runs() >= self.fold_at.max(FOLD_RUNS);
		let pays = owed && self.fold_wait == 0;
		if owed && !pays {
			self.fold_wait -= 1;
		}
		if !pays && !moved && !full_compact && !tail_candidate && !immutable {
			return;
		}
		let mut folded = Vec::new();
		if moved {
			folded.extend(self.retire(&reader, &*beside));
		}
		if pays {
			self.fold_wait = (self.runs() + beside.runs()) / FOLD_RUNS;
			folded.extend(self.fold(&reader, &*beside, Fold::Debt));
		} else if immutable {
			folded.extend(self.fold(&reader, &*beside, Fold::Immutable));
			self.fold_at = self.runs().saturating_mul(2);
		}
		if (full_compact || tail_candidate)
			&& self.reported.is_empty()
			&& self.pending.is_empty()
			&& let Some(skips) = skips
		{
			if full_compact {
				skips.with_skips(&mut |skip_end| {
					self.compact_delivered_skips(skip_end, &mut folded);
					self.compact_at = self.delivered.runs().saturating_mul(2).max(16);
				});
			} else if let Some(handed) = reader.handed {
				let tail_gaps = [self.delivered.gap_before(handed), self.delivered.gap_after(handed)];
				if tail_gaps.iter().any(Option::is_some) {
					skips.with_skips(&mut |skip_end| {
						for gap in tail_gaps.iter().flatten() {
							self.compact_gap(gap.clone(), skip_end, &mut folded);
						}
					});
				}
			}
		}
		for folded in folded {
			beside.forget(folded);
		}
		// Whatever shrank the record, the next debt-free fold waits for twice what is left.
		self.fold_at = self.fold_at.min(self.runs().saturating_mul(2));
		let bytes = (self.runs() + beside.runs()) * RUN_OVERHEAD;
		self.bill.as_mut().expect("opened above").set(bytes);
	}

	/// Whether the record grew enough since its gaps were last counted that they may be past
	/// [`MAX_GAPS`] now: the caller then looks each of [`Self::gaps`] up for [`Self::judge_gaps`].
	pub(super) fn crowded(&self) -> bool {
		match self.room {
			Room::Within { count_at } => self.runs() > count_at as u64,
			Room::Exceeded => false,
		}
	}

	/// The gaps between the keys this record holds anything of, lowest first, each [`Gap::Open`]
	/// until looked up.
	pub(super) fn gaps(&self) -> Vec<(Range<u64>, Gap)> {
		let end = [
			self.delivered.end(),
			self.reported.last_range_value().map(|(run, _)| run.end),
		]
		.into_iter()
		.flatten()
		.max();
		let (Some(start), Some(end)) = (self.lowest_settled(self.floor), end) else {
			return Vec::new();
		};
		if start >= end {
			return Vec::new();
		}
		(self.delivered.gaps(start..end))
			.flat_map(|gap| self.reported.gaps(&gap).collect::<Vec<_>>())
			.flat_map(|gap| self.pending.gaps(&gap).collect::<Vec<_>>())
			.flat_map(|gap| self.written_off.gaps(&gap).collect::<Vec<_>>())
			.flat_map(|gap| self.skipped.gaps(gap.start..=gap.end - 1))
			.map(|gap| (*gap.start()..*gap.end() + 1, Gap::Open))
			.collect()
	}

	/// The most [`Gap::Open`] gaps this reader may leave: [`MAX_GAPS`].
	fn max_gaps(&self) -> usize {
		#[cfg(test)]
		if let Some(limit) = self.few_gaps {
			return limit;
		}
		MAX_GAPS
	}

	/// Lower the limit [`MAX_GAPS`] sets to `limit`, before the reader settles anything.
	#[cfg(test)]
	pub(crate) fn limit_gaps(&mut self, limit: usize) {
		assert_eq!(self.runs(), 0, "the reader already settled a run");
		self.few_gaps = Some(limit);
		self.room = Room::Within { count_at: limit };
	}

	/// Settle each of `gaps` that is [`Gap::Given`], as a drop to report when the reader
	/// `reports`, and end the reader once more than [`MAX_GAPS`] are [`Gap::Open`]. Otherwise
	/// they are counted again only once the record could hold that many: no sooner than a quarter
	/// larger, so counting costs O(1) amortized per run.
	pub(super) fn judge_gaps(&mut self, gaps: Vec<(Range<u64>, Gap)>, reports: bool, ranges: Option<&Cover>) {
		let mut open = 0;
		for (gap, is) in gaps {
			let outside = self.wire_history
				&& ranges.is_some_and(|ranges| {
					!(gap.end > gap.start
						&& ranges
							.first(gap.start, gap.end - 1)
							.is_some_and(|run| *run.start() <= gap.start && *run.end() >= gap.end - 1))
				});
			match is {
				Gap::Open => open += 1,
				Gap::Held if outside => open += 1,
				Gap::Given if outside => open += 1,
				Gap::Given if reports => self.pending.insert(gap, Pending::own(Hole::Drop)),
				Gap::Given => self.delivered.compact_skip(gap),
				Gap::Held => {}
			}
		}
		let runs = self.runs() as usize;
		self.room = match self.max_gaps().checked_sub(open) {
			Some(left) => Room::Within {
				count_at: runs + left.max(runs / 4),
			},
			None => Room::Exceeded,
		};
	}

	/// End the reader, as a route copy it reads through passed [`MAX_GAPS`].
	pub(super) fn exceed(&mut self) {
		self.room = Room::Exceeded;
	}

	/// Why this record ended its reader, if it did: the reader gave up its own bookkeeping, not
	/// the route or the track, so the same source may serve a fresh subscription.
	pub(super) fn exceeded(&self) -> Option<Error> {
		(self.room == Room::Exceeded).then_some(Error::Stream(StreamError::Cancel))
	}

	/// Retire the gaps the reader's ranges left behind, which nothing settles while they stay
	/// where they are: keys nothing settled, between two that something did, that the ranges
	/// no longer hold, and that nothing owes for a moment (a run given up and not reported
	/// yet, or a miss `beside` still asks). A record keeps as many such gaps as its ranges
	/// hold runs, so a narrowing its reader undoes still offers what it narrowed past, as the
	/// ranges themselves bound; past that, the lowest retire. The record forgets each final
	/// stretch through them outside the ranges, above its handed-out prefix, so a reader whose
	/// ranges keep moving to disjoint groups keeps a record no larger than its ranges' share.
	///
	/// A retired gap was never served nor reported, so settling it would leave ranges that
	/// widen over it again owed a key no group or report ever comes for. Forgetting it, and the
	/// keys around it, asks for the whole stretch afresh instead, as a new reader would: its
	/// gaps are served, and a group handed out there before may be handed out again, which
	/// the same identity makes harmless.
	///
	/// Only a stretch through a retired gap is forgotten, and stale skips stop one: without a
	/// debt, only what can never change folds (see [`Fold::Immutable`]), and a wider budget
	/// still offers a stale skip again. Returns the runs it forgot.
	fn retire(&mut self, reader: &Standing<'_>, beside: &dyn Beside) -> Vec<std::ops::Range<u64>> {
		let Some(ranges) = reader.ranges.as_deref() else {
			return Vec::new();
		};
		// A wire publisher must remember every delivered and reported key for the life of its
		// subscription. Open gaps are bounded by `judge_gaps`; ordinary readers still retire
		// stretches outside their moved ranges below.
		if self.wire_history {
			return Vec::new();
		}
		let gaps = self.walk(reader, beside, u64::MAX, false).gaps;
		// Once each gap has a run to pay for it, the remaining runs cannot change the decision.
		let excess = gaps.len().saturating_sub(ranges.runs(0).take(gaps.len()).count());
		match excess {
			0 => Vec::new(),
			excess => {
				let below = gaps.get(excess).copied().unwrap_or(u64::MAX);
				self.walk(reader, beside, below, true).forgot
			}
		}
	}

	/// Walk each final stretch through the gaps the ranges left behind below `below`, from the
	/// floor up, forgetting each when `fold` says so.
	fn walk(&mut self, reader: &Standing<'_>, beside: &dyn Beside, below: u64, fold: bool) -> Walk {
		let mut walk = Walk::default();
		let retire = Fold::Retire { below };
		let floor = self.final_end(self.floor, reader, beside, retire);
		walk.gaps.extend(&floor.gaps);
		if fold && !floor.gaps.is_empty() {
			walk.forgot.extend(self.forget_outside(self.floor..floor.end, reader));
		}
		let mut from = floor.end.max(self.floor);
		while let Some(start) = self.next_told(from) {
			let stretch = self.final_end(start, reader, beside, retire);
			walk.gaps.extend(&stretch.gaps);
			if fold && !stretch.gaps.is_empty() {
				walk.forgot.extend(self.forget_outside(start..stretch.end, reader));
			}
			from = self.next_after_stretch(start, stretch.end);
		}
		walk
	}

	/// The next key to inspect after `final_end` stopped at `end` from `start`: skips a whole
	/// `Report::Stale(_)` run or `pending` run (stopping at any report within the pending run)
	/// in one step so neither `walk` nor `fold` steps through a wide gap one key at a time.
	fn next_after_stretch(&self, start: u64, end: u64) -> u64 {
		if end > start {
			return end;
		}
		if let Some((run, Report::Stale(_))) = self.reported.get_key_value(&start) {
			return run.end;
		}
		if let Some((run, _)) = self.pending.get_key_value(&start) {
			return self
				.reported
				.overlapping(&(start..run.end))
				.next()
				.map_or(run.end, |(rep, _)| rep.start.max(start.saturating_add(1)));
		}
		start.saturating_add(1)
	}

	/// Forget what the record holds of `stretch` outside the reader's ranges, above the
	/// handed-out prefix: keys the ranges no longer hold, which they ask for afresh should they
	/// cover them again. The prefix stays, as it bills nothing. Returns the runs it forgot.
	fn forget_outside(&mut self, stretch: Range<u64>, reader: &Standing<'_>) -> Vec<Range<u64>> {
		let start = stretch.start.max(self.delivered.floor());
		let Some(ranges) = reader.ranges.as_deref().filter(|_| start < stretch.end) else {
			return Vec::new();
		};
		let forgot: Vec<Range<u64>> = (minus(start..=stretch.end - 1, ranges).into_iter())
			.map(|run| *run.start()..*run.end() + 1)
			.collect();
		for run in &forgot {
			self.delivered.remove(run.clone());
			self.reported.remove(run.clone());
		}
		forgot
	}

	/// Raise the floor over the final prefix: each run from it up to the lowest one that is
	/// not final. Final are the groups handed out, every report, and this reader's own
	/// verdicts. What `beside` gave up counts only for readers without a drop poll. A
	/// reporting reader must report it first. An unreported gap stops this stretch,
	/// but the walk continues at the next settled key.
	///
	/// A reader that started above its floor, as at a sparse-key track's live edge or its
	/// oldest group, never settles the keys below its start, so each final stretch from its
	/// start on folds too, into one handed-out and reported run: from where its ranges start,
	/// or the lowest key it settled when they name none or less. The keys below stay owed,
	/// should a group arrive there or its ranges widen. Folding past each key still owed, as a
	/// miss its fills have yet to answer, bounds what is left by those keys, which the reader's
	/// ask allowance bounds in turn. Returns the runs it folded, below the floor and above.
	///
	/// [`Fold::Immutable`] folds the same way without a debt, but only across what can never
	/// change: it keeps the runs copied from the track's drop set, and stops at each key a
	/// wider budget or range could still offer again.
	fn fold(&mut self, reader: &Standing<'_>, beside: &dyn Beside, fold: Fold) -> Vec<std::ops::Range<u64>> {
		let mut folded = Vec::new();
		if fold == Fold::Debt {
			self.forget_owed(&mut folded);
		}
		let floor = self.final_end(self.floor, reader, beside, fold).end;
		if floor > self.floor {
			self.raise(floor);
			folded.push(0..floor);
		}
		let start_at = self.next_after_stretch(self.floor, self.floor);
		let mut from =
			Some(reader.from.max(self.lowest_settled(start_at).unwrap_or(0))).filter(|from| *from > self.floor);
		while let Some(start) = from {
			// Folded, a stretch costs two runs: only one spanning more is worth it.
			let stretch = self.final_end(start, reader, beside, fold);
			if stretch.runs > 2 {
				self.settle_stretch(start..stretch.end);
				folded.push(start..stretch.end);
			}
			let mut next = self.next_after_stretch(start, stretch.end);
			// Step over a whole run this fold keeps, never one key at a time.
			if fold == Fold::Immutable && stretch.end == start {
				next = next.max(self.reofferable_end(start, beside));
			}
			from = [
				self.delivered.next_settled_from(next),
				self.reported
					.overlapping(&(next..u64::MAX))
					.next()
					.map(|(run, _)| run.start.max(next)),
			]
			.into_iter()
			.flatten()
			.min();
		}
		folded
	}

	/// Under a debt, forget what the record holds only until it is told or offered again: the
	/// runs copied from the track's drop set, and stale write-offs the budget already closed.
	fn forget_owed(&mut self, folded: &mut Vec<Range<u64>>) {
		// The runs copied from the track's drop set go first: the next scan folds in again
		// whatever the track still holds.
		let received: Vec<_> = self
			.pending
			.iter()
			.filter(|(_, pending)| pending.received)
			.map(|(run, _)| run.clone())
			.collect();
		if !received.is_empty() {
			for run in received {
				self.pending.remove(run);
			}
			self.rescan = true;
		}
		// Keys retired below the delivered floor by the delivery budget are already closed in
		// `delivered` and never offered again; under pool debt, drop stale write-offs and
		// given-up misses within them without raising the report floor over unreported keys or
		// discarding stale verdicts for withdrawable/pending gaps.
		let unreported = self.delivered.unreported();
		let closed = self.delivered.floor().min(unreported.end);
		if closed > unreported.start {
			let span = unreported.start..closed;
			let mut protected: Vec<Range<u64>> = self
				.reported
				.overlapping(&span)
				.filter(|(_, report)| matches!(report, Report::Stale(_)))
				.map(|(run, _)| run.start.max(span.start)..run.end.min(span.end))
				.chain(
					self.pending
						.overlapping(&span)
						.filter(|(_, pending)| pending.hole.stale_budget().is_some())
						.map(|(run, _)| run.start.max(span.start)..run.end.min(span.end)),
				)
				.collect();
			protected.sort_unstable_by_key(|run| run.start);
			let mut at = span.start;
			for keep in protected {
				if at < keep.start {
					self.written_off.remove(at..keep.start);
					folded.push(at..keep.start);
				}
				at = at.max(keep.end);
			}
			if at < span.end {
				self.written_off.remove(at..span.end);
				folded.push(at..span.end);
			}
		}
	}

	/// Bridge a single newly formed gap between two delivered runs above `0` if every key in
	/// `gap` is proved skipped right now (O(1) per gap, before the serving cache expires its
	/// skip proof).
	fn compact_gap(&mut self, gap: Range<u64>, skip_end: &dyn Fn(u64) -> Option<u64>, folded: &mut Vec<Range<u64>>) {
		let mut at = gap.start;
		while at < gap.end {
			let Some(next) = skip_end(at).filter(|next| *next > at) else {
				return;
			};
			at = next.min(gap.end);
		}
		self.delivered.compact_skip(gap.clone());
		self.skipped.forget(gap.clone());
		self.written_off.remove(gap.clone());
		folded.push(gap);
	}

	/// Compact fragmented `delivered` runs across declared skips for a non-reporting reader
	/// under pool debt, starting strictly above the `0` prefix and bridging only gaps proved
	/// skipped so `unjudged` keys in surrounding runs stay intact and `self.floor`, `reported`,
	/// and future `poll_drop` calls stay unaffected.
	fn compact_delivered_skips(&mut self, skip_end: &dyn Fn(u64) -> Option<u64>, folded: &mut Vec<Range<u64>>) {
		let mut from = self.delivered.above_gap();
		while let Some(start) = from {
			let mut end = start;
			let mut runs = 0usize;
			let mut gaps = Vec::new();
			let mut last_gaps = 0usize;
			loop {
				if let Some(run_end) = self.delivered.run_end(end) {
					end = run_end;
					runs += 1;
					last_gaps = gaps.len();
				} else if let Some(next) = skip_end(end).filter(|next| *next > end) {
					gaps.push(end..next);
					end = next;
				} else {
					break;
				}
			}
			if runs > 1 {
				for gap in gaps.into_iter().take(last_gaps) {
					self.delivered.compact_skip(gap.clone());
					self.skipped.forget(gap.clone());
					self.written_off.remove(gap.clone());
					folded.push(gap);
				}
			}
			from = self.delivered.next_from(end.max(start + 1));
		}
	}

	/// Settle everything below `floor` for good.
	fn raise(&mut self, floor: u64) {
		self.floor = floor;
		self.delivered.settle_below(floor);
		self.skipped.forget(0..floor);
		self.written_off.remove(0..floor);
		self.pending.remove(0..floor);
		self.reported.remove(0..floor);
	}

	/// Forget everything settled in `run`, even what a fold took for good, so it is handed out
	/// and reported again: a front discarded what this record's reader gave it there.
	pub(super) fn take_back(&mut self, run: Range<u64>) {
		if run.start < self.floor {
			let floor = std::mem::replace(&mut self.floor, run.start);
			self.reported.insert(run.start..floor, Report::Final);
		}
		self.reported.remove(run.clone());
		self.delivered.remove(run);
	}

	/// Settle `stretch` as one handed-out and reported run.
	fn settle_stretch(&mut self, stretch: std::ops::Range<u64>) {
		self.delivered.insert_run(stretch.clone());
		self.skipped.forget(stretch.clone());
		self.written_off.remove(stretch.clone());
		self.reported.insert(stretch, Report::Final);
	}

	/// The lowest key from `key` on that was handed out or reported.
	fn next_told(&self, key: u64) -> Option<u64> {
		let reported = self.reported.overlapping(&(key..u64::MAX)).next();
		[
			self.delivered.next_from(key),
			reported.map(|(run, _)| run.start.max(key)),
		]
		.into_iter()
		.flatten()
		.min()
	}

	/// The lowest key from `key` on that anything in the record holds.
	fn next_held(&self, key: u64) -> Option<u64> {
		let span = key..u64::MAX;
		[
			self.next_told(key),
			self.pending
				.overlapping(&span)
				.next()
				.map(|(run, _)| run.start.max(key)),
			self.written_off.overlapping(&span).next().map(|run| run.start.max(key)),
			self.skipped.next_from(key),
		]
		.into_iter()
		.flatten()
		.min()
	}

	/// One past the gap at `key` the reader's ranges left behind, which the walk from `start`
	/// may settle (see [`Self::retire`]), if `key` starts one.
	fn retirable(&self, key: u64, start: u64, reader: &Standing<'_>, beside: &dyn Beside, below: u64) -> Option<u64> {
		let ranges = reader.ranges.as_deref()?;
		// Only between settled keys: the walk passed one, or starts on a raised floor.
		if key >= below || key == start && (key != self.floor || self.floor == 0) {
			return None;
		}
		let past = self
			.delivered
			.end()
			.max(self.reported.last_range_value().map(|(run, _)| run.end));
		let end = [
			past,
			ranges.first(key, u64::MAX).map(|run| *run.start()),
			self.next_held(key),
			beside.next_held(key),
		]
		.into_iter()
		.flatten()
		.min()?;
		(end > key).then_some(end)
	}

	/// The lowest key from `from` on that anything settled.
	fn lowest_settled(&self, from: u64) -> Option<u64> {
		let span = from..u64::MAX;
		[
			self.delivered.next_settled_from(from),
			self.skipped.next_from(from),
			self.written_off
				.overlapping(&span)
				.next()
				.map(|run| run.start.max(from)),
			self.reported
				.overlapping(&span)
				.next()
				.map(|(run, _)| run.start.max(from)),
		]
		.into_iter()
		.flatten()
		.min()
	}

	/// The final stretch starting at `start`, which ends at `start` itself when its key is not
	/// final, or is the group this read hands out. A retirement counts a gap the reader's
	/// ranges left behind as final too (see [`Self::retire`]).
	fn final_end(&self, start: u64, reader: &Standing<'_>, beside: &dyn Beside, fold: Fold) -> Stretch {
		let mut end = start;
		let mut runs = 0;
		let mut gaps = Vec::new();
		loop {
			let (next, step) = match self.reported.get_key_value(&end) {
				Some((run, Report::Final)) => {
					// Without a debt, a final report holding a key still offered again folds
					// only up to it.
					let stop = match fold {
						Fold::Immutable => self.reofferable(end..run.end, beside),
						_ => None,
					};
					if stop == Some(end) {
						break;
					}
					// Count distinct runs overlapping this reported run up to the folding
					// threshold, so what one coalesced `Report::Final` run holds inside, such as
					// groups served between drops or a verdict per group, compacts under debt.
					let span = end..stop.unwrap_or(run.end);
					let mut extra = self.delivered.count_runs_in(span.clone(), 2);
					if fold == Fold::Debt {
						extra += self.written_off.overlapping(&span).take(2 - extra).count();
						extra += count_runs(&span, 2 - extra, |key| {
							let start = self.skipped.next_from(key)?;
							Some((start, self.skipped.run_end(start)))
						});
						extra += count_runs(&span, 2 - extra, |key| {
							let start = beside.next_held(key)?;
							Some((start, beside.given_up_end(start)))
						});
					}
					(span.end, 1 + extra)
				}
				Some((_, Report::Stale(_))) => break,
				None if self.pending.contains_key(&end) => break,
				None => {
					let local = match fold {
						Fold::Debt => [
							self.delivered.settled_run_end(end),
							self.written_off.get(&end).map(|run| run.end),
							self.skipped.run_end(end),
							// Its wire would never hear of one the drop poll has yet to report.
							beside.given_up_end(end).filter(|_| !reader.reports),
						],
						Fold::Retire { .. } => [self.delivered.run_end(end), None, None, None],
						Fold::Immutable => [self.delivered.settled_run_end(end), None, None, None],
					};
					let Some(run_end) = local.into_iter().flatten().max() else {
						let Fold::Retire { below } = fold else {
							break;
						};
						match self.retirable(end, start, reader, beside, below) {
							Some(next) => {
								gaps.push(end);
								end = next;
								runs += 1;
								continue;
							}
							None => break,
						}
					};
					let run_end = match fold {
						Fold::Immutable => match self.reofferable(end..run_end, beside) {
							Some(stop) if stop == end => break,
							stop => stop.unwrap_or(run_end),
						},
						_ => run_end,
					};
					// A report or a run given up inside it is judged on its own.
					let span = end..run_end;
					let next = [
						self.reported.overlapping(&span).next().map(|(run, _)| run.start),
						self.pending.overlapping(&span).next().map(|(run, _)| run.start),
					]
					.into_iter()
					.flatten()
					.fold(run_end, |run_end, start| run_end.min(start.max(end)));
					(next, 1)
				}
			};
			// The group this read hands out stays above: its publisher has yet to tell its wire
			// of it, and would take one below the floor as told already. So does one it holds,
			// whose report it may still take back.
			let next = [reader.handed, reader.held]
				.into_iter()
				.flatten()
				.filter(|key| end <= *key && *key < next)
				.min()
				.unwrap_or(next);
			if next <= end {
				break;
			}
			end = next;
			runs += step;
		}
		Stretch { end, runs, gaps }
	}
}

/// What only a debt may fold, as a wider budget or range could still offer it again.
impl Record {
	/// The lowest key in `span` a wider budget or range could still offer again: a stale skip
	/// or write-off, a run given up and not reported yet, a key a fold counted as handed out
	/// while no range held it, or a miss `beside` still asks or judged stale.
	fn reofferable(&self, span: Range<u64>, beside: &dyn Beside) -> Option<u64> {
		let from = span.start;
		[
			self.skipped.next_from(from),
			self.written_off
				.overlapping(&(from..u64::MAX))
				.next()
				.map(|run| run.start.max(from)),
			self.pending
				.overlapping(&(from..u64::MAX))
				.next()
				.map(|(run, _)| run.start.max(from)),
			self.delivered.next_unjudged(from).map(|run| run.start),
			beside.next_open(from),
		]
		.into_iter()
		.flatten()
		.filter(|key| *key < span.end)
		.min()
	}

	/// One past the run [`Self::reofferable`] found at `key`, or the next key when that run's
	/// end is unknown, as a miss still asked.
	fn reofferable_end(&self, key: u64, beside: &dyn Beside) -> u64 {
		[
			self.skipped.run_end(key),
			self.written_off.get(&key).map(|run| run.end),
			self.pending.get_key_value(&key).map(|(run, _)| run.end),
			self.delivered
				.next_unjudged(key)
				.filter(|run| run.start == key)
				.map(|run| run.end),
			beside.open_end(key),
		]
		.into_iter()
		.flatten()
		.fold(key.saturating_add(1), u64::max)
	}
}

/// How many runs `next` finds in `span`, up to `limit`: `next(key)` is the lowest held key
/// from `key` on, with one past its run when it knows it.
fn count_runs(span: &Range<u64>, limit: usize, next: impl Fn(u64) -> Option<(u64, Option<u64>)>) -> usize {
	let mut count = 0;
	let mut at = span.start;
	while count < limit
		&& let Some((start, end)) = next(at).filter(|(start, _)| *start < span.end)
	{
		count += 1;
		at = end.filter(|end| *end > start).unwrap_or(start + 1);
	}
	count
}

#[cfg(test)]
mod test;

#[cfg(all(test, feature = "async"))]
mod pressure_model;
