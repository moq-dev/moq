//! Origin driver task runner and relay route-table inspection.

use super::*;

/// Drives origin lifecycle work and cache expiration with caller-supplied time.
///
/// Returned by [`Producer::new`]. Poll on external activity or at the deadline
/// it returns, supplying nondecreasing instants. RouteInfo changes, track serving, linger,
/// failover, and teardown run here; the route table and announce cursors update
/// synchronously when a route is announced or retracted.
///
/// It holds no [`Producer`] clone, so it never keeps the origin alive. It
/// finishes once every owner is gone: each [`Producer`] clone and [`Route`]. Read handles ([`Consumer`], [`Routes`])
/// are not owners. Dropping it aborts active fronts, rejects pending requests,
/// ends announcements, and makes subsequent producer mutations fail with
/// [`Error::Closed`].
/// `moq_tokio::origin::spawn` handles construction and driving for Tokio callers.
#[must_use = "poll the driver or the origin makes no progress"]
pub struct Driver {
	pub(super) state: DriverState,
	// Shared by this origin's lifecycle tasks; advanced only when polled.
	pub(super) timers: Deadlines,
	// The cache pool this origin's groups charge into, swept on a wall-clock
	// cadence so its idle window binds a track whose publisher stopped writing, and
	// collected at its reads' wall-clock deadlines.
	pub(super) pool: cache::Pool,
}

/// Lifecycle work and the state it tears down.
pub(super) struct DriverState {
	/// The front drivers: producers submit, this polls.
	pub(super) set: TaskSet,
	/// The route table, announce cursors, and the remotely-served fronts, for
	/// ending everything on drop.
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	/// Cached completion so a poll after `Ready` doesn't re-poll the drained set.
	pub(super) done: bool,
}

/// Read-only access to the relay's route table. Holds no producer or discovery interest.
#[cfg(feature = "_relay")]
#[derive(Clone)]
pub struct Inspection(kio::Shared<SendCell<OriginState>>);

/// One live advertisement and its local attribution, never its credential.
#[cfg(feature = "_relay")]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Provenance {
	/// Entry key in this origin.
	pub id: u64,
	/// Absolute advertised prefix.
	pub prefix: Path,
	/// Advertised stream.
	pub identity: Identity,
	/// Stream and epoch.
	pub incarnation: Incarnation,
	/// How this route entered the origin.
	pub link: Link,
	/// The local node id assigned to the announcing session, including a client.
	pub session: Option<crate::NodeId>,
	/// The registration of the announcing session, if observed by a relay.
	pub registration: Option<u64>,
	/// Whether the advertiser reports a reachable source.
	pub available: bool,
}

#[cfg(feature = "_relay")]
impl Inspection {
	// A fresh handle per accepted connection, shared by its two origin directions and
	// the session. Announcements can precede the embedder registering supervision.
	#[cfg(feature = "async")]
	pub(crate) fn connection(
		publish: Option<&Consumer>,
		subscribe: Option<&Producer>,
	) -> Option<Arc<stats::Observation>> {
		let changes = publish
			.and_then(|origin| origin.shared.read().changes.clone())
			.or_else(|| subscribe.and_then(|origin| origin.shared.read().changes.clone()))?;
		Some(Arc::new(stats::Observation::new(changes)))
	}

	/// Enable invalidations for every route change, including standby changes.
	pub fn changes(&self) -> stats::Changes {
		let mut shared = self.0.lock();
		let changes = shared.changes.get_or_insert_with(stats::Changes::new).clone();
		if shared.closed {
			changes.close();
		}
		changes
	}

	/// Copy the inventory in one traversal. Ranking needs a concrete request path.
	pub fn inventory(&self) -> Vec<Provenance> {
		self.inventory_prefix(&Path::empty())
	}

	/// Live advertisements filed at, above or below an absolute prefix, without ranking.
	pub fn inventory_prefix(&self, prefix: &Path) -> Vec<Provenance> {
		let shared = self.0.read();
		let mut out = Vec::new();
		if !shared.closed {
			let (above, subtree) = shared.routes.split(prefix);
			let mut collect = |node: &RouteNode| {
				out.extend(node.entries.iter().filter(|entry| entry.live()).map(Provenance::from));
			};
			above.into_iter().for_each(&mut collect);
			if let Some(node) = subtree {
				node.walk(&mut collect);
			}
		}
		out
	}

	/// Selected entry id and all live advertisements serving this absolute path.
	pub fn routes(&self, path: &Path) -> (Option<u64>, Vec<Provenance>) {
		let shared = self.0.read();
		if shared.closed {
			return (None, Vec::new());
		}
		let routes = &shared.routes;
		let selected = routes
			.best_route(path, Horizon::default(), &HashSet::new(), |_| true)
			.map(|best| best.id);
		let entries = routes
			.covering(path)
			.filter(|entry| entry.live() && entry.authorizes(path) && entry.serves(path))
			.map(Provenance::from)
			.collect();
		(selected, entries)
	}
}

#[cfg(feature = "_relay")]
impl From<&RouteEntry> for Provenance {
	fn from(entry: &RouteEntry) -> Self {
		Self {
			id: entry.id,
			prefix: entry.prefix.clone(),
			identity: entry.identity.clone(),
			incarnation: Incarnation(entry.identity.clone(), entry.epoch),
			link: entry.link,
			session: entry.peer_node,
			registration: entry
				.registration
				.as_ref()
				.and_then(|observation| observation.id.get().copied()),
			available: entry.available,
		}
	}
}

impl Driver {
	/// Inspect this origin without holding it open.
	#[cfg(feature = "_relay")]
	pub fn inspection(&self) -> Inspection {
		Inspection(self.state.shared.clone())
	}

	/// Process ready origin work using caller-supplied monotonic time.
	///
	/// See [`crate::clock::Driver`] for the contract. Finishes with
	/// [`Error::Closed`] once every owner (a [`Producer`] clone or [`Route`]) has dropped and the remaining lifecycle work
	/// has drained.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		waiter.batch(|| {
			self.timers.advance(now);
			let result = self.state.poll(waiter);
			let gc = self.pool.poll(now, waiter);
			if result.is_ready() {
				return Err(Error::Closed);
			}
			Ok(self.timers.park(waiter).into_iter().chain(gc).min())
		})
	}
}

impl crate::clock::Driver for Driver {
	fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		self.poll(now, waiter)
	}
}

/// What an origin holds on behalf of its sessions and readers, for the session fuzz target's
/// leak check.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Footprint {
	tasks: usize,
	routes: usize,
	cursors: usize,
	listeners: usize,
	withdrawn: usize,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl Driver {
	/// Count what this origin holds; see [`Footprint`].
	pub(crate) fn footprint(&self) -> Footprint {
		let shared = self.state.shared.lock();
		Footprint {
			tasks: self.state.set.len(),
			routes: shared.routes.entries().count(),
			cursors: shared.cursors.len(),
			listeners: shared.listeners.len(),
			withdrawn: shared.withdrawn.len(),
		}
	}
}

impl DriverState {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Never gates completion: the pool outlives this origin (a relay shares one
		// across every origin), so a sweep that is still due must not keep the driver
		// alive after its lifecycle work has drained.
		if !self.done {
			ready!(self.set.poll(waiter));
			self.done = true;
		}
		Poll::Ready(())
	}

	/// Tear the origin down: cancel the lifecycle work, abort and unpublish every
	/// front, retract every route, end announcement cursors, and reject pending
	/// requests.
	fn teardown(&mut self) {
		// Cancel queued and running lifecycle work first, so no front serves
		// while the table is ended below.
		drop(std::mem::replace(&mut self.set, TaskSet::owned()));

		// Refuse new work and take the pending requests, under the same lock
		// `route` holds across its attach: a concurrent create either
		// finishes before this (the walk below cleans its entry up) or observes
		// `closed` and fails with `Closed`.
		let (servers, cursors, fronts, route_node) = {
			let mut shared = self.shared.lock();
			shared.closed = true;
			#[cfg(feature = "_relay")]
			if let Some(changes) = &shared.changes {
				changes.close();
			}
			// Fronts and parked requesters observe `closed` on their next pass.
			shared.routes.poke_all();
			let servers: Vec<_> = shared
				.routes
				.entries()
				.filter_map(|entry| entry.server.clone())
				.collect();
			let cursors: Vec<_> = shared.cursors.values().map(|cursor| cursor.state.clone()).collect();
			let fronts: Vec<_> = shared.fronts.values().map(|front| front.request.clone()).collect();
			// Sessions stop hearing interests; their queued snapshots release as they drop.
			for listener in &shared.listeners {
				listener.queue.close();
			}
			// The node holds what closed sessions left behind, and each of those holds this
			// state: let go of it, or the two keep each other alive. Dropped outside the
			// lock, since an orphan's release takes it.
			(servers, cursors, fronts, shared.route_node.take())
		};
		drop(route_node);

		// Reject requesters still parked on a remote front's channel: its watcher
		// was cancelled above and will never resolve them.
		for producer in fronts {
			if let Ok(mut request) = producer.write()
				&& matches!(*request, PendingFront::Selected(_))
			{
				*request = PendingFront::Failed {
					error: Error::Closed,
					refused: false,
				};
			}
		}
		// Reject every pending route request, including those already handed to a
		// handler: the teardown is terminal, so a handler resolving late must not
		// beat it (resolution is first-write-wins).
		for server in servers {
			let released = {
				let mut server = server.lock();
				server.closed = true;
				server.requests.drain_all()
			};
			for producer in released {
				if let Ok(mut request) = producer.write() {
					request.resolved.get_or_insert(Err(Error::Closed));
				}
			}
		}

		// End the announce cursors: each drains its pending updates, then reports
		// the end. Registrations stay (the cursors remove themselves on drop). A
		// snapshot still in flight is released like a landing, owing what is queued.
		for state in cursors {
			if let Ok(mut state) = state.write() {
				state.end();
				if state.waiting.swap(0, Ordering::Relaxed) > 0 {
					state.owe();
				}
			}
		}
	}
}

impl Drop for DriverState {
	fn drop(&mut self) {
		self.teardown();
	}
}
