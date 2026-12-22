use super::*;

/// Selects sources for paths missing from an origin's route table.
///
/// A selection publishes content under the requested path for every reader sharing
/// the lookup. For per-viewer source grants use [Consumer::with_unlisted], which
/// handles session misses before the shared resolver.
#[derive(Clone)]
pub struct Resolver(Arc<dyn Fn(Request<Missing>) + Send + Sync + RefUnwindSafe>);

impl fmt::Debug for Resolver {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Resolver").finish_non_exhaustive()
	}
}

impl Resolver {
	/// Handle misses outside the table lock. Hand the request to another task for asynchronous
	/// resolution. Dropping it refuses the request. Never block the origin driver.
	pub fn new(handler: impl Fn(Request<Missing>) + Send + Sync + RefUnwindSafe + 'static) -> Self {
		Self(Arc::new(handler))
	}
}

#[derive(Clone)]
pub(super) enum Answer {
	Source(broadcast::Consumer, Identity),
	Rejected(Error),
	#[cfg(feature = "async")]
	Disconnected(Error),
}

/// A route lookup shared by readers with the same forwarding constraints.
pub struct Missing {
	#[cfg(feature = "async")]
	origin: OriginId,
	path: Path,
	identity: Option<Identity>,
	horizon: Horizon,
	#[cfg(feature = "async")]
	pool: cache::Pool,
	answer: kio::Producer<Option<Answer>>,
}

impl Request<Missing> {
	/// The absolute path after applying mounts.
	pub fn path(&self) -> &Path {
		&self.0.path
	}

	/// The requested identity, including the identity already serving existing readers.
	pub fn identity(&self) -> Option<&Identity> {
		self.0.identity.as_ref()
	}

	/// The forwarding node requested by the peer, if any.
	pub fn node(&self) -> Option<crate::NodeId> {
		self.0.horizon.pin.map(|n| n.relay)
	}

	/// The excluded cluster peer. Ordinary viewers share a lookup with no exclusion.
	pub fn exclude(&self) -> Option<crate::NodeId> {
		self.0.horizon.exclude.and_then(|hop| crate::NodeId::new(hop.id()))
	}

	/// Whether this view accepts only locally published broadcasts.
	pub fn local(&self) -> bool {
		self.0.horizon.local
	}

	/// Whether the request arrived on an upstream link.
	pub fn upstream(&self) -> bool {
		self.0.horizon.upstream
	}

	/// Serve a local publication. Use one identity for one continuous stream across all its replicas.
	pub fn serve_local(self, broadcast: impl Consume<broadcast::Consumer>, identity: Identity) {
		if self.node().is_some() || self.identity().is_some_and(|pin| pin != &identity) {
			self.reject(Error::Stream(crate::StreamError::Unroutable));
			return;
		}
		self.answer(Answer::Source(broadcast.consume(), identity));
	}

	/// Forward to a session serving this identity without discovering its routes.
	/// The caller must keep the session open and bind the path to this stream.
	/// A session also publishing from this origin must use [Link::Peer] so it
	/// has its own excluded view. Local-only and upstream views cannot forward.
	/// A peer view refuses a target whose SETUP is still pending. If a replacement
	/// session has already closed, existing readers wait for [Producer::reroute]
	/// or a matching table route.
	#[cfg(feature = "async")]
	pub fn forward(self, session: &crate::Session, path: Path, identity: Identity) {
		if self.local()
			|| self.upstream()
			|| session.publishes_locally(self.0.origin)
			|| self.exclude().is_some_and(|peer| session.excludes_peer(peer))
			|| self.0.horizon.ingress == Some(session.peer_node())
			|| self.identity().is_some_and(|pin| pin != &identity)
		{
			self.reject(Error::Stream(crate::StreamError::Unroutable));
			return;
		}
		let result = session.routed(path, identity.clone(), self.0.horizon.pin, self.0.pool.clone());
		self.answer(match result {
			Ok(source) => Answer::Source(source, identity),
			Err(err) if session.direct_closed() => Answer::Disconnected(err),
			Err(err) => Answer::Rejected(err),
		});
	}

	/// Refuse this lookup.
	pub fn reject(self, err: Error) {
		self.answer(Answer::Rejected(err));
	}

	fn answer(self, result: Answer) {
		if let Ok(mut pending) = self.0.answer.write() {
			*pending = Some(result);
		}
	}

	/// Ready once the front no longer needs this answer.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0.answer.poll_wanted_changed(waiter, true).map(|_| ())
	}
}

impl Producer {
	/// Reconsider the resolver's selection at this path, including while its source is live.
	pub fn reroute(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<(), Error> {
		let name = self.absolute(path)?;
		if !self.scope.permits(&name) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		let path = self.scope.resolve(&name).ok_or(BoundsExceeded)?;
		let table = self.shared.lock();
		if table.closed {
			return Err(Error::Closed);
		}
		if let (_, Some(node)) = table.routes.split(&path) {
			for (_, watch) in &node.watches {
				if let WatchProducer::Changes(watch) = watch
					&& let Ok(mut state) = watch.write()
				{
					state.reroute += 1;
					state.generation += 1;
				}
			}
		}
		Ok(())
	}
}

pub(super) enum Fallback {
	TableOnly,
	Idle,
	Selected(u64),
	Pending {
		route: u64,
		answer: kio::Consumer<Option<Answer>>,
	},
	/// The directory still pointed at a dead replica. Keep the request outstanding
	/// until a new selection is possible, without repeatedly asking the same resolver.
	Waiting(u64),
}

impl Fallback {
	pub(super) fn serving(&self, token: Incarnation) -> PendingFront {
		match self {
			Self::Selected(_) => PendingFront::Fallback(token),
			_ => PendingFront::Serving(token),
		}
	}
}

impl FrontServe {
	pub(super) fn resolve_missing(&mut self, route: u64) {
		let answer = kio::Producer::default();
		self.fallback = Fallback::Pending {
			route,
			answer: answer.consume(),
		};
		let state = self.shared.read();
		let resolver = state.resolver.clone().expect("resolver candidate");
		#[cfg(feature = "async")]
		let origin = state.id;
		drop(state);
		(resolver.0)(Request(Missing {
			#[cfg(feature = "async")]
			origin,
			path: self.path.clone(),
			horizon: self.horizon,
			identity: self.resolved.clone().or_else(|| self.pin.clone()),
			#[cfg(feature = "async")]
			pool: self.broadcast.info().pool.clone(),
			answer,
		}));
	}
}
