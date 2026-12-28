use super::super::via::Via;
use super::*;
use std::num::NonZeroU64;

/// A lazy handle to a single track within a broadcast.
///
/// Obtained from [`broadcast::Consumer::track`]. Holding it sends nothing and is not
/// [`Demand`]: the track is requested, and counts as demanded, only while an
/// [`info`](Self::info), [`subscribe`](Self::subscribe) (a live, ongoing stream of
/// groups), or [`fetch_group`](Self::fetch_group) (one group) made from it is held. The
/// same handle can be used any number of times, and clones are cheap.
#[derive(Clone)]
pub struct Consumer {
	pub(super) name: Arc<str>,
	// Whether this handle reads metadata. Each broadcast lookup picks the copy that serves it.
	pub(super) meta: bool,
	// The broadcast this track belongs to, so a catalog track can name the path its
	// relative references resolve against. Rebound by `broadcast::Consumer::track` to
	// that handle's view, which may name the broadcast differently than its producer did.
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) source: Source,
	// Egress stats scope, set by a tagged [`broadcast::Consumer`] via
	// [`Self::with_stats`]. Empty (no-op) for an untagged track.
	pub(super) stats: stats::Scope,
	// Last position this handle yielded through `largest`.
	pub(super) largest: Option<Position>,
}

/// Where a [`Consumer`] finds its track. Neither joins the track's consumer count, which
/// is its demand: only the requests made from the handle do.
#[derive(Clone)]
pub(super) enum Source {
	/// One track instance, from its producer or request.
	Track(Passive),
	/// Whatever the broadcast serves under the name when a request is made, asking for
	/// the track only then. Once the broadcast has ended, the track it served when the
	/// handle was made, if any: a handle already handed out keeps reading it. Boxed so the
	/// handle stays small.
	Broadcast(Box<broadcast::Consumer>, Option<Passive>),
}

impl Passive {
	fn via(&self) -> Via {
		match self {
			Backend::Cached(copy) => Via::copy(copy.read().cache.via.told()),
			Backend::Routed(front) => Via::front(front.read().data.clone()),
		}
	}

	pub(super) fn request(&self) -> Refreshing {
		match self {
			Backend::Cached(copy) => TrackState::request(copy),
			Backend::Routed(front) => Refreshing::front(front),
		}
	}

	/// The track that took over this one's readers, if one did; see [`Request::hand_over`].
	fn successor(&self) -> Option<Self> {
		match self {
			// Only a closed request was handed over, so an open track costs no lock.
			Backend::Cached(copy) if copy.is_closed() => copy.read().data.successor.clone().map(Backend::Cached),
			_ => None,
		}
	}

	pub(in super::super) fn join(&self, subscription: Option<&Subscription>) -> (Active, Option<Preferences>) {
		if let Some(successor) = self.successor() {
			return successor.join(subscription);
		}
		match self {
			Backend::Cached(state) => {
				let preferences =
					subscription.map(|value| Preferences::register(Backend::Cached(state.read()), value.clone()));
				(Backend::Cached(state.consume()), preferences)
			}
			Backend::Routed(state) => {
				let preferences =
					subscription.map(|value| Preferences::register(Backend::Routed(state.read()), value.clone()));
				(Backend::Routed(state.consume()), preferences)
			}
		}
	}

	fn is_clone(&self, other: &Self) -> bool {
		match (self, other) {
			(Backend::Cached(a), Backend::Cached(b)) => a.is_clone(b),
			(Backend::Routed(a), Backend::Routed(b)) => a.is_clone(b),
			_ => false,
		}
	}
}

impl Active {
	/// The track that took over this one's readers, joined; see [`Request::hand_over`].
	fn successor(&self) -> Option<Active> {
		match self {
			Backend::Cached(copy) if copy.is_closed() => {
				let successor = copy.read().data.successor.clone()?;
				Some(Backend::Cached(successor.consume()))
			}
			_ => None,
		}
	}

	/// The account of the track's cache.
	fn cache(&self) -> Arc<cache::Track> {
		dispatch!(self, |channel| channel.read().cache.clone())
	}

	fn passive(&self) -> Passive {
		match self {
			Backend::Cached(copy) => Backend::Cached(copy.passive()),
			Backend::Routed(front) => Backend::Routed(front.passive()),
		}
	}

	fn poll_info(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		dispatch!(self, |state| Poll::Ready(
			ready!(state.poll(waiter, |state| state.poll_info())).map_err(|e| e
				.outcome
				.aborted()
				.cloned()
				.unwrap_or(Error::Dropped))?
		))
	}
}

impl SkipLookup for kio::Consumer<TrackState> {
	fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
		let state = self.read();
		f(&|key| state.skip_end(key));
	}
}

/// What a copy owes of a run of one group's frames; see [`Consumer::debts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct Debt {
	/// The first frame at or past the run's start the copy lacks and still waits for, or `None`
	/// once it owes nothing of the group from there: it gave the group up (skipped, dropped,
	/// superseded, or cut), holds it whole, started past it or has no subscription that feeds it
	/// or may once placed, with no fetch waiting on it, or let go of it after it arrived. A copy
	/// whose track ended still owes the rest of a group it holds part of, or fetches.
	pub lacking: Option<u64>,
	/// Whether the copy committed a frame of the run, rather than giving it all up.
	pub delivered: bool,
}

/// Looks up the [`Debt`] of a run of a group's frames, by the group's key.
pub(in super::super) type DebtOf<'a> = &'a dyn Fn(u64, ops::RangeInclusive<u64>) -> Debt;

#[cfg(test)]
impl Consumer {
	/// [`subscribe`](Self::subscribe) to a track that accepts at once.
	#[track_caller]
	pub(crate) fn subscribe_now(&self, subscription: impl Into<Option<Subscription>>) -> Subscriber {
		match kio::Task::poll(&mut *self.subscribe(subscription), &kio::Waiter::noop()) {
			Poll::Ready(subscriber) => subscriber.unwrap(),
			Poll::Pending => panic!("subscribe would have blocked"),
		}
	}
}

impl Consumer {
	/// Look up declared skips on this track (or its serving route) under a single read lock.
	pub(in super::super) fn with_skips(&self, f: &mut dyn FnMut(SkipEnd<'_>)) {
		self.with_backend(|state| match state {
			Some(Backend::Cached(copy)) => {
				let state = copy.read();
				f(&|key| state.skip_end(key));
			}
			Some(Backend::Routed(front)) => {
				let routes = front.read().data.clone();
				match routes.serving() {
					Some(serving) => serving.with_skips(f),
					None => f(&|_| None),
				}
			}
			None => {}
		});
	}
}

impl Consumer {
	/// Pin the groups in `groups` this track caches now, so pressure eviction passes over them
	/// until the returned pin drops or the track ends.
	///
	/// For a consumer in this process that still needs cached groups it has read past, such as
	/// a segmenter whose playlist lists a segment, or a recorder that has yet to write a group
	/// out. Groups cached later, even within `groups`, are not pinned, and idle expiry still
	/// reclaims a pinned group nobody touches for the cache's idle window, as it would unpinned:
	/// a stalled pin keeps only what idle expiry spares anyway, such as a live track's latest
	/// group, which still spends the pin budget.
	/// The pin protects only this process's cache: on a relay, the copy serving the track
	/// when it was taken.
	///
	/// `None` when the pool's pin budget ([`cache::Config::with_pins`]) cannot fit the groups
	/// no pin holds yet, or the track has ended: nothing is pinned then.
	pub fn pin(&self, groups: impl RangeBounds<u64>) -> Option<cache::Pin> {
		let bounds = (groups.start_bound().cloned(), groups.end_bound().cloned());
		// A relay's front caches nothing itself: pin the copy that serves it now.
		if let Some(serving) = self.serving() {
			return serving.pin(bounds);
		}
		let account = self.with_state(|state| Some(state?.read().cache.clone()))?;
		let state = account.track()?;
		let id = TrackState::modify(&state).ok()?.pin(bounds)?;
		Some(cache::Pin::new(account, id))
	}

	/// Follows the relays the track this handle reads now comes through, if it reads one.
	pub(in super::super) fn via(&self) -> Option<Via> {
		self.with_backend(|state| Some(state?.via()))
	}

	/// Whether these handles resolve to the same cached track, without subscribing.
	pub(in super::super) fn same_channel(&self, other: &Self) -> bool {
		self.with_backend(|left| {
			other.with_backend(|right| left.zip(right).is_some_and(|(left, right)| left.is_clone(right)))
		})
	}

	/// An already declared end, without resolving a pending subscription or registering a wake.
	pub(in super::super) fn declared_end(&self) -> Option<Position> {
		self.with_backend(|state| dispatch!(state?, |channel| channel.read().declared()))
	}

	/// Look up what this copy owes of the frames another route reported, each group's by its
	/// [`Debt`], under a single read lock, registering `waiter` for whatever may deliver or give
	/// up a frame it looked up. A front's logical track answers for its serving copy.
	pub(in super::super) fn debts(&self, waiter: &kio::Waiter, f: &mut dyn FnMut(DebtOf<'_>)) {
		if let Some(serving) = self.serving() {
			return serving.debts(waiter, f);
		}
		self.with_backend(|state| match state {
			Some(Backend::Cached(copy)) => {
				let _ = copy.poll(waiter, |state| {
					f(&|key, frames| state.debt(key, frames, waiter));
					Poll::<()>::Pending
				});
			}
			Some(Backend::Routed(_)) => f(&|_, frames| Debt {
				lacking: Some(*frames.start()),
				delivered: false,
			}),
			None => f(&|_, _| Debt {
				lacking: None,
				delivered: false,
			}),
		})
	}

	/// The first frame of group `key` this copy owes, for a test of the session that feeds it.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn lacking(&self, key: u64) -> Option<u64> {
		let mut lacking = None;
		self.debts(&kio::Waiter::noop(), &mut |debt_of| {
			lacking = debt_of(key, 0..=0).lacking
		});
		lacking
	}

	/// The newest group this copy holds and how many of its frames it committed, or `None`
	/// while that group has none: whether it moved, for a standby telling a quiet track from a
	/// stalled one. A group opened without a frame is no progress, so a route delivering only
	/// group headers stays stalled.
	pub(in super::super) fn progress(&self, waiter: &kio::Waiter) -> Option<(u64, usize)> {
		if let Some(serving) = self.serving() {
			return serving.progress(waiter);
		}
		self.with_state(|state| {
			let mut progress = None;
			let _ = state?.poll(waiter, |state| {
				if let Some(key) = state.data.latest_group
					&& let Some(group) = state.cached_handle(key)
				{
					let committed = group.watch_committed(waiter);
					progress = (committed != 0).then_some((key, committed));
				}
				Poll::<()>::Pending
			});
			progress
		})
	}

	pub(super) fn new(name: Arc<str>, state: Passive) -> Self {
		let (broadcast, meta) = dispatch!(&state, |channel| {
			let state = channel.read();
			(state.broadcast.clone(), state.meta)
		});
		Self {
			name,
			meta,
			broadcast,
			source: Source::Track(state),
			stats: stats::Scope::default(),
			largest: None,
		}
	}

	/// A handle resolving `key` through `broadcast` on each request. Called by
	/// [`broadcast::Consumer::track`] with that handle's view of the broadcast, and the
	/// track it serves under the key now, if any.
	pub(in super::super) fn lookup(
		key: Key,
		info: Arc<broadcast::Info>,
		broadcast: broadcast::Consumer,
		current: Option<Passive>,
	) -> Self {
		Self {
			name: key.name,
			meta: key.meta,
			broadcast: info,
			source: Source::Broadcast(Box::new(broadcast), current),
			stats: stats::Scope::default(),
			largest: None,
		}
	}

	/// The track a request made now reads, joined to its consumer count. A broadcast
	/// that cannot serve the name answers with a track closed with its error.
	pub(super) fn resolve(&self, read: Read<'_>) -> (Active, Option<Preferences>) {
		let subscription = read.subscription();
		let state = match &self.source {
			Source::Track(state) => state.clone(),
			Source::Broadcast(broadcast, current) => match broadcast.resolve_track(&self.key(), read) {
				Ok(resolved) => return resolved,
				Err(broadcast::Unserved::Ended) if let Some(current) = current => current.clone(),
				Err(unserved) => {
					let request = Request::new(self.broadcast.clone(), self.key());
					let state = request.peek();
					request.refuse(unserved.into());
					state
				}
			},
		};
		state.join(subscription)
	}

	/// Run `f` on the track instance this handle reads now, without joining its consumer
	/// count: `None` when an open broadcast serves nothing under the name now.
	pub(super) fn with_backend<R>(&self, f: impl FnOnce(Option<&Passive>) -> R) -> R {
		match &self.source {
			Source::Track(state) => f(Some(state.successor().as_ref().unwrap_or(state))),
			Source::Broadcast(broadcast, current) => f(broadcast.peek_track(&self.key(), current.as_ref()).as_ref()),
		}
	}

	/// A logical track has no local cache, even while it waits for a serving copy.
	pub(super) fn with_state<R>(&self, f: impl FnOnce(Option<&kio::ConsumerPassive<TrackState>>) -> R) -> R {
		self.with_backend(|state| {
			f(match state {
				Some(Backend::Cached(copy)) => Some(copy),
				_ => None,
			})
		})
	}

	/// What a broadcast holds this track under.
	pub(super) fn key(&self) -> Key {
		Key {
			name: self.name.clone(),
			meta: self.meta,
		}
	}

	/// Attach an egress stats scope, inherited by the subscriptions, fetches, and
	/// groups derived from this handle. Called by a tagged [`broadcast::Consumer`].
	pub(crate) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// This handle with its stats scope cleared, so the subscriptions, fetches, and groups
	/// derived from it count toward no stats session: for reads a consumer makes for itself
	/// rather than on behalf of whoever its origin is metered for.
	pub fn unmetered(mut self) -> Self {
		self.stats = stats::Scope::default();
		self
	}

	/// The track name this handle is bound to.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	/// Its [`path`](broadcast::Info::path) is what a catalog's relative `broadcast`
	/// references resolve against.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// Open a live subscription, to a whole [`Subscription`], one [`Range`] or [`Start`], or
	/// `None` for the default.
	///
	/// Registers the subscription on the track and returns a [`kio::Pending`] that resolves to the
	/// [`Subscriber`] once the track info is available, or the track's abort error (or
	/// [`Error::Dropped`]) if it is already closed.
	///
	/// Reads only the groups the subscription's ranges cover. A live join delivers every group
	/// that lands from where it started, and gives up one it would have to wait for once the
	/// widest `max` convicts it, so the default [`Start::LATEST`] starts at the latest group and
	/// never blocks behind a newer one; a history range delivers every group it covers.
	pub fn subscribe(&self, subscription: impl Into<Option<Subscription>>) -> kio::Pending<Subscribing> {
		let (state, subscription) = self.resolve(Read::Subscribe(&subscription.into().unwrap_or_default()));
		let subscription = subscription.expect("a subscription was requested");
		// A read naming every group it reads, as a lite-07 peer's fetch, counts as the fetch a
		// FETCH would, as it is requested, rather than as a subscription or viewer.
		if subscription.read().fetches() {
			self.stats.fetch();
		}

		kio::Pending::new(Subscribing {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state,
			subscription,
			moved: OnceLock::new(),
			audience: self.stats.audience(),
			frontier: Weak::new(),
			stats: self.stats.clone(),
			admits: None,
		})
	}

	/// Poll for the first group the live feed serves, once the serving session has
	/// resolved it: `Some` for a declared start, `None` for none (the live edge, or a
	/// source that never declares one). Parks while a lite-06+ session still owes its
	/// SUBSCRIBE_START (see [`Producer::request_start`]); a closed track is ready with
	/// whatever it last declared, since nothing will resolve it anymore.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn poll_state_start(state: &kio::Consumer<TrackState>, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let res = state.poll(waiter, |state| match state.data.upstream.start {
			FeedStart::Pending(_) if state.outcome.aborted().is_none() => Poll::Pending,
			start => Poll::Ready(start.key()),
		});
		match ready!(res) {
			Ok(start) => Poll::Ready(start),
			Err(state) => Poll::Ready(state.data.upstream.start.key()),
		}
	}

	/// The narrowest budget an upstream subscription feeding this copy asked (see
	/// [`Producer::judge_under`]), `None` while none asked one.
	pub(crate) fn judged_under(&self) -> Option<Duration> {
		self.with_state(|state| state?.read().data.upstream.judging)
	}

	/// The max age carried by the copy's OLD drop for `key`, if it has one.
	pub(crate) fn stale_drop(&self, key: u64) -> Option<Duration> {
		if let Some(serving) = self.serving() {
			return serving.stale_drop(key);
		}
		self.with_state(|state| {
			state?
				.read()
				.data
				.drops
				.map
				.get(&key)
				.and_then(|hole| hole.stale_budget())
		})
	}

	/// A legacy drop has no reason, even when we inferred a budget. It cannot overrule
	/// a delivery loss on a stream already in the reader's hands.
	pub(in super::super) fn superseded(&self, key: u64) -> bool {
		self.with_state(|state| {
			let state = state?.read();
			let cache = &state.data;
			let Hole::Old { max_age, .. } = cache.drops.map.get(&key)? else {
				return None;
			};
			let upstream = &cache.upstream;
			Some(max_age.is_none() || (upstream.anchors.received() && !upstream.proven && !upstream.moq_transport))
		})
		.unwrap_or(false)
	}

	/// The upstream publisher's Largest Object, independently of which groups are cached.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reported_object(&self) -> Option<(u64, u64)> {
		if let Some(serving) = self.serving() {
			return serving.reported_object();
		}
		self.with_state(|state| state?.read().object_edge())
	}

	/// The source's reported Largest in frame ordinals, independent of cached writes.
	#[cfg(feature = "async")]
	pub(crate) fn reported_frame(&self) -> Option<Position> {
		if let Some(serving) = self.serving() {
			return serving.reported_frame();
		}
		self.with_state(|state| state?.read().cache.reported_largest())
	}

	/// Whether this copy can request history across a gap in its cache.
	#[cfg(feature = "async")]
	pub(crate) fn has_range_source(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.has_range_source();
		}
		self.with_state(|state| {
			state.is_some_and(|state| {
				let state = state.read();
				let upstream = &state.data.upstream;
				upstream.moq_transport || upstream.proven || state.fills_fetches()
			})
		})
	}

	/// Whether the serving copy received this track directly over moq-transport.
	#[cfg(feature = "async")]
	pub(crate) fn is_moq_transport_upstream(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_moq_transport_upstream();
		}
		self.with_state(|state| state.is_some_and(|state| state.read().data.upstream.moq_transport))
	}

	/// The newest group, when it is already cached: resolved synchronously, without
	/// counting as a fetch or a delivery. The IETF publisher snapshots its frame count to
	/// resolve Largest Object; a group that is not immediately available reads as no edge.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn peek_latest(&self) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_latest();
		}
		let key = self.with_state(|state| state?.read().data.max_key)?;
		self.peek_group(key)
	}

	/// The nearest cached group below `key`, under the same terms as
	/// [`Self::peek_group`]. Walks the cache's own order, so gaps in the group numbering
	/// are crossed and aborted (evicted) entries are skipped.
	pub(crate) fn peek_before(&self, key: u64) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_before(key);
		}
		self.with_state(|state| {
			state?
				.read()
				.data
				.lookup
				.range(..key)
				.rev()
				.find(|(_, slot)| slot.serves_end())
				.map(|(_, slot)| slot.serving().consume())
		})
	}

	/// A cached group by key, under the same terms as [`Self::peek_latest`]. Unlike a
	/// fetch, a peek does not refresh the group's cache standing, so it never keeps a
	/// group alive over one a subscriber actually read; an aborted (evicted) group, or a
	/// copy cut short at the back, is a miss.
	pub(crate) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		if let Some(serving) = self.serving() {
			return serving.peek_group(key);
		}
		self.with_state(|state| {
			let state = state?.read();
			let slot = state.data.lookup.get(&key).filter(|slot| slot.serves_end())?;
			Some(slot.serving().consume())
		})
	}

	/// The most frames a copy of group `key` cached here, even a failed one, shows it holds, if
	/// past `at`, to a reader at `index`; see [`group::Handle::shown_past`].
	pub(in super::super) fn shown_past(&self, key: u64, at: usize, index: usize) -> Option<usize> {
		if let Some(serving) = self.serving() {
			return serving.shown_past(key, at, index);
		}
		self.with_state(|state| {
			let state = state?.read();
			let slot = state.data.lookup.get(&key)?;
			slot.copies().filter_map(|copy| copy.shown_past(at, index)).max()
		})
	}

	/// The live arrivals of the track this handle reads now, without joining its demand.
	// This batch view avoids per-fetch ledger copies and locks in the session.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn arrivals(&self) -> Option<Arrivals> {
		self.with_state(|state| state.map(|state| Arrivals { state: state.clone() }))
	}

	/// Poll for a cached group, a terminal disposition, or a gap outliving its grace: the
	/// group, the error a dropped or cut group was given up with, or `None` once it is gone.
	/// A front's logical track answers from the copy serving it, which holds its groups.
	pub(crate) fn poll_group(&self, key: u64, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.with_backend(|state| {
			let state = match state {
				None => return Poll::Ready(Ok(None)),
				Some(Backend::Routed(front)) => {
					let routes = front.read().data.clone();
					return routes.poll_group(key, waiter);
				}
				Some(Backend::Cached(copy)) => copy,
			};
			let res = state.poll(waiter, |state| {
				let grace = state.arrival_grace();
				let now = state.cache.pool().now_wall();
				let res = state.poll_arrival(key, now, grace, waiter);
				if res.is_pending() {
					let Some(at) = state.data.production.arrivals.folds_at(key, grace) else {
						// No later arrival yet: only this wait uses the track's change channel.
						return Poll::Pending;
					};
					state.cache.watch_wall(at, waiter);
				}
				// A known gap waits on its own arrival and deadline, not unrelated writes.
				Poll::Ready(res)
			});
			let res = match res {
				Poll::Ready(Ok(res)) => res,
				Poll::Ready(Err(_)) => Poll::Ready(Ok(None)),
				Poll::Pending => Poll::Pending,
			};
			if res.is_pending() && state.poll_closed(waiter).is_ready() {
				// A cached arrival may have raced closure after the first lookup.
				let state = state.read();
				return Poll::Ready(match state.landing(key) {
					Poll::Ready(Some(group)) => Ok(Some(group)),
					_ => state.given_up(key).map_or(Ok(None), Err),
				});
			}
			res
		})
	}

	/// Lend the head `handoff` holds to group `key` of this copy: to the copies it caches now,
	/// or else to the first that arrives, which then holds it whole if it arrives partway
	/// through. Of two loans for one group the longer stands; see [`group::Handle::adopt_head`].
	pub(in super::super) fn lend_head(&self, key: u64, handoff: &group::Handoff) {
		if let Some(copy) = self.with_state(|state| state.cloned()) {
			lend_head(&copy, key, handoff);
		}
	}

	/// Lend the head `handoff` holds to the cached copies of group `key` that can take it; see
	/// [`group::Handle::adopt_head`].
	pub(in super::super) fn adopt_head(&self, key: u64, handoff: &group::Handoff) {
		let Some(extent) = handoff.extent() else {
			return;
		};
		let copies: Vec<group::Handle> = self.with_state(|state| {
			let Some(state) = state else {
				return Vec::new();
			};
			let state = state.read();
			state.data.lookup.get(&key).map_or_else(Vec::new, |slot| {
				slot.copies().filter(|copy| copy.adopts(&extent)).cloned().collect()
			})
		});
		if copies.is_empty() {
			return;
		}
		let Some(head) = handoff.head() else {
			return;
		};
		// With the track lock released (lock order is track then group): adopting settles
		// the group's cache debt.
		for group in copies {
			group.adopt_head(&head);
		}
	}

	/// The hand-off of the frames held of group `key` from its first: those of the copy cached, or
	/// lent for one still to arrive.
	#[cfg(feature = "async")]
	fn held_head(&self, key: u64) -> Option<(u64, Arc<group::Handoff>)> {
		let held = |handoff: Arc<group::Handoff>| Some((handoff.extent()?.frames_from_first()?, handoff));
		(self.peek_group(key).and_then(|group| held(group.handoff())))
			.or_else(|| self.with_state(|state| state?.read().loan(key)).and_then(held))
	}

	/// How many frames of group `key` it holds from the first, or was lent for one still to arrive.
	#[cfg(feature = "async")]
	pub(crate) fn head_frames(&self, key: u64) -> Option<u64> {
		self.held_head(key).map(|(frames, _)| frames)
	}

	/// Take the head `from`, another copy of the track, holds of group `key` for one that arrives
	/// here past its first frame, returning how many frames wait for it: `None` when `from` holds
	/// none, or this copy needs none or has no room.
	#[cfg(feature = "async")]
	pub(crate) fn borrow_head(&self, key: u64, from: &Self) -> Option<u64> {
		let (_, head) = from.held_head(key)?;
		self.lend_head(key, &head);
		self.lent_frames(key)
	}

	/// How many frames of group `key` wait here for a copy that starts past its first to take.
	#[cfg(feature = "async")]
	pub(in super::super) fn lent_frames(&self, key: u64) -> Option<u64> {
		self.with_state(|state| state?.read().peek_lent(key)?.extent.frames_from_first())
	}

	/// The frames of group `key` that wait here for a copy that starts among them to take.
	#[cfg(all(test, feature = "async"))]
	pub(in super::super) fn lent_run(&self, key: u64) -> Option<std::ops::Range<u64>> {
		self.with_state(|state| Some(state?.read().peek_lent(key)?.extent.frames()))
	}

	/// Poll for group `key` falling a full `budget`, clamped to this track's max age,
	/// behind its live edge, as a reader would judge it, whether the track holds it or not;
	/// see `TrackState::drifted`, resolving to the budget the verdict is named by (see
	/// `TrackState::stale_name`). Parks in this track's expiry index, so only a change that
	/// can make the group stale, or land it here, wakes it. Pending for good once the track closes.
	///
	/// Judged against every group below the reader's exclusive local `cap`.
	pub(in super::super) fn poll_stale(
		&self,
		key: u64,
		budget: Duration,
		cap: Option<u64>,
		waiter: &kio::Waiter,
	) -> Poll<Duration> {
		self.with_backend(|state| {
			let copy = match state {
				Some(Backend::Cached(copy)) => copy,
				Some(Backend::Routed(front)) => {
					// The copy can change or appear for the first time while we park on it.
					let routes = front.read().data.clone();
					routes.register(waiter);
					return match routes.serving() {
						Some(copy) => copy.poll_stale(key, budget, cap, waiter),
						None => Poll::Pending,
					};
				}
				None => return Poll::Pending,
			};
			let servable = Servable { end: cap };
			let state = copy.read();
			let clamped = clamp_max_delay(budget, state.max_age_bound());
			state.cache.wakes().watch_held(key, waiter);
			match state.poll_drifted(key, &servable, clamped, None, waiter) {
				true => Poll::Ready(state.stale_name(budget)),
				false => Poll::Pending,
			}
		})
	}

	/// When a successor below the reader's local `cap` started the wall clock for group `key` here,
	/// if one did, as [`Self::poll_stale`] judges it.
	pub(in super::super) fn superseded_at(&self, key: u64, cap: Option<u64>) -> Option<crate::clock::Instant> {
		if let Some(serving) = self.serving() {
			return serving.superseded_at(key, cap);
		}
		self.with_state(|state| {
			let servable = Servable { end: cap };
			state?.read().arrived_above(key, &servable).map(|(_, arrived)| arrived)
		})
	}

	/// How many groups arrived here so far; see [`Self::poll_arrived`].
	pub(in super::super) fn arrived(&self) -> usize {
		self.with_state(|state| state.map_or(0, |state| state.read().data.next_arrival))
	}

	/// Ready once more than `seen` groups arrived here. A received copy still takes the groups
	/// in flight below an end its readers stopped waiting at. Pending for good once the track closes.
	pub(in super::super) fn poll_arrived(&self, seen: usize, waiter: &kio::Waiter) -> Poll<()> {
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			match state.poll(waiter, |state| match state.data.next_arrival > seen {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(Ok(())) => Poll::Ready(()),
				_ => Poll::Pending,
			}
		})
	}

	/// Whether a group in `groups` may still land here; see `TrackState::may_land`. Never
	/// once no producer is left to write one. Parks `waiter` until its gap folds.
	pub(in super::super) fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		if let Some(serving) = self.serving() {
			return serving.may_land(groups, floor, grace, delivered, waiter);
		}
		self.with_backend(|state| match state {
			Some(Backend::Cached(copy)) => {
				!copy.is_closed() && copy.read().may_land(groups, floor, grace, delivered, waiter)
			}
			Some(Backend::Routed(front)) if !front.is_closed() => {
				// As an empty cache answers: with the floor, every key before the end may land.
				let open = groups.start..groups.end.min(front.read().final_key().unwrap_or(u64::MAX));
				floor && !open.is_empty() && !delivered.is_some_and(|delivered| delivered.covers(open))
			}
			_ => false,
		})
	}

	/// Whether this copy's wire names every start; see [`Producer::proven`].
	pub(in super::super) fn is_proven(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_proven();
		}
		self.with_state(|state| state.is_some_and(|state| state.read().data.upstream.proven))
	}

	/// The wall clock this track's cache judges ages by.
	pub(in super::super) fn now(&self) -> crate::clock::Instant {
		if let Some(serving) = self.serving() {
			return serving.now();
		}
		self.with_backend(|state| match state {
			Some(state) => dispatch!(state, |channel| channel.read().cache.pool().now_wall()),
			None => super::super::clock::wall(),
		})
	}

	/// Poll for this track's wall clock reaching `at`; see [`Self::now`].
	pub(in super::super) fn poll_wall(&self, at: crate::clock::Instant, waiter: &kio::Waiter) -> Poll<()> {
		if let Some(serving) = self.serving() {
			return serving.poll_wall(at, waiter);
		}
		self.with_backend(|state| {
			let Some(state) = state else {
				return Poll::Ready(());
			};
			let cache = dispatch!(state, |channel| channel.read().cache.clone());
			if cache.pool().now_wall() >= at {
				return Poll::Ready(());
			}
			cache.watch_wall(at, waiter);
			Poll::Pending
		})
	}

	/// The group a front's parked copy would serve for `key` from `frame_start`, when it
	/// is whole: finished from frame 0 on a copy still open. Anything less (open, headless,
	/// aborted, or on a failed copy) needs the route. The fetch joins the copy's demand, so
	/// a copy kept busy only by fetches stays cached at its session.
	pub(super) fn parked_whole(
		&self,
		key: u64,
		frame_start: u64,
	) -> Option<(kio::Consumer<TrackState>, group::Consumer)> {
		// The routes cloned out first, so the logical track's lock never nests the route's.
		let copy = self.routes()?.parked()?;
		copy.with_state(|state| {
			let state = state?;
			let opened = state.read().cache.pool().now_wall();
			let due = state.read().expiring(key, opened);
			TrackState::expire(due, key, opened);
			let group = {
				let track = state.read();
				let group = track.covering_group(key, frame_start)?;
				let whole = !track.is_closed()
					&& track.outcome.aborted().is_none()
					&& group.live_first_frame() == Some(0)
					&& group.is_finished();
				if !whole {
					return None;
				}
				let consumer = group.try_consume()?;
				group.cache_refresh();
				consumer
			};
			Some((state.consume(), group))
		})
	}

	/// The serving route's copy, for a front's logical track; see [`super::super::resume`].
	pub(super) fn serving(&self) -> Option<Consumer> {
		self.routes()?.serving()
	}

	/// Wait until this handle has a copy to judge the track by: at once for one read directly,
	/// and once a route serves it for a front's logical track. Its reader must hold the track
	/// wanted meanwhile, as [`Resolving`] does, or no route is asked.
	#[cfg(feature = "async")]
	pub(crate) fn poll_served(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.routes() {
			Some(routes) => routes.poll_served(waiter),
			None => Poll::Ready(()),
		}
	}

	/// Whether `subscription` reads only history the track this handle reads already
	/// reached; see [`TrackState::reached`].
	pub(in super::super) fn reached(&self, subscription: &Subscription) -> bool {
		if let Some(serving) = self.serving() {
			return serving.reached(subscription);
		}
		self.with_state(|state| state.is_some_and(|state| state.read().reached(subscription)))
	}

	/// Ask the identity this handle reads for a new group; see [`Subscriber::ask`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn ask(&self, ask: Ask) {
		if let Some(serving) = self.serving() {
			return serving.ask(ask);
		}
		self.with_state(|state| {
			if let Some(state) = state {
				TrackState::ask(state.read(), ask);
			}
		});
	}

	/// Request a new group from the identity this handle reads; see [`Subscriber::refresh`].
	pub(super) fn request(&self) -> Refreshing {
		self.with_backend(|state| state.map_or_else(Refreshing::done, Passive::request))
	}

	/// Whether the cache is fed live, so the newest object it holds is the track's largest.
	/// Fetch-only, closed, and parked copies are not, even once they learn the end.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn is_live(&self) -> bool {
		if let Some(serving) = self.serving() {
			return serving.is_live();
		}
		// A front's track with no copy spliced is not fed at all.
		self.with_state(|state| {
			state.is_some_and(|state| {
				let state = state.read();
				state.data.upstream.feed.is_live() && state.minted() && !state.outcome.is_released()
			})
		})
	}

	/// Wait until what this handle reads says where the live feed is, so its newest group is the
	/// track's; see [`super::Subscriber::knows_edge`].
	#[cfg(feature = "async")]
	pub(crate) fn poll_knows_edge(&self, waiter: &kio::Waiter) -> Poll<()> {
		if let Some(routes) = self.routes() {
			// Another copy can take over while this waits on the one serving.
			routes.register(waiter);
			return match routes.serving() {
				Some(serving) => serving.poll_knows_edge(waiter),
				None => Poll::Pending,
			};
		}
		self.with_state(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			let polled = state.poll(waiter, |state| match state.knows_edge() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
			match polled {
				Poll::Ready(Err(state)) if !state.knows_edge() => Poll::Pending,
				polled => polled.map(|_| ()),
			}
		})
	}

	/// Fetching a single past group, without holding a live subscription.
	///
	/// Returns a [`kio::Pending`] that resolves to the [`group::Consumer`]:
	/// immediately if the group is cached, otherwise once a [`Requests`] serves
	/// the request (a wire FETCH for a relay). `options` accepts `None`, a [`group::Fetch`],
	/// or `group::Fetch::default()`.
	///
	/// The returned future resolves to `Error::Stream(StreamError::NotFound)` when the group can never be served
	/// (past the final key, or no [`Requests`] on the track), the handler's
	/// rejection (a relay's upstream miss is [`StreamError::NotFound`](StreamError::NotFound)),
	/// or the track's abort error if it's already closed. A miss queues a one-group [`FillGroups`],
	/// which concurrent fetches of the same key from the same frame join. A key past the live
	/// edge of a track fed over lite-07 waits for the group, as a subscription would; the
	/// track's own publisher asks its [`Requests`] for it at once.
	///
	/// A [`frame_limit`](group::Fetch::frame_limit) fetches only the group's first frames.
	pub fn fetch_group(&self, key: u64, options: impl Into<Option<group::Fetch>>) -> kio::Pending<Fetching> {
		let options = options.into().unwrap_or_default();
		let end = options.frame_limit.map(NonZeroU64::get);
		self.fetch_frames(key, FetchOptions { options, end })
	}

	/// Fetch the frames `request` names, reading no further than its end whatever the fill brings:
	/// a track known compressed fills the whole group, whose dictionary the cache keeps.
	pub(in super::super) fn fetch_frames(&self, key: u64, mut request: FetchOptions) -> kio::Pending<Fetching> {
		let Some(end) = request.end else {
			return self.fetching(key, request);
		};
		// Held past the fetch, so a track asked for only now is not let go of in between.
		let state = self.resolve(Read::Fetch(key)).0;
		if dispatch!(&state, |track| track.read().info.as_ref().is_some_and(Info::compressed)) {
			request.end = None;
		}
		let mut fetching = self.fetching(key, request).into_inner();
		fetching.end = Some(end);
		kio::Pending::new(fetching)
	}

	/// Fill a wire request, widening a cold or compressed group to a reusable prefix. It asks
	/// on a reader's behalf, so a key the serving copy gave up for good is answered from
	/// that drop rather than asked upstream again, as the copy's own readers are.
	pub(crate) fn fetch_range(&self, key: u64, mut request: FetchOptions) -> kio::Pending<Fetching> {
		let state = self.resolve(Read::Fetch(key)).0;
		// Whether the track is compressed, or `None` until TRACK_INFO says.
		let (cold, compressed) = match &state {
			Backend::Cached(copy) => {
				let state = copy.read();
				(
					state.data.lookup.get(&key).is_none_or(Slot::is_aborted),
					state.info.as_ref().map(Info::compressed),
				)
			}
			Backend::Routed(front) => (true, front.read().info.as_ref().map(Info::compressed)),
		};
		if cold || compressed != Some(false) {
			request.options.frame_start = 0;
		}
		// A compressed stream needs the entire dictionary. An unknown track keeps its cap, as
		// the lite-07 fill does on the wire: from frame 0, a compressed prefix still inflates.
		if compressed == Some(true) {
			request.end = None;
		}
		self.fetching(key, request)
	}

	pub(super) fn fetching(&self, key: u64, request: FetchOptions) -> kio::Pending<Fetching> {
		let FetchOptions {
			options,
			end: frame_end,
		} = request;

		// One fetch per calling context, counted here (coalesced upstream work is
		// still one request served). Independent of `subscriptions` and the viewer
		// refcount.
		self.stats.fetch();

		// Nothing more feeds a whole group, so no route needs to stay up for it: the copy a
		// front parked serves it without reviving the logical track for one read.
		if let Some((state, group)) = self.parked_whole(key, options.frame_start) {
			let fills = state.read().data.fills.clone();
			return kio::Pending::new(Fetching {
				backend: Backend::Cached(CachedFetch {
					state,
					fills,
					key,
					frame_start: options.frame_start,
					frame_end,
					priority: options.priority,
					judges_drift: true,
					result: None,
					hit: Some(Box::new(group)),
				}),
				end: None,
				stats: self.stats.clone(),
			});
		}

		let state = match self.resolve(Read::Fetch(key)).0 {
			Backend::Routed(front) => {
				let routes = front.read().data.clone();
				return kio::Pending::new(Fetching {
					backend: Backend::Routed(crate::util::SendBox::new(routes.fetch_group(
						key,
						FetchOptions {
							options,
							end: frame_end,
						},
						front,
					))),
					end: None,
					stats: self.stats.clone(),
				});
			}
			Backend::Cached(copy) => copy,
		};
		let opened = state.read().cache.pool().now_wall();
		kio::Pending::new(Fetching::cached_or_queued(
			state,
			key,
			FetchOptions {
				options,
				end: frame_end,
			},
			self.stats.clone(),
			opened,
		))
	}

	/// Still fed by this route, excluding runs it gave up for good. A front's
	/// serving copy carries its current feed.
	pub(in super::super) fn fed_in(&self, groups: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		if let Some(serving) = self.serving() {
			return serving.fed_in(groups);
		}
		self.with_state(|state| match state {
			Some(state) => state.read().data.drops.gone.gaps(&groups).collect(),
			None => vec![groups],
		})
	}

	/// The exclusive end of the run at `key` that no group will fill: one declared skipped,
	/// or with `dropped`, also one given up for good. See [`Subscriber::next_in_range`].
	pub(in super::super) fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		if let Some(routes) = self.routes() {
			// A front's logical track also knows the skips of the copies it served before.
			let serving = routes.serving().and_then(|serving| serving.hole_end(key, dropped));
			return serving.max(routes.skips().hole_end(key));
		}
		self.with_state(|state| state?.read().hole_end(key, dropped))
	}

	/// The front's routes, on a logical track.
	pub(super) fn routes(&self) -> Option<super::super::resume::Consumer> {
		self.with_backend(|state| match state? {
			Backend::Cached(_) => None,
			Backend::Routed(front) => Some(front.read().data.clone()),
		})
	}

	/// Every run the publisher declared skipped, on a front's logical track those of the copies
	/// it served before too: a cost in the runs, not their length.
	pub(in super::super) fn skips(&self) -> RangeSet<u64> {
		if let Some(routes) = self.routes() {
			let mut skips = routes.serving().map(|serving| serving.skips()).unwrap_or_default();
			skips.extend(
				routes
					.skips()
					.skipped_in(0..u64::MAX, &kio::Waiter::noop())
					.iter()
					.cloned(),
			);
			return skips;
		}
		self.with_state(|state| Some(state?.read().skipped_in(0..u64::MAX)))
			.unwrap_or_default()
	}

	/// The runs below `below` declared skipped that changed since `seen` (every one from
	/// [`SkipsSeen::default`]), moving `seen` to now, without subscribing. Parks `waiter` until
	/// that may change. A front's logical track answers from the skips it kept and the copy it
	/// answers with, and wakes `waiter` when that copy changes.
	pub(in super::super) fn skips_since(
		&self,
		seen: &mut SkipsSeen,
		below: u64,
		waiter: &kio::Waiter,
	) -> RangeSet<u64> {
		self.with_backend(|state| match state {
			Some(Backend::Routed(front)) => {
				let routes = front.read().data.clone();
				routes.register(waiter);
				let mut found = routes.skips().since(&mut seen.revision, false, &(0..below), waiter);
				if let (generation, Some(serving), _) = routes.answering() {
					let mut read = match seen.serving.take() {
						Some((read_at, read)) if read_at == generation => read,
						_ => Box::default(),
					};
					found.extend(serving.skips_since(&mut read, below, waiter).iter().cloned());
					seen.serving = Some((generation, read));
				}
				found
			}
			Some(Backend::Cached(copy)) => {
				// Read once under the lock: a closed channel still runs this before it says so.
				let mut found = RangeSet::new();
				let _ = copy.poll(waiter, |state| {
					let c = &state.data;
					// Most readers only need to register their own waiter on the shared scan.
					if seen.revision == c.drops.changes.revision() {
						return Poll::Pending;
					}
					found = (c.drops.changes.since(seen.revision))
						.filter(|run| run.start < below && state.skipped(run.start))
						.map(|run| run.start..run.end.min(below))
						.collect();
					seen.revision = c.drops.changes.revision();
					Poll::<()>::Pending
				});
				found
			}
			None => RangeSet::new(),
		})
	}

	/// The parts of `groups` the publisher declared skipped, never to be produced. Parks
	/// `waiter` until a change here while some of `groups` is not.
	pub(in super::super) fn skipped_in(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		if let Some(routes) = self.routes() {
			let mut skipped = (routes.serving())
				.map(|serving| serving.skipped_in(groups.clone(), waiter))
				.unwrap_or_default();
			skipped.extend(routes.skips().skipped_in(groups, waiter).iter().cloned());
			return skipped;
		}
		self.with_state(|state| {
			let state = state?;
			let mut found = RangeSet::new();
			match state.poll(waiter, |state| skips(state, &groups, &mut found)) {
				Poll::Ready(Err(state)) => Some(state.skipped_in(groups)),
				_ => Some(found),
			}
		})
		.unwrap_or_default()
	}

	/// Where a run of starts up to `end` ends with the span it reaches into; see
	/// [`Subscriber::span_end`].
	pub(crate) fn span_end(&self, end: u64) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.span_end(end);
		}
		self.with_state(|state| state.map(|state| state.read().span_end(end)))
			.unwrap_or(end)
	}

	/// Whether the group cached at `key` spans `time`; see [`TrackState::spans`].
	pub(in super::super) fn spans(&self, key: u64, time: u64) -> Option<bool> {
		if let Some(serving) = self.serving() {
			return serving.spans(key, time);
		}
		self.with_state(|state| state?.read().spans(key, time))
	}

	/// The runs of `keys` outside the span of every group held whole, where one may still start.
	pub(in super::super) fn outside_spans(&self, keys: ops::Range<u64>) -> Vec<ops::Range<u64>> {
		if let Some(serving) = self.serving() {
			return serving.outside_spans(keys);
		}
		self.with_state(|state| state.map(|state| state.read().outside_spans(keys.clone())))
			.unwrap_or_else(|| vec![keys])
	}

	/// The span of the whole group holding `key` past its start, registering `waiter` on an open
	/// candidate's outcome; see [`Subscriber::poll_whole_around`].
	pub(in super::super) fn poll_whole_around(&self, key: u64, waiter: &kio::Waiter) -> Option<ops::Range<u64>> {
		if let Some(serving) = self.serving() {
			return serving.poll_whole_around(key, waiter);
		}
		self.with_state(|state| state.and_then(|state| state.read().poll_whole_around(key, waiter)))
	}

	/// When the latest group cached at `keys` landed; see [`Subscriber::landed`].
	pub(in super::super) fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		if let Some(serving) = self.serving() {
			return serving.landed(keys);
		}
		self.with_state(|state| state.and_then(|state| state.read().landed(keys)))
	}

	/// The first key cached at or past `key`, evicted or not.
	#[cfg(feature = "async")]
	pub(crate) fn key_from(&self, key: u64) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.key_from(key);
		}
		self.with_state(|state| {
			let state = state?.read();
			state.data.lookup.range(key..).next().map(|(&key, _)| key)
		})
	}

	/// The first key cached past `key`; see [`TrackState::key_after`].
	pub(in super::super) fn key_after(&self, key: u64) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.key_after(key);
		}
		self.with_state(|state| state.and_then(|state| state.read().key_after(key)))
	}

	/// The keys of `span` the cache holds, lowest first.
	pub(crate) fn cached_groups(&self, span: ops::Range<u64>) -> Vec<u64> {
		if let Some(serving) = self.serving() {
			return serving.cached_groups(span);
		}
		self.with_state(|state| {
			let Some(state) = state else {
				return Vec::new();
			};
			let state = state.read();
			state
				.data
				.lookup
				.range(span)
				.filter(|(_, slot)| slot.serves_end())
				.map(|(key, _)| *key)
				.collect()
		})
	}

	/// The lowest key the live feed accounted for on this copy, whether or not it still holds the
	/// group: one cut off or evicted since counts.
	pub(in super::super) fn first_arrived(&self) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.first_arrived();
		}
		self.with_state(|state| state?.read().data.production.arrivals.lowest())
	}

	/// Resolve the track's [`Info`] without subscribing.
	///
	/// A [`Consumer`] is a lazy handle, so the info may not be known yet: this waits
	/// for the producer to [`Request::accept`] the track (a wire TRACK_INFO round-trip
	/// for a relay), and errors with the track's abort error if it closes first.
	/// [`Subscriber::info`] is the already-resolved counterpart.
	pub fn info(&self) -> kio::Pending<Resolving> {
		kio::Pending::new(Resolving {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state: self.resolve(Read::Info).0,
			moved: OnceLock::new(),
			stats: self.stats.clone(),
		})
	}

	/// The track's largest location, its newest group at the newest frame (0 while empty):
	/// the current one, then each newer one, and `None` once the track ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let mut seen = self.largest;
		let next = self.poll_largest_after(&mut seen, Bounds::default(), waiter);
		self.largest = seen;
		next
	}

	/// Whether `position` is the largest and its group ended there, so no frame follows it. A
	/// front's logical track asks the route serving it.
	pub(in super::super) fn largest_finished(&self, position: Position) -> bool {
		self.with_backend(|state| {
			let Some(state) = state else {
				return false;
			};
			match state {
				Backend::Routed(front) => {
					let routes = front.read().data.clone();
					routes.largest_finished(position)
				}
				Backend::Cached(copy) => copy.read().cache.largest_finished(position),
			}
		})
	}

	/// Poll for a largest frame within `bounds` newer than `seen`, recording it there. A
	/// front's logical track follows the route serving it. Reads the identity served now
	/// without asking for it, so a broadcast serving nothing under the name ends the stream.
	pub(in super::super) fn poll_largest_after(
		&self,
		seen: &mut Option<Position>,
		bounds: Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		self.with_backend(|state| {
			let Some(state) = state else {
				return Poll::Ready(None);
			};
			match state {
				Backend::Routed(front) => {
					let routes = front.read().data.clone();
					routes.poll_largest(seen, bounds, waiter)
				}
				Backend::Cached(copy) => {
					let cache = copy.read().cache.clone();
					poll_largest(
						&cache,
						seen,
						bounds,
						waiter,
						|waiter| copy.poll(waiter, |state| largest_live(state, waiter)).map(|_| ()),
						|waiter| copy.poll(waiter, |state| largest_ended(state, waiter)).map(|_| ()),
					)
				}
			}
		})
	}

	pub(crate) fn latest_key(&self) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.latest_key();
		}
		self.with_state(|state| state?.read().data.max_key)
	}

	/// How far the track was written, rather than reported: its newest group, at the count of
	/// frames committed to it while held. What a front weighs a copy's progress by, since a
	/// replay of the same content reaches no further.
	pub(crate) fn written(&self) -> Option<Position> {
		if let Some(serving) = self.serving() {
			return serving.written();
		}
		self.with_state(|state| state?.read().written())
	}

	/// See [`TrackState::skipped_below`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn skipped_below(&self, key: u64) -> u64 {
		if let Some(routes) = self.routes() {
			let serving = routes.serving().map_or(0, |serving| serving.skipped_below(key));
			return serving.max(routes.skips().skipped_below(key));
		}
		self.with_state(|state| state.map_or(0, |state| state.read().skipped_below(key)))
	}

	/// The local cache ceiling this track judges by; see [`Subscriber::ceiling`].
	pub(crate) fn ceiling(&self) -> Option<Duration> {
		if let Some(serving) = self.serving() {
			return serving.ceiling();
		}
		self.with_backend(|state| dispatch!(state?, |channel| channel.read().stale_naming_bound()))
	}

	/// The freshness bound this track holds every reader to, `None` when unlimited.
	pub(crate) fn max_age_bound(&self) -> Option<Duration> {
		if let Some(serving) = self.serving() {
			return serving.max_age_bound();
		}
		self.with_backend(|state| dispatch!(state?, |channel| channel.read().max_age_bound()))
	}

	/// The group its cache cannot be judged below for a finite budget, 0 when it can be
	/// throughout; see [`TrackState::cache_floor`].
	pub(crate) fn live_floor(&self) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.live_floor();
		}
		self.with_state(|state| state?.read().data.upstream.live_floor)
			.unwrap_or(0)
	}

	/// Like [`Self::max_age_bound`], distinguishing an unresolved track (`None`) from a resolved
	/// unlimited one (`Some(None)`).
	pub(crate) fn resolved_max_age_bound(&self) -> Option<Option<Duration>> {
		if let Some(serving) = self.serving() {
			return serving.resolved_max_age_bound();
		}
		self.with_backend(|state| {
			dispatch!(state?, |channel| {
				let state = channel.read();
				state.info.is_some().then(|| state.max_age_bound())
			})
		})
	}

	/// Ready once [`Self::written`] is past `past`: with `None`, once the track holds a group.
	/// Stays pending on a track that closed without getting there.
	pub(in super::super) fn poll_past(&self, past: Option<Position>, waiter: &kio::Waiter) -> Poll<()> {
		self.with_backend(|state| {
			let Some(state) = state else {
				return Poll::Pending;
			};
			match state {
				Backend::Routed(front) => {
					let routes = front.read().data.clone();
					routes.poll_past(past, waiter)
				}
				Backend::Cached(copy) => match copy.poll(waiter, |state| {
					// A commit inside an open group wakes only what watches that group.
					if let Some(group) = state.data.max_key.and_then(|key| state.cached_handle(key)) {
						group.watch_committed(waiter);
					}
					match state.written() > past {
						true => Poll::Ready(()),
						false => Poll::Pending,
					}
				}) {
					Poll::Ready(Ok(())) => Poll::Ready(()),
					_ => Poll::Pending,
				},
			}
		})
	}

	/// Where a live join placed at `placed` starts for a reader within `budget`, on the copy
	/// this handle reads; see [`TrackState::join_start`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(super) fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.join_start(placed, budget);
		}
		self.with_state(|state| state.map_or(placed, |state| state.read().join_start(placed, budget)))
	}

	/// The first group held from `placed` up that `budget` leaves fresh, on the copy this handle
	/// reads; see [`TrackState::fresh_start`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(super) fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		if let Some(serving) = self.serving() {
			return serving.fresh_start(placed, budget, cap);
		}
		self.with_state(|state| state.map_or(placed, |state| state.read().fresh_start(placed, budget, cap)))
	}

	/// The first group the declared end excludes whole, or `None` while the track is open ended.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn final_key(&self) -> Option<u64> {
		if let Some(serving) = self.serving() {
			return serving.final_key();
		}
		self.with_backend(|state| dispatch!(state?, |channel| channel.read().final_key()))
	}

	/// The frame-precise point a replacement route should resume from: one past the
	/// last frame this copy produced. `None` if it produced nothing.
	///
	/// Survives the track aborting, which is when a route change asks.
	#[cfg(test)]
	pub(crate) fn resume_position(&self) -> Option<Position> {
		self.with_state(|state| state?.read().resume_position())
	}

	/// The error that aborted the track, kept even when the abort came after its declared end
	/// settled and so ended its readers cleanly.
	pub(in super::super) fn aborted(&self) -> Option<Error> {
		self.with_backend(|state| dispatch!(state?, |channel| channel.read().outcome.aborted().cloned()))
	}

	/// Poll for the track closing: no producer is left to write it, so nothing more
	/// will ever arrive. A name the broadcast serves nothing under reads as closed.
	pub(in super::super) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.with_backend(|state| {
			state.map_or(Poll::Ready(()), |state| {
				dispatch!(state, |channel| channel.poll_closed(waiter))
			})
		})
	}

	/// Poll for the track reaching a terminal state: `Ok(())` once it is complete
	/// (the final group was produced), `Err` once it closed or aborted before
	/// completing. This tells a track that truly ended from one whose serving route
	/// died mid-stream.
	pub(in super::super) fn poll_complete(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.with_backend(|state| {
			let state = match state {
				Some(Backend::Routed(front)) => return RoutedState::poll_complete(front, waiter),
				Some(Backend::Cached(copy)) => copy,
				None => return Poll::Ready(Err(Error::Dropped)),
			};
			match ready!(state.poll(waiter, |state| {
				if state.is_complete() {
					Poll::Ready(())
				} else {
					state.watch_tail(waiter);
					Poll::Pending
				}
			})) {
				Ok(_) => Poll::Ready(Ok(())),
				// Closed before completing. Read through the returned guard: it holds
				// the lock, so re-locking the channel here would deadlock.
				Err(closed) => Poll::Ready(Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped))),
			}
		})
	}
}

/// What a [`Subscribing`] counts in its track's [`Admits`] before it has a cursor.
pub(super) enum Placeholder {
	/// A reader's, within its local bounds.
	Reader(admits::Counted),
	/// Demand held for readers yet to subscribe.
	StandIn(admits::StandIn),
}

/// The pollable state of a [`Consumer::subscribe`]; awaited via the
/// [`kio::Pending`] wrapper, whose `DerefMut` exposes [`Self::update`].
pub struct Subscribing {
	/// A nested front can start following a viewer before its reader resolves.
	frontier: Weak<stats::Frontier>,
	pub(super) name: Arc<str>,
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) state: Active,
	pub(super) subscription: Preferences,
	/// The track that took this request over and the subscription on it, once seen; see
	/// [`Self::joined`].
	moved: OnceLock<Box<(Active, Preferences)>>,
	pub(super) stats: stats::Scope,
	/// The connection the subscriber serves, if a session's: see [`Self::seat`].
	pub(super) audience: Option<Audience>,
	/// What this subscription counts before it has a cursor: see [`Self::reading`] and
	/// [`Self::stand_in`]. Boxed: callers keep this in their own states.
	pub(super) admits: Option<Box<Placeholder>>,
}

impl Subscribing {
	/// The track this waits on and the subscription on it: those it was made with, or the
	/// created track that took the request over, joined the first time this sees it.
	fn joined(&self) -> (&Active, &Preferences) {
		if self.moved.get().is_none()
			&& let Some(successor) = self.state.successor()
			&& let Backend::Cached(copy) = &successor
		{
			let subscription = self.subscription.moved(copy);
			let _ = self.moved.set(Box::new((successor, subscription)));
		}
		match self.moved.get().map(Box::as_ref) {
			Some((state, subscription)) => (state, subscription),
			None => (&self.state, &self.subscription),
		}
	}

	/// Follows the relays the track comes through, for as long as the subscription lasts.
	#[cfg(feature = "async")]
	pub(crate) fn via(&self) -> Via {
		self.joined().0.passive().via()
	}

	/// Move what this counts on the track it waits on to the one that took it over, if one did.
	pub(in super::super) fn rejoin(&mut self) {
		let (Backend::Cached(copy), _) = self.joined() else {
			return;
		};
		if self.moved.get().is_none() {
			return;
		}
		let (cache, produced) = {
			let state = copy.read();
			(state.cache.clone(), state.cache.produced.clone())
		};
		if let Some(placeholder) = self.admits.take() {
			self.admits = Some(Box::new(match *placeholder {
				Placeholder::Reader(counted) => Placeholder::Reader(counted.moved(&cache)),
				Placeholder::StandIn(stand_in) => Placeholder::StandIn(stand_in.moved(&cache)),
			}));
		}
		if let Some(frontier) = self.frontier.upgrade() {
			frontier.follow(Some(produced));
		}
	}

	fn poll_info(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		loop {
			let handed = self.moved.get().is_some();
			let info = ready!(self.joined().0.poll_info(waiter));
			// Handed over since it looked: the track that took it over answers instead.
			if info.is_ok() || handed || self.state.successor().is_none() {
				return Poll::Ready(info);
			}
		}
	}

	/// Follow a physical copy immediately. A nested front needs its own
	/// reader to follow subsequent switches, so resolve it when possible.
	pub(in super::super) fn follow(&mut self, frontier: Option<&Arc<stats::Frontier>>) -> bool {
		self.frontier = frontier.map(Arc::downgrade).unwrap_or_default();
		let Some(frontier) = frontier else { return false };
		match self.joined().0 {
			Backend::Cached(copy) => {
				let produced = copy.read().cache.produced.clone();
				frontier.follow(Some(produced));
				false
			}
			Backend::Routed(_) => {
				frontier.follow(None);
				true
			}
		}
	}

	/// Count every group from `floor` below `cap` as admitted for a reader of `front` until
	/// the subscriber's cursor counts what it reads, for a reader that resolves this later:
	/// until then nothing knows which of them it will pick up, and one it would must not read
	/// on past its start. Called again as those local bounds move.
	pub(in super::super) fn reading(&mut self, front: Front, floor: u64, cap: Option<u64>) {
		let admitted = Admitted {
			groups: None,
			floor,
			cap,
		};
		self.rejoin();
		match self.admits.as_deref_mut() {
			Some(Placeholder::Reader(counted)) => counted.set(admitted),
			_ => {
				let cache = self.joined().0.cache();
				let counted = admits::Counted::new(cache, admitted, Some(front));
				self.admits = Some(Box::new(Placeholder::Reader(counted)));
			}
		}
	}

	/// Stand in for `front`'s readers, whose demand this subscription holds, admitting every
	/// group while none of them counts on the track: their own reading starts later, and a
	/// group that lands first is still theirs.
	pub(in super::super) fn stand_in(&mut self, front: Front) {
		let cache = self.joined().0.cache();
		self.admits = Some(Box::new(Placeholder::StandIn(admits::StandIn::new(cache, front))));
	}

	/// Count the subscriber in `audience`, the connection a logical track's reader serves, so
	/// a copy it reads knows that connection reads it too.
	pub(in super::super) fn seat(&mut self, audience: Option<Audience>) {
		self.audience = audience;
	}

	/// Lend the head `handoff` holds to group `key` of the subscribed copy; see
	/// [`Consumer::lend_head`].
	pub(in super::super) fn lend_head(&self, key: u64, handoff: &group::Handoff) {
		if let Backend::Cached(copy) = self.joined().0 {
			lend_head(&copy.passive(), key, handoff);
		}
	}

	/// Resolve the same track's info with this subscription already registered.
	pub(in super::super) fn info(&self) -> Resolving {
		Resolving {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			state: self.joined().0.clone(),
			moved: OnceLock::new(),
			stats: self.stats.clone(),
		}
	}

	/// Why the track was refused or aborted, if it was.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn refusal(&self) -> Option<Refusal> {
		dispatch!(self.joined().0, |channel| channel.read().outcome.refusal().cloned())
	}

	/// Poll until the peer confirms the subscription, yielding the [`Subscriber`].
	/// Errors if the track is aborted or not found.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Subscriber>> {
		let info = ready!(self.poll_info(waiter))?;
		Poll::Ready(Ok(self.subscriber(info, None)))
	}

	/// Resolve a route copy once, transferring its reader's count straight to the cursor.
	pub(in super::super) fn poll_reader(&mut self, waiter: &kio::Waiter) -> Poll<Result<Subscriber>> {
		let info = ready!(self.poll_info(waiter))?;
		self.rejoin();
		let counted = match self.admits.take().map(|placeholder| *placeholder) {
			Some(Placeholder::Reader(counted)) => Some(counted),
			_ => None,
		};
		Poll::Ready(Ok(self.subscriber(info, counted)))
	}

	fn subscriber(&self, info: Info, counted: Option<admits::Counted>) -> Subscriber {
		let (state, subscription) = self.joined();
		let inner = match state {
			Backend::Routed(front) => {
				let routes = front.read().data.clone();
				subscription.settle(|subscription| routes.serving().is_some_and(|copy| copy.reached(subscription)));
				Inner::Resume(
					Box::new(routes.subscribe(subscription.clone(), self.audience)),
					Logical {
						state: front.clone(),
						record: Record::default(),
						dropping: false,
						key_order: false,
						passed: 0,
						withdrawn: RangeSet::new(),
					},
				)
			}
			Backend::Cached(copy) => {
				subscription.settle(|subscription| copy.read().reached(subscription));
				Inner::Plain(Cursor::new(copy.clone(), subscription.clone(), counted))
			}
		};
		let seat = (self.audience).map(|audience| {
			// Seating wakes allocator watchers, so release the state guard first.
			let subscriptions = dispatch!(state, |channel| channel.read().subscriptions.clone());
			Seat::new(subscriptions, audience)
		});
		let mut subscriber = Subscriber {
			name: self.name.clone(),
			broadcast: self.broadcast.clone(),
			info,
			inner,
			stats: self.stats.clone(),
			stats_sub: None,
			_seat: seat,
			largest: Reported::default(),
			arrival_end: 0,
			parks: false,
			held: None,
		};
		// A fetch counts as a viewer only once a change makes it live.
		subscriber.joined();
		if let Inner::Resume(resume, _) = &subscriber.inner
			&& let Some(frontier) = self.frontier.upgrade()
		{
			resume.follow(Some(&frontier));
		}
		subscriber
	}

	/// Change the subscription preferences before (or after) it resolves.
	///
	/// Returns [`Error::Closed`] if the track already ended; the update is
	/// meaningless at that point and can usually be ignored.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.joined().1.update(subscription)
	}

	/// The subscription's preferences, which [`Preferences::edit`] changes by key.
	pub(in super::super) fn preferences(&self) -> &Preferences {
		self.joined().1
	}
}

impl kio::Task for Subscribing {
	type Output = Result<Subscriber>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// The pollable state of a [`Consumer::info`]; awaited via the
/// [`kio::Pending`] wrapper.
///
/// Counts as the track's [`Demand`] while held, answered or not.
pub struct Resolving {
	pub(super) name: Arc<str>,
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) state: Active,
	/// The track that took this request over, once seen; see [`Self::joined`].
	moved: OnceLock<Box<Active>>,
	pub(super) stats: stats::Scope,
}

impl Resolving {
	/// The track this resolves: the one it was made with, or the created track that took the
	/// request over, joined the first time this sees it.
	fn joined(&self) -> &Active {
		if self.moved.get().is_none()
			&& let Some(successor) = self.state.successor()
		{
			let _ = self.moved.set(Box::new(successor));
		}
		self.moved.get().map_or(&self.state, Box::as_ref)
	}

	/// Why the track was refused or aborted, if it was.
	pub(crate) fn refusal(&self) -> Option<Refusal> {
		dispatch!(self.joined(), |channel| channel.read().outcome.refusal().cloned())
	}

	/// A handle on the track instance this resolves, whatever its broadcast serves later.
	pub fn track(&self) -> Consumer {
		Consumer {
			name: self.name.clone(),
			meta: dispatch!(self.joined(), |channel| channel.read().meta),
			broadcast: self.broadcast.clone(),
			source: Source::Track(self.joined().passive()),
			stats: self.stats.clone(),
			largest: None,
		}
	}

	/// Poll until the track's [`Info`] is known, without subscribing to its groups.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		loop {
			let handed = self.moved.get().is_some();
			let info = ready!(self.joined().poll_info(waiter));
			// Handed over since it looked: the track that took it over answers instead.
			if info.is_ok() || handed || self.state.successor().is_none() {
				return Poll::Ready(info);
			}
		}
	}
}

impl kio::Task for Resolving {
	type Output = Result<Info>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// Join the fill covering `key`, or queue a one-group fill; `None` when no handler
/// exists to take one, or for the reserved key `u64::MAX`, which no group holds.
pub(super) fn queue(fills: &kio::Shared<FillState>, key: u64, request: &FetchOptions) -> Option<Box<fill::Join>> {
	let options = &request.options;
	let end = key.checked_add(1)?;
	let ask = fill::Ask {
		start: Position {
			group: key,
			frame: options.frame_start,
		},
		end,
		frame_end: request.end,
		skips: Default::default(),
		asking: fill::Asking {
			priority: options.priority,
			// One group either way, so it never turns a wider fill it joins newest first.
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		},
	};
	// The handler gate is atomic with a handler dropping (no fill stranded on a queue
	// nobody drains); with no handler, `Fetching::poll` fails fast.
	let (joins, _) = fills.lock().join(fills, &ask);
	// A fetch reads this one group, so its fill holds it for the fetch.
	let mut join = joins.into_iter().next()?;
	join.set_front(true);
	Some(Box::new(join))
}

/// One transport request, whose end may cut the stored copy short.
#[derive(Clone)]
pub(crate) struct FetchOptions {
	pub options: group::Fetch,
	pub end: Option<u64>,
}

/// The pollable state of a [`Consumer::fetch_group`].
///
/// Awaited via the [`kio::Pending`] wrapper; resolves to the
/// [`group::Consumer`] once the group lands in the track's cache (already present,
/// or produced after a wire FETCH), or a stream error if it can never exist. Drops return
/// `StreamError::NotFound`, while declared skips return `StreamError::Skip`.
pub struct Fetching {
	backend: Backend<CachedFetch, crate::util::SendBox<super::super::resume::Fetching>>,
	// Where the caller's read ends, short of what the backend filled.
	end: Option<u64>,
	stats: stats::Scope,
}

struct CachedFetch {
	state: kio::Consumer<TrackState>,
	fills: kio::Shared<FillState>,
	key: u64,
	// This caller's own start, so a cached group that begins above it is a miss
	// rather than a short answer.
	frame_start: u64,
	frame_end: Option<u64>,
	// This caller's priority, for a recovery fetch.
	priority: i8,
	// Whether this fetch refuses a group the publisher's max age expired, judged across the
	// whole cache. A cursor's head fill leaves it to the cursor, which judges its window.
	judges_drift: bool,
	// The fill this fetch joined; `None` on a cache hit, or when no handler existed to
	// queue on. Boxed: a miss already allocates, and the handle stays small.
	result: Option<Box<fill::Join>>,
	// The group already cached when the fetch was made, held so it stays wanted.
	// Boxed: a group consumer dwarfs the rest of the handle.
	hit: Option<Box<group::Consumer>>,
}

impl Fetching {
	/// A fetch of `key` from the track's own cache, queueing a fill for it only when
	/// the cache can't resolve it (cached, aborted, or past-final all resolve through
	/// [`Self::poll`] without one).
	pub(super) fn cached_or_queued(
		state: kio::Consumer<TrackState>,
		key: u64,
		request: FetchOptions,
		stats: stats::Scope,
		opened: crate::clock::Instant,
	) -> Self {
		Self {
			backend: Backend::Cached(CachedFetch::new(state, key, request, opened)),
			end: None,
			stats,
		}
	}

	/// Leave staleness to the caller, a cursor filling a head: it judges the group against
	/// its own window when it hands it out, where a newer group outside that window
	/// supersedes nothing.
	pub(super) fn unjudged(mut self) -> Self {
		if let Backend::Cached(fetch) = &mut self.backend {
			fetch.judges_drift = false;
		}
		self
	}
}

impl kio::Task for Fetching {
	type Output = Result<group::Consumer>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		// No group can occupy the exclusive end, even if a route has yet to arrive.
		if dispatch!(&self.backend, |fetch| fetch.key) == u64::MAX {
			return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
		}
		let result = match &mut self.backend {
			Backend::Routed(resume) => ready!(kio::Task::poll(&mut **resume, waiter)),
			Backend::Cached(fetch) => {
				let result = loop {
					let polled = fetch.poll_answer(waiter);
					// Created in the meantime: fetch from the track that took the request over,
					// which wakes this as it does.
					if let Some(moved) = fetch.moved() {
						*fetch = moved;
						continue;
					}
					match polled {
						Poll::Ready(Err(_)) if fetch.lapsed() => *fetch = fetch.again(fetch.state.clone()),
						polled => break ready!(polled),
					}
				};
				// Taken, so a batch fill can serve its next group even if the caller
				// keeps this fetch and its join.
				if let Some(join) = &fetch.result {
					join.took(fetch.key);
				}
				result
			}
		};
		Poll::Ready(result.map(|group| {
			let group = group.with_meter(self.stats.meter());
			match self.end {
				Some(end) => group.with_end(end),
				None => group,
			}
		}))
	}
}

impl Fetching {
	/// Follows the relays the group comes through while it is fetched.
	#[cfg(feature = "async")]
	pub(crate) fn via(&self) -> Via {
		match &self.backend {
			Backend::Cached(fetch) => Via::copy(fetch.state.read().cache.via.told()),
			Backend::Routed(resume) => Via::front(resume.route.clone()),
		}
	}

	/// Why an accepted group disappeared before this fetch could take it.
	/// A refusal has no accepted stream and must stand on its own.
	pub(in super::super) fn lost_answer(&self) -> Option<Error> {
		let Backend::Cached(fetch) = &self.backend else {
			return None;
		};
		let outcome = fetch.result.as_ref()?.outcome().read();
		if !outcome.is_accepted(fetch.key) || outcome.refused(fetch.key).is_some() {
			return None;
		}
		let partial = outcome.accepted_copy(fetch.key);
		drop(outcome);
		let group = partial.or_else(|| {
			fetch
				.state
				.read()
				.data
				.lookup
				.get(&fetch.key)
				.map(|slot| slot.serving().clone())
		})?;
		match group.poll_closed(&kio::Waiter::noop()) {
			Poll::Ready(Err(err)) => Some(err),
			_ => None,
		}
	}
}

impl CachedFetch {
	/// See [`Fetching::cached_or_queued`].
	fn new(state: kio::Consumer<TrackState>, key: u64, request: FetchOptions, opened: crate::clock::Instant) -> Self {
		let frames = group::Bounds {
			start: request.options.frame_start,
			end: request.end,
		};
		let due = state.read().expiring(key, opened);
		TrackState::expire(due, key, opened);
		let (fills, cached) = {
			let state = state.read();
			(state.data.fills.clone(), state.poll_fetch_cached(key, frames))
		};
		let result = match cached.is_pending() {
			true => queue(&fills, key, &request),
			false => None,
		};
		kio::sim_sometimes!(result.is_some(), "a fetch asks upstream");
		// Hold a hit until the caller polls, so an abandoned fetch cannot abort it.
		let hit = match cached {
			Poll::Ready(Ok(group)) => Some(Box::new(group)),
			_ => None,
		};
		Self {
			state,
			fills,
			key,
			frame_start: request.options.frame_start,
			frame_end: request.end,
			priority: request.options.priority,
			judges_drift: true,
			result,
			hit,
		}
	}

	/// The same fetch from the created track that took the request over, if one did; see
	/// [`Request::hand_over`].
	fn moved(&self) -> Option<Self> {
		if !self.state.is_closed() {
			return None;
		}
		let state = self.state.read().data.successor.clone()?.consume();
		Some(self.again(state))
	}

	/// Whether the group landed and was evicted before the fill this joined answered it, with
	/// room for a fill of its own to hold it this time.
	fn lapsed(&self) -> bool {
		(self.result.as_ref()).is_some_and(|join| join.outcome().read().is_lapsed(self.key))
			&& (self.state.read().unholdable(self.key..self.key + 1)).is_empty()
	}

	/// The group once it landed and the cache let it go before this fetch took it, with no room
	/// to hold it again: its reader boards a flight for it (see [`TrackState::lost_copy`]).
	/// `None` when no fill answered it, its source gave it up, or a fill of its own could hold it
	/// this time (see [`Self::lapsed`]).
	fn lost(&self) -> Option<group::Consumer> {
		let outcome = self.result.as_ref()?.outcome().read();
		let key = self.key;
		if !outcome.is_accepted(key) || outcome.refused(key).is_some() || !outcome.cut(&(key..key + 1)).is_empty() {
			return None;
		}
		drop(outcome);
		if self.lapsed() {
			return None;
		}
		let state = self.state.read();
		// A copy that failed rather than went is an answer of its own.
		if state.data.lookup.get(&key).is_some_and(Slot::has_failed) {
			return None;
		}
		let group = state.lost_copy(key)?;
		let expiry = self.expiry(state.cache.clone());
		drop(state);
		Some(self.resolve(group.consume(), &expiry))
	}

	/// What gives the group up while its reader waits on it.
	fn expiry(&self, cache: Arc<cache::Track>) -> Arc<dyn group::Expiry> {
		Arc::new(FetchExpiry {
			reading: Reading::new(self.state.clone(), cache),
			key: self.key,
			priority: self.priority,
			superseded: Superseded::default(),
		})
	}

	/// `group` for the caller, reading only the frames it asked for.
	fn resolve(&self, group: group::Consumer, expiry: &Arc<dyn group::Expiry>) -> group::Consumer {
		group
			.with_range(self.frame_start..)
			.with_end(self.frame_end)
			.with_expiry(expiry.clone())
	}

	/// The same fetch, made of `state` now.
	fn again(&self, state: kio::Consumer<TrackState>) -> Self {
		let opened = state.read().cache.pool().now_wall();
		let request = FetchOptions {
			options: group::Fetch {
				priority: self.priority,
				frame_start: self.frame_start,
				..Default::default()
			},
			end: self.frame_end,
		};
		Self {
			judges_drift: self.judges_drift,
			..Self::new(state, self.key, request, opened)
		}
	}

	fn poll_answer(&self, waiter: &kio::Waiter) -> Poll<Result<group::Consumer>> {
		let key = self.key;
		let frame_start = self.frame_start;
		let cache = {
			let state = self.state.read();
			let budget = clamp_max_delay(Duration::MAX, state.max_age_bound());
			let _ = state.cache.wakes().watch_landing(key, waiter);
			if self.judges_drift && state.poll_drifted(key, &Servable::ALL, budget, None, waiter) {
				return Poll::Ready(Err(Error::Stream(StreamError::Old)));
			}
			state.cache.clone()
		};

		// Hand back a consumer sitting where the caller asked rather than at the group's
		// own start. Coverage was checked first, so this can only skip frames they excluded.
		let expiry = self.expiry(cache);
		let resolve = |group: group::Consumer| self.resolve(group, &expiry);
		if let Some(group) = &self.hit {
			return Poll::Ready(Ok(resolve((**group).clone())));
		}

		let frames = group::Bounds {
			start: frame_start,
			end: self.frame_end,
		};
		let poll_cached = || loop {
			match self.state.poll(waiter, |state| state.poll_fetch_cached(key, frames)) {
				Poll::Ready(Ok(res)) => return Poll::Ready(res.map(resolve)),
				// A track whose producer left may still take the fill this fetch joined, whose
				// answer wakes it. Its history ends with its broadcast, which wakes no reader of
				// the closed track, so this waits on that too, then judges the track once more.
				Poll::Ready(Err(closed)) if self.result.is_some() && closed.serves_history() => drop(closed),
				Poll::Ready(Err(closed)) => {
					return Poll::Ready(Err(closed.outcome.aborted().cloned().unwrap_or(Error::Dropped)));
				}
				Poll::Pending => return Poll::Pending,
			}
			let history = self.fills.poll(waiter, |fills| match fills.serves_history() {
				true => Poll::Pending,
				false => Poll::Ready(()),
			});
			if history.is_pending() {
				return Poll::Pending;
			}
		};
		if let Poll::Ready(res) = poll_cached() {
			return Poll::Ready(res);
		}

		// Handler side.
		let Some(result) = self.result.as_ref() else {
			// Never queued: no handler existed when the fetch was made. Fail fast while
			// that's still true; a handler that appeared since may yet fill the cache.
			return match self.fills.poll(waiter, |fills| match fills.has_handlers() {
				false => Poll::Ready(()),
				true => Poll::Pending,
			}) {
				Poll::Ready(_guard) => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
				Poll::Pending => Poll::Pending,
			};
		};

		// An answered fill fails a joined fetch the cache cannot cover. The channel
		// closing without an answer means its handlers went away.
		let (err, partial) = match result.outcome().poll(waiter, |outcome| match outcome.refused(key) {
			Some(err) => Poll::Ready((err.clone(), None)),
			// Produced, so a miss would be a lie.
			None if outcome.is_lapsed(key) => Poll::Ready((Error::Stream(StreamError::Evicted), None)),
			None if outcome.is_accepted(key) => {
				Poll::Ready((Error::Stream(StreamError::NotFound), outcome.partial(key, frames)))
			}
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(res)) => res,
			Poll::Ready(Err(_closed)) => (Error::Stream(StreamError::NotFound), None),
			Poll::Pending => return Poll::Pending,
		};
		// An accept caches the group before it answers the channel, which may land
		// between the track check above and this one: look again before failing.
		if let Poll::Ready(res) = poll_cached() {
			return Poll::Ready(res);
		}
		// A later copy displaced the one accepted for this fetch from the cache.
		if let Some(group) = partial.as_ref().and_then(group::Handle::try_consume) {
			return Poll::Ready(Ok(resolve(group)));
		}
		// Only once nothing above settled the fetch, such as the group going stale.
		Poll::Ready(self.lost().ok_or(err))
	}
}

/// What a publisher knows of where its delivery can start; see [`Subscriber::delivery_start`].
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) struct Opening<'a, V> {
	/// The first group going out.
	pub first: u64,
	/// Where the source's feed starts (see [`Subscriber::poll_start`]), if it names one.
	pub source: Option<u64>,
	/// The runs the publisher gave up before delivery started, which it can't start in.
	pub given_up: &'a RangeMap<u64, V>,
	/// Whether the publisher can serve a held group from the frames asked of it.
	pub serves: &'a dyn Fn(&group::Consumer) -> bool,
}

/// [`Consumer::lend_head`], on the cached `copy`. The head is built only once the copy has a
/// use for it, so every reader resuming the group there after the first costs one check.
fn lend_head(copy: &kio::ConsumerPassive<TrackState>, key: u64, handoff: &group::Handoff) {
	let Some(extent) = handoff.extent() else {
		return;
	};
	{
		let state = copy.read();
		if !state.borrows(key, &extent) {
			return state.settle_loan(key);
		}
	}
	let Some(head) = handoff.head() else {
		return;
	};
	let copies = copy.read().lend(key, &head);
	if copies.is_empty() {
		return;
	}
	for group in copies {
		group.adopt_head(&head);
	}
	copy.read().settle_loan(key);
}
