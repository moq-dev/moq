use super::*;

impl TrackState {
	/// Stop serving fills once the last producer left, under the track's lock (then the fills'
	/// lock, as everywhere), so a reader the same change wakes finds no handler to wait on.
	pub(in crate::model::track) fn release_fills(&mut self) {
		self.data.fills.lock().release();
	}

	/// Whether only its upstream says which group is the oldest here: a lite-07 copy whose
	/// session may still ask, until its end is reached with its tail settled. A publisher may
	/// answer a range as late as the track's end, so an end alone leaves a live join to its
	/// answer, and a read waits on it for exactly as long as it cannot end.
	pub(in crate::model::track) fn awaits_oldest(&self) -> bool {
		matches!(self.data.upstream.edge, EdgeSource::Answer { .. })
			&& match &self.outcome {
				Outcome::Open => true,
				Outcome::Ending(_) => !self.is_complete(),
				Outcome::Sealed(_) | Outcome::Dropped { .. } | Outcome::Aborted { .. } => false,
			}
	}

	/// Whether a live join ending at `end` waits for this lite-07 copy's upstream to say which group
	/// is the latest: nothing it answered so far follows the live edge that far.
	pub(in crate::model::track) fn awaits_latest(&self, end: Option<u64>) -> bool {
		let answered = matches!(self.data.upstream.edge, EdgeSource::Answer { .. })
			&& !(self.outcome.is_final() || self.declared().is_some())
			&& !self.data.upstream.latest.is_some_and(|latest| latest.covers(end));
		answered || self.awaits_legacy_latest()
	}

	/// Whether a pre-lite-07 live join must wait for a feed wider than the one that first showed a
	/// group. A finite feed is evidence only while it is the current feed, so a later open feed clears
	/// the condition and lets the next produced group settle the join.
	pub(in crate::model::track) fn awaits_legacy_latest(&self) -> bool {
		if !self.bounded_legacy_feed() {
			return false;
		}
		match self.final_key().and_then(|end| end.checked_sub(1)) {
			Some(last) => !self.shows(last),
			None => !self.outcome.is_final(),
		}
	}

	/// Whether this copy saw a finite pre-lite-07 feed after its first group. A cursor that waited
	/// on this condition keeps the marker so completion resolves it from the final live edge.
	pub(in crate::model::track) fn bounded_legacy_feed(&self) -> bool {
		self.data.upstream.bounded_feed_seen && self.data.upstream.bounded_feed_latest.is_some()
	}

	/// Whether this copy's source said where the live feed is; see [`Subscriber::knows_edge`].
	pub(in crate::model::track) fn knows_edge(&self) -> bool {
		let ended = self.outcome.is_final() || self.declared().is_some();
		match self.data.upstream.edge {
			EdgeSource::Cache => true,
			EdgeSource::Answer { answered } => answered || ended,
			EdgeSource::FirstGroup { .. } | EdgeSource::Archive { .. } => self.largest().is_some() || ended,
		}
	}

	/// Whether the largest position known here is the source's own; see
	/// [`Subscriber::vouches_edge`]. Stricter than [`Self::knows_edge`], which an end satisfies
	/// because no feed says more after it: an end bounds the groups without naming the last one.
	pub(in crate::model::track) fn vouches_edge(&self) -> bool {
		match self.data.upstream.edge {
			EdgeSource::Cache => true,
			EdgeSource::Answer { answered } => answered || self.end_proves_edge(),
			EdgeSource::FirstGroup { .. } | EdgeSource::Archive { .. } => {
				self.largest().is_some() || self.end_proves_edge()
			}
		}
	}

	/// Whether the declared end leaves room for nothing past the largest position known here: its
	/// group finished, and no group was ever produced between that group and the end.
	fn end_proves_edge(&self) -> bool {
		let Some(end) = self.final_key() else {
			return false;
		};
		let past = match self.cache.largest() {
			None => 0,
			Some(largest) if self.cache.largest_finished(largest) => self.past_group(largest.group),
			Some(_) => return false,
		};
		self.never_produced(past..end)
	}

	/// A wire copy can place a time from a held span and publisher skips, or an upstream
	/// answer. A reader giving up a key says nothing about where a group started.
	pub(in crate::model::track) fn containing_received(&self, time: u64) -> Containing {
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
			// The group it names may have ended short of the time since.
			return match placed {
				Containing::At(key) if let Some(slot) = self.data.lookup.get(&key) => {
					Containing::At(slot.reached(key, time))
				}
				placed => placed,
			};
		}
		match held {
			None if self.never_produced(0..time.saturating_add(1)) => Containing::Before,
			_ => Containing::Unknown,
		}
	}

	/// Whether the group held at `key` spans `time`, a time past its start: `None` when nothing
	/// held here proves it either way, as in [`Self::containing_received`].
	pub(in crate::model::track) fn spans(&self, key: u64, time: u64) -> Option<bool> {
		let slot = self.data.lookup.get(&key).filter(|slot| slot.places(time))?;
		Some(slot.reached(key, time) == key)
	}

	/// The first key past the group held at `key` that its own End does not give up: its End
	/// once whole, even after the skip its GROUP_END recorded expired, else the next key.
	pub(in crate::model::track) fn past_span(key: u64, slot: &Slot) -> u64 {
		let next = key.saturating_add(1);
		slot.end().map_or(next, |end| end.max(next))
	}

	/// [`Self::past_span`] of group `key`, held here or not.
	pub(in crate::model::track) fn past_group(&self, key: u64) -> u64 {
		let held = self.data.lookup.get(&key);
		held.map_or(key.saturating_add(1), |slot| Self::past_span(key, slot))
	}

	/// Whether the range asked from `time` had no group at or before it: the live feed brings
	/// it none of the range's groups there.
	pub(in crate::model::track) fn answered_empty(&self, time: u64) -> bool {
		(self.data.upstream.time_starts.get(&time))
			.is_some_and(|reported| reported.containing(time) == Some(Containing::Before))
	}

	/// Whether drops, for whatever reason, cover every key in `keys`. An empty run is covered.
	pub(in crate::model::track) fn dropped_cover(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty() || self.data.drops.cover(keys.start).is_some_and(|run| run.end >= keys.end)
	}

	/// Whether skips and final drops, never a stale one, cover every key in `keys`. An empty run
	/// is covered.
	pub(in crate::model::track) fn gone_cover(&self, keys: ops::Range<u64>) -> bool {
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
	pub(in crate::model::track) fn given_up_for(&self, keys: ops::Range<u64>, budget: Duration) -> bool {
		self.gone_cover(keys.clone())
			|| (self.dropped_cover(keys.clone())
				&& (self.data.drops.map.overlapping(&keys))
					.all(|(_, hole)| hole.stale_budget().is_none_or(|stale| budget <= stale)))
	}

	/// Whether fills answer `subscription`, an [exact bounded](Subscription::exact_bounded)
	/// read, so it needs no subscription upstream: it ends within the
	/// [history reached](Self::reached_end), or the track's own publisher serves fetches.
	pub(in crate::model::track) fn reached(&self, subscription: &Subscription) -> bool {
		let starts_within_feed = subscription.start().is_none_or(|start| {
			self.data
				.upstream
				.start
				.key()
				.is_none_or(|feed| start >= feed || subscription.end().is_some_and(|end| end <= feed))
		});
		subscription.exact_bounded()
			&& subscription.end().is_some_and(|end| {
				end > 0
					&& (self.fills_fetches()
						|| (starts_within_feed && self.reached_end().is_some_and(|reached| end <= reached)))
			})
	}

	/// Whether this is a track's own publisher's copy with a fill handler, which answers a
	/// fetch's every miss, past its live edge too. A received copy's handler is its session,
	/// which only an accepted copy is known not to be, and a logical track caches nothing.
	pub(in crate::model) fn fills_fetches(&self) -> bool {
		self.own_publisher() && self.data.fills.read().has_handlers()
	}

	/// Whether this is a track's own publisher's copy, which nothing feeds but its producer.
	pub(in crate::model) fn own_publisher(&self) -> bool {
		!self.data.upstream.anchors.received() && self.minted()
	}

	/// How far this copy was written, rather than reported: its newest group, at the count of
	/// frames committed to it while held, which a teardown taking that group open keeps. See
	/// [`Consumer::written`].
	pub(in crate::model::track) fn written(&self) -> Option<Position> {
		let key = self.data.max_key?;
		let frames = (self.data.lookup.get(&key))
			.and_then(|slot| slot.copies().map(group::Handle::committed).max())
			.unwrap_or(0);
		Some(Position::new(key, frames as u64)).max(self.data.torn)
	}

	/// Where a range from `start`, below `end` when bounded, starts on this copy, the track's
	/// own publisher's, for a reader told of the keys it misses from `reach` (see
	/// [`Window`](crate::model::subscription::Window)). The span of a group held whole below it holds no
	/// other group's start (see [`group::Producer::finish_at`]): a range inside it starts nowhere,
	/// and one reaching past it starts no earlier than its end.
	pub(in crate::model::track) fn source_start(&self, start: u64, reach: u64, end: Option<u64>) -> SourceStart {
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
	/// A range a feed settled is history too, though it held no group.
	pub(in crate::model::track) fn reached_end(&self) -> Option<u64> {
		let c = &self.data;
		let newest = (c.max_key)
			.max(c.newest_produced)
			.max(self.cache.largest().map(|largest| largest.group))
			.max(c.upstream.object_edge.map(|((group, _), _)| group))
			.map(|newest| {
				let whole = c.eviction.departed_whole == Some(newest) || self.whole_group(newest);
				newest.saturating_add(whole.into())
			});
		newest.max(c.upstream.settled.map(|settled| settled.end))
	}

	/// Whether the cache holds group `key` from its first frame through its end.
	pub(super) fn whole_group(&self, key: u64) -> bool {
		(self.covering_group(key, 0)).is_some_and(|group| group.live_first_frame() == Some(0) && group.is_finished())
	}

	/// The upstream publisher's Largest Object, unless a frame or group received since its
	/// report outdates it, even one the cache has since evicted.
	pub(in crate::model::track) fn object_edge(&self) -> Option<(u64, u64)> {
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
	pub(in crate::model::track) fn request(state: &kio::ConsumerPassive<TrackState>) -> Refreshing {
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
	pub(in crate::model::track) fn admit(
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
	/// Whether readers may take from the cache: it reflects the live feed, or the track
	/// reached its end, which makes the cache the whole of it. An end declared but not
	/// reached does not: the groups before it are still to come from the feed.
	pub(in crate::model::track) fn readable(&self) -> bool {
		self.data.upstream.feed.is_live() || self.outcome.is_final() || self.is_complete()
	}

	/// The latest group a live join measures from: the live feed's newest group, produced or
	/// answered. `None` while the cache does not reflect the feed, since an idle copy's
	/// newest group is only what an ended feed left: a start taken then waits, as on an
	/// empty track. An idle copy that ends counts from its newest cached group, or from the
	/// largest its upstream named when no feed brought it any, which a fill then asks for.
	pub(in crate::model::track) fn latest_live(&self) -> Option<u64> {
		let edge = match self.data.upstream.feed {
			Feed::Live { edge, .. } => edge,
			_ => None,
		};
		let floor = self.data.upstream.live_floor.unwrap_or(0);
		let named = || self.cache.largest().filter(|_| self.is_complete());
		(self.data.newest_produced.max(edge))
			.or_else(|| Some(named()?.group))
			.filter(|&latest| self.readable() && latest >= floor)
	}

	/// Where a live join that waited on [`Self::latest_live`] starts. An idle
	/// copy that ended without going live counts from its newest group, which its cache now
	/// holds the whole of, and not from where an earlier feed began.
	pub(in crate::model::track) fn first_live(&self) -> Option<u64> {
		match self.data.upstream.feed {
			Feed::Live { first, .. } => first,
			_ => self.latest_live(),
		}
	}

	/// [`Self::latest_live`], unless this copy's upstream has yet to say where a join starts.
	pub(in crate::model::track) fn known_edge(&self) -> Option<u64> {
		self.latest_live().filter(|_| !self.awaits_latest(None))
	}

	/// Where a live join made before [`Self::known_edge`] starts: at the edge its upstream
	/// answered with, or else at the first live group since.
	pub(in crate::model::track) fn answered_edge(&self) -> Option<u64> {
		let upstream = &self.data.upstream;
		upstream.latest.and(upstream.latest_from).or_else(|| self.first_live())
	}

	/// The cache reflects the live feed again, which reaches `edge` if the route named it:
	/// a live join that waited starts at its newest group now.
	pub(in crate::model::track) fn go_live(&mut self, edge: Option<u64>) {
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
	pub(in crate::model::track) fn poll_arrivals(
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
		let ended = self.is_complete() || self.settled_in(min_key, window);
		if (ended && !self.awaits_time_answer(window)) || self.outcome.cut().is_some() {
			Poll::Ready(Ok(false))
		} else if let Some(err) = self.outcome.aborted() {
			Poll::Ready(Err(err.clone()))
		} else {
			Poll::Pending
		}
	}

	/// Whether the feed settled a range of a track that ended.
	pub(in crate::model::track) fn source_ended(&self) -> bool {
		self.data.upstream.settled.is_some_and(|settled| settled.ended)
	}

	/// Whether the ended source accounted for every key through `group`, so a fetch ending there
	/// cannot observe a later group from that source.
	pub(in crate::model::track) fn source_ended_through(&self, group: u64) -> bool {
		self.data
			.upstream
			.settled
			.is_some_and(|settled| settled.ended && settled.end > group)
	}

	/// Whether the track ended and its feed accounted for every group `window` reads from `floor`
	/// on, though the track may hold others.
	fn settled_in(&self, floor: u64, window: &Window) -> bool {
		let settled = self.data.upstream.settled.filter(|settled| settled.ended);
		settled.zip(window.end()).is_some_and(|(settled, end)| {
			let floor = floor.max(window.start().unwrap_or(0));
			settled.holds(floor, end, window.budget().widest())
		})
	}

	/// The cached groups [`Self::poll_next_in_range`] hands out from `next_key` on, lowest
	/// first.
	pub(in crate::model::track) fn walk<'a>(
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
				.take_while(move |slot| crate::model::subscription::before_end(slot.group.start, end_key))
				.filter(|slot| slot.serves_end())
		})
	}

	/// Whether a read with nothing left in range ends once nothing more can arrive. A drop, or an
	/// abort before the end settled, cut the track off, which the read judges by how far it
	/// reaches (see [`Self::read_end`]) once no fill below the cut owes it a group. An abort after
	/// the end settled is a clean end (see `is_complete`), as is reaching the end. A time start
	/// still looked up waits for its answer.
	pub(in crate::model::track) fn poll_range_end<T>(&self, window: &Window) -> Poll<Result<Option<T>>> {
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
	pub(in crate::model::track) fn poll_next_in_range(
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
	pub(in crate::model::track) fn covering_group(&self, key: u64, frame_start: u64) -> Option<&group::Handle> {
		self.covering_range(
			key,
			group::Bounds {
				start: frame_start,
				end: None,
			},
		)
	}

	pub(in crate::model::track) fn covering_range(&self, key: u64, frames: group::Bounds) -> Option<&group::Handle> {
		self.data.lookup.get(&key)?.copies().find(|group| group.covers(frames))
	}
	/// Resolve a one-shot fetch from the track side: the cached group, or an [`Error`]
	/// once it can never be served. A missing group is a failure (`Error::Stream(StreamError::NotFound)`), not an
	/// end-of-stream. The handler side (a refusal, or no [`Requests`] at all) lives
	/// in the track's fills; [`Fetching`] polls both.
	pub(in crate::model::track) fn poll_fetch_cached(
		&self,
		key: u64,
		frames: group::Bounds,
	) -> Poll<Result<group::Consumer>> {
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
	/// Group `key` once cached, `None` once the feed starts past it or ends before it,
	/// and pending while it still may land.
	pub(in crate::model::track) fn landing(&self, key: u64) -> Poll<Option<group::Consumer>> {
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
	pub(in crate::model::track) fn poll_arrival(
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
	pub(in crate::model::track) fn may_land(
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
	pub(in crate::model::track) fn find_landable<R>(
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
	pub(in crate::model::track) fn unaccounted(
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
	pub(in crate::model::track) fn unproven(&self) -> u64 {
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
	pub(in crate::model::track) fn owed<R>(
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
}

impl TrackState {
	pub(in crate::model::track) fn awaits_archive_edge(&self) -> bool {
		matches!(self.data.upstream.edge, EdgeSource::Archive { shown: false })
	}
}
