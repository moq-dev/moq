//! Internal (ops) listener.
//!
//! A tiny plain-HTTP server, separate from the customer-facing [`Web`](crate::web::Web)
//! server, for endpoints that should never touch the public port. It's a
//! trusted-plane surface named for WHO may reach it, not for any single
//! endpoint, so it's the home for operational endpoints in general.
//!
//! Today it serves:
//! - `/metrics` - this node's own traffic counters as OpenMetrics text
//!   exposition, plus the accept-loop health of its TCP listeners
//!   ([`with_listeners`](Internal::with_listeners)) and the per-worker health of
//!   its io_uring runtime, the expiry of the TLS certificates it serves
//!   ([`with_certificates`](Internal::with_certificates)), what the group cache holds, and the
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
use prometheus_client::{
	collector::Collector,
	encoding::{DescriptorEncoder, EncodeGaugeValue, EncodeLabelSet, EncodeMetric},
	metrics::{MetricType, counter::ConstCounter, gauge::ConstGauge, info::Info},
};

/// One io_uring worker's counters, as `Internal::with_uring` takes them.
///
/// Uninhabited when the relay is built without the io_uring listener, so the
/// list is always empty there and the renderer skips itself, rather than
/// `cfg`-ing the two fields, the two struct literals that fill them, and the
/// renderer's signature separately.
#[cfg(uring)]
type UringWorker = moq_uring::metrics::Metrics;

/// One io_uring worker's counters. See the io_uring build's alias.
#[cfg(not(uring))]
type UringWorker = std::convert::Infallible;

/// Configuration for the internal (ops) listener.
#[derive(usage_rs::Args, Clone, Debug, serde::Deserialize, serde::Serialize, Default)]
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
	stats: moq_net::stats::Registry,
	nodes: Option<crate::cluster::Peers>,
	refusals: Option<crate::refusals::Refusals>,
	pool: Option<moq_net::cache::PoolWeak>,
	sessions: crate::session::Registry,
	health: moq_tokio::accept::Health,
	listeners: Vec<moq_tokio::accept::Health>,
	certificates: Vec<(&'static str, moq_tokio::tls::Certificates)>,
	tokio: Vec<moq_tokio::quic::Metrics>,
	uring: Vec<UringWorker>,
	demux: Option<moq_tokio::quic::demux::Counters>,
	shutdown: Option<crate::shutdown::Observer>,
	listener: Option<net::TcpListener>,
	addr: Option<net::SocketAddr>,
}

#[derive(Clone)]
struct InternalState {
	stats: moq_net::stats::Registry,
	nodes: Option<crate::cluster::Peers>,
	refusals: Option<crate::refusals::Refusals>,
	pool: Option<moq_net::cache::PoolWeak>,
	sessions: crate::session::Registry,
	listeners: Vec<moq_tokio::accept::Health>,
	certificates: Vec<(&'static str, moq_tokio::tls::Certificates)>,
	tokio: Vec<moq_tokio::quic::Metrics>,
	uring: Vec<UringWorker>,
	demux: Option<moq_tokio::quic::demux::Counters>,
	shutdown: Option<crate::shutdown::Observer>,
}

impl Internal {
	/// Create the service from its config and the node's stats registry.
	pub fn new(config: Config, stats: moq_net::stats::Registry) -> Self {
		// This listener registers itself: it is the one rendering the counters, and
		// its own are evidence about the node (the resources it can run out of are
		// process-wide) rather than about this socket. Only when it will actually run,
		// though: `routes()` is public, so an embedder can merge this surface onto its
		// own listener while `serve` stays disabled, and a zero series for a socket
		// nobody opened is a watch that can never fire.
		let health = moq_tokio::accept::Health::new("internal");
		let listeners = match config.listen {
			Some(_) => vec![health.clone()],
			None => Vec::new(),
		};
		Self {
			timeout: Some(moq_net::server::DEFAULT_TIMEOUT),
			config,
			stats,
			nodes: None,
			refusals: None,
			pool: None,
			sessions: crate::session::Registry::new(),
			health,
			listeners,
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: Vec::new(),
			demux: None,
			shutdown: None,
			listener: None,
			addr: None,
		}
	}

	pub(crate) fn with_tokio(mut self, workers: Vec<moq_tokio::quic::Metrics>) -> Self {
		self.tokio = workers;
		self
	}

	pub(crate) fn with_demux(mut self, counters: Option<moq_tokio::quic::demux::Counters>) -> Self {
		self.demux = counters;
		self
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

	/// Report other listeners' accept health at `/metrics`.
	///
	/// Takes an iterator so the accessors feed it directly, however many listeners
	/// they turn out to describe: [`Web::accept_health`](crate::web::Web::accept_health)
	/// yields an `Option`, [`moq_tokio::Server::accept_health`] a `Vec`, and an
	/// embedder can pass its own. Register every socket on the node, so a scrape
	/// covers the one that actually went quiet.
	///
	/// Register nothing for a listener that isn't running. A permanently-zero series
	/// is worse than an absent one: it reads as a watch that is passing. See
	/// [`moq_tokio::accept`] for that argument, and for why no QUIC backend has
	/// anything to register.
	pub fn with_listeners(mut self, health: impl IntoIterator<Item = moq_tokio::accept::Health>) -> Self {
		for health in health {
			// Two handles under one name would emit the same `listener` label twice,
			// which is a malformed exposition: a scraper is entitled to reject the whole
			// payload, taking the node's traffic counters down with it. Drop the
			// duplicate loudly instead, so one mis-registered listener cannot blind the
			// rest of the endpoint.
			if self.listeners.iter().any(|seen| seen.listener() == health.listener()) {
				tracing::warn!(
					listener = health.listener(),
					"ignoring a second listener registered under a name already in use; \
					 its accept failures will not be reported"
				);
				continue;
			}
			self.listeners.push(health);
		}
		self
	}

	/// Report the certificates each named TLS listener serves at `/metrics`: when they
	/// expire and how many reloads have failed.
	///
	/// Register only listeners that serve TLS, as for [`with_listeners`](Self::with_listeners).
	pub fn with_certificates(
		mut self,
		certificates: impl IntoIterator<Item = (&'static str, moq_tokio::tls::Certificates)>,
	) -> Self {
		for (listener, certificates) in certificates {
			// Dropped loudly for the reason a duplicate in `with_listeners` is.
			if self.certificates.iter().any(|(seen, _)| *seen == listener) {
				tracing::warn!(
					listener,
					"ignoring a second listener registered under a name already in use; \
					 its certificates will not be reported"
				);
				continue;
			}
			self.certificates.push((listener, certificates));
		}
		self
	}

	/// Report the io_uring QUIC workers' runtime counters at `/metrics`.
	///
	/// Takes the counter sets `uring::Workers::metrics` hands out at bind time,
	/// in shard order: the position in the iterator is the `worker` label.
	/// Register them before the threads start, so a worker that never came up
	/// (or has died) still has a series that has stopped moving rather than no
	/// series at all.
	#[cfg(uring)]
	pub(crate) fn with_uring(mut self, workers: impl IntoIterator<Item = UringWorker>) -> Self {
		self.uring.extend(workers);
		self
	}

	/// Report the sessions a shutdown drain is still waiting on at `/metrics`, and
	/// answer `503` at `/ready` once it starts.
	pub fn with_shutdown(mut self, shutdown: crate::shutdown::Observer) -> Self {
		self.shutdown = Some(shutdown);
		self
	}

	/// Attach the relay cluster used to serve the `/nodes` topology snapshot, and
	/// the refused-session counts and its cache pool's usage at `/metrics`.
	pub fn with_cluster(mut self, cluster: &crate::cluster::Cluster) -> Self {
		self.nodes = Some(cluster.peers());
		self.refusals = Some(cluster.shared.refusals.clone());
		// Weak: a strong pool keeps the headroom governor running past the cluster.
		self.pool = Some(cluster.origin.config().pool.downgrade());
		self
	}

	/// Attach the live session table served at `/sessions` and nudged at
	/// `/sessions/revalidate`.
	pub fn with_sessions(mut self, sessions: crate::session::Registry) -> Self {
		self.sessions = sessions;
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
		Router::new()
			.route("/metrics", get(serve_metrics))
			.route("/health", get(serve_health))
			.route("/ready", get(serve_ready))
			.route("/nodes", get(serve_nodes))
			.route("/sessions", get(serve_sessions))
			.route("/sessions/revalidate", post(revalidate_sessions))
			.with_state(InternalState {
				stats: self.stats.clone(),
				nodes: self.nodes.clone(),
				refusals: self.refusals.clone(),
				pool: self.pool.clone(),
				sessions: self.sessions.clone(),
				listeners: self.listeners.clone(),
				certificates: self.certificates.clone(),
				tokio: self.tokio.clone(),
				uring: self.uring.clone(),
				demux: self.demux.clone(),
				shutdown: self.shutdown.clone(),
			})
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
				admission: None,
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
	type Future = futures::future::Either<S::Future, std::future::Ready<Result<Response, S::Error>>>;

	fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: http::Request<B>) -> Self::Future {
		if allows_request(&request, self.local) {
			futures::future::Either::Left(self.inner.call(request))
		} else {
			futures::future::Either::Right(std::future::ready(Ok(StatusCode::FORBIDDEN.into_response())))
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

/// OpenMetrics text metrics for this node's own MoQ traffic counters
/// (bytes/frames/groups, announces, subscriptions, viewers, and connected sessions),
/// summed across broadcasts and split by `tier`/`role`.
///
/// Unauthenticated, which is why it lives on the internal listener rather than
/// the public web one; a scraper needs no JWT. Host system metrics
/// (CPU/memory/disk/network) are deliberately out of scope: run a dedicated node
/// exporter for those, per the relay's separation of concerns. Returns the
/// current cumulative snapshot; a downstream scraper derives rates and live
/// counts (`open - closed`).
async fn serve_metrics(State(state): State<InternalState>) -> Response {
	let mut scrape = Scrape::new(state.stats.snapshot(), &state.listeners, &state.uring);
	scrape.certificates = state.certificates;
	scrape.tokio = state.tokio;
	scrape.demux = state.demux;
	scrape.draining = state.shutdown.map(|shutdown| shutdown.draining_count());
	scrape.refusals = state.refusals.map(|refusals| refusals.snapshot());
	scrape.cache = state
		.pool
		.and_then(|pool| pool.upgrade())
		.map(|pool| CacheUsage::new(&pool));
	(
		[(
			http::header::CONTENT_TYPE,
			"application/openmetrics-text; version=1.0.0; charset=utf-8",
		)],
		scrape.render(),
	)
		.into_response()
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

/// Encode whatever `encode` writes as one OpenMetrics text exposition.
pub(crate) fn render(encode: impl Fn(&mut DescriptorEncoder) -> std::fmt::Result + Send + Sync + 'static) -> String {
	/// The registry only takes collectors, so this adapts a closure into one.
	struct Encode<F>(F);

	impl<F> std::fmt::Debug for Encode<F> {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.debug_struct("Encode").finish_non_exhaustive()
		}
	}

	impl<F: Fn(&mut DescriptorEncoder) -> std::fmt::Result + Send + Sync + 'static> Collector for Encode<F> {
		fn encode(&self, mut encoder: DescriptorEncoder) -> std::fmt::Result {
			(self.0)(&mut encoder)
		}
	}

	let mut registry = prometheus_client::registry::Registry::default();
	registry.register_collector(Box::new(Encode(encode)));
	let mut body = String::new();
	// Writing to a String cannot fail, and nothing here fails on its own.
	let _ = prometheus_client::encoding::text::encode(&mut body, &registry);
	body
}

/// One metric family: its HELP/TYPE header, then a sample per label set.
pub(crate) fn family<L: EncodeLabelSet, M: EncodeMetric>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	kind: MetricType,
	rows: impl IntoIterator<Item = (L, M)>,
) -> std::fmt::Result {
	let mut family = encoder.encode_descriptor(name, help, None, kind)?;
	for (labels, metric) in rows {
		metric.encode(family.encode_family(&labels)?)?;
	}
	Ok(())
}

/// A labeled counter family. The name leaves off `_total`, which the encoder
/// appends to every sample.
pub(crate) fn counter<L: EncodeLabelSet>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	rows: impl IntoIterator<Item = (L, u64)>,
) -> std::fmt::Result {
	let rows = rows
		.into_iter()
		.map(|(labels, value)| (labels, ConstCounter::new(value)));
	family(encoder, name, help, MetricType::Counter, rows)
}

/// A labeled gauge family.
fn gauge<L: EncodeLabelSet, V: EncodeGaugeValue>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	rows: impl IntoIterator<Item = (L, V)>,
) -> std::fmt::Result {
	let rows = rows.into_iter().map(|(labels, value)| (labels, ConstGauge::new(value)));
	family(encoder, name, help, MetricType::Gauge, rows)
}

/// An unlabeled family with its one sample. A counter's name leaves off `_total`.
pub(crate) fn single(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	metric: impl EncodeMetric,
) -> std::fmt::Result {
	metric.encode(encoder.encode_descriptor(name, help, None, metric.metric_type())?)
}

/// Everything one `/metrics` scrape reports, read when the scrape arrives.
///
/// The counters already live in atomics behind [`moq_net::stats::Registry`] and
/// the other sources, so a scrape reads them into a fresh `prometheus-client`
/// registry rather than mirroring them into live metrics on the hot path.
struct Scrape {
	stats: moq_net::stats::Snapshot,
	listeners: Vec<moq_tokio::accept::Health>,
	certificates: Vec<(&'static str, moq_tokio::tls::Certificates)>,
	tokio: Vec<moq_tokio::quic::Metrics>,
	uring: Vec<UringWorker>,
	demux: Option<moq_tokio::quic::demux::Counters>,
	draining: Option<usize>,
	refusals: Option<moq_net::stats::Refusals>,
	cache: Option<CacheUsage>,
	panics: u64,
}

/// What the cache pool holds at a scrape.
struct CacheUsage {
	used: u64,
	pinned: u64,
	capacity: Option<u64>,
}

impl CacheUsage {
	fn new(pool: &moq_net::cache::Pool) -> Self {
		let used = pool.used();
		Self {
			used,
			// Read apart from `used`, so a write between the two could show more pinned than used.
			pinned: pool.pinned().min(used),
			capacity: pool.capacity(),
		}
	}

	/// What the pool charges, the part of it no eviction can free, and its target when
	/// bounded. An unbounded pool has no capacity series rather than a sentinel.
	fn encode(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		single(
			encoder,
			"moq_relay_cache_used_bytes",
			"Bytes the group cache charges: cached payload plus its bookkeeping.",
			ConstGauge::new(self.used),
		)?;
		single(
			encoder,
			"moq_relay_cache_pinned_bytes",
			"The part of the cache's charge pressure never evicts: live edges, floors, and consumer pins.",
			ConstGauge::new(self.pinned),
		)?;
		if let Some(capacity) = self.capacity {
			single(
				encoder,
				"moq_relay_cache_capacity_bytes",
				"The group cache's current byte capacity, as the headroom governor last set it if one runs.",
				ConstGauge::new(capacity),
			)?;
		}
		Ok(())
	}
}

/// Datagrams the QUIC port dropped instead of handing to QUIC or the WebRTC or SRT feed,
/// one row per reason from zero. `unclaimed` is WebRTC or SRT traffic while no embedder
/// takes its feed, which is every such datagram on a bare relay.
fn encode_demux(encoder: &mut DescriptorEncoder, counters: &moq_tokio::quic::demux::Counters) -> std::fmt::Result {
	counter(
		encoder,
		"moq_relay_demux_dropped",
		"Datagrams the QUIC port dropped, by reason.",
		moq_tokio::quic::demux::Discard::ALL
			.iter()
			.map(|&reason| ([("reason", reason.as_str())], counters.get(reason))),
	)
}

impl Scrape {
	fn new(stats: moq_net::stats::Snapshot, listeners: &[moq_tokio::accept::Health], uring: &[UringWorker]) -> Self {
		Self {
			stats,
			listeners: listeners.to_vec(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: uring.to_vec(),
			demux: None,
			draining: None,
			refusals: None,
			cache: None,
			panics: moq_tokio::panic::count(),
		}
	}

	fn render(self) -> String {
		render(move |encoder| self.encode(encoder))
	}

	fn encode(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		// An info metric's name leaves off `_info`, which the encoder appends.
		single(
			encoder,
			"moq_relay_build",
			"The relay build serving this endpoint.",
			Info::new([("version", env!("CARGO_PKG_VERSION"))]),
		)?;

		self.encode_traffic(encoder)?;
		self.encode_sessions(encoder)?;
		encode_accepts(encoder, &self.listeners)?;
		if !self.certificates.is_empty() {
			encode_certificates(encoder, &self.certificates)?;
		}
		if !self.tokio.is_empty() {
			counter(
				encoder,
				"moq_relay_tokio_tx_oversized",
				"Data datagrams rejected as oversized by a Tokio QUIC socket, counting each GSO segment and excluding MTU probes.",
				self.tokio
					.iter()
					.enumerate()
					.map(|(worker, metrics)| ([("worker", worker)], metrics.tx_oversized())),
			)?;
		}
		encode_uring(encoder, &self.uring)?;
		if let Some(demux) = &self.demux {
			encode_demux(encoder, demux)?;
		}
		if let Some(cache) = &self.cache {
			cache.encode(encoder)?;
		}

		// The sessions a shutdown drain is still waiting on: 0 until the drain
		// starts, and back to 0 when every session has left, which is when the
		// relay exits. A scrape that last saw it above 0 shortly before the
		// deadline means the deadline force-closed the rest; the exit log records
		// how many.
		if let Some(draining) = self.draining {
			single(
				encoder,
				"moq_relay_draining_sessions",
				"Sessions sent a shutdown GOAWAY that have not left yet.",
				ConstGauge::new(draining as u64),
			)?;
		}

		// Sessions admission turned away, one row per reason, every reason present
		// from zero so a rate over it is defined from the first scrape. A refused
		// session never reaches the traffic counters above.
		if let Some(refusals) = &self.refusals {
			use crate::refusals::RefusalKind;
			counter(
				encoder,
				"moq_relay_sessions_refused",
				"Sessions admission refused, by reason.",
				RefusalKind::ALL
					.iter()
					.map(|&refusal| ([("reason", refusal.as_str())], refusals.count(refusal))),
			)?;
		}

		// Panics contained to one session's task, process-wide. Each one is a bug
		// that closed a session instead of the process; the error log carries its
		// message and the session's span.
		single(
			encoder,
			"moq_relay_panics",
			"Panics that ended a single session instead of the process.",
			ConstCounter::new(self.panics),
		)
	}

	/// The `(tier, role)` traffic counters, summed across broadcasts.
	fn encode_traffic(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		use moq_net::stats::Traffic;

		let traffic = self.stats.traffic();
		for (name, help, field) in [
			(
				"moq_relay_bytes",
				"Media payload bytes transferred.",
				(|c: &Traffic| c.bytes) as fn(&Traffic) -> u64,
			),
			("moq_relay_frames", "Media frames transferred.", |c| c.frames),
			("moq_relay_groups", "Media groups transferred.", |c| c.groups),
			(
				"moq_relay_datagrams",
				"Datagrams of datagram tracks transferred, disjoint from groups.",
				|c| c.datagrams,
			),
			(
				"moq_relay_inflated_bytes",
				"Payload bytes inflated from compressed groups for peers that cannot carry compression, once per group.",
				|c| c.inflated,
			),
			(
				"moq_relay_stale_bytes",
				"Media payload bytes skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.bytes,
			),
			(
				"moq_relay_stale_frames",
				"Media frames skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.frames,
			),
			(
				"moq_relay_stale_groups",
				"Media groups skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.groups,
			),
			("moq_relay_fetches", "Group fetches requested.", |c| c.fetches),
			("moq_relay_announces_started", "Broadcast announces started.", |c| {
				c.announces_started
			}),
			(
				"moq_relay_announces_ended",
				"Broadcast announces ended; subtract from started for live announces.",
				|c| c.announces_ended,
			),
			("moq_relay_subscriptions_opened", "Track subscriptions opened.", |c| {
				c.subscriptions_started
			}),
			(
				"moq_relay_subscriptions_closed",
				"Track subscriptions closed; subtract from opened for live subscriptions.",
				|c| c.subscriptions_ended,
			),
			(
				"moq_relay_viewers_opened",
				"Distinct (broadcast, session) subscriptions opened.",
				|c| c.broadcasts_started,
			),
			(
				"moq_relay_viewers_closed",
				"Distinct (broadcast, session) subscriptions closed; subtract from opened for live viewers.",
				|c| c.broadcasts_ended,
			),
		] {
			let rows = traffic
				.iter()
				.map(|(tier, role, totals)| ([("tier", tier.as_str()), ("role", role.as_str())], field(totals)));
			counter(encoder, name, help, rows)?;
		}
		Ok(())
	}

	/// The per-tier route-layer counters of lite-07 sessions.
	fn encode_routes(
		&self,
		encoder: &mut DescriptorEncoder,
		sessions: &[(moq_net::stats::Tier, moq_net::stats::Presence)],
	) -> std::fmt::Result {
		use moq_net::stats::{RouteClose, RouteRefusal, Withdrawal};

		counter(
			encoder,
			"moq_relay_route_changes",
			"Changes to a relay's route that a peer caused.",
			sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], presence.routes.changed)),
		)?;
		counter(
			encoder,
			"moq_relay_route_rewrites",
			"Broadcasts rewritten into the origin behind route changes.",
			sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], presence.routes.rewritten)),
		)?;
		counter(
			encoder,
			"moq_relay_route_withdrawals",
			"Route withdrawals sent and received, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				let routes = &presence.routes;
				[("sent", routes.sent), ("received", routes.received)]
					.into_iter()
					.flat_map(move |(direction, counts)| {
						Withdrawal::ALL.iter().map(move |&kind| {
							(
								[
									("tier", tier.as_str()),
									("direction", direction),
									("kind", kind.as_str()),
								],
								counts.count(kind),
							)
						})
					})
			}),
		)?;
		counter(
			encoder,
			"moq_relay_route_refusals",
			"Routes and claims a peer forwarded that the relay refused, keeping the session, by reason.",
			sessions.iter().flat_map(|(tier, presence)| {
				RouteRefusal::ALL.iter().map(|&reason| {
					(
						[("tier", tier.as_str()), ("reason", reason.as_str())],
						presence.routes.refused.count(reason),
					)
				})
			}),
		)?;
		counter(
			encoder,
			"moq_relay_route_sessions_closed",
			"Sessions closed for their route layer, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				RouteClose::ALL.iter().map(|&kind| {
					(
						[("tier", tier.as_str()), ("kind", kind.as_str())],
						presence.routes.closed.count(kind),
					)
				})
			}),
		)
	}

	/// The per-tier session counters, plus control bytes and messages split by message class.
	fn encode_sessions(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		use moq_net::stats::{Presence, Totals};

		let sessions = self.stats.sessions();
		for (name, help, field) in [
			(
				"moq_relay_wire_tx_bytes",
				"Transport bytes sent, including framing and retransmissions, excluding IP, UDP, and TCP headers.",
				(|p: &Presence| p.wire_tx) as fn(&Presence) -> u64,
			),
			(
				"moq_relay_wire_rx_bytes",
				"Transport bytes received, including framing, excluding IP, UDP, and TCP headers.",
				|p| p.wire_rx,
			),
			(
				"moq_relay_wire_lost_bytes",
				"Transport bytes sent and declared lost; over moq_relay_wire_tx_bytes, the loss rate.",
				|p| p.wire_lost,
			),
			(
				"moq_relay_cwnd_blocked_microseconds",
				"Time connections had data ready to send held back by a full congestion window.",
				|p| p.cwnd_blocked_us,
			),
			(
				"moq_relay_pacing_blocked_microseconds",
				"Time connections had data ready to send held back by the congestion controller's pacer.",
				|p| p.pacing_blocked_us,
			),
			(
				"moq_relay_credit_stalls",
				"Times a connection's write blocked with all the peer's connection-level credit (MAX_DATA) spent.",
				|p| p.credit_stalls,
			),
			(
				"moq_relay_credit_stalled_microseconds",
				"Time connections spent with a write blocked on the peer's connection-level credit (MAX_DATA).",
				|p| p.credit_stalled_us,
			),
			(
				"moq_relay_credit_held_readers_microseconds",
				"Time peers had a connection's whole receive window spent while a reader behind held eviction off.",
				|p| p.credit_held_readers_us,
			),
			(
				"moq_relay_credit_held_evicted_microseconds",
				"Time peers had a connection's whole receive window spent while an evicted reader had yet to stop its stream.",
				|p| p.credit_held_evicted_us,
			),
			("moq_relay_requests", "Admitted request/response exchanges.", |p| {
				p.requests
			}),
			("moq_relay_sessions_opened", "Connected sessions opened.", |p| {
				p.sessions_started
			}),
			(
				"moq_relay_sessions_closed",
				"Connected sessions closed; subtract from opened for live sessions.",
				|p| p.sessions_ended,
			),
		] {
			let rows = sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], field(presence)));
			counter(encoder, name, help, rows)?;
		}

		// Split by what costs work: a session forwarding media against one that only holds
		// keepalives, announces, or quiet subscriptions. Regressed against process CPU and
		// memory, the two give the marginal cost of each.
		let activity = self.stats.activity();
		gauge(
			encoder,
			"moq_relay_sessions_connected",
			"Connected sessions; active if media payload moved through them within the last 10 seconds, idle otherwise.",
			activity.iter().flat_map(|(tier, activity)| {
				[("idle", activity.idle), ("active", activity.active)]
					.map(|(state, count)| ([("tier", tier.as_str()), ("state", state)], count))
			}),
		)?;

		counter(
			encoder,
			"moq_relay_sessions_failed",
			"Admitted sessions ending abnormally, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				moq_net::stats::Failure::ALL.iter().map(|&kind| {
					(
						[("tier", tier.as_str()), ("kind", kind.as_str())],
						presence.sessions_failed.count(kind),
					)
				})
			}),
		)?;

		self.encode_routes(encoder, &sessions)?;

		let control = self.stats.control();
		for (name, help, field) in [
			(
				"moq_relay_control_tx_bytes",
				"Control-message bytes encoded for sending, including codec prefixes; excludes transport overhead.",
				(|b: &Totals| b.tx) as fn(&Totals) -> u64,
			),
			(
				"moq_relay_control_rx_bytes",
				"Control-message bytes decoded, including codec prefixes; excludes transport overhead.",
				|b| b.rx,
			),
			(
				"moq_relay_control_tx_messages",
				"Control messages encoded for sending.",
				|b| b.tx_messages,
			),
			("moq_relay_control_rx_messages", "Control messages decoded.", |b| {
				b.rx_messages
			}),
		] {
			let rows = control
				.iter()
				.map(|(tier, class, bytes)| ([("tier", tier.as_str()), ("class", class.as_str())], field(bytes)));
			counter(encoder, name, help, rows)?;
		}
		Ok(())
	}
}

/// The accept-loop health of every listener on the node.
///
/// The counters are the load-bearing half: a process out of descriptors cannot
/// answer this scrape either, so an episode is often only readable once it is over,
/// and the gauge below has gone back to zero by then. Only `exhausted` is worth
/// paging on; `connection` is junk traffic the node is fielding, and `unknown` is an
/// errno the classifier has never seen (worth a dashboard, never an escalation, since
/// a remote peer could drive it).
fn encode_accepts(encoder: &mut DescriptorEncoder, listeners: &[moq_tokio::accept::Health]) -> std::fmt::Result {
	use moq_tokio::accept::Failure;

	counter(
		encoder,
		"moq_relay_accept_failures",
		"Failed accept() calls on a listener, by class.",
		listeners.iter().flat_map(|health| {
			Failure::ALL.iter().map(|&failure| {
				(
					[("listener", health.listener()), ("class", failure.as_str())],
					health.failures(failure),
				)
			})
		}),
	)?;
	gauge(
		encoder,
		"moq_relay_accept_stalled_seconds",
		"How long a listener has been unable to accept a connection; 0 when it is serving.",
		listeners.iter().map(|health| {
			(
				[("listener", health.listener())],
				health.stalled().unwrap_or_default().as_secs_f64(),
			)
		}),
	)
}

/// When each listener's certificates expire, and how many reloads kept the old ones.
///
/// `index` is the certificate's place in the configuration: it keeps two certificates for
/// one name apart, and unlike a fingerprint it holds still across a rotation.
fn encode_certificates(
	encoder: &mut DescriptorEncoder,
	listeners: &[(&'static str, moq_tokio::tls::Certificates)],
) -> std::fmt::Result {
	gauge(
		encoder,
		"moq_relay_tls_certificate_not_after_seconds",
		"When a served TLS certificate expires, in Unix seconds.",
		listeners.iter().flat_map(|(listener, certificates)| {
			let served = certificates.served().into_iter().enumerate();
			served.filter_map(move |(index, cert)| {
				let not_after = cert.expiry?.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
				let labels = [
					("listener", listener.to_string()),
					("index", index.to_string()),
					("name", cert.name.unwrap_or_default()),
				];
				Some((labels, not_after.as_secs()))
			})
		}),
	)?;
	counter(
		encoder,
		"moq_relay_tls_reload_failures",
		"Failed TLS certificate reloads on a listener, each of which kept the previous certificates.",
		listeners
			.iter()
			.map(|(listener, certificates)| ([("listener", *listener)], certificates.reload_failures())),
	)
}

/// The io_uring runtime's per-worker counters and gauges, one `worker` label
/// per bound worker.
///
/// These describe the runtime rather than the traffic: how well the receive
/// pool, the batching mechanisms, and the ring itself are holding up on each
/// pinned thread. A worker is a thread that never yields to anything else on the
/// node, so nothing else here can report that one of them has gone sick, and the
/// failure modes are quiet ones: a receive pool running dry leaves datagrams
/// queued in the kernel with no error anywhere, and batching that has collapsed
/// just costs syscalls.
///
/// The ratios are what to watch, not the raw counts: `rx_datagrams / rx_receives`
/// is the GRO coalescing actually achieved, `tx_datagrams / tx_sends` the GSO
/// batching, and datagrams over `enters` the syscall amortization the runtime
/// exists for. The pool gauges are the buffer space each worker has allocated,
/// which stays at its high-water mark after a burst; only the pages datagrams
/// have touched count toward RSS.
#[cfg(uring)]
fn encode_uring(encoder: &mut DescriptorEncoder, workers: &[UringWorker]) -> std::fmt::Result {
	use moq_uring::metrics::Snapshot;

	if workers.is_empty() {
		return Ok(());
	}
	let snaps: Vec<Snapshot> = workers.iter().map(|worker| worker.snapshot()).collect();
	let rows = |field: fn(&Snapshot) -> u64| {
		snaps
			.iter()
			.enumerate()
			.map(move |(worker, snap)| ([("worker", worker)], field(snap)))
	};

	for (name, help, field) in [
		(
			"moq_relay_uring_rx_datagrams",
			"UDP datagrams received by an io_uring worker, counting each UDP_GRO segment.",
			(|snap: &Snapshot| snap.rx_datagrams) as fn(&Snapshot) -> u64,
		),
		(
			"moq_relay_uring_rx_receives",
			"Receive completions that delivered datagrams; datagrams over this is the GRO coalescing achieved.",
			|snap| snap.rx_receives,
		),
		(
			"moq_relay_uring_rx_enobufs",
			"Receives the kernel ended with ENOBUFS: no provided buffer was free, so the receive never ran. Backpressure, not a confirmed loss.",
			|snap| snap.rx_enobufs,
		),
		(
			"moq_relay_uring_rx_exhausted",
			"Receive re-arms that found no free buffer, leaving the socket unarmed until a packet was read.",
			|snap| snap.rx_exhausted,
		),
		(
			"moq_relay_uring_tx_datagrams",
			"UDP datagrams sent by an io_uring worker, counting each UDP_SEGMENT segment.",
			|snap| snap.tx_datagrams,
		),
		(
			"moq_relay_uring_tx_sends",
			"sendmsg operations staged; datagrams over this is the GSO batching achieved.",
			|snap| snap.tx_sends,
		),
		(
			"moq_relay_uring_tx_stalls",
			"Times the send-buffer pool became drained at its ceiling and an acquisition had to wait.",
			|snap| snap.tx_stalls,
		),
		(
			"moq_relay_uring_tx_oversized",
			"Data datagrams refused with EMSGSIZE as too large for the route, counting each GSO segment; MTU probes are not counted.",
			|snap| snap.tx_oversized,
		),
		(
			"moq_relay_uring_submissions",
			"Submission queue entries the kernel accepted.",
			|snap| snap.submissions,
		),
		(
			"moq_relay_uring_completions",
			"Completion queue entries dispatched.",
			|snap| snap.completions,
		),
		(
			"moq_relay_uring_enters",
			"io_uring_enter calls; datagrams over this is the syscall amortization.",
			|snap| snap.enters,
		),
		(
			"moq_relay_uring_turns",
			"Worker drive-loop turns, including the final poll that completes the root future.",
			|snap| snap.turns,
		),
		(
			"moq_relay_uring_passes",
			"Worker passes over its woken tasks; over turns, the passes a turn takes to settle.",
			|snap| snap.passes,
		),
		(
			"moq_relay_uring_sq_full_enters",
			"io_uring_enter calls forced by a full submission queue.",
			|snap| snap.sq_full_enters,
		),
		(
			"moq_relay_uring_parks",
			"Times a worker parked in io_uring_enter with nothing left to poll.",
			|snap| snap.parks,
		),
		(
			"moq_relay_uring_wakes",
			"futex wakes another thread had to issue because the worker was parked.",
			|snap| snap.wakes,
		),
		(
			"moq_relay_uring_timers_armed",
			"Timers armed, re-arms included.",
			|snap| snap.timers_armed,
		),
		(
			"moq_relay_uring_timers_fired",
			"Timers that reached their deadline.",
			|snap| snap.timers_fired,
		),
		(
			"moq_relay_uring_timers_cancelled",
			"Timers dropped or re-armed before their deadline.",
			|snap| snap.timers_cancelled,
		),
	] {
		counter(encoder, name, help, rows(field))?;
	}
	gauge(
		encoder,
		"moq_relay_uring_timers_active",
		"Timers currently in a worker's heap.",
		rows(Snapshot::timers_active),
	)?;
	for (name, help, field) in [
		(
			"moq_relay_uring_rx_pool_bytes",
			"Receive buffer bytes a worker's sockets have allocated; pools grow under load and never shrink; reserved, not resident.",
			(|snap: &Snapshot| snap.rx_pool_bytes) as fn(&Snapshot) -> u64,
		),
		(
			"moq_relay_uring_rx_pool_in_use_bytes",
			"Receive buffer bytes holding a packet the relay has not consumed yet.",
			|snap| snap.rx_pool_in_use_bytes,
		),
		(
			"moq_relay_uring_tx_pool_bytes",
			"Send buffer bytes a worker's sockets have allocated; pools grow under load and never shrink; reserved, not resident.",
			|snap| snap.tx_pool_bytes,
		),
		(
			"moq_relay_uring_tx_pool_in_use_bytes",
			"Send buffer bytes being filled or in flight to the kernel.",
			|snap| snap.tx_pool_in_use_bytes,
		),
	] {
		gauge(encoder, name, help, rows(field))?;
	}

	for (name, help, field) in [
		(
			"moq_relay_uring_sqes_per_enter",
			"Submission entries accepted by each enter, including zero.",
			(|snap: &Snapshot| snap.sqes) as fn(&Snapshot) -> moq_uring::metrics::Histogram,
		),
		(
			"moq_relay_uring_cqes_per_enter",
			"Completion entries made visible by each enter, including zero.",
			|snap| snap.cqes,
		),
	] {
		let rows = snaps
			.iter()
			.enumerate()
			.map(|(worker, snap)| ([("worker", worker)], Distribution::from(field(snap))));
		family(encoder, name, help, MetricType::Histogram, rows)?;
	}
	Ok(())
}

/// Off the io_uring path there are no workers to describe, and [`UringWorker`]
/// is uninhabited, so the list handed here is always empty.
#[cfg(not(uring))]
fn encode_uring(_encoder: &mut DescriptorEncoder, _workers: &[UringWorker]) -> std::fmt::Result {
	Ok(())
}

/// An io_uring worker's histogram, whose cumulative buckets the encoder takes as
/// per-bucket counts.
#[cfg(uring)]
struct Distribution {
	/// Inclusive bucket bounds, `None` for infinity.
	bounds: &'static [Option<u64>],
	/// Cumulative counts at each of `bounds`.
	buckets: Vec<u64>,
	sum: u64,
}

#[cfg(uring)]
impl From<moq_uring::metrics::Histogram> for Distribution {
	fn from(histogram: moq_uring::metrics::Histogram) -> Self {
		Self {
			bounds: moq_uring::metrics::Histogram::bounds(),
			buckets: histogram.buckets().to_vec(),
			sum: histogram.sum(),
		}
	}
}

#[cfg(uring)]
impl EncodeMetric for Distribution {
	fn encode(&self, mut encoder: prometheus_client::encoding::MetricEncoder) -> std::fmt::Result {
		let mut below = 0;
		let buckets: Vec<(f64, u64)> = self
			.bounds
			.iter()
			.zip(self.buckets.iter().copied())
			.map(|(bound, cumulative)| {
				// The encoder writes `f64::INFINITY` as `+Inf`. Bucket reads may be a few
				// operations apart, so a later bucket can read below an earlier one.
				let bucket = (
					bound.map_or(f64::INFINITY, |bound| bound as f64),
					cumulative.saturating_sub(below),
				);
				below = below.max(cumulative);
				bucket
			})
			.collect();
		encoder.encode_histogram::<prometheus_client::encoding::NoLabelSet>(
			self.sum as f64,
			// The last bucket is unbounded, so it counts every observation.
			self.buckets.last().copied().unwrap_or_default(),
			&buckets,
			None,
		)
	}

	fn metric_type(&self) -> MetricType {
		MetricType::Histogram
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::frame::Frame;

	/// The traffic, listener, and io_uring series of one scrape.
	fn render_metrics(
		stats: &moq_net::stats::Snapshot,
		listeners: &[moq_tokio::accept::Health],
		uring: &[UringWorker],
	) -> String {
		Scrape::new(stats.clone(), listeners, uring).render()
	}

	#[test]
	fn authority_matches_only_the_local_address_and_port() {
		for (local, authority, expected) in [
			("127.0.0.1:80", "127.0.0.1", true),
			("127.0.0.1:80", "LOCALHOST", true),
			("127.0.0.1:80", "localhost:", false),
			("127.0.0.1:80", "localhost:invalid", false),
			("127.0.0.1:80", "127.0.0.1:65536", false),
			("127.0.0.1:80", "user@127.0.0.1", false),
			("127.0.0.1:9101", "127.0.0.2:9101", false),
			("192.0.2.1:9101", "localhost:9101", false),
			("[::1]:80", "[::1]", true),
			("[::1]:9101", "[0:0:0:0:0:0:0:1]:9101", true),
			("[::ffff:127.0.0.1]:9101", "127.0.0.1:9101", true),
			("[::ffff:127.0.0.1]:9101", "localhost:9101", true),
			("[::ffff:192.0.2.1]:9101", "localhost:9101", false),
		] {
			assert_eq!(
				owns_authority(&authority.parse().unwrap(), local.parse().unwrap()),
				expected,
				"{local}, {authority}"
			);
		}
	}

	#[tokio::test]
	async fn internal_http2_checks_authority_without_a_host_header() {
		let internal = Internal::new(
			Config {
				listen: Some("127.0.0.1:0".parse().unwrap()),
			},
			moq_net::stats::Registry::disabled(),
		)
		.bind()
		.unwrap();
		let addr = internal.addr().unwrap();
		let app = internal.routes();
		let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
		let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
		let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
		let connection = tokio::spawn(crate::task::boxed(connection));
		for (authority, host, origin, expected) in [
			(addr.to_string(), None, None, StatusCode::OK),
			("evil.example".into(), None, None, StatusCode::FORBIDDEN),
			(addr.to_string(), Some("evil.example"), None, StatusCode::FORBIDDEN),
			(addr.to_string(), None, Some("null"), StatusCode::FORBIDDEN),
		] {
			let mut request = http::Request::builder().uri(format!("http://{authority}/sessions"));
			if let Some(host) = host {
				request = request.header(http::header::HOST, host);
			}
			if let Some(origin) = origin {
				request = request.header(http::header::ORIGIN, origin);
			}
			let (response, _) = client.send_request(request.body(()).unwrap(), true).unwrap();
			assert_eq!(
				response.await.unwrap().status(),
				expected,
				"{authority}, host={host:?}, origin={origin:?}"
			);
		}
		connection.abort();
		assert!(connection.await.unwrap_err().is_cancelled());
		server.abort();
		assert!(server.await.unwrap_err().is_cancelled());
	}

	#[tokio::test]
	async fn internal_requests_require_the_listener_authority_and_no_origin() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		for listen in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
			let internal = Internal::new(
				Config {
					listen: Some(listen.parse().unwrap()),
				},
				moq_net::stats::Registry::disabled(),
			)
			.bind()
			.unwrap();
			let bound = internal.addr().unwrap();
			let ip = if bound.is_ipv4() { "127.0.0.1" } else { "::1" };
			let addr = net::SocketAddr::new(ip.parse().unwrap(), bound.port());
			let app = internal
				.routes()
				.merge(Router::new().route("/embedder", get(async || "embedded")));
			let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
			for (method, path, headers, expected) in [
				("GET", "/sessions", format!("Host: {addr}\r\n"), 200),
				("POST", "/sessions/revalidate", format!("Host: {addr}\r\n"), 200),
				("GET", "/embedder", format!("Host: localhost:{}\r\n", addr.port()), 200),
				(
					"POST",
					"/sessions/revalidate",
					format!("Host: {addr}\r\nOrigin: https://evil.example\r\n"),
					403,
				),
				(
					"POST",
					"/sessions/revalidate",
					format!("Host: {addr}\r\nOrigin: null\r\n"),
					403,
				),
				(
					"GET",
					"/sessions",
					format!("Host: evil.example:{}\r\n", addr.port()),
					403,
				),
				(
					"GET",
					"/embedder",
					format!("Host: evil.example:{}\r\n", addr.port()),
					403,
				),
				("GET", "/health", format!("Host: {addr}\r\nOrigin: \r\n"), 403),
				("GET", "/sessions", "Host: 192.0.2.1:9101\r\n".into(), 403),
				("GET", "/sessions", format!("Host: {ip}\r\n"), 403),
				("GET", "/sessions", String::new(), 403),
				("GET", "/sessions", format!("Host: {addr}\r\nHost: {addr}\r\n"), 403),
				("GET", "http://evil.example/sessions", format!("Host: {addr}\r\n"), 403),
			] {
				let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
				socket
					.write_all(
						format!("{method} {path} HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n")
							.as_bytes(),
					)
					.await
					.unwrap();
				let mut response = String::new();
				socket.read_to_string(&mut response).await.unwrap();
				assert!(
					response.starts_with(&format!("HTTP/1.1 {expected} ")),
					"listen={listen}, {method} {path}, {headers:?}: {response}"
				);
			}
			server.abort();
			assert!(server.await.unwrap_err().is_cancelled());
		}
	}

	/// Drop reasons render only for a relay whose QUIC port runs the demux;
	/// `metrics_series_are_pinned` pins every reason's zero row.
	#[tokio::test]
	async fn demux_metrics_render_only_with_the_demux() {
		use moq_tokio::quic::demux::{Counters, Discard};

		for demux in [None, Some(Counters::default())] {
			let configured = demux.clone();
			if let Some(counters) = &demux {
				counters.discard(Discard::Stun);
			}
			let state = InternalState {
				stats: moq_net::stats::Registry::disabled(),
				nodes: None,
				refusals: None,
				pool: None,
				sessions: crate::session::Registry::new(),
				listeners: Vec::new(),
				certificates: Vec::new(),
				tokio: Vec::new(),
				uring: Vec::new(),
				demux,
				shutdown: None,
			};
			let response = serve_metrics(State(state)).await;
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let body = std::str::from_utf8(&body).unwrap();
			match configured {
				None => assert!(!body.contains("moq_relay_demux_dropped_total")),
				Some(_) => assert!(body.contains("moq_relay_demux_dropped_total{reason=\"stun\"} 1")),
			}
		}
	}

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// The next route and whether it is active.
	async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
		match announced.next().await? {
			moq_net::origin::RouteEvent {
				kind:
					moq_net::origin::RouteKind::Start
					| moq_net::origin::RouteKind::Update
					| moq_net::origin::RouteKind::Restart,
				announce: route,
				..
			} => Some((route, true)),
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
				announce: route,
				..
			} => Some((route, false)),
			other => panic!("unexpected route event {other:?}"),
		}
	}

	/// An `Config` whose listener is enabled, so `Internal` registers its own.
	fn listening() -> Config {
		Config {
			listen: Some("127.0.0.1:0".parse().unwrap()),
		}
	}

	/// A listener that isn't running must not appear at all, and one that is must
	/// appear even though nothing else registered it.
	///
	/// The failure this guards is a stream-only node: it has no web listener, so a
	/// `web` series there would be a permanent zero standing in for a socket that was
	/// never opened, while the `tcp` listener that can actually fail goes unreported.
	/// Both halves are silent in exactly the way that reads as healthy.
	#[test]
	fn absent_listeners_are_not_reported_as_healthy() {
		let disabled = Internal::new(Config::default(), moq_net::stats::Registry::disabled());
		let body = render_metrics(
			&moq_net::stats::Registry::disabled().snapshot(),
			&disabled.listeners,
			&[],
		);
		assert!(
			!body.contains("listener=\"internal\""),
			"a disabled internal listener must not publish counters:\n{body}"
		);

		// What a stream-only relay looks like: no web, one tcp.
		let stream_only = Internal::new(listening(), moq_net::stats::Registry::disabled())
			.with_listeners(None)
			.with_listeners([moq_tokio::accept::Health::new("tcp")]);
		let body = render_metrics(
			&moq_net::stats::Registry::disabled().snapshot(),
			&stream_only.listeners,
			&[],
		);
		assert!(
			body.contains("moq_relay_accept_failures_total{listener=\"tcp\",class=\"exhausted\"} 0"),
			"the tcp listener must be reported:\n{body}"
		);
		assert!(
			!body.contains("listener=\"web\""),
			"a relay with no web listener must not publish a web series:\n{body}"
		);
	}

	/// `Internal` reports its own listener beside the ones handed to it, and an
	/// exhaustion stall reads as a growing count and a non-zero gauge.
	/// `metrics_series_are_pinned` pins the zero rows for one representative listener.
	#[cfg(unix)]
	#[test]
	fn accept_metrics_report_the_internal_listener_and_a_stall() {
		let web = moq_tokio::accept::Health::new("web");
		let internal = Internal::new(listening(), moq_net::stats::Registry::disabled()).with_listeners([web.clone()]);

		let body = render_metrics(
			&moq_net::stats::Registry::disabled().snapshot(),
			&internal.listeners,
			&[],
		);

		// `Internal` registers its own listener beside the ones handed to it.
		assert!(
			body.contains("moq_relay_accept_failures_total{listener=\"internal\",class=\"exhausted\"} 0"),
			"{body}"
		);

		// An exhaustion stall is what an operator pages on, so it has to be readable
		// as a growing count and a non-zero gauge, not just a log line the node may
		// not have had the descriptors to ship.
		let emfile = std::io::Error::from_raw_os_error(24);
		// Asserted rather than assumed: 24 is EMFILE on Linux and macOS, and the
		// classification is what makes the rest of this meaningful.
		assert_eq!(
			moq_tokio::accept::Failure::classify(&emfile),
			moq_tokio::accept::Failure::Exhausted
		);
		let _ = web.failed(&emfile);
		let body = render_metrics(
			&moq_net::stats::Registry::disabled().snapshot(),
			&internal.listeners,
			&[],
		);
		assert!(body.contains("moq_relay_accept_failures_total{listener=\"web\",class=\"exhausted\"} 1"));

		let prefix = "moq_relay_accept_stalled_seconds{listener=\"web\"} ";
		let stalled: f64 = body
			.lines()
			.find_map(|line| line.strip_prefix(prefix))
			.expect("stall gauge for the web listener")
			.parse()
			.expect("stall gauge is a number");
		assert!(stalled > 0.0, "a stalled listener must not report zero seconds");
	}

	/// A worker's cumulative buckets come out cumulative again, not summed twice.
	#[cfg(uring)]
	#[test]
	fn uring_histograms_keep_cumulative_buckets() {
		let body = render(|encoder| {
			let histogram = Distribution {
				bounds: moq_uring::metrics::Histogram::bounds(),
				buckets: vec![1, 3, 3, 6, 6, 6, 6, 6, 6, 6, 7],
				sum: 40,
			};
			let rows = [([("worker", 0)], histogram)];
			family(encoder, "h", "A histogram.", MetricType::Histogram, rows)
		});
		for line in [
			"h_bucket{le=\"0.0\",worker=\"0\"} 1",
			"h_bucket{le=\"1.0\",worker=\"0\"} 3",
			"h_bucket{le=\"2.0\",worker=\"0\"} 3",
			"h_bucket{le=\"4.0\",worker=\"0\"} 6",
			"h_bucket{le=\"256.0\",worker=\"0\"} 6",
			"h_bucket{le=\"+Inf\",worker=\"0\"} 7",
			"h_count{worker=\"0\"} 7",
			"h_sum{worker=\"0\"} 40.0",
		] {
			assert!(body.lines().any(|l| l == line), "missing {line} in:\n{body}");
		}
	}

	/// A relay with no io_uring workers publishes no worker series at all,
	/// rather than a `worker="0"` row that is permanently zero because nothing
	/// is behind it.
	#[test]
	fn absent_uring_workers_are_not_reported() {
		let internal = Internal::new(listening(), moq_net::stats::Registry::disabled());
		let body = render_metrics(
			&moq_net::stats::Registry::disabled().snapshot(),
			&internal.listeners,
			&internal.uring,
		);
		assert!(!body.contains("moq_relay_uring_"), "unexpected worker series:\n{body}");
	}

	/// `serve` hosts the router it is HANDED, so an embedder's extra ops routes
	/// answer on the same internal listener as the built-in ones. That is what
	/// lets an embedder extend this surface without binding a socket of its own
	/// and forking both the socket options and the disabled-listener contract.
	#[tokio::test]
	async fn serve_hosts_merged_routes_alongside_the_defaults() {
		moq_tokio::crypto::install_default();
		let listen = Some("127.0.0.1:0".parse().unwrap());
		let internal = Internal::new(Config { listen }, moq_net::stats::Registry::disabled())
			.bind()
			.expect("bind internal listener");
		let addr = internal.addr().expect("internal listener is configured");
		let app = internal
			.routes()
			.merge(Router::new().route("/embedder", get(async || "embedded\n")));
		let server = tokio::spawn(crate::task::boxed(internal.serve(app)));

		let client = reqwest::Client::new();
		let url = format!("http://{addr}");
		let embedder = client
			.get(format!("{url}/embedder"))
			.send()
			.await
			.expect("embedder request");

		assert_eq!(embedder.status(), reqwest::StatusCode::OK);
		assert_eq!(embedder.text().await.expect("embedder body"), "embedded\n");

		let health = client
			.get(format!("{url}/health"))
			.send()
			.await
			.expect("health request");
		assert_eq!(health.status(), reqwest::StatusCode::OK);

		server.abort();
	}

	/// An unconfigured listener leaves `serve` pending rather than resolving, so
	/// dropping it into a `select!` disables the listener instead of completing
	/// an arm immediately and tearing the rest of the process down with it.
	#[tokio::test(start_paused = true)]
	async fn serve_stays_pending_without_a_listen_address() {
		let internal = Internal::new(Config::default(), moq_net::stats::Registry::disabled());
		let app = internal.routes();

		let elapsed = kio::clock::timeout(std::time::Duration::from_secs(60), internal.serve(app)).await;
		assert!(elapsed.is_err(), "serve resolved with no listen address configured");
	}

	#[tokio::test]
	async fn nodes_endpoint_is_empty_without_an_attached_cluster() {
		let state = InternalState {
			stats: moq_net::stats::Registry::disabled(),
			nodes: None,
			refusals: None,
			pool: None,
			sessions: crate::session::Registry::new(),
			listeners: Vec::new(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: Vec::new(),
			demux: None,
			shutdown: None,
		};

		let Json(snapshot) = serve_nodes(State(state)).await;
		assert!(snapshot.peers.is_empty());
	}

	#[tokio::test]
	async fn nodes_endpoint_uses_the_attached_cluster_registry() {
		let nodes = crate::nodes::Nodes::default();
		let _connection = nodes.dial(&crate::cluster::PeerKey::canonicalize("https://relay-b.example/"));
		let state = InternalState {
			stats: moq_net::stats::Registry::disabled(),
			nodes: Some(nodes.observer()),
			refusals: None,
			pool: None,
			sessions: crate::session::Registry::new(),
			listeners: Vec::new(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: Vec::new(),
			demux: None,
			shutdown: None,
		};

		let Json(snapshot) = serve_nodes(State(state)).await;
		assert_eq!(snapshot, nodes.observer().snapshot());
		assert_eq!(snapshot.peers[0].url, "https://relay-b.example/");
	}

	/// The cluster's own pool is what `/metrics` reports, its capacity included.
	#[tokio::test]
	async fn cache_metrics_read_the_cluster_pool() {
		let config = crate::cache::Config {
			capacity: Some("1MiB".parse().unwrap()),
			headroom: Some(crate::Size::NONE),
			..Default::default()
		};
		let cache = config.init().unwrap();
		let cluster =
			crate::cluster::Cluster::spawn(crate::cluster::Options::new(Default::default()).with_cache(cache)).unwrap();
		let internal = Internal::new(Config::default(), moq_net::stats::Registry::disabled()).with_cluster(&cluster);
		let mut app = internal.routes();
		let scrape = async |app: &mut Router| {
			let request = http::Request::get("/metrics").body(axum::body::Body::empty()).unwrap();
			let response = tower_service::Service::call(app, request).await.unwrap();
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			String::from_utf8(body.to_vec()).unwrap()
		};

		let body = scrape(&mut app).await;
		assert!(body.contains("moq_relay_cache_capacity_bytes 1048576"), "{body}");
		assert!(body.contains("moq_relay_cache_used_bytes 0"), "{body}");

		// Held weakly, so the router never keeps the headroom governor alive: a dropped pool
		// leaves no series.
		let pool = moq_net::cache::Pool::new(Default::default());
		let state = InternalState {
			stats: moq_net::stats::Registry::disabled(),
			nodes: None,
			refusals: None,
			pool: Some(pool.downgrade()),
			sessions: crate::session::Registry::new(),
			listeners: Vec::new(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: Vec::new(),
			demux: None,
			shutdown: None,
		};
		drop(pool);
		let response = serve_metrics(State(state)).await;
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = std::str::from_utf8(&body).unwrap();
		assert!(!body.contains("moq_relay_cache_"), "{body}");
	}

	/// A label value carrying a quote, backslash, or newline stays inside its label, so
	/// it can neither break the exposition nor forge another series.
	#[test]
	fn label_values_are_escaped() {
		let stats = moq_net::stats::Registry::new(Default::default());
		let tier = "a\\\\b\"} 9\nmoq_relay_requests_total{tier=\"x";
		drop(
			stats
				.tier(moq_net::stats::Tier::new(moq_net::Path::from_static(tier)))
				.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))),
		);
		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert!(
			body.contains(r#"moq_relay_requests_total{tier="a\\\\b\"} 9\nmoq_relay_requests_total{tier=\"x"} 1"#),
			"{body}"
		);
		assert!(
			body.lines()
				.all(|line| !line.starts_with("moq_relay_requests_total{tier=\"x")),
			"{body}"
		);
	}

	#[test]
	fn request_metrics_never_open_a_session() {
		let stats = moq_net::stats::Registry::new(Default::default());
		let request = stats
			.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("http")))
			.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root")));
		drop(request);
		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert!(body.contains("# TYPE moq_relay_requests counter"), "{body}");
		assert!(body.contains("moq_relay_requests_total{tier=\"http\"} 1"), "{body}");
		assert!(
			body.contains("moq_relay_sessions_opened_total{tier=\"http\"} 0"),
			"{body}"
		);
		assert!(
			body.contains("moq_relay_sessions_closed_total{tier=\"http\"} 0"),
			"{body}"
		);
		assert!(
			body.contains("moq_relay_sessions_connected{tier=\"http\",state=\"idle\"} 0"),
			"{body}"
		);
	}

	#[test]
	fn wire_metrics_include_internal_sessions_and_keep_final_totals() {
		let registry = moq_net::stats::Registry::new(Default::default());
		for tier in ["internal", "edge"] {
			let session = registry
				.tier(moq_net::stats::Tier::new(moq_net::Path::from_static(tier)))
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));
			let source = moq_net::transport::Wire::new();
			let guard = session.wire(source.clone());
			source.set_sent_bytes(123);
			source.set_received_bytes(456);
			let check = || {
				let body = render_metrics(&registry.snapshot(), &[], &[]);
				for (direction, value) in [("tx", 123), ("rx", 456)] {
					let metric = format!("moq_relay_wire_{direction}_bytes");
					assert!(body.contains(&format!("# TYPE {metric} counter")), "{body}");
					assert!(
						body.contains(&format!("{metric}_total{{tier=\"{tier}\"}} {value}")),
						"{body}"
					);
				}
			};
			check();
			check();
			let body = render_metrics(&registry.snapshot(), &[], &[]);
			assert!(
				body.contains(&format!(
					"moq_relay_sessions_connected{{tier=\"{tier}\",state=\"idle\"}} 1"
				)),
				"transport bytes alone leave a session idle:\n{body}"
			);
			drop(guard);
			drop(session);
			registry.report(&mut Default::default(), moq_net::clock::Instant::now());
			check();
			let body = render_metrics(&registry.snapshot(), &[], &[]);
			assert!(
				body.contains(&format!(
					"moq_relay_sessions_connected{{tier=\"{tier}\",state=\"idle\"}} 0"
				)),
				"a pruned tier reports zero rather than vanishing:\n{body}"
			);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn announce_metrics_keep_retired_totals() {
		let stats = moq_net::stats::Registry::new(Default::default());
		let producer = moq_tokio::origin::spawn().with_stats(
			stats
				.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")))
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))),
		);
		let broadcast = producer
			.route("demo/retired", moq_net::origin::RouteOptions::default())
			.unwrap();

		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert!(
			body.contains("moq_relay_announces_started_total{tier=\"edge\",role=\"subscriber\"} 1"),
			"live announce start:\n{body}"
		);
		assert!(
			body.contains("moq_relay_announces_ended_total{tier=\"edge\",role=\"subscriber\"} 0"),
			"live announce end:\n{body}"
		);

		broadcast.withdraw();
		drop(broadcast);
		drop(producer);
		let mut report = moq_net::stats::Report::default();
		stats.report(&mut report, moq_net::clock::Instant::now());

		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert!(
			body.contains("moq_relay_announces_started_total{tier=\"edge\",role=\"subscriber\"} 1"),
			"retired announce start:\n{body}"
		);
		assert!(
			body.contains("moq_relay_announces_ended_total{tier=\"edge\",role=\"subscriber\"} 1"),
			"retired announce end:\n{body}"
		);
	}

	/// The `/metrics` renderer emits well-formed Prometheus exposition: a
	/// HELP/TYPE header per metric and a labeled line carrying the live counter
	/// value, summed across broadcasts.
	#[tokio::test(start_paused = true)]
	async fn metrics_render_exposition() {
		let body = media_exposition(moq_net::stats::Registry::new(Default::default())).await;
		assert!(body.contains("moq_relay_bytes_total{tier=\"region/sjc\",role=\"subscriber\"} 56"));
		assert!(body.contains("moq_relay_sessions_opened_total{tier=\"\"} 1"));
	}

	#[tokio::test(start_paused = true)]
	async fn aggregate_exposition_without_a_publisher() {
		let config = crate::stats::Config {
			mode: Some(crate::stats::Mode::Aggregate),
			..Default::default()
		};
		assert!(config.check(&Default::default()).unwrap().is_none());
		let (producer, publisher) = config.build(moq_tokio::origin::spawn()).unwrap();
		assert!(publisher.is_none());
		let body = media_exposition(producer.registry().clone()).await;
		assert!(!body.contains("region/sjc"));
		assert!(body.contains("moq_relay_bytes_total{tier=\"\",role=\"subscriber\"} 56"));
		assert!(body.contains("moq_relay_sessions_opened_total{tier=\"\"} 2"));
	}

	async fn media_exposition(stats: moq_net::stats::Registry) -> String {
		use moq_net::Timestamp;
		use moq_net::stats::Tier;

		// Default-tier egress: an untagged local publisher writes, a tagged egress
		// consumer reads it out, so publisher `bytes` advance on the default tier.
		let default_ctx = stats
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let pub_origin = moq_tokio::origin::spawn();
		let egress = pub_origin.consume().with_stats(default_ctx.clone());
		let mut announced = egress.routes();
		let pub_source = pub_origin
			.route("demo/x", moq_net::origin::RouteOptions::default())
			.unwrap();
		let pub_track = pub_source.broadcast().create_track("video", timed()).unwrap();

		// Named-tier ingress: a tagged ingress producer writes, so subscriber
		// `bytes` advance on the regional tier.
		let regional_ctx = stats
			.tier(Tier::new(moq_net::Path::from_static("region/sjc")))
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("peer")));
		let sub_origin = moq_tokio::origin::spawn().with_stats(regional_ctx.clone());
		let sub_source = sub_origin
			.route("demo/x", moq_net::origin::RouteOptions::default())
			.unwrap();
		let sub_track = sub_source.broadcast().create_track("audio", timed()).unwrap();

		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;

		// Leave 46 bytes across two frames behind the live edge, then read 1234
		// egress bytes out of the default-tier broadcast.
		let (update, active) = next_update(&mut announced).await.unwrap();
		assert!(active);
		let bc = egress.request(update.prefix.clone(), None).await.unwrap();
		// A join reaching back past the first group, which its zero budget then skips as stale
		// once the second supersedes it.
		let join = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_secs(60)),
				max: Some(std::time::Duration::ZERO),
			},
		)]);
		let mut egress_sub = bc.track("video").unwrap().subscribe(join).await.unwrap();
		{
			let mut group = pub_track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(pub_track.largest().map_or(0, |largest| largest.group + 1))
						.unwrap(),
					vec![0u8; 12],
				))
				.unwrap();
			group
				.write_frame(Frame::new(
					moq_net::Timestamp::from_millis(group.start).unwrap(),
					vec![0u8; 34],
				))
				.unwrap();
			group.finish().unwrap();
		}
		{
			let group = pub_track
				.append_group(Frame::new(Timestamp::from_millis(10_000).unwrap(), vec![0u8; 1234]))
				.unwrap();
			group.finish().unwrap();
		}
		let mut group = egress_sub.recv_group().await.unwrap().unwrap();
		while group.read_frame().await.unwrap().is_some() {}

		// Write 56 ingress bytes into the regional-tier broadcast.
		{
			let group = sub_track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(sub_track.largest().map_or(0, |largest| largest.group + 1))
						.unwrap(),
					vec![0u8; 56],
				))
				.unwrap();
			group.finish().unwrap();
		}

		let body = render_metrics(&stats.snapshot(), &[], &[]);

		assert!(body.contains("# TYPE moq_relay_bytes counter"), "type header:\n{body}");
		assert!(
			body.contains("moq_relay_bytes_total{tier=\"\",role=\"publisher\"} 1234"),
			"default-tier egress bytes (empty tier label):\n{body}"
		);
		assert!(
			body.contains("moq_relay_stale_bytes_total{tier=\"\",role=\"publisher\"} 46"),
			"stale egress bytes:\n{body}"
		);
		assert!(
			body.contains("moq_relay_stale_frames_total{tier=\"\",role=\"publisher\"} 2"),
			"stale egress frames:\n{body}"
		);
		assert!(
			body.contains("moq_relay_stale_groups_total{tier=\"\",role=\"publisher\"} 1"),
			"stale egress groups:\n{body}"
		);
		body
	}

	/// Two plain egress sessions reading one compressed group share a single inflate.
	#[tokio::test(start_paused = true)]
	async fn metrics_count_one_inflate_per_group() {
		use moq_net::stats::{Registry, Tier};

		let stats = Registry::new(Default::default());
		let origin = moq_tokio::origin::spawn();
		let source = origin
			.route("demo/x", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = source
			.broadcast()
			.create_track(
				"catalog.json",
				timed().with_compression(moq_net::track::Compression::Deflate),
			)
			.unwrap();
		let payload = format!("{{\"pad\":\"{}\"}}", "abc".repeat(300));

		let mut readers = Vec::new();
		for session in ["a", "b"] {
			let ctx = stats
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::new(session).unwrap()));
			let egress = origin.consume().with_stats(ctx);
			let bc = egress.request("demo/x", None).await.unwrap();
			readers.push(bc.track("catalog.json").unwrap().subscribe(None).await.unwrap());
		}
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				payload.clone(),
			))
			.unwrap();
		group.finish().unwrap();
		for reader in &mut readers {
			let mut group = reader.recv_group().await.unwrap().unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload, payload.as_bytes());
		}

		let body = render_metrics(&stats.snapshot(), &[], &[]);
		assert!(
			body.contains(&format!(
				"moq_relay_inflated_bytes_total{{tier=\"\",role=\"publisher\"}} {}",
				payload.len()
			)),
			"one inflated copy:\n{body}"
		);
	}

	/// A fixed certificate handle listing one certificate per name, all expiring on 2033-05-18.
	fn fixed_certificates(names: &[&str]) -> moq_tokio::tls::Certificates {
		let pem: String = names
			.iter()
			.map(|name| {
				let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
				let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
				params.serial_number = Some(1u64.into());
				params.not_after = rcgen::date_time_ymd(2033, 5, 18);
				params.self_signed(&key).unwrap().pem()
			})
			.collect();
		moq_tokio::tls::Certificates::from_pem(pem.as_bytes()).unwrap()
	}

	/// Every family header and sample in an exposition, as `# TYPE family kind` and
	/// `kind name{labels} value`, sorted, so the comparison holds across text formats:
	/// only a renamed, relabeled, retyped, or revalued series changes it. Labels
	/// compare as a set, and bucket bounds and values as numbers.
	fn series(body: &str) -> Vec<String> {
		let mut types = std::collections::HashMap::new();
		let mut rows = Vec::new();
		for line in body.lines() {
			if let Some(header) = line.strip_prefix("# TYPE ") {
				let (family, kind) = header.split_once(' ').unwrap();
				types.insert(family.to_string(), kind.to_string());
				// A counter family may be named with or without its `_total` sample suffix.
				let family = match kind {
					"counter" => format!("{}_total", family.strip_suffix("_total").unwrap_or(family)),
					_ => family.to_string(),
				};
				rows.push(format!("# TYPE {family} {kind}"));
				continue;
			}
			if line.starts_with('#') || line.is_empty() {
				continue;
			}
			let (sample, value) = line.rsplit_once(' ').unwrap();
			let (name, labels) = sample.split_once('{').unwrap_or((sample, ""));
			let kind = std::iter::once(name)
				.chain(
					["_total", "_info", "_bucket", "_sum", "_count"]
						.map(|suffix| name.strip_suffix(suffix).unwrap_or(name)),
				)
				.find_map(|family| types.get(family))
				.unwrap_or_else(|| panic!("no TYPE for {name}"));

			let mut normalized = Vec::new();
			let mut rest = labels.strip_suffix('}').unwrap_or(labels);
			while let Some((key, tail)) = rest.split_once("=\"") {
				let mut end = 0;
				let mut escaped = false;
				for (i, c) in tail.char_indices() {
					match c {
						_ if escaped => escaped = false,
						'\\' => escaped = true,
						'"' => {
							end = i;
							break;
						}
						_ => {}
					}
				}
				let value = &tail[..end];
				let value = match (key, value.parse::<f64>()) {
					("le", Ok(bound)) => bound.to_string(),
					_ => value.to_string(),
				};
				normalized.push(format!("{key}=\"{value}\""));
				rest = tail[end + 1..].trim_start_matches(',');
			}

			// A label set is unordered: Prometheus sorts it on ingest.
			normalized.sort();
			let value: f64 = value.parse().unwrap();
			rows.push(format!("{kind} {name}{{{}}} {value}", normalized.join(",")));
		}
		rows.sort();
		rows
	}

	/// The whole `/metrics` series set for one fixture of every source, pinned so a
	/// renamed, relabeled, or retyped series fails here rather than on a dashboard.
	#[tokio::test(start_paused = true)]
	async fn metrics_series_are_pinned() {
		let stats = moq_net::stats::Registry::new(Default::default());
		let edge = stats.tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")));
		let origin = moq_tokio::origin::spawn()
			.with_stats(edge.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))));
		let _broadcast = origin.route("demo", moq_net::origin::RouteOptions::default()).unwrap();
		drop(edge.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("root"))));
		let refusals = crate::refusals::Refusals::default();
		refusals.record(
			crate::refusals::RefusalKind::Unavailable,
			&moq_auth::Request::new("test", moq_auth::Transport::Quic, "/"),
		);
		let (_trigger, shutdown) = crate::shutdown::Observer::new(std::time::Duration::from_secs(1));
		let pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(1024));

		let state = InternalState {
			stats,
			nodes: None,
			refusals: Some(refusals),
			pool: Some(pool.downgrade()),
			sessions: crate::session::Registry::new(),
			listeners: vec![moq_tokio::accept::Health::new("tcp")],
			certificates: vec![("quic", fixed_certificates(&["a.invalid", "b.invalid"]))],
			tokio: Vec::new(),
			#[cfg(uring)]
			uring: vec![moq_uring::metrics::Metrics::default()],
			#[cfg(not(uring))]
			uring: Vec::new(),
			demux: Some(moq_tokio::quic::demux::Counters::default()),
			shutdown: Some(shutdown),
		};
		let response = serve_metrics(State(state)).await;
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = std::str::from_utf8(&body).unwrap();

		// Panics are counted process-wide, so only the series is pinned, not its value.
		let mut actual = series(body);
		let panics = actual
			.iter()
			.position(|row| row.starts_with("counter moq_relay_panics_total{} "))
			.unwrap_or_else(|| panic!("no panic counter in:\n{body}"));
		actual.remove(panics);

		let mut expected: Vec<String> = EXPECTED_SERIES.trim().lines().map(str::to_string).collect();
		#[cfg(uring)]
		expected.extend(EXPECTED_URING_SERIES.trim().lines().map(str::to_string));
		expected.extend(EXPECTED_DEMUX_SERIES.trim().lines().map(str::to_string));
		expected.push("# TYPE moq_relay_build info".to_string());
		expected.push(format!(
			"info moq_relay_build_info{{version=\"{}\"}} 1",
			env!("CARGO_PKG_VERSION")
		));
		expected.sort();
		assert_eq!(actual, expected, "{body}");
	}

	const EXPECTED_SERIES: &str = r#"
# TYPE moq_relay_accept_failures_total counter
# TYPE moq_relay_accept_stalled_seconds gauge
# TYPE moq_relay_announces_ended_total counter
# TYPE moq_relay_announces_started_total counter
# TYPE moq_relay_bytes_total counter
# TYPE moq_relay_cache_capacity_bytes gauge
# TYPE moq_relay_cache_pinned_bytes gauge
# TYPE moq_relay_cache_used_bytes gauge
# TYPE moq_relay_control_rx_bytes_total counter
# TYPE moq_relay_control_rx_messages_total counter
# TYPE moq_relay_control_tx_bytes_total counter
# TYPE moq_relay_control_tx_messages_total counter
# TYPE moq_relay_credit_held_evicted_microseconds_total counter
# TYPE moq_relay_credit_held_readers_microseconds_total counter
# TYPE moq_relay_credit_stalled_microseconds_total counter
# TYPE moq_relay_credit_stalls_total counter
# TYPE moq_relay_cwnd_blocked_microseconds_total counter
# TYPE moq_relay_datagrams_total counter
# TYPE moq_relay_draining_sessions gauge
# TYPE moq_relay_fetches_total counter
# TYPE moq_relay_frames_total counter
# TYPE moq_relay_groups_total counter
# TYPE moq_relay_inflated_bytes_total counter
# TYPE moq_relay_pacing_blocked_microseconds_total counter
# TYPE moq_relay_panics_total counter
# TYPE moq_relay_requests_total counter
# TYPE moq_relay_route_changes_total counter
# TYPE moq_relay_route_refusals_total counter
# TYPE moq_relay_route_rewrites_total counter
# TYPE moq_relay_route_sessions_closed_total counter
# TYPE moq_relay_route_withdrawals_total counter
# TYPE moq_relay_sessions_closed_total counter
# TYPE moq_relay_sessions_connected gauge
# TYPE moq_relay_sessions_failed_total counter
# TYPE moq_relay_sessions_opened_total counter
# TYPE moq_relay_sessions_refused_total counter
# TYPE moq_relay_stale_bytes_total counter
# TYPE moq_relay_stale_frames_total counter
# TYPE moq_relay_stale_groups_total counter
# TYPE moq_relay_subscriptions_closed_total counter
# TYPE moq_relay_subscriptions_opened_total counter
# TYPE moq_relay_tls_certificate_not_after_seconds gauge
# TYPE moq_relay_tls_reload_failures_total counter
# TYPE moq_relay_viewers_closed_total counter
# TYPE moq_relay_viewers_opened_total counter
# TYPE moq_relay_wire_lost_bytes_total counter
# TYPE moq_relay_wire_rx_bytes_total counter
# TYPE moq_relay_wire_tx_bytes_total counter
counter moq_relay_accept_failures_total{class="connection",listener="tcp"} 0
counter moq_relay_accept_failures_total{class="exhausted",listener="tcp"} 0
counter moq_relay_accept_failures_total{class="unknown",listener="tcp"} 0
counter moq_relay_announces_ended_total{role="publisher",tier="edge"} 0
counter moq_relay_announces_ended_total{role="subscriber",tier="edge"} 0
counter moq_relay_announces_started_total{role="publisher",tier="edge"} 0
counter moq_relay_announces_started_total{role="subscriber",tier="edge"} 1
counter moq_relay_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_credit_held_evicted_microseconds_total{tier="edge"} 0
counter moq_relay_credit_held_readers_microseconds_total{tier="edge"} 0
counter moq_relay_credit_stalled_microseconds_total{tier="edge"} 0
counter moq_relay_credit_stalls_total{tier="edge"} 0
counter moq_relay_cwnd_blocked_microseconds_total{tier="edge"} 0
counter moq_relay_datagrams_total{role="publisher",tier="edge"} 0
counter moq_relay_datagrams_total{role="subscriber",tier="edge"} 0
counter moq_relay_fetches_total{role="publisher",tier="edge"} 0
counter moq_relay_fetches_total{role="subscriber",tier="edge"} 0
counter moq_relay_frames_total{role="publisher",tier="edge"} 0
counter moq_relay_frames_total{role="subscriber",tier="edge"} 0
counter moq_relay_groups_total{role="publisher",tier="edge"} 0
counter moq_relay_groups_total{role="subscriber",tier="edge"} 0
counter moq_relay_inflated_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_inflated_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_pacing_blocked_microseconds_total{tier="edge"} 0
counter moq_relay_requests_total{tier="edge"} 1
counter moq_relay_route_changes_total{tier="edge"} 0
counter moq_relay_route_refusals_total{reason="looped",tier="edge"} 0
counter moq_relay_route_refusals_total{reason="path",tier="edge"} 0
counter moq_relay_route_refusals_total{reason="scope",tier="edge"} 0
counter moq_relay_route_rewrites_total{tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="malformed",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="other",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="overrun",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="role",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="stalled",tier="edge"} 0
counter moq_relay_route_sessions_closed_total{kind="unasked",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="received",kind="dead",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="received",kind="drain",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="sent",kind="dead",tier="edge"} 0
counter moq_relay_route_withdrawals_total{direction="sent",kind="drain",tier="edge"} 0
counter moq_relay_sessions_closed_total{tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="application",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="expired",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="idle_timeout",tier="edge"} 0
counter moq_relay_sessions_failed_total{kind="transport",tier="edge"} 0
counter moq_relay_sessions_opened_total{tier="edge"} 1
counter moq_relay_sessions_refused_total{reason="expired"} 0
counter moq_relay_sessions_refused_total{reason="forbidden"} 0
counter moq_relay_sessions_refused_total{reason="limit"} 0
counter moq_relay_sessions_refused_total{reason="membership"} 0
counter moq_relay_sessions_refused_total{reason="refused"} 0
counter moq_relay_sessions_refused_total{reason="request"} 0
counter moq_relay_sessions_refused_total{reason="unavailable"} 1
counter moq_relay_tls_reload_failures_total{listener="quic"} 0
gauge moq_relay_tls_certificate_not_after_seconds{index="0",listener="quic",name="a.invalid"} 1999987200
gauge moq_relay_tls_certificate_not_after_seconds{index="1",listener="quic",name="b.invalid"} 1999987200
counter moq_relay_stale_bytes_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_bytes_total{role="subscriber",tier="edge"} 0
counter moq_relay_stale_frames_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_frames_total{role="subscriber",tier="edge"} 0
counter moq_relay_stale_groups_total{role="publisher",tier="edge"} 0
counter moq_relay_stale_groups_total{role="subscriber",tier="edge"} 0
counter moq_relay_subscriptions_closed_total{role="publisher",tier="edge"} 0
counter moq_relay_subscriptions_closed_total{role="subscriber",tier="edge"} 0
counter moq_relay_subscriptions_opened_total{role="publisher",tier="edge"} 0
counter moq_relay_subscriptions_opened_total{role="subscriber",tier="edge"} 0
counter moq_relay_viewers_closed_total{role="publisher",tier="edge"} 0
counter moq_relay_viewers_closed_total{role="subscriber",tier="edge"} 0
counter moq_relay_viewers_opened_total{role="publisher",tier="edge"} 0
counter moq_relay_viewers_opened_total{role="subscriber",tier="edge"} 0
counter moq_relay_wire_lost_bytes_total{tier="edge"} 0
counter moq_relay_wire_rx_bytes_total{tier="edge"} 0
counter moq_relay_wire_tx_bytes_total{tier="edge"} 0
gauge moq_relay_accept_stalled_seconds{listener="tcp"} 0
gauge moq_relay_cache_capacity_bytes{} 1024
gauge moq_relay_cache_pinned_bytes{} 0
gauge moq_relay_cache_used_bytes{} 0
gauge moq_relay_draining_sessions{} 0
gauge moq_relay_sessions_connected{state="active",tier="edge"} 0
gauge moq_relay_sessions_connected{state="idle",tier="edge"} 1
"#;

	#[cfg(uring)]
	const EXPECTED_URING_SERIES: &str = r#"
# TYPE moq_relay_uring_completions_total counter
# TYPE moq_relay_uring_cqes_per_enter histogram
# TYPE moq_relay_uring_enters_total counter
# TYPE moq_relay_uring_parks_total counter
# TYPE moq_relay_uring_passes_total counter
# TYPE moq_relay_uring_rx_datagrams_total counter
# TYPE moq_relay_uring_rx_enobufs_total counter
# TYPE moq_relay_uring_rx_exhausted_total counter
# TYPE moq_relay_uring_rx_pool_bytes gauge
# TYPE moq_relay_uring_rx_pool_in_use_bytes gauge
# TYPE moq_relay_uring_rx_receives_total counter
# TYPE moq_relay_uring_sq_full_enters_total counter
# TYPE moq_relay_uring_sqes_per_enter histogram
# TYPE moq_relay_uring_submissions_total counter
# TYPE moq_relay_uring_timers_active gauge
# TYPE moq_relay_uring_timers_armed_total counter
# TYPE moq_relay_uring_timers_cancelled_total counter
# TYPE moq_relay_uring_timers_fired_total counter
# TYPE moq_relay_uring_turns_total counter
# TYPE moq_relay_uring_tx_datagrams_total counter
# TYPE moq_relay_uring_tx_oversized_total counter
# TYPE moq_relay_uring_tx_pool_bytes gauge
# TYPE moq_relay_uring_tx_pool_in_use_bytes gauge
# TYPE moq_relay_uring_tx_sends_total counter
# TYPE moq_relay_uring_tx_stalls_total counter
# TYPE moq_relay_uring_wakes_total counter
counter moq_relay_uring_completions_total{worker="0"} 0
counter moq_relay_uring_enters_total{worker="0"} 0
counter moq_relay_uring_parks_total{worker="0"} 0
counter moq_relay_uring_passes_total{worker="0"} 0
counter moq_relay_uring_rx_datagrams_total{worker="0"} 0
counter moq_relay_uring_rx_enobufs_total{worker="0"} 0
counter moq_relay_uring_rx_exhausted_total{worker="0"} 0
counter moq_relay_uring_rx_receives_total{worker="0"} 0
counter moq_relay_uring_sq_full_enters_total{worker="0"} 0
counter moq_relay_uring_submissions_total{worker="0"} 0
counter moq_relay_uring_timers_armed_total{worker="0"} 0
counter moq_relay_uring_timers_cancelled_total{worker="0"} 0
counter moq_relay_uring_timers_fired_total{worker="0"} 0
counter moq_relay_uring_turns_total{worker="0"} 0
counter moq_relay_uring_tx_datagrams_total{worker="0"} 0
counter moq_relay_uring_tx_oversized_total{worker="0"} 0
counter moq_relay_uring_tx_sends_total{worker="0"} 0
counter moq_relay_uring_tx_stalls_total{worker="0"} 0
counter moq_relay_uring_wakes_total{worker="0"} 0
gauge moq_relay_uring_rx_pool_bytes{worker="0"} 0
gauge moq_relay_uring_rx_pool_in_use_bytes{worker="0"} 0
gauge moq_relay_uring_timers_active{worker="0"} 0
gauge moq_relay_uring_tx_pool_bytes{worker="0"} 0
gauge moq_relay_uring_tx_pool_in_use_bytes{worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="0",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="1",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="128",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="16",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="2",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="256",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="32",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="4",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="64",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="8",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_bucket{le="inf",worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_count{worker="0"} 0
histogram moq_relay_uring_cqes_per_enter_sum{worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="0",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="1",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="128",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="16",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="2",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="256",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="32",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="4",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="64",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="8",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_bucket{le="inf",worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_count{worker="0"} 0
histogram moq_relay_uring_sqes_per_enter_sum{worker="0"} 0
"#;

	const EXPECTED_DEMUX_SERIES: &str = r#"
# TYPE moq_relay_demux_dropped_total counter
counter moq_relay_demux_dropped_total{reason="overflow"} 0
counter moq_relay_demux_dropped_total{reason="stun"} 0
counter moq_relay_demux_dropped_total{reason="unclaimed"} 0
counter moq_relay_demux_dropped_total{reason="unknown"} 0
"#;
}
