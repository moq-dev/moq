//! Origin producer handle and public route-event types.

use super::*;

/// What a [`Routes`] yields: how the route covering a prefix changed, and that route.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RouteEvent {
	/// How the route changed.
	pub kind: RouteKind,
	/// The route; for [`RouteKind::End`], its last advertised route.
	pub announce: Announce,
}

/// How the route covering a prefix changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteKind {
	/// A route now covers the prefix; the cursor had none there.
	Start,
	/// The route covering the prefix changed hops, cost, epoch or
	/// [availability](RouteInfo::available), with the same identity; it is delivered in
	/// place.
	Update,
	/// The origin withdrew the route, as far as this origin knows, and no other covers
	/// the prefix.
	End,
	/// This origin let go of the route, and no other covers the prefix: the session it
	/// arrived on closed, or the route layer lost every path to it. Its origin may still
	/// serve it; only an [`End`](Self::End) says it stopped.
	Offline,
	/// Another [`Identity`] now serves the prefix: another stream, such as a publisher
	/// that restarted, a redundant ingest switching, or a pool failing over.
	///
	/// Whatever was resolved under the prefix before is the old stream: drop it and
	/// request afresh to follow the new one. Subscriptions already open stay on the old
	/// one until dropped or its route goes.
	Restart,
}

/// A route over a prefix, as an announcement listing or a [`Routes`] stream reports it.
///
/// An announcement is always a prefix, never a broadcast: it advertises that
/// [`prefix`](Self::prefix) and every path beneath it are servable. A broadcast
/// announces its own path, so the prefix usually names one, but resolve it with
/// [`Consumer::request`]; the application decides which paths name
/// broadcasts, and filters them locally when it wants a subset.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Announce {
	/// The prefix the route covers, relative to the consuming cursor's root.
	pub prefix: Path,
	/// The route serving the prefix. On a retraction this carries its last
	/// advertised metadata.
	pub route: RouteInfo,
}

/// Publishes broadcasts and announces routes into an origin.
#[derive(Clone)]
pub struct Producer {
	// Identity for this origin. Appended to route hops when re-announcing so
	// downstream relays can detect loops and prefer the shortest path.
	pub(super) node: NonZeroU64,
	pub(super) max_hops: NonZeroUsize,

	// The absolute patterns this handle may publish under.
	pub(super) scope: OriginScope,

	// The prefix that is automatically stripped from all paths.
	pub(super) root: Path,

	// The origin's shared state: the route table, announce cursors, and the
	// remotely-served fronts. Shared with every derived consumer.
	pub(super) shared: kio::Shared<SendCell<OriginState>>,

	// The cache pool inherited by broadcasts created under this origin (sessions
	// mint their remote broadcasts with it). Unbounded by default.
	pub(super) pool: cache::Pool,

	// Max age ceiling inherited by broadcasts created under this origin (see
	// [`Config::cache_duration`]). No ceiling by default.
	pub(super) cache_duration: Option<Duration>,

	// Ingress stats context. Broadcasts created through this producer are attributed
	// to it (writes counted on the subscriber/ingress side). Empty (no-op) unless a
	// session tagged this handle via [`Self::with_stats`].
	stats: stats::Session,

	// The link routes announced through this handle arrive on (see
	// [`Self::with_link`]).
	pub(super) link: Link,

	// Counts the snapshots a session's requests through this handle have yet to land.
	landing: Landing,

	// The rank of that link; see [`Self::with_priority`].
	priority: Priority,

	// Whether this origin forwards; see [`Config::proxy`].
	pub(super) proxy: bool,

	// Submission handle to the origin's [`Driver`]: source watchers, fronts, and
	// serve tasks queued here run when the driver is polled. Closed once the
	// driver drops, which is what makes later mutations fail with `Closed`.
	pub(super) tasks: Tasks,

	// The clock advanced by the origin driver.
	pub(super) timers: Deadlines,

	// What the frames written through this handle may allocate up front, shared by every
	// broadcast it creates.
	frames: crate::model::frame::Budget,

	// What the live edges of the tracks written through this handle may hold, shared by
	// every broadcast it creates.
	edges: crate::model::cache::Edges,
}

impl Producer {
	/// Resolve one reader on the same table the session populates, as [`Consumer::lookup`] does
	/// for a viewer on a serving session: through a split horizon excluding a peer no route
	/// passes through.
	#[cfg(feature = "_fuzz")]
	pub(crate) fn reader_identity(&self, path: &Path) -> Identity {
		let state = self.shared.lock();
		let viewer = Horizon {
			exclude: Some(Hop::from(NonZeroU64::new(0x7e57_0001).expect("non-zero"))),
			..Horizon::default()
		};
		let horizon = viewer.effective(&state.routes, path);
		(state.best_route(path, horizon, &HashSet::new(), |_| true))
			.expect("the stacked path is served")
			.identity
			.clone()
	}

	/// Build a producer from a [`Config`] (identity + cache pool) with no scoped
	/// prefix and no pre-existing broadcasts, paired with the [`Driver`] that runs
	/// the origin's lifecycle work.
	///
	/// Poll the driver with caller-supplied time for the origin to make progress.
	/// `moq_tokio::origin::spawn` wraps this for tokio callers.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub fn new(config: Config) -> (Self, Driver) {
		let (tasks, set) = TaskSet::new();
		let scope = OriginScope::default();
		let timers = Deadlines::new(Instant::ZERO);
		let shared = kio::Shared::new(SendCell::new(OriginState::new(config.update_hold, config.standby)));
		let pool = config.pool.clone();
		let producer = Self {
			node: config.node.unwrap_or_else(|| crate::NodeId::random().into()),
			max_hops: config.max_hops.min(MAX_HOP_LIMIT),
			scope: scope.clone(),
			root: Path::default(),
			shared: shared.clone(),
			pool: config.pool,
			cache_duration: config.cache_duration,
			stats: stats::Session::default(),
			link: Link::Local,
			landing: Landing::default(),
			priority: Priority::default(),
			proxy: config.proxy,
			tasks,
			timers: timers.clone(),
			frames: Default::default(),
			edges: Default::default(),
		};
		let driver = Driver {
			state: DriverState {
				set,
				shared,
				done: false,
			},
			timers,
			pool,
		};
		(producer, driver)
	}

	/// Bound what the newest groups of every track published through this handle, and any handle
	/// derived from it, hold in all, as `session::Limits::live_edges` bounds a session's. `None`
	/// leaves them unbounded.
	///
	/// The cache never evicts a live track's newest group, so give each untrusted in-process
	/// publisher (such as a gateway's client) a handle of its own from this. Past the limit the
	/// publisher sheds its own cached frames in the order a session does, giving up tracks nobody reads
	/// before what readers took of another, such as its catalog. It keeps the frame being written,
	/// never touches another handle's, and can keep publishing. A frame still streaming in when
	/// its group is shed loses that group, whose writer then fails.
	///
	/// Each call starts a fresh budget, replacing any this handle had, and also gives the handle
	/// its own allowance for allocating frames in flight up front. A broadcast keeps the budget of
	/// the handle its route was opened on. A session sets its own budget on the handle it is given.
	pub fn with_live_edges(mut self, live_edges: Option<u64>) -> Self {
		self.frames = Default::default();
		self.edges = crate::model::cache::Edges::new(live_edges);
		self
	}

	/// Count the snapshots this handle (and any handle derived from it) takes on `landing`,
	/// so its session can tell once its peer's initial announcements are all in.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_landing(mut self, landing: Landing) -> Self {
		self.landing = landing;
		self
	}

	/// Keep the session from reading as holding its peer's initial announcements until the guard
	/// drops, for what it has yet to hear besides an answer to a request.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn owe(&self) -> Owed {
		self.landing.owe()
	}

	/// The session's peer is leaving or the session failed, so the session never again reads as
	/// holding its initial announcements, whatever is released.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn unsync(&self) {
		self.landing.add();
	}

	/// The ingress context set by [`Self::with_stats`], for registering a gateway's wire counters.
	pub fn stats(&self) -> &stats::Session {
		&self.stats
	}

	/// Attach an ingress stats context: broadcasts created through this handle (and
	/// any handle derived from it) are attributed to `session` on the subscriber
	/// (ingress) side. Pass [`stats::Session::default`] to opt out.
	pub fn with_stats(mut self, session: stats::Session) -> Self {
		self.stats = session;
		self
	}

	/// Set the link this handle (and any handle derived from it) is given to.
	///
	/// Hand a session with another relay a [`Link::Peer`] handle, so this origin can
	/// tell what entered here from what a peer forwarded. Hand a [`Link::Upstream`]
	/// handle to a session with a peer that should reach everything here without this
	/// relay carrying its traffic to other upstreams, such as an edge's link to a core
	/// or a drone's link to its CDN: a [`Consumer`] taken from it hides every route an
	/// upstream handle announced.
	///
	/// A client publishing from a non-[`Link::Local`] handle leaves a broadcast outside
	/// its grant off the session instead of closing it.
	pub fn with_link(mut self, link: Link) -> Self {
		self.link = link;
		self
	}

	/// Rank the link this handle (and any handle derived from it) is given to:
	/// higher wins, and every handle starts at the neutral [`Priority::default`].
	///
	/// Applies to the routes a session lands from its peer through this handle, not to
	/// a route created here. Only an identity's newest epoch is
	/// eligible, but among eligible routes priority decides before cost, so links to different
	/// operators rank by this instead of comparing their metrics. Hand each CDN's
	/// session its own rank to use the primary while it has a route and fail over to
	/// the next.
	///
	/// A moq-lite-07 route ranks by the lowest priority of any link on its path, so
	/// two relays never prefer each other's paths forever. A link promoted above the
	/// links before it gains nothing there: demote the fallbacks instead.
	///
	/// While meshes mix versions, a [`Link::Peer`] or [`Link::Upstream`] session that
	/// negotiates a version before moq-lite-07 ranks one step lower (a positive
	/// priority counts as 0), so a pure moq-lite-07 path at the same priority wins.
	pub fn with_priority(mut self, priority: Priority) -> Self {
		self.priority = priority;
		self
	}

	/// Whether this origin forwards what it learns; see [`Config::proxy`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn proxy(&self) -> bool {
		self.proxy
	}

	/// The rank of the link this handle is given to; see [`Self::with_priority`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn priority(&self) -> Priority {
		self.priority
	}

	/// The link this handle's routes arrive on; see [`Self::with_link`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn link(&self) -> Link {
		self.link
	}

	/// Whether the prefixes it may reach alone confine this handle.
	#[cfg(feature = "async")]
	pub(crate) fn plain(&self) -> bool {
		self.scope.plain()
	}

	/// `attach`, taking from the peer what this handle could publish, but for the prefixes a grant
	/// says. `None` for a handle limited to exact paths, as for [`Consumer::attach`].
	#[cfg(feature = "async")]
	pub(crate) fn attach(&self, attach: kixel_net::link::Attach) -> Option<kixel_net::link::Attach> {
		if !self.scope.exact.is_whole() {
			return None;
		}
		let scope = self.scope.clone();
		Some(attach.with_takes(move |path| publish_path(path).is_ok() && scope.publishes(path)))
	}

	/// Whether `consumer` reads the origin this handle writes to.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn feeds(&self, consumer: &Consumer) -> bool {
		self.shared.is_clone(&consumer.shared)
	}

	/// The route layer node every lite-07 session on this origin shares; see
	/// [`Consumer::route_node`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn route_node(&self) -> crate::route::Node {
		self.consume().route_node()
	}

	/// This origin's construction config, less its Node ID: an origin built from it is a
	/// new node.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub fn config(&self) -> Config {
		let shared = self.shared.lock();
		Config {
			node: None,
			max_hops: self.max_hops,
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			proxy: self.proxy,
			update_hold: shared.update_hold,
			standby: shared.standby,
		}
	}

	/// Extract this origin's cache, budget, and stats settings for direct single-session
	/// broadcast consumption without pinning the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn direct_params(&self) -> DirectParams {
		DirectParams {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			frames: self.frames.clone(),
			// As `create_source` does, so a peer's or upstream's broadcast is cached as one.
			edges: self.edges.clone().with_link(self.link),
			stats: self.stats.clone(),
		}
	}

	/// Returns this origin's Node ID, random for each run.
	pub fn node(&self) -> crate::NodeId {
		self.node.into()
	}

	/// Whether `id`, as a peer declared it, names this origin: its node id, which is also
	/// the relay its moq-lite-07 Node ID names.
	pub fn is_own(&self, id: crate::NodeId) -> bool {
		id == self.node()
	}

	// Sessions enforce the policy configured once on the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn max_hops(&self) -> NonZeroUsize {
		self.max_hops
	}

	/// A handle on this origin that reaches nothing: it may publish nowhere, and its
	/// [`allowed`](Self::allowed) is empty.
	///
	/// A `link::Service` with no other handle still says which node this end is and how its
	/// [priority](Self::with_priority) ranks the link, which whatever else the link carries is
	/// routed by.
	pub fn empty(&self) -> Self {
		Self {
			scope: OriginScope::empty(),
			..self.clone()
		}
	}

	/// A producer on an origin of its own that may publish nowhere and advertises no subscribe
	/// interest (its `allowed()` is empty, so the subscriber issues no ANNOUNCE_PLEASE). Used to
	/// fill an unset session half so both the publisher and subscriber loops still run.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn detached() -> Self {
		// No allowed prefixes means no broadcast is ever created, so nothing will
		// ever be queued on the detached submission handle.
		let (tasks, _) = TaskSet::new();
		Self {
			node: crate::NodeId::random().into(),
			scope: OriginScope::empty(),
			max_hops: MAX_HOP_LIMIT,
			root: Path::default(),
			shared: kio::Shared::new(SendCell::new(OriginState::new(DEFAULT_UPDATE_HOLD, false))),
			// Direct session reads still cache groups, even with discovery disabled.
			pool: Config::default().pool,
			cache_duration: None,
			stats: stats::Session::default(),
			link: Link::Local,
			landing: Landing::default(),
			priority: Priority::default(),
			proxy: false,
			tasks,
			timers: Deadlines::new(Instant::ZERO),
			frames: Default::default(),
			edges: Default::default(),
		}
	}

	/// Create a route at exactly `path`, owning a new broadcast to fill.
	///
	/// This is how local content enters an origin. Fill the broadcast through
	/// [`Route::broadcast`]. The route serves a fresh random identity, minted here and
	/// kept for its lifetime, across [`Route::withdraw`] and [`Route::announce`], since
	/// its keys continue: a new route is a new stream that never splices into an
	/// old one. A publisher that continues one key space across restarts may name
	/// a stable identity instead ([`RouteOptions::with_identity`]).
	///
	/// Announced at once unless created [`RouteOptions::hidden`]. A hidden route exists
	/// for nobody until [`Route::announce`]: until then no announce cursor lists it and
	/// a request for its path fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable), for a consumer of this
	/// origin exactly as for a peer. Create it hidden when the tracks a subscriber needs
	/// first, such as a catalog, are not there yet. To serve paths on demand without
	/// publishing each one, use [`Self::claim`].
	///
	/// Announcing is visible to local consumers before it returns; only lifecycle work
	/// (track serving, teardown) waits for the [`Driver`] to be polled. Register a
	/// [`broadcast::Producer::requests`] handler before announcing, so the first
	/// consumer finds the tracks it serves.
	///
	/// Dropping the last clone of the route retracts it, as does closing its broadcast.
	///
	/// Fails with `Error::Stream(StreamError::Unauthorized)` if `path` is outside the prefixes this
	/// producer may publish under (after [`scope`](Self::scope)), not one of its exact paths
	/// (after [`scope_exact`](Self::scope_exact)), or beneath a [`mount`](Self::mount),
	/// [`Error::BoundsExceeded`] if the full rooted path exceeds
	/// [`Path::MAX_PARTS`] or [`Path::MAX_BYTES`], [`path::Error::Wildcard`] if it holds a `*`,
	/// [`path::Error::Navigation`] for a literal `.` or `..`, [`path::Error::ControlChar`] for a
	/// control character, or [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	pub fn route(&self, path: impl TryInto<Path, Error: Into<Error>>, options: RouteOptions) -> Result<Route, Error> {
		let full = self.root.join(&path::convert(path)?)?;
		self.exact(full, options, None)
	}

	/// Whether this handle could publish a route at the absolute `full` prefix: the name
	/// is one a broadcast may have, its scope overlaps the subtree (as a forwarded claim is admitted, a covering prefix
	/// serving the permitted descendants), and no mount or excluded subtree covers it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn publishable(&self, full: &Path) -> bool {
		publish_path(full).is_ok() && self.scope.allowed.overlaps(full.as_str()) && self.scope.publishes(full)
	}

	/// How many places [`Self::forward`] files a route at `prefix` at: none it would refuse.
	#[cfg(feature = "async")]
	pub(crate) fn places(&self, prefix: &Path) -> usize {
		Announcing::new(self, prefix, false).map_or(0, |announcing| announcing.prefixes.len())
	}

	/// An exact route at the absolute `full` path, answering `request` on its first
	/// announce when it is a job's.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn exact(
		&self,
		full: Path,
		options: RouteOptions,
		request: Option<ListedClaim>,
	) -> Result<Route, Error> {
		publish_path(&full)?;
		if !self.scope.permits(&full) || !self.scope.publishes(&full) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		// Resolve the ingress counters once, keyed by the absolute broadcast path.
		let ingress = self.stats.ingress(&full);

		// The broadcast is a route table entry at its exact path from the start,
		// hidden from cursors and requests until it announces. The entry lives
		// as long as the route, or until the broadcast closes.
		let announcing = Announcing {
			hop: Hop::from(self.node),
			shared: self.shared.clone(),
			requested: full.clone(),
			prefixes: vec![(full.clone(), 0)],
			unserved: self.scope.unserved(),
			hidden: self.scope.hidden.clone(),
			// Limited to the broadcast's own path, the only one it serves, so a request beneath
			// falls through to a broader route, as for a claim from this handle.
			exact: self.scope.exact.only(&full),
			alone: false,
			local: true,
			link: self.link,
			priority: Priority::default(),
			stats: self.stats.clone(),
		};
		let info = broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: full,
			identity: None,
			frames: self.frames.clone(),
			// Only a local link's tracks keep the pool's floor: a peer's can be fetched again.
			edges: self.edges.clone().with_link(self.link),
		};
		let source = info.produce().with_stats(ingress);
		let entry = announcing.announce(
			options.info(),
			Serving {
				server: None,
				job: request.as_ref().map(|request| request.home.clone()),
				source: Some(source.consume()),
				advertised: false,
			},
		)?;
		// A job priced above its claim at the claim's own path would lose that path to it;
		// refused here, the request drops and its requesters are refused.
		if request.is_some() {
			entry.priced(options.cost)?;
		}
		let hidden = options.hidden;
		let control = RouteControl::new(options, &entry, request);
		let route = Route {
			state: Arc::new(RouteState {
				announcement: entry,
				control: kio::Lock::new(control),
				forwarded: false,
				keepalive: std::sync::Mutex::new(Some(self.tasks.keepalive())),
			}),
			broadcast: source.clone(),
		};
		// Closing the broadcast retracts the route, and refuses the request a job's route
		// has not answered yet. The broadcast holds only a weak reference, so it never
		// keeps the route alive.
		let weak = Arc::downgrade(&route.state);
		source.on_close(Box::new(move || {
			if let Some(state) = weak.upgrade() {
				state.ended();
			}
		}));
		if !hidden {
			route.announce()?;
		}
		Ok(route)
	}

	/// Mint a standalone source broadcast for a served-route request: it carries
	/// this origin's cache policy and ingress attribution, but
	/// is *not* entered into the route table. Sessions answer
	/// a prefix route's requests with one of these; the requester already holds
	/// the request's result channel, so the table never needs to resolve it.
	/// The source takes new tracks only while `validity` holds.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(crate) fn create_source(
		&self,
		path: Path,
		validity: crate::model::broadcast::RequestValidity,
	) -> broadcast::Producer {
		// The path came off a served request, whose root join already fit.
		let full = self.root.join(&path).expect("request path fits");
		let ingress = self.stats.ingress(&full);
		broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: full,
			identity: None,
			frames: self.frames.clone(),
			edges: self.edges.clone().with_link(self.link),
		}
		.produce()
		.with_stats(ingress)
		.with_validity(validity)
	}

	/// Advertise a route without serving it: a claim that paths under `prefix`
	/// can be served, answered by nothing.
	///
	/// A request under an advertise-only route resolves [`StreamError::Unroutable`]
	/// unless an announced broadcast or a prefix route ([`Self::claim`]) covers
	/// the path too. Tests use it to shape the route table; everything else
	/// advertises through a [`Route`] or [`Claim`], which serves what it claims.
	#[cfg(test)]
	pub(crate) fn announce(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		route: RouteInfo,
	) -> Result<AnnounceProducer, Error> {
		Announcing::new(self, prefix, false)?.announce(
			route,
			Serving {
				server: None,
				job: None,
				source: None,
				advertised: true,
			},
		)
	}

	/// Start a [`Snapshot`] under `prefix`: the announce consumers it overlaps are not
	/// synced until the returned guard drops. Taken before the request goes out, so
	/// nothing reads as synced in between.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn snapshot(&self, prefix: impl TryInto<Path, Error: std::fmt::Debug>) -> Snapshot {
		let prefix = self
			.root
			.join(&prefix.try_into().expect("snapshot prefix"))
			.expect("snapshot prefix fits");
		self.shared
			.lock()
			.snapshot(&self.shared, prefix, self.link, &self.landing)
	}

	/// Hear what this handle's session should ask its peer about: the broadest
	/// prefixes readers of the origin want discovered, mapped onto this handle's
	/// scope, starting with the current ones.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn interests(&self) -> Interests {
		let queue = kio::Queue::new();
		let mut state = self.shared.lock();
		let id = state.next_listener;
		state.next_listener += 1;
		let listener = Listener {
			id,
			root: self.root.clone(),
			heads: (self.allowed().iter())
				.filter_map(|prefix| Path::new(prefix.as_str()).ok())
				.collect(),
			allowed: self.scope.allowed.clone(),
			link: self.link,
			landing: self.landing.clone(),
			queue: queue.clone(),
		};
		match state.closed {
			true => queue.close(),
			false => {
				for prefix in state.routes.interests_from(&Path::empty()) {
					for relative in listener.asks(&prefix) {
						// A head too long to root covers no path, so nothing reads it.
						let Ok(absolute) = self.root.join(&relative) else {
							continue;
						};
						let snapshot = state.snapshot(&self.shared, absolute, self.link, &self.landing);
						let _ = queue.try_push(InterestChange {
							prefix: relative,
							wanted: true,
							snapshot: Some(snapshot),
						});
					}
				}
				state.listeners.push(listener);
			}
		}
		Interests {
			shared: self.shared.clone(),
			id,
			queue,
		}
	}

	/// Whether routes arrive here on a link between relays ([`Link::Peer`] or
	/// [`Link::Upstream`]), whose sessions discover everything they may.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn relays(&self) -> bool {
		self.link != Link::Local
	}

	/// Create a [`Claim`] over `prefix` that serves the requests beneath it.
	///
	/// A route is always a prefix on the wire: a claim covers `prefix` and every path
	/// beneath it (the empty prefix claims every path). A service that only serves some of
	/// them, say `pid/*.hang`, advertises the covering prefix and refuses the
	/// rest as they are requested; consumers narrow what they list locally.
	/// This is the one shape every wire carries, so a route means the same
	/// thing on every hop.
	///
	/// A consumer resolving a path under it through this route is handed to
	/// [`Claim::poll_requested`] as a [`Request`]: answer it by serving a broadcast already
	/// held ([`Request::serve`]), under this route's identity, or by creating the path's
	/// own exact route ([`Request::route`]). This is how a service answers a whole
	/// subtree without publishing each path ahead of time; a publisher that
	/// knows its broadcasts creates each one's exact route with [`Self::route`]
	/// instead, so subscribers can enumerate them.
	///
	/// The claim keeps its identity, minted unless `options` names one, for as long as it
	/// lives: the exact routes answering its requests each carry their own, so a job that
	/// ends and restarts is a new stream at its path without touching the claim or its
	/// other paths. See [`Request::route`].
	///
	/// The claim is priced, credentialed and shown like an exact route. It is visible
	/// for as long as the returned [`Claim`] (and every clone) lives, unless withdrawn.
	///
	/// The prefix must overlap this producer's scope. Individual requests remain
	/// authoritative and are refused when the scope does not cover them.
	pub fn claim(&self, prefix: impl TryInto<Path, Error: Into<Error>>, options: RouteOptions) -> Result<Claim, Error> {
		let advertised = !options.hidden;
		self.serving_route(prefix, options.info(), Some(self.clone()), advertised, options)
	}

	/// Land a peer's route with its wire metadata. With exact paths, one shown beneath the prefix
	/// its claim was made at ([`Lane::above`]) serves only the path it is filed at
	/// ([`RouteEntry::serves_only_its_prefix`]), since such a claim is filed at every exact path
	/// it covers (see [`Self::filed_exact`]); an update moving Above across zero moves that too.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn forward(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		mut info: RouteInfo,
	) -> Result<Claim, Error> {
		// A handle that names no identity serves one of its own.
		let identity = info.identity.get_or_insert_with(Identity::random).clone();
		let options = RouteOptions {
			hidden: false,
			cost: info.cost,
			auth: info.auth.clone(),
			identity: Some((identity, info.epoch)),
		};
		self.serving_route(prefix, info, None, true, options)
	}

	fn serving_route(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		info: RouteInfo,
		publisher: Option<Producer>,
		advertised: bool,
		options: RouteOptions,
	) -> Result<Claim, Error> {
		let mut announcing = Announcing::new(self, prefix, publisher.is_some())?;
		// A handle's priority ranks the link a session lands its routes through, never a claim
		// created here: that would outrank the jobs answering it, which an exact route never
		// takes, and keep winning their paths.
		if publisher.is_some() {
			announcing.priority = Priority::default();
		}
		let serve = kio::Shared::<ServeState>::default();
		{
			let mut state = serve.lock();
			state.requests.add_handler();
			state.publishing = publisher.is_some();
		}
		let announcement = announcing.announce(
			info,
			Serving {
				server: Some(serve.clone()),
				job: None,
				source: None,
				advertised,
			},
		)?;
		let control = RouteControl::new(options, &announcement, None);
		// A session's route outlives nothing it was given: dropping it means the session lost it.
		let forwarded = publisher.is_none();
		Ok(Claim {
			state: Arc::new(RouteState {
				announcement,
				control: kio::Lock::new(control),
				forwarded,
				keepalive: std::sync::Mutex::new(Some(self.tasks.keepalive())),
			}),
			server: serve,
			publisher: publisher.map(Arc::new),
		})
	}

	/// Returns a producer rooted at `root` and restricted to `prefixes`, each covering
	/// its whole subtree.
	///
	/// `root` is relative to this producer's root, and `prefixes` are relative to
	/// the new root. Returns `Error::Stream(StreamError::Unauthorized)` when the requested scope has
	/// no overlap with this producer's scope, or [`Error::BoundsExceeded`] when
	/// rooting the prefixes would exceed the path limit or the root holds a `*`.
	pub fn scope(&self, root: impl TryInto<Path, Error: Into<Error>>, prefixes: &Prefixes) -> Result<Producer, Error> {
		let root = self.root.join(&path::convert(root)?)?;
		let rooted = prefixes.rooted(root.as_str()).map_err(|_| BoundsExceeded)?;
		let scope = self
			.scope
			.narrow(&rooted)
			.ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
		Ok(Producer {
			node: self.node,
			max_hops: self.max_hops,
			scope,
			root,
			shared: self.shared.clone(),
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			stats: self.stats.clone(),
			link: self.link,
			landing: self.landing.clone(),
			priority: self.priority,
			proxy: self.proxy,
			tasks: self.tasks.clone(),
			timers: self.timers.clone(),
			frames: self.frames.clone(),
			edges: self.edges.clone(),
		})
	}

	/// Returns a producer rooted at `root` and restricted to exactly `paths`: each one
	/// itself, but nothing beneath it unless that is in `paths` too.
	///
	/// As [`scope`](Self::scope), but a broadcast at `paths[i]/rest` is neither published,
	/// served, nor discovered through the result. Only local filtering:
	/// [`allowed`](Self::allowed) reports each path as a prefix, and so does what a session
	/// asks its peer about. Returns `Error::Stream(StreamError::Unauthorized)` when this producer
	/// reaches none of `paths`, [`Error::BoundsExceeded`] when a rooted path exceeds the path
	/// limit, and [`path::Error::Wildcard`] when `root` or a path holds a `*`.
	///
	/// A claim through the result is announced at each exact path at or beneath its prefix. What
	/// a peer announces through the result is filed at its own prefix when that is one of the
	/// exact paths, since it may be a broadcast that serves nothing deeper, and otherwise at each
	/// exact path beneath it, as is a moq-lite-07 claim shown beneath the prefix it was made at.
	/// A plain listing for a reader limited to a deeper exact path, such as `room/a/b` beneath a
	/// peer's claim on `room`, then shows nothing, though its request is served. A covering
	/// listing rooted at or above `room` shows the claim; one rooted at `room/a` shows it when the
	/// claim serves one of the reader's exact paths.
	///
	/// The limit stays local: a peer of any version is told each such filing as a claim on the
	/// prefix it is filed at, where it may serve that path, and on moq-lite-07 how far beneath the
	/// claim's own prefix it lies. A request it sends beneath an exact path is refused here, or
	/// answered by another route covering it, as beneath a claim from an
	/// [`exclude`](Self::exclude)d producer.
	pub fn scope_exact(&self, root: impl TryInto<Path, Error: Into<Error>>, paths: &[Path]) -> Result<Producer, Error> {
		let (root, scope) = scope_exact(&self.root, &self.scope, root, paths)?;
		Ok(Producer {
			scope,
			root,
			..self.clone()
		})
	}

	/// A clone that never reaches the subtree at `prefix`, relative to this root:
	/// nothing is published or announced at or beneath it, and a consumer derived
	/// from the result does not see it. [`allowed`](Self::allowed) is unchanged.
	pub fn exclude(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut producer = self.clone();
		producer.scope.excluded = self.scope.excluded.iter().cloned().chain([prefix]).collect();
		Ok(producer)
	}

	/// A clone that publishes and serves no hidden path beneath `prefix`, relative to this
	/// root: one with a segment below `prefix` that starts with `.`, as a socket or other
	/// plumbing beneath a publisher's own prefix is named. Neither a route at such a path
	/// nor a claim covering it serves it. Reads and [`allowed`](Self::allowed) are unchanged.
	pub fn exclude_hidden(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut producer = self.clone();
		producer.scope.hidden = self.scope.hidden.iter().cloned().chain([prefix]).collect();
		Ok(producer)
	}

	/// Returns a producer that reads the subtree at `at` from `target` instead.
	///
	/// Both are relative to this producer's root. A consumer derived from the
	/// result resolves `at/rest` at `target/rest`, through the one front serving
	/// that path, and presents the routes under `target` (or covering it) under
	/// `at`. Permissions stay named from the handle's side: a later
	/// [`scope`](Self::scope) authorizes `at/rest` as written. The mount is
	/// read-only: nothing is published at or beneath `at`, nor served there by a claim
	/// covering it, so what a reader finds there is only ever `target`'s. Whatever the
	/// origin holds at `at` itself is hidden from the mounted handle.
	///
	/// Returns `Error::Stream(StreamError::Unauthorized)` unless this producer reaches all of
	/// `target`, none of it [excluded](Self::exclude) nor limited to
	/// [exact paths](Self::scope_exact), so a mount never widens a scope, and [`Error::Duplicate`] when
	/// `at` or `target` overlaps a mount point this producer already has, or `at`
	/// overlaps an existing target or its own: mounts never chain, in whatever order they are added,
	/// so a target is always read as the origin holds it. Mounts may share a target.
	/// [`Error::BoundsExceeded`] if either rooted path exceeds [`Path::MAX_PARTS`] or [`Path::MAX_BYTES`],
	/// and [`path::Error::Wildcard`] if `at` holds a `*`.
	pub fn mount(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
	) -> Result<Producer, Error> {
		self.mounted(at, target, false)
	}

	/// Returns a producer that reads the path `at` from `target` instead, and nothing beneath
	/// either.
	///
	/// As [`mount`](Self::mount), with the same validation and overlap rules, but only `at`
	/// itself resolves at `target` itself: a broadcast at `target/rest` is neither presented
	/// nor requestable as `at/rest`, and a request for `at/rest` fails with
	/// `Error::Stream(StreamError::Unauthorized)`. A claim covering `target` still serves `at`.
	/// Nothing is published or served at or beneath `at`. Returns
	/// `Error::Stream(StreamError::Unauthorized)` unless this producer reaches `target` itself.
	pub fn mount_exact(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
	) -> Result<Producer, Error> {
		self.mounted(at, target, true)
	}

	/// [`Self::mount`], or [`Self::mount_exact`] when `exact`.
	fn mounted(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
		exact: bool,
	) -> Result<Producer, Error> {
		let at = self.root.join(&path::convert(at)?)?;
		let target = self.root.join(&path::convert(target)?)?;
		if crate::path::wire_depth(&at) > Path::MAX_PARTS || crate::path::wire_depth(&target) > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		nameable(&at)?;
		let overlaps = |a: &Path, b: &Path| a.has_prefix(b) || b.has_prefix(a);
		// What the mount reads must all be reachable: the target itself for an exact mount, and
		// otherwise its whole subtree, so no excluded subtree at, above, or beneath it, and no
		// exact paths, which never reach a whole subtree.
		let reached = match exact {
			true => self.scope.permits(&target),
			false => {
				self.scope.allowed.matches(target.as_str())
					&& !self.scope.excluded.iter().any(|excluded| overlaps(&target, excluded))
					&& self.scope.exact.is_whole()
			}
		};
		if !reached {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		// Symmetric, so the order mounts are added never changes which sets are accepted:
		// no mount point overlaps any mount's point or target, its own included.
		// Targets may overlap.
		if overlaps(&at, &target)
			|| self
				.scope
				.mounts
				.iter()
				.any(|mount| overlaps(&at, &mount.at) || overlaps(&target, &mount.at) || overlaps(&at, &mount.target))
		{
			return Err(Error::Duplicate);
		}
		let mounts = self
			.scope
			.mounts
			.iter()
			.cloned()
			.chain([Mount { at, target, exact }])
			.collect();
		Ok(Producer {
			scope: OriginScope {
				mounts,
				..self.scope.clone()
			},
			..self.clone()
		})
	}

	/// Cheap read handle over this origin's route table.
	///
	/// Use [`Consumer::announced`] to register interest and start receiving
	/// announcement events; the consumer itself does not allocate any channels.
	pub fn consume(&self) -> Consumer {
		// Untagged: a session tags the egress consumer separately via
		// `origin::Consumer::with_stats` (ingress and egress are distinct sides).
		Consumer::from_producer(self, stats::Session::default())
	}

	/// Returns the root that is automatically stripped from all paths.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// The prefixes this producer may publish under, relative to its root. With exact paths
	/// (see [`scope_exact`](Self::scope_exact)), these are the prefixes naming them, and only the
	/// paths themselves are reachable.
	pub fn allowed(&self) -> Prefixes {
		self.scope.relative(&self.root)
	}

	/// Where this producer's exact paths file a peer's claim at the absolute `path`, each place
	/// one that `covers` admits with how many segments beneath `path` it lies (see
	/// [`Exact::filed`]), or `None` when no exact path limits it. With `spread`, for a claim
	/// shown beneath the prefix it was made at, at every exact path at or beneath `path`.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn filed_exact(
		&self,
		path: &Path,
		spread: bool,
		covers: impl Fn(&Path) -> bool,
	) -> Option<Vec<(Path, u8)>> {
		(self.scope.exact).filed(path, spread, covers, |at| self.publishable(at))
	}

	/// Converts a relative path to an absolute path.
	pub fn absolute(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(path)?)?)
	}
}

/// What it takes to insert a route: the prefixes it covers and the origin table
/// to insert them into. Built by [`Producer::route`], [`Producer::claim`]
/// and the advertise-only test helper.
struct Announcing {
	hop: Hop,
	shared: kio::Shared<SendCell<OriginState>>,
	/// The absolute advertised prefix, which also keys the ingress announce counters.
	requested: Path,
	/// Where the route is filed in the table (see [`filed`]), each with how many segments
	/// beneath the advertised prefix it lies.
	prefixes: Vec<(Path, u8)>,
	/// The absolute subtrees the producer may not serve; see [`OriginScope::unserved`].
	unserved: Arc<[Path]>,
	/// The absolute prefixes beneath which the producer serves no hidden path.
	hidden: Arc<[Path]>,
	/// The exact paths the producer is limited to.
	exact: Exact,
	/// Whether, with exact paths, the claim is spread over every exact path it covers, as one made
	/// here is, so each filing serves only its own path.
	alone: bool,
	local: bool,
	/// The link the producer's routes arrive on.
	link: Link,
	/// The rank of that link; a broadcast published here is on none, so it ranks at the default.
	priority: Priority,
	stats: stats::Session,
}

impl Announcing {
	/// The requested prefix, filed where the scope lets it serve (see [`filed`]), refused
	/// when its subtree does not overlap the scope.
	fn new(producer: &Producer, prefix: impl TryInto<Path, Error: Into<Error>>, spread: bool) -> Result<Self, Error> {
		let requested = producer.root.join(&path::convert(prefix)?)?;
		publish_path(&requested)?;
		if !producer.scope.publishes(&requested) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		let scope = &producer.scope;
		let publishes = |prefix: &Path| scope.publishes(prefix);
		let covers = |path: &Path| scope.allowed.matches(path.as_str());
		let prefixes = (scope.exact.filed(&requested, spread, covers, publishes))
			.unwrap_or_else(|| filed(&scope.allowed, &requested, publishes));
		if prefixes.is_empty() {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		Ok(Self {
			hop: Hop::from(producer.node),
			shared: producer.shared.clone(),
			requested,
			prefixes,
			unserved: producer.scope.unserved(),
			hidden: producer.scope.hidden.clone(),
			exact: producer.scope.exact.clone(),
			alone: spread,
			local: false,
			link: producer.link,
			priority: producer.priority,
			stats: producer.stats.clone(),
		})
	}

	/// Insert the route.
	fn announce(&self, route: RouteInfo, serving: Serving) -> Result<AnnounceProducer, Error> {
		debug_assert!(
			!route.hops.contains(&self.hop),
			"announce called with a looping hop chain",
		);

		let via = route.via;

		let mut shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}

		// A handle that names no identity serves one of its own.
		let minted = route.identity.clone().unwrap_or_else(Identity::random);
		let mut entries = Vec::with_capacity(self.prefixes.len());
		for (prefix, below) in &self.prefixes {
			shared.reannounced(prefix, &route.hops);
			let id = shared.next_route;
			shared.next_route += 1;
			let stale = shared.withdrawn_through(prefix, &route.hops);
			shared.routes.insert(RouteEntry {
				id,
				since: id,
				identity: minted.clone(),
				epoch: route.epoch,
				prefix: prefix.clone(),
				below: *below,
				unserved: self.unserved.clone(),
				hidden: self.hidden.clone(),
				exact: self.exact.clone(),
				alone: !self.exact.is_whole() && self.alone,
				hops: route.hops.clone(),
				cost: route.cost,
				auth: route.auth.clone(),
				priority: self.priority,
				via,
				peer_node: route.peer_node,
				#[cfg(feature = "_relay")]
				registration: self.stats.observation.clone(),
				local: self.local,
				link: self.link,
				marked: route.marked,
				node: route.node,
				lane: Lane {
					above: route.lane.above.saturating_add(*below),
					..route.lane.clone()
				},
				draining: route.draining,
				available: route.available,
				server: serving.server.clone(),
				job: serving.job.clone(),
				source: serving.source.clone(),
				advertised: serving.advertised,
				stale,
				retired: false,
			});
			shared.sync_changed(prefix, Gone::End, Changed::Added(id));
			entries.push((prefix.clone(), id));
		}
		drop(shared);

		// Ingress announce guard: held while the route is advertised.
		let ingress = self.stats.ingress(&self.requested);
		let guard = serving.advertised.then(|| ingress.announce());

		Ok(AnnounceProducer {
			shared: self.shared.clone(),
			entries,
			ingress,
			guard: kio::Lock::new(guard),
		})
	}
}

/// What a route entry serves and whether cursors see it.
struct Serving {
	server: Option<kio::Shared<ServeState>>,
	job: Option<kio::Shared<ServeState>>,
	source: Option<broadcast::Consumer>,
	advertised: bool,
}
