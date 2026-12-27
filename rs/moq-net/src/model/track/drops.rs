use super::*;
use crate::clock::Instant;
use crate::util::{WindowMap, WindowSet};

/// A peer can fragment a track even without an expiry window. Keep the highest final
/// verdicts independently of the media budget, including across eviction of their groups.
/// A late verdict below this window is deliberately forgotten even on insertion.
pub(crate) const MAX_FINAL_RUNS: usize = 1024;

/// Publisher deadlines are independent of both coalesced verdicts and idle expiry.
/// Round up from the first insert so contiguous skips cost about 64 dates per lifetime.
#[derive(Default)]
pub(super) struct Fresh {
	pub(super) runs: WindowMap<Instant>,
	/// Ranges grouped by expiry deadline so [`Self::prune`] touches only expired buckets
	/// instead of scanning every fresh run. Rebuilt when overwritten/removed entries accumulate.
	by_expiry: BTreeMap<Instant, Vec<ops::Range<u64>>>,
	queued: usize,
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
		let mut expired = Vec::new();
		while self.by_expiry.first_key_value().is_some_and(|(&until, _)| until <= now) {
			let (_, ranges) = self.by_expiry.pop_first().expect("checked non-empty");
			self.queued = self.queued.saturating_sub(ranges.len());
			for range in ranges {
				expired.clear();
				for (run, &held) in self.runs.overlapping(&range) {
					if held <= now {
						let cut = run.start.max(range.start)..run.end.min(range.end);
						self.scan_from = self.scan_from.min(cut.start);
						expired.push(cut);
					}
				}
				for cut in expired.drain(..) {
					self.runs.remove(cut);
				}
			}
		}
		if self.runs.is_empty() {
			self.by_expiry.clear();
			self.queued = 0;
			self.oldest = None;
		} else {
			self.oldest = self.by_expiry.first_key_value().map(|(&until, _)| until);
		}
	}

	pub(super) fn remove(&mut self, run: ops::Range<u64>) {
		if self.runs.is_empty() {
			return;
		}
		self.runs.remove(run);
		if self.runs.is_empty() {
			self.by_expiry.clear();
			self.queued = 0;
			self.oldest = None;
		}
	}

	fn compact_expiry(&mut self) {
		self.by_expiry.clear();
		self.queued = 0;
		for (run, &until) in self.runs.iter() {
			let bucket = self.by_expiry.entry(until).or_default();
			if let Some(last) = bucket.last_mut()
				&& last.end == run.start
			{
				last.end = run.end;
			} else {
				bucket.push(run.clone());
				self.queued += 1;
			}
		}
		self.oldest = self.by_expiry.first_key_value().map(|(&until, _)| until);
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
		let bucket = self.by_expiry.entry(until).or_default();
		if let Some(last) = bucket.last_mut()
			&& last.end == run.start
		{
			last.end = run.end;
		} else {
			bucket.push(run.clone());
			self.queued += 1;
		}
		self.runs.insert(run, until);
		self.oldest = Some(self.oldest.map_or(until, |old| old.min(until)));
		if self.queued > self.runs.len().saturating_mul(2).saturating_add(64) {
			self.compact_expiry();
		}
	}

	/// A skip changing hands keeps each part's original deadline.
	pub(super) fn transfer(&mut self, run: &ops::Range<u64>, to: &mut Self, now: Instant) {
		to.scan_from = to.scan_from.min(run.start);
		if self.runs.is_empty() {
			return;
		}
		self.prune(now);
		if self.runs.is_empty() {
			return;
		}
		let mut moved = false;
		for (held, &until) in self.runs.overlapping(run) {
			if !moved {
				to.prune(now);
				moved = true;
			}
			to.insert(held.start.max(run.start)..held.end.min(run.end), until);
		}
		if moved {
			self.remove(run.clone());
		}
	}
}

/// A verdict the track carries in full: every key given up as `hole`, skipped, or finished here.
struct Verdict {
	groups: ops::Range<u64>,
	hole: Hole,
	/// When its runs expire, `None` when they never do.
	expires: Option<u64>,
}

/// Keys the upstream publisher or producer gave up, together with their change index, expiry
/// timestamps, pool billing, and reclaimed-run ledger.
///
/// Every index is a flat window rather than a B-tree: a feed with sparse timestamps skips the
/// keys between any two groups, so each group adds a run at the top of every index and, once
/// [`MAX_FINAL_RUNS`] fill up, trims one at the bottom. A received copy holds at most that many
/// final runs and [`ledger::MAX_RUNS`] stale ones, which bounds what a run in the middle shifts.
#[derive(Default)]
pub(super) struct Drops {
	/// The last verdict that left nothing more to record, so repeating it costs a comparison
	/// however many finished groups it names. Only the last one, never a history. Locked on its
	/// own, since writing the track's state wakes its readers.
	last: Mutex<Option<Verdict>>,
	/// Keys the upstream publisher gave up, with why: an incoming SUBSCRIBE_SKIP or
	/// SUBSCRIBE_DROP, or a producer cut. Kept apart from the cache so reclaiming a slot
	/// cannot erase a disposition a relay must forward, and as ranges so a wide one costs
	/// one entry.
	pub(super) map: WindowMap<Hole>,
	/// The keys in `map` no budget takes back, skips and final drops, as coalesced runs: a
	/// stale drop says nothing of a reader wider than the budget it was judged under.
	pub(super) gone: WindowSet,
	/// Coalesced union of `gone` and `old`, materialized lazily on the first stale drop and
	/// cleared only once `map` empties, so `cover` stays O(log n) and a track with only final
	/// drops pays nothing for it.
	keys: Option<WindowSet>,
	/// Coalesced withdrawable stale runs. Pressure can seek past all final verdicts.
	pub(super) old: WindowSet,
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
	pub(super) born: WindowMap<u64>,
	/// A finite publisher Max Age protects fresh skips independently of idle expiry.
	pub(super) fresh: Fresh,
	old_born: WindowMap<u64>,
	/// Lower bound on the next expiry in either index.
	pub(super) oldest: Option<u64>,
	/// Only stale verdicts and their expiry entries can pay eviction debt.
	pub(super) bill: cache::Extra,
	/// The runs reclaimed from `map`, for readers that judged them to judge again.
	pub(super) forgotten: miss::Forgotten,
	/// Of the skips reclaimed from a received copy's `map`, the end of the highest and the latest
	/// revision any was recorded at: all [`TrackState::skipped_since`] keeps of them.
	pub(super) forgotten_skips: Option<(u64, u64)>,
	/// The groups the session's answers name, whose skips [`TrackState::skipped_since`] knows exactly
	/// from then on, even once reclaimed. Locked on its own, as [`Self::last`] is.
	watched: Mutex<BTreeMap<u64, Skipped>>,
}

/// When a group was skipped, as far as the drop set can say.
#[derive(Clone, Copy)]
struct Skipped {
	/// The latest revision it may have been skipped at, 0 for none.
	at: u64,
	/// Whether it was skipped for certain, which is final. Otherwise only a skip since reclaimed may have
	/// named it.
	certain: bool,
}

impl Drops {
	/// Whether `key` may have been skipped after `revision`; see [`TrackState::skipped_since`].
	pub(super) fn skipped_since(&self, key: u64, revision: u64) -> bool {
		let watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
		let skipped = watched.get(&key).copied().unwrap_or_else(|| self.skipped(key));
		skipped.at > revision
	}

	/// What the runs left say of `key`: one says only when it last changed.
	fn skipped(&self, key: u64) -> Skipped {
		match self.map.get_key_value(&key) {
			Some((run, Hole::Skip)) => Skipped {
				at: self.changes.at(run.start).unwrap_or(0),
				certain: true,
			},
			_ => Skipped {
				at: (self.forgotten_skips).map_or(0, |(end, recorded)| if key < end { recorded } else { 0 }),
				certain: false,
			},
		}
	}

	/// Watch exactly `groups` from here on, keeping what is known of those already watched.
	pub(super) fn watch_skips(&self, groups: impl IntoIterator<Item = u64>) {
		let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
		*watched = groups
			.into_iter()
			.map(|key| (key, watched.get(&key).copied().unwrap_or_else(|| self.skipped(key))))
			.collect();
	}

	/// The contiguous dropped span covering `key`, whatever the reason.
	pub(super) fn cover(&self, key: u64) -> Option<ops::Range<u64>> {
		match &self.keys {
			Some(keys) => keys.get(&key).cloned(),
			None => self.gone.get(&key).cloned(),
		}
	}

	/// When a run given up now expires, rounded up to a quarter window. `None` when none does.
	fn expiry(pool: &cache::Pool) -> Option<u64> {
		let max_ticks = pool.expiry_ticks();
		if max_ticks == u64::MAX {
			return None;
		}
		let quarter = (max_ticks / 4).max(1);
		let next = (pool.now() / quarter).saturating_add(1).saturating_mul(quarter);
		Some(next.saturating_add(max_ticks))
	}

	/// Whether giving `groups` up as `hole` now repeats the [last](Self::remember) verdict.
	pub(super) fn repeats(&self, groups: &ops::Range<u64>, hole: &Hole, pool: &cache::Pool) -> bool {
		let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
		last.as_ref().is_some_and(|last| {
			last.hole == *hole
				&& last.groups.start <= groups.start
				&& groups.end <= last.groups.end
				&& last.expires >= Self::expiry(pool)
		})
	}

	/// Remember that the track carries `hole` on `groups` in full.
	pub(super) fn remember(&self, groups: ops::Range<u64>, hole: Hole, pool: &cache::Pool) {
		*self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Verdict {
			groups,
			hole,
			expires: Self::expiry(pool),
		});
	}

	/// Forget the last verdict if it names any of `groups`, whose runs or cached groups change.
	pub(super) fn forget_last(&mut self, groups: &ops::Range<u64>) {
		let last = self.last.get_mut().unwrap_or_else(PoisonError::into_inner);
		if last
			.as_ref()
			.is_some_and(|last| last.groups.start < groups.end && groups.start < last.groups.end)
		{
			*last = None;
		}
	}

	/// The parts of `groups` giving them up as `hole` now would change: neither skipped, nor
	/// carrying `hole` for as long as saying it now keeps it.
	pub(super) fn unnamed(&self, groups: ops::Range<u64>, hole: &Hole, pool: &cache::Pool) -> RangeSet<u64> {
		let mut left = RangeSet::new();
		if groups.is_empty() {
			return left;
		}
		left.insert(groups.clone());
		let born = match hole.stale_budget() {
			Some(_) => &self.old_born,
			None => &self.born,
		};
		let expires = Self::expiry(pool);
		for (run, given) in self.map.overlapping(&groups) {
			let run = run.start.max(groups.start)..run.end.min(groups.end);
			match expires {
				_ if *given == Hole::Skip => left.remove(run),
				_ if given != hole => {}
				None => left.remove(run),
				Some(expires) => {
					for (dated, _) in born.overlapping(&run).filter(|(_, at)| **at >= expires) {
						left.remove(dated.start.max(run.start)..dated.end.min(run.end));
					}
				}
			}
		}
		left
	}

	/// Update `groups` to `hole` (or remove it when `None`), keeping the coalesced key sets,
	/// change index, expiry schedule, revision counters, and pool bill aligned.
	pub(super) fn change(&mut self, groups: ops::Range<u64>, hole: Option<Hole>, pool: &cache::Pool) {
		self.forget_last(&groups);
		// Reclaiming one exact final run (the steady-state trim path) touches no neighbors,
		// changes neither stale count nor bill, and needs no overlapping scans.
		if hole.is_none()
			&& self
				.map
				.get_key_value(&groups.start)
				.is_some_and(|(run, held)| *run == groups && held.stale_budget().is_none())
		{
			self.changes.remove(groups.start);
			self.finals -= 1;
			self.map.remove(groups.clone());
			self.gone.remove(groups.clone());
			if let Some(keys) = &mut self.keys {
				if self.map.is_empty() {
					self.keys = None;
				} else {
					keys.remove(groups.clone());
				}
			}
			self.fresh.remove(groups.clone());
			if !self.born.is_empty() {
				self.born.remove(groups);
			}
			self.revision += 1;
			return;
		}
		let skipped = (hole == Some(Hole::Skip)).then(|| groups.clone());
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
				if let Some(keys) = &mut self.keys {
					keys.insert(groups.clone());
				} else if hole.stale_budget().is_some() {
					let mut keys = self.gone.clone();
					keys.insert(groups.clone());
					self.keys = Some(keys);
				}
				let (index, other, born, other_born) = match hole.stale_budget() {
					Some(_) => (&mut self.old, &mut self.gone, &mut self.old_born, &mut self.born),
					None => (&mut self.gone, &mut self.old, &mut self.born, &mut self.old_born),
				};
				index.insert(groups.clone());
				if !at_tail {
					if !other.is_empty() {
						other.remove(groups.clone());
					}
					if !other_born.is_empty() {
						other_born.remove(groups.clone());
					}
				}
				if let Some(expires) = Self::expiry(pool) {
					born.insert(groups.clone(), expires);
					self.oldest = Some(self.oldest.map_or(expires, |oldest| oldest.min(expires)));
				}
				if at_tail {
					self.finals += usize::from(hole.stale_budget().is_none());
					self.changes.insert(groups.clone());
				}
				self.map.insert(groups, hole);
			}
			None => {
				self.map.remove(groups.clone());
				if let Some(keys) = &mut self.keys {
					if self.map.is_empty() {
						self.keys = None;
					} else {
						keys.remove(groups.clone());
					}
				}
				if !self.gone.is_empty() {
					self.gone.remove(groups.clone());
				}
				if !self.old.is_empty() {
					self.old.remove(groups.clone());
				}
				self.fresh.remove(groups.clone());
				if !self.born.is_empty() {
					self.born.remove(groups.clone());
				}
				if !self.old_born.is_empty() {
					self.old_born.remove(groups);
				}
			}
		}
		if !at_tail {
			for (run, hole) in self.map.overlapping(&affected) {
				self.changes.insert(run.clone());
				self.finals += usize::from(hole.stale_budget().is_none());
			}
		}
		if let Some(skipped) = skipped {
			let watched = self.watched.get_mut().unwrap_or_else(PoisonError::into_inner);
			for (_, group) in watched.range_mut(skipped).filter(|(_, group)| !group.certain) {
				*group = Skipped {
					at: self.changes.revision(),
					certain: true,
				};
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn transfer_lowers_scan_from_even_when_source_is_empty() {
		let mut from = Fresh::default();
		let mut to = Fresh {
			scan_from: 100,
			..Fresh::default()
		};
		from.transfer(&(50..51), &mut to, Instant::ZERO);
		assert_eq!(to.scan_from, 50);
	}
}
