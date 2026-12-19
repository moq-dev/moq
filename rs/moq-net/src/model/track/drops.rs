use super::*;
use crate::clock::Instant;

/// A peer can fragment a track even without an expiry window. Keep the highest final
/// verdicts independently of the media budget, including across eviction of their groups.
/// A late verdict below this window is deliberately forgotten even on insertion.
pub(in super::super) const MAX_FINAL_RUNS: usize = 1024;

/// Publisher deadlines are independent of both coalesced verdicts and idle expiry.
/// Round up from the first insert so contiguous skips cost about 64 dates per lifetime.
#[derive(Default)]
pub(super) struct Fresh {
	pub(super) runs: RangeMap<u64, Instant>,
	anchor: Option<Instant>,
	oldest: Option<Instant>,
	/// Only fresh verdicts below here. An insert or expiry can lower it again.
	pub(super) scan_from: u64,
}

impl Fresh {
	pub(super) fn expired(&self, now: Instant) -> bool {
		self.oldest.is_some_and(|until| until <= now)
	}

	pub(super) fn prune(&mut self, now: Instant) {
		if !self.expired(now) {
			return;
		}
		self.oldest = None;
		let mut expired = Vec::new();
		for (run, &until) in self.runs.iter() {
			if until <= now {
				self.scan_from = self.scan_from.min(run.start);
				expired.push(run.clone());
			} else {
				self.oldest = Some(self.oldest.map_or(until, |old| old.min(until)));
			}
		}
		for run in expired {
			self.runs.remove(run);
		}
	}

	/// Find the lowest unprotected part of a verdict. A long Max Age can keep
	/// many thousands of runs fresh. Don't rescan that prefix on every append.
	pub(super) fn victim<'a>(
		&mut self,
		runs: impl Iterator<Item = &'a ops::Range<u64>>,
		kept: u64,
		answer: Option<(&ops::Range<u64>, u64)>,
	) -> Option<ops::Range<u64>> {
		let mut first = None;
		let mut fallback = None;
		for mut gap in runs
			.flat_map(|run| self.runs.gaps(run))
			.take_while(|gap| gap.start < kept)
		{
			first.get_or_insert(gap.start);
			gap.end = gap.end.min(kept);
			if let Some((span, key)) = answer
				&& gap.start < span.end
				&& gap.end > span.start
			{
				// A fill wider than the window still evicts its own older answers.
				if !gap.contains(&key) {
					fallback.get_or_insert(gap);
				}
				continue;
			}
			fallback = Some(gap);
			break;
		}
		self.scan_from = first.unwrap_or(kept);
		fallback
	}

	pub(super) fn protect(&mut self, run: ops::Range<u64>, now: Instant, age: Duration, arrived: Option<Instant>) {
		self.prune(now);
		let until = match arrived {
			// Evicting a finished group cannot extend its original lifetime.
			Some(at) => at.saturating_add(age),
			None => {
				let bucket = (age / 64).max(Duration::from_millis(1)).as_nanos();
				let elapsed = (now - *self.anchor.get_or_insert(now)).as_nanos();
				let padding = (bucket - elapsed % bucket) % bucket;
				now.saturating_add(age)
					.saturating_add(Duration::from_nanos(padding as u64))
			}
		};
		if until > now {
			self.insert(run, until);
		}
	}

	fn insert(&mut self, run: ops::Range<u64>, until: Instant) {
		self.runs.insert(run, until);
		self.oldest = Some(self.oldest.map_or(until, |old| old.min(until)));
	}

	/// A skip changing hands keeps each part's original deadline.
	pub(super) fn transfer(&mut self, run: &ops::Range<u64>, to: &mut Self, now: Instant) {
		self.prune(now);
		to.prune(now);
		to.scan_from = to.scan_from.min(run.start);
		for (held, &until) in self.runs.overlapping(run) {
			to.insert(held.start.max(run.start)..held.end.min(run.end), until);
		}
		self.runs.remove(run.clone());
	}
}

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
	/// Coalesced withdrawable stale runs. Pressure can seek past all final verdicts.
	pub(super) old: RangeSet<u64>,
	/// Number of verdicts in `map` covered by `gone`, including a pre-07 drop with no budget.
	pub(super) finals: usize,
	/// Bumped on every insert or removal in `map`, so a cursor rescans it only after a change.
	pub(super) revision: u64,
	/// Bumped whenever a stale run leaves `map` or another verdict replaces it, so a front's
	/// reader rechecks the received stale runs it queued only after one may be gone.
	pub(super) stale_revision: u64,
	pub(super) changes: ledger::Changes,
	/// Expiry ticks rounded to a quarter window. Keep the two kinds separate so a
	/// refresh can split an expiry entry without charging a final run to the pool.
	pub(super) born: RangeMap<u64, u64>,
	/// A finite publisher Max Age protects fresh skips independently of idle expiry.
	pub(super) fresh: Fresh,
	old_born: RangeMap<u64, u64>,
	/// Lower bound on the next expiry in either index.
	pub(super) oldest: Option<u64>,
	/// Only stale verdicts and their expiry entries can pay eviction debt.
	pub(super) bill: cache::Extra,
	/// The runs reclaimed from `map`, for readers that judged them to judge again.
	pub(super) forgotten: miss::Forgotten,
}

impl Drops {
	/// Update `groups` to `hole` (or remove it when `None`), keeping the coalesced key sets,
	/// change index, expiry schedule, revision counters, and pool bill aligned.
	pub(super) fn change(&mut self, groups: ops::Range<u64>, hole: Option<Hole>, pool: &cache::Pool) {
		let before = self.bill.size();
		// A disjoint append touches no neighbours and needs no overlapping scans.
		let at_tail = hole.is_some()
			&& self
				.map
				.last_range_value()
				.is_none_or(|(last, _)| groups.start > last.end);
		let mut affected = groups.clone();
		if !at_tail {
			let touching = groups.start.saturating_sub(1)..groups.end.saturating_add(1);
			let mut stale_removed = false;
			for (run, held) in self.map.overlapping(&touching) {
				self.changes.remove(run.start);
				self.finals -= usize::from(held.stale_budget().is_none());
				stale_removed |= held.stale_budget().is_some() && run.start < groups.end && groups.start < run.end;
				affected.start = affected.start.min(run.start);
				affected.end = affected.end.max(run.end);
			}
			if stale_removed && hole.as_ref().is_none_or(|hole| hole.stale_budget().is_none()) {
				self.stale_revision += 1;
			}
		}
		match hole {
			Some(hole) => {
				self.fresh.scan_from = self.fresh.scan_from.min(groups.start);
				let (index, other, born, other_born) = match hole.stale_budget() {
					Some(_) => (&mut self.old, &mut self.gone, &mut self.old_born, &mut self.born),
					None => (&mut self.gone, &mut self.old, &mut self.born, &mut self.old_born),
				};
				index.insert(groups.clone());
				if !at_tail {
					other.remove(groups.clone());
					other_born.remove(groups.clone());
				}
				let max_ticks = pool.expiry_ticks();
				if max_ticks != u64::MAX {
					let quarter = (max_ticks / 4).max(1);
					let expires = (pool.now() / quarter)
						.saturating_add(1)
						.saturating_mul(quarter)
						.saturating_add(max_ticks);
					born.insert(groups.clone(), expires);
					self.oldest = Some(self.oldest.map_or(expires, |oldest| oldest.min(expires)));
				}
				if at_tail {
					self.finals += usize::from(hole.stale_budget().is_none());
					self.changes.insert(groups.clone());
				}
				self.map.insert(groups.clone(), hole);
				self.keys.insert(groups);
			}
			None => {
				self.map.remove(groups.clone());
				self.keys.remove(groups.clone());
				self.gone.remove(groups.clone());
				self.old.remove(groups.clone());
				self.fresh.runs.remove(groups.clone());
				self.born.remove(groups.clone());
				self.old_born.remove(groups);
			}
		}
		if !at_tail {
			for (run, hole) in self.map.overlapping(&affected) {
				self.changes.insert(run.clone());
				self.finals += usize::from(hole.stale_budget().is_none());
			}
		}
		let after = (self.map.len() - self.finals) as u64 * RUN_OVERHEAD + self.old_born.len() as u64 * BORN_OVERHEAD;
		if after > before {
			self.bill.add(after - before);
		} else if after < before {
			self.bill.sub(before - after);
		}
		self.revision += 1;
	}

	/// Whether an unbounded pool needs to trim stale hints.
	pub(super) fn stale_over_cap(&self) -> bool {
		(self.map.len() - self.finals).max(self.old_born.len()) > ledger::MAX_RUNS
	}

	/// Expiry entries for both final and withdrawable verdicts.
	pub(super) fn expiries(&self) -> impl Iterator<Item = (&ops::Range<u64>, &u64)> {
		self.born.iter().chain(self.old_born.iter())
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
		let due = self
			.born
			.overlapping(&runs)
			.chain(self.old_born.overlapping(&runs))
			.map(|(_, expires)| *expires)
			.min();
		if let Some(due) = due {
			self.oldest = Some(self.oldest.map_or(due, |oldest| oldest.min(due)));
		}
	}
}
