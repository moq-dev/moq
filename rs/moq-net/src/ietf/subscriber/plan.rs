use super::*;

impl Subscriber {
	/// Attach the route for one newly advertised namespace, returning the id that names
	/// this advertisement.
	///
	/// Pair with [`Self::stop_announce`].
	pub(in crate::ietf::subscriber) fn start_announce(
		&mut self,
		path: Path,
		advert: Advertised,
		admit: Admit,
	) -> Result<u64, Error> {
		let mut state = self.state.lock();
		self.release_excluded(&mut state);
		let (token, slot) = match admit {
			Admit::Session(slot) => (false, slot),
			Admit::Token(slot) => (true, slot),
		};
		let id = state.next_advert;
		state.next_advert += 1;
		let existing = state.broadcasts.contains_key(&path);
		self.attach(&mut state, path.clone(), id, advert, slot, token)?;
		if !existing {
			return Ok(id);
		}
		let Some(entry) = state.broadcasts.get_mut(&path) else {
			return Ok(id);
		};
		// A token stands in for the limit, so a namespace the limit withheld attaches now.
		let attached = match token {
			true => self.reattach(&path, entry)?,
			false => None,
		};
		entry.tokens += usize::from(token);
		drop(state);
		if let Some(generation) = attached {
			self.serve_route(path, generation);
		}
		Ok(id)
	}

	/// Attach the route of a namespace the limit withheld, returning the generation
	/// to serve. `None` when it is attached already.
	pub(in crate::ietf::subscriber) fn reattach(
		&self,
		path: &Path,
		entry: &mut BroadcastState,
	) -> Result<Option<u64>, Error> {
		if entry.dynamic.is_some() {
			return Ok(None);
		}
		let mut route = entry.route.clone();
		route.draining = self.draining.is_set();
		entry.dynamic = Some(self.forward(path, route.clone())?);
		// Stored as forwarded, so `drain_route` compares against what readers see.
		entry.route = route;
		entry.generation += 1;
		tracing::info!(route = %crate::path::Rooted(self.origin.root(), path), "namespace authorized again");
		Ok(Some(entry.generation))
	}

	/// Apply a changed advertisement `id` to a namespace that is already attached.
	///
	/// An update replaces the advertisement atomically: the refcount does not move,
	/// and no subscription is torn down merely because one arrived.
	pub(in crate::ietf::subscriber) fn update_announce(
		&mut self,
		path: Path,
		id: u64,
		advert: Advertised,
	) -> Result<(), Error> {
		let mut state = self.state.lock();
		if !state.broadcasts.contains_key(&path) {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}
		self.attach(&mut state, path, id, advert, None, false)?;
		Ok(())
	}

	/// Create the announced route for one namespace, or record advertisement `id` against
	/// one that exists: added when new, replaced when it repeats.
	///
	/// This is the semantic heart of the mapping: a moq-transport namespace IS a
	/// prefix route, so a PUBLISH_NAMESPACE advertises the whole prefix and paths
	/// beneath it materialize on demand.
	///
	/// `slot` is one taken ahead for a new entry, and `token` exempts a new entry from
	/// the limit.
	pub(in crate::ietf::subscriber) fn attach(
		&self,
		state: &mut State,
		path: Path,
		id: u64,
		advert: Advertised,
		slot: Option<crate::auth::Hold>,
		token: bool,
	) -> Result<(), Error> {
		let Advertised { mut route } = advert;

		match state.broadcasts.entry(path.clone()) {
			Entry::Occupied(entry) => {
				let entry = entry.into_mut();
				// Another advertisement of a namespace the peer holds is the same stream.
				route.identity = entry.route.identity.clone();
				match entry.adverts.iter().position(|(advert, _)| *advert == id) {
					Some(index) => entry.adverts[index].1 = route,
					None => entry.adverts.push((id, route)),
				}
				// The newest advertisement stands, and an update to an older one changes
				// nothing. A repeat of the same identity re-prices in place and in-flight
				// tracks keep flowing.
				let (newest, route) = entry.adverts.last().expect("just recorded");
				if *newest == id {
					entry.route = route.clone();
					entry.route.draining = self.draining.is_set();
					if let Some((dynamic, _)) = &entry.dynamic {
						dynamic.update(entry.route.clone())?;
					}
				}
				Ok(())
			}
			Entry::Vacant(entry) => {
				// moq-transport carries no identity, so each namespace the peer advertises anew
				// is a stream of its own, even one it advertised before on this session.
				route.identity = Some(crate::identity::minted());
				let adverts = vec![(id, route.clone())];
				// A late arrival on a dying connection can't take over as primary.
				route.draining = self.draining.is_set();
				// A peer past its limits loses the session, not just this namespace.
				let slot = match slot {
					Some(slot) => slot,
					None => std::sync::Arc::new(self.take_announces(1)?),
				};
				// Outside the session's limit: held, not refused, so a wider limit can attach
				// it while the peer still advertises it. Only a NAMESPACE entry gets here
				// outside it: nothing can refuse one, and the peer never repeats it. A
				// PUBLISH_NAMESPACE the limit does not cover is refused before it attaches.
				if !token && !self.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str()) {
					tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "withholding announce outside the limit");
					entry.insert(BroadcastState {
						route: route.clone(),
						adverts,
						dynamic: None,
						generation: 0,
						tokens: usize::from(token),
						live: Default::default(),
						_slot: slot,
					});
					return Ok(());
				}
				// Propagates Error::Stream(StreamError::Unauthorized) if the namespace is out of scope.
				let dynamic = self.forward(&path, route.clone())?;

				entry.insert(BroadcastState {
					route: route.clone(),
					adverts,
					dynamic: Some(dynamic),
					generation: 0,
					tokens: usize::from(token),
					live: Default::default(),
					_slot: slot,
				});

				tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "announce");
				self.serve_route(path, 0);

				Ok(())
			}
		}
	}

	/// Take one slot of the session's announce cap. A peer past it loses the session.
	pub(in crate::ietf::subscriber) fn acquire_announce(
		&self,
		state: &mut State,
	) -> Result<crate::session::Slot, Error> {
		self.release_excluded(state);
		self.take_announces(1)
	}

	/// Take `count` slots of the announce cap, closing the session of a peer past it. The
	/// caller ran [`Self::release_excluded`] under the same lock.
	pub(in crate::ietf::subscriber) fn take_announces(&self, count: usize) -> Result<crate::session::Slot, Error> {
		self.announces.take(count).inspect_err(|err| {
			self.session.clone().close(
				super::error::to_session_code(&crate::SessionError::from(err)),
				"too many announcements",
			);
		})
	}

	/// Land the peer's route in the origin, with a slot for each place past the first it is filed
	/// at, as [`Self::acquire_announce`] takes for the first.
	pub(in crate::ietf::subscriber) fn forward(
		&self,
		path: &Path,
		route: crate::origin::RouteInfo,
	) -> Result<(crate::origin::Claim, crate::session::Slot), Error> {
		let more = self.origin.places(path).saturating_sub(1);
		let slots = self.take_announces(more)?;
		Ok((self.origin.forward(path, route)?, slots))
	}

	/// Release advertisement `id` of `path`, closing its sources when it was the last.
	/// `token` says its own request token authorized it.
	pub(in crate::ietf::subscriber) fn stop_announce(
		&mut self,
		path: Path,
		id: u64,
		token: bool,
		ended: bool,
	) -> Result<(), Error> {
		let mut state = self.state.lock();

		match state.broadcasts.entry(path.clone()) {
			Entry::Occupied(mut entry) => {
				let state = entry.get_mut();
				let Some(index) = state.adverts.iter().position(|(advert, _)| *advert == id) else {
					return Err(Error::Stream(crate::StreamError::NotFound));
				};
				state.adverts.remove(index);
				state.tokens -= usize::from(token);
				if state.adverts.is_empty() {
					tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "unannounced");
					// Dropping the entry retracts the route (its announcement drops) and
					// closes its sources (its token closes). Readers see it end only when
					// the peer withdrew it; otherwise it goes offline.
					let state = entry.remove();
					if ended && let Some((dynamic, _)) = state.dynamic {
						dynamic.ended();
					}
					return Ok(());
				}
				if index == state.adverts.len() {
					// An older advert takes over at the route's current liveness.
					let (_, newest) = state.adverts.last().expect("not empty");
					let mut restored = newest.clone();
					restored.draining = state.route.draining;
					if restored != state.route {
						state.route = restored;
						if let Some((dynamic, _)) = &state.dynamic {
							dynamic.update(state.route.clone())?;
						}
					}
				}
				if state.tokens == 0
					&& state.dynamic.is_some()
					&& !self.auth.within_limit(crate::auth::Direction::Subscribe, path.as_str())
				{
					// The last token that stood in for the limit is gone: hold the route back.
					tracing::info!(route = %crate::path::Rooted(self.origin.root(), &path), "namespace no longer authorized");
					state.dynamic = None;
					state.live = Default::default();
				}
			}
			Entry::Vacant(_) => return Err(Error::Stream(crate::StreamError::NotFound)),
		};

		Ok(())
	}

	/// Ready once `tasks` run to their own end, or the session dies.
	///
	/// A retraction does not disturb subscriptions already in flight: what ended
	/// takes no new work, but the work it started finishes.
	pub(in crate::ietf::subscriber) fn poll_drain(&self, tasks: &mut TaskSet, waiter: &kio::Waiter) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		tasks.poll(waiter)
	}

	/// Rank one attached route last (the peer sent a GOAWAY or is stale), or not (it is
	/// live again): every other candidate outranks a draining one while it stays
	/// selectable as the last path, at its real cost.
	pub(in crate::ietf::subscriber) fn drain_route(&self, path: &Path, draining: bool) {
		let mut state = self.state.lock();
		let Some(entry) = state.broadcasts.get_mut(path) else {
			return;
		};
		if entry.route.draining == draining {
			return;
		}
		entry.route.draining = draining;
		if let Some((dynamic, _)) = &entry.dynamic {
			let _ = dynamic.update(entry.route.clone());
		}
	}

	/// Answer the source's listings while anyone lists it, from a SUBSCRIBE_TRACKS covering
	/// it; a failed listing ends its readers, which ask again.
	pub(in crate::ietf::subscriber) fn poll_listing(
		&self,
		path: &Path,
		lister: &std::sync::Arc<broadcast::Lister>,
		listening: &mut Option<tracks::Listening>,
		waiter: &kio::Waiter,
	) {
		loop {
			match listening {
				None => {
					if !matches!(lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
						return;
					}
					*listening = Some(self.listen(path.to_owned(), lister.clone()));
				}
				Some(_) if lister.poll_unwanted(waiter).is_ready() => {
					*listening = None;
					lister.clear();
				}
				Some(current) => match current.poll_failed(waiter) {
					Poll::Ready(err) => {
						*listening = None;
						lister.abort(err);
					}
					Poll::Pending => return,
				},
			}
		}
	}

	/// Serve one track request; see [`RunSubscribe`].
	#[cfg(test)]
	pub(in crate::ietf) async fn run_subscribe(
		&mut self,
		broadcast_path: Path,
		broadcast: broadcast::Requests,
		route: Option<kio::Consumer<()>>,
		request: track::Request,
	) {
		let mut run = RunSubscribe::new(self.clone(), broadcast_path, broadcast, route, request);
		kio::wait(|waiter| kio::Task::poll(&mut run, waiter)).await
	}
}

/// Serves materialization requests for one announced namespace: mints a source per
/// requested path and serves its track requests until the route is retracted or the
/// session dies. Tracks in flight at a retraction run to their own end, unless the
/// announce was what authorized them.
pub(super) struct RunRoute {
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) path: Path,
	pub(in crate::ietf::subscriber) generation: u64,
	pub(in crate::ietf::subscriber) broadcasts: TaskSet,
	/// The auth limit's epoch last seen.
	pub(in crate::ietf::subscriber) epoch: u64,
	/// Retracted or torn down: no request will ever arrive again, but the broadcasts
	/// already served keep their tracks in flight.
	pub(in crate::ietf::subscriber) draining: bool,
	/// Whether the route last ranked as draining, or `None` before the first pass, which
	/// sets it from the signal: it may have moved since the route attached.
	pub(in crate::ietf::subscriber) demoted: Option<bool>,
}

impl RunRoute {
	pub(in crate::ietf) fn new(this: Subscriber, path: Path, generation: u64) -> Self {
		Self {
			this,
			path,
			generation,
			broadcasts: TaskSet::owned(),
			epoch: 0,
			draining: false,
			demoted: None,
		}
	}

	/// The next source requested under the route, or `None` once the route or the session
	/// is gone.
	pub(in crate::ietf::subscriber) fn poll_requested(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Option<Result<crate::origin::Request, Error>>> {
		let this = &self.this;
		let path = &self.path;
		if this.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(None);
		}
		// A draining peer usually stops publishing namespaces, and a stale one says
		// nothing at all, so react to the signal itself; waiting for another message would
		// leave the route primary until the session finally closed.
		let mut last = self.demoted.unwrap_or_else(|| !this.draining.is_set());
		while let Poll::Ready(draining) = this.draining.poll_changed(waiter, last) {
			last = draining;
		}
		// Every pass, not only on an observed change: a namespace attached since the last one
		// sampled the signal itself, possibly mid-flip.
		this.drain_route(path, last);
		self.demoted = Some(last);
		// A limit that no longer covers the namespace holds the route back as a
		// retraction would, closing its sources. Tracks in flight end on their
		// own gates, with `Unauthorized`.
		while (this.auth)
			.poll_permit(crate::auth::Direction::Subscribe, &mut self.epoch, waiter)
			.is_ready()
		{}
		// The route lives in the entry: stop_announce removing it retracts
		// the route, and this loop ends with it.
		let mut state = this.state.lock();
		this.release_excluded(&mut state);
		let Some(entry) = state.broadcasts.get_mut(path) else {
			return Poll::Ready(None);
		};
		if entry.generation != self.generation {
			return Poll::Ready(None);
		}
		match &mut entry.dynamic {
			Some((dynamic, _)) => dynamic
				.poll_requested(waiter)
				.map(|request| Some(request.ok_or(crate::Error::Closed))),
			None => Poll::Ready(None),
		}
	}
}

impl kio::Task for RunRoute {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if self.draining {
				return self.this.poll_drain(&mut self.broadcasts, waiter);
			}
			let request = match self.poll_requested(waiter) {
				Poll::Ready(Some(Ok(request))) => request,
				Poll::Ready(Some(Err(_)) | None) => {
					self.draining = true;
					continue;
				}
				// The children never end the wait; a `Ready` from them just means they're
				// drained until the next submission.
				Poll::Pending => {
					let _ = self.broadcasts.poll(waiter);
					return Poll::Pending;
				}
			};

			let this = &self.this;
			let path = &self.path;
			// The request path is absolute; the wire (and our origin handle) speak
			// paths relative to the session's root.
			let requested = match request.path().strip_prefix(this.origin.root()) {
				Some(requested) => requested.clone(),
				None => continue,
			};
			// The source takes new tracks only while the peer still selects that identity.
			let validity = {
				let state = this.state.lock();
				let entry = state
					.broadcasts
					.get(path)
					.filter(|entry| entry.generation == self.generation);
				entry
					.and_then(|entry| entry.dynamic.as_ref().map(|(dynamic, _)| dynamic))
					.map(|route| crate::model::broadcast::RequestValidity::for_source(route, request.path()))
					.unwrap_or_else(|| {
						crate::model::broadcast::RequestValidity::token(Some(kio::Producer::new(()).consume()))
					})
			};
			let source = crate::model::broadcast::SourceGuard::new(
				this.origin.create_source(requested.clone(), validity),
				false,
			);
			// The handlers exist before the requester sees the source, so what it asks
			// for before `RunBroadcast` first polls queues instead of failing `NotFound`,
			// and its listing waits for the peer's.
			let handlers = crate::model::broadcast::SourceHandlers::new(source.requests());
			request.serve(&*source);

			// The namespace's token closes the source as it is retracted. If it was
			// retracted since the accept, close it here as that retraction would have,
			// and still serve what it took on: tracks subscribed since carry on.
			let route = this
				.state
				.lock()
				.broadcasts
				.get(path)
				.filter(|entry| entry.generation == self.generation)
				.map(|entry| entry.live.consume());
			if route.is_none() {
				source.close();
			}

			self.broadcasts
				.push(RunBroadcast::new(this.clone(), requested, source, handlers, route));
		}
	}
}

/// Serves one minted source's track requests, taken through its `broadcast` handler,
/// until it closes: its namespace is retracted (`route` closes), the peer stops
/// selecting its identity, nothing holds it any more, or the session dies.
pub(in crate::ietf) struct RunBroadcast {
	pub(in crate::ietf::subscriber) datagrams: broadcast::DatagramRequests,
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) path: Path,
	pub(in crate::ietf::subscriber) source: crate::model::broadcast::SourceGuard,
	pub(in crate::ietf::subscriber) broadcast: broadcast::Requests,
	pub(in crate::ietf::subscriber) route: Option<kio::Consumer<()>>,
	pub(in crate::ietf::subscriber) subscribes: TaskSet,
	/// Answers the source's listings with the peer's tracks, while anyone lists it.
	pub(in crate::ietf::subscriber) lister: std::sync::Arc<broadcast::Lister>,
	pub(in crate::ietf::subscriber) listening: Option<tracks::Listening>,
	/// The broadcast closed: no new tracks, but those in flight run to their own end.
	pub(in crate::ietf::subscriber) draining: bool,
}

impl RunBroadcast {
	pub(in crate::ietf) fn new(
		mut this: Subscriber,
		path: Path,
		source: crate::model::broadcast::SourceGuard,
		handlers: crate::model::broadcast::SourceHandlers,
		route: Option<kio::Consumer<()>>,
	) -> Self {
		this.validity = handlers.tracks.validity().clone();
		let lister = std::sync::Arc::new(handlers.lister);
		Self {
			this,
			path,
			source,
			datagrams: handlers.datagrams,
			broadcast: handlers.tracks,
			route,
			subscribes: TaskSet::owned(),
			lister,
			listening: None,
			draining: false,
		}
	}

	/// Close this broadcast's source when the session ends.
	pub(in crate::ietf) fn close_source(&self) {
		self.source.close();
	}

	/// The next track requested of the source, or `None` once the session is gone.
	pub(in crate::ietf::subscriber) fn poll_requested(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Option<Result<track::Request, Error>>> {
		if self.this.session.poll_closed(waiter).is_ready() {
			return Poll::Ready(None);
		}
		self.this
			.poll_listing(&self.path, &self.lister, &mut self.listening, waiter);
		loop {
			while let Poll::Ready(Ok(request)) = self.datagrams.poll_requested(waiter) {
				if self.this.session.max_datagram_size() == 0 {
					request.reject(Error::Stream(crate::StreamError::NotSupported));
					continue;
				}
				let key = (self.path.clone(), request.name().into());
				let consumer = self.source.consume();
				match consumer.track(request.name()) {
					Ok(track) => {
						self.subscribes
							.push(Requested::new(self.this.clone(), key, track, request));
					}
					Err(err) => request.reject(err),
				}
			}
			if let Poll::Ready(next) = self.broadcast.poll_requested_track(waiter) {
				return Poll::Ready(Some(next));
			}
			if self
				.route
				.as_ref()
				.is_some_and(|route| route.poll_closed(waiter).is_ready())
			{
				self.source.close();
				continue;
			}
			// Nothing holds the source and no track is on its way: retire it, so
			// what the session keeps for the path goes with the fronts that used
			// it. Declined when a holder or a track got there first, so look again.
			if self.source.poll_unheld(waiter).is_pending() {
				return Poll::Pending;
			}
			self.source.close_unheld();
		}
	}
}

impl kio::Task for RunBroadcast {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if self.draining {
				return self.this.poll_drain(&mut self.subscribes, waiter);
			}
			let next = match self.poll_requested(waiter) {
				Poll::Ready(next) => next,
				Poll::Pending => {
					let _ = self.subscribes.poll(waiter);
					return Poll::Pending;
				}
			};
			match next {
				Some(Ok(request)) => {
					let mut run = RunSubscribe::new(
						self.this.clone(),
						self.path.clone(),
						self.broadcast.clone(),
						self.route.clone(),
						request,
					);
					run.source = Some((*self.source).clone());
					self.subscribes.push(run);
				}
				Some(Err(err)) => {
					tracing::debug!(%err, "broadcast closed");
					drop(self.listening.take());
					self.draining = true;
				}
				// Session gone.
				None => return Poll::Ready(()),
			}
		}
	}
}

/// Serves one track request: admits it, then learns the track from TRACK_STATUS or
/// subscribes to it, keeping the copy lingering between subscriptions until nobody
/// wants it.
pub(super) struct RunSubscribe {
	pub(in crate::ietf::subscriber) source: Option<broadcast::Producer>,
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) broadcast_path: Path,
	pub(in crate::ietf::subscriber) track_name: String,
	/// Held for the subscription's lifetime but never watched: the broadcast ending
	/// is a retraction, which does not disturb a subscription the scope allows.
	pub(in crate::ietf::subscriber) _broadcast: broadcast::Requests,
	/// Holds the session busy while the request waits on authorization or TRACK_STATUS.
	/// Past that, only a subscription or a fill counts.
	pub(in crate::ietf::subscriber) setup: Option<crate::session::Working>,
	/// Subscribe only to what our grant covers, and cancel once it no longer
	/// does, leaving the rest of the session alone.
	pub(in crate::ietf::subscriber) gate: crate::auth::Gate,
	/// Group FETCHes for cache misses: standalone, so they outlive each subscription.
	pub(in crate::ietf::subscriber) group_fetches: TaskSet,
	pub(in crate::ietf::subscriber) step: RunStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
pub(super) enum RunStep {
	/// Waiting for the gate to admit the request. Nobody wanting the track any more ends a
	/// wait on a token that may never be answered.
	Admit(Option<track::Request>),
	Status(TrackStatus),
	Linger(Linger),
	Subscribe(SubscribeOnce),
}

impl RunSubscribe {
	pub(in crate::ietf) fn new(
		this: Subscriber,
		broadcast_path: Path,
		broadcast: broadcast::Requests,
		// Open while the namespace stays announced and authorized, which its own token may
		// have done in place of the scope. `None` once retracted.
		route: Option<kio::Consumer<()>>,
		request: track::Request,
	) -> Self {
		let setup = Some(this.session.work().start());
		let (auth, path, direction) = (
			this.auth.clone(),
			broadcast_path.clone(),
			crate::auth::Direction::Subscribe,
		);
		let gate = match route {
			Some(live) => crate::auth::Gate::announced(auth, path, direction, live),
			None => crate::auth::Gate::new(auth, path, direction),
		};
		Self {
			source: None,
			this,
			broadcast_path,
			track_name: request.name().to_owned(),
			_broadcast: broadcast,
			setup,
			gate,
			group_fetches: TaskSet::owned(),
			step: RunStep::Admit(Some(request)),
		}
	}
}

impl Drop for RunSubscribe {
	fn drop(&mut self) {
		// Until setup hands the request to State, a session abort cannot find
		// it there. In particular, opening a stream may still be waiting for credit.
		let request = match &mut self.step {
			RunStep::Admit(request) => {
				let Some(request) = request.take() else { return };
				request
			}
			RunStep::Subscribe(once) => {
				let target = match std::mem::replace(&mut once.step, OnceStep::Done) {
					OnceStep::Adopt { target, .. }
					| OnceStep::Replace { target, .. }
					| OnceStep::Open { target, .. }
					| OnceStep::Write { target, .. } => target,
					_ => return,
				};
				let Target::Request(request) = target else { return };
				request
			}
			RunStep::Status(TrackStatus {
				step: StatusStep::Learn(status),
				..
			}) => match std::mem::replace(&mut status.step, LearnStep::Done) {
				LearnStep::Open { asked, .. }
				| LearnStep::Response { asked, .. }
				| LearnStep::Answered { asked, .. }
				| LearnStep::Fetching { asked, .. } => asked.request,
				_ => return,
			},
			_ => return,
		};
		let err = self
			.this
			.session
			.closing()
			.cause(crate::Version::ietf(self.this.version))
			.unwrap_or(Error::Session(SessionError::Cancel));
		request.reject(err);
	}
}

impl kio::Task for RunSubscribe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.step {
				RunStep::Admit(request) => {
					let pending = request.as_mut().expect("admitted once");
					let admitted = match self.gate.poll_ready(waiter) {
						Poll::Ready(()) => Some(self.gate.poll_denied(waiter).is_pending()),
						Poll::Pending => {
							ready!(crate::util::poll_unwanted(&mut pending.demand(), waiter));
							None
						}
					};
					match admitted {
						Some(true) => {}
						Some(false) => {
							request
								.take()
								.expect("admitted once")
								.reject(Error::Stream(crate::StreamError::Unauthorized));
							return Poll::Ready(());
						}
						None if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
							return Poll::Ready(());
						}
						// Demand returned in the gap.
						None => continue,
					}
					let request = request.take().expect("admitted once");
					// Data streams wait on the alias bound by SUBSCRIBE_OK, so leave the model
					// request pending until its immutable track metadata is known.
					//
					// Demand with nobody subscribing (fetches, or a TRACK_STATUS downstream) learns
					// the track from TRACK_STATUS rather than a SUBSCRIBE: a finished track refuses
					// one, and one made only to learn the track races the fetches it was for. So
					// does a bounded subscription, which may read only history below the Largest
					// Object the status reports, as a fetch would: `Linger` subscribes once it
					// reaches past that.
					self.step = match request.subscription() {
						subscription
							if subscription.as_ref().is_none_or(|subscription| {
								subscription.ranges.is_empty()
									|| subscription.start().is_some() && subscription.end().is_some()
							}) =>
						{
							RunStep::Status(TrackStatus::new(&self.this, request))
						}
						_ => {
							// `SubscribeOnce` counts the subscription itself.
							self.setup = None;
							RunStep::Subscribe(SubscribeOnce::new(
								&self.this,
								&self.broadcast_path,
								&self.track_name,
								Target::Request(request),
								&self.gate,
							))
						}
					};
				}
				RunStep::Status(status) => {
					let Some(idle) = ready!(status.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
						&mut self.gate,
					)) else {
						return Poll::Ready(());
					};
					self.setup = None;
					self.step = RunStep::Linger(Linger::new(&self.this, idle));
				}
				RunStep::Linger(linger) => {
					let Some(next) = ready!(linger.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
						&mut self.gate,
					)) else {
						return Poll::Ready(());
					};
					// `SubscribeOnce` counts the subscription itself.
					self.setup = None;
					self.step = RunStep::Subscribe(SubscribeOnce::new(
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						Target::Resume(next),
						&self.gate,
					));
				}
				RunStep::Subscribe(once) => {
					once.source = self.source.clone();
					let Some(idle) = ready!(once.poll(
						waiter,
						&self.this,
						&self.broadcast_path,
						&self.track_name,
						&mut self.group_fetches,
					)) else {
						return Poll::Ready(());
					};
					self.step = RunStep::Linger(Linger::new(&self.this, idle));
				}
			}
		}
	}
}

/// How a listed track's handoff ended without a subscription to adopt.
pub(super) enum Abandon {
	Failed(Error),
	Unused,
}

/// What ended the wait for a SUBSCRIBE's answer. A publisher can be serving before its
/// SUBSCRIBE_OK reaches us, since the data streams are independent of the request stream.
/// Waiting for the response alone would miss the local side going away in that window and
/// leave the publisher serving a track nobody reads, which is the leak this whole path
/// exists to close. The broadcast ending is not a local side going away: a retraction does
/// not disturb subscriptions already in flight, and this one is.
pub(super) enum AnswerWait {
	Response(Result<Answer, Error>),
	Unused,
	/// `abort` already rejected the parked request.
	Gone,
}

/// One event ends an Established subscription: the last subscriber leaving, or the
/// publisher's PUBLISH_DONE. The broadcast ending does not: a retraction does not disturb
/// subscriptions already in flight.
pub(super) enum ServeEnd {
	Idle,
	Revoked,
	Done(Result<ietf::PublishDone<'static>, Error>),
	Fill(track::FillGroups),
	/// An update to send, and the bounds it asks for once its range changed.
	Update(RequestId, Update, WireBounds),
	Invalid(Error),
	/// An update failed to go out.
	Failed(Error),
	/// The peer refuses range updates, and the readers want more than the subscription
	/// covers: it gives way to a new SUBSCRIBE.
	Reopen,
}

/// Subscribes upstream for a target, until the subscription ends: `Some` once nobody
/// subscribes any more or the track ended, with the copy kept for [`Linger`], `None` once
/// it failed.
pub(super) struct SubscribeOnce {
	pub(in crate::ietf::subscriber) source: Option<broadcast::Producer>,
	pub(in crate::ietf::subscriber) key: tracks::TrackKey,
	/// This request's own view of the track's gate, which a resumed subscription's token
	/// binds to.
	pub(in crate::ietf::subscriber) gate: crate::auth::Gate,
	pub(in crate::ietf::subscriber) _working: crate::session::Working,
	pub(in crate::ietf::subscriber) validity: crate::model::broadcast::RequestValidity,
	pub(in crate::ietf::subscriber) plan: Plan,
	pub(in crate::ietf::subscriber) step: OnceStep,
}

/// What a subscription asks for, resolved against the copy as it starts.
pub(super) struct Plan {
	/// The aggregate asked for.
	pub(in crate::ietf::subscriber) subscription: Option<track::Subscription>,
	pub(in crate::ietf::subscriber) start: Option<u64>,
	pub(in crate::ietf::subscriber) join: Join,
	/// A live join delivers nothing below the group SUBSCRIBE_OK names as Largest; the
	/// copy's fills fetch an earlier start's groups. An absolute start keeps its requested
	/// prefix even if the answer arrives late.
	pub(in crate::ietf::subscriber) live: bool,
}

impl Plan {
	/// What `target` asks for. A live join leaves the history beside it to a range update,
	/// so a peer that `refuses_ranges` is asked for both at once.
	pub(in crate::ietf) fn new(target: &Target, version: Version, refuses_ranges: bool) -> Self {
		let subscription = target.subscription();
		let start = subscription.as_ref().and_then(|subscription| match refuses_ranges {
			true => wire_bounds(subscription, None).0,
			false => wire_start(subscription),
		});
		let join = subscribe_join(start, subscription.as_ref().and_then(|s| s.end()), version);
		let live = start.is_none();
		Self {
			live,
			subscription,
			start,
			join,
		}
	}
}

/// The request stream a subscription holds, and what it registered under its ID.
pub(super) struct OnceRequest {
	pub(in crate::ietf::subscriber) id: RequestId,
	pub(in crate::ietf::subscriber) stream: Stream<Transport, Version>,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	/// The fill registered for the join's head.
	pub(in crate::ietf::subscriber) fill: kio::Producer<Fill>,
	/// What an adopted subscription's token earned, handed back with it when it pauses.
	pub(in crate::ietf::subscriber) token_grant: Option<crate::auth::RequestGrant>,
}

/// What the request went out with.
pub(super) struct Sent {
	/// The revision of the session credential it carries, if any.
	pub(in crate::ietf::subscriber) credential: Option<u64>,
	pub(in crate::ietf::subscriber) priority: i8,
	pub(in crate::ietf::subscriber) new_group: Option<u64>,
	pub(in crate::ietf::subscriber) properties_wanted: bool,
}

/// A request waiting for its answer.
pub(super) struct Answering {
	pub(in crate::ietf::subscriber) req: OnceRequest,
	/// The resumed subscription's alias, properties, and owed answers, when resuming one.
	pub(in crate::ietf::subscriber) held: Option<tracks::Resumed>,
	/// The lingering copy being subscribed again. A request's target is parked in the
	/// session's state instead, where a session abort can reject it.
	pub(in crate::ietf::subscriber) resumed: Option<Idle>,
	pub(in crate::ietf::subscriber) sent: Sent,
}

/// An Established subscription and the request stream it rides.
pub(super) struct Serving {
	pub(in crate::ietf::subscriber) req: OnceRequest,
	pub(in crate::ietf::subscriber) live: Established,
}
pub(super) enum OnceStep {
	/// Waiting for a listed track's paused subscription to be handed over.
	Adopt {
		target: Target,
		handoff: kio::Shared<tracks::Handoff>,
	},
	/// Cancelling a listed track's paused subscription, which the peer would refuse to resume
	/// with another range, before opening a fresh one: draft-18 allows one per track.
	Replace { target: Target, cancelling: Cancelling },
	/// Opening a fresh request stream.
	Open {
		target: Target,
		open: crate::transport::open::Open,
	},
	/// Writing the SUBSCRIBE, or the update resuming a held subscription.
	Write {
		target: Target,
		req: OnceRequest,
		held: Option<tracks::Resumed>,
	},
	/// Waiting for the answer, flushing the request meanwhile.
	Answer(Answering),
	/// Abandoned before the answer: cancelling the request while the fetches it drives go
	/// on, then lingering again with the resumed copy, unless the session took it.
	Abandon {
		cancelling: Cancelling,
		resumed: Option<Idle>,
	},
	/// Refused: cancelling the request, then failing.
	Refuse(Cancelling),
	/// Established, until one event ends it.
	Serve(Serving),
	/// The publisher ended it with `end`: waiting for the data streams it opened.
	Settle {
		serving: Serving,
		settle: Settle,
		fill: kio::Producer<Fill>,
		count: u64,
		end: Result<(), Error>,
	},
	/// The publisher finished the track and its stream tail settled; keep the alias until
	/// datagrams received with the end route.
	Datagrams {
		serving: Serving,
		routed: kio::Consumer<()>,
	},
	/// Walking away from it: cancelling the request while the fetches it drives go on, then
	/// lingering with the copy unless the session took it or our grant stopped covering it.
	Cancel {
		cancelling: Cancelling,
		live: Option<Established>,
	},
	/// Over: polled no more.
	Done,
}

/// Where one poll of a [`SubscribeOnce`] step leaves it.
pub(super) enum Flow {
	/// On to this step at once.
	Next(OnceStep),
	/// Waiting in this step.
	Wait(OnceStep),
	/// Over, with the copy to linger if any.
	Ready(Option<Idle>),
}

/// What an event of the Established subscription leads to.
pub(super) enum Served {
	Continue,
	Ended(Ending),
	/// The publisher ended it, and its data streams are still to be accounted for.
	Settle {
		settle: Settle,
		fill: kio::Producer<Fill>,
		count: u64,
		end: Result<(), Error>,
	},
}

/// How an Established subscription ended, which decides what becomes of its request and
/// its copy.
pub(super) enum Ending {
	/// Nobody wants it any more: a listed track's subscription pauses, any other is
	/// cancelled, and the copy lingers.
	Idle,
	/// It failed here with `err`: the request is cancelled, and the copy lingers unless our
	/// grant stopped covering it.
	Cancelled { err: Error, revoked: bool },
	/// The request ended with the publisher's end, or by failing to go out: a FIN is all we
	/// owe. A track the publisher finished (`Ok`) lingers for its history's fills.
	Closed(Result<(), Error>),
}

/// An Established subscription, from its answer to its end.
pub(super) struct Established {
	pub(in crate::ietf::subscriber) alias: u64,
	pub(in crate::ietf::subscriber) properties: ietf::Properties,
	/// The answer's Largest Location.
	pub(in crate::ietf::subscriber) largest: Option<ietf::Location>,
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	pub(in crate::ietf::subscriber) track: track::Producer,
	pub(in crate::ietf::subscriber) dynamic: track::Requests,
	/// Forwards the track's datagrams, when the session carries them.
	pub(in crate::ietf::subscriber) shared: Option<Shared>,
	/// The copy already holds the track: it is current again up to the answer's Largest
	/// Location once the join's head lands or a newer group does, since leaving cut the
	/// group it was in.
	pub(in crate::ietf::subscriber) resuming: Option<Option<track::Position>>,
	/// The joining FETCH, until it is done with.
	pub(in crate::ietf::subscriber) fetching: Option<JoiningTask>,
	/// The NEW_GROUP_REQUEST last sent, the SUBSCRIBE's included. It stays outstanding
	/// until the Largest Group reaches it, and joins meanwhile ask for the same group.
	pub(in crate::ietf::subscriber) requested: Option<u64>,
	pub(in crate::ietf::subscriber) dynamic_groups: bool,
	/// Whether the track's consumers want it.
	pub(in crate::ietf::subscriber) wanted: bool,
	/// The subscriber priority upstream holds, and the one the aggregate now asks for.
	pub(in crate::ietf::subscriber) sent_priority: i8,
	pub(in crate::ietf::subscriber) priority: i8,
	pub(in crate::ietf::subscriber) sent_bounds: WireBounds,
	pub(in crate::ietf::subscriber) wanted_bounds: WireBounds,
	/// The group a live join started at: the Largest its SUBSCRIBE_OK named, or group 0 when
	/// it named none, since the publisher had nothing yet. `None` for a SUBSCRIBE with a start.
	pub(in crate::ietf::subscriber) joined: Option<u64>,
	/// REQUEST_UPDATEs sent and not yet answered.
	pub(in crate::ietf::subscriber) unanswered: u64,
	/// Whether the last REQUEST_UPDATE sent changed the range.
	pub(in crate::ietf::subscriber) updated_range: bool,
	/// The bounds asked before the last REQUEST_UPDATE that changed them.
	pub(in crate::ietf::subscriber) prior_bounds: WireBounds,
	/// The publisher ended the track once the feed ran to its end.
	pub(in crate::ietf::subscriber) finished: bool,
	/// The revision of the session credential it last carried, if it carried one.
	pub(in crate::ietf::subscriber) credential: Option<u64>,
	pub(in crate::ietf::subscriber) demand: track::Demand,
	/// Nobody subscribing at all (only fetches asked) needs no subscription.
	pub(in crate::ietf::subscriber) subscribed: bool,
	pub(in crate::ietf::subscriber) done: ReadPublishDone,
}

impl SubscribeOnce {
	pub(in crate::ietf) fn new(
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: Target,
		gate: &crate::auth::Gate,
	) -> Self {
		let plan = Plan::new(&target, this.version, this.state.lock().refuses_ranges);
		let key = (broadcast_path.clone(), track_name.into());
		// A listed track's paused subscription is already this track's upstream copy, so
		// resume it rather than open a second one.
		let step = match this.want(&key) {
			Some(handoff) => OnceStep::Adopt { target, handoff },
			None => OnceStep::Open {
				target,
				open: Default::default(),
			},
		};
		Self {
			source: None,
			key,
			gate: gate.unnamed(),
			_working: this.session.work().start(),
			validity: this.validity.start(),
			plan,
			step,
		}
	}

	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
	) -> Poll<Option<Idle>> {
		loop {
			let flow = match std::mem::replace(&mut self.step, OnceStep::Done) {
				OnceStep::Adopt { target, handoff } => {
					self.adopt(waiter, this, broadcast_path, track_name, group_fetches, target, handoff)
				}
				OnceStep::Replace { target, mut cancelling } => {
					let _ = group_fetches.poll(waiter);
					match cancelling.poll(waiter) {
						Poll::Ready(()) => Flow::Next(OnceStep::Open {
							target,
							open: Default::default(),
						}),
						Poll::Pending => Flow::Wait(OnceStep::Replace { target, cancelling }),
					}
				}
				OnceStep::Open { target, open } => {
					self.open(waiter, this, broadcast_path, track_name, group_fetches, target, open)
				}
				OnceStep::Write { target, req, held } => {
					self.write(this, broadcast_path, track_name, target, req, held)
				}
				OnceStep::Answer(answering) => {
					self.answer(waiter, this, broadcast_path, track_name, group_fetches, answering)
				}
				OnceStep::Abandon {
					mut cancelling,
					resumed,
				} => match cancelling.poll(waiter) {
					// A resumed copy goes back to lingering, unless the session took it.
					Poll::Ready(_) => Flow::Ready(resumed),
					Poll::Pending => {
						let _ = group_fetches.poll(waiter);
						Flow::Wait(OnceStep::Abandon { cancelling, resumed })
					}
				},
				OnceStep::Refuse(mut cancelling) => match cancelling.poll(waiter) {
					Poll::Ready(_) => Flow::Ready(None),
					Poll::Pending => Flow::Wait(OnceStep::Refuse(cancelling)),
				},
				OnceStep::Serve(mut serving) => {
					if let Some(shared) = &mut serving.live.shared {
						shared.poll(waiter);
					}
					match self.poll_end(waiter, this, group_fetches, &mut serving) {
						Poll::Ready(end) => {
							match self.ended(this, broadcast_path, track_name, group_fetches, &mut serving, end) {
								Served::Continue => Flow::Next(OnceStep::Serve(serving)),
								Served::Ended(ending) => self.finish(this, serving, ending),
								Served::Settle {
									settle,
									fill,
									count,
									end,
								} => Flow::Next(OnceStep::Settle {
									serving,
									settle,
									fill,
									count,
									end,
								}),
							}
						}
						Poll::Pending => Flow::Wait(OnceStep::Serve(serving)),
					}
				}
				OnceStep::Settle {
					mut serving,
					mut settle,
					fill,
					count,
					end,
				} => {
					serving.live.poll_joining(waiter);
					// Cache misses keep going meanwhile, such as one the fill settling just
					// released to FETCH the joined group.
					let _ = group_fetches.poll(waiter);
					match poll_settled(&mut settle, waiter, &fill, count) {
						Poll::Ready(()) => self.settled(this, serving, fill, end),
						Poll::Pending => Flow::Wait(OnceStep::Settle {
							serving,
							settle,
							fill,
							count,
							end,
						}),
					}
				}
				OnceStep::Datagrams { serving, routed } => {
					let _ = group_fetches.poll(waiter);
					match routed.poll_closed(waiter) {
						Poll::Ready(_) => self.finish(this, serving, Ending::Closed(Ok(()))),
						Poll::Pending => Flow::Wait(OnceStep::Datagrams { serving, routed }),
					}
				}
				OnceStep::Cancel { mut cancelling, live } => {
					let _ = group_fetches.poll(waiter);
					match cancelling.poll(waiter) {
						Poll::Ready(_) => Flow::Ready(live.map(Established::idle)),
						Poll::Pending => Flow::Wait(OnceStep::Cancel { cancelling, live }),
					}
				}
				OnceStep::Done => Flow::Ready(None),
			};
			match flow {
				Flow::Next(step) => self.step = step,
				Flow::Wait(step) => {
					self.step = step;
					return Poll::Pending;
				}
				Flow::Ready(idle) => return Poll::Ready(idle),
			}
		}
	}

	/// Wait for a listed track's paused subscription to be handed over, and resume it.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	pub(in crate::ietf::subscriber) fn adopt(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		mut target: Target,
		handoff: kio::Shared<tracks::Handoff>,
	) -> Flow {
		// The handoff waits for the held stream to flush, which a peer withholding credit can
		// stall, so nobody wanting the track any more ends the wait too. Every wait here drives
		// the fetches a lingering copy started.
		let _ = group_fetches.poll(waiter);
		let adopt = if self.gate.poll_denied(waiter).is_ready() {
			Err(Abandon::Failed(Error::Stream(crate::StreamError::Unauthorized)))
		} else if let Err(err) = self.validity.check(waiter) {
			Err(Abandon::Failed(err))
		} else if let Poll::Ready(adopted) = Subscriber::poll_handoff(&handoff, waiter) {
			Ok(adopted)
		} else {
			let unwanted = match &mut target {
				Target::Request(request) => crate::util::poll_unwanted(&mut request.demand(), waiter),
				Target::Resume(idle) => crate::util::poll_unwanted(&mut idle.demand, waiter),
			};
			if unwanted.is_pending() {
				return Flow::Wait(OnceStep::Adopt { target, handoff });
			}
			Err(Abandon::Unused)
		};
		match adopt {
			Ok(Some(upstream)) if this.state.lock().refuses_ranges => {
				this.remove_subscribe(upstream.request_id);
				this.entry_ended(
					&self.key,
					upstream.request_id,
					Err(Error::Stream(crate::StreamError::Cancel)),
				);
				Flow::Next(OnceStep::Replace {
					target,
					cancelling: Subscriber::cancelling(upstream.stream),
				})
			}
			Ok(Some(upstream)) => {
				this.adopted(&self.key, upstream.request_id);
				let tracks::Upstream {
					token_grant,
					credential,
					stream,
					messages,
					request_id,
					alias,
					properties,
					owed,
					// This subscription forwards into the copy itself from here.
					copy: _,
				} = upstream;
				if let Some(token) = &token_grant {
					self.gate.bind(token.clone());
				}
				let fill = self.register(this, broadcast_path, track_name, &target, request_id, true);
				Flow::Next(OnceStep::Write {
					target,
					req: OnceRequest {
						id: request_id,
						stream,
						messages,
						fill,
						token_grant,
					},
					held: Some(tracks::Resumed {
						alias,
						properties,
						owed,
						credential,
						ended: None,
					}),
				})
			}
			Ok(None) => Flow::Next(OnceStep::Open {
				target,
				open: Default::default(),
			}),
			Err(Abandon::Failed(err)) => {
				this.unwant(self.key.clone(), &handoff);
				target.fail(err);
				Flow::Ready(None)
			}
			// Nobody wants the track: a resumed copy lingers again, a request is refused.
			Err(Abandon::Unused) => match target {
				Target::Resume(idle) => {
					this.unwant(self.key.clone(), &handoff);
					Flow::Ready(Some(idle))
				}
				Target::Request(request) if request.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
					this.unwant(self.key.clone(), &handoff);
					Flow::Ready(None)
				}
				target => Flow::Next(OnceStep::Adopt { target, handoff }),
			},
		}
	}

	/// Open a fresh request stream and register the request under its ID.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	pub(in crate::ietf::subscriber) fn open(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		target: Target,
		mut open: crate::transport::open::Open,
	) -> Flow {
		let _ = group_fetches.poll(waiter);
		let opened = if self.gate.poll_denied(waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Unauthorized))
		} else if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else {
			match Stream::poll_open(&this.session, &mut open, this.version, waiter) {
				Poll::Ready(opened) => opened,
				Poll::Pending => return Flow::Wait(OnceStep::Open { target, open }),
			}
		};
		let stream = match opened {
			Ok(stream) => stream.with_stats(this.origin.stats()),
			Err(err) => {
				target.fail(err);
				return Flow::Ready(None);
			}
		};
		let id = this.control.next_request_id();
		let messages = super::request_stream::Messages::new(this.session.clone());
		let fill = self.register(this, broadcast_path, track_name, &target, id, false);
		Flow::Next(OnceStep::Write {
			target,
			req: OnceRequest {
				id,
				stream,
				messages,
				fill,
				token_grant: None,
			},
			held: None,
		})
	}

	/// Register the request before writing SUBSCRIBE so SUBSCRIBE_OK can bind its alias,
	/// and so a fill fetch stream that overtakes it finds the subscription it answers.
	/// `held` when it resumes a held subscription. Returns the fill registered for it.
	pub(in crate::ietf::subscriber) fn register(
		&self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: &Target,
		request_id: RequestId,
		held: bool,
	) -> kio::Producer<Fill> {
		let fill = kio::Producer::new(match self.plan.join.fill.is_some() || self.plan.join.fetch {
			true => Fill::Requested,
			false => Fill::Done,
		});
		let mut state = this.state.lock();
		forget_retired_track(&state.aliases, broadcast_path, track_name);
		// A resumed subscription keeps the alias it is bound to and the data streams it
		// counted while it forwarded before.
		let (alias, tail) = match held {
			true => state
				.subscribes
				.remove(&request_id)
				.map(|held| (held.alias, held.tail))
				.unwrap_or_default(),
			false => Default::default(),
		};
		state.subscribes.insert(
			request_id,
			TrackState {
				// A resumed copy is the session's to abort from here on.
				producer: target.producer().cloned(),
				alias,
				tail,
				..TrackState::pending(track_name.to_owned(), broadcast_path.clone(), fill.clone())
			},
		);
		fill
	}

	/// Write the SUBSCRIBE, or the update resuming a held subscription, and park the origin
	/// request where a session abort can reject it.
	pub(in crate::ietf::subscriber) fn write(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		target: Target,
		mut req: OnceRequest,
		held: Option<tracks::Resumed>,
	) -> Flow {
		// The aggregate is read now: a subscriber can join while the request ID and stream
		// were awaited. Updates follow its priority from here, but no draft lets one change
		// the order.
		let aggregate = target.subscription();
		// A resumed subscription keeps the credential it was opened with.
		let (token, credential) = match &held {
			Some(held) => (None, held.credential),
			None => this.credential(),
		};
		let sent = Sent {
			credential,
			priority: aggregate.as_ref().map(|s| s.policy().priority).unwrap_or(0),
			// Without an Established subscription, a relay includes the request it holds.
			new_group: target.new_group(),
			// A timed copy asks for the units its Group IDs are in.
			properties_wanted: match &target {
				Target::Request(_) => true,
				Target::Resume(idle) => idle.properties.timescale.is_some(),
			},
		};
		let order = aggregate.map(|s| s.policy().order).unwrap_or_default();
		let request_id = req.id;
		let join = &self.plan.join;
		// Buffered only: the wait for the answer flushes it, so the local terminals still end
		// a request the peer's send window holds back.
		let written = match &held {
			// Resume the held subscription: its group order is the one it was made with,
			// since no update can change it. Its groups wait on the answer from here.
			Some(held) => {
				this.rebind_alias(request_id, Alias::Resuming(request_id));
				let forward = tracks::Forward {
					forward: true,
					filter: Some(join.filter),
					fill: join.fill,
					priority: Some(sent.priority),
					// Only a track declaring DYNAMIC_GROUPS takes one on an update.
					new_group: sent.new_group.filter(|_| held.properties.dynamic_groups),
					token: None,
				};
				this.buffer_forward(&mut req.stream.writer, &forward)
			}
			None => req.stream.writer.buffer_message(
				ietf::Subscribe::ID,
				&ietf::Subscribe {
					new_group: sent.new_group,
					request_id,
					track_namespace: broadcast_path.clone(),
					track_name: track_name.into(),
					subscriber_priority: super::priority::to_wire(sent.priority),
					group_order: order.into(),
					filter: join.filter,
					fill: join.fill,
					properties_wanted: sent.properties_wanted,
					forward: true,
					rendezvous: false,
					range_filters: false,
					authorization_token: token,
				},
			),
		};
		if let Err(err) = written {
			tracing::debug!(%err, "failed to encode subscribe");
			this.remove_subscribe(request_id);
			this.entry_ended(&self.key, request_id, Err(err.clone()));
			target.fail(err);
			return Flow::Ready(None);
		}

		tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe started");

		// Park the origin request where a session abort can reject it. The producer
		// does not exist until SUBSCRIBE_OK, and dropping this task would otherwise
		// end the track as `Dropped`.
		let resumed = match target {
			Target::Request(request) => {
				let mut state = this.state.lock();
				let Some(held) = state.subscribes.get_mut(&request_id) else {
					request.reject(Error::Stream(crate::StreamError::Cancel));
					return Flow::Ready(None);
				};
				held.pending = Some(request);
				None
			}
			Target::Resume(idle) => Some(idle),
		};
		Flow::Next(OnceStep::Answer(Answering {
			req,
			held,
			resumed,
			sent,
		}))
	}

	/// Wait for the answer, or for a local terminal to abandon the request first.
	pub(in crate::ietf::subscriber) fn answer(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		mut answering: Answering,
	) -> Flow {
		let _ = group_fetches.poll(waiter);
		let Answering { req, held, resumed, .. } = &mut answering;
		// The SUBSCRIBE goes out without waiting on the peer's SETUP, but its answer is read
		// against whether that SETUP negotiated compressed properties.
		let flate = this.peer_setup.poll_get(waiter).map(|peer| peer.flate);
		let response = match (req.stream.writer.poll_flush(waiter), flate) {
			(Poll::Ready(Err(err)), _) => Poll::Ready(Err(err)),
			(Poll::Ready(Ok(())), Poll::Ready(_)) => {
				this.poll_read_answer(waiter, &mut req.stream, &mut req.messages, held.as_mut())
			}
			_ => Poll::Pending,
		};
		// A local terminal ended the wait for the answer, so the peer still holds the request
		// to cancel.
		let mut unanswered = false;
		let waited = if let Poll::Ready(Err(err)) = response {
			Poll::Ready(AnswerWait::Response(Err(err)))
		} else if let Err(err) = self.validity.check(waiter) {
			unanswered = true;
			Poll::Ready(AnswerWait::Response(Err(err)))
		} else if self.gate.poll_denied(waiter).is_ready() {
			unanswered = true;
			Poll::Ready(AnswerWait::Response(Err(Error::Stream(
				crate::StreamError::Unauthorized,
			))))
		} else if let Poll::Ready(res) = response {
			// An answer that has already arrived wins over the local terminals. Both can be
			// ready in one poll, and taking abandonment there would discard a response the
			// publisher has already sent: if it was a rejection, the request is gone and
			// cancelling it names a dead id back at a peer entitled to object.
			Poll::Ready(AnswerWait::Response(res))
		} else {
			let mut state = this.state.lock();
			match resumed {
				// A session abort drained the subscription, and the copy with it.
				Some(_) if !state.subscribes.contains_key(&req.id) => Poll::Ready(AnswerWait::Gone),
				Some(idle) => crate::util::poll_unwanted(&mut idle.demand, waiter).map(|()| AnswerWait::Unused),
				None => match state.subscribes.get_mut(&req.id).and_then(|held| held.pending.as_mut()) {
					None => Poll::Ready(AnswerWait::Gone),
					Some(pending) => {
						crate::util::poll_unwanted(&mut pending.demand(), waiter).map(|()| AnswerWait::Unused)
					}
				},
			}
		};
		let Poll::Ready(waited) = waited else {
			return Flow::Wait(OnceStep::Answer(answering));
		};

		// A request to abandon: a resumed copy nobody holds any more goes back to lingering,
		// and a request goes once refusing it sticks.
		let abandoned = match waited {
			AnswerWait::Response(res) => {
				// An answer read means the SETUP arrived; only one read decodes compressed properties.
				let flate = flate == Poll::Ready(true);
				return self.accept(this, broadcast_path, track_name, answering, unanswered, res, flate);
			}
			AnswerWait::Gone => true,
			AnswerWait::Unused if answering.resumed.is_some() => true,
			AnswerWait::Unused => {
				let mut state = this.state.lock();
				let request_id = answering.req.id;
				match state
					.subscribes
					.get_mut(&request_id)
					.and_then(|held| held.pending.take())
				{
					None => true,
					Some(pending) if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => true,
					Some(pending) => {
						if let Some(held) = state.subscribes.get_mut(&request_id) {
							held.pending = Some(pending);
						}
						false
					}
				}
			}
		};
		match abandoned {
			true => self.abandon(this, broadcast_path, track_name, answering),
			// Demand returned in the gap.
			false => Flow::Next(OnceStep::Answer(answering)),
		}
	}

	/// Walk away from a request abandoned before it was answered.
	pub(in crate::ietf::subscriber) fn abandon(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		answering: Answering,
	) -> Flow {
		tracing::debug!(
			broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path),
			track = %track_name,
			"subscribe abandoned before it was accepted"
		);
		let Answering {
			req,
			held,
			resumed,
			sent,
			..
		} = answering;
		// A held subscription is still the track's entry: pause it again, owing the
		// answer to the resume as well.
		if let Some(held) = held
			&& this.state.lock().subscribes.contains_key(&req.id)
		{
			let upstream = tracks::Upstream {
				token_grant: req.token_grant,
				credential: sent.credential,
				stream: req.stream,
				messages: req.messages,
				request_id: req.id,
				alias: held.alias,
				properties: held.properties,
				owed: held.owed + 1,
				copy: resumed.as_ref().map(|idle| idle.track.clone()),
			};
			this.pause(self.key.clone(), upstream);
			return Flow::Ready(resumed);
		}
		// The publisher may already be serving before it answers. A session abort
		// already rejected the parked request; dropping what remains is not a second one,
		// and it took the resumed copy too.
		let aborted = this.remove_subscribe(req.id).is_none();
		Flow::Next(OnceStep::Abandon {
			cancelling: Subscriber::cancelling(req.stream),
			resumed: resumed.filter(|_| !aborted),
		})
	}

	/// Take in the answer. SUBSCRIBE_OK commits the model's immutable metadata before the
	/// alias releases any data stream that arrived ahead of this control response.
	/// `unanswered` when a local terminal ended the wait, so the peer still holds the request,
	/// and `flate` when the peer's SETUP negotiated compressed properties.
	#[expect(clippy::too_many_arguments, reason = "one step state uses each input directly")]
	pub(in crate::ietf::subscriber) fn accept(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		answering: Answering,
		unanswered: bool,
		response: Result<Answer, Error>,
		flate: bool,
	) -> Flow {
		let Answering {
			req,
			mut held,
			mut resumed,
			sent,
		} = answering;
		let request_id = req.id;
		// Only a refusal carries a Retry Interval, which a relay forwards to its own readers.
		let response = match response {
			Ok(Answer::Accepted(accepted)) => Ok(accepted),
			Ok(Answer::Refused(err, retry)) => Err((err, Some(retry))),
			Err(err) => Err((err, None)),
		};
		let accepted = match response {
			// A track that needs a property we do not understand, or carries more than we
			// could forward, is neither processed nor forwarded: the subscription is
			// cancelled and the subscribers refused.
			Ok(accepted) => match refused(&accepted.properties, this.version, flate).map(Error::from) {
				Some(err) => {
					tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, %err, "subscribe refused");
					// Refuse before waiting on the peer to acknowledge the cancellation.
					if let Some(pending) = this.take_pending(request_id) {
						pending.reject(err.clone());
					}
					this.remove_subscribe(request_id);
					this.entry_ended(&self.key, request_id, Err(err.clone()));
					if let Some(idle) = resumed {
						let _ = idle.track.abort(err);
					}
					return Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream)));
				}
				None => accepted,
			},
			Err((err, retry)) => {
				tracing::debug!(id = %request_id, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, %err, "subscribe response error");
				// Refuse before waiting on the peer to acknowledge the cancellation.
				if let Some(pending) = this.take_pending(request_id) {
					pending.refuse(crate::track::Refusal::new(err.clone(), retry));
				}
				this.remove_subscribe(request_id);
				// A held subscription that the publisher ended before answering ends its
				// entry as the PUBLISH_DONE says; one whose resume failed fails it, and is
				// cancelled since its PUBLISH_DONE has yet to come.
				let ended = held.as_mut().and_then(|held| held.ended.take());
				let cancel = unanswered || (held.is_some() && ended.is_none());
				let finished = matches!(ended, Some(Ok(())));
				this.entry_ended(&self.key, request_id, ended.unwrap_or_else(|| Err(err.clone())));
				// A resumed copy whose track finished before the resume was answered cannot
				// place the end, so it lingers again and its reader's SUBSCRIBE learns it.
				if finished && resumed.is_some() {
					return Flow::Ready(resumed);
				}
				if let Some(idle) = resumed {
					let _ = match retry {
						Some(retry) => idle.track.refuse(err, retry),
						None => idle.track.abort(err),
					};
				}
				return match cancel {
					true => Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream))),
					false => Flow::Ready(None),
				};
			}
		};
		let Accepted {
			alias,
			properties,
			largest,
		} = accepted;
		// A resumed SUBSCRIBE opts out of the properties from draft-22, so its answer carries
		// none and the copy keeps the ones it learned. Before that the answer declares them
		// again. A pause holds these too, so a later resume still knows DYNAMIC_GROUPS.
		let properties = match &resumed {
			Some(idle) if held.is_none() && !sent.properties_wanted && ietf::Filter::is_draft20(this.version) => {
				idle.properties.clone()
			}
			_ => properties,
		};
		let timing = properties.timescale;
		let info = accepted_info(&properties, this.version);
		let resuming = resumed.is_some().then(|| {
			largest.map(|largest| track::Position {
				group: largest.group,
				frame: largest.object,
			})
		});
		let plan = &self.plan;
		// A fresh copy is staged until the answer is written in below, so no reader sees it
		// before its Largest and start.
		let mut staged = None;
		let (mut track, dynamic) = match resumed.take() {
			Some(idle) => {
				if !this.state.lock().subscribes.contains_key(&request_id) {
					// Aborted with the session while the answer was in hand.
					return Flow::Ready(None);
				}
				(idle.track, idle.dynamic)
			}
			None => {
				let Some(request) = this.take_pending(request_id) else {
					// Aborted while the answer was in hand. The parked request is already rejected.
					this.remove_subscribe(request_id);
					return Flow::Ready(None);
				};
				// Pending until the answer is written in below, so a relay serving the copy
				// never reads the requested floor as where the feed starts.
				let request = request.request_start(plan.start);
				// Serves cache misses with a group FETCH. Registered before accepting, so a
				// miss queued meanwhile waits for it rather than failing for want of a handler.
				let dynamic = request.requests();
				let copy = request.stage(info);
				let track = track::Producer::clone(&copy);
				staged = Some(copy);
				(track, dynamic)
			}
		};
		track.received_moq_transport();
		track.anchored();
		track.starts_at_keys();
		// Object IDs can start past zero or skip, while readers see frame ordinals, so only
		// the group carries over: its first frame is the edge a reader can count on.
		if let Some(largest) = largest {
			track.report_object(largest.group, largest.object);
			// A live join's Largest is where its feed is, which a reader's live join measures
			// from even when a newer group lands before the joined one.
			if plan.live {
				track.report_edge(largest.group);
			}
		}
		// A live join starts at the publisher's edge; an absolute one where it asked. With
		// no Largest the join skips nothing, so every group is owed: a lower one's stream
		// may still arrive after a higher one's. This resolves the pending start. A join
		// from the oldest group leaves the groups below the edge fillable, since its readers
		// want the backlog. A join at the live edge leaves them to readers naming them:
		// moq-transport carries no max age to judge them by.
		let _ = match (plan.live, plan.start, largest) {
			(true, Some(0), Some(largest)) => track.start_resolved(largest.group),
			(true, _, Some(largest)) => track.start_at(largest.group),
			(true, _, None) => track.start_at(0),
			(false, start, _) => track.start_at(start),
		};
		let shared = match (this.session.max_datagram_size() > 0, &self.source) {
			(true, Some(source)) => Shared::new(this, source, self.key.clone(), &track),
			_ => None,
		};
		if let Some(staged) = staged {
			// `track`, a clone, keeps the committed track open.
			let _ = staged.commit();
		}
		{
			let mut state = this.state.lock();
			if let Some(held) = state.subscribes.get_mut(&request_id) {
				held.producer = Some(track.clone());
				held.datagram = shared.as_ref().map(|shared| shared.producer.clone());
				held.timing = timing;
				held.fill_ok(largest);
				// A group-0 start joins filterless with no fill for the Largest group's head,
				// so a stream there that starts mid-group is a cut message: drop it, and the
				// readers skip that group, rather than surface its tail as the whole group.
				// Largest's object is inclusive, so even object 0 may already be gone.
				if plan.live
					&& plan.start == Some(0)
					&& let Some(largest) = largest
				{
					held.headless_through = held.headless_through.max(Some(largest.group));
				}
			}
		}
		this.entry_info(&self.key, request_id, track.info());
		// A resumed subscription stays bound to the alias it was held with.
		if held.is_some() {
			this.rebind_alias(request_id, Alias::Active(request_id));
		} else if let Err(err) = this.register_alias(request_id, alias) {
			if matches!(err, Error::Duplicate) {
				tracing::warn!(track_alias = %alias, "publisher reused a live track alias for another track");
				this.session.close(
					super::error::to_session_code(&SessionError::from(&err)),
					err.to_string().as_ref(),
				);
			} else {
				tracing::warn!(track_alias = %alias, %err, "could not bind track alias");
				// Refuse before waiting on the peer to acknowledge the cancellation.
				this.remove_subscribe(request_id);
				this.entry_ended(&self.key, request_id, Err(err.clone()));
				let _ = track.abort(err);
				return Flow::Next(OnceStep::Refuse(Subscriber::cancelling(req.stream)));
			}
			this.remove_subscribe(request_id);
			let _ = track.abort(err);
			return Flow::Ready(None);
		}
		let fetching = match plan.join.fetch && largest.is_some() {
			true => this.start_joining_fetch(request_id, &track),
			false => None,
		};

		let joined = (plan.live && plan.start.is_none()).then(|| largest.map_or(0, |largest| largest.group));
		let sent_bounds = (
			plan.start,
			plan.subscription.as_ref().and_then(|subscription| subscription.end()),
		);
		let live = Established {
			alias,
			properties,
			largest,
			timing,
			shared,
			resuming,
			fetching,
			requested: sent.new_group,
			dynamic_groups: track.info().refresh.enabled(),
			wanted: false,
			sent_priority: sent.priority,
			priority: sent.priority,
			sent_bounds,
			wanted_bounds: sent_bounds,
			joined,
			unanswered: 0,
			updated_range: false,
			prior_bounds: sent_bounds,
			finished: false,
			credential: sent.credential,
			demand: track.demand(),
			subscribed: track
				.subscription()
				.is_some_and(|subscription| !subscription.ranges.is_empty()),
			done: ReadPublishDone::default(),
			track,
			dynamic,
		};
		Flow::Next(OnceStep::Serve(Serving { req, live }))
	}

	/// The event that ends or updates the Established subscription.
	pub(in crate::ietf::subscriber) fn poll_end(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		group_fetches: &mut TaskSet,
		serving: &mut Serving,
	) -> Poll<ServeEnd> {
		let Serving { req, live } = serving;
		let request_id = req.id;
		let fill = &req.fill;
		let stream = &mut req.stream;
		let messages = &mut req.messages;

		if self.gate.poll_denied(waiter).is_ready() {
			return Poll::Ready(ServeEnd::Revoked);
		}
		// An update the peer's send window holds back goes out from here, so it never
		// holds back the ends below.
		if let Poll::Ready(Err(err)) = stream.writer.poll_flush(waiter) {
			return Poll::Ready(ServeEnd::Failed(err));
		}
		live.poll_joining(waiter);
		// The track ending, with an error or not, is for the arms below to report.
		if let Poll::Ready(Ok(Some(requested))) = live.dynamic.poll_requested_fill(waiter) {
			return Poll::Ready(ServeEnd::Fill(requested));
		}
		let _ = group_fetches.poll(waiter);
		let track = &mut live.track;
		// A group past the answer's Largest also makes the copy current, so a join
		// whose head never arrives cannot hold every later group back.
		if let Some(largest) = live.resuming
			&& (poll_headed(fill, waiter).is_ready()
				|| largest.is_some_and(|largest| track.poll_past(largest.group, waiter).is_ready()))
		{
			// An absolute feed starts where it asked, whatever the answer's Largest; a
			// live join's starts there.
			let from = live.sent_bounds.0.filter(|_| !self.plan.live);
			let answered = match largest {
				// A feed ending before the answer's Largest never shows it, so the
				// answer alone makes the copy current. A live join's feed is open.
				Some(largest) if !self.plan.live && live.sent_bounds.1.is_some_and(|end| end <= largest.group) => {
					track.set_live_ahead(Some(largest), None, from)
				}
				// An Object ID is no frame ordinal, so the cache does not record it.
				largest => track.set_live(largest, None, from),
			};
			live.resuming = None;
			// An answer behind the copy's cache fails it.
			if let Err(err) = answered {
				tracing::warn!(%err, "subscribe ok behind the cache");
				return Poll::Ready(ServeEnd::Invalid(err));
			}
		}
		// The last subscriber left: the upstream subscription goes with it, as on
		// lite, and the copy lingers for fetches and a returning subscriber.
		while let Poll::Ready(Ok(subscription)) = live.track.poll_subscription_changed(waiter) {
			live.subscribed = subscription
				.as_ref()
				.is_some_and(|subscription| !subscription.ranges.is_empty());
			if let Some(subscription) = subscription {
				live.priority = subscription.policy().priority;
				live.wanted_bounds = wire_bounds(&subscription, live.joined);
			}
		}
		loop {
			match live.demand.poll_wanted_changed(waiter) {
				Poll::Ready(Ok(next)) => live.wanted = next,
				Poll::Ready(Err(_)) => live.wanted = false,
				Poll::Pending => break,
			}
			if !live.wanted {
				break;
			}
		}
		if !live.subscribed || !live.wanted {
			return Poll::Ready(ServeEnd::Idle);
		}
		let updating = &live.track;
		let done = live.done.poll(
			waiter,
			&mut stream.reader,
			this.version,
			&mut live.unanswered,
			messages,
			|ok| {
				if let Some(largest) = ok.largest {
					updating.report_object(largest.group, largest.object);
				}
				let mut state = this.state.lock();
				if let Some(held) = state.subscribes.get_mut(&request_id) {
					held.fill_ok(ok.largest);
				}
			},
		);
		if let Poll::Ready(res) = done {
			// Only the update was refused, so the copy outlives the subscription it ended.
			let refused = live.updated_range
				&& live.unanswered > 0
				&& (res.as_ref()).is_ok_and(|done| done.status_code == ietf::PublishDoneStatus::UpdateFailed.code());
			if refused {
				this.state.lock().refuses_ranges = true;
				return Poll::Ready(ServeEnd::Reopen);
			}
			let res = res.and_then(|done| done.end(this.version).map(|()| done));
			return Poll::Ready(ServeEnd::Done(res));
		}
		// One REQUEST_UPDATE in flight at a time, which any MAX_REQUEST_UPDATES
		// allows. Changes arriving meanwhile coalesce into the aggregate, read
		// once its answer lands. Polled after the answers are read for that reason.
		if live.unanswered > 0 {
			return Poll::Pending;
		}
		let new_group = live.demand.poll_asked(waiter).filter(|&value| {
			live.dynamic_groups
				&& largest_group(&live.track, live.largest).is_some_and(|largest| value > largest)
				&& live.requested.is_none_or(|requested| value > requested)
		});
		let bounds = live.wanted_bounds;
		let sent_bounds = live.sent_bounds;
		let refuses_ranges = this.state.lock().refuses_ranges;
		if refuses_ranges && !live.covered() {
			return Poll::Ready(ServeEnd::Reopen);
		}
		let widened = match (bounds.0, sent_bounds.0) {
			(None, Some(_)) => true,
			(Some(start), Some(prior)) => start < prior,
			_ => false,
		} || match (bounds.1, sent_bounds.1) {
			(None, Some(_)) => true,
			(Some(end), Some(prior)) => end > prior,
			_ => false,
		};
		// A narrower range a peer refuses to update to only delivers more than it asks.
		let ranges = if bounds != sent_bounds && !refuses_ranges {
			// Widen from the requested group bounds, not a fresh Next Object edge:
			// that would cut the unread tail of a group already in flight.
			let mut join = Join {
				filter: match bounds {
					(None | Some(0), None) => Filter::Unfiltered,
					(start, end) => Filter::Absolute {
						start: ietf::Location {
							group: start.unwrap_or(0),
							object: 0,
						},
						end: end
							.and_then(|end| end.checked_sub(1))
							.map(|group| ietf::EndLocation { group, object: None }),
					},
				},
				..Default::default()
			};
			if widened && Filter::is_draft20(this.version) {
				join.fill = Some(ietf::Fill {
					filter: Some(match bounds.0 {
						None => Filter::Relative(1),
						Some(_) => join.filter,
					}),
					group_order: Some(GroupOrder::Ascending),
					range_filters: false,
				});
			}
			Some(join)
		} else {
			None
		};
		let mut update = Update {
			filter: ranges.as_ref().map(|join| join.filter),
			fill: ranges.and_then(|join| join.fill),
			priority: (live.priority != live.sent_priority).then_some(live.priority),
			new_group,
			token: this.poll_renewal(&mut live.credential, waiter),
		};
		let mut state = this.state.lock();
		let Some(held) = state.subscribes.get_mut(&request_id) else {
			return Poll::Ready(ServeEnd::Idle);
		};
		// Reserve the new fill while holding the old slot. A stream that already
		// owns a head must hand it off, but a reset may have discarded a pending
		// fill's header, leaving nothing that could settle that request.
		let prior_fill = held.fill.clone();
		let filling = if update.fill.is_some() {
			match prior_fill.poll(waiter, |fill| match **fill {
				Fill::Active | Fill::Ready { .. } => Poll::Pending,
				_ => Poll::Ready(()),
			}) {
				Poll::Ready(Ok(fill)) => Some(fill),
				Poll::Ready(Err(_)) => {
					return Poll::Ready(ServeEnd::Invalid(Error::Stream(crate::StreamError::Cancel)));
				}
				Poll::Pending => {
					update.filter = None;
					update.fill = None;
					None
				}
			}
		} else {
			None
		};
		if update.priority.is_none() && update.new_group.is_none() && update.filter.is_none() && update.token.is_none()
		{
			return Poll::Pending;
		}
		let update_id = this.control.next_request_id();
		if let Some(mut filling) = filling {
			// A handler may already have the old header and be waiting on its
			// answer. It must keep the old state, never claim the new request.
			if let Fill::Failed { key } = *filling {
				held.headless_through = held.headless_through.max(Some(key));
			}
			filling.cancel();
			drop(filling);
			held.fill = kio::Producer::new(Fill::Requested);
			held.fill_range = match update.fill.and_then(|fill| fill.filter.or(update.filter)) {
				Some(Filter::Absolute { start, end }) => Some((start, end.map(|end| end.group))),
				Some(Filter::Unfiltered) => Some((ietf::Location { group: 0, object: 0 }, None)),
				_ => None,
			};
			let previous = held.fetch_id.replace(update_id);
			if let Some(previous) = previous {
				state.fetches.remove(&previous);
			}
			state.fetches.insert(update_id, FillRequest::Update(request_id));
		}
		Poll::Ready(ServeEnd::Update(update_id, update, bounds))
	}

	/// Act on an event of the Established subscription.
	pub(in crate::ietf::subscriber) fn ended(
		&mut self,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		serving: &mut Serving,
		end: ServeEnd,
	) -> Served {
		let Serving { req, live } = serving;
		match end {
			ServeEnd::Invalid(err) => {
				let _ = live.track.clone().abort(err.clone());
				Served::Ended(Ending::Cancelled { err, revoked: false })
			}
			ServeEnd::Update(update_id, update, bounds) => {
				req.messages
					.carrying(&this.auth, update.token.as_ref().and(live.credential));
				let changed_range = update.filter.is_some();
				let (asked, new_group) = (update.priority, update.new_group);
				if let Err(err) = req.stream.writer.buffer_message(
					ietf::SubscribeUpdate::ID,
					&ietf::SubscribeUpdate {
						request_id: update_id,
						subscriber_priority: update.priority.map(super::priority::to_wire),
						forward: None,
						filter: update.filter,
						authorization_token: update.token,
						new_group: update.new_group,
						fill: update.fill,
					},
				) {
					tracing::debug!(%err, "failed to update the subscription");
					let _ = live.track.clone().abort(err.clone());
					return Served::Ended(Ending::Closed(Err(err)));
				}
				if changed_range {
					live.prior_bounds = std::mem::replace(&mut live.sent_bounds, bounds);
					let _ = live.track.start_at(live.sent_bounds.0);
				}
				if let Some(asked) = asked {
					live.sent_priority = asked;
				}
				if let Some(value) = new_group {
					live.requested = Some(value);
				}
				live.unanswered += 1;
				live.updated_range = changed_range;
				Served::Continue
			}
			ServeEnd::Reopen => {
				tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "peer refuses range updates, subscribing again");
				// The copy lingers, and subscribes again at once for the readers it kept.
				Served::Ended(Ending::Cancelled {
					err: Error::Stream(crate::StreamError::Cancel),
					revoked: false,
				})
			}
			ServeEnd::Failed(err) => {
				tracing::debug!(%err, "failed to update the subscription");
				let _ = live.track.clone().abort(err.clone());
				Served::Ended(Ending::Closed(Err(err)))
			}
			ServeEnd::Revoked => {
				tracing::info!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscription no longer authorized");
				let _ = live
					.track
					.clone()
					.abort(Error::Stream(crate::StreamError::Unauthorized));
				Served::Ended(Ending::Cancelled {
					err: Error::Stream(crate::StreamError::Unauthorized),
					revoked: true,
				})
			}
			ServeEnd::Fill(requested) => {
				group_fetches.push(ServeFill::new(
					this.clone(),
					broadcast_path.clone(),
					track_name.to_owned(),
					requested,
					Later::Known(live.timing),
					Some(Heading { request_id: req.id }),
					None,
				));
				Served::Continue
			}
			ServeEnd::Idle => {
				tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe cancelled (idle)");
				Served::Ended(Ending::Idle)
			}
			ServeEnd::Done(res) => {
				// Only TRACK_ENDED ends a listing entry quietly; a clean end of another
				// kind, such as SUBSCRIPTION_ENDED, leaves the track's fate unknown.
				let end = match &res {
					Ok(done) => tracks::listing_end(done, this.version),
					Err(err) => Err(err.clone()),
				};
				match res.map(|done| done.stream_count) {
					Ok(count) => {
						tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "subscribe complete");
						// The publisher sends PUBLISH_DONE once every data stream it opened
						// is closed, but QUIC does not order them, so some can still be on
						// their way. Wait until Stream Count of their headers arrived and
						// each is read to its end, or a bounded grace for any reset before
						// its header (the draft says to use a timeout). The count is a hint:
						// a published peer sends 0, which waits out the grace.
						let held = this
							.state
							.lock()
							.subscribes
							.get(&req.id)
							.map(|held| (held.tail.consume(), held.fill.clone()));
						match held {
							Some((tail, fill)) => {
								return Served::Settle {
									settle: Settle::new(&this.runtime, tail),
									fill,
									count,
									end,
								};
							}
							None => live.publisher_ended(&end, self.plan.live),
						}
					}
					Err(err) => {
						tracing::debug!(%err, "subscribe ended with error");
						let _ = live.track.clone().abort(err);
					}
				}
				// The publisher already ended the request, so there is nothing to cancel.
				Served::Ended(Ending::Closed(end))
			}
		}
	}

	/// The publisher's end, its data streams accounted for, reaches the copy.
	pub(in crate::ietf::subscriber) fn settled(
		&mut self,
		this: &Subscriber,
		mut serving: Serving,
		fill: kio::Producer<Fill>,
		end: Result<(), Error>,
	) -> Flow {
		// No tail is coming for the head. Only TRACK_ENDED makes it the whole group, even one
		// that lands after this. Any other end leaves the group open upstream, so the head is
		// cut short rather than passed off as the whole group.
		if let Ok(mut fill) = fill.write() {
			match &end {
				Ok(()) => fill.end(),
				Err(err) => fill.abort(err.clone()),
			}
		}
		serving.live.publisher_ended(&end, self.plan.live);
		if end.is_ok() && serving.live.shared.is_some() {
			let mut state = this.state.lock();
			let routed = state.datagram_ends.get_or_insert_with(Default::default).consume();
			return Flow::Next(OnceStep::Datagrams { serving, routed });
		}
		// The publisher already ended the request, so there is nothing to cancel.
		self.finish(this, serving, Ending::Closed(end))
	}

	/// Clean up after the Established subscription ended.
	pub(in crate::ietf::subscriber) fn finish(&mut self, this: &Subscriber, serving: Serving, ending: Ending) -> Flow {
		let Serving { req, mut live } = serving;
		let request_id = req.id;
		if let Some(mut shared) = live.shared.take() {
			shared.end(match &ending {
				Ending::Idle => Err(Error::Stream(crate::StreamError::Cancel)),
				Ending::Cancelled { err, .. } => Err(err.clone()),
				Ending::Closed(end) => end.clone(),
			});
		}
		// Release an unallocated join now, or let the session cancel its committed request.
		live.fetching = None;

		match &ending {
			Ending::Idle => {
				if this.is_entry(&self.key, request_id) && this.state.lock().subscribes.contains_key(&request_id) {
					// A listed track's subscription pauses rather than ends, held again as its entry.
					live.track.set_idle();
					let upstream = tracks::Upstream {
						token_grant: req.token_grant,
						credential: live.credential,
						stream: req.stream,
						messages: req.messages,
						request_id,
						alias: live.alias,
						properties: live.properties.clone(),
						owed: live.unanswered,
						copy: Some(live.track.clone()),
					};
					this.pause(self.key.clone(), upstream);
					return Flow::Ready(Some(live.idle()));
				}
			}
			Ending::Cancelled { err, .. } => this.entry_ended(&self.key, request_id, Err(err.clone())),
			Ending::Closed(end) => this.entry_ended(&self.key, request_id, end.clone()),
		}

		// Clean up
		let aborted = this.remove_subscribe(request_id).is_none();

		let linger = match ending {
			Ending::Closed(end) => {
				// The publisher already ended the request, so a FIN is all we owe it, unless an
				// update its send window held back would go out truncated behind it.
				let stream = req.stream;
				match stream.writer.is_flushed() {
					true => {
						stream.writer.closing().ok();
					}
					false => stream.writer.abort(&Error::Stream(crate::StreamError::Cancel)),
				}
				// A reader may still miss history the publisher holds, such as a group whose
				// fetch was in flight as the track ended, so a finished copy keeps serving fills.
				return Flow::Ready((end.is_ok() && !aborted).then(|| live.idle()));
			}
			// A session abort took the copy too, and a revoked grant ended it.
			Ending::Idle => !aborted,
			Ending::Cancelled { revoked, .. } => !aborted && !revoked,
		};
		// What the copy cached goes stale from here. Marked before the cancel, which waits
		// on the publisher: it stops serving as soon as the cancel lands, and a reader
		// returning in between must not take the cache as the live edge.
		if linger {
			live.track.set_idle();
		}
		// Refusing the copy wakes its FETCH jobs too. Keep driving their cancels while this
		// stream waits for its FIN, even if the peer never ACKs it.
		Flow::Next(OnceStep::Cancel {
			cancelling: Subscriber::cancelling(req.stream),
			live: linger.then_some(live),
		})
	}
}

impl Established {
	/// Whether the range upstream was asked for delivers all the readers want.
	pub(in crate::ietf::subscriber) fn covered(&self) -> bool {
		let (start, end) = self.wanted_bounds;
		let (sent_start, sent_end) = self.sent_bounds;
		let starts = match (start, sent_start) {
			(None, None) => true,
			// The live edge, which a start at or below it reaches.
			(None, Some(sent)) => sent <= largest_group(&self.track, self.largest).unwrap_or(0),
			(Some(start), None) => self.joined.is_some_and(|joined| start >= joined),
			(Some(start), Some(sent)) => start >= sent,
		};
		starts && sent_end.is_none_or(|sent| end.is_some_and(|end| end <= sent))
	}

	/// Drive the joining FETCH until it is done with.
	pub(in crate::ietf::subscriber) fn poll_joining(&mut self, waiter: &kio::Waiter) {
		if let Some(fetching) = self.fetching.as_mut()
			&& let Poll::Ready(res) = fetching.poll(waiter)
		{
			self.fetching = None;
			if let Err(err) = res {
				tracing::debug!(%err, "joining FETCH failed, joining at the next whole group");
			}
		}
	}

	/// The publisher ended the subscription with `end`, its data streams accounted for.
	pub(in crate::ietf::subscriber) fn publisher_ended(&mut self, end: &Result<(), Error>, live_join: bool) {
		// Only TRACK_ENDED ends the track. Any other status ends just this
		// subscription, so the copy fails rather than declare an end the
		// track may run past: a later reader subscribes afresh to the same
		// name, and its groups continue.
		match end {
			// Once an END_OF_TRACK declared the end at the newest group, this
			// ends the copy's wait for the keys below it that never arrived:
			// every data stream is accounted for, so with sparse starts they
			// never existed.
			Ok(()) => {
				match self.short() {
					// What it delivered says nothing of the groups outside the range, not even
					// that none exist.
					Some((start, end)) => {
						let asked = track::Settled {
							start: Some(start),
							end,
							budget: Duration::MAX,
							ended: true,
						};
						self.track.settle_range(asked, None);
						self.track.set_idle();
					}
					None if live_join => {
						// A live-edge feed can end after serving only its newest group. The
						// publisher's end is real, but this copy has not reached the older
						// history. Keep it resumable so a later fill can reopen the feed for
						// those groups instead of treating the newest group as the whole copy.
						self.finished = true;
						let _ = self.track.finish_shared();
					}
					None => {
						self.finished = true;
						let _ = self.track.finish_shared();
					}
				}
			}
			Err(err) => {
				let _ = self.track.clone().abort(err.clone());
			}
		}
	}

	/// The range the subscription asked, when that is all it accounts for of the ended track: it
	/// stops short of the end, or the end is nowhere said.
	fn short(&self) -> Option<(u64, u64)> {
		// An update the publisher never answered may not have reached it.
		let bounds = match self.updated_range && self.unanswered > 0 {
			true => self.prior_bounds,
			false => self.sent_bounds,
		};
		let (start, end) = (bounds.0?, bounds.1?);
		let short = (self.track.consume().final_key()).is_none_or(|fin| end < fin);
		short.then_some((start, end))
	}

	/// The copy, to linger.
	pub(in crate::ietf::subscriber) fn idle(self) -> Idle {
		Idle {
			demand: self.track.demand(),
			track: self.track,
			dynamic: self.dynamic,
			properties: self.properties,
			finished: self.finished,
		}
	}
}

/// Keeps a copy nobody subscribes to, cache and all, for fetches and a subscriber
/// returning soon: `Some` once one does, to subscribe again, `None` once nobody held
/// it through the linger, or the session ended. A copy whose feed ran to the track's end never
/// subscribes again, nor for a reader within the one range its feed settled.
///
/// The session holds no upstream subscription for the copy meanwhile, so it marks the
/// copy unfed: a bounded read's holes in the history it reached are misses at once, which the
/// fills answer, and a read of what it never reached subscribes (see [`wants_feed`]). A
/// subscription whose ranges all lie below the Largest Object the publisher reported
/// reads only history, so it is served that way too, as a FETCH would be, rather than
/// subscribing.
pub(super) struct Linger {
	pub(in crate::ietf::subscriber) idle: Option<Idle>,
	/// The copy's entry in the session's registry, so a session abort ends it with its error.
	pub(in crate::ietf::subscriber) id: u64,
	pub(in crate::ietf::subscriber) linger: crate::clock::Deadline,
	pub(in crate::ietf::subscriber) subscribed: bool,
	/// The grant stopped covering the copy: its fetches answer before it goes.
	pub(in crate::ietf::subscriber) revoked: bool,
}

/// What ended a wait while lingering.
pub(super) enum LingerStep {
	Fill(track::FillGroups),
	Subscribe,
	Expired,
	Revoked,
	Closed,
}

impl Linger {
	pub(in crate::ietf) fn new(this: &Subscriber, idle: Idle) -> Self {
		// Registered so a session abort ends the copy with its error.
		let id = {
			let mut state = this.state.lock();
			state.next_lingering += 1;
			let id = state.next_lingering;
			state.lingering.insert(id, idle.track.clone());
			id
		};
		let linger = crate::clock::Deadline::new(&this.runtime);
		idle.track.set_fed(crate::track::Fed::none());
		let subscribed = idle
			.track
			.subscription()
			.is_some_and(|subscription| idle.wants_feed(&subscription));
		Self {
			idle: Some(idle),
			id,
			linger,
			subscribed,
			revoked: false,
		}
	}

	/// Leave the linger, subscribing again when `resume`.
	pub(in crate::ietf::subscriber) fn finish(&mut self, this: &Subscriber, resume: bool) -> Poll<Option<Idle>> {
		// The session's abort took it out of the registry already, or this does.
		let registered = this.state.lock().lingering.remove(&self.id).is_some();
		Poll::Ready(self.idle.take().filter(|_| resume && registered))
	}

	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Option<Idle>> {
		loop {
			if self.revoked {
				ready!(this.poll_drain(group_fetches, waiter));
				return self.finish(this, false);
			}
			let idle = self.idle.as_mut().expect("lingering");
			let step = if idle.track.poll_aborted(waiter).is_ready() {
				LingerStep::Closed
			} else if gate.poll_denied(waiter).is_ready() {
				LingerStep::Revoked
			} else if let Poll::Ready(Ok(Some(fill))) = idle.dynamic.poll_requested_fill(waiter) {
				LingerStep::Fill(fill)
			} else {
				let _ = group_fetches.poll(waiter);
				while let Poll::Ready(Ok(subscription)) = idle.track.poll_subscription_changed(waiter) {
					self.subscribed = subscription
						.as_ref()
						.is_some_and(|subscription| idle.wants_feed(subscription));
				}
				if self.subscribed {
					LingerStep::Subscribe
				} else if crate::util::poll_unwanted(&mut idle.demand, waiter).is_ready() {
					// Nobody holds it: let it go after the linger. A reader waiting on a fetch
					// holds it too. A holder returning restarts the countdown when it next leaves.
					if self.linger.deadline().is_none() {
						self.linger.set(this.runtime.now().checked_add(track::IDLE_LINGER));
					}
					ready!(self.linger.poll(waiter));
					LingerStep::Expired
				} else {
					self.linger.set(None);
					return Poll::Pending;
				}
			};

			match step {
				LingerStep::Fill(fill) => {
					group_fetches.push(ServeFill::new(
						this.clone(),
						broadcast_path.clone(),
						track_name.to_owned(),
						fill,
						Later::Known(idle.properties.timescale),
						None,
						None,
					));
				}
				LingerStep::Subscribe => {
					// Marked before the SUBSCRIBE goes out: a hole may arrive live from here.
					idle.track.set_fed(crate::track::Fed::All);
					return self.finish(this, true);
				}
				LingerStep::Expired => {
					let mut idle = self.idle.take().expect("lingering");
					match idle.track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) {
						Ok(()) => {
							tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track released (idle)");
							this.state.lock().lingering.remove(&self.id);
							return Poll::Ready(None);
						}
						Err(used) => {
							idle.track = used;
							self.idle = Some(idle);
							self.linger.set(None);
						}
					}
				}
				LingerStep::Revoked => {
					tracing::info!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "lingering track no longer authorized");
					let _ = idle
						.track
						.clone()
						.abort(Error::Stream(crate::StreamError::Unauthorized));
					self.revoked = true;
				}
				LingerStep::Closed => return self.finish(this, false),
			}
		}
	}
}

impl Subscriber {
	/// Tell the publisher to stop serving a subscription we are walking away from.
	///
	/// Every path that abandons an Established subscription goes through here, because
	/// staying silent is what leaves the publisher serving a track nobody is reading and
	/// feeding an alias we already retired.
	///
	/// There is no UNSUBSCRIBE message, only the stream itself: a FIN is explicitly not a
	/// cancellation (draft-22 section 6.4.2.2), so section 6.4.2.3's pair applies, an endpoint
	/// that has already FINed its sending direction cancels with STOP_SENDING on the
	/// receiving one.
	pub(in crate::ietf::subscriber) fn cancelling(mut stream: Stream<Transport, Version>) -> Cancelling {
		// STOP_SENDING needs no acknowledgement, so it goes first and the wait covers only
		// what we still have to deliver.
		stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));

		// Finishing alone would leave the writer's Drop free to RESET_STREAM, and a stream
		// that has sent its FIN is still retransmitting: the reset would discard what we
		// already wrote. Closing consumes the writer, removing that fallback, and waits for
		// the acknowledgement. A request the peer's send window held back resets instead.
		Cancelling(StreamClose::new(stream))
	}

	/// Send the joining FETCH that follows a draft-18 SUBSCRIBE, and keep reading its
	/// answer until the subscription ends.
	///
	/// It asks for the head of the group SUBSCRIBE_OK names as Largest, and nothing below
	/// it: an earlier start's groups are the copy's fills, one FETCH per run of them. The
	/// subscribe's request id names the FETCH. The data
	/// arrives on its own fetch stream and [`RecvFill`] stitches it. A refusal or a
	/// failed send settles the fill as [`Fill::Failed`], as a failed draft-22 fill does: only
	/// the head's group is lost, and a whole group still stands alone. A malformed answer
	/// closes the session.
	pub(in crate::ietf::subscriber) fn start_joining_fetch(
		&self,
		subscribe_id: RequestId,
		track: &track::Producer,
	) -> Option<JoiningTask> {
		let fill = self.state.lock().subscribes.get(&subscribe_id)?.fill.clone();
		let state = kio::Shared::<JoiningState>::default();
		let join = JoinFetch {
			this: self.clone(),
			subscribe_id,
			track: track.clone(),
			fill,
			progress: state.clone(),
			validity: self.validity.start(),
			messages: super::request_stream::Messages::new(self.session.clone()),
			step: JoinStep::Open(Default::default()),
		};
		Some(JoiningTask {
			work: Some(join),
			state,
			tasks: self.tasks.clone(),
		})
	}

	/// The answer to a TRACK_STATUS: TRACK_STATUS_OK, or the publisher's refusal as the inner
	/// error. The outer error is a reply we could not read as either.
	pub(in crate::ietf::subscriber) fn poll_read_track_status_response(
		&self,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<Result<Result<ietf::TrackStatusOk, Error>, Error>> {
		let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
		// Each answer fills its body exactly: one with bytes left over is not that answer.
		let code = match type_id {
			id if id == ietf::TrackStatusOk::ID => {
				return Poll::Ready(Ok(Ok(body.message::<ietf::TrackStatusOk>(self.version)?)));
			}
			ietf::RequestError::ID if true => body.message::<ietf::RequestError>(self.version)?.error_code,
			_ => return Poll::Ready(Err(Error::UnexpectedMessage)),
		};
		Poll::Ready(Ok(Err(request::from_code(
			code,
			request::Kind::TrackStatus,
			self.version,
		))))
	}
}

/// Reads the PUBLISH_DONE that ends an Established subscription, and on the way the answers
/// to the REQUEST_UPDATEs counted in `unanswered`. Any other message is unexpected.
///
/// The publisher must send it before its FIN (draft-22 section 6.4.2.2), so a FIN
/// without one is a failed request, not a clean end.
#[derive(Default)]
pub(super) struct ReadPublishDone {
	/// A refused update is followed by PUBLISH_DONE, which ends the subscription. Its
	/// count stays, so no further update goes out meanwhile, and no answer is owed.
	pub(in crate::ietf::subscriber) refused: bool,
}

impl ReadPublishDone {
	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		version: Version,
		unanswered: &mut u64,
		messages: &mut super::request_stream::Messages,
		mut acknowledged: impl FnMut(ietf::RequestOk),
	) -> Poll<Result<ietf::PublishDone<'static>, Error>> {
		loop {
			let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
			if type_id == ietf::PublishDone::ID {
				let msg = body.message::<ietf::PublishDone>(version)?.into_owned();
				tracing::debug!(msg = ?msg, "received publish done");
				return Poll::Ready(Ok(msg));
			}
			let answer =
				matches!(type_id, ietf::RequestOk::ID | ietf::RequestError::ID) && !self.refused && *unanswered > 0;
			if !answer {
				return Poll::Ready(Err(Error::UnexpectedMessage));
			}
			let mut data = body.decoder(version);
			match type_id {
				ietf::RequestOk::ID => {
					let msg = ietf::RequestOk::decode_msg(&mut data, version)?;
					tracing::debug!(msg = ?msg, "subscription update ok");
					acknowledged(msg);
					*unanswered -= 1;
				}
				_ => {
					let msg = ietf::RequestError::decode_msg(&mut data, version)?;
					messages.refused(msg.error_code);
					tracing::debug!(msg = ?msg, "subscription update refused");
					self.refused = true;
				}
			}
		}
	}
}

/// A subscription's request stream being cancelled; see [`Subscriber::cancelling`].
pub(super) struct Cancelling(StreamClose);

impl Cancelling {
	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.0.poll(waiter)) {
			tracing::debug!(%err, "failed to close the subscribe stream");
		}
		Poll::Ready(())
	}
}

/// A draft-18 joining FETCH; see [`Subscriber::start_joining_fetch`].
pub(super) struct JoinFetch {
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) subscribe_id: RequestId,
	pub(in crate::ietf::subscriber) track: track::Producer,
	/// The subscription's fill, which the head this FETCH brings settles.
	pub(in crate::ietf::subscriber) fill: kio::Producer<Fill>,
	pub(in crate::ietf::subscriber) progress: kio::Shared<JoiningState>,
	pub(in crate::ietf::subscriber) validity: crate::model::broadcast::RequestValidity,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	pub(in crate::ietf::subscriber) step: JoinStep,
}

pub(super) enum JoinStep {
	/// Opening the request stream.
	Open(crate::transport::open::Open),
	/// Waiting for FETCH_OK, flushing the FETCH meanwhile.
	Answer(Stream<Transport, Version>),
	/// The request stays open while the subscription still needs its fill. From draft 18
	/// it may carry a GOAWAY meanwhile; before that, nothing follows the answer here.
	Listen {
		stream: Stream<Transport, Version>,
		/// The publisher finished its side.
		finished: bool,
	},
	/// Closing the request, then ending with how it went.
	Close(StreamClose, Result<(), Error>),
	/// Over: polled no more.
	Done,
}

impl JoinFetch {
	/// Ready once the subscription cancelled the join.
	pub(in crate::ietf::subscriber) fn poll_cancelled(
		progress: &kio::Shared<JoiningState>,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		progress
			.poll(waiter, |state| {
				state.cancelled.then_some(()).map_or(Poll::Pending, Poll::Ready)
			})
			.map(drop)
	}

	/// Abandon the request's reads and close it, ending with `res`.
	pub(in crate::ietf::subscriber) fn close(
		mut stream: Stream<Transport, Version>,
		res: Result<(), Error>,
	) -> JoinStep {
		stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
		JoinStep::Close(StreamClose::new(stream), res)
	}

	pub(in crate::ietf::subscriber) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_join(waiter));
		// A refusal costs only the head, but a malformed answer is the peer breaking the
		// protocol, which closes the session as it would on any request.
		if let Err(err) = &res
			&& is_protocol_violation(err)
		{
			self.this.session.close(
				super::error::to_session_code(&SessionError::from(err)),
				err.to_string().as_ref(),
			);
		}
		// Release a mid-group tail parked on the head, including one still being written:
		// a request that failed after FETCH_OK cannot be trusted to finish its stream.
		if res.is_err() {
			let largest = self
				.this
				.state
				.lock()
				.subscribes
				.get(&self.subscribe_id)
				.and_then(|track| track.fill_largest);
			if let Ok(mut state) = self.fill.write()
				&& matches!(*state, Fill::Requested | Fill::Serving(_) | Fill::Active)
			{
				*state = Fill::failed(largest);
			}
		}
		Poll::Ready(res)
	}

	/// Open the request stream and write the FETCH, registering its ID.
	pub(in crate::ietf::subscriber) fn open(
		&mut self,
		waiter: &kio::Waiter,
		open: &mut crate::transport::open::Open,
	) -> Poll<Result<Stream<Transport, Version>, Error>> {
		// This subscription owns its joining fetch, so wait for stream credit.
		// No ID is spent while opening a stream, so dropping a blocked open
		// cannot leave a gap in the peer's sequential request IDs.
		self.validity.check(waiter)?;
		if let Poll::Ready(err) = self.track.poll_aborted(waiter) {
			return Poll::Ready(Err(err));
		}
		let stream = ready!(Stream::poll_open(&self.this.session, open, self.this.version, waiter))?;
		let mut stream = stream.with_stats(self.this.origin.stats());
		let fetch_id = self.this.control.next_request_id();
		self.progress.lock().committed = true;
		{
			let mut state = self.this.state.lock();
			if let Some(track) = state.subscribes.get_mut(&self.subscribe_id) {
				track.fetch_id = Some(fetch_id);
				state.fetches.insert(fetch_id, FillRequest::Joining(self.subscribe_id));
			}
		}
		// Flushed while waiting for the answer, so a cancellation still ends a request the
		// peer's send window holds back.
		stream.writer.buffer_message(
			ietf::Fetch::ID,
			&ietf::Fetch {
				authorization_token: self.this.credential().0,
				request_id: fetch_id,
				subscriber_priority: super::priority::to_wire(
					self.track.subscription().map(|s| s.policy().priority).unwrap_or(0),
				),
				group_order: GroupOrder::Ascending,
				fetch_type: FetchType::RelativeJoining {
					subscriber_request_id: self.subscribe_id,
					group_offset: 0,
				},
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
				// Served by the subscription it joins, which named the identity.
			},
		)?;
		Poll::Ready(Ok(stream))
	}

	pub(in crate::ietf::subscriber) fn poll_join(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			self.step = match std::mem::replace(&mut self.step, JoinStep::Done) {
				JoinStep::Open(mut open) => match self.open(waiter, &mut open) {
					Poll::Ready(Ok(stream)) => JoinStep::Answer(stream),
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						self.step = JoinStep::Open(open);
						return Poll::Pending;
					}
				},
				JoinStep::Answer(mut stream) => {
					if Self::poll_cancelled(&self.progress, waiter).is_ready() {
						self.step = Self::close(stream, Ok(()));
						continue;
					}
					let answer = match stream.writer.poll_flush(waiter) {
						Poll::Ready(Ok(())) => {
							self.this
								.poll_read_fetch_response(&mut stream.reader, &mut self.messages, waiter)
						}
						Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
						Poll::Pending => Poll::Pending,
					};
					match answer {
						Poll::Ready(Ok(_)) => JoinStep::Listen {
							stream,
							finished: false,
						},
						Poll::Ready(Err(err)) => Self::close(stream, Err(err)),
						Poll::Pending => {
							self.step = JoinStep::Answer(stream);
							return Poll::Pending;
						}
					}
				}
				JoinStep::Listen {
					mut stream,
					mut finished,
				} => {
					if !finished {
						match self.messages.poll_end(&mut stream.reader, waiter) {
							Poll::Ready(Ok(())) => finished = true,
							Poll::Ready(Err(err)) => {
								self.step = Self::close(stream, Err(err));
								continue;
							}
							Poll::Pending => {}
						}
					}
					match Self::poll_cancelled(&self.progress, waiter) {
						Poll::Ready(()) => Self::close(stream, Ok(())),
						Poll::Pending => {
							self.step = JoinStep::Listen { stream, finished };
							return Poll::Pending;
						}
					}
				}
				JoinStep::Close(mut close, res) => match close.poll(waiter) {
					Poll::Ready(_) => return Poll::Ready(res),
					Poll::Pending => {
						self.step = JoinStep::Close(close, res);
						return Poll::Pending;
					}
				},
				JoinStep::Done => return Poll::Ready(Ok(())),
			};
		}
	}
}

/// Learns a track nobody subscribes to from TRACK_STATUS, accepting an idle copy that
/// [`Linger`] serves fetches from and subscribes once someone does. `None` once refused or
/// abandoned.
///
/// Fetches go out meanwhile into `group_fetches`, reading their objects only once the
/// status says the timescale. A FETCH_OK carries the same Track Properties, so a refused
/// status still learns the track from one: many relays answer FETCH but not TRACK_STATUS.
/// Only once every fetch ends unanswered does the refusal fail the request.
pub(super) struct TrackStatus {
	pub(in crate::ietf::subscriber) timing: crate::util::Learning<Option<Timescale>>,
	pub(in crate::ietf::subscriber) step: StatusStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
pub(super) enum StatusStep {
	Learn(LearnTrackStatus),
	/// The fetches sent alongside fail with the status: letting them answer first.
	Drain,
}

impl TrackStatus {
	pub(in crate::ietf) fn new(this: &Subscriber, request: track::Request) -> Self {
		let timing = crate::util::Learning::new();
		Self {
			step: StatusStep::Learn(LearnTrackStatus::new(this, request, timing.later())),
			timing,
		}
	}

	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Option<Idle>> {
		loop {
			match &mut self.step {
				StatusStep::Learn(learn) => {
					match ready!(learn.poll(waiter, this, broadcast_path, track_name, group_fetches, gate)) {
						Ok(idle) => {
							self.timing.resolve(Ok(idle.properties.timescale));
							return Poll::Ready(Some(idle));
						}
						Err(err) => {
							self.timing.resolve(Err(err));
							self.step = StatusStep::Drain;
						}
					}
				}
				StatusStep::Drain => {
					ready!(this.poll_drain(group_fetches, waiter));
					return Poll::Ready(None);
				}
			}
		}
	}
}

/// [`TrackStatus`]'s exchange, failing with why the request was refused or abandoned.
pub(super) struct LearnTrackStatus {
	pub(in crate::ietf::subscriber) validity: crate::model::broadcast::RequestValidity,
	/// The object timing the fetches sent alongside read their objects in.
	pub(in crate::ietf::subscriber) timing: Later<Option<Timescale>>,
	/// What the first FETCH_OK the fetches sent alongside get says of the track (its
	/// properties, and draft-23's Largest Object), which a refused status learns it from instead.
	pub(in crate::ietf::subscriber) fetched: crate::util::Learning<ietf::TrackStatusOk>,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	pub(in crate::ietf::subscriber) step: LearnStep,
}

/// The track being learned, until the answer accepts or refuses it.
pub(super) struct Asked {
	pub(in crate::ietf::subscriber) request: track::Request,
	/// Registered before accepting: `accept` releases the request's own fetch gate, and a
	/// cache-miss fetch queued in the gap would be drained as NotFound.
	pub(in crate::ietf::subscriber) dynamic: track::Requests,
}

impl Asked {
	/// Refuse the request with `err`, and fail with it.
	pub(in crate::ietf::subscriber) fn reject(self, err: Error) -> Poll<Result<Idle, Error>> {
		self.request.reject(err.clone());
		Poll::Ready(Err(err))
	}
}
pub(super) enum LearnStep {
	/// Opening the request stream.
	Open {
		asked: Asked,
		open: crate::transport::open::Open,
	},
	/// Waiting for the answer, flushing the TRACK_STATUS meanwhile.
	Response {
		asked: Asked,
		stream: Stream<Transport, Version>,
		demand: track::Demand,
	},
	/// A local terminal ended the wait: closing the request, then failing with it.
	Cancelled(StreamClose, Error),
	/// Checking the answer against what the peer's SETUP negotiated, with the request
	/// stream finished.
	Answered {
		asked: Asked,
		reader: Reader<crate::transport::boxed::RecvStream, Version>,
		/// The peer's answer, its refusal the inner error; the outer one a reply we could not read.
		response: Result<Result<ietf::TrackStatusOk, Error>, Error>,
	},
	/// The status was refused with `err`: waiting for a fetch sent alongside to learn the
	/// track from its FETCH_OK, failing with `err` once none is left to.
	Fetching {
		asked: Asked,
		err: Error,
		fetched: Later<ietf::TrackStatusOk>,
	},
	/// Over: polled no more.
	Done,
}

impl LearnTrackStatus {
	pub(in crate::ietf) fn new(this: &Subscriber, request: track::Request, timing: Later<Option<Timescale>>) -> Self {
		Self {
			validity: this.validity.start(),
			timing,
			fetched: crate::util::Learning::new(),
			messages: super::request_stream::Messages::new(this.session.clone()),
			step: LearnStep::Open {
				asked: Asked {
					dynamic: request.requests(),
					request,
				},
				open: Default::default(),
			},
		}
	}

	pub(in crate::ietf::subscriber) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		gate: &mut crate::auth::Gate,
	) -> Poll<Result<Idle, Error>> {
		loop {
			self.step = match std::mem::replace(&mut self.step, LearnStep::Done) {
				LearnStep::Open { asked, mut open } => {
					let opened = if gate.poll_denied(waiter).is_ready() {
						Err(Error::Stream(crate::StreamError::Unauthorized))
					} else if let Err(err) = self.validity.check(waiter) {
						Err(err)
					} else {
						match Stream::poll_open(&this.session, &mut open, this.version, waiter) {
							Poll::Ready(opened) => opened,
							Poll::Pending => {
								self.step = LearnStep::Open { asked, open };
								return Poll::Pending;
							}
						}
					};
					let mut stream = match opened {
						Ok(stream) => stream.with_stats(this.origin.stats()),
						Err(err) => return asked.reject(err),
					};
					let request_id = this.control.next_request_id();

					// Flushed while waiting for the answer, so the terminals below still end a
					// request the peer's send window holds back.
					let written = stream.writer.buffer_message(
						ietf::TrackStatus::ID,
						&ietf::TrackStatus {
							authorization_token: this.credential().0,
							request_id,
							track_namespace: broadcast_path.clone(),
							track_name: track_name.into(),
							properties_wanted: true,
						},
					);
					if let Err(err) = written {
						return asked.reject(err);
					}
					LearnStep::Response {
						demand: asked.request.demand(),
						asked,
						stream,
					}
				}
				LearnStep::Response {
					asked,
					mut stream,
					mut demand,
				} => {
					let response = match stream.writer.poll_flush(waiter) {
						Poll::Ready(Ok(())) => {
							this.poll_read_track_status_response(&mut stream.reader, &mut self.messages, waiter)
						}
						Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
						Poll::Pending => Poll::Pending,
					};
					// Nobody wanting the track any more ends the wait on a peer that may never
					// answer, and the session ending fails it with the session's reason.
					let res = if let Poll::Ready(Err(err)) = response {
						Some(SetupResponse::Response(Err(err)))
					} else if let Err(err) = self.validity.check(waiter) {
						Some(SetupResponse::Cancelled(err))
					} else if gate.poll_denied(waiter).is_ready() {
						Some(SetupResponse::Cancelled(Error::Stream(
							crate::StreamError::Unauthorized,
						)))
					} else if let Poll::Ready(res) = response {
						Some(SetupResponse::Response(res))
					} else if let Poll::Ready(err) = this.session.poll_closed(waiter) {
						Some(SetupResponse::Cancelled(this.version.transport_error(err)))
					} else {
						// A fetch needs nothing from the status to go out, only to read its objects.
						self.queue_fills(&asked, this, broadcast_path, track_name, group_fetches, waiter);
						let _ = group_fetches.poll(waiter);
						if crate::util::poll_unwanted(&mut demand, waiter).is_pending() {
							self.step = LearnStep::Response { asked, stream, demand };
							return Poll::Pending;
						}
						None
					};
					match res {
						Some(SetupResponse::Response(response)) => {
							let Stream { writer, reader } = stream;
							let _ = writer.closing();
							LearnStep::Answered {
								asked,
								reader,
								response,
							}
						}
						Some(SetupResponse::Cancelled(err)) => {
							asked.request.reject(err.clone());
							stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
							LearnStep::Cancelled(StreamClose::new(stream), err)
						}
						None if asked.request.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) => {
							stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
							stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
							return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
						}
						// Demand returned in the gap.
						None => LearnStep::Response { asked, stream, demand },
					}
				}
				LearnStep::Cancelled(mut close, err) => match close.poll(waiter) {
					Poll::Ready(_) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						self.step = LearnStep::Cancelled(close, err);
						return Poll::Pending;
					}
				},
				LearnStep::Answered {
					asked,
					reader,
					response,
				} => {
					// A track that needs a property we do not understand is not forwarded.
					let flate = match &response {
						Ok(Ok(_)) => match this.peer_setup.poll_get(waiter) {
							Poll::Ready(peer) => peer.flate,
							Poll::Pending => {
								self.step = LearnStep::Answered {
									asked,
									reader,
									response,
								};
								return Poll::Pending;
							}
						},
						_ => false,
					};
					let ok = match response {
						Ok(Ok(ok)) => ok,
						// Only the peer's own refusal can be answered by a FETCH_OK instead.
						Err(err) => {
							tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status failed");
							drop(reader);
							return asked.reject(err);
						}
						Ok(Err(err)) => {
							tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status refused");
							drop(reader);
							self.step = LearnStep::Fetching {
								asked,
								err,
								fetched: self.fetched.later(),
							};
							continue;
						}
					};
					drop(reader);
					// The peer answered: a track it describes with a property we do not
					// understand stays refused, whatever a FETCH_OK might leave out.
					if let Some(err) = refused(&ok.properties, this.version, flate).map(Error::from) {
						tracing::debug!(%err, broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status refused");
						return asked.reject(err);
					}
					tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track status known");
					return Poll::Ready(Ok(Self::accept(this, asked, ok)));
				}
				LearnStep::Fetching { asked, err, fetched } => {
					// A revoked grant or an ended request fails at once, as while the status
					// was pending, and the fetches cancel with it.
					if gate.poll_denied(waiter).is_ready() {
						return asked.reject(Error::Stream(crate::StreamError::Unauthorized));
					}
					if let Err(err) = self.validity.check(waiter) {
						return asked.reject(err);
					}
					self.queue_fills(&asked, this, broadcast_path, track_name, group_fetches, waiter);
					// Drained first: the fetches run here, so one answering as it ends still
					// wins below.
					let drained = this.poll_drain(group_fetches, waiter).is_ready();
					match fetched.poll(waiter) {
						Poll::Ready(Ok(ok)) => {
							// Refused, as above, when it needs a property we do not understand.
							let flate = match this.peer_setup.poll_get(waiter) {
								Poll::Ready(peer) => peer.flate,
								Poll::Pending => {
									self.step = LearnStep::Fetching { asked, err, fetched };
									return Poll::Pending;
								}
							};
							if let Some(err) = refused(&ok.properties, this.version, flate).map(Error::from) {
								return asked.reject(err);
							}
							tracing::debug!(broadcast = %crate::path::Rooted(this.origin.root(), broadcast_path), track = %track_name, "track known from FETCH_OK");
							return Poll::Ready(Ok(Self::accept(this, asked, ok)));
						}
						_ if !drained => {
							self.step = LearnStep::Fetching { asked, err, fetched };
							return Poll::Pending;
						}
						// Every fetch ended without a FETCH_OK, or the session did. The session is
						// read last, so its ending fails it with the session's reason, as while the
						// status was pending, not the refusal.
						_ => match this.session.poll_closed(waiter) {
							Poll::Ready(closed) => return asked.reject(this.version.transport_error(closed)),
							Poll::Pending => return asked.reject(err),
						},
					}
				}
				LearnStep::Done => return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			};
		}
	}

	/// Send a fetch for each fill a reader asks for meanwhile: a fetch needs nothing from the
	/// track's answer to go out, only to read its objects.
	pub(in crate::ietf::subscriber) fn queue_fills(
		&self,
		asked: &Asked,
		this: &Subscriber,
		broadcast_path: &Path,
		track_name: &str,
		group_fetches: &mut TaskSet,
		waiter: &kio::Waiter,
	) {
		while let Poll::Ready(Ok(Some(fill))) = asked.dynamic.poll_requested_fill(waiter) {
			group_fetches.push(ServeFill::new(
				this.clone(),
				broadcast_path.clone(),
				track_name.to_owned(),
				fill,
				self.timing.clone(),
				None,
				Some(self.fetched.clone()),
			));
		}
	}

	/// Accept the idle copy the answer describes.
	pub(in crate::ietf::subscriber) fn accept(this: &Subscriber, asked: Asked, ok: ietf::TrackStatusOk) -> Idle {
		let Asked { request, dynamic } = asked;
		// Nothing feeds this copy live: what it caches is fetched, never the live edge.
		// Idle from the accept, so no reader takes it as live in between.
		let track = request.idle().stage(accepted_info(&ok.properties, this.version));
		// Marked received before any reader sees it, so none resolves an anchor this
		// wire dropped.
		track.received_moq_transport();
		track.anchored();
		track.starts_at_keys();
		if let Some(largest) = ok.largest {
			track.report_object(largest.group, largest.object);
		}
		let track = track.commit();
		Idle {
			demand: track.demand(),
			track,
			dynamic,
			properties: ok.properties,
			finished: false,
		}
	}
}

impl Subscriber {
	/// Receive one subgroup stream into its subscription's track; see [`RecvGroup`].
	#[cfg(test)]
	pub async fn recv_group(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Result<(), Error> {
		let mut recv = RecvGroup::new();
		kio::wait(|waiter| recv.poll(waiter, self, stream)).await
	}

	/// Release clean ends after the driver read the transport's datagram queue empty.
	pub(in crate::ietf) fn datagrams_routed(&self) {
		let _ = self.state.lock().datagram_ends.take();
	}

	/// Route OBJECT_DATAGRAM to the shared subscription's datagram model half.
	///
	/// Return an unknown alias so the driver can try after decoding the answers received with it.
	/// A malformed datagram is still a protocol error.
	pub fn recv_datagram(&self, payload: bytes::Bytes) -> Result<Option<u64>, Error> {
		let (datagram, _) = ietf::ObjectDatagram::decode_slice(&payload, self.version)?;
		if let ietf::DatagramBody::Status(status) = &datagram.body
			&& !super::object::status_defined(*status)
		{
			return Err(Error::Session(SessionError::ProtocolViolation));
		}

		let (mut producer, timing) = {
			let state = self.state.lock();
			let aliases = state.aliases.read();
			let Some(request_id) = aliases.map.get(&datagram.track_alias).and_then(|alias| alias.holder()) else {
				return Ok(Some(datagram.track_alias));
			};
			let Some(track) = state.subscribes.get(&request_id) else {
				return Ok(None);
			};
			match &track.datagram {
				Some(producer) => (producer.clone(), track.timing),
				None => {
					tracing::debug!(
						alias = datagram.track_alias,
						group = datagram.group_id,
						"dropping a datagram on a stream track's subscription"
					);
					return Ok(None);
				}
			}
		};

		// A defined status names no payload, and it does not end the datagram track.
		// PUBLISH_DONE is that end.
		let ietf::DatagramBody::Payload(payload) = datagram.body else {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				"dropping a datagram status"
			);
			return Ok(None);
		};
		let object_id = datagram.object_id.unwrap_or(0);
		if object_id != 0 {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				object_id,
				"dropping a datagram with a nonzero object id"
			);
			return Ok(None);
		}

		let tie = match &datagram.properties {
			Some(raw) => match super::object::read(&bytes::Bytes::copy_from_slice(raw), self.version) {
				Ok(decoded) if decoded.group_fin => return Ok(None),
				Ok(decoded) => decoded.tie.unwrap_or(0),
				Err(err) => {
					tracing::debug!(%err, "dropping a datagram with unreadable object properties");
					return Ok(None);
				}
			},
			None => 0,
		};
		let Ok(timestamp) = object_time(timing, datagram.group_id, 0, tie) else {
			tracing::debug!(
				alias = datagram.track_alias,
				group = datagram.group_id,
				"dropping a datagram whose timestamp is out of range"
			);
			return Ok(None);
		};
		// The Group ID rides beside the datagram, so a relay forwards it unchanged.
		let received = crate::datagram::Datagram::new(timestamp, payload);
		if let Err(err) = producer.write_received(received, Some(datagram.group_id)) {
			tracing::debug!(%err, "dropping a datagram the track refused");
		}
		Ok(None)
	}
}
