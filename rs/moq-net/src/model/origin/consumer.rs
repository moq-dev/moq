//! Origin consumer handle, path resolution, bindings, and admission.

use super::*;

/// Cheap read handle over an origin's route table.
///
/// Clones share the underlying state without allocating any per-cursor
/// resources. To receive route announcements, call [`Self::announced`]; to
/// resolve a path into a broadcast, call [`Self::request`].
#[derive(Clone)]
pub struct Consumer {
	unlisted: Option<Arc<Handler>>,
	// Identity of the origin this consumer was derived from.
	node: NonZeroU64,
	max_hops: NonZeroUsize,
	pub(super) scope: OriginScope,

	// A prefix that is automatically stripped from all paths.
	pub(super) root: Path,

	// The origin's shared state: the route table, announce cursors, and the
	// remotely-served fronts.
	pub(super) shared: kio::Shared<SendCell<OriginState>>,

	// Egress stats context. Broadcasts handed out through this consumer (and any
	// handle derived from them) are attributed to it (reads counted on the
	// publisher/egress side). Empty (no-op) unless a session tagged this handle.
	stats: stats::Session,

	// Split horizon: routes whose hop chain or announcing session (`via`) is the
	// excluded peer are invisible to `announced` and skipped by
	// `request`, so a peer is never served (or advertised) its own
	// content back. A local view (`Self::local`) hides peer routes the same way,
	// and a view taken from an upstream handle hides upstream routes.
	pub(super) horizon: Horizon,

	// Which routes beneath a hidden (`.`-prefixed) segment `announced` reports.
	hidden: Hidden,

	// Whether `announced` also reports routes whose subtree only overlaps the scope.
	covering: bool,

	// Whether this handle's announcement streams and routed requests count as
	// interests, so a session fed into the origin asks its peer about them. Off
	// for a session serving its peer (see `Self::serving`).
	pub(super) interested: bool,

	// Whether this origin forwards; see [`Config::proxy`].
	proxy: bool,

	// The link of the producer this consumer was taken from; see [`Producer::with_link`].
	link: Link,

	// The cache policy remote fronts inherit, mirroring what
	// `route` gives a local front.
	pool: cache::Pool,
	cache_duration: Option<Duration>,

	// Non-owning submission handle to the origin's [`Driver`], for the front
	// watcher a routed `request` spawns. Non-owning so a lingering
	// read handle never keeps the driver from finishing.
	pub(super) tasks: TasksWeak,

	// The driver's clock and timers, threaded into fronts for the track idle
	// linger.
	pub(super) timers: Deadlines,
}

/// Each session indexes its own in-flight and active selections. Only the
/// requests hold them alive, including a FETCH that outlasts its SUBSCRIBE.
#[derive(Default)]
pub(crate) struct Bindings(std::sync::Mutex<HashMap<Path, std::sync::Weak<Binding>>>);

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session answers are async-only"))]
pub(crate) struct Binding {
	session: crate::auth::Link,
	path: Path,
	identity: Option<Identity>,
	answer: kio::Consumer<Reply>,
}

#[cfg(feature = "async")]
impl Binding {
	fn acquire(requester: &Requester, path: &Path) -> (Arc<Self>, Option<kio::Producer<Reply>>) {
		let session = &requester.auth;
		let mut bindings = session.bindings().0.lock().unwrap();
		let previous = bindings.get(path).and_then(std::sync::Weak::upgrade);
		if let Some(binding) = &previous {
			let answer = binding.answer.read();
			let live = match &*answer {
				None => !answer.is_closed(),
				Some(Ok(selection)) => !selection.broadcast.is_closed(),
				Some(Err(_)) => false,
			};
			if live {
				return (binding.clone(), None);
			}
		}
		let ask = kio::Producer::default();
		let binding = Arc::new(Self {
			session: session.clone(),
			path: path.clone(),
			answer: ask.consume(),
			identity: requester.identity.clone(),
		});
		bindings.insert(path.clone(), Arc::downgrade(&binding));
		// Retiring a closed selection can run its destructor, which takes this lock.
		drop(bindings);
		(binding, Some(ask))
	}
}

impl Drop for Binding {
	fn drop(&mut self) {
		let mut bindings = self
			.session
			.bindings()
			.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if bindings
			.get(&self.path)
			.is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
		{
			bindings.remove(&self.path);
		}
	}
}

#[cfg(feature = "async")]
struct Miss {
	path: Path,
	binding: Option<Arc<Binding>>,
	handler: Arc<Handler>,
	name: Path,
	requester: Arc<Requester>,
	egress: Egress,
}

/// A handler's answer, which the request's own grant may still refuse.
#[cfg(feature = "async")]
struct Pick {
	broadcast: broadcast::Consumer,
	identity: Identity,
	egress: Egress,
}

#[cfg(feature = "async")]
enum Source {
	Table,
	Miss(Box<Miss>),
	Selected(Box<Pick>),
}

/// A session request retains its own authority, never shared with other
/// requests for the same path. A joining FETCH inherits the source gate and binding.
#[cfg(feature = "async")]
pub(crate) struct Admission {
	pub auth: crate::auth::Gate,
	source: Source,
}

#[cfg(feature = "async")]
impl Admission {
	pub fn table(gate: crate::auth::Gate) -> Self {
		Self {
			auth: gate,
			source: Source::Table,
		}
	}

	pub fn pending(&self) -> bool {
		matches!(self.source, Source::Miss(_))
	}

	/// The broadcast the handler selected, counted as served from here on: take it only
	/// once [`Self::auth`] allows the request.
	pub fn selected(&self) -> Option<broadcast::Consumer> {
		match &self.source {
			Source::Selected(selected) => Some(
				selected
					.broadcast
					.clone()
					.with_incarnation(Incarnation(selected.identity.clone(), 0), selected.egress.open()),
			),
			_ => None,
		}
	}

	/// Run the handler only after request credentials have joined the session.
	pub fn poll_select(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Source::Miss(miss) = &mut self.source else {
			return Poll::Ready(Ok(()));
		};
		let (binding, answer) = loop {
			let binding = miss.binding.get_or_insert_with(|| {
				let (binding, ask) = Binding::acquire(&miss.requester, &miss.path);
				if let Some(producer) = ask {
					(miss.handler)(Request(UnlistedClaim {
						path: miss.name.clone(),
						requester: miss.requester.clone(),
						producer,
					}));
				}
				binding
			});
			let reply = ready!(binding.answer.poll(waiter, |state| match &**state {
				Some(answer) => Poll::Ready(answer.clone()),
				None => Poll::Pending,
			}))
			.unwrap_or_else(|_| Err(Error::Stream(crate::StreamError::Unroutable)));
			match reply {
				Ok(answer) => break (binding, answer),
				// A refusal can be specific to the identity that prompted the lookup.
				// Let a different pin (or an unpinned reader) make its own claim.
				Err(_) if binding.identity != miss.requester.identity => miss.binding = None,
				Err(err) => return Poll::Ready(Err(err)),
			}
		};
		if miss.requester.identity().is_some_and(|id| id != answer.identity()) {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
		}
		let Some(source) = answer
			.source
			.strip_prefix(&miss.requester.root)
			.filter(|_| miss.requester.scope.permits(&answer.source))
		else {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)));
		};
		self.auth.select(source, binding.clone());
		self.source = Source::Selected(Box::new(Pick {
			broadcast: answer.broadcast.with_path(miss.path.clone()),
			identity: answer.identity,
			egress: std::mem::take(&mut miss.egress),
		}));
		Poll::Ready(Ok(()))
	}
}

impl Consumer {
	/// Handle session requests on a table miss without creating any advertisement.
	/// The consumer's static scope must cover both names. The live session
	/// subscribe limit must cover the selected source. The peer must allow
	/// publication at the requested name.
	///
	/// The first requester supplies the lookup identity. A refusal applies to
	/// waiters with that same identity. Concurrent and later requests reuse the selection
	/// while any read is active and the broadcast is open. Each request still
	/// checks its own identity and live grant. Explicit routes take precedence.
	///
	/// The handler receives an owned [`Request<UnlistedClaim>`](Request) outside the table lock. It can
	/// hand the request to another task for asynchronous resolution. Do not
	/// block the driver. Dropping the request refuses it.
	pub fn with_unlisted(
		mut self,
		handler: impl Fn(Request<UnlistedClaim>) + Send + Sync + RefUnwindSafe + 'static,
	) -> Self {
		self.unlisted = Some(Arc::new(handler));
		self
	}

	#[cfg(feature = "async")]
	pub(crate) fn request_gate(&self, auth: &crate::auth::Link, path: &Path, identity: Option<&Identity>) -> Admission {
		let gate = crate::auth::Gate::new(auth.clone(), path.clone(), crate::auth::Direction::Publish);
		let mut admission = Admission::table(gate);
		let Some(handler) = &self.unlisted else {
			return admission;
		};
		let Ok(named) = self.root.join(path) else {
			return admission;
		};
		if self.link != Link::Local
			|| !self.scope.permits(&named)
			|| !auth.within_grant(crate::auth::Direction::Publish, path.as_str())
		{
			return admission;
		}
		let Some(absolute) = self.scope.resolve(&named) else {
			return admission;
		};
		{
			let state = self.shared.lock();
			let horizon = self.horizon.effective(&state.routes, &absolute);
			if state.closed
				|| state
					.best_route(&absolute, horizon, &HashSet::new(), |_| true)
					.is_some()
			{
				return admission;
			}
		}
		let requester = Arc::new(Requester {
			root: self.root.clone(),
			scope: self.scope.clone(),
			identity: identity.cloned(),
			auth: auth.clone(),
		});
		admission.source = Source::Miss(Box::new(Miss {
			path: path.clone(),
			binding: None,
			handler: handler.clone(),
			name: named.clone(),
			requester,
			egress: Egress {
				session: self.stats.clone(),
				named,
			},
		}));
		admission
	}

	pub(super) fn from_producer(producer: &Producer, stats: stats::Session) -> Self {
		Self {
			unlisted: None,
			node: producer.node,
			max_hops: producer.max_hops,
			scope: producer.scope.clone(),
			root: producer.root.clone(),
			shared: producer.shared.clone(),
			stats,
			horizon: Horizon {
				upstream: producer.link == Link::Upstream,
				..Horizon::default()
			},
			hidden: Hidden::default(),
			covering: false,
			interested: true,
			proxy: producer.proxy,
			link: producer.link,
			pool: producer.pool.clone(),
			cache_duration: producer.cache_duration,
			tasks: producer.tasks.downgrade(),
			timers: producer.timers.clone(),
		}
	}

	/// Returns this origin's Node ID, random for each run.
	pub fn node(&self) -> crate::NodeId {
		self.node.into()
	}

	/// A clone that never serves the given peer its own data: routes whose hop
	/// chain contains `peer`, or whose announcing session is `peer`, are invisible
	/// and never resolved from, matching what the announce loop advertises to them.
	/// Sessions apply this once they learn the peer's origin id. Hop 0 identifies
	/// nobody, so the announcing session's assigned identity is what keeps an
	/// anonymous route from echoing back. Pass [`Hop::UNKNOWN`] for an anonymous
	/// peer.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn excluding(mut self, peer: Hop) -> Self {
		self.horizon.exclude = Some(peer);
		self
	}

	/// The Node ID a moq-lite-07 session declares when it answers its peer from this
	/// handle and takes what the peer publishes into `subscribe`: this origin's, when it
	/// forwards, the application linked the session to a cluster peer, and neither handle
	/// confines the peer to part of the tree, nor this one to the local view. `None` for
	/// every other session, which exchanges claims and no routes.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn node_id(&self, subscribe: &Producer) -> Option<crate::route::NodeName> {
		let whole = |root: &Path, scope: &OriginScope| root.is_empty() && scope.allowed.matches("") && scope.plain();
		let routing = self.proxy
			&& !self.horizon.local
			&& subscribe.link() != Link::Local
			&& self.shared.is_clone(&subscribe.shared)
			&& whole(&self.root, &self.scope)
			&& whole(subscribe.root(), &subscribe.scope);
		routing.then(|| self.route_node().me())
	}

	/// `attach`, showing the peer what this handle does of its root, but for the prefixes a grant
	/// says. `None` for a handle limited to exact paths, which a link cannot tell apart.
	#[cfg(feature = "async")]
	pub(crate) fn attach(&self, mut attach: kixel_net::link::Attach) -> Option<kixel_net::link::Attach> {
		if !self.scope.exact.is_whole() {
			return None;
		}
		attach = attach.with_excluded(self.scope.excluded.iter().cloned());
		for Mount { at, target, exact } in self.scope.mounts.iter().cloned() {
			attach = attach.with_mount(kixel_net::link::Mount::new(at, target).with_exact(exact));
		}
		Some(attach)
	}

	/// The route layer node every lite-07 session on this origin shares, created on
	/// first use along with the task that feeds it the routes this node serves
	/// itself: everything in the table the route layer did not select. It is caught up
	/// with the table on every call, so a stream registered next presents what the
	/// table holds now, not what the driver last fed it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn route_node(&self) -> crate::route::Node {
		let existing = self.shared.lock().route_node.clone();
		let (node, own) = existing.unwrap_or_else(|| self.create_route_node());
		if let Some(own) = own.upgrade() {
			// Catching up wakes the node's streams and the feeder's own cursors. Those wakes
			// wait for the feeder's lock: a waker may poll a session inline, which calls back here.
			let _hold = kio::hold();
			lock_own(&own).catch_up();
		}
		node
	}

	fn create_route_node(&self) -> (crate::route::Node, std::sync::Weak<std::sync::Mutex<OwnClaims>>) {
		// The whole table, counted against no session: only origin-wide state, so the node
		// is the same whichever handle creates it. No `..self` here, so a new per-handle
		// field cannot leak in.
		let own = |upstream, local| Self {
			unlisted: None,
			node: self.node,
			max_hops: self.max_hops,
			scope: OriginScope::default(),
			root: Path::default(),
			shared: self.shared.clone(),
			stats: stats::Session::default(),
			horizon: Horizon {
				node: NodeFilter::Own,
				upstream,
				local,
				..Horizon::default()
			},
			hidden: Hidden {
				include: true,
				from: None,
			},
			// Feeding the node is no reason to ask any peer about anything, as when serving.
			covering: true,
			interested: false,
			proxy: false,
			link: Link::Local,
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			tasks: self.tasks.clone(),
			timers: self.timers.clone(),
		};
		// Built before taking the lock, since opening a cursor takes it.
		// Whether the origin forwards is fixed in its config, so every handle agrees here.
		let node = crate::route::Node::origin(self.node.into(), self.proxy, self.timers.clone());
		let claims = OwnClaims {
			routes: own(false, false).routes(),
			downstream: own(true, false).routes(),
			here: own(false, true).routes(),
			best: HashMap::new(),
			unmarked: HashMap::new(),
			entered: HashMap::new(),
			gone: BTreeMap::new(),
			proxy: self.proxy,
			node: node.clone(),
		};
		let mut shared = self.shared.lock();
		// A concurrent first call won the race: use its node, and close these cursors
		// only once the lock is released, since closing one takes it.
		if let Some(existing) = shared.route_node.clone() {
			drop(shared);
			return existing;
		}
		let claims = Arc::new(std::sync::Mutex::new(claims));
		let created = (node, Arc::downgrade(&claims));
		// A torn-down origin keeps no node: nothing would let go of it again.
		if !shared.closed {
			shared.route_node = Some(created.clone());
		}
		drop(shared);
		self.tasks.push(FeedOwnClaims {
			claims,
			origin: self.tasks.clone(),
		});
		self.tasks.push(RouteTimer {
			node: created.0.clone(),
			deadline: crate::clock::Deadline::new(&self.timers),
			origin: self.tasks.clone(),
		});
		created
	}

	/// Whether this origin carries its peer's traffic to other origins; see
	/// [`Config::proxy`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn proxy(&self) -> bool {
		self.proxy
	}

	/// Whether this handle sees only the local view; see [`Self::local`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn local_view(&self) -> bool {
		self.horizon.local
	}

	/// The link the producer this handle was taken from is given to; see
	/// [`Producer::with_link`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn link(&self) -> Link {
		self.link
	}

	/// Whether the reader of this handle is an upstream peer, which is never sent a
	/// route learned from another upstream.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn upstream(&self) -> bool {
		self.horizon.upstream
	}

	/// Whether this handle reaches a claim at the absolute `path` as it names it: a
	/// path at or beneath it may be in its scope, as a covering reader sees, it is
	/// not in an excluded subtree, and it covers an exact path the handle is limited to.
	/// Beneath a mount, `path` names the target's claim there, never one the origin holds
	/// at `path` itself (see [`Self::mounted`]).
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reaches(&self, path: &Path) -> bool {
		self.scope.allowed.overlaps(path.as_str())
			&& !self.scope.excluded.iter().any(|excluded| path.has_prefix(excluded))
			&& self.scope.exact.reaches(path)
			&& self.scope.mount(path).is_none_or(|mount| mount.resolve(path).is_some())
	}

	/// Whether the absolute `path` lies beneath one of this handle's mounts, where the
	/// origin's own claims at that path are hidden from it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn shadows(&self, path: &Path) -> bool {
		self.scope.mount(path).is_some()
	}

	/// The mounts a reader of the absolute `prefix` sees through this handle: each one
	/// at or beneath it, or the one it lies beneath, unless excluded.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn mounted(&self, prefix: &Path) -> Vec<Mounted> {
		(self.scope.mounts.iter())
			.filter(|mount| self.scope.through(mount).is_some())
			.filter_map(|mount| {
				Some(Mounted {
					interest: mount.translate_head(prefix)?,
					mount: mount.clone(),
				})
			})
			.collect()
	}

	/// Whether this handle reaches every path at or beneath the absolute `prefix`.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn covers(&self, prefix: &Path) -> bool {
		let overlaps = |other: &Path| other.has_prefix(prefix) || prefix.has_prefix(other);
		self.scope.allowed.matches(prefix.as_str())
			&& !self.scope.excluded.iter().any(overlaps)
			&& self.scope.exact.is_whole()
			&& !self.scope.mounts.iter().any(|mount| overlaps(&mount.at))
	}

	/// Whether a claim of `identity` the route node shows at the absolute `path` serves a path at
	/// or beneath it that this handle may ask for, as a covering listing judges each route it
	/// shows: only one through a handle limited to exact paths
	/// ([`Producer::scope_exact`]) may serve none, such as a filing that serves only its own path,
	/// shown beneath it. Read `through` a mount, `path` is where the origin holds it, judged as the
	/// listing through that mount judges it. `None` when the origin holds no route of it there, as
	/// before a claim told reaches the origin or once it left. [`Self::limited`] tells when the
	/// answer may change.
	///
	/// Reads only that identity's routes at each node covering `path`, however many others share
	/// them.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn serves(&self, path: &Path, identity: &Identity, through: Option<&Mounted>) -> Option<bool> {
		let mounted;
		let (allowed, exact, holes) = match through {
			Some(mount) => {
				let Some(Through { allowed, holes, exact }) = self.scope.through(&mount.mount) else {
					return Some(false);
				};
				mounted = (allowed, exact);
				(&mounted.0, &mounted.1, holes)
			}
			None => {
				let holes = (self.scope.excluded.iter().cloned())
					.chain(self.scope.mounts.iter().map(|mount| mount.at.clone()))
					.collect();
				(&self.scope.allowed, &self.scope.exact, holes)
			}
		};
		let state = self.shared.lock();
		let mut held = false;
		for entry in state.routes.nodes(path).flat_map(|entries| entries.of(identity)) {
			if !entry.live() {
				continue;
			}
			if serves_from(entry, path, allowed, exact, &holes) {
				return Some(true);
			}
			held = true;
		}
		held.then_some(false)
	}

	/// Whether the origin still holds the claim of `identity` made `above` segments above `path`,
	/// where the origin holds it, wherever it is filed: not once its publisher ended it, which the
	/// route node tells only later.
	#[cfg(feature = "async")]
	pub(crate) fn holds(&self, path: &Path, identity: &Identity, above: u64) -> bool {
		let depth = path.parts().count() as u64;
		let state = self.shared.lock();
		(state.routes.nodes(path).flat_map(|entries| entries.of(identity)))
			.any(|entry| entry.live() && entry.specificity() as u64 + above == depth)
	}

	/// The changes from here on to what [`Self::serves`] answers: each moves only claims of its
	/// identity at or beneath its prefix.
	#[cfg(feature = "async")]
	pub(crate) fn limited(&self) -> Limited {
		self.shared.lock().routes.limited.subscribe()
	}

	/// Where `path`, relative to this handle's root, lies on the origin: past its mount,
	/// if any. `None` when it does not fit the wire limits there.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn resolve(&self, path: &Path) -> Option<Path> {
		self.scope.resolve(&self.root.join(path).ok()?)
	}

	/// A clone that sees only the routes `node` admits: a request naming an origin
	/// node resolves only through that node's routes, and the route layer's own
	/// claims are the routes this node serves itself.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_node(mut self, node: NodeFilter) -> Self {
		self.horizon.node = node;
		self
	}

	/// A clone whose announcements skip the routes this origin cannot forward: a
	/// chain already at [`Config::max_hops`] has no room for our hop. Sessions whose
	/// wire carries the hop path apply this to the routes they advertise.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn forwardable(mut self) -> Self {
		self.horizon.max_hops = Some(self.max_hops);
		self
	}

	/// A view of the routes that entered here: every route a handle marked
	/// [`Link::Peer`] or [`Link::Upstream`] announced is hidden from [`Self::announced`]
	/// and never resolved by [`Self::request`].
	///
	/// On a relay, this is what the relay ingests itself, from clients and
	/// in-process producers, as opposed to what its cluster peers forward. An embedder
	/// that records, republishes, or meters each broadcast once, on the node that
	/// ingests it, reads this view.
	///
	/// A session answering its peer from this view shows it only part of the tree, so it
	/// exchanges claims with the peer and never routes, even between cluster peers.
	pub fn local(mut self) -> Self {
		self.horizon.local = true;
		self
	}

	/// A clone for a session serving its peer: its reads are the peer's, not a
	/// local reader's, so they never make a session ask its own peer about them.
	/// It is [`covering`](Self::covering), since the peer routes requests through
	/// what we announce.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn serving(mut self) -> Self {
		self.interested = false;
		self.covering = true;
		self
	}

	/// A clone whose [`announced`](Self::announced) also reports hidden routes:
	/// those with a segment starting with `.` below the requested prefix.
	/// Hidden routes are left out by default, so a platform can add `.`-named
	/// broadcasts without them turning up in apps that list everything.
	pub fn with_hidden(mut self, hidden: bool) -> Self {
		self.hidden.include = hidden;
		self
	}

	/// A clone whose [`announced`](Self::announced) also reports every route that could
	/// serve a path in scope, not just those whose literal name matches it.
	///
	/// A route is a prefix that serves every path beneath it, so a route at `room` can
	/// serve `room/lobby/chat` under a `room/lobby` scope, and one above the root covers
	/// all of it. Code that routes requests or forwards announcements needs those
	/// routes; a session serving its peer always uses this view. Listing broadcasts does
	/// not. Requests resolve through covering routes either way.
	pub fn covering(mut self) -> Self {
		self.covering = true;
		self
	}

	/// A clone that never reaches the subtree at `prefix`, relative to this root:
	/// [`announced`](Self::announced) leaves out the routes at or beneath it and a
	/// request for a path there fails with `Error::Stream(StreamError::Unauthorized)`. A route
	/// announced above `prefix` is still reported. [`allowed`](Self::allowed) is unchanged.
	pub fn exclude(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut consumer = self.clone();
		consumer.scope.excluded = self.scope.excluded.iter().cloned().chain([prefix]).collect();
		Ok(consumer)
	}

	/// Set wire discovery visibility relative to this consumer's requested root.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn discovery(mut self, hidden: bool) -> Self {
		self.hidden.include = hidden;
		self.hidden.from = Some(self.root.clone());
		self
	}

	/// Whether [`announced`](Self::announced) reports hidden routes too.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn includes_hidden(&self) -> bool {
		self.hidden.include
	}

	/// The egress context set by [`Self::with_stats`], for registering a gateway's wire counters.
	pub fn stats(&self) -> &stats::Session {
		&self.stats
	}

	/// Attach an egress stats context: broadcasts handed out through this handle (and
	/// any handle derived from it) are attributed to `session` on the publisher
	/// (egress) side. Pass [`stats::Session::default`] to opt out.
	pub fn with_stats(mut self, session: stats::Session) -> Self {
		self.stats = session;
		self
	}

	/// A clone of this consumer with its stats context cleared, so an internal
	/// lookup stream (e.g. [`Self::routes`]) doesn't drive the egress
	/// announce guards; the caller re-attributes the result itself.
	pub(crate) fn untagged(&self) -> Self {
		Self {
			stats: stats::Session::default(),
			..self.clone()
		}
	}

	/// A view with this consumer's identity and root but no scope:
	/// [`announced`](Self::announced) yields nothing. Used to answer a peer's
	/// announce-interest for a prefix outside our scope by announcing nothing,
	/// rather than tearing the stream down.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn empty(&self) -> Self {
		Self {
			scope: OriginScope::empty(),
			..self.clone()
		}
	}

	/// List the paths announced in this consumer's scope, each present or absent.
	///
	/// A path stays present while any route covers it, whichever identity serves it:
	/// hold a [`follow`](Self::follow) to see the broadcast change. Scope, hiding and
	/// sync behave as for [`routes`](Self::routes). Drop the returned
	/// [`announce::Consumer`](crate::announce::Consumer) to unregister.
	pub fn announced(&self) -> AnnounceConsumer {
		AnnounceConsumer::new(self.routes())
	}

	/// Every change to the routes announced in this consumer's scope, for relays and
	/// stats: route metadata and identity replacements included.
	///
	/// Allocates a per-cursor coalescing buffer and replays the currently
	/// announced routes as initial updates. Routes stay prefixes and are named
	/// relative to this consumer's root; its scope only decides visibility. Only routes
	/// the scope covers are reported, unless [`covering`](Self::covering) asks for every
	/// route that could serve them. Routes with a segment starting with `.` below a
	/// prefix of the scope are hidden unless [`with_hidden`](Self::with_hidden) opted in.
	/// The stream also watches its scope: a client session fed by this origin asks
	/// its peer about the scope while any stream watches it.
	/// Drop the returned [`Routes`] to unregister.
	pub fn routes(&self) -> Routes {
		self.listing(false)
	}

	/// [`Self::routes`], for a path lookup when `lookup`; see [`TableCursor::lookup`].
	fn listing(&self, lookup: bool) -> Routes {
		let state = kio::Producer::<OriginConsumerState>::default();
		let cursor = |root: Path,
		              allowed: Prefixes,
		              hidden: Hidden,
		              mount: Option<&Mount>,
		              under: Path,
		              holes: Vec<Path>,
		              exact: Exact| {
			TableCursor {
				heads: match lookup {
					true => vec![root.clone()],
					false => heads(&allowed),
				},
				root,
				allowed,
				horizon: self.horizon,
				hidden,
				covering: self.covering,
				state: state.clone(),
				under,
				holes,
				exact,
				shared: Default::default(),
				mount: mount.cloned(),
				interested: self.interested,
				current: HashMap::new(),
				ranked: self.horizon.node == NodeFilter::Own,
				lookup,
			}
		};

		// A root at or beneath a mount reads only the mount: one cursor, re-rooted
		// onto the target.
		if let Some(mount) = self.scope.mount(&self.root) {
			// A root the mount resolves past the depth limit, or an excluded one, has
			// nothing to announce.
			let (Some(root), Some(through)) = (mount.resolve(&self.root), self.scope.through(mount)) else {
				return Routes::new(
					self.root.clone(),
					Vec::new(),
					state,
					self.stats.clone(),
					&self.shared,
					self.timers.clone(),
				);
			};
			let cursors = vec![cursor(
				root,
				through.allowed,
				self.hidden.translate(mount),
				Some(mount),
				Path::default(),
				through.holes,
				through.exact,
			)];
			return Routes::new(
				self.root.clone(),
				cursors,
				state,
				self.stats.clone(),
				&self.shared,
				self.timers.clone(),
			);
		}

		// Otherwise the consumer's own cursor, minus the mounted and excluded subtrees,
		// plus one cursor per mount beneath the root it may discover, presenting under it.
		// A lookup reads only what covers its root, which no mount beneath it does.
		let heads = heads(&self.scope.allowed);
		let mut holes = self.scope.holes(None).unwrap_or_default();
		let mut cursors = Vec::new();
		for mount in self.scope.mounts.iter().filter(|_| !lookup) {
			let Some(under) = mount.at.strip_prefix(&self.root) else {
				continue;
			};
			holes.push(mount.at.clone());
			let Some(through) = self.scope.through(mount) else {
				continue;
			};
			let allowed = through.allowed;
			// Hidden at the mount point means hidden throughout: the dot segment is above
			// everything the mount holds. A top-up feed's rule moves onto the target.
			if allowed.is_empty()
				|| !(self.hidden.include
					|| !hides(
						self.hidden.from.as_ref().map(std::slice::from_ref).unwrap_or(&heads),
						&mount.at,
					)) {
				continue;
			}
			cursors.push(cursor(
				mount.target.clone(),
				allowed,
				self.hidden.translate(mount),
				Some(mount),
				under.clone(),
				through.holes,
				through.exact,
			));
		}
		cursors.insert(
			0,
			cursor(
				self.root.clone(),
				self.scope.allowed.clone(),
				self.hidden.clone(),
				None,
				Path::default(),
				holes,
				self.scope.exact.clone(),
			),
		);
		Routes::new(
			self.root.clone(),
			cursors,
			state,
			self.stats.clone(),
			&self.shared,
			self.timers.clone(),
		)
	}

	/// Returns a cheap duplicate of this read handle.
	pub fn consume(&self) -> Self {
		self.clone()
	}

	/// The newest broadcast published on this origin at exactly `path`, if any.
	/// Test-only: a request goes through the table like any other.
	#[cfg(test)]
	pub(crate) fn get_broadcast(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Option<broadcast::Consumer> {
		let full = self.root.join(&path::convert::<Error>(path).ok()?).ok()?;
		if !self.scope.permits(&full) {
			return None;
		}
		let full = self.scope.resolve(&full)?;
		let table = self.shared.lock();
		(table.routes.node(&full).into_iter())
			.flat_map(|entries| entries.iter())
			.filter(|entry| entry.local)
			.min_by_key(|entry| (entry.lane.above, route_order(&entry.prefix, entry)))
			.and_then(|entry| entry.source.clone())
	}

	/// Follow the announcements of the routes covering `path`, reduced to the one serving it.
	///
	/// [`Self::follow`] resolves each identity this reports, and [`Self::request`] concludes
	/// absence from its sync. Fails with `Error::Stream(StreamError::Unauthorized)` when this consumer's scope can
	/// never cover the path.
	pub(crate) fn path_routes(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Follow, Error> {
		let path = path::convert(path)?;

		// On a consumer limited to `foo/specific`, no route can ever cover `foo`.
		let root = self.root.join(&path)?;
		nameable(&root)?;
		// The join is bounded in bytes only, and the interest it registers must encode.
		if crate::path::wire_depth(&root) > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		if !self.scope.permits(&root) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}

		// Rooted at the path, so every claim covering it presents at the root, ranked as one
		// answer the way a request ranks them, wherever each claim is filed. The lookup sees
		// only those claims (see `TableCursor::lookup`): the rest of the origin never wakes
		// it, and a route claiming only paths beneath it (a scoped dynamic at the same
		// prefix) never masks the one that serves it, just as a request skips it.
		let consumer = Consumer { root, ..self.clone() };

		// Untagged: this is a lookup, not egress announce forwarding, so it must not drive
		// the announce guards. Hiding narrows discovery, not lookup, so a hidden path
		// follows like any other.
		let announced = consumer.untagged().with_hidden(true).covering().listing(true);
		Ok(Follow::new(announced))
	}

	/// A resolution that already failed with `err`.
	fn failed(&self, err: Error) -> Requesting {
		let mut request = self.routing(Path::empty(), None);
		request.request = Some(Lookup::failed(err));
		request
	}

	/// Wait for `identity` to stop serving `path`, as a request `pinned` to it or not would
	/// resolve it; see [`Moved`].
	pub(in crate::model) fn moved(&self, path: Path, identity: Identity, pinned: bool) -> Moved {
		Moved {
			consumer: self.clone(),
			path,
			identity,
			pinned,
			watch: None,
		}
	}

	/// Resolve a routed identity, returning a selected handler's refusal directly.
	pub(in crate::model) fn routing(&self, path: Path, identity: Option<Identity>) -> Requesting {
		// The scope keeps narrower permissions intact: if the whole path is not
		// reachable, no route can ever cover it, so bail rather than loop forever.
		let request = match self.root.join(&path) {
			Ok(named) if self.scope.permits(&named) => None,
			Ok(_) => Some(Lookup::failed(Error::Stream(crate::StreamError::Unauthorized))),
			Err(err) => Some(Lookup::failed(err.into())),
		};
		Requesting {
			consumer: self.clone(),
			path,
			interest: None,
			watch: None,
			request,
			identity,
			discovery: None,
			routed: false,
		}
	}

	/// Follow the broadcast at `path` across the identities that serve it.
	///
	/// The first [`poll_available`](Following::poll_available) resolves the identity serving the path
	/// once one is announced and, unless pinned, covering sessions have delivered their initial
	/// announcements. It retries route churn but returns a selected handler's refusal;
	/// the call after a refusal waits for the serving route to change. Each later call returns
	/// another identity taking over, or `None` once the path goes offline, then whatever serves
	/// it next, even the same identity. Drop what was read from the previous broadcast then:
	/// its tracks end with an error once its routes go. Another route of the same identity,
	/// or another epoch of it, is not a change.
	///
	/// Only this origin's own routes count, so the first broadcast may be a shorter covering
	/// one if a path learned elsewhere is not installed here yet; see [`request`](Self::request).
	///
	/// Pass an owned [`Identity`] to follow only that stream: another one taking over ends
	/// it, and the identity is handed out again when it serves the path again. Fails with
	/// `Error::Stream(StreamError::Unauthorized)` when this consumer's scope can never cover the path, and with
	/// [`path::Error::Wildcard`] when it holds a `*`.
	pub fn follow(
		&self,
		path: impl TryInto<Path, Error: Into<Error>>,
		identity: impl Into<Option<Identity>>,
	) -> Result<Following, Error> {
		let path = path::convert(path)?;
		let routes = self.path_routes(&path)?;
		Ok(Following::new(self.clone(), path, identity.into(), routes))
	}

	/// Returns a consumer rooted at `root` and restricted to `prefixes`, each covering
	/// its whole subtree.
	///
	/// `root` is relative to this consumer's root, and `prefixes` are relative to
	/// the new root. Returns `Error::Stream(StreamError::Unauthorized)` when the requested scope has
	/// no overlap with this consumer's scope, or [`Error::BoundsExceeded`] when
	/// rooting the prefixes would exceed the path limit or the root holds a `*`.
	pub fn scope(&self, root: impl TryInto<Path, Error: Into<Error>>, prefixes: &Prefixes) -> Result<Consumer, Error> {
		let root = self.root.join(&path::convert(root)?)?;
		let rooted = prefixes.rooted(root.as_str()).map_err(|_| BoundsExceeded)?;
		let scope = self
			.scope
			.narrow(&rooted)
			.ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
		Ok(Consumer {
			scope,
			root,
			..self.clone()
		})
	}

	/// Returns a consumer rooted at `root` and restricted to exactly `paths`: each one
	/// itself, but nothing beneath it unless that is in `paths` too.
	///
	/// As [`scope`](Self::scope), but a broadcast at `paths[i]/rest` is neither listed by
	/// [`announced`](Self::announced) nor resolved by [`request`](Self::request) or
	/// [`follow`](Self::follow), which fail with `Error::Stream(StreamError::Unauthorized)`.
	/// A route covering a path, such as a claim above it, still serves it. Only local
	/// filtering: [`allowed`](Self::allowed) reports each path as a prefix, and so does what a
	/// session asks its peer about. Returns `Error::Stream(StreamError::Unauthorized)` when this
	/// consumer reaches none of `paths`, [`Error::BoundsExceeded`] when a rooted path exceeds the
	/// path limit, and [`path::Error::Wildcard`] when `root` or a path holds a `*`.
	pub fn scope_exact(&self, root: impl TryInto<Path, Error: Into<Error>>, paths: &[Path]) -> Result<Consumer, Error> {
		let (root, scope) = scope_exact(&self.root, &self.scope, root, paths)?;
		Ok(Consumer {
			scope,
			root,
			..self.clone()
		})
	}

	/// Resolve a broadcast by exact path, optionally pinning its [`Identity`].
	///
	/// Returns a [`kio::Pending`] future, mirroring
	/// [`track::Consumer::fetch_group`](track::Consumer::fetch_group). Every
	/// path resolves through a front the origin's [`Driver`] runs: the request
	/// mints one or joins the one already serving the path, and the front picks
	/// one identity's route covering it and materializes it, from the broadcast itself
	/// or from the peer that announced the route. The order is the most specific prefix,
	/// then, within one identity, only its highest epoch is eligible, cheaper or not.
	/// Among identities it is the preferred link ([`Producer::with_priority`]), then
	/// the cheapest, then a broadcast published on this origin, then the shortest hop
	/// chain, then a hash of the identity and the path, which every relay agrees on and
	/// which spreads a pool's paths over its hosts. An origin with [`Config::standby`] on
	/// passes over an identity it found silent at the path for the one it found live there:
	/// an unpinned request resolves the live one, while the claims this origin forwards keep
	/// the order above.
	///
	/// When its serving source dies or a better route of the same identity appears,
	/// including a higher epoch, the front switches to it, invisibly to subscribers: the
	/// identity promises one continuous key space. Its routes retracting with no
	/// replacement ends the broadcast, and the next request re-serves the path;
	/// tracks already in flight carry on to their own end. The broadcast also ends
	/// once no handle holds it and none of its tracks has been read for a linger,
	/// and the next request re-serves the path then too.
	///
	/// Another identity winning the path leaves the broadcast to its readers until its
	/// routes go, while the next request resolves the winner on a fresh broadcast.
	/// [`Consumer::routes`] reports that as [`RouteKind::Restart`], and
	/// [`Self::follow`] yields the next broadcast.
	///
	/// A job's exact route ([`Request::route`]) carries its own identity. On this origin, a
	/// request waiting on the job's claim resolves onto the job once its route announces.
	/// Through a peer's claim, the request resolves the claim's broadcast instead, which is
	/// reset once the job's route announces: read an on-demand job across a session with
	/// [`Self::follow`].
	///
	/// Pass an owned [`Identity`] to refuse a different stream, both when requesting
	/// and when an asynchronous answer resolves. `None` leaves lookup unpinned.
	///
	/// The request owns discovery for its path and retries when its covering routes change.
	/// Before each lookup, an unpinned request waits for every session covering the path
	/// to deliver its initial announcements (see [`Routes::poll_synced`]). This lets cheaper
	/// peer routes compete before a local claim can accept or refuse. On a cold path this
	/// can cost a round trip even for a local broadcast. A pinned request or one with no
	/// pending announcements asks at once. Sessions answering a peer report what they hold.
	///
	/// It reports [`StreamError::Unroutable`](crate::StreamError::Unroutable) once discovery has synced without a covering route
	/// for the requested identity. A selected handler's explicit refusal is returned as-is.
	/// A broadcast resolved through a discovered route keeps
	/// its path watched until dropped; no separate announcement watcher is needed.
	/// A route claims capability, not inventory: resolving a covered path
	/// succeeds optimistically, and a path that names nothing surfaces as
	/// `Error::Stream(StreamError::NotFound)` on its tracks instead.
	///
	/// Only this origin's own routes count, and a relay's peer may hear a route announced
	/// just before the relay's origin installs it. A request made in that gap reports
	/// `Unroutable`, or resolves a broadcast already covering the path from a shorter
	/// prefix, whose tracks then fail with a final `NotFound`. When the path was learned
	/// from a peer or another origin, wait for its route on this origin's
	/// [`routes`](Self::routes) before requesting, using [`with_hidden`](Self::with_hidden)
	/// if the path is hidden.
	pub fn request(
		&self,
		path: impl TryInto<Path, Error: Into<Error>>,
		identity: impl Into<Option<Identity>>,
	) -> kio::Pending<Requesting> {
		let path = match path::convert(path) {
			Ok(path) => path,
			Err(err) => return kio::Pending::new(self.failed(err)),
		};
		let mut routing = self.routing(path.clone(), identity.into());
		match self.path_routes(&path) {
			// Ask at creation unless an unpinned request still needs the initial routes.
			Ok(discovery) if routing.identity.is_some() || discovery.sources_synced() => {
				routing.discovery = Some(discovery);
				if let Some(resolved) = self.root.join(&path).ok().and_then(|named| self.scope.resolve(&named)) {
					let mut table = self.shared.lock();
					let watch = table.watch(&self.shared, &resolved);
					let seen = watch.seen();
					drop(table);
					routing.watch = Some((watch, seen));
				}
				routing.request = Some(self.lookup_inner(path, routing.identity.as_ref(), false).into_inner());
			}
			Ok(discovery) => routing.discovery = Some(discovery),
			Err(err) => routing.request = Some(Lookup::failed(err)),
		}
		kio::Pending::new(routing)
	}

	/// The routes as they stand now, without discovery or retry: what a session answers a
	/// peer's request with. Even on a wire without identities, the peer associates
	/// the answer with the claim. A job's bytes must never race its announcement
	/// onto that subscription.
	///
	/// Fails with `NotFound`, which the peer never asks again, when the claim it asked is a
	/// broadcast published here above `path` and nothing nearer serves `path`. Any other miss is
	/// `Unroutable`, so the peer resolves the path anew once its routes move.
	#[cfg(any(test, feature = "async"))]
	pub(crate) fn lookup(&self, path: Path, identity: Option<&Identity>) -> kio::Pending<Lookup> {
		self.lookup_inner(path, identity, true)
	}

	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(super) fn lookup_inner(&self, path: Path, identity: Option<&Identity>, serving: bool) -> kio::Pending<Lookup> {
		// The path as this handle names it, absolute: what its scope authorizes and
		// what its egress is counted under, so a read through a mount bills where
		// the reader asked.
		let named = match self.root.join(&path) {
			Ok(named) => named,
			Err(err) => return kio::Pending::new(Lookup::failed(err.into())),
		};
		// Nothing can be published under such a name, so a request for one never reaches a claim,
		// whose handler could only fail to answer it.
		if publish_path(&named).is_err() {
			return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unroutable)));
		}
		// The resolved handle is named by what *this* cursor asked for, not by the absolute
		// path: a rooted cursor cannot name anything above its own root, so that is what a
		// catalog it reads may reference.
		let requested = path;

		// Routes only cover paths within this consumer's scope.
		if !self.scope.permits(&named) {
			return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unauthorized)));
		}

		// Key requests by the absolute path on the origin, past any mount, so scoped,
		// rooted, and mounted consumers and handlers agree on the same entry and front.
		let Some(absolute) = self.scope.resolve(&named) else {
			return kio::Pending::new(Lookup::failed(BoundsExceeded.into()));
		};

		let mut state = self.shared.lock();

		// The origin's driver dropped: nothing will ever serve this.
		if state.closed {
			return kio::Pending::new(Lookup::failed(Error::Closed));
		}

		// A relay's front outlives the routes it was minted under, and may later switch to one
		// through that relay, so it keeps the exclusion from the start.
		// Ordinary viewers still share a front.
		let horizon = match self.link {
			Link::Local => self.horizon.effective(&state.routes, &absolute),
			Link::Peer | Link::Upstream => Horizon {
				max_hops: None,
				exclude: self.horizon.exclude.filter(|peer| *peer != Hop::UNKNOWN),
				..self.horizon
			},
		};

		let miss = |state: &OriginState| {
			// A local request keeps `Unroutable`, which a follower waits out for the path to appear.
			Error::Stream(match serving && state.routes.absent(&absolute, horizon, identity) {
				true => crate::StreamError::NotFound,
				false => crate::StreamError::Unroutable,
			})
		};

		// Nothing serves the path: no announced broadcast and no served route.
		// Checked before joining a front, so a front still draining after its
		// route retracted takes no newcomers.
		let Some((winner, winning)) = state
			.best_route(&absolute, horizon, &HashSet::new(), |_| true)
			.map(|best| (best.identity.clone(), best.epoch))
		else {
			return kio::Pending::new(Lookup::failed(miss(&state)));
		};
		// A request naming another identity than the winner follows that identity's own
		// routes: every hop resolves the identity the first one chose.
		let pin = identity.filter(|identity| **identity != winner).cloned();
		let (best, epoch) = match &pin {
			None => (winner, winning),
			Some(pin) => match state.routes.best_of(&absolute, horizon, &HashSet::new(), pin) {
				// An application claim refuses a pin to it while a broadcast this origin publishes
				// wins the path origin-wide, whatever this consumer's horizon shows (see
				// [`Claim::poll_requested`]), so the request joins no front still holding an answer
				// the claim gave before. That refusal is the claim's verdict, not a route miss.
				Some(entry)
					if entry.server.as_ref().is_some_and(|server| server.lock().publishing)
						&& publishes(&state, &absolute, pin) =>
				{
					return kio::Pending::new(Lookup::refused());
				}
				Some(entry) => (pin.clone(), entry.epoch),
				None => return kio::Pending::new(Lookup::failed(miss(&state))),
			},
		};

		let egress = Egress {
			session: self.stats.clone(),
			named,
		};

		// Pin the answer, not the shared front: a local requester on the same
		// front can still follow a claim onto its job.
		let answer = (serving || identity.is_some()).then(|| best.clone());

		// Join the live front for this path and horizon, if any: its watcher
		// resolves (or already resolved) the request channel with its verdict, so
		// repeat requests share one upstream subscription. A front resolved on
		// another identity stays only for the subscriptions already on it, so a new
		// request mints a fresh front for the winner rather than join the old one. So
		// does a front still resolving one the table has since beaten: it may already
		// hold that identity's source, and hand this request an identity it saw lose. So
		// does a front serving an older epoch of the winner: it moves its readers onto the
		// newer one, but an older epoch never stands in for a newer one that has yet to
		// answer. Nor does a front still resolving an older epoch: that epoch's answer may
		// already have passed its check and be on its way to resolving it.
		let key = (absolute.clone(), horizon, pin.clone());
		if let Some(front) = state.fronts.get(&key) {
			let current = match &*front.request.read() {
				PendingFront::Selected(token) | PendingFront::Serving(token) => token.0 == best && token.1 == epoch,
				PendingFront::Detached(_) | PendingFront::Failed { .. } => false,
			};
			// Held from here on, so the front cannot retire under this requester. A
			// retiring front closes atomically with this mint: found closed, it is
			// ending, and the request mints a fresh one instead.
			let held = current
				.then(|| front.broadcast.consume())
				.filter(|held| !held.is_closed());
			if let Some(held) = held {
				let pending = Lookup::queued(front.request.consume(), held)
					.with_path(requested)
					.with_egress(egress)
					.with_identity(answer);
				return kio::Pending::new(pending);
			}
			state.fronts.remove(&key);
		}

		// A route covers the path: mint the front and hand its watcher the
		// request. The watcher materializes the path from the best covering
		// route, resolves the channel, and switches the front between routes for
		// as long as one serves.
		let broadcast = broadcast::Producer::front(broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: absolute.clone(),
			identity: None,
			// A front reads its routes' copies, so it writes no frames of its own.
			frames: Default::default(),
			edges: Default::default(),
		});
		let request = kio::Producer::new(PendingFront::Selected(Incarnation(best, epoch)));
		let consumer = request.consume();
		// The front starts held by this request; see [`Front::new`].
		let held = broadcast.consume();
		let watch = state.watch(&self.shared, &absolute);
		state.fronts.insert(
			key,
			RemoteFront {
				request: request.clone(),
				broadcast: held.weak(),
			},
		);
		// Released before the push: a set whose handles are gone drops the task,
		// and the `Watch` it carries unregisters under this same lock.
		drop(state);
		self.tasks.push(FrontServeRun::new(
			FrontTask {
				shared: self.shared.clone(),
				broadcast,
				path: absolute,
				horizon,
				pin,
				watch,
				request,
				timers: self.timers.clone(),
			},
			self.tasks.clone(),
		));
		kio::Pending::new(
			Lookup::queued(consumer, held)
				.with_path(requested)
				.with_egress(egress)
				.with_identity(answer),
		)
	}

	/// Returns the prefix that is automatically stripped from all paths.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// The prefixes this consumer may reach, relative to its root. With exact paths (see
	/// [`scope_exact`](Self::scope_exact)), these are the prefixes naming them, and only the paths
	/// themselves are reachable.
	pub fn allowed(&self) -> Prefixes {
		self.scope.relative(&self.root)
	}

	/// Converts a relative path to an absolute path.
	pub fn absolute(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(path)?)?)
	}
}
