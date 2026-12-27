use super::*;

impl TrackState {
	/// Publishing ended: drop the ingress scope, whose session a reader still draining the
	/// track must not keep open. The groups already written keep their own meters.
	pub(in crate::model::track) fn release_ingress(&mut self) {
		self.data.ingress = stats::Scope::default();
		self.data.ingest = stats::Ingest::default();
	}

	/// Meter ingress against `scope`, whose live groups sample one timeline for the track.
	pub(in crate::model::track) fn attach_ingress(&mut self, scope: stats::Scope) {
		self.data.ingest = scope.ingest();
		self.data.ingress = scope;
	}

	/// No producer remains: stop protecting the live edge, so the pool's idle expiry
	/// reclaims every group once readers stop touching it, and a stale consumer can't
	/// pin the cache (and its frame buffers) forever.
	pub(in crate::model::track) fn close_cache(&mut self) {
		self.cache.end_largest();
		self.carry_held();
		let c = &mut self.data;
		if let Some(latest) = c.latest_group
			&& let Some(slot) = c.lookup.get(&latest)
		{
			slot.cache_demote();
			c.eviction.order.push_back((latest, slot.stamp));
		}
		// An ended track keeps no floor and no pin: nothing would release the floor once the
		// producer is gone, and it would keep billing the session's live-edge budget, while a
		// pin's drop finds the track closed and takes no write, so it would keep spending the
		// pin budget.
		self.release_floor();
		for key in self.data.pins.clear() {
			self.mark_kept(key, cache::Mark::Pinned, false);
		}
	}

	/// End the track abruptly with `err`: abort the open groups nobody will finish, keep the
	/// finished ones for readers still draining, and stop protecting the live edge.
	///
	/// Returns where production stopped, snapshotted before the open group it may sit in
	/// goes (an abrupt end is exactly when a replacement route asks where to resume), and
	/// every unfinished copy, cached or not, to abort once the track lock is released, so a
	/// reader that already pulled one ends with `err` too and its writer fails.
	pub(in crate::model::track) fn tear_down(&mut self, err: Error) -> (Option<Position>, OpenGroups) {
		self.cache.record_reset();
		self.release_ingress();
		// Nothing arrives after this to take a lent head.
		*self.data.copies.lent.get_mut().unwrap_or_else(PoisonError::into_inner) = Lent::default();
		// Before the open groups go, one of which an earlier copy may have had whole.
		self.carry_held();
		let resume = self.resume_position();
		self.data.torn = self.written();
		let groups = {
			let c = &mut self.data;
			c.lookup
				.values()
				.flat_map(Slot::copies)
				.filter(|group| !group.is_settled())
				.cloned()
				.chain(c.copies.detached.drain(..).filter_map(|copy| copy.writing()))
				.collect()
		};
		// A slot survives only on a copy holding the whole group. A finished bounded copy
		// serves no group reader, so it leaves the cache like an open one; a reader already
		// holding it keeps it, since its writer settled and it is not aborted above. An open
		// one leaves no verdict behind, as an aborted group does: it arrived, so a reader that
		// had not taken it asks for it again, as it would an evicted one.
		let open: Vec<u64> = self
			.data
			.lookup
			.iter()
			.filter(|(_, slot)| slot.visible && !slot.copies().any(|group| group.is_finished() || group.is_released()))
			.map(|(&key, _)| key)
			.collect();
		if !open.is_empty() {
			let now = self.cache.pool().now_wall();
			let grace = self.arrival_grace();
			self.data.eviction.lost.expire(now, grace);
			for key in open {
				// Its frames go with it, so it holds nothing a fill could not hold again.
				self.data.eviction.lost.evicted(key, now, 0);
			}
			self.bill_lost();
		}
		let cache = self.cache.clone();
		let c = &mut self.data;
		let mut removed = Vec::new();
		c.lookup.retain(|&key, slot| {
			let keep = slot.copies().any(group::Handle::is_finished);
			if !keep {
				removed.push(key);
			}
			if !keep && slot.succeeds() {
				cache.group_loosened(key);
			}
			keep
		});
		let lookup = &c.lookup;
		cache.spans().retain(|key| lookup.contains_key(&key));
		// All discarded slots already share their final gaps. A live stamp awaiting
		// removal must not displace a departed stamp in the same gap.
		for &key in &removed {
			self.remove_live(key);
		}
		for key in removed {
			self.trim_stamps(key);
		}
		(resume, OpenGroups { groups, err })
	}
	/// Refuse a request nobody published, waking the subscribes waiting on it. No producer
	/// ever wrote to it, so there is nothing to tear down, but a fill answered before the
	/// refusal may have cached the live edge, which nothing protects anymore.
	pub(in crate::model::track) fn reject(&mut self, refusal: Refusal) {
		self.release_ingress();
		let released = self.outcome.is_released();
		let edge = self.settled_edge();
		self.outcome = Outcome::Aborted {
			refusal,
			end: None,
			resume: None,
			edge,
		};
		if !released {
			self.close_cache();
		}
	}
	/// Record the declared first key of the live feed, replacing any earlier
	/// declaration: the signal is scoped to the current subscription's demand,
	/// which may legitimately move in either direction. `None` clears it (the
	/// demand dropped to the live edge, whose floor is unknown until declared).
	///
	/// A declared start asks the feed for every group from it, so a gap in the arrivals at
	/// or above it, and a pending tail above the last arrival, is waited for a fresh grace:
	/// the feed may only now be sending it.
	pub(in crate::model::track) fn set_start(&mut self, start: FeedStart) {
		self.latch_settled();
		self.data.upstream.start = start;
		if let Some(start) = start.key() {
			self.cache.wakes().arrived(..start);
			let now = self.cache.pool().now_wall();
			self.data.production.arrivals.demand(start..u64::MAX, now);
			self.refresh_tail(now);
		}
	}

	/// Restart a received copy's tail grace from `now`, once it is waiting one out.
	pub(in crate::model::track) fn refresh_tail(&mut self, now: crate::clock::Instant) {
		if let Some(tail) = self.outcome.end_mut().and_then(|end| end.tail.pending_mut()) {
			*tail = now;
		}
	}

	/// Record the exclusive end, rejecting a second end, one that would orphan
	/// already-produced groups, or one inside a group that already holds a frame past it.
	/// A mid-group end caps that group, so no later write can land past it either.
	pub(in crate::model::track) fn set_end(&mut self, end: Position) -> Result<()> {
		if !matches!(self.outcome, Outcome::Open) {
			return Err(Error::Closed);
		}
		self.refuse_dropped_past(end)?;
		self.declare(end, TailState::Local, false)
	}

	/// End the track for [`Producer::finish`]: past its newest group, or past the highest group
	/// this track's own publisher gave up above it with [`Requests::drop_groups`], so that drop
	/// stays a gap before the end at every hop. A fill's miss there answers a reader that asked
	/// past what the source had, so the end forgets it instead (see [`Self::declare`]). The keys
	/// between the newest group and that drop the publisher never produced or gave up are
	/// skipped, as an append past them would: finishing says nothing follows the newest group,
	/// and a reader would otherwise wait on them for as long as the producer is held.
	pub(in crate::model::track) fn finish_local(&mut self) -> Result<()> {
		let next = self.next_key();
		let end = self.settled_edge();
		self.set_end(Position::group(end))?;
		// An unwanted track also declares an end internally, but only a publisher's
		// explicit finish constrains a future publication.
		#[cfg(debug_assertions)]
		if let Some(check) = self.reuse.get() {
			check.finish(end);
		}
		if next >= end {
			return Ok(());
		}
		let mut holes = RangeSet::new();
		holes.insert(next..end);
		for run in self.data.production.produced.iter() {
			holes.remove(run.clone());
		}
		for (run, _) in self.data.drops.map.overlapping(&(next..end)) {
			holes.remove(run.clone());
		}
		// Skipped outright, not through `settle_run`: a local track keeps every drop at or above
		// its edge (see `kept_drops`), so fill-drop records' guard against forgotten drops says
		// nothing here, and widening it over these keys would report them lost.
		for run in holes.iter().cloned().collect::<Vec<_>>() {
			self.skip_groups(run);
		}
		Ok(())
	}

	/// One past the newest group this track's own publisher produced or gave up with
	/// [`Requests::drop_groups`]. A drop above its newest group moves its edge as a produced
	/// group would, so the keys below are history a fill may still answer, not owed to the
	/// live feed: a replay whose newest stored group was pruned ends just past it.
	pub(in crate::model::track) fn settled_edge(&self) -> u64 {
		let next = self.next_key();
		self.history_end(next).map_or(next, |end| end.max(next))
	}

	/// [`Self::own_dropped_end`], or one past the newest group the publisher stores if higher.
	pub(in crate::model::track) fn history_end(&self, from: u64) -> Option<u64> {
		let dropped = self.own_dropped_end(from);
		#[cfg(feature = "_archive")]
		let dropped = dropped.max(self.data.production.stored.filter(|end| *end > from));
		dropped
	}

	/// One past the highest group at or past `from` this track's own publisher gave up with
	/// [`Requests::drop_groups`]. Those drops at or above `appended` are in `produced` (see
	/// [`Self::record_settled`]), and a local track keeps every drop at or above its edge (see
	/// [`Self::kept_drops`]).
	pub(in crate::model::track) fn own_dropped_end(&self, from: u64) -> Option<u64> {
		if self.data.upstream.anchors.received() {
			return None;
		}
		(self.data.production.produced.iter().rev())
			.take_while(|run| run.end > from)
			.find_map(|run| {
				let run = run.start.max(from)..run.end;
				(self.data.drops.map.overlapping(&run))
					.filter(|(_, hole)| **hole != Hole::Skip)
					.map(|(drop, _)| drop.end.min(run.end))
					.next_back()
			})
	}

	/// Refuse an end this track's own publisher declares at or below a group it gave up with
	/// [`Requests::drop_groups`]: it contradicts itself. Every other drop there is forgotten
	/// instead (see [`Self::declare`]): a copy's wire verdict, since refusing it would fail the
	/// session every broadcast on it shares, a fill's miss, which answers a reader that asked
	/// past what the source had, and anything a teardown ending a track nobody wants finds.
	pub(in crate::model::track) fn refuse_dropped_past(&self, end: Position) -> Result<()> {
		let fin = end.final_key().ok_or(coding::BoundsExceeded)?;
		let c = &self.data;
		if c.upstream.anchors.received() || fin == u64::MAX {
			return Ok(());
		}
		// The publisher's own drops at or above `appended` are in `produced` (see
		// `record_settled`), which holds every key at or past an end above the newest group, while
		// a fill's are not. A group created there is refused by `declare` already.
		let own = |run: &ops::Range<u64>| self.data.production.produced.overlaps(&(run.start.max(fin)..run.end));
		if (self.data.drops.map.overlapping(&(fin..u64::MAX))).any(|(run, hole)| *hole != Hole::Skip && own(run)) {
			return Err(Error::ProtocolViolation);
		}
		Ok(())
	}

	/// Declare `end` on an open track, or one whose declared end it refines (the declared end
	/// already taken out of `outcome`), carrying over that end's `tail` and settling.
	pub(in crate::model::track) fn declare(&mut self, end: Position, tail: TailState, settled: bool) -> Result<()> {
		let fin = end.final_key().ok_or(coding::BoundsExceeded)?;
		if let Some(max) = self.data.max_key
			&& fin <= max
		{
			return Err(Error::ProtocolViolation);
		}
		if end.frame != 0
			&& let Some(slot) = self.data.lookup.get(&end.group)
		{
			for (capped, group) in slot.copies().enumerate() {
				if let Err(err) = group.limit(Some(end.frame)) {
					// A refused end declares nothing, so it caps nothing either.
					for group in slot.copies().take(capped) {
						let _ = group.limit(None);
					}
					return Err(err);
				}
			}
		}
		// Nothing at or past the end exists: a copy's drop or stale verdict recorded there before
		// the end was known is forgotten, or a reader would ask for what can never arrive.
		self.data.eviction.lost.forget_dropped_from(fin);
		let past: Vec<ops::Range<u64>> = match fin {
			u64::MAX => Vec::new(),
			fin => (self.data.drops.map.overlapping(&(fin..u64::MAX)))
				.filter(|(_, hole)| **hole != Hole::Skip)
				.map(|(run, _)| run.start.max(fin)..run.end)
				.collect(),
		};
		for run in past {
			self.change_drops(run, None);
		}
		self.outcome = Outcome::Ending(End {
			at: end,
			tail,
			settled: AtomicBool::new(settled),
		});
		// The feed ends here, though a copy may stay cached to serve what it holds.
		self.data.ingest.stop();
		self.cache.declare_end();
		self.cache.wakes().arrived(fin..);
		Ok(())
	}
	/// Cap a new group the end cuts, so it never holds a frame past the end.
	pub(in crate::model::track) fn cap(&self, group: &group::Handle) -> Result<()> {
		match self.declared() {
			Some(end) if end.frame != 0 && end.group == group.start => group.limit(Some(end.frame)),
			_ => Ok(()),
		}
	}

	/// Whether the track has reached its end: the final boundary is set and the live
	/// edge has caught up to it, so no further group can arrive. A future boundary
	/// (declared via [`Producer::finish_at`] ahead of the live edge) stays incomplete
	/// until the remaining groups are produced or the publisher drops one at or above them
	/// ([`Self::settled_edge`]), the last producer drops without them, or,
	/// on a received copy, the grace for them passes. Drives the end-of-stream signal from
	/// the read methods (`recv_group` / `next_group` / `read_frame` return `None`).
	///
	/// An abort before the end settled wins over it: a group below the boundary was
	/// still open, so the track was cut off rather than ended.
	pub(in crate::model::track) fn is_complete(&self) -> bool {
		match &self.outcome {
			Outcome::Ending(end) => end
				.at
				.final_key()
				.is_some_and(|fin| self.reaches(fin) && !self.awaits_tail(fin)),
			// A declared end the last producer dropped short of.
			Outcome::Sealed(_) => true,
			// An abort wins unless the end had already settled: a group below it was still open.
			Outcome::Aborted { end, .. } => end.as_ref().is_some_and(End::settled),
			Outcome::Open | Outcome::Dropped { .. } => false,
		}
	}

	/// An ended wire copy can still place time ranges through an upstream probe, and learn the
	/// final group that `window` reads on to.
	pub(in crate::model::track) fn awaits_time_answer(&self, window: &Window) -> bool {
		(window.asks().next().is_some() && self.probes_ended()) || self.tail_asks_of(window).next().is_some()
	}

	/// [`Self::tail_asks`], when `window` reads the final group whichever it is: a live join
	/// waits to learn it, or a range stays open over the last time below the end.
	pub(in crate::model::track) fn tail_asks_of(&self, window: &Window) -> impl Iterator<Item = u64> + use<> {
		let last = || self.final_key()?.checked_sub(1);
		let reads = window.is_reaching() || (window.is_open() && last().is_some_and(|last| window.holds(last)));
		reads.then(|| self.tail_asks()).into_iter().flatten()
	}

	/// Whether a session still asks upstream to place a time on this wire copy once it ended.
	fn probes_ended(&self) -> bool {
		self.data.upstream.anchors == Anchors::Wire
			&& !self.data.upstream.starts_at_keys
			&& !self.outcome.is_final()
			&& self.data.fills.read().has_handlers()
	}

	/// Whether this copy ended and its session still places times.
	fn places_ended(&self) -> bool {
		self.is_complete() && self.probes_ended()
	}

	/// The last time below the declared end of a completed lite-07 copy that does not know the
	/// track's final group: asking its upstream which group contains that time names it.
	///
	/// The subscription that ended the copy owed only what it asked, so the newest group known
	/// here may be far from the last one. It is the last once it reaches the end, every key
	/// between is gone, or upstream answered. The end alone names no group: the final one
	/// starts anywhere below it. `None` with nobody left to ask, when what is held has to do.
	pub(in crate::model::track) fn unknown_tail(&self) -> Option<u64> {
		if !self.places_ended() {
			return None;
		}
		let end = self.final_key()?;
		let last = end.checked_sub(1)?;
		let past = self.cache.largest().map_or(0, |largest| {
			let key = largest.group;
			(self.data.lookup.get(&key)).map_or(key.saturating_add(1), |slot| Self::past_span(key, slot))
		});
		let known = self.data.upstream.tail_answered.contains(&last)
			|| self.gone_cover(past..end.max(past))
			|| self.containing_received(last) != Containing::Unknown;
		(!known).then_some(last)
	}

	/// The times this completed copy's upstream still has to place before a read on to its final
	/// group knows it: [`Self::unknown_tail`], until the group it leads to presents a frame,
	/// since nothing measures how stale the groups below are before that. An answer may only
	/// report that group, and a fetch bring only part of it, so its own start asks for it whole.
	/// Empty once it is known, as when nothing below was ever held: a fill then brings it.
	pub(in crate::model::track) fn tail_asks(&self) -> impl Iterator<Item = u64> + use<> {
		let pending = || {
			let largest = self.cache.largest().filter(|_| self.places_ended())?.group;
			match self.data.lookup.get(&largest).filter(|slot| slot.visible) {
				Some(slot) if slot.is_live() && !slot.group.is_started() => self.final_key()?.checked_sub(1),
				Some(_) => None,
				None => (self.data.newest_produced.is_some_and(|received| received < largest)
					&& !self.gone_cover(largest..largest.saturating_add(1))
					&& !self.data.upstream.tail_answered.contains(&largest))
				.then_some(largest),
			}
		};
		self.unknown_tail().or_else(pending).into_iter()
	}

	/// Which of [`Self::tail_asks`] `starts` answers.
	pub(in crate::model::track) fn tail_answers(&self, starts: &BTreeMap<u64, TimeStart>) -> Vec<u64> {
		(self.tail_asks())
			.filter(|time| (starts.get(time)).is_some_and(|start| start.containing(*time).is_some()))
			.collect()
	}

	/// Keep the [`Self::tail_answers`]: a copy that ended learns its final group once, as a cold
	/// one does, where another answer stands only while a reader asks.
	pub(in crate::model::track) fn answer_tail(&mut self, answered: Vec<u64>) {
		// One below the largest is never asked again, so an upstream naming ever later ones holds none.
		let largest = self.cache.largest().map_or(0, |largest| largest.group);
		let kept = &mut self.data.upstream.tail_answered;
		kept.extend(answered);
		*kept = kept.split_off(&largest);
	}

	/// Whether a bounded window reads from the cache: whenever readers may, and on a copy no
	/// subscription feeds a group in it, whose groups here are the groups themselves however old
	/// the live edge is. An open window still waits for the feed.
	pub(in crate::model::track) fn serves_bounded(&self, window: &Window) -> bool {
		self.readable()
			|| window.end().is_some()
				&& (!self.data.upstream.fed.feeds_any(window)
					|| matches!(self.data.upstream.feed, Feed::Answered { .. }))
	}

	/// Whether the live edge reached `fin`, counting a gap up to it that was wholly given up
	/// (skipped or dropped), or a received copy's tail decides it instead: what it still
	/// misses up to `fin` is waited for only while the subscription owes it.
	pub(in crate::model::track) fn reaches(&self, fin: u64) -> bool {
		self.reaches_from(self.settled_edge(), fin)
	}

	/// [`Self::reaches`], from `edge` instead of the settled edge.
	fn reaches_from(&self, edge: u64, fin: u64) -> bool {
		edge >= fin
			|| self.outcome.end().is_some_and(|end| end.tail.is_received())
			|| self.data.drops.map.gaps(&(edge..fin)).next().is_none()
	}

	/// Whether the largest can no longer advance while a producer is still held: the track
	/// reached its declared end, and the largest group's content is final. Every key below
	/// the end raised it already, and a group name fixes its content, so no legal write moves
	/// it after this: not a late group below it, nor a recreated or fetched copy of it. An end
	/// settled past an own drop leaves keys below it a fill may still raise the largest with,
	/// so the produced edge must reach the end too.
	pub(in crate::model::track) fn largest_settled(&self) -> bool {
		let filled = match &self.outcome {
			Outcome::Ending(end) => (end.at.final_key()).is_some_and(|fin| self.reaches_from(self.next_key(), fin)),
			_ => true,
		};
		self.is_complete() && filled && !self.cache.largest_open()
	}

	/// Ready while no reader waits on this copy's upstream to name its final group, which may
	/// raise the largest past [`Self::largest_settled`].
	pub(in crate::model::track) fn poll_tail_unasked(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.unknown_tail() {
			Some(last) => self.subscriptions.lock().poll_unasked(last, waiter),
			None => Poll::Ready(()),
		}
	}

	/// Whether a group below `fin` the wire subscription still owes has yet to arrive.
	/// Only such a hole holds readers, so a tail with nothing missing ends them at once.
	pub(in crate::model::track) fn awaits_tail(&self, fin: u64) -> bool {
		// Nothing arrives after an abort, so a hole left then is final.
		self.outcome.aborted().is_none() && self.owes(fin)
	}

	/// Whether the tail misses a key from where the feed starts up to `fin` that is
	/// still worth waiting for; see [`Self::tail_deadline`].
	pub(in crate::model::track) fn owes(&self, fin: u64) -> bool {
		self.tail_deadline(fin)
			.is_some_and(|at| at.is_none_or(|at| self.cache.pool().now_wall() < at))
	}

	/// When a received copy's declared end stops waiting for its tail: the latest instant a
	/// key below `fin` it still misses is given up, or `Some(None)` when one is never given
	/// up, as on a proven copy, which waits for its session to settle the tail, or an idle one. `None`
	/// when nothing is missing.
	///
	/// A missing key is one no live group delivered and the publisher did
	/// not drop. A gap below an arrival is given up a grace after that arrival opened it, as
	/// the session's tail does. The gap above the last arrival is given up a grace after
	/// the end or a start was declared, or a group last arrived, so a feed still delivering toward an
	/// end declared ahead of it is not cut off. Judged by the arrivals, not the cache, so an evicted group
	/// counts as delivered, and the check costs the same however much is cached.
	///
	/// A copy whose wire names every start owes its tail until its session settles it: that
	/// session's own tail waits for every group it owes and for every range's start, which only
	/// it knows were asked, so the copy never ends on what it happens to hold. Nor does an idle
	/// copy give anything up: no feed delivers, so nothing is late until the next one answers,
	/// which restarts the grace.
	pub(in crate::model::track) fn tail_deadline(&self, fin: u64) -> Option<Option<crate::clock::Instant>> {
		let active = self.outcome.end()?.tail.pending()?;
		if self.data.upstream.proven {
			return Some(None);
		}
		let deadline = self.fed_tail_deadline(fin, active)?;
		match self.data.upstream.feed {
			Feed::Idle { .. } => Some(None),
			Feed::Live { .. } | Feed::Answered { .. } => Some(deadline),
		}
	}

	/// [`Self::tail_deadline`] while a feed delivers to a copy that gives a gap up a grace
	/// after it is late, from `active`, when its pending tail last restarted.
	pub(in crate::model::track) fn fed_tail_deadline(
		&self,
		fin: u64,
		active: crate::clock::Instant,
	) -> Option<Option<crate::clock::Instant>> {
		let grace = self.arrival_grace();
		// Fetched backfill never reaches a reader in arrival order, so only the live feed's
		// arrivals count. Without a declared start, the lowest one stands in for it.
		// Where the feed starts is still unknown, so everything below the end not yet
		// delivered or dropped is owed.
		if self.data.upstream.start == FeedStart::Pending(None) {
			let missing = self
				.data
				.production
				.arrivals
				.gaps(0..fin)
				.any(|(gap, _)| self.data.drops.map.gaps(&gap).next().is_some());
			return missing.then(|| active.checked_add(grace));
		}
		let floor = self.tail_floor().min(fin);
		let check = |range: ops::Range<u64>| {
			self.data
				.production
				.arrivals
				.gaps(range)
				.filter(|(gap, _)| self.data.drops.map.gaps(gap).next().is_some())
				.map(|(_, opened)| opened.unwrap_or(active).checked_add(grace))
				// A gap that is never given up holds the end for good.
				.reduce(|a, b| a.zip(b).map(|(a, b)| a.max(b)))
		};
		// Nothing opened the gap above the last arrival, so its grace runs from `active`.
		check(floor..fin)
	}

	/// The lowest key a received copy's tail owes: where the feed starts, or before a
	/// start is declared, its lowest arrival ever, which no group leaving the arrivals raises.
	pub(in crate::model::track) fn tail_floor(&self) -> u64 {
		match self.data.upstream.start {
			FeedStart::Pending(None) => 0,
			start => start.key().or(self.data.production.arrivals.lowest()).unwrap_or(0),
		}
	}

	/// Wake `waiter` when a received copy's declared end stops waiting for its tail.
	pub(in crate::model::track) fn watch_tail(&self, waiter: &kio::Waiter) {
		if let Some(Some(at)) = self.final_key().and_then(|fin| self.tail_deadline(fin))
			&& self.cache.pool().now_wall() < at
		{
			self.cache.watch_wall(at, waiter);
		}
	}

	/// Whether the declared end is reached, the pending tail owes nothing below it, and
	/// every cached slot below it settled ([`Slot::is_settled`]), so nothing the end
	/// promised is still in flight.
	pub(in crate::model::track) fn is_settled(&self) -> bool {
		let Some(fin) = self.final_key() else {
			return false;
		};
		let reached = matches!(self.outcome, Outcome::Sealed(_)) || self.reaches(fin);
		reached && self.cut_below(fin).is_none() && !self.owes(fin) && self.unsettled_below(fin).next().is_none()
	}

	/// The cached slots below `fin` still unsettled ([`Slot::is_settled`]), skipping a key given
	/// up for good, which the end does not wait for whatever copy of it failed.
	pub(in crate::model::track) fn unsettled_below(&self, fin: u64) -> impl Iterator<Item = &Slot> {
		(self.data.lookup.range(..fin))
			.filter(|&(&key, slot)| !slot.is_settled() && self.hole_end(key, true).is_none())
			.map(|(_, slot)| slot)
	}

	/// The lowest key below `fin` in [`Eviction::cut`] still unresolved, so `fin` cannot settle clean.
	pub(in crate::model::track) fn cut_below(&self, fin: u64) -> Option<u64> {
		self.cut_from().filter(|&key| key < fin)
	}

	/// The lowest key in [`Eviction::cut`] still unresolved: no copy of it since restored every frame
	/// the track promised ([`Self::restores`]), and it was not given up for good. Each step
	/// passes a cached slot or a hole's run.
	pub(in crate::model::track) fn cut_from(&self) -> Option<u64> {
		let cut = self.data.eviction.cut.as_ref()?;
		let mut key = *cut.start();
		while key <= *cut.end() {
			if let Some(end) = self.hole_end(key, true) {
				key = end;
			} else if self.restores(key) {
				key = key.checked_add(1)?;
			} else {
				return Some(key);
			}
		}
		None
	}

	/// Whether a cached copy of group `key` finished holding every frame the track promised of
	/// it: from frame 0, through the group's end or, written, through the declared end inside it.
	pub(in crate::model::track) fn restores(&self, key: u64) -> bool {
		let frames = group::Bounds {
			start: 0,
			end: self
				.declared()
				.filter(|at| at.group == key && at.frame != 0)
				.map(|at| at.frame),
		};
		(self.data.lookup.get(&key)).is_some_and(|slot| slot.copies().any(|copy| copy.finished_holding(frames)))
	}

	/// Trim both ends of the reclaimed span. A later group can be restored before
	/// the first, letting readers that start there drain. Jump whole runs of final
	/// drops and skips, regardless of how far apart the group keys are.
	fn unresolved_cut(&self) -> Option<ops::RangeInclusive<u64>> {
		let from = self.cut_from()?;
		let mut through = *self.data.eviction.cut.as_ref()?.end();
		while through > from {
			if let Some(run) = self.data.drops.gone.get(&through) {
				through = run.start.checked_sub(1)?;
			} else if self.restores(through) {
				through -= 1;
			} else {
				break;
			}
		}
		Some(from..=through)
	}

	/// Retire resolved keys before the cache or the drops forget what resolved them.
	pub(in crate::model::track) fn retire_cut(&mut self) {
		self.data.eviction.cut = self.unresolved_cut();
	}

	/// The settled part of a received copy starts past the last group still holding
	/// the end open. The wire accounted for arrivals, including groups since evicted.
	/// As in [`Self::is_settled`], count both reclaimed cuts and slots still open here.
	pub(in crate::model::track) fn drained_from(&self) -> Option<u64> {
		let end = self.outcome.end()?;
		if end.settled() || end.tail != TailState::Settled {
			return None;
		}
		let fin = end.at.final_key()?;
		let cut = self.unresolved_cut().map(|cut| *cut.end());
		let open = self.unsettled_below(fin).map(|slot| slot.group.start).max();
		cut.max(open)?.checked_add(1).filter(|&from| from < fin)
	}

	/// Record that the end settled before a write that could reopen it: an abort, a late
	/// group below the end, or a fresh grace for the tail. The clean outcome `closed()` saw
	/// then stands, and a later abort ends readers cleanly. A late group or a wider
	/// subscription is still served; it just cannot turn the outcome into an error.
	pub(in crate::model::track) fn latch_settled(&mut self) {
		if let Outcome::Ending(end) | Outcome::Sealed(end) = &self.outcome
			&& !end.settled()
			&& self.is_settled()
		{
			end.settled.store(true, Ordering::Relaxed);
		}
	}

	/// Where a replacement route should pick this track up: one past the last frame
	/// produced, rolling to the start of the next group once the latest group is
	/// complete (nothing more can be appended to it).
	///
	/// `None` while the track has produced nothing, which is an unbounded takeover.
	pub(in crate::model::track) fn resume_position(&self) -> Option<Position> {
		// A snapshot taken when the open groups were released wins; the group it was
		// derived from may be gone.
		if let Outcome::Dropped {
			resume: Some(resume), ..
		}
		| Outcome::Aborted {
			resume: Some(resume), ..
		} = self.outcome
		{
			return Some(resume);
		}

		let Some(max) = self.data.latest_group else {
			return self.data.handoff;
		};
		let live = match self.data.lookup.get(&max) {
			// A renewal's teardown took the group its producer left open, and nothing since
			// went past it.
			None if self.data.handoff.is_some_and(|handoff| max <= handoff.group) => return self.data.handoff,
			slot => slot.and_then(|slot| slot.group.resume_frame()),
		};
		let live = match live {
			// Still open *and* carrying frames, so the replacement continues it
			// frame-by-frame.
			Some(frame) => Position {
				group: max,
				frame: frame as u64,
			},
			// A copy that wrote nothing has no frames to continue, and the reader
			// already holds its (empty) handle. Pointing a replacement at frame 0 would
			// hand the same key out twice, so roll to the next group exactly as a
			// finished one does.
			None => Position::group(max.saturating_add(1)),
		};
		// A renewal's producer replaying fewer frames than the last one wrote does not move
		// the resume back.
		Some(live).max(self.data.handoff)
	}

	/// The upstream subscription ended with the copy still held: what it cached may go
	/// stale, so readers get nothing from it until the route answers again.
	pub(in crate::model::track) fn set_idle(&mut self) {
		self.data.ingest.stop();
		// The next feed says again how far back it reaches, and that it follows the live edge.
		self.data.upstream.oldest = None;
		self.data.upstream.latest = None;
		let newest = self
			.data
			.lookup
			.iter()
			.rev()
			.find(|(_, slot)| slot.is_shown())
			.map(|(key, _)| *key);
		// An open group stops because this copy dropped its feed, not because the publisher
		// gave it up: its stream resets as a cut would, so it leaves the cache first, and the
		// next feed sends it again.
		let open: Vec<u64> = self
			.data
			.lookup
			.iter()
			.filter(|(_, slot)| slot.visible && !slot.is_aborted() && !slot.copies().any(group::Handle::is_finished))
			.map(|(&key, _)| key)
			.collect();
		// Nor did it arrive whole, so the arrivals stop counting it: an end, declared already or
		// by the next feed, waits for it again as for any group still to come below it.
		let now = self.cache.pool().now_wall();
		let mut forgot = false;
		for key in open {
			self.displace(key);
			forgot |= self.data.production.arrivals.forget(key, now);
		}
		if forgot {
			self.bill_arrivals();
			// Only a pending tail is judged by the arrivals, so one the ended feed settled
			// reopens: the next feed settles it again once the group is back.
			if let Outcome::Ending(end) = &mut self.outcome
				&& end.tail == TailState::Settled
			{
				end.tail = TailState::Pending(now);
			}
		}
		// Largest names an object, so an empty group holds nothing to judge.
		let held = self
			.data
			.lookup
			.iter()
			.rev()
			.filter(|(_, slot)| slot.is_shown())
			.find_map(|(&group, slot)| {
				Some(Position {
					group,
					frame: slot.group.last_data_object()?,
				})
			});
		self.data.upstream.feed = Feed::Idle { newest, held };
		// The next feed's answer, or its first group, says afresh where the live feed is.
		match &mut self.data.upstream.edge {
			EdgeSource::Answer { answered } => *answered = false,
			EdgeSource::FirstGroup { shown } | EdgeSource::Archive { shown } => *shown = false,
			EdgeSource::Cache => {}
		}
	}

	/// The route answered with its largest position (`None` for nothing yet): the cache
	/// is current up to there. `start` is the first group the feed serves, when the answer
	/// names it; otherwise the largest stands in. A feed that starts past a gap after
	/// everything cached leaves the cache unjudgeable, since nothing bounds how far an old
	/// group reached, so readers with a finite delay budget skip it; an unlimited read
	/// still serves it. Whatever the feed delivers stays.
	///
	/// Readers wait until the cache shows that position: before then its newest group would
	/// read as the live edge, though the route already holds a newer one.
	///
	/// [`Error::MalformedTrack`] when the answer is behind the cache; see [`Self::judge`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn set_live(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		self.judge(largest)?;
		self.report_answer(largest, finished);
		self.answered(largest, start, true);
		Ok(())
	}

	/// [`Self::set_live`] for a feed that serves no group from `largest`'s on, such as a
	/// bounded subscription of history: the cache can never show that group, so the answer
	/// alone makes it current, and live joins measure from that group. `None` for an answer
	/// that did not know the largest, which says nothing to judge the cache against.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn set_live_ahead(
		&mut self,
		largest: Option<Position>,
		finished: Option<bool>,
		start: Option<u64>,
	) -> Result<()> {
		if largest.is_some() {
			self.judge(largest)?;
		}
		self.report_answer(largest, finished);
		self.answered(largest, start, false);
		Ok(())
	}

	/// Record the answered largest, its group ended there when `finished`, before the feed
	/// goes live and under the same guard: a reader that going live wakes would otherwise
	/// take the frames that arrived ahead of the answer as the largest, and read the rest
	/// of that group as newer. `finished` is `None` for a largest whose frame is not a frame
	/// ordinal, such as an IETF Object ID, which the cache never records.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn report_answer(&self, largest: Option<Position>, finished: Option<bool>) {
		if let (Some(largest), Some(finished)) = (largest, finished) {
			let raised = (self.cache).report_largest(largest, finished, self.skipped(largest.group));
			// It may convict the reads below it before anything lands above them.
			if raised && let Some(edge) = self.reported_edge(&Servable::ALL) {
				self.cache.wakes().report_edge(edge.key);
				self.cache.wakes().presented(edge.timestamp);
				self.cache.record_change(edge.key);
			}
		}
	}

	/// [`Self::set_live`] for an answer with no Largest, where the first group the feed
	/// sent, `first`, stands in for it. A group says nothing of how far the route's feed
	/// reaches, so the cache is not judged against it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn set_live_from(&mut self, first: Position, start: Option<u64>) {
		self.answered(Some(first), start, true);
	}

	/// An idle copy's route answered behind what its ended feed left in the cache: no
	/// Largest while the copy held an object, or a Largest before the newest one it held.
	/// The cache is likely another track, so it is dropped rather than served while the
	/// copy fails.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn judge(&mut self, largest: Option<Position>) -> Result<()> {
		let Feed::Idle { held: Some(held), .. } = self.data.upstream.feed else {
			return Ok(());
		};
		if largest.is_some_and(|largest| largest >= held) {
			return Ok(());
		}
		let err = Error::MalformedTrack;
		self.cache.record_reset();
		let keys: Vec<u64> = self.data.lookup.keys().copied().collect();
		for key in keys {
			self.evict_group(key, err.clone());
		}
		// Nor does anything it let go of bound this track's groups or edge.
		if let Some(carry) = self.data.carry.get() {
			carry.clear();
		}
		self.data.eviction.departed.clear();
		self.data
			.stamps
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.clear();
		self.data.eviction.departed_whole = None;
		Err(err)
	}

	/// The newest group an idle copy still shows from its ended feed. Judged by what
	/// survived: the cancel that idled the copy resets the group in flight.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn idle_cached(&self) -> Option<u64> {
		let Feed::Idle { newest, .. } = self.data.upstream.feed else {
			return None;
		};
		self.data
			.lookup
			.range(..=newest?)
			.rev()
			.find(|(_, slot)| slot.is_shown())
			.map(|(key, _)| *key)
	}

	/// The route answered with `largest`. With `reaches`, its feed reaches that group, so
	/// readers wait until the cache shows it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn answered(&mut self, largest: Option<Position>, start: Option<u64>, reaches: bool) {
		if !matches!(self.data.upstream.feed, Feed::Idle { .. }) {
			return;
		}
		self.data.ingest.resume();
		// No feed delivered while idle, so every gap, and the tail above the last arrival, is
		// late only from now.
		let now = self.cache.pool().now_wall();
		self.data.production.arrivals.demand(0..u64::MAX, now);
		self.refresh_tail(now);
		// An answer past the newest group still cached leaves a gap after it.
		let cached = self.idle_cached();
		// A feed asked from the cache's head resends what follows it, newest first on a
		// descending track, so its largest alone would read as a gap.
		let start = start.or(largest.map(|largest| largest.group));
		if let (Some(start), Some(cached)) = (start, cached)
			&& start > cached.saturating_add(1)
		{
			self.data.upstream.live_floor = Some(cached + 1);
		}
		match largest.map(|largest| largest.group) {
			Some(from) if reaches && !self.shows(from) => self.data.upstream.feed = Feed::Answered { from },
			edge => self.go_live(edge),
		}
	}

	/// Whether readers can already see content at or past `key`.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model::track) fn shows(&self, key: u64) -> bool {
		self.data.lookup.range(key..).any(|(_, slot)| slot.is_shown())
	}

	/// The newest live group the cache holds, and the number of frames it has so far.
	pub(in crate::model::track) fn newest(&self) -> Option<(u64, u64)> {
		let (key, slot) = self.live(..).rev().find(|(_, slot)| slot.group.is_started())?;
		Some((*key, slot.group.frame_count() as u64))
	}

	/// The largest position the cache holds: the newest live group's last frame (its head,
	/// while it has none).
	pub(in crate::model::track) fn largest(&self) -> Option<Position> {
		self.newest().map(|(group, frames)| Position {
			group,
			frame: frames.saturating_sub(1),
		})
	}

	pub(in crate::model::track) fn poll_finished(&self) -> Poll<Result<Position>> {
		if let Some(end) = self.declared() {
			Poll::Ready(Ok(end))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	pub(in crate::model::track) fn modify(producer: &kio::Producer<Self>) -> Result<kio::Mut<'_, Self>> {
		producer
			.write()
			.map_err(|r| r.outcome.aborted().cloned().unwrap_or(Error::Dropped))
	}

	/// [`Self::modify`] for a fill, which may still write the history of a track whose last
	/// producer left while its handlers serve it (see [`fill::FillState::serves_history`]). Judged
	/// under the track's lock, which ending that history takes too.
	pub(in crate::model::track) fn modify_fill(producer: &kio::Producer<Self>) -> Result<kio::Mut<'_, Self>> {
		let state = producer.write_any();
		if producer.is_closed() && !state.serves_history() {
			return Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped));
		}
		Ok(state)
	}

	/// Whether the cache still holds a group a reader could take, which keeps a closed track in
	/// its broadcast for later lookups. Newest first, where one most likely survives.
	pub(in crate::model) fn holds_groups(&self) -> bool {
		self.data.lookup.values().rev().any(|slot| !slot.is_aborted())
	}

	/// Whether this copy answers `subscription` whole from what it holds, with nothing to fill it:
	/// an [exact bounded](Subscription::exact_bounded) read whose every group up to each range's
	/// end, or the track's declared end, it holds whole within the publisher's max age or knows
	/// was never produced. Walks only the groups held and the runs given up, so a wide range
	/// costs no more than the cache holds.
	pub(in crate::model) fn holds_read(&self, subscription: &Subscription) -> bool {
		let last = |end: u64| {
			self.final_key()
				.map_or(Some(end), |fin| fin.checked_sub(1).map(|fin| fin.min(end)))
		};
		subscription.exact_bounded()
			&& subscription.times().all(|(range, start)| {
				let (Some(mut at), Some(end)) = (start, range.end) else {
					return range.is_empty();
				};
				let Some(end) = last(end) else {
					return true;
				};
				while at <= end {
					// A group held whole spans every time up to its end, where the next begins.
					at = match (self.data.lookup.get(&at)).filter(|slot| slot.holds_whole() && !self.lapsed(at)) {
						Some(slot) => match slot.end().filter(|&next| next > at).or_else(|| at.checked_add(1)) {
							Some(next) => next,
							None => return true,
						},
						None => match self.data.drops.gone.get(&at) {
							Some(run) => run.end,
							None => return false,
						},
					};
				}
				true
			})
	}

	/// Whether `subscription` reaches a group this copy holds: one starting at or past where a
	/// range starts, up to its end, or any for a range from the oldest group or the live edge.
	/// A time start not yet [placed](Subscription::placed) also reaches the group held just
	/// below it whose finished span reaches past it, the group containing that time; a placed
	/// start reads from its own group.
	pub(in crate::model) fn delivers(&self, subscription: &Subscription) -> bool {
		(0..).zip(&subscription.ranges).any(|(index, range)| {
			let placed = subscription.placed.get(&index).copied();
			let end = range.end.unwrap_or(u64::MAX);
			let from = placed.or_else(|| range.time()).unwrap_or(0);
			// A group finished whole spans every time up to its end, where the next begins.
			let spans = || {
				placed.is_none()
					&& (self.data.lookup.range(..from).next_back())
						.is_some_and(|(_, slot)| !slot.is_aborted() && slot.end().is_some_and(|next| next > from))
			};
			!range.is_empty()
				&& from <= end
				&& (spans() || (self.data.lookup.range(from..=end)).any(|(_, slot)| !slot.is_aborted()))
		})
	}

	/// Whether its broadcast keeps this track, once closed, for later lookups to read: while its
	/// handlers still fill its history, or a producer served it and its cache still holds a
	/// group. A track nothing ever served, such as a refusal, holds nothing to read.
	pub(in crate::model) fn retained(&self) -> bool {
		self.serves_history() || (self.minted() && self.holds_groups())
	}

	/// Whether the track's handlers still fill its history once its last producer left.
	pub(in crate::model) fn serves_history(&self) -> bool {
		self.data.fills.read().serves_history()
	}

	/// Observe a shared track's abort, or every producer leaving, without extending its
	/// publisher lifetime. A finish alone does not end it: lower groups may still arrive.
	// Sessions retain shared state while a FETCH owns its group writer.
	pub(crate) fn poll_aborted(producer: &kio::Producer<Self>, waiter: &kio::Waiter) -> Poll<Error> {
		producer
			.poll_closed(waiter)
			.map(|()| producer.read().outcome.aborted().cloned().unwrap_or(Error::Dropped))
	}

	/// The track's outcome once final: `Ok` once its declared end is reached with every
	/// cached group below it finished, which a later abort keeps, or the abort error.
	///
	/// A clean outcome latches once reported: a received copy's tail grace is judged when
	/// polled, and a later subscription asking for a longer one must not reopen it.
	pub(in crate::model::track) fn poll_outcome(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		if self.outcome.end().is_some_and(End::settled) {
			return Poll::Ready(Ok(()));
		}
		if self.is_complete() {
			// An abort after the end settled keeps the clean end; until then a group below it
			// may still abort, which would cut the track off, so wait for each slot to settle
			// ([`Slot::is_settled`]). One whose last serving copy aborts, even once reclaimed
			// ([`Eviction::cut`]), leaves the outcome to the track's own abort or drop.
			if self.outcome.aborted().is_none()
				&& let Some(fin) = self.final_key()
			{
				// A copy of it finishing resolves it; one created or a hole recorded changes the
				// track, which wakes the wait. Judged again after watching, so a copy finishing
				// meanwhile is seen.
				while let Some(cut) = self.cut_below(fin) {
					for group in self.data.lookup.get(&cut).into_iter().flat_map(Slot::copies) {
						let _ = group.poll_closed(waiter);
					}
					if self.cut_below(fin) == Some(cut) {
						return Poll::Pending;
					}
				}
				for slot in self.unsettled_below(fin) {
					// Watch every copy, since a serving head that aborts hands the slot back to
					// the live group, then judge again so a copy closing meanwhile is seen.
					for group in slot.copies() {
						let _ = group.poll_closed(waiter);
					}
					if !slot.is_settled() {
						return Poll::Pending;
					}
				}
			}
			if let Some(end) = self.outcome.end() {
				end.settled.store(true, Ordering::Relaxed);
			}
			Poll::Ready(Ok(()))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			self.watch_tail(waiter);
			Poll::Pending
		}
	}

	/// [`Self::poll_outcome`] read through a handle: the channel closing short of an
	/// outcome (every producer gone without an end or abort) reads as [`Error::Dropped`].
	pub(in crate::model::track) fn settle(
		poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, Self>>>,
	) -> Poll<Result<()>> {
		Poll::Ready(match ready!(poll) {
			Ok(outcome) => outcome,
			Err(closed) if closed.is_complete() => Ok(()),
			Err(closed) => Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}
	/// Abort shared track state without extending its publisher lifetime.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort(producer: &kio::Producer<Self>, err: Error) -> Result<()> {
		commit_abort(Self::modify(producer)?, err, None).abort();
		Ok(())
	}
}
