use super::*;
use std::collections::btree_map::Entry;

impl TrackState {
	/// The copy serving the cached group `key`, if the cache holds it.
	pub(in crate::model) fn cached_handle(&self, key: u64) -> Option<group::Handle> {
		self.data.lookup.get(&key).map(|slot| slot.serving().clone())
	}

	/// What this copy owes of `frames` of group `key`, registering `waiter` for the group's next
	/// commit; see [`Consumer::debts`].
	pub(in crate::model::track) fn debt(
		&self,
		key: u64,
		frames: ops::RangeInclusive<u64>,
		waiter: &kio::Waiter,
	) -> Debt {
		let (from, last) = frames.into_inner();
		// Whether the group ended is read before its frames, so a commit racing this is never
		// taken for a group given up without it.
		let group = self.cached_handle(key).map(|group| {
			let over = group.is_aborted() || group.is_finished();
			(over, group.watch_held(waiter))
		});
		// Judged before the drops: a group given up after it delivered still delivered.
		let delivered = group.as_ref().is_some_and(|(_, held)| {
			let first = held.start.max(from);
			first <= last && held.end > first
		});
		Debt {
			lacking: self.lacking(key, from, group.map(|(over, held)| (!over).then_some(held.end)), waiter),
			delivered,
		}
	}

	/// The first frame at or past `from` of group `key` still owed, with how far the cached
	/// `group` got while it is still arriving, registering `waiter` for a fetch that owes it.
	fn lacking(&self, key: u64, from: u64, group: Option<Option<u64>>, waiter: &kio::Waiter) -> Option<u64> {
		let c = &self.data;
		if c.drops.map.contains_key(&key) {
			return None;
		}
		match group {
			// Still arriving, even below the start: an older subscription's group a reader drains.
			Some(arriving) => arriving.map(|committed| from.max(committed)),
			// Below the start, or past what its subscription feeds or may once its ranges are
			// placed, only a fetch still waiting on it is owed.
			None if c.upstream.start.key().is_some_and(|start| key < start)
				|| !(c.upstream.fed.covers(key) || c.upstream.unplaced.contains(&key)) =>
			{
				let mut awaited = false;
				let _ = self.data.fills.poll(waiter, |fills| {
					awaited = fills.awaits(key);
					Poll::Pending
				});
				awaited.then_some(from)
			}
			// Arrived and since let go, or a gap the live feed gave up on.
			None if self.data.production.arrivals.covers(key..key.saturating_add(1)) => None,
			None => Some(from),
		}
	}

	/// The head lent for group `key`, taken; see [`Consumer::lend_head`].
	pub(in crate::model::track) fn take_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.data
			.copies
			.lent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take(key)
	}

	/// The head lent for group `key`, left for an arrival that can adopt it.
	pub(in crate::model::track) fn peek_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.data
			.copies
			.lent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.peek(key)
	}

	/// The loan standing for group `key`, whose head its pool may have reclaimed.
	pub(in crate::model::track) fn loan(&self, key: u64) -> Option<Arc<group::Handoff>> {
		let lent = self.data.copies.lent.lock().unwrap_or_else(PoisonError::into_inner);
		lent.loans.get(&key).cloned()
	}

	/// Whether [`Self::lend`] would use a head of `extent` for group `key`: a cached copy adopts
	/// it, or none holds the group from its first frame and it is worth holding for one that
	/// arrives later.
	pub(in crate::model::track) fn borrows(&self, key: u64, extent: &group::Extent) -> bool {
		let c = &self.data;
		let adopts = (c.lookup.get(&key)).is_some_and(|slot| slot.copies().any(|copy| copy.adopts(extent)));
		adopts
			|| (self.covering_group(key, 0).is_none()
				&& (c.copies.lent.lock().unwrap_or_else(PoisonError::into_inner)).wants(key, extent, &self.cache))
	}

	/// Hold `head` for group `key` until it arrives, or return the copies of it already
	/// cached, to adopt it with this state's lock released; see [`Consumer::lend_head`].
	pub(in crate::model::track) fn lend(&self, key: u64, head: &Arc<group::Head>) -> Vec<group::Handle> {
		let c = &self.data;
		// Under the caller's read guard, so the group cannot arrive before the loan is held.
		// Held even when copies are cached: one arriving to displace them once the guard is
		// released, before they adopt the head, takes the loan as it lands.
		(c.copies.lent.lock().unwrap_or_else(PoisonError::into_inner)).lend(key, head, &self.cache);
		(c.lookup.get(&key)).map_or_else(Vec::new, |slot| slot.copies().cloned().collect())
	}

	/// Drop the loan for `key` once a cached copy holds that group from its first frame:
	/// nothing displaces that copy, so the loan has nothing left to complete.
	pub(in crate::model::track) fn settle_loan(&self, key: u64) {
		if self.covering_group(key, 0).is_some() {
			self.take_lent(key);
		}
	}
	/// Record that this track's own publisher produced `key`, live or as a fill answered, so
	/// skipping what a handle left unclaimed never takes it, cached or not.
	pub(in crate::model) fn record_produced(&mut self, key: u64) {
		if let Some(end) = key.checked_add(1) {
			self.record_settled(key..end);
		}
	}

	/// Record that this track's own publisher produced or dropped `groups`, so a later append
	/// or released handle never skips them, even once the cache forgets the drop.
	pub(in crate::model::track) fn record_settled(&mut self, groups: ops::Range<u64>) {
		if self.data.upstream.anchors.received() {
			return;
		}
		let start = self
			.data
			.production
			.appended
			.map_or(groups.start, |appended| groups.start.max(appended));
		if start < groups.end {
			self.data.production.produced.insert(start..groups.end);
		}
	}

	/// Fold every gap in the arrivals a subscription's grace stopped waiting for: the grace
	/// the session's tail uses, from the max delay the track's subscribers ask for.
	pub(in crate::model::track) fn fold_arrivals(&mut self, now: crate::clock::Instant) {
		// Only a gap folds, so an in-order feed never reads the subscriptions. While idle no
		// feed delivers, so no gap is late until the next one answers.
		if self.data.production.arrivals.has_gaps() && !matches!(self.data.upstream.feed, Feed::Idle { .. }) {
			let grace = self.arrival_grace();
			self.data.production.arrivals.set_grace(grace);
			self.data.production.arrivals.expire(now);
		}
		// Only once something was lost, so an in-order feed still never reads the subscriptions.
		if !self.data.eviction.lost.is_empty() {
			let grace = self.arrival_grace();
			self.data.eviction.lost.expire(now, grace);
			self.bill_lost();
		}
		self.bill_arrivals();
	}
	/// How long a missing live group is waited for, from the max delay the track's
	/// subscribers ask for, bounded by the max age, or [`ledger::GRACE`] when neither bounds
	/// it, so every hole on a wire that never names a start is given up in finite time: for as
	/// long as it takes on a local track or a copy whose wire names every start. The one timer
	/// the tail, the arrivals, and a reader's misses all wait by.
	pub(in crate::model) fn arrival_grace(&self) -> Duration {
		if self.data.upstream.proven || !self.data.upstream.anchors.received() {
			return Duration::MAX;
		}
		let max_delay = clamp_max_delay(self.subscriptions.lock().max_delay(), self.max_age_bound());
		ledger::grace(max_delay)
	}
	/// Create the shared state for a track under `broadcast`, along with the cache
	/// account it and its groups charge into.
	///
	/// The account holds a [`kio::Weak`] back to this state: a group must be able to
	/// settle the track's eviction debt as it writes, but the track owns its cached
	/// groups, so anything stronger would make the pair immortal.
	pub(in crate::model::track) fn spawn(broadcast: Arc<broadcast::Info>, meta: bool) -> kio::Producer<Self> {
		let cache = cache::Track::unregistered(
			broadcast.pool.clone(),
			broadcast.frames.clone(),
			broadcast.edges.clone(),
		);
		let state = kio::Producer::new(SendCell::new(State {
			#[cfg(debug_assertions)]
			reuse: Default::default(),
			meta,
			broadcast,
			cache,
			info: None,
			publication: Default::default(),
			outcome: Default::default(),
			subscriptions: Default::default(),
			data: CacheState::default(),
		}));
		let mut new = state.write().ok().expect("a new track is open");
		new.cache.attach(state.downgrade());
		let cache = new.cache.clone();
		new.data.fills.lock().share_refill(cache.refill());
		new.data.drops.bill = cache.extra();
		new.data.production.arrivals_bill = cache.extra();
		new.data.eviction.lost_bill = cache.extra();
		new.subscriptions.lock().account = Some(cache);
		drop(new);
		state
	}

	/// A new group of this track, charged to its cache and metered as ingress: a metadata
	/// copy's holds each frame's header alone. A `live` group, one the publisher sends
	/// rather than one answering a fill, samples the track's timeline too: a subscription
	/// may deliver history as well, which the timeline tells apart as its frames complete.
	/// Made under the track lock, so a [`group::Fresh`] until the track holds it.
	pub(in crate::model::track) fn new_group(&self, info: group::Info, track: Info, live: bool) -> group::Fresh {
		#[cfg(debug_assertions)]
		if let Some(check) = self.reuse.get() {
			check.group(info.start);
		}
		let group = match self.meta {
			true => group::Producer::new_meta(info, track, self.cache.clone()),
			false => group::Producer::new(info, track, self.cache.clone()),
		};
		let mut group = group.with_meter(self.data.ingress.meter());
		if live {
			group.live(self.data.ingest.timing().clone());
		}
		group::Fresh::new(group)
	}

	/// Record a written key. It raises the largest too, so a later group below it never
	/// changes it, even one below a reached end.
	///
	/// `answers` when it is a group subscribers receive, which answers a pending refresh.
	///
	/// The demand wakes it owes wait in [`Self::deferred`] for the caller to fire once its guard
	/// is released.
	pub(in crate::model::track) fn advance(&mut self, key: u64, answers: bool) {
		let kept = self.kept_drops();
		self.data.max_key = Some(self.data.max_key.map_or(key, |max| max.max(key)));
		self.rearm_drops(kept..u64::MAX);
		self.trim_drops(None);
		self.cache.advance_largest(Position::group(key));
		let wakes = self.subscriptions.lock().wrote(key, answers);
		self.data
			.deferred
			.extend(wakes.into_iter().filter(|wakes| !wakes.is_empty()));
	}

	/// Take the wakes [`Self::advance`] deferred, to fire once the state guard is released.
	pub(in crate::model) fn deferred(&mut self) -> Deferred {
		Deferred(std::mem::take(&mut self.data.deferred))
	}

	/// One past every key this track holds, or 0 on an empty track: where the live edge
	/// stands against the end. No key exceeds the reserved `u64::MAX`, so it never overflows.
	pub(in crate::model::track) fn next_key(&self) -> u64 {
		self.data.max_key.map_or(0, |max| max + 1)
	}

	/// The copy of the feed's `key` that still answers from `frame_start`, if any.
	///
	/// A dead (aborted or evicted) copy holds nothing, and neither does one that starts
	/// above `frame_start`: it cannot answer a request from there. A fetched backfill never
	/// holds the key against the feed: subscribers read only the feed's groups. Nor does one
	/// that lapsed, which the feed sending it again proves fresh.
	pub(in crate::model::track) fn holding_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.data.lookup.get(&key).filter(|slot| slot.visible && !slot.lapsed)?;
		self.covering_group(key, frame_start)
	}

	/// Insert a freshly-created group into the cache.
	///
	/// Updates the live edge, demoting the previous latest into the eviction order;
	/// the current latest is never enqueued, which is what protects it from
	/// eviction. Published groups reach arrival-order subscribers. A fetched backfill
	/// is served by key only. A group counts as content only once [`Self::reveal`]
	/// reports its first frame or finish.
	fn insert_group(&mut self, group: &group::Handle, placement: Placement) {
		let visible = placement != Placement::Backfill;
		if visible {
			self.mark_lapsed(group.start);
		}
		self.latch_settled();
		let key = group.start;
		self.data.eviction.lost.cached(key);
		if visible {
			self.data.contents.remove(key);
		}
		group.register_content(&self.data.contents);
		self.data.next_stamp = self.data.next_stamp.wrapping_add(1);
		let stamp = self.data.next_stamp;

		// The live edge is tracked separately from `max_key`, which can run past
		// any cached group: demotion must still fire when the next group lands beyond it.
		let mut demoted = None;
		if self.data.latest_group.is_none_or(|latest| key >= latest) {
			// Demote the previous latest: it joins the eviction order (and the
			// pool's access average) like any other cached group.
			if let Some(latest) = self.data.latest_group
				&& key > latest
				&& let Some(prev) = self.data.lookup.get(&latest)
			{
				let prev_stamp = prev.stamp;
				prev.cache_demote();
				self.data.eviction.order.push_back((latest, prev_stamp));
				demoted = Some(latest);
			}
			self.data.latest_group = Some(key);
		}
		if visible {
			if let Feed::Live { first, .. } = &mut self.data.upstream.feed {
				first.get_or_insert(key);
			}
			if self.data.upstream.bounded_feed_seen {
				let observed = self.data.upstream.bounded_feed_latest;
				let bounded_end = self.data.upstream.bounded_feed_end;
				if bounded_end.is_some_and(|end| key < end) {
					self.data.upstream.bounded_feed_latest = Some(observed.map_or(key, |latest| latest.max(key)));
				} else if self.declared().is_none()
					&& self.data.upstream.fed.feeds_from(key)
					&& observed.is_some_and(|latest| key > latest)
				{
					self.data.upstream.bounded_feed_seen = false;
					self.data.upstream.bounded_feed_latest = None;
					self.data.upstream.bounded_feed_end = None;
				}
			}
			if self.data.newest_produced.is_some_and(|newest| key <= newest) {
				self.cache.group_loosened(key);
				self.cache.record_change(key);
			}
			self.data.newest_produced = self.data.newest_produced.max(Some(key));
		}
		if self.protects(key) {
			// Billed to the session as its newest live edge, which pays for it if the
			// session holds too many.
			group.cache_promote();
			self.cache.edge_moved();
		} else {
			group.cache_demote();
			self.data.eviction.order.push_back((key, stamp));
		}

		self.advance(key, visible);
		if !visible {
			self.data.fetched += 1;
		}
		// A publisher may re-create a group it cut. A whole backfill also answers an
		// unscoped drop, but leaves a budgeted verdict accounting for the live feed.
		if let Some(hole) = self.data.drops.map.get(&key)
			&& (visible || (hole.stale_budget().is_none() && group.covers(group::Bounds::default())))
			&& let Some(end) = key.checked_add(1)
		{
			self.change_drops(key..end, None);
		}
		let now = self.cache.pool().now_wall();
		if visible {
			self.data.production.arrivals.arrive(key, now);
			// The append advances its production floor past this key under the same
			// lock, so only an independently published group needs a run entry.
			if placement == Placement::Publish {
				self.record_produced(key);
			}
			// A feed still delivering keeps the gap above its last arrival open.
			self.refresh_tail(now);
			self.fold_arrivals(now);
		}
		self.data.cached += 1;
		let cached = self.data.cached;
		let replaced = self.data.lookup.insert(
			key,
			Slot {
				group: group.clone(),
				stamp,
				cached,
				visible,
				arrived: now,
				lapsed: false,
				#[cfg(feature = "_archive")]
				expires: None,
				#[cfg(feature = "_archive")]
				stored: None,
				head: None,
			},
		);
		// A fetched copy never moves the live feed's newest group, so nothing else tells a
		// reader judging its own end, or the visible copy it replaced, that it landed.
		if !visible {
			if replaced.as_ref().is_some_and(|slot| slot.visible) {
				self.cache.group_loosened(key);
			}
			self.cache.record_change(key);
		}
		let start = group.timestamp().map(|at| Stamp {
			at: at.value(),
			from: self.stamp_from(key, at, visible),
		});
		let stamps = self.data.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
		// A fetched copy leaves the live departure at its key intact.
		if visible || stamps.get(&key).is_some_and(|stamp| stamp.from == StampFrom::Held) {
			stamps.remove(&key);
		}
		if let Some(start) = start {
			stamps.entry(key).or_insert(start);
		}
		match visible {
			true => {
				// Held again, so it is no longer gone.
				self.data.eviction.departed.remove(&key);
				self.data.visible.insert(key)
			}
			false => self.data.visible.remove(&key),
		};
		// A fill holds the group from the moment it lands: the pool's next write may evict
		// anything else before the fill's reader gets to it.
		if let Some(replaced) = &replaced {
			for copy in replaced.copies() {
				for mark in cache::Mark::ALL {
					copy.cache_mark(mark, false);
				}
			}
		}
		let flips = self.data.fill_holds.land(key);
		self.pin_held(flips);
		if self.data.fill_holds.holds(key) {
			group.cache_mark(cache::Mark::Held, true);
		}
		if let Some(demoted) = demoted {
			self.floor_moved(demoted);
		}
		if replaced.is_some() {
			self.cache.spans().remove(key);
		}
		self.cache.wakes().arrived(key..=key);
		if visible {
			// Readers and group demand reach it at once. Its arrival starts the wall clock of
			// the reads it succeeds, but it counts as content only once it starts.
			let at = self.data.next_arrival;
			self.data.arrival.push_back(Arrived { at, key, stamp });
			self.data.next_arrival += 1;
			self.compact_arrival();
			// Publishes the landing to reads judging expiry without the track lock, then
			// checks for one parked. Reveal only holds a read lock and cannot use the shortcut.
			if self.cache.wakes().land(key) {
				self.wake_landed(key);
			}
		}
	}

	/// What the start `at` of the group cached at `key` lasts as long as. A fetched copy's key
	/// proves it on a time-keyed track, where a sequence number says nothing of it.
	fn stamp_from(&self, key: u64, at: Timestamp, visible: bool) -> StampFrom {
		match !visible && !self.data.upstream.starts_at_keys && at.value() == key {
			true => StampFrom::Fetched,
			false => StampFrom::Held,
		}
	}

	fn answered_released(&self, from: u64) -> bool {
		self.drop_recorded(&(from..from.saturating_add(1))) || self.skipped(from)
	}

	/// Count `group` as content now that its first frame opened or it finished, if it
	/// still holds its slot: wake the reads it succeeds. Returns whether an answer or the
	/// edge waits on it, which the caller shows with [`Self::shown`] under the write lock.
	///
	/// Takes the read lock so a group starting wakes only the reads it can move, not every
	/// reader parked on the track.
	pub(in crate::model) fn reveal(&self, group: &group::Handle) -> bool {
		let key = group.start;
		match self.data.lookup.get(&key) {
			Some(slot) if slot.group.is_clone(group) && !slot.group.is_aborted() => {}
			_ => return false,
		}
		let visible = self.data.visible.contains(&key);
		// A multi-range reader may skip the nearer group that limits wake_landed.
		let mut stamps = self.data.stamps.write().unwrap_or_else(PoisonError::into_inner);
		let stamp = group.timestamp();
		if let Some(at) = stamp {
			// A live departure at the key still bounds readers after a fetched copy goes.
			let from = self.stamp_from(key, at, visible);
			// Adopting a head moves a held start, and may prove a fetched copy's; a departed one's stands.
			match stamps.entry(key) {
				Entry::Occupied(entry) if entry.get().from != StampFrom::Held => {}
				Entry::Occupied(mut entry) => *entry.get_mut() = Stamp { at: at.value(), from },
				Entry::Vacant(entry) => {
					entry.insert(Stamp { at: at.value(), from });
				}
			}
		}
		drop(stamps);
		if stamp.is_some() {
			self.cache.record_change(key);
		}
		if !visible && stamp.is_none() {
			return false;
		}
		self.wake_landed(key);
		if !visible {
			return false;
		}
		matches!(self.data.upstream.feed, Feed::Answered { from }
			if key >= from
				|| (key <= from
					&& self.answered_released(from)
					&& self.data.lookup.get(&key).is_some_and(Slot::holds_whole)))
			|| matches!(
				self.data.upstream.edge,
				EdgeSource::FirstGroup { shown: false } | EdgeSource::Archive { shown: false }
			)
	}

	/// Wake the reads a group landing at `key` succeeds.
	pub(in crate::model::track) fn wake_landed(&self, key: u64) {
		// A first timestamp may tighten reach across any number of empty groups.
		// A header or empty finish changes only the immediate arrival clock.
		let stamped = self.timescale().is_some()
			&& self
				.data
				.lookup
				.get(&key)
				.is_some_and(|slot| slot.group.timestamp().is_some());
		let below = self
			.live(..key)
			.rev()
			.find(|(_, slot)| slot.is_shown() && (!stamped || slot.group.timestamp().is_some()))
			.map(|(below, _)| *below);
		self.cache.wakes().landed(below, key);
	}

	/// Content at `key` became readable: an answer waiting on it now shows, and so does the
	/// edge of a copy that learns it from its first group.
	pub(in crate::model) fn shown(&mut self, key: u64) {
		if let EdgeSource::FirstGroup { shown } | EdgeSource::Archive { shown } = &mut self.data.upstream.edge {
			*shown = true;
		}
		if let Feed::Answered { from } = self.data.upstream.feed
			&& (key >= from
				|| self
					.data
					.lookup
					.range(..=from)
					.rev()
					.any(|(_, slot)| self.answered_released(from) && slot.holds_whole()))
		{
			self.go_live(Some(from));
		}
	}

	/// Admit a freshly-created group: settle eviction debt first (so the newcomer
	/// can never be a victim of the very write that created it), insert it, then
	/// expire idle groups.
	pub(in crate::model::track) fn commit_group(&mut self, group: &group::Handle, placement: Placement) {
		self.charge_debt();
		self.insert_group(group, placement);
		self.evict_expired();
	}
	/// Reclaim group `key` at once, which its producer gave up for now: a reader owed it
	/// misses it now rather than once a scan reclaims it, and a reader that judged it
	/// cached would otherwise pass over it unread. A copy held on it may still take the
	/// group, so it stays until the last [`Hold`] goes.
	pub(in crate::model) fn abandon_group(producer: &kio::Producer<Self>, key: u64) {
		if let Ok(mut state) = Self::modify(producer) {
			state.reclaim_abandoned(key);
			// A copy hold can keep a failed slot in lookup after its stamp stops counting.
			if state.data.lookup.get(&key).is_some_and(|slot| !slot.bounds()) && state.remove_stamp(key) {
				state.cache.record_change(key);
			}
		}
	}

	/// [`Self::reclaim_aborted`] for slot `key` if its copy was given up for now and no copy
	/// held on it may still take the group.
	pub(in crate::model::track) fn reclaim_abandoned(&mut self, key: u64) {
		if !self.data.copies.holds.contains_key(&key) && self.data.lookup.get(&key).is_some_and(Slot::is_abandoned) {
			self.reclaim_aborted(key);
		}
	}

	/// Give up `copy` of group `key`, whose stream this side's transport evicted, returning
	/// whether the track cached it there. With no other copy left serving the key, the group is
	/// lost to the cache as when the pool's debt evicts it, so a reader yet to take it asks for
	/// it again or is told it was given up, rather than reading past it.
	pub(in crate::model) fn evict_received(producer: &kio::Producer<Self>, key: u64, copy: &group::Handle) -> bool {
		let Ok(mut state) = Self::modify(producer) else {
			return false;
		};
		let Some(slot) = (state.data.lookup.get(&key)).filter(|slot| slot.copies().any(|held| held.is_copy(copy)))
		else {
			return false;
		};
		// As `Slot::serving` judges: a back-cut copy holds only part of the group.
		let served = (slot.copies()).any(|held| !held.is_copy(copy) && !held.is_aborted() && !held.back_cut());
		match served {
			// Another copy still serves the key, so nothing is lost.
			true => {
				let _ = copy.close_aborted(group::Abort::Evicted);
			}
			false => state.evict_for_debt(key),
		}
		true
	}

	/// Record the group at `key` skipped for good, superseding any copy of it that did not
	/// finish whole; see [`group::Producer::skip`].
	pub(in crate::model) fn skip_group(producer: &kio::Producer<Self>, key: u64) {
		if let Some(end) = key.checked_add(1) {
			Writer(producer, None).skip_received(key..end);
		}
	}
	pub(in crate::model::track) fn content_for_copy(&self, key: u64) -> Result<Option<Arc<group::Content>>> {
		if let Some(content) = self.data.contents.get(key) {
			return Ok(Some(content));
		}
		if let Some(slot) = self.data.lookup.get(&key) {
			for copy in slot.copies() {
				if let Some(content) = copy.activate_content()? {
					return Ok(Some(content));
				}
			}
		}
		Ok(None)
	}

	/// Insert a group a [`FillGroups`] answered, setting the track's [`Info`]
	/// if it isn't accepted yet. The group's timescale comes from that info, so a
	/// fetch can serve an as-yet-unaccepted track (e.g. a relay with no live
	/// subscription). The group lands in the cache so a waiting
	/// [`Fetching`] resolves via [`Self::poll_fetch`]. `None` when a copy already covers it.
	pub(in crate::model) fn insert_group_request(
		&mut self,
		key: u64,
		frames: group::Bounds,
		info: Option<Info>,
	) -> Result<Option<group::Producer>> {
		if let Some(err) = self.outcome.aborted() {
			return Err(err.clone());
		}
		if let Some(fin) = self.limit_key()
			&& key >= fin
		{
			return Err(Error::Closed);
		}
		// Never produced, so no fill holds it either.
		if self.refuse_skipped(key) {
			return Err(Error::Skipped);
		}

		// Adopt the supplied info only if the track hasn't been accepted yet. Groups
		// created here charge the same account as any other, so backfill written
		// before the track is accepted settles its debt like the rest. Without one, the
		// provisional info claims no publisher max age, not an authored track's zero: the
		// publisher's real bound is unknown until its metadata arrives.
		if self.info.is_none() {
			self.install(info);
		}
		let info = self.info.clone().unwrap();

		if self.covering_range(key, frames).is_some() {
			return Ok(None);
		}
		let content = self.content_for_copy(key)?;

		// A copy cut short at the back never displaces a fetched one that reaches the end,
		// which whole-group readers still take. The fill hands it to its own fetch instead.
		let kept = frames.end.is_some()
			&& self.data.lookup.get(&key).is_some_and(|slot| match slot.is_live() {
				true => slot
					.head
					.as_deref()
					.is_some_and(|head| !head.is_aborted() && !head.back_cut()),
				false => slot.serves_end(),
			});
		if !kept && !self.data.lookup.get(&key).is_some_and(Slot::is_live) {
			self.displace(key);
		}

		let mut group = self.new_group(group::Info { start: key }, info, false);
		group.mark_filled(Duration::MAX);
		if let Some(content) = content {
			group.handle().share_content(content);
		}
		group.handle().register_content(&self.data.contents);
		// Start where the request did before the group is visible: a fetch looking it up
		// in between would otherwise see it begin at 0 and get a reader that later skips
		// the head it asked for.
		group.bound(frames)?;
		self.cap(&group.handle())?;
		// A backfill exists because someone is fetching it right now: stamp that
		// access so the eviction walk can't kill it before the fetch resolves.
		group.handle().cache_refresh();

		// Settled first, like `commit_group`, which may evict the live slot itself.
		self.charge_debt();
		let protected = self.protects(key);
		// What a consumer pin or the floor keeps of the slot's incarnation, which the new head
		// inherits from the one it replaces.
		let c = &self.data;
		let kept_marks = c.lookup.get(&key).map(|slot| {
			let incarnation = (key, slot.stamp);
			[
				(cache::Mark::Pinned, c.pins.pinned(incarnation)),
				(cache::Mark::Floor, c.floor.contains(incarnation)),
			]
		});
		match self.data.lookup.get_mut(&key).filter(|slot| slot.is_live()) {
			_ if kept => self.detach(&group.handle()),
			Some(slot) => {
				// Joins the slot's standing: demoted already unless it is the live edge.
				match protected {
					true => group.handle().cache_promote(),
					false => group.handle().cache_demote(),
				}
				let head = slot.head.replace(Box::new(group.handle()));
				self.cache.group_loosened(key);
				self.cache.record_change(key);
				if let Some(head) = head {
					head.cache_leave_edge();
					// Detached, nothing would clear its marks later.
					for mark in cache::Mark::ALL {
						head.cache_mark(mark, false);
					}
					self.detach(&head);
				}
				if self.data.fill_holds.holds(key) {
					group.handle().cache_mark(cache::Mark::Held, true);
				}
				for (mark, on) in kept_marks.into_iter().flatten() {
					if on {
						group.handle().cache_mark(mark, true);
					}
				}
				// A head holding frame 0 gives a group received past it a start.
				self.data.fetched += 1;
			}
			// Below the live edge, history: invisible to arrival-order subscribers, served by
			// key to whoever misses it. A whole group past every one the live publisher
			// produced is the live feed, which a subscription delivers like any group it
			// produces. A received copy's feed is its upstream's subscription, which delivers
			// the group itself, and a track nobody accepted has no live feed yet.
			None => {
				let live = !self.data.upstream.anchors.received()
					&& self.minted()
					&& self.data.upstream.feed.is_live()
					&& frames.start == 0
					&& frames.end.is_none()
					&& self.data.newest_produced.is_none_or(|newest| key > newest);
				let placement = if live {
					// A whole fill promoted to the feed advances viewer lag, but is still
					// a fetch for ingress timing.
					group.live(Default::default());
					Placement::Publish
				} else {
					Placement::Backfill
				};
				self.insert_group(&group.handle(), placement)
			}
		}
		self.evict_expired();
		Ok(Some(group.publish()))
	}
	/// Store a flight a [`FillGroups`] answered: a copy of group `key` of its own, from the
	/// frame its riders start at, which the cache never serves in place of its cached copy.
	pub(in crate::model) fn insert_flight(
		&mut self,
		key: u64,
		frames: group::Bounds,
		info: Option<Info>,
	) -> Result<group::Producer> {
		if let Some(err) = self.outcome.aborted() {
			return Err(err.clone());
		}
		if self.info.is_none() {
			self.install(info);
		}
		let info = self.info.clone().unwrap();
		let mut group = self.new_group(group::Info { start: key }, info.clone(), false);
		group.mark_filled(Duration::MAX);
		// A compressed flight inflates from frame 0 with a decoder of its own, so it keeps
		// its own content rather than the cached copy's, whose inflated copy is further on.
		if !info.compressed() {
			if let Some(content) = self.content_for_copy(key)? {
				group.handle().share_content(content);
			}
			group.handle().register_content(&self.data.contents);
		}
		group.bound(frames)?;
		self.cap(&group.handle())?;
		self.charge_debt();
		self.detach(&group.handle());
		// Forget every flight gone since, so only flights still held are kept.
		self.data.copies.flights.retain(|_, flights| {
			flights.retain(|flight| flight.held().is_some());
			!flights.is_empty()
		});
		self.data
			.copies
			.flights
			.entry(key)
			.or_default()
			.push(group.handle().detach());
		Ok(group.flight())
	}

	/// Whether a reader owed a group the cache cannot hold for it is handed [`Self::lost_copy`]:
	/// the track's handlers serve a flight of part of a group. An aborted track recovers through
	/// another copy instead.
	pub(in crate::model) fn flies_lost(&self) -> bool {
		self.outcome.aborted().is_none() && self.info.is_some() && !self.meta && self.cache.reflyable()
	}

	/// Group `key`, which landed and which the cache let go before its reader took it, for that
	/// reader to take all the same. It holds nothing: reading it boards a flight from its first
	/// frame, as a reader whose copy is evicted under it does, so the group's frames reach the
	/// reader without the cache ever holding them for it. `None` unless [`Self::flies_lost`].
	pub(in crate::model) fn lost_copy(&self, key: u64) -> Option<group::Handle> {
		let info = self.info.as_ref().filter(|_| self.flies_lost())?;
		Some(group::Producer::evicted(
			group::Info { start: key },
			info.clone(),
			self.cache.clone(),
		))
	}

	/// The copy of its group `reader` rides at its frame, furthest along of those that admit
	/// it (see [`group::Handle::admits`]), and whether it is a flight rather than a cached
	/// copy. When `ahead`, only one further along than the copy it reads, which it hands
	/// over from.
	pub(in crate::model) fn ride(&self, reader: &group::Consumer, ahead: bool) -> Option<(group::Handle, bool)> {
		let key = reader.start;
		let cached = self
			.data
			.lookup
			.get(&key)
			.into_iter()
			.flat_map(Slot::copies)
			.map(|copy| (copy.clone(), false));
		let flights = self
			.data
			.copies
			.flights
			.get(&key)
			.into_iter()
			.flatten()
			.filter_map(|flight| Some((flight.held()?, true)));
		let past = ahead.then(|| reader.committed());
		cached
			.chain(flights)
			.filter(|(copy, _)| !ahead || !copy.is_read_by(reader))
			.map(|(copy, flight)| (copy.committed(), copy, flight))
			.filter(|(committed, copy, _)| past.is_none_or(|past| *committed > past) && copy.admits(reader))
			.max_by_key(|(committed, ..)| *committed)
			.map(|(_, copy, flight)| (copy, flight))
	}
}
