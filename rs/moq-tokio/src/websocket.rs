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
//!
//! # Testing the move back to QUIC
//!
//! The first probe waits up to 10 seconds. A test over real sockets skips that wait with
//! `kio::clock::Manual` (`kio`'s `manual` feature):
//!
//! ```no_run
//! # use std::time::Duration;
//! # async fn test() {
//! // Before any endpoint, on a current-thread runtime such as `#[tokio::test]`.
//! let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
//!
//! // The fallback's head start would never pass on the still clock.
//! let mut config = moq_tokio::connect::Config::default();
//! config.websocket.delay = Some(Duration::ZERO.into());
//!
//! // Connect with only the WebSocket listener up, so the client falls back to it, then
//! // start the QUIC server on the same port number and make the first probe due.
//! clock.advance(Duration::from_secs(10)).unwrap();
//!
//! // From here QUIC's pacing and loss timers need the clock to follow the host's.
//! tokio::spawn(async move {
//!     loop {
//!         tokio::time::sleep(Duration::from_millis(1)).await;
//!         clock.advance(Duration::from_millis(1)).unwrap();
//!     }
//! });
//!
//! // Then wait on `Monitor::lifecycle_changed` for `Transport::WebTransport`.
//! # }
//! ```
//!
//! - Make the 10 second jump once, before the QUIC session exists: it would reach that
//!   session's idle timeout.
//! - Bound the test with `tokio::time::timeout`, which runs on the host's clock.
//!   `kio::clock::timeout` runs on the manual one.
//! - On a multi-thread runtime, also enable this crate's `test-support` feature in
//!   dev-dependencies. Otherwise QUIC runs on an I/O thread that reads the host's clock.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::{net, time};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, http};
use url::Url;

use crate::cli::Duration as CliDuration;
use crate::transport::LINKS;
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
	/// Capture `stream` for socket statistics and pacing, or `None` if duplication fails.
	pub fn new(stream: &tokio::net::TcpStream) -> Option<Self> {
		qmux::tcp::stats(stream).map(Self)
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
		// The subprotocol names the QMux version; an upgrade without one has no wire format.
		let alpn = options.link.alpn.as_deref().unwrap_or_default();
		let mut upgraded = qmux::ws::Upgraded::new(io, alpn).with_session_config(crate::qmux_config(&options.quic));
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
	///
	/// Fails for an upgrade that negotiated anything but MoQ.
	pub async fn read(self) -> crate::Result<crate::server::Request> {
		self.peer().await?.moq()
	}

	/// Like [`Self::read`], for an HTTP server that takes links too, whose subprotocol is
	/// `qmux-01.` and [`kixel_net::ALPN`].
	#[cfg(feature = "_kixel")]
	pub async fn read_peer(self) -> crate::Result<crate::server::Peer> {
		self.peer().await
	}

	async fn peer(self) -> crate::Result<crate::server::Peer> {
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
pub struct Driver<T>(qmux::Driver<qmux::ws::Transport<T>>);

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
	tokio::spawn(crate::runtime::boxed(driver));
	setup.read().await
}

/// Servers (host, port) where WebSocket won the race, so later dials skip QUIC's head start.
///
/// Both arms still race on those dials. The entry is provisional: a QUIC win or probe
/// clears it through [`forget`], since UDP gets through after all, and so does the end of
/// the WebSocket session that won, so a redial after an outage gives QUIC its head start.
static WEBSOCKET_WON: Mutex<Won> = Mutex::new(Won(VecDeque::new()));

/// The most servers [`WEBSOCKET_WON`] remembers, well above how many one process dials at once.
/// Forgetting one only costs its next dial QUIC's head start again.
const MAX_WON: usize = 256;

/// The servers of [`WEBSOCKET_WON`], the least recent win first.
struct Won(VecDeque<(String, u16)>);

impl Won {
	/// Record a win, forgetting the least recent one past [`MAX_WON`].
	fn insert(&mut self, key: (String, u16)) {
		self.remove(&key);
		if self.0.len() >= MAX_WON {
			self.0.pop_front();
		}
		self.0.push_back(key);
	}

	fn remove(&mut self, key: &(String, u16)) {
		self.0.retain(|won| won != key);
	}

	fn contains(&self, key: &(String, u16)) -> bool {
		self.0.contains(key)
	}
}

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

	/// The fallback knobs with defaults applied, ready to run the race with.
	pub fn resolve(&self) -> Resolved {
		Resolved {
			enabled: self.enabled.unwrap_or(true),
			delay: self.delay.map(Into::into).unwrap_or(DEFAULT_DELAY),
		}
	}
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
}

/// How a [`Client`](crate::Client) dials WebSocket.
pub(crate) struct Dial<'a> {
	pub config: &'a Config,
	pub tls: &'a rustls::ClientConfig,
	/// The TLS server name, when it isn't the URL's host.
	pub host_name: Option<&'a str>,
	pub alpns: &'a [&'a str],
	pub session: &'a qmux::Config,
	pub pace: crate::failover::Pace,
}

impl Dial<'_> {
	/// The fallback arm of the QUIC-vs-WebSocket race.
	pub async fn fallback(
		&self,
		addr: crate::connect::Addr,
		arm: &crate::failover::Arm,
	) -> Option<Result<crate::client::Reached<qmux::Session>>> {
		if !self.config.resolve().enabled {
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
		let delay = self.config.resolve().delay;
		if !delay.is_zero() && !WEBSOCKET_WON.lock().unwrap().contains(&key) {
			kio::clock::sleep(delay).await;
			tracing::debug!(peer = %crate::connect::Endpoint(url), delay_ms = %delay.as_millis(), "QUIC not yet connected, attempting WebSocket fallback");
		}

		let res = self.connect(addr.clone(), arm).await;
		match &res {
			Ok(_) => {
				tracing::warn!(peer = %crate::connect::Endpoint(url), "using WebSocket fallback");
				WEBSOCKET_WON.lock().unwrap().insert(key);
			}
			Err(err) => tracing::warn!(%err, "WebSocket connection failed"),
		}
		Some(res)
	}

	/// Resolve and race the peer's addresses Happy Eyeballs style (see [`crate::failover`]),
	/// each through its TLS, WebSocket, and QMux handshakes.
	pub async fn connect(
		&self,
		addr: crate::connect::Addr,
		arm: &crate::failover::Arm,
	) -> Result<crate::client::Reached<qmux::Session>> {
		let mut url = addr.url().clone();
		if !self.config.resolve().enabled {
			return Err(Error::Disabled);
		}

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
		let name = match needs_tls {
			true => {
				// URL brackets delimit IPv6 literals, but aren't part of the TLS server name.
				let name = self.host_name.unwrap_or(&host);
				let name = name.trim_start_matches('[').trim_end_matches(']');
				// The override was checked when the client was built.
				if self.host_name.is_none() {
					crate::tls::server_name(name)?;
				}
				let name = rustls::pki_types::ServerName::try_from(name.to_string())
					.map_err(|_| Error::BuildRequest(format!("invalid TLS host name: {name}")))?;
				Some(name)
			}
			false => None,
		};

		let mut request = url
			.as_str()
			.into_client_request()
			.map_err(|err| Error::BuildRequest(crate::error::message(err)))?;
		let protocols = supported_subprotocols(self.alpns).join(", ");
		request.headers_mut().insert(
			http::header::SEC_WEBSOCKET_PROTOCOL,
			http::HeaderValue::from_str(&protocols).map_err(|err| Error::ProtocolHeader(crate::error::message(err)))?,
		);

		tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting via WebSocket");
		let candidates = match addr.addresses() {
			Some(addrs) => crate::resolve::Candidates::fixed(addrs.iter().copied()),
			None => crate::resolve::Candidates::resolve(
				url.host().ok_or(Error::MissingHostname)?,
				port,
				self.pace.resolution_delay,
			),
		};
		crate::failover::race(candidates, self.pace.race, arm.race(), |addr| {
			let handshake = self.handshake(addr, name.clone(), &request);
			async move {
				// One bound from the TCP connect through QMux, so an address that stalls
				// anywhere fails, and is reported, before the connect timeout.
				match self.session.handshake_timeout {
					Some(timeout) => kio::clock::timeout(timeout, handshake)
						.await
						.unwrap_or_else(|_| Err(Error::connect(qmux::Error::HandshakeTimeout))),
					None => handshake.await,
				}
			}
		})
		.await
	}

	/// Bring up a session at one address, over TLS when there is a server `name` to verify.
	async fn handshake(
		&self,
		addr: net::SocketAddr,
		name: Option<rustls::pki_types::ServerName<'static>>,
		request: &http::Request<()>,
	) -> Result<crate::client::Reached<qmux::Session>> {
		let stream = tokio::net::TcpStream::connect(addr).await?;
		let stats = qmux::tcp::adopt(&stream)?;
		let Some(name) = name else {
			return self.establish(stream, stats, request, None).await;
		};
		let stream = tokio_rustls::TlsConnector::from(Arc::new(self.tls.clone()))
			.connect(name, stream)
			.await
			.map_err(|err| Error::WebSocketConnect(crate::error::message(err)))?;
		let chain = stream.get_ref().1.peer_certificates().map(<[_]>::to_vec);
		self.establish(stream, stats, request, chain).await
	}

	/// Upgrade `stream` to WebSocket and start its QMux session.
	async fn establish<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
		&self,
		mut stream: S,
		stats: Option<qmux::SharedSocketStats>,
		request: &http::Request<()>,
		chain: Option<Vec<rustls::pki_types::CertificateDer<'static>>>,
	) -> Result<crate::client::Reached<qmux::Session>> {
		let negotiated = upgrade(&mut stream, request).await?;
		let mut upgraded = qmux::ws::Upgraded::new(stream, &negotiated).with_session_config(self.session.clone());
		if let Some(stats) = stats {
			upgraded = upgraded.with_socket_stats(stats);
		}
		let session = upgraded
			.connect()
			.await
			.map(crate::spawn_qmux)
			.map_err(Error::connect)?;
		Ok(crate::client::Reached {
			session,
			chain,
			watch: None,
		})
	}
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

/// The QMux drafts an ALPN is allowed to ride on, for [`supported_subprotocols`].
///
/// moq-transport-18 and newer require qmux-01, as links do, so we never pair them with qmux-00.
/// This mirrors the policy in `js/net`'s `connect.ts`. Every other ALPN returns
/// `&[]`, meaning every draft qmux knows about.
const QMUX01_ONLY_ALPNS: &[&str] = &["moqt-18", "moqt-20", "moqt-22", "moqt-23"];

fn qmux_versions_for(alpn: &str) -> &'static [qmux::Version] {
	if QMUX01_ONLY_ALPNS.contains(&alpn) || LINKS.contains(&alpn) {
		&[qmux::Version::QMux01]
	} else {
		&[]
	}
}

impl Error {
	/// [`Never`](moq_net::Retry::Never) for a URL this backend can never dial, else
	/// [`Same`](moq_net::Retry::Same). See [`crate::Error::retry`].
	pub(crate) fn retry(&self) -> moq_net::Retry {
		match self {
			Self::Disabled | Self::MissingHostname | Self::UnsupportedScheme(_) => moq_net::Retry::Never,
			_ => moq_net::Retry::Same,
		}
	}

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
	/// The sockets whose upgrades have not finished.
	pre_handshake: crate::source::Limit,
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
				pre_handshake: crate::source::Limit::pre_handshake(),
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

	/// Accept `alpns`, those a [`crate::Server`] offers, unless
	/// [`with_protocols`](Self::with_protocols) already named the subprotocols.
	pub(crate) fn with_alpns(mut self, alpns: &[&str]) -> Self {
		if self.protocols.is_none() {
			self.protocols = Some(supported_subprotocols(alpns));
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
		let (stream, stats, addr, permit) = self.accept_socket().await;
		tracing::debug!(%addr, "accepted WebSocket TCP connection");

		let accepted = Arc::new(Mutex::new(None::<(String, Url)>));
		let accepted_callback = accepted.clone();
		let protocols = self
			.protocols
			.clone()
			.unwrap_or_else(|| supported_subprotocols(moq_net::ALPNS));
		let session = self.session.clone();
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
			let Some(url) = request_url(request.uri(), request.headers()) else {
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
			// Released once the upgrade ends, however it does.
			let _permit = permit;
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
			let mut upgraded = qmux::ws::Upgraded::new(stream, &protocol).with_session_config(session);
			if let Some(stats) = stats {
				upgraded = upgraded.with_socket_stats(stats);
			}
			let session = upgraded.accept().await.map(crate::spawn_qmux).map_err(Error::accept)?;
			Ok((session, url, Accepted { remote: addr, protocol }))
		}
	}

	/// The `accept(2)` half: keep asking until a connection comes back, prepared to carry
	/// a session, within the bound on unfinished upgrades. Those past it are closed.
	async fn accept_socket(
		&self,
	) -> (
		tokio::net::TcpStream,
		Option<qmux::SharedSocketStats>,
		net::SocketAddr,
		crate::source::Permit,
	) {
		loop {
			match self.listener.accept().await {
				Ok((stream, addr)) => {
					let permit = match self.pre_handshake.enter(Some(addr.ip())) {
						Ok(permit) => permit,
						Err(err) => {
							self.health.accepted();
							tracing::debug!(%addr, %err, "dropped a WebSocket connection before its upgrade");
							continue;
						}
					};
					// Only a reset socket refuses it.
					let stats = match qmux::tcp::adopt(&stream) {
						Ok(stats) => stats,
						Err(err) => {
							tracing::debug!(%addr, %err, "dropped a connection that refused TCP_NODELAY");
							continue;
						}
					};
					self.health.accepted();
					return (stream, stats, addr, permit);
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

/// The URL the client dialed, from an absolute request target or the `Host` header, or `None` if
/// it is malformed.
///
/// A `Host` header can hold `/`, `?`, `#`, and `@`, any of which would let it replace the path and
/// query of the request target, so the authority is parsed on its own first.
fn request_url(uri: &http::Uri, headers: &http::HeaderMap) -> Option<Url> {
	let authority = match uri.authority() {
		Some(authority) => authority.clone(),
		None => http::uri::Authority::try_from(headers.get(http::header::HOST)?.as_bytes()).ok()?,
	};
	let path = uri.path_and_query()?.as_str();
	if authority.as_str().contains('@') || !path.starts_with('/') {
		return None;
	}
	let scheme = uri.scheme_str().unwrap_or("ws");
	let url = Url::parse(&format!("{scheme}://{authority}{path}")).ok()?;
	let clean = url.has_host() && url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
	clean.then_some(url)
}

/// WebSocket subprotocols accepted for the given ALPNs, in preference order.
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
	// A bare QMux version leaves the protocol to MoQ's SETUP, which a link does not have.
	if alpns.iter().any(|alpn| !LINKS.contains(alpn)) {
		protocols.extend(qmux::Version::ALL.iter().map(|version| version.alpn().to_string()));
	}
	protocols
}

/// A dial of every ALPN at the default race timings.
#[cfg(test)]
fn dial<'a>(
	config: &'a Config,
	tls: &'a rustls::ClientConfig,
	host_name: Option<&'a str>,
	session: &'a qmux::Config,
) -> Dial<'a> {
	Dial {
		config,
		tls,
		host_name,
		alpns: moq_net::ALPNS,
		session,
		pace: crate::failover::Pace {
			race: crate::connect::DEFAULT_RACE,
			resolution_delay: crate::connect::DEFAULT_RESOLUTION_DELAY,
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

	/// A process dialing any number of servers remembers only the latest wins.
	#[test]
	fn websocket_wins_are_bounded() {
		let key = |index: usize| (format!("{index}.example"), 443);
		let mut won = Won(VecDeque::new());
		for index in 0..MAX_WON {
			won.insert(key(index));
		}
		// Winning again makes a server the latest, not a second entry.
		won.insert(key(0));
		assert_eq!(won.0.len(), MAX_WON);
		for index in MAX_WON..3 * MAX_WON {
			won.insert(key(index));
			assert_eq!(won.0.len(), MAX_WON);
			assert!(won.contains(&key(index)));
			// The refreshed win outlives every older one.
			assert_eq!(won.contains(&key(0)), index < 2 * MAX_WON - 1);
		}
		won.remove(&key(3 * MAX_WON - 1));
		assert!(!won.contains(&key(3 * MAX_WON - 1)));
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
		let accepted = tokio::spawn(crate::runtime::boxed(async move { listener.accept_with_url().await }));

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

	/// Only the request target may set the path and query, whatever the `Host` header holds.
	#[test]
	fn request_url_rejects_authority_smuggling() {
		let url = |target: &str, host: &[u8]| {
			let mut headers = http::HeaderMap::new();
			headers.insert(http::header::HOST, http::HeaderValue::from_bytes(host).unwrap());
			request_url(&target.parse().unwrap(), &headers)
		};

		for host in ["example.com", "example.com:4443", "127.0.0.1:4443", "[::1]:4443"] {
			let url = url("/room/a?jwt=x&y=/z", host.as_bytes()).expect(host);
			assert_eq!(url.as_str(), format!("ws://{host}/room/a?jwt=x&y=/z"));
		}
		// An absolute target names the authority itself.
		assert_eq!(
			url("ws://example.com/room?jwt=x", b"other.com/smuggled#")
				.unwrap()
				.as_str(),
			"ws://example.com/room?jwt=x"
		);

		for host in [
			"relay.example.com/other?jwt=x#",
			"relay.example.com/other?jwt=T&x=",
			"relay.example.com?q=1",
			"relay.example.com#",
			"relay.example.com\\other",
			"user@relay.example.com",
			"user:pass@relay.example.com",
			"@relay.example.com",
			"relay.example.com other",
			"relay.example.com\tother",
			"relay.example.com, other.com",
			"relay.example.com:port",
			":4443",
			"",
		] {
			assert_eq!(url("/room", host.as_bytes()), None, "{host:?}");
		}
		assert_eq!(url("/room", b"relay\xff.example.com"), None);
		assert_eq!(request_url(&"/room".parse().unwrap(), &http::HeaderMap::new()), None);

		for target in [
			"*",
			"example.com:80",
			"ws://user@example.com/room",
			"ws://example.com?jwt=x",
		] {
			assert_eq!(url(target, b"example.com"), None, "{target:?}");
		}
	}

	/// The upgrade answers a smuggled `Host` with a 400.
	#[tokio::test]
	async fn listener_rejects_authority_smuggling() {
		use tungstenite::client::IntoClientRequest;

		let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = listener.local_addr().unwrap();
		let accepted = tokio::spawn(crate::runtime::boxed(async move { listener.accept_with_url().await }));

		let mut request = format!("ws://{addr}/room").into_client_request().unwrap();
		let headers = request.headers_mut();
		headers.insert(http::header::HOST, "relay.example.com/other?jwt=x#".parse().unwrap());
		headers.insert(
			http::header::SEC_WEBSOCKET_PROTOCOL,
			qmux::Version::QMux01.alpn().parse().unwrap(),
		);
		let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
		let err = tokio_tungstenite::client_async(request, stream).await.unwrap_err();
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
		let (stream, stats, _, _) = listener.accept_socket().await;
		assert!(stream.nodelay().unwrap());
		// The handle the session bounds the kernel's unsent queue through.
		assert!(stats.is_some());
	}

	#[tokio::test]
	async fn dials_verify_the_right_tls_name_and_send_the_url_host() {
		kio::clock::host_time(); // real TLS over loopback
		check_tls_authority("127.0.0.1", false, Some("relay.example")).await;
		check_tls_authority("relay.example", true, None).await;
		check_tls_authority("[::1]", false, None).await;
		check_tls_authority("[::1]", true, None).await;
		check_tls_authority("[::1]", false, Some("::1")).await;
	}

	/// Dial `wss://{url_host}` on loopback, optionally pinned to fixed addresses, and
	/// check the TLS name and HTTP `Host` the server sees, and the server chain the dial verified.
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
		roots.add(cert.clone()).unwrap();
		let client_tls = rustls::ClientConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();

		let loopback = if ipv6 { "[::1]:0" } else { "127.0.0.1:0" };
		let listener = tokio::net::TcpListener::bind(loopback).await.unwrap();
		let addr = listener.local_addr().unwrap();
		let accepted = tokio::spawn(crate::runtime::boxed(async move {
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
			tokio::spawn(crate::runtime::boxed(driver));
			let host = host.lock().unwrap().take();
			(server_name, host, session)
		}));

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
		let reached = dial(&config, &client_tls, tls_name, &crate::qmux_default())
			.connect(target, &Default::default())
			.await
			.unwrap();
		assert_eq!(reached.chain, Some(vec![cert]), "the verified server chain");
		drop(reached);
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
		let server = tokio::spawn(crate::runtime::boxed(accept_request(server_ws, options)));

		let (session, driver) = qmux::ws::Upgraded::new(client_ws, &alpn).connect().await.unwrap();
		tokio::spawn(crate::runtime::boxed(driver));
		// Runs until aborted: its driver sends SETUP, and ending it would cancel the request.
		let client = tokio::spawn(crate::runtime::boxed(async move {
			let client = moq_net::Client::new().with_versions(moq_net::Versions::default());
			let (_session, driver) = client.connect(moq_net::clock::Instant::now(), session).await?;
			moq_net::clock::run(driver).await;
			moq_net::Result::Ok(())
		}));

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
		let client = tokio::spawn(crate::runtime::boxed(async move {
			let (session, driver) = qmux::ws::Upgraded::new(client_ws, &alpn).connect().await.unwrap();
			tokio::spawn(crate::runtime::boxed(driver));
			let client = moq_net::Client::new().with_versions(moq_net::Versions::default());
			let (_session, driver) = client.connect(moq_net::clock::Instant::now(), session).await.unwrap();
			moq_net::clock::run(driver).await;
		}));

		let worker = tokio::task::LocalSet::new();
		let io = Pinned(server_ws, std::marker::PhantomData);
		let (setup, driver) = worker.run_until(accept(io, options)).await.expect("QMux established");
		worker.spawn_local(driver);
		let read = tokio::spawn(crate::runtime::boxed(setup.read()));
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
	async fn upgrade_refuses_a_101_it_cannot_speak() {
		type Response = fn(&str) -> String;
		let refused: [(&str, Response); 3] = [
			("an unoffered subprotocol", |accept| {
				switching(accept, "qmux-00.moqt-22")
			}),
			("a missing subprotocol", |accept| {
				switching(accept, "").replace("Sec-WebSocket-Protocol: \r\n", "")
			}),
			("not a websocket", |accept| {
				switching(accept, "qmux-01.moqt-22").replace("Upgrade: websocket", "Upgrade: h2c")
			}),
		];
		for (reason, response) in refused {
			let (result, _) = check_upgrade(response, b"").await;
			assert!(result.is_err(), "accepted {reason}");
		}
	}

	#[test]
	fn moqt_18_and_newer_and_links_pin_to_qmux01() {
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
		for &alpn in QMUX01_ONLY_ALPNS.iter().chain(LINKS) {
			assert_eq!(qmux_versions_for(alpn), &[qmux::Version::QMux01]);
		}

		// Everything else stays unrestricted (qmux expands `&[]` to all drafts).
		for &alpn in moq_net::ALPNS {
			if !QMUX01_ONLY_ALPNS.contains(&alpn) {
				assert!(qmux_versions_for(alpn).is_empty(), "{alpn} should not be pinned");
			}
		}
		assert_eq!(LINKS, [kixel_net::ALPN]);
		assert_eq!(supported_subprotocols(LINKS), ["qmux-01.kixel-00-wip"]);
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

		// Neither given: the parser resolves to the typed defaults.
		let config = parse(&[]);
		assert_eq!(config.resolve().delay, DEFAULT_DELAY);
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
	use futures_util::FutureExt;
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
			tokio::spawn(crate::runtime::boxed(driver));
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
	use futures_util::StreamExt;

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

	/// The `max_idle_timeout` a dial under `quic` advertises, read off the wire: its first
	/// QMux record leads with `QX_TRANSPORT_PARAMETERS`, absent meaning zero (off).
	async fn advertised(quic: crate::quic::Config) -> u64 {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let server = tokio::spawn(crate::runtime::boxed(async move {
			let (stream, _) = listener.accept().await.unwrap();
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
		}));

		let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
		let tls = crate::tls::Connect::default().build().unwrap();
		let config = Config {
			delay: Some(time::Duration::ZERO.into()),
			..Default::default()
		};
		let session = crate::qmux_config(&quic.resolve());
		let client = tokio::spawn(crate::runtime::boxed(async move {
			let _ = dial(&config, &tls, None, &session)
				.connect(url.into(), &Default::default())
				.await;
		}));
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
		let client = tokio::spawn(crate::runtime::boxed(async move {
			let _ = dial(&config, &tls, None, &crate::qmux_default())
				.connect(url.into(), &Default::default())
				.await;
		}));
		kio::clock::timeout(time::Duration::from_secs(5), listener.accept())
			.await
			.expect("the dial waited out the head start")
			.unwrap();
		client.abort();
	}

	/// The dial carries `quic.idle_timeout` into QMux: unset is QMux's own 30s default, and
	/// `none` is off.
	#[tokio::test]
	async fn the_idle_timeout_reaches_the_wire() {
		kio::clock::host_time(); // real sockets over loopback
		assert_eq!(advertised(crate::quic::Config::default()).await, 30_000);
		let quic = crate::quic::Config {
			idle_timeout: Some(time::Duration::from_secs(12).into()),
			..Default::default()
		};
		assert_eq!(advertised(quic).await, 12_000);
		let quic = crate::quic::Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		assert_eq!(advertised(quic).await, 0);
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

	/// Bytes a dialed session under `quic` sends over two quiet minutes, against a server whose
	/// own idle timeout and probes are off.
	async fn quiet_bytes(quic: crate::quic::Config, alpn: &str) -> usize {
		let (client_io, server_io) = tokio::io::duplex(1 << 16);
		let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let client = qmux::ws::Upgraded::new(Counted(client_io, sent.clone()), alpn)
			.with_session_config(crate::qmux_config(&quic.resolve()));
		let off = crate::quic::Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		let server = qmux::ws::Upgraded::new(server_io, alpn).with_session_config(crate::qmux_config(&off.resolve()));
		let (client, server) = tokio::join!(client.connect(), server.accept());
		let (_client, client_driver) = client.unwrap();
		let (_server, server_driver) = server.unwrap();
		tokio::spawn(crate::runtime::boxed(client_driver));
		tokio::spawn(crate::runtime::boxed(server_driver));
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

	/// With the idle timeout off on both ends and no PING interval, a quiet session sends nothing at all, on every
	/// QMux version: no QX_PING, RTT probe, or WebSocket Ping. The default keeps probing.
	#[tokio::test(start_paused = true)]
	async fn an_idle_timeout_off_leaves_a_quiet_session_silent() {
		for alpn in ["qmux-02.moq-lite-06", "qmux-00.moq-lite-06"] {
			assert!(quiet_bytes(crate::quic::Config::default(), alpn).await > 0, "{alpn}");
			let off = crate::quic::Config {
				idle_timeout: Some(crate::cli::Bound::NONE),
				..Default::default()
			};
			assert_eq!(quiet_bytes(off, alpn).await, 0, "{alpn}");
		}
	}
}
