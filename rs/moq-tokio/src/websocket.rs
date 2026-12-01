//! WebSocket fallback transport, running the QMux wire format over `ws://` or `wss://`.
//!
//! Used when QUIC is unreachable: UDP blocked by a firewall, a proxy in the way, a
//! network that only passes TCP/443. The client races this against QUIC and gives QUIC
//! a small head start ([`Config::delay`]), so WebSocket only wins when QUIC can't get
//! through. A reconnecting [`Connection`](crate::Connection) that lands on WebSocket
//! keeps probing QUIC on a slow backoff and moves back once a probe connects, handing
//! over make-before-break like a GOAWAY migration. Servers accept it on a separate TCP
//! port via [`Listener`], or pass an HTTP server's upgraded socket to [`accept`], run the
//! returned [`Driver`], and admit the request [`Setup::read`] returns.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::{net, time};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, http};
use url::Url;

use crate::cli::Duration as CliDuration;
/// Errors specific to the WebSocket fallback backend.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Every candidate failed its TCP, TLS, or WebSocket handshake.
	#[error("all {} connection attempts failed: {}", .0.len(), crate::failover::describe(.0))]
	Failover(Vec<crate::failover::Attempt<Error>>),

	/// The TCP socket failed to bind or connect. Not accept: a failed `accept(2)` is
	/// the listener's own to classify and retry (see [`crate::accept`]).
	#[error(transparent)]
	Io(#[from] std::io::Error),

	/// WebSocket fallback was turned off via [`Config::enabled`].
	#[error("WebSocket support is disabled")]
	Disabled,

	/// The URL had no host to dial.
	#[error("missing hostname")]
	MissingHostname,

	/// The TLS server name could not be used.
	#[error(transparent)]
	Tls(#[from] crate::tls::Error),

	/// The URL scheme can't carry WebSocket. Only `http`, `https`, `ws`, and `wss` work.
	#[error("unsupported URL scheme for WebSocket: {0}")]
	UnsupportedScheme(String),

	/// The qmux handshake failed while dialing, including a non-101 upgrade response
	/// from the server.
	#[error("failed to connect WebSocket: {message}")]
	Connect {
		/// What qmux reported.
		message: String,
		/// The HTTP status the server answered the upgrade with, when it answered with one.
		///
		/// Read at conversion time rather than kept as a qmux error, so the classification
		/// survives without qmux appearing in this crate's public API.
		status: Option<u16>,
	},

	/// The URL couldn't be turned into a valid WebSocket handshake request.
	#[error("failed to build WebSocket request: {0}")]
	BuildRequest(String),

	/// An ALPN contained bytes that aren't legal in the `Sec-WebSocket-Protocol` header.
	#[error("failed to build WebSocket protocols header: {0}")]
	ProtocolHeader(String),

	/// The TCP/TLS connection or the WebSocket upgrade itself failed.
	#[error("failed to connect WebSocket: {0}")]
	WebSocketConnect(String),

	/// The server refused the connection outright, so retrying won't help.
	#[error(transparent)]
	ConnectRejected(#[from] crate::ConnectError),

	/// The qmux handshake failed while accepting an incoming connection.
	#[error("WebSocket accept failed: {0}")]
	Accept(String),

	/// [`Config::idle_timeout`] is under a millisecond, QMux's unit, or past what its
	/// millisecond varint can carry.
	#[error("WebSocket idle timeout must be from 1ms to under 2^62 milliseconds, or \"none\" for no limit")]
	IdleTimeoutRange,
}

impl crate::failover::Aggregate for Error {
	fn aggregate(failures: Vec<crate::failover::Attempt<Self>>) -> Self {
		Self::Failover(failures)
	}
	fn resolve(error: Option<std::io::Error>) -> Self {
		Self::Io(error.unwrap_or_else(|| std::io::Error::other("no fixed addresses")))
	}
}

impl Error {
	/// A failed dial, keeping the upgrade status qmux reported.
	fn connect(err: qmux::Error) -> Self {
		let status = match err {
			qmux::Error::Http(status) => Some(status),
			_ => None,
		};

		Self::Connect {
			message: crate::error::message(err),
			status,
		}
	}

	/// A failed accept.
	fn accept(err: qmux::Error) -> Self {
		Self::Accept(crate::error::message(err))
	}
}

type Result<T> = std::result::Result<T, Error>;

/// The MoQ handshake policy and connection facts for an upgraded WebSocket.
#[non_exhaustive]
pub struct Options {
	pub(crate) url: Url,
	pub(crate) server: moq_net::Server,
	pub(crate) active: kuic_sock::admission::Admitted,
	/// The addresses and negotiated subprotocol captured before the upgrade.
	pub link: crate::server::Link,
	/// The verified TLS peer, when the HTTP server requested a certificate.
	pub identity: Option<crate::tls::PeerIdentity>,
	/// The socket measurements captured before the HTTP server erased its descriptor.
	pub socket: Option<SocketStats>,
	/// The `[quic]` windows and stream count the session starts with, until
	/// [`crate::server::Request::with_quic_limits`] widens it. Defaults to the `[quic]`
	/// defaults, so a server passes its own resolved section.
	pub quic: crate::quic::Resolved,
}

impl Options {
	/// Carry an accepted connection's guard, URL, and MoQ policy through its upgrade.
	pub fn new(url: Url, server: moq_net::Server, active: kuic_sock::admission::Admitted) -> Self {
		Self {
			url,
			server,
			active,
			link: Default::default(),
			identity: None,
			socket: None,
			quic: Default::default(),
		}
	}
}

/// The kernel's view of the TCP connection an HTTP request arrived on, for [`Options::socket`].
///
/// An HTTP upgrade hands over a type-erased stream with no socket left to read, so a
/// session would report no RTT until its own `QX_PING` completes a round trip. Capture
/// this at accept time, before TLS and the HTTP server take the socket.
#[derive(Clone)]
pub struct SocketStats(qmux::SharedSocketStats);

impl SocketStats {
	/// Capture `stream`'s statistics, or `None` where this platform exposes none or the
	/// read fails.
	pub fn new(stream: &tokio::net::TcpStream) -> Option<Self> {
		#[cfg(any(target_os = "linux", target_os = "macos"))]
		{
			qmux::TcpStats::new(stream)
				.ok()
				.map(|stats| Self(std::sync::Arc::new(stats)))
		}
		#[cfg(not(any(target_os = "linux", target_os = "macos")))]
		{
			let _ = stream;
			None
		}
	}
}

impl std::fmt::Debug for SocketStats {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SocketStats").finish_non_exhaustive()
	}
}

/// Establish QMux on a connection an HTTP server upgraded to WebSocket, handing back the
/// SETUP read and the [`Driver`] that runs the session.
///
/// `io` is the raw upgraded connection, past the 101 response. The accept deadline runs
/// from here, set by `options`' server ([`moq_net::Server::with_timeout`]), and bounds
/// [`Setup::read`] too. Run the driver on any executor, such as `tokio::spawn` or a
/// thread-local task set: SETUP never arrives unless it is polled.
pub async fn accept<T>(io: T, options: Options) -> crate::Result<(Setup, Driver<T>)>
where
	T: AsyncRead + AsyncWrite + Unpin,
{
	crate::runtime::scope(async move {
		let deadline = options.server.deadline(kio::clock::now());
		// A vanished peer sends no FIN. Ping and timeout bound the same stale-session
		// lifetime that QUIC's idle timeout bounds on the native path.
		// The subprotocol names the QMux version; an upgrade without one has no wire format.
		let alpn = options.link.alpn.as_deref().unwrap_or_default();
		let session = crate::qmux_config(&options.quic);
		let mut upgraded = qmux::ws::Upgraded::new(io, alpn)
			.with_ping(heartbeat(&session, alpn))
			.with_session_config(session);
		if let Some(SocketStats(stats)) = &options.socket {
			upgraded = upgraded.with_socket_stats(stats.clone());
		}
		// The deadline covers QMux establishment too, which waits for the peer's parameters.
		let accepted = async { upgraded.accept().await.map_err(Error::accept) };
		let (session, driver) = crate::server::within(deadline, accepted).await?;
		let setup = Setup {
			session,
			options,
			deadline,
		};
		Ok((setup, Driver(driver)))
	})
	.await
}

/// The heartbeat an accepted session on the subprotocol `alpn` runs.
///
/// A version that probes its peer leaves closing a quiet one to the session's idle timeout,
/// which a `[quic]` keep-alive raises to its hard limit, so the heartbeat waits a ping interval
/// past it and the session reports an idle timeout rather than a dead socket.
/// qmux-00 cannot probe, so it keeps the default deadline whatever the idle timeout.
fn heartbeat(session: &qmux::Config, alpn: &str) -> qmux::ws::Ping {
	let mut heartbeat = qmux::ws::Ping::default();
	let probes = qmux::Version::ALL
		.iter()
		.find(|version| alpn == version.alpn() || alpn.starts_with(version.prefix()))
		.is_some_and(|version| version.uses_records());
	if let Some(idle) = session.idle_timeout.filter(|idle| probes && *idle >= heartbeat.timeout) {
		heartbeat.timeout = idle + heartbeat.interval;
	}
	heartbeat
}

/// A WebSocket session with QMux established, waiting on the peer's SETUP.
///
/// Dropping it closes the session.
pub struct Setup {
	session: qmux::Session,
	options: Options,
	deadline: Option<kio::clock::Instant>,
}

impl Setup {
	/// Read SETUP by the accept deadline, leaving admission to the returned request.
	pub async fn read(self) -> crate::Result<crate::server::Request> {
		crate::runtime::scope(crate::server::accept_websocket(
			self.session,
			self.options,
			self.deadline,
		))
		.await
	}
}

/// Runs an accepted WebSocket session over its upgraded IO, resolving once the session closes.
///
/// It is `Send` when the IO is. Dropping it first ends the session.
#[must_use = "the session makes no progress unless its driver is polled"]
pub struct Driver<T>(qmux::Driver<qmux::transport::WsTransport<tokio_tungstenite::WebSocketStream<T>>>);

impl<T: AsyncRead + AsyncWrite + Unpin> Future for Driver<T> {
	type Output = ();

	fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
		// Its timers run on tokio's clock unless the executor entered a kio clock of its own.
		let _runtime = crate::runtime::enter();
		std::pin::Pin::new(&mut self.0).poll(cx)
	}
}

/// [`accept`] with its driver spawned on the current runtime, then [`Setup::read`].
#[cfg(test)]
pub(crate) async fn accept_request<T>(io: T, options: Options) -> crate::Result<crate::server::Request>
where
	T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
	let (setup, driver) = accept(io, options).await?;
	tokio::spawn(driver);
	setup.read().await
}

/// Servers (host, port) where WebSocket won the race, so later dials skip QUIC's head start.
///
/// Both arms still race on those dials. The entry is provisional: a QUIC win or probe
/// clears it through [`forget`], since UDP gets through after all, and so does the end of
/// the WebSocket session that won, so a redial after an outage gives QUIC its head start.
static WEBSOCKET_WON: LazyLock<Mutex<HashSet<(String, u16)>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The [`WEBSOCKET_WON`] key for a dial URL: the host and port the fallback dials.
fn won_key(url: &Url) -> Result<(String, u16)> {
	let host = url.host_str().ok_or(Error::MissingHostname)?.to_string();
	let port = url.port().unwrap_or_else(|| match url.scheme() {
		"https" | "wss" | "moql" | "moqt" => 443,
		"http" | "ws" => 80,
		_ => 443,
	});
	Ok((host, port))
}

/// Forget that WebSocket won for `url`, giving QUIC its head start again.
pub(crate) fn forget(url: &Url) {
	if let Ok(key) = won_key(url) {
		WEBSOCKET_WON.lock().unwrap().remove(&key);
	}
}

/// Record that WebSocket won for `url`, as a fallback dial that lands does.
#[cfg(test)]
pub(crate) fn remember(url: &Url) {
	WEBSOCKET_WON.lock().unwrap().insert(won_key(url).unwrap());
}

/// Whether the next dial to `url` skips QUIC's head start.
#[cfg(test)]
pub(crate) fn won(url: &Url) -> bool {
	won_key(url).is_ok_and(|key| WEBSOCKET_WON.lock().unwrap().contains(&key))
}

/// WebSocket configuration for the client.
#[derive(Clone, Debug, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Whether to enable the WebSocket fallback. Defaults to true.
	///
	/// `None` means the default (on). Distinct from `Some(false)`, which turns it off.
	#[usage(
		name = "connect-websocket-enabled",
		long = "connect-websocket-enabled",
		env = "MOQ_CONNECT_WEBSOCKET_ENABLED",
		setting = "connect.websocket.enabled",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub enabled: Option<bool>,

	/// Head start given to the QUIC dial before the WebSocket fallback joins the
	/// race. Defaults to 200ms, and drops to zero for a server WebSocket already won.
	#[usage(
		name = "connect-websocket-delay",
		long = "connect-websocket-delay",
		env = "MOQ_CONNECT_WEBSOCKET_DELAY",
		setting = "connect.websocket.delay"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub delay: Option<crate::cli::Duration>,

	/// How long a dialed session may go without a frame before it closes, like
	/// `quic.idle_timeout`. Defaults to 30s, and a quiet session pings every sixth of it.
	/// `none` turns it off, for a server whose own is off too, so a quiet session sends
	/// nothing and a dead link surfaces only as the WebSocket closing. Zero is refused.
	#[usage(
		name = "connect-websocket-idle-timeout",
		long = "connect-websocket-idle-timeout",
		env = "MOQ_CONNECT_WEBSOCKET_IDLE_TIMEOUT",
		setting = "connect.websocket.idle_timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub idle_timeout: Option<crate::cli::Bound>,

	/// The released `MOQ_CLIENT_WEBSOCKET_*` env vars, named by [`Config::deprecated`].
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,
}

/// The released spellings for this section, which moved to `--connect-websocket-*`
/// and `MOQ_CONNECT_WEBSOCKET_*` with the rest of the dial side.
///
/// Separate args rather than Usage aliases, since an alias renames the flag but
/// leaves its env var behind.
#[derive(Clone, Debug, Default, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		name = "websocket-enabled",
		long = "websocket-enabled",
		env = "MOQ_CLIENT_WEBSOCKET_ENABLED",
		hide = true,
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	enabled: Option<bool>,

	#[usage(
		name = "websocket-delay",
		long = "websocket-delay",
		env = "MOQ_CLIENT_WEBSOCKET_DELAY",
		hide = true
	)]
	delay: Option<CliDuration>,
}

/// The QUIC head start when `--connect-websocket-delay` is unset.
const DEFAULT_DELAY: time::Duration = time::Duration::from_millis(200);

/// The session idle timeout when `--connect-websocket-idle-timeout` is unset, matching
/// `@moq/net`'s and qmux's.
const DEFAULT_IDLE_TIMEOUT: time::Duration = time::Duration::from_secs(30);

impl Config {
	/// The released spellings in use, each paired with what replaced it. Reached
	/// through [`crate::connect::Config::deprecated`].
	pub(crate) fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = crate::cli::Deprecated::default();
		if self.legacy.enabled.is_some() {
			found.flag(
				"--websocket-enabled",
				Some("MOQ_CLIENT_WEBSOCKET_ENABLED"),
				"--connect-websocket-enabled / MOQ_CONNECT_WEBSOCKET_ENABLED",
			);
		}
		if self.legacy.delay.is_some() {
			found.flag(
				"--websocket-delay",
				Some("MOQ_CLIENT_WEBSOCKET_DELAY"),
				"--connect-websocket-delay / MOQ_CONNECT_WEBSOCKET_DELAY",
			);
		}
		found
	}

	/// Reject an idle timeout QMux can't carry. Called when the client is built.
	pub(crate) fn validate(&self) -> Result<()> {
		const MAX_MILLIS: u128 = (1 << 62) - 1;
		match self.resolve().idle_timeout {
			Some(timeout) if timeout < time::Duration::from_millis(1) || timeout.as_millis() > MAX_MILLIS => {
				Err(Error::IdleTimeoutRange)
			}
			_ => Ok(()),
		}
	}

	/// The fallback knobs with defaults applied, ready to run the race with.
	pub fn resolve(&self) -> Resolved {
		Resolved {
			enabled: self.enabled.unwrap_or(true),
			delay: self.delay.map(Into::into).unwrap_or(DEFAULT_DELAY),
			idle_timeout: self.idle_timeout.map_or(Some(DEFAULT_IDLE_TIMEOUT), Into::into),
		}
	}
}

/// `config` for a client whose sessions run `keep_alive`: a dialed session's idle timeout, which
/// replaces QMux's, rises to its `hard` as an accepted one's does (see
/// [`quic::Resolved::qmux_idle_timeout`](crate::quic::Resolved::qmux_idle_timeout)), so it never
/// closes a quiet peer before the keep-alive does. Off stays off.
pub(crate) fn dialed(mut config: Config, keep_alive: Option<moq_net::transport::KeepAlive>) -> Config {
	if let (Some(keep_alive), Some(idle)) = (keep_alive, config.resolve().idle_timeout) {
		config.idle_timeout = Some(idle.max(crate::quic::qmux_hard(keep_alive)).into());
	}
	config
}

/// The fallback knobs with defaults filled in, produced by [`Config::resolve`].
///
/// Non-exhaustive because it gains a field for every knob [`Config`] gains, so build
/// it from [`Config::resolve`] rather than a struct literal.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Resolved {
	/// Whether the fallback runs at all.
	pub enabled: bool,
	/// The head start a QUIC dial gets before the fallback joins the race.
	pub delay: time::Duration,
	/// How long a dialed session may go without a frame, or `None` to never time out.
	pub idle_timeout: Option<time::Duration>,
}

impl Resolved {
	/// `session` with this idle timeout applied to both layers that enforce one: QMux's,
	/// which only drafts 01 and later negotiate, and the WebSocket [`Ping`](qmux::ws::Ping), which
	/// covers `qmux-00` too. Off turns off both, and QMux's RTT probe, so a quiet session
	/// sends nothing; it then reports no RTT.
	fn session(&self, session: &qmux::Config) -> Session {
		let mut config = session.clone();
		config.idle_timeout = self.idle_timeout;
		if self.idle_timeout.is_none() {
			config.rtt_interval = None;
		}
		// A sixth keeps the 5s ping against the 30s default.
		let ping = self
			.idle_timeout
			.map(|timeout| qmux::ws::Ping::new(timeout / 6, timeout));
		Session { config, ping }
	}
}

/// What a dialed session runs with, from [`Resolved::session`].
struct Session {
	config: qmux::Config,
	ping: Option<qmux::ws::Ping>,
}

/// The fallback arm of the QUIC-vs-WebSocket race.
pub(crate) async fn race_handle(
	config: &Config,
	tls: &rustls::ClientConfig,
	tls_host_name: Option<&str>,
	addr: crate::connect::Addr,
	alpns: &[&str],
	session: &qmux::Config,
) -> Option<Result<qmux::Session>> {
	if !config.resolve().enabled {
		return None;
	}

	let url = addr.url();
	// Only attempt WebSocket for HTTP-based schemes.
	// Custom protocols (moqt://, moql://) use raw QUIC and don't support WebSocket.
	match url.scheme() {
		"http" | "https" | "ws" | "wss" => {}
		_ => return None,
	}

	// Apply a small penalty to WebSocket to improve odds for QUIC to connect first,
	// unless we've already had to fall back to WebSockets for this server.
	let key = match won_key(url) {
		Ok(key) => key,
		Err(err) => return Some(Err(err)),
	};
	let delay = config.resolve().delay;
	if !delay.is_zero() && !WEBSOCKET_WON.lock().unwrap().contains(&key) {
		kio::clock::sleep(delay).await;
		tracing::debug!(peer = %crate::connect::Endpoint(url), delay_ms = %delay.as_millis(), "QUIC not yet connected, attempting WebSocket fallback");
	}

	let res = connect(config, tls, tls_host_name, addr.clone(), alpns, session).await;
	match &res {
		Ok(_) => {
			tracing::warn!(peer = %crate::connect::Endpoint(url), "using WebSocket fallback");
			WEBSOCKET_WON.lock().unwrap().insert(key);
		}
		Err(err) => tracing::warn!(%err, "WebSocket connection failed"),
	}
	Some(res)
}

pub(crate) async fn connect(
	config: &Config,
	tls: &rustls::ClientConfig,
	tls_host_name: Option<&str>,
	addr: crate::connect::Addr,
	alpns: &[&str],
	session: &qmux::Config,
) -> Result<qmux::Session> {
	let mut url = addr.url().clone();
	let resolved = config.resolve();
	if !resolved.enabled {
		return Err(Error::Disabled);
	}
	let session = &resolved.session(session);

	// Convert URL scheme: http:// -> ws://, https:// -> wss://
	// Custom protocols (moqt://, moql://) use raw QUIC and don't support WebSocket.
	let needs_tls = match url.scheme() {
		"http" => {
			url.set_scheme("ws").expect("failed to set scheme");
			false
		}
		"https" => {
			url.set_scheme("wss").expect("failed to set scheme");
			true
		}
		"ws" => false,
		"wss" => true,
		_ => return Err(Error::UnsupportedScheme(url.scheme().to_string())),
	};

	let (host, port) = won_key(&url)?;

	// A secure dial presents this name on every attempt; the override was checked when the client was built.
	if needs_tls && tls_host_name.is_none() {
		match url.host() {
			// URL brackets delimit IPv6 literals, but aren't part of the TLS server name.
			Some(url::Host::Ipv6(ip)) => crate::tls::server_name(&ip.to_string())?,
			_ => crate::tls::server_name(&host)?,
		}
	}

	tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting via WebSocket");

	let session = match (needs_tls, tls_host_name, addr.addresses()) {
		(true, name, addrs) if name.is_some() || addrs.is_some() => {
			let candidates = match addrs {
				Some(addrs) => crate::resolve::Candidates::fixed(addrs.iter().copied()),
				None => crate::resolve::Candidates::resolve(
					url.host().ok_or(Error::MissingHostname)?,
					port,
					crate::connect::DEFAULT_RESOLUTION_DELAY,
				),
			};
			let name = name.unwrap_or(&host);
			crate::failover::race(candidates, crate::connect::DEFAULT_RACE, |addr| {
				let url = &url;
				async move {
					let stream = tokio::net::TcpStream::connect(addr).await?;
					let stats = qmux::tcp::adopt(&stream)?;
					connect_tls_override(tls, name, url, stream, stats, alpns, session).await
				}
			})
			.await?
		}
		_ => {
			// Most moq ALPNs can ride on any QMux draft (`&[]` lets the polyfill expand
			// to every version it knows). `qmux_versions_for` pins the few that the spec
			// restricts. qmux also offers the bare ALPNs (`qmux-02`, `qmux-01`,
			// `qmux-00`) by default so we still interop with relays that only know a
			// wire-format version.
			// The existing TLS config (which respects tls-disable-verify) for secure connections.
			let mut client = qmux::ws::Client::new()
				.with_protocols(alpns.iter().map(|&a| (a, qmux_versions_for(a))))
				.with_tls(Arc::new(tls.clone()))
				.with_session_config(session.config.clone());
			if let Some(ping) = session.ping {
				client = client.with_ping(ping);
			}
			client
				.connect(url.as_str())
				.await
				.map(crate::spawn_qmux)
				.map_err(Error::connect)?
		}
	};

	Ok(session)
}

/// Dial the URL address while using a different server name for the TLS layer.
async fn connect_tls_override(
	tls: &rustls::ClientConfig,
	tls_host_name: &str,
	url: &Url,
	stream: tokio::net::TcpStream,
	stats: Option<qmux::SharedSocketStats>,
	alpns: &[&str],
	session: &Session,
) -> Result<qmux::Session> {
	let mut request = url
		.as_str()
		.into_client_request()
		.map_err(|err| Error::BuildRequest(crate::error::message(err)))?;
	let protocols = supported_subprotocols(alpns).join(", ");
	request.headers_mut().insert(
		http::header::SEC_WEBSOCKET_PROTOCOL,
		http::HeaderValue::from_str(&protocols).map_err(|err| Error::ProtocolHeader(crate::error::message(err)))?,
	);

	// URL brackets delimit IPv6 literals, but aren't part of the TLS server name.
	let bare = tls_host_name.trim_start_matches('[').trim_end_matches(']');
	let name = rustls::pki_types::ServerName::try_from(bare.to_string())
		.map_err(|_| Error::BuildRequest(format!("invalid TLS host name: {tls_host_name}")))?;
	let mut stream = tokio_rustls::TlsConnector::from(Arc::new(tls.clone()))
		.connect(name, stream)
		.await
		.map_err(|err| Error::WebSocketConnect(crate::error::message(err)))?;
	let negotiated = upgrade(&mut stream, &request).await?;

	let mut upgraded = qmux::ws::Upgraded::new(stream, &negotiated).with_session_config(session.config.clone());
	if let Some(ping) = session.ping {
		upgraded = upgraded.with_ping(ping);
	}
	if let Some(stats) = stats {
		upgraded = upgraded.with_socket_stats(stats);
	}
	upgraded.connect().await.map(crate::spawn_qmux).map_err(Error::connect)
}

/// The most response header bytes [`upgrade`] reads before giving up on the server.
const MAX_RESPONSE: usize = 16 * 1024;

/// Send the WebSocket upgrade `request` on `stream` and read the 101 that answers it,
/// returning the subprotocol the server chose from those the request offered.
///
/// The response is read a byte at a time so nothing past it is consumed: the server may
/// send QMux frames right behind its 101, and those belong to the session.
async fn upgrade<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, request: &http::Request<()>) -> Result<String> {
	let key = request
		.headers()
		.get(http::header::SEC_WEBSOCKET_KEY)
		.expect("a client request carries its key")
		.clone();
	let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
	let mut head = format!("GET {path} HTTP/1.1\r\n").into_bytes();
	for (name, value) in request.headers() {
		head.extend_from_slice(name.as_str().as_bytes());
		head.extend_from_slice(b": ");
		head.extend_from_slice(value.as_bytes());
		head.extend_from_slice(b"\r\n");
	}
	head.extend_from_slice(b"\r\n");
	stream.write_all(&head).await?;
	stream.flush().await?;

	let mut response = Vec::new();
	while !response.ends_with(b"\r\n\r\n") {
		if response.len() == MAX_RESPONSE {
			return Err(Error::WebSocketConnect("upgrade response headers too large".into()));
		}
		response.push(stream.read_u8().await?);
	}

	let mut headers = [httparse::EMPTY_HEADER; tungstenite::handshake::headers::MAX_HEADERS];
	let mut parsed = httparse::Response::new(&mut headers);
	parsed
		.parse(&response)
		.map_err(|err| Error::WebSocketConnect(format!("invalid upgrade response: {err}")))?;
	let status = parsed.code.unwrap_or_default();
	if status != 101 {
		return Err(Error::Connect {
			message: format!("upgrade refused with HTTP {status}"),
			status: Some(status),
		});
	}
	let invalid = |reason: &str| Err(Error::WebSocketConnect(format!("invalid upgrade response: {reason}")));
	if parsed.version != Some(1) {
		return invalid("not HTTP/1.1");
	}
	let header = |name: http::header::HeaderName| {
		parsed
			.headers
			.iter()
			.find(|header| header.name.eq_ignore_ascii_case(name.as_str()))
			.and_then(|header| std::str::from_utf8(header.value).ok())
	};
	if !header(http::header::UPGRADE).is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket")) {
		return invalid("no Upgrade: websocket");
	}
	// `Connection` may arrive as several fields; the upgrade token can sit in any of them.
	let upgrades = parsed
		.headers
		.iter()
		.filter(|header| header.name.eq_ignore_ascii_case(http::header::CONNECTION.as_str()))
		.filter_map(|header| std::str::from_utf8(header.value).ok())
		.flat_map(|value| value.split(','))
		.any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
	if !upgrades {
		return invalid("no Connection: upgrade");
	}
	let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
	if header(http::header::SEC_WEBSOCKET_ACCEPT) != Some(accept.as_str()) {
		return invalid("wrong accept key");
	}

	// The subprotocol pairs the QMux draft with the moq version, so one the request never
	// offered could pair them in a way we refuse, such as moqt-22 over qmux-00.
	let offered = request
		.headers()
		.get(http::header::SEC_WEBSOCKET_PROTOCOL)
		.and_then(|value| value.to_str().ok())
		.unwrap_or_default();
	match header(http::header::SEC_WEBSOCKET_PROTOCOL).map(str::trim) {
		Some(protocol) if offered.split(',').any(|offer| offer.trim() == protocol) => Ok(protocol.to_string()),
		Some(_) => invalid("subprotocol was not offered"),
		None => invalid("no subprotocol"),
	}
}

/// The QMux drafts a moq ALPN is allowed to ride on, for `qmux::ws::Client::with_protocols`.
///
/// moq-transport-18 and newer require qmux-01, so we never pair them with qmux-00.
/// This mirrors the policy in `js/net`'s `connect.ts`. Every other ALPN returns
/// `&[]`, which qmux expands to every draft it knows about.
const QMUX01_ONLY_ALPNS: &[&str] = &["moqt-18", "moqt-20", "moqt-22", "moqt-23"];

fn qmux_versions_for(alpn: &str) -> &'static [qmux::Version] {
	if QMUX01_ONLY_ALPNS.contains(&alpn) {
		&[qmux::Version::QMux01]
	} else {
		&[]
	}
}

impl Error {
	pub(crate) fn connect_error(&self) -> Option<crate::ConnectError> {
		match self {
			Self::ConnectRejected(err) => Some(*err),
			Self::Failover(failures) => failures.iter().find_map(|failure| failure.error.connect_error()),
			// qmux surfaces a non-101 WebSocket upgrade response as a status;
			// map an auth rejection (401/403) so the caller sees it as terminal.
			Self::Connect {
				status: Some(status), ..
			} => crate::ConnectError::from_status_u16(*status),
			_ => None,
		}
	}

	/// The HTTP status the server answered the upgrade with, if it answered with one at all.
	///
	/// qmux surfaces a non-101 WebSocket upgrade response as `Http(status)`. See
	/// [`crate::Error::status`].
	pub(crate) fn status(&self) -> Option<u16> {
		match self {
			Self::Connect { status, .. } => *status,
			Self::Failover(failures) => {
				let mut settled = None;
				for failure in failures {
					match failure.error.status() {
						Some(status) if !crate::error::status_retryable(status) => settled = Some(status),
						_ => return None,
					}
				}
				settled
			}
			_ => None,
		}
	}
}

/// Listens for incoming WebSocket connections on a TCP port.
///
/// Assign to [`crate::server::Config::websocket`] to accept WebSocket connections
/// alongside QUIC connections on a separate port.
pub struct Listener {
	listener: tokio::net::TcpListener,
	/// The subprotocols [`with_protocols`](Self::with_protocols) named, or `None` to accept
	/// the versions of the [`crate::Server`] it joins (every default ALPN on its own).
	protocols: Option<Vec<String>>,
	health: crate::accept::Health,
	/// The settings each accepted qmux session starts with.
	session: qmux::Config,
}

impl Listener {
	/// Bind a listener to the given address, accepting the versions of the [`crate::Server`]
	/// it joins, or every default moq ALPN on its own.
	pub async fn bind(addr: net::SocketAddr) -> Result<Self> {
		crate::runtime::scope(async move {
			let listener = tokio::net::TcpListener::bind(addr).await?;
			Ok(Self {
				listener,
				protocols: None,
				health: crate::accept::Health::new("websocket"),
				session: crate::qmux_default(),
			})
		})
		.await
	}

	/// Accept only the given moq ALPNs, in preference order.
	pub fn with_protocols<I, S>(mut self, protocols: I) -> Result<Self>
	where
		I: IntoIterator<Item = S>,
		S: AsRef<str>,
	{
		let alpns: Vec<String> = protocols
			.into_iter()
			.map(|protocol| protocol.as_ref().to_owned())
			.collect();
		let refs: Vec<&str> = alpns.iter().map(String::as_str).collect();
		let protocols = supported_subprotocols(&refs);
		for protocol in &protocols {
			http::HeaderValue::from_str(protocol).map_err(|err| Error::ProtocolHeader(crate::error::message(err)))?;
		}
		self.protocols = Some(protocols);
		Ok(self)
	}

	/// Accept `versions`, a [`crate::Server`]'s `listen.version`, unless
	/// [`with_protocols`](Self::with_protocols) already named the subprotocols.
	pub(crate) fn with_versions(mut self, versions: &moq_net::Versions) -> Self {
		if self.protocols.is_none() {
			self.protocols = Some(supported_subprotocols(&versions.alpns()));
		}
		self
	}

	/// Open each accepted session with `quic`'s windows and stream count, the `[quic]`
	/// section, rather than its defaults. A [`crate::Server`] applies its own.
	pub fn with_quic(mut self, quic: &crate::quic::Resolved) -> Self {
		self.session = crate::qmux_config(quic);
		self
	}

	/// The local address the listener is bound to.
	pub fn local_addr(&self) -> Result<net::SocketAddr> {
		Ok(self.listener.local_addr()?)
	}

	/// A live handle to this listener's accept-loop health, for an embedder that
	/// publishes it (see [`crate::accept`]).
	pub fn accept_health(&self) -> crate::accept::Health {
		self.health.clone()
	}

	/// Accept the next connection, performing the WebSocket upgrade and qmux handshake.
	#[cfg(test)]
	pub(crate) async fn accept(&self) -> Result<qmux::Session> {
		crate::runtime::scope(async move { self.accept_with_url().await.map(|(session, _, _)| session) }).await
	}

	/// Accept the next connection and retain the WebSocket request URL, the chosen
	/// sub-protocol, and the peer's address.
	#[cfg(test)]
	pub(crate) async fn accept_with_url(&self) -> Result<(qmux::Session, Url, Accepted)> {
		self.accept_pending().await.await
	}

	/// Accept a socket and return its independently driven WebSocket upgrade, so a
	/// peer that stalls mid-upgrade holds up only itself.
	pub(crate) async fn accept_pending(
		&self,
	) -> impl Future<Output = Result<(qmux::Session, Url, Accepted)>> + Send + use<> {
		let (stream, stats, addr) = self.accept_socket().await;
		tracing::debug!(%addr, "accepted WebSocket TCP connection");

		let accepted = Arc::new(Mutex::new(None::<(String, Url)>));
		let accepted_callback = accepted.clone();
		let protocols = self
			.protocols
			.clone()
			.unwrap_or_else(|| supported_subprotocols(moq_net::ALPNS));
		let session = self.session.clone();
		#[expect(
			clippy::result_large_err,
			reason = "the error type is tungstenite's handshake response, not ours"
		)]
		let callback = move |request: &tungstenite::handshake::server::Request,
		               mut response: tungstenite::handshake::server::Response|
		      -> std::result::Result<_, tungstenite::handshake::server::ErrorResponse> {
			let offered: Vec<_> = request
				.headers()
				.get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
				.iter()
				.filter_map(|value| value.to_str().ok())
				.flat_map(|value| value.split(','))
				.map(str::trim)
				.filter(|value| !value.is_empty())
				.collect();
			let Some(protocol) = select_subprotocol(&offered, &protocols) else {
				return Err(http::Response::builder()
					.status(http::StatusCode::BAD_REQUEST)
					.body(Some("no supported protocol".to_string()))
					.expect("valid rejection response"));
			};
			let Some(url) = websocket_request_url(request) else {
				return Err(http::Response::builder()
					.status(http::StatusCode::BAD_REQUEST)
					.body(Some("invalid request URL".to_string()))
					.expect("valid rejection response"));
			};

			response.headers_mut().insert(
				http::header::SEC_WEBSOCKET_PROTOCOL,
				http::HeaderValue::from_str(protocol).expect("protocol validated at bind"),
			);
			*accepted_callback.lock().unwrap() = Some((protocol.to_string(), url));
			Ok(response)
		};

		async move {
			// The client waits for the 101 before it sends a frame, so the handshake reads
			// nothing past the request and the stream underneath holds only frames.
			let stream = tokio_tungstenite::accept_hdr_async(stream, callback)
				.await
				.map_err(|err| Error::Accept(crate::error::message(err)))?
				.into_inner();
			let (protocol, url) = accepted
				.lock()
				.unwrap()
				.take()
				.expect("successful upgrade selected a protocol");
			let mut upgraded = qmux::ws::Upgraded::new(stream, &protocol)
				.with_ping(heartbeat(&session, &protocol))
				.with_session_config(session);
			if let Some(stats) = stats {
				upgraded = upgraded.with_socket_stats(stats);
			}
			let session = upgraded.accept().await.map(crate::spawn_qmux).map_err(Error::accept)?;
			Ok((session, url, Accepted { remote: addr, protocol }))
		}
	}

	/// The `accept(2)` half: keep asking until a connection comes back, prepared to carry
	/// a session.
	async fn accept_socket(&self) -> (tokio::net::TcpStream, Option<qmux::SharedSocketStats>, net::SocketAddr) {
		loop {
			match self.listener.accept().await {
				Ok((stream, addr)) => {
					// Only a reset socket refuses it.
					let stats = match qmux::tcp::adopt(&stream) {
						Ok(stats) => stats,
						Err(err) => {
							tracing::debug!(%addr, %err, "dropped a connection that refused TCP_NODELAY");
							continue;
						}
					};
					self.health.accepted();
					return (stream, stats, addr);
				}
				Err(err) => {
					if let Some(delay) = self.health.failed(&err) {
						kio::clock::sleep(delay).await;
					}
				}
			}
		}
	}
}

/// What the upgrade learned about the peer, beside the session and URL.
pub(crate) struct Accepted {
	/// The peer's socket address.
	pub remote: net::SocketAddr,
	/// The sub-protocol the upgrade selected.
	pub protocol: String,
}

/// The first supported subprotocol the client offered. One that offers none names no QMux
/// version, so there is no wire format to speak.
fn select_subprotocol<'a>(offered: &[&str], supported: &'a [String]) -> Option<&'a str> {
	supported
		.iter()
		.find(|protocol| offered.contains(&protocol.as_str()))
		.map(String::as_str)
}

/// Reconstruct the client request URL from an absolute URI or the HTTP Host header.
fn websocket_request_url(request: &tungstenite::handshake::server::Request) -> Option<Url> {
	let uri = request.uri();
	if uri.scheme().is_some() && uri.authority().is_some() {
		return Url::parse(&uri.to_string()).ok();
	}

	let host = request.headers().get(http::header::HOST)?.to_str().ok()?;
	Url::parse(&format!("ws://{host}{uri}")).ok()
}

/// WebSocket subprotocols accepted for the given MoQ ALPNs, in preference order.
fn supported_subprotocols(alpns: &[&str]) -> Vec<String> {
	let mut protocols = Vec::new();
	for &alpn in alpns {
		let versions = qmux_versions_for(alpn);
		let versions = if versions.is_empty() {
			qmux::Version::ALL
		} else {
			versions
		};
		protocols.extend(
			versions
				.iter()
				.copied()
				.map(|version| format!("{}{alpn}", version.prefix())),
		);
	}
	protocols.extend(qmux::Version::ALL.iter().map(|version| version.alpn().to_string()));
	protocols
}

#[cfg(test)]
mod tests {
	use super::*;
	use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

	/// A `[quic]` keep-alive raises an accepted session's QMux idle timeout to its hard limit,
	/// rounded up to whole milliseconds. The heartbeat then waits a ping interval past it on a
	/// version that probes, even at the default, and keeps its default deadline on qmux-00,
	/// which cannot.
	#[test]
	fn accepted_timers_follow_the_keep_alive() {
		let secs = |secs: u64| std::time::Duration::from_secs(secs);
		let default = qmux::ws::Ping::default();
		let quic = crate::quic::Config {
			idle_timeout: Some(secs(60).into()),
			keep_alive_soft: Some(secs(35).into()),
			keep_alive_hard: Some((secs(45) + std::time::Duration::from_micros(500)).into()),
			..Default::default()
		};
		let session = crate::qmux_config(&quic.resolve());
		assert_eq!(session.idle_timeout, Some(std::time::Duration::from_millis(45_001)));
		for probes in ["qmux-02.moq-lite-05", "qmux-01.moq-lite-05", "qmux-01"] {
			assert_eq!(
				heartbeat(&session, probes).timeout,
				std::time::Duration::from_millis(45_001) + default.interval,
				"{probes}"
			);
		}
		assert_eq!(heartbeat(&session, "qmux-00.moq-lite-05").timeout, default.timeout);

		// Without a keep-alive the QMux idle timeout equals the default deadline, and still gets
		// the margin, so the two never race.
		let unprobed = crate::qmux_config(&crate::quic::Resolved::default());
		assert_eq!(unprobed.idle_timeout, Some(default.timeout));
		assert_eq!(
			heartbeat(&unprobed, "qmux-02.moq-lite-05").timeout,
			default.timeout + default.interval
		);
	}

	#[test]
	fn subprotocol_selection_requires_an_offer() {
		let supported = vec!["qmux-01.moq-lite-05".to_string()];
		assert_eq!(select_subprotocol(&[], &supported), None);
		assert_eq!(
			select_subprotocol(&["qmux-01.moq-lite-05"], &supported),
			Some("qmux-01.moq-lite-05")
		);
		assert_eq!(select_subprotocol(&["webtransport"], &supported), None);
	}

	/// The kernel measured a connected socket during its handshake, so its RTT is readable
	/// from the capture, which is what lets the Probe capability be decided at SETUP.
	#[cfg(any(target_os = "linux", target_os = "macos"))]
	#[tokio::test]
	async fn captured_socket_reports_rtt_immediately() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
			.await
			.unwrap();
		let (accepted, _) = listener.accept().await.unwrap();
		let SocketStats(stats) = SocketStats::new(&accepted).expect("captured");
		assert!(
			stats.rtt().is_some(),
			"a connected TCP socket must report an RTT immediately"
		);
	}

	/// A client offering no subprotocol names no QMux version, so the upgrade is refused
	/// rather than falling back to the retired `webtransport` wire format.
	#[tokio::test]
	async fn listener_refuses_a_client_without_subprotocol() {
		let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = listener.local_addr().unwrap();
		let accepted = tokio::spawn(async move { listener.accept_with_url().await });

		let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
		let err = tokio_tungstenite::client_async(format!("ws://{addr}/room"), stream)
			.await
			.unwrap_err();
		assert!(
			matches!(&err, tungstenite::Error::Http(response) if response.status() == http::StatusCode::BAD_REQUEST),
			"got {err:?}"
		);
		assert!(accepted.await.unwrap().is_err());
	}

	#[tokio::test]
	async fn listener_prepares_sockets() {
		let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = listener.local_addr().unwrap();
		let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
		let (stream, stats, _) = listener.accept_socket().await;
		assert!(stream.nodelay().unwrap());
		// The handle the session bounds the kernel's unsent queue through.
		assert_eq!(stats.is_some(), cfg!(any(target_os = "linux", target_os = "macos")));
	}

	#[tokio::test]
	async fn tls_host_name_override_dials_url_address() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("127.0.0.1", false, Some("relay.example")).await;
	}

	#[tokio::test]
	async fn fixed_addresses_keep_tls_name_and_request_host() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("relay.example", true, None).await;
	}

	#[tokio::test]
	async fn ipv6_literal() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("[::1]", false, None).await;
	}

	#[tokio::test]
	async fn ipv6_literal_fixed_addresses() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("[::1]", true, None).await;
	}

	#[tokio::test]
	async fn ipv6_tls_host_name_override() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("[::1]", false, Some("::1")).await;
	}

	/// Dial `wss://{url_host}` on loopback, optionally pinned to fixed addresses, and
	/// check the TLS name and HTTP `Host` the server sees.
	///
	/// Stays on the wall clock. A paused clock auto-advances while the real dial
	/// waits, so a timer on this path can fire before loopback delivers.
	async fn check_tls_authority(url_host: &str, fixed: bool, tls_name: Option<&str>) {
		let ipv6 = url_host.starts_with('[');
		let name = tls_name.unwrap_or(url_host.trim_start_matches('[').trim_end_matches(']'));
		// Clients send SNI only for DNS names, never for IP addresses.
		let expected_sni = name.parse::<net::IpAddr>().is_err().then_some(name);

		let rcgen::CertifiedKey { cert, signing_key } = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new([name.to_string()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();
		let cert = CertificateDer::from(cert);
		let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
		let provider = crate::crypto::provider();
		let server_tls = rustls::ServerConfig::builder_with_provider(provider.clone())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(vec![cert.clone()], key)
			.unwrap();

		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert).unwrap();
		let client_tls = rustls::ClientConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();

		let loopback = if ipv6 { "[::1]:0" } else { "127.0.0.1:0" };
		let listener = tokio::net::TcpListener::bind(loopback).await.unwrap();
		let addr = listener.local_addr().unwrap();
		let accepted = tokio::spawn(async move {
			let (stream, _) = listener.accept().await.unwrap();
			let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server_tls))
				.accept(stream)
				.await
				.unwrap();
			let server_name = tls.get_ref().1.server_name().map(str::to_string);
			let host = Arc::new(Mutex::new(None));
			let request_host = host.clone();
			let protocol = Arc::new(Mutex::new(None));
			let selected = protocol.clone();
			#[expect(
				clippy::result_large_err,
				reason = "the error type is tungstenite's handshake response, not ours"
			)]
			let callback = move |request: &tungstenite::handshake::server::Request,
			            mut response: tungstenite::handshake::server::Response| {
				*request_host.lock().unwrap() = request
					.headers()
					.get(http::header::HOST)
					.and_then(|value| value.to_str().ok())
					.map(str::to_string);
				if let Some(protocol) = request
					.headers()
					.get(http::header::SEC_WEBSOCKET_PROTOCOL)
					.and_then(|value| value.to_str().ok())
					.and_then(|value| value.split(',').next())
					.map(str::trim)
				{
					response.headers_mut().insert(
						http::header::SEC_WEBSOCKET_PROTOCOL,
						http::HeaderValue::from_str(protocol).unwrap(),
					);
					*selected.lock().unwrap() = Some(protocol.to_string());
				}
				Ok(response)
			};
			let tls = tokio_tungstenite::accept_hdr_async(tls, callback)
				.await
				.unwrap()
				.into_inner();
			let protocol = protocol.lock().unwrap().take().unwrap();
			// The client returns once QMux is established, so answer with its parameters.
			let (session, driver) = qmux::ws::Upgraded::new(tls, &protocol).accept().await.unwrap();
			tokio::spawn(driver);
			let host = host.lock().unwrap().take();
			(server_name, host, session)
		});

		let config = Config::default();
		let url = Url::parse(&format!("wss://{url_host}:{}/anon", addr.port())).unwrap();
		// A TCP-only race would select this silent TLS peer and strand the dial.
		let silent = tokio::net::TcpListener::bind(loopback).await.unwrap();
		let target = if fixed {
			crate::connect::Addr::pinned(url, [silent.local_addr().unwrap(), addr]).unwrap()
		} else {
			url.into()
		};
		let expected_host = format!("{url_host}:{}", addr.port());
		let session = connect(
			&config,
			&client_tls,
			tls_name,
			target,
			moq_net::ALPNS,
			&crate::qmux_default(),
		)
		.await
		.unwrap();
		drop(session);
		let (server_name, host, _session) = accepted.await.unwrap();
		assert_eq!(server_name.as_deref(), expected_sni);
		assert_eq!(host.as_deref(), Some(expected_host.as_str()));
	}

	/// A session [`accept`] upgrades, as the relay's own WebSocket listener does, starts at
	/// the `[quic]` windows its [`Options`] carry rather than the defaults.
	#[tokio::test]
	async fn an_upgraded_session_starts_at_the_options_windows() {
		const TIMEOUT: time::Duration = time::Duration::from_secs(10);

		let alpn = supported_subprotocols(moq_net::ALPNS).remove(0);
		let (server_ws, client_ws) = tokio::io::duplex(1 << 20);

		let quic = crate::quic::Config {
			receive_window: Some(moq_net::transport::MIN_RECEIVE_WINDOW * 2),
			stream_receive_window: Some(256 * 1024),
			..Default::default()
		};
		let admission = kuic_sock::admission::Admission::default();
		let mut options = Options::new(
			"ws://localhost/".parse().unwrap(),
			moq_net::Server::new().with_versions(moq_net::Versions::default()),
			admission.enter().unwrap(),
		);
		options.link.alpn = Some(alpn.clone());
		options.quic = quic.resolve();
		let server = tokio::spawn(accept_request(server_ws, options));

		let (session, driver) = qmux::ws::Upgraded::new(client_ws, &alpn).connect().await.unwrap();
		tokio::spawn(driver);
		// Runs until aborted: its driver sends SETUP, and ending it would cancel the request.
		let client = tokio::spawn(async move {
			let client = moq_net::Client::new().with_versions(moq_net::Versions::default());
			let (_session, driver) = client.connect(moq_net::clock::Instant::now(), session).await?;
			moq_net::clock::run(driver).await;
			moq_net::Result::Ok(())
		});

		let request = kio::clock::timeout(TIMEOUT, server)
			.await
			.expect("accept timeout")
			.expect("accept task")
			.expect("accept");
		let window = request.qmux_window();
		assert_eq!(
			window.connection,
			std::num::NonZeroU64::new(moq_net::transport::MIN_RECEIVE_WINDOW * 2)
		);
		assert_eq!(window.stream, 256 * 1024);
		client.abort();
	}

	/// IO that is not `Send`, like a thread-per-core worker's socket.
	struct Pinned(tokio::io::DuplexStream, std::marker::PhantomData<std::rc::Rc<()>>);

	impl AsyncRead for Pinned {
		fn poll_read(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
			buf: &mut tokio::io::ReadBuf<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
		}
	}

	impl AsyncWrite for Pinned {
		fn poll_write(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
			buf: &[u8],
		) -> std::task::Poll<std::io::Result<usize>> {
			std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
		}

		fn poll_flush(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_flush(cx)
		}

		fn poll_shutdown(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
		}
	}

	/// A worker runs the driver on its own task set over IO that is not `Send`, while
	/// SETUP and admission go on on the shared runtime.
	#[tokio::test]
	async fn a_local_driver_serves_a_shared_setup() {
		const TIMEOUT: time::Duration = time::Duration::from_secs(10);

		let alpn = supported_subprotocols(moq_net::ALPNS).remove(0);
		let (server_ws, client_ws) = tokio::io::duplex(1 << 20);
		let admission = kuic_sock::admission::Admission::default();
		let mut options = Options::new(
			"ws://localhost/room".parse().unwrap(),
			moq_net::Server::new().with_versions(moq_net::Versions::default()),
			admission.enter().unwrap(),
		);
		options.link.alpn = Some(alpn.clone());

		// Runs until aborted: its driver sends SETUP, and ending it would cancel the request.
		let client = tokio::spawn(async move {
			let (session, driver) = qmux::ws::Upgraded::new(client_ws, &alpn).connect().await.unwrap();
			tokio::spawn(driver);
			let client = moq_net::Client::new().with_versions(moq_net::Versions::default());
			let (_session, driver) = client.connect(moq_net::clock::Instant::now(), session).await.unwrap();
			moq_net::clock::run(driver).await;
		});

		let worker = tokio::task::LocalSet::new();
		let io = Pinned(server_ws, std::marker::PhantomData);
		let (setup, driver) = worker.run_until(accept(io, options)).await.expect("QMux established");
		worker.spawn_local(driver);
		let read = tokio::spawn(setup.read());
		let request = kio::clock::timeout(TIMEOUT, worker.run_until(read))
			.await
			.expect("accept timeout")
			.expect("read task")
			.expect("SETUP");
		assert_eq!(request.transport(), crate::Transport::WebSocket);
		assert_eq!(request.path(), "/room");
		client.abort();
	}

	/// Answer an upgrade offering only `qmux-01.moqt-22` with `response`, followed by
	/// `trailer`, and return what [`upgrade`] made of it plus the bytes left on the stream.
	async fn check_upgrade(response: impl Fn(&str) -> String, trailer: &[u8]) -> (Result<String>, Vec<u8>) {
		let (result, rest, _) = check_upgrade_request(response, trailer).await;
		(result, rest)
	}

	/// [`check_upgrade`], also returning the request head [`upgrade`] wrote.
	async fn check_upgrade_request(
		response: impl Fn(&str) -> String,
		trailer: &[u8],
	) -> (Result<String>, Vec<u8>, String) {
		let mut request = "ws://relay.example/room?jwt=token".into_client_request().unwrap();
		request.headers_mut().insert(
			http::header::SEC_WEBSOCKET_PROTOCOL,
			http::HeaderValue::from_static("qmux-01.moqt-22"),
		);
		let key = request.headers()[http::header::SEC_WEBSOCKET_KEY].clone();
		let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());

		let (mut client, mut server) = tokio::io::duplex(1 << 16);
		server.write_all(response(&accept).as_bytes()).await.unwrap();
		server.write_all(trailer).await.unwrap();
		let result = upgrade(&mut client, &request).await;
		let mut rest = vec![0; trailer.len()];
		client.read_exact(&mut rest).await.unwrap();
		drop(client);
		let mut head = String::new();
		server.read_to_string(&mut head).await.unwrap();
		(result, rest, head)
	}

	fn switching(accept: &str, protocol: &str) -> String {
		format!(
			"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: {protocol}\r\n\r\n"
		)
	}

	#[tokio::test]
	async fn upgrade_leaves_frames_behind_the_101() {
		let (result, rest) = check_upgrade(|accept| switching(accept, "qmux-01.moqt-22"), b"frames").await;
		assert_eq!(result.unwrap(), "qmux-01.moqt-22");
		assert_eq!(rest, b"frames");
	}

	#[tokio::test]
	async fn upgrade_requests_the_path_and_query() {
		let (result, _, head) = check_upgrade_request(|accept| switching(accept, "qmux-01.moqt-22"), b"").await;
		result.unwrap();
		assert!(head.starts_with("GET /room?jwt=token HTTP/1.1\r\n"), "{head}");
	}

	#[tokio::test]
	async fn upgrade_finds_the_token_in_a_later_connection_field() {
		let (result, _) = check_upgrade(
			|accept| {
				switching(accept, "qmux-01.moqt-22")
					.replace("Connection: Upgrade", "Connection: keep-alive\r\nConnection: Upgrade")
			},
			b"",
		)
		.await;
		assert_eq!(result.unwrap(), "qmux-01.moqt-22");
	}

	#[tokio::test]
	async fn upgrade_refuses_an_unoffered_subprotocol() {
		let (result, _) = check_upgrade(|accept| switching(accept, "qmux-00.moqt-22"), b"").await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn upgrade_refuses_a_missing_subprotocol() {
		let (result, _) = check_upgrade(
			|accept| {
				format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")
			},
			b"",
		)
		.await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn upgrade_refuses_a_101_that_is_not_a_websocket() {
		let (result, _) = check_upgrade(
			|accept| switching(accept, "qmux-01.moqt-22").replace("Upgrade: websocket", "Upgrade: h2c"),
			b"",
		)
		.await;
		assert!(result.is_err());
	}

	#[test]
	fn moqt_18_and_newer_pin_to_qmux01() {
		// The literals in `qmux_versions_for` must stay the IETF draft ALPNs;
		// otherwise the pin silently stops matching.
		let drafts: Vec<_> = [
			"moq-transport-18",
			"moq-transport-20",
			"moq-transport-22",
			"moq-transport-23",
		]
		.into_iter()
		.map(|name| name.parse::<moq_net::Version>().unwrap().alpn())
		.collect();
		assert_eq!(QMUX01_ONLY_ALPNS, drafts);
		for &alpn in QMUX01_ONLY_ALPNS {
			assert_eq!(qmux_versions_for(alpn), &[qmux::Version::QMux01]);
		}

		// Everything else stays unrestricted (qmux expands `&[]` to all drafts).
		for &alpn in moq_net::ALPNS {
			if !QMUX01_ONLY_ALPNS.contains(&alpn) {
				assert!(qmux_versions_for(alpn).is_empty(), "{alpn} should not be pinned");
			}
		}
	}
}

#[cfg(test)]
mod legacy_tests {
	use super::*;
	#[derive(usage_rs::Cli)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(settings)]
	struct Cli {
		#[usage(flatten)]
		websocket: Config,
	}

	fn parse(args: &[&str]) -> Config {
		let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
		Cli::parse_from(&argv).unwrap().websocket
	}

	/// The released env vars have hidden flags of their own, so they are recognized
	/// and reported rather than silently ignored.
	#[test]
	fn released_spellings_are_reported_not_applied() {
		let config = parse(&["--websocket-enabled=false", "--websocket-delay", "1s"]);
		let resolved = config.resolve();
		assert!(resolved.enabled, "the released spelling must not turn it off");
		assert_eq!(resolved.delay, DEFAULT_DELAY);

		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("--websocket-enabled / MOQ_CLIENT_WEBSOCKET_ENABLED -> --connect-websocket-enabled"),
			"{reported}"
		);
		assert!(reported.contains("--websocket-delay"), "{reported}");
	}

	#[test]
	fn canonical_spellings_apply() {
		let config = parse(&["--connect-websocket-enabled=false", "--connect-websocket-delay", "2s"]);
		assert!(config.deprecated().is_empty());
		let resolved = config.resolve();
		assert!(!resolved.enabled);
		assert_eq!(resolved.delay, time::Duration::from_secs(2));

		let config = parse(&["--connect-websocket-idle-timeout", "none"]);
		assert_eq!(config.resolve().idle_timeout, None);

		// Neither given: the parser resolves to the typed defaults.
		let config = parse(&[]);
		assert_eq!(config.resolve().delay, DEFAULT_DELAY);
		assert_eq!(config.resolve().idle_timeout, Some(DEFAULT_IDLE_TIMEOUT));
	}
}

#[cfg(test)]
mod duration_tests {
	use super::*;
	crate::cli::duration::test_config_duration!(
		delay_set_in_code_beats_parser_default,
		Config,
		delay,
		"--connect-websocket-delay",
		|c: &Config| c.resolve().delay,
		|d| d
	);
}

#[cfg(test)]
mod timeout_tests {
	use super::*;
	use futures::FutureExt;
	use moq_net::transport::poll::Session as _;

	/// A peer that upgrades but never sends its QMux parameters is refused at the accept's own
	/// deadline, not QMux's longer handshake timeout.
	#[tokio::test(start_paused = true)]
	async fn silent_qmux_peer_is_refused_at_the_deadline() {
		const ALPN: &str = "qmux-01.moq-lite-06";
		let admission = kuic_sock::admission::Admission::default();
		let timeout = time::Duration::from_secs(1);
		let mut options = Options::new(
			"ws://localhost/".parse().unwrap(),
			moq_net::Server::new().with_timeout(Some(timeout)),
			admission.enter().unwrap(),
		);
		options.link.alpn = Some(ALPN.into());
		let (server, _peer) = tokio::io::duplex(4096);
		let start = kio::clock::now();
		let result = accept(server, options).await;
		assert!(
			matches!(result, Err(crate::Error::MoqNet(moq_net::Error::Timeout))),
			"accept outcome: {:?}",
			result.map(|_| ())
		);
		assert_eq!(start.elapsed(), timeout);
	}

	#[tokio::test(start_paused = true)]
	async fn the_servers_timeout_bounds_setup() {
		const ALPN: &str = "qmux-01.moq-lite-06";
		let short = time::Duration::from_secs(1);
		for (timeout, expires) in [(Some(short), true), (None, false)] {
			let admission = kuic_sock::admission::Admission::default();
			let mut options = Options::new(
				"ws://localhost/".parse().unwrap(),
				moq_net::Server::new().with_timeout(timeout),
				admission.enter().unwrap(),
			);
			options.link.alpn = Some(ALPN.into());
			// Complete QMux over an in-memory WebSocket, then withhold MoQ SETUP.
			// A silent transport would expire QMux's own parameter deadline first.
			let (server, peer) = tokio::io::duplex(4096);
			// Each end waits for the other's QMux parameters.
			let (peer, accepted) = tokio::join!(qmux::ws::Upgraded::new(peer, ALPN).connect(), accept(server, options));
			let peer = crate::spawn_qmux(peer.unwrap());
			let (setup, driver) = accepted.expect("QMux established");
			tokio::spawn(driver);
			let _stream = kio::wait(|waiter| peer.poll_open_bi(waiter, Default::default()))
				.await
				.unwrap();
			let mut read = Box::pin(setup.read());
			// Step a second at a time so QMux keep-alives flow as on a live link: one jump
			// past their 30s deadline would close the session without a ping.
			let mut result = None;
			for _ in 0..timeout.unwrap_or(crate::listen::DEFAULT_TIMEOUT).as_secs() {
				tokio::time::advance(time::Duration::from_secs(1)).await;
				result = read.as_mut().now_or_never();
				if result.is_some() {
					break;
				}
			}
			if expires {
				assert!(
					matches!(result, Some(Err(crate::Error::MoqNet(moq_net::Error::Timeout)))),
					"accept outcome: {:?}",
					result.map(|outcome| outcome.map(|_| ()))
				);
			} else {
				assert!(result.is_none(), "no timeout must keep waiting for SETUP");
			}
		}
	}
}

#[cfg(test)]
mod idle_timeout_tests {
	use super::*;
	use futures::StreamExt;

	/// Read a QUIC varint off the front of `buf`.
	fn varint(buf: &mut &[u8]) -> u64 {
		let len = 1 << (buf[0] >> 6);
		let mut value = u64::from(buf[0] & 0x3f);
		for &byte in &buf[1..len] {
			value = (value << 8) | u64::from(byte);
		}
		*buf = &buf[len..];
		value
	}

	/// The `max_idle_timeout` a dial with `config` advertises, read off the wire: its first
	/// QMux record leads with `QX_TRANSPORT_PARAMETERS`, absent meaning zero (off).
	async fn advertised(config: Config) -> u64 {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let server = tokio::spawn(async move {
			let (stream, _) = listener.accept().await.unwrap();
			#[expect(
				clippy::result_large_err,
				reason = "the error type is tungstenite's handshake response, not ours"
			)]
			let callback = |request: &tungstenite::handshake::server::Request,
			       mut response: tungstenite::handshake::server::Response| {
				// A record-framed draft, the ones that negotiate an idle timeout.
				let protocol = request
					.headers()
					.get(http::header::SEC_WEBSOCKET_PROTOCOL)
					.and_then(|value| value.to_str().ok())
					.and_then(|value| value.split(',').map(str::trim).find(|p| !p.starts_with("qmux-00")))
					.unwrap()
					.to_string();
				response.headers_mut().insert(
					http::header::SEC_WEBSOCKET_PROTOCOL,
					http::HeaderValue::from_str(&protocol).unwrap(),
				);
				Ok(response)
			};
			let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback).await.unwrap();
			let record = loop {
				match ws.next().await.unwrap().unwrap() {
					tungstenite::Message::Binary(record) => break record,
					_ => continue,
				}
			};
			let mut buf = &record[..];
			assert_eq!(
				varint(&mut buf),
				0x3f5153300d0a0d0a,
				"first frame is QX_TRANSPORT_PARAMETERS"
			);
			let len = varint(&mut buf) as usize;
			let mut params = &buf[..len];
			while !params.is_empty() {
				let id = varint(&mut params);
				let len = varint(&mut params) as usize;
				let mut value = &params[..len];
				params = &params[len..];
				if id == 0x01 {
					return varint(&mut value);
				}
			}
			0
		});

		let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
		let tls = crate::tls::Connect::default().build().unwrap();
		let client = tokio::spawn(async move {
			let _ = connect(&config, &tls, None, url.into(), moq_net::ALPNS, &crate::qmux_default()).await;
		});
		let advertised = server.await.unwrap();
		client.abort();
		advertised
	}

	/// A direct dial names its transport, so it skips the head start a race gives QUIC.
	#[tokio::test]
	async fn a_direct_dial_skips_the_head_start() {
		kio::clock::host_time(); // real sockets over loopback
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let config = Config {
			delay: Some(time::Duration::from_secs(60).into()),
			..Default::default()
		};
		let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
		let tls = crate::tls::Connect::default().build().unwrap();
		let client = tokio::spawn(async move {
			let _ = connect(&config, &tls, None, url.into(), moq_net::ALPNS, &crate::qmux_default()).await;
		});
		kio::clock::timeout(time::Duration::from_secs(5), listener.accept())
			.await
			.expect("the dial waited out the head start")
			.unwrap();
		client.abort();
	}

	/// The dial carries `idle_timeout` into QMux: unset is the 30s default, and zero is off.
	#[tokio::test]
	async fn the_idle_timeout_reaches_the_wire() {
		kio::clock::host_time(); // real sockets over loopback
		let delay = Some(time::Duration::ZERO.into());
		assert_eq!(
			advertised(Config {
				delay,
				..Default::default()
			})
			.await,
			30_000
		);
		let idle_timeout = Some(time::Duration::from_secs(12).into());
		assert_eq!(
			advertised(Config {
				delay,
				idle_timeout,
				..Default::default()
			})
			.await,
			12_000
		);
		let idle_timeout = Some(crate::cli::Bound::NONE);
		assert_eq!(
			advertised(Config {
				delay,
				idle_timeout,
				..Default::default()
			})
			.await,
			0
		);
	}

	/// The WebSocket Ping follows the idle timeout, so turning it off leaves a
	/// quiet session silent.
	#[test]
	fn the_ping_follows_the_idle_timeout() {
		let session = crate::qmux_default();
		let ping = Config::default().resolve().session(&session).ping.unwrap();
		assert_eq!(
			(ping.interval, ping.timeout),
			(time::Duration::from_secs(5), time::Duration::from_secs(30))
		);

		let off = Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		let session = off.resolve().session(&session);
		assert_eq!(session.config.idle_timeout, None);
		assert!(session.ping.is_none());
	}

	/// A keep-alive raises a dialed session's idle timeout and ping deadline to its `hard`, rounded
	/// up to whole milliseconds, as an accepted session's, never lowers it, and leaves off alone.
	#[test]
	fn a_keep_alive_raises_the_dialed_idle_timeout() {
		let secs = time::Duration::from_secs;
		let keep_alive = |hard| Some(moq_net::transport::KeepAlive::new(secs(2), hard).unwrap());
		let session = crate::qmux_default();
		let hard = secs(45) + time::Duration::from_micros(500);
		let raised = dialed(Config::default(), keep_alive(hard)).resolve().session(&session);
		assert_eq!(raised.config.idle_timeout, Some(time::Duration::from_millis(45_001)));
		assert_eq!(raised.ping.unwrap().timeout, time::Duration::from_millis(45_001));
		let kept = dialed(Config::default(), keep_alive(secs(10))).resolve();
		assert_eq!(kept.idle_timeout, Some(secs(30)));
		let off = Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		assert_eq!(dialed(off, keep_alive(hard)).resolve().idle_timeout, None);
	}

	/// IO that counts the bytes written through it.
	struct Counted(tokio::io::DuplexStream, Arc<std::sync::atomic::AtomicUsize>);

	impl AsyncRead for Counted {
		fn poll_read(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
			buf: &mut tokio::io::ReadBuf<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
		}
	}

	impl AsyncWrite for Counted {
		fn poll_write(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
			buf: &[u8],
		) -> std::task::Poll<std::io::Result<usize>> {
			let written = std::task::ready!(std::pin::Pin::new(&mut self.0).poll_write(cx, buf))?;
			self.1.fetch_add(written, std::sync::atomic::Ordering::Relaxed);
			std::task::Poll::Ready(Ok(written))
		}
		fn poll_flush(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_flush(cx)
		}
		fn poll_shutdown(
			mut self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<std::io::Result<()>> {
			std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
		}
	}

	/// Bytes a dialed session with `config` sends over two quiet minutes, against a server
	/// whose own idle timeout and probes are off.
	async fn quiet_bytes(config: Config) -> usize {
		const ALPN: &str = "qmux-02.moq-lite-06";
		let session = config.resolve().session(&crate::qmux_default());
		let (client_io, server_io) = tokio::io::duplex(1 << 16);
		let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let mut client =
			qmux::ws::Upgraded::new(Counted(client_io, sent.clone()), ALPN).with_session_config(session.config);
		if let Some(ping) = session.ping {
			client = client.with_ping(ping);
		}
		let mut quiet = crate::qmux_default();
		quiet.idle_timeout = None;
		quiet.rtt_interval = None;
		let server = qmux::ws::Upgraded::new(server_io, ALPN).with_session_config(quiet);
		let (client, server) = tokio::join!(client.connect(), server.accept());
		let (_client, client_driver) = client.unwrap();
		let (_server, server_driver) = server.unwrap();
		tokio::spawn(client_driver);
		tokio::spawn(server_driver);
		// Let the handshake's last frames settle before counting.
		tokio::time::advance(time::Duration::from_millis(1)).await;
		tokio::task::yield_now().await;
		let before = sent.load(std::sync::atomic::Ordering::Relaxed);
		for _ in 0..120 {
			tokio::time::advance(time::Duration::from_secs(1)).await;
			tokio::task::yield_now().await;
		}
		sent.load(std::sync::atomic::Ordering::Relaxed) - before
	}

	/// With the idle timeout off, a quiet session sends nothing at all: no QMux keep-alive,
	/// RTT probe, or WebSocket Ping. The default keeps pinging.
	#[tokio::test(start_paused = true)]
	async fn an_idle_timeout_off_leaves_a_quiet_session_silent() {
		assert!(quiet_bytes(Config::default()).await > 0);
		let off = Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		assert_eq!(quiet_bytes(off).await, 0);
	}

	#[test]
	fn an_idle_timeout_qmux_cannot_carry_is_refused() {
		for timeout in [
			time::Duration::ZERO,
			time::Duration::from_micros(999),
			time::Duration::from_millis(1 << 62),
		] {
			let config = Config {
				idle_timeout: Some(timeout.into()),
				..Default::default()
			};
			assert!(matches!(config.validate(), Err(Error::IdleTimeoutRange)));
		}
		let config = Config {
			idle_timeout: Some(time::Duration::from_millis(1).into()),
			..Default::default()
		};
		assert!(config.validate().is_ok());
	}
}
