use super::*;

impl TrackState {
	/// Whether held group `key` outlived the track's max age by its own arrival here with
	/// nothing that would ever judge it against the publisher's live edge: no subscription feeds
	/// this copy past it and no successor arrived. Upstream may since have
	/// moved on, so the group expires from new lookups into a miss rather than this copy
	/// answering `Old` for it. A feed or a successor since does not make it fresh again (see
	/// [`Self::mark_lapsed`]). Judged for a lookup made at `opened`: a group that arrived since
	/// may be the answer to it, so it stays, as does one a fill holds for a reader that has yet
	/// to take it.
	fn unfed_expired(&self, key: u64, opened: crate::clock::Instant) -> bool {
		let Some(slot) = self.data.lookup.get(&key).filter(|slot| slot.arrived < opened) else {
			return false;
		};
		(slot.lapsed || (self.arrived_above(key, &Servable::ALL).is_none() && self.lapses(key, slot)))
			&& !self.fill_held(key)
	}

	/// Whether held group `key` is past the track's max age now: since its successor arrived, or
	/// since it did with no successor and no feed past it.
	///
	/// Only on a copy whose wire answers a range by its start, which can ask for the group again:
	/// over an older wire, a subscription starts at the latest group, so a miss would lose it
	/// instead. One still arriving is the feed's to finish until the last
	/// declared group: nothing can feed the copy past it, even if the subscription stays open.
	fn lapses(&self, key: u64, slot: &Slot) -> bool {
		self.lapses_below(key, slot, || {
			self.arrived_above(key, &Servable::ALL).map(|(_, above)| above)
		})
	}

	/// [`Self::lapses`], whose successor arrived at `above`, looked up only for a group that could.
	fn lapses_below(&self, key: u64, slot: &Slot, above: impl FnOnce() -> Option<crate::clock::Instant>) -> bool {
		let upstream = &self.data.upstream;
		let Some(bound) = self.max_age_bound().filter(|_| upstream.anchors == Anchors::Wire) else {
			return false;
		};
		// An open live tail can still be reset after the track ended. Its
		// replacement is a fill, which must be allowed to finish. A whole
		// group reached by a live feed stays usable as usual.
		if slot.is_live()
			&& !slot.is_settled()
			&& !slot.serving().is_filled()
			&& self.final_key().is_some_and(|end| end.checked_sub(1) == Some(key))
		{
			return self.aged(slot.arrived, bound);
		}
		slot.finished_whole()
			&& match above() {
				Some(above) => self.aged(above, bound),
				None => !upstream.fed.feeds_from(key) && self.aged(slot.arrived, bound),
			}
	}

	/// Remember which groups held below `below` are past the track's max age, before a group
	/// landing there starts their clock over. Costs only the groups whose successor a landing at
	/// `below` becomes.
	pub(in crate::model::track) fn mark_lapsed(&mut self, below: u64) {
		if self.data.upstream.anchors != Anchors::Wire || self.max_age_bound().is_none() {
			return;
		}
		let mut lapsed = Vec::new();
		for (&key, slot) in self.data.lookup.range(..below).rev() {
			if !slot.lapsed && self.lapses(key, slot) {
				lapsed.push(key);
			}
			if slot.succeeds() {
				break;
			}
		}
		self.set_lapsed(lapsed);
	}

	/// Remember which groups that sat here with no feed past them are past the track's max age,
	/// before a new feed takes over: upstream may have moved on from any of them, not only the
	/// newest. One a feed already reaches past is judged against that feed's live edge instead.
	/// Walks down from the newest, so each finds its successor at once.
	pub(in crate::model::track) fn mark_unfed_lapsed(&mut self) {
		if self.data.upstream.anchors != Anchors::Wire || self.max_age_bound().is_none() {
			return;
		}
		let fed = &self.data.upstream.fed;
		let mut lapsed = Vec::new();
		let mut held: Option<(u64, crate::clock::Instant)> = None;
		for (&key, slot) in self.data.lookup.iter().rev() {
			if !slot.lapsed && !fed.feeds_from(key) {
				let above = || {
					let gone = self.departed_above(key, &Servable::ALL, held.map(|(start, _)| start));
					gone.map(|(_, gone)| gone.arrived).or(held.map(|(_, arrived)| arrived))
				};
				if self.lapses_below(key, slot, above) {
					lapsed.push(key);
				}
			}
			if slot.succeeds() {
				held = Some((key, slot.arrived));
			}
		}
		self.set_lapsed(lapsed);
	}

	fn set_lapsed(&mut self, keys: Vec<u64>) {
		for key in keys {
			self.data.lookup.get_mut(&key).expect("a cached group").lapsed = true;
		}
	}

	/// Whether a closed copy no longer answers a new read for held group `key`, which goes
	/// upstream instead: the group is past the track's max age by what reached the copy. Nothing
	/// feeds it any more, so one with no successor counts from its own arrival.
	pub(in crate::model::track) fn lapsed(&self, key: u64) -> bool {
		let Some(bound) = self.max_age_bound() else {
			return false;
		};
		let Some(slot) = self.data.lookup.get(&key) else {
			return false;
		};
		self.data.upstream.anchors == Anchors::Wire
			&& (slot.lapsed
				|| self.drifted(key, &self.drift_edge(&Servable::ALL), bound)
				|| (self.arrived_above(key, &Servable::ALL).is_none() && self.aged(slot.arrived, bound)))
	}

	/// Archive deadlines also apply to unbounded reads. A reader already holding
	/// the group drains its copy while later lookups go back through the store.
	pub(in crate::model::track) fn archive_expired(&self, key: u64) -> bool {
		#[cfg(feature = "_archive")]
		if let Some(at) = self.data.lookup.get(&key).and_then(|slot| slot.expires) {
			return kio::clock::wall() >= at;
		}
		let _ = key;
		false
	}

	/// Let group `key` go if its deadline still holds, a live one as lost to the
	/// cache, as an eviction does, but without failing it: a reader holding it reads on.
	/// Returns whether it did.
	fn expire_unfed(&mut self, key: u64, opened: crate::clock::Instant) -> bool {
		if !self.archive_expired(key) && !self.unfed_expired(key, opened) {
			return false;
		}
		kio::sim_sometimes!("a group outlives its max age with no feed");
		let slot = self.data.lookup.get(&key).expect("a cached group");
		if slot.visible {
			self.lose(key, slot.cache_size());
		}
		// An unfinished tail may still be in another reader's hands. Teardown
		// must end its writers even after the group leaves the cache.
		for group in self.let_go(key).copies().filter(|group| !group.is_settled()) {
			self.detach(group);
		}
		true
	}

	/// The account leading to the track to take [`Self::expire_unfed`] on, once it is due: its
	/// lock is taken only then.
	pub(in crate::model::track) fn expiring(
		&self,
		key: u64,
		opened: crate::clock::Instant,
	) -> Option<Arc<cache::Track>> {
		(self.archive_expired(key) || self.unfed_expired(key, opened)).then(|| self.cache.clone())
	}

	/// [`Self::expire_unfed`] on the track `cache` accounts for, which [`Self::expiring`] found
	/// due. Call with no lock held: reaching the track takes its lock. Returns whether the group
	/// left the cache. A closed track's leaves only past its archive deadline: nothing could ask
	/// for it again. [`super::TrackWeak::answers`] keeps a new read of a lapsed one from getting
	/// here, except on a finished track some reader still holds, which serves what it ended with.
	pub(in crate::model::track) fn expire(
		cache: Option<Arc<cache::Track>>,
		key: u64,
		opened: crate::clock::Instant,
	) -> bool {
		let Some(cache) = cache else {
			return false;
		};
		let expire = |mut track: kio::Mut<'_, Self>| (track.expire_unfed(key, opened), track.deferred());
		let expired = match cache.track() {
			Some(track) => track.write().ok().map(expire),
			None => (cache.kept(|track| track.archive_expired(key).then(|| expire(track)))).flatten(),
		};
		let Some((expired, deferred)) = expired else {
			return false;
		};
		deferred.wake();
		expired
	}

	/// Retain wall and media bounds independently. The earliest arrival by key can be empty.
	pub(in crate::model::track) fn depart(&mut self, key: u64, slot: &Slot) {
		if !slot.is_shown() {
			if slot.succeeds() {
				self.cache.group_loosened(key);
			}
			return;
		}
		let below = self
			.data
			.lookup
			.range(..key)
			.next_back()
			.map_or(0, |(&below, _)| below + 1);
		if let Some(at) = self.started_at(slot) {
			self.data
				.stamps
				.get_mut()
				.unwrap_or_else(PoisonError::into_inner)
				.insert(
					key,
					Stamp {
						at: at.value(),
						from: StampFrom::Departed,
					},
				);
			self.trim_stamps(key);
		}
		if self.data.eviction.departed.range(below..key).next().is_none() {
			self.data
				.eviction
				.departed
				.insert(key, Departed { arrived: slot.arrived });
			self.forget_departed_above(key);
		}
	}

	/// Removing a slot joins its two gaps. Keep only the joined gap's lowest live departure, and the
	/// lowest fetched stamp below it: that one bounds the group under the gap, while the keys between
	/// the two are judged by the departure.
	pub(super) fn trim_stamps(&mut self, key: u64) {
		let state = &mut **self;
		let c = &mut state.data;
		let lo = c.lookup.range(..key).next_back().map_or(0, |(&k, _)| k + 1);
		let hi = c
			.lookup
			.range(key..)
			.next()
			.map_or(Bound::Unbounded, |(&k, _)| Bound::Excluded(k));
		let stamps = c.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
		let (mut fetched, mut departed) = (false, false);
		let mut extra = Vec::new();
		for (&at, stamp) in stamps.range((Bound::Included(lo), hi)) {
			let seen = match stamp.from {
				StampFrom::Fetched => &mut fetched,
				StampFrom::Held | StampFrom::Departed => &mut departed,
			};
			if std::mem::replace(seen, true) || (stamp.from == StampFrom::Fetched && departed) {
				extra.push(at);
			}
		}
		for at in extra {
			stamps.remove(&at);
			state.cache.record_change(at);
		}
	}

	/// Forget the arrival shadowed by a lower departure in this gap.
	pub(in crate::model::track) fn forget_departed_above(&mut self, key: u64) {
		let Some(from) = key.checked_add(1) else {
			return;
		};
		let above = self.data.lookup.range(from..).next().map(|(&above, _)| above);
		let shadowed = match above {
			Some(above) => self.data.eviction.departed.range(from..above).next(),
			None => self.data.eviction.departed.range(from..).next(),
		};
		let Some(&shadowed) = shadowed.map(|(key, _)| key) else {
			return;
		};
		// The lower departure in this gap (possibly `key` itself) still bounds every key
		// below it. From there up to `shadowed`, the next arrival may now be earlier.
		let below = self.data.eviction.departed.range(..=key).next_back().map(|(&k, _)| k);
		self.data.eviction.departed.remove(&shadowed);
		self.cache.record_change(shadowed);
		self.cache.wakes().landed(below, shadowed);
	}

	/// The live group gone just above `key` in `servable`, when the cache let it go below
	/// `held`, the next one it holds there: still `key`'s immediate successor.
	pub(in crate::model::track) fn departed_above(
		&self,
		key: u64,
		servable: &Servable,
		held: Option<u64>,
	) -> Option<(u64, &Departed)> {
		let c = &self.data;
		let from = key.checked_add(1)?;
		let mut gone = match held {
			Some(held) => c.eviction.departed.range(from..held),
			None => c.eviction.departed.range(from..),
		};
		gone.find(|(gone, _)| servable.contains(**gone))
			.map(|(&gone, record)| (gone, record))
	}

	/// `keys` cut below each live group `servable` holds that the cache let go of inside it: a
	/// group that landed late bounds the keys below it by its own arrival, so each piece shares
	/// one successor and is judged by its newest key. One piece when none lies inside.
	pub(in crate::model::track) fn split_at_departed<'a>(
		&'a self,
		keys: ops::Range<u64>,
		servable: &'a Servable,
	) -> impl Iterator<Item = ops::Range<u64>> + 'a {
		let from = keys.start.saturating_add(1);
		let mut cuts = BTreeSet::new();
		if from < keys.end {
			let stamps = self.data.stamps.read().unwrap_or_else(PoisonError::into_inner);
			cuts.extend(stamps.range(from..keys.end).map(|(&key, _)| key));
			cuts.extend(self.data.eviction.departed.range(from..keys.end).map(|(&key, _)| key));
		}
		let mut start = keys.start;
		cuts.into_iter()
			.filter(|&gone| servable.contains(gone))
			.chain(std::iter::once(keys.end))
			.map(move |end| {
				let piece = start..end;
				start = end;
				piece
			})
	}
	/// The live edge a subscription served `servable` measures drift against: the
	/// highest-key group in it that has presented a frame, or the largest group upstream
	/// reported while that is newer, or `None` while nothing stamped is servable (an
	/// unstamped track drives no media-time expiry; the wall clock alone judges it).
	///
	/// One scan answers a whole poll. The highest-key edge in range is above
	/// every candidate below it and above none at or past it. Recomputing per candidate
	/// would make walking a backlog of N groups off in one poll cost O(N^2).
	///
	/// Bounded only by the cap: a reader held below one by [`Subscriber::with_range`] can't jump
	/// past it, so the groups it still wants aren't stale just because the track ran on. The
	/// subscription's own ranges bound nothing, however soon they end.
	/// Fetched backfill is absent from `arrival`, so it cannot age subscription content
	/// as though it were a live replacement.
	pub(in crate::model::track) fn live_edge(&self, servable: &Servable) -> Option<PresentationEdge> {
		// A scale-less track's groups start at no time, so none is an edge: skip the scan.
		self.timescale()?;
		// A cold copy filled oldest first holds nothing near the edge its upstream already named.
		match (self.held_edge(servable), self.reported_edge(servable)) {
			(Some(held), Some(reported)) if held.timestamp < reported.timestamp => Some(reported),
			(held, reported) => held.or(reported),
		}
	}

	/// The highest-key group in `servable` that has presented a frame here.
	pub(in crate::model::track) fn held_edge(&self, servable: &Servable) -> Option<PresentationEdge> {
		self.timescale()?;
		self.find_servable(servable, 0, true, |slot| {
			if !slot.is_shown() {
				return None;
			}
			// The map is ordered by key, so the first stamped group from the
			// back is the newest content that exists.
			let timestamp = self.started_at(slot)?;
			Some(PresentationEdge {
				key: slot.group.start,
				from: EdgeFrom::Held(slot.stamp),
				timestamp: slot.latest().unwrap_or(timestamp),
			})
		})
	}

	/// The largest group in `servable` that the upstream of a received copy reported, starting at
	/// its key, or `None` where keys say nothing of time or it was skipped since.
	pub(in crate::model::track) fn reported_edge(&self, servable: &Servable) -> Option<PresentationEdge> {
		let upstream = &self.data.upstream;
		if upstream.starts_at_keys || !upstream.anchors.received() {
			return None;
		}
		let key = self.cache.reported_largest()?.group;
		if !servable.contains(key) || upstream.skipped_largest == Some(key) || self.skipped(key) {
			return None;
		}
		Some(PresentationEdge {
			key,
			from: EdgeFrom::Reported,
			timestamp: self.presented(key)?,
		})
	}

	/// This track's own edge within `servable`, for measuring drift. A scale-less track has
	/// none: its bare starts are no time, so it ages by arrival alone.
	pub(in crate::model::track) fn drift_edge(&self, servable: &Servable) -> Edge {
		Edge {
			presentation: WholeEdge::default(),
			whole: WholeEdge::default(),
			servable: *servable,
		}
	}

	/// Wake `waiter` once the largest group starts, which changes only the group; see
	/// [`Self::tail_asks`].
	pub(in crate::model::track) fn watch_final_start(&self, waiter: &kio::Waiter) {
		if let Some(slot) = (self.cache.largest()).and_then(|largest| self.data.lookup.get(&largest.group)) {
			let _ = slot.group.poll_started(waiter);
		}
	}

	/// Wake `waiter` once the group held at or before each of `times` places it: a frame past
	/// the time or the group ending changes only the group, yet lets
	/// [`Self::containing_received`] place the time.
	pub(in crate::model::track) fn watch_places(&self, times: impl Iterator<Item = u64>, waiter: &kio::Waiter) {
		if self.data.upstream.anchors != Anchors::Wire {
			return;
		}
		// One poll per group, at the largest of its times: a group that places that one places
		// every smaller one, and one that doesn't wakes the waiter on its next change. Polling
		// each time would spin on a group already past many of them.
		let mut run: Option<(u64, u64)> = None;
		for time in times {
			let Some((&key, _)) = self.data.lookup.range(..=time).next_back() else {
				continue;
			};
			match &mut run {
				Some((held, largest)) if *held == key => *largest = time.max(*largest),
				_ => {
					if let Some((held, largest)) = run.replace((key, time)) {
						self.watch_place(held, largest, waiter);
					}
				}
			}
		}
		if let Some((held, largest)) = run {
			self.watch_place(held, largest, waiter);
		}
	}

	/// Wake `waiter` once each copy of the group held at `key` places `time`.
	pub(in crate::model::track) fn watch_place(&self, key: u64, time: u64, waiter: &kio::Waiter) {
		for copy in self.data.lookup[&key].copies() {
			let _ = copy.poll_past(waiter, time);
		}
	}

	/// The live-feed groups in `range` still served: an aborted one cannot start a join, whose
	/// floor would then pass the usable group before it.
	pub(in crate::model::track) fn walked(
		&self,
		range: impl ops::RangeBounds<u64>,
	) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
		self.live(range).filter(|(_, slot)| slot.is_walked())
	}

	/// The live feed's cached groups within `range`, by key: never fetched backfill.
	pub(in crate::model::track) fn live(
		&self,
		range: impl ops::RangeBounds<u64>,
	) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
		// Without backfill every cached group is the feed's, so the cache is walked as is.
		match self.data.visible.len() == self.data.lookup.len() {
			true => LiveWalk::Cached(self.data.lookup.range(range)),
			false => LiveWalk::Indexed(
				self.data
					.visible
					.range(range)
					.map(|key| (key, self.data.lookup.get(key).expect("an indexed live slot"))),
			),
		}
	}

	/// The first live-feed group at or above `from` that `servable` covers for which `f`
	/// answers, lowest first or, with `rev`, highest first.
	pub(in crate::model::track) fn find_servable<'a, R>(
		&'a self,
		servable: &Servable,
		from: u64,
		rev: bool,
		mut f: impl FnMut(&'a Slot) -> Option<R>,
	) -> Option<R> {
		// A range ending before it starts would panic, and holds nothing anyway.
		if servable.end.is_some_and(|end| end < from) {
			return None;
		}
		let end = servable.end.map_or(Bound::Unbounded, Bound::Excluded);
		let mut live = self.live((Bound::Included(from), end));
		match rev {
			true => live.rev().find_map(|(_, slot)| f(slot)),
			false => live.find_map(|(_, slot)| f(slot)),
		}
	}

	/// Whether `edge` is still what it was resolved from: the servable incarnation held, or a
	/// reported group nothing skipped since.
	pub(in crate::model::track) fn stands(&self, edge: PresentationEdge) -> bool {
		match edge.from {
			EdgeFrom::Held(stamp) => self
				.data
				.lookup
				.get(&edge.key)
				.is_some_and(|slot| slot.stamp == stamp && slot.serves_end()),
			EdgeFrom::Reported => self.data.upstream.skipped_largest != Some(edge.key) && !self.skipped(edge.key),
		}
	}

	/// A whole group's declared end wins. Otherwise any higher frame bounds this group
	/// or hole, since groups never overlap. A walk can judge a hole even at a held key.
	pub(in crate::model::track) fn reach(&self, key: u64, own: bool, servable: &Servable) -> Option<Timestamp> {
		if own && let Some(end) = self.own_end(key) {
			return Some(end);
		}
		self.successor(key, servable, None).map(|(_, stamp)| stamp)
	}

	/// The track's timescale, or `None` on a scale-less track, or before its info is known.
	pub(in crate::model::track) fn timescale(&self) -> Option<crate::Timescale> {
		self.info.as_ref()?.timescale
	}

	/// A key, or a group's end, in the track's timescale, or `None` on a scale-less track,
	/// whose bare numbers are no time.
	pub(in crate::model::track) fn presented(&self, value: u64) -> Option<Timestamp> {
		Timestamp::new(value, self.timescale()?).ok()
	}

	/// Where the group in `slot` starts presenting: its first frame's timestamp, or `None` on
	/// a scale-less track, whose frames carry no time.
	pub(in crate::model::track) fn started_at(&self, slot: &Slot) -> Option<Timestamp> {
		self.timescale()?;
		slot.group.timestamp()
	}

	/// The first key cached past `key`. Time starts resolve against group keys, and no group
	/// spans another's start, so group `key` holds no time at or past it.
	pub(in crate::model::track) fn key_after(&self, key: u64) -> Option<u64> {
		self.data
			.lookup
			.range(key.checked_add(1)?..)
			.next()
			.map(|(&key, _)| key)
	}

	/// Where group `key` ends, once its producer finished it whole: what bounds its reach
	/// once superseded (see [`group::Producer::finish_at`]).
	pub(in crate::model::track) fn own_end(&self, key: u64) -> Option<Timestamp> {
		self.presented(self.data.lookup.get(&key)?.end()?)
	}

	/// The lowest known timestamp above `key`. Groups never overlap and frames never
	/// decrease, so take the first stamped group and its first known frame, even on a tail.
	pub(in crate::model::track) fn successor(
		&self,
		key: u64,
		servable: &Servable,
		waiter: Option<&kio::Waiter>,
	) -> Option<(u64, Timestamp)> {
		self.timescale()?;
		let from = key.checked_add(1)?;
		if servable.end.is_some_and(|end| end <= from) {
			return None;
		}
		let hi = servable.end.map_or(Bound::Unbounded, Bound::Excluded);
		let stamps = self.data.stamps.read().unwrap_or_else(PoisonError::into_inner);
		for (&at, &stamp) in stamps.range((Bound::Included(from), hi)) {
			// A departed stamp stands whatever a fetched copy at its key does.
			if stamp.from == StampFrom::Held
				&& let Some(slot) = self.data.lookup.get(&at)
				&& (!slot.bounds()
					|| waiter.is_some_and(|w| slot.group.poll_aborted(w).is_ready() && !slot.group.is_released()))
			{
				continue;
			}
			return Some((at, self.presented(stamp.at)?));
		}
		None
	}

	/// The group after `key` that starts its wall clock: like [`Self::successor`], but
	/// counting a group before its first frame. Its header arrived, so a relay ages the group
	/// before it as the origin does, even if its first frame never comes.
	pub(in crate::model::track) fn arrival(&self, key: u64, servable: &Servable) -> Option<&Slot> {
		self.find_servable(servable, key.checked_add(1)?, false, |slot| {
			slot.succeeds().then_some(slot)
		})
	}

	/// Where `key`'s immediate successor in `servable` sits and when it arrived here: the
	/// [`Self::arrival`] the cache holds, or a group it let go of below that one.
	pub(in crate::model::track) fn arrived_above(
		&self,
		key: u64,
		servable: &Servable,
	) -> Option<(u64, crate::clock::Instant)> {
		let arrival = self.arrival(key, servable);
		match self.departed_above(key, servable, arrival.map(|slot| slot.group.start)) {
			Some((gone, record)) => Some((gone, record.arrived)),
			None => arrival.map(|slot| (slot.group.start, slot.arrived)),
		}
	}

	/// The slot `select` picks, with `waiter` parked on its abort.
	///
	/// An abort only closes the group, never touching the track, so one that failed before
	/// registering re-selects, or the replacement would go unwatched. One that only freed its
	/// cache still bounds the group before it, so it stays selected once the mirror `select`
	/// reads says so.
	pub(in crate::model::track) fn watch_abort<'a>(
		&'a self,
		waiter: &kio::Waiter,
		select: impl Fn(&'a Self) -> Option<&'a Slot>,
	) -> Option<&'a Slot> {
		loop {
			match select(self) {
				Some(slot) if slot.group.poll_aborted(waiter).is_ready() && !slot.group.is_released() => continue,
				slot => return slot,
			}
		}
	}

	/// Whether `key`'s successor arrived a full `budget` ago.
	///
	/// The wall-clock twin of [`Self::reach`], re-read the same way rather than latched:
	/// a group that lands between the two restarts the clock, and an aborted successor
	/// hands it to the next one. The clock is read only once there is a successor,
	/// so judging the newest group, the common case, costs no clock read.
	pub(in crate::model::track) fn superseded<'a>(&'a self, budget: Duration, above: &mut Walk<'a>) -> bool {
		above.arrived().is_some_and(|arrived| self.aged(arrived, budget))
	}

	/// Whether a full `budget` passed since a successor arrived.
	pub(in crate::model::track) fn aged(&self, arrived: crate::clock::Instant, budget: Duration) -> bool {
		let now = self.cache.pool().now_wall();
		now >= arrived && now.saturating_duration_since(arrived) >= budget
	}

	/// When a group was superseded, given `arrival`, its cached successor in `servable`: when
	/// `arrival` arrived, or when the successor `superseded` recorded did, unless a group landed
	/// between them since. The record outlives the successor's eviction: otherwise an evicted
	/// successor restarts the clock at whichever newer group the cache still holds, which a
	/// budget past the cache window never reaches. A recorded successor that failed hands the
	/// clock on, as a re-read does, whether or not the cache has reclaimed it yet.
	pub(in crate::model::track) fn superseded_at(
		&self,
		arrival: Option<&Slot>,
		servable: &Servable,
		superseded: Option<&Superseded>,
	) -> Option<crate::clock::Instant> {
		let Some(superseded) = superseded else {
			return arrival.map(|slot| slot.arrived);
		};
		let mut last = superseded.0.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(recorded) = &*last
			&& !recorded.fate.failed()
			&& servable.contains(recorded.key)
			&& arrival.is_none_or(|slot| slot.group.start > recorded.key)
		{
			return Some(recorded.arrived);
		}
		*last = arrival.map(|slot| Successor {
			key: slot.group.start,
			arrived: slot.arrived,
			fate: slot.group.fate(),
		});
		arrival.map(|slot| slot.arrived)
	}

	/// Whether the group at `key` has drifted further behind `edge` than `budget`
	/// tolerates, so a subscriber should skip it rather than hand it over.
	///
	/// Presentation time measures a group by how far it could still *reach*, not by how far
	/// behind it started. Being behind is survivable: priority transmits newer groups
	/// first, so a backlog bursts at whatever rate is left over and closes the gap faster
	/// than the live edge advances. What is not survivable is having nothing left worth
	/// delivering, so a group is abandoned only once everything it could still present
	/// falls outside the budget.
	///
	/// A whole group's end bounds its reach. For a hole or any other group the
	/// lowest known timestamp above it does (see [`Self::reach`]). A successor also
	/// starts the wall clock, even if it never presents a frame. Neither clock ages
	/// the newest group.
	///
	/// The bound is exclusive, so the comparison is `>=` rather than `>`: the freshest frame
	/// a group could still hold sits just *below* its reach, so an age equal to the budget
	/// already puts every frame in it strictly past the budget. That also makes a zero
	/// budget fall out for free instead of needing a special case.
	///
	/// A group below [`Self::cache_floor`] is stale whether or not the cache still holds
	/// it: an eviction between selecting it and this verdict must not hand it out.
	///
	/// A group past the track's max age is stale too, judged as [`Self::aged_past`] does.
	///
	/// `budget` is the reader's own, not clamped to the max age: the clamp happens here, since
	/// afterwards an unlimited reader, which the floor never binds, looks like a finite one.
	pub(in crate::model::track) fn is_stale(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		self.stale(key, edge, budget).is_some()
	}

	/// [`Self::is_stale`], saying why: the cache's floor, then the max age, whose verdict no wider
	/// budget overturns.
	pub(in crate::model::track) fn stale(&self, key: u64, edge: &Edge, budget: Duration) -> Option<Stale> {
		if key < self.cache_floor(budget) {
			return Some(Stale::Floor);
		}
		if !self.data.lookup.contains_key(&key) {
			return None;
		}
		if self.aged_past(key, edge) {
			return Some(Stale::MaxAge);
		}
		self.drifted(key, edge, clamp_max_delay(budget, self.max_age_bound()))
			.then_some(Stale::Budget)
	}

	/// Why a read gives group `key` up instead of handing it out: as [`Self::stale`] says, but by
	/// the track's max age alone for a group it [keeps](Self::keeps).
	pub(in crate::model::track) fn gives_up(
		&self,
		key: u64,
		edge: &Edge,
		budget: Duration,
		joined: Option<u64>,
	) -> Option<Stale> {
		let stale = self.stale(key, edge, budget)?;
		if self.holds_below_floor(key, edge, budget, joined) {
			return None;
		}
		let kept = stale == Stale::Budget
			&& self.keeps(key, joined)
			&& !self.max_age_bound().is_some_and(|bound| self.drifted(key, edge, bound));
		(!kept).then_some(stale)
	}

	/// [`Self::gives_up`] for a group the reader is still owed and the cache let go of (see
	/// [`Self::lost_copy`]): judged by what lies above it, with nothing held to keep it for.
	pub(in crate::model::track) fn gives_up_lost(&self, key: u64, edge: &Edge, budget: Duration) -> Option<Stale> {
		if key < self.cache_floor(budget) {
			return Some(Stale::Floor);
		}
		if self.aged_past(key, edge) {
			return Some(Stale::MaxAge);
		}
		self.drifted(key, edge, clamp_max_delay(budget, self.max_age_bound()))
			.then_some(Stale::Budget)
	}

	/// Whether a complete held group below a resumed cache floor remains readable. A wire
	/// start can place a live join below another range's resume point even on a track with
	/// no max age. The reader's own budget still applies. Ranking shares this exception.
	fn holds_below_floor(&self, key: u64, edge: &Edge, budget: Duration, joined: Option<u64>) -> bool {
		key < self.cache_floor(budget)
			&& (self.max_age_bound().is_some() || self.data.upstream.anchors == Anchors::Wire)
			&& joined.is_none_or(|joined| key >= joined)
			&& !self.drifted(key, edge, clamp_max_delay(budget, self.max_age_bound()))
			&& !self.aged_past(key, edge)
			&& self
				.data
				.lookup
				.get(&key)
				.is_some_and(|slot| slot.holds_whole() && !self.lapsed(key))
	}

	/// Whether ranked delivery should skip group `key`. Live-join retention applies when a
	/// subscriber hands out a group, while ranking still skips groups that drift past its budget.
	pub(in crate::model::track) fn is_stale_for_rank(
		&self,
		key: u64,
		edge: &Edge,
		budget: Duration,
		joined: Option<u64>,
	) -> bool {
		self.stale(key, edge, budget)
			.is_some_and(|stale| !(stale == Stale::Floor && self.holds_below_floor(key, edge, budget, joined)))
	}

	/// Whether a reader whose live joins started at `joined` keeps group `key` however far it
	/// fell behind: it has something to read, and the reader's budget bounds only a wait.
	pub(in crate::model::track) fn keeps(&self, key: u64, joined: Option<u64>) -> bool {
		joined.is_some_and(|joined| key >= joined)
			&& self.data.lookup.get(&key).is_some_and(|slot| slot.group.is_readable())
	}

	/// The lowest group held that `budget` leaves fresh with every one above it up to the live
	/// edge `from`: where a live join made there starts, which an older group landing later was
	/// already behind. Walked down from the edge, so it costs only the groups the join reads.
	///
	/// A group whose successor has no frame yet is judged by where that one's key says it
	/// starts, since no frame above says so.
	pub(in crate::model::track) fn joined_at(&self, from: u64, servable: &Servable, budget: &Budget) -> u64 {
		let edge = self.drift_edge(&servable.below(from.checked_add(1)));
		let live = self.presented(from);
		let mut above = from;
		for (&key, _) in self.walked(..from).rev() {
			let budget = budget.at(key);
			let behind = (live.zip(self.presented(above)))
				.and_then(|(live, above)| Duration::try_from(live.checked_sub(above).ok()?).ok())
				.is_some_and(|age| age >= budget);
			if behind || self.is_stale(key, &edge, budget) {
				break;
			}
			above = key;
		}
		above
	}

	/// Whether group `key` is past the track's max age against the whole track, where the
	/// reader's cap stops short of it: its own budget only ever judges below its cap, but the max
	/// age is the publisher's, and holds whatever follows the cap, so the reader never gets a
	/// group a fetch of it refuses as old. Below the cap, the reader's budget, never wider than
	/// the max age, already judges what this would.
	pub(in crate::model::track) fn aged_past(&self, key: u64, edge: &Edge) -> bool {
		let Some(bound) = self.max_age_past(&edge.servable) else {
			return false;
		};
		let all = Edge {
			presentation: WholeEdge(std::sync::OnceLock::from(
				*edge.whole.0.get_or_init(|| self.live_edge(&Servable::ALL)),
			)),
			whole: WholeEdge::default(),
			servable: Servable::ALL,
		};
		self.drifted(key, &all, bound)
	}

	/// The track's max age, when `servable` stops short of the whole track, so that judging
	/// against the rest of it may convict more; see [`Self::aged_past`].
	pub(in crate::model::track) fn max_age_past(&self, servable: &Servable) -> Option<Duration> {
		servable.end.and_then(|_| self.max_age_bound())
	}

	/// Whether `budget` gave up group `key`, whose head a fill still owes, parking `waiter` on
	/// what may give it up later: a group landing above it, or the clock alone, which no fill
	/// answering or track change marks. Judged whether or not the cache still holds the
	/// headless copy: an evicted one goes stale all the same. `budget` is the reader's own, as
	/// [`Self::is_stale`] takes it.
	pub(in crate::model::track) fn poll_head_stale(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		waiter: &kio::Waiter,
	) -> Option<Stale> {
		// Parked first, so a group landing above while this judges wakes it.
		let _ = self.cache.wakes().watch_landing(key, waiter);
		if key < self.cache_floor(budget) {
			return Some(Stale::Floor);
		}
		let budget = clamp_max_delay(budget, self.max_age_bound());
		self.poll_stale(key, servable, budget, None, waiter)
	}

	/// Where a live join placed at `placed` starts for a reader within `budget`, as its
	/// publisher reports it: past the groups held there and after that the budget expired, as
	/// delivery starts at the first group it serves.
	///
	/// A copy whose upstream still says where its groups are reports the placement as it is: the
	/// groups owed from there may not have arrived yet. One from before lite-07 starts no lower
	/// than where its upstream said its feed starts, that wire's answer for the whole
	/// subscription, unless it asked under a max age, below which more may be held, as below a
	/// lite-07 feed, which may start at the latest group.
	/// It skips a stale group only once every key below it is given up for the reader, since a
	/// group still on its way there may be fresh, and so does a publisher whose handlers serve
	/// the history its cache lacks.
	pub(in crate::model::track) fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		if self.awaits_oldest() {
			return placed;
		}
		let clamped = clamp_max_delay(budget, self.max_age_bound());
		let edge = self.drift_edge(&Servable::ALL);
		let received = self.data.upstream.anchors.received();
		let owed = received || self.fills_fetches();
		let answered = matches!(self.data.upstream.edge, EdgeSource::Answer { .. });
		let mut from = match self.data.upstream.start {
			FeedStart::Declared(start)
			| FeedStart::Resolved {
				start, limited: false, ..
			} if received && !answered => placed.max(start),
			_ => placed,
		};
		for (&key, _) in self.walked(from..) {
			if owed && !self.given_up_for(from..key, clamped) {
				break;
			}
			if !self.is_stale(key, &edge, budget) {
				return key;
			}
			from = key.saturating_add(1);
		}
		from
	}

	/// The first group held from `placed` up that `budget` leaves fresh, past every one stale:
	/// where a join reading only what this copy holds now starts. Unlike [`Self::join_start`],
	/// a key this copy has not accounted for does not stop it, since a group arriving there
	/// later is not yet owed.
	///
	/// A copy whose upstream still says where its groups are keeps the placement, as
	/// [`Self::join_start`] does. `cap` is the reader's exclusive end, the
	/// edge its drift is judged against.
	pub(in crate::model::track) fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		if self.awaits_oldest() {
			return placed;
		}
		let edge = self.drift_edge(&Servable::ALL.below(cap));
		let mut from = placed;
		for (&key, _) in self.walked(placed..cap.unwrap_or(u64::MAX).max(placed)) {
			if !self.is_stale(key, &edge, budget) {
				return key;
			}
			from = key.saturating_add(1);
		}
		from
	}

	/// Where a live join reaching back to the oldest group held starts: past the groups the cache
	/// let go of below it, which it would only report as gone, or at 0 while a lower one may
	/// still arrive or a handler, a received copy's session included, serves the history the
	/// cache lacks.
	pub(in crate::model::track) fn past_departures(&self) -> u64 {
		if self.data.fills.read().has_handlers() {
			return 0;
		}
		let first = self.walked(..).next().map(|(&key, _)| key);
		first
			.filter(|first| self.data.eviction.departed.range(..first).next().is_some())
			.unwrap_or(0)
	}

	/// The first drop of `run` this track holds that settles a reader asking `asked` and
	/// judging against `judged`, with why; see [`settled`] and [`Self::named_settled`].
	pub(in crate::model::track) fn next_settled_drop(
		&self,
		run: ops::Range<u64>,
		asked: &Budget,
		judged: Option<Servable>,
	) -> Option<(ops::Range<u64>, Hole)> {
		let budget = asked.clone().clamped(self.max_age_bound());
		self.data.drops.map.overlapping(&run).find_map(|(held, hole)| {
			let part = held.start.max(run.start)..held.end.min(run.end);
			let part = settled(&budget, judged, part, hole).into_iter().next()?;
			Some(self.named_settled(asked, part, hole))
		})
	}

	/// [`named_settled`] under this track's bounds.
	pub(in crate::model::track) fn named_settled(
		&self,
		asked: &Budget,
		run: ops::Range<u64>,
		hole: &Hole,
	) -> (ops::Range<u64>, Hole) {
		named_settled(asked, self.max_age_bound(), self.stale_naming_bound(), run, hole)
	}

	/// The lowest key a reader asking `budget` judges. A finite subscription cannot admit a
	/// cache whose reach its resumed feed cannot bound. Unlimited history still owes it, until
	/// a group there is past the track's max age, and one-shot fetches judge their own budget.
	///
	/// `budget` is what the reader asked for: clamped to the max age, every one is finite.
	pub(in crate::model::track) fn cache_floor(&self, budget: Duration) -> u64 {
		self.data
			.upstream
			.live_floor
			.filter(|_| budget != Duration::MAX)
			.unwrap_or(0)
	}

	/// Whether group `key`, cached or not, has a successor a full `budget` behind
	/// the edge, or one that arrived a full `budget` ago.
	pub(in crate::model::track) fn drifted(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		let mut above = Walk::new(self, &edge.servable);
		above.key = key;
		self.drifted_by(key, edge, budget, true, &mut above)
	}

	/// [`Self::drifted`], with what lies above `key` found by `above`, so a walk over many keys
	/// finds each group above them once. Without `own`, judged as a key the track does not hold,
	/// so its own end bounds nothing.
	pub(in crate::model::track) fn drifted_by<'a>(
		&'a self,
		key: u64,
		edge: &Edge,
		budget: Duration,
		own: bool,
		above: &mut Walk<'a>,
	) -> bool {
		if self.superseded(budget, above) {
			return true;
		}
		self.live_above(key, edge)
			.is_some_and(|live| live.behind(self.reach(key, own, &edge.servable), budget))
	}

	/// Whether every key in `keys` that `delivered` lacks has [`Self::drifted`] past `budget`,
	/// as its own successor judges it.
	///
	/// Keys between two groups that bound them, which the track caches or let go of, share a
	/// successor, so a verdict: it judges the newest key of each gap and the key just below each
	/// such group, as one the track does not hold, never key by key. A group the track holds
	/// without an end of its own is judged exactly so. One with an explicit end is judged by it
	/// too, since its successor's leading frames may start presenting before that end.
	///
	/// A group landing late restarts the wall clock below it even if it has no frames.
	pub(in crate::model::track) fn drifted_through(
		&self,
		keys: ops::Range<u64>,
		delivered: &Delivered,
		edge: &Edge,
		budget: Duration,
	) -> bool {
		// Common case: at most one gap in `keys` with no cached or departed groups inside that gap.
		let mut gaps = delivered.gaps(keys.clone());
		let Some(first) = gaps.next() else {
			return true;
		};
		if gaps.next().is_none()
			&& self.data.lookup.range(first.start..first.end).next().is_none()
			&& self
				.data
				.eviction
				.departed
				.range(first.start + 1..first.end)
				.next()
				.is_none()
		{
			let mut above = Walk::new(self, &edge.servable);
			above.key = first.end - 1;
			return self.drifted_by(first.end - 1, edge, budget, false, &mut above);
		}
		// Each key, and whether its own end counts.
		let mut judged: Vec<(u64, bool)> = delivered.gaps(keys.clone()).map(|gap| (gap.end - 1, false)).collect();
		for (&key, slot) in self.data.lookup.range(keys.start..=keys.end) {
			if key > keys.start && slot.succeeds() {
				judged.push((key - 1, false));
			}
			if key < keys.end && slot.end().is_some() {
				judged.push((key, true));
			}
		}
		judged.extend((self.data.eviction.departed.range(keys.start + 1..=keys.end)).map(|(&key, _)| (key - 1, false)));
		judged.retain(|(key, _)| !delivered.contains(*key));
		judged.sort_unstable();
		judged.dedup();
		let mut above = Walk::new(self, &edge.servable);
		judged.into_iter().all(|(key, own)| {
			above.key = key;
			self.drifted_by(key, edge, budget, own, &mut above)
		})
	}

	/// The edge that could convict group `key`: above it, and still [standing](Self::stands). It was resolved under an earlier lock,
	/// and failing safe (delivering) is right, since the next poll resolves a fresh edge.
	pub(in crate::model::track) fn live_above(&self, key: u64, edge: &Edge) -> Option<PresentationEdge> {
		edge.presentation(self)
			.filter(|live| live.key > key && self.stands(*live))
	}

	/// [`Self::drifted`] within `servable`, parking `waiter` on exactly what else can move the
	/// verdict: the successor's first frame or abort, the edge's abort, the edge crossing
	/// the media deadline, and the wall clock crossing the successor's arrival plus
	/// `budget`. Parking on every track change instead wakes each of N parked reads per append.
	///
	/// The caller parks on a group landing above `key` first, in the way that fits
	/// whether this track holds it. A reader holding the group passes its `superseded`, so
	/// the wall clock outlives the successor's eviction; see [`Self::superseded_at`].
	pub(in crate::model::track) fn poll_drifted(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> bool {
		self.poll_stale(key, servable, budget, superseded, waiter).is_some()
	}

	/// [`Self::poll_drifted`], saying why: the max age first, as [`Self::stale`] judges it.
	pub(in crate::model::track) fn poll_stale(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> Option<Stale> {
		let wall = |at| self.cache.watch_wall(at, waiter);
		// Past the track's max age against the whole track, as [`Self::aged_past`] judges it.
		// Parked on the whole track's successor and edge, which a landing above `key` the
		// caller parks on reaches too.
		if let Some(bound) = self.max_age_past(servable)
			&& self.poll_drifted_wall(key, &Servable::ALL, bound, None, waiter, wall)
		{
			return Some(Stale::MaxAge);
		}
		self.poll_drifted_wall(key, servable, budget, superseded, waiter, wall)
			.then_some(Stale::Budget)
	}

	/// Judge drift with the caller collecting the wall deadline. A scan over fills needs
	/// only its earliest deadline: once it fires the scan judges every outstanding fill anew.
	pub(in crate::model::track) fn poll_drifted_wall(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
		wall: impl FnOnce(crate::clock::Instant),
	) -> bool {
		let drifting = self.poll_drift(key, servable, budget, superseded, waiter, |reach, budget| {
			self.cache.wakes().watch_deadline(reach, budget, waiter)
		});
		if let Some(at) = drifting.wall {
			wall(at);
		}
		drifting.drifted
	}

	/// [`Self::poll_drifted_wall`], handing the media deadline to `media` instead of parking
	/// `waiter` on it, before the edge is resolved: a caller judging many keys parks only on the
	/// earliest, and resolves the edge again after, so a write crossing it is seen either way.
	pub(in crate::model::track) fn poll_drift(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
		media: impl FnOnce(Timestamp, Duration),
	) -> Drifting {
		// Unbounded until a group lands above. Registered before judging, so a racing abort
		// is observed or wakes us, and armed for whichever successor this pass selected, so
		// re-selecting re-arms it.
		let arrival = self.watch_abort(waiter, |state| state.arrival(key, servable));
		let bound = arrival.map(|slot| slot.group.start);
		let gone = self.departed_above(key, servable, bound);
		// Every search below starts above `key` and stops at the first match, so the verdict
		// reads no key past the arrival and the successor. Without an arrival, a group landing
		// anywhere above can bound it.
		let mut drifting = Drifting {
			drifted: false,
			wall: None,
			read: bound,
			reach: None,
			own_end: false,
		};
		// Nothing landed above, so the wall clock has yet to start. An edge upstream only reported
		// may still convict the group by media time.
		let arrived = gone
			.map(|(_, gone)| gone.arrived)
			.or_else(|| self.superseded_at(arrival, servable, superseded));
		if let Some(arrived) = arrived {
			// A blocked publisher can keep polling an expired cap while earlier groups
			// are fresh. Rearming a past deadline would wake it on every pool pass.
			if self.aged(arrived, budget) {
				drifting.drifted = true;
				return drifting;
			}
			drifting.wall = arrived.checked_add(budget);
		}
		// A scale-less track ages by arrival alone.
		if self.timescale().is_none() {
			return drifting;
		}
		let mut own_end = self.own_end(key);
		// An edge only reported can convict the group by its own end with nothing landing above to
		// wake for, so park on the group for one.
		if own_end.is_none()
			&& self.reported_edge(servable).is_some_and(|edge| edge.key > key)
			&& let Some(slot) = self.data.lookup.get(&key)
			&& slot.group.poll_closed(waiter).is_ready()
		{
			own_end = self.own_end(key);
		}
		let reach = match own_end {
			Some(end) => {
				drifting.own_end = true;
				end
			}
			None => {
				let above = self.successor(key, servable, Some(waiter));
				drifting.reach = above.map(|(at, _)| at);
				// Without an arrival, a group landing anywhere above starts the wall clock.
				if arrived.is_some() {
					drifting.read = drifting.reach;
				}
				let Some((_, stamp)) = above else {
					return drifting;
				};
				stamp
			}
		};
		// Before the edge is resolved, so a write crossing the deadline is either seen here
		// or wakes the caller.
		media(reach, budget);
		drifting.drifted = loop {
			let edge = self.drift_edge(servable);
			// The edge's abort presents nothing and never touches the track, yet hands the
			// edge to a lower group that may already sit past the deadline. Watch it, and
			// re-resolve if it already landed. Terminates: an aborted group is never the
			// edge again, so each pass resolves a lower one.
			if let Some(live) = edge.presentation(self)
				&& matches!(live.from, EdgeFrom::Held(_))
				&& let Some(slot) = self.data.lookup.get(&live.key)
				&& slot.group.poll_aborted(waiter).is_ready()
			{
				continue;
			}
			// The wall clock above used the successor this reader remembers. After eviction,
			// judging it again against the cache could expire the group before its armed deadline.
			break self
				.live_above(key, &edge)
				.is_some_and(|live| live.behind(Some(reach), budget));
		};
		drifting
	}
	/// Expire groups idle past the pool's wall-clock LRU window, never the latest.
	///
	/// The window is the pool's [`expiry`](cache::Pool::expiry), not the track's
	/// [`max_age`](Info::max_age): max age only bounds how long a superseded group stays
	/// fresh and frees nothing, while this is the cache's own guard against unread content pinning RAM, shared by every
	/// track in the pool.
	///
	/// One bounded, rotating scan over the eviction order, which holds every cached
	/// group except the protected latest. The cursor persists in the cache account, so
	/// entries beyond one scan window can't be starved by fresh (recently read,
	/// fetched, or written) entries in front of them: every position is revisited
	/// within a few writes. Expiry throughput is therefore EVICT_SCAN groups per write; the
	/// byte budget reclaims the remainder under memory pressure, and the pool's sweep
	/// ([`Self::expiry_scan_drain`]) covers a track that stopped writing entirely.
	pub(in crate::model) fn evict_expired(&mut self) {
		let scan = self.expiry_scan();
		self.evict_expired_scan(scan);
	}

	/// Describe the next bounded expiry scan without mutating observable track state.
	pub(in crate::model) fn expiry_scan(&self) -> ExpiryScan {
		ExpiryScan {
			start: self.cache.next_expiry_scan(EVICT_SCAN),
			width: EVICT_SCAN,
			now: self.cache.pool().now(),
			max_ticks: self.cache.pool().expiry_ticks(),
			gc: false,
		}
	}

	/// Scan every cached candidate so undated accesses and old entries cannot hide
	/// behind fresh entries at the front of the eviction order.
	pub(in crate::model) fn expiry_scan_drain(&self) -> ExpiryScan {
		ExpiryScan {
			start: 0,
			width: self.data.eviction.order.len(),
			now: self.cache.pool().now(),
			max_ticks: self.cache.pool().expiry_ticks(),
			gc: true,
		}
	}

	#[cfg(test)]
	pub(in crate::model) fn date_cache_accesses(&self, now: u64) {
		let c = &self.data;
		for slot in c.lookup.values() {
			slot.group.cache_accessed_tick(Some(now));
		}
	}

	/// Whether an expiry scan would change observable track state.
	///
	/// Mirrors [`Self::evict_expired_scan`]'s walk exactly, stop rule included: a memo
	/// that scanned further would report work the scan itself will not do.
	pub(in crate::model) fn expiry_mutation_due(&self, scan: ExpiryScan) -> bool {
		let c = &self.data;
		let len = c.eviction.order.len();
		if len > 0 {
			let start = scan.start % len;
			let mut retained = 0;
			for step in 0..len.min(scan.width) {
				let (key, stamp) = c.eviction.order[(start + step) % len];
				let Some(slot) = c.lookup.get(&key) else {
					continue;
				};
				if slot.stamp != stamp {
					continue;
				}
				if slot.is_aborted() || (!self.spares(key) && slot.is_expired(&scan)) {
					return true;
				}
				retained += 1;
				if !scan.gc && retained >= EVICT_SCAN {
					break;
				}
			}
		}

		self.drops_expired(scan.now)
			|| c.arrival
				.front()
				.is_some_and(|entry| !self.is_current(entry.key, entry.stamp))
			|| c.eviction
				.order
				.front()
				.is_some_and(|(key, stamp)| !self.is_current(*key, *stamp))
			|| c.eviction.order.len() > 2 * c.lookup.len() + EVICT_SLACK
			|| c.arrival.len() > 2 * c.lookup.len() + EVICT_SLACK
	}

	/// Expire an ended track's idle groups, whose closed channel refuses the write
	/// [`Self::evict_expired_scan`] takes: abort the groups in place, releasing their
	/// frames, leaving entries that every read path skips.
	pub(in crate::model) fn expire_closed(&self, scan: ExpiryScan) {
		let c = &self.data;
		for (key, stamp) in &c.eviction.order {
			let Some(slot) = c.lookup.get(key) else {
				continue;
			};
			if slot.stamp != *stamp || slot.is_aborted() || !slot.is_expired(&scan) {
				continue;
			}
			slot.abort(group::Abort::Evicted);
		}
	}

	/// Apply a scan previously selected by [`Self::expiry_scan`] or
	/// [`Self::expiry_scan_drain`].
	pub(in crate::model) fn evict_expired_scan(&mut self, scan: ExpiryScan) {
		let len = self.data.eviction.order.len();
		if len > 0 {
			let start = scan.start % len;
			let mut retained = 0;
			for step in 0..len.min(scan.width) {
				let (key, stamp) = self.data.eviction.order[(start + step) % len];
				let Some(slot) = self.data.lookup.get(&key) else {
					continue;
				};
				if slot.stamp != stamp {
					// A historical hint; the live entry is elsewhere in the queue.
					continue;
				}
				// Already aborted: the frames are gone, reclaim the slot so a
				// later fetch can serve the key again.
				if slot.is_aborted() {
					self.reclaim_aborted(key);
					continue;
				}
				if self.spares(key) || !slot.is_expired(&scan) {
					// Writes keep their scan bounded. Cleanup visits the entire
					// queue to date pending accesses and find idle entries behind them.
					retained += 1;
					if !scan.gc && retained >= EVICT_SCAN {
						break;
					}
					continue;
				}
				// Idle expiry says nothing about freshness. Readers can still request a flight.
				self.evict_group(key, group::Abort::Evicted);
			}
		}

		self.expire_drops(scan.now);

		// Trim dead leading arrival entries. An entry is dead once its slot is gone or
		// re-stamped by a newer incarnation.
		while let Some(entry) = self.data.arrival.front() {
			if self.is_current(entry.key, entry.stamp) {
				break;
			}
			self.data.arrival.pop_front();
		}
		self.compact_arrival();

		// Drop dead leading eviction entries so scans stay over live candidates.
		while let Some((key, stamp)) = self.data.eviction.order.front() {
			if self.data.lookup.get(key).is_some_and(|slot| slot.stamp == *stamp) {
				break;
			}
			self.data.eviction.order.pop_front();
		}

		// Dead entries behind a live front can linger; rebuild once they clearly
		// outnumber the live slots.
		let c = &mut self.data;
		if c.eviction.order.len() > 2 * c.lookup.len() + EVICT_SLACK {
			let lookup = &c.lookup;
			c.eviction
				.order
				.retain(|(key, stamp)| lookup.get(key).is_some_and(|slot| slot.stamp == *stamp));
		}
	}

	/// Drop the dead arrival entries once they clearly outnumber the cached groups, wherever
	/// they sit: behind a protected live edge, none ever reaches the front. A rebuild drops
	/// more entries than it keeps, each pushed once, so it costs a constant per push.
	pub(in crate::model::track) fn compact_arrival(&mut self) {
		let c = &mut self.data;
		if c.arrival.len() > 2 * c.lookup.len() + EVICT_SLACK {
			let lookup = &c.lookup;
			c.arrival
				.retain(|entry| lookup.get(&entry.key).is_some_and(|slot| slot.stamp == entry.stamp));
		}
	}

	/// The arrival entries at or after position `at`.
	pub(in crate::model::track) fn arrivals_from(&self, at: usize) -> vec_deque::Iter<'_, Arrived> {
		let start = self.data.arrival.partition_point(|entry| entry.at < at);
		self.data.arrival.range(start..)
	}

	/// Whether `(key, stamp)` names the currently cached incarnation.
	pub(in crate::model::track) fn is_current(&self, key: u64, stamp: u32) -> bool {
		self.data.lookup.get(&key).is_some_and(|slot| slot.stamp == stamp)
	}

	/// Whether `key` is the live edge, which eviction and expiry never take
	/// while a producer remains.
	pub(in crate::model::track) fn protects(&self, key: u64) -> bool {
		!self.outcome.is_released() && Some(key) == self.data.latest_group
	}

	/// Whether eviction, shedding, and expiry pass over group `key`: the live edge, or a group
	/// a fill holds for a reader that has yet to take it.
	pub(in crate::model::track) fn spares(&self, key: u64) -> bool {
		self.protects(key) || self.fill_held(key)
	}

	/// Whether a fill holds group `key` for a reader that still wants it next, and the pool's
	/// holds fit its capacity beside the pins. A reader taking it, moving on, or leaving
	/// updates the fill at once, and the hold here only once its handler looks again, so what
	/// nobody wants next is never spared meanwhile. Past the capacity, a held group is evicted
	/// like any other, so holds never keep the pool past it.
	pub(in crate::model::track) fn fill_held(&self, key: u64) -> bool {
		let holders = self.data.fill_holds.holders(key);
		!holders.is_empty() && self.cache.pool().holds_fit() && {
			let fills = self.data.fills.read();
			holders.iter().any(|id| fills.holds_for(*id, key))
		}
	}

	/// Pin or unpin the groups whose hold changed.
	pub(in crate::model::track) fn pin_held(&self, flips: Vec<held::Flip>) {
		for (key, held) in flips {
			if let Some(slot) = self.data.lookup.get(&key) {
				for group in slot.copies() {
					group.cache_mark(cache::Mark::Held, held);
				}
			}
		}
	}

	/// Fill `id` holds the group at `accepted` and awaits `awaiting` from now on; see
	/// [`held::Holds::set`].
	pub(in crate::model) fn hold_fill(
		&mut self,
		id: u64,
		accepted: Option<u64>,
		awaiting: Option<(ops::Range<u64>, Order)>,
	) {
		let flips = self.data.fill_holds.set(id, accepted, awaiting);
		self.pin_held(flips);
	}

	/// Fill `id` holds nothing any more.
	pub(in crate::model) fn release_fill(&mut self, id: u64) {
		let flips = self.data.fill_holds.release(id);
		self.pin_held(flips);
	}

	/// Mark every copy of the group at `key` with `mark`, or stop, if it is still that
	/// incarnation.
	pub(super) fn mark_kept(&self, (key, stamp): kept::Key, mark: cache::Mark, on: bool) {
		if let Some(slot) = self.data.lookup.get(&key).filter(|slot| slot.stamp == stamp) {
			for group in slot.copies() {
				group.cache_mark(mark, on);
			}
		}
	}

	/// Whether pressure passes over group `key` at incarnation `stamp`: a consumer pins it, or
	/// the track's floor keeps it while the floor is spared.
	pub(super) fn kept(&self, key: u64, stamp: u32) -> bool {
		self.data.pins.pinned((key, stamp)) || (self.data.floor.contains((key, stamp)) && self.cache.floor_kept())
	}

	/// How long the cache retains the track's groups: the pool's idle window (or
	/// [`cache::DEFAULT_EXPIRY`] when it has none), clamped by the track's max age if set. What
	/// a floor may span.
	fn retention(&self) -> Duration {
		let expiry = self.cache.pool().expiry().unwrap_or(cache::DEFAULT_EXPIRY);
		self.info
			.as_ref()
			.and_then(|info| info.max_age)
			.map_or(expiry, |max_age| max_age.min(expiry))
	}

	/// Pin the groups in `groups` cached now, within the pool's pin budget, until
	/// [`Self::unpin`]. Returns the pin's id, or `None` when the budget cannot fit the groups
	/// no pin holds yet.
	pub(in crate::model::track) fn pin(&mut self, groups: (ops::Bound<u64>, ops::Bound<u64>)) -> Option<u64> {
		let pool = self.cache.pool().clone();
		let c = &self.data;
		// An inverted range names no group, where `BTreeMap::range` would panic.
		let inverted = match groups {
			(ops::Bound::Excluded(start), ops::Bound::Excluded(end)) => start >= end,
			(
				ops::Bound::Included(start) | ops::Bound::Excluded(start),
				ops::Bound::Included(end) | ops::Bound::Excluded(end),
			) => start > end,
			_ => false,
		};
		let keys: Vec<kept::Key> = match inverted {
			true => Vec::new(),
			false => c
				.lookup
				.range(groups)
				.filter(|(_, slot)| !slot.is_aborted())
				.map(|(key, slot)| (*key, slot.stamp))
				.collect(),
		};
		let size = keys
			.iter()
			.filter(|key| !c.pins.pinned(**key))
			.filter_map(|(key, _)| c.lookup.get(key))
			.map(Slot::cache_size)
			.fold(0u64, u64::saturating_add);
		if !pool.reserve_pins(size) {
			return None;
		}
		let (id, fresh) = self.data.pins.add(keys);
		for key in fresh {
			self.mark_kept(key, cache::Mark::Pinned, true);
		}
		pool.unreserve_pins(size);
		Some(id)
	}

	/// Drop pin `id`; a no-op once the track ended.
	pub(in crate::model) fn unpin(&mut self, id: u64) {
		let c = &mut self.data;
		for key in c.pins.remove(id) {
			self.mark_kept(key, cache::Mark::Pinned, false);
		}
	}

	/// The live edge moved past group `demoted`: admit it to the floor if the track keeps one
	/// and its session's budget fits it, then drop the floor's oldest groups once the ones after
	/// them span the floor alone. The floor is the pool's for a local track, clamped by the
	/// retention.
	pub(super) fn floor_moved(&mut self, demoted: u64) {
		let floor = self.cache.floor().min(self.retention());
		if floor.is_zero() {
			// A retention cut to zero (a new max age) leaves nothing for the floor to span.
			self.release_floor();
			return;
		}
		let c = &self.data;
		let Some(latest) = c.latest_group.and_then(|key| c.lookup.get(&key)) else {
			return;
		};
		let latest = latest.arrived;
		if let Some(slot) = c.lookup.get(&demoted).filter(|slot| slot.visible && !slot.is_aborted()) {
			let key = (demoted, slot.stamp);
			if self.cache.floor_admit(slot.cache_size(), c.floor.listed) {
				let c = &mut self.data;
				c.floor.listed = true;
				c.floor.push(key);
				self.mark_kept(key, cache::Mark::Floor, true);
			}
		}
		while let Some((oldest, next)) = self.data.floor.oldest() {
			let current = self.is_current(oldest.0, oldest.1);
			let c = &self.data;
			// Where the group after the oldest starts: the next kept, or the live edge.
			let after = next
				.and_then(|(key, stamp)| c.lookup.get(&key).filter(|slot| slot.stamp == stamp))
				.map_or(latest, |slot| slot.arrived);
			if current && latest.duration_since(after) < floor {
				break;
			}
			self.data.floor.pop_oldest();
			self.mark_kept(oldest, cache::Mark::Floor, false);
		}
	}

	/// Give up the floor's protection, leaving its groups to eviction: the session is past its
	/// budget, and floors go before any live edge.
	pub(in crate::model) fn release_floor(&mut self) {
		let c = &mut self.data;
		for key in c.floor.take() {
			self.mark_kept(key, cache::Mark::Floor, false);
		}
	}

	/// How many groups the floor keeps.
	#[cfg(test)]
	pub(in crate::model::track) fn floor_len(&self) -> usize {
		self.data.floor.len()
	}
}
