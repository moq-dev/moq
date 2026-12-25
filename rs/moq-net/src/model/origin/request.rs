//! Served-route request queues, request/claim handles, lookup tasks, and `Consume`.

use super::*;

/// A served route's request queue: what materializes a requested path on demand.
///
/// Shared by every requester resolving through the owning route and the
/// [`Claim`] draining it, so both sides work under one lock.
#[derive(Default)]
pub(super) struct ServeState {
	// Result channels for pending requests, keyed by absolute path so concurrent
	// `request` calls for the same path coalesce onto one channel.
	pub(super) requests: RequestQueue<Path, kio::Producer<PendingBroadcast>>,

	// Broadcasts the handler has already served, kept weakly so a repeat request for the
	// same path resolves to a shared clone instead of re-invoking the handler (which would
	// open a duplicate upstream subscription). Weak so a served broadcast still closes once
	// its real consumers drop. The cache reclaims closed entries incrementally on insert, so a
	// long-lived origin serving many distinct one-shot paths stays bounded by the live count.
	pub(super) served: WeakCache<Path, broadcast::WeakConsumer>,

	// How many times the route changed identity: a front compares it to the count when
	// it asked to tell a released request from an answered one without taking this lock.
	pub(super) renewals: Arc<AtomicU64>,

	// Set when the announcement is retracted or the origin tears down: new requests
	// fail immediately and the handler observes the end instead of parking forever.
	pub(super) closed: bool,

	// Whether an application handles the requests, which may answer one with a broadcast
	// published on this origin under that broadcast's own identity: such a claim never asks
	// its handler while one of those wins the path. See [`Claim::poll_requested`].
	pub(super) publishing: bool,
}

impl ServeState {
	/// Resolve a pending request: cache an accepted broadcast for repeat
	/// requests, remove the queue entry, and wake the requesters.
	///
	/// Resolved while the queue's lock is held, so this linearizes with the
	/// teardown: either the teardown ran first (the `closed` check returns, its
	/// rejection stands) or this write lands first and the teardown finds the
	/// entry already gone. The queue lock is released before the channel guard
	/// drops, so the requester wakes outside it: an inline executor re-entering
	/// `request` from the wake must not find the non-reentrant lock
	/// still held.
	fn resolve(
		shared: &kio::Shared<Self>,
		path: &Path,
		producer: &kio::Producer<PendingBroadcast>,
		result: Result<broadcast::Consumer, Error>,
	) -> bool {
		let mut state = shared.lock();
		let Some(resolved) = state.answer(path, producer, result) else {
			return false;
		};
		if let Ok(mut pending) = producer.write() {
			pending.resolved.get_or_insert(resolved);
			drop(state);
		}
		true
	}

	/// Take the request off the queue and cache an accepted broadcast, returning what
	/// its requesters resolve with, or `None` once it is no longer ours to answer.
	fn answer(
		&mut self,
		path: &Path,
		producer: &kio::Producer<PendingBroadcast>,
		result: Result<broadcast::Consumer, Error>,
	) -> Option<Result<broadcast::Consumer, Error>> {
		self.take(path, producer)?;
		let state = self;
		let resolved = match result {
			Ok(broadcast) => {
				// If a live broadcast was already served for this path while we were
				// fetching upstream, dedup onto it and drop ours rather than replace
				// a good entry with a duplicate subscription. One its session retired
				// as this minted is closed, so ours takes the slot after all.
				match state
					.served
					.insert(path.clone(), broadcast.weak())
					.map(|weak| weak.consume())
				{
					Some(existing) if !existing.is_closed() => Ok(existing),
					Some(_) => {
						state.served.insert(path.clone(), broadcast.weak());
						Ok(broadcast)
					}
					None => Ok(broadcast),
				}
			}
			Err(err) => Err(err),
		};
		Some(resolved)
	}

	/// Admit an answer only while its request still belongs to this route identity.
	pub(super) fn take(&mut self, path: &Path, producer: &kio::Producer<PendingBroadcast>) -> Option<()> {
		if self.closed {
			return None;
		}
		self.requests.remove_if(path, |p| p.is_clone(producer))?;
		Some(())
	}

	/// Release every request, queued or handed to a handler, and forget the answers served,
	/// because the route now names another identity. Returns the released
	/// requests for the caller to refuse once it holds no lock, since the refusal wakes
	/// their fronts. Those ask again under the new identity; the handler's answer to a
	/// released request is dropped.
	#[must_use = "the released requests must be refused"]
	pub(super) fn renew(&mut self) -> Vec<kio::Producer<PendingBroadcast>> {
		// Counted before any release wakes a front, which reads the count without the lock.
		self.renewals.fetch_add(1, Ordering::Release);
		self.served = WeakCache::default();
		self.requests.drain_all()
	}

	/// Drop the still-pending entry, if it is still ours.
	fn forget(shared: &kio::Shared<Self>, path: &Path, producer: &kio::Producer<PendingBroadcast>) {
		shared.lock().requests.remove_if(path, |p| p.is_clone(producer));
	}
}

/// The viewer of an individual request. A shared, announced claim instead
/// aggregates readers and has no single requester.
pub struct Requester {
	pub(super) identity: Option<Identity>,
	pub(super) root: Path,
	pub(super) scope: OriginScope,
	pub(super) auth: crate::auth::Link,
}

impl Requester {
	/// The identity the viewer pinned, if any.
	pub fn identity(&self) -> Option<&Identity> {
		self.identity.as_ref()
	}

	/// Whether this viewer can currently read an absolute, pre-mount path.
	/// The session checks this independently for the lifetime of the answer.
	pub fn permits(&self, source: &Path) -> bool {
		self.scope.permits(source)
			&& source.strip_prefix(&self.root).is_some_and(|relative| {
				self.auth
					.within_limit(crate::auth::Direction::Publish, relative.as_str())
			})
	}
}

/// A local selection. Clone the same selection for repeated requests and create
/// a fresh one when replacing its contents. Existing reads retain their selection.
/// Overlapping requests for the same path on a session share one selection
/// until the last request ends or the broadcast closes.
#[derive(Clone)]
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session answers are async-only"))]
pub struct Unlisted {
	pub(super) identity: Identity,
	pub(super) source: Path,
	pub(super) broadcast: broadcast::Consumer,
}

impl Unlisted {
	/// Bind a fresh identity to a held broadcast and the absolute path authorizing it.
	pub fn new(source: Path, broadcast: impl Consume<broadcast::Consumer>) -> Self {
		Self {
			identity: Identity::random(),
			source,
			broadcast: broadcast.consume(),
		}
	}

	/// The identity a pinned request must name to read this selection.
	pub fn identity(&self) -> &Identity {
		&self.identity
	}
}

pub(super) type Handler = dyn Fn(Request<UnlistedClaim>) + Send + Sync + RefUnwindSafe;
pub(super) type Reply = Option<Result<Unlisted, Error>>;

/// An individual viewer's claim on a table miss. Only an authorized
/// selection can answer it. Dropping the request refuses it.
pub struct UnlistedClaim {
	pub(super) path: Path,
	pub(super) requester: Arc<Requester>,
	pub(super) producer: kio::Producer<Reply>,
}

/// A pending request for a broadcast to be served on demand.
///
/// For an [unlisted claim](Consumer::with_unlisted), inspect the requester
/// and answer with `serve_unlisted` or `reject` on `Request<UnlistedClaim>`.
///
/// For a listed claim, yielded by [`Claim::poll_requested`]. The requester is awaiting inside
/// [`Consumer::request`]. Answer it one of three ways: [`serve`](Self::serve) a
/// broadcast already held, under the prefix route's identity; create the path's own
/// exact route with [`route`](Self::route), a stream of its own; or
/// [`reject`](Self::reject) it with an error. Dropping it rejects it.
///
/// Serve a held broadcast without announcing an exact route:
///
/// ```
/// fn answer(request: moq_net::origin::Request, broadcast: moq_net::broadcast::Consumer) {
///     request.serve(broadcast);
/// }
/// ```
pub struct Request<C = ListedClaim>(pub(super) C);

/// A listed claim shared by all readers waiting on the same path.
pub struct ListedClaim {
	// Absolute path that was requested.
	pub(super) path: Path,

	// Result channel back to the awaiting requester(s). Writing `resolved` and dropping
	// this wakes them with the outcome.
	pub(super) producer: kio::Producer<PendingBroadcast>,

	// The queue this request came from, so `serve` can cache the served
	// broadcast for repeat requests.
	pub(super) home: kio::Shared<ServeState>,

	// Applications can create routes in this origin; a session-forwarded request
	// can only serve its peer's already-routed broadcast.
	pub(super) publisher: Option<Arc<Producer>>,
}

impl Request<UnlistedClaim> {
	/// The absolute path that was requested.
	pub fn path(&self) -> &Path {
		&self.0.path
	}

	/// The viewer whose grant will govern this selection.
	pub fn requester(&self) -> &Requester {
		&self.0.requester
	}

	/// Serve an unlisted selection under its source grant.
	pub fn serve_unlisted(self, selection: Unlisted) {
		if self.requester().identity().is_some_and(|id| id != selection.identity()) {
			self.reject(Error::Stream(crate::StreamError::Unroutable));
		} else {
			self.answer(Ok(selection));
		}
	}

	/// Refuse this viewer's request.
	pub fn reject(self, err: Error) {
		self.answer(Err(err));
	}

	fn answer(self, answer: Result<Unlisted, Error>) {
		if let Ok(mut pending) = self.0.producer.write() {
			*pending = Some(answer);
		}
	}

	/// Ready once the viewer no longer waits for the answer.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0.producer.poll_wanted_changed(waiter, true).map(|_| ())
	}
}

impl Request {
	/// The absolute path that was requested.
	pub fn path(&self) -> &Path {
		&self.0.path
	}

	/// Answer with the path's own exact route, owning a new broadcast.
	///
	/// The route mints its own identity unless `options` names one, as [`Producer::route`]
	/// does: the job is its own stream, so a job that ends and restarts beneath the same
	/// prefix is a new stream at its path, and the prefix route keeps its identity and
	/// keeps answering later requests. A reader that resolved the path through the prefix
	/// route moves to the job's identity as a new stream: a follower is handed the job's
	/// broadcast, and a request pinned to the prefix route's identity is refused. Created
	/// visible, the route announces now and releases the requesters waiting on its path,
	/// which resolve it afresh. Created [`RouteOptions::hidden`], they wait until
	/// [`Route::announce`], so the job can fill its catalog first; dropping the route
	/// before then refuses them.
	///
	/// At the prefix route's own path, the job may cost no more than the prefix route: both
	/// rank in one tier, where cost comes first, so a pricier job would lose its path to the
	/// prefix route, which would ask for another job. Neither may be re-priced past the other
	/// while both are visible.
	///
	/// Fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable) on a request a session forwarded, which can only
	/// [`serve`](Self::serve) its peer's broadcast, when `options` price the job above its
	/// prefix route at that route's own path, refusing the requesters, and, announcing
	/// nothing, once the request was released or its prefix route retracted. Otherwise it
	/// fails as [`Producer::route`] does.
	pub fn route(self, options: RouteOptions) -> Result<Route, Error> {
		let claim = self.0;
		let publisher = claim
			.publisher
			.clone()
			.ok_or(Error::Stream(crate::StreamError::Unroutable))?;
		let path = claim.path.clone();
		publisher.exact(path, options, Some(claim))
	}

	/// Serve a held broadcast under this prefix route without announcing an exact route.
	///
	/// The answer belongs to the prefix route's identity at this path: every answer for
	/// that path must continue the same key space and bytes. Start a new prefix
	/// route to serve different content there. For a job that may restart independently,
	/// use [`Self::route`], whose route carries its own identity.
	pub fn serve(self, broadcast: impl Consume<broadcast::Consumer>) {
		let claim = self.0;
		let _ = ServeState::resolve(&claim.home, &claim.path, &claim.producer, Ok(broadcast.consume()));
	}

	/// Reject the request, resolving every awaiting requester with `err`.
	pub fn reject(self, err: Error) {
		let claim = self.0;
		let _ = ServeState::resolve(&claim.home, &claim.path, &claim.producer, Err(err));
	}

	/// Ready once no requester waits on the answer any more: each left, or the relay
	/// moved it to another route. Final: a later requester gets a new request.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		// A front adds a requester only through `kio::Producer::join`, which never takes
		// the count from zero, so once unwanted it stays so.
		self.0.producer.poll_wanted_changed(waiter, true).map(|_| ())
	}
}

impl Drop for ListedClaim {
	fn drop(&mut self) {
		// Handed off but neither accepted nor rejected: drop the still-pending entry so its
		// producer clone (plus this one) closes the channel, resolving coalesced requesters to
		// `Unroutable` rather than hanging.
		//
		// The identity guard matters: `serve`/`reject` already removed our entry and released
		// the lock before we run, so a concurrent request for the same path may have registered
		// a *new* one here. Removing unconditionally would clobber it, stranding its requesters.
		ServeState::forget(&self.home, &self.path, &self.producer);
	}
}

/// The immediate table lookup serving a peer without initiating application discovery.
// private: capability gap
pub(crate) struct Lookup {
	inner: RequestState,
	// The path the requester asked for, relative to its cursor's root. Stamped on the
	// resolved broadcast (see [`broadcast::Info::path`]) because a handler is free to
	// serve a broadcast created somewhere else entirely, or at no path at all.
	path: Path,
	// Who the resolved broadcast's reads are attributed to. A request counts only once it
	// resolves: a scope opens a stats row, and a refusal must leave none.
	egress: Egress,
	// The identity the requester named, if any: the front may resolve on another one
	// when the route changes while the request is in flight.
	identity: Option<Identity>,
}

/// The egress a request is attributed to once it is served: the requester's stats session,
/// and the absolute path it named.
#[derive(Default)]
pub(super) struct Egress {
	pub(super) session: stats::Session,
	pub(super) named: Path,
}

impl Egress {
	/// Open the scope, creating the path's stats row.
	pub(super) fn open(&self) -> stats::Scope {
		self.session.egress(&self.named)
	}
}

enum RequestState {
	// Unroutable at request time: resolves immediately with this error. Baked in so
	// `request` itself stays infallible.
	Failed(Error),
	// The selected claim refused at request time: resolves immediately with
	// [`StreamError::Unroutable`], final as a front's refusal is.
	Refused,
	// Joined a front: resolves with the front's broadcast once its verdict is in, held
	// from the moment of joining so the front cannot retire under the requester.
	Pending {
		front: kio::Consumer<PendingFront>,
		broadcast: broadcast::Consumer,
	},
}

impl Lookup {
	pub(super) fn failed(error: Error) -> Self {
		Self::new(RequestState::Failed(error))
	}

	pub(super) fn refused() -> Self {
		Self::new(RequestState::Refused)
	}

	pub(super) fn queued(front: kio::Consumer<PendingFront>, broadcast: broadcast::Consumer) -> Self {
		Self::new(RequestState::Pending { front, broadcast })
	}

	fn new(inner: RequestState) -> Self {
		Self {
			inner,
			path: Path::default(),
			egress: Egress::default(),
			identity: None,
		}
	}

	/// Refuse a resolution on any identity but `identity`.
	pub(super) fn with_identity(mut self, identity: Option<Identity>) -> Self {
		self.identity = identity;
		self
	}

	pub(super) fn with_path(mut self, path: Path) -> Self {
		self.path = path;
		self
	}

	/// What the resolved broadcast's reads are attributed to.
	pub(super) fn with_egress(mut self, egress: Egress) -> Self {
		self.egress = egress;
		self
	}

	/// Stamp a resolved broadcast with the path this cursor asked for, its egress scope,
	/// and the identity of the route it resolved through.
	fn hand_out(&self, broadcast: broadcast::Consumer, incarnation: Incarnation) -> broadcast::Consumer {
		broadcast
			.with_path(self.path.clone())
			.with_incarnation(incarnation, self.egress.open())
	}

	/// Poll for the requested broadcast without blocking.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<broadcast::Consumer, Error>> {
		match &self.inner {
			RequestState::Failed(error) => Poll::Ready(Err(error.clone())),
			RequestState::Refused => Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable))),
			RequestState::Pending { front, broadcast } => Poll::Ready(
				match ready!(front.poll(waiter, |state| match &**state {
					PendingFront::Selected(_) => Poll::Pending,
					PendingFront::Serving(token) | PendingFront::Detached(token) => Poll::Ready(Ok(token.clone())),
					PendingFront::Failed { error, .. } => Poll::Ready(Err(error.clone())),
				})) {
					// Another identity than the one named: never hand it out.
					Ok(Ok(incarnation)) if self.identity.as_ref().is_some_and(|named| *named != incarnation.0) => {
						Err(Error::Stream(crate::StreamError::Unroutable))
					}
					Ok(Ok(incarnation)) => Ok(self.hand_out(broadcast.clone(), incarnation)),
					Ok(Err(err)) => Err(err),
					// The front's driver went away without a verdict: nobody could route it.
					Err(_closed) => Err(Error::Stream(crate::StreamError::Unroutable)),
				},
			),
		}
	}
}

impl kio::Task for Lookup {
	type Output = Result<broadcast::Consumer, Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// An owned broadcast resolution, driven by polling or awaiting it.
pub struct Requesting {
	pub(super) consumer: Consumer,
	pub(super) path: Path,
	// Asks sessions to discover the path for as long as this waits on it.
	pub(super) interest: Option<Interest>,
	// The covering routes, watched since the generation the last ask saw.
	pub(super) watch: Option<(Watch, u64)>,
	// The ask in flight, dropped once it fails `Unroutable` until the routes move.
	pub(super) request: Option<Lookup>,
	// The identity every ask is pinned to, if any.
	pub(super) identity: Option<Identity>,
	// A finite request owns discovery and can conclude absence once its initial set lands.
	pub(super) discovery: Option<Follow>,
	pub(super) routed: bool,
}

impl Requesting {
	/// A lookup is awaiting an answer, as opposed to watching for a route to appear.
	pub(in crate::model) fn awaiting_answer(&self) -> bool {
		self.request.is_some()
	}

	/// Poll for the requested identity, retrying only after its covering routes change.
	pub fn poll_ok(&mut self, waiter: &kio::Waiter) -> Poll<Result<broadcast::Consumer, Error>> {
		loop {
			if let Some(discovery) = &mut self.discovery {
				// Sync is an event, not a deadline: sessions hold it from the moment the
				// interest is created until the initial announcement set is delivered. Read it
				// before draining the routes, so a session delivering its set and syncing
				// between the two reads never leaves that set unseen.
				let synced = discovery.poll_synced(waiter).is_ready();
				loop {
					match discovery.poll_next(waiter) {
						Poll::Ready(Some(RouteEvent {
							kind: RouteKind::End | RouteKind::Offline,
							..
						})) => self.routed = false,
						Poll::Ready(Some(RouteEvent {
							kind: RouteKind::Start | RouteKind::Restart | RouteKind::Update,
							..
						})) => self.routed = true,
						Poll::Ready(None) => return Poll::Ready(Err(Error::Closed)),
						Poll::Pending => break,
					}
				}
				// The winner says nothing of a pinned identity, which follows its own routes: a pinned
				// request concludes only from a lookup the routes have not moved since.
				let absent = self.identity.is_none() && !self.routed;
				if self.request.is_none()
					&& synced && (absent || self.watch.as_ref().is_some_and(|(watch, seen)| watch.seen() == *seen))
				{
					return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
				}
			}

			match (&self.watch, &self.request) {
				(_, Some(request)) => match ready!(request.poll_ok(waiter)) {
					Ok(broadcast) => return Poll::Ready(Ok(broadcast)),
					Err(Error::Stream(crate::StreamError::Unroutable)) => {
						// The front already distinguishes a selected handler's refusal
						// from route churn; retain that verdict rather than infer it from
						// unrelated changes a prepared answer makes to the table.
						let refused = match &request.inner {
							RequestState::Pending { front, .. } => {
								matches!(*front.read(), PendingFront::Failed { refused: true, .. })
							}
							RequestState::Refused => true,
							RequestState::Failed(_) => false,
						};
						if refused {
							return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
						}
						self.request = None;
					}
					Err(err) => return Poll::Ready(Err(err)),
				},
				(Some((watch, seen)), None) => {
					ready!(watch.poll_changed(waiter, *seen));
					self.watch = None;
				}
				(None, None) => {
					// Ask only once every session feeding the path has delivered its initial set,
					// so the lookup ranks the routes its peers announced alongside this origin's
					// own: a costly or full local claim must not answer, or refuse, for a path a
					// cheaper peer route is about to cover.
					if let (None, Some(discovery)) = (&self.identity, &self.discovery) {
						ready!(discovery.poll_sources_synced(waiter));
					}
					// `Unroutable` is a verdict of the routes covering the path as they
					// stood when the request was made. Re-asking the same routes would
					// spin, so watch them before asking and wait for them to move (a
					// route arriving or retracting, an identical standby swapping in, a
					// local broadcast announcing at the path), then try again. A change
					// between the ask and the wait bumps the watch first, so that retry
					// is immediate; the teardown pokes every watch, so a closed origin
					// is observed on the next pass.
					let mut table = self.consumer.shared.lock();
					if table.closed {
						return Poll::Ready(Err(Error::Closed));
					}
					let named = match self.consumer.root.join(&self.path) {
						Ok(named) => named,
						Err(err) => return Poll::Ready(Err(err.into())),
					};
					let Some(resolved) = self.consumer.scope.resolve(&named) else {
						return Poll::Ready(Err(BoundsExceeded.into()));
					};
					let watch = table.watch(&self.consumer.shared, &resolved);
					let seen = watch.seen();
					if self.interest.is_none() && self.discovery.is_none() && self.consumer.interested {
						let resolved = resolved.clone();
						self.interest = Some(Interest::new(&mut table, &self.consumer.shared, resolved));
					}
					drop(table);
					self.watch = Some((watch, seen));
					self.request = Some(
						self.consumer
							.lookup_inner(self.path.clone(), self.identity.as_ref(), false)
							.into_inner(),
					);
				}
			}
		}
	}
}

impl kio::Task for Requesting {
	type Output = Result<broadcast::Consumer, Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// Waits for an identity to stop serving a path, watching the routes covering it. Unlike
/// the broadcast a request resolved, which also closes once its last holder lets it go, this
/// ends only when the routes move to another identity or away. Created by [`Consumer::moved`].
pub(in crate::model) struct Moved {
	pub(super) consumer: Consumer,
	pub(super) path: Path,
	pub(super) identity: Identity,
	pub(super) pinned: bool,
	// The covering routes, watched since the generation the last check saw.
	pub(super) watch: Option<(Watch, u64)>,
}

impl Moved {
	/// Ready once `identity` no longer serves the path, or the origin closed.
	pub(in crate::model) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if let Some((watch, seen)) = &self.watch {
				ready!(watch.poll_changed(waiter, *seen));
			}
			let named = match self.consumer.root.join(&self.path) {
				Ok(named) if self.consumer.scope.permits(&named) => named,
				_ => return Poll::Ready(()),
			};
			let Some(absolute) = self.consumer.scope.resolve(&named) else {
				return Poll::Ready(());
			};
			let mut state = self.consumer.shared.lock();
			if state.closed {
				return Poll::Ready(());
			}
			// Read the generation under the lock that decides, so a change after it bumps
			// the watch and the next pass checks again. Filling an empty slot drops no watch,
			// whose drop takes this lock.
			match &mut self.watch {
				Some((watch, seen)) => *seen = watch.seen(),
				None => {
					let watch = state.watch(&self.consumer.shared, &absolute);
					let seen = watch.seen();
					self.watch = Some((watch, seen));
				}
			}
			let horizon = self.consumer.horizon.effective(&state.routes, &absolute);
			let serves = state.still_serves(&absolute, horizon, &self.identity, self.pinned);
			drop(state);
			if !serves {
				return Poll::Ready(());
			}
		}
	}
}

/// Derive a read view from a handle.
///
/// Lets APIs accept either a producer or a consumer (e.g.
/// `Client::with_publisher`). The blanket `&T` impl means you can
/// pass by value (`foo(x)`) to hand off ownership, or by reference (`foo(&x)`)
/// to keep it, without spelling out `.consume()`.
pub trait Consume<T> {
	/// Derive a read view (a consumer) from this handle.
	fn consume(&self) -> T;
}

impl<T, U: Consume<T>> Consume<T> for &U {
	fn consume(&self) -> T {
		(**self).consume()
	}
}

impl Consume<Consumer> for Producer {
	fn consume(&self) -> Consumer {
		// Mirrors the inherent `Producer::consume`; inlined to avoid the
		// inherent-vs-trait `consume` ambiguity. Untagged: egress is tagged
		// separately from ingress.
		Consumer::from_producer(self, stats::Session::default())
	}
}

impl Consume<Consumer> for Consumer {
	fn consume(&self) -> Consumer {
		self.clone()
	}
}

impl Consume<broadcast::Consumer> for broadcast::Producer {
	fn consume(&self) -> broadcast::Consumer {
		// The inherent `consume` shadows this trait method, so this delegates.
		self.consume()
	}
}

impl Consume<broadcast::Consumer> for broadcast::Consumer {
	fn consume(&self) -> broadcast::Consumer {
		self.clone()
	}
}

impl Consume<track::Consumer> for track::Producer {
	fn consume(&self) -> track::Consumer {
		self.consume()
	}
}

impl Consume<track::Consumer> for track::Consumer {
	fn consume(&self) -> track::Consumer {
		self.clone()
	}
}
