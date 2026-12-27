mod session;

pub(crate) use session::Session;

use crate::{auth, cluster, incoming::Incoming, refusals::RefusalKind};

use std::{pin::Pin, sync::Arc};

use futures_util::FutureExt as _;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

/// An admission refusal carrying the session code to close the request with.
///
/// Used only on the pre-accept auth path so the caller can close once with
/// the right code instead of sprinkling close/return at each failure site.
struct Rejection {
	code: moq_net::SessionError,
	refusal: Option<RefusalKind>,
	source: anyhow::Error,
}

impl From<auth::Error> for Rejection {
	fn from(err: auth::Error) -> Self {
		Self {
			code: (&err).into(),
			refusal: Some((&err).into()),
			source: err.into(),
		}
	}
}

/// An incoming connection that has not yet been admitted.
///
/// Build with [`new`](Self::new), attach the optional knobs, then call
/// [`run`](Self::run) to admit the request through its lease, wire up
/// publish/subscribe origins, and serve the session until it closes.
pub struct Connection(Request);

/// The requests a [`Connection`] serves: a moq-tokio one of either protocol, or an in-memory
/// accepted session with `test-support`. An io_uring worker's runs through [`Serving`] itself,
/// since its future is not `Send`.
#[expect(
	clippy::large_enum_variant,
	reason = "each session has one, taken apart before its task is built"
)]
enum Request {
	Tokio(Serving<moq_tokio::server::Request>),
	Link(Serving<crate::incoming::Linking>),
	#[cfg(feature = "test-support")]
	Accepted(Serving<crate::incoming::Accepted>),
}

impl Connection {
	/// Wrap an accepted request, resolving origins through `cluster` and
	/// its grant through `auth`.
	pub fn new(request: moq_tokio::server::Request, cluster: cluster::Cluster, auth: auth::Auth) -> Self {
		Self(Request::Tokio(Serving::new(request, cluster, auth)))
	}

	/// Wrap whatever a listener accepted, as [`new`](Self::new) does a MoQ request.
	pub(crate) fn peer(peer: moq_tokio::server::Peer, cluster: cluster::Cluster, auth: auth::Auth) -> Self {
		Self(match peer {
			moq_tokio::server::Peer::Moq(request) => Request::Tokio(Serving::new(request, cluster, auth)),
			moq_tokio::server::Peer::Link(request) => Request::Link(Serving::new(request.into(), cluster, auth)),
			_ => unreachable!("a listener takes only the protocols it was configured for"),
		})
	}

	/// Wrap an in-memory accepted session, as [`new`](Self::new) does a moq-tokio request.
	#[cfg(feature = "test-support")]
	pub fn accepted(request: crate::incoming::Accepted, cluster: cluster::Cluster, auth: auth::Auth) -> Self {
		Self(Request::Accepted(Serving::new(request, cluster, auth)))
	}

	/// Set the identifier this connection logs under. Defaults to 0.
	pub fn with_id(self, id: u64) -> Self {
		self.map(|lifecycle| lifecycle.with_id(id))
	}

	/// Attach the relay-wide shutdown broadcast so the session drains with a
	/// GOAWAY when it fires. Without it the session is cut off on process exit.
	pub fn with_shutdown(self, shutdown: crate::shutdown::Observer) -> Self {
		self.map(|lifecycle| lifecycle.with_shutdown(shutdown))
	}

	/// Register this session in the node's live table, which lists it once it is admitted.
	/// Without it the session is served but cannot be listed or nudged.
	pub fn with_sessions(self, sessions: crate::session::Registry) -> Self {
		self.map(|lifecycle| lifecycle.with_sessions(sessions))
	}

	/// Admits and serves this connection until it closes, then logs the close. A panic
	/// ends only this connection, as an error.
	pub fn run(self) -> impl std::future::Future<Output = ()> + Send {
		// Picked before the task is built, so the task never holds the admission request:
		// [`Serving::begin`] boxes it into the startup future, freed once the session starts.
		let Self(request) = self;
		let (lifecycle, shared, start): (_, _, Startup) = match request {
			Request::Tokio(serving) => {
				let (lifecycle, shared, start) = serving.begin();
				(lifecycle, shared, start)
			}
			Request::Link(serving) => {
				let (lifecycle, shared, start) = serving.begin();
				(lifecycle, shared, start)
			}
			#[cfg(feature = "test-support")]
			Request::Accepted(serving) => {
				let (lifecycle, shared, start) = serving.begin();
				(lifecycle, shared, start)
			}
		};
		lifecycle.start_then_serve(shared, start)
	}

	fn map(self, lifecycle: impl FnOnce(Lifecycle) -> Lifecycle) -> Self {
		let Self(request) = self;
		Self(match request {
			Request::Tokio(serving) => Request::Tokio(serving.map(lifecycle)),
			Request::Link(serving) => Request::Link(serving.map(lifecycle)),
			#[cfg(feature = "test-support")]
			Request::Accepted(serving) => Request::Accepted(serving.map(lifecycle)),
		})
	}
}

/// Starts a session. Erased to `dyn Send`: proving the whole connection task `Send` in one piece
/// exceeds rustc's recursion limit.
type Startup = Pin<Box<dyn std::future::Future<Output = anyhow::Result<Supervision>> + Send>>;

/// A [`Connection`] over any [`Incoming`] request, including an io_uring worker's.
pub(crate) struct Serving<R: Incoming> {
	request: R,
	lifecycle: Lifecycle,
}

/// Shared owner of admission, supervision and the connection's log span.
#[derive(Clone)]
pub(crate) struct Lifecycle {
	id: u64,
	span: tracing::Span,
	remote: Option<std::net::SocketAddr>,
	cluster: cluster::Cluster,
	auth: auth::Auth,
	shutdown: crate::shutdown::Observer,
	sessions: Option<crate::session::Registry>,
}

impl<R: Incoming> Serving<R> {
	/// Wrap an accepted request, resolving origins through `cluster` and
	/// its grant through `auth`.
	pub(crate) fn new(request: R, cluster: cluster::Cluster, auth: auth::Auth) -> Self {
		Self {
			lifecycle: Lifecycle::new(cluster, auth, request.remote()),
			request,
		}
	}

	/// Configure the session's bookkeeping, as [`Connection`]'s builders do.
	pub(crate) fn map(mut self, lifecycle: impl FnOnce(Lifecycle) -> Lifecycle) -> Self {
		self.lifecycle = lifecycle(self.lifecycle);
		self
	}

	/// See [`Connection::run`], for a request whose startup is not `Send`, or the simulator's.
	#[cfg(any(uring, feature = "test-support"))]
	pub(crate) fn run(self) -> impl std::future::Future<Output = ()> {
		let (lifecycle, shared, start) = self.begin();
		lifecycle.start_then_serve(shared, start)
	}

	/// Split into the lifecycle, the runtime to serve on, and the boxed startup.
	///
	/// Boxed before the task is built, so it is freed once the session starts: the task holds
	/// what it captures, and any future it awaits inline, for the connection's whole life,
	/// and starting takes several times the memory serving does.
	fn begin(
		self,
	) -> (
		Arc<Lifecycle>,
		Option<tokio::runtime::Handle>,
		Pin<Box<impl std::future::Future<Output = anyhow::Result<Supervision>>>>,
	) {
		let Self { request, lifecycle } = self;
		let shared = request.shared().cloned();
		let lifecycle = Arc::new(lifecycle);
		let start = Box::pin(Self::start(request, lifecycle.clone()));
		(lifecycle, shared, start)
	}

	/// Admit the request and answer its SETUP, returning the session's supervision.
	async fn start(mut request: R, lifecycle: Arc<Lifecycle>) -> anyhow::Result<Supervision> {
		// Only this relay's origin holds its identity, so a session declaring it is this
		// relay dialing itself under a spelling its self filter missed. Every route
		// from it would be dropped as reflected, so refuse it rather than serve it.
		if let Some(id) = request
			.declared_node()
			.filter(|id| lifecycle.cluster.origin.is_own(*id))
		{
			request.reject(moq_net::SessionError::Internal).await;
			anyhow::bail!(
				"refused a session declaring this relay's own identity {id}: a cluster peer URL reaches this relay itself"
			);
		}
		let shared = request.shared().cloned();
		let admission = std::sync::Arc::new(request.admission(&lifecycle.auth));
		let admit = {
			let pacer = request.pacer();
			let remote = lifecycle.sessions.as_ref().and_then(|_| request.live_remote());
			let admission = admission.clone();
			let lifecycle = lifecycle.clone();
			async move { lifecycle.admit(&admission, pacer, remote).await }
		};
		// Abandoned at the drain deadline, so the deadline bounds this task and its
		// socket like it bounds a session, and at the handshake deadline, so a peer
		// cannot hold the connection open behind a decision that never comes.
		// Boxed: the admission future is large, and nesting it inline overflows debug stacks.
		let admitted = tokio::select! {
			biased;
			admitted = Box::pin(lifecycle.on(shared.as_ref(), admit)) => admitted?,
			() = request.expired() => {
				lifecycle.cluster.shared.refusals.record(RefusalKind::Unavailable, &admission);
				return Err(anyhow::Error::new(moq_net::Error::Timeout).context("admission timed out"));
			}
		};
		let (admitted, registration) = match admitted {
			Ok(admitted) => admitted,
			Err(err) => {
				request.reject(err.code).await;
				return Err(err.source);
			}
		};

		answer(request, admitted, registration, Some(&lifecycle), &lifecycle.shutdown).await
	}
}

/// Answer an admitted SETUP and return its supervision. Only relay-owned connections
/// have a lifecycle, which supplies their transport limits, runtime and drain.
pub(crate) async fn answer<R: Incoming>(
	request: R,
	admitted: cluster::Scoped,
	registration: Option<crate::session::Registration>,
	lifecycle: Option<&Lifecycle>,
	shutdown: &crate::shutdown::Observer,
) -> anyhow::Result<Supervision> {
	let transport = lifecycle.map(|_| request.transport());
	let (request, lease) = request.prepare(admitted).await?;
	// Open the QUIC window under the grant's caps. Embedders own their transport.
	let request = match lifecycle {
		Some(owner) => request.with_quic_limits(owner.cluster.quic_limits(&lease))?,
		None => request,
	};
	// Count the session before SETUP OK and bound the reply by the same drain.
	let serving = shutdown.serve();
	let reply = if let Some(owner) = lifecycle {
		// An io_uring worker needs the shared runtime to wait for expiry.
		let shared = request.shared().cloned();
		let shutdown = shutdown.clone();
		tokio::select! {
			biased;
			_ = owner.on(shared.as_ref(), async move { shutdown.expired().await }) => None,
			reply = request.ok(lease) => Some(reply),
		}
	} else {
		shutdown.until_deadline(request.ok(lease)).await
	};
	let Some(reply) = reply else {
		anyhow::bail!("the SETUP reply was still pending at the drain deadline");
	};
	let (session, lease, driver) = reply?;
	if let Some(transport) = transport {
		tracing::info!(version = %session.protocol(), %transport, "negotiated");
	}
	// Joined rather than awaited in turn, for a driver that runs only when polled. A
	// spawned driver's panic still surfaces here, so it cannot look like cancellation.
	// Mapped, not awaited in an async block, which would hold a second copy of the
	// session's state beside the one `hold` holds.
	Ok(
		futures_util::future::join(hold(session, lease, serving, registration), R::drive(driver))
			.map(|(result, driven)| {
				driven?;
				result
			})
			.boxed(),
	)
}

/// A started session's supervision, which runs until the session closes.
type Supervision = futures_util::future::BoxFuture<'static, anyhow::Result<()>>;

/// The span every line about one connection logs under, on whichever runtime emits it.
fn span(id: u64, remote: Option<std::net::SocketAddr>) -> tracing::Span {
	tracing::info_span!(
		"conn",
		id,
		remote = remote.map(tracing::field::display),
		path = tracing::field::Empty,
		session = tracing::field::Empty,
		implementation = tracing::field::Empty
	)
}

impl Lifecycle {
	fn new(cluster: cluster::Cluster, auth: auth::Auth, remote: Option<std::net::SocketAddr>) -> Self {
		Self {
			id: 0,
			span: span(0, remote),
			remote,
			cluster,
			auth,
			shutdown: crate::shutdown::Observer::disabled(),
			sessions: None,
		}
	}

	pub(crate) fn with_id(mut self, id: u64) -> Self {
		self.id = id;
		self.span = span(id, self.remote);
		self
	}

	pub(crate) fn with_shutdown(mut self, shutdown: crate::shutdown::Observer) -> Self {
		self.shutdown = shutdown;
		self
	}

	pub(crate) fn with_sessions(mut self, sessions: crate::session::Registry) -> Self {
		self.sessions = Some(sessions);
		self
	}

	/// Start the session, then serve it on `shared` when given. The startup shares this
	/// lifecycle, so the task holds no copy of its own for the session's whole life.
	async fn start_then_serve<F>(self: Arc<Self>, shared: Option<tokio::runtime::Handle>, start: Pin<Box<F>>)
	where
		F: std::future::Future<Output = anyhow::Result<Supervision>> + ?Sized,
	{
		match self.isolate(start).await {
			Ok(supervision) => self.serve(shared.as_ref(), supervision).await,
			Err(err) => self.closed(Err(err)),
		}
	}

	/// Supervise a started session, on `runtime` when given, then log its close there: a
	/// worker stopped at shutdown drops its tasks, and the close line with them.
	async fn serve(self: &Arc<Self>, runtime: Option<&tokio::runtime::Handle>, supervision: Supervision) {
		match runtime {
			Some(runtime) => {
				let lifecycle = self.clone();
				runtime.spawn(crate::task::boxed(
					async move { lifecycle.run(supervision).await }.with_current_subscriber(),
				));
			}
			None => self.run(supervision).await,
		}
	}

	/// Supervise a started session in this connection's span, then log its close; a panic
	/// closes it as an error.
	async fn run(&self, supervision: Supervision) {
		let result = self.isolate(supervision).await;
		self.closed(result);
	}

	/// Run `task` in this connection's span, returning a panic as an error.
	///
	/// The task comes boxed: an async fn keeps its arguments for its whole life, so a task
	/// passed inline would stay in the caller's state after it finished.
	async fn isolate<T, F>(&self, task: std::pin::Pin<Box<F>>) -> anyhow::Result<T>
	where
		F: std::future::Future<Output = anyhow::Result<T>> + ?Sized,
	{
		moq_tokio::panic::isolate(task)
			.instrument(self.span.clone())
			.await
			.unwrap_or_else(|| Err(anyhow::anyhow!("connection panicked")))
	}

	/// Logged here, under the span's own target, so every transport pairs its `conn{id=N}`
	/// with its close under one log filter.
	fn closed(&self, result: anyhow::Result<()>) {
		let _span = self.span.enter();
		match result {
			Ok(()) => tracing::info!(id = self.id, "connection closed"),
			Err(err) => tracing::warn!(id = self.id, %err, "connection closed"),
		}
	}

	/// Run `task` on `runtime`, or in place without one; see [`shared`](Self::shared).
	async fn on<T: Send + 'static>(
		&self,
		runtime: Option<&tokio::runtime::Handle>,
		task: impl std::future::Future<Output = T> + Send + 'static,
	) -> anyhow::Result<T> {
		match runtime {
			Some(runtime) => self.shared(runtime, task).await,
			None => Ok(task.await),
		}
	}

	/// Keep the connection span across a worker-to-shared-runtime handoff and return panics to its owner.
	/// Dropping the returned future aborts the task, so it never outlives its connection.
	async fn shared<T: Send + 'static>(
		&self,
		runtime: &tokio::runtime::Handle,
		task: impl std::future::Future<Output = T> + Send + 'static,
	) -> anyhow::Result<T> {
		use anyhow::Context as _;

		struct AbortOnDrop(tokio::task::AbortHandle);
		impl Drop for AbortOnDrop {
			fn drop(&mut self) {
				self.0.abort();
			}
		}

		let task = runtime.spawn(crate::task::boxed(
			moq_tokio::panic::isolate(task)
				.instrument(self.span.clone())
				.with_current_subscriber(),
		));
		let _abort = AbortOnDrop(task.abort_handle());
		task.await
			.context("connection task failed")?
			.ok_or_else(|| anyhow::anyhow!("connection task panicked"))
	}

	/// Admit `request`, holding its connection to a capped grant through `pacer`, or
	/// refusing a capped grant without one.
	async fn admit(
		&self,
		request: &moq_auth::Request,
		pacer: Option<auth::Pacer>,
		remote: Option<moq_tokio::server::RemoteAddr>,
	) -> Result<(cluster::Scoped, Option<crate::session::Registration>), Rejection> {
		// Peer-controlled fields are recorded escaped rather than displayed raw.
		self.span
			.record("path", tracing::field::debug(crate::refusals::dialed(request)));
		self.span.record("session", &request.id);
		if let Some(implementation) = &request.implementation {
			self.span
				.record("implementation", tracing::field::debug(implementation));
		}
		let admitted = self.shutdown.admit(self.authorize(request, pacer, remote)).await;
		// Cluster admission records its own refusals; LAN and drain refusals are recorded here.
		if let Err(err) = &admitted
			&& let Some(refusal) = err.refusal
		{
			self.cluster.shared.refusals.record(refusal, request);
		}
		admitted
	}

	async fn authorize(
		&self,
		request: &moq_auth::Request,
		pacer: Option<auth::Pacer>,
		remote: Option<moq_tokio::server::RemoteAddr>,
	) -> Result<(cluster::Scoped, Option<crate::session::Registration>), Rejection> {
		if cluster::Cluster::is_lan_path(&request.path) {
			let Some(presented) = cluster::Cluster::lan_credential(&request.path) else {
				return Err(Rejection {
					code: moq_net::SessionError::Unauthorized,
					refusal: Some(RefusalKind::Membership),
					source: anyhow::anyhow!("LAN peer did not present a membership proof"),
				});
			};
			match self.cluster.verify_lan_credential(presented) {
				Some(true) => {
					tracing::info!("accepted LAN peer");
					let lease = self.auth.admit_fixed("/", self.cluster.lan_peer_grant());
					return Ok((self.cluster.scope_lan(lease, request)?, None));
				}
				Some(false) => {
					return Err(Rejection {
						code: moq_net::SessionError::Unauthorized,
						refusal: Some(RefusalKind::Membership),
						source: anyhow::anyhow!("LAN peer did not present this listener's membership proof"),
					});
				}
				None => {
					return Err(Rejection {
						code: moq_net::SessionError::Unauthorized,
						refusal: Some(RefusalKind::Membership),
						source: anyhow::anyhow!("/.cluster request refused: LAN discovery is not enabled"),
					});
				}
			}
		}
		if request.tls.is_some() {
			tracing::debug!("client certificate verified; reported to the auth server");
		}
		// Before the decider is asked, so a push while it answers is kept for the session.
		let sessions = self.sessions.as_ref();
		let registration = sessions.map(|sessions| sessions.admitting(request.clone(), remote));
		let admitted = self
			.cluster
			.admit_session(&self.auth, request.clone(), pacer)
			.await
			.map_err(|err| {
				// Cluster admission owns this refusal; only local/drain refusals remain here.
				Rejection {
					code: moq_net::SessionError::from(&err),
					refusal: None,
					source: err.into(),
				}
			})?;
		if let Some(registration) = &registration {
			registration.admitted();
		}
		Ok((admitted, registration))
	}
}

/// Hold an accepted session open for as long as its lease allows.
///
/// Public so an embedder running its own accept loop (`moq --listen`) holds a
/// session the same way the relay does. Pass the [`session::Registration`](crate::session::Registration)
/// from [`Registry::register`](crate::session::Registry::register) so a push on
/// the internal listener re-checks this lease; `None` for a session that is
/// not in the table. Take `serving` with [`Observer::serve`](crate::shutdown::Observer::serve)
/// before the SETUP reply.
///
/// The lease is the decider's live word on the grant: a re-check re-authorizes the
/// session in place, narrower or wider, and when it stops covering the session
/// ([`auth::Lease::ended`]) the session closes with the reason, except that a
/// connection lease, or the last credential left, revoked with
/// [`Reconnect`](moq_auth::lease::Reason::Reconnect) drains it as a shutdown would, while the relay keeps running. The session's own
/// close is reported back through the lease as the `end` event, and this returns only
/// once the decider heard it (bounded by the auth client's request timeout). Either
/// way, a relay shutdown drains the session with a GOAWAY instead of cutting it off,
/// and its drain waits for this to return, past its deadline if the cleanup needs it.
/// While either drain runs, the lease stays enforced: other credentials still narrow,
/// expire, or close the session, and in-band AUTH requests keep being verified.
///
/// A client session that starts or stops publishing has its lease re-checked with
/// [`publishing`](moq_auth::Request::publishing), so the decider can cap concurrent
/// publishers. That counts announcements in the session's stats context, which
/// [`Cluster::scope`](cluster::Cluster::scope) attaches, and a caller scoping its own session
/// attaches to the request and [the lease](auth::Lease::with_stats). A cluster link is never
/// re-checked for it.
///
/// The session handle is `Send + Sync` whatever transport carries it, so this
/// runs on the shared runtime even for sessions a pinned QUIC worker drives.
pub fn supervise(
	session: moq_net::Session,
	lease: auth::Lease,
	serving: crate::shutdown::Serving,
	registration: Option<crate::session::Registration>,
) -> impl std::future::Future<Output = anyhow::Result<()>> {
	hold(session.into(), lease, serving, registration)
}

/// [`supervise`], for a session already shared.
fn hold(
	session: Session,
	lease: auth::Lease,
	mut serving: crate::shutdown::Serving,
	registration: Option<crate::session::Registration>,
) -> impl std::future::Future<Output = anyhow::Result<()>> {
	if let Some(registration) = &registration {
		registration.established(&session, &lease);
	}
	serving.admitted(&lease);
	let mut publishing = Publishing::new(&lease);
	let mut lease = lease.authorizing(session.handle());
	let stats = lease.stats.clone();
	let mut shutdown = serving.shutdown.clone();
	// An async block, not an async fn: an async fn stores each argument twice, as a capture and
	// as a local, and this future lives as long as the session.
	// The arguments above are bound when this is called, not on the first poll: any setup that
	// can panic belongs inside the block, where the caller's isolation catches it.
	// The drains are boxed: they run once, at the session's end, and inline they would size
	// every session's future for them.
	async move {
		// Each arm takes `reported` just before it ends the lease, which consumes it: held from the
		// start, its wait would size this future for the session's whole life.
		let (result, reported) = loop {
			tokio::select! {
				// A close withdraws every in-band credential too, so the lease can end with
				// it; the close is the cause, not a revocation.
				biased;
				closed = session.closed() => {
					let reported = lease.reported();
					lease.close(session::reason(&closed), session.bytes());
					break (Err(closed.into()), reported);
				}
				ended = lease.outcome() => {
					let why = match ended {
						auth::Ended::Drain => {
							// The session keeps the reconnecting credential's grant until the peer
							// leaves or the deadline closes it, as a shutdown drain does, even past
							// the grant's expiry.
							tracing::info!("lease asks the session to reconnect; draining session");
							let drain = serving.reconnect(&session);
							Box::pin(draining(&session, &mut lease, &registration, &mut publishing, drain, moq_auth::lease::Reason::Reconnect)).await
						}
						auth::Ended::Close(why) => {
							tracing::info!(?why, "lease ended, closing session");
							let ours = why.error();
							session.abort(ours.clone());
							// A close withdraws every credential before the session reports it, so
							// `Dropped` is that close unless the session ended by the abort above:
							// then the peer withdrew its last credential.
							if why.reason == moq_auth::lease::Reason::Dropped {
								let closed = session.closed().await;
								let reason = session::reason(&closed);
								if reason != session::reason(&ours) {
									let reported = lease.reported();
									lease.close(reason, session.bytes());
									break (Err(closed.into()), reported);
								}
							}
							why
						}
					};
					let reported = lease.reported();
					lease.conclude(why, session.bytes());
					break (Ok(()), reported);
				}
				_ = shutdown.started() => {
					tracing::info!("relay shutting down; draining session");
					// Empty URI: "reconnect to me" (the relay is restarting). The session's
					// machine runs on its own, so the GOAWAY still reaches the wire while
					// we wait here, and the drain deadline closes it if the peer stays.
					let drain = serving.drain(&session);
					let why = Box::pin(draining(&session, &mut lease, &registration, &mut publishing, drain, moq_auth::lease::Reason::Shutdown)).await;
					let reported = lease.reported();
					lease.conclude(why, session.bytes());
					break (Ok(()), reported);
				}
				() = nudged(&registration) => lease.revalidate(),
				now = publishing.changed() => lease.set_publishing(now),
			}
		};
		// Abort requests are executed by the driver, so observe the transport close first.
		session.closed().await;
		// Before the drain sees the session leave, which may publish the final stats.
		stats.disconnect();
		serving.closed();
		if let Some(registration) = &registration {
			registration.closed();
		}
		// Keep `serving` and the registration until the end report finishes.
		reported.await;
		result
	}
}

/// Run `drain` while the lease stays enforced: a credential that ends mid-drain is
/// withdrawn at once, in-band AUTH keeps attaching, and a lease that stops covering the
/// session closes it before the deadline. Returns the verdict the session ended with,
/// `drained` when the drain ran its course or the peer's credentials went without a verdict.
async fn draining(
	session: &Session,
	lease: &mut auth::Lease,
	registration: &Option<crate::session::Registration>,
	publishing: &mut Publishing,
	drain: impl std::future::Future<Output = ()>,
	drained: moq_auth::lease::Reason,
) -> auth::Verdict {
	tokio::pin!(drain);
	loop {
		tokio::select! {
			biased;
			() = &mut drain => return drained.into(),
			ended = lease.outcome() => match ended {
				// Already draining: the credential asking keeps its grant until the drain ends.
				auth::Ended::Drain => {}
				auth::Ended::Close(why) => {
					tracing::info!(?why, "lease ended while draining, closing session");
					session.abort(why.error());
					// The drain counts the session until it has left.
					(&mut drain).await;
					// A close withdraws every credential before the session reports it, so
					// `Dropped` is the close this drain caused, not a verdict of the decider's.
					return match why.reason {
						moq_auth::lease::Reason::Dropped => drained.into(),
						_ => why,
					};
				}
			},
			() = nudged(registration) => lease.revalidate(),
			now = publishing.changed() => lease.set_publishing(now),
		}
	}
}

/// Whether a client session holds any broadcast announced to this relay.
struct Publishing {
	/// `None` for a cluster link, which forwards what other sessions publish.
	stats: Option<moq_net::stats::Session>,
	seen: bool,
}

impl Publishing {
	fn new(lease: &auth::Lease) -> Self {
		Self {
			stats: lease.granted().link.is_none().then(|| lease.stats.clone()),
			seen: false,
		}
	}

	/// Resolves with the new state once the session's first broadcast starts or its last ends.
	/// One that starts and ends between polls is not a change.
	async fn changed(&mut self) -> bool {
		let Some(stats) = &self.stats else {
			return std::future::pending().await;
		};
		let seen = self.seen;
		self.seen = kio::wait(|waiter| stats.poll_publishing(waiter, seen)).await;
		self.seen
	}
}

/// Resolves when a push on the internal listener asks the session to re-check its lease.
async fn nudged(registration: &Option<crate::session::Registration>) {
	match registration {
		Some(registration) => registration.nudged().await,
		None => std::future::pending().await,
	}
}

#[cfg(test)]
#[path = "../tests/integration/logs.rs"]
pub(crate) mod logs;

#[cfg(test)]
mod close_tests;

#[cfg(test)]
mod drain_tests;

#[cfg(test)]
mod tests {
	use super::*;

	/// A panic in the ring's supervision, after the worker handed it to the shared runtime, still
	/// logs the connection's close.
	#[tokio::test(start_paused = true)]
	async fn shared_supervision_panic_logs_the_connection_close() {
		use tracing_subscriber::layer::SubscriberExt;
		let logs = super::logs::Logs::default();
		let subscriber = tracing_subscriber::fmt()
			.with_ansi(false)
			.with_writer(logs.clone())
			.finish()
			.with(
				tracing_subscriber::filter::Targets::new().with_target("moq_relay::connection", tracing::Level::INFO),
			);
		let _logging = tracing::subscriber::set_default(subscriber);
		let cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
		let (auth, _admissions) = auth::Auth::embedded("test");
		let lifecycle = Lifecycle::new(cluster, auth, None).with_id(42);
		let supervision = async {
			panic!("injected supervision panic");
			#[expect(
				unreachable_code,
				reason = "the panic is the point; the `Ok` names the future's output type"
			)]
			Ok::<_, anyhow::Error>(())
		};
		Arc::new(lifecycle)
			.serve(Some(&tokio::runtime::Handle::current()), supervision.boxed())
			.await;
		logs.wait_for("connection closed").await;
		let text = logs.text();
		assert!(text.contains("conn{id=42}"), "{text}");
		assert!(
			text.contains("connection closed id=42 err=connection panicked"),
			"{text}"
		);
		assert_eq!(text.matches("connection closed").count(), 1, "{text}");
	}
}
