//! What a ranked read already proved stale, so the next read passes over it.

use std::ops;
use std::sync::Arc;
use std::time::Duration;

use rangemap::RangeInclusiveSet;

use super::cursor::{PresentationEdge, Servable};

/// The key runs a ranked read ([`super::Pick::Ranked`]) found holding nothing a budget still
/// wants, per budget, so the next read passes over them rather than judging each group there
/// again: a backlog stale for one range and owed to another costs each group one look while it
/// drains, not one per read.
///
/// A run holds every unread group in it as of its judging. A stale verdict only hardens as the
/// clock and the edge move on, so a run stands until something that could soften a verdict or
/// add an unread group changes: [`Basis`] catches the first, and the cursor forgets a run's keys
/// as it owes them anew.
#[derive(Default)]
pub(super) struct Proven {
	/// What each budget a range judged under proved.
	judged: Vec<Judged>,
	/// What the runs were judged against, `None` before the first read.
	basis: Option<Basis>,
	/// The newest group found stale since the runs were last cleared.
	newest: Option<u64>,
	/// Whether [`Self::newest`] has a successor: until it does, the next landing gives it one.
	bounded: bool,
}

/// The runs proven stale under one budget.
struct Judged {
	budget: Duration,
	runs: RangeInclusiveSet<u64>,
	/// Whether a range judged under the budget in the read under way.
	used: bool,
}

/// What a stale verdict rests on beyond the clock: a group's successors, the edge, and which
/// groups a read takes.
pub(super) struct Basis {
	/// How many of the track's groups failed: a failed successor hands its clock to a later one.
	pub(super) failed: u64,
	/// [`super::TrackState::reshaped`]: a group landing below the newest restarts the clock
	/// of the groups under it, and a fetched head makes an unread group of one that was not.
	pub(super) reshaped: u64,
	/// How many groups landed in all, which counts only while the newest group proven stale
	/// has no successor.
	pub(super) landed: usize,
	/// The groups that count as successors and edges.
	pub(super) servable: Servable,
	/// The floor below which a finite budget finds every group stale.
	pub(super) floor: Option<u64>,
	/// Whether the cache serves the window, so owed groups are unread ones.
	pub(super) owed: bool,
	/// The edge the verdicts measured against, which softens them only by moving back.
	pub(super) edge: Option<PresentationEdge>,
	/// The whole track's edge, as [`Self::edge`].
	pub(super) whole: Option<PresentationEdge>,
}

impl Basis {
	/// Whether every verdict judged against `self` still holds against `now`, given whether
	/// the newest group proven stale was `bounded` by a successor.
	fn holds(&self, now: &Self, bounded: bool) -> bool {
		self.failed == now.failed
			&& self.reshaped == now.reshaped
			&& (bounded || self.landed == now.landed)
			&& same(&self.servable, &now.servable)
			&& self.floor == now.floor
			&& self.owed == now.owed
			&& ahead(self.edge, now.edge)
			&& ahead(self.whole, now.whole)
	}
}

/// Whether `a` and `b` are the same servable groups, the window's snapshot compared only
/// when it was taken again.
fn same(a: &Servable, b: &Servable) -> bool {
	match (a, b) {
		(Servable::Runs(a), Servable::Runs(b)) if Arc::ptr_eq(a, b) => true,
		_ => a == b,
	}
}

/// Whether edge `now` is no further back than `then`.
fn ahead(then: Option<PresentationEdge>, now: Option<PresentationEdge>) -> bool {
	match (then, now) {
		(None, _) => true,
		(Some(_), None) => false,
		(Some(then), Some(now)) => now.key >= then.key && now.timestamp >= then.timestamp,
	}
}

impl Proven {
	/// Judge against `basis` from now on, forgetting every run when it undoes a verdict.
	pub(super) fn rebase(&mut self, basis: Basis) {
		if self
			.basis
			.as_ref()
			.is_some_and(|then| !then.holds(&basis, self.bounded))
		{
			self.clear();
		}
		for judged in &mut self.judged {
			judged.used = false;
		}
		self.basis = Some(basis);
	}

	/// The runs proven stale under `budget`.
	pub(super) fn under(&mut self, budget: Duration) -> &mut RangeInclusiveSet<u64> {
		let at = match self.judged.iter().position(|judged| judged.budget == budget) {
			Some(at) => at,
			None => {
				self.judged.push(Judged {
					budget,
					runs: RangeInclusiveSet::new(),
					used: false,
				});
				self.judged.len() - 1
			}
		};
		let judged = &mut self.judged[at];
		judged.used = true;
		&mut judged.runs
	}

	/// End a read that found `stale` the newest group stale, if any: keep only the runs of the
	/// budgets its ranges judged under, and settle what the next read checks of the landings,
	/// `successor` saying whether the group at a key has one.
	pub(super) fn settle(&mut self, stale: Option<u64>, successor: impl FnOnce(u64) -> bool) {
		self.judged.retain(|judged| judged.used && !judged.runs.is_empty());
		self.newest = match self.judged.is_empty() {
			true => None,
			false => self.newest.max(stale),
		};
		self.bounded = self.newest.is_none_or(successor);
	}

	/// Judge `keys` again: a group there is unread anew.
	pub(super) fn forget(&mut self, keys: ops::RangeInclusive<u64>) {
		for judged in &mut self.judged {
			judged.runs.remove(keys.clone());
		}
	}

	/// Judge every key again.
	pub(super) fn clear(&mut self) {
		self.judged.clear();
		self.newest = None;
	}
}
