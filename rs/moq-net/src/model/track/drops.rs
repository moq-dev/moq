use super::*;

/// The final runs (skips and drops) a track keeps through any pool pressure, the newest: a
/// reader yet to report one never asks for its keys again, so shedding it loses it downstream
/// for good. Small, about 20 KiB a track at [`RUN_OVERHEAD`] and [`BORN_OVERHEAD`] each; past
/// it pressure sheds the lowest, and [`ledger::MAX_RUNS`] bounds the set with no pool to bill.
pub(super) const FINAL_FLOOR: usize = 64;

/// Keys the upstream publisher or producer gave up, together with their change index, expiry
/// timestamps, pool billing, and reclaimed-run ledger.
#[derive(Default)]
pub(super) struct Drops {
	/// Keys the upstream publisher gave up, with why: an incoming SUBSCRIBE_SKIP or
	/// SUBSCRIBE_DROP, or a producer cut. Kept apart from the cache so reclaiming a slot
	/// cannot erase a disposition a relay must forward, and as ranges so a wide one costs
	/// one entry.
	pub(super) map: RangeMap<u64, Hole>,
	/// The keys in `map`, whatever the reason, as coalesced runs, so whether drops cover a
	/// span is one lookup rather than a walk of every run in it.
	pub(super) keys: RangeSet<u64>,
	/// The keys in `map` no budget takes back, skips and final drops, as coalesced runs: a
	/// stale drop says nothing of a reader wider than the budget it was judged under.
	pub(super) gone: RangeSet<u64>,
	/// The keys in `map` held as [`Hole::Old`], as coalesced runs, so pressure finds the stale
	/// runs it sheds first in one lookup rather than a walk past every final one.
	pub(super) old: RangeSet<u64>,
	/// How many runs of `map` are final: a [`Hole::Skip`] or [`Hole::Drop`].
	pub(super) finals: usize,
	/// Bumped on every insert or removal in `map`, so a cursor rescans it only after a change.
	pub(super) revision: u64,
	/// Bumped whenever a stale run leaves `map` or another verdict replaces it, so a front's
	/// reader rechecks the received stale runs it queued only after one may be gone.
	pub(super) stale_revision: u64,
	pub(super) changes: ledger::Changes,
	/// The pool tick past which each run of `map` outlives the pool's expiry window, as of
	/// when it was last given up, rounded up to a quarter of the window so runs given up
	/// together stay one entry. Empty when the pool has no expiry.
	pub(super) born: RangeMap<u64, u64>,
	/// At most the lowest tick in `born`, so an expiry scan finds nothing to forget
	/// without walking it.
	pub(super) oldest: Option<u64>,
	/// What `map` and `born` bill to the pool: [`RUN_OVERHEAD`] and [`BORN_OVERHEAD`]
	/// per entry. Paying eviction debt sheds the lowest stale runs, then the lowest final ones
	/// past [`FINAL_FLOOR`], and the expiry scan forgets those older than the pool's window;
	/// either leaves their keys unknown again.
	pub(super) bill: cache::Extra,
	/// The runs reclaimed from `map`, for readers that judged them to judge again.
	pub(super) forgotten: miss::Forgotten,
}

impl Drops {
	/// Update `groups` to `hole` (or remove it when `None`), keeping the coalesced key sets,
	/// change index, expiry schedule, revision counters, and pool bill aligned.
	pub(super) fn change(&mut self, groups: ops::Range<u64>, hole: Option<Hole>, pool: &cache::Pool) {
		let entries = |drops: &Self| drops.map.len() as u64 * RUN_OVERHEAD + drops.born.len() as u64 * BORN_OVERHEAD;
		let before = entries(self);
		// Fast path: appending a new disjoint run past the highest existing drop touches no prior
		// run, skipping three overlapping scans on `map`.
		let at_tail = hole.is_some()
			&& self
				.map
				.last_range_value()
				.is_none_or(|(last, _)| groups.start > last.end);
		if at_tail {
			let hole = hole.expect("checked above");
			if hole.stale_budget().is_none() {
				self.gone.insert(groups.clone());
			}
			// Disjoint from every run, so it coalesces with none.
			match hole {
				Hole::Old { .. } => self.old.insert(groups.clone()),
				Hole::Skip | Hole::Drop => self.finals += 1,
			}
			self.map.insert(groups.clone(), hole);
			self.keys.insert(groups.clone());
			let max_ticks = pool.expiry_ticks();
			if max_ticks != u64::MAX {
				let quarter = (max_ticks / 4).max(1);
				let now = pool.now();
				let expires = (now / quarter)
					.saturating_add(1)
					.saturating_mul(quarter)
					.saturating_add(max_ticks);
				self.born.insert(groups.clone(), expires);
				self.oldest = Some(self.oldest.map_or(expires, |oldest| oldest.min(expires)));
			}
			self.changes.insert(groups);
			let after = entries(self);
			self.bill.add(after - before);
			self.revision += 1;
			return;
		}
		if hole.as_ref().is_none_or(|hole| hole.stale_budget().is_none())
			&& self
				.map
				.overlapping(&groups)
				.any(|(_, held)| held.stale_budget().is_some())
		{
			self.stale_revision += 1;
		}
		let touching = groups.start.saturating_sub(1)..groups.end.saturating_add(1);
		let mut affected = touching.clone();
		// The runs a change can split, replace, or coalesce are every one overlapping `touching`
		// before it and every one overlapping `affected` after it, so they recount `finals`.
		let mut replaced = 0;
		for (run, hole) in self.map.overlapping(&touching) {
			self.changes.remove(run.start);
			replaced += usize::from(!matches!(hole, Hole::Old { .. }));
			affected.start = affected.start.min(run.start);
			affected.end = affected.end.max(run.end);
		}
		// Whole-map lengths: a coalesced run can span many expiry entries, which a count over
		// the affected span would scan on every change.
		match hole {
			Some(hole) => {
				match hole.stale_budget() {
					Some(_) => self.gone.remove(groups.clone()),
					None => self.gone.insert(groups.clone()),
				}
				match hole {
					Hole::Old { .. } => self.old.insert(groups.clone()),
					Hole::Skip | Hole::Drop => self.old.remove(groups.clone()),
				}
				self.map.insert(groups.clone(), hole);
				self.keys.insert(groups.clone());
				let max_ticks = pool.expiry_ticks();
				if max_ticks != u64::MAX {
					// Rounded up to a quarter of the window, so a run is forgotten no sooner
					// than the window after it was given up.
					let quarter = (max_ticks / 4).max(1);
					let now = pool.now();
					let expires = (now / quarter)
						.saturating_add(1)
						.saturating_mul(quarter)
						.saturating_add(max_ticks);
					self.born.insert(groups, expires);
					self.oldest = Some(self.oldest.map_or(expires, |oldest| oldest.min(expires)));
				}
			}
			None => {
				self.map.remove(groups.clone());
				self.keys.remove(groups.clone());
				self.gone.remove(groups.clone());
				self.old.remove(groups.clone());
				self.born.remove(groups);
			}
		}
		let mut finals = 0;
		for (run, hole) in self.map.overlapping(&affected) {
			self.changes.insert(run.clone());
			finals += usize::from(!matches!(hole, Hole::Old { .. }));
		}
		self.finals = self.finals - replaced + finals;
		let after = entries(self);
		if after > before {
			self.bill.add(after - before);
		} else {
			self.bill.sub(before - after);
		}
		self.revision += 1;
	}

	/// Entries past [`ledger::MAX_RUNS`] in `map` or `born`, which a flood of disjoint runs
	/// grows where the pool bills nothing to pay for them.
	pub(super) fn over_cap(&self) -> bool {
		self.map.len().max(self.born.len()) > ledger::MAX_RUNS
	}

	/// Whether a run of the drop set may have outlived the pool's expiry window by `now`.
	pub(super) fn expired(&self, now: u64) -> bool {
		self.oldest.is_some_and(|expires| now >= expires)
	}

	/// Date the oldest run in `runs` that the expiry scan previously skipped so the next scan
	/// finds it.
	pub(super) fn rearm(&mut self, runs: ops::Range<u64>) {
		if runs.is_empty() {
			return;
		}
		let due = self.born.overlapping(&runs).map(|(_, expires)| *expires).min();
		if let Some(due) = due {
			self.oldest = Some(self.oldest.map_or(due, |oldest| oldest.min(due)));
		}
	}
}
