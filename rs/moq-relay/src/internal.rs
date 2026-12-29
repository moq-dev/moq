//! Internal (ops) listener.
//!
//! A tiny plain-HTTP server, separate from the customer-facing [`Web`](crate::web::Web)
//! server, for endpoints that should never touch the public port. It's a
//! trusted-plane surface named for WHO may reach it, not for any single
//! endpoint, so it's the home for operational endpoints in general.
//!
//! Today it serves:
//! - `/metrics` (with the `metrics` feature) - this node's own traffic counters as OpenMetrics text
//!   exposition, plus the accept-loop health of its TCP listeners
//!   (`with_listeners`) and the per-worker health of
//!   its io_uring runtime, the expiry of the TLS certificates it serves
//!   (`with_certificates`), what the group cache holds, and the
//!   progress of a shutdown drain ([`with_shutdown`](Internal::with_shutdown)). A distinct plane
//!   from both the customer `web` surface and the MoQ `.stats` broadcast: the same
//!   atomics, but a different transport and audience (an ops scraper, not a
//!   customer or the dashboard/billing aggregators). The runtime counters are
//!   Prometheus-only on purpose: they describe this process, not the traffic
//!   crossing it, so they have no place on the `moq-stats` wire.
//! - `/health` - a liveness mirror of the public probe, for internal checks
//!   that don't want to hit the customer port.
//! - `/ready` - a readiness mirror of the public probe: `503` once a shutdown drain
//!   starts ([`with_shutdown`](Internal::with_shutdown)).
//! - `/nodes` - configured outbound cluster peers, live transports, and connect history.
//! - `/sessions` and `/sessions/revalidate` - list or nudge live sessions on
//!   this node. A push only causes a re-check, so a caller on this trusted
//!   plane gains nothing a scheduled cadence would not do.
//!
//! Everything here is unauthenticated, so bind it only to a trusted plane -
//! loopback for a co-located scraper/agent, or a private overlay address; see
//! [`Config::listen`]. Browser requests carrying `Origin` are refused. The
//! request authority must name the accepted socket's local IP and port, or
//! `localhost` for a loopback connection. DNS names and forwarded hosts are not
//! trusted. Unset by default (opt-in). A push can only cause
//! re-checks, never close a session on its own, so it belongs on this plane.

use std::net;

use anyhow::Context as _;
use axum::{
	Json, Router,
	extract::{RawQuery, State},
	http::{self, StatusCode},
	response::{IntoResponse, Response},
	routing::{get, post},
};
use axum_server::accept::Accept;

#[cfg(feature = "metrics")]
mod metrics;

/// Configuration for the internal (ops) listener.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Socket address for the internal listener (plain HTTP), serving the ops
	/// endpoints (`/metrics`, `/health`, `/ready`, `/nodes`, `/sessions`, and
	/// `/sessions/revalidate`).
	///
	/// These endpoints are unauthenticated, so bind it only to a trusted plane:
	/// loopback (e.g. `127.0.0.1:9101`) for a co-located scraper/agent, or a
	/// private overlay address. Never the public internet. Plain HTTP is
	/// intentional: on loopback there's nothing to encrypt, and a private
	/// overlay (e.g. a mesh VPN) already provides transport encryption and peer
	/// identity. Unset (the default) disables the listener entirely.
	#[usage(
		name = "internal-listen",
		long = "internal-listen",
		env = "MOQ_INTERNAL_LISTEN",
		setting = "internal.listen"
	)]
	pub listen: Option<net::SocketAddr>,
}

/// The internal (ops) service: a plain-HTTP server over the node's stats
/// registry ([`moq_net::stats::Registry`]).
pub struct Internal {
	timeout: Option<std::time::Duration>,
	config: Config,
	health: moq_tokio::accept::Health,
	state: InternalState,
	listener: Option<net::TcpListener>,
	addr: Option<net::SocketAddr>,
}

#[derive(Clone)]
struct InternalState {
	nodes: Option<crate::cluster::Peers>,
	sessions: crate::session::Registry,
	shutdown: Option<crate::shutdown::Observer>,
	#[cfg(feature = "metrics")]
	metrics: metrics::Metrics,
}

impl Internal {
	/// Create the service. The `metrics` feature uses the node's stats registry for `/metrics`.
	pub fn new(config: Config, stats: moq_net::stats::Registry) -> Self {
		let health = moq_tokio::accept::Health::new("internal");
		#[cfg(not(feature = "metrics"))]
		drop(stats);
		Self {
			timeout: Some(moq_net::server::DEFAULT_TIMEOUT),
			state: InternalState {
				nodes: None,
				sessions: crate::session::Registry::new(),
				shutdown: None,
				#[cfg(feature = "metrics")]
				metrics: metrics::Metrics::new(stats, config.listen.map(|_| health.clone())),
			},
			config,
			health,
			listener: None,
			addr: None,
		}
	}

	pub(crate) fn with_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
		self.timeout = timeout;
		self
	}

	/// Serve `listener`, already bound, in place of binding `internal.listen`.
	pub(crate) fn with_bound(mut self, listener: Option<net::TcpListener>) -> anyhow::Result<Self> {
		if let Some(listener) = listener {
			self.listening(listener)?;
		}
		Ok(self)
	}

	/// Bind the configured listener now, so [`addr`](Self::addr) reports an ephemeral port before serving.
	pub fn bind(mut self) -> anyhow::Result<Self> {
		if let Some(listen) = self.config.listen
			&& self.listener.is_none()
		{
			let listener = moq_tokio::bind::tcp(listen)
				.with_context(|| format!("failed to bind internal listener at {listen}"))?;
			self.listening(listener)?;
		}
		Ok(self)
	}

	/// Keep the bound `listener`, logging its address and warning when other hosts may reach it.
	fn listening(&mut self, listener: net::TcpListener) -> anyhow::Result<()> {
		let addr = listener
			.local_addr()
			.context("failed to resolve internal bind address")?;
		tracing::info!(%addr, kind = "internal", "listening");
		// Canonical, so an IPv4-mapped loopback counts as loopback.
		if !addr.ip().to_canonical().is_loopback() {
			tracing::warn!(%addr, "internal listener is unauthenticated and not on loopback; expose it only to a trusted network");
		}
		self.addr = Some(addr);
		self.listener = Some(listener);
		Ok(())
	}

	/// The bound address after [`bind`](Self::bind) or [`crate::Relay::load`], if configured.
	pub fn addr(&self) -> Option<net::SocketAddr> {
		self.addr
	}

	/// Report the sessions a shutdown drain is still waiting on at `/metrics`, and
	/// answer `503` at `/ready` once it starts.
	pub fn with_shutdown(mut self, shutdown: crate::shutdown::Observer) -> Self {
		self.state.shutdown = Some(shutdown);
		self
	}

	/// Attach the relay cluster used to serve the `/nodes` topology snapshot, and
	/// the refused-session counts and its cache pool's usage at `/metrics`.
	pub fn with_cluster(mut self, cluster: &crate::cluster::Cluster) -> Self {
		self.state.nodes = Some(cluster.peers());
		#[cfg(feature = "metrics")]
		self.state.metrics.attach(cluster);
		self
	}

	/// Attach the live session table served at `/sessions` and nudged at
	/// `/sessions/revalidate`.
	pub fn with_sessions(mut self, sessions: crate::session::Registry) -> Self {
		self.state.sessions = sessions;
		self
	}

	/// Build the ops router (`/metrics`, `/health`, `/ready`, `/nodes`, `/sessions`),
	/// returning a state-erased [`Router`] an embedder can extend (`merge`/`nest`
	/// its own ops routes) before handing it to [`crate::Relay::with_internal`] or
	/// [`serve`](Self::serve).
	///
	/// Anything merged in inherits this listener's "unauthenticated,
	/// trusted-plane-only" contract; see the module docs. [`serve`](Self::serve)
	/// applies the Origin and authority policy to the completed router.
	pub fn routes(&self) -> Router {
		let router = Router::new();
		#[cfg(feature = "metrics")]
		let router = router.route("/metrics", get(metrics::serve));
		router
			.route("/health", get(serve_health))
			.route("/ready", get(serve_ready))
			.route("/nodes", get(serve_nodes))
			.route("/sessions", get(serve_sessions))
			.route("/sessions/revalidate", post(revalidate_sessions))
			.with_state(self.state.clone())
	}

	/// Serve `app` on [`Config::listen`] until it shuts down.
	///
	/// The mirror of [`Web::serve`](crate::web::Web::serve): the caller builds `app`
	/// from [`routes`](Self::routes) plus whatever extra ops routes it merged in,
	/// and this owns the listener. Every route refuses `Origin` and requires the
	/// request authority to match the connection's local IP and port (`localhost`
	/// is also accepted on loopback). An embedder that binds the socket itself
	/// instead would fork both the socket options and the disabled-listener
	/// contract below.
	///
	/// When no listen address is configured the future stays pending (never
	/// resolves), so it drops cleanly into a `select!` as a disabled no-op -
	/// mirroring how the relay treats other optional services.
	pub async fn serve(self, app: Router) -> anyhow::Result<()> {
		let Internal {
			listener,
			health,
			timeout,
			..
		} = self.bind()?;
		let Some(listener) = listener else {
			std::future::pending::<()>().await;
			return Ok(());
		};

		// No blanket "…server failed" context here: the caller (main.rs) adds
		// that single top-level layer, matching `Web::serve` / `Cluster::run`.
		// No accept-time work: the ops router never hands a connection to qmux, so
		// capturing a descriptor per health check would spend one for nothing.
		crate::listener::server(
			listener,
			crate::listener::Config {
				health,
				timeout,
				shutdown: None,
				pre_handshake: moq_tokio::source::Limit::pre_handshake_shared(),
			},
			InternalAcceptor,
		)?
		.serve(app.into_make_service())
		.await?;
		Ok(())
	}

	/// Serves the default ops router on the configured listener until it shuts
	/// down. Convenience for the standalone binary; equivalent to
	/// `internal.serve(internal.routes())`.
	pub async fn run(self) -> anyhow::Result<()> {
		let app = self.routes();
		self.serve(app).await
	}
}

/// Apply the policy after an embedder has finished assembling its router, using
/// the accepted socket's destination even when the listener binds a wildcard.
#[derive(Clone)]
struct InternalAcceptor;

impl<S> Accept<crate::listener::Accepted, S> for InternalAcceptor {
	type Stream = crate::listener::Accepted;
	type Service = InternalService<S>;
	type Future = std::future::Ready<std::io::Result<(Self::Stream, Self::Service)>>;

	fn accept(&self, stream: Self::Stream, inner: S) -> Self::Future {
		std::future::ready(
			stream
				.local_addr()
				.map(|local| (stream, InternalService { inner, local })),
		)
	}
}

#[derive(Clone)]
struct InternalService<S> {
	inner: S,
	local: net::SocketAddr,
}

impl<S, B> tower_service::Service<http::Request<B>> for InternalService<S>
where
	S: tower_service::Service<http::Request<B>, Response = Response>,
{
	type Response = Response;
	type Error = S::Error;
	type Future = futures_util::future::Either<S::Future, std::future::Ready<Result<Response, S::Error>>>;

	fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: http::Request<B>) -> Self::Future {
		if allows_request(&request, self.local) {
			futures_util::future::Either::Left(self.inner.call(request))
		} else {
			futures_util::future::Either::Right(std::future::ready(Ok(StatusCode::FORBIDDEN.into_response())))
		}
	}
}

fn allows_request<B>(request: &http::Request<B>, local: net::SocketAddr) -> bool {
	// Origin alone blocks a cross-site form POST to the literal loopback IP.
	// Authority validation also blocks same-origin reads through DNS rebinding.
	if request.headers().contains_key(http::header::ORIGIN) {
		return false;
	}
	// HTTP/1.1 carries one Host header, HTTP/2 and absolute-form requests a URI
	// authority. At least one must be present, and each present must name this socket.
	let mut hosts = request.headers().get_all(http::header::HOST).iter();
	let host = match (hosts.next(), hosts.next()) {
		(None, _) => None,
		(Some(host), None) => match http::uri::Authority::try_from(host.as_bytes()) {
			Ok(host) => Some(host),
			Err(_) => return false,
		},
		(Some(_), Some(_)) => return false,
	};
	let mut authorities = host.iter().chain(request.uri().authority()).peekable();
	authorities.peek().is_some() && authorities.all(|authority| owns_authority(authority, local))
}

fn owns_authority(authority: &http::uri::Authority, local: net::SocketAddr) -> bool {
	let port = match authority.port_u16() {
		Some(port) => port,
		None if authority.as_str() == authority.host() => 80,
		None => return false,
	};
	if port != local.port() || authority.as_str().contains('@') {
		return false;
	}
	let host = authority.host();
	if host.eq_ignore_ascii_case("localhost") {
		// A dual-stack wildcard bind reports an IPv4 peer as `::ffff:127.0.0.1`.
		return local.ip().to_canonical().is_loopback();
	}
	let host = host
		.strip_prefix('[')
		.and_then(|host| host.strip_suffix(']'))
		.unwrap_or(host);
	host.parse::<net::IpAddr>()
		.is_ok_and(|ip| ip.to_canonical() == local.ip().to_canonical())
}

/// Liveness probe mirror for the internal listener. Always `200 ok`. The
/// customer-facing [`Web`](crate::web::Web) server serves its own public `/health`;
/// this one lets an internal prober check the process over the trusted plane
/// without touching the public port.
async fn serve_health() -> Response {
	(StatusCode::OK, "ok\n").into_response()
}

/// Readiness probe mirror for the internal listener. Always ready without a
/// shutdown observer, since no drain is known.
async fn serve_ready(State(state): State<InternalState>) -> Response {
	crate::web::ready_response(state.shutdown.is_some_and(|shutdown| shutdown.is_draining()))
}

/// Configured outbound cluster peers, their live sessions and connection history. Accepted
/// peer sessions are omitted, since a peer declares no URL to list it under.
async fn serve_nodes(State(state): State<InternalState>) -> Json<crate::cluster::PeerSnapshot> {
	Json(state.nodes.map(|mut nodes| nodes.snapshot()).unwrap_or_default())
}

/// Live sessions matching the query filter: the dry run for a selector.
/// `query` is omitted from each entry so a jwt on the plane cannot be replayed.
async fn serve_sessions(RawQuery(query): RawQuery, State(state): State<InternalState>) -> Response {
	match crate::session::Filter::from_query(query.as_deref()) {
		Ok(filter) => Json(crate::session::List {
			sessions: state.sessions.list(&filter),
		})
		.into_response(),
		Err(err) => err.into_response(),
	}
}

/// Nudge every matching session to re-check now. The re-checks run in the
/// background; their outcome arrives as `end` events. No match is 200 with an
/// empty list, not a 404.
async fn revalidate_sessions(RawQuery(query): RawQuery, State(state): State<InternalState>) -> Response {
	match crate::session::Filter::from_query(query.as_deref()) {
		Ok(filter) => {
			let ids = state.sessions.revalidate(&filter);
			let status = if ids.is_empty() {
				StatusCode::OK
			} else {
				StatusCode::ACCEPTED
			};
			(status, Json(crate::session::Nudged { ids })).into_response()
		}
		Err(err) => err.into_response(),
	}
}

#[cfg(test)]
mod tests;
