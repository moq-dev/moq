use super::*;

impl TrackState {
	/// How many keys just below `key` the publisher declared it never produced: the skip
	/// run that ends at `key`, as a moq-transport Prior Group ID Gap names it.
	pub(in crate::model::track) fn skipped_below(&self, key: u64) -> u64 {
		let Some(below) = key.checked_sub(1) else {
			return 0;
		};
		let c = &self.data;
		match c.drops.map.get_key_value(&below) {
			Some((run, Hole::Skip)) => key - run.start,
			_ => 0,
		}
	}

	/// Record keys the upstream publisher gave up, with why. A skip is final and the
	/// most authoritative verdict, so a drop never replaces one; see [`Self::skip_groups`].
	/// Returns the runs recorded.
	pub(in crate::model::track) fn drop_groups(&mut self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		self.drop_from(groups, hole, Source::Publisher)
	}

	pub(in crate::model::track) fn drop_from(
		&mut self,
		groups: ops::Range<u64>,
		hole: Hole,
		source: Source<'_>,
	) -> RangeSet<u64> {
		let mut runs = RangeSet::new();
		// Nothing at or past the end exists to give up, and a reader would ask for it again.
		let groups = match hole {
			Hole::Skip => groups,
			_ => groups.start..groups.end.min(self.final_key().unwrap_or(u64::MAX)),
		};
		if groups.is_empty() {
			return runs;
		}
		runs.insert(groups.clone());
		if hole != Hole::Skip {
			for (run, given) in self.data.drops.map.overlapping(&groups) {
				if *given == Hole::Skip {
					runs.remove(run.clone());
				}
			}
		}
		self.cache.wakes().arrived(groups);
		for run in runs.iter() {
			self.change_from(run.clone(), Some(hole.clone()), source);
		}
		runs
	}

	/// See [`Drops::repeats`].
	pub(in crate::model::track) fn repeats(&self, groups: &ops::Range<u64>, hole: &Hole) -> bool {
		self.data.drops.repeats(groups, hole, self.cache.pool())
	}

	/// See [`Drops::remember`].
	pub(in crate::model::track) fn remember(&self, groups: ops::Range<u64>, hole: Hole) {
		self.data.drops.remember(groups, hole, self.cache.pool());
	}

	/// The parts of `groups` a verdict of `hole` changes, see [`Drops::unnamed`]. Nothing at or
	/// past the track's end exists to give up.
	pub(in crate::model::track) fn unnamed(&self, groups: &ops::Range<u64>, hole: &Hole) -> RangeSet<u64> {
		let end = match hole {
			Hole::Skip => groups.end,
			_ => groups.end.min(self.final_key().unwrap_or(u64::MAX)),
		};
		self.data.drops.unnamed(groups.start..end, hole, self.cache.pool())
	}

	/// Whether a copy finished the group at every key of `keys` whole, which no skip overwrites.
	/// Stops at the first key without one.
	pub(in crate::model::track) fn finished_all(&self, keys: &RangeSet<u64>) -> bool {
		keys.iter().all(|run| {
			let mut next = run.start;
			for (&key, slot) in self.data.lookup.range(run.clone()) {
				if key != next || !slot.finished_whole() {
					return false;
				}
				next += 1;
			}
			next == run.end
		})
	}

	/// Whether [`Self::account_dropped`] of `run` would change nothing: the arrivals account for
	/// what of it the feed serves, the feed's drops hold it, and none of them is due to expire.
	pub(in crate::model::track) fn drop_recorded(&self, run: &ops::Range<u64>) -> bool {
		let lost = &self.data.eviction.lost;
		let held = run.start..run.end.min(self.final_key().unwrap_or(u64::MAX));
		let fed = run.start.max(self.tail_floor())..run.end;
		self.data.production.arrivals.covers(fed)
			&& (held.is_empty() || lost.not_dropped(&held).next().is_none())
			&& !lost.is_due(self.cache.pool().now_wall(), self.arrival_grace())
	}

	/// The parts of `groups` the publisher declared skipped: a cost in the skipped runs it
	/// overlaps, not its length.
	pub(in crate::model::track) fn skipped_in(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
		if groups.is_empty() {
			return RangeSet::new();
		}
		let c = &self.data;
		c.drops
			.map
			.overlapping(&groups)
			.filter(|(_, hole)| matches!(hole, Hole::Skip))
			.map(|(run, _)| run.start.max(groups.start)..run.end.min(groups.end))
			.collect()
	}

	/// The same admission rule for an ordinary write and a history fill.
	pub(in crate::model::track) fn refuse_skipped(&self, key: u64) -> bool {
		let c = &self.data;
		self.skipped(key) || c.production.retired_skips.contains(&key)
	}

	/// The lowest key at or past `key` that [`Self::refuse_skipped`] admits.
	pub(in crate::model::track) fn past_skips(&self, mut key: u64) -> u64 {
		let retired = &self.data.production.retired_skips;
		while let Some(end) = (self.hole_end(key, false)).or_else(|| retired.get(&key).map(|run| run.end)) {
			key = end;
		}
		key
	}

	/// Whether the publisher declared `key` skipped: never produced, which is final.
	pub(in crate::model::track) fn skipped(&self, key: u64) -> bool {
		self.data.drops.map.get(&key).is_some_and(|hole| *hole == Hole::Skip)
	}

	/// Whether `key` may have been declared skipped after drops `revision`. Exact for one
	/// [watched](Drops::watch_skips) since `revision`: only its first skip counts, since a skip is final.
	/// Otherwise a run says only when it last changed, so one that grew since counts whole, and once any
	/// skip recorded since is forgotten, so does every key below the highest one forgotten.
	pub(in crate::model::track) fn skipped_since(&self, key: u64, revision: u64) -> bool {
		self.data.drops.skipped_since(key, revision)
	}

	/// The exclusive end of the run at `key` that no group will fill: one the publisher
	/// declared skipped, or with `dropped`, also one given up for good. A stale drop is not:
	/// a wider budget takes it back.
	pub(in crate::model::track) fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		let (run, hole) = self.data.drops.map.get_key_value(&key)?;
		let gone = match hole {
			Hole::Skip => true,
			Hole::Drop | Hole::Old { .. } => dropped && hole.stale_budget().is_none(),
		};
		gone.then_some(run.end)
	}

	/// The runs of `keys` outside every whole group's span, where a group may still start:
	/// none starts inside one (see [`Self::span_end`]).
	pub(in crate::model::track) fn outside_spans(&self, keys: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		let mut runs = Vec::new();
		let mut at = keys.start;
		while at < keys.end {
			// A whole group's span may run past the rest of `keys`.
			at = self.span_end(at).max(at);
			if at >= keys.end {
				break;
			}
			// The next span starts just past the next group held whole.
			let next = self
				.data
				.lookup
				.range(at..keys.end)
				.find_map(|(key, slot)| slot.end().filter(|end| *end > key + 1).map(|_| key + 1))
				.unwrap_or(keys.end);
			if at < next {
				runs.push(at..next);
			}
			at = next;
		}
		runs
	}

	/// Where a run of starts up to the exclusive `end` ends once it takes in the rest of the
	/// span of the group it reaches into: no other group starts inside a whole group's span,
	/// from its start to its end (see [`group::Producer::finish_at`]). `end` itself when the
	/// group starting below it is not held whole.
	pub(in crate::model::track) fn span_end(&self, end: u64) -> u64 {
		let c = &self.data;
		match c.lookup.range(..end).next_back() {
			Some((_, slot)) => slot.end().map_or(end, |whole| whole.max(end)),
			None => end,
		}
	}

	/// The span of the group held whole that holds `key` strictly past its start, which no other
	/// group starts inside: `None` when the group starting below `key` is not held whole or ends
	/// at or before it. When that group is still open, registers `waiter` on its outcome so
	/// finishing it whole wakes the caller without a track-level write.
	pub(in crate::model::track) fn poll_whole_around(&self, key: u64, waiter: &kio::Waiter) -> Option<ops::Range<u64>> {
		let (&start, slot) = self.data.lookup.range(..key).next_back()?;
		if let Some(end) = slot.end() {
			return (end > key).then_some(start..end);
		}
		for copy in slot.copies() {
			let _ = copy.poll_closed(waiter);
		}
		None
	}

	/// When the latest group cached at `keys` landed here, `None` when none is.
	pub(in crate::model::track) fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		self.data.lookup.range(keys).map(|(_, slot)| slot.arrived).max()
	}

	/// One past the declared skip run holding `key`, if `key` was declared skipped.
	pub(in crate::model::track) fn skip_end(&self, key: u64) -> Option<u64> {
		match self.data.drops.map.get_key_value(&key) {
			Some((run, Hole::Skip)) => Some(run.end),
			_ => None,
		}
	}

	/// What this track says of `gap`, a run of keys between two that a reader settled.
	pub(in crate::model::track) fn judge_gap(&self, gap: &ops::Range<u64>) -> Gap {
		// A verdict still held reaches the reader through its drop scan, and a group lost unread
		// or dropped by the subscription alone is asked for again.
		if self.data.lookup.range(gap.clone()).next().is_some()
			|| self.data.eviction.lost.holds(gap.start..=gap.end - 1)
			|| (self.data.drops.cover(gap.start)).is_some_and(|run| gap.end <= run.end)
		{
			return Gap::Held;
		}
		// Without a handle to create it, a track's own publisher never fills a start it passed.
		let filled = self.data.upstream.anchors.received() || (self.final_key().is_none() && self.fills_fetches());
		match !filled || self.data.production.arrivals.covers(gap.clone()) {
			true => Gap::Given,
			false => Gap::Open,
		}
	}

	/// Skip `groups`, replacing any drop of them, final or stale: "never produced" is the most
	/// authoritative verdict on a key. A reader a drop already ended stays ended, and a relay
	/// forwards the skip over the drop it reported. A cached group no copy finished whole (one
	/// still arriving, given up, or cut short by its transport) is superseded: its copies end
	/// with [`StreamError::Skip`] and leave the cache. One a copy finished whole is never
	/// overwritten, since it was produced after all. Returns the cached keys left alone. See
	/// [`group::Producer::skip`].
	pub(in crate::model::track) fn skip_groups(&mut self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.skip_from(groups, Source::Publisher)
	}

	pub(in crate::model::track) fn skip_from(&mut self, groups: ops::Range<u64>, source: Source<'_>) -> RangeSet<u64> {
		let mut cached = RangeSet::new();
		if groups.is_empty() {
			return cached;
		}
		// Monotonic appends skip an empty gap with no cached groups or prior drops.
		if self.data.lookup.range(groups.clone()).next().is_none()
			&& self.data.drops.map.overlapping(&groups).next().is_none()
		{
			self.cache.wakes().arrived(groups.clone());
			self.forget_skipped(groups.clone());
			self.withdraw_starts(&[groups.clone()].into_iter().collect());
			self.change_from(groups, Some(Hole::Skip), source);
			return cached;
		}
		let mut left = RangeSet::new();
		left.insert(groups.clone());
		let mut superseded = Vec::new();
		for (&key, slot) in self.data.lookup.range(groups.clone()) {
			let Some(end) = key.checked_add(1) else {
				continue;
			};
			match slot.finished_whole() {
				true => {
					left.remove(key..end);
					cached.insert(key..end);
				}
				false => superseded.push(key),
			}
		}
		for key in superseded {
			if let Some(slot) = self.uncache(key) {
				// Retracting a live group is a new skip even below the append boundary.
				if !matches!(source, Source::Eviction(_))
					&& self.own_publisher()
					&& key < self.data.production.appended.unwrap_or(0)
					&& let Some(age) = self.info.as_ref().and_then(|info| info.max_age)
					&& !age.is_zero()
				{
					let now = self.cache.pool().now_wall();
					self.data.drops.fresh.protect(key..key + 1, now, age, None);
				}
				slot.abort(Error::Stream(StreamError::Skip));
			}
		}
		for run in left.iter() {
			self.forget_skipped(run.clone());
		}
		// Already skipped: nothing changes, so no reader rescans.
		for (run, hole) in self.data.drops.map.overlapping(&groups) {
			if *hole == Hole::Skip {
				left.remove(run.clone());
			}
		}
		self.withdraw_starts(&left);
		for run in left.iter() {
			self.cache.wakes().arrived(run.clone());
			self.change_from(run.clone(), Some(Hole::Skip), source);
		}
		cached
	}

	/// The publisher now says it never produced `keys`, so upstream's answers naming one as the
	/// group containing their time place nobody from here on: the session asks again for whoever
	/// waits. An answer in a pause names the key it starts at too, which nothing tells apart from a
	/// retracted group, so it is asked again once.
	fn withdraw_starts(&mut self, keys: &RangeSet<u64>) {
		let Some(first) = keys.first().map(|run| run.start) else {
			return;
		};
		let upstream = &mut self.data.upstream;
		let mut withdrawn = false;
		for (time, reported) in upstream.time_starts.range_mut(first..) {
			if (reported.start).is_some_and(|start| start <= *time && keys.contains(&start)) {
				reported.start = None;
				upstream.tail_answered.remove(time);
				withdrawn = true;
			}
		}
		if withdrawn {
			upstream.placing += 1;
			let wakes = self.subscriptions.lock().retract();
			self.data.deferred.push(wakes);
		}
	}

	/// Forget what `groups`, never produced, said of time: a fetched copy's start, which may outlive
	/// its slot, and the largest group upstream reported.
	fn forget_skipped(&mut self, groups: ops::Range<u64>) {
		let stamps = self.data.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
		let fetched: Vec<u64> = (stamps.range(groups.clone()))
			.filter(|(_, stamp)| stamp.from == StampFrom::Fetched)
			.map(|(&key, _)| key)
			.collect();
		for key in fetched {
			stamps.remove(&key);
		}
		if self.data.upstream.anchors.received()
			&& let Some(largest) = self.cache.reported_largest()
			&& groups.contains(&largest.group)
		{
			self.data.upstream.skipped_largest = Some(largest.group);
		}
	}

	/// Settle an append at `key`: skip every key below it that this track's own
	/// publisher never produced or dropped, from just past its previous append (or 0 before the
	/// first, even when groups were created earlier), since appending says it will not go back.
	/// A drop given there stays a drop.
	///
	/// A reader asking from the oldest group is owed every key from 0, so a time-keyed track
	/// whose first group starts at its wall-clock time would otherwise leave it waiting on keys
	/// no one will produce. A received copy records nothing it produced, so it skips nothing
	/// before its first append.
	pub(in crate::model::track) fn appended(&mut self, key: u64) {
		self.skip_to(key);
		let appended = key + 1;
		let production = &mut self.data.production;
		production.appended = Some(appended);
		production.fill_drops.remove(0..appended);
		if !production.produced.is_empty() {
			production.produced.remove(0..appended);
		}
	}

	/// Once no [`Requests`] handle is left to create them, skip the keys below the newest group
	/// this track's own publisher never produced, except those a fill already taken still
	/// answers, but `ending`'s, a fill closing now: its end does this again. Whether it skipped
	/// any. Read first, so a call with nothing to skip never flags the state modified and wakes
	/// its readers.
	pub(in crate::model::track) fn skip_unclaimed(
		state: &mut kio::Mut<'_, Self>,
		fills: &fill::FillState,
		ending: Option<u64>,
	) -> bool {
		if fills.has_handlers() || !state.own_publisher() {
			return false;
		}
		let taken = fills.taken(ending);
		let boundary = state.data.max_key.and_then(|max| {
			state
				.data
				.production
				.appended
				.or_else(|| (!state.data.upstream.anchors.received()).then_some(0))
				.filter(|from| *from < max)
				.map(|from| from..max)
		});
		let no_taken = boundary
			.as_ref()
			.is_none_or(|run| taken.overlapping(run.clone()).next().is_none());
		// No handler is left to answer what the read window retired, so the skips it still
		// retains go back to readers, keeping their original deadlines.
		let mut retired = state.data.production.retired_skips.clone();
		for run in taken.iter() {
			retired.remove(run.clone());
		}
		for run in retired.iter() {
			state.skip_groups(run.clone());
		}
		let skips = state.unproduced(taken);
		for run in skips.iter() {
			state.settle_run(run.clone());
		}
		// With no fill still able to create a key, the newest created group settles the
		// boundary as well. This keeps forgotten gaps below it as NotFound after a later append.
		if no_taken && let Some(run) = boundary {
			state.skip_to(run.end);
		}
		!skips.is_empty() || !retired.is_empty()
	}

	/// The keys below the newest group this track's own publisher never produced, skipped, or
	/// gave up, from just past its previous append or skip (or 0), outside `covered`: what a
	/// [`Requests`] handle could still create there.
	pub(in crate::model::track) fn unproduced(&self, covered: RangeSet<u64>) -> RangeSet<u64> {
		let mut left = RangeSet::new();
		let from = self.data.production.appended.unwrap_or(0);
		// A declared end changes nothing: no writer is left to create below the newest group.
		let Some(max) = self.data.max_key else {
			return left;
		};
		if from >= max {
			return left;
		}
		left.insert(from..max);
		for run in self.data.production.produced.iter().chain(covered.iter()) {
			left.remove(run.clone());
		}
		for (run, _) in self.data.drops.map.overlapping(&(0..max)) {
			left.remove(run.clone());
		}
		left
	}

	/// Skip every key below `end` this track's own publisher never produced, skipped, or
	/// dropped, from just past its previous append (or 0 before the first): a gap appended at
	/// the head. A drop given there stays a drop: settling the head says nothing new of a key
	/// the publisher already named. A group created at or past `end` stays produced, for an
	/// append that must pass it.
	pub(in crate::model::track) fn skip_to(&mut self, end: u64) {
		let own = (!self.data.upstream.anchors.received()).then_some(0);
		let Some(from) = self.data.production.appended.or(own) else {
			return;
		};
		if from >= end {
			self.data.production.fill_drops.remove(0..end);
			return;
		}
		let cache = &self.data;
		if cache.production.produced.is_empty() && cache.drops.map.overlapping(&(from..end)).next().is_none() {
			self.settle_run(from..end);
		} else {
			let mut left = RangeSet::new();
			left.insert(from..end);
			for run in cache.production.produced.iter() {
				left.remove(run.clone());
			}
			for (run, _) in cache.drops.map.overlapping(&(from..end)) {
				left.remove(run.clone());
			}
			for run in left.iter() {
				self.settle_run(run.clone());
			}
			self.data.production.produced.remove(0..end);
		}
		self.data.production.appended = Some(end);
		self.data.production.fill_drops.remove(0..end);
	}

	/// Skip `run`, which this track's own publisher never produced, skipped, or dropped,
	/// except inside exact fill-drop records, where only a retained skip proves the key never existed.
	pub(in crate::model::track) fn settle_run(&mut self, run: ops::Range<u64>) {
		let lost: Vec<_> = self
			.data
			.production
			.fill_drops
			.overlapping(&run)
			.map(|drop| drop.start.max(run.start)..drop.end.min(run.end))
			.collect();
		let mut from = run.start;
		for drop in lost {
			self.give_up_run(from..drop.start, &Hole::Skip);
			let gaps: Vec<_> = self.data.production.retired_skips.gaps(&drop).collect();
			let mut inside = drop.start;
			for gap in gaps {
				self.give_up_run(inside..gap.start, &Hole::Skip);
				inside = gap.end;
				self.give_up_run(gap, &Hole::Drop);
			}
			self.give_up_run(inside..drop.end, &Hole::Skip);
			from = drop.end;
		}
		self.give_up_run(from..run.end, &Hole::Skip);
	}

	pub(in crate::model::track) fn give_up_run(&mut self, run: ops::Range<u64>, hole: &Hole) {
		if run.is_empty() {
			return;
		}
		match hole {
			Hole::Skip => {
				self.skip_groups(run);
			}
			_ => {
				self.drop_groups(run, hole.clone());
			}
		}
	}

	/// Record that this track's own publisher dropped `groups` through a fill.
	pub(in crate::model::track) fn record_lost(&mut self, groups: ops::Range<u64>) {
		if self.data.upstream.anchors.received() {
			return;
		}
		let start = self
			.data
			.production
			.appended
			.map_or(groups.start, |appended| groups.start.max(appended));
		if start >= groups.end {
			return;
		}
		let fill_drops = &mut self.data.production.fill_drops;
		fill_drops.insert(start..groups.end);
		if fill_drops.len() > production::MAX_FILL_DROPS {
			let start = fill_drops.iter().next().expect("nonempty").start;
			let end = fill_drops.iter().next_back().expect("nonempty").end;
			fill_drops.clear();
			fill_drops.insert(start..end);
		}
	}

	/// Forget every run held as stale, and every run the replaced subscription dropped for
	/// itself alone; see [`Producer::supersede_stale`].
	pub(in crate::model::track) fn supersede_stale(&mut self) -> RangeSet<u64> {
		self.data.eviction.lost.forget_dropped();
		let stale: RangeSet<u64> = self
			.data
			.drops
			.map
			.iter()
			.filter(|(_, hole)| hole.stale_budget().is_some())
			.map(|(run, _)| run.clone())
			.collect();
		for run in stale.iter() {
			self.change_drops(run.clone(), None);
		}
		stale
	}

	/// Keep the change index aligned with the range map, including the neighbours an
	/// insertion coalesces and the two pieces a removal can leave.
	pub(in crate::model::track) fn change_drops(&mut self, groups: ops::Range<u64>, hole: Option<Hole>) {
		self.change_from(groups, hole, Source::Publisher);
	}

	fn change_from(&mut self, groups: ops::Range<u64>, hole: Option<Hole>, source: Source<'_>) {
		// A group skipped never arrives to take the head lent for it. A drop, stale or not, can
		// still be followed by the group, so its loan stands until the pool reclaims it.
		if hole == Some(Hole::Skip) {
			let lent = self.data.copies.lent.get_mut().unwrap_or_else(PoisonError::into_inner);
			lent.retain(|key| !groups.contains(&key));
			self.cache.skip_largest(&groups);
			if !self.data.upstream.anchors.received() {
				let now = self.cache.pool().now_wall();
				let age = self
					.info
					.as_ref()
					.and_then(|info| info.max_age)
					.filter(|age| !age.is_zero());
				let c = &mut self.data;
				let production = &mut c.production;
				if let Some(age) = age {
					let arrived = match source {
						Source::Eviction(at) => Some(at),
						_ => None,
					};
					let start = groups.start.max(production.appended.unwrap_or(0));
					// A drop the publisher now calls a skip is a new verdict, even below the
					// append boundary. A restored skip keeps the deadline it retired with.
					let superseded: Vec<_> = match arrived {
						Some(_) => Vec::new(),
						None if groups.start >= start => Vec::new(),
						None => c
							.drops
							.map
							.overlapping(&(groups.start..start))
							.filter(|(_, hole)| **hole != Hole::Skip)
							.map(|(run, _)| run.start.max(groups.start)..run.end.min(start))
							.collect(),
					};
					for run in superseded {
						c.drops.fresh.protect(run, now, age, None);
					}
					if start < groups.end {
						if production.retired_skips.is_empty() {
							c.drops.fresh.protect(start..groups.end, now, age, arrived);
						} else {
							for gap in production.retired_skips.gaps(&(start..groups.end)) {
								c.drops.fresh.protect(gap, now, age, arrived);
							}
						}
					}
				}
				production.retired_fresh.transfer(&groups, &mut c.drops.fresh, now);
				if !production.retired_skips.is_empty() {
					production.retired_skips.remove(groups.clone());
				}
			}
		}
		let answer = match source {
			Source::Answer(span) => Some((span, groups.start)),
			_ => None,
		};
		self.update_drops(groups, hole);
		self.trim_drops(answer);
	}

	fn update_drops(&mut self, groups: ops::Range<u64>, hole: Option<Hole>) {
		let pool = self.cache.pool().clone();
		self.data.drops.change(groups, hole, &pool);
		self.retire_cut();
	}

	/// A bounded window of historical verdicts, independent of payload retention.
	pub(super) fn trim_drops(&mut self, answer: Option<(&ops::Range<u64>, u64)>) {
		let received = self.data.upstream.anchors.received();
		if !received {
			let now = self.cache.pool().now_wall();
			let c = &mut self.data;
			c.drops.fresh.prune(now);
			c.production.trim_retired(now);
		}
		// A pool without a byte target never sheds even stale hints.
		while received && self.data.drops.stale_over_cap() {
			let Some(run) = self.reclaimable_drop(&self.data.drops.old, 0) else {
				break;
			};
			self.forget_drops(run);
		}
		loop {
			let drops = &self.data.drops;
			if drops.finals.max(drops.born.len()) <= MAX_FINAL_RUNS {
				break;
			}
			let victim = if received {
				self.reclaimable_drop(&drops.gone, 0)
			} else {
				// Only an explicit history answer gets priority over the next victim.
				let kept = self.kept_drops();
				let drops = &mut self.data.drops;
				let runs = drops
					.map
					.overlapping(&(drops.fresh.scan_from..kept))
					.map(|(run, _)| run);
				drops.fresh.victim(runs, kept, answer)
			};
			let Some(mut run) = victim else {
				break;
			};
			let drops = &self.data.drops;
			// Refreshing part of a drop can split its expiry without splitting the verdict.
			// When only the expiry index overflowed, forget just its lowest entry.
			if drops.finals <= MAX_FINAL_RUNS
				&& let Some((entry, _)) = drops.born.get_key_value(&run.start)
			{
				run.end = run.end.min(entry.end);
			}
			self.forget_drops(run);
		}
	}

	/// Whether a run of the drop set may have outlived the pool's expiry window by `now`.
	pub(in crate::model::track) fn drops_expired(&self, now: u64) -> bool {
		let c = &self.data;
		let wall = self.cache.pool().now_wall();
		c.drops.expired(now) || c.drops.fresh.expired(wall) || c.production.retired_fresh.expired(wall)
	}

	/// Forget the runs of the drop set given up longer than the pool's expiry window before
	/// `now`. Their keys are unknown again to a reader that never judged them. Walk the
	/// set only once its oldest run is due. Expiry ticks round up to a quarter window.
	pub(in crate::model::track) fn expire_drops(&mut self, now: u64) {
		if !self.drops_expired(now) {
			return;
		}
		let kept = self.kept_drops();
		let expired: Vec<_> = self
			.data
			.drops
			.expiries()
			.filter(|(run, expires)| now >= **expires && run.start < kept && !self.pins_drops(run.start))
			.map(|(run, _)| run.start..run.end.min(kept))
			.collect();
		let live_only = self.own_publisher() && !self.fills_fetches();
		for run in expired {
			if !live_only {
				self.forget_drops(run);
				continue;
			}
			// An expiry tick may span both drops and skips. Without a history
			// handler only the former can expire. Keep skips in the bounded map,
			// but stop dating them against the payload cache's idle window.
			let skips = self.skipped_in(run.clone());
			for gap in skips.gaps(&run) {
				self.forget_drops(gap);
			}
			self.data.drops.born.remove(run);
		}
		self.trim_drops(None);
		self.data.drops.oldest = self
			.data
			.drops
			.expiries()
			.filter(|(run, _)| run.start < kept && !self.pins_drops(run.start))
			.map(|(_, expires)| *expires)
			.min();
	}

	/// A cached group protects the run above it from idle expiry, up to the track-wide history
	/// limit, so two cached groups never lose what lies between them. A received copy keeps only
	/// a skip, which no upstream takes back: forgotten between groups it still serves, each gap
	/// would cost its readers a request. It can ask upstream again about any other verdict.
	pub(in crate::model::track) fn pins_drops(&self, key: u64) -> bool {
		self.pinnable(key)
			.and_then(|run| run.start.checked_sub(1))
			.is_some_and(|below| self.data.lookup.contains_key(&below))
	}

	/// The run holding `key` that a cached group directly below it keeps; see [`Self::pins_drops`].
	pub(super) fn pinnable(&self, key: u64) -> Option<ops::Range<u64>> {
		match self.data.upstream.anchors.received() {
			true => (self.data.drops.map.get_key_value(&key))
				.filter(|(_, hole)| **hole == Hole::Skip)
				.map(|(run, _)| run.clone()),
			false => self.data.drops.cover(key),
		}
	}

	/// Where the runs a reclaim may forget end: every run on a received copy, whose tail
	/// decides its end, but only those below a local track's edge, since one above it is what
	/// lets its declared end be reached (see [`Self::reaches`]). A local producer gives up only
	/// what it chose to. A closed track keeps them until its last handle frees the state.
	pub(in crate::model::track) fn kept_drops(&self) -> u64 {
		match self.data.upstream.anchors.received() {
			true => u64::MAX,
			false => self.next_key(),
		}
	}

	/// The runs in `runs` below [`Self::kept_drops`] were kept and are now reclaimable: date
	/// the oldest of them, which the expiry scan skipped, so the next scan finds it.
	pub(in crate::model::track) fn rearm_drops(&mut self, runs: ops::Range<u64>) {
		let runs = runs.start..runs.end.min(self.kept_drops());
		self.data.drops.rearm(runs);
	}

	/// Pay debt only with stale hints. A reader can judge those again or ask for a fill.
	pub(in crate::model::track) fn shed_drops(&mut self, cap: u64) -> u64 {
		let mut paid = 0u64;
		let mut from = 0;
		while self.data.eviction.debt > 0
			&& paid < cap
			&& let Some(run) = self.reclaimable_drop(&self.data.drops.old, from)
		{
			from = run.end;
			let billed = self.data.drops.bill.size();
			self.forget_drops(run);
			let freed = billed.saturating_sub(self.data.drops.bill.size());
			self.data.eviction.debt = self.data.eviction.debt.saturating_sub(freed);
			paid = paid.saturating_add(freed);
		}
		paid
	}

	/// The lowest verdict in `index` below the edge. Adjacent verdicts can
	/// share an index entry, so reclaim just the first run of the map.
	fn reclaimable_drop(&self, index: &WindowSet, from: u64) -> Option<ops::Range<u64>> {
		let kept = self.kept_drops();
		if from >= kept {
			return None;
		}
		let drops = &self.data.drops;
		index
			.overlapping(&(from..kept))
			.find(|run| drops.gone.contains(&run.start) || !self.pins_drops(run.start))
			.and_then(|run| drops.map.get_key_value(&run.start))
			.map(|(run, _)| run.start..run.end.min(kept))
	}

	/// Forget `run` of the drop set to reclaim it, accounting it in the arrivals as an evicted
	/// group stays: the publisher accounted for it, so neither the tail nor a reader waits on
	/// it again, and a reader that never judged it asks a fill or judges it by its budget.
	///
	/// On a copy whose wire names every start, the run alone is accounted, since a gap below it
	/// is still owed, and the arrivals' own bound covers what that adds. Otherwise a reclaim
	/// never adds a run to the arrivals, so forgetting a flood of fragments costs nothing there:
	/// a run touching no accounted one takes the gap below it too, given up early as a fold
	/// would. Nothing below the tail's floor is accounted, since nothing waits on it and
	/// accounting it would lower the floor onto gaps nobody waited for. Without a declared start
	/// the lowest arrival stands in for that floor, which a lower one still moves down, so a run
	/// reaching it extends it down instead: that opens no gap. A proven copy never folds a gap,
	/// so a skip it left unaccounted under the floor would hold a reader reaching there, such
	/// as an oldest read, forever: it accounts that skip's keys alone instead, leaving the lowest
	/// arrival where the feed began, so the floor stays put and the reader's fill settles them.
	/// Only a skip, which is final: a newer upstream subscription judges a drop there afresh.
	pub(in crate::model::track) fn forget_drops(&mut self, run: ops::Range<u64>) {
		// Read before the drop set forgets which keys were skipped.
		let skipped = match self.data.upstream.proven {
			true => self.skipped_in(run.start..run.end.min(self.tail_floor())),
			false => RangeSet::new(),
		};
		if !self.data.upstream.anchors.received() {
			let now = self.cache.pool().now_wall();
			let exact_skip = self
				.data
				.drops
				.map
				.get_key_value(&run.start)
				.is_some_and(|(held, hole)| *held == run && *hole == Hole::Skip);
			if exact_skip {
				let c = &mut self.data;
				if !c.production.produced.is_empty() {
					c.production.produced.remove(run.clone());
				}
				c.production.retired_skips.insert(run.clone());
				c.drops.fresh.transfer(&run, &mut c.production.retired_fresh, now);
				c.production.trim_retired(now);
			} else {
				let skips = self.skipped_in(run.clone());
				let c = &mut self.data;
				for skip in skips.iter() {
					if !c.production.produced.is_empty() {
						c.production.produced.remove(skip.clone());
					}
					c.production.retired_skips.insert(skip.clone());
					c.drops.fresh.transfer(skip, &mut c.production.retired_fresh, now);
				}
				c.production.trim_retired(now);
			}
		} else {
			let drops = &mut self.data.drops;
			for (held, hole) in drops.map.overlapping(&run) {
				if *hole == Hole::Skip {
					let (end, recorded) = drops.forgotten_skips.unwrap_or_default();
					let changed = drops.changes.at(held.start).unwrap_or(0);
					drops.forgotten_skips = Some((end.max(held.end.min(run.end)), recorded.max(changed)));
				}
			}
		}
		self.update_drops(run.clone(), None);
		self.data.drops.forgotten.record(run.clone());
		self.account_given(run, &skipped);
	}

	/// Account `run`, which the publisher accounted for without a group, in the arrivals as
	/// [`Self::forget_drops`] says, with `skipped`, the skips under the tail's floor it holds.
	pub(in crate::model::track) fn account_given(&mut self, run: ops::Range<u64>, skipped: &RangeSet<u64>) {
		let floor = self.tail_floor();
		let reaches = self.data.upstream.start == FeedStart::Unknown
			&& self
				.data
				.production
				.arrivals
				.lowest()
				.is_some_and(|lowest| run.start < lowest && lowest <= run.end);
		let start = if reaches { run.start } else { run.start.max(floor) };
		// The highest accounted run starting at or below the run's end touches it when it ends
		// at or past its start; otherwise it is the run below.
		let start = match self.data.production.arrivals.end_below(run.end) {
			_ if start >= run.end => run.end,
			Some(end) if end >= start => start,
			_ if self.data.upstream.proven => start,
			below => below.map_or(floor, |end| end.max(floor)),
		};
		if skipped.is_empty() {
			if start >= run.end {
				return;
			}
			let now = self.cache.pool().now_wall();
			let since = self
				.outcome
				.end()
				.and_then(|end| end.tail.pending())
				.map_or(now, |tail| tail.min(now));
			let keys = start..run.end;
			self.data.production.arrivals.account_under(keys.clone(), start, since);
			self.cache.wakes().arrived(keys);
			self.bill_arrivals();
			return;
		}
		// A skip reaching the run joins it in one insertion: inserted alone at the arrivals'
		// bound, it would be the lowest run, forgotten at once with every key under it.
		let mut under: Vec<_> = skipped.iter().cloned().collect();
		let mut joined = start;
		while start < run.end
			&& let Some(skip) = under.pop_if(|skip| skip.end >= joined)
		{
			joined = joined.min(skip.start);
		}
		if start < run.end {
			under.push(joined..run.end);
		}
		if under.is_empty() {
			return;
		}
		let now = self.cache.pool().now_wall();
		// Only a first run takes this as the age of the gap below it, which nothing opened yet:
		// the tail's, so an end already reached stays reached.
		let since = self
			.outcome
			.end()
			.and_then(|end| end.tail.pending())
			.map_or(now, |tail| tail.min(now));
		for keys in under {
			// Only the keys from the start of the run itself move the lowest arrival.
			self.data.production.arrivals.account_under(keys.clone(), start, since);
			self.cache.wakes().arrived(keys);
		}
		self.bill_arrivals();
	}

	/// Account `run`, which the upstream subscription dropped for itself alone: an ordered
	/// read need not wait on those keys, and a reader still owed one asks for history.
	pub(in crate::model::track) fn account_dropped(&mut self, run: ops::Range<u64>) {
		// A later update can lower the floor on this same subscription. Even below today's
		// floor, it will not repeat a group it dropped. Keep the exact run in a proven
		// ledger, without moving the start or accounting for any gaps beside it.
		let mut under = RangeSet::new();
		if self.data.upstream.proven && run.start < self.tail_floor() {
			under.insert(run.start..run.end.min(self.tail_floor()));
		}
		self.account_given(run.clone(), &under);
		// Nothing at or past the end exists to ask for.
		let run = run.start..run.end.min(self.final_key().unwrap_or(u64::MAX));
		if run.is_empty() {
			return;
		}
		let now = self.cache.pool().now_wall();
		let grace = self.arrival_grace();
		self.data.eviction.lost.expire(now, grace);
		self.data.eviction.lost.dropped(run.clone(), now);
		self.bill_lost();
		self.cache.wakes().arrived(run);
	}

	/// Remove an aborted slot: like an evicted group, it leaves nothing behind, and one given
	/// up for now is lost to the cache as an evicted one is, so the readers that judged it
	/// cached judge it again. Each fill that asked for it keeps that its source failed it, so
	/// its readers do not ask the source for it forever.
	pub(in crate::model::track) fn reclaim_aborted(&mut self, key: u64) {
		if let Some(slot) = self.uncache(key)
			&& slot.is_abandoned()
		{
			if !slot.is_settled() {
				self.data.eviction.cut = Some(match self.data.eviction.cut.take() {
					Some(cut) => (*cut.start()).min(key)..=(*cut.end()).max(key),
					None => key..=key,
				});
			}
			let now = self.cache.pool().now_wall();
			let grace = self.arrival_grace();
			self.data.eviction.lost.expire(now, grace);
			// Its frames are gone, so it holds nothing a fill could not hold again.
			self.data.eviction.lost.evicted(key, now, 0);
			self.bill_lost();
			let landed = (self
				.data
				.eviction
				.inboxes
				.get_mut()
				.unwrap_or_else(PoisonError::into_inner))
			.evicted(key, slot.cached);
			if landed {
				self.data.eviction.evictions += 1;
			}
			self.data.fills.read().cut(key);
		}
	}

	/// Why `key` was given up, if it was.
	pub(in crate::model::track) fn given_up(&self, key: u64) -> Option<Error> {
		self.data.drops.map.get(&key).map(|hole| Error::Stream(hole.error()))
	}
}
