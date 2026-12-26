use super::*;

impl TrackState {
	/// A reader of group `key` reached a frame its copy shed: ask for a new group if it is
	/// the newest, regardless of the ratio. An older group's reader moves on to the groups
	/// after it instead.
	pub(in crate::model) fn shed_read(state: kio::Ref<'_, TrackState>, key: u64) {
		if state.data.latest_group == Some(key) {
			Self::ask(state, Ask::Shed);
		}
	}

	/// Whether `group` is still a copy the cache holds at its key, so its span bounds its
	/// neighbors': a group that left the cache before it started bounds nothing.
	pub(in crate::model) fn caches(&self, group: &group::Handle) -> bool {
		self.data
			.lookup
			.get(&group.start)
			.is_some_and(|slot| slot.copies().any(|copy| copy.is_copy(group)))
	}

	/// Take group `key` out of the cache, raising the eviction watermark to its span, without
	/// keeping its successor clock in a departure record.
	pub(in crate::model::track) fn uncache(&mut self, key: u64) -> Option<Slot> {
		let slot = self.take_slot(key)?;
		if slot.succeeds() {
			self.cache.group_loosened(key);
		}
		Some(slot)
	}

	fn take_slot(&mut self, key: u64) -> Option<Slot> {
		// Judged while the slot still shows whether a copy of it finished.
		self.retire_cut();
		self.cache.spans().evict(key);
		let slot = self.remove_slot(key)?;
		// Its copies may live on for their holders, but no longer as the live edge, nor held,
		// pinned, or kept in a floor.
		for group in slot.copies() {
			group.cache_leave_edge();
			for mark in cache::Mark::ALL {
				group.cache_mark(mark, false);
			}
		}
		Some(slot)
	}

	/// Evict cached group `key` to pay the pool's debt. A group the live feed delivered, or
	/// one a fill holds for its reader, is lost to the cache, so a reader yet to take it asks
	/// again while a fill could hold it.
	pub(in crate::model::track) fn evict_for_debt(&mut self, key: u64) {
		kio::sim_sometimes!("a group is evicted under pressure");
		let slot = self.data.lookup.get(&key).expect("a cached group");
		let (size, fed) = (slot.cache_size(), slot.visible);
		if fed {
			self.lose(key, size);
		}
		let holders = self.data.fill_holds.holders(key).to_vec();
		self.evict_group(key, group::Abort::Evicted);
		// Judged once its own hold is gone: whether it fits beside the pins and the other
		// holds. Kept on each fill that held it, for its readers to read when they find the
		// eviction, where neither a grace nor a debt forgets it.
		if !holders.is_empty() && !self.cache.pool().hold_room(size) {
			let fills = self.data.fills.read();
			for id in holders {
				fills.unfit(id, key);
			}
		}
	}

	/// Record live group `key`, of `size` bytes, as lost to the cache, so a reader yet to take
	/// it asks again while a fill could hold it.
	pub(in crate::model::track) fn lose(&mut self, key: u64, size: u64) {
		let now = self.cache.pool().now_wall();
		let grace = self.arrival_grace();
		let eviction = &mut self.data.eviction;
		eviction.lost.expire(now, grace);
		eviction.lost.evicted(key, now, size);
		// Paid out of what letting the group go frees, by whatever let it go.
		let billed = eviction.lost.len() as u64 * miss::LOST_OVERHEAD;
		let before = eviction.lost_bill.size();
		match billed.checked_sub(before) {
			Some(grown) => eviction.lost_bill.add_paid(grown),
			None => eviction.lost_bill.sub(before - billed),
		}
	}

	/// [`Self::uncache`] a servable group to free the cache and abort it with `abort`, recording
	/// it for the readers that judged it cached to judge again.
	pub(in crate::model::track) fn evict_group(&mut self, key: u64, abort: impl Into<group::Abort>) {
		self.let_go(key).abort(abort);
	}

	/// [`Self::uncache`] a servable group without failing it, recording it for the readers that
	/// judged it cached to judge again: a reader holding it reads on.
	pub(in crate::model::track) fn let_go(&mut self, key: u64) -> Slot {
		if self.whole_group(key) {
			let departed = &mut self.data.eviction.departed_whole;
			*departed = (*departed).max(Some(key));
		}
		let slot = self.take_slot(key).expect("a cached group");
		self.depart(key, &slot);
		if let Some(end) = slot.finished_end()
			&& let Some(from) = key.checked_add(1)
			&& end > from
		{
			// A retired span belongs to the history handler until it answers.
			let gaps: Vec<_> = self.data.production.retired_skips.gaps(&(from..end)).collect();
			for gap in gaps {
				self.skip_from(gap, Source::Eviction(slot.arrived));
			}
		}
		let landed = self
			.data
			.eviction
			.inboxes
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.evicted(key, slot.cached);
		if landed {
			self.data.eviction.evictions += 1;
		}
		slot
	}
	/// [`Self::uncache`] a group that another copy displaces rather than one that ends, so a
	/// teardown still ends the copies its readers hold.
	pub(in crate::model::track) fn displace(&mut self, key: u64) {
		if let Some(slot) = self.uncache(key) {
			for group in slot.copies() {
				self.detach(group);
			}
		}
	}

	/// Keep `group` for a teardown to end, though the cache does not hold it.
	pub(in crate::model::track) fn detach(&mut self, group: &group::Handle) {
		self.data.copies.detached.push(group.detach());
		if self.data.copies.detached.len() > 2 * self.data.copies.detached_kept {
			self.data.copies.detached.retain(|copy| copy.writing().is_some());
			self.data.copies.detached_kept = self.data.copies.detached.len();
		}
	}
	/// Take slot `key` out of the live feed's index, along with its stamp.
	pub(super) fn remove_live(&mut self, key: u64) {
		self.data.visible.remove(&key);
		self.remove_stamp(key);
	}

	/// Forget where the cached slot at `key` starts, returning whether it held a stamp. A fetched
	/// slot can share its key with a prior live departure, whose stamp stays.
	pub(super) fn remove_stamp(&mut self, key: u64) -> bool {
		let stamps = self.data.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
		stamps.get(&key).is_some_and(|stamp| stamp.from == StampFrom::Held) && stamps.remove(&key).is_some()
	}

	/// Keep when live group `key` first arrived for the next copy of it, here or on another copy of
	/// the track, once one arrived whole. One still open proved nothing, unless an earlier copy
	/// already had it whole.
	pub(super) fn carry(&self, key: u64) {
		if let Some(carry) = self.data.carry.get()
			&& let Some(slot) = self.data.lookup.get(&key)
			&& slot.visible
			&& (slot.carried.is_some() || slot.finished_whole())
		{
			carry.keep(key, slot.superseded_at());
		}
	}

	/// [`Self::carry`] every live group held, the newest first, as the track closes: its cache may
	/// be gone before the next copy arrives.
	pub(super) fn carry_held(&self) {
		if self.data.carry.get().is_some() {
			for &key in self.data.visible.iter().rev().take(carry::MAX_GROUPS) {
				self.carry(key);
			}
		}
	}

	/// Take `key` out of the cache, along with its checked span.
	pub(in crate::model::track) fn remove_slot(&mut self, key: u64) -> Option<Slot> {
		self.carry(key);
		let slot = self.data.lookup.remove(&key)?;
		self.data.drops.forget_last(&(key..key.saturating_add(1)));
		self.remove_live(key);
		self.trim_stamps(key);
		// Even a group that bounds nothing below it was a reader's own key to judge.
		self.cache.record_change(key);
		// The groups gone on either side of it now lie between the same two cached groups.
		// At `key` too: a fetched copy keeps the departure of the live group it stands in for.
		if self
			.data
			.eviction
			.departed
			.range(..=key)
			.next_back()
			.is_some_and(|(&departed, _)| {
				self.data
					.lookup
					.range(..key)
					.next_back()
					.is_none_or(|(&below, _)| departed > below)
			}) {
			self.forget_departed_above(key);
		}
		// The run it kept above it may expire now.
		if let Some(above) = key.checked_add(1)
			&& let Some(run) = self.pinnable(above).filter(|run| run.start == above)
		{
			self.rearm_drops(run);
		}
		self.cache.spans().remove(key);
		Some(slot)
	}
	/// Bill the lost groups to the pool, after any change to them.
	pub(in crate::model::track) fn bill_lost(&mut self) {
		let billed = self.data.eviction.lost.len() as u64 * miss::LOST_OVERHEAD;
		let before = self.data.eviction.lost_bill.size();
		if billed > before {
			self.data.eviction.lost_bill.add(billed - before);
		} else if billed < before {
			self.data.eviction.lost_bill.sub(before - billed);
		}
	}

	/// Forget the oldest lost groups until the debt is paid or `cap` bytes are freed,
	/// returning the bytes freed: a reader that had yet to take one gives it up, as once the
	/// grace passes.
	pub(in crate::model::track) fn shed_lost(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		while self.data.eviction.debt > 0 && paid < cap && self.data.eviction.lost.forget_oldest() {
			let billed = self.data.eviction.lost_bill.size();
			self.bill_lost();
			let freed = billed.saturating_sub(self.data.eviction.lost_bill.size());
			self.data.eviction.debt = self.data.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// Bill the arrivals' gaps to the pool, after any change to them. The run they split is
	/// the track's own, so an in-order feed bills nothing.
	pub(in crate::model::track) fn bill_arrivals(&mut self) {
		let billed = self.data.production.arrivals.len().saturating_sub(1) as u64 * ledger::RUN_OVERHEAD;
		let before = self.data.production.arrivals_bill.size();
		if billed > before {
			self.data.production.arrivals_bill.add(billed - before);
		} else if billed < before {
			self.data.production.arrivals_bill.sub(before - billed);
		}
	}

	/// Fold the oldest gaps of the arrivals until the debt is paid or `cap` bytes are freed,
	/// returning the bytes freed: nothing waits on them any longer, as when their grace
	/// passes, so a reader parked on one judges it missing.
	pub(in crate::model::track) fn shed_arrivals(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		while self.data.eviction.debt > 0 && paid < cap {
			let Some(gap) = self.data.production.arrivals.fold_oldest() else {
				break;
			};
			let billed = self.data.production.arrivals_bill.size();
			self.bill_arrivals();
			let freed = billed.saturating_sub(self.data.production.arrivals_bill.size());
			self.data.eviction.debt = self.data.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(freed);
			self.cache.wakes().arrived(gap);
		}
		paid
	}
	/// Accrue and pay eviction debt for everything written since the last charge:
	/// this track's account, which the groups' charges feed on every frame (so
	/// growth on already-demoted groups and backfill is billed too).
	///
	/// Runs BEFORE the new group is inserted, so a brand-new entry is never a
	/// victim of the very write that created it. A track whose oldest content is
	/// staler than the pool-wide average access time accrues at double rate, so
	/// stale-heavy tracks drain first.
	///
	/// Also runs from the frame-write path via [`cache::Track::settle`], which is
	/// why it's reachable from the account, so a track that only appends frames to
	/// open groups still pays.
	pub(in crate::model) fn charge_debt(&mut self) {
		let written = self.cache.take_written();
		let pool = self.cache.pool().clone();
		// Held heads go first: they are a failed copy's frames that no track can evict.
		pool.reclaim_held();
		self.pay_written(&pool, written);
	}

	/// [`Self::charge_debt`] for the records a peer's drops left in this track's arrivals and
	/// lost groups: the track pays with its own content and records first, and the pool-wide
	/// held-head reclaim only runs for what that leaves, so a flood of drops never costs
	/// another broadcast a held head the track could have paid for itself.
	pub(in crate::model::track) fn charge_dropped(&mut self) {
		let written = self.cache.take_written();
		let pool = self.cache.pool().clone();
		self.pay_written(&pool, written);
		if self.data.eviction.debt > 0 {
			pool.reclaim_held();
		}
	}

	/// Accrue the debt `written` bytes owe and pay what one write may.
	pub(in crate::model::track) fn pay_written(&mut self, pool: &cache::Pool, written: u64) {
		match pool.accrue(written) {
			Some(mut accrued) => {
				if self.oldest_is_stale(pool) {
					accrued = accrued.saturating_mul(2);
				}
				// What the pool doesn't spare bounds what eviction could ever free, keeping a
				// track that can't pay (everything protected) from hoarding a stale schedule.
				self.data.eviction.debt = self.data.eviction.debt.saturating_add(accrued).min(pool.reclaimable());
				// Cap each payment at twice what was written so one write never dumps
				// a deep backlog at once; the remainder carries to the next write.
				let cap = written.saturating_mul(2);
				self.pay_debt(pool, cap, Payment::Write);
			}
			// Within its target there is nothing to work off, and stale debt would
			// cause a spurious eviction burst at the next pressure spike.
			None => {
				self.data.eviction.debt = 0;
				self.cache.flight_pressure(false);
			}
		}
	}

	/// Pay up to `share` bytes of the pool's excess now, as [`cache::Pool::resize`] asks of
	/// every track when it shrinks: what every reader of a reflyable live edge took, stalest
	/// whole groups past the pool's mean access time, then the live edge's warm heads, never
	/// records or frames a reader has yet to take. Returns what it freed.
	pub(in crate::model) fn reclaim(&mut self, share: u64) -> u64 {
		let pool = self.cache.pool().clone();
		// Paid from a budget of its own, so what the shrink leaves unpaid never becomes debt a
		// later write pays by shedding what a shrink spares.
		let owed = std::mem::replace(&mut self.data.eviction.debt, share.min(pool.reclaimable()));
		let budget = self.data.eviction.debt;
		let paid = self.pay_debt(&pool, share, Payment::Shrink);
		self.data.eviction.debt = owed.saturating_sub(budget - self.data.eviction.debt);
		paid
	}

	/// Whether this track's oldest evictable group was accessed at or before the
	/// pool-wide average, doubling the debt it accrues. A dead entry at the front
	/// just reads as not-stale until the next payment or expiry cleans it up.
	pub(in crate::model::track) fn oldest_is_stale(&self, pool: &cache::Pool) -> bool {
		let Some(average) = pool.average() else {
			return false;
		};
		let Some((key, stamp)) = self.data.eviction.order.front() else {
			return false;
		};
		let Some(slot) = self.data.lookup.get(key) else {
			return false;
		};
		slot.stamp == *stamp && !slot.is_aborted() && slot.cache_accessed() <= average
	}

	/// Abort this track's stalest groups until the outstanding debt is paid, or
	/// `cap` bytes have been freed by this call.
	///
	/// Deliberately approximate, Redis-style: at most a handful of live candidates
	/// are examined per call, from the front of the eviction order. A group
	/// accessed more recently than the pool-wide average is protected and rotates
	/// to the back, so fresh content in this track never dies while staler content
	/// survives elsewhere; the unfreed bytes keep the pool over budget, shifting
	/// the debt onto the tracks holding that staler content. When the next victim
	/// is larger than the remaining debt it is left in place and the debt carries
	/// over, so a small write never evicts a huge group (once the debt does cover
	/// it, that one victim may overshoot `cap`). Returns the bytes it freed.
	///
	/// A [`Payment::Shrink`] offers every candidate rather than a handful, since no later
	/// write retries it, and stops after the whole groups and the live edge's warm heads: with
	/// no write to pay for, nothing justifies costing a reader its records or the frames it is
	/// reading, while a warm head costs only a later joiner a flight.
	pub(in crate::model::track) fn pay_debt(&mut self, pool: &cache::Pool, cap: u64, payment: Payment) -> u64 {
		let mut tally = Tally::default();
		let paid = self.pay_debt_tallied(pool, cap, payment, &mut tally);
		if paid > 0 {
			tracing::debug!(
				target: "moq_net::cache::paid",
				track = self.cache.id(),
				tier3 = tally.tier3,
				tier2 = tally.tier2,
				cold = tally.cold,
				front = tally.front,
				flights = tally.flights,
				warm = tally.warm,
				other = tally.other,
				debt = self.data.eviction.debt,
				pool = pool.used(),
				"debt paid",
			);
		}
		paid
	}

	/// [`Self::pay_debt`], adding what each step freed to `tally`.
	fn pay_debt_tallied(&mut self, pool: &cache::Pool, cap: u64, payment: Payment, tally: &mut Tally) -> u64 {
		let average = pool.average().unwrap_or(0);
		// A write samples a handful of candidates; a shrink, which nothing retries, offers
		// every one.
		let scan = match payment {
			Payment::Write => EVICT_SCAN,
			Payment::Shrink => self.data.eviction.order.len(),
		};
		// Tier 3 first: what every reader of a reflyable live edge took, which costs nobody
		// anything a flight would not bring back, goes before any cold group.
		let mut paid = self.shed_edge_read(cap);
		tally.tier3 += paid;
		let mut scanned = 0usize;
		let mut fresh = Vec::new();
		// Whether every cold group was offered, so a debt left at the end is one the track
		// itself cannot pay.
		let mut swept = true;
		for _ in 0..self.data.eviction.order.len() {
			if self.data.eviction.debt == 0 || paid >= cap || scanned >= scan {
				swept = self.data.eviction.debt == 0 || paid >= cap;
				break;
			}
			let Some((key, stamp)) = self.data.eviction.order.pop_front() else {
				break;
			};
			let Some(slot) = self.data.lookup.get(&key) else {
				// Evicted or expired; discard the dead entry.
				continue;
			};
			if slot.stamp != stamp {
				// A historical hint; the live entry is elsewhere in the queue.
				continue;
			}
			if slot.is_aborted() {
				// Aborted upstream: the frames are already gone, reclaim the slot.
				self.reclaim_aborted(key);
				continue;
			}
			// A spared group counts too, as the expiry scan's do, so held groups never stretch
			// one payment over the whole queue.
			scanned += 1;
			if self.spares(key) || self.kept(key, stamp) {
				// The live edge is never enqueued, but tolerate finding it anyway; a group a
				// fill holds waits for its reader, which takes it next; a consumer's pin or the
				// floor keeps one past pressure.
				self.data.eviction.order.push_back((key, stamp));
				continue;
			}

			// Protected: accessed more recently than the average (a fresh insert,
			// an active reader, or a FETCH hit, which also covers a backfill still
			// being filled). Rotate to the back, but shed its front below if the debt
			// outlives the scan.
			if slot.cache_accessed() > average {
				self.data.eviction.order.push_back((key, stamp));
				fresh.push(key);
				continue;
			}
			// The full footprint including overhead, so even empty groups repay
			// their share of the budget when evicted.
			let size = slot.cache_size();
			// A shrink has no later write to carry the rest to, so its last victim may overshoot.
			if size > self.data.eviction.debt && payment == Payment::Write {
				self.data.eviction.order.push_front((key, stamp));
				return paid;
			}

			// The lost entry an eviction leaves is paid out of what it frees, so a payment
			// never leaves the pool over its target by the entries it made. The cap bounds
			// what one write evicts, so it counts the whole group.
			let billed = self.data.eviction.lost_bill.size();
			self.evict_for_debt(key);
			let freed = size.saturating_sub(self.data.eviction.lost_bill.size().saturating_sub(billed));
			self.data.eviction.debt = self.data.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(size);
			if payment == Payment::Write && tally.cold == 0 {
				self.cache.flight_pressure(false);
			}
			tally.cold += size;
		}
		if payment == Payment::Shrink {
			let warm = self.drop_edge_warm(cap - paid.min(cap), true);
			tally.warm += warm;
			return paid.saturating_add(warm);
		}
		// Then the arrivals' oldest gaps, which costs a reader only the wait for a late group, as
		// the grace passing would.
		let before = paid;
		if self.data.eviction.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_arrivals(cap - paid));
		}
		// Then the oldest lost groups, which costs a reader only the refill of a group it may
		// no longer want.
		if self.data.eviction.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_lost(cap - paid));
		}
		// Then stale hints, which cost a reader only a judgment or a fill.
		if self.data.eviction.debt > 0 && paid < cap {
			paid = paid.saturating_add(self.shed_drops(cap - paid));
		}
		tally.other += paid - before;
		// No cold group left to pay with: shed the front of the groups that could not go
		// whole, the ones being read and then the live edge, so neither grows without bound.
		// A reflyable copy sheds what every reader took (Tier 3), then what its fastest took
		// (Tier 2), never what that reader has yet to take (Tier 0), keeping its warm head. Any
		// other sheds its front, except the live edge: one a paced writer grows for a reader sheds
		// only what its fastest took too, since no flight brings the rest back, and a finished one
		// is pinned: it no longer grows, and a new reader starts from it. A consumer's pin keeps a
		// growing one whole too, as it keeps any group.
		let latest = self.sheddable_edge();
		fresh.extend(latest);
		let c = &mut self.data;
		for key in fresh {
			if c.eviction.debt == 0 || paid >= cap {
				break;
			}
			let Some(slot) = c.lookup.get(&key) else {
				continue;
			};
			for group in slot.copies() {
				let budget = cap - paid.min(cap);
				let debt = c.eviction.debt;
				let freed = match group.reflies() {
					true => {
						let read = group.shed_read(debt, budget);
						let lag = group.shed_lag(debt - read.min(debt), budget - read.min(budget));
						tally.tier3 += read;
						tally.tier2 += lag;
						read.saturating_add(lag)
					}
					false => {
						let front = match Some(key) == latest {
							true => group.shed_growing(debt, budget),
							false => group.shed(debt, budget),
						};
						tally.front += front;
						front
					}
				};
				c.eviction.debt = c.eviction.debt.saturating_sub(freed);
				paid = paid.saturating_add(freed);
			}
		}
		// Then the live edge's warm head, when a live join would ask for a fresh group anyway
		// (Tier 1b): its joiners lose a frame-0 start a refresh soon replaces.
		if self.joins_refresh() {
			let warm = self.drop_edge_warm(cap - paid.min(cap), false);
			tally.warm += warm;
			paid = paid.saturating_add(warm);
		}
		// Earlier tiers may pay transiently even when all cold history is protected.
		// Trust it again only after a cold eviction or after the pool recovers.
		if self.data.eviction.debt > 0 && paid < cap {
			self.cache.flight_pressure(true);
		}
		// Then the flights, which readers ride for the same reason, cached group or not: of a
		// compressed one only what its riders took, since losing more replays it from frame 0.
		let c = &mut self.data;
		for flight in c.copies.flights.values().flatten() {
			if c.eviction.debt == 0 || paid >= cap {
				break;
			}
			if let Some(group) = flight.held() {
				let freed = group.shed_flight(c.eviction.debt, cap - paid.min(cap));
				c.eviction.debt = c.eviction.debt.saturating_sub(freed);
				paid = paid.saturating_add(freed);
				tally.flights += freed;
			}
		}
		// Then any warm head left (Tier 1a): its joiners board a flight from frame 0.
		let warm = self.drop_edge_warm(cap - paid.min(cap), false);
		tally.warm += warm;
		paid = paid.saturating_add(warm);
		// Last, the readers' records: nothing cheaper is left, so each reader folds what it
		// settled for good, and one that cannot ends rather than forgo a promise.
		if swept && paid < cap && self.data.eviction.debt > 0 {
			let State { cache, data, .. } = &mut **self;
			cache.owe_readers(&mut data.eviction.debt);
		}
		paid
	}

	/// The live edge, unless it is spared from shedding: unprotected, held by a fill for a
	/// reader, or kept by a consumer's pin or the floor.
	fn sheddable_edge(&self) -> Option<u64> {
		self.data.latest_group.filter(|latest| {
			self.protects(*latest)
				&& !self.fill_held(*latest)
				&& (self.data.lookup)
					.get(latest)
					.is_none_or(|slot| !self.kept(*latest, slot.stamp))
		})
	}

	/// Shed what every reader of each reflyable copy of the live edge took (Tier 3) toward the
	/// debt, freeing at most about `cap`; returns what it freed.
	fn shed_edge_read(&mut self, cap: u64) -> u64 {
		let Some(latest) = self.sheddable_edge() else {
			return 0;
		};
		let c = &mut self.data;
		let Some(slot) = c.lookup.get(&latest).filter(|_| c.eviction.debt > 0) else {
			return 0;
		};
		let mut paid = 0u64;
		for group in slot.copies() {
			if c.eviction.debt == 0 || paid >= cap {
				break;
			}
			let freed = group.shed_read(c.eviction.debt, cap - paid);
			c.eviction.debt = c.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// Drop the warm heads of the live edge's copies (Tier 1) while debt is owed, each once the
	/// debt covers it, freeing at most about `cap`; returns what it freed. A `shrink` drops one
	/// past what is owed, as it evicts a whole group: no later write pays the rest.
	fn drop_edge_warm(&mut self, cap: u64, shrink: bool) -> u64 {
		let Some(latest) = self.sheddable_edge() else {
			return 0;
		};
		let c = &mut self.data;
		let Some(slot) = c.lookup.get(&latest).filter(|_| c.eviction.debt > 0) else {
			return 0;
		};
		let mut paid = 0u64;
		for group in slot.copies() {
			if c.eviction.debt == 0 || paid >= cap {
				break;
			}
			let freed = group.drop_warm(if shrink { u64::MAX } else { c.eviction.debt });
			c.eviction.debt = c.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// Whether a live join now would ask for a fresh group, as [`Ask::Join`] judges it: the
	/// track refreshes, its newest group is past the ratio if one is set, and is at least the
	/// interval old if one is set. Its warm head then goes before one a joiner has no refresh
	/// to replace.
	pub(in crate::model::track) fn joins_refresh(&self) -> bool {
		let Some(refresh) = self.info.as_ref().map(|info| info.refresh).filter(Refresh::enabled) else {
			return false;
		};
		let c = &self.data;
		let Some(slot) = c.latest_group.and_then(|latest| c.lookup.get(&latest)) else {
			return false;
		};
		if refresh.ratio.is_some_and(|ratio| !slot.serving().over_refresh(ratio)) {
			return false;
		}
		refresh.interval.is_none_or(|interval| {
			slot.arrived
				.checked_add(interval)
				.is_some_and(|due| self.cache.pool().now_wall() >= due)
		})
	}

	/// Shed the frames each copy's fastest reader took of the live edge its session queued at
	/// its `moves`th move, if it is still the edge: the session holds more live edges than its
	/// budget, and this one moved longest ago.
	///
	/// The group stays cached, its timeline intact, so it still marks where the live edge is:
	/// a live join is placed and staleness is judged as before, and a reader reaching a shed
	/// frame reads `Error::Stream(StreamError::Evicted)`, as after any shed.
	pub(in crate::model) fn shed_edge_taken(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_taken();
		}
	}

	/// Shed every frame of the live edge queued at its `moves`th move, read or not, and abort
	/// each copy still receiving a frame, which cannot be shed: the session is past its budget
	/// with no frame its readers took left to shed.
	pub(in crate::model) fn shed_edge_all(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_all();
		}
	}

	/// The copies of the live edge its session queued at its `moves`th move, if it is still
	/// the edge.
	pub(in crate::model) fn edge_copies(&self, moves: u64) -> impl Iterator<Item = &group::Handle> {
		self.data
			.latest_group
			.filter(|latest| self.cache.edge_is(moves) && self.protects(*latest))
			.and_then(|latest| self.data.lookup.get(&latest))
			.into_iter()
			.flat_map(Slot::copies)
	}

	/// Shed up to `excess` bytes of the live edge's older frames, keeping the newest of an
	/// open group: the session is past its budget with no other live edge left to shed.
	pub(in crate::model) fn shed_edge(&mut self, excess: u64) {
		let Some(slot) = self
			.data
			.latest_group
			.filter(|latest| self.protects(*latest))
			.and_then(|latest| self.data.lookup.get(&latest))
		else {
			return;
		};
		let mut freed = 0u64;
		for group in slot.copies() {
			if freed >= excess {
				break;
			}
			// Whatever the frames' sizes: the budget, not a write, decides what goes.
			freed = freed.saturating_add(group.shed(u64::MAX, excess - freed));
		}
	}
}

/// What one debt payment freed, by what it shed: see [`TrackState::pay_debt`]. Logged as the
/// `moq_net::cache::paid` debug event, which `test/mixed-cache` reads, as it does the
/// `moq_net::cache` board, flight, refresh, and serve events.
#[derive(Default)]
struct Tally {
	/// What every reader took (Tier 3).
	tier3: u64,
	/// What only the fastest reader took (Tier 2).
	tier2: u64,
	/// Whole cold groups.
	cold: u64,
	/// The front of a group no flight refills, read or not.
	front: u64,
	/// The front of flights, read or not.
	flights: u64,
	/// Warm heads (Tier 1).
	warm: u64,
	/// Arrival gaps, lost groups, and stale hints.
	other: u64,
}
