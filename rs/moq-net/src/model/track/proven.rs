//! What a ranked read already proved stale, so the next read passes over it.

use std::collections::BTreeMap;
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
	judged: BTreeMap<Duration, Judged>,
	/// What the runs were judged against, `None` before the first read.
	basis: Option<Basis>,
}

/// The runs proven stale under one budget.
#[derive(Default)]
struct Judged {
	runs: RangeInclusiveSet<u64>,
	/// Whether a range judged under the budget in the read under way.
	used: bool,
}

/// What a stale verdict rests on beyond the clock: a group's successors, the edge, and which
/// groups a read takes.
pub(super) struct Basis {
	/// Position in the track's recent changes when these runs were judged.
	pub(super) changed: usize,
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
	/// Whether the window and edges still support the same verdicts.
	fn holds(&self, now: &Self) -> bool {
		same(&self.servable, &now.servable)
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
	/// A new successor can restart the wall clock below it. A failed one can also
	/// remove a timestamp across empty groups. A preceding stamped group bounds
	/// both effects, provided the reader serves it too.
	pub(super) fn rebase(&mut self, state: &super::TrackState, basis: Basis, changes: super::cache::Changes) {
		if let Some(then) = &self.basis {
			let from = then.changed;
			if !then.holds(&basis) || from > changes.count || changes.count - from > changes.keys.len() {
				self.clear();
			} else {
				for n in from..changes.count {
					let key = changes.keys[n % changes.keys.len()];
					let below = state.live(..key).next_back().filter(|(k, slot)| {
						basis.servable.contains(**k)
							&& slot.succeeds() && (state.timescale().is_none()
							|| (slot.group.is_started() && state.started_at(slot).is_some()))
					});
					self.forget(below.map_or(0, |(&k, _)| k)..=key);
				}
			}
		}
		for judged in self.judged.values_mut() {
			judged.used = false;
		}
		self.basis = Some(basis);
	}

	/// The runs proven stale under `budget`.
	pub(super) fn under(&mut self, budget: Duration) -> &mut RangeInclusiveSet<u64> {
		let judged = self.judged.entry(budget).or_default();
		judged.used = true;
		&mut judged.runs
	}

	/// Drop proofs for budgets no range judged under this time.
	pub(super) fn settle(&mut self) {
		self.judged.retain(|_, judged| judged.used && !judged.runs.is_empty());
	}

	/// Judge `keys` again: a group there is unread anew.
	pub(super) fn forget(&mut self, keys: ops::RangeInclusive<u64>) {
		for judged in self.judged.values_mut() {
			judged.runs.remove(keys.clone());
		}
	}

	/// Judge every key again.
	pub(super) fn clear(&mut self) {
		self.judged.clear();
		self.basis = None;
	}
}
