//! Fills a copy asks of its upstream through a subscription: lite-07's own, or before it,
//! one of its own per run.

use std::{
	collections::BTreeMap,
	ops::Range,
	task::{Poll, ready},
	time::Duration,
};

use rangemap::{RangeMap, RangeSet};

use super::{Establish, Settle, SubStream, Tail, TrackServe};
use crate::{
	Error, StreamError,
	coding::Recv,
	group, lite,
	track::{self, Order, Position, Subscription},
};

/// What a lite-07 copy's held fills ask of its upstream subscription, beside the demand.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FillAsk {
	/// The groups to ask for, empty when no fill is held.
	pub groups: RangeSet<u64>,
	/// The most urgent priority a held fill asks with.
	pub priority: i8,
	pub order: Order,
	/// Widest reader budget, including history, which waits indefinitely.
	budget: Duration,
}

impl Default for FillAsk {
	fn default() -> Self {
		Self {
			groups: Default::default(),
			priority: i8::MIN,
			order: Order::Ascending,
			budget: Duration::ZERO,
		}
	}
}

impl FillAsk {
	pub fn max_delay(&self) -> Option<Duration> {
		track::max_of(self.budget)
	}

	/// Keep the exact start position and carry a live bound only for bounded readers.
	pub fn range(at: Position, end: Option<Position>, max: Option<Duration>) -> lite::Range {
		lite::Range {
			start: Some(match max {
				Some(_) => lite::Anchor::Joined { at, max },
				None => lite::Anchor::Absolute(at),
			}),
			end: end.map(lite::Anchor::Absolute),
			..lite::Range::OPEN
		}
	}

	pub fn is_empty(&self) -> bool {
		self.groups.is_empty()
	}

	/// Count `fill`'s preferences in.
	fn add(&mut self, fill: &track::FillGroups) {
		self.priority = self.priority.max(fill.priority());
		self.budget = self.budget.max(track::budget(fill.max_delay()));
		if fill.order() == Order::Descending {
			self.order = Order::Descending;
		}
	}

	/// The bounded ranges `groups` take on the wire at the fills' priority and order, each
	/// ending before a group's first frame, as `wire_ranges` ends an absolute one. A fill's
	/// range is its own, so the demand's ranges keep their priority and the live feed never
	/// loosens for a fill: a group it drops as stale is recovered on its own (see
	/// [`Recovery`]).
	pub fn wire<'a>(&self, groups: &'a RangeSet<u64>) -> impl Iterator<Item = lite::Range> + 'a {
		let policy = lite::Policy {
			priority: self.priority,
			order: self.order,
		};
		let max = self.max_delay();
		groups.iter().map(move |groups| {
			Self::range(Position::group(groups.start), Some(Position::group(groups.end)), max).with_policy(policy)
		})
	}

	/// A subscription asking for the fills alone: no range of its own, so no floor.
	pub fn subscription() -> Subscription {
		Subscription::default().with_ranges([])
	}
}

/// Fills a lite-07 upstream serves through the subscription: each held
/// fill's next owed run joins the upstream ranges until its groups arrive or the publisher
/// names them given up, and the fill answers itself from the cache.
///
/// A fill is judged against the subscription that asked for it alone. The track's arrivals
/// still account for a group an earlier subscription cut, which this one may still deliver,
/// so only what this subscription says it will not deliver (a SUBSCRIBE_DROP, or a range
/// start past the range) refuses a fill. A range start speaks only for its range: once the
/// range retires, a later one asking for the same groups may start lower. A group it drops as stale is officially dropped,
/// and one it already accounted for (delivered before and since evicted here) it never
/// sends again, so a [`Recovery`] asks for either on its own subscription. A finite recovery uses
/// the widest budget of the fills it covers, recomputed once for unresolved keys.
///
/// A group stays asked until its stream finishes, since narrowing the subscription under a
/// stream still arriving would reset it.
///
/// Before lite-07 a subscription carries one range, so each run goes out on a [`Recovery`]
/// of its own instead. Its publisher names no keys between two group starts (no GROUP_END
/// or SUBSCRIBE_SKIP), and the keys of a timed track are its media time, so asking a run
/// key by key would cost a round trip per microsecond. A SUBSCRIBE from the run's first key
/// answers in one round trip instead: its start is the first group at or past that key, and
/// nothing below it is delivered.
#[derive(Default)]
pub(super) struct RangeFills {
	/// Whether each run goes out on its own subscription, before lite-07.
	per_run: bool,
	held: Vec<track::FillGroups>,
	/// What the upstream subscription asks for the fills now.
	pub ask: FillAsk,
	/// Asked groups no fill owes any more whose stream is still being read.
	reading: BTreeMap<u64, group::Consumer>,
	/// Asked groups no fill owes any more, already searched for streams still being read.
	draining: RangeSet<u64>,
	/// Groups the subscription said it will not deliver, and why.
	refused: RangeMap<u64, Refusal>,
	/// Groups below where a fill's range starts, by the asked run that range carries, which
	/// stand only while that range is live.
	skipped: RangeMap<u64, Range<u64>>,
	/// Groups dropped as stale, which a [`Recovery`] has yet to ask for.
	recover: RangeSet<u64>,
	/// Joined prefixes to check against fresh demand after readers see the verdict.
	recheck: RangeSet<u64>,
	/// Groups a [`Recovery`] asks for now, which the subscription leaves out meanwhile.
	recovering: RangeSet<u64>,
	/// Groups already recovered once, which a second stale drop refuses and which are recovered
	/// again only for a fill that can hold what lands (see [`Self::lapse`]).
	recovered: RangeSet<u64>,
	/// The subscriptions recovering them.
	recoveries: Vec<Recovery>,
	eviction: Option<Box<crate::clock::Deadline>>,
}

impl RangeFills {
	/// The fills of a copy whose upstream speaks `version`.
	pub fn new(version: lite::Version, runtime: &crate::clock::Deadlines) -> Self {
		Self {
			per_run: !version.has_ranges(),
			eviction: Some(Box::new(crate::clock::Deadline::new(runtime))),
			..Default::default()
		}
	}

	/// The fills of a copy whose subscription is over, each run on a subscription of its own,
	/// which any version carries.
	#[cfg(test)]
	pub fn per_run() -> Self {
		Self {
			per_run: true,
			..Default::default()
		}
	}

	/// Close the feed's fill ranges. Held fills and their separate recoveries outlive it.
	pub fn finish_feed(mut self) -> Self {
		self.per_run = true;
		self.ask = FillAsk::default();
		self.reading.clear();
		self.draining.clear();
		self.skipped.clear();
		self
	}

	/// Whether no fill is held, asked for, or recovering.
	pub fn is_empty(&self) -> bool {
		self.held.is_empty() && self.ask.is_empty() && self.recoveries.is_empty()
	}

	/// Whether [`Self::poll`] would do no work at all.
	pub fn is_idle(&self) -> bool {
		self.held.is_empty()
			&& self.recover.is_empty()
			&& self.recoveries.is_empty()
			&& self.ask.is_empty()
			&& self.refused.is_empty()
			&& self.recovering.is_empty()
			&& self.recovered.is_empty()
			&& self.reading.is_empty()
			&& self.draining.is_empty()
	}

	pub fn push(&mut self, fill: track::FillGroups) {
		self.held.push(fill);
	}

	/// The subscription will not deliver `groups`: a fill owing one is answered with `refusal`,
	/// or recovered once when the refusal says another request may still get it.
	pub fn refuse(&mut self, groups: Range<u64>, refusal: Refusal) {
		if self.ask.groups.is_empty() {
			return;
		}
		// Only what a fill asked for: a fill asks for nothing the subscription dropped
		// before it.
		let asked: Vec<_> = self
			.ask
			.groups
			.overlapping(&groups)
			.map(|run| run.start.max(groups.start)..run.end.min(groups.end))
			.collect();
		for groups in asked {
			if refusal.recovers() {
				for fresh in self.recovered.gaps(&groups).collect::<Vec<_>>() {
					self.recover.insert(fresh);
				}
				// Recovered once already: this drop stands for the fills owing it now, except where
				// a recovery still out asks for it, whose answer it waits on.
				for again in self.recovered.overlapping(&groups).cloned().collect::<Vec<_>>() {
					let again = again.start.max(groups.start)..again.end.min(groups.end);
					for stands in self.recovering.gaps(&again).collect::<Vec<_>>() {
						self.refused.insert(stands, refusal.clone());
					}
				}
				continue;
			}
			self.refused.insert(groups, refusal.clone());
		}
	}

	/// The subscription's range for the asked run `run` starts past `groups`, which it will not
	/// deliver while that range is live.
	pub fn skip(&mut self, run: Range<u64>, groups: Range<u64>) {
		if !groups.is_empty() {
			self.skipped.insert(groups, run);
		}
	}

	/// A fresh subscription may deliver what the last one refused.
	pub fn forget_refused(&mut self) {
		self.refused = Default::default();
		self.skipped = Default::default();
	}

	/// What the recoveries still out cover: each its groups less what it refused and handed
	/// over.
	fn cover(&mut self) {
		let mut still = self.recheck.clone();
		for recovery in &self.recoveries {
			for gap in recovery.released.gaps(&recovery.groups) {
				still.insert(gap);
			}
		}
		self.recovering = still;
	}

	/// Take the refusals a recovery made since the last poll, once: each answers the fills
	/// owing its groups now, and [`Self::forget_answered`] ends it with them, so a later request
	/// for the same groups asks again rather than reading it back.
	/// The groups taken leave the recovery's coverage in `released`.
	fn take_refused(
		&mut self,
		fresh: &mut RangeMap<u64, Refusal>,
		released: &mut RangeSet<u64>,
		mut retry: Option<&mut RangeSet<u64>>,
	) {
		for (groups, refusal) in std::mem::take(fresh) {
			self.recovering.remove(groups.clone());
			if matches!(refusal, Refusal::Stale) {
				for gap in released.gaps(&groups) {
					if let Some(retry) = retry.as_mut() {
						retry.insert(gap);
					} else {
						// A later, wider reader can still recover this prefix while
						// the rest of the original fill drains.
						for fill in &self.held {
							refusal.answer(fill, gap.clone());
						}
					}
				}
			} else {
				self.refused.insert(groups.clone(), refusal);
			}
			released.insert(groups);
		}
	}

	/// A refusal answers only the fills owing it now: once no held fill covers its groups, a
	/// later request asks again, and a loss it named stays recorded on the track alone.
	fn forget_answered(&mut self) {
		// Trimmed to the groups a held fill still covers.
		let mut covered = RangeSet::new();
		for fill in &self.held {
			let groups = fill.start().group..fill.end();
			if !groups.is_empty() {
				covered.insert(groups);
			}
		}
		let span = self
			.refused
			.iter()
			.map(|(groups, _)| groups.clone())
			.reduce(|a, b| a.start.min(b.start)..a.end.max(b.end));
		let Some(span) = span else {
			return;
		};
		for gap in covered.gaps(&span).collect::<Vec<_>>() {
			self.refused.remove(gap);
		}
	}

	/// Record `groups` recovered once already.
	#[cfg(test)]
	pub fn recovered_once(&mut self, groups: Range<u64>) {
		self.recovered.insert(groups);
	}

	/// Record `groups` answered skipped by a recovery.
	#[cfg(test)]
	pub fn refused_skipped(&mut self, groups: Range<u64>) {
		self.refused.insert(groups, Refusal::Skipped);
	}

	/// Whether a [`Recovery`] is still out.
	#[cfg(test)]
	pub fn recovering(&self) -> bool {
		!self.recoveries.is_empty()
	}

	/// The keys of `groups` neither the subscription said it will not deliver nor the
	/// subscriber's own range starts past: a refusal answers only its own keys, so a group
	/// past a skipped run is still owed.
	fn unrefused(&self, groups: Range<u64>) -> Vec<Range<u64>> {
		let mut owed = RangeSet::new();
		owed.insert(groups.clone());
		for (refused, _) in self.refused.overlapping(&groups) {
			owed.remove(refused.clone());
		}
		for (skipped, _) in self.skipped.overlapping(&groups) {
			owed.remove(skipped.clone());
		}
		owed.iter().cloned().collect()
	}

	/// Only readers covering the requested run contribute to its budget.
	fn max_age(&self, groups: &Range<u64>) -> Duration {
		self.held
			.iter()
			.filter(|fill| fill.start().group < groups.end && groups.start < fill.end())
			.map(|fill| track::budget(fill.max_delay()))
			.max()
			.unwrap_or(Duration::MAX)
	}

	/// `groups` with the runs only known skips part joined into one, which one request answers:
	/// history the publisher expired is as many runs as it had groups.
	fn across_skips(&self, mut groups: RangeSet<u64>) -> RangeSet<u64> {
		let (Some(first), Some(last)) = (groups.first(), groups.last()) else {
			return groups;
		};
		let span = first.start..last.end;
		let skips: RangeSet<u64> = (self.refused.overlapping(&span))
			.filter(|(_, refusal)| **refusal == Refusal::Skipped)
			.map(|(skip, _)| skip.start.max(span.start)..skip.end.min(span.end))
			.collect();
		let gaps: Vec<_> = groups.gaps(&span).collect();
		for gap in gaps {
			if skips.gaps(&gap).next().is_none() {
				groups.insert(gap);
			}
		}
		groups
	}

	/// Why the subscription will not deliver the run of groups from `first`, if it said so.
	fn refusal(&self, first: u64) -> Option<(Range<u64>, Refusal)> {
		if let Some((groups, refusal)) = self.refused.get_key_value(&first) {
			return Some((groups.clone(), refusal.clone()));
		}
		// The subscriber's own range starting past them says nothing of the source.
		let (groups, _) = self.skipped.get_key_value(&first)?;
		Some((groups.clone(), Refusal::Passing(StreamError::NotFound)))
	}

	/// Recover `groups` no more. The track may forget a debt eviction before the
	/// fill answers it, so also use the evidence kept by the fill itself. What a debt `evicted`
	/// goes back to its readers, each to board a flight of its own, if the track serves one: the
	/// source still has it. The rest is refused, for this demand only.
	fn refuse_unholdable(
		&mut self,
		serving: &track::Producer,
		groups: Range<u64>,
		unfit: &RangeSet<u64>,
		evicted: &RangeSet<u64>,
	) {
		let mut unholdable = serving.unholdable(groups.clone());
		unholdable.extend(
			unfit
				.overlapping(&groups)
				.map(|run| run.start.max(groups.start)..run.end.min(groups.end)),
		);
		for run in unholdable {
			if serving.flies_lost() {
				for landed in evicted.overlapping(&run) {
					let landed = landed.start.max(run.start)..landed.end.min(run.end);
					self.refused.insert(landed, Refusal::Evicted);
				}
			}
			for left in self.refused.gaps(&run).collect::<Vec<_>>() {
				self.refused.insert(left, Refusal::Passing(StreamError::Evicted));
			}
		}
	}

	/// Hand the groups of `run` recovered once already back to the readers of `fill`, unless it
	/// can hold what lands: they landed, and the cache evicted them before the fill answered.
	/// Recovered again for a fill that holds nothing, they would be evicted again, forever. Each
	/// reader asks again once it reads them next, on a fill that holds them for it. What the fill
	/// knows would go the same way again is left for [`Self::refuse_unholdable`]. Returns whether
	/// any were handed back.
	fn lapse(&self, fill: &track::FillGroups, run: &Range<u64>) -> bool {
		if !self.recovered.overlaps(run) || fill.can_hold() {
			return false;
		}
		let mut judged = fill.unfit();
		judged.extend(self.recovering.iter().cloned());
		let mut lapsed = false;
		for again in self.recovered.overlapping(run) {
			let again = again.start.max(run.start)..again.end.min(run.end);
			for landed in judged.gaps(&again) {
				for groups in self.unrefused(landed) {
					lapsed |= fill.lapse_groups(groups);
				}
			}
		}
		lapsed
	}

	/// Settle each held fill against what the subscription refused, open a [`Recovery`] for
	/// each run it will not deliver, and recompute what to ask. `accounted` is the tail of
	/// the subscription the fills ride, if one is open, and `read` whether anyone still reads
	/// the track. Returns whether the ask changed, or the protocol violation a recovery's
	/// publisher committed.
	pub fn poll(
		&mut self,
		serve: &TrackServe,
		serving: &track::Producer,
		accounted: Option<&kio::Producer<Tail>>,
		read: bool,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if self.held.is_empty() && self.recover.is_empty() && self.recoveries.is_empty() && self.ask.is_empty() {
			self.recheck.clear();
			if let Some(eviction) = &mut self.eviction {
				eviction.set(None);
			}
			self.refused.clear();
			self.recovering.clear();
			self.recovered.clear();
			self.reading.clear();
			self.draining.clear();
			return Ok(false);
		}
		// What the copy records skipped is never produced, such as the starts inside a whole
		// group's span, which its GROUP_END names rather than a SUBSCRIBE_SKIP: a fill owing one
		// is answered as a SUBSCRIBE_SKIP answers it, rather than asked or recovered again.
		let mut skipped = Vec::new();
		for fill in &self.held {
			if let Some(run) = fill.next_run() {
				skipped.extend(fill.skipped(run).iter().cloned());
			}
		}
		for groups in skipped {
			for gap in self.refused.gaps(&groups).collect::<Vec<_>>() {
				self.refused.insert(gap, Refusal::Skipped);
			}
		}
		let mut asked = RangeSet::new();
		let mut unfit = RangeSet::new();
		let mut evicted = RangeSet::new();
		for fill in self.held.iter().filter(|fill| !fill.is_paced()) {
			while let Some(run) = fill.next_run() {
				if !self.lapse(fill, &run) {
					asked.insert(run);
					break;
				}
			}
			unfit.extend(fill.unfit());
			evicted.extend(fill.evicted());
		}
		// The groups the subscription already spent (accounted for, or forgot whether it did),
		// which it never sends again, are
		// recovered on their own, as often as the cache evicts them before a reader takes them
		// while a fill could hold them: a fill holds the first to land until its reader takes
		// it, so each recovery serves at least that one. Past that, the pool would evict a
		// recovered group again as it lands, so one recovered already goes back to its readers to
		// board flights, or is refused where the track serves none, rather than
		// recovered again without end. A fill whose answer no reader picked up yet asks for
		// nothing more.
		if let Some(accounted) = accounted
			&& !asked.is_empty()
		{
			let _ = accounted.poll_ref(waiter, |tail| {
				let now = loop {
					let now = serve.subscriber.runtime.now();
					let Some(eviction) = &mut self.eviction else {
						break now;
					};
					let next = asked
						.iter()
						.filter_map(|run| tail.eviction_expiry(run.clone(), now))
						.min();
					eviction.set(next);
					if next.is_none() || eviction.poll(waiter).is_pending() {
						break now;
					}
				};
				for run in asked.iter() {
					for gone in tail.spent(run.clone(), now) {
						for gap in self.recovering.gaps(&gone).collect::<Vec<_>>() {
							for owed in self.unrefused(gap) {
								for once in self.recovered.overlapping(&owed).cloned().collect::<Vec<_>>() {
									let once = once.start.max(owed.start)..once.end.min(owed.end);
									self.refuse_unholdable(serving, once, &unfit, &evicted);
								}
								for fresh in self.refused.gaps(&owed).collect::<Vec<_>>() {
									self.recover.insert(fresh);
								}
							}
						}
					}
				}
				Poll::<()>::Pending
			});
		} else if let Some(eviction) = &mut self.eviction {
			eviction.set(None);
		}
		// The last ask may predate the fills held now.
		let priority = self
			.held
			.iter()
			.map(|fill| fill.priority())
			.fold(self.ask.priority, i8::max);
		let recover = std::mem::take(&mut self.recover);
		for run in self.across_skips(recover).iter() {
			// Only fills covering this run contribute to its budget. History needs all of it.
			let max_age = self.max_age(run);
			if !self.per_run {
				self.recovered.insert(run.clone());
			}
			self.recovering.insert(run.clone());
			self.recoveries
				.push(Recovery::new(serve, serving, run.clone(), priority, max_age));
		}
		// Recompute demand on the poll after OLD. Readers that adopted the
		// track verdict have withdrawn their keys by the time they poll again.
		for run in std::mem::take(&mut self.recheck).iter() {
			for held in asked.overlapping(run) {
				let groups = held.start.max(run.start)..held.end.min(run.end);
				let max_age = self.max_age(&groups);
				let mut retry = Recovery::new(serve, serving, groups, priority, max_age);
				retry.retry = true;
				self.recoveries.push(retry);
			}
		}
		// OLD is already recorded on the track with its budget and end. Only the
		// reader can decide whether that settles it. A Joined START can also omit
		// a prefix without a verdict. Retry outstanding keys once under the current budget.
		let mut done = Vec::new();
		let mut retry = RangeSet::new();
		let mut recoveries = std::mem::take(&mut self.recoveries);
		for recovery in &mut recoveries {
			if let Poll::Ready(refused) = recovery.poll(waiter) {
				recovery.fresh = refused?;
				done.push(recovery.groups.clone());
			}
			if recovery.fresh.is_empty() {
				continue;
			}
			let retry_stale = recovery
				.max_delay
				.is_some_and(|max| !recovery.retry || self.max_age(&recovery.groups) > max);
			self.take_refused(
				&mut recovery.fresh,
				&mut recovery.released,
				retry_stale.then_some(&mut retry),
			);
		}
		recoveries.retain(|recovery| !matches!(recovery.state, RecoveryState::Done));
		self.recoveries = recoveries;
		if !retry.is_empty() {
			self.recheck = retry;
			waiter.waker().wake_by_ref();
		}
		// Rebuilt from those still out, so one ending leaves a later one's coverage of the same
		// groups intact.
		self.cover();
		if self.per_run {
			// A legacy recovery caps at the first group it gets. Only its final
			// range has been tried, and explicit upstream verdicts still stand.
			for groups in done {
				self.recovered.insert(groups.clone());
				for gap in self.recovering.gaps(&groups).collect::<Vec<_>>() {
					for owed in self.unrefused(gap) {
						for run in asked.overlapping(&owed) {
							let still = run.start.max(owed.start)..run.end.min(owed.end);
							self.refuse_unholdable(serving, still, &unfit, &evicted);
						}
					}
				}
			}
		}

		let mut ask = FillAsk::default();
		// Every run a held fill still owes, recovered or not.
		let mut owed = RangeSet::new();
		let mut held = std::mem::take(&mut self.held);
		// Not asked of the subscription: a run being recovered waits on its own, and a group
		// already refused is answered once its fill reaches it.
		let mut waiting = self.recovering.clone();
		for (groups, _) in self.refused.iter() {
			waiting.insert(groups.clone());
		}
		let this = &*self;
		held.retain_mut(|fill| {
			if fill.poll_withdrawn(waiter).is_ready() {
				return false;
			}
			// Arms every input of the owed groups: readers, answers, and the cache.
			let _ = fill.poll_wanted_changed(waiter);
			loop {
				// Answered, it is kept while a reader has yet to take what it holds.
				let Some(run) = fill.next_run() else {
					return fill.is_holding();
				};
				// `next_run` extends from the group owed first, which the subscription may have
				// refused already. Refusing the run answers it, so the loop moves on past every
				// refusal in a row: working out the next run costs all the fill owes, and expired
				// history is refused group by group.
				let order = fill.order();
				let mut left = run.clone();
				while !left.is_empty() {
					let first = match order {
						Order::Ascending => left.start,
						Order::Descending => left.end - 1,
					};
					let Some((groups, refusal)) = this.refusal(first) else {
						break;
					};
					let groups = left.start.max(groups.start)..left.end.min(groups.end);
					match order {
						Order::Ascending => left.start = groups.end,
						Order::Descending => left.end = groups.start,
					}
					refusal.answer(fill, groups);
				}
				if left != run || (!fill.is_paced() && this.lapse(fill, &run)) {
					continue;
				}
				owed.insert(run.clone());
				// With an answer no reader picked up yet, it keeps what it asked but asks for nothing
				// more: what lands meanwhile the cache may evict before the reader gets to it.
				let asked: Vec<Range<u64>> = match fill.is_paced() {
					true => this
						.ask
						.groups
						.overlapping(&run)
						.map(|asked| asked.start.max(run.start)..asked.end.min(run.end))
						.collect(),
					false => vec![run],
				};
				let mut wanted = false;
				for run in asked {
					for gap in waiting.gaps(&run) {
						wanted = true;
						ask.groups.insert(gap);
					}
				}
				if wanted {
					ask.add(fill);
				}
				return true;
			}
		});
		self.held = held;
		ask.groups = self.across_skips(ask.groups);

		self.forget_answered();

		// Before lite-07, and on a finished copy, each run goes out on a subscription of its own:
		// no active subscription carries fills.
		if self.per_run && !ask.groups.is_empty() {
			self.recover = std::mem::take(&mut ask.groups);
			return self.poll(serve, serving, accounted, read, waiter);
		}

		// A recovery no held fill owes any group of is cancelled, once none of its streams is
		// still being read or nobody reads the track, and a group is recovered once for the
		// fills owing it now: a later request for it may recover it again.
		self.recoveries
			.retain(|recovery| owed.overlaps(&recovery.groups) || (read && recovery.reading()));
		self.cover();
		let recovered: Vec<_> = self.recovered.iter().cloned().collect();
		self.recovered = RangeSet::new();
		for run in recovered {
			for kept in owed.overlapping(&run) {
				self.recovered.insert(kept.start.max(run.start)..kept.end.min(run.end));
			}
		}

		// A run stays asked whole while a fill still owes any of it, so the subscription
		// changes once as a run is asked and once as it is done, and the streams of its
		// answered groups keep arriving. One no fill owes stays while any of its streams is
		// still being read and someone reads the track, each group searched for once. The
		// copy's own outcome says so: a reader's end would ask a flight for what the copy
		// lacks, which nobody here reads.
		self.reading.retain(|_, group| group.poll_closed(waiter).is_pending());
		let edge = serving.consume();
		let mut groups = ask.groups.clone();
		let mut draining = RangeSet::new();
		for run in self.ask.groups.iter() {
			if ask.groups.overlaps(run) {
				groups.insert(run.clone());
			}
			if !read {
				continue;
			}
			// Adjacent asks merge. The answered part of a still-wanted run can
			// be draining under a wider budget than the part still owed.
			for part in ask.groups.gaps(run) {
				for gap in self.draining.gaps(&part) {
					for key in edge.cached_groups(gap) {
						if let Some(group) = edge.peek_group(key)
							&& group.poll_closed(waiter).is_pending()
						{
							self.reading.insert(key, group);
						}
					}
				}
				if self.reading.range(part.clone()).next().is_some() {
					groups.insert(run.clone());
				}
				if groups.overlaps(run) {
					draining.insert(part);
				}
			}
		}
		self.reading.retain(|key, _| draining.contains(key));
		self.draining = draining;
		// A run being recovered leaves the subscription, even out of a run kept whole: the
		// subscription dropped it for good, so naming it there again only costs the publisher.
		for run in self.recovering.iter() {
			groups.remove(run.clone());
		}
		// A new live fill must not expire a history stream still arriving.
		if self.reading.keys().any(|key| groups.contains(key)) {
			ask.priority = ask.priority.max(self.ask.priority);
			if self.ask.order == Order::Descending {
				ask.order = Order::Descending;
			}
			ask.budget = ask.budget.max(self.ask.budget);
		}
		ask.groups = groups;
		if ask == self.ask {
			return Ok(false);
		}
		self.ask = ask;
		Ok(true)
	}

	/// The groups the ask leaves out on purpose: refused, or recovered on their own.
	pub fn avoid(&self) -> RangeSet<u64> {
		let mut avoid = self.recovering.clone();
		for (groups, _) in self.refused.iter() {
			avoid.insert(groups.clone());
		}
		avoid
	}

	/// Asking for `asked` from now on, the runs the subscription carries, retires the range
	/// of each run not asked whole any more, and what its start skipped with it.
	pub fn retire_skipped(&mut self, asked: &RangeSet<u64>) {
		let retired: Vec<_> = self
			.skipped
			.iter()
			.filter(|(_, run)| asked.get(&run.start) != Some(*run))
			.map(|(groups, _)| groups.clone())
			.collect();
		for groups in retired {
			self.skipped.remove(groups);
		}
	}
}

/// Why the subscription that asked for groups will not deliver them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
	/// The source never had them, as past the track's end: the track records the loss so no
	/// reader asks again.
	Lost,
	/// Never produced, as a SUBSCRIBE_SKIP declared: readers pass over them rather than losing
	/// them.
	Skipped,
	/// Judged stale under a budget (a SUBSCRIBE_OLD, or any drop before lite-07): a fill that
	/// asked for them is recovered once, since a request of its own may still get them.
	Stale,
	/// A lite-07 SUBSCRIBE_DROP, this subscription's alone: recovered once, as a stale drop is.
	Scoped,
	/// Delivered, and evicted with no room to hold it for a reader if it were again: each reader
	/// that asked for it boards a flight instead.
	Evicted,
	/// Not delivered on this subscription, which says nothing of the source.
	Passing(StreamError),
}

impl Refusal {
	/// Whether a fill that asked for the groups is recovered once before being answered.
	fn recovers(&self) -> bool {
		matches!(self, Self::Stale | Self::Scoped)
	}

	/// Answer `groups` of `fill`: a lost group is named dropped, a skipped
	/// one is passed over, and anything else is refused for now, recorded nowhere.
	fn answer(&self, fill: &track::FillGroups, groups: Range<u64>) {
		match self {
			Self::Lost => fill.drop_groups(groups),
			Self::Skipped => fill.skip_groups(groups),
			Self::Evicted => {
				fill.evict_groups(groups);
			}
			_ => fill.refuse_groups(groups, self.error()),
		}
	}

	/// The error a reader asking for the groups gets.
	pub(super) fn error(&self) -> Error {
		Error::Stream(match self {
			Self::Stale => StreamError::Old,
			Self::Lost | Self::Skipped | Self::Scoped => StreamError::NotFound,
			Self::Evicted => StreamError::Evicted,
			Self::Passing(err) => err.clone(),
		})
	}
}

/// A subscription asking again, for groups another one dropped as stale,
/// which a fill still owes, or, on a finished copy, for a time start it can't place. It lives
/// until each group arrives and its stream is read, or the publisher gives it up, then FINs
/// and waits for the publisher's FIN in reply.
pub(super) struct Recovery {
	serve: TrackServe,
	/// The copy the recovered groups land in, which records what the publisher skipped.
	serving: track::Producer,
	id: u64,
	groups: Range<u64>,
	/// Whether its range is final. Before lite-07 the subscription proves only the keys below
	/// its start, so it asks open, then caps once at the first group that arrives.
	capped: bool,
	/// A finite Joined range can omit groups still fresh for another reader.
	max_delay: Option<Duration>,
	/// Retry each missing prefix once, unless wider demand arrives while it is in flight.
	retry: bool,
	/// TEMPORARY MIGRATION, delete at the next version cut with [`Stall`]: armed once the cap
	/// left keys below the first group unaccounted for.
	stall: Option<Stall>,
	state: RecoveryState,
	/// The groups this subscription said it will not deliver, and why.
	refused: RangeMap<u64, Refusal>,
	/// Those [`RangeFills`] has yet to take: each refusal is handed over once.
	fresh: RangeMap<u64, Refusal>,
	/// The groups it refused and handed over, which it no longer covers, so a later request
	/// for them asks again rather than waiting on its other streams.
	released: RangeSet<u64>,
	/// Where the publisher started its range, once it said: `None` inside for no group to
	/// deliver.
	start: Option<Option<u64>>,
}

enum RecoveryState {
	Establish(Box<Establish>),
	/// Open, recording its SUBSCRIBE_START and SUBSCRIBE_END as a subscription does.
	Active {
		sub: Box<SubStream>,
		/// Once the publisher FINs unprompted, as a finished track's does before lite-07, the
		/// tail it leaves: group streams it opened may still be landing.
		draining: Option<Box<Settle>>,
	},
	/// The subscription failed to open or was reset: everything left is refused.
	Done,
}

impl Recovery {
	pub(super) fn new(
		serve: &TrackServe,
		serving: &track::Producer,
		groups: Range<u64>,
		priority: i8,
		max_age: Duration,
	) -> Self {
		// Before lite-07 the start is the answer, which the publisher gives only once a group in
		// range can start it, so the range stays open until the start caps it: only upstream
		// knows which group it still holds past the run.
		//
		// That includes a run whose end is a group already arriving live: a reader whose cache
		// holds nothing asks for the gap below it, and the publisher answers with that group's
		// start, which is enough to account for the gap, so the fill delivers nothing itself
		// (the group arrives live). The extra SUBSCRIBE is kept: ending the range at the gap
		// would still cost the round trip, and could leave the fill waiting on a start the
		// publisher has no group to give.
		let one_start = !serve.subscriber.version.has_group_end();
		let end = (!one_start).then_some(groups.end);
		let subscription = Subscription::default()
			.with_ranges(track::Range::span(Some(groups.start), end))
			.prioritized(priority)
			.ordered(Order::Ascending);
		let max = track::max_of(max_age).filter(|_| serve.subscriber.version.has_ranges());
		let ranges = vec![
			FillAsk::range(Position::group(groups.start), end.map(Position::group), max).with_policy(lite::Policy {
				priority,
				order: Order::Ascending,
			}),
		];
		let budget = track::budget(max);
		Self::open(serve, serving, groups, subscription, ranges, !one_start, budget)
	}

	/// Lite-07: a one-shot time-containment probe `[Time(time), Time(time)]` on a finished copy.
	pub(super) fn probe(serve: &TrackServe, serving: &track::Producer, time: u64, priority: i8) -> Self {
		let groups = time..time.saturating_add(1);
		let subscription = Subscription::default()
			.with_ranges([track::Range {
				start: track::Start::Time(time),
				end: Some(time),
				..Default::default()
			}])
			.prioritized(priority)
			.ordered(Order::Ascending);
		let ranges = vec![
			lite::Range {
				start: Some(lite::Anchor::Time(time)),
				end: Some(lite::Anchor::Time(time)),
				..lite::Range::OPEN
			}
			.with_policy(lite::Policy {
				priority,
				order: Order::Ascending,
			}),
		];
		let budget = Duration::MAX;
		Self::open(serve, serving, groups, subscription, ranges, true, budget)
	}

	fn open(
		serve: &TrackServe,
		serving: &track::Producer,
		groups: Range<u64>,
		subscription: Subscription,
		ranges: Vec<lite::Range>,
		capped: bool,
		budget: Duration,
	) -> Self {
		let one_shot = serve.subscriber.version.keeps_subscribe_open();
		let copy = super::Accepted {
			recovery: Some(budget),
			producer: serving.clone(),
			framing: lite::Framing::new(serving.info(), serve.subscriber.version),
		};
		tracing::debug!(track = %serve.name, ?groups, one_shot, "recovering groups");
		let request = super::Request {
			subscription,
			ranges,
			max_age: None,
			reopened: false,
			has_live_join: false,
		};
		let mut establish = serve.register(request, &serving.consume(), Some(copy));
		establish.fin = one_shot;
		Self {
			serve: serve.clone(),
			serving: serving.clone(),
			id: establish.id,
			groups,
			capped,
			max_delay: track::max_of(budget),
			retry: false,
			stall: None,
			state: RecoveryState::Establish(Box::new(establish)),
			refused: Default::default(),
			fresh: Default::default(),
			released: Default::default(),
			start: None,
		}
	}

	/// Where the publisher said its range starts, if it did and any group is left to deliver.
	pub(super) fn start(&self) -> Option<u64> {
		self.start.flatten()
	}

	/// Where the publisher started its range, once readers can read from there: it said no
	/// group is left at or before its first key, or a start past that key, or the stream of
	/// the group it starts at arrived. `None` inside for no group to deliver.
	///
	/// Pending wakes `waiter` as that stream's header lands, but only [`Self::poll`] as the
	/// publisher says where it starts, so call it after that.
	pub(super) fn poll_landed(&self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let Some(start) = self.start else {
			return Poll::Pending;
		};
		match (start, &self.state) {
			(Some(group), RecoveryState::Active { sub, .. }) if group <= self.groups.start => {
				if sub.tail.read().first_group().is_some() {
					return Poll::Ready(start);
				}
				let tail = sub.tail.consume();
				let arrived = tail.poll(waiter, |tail| match tail.first_group() {
					Some(_) => Poll::Ready(()),
					None => Poll::Pending,
				});
				match arrived {
					Poll::Ready(Ok(())) => Poll::Ready(start),
					// Once the subscription is gone, `poll` answers.
					Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
				}
			}
			_ => Poll::Ready(start),
		}
	}

	/// Whether a stream of the subscription is still being read, which cancelling would cut.
	pub(super) fn reading(&self) -> bool {
		match &self.state {
			RecoveryState::Active { sub, .. } => sub.tail.read().is_reading(),
			_ => false,
		}
	}

	/// End the subscription, refusing what is left of the groups with `err`, as nothing more
	/// will arrive on it.
	pub(super) fn end(&mut self, err: StreamError) {
		let state = std::mem::replace(&mut self.state, RecoveryState::Done);
		let mut owed = RangeSet::new();
		if !self.groups.is_empty() {
			owed.insert(self.groups.clone());
		}
		if let RecoveryState::Active { sub, .. } = &state {
			for arrived in sub.tail.read().accounted(self.groups.clone()) {
				owed.remove(arrived);
			}
		}
		for (refused, _) in self.refused.iter() {
			owed.remove(refused.clone());
		}
		for gap in owed.iter() {
			self.refused.insert(gap.clone(), Refusal::Passing(err.clone()));
			self.fresh.insert(gap.clone(), Refusal::Passing(err.clone()));
		}
		self.serve.subscriber.remove_subscribe(self.id);
		match state {
			RecoveryState::Establish(est) => est.abort(&Error::Stream(StreamError::Cancel)),
			RecoveryState::Active {
				mut sub,
				draining: None,
			} => sub.stream.reader.abort(&Error::Stream(StreamError::Cancel)),
			_ => {}
		}
	}

	/// Ready once the recovery is over, with the groups it refused, or with the protocol
	/// violation its publisher committed, which the subscription's would be too.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<RangeMap<u64, Refusal>, Error>> {
		loop {
			match &mut self.state {
				RecoveryState::Establish(est) => match ready!(est.poll(waiter)) {
					Ok(active) => {
						self.state = RecoveryState::Active {
							sub: Box::new(active),
							draining: None,
						}
					}
					Err(err) => {
						tracing::debug!(%err, "recovery subscribe failed");
						self.end(StreamError::from(&err));
					}
				},
				RecoveryState::Active { sub: active, draining } => {
					if let Poll::Ready(Err(err)) = active.stream.poll_flush(waiter) {
						tracing::debug!(%err, "recovery subscribe write failed");
					}
					// The publisher is done, so only its streams still landing are waited for,
					// at most the grace, before what is left is refused. A proven tail waits only
					// for what lies above the runs it forgot: below them it lost proof, so that part
					// is refused for the fill to ask again.
					if let Some(settle) = draining {
						let groups = self.groups.clone();
						let mut lost = false;
						ready!(settle.poll(waiter, |tail, now| {
							lost = tail.lost(std::slice::from_ref(&groups), now);
							tail.answered(groups.clone(), now)
						}));
						let err = match lost {
							true => StreamError::Unroutable,
							false => StreamError::NotFound,
						};
						self.end(err);
						continue;
					}
					// TEMPORARY MIGRATION, see [`Stall`]: what is still owed once the grace passed
					// with no progress is refused for now, as this route cannot account for it.
					// Asked a key at a time instead, a sparse span would cost a request per key.
					if let Some(stall) = &mut self.stall {
						let stalled = {
							let tail = active.tail.read();
							stall.poll(&tail, waiter).is_ready() && !tail.covers(self.groups.clone())
						};
						if stalled {
							tracing::debug!(track = %self.serve.name, groups = ?self.groups, "recovery stalled");
							self.end(StreamError::Unroutable);
							continue;
						}
					}
					// FIN once every group is accounted for and read, as a subscriber does once
					// its tail settles, and the publisher FINs in reply; after any update, whose
					// flush wakes this again.
					if active.stream.is_ready() {
						let groups = self.groups.clone();
						// Before lite-07 a relay's start may be its source's, raised to the floor, which
						// names no group: only a group that arrives proves one, so the range waits
						// for one past the start, then stops there. What lies between is named by the
						// publisher's drops, or given up with the grace.
						let capping = !self.capped && active.started.is_some();
						let seen = match active.tail.consume().poll(waiter, |tail| {
							if capping
								&& let Some(first) = tail.first_group()
								&& first >= groups.start
							{
								return Poll::Ready(Some(first));
							}
							match tail.covers(groups.clone()) && !tail.is_reading() {
								true => Poll::Ready(None),
								false => Poll::Pending,
							}
						}) {
							Poll::Ready(Ok(first)) => Some(first),
							// The tail is gone, as the subscription ended.
							Poll::Ready(Err(_)) => Some(None),
							Poll::Pending => None,
						};
						match seen {
							Some(Some(first)) => {
								self.groups = groups.start..groups.end.min(first.saturating_add(1));
								self.capped = true;
								cap(&self.groups, active)?;
								// TEMPORARY MIGRATION, see [`Stall`].
								if !active.tail.read().covers(self.groups.clone()) {
									self.stall = Some(Stall::new(&self.serve.subscriber.runtime, &active.tail.read()));
								}
								continue;
							}
							Some(None) => {
								let _ = active.stream.finish();
							}
							None => {}
						}
					}
					let res = match ready!(active.answers.poll(&mut active.stream.reader, waiter)) {
						Ok(res) => res,
						Err(_) => {
							self.end(StreamError::Unroutable);
							continue;
						}
					};
					let now = self.serve.subscriber.runtime.now();
					let version = self.serve.subscriber.version;
					let groups = self.groups.clone();
					// TEMPORARY MIGRATION, see [`Stall`]: the publisher is still answering.
					if let Some(stall) = &mut self.stall {
						stall.restart();
					}
					// Where the SUBSCRIBE_START's answer for the groups below its start ends.
					let answered = active
						.started
						.map(|start| start.unwrap_or(groups.end).clamp(groups.start, groups.end));
					// What the publisher gives up of the groups, accounted for in the tail, refused
					// from `from` on.
					let mut given_up = |given: Range<u64>, refusal: Refusal, from: Option<u64>| {
						if let Ok(mut tail) = active.tail.write() {
							tail.account(given.clone(), now);
						}
						let given = given.start.max(groups.start).max(from.unwrap_or(0))..given.end.min(groups.end);
						if !given.is_empty() {
							self.refused.insert(given.clone(), refusal.clone());
							self.fresh.insert(given, refusal);
						}
					};
					match res {
						// One start, for its one range.
						Recv::Message(lite::SubscribeResponse::Start(start))
							if active.started.is_none() && start.id == 0 =>
						{
							let from = start.start.unwrap_or(groups.end);
							// Lite-07 has already sent FIN. Leave the prefix outstanding until
							// the peer's verdicts or FIN so a reset still answers the gaps.
							if !version.has_skip() {
								let prefix = groups.start..from.clamp(groups.start, groups.end);
								given_up(prefix, Refusal::Passing(StreamError::NotFound), None);
							}
							active.started = Some(start.start);
							self.start = Some(start.start);
							// The copy's own feed may have ended short of it.
							if let lite::Edge::Largest(largest) = start.largest {
								self.serving.report_largest(largest.position, largest.ended);
							}
							// Starting past the run answers all of it, so nothing more is asked.
							if !self.capped && from >= groups.end && active.stream.writer.is_some() {
								self.capped = true;
								cap(&self.groups, active)?;
							}
						}
						// Only legacy drops leave START's answer standing.
						Recv::Message(lite::SubscribeResponse::Drop(dropped)) => {
							if version.has_skip() {
								given_up(dropped.groups, Refusal::Passing(StreamError::NotFound), None);
							} else {
								given_up(dropped.groups, Refusal::Stale, answered);
							}
						}
						// Never produced, such as the keys between two sparse group starts: the copy
						// records the skip, as the subscription itself does, and a fill owing one is
						// answered rather than asked again.
						Recv::Message(lite::SubscribeResponse::Skip(skipped)) => {
							if !skipped.groups.is_empty() {
								self.serving.skip_received(skipped.groups.clone());
								given_up(skipped.groups, Refusal::Skipped, None);
							}
						}
						Recv::Message(lite::SubscribeResponse::Old(old)) => {
							let named = old.groups.start.max(groups.start)..old.groups.end.min(groups.end);
							self.serving.give_up(named, track::Hole::stale(old.max_age));
							given_up(old.groups, Refusal::Stale, None);
						}
						// Nothing at or past the track's end will be produced. Lite-05 specified an
						// inclusive end, which `@moq/net` 0.1.3 to 0.1.9 sent, so its end group may
						// still be in flight: the tail settles it instead.
						Recv::Message(lite::SubscribeResponse::End(finish)) if active.end.is_none() => {
							let end = match version {
								lite::Version::Lite05 => finish.group.saturating_add(1),
								_ => finish.group,
							};
							given_up(end.max(groups.start)..groups.end, Refusal::Lost, None);
							active.end = Some(finish);
						}
						Recv::Message(lite::SubscribeResponse::Ok(_)) => {}
						// A second START or END, or a START for a range it never asked.
						Recv::Message(msg) => {
							tracing::warn!(?msg, "unexpected recovery subscribe response");
							return Poll::Ready(Err(super::protocol_violation(
								&self.serve.subscriber.session,
								Error::ProtocolViolation,
							)));
						}
						// The publisher FINs in reply to ours. On one-shot SUBSCRIBE+FIN, QUIC does
						// not order the bidi FIN behind uni Group Streams, so wait for any stream
						// still arriving/reading before removing the subscription entry. Lite-07
						// names every start without a grace timer.
						Recv::Ended if active.stream.writer.is_none() => {
							// START rules out delivery, but only FIN rules out a more specific
							// verdict. Include refusals already handed to fills in earlier polls.
							if version.has_skip()
								&& let Some(end) = answered
								&& groups.start < end
							{
								let prefix = groups.start..end;
								if let Ok(mut tail) = active.tail.write() {
									tail.account(prefix.clone(), now);
								}
								for gap in self.refused.gaps(&prefix) {
									self.fresh.insert(
										gap,
										if self.max_delay.is_some() {
											Refusal::Stale
										} else {
											Refusal::Passing(StreamError::NotFound)
										},
									);
								}
							}
							let settled = {
								let tail = active.tail.read();
								tail.covers(groups.clone()) && !tail.is_reading()
							};
							if settled {
								self.end(StreamError::NotFound);
							} else {
								let settle = Settle::new(&self.serve.subscriber.runtime, active.tail.consume());
								let settle = match version.has_skip() {
									true => settle,
									false => settle.at_most(crate::tail::GRACE),
								};
								*draining = Some(Box::new(settle));
							}
						}
						Recv::Ended
							if version == lite::Version::Lite05 && active.end.is_some() && active.started.is_none() =>
						{
							self.end(StreamError::NotFound);
						}
						// Or once it finished the track, before every stream it opened landed.
						Recv::Ended if active.end.is_some() => {
							// At most the grace: no max delay bounds the tail's own, and before lite-07
							// nothing names a key after the FIN.
							*draining = Some(Box::new(
								Settle::new(&self.serve.subscriber.runtime, active.tail.consume())
									.at_most(crate::tail::GRACE),
							));
						}

						Recv::Ended => {
							tracing::warn!("recovery subscribe ended without SUBSCRIBE_END");
							return Poll::Ready(Err(super::protocol_violation(
								&self.serve.subscriber.session,
								Error::ProtocolViolation,
							)));
						}
						// Malformed bytes are a violation, as on the subscription itself.
						Recv::Malformed(err) => {
							tracing::warn!(%err, "malformed recovery subscribe response");
							return Poll::Ready(Err(super::protocol_violation(
								&self.serve.subscriber.session,
								Error::ProtocolViolation,
							)));
						}
						// A reset, or a FIN inside a message, gives up what is left with its reason.
						Recv::Reset(err, _) | Recv::Truncated(err) => {
							tracing::debug!(%err, "recovery subscribe ended");
							self.end(StreamError::from(&err));
						}
					}
				}
				// Only what was not handed over while it was out.
				RecoveryState::Done => return Poll::Ready(Ok(std::mem::take(&mut self.fresh))),
			}
		}
	}
}

/// TEMPORARY MIGRATION, delete at the next version cut, once no relay of the previous release is
/// left: how long a capped recovery may go without progress before what it still owes is refused.
///
/// A relay of the previous release starts a recovery at its floor, then sends the next group it
/// holds and never accounts for the keys between: it read a SUBSCRIBE asking no max delay as a
/// 285,000-year grace, so it never asks its own upstream. A current one
/// answers them once its own upstream does, which may take longer than the grace behind a slow
/// or deep chain, so the grace restarts on every response and data stream instead of running
/// from the cap.
struct Stall {
	runtime: crate::clock::Deadlines,
	deadline: crate::clock::Deadline,
	/// The tail's streams received and whether one is being read, when last seen.
	seen: (u64, bool),
}

impl Stall {
	fn new(runtime: &crate::clock::Deadlines, tail: &Tail) -> Self {
		Self {
			runtime: runtime.clone(),
			deadline: crate::clock::Deadline::after(runtime, crate::tail::GRACE),
			seen: (tail.streams(), tail.is_reading()),
		}
	}

	/// Restart the grace, as the publisher made progress.
	fn restart(&mut self) {
		self.deadline.set(self.runtime.now().checked_add(crate::tail::GRACE));
	}

	/// Ready once the grace passed with no stream arriving, being read, or finishing.
	fn poll(&mut self, tail: &Tail, waiter: &kio::Waiter) -> Poll<()> {
		let seen = (tail.streams(), tail.is_reading());
		if seen != self.seen || seen.1 {
			self.seen = seen;
			self.restart();
		}
		self.deadline.poll(waiter)
	}
}

/// Before lite-07, cap a recovery's open range at `groups`, those it waits for: nothing names
/// the keys past a group, so the rest of the run is asked again. A stream already sent past
/// the cap still lands.
fn cap(groups: &Range<u64>, active: &mut SubStream) -> Result<(), Error> {
	let range = lite::Range {
		start: Some(lite::Anchor::Absolute(Position::group(groups.start))),
		end: Some(lite::Anchor::Absolute(Position::group(groups.end))),
		..lite::Range::OPEN
	};
	let (edit, _) = active.live.edit_keyed(&[((), range)], |_| ())?;
	super::buffer_update(active, edit)
}

impl Drop for Recovery {
	fn drop(&mut self) {
		if !matches!(self.state, RecoveryState::Done) {
			self.end(StreamError::Cancel);
		}
	}
}

#[cfg(test)]
mod tests;
