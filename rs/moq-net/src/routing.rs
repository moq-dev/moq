//! Pluggable per-request broadcast routing.
//!
//! Decouples [`origin`] front resolution, hop-by-hop caching, N-to-1 fan-out,
//! and live track failover (`Front` / `resume`) from mesh gossip (`kixel_net::route::Node`).
//!
//! Three routing modes share this seam:
//! - `SingleSessionRouter` (requires the `async` feature): forwards requests directly over
//!   one `Session` via `Session::consume_broadcast` without waiting for announcements or
//!   discovery.
//! - Custom [`Router`] implementations: embedders or regional CDNs supply per-request
//!   resolution (static, regional, directory-backed, or control-plane-driven) with zero
//!   relay-to-relay gossip, while retaining caching, fan-out, and seamless track splicing
//!   when a [`RouteWatch`] yields a new [`ResolvedRoute`] for the same [`Identity`].
//! - [`KixelRouter`]: adapts an [`origin::Consumer`] backed by `kixel_net::route::Node`
//!   into the same [`Router`] interface.

use std::{
	fmt,
	task::{Poll, ready},
};

use crate::{Error, Identity, NodeId, Path, broadcast, origin};

pub use kixel_net::route::NodeName;

/// Context for resolving a single broadcast path through a [`Router`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteRequest {
	/// The absolute broadcast path being requested.
	pub path: Path,
	/// Pinned content identity, when the caller requires a specific broadcast stream.
	pub identity: Option<Identity>,
	/// Pinned claiming node, when a downstream request named one.
	pub pinned_node: Option<NodeName>,
	/// Peer node to exclude from routing to prevent forwarding loops.
	///
	/// Populated when [`Router::excludes_peer`] returns `true` for the requesting peer.
	pub exclude_peer: Option<NodeId>,
}

impl RouteRequest {
	/// Build a route request for `path` with no pin or peer exclusion.
	pub fn new(path: Path) -> Self {
		Self {
			path,
			identity: None,
			pinned_node: None,
			exclude_peer: None,
		}
	}

	/// Pin the request to a specific broadcast [`Identity`].
	pub fn with_identity(mut self, identity: Identity) -> Self {
		self.identity = Some(identity);
		self
	}

	/// Pin the request to a specific claiming [`NodeName`].
	pub fn with_pinned_node(mut self, node: NodeName) -> Self {
		self.pinned_node = Some(node);
		self
	}

	/// Exclude routes passing through `peer` to prevent forwarding loops.
	pub fn with_exclude_peer(mut self, peer: NodeId) -> Self {
		self.exclude_peer = Some(peer);
		self
	}
}

/// A resolved broadcast source returned by a [`RouteWatch`].
///
/// A front treats a route with a new [`id`](Self::id) or a higher [`epoch`](Self::epoch) as
/// a replacement: with the same [`identity`](Self::identity), it switches to the new
/// [`source`](Self::source) and splices live tracks seamlessly across the switch.
#[derive(Clone)]
#[non_exhaustive]
pub struct ResolvedRoute {
	/// Unique identifier for this route candidate within its [`RouteWatch`].
	///
	/// Changing `id`, or `epoch` under the same `id`, tells the front to switch to the new
	/// [`source`](Self::source).
	pub id: u64,
	/// Broadcast source serving the requested path.
	pub source: broadcast::Consumer,
	/// Content identity of the broadcast stream.
	///
	/// Routes sharing one `identity` share one continuous key space and splice live tracks
	/// seamlessly across failovers.
	pub identity: Identity,
	/// Incarnation of [`identity`](Self::identity); higher epochs supersede lower ones.
	pub epoch: u64,
	/// Whether this route serves a locally published broadcast.
	pub local: bool,
}

impl ResolvedRoute {
	/// Build a resolved route with `epoch = 0` and `local = false`.
	pub fn new(id: u64, source: broadcast::Consumer, identity: Identity) -> Self {
		Self {
			id,
			source,
			identity,
			epoch: 0,
			local: false,
		}
	}

	/// Set the incarnation epoch of [`identity`](Self::identity).
	pub fn with_epoch(mut self, epoch: u64) -> Self {
		self.epoch = epoch;
		self
	}

	/// Mark whether this route serves a locally published broadcast.
	pub fn with_local(mut self, local: bool) -> Self {
		self.local = local;
		self
	}
}

impl fmt::Debug for ResolvedRoute {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("ResolvedRoute")
			.field("id", &self.id)
			.field("path", &self.source.info().path)
			.field("identity", &self.identity)
			.field("epoch", &self.epoch)
			.field("local", &self.local)
			.finish_non_exhaustive()
	}
}

/// Reactive, poll-driven route watch for one broadcast request.
///
/// Polled by a front whenever it needs the initial route or waits for a route change
/// (failover, epoch bump, retraction, or refusal).
///
/// # Contract
///
/// - Return `Poll::Pending` when the selected route has not changed since the last
///   `Poll::Ready`, registering `waiter` to wake when it changes.
/// - Return `Poll::Ready(Ok(Some(route)))` with the initial route and whenever the selected
///   route changes (for example, a new `id`, `epoch`, or `identity`).
/// - Return `Poll::Ready(Ok(None))` when no route currently covers the request (unroutable
///   or retracted).
/// - Return `Poll::Ready(Err(err))` on an explicit refusal (such as
///   [`StreamError::Unauthorized`](crate::StreamError::Unauthorized) or [`StreamError::NotFound`](crate::StreamError::NotFound)).
pub trait RouteWatch: Send + 'static {
	/// Poll for the initial route or the next route change.
	fn poll_route(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>>;
}

/// Pluggable per-request broadcast router.
///
/// Attached to an origin via [`origin::Config::with_router`]. When a broadcast request finds
/// no local or announced route in the origin's table, the origin asks the router to resolve
/// the path and caches the resulting front for N-to-1 fan-out and failover.
pub trait Router: Send + Sync + 'static {
	/// Start resolving and watching routes for `request`.
	fn resolve(&self, request: RouteRequest) -> Box<dyn RouteWatch>;

	/// Whether `peer` is a candidate upstream for `path` that must be excluded to prevent
	/// forwarding loops.
	///
	/// Returns `false` by default so ordinary viewers with distinct peer IDs share one
	/// cached front for N-to-1 fan-out and `RouteRequest::exclude_peer` stays `None`.
	/// Routers that forward across bidirectional peer links should return `true` for those
	/// peers so each gets an excluded front with `RouteRequest::exclude_peer = Some(peer)`.
	fn excludes_peer(&self, _path: &Path, _peer: NodeId) -> bool {
		false
	}
}

/// Built-in [`Router`] that forwards every request directly over a single
/// [`Session`](crate::Session) without waiting for announcements or discovery.
///
/// The direct wire names no identity or claimant, so a request pinned to a carried
/// (non-minted) [`Identity`] or to a node is unroutable here. The session's own peer, by the node this end assigned
/// it or the one its SETUP declared, is excluded so a request never loops back to it.
#[cfg(feature = "async")]
#[derive(Clone)]
pub struct SingleSessionRouter {
	/// Non-owning, so an origin the session serves can hold this router without keeping the
	/// session open.
	session: crate::session::DirectView,
	root: Path,
}

#[cfg(feature = "async")]
impl fmt::Debug for SingleSessionRouter {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SingleSessionRouter")
			.field("root", &self.root)
			.finish_non_exhaustive()
	}
}

#[cfg(feature = "async")]
impl SingleSessionRouter {
	/// Route requests directly over `session`, without keeping it open: it still closes once
	/// the caller's own handles drop.
	pub fn new(session: &crate::Session) -> Self {
		Self {
			session: session.direct_view(),
			root: Path::default(),
		}
	}

	/// Prepend `root` to every requested broadcast path sent over the session.
	pub fn with_root(mut self, root: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		self.root = crate::path::convert(root)?;
		Ok(self)
	}
}

#[cfg(feature = "async")]
impl Router for SingleSessionRouter {
	fn excludes_peer(&self, _path: &Path, peer: NodeId) -> bool {
		self.session.is_peer(peer)
	}

	fn resolve(&self, request: RouteRequest) -> Box<dyn RouteWatch> {
		if request.exclude_peer.is_some_and(|peer| self.session.is_peer(peer)) {
			return Box::new(ImmediateWatch::new(Ok(None)));
		}
		// The direct wire carries no identity or claimant, so only a minted pin, which names
		// the path rather than a stream, can be answered here: nothing proves a carried one or
		// which node serves it.
		if request.pinned_node.is_some() || request.identity.as_ref().is_some_and(|identity| !identity.is_minted()) {
			return Box::new(ImmediateWatch::new(Ok(None)));
		}
		let path = match self.root.join(&request.path) {
			Ok(path) => path,
			Err(err) => return Box::new(ImmediateWatch::new(Err(err.into()))),
		};
		let source = match self.session.consume_broadcast(path) {
			Ok(source) => source,
			// A session that ended routes nothing; any other failure refuses the request.
			Err(_) if self.session.poll_closed(&kio::Waiter::noop()).is_ready() => {
				return Box::new(ImmediateWatch::new(Ok(None)));
			}
			Err(err) => return Box::new(ImmediateWatch::new(Err(err))),
		};
		let identity = request.identity.unwrap_or_else(crate::identity::minted);
		let route = ResolvedRoute::new(1, source, identity);
		Box::new(SingleSessionWatch {
			session: self.session.clone(),
			state: SingleSessionState::Initial(Some(route)),
		})
	}
}

#[cfg(feature = "async")]
struct SingleSessionWatch {
	session: crate::session::DirectView,
	state: SingleSessionState,
}

#[cfg(feature = "async")]
enum SingleSessionState {
	Initial(Option<ResolvedRoute>),
	Active,
	Ended,
}

#[cfg(feature = "async")]
impl RouteWatch for SingleSessionWatch {
	fn poll_route(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>> {
		match &mut self.state {
			SingleSessionState::Initial(route) => {
				let route = route.take();
				self.state = SingleSessionState::Active;
				Poll::Ready(Ok(route))
			}
			SingleSessionState::Active => {
				let _ = ready!(self.session.poll_closed(waiter));
				self.state = SingleSessionState::Ended;
				Poll::Ready(Ok(None))
			}
			SingleSessionState::Ended => Poll::Pending,
		}
	}
}

/// One-shot [`RouteWatch`] that yields a single result and then parks forever.
struct ImmediateWatch {
	result: Option<Result<Option<ResolvedRoute>, Error>>,
}

impl ImmediateWatch {
	fn new(result: Result<Option<ResolvedRoute>, Error>) -> Self {
		Self { result: Some(result) }
	}
}

impl RouteWatch for ImmediateWatch {
	fn poll_route(&mut self, _waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>> {
		match self.result.take() {
			Some(result) => Poll::Ready(result),
			None => Poll::Pending,
		}
	}
}

/// [`Router`] adapter over an [`origin::Consumer`] backed by `kixel_net::route::Node` and
/// the origin's route table.
///
/// Its routes are never [`local`](ResolvedRoute::local), so a
/// [`local`](origin::Consumer::local) view of the origin it fronts serves none of them.
///
/// Lives in `moq-net` so `kixel-net` never depends on `moq-net`.
#[derive(Clone)]
pub struct KixelRouter {
	origin: origin::Consumer,
}

impl KixelRouter {
	/// Wrap `origin` as a [`Router`].
	pub fn new(origin: origin::Consumer) -> Self {
		Self { origin }
	}
}

impl fmt::Debug for KixelRouter {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("KixelRouter")
			.field("root", self.origin.root())
			.finish_non_exhaustive()
	}
}

impl Router for KixelRouter {
	fn excludes_peer(&self, path: &Path, peer: NodeId) -> bool {
		self.origin.excludes_peer(path, peer)
	}

	fn resolve(&self, request: RouteRequest) -> Box<dyn RouteWatch> {
		let mut consumer = self.origin.clone();
		if let Some(peer) = request.exclude_peer {
			consumer = consumer.excluding(peer.into());
		}
		if let Some(node) = request.pinned_node {
			consumer = consumer.with_node(origin::NodeFilter::Route { node });
		}
		match consumer.follow(request.path, request.identity.clone()) {
			Ok(following) => Box::new(KixelWatch {
				following,
				identity: request.identity,
				next_id: 1,
				progress: KixelProgress::Unanswered,
			}),
			Err(err) => Box::new(ImmediateWatch::new(Err(err))),
		}
	}
}

/// Follows the backing origin's identity serving the path: each identity taking over is a
/// new route, and a source switch within one identity stays inside the backing origin.
struct KixelWatch {
	following: origin::Following,
	identity: Option<Identity>,
	next_id: u64,
	progress: KixelProgress,
}

enum KixelProgress {
	/// Nothing reported yet, so a path nothing announces answers once synced.
	Unanswered,
	Answered,
	/// The backing origin closed; that was reported once and nothing changes after it.
	Ended,
}

impl RouteWatch for KixelWatch {
	fn poll_route(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>> {
		if matches!(self.progress, KixelProgress::Ended) {
			return Poll::Pending;
		}
		let next = match self.following.poll_available(waiter) {
			Poll::Ready(next) => next,
			// Once the backing origin has heard everything, a path it does not serve is
			// unroutable now rather than a wait.
			Poll::Pending if matches!(self.progress, KixelProgress::Unanswered) => {
				ready!(self.following.poll_absent(waiter));
				Ok(None)
			}
			Poll::Pending => return Poll::Pending,
		};
		// A refusal answers once and the backing origin moves on; only its close is final.
		self.progress = match self.following.is_closed() {
			true => KixelProgress::Ended,
			false => KixelProgress::Answered,
		};
		Poll::Ready(next.map(|source| {
			source.map(|source| {
				let id = self.next_id;
				self.next_id += 1;
				let identity = source
					.info()
					.identity
					.clone()
					.or_else(|| self.identity.clone())
					.unwrap_or_else(Identity::random);
				ResolvedRoute::new(id, source, identity)
			})
		}))
	}
}
