use std::{
	net,
	path::PathBuf,
	sync::Arc,
	task::{Context, Poll},
};

use anyhow::Context as _;
use axum::{
	Router,
	body::Body,
	extract::{ConnectInfo, Extension, Path, Query, State},
	http::{self, Method, StatusCode},
	response::{Html, IntoResponse, Response},
	routing::get,
};
use axum_server::{accept::Accept, tls_rustls::RustlsConfig};
use bytes::Bytes;
use futures::{FutureExt, future::BoxFuture};
use tower_service::Service;

use crate::{auth, cluster};

pub mod rtmp;

/// Configuration for the HTTP/HTTPS web server.
#[derive(usage_rs::Args, Clone, Debug, serde::Deserialize, serde::Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Plain HTTP listener settings.
	#[usage(flatten)]
	#[serde(default)]
	pub http: Http,

	/// HTTPS listener settings with TLS.
	#[usage(flatten)]
	#[serde(default)]
	pub https: Https,

	/// If true (default), expose a WebTransport compatible WebSocket polyfill.
	#[usage(
		long = "web-ws",
		env = "MOQ_WEB_WS",
		setting = "web.ws",
		default = "true",
		bool_value
	)]
	pub ws: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			http: Http::default(),
			https: Https::default(),
			ws: true,
		}
	}
}

impl Config {
	/// Whether the WebSocket polyfill is served.
	pub fn resolved_ws(&self) -> bool {
		self.ws
	}
}

/// Plain HTTP listener configuration.
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Http {
	/// Socket address to bind the HTTP listener to.
	#[usage(
		long = "web-http-listen",
		name = "http-listen",
		env = "MOQ_WEB_HTTP_LISTEN",
		setting = "web.http.listen"
	)]
	pub listen: Option<net::SocketAddr>,
}

/// HTTPS listener configuration with TLS certificates and keys.
#[serde_with::serde_as]
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Https {
	/// Override the process-default rustls provider for this HTTPS and WSS listener.
	#[usage(skip)]
	#[serde(skip)]
	pub provider: Option<moq_tokio::crypto::Provider>,

	/// Socket address to bind the HTTPS listener to, serving `cert`/`key`.
	#[usage(
		long = "web-https-listen",
		name = "web-https-listen",
		env = "MOQ_WEB_HTTPS_LISTEN",
		setting = "web.https.listen"
	)]
	pub listen: Option<net::SocketAddr>,

	/// Load certificate chains from disk. The relay defaults both files to listen.tls unless a resolver is set.
	///
	/// In config files, accepts either a single string or a TOML array.
	#[usage(
		long = "web-https-cert",
		name = "web-https-cert",
		delimiter = ',',
		env = "MOQ_WEB_HTTPS_CERT",
		setting = "web.https.cert"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub cert: Vec<PathBuf>,

	/// Load the given private key files from disk.
	///
	/// Each key is paired with the certificate chain at the same index.
	/// In config files, accepts either a single string or a TOML array.
	#[usage(
		long = "web-https-key",
		name = "web-https-key",
		delimiter = ',',
		env = "MOQ_WEB_HTTPS_KEY",
		setting = "web.https.key"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub key: Vec<PathBuf>,

	/// PEM file(s) of root CAs for validating optional client certificates (mTLS).
	///
	/// When set, clients *may* present a certificate during the TLS handshake.
	/// A verified peer is reported to the auth source as [`MtlsPeer`], a fact for
	/// the server behind `--auth-url` to weigh; it grants nothing on its own, and
	/// under `--auth-public` the peer gets what any anonymous session gets. Same
	/// as the QUIC listener's `--listen-tls-root`.
	///
	/// In config files, accepts either a single string or a TOML array.
	#[usage(
		long = "web-https-root",
		name = "web-https-root",
		delimiter = ',',
		env = "MOQ_WEB_HTTPS_ROOT",
		setting = "web.https.root"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub root: Vec<PathBuf>,

	/// Consult this resolver first on every handshake; when it returns `None`, the
	/// certificates from `cert` and `key` answer by SNI as usual.
	///
	/// The HTTPS counterpart of [`moq_tokio::tls::Listen::resolver`], with the same
	/// semantics: a resolver alone is enough to serve, client authentication still
	/// follows `root`, and fingerprints cover only the certificate files. Not
	/// settable from the CLI or a config file.
	#[usage(skip)]
	#[serde(skip)]
	pub resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,

	/// Answer ACME's TLS-ALPN-01 challenge (RFC 8737) on this listener.
	///
	/// A ClientHello offering `acme-tls/1` completes its handshake on the
	/// certificate the [`resolver`](Self::resolver) picks, under a TLS config that
	/// offers only that ALPN and never resumes a session, and the connection closes
	/// once the handshake is done, without reaching the HTTP server. Needs a
	/// resolver to serve the validation certificate. Not settable from the CLI or a
	/// config file.
	#[usage(skip)]
	#[serde(skip)]
	pub acme_tls_alpn01: bool,
}

// These settings only forward the provider and resolver to the TLS builder.
// A panic in either cannot leave the settings half-updated.
impl std::panic::UnwindSafe for Https {}
impl std::panic::RefUnwindSafe for Https {}
impl std::panic::UnwindSafe for Config {}
impl std::panic::RefUnwindSafe for Config {}

/// Shared state passed to all web handler routes. An internal detail: callers
/// build a [`Web`] from its parts via [`Builder`] rather than constructing this.
pub(crate) struct WebState {
	/// The authenticator for verifying incoming requests.
	pub(crate) auth: auth::Auth,
	/// The cluster state for resolving origins.
	pub(crate) cluster: cluster::Cluster,
	/// TLS certificate information served at `/certificate.sha256`.
	pub(crate) certificates: moq_tokio::tls::Certificates,
	/// Relay-wide shutdown broadcast; WebSocket and `tls://` sessions drain with a
	/// GOAWAY when it fires. Defaults to a handle that never fires.
	pub(crate) shutdown: crate::shutdown::Observer,
	/// Live sessions on this node, so a WebSocket or `tls://` session is listed and
	/// nudged like a QUIC one.
	pub(crate) sessions: crate::session::Registry,
	/// How long a connection may sit with no complete request in flight (TLS
	/// handshake and partial headers included), and a WebSocket wait for its MoQ
	/// SETUP; `None` waits forever.
	pub(crate) timeout: Option<std::time::Duration>,
	/// The moq-net server each upgraded WebSocket accepts its session with.
	pub(crate) server: moq_net::Server,
	/// The `[quic]` windows and stream count each WebSocket session starts with.
	pub(crate) quic: moq_tokio::quic::Resolved,
}

/// The bound addresses of the public web listeners.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct Addrs {
	/// The plain HTTP listener, if configured.
	pub http: Option<net::SocketAddr>,
	/// The HTTPS listener, if configured.
	pub https: Option<net::SocketAddr>,
}

/// Assembles a [`Web`] from its parts and the optional knobs, then [`build`](Self::build)s it.
pub struct Builder {
	state: WebState,
	config: Config,
	/// The versions [`WebState::server`] accepts, which pick the WebSocket subprotocol.
	versions: moq_net::Versions,
	tls_stream: Option<moq_tokio::tcp::TlsAcceptor>,
}

impl Builder {
	/// Start from the web server's parts. `certificates` is the relay's TLS
	/// certificate handle (e.g. `server.certificates()`), whose fingerprints are
	/// served at `/certificate.sha256`. Certificates a resolver serves are not
	/// covered.
	pub fn new(
		auth: auth::Auth,
		cluster: cluster::Cluster,
		certificates: moq_tokio::tls::Certificates,
		config: Config,
	) -> Self {
		let listen = moq_tokio::listen::Config::default();
		Self {
			state: WebState {
				auth,
				cluster,
				certificates,
				shutdown: crate::shutdown::Observer::disabled(),
				sessions: crate::session::Registry::new(),
				timeout: Some(moq_net::server::DEFAULT_TIMEOUT),
				server: listen.server().expect("the default listen config is valid"),
				quic: Default::default(),
			},
			config,
			versions: listen.versions(),
			tls_stream: None,
		}
	}

	/// Accept WebSocket sessions as `listen` describes, the way the relay's other listeners do:
	/// its versions, the extensions and implementation SETUP offers, and its timeout.
	///
	/// The timeout closes a connection that sits that long with no complete request in
	/// flight, including one stalled in its TLS handshake or headers or idle in keep-alive,
	/// or that stops sending a request body or taking a response, bounds an HTTP request's auth admission (answering 502 past it), and bounds a
	/// WebSocket's MoQ SETUP after the upgrade. `none`, or a timeout past the clock's
	/// range, waits forever; zero is refused. Defaults to
	/// [`moq_tokio::listen::Config::default`].
	pub fn with_listen(mut self, listen: &moq_tokio::listen::Config) -> anyhow::Result<Self> {
		self.state.timeout = listen.resolved_timeout()?;
		self.state.server = listen.server()?;
		self.versions = listen.versions();
		Ok(self)
	}

	/// Count accepted public connections in the relay drain and send WebSockets a GOAWAY.
	/// Without this coordination they are cut off on process exit.
	pub fn with_shutdown(mut self, shutdown: crate::shutdown::Observer) -> Self {
		self.state.shutdown = shutdown;
		self
	}

	/// Start each WebSocket session at `quic`'s windows and stream count, the relay's
	/// `[quic]` section, as its QUIC and `tcp://` sessions do. Defaults to the `[quic]`
	/// defaults.
	pub fn with_quic(mut self, quic: &moq_tokio::quic::Config) -> Self {
		self.state.quic = quic.resolve();
		self
	}

	/// Register WebSocket sessions in the node's live table so they can be listed
	/// and nudged. Without it they are served but do not appear.
	pub fn with_sessions(mut self, sessions: crate::session::Registry) -> Self {
		self.state.sessions = sessions;
		self
	}

	/// Serve `tls://` on the HTTPS listener with `acceptor`, usually
	/// [`moq_tokio::Server::tls_acceptor`].
	///
	/// A ClientHello that offers one of its moq ALPNs finishes with the listen TLS
	/// identity and becomes a MoQ session. Every other connection keeps
	/// `https.cert`, so browsers and RTMPS clients are unaffected.
	pub fn with_tls_acceptor(mut self, acceptor: Option<moq_tokio::tcp::TlsAcceptor>) -> Self {
		self.tls_stream = acceptor;
		self
	}

	/// Finish the web server, its state fixed from here on.
	pub fn build(mut self) -> Web {
		if let Some(link) = self.state.cluster.links(self.state.quic.receive_window) {
			self.state.quic.initial_bidi_window = link.initial_window;
		}
		Web {
			state: Arc::new(self.state),
			config: self.config,
			versions: self.versions,
			health: moq_tokio::accept::Health::new("web"),
			http_listener: None,
			https_listener: None,
			https_tls: None,
			rtmp: rtmp::Handoff::default(),
			tls_stream: self.tls_stream,
			addrs: Addrs::default(),
		}
	}
}

/// The HTTP/HTTPS server, built by a [`Builder`].
pub struct Web {
	state: Arc<WebState>,
	config: Config,
	/// The versions [`WebState::server`] accepts, which pick the WebSocket subprotocol.
	versions: moq_net::Versions,
	health: moq_tokio::accept::Health,
	http_listener: Option<net::TcpListener>,
	https_listener: Option<net::TcpListener>,
	/// The HTTPS listener's TLS, without `tls://`, which [`serve`](Self::serve) adds.
	https_tls: Option<crate::listener::Tls>,
	rtmp: rtmp::Handoff,
	/// Serves `tls://` on the HTTPS listener, when the relay has a listen identity.
	tls_stream: Option<moq_tokio::tcp::TlsAcceptor>,
	addrs: Addrs,
}

impl Web {
	/// Serve these listeners, already bound, in place of binding `http.listen` and
	/// `https.listen`.
	pub(crate) fn with_bound(
		mut self,
		http: Option<net::TcpListener>,
		https: Option<net::TcpListener>,
	) -> anyhow::Result<Self> {
		if let Some(listener) = http {
			let addr = listener.local_addr().context("failed to resolve HTTP bind address")?;
			self.addrs.http = Some(addr);
			tracing::info!(%addr, kind = "http", "listening");
			self.http_listener = Some(listener);
		}
		if let Some(listener) = https {
			let addr = listener.local_addr().context("failed to resolve HTTPS bind address")?;
			self.addrs.https = Some(addr);
			tracing::info!(%addr, kind = "https", "listening");
			self.https_listener = Some(listener);
		}
		Ok(self)
	}

	/// Bind the configured listeners now, so [`addrs`](Self::addrs) reports ephemeral ports before serving.
	pub fn bind(mut self) -> anyhow::Result<Self> {
		let https = &self.config.https;
		if https.listen.is_none() {
			for (flag, set) in [
				("--web-https-cert", !https.cert.is_empty()),
				("--web-https-key", !https.key.is_empty()),
				("--web-https-root", !https.root.is_empty()),
				("web::Https::resolver", https.resolver.is_some()),
				("web::Https::provider", https.provider.is_some()),
				("web::Https::acme_tls_alpn01", https.acme_tls_alpn01),
			] {
				anyhow::ensure!(!set, "{flag} requires --web-https-listen");
			}
		}
		anyhow::ensure!(
			!https.acme_tls_alpn01 || https.resolver.is_some(),
			"web::Https::acme_tls_alpn01 needs web::Https::resolver to serve the validation certificate"
		);
		if self.https_tls.is_none() && self.config.https.listen.is_some() {
			self.https_tls =
				Some(build_https_tls(&self.config.https).context("check --web-https-cert and --web-https-key")?);
		}
		if let Some(listen) = self.config.http.listen
			&& self.http_listener.is_none()
		{
			let listener =
				moq_tokio::bind::tcp(listen).with_context(|| format!("failed to bind HTTP listener at {listen}"))?;
			let addr = listener.local_addr().context("failed to resolve HTTP bind address")?;
			self.addrs.http = Some(addr);
			tracing::info!(%addr, kind = "http", "listening");
			self.http_listener = Some(listener);
		}
		if let Some(listen) = self.config.https.listen
			&& self.https_listener.is_none()
		{
			let listener =
				moq_tokio::bind::tcp(listen).with_context(|| format!("failed to bind HTTPS listener at {listen}"))?;
			let addr = listener.local_addr().context("failed to resolve HTTPS bind address")?;
			self.addrs.https = Some(addr);
			tracing::info!(%addr, kind = "https", "listening");
			self.https_listener = Some(listener);
		}
		Ok(self)
	}

	/// Take the RTMP and RTMPS connections the HTTP and HTTPS listeners classify.
	///
	/// RTMP opens with a byte no HTTP request or TLS ClientHello starts with, and an
	/// RTMPS client negotiates no ALPN, so both share the web ports. Until this is
	/// called, or once the returned consumer is dropped, they are logged and closed.
	/// `None` once taken.
	pub fn rtmp(&mut self) -> Option<rtmp::Incoming> {
		self.rtmp.incoming()
	}

	/// The actual bound addresses after [`bind`](Self::bind) or [`crate::Relay::load`].
	pub fn addrs(&self) -> Addrs {
		self.addrs
	}

	/// Current served fingerprints, for a programmatic test fixture.
	#[cfg(feature = "test-support")]
	pub(crate) fn certificate_fingerprints(&self) -> Vec<String> {
		self.state.certificates.fingerprints()
	}

	/// A live handle to the accept-loop health of the HTTP/HTTPS listeners, for an
	/// embedder that publishes it (see [`moq_tokio::accept`]).
	///
	/// This is the one signal that leaves the process when the public listener goes
	/// dark: [`serve`](Self::serve) never gives up, so a node can be unable to accept
	/// a WebSocket session, a WHIP offer, or an HLS request while every other metric
	/// looks healthy. Take it before `serve` consumes the server.
	///
	/// `None` when neither listener is configured, so a QUIC-only relay publishes no
	/// counters for a socket it never opens. A permanently-zero series for an absent
	/// listener reads as a watch that is passing when there is nothing there to watch.
	///
	/// When both are configured they share one handle. The failures worth escalating
	/// on are process- or host-wide (out of descriptors, out of kernel memory), so an
	/// HTTP accept that succeeds is real evidence that the HTTPS one is not stalled
	/// either.
	pub fn accept_health(&self) -> Option<moq_tokio::accept::Health> {
		let configured = self.config.http.listen.is_some() || self.config.https.listen.is_some();
		configured.then(|| self.health.clone())
	}

	/// A live handle to the certificates the HTTPS listener serves from
	/// [`Https::cert`], or `None` before [`bind`](Self::bind) or without `https.listen`.
	pub fn https_certificates(&self) -> Option<moq_tokio::tls::Certificates> {
		self.https_tls.as_ref().map(|tls| tls.serve.certificates())
	}

	/// Build the default web router with `state` applied, returning a
	/// state-erased [`Router`] an embedder can extend (`merge`/`nest` extra
	/// routes) before handing it to [`crate::Relay::with_web`] or
	/// [`serve`](Self::serve).
	///
	/// This is the public-facing router (customer media routes plus a liveness
	/// probe). `/metrics` is deliberately NOT here: node traffic counters ride
	/// the separate internal listener ([`internal::Internal`](crate::internal::Internal)) so they're
	/// never exposed on the public listener.
	///
	/// Includes the WebSocket polyfill catch-all (`/{*path}`, when
	/// `config.ws`), but NOT the
	/// landing-page fallback (that is global, so [`serve`](Self::serve) sets it
	/// once across the merged router). GET CORS is applied to the complete router by [`Self::serve`],
	/// including any routes the embedder merges in without their own policy.
	pub fn routes(&self) -> Router {
		// These responses depend on the caller's grant, including when auth or
		// extraction fails. Publisher bytes must never become active content.
		let granted = Router::new()
			.route("/announced", get(serve_announced))
			.route("/announced/{*prefix}", get(serve_announced))
			.route("/fetch/{*path}", get(serve_fetch))
			.layer(axum::middleware::map_response(async |mut response: Response| {
				let headers = response.headers_mut();
				headers.insert(
					http::header::CACHE_CONTROL,
					http::HeaderValue::from_static("private, no-store"),
				);
				headers.insert(
					http::header::X_CONTENT_TYPE_OPTIONS,
					http::HeaderValue::from_static("nosniff"),
				);
				response
			}));
		let app = Router::new()
			.route("/health", get(serve_health))
			.route("/ready", get(serve_ready))
			.route("/certificate.sha256", get(serve_fingerprint))
			.merge(granted);

		// If WebSocket is enabled, add the WebSocket route. Both `/` and
		// `/{*path}` map to the same handler so a client that dials a bare
		// `host:port` with no path (e.g. `moqsink url="https://host:4443"`)
		// still gets a WebSocket upgrade at the empty (root) auth scope. Without
		// the root route, axum's wildcard never matches `/`, the request falls
		// through to the landing page, and the client's WS fallback is silently
		// dead.
		let app = if self.config.resolved_ws() {
			app.route("/", axum::routing::any(crate::websocket::serve_ws))
				.route("/{*path}", axum::routing::any(crate::websocket::serve_ws))
		} else {
			app
		};

		app.layer(Extension(self.versions.clone()))
			.with_state(self.state.clone())
	}

	/// Serve `app` on the configured HTTP/HTTPS listeners until they shut down.
	///
	/// Applies the landing-page fallback (so an unmatched route renders the
	/// informational page rather than a bare 404) and owns the listener +
	/// TLS machinery: optional mTLS client-cert extraction and hot cert
	/// reload. The caller builds `app` from [`routes`](Self::routes) plus any
	/// extra routes it merged in. An embedder driving a [`crate::Relay`]
	/// passes that router to [`crate::Relay::with_web`] instead of calling this.
	/// Every route can extract the accepted peer as `ConnectInfo<SocketAddr>`.
	///
	/// [`with_listen`](Builder::with_listen)'s timeout keeps bounding a connection that an
	/// extra route upgrades to another protocol; only the relay's WebSocket route lifts it.
	pub async fn serve(self, app: Router) -> anyhow::Result<()> {
		let Web {
			state,
			config,
			health,
			http_listener,
			https_listener,
			https_tls,
			rtmp,
			tls_stream,
			..
		} = self.bind()?;
		let app = app
			.fallback(serve_landing)
			.layer(axum::middleware::from_fn(get_cors))
			.into_make_service_with_connect_info::<net::SocketAddr>();
		let ws = config.resolved_ws();
		// Connections still classifying outlive this future, and must not keep the
		// RTMP consumer waiting once it returns.
		let _rtmp = rtmp.close_on_drop();
		// Each request is admitted on its own, so a connection may have as many in flight
		// as a session may have credentials verifying; the client queues the rest.
		let streams = u32::try_from(state.auth.verifications()).unwrap_or(u32::MAX);

		let http = if let Some(listener) = http_listener {
			let server = crate::listener::server(
				listener,
				crate::listener::Config {
					health: health.clone(),
					timeout: state.timeout,
					admission: Some(state.shutdown.admission.clone()),
				},
				WebAcceptor::plain(ws, rtmp.clone(), state.clone()),
			)?;
			Some(Box::pin(server.max_concurrent_streams(streams).serve(app.clone())))
		} else {
			None
		};

		let https = if let Some(listener) = https_listener {
			let tls = crate::listener::Tls {
				qmux: tls_stream,
				..https_tls.expect("HTTPS config was built before binding")
			};
			let server = crate::listener::server(
				listener,
				crate::listener::Config {
					health: health.clone(),
					timeout: state.timeout,
					admission: Some(state.shutdown.admission.clone()),
				},
				WebAcceptor::tls(tls, ws, rtmp, state.clone()),
			)?;
			Some(Box::pin(server.max_concurrent_streams(streams).serve(app)))
		} else {
			None
		};

		// Both servers are boxed, since a debug build copies each one into this poll's
		// stack frame several times.
		tokio::select! {
			Some(res) = async move { Some(http?.await) } => res?,
			Some(res) = async move { Some(https?.await) } => res?,
			else => {},
		};

		Ok(())
	}

	/// Runs the default router on the configured listeners until they shut
	/// down. Convenience for the standalone binary; equivalent to
	/// `web.serve(web.routes())`.
	pub async fn run(self) -> anyhow::Result<()> {
		let app = self.routes();
		self.serve(app).await
	}
}

// Public GET routes are readable cross-origin. Preserve an embedder's own
// response policy and leave every other method to its router.
async fn get_cors(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
	let method = request.method().clone();
	if method == Method::OPTIONS
		&& request.headers().get(http::header::ACCESS_CONTROL_REQUEST_METHOD)
			== Some(&http::HeaderValue::from_static("GET"))
	{
		let mut response = StatusCode::OK.into_response();
		response.headers_mut().insert(
			http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
			http::HeaderValue::from_static("*"),
		);
		response.headers_mut().insert(
			http::header::ACCESS_CONTROL_ALLOW_METHODS,
			http::HeaderValue::from_static("GET"),
		);
		if let Some(headers) = request.headers().get(http::header::ACCESS_CONTROL_REQUEST_HEADERS) {
			response
				.headers_mut()
				.insert(http::header::ACCESS_CONTROL_ALLOW_HEADERS, headers.clone());
		}
		return response;
	}

	let mut response = next.run(request).await;
	if method == Method::GET
		&& !response
			.headers()
			.contains_key(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
	{
		response.headers_mut().insert(
			http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
			http::HeaderValue::from_static("*"),
		);
	}
	response
}

/// Build the HTTPS listener's TLS: its HTTP config and, for
/// [`acme_tls_alpn01`](Https::acme_tls_alpn01), a separate config that answers
/// only the challenge.
fn build_https_tls(https: &Https) -> anyhow::Result<crate::listener::Tls> {
	let (serve, http) = build_https_config(https)?;
	let acme = match https.acme_tls_alpn01 {
		true => Some(acme_tls_config(&serve)?),
		false => None,
	};
	Ok(crate::listener::Tls {
		http: RustlsConfig::from_config(http),
		serve,
		qmux: None,
		acme,
	})
}

/// The config a TLS-ALPN-01 challenge completes under: the same resolver and
/// client verifier as HTTPS, offering only `acme-tls/1`.
///
/// Resumption is off, so a client holding an HTTPS session cannot resume into
/// the challenge and skip the certificate the resolver picks for it.
fn acme_tls_config(serve: &moq_tokio::tls::Serve) -> anyhow::Result<Arc<rustls::ServerConfig>> {
	let config = serve
		.config(vec![crate::listener::ACME_TLS_ALPN.to_vec()])
		.context("failed to build ACME TLS-ALPN-01 config")?;
	let mut config = Arc::unwrap_or_clone(config);
	config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
	config.send_tls13_tickets = 0;
	Ok(Arc::new(config))
}

/// Load the HTTPS listener's TLS policy and build its [`rustls::ServerConfig`].
///
/// The policy reloads the certificate, key, and root files in place, so the config
/// serves each rotation without a rebuild. TLS version is left at the rustls default
/// (1.2 + 1.3) so older clients can still hit the HTTPS API; the QUIC server
/// separately forces 1.3. A [`resolver`](Https::resolver), when set, answers each
/// handshake before the files do.
fn build_https_config(https: &Https) -> anyhow::Result<(moq_tokio::tls::Serve, Arc<rustls::ServerConfig>)> {
	anyhow::ensure!(
		!https.cert.is_empty() || https.resolver.is_some(),
		"web.https.cert must include at least one certificate when web.https.listen is configured"
	);
	anyhow::ensure!(
		https.cert.len() == https.key.len(),
		"web.https.cert and web.https.key must have the same number of entries"
	);

	let mut tls = moq_tokio::tls::Listen::default();
	tls.provider = https.provider.clone();
	tls.cert = https.cert.clone();
	tls.key = https.key.clone();
	tls.root = https.root.clone();
	tls.resolver = https.resolver.clone();

	let serve = tls
		.load()
		.context("failed to load HTTPS TLS (--web-https-cert, --web-https-key, --web-https-root)")?;
	let config = serve
		.config(vec![b"h2".to_vec(), b"http/1.1".to_vec()])
		.context("failed to build https TLS config")?;
	Ok((serve, config))
}

/// The kernel's view of the TCP connection a request arrived on.
///
/// An HTTP upgrade hands the WebSocket a type-erased stream, so qmux can't find the
/// socket underneath it and would otherwise report no RTT until its own `QX_PING`
/// completes a round trip. Capturing the descriptor at accept time, before TLS and
/// hyper take ownership, lets the MoQ session report latency from the first moment.
///
/// Absent on platforms with no readable TCP info, and on any socket the read fails
/// for; handlers extract `Option<Extension<SocketStats>>` accordingly.
#[derive(Clone)]
pub(crate) struct SocketStats(pub(crate) moq_tokio::websocket::SocketStats);

/// The client certificate HTTPS mTLS verified, inserted as a request extension.
///
/// Embedded routes can extract `Option<Extension<MtlsPeer>>` to mirror the
/// built-in relay handlers and report the identity in their auth request; it is a
/// fact for the auth server to weigh, never a grant on its own.
#[derive(Clone, Debug)]
pub struct MtlsPeer(pub moq_tokio::tls::PeerIdentity);

/// The SNI that selected the HTTPS certificate, inserted as a request extension.
///
/// Plain HTTP has no handshake to name a host, so it never carries one; the `Host`
/// header and `:authority` are client-chosen and never stand in for it.
#[derive(Clone, Debug)]
pub(crate) struct ServerName(pub(crate) String);

/// Accepts a connection on a public web listener.
///
/// Classifies the connection (terminating TLS on `https://`), hands RTMP to
/// [`rtmp::Incoming`], serves `tls://`, and captures the socket of an HTTP one.
/// Both listeners wrap this same acceptor, so the capture cannot reach one and
/// miss the other.
#[derive(Clone)]
struct WebAcceptor {
	/// Present on `https://`, which also gives the connection a peer certificate to report.
	tls: Option<crate::listener::Tls>,
	/// Whether a WebSocket route exists to use the handle. The capture holds a
	/// duplicated descriptor for the life of the connection, so doing it when
	/// nothing can read it would cost every API, HLS, and health-check connection a
	/// second descriptor for nothing.
	ws: bool,
	rtmp: rtmp::Handoff,
	/// What a `tls://` session runs against.
	state: Arc<WebState>,
}

impl WebAcceptor {
	/// Accepts plain HTTP, which has no handshake of its own to run.
	fn plain(ws: bool, rtmp: rtmp::Handoff, state: Arc<WebState>) -> Self {
		Self {
			tls: None,
			ws,
			rtmp,
			state,
		}
	}

	/// Accepts HTTPS, running the TLS handshake and surfacing a verified peer
	/// certificate as [`MtlsPeer`].
	///
	/// When no client CA is configured the inner verifier is `NoClientAuth` and
	/// `peer_certificates()` always returns None, so the marker never appears.
	fn tls(tls: crate::listener::Tls, ws: bool, rtmp: rtmp::Handoff, state: Arc<WebState>) -> Self {
		Self {
			tls: Some(tls),
			ws,
			rtmp,
			state,
		}
	}

	/// Run a `tls://` connection as a session on its own task, past the idle
	/// deadline that bounds this acceptor.
	fn serve_qmux(&self, stream: Box<tokio_rustls::server::TlsStream<crate::listener::Accepted>>) {
		let Some(acceptor) = self.tls.as_ref().and_then(|tls| tls.qmux.clone()) else {
			return;
		};
		let state = self.state.clone();
		// The admission carries into the session, as a WebSocket upgrade's does.
		let Some(active) = stream
			.get_ref()
			.0
			.admission
			.clone()
			.and_then(|admission| admission.take())
			.or_else(|| state.shutdown.admission.enter())
		else {
			return;
		};
		tokio::spawn(crate::task::boxed(async move {
			let Some(peer) = state
				.shutdown
				.until_deadline(acceptor.accept_peer(*stream, active))
				.await
			else {
				return;
			};
			let peer = match peer {
				Ok(peer) => peer,
				Err(err) => {
					tracing::debug!(%err, "failed to accept tls:// on the HTTPS listener");
					return;
				}
			};
			crate::connection::Connection::peer(peer, state.cluster.clone(), state.auth.clone())
				.with_id(state.cluster.next_connection_id())
				.with_shutdown(state.shutdown.clone())
				.with_sessions(state.sessions.clone())
				.run()
				.await;
		}));
	}
}

impl<S: Send + 'static> Accept<crate::listener::Accepted, S> for WebAcceptor {
	type Stream = crate::listener::Stream;
	type Service = SetConnectionExtensions<S>;
	type Future = BoxFuture<'static, std::io::Result<(Self::Stream, Self::Service)>>;

	fn accept(&self, stream: crate::listener::Accepted, service: S) -> Self::Future {
		let this = self.clone();
		async move {
			let stream = match crate::listener::classify(stream, this.tls.as_ref()).await? {
				crate::listener::Classified::Http(stream) => stream,
				crate::listener::Classified::Rtmp(stream) => {
					this.rtmp.send(stream).await;
					return Err(std::io::Error::other("handed off an RTMP connection"));
				}
				crate::listener::Classified::Qmux(stream) => {
					this.serve_qmux(stream);
					return Err(std::io::Error::other("handed off a tls:// connection"));
				}
				crate::listener::Classified::Acme => {
					return Err(std::io::Error::other("answered an ACME TLS-ALPN-01 challenge"));
				}
			};
			let tls = stream.tls();
			let peer = tls
				.and_then(|tls| tls.peer_certificates())
				.filter(|certs| !certs.is_empty())
				.zip(this.tls.as_ref())
				.map(|(certs, tls)| MtlsPeer(tls.serve.peer(certs.to_vec())));
			let server_name = tls
				.and_then(|tls| tls.server_name())
				.map(|name| ServerName(name.to_owned()));
			let admission = stream.admission();
			if tls.is_some_and(|tls| tls.alpn_protocol() == Some(b"h2")) {
				// Extended CONNECT is not enabled, so h2 cannot become a WebSocket.
				drop(admission.as_ref().and_then(crate::listener::Admission::take));
			}
			// Read the socket now: once hyper's upgrade has wrapped the stream there is
			// no descriptor left to find.
			let socket = this.ws.then(|| socket_stats(stream.tcp())).flatten();
			Ok((
				stream,
				SetConnectionExtensions {
					inner: service,
					peer,
					server_name,
					socket,
					admission,
				},
			))
		}
		.boxed()
	}
}

/// The kernel's view of `stream`, when this platform exposes one.
fn socket_stats(stream: &tokio::net::TcpStream) -> Option<SocketStats> {
	moq_tokio::websocket::SocketStats::new(stream).map(SocketStats)
}

/// Attaches connection facts to each request, handing the first upgrade its admission.
///
/// The mTLS marker, SNI, and captured socket are replayed on every request.
/// Admission is shared between service clones and consumed only once.
#[derive(Clone)]
struct SetConnectionExtensions<S> {
	inner: S,
	peer: Option<MtlsPeer>,
	server_name: Option<ServerName>,
	socket: Option<SocketStats>,
	admission: Option<crate::listener::Admission>,
}

impl<S, B> Service<http::Request<B>> for SetConnectionExtensions<S>
where
	S: Service<http::Request<B>>,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = S::Future;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, mut req: http::Request<B>) -> Self::Future {
		// Taking from the shared slot classifies only the first request, even
		// when hyper cloned the service. Plain HTTP releases at these headers;
		// a later upgrade has no accept guard and enters from its handler.
		if let Some(active) = self.admission.as_ref().and_then(crate::listener::Admission::take) {
			let upgrade = req.version() != http::Version::HTTP_2
				&& req
					.headers()
					.get(http::header::UPGRADE)
					.is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"));
			if upgrade {
				req.extensions_mut().insert(crate::listener::Admission::new(active));
			}
		}

		// Only insert when a cert was presented; handlers extract via
		// `Option<Extension<MtlsPeer>>` so absence is the no-cert case.
		if let Some(peer) = self.peer.clone() {
			req.extensions_mut().insert(peer);
		}
		if let Some(server_name) = self.server_name.clone() {
			req.extensions_mut().insert(server_name);
		}
		if let Some(socket) = self.socket.clone() {
			req.extensions_mut().insert(socket);
		}
		self.inner.call(req)
	}
}

/// HTML landing page served when a plain browser hits the relay directly.
///
/// MoQ clients speak WebTransport or WebSocket, so a GET request from a
/// regular browser isn't something we can service. Rather than exposing an
/// internal error (e.g. the "Request method must be `CONNECT`" rejection
/// from axum's WebSocket extractor), we render a short informational page.
pub(crate) const LANDING_PAGE: &str = "<!doctype html>
<html lang=\"en\">
<head><meta charset=\"utf-8\"><title>moq-relay</title></head>
<body>
<h1>moq-relay</h1>
<p>This is a moq-relay instance, and you're not a MoQ client.</p>
<p>See <a href=\"https://moq.dev\">https://moq.dev</a> for more info.</p>
</body>
</html>
";

pub(crate) fn landing_response() -> Response {
	(StatusCode::NOT_FOUND, Html(LANDING_PAGE)).into_response()
}

/// Axum fallback handler for any unmatched route.
async fn serve_landing() -> Response {
	landing_response()
}

/// Liveness probe. Always returns `200 ok`, even while draining, so a supervisor
/// never restarts a relay that is still serving its sessions. Unauthenticated so
/// probes don't need a JWT. Host overload monitoring belongs in a separate
/// process, not the relay.
async fn serve_health() -> Response {
	(StatusCode::OK, "ok\n").into_response()
}

/// Readiness probe for load balancers, unauthenticated like `/health`.
async fn serve_ready(State(state): State<Arc<WebState>>) -> Response {
	ready_response(state.shutdown.is_draining())
}

/// The `/ready` answer on both the public and internal listeners.
///
/// A draining relay closes the connection too: after a handoff, a prober reusing it
/// would keep reading this process's drain instead of reaching the relay that replaced it.
pub(crate) fn ready_response(draining: bool) -> Response {
	match draining {
		false => (StatusCode::OK, "ok\n").into_response(),
		true => (
			StatusCode::SERVICE_UNAVAILABLE,
			[(http::header::CONNECTION, "close")],
			"draining\n",
		)
			.into_response(),
	}
}

async fn serve_fingerprint(State(state): State<Arc<WebState>>) -> Response {
	// The first certificate in configuration order, deliberately. The endpoint
	// exists so an `http://` client can pin a self-signed development
	// certificate, where there is exactly one. With several configured there is
	// no single answer: clients use `https://` so SNI selects the matching
	// certificate at the handshake.
	match state.certificates.fingerprints().into_iter().next() {
		Some(fingerprint) => fingerprint.into_response(),
		None => (StatusCode::NOT_FOUND, "no certificate\n").into_response(),
	}
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct AuthQuery {
	pub(crate) jwt: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct FetchParams {
	#[serde(flatten)]
	auth: AuthQuery,

	#[serde(default)]
	group: FetchGroup,
}

#[derive(Debug, Default)]
enum FetchGroup {
	// Return the group that starts at the given key, in the track's timescale.
	Num(u64),

	// Return the latest group.
	#[default]
	Latest,
}

impl<'de> serde::Deserialize<'de> for FetchGroup {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let s = String::deserialize(deserializer)?;
		if let Ok(num) = s.parse::<u64>() {
			Ok(FetchGroup::Num(num))
		} else if s == "latest" {
			Ok(FetchGroup::Latest)
		} else {
			Err(serde::de::Error::custom(format!("invalid group value: {s}")))
		}
	}
}

/// Admit a one-shot HTTP read: the auth server sees the path, the raw query, the
/// SNI on HTTPS, the dialed host, the peer, and any certificate. Only a grant that may
/// subscribe counts as a request; the returned origin meters reads under its token.
#[expect(
	clippy::too_many_arguments,
	reason = "one fact per axum extractor the handlers pass through"
)]
async fn admit_http(
	state: &WebState,
	path: String,
	query: AuthQuery,
	uri: &http::Uri,
	headers: &http::HeaderMap,
	server_name: Option<Extension<ServerName>>,
	remote: net::SocketAddr,
	mtls: Option<Extension<MtlsPeer>>,
) -> axum::response::Result<(auth::Lease, moq_net::origin::Consumer)> {
	// The public request API represents a missing or root path as empty; the
	// contract says what was dialed, and a URL always starts with `/`.
	let mut request = state
		.auth
		.request(moq_auth::Transport::Http, format!("/{}", path.trim_start_matches('/')));
	request.query = uri
		.query()
		.map(str::to_owned)
		.or_else(|| query.jwt.map(|jwt| format!("jwt={jwt}")));
	request.server_name = server_name.map(|Extension(ServerName(name))| name);
	request.host = dialed_host(uri, headers);
	request.remote = Some(remote);
	request.tls = mtls.and_then(|Extension(MtlsPeer(identity))| auth::peer(&identity));
	// The listener's timeout bounds admission as it bounds the request headers. An
	// HTTP read has no handshake deadline to inherit, so the bound starts here.
	let admit = state.auth.admit_http(request.clone(), headers);
	let lease = match state.timeout {
		Some(timeout) => kio::clock::timeout(timeout, admit)
			.await
			.unwrap_or_else(|_| Err(auth::Error::Unavailable("the admission timed out".into()))),
		None => admit.await,
	}
	.inspect_err(|err| state.cluster.shared.refusals.record_auth(err, &request))?;
	let token = lease.granted();
	let Some(origin) = state.cluster.subscriber(token) else {
		state
			.cluster
			.shared
			.refusals
			.record(crate::refusals::RefusalKind::Forbidden, &request);
		return Err(StatusCode::UNAUTHORIZED.into());
	};
	let stats = state
		.cluster
		.stats
		.tier(token.tier.clone())
		.request(moq_net::stats::SessionInfo::new(&token.label).with_root(token.root.clone()));
	let origin = origin.consume().with_stats(stats.clone());
	Ok((lease.with_stats(stats), origin))
}

/// The host an HTTP request dialed, without its port: the HTTP/2 `:authority`, else
/// the `Host` header. Lowercased to match the URL-derived transports, whose
/// `Url::host_str` lowercases a domain.
fn dialed_host(uri: &http::Uri, headers: &http::HeaderMap) -> Option<String> {
	let header = || {
		headers
			.get(http::header::HOST)
			.and_then(|host| host.to_str().ok())
			.and_then(|host| host.parse::<http::uri::Authority>().ok())
	};
	let authority = uri.authority().cloned().or_else(header)?;
	let host = authority.host();
	(!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Serve the announced broadcasts for a given prefix.
#[expect(
	clippy::too_many_arguments,
	reason = "one axum extractor per fact the admission needs"
)]
async fn serve_announced(
	path: Option<Path<String>>,
	Query(query): Query<AuthQuery>,
	mtls: Option<Extension<MtlsPeer>>,
	server_name: Option<Extension<ServerName>>,
	ConnectInfo(remote): ConnectInfo<net::SocketAddr>,
	uri: http::Uri,
	headers: http::HeaderMap,
	State(state): State<Arc<WebState>>,
) -> axum::response::Result<String> {
	let prefix = match path {
		Some(Path(prefix)) => prefix,
		None => String::new(),
	};

	let (lease, origin) = admit_http(&state, prefix, query, &uri, &headers, server_name, remote, mtls).await?;
	let mut announced = origin.routes();
	let mut broadcasts = Vec::new();

	while let Some(event) = announced.try_next() {
		if let moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: update,
			..
		} = event
		{
			broadcasts.push(update.prefix);
		}
	}

	lease.close("done", moq_auth::Bytes::default());
	Ok(broadcasts
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
		.join("\n"))
}

/// Serve the given group for a given track
#[expect(
	clippy::too_many_arguments,
	reason = "one axum extractor per fact the admission needs"
)]
async fn serve_fetch(
	Path(path): Path<String>,
	Query(params): Query<FetchParams>,
	mtls: Option<Extension<MtlsPeer>>,
	server_name: Option<Extension<ServerName>>,
	ConnectInfo(remote): ConnectInfo<net::SocketAddr>,
	uri: http::Uri,
	headers: http::HeaderMap,
	State(state): State<Arc<WebState>>,
) -> axum::response::Result<ServeGroup> {
	// The path contains a broadcast/track
	let mut path: Vec<&str> = path.split('/').collect();
	let track = path.pop().unwrap().to_string();

	// We need at least a broadcast and a track.
	if path.is_empty() {
		return Err(StatusCode::BAD_REQUEST.into());
	}

	let (lease, origin) = admit_http(
		&state,
		path.join("/"),
		params.auth,
		&uri,
		&headers,
		server_name,
		remote,
		mtls,
	)
	.await?;
	// The token's root is the canonical (alias-resolved) broadcast path.
	let broadcast = lease.granted().root.to_string();

	tracing::info!(%broadcast, %track, "fetching track");

	let deadline = kio::clock::now().saturating_add(tokio::time::Duration::from_secs(30));

	// The lease outlives this handler: the body streams after it returns, so the
	// response holds the lease and ends it when the last frame is served.
	let result = kio::clock::timeout_at(deadline, async {
		// The origin is scoped to the broadcast. Drain its announcements before
		// treating sync on that same cursor as proof the path is missing.
		let mut following = origin.follow("", None).map_err(|_| StatusCode::NOT_FOUND)?;
		let broadcast = kio::wait(|waiter| match following.poll_available(waiter) {
			Poll::Ready(result) => Poll::Ready(result.ok().flatten()),
			Poll::Pending => following.poll_synced(waiter).map(|()| None),
		})
		.await
		.ok_or(StatusCode::NOT_FOUND)?;
		let start = match params.group {
			FetchGroup::Num(start) => Some(start),
			FetchGroup::Latest => None,
		};
		let result = match async { crate::fetch::fetch_group(&broadcast.track(&track)?, start).await }.await {
			// A cold on-demand path resolves through a peer's claim, whose read this relay
			// refuses once the job it starts announces its own route here. That route is in the
			// table by then, so asking the path once finds the job. Follow only another identity,
			// so a path hands off at most once.
			Err(err) if err.retry() == moq_net::Retry::Reroute => match origin.request("", None).await {
				Ok(next) if next.info().identity != broadcast.info().identity => {
					async { crate::fetch::fetch_group(&next.track(&track)?, start).await }.await
				}
				_ => Err(err),
			},
			result => result,
		};
		let group = match result {
			Ok(group) => group,
			// A miss upstream arrives as the stream reset that refused the FETCH. A group past
			// the track's max age is gone, so it is a miss too.
			Err(moq_net::Error::Stream(
				moq_net::StreamError::NotFound | moq_net::StreamError::Skip | moq_net::StreamError::Old,
			)) => {
				return Err(StatusCode::NOT_FOUND);
			}
			Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
		};

		tracing::info!(%track, group = %group.start, "serving group");

		Ok(group)
	})
	.await;

	match result {
		Ok(Ok(group)) => Ok(ServeGroup {
			group,
			deadline,
			lease: Some(lease),
		}),
		Ok(Err(status)) => {
			lease.close(status.to_string(), moq_auth::Bytes::default());
			Err(status.into())
		}
		Err(_) => {
			lease.close("timeout", moq_auth::Bytes::default());
			Err(StatusCode::GATEWAY_TIMEOUT.into())
		}
	}
}

/// A group streamed as the response body, holding the fetch's lease until the
/// last frame is served so a refusal or expiry mid-transfer cuts it off and the
/// `end` event carries the outcome.
struct ServeGroup {
	group: crate::fetch::Fetched,
	deadline: kio::clock::Instant,
	/// Taken when the body ends, so the reason is reported once.
	lease: Option<auth::Lease>,
}

impl ServeGroup {
	async fn next(&mut self) -> moq_net::Result<Option<Bytes>> {
		let Some(lease) = self.lease.as_mut() else {
			return Ok(None);
		};
		tokio::select! {
			res = kio::clock::timeout_at(self.deadline, self.group.read_frame()) => match res {
				Ok(res) => Ok(res?.map(|frame| frame.payload)),
				Err(_) => Err(moq_net::Error::Timeout),
			},
			why = lease.ended() => {
				tracing::info!(%why, "lease ended, closing fetch");
				Err(crate::auth::error(&why))
			}
		}
	}

	/// End the lease with the body's outcome.
	fn end(&mut self, reason: &str) {
		if let Some(lease) = self.lease.take() {
			lease.close(reason, moq_auth::Bytes::default());
		}
	}
}

impl IntoResponse for ServeGroup {
	fn into_response(self) -> Response {
		// One stream owns the body for its whole life, so the waiters `next`
		// registers with the group and the lease survive between polls.
		let frames = futures::stream::unfold(Some(self), async |serve| {
			let mut serve = serve?;
			match serve.next().await {
				Ok(Some(data)) => Some((Ok(data), Some(serve))),
				Ok(None) => {
					serve.end("done");
					None
				}
				Err(err) => {
					serve.end(&err.to_string());
					Some((Err(err), None))
				}
			}
		});
		(
			[(http::header::CONTENT_TYPE, "application/octet-stream")],
			Body::from_stream(frames),
		)
			.into_response()
	}
}

#[cfg(test)]
mod tests {
	#[cfg(unix)]
	mod caps;
	use super::*;
	use moq_net::frame::Frame;

	/// A listen config with `timeout`, where `None` waits forever.
	fn listen(timeout: Option<std::time::Duration>) -> moq_tokio::listen::Config {
		let mut listen = moq_tokio::listen::Config::default();
		listen.timeout = Some(timeout.into());
		listen
	}

	/// The state an acceptor built outside [`Web::serve`] hands a `tls://` session.
	#[cfg(any(unix, windows))]
	fn acceptor_state() -> Arc<WebState> {
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let cert = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();
		let certificates = moq_tokio::tls::Certificates::from_pem(cert.cert.pem().as_bytes()).unwrap();
		Builder::new(
			crate::auth::Auth::refuse("test"),
			cluster,
			certificates,
			Config::default(),
		)
		.build()
		.state
	}
	use rcgen::CertificateParams;
	use rind_rcgen::KeyPair;
	use tempfile::TempDir;
	use tokio::io::{AsyncRead, AsyncWrite};

	#[tokio::test(start_paused = true)]
	async fn authenticated_http_responses_are_private_and_cannot_be_sniffed() {
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let auth = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		}
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let broadcast = cluster
			.origin
			.route("room", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"video",
				moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		const PAYLOAD: &[u8] = b"<!doctype html><script>alert(1)</script>";
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				PAYLOAD,
			))
			.unwrap();
		group.finish().unwrap();
		let mut refused = Builder::new(
			auth::Auth::refuse("test"),
			cluster.clone(),
			certificates.clone(),
			Config::default(),
		)
		.build()
		.routes();
		for path in ["/fetch/room/video", "/announced/room"] {
			let mut request = http::Request::builder().uri(path).body(Body::empty()).unwrap();
			request
				.extensions_mut()
				.insert(ConnectInfo("127.0.0.1:1234".parse::<net::SocketAddr>().unwrap()));
			let response = refused.call(request).await.unwrap();
			assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
			assert_eq!(response.headers()[http::header::CACHE_CONTROL], "private, no-store");
			assert_eq!(response.headers()[http::header::X_CONTENT_TYPE_OPTIONS], "nosniff");
		}
		let web = Builder::new(auth, cluster, certificates, Config::default()).build();
		let mut routes = web.routes();
		for (path, expected, content_type) in [
			(
				"/fetch/room/video?group=0",
				StatusCode::OK,
				Some("application/octet-stream"),
			),
			("/fetch/room/video?group=1", StatusCode::NOT_FOUND, None),
			("/fetch/room/video?group=invalid", StatusCode::BAD_REQUEST, None),
			("/announced/room", StatusCode::OK, Some("text/plain; charset=utf-8")),
			("/announced", StatusCode::OK, Some("text/plain; charset=utf-8")),
		] {
			let mut request = http::Request::builder().uri(path).body(Body::empty()).unwrap();
			request
				.extensions_mut()
				.insert(ConnectInfo("127.0.0.1:1234".parse::<net::SocketAddr>().unwrap()));
			let response = routes.call(request).await.unwrap();
			assert_eq!(response.status(), expected, "{path}");
			assert_eq!(
				response.headers().get(http::header::CACHE_CONTROL).unwrap(),
				"private, no-store",
				"{path}"
			);
			assert_eq!(
				response.headers().get(http::header::X_CONTENT_TYPE_OPTIONS).unwrap(),
				"nosniff",
				"{path}"
			);
			if let Some(content_type) = content_type {
				assert_eq!(
					response.headers().get(http::header::CONTENT_TYPE).unwrap(),
					content_type,
					"{path}"
				);
			}
			if path == "/fetch/room/video?group=0" {
				assert_eq!(
					axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
					PAYLOAD
				);
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn http_refusals_count_at_both_endpoints() {
		use crate::refusals::RefusalKind;
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		for fetch in [false, true] {
			for publish_only in [false, true] {
				let auth = if publish_only {
					crate::auth::Config {
						public_publish: vec![moq_auth::Prefix::all()],
						..Default::default()
					}
					.init("test", &moq_tokio::tls::Connect::default(), false)
					.unwrap()
				} else {
					auth::Auth::refuse("test")
				};
				let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
				let web = Builder::new(auth, cluster, certificates.clone(), Config::default()).build();
				let state = web.state;
				let remote = ConnectInfo("127.0.0.1:1234".parse().unwrap());
				let status = if fetch {
					serve_fetch(
						Path("room/video".to_owned()),
						Query(FetchParams {
							auth: AuthQuery { jwt: None },
							group: FetchGroup::Latest,
						}),
						None,
						None,
						remote,
						"/fetch/room/video".parse().unwrap(),
						http::HeaderMap::new(),
						State(state.clone()),
					)
					.await
					.map(|_| ())
					.into_response()
					.status()
				} else {
					serve_announced(
						Some(Path("room".to_owned())),
						Query(AuthQuery { jwt: None }),
						None,
						None,
						remote,
						"/announced/room".parse().unwrap(),
						http::HeaderMap::new(),
						State(state.clone()),
					)
					.await
					.map(|_| ())
					.into_response()
					.status()
				};
				assert_eq!(status, StatusCode::UNAUTHORIZED);
				let reason = if publish_only {
					RefusalKind::Forbidden
				} else {
					RefusalKind::Refused
				};
				assert_eq!(
					state.cluster.shared.refusals.count(reason),
					1,
					"fetch={fetch}, publish_only={publish_only}"
				);
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn http_refusals_keep_the_deciders_root_and_tier() {
		use moq_net::stats::{Registry, Report};
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let (auth, mut admissions) = auth::Auth::embedded("test");
		let decider = tokio::spawn(crate::task::boxed(async move {
			for _ in 0..2 {
				let mut refusal = moq_auth::Refusal::default();
				refusal.reason = moq_auth::refusal::Reason::Expired;
				refusal.root = Some("tenant".into());
				refusal.tier = Some("edge".into());
				admissions.next().await.unwrap().refuse(auth::Error::Refused(refusal));
			}
		}));
		let registry = Registry::new(Default::default());
		let mut cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		cluster.shared_mut().refusals = crate::refusals::Refusals::new(&registry);
		let state = Builder::new(auth, cluster, certificates, Config::default())
			.build()
			.state;
		let fetched = serve_fetch(
			Path("room/video".to_owned()),
			Query(FetchParams {
				auth: AuthQuery { jwt: None },
				group: FetchGroup::Latest,
			}),
			None,
			None,
			ConnectInfo("127.0.0.1:1234".parse().unwrap()),
			"/fetch/room/video".parse().unwrap(),
			http::HeaderMap::new(),
			State(state.clone()),
		)
		.await;
		assert!(fetched.is_err(), "fetch was admitted");
		let announced = serve_announced(
			Some(Path("room".to_owned())),
			Query(AuthQuery { jwt: None }),
			None,
			None,
			ConnectInfo("127.0.0.1:1234".parse().unwrap()),
			"/announced/room".parse().unwrap(),
			http::HeaderMap::new(),
			State(state.clone()),
		)
		.await;
		assert!(announced.is_err(), "announced was admitted");
		decider.await.unwrap();

		let mut report = Report::default();
		registry.report(&mut report, moq_net::clock::Instant::now());
		let [entry] = report.sessions.as_slice() else {
			panic!("expected one attributed entry: {:?}", report.sessions);
		};
		assert_eq!(entry.label.as_str(), "tenant");
		assert_eq!(entry.tier.as_str(), "edge");
		assert_eq!(entry.presence.sessions_refused.expired, 2);
	}

	#[tokio::test(start_paused = true)]
	async fn http_fetch_meters_bytes_without_session_presence() {
		use moq_net::stats::{Registry, Report, Tier};
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let (auth, mut admissions) = auth::Auth::embedded("test");
		let decider = tokio::spawn(crate::task::boxed(async move {
			let mut leases = Vec::new();
			for _ in 0..6 {
				let admission = admissions.next().await.unwrap();
				assert_eq!(admission.request.transport, moq_auth::Transport::Http);
				let mut grant = moq_auth::Grant::new(moq_auth::Prefixes::new(), moq_auth::Prefix::all());
				grant.tier = Some(
					admission
						.request
						.query
						.as_deref()
						.unwrap()
						.strip_prefix("tier=")
						.unwrap()
						.to_owned(),
				);
				let (producer, consumer) = moq_auth::lease::Producer::new(grant);
				leases.push(producer);
				admission.grant(consumer);
			}
			leases
		}));
		let mut cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		cluster.stats = Registry::new(Default::default());
		let broadcast = cluster
			.origin
			.route("room", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"video",
				moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				b"hello".as_ref(),
			))
			.unwrap();
		group.finish().unwrap();
		let state = Builder::new(auth, cluster, certificates, Config::default())
			.build()
			.state;
		for tier in ["first", "second"] {
			for selector in [FetchGroup::Num(0), FetchGroup::Latest] {
				let mut served = serve_fetch(
					Path("room/video".into()),
					Query(FetchParams {
						auth: AuthQuery { jwt: None },
						group: selector,
					}),
					None,
					None,
					ConnectInfo("127.0.0.1:1234".parse().unwrap()),
					format!("/fetch/room/video?tier={tier}").parse().unwrap(),
					http::HeaderMap::new(),
					State(state.clone()),
				)
				.await
				.unwrap();
				assert_eq!(served.next().await.unwrap().unwrap(), "hello");
				assert!(served.next().await.unwrap().is_none());
				served.end("done");
			}
			let before = state.cluster.stats.snapshot();
			serve_announced(
				Some(Path("room".into())),
				Query(AuthQuery { jwt: None }),
				None,
				None,
				ConnectInfo("127.0.0.1:1234".parse().unwrap()),
				format!("/announced/room?tier={tier}").parse().unwrap(),
				http::HeaderMap::new(),
				State(state.clone()),
			)
			.await
			.unwrap();
			assert_eq!(
				before
					.traffic()
					.iter()
					.map(|(_, _, traffic)| traffic.bytes)
					.sum::<u64>(),
				state
					.cluster
					.stats
					.snapshot()
					.traffic()
					.iter()
					.map(|(_, _, traffic)| traffic.bytes)
					.sum::<u64>(),
				"announced serves no media"
			);
		}
		let _leases = decider.await.unwrap();
		let mut report = Report::default();
		state.cluster.stats.report(&mut report, moq_net::clock::Instant::now());
		assert_eq!(report.traffic.len(), 2);
		assert_eq!(report.sessions.len(), 2);
		for label in ["first", "second"] {
			let tier = Tier::new(moq_net::Path::from_static(label));
			let traffic = report.traffic.iter().find(|entry| entry.tier == tier).unwrap();
			assert_eq!(traffic.path.as_str(), "room");
			assert_eq!(
				traffic.publisher.bytes, 10,
				"numbered and latest payload on the token's tier"
			);
			assert_eq!(traffic.subscriber.bytes, 0);
			let presence = report.sessions.iter().find(|entry| entry.tier == tier).unwrap();
			assert_eq!(
				presence.label.as_str(),
				"",
				"an unlabeled request counts under the empty label"
			);
			assert_eq!(presence.presence.requests, 3);
			assert_eq!(
				(presence.presence.sessions_started, presence.presence.sessions_ended),
				(0, 0)
			);
		}
	}

	fn fetch_state() -> Arc<WebState> {
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let auth = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		}
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		Builder::new(auth, cluster, certificates, Config::default())
			.build()
			.state
	}

	async fn fetch_room(state: Arc<WebState>) -> Response {
		serve_fetch(
			Path("room/video".into()),
			Query(FetchParams {
				auth: AuthQuery { jwt: None },
				group: FetchGroup::Latest,
			}),
			None,
			None,
			ConnectInfo("127.0.0.1:1234".parse().unwrap()),
			"/fetch/room/video".parse().unwrap(),
			http::HeaderMap::new(),
			State(state),
		)
		.await
		.into_response()
	}

	#[tokio::test(start_paused = true)]
	async fn http_fetch_synced_miss_is_immediate() {
		let state = fetch_state();
		let now = kio::clock::now();
		assert_eq!(fetch_room(state).await.status(), StatusCode::NOT_FOUND);
		assert_eq!(kio::clock::now(), now);
	}

	#[tokio::test(start_paused = true)]
	async fn http_fetch_waits_for_sync_before_ranking_announced_routes() {
		let state = fetch_state();
		let upstream = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let (client, server) = link(upstream.origin.consume(), state.cluster.origin.clone()).await;
		let mut pending = std::pin::pin!(fetch_room(state.clone()));
		assert!(futures::poll!(&mut pending).is_pending());

		let route = state.cluster.origin.route("room", Default::default()).unwrap();
		let track = route
			.broadcast()
			.create_track("video", moq_net::track::Info::default())
			.unwrap();
		track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(0), b"hello".as_ref()))
			.unwrap()
			.finish()
			.unwrap();
		// The delayed peer could still announce a cheaper route for either request.
		let mut fresh = std::pin::pin!(fetch_room(state.clone()));
		assert!(futures::poll!(&mut pending).is_pending());
		assert!(futures::poll!(&mut fresh).is_pending());

		let mut routes = state.cluster.origin.consume().routes();
		assert!(routes.try_next().is_some());
		kio::wait(|waiter| routes.poll_synced(waiter)).await;
		let now = kio::clock::now();
		for response in [pending.await, fresh.await] {
			assert_eq!(response.status(), StatusCode::OK);
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			assert_eq!(&body[..], b"hello");
		}
		assert_eq!(kio::clock::now(), now);
		client.abort();
		server.abort();
	}

	#[tokio::test(start_paused = true)]
	async fn http_fetch_missing_waits_for_upstream_sync() {
		let state = fetch_state();
		let upstream = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let (client, server) = link(upstream.origin.consume(), state.cluster.origin.clone()).await;
		let mut fetch = std::pin::pin!(fetch_room(state.clone()));
		assert!(futures::poll!(&mut fetch).is_pending());
		let routes = state.cluster.origin.consume().routes();
		kio::wait(|waiter| routes.poll_synced(waiter)).await;
		let now = kio::clock::now();
		assert_eq!(fetch.await.status(), StatusCode::NOT_FOUND);
		assert_eq!(kio::clock::now(), now);
		client.abort();
		server.abort();
	}

	/// A group the track's max age has dropped is gone, which is a 404 rather than a 500.
	#[tokio::test(start_paused = true)]
	async fn http_fetch_of_an_expired_group_is_not_found() {
		let state = fetch_state();
		let broadcast = state
			.cluster
			.origin
			.route("room", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track(
				"video",
				moq_net::track::Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(std::time::Duration::from_millis(500)),
			)
			.unwrap();
		// Group 0 can only present until group 1 starts at 1s, a full second behind the 2s
		// edge: past the 500ms max age, so it is no longer served.
		for millis in [0, 1000, 2000] {
			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(millis).unwrap(),
					b"frame".as_ref(),
				))
				.unwrap();
			group.finish().unwrap();
		}
		let status = serve_fetch(
			Path("room/video".into()),
			Query(FetchParams {
				auth: AuthQuery { jwt: None },
				group: FetchGroup::Num(0),
			}),
			None,
			None,
			ConnectInfo("127.0.0.1:1234".parse().unwrap()),
			"/fetch/room/video?group=0".parse().unwrap(),
			http::HeaderMap::new(),
			State(state),
		)
		.await
		.map(|_| ())
		.into_response()
		.status();
		assert_eq!(status, StatusCode::NOT_FOUND);
	}

	/// A cold HTTP `/fetch` through a peer's claim follows onto the job the claim starts instead
	/// of failing `Unroutable` as 500, waking the worker once per path, and reports a missing
	/// track on the job as 404 without retrying again.
	#[tokio::test(start_paused = true)]
	async fn http_fetch_follows_a_cold_claim_onto_its_job() {
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let auth = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		}
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();

		// A remote worker publishing a prefix claim.
		let (worker_origin, worker_driver) = moq_net::origin::Producer::new(Default::default());
		let worker_origin_task = tokio::spawn(crate::task::boxed(moq_net::clock::run(worker_driver)));
		let claim = worker_origin.claim("job", Default::default()).unwrap();
		let answered = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let answered_worker = answered.clone();
		let worker = tokio::spawn(crate::task::boxed(async move {
			let mut held = Vec::new();
			while let Some(request) = claim.requested().await {
				let path = request.path().to_string();
				answered_worker.lock().unwrap().push(path.clone());
				let route = request.route(Default::default()).unwrap();
				let track = if path != "job/p3" {
					let track = route
						.broadcast()
						.create_track("live", moq_net::track::Info::default())
						.unwrap();
					let group = track
						.append_group(Frame::new(moq_net::Timestamp::unscaled(0), b"hello".as_ref()))
						.unwrap();
					group.finish().unwrap();
					Some(track)
				} else {
					None
				};
				route.announce().unwrap();
				held.push((route, track));
			}
			held
		}));

		// The worker reaches the relay through another relay. A reset skips each link's
		// latency, so a refusal of the claim's read sent before the job's route would beat it
		// here, and the single ask on `Reroute` would find the claim again.
		let mid = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let first = link(worker_origin.consume(), mid.origin.clone()).await;
		// Each relay answers discovery from its own table. The middle relay must
		// know the claim before it answers the fetch relay's initial request.
		let mut claims = mid.origin.consume().routes();
		assert_eq!(claims.next().await.unwrap().announce.prefix.as_str(), "job");
		let links = [first, link(mid.origin.consume(), cluster.origin.clone()).await];

		let state = Builder::new(auth, cluster, certificates, Config::default())
			.build()
			.state;

		// Cold fetch of a served job succeeds on the first try (both Latest and explicit group).
		for (path, group, uri) in [
			("job/p1/live", FetchGroup::Latest, "/fetch/job/p1/live"),
			("job/p2/live", FetchGroup::Num(0), "/fetch/job/p2/live?group=0"),
		] {
			let response = serve_fetch(
				Path(path.into()),
				Query(FetchParams {
					auth: AuthQuery { jwt: None },
					group,
				}),
				None,
				None,
				ConnectInfo("127.0.0.1:1234".parse().unwrap()),
				uri.parse().unwrap(),
				http::HeaderMap::new(),
				State(state.clone()),
			)
			.await
			.expect("cold fetch follows the claim onto its job")
			.into_response();
			assert_eq!(response.status(), StatusCode::OK);
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			assert_eq!(&body[..], b"hello");
		}

		// Cold fetch of a missing track on the job reports 404 instead of 500 or retrying again.
		let status = serve_fetch(
			Path("job/p3/missing".into()),
			Query(FetchParams {
				auth: AuthQuery { jwt: None },
				group: FetchGroup::Latest,
			}),
			None,
			None,
			ConnectInfo("127.0.0.1:1234".parse().unwrap()),
			"/fetch/job/p3/missing".parse().unwrap(),
			http::HeaderMap::new(),
			State(state),
		)
		.await
		.map(|_| ())
		.into_response()
		.status();
		assert_eq!(status, StatusCode::NOT_FOUND);
		assert_eq!(
			*answered.lock().unwrap(),
			vec!["job/p1", "job/p2", "job/p3"],
			"each cold path wakes the worker once"
		);

		worker.abort();
		worker_origin_task.abort();
		for (publisher, subscriber) in links {
			publisher.abort();
			subscriber.abort();
		}
	}

	/// Link `publisher` to `subscriber` over an in-memory lite session with latency, returning
	/// the tasks driving each side.
	async fn link(
		publisher: moq_net::origin::Consumer,
		subscriber: moq_net::origin::Producer,
	) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
		let version: moq_net::Version = moq_net::ALPNS[0].parse().unwrap();
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		config.latency = std::time::Duration::from_millis(50);
		let (client_link, server_link) = moq_net::transport::memory::pair(config);
		// Return only once the subscriber is attached and can hold discovery open.
		let client = tokio::spawn(crate::task::boxed(async move {
			let (_session, driver) = moq_net::Client::new()
				.with_versions(version.into())
				.with_publisher(publisher)
				.connect(moq_net::clock::Instant::now(), client_link)
				.await
				.unwrap();
			let _ = moq_net::clock::run(driver).await;
		}));
		let (session, driver) = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(subscriber)
			.accept(moq_net::clock::Instant::now(), server_link)
			.await
			.unwrap();
		let server = tokio::spawn(crate::task::boxed(async move {
			let _session = session;
			let _ = moq_net::clock::run(driver).await;
		}));
		(client, server)
	}

	#[tokio::test(start_paused = true)]
	async fn http_refused_subscribe_counts_no_request() {
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(cert).unwrap()).unwrap();
		let (auth, mut admissions) = auth::Auth::embedded("test");
		let decider = tokio::spawn(crate::task::boxed(async move {
			let mut leases = Vec::new();
			for _ in 0..2 {
				let admission = admissions.next().await.unwrap();
				// Publish-only: admitted by auth, but forbidden from reading.
				let grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefixes::new());
				let (producer, consumer) = moq_auth::lease::Producer::new(grant);
				leases.push(producer);
				admission.grant(consumer);
			}
			leases
		}));
		let mut cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		cluster.stats = moq_net::stats::Registry::new(Default::default());
		let state = Builder::new(auth, cluster, certificates, Config::default())
			.build()
			.state;
		let peer = || ConnectInfo("127.0.0.1:1234".parse().unwrap());
		let fetched = serve_fetch(
			Path("room/video".into()),
			Query(FetchParams {
				auth: AuthQuery { jwt: None },
				group: FetchGroup::Latest,
			}),
			None,
			None,
			peer(),
			"/fetch/room/video".parse().unwrap(),
			http::HeaderMap::new(),
			State(state.clone()),
		)
		.await;
		assert!(fetched.is_err());
		let announced = serve_announced(
			Some(Path("room".into())),
			Query(AuthQuery { jwt: None }),
			None,
			None,
			peer(),
			"/announced/room".parse().unwrap(),
			http::HeaderMap::new(),
			State(state.clone()),
		)
		.await;
		assert!(announced.is_err());
		let _leases = decider.await.unwrap();
		let requests: u64 = state
			.cluster
			.stats
			.snapshot()
			.sessions()
			.iter()
			.map(|(_, presence)| presence.requests)
			.sum();
		assert_eq!(requests, 0, "a refused read is not an admitted request");
	}

	fn make_certs(dir: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
		make_named_certs(dir, "server", "localhost")
	}

	/// Generate a CA + server cert/key on disk and return the temp paths.
	/// Modeled after `auth.rs::mtls_fixture`.
	fn make_named_certs(dir: &TempDir, name: &str, hostname: &str) -> (PathBuf, PathBuf, PathBuf) {
		moq_tokio::crypto::install_default();

		let ca_kp = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut ca_params = CertificateParams::new(vec![])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.unwrap();
		ca_params.distinguished_name.push(rcgen::DnType::CommonName, "Test CA");
		ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
		let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
		let ca_issuer = rcgen::Issuer::from_params(&ca_params, &ca_kp);

		let server_kp = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut server_params = CertificateParams::new(vec![hostname.to_string()])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.unwrap();
		server_params
			.distinguished_name
			.push(rcgen::DnType::CommonName, format!("test-{name}"));
		let server_cert = server_params.signed_by(&server_kp, &ca_issuer).unwrap();

		let ca_path = dir.path().join(format!("{name}.ca.pem"));
		let cert_path = dir.path().join(format!("{name}.cert.pem"));
		let key_path = dir.path().join(format!("{name}.key.pem"));
		std::fs::write(&ca_path, ca_cert.pem()).unwrap();
		std::fs::write(&cert_path, server_cert.pem()).unwrap();
		std::fs::write(
			&key_path,
			pem::encode(&pem::Pem::new("PRIVATE KEY", server_kp.serialized_der())),
		)
		.unwrap();

		(ca_path, cert_path, key_path)
	}

	/// Every accepted shape (client-auth roots, none, several cert pairs) advertises
	/// h2 and http/1.1, or reqwest's h2 attempt would silently downgrade or fail.
	#[tokio::test]
	async fn build_https_config_advertises_h2() {
		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let (_, cert_a, key_a) = make_named_certs(&dir, "cdn", "cdn.moq.dev");
		let (_, cert_b, key_b) = make_named_certs(&dir, "pro", "moq.pro");
		for (certs, keys, roots) in [
			(vec![cert.clone()], vec![key.clone()], vec![ca]),
			(vec![cert], vec![key], vec![]),
			(vec![cert_a, cert_b], vec![key_a, key_b], vec![]),
		] {
			let https = Https {
				cert: certs,
				key: keys,
				root: roots,
				..Default::default()
			};
			let (_, config) = build_https_config(&https).expect("build_https_config");
			assert_eq!(config.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
		}
	}

	/// A resolver next to certificate files answers the names it manages, and the
	/// files answer the rest; a resolver alone serves too.
	#[tokio::test]
	async fn https_resolver_serves_next_to_files() {
		use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
		/// Serves its certificate to the one name it manages.
		#[derive(Debug)]
		struct Managed(Arc<rustls::sign::CertifiedKey>);
		impl rustls::server::ResolvesServerCert for Managed {
			fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
				(hello.server_name() == Some("moq.pro")).then(|| self.0.clone())
			}
		}

		let dir = TempDir::new().unwrap();
		let (file_ca, cert, key) = make_certs(&dir);
		let (managed_ca, managed_cert, managed_key) = make_named_certs(&dir, "pro", "moq.pro");
		let leaf = |path: &PathBuf| CertificateDer::pem_file_iter(path).unwrap().next().unwrap().unwrap();
		let chain = CertificateDer::pem_file_iter(&managed_cert)
			.unwrap()
			.collect::<Result<Vec<_>, _>>()
			.unwrap();
		let managed_key = PrivateKeyDer::from_pem_file(&managed_key).unwrap();
		let managed = rustls::sign::CertifiedKey::from_der(chain, managed_key, &moq_tokio::crypto::provider()).unwrap();
		let resolver: Arc<dyn rustls::server::ResolvesServerCert> = Arc::new(Managed(Arc::new(managed)));

		let mut roots = rustls::RootCertStore::empty();
		for ca in [&file_ca, &managed_ca] {
			for cert in CertificateDer::pem_slice_iter(&std::fs::read(ca).unwrap()) {
				roots.add(cert.unwrap()).unwrap();
			}
		}
		let client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
		let served = async |config: Arc<rustls::ServerConfig>, name: &'static str| {
			let (client, server) = tokio::io::duplex(16 * 1024);
			let acceptor = tokio_rustls::TlsAcceptor::from(config);
			let (client, server) = tokio::join!(
				connector.connect(name.try_into().unwrap(), client),
				acceptor.accept(server)
			);
			server.unwrap();
			client.unwrap().get_ref().1.peer_certificates().unwrap()[0].clone()
		};

		let both = Https {
			cert: vec![cert.clone()],
			key: vec![key],
			resolver: Some(resolver.clone()),
			..Default::default()
		};
		let (serve, config) = build_https_config(&both).unwrap();
		assert_eq!(
			serve.certificates().fingerprints().len(),
			1,
			"only the file has a fingerprint"
		);
		assert_eq!(served(config.clone(), "moq.pro").await, leaf(&managed_cert));
		assert_eq!(served(config, "localhost").await, leaf(&cert));

		let alone = Https {
			resolver: Some(resolver),
			..Default::default()
		};
		let (serve, config) = build_https_config(&alone).unwrap();
		assert!(serve.certificates().fingerprints().is_empty());
		assert_eq!(served(config, "moq.pro").await, leaf(&managed_cert));
	}

	/// The TLS-ALPN-01 challenge completes on the resolver's certificate and closes,
	/// HTTP on the same listener still reaches the server, and a client holding an
	/// HTTPS session cannot resume it into the challenge.
	#[tokio::test]
	async fn acme_tls_alpn01_answers_the_challenge_only() {
		kio::clock::host_time(); // real TLS sockets
		use axum_server::AddrListener;
		use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
		use tokio::io::AsyncReadExt;
		/// Counts the handshakes it answers.
		#[derive(Debug)]
		struct Counting(Arc<rustls::sign::CertifiedKey>, std::sync::atomic::AtomicUsize);
		impl rustls::server::ResolvesServerCert for Counting {
			fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
				self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				Some(self.0.clone())
			}
		}

		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let chain = CertificateDer::pem_file_iter(&cert)
			.unwrap()
			.collect::<Result<Vec<_>, _>>()
			.unwrap();
		let key = PrivateKeyDer::from_pem_file(&key).unwrap();
		let certified = rustls::sign::CertifiedKey::from_der(chain, key, &moq_tokio::crypto::provider()).unwrap();
		let resolver = Arc::new(Counting(Arc::new(certified), Default::default()));
		let https = Https {
			resolver: Some(resolver.clone()),
			acme_tls_alpn01: true,
			..Default::default()
		};
		let tls = build_https_tls(&https).unwrap();
		assert_eq!(
			tls.http.get_inner().alpn_protocols,
			vec![b"h2".to_vec(), b"http/1.1".to_vec()],
			"HTTP never offers the challenge ALPN"
		);

		let mut roots = rustls::RootCertStore::empty();
		for cert in CertificateDer::pem_slice_iter(&std::fs::read(ca).unwrap()) {
			roots.add(cert.unwrap()).unwrap();
		}
		// Both clients share one session store, as a browser-like client would.
		let base = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		let client = |alpn: &[u8]| {
			let mut config = base.clone();
			config.alpn_protocols = vec![alpn.to_vec()];
			tokio_rustls::TlsConnector::from(Arc::new(config))
		};
		let bound = moq_tokio::bind::tcp("127.0.0.1:0".parse().unwrap()).unwrap();
		let addr = bound.local_addr().unwrap();
		let listener = crate::listener::Listener::new(bound, moq_tokio::accept::Health::new("https"), None).unwrap();
		let connect = async |alpn: &'static [u8]| {
			let ((accepted, _), connected) =
				tokio::try_join!(listener.accept_stream(), tokio::net::TcpStream::connect(addr)).unwrap();
			let (classified, client) = tokio::join!(
				crate::listener::classify(accepted, Some(&tls)),
				client(alpn).connect("localhost".try_into().unwrap(), connected)
			);
			let mut client = client.expect("the handshake completes on the resolver's certificate");
			assert_eq!(client.get_ref().1.alpn_protocol(), Some(alpn));
			let kind = client.get_ref().1.handshake_kind();
			let acme = match classified.unwrap() {
				crate::listener::Classified::Acme => true,
				crate::listener::Classified::Http(stream) => {
					drop(stream);
					false
				}
				_ => panic!("neither the challenge nor HTTP"),
			};
			// Reading to the close takes in any session tickets the server sent.
			let _ = client.read_to_end(&mut Vec::new()).await;
			(acme, kind)
		};

		let full = Some(rustls::HandshakeKind::Full);
		assert_eq!(connect(b"http/1.1").await, (false, full));
		assert_eq!(
			connect(b"http/1.1").await,
			(false, Some(rustls::HandshakeKind::Resumed)),
			"HTTP resumes, so the next check means something"
		);
		let answered = resolver.1.load(std::sync::atomic::Ordering::Relaxed);
		assert_eq!(connect(b"acme-tls/1").await, (true, full));
		assert_eq!(
			resolver.1.load(std::sync::atomic::Ordering::Relaxed),
			answered + 1,
			"the challenge asked the resolver"
		);
	}

	/// The challenge needs a resolver to serve its validation certificate.
	#[tokio::test]
	async fn acme_tls_alpn01_needs_a_resolver() {
		let dir = TempDir::new().unwrap();
		let (_, cert, key) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let config = Config {
			https: Https {
				listen: Some("127.0.0.1:0".parse().unwrap()),
				cert: vec![cert],
				key: vec![key],
				acme_tls_alpn01: true,
				..Default::default()
			},
			..Default::default()
		};
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let web = Builder::new(crate::auth::Auth::refuse("test"), cluster, certificates, config).build();
		let err = web.bind().err().expect("refused").to_string();
		assert!(err.contains("needs web::Https::resolver"), "{err}");
	}

	/// A missing or empty root file, no cert pair, or unpaired lists are hard errors,
	/// never a silently disabled verifier.
	#[tokio::test]
	async fn build_https_config_rejects() {
		let dir = TempDir::new().unwrap();
		let (_, cert, key) = make_certs(&dir);
		let empty = dir.path().join("empty.pem");
		std::fs::write(&empty, "# no certs here\n").unwrap();
		let missing = dir.path().join("does-not-exist.pem");
		for (name, certs, keys, roots) in [
			("missing root", vec![cert.clone()], vec![key.clone()], vec![missing]),
			("empty root", vec![cert.clone()], vec![key], vec![empty]),
			("no cert pair", vec![], vec![], vec![]),
			("unpaired", vec![cert], vec![], vec![]),
		] {
			let https = Https {
				cert: certs,
				key: keys,
				root: roots,
				..Default::default()
			};
			assert!(build_https_config(&https).is_err(), "{name}");
		}
		let error = build_https_config(&Https::default()).unwrap_err().to_string();
		assert!(error.contains("web.https.cert must include"), "{error}");
	}

	/// With no WebSocket route to read them, the capture is skipped.
	///
	/// The handle holds a duplicated descriptor for the life of the connection, so
	/// capturing it for every API, HLS, and health-check connection would halve the
	/// descriptors a relay can spend on connections, for nothing.
	#[cfg(unix)]
	#[tokio::test]
	async fn web_acceptor_skips_capture_without_websockets() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let connecting = tokio::spawn(crate::task::boxed(async move {
			tokio::net::TcpStream::connect(addr).await.unwrap()
		}));
		let (accepted, _) = listener.accept().await.unwrap();
		let mut client = connecting.await.unwrap();
		tokio::io::AsyncWriteExt::write_all(&mut client, b"GET").await.unwrap();

		let acceptor = WebAcceptor::plain(false, rtmp::Handoff::default(), acceptor_state());
		let accepted = crate::listener::Accepted::new(accepted);
		let (stream, service) = Accept::<_, ()>::accept(&acceptor, accepted, ()).await.unwrap();

		assert!(
			service.socket.is_none(),
			"no WebSocket route can use the handle, so it must not hold a descriptor"
		);

		drop(stream);
	}

	/// Reports whether the connection's socket reached the request.
	#[cfg(unix)]
	async fn report_socket(socket: Option<Extension<SocketStats>>) -> &'static str {
		match socket {
			Some(_) => "captured",
			None => "missing",
		}
	}

	/// `GET /socket` over `io`, returning the body the handler produced.
	///
	/// Hand-rolled rather than reached through an HTTP client so the same request
	/// works over TLS and plain TCP. `Connection: close` is what ends the read.
	#[cfg(unix)]
	async fn get_socket<S: AsyncRead + AsyncWrite + Unpin>(mut io: S) -> String {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		io.write_all(b"GET /socket HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();

		let mut response = String::new();
		// An unclean TLS shutdown is an error even after a complete response, so the
		// body decides whether the exchange worked, not the read.
		let _ = io.read_to_string(&mut response).await;
		response
			.split_once("\r\n\r\n")
			.unwrap_or_else(|| panic!("no HTTP response body in {response:?}"))
			.1
			.to_string()
	}

	/// A TLS client trusting only `ca`, so the handshake also proves the relay
	/// served the certificate it was configured with.
	#[cfg(unix)]
	fn tls_connector(ca: &std::path::Path) -> tokio_rustls::TlsConnector {
		use rustls::pki_types::{CertificateDer, pem::PemObject};

		let pem = std::fs::read(ca).unwrap();
		let mut roots = rustls::RootCertStore::empty();
		for cert in CertificateDer::pem_slice_iter(&pem) {
			roots.add(cert.unwrap()).unwrap();
		}

		let mut config = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		// The listener advertises h2 first, and this speaks HTTP/1.1 by hand.
		config.alpn_protocols = vec![b"http/1.1".to_vec()];

		tokio_rustls::TlsConnector::from(Arc::new(config))
	}

	/// [`Web::serve`] must install the capturing acceptor on every listener it opens.
	///
	/// A listener that skips it hands qmux a session with no descriptor, which stays on the
	/// fallback jitter buffer while the other listener still looks correct, so both
	/// run here and each is asked whether the capture reached the request.
	#[cfg(unix)]
	#[tokio::test]
	async fn serve_captures_the_socket_on_every_listener() {
		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.https.listen = Some("127.0.0.1:0".parse().unwrap());
		config.https.cert = vec![cert.clone()];
		config.https.key = vec![key];

		// The probed route is the test's own, so auth never runs; it just has to be
		// configured with something for `Web` to build.
		let auth_config = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		};
		let auth = auth_config
			.init("test", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();

		let web = Builder::new(auth, cluster, certificates, config)
			.build()
			.bind()
			.unwrap();
		let Addrs {
			http: Some(http),
			https: Some(https),
		} = web.addrs()
		else {
			panic!("both listeners are configured");
		};
		let serving = tokio::spawn(crate::task::boxed(
			web.serve(Router::new().route("/socket", get(report_socket))),
		));

		assert_eq!(
			get_socket(tokio::net::TcpStream::connect(http).await.unwrap()).await,
			"captured",
			"the HTTP listener must install the capturing acceptor"
		);

		let tcp = tokio::net::TcpStream::connect(https).await.unwrap();
		let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
		let tls = tls_connector(&ca).connect(name, tcp).await.expect("TLS handshake");
		assert_eq!(
			get_socket(tls).await,
			"captured",
			"the HTTPS listener must install the capturing acceptor"
		);

		serving.abort();
	}

	/// `server_name` is the SNI that selected the certificate, on an HTTP read and a
	/// WebSocket alike, never the `Host` the client wrote; plain HTTP has no SNI, so it
	/// reports none rather than the header. `host` carries the header on both, lowercased and
	/// without its port. Real sockets, so this runs on the wall clock.
	#[cfg(unix)]
	#[tokio::test]
	async fn server_name_is_the_sni_never_the_host() {
		kio::clock::host_time();
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
		impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Stream for T {}

		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.https.listen = Some("127.0.0.1:0".parse().unwrap());
		config.https.cert = vec![cert.clone()];
		config.https.key = vec![key];
		config.ws = true;
		let (auth, mut admissions) = crate::auth::Auth::embedded("test");
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.build()
			.bind()
			.unwrap();
		let Addrs {
			http: Some(http),
			https: Some(https),
		} = web.addrs()
		else {
			panic!("both listeners are configured");
		};
		let routes = web.routes();
		let serving = tokio::spawn(crate::task::boxed(web.serve(routes)));

		let connect = async |tls: bool| -> Box<dyn Stream> {
			let tcp = tokio::net::TcpStream::connect(if tls { https } else { http })
				.await
				.unwrap();
			if !tls {
				return Box::new(tcp) as Box<dyn Stream>;
			}
			let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
			Box::new(tls_connector(&ca).connect(name, tcp).await.expect("TLS handshake"))
		};

		for tls in [true, false] {
			let expected = tls.then_some("localhost");

			let mut stream = connect(tls).await;
			stream
				.write_all(b"GET /announced HTTP/1.1\r\nHost: Tenant.Example:8443\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();
			let admission = admissions.next().await.expect("an HTTP admission");
			assert_eq!(admission.request.transport, moq_auth::Transport::Http);
			assert_eq!(admission.request.server_name.as_deref(), expected, "HTTP, tls={tls}");
			assert_eq!(
				admission.request.host.as_deref(),
				Some("tenant.example"),
				"HTTP, tls={tls}"
			);
			// Unanswered, the read fails as unavailable; only the request mattered.
			drop(admission);
			let _ = stream.read_to_end(&mut Vec::new()).await;

			let mut stream = connect(tls).await;
			stream
				.write_all(b"GET /room HTTP/1.1\r\nHost: Tenant.Example:8443\r\n")
				.await
				.unwrap();
			let client = tokio::spawn(crate::task::boxed(drain::upgrade_while_draining(stream, true)));
			let admission = admissions.next().await.expect("a WebSocket admission");
			assert_eq!(admission.request.transport, moq_auth::Transport::WebSocket);
			assert_eq!(
				admission.request.server_name.as_deref(),
				expected,
				"WebSocket, tls={tls}"
			);
			assert_eq!(
				admission.request.host.as_deref(),
				Some("tenant.example"),
				"WebSocket, tls={tls}"
			);
			admission.grant(moq_auth::lease::Consumer::fixed(moq_auth::Grant::new(
				moq_auth::Prefix::all(),
				moq_auth::Prefix::all(),
			)));
			drop(client.await.expect("the WebSocket session connects"));
		}

		serving.abort();
	}

	/// The public QUIC and HTTPS/WSS ports enforce independent key exchanges.
	#[tokio::test]
	async fn per_listener_crypto_providers() {
		kio::clock::host_time();
		let provider = |group| {
			let mut provider = rind_rustls::default_provider();
			provider.kx_groups = vec![group];
			Arc::new(provider)
		};
		let quic = provider(rind_rustls::kx_group::X25519);
		let web = provider(rind_rustls::kx_group::SECP256R1);
		let dir = TempDir::new().unwrap();
		let (_, cert, key) = make_certs(&dir);
		let mut config = crate::Config::default();
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.listen.tls.provider = Some(quic.clone());
		config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.https.cert = vec![cert];
		config.web.https.key = vec![key];
		config.web.https.provider = Some(web.clone());
		config.auth.public = vec![moq_auth::Prefix::all()];
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let udp = relay.quic_addr().unwrap();
		let https = relay.web_addrs().https.unwrap();
		let ready = relay.ready();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		ready.wait().await.unwrap();

		for (provider, matches_quic) in [(quic, true), (web, false)] {
			let mut config = moq_tokio::connect::Config::default();
			config.tls.provider = Some(provider);
			config.tls.insecure = Some(true);
			let client = config.init(Default::default()).unwrap().with_reconnect(false);
			for (scheme, addr, expected) in [("moqt", udp, matches_quic), ("wss", https, !matches_quic)] {
				let url: url::Url = format!("{scheme}://{addr}/room").parse().unwrap();
				let result = client.connect(url.clone()).await;
				assert_eq!(result.is_ok(), expected, "{url}: {result:?}");
			}
		}
		trigger.start();
		running.await.unwrap().unwrap();
	}

	/// A `tls://` dial to the HTTPS port lands a MoQ session served with the listen
	/// identity rather than `https.cert`, while the port keeps serving HTTPS.
	#[tokio::test]
	async fn https_listener_serves_tls_qmux() {
		use rustls::pki_types::{CertificateDer, pem::PemObject};
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let mut config = crate::Config::default();
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.https.cert = vec![cert];
		config.web.https.key = vec![key];
		config.auth.public = vec![moq_auth::Prefix::all()];
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let https = relay.web_addrs().https.unwrap();
		let ready = relay.ready();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		ready.wait().await.unwrap();

		let url: url::Url = format!("tls://localhost:{}/room", https.port()).parse().unwrap();
		let dial = |tls: moq_tokio::tls::Connect| {
			let mut config = moq_tokio::connect::Config::default();
			config.tls = tls;
			let connection = config
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url.clone());
			kio::clock::timeout(std::time::Duration::from_secs(10), connection)
		};
		let mut https_ca = moq_tokio::tls::Connect::default();
		https_ca.root = vec![ca.clone()];
		https_ca.system_roots = Some(false);
		let refused = dial(https_ca).await.expect("the dial with the HTTPS CA timed out");
		assert!(refused.is_err(), "tls:// was served with https.cert");
		let mut insecure = moq_tokio::tls::Connect::default();
		insecure.insecure = Some(true);
		let _session = dial(insecure)
			.await
			.expect("the tls:// dial timed out")
			.expect("tls:// did not land a MoQ session");

		let mut roots = rustls::RootCertStore::empty();
		for cert in CertificateDer::pem_slice_iter(&std::fs::read(&ca).unwrap()) {
			roots.add(cert.unwrap()).unwrap();
		}
		let mut client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		client.alpn_protocols = vec![b"http/1.1".to_vec()];
		let tcp = tokio::net::TcpStream::connect(https).await.unwrap();
		let mut client = tokio_rustls::TlsConnector::from(Arc::new(client))
			.connect("localhost".try_into().unwrap(), tcp)
			.await
			.expect("HTTPS still serves https.cert");
		client
			.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();
		let mut response = String::new();
		let _ = client.read_to_string(&mut response).await;
		assert!(response.starts_with("HTTP/1.1 200"), "{response}");

		trigger.start();
		running.await.unwrap().unwrap();
	}

	/// `tls://` on the HTTPS port applies the listen client-certificate policy, as the
	/// `listen.tcp` `tls://` listener does: a certificate the client roots did not issue is
	/// refused, and one they did is accepted. HTTPS on the same port is never asked for one.
	#[tokio::test]
	async fn https_listener_verifies_tls_qmux_client_certificates() {
		use rustls::pki_types::{CertificateDer, pem::PemObject};
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let (client_ca, client_cert, client_key) = make_named_certs(&dir, "client", "client.invalid");
		let mut config = crate::Config::default();
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.listen.tls.root = vec![client_ca];
		config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.https.cert = vec![cert.clone()];
		config.web.https.key = vec![key.clone()];
		// A client CA needs a server to grant certificates; this one grants them everything.
		let mut policy = moq_auth::serve::Policy::default();
		policy.mtls = moq_auth::Permissions::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		let auth = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		config.auth.url = Some(format!("http://{}/", auth.local_addr().unwrap()).parse().unwrap());
		let auth_server = moq_auth::serve::Server::new(policy).unwrap();
		tokio::spawn(crate::task::boxed(async move {
			axum::serve(auth, auth_server.router()).await
		}));
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let https = relay.web_addrs().https.unwrap();
		let ready = relay.ready();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		ready.wait().await.unwrap();

		let url: url::Url = format!("tls://localhost:{}/room", https.port()).parse().unwrap();
		let dial = |cert: &PathBuf, key: &PathBuf| {
			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.tls.cert = Some(cert.clone());
			config.tls.key = Some(key.clone());
			let connection = config
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url.clone());
			async move {
				kio::clock::timeout(std::time::Duration::from_secs(10), connection)
					.await
					.expect("the tls:// dial timed out")
			}
		};
		// The server's own certificate chains to a CA the client roots do not hold.
		assert!(
			dial(&cert, &key).await.is_err(),
			"tls:// accepted a certificate its client roots did not issue"
		);
		let _accepted = dial(&client_cert, &client_key)
			.await
			.expect("tls:// refused a certificate its client roots issued");

		let mut roots = rustls::RootCertStore::empty();
		for cert in CertificateDer::pem_slice_iter(&std::fs::read(&ca).unwrap()) {
			roots.add(cert.unwrap()).unwrap();
		}
		let mut client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		client.alpn_protocols = vec![b"http/1.1".to_vec()];
		let tcp = tokio::net::TcpStream::connect(https).await.unwrap();
		let mut client = tokio_rustls::TlsConnector::from(Arc::new(client))
			.connect("localhost".try_into().unwrap(), tcp)
			.await
			.expect("HTTPS asked for a client certificate");
		client
			.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();
		let mut response = String::new();
		let _ = client.read_to_string(&mut response).await;
		assert!(response.starts_with("HTTP/1.1 200"), "{response}");

		trigger.start();
		running.await.unwrap().unwrap();
	}

	/// Each web listener splits its connections by their first bytes: HTTP reaches the
	/// router, while plaintext RTMP and RTMPS (TLS with no ALPN) reach the RTMP
	/// consumer with the classifying byte intact, until serving stops. Untaken, RTMP
	/// is closed.
	#[tokio::test]
	async fn web_listeners_hand_rtmp_to_its_consumer() {
		use rustls::pki_types::{CertificateDer, pem::PemObject};
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		trait Io: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
		impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Io for T {}

		let dir = TempDir::new().unwrap();
		let (ca, cert, key) = make_certs(&dir);
		let mut roots = rustls::RootCertStore::empty();
		for cert in CertificateDer::pem_slice_iter(&std::fs::read(&ca).unwrap()) {
			roots.add(cert.unwrap()).unwrap();
		}
		let connector = |alpn: &[&[u8]]| {
			let mut config = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
				.with_safe_default_protocol_versions()
				.unwrap()
				.with_root_certificates(roots.clone())
				.with_no_client_auth();
			config.alpn_protocols = alpn.iter().map(|alpn| alpn.to_vec()).collect();
			tokio_rustls::TlsConnector::from(Arc::new(config))
		};

		let serve = |rtmp: bool| {
			let mut config = Config::default();
			config.http.listen = Some("127.0.0.1:0".parse().unwrap());
			config.https.listen = Some("127.0.0.1:0".parse().unwrap());
			config.https.cert = vec![cert.clone()];
			config.https.key = vec![key.clone()];
			let auth = crate::auth::Config {
				public_subscribe: vec![moq_auth::Prefix::all()],
				..Default::default()
			}
			.init("test", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
			let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
			let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
			// No idle deadline, so a stalled connection outlives serving below.
			let mut web = Builder::new(auth, cluster, certificates, config)
				.with_listen(&listen(None))
				.unwrap()
				.build()
				.bind()
				.unwrap();
			let incoming = rtmp.then(|| web.rtmp().expect("taken once"));
			let Addrs {
				http: Some(http),
				https: Some(https),
			} = web.addrs()
			else {
				panic!("both listeners are configured");
			};
			let routes = web.routes();
			(
				tokio::spawn(crate::task::boxed(web.serve(routes))),
				http,
				https,
				incoming,
			)
		};
		let connect = async |addr: net::SocketAddr, alpn: Option<&[&[u8]]>| -> Box<dyn Io> {
			let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
			match alpn {
				None => Box::new(tcp) as Box<dyn Io>,
				Some(alpn) => Box::new(
					connector(alpn)
						.connect("localhost".try_into().unwrap(), tcp)
						.await
						.expect("TLS handshake"),
				),
			}
		};

		let (serving, http, https, incoming) = serve(true);
		let mut incoming = incoming.unwrap();
		for (addr, alpn) in [(http, None), (https, None), (https, Some(&[][..]))] {
			let mut client = connect(addr, alpn).await;
			client.write_all(&[3, 1, 2, 3]).await.unwrap();
			let mut rtmp = kio::clock::timeout(std::time::Duration::from_secs(10), incoming.accept())
				.await
				.expect("RTMP reached its consumer")
				.unwrap();
			assert_eq!(
				rtmp.tcp().local_addr().unwrap(),
				addr,
				"the accepted socket stays reachable"
			);
			let mut c0 = [0u8; 4];
			rtmp.read_exact(&mut c0).await.unwrap();
			assert_eq!(c0, [3, 1, 2, 3], "addr={addr} tls={}", alpn.is_some());
		}
		// Silent, so it stays classifying; the requests below are accepted after it.
		let _stalled = tokio::net::TcpStream::connect(http).await.unwrap();
		for (addr, alpn) in [
			(http, None),
			(https, Some(&[b"http/1.1".as_slice()][..])),
			(https, Some(&[][..])),
		] {
			let mut client = connect(addr, alpn).await;
			client
				.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();
			let mut response = String::new();
			let _ = client.read_to_string(&mut response).await;
			assert!(
				response.starts_with("HTTP/1.1 200"),
				"addr={addr} alpn={alpn:?}: {response}"
			);
		}
		// The connection still classifying does not keep the consumer open past serving.
		serving.abort();
		let _ = serving.await;
		let ended = kio::clock::timeout(std::time::Duration::from_secs(10), incoming.accept()).await;
		assert!(matches!(ended, Ok(None)), "the consumer ends with serving");

		let (serving, http, https, _) = serve(false);
		for (addr, alpn) in [(http, None), (https, Some(&[][..]))] {
			let mut client = connect(addr, alpn).await;
			client.write_all(&[3]).await.unwrap();
			let mut rest = Vec::new();
			let read = kio::clock::timeout(std::time::Duration::from_secs(10), client.read_to_end(&mut rest))
				.await
				.expect("an unserved RTMP connection is closed");
			assert!(rest.is_empty(), "{read:?}");
		}
		serving.abort();
	}

	/// An embedded route can read the accepted address with Axum's standard
	/// extractor, regardless of client-supplied proxy headers.
	#[tokio::test]
	async fn embedded_routes_receive_the_socket_address() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		let auth = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		}
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.build()
			.bind()
			.unwrap();
		let http = web.addrs().http.unwrap();
		let app = Router::new().route(
			"/remote",
			get(|ConnectInfo(remote): ConnectInfo<net::SocketAddr>| async move { remote.to_string() }),
		);
		let serving = tokio::spawn(crate::task::boxed(web.serve(app)));
		let mut tcp = tokio::net::TcpStream::connect(http).await.unwrap();
		let expected = tcp.local_addr().unwrap().to_string();
		tcp.write_all(
			b"GET /remote HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 192.0.2.1\r\nConnection: close\r\n\r\n",
		)
		.await
		.unwrap();
		let mut response = String::new();
		tcp.read_to_string(&mut response).await.unwrap();
		assert_eq!(response.split("\r\n\r\n").nth(1), Some(expected.as_str()), "{response}");
		serving.abort();
		let _ = serving.await;
	}

	/// HTTPS settings without the HTTPS listener that would read them are refused,
	/// not ignored.
	#[tokio::test]
	async fn https_settings_require_the_https_listener() {
		/// Resolves no certificate: only whether one is set matters here.
		#[derive(Debug)]
		struct NoCertificate;
		impl rustls::server::ResolvesServerCert for NoCertificate {
			fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
				None
			}
		}

		type Set = fn(&mut Https);
		let cases: [(&str, Set); 6] = [
			("web::Https::provider", |https| {
				https.provider = Some(moq_tokio::crypto::provider())
			}),
			("--web-https-cert", |https| https.cert = vec!["cert.pem".into()]),
			("--web-https-key", |https| https.key = vec!["key.pem".into()]),
			("--web-https-root", |https| https.root = vec!["ca.pem".into()]),
			("web::Https::resolver", |https| {
				https.resolver = Some(Arc::new(NoCertificate))
			}),
			("web::Https::acme_tls_alpn01", |https| https.acme_tls_alpn01 = true),
		];
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		for (flag, set) in cases {
			let mut config = Config::default();
			set(&mut config.https);
			let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
			let web = Builder::new(crate::auth::Auth::refuse("test"), cluster, certificates.clone(), config).build();
			let err = match web.bind() {
				Ok(_) => panic!("{flag} was ignored"),
				Err(err) => err.to_string(),
			};
			assert!(err.contains(flag) && err.contains("--web-https-listen"), "{err}");
		}
	}

	/// A timeout past the clock's range waits forever, rather than reaching hyper,
	/// which would panic adding it to the clock on every connection.
	#[tokio::test]
	async fn unreachable_timeout_waits_forever() {
		let auth_config = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		};
		let auth = auth_config
			.init("test", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, Config::default())
			.with_listen(&listen(Some(std::time::Duration::MAX)))
			.unwrap()
			.build();
		assert_eq!(web.state.timeout, None);
	}

	/// A client that never finishes its request headers is disconnected once the
	/// timeout passes. Real sockets, so this runs on the wall clock and bounds the
	/// close from below.
	#[tokio::test]
	async fn slow_request_headers_are_timed_out() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		kio::clock::host_time();
		let timeout = std::time::Duration::from_millis(200);
		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		let auth_config = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		};
		let auth = auth_config
			.init("test", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.with_listen(&listen(Some(timeout)))
			.unwrap()
			.build()
			.bind()
			.unwrap();
		let http = web.addrs().http.expect("the HTTP listener is configured");
		let serving = tokio::spawn(crate::task::boxed(web.serve(Router::new())));

		let mut tcp = tokio::net::TcpStream::connect(http).await.unwrap();
		let start = kio::clock::now();
		tcp.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n").await.unwrap();

		let mut rest = Vec::new();
		kio::clock::timeout(std::time::Duration::from_secs(10), tcp.read_to_end(&mut rest))
			.await
			.expect("slow headers held the connection open")
			.ok();
		assert!(start.elapsed() >= timeout, "closed before the timeout");

		serving.abort();
	}

	/// An HTTP read's admission is bounded by the listener's timeout, like its request
	/// headers: a decision that never comes answers 502 once the timeout passes. Real
	/// sockets, so this runs on the wall clock and bounds the answer from below.
	#[tokio::test]
	async fn an_unanswered_http_admission_is_refused_at_the_timeout() {
		kio::clock::host_time(); // real HTTP sockets
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let timeout = std::time::Duration::from_millis(200);
		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		// Held and never answered: the decider that never decides.
		let (auth, _admissions) = crate::auth::Auth::embedded("test");
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.with_listen(&listen(Some(timeout)))
			.unwrap()
			.build()
			.bind()
			.unwrap();
		let http = web.addrs().http.expect("the HTTP listener is configured");
		let routes = web.routes();
		let serving = tokio::spawn(crate::task::boxed(web.serve(routes)));

		let mut tcp = tokio::net::TcpStream::connect(http).await.unwrap();
		let start = kio::clock::now();
		tcp.write_all(b"GET /announced HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();

		let mut response = Vec::new();
		kio::clock::timeout(std::time::Duration::from_secs(10), tcp.read_to_end(&mut response))
			.await
			.expect("the unanswered admission held the request open")
			.ok();
		let response = String::from_utf8_lossy(&response);
		assert!(response.starts_with("HTTP/1.1 502 "), "{response}");
		assert!(start.elapsed() >= timeout, "refused before the timeout");

		serving.abort();
	}

	/// An HTTP/2 connection carries no more requests at once than a session may have
	/// credentials verifying, advertised up front so the client queues the rest rather
	/// than having them refused.
	#[tokio::test]
	async fn h2_streams_are_bounded_by_the_verification_budget() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		let (auth, _admissions) = crate::auth::Auth::embedded("test");
		let auth = auth.with_verifications(7);
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.build()
			.bind()
			.unwrap();
		let http = web.addrs().http.expect("the HTTP listener is configured");
		let routes = web.routes();
		let serving = tokio::spawn(crate::task::boxed(web.serve(routes)));

		// Prior-knowledge HTTP/2: the preface, then an empty SETTINGS frame.
		let mut tcp = tokio::net::TcpStream::connect(http).await.unwrap();
		tcp.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
			.await
			.unwrap();

		// The server's own SETTINGS frame comes first.
		let mut header = [0; 9];
		tcp.read_exact(&mut header).await.unwrap();
		assert_eq!(header[3], 0x4, "the server opened with something other than SETTINGS");
		let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
		let mut payload = vec![0; len];
		tcp.read_exact(&mut payload).await.unwrap();
		let streams = payload
			.as_chunks::<6>()
			.0
			.iter()
			.find(|setting| setting[..2] == [0, 0x3])
			.map(|setting| u32::from_be_bytes(setting[2..].try_into().unwrap()));
		assert_eq!(streams, Some(7));

		serving.abort();
	}

	/// Read the windows advertised by the real relay upgrade, before MoQ admission can
	/// widen them. Nondefault values distinguish operator configuration from defaults.
	#[tokio::test]
	async fn websocket_upgrade_advertises_the_configured_receive_windows() {
		use bytes::Buf;
		use futures::StreamExt;
		use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

		// QMux's frame type, lengths, and QUIC transport parameter values use QUIC varints.
		fn decode_quic(bytes: &mut bytes::Bytes) -> Result<u64, &'static str> {
			let first = *bytes.first().ok_or("missing varint")?;
			let len = 1 << (first >> 6);
			if bytes.len() < len {
				return Err("truncated varint");
			}
			let mut value = (bytes.get_u8() & 0x3f) as u64;
			for _ in 1..len {
				value = (value << 8) | bytes.get_u8() as u64;
			}
			Ok(value)
		}

		let mut config = crate::Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.web.ws = true;
		config.auth.public = vec![moq_auth::Prefix::all()];
		config.quic.receive_window = Some(3 << 20);
		config.quic.stream_receive_window = Some(384 << 10);
		config.quic.max_streams = Some(17);
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let http = relay.web_addrs().http.unwrap();
		let serving = tokio::spawn(crate::task::boxed(relay.run()));

		for version in qmux::Version::ALL {
			let mut request = format!("ws://{http}/").into_client_request().unwrap();
			request
				.headers_mut()
				.insert("sec-websocket-protocol", version.alpn().parse().unwrap());
			let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
			let Message::Binary(mut record) = kio::clock::timeout(std::time::Duration::from_secs(5), socket.next())
				.await
				.unwrap()
				.unwrap()
				.unwrap()
			else {
				panic!("expected QMux transport parameters");
			};
			assert_eq!(decode_quic(&mut record).unwrap(), 0x3f5153300d0a0d0a);
			let len = decode_quic(&mut record).unwrap() as usize;
			let mut params = record.split_to(len);
			let mut found = std::collections::BTreeMap::new();
			while params.has_remaining() {
				let id = decode_quic(&mut params).unwrap();
				let len = decode_quic(&mut params).unwrap() as usize;
				let mut value = params.split_to(len);
				if (0x04..=0x09).contains(&id) {
					found.insert(id, decode_quic(&mut value).unwrap());
					assert!(value.is_empty());
				}
			}
			assert_eq!(
				found,
				[
					(4, 3 << 20),
					(5, 384 << 10),
					(6, 384 << 10),
					(7, 384 << 10),
					(8, 17),
					(9, 17)
				]
				.into_iter()
				.collect(),
				"{version:?}"
			);
			socket.close(None).await.unwrap();
		}
		serving.abort();
		let _ = serving.await;
	}

	/// An upgraded WebSocket reads no more than one qmux record at a time: a frame
	/// declaring more is refused at its header, before SETUP and without buffering it,
	/// even with no timeout to end the wait. The socket is the listener's own, reclaimed from
	/// under hyper rather than read through its boxed IO. Real sockets, so this runs on the
	/// wall clock.
	#[tokio::test]
	async fn a_websocket_frame_past_one_record_is_refused_at_its_header() {
		use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

		let mut config = Config::default();
		config.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.ws = true;
		let auth_config = crate::auth::Config {
			public_subscribe: vec![moq_auth::Prefix::all()],
			..Default::default()
		};
		let auth = auth_config
			.init("test", &moq_tokio::tls::Connect::default(), false)
			.unwrap();
		let cluster = cluster::Cluster::spawn(crate::cluster::Options::default()).unwrap();
		let dir = TempDir::new().unwrap();
		let (_, cert, _) = make_certs(&dir);
		let certificates = moq_tokio::tls::Certificates::from_pem(&std::fs::read(&cert).unwrap()).unwrap();
		let web = Builder::new(auth, cluster, certificates, config)
			.with_listen(&listen(None))
			.unwrap()
			.build()
			.bind()
			.unwrap();
		let http = web.addrs().http.expect("the HTTP listener is configured");
		let routes = web.routes();
		let serving = tokio::spawn(crate::task::boxed(web.serve(routes)));

		let tcp = tokio::net::TcpStream::connect(http).await.unwrap();
		let mut tcp = tokio::io::BufReader::new(tcp);
		tcp.write_all(
			b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
			Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
			Sec-WebSocket-Protocol: qmux-01.moq-lite-06\r\n\r\n",
		)
		.await
		.unwrap();
		let mut status = String::new();
		tcp.read_line(&mut status).await.unwrap();
		assert!(status.starts_with("HTTP/1.1 101"), "{status}");
		loop {
			let mut header = String::new();
			tcp.read_line(&mut header).await.unwrap();
			if header == "\r\n" {
				break;
			}
		}

		// A masked binary frame declaring 1 MiB, with none of its payload sent.
		let mut frame = vec![0x82, 0x80 | 127];
		frame.extend_from_slice(&(1u64 << 20).to_be_bytes());
		frame.extend_from_slice(&[0; 4]);
		tcp.write_all(&frame).await.unwrap();

		let mut rest = Vec::new();
		kio::clock::timeout(std::time::Duration::from_secs(10), tcp.read_to_end(&mut rest))
			.await
			.expect("the socket waited to buffer a frame larger than a record")
			.ok();
		// The refusal came from the socket built after the downcast, so it already ran.
		assert!(
			crate::websocket::RECLAIMED.load(std::sync::atomic::Ordering::Relaxed) > 0,
			"the upgrade fell back to hyper's boxed IO"
		);

		serving.abort();
	}

	/// Confirm `SetConnectionExtensions` injects the marker into request extensions
	/// when a peer cert was presented, and leaves them untouched otherwise.
	#[tokio::test]
	async fn set_mtls_extension_injects_marker() {
		use axum::http::Request;
		use std::convert::Infallible;

		// Inner service that just echoes back whether the extension was present.
		#[derive(Clone)]
		struct EchoExt;
		impl Service<Request<()>> for EchoExt {
			type Response = bool;
			type Error = Infallible;
			type Future = std::pin::Pin<Box<dyn Future<Output = Result<bool, Infallible>> + Send>>;
			fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
				Poll::Ready(Ok(()))
			}
			fn call(&mut self, req: Request<()>) -> Self::Future {
				let has = req.extensions().get::<MtlsPeer>().is_some();
				Box::pin(async move { Ok(has) })
			}
		}

		// This test is about the mTLS marker; the socket handle rides the same
		// per-connection service but is independent of it.
		let mut with_peer = SetConnectionExtensions {
			inner: EchoExt,
			peer: Some(MtlsPeer({
				let mut listen = moq_tokio::tls::Listen::default();
				listen.generate = vec!["localhost".into()];
				listen.load().unwrap().peer(Vec::new())
			})),
			server_name: None,
			socket: None,
			admission: None,
		};
		let mut no_peer = SetConnectionExtensions {
			inner: EchoExt,
			peer: None,
			server_name: None,
			socket: None,
			admission: None,
		};

		let req = Request::builder().body(()).unwrap();
		assert!(
			with_peer.call(req).await.unwrap(),
			"SetConnectionExtensions(Some) must surface MtlsPeer"
		);

		let req = Request::builder().body(()).unwrap();
		assert!(
			!no_peer.call(req).await.unwrap(),
			"SetConnectionExtensions(None) must NOT surface MtlsPeer"
		);
	}

	#[cfg(any(unix, windows))]
	mod drain {
		use super::*;

		// Keep real socket progress from automatically advancing the paused clock.
		// Tests advance the drain deadline explicitly, after the protocol step they inspect.
		async fn socket_step<T>(future: impl Future<Output = T>) -> T {
			tokio::pin!(future);
			std::future::poll_fn(|cx| {
				let result = future.as_mut().poll(cx);
				if result.is_pending() {
					cx.waker().wake_by_ref();
				}
				result
			})
			.await
		}

		struct DrainingWeb {
			stream: tokio::net::TcpStream,
			tls: Option<tokio_rustls::TlsConnector>,
			shutdown: crate::shutdown::Observer,
			trigger: crate::shutdown::Trigger,
			running: tokio::task::JoinHandle<anyhow::Result<()>>,
			_certs: TempDir,
		}

		const DRAIN_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
		const UPGRADE_HEAD: &[u8] = b"GET /room HTTP/1.1\r\nHost: localhost\r\n";
		const UPGRADE_TAIL: &[u8] = b"Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: qmux-01.moq-lite-06\r\n\r\n";

		impl DrainingWeb {
			async fn new(tls: bool, embedded: bool) -> Self {
				let certs = TempDir::new().unwrap();
				let (ca, cert, key) = make_certs(&certs);
				let mut config = crate::Config::default();
				config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
				config.listen.timeout = Some(moq_tokio::cli::Bound::NONE);
				config.web.ws = true;
				config.auth.public = vec![moq_auth::Prefix::all()];
				config.drain_timeout = Some((DRAIN_WINDOW).into());
				if tls {
					config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
					config.web.https.cert = vec![cert];
					config.web.https.key = vec![key];
				} else {
					config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
				}
				let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
				if embedded {
					let routes = relay.web().routes().route("/embedded", get(|| async { "ok" }));
					relay = relay.with_web(routes);
				}
				let health = relay.web().accept_health().unwrap();
				// The next successful accept clears this marker, giving the test a
				// socket-accept barrier without a wall-clock delay or a new test hook.
				#[cfg(unix)]
				let exhausted = libc::EMFILE;
				#[cfg(windows)]
				let exhausted = 10024; // Winsock WSAEMFILE.
				let _ = health.failed(&std::io::Error::from_raw_os_error(exhausted));
				assert!(health.stalled().is_some(), "the accept barrier was not armed");
				let addr = relay.web_addrs();
				let addr = if tls { addr.https.unwrap() } else { addr.http.unwrap() };
				let shutdown = relay.shutdown().clone();
				let trigger = relay.shutdown_trigger().clone();
				let running = tokio::spawn(crate::task::boxed(relay.run()));
				let stream = socket_step(tokio::net::TcpStream::connect(addr)).await.unwrap();
				while health.stalled().is_some() {
					tokio::task::yield_now().await;
				}
				let tls = if tls {
					use rustls::pki_types::{CertificateDer, pem::PemObject};
					let mut roots = rustls::RootCertStore::empty();
					for cert in CertificateDer::pem_slice_iter(&std::fs::read(ca).unwrap()) {
						roots.add(cert.unwrap()).unwrap();
					}
					let mut config = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
						.with_safe_default_protocol_versions()
						.unwrap()
						.with_root_certificates(roots)
						.with_no_client_auth();
					config.alpn_protocols = vec![b"http/1.1".to_vec()];
					Some(tokio_rustls::TlsConnector::from(Arc::new(config)))
				} else {
					None
				};
				Self {
					stream,
					tls,
					shutdown,
					trigger,
					running,
					_certs: certs,
				}
			}

			fn holds_drain(&self) {
				use futures::FutureExt;
				assert!(
					self.shutdown.admission().close().now_or_never().is_none(),
					"a TCP-accepted web connection was absent from the drain before its upgrade"
				);
			}
		}

		pub(super) async fn upgrade_while_draining<I>(mut stream: I, head_sent: bool) -> moq_net::Session
		where
			I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
		{
			use tokio::io::{AsyncReadExt, AsyncWriteExt};
			if !head_sent {
				stream.write_all(UPGRADE_HEAD).await.unwrap();
			}
			stream.write_all(UPGRADE_TAIL).await.unwrap();
			// Read only the HTTP headers: QMux may start writing immediately after
			// the upgrade, and those bytes belong to the WebSocket decoder.
			let mut response = Vec::new();
			while !response.ends_with(b"\r\n\r\n") {
				response.push(stream.read_u8().await.unwrap());
			}
			assert!(
				response.starts_with(b"HTTP/1.1 101"),
				"{}",
				String::from_utf8_lossy(&response)
			);
			let (transport, driver) = qmux::ws::Upgraded::new(stream, "qmux-01.moq-lite-06")
				.connect()
				.await
				.unwrap();
			tokio::spawn(crate::task::boxed(driver));
			let origin = moq_tokio::origin::spawn();
			let (session, driver) = moq_net::Client::new()
				.with_versions("moq-lite-06".parse::<moq_net::Version>().unwrap().into())
				.with_publisher(origin.consume())
				.connect(moq_net::clock::Instant::now(), transport)
				.await
				.unwrap();
			tokio::spawn(crate::task::boxed(moq_net::clock::run(driver)));
			session
		}

		#[tokio::test(start_paused = true)]
		async fn accepted_web_connection_holds_drain_until_upgrade() {
			use tokio::io::AsyncWriteExt;
			for tls in [false, true] {
				for embedded in [false, true] {
					let mut web = DrainingWeb::new(tls, embedded).await;
					if !tls {
						socket_step(web.stream.write_all(UPGRADE_HEAD)).await.unwrap();
					}
					web.holds_drain();
					web.trigger.start();
					let session = match web.tls {
						Some(connector) => {
							let stream = socket_step(connector.connect("localhost".try_into().unwrap(), web.stream))
								.await
								.unwrap();
							socket_step(upgrade_while_draining(stream, false)).await
						}
						None => socket_step(upgrade_while_draining(web.stream, true)).await,
					};
					let draining = session.draining();
					let goaway = socket_step(kio::wait(|waiter| draining.poll(waiter))).await.unwrap();
					assert_eq!(goaway.uri(), "");
					session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
					socket_step(web.running).await.unwrap().unwrap();
				}
			}
		}

		#[tokio::test(start_paused = true)]
		async fn accepted_web_connection_reaches_drain_deadline() {
			for tls in [false, true] {
				let web = DrainingWeb::new(tls, true).await;
				web.holds_drain();
				web.trigger.start();
				tokio::time::advance(DRAIN_WINDOW).await;
				web.running.await.unwrap().unwrap();
			}
		}

		#[tokio::test(start_paused = true)]
		async fn plain_first_web_request_releases_drain() {
			use tokio::io::AsyncWriteExt;
			let mut web = DrainingWeb::new(false, true).await;
			socket_step(web.stream.write_all(b"GET /embedded HTTP/1.1\r\nHost: localhost\r\n"))
				.await
				.unwrap();
			web.holds_drain();
			web.trigger.start();
			socket_step(web.stream.write_all(b"\r\n")).await.unwrap();
			socket_step(web.running).await.unwrap().unwrap();
		}

		#[tokio::test(start_paused = true)]
		async fn h2_alpn_releases_admission_before_headers() {
			use axum_server::AddrListener;
			use futures::FutureExt;
			use rustls::pki_types::{CertificateDer, pem::PemObject};
			let dir = TempDir::new().unwrap();
			let (ca, cert, key) = make_certs(&dir);
			let https = Https {
				cert: vec![cert],
				key: vec![key],
				..Default::default()
			};
			let (serve, tls) = build_https_config(&https).unwrap();
			let mut roots = rustls::RootCertStore::empty();
			for cert in CertificateDer::pem_slice_iter(&std::fs::read(ca).unwrap()) {
				roots.add(cert.unwrap()).unwrap();
			}
			let mut client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
				.with_safe_default_protocol_versions()
				.unwrap()
				.with_root_certificates(roots)
				.with_no_client_auth();
			client.alpn_protocols = vec![b"h2".to_vec()];
			let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
			let admission = moq_tokio::server::Admission::default();
			let bound = moq_tokio::bind::tcp("127.0.0.1:0".parse().unwrap()).unwrap();
			let addr = bound.local_addr().unwrap();
			let listener =
				crate::listener::Listener::new(bound, moq_tokio::accept::Health::new("h2"), Some(admission.clone()))
					.unwrap();
			let ((accepted, _), connected) =
				socket_step(async { tokio::try_join!(listener.accept_stream(), tokio::net::TcpStream::connect(addr)) })
					.await
					.unwrap();
			assert!(admission.close().now_or_never().is_none(), "TLS was not counted");
			let tls = crate::listener::Tls {
				http: RustlsConfig::from_config(tls),
				serve,
				qmux: None,
				acme: None,
			};
			let acceptor = WebAcceptor::tls(tls, false, rtmp::Handoff::default(), acceptor_state());
			let ((stream, _service), _client) = socket_step(async {
				tokio::try_join!(
					acceptor.accept(accepted, ()),
					connector.connect("localhost".try_into().unwrap(), connected)
				)
			})
			.await
			.unwrap();
			assert_eq!(stream.tls().unwrap().alpn_protocol(), Some(&b"h2"[..]));
			assert!(
				admission.close().now_or_never().is_some(),
				"h2 awaited request headers before releasing its admission"
			);
		}

		async fn plain_request(stream: &mut tokio::net::TcpStream) {
			use tokio::io::{AsyncReadExt, AsyncWriteExt};
			stream
				.write_all(b"GET /embedded HTTP/1.1\r\nHost: localhost\r\n\r\n")
				.await
				.unwrap();
			let mut response = Vec::new();
			while !response.ends_with(b"\r\n\r\n") {
				response.push(stream.read_u8().await.unwrap());
			}
			assert!(
				response.starts_with(b"HTTP/1.1 200"),
				"{}",
				String::from_utf8_lossy(&response)
			);
			let mut body = [0; 2];
			stream.read_exact(&mut body).await.unwrap();
			assert_eq!(&body, b"ok");
		}

		#[tokio::test(start_paused = true)]
		async fn later_keep_alive_upgrade_enters_from_the_handler() {
			let mut web = DrainingWeb::new(false, true).await;
			let pending = web.shutdown.admission().enter().unwrap();
			socket_step(plain_request(&mut web.stream)).await;
			web.trigger.start();
			let session = socket_step(upgrade_while_draining(web.stream, false)).await;
			drop(pending);
			let draining = session.draining();
			let goaway = socket_step(kio::wait(|waiter| draining.poll(waiter))).await;
			assert_eq!(goaway.unwrap().uri(), "");
			session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			socket_step(web.running).await.unwrap().unwrap();
		}

		async fn refused_upgrade(stream: tokio::net::TcpStream) {
			use tokio_tungstenite::tungstenite::client::IntoClientRequest;
			let mut request = format!("ws://{}/room", stream.peer_addr().unwrap())
				.into_client_request()
				.unwrap();
			request
				.headers_mut()
				.insert("sec-websocket-protocol", "qmux-01.moq-lite-06".parse().unwrap());
			let result = tokio_tungstenite::client_async(request, stream).await;
			let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = result else {
				panic!("an upgrade after drain admission closed was not refused");
			};
			assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
		}

		#[tokio::test(start_paused = true)]
		async fn committed_drain_refuses_upgrades_but_serves_plain_http() {
			let mut web = DrainingWeb::new(false, true).await;
			let addr = web.stream.peer_addr().unwrap();
			socket_step(plain_request(&mut web.stream)).await;
			// Keep the listener running while admission is closed, exposing the
			// same boundary a connection can reach just before Relay::run stops it.
			socket_step(web.shutdown.admission().close()).await;
			socket_step(refused_upgrade(web.stream)).await;
			let mut fresh = socket_step(tokio::net::TcpStream::connect(addr)).await.unwrap();
			socket_step(plain_request(&mut fresh)).await;
			socket_step(refused_upgrade(fresh)).await;
			web.trigger.start();
			socket_step(web.running).await.unwrap().unwrap();
		}
	}
}
