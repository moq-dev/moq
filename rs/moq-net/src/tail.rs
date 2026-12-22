//! A subscription's tail: the group streams still owed once the publisher has ended it.
//!
//! A publisher ends a subscription only after every group stream it opened has finished,
//! but QUIC does not order streams, so one opened before the end can still reach us after
//! it. The subscriber keeps the subscription routable until each owed group is accounted
//! for, or a grace expires for a group whose stream was reset before its header arrived.
//! A lite-07 publisher names every start: a group's GROUP_END proves its span, SUBSCRIBE_SKIP
//! names any other start it declared empty, a reset delivers the header (reliable reset) or
//! names the group in SUBSCRIBE_DROP, SUBSCRIBE_SKIP, or SUBSCRIBE_OLD, and SUBSCRIBE_END names every start past the last group. So a lite-07 tail waits for no
//! grace: it settles once everything owed is accounted for.
//!
//! A stream whose header arrived is read to its end whatever the grace says: a group ends
//! on its own stream's FIN or reset, never because its track ended. A lost datagram is not
//! owed: it leaves a hole that waits out the grace like a stream reset before its header.

use std::{collections::BTreeMap, ops::Range, task::Poll, time::Duration};

pub(crate) use crate::ledger::{GRACE, grace};
use crate::{
	cache,
	clock::{Deadline, Instant},
	group,
	ledger::Ledger,
	track,
};

/// The data streams a subscription has received, and the groups they account for.
pub(crate) struct Tail {
	ledger: Ledger,
	// What the ledger's gaps bill to the copy's account, once it has one. A publisher's drops
	// and skips name any range, so under pool pressure the oldest gaps fold early rather
	// than grow with a grace that never passes.
	bill: Option<Bill>,
	// The one group asked for, by a subscription filling it: nothing else is accounted for, so its
	// ledger, which no copy bills, holds one run at most.
	only: Option<u64>,
	streams: u64,
	// The lowest group a stream's header named, which proves the group exists.
	first: Option<u64>,
	// Streams whose header arrived and that are still being read.
	active: u64,
	// Group keys whose span proof was lost to receive eviction.
	evicted: BTreeMap<u64, Instant>,
	// Lite-07 writers owned by this subscription, bounded by the receive stream credit.
	writers: BTreeMap<(u64, u64), group::Handle>,
	// The publisher's FIN ended the track, its only end before lite-05, so a session that
	// dies before the tail settles declares that end before aborting.
	ended: bool,
}

/// What a tail's gaps bill to its copy's account.
enum Bill {
	/// Paid by folding the oldest gaps early.
	Folds(cache::Reader),
	/// Never folded: the subscription ends once the pool cannot hold it.
	Proven(cache::Proof),
}

impl Default for Tail {
	fn default() -> Self {
		Self::new(GRACE)
	}
}

impl Tail {
	/// A tail that gives up on a missing group after `grace`.
	pub fn new(grace: Duration) -> Self {
		Self {
			ledger: Ledger::new(grace),
			bill: None,
			only: None,
			streams: 0,
			first: None,
			active: 0,
			evicted: BTreeMap::new(),
			writers: BTreeMap::new(),
			ended: false,
		}
	}

	/// A lite-07 tail, whose publisher names every start: no gap ages out, whatever max delay
	/// its subscription asks or pool pressure, so it settles only once everything owed is
	/// accounted for.
	pub fn proven() -> Self {
		Self {
			ledger: Ledger::proven(),
			..Self::new(Duration::MAX)
		}
	}

	/// A [proven](Self::proven) tail for a subscription asking for the group at `key` alone,
	/// whatever else its publisher accounts for.
	pub fn proven_at(key: u64) -> Self {
		Self {
			only: Some(key),
			..Self::proven()
		}
	}

	/// Whether a proven tail lost the proof for `owed`: a range it does not cover reaches below
	/// what its ledger [forgot](Ledger::forgotten), so it cannot tell a group still owed from one
	/// it forgot was accounted for, and waiting could never settle. What it owes above that is still
	/// waited for, since the wire can yet account for it.
	pub fn lost(&self, owed: &[Range<u64>], now: Instant) -> bool {
		owed.iter().filter(|owed| !owed.is_empty()).any(|owed| {
			self.expired_evicted_gaps(now)
				.any(|(start, end)| start < owed.end && end.is_none_or(|end| owed.start < end))
				|| self
					.ledger
					.forgotten()
					.is_some_and(|below| owed.start < below && !self.covers(owed.start..owed.end.min(below)))
		})
	}

	/// Whether nothing still on the wire can change what `groups` gets: every group at or above what
	/// the ledger [forgot](Ledger::forgotten) is accounted for. Below that, [`Self::lost`] says
	/// whether proof was lost.
	pub fn answered(&self, groups: Range<u64>, now: Instant) -> bool {
		let below = self.ledger.forgotten().unwrap_or(0);
		let mut start = groups.start.max(below);
		for (gap_start, gap_end) in self.expired_evicted_gaps(now) {
			if gap_end.is_some_and(|end| end <= start) || gap_start >= groups.end {
				continue;
			}
			if !self.covers(start..gap_start.min(groups.end)) {
				return false;
			}
			match gap_end {
				Some(end) => start = start.max(end),
				None => return true,
			}
		}
		self.covers(start..groups.end)
	}

	/// What of `groups` this tail has spent on its subscription: what it accounts for, and everything
	/// below what it forgot, which it may have been told of. A fill for any of it needs a fresh
	/// subscription, since this one never reopens a group it delivered or dropped.
	pub fn spent(&self, groups: Range<u64>, now: Instant) -> impl Iterator<Item = Range<u64>> + '_ {
		let below = self.ledger.forgotten().unwrap_or(0);
		let forgotten = groups.start..groups.end.min(below);
		let rest = groups.start.max(below)..groups.end;
		let marked = self.expired_evicted_gaps(now).filter_map(move |(gap_start, gap_end)| {
			let start = gap_start.max(rest.start);
			let end = gap_end.map_or(groups.end, |end| end.min(groups.end));
			(start < end).then_some(start..end)
		});
		(!forgotten.is_empty())
			.then_some(forgotten)
			.into_iter()
			.chain(marked)
			.chain(self.accounted(rest))
	}

	/// Lite-07: a stream whose header named the group at `key` was evicted before its span was
	/// accounted for, discarding the GROUP_END that proved it. The publisher may have seen the
	/// stream's FIN acknowledged, so it never names those starts again: the tail stops vouching
	/// for what it does not cover below the first of them, so [`Self::lost`] gives the
	/// subscription up rather than wait for good, unless the wire accounts for that start yet.
	pub fn forget_span(&mut self, key: u64, now: Instant) {
		if self.ledger.is_proven() && !self.covers(key.saturating_add(1)..key.saturating_add(2)) {
			self.evicted.entry(key).or_insert(now);
			while self.evicted.len() > crate::ledger::MAX_RUNS {
				if let Some((key, _)) = self.evicted.pop_first() {
					let start = key.saturating_add(1);
					if let Some(end) = self
						.ledger
						.next_run_start(start)
						.or_else(|| self.evicted.keys().next().copied())
					{
						self.ledger.forget_below(end);
					}
				}
			}
		}
	}

	fn evicted_gap(&self, key: u64) -> Option<(u64, Option<u64>)> {
		let start = key.checked_add(1)?;
		let end = self.ledger.next_run_start(start);
		end.is_none_or(|end| start < end).then_some((start, end))
	}

	fn expired_evicted_gaps(&self, now: Instant) -> impl Iterator<Item = (u64, Option<u64>)> + '_ {
		self.evicted
			.iter()
			.filter(move |&(&_, &since)| now.duration_since(since) >= GRACE)
			.filter_map(move |(&key, _)| self.evicted_gap(key))
	}

	/// The next instant past `now` at which an eviction mark becomes usable as a proof gap.
	pub fn next_eviction_expiry(&self, now: Instant) -> Option<Instant> {
		self.evicted
			.values()
			.filter_map(|at| at.checked_add(GRACE))
			.filter(|&at| at > now)
			.min()
	}

	/// The next eviction expiry past `now` that overlaps `groups`.
	pub fn eviction_expiry(&self, groups: Range<u64>, now: Instant) -> Option<Instant> {
		if groups.is_empty() {
			return None;
		}
		self.evicted
			.iter()
			.filter_map(|(&key, &since)| {
				let (start, end) = self.evicted_gap(key)?;
				let overlap = start < groups.end && end.is_none_or(|end| groups.start < end);
				overlap.then(|| since.checked_add(GRACE)).flatten()
			})
			.filter(|&at| at > now)
			.min()
	}

	/// Record that the publisher's FIN ended the track.
	pub fn end(&mut self) {
		self.ended = true;
	}

	/// Whether the publisher's FIN ended the track.
	pub fn is_ended(&self) -> bool {
		self.ended
	}

	/// Change the grace, for a subscription whose max delay changed. A proven tail keeps none.
	pub fn set_grace(&mut self, grace: Duration) {
		self.ledger.set_grace(grace);
	}

	/// Follow the copy `track`: wait on its max age and `budget`, and bill the ledger to its
	/// account. Call it with no lock on `track`'s state held, as [`Self::account`] and
	/// [`Self::expire`] must be: billing the ledger can take that lock to settle the debt.
	pub fn follow(&mut self, track: &track::Producer, budget: Duration) {
		self.set_grace(track.tail_grace(budget));
		if self.bill.is_none() {
			self.bill = Some(match self.ledger.is_proven() {
				true => Bill::Proven(track.tail_proof()),
				false => Bill::Folds(track.tail_bill()),
			});
			self.rebill();
		}
	}

	/// Bill the ledger's gaps, then pay what the pool is owed from them: fold the oldest gaps
	/// early, giving up on them as the grace passing would, until the debt is paid or none is
	/// left. The run they split is the subscription's own, so an in-order feed bills nothing.
	/// A proven tail folds none, so pool debt never costs it proof: once the pool cannot hold
	/// its gaps, its whole subscription ends (see [`cache::Unproven`]).
	fn rebill(&mut self) {
		match &mut self.bill {
			Some(Bill::Folds(bill)) => {
				bill.set(self.ledger.bill());
				while bill.debt() > 0 && self.ledger.fold_oldest().is_some() {
					bill.set(self.ledger.bill());
				}
			}
			Some(Bill::Proven(proof)) => proof.set(self.ledger.bill()),
			None => {}
		}
	}

	/// Let go of the ledger and its bill as the subscription is given up, though its streams may
	/// still hold the tail while they wind down.
	pub fn release(&mut self) {
		self.ledger.clear();
		self.bill = None;
	}

	/// Record groups as accounted for without a stream: dropped, or sent as a datagram.
	pub fn account(&mut self, groups: Range<u64>, now: Instant) {
		let groups = match self.only {
			Some(key) => groups.start.max(key)..groups.end.min(key.saturating_add(1)),
			None => groups,
		};
		if groups.is_empty() {
			return;
		}
		self.ledger.account(groups, now);
		self.evicted
			.retain(|&key, _| !self.ledger.covers(key.saturating_add(1)..key.saturating_add(2)));
		self.expire(now);
	}

	/// Account for a DROP and find the writers it can end.
	pub fn drop_groups(&mut self, groups: Range<u64>, now: Instant) -> Vec<group::Handle> {
		let writers = self
			.writers
			.range((groups.start, 0)..(groups.end, 0))
			.map(|(_, group)| group.clone())
			.collect();
		self.account(groups, now);
		writers
	}

	/// Restart the age of every gap reaching into `groups`, which the demand newly asks for.
	pub fn demand(&mut self, groups: Range<u64>, now: Instant) {
		self.ledger.demand(groups, now);
	}

	/// Fold every gap older than the grace into the runs around it.
	pub fn expire(&mut self, now: Instant) {
		self.ledger.expire(now);
		self.rebill();
	}

	/// See [`Ledger::covers`].
	pub fn covers(&self, groups: Range<u64>) -> bool {
		self.ledger.covers(groups)
	}

	/// See [`Ledger::accounted`].
	pub fn accounted(&self, groups: Range<u64>) -> impl Iterator<Item = Range<u64>> + '_ {
		self.ledger.accounted(groups)
	}

	/// Whether a data stream whose header arrived is still being read.
	pub fn is_reading(&self) -> bool {
		self.active > 0
	}

	/// Data streams received, whether they finished or were reset.
	pub fn streams(&self) -> u64 {
		self.streams
	}

	/// The lowest group whose stream's header arrived.
	pub fn first_group(&self) -> Option<u64> {
		self.first
	}
}

/// A data stream whose header arrived, holding its subscription's end open until dropped.
pub(crate) struct Reading {
	tail: Option<kio::Producer<Tail>>,
	stream: u64,
	active: bool,
	writer: Option<u64>,
}

impl Reading {
	/// Count a data stream, accounting for `group` when it names one (a fill does not).
	pub fn open(tail: &kio::Producer<Tail>, group: Option<u64>, now: Instant) -> Self {
		let Ok(mut state) = tail.write() else {
			return Self {
				tail: None,
				stream: 0,
				active: false,
				writer: None,
			};
		};
		state.streams += 1;
		state.active += 1;
		if let Some(group) = group {
			state.first = Some(state.first.map_or(group, |first| first.min(group)));
			state.account(group..group.saturating_add(1), now);
		}
		Self {
			tail: Some(tail.clone()),
			stream: state.streams,
			active: true,
			writer: None,
		}
	}

	/// Track a lite-07 writer until this stream ends.
	pub fn writing(&mut self, group: &group::Handle) {
		if let Some(tail) = &self.tail
			&& let Ok(mut state) = tail.write()
		{
			state.writers.insert((group.start, self.stream), group.clone());
			self.writer = Some(group.start);
		}
	}

	/// Record `groups` as accounted for by this stream, such as the span its GROUP_END closed.
	pub fn account(&self, groups: Range<u64>, now: Instant) {
		if let Some(tail) = &self.tail
			&& let Ok(mut state) = tail.write()
		{
			state.account(groups, now);
		}
	}

	/// Stop holding the end open while the stream waits on another one, which holds it
	/// open itself if its header arrived.
	pub fn park(&mut self) {
		self.set_active(false);
	}

	/// Hold the end open again once the stream resumes reading.
	pub fn resume(&mut self) {
		self.set_active(true);
	}

	fn set_active(&mut self, active: bool) {
		if self.active == active {
			return;
		}
		self.active = active;
		if let Some(tail) = &self.tail
			&& let Ok(mut state) = tail.write()
		{
			match active {
				true => state.active += 1,
				false => state.active -= 1,
			}
		}
	}
}

impl Drop for Reading {
	fn drop(&mut self) {
		if let Some(tail) = &self.tail
			&& let Ok(mut state) = tail.write()
		{
			state.active -= u64::from(self.active);
			if let Some(key) = self.writer {
				state.writers.remove(&(key, self.stream));
			}
		}
	}
}

/// Waits out a subscription's tail: until the owed streams are accounted for, or the grace.
pub(crate) struct Settle {
	runtime: crate::clock::Deadlines,
	tail: kio::Consumer<Tail>,
	grace: Deadline,
	eviction: Deadline,
}

impl Settle {
	/// Start waiting on `tail`, giving up on missing streams after its grace.
	pub fn new(runtime: &crate::clock::Deadlines, tail: kio::Consumer<Tail>) -> Self {
		let grace = tail.read().ledger.grace();
		Self {
			runtime: runtime.clone(),
			tail,
			grace: Deadline::after(runtime, grace),
			eviction: Deadline::new(runtime),
		}
	}

	/// Give up on missing streams after `grace` at the latest.
	pub fn at_most(mut self, grace: Duration) -> Self {
		let limit = self.runtime.now().checked_add(grace);
		if let Some(limit) = limit
			&& self.grace.deadline().is_none_or(|at| limit < at)
		{
			self.grace.set(Some(limit));
		}
		self
	}

	/// Ready once no stream is being read and either `complete` holds or the grace
	/// expired, or once the subscription is gone.
	///
	/// `complete` runs whenever no stream is being read, the grace notwithstanding, so a
	/// caller recording what it found sees a stream that finished after the grace.
	pub fn poll(&mut self, waiter: &kio::Waiter, mut complete: impl FnMut(&Tail, Instant) -> bool) -> Poll<()> {
		let expired = self.grace.poll(waiter).is_ready();
		self.tail
			.poll(waiter, |tail| {
				if tail.active != 0 {
					self.eviction.set(None);
					return Poll::Pending;
				}
				loop {
					let now = self.runtime.now();
					if complete(tail, now) || expired {
						self.eviction.set(None);
						return Poll::Ready(());
					}
					let next = tail.next_eviction_expiry(now);
					self.eviction.set(next);
					if next.is_none() || self.eviction.poll(waiter).is_pending() {
						return Poll::Pending;
					}
				}
			})
			.map(|_| ())
	}
}

#[cfg(test)]
mod tests;
