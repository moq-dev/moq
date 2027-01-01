//! Publish, discover, and route broadcasts.

use std::sync::Arc;
use std::task::{Poll, ready};

use crate::consumer::MoqBroadcastConsumer;
use crate::error::MoqError;
use crate::ffi::{Background, OneShot, Polled};
use crate::identity::MoqIdentity;
use crate::producer::MoqBroadcastProducer;

/// Config used when creating an origin.
#[derive(Clone, Default, uniffi::Record)]
pub struct MoqOriginConfig {
	/// Maximum cached group bytes across broadcasts under this origin. Null is unbounded.
	#[uniffi(default = None)]
	pub cache_capacity_bytes: Option<u64>,
	/// Forward broadcasts between sessions, as a relay does: a moq-lite-07 peer also sees
	/// the broadcasts this origin learned from its other sessions. Off, a moq-lite-07 peer
	/// sees only broadcasts published on this origin. Older versions forward both either way.
	#[uniffi(default = false)]
	pub proxy: bool,
}

/// Scope for an announcement stream.
#[derive(Clone, Debug, Default, uniffi::Record)]
pub struct MoqAnnounceConfig {
	/// The prefix to list beneath the origin: it and every path beneath it, empty for all.
	#[uniffi(default = "")]
	pub prefix: String,
	/// Also list hidden paths: those with a segment starting with `.` below the prefix.
	#[uniffi(default = false)]
	pub hidden: bool,
}

/// How a route advertises itself: its visibility at creation, its price, and, rarely, a
/// stable identity.
///
/// The default announces at once, at cost 0, serving a fresh identity minted when the
/// route is created. The hop chain is the origin's to build, so a local publisher cannot
/// claim relay hops it never took.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MoqRouteOptions {
	/// Create the route or claim hidden: it exists for nobody until it announces. For a
	/// publisher that fills its catalog first.
	#[uniffi(default = false)]
	pub hidden: bool,
	/// Preference among routes covering the same prefix: lower wins. A publisher
	/// sets its production cost here: zero for content it is already producing,
	/// larger for content it would have to start producing on demand.
	#[uniffi(default = 0)]
	pub cost: u64,
	/// A stable identity for the stream, or `None` to mint a fresh one.
	///
	/// Set one only for a publisher that continues its group starts across restarts and
	/// raises `epoch` on each, or to forward an observed route's stream as is: readers stitch
	/// every route of one identity together, so restarting the starts under an old identity
	/// splices unrelated groups into their tracks. Naming an identity grants nothing:
	/// publishing still needs the path's grant.
	#[uniffi(default = None)]
	pub identity: Option<MoqStableIdentity>,
}

/// A continuous stream and the publisher run serving it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqStableIdentity {
	/// The stream whose group starts continue across runs.
	pub id: Arc<MoqIdentity>,
	/// Only the highest epoch of this stream is eligible.
	pub epoch: u64,
}

impl TryFrom<MoqRouteOptions> for moq_net::origin::RouteOptions {
	type Error = MoqError;

	fn try_from(options: MoqRouteOptions) -> Result<Self, MoqError> {
		let mut out = match options.hidden {
			true => moq_net::origin::RouteOptions::hidden(),
			false => moq_net::origin::RouteOptions::default(),
		}
		.with_cost(options.cost);
		if let Some(identity) = options.identity {
			out = out.with_identity(identity.id.0.clone(), identity.epoch);
		}
		Ok(out)
	}
}

/// The read-only facts on a received route: a static cost, the stream's identity, and
/// whether a usable path reaches it.
///
/// Carried by `MoqAnnounceConsumer` events. A route claims capability, not
/// inventory: by convention a publisher creates each broadcast's exact route,
/// so subscribers can enumerate broadcasts, while a service claims a prefix
/// with `MoqOriginProducer::claim` and answers whatever is requested beneath it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqRouteInfo {
	/// Preference among routes covering the same prefix: lower wins.
	pub cost: u64,
	/// The stream the route serves: routes with one identity are one continuous stream.
	pub identity: Arc<MoqIdentity>,
	/// Whether a usable path reaches the route's origin; requests may fail while it is not.
	pub available: bool,
}

impl From<moq_net::origin::RouteInfo> for MoqRouteInfo {
	fn from(route: moq_net::origin::RouteInfo) -> Self {
		Self {
			cost: route.cost().value(),
			identity: MoqIdentity::wrap(route.identity().clone()),
			available: route.available(),
		}
	}
}

/// An origin in which broadcasts can be published.
#[derive(uniffi::Object)]
pub struct MoqOriginProducer {
	inner: Origin,
}

#[derive(Clone)]
pub(crate) struct Origin {
	pub inner: moq_net::origin::Producer,
	pub driver: Background,
}

impl std::ops::Deref for Origin {
	type Target = moq_net::origin::Producer;
	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

/// An origin from which broadcasts can be discovered and requested.
#[derive(uniffi::Object)]
pub struct MoqOriginConsumer {
	inner: moq_net::origin::Consumer,
	pub(crate) driver: Background,
}

/// A stream of broadcast announcement changes.
#[derive(uniffi::Object)]
pub struct MoqAnnounceConsumer {
	reads: Polled<moq_net::announce::Consumer>,
}

/// An exact route on an origin, owning one broadcast.
///
/// It stays announced while any handle publishing on its broadcast is held: this one, the
/// broadcast, its catalog, or any track producer or request handler. [Cancelling](Self::cancel)
/// it or [closing its broadcast](MoqBroadcastProducer::close) retracts it at once, and dropping
/// the last of those handles does too. Any of them keeps its origin running after every
/// `MoqOriginProducer` is gone.
///
/// Finishing a media, audio, video, JSON, or datagram producer lets go of the broadcast too, even
/// while its handle is held, so keep another of these handles to stay announced. A finished
/// `MoqTrackProducer` or `MoqMediaCatalogProducer` still counts.
#[derive(uniffi::Object)]
pub struct MoqRoute {
	/// The route itself, released on cancel. Shared with the broadcast's owner, so another handle
	/// publishing on it keeps the route once this one drops.
	reads: Arc<Polled<moq_net::origin::Route>>,
	/// The route's broadcast, wrapped once so every caller shares its catalog. Kept past a cancel,
	/// so [`Self::broadcast`] still answers.
	broadcast: Arc<MoqBroadcastProducer>,
	/// The stream the route serves, fixed at creation.
	identity: Arc<MoqIdentity>,
	driver: Background,
}

/// A prefix route on an origin: a claim that every path beneath a prefix can be served,
/// yielding each request as it arrives.
///
/// Dropping or cancelling it retracts the claim and rejects the requests still waiting. It
/// keeps its origin running after every `MoqOriginProducer` is gone.
#[derive(uniffi::Object)]
pub struct MoqClaim {
	/// The claim itself, released on cancel.
	reads: Polled<moq_net::origin::Claim>,
	/// The stream the claim serves, fixed at creation.
	identity: Arc<MoqIdentity>,
	driver: Background,
}

#[derive(uniffi::Object)]
/// A pending broadcast request on a claim, answered by serving, routing, or rejecting it.
pub struct MoqBroadcastRequest {
	inner: OneShot<moq_net::origin::Request>,
	driver: Background,
}

/// A route over a prefix, carried by a [`MoqAnnounceEvent`].
///
/// Carries no broadcast: resolve a specific path with
/// `MoqOriginConsumer::request` (after an event proves it is
/// covered). The application decides which paths name broadcasts.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqAnnounce {
	/// The covered prefix, relative to the origin.
	pub prefix: String,
	/// The route serving the prefix: its identity and a static cost.
	pub route: MoqRouteInfo,
}

impl From<moq_net::announce::Announce> for MoqAnnounce {
	fn from(announce: moq_net::announce::Announce) -> Self {
		Self {
			prefix: announce.prefix.to_string(),
			route: announce.route.into(),
		}
	}
}

/// What a [`MoqAnnounceConsumer`] yields: a path becoming present or absent.
///
/// Another publisher identity taking a path over keeps it present: follow it with
/// `MoqOriginConsumer::follow` to see the broadcast change.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqAnnounceEvent {
	/// A route now covers the path, which was absent.
	Present {
		/// The announcement that made the path present.
		announce: MoqAnnounce,
	},
	/// No route covers the path any more, whether its origin withdrew it or this side let go
	/// of it. Carries its last advertised route.
	Absent {
		/// The announcement that went.
		announce: MoqAnnounce,
	},
	/// An event this version of the bindings cannot name yet: read past it.
	Unknown,
}

impl MoqAnnounceEvent {
	/// The event as bindings see it.
	fn new(event: moq_net::announce::Event) -> Self {
		use moq_net::announce::Event;
		match event {
			Event::Present(announce) => Self::Present {
				announce: announce.into(),
			},
			Event::Absent(announce) => Self::Absent {
				announce: announce.into(),
			},
			_ => Self::Unknown,
		}
	}
}

/// Follows a specific broadcast across the publisher identities that serve it.
#[derive(uniffi::Object)]
pub struct MoqFollowing {
	reads: Polled<moq_net::origin::Following>,
	origin: moq_net::origin::Consumer,
	driver: Background,
}

impl MoqOriginProducer {
	pub(crate) fn inner(&self) -> &Origin {
		&self.inner
	}

	/// Wrap an owned origin so it can cross the FFI boundary.
	pub(crate) fn from_inner(inner: Origin) -> Self {
		Self { inner }
	}

	fn from_config(config: MoqOriginConfig) -> Self {
		let mut origin = moq_net::origin::Config::default();
		origin.proxy = config.proxy;
		if let Some(capacity) = config.cache_capacity_bytes {
			let cache = moq_net::cache::Config::default()
				.with_capacity(capacity)
				.with_expiry(origin.pool.expiry());
			origin.pool = moq_net::cache::Pool::new(cache);
		}

		Self { inner: spawn(origin) }
	}
}

/// Build an origin whose host handles retain its driver's completion.
pub(crate) fn spawn(config: moq_net::origin::Config) -> Origin {
	let (inner, driver) = moq_net::origin::Producer::new(config);
	let driver = Background::driver(driver);
	Origin { inner, driver }
}

impl MoqOriginConsumer {
	pub(crate) fn from_inner(origin: Origin) -> Self {
		Self {
			inner: origin.inner.consume(),
			driver: origin.driver,
		}
	}
}

/// Resolve the (publish, subscribe) origin pair backing a session.
///
/// Separate origins remain separate even when both are absent. Loopback only occurs when the
/// caller explicitly selects `Shared` or supplies the same producer on both sides.
pub(crate) fn resolve_pair(origins: &crate::session::MoqSessionOrigins) -> (Origin, Origin) {
	let resolve = |origin: Option<&Arc<MoqOriginProducer>>| {
		origin
			.map(|o| o.inner().clone())
			.unwrap_or_else(|| spawn(moq_net::origin::Config::default()))
	};
	match origins {
		crate::session::MoqSessionOrigins::Separate { publish, consume } => {
			(resolve(publish.as_ref()), resolve(consume.as_ref()))
		}
		crate::session::MoqSessionOrigins::Shared { origin } => {
			let shared = origin.inner().clone();
			(shared.clone(), shared)
		}
	}
}

#[uniffi::export]
impl MoqOriginProducer {
	/// Create a new origin for publishing and/or consuming broadcasts.
	#[uniffi::constructor]
	pub fn new(config: MoqOriginConfig) -> Arc<Self> {
		let _guard = crate::ffi::enter();
		Arc::new(Self::from_config(config))
	}

	/// Create a consumer for this origin.
	pub fn consume(&self) -> Arc<MoqOriginConsumer> {
		let _guard = crate::ffi::enter();
		Arc::new(MoqOriginConsumer::from_inner(self.inner.clone()))
	}

	/// Create a route at exactly `path`, owning a new broadcast to fill.
	///
	/// Visible at once unless `options.hidden`: a hidden route exists for nobody, on this
	/// origin or its peers, until [`MoqRoute::announce`], so create it hidden to fill the
	/// catalog first. The route serves a fresh identity, kept across withdraw and announce,
	/// unless `options` names one. It stays announced while any handle publishing on its broadcast
	/// is held, until [`MoqRoute::cancel`] retracts it or [`MoqBroadcastProducer::close`] ends
	/// both. [`MoqRoute`] lists those handles, and the producers that let go once finished.
	pub fn route(&self, path: String, options: MoqRouteOptions) -> Result<Arc<MoqRoute>, MoqError> {
		let _guard = crate::ffi::enter();
		let (options, visible) = MoqRoute::options(options)?;
		self.inner.driver.check()?;
		// Surfaces Error::Unauthorized (out of scope) via the MoqError::Protocol conversion.
		let result = self.inner.route(path.as_str(), options);
		self.inner.driver.check()?;
		Ok(Arc::new(MoqRoute::new(result?, self.inner.driver.clone(), visible)?))
	}

	/// Claim `prefix` and yield the requests beneath it.
	///
	/// A claim covers `prefix` and every path beneath it (the empty prefix
	/// claims every path). A service that only serves some of them advertises
	/// the covering prefix and rejects the rest as they are requested. Answer each
	/// [`MoqClaim::requested`] request; hold the claim while it should stay advertised.
	pub fn claim(&self, prefix: String, options: MoqRouteOptions) -> Result<Arc<MoqClaim>, MoqError> {
		let _guard = crate::ffi::enter();
		let options = options.try_into()?;
		self.inner.driver.check()?;
		let result = self.inner.claim(prefix, options);
		self.inner.driver.check()?;
		Ok(Arc::new(MoqClaim::new(result?, self.inner.driver.clone())))
	}
}

#[uniffi::export]
impl MoqOriginConsumer {
	/// Subscribe to the routes at or beneath a prefix; updates stay relative to the origin.
	pub fn announced(&self, config: MoqAnnounceConfig) -> Result<Arc<MoqAnnounceConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		let prefix = config.prefix.parse::<moq_net::Prefix>()?;
		let origin = self.inner.scope("", &prefix.into())?.with_hidden(config.hidden);
		Ok(Arc::new(MoqAnnounceConsumer {
			reads: Polled::new(origin.announced()).supervised(self.driver.clone()),
		}))
	}

	/// Follow the broadcast at `path` across the identities that serve it.
	///
	/// Unlike `request`, this waits for future announcements and keeps following the
	/// identities serving the path. A local broadcast resolves once announced, like a remote
	/// one. Pass an `identity` to follow only that stream: another one taking over ends it,
	/// and the stream is handed out again if it returns.
	#[uniffi::method(default(identity = None))]
	pub fn follow(&self, path: String, identity: Option<Arc<MoqIdentity>>) -> Result<Arc<MoqFollowing>, MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		let identity = identity.map(|identity| identity.0.clone());
		// Following checks the permission eagerly, so an unreachable path fails here rather
		// than surfacing later as a `Closed` the caller can't tell from the origin ending.
		let inner = self.inner.follow(path.as_str(), identity)?;

		Ok(Arc::new(MoqFollowing {
			reads: Polled::new(inner).supervised(self.driver.clone()),
			origin: self.inner.clone(),
			driver: self.driver.clone(),
		}))
	}

	/// Request the broadcast at `path`, resolving one publisher identity.
	/// Unless pinned, the request waits for covering sessions' initial announcements.
	///
	/// Resolves through the best announced route covering the path: an announced broadcast
	/// on this origin, a route a session announced (served on demand by that session), or a
	/// dynamic handler on the origin. The most specific prefix wins, then the cheapest. An
	/// unannounced broadcast is unroutable once discovery has synced without a covering route.
	/// The request owns discovery of its path and retries route churn until then; no separate
	/// announcement stream is needed. Pass an `identity` to refuse any other stream. Drop the
	/// returned future to cancel.
	#[uniffi::method(default(identity = None))]
	pub async fn request(
		&self,
		path: String,
		identity: Option<Arc<MoqIdentity>>,
	) -> Result<Arc<MoqBroadcastConsumer>, MoqError> {
		let identity = identity.map(|identity| identity.0.clone());
		let pinned = identity.is_some();
		let broadcast = self
			.driver
			.watch(async { Ok(self.inner.request(path.as_str(), identity).await?) })
			.await?;
		// Only a stream asked for by identity holds that one; any other may be a cold on-demand
		// claim's, which its reads follow onto the job it starts.
		Ok(Arc::new(match pinned {
			true => MoqBroadcastConsumer::pinned(broadcast, self.inner.clone(), self.driver.clone()),
			false => MoqBroadcastConsumer::routed(broadcast, self.inner.clone(), self.driver.clone()),
		}))
	}
}

// ---- MoqRoute ----

impl MoqRoute {
	/// An exact route's native options, always hidden so [`Self::new`] attaches the catalog
	/// track before anyone can find the route, and whether the caller asked it visible.
	fn options(options: MoqRouteOptions) -> Result<(moq_net::origin::RouteOptions, bool), MoqError> {
		let visible = !options.hidden;
		let options = MoqRouteOptions {
			hidden: true,
			..options
		}
		.try_into()?;
		Ok((options, visible))
	}

	/// Wrap a route created hidden, attaching the catalog track every FFI broadcast
	/// carries, then announce it when `visible`, so a reader that finds it finds the catalog.
	fn new(route: moq_net::origin::Route, driver: Background, visible: bool) -> Result<Self, MoqError> {
		let content = route.broadcast().clone();
		let identity = MoqIdentity::wrap(route.identity());
		let reads = Arc::new(Polled::new(route).supervised(driver.clone()));
		let broadcast = MoqBroadcastProducer::routed(content, reads.clone(), driver.clone())?;
		if visible {
			reads.peek(|route| route.announce()).ok_or(MoqError::Cancelled)??;
		}
		Ok(Self {
			identity,
			reads,
			broadcast: Arc::new(broadcast),
			driver,
		})
	}

	/// Run `f` against the route, refused with `Cancelled` once it was cancelled.
	fn with<R>(&self, f: impl FnOnce(&moq_net::origin::Route) -> Result<R, moq_net::Error>) -> Result<R, MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		let result = self.reads.peek(f).ok_or(MoqError::Cancelled)?;
		self.driver.check()?;
		Ok(result?)
	}
}

#[uniffi::export]
impl MoqRoute {
	/// The broadcast this route owns, to fill with tracks.
	pub fn broadcast(&self) -> Arc<MoqBroadcastProducer> {
		self.broadcast.clone()
	}

	/// The stream this route serves, minted at creation unless the options named one, and
	/// kept once cancelled.
	pub fn identity(&self) -> Arc<MoqIdentity> {
		self.identity.clone()
	}

	/// Make the route visible, or keep it so.
	///
	/// A route created by [`MoqBroadcastRequest::route`] also releases the requesters waiting
	/// on its path through the claim, which resolve it afresh under the route's own identity.
	/// Errors with `Closed` once its broadcast closed, and with a protocol
	/// `Unroutable` when a request's route can never announce because the request was
	/// released or its claim retracted meanwhile, or would cost more than its visible claim
	/// at the claim's own prefix.
	pub fn announce(&self) -> Result<(), MoqError> {
		self.with(|route| route.announce())
	}

	/// Hide the route from everyone, keeping its broadcast and identity: `announce` brings the
	/// same stream back. Tracks already in flight carry on.
	pub fn withdraw(&self) -> Result<(), MoqError> {
		self.with(|route| {
			route.withdraw();
			Ok(())
		})
	}

	/// Re-price the route in place: lower wins among routes covering the same prefix. A
	/// hidden route keeps the price for when it next announces. Errors with `Closed` once its
	/// broadcast closed, and with `Unroutable` when a job's route would cost more than its
	/// visible claim at the claim's own prefix.
	pub fn set_cost(&self, cost: u64) -> Result<(), MoqError> {
		self.with(|route| route.set_cost(cost))
	}

	/// Swap the credential the route's announcing request carries, renewing that request in
	/// place, or `None` to announce under the session's scope.
	///
	/// Only the session it was minted on carries it, a client session across every
	/// reconnect; any other session announces the route under its own scope. Errors with
	/// `Closed` once its broadcast closed, keeping the credential it had, and with
	/// `Cancelled` for a cancelled credential.
	pub fn set_auth(&self, credential: Option<Arc<crate::auth::MoqCredential>>) -> Result<(), MoqError> {
		let credential = credential.map(|credential| credential.credential()).transpose()?;
		self.with(|route| route.set_auth(credential))
	}

	/// Retract the route and release it here, however many handles still publish on its broadcast.
	///
	/// Terminal: later calls fail with `Cancelled`. The broadcast lives on, unannounced, for its
	/// other handles until [`MoqBroadcastProducer::close`].
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- MoqClaim ----

impl MoqClaim {
	fn new(claim: moq_net::origin::Claim, driver: Background) -> Self {
		Self {
			identity: MoqIdentity::wrap(claim.identity()),
			reads: Polled::new(claim).supervised(driver.clone()),
			driver,
		}
	}

	/// Run `f` against the claim, refused with `Cancelled` once it was cancelled.
	fn with<R>(&self, f: impl FnOnce(&moq_net::origin::Claim) -> Result<R, moq_net::Error>) -> Result<R, MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		let result = self.reads.peek(f).ok_or(MoqError::Cancelled)?;
		self.driver.check()?;
		Ok(result?)
	}
}

#[uniffi::export]
impl MoqClaim {
	/// The stream this claim serves, minted at creation unless the options named one, and
	/// kept whatever its jobs do.
	pub fn identity(&self) -> Arc<MoqIdentity> {
		self.identity.clone()
	}

	/// Make the claim visible, or keep it so. Errors with `Unroutable`, staying hidden, when
	/// it would cost less than a visible job's route at its own prefix.
	pub fn announce(&self) -> Result<(), MoqError> {
		self.with(|claim| claim.announce())
	}

	/// Hide the claim from everyone, keeping its identity: `announce` brings it back.
	/// Requests beneath it are rejected meanwhile.
	pub fn withdraw(&self) -> Result<(), MoqError> {
		self.with(|claim| {
			claim.withdraw();
			Ok(())
		})
	}

	/// Re-price the claim in place: lower wins among routes covering the same prefix. A
	/// hidden claim keeps the price for when it next announces. Errors with `Unroutable` when
	/// the claim would cost less than a visible job's route at its own prefix.
	pub fn set_cost(&self, cost: u64) -> Result<(), MoqError> {
		self.with(|claim| claim.set_cost(cost))
	}

	/// Swap the credential the claim's announcing request carries, renewing that request in
	/// place, or `None` to announce under the session's scope.
	///
	/// Only the session it was minted on carries it, a client session across every
	/// reconnect; any other session announces the claim under its own scope. Errors with
	/// `Cancelled` for a cancelled credential.
	pub fn set_auth(&self, credential: Option<Arc<crate::auth::MoqCredential>>) -> Result<(), MoqError> {
		let credential = credential.map(|credential| credential.credential()).transpose()?;
		self.with(|claim| claim.set_auth(credential))
	}

	/// Wait for the next broadcast a consumer requests beneath this claim.
	///
	/// Serve a held broadcast, route a new one, or reject the returned request; the requesting
	/// consumer stays pending until then. Returns `None` once the claim is retracted or the
	/// origin closes.
	pub async fn requested(&self) -> Result<Option<Arc<MoqBroadcastRequest>>, MoqError> {
		let request = self
			.reads
			.wait(|claim, waiter| Poll::Ready(Ok(ready!(claim.poll_requested(waiter)))))
			.await?;
		Ok(request.map(|request| Arc::new(MoqBroadcastRequest::new(request, self.driver.clone()))))
	}

	/// Retract the claim and release it here, not when the handle is.
	///
	/// Terminal: pending requests are rejected and later calls fail with `Cancelled`.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- MoqBroadcastRequest ----

impl MoqBroadcastRequest {
	fn new(request: moq_net::origin::Request, driver: Background) -> Self {
		Self {
			inner: OneShot::new(request),
			driver,
		}
	}
}

#[uniffi::export]
impl MoqBroadcastRequest {
	/// The requested broadcast path.
	pub fn path(&self) -> Result<String, MoqError> {
		self.inner.peek(|request| request.path().to_string())
	}

	/// Answer with the path's own exact route, owning a new broadcast.
	///
	/// The route mints its own identity unless `options` names one, so a job that restarts
	/// is a new stream and the claim keeps its identity. A reader that resolved the path
	/// through the claim meets the job's identity as a new stream. Created visible, it
	/// announces now and releases the waiting requesters, which resolve the job; created
	/// hidden, they wait until [`MoqRoute::announce`], so the job can fill its catalog
	/// first, and cancelling the route before then refuses them. Ending the route withdraws
	/// only this path. At the claim's own prefix the job may cost no more than the claim:
	/// a pricier one errors with `Unroutable` and refuses the requesters.
	pub fn route(&self, options: MoqRouteOptions) -> Result<Arc<MoqRoute>, MoqError> {
		let _guard = crate::ffi::enter();
		let (options, visible) = MoqRoute::options(options)?;
		self.driver.check()?;
		self.inner.answer(|request| {
			let result = request.route(options);
			self.driver.check()?;
			Ok(Arc::new(MoqRoute::new(result?, self.driver.clone(), visible)?))
		})
	}

	/// Serve a held broadcast under the claim's identity without announcing an exact route.
	///
	/// Every answer at this path must continue the same group starts and bytes. Start a new
	/// claim for different content, or route a job, a stream of its own.
	pub fn serve(&self, broadcast: &Arc<MoqBroadcastConsumer>) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.driver.check()?;
		broadcast.driver.check()?;
		self.inner.answer(|request| {
			// Serve the broadcast currently pinned without settling a cold provisional claim, so
			// later reads on `broadcast` can still follow the claim onto its job.
			request.serve(broadcast.current());
			self.driver.check()
		})
	}

	/// Reject the request with an application error code.
	pub fn reject(&self, error_code: u16) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner.answer(|request| {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::App(error_code)));
			Ok(())
		})
	}
}

// ---- MoqAnnounceConsumer ----

#[uniffi::export]
impl MoqAnnounceConsumer {
	/// Get the next announce event. Returns `None` when the origin is closed.
	pub async fn next(&self) -> Result<Option<MoqAnnounceEvent>, MoqError> {
		self.reads
			.wait(|announced, waiter| {
				let event = ready!(announced.poll_next(waiter));
				Poll::Ready(Ok(event.map(MoqAnnounceEvent::new)))
			})
			.await
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the announcement stream is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- MoqFollowing ----

#[uniffi::export]
impl MoqFollowing {
	/// Wait for the next change to the publisher identity serving the broadcast. Returns `Closed`
	/// if cancelled or the origin is closed.
	///
	/// The first call resolves the identity serving the path, once one is announced. Each later
	/// call returns another identity taking over, as a restarted publisher or a replacement
	/// session does, or `None` once the path goes offline (or, with an `identity`, another
	/// identity takes it over), then whatever serves it next. Drop everything read from the
	/// previous identity then: its tracks end when its route dies, with an error unless this
	/// side closed that session.
	pub async fn available(&self) -> Result<Option<Arc<MoqBroadcastConsumer>>, MoqError> {
		let broadcast = self
			.reads
			.wait(|following, waiter| Poll::Ready(Ok(ready!(following.poll_available(waiter))?)))
			.await?;
		Ok(broadcast.map(|broadcast| {
			// The follower hands out each identity, so reads never move off this one.
			Arc::new(MoqBroadcastConsumer::pinned(
				broadcast,
				self.origin.clone(),
				self.driver.clone(),
			))
		}))
	}

	/// Cancel all current and future `available()` calls.
	///
	/// Terminal: the announcement watch is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

#[cfg(test)]
mod supervision_tests {
	use super::*;

	fn hidden() -> MoqRouteOptions {
		MoqRouteOptions {
			hidden: true,
			..Default::default()
		}
	}

	#[tokio::test]
	async fn serving_held_content_consumes_only_the_request() {
		let origin = MoqOriginProducer::new(Default::default());
		let requests = origin.claim("room".into(), Default::default()).unwrap();
		let source = origin.route("source".into(), hidden()).unwrap().broadcast();
		let held = source.consume().unwrap();
		let consumer = origin.consume();
		let (resolved, ()) = tokio::join!(consumer.request("room/camera".into(), None), async {
			let request = requests.requested().await.unwrap().unwrap();
			request.serve(&held).unwrap();
			assert!(matches!(request.serve(&held), Err(MoqError::AlreadyResponded)));
		});
		assert!(resolved.is_ok());
		assert!(!held.inner.is_closed(), "serving leaves the caller's consumer usable");
		requests.cancel();
		source.close().unwrap();
	}

	#[tokio::test]
	async fn a_panicked_origin_task_reaches_the_host_while_another_origin_keeps_working() {
		let (inner, driver, trigger) = crate::ffi::panicking_origin();
		let failed = MoqOriginProducer::from_inner(Origin { inner, driver });
		let failed = failed.consume().announced(Default::default()).unwrap();
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		let result = failed.next().await;
		assert!(matches!(result, Err(MoqError::Task { .. })), "{result:?}");

		let healthy = MoqOriginProducer::new(Default::default());
		let _route = healthy.route("healthy".into(), Default::default()).unwrap();
		healthy.consume().request("healthy".into(), None).await.unwrap();
	}

	#[tokio::test]
	async fn a_broadcast_keeps_the_origin_failure_after_its_origin_handle_is_released() {
		let (inner, completion, trigger) = crate::ffi::panicking_origin();
		let origin = MoqOriginProducer::from_inner(Origin {
			inner,
			driver: completion.clone(),
		});
		let route = origin.route("retained".into(), hidden()).unwrap();
		let dynamic = route.broadcast().requests().unwrap();
		drop(origin);
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		assert!(matches!(completion.finished().await, Err(MoqError::Task { .. })));
		drop(completion);
		assert!(matches!(route.announce(), Err(MoqError::Task { .. })));
		assert!(matches!(dynamic.requested_track().await, Err(MoqError::Task { .. })));
		let healthy = MoqOriginProducer::new(Default::default());
		let _route = healthy.route("healthy".into(), Default::default()).unwrap();
	}

	#[tokio::test]
	async fn a_finish_after_a_driver_panic_reports_it_until_the_close() {
		let (inner, completion, trigger) = crate::ffi::panicking_origin();
		let origin = MoqOriginProducer::from_inner(Origin {
			inner,
			driver: completion.clone(),
		});
		let broadcast = origin.route("retained".into(), hidden()).unwrap().broadcast();
		// A dynamic handle outlives the consumed producer, so only an explicit close ends it.
		let _dynamic = broadcast.requests().unwrap();
		let consumer = broadcast.consume_inner().unwrap();
		let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		assert!(matches!(completion.finished().await, Err(MoqError::Task { .. })));
		assert!(matches!(catalog.finish(), Err(MoqError::Task { .. })));
		// The handle stays the caller's to close, and the close still ends the broadcast.
		assert!(!consumer.is_closed());
		assert!(matches!(broadcast.close(), Err(MoqError::Task { .. })));
		assert!(consumer.is_closed());
	}

	#[tokio::test]
	async fn container_importers_keep_the_origin_failure_after_other_owners_are_released() {
		use crate::media::{MoqContainerFormat, MoqContainerInit, MoqMediaContainerProducer, MoqMediaTimebase};
		let (inner, completion, trigger) = crate::ffi::panicking_origin();
		let origin = MoqOriginProducer::from_inner(Origin {
			inner,
			driver: completion.clone(),
		});
		// The route owns the broadcast, and it is the only handle that keeps the origin
		// running once the producer is gone.
		let route = origin.route("retained".into(), hidden()).unwrap();
		let broadcast = route.broadcast();
		// One importer shares a timebase and one doesn't, so both reservation paths carry the driver.
		let timebase = MoqMediaTimebase::new(broadcast.clone()).unwrap();
		let container = MoqMediaContainerProducer::new(
			&broadcast,
			MoqContainerInit {
				format: MoqContainerFormat::ts(),
				data: Vec::new(),
				timebase: Some(timebase.clone()),
			},
		)
		.unwrap();
		let independent = MoqMediaContainerProducer::new(
			&broadcast,
			MoqContainerInit {
				format: MoqContainerFormat::ts(),
				data: Vec::new(),
				timebase: None,
			},
		)
		.unwrap();
		drop(timebase);
		drop(broadcast);
		drop(origin);
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		assert!(matches!(completion.finished().await, Err(MoqError::Task { .. })));
		drop(completion);
		// The origin's last owner is gone too, so only the importers still hold the failure.
		drop(route);
		assert!(matches!(container.cut(), Err(MoqError::Task { .. })));
		assert!(matches!(independent.write(Vec::new()), Err(MoqError::Task { .. })));
		assert!(matches!(container.finish(), Err(MoqError::Task { .. })));
		assert!(matches!(independent.finish(), Err(MoqError::Task { .. })));
	}

	#[tokio::test]
	async fn readers_derived_from_a_routed_broadcast_report_the_origin_panic() {
		let (inner, completion, trigger) = crate::ffi::panicking_origin();
		let origin = MoqOriginProducer::from_inner(Origin {
			inner,
			driver: completion.clone(),
		});
		let route = origin.route("routed".into(), Default::default()).unwrap();
		let broadcast = route.broadcast();
		let track = broadcast.publish_track("data".into(), None).unwrap();
		let open = track
			.append_group(crate::media::MoqFrame {
				payload: b"head".to_vec(),
				timestamp: crate::media::MoqTimestamp::unscaled(0),
			})
			.unwrap();
		let consumer = origin.consume().request("routed".into(), None).await.unwrap();
		let subscriber = consumer.subscribe_track("data".into(), None).await.unwrap();
		let group = subscriber.recv_group().await.unwrap().unwrap();
		let catalog = crate::media::MoqMediaCatalogConsumer::subscribe(&consumer, std::time::Duration::ZERO)
			.await
			.unwrap();
		drop(consumer);
		drop(origin);
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		assert!(matches!(completion.finished().await, Err(MoqError::Task { .. })));
		drop(completion);
		// Teardown drops the producers too, which the readers would otherwise report as `dropped`.
		drop(open);
		drop(track);
		drop(broadcast);
		drop(route);
		let result = subscriber.recv_group().await.map(|group| group.is_some());
		assert!(matches!(result, Err(MoqError::Task { .. })), "{result:?}");
		let result = group.read_frame().await.map(|frame| frame.is_some());
		assert!(matches!(result, Err(MoqError::Task { .. })), "{result:?}");
		let result = catalog.next().await.map(|catalog| catalog.is_some());
		assert!(matches!(result, Err(MoqError::Task { .. })), "{result:?}");
	}

	#[tokio::test]
	async fn a_driver_panic_is_recorded_before_teardown_wakes_the_host() {
		struct Driver {
			dropped: Option<tokio::sync::oneshot::Sender<()>>,
			ack: std::sync::mpsc::Receiver<()>,
		}
		impl moq_net::clock::Driver for Driver {
			fn poll(
				&mut self,
				_: moq_net::clock::Instant,
				_: &kio::Waiter,
			) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
				panic!("injected driver panic");
			}
		}
		impl Drop for Driver {
			fn drop(&mut self) {
				let _ = self.dropped.take().unwrap().send(());
				self.ack.recv().unwrap();
			}
		}
		let (dropped, teardown) = tokio::sync::oneshot::channel();
		let (ack, released) = std::sync::mpsc::channel();
		let driver = Background::driver(Driver {
			dropped: Some(dropped),
			ack: released,
		});
		let result: Result<(), MoqError> = driver
			.watch(async {
				let _ = teardown.await;
				Err(MoqError::Cancelled)
			})
			.await;
		ack.send(()).unwrap();
		assert!(matches!(driver.finished().await, Err(MoqError::Task { .. })));
		assert!(matches!(result, Err(MoqError::Task { .. })), "{result:?}");
	}
}
