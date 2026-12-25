//! Exact routes, prefix claims, announcement handles, and route timers.

use super::*;

/// An exact route on an origin: one path, owning the broadcast published there.
///
/// On the publishing side ownership runs origin → route → broadcast → track → group →
/// frame. Created by [`Producer::route`], or by [`Request::route`] to answer a request
/// with the path's own route. A prefix served on demand is a [`Claim`] instead.
///
/// A route mints its identity when it is created and keeps it for its lifetime, across
/// [`withdraw`](Self::withdraw), [`announce`](Self::announce) and reconnects, since it
/// owns the same broadcast and its keys continue. A new run is a new route.
///
/// ```
/// # fn run(origin: moq_net::origin::Producer) -> Result<(), moq_net::Error> {
/// use moq_net::origin::RouteOptions;
///
/// // Fill the catalog before readers can find it.
/// let route = origin.route("live/alice", RouteOptions::hidden())?;
/// let _catalog = route.broadcast().create_track("catalog.json", None).ok_or(moq_net::Error::Duplicate)?;
/// route.announce()?; // visible now, same identity
/// route.set_cost(5)?; // re-prices in place
/// route.withdraw(); // hidden; announce() again continues the same stream
/// # Ok(())
/// # }
/// ```
///
/// Clones share one route. Dropping the last clone retracts it, and so does closing
/// its broadcast. The broadcast lives on for the subscriptions already on it for as
/// long as another of its producer handles does. The route keeps the origin's
/// [`Driver`] running, so a publisher can drop every [`Producer`] and keep serving.
#[derive(Clone)]
#[must_use = "dropping the last clone of a route retracts it"]
pub struct Route {
	// Declared first so the advertisement retracts before the broadcast handle drops.
	pub(super) state: Arc<RouteState>,
	pub(super) broadcast: broadcast::Producer,
}

/// A prefix route on an origin: a claim that every path beneath a prefix can be served,
/// answering each request as it arrives.
///
/// Created by [`Producer::claim`]. Requests arrive on [`Self::poll_requested`]; answer
/// each by serving a broadcast already held or by creating the path's own [`Route`].
///
/// Clones share one claim. Dropping the last clone retracts it and refuses the requests
/// still waiting. The claim keeps the origin's [`Driver`] running.
#[derive(Clone)]
#[must_use = "dropping the last clone of a claim retracts it"]
pub struct Claim {
	pub(super) state: Arc<RouteState>,
	/// The queue requests arrive on.
	pub(super) server: kio::Shared<ServeState>,
	/// Present for an application's claim, whose requests may create their own exact
	/// routes. A session-forwarded request can only serve its peer's broadcast.
	pub(super) publisher: Option<Arc<Producer>>,
}

/// What a [`Route`] and a [`Claim`] share: the advertisement and how it is changed.
pub(super) struct RouteState {
	/// The advertisement, retracted on drop.
	pub(super) announcement: AnnounceProducer,
	pub(super) control: kio::Lock<RouteControl>,
	/// Whether a session landed it for its peer, so dropping it means the session lost
	/// the route ([`RouteKind::Offline`]), not that its origin ended it.
	pub(super) forwarded: bool,
	/// A route is lifecycle work: the origin's driver keeps running for as long as one
	/// lives, even once every producer handle is gone. `None` once [`Claim::disown`]ed.
	pub(super) keepalive: std::sync::Mutex<Option<Keepalive>>,
}

/// What a route advertises when it announces, changed under one lock so concurrent
/// announces, withdrawals and re-prices land in order.
pub(super) struct RouteControl {
	pub(super) options: RouteOptions,
	/// The identity and epoch the route advertises.
	identity: (Identity, u64),
	/// The request a job's route releases when it first announces.
	request: Option<ListedClaim>,
}

impl RouteControl {
	pub(super) fn new(options: RouteOptions, announcement: &AnnounceProducer, request: Option<ListedClaim>) -> Self {
		let identity = announcement.identity().expect("a route just inserted has its entries");
		Self {
			options,
			identity,
			request,
		}
	}

	/// What to advertise.
	fn info(&self) -> RouteInfo {
		let (identity, epoch) = &self.identity;
		RouteInfo {
			identity: Some(identity.clone()),
			epoch: *epoch,
			..self.options.info()
		}
	}
}

impl RouteState {
	/// The broadcast closed: retract the route for good and refuse a job's unanswered
	/// request.
	pub(super) fn ended(&self) {
		// Retracted under the control lock, so an announce racing the close either lands
		// first or finds the entries gone, never advertises after it.
		let mut control = self.control.lock();
		let request = control.request.take();
		self.announcement.retract(Retract::Ended);
		drop(control);
		// Dropped outside every lock: refusing it wakes the requesters.
		drop(request);
	}
}

impl RouteState {
	/// See [`Route::identity`] and [`Claim::identity`].
	fn identity(&self) -> Identity {
		self.control.lock().identity.0.clone()
	}

	/// See [`Route::withdraw`] and [`Claim::withdraw`].
	fn withdraw(&self) {
		let _control = self.control.lock();
		self.announcement.withdraw();
	}

	/// See [`Route::is_announced`] and [`Claim::is_announced`].
	fn is_announced(&self) -> bool {
		self.announcement.route().is_some()
	}

	/// Apply `update` to the options, re-advertising a visible route in place. A failed
	/// change keeps the options as they were, so a closed route holds nothing it was given.
	fn change(&self, update: impl FnOnce(&mut RouteOptions)) -> Result<(), Error> {
		let mut control = self.control.lock();
		let previous = control.options.clone();
		update(&mut control.options);
		// One rollback for both failures: closed before the check, or between it and the update.
		let result = match self.announcement.is_live() {
			Ok(true) => self.announcement.update_if(control.info(), |_| true).map(drop),
			Ok(false) if control.options.cost != previous.cost => self.announcement.priced(control.options.cost),
			Ok(false) => Ok(()),
			Err(err) => Err(err),
		};
		if result.is_err() {
			control.options = previous;
		}
		result
	}
}

impl Route {
	/// The broadcast this route owns, to fill with tracks.
	pub fn broadcast(&self) -> &broadcast::Producer {
		&self.broadcast
	}

	/// The stream this route serves, minted when it was created unless
	/// [`RouteOptions::with_identity`] named one, and fixed for the route's life.
	pub fn identity(&self) -> Identity {
		self.state.identity()
	}

	/// Make the route visible, or keep it so. Idempotent.
	///
	/// Visible to local consumers before it returns. A job's route ([`Request::route`])
	/// also releases the requesters waiting on its path through the claim, which resolve
	/// it afresh: onto this route, under its own identity, unless pinned to the claim's.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped, and with [`StreamError::Unroutable`](crate::StreamError::Unroutable), announcing nothing, when a
	/// job's request was released or its claim retracted meanwhile: that route can never
	/// announce. A job's route priced above its visible claim at the claim's own path (see
	/// [`Request::route`]) fails the same way, and its first announce can never be retried.
	pub fn announce(&self) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		let info = control.info();
		let Some(request) = control.request.take() else {
			return self.state.announcement.update_if(info, |_| true).map(|_| ());
		};
		// Taken under the table lock that every release takes first, so the route lands
		// only for a request still pending and no release can slip in between.
		let admitted = self.state.announcement.update_if(info, |table| {
			// The claim's entries leave the table before its retraction releases the
			// request, so one gone from it no longer answers, even before that release.
			let home = table.routes.covering(&request.path).any(|entry| {
				entry
					.server
					.as_ref()
					.is_some_and(|server| server.is_clone(&request.home))
			});
			home && request.home.lock().take(&request.path, &request.producer).is_some()
		});
		if !matches!(admitted, Ok(true)) {
			// A failed answer can never announce. Retracted under the control lock, as
			// `ended` does, so a clone's racing announce finds the entries gone rather than
			// advertising through the ordinary branch now that the request is taken.
			self.state.announcement.retract(Retract::Ended);
			drop(control);
			drop(request);
			return Err(admitted.err().unwrap_or(Error::Stream(crate::StreamError::Unroutable)));
		}
		drop(control);
		// The claim's identity is not this route's, so the claim never answers with it: that
		// would hand its requesters another stream than the one they resolved. Released
		// instead, and outside every lock, since a front re-entering the table must not find
		// it held: an unpinned front no longer finds the claim winning the path, so it asks
		// this route, while one pinned to the claim's identity ends.
		if let Ok(mut pending) = request.producer.write() {
			pending
				.resolved
				.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
		}
		Ok(())
	}

	/// Hide the route from everyone, local and remote alike, keeping its broadcast and
	/// identity: [`Self::announce`] brings the same stream back. Requests for the path
	/// fail with [`StreamError::Unroutable`](crate::StreamError::Unroutable) meanwhile, while tracks already in flight carry
	/// on to their own end. Idempotent.
	pub fn withdraw(&self) {
		self.state.withdraw()
	}

	/// Whether the route is visible.
	pub fn is_announced(&self) -> bool {
		self.state.is_announced()
	}

	/// Re-price the route: lower wins among routes covering the same prefix and anonymity.
	/// A visible route changes in place, as an update to its readers; a hidden one
	/// keeps the price for when it next announces.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped, and with [`StreamError::Unroutable`](crate::StreamError::Unroutable), keeping the old price, when a
	/// job's route would cost more than its visible claim at the claim's own path (see
	/// [`Request::route`]).
	pub fn set_cost(&self, cost: impl Into<Cost>) -> Result<(), Error> {
		let cost = cost.into();
		self.state.change(|options| options.cost = cost)
	}

	/// Swap the credential the advertising request carries; see [`RouteOptions::with_auth`].
	/// `None` advertises under the session's scope.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped.
	pub fn set_auth(&self, auth: Option<crate::auth::Credential>) -> Result<(), Error> {
		self.state.change(|options| options.auth = auth)
	}

	/// The route metadata as advertised, or `None` while hidden.
	#[cfg(test)]
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		self.state.announcement.route()
	}

	/// Announce with `info` as given, identity included when it names one, as a
	/// session's update does: for tests that shape an exact route's metadata.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn announce_info(&self, mut info: RouteInfo) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		match &info.identity {
			Some(identity) => {
				control.identity = (identity.clone(), info.epoch);
			}
			None => {
				info.identity = Some(control.identity.0.clone());
				info.epoch = control.identity.1;
			}
		}
		control.options.cost = info.cost;
		control.options.auth = info.auth.clone();
		self.state.announcement.update_if(info, |_| true).map(|_| ())
	}
}

impl Claim {
	/// The stream this claim serves, minted when it was created unless
	/// [`RouteOptions::with_identity`] named one. A session's claim follows its peer's.
	pub fn identity(&self) -> Identity {
		self.state.identity()
	}

	/// Make the claim visible, or keep it so. Idempotent. Visible to local consumers
	/// before it returns.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped, and with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable), staying hidden, when it would cost less than a visible job's
	/// route at the claim's own path (see [`Request::route`]).
	pub fn announce(&self) -> Result<(), Error> {
		let control = self.state.control.lock();
		self.state.announcement.update_if(control.info(), |_| true).map(|_| ())
	}

	/// Hide the claim from everyone, local and remote alike, keeping its identity:
	/// [`Self::announce`] brings it back. Requests beneath it fail with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable) meanwhile. Idempotent.
	pub fn withdraw(&self) {
		self.state.withdraw()
	}

	/// Whether the claim is visible.
	pub fn is_announced(&self) -> bool {
		self.state.is_announced()
	}

	/// Re-price the claim: lower wins among routes covering the same prefix and anonymity.
	/// A visible claim changes in place, as an update to its readers; a hidden one
	/// keeps the price for when it next announces.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped, and with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable), keeping the old price, when the claim would cost less than a
	/// visible job's route at the claim's own path (see [`Request::route`]).
	pub fn set_cost(&self, cost: impl Into<Cost>) -> Result<(), Error> {
		let cost = cost.into();
		self.state.change(|options| options.cost = cost)
	}

	/// Swap the credential the advertising request carries; see [`RouteOptions::with_auth`].
	/// `None` advertises under the session's scope.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped.
	pub fn set_auth(&self, auth: Option<crate::auth::Credential>) -> Result<(), Error> {
		self.state.change(|options| options.auth = auth)
	}

	/// The next path a consumer requests beneath this claim, as a [`Request`] to answer.
	///
	/// Takes `&self` so a handler can answer from one task while another re-prices the
	/// claim; concurrent callers each receive distinct requests. Returns `None` once the
	/// claim is retracted or the origin's [`Driver`] was dropped, so handler loops end.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested(&self, waiter: &kio::Waiter) -> Poll<Option<Request>> {
		loop {
			let mut state = ready!(self.server.poll(waiter, |state| {
				if state.closed || state.requests.has_queued() {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			}));

			// The teardown already drained the queue, so there is nothing left to pop.
			if state.closed {
				return Poll::Ready(None);
			}

			let path = state.requests.pop().expect("predicate guaranteed a request");
			// The popped request stays pending, so a repeat request in the window between
			// hand-off and answer coalesces onto it instead of re-invoking the handler. The
			// producer is a shared clone; answering or dropping the `Request` removes the
			// entry. This mirrors how `poll_requested_track` keeps a served track
			// discoverable via the weak cache across the same window.
			let producer = state.requests.get(&path).expect("popped key must be pending").clone();
			drop(state);
			let request = ListedClaim {
				path,
				producer,
				home: self.server.clone(),
				publisher: self.publisher.clone(),
			};
			let request = Request(request);
			if self.publisher.is_some() && self.publishes(request.path()) {
				// Only a request pinned to this claim's identity reaches it while a broadcast
				// this origin publishes wins the path, such as the job answering it: that
				// stream is not the claim's, so the claim refuses rather than start another.
				request.reject(Error::Stream(crate::StreamError::Unroutable));
				continue;
			}
			return Poll::Ready(Some(request));
		}
	}

	/// Whether a broadcast this origin publishes under another identity wins `path`. Read
	/// without the queue's lock, which the table's is never taken under.
	fn publishes(&self, path: &Path) -> bool {
		let identity = self.state.identity();
		publishes(&self.state.announcement.shared.read(), path, &identity)
	}

	/// The claim metadata as advertised, or `None` while hidden.
	#[cfg(test)]
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		self.state.announcement.route()
	}

	/// The queue the claim's requests arrive on, for tests that inspect it.
	#[cfg(test)]
	pub(super) fn server(&self) -> &kio::Shared<ServeState> {
		&self.server
	}

	/// Replace a forwarded claim's metadata in place, taken as given.
	///
	/// A claim naming no [`RouteInfo::identity`], or the same one, re-prices: consumers
	/// observe an update and every handle survives. Another identity is another stream:
	/// consumers see a restart, and a re-request never joins what was resolved under the
	/// old one. Requests still waiting on this handle carry over: the handler is asked
	/// again under the new identity, and its answer to a request asked before the change
	/// is dropped, never served under the new one. A request pinned to the old identity
	/// is refused with [`StreamError::Unroutable`]. The answers already served are forgotten,
	/// so the next request for one of those paths asks the handler again too. The
	/// broadcasts it served keep running for the subscriptions already on them.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn update(&self, info: RouteInfo) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		if let Some(identity) = &info.identity {
			control.identity = (identity.clone(), info.epoch);
		}
		control.options.cost = info.cost;
		control.options.auth = info.auth.clone();
		self.state.announcement.update(info)
	}

	/// Retire an explicit peer withdrawal, hiding derived paths only once its
	/// last live advertisement at the prefix is gone. Readers see it end. A lost
	/// session just drops, and readers see it go offline.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn withdrawn(self) {
		self.state.announcement.retract(Retract::Withdrawn);
	}

	/// The route layer let go of the claim this follows: every copy of it the table holds,
	/// each of the same identity and [`Lane::lifecycle`] from any claimant at any epoch, goes with this one
	/// under one lock, rather than readers seeing the rest in turn as their sessions
	/// retract them. They end with `ended`, else go offline.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn retire(self, ended: bool) {
		self.state.announcement.retract(Retract::Retired { ended });
	}

	/// Retire a route its announcer ended without a hop chain to stale, such as a
	/// moq-transport PUBLISH_NAMESPACE_DONE: readers see it end, not go offline.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn ended(self) {
		self.state.announcement.retract(Retract::Ended);
	}
}

impl Drop for RouteState {
	fn drop(&mut self) {
		// Retract before a job's unanswered request drops, so its requesters are refused
		// rather than asked again through this route.
		self.announcement.retract(match self.forwarded {
			true => Retract::Lost,
			false => Retract::Ended,
		});
	}
}

/// Why an advertisement leaves the table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Retract {
	/// The session it arrived on lost it: readers see it go offline.
	Lost,
	/// Its announcer ended it: readers see it end.
	Ended,
	/// A peer withdrew it, which also stales the routes derived through that peer.
	Withdrawn,
	/// The route layer let go of the claim it follows: see [`Claim::retire`]. Ended, it
	/// stales as [`Self::Withdrawn`] does.
	Retired { ended: bool },
}

/// The write half of an advertisement: a live claim that paths under a prefix can be
/// served.
///
/// Held by a [`Route`]; dropping it retracts the route, which [`Routes`]s
/// observe and sessions withdraw from their peers.
#[must_use = "dropping an announcement retracts the route"]
pub(crate) struct AnnounceProducer {
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	/// The table entries this advertisement created, by prefix and id. A prefix
	/// remains unchanged; scopes only filter its visibility and requests.
	pub(super) entries: Vec<(Path, u64)>,
	/// The ingress counters an advertised interval's announce guard comes from.
	pub(super) ingress: stats::Scope,
	/// Ingress announce stats guard, held only while the entries are advertised.
	pub(super) guard: kio::Lock<Option<stats::Announce>>,
}

impl AnnounceProducer {
	/// Replace the route in place, identity included when it names one; see
	/// [`Claim::update`].
	///
	/// The prefix is fixed at announce time and a [`RouteInfo`] cannot name one: to
	/// move an advertisement, drop this and announce again. Fails with
	/// [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	#[cfg(any(feature = "async", test))]
	pub fn update(&self, route: RouteInfo) -> Result<(), Error> {
		self.update_if(route, |_| true).map(|_| ())
	}

	/// [`Self::update`] once `admit` agrees, returning whether it did. `admit` runs
	/// under the table lock, so nothing ordered after that lock (a release, a
	/// retraction, the teardown) can change its answer before the route lands.
	fn update_if(&self, route: RouteInfo, admit: impl FnOnce(&OriginState) -> bool) -> Result<bool, Error> {
		let mut shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		if !self
			.entries
			.iter()
			.all(|(prefix, id)| shared.routes.entry(prefix, *id).is_some())
		{
			return Err(Error::Closed);
		}
		if self.inverts(&shared, route.cost) {
			return Err(Error::Stream(crate::StreamError::Unroutable));
		}
		if !admit(&shared) {
			return Ok(false);
		}
		// The requests an identity change released, refused once the table lock is gone: the
		// refusal wakes their fronts, which read the table.
		let mut released = Vec::new();
		for (prefix, id) in &self.entries {
			shared.reannounced(prefix, &route.hops);
			let stale = shared.withdrawn_through(prefix, &route.hops);
			let stamp = shared.next_route;
			shared.next_route += 1;
			// Each entry keeps its advertised prefix; only the metadata moves.
			let edited = shared.routes.edit(prefix, *id, |entry| {
				let held = (
					entry.live(),
					entry.specificity(),
					route_rank(entry),
					entry.identity.clone(),
					entry.epoch,
				);
				if let Some(identity) = &route.identity {
					// Another stream: what its server was asked, or answered, for the old one is
					// not its own. Under the table lock, so no front sees the new identity while
					// an old answer can still land. A higher epoch of the same one continues it.
					if *identity != entry.identity
						&& let Some(server) = &entry.server
					{
						released.extend(server.lock().renew());
					}
					entry.identity = identity.clone();
					entry.epoch = route.epoch;
				}
				entry.hops = route.hops.clone();
				entry.stale = stale;
				entry.cost = route.cost;
				entry.auth = route.auth.clone();
				entry.via = route.via;
				entry.peer_node = route.peer_node;
				entry.node = route.node;
				entry.lane = Lane {
					above: route.lane.above.saturating_add(entry.below),
					..route.lane.clone()
				};
				entry.draining = route.draining;
				entry.available = route.available;
				entry.marked = route.marked;
				entry.advertised = true;
				if held
					!= (
						true,
						entry.specificity(),
						route_rank(entry),
						entry.identity.clone(),
						entry.epoch,
					) {
					entry.since = stamp;
				}
			});
			if edited.is_none() {
				return Err(Error::Closed);
			}
			shared.sync_route(prefix, Gone::End);
			shared.prune_withdrawn(prefix);
		}
		// Under the table lock, as withdrawing and retracting clear it, so a racing one
		// never leaves the guard held for entries no longer advertised.
		self.guard.lock().get_or_insert_with(|| self.ingress.announce());
		drop(shared);
		for producer in released {
			if let Ok(mut request) = producer.write() {
				request
					.resolved
					.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
			}
		}
		Ok(true)
	}

	/// Whether advertising `cost` would price a job's route above its claim at the claim's
	/// own path, or the claim below one of its live jobs there. Both rank in one tier, where
	/// cost comes before a broadcast published here, so the claim would keep winning the path
	/// its job answers and ask its handler for another job, on this origin and at every relay.
	/// A job beneath a broader claim is more specific and wins whatever it costs.
	fn inverts(&self, table: &OriginState, cost: Cost) -> bool {
		self.entries.iter().any(|(prefix, id)| {
			let Some(entry) = table.routes.entry(prefix, *id) else {
				return false;
			};
			let depth = prefix.parts().count();
			// Only a handler's job and its claim invert, so a prefix without one is skipped
			// whatever else it holds.
			let Some(node) = table.routes.node(prefix).filter(|node| node.jobs > 0) else {
				return false;
			};
			let mut at = node.iter().filter(|other| other.id != *id && other.live());
			match (&entry.job, &entry.server) {
				(Some(claim), _) => at.any(|other| {
					other.server.as_ref().is_some_and(|server| server.is_clone(claim))
						&& other.specificity() == depth
						&& cost > other.cost
				}),
				(None, Some(server)) if entry.specificity() == depth => {
					at.any(|other| other.job.as_ref().is_some_and(|claim| claim.is_clone(server)) && other.cost > cost)
				}
				_ => false,
			}
		})
	}

	/// Refuse `cost` with [`StreamError::Unroutable`] where it [inverts](Self::inverts) a job and its
	/// claim, for a hidden route that keeps the price until it next announces, which checks again.
	pub(super) fn priced(&self, cost: Cost) -> Result<(), Error> {
		let shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		match self.inverts(&shared, cost) {
			true => Err(Error::Stream(crate::StreamError::Unroutable)),
			false => Ok(()),
		}
	}

	/// The identity and epoch the entries carry, or `None` once they are gone.
	fn identity(&self) -> Option<(Identity, u64)> {
		let shared = self.shared.lock();
		let (prefix, id) = self.entries.first()?;
		let entry = shared.routes.entry(prefix, *id)?;
		Some((entry.identity.clone(), entry.epoch))
	}

	/// Whether the entries are advertised, or [`Error::Closed`] once they are gone.
	fn is_live(&self) -> Result<bool, Error> {
		let shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		let mut advertised = false;
		for (prefix, id) in &self.entries {
			advertised |= shared.routes.entry(prefix, *id).ok_or(Error::Closed)?.advertised;
		}
		Ok(advertised)
	}

	/// The route as last given, while advertised: every entry carries the same one.
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		let shared = self.shared.lock();
		let (prefix, id) = self.entries.first()?;
		let entry = shared.routes.entry(prefix, *id).filter(|entry| entry.advertised)?;
		Some(RouteInfo {
			identity: Some(entry.identity.clone()),
			epoch: entry.epoch,
			hops: entry.hops.clone(),
			cost: entry.cost,
			auth: entry.auth.clone(),
			via: entry.via,
			peer_node: entry.peer_node,
			node: entry.node,
			lane: Lane {
				above: entry.lane.above.saturating_sub(entry.below),
				..entry.lane.clone()
			},
			draining: entry.draining,
			available: entry.available,
			marked: entry.marked,
		})
	}

	/// Hide the entries from everyone, local and remote alike: cursors see a
	/// retraction and requests stop resolving through them. The entries stay,
	/// so announcing again restores the same route. What [`Route::withdraw`] does.
	///
	/// A prefix route's pending requests, queued or handed to a handler, are released
	/// under the table lock, so an answer prepared for one, such as a hidden job route,
	/// can no longer land once the route is withdrawn.
	fn withdraw(&self) {
		let mut shared = self.shared.lock();
		let guard = self.guard.lock().take();
		let mut released = Vec::new();
		for (prefix, id) in &self.entries {
			let withdrawn = shared.routes.edit(prefix, *id, |entry| {
				if !entry.advertised {
					return false;
				}
				entry.advertised = false;
				if let Some(server) = &entry.server {
					released.extend(server.lock().renew());
				}
				true
			});
			if withdrawn == Some(true) {
				shared.sync_route(prefix, Gone::End);
			}
		}
		drop(shared);
		drop(guard);
		// Refused once the table lock is gone: the refusal wakes their fronts, which read
		// the table.
		for producer in released {
			if let Ok(mut request) = producer.write() {
				request
					.resolved
					.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
			}
		}
	}

	/// Retract the route now: remove its table entries and reject anything still
	/// waiting on its queue. Idempotent, and what dropping the advertisement does.
	fn retract(&self, how: Retract) {
		let mut shared = self.shared.lock();
		let guard = self.guard.lock().take();
		let mut servers = Vec::new();
		for (prefix, id) in &self.entries {
			let Some(entry) = shared.routes.remove(prefix, *id) else {
				continue;
			};
			servers.extend(entry.server.clone());
			// Retiring copies changes what other routes show, so every cursor looks again.
			let retired = matches!(how, Retract::Retired { .. }) && shared.retire_copies(&entry);
			// A peer remains reachable while any of its sessions advertises this
			// prefix. Remove this session's route before testing the remaining
			// claims, under the same lock, so overlapping withdrawals cannot
			// invalidate a newer advertisement or miss the last withdrawal. A live copy
			// of the same lite-07 claim, such as one a later showing serves over another
			// chain, says its claimant still advertises it too. Retired, the route layer
			// already let go of every copy of this showing, so a live copy left from
			// another claimant whose chain passes through the peer is a later showing it
			// still serves there.
			let same_claim = |other: &RouteEntry, peer: &Hop| {
				let claimant = other.node == entry.node
					|| (matches!(how, Retract::Retired { .. }) && other.node.is_some() && other.hops.contains(peer));
				entry.node.is_some() && claimant && other.identity == entry.identity
			};
			if matches!(how, Retract::Withdrawn | Retract::Retired { ended: true })
				&& let Some(&peer) = entry.hops.iter().last()
				&& peer != Hop::UNKNOWN
				&& !shared.routes.node(prefix).is_some_and(|node| {
					node.sent_by(&peer)
						|| node
							.of(&entry.identity)
							.any(|other| other.live() && same_claim(other, &peer))
				}) {
				shared.withdrawn.entry(prefix.clone()).or_default().insert(peer);
				shared.restale(prefix, peer);
			}
			let gone = match how {
				Retract::Lost | Retract::Retired { ended: false } => Gone::Offline,
				Retract::Ended | Retract::Withdrawn | Retract::Retired { ended: true } => Gone::End,
			};
			let changed = match retired {
				true => Changed::Any,
				false => Changed::Removed(&entry),
			};
			shared.sync_changed(&entry.prefix, gone, changed);
			shared.prune_withdrawn(&entry.prefix);
		}
		drop(shared);
		drop(guard);
		// Reject anything still waiting on this route's server; a request already
		// handed to the handler resolves through its own `Request`. Closing wakes
		// the server's waiters, so it runs after the table unlocks; the entries
		// already left it, so nothing new routes here meanwhile, and a job route
		// answering one of them finds its prefix route gone (see [`Route::announce`]).
		for server in servers {
			let released = {
				let mut server = server.lock();
				server.closed = true;
				server.requests.drain_all()
			};
			for producer in released {
				if let Ok(mut request) = producer.write() {
					request
						.resolved
						.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
				}
			}
		}
	}
}

impl Drop for AnnounceProducer {
	fn drop(&mut self) {
		self.retract(Retract::Ended);
	}
}

/// Feeds a route layer node the routes this node serves itself, best per prefix,
/// for as long as the origin lives.
pub(super) struct OwnClaims {
	pub(super) routes: Routes,
	/// The same routes, less those learned on an upstream link.
	pub(super) downstream: Routes,
	/// The same routes, less those that entered from a cluster peer or upstream: the
	/// local view ([`Consumer::local`]).
	pub(super) here: Routes,
	/// The claim fed at each prefix: its identity, and whether another node announced it.
	pub(super) best: HashMap<Path, (Identity, crate::route::node::Claim, bool)>,
	/// The identity at each prefix that a route not learned upstream serves.
	pub(super) unmarked: HashMap<Path, Identity>,
	/// The identity at each prefix that a route in the local view serves.
	pub(super) entered: HashMap<Path, Identity>,
	/// Claims that left since the last feed, told after it: a successor at the same
	/// prefix must reach the node first, or a peer reading the two apart sees an end.
	pub(super) gone: BTreeMap<crate::route::node::Broadcast, crate::route::node::Change>,
	/// Whether the origin forwards. One that does not tells no peer a claim it learned.
	pub(super) proxy: bool,
	pub(super) node: crate::route::Node,
}

/// The driver's task feeding [`OwnClaims`], which [`Consumer::route_node`] also catches up.
/// It ends once nothing owns the origin, after feeding the withdrawals still queued: its
/// cursors end only in the driver's teardown, which waits for this task.
pub(super) struct FeedOwnClaims {
	pub(super) claims: Arc<std::sync::Mutex<OwnClaims>>,
	pub(super) origin: TasksWeak,
}

impl kio::Task for FeedOwnClaims {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Wakes wait for the feeder's lock, which drops before the hold; see
		// `Consumer::route_node`.
		let _hold = kio::hold();
		let mut claims = lock_own(&self.claims);
		if self.origin.poll_orphaned(waiter).is_ready() {
			claims.catch_up();
			return Poll::Ready(());
		}
		claims.poll(waiter)
	}
}

/// The driver's task firing the route node's timers on the origin's clock: a claim no
/// route reaches going offline. It ends once nothing owns the origin, letting go of what
/// closed sessions left behind, since no timer would take it offline after.
pub(super) struct RouteTimer {
	pub(super) node: crate::route::Node,
	pub(super) deadline: crate::clock::Deadline,
	pub(super) origin: TasksWeak,
}

impl kio::Task for RouteTimer {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.origin.poll_orphaned(waiter).is_ready() {
			self.node.release_orphans();
			return Poll::Ready(());
		}
		loop {
			if let Poll::Ready(at) = self.node.poll_deadline(self.deadline.deadline(), waiter) {
				self.deadline.set(at);
				continue;
			}
			ready!(self.deadline.poll(waiter));
			// Firing moves the deadline past now, which the next pass arms.
			self.node.timeout();
			if self.node.poll_deadline(self.deadline.deadline(), waiter).is_pending() {
				// It stayed put: wait for it to move rather than fire it again.
				return Poll::Pending;
			}
		}
	}
}

pub(super) fn lock_own(own: &std::sync::Mutex<OwnClaims>) -> std::sync::MutexGuard<'_, OwnClaims> {
	own.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl OwnClaims {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match self.drain(|cursor| cursor.poll_next_with_lost(waiter)) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}
}

impl OwnClaims {
	/// Feed the node every change the table already holds, so a stream registered next
	/// sees them without waiting for the driver.
	pub(super) fn catch_up(&mut self) {
		// `try_next` cannot tell a closed cursor from an idle one; the driver's poll sees it.
		self.drain(|cursor| {
			cursor
				.try_next_with_lost()
				.map_or(Poll::Pending, |event| Poll::Ready(Some(event)))
		});
	}

	/// Read every cursor with `next` until none progresses, then feed what changed. False
	/// once a cursor has closed.
	fn drain(&mut self, mut next: impl FnMut(&mut Routes) -> Poll<Option<(RouteEvent, bool)>>) -> bool {
		let mut changed = Vec::new();
		let mut open = true;
		// One change to the table reaches every cursor, so none is read without the others:
		// a claim fed between them would be filed as one that crossed a marked link or
		// entered elsewhere, or as one that did not, for no longer than that, and a peer
		// shown the difference sees the claim lost. A change landing mid-pass (the table is
		// not under this lock) reaches the cursors already read only on the next pass.
		loop {
			let mut progressed = false;
			while open && let Poll::Ready(event) = next(&mut self.downstream) {
				match event {
					Some((event, _)) => changed.push(serving(&mut self.unmarked, event)),
					None => open = false,
				}
				progressed = true;
			}
			while open && let Poll::Ready(event) = next(&mut self.here) {
				match event {
					Some((event, _)) => changed.push(serving(&mut self.entered, event)),
					None => open = false,
				}
				progressed = true;
			}
			while open && let Poll::Ready(event) = next(&mut self.routes) {
				match event {
					Some((event, lost)) => changed.extend(self.apply(event, lost)),
					None => open = false,
				}
				progressed = true;
			}
			if !open || !progressed {
				break;
			}
		}
		self.feed(changed);
		open
	}

	/// The best route at a prefix changed: the prefix whose claim is to be fed again, if
	/// one is left there.
	fn apply(&mut self, event: RouteEvent, lost: bool) -> Option<Path> {
		use crate::route::node::{Attr, Change, Claim};
		let announce = match event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => announce,
			RouteEvent { kind, announce } => {
				if let Some((identity, ..)) = self.best.remove(&announce.prefix) {
					let change = match kind {
						RouteKind::End => Change::Ended,
						_ => Change::Lost,
					};
					self.gone.insert((announce.prefix, identity), change);
				}
				return None;
			}
		};
		let route = announce.route;
		let identity = route.identity?;
		// Only a route published here has crossed no node.
		let learned = !route.hops.is_empty();
		let claim = Claim {
			item: Attr {
				epoch: route.epoch,
				// Filed at a grant prefix beneath the prefix it claims, it is shown no higher.
				above: route.lane.above.into(),
			},
			cost: route.cost.value(),
			// A publisher's own claim carries the highest priority; a learned one the lowest
			// of a link on its way here, which the ranked cursor delivers.
			priority: match learned {
				true => route.lane.priority.unwrap_or_default(),
				false => i8::MAX,
			},
			draining: route.draining,
			unavailable: false,
			// Kept, so the claim that crossed into lite-07 here is still recognized
			// wherever it leaves for lite-06 again. A hop that names nobody says nothing.
			chain: route
				.hops
				.iter()
				.filter_map(|hop| crate::NodeId::new(hop.id()))
				.collect(),
			marked: false,
		};
		let was = self
			.best
			.insert(announce.prefix.clone(), (identity.clone(), claim, learned));
		// Another identity took the prefix: the one it served before is gone.
		// Preserve explicit ends (`Change::Ended`) when the old publisher withdrew, and
		// send `Change::Lost` when the old identity went offline (including dominance
		// suppression) so it never poisons `withdrawn` holds on failover.
		if let Some((was, ..)) = was.filter(|(was, ..)| *was != identity) {
			let change = match lost {
				true => Change::Lost,
				false => Change::Ended,
			};
			self.gone.insert((announce.prefix.clone(), was), change);
		}
		Some(announce.prefix)
	}

	/// Feed the node the claim at each of `prefixes`, marked unless a route not learned
	/// upstream serves the same identity there, and unless this origin forwards what it
	/// learned, and remote unless a route in the local view serves it. Then end the claims
	/// that left, less any that came back since.
	fn feed(&mut self, mut prefixes: Vec<Path>) {
		prefixes.sort();
		prefixes.dedup();
		let mut batch = Vec::with_capacity(prefixes.len() + self.gone.len());
		for prefix in prefixes {
			let Some((identity, claim, learned)) = self.best.get(&prefix) else {
				continue;
			};
			let filing = crate::route::node::Filing {
				marked: (*learned && !self.proxy) || self.unmarked.get(&prefix) != Some(identity),
				remote: self.entered.get(&prefix) != Some(identity),
			};
			let change = crate::route::node::Change::Live(claim.clone());
			batch.push((filing, (prefix, identity.clone()), change));
		}
		for ((prefix, identity), change) in std::mem::take(&mut self.gone) {
			if self.best.get(&prefix).is_some_and(|(best, ..)| *best == identity) {
				continue;
			}
			batch.push((Default::default(), (prefix, identity), change));
		}
		if !batch.is_empty() {
			self.node.own_batch(batch);
		}
	}
}

/// A narrower view of [`OwnClaims::routes`] changed at a prefix, which is returned: record
/// in `identities` what it serves there, which decides how the claim there is filed.
pub(super) fn serving(identities: &mut HashMap<Path, Identity>, event: RouteEvent) -> Path {
	match event {
		RouteEvent {
			kind: RouteKind::End | RouteKind::Offline,
			announce,
		} => {
			identities.remove(&announce.prefix);
			announce.prefix
		}
		RouteEvent {
			kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
			announce,
		} => {
			if let Some(identity) = announce.route.identity {
				identities.insert(announce.prefix.clone(), identity);
			}
			announce.prefix
		}
	}
}

impl Claim {
	/// Stop keeping the origin's driver running: what a closed session left behind is no
	/// owner, and goes with the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn disown(&self) {
		let keepalive = self
			.state
			.keepalive
			.lock()
			.unwrap_or_else(|err| err.into_inner())
			.take();
		drop(keepalive);
	}

	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in crate::model) fn request_validity(&self, path: &Path) -> Option<Selection> {
		let shared = &self.state.announcement.shared;
		let server = &self.server;
		let mut table = shared.lock();
		if table.closed {
			return None;
		}
		let entry = table.best_route(path, Horizon::default(), &HashSet::new(), |entry| {
			entry.server.as_ref().is_some_and(|entry| entry.is_clone(server))
		})?;
		let via = entry.via;
		let identity = entry.identity.clone();
		let active = table
			.best_route(path, Horizon::default(), &HashSet::new(), |entry| entry.via == via)
			.is_some_and(|entry| entry.identity == identity);
		let producer = kio::Producer::new(Selected {
			path: path.clone(),
			via,
			identity,
			current: active.then(kio::Producer::default),
			answering: active.then(kio::Producer::default),
		});
		let signal = producer.consume();
		let id = table.next_watch;
		table.next_watch += 1;
		table
			.routes
			.root
			.reach(path.parts(), Below::WATCH)
			.watches
			.push((id, WatchProducer::Selection(producer)));
		Some(Selection {
			shared: shared.clone(),
			path: path.clone(),
			id,
			signal,
		})
	}
}
