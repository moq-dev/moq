use super::consumer::Debt;
use super::*;
use crate::util::WindowSet;

/// How a new group enters the track's cache.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
	Append,
	Publish,
	Backfill,
}

/// Who gave a local track's verdict, which decides its freshness and what trimming spares.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
	Publisher,
	/// A history handler's answer to the fill spanning these keys, whose other answers
	/// trimming spares until its readers take them.
	Answer(&'a ops::Range<u64>),
	/// The span of a finished group evicted after arriving at this time.
	Eviction(crate::clock::Instant),
}

impl TrackState {
	/// The copy serving the cached group `key`, if the cache holds it.
	pub(in super::super) fn cached_handle(&self, key: u64) -> Option<group::Handle> {
		self.data.lookup.get(&key).map(|slot| slot.serving().clone())
	}

	/// What this copy owes of `frames` of group `key`, registering `waiter` for the group's next
	/// commit; see [`Consumer::debts`].
	pub(super) fn debt(&self, key: u64, frames: ops::RangeInclusive<u64>, waiter: &kio::Waiter) -> Debt {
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
			// Below the start, or past what its subscription feeds, only a fetch still waiting
			// on it is owed.
			None if self.data.upstream.start.key().is_some_and(|start| key < start)
				|| !self.data.upstream.fed.covers(key) =>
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
	pub(super) fn take_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.data
			.copies
			.lent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take(key)
	}

	/// The head lent for group `key`, left for an arrival that can adopt it.
	pub(super) fn peek_lent(&self, key: u64) -> Option<Arc<group::Head>> {
		self.data
			.copies
			.lent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.peek(key)
	}

	/// Whether [`Self::lend`] would use a head of `extent` for group `key`: a cached copy adopts
	/// it, or none holds the group from its first frame and it is worth holding for one that
	/// arrives later.
	pub(super) fn borrows(&self, key: u64, extent: &group::Extent) -> bool {
		let c = &self.data;
		let adopts = (c.lookup.get(&key)).is_some_and(|slot| slot.copies().any(|copy| copy.adopts(extent)));
		adopts
			|| (self.covering_group(key, 0).is_none()
				&& (c.copies.lent.lock().unwrap_or_else(PoisonError::into_inner)).wants(key, extent, &self.cache))
	}

	/// Hold `head` for group `key` until it arrives, or return the copies of it already
	/// cached, to adopt it with this state's lock released; see [`Consumer::lend_head`].
	pub(super) fn lend(&self, key: u64, head: &Arc<group::Head>) -> Vec<group::Handle> {
		let c = &self.data;
		// Under the caller's read guard, so the group cannot arrive before the loan is held.
		// Held even when copies are cached: one arriving to displace them once the guard is
		// released, before they adopt the head, takes the loan as it lands.
		(c.copies.lent.lock().unwrap_or_else(PoisonError::into_inner)).lend(key, head, &self.cache);
		(c.lookup.get(&key)).map_or_else(Vec::new, |slot| slot.copies().cloned().collect())
	}

	/// Drop the loan for `key` once a cached copy holds that group from its first frame:
	/// nothing displaces that copy, so the loan has nothing left to complete.
	pub(super) fn settle_loan(&self, key: u64) {
		if self.covering_group(key, 0).is_some() {
			self.take_lent(key);
		}
	}

	/// How many keys just below `key` the publisher declared it never produced: the skip
	/// run that ends at `key`, as a moq-transport Prior Group ID Gap names it.
	pub(super) fn skipped_below(&self, key: u64) -> u64 {
		let Some(below) = key.checked_sub(1) else {
			return 0;
		};
		let c = &self.data;
		match c.drops.map.get_key_value(&below) {
			Some((run, Hole::Skip)) => key - run.start,
			_ => 0,
		}
	}
}

impl TrackState {
	/// Stop serving fills once the last producer left, under the track's lock (then the fills'
	/// lock, as everywhere), so a reader the same change wakes finds no handler to wait on.
	pub(super) fn release_fills(&mut self) {
		self.data.fills.lock().release();
	}

	/// The upstream's answer to the live join `min` through `end`, recorded after join tick
	/// `since` under a budget at least as wide as the reader's `budget`, capped by the cache
	/// ceiling as the copy's own ask is.
	pub(super) fn join_answer(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<JoinAnswer> {
		// Judged as asked: the copy asks a join capped by its cache ceiling, so a reader wanting
		// more is still placed by an answer to that cap. Nothing wider is ever asked.
		let budget = clamp_max_delay(budget, self.demand_bound());
		(self.data.upstream.join_answers.lock()).newest(min, end, budget, since)
	}

	/// Whether only its upstream's answer places a reader's live join here: a lite-07 copy
	/// whose session may still ask, until its end is reached with its tail settled. A publisher
	/// may answer a range as late as the track's end, so an end alone leaves the join to its
	/// answer, and a read waits on it for exactly as long as it cannot end.
	pub(super) fn joins_answered(&self) -> bool {
		self.data.upstream.answers_joins
			&& match &self.outcome {
				Outcome::Open => true,
				Outcome::Ending(_) => !self.is_complete(),
				Outcome::Sealed(_) | Outcome::Dropped { .. } | Outcome::Aborted { .. } => false,
			}
	}

	/// A wire copy can place a time from a held span and publisher skips, or an upstream
	/// answer. A reader giving up a key says nothing about where a group started.
	pub(super) fn containing_received(&self, time: u64) -> Containing {
		let held = self.data.lookup.range(..=time).next_back();
		// An open group's End may yet land at or before the time, so only a frame past it, or
		// the group finishing, proves the group reaches it: an aborted copy may have lost its End.
		if let Some((&key, slot)) = held
			&& (key == time || slot.places(time))
			&& self.never_produced(Self::past_span(key, slot)..time.saturating_add(1))
		{
			return Containing::At(slot.reached(key, time));
		}
		if let Some(placed) = (self.data.upstream.time_starts.get(&time)).and_then(|reported| reported.containing(time))
		{
			return placed;
		}
		match held {
			None if self.never_produced(0..time.saturating_add(1)) => Containing::Before,
			_ => Containing::Unknown,
		}
	}

	/// The first key past the group held at `key` that its own End does not give up: its End
	/// once whole, even after the skip its GROUP_END recorded expired, else the next key.
	pub(super) fn past_span(key: u64, slot: &Slot) -> u64 {
		let next = key.saturating_add(1);
		slot.end().map_or(next, |end| end.max(next))
	}

	/// Whether the range asked from `time` had no group at or before it: the live feed brings
	/// it none of the range's groups there.
	pub(super) fn answered_empty(&self, time: u64) -> bool {
		(self.data.upstream.time_starts.get(&time))
			.is_some_and(|reported| reported.containing(time) == Some(Containing::Before))
	}

	/// Whether drops, for whatever reason, cover every key in `keys`. An empty run is covered.
	pub(super) fn dropped_cover(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty() || self.data.drops.cover(keys.start).is_some_and(|run| run.end >= keys.end)
	}

	/// Whether skips and final drops, never a stale one, cover every key in `keys`. An empty run
	/// is covered.
	pub(super) fn gone_cover(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty()
			|| self
				.data
				.drops
				.gone
				.get(&keys.start)
				.is_some_and(|run| run.end >= keys.end)
	}

	/// Whether every key in `keys` is given up for a reader within `budget`: skipped, dropped
	/// for good, or judged stale under at least that budget. Walks the drop runs only when a
	/// stale one lies in `keys`.
	pub(super) fn given_up_for(&self, keys: ops::Range<u64>, budget: Duration) -> bool {
		self.gone_cover(keys.clone())
			|| (self.dropped_cover(keys.clone())
				&& (self.data.drops.map.overlapping(&keys))
					.all(|(_, hole)| hole.stale_budget().is_none_or(|stale| budget <= stale)))
	}

	/// Whether fills answer `subscription`, an [exact bounded](Subscription::exact_bounded)
	/// read, so it needs no subscription upstream: it ends within the
	/// [history reached](Self::reached_end), or the track's own publisher serves fetches.
	pub(super) fn reached(&self, subscription: &Subscription) -> bool {
		subscription.exact_bounded()
			&& subscription.end().is_some_and(|end| {
				end > 0 && (self.fills_fetches() || self.reached_end().is_some_and(|reached| end <= reached))
			})
	}

	/// Whether this is a track's own publisher's copy with a fill handler, which answers a
	/// fetch's every miss, past its live edge too. A received copy's handler is its session,
	/// which only an accepted copy is known not to be, and a logical track caches nothing.
	pub(in super::super) fn fills_fetches(&self) -> bool {
		self.own_publisher() && self.data.fills.read().has_handlers()
	}

	/// Whether this is a track's own publisher's copy, which nothing feeds but its producer.
	pub(in super::super) fn own_publisher(&self) -> bool {
		!self.data.upstream.anchors.received() && self.minted()
	}

	/// How far this copy was written, rather than reported: its newest group, at the count of
	/// frames committed to it while held, which a teardown taking that group open keeps. See
	/// [`Consumer::written`].
	pub(super) fn written(&self) -> Option<Position> {
		let key = self.data.max_key?;
		let frames = (self.data.lookup.get(&key))
			.and_then(|slot| slot.copies().map(group::Handle::committed).max())
			.unwrap_or(0);
		Some(Position::new(key, frames as u64)).max(self.data.torn)
	}

	/// Where a range from `start`, below `end` when bounded, starts on this copy, the track's
	/// own publisher's, for a reader told of the keys it misses from `reach` (see
	/// [`Window`](super::super::subscription::Window)). The span of a group held whole below it holds no
	/// other group's start (see [`group::Producer::finish_at`]): a range inside it starts nowhere,
	/// and one reaching past it starts no earlier than its end.
	pub(super) fn source_start(&self, start: u64, reach: u64, end: Option<u64>) -> SourceStart {
		let spanned = self
			.data
			.lookup
			.range(..start)
			.next_back()
			.and_then(|(_, slot)| slot.end());
		if let (Some(end), Some(whole)) = (end, spanned)
			&& whole >= end
		{
			return SourceStart::Empty;
		}
		let floor = spanned.map_or(start, |whole| whole.max(start));
		// No group can contain this time. Naming an earlier key would promise one
		// there, though the cursor reports drops only from the requested time.
		if reach > floor && self.dropped_cover(0..reach.saturating_add(1)) {
			return SourceStart::Named(reach);
		}
		if self.fills_fetches() {
			return SourceStart::At {
				floor,
				first: Some(floor),
			};
		}
		let keys = (Bound::Included(floor), end.map_or(Bound::Unbounded, Bound::Excluded));
		let first = (self.data.lookup.range(keys))
			.find(|(_, slot)| slot.is_walked())
			.map(|(key, _)| *key);
		// The keys in range below the first group held, or below its end when a group was appended
		// past it: the ones a reader is told of.
		let until = match (first, end) {
			(Some(first), _) => first,
			(None, Some(end)) if self.data.max_key.is_some_and(|max| max >= end) => end,
			(None, _) => return SourceStart::At { floor, first },
		};
		// What a reader from `reach` is told below that group. A time start reaching back past
		// every group is told of every key from its time, whatever the source recorded there:
		// answered below its time, it would name a group as containing the time that a reader
		// then waits on, though none does. Otherwise, the first key that is not skipped: a drop,
		// or a key nothing accounts for. Skips coalesce, so the run holding the floor ends there.
		let from = reach.max(floor);
		if from >= until || self.data.upstream.start != FeedStart::Unknown {
			return SourceStart::At { floor, first };
		}
		let named = match from > floor {
			true => from,
			false => self.skip_end(from).unwrap_or(from),
		};
		match named < until {
			true => SourceStart::Named(named),
			false => SourceStart::At { floor, first },
		}
	}

	/// The end, exclusive, of the history this track reached: below the newest key it holds or
	/// its upstream reported, and that group too once it was held whole, even if the cache let
	/// it go since: a read that counted on fills for it may be what expired it. The newest group
	/// may still be growing, which only a feed delivers, and a key past it may yet be produced.
	pub(super) fn reached_end(&self) -> Option<u64> {
		let c = &self.data;
		let newest = (c.max_key)
			.max(c.newest_produced)
			.max(self.cache.largest().map(|largest| largest.group))
			.max(c.upstream.object_edge.map(|((group, _), _)| group))?;
		let whole = c.eviction.departed_whole == Some(newest) || self.whole_group(newest);
		Some(newest.saturating_add(whole.into()))
	}

	/// Whether the cache holds group `key` from its first frame through its end.
	fn whole_group(&self, key: u64) -> bool {
		(self.covering_group(key, 0)).is_some_and(|group| group.live_first_frame() == Some(0) && group.is_finished())
	}

	/// The upstream publisher's Largest Object, unless a frame or group received since its
	/// report outdates it, even one the cache has since evicted.
	pub(super) fn object_edge(&self) -> Option<(u64, u64)> {
		let (edge, mark) = self.data.upstream.object_edge?;
		self.cache
			.largest()
			.is_none_or(|largest| largest <= mark)
			.then_some(edge)
	}

	/// Ask for a group past every key written, judged by [`Info::refresh`]: a live join
	/// only when the newest group outweighs the ratio, and either request only once the
	/// newest group is at least the interval old. A request made sooner is deferred until
	/// then, and one made while a request is pending coalesces into it.
	///
	/// Takes the read guard to release it before locking the demand, so the two locks
	/// never nest.
	pub(crate) fn ask(state: kio::Ref<'_, TrackState>, ask: Ask) {
		let Some((at, subscriptions)) = Self::admit(state, ask) else {
			return;
		};
		tracing::debug!(target: "moq_net::cache::refresh", ?ask, "new group requested");
		let mut wakes = subscriptions.lock().refresh(at);
		wakes.wake();
	}

	/// [`Self::ask`] for a [`Subscriber::refresh`] caller, who waits for the request to be
	/// sent and withdraws it by dropping the [`Refreshing`].
	pub(super) fn request(state: &kio::ConsumerPassive<TrackState>) -> Refreshing {
		let Some((at, subscriptions)) = Self::admit(state.read(), Ask::Refresh) else {
			return Refreshing::done();
		};
		let (requested, mut wakes) = subscriptions.lock().request(at);
		wakes.wake();
		match requested {
			demand::Requested::Done => Refreshing::done(),
			demand::Requested::Waiting(epoch) => Refreshing::waiting(Ticket {
				state: state.clone(),
				subscriptions,
				epoch,
			}),
		}
	}

	/// When a request as `ask` takes effect, if the track's [`Refresh`] lets it ask at all.
	pub(super) fn admit(
		state: kio::Ref<'_, TrackState>,
		ask: Ask,
	) -> Option<(crate::clock::Instant, SubscriptionsLock)> {
		let refresh = state.info.as_ref().map(|info| info.refresh).filter(Refresh::enabled)?;
		let c = &state.data;
		let latest = c.latest_group?;
		let slot = c.lookup.get(&latest);
		let ratio = match ask {
			Ask::Join => refresh.ratio,
			// The interval alone judges a request on a track that declares one.
			Ask::Refresh => refresh.ratio.filter(|_| refresh.interval.is_none()),
			Ask::Shed => None,
		};
		if let Some(ratio) = ratio
			&& !slot.is_some_and(|slot| slot.serving().over_refresh(ratio))
		{
			return None;
		}
		let now = state.cache.pool().now_wall();
		let at = match (refresh.interval, slot) {
			// `None` when no instant reaches it.
			(Some(interval), Some(slot)) => slot.arrived.checked_add(interval)?.max(now),
			_ => now,
		};
		Some((at, state.subscriptions.clone()))
	}

	/// A reader of group `key` reached a frame its copy shed: ask for a new group if it is
	/// the newest, regardless of the ratio. An older group's reader moves on to the groups
	/// after it instead.
	pub(in super::super) fn shed_read(state: kio::Ref<'_, TrackState>, key: u64) {
		if state.data.latest_group == Some(key) {
			Self::ask(state, Ask::Shed);
		}
	}

	/// Whether `group` is still a copy the cache holds at its key, so its span bounds its
	/// neighbors': a group that left the cache before it started bounds nothing.
	pub(in super::super) fn caches(&self, group: &group::Handle) -> bool {
		self.data
			.lookup
			.get(&group.start)
			.is_some_and(|slot| slot.copies().any(|copy| copy.is_copy(group)))
	}

	/// Take group `key` out of the cache, raising the eviction watermark to its span, without
	/// keeping its successor clock in a departure record.
	pub(super) fn uncache(&mut self, key: u64) -> Option<Slot> {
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
	pub(super) fn evict_for_debt(&mut self, key: u64) {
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
	fn lose(&mut self, key: u64, size: u64) {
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
	pub(super) fn evict_group(&mut self, key: u64, abort: impl Into<group::Abort>) {
		self.let_go(key).abort(abort);
	}

	/// [`Self::uncache`] a servable group without failing it, recording it for the readers that
	/// judged it cached to judge again: a reader holding it reads on.
	fn let_go(&mut self, key: u64) -> Slot {
		if self.whole_group(key) {
			let departed = &mut self.data.eviction.departed_whole;
			*departed = (*departed).max(Some(key));
		}
		let slot = self.take_slot(key).expect("a cached group");
		self.depart(key, &slot);
		if let Some(end) = slot.end()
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

	/// Whether held group `key` outlived the track's max age by its own arrival here with
	/// nothing that would ever judge it against the publisher's live edge: no subscription feeds
	/// this copy past it and no successor arrived. Upstream may since have
	/// moved on, so the group expires from new lookups into a miss rather than this copy
	/// answering `Old` for it. Judged for a lookup made at `opened`: a group that arrived since
	/// may be the answer to it, so it stays, as does one a fill holds for a reader that has yet
	/// to take it.
	///
	/// Only a copy whose wire answers a range by its start can ask for the group again: over an
	/// older wire, a subscription starts at the latest group, so a miss would lose it instead.
	fn unfed_expired(&self, key: u64, opened: crate::clock::Instant) -> bool {
		let c = &self.data;
		let (Some(slot), Some(bound)) = (c.lookup.get(&key), self.max_age_bound()) else {
			return false;
		};
		c.upstream.anchors == Anchors::Wire
			&& slot.arrived < opened
			&& slot.finished_whole()
			&& !c.upstream.fed.feeds_from(key)
			&& self.aged(slot.arrived, bound)
			&& self.arrival(key, &Servable::ALL).is_none()
			&& self.departed_above(key, &Servable::ALL, None).is_none()
			&& !self.fill_held(key)
	}

	/// Archive deadlines also apply to unbounded reads. A reader already holding
	/// the group drains its copy while later lookups go back through the store.
	pub(super) fn archive_expired(&self, key: u64) -> bool {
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
		let slot = self.data.lookup.get(&key).expect("a cached group");
		if slot.visible {
			self.lose(key, slot.cache_size());
		}
		self.let_go(key);
		true
	}

	/// The account leading to the track to take [`Self::expire_unfed`] on, once it is due: its
	/// lock is taken only then.
	pub(super) fn expiring(&self, key: u64, opened: crate::clock::Instant) -> Option<Arc<cache::Track>> {
		(self.archive_expired(key) || self.unfed_expired(key, opened)).then(|| self.cache.clone())
	}

	/// [`Self::expire_unfed`] on the track `cache` accounts for, which [`Self::expiring`] found
	/// due. Call with no lock held: reaching the track takes its lock. Returns whether the group
	/// left the cache, which a closed track's does only while its broadcast keeps it for later
	/// lookups: otherwise nothing could ask for it again.
	pub(super) fn expire(cache: Option<Arc<cache::Track>>, key: u64, opened: crate::clock::Instant) -> bool {
		let Some(cache) = cache else {
			return false;
		};
		let expire = |mut track: kio::Mut<'_, Self>| (track.expire_unfed(key, opened), track.deferred());
		let expired = match cache.track() {
			Some(track) => track.write().ok().map(expire),
			None => cache.kept(expire),
		};
		let Some((expired, deferred)) = expired else {
			return false;
		};
		deferred.wake();
		expired
	}

	/// Retain wall and media bounds independently. The earliest arrival by key can be empty.
	pub(super) fn depart(&mut self, key: u64, slot: &Slot) {
		if !slot.is_shown() {
			if slot.succeeds() {
				self.cache.group_loosened(key);
			}
			return;
		}
		if let Some(latest) = slot.group.latest()
			&& self.data.eviction.departed_edge.is_none_or(|edge| (key, latest) > edge)
		{
			self.data.eviction.departed_edge = Some((key, latest));
		}
		let below = self
			.data
			.lookup
			.range(..key)
			.next_back()
			.map_or(0, |(&below, _)| below + 1);
		if let Some(stamp) = self.started_at(slot) {
			self.data
				.stamps
				.get_mut()
				.unwrap_or_else(PoisonError::into_inner)
				.insert(key, stamp);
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

	/// Removing a slot joins its two gaps. Keep only the lowest stamp in the joined gap.
	fn trim_stamps(&mut self, key: u64) {
		let state = &mut **self;
		let c = &mut state.data;
		let lo = c.lookup.range(..key).next_back().map_or(0, |(&k, _)| k + 1);
		let hi = c
			.lookup
			.range(key..)
			.next()
			.map_or(Bound::Unbounded, |(&k, _)| Bound::Excluded(k));
		let stamps = c.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
		while let Some((&extra, _)) = stamps.range((Bound::Included(lo), hi)).nth(1) {
			stamps.remove(&extra);
			state.cache.record_change(extra);
		}
	}

	/// Forget the arrival shadowed by a lower departure in this gap.
	pub(super) fn forget_departed_above(&mut self, key: u64) {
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
		self.data.eviction.departed.remove(&shadowed);
		self.cache.record_change(shadowed);
	}

	/// The live group gone just above `key` in `servable`, when the cache let it go below
	/// `held`, the next one it holds there: still `key`'s immediate successor.
	pub(super) fn departed_above(&self, key: u64, servable: &Servable, held: Option<u64>) -> Option<(u64, &Departed)> {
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
	pub(super) fn split_at_departed<'a>(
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

	/// [`Self::uncache`] a group that another copy displaces rather than one that ends, so a
	/// teardown still ends the copies its readers hold.
	pub(super) fn displace(&mut self, key: u64) {
		if let Some(slot) = self.uncache(key) {
			for group in slot.copies() {
				self.detach(group);
			}
		}
	}

	/// Keep `group` for a teardown to end, though the cache does not hold it.
	pub(super) fn detach(&mut self, group: &group::Handle) {
		self.data.copies.detached.push(group.detach());
		if self.data.copies.detached.len() > 2 * self.data.copies.detached_kept {
			self.data.copies.detached.retain(|copy| copy.writing().is_some());
			self.data.copies.detached_kept = self.data.copies.detached.len();
		}
	}

	/// Record keys the upstream publisher gave up, with why. A skip is final and the
	/// most authoritative verdict, so a drop never replaces one; see [`Self::skip_groups`].
	/// Returns the runs recorded.
	pub(super) fn drop_groups(&mut self, groups: ops::Range<u64>, hole: Hole) -> RangeSet<u64> {
		self.drop_from(groups, hole, Source::Publisher)
	}

	pub(super) fn drop_from(&mut self, groups: ops::Range<u64>, hole: Hole, source: Source<'_>) -> RangeSet<u64> {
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
	pub(super) fn repeats(&self, groups: &ops::Range<u64>, hole: &Hole) -> bool {
		self.data.drops.repeats(groups, hole, self.cache.pool())
	}

	/// See [`Drops::remember`].
	pub(super) fn remember(&self, groups: ops::Range<u64>, hole: Hole) {
		self.data.drops.remember(groups, hole, self.cache.pool());
	}

	/// The parts of `groups` a verdict of `hole` changes, see [`Drops::unnamed`]. Nothing at or
	/// past the track's end exists to give up.
	pub(super) fn unnamed(&self, groups: &ops::Range<u64>, hole: &Hole) -> RangeSet<u64> {
		let end = match hole {
			Hole::Skip => groups.end,
			_ => groups.end.min(self.final_key().unwrap_or(u64::MAX)),
		};
		self.data.drops.unnamed(groups.start..end, hole, self.cache.pool())
	}

	/// Whether a copy finished the group at every key of `keys` whole, which no skip overwrites.
	/// Stops at the first key without one.
	pub(super) fn finished_all(&self, keys: &RangeSet<u64>) -> bool {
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
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn drop_recorded(&self, run: &ops::Range<u64>) -> bool {
		let lost = &self.data.eviction.lost;
		let held = run.start..run.end.min(self.final_key().unwrap_or(u64::MAX));
		let fed = run.start.max(self.tail_floor())..run.end;
		self.data.production.arrivals.covers(fed)
			&& (held.is_empty() || lost.not_dropped(&held).next().is_none())
			&& !lost.is_due(self.cache.pool().now_wall(), self.arrival_grace())
	}

	/// The parts of `groups` the publisher declared skipped: a cost in the skipped runs it
	/// overlaps, not its length.
	pub(super) fn skipped_in(&self, groups: ops::Range<u64>) -> RangeSet<u64> {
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
	pub(super) fn refuse_skipped(&self, key: u64) -> bool {
		let c = &self.data;
		self.skipped(key) || c.production.retired_skips.contains(&key)
	}

	/// Whether the publisher declared `key` skipped: never produced, which is final.
	pub(super) fn skipped(&self, key: u64) -> bool {
		self.data.drops.map.get(&key).is_some_and(|hole| *hole == Hole::Skip)
	}

	/// The exclusive end of the run at `key` that no group will fill: one the publisher
	/// declared skipped, or with `dropped`, also one given up for good. A stale drop is not:
	/// a wider budget takes it back.
	pub(super) fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		let (run, hole) = self.data.drops.map.get_key_value(&key)?;
		let gone = match hole {
			Hole::Skip => true,
			Hole::Drop | Hole::Old { .. } => dropped && hole.stale_budget().is_none(),
		};
		gone.then_some(run.end)
	}

	/// The runs of `keys` outside every whole group's span, where a group may still start:
	/// none starts inside one (see [`Self::span_end`]).
	pub(super) fn outside_spans(&self, keys: ops::Range<u64>) -> Vec<ops::Range<u64>> {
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
	pub(super) fn span_end(&self, end: u64) -> u64 {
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
	pub(super) fn poll_whole_around(&self, key: u64, waiter: &kio::Waiter) -> Option<ops::Range<u64>> {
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
	pub(super) fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		self.data.lookup.range(keys).map(|(_, slot)| slot.arrived).max()
	}

	/// One past the declared skip run holding `key`, if `key` was declared skipped.
	pub(super) fn skip_end(&self, key: u64) -> Option<u64> {
		match self.data.drops.map.get_key_value(&key) {
			Some((run, Hole::Skip)) => Some(run.end),
			_ => None,
		}
	}

	/// What this track says of `gap`, a run of keys between two that a reader settled.
	pub(super) fn judge_gap(&self, gap: &ops::Range<u64>) -> Gap {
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
	pub(super) fn skip_groups(&mut self, groups: ops::Range<u64>) -> RangeSet<u64> {
		self.skip_from(groups, Source::Publisher)
	}

	pub(super) fn skip_from(&mut self, groups: ops::Range<u64>, source: Source<'_>) -> RangeSet<u64> {
		let mut cached = RangeSet::new();
		if groups.is_empty() {
			return cached;
		}
		// Monotonic appends skip an empty gap with no cached groups or prior drops.
		if self.data.lookup.range(groups.clone()).next().is_none()
			&& self.data.drops.map.overlapping(&groups).next().is_none()
		{
			self.cache.wakes().arrived(groups.clone());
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
		// Already skipped: nothing changes, so no reader rescans.
		for (run, hole) in self.data.drops.map.overlapping(&groups) {
			if *hole == Hole::Skip {
				left.remove(run.clone());
			}
		}
		for run in left.iter() {
			self.cache.wakes().arrived(run.clone());
			self.change_from(run.clone(), Some(Hole::Skip), source);
		}
		cached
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
	pub(super) fn appended(&mut self, key: u64) {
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
	pub(super) fn skip_unclaimed(state: &mut kio::Mut<'_, Self>, fills: &fill::FillState, ending: Option<u64>) -> bool {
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
	pub(super) fn unproduced(&self, covered: RangeSet<u64>) -> RangeSet<u64> {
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
	pub(super) fn skip_to(&mut self, end: u64) {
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
	pub(super) fn settle_run(&mut self, run: ops::Range<u64>) {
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

	pub(super) fn give_up_run(&mut self, run: ops::Range<u64>, hole: &Hole) {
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
	pub(super) fn record_lost(&mut self, groups: ops::Range<u64>) {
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
	pub(super) fn supersede_stale(&mut self) -> RangeSet<u64> {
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
	pub(super) fn change_drops(&mut self, groups: ops::Range<u64>, hole: Option<Hole>) {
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
	fn trim_drops(&mut self, answer: Option<(&ops::Range<u64>, u64)>) {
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
	pub(super) fn drops_expired(&self, now: u64) -> bool {
		let c = &self.data;
		let wall = self.cache.pool().now_wall();
		c.drops.expired(now) || c.drops.fresh.expired(wall) || c.production.retired_fresh.expired(wall)
	}

	/// Forget the runs of the drop set given up longer than the pool's expiry window before
	/// `now`. Their keys are unknown again to a reader that never judged them. Walk the
	/// set only once its oldest run is due. Expiry ticks round up to a quarter window.
	pub(super) fn expire_drops(&mut self, now: u64) {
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

	/// A cached local group protects the following run from idle expiry, up to the
	/// track-wide history limit. A received copy can always ask upstream again.
	pub(super) fn pins_drops(&self, key: u64) -> bool {
		!self.data.upstream.anchors.received()
			&& self
				.data
				.drops
				.cover(key)
				.and_then(|run| run.start.checked_sub(1))
				.is_some_and(|below| self.data.lookup.contains_key(&below))
	}

	/// Where the runs a reclaim may forget end: every run on a received copy, whose tail
	/// decides its end, but only those below a local track's edge, since one above it is what
	/// lets its declared end be reached (see [`Self::reaches`]). A local producer gives up only
	/// what it chose to. A closed track keeps them until its last handle frees the state.
	pub(super) fn kept_drops(&self) -> u64 {
		match self.data.upstream.anchors.received() {
			true => u64::MAX,
			false => self.next_key(),
		}
	}

	/// The runs in `runs` below [`Self::kept_drops`] were kept and are now reclaimable: date
	/// the oldest of them, which the expiry scan skipped, so the next scan finds it.
	pub(super) fn rearm_drops(&mut self, runs: ops::Range<u64>) {
		let runs = runs.start..runs.end.min(self.kept_drops());
		self.data.drops.rearm(runs);
	}

	/// Pay debt only with stale hints. A reader can judge those again or ask for a fill.
	pub(super) fn shed_drops(&mut self, cap: u64) -> u64 {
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
	pub(super) fn forget_drops(&mut self, run: ops::Range<u64>) {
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
		}
		self.update_drops(run.clone(), None);
		self.data.drops.forgotten.record(run.clone());
		self.account_given(run, &skipped);
	}

	/// Account `run`, which the publisher accounted for without a group, in the arrivals as
	/// [`Self::forget_drops`] says, with `skipped`, the skips under the tail's floor it holds.
	pub(super) fn account_given(&mut self, run: ops::Range<u64>, skipped: &RangeSet<u64>) {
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
	pub(super) fn account_dropped(&mut self, run: ops::Range<u64>) {
		self.account_given(run.clone(), &RangeSet::new());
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
	pub(super) fn reclaim_aborted(&mut self, key: u64) {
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
	pub(super) fn given_up(&self, key: u64) -> Option<Error> {
		self.data.drops.map.get(&key).map(|hole| Error::Stream(hole.error()))
	}
}

impl<B> State<B> {
	/// Whether a Producer was minted, committed or not.
	pub(super) fn minted(&self) -> bool {
		matches!(self.publication, Publication::Staged | Publication::Published)
	}

	/// A dynamic handler took the request.
	pub(super) fn claim(&mut self) {
		self.publication = Publication::Claimed;
	}

	/// Mint the Producer, holding waiting subscribers until [`Self::commit`].
	pub(super) fn stage(&mut self, info: Info) {
		self.publication = Publication::Staged;
		self.install(Some(info));
	}

	/// Resolve waiting subscribers with what the minted Producer wrote.
	pub(super) fn commit(&mut self) {
		debug_assert_eq!(self.publication, Publication::Staged, "only a staged track commits");
		self.publication = Publication::Published;
	}

	/// Mint the Producer and resolve waiting subscribers at once.
	pub(super) fn publish(&mut self, info: Info) {
		self.publication = Publication::Published;
		self.install(Some(info));
	}

	pub(super) fn poll_info(&self) -> Poll<Result<Info>> {
		if let Some(info) = self.info.as_ref().filter(|_| self.publication != Publication::Staged) {
			Poll::Ready(Ok(info.clone()))
		} else if let Some(err) = self.outcome.aborted() {
			// Aborted before anyone served it, so the info can never arrive: fail the
			// waiting subscribes instead of parking them on a track nobody will fill.
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}
}

impl TrackState {
	/// Whether readers may take from the cache: it reflects the live feed, or the track
	/// reached its end, which makes the cache the whole of it. An end declared but not
	/// reached does not: the groups before it are still to come from the feed.
	pub(super) fn readable(&self) -> bool {
		self.data.upstream.feed.is_live() || self.outcome.is_final() || self.is_complete()
	}

	/// The latest group a live join measures from: the live feed's newest group, produced or
	/// answered. `None` while the cache does not reflect the feed, since an idle copy's
	/// newest group is only what an ended feed left: a start taken then waits, as on an
	/// empty track. An idle copy that ends counts from its newest cached group.
	pub(super) fn latest_live(&self) -> Option<u64> {
		let edge = match self.data.upstream.feed {
			Feed::Live { edge, .. } => edge,
			_ => None,
		};
		let floor = self.data.upstream.live_floor.unwrap_or(0);
		self.data
			.newest_produced
			.max(edge)
			.filter(|&latest| self.readable() && latest >= floor)
	}

	/// Where a live join that waited on [`Self::latest_live`] starts. An idle
	/// copy that ended without going live counts from its newest group, which its cache now
	/// holds the whole of, and not from where an earlier feed began.
	pub(super) fn first_live(&self) -> Option<u64> {
		match self.data.upstream.feed {
			Feed::Live { first, .. } => first,
			_ => self.latest_live(),
		}
	}

	/// The cache reflects the live feed again, which reaches `edge` if the route named it:
	/// a live join that waited starts at its newest group now.
	pub(super) fn go_live(&mut self, edge: Option<u64>) {
		self.data.upstream.feed = Feed::Live { first: None, edge };
		self.data.upstream.feed = Feed::Live {
			first: self.latest_live(),
			edge,
		};
	}

	/// Take in the live groups that arrived at or after `index`, for a reader reading `window`
	/// from `min_key` to pick from in its Group Order: their keys, in arrival order, appended
	/// to `arrived`, which the reader keeps so a group arriving allocates nothing.
	///
	/// Moves `index` past every entry it looks at, the dead ones and those below `min_key`
	/// included, which a lower floor re-offers from the cache instead. It stays only on a
	/// trailing entry not handed out yet, which a fetched head may revive, so a wake walks
	/// only that trailing run and what arrived since, however many stale entries did. The run
	/// holds only groups that arrived cut short after the last readable one.
	///
	/// Ready with `true` once it took some in, `false` once the track completed, or with its abort.
	pub(super) fn poll_arrivals(
		&self,
		index: &Cell<usize>,
		min_key: u64,
		window: &Window,
		arrived: &mut Vec<u64>,
	) -> Poll<Result<bool>> {
		let taken = arrived.len();
		if self.serves_bounded(window) {
			let mut stop = None;
			let mut past = index.get();
			for entry in self.arrivals_from(index.get()) {
				past = entry.at + 1;
				let slot = self
					.data
					.lookup
					.get(&entry.key)
					.filter(|slot| slot.stamp == entry.stamp);
				let Some(slot) = slot.filter(|_| entry.key >= min_key) else {
					continue;
				};
				if slot.is_walked() {
					arrived.push(entry.key);
					stop = None;
				} else {
					stop.get_or_insert(entry.at);
				}
			}
			index.set(stop.unwrap_or(past));
		}
		if arrived.len() > taken {
			return Poll::Ready(Ok(true));
		}

		// TODO once we have drop notifications, check if index == final_key.
		// A track cut off ends the walk too: the read decides how by how far it reaches (see
		// `Self::read_end`), once no fill below the cut owes it a group.
		if (self.is_complete() && !self.awaits_time_answer(window)) || self.outcome.cut().is_some() {
			Poll::Ready(Ok(false))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	/// The cached groups [`Self::poll_next_in_range`] hands out from `next_key` on, lowest
	/// first.
	pub(super) fn walk<'a>(
		&'a self,
		next_key: u64,
		end_key: Option<u64>,
		window: &'a Window,
	) -> impl Iterator<Item = &'a Slot> + 'a {
		let serves = self.serves_bounded(window);
		window.runs(next_key).filter(move |_| serves).flat_map(move |run| {
			self.data
				.lookup
				.range(run)
				.map(|(_, slot)| slot)
				.take_while(move |slot| super::super::subscription::before_end(slot.group.start, end_key))
				.filter(|slot| slot.serves_end())
		})
	}

	/// Whether a read with nothing left in range ends once nothing more can arrive. A drop, or an
	/// abort before the end settled, cut the track off, which the read judges by how far it
	/// reaches (see [`Self::read_end`]) once no fill below the cut owes it a group. An abort after
	/// the end settled is a clean end (see `is_complete`), as is reaching the end. A time start
	/// still looked up waits for its answer.
	pub(super) fn poll_range_end<T>(&self, window: &Window) -> Poll<Result<Option<T>>> {
		match self.outcome.cut() {
			Some(_) => Poll::Ready(Ok(None)),
			None if self.awaits_time_answer(window) => Poll::Pending,
			None => Poll::Ready(Ok(None)),
		}
	}

	/// Find the smallest-key cached group in `window` satisfying
	/// `next_key <= seq < end_key (if set)`. Used by
	/// [`Subscriber::next_group`] so the range can be widened (or unset)
	/// after the fact and previously-skipped cached groups become available
	/// without scanning past them in arrival order.
	///
	/// Returns `Poll::Pending` when no in-range group is currently cached but
	/// future groups could still arrive in range; returns `Ok(None)` only when
	/// the track is finalized and no further in-range group is possible.
	pub(super) fn poll_next_in_range(
		&self,
		next_key: u64,
		end_key: Option<u64>,
		window: &Window,
	) -> Poll<Result<Option<group::Handle>>> {
		// Nothing more arrives from the feed once the last producer left, sealed, dropped, or
		// aborted. Each closed the channel, so parking is not an option: the consumer would be
		// handed the abort, or `Dropped`, instead of how it ended.
		let closed = self.outcome.is_released();
		let end = || self.poll_range_end(window);

		// If the exclusive end is already at or below where we'd resume, no
		// group can ever satisfy this call until the cap rises or the ranges widen.
		// Pending (not None) so the consumer is parked rather than told the stream
		// is over, unless the track declared its end: a finished track ends a reader
		// with nothing left in range, as the arrival path does. An empty range
		// (`end == 0`) parks even at the first key.
		let cap = match (end_key, window.end()) {
			(Some(cap), Some(end)) => Some(cap.min(end)),
			(cap, end) => cap.or(end),
		};
		if let Some(cap) = cap
			&& cap <= next_key
		{
			if closed || self.final_key().is_some() {
				return end();
			}
			return Poll::Pending;
		}

		let best = self.walk(next_key, end_key, window).next().map(Slot::serving);

		if let Some(group) = best {
			// Deliberately no cache refresh here: this is a pure seek, and the caller may
			// convict the candidate rather than deliver it. The caller stamps what it
			// delivers; a group walked off must not be shielded from eviction. The caller
			// consumes it with the track guard released, like `poll_recv_group`.
			return Poll::Ready(Ok(Some(group.clone())));
		}

		// No in-range group is cached. Decide whether more could ever arrive.
		// `final_key` is one past the last possible key. If our
		// floor is already at/past it, nothing else can land in range.
		// A closed track produces nothing more either, so a gap below its
		// boundary is the end, not a wait, as is one in a complete track, which
		// ends the arrival path too. Cached in-range groups were returned above,
		// so an aborted track drains what finished first.
		// This is the cursor the ordered reader uses.
		if closed || self.is_complete() || self.final_key().is_some_and(|fin| next_key >= fin) {
			return end();
		}
		Poll::Pending
	}

	/// The cached group for `key`, but only when it holds every frame from
	/// `frame_start` onward.
	///
	/// A group cached from a frame-bounded subscription starts partway in, and serving
	/// it to someone who asked for the whole group would silently hand back a tail. It
	/// is a miss instead, so the fetch goes upstream for the frames that are missing.
	pub(super) fn covering_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.covering_range(
			key,
			group::Bounds {
				start: frame_start,
				end: None,
			},
		)
	}

	pub(super) fn covering_range(&self, key: u64, frames: group::Bounds) -> Option<&group::Handle> {
		self.data.lookup.get(&key)?.copies().find(|group| group.covers(frames))
	}
}

impl<B> State<B> {
	/// The local freshness bound, or `None` when unknown or unlimited: the publisher's max
	/// age under the local ceiling, how long a reader may wait for a late group, without
	/// changing the publisher's metadata.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn max_age_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		match published {
			Some(age) => Some(self.broadcast.cache_duration.map_or(age, |ceiling| age.min(ceiling))),
			None => self.demand_bound(),
		}
	}

	/// What a group judged stale under `budget`, clamped to [`Self::max_age_bound`], is named
	/// by: `budget`, unless the local cache ceiling decided the verdict, which names the ceiling,
	/// since upstream may still hold the group. A verdict the publisher's own max age decided
	/// names `budget`, so a reader wider than that max age settles on it rather than ask again.
	pub(super) fn stale_name(&self, budget: Duration) -> Duration {
		clamp_max_delay(budget, self.stale_naming_bound())
	}

	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn stale_naming_bound(&self) -> Option<Duration> {
		let published = self.info.as_ref()?.max_age;
		self.broadcast
			.cache_duration
			.filter(|&ceiling| published.is_none_or(|age| ceiling < age))
	}

	/// The bound on the aggregate subscription: the local cache ceiling alone, or `None`
	/// when unlimited. It needs no info, so a track asks upstream for the same demand
	/// before and after its info lands, and the publisher enforces its own max age.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn demand_bound(&self) -> Option<Duration> {
		self.broadcast.cache_duration
	}
}

impl TrackState {
	/// The live edge a subscription served `servable` measures drift against: the
	/// highest-key group in it that has presented a frame, or `None` while nothing
	/// stamped is servable (an unstamped track drives no media-time expiry; the wall
	/// clock alone judges it).
	///
	/// One scan answers a whole poll. The highest-key edge in range is above
	/// every candidate below it and above none at or past it. Recomputing per candidate
	/// would make walking a backlog of N groups off in one poll cost O(N^2).
	///
	/// Bounded because a group can only be late relative to data that would actually be
	/// served in its place: a reader capped by [`Subscriber::with_range`] can't jump past
	/// the cap, and one reading disjoint ranges never reads the gap between them, so the
	/// groups it still wants aren't stale just because the track ran on.
	/// Fetched backfill is absent from `arrival`, so it cannot age subscription content
	/// as though it were a live replacement.
	pub(super) fn live_edge(&self, servable: &Servable) -> Option<PresentationEdge> {
		// A scale-less track's groups start at no time, so none is an edge: skip the scan.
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
				stamp: slot.stamp,
				timestamp: slot.group.latest().unwrap_or(timestamp),
			})
		})
	}

	/// This track's own edge within `servable`, for measuring drift. A scale-less track has
	/// none: its bare starts are no time, so it ages by arrival alone.
	pub(super) fn drift_edge(&self, servable: &Servable) -> Edge {
		Edge {
			presentation: WholeEdge::default(),
			whole: WholeEdge::default(),
			servable: servable.clone(),
		}
	}

	/// Wake `waiter` on what may place a live join besides a change to the track.
	///
	/// On a copy whose upstream answers joins, that is the next answer, which wakes nobody else.
	/// It may land between the reader judging the answers and registering here, so the reader
	/// syncs its window again before parking.
	///
	/// Otherwise the newest started live group's writes are the track's edge signal. A newer group
	/// arriving or starting switches the watch, without any forwarding work on frame writes.
	pub(super) fn watch_join(&self, waiter: &kio::Waiter) {
		// Still watched once the end is declared: an answer places a join even then.
		if self.data.upstream.answers_joins {
			self.data.upstream.join_answers.lock().watch(waiter);
		}
		let mut measuring = !self.joins_answered() && self.timescale().is_some();
		for (_, slot) in self.walked(..).rev() {
			if slot.group.poll_started(waiter).is_ready() && measuring && slot.group.latest().is_some() {
				// While open, every write wakes a poll on the group's state.
				let _ = slot.group.poll_closed(waiter);
				measuring = false;
			}
		}
	}

	/// Wake `waiter` once the largest group starts, which changes only the group; see
	/// [`Self::tail_asks`].
	pub(super) fn watch_final_start(&self, waiter: &kio::Waiter) {
		if let Some(slot) = (self.cache.largest()).and_then(|largest| self.data.lookup.get(&largest.group)) {
			let _ = slot.group.poll_started(waiter);
		}
	}

	/// Wake `waiter` once the group held at or before each of `times` places it: a frame past
	/// the time or the group ending changes only the group, yet lets
	/// [`Self::containing_received`] place the time.
	pub(super) fn watch_places(&self, times: impl Iterator<Item = u64>, waiter: &kio::Waiter) {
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
	pub(super) fn watch_place(&self, key: u64, time: u64, waiter: &kio::Waiter) {
		for copy in self.data.lookup[&key].copies() {
			let _ = copy.poll_past(waiter, time);
		}
	}

	/// The live-feed groups in `range` still served: an aborted one cannot start a join, whose
	/// floor would then pass the usable group before it.
	pub(super) fn walked(&self, range: impl ops::RangeBounds<u64>) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
		self.live(range).filter(|(_, slot)| slot.is_walked())
	}

	/// The live feed's cached groups within `range`, by key: never fetched backfill.
	pub(super) fn live(&self, range: impl ops::RangeBounds<u64>) -> impl DoubleEndedIterator<Item = (&u64, &Slot)> {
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
	/// answers, lowest first or, with `rev`, highest first: one lookup for a single run, and
	/// the reader's index of the live groups among several.
	pub(super) fn find_servable<'a, R>(
		&'a self,
		servable: &Servable,
		from: u64,
		rev: bool,
		mut f: impl FnMut(&'a Slot) -> Option<R>,
	) -> Option<R> {
		match servable {
			Servable::Run { start, end } => {
				let from = from.max(*start);
				// A range ending before it starts would panic, and holds nothing anyway.
				if end.is_some_and(|end| end < from) {
					return None;
				}
				let end = end.map_or(Bound::Unbounded, Bound::Excluded);
				let mut live = self.live((Bound::Included(from), end));
				match rev {
					true => live.rev().find_map(|(_, slot)| f(slot)),
					false => live.find_map(|(_, slot)| f(slot)),
				}
			}
			Servable::Runs(several) => {
				let hi = match several.cap {
					Some(cap) => cap.checked_sub(1)?,
					None => u64::MAX,
				};
				if from > hi {
					return None;
				}
				// Through the reader's index of the live groups among its runs.
				several
					.live
					.find(self, &several.groups, from, hi, rev, &mut f)
					.map(|(_, found)| found)
			}
		}
	}

	/// Whether `key` still holds the servable incarnation `stamp`.
	pub(super) fn holds(&self, key: u64, stamp: u32) -> bool {
		self.data
			.lookup
			.get(&key)
			.is_some_and(|slot| slot.stamp == stamp && slot.serves_end())
	}

	/// A whole group's declared end wins. Otherwise any higher frame bounds this group
	/// or hole, since groups never overlap. A walk can judge a hole even at a held key.
	pub(super) fn reach(&self, key: u64, own: bool, servable: &Servable) -> Option<Timestamp> {
		if own && let Some(end) = self.own_end(key) {
			return Some(end);
		}
		self.successor(key, servable, None).map(|(_, stamp)| stamp)
	}

	/// The track's timescale, or `None` on a scale-less track, or before its info is known.
	pub(super) fn timescale(&self) -> Option<crate::Timescale> {
		self.info.as_ref()?.timescale
	}

	/// A key, or a group's end, in the track's timescale, or `None` on a scale-less track,
	/// whose bare numbers are no time.
	pub(super) fn presented(&self, value: u64) -> Option<Timestamp> {
		Timestamp::new(value, self.timescale()?).ok()
	}

	/// Where the group in `slot` starts presenting: its first frame's timestamp, or `None` on
	/// a scale-less track, whose frames carry no time.
	pub(super) fn started_at(&self, slot: &Slot) -> Option<Timestamp> {
		self.timescale()?;
		slot.group.timestamp()
	}

	/// The first key cached past `key`. Time starts resolve against group keys, and no group
	/// spans another's start, so group `key` holds no time at or past it.
	pub(super) fn key_after(&self, key: u64) -> Option<u64> {
		self.data
			.lookup
			.range(key.checked_add(1)?..)
			.next()
			.map(|(&key, _)| key)
	}

	/// Where group `key` ends, once its producer finished it whole: what bounds its reach
	/// once superseded (see [`group::Producer::finish_at`]).
	pub(super) fn own_end(&self, key: u64) -> Option<Timestamp> {
		self.presented(self.data.lookup.get(&key)?.end()?)
	}

	/// The lowest known timestamp above `key`. Groups never overlap and frames never
	/// decrease, so take the first stamped group and its first known frame, even on a tail.
	pub(super) fn successor(
		&self,
		key: u64,
		servable: &Servable,
		waiter: Option<&kio::Waiter>,
	) -> Option<(u64, Timestamp)> {
		self.timescale()?;
		let from = key.checked_add(1)?;
		let (from, end) = match servable {
			Servable::Run { start, end } => (from.max(*start), *end),
			Servable::Runs(runs) => (from, runs.cap),
		};
		if end.is_some_and(|end| end <= from) {
			return None;
		}
		let hi = end.map_or(Bound::Unbounded, Bound::Excluded);
		let stamps = self.data.stamps.read().unwrap_or_else(PoisonError::into_inner);
		let mut candidates = stamps.range((Bound::Included(from), hi));
		while let Some((&at, &stamp)) = candidates.next() {
			// Jump between the two indexes so neither excluded stamps nor empty runs cost a scan.
			if let Servable::Runs(runs) = servable
				&& !runs.groups.contains(at)
			{
				let next = runs.groups.first(at, end.map_or(u64::MAX, |cap| cap - 1))?;
				candidates = stamps.range((Bound::Included(*next.start()), hi));
				continue;
			}
			// A fetched copy leaves the live departure at its key intact.
			if let Some(slot) = self.data.lookup.get(&at).filter(|slot| slot.visible)
				&& (!slot.succeeds()
					|| waiter.is_some_and(|w| slot.group.poll_aborted(w).is_ready() && !slot.group.is_released()))
			{
				continue;
			}
			return Some((at, stamp));
		}
		None
	}

	/// The group after `key` that starts its wall clock: like [`Self::successor`], but
	/// counting a group before its first frame. Its header arrived, so a relay ages the group
	/// before it as the origin does, even if its first frame never comes.
	pub(super) fn arrival(&self, key: u64, servable: &Servable) -> Option<&Slot> {
		self.find_servable(servable, key.checked_add(1)?, false, |slot| {
			slot.succeeds().then_some(slot)
		})
	}

	/// Where `key`'s immediate successor in `servable` sits and when it arrived here: the
	/// [`Self::arrival`] the cache holds, or a group it let go of below that one.
	pub(super) fn arrived_above(&self, key: u64, servable: &Servable) -> Option<(u64, crate::clock::Instant)> {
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
	pub(super) fn watch_abort<'a>(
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
	pub(super) fn superseded<'a>(&'a self, budget: Duration, above: &mut Walk<'a>) -> bool {
		above.arrived().is_some_and(|arrived| self.aged(arrived, budget))
	}

	/// Whether a full `budget` passed since a successor arrived.
	pub(super) fn aged(&self, arrived: crate::clock::Instant, budget: Duration) -> bool {
		let now = self.cache.pool().now_wall();
		now >= arrived && now.saturating_duration_since(arrived) >= budget
	}

	/// When a group was superseded, given `arrival`, its cached successor in `servable`: when
	/// `arrival` arrived, or when the successor `superseded` recorded did, unless a group landed
	/// between them since. The record outlives the successor's eviction: otherwise an evicted
	/// successor restarts the clock at whichever newer group the cache still holds, which a
	/// budget past the cache window never reaches. A recorded successor that failed hands the
	/// clock on, as a re-read does, whether or not the cache has reclaimed it yet.
	pub(super) fn superseded_at(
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
	pub(super) fn is_stale(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		self.stale(key, edge, budget).is_some()
	}

	/// [`Self::is_stale`], saying why: the max age first, whose verdict no wider budget overturns.
	pub(super) fn stale(&self, key: u64, edge: &Edge, budget: Duration) -> Option<Stale> {
		if key < self.cache_floor(budget) {
			return Some(Stale::Budget);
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

	/// Whether group `key` is past the track's max age against the whole track, where the
	/// edge's window stops short of it: a reader whose drift is measured within a window that
	/// ends before the track does, such as a bounded range, still never gets a group a fetch of
	/// it refuses as old. Its own budget only ever judges within its window; the max age is the
	/// publisher's, and holds whatever follows the window. Within it, the reader's budget, never
	/// wider than the max age, already judges what this would.
	pub(super) fn aged_past(&self, key: u64, edge: &Edge) -> bool {
		let Some(bound) = self.max_age_past(key, &edge.servable) else {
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

	/// The track's max age, when `servable` stops short of the whole track past `key`, so that
	/// judging against the rest of it may convict more; see [`Self::aged_past`].
	pub(super) fn max_age_past(&self, key: u64, servable: &Servable) -> Option<Duration> {
		servable.short(key).then(|| self.max_age_bound()).flatten()
	}

	/// Whether `budget` gave up group `key`, whose head a fill still owes, parking `waiter` on
	/// what may give it up later: a group landing above it, or the clock alone, which no fill
	/// answering or track change marks. Judged whether or not the cache still holds the
	/// headless copy: an evicted one goes stale all the same. `budget` is the reader's own, as
	/// [`Self::is_stale`] takes it.
	pub(super) fn poll_head_stale(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		waiter: &kio::Waiter,
	) -> Option<Stale> {
		// Parked first, so a group landing above while this judges wakes it.
		let _ = self.cache.wakes().watch_landing(key, waiter);
		if key < self.cache_floor(budget) {
			return Some(Stale::Budget);
		}
		let budget = clamp_max_delay(budget, self.max_age_bound());
		self.poll_stale(key, servable, budget, None, waiter)
	}

	/// Where a live join placed at `placed` starts for a reader within `budget`, as its
	/// publisher reports it: past the groups held there and after that the budget expired, as
	/// delivery starts at the first group it serves.
	///
	/// A copy whose upstream answers joins reports the answer that placed it, given under a max
	/// at least as wide: its upstream judged the groups, and those owed from there may not have
	/// arrived yet. Any other copy starts no lower than where its upstream said its feed starts,
	/// that wire's answer for the whole subscription. It skips a stale group only once every key
	/// below it is given up for the reader, since a group still on its way there may be fresh, and
	/// so does a publisher whose handlers serve the history its cache lacks.
	pub(super) fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		if self.joins_answered() {
			return placed;
		}
		let clamped = clamp_max_delay(budget, self.max_age_bound());
		let edge = self.drift_edge(&Servable::ALL);
		let received = self.data.upstream.anchors.received();
		let owed = received || self.fills_fetches();
		let mut from = match self.data.upstream.start {
			FeedStart::Declared(start) | FeedStart::Resolved(start) if received => placed.max(start),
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
	/// A copy whose upstream answers joins defers to that answer, as [`Self::join_start`] does:
	/// groups owed from there may not have arrived yet. `cap` is the reader's exclusive end, the
	/// edge its drift is judged against.
	pub(super) fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		if self.joins_answered() {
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

	/// Where a bounded live join placed at `target` starts after groups evicted before it.
	/// A publisher answering the join never holds those groups (see [`Self::join_start`]), so a
	/// direct reader starts at the first group this copy holds after them, regardless of freshness.
	pub(super) fn past_departures(&self, target: u64) -> u64 {
		// The cache let go of the last group starting by `target`, which then contains it.
		let Some((&gone, _)) = self.data.eviction.departed.range(..=target).next_back() else {
			return target;
		};
		if self.walked(gone..=target).next().is_some() {
			return target;
		}
		let Some((&first, _)) = self.walked(target..).next() else {
			return target;
		};
		first
	}

	/// The first drop of `run` this track holds that settles a reader within `budget` reading
	/// `coverage`, with why. Clip stale runs to the suffix the reader's drop scan reports.
	pub(super) fn next_settled_drop(
		&self,
		run: ops::Range<u64>,
		budget: &Budget,
		coverage: &Coverage,
	) -> Option<(ops::Range<u64>, Hole)> {
		self.data.drops.map.overlapping(&run).find_map(|(held, hole)| {
			let part = held.start.max(run.start)..held.end.min(run.end);
			let start = settled_from(budget, coverage, &part, hole)?;
			Some((start..part.end, hole.clone()))
		})
	}

	/// The lowest key a reader asking `budget` judges. A finite subscription cannot admit a
	/// cache whose reach its resumed feed cannot bound. Unlimited history still owes it, until
	/// a group there is past the track's max age, and one-shot fetches judge their own budget.
	///
	/// `budget` is what the reader asked for: clamped to the max age, every one is finite.
	pub(super) fn cache_floor(&self, budget: Duration) -> u64 {
		self.data
			.upstream
			.live_floor
			.filter(|_| budget != Duration::MAX)
			.unwrap_or(0)
	}

	/// Whether group `key`, cached or not, has a successor a full `budget` behind
	/// the edge, or one that arrived a full `budget` ago.
	pub(super) fn drifted(&self, key: u64, edge: &Edge, budget: Duration) -> bool {
		let mut above = Walk::new(self, &edge.servable);
		above.key = key;
		self.drifted_by(key, edge, budget, true, &mut above)
	}

	/// [`Self::drifted`], with what lies above `key` found by `above`, so a walk over many keys
	/// finds each group above them once. Without `own`, judged as a key the track does not hold,
	/// so its own end bounds nothing.
	pub(super) fn drifted_by<'a>(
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
	pub(super) fn drifted_through(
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

	/// The edge that could convict group `key`: above it, and still holding the
	/// servable incarnation it was resolved from. It was resolved under an earlier lock,
	/// and failing safe (delivering) is right, since the next poll resolves a fresh edge.
	pub(super) fn live_above(&self, key: u64, edge: &Edge) -> Option<PresentationEdge> {
		edge.presentation(self)
			.filter(|live| live.key > key && self.holds(live.key, live.stamp))
	}

	/// [`Self::drifted`] within `servable`, parking `waiter` on exactly what else can move the
	/// verdict: the successor's first frame or abort, the edge's abort, the edge crossing
	/// the media deadline, and the wall clock crossing the successor's arrival plus
	/// `budget`. Parking on every track change instead wakes each of N parked reads per append.
	///
	/// The caller parks on a group landing above `key` first, in the way that fits
	/// whether this track holds it. A reader holding the group passes its `superseded`, so
	/// the wall clock outlives the successor's eviction; see [`Self::superseded_at`].
	pub(super) fn poll_drifted(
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
	pub(super) fn poll_stale(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> Option<Stale> {
		self.poll_judged(key, servable, budget, superseded, waiter).stale()
	}

	/// [`Self::poll_stale`], with when time alone makes a fresh key stale.
	pub(super) fn poll_judged(
		&self,
		key: u64,
		servable: &Servable,
		budget: Duration,
		superseded: Option<&Superseded>,
		waiter: &kio::Waiter,
	) -> group::Verdict<Stale> {
		let lapses = std::cell::Cell::new(None);
		let wall = |at: crate::clock::Instant| {
			lapses.set(Some(lapses.get().map_or(at, |earlier| at.min(earlier))));
			self.cache.watch_wall(at, waiter);
		};
		// Past the track's max age against the whole track, as [`Self::aged_past`] judges it.
		// Parked on the whole track's successor and edge, which a landing above `key` the
		// caller parks on reaches too.
		if let Some(bound) = self.max_age_past(key, servable)
			&& self.poll_drifted_wall(key, &Servable::ALL, bound, None, waiter, wall)
		{
			return group::Verdict::Stale(Stale::MaxAge);
		}
		match self.poll_drifted_wall(key, servable, budget, superseded, waiter, wall) {
			true => group::Verdict::Stale(Stale::Budget),
			false => group::Verdict::Fresh(lapses.get()),
		}
	}

	/// Judge drift with the caller collecting the wall deadline. A scan over fills needs
	/// only its earliest deadline: once it fires the scan judges every outstanding fill anew.
	pub(super) fn poll_drifted_wall(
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
	pub(super) fn poll_drift(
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
			own_end: false,
		};
		let Some(arrived) = gone
			.map(|(_, gone)| gone.arrived)
			.or_else(|| self.superseded_at(arrival, servable, superseded))
		else {
			return drifting;
		};
		// A blocked publisher can keep polling an expired cap while earlier groups
		// are fresh. Rearming a past deadline would wake it on every pool pass.
		if self.aged(arrived, budget) {
			drifting.drifted = true;
			return drifting;
		}
		drifting.wall = arrived.checked_add(budget);
		// A scale-less track ages by arrival alone.
		if self.timescale().is_none() {
			return drifting;
		}
		let reach = match self.own_end(key) {
			Some(end) => {
				drifting.own_end = true;
				end
			}
			None => {
				let above = self.successor(key, servable, Some(waiter));
				drifting.read = above.map(|(at, _)| at);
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
				&& let Some(slot) = self.data.lookup.get(&live.key)
				&& slot.group.poll_aborted(waiter).is_ready()
			{
				continue;
			}
			break self.drifted(key, &edge, budget);
		};
		drifting
	}

	/// Resolve a one-shot fetch from the track side: the cached group, or an [`Error`]
	/// once it can never be served. A missing group is a failure (`Error::Stream(StreamError::NotFound)`), not an
	/// end-of-stream. The handler side (a refusal, or no [`Requests`] at all) lives
	/// in the track's fills; [`Fetching`] polls both.
	pub(super) fn poll_fetch_cached(&self, key: u64, frames: group::Bounds) -> Poll<Result<group::Consumer>> {
		// A group aborted between the lookup and the consume (an abandoned fetch cut
		// short) is a miss, not a hit that fails on its first read.
		if let Some(group) = self.covering_range(key, frames)
			&& let Some(consumer) = group.try_consume()
		{
			// A cache hit refreshes the group: it resets both its age (expiry keys
			// off the last access) and its standing against the pool-wide average,
			// so the eviction walk keeps it over never-read groups.
			group.cache_refresh();
			return Poll::Ready(Ok(consumer));
		}

		if let Some(err) = self.outcome.aborted() {
			return Poll::Ready(Err(err.clone()));
		}

		// A stale verdict belongs to a previous read. A fetch can still refill that key.
		match self.data.drops.map.get(&key) {
			Some(Hole::Drop) => return Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
			Some(Hole::Skip) => return Poll::Ready(Err(Error::Stream(StreamError::Skip))),
			Some(Hole::Old { .. }) | None => {}
		}

		// Past the final key: the group can never exist.
		if self.limit_key().is_some_and(|fin| key >= fin) {
			return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
		}

		Poll::Pending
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
	pub(in super::super) fn evict_expired(&mut self) {
		let scan = self.expiry_scan();
		self.evict_expired_scan(scan);
	}

	/// Describe the next bounded expiry scan without mutating observable track state.
	pub(in super::super) fn expiry_scan(&self) -> ExpiryScan {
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
	pub(in super::super) fn expiry_scan_drain(&self) -> ExpiryScan {
		ExpiryScan {
			start: 0,
			width: self.data.eviction.order.len(),
			now: self.cache.pool().now(),
			max_ticks: self.cache.pool().expiry_ticks(),
			gc: true,
		}
	}

	#[cfg(test)]
	pub(in super::super) fn date_cache_accesses(&self, now: u64) {
		let c = &self.data;
		for slot in c.lookup.values() {
			slot.group.cache_accessed_tick(Some(now));
		}
	}

	/// Whether an expiry scan would change observable track state.
	///
	/// Mirrors [`Self::evict_expired_scan`]'s walk exactly, stop rule included: a memo
	/// that scanned further would report work the scan itself will not do.
	pub(in super::super) fn expiry_mutation_due(&self, scan: ExpiryScan) -> bool {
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
	pub(in super::super) fn expire_closed(&self, scan: ExpiryScan) {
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
	pub(in super::super) fn evict_expired_scan(&mut self, scan: ExpiryScan) {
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
	pub(super) fn compact_arrival(&mut self) {
		let c = &mut self.data;
		if c.arrival.len() > 2 * c.lookup.len() + EVICT_SLACK {
			let lookup = &c.lookup;
			c.arrival
				.retain(|entry| lookup.get(&entry.key).is_some_and(|slot| slot.stamp == entry.stamp));
		}
	}

	/// The arrival entries at or after position `at`.
	pub(super) fn arrivals_from(&self, at: usize) -> vec_deque::Iter<'_, Arrived> {
		let start = self.data.arrival.partition_point(|entry| entry.at < at);
		self.data.arrival.range(start..)
	}

	/// Whether `(key, stamp)` names the currently cached incarnation.
	pub(super) fn is_current(&self, key: u64, stamp: u32) -> bool {
		self.data.lookup.get(&key).is_some_and(|slot| slot.stamp == stamp)
	}

	/// Whether `key` is the live edge, which eviction and expiry never take
	/// while a producer remains.
	pub(super) fn protects(&self, key: u64) -> bool {
		!self.outcome.is_released() && Some(key) == self.data.latest_group
	}

	/// Whether eviction, shedding, and expiry pass over group `key`: the live edge, or a group
	/// a fill holds for a reader that has yet to take it.
	pub(super) fn spares(&self, key: u64) -> bool {
		self.protects(key) || self.fill_held(key)
	}

	/// Whether a fill holds group `key` for a reader that still wants it next, and the pool's
	/// holds fit its capacity beside the pins. A reader taking it, moving on, or leaving
	/// updates the fill at once, and the hold here only once its handler looks again, so what
	/// nobody wants next is never spared meanwhile. Past the capacity, a held group is evicted
	/// like any other, so holds never keep the pool past it.
	pub(super) fn fill_held(&self, key: u64) -> bool {
		let holders = self.data.fill_holds.holders(key);
		!holders.is_empty() && self.cache.pool().holds_fit() && {
			let fills = self.data.fills.read();
			holders.iter().any(|id| fills.holds_for(*id, key))
		}
	}

	/// Pin or unpin the groups whose hold changed.
	pub(super) fn pin_held(&self, flips: Vec<held::Flip>) {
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
	pub(in super::super) fn hold_fill(
		&mut self,
		id: u64,
		accepted: Option<u64>,
		awaiting: Option<(ops::Range<u64>, Order)>,
	) {
		let flips = self.data.fill_holds.set(id, accepted, awaiting);
		self.pin_held(flips);
	}

	/// Fill `id` holds nothing any more.
	pub(in super::super) fn release_fill(&mut self, id: u64) {
		let flips = self.data.fill_holds.release(id);
		self.pin_held(flips);
	}

	/// Mark every copy of the group at `key` with `mark`, or stop, if it is still that
	/// incarnation.
	fn mark_kept(&self, (key, stamp): kept::Key, mark: cache::Mark, on: bool) {
		if let Some(slot) = self.data.lookup.get(&key).filter(|slot| slot.stamp == stamp) {
			for group in slot.copies() {
				group.cache_mark(mark, on);
			}
		}
	}

	/// Whether pressure passes over group `key` at incarnation `stamp`: a consumer pins it, or
	/// the track's floor keeps it while the floor is spared.
	fn kept(&self, key: u64, stamp: u32) -> bool {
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
	pub(super) fn pin(&mut self, groups: (ops::Bound<u64>, ops::Bound<u64>)) -> Option<u64> {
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
	pub(in super::super) fn unpin(&mut self, id: u64) {
		let c = &mut self.data;
		for key in c.pins.remove(id) {
			self.mark_kept(key, cache::Mark::Pinned, false);
		}
	}

	/// The live edge moved past group `demoted`: admit it to the floor if the track keeps one
	/// and its session's budget fits it, then drop the floor's oldest groups once the ones after
	/// them span the floor alone. The floor is the pool's for a local track, clamped by the
	/// retention.
	fn floor_moved(&mut self, demoted: u64) {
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
	pub(in super::super) fn release_floor(&mut self) {
		let c = &mut self.data;
		for key in c.floor.take() {
			self.mark_kept(key, cache::Mark::Floor, false);
		}
	}

	/// How many groups the floor keeps.
	#[cfg(test)]
	pub(super) fn floor_len(&self) -> usize {
		self.data.floor.len()
	}

	/// Publishing ended: drop the ingress scope, whose session a reader still draining the
	/// track must not keep open. The groups already written keep their own meters.
	pub(super) fn release_ingress(&mut self) {
		self.data.ingress = stats::Scope::default();
		self.data.ingest = stats::Ingest::default();
	}

	/// Meter ingress against `scope`, whose live groups sample one timeline for the track.
	pub(super) fn attach_ingress(&mut self, scope: stats::Scope) {
		self.data.ingest = scope.ingest();
		self.data.ingress = scope;
	}

	/// No producer remains: stop protecting the live edge, so the pool's idle expiry
	/// reclaims every group once readers stop touching it, and a stale consumer can't
	/// pin the cache (and its frame buffers) forever.
	pub(super) fn close_cache(&mut self) {
		self.cache.end_largest();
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
	pub(super) fn tear_down(&mut self, err: Error) -> (Option<Position>, OpenGroups) {
		self.cache.record_reset();
		self.release_ingress();
		// Nothing arrives after this to take a lent head.
		*self.data.copies.lent.get_mut().unwrap_or_else(PoisonError::into_inner) = Lent::default();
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

	/// A fetched slot can share its key with a prior live departure.
	fn remove_live(&mut self, key: u64) {
		if self.data.visible.remove(&key) {
			self.data
				.stamps
				.get_mut()
				.unwrap_or_else(PoisonError::into_inner)
				.remove(&key);
		}
	}

	/// Take `key` out of the cache, along with its checked span.
	pub(super) fn remove_slot(&mut self, key: u64) -> Option<Slot> {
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
			&& let Some(run) = self.data.drops.cover(above).filter(|run| run.start == above)
		{
			self.rearm_drops(run);
		}
		self.cache.spans().remove(key);
		Some(slot)
	}

	/// Record that this track's own publisher produced `key`, live or as a fill answered, so
	/// skipping what a handle left unclaimed never takes it, cached or not.
	pub(in super::super) fn record_produced(&mut self, key: u64) {
		if let Some(end) = key.checked_add(1) {
			self.record_settled(key..end);
		}
	}

	/// Record that this track's own publisher produced or dropped `groups`, so a later append
	/// or released handle never skips them, even once the cache forgets the drop.
	pub(super) fn record_settled(&mut self, groups: ops::Range<u64>) {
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
	pub(super) fn fold_arrivals(&mut self, now: crate::clock::Instant) {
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

	/// Bill the lost groups to the pool, after any change to them.
	pub(super) fn bill_lost(&mut self) {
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
	pub(super) fn shed_lost(&mut self, cap: u64) -> u64 {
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
	pub(super) fn bill_arrivals(&mut self) {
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
	pub(super) fn shed_arrivals(&mut self, cap: u64) -> u64 {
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

	/// How long a missing live group is waited for, from the max delay the track's
	/// subscribers ask for, bounded by the max age, or [`ledger::GRACE`] when neither bounds
	/// it, so every hole on a wire that never names a start is given up in finite time: for as
	/// long as it takes on a local track or a copy whose wire names every start. The one timer
	/// the tail, the arrivals, and a reader's misses all wait by.
	pub(in super::super) fn arrival_grace(&self) -> Duration {
		if self.data.upstream.proven || !self.data.upstream.anchors.received() {
			return Duration::MAX;
		}
		let max_delay = clamp_max_delay(self.subscriptions.lock().max_delay(), self.max_age_bound());
		ledger::grace(max_delay)
	}

	/// Refuse a request nobody published, waking the subscribes waiting on it. No producer
	/// ever wrote to it, so there is nothing to tear down, but a fill answered before the
	/// refusal may have cached the live edge, which nothing protects anymore.
	pub(super) fn reject(&mut self, refusal: Refusal) {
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
}

impl<B> State<B> {
	/// A fill without publisher metadata needs provisional info for the cache only.
	fn install(&mut self, info: Option<Info>) {
		#[cfg(debug_assertions)]
		if let (Some(check), Some(info)) = (self.reuse.get(), &info) {
			check.info(info);
		}
		let info = info.unwrap_or_else(|| Info::default().with_max_age(None));
		self.cache.set_publisher(info.priority);
		// A replaced max age moves every parked read's budget.
		if self.info.replace(info).is_some() {
			self.cache.record_reset();
			self.cache.wakes().wake_all();
		}
	}
}

impl TrackState {
	/// Create the shared state for a track under `broadcast`, along with the cache
	/// account it and its groups charge into.
	///
	/// The account holds a [`kio::Weak`] back to this state: a group must be able to
	/// settle the track's eviction debt as it writes, but the track owns its cached
	/// groups, so anything stronger would make the pair immortal.
	pub(super) fn spawn(broadcast: Arc<broadcast::Info>, meta: bool) -> kio::Producer<Self> {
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
	pub(super) fn new_group(&self, info: group::Info, track: Info, live: bool) -> group::Fresh {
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
	pub(super) fn advance(&mut self, key: u64, answers: bool) {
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
	pub(in super::super) fn deferred(&mut self) -> Deferred {
		Deferred(std::mem::take(&mut self.data.deferred))
	}

	/// One past every key this track holds, or 0 on an empty track: where the live edge
	/// stands against the end. No key exceeds the reserved `u64::MAX`, so it never overflows.
	pub(super) fn next_key(&self) -> u64 {
		self.data.max_key.map_or(0, |max| max + 1)
	}

	/// The copy of the feed's `key` that still answers from `frame_start`, if any.
	///
	/// A dead (aborted or evicted) copy holds nothing, and neither does one that starts
	/// above `frame_start`: it cannot answer a request from there. A fetched backfill never
	/// holds the key against the feed: subscribers read only the feed's groups.
	pub(super) fn holding_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.data.lookup.get(&key).filter(|slot| slot.visible)?;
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
				#[cfg(feature = "_archive")]
				expires: None,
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
		if visible || replaced.as_ref().is_some_and(|slot| slot.visible) {
			let stamps = self.data.stamps.get_mut().unwrap_or_else(PoisonError::into_inner);
			stamps.remove(&key);
			if visible && let Some(stamp) = group.timestamp() {
				stamps.insert(key, stamp);
			}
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

	/// Count `group` as content now that its first frame opened or it finished, if it
	/// still holds its slot: wake the reads it succeeds. Returns whether an answer or the
	/// edge waits on it, which the caller shows with [`Self::shown`] under the write lock.
	///
	/// Takes the read lock so a group starting wakes only the reads it can move, not every
	/// reader parked on the track.
	pub(in super::super) fn reveal(&self, group: &group::Handle) -> bool {
		let key = group.start;
		match self.data.lookup.get(&key) {
			Some(slot) if slot.visible && slot.group.is_clone(group) && !slot.group.is_aborted() => {}
			_ => return false,
		}
		// A multi-range reader may skip the nearer group that limits wake_landed.
		let mut stamps = self.data.stamps.write().unwrap_or_else(PoisonError::into_inner);
		let stamp = group.timestamp();
		if let Some(stamp) = stamp {
			stamps.insert(key, stamp);
		}
		drop(stamps);
		if stamp.is_some() {
			self.cache.record_change(key);
		}
		self.wake_landed(key);
		matches!(self.data.upstream.feed, Feed::Answered { from } if key >= from)
			|| self.data.upstream.edge == (EdgeSource::FirstGroup { shown: false })
	}

	/// Wake the reads a group landing at `key` succeeds.
	pub(super) fn wake_landed(&self, key: u64) {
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
		let oldest = self.data.lookup.first_key_value().map_or(key, |(oldest, _)| *oldest);
		self.cache.wakes().landed(below, key, oldest);
	}

	/// Content at `key` became readable: an answer waiting on it now shows, and so does the
	/// edge of a copy that learns it from its first group.
	pub(in super::super) fn shown(&mut self, key: u64) {
		if let EdgeSource::FirstGroup { shown } = &mut self.data.upstream.edge {
			*shown = true;
		}
		if let Feed::Answered { from } = self.data.upstream.feed
			&& key >= from
		{
			self.go_live(Some(from));
		}
	}

	/// Admit a freshly-created group: settle eviction debt first (so the newcomer
	/// can never be a victim of the very write that created it), insert it, then
	/// expire idle groups.
	pub(super) fn commit_group(&mut self, group: &group::Handle, placement: Placement) {
		self.charge_debt();
		self.insert_group(group, placement);
		self.evict_expired();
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
	pub(in super::super) fn charge_debt(&mut self) {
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
	pub(super) fn charge_dropped(&mut self) {
		let written = self.cache.take_written();
		let pool = self.cache.pool().clone();
		self.pay_written(&pool, written);
		if self.data.eviction.debt > 0 {
			pool.reclaim_held();
		}
	}

	/// Accrue the debt `written` bytes owe and pay what one write may.
	pub(super) fn pay_written(&mut self, pool: &cache::Pool, written: u64) {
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
	pub(in super::super) fn reclaim(&mut self, share: u64) -> u64 {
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
	pub(super) fn oldest_is_stale(&self, pool: &cache::Pool) -> bool {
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
	pub(super) fn pay_debt(&mut self, pool: &cache::Pool, cap: u64, payment: Payment) -> u64 {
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
	pub(super) fn joins_refresh(&self) -> bool {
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
	pub(in super::super) fn shed_edge_taken(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_taken();
		}
	}

	/// Shed every frame of the live edge queued at its `moves`th move, read or not, and abort
	/// each copy still receiving a frame, which cannot be shed: the session is past its budget
	/// with no frame its readers took left to shed.
	pub(in super::super) fn shed_edge_all(&mut self, moves: u64) {
		for group in self.edge_copies(moves) {
			group.shed_all();
		}
	}

	/// The copies of the live edge its session queued at its `moves`th move, if it is still
	/// the edge.
	pub(in super::super) fn edge_copies(&self, moves: u64) -> impl Iterator<Item = &group::Handle> {
		self.data
			.latest_group
			.filter(|latest| self.cache.edge_is(moves) && self.protects(*latest))
			.and_then(|latest| self.data.lookup.get(&latest))
			.into_iter()
			.flat_map(Slot::copies)
	}

	/// Shed up to `excess` bytes of the live edge's older frames, keeping the newest of an
	/// open group: the session is past its budget with no other live edge left to shed.
	pub(in super::super) fn shed_edge(&mut self, excess: u64) {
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

	/// Group `key` once cached, `None` once the feed starts past it or ends before it,
	/// and pending while it still may land.
	pub(super) fn landing(&self, key: u64) -> Poll<Option<group::Consumer>> {
		if let Some(slot) = self.data.lookup.get(&key)
			&& slot.serves_end()
		{
			return Poll::Ready(Some(slot.serving().consume()));
		}
		match self.data.upstream.start.key().is_some_and(|start| start > key)
			|| self.final_key().is_some_and(|fin| fin <= key)
		{
			true => Poll::Ready(None),
			false => Poll::Pending,
		}
	}

	/// A live group, or a verdict from its arrival record, independent of stream order:
	/// the error it was given up with, or `None` once it is gone or never coming.
	pub(super) fn poll_arrival(
		&self,
		key: u64,
		now: crate::clock::Instant,
		grace: Duration,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		if let Poll::Ready(Some(group)) = self.landing(key) {
			return Poll::Ready(Ok(Some(group)));
		}
		if let Some(err) = self.given_up(key) {
			return Poll::Ready(Err(err));
		}
		if self.landing(key).is_ready()
			|| key
				.checked_add(1)
				.is_some_and(|end| self.data.production.arrivals.covers(key..end))
			|| self
				.data
				.production
				.arrivals
				.folds_at(key, grace)
				.is_some_and(|at| at <= now)
		{
			return Poll::Ready(Ok(None));
		}
		self.cache.wakes().watch_arrival(key, waiter);
		Poll::Pending
	}

	/// Whether a group in `groups` may still land from the live feed, by the rule
	/// [`Self::poll_arrival`] applies: not accounted for, not dropped, within the feed, and
	/// in a gap a later arrival opened less than `grace` ago, or that nothing later opened.
	/// Below the first arrival only when the feed was asked to start lower, as `floor` says.
	/// With `delivered`, only a group it lacks counts. Parks `waiter` until the gap folds. A
	/// copy whose wire names every start waits however long `grace` would have given up.
	pub(super) fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		let c = &self.data;
		let grace = match c.upstream.proven {
			true => Duration::MAX,
			false => grace,
		};
		self.find_landable(groups, floor, grace, |open, folds| {
			if delivered.is_some_and(|delivered| delivered.covers(open)) {
				return None;
			}
			if let Some(at) = folds {
				self.cache.watch_wall(at, waiter);
			}
			Some(())
		})
		.is_some()
	}

	/// The first `f` answers of the runs of `groups` that may still land from the live
	/// feed, lowest first, by the rule [`Self::may_land`] applies.
	pub(super) fn find_landable<R>(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		mut f: impl FnMut(ops::Range<u64>, Option<crate::clock::Instant>) -> Option<R>,
	) -> Option<R> {
		let start = match floor {
			true => groups.start,
			false => groups.start.max(self.data.production.arrivals.lowest()?),
		};
		let start = start
			.max(self.data.upstream.start.key().unwrap_or(0))
			.max(self.unproven());
		let end = groups.end.min(self.final_key().unwrap_or(u64::MAX));
		let now = self.cache.pool().now_wall();
		for (gap, opened) in self.data.production.arrivals.gaps(start..end) {
			let folds = opened.and_then(|opened| opened.checked_add(grace));
			if folds.is_some_and(|folds| now >= folds) {
				continue;
			}
			let found = self.data.drops.map.gaps(&gap).find_map(|open| {
				self.data
					.eviction
					.lost
					.not_dropped(&open)
					.flat_map(|open| self.outside_spans(open))
					.find_map(|open| f(open, folds))
			});
			if found.is_some() {
				return found;
			}
		}
		None
	}

	/// When the grace folds for the lowest key of `keys` the live feed has not accounted for
	/// a reader under `drift`: not arrived, without a verdict settling it, before the track's
	/// end, and in a gap whose grace has not folded. A stale verdict that does not settle the
	/// reader is no verdict: it asks the group again, and only the answer, in `misses`, counts.
	/// `None` with none left. Unlike [`Self::find_landable`], a key below where the feed starts
	/// counts.
	pub(super) fn unaccounted(
		&self,
		keys: ops::Range<u64>,
		drift: &Drift,
		grace: Duration,
		misses: Option<&miss::Misses>,
	) -> Option<Option<crate::clock::Instant>> {
		let end = keys.end.min(self.final_key().unwrap_or(u64::MAX));
		let now = self.cache.pool().now_wall();
		for (gap, opened) in self.data.production.arrivals.gaps(keys.start.max(self.unproven())..end) {
			let folds = opened.and_then(|opened| opened.checked_add(grace));
			if folds.is_some_and(|folds| now >= folds) {
				continue;
			}
			let open = match misses {
				Some(misses) => misses.unanswered(self, gap, drift),
				None => miss::unsettled(self, gap, drift),
			};
			if !open.is_empty() {
				return Some(folds);
			}
		}
		None
	}

	/// The end of what the arrivals forgot to stay within their bound: a group below it they
	/// do not cover may have arrived already, so a reader asks for it rather than wait on the
	/// live feed, which delivers each group once.
	pub(super) fn unproven(&self) -> u64 {
		self.data.production.arrivals.forgotten().unwrap_or(0)
	}

	/// The runs of `groups` and `window` a key-order reader still waits for, lowest first,
	/// giving the first `Some` of `f` over them: groups only a subscription owes, so a received
	/// copy's live feed may still land them. Not a group accounted for by its arrivals (since
	/// evicted or aborted), dropped, outside the feed, or in a gap its grace stopped waiting
	/// for. A track's own publisher owes every key it has not produced, skipped, or dropped
	/// while a [`Requests`] handle may still create it, until it finishes: a relayed reader
	/// waits on the same key, so a direct one does too. Without a handle, only appends
	/// produce, and they skip what they pass.
	pub(super) fn owed<R>(
		&self,
		groups: ops::Range<u64>,
		window: &Window,
		mut f: impl FnMut(ops::Range<u64>) -> Option<R>,
	) -> Option<R> {
		if self.outcome.is_released() || !self.readable() {
			return None;
		}
		let asked = match self.data.upstream.anchors.received() {
			// A start still pending at no floor waits on SUBSCRIBE_START: groups arrive newest
			// first, so the feed may start below the first to arrive.
			true => self.data.upstream.start.key().is_some() || self.data.upstream.start == FeedStart::Pending(None),
			false if self.final_key().is_none() && self.fills_fetches() => true,
			false => return None,
		};
		self.find_landable(groups, asked, self.arrival_grace(), |open, _| {
			let mut from = open.start;
			while let Some(run) = window.clip(from..open.end) {
				from = run.end;
				if let Some(found) = f(run) {
					return Some(found);
				}
			}
			None
		})
	}

	/// Record the declared first key of the live feed, replacing any earlier
	/// declaration: the signal is scoped to the current subscription's demand,
	/// which may legitimately move in either direction. `None` clears it (the
	/// demand dropped to the live edge, whose floor is unknown until declared).
	///
	/// A declared start asks the feed for every group from it, so a gap in the arrivals at
	/// or above it, and a pending tail above the last arrival, is waited for a fresh grace:
	/// the feed may only now be sending it.
	pub(super) fn set_start(&mut self, start: FeedStart) {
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
	pub(super) fn refresh_tail(&mut self, now: crate::clock::Instant) {
		if let Some(tail) = self.outcome.end_mut().and_then(|end| end.tail.pending_mut()) {
			*tail = now;
		}
	}

	/// Record the exclusive end, rejecting a second end, one that would orphan
	/// already-produced groups, or one inside a group that already holds a frame past it.
	/// A mid-group end caps that group, so no later write can land past it either.
	pub(super) fn set_end(&mut self, end: Position) -> Result<()> {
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
	pub(super) fn finish_local(&mut self) -> Result<()> {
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
	pub(super) fn settled_edge(&self) -> u64 {
		let next = self.next_key();
		self.own_dropped_end(next).map_or(next, |end| end.max(next))
	}

	/// One past the highest group at or past `from` this track's own publisher gave up with
	/// [`Requests::drop_groups`]. Those drops at or above `appended` are in `produced` (see
	/// [`Self::record_settled`]), and a local track keeps every drop at or above its edge (see
	/// [`Self::kept_drops`]).
	pub(super) fn own_dropped_end(&self, from: u64) -> Option<u64> {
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
	pub(super) fn refuse_dropped_past(&self, end: Position) -> Result<()> {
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
	pub(super) fn declare(&mut self, end: Position, tail: TailState, settled: bool) -> Result<()> {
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
}

impl<B> State<B> {
	/// The declared end's position.
	pub(super) fn declared(&self) -> Option<Position> {
		self.outcome.end().map(|end| end.at)
	}

	/// The first group the end excludes whole: one past the last group that may exist.
	pub(super) fn final_key(&self) -> Option<u64> {
		self.declared().and_then(Position::final_key)
	}

	/// How a read that took every group it will get ends, capped before `cap` (exclusive, `None`
	/// for no cap): cleanly, unless a drop, or an abort before the end settled, cut the track off
	/// below the cap, when it ends with that cut's error. A read the cut leaves whole, such as a
	/// fetch of history below a drop, ends as if the track had.
	pub(super) fn read_end(&self, cap: Option<u64>) -> Result<()> {
		match self.outcome.cut() {
			Some((edge, err)) if cap.is_none_or(|cap| cap > edge) => Err(err),
			_ => Ok(()),
		}
	}

	/// [`Self::final_key`], or the edge a drop froze: no group at or past it may exist.
	pub(super) fn limit_key(&self) -> Option<u64> {
		match self.outcome {
			Outcome::Dropped { edge, .. } => Some(edge),
			_ => self.final_key(),
		}
	}
}

impl TrackState {
	/// Cap a new group the end cuts, so it never holds a frame past the end.
	pub(super) fn cap(&self, group: &group::Handle) -> Result<()> {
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
	pub(super) fn is_complete(&self) -> bool {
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
	pub(super) fn awaits_time_answer(&self, window: &Window) -> bool {
		(window.asks().next().is_some() && self.probes_ended()) || self.tail_asks_of(window).next().is_some()
	}

	/// [`Self::tail_asks`], when `window` reads the final group whichever it is: a live join
	/// waits to learn it, or a range stays open over the last time below the end.
	pub(super) fn tail_asks_of(&self, window: &Window) -> impl Iterator<Item = u64> + use<> {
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
	pub(super) fn unknown_tail(&self) -> Option<u64> {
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
	pub(super) fn tail_asks(&self) -> impl Iterator<Item = u64> + use<> {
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

	/// Keep which of [`Self::tail_asks`] `starts` answers: a copy that ended learns its final
	/// group once, as a cold one does, where another answer stands only while a reader asks.
	pub(super) fn answer_tail(&mut self, starts: &BTreeMap<u64, TimeStart>) {
		let answered: Vec<u64> = (self.tail_asks())
			.filter(|time| (starts.get(time)).is_some_and(|start| start.containing(*time).is_some()))
			.collect();
		// One below the largest is never asked again, so an upstream naming ever later ones holds none.
		let largest = self.cache.largest().map_or(0, |largest| largest.group);
		let kept = &mut self.data.upstream.tail_answered;
		kept.extend(answered);
		*kept = kept.split_off(&largest);
	}

	/// Whether a bounded window reads from the cache: whenever readers may, and on a copy no
	/// subscription feeds, whose groups in the window are the groups themselves however old
	/// its live edge is. An open window still waits for the feed.
	pub(super) fn serves_bounded(&self, window: &Window) -> bool {
		self.readable() || self.data.upstream.fed.is_none() && window.end().is_some()
	}

	/// Whether the live edge reached `fin`, counting a gap up to it that was wholly given up
	/// (skipped or dropped), or a received copy's tail decides it instead: what it still
	/// misses up to `fin` is waited for only while the subscription owes it.
	pub(super) fn reaches(&self, fin: u64) -> bool {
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
	pub(super) fn largest_settled(&self) -> bool {
		let filled = match &self.outcome {
			Outcome::Ending(end) => (end.at.final_key()).is_some_and(|fin| self.reaches_from(self.next_key(), fin)),
			_ => true,
		};
		self.is_complete() && filled && !self.cache.largest_open()
	}

	/// Ready while no reader waits on this copy's upstream to name its final group, which may
	/// raise the largest past [`Self::largest_settled`].
	pub(super) fn poll_tail_unasked(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.unknown_tail() {
			Some(last) => self.subscriptions.lock().poll_unasked(last, waiter),
			None => Poll::Ready(()),
		}
	}

	/// Whether a group below `fin` the wire subscription still owes has yet to arrive.
	/// Only such a hole holds readers, so a tail with nothing missing ends them at once.
	pub(super) fn awaits_tail(&self, fin: u64) -> bool {
		// Nothing arrives after an abort, so a hole left then is final.
		self.outcome.aborted().is_none() && self.owes(fin)
	}

	/// Whether the tail misses a key from where the feed starts up to `fin` that is
	/// still worth waiting for; see [`Self::tail_deadline`].
	pub(super) fn owes(&self, fin: u64) -> bool {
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
	pub(super) fn tail_deadline(&self, fin: u64) -> Option<Option<crate::clock::Instant>> {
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
	pub(super) fn fed_tail_deadline(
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
	pub(super) fn tail_floor(&self) -> u64 {
		match self.data.upstream.start {
			FeedStart::Pending(None) => 0,
			start => start.key().or(self.data.production.arrivals.lowest()).unwrap_or(0),
		}
	}

	/// Wake `waiter` when a received copy's declared end stops waiting for its tail.
	pub(super) fn watch_tail(&self, waiter: &kio::Waiter) {
		if let Some(Some(at)) = self.final_key().and_then(|fin| self.tail_deadline(fin))
			&& self.cache.pool().now_wall() < at
		{
			self.cache.watch_wall(at, waiter);
		}
	}

	/// Whether the declared end is reached, the pending tail owes nothing below it, and
	/// every cached slot below it settled ([`Slot::is_settled`]), so nothing the end
	/// promised is still in flight.
	pub(super) fn is_settled(&self) -> bool {
		let Some(fin) = self.final_key() else {
			return false;
		};
		let reached = matches!(self.outcome, Outcome::Sealed(_)) || self.reaches(fin);
		reached && self.cut_below(fin).is_none() && !self.owes(fin) && self.unsettled_below(fin).next().is_none()
	}

	/// The cached slots below `fin` still unsettled ([`Slot::is_settled`]), skipping a key given
	/// up for good, which the end does not wait for whatever copy of it failed.
	pub(super) fn unsettled_below(&self, fin: u64) -> impl Iterator<Item = &Slot> {
		(self.data.lookup.range(..fin))
			.filter(|&(&key, slot)| !slot.is_settled() && self.hole_end(key, true).is_none())
			.map(|(_, slot)| slot)
	}

	/// The lowest key below `fin` in [`Eviction::cut`] still unresolved, so `fin` cannot settle clean.
	pub(super) fn cut_below(&self, fin: u64) -> Option<u64> {
		self.cut_from().filter(|&key| key < fin)
	}

	/// The lowest key in [`Eviction::cut`] still unresolved: no copy of it since restored every frame
	/// the track promised ([`Self::restores`]), and it was not given up for good. Each step
	/// passes a cached slot or a hole's run.
	pub(super) fn cut_from(&self) -> Option<u64> {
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
	pub(super) fn restores(&self, key: u64) -> bool {
		let frames = group::Bounds {
			start: 0,
			end: self
				.declared()
				.filter(|at| at.group == key && at.frame != 0)
				.map(|at| at.frame),
		};
		(self.data.lookup.get(&key)).is_some_and(|slot| slot.copies().any(|copy| copy.finished_holding(frames)))
	}

	/// Move [`Eviction::cut`]'s low end past the keys resolved now, before the cache or the drops
	/// forget what resolved them.
	pub(super) fn retire_cut(&mut self) {
		self.data.eviction.cut = match (self.cut_from(), self.data.eviction.cut.take()) {
			(Some(from), Some(cut)) => Some(from..=*cut.end()),
			_ => None,
		};
	}

	/// Record that the end settled before a write that could reopen it: an abort, a late
	/// group below the end, or a fresh grace for the tail. The clean outcome `closed()` saw
	/// then stands, and a later abort ends readers cleanly. A late group or a wider
	/// subscription is still served; it just cannot turn the outcome into an error.
	pub(super) fn latch_settled(&mut self) {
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
	pub(super) fn resume_position(&self) -> Option<Position> {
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
	pub(super) fn set_idle(&mut self) {
		self.data.ingest.stop();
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
			EdgeSource::FirstGroup { shown } => *shown = false,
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
	pub(super) fn set_live(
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
	pub(super) fn set_live_ahead(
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
	pub(super) fn report_answer(&self, largest: Option<Position>, finished: Option<bool>) {
		if let (Some(largest), Some(finished)) = (largest, finished) {
			self.cache
				.report_largest(largest, finished, self.skipped(largest.group));
		}
	}

	/// [`Self::set_live`] for an answer with no Largest, where the first group the feed
	/// sent, `first`, stands in for it. A group says nothing of how far the route's feed
	/// reaches, so the cache is not judged against it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn set_live_from(&mut self, first: Position, start: Option<u64>) {
		self.answered(Some(first), start, true);
	}

	/// An idle copy's route answered behind what its ended feed left in the cache: no
	/// Largest while the copy held an object, or a Largest before the newest one it held.
	/// The cache is likely another track, so it is dropped rather than served while the
	/// copy fails.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn judge(&mut self, largest: Option<Position>) -> Result<()> {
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
		self.data.eviction.departed.clear();
		self.data
			.stamps
			.get_mut()
			.unwrap_or_else(PoisonError::into_inner)
			.clear();
		self.data.eviction.departed_edge = None;
		self.data.eviction.departed_whole = None;
		Err(err)
	}

	/// The newest group an idle copy still shows from its ended feed. Judged by what
	/// survived: the cancel that idled the copy resets the group in flight.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn idle_cached(&self) -> Option<u64> {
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
	pub(super) fn answered(&mut self, largest: Option<Position>, start: Option<u64>, reaches: bool) {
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
	pub(super) fn shows(&self, key: u64) -> bool {
		self.data.lookup.range(key..).any(|(_, slot)| slot.is_shown())
	}

	/// The newest live group the cache holds, and the number of frames it has so far.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn newest(&self) -> Option<(u64, u64)> {
		let (key, slot) = self.live(..).rev().find(|(_, slot)| slot.group.is_started())?;
		Some((*key, slot.group.frame_count() as u64))
	}

	/// The largest position the cache holds: the newest live group's last frame (its head,
	/// while it has none).
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn largest(&self) -> Option<Position> {
		self.newest().map(|(group, frames)| Position {
			group,
			frame: frames.saturating_sub(1),
		})
	}

	pub(super) fn poll_finished(&self) -> Poll<Result<Position>> {
		if let Some(end) = self.declared() {
			Poll::Ready(Ok(end))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	pub(super) fn modify(producer: &kio::Producer<Self>) -> Result<kio::Mut<'_, Self>> {
		producer
			.write()
			.map_err(|r| r.outcome.aborted().cloned().unwrap_or(Error::Dropped))
	}

	/// [`Self::modify`] for a fill, which may still write the history of a track whose last
	/// producer left while its handlers serve it (see [`fill::FillState::serves_history`]). Judged
	/// under the track's lock, which ending that history takes too.
	pub(super) fn modify_fill(producer: &kio::Producer<Self>) -> Result<kio::Mut<'_, Self>> {
		let state = producer.write_any();
		if producer.is_closed() && !state.serves_history() {
			return Err(state.outcome.aborted().cloned().unwrap_or(Error::Dropped));
		}
		Ok(state)
	}

	/// Whether the cache still holds a group a reader could take, which keeps a closed track in
	/// its broadcast for later lookups. Newest first, where one most likely survives.
	pub(in super::super) fn holds_groups(&self) -> bool {
		self.data.lookup.values().rev().any(|slot| !slot.is_aborted())
	}

	/// Whether this copy answers `subscription` whole from what it holds, with nothing to fill it:
	/// an [exact bounded](Subscription::exact_bounded) read whose every group up to each range's
	/// end, or the track's declared end, it holds whole or knows was never produced. Walks only
	/// the groups held and the runs given up, so a wide range costs no more than the cache holds.
	pub(in super::super) fn holds_read(&self, subscription: &Subscription) -> bool {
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
					at = match self.data.lookup.get(&at).filter(|slot| slot.holds_whole()) {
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
	pub(in super::super) fn delivers(&self, subscription: &Subscription) -> bool {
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
	pub(in super::super) fn retained(&self) -> bool {
		self.serves_history() || (self.minted() && self.holds_groups())
	}

	/// Whether the track's handlers still fill its history once its last producer left.
	pub(in super::super) fn serves_history(&self) -> bool {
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
	pub(super) fn poll_outcome(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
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
	pub(super) fn settle(poll: Poll<std::result::Result<Result<()>, kio::Ref<'_, Self>>>) -> Poll<Result<()>> {
		Poll::Ready(match ready!(poll) {
			Ok(outcome) => outcome,
			Err(closed) if closed.is_complete() => Ok(()),
			Err(closed) => Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped)),
		})
	}

	/// Reclaim group `key` at once, which its producer gave up for now: a reader owed it
	/// misses it now rather than once a scan reclaims it, and a reader that judged it
	/// cached would otherwise pass over it unread. A copy held on it may still take the
	/// group, so it stays until the last [`Hold`] goes.
	pub(in super::super) fn abandon_group(producer: &kio::Producer<Self>, key: u64) {
		if let Ok(mut state) = Self::modify(producer) {
			state.reclaim_abandoned(key);
			// A copy hold can keep a failed live slot in lookup after its stamp stops counting.
			if state
				.data
				.lookup
				.get(&key)
				.is_some_and(|slot| slot.visible && !slot.succeeds())
			{
				let removed = state
					.data
					.stamps
					.get_mut()
					.unwrap_or_else(PoisonError::into_inner)
					.remove(&key)
					.is_some();
				if removed {
					state.cache.record_change(key);
				}
			}
		}
	}

	/// [`Self::reclaim_aborted`] for slot `key` if its copy was given up for now and no copy
	/// held on it may still take the group.
	pub(super) fn reclaim_abandoned(&mut self, key: u64) {
		if !self.data.copies.holds.contains_key(&key) && self.data.lookup.get(&key).is_some_and(Slot::is_abandoned) {
			self.reclaim_aborted(key);
		}
	}

	/// Give up `copy` of group `key`, whose stream this side's transport evicted, returning
	/// whether the track cached it there. With no other copy left serving the key, the group is
	/// lost to the cache as when the pool's debt evicts it, so a reader yet to take it asks for
	/// it again or is told it was given up, rather than reading past it.
	#[cfg(feature = "async")]
	pub(in super::super) fn evict_received(producer: &kio::Producer<Self>, key: u64, copy: &group::Handle) -> bool {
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
	pub(in super::super) fn skip_group(producer: &kio::Producer<Self>, key: u64) {
		if let Some(end) = key.checked_add(1) {
			Writer(producer, None).skip_received(key..end);
		}
	}

	/// Abort shared track state without extending its publisher lifetime.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn abort(producer: &kio::Producer<Self>, err: Error) -> Result<()> {
		commit_abort(Self::modify(producer)?, err, None).abort();
		Ok(())
	}

	pub(super) fn content_for_copy(&self, key: u64) -> Result<Option<Arc<group::Content>>> {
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
	pub(in super::super) fn insert_group_request(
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
}

impl TrackState {
	/// Store a flight a [`FillGroups`] answered: a copy of group `key` of its own, from the
	/// frame its riders start at, which the cache never serves in place of its cached copy.
	pub(in super::super) fn insert_flight(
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

	/// The copy of its group `reader` rides at its frame, furthest along of those that admit
	/// it (see [`group::Handle::admits`]), and whether it is a flight rather than a cached
	/// copy. When `ahead`, only one further along than the copy it reads, which it hands
	/// over from.
	pub(in super::super) fn ride(&self, reader: &group::Consumer, ahead: bool) -> Option<(group::Handle, bool)> {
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

/// A drift verdict on one key, and what can still move it: see [`TrackState::poll_drift`].
pub(super) struct Drifting {
	pub(super) drifted: bool,
	/// When the wall clock convicts a fresh verdict: its successor's arrival plus the budget.
	pub(super) wall: Option<crate::clock::Instant>,
	/// The highest key the verdict read, `None` when nothing above it bounds the search, so a
	/// group landing anywhere above can move it.
	pub(super) read: Option<u64>,
	pub(super) own_end: bool,
}

#[cfg(all(test, feature = "async"))]
impl Producer {
	/// Why the track gave `key` up, if it did.
	pub(crate) fn refusal(&self, key: u64) -> Option<Error> {
		self.state.read().given_up(key)
	}

	/// Whether repeating `hole` on `groups` costs one comparison.
	pub(crate) fn repeats(&self, groups: ops::Range<u64>, hole: Hole) -> bool {
		self.state.read().repeats(&groups, &hole)
	}

	/// How many copies of `key` still arriving other streams wait on.
	pub(crate) fn waiting_on(&self, key: u64) -> usize {
		(self.state.read().data.copies.holds.get(&key)).map_or(0, Vec::len)
	}
}
