//! The QUIC backend, used for both WebTransport (`https://`) and raw QUIC (`moqt://`, `moql://`).

use super::{driver, web};
use crate::RedactedUrl;
use crate::connect;
use crate::listen;
use crate::quic::Resolved;
use crate::quic::ServerId;
use futures::future::BoxFuture;
use moq_crypto::tls::FingerprintVerifier;
use std::collections::HashMap;
use std::net;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The transport config the resolved quic knobs describe, for either role.
fn transport(quic: &Resolved, role: &str) -> Result<driver::transport::Config> {
	let mut transport = driver::transport::Config::default();
	transport.idle_timeout = quic.idle_timeout;
	transport.mtu_discovery = quic.mtu_discovery;
	// The windows replace kuic's own defaults, so every runtime honors the same section.
	transport.limits = quic.limits();
	if let Some(gso) = quic.gso {
		transport.segmentation_offload = gso;
	}
	transport.congestion = quic.congestion_control.clone().into();
	transport.validate()?;
	apply_qlog(&mut transport, quic, role)?;
	Ok(transport)
}

/// Attach a qlog stream writing into the configured directory, if any.
///
/// A [`driver::transport::qlog::Stream`] is a shared handle: every connection on the endpoint
/// writes into it, tagged with its own qlog `group_id`, so this is one file per endpoint.
fn apply_qlog(transport: &mut driver::transport::Config, quic: &Resolved, role: &str) -> Result<()> {
	let Some(dir) = quic.qlog_dir() else {
		return Ok(());
	};

	// The pid and sequence keep endpoints sharing a directory from clobbering each other.
	static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	let path = dir.join(format!("moq-{role}-{}-{seq}.sqlog", std::process::id()));
	let file = std::fs::File::create(&path).map_err(Error::CreateQlog)?;

	// Deliberately unbuffered: qlog's streamer only flushes on `finish_log`, which is
	// never called per event, so a BufWriter would hold every trace in memory until the
	// endpoint drops and lose the lot if the process is killed. Killing a stuck process
	// is exactly when these traces are worth having.
	let mut config = driver::transport::qlog::Config::default();
	config.writer = Some(Box::new(file));
	config.title = Some(format!("moq-tokio {role}"));

	transport.qlog = config.into_stream();
	tracing::info!(path = %path.display(), "writing qlog");

	Ok(())
}

/// Errors specific to the QUIC backend.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The UDP socket failed to bind, usually because the address is in use.
	#[error("failed to bind UDP socket")]
	BindSocket(#[source] std::io::Error),

	/// A client on a simulated host was asked to look a name up, which only a real resolver can.
	/// The payload is the name.
	#[cfg(feature = "test-support")]
	#[error("{0} can't be resolved from a simulated host; dial an IP literal or pinned addresses")]
	SimResolve(String),

	/// The QUIC endpoint could not be created around the bound socket.
	#[error("failed to create QUIC endpoint")]
	CreateEndpoint(#[source] std::io::Error),

	/// The resolved transport settings are ones the QUIC stack refuses.
	#[error("invalid quic config: {0}")]
	Config(#[from] driver::ConfigError),

	/// The qlog trace file couldn't be created, usually a missing directory.
	#[error("failed to create qlog file")]
	CreateQlog(#[source] std::io::Error),

	/// The configured bind address could not be resolved.
	#[error("failed to resolve bind address")]
	ResolveBind(#[source] std::io::Error),

	/// The URL has no host to connect to.
	#[error("invalid DNS name")]
	InvalidDnsName,

	/// The URL host could not be resolved.
	#[error("failed DNS lookup")]
	DnsLookup(#[source] std::io::Error),

	/// DNS resolved the host to no addresses at all.
	#[error("no DNS entries")]
	NoDnsEntries,

	/// The insecure `http://` fingerprint fetch failed to reach the server.
	#[error("failed to fetch fingerprint: {0}")]
	FetchFingerprint(String),

	/// The server returned a non-success status for the fingerprint request.
	#[error("fingerprint request failed with status {0}")]
	FingerprintStatus(u16),

	/// The fingerprint response body could not be read.
	#[error("failed to read fingerprint: {0}")]
	ReadFingerprint(String),

	/// The fetched fingerprint was not valid hex.
	#[error("invalid fingerprint: {0}")]
	InvalidFingerprint(String),

	/// The URL scheme is not one this backend can dial.
	#[error("url scheme must be 'https', 'moqt', or 'moql'")]
	InvalidScheme,

	/// The URL scheme survived ALPN selection but has no session type.
	#[error("unsupported URL scheme: {0}")]
	UnsupportedScheme(String),

	/// The connection came up without TLS handshake data, so the ALPN is unknown.
	#[error("missing handshake data")]
	MissingHandshake,

	/// The peer negotiated no ALPN, so there's no protocol to speak.
	#[error("missing ALPN")]
	MissingAlpn,

	/// The negotiated ALPN was not valid UTF-8.
	#[error("failed to decode ALPN")]
	DecodeAlpn(#[from] std::string::FromUtf8Error),

	/// The peer negotiated an ALPN this endpoint doesn't serve.
	#[error("unsupported ALPN: {0}")]
	UnsupportedAlpn(String),

	/// A raw QUIC client connected without SNI, so there's no host to build a URL from.
	#[error("missing server name for raw QUIC connection")]
	MissingServerName,

	/// The client's SNI host could not be parsed as a URL.
	#[error("failed to construct URL from server name: {0}")]
	BuildUrl(String),

	/// The configured QUIC-LB nonce is too short to be unique.
	#[error("quic_lb_nonce must be at least 4")]
	QuicLbNonceTooSmall,

	/// The server ID plus nonce don't fit in a QUIC connection ID. Shorten either.
	#[error("connection ID length ({0}) exceeds maximum of 20")]
	QuicLbCidTooLong(usize),

	/// Both QUIC-LB and reuseport steering want to own the connection ID, and
	/// each reads back only its own encoding.
	#[error("QUIC-LB connection IDs cannot be combined with per-core workers")]
	ShardWithQuicLb,

	/// The stateless reset secret file could not be read or does not hold 64 hexadecimal characters.
	#[error("invalid stateless reset secret")]
	ResetSecret(#[source] crate::secret::Error),

	/// The mTLS client verifier could not be built from the configured roots.
	#[error("failed to build client certificate verifier")]
	ClientVerifier(#[source] rustls::server::VerifierBuilderError),

	/// The connection could not be started, usually a bad config or address.
	#[error("{0}")]
	Connect(String),

	/// The QUIC connection failed or was closed.
	#[error("{0}")]
	Connection(String),

	/// The WebTransport CONNECT request failed.
	#[error("{message}")]
	Client {
		/// What the handshake reported.
		message: String,
		/// The HTTP status the server answered the CONNECT with, when it answered with one.
		///
		/// Read at conversion time rather than kept as a WebTransport error, so the
		/// classification survives without that module appearing in this crate's public API.
		status: Option<u16>,
	},

	/// The server rejected the connection with a status we understand (auth, not found, etc).
	#[error(transparent)]
	ConnectRejected(#[from] crate::ConnectError),

	/// The WebTransport server failed to respond to a request.
	#[error("{0}")]
	Server(String),

	/// The QUIC handshake never completed for an incoming raw QUIC connection.
	#[error("failed to establish QUIC connection: {0}")]
	Establish(String),

	/// A WebTransport client never completed the QUIC handshake or never sent a valid CONNECT
	/// request: the server starts HTTP/3 before the handshake completes, so both end here.
	#[error("failed to receive WebTransport request: {0}")]
	RecvRequest(String),

	/// The certificates or roots could not be loaded.
	#[error(transparent)]
	Tls(#[from] crate::tls::Error),

	/// Two or more addresses were raced and every attempt failed, each paired
	/// with its own error in dial order. All of them are kept: picking one to
	/// report would bury a rejected certificate or a refused port behind
	/// whichever address happened to be unroutable or to blackhole until its
	/// timeout. A host with a single address reports that error directly instead.
	#[error("all {} connection attempts failed: {}", .0.len(), crate::failover::describe(.0))]
	Failover(Vec<crate::failover::Attempt<Error>>),

	/// The flow-control limits are ones a peer would refuse, so none were applied.
	#[error("invalid quic limits: {0}")]
	Limits(#[from] kuic::LimitsError),

	/// The QUIC-LB forward socket failed to bind.
	#[error("failed to bind the QUIC-LB forward socket")]
	BindForward(#[source] std::io::Error),

	/// The QUIC-LB forward key file could not be read or does not hold 64 hexadecimal characters.
	#[error("invalid QUIC-LB forward key")]
	ForwardKey(#[source] crate::secret::Error),

	/// The QUIC-LB peers file could not be read, or names a peer this server cannot forward to.
	#[error("invalid QUIC-LB peers file {}: {reason}", path.display())]
	ForwardPeers {
		/// The peers file.
		path: std::path::PathBuf,
		/// What is wrong with it.
		reason: String,
	},

	/// The QUIC-LB peers file could not be watched for changes.
	#[error("failed to watch the QUIC-LB peers file: {0}")]
	WatchPeers(String),
}

impl crate::failover::Aggregate for Error {
	fn aggregate(failures: Vec<crate::failover::Attempt<Self>>) -> Self {
		Self::Failover(failures)
	}

	fn resolve(error: Option<std::io::Error>) -> Self {
		match error {
			Some(error) => Self::DnsLookup(error),
			None => Self::NoDnsEntries,
		}
	}
}

crate::error::from_message! {
	driver::endpoint::ConnectError => Connect,
	driver::connection::Error => Connection,
	hex::FromHexError => InvalidFingerprint,
}

type Result<T> = std::result::Result<T, Error>;

// ── Client ──────────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct Client {
	pub quic: driver::endpoint::Endpoint,
	/// Each reconnect loop may replace its endpoint without moving other sessions.
	/// Weak handles let close reach all of them without retaining abandoned sockets.
	/// A client on a [`Dialer`] owns no endpoint, so close reaches its connections instead.
	endpoints: Arc<Mutex<Endpoints>>,
	pub(crate) owner: Option<crate::connection::CloseGuard>,
	bind: Bind,
	pub transport: driver::transport::Config,
	/// Whether an `http://` URL may bootstrap a pin (see [crate::tls::allows_http_bootstrap]).
	pub http_bootstrap: bool,
	/// Optional TLS SNI / verification hostname override (from config).
	pub host_name: Option<String>,
	/// Stagger between Happy Eyeballs connection attempts (see [`crate::failover`]).
	pub failover_delay: Duration,
	/// How long the first candidate waits for the full DNS answer, RFC 8305's
	/// Resolution Delay (see [`crate::connect::Config::resolution_delay`]).
	pub resolution_delay: Duration,
	/// Whether the bound socket really came back dual-stack, which decides
	/// whether an IPv4 destination is reachable at all. Captured here because the
	/// endpoint owns the socket from here on and `local_addr` can't tell us.
	dual_stack: bool,
	/// A private log opened before this client can start a handshake.
	keylog: Option<Arc<crate::tls::KeyLog>>,
}

/// Dials QUIC from a server's own endpoint, so each connection leaves from, and is
/// answered on, the server's listening socket.
///
/// Get one from [`Server::dialer`](crate::Server::dialer) and hand it to a client in
/// [`client::Config::dialer`](crate::client::Config::dialer). A peer then observes the
/// address it would dial to reach the server, which is the one a NAT admits replies to.
/// The server owns the socket: closing a client that dials from it closes only the
/// connections that client dialed, and closing the server closes those too.
#[derive(Clone)]
pub struct Dialer {
	endpoint: driver::endpoint::Endpoint,
	/// Whether the listening socket reaches IPv4 destinations as well as its own family.
	dual_stack: bool,
	/// Whether the server listens on a simulated host, where only QUIC reaches the network.
	#[cfg(feature = "test-support")]
	simulated: bool,
}

impl Dialer {
	pub(crate) fn provider(&self, requested: Option<&crate::crypto::Provider>) -> Result<crate::crypto::Provider> {
		let provider = self.endpoint.provider();
		if requested.is_some_and(|requested| !Arc::ptr_eq(requested, &provider)) {
			return Err(driver::endpoint::ConnectError::ProviderMismatch.into());
		}
		Ok(provider)
	}

	pub(crate) fn is_running(&self) -> bool {
		self.endpoint.is_running()
	}
	#[cfg(feature = "test-support")]
	pub(crate) fn is_simulated(&self) -> bool {
		self.simulated
	}

	/// The listening address every dial leaves from.
	pub fn local_addr(&self) -> net::SocketAddr {
		self.endpoint.local_addr()
	}
}

impl std::fmt::Debug for Dialer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Dialer")
			.field("local_addr", &self.local_addr())
			.finish()
	}
}

/// Where a client's endpoints get their sockets
#[derive(Clone)]
struct Bind {
	socket: Socket,
	/// kuic requires the same handle as the dial's TLS config, including on redial.
	provider: crate::crypto::Provider,
}

#[derive(Clone)]
enum Socket {
	/// A UDP socket at this address
	Udp(net::SocketAddr),
	/// This port, or an ephemeral one for 0, on a simulated host
	#[cfg(feature = "test-support")]
	Sim(driver::sim::Host, u16),
	/// A server's endpoint, which the client shares and never replaces or closes
	Server(Dialer),
}

impl Bind {
	/// Whether each endpoint takes an ephemeral port, which a fresh one can replace.
	fn ephemeral(&self) -> bool {
		match &self.socket {
			Socket::Udp(addr) => addr.port() == 0,
			#[cfg(feature = "test-support")]
			Socket::Sim(_, port) => *port == 0,
			Socket::Server(_) => false,
		}
	}

	/// A new endpoint, and whether its socket reaches IPv4 destinations as well as its own family
	fn endpoint(&self) -> Result<(driver::endpoint::Endpoint, bool)> {
		let mut config = driver::endpoint::Config::default();
		config.provider = Some(self.provider.clone());
		let (socket, dual_stack): (driver::endpoint::Socket, _) = match &self.socket {
			Socket::Udp(addr) => {
				let socket = crate::bind::udp(crate::bind::Udp::new(*addr)).map_err(Error::BindSocket)?;
				let dual_stack = crate::bind::udp_is_dual_stack(&socket);
				(socket.into(), dual_stack)
			}
			#[cfg(feature = "test-support")]
			Socket::Sim(host, port) => {
				let (socket, seed) = host.bind(*port).map_err(Error::BindSocket)?;
				config.rng_seed = Some(seed);
				// A host has one concrete address, so it reaches only its own family.
				(socket.into(), false)
			}
			Socket::Server(dialer) => return Ok((dialer.endpoint.clone(), dialer.dual_stack)),
		};
		let endpoint = driver::endpoint::Endpoint::new(config, socket).map_err(endpoint_error)?;
		Ok((endpoint, dual_stack))
	}
}

struct Endpoints {
	closed: bool,
	/// The endpoints this client bound, none on a server's.
	all: Vec<driver::endpoint::WeakEndpoint>,
	/// The connections this client dialed from a server's endpoint, which close closes
	/// in place of the endpoint the server owns.
	dialed: Vec<driver::connection::Watch>,
}

impl Client {
	pub fn is_closed(&self) -> bool {
		// A server can close its listener independently of this client. No retry
		// can replace that socket, unlike an ephemeral client endpoint.
		let closed = self.endpoints.lock().unwrap().closed;
		closed || (matches!(self.bind.socket, Socket::Server(_)) && !self.quic.is_running())
	}

	/// Whether each endpoint binds on a simulated host rather than a UDP socket.
	pub fn is_simulated(&self) -> bool {
		match &self.bind.socket {
			Socket::Udp(_) => false,
			#[cfg(feature = "test-support")]
			Socket::Sim(..) => true,
			#[cfg(feature = "test-support")]
			Socket::Server(dialer) => dialer.simulated,
			#[cfg(not(feature = "test-support"))]
			Socket::Server(_) => false,
		}
	}

	pub fn new(
		config: &connect::Config,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
	) -> Result<Self> {
		Self::bound(
			config,
			quic,
			Bind {
				socket: Socket::Udp(config.resolve().bind),
				provider,
			},
		)
	}

	/// [`Self::new`], dialing from `dialer`'s endpoint instead of binding a socket.
	pub fn shared(
		config: &connect::Config,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
		dialer: Dialer,
	) -> Result<Self> {
		Self::bound(
			config,
			quic,
			Bind {
				socket: Socket::Server(dialer),
				provider,
			},
		)
	}

	/// [`Self::new`], binding each endpoint on `host` at the configured port.
	#[cfg(feature = "test-support")]
	pub fn simulated(
		config: &connect::Config,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
		host: driver::sim::Host,
	) -> Result<Self> {
		Self::bound(
			config,
			quic,
			Bind {
				socket: Socket::Sim(host, config.resolve().bind.port()),
				provider,
			},
		)
	}

	fn bound(config: &connect::Config, quic: &crate::quic::Config, bind: Bind) -> Result<Self> {
		let resolved = config.resolve();
		let (endpoint, dual_stack) = bind.endpoint()?;

		let quic = quic.resolve();
		let transport = transport(&quic, "client")?;
		let keylog = quic
			.keylog
			.as_deref()
			.map(crate::tls::KeyLog::open)
			.transpose()?
			.map(Arc::new);

		let quic = endpoint;
		let owned = match &bind.socket {
			Socket::Server(_) => Vec::new(),
			_ => vec![quic.downgrade()],
		};
		let endpoints = Arc::new(Mutex::new(Endpoints {
			closed: false,
			all: owned,
			dialed: Vec::new(),
		}));

		Ok(Self {
			quic,
			endpoints,
			owner: None,
			bind,
			transport,
			http_bootstrap: crate::tls::allows_http_bootstrap(&config.tls),
			host_name: config.tls.host_name.clone(),
			failover_delay: resolved.race,
			resolution_delay: resolved.resolution_delay,
			dual_stack,
			keylog,
		})
	}

	/// Give only this clone a fresh ephemeral socket; fixed bind ports and a server's
	/// socket never move.
	pub fn fresh_port(&mut self) -> Result<()> {
		if !self.bind.ephemeral() {
			return Ok(());
		}
		let mut endpoints = self.endpoints.lock().unwrap();
		if endpoints.closed {
			return Ok(());
		}
		// Bind before dropping the old endpoint so the kernel cannot reuse its port.
		let (quic, dual_stack) = self.bind.endpoint()?;
		endpoints.all.retain(|endpoint| endpoint.upgrade().is_some());
		endpoints.all.push(quic.downgrade());
		tracing::info!(old = %self.quic.local_addr(), new = %quic.local_addr(), "redialing from a fresh UDP port");
		self.quic = quic;
		self.dual_stack = dual_stack;
		Ok(())
	}

	/// Close every connection now, including endpoints replaced by reconnect loops; the
	/// returned future waits until each has sent its close. On a server's endpoint, only the
	/// connections this client dialed close.
	pub fn close(self) -> impl Future<Output = ()> + Send + 'static {
		let code = driver::VarInt::from_u32(0);
		let reason = "client shutdown";
		let closes: Vec<futures::future::BoxFuture<'static, ()>> = {
			let mut endpoints = self.endpoints.lock().unwrap();
			endpoints.closed = true;
			let owned = endpoints
				.all
				.iter()
				.filter_map(|endpoint| endpoint.upgrade())
				.map(|endpoint| Box::pin(endpoint.close(code, reason)) as _);
			let dialed = endpoints
				.dialed
				.iter()
				.map(|conn| Box::pin(conn.close(code, reason)) as _);
			owned.chain(dialed).collect()
		};
		async move {
			futures::future::join_all(closes).await;
		}
	}

	/// Keep `connecting` for [`Self::close`] when the endpoint is a server's, which close
	/// leaves open. A dial that raced a close is closed at once.
	fn dialed(&self, connecting: &driver::connection::Connecting) {
		if !matches!(self.bind.socket, Socket::Server(_)) {
			return;
		}
		if let Some(owner) = &self.owner {
			owner.lock().unwrap().dialed(connecting.watch());
		}
		let conn = connecting.watch();
		let mut endpoints = self.endpoints.lock().unwrap();
		if endpoints.closed {
			drop(endpoints);
			drop(conn.close(driver::VarInt::from_u32(0), "client shutdown"));
			return;
		}
		endpoints.dialed.retain(driver::connection::Watch::is_live);
		endpoints.dialed.push(conn);
	}

	pub async fn connect(
		&self,
		tls: &rustls::ClientConfig,
		addr: crate::connect::Addr,
		versions: &moq_net::Versions,
	) -> Result<crate::client::Reached<web::Session>> {
		let mut url = addr.url().clone();
		let mut config = tls.clone();
		// Whether the configured trust verifies the server, rather than a pin fetched over plaintext.
		let mut trusted = true;

		let target = url.host().ok_or(Error::InvalidDnsName)?;
		// URL brackets delimit IPv6 literals, but aren't part of the TLS server name.
		let host = match &target {
			url::Host::Ipv6(ip) => ip.to_string(),
			_ => target.to_string(),
		};
		let port = url.port().unwrap_or(443);

		// Use the configured host_name override for SNI + cert verification, else the URL host.
		let host_name = self.host_name.clone().unwrap_or(host);
		crate::tls::server_name(&host_name)?;

		// Resolve, adapted to the local socket's family; the dial below races the
		// answers Happy Eyeballs style as they land, so neither a broken family nor a
		// lookup still waiting on its AAAA record can stall the connect.
		let local = self.quic.local_addr();
		#[cfg(feature = "test-support")]
		if self.is_simulated()
			&& addr.addresses().is_none()
			&& let url::Host::Domain(domain) = &target
			&& domain.parse::<net::IpAddr>().is_err()
		{
			return Err(Error::SimResolve(domain.to_string()));
		}
		let candidates = match addr.addresses() {
			Some(addrs) => crate::resolve::Candidates::fixed(addrs.iter().copied()),
			None => crate::resolve::Candidates::resolve(target, port, self.resolution_delay),
		}
		.with_local(local, self.dual_stack);

		if url.scheme() == "http" {
			// Insecure per-connection bootstrap: only honored when no stronger
			// verification is configured, so an attacker controlling the plaintext
			// fetch can't weaken an explicit pin or re-enable disabled verification.
			if self.http_bootstrap {
				// Perform a HTTP request to fetch the certificate fingerprint.
				let mut fingerprint = url.clone();
				fingerprint.set_path("/certificate.sha256");
				fingerprint.set_query(None);
				fingerprint.set_fragment(None);

				tracing::warn!(url = %RedactedUrl::new(&fingerprint), "performing insecure HTTP request for certificate");

				// Even a plaintext fetch builds reqwest's TLS stack, which panics without a
				// process default when another crate in the graph builds it as `rustls-no-provider`.
				crate::crypto::install_default();

				let resp = reqwest::get(fingerprint.as_str())
					.await
					.map_err(|err| Error::FetchFingerprint(crate::error::message(err)))?;
				let status = resp.status().as_u16();
				let resp = resp.error_for_status().map_err(|_| Error::FingerprintStatus(status))?;

				let fingerprint = resp
					.text()
					.await
					.map_err(|err| Error::ReadFingerprint(crate::error::message(err)))?;
				let fingerprint = crate::tls::parse_fingerprint(&fingerprint)
					.map_err(|err| Error::InvalidFingerprint(err.to_string()))?;

				let verifier = FingerprintVerifier::new(config.crypto_provider().clone(), vec![fingerprint])?;
				config.dangerous().set_certificate_verifier(Arc::new(verifier));
				trusted = false;
			} else {
				tracing::warn!(
					"ignoring insecure http:// fingerprint bootstrap; using the configured TLS verification"
				);
			}

			url.set_scheme("https").expect("failed to set scheme");
		}

		let alpns: Vec<Vec<u8>> = match url.scheme() {
			"https" => vec![web::ALPN.as_bytes().to_vec()],
			"moqt" | "moql" => versions.alpns().iter().map(|alpn| alpn.as_bytes().to_vec()).collect(),
			_ => return Err(Error::InvalidScheme),
		};

		config.alpn_protocols = alpns;
		if let Some(keylog) = &self.keylog {
			config.key_log = keylog.clone();
		}

		let mut config = driver::client::Config::new(Arc::new(config));
		config.transport = self.transport.clone();

		tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting");

		// Race only the QUIC handshake: the winner alone performs the WebTransport
		// CONNECT below, so the server sees a single request no matter how many
		// addresses were dialed.
		let connection = crate::failover::race(candidates, self.failover_delay, |addr| {
			let connecting = self.quic.connect(&config, addr, &host_name);
			if let Ok(connecting) = &connecting {
				self.dialed(connecting);
			}
			async move { Ok::<_, Error>(connecting?.await?) }
		})
		.await?;
		tracing::Span::current().record("id", connection.stable_id());
		let chain = connection.peer_identity().filter(|_| trusted);

		let session = match url.scheme() {
			"https" => {
				let mut request = web::ConnectRequest::new(url.clone());
				for protocol in versions.alpns() {
					request = request.with_protocol(protocol.to_string());
				}
				web::Session::connect(connection, request)
					.await
					.map_err(map_client_error)?
			}
			"moqt" | "moql" => web::Session::raw(connection),
			_ => return Err(Error::UnsupportedScheme(url.scheme().to_string())),
		};

		Ok(crate::client::Reached {
			watch: Some(session.connection().watch()),
			session,
			chain,
		})
	}
}

impl Error {
	/// [`Never`](moq_net::Retry::Never) for a URL this backend can never dial, else
	/// [`Same`](moq_net::Retry::Same). See [`crate::Error::retry`].
	pub(crate) fn retry(&self) -> moq_net::Retry {
		match self {
			Self::InvalidDnsName | Self::InvalidScheme | Self::UnsupportedScheme(_) => moq_net::Retry::Never,
			_ => moq_net::Retry::Same,
		}
	}

	pub(crate) fn connect_error(&self) -> Option<crate::ConnectError> {
		match self {
			Self::ConnectRejected(err) => Some(*err),
			Self::Client {
				status: Some(status), ..
			} => crate::ConnectError::from_status_u16(*status),
			Self::Failover(failures) => failures.iter().find_map(|failure| failure.error.connect_error()),
			_ => None,
		}
	}

	/// The HTTP status a server answered with, if it answered with one at all.
	///
	/// Two places see a real status: the insecure `http://` fingerprint bootstrap, and the
	/// WebTransport CONNECT response. See [`crate::Error::status`].
	pub(crate) fn status(&self) -> Option<u16> {
		match self {
			Self::FingerprintStatus(status) => Some(*status),
			Self::Client { status, .. } => *status,
			// Every raced address has to have answered, and answered with something not worth
			// repeating, before the set counts as settled: one address refusing says nothing about
			// the others, which may simply have been unroutable.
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

/// Map a driver endpoint failure onto the public error, which names no driver type.
fn endpoint_error(err: driver::endpoint::Error) -> Error {
	match err {
		driver::endpoint::Error::Config(err) => Error::Config(err),
		driver::endpoint::Error::Io(err) => Error::CreateEndpoint(err),
	}
}

fn map_client_error(err: web::Error) -> Error {
	let status = client_status(&err);
	match status.and_then(crate::ConnectError::from_status_u16) {
		Some(rejected) => rejected.into(),
		None => Error::Client {
			status,
			message: crate::error::message(err),
		},
	}
}

/// The HTTP status the server answered the WebTransport CONNECT with, when it answered with one at
/// all (as opposed to the connection failing underneath the request).
///
/// Both classifications read this: [`map_client_error`] turns an auth status into a
/// [`crate::ConnectError`], and [`Error::status`] hands it to the caller, whose backoff consults
/// the status. A `404` or `405` is the server's settled answer, so retrying
/// it just burns the reconnect budget on a URL that will never work.
fn client_status(err: &web::Error) -> Option<u16> {
	match err {
		web::Error::Handshake(web::HandshakeError::Status(status)) => Some(*status),
		_ => None,
	}
}

// ── Server ──────────────────────────────────────────────────────────

pub(crate) struct Server {
	pub quic: driver::endpoint::Endpoint,
	/// Whether the listening socket reaches IPv4 destinations as well as its own family.
	dual_stack: bool,
	/// Whether it listens on a simulated host.
	#[cfg(feature = "test-support")]
	simulated: bool,
	/// Builds each accepted client's identity against the listener's current roots.
	pub(crate) tls: crate::tls::Serve,
	/// Reloads the QUIC-LB peers for as long as the server runs.
	_peers: Option<crate::util::Watcher>,
	pre_handshake: Option<PreHandshakeAdmission>,
}

#[derive(Clone)]
pub(crate) struct PreHandshakeAdmission {
	max_per_source: usize,
	active: Arc<Mutex<HashMap<net::IpAddr, usize>>>,
}

pub(crate) struct PreHandshakePermit {
	admission: PreHandshakeAdmission,
	source: net::IpAddr,
}

/// Group IPv6 sources by routed /64 while keeping IPv4 addresses canonical.
fn source_key(ip: net::IpAddr) -> net::IpAddr {
	match ip.to_canonical() {
		net::IpAddr::V4(ip) => net::IpAddr::V4(ip),
		net::IpAddr::V6(ip) => {
			let segments = ip.segments();
			net::IpAddr::V6(net::Ipv6Addr::new(
				segments[0],
				segments[1],
				segments[2],
				segments[3],
				0,
				0,
				0,
				0,
			))
		}
	}
}

impl Drop for PreHandshakePermit {
	fn drop(&mut self) {
		let Ok(mut active) = self.admission.active.lock() else {
			return;
		};
		let Some(count) = active.get_mut(&self.source) else {
			return;
		};
		*count -= 1;
		if *count == 0 {
			active.remove(&self.source);
		}
	}
}

impl PreHandshakeAdmission {
	fn enter(&self, source: net::IpAddr) -> Option<PreHandshakePermit> {
		let mut active = self.active.lock().ok()?;
		let count = active.entry(source).or_default();
		if *count >= self.max_per_source {
			return None;
		}
		*count += 1;
		Some(PreHandshakePermit {
			admission: self.clone(),
			source,
		})
	}
}

pub(crate) struct Options {
	pub config: listen::Config,
	pub quic: crate::quic::Config,
	pub member: Option<listen::Socket>,
	pub tls: crate::tls::Serve,
	pub demux: super::demux::Demux,
	/// Bind on this simulated host instead of a UDP socket.
	#[cfg(feature = "test-support")]
	pub sim: Option<driver::sim::Host>,
}

impl Server {
	pub fn new(options: Options) -> Result<Self> {
		let Options {
			config,
			quic,
			member,
			tls: served,
			demux,
			#[cfg(feature = "test-support")]
			sim,
		} = options;
		let quic = quic.resolve();
		let mut transport = transport(&quic, "server")?;
		// Held back until admission, when moq-net opens the configured window
		// (`moq_net::Server::with_receive_window`).
		transport.limits.receive_window = std::num::NonZeroU64::new(moq_net::transport::SETUP_RECEIVE_WINDOW);
		let keylog = quic
			.keylog
			.as_deref()
			.map(crate::tls::KeyLog::open)
			.transpose()?
			.map(Arc::new);

		// H3 is last because it requires WebTransport framing which not all H3 endpoints support.
		let mut alpns: Vec<Vec<u8>> = config
			.versions()
			.alpns()
			.iter()
			.map(|alpn| alpn.as_bytes().to_vec())
			.collect();
		alpns.push(web::ALPN.as_bytes().to_vec());

		let mut tls = (*served.config(alpns)?).clone();
		if let Some(keylog) = keylog {
			tls.key_log = keylog;
		}

		// The endpoint, and so its forwards, run on the provider the served TLS was built on.
		let provider = tls.crypto_provider().clone();
		let mut server = driver::server::Config::new(Arc::new(tls));
		server.transport = transport;
		// Advertise the preferred_address transport parameter (RFC 9000 §9.6).
		// The driver allocates a fresh CID + reset token for the address during the handshake.
		server.preferred_address_v4 = config.preferred_v4;
		server.preferred_address_v6 = config.preferred_v6;

		let listen = config
			.bind
			.as_ref()
			.map(crate::listen::Bind::resolve)
			.transpose()
			.map_err(Error::ResolveBind)?
			.unwrap_or(crate::server::DEFAULT_BIND);
		let load_balancer = config.load_balancer();

		let mut endpoint_config = driver::endpoint::Config::default().with_server(server);
		// The demux, and the shard steering filter, tell QUIC from the WebRTC media
		// path by the fixed bit, so peers must never be invited to clear it.
		endpoint_config.grease_quic_bit = false;
		// It also keys the default connection ID generator. The ones below validate a
		// predecessor's IDs without it.
		if let Some(secret) = &config.reset.secret {
			let secret = crate::secret::Secret::read(secret).map_err(Error::ResetSecret)?;
			endpoint_config.reset_secret = Some(*secret.as_bytes());
		}

		let mut forward = None;
		// Configure connection ID generator with server ID if provided
		if let Some(shard) = member.as_ref().map(listen::Socket::shard) {
			if load_balancer.is_some() {
				return Err(Error::ShardWithQuicLb);
			}
			tracing::debug!(
				index = shard.index(),
				count = shard.count(),
				"encoding the shard in connection IDs"
			);
			endpoint_config.cid_generator = Some(Arc::new(move || {
				let mut cids = kuic::RandomConnectionIdGenerator::default();
				cids.set_shard(shard.index(), shard.count())
					.set_generations(shard.generations());
				Box::new(cids)
			}));
		} else if let Some(load_balancer) = load_balancer {
			let server_id = load_balancer.id;
			let nonce_len = load_balancer.nonce;
			if nonce_len < 4 {
				return Err(Error::QuicLbNonceTooSmall);
			}

			let cid_len = 1 + server_id.len() + nonce_len;
			if cid_len > 20 {
				return Err(Error::QuicLbCidTooLong(cid_len));
			}

			tracing::info!(
				?server_id,
				nonce_len,
				"using QUIC-LB compatible connection ID generation"
			);
			if let Some(config) = &load_balancer.forward {
				forward = Some(Forwarding::start(
					config,
					&server_id,
					endpoint_config.max_udp_payload_size,
					&provider,
				)?);
			}
			endpoint_config.cid_generator = Some(Arc::new(move || {
				Box::new(driver::forward::ServerIdGenerator::new(&server_id.0, nonce_len))
			}));
		}

		// A group socket was released only after every member bound and the
		// steering filter covered the final array.
		#[cfg(feature = "test-support")]
		let simulated = match &sim {
			Some(host) => {
				let (socket, seed) = host.bind(listen.port()).map_err(Error::BindSocket)?;
				endpoint_config.rng_seed = Some(seed);
				Some(driver::endpoint::Socket::from(socket))
			}
			None => None,
		};
		#[cfg(not(feature = "test-support"))]
		let simulated = None;
		#[cfg(feature = "test-support")]
		let on_sim = simulated.is_some();
		// A simulated host has one concrete address, so it reaches only its own family.
		let (socket, dual_stack) = match simulated {
			Some(socket) => (socket, false),
			None => {
				let socket = match member {
					Some(member) => member.into_inner(),
					None => crate::bind::udp(crate::bind::Udp::new(listen)).map_err(Error::BindSocket)?,
				};
				let dual_stack = crate::bind::udp_is_dual_stack(&socket);
				(socket.into(), dual_stack)
			}
		};
		let (forward, peers) = forward
			.map(|Forwarding { forward, watcher }| (forward, watcher))
			.unzip();
		let quic = driver::endpoint::Endpoint::start(endpoint_config, socket, forward, |socket| demux.wrap(socket))
			.map_err(endpoint_error)?;
		demux.attach(&quic);
		#[cfg(any(feature = "_relay", test))]
		let pre_handshake = config.pre_handshake.map(|policy| PreHandshakeAdmission {
			max_per_source: policy.max_per_source.get(),
			active: Arc::new(Mutex::new(HashMap::new())),
		});
		#[cfg(not(any(feature = "_relay", test)))]
		let pre_handshake = None;

		Ok(Self {
			quic,
			dual_stack,
			#[cfg(feature = "test-support")]
			simulated: on_sim,
			tls: served,
			_peers: peers,
			pre_handshake,
		})
	}

	/// Dial from this server's endpoint; see [`Dialer`].
	pub fn dialer(&self) -> Dialer {
		Dialer {
			endpoint: self.quic.clone(),
			dual_stack: self.dual_stack,
			#[cfg(feature = "test-support")]
			simulated: self.simulated,
		}
	}

	#[cfg(test)]
	pub fn accept(&self) -> impl std::future::Future<Output = Option<driver::endpoint::Incoming>> + '_ {
		self.quic.accept()
	}

	pub(crate) async fn accept_with_admission(
		&self,
	) -> Option<(driver::endpoint::Incoming, Option<PreHandshakePermit>)> {
		loop {
			let incoming = self.quic.accept().await?;
			let Some(admission) = &self.pre_handshake else {
				return Some((incoming, None));
			};
			let Some(incoming) = incoming.validate_address() else {
				continue;
			};
			let Some(permit) = admission.enter(source_key(incoming.remote_address().ip())) else {
				incoming.refuse();
				continue;
			};
			return Some((incoming, Some(permit)));
		}
	}

	pub fn certificates(&self) -> crate::tls::Certificates {
		self.tls.certificates()
	}

	pub fn local_addr(&self) -> net::SocketAddr {
		self.quic.local_addr()
	}

	/// Close every connection without waiting for the closes to go out, as a drop must.
	pub fn close(&self) {
		drop(self.quic.close(driver::VarInt::from_u32(0), "server shutdown"));
	}

	/// Close every connection, wait until each has sent its close to the peer,
	/// then release the socket.
	pub async fn shutdown(self) {
		self.closer().close().await;
	}

	/// A handle that closes this server's connections from wherever its owner
	/// went, for a worker that has to flush them before its runtime is dropped.
	pub fn closer(&self) -> Closer {
		Closer(self.quic.clone())
	}
}

/// Closes a [`Server`]'s connections without owning it; see [`Server::closer`].
pub(crate) struct Closer(driver::endpoint::Endpoint);

impl Closer {
	/// Close every connection, wait until each has sent its close to the peer, then release
	/// the socket.
	pub async fn close(self) {
		self.0.close(driver::VarInt::from_u32(0), "server shutdown").await;
	}
}

// ── QuicRequest ─────────────────────────────────────────────────────

/// A raw QUIC connection request without WebTransport framing (QUIC backend).
/// Accept a QUIC connection, negotiate WebTransport or raw moq, and complete the
/// handshake (a `200 OK` for WebTransport). Returns the established session, the request
/// URL and validated mTLS identity (both captured before the response consumes the
/// request), and the dialed authority (the CONNECT authority on WebTransport, the TLS
/// SNI on raw QUIC). Raw QUIC carries no request URL (the path rides the SETUP instead).
pub(crate) fn accept(
	conn: driver::endpoint::Incoming,
	alpns: Vec<&'static str>,
	tls: crate::tls::Serve,
) -> BoxFuture<'static, Result<crate::server::Accepted<web::Session>>> {
	Box::pin(async move {
		let mut conn = conn.accept()?;

		let handshake = conn.handshake_data().await?;
		let alpn = handshake.alpn.ok_or(Error::MissingAlpn)?;
		let alpn = String::from_utf8(alpn)?;
		let host = handshake.server_name.unwrap_or_default();

		let remote = conn.remote_address();
		tracing::debug!(%host, ip = %remote, %alpn, "accepting");

		let link = crate::server::Link {
			remote: Some(remote),
			local: None,
			server_name: (!host.is_empty()).then(|| host.clone()),
			alpn: None,
		};

		match alpn.as_str() {
			web::ALPN => {
				// Start HTTP/3 before the handshake completes, so our SETTINGS go out as 0.5-RTT
				// data. Wait for the CONNECT request, then capture its URL and mTLS identity before
				// the response consumes it.
				let conn = conn.into_half_rtt();
				tracing::Span::current().record("id", conn.stable_id());
				let request = web::Request::accept(conn)
					.await
					.map_err(|err| Error::RecvRequest(crate::error::message(err)))?;
				tracing::debug!(%host, ip = %remote, %alpn, "accepted");
				let url = Some(request.request().url.clone());
				let identity = request.connection().peer_identity().map(|chain| tls.peer(chain));
				// The authority the client put in its CONNECT URL.
				let authority = request
					.request()
					.url
					.host_str()
					.filter(|h| !h.is_empty())
					.map(str::to_owned);

				let mut response = web::ConnectResponse::new(http::StatusCode::OK);
				let mut link = link;
				if let Some(protocol) = request.request().protocols.iter().find(|p| alpns.contains(&p.as_str())) {
					response = response.with_protocol(protocol);
					link.alpn = Some(protocol.clone());
				}
				let session = request
					.respond(response)
					.await
					.map_err(|err| Error::Server(crate::error::message(err)))?;
				Ok(crate::server::Accepted {
					session,
					url,
					identity,
					authority,
					link,
				})
			}
			// Recognize any moq ALPN this server actually offered (its configured versions),
			// not the global default set. rustls only negotiates an ALPN the server offered, so
			// this also covers versions omitted from `moq_net::ALPNS` but enabled
			// in this server's configuration.
			alpn if alpns.contains(&alpn) => {
				let conn = conn.await.map_err(|err| Error::Establish(crate::error::message(err)))?;
				tracing::Span::current().record("id", conn.stable_id());
				tracing::debug!(%host, ip = %remote, %alpn, "accepted");
				let identity = conn.peer_identity().map(|chain| tls.peer(chain));
				// Raw QUIC carries no request URL; the path rides the SETUP. The TLS SNI is the
				// only authority the client can offer here, and it is optional.
				let authority = (!host.is_empty()).then_some(host);
				let session = web::Session::raw(conn);
				Ok(crate::server::Accepted {
					session,
					url: None,
					identity,
					authority,
					link: crate::server::Link {
						alpn: Some(alpn.to_string()),
						..link
					},
				})
			}
			_ => Err(Error::UnsupportedAlpn(alpn)),
		}
	})
}

// ── Forwarding ──────────────────────────────────────────────────────

/// A forward socket, and the watcher that keeps its peers current.
struct Forwarding {
	forward: driver::forward::Forward,
	watcher: crate::util::Watcher,
}

impl Forwarding {
	fn start(
		config: &crate::quic::Forward,
		id: &ServerId,
		max_udp_payload_size: u16,
		provider: &crate::crypto::Provider,
	) -> Result<Self> {
		let key = crate::secret::Secret::read(&config.key).map_err(Error::ForwardKey)?;
		let sha = crate::crypto::Sha256::new(provider).ok_or(Error::Config(driver::ConfigError::MissingSuite(
			rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
		)))?;
		let key = driver::forward::Key::new(sha, key.as_bytes());
		let peers = driver::forward::Peers::default();
		peers.set(read_peers(&config.peers, id, config.bind)?);

		let reload = peers.clone();
		let (path, own, bind) = (config.peers.clone(), id.clone(), config.bind);
		let watcher = crate::util::watch(std::slice::from_ref(&config.peers), move || {
			match read_peers(&path, &own, bind) {
				Ok(map) => {
					reload.set(map);
					tracing::info!(path = %path.display(), "reloaded QUIC-LB peers");
				}
				Err(err) => tracing::warn!(%err, "failed to reload QUIC-LB peers; retaining the previous ones"),
			}
		})
		.map_err(Error::WatchPeers)?;

		let socket = std::net::UdpSocket::bind(config.bind).map_err(Error::BindForward)?;
		let forward = driver::forward::Forward::new(socket, &id.0, peers, key, max_udp_payload_size)
			.map_err(Error::BindForward)?;
		tracing::info!(bind = %config.bind, "forwarding QUIC-LB packets");
		Ok(Self { forward, watcher })
	}
}

/// The peers file's server IDs, each with the address its packets forward to.
#[cfg(feature = "toml")]
fn parse_peers(text: &str) -> std::result::Result<std::collections::HashMap<ServerId, net::SocketAddr>, String> {
	toml::from_str(text).map_err(|err| err.to_string())
}

/// The peers file is TOML, which this build cannot parse.
#[cfg(not(feature = "toml"))]
fn parse_peers(_text: &str) -> std::result::Result<std::collections::HashMap<ServerId, net::SocketAddr>, String> {
	Err("parsing it needs the moq-tokio `toml` feature".to_string())
}

/// Read the peers file, skipping this server's own entry.
///
/// Refuses the whole file for one bad entry, so a typo cannot quietly strand that server's
/// clients: a server ID of another length, which this server's connection IDs could not carry,
/// or an address it cannot send to or accept from.
fn read_peers(path: &std::path::Path, own: &ServerId, bind: net::SocketAddr) -> Result<driver::forward::Map> {
	let invalid = |reason: String| Error::ForwardPeers {
		path: path.to_owned(),
		reason,
	};
	let text = std::fs::read_to_string(path).map_err(|err| invalid(err.to_string()))?;
	let peers = parse_peers(&text).map_err(invalid)?;

	let mut map = driver::forward::Map::default();
	for (id, addr) in peers {
		if id.len() != own.len() {
			return Err(invalid(format!(
				"{id:?} is not {} bytes like this server's ID",
				own.len()
			)));
		}
		if addr.ip().is_unspecified() || addr.is_ipv4() != bind.is_ipv4() {
			return Err(invalid(format!(
				"{id:?} has an address {bind} cannot forward to: {addr}"
			)));
		}
		if id != *own {
			map.insert(&id.0, addr);
		}
	}
	Ok(map)
}

#[cfg(test)]
mod tests {
	use super::*;
	use url::Url;

	#[test]
	fn pre_handshake_admission_is_bounded_per_source_and_independent() {
		let admission = PreHandshakeAdmission {
			max_per_source: 1,
			active: Arc::new(Mutex::new(HashMap::new())),
		};
		let first = admission
			.enter("192.0.2.1".parse().unwrap())
			.expect("first source slot");
		assert!(
			admission.enter("192.0.2.1".parse().unwrap()).is_none(),
			"a source exceeds its budget"
		);
		let second = admission
			.enter("192.0.2.2".parse().unwrap())
			.expect("second source is independent");
		drop(first);
		assert!(
			admission.enter("192.0.2.1".parse().unwrap()).is_some(),
			"the slot is released"
		);
		drop(second);
	}

	#[test]
	fn ipv6_sources_share_a_slash_sixty_four_budget() {
		let admission = PreHandshakeAdmission {
			max_per_source: 1,
			active: Arc::new(Mutex::new(HashMap::new())),
		};
		let first = admission
			.enter(source_key("2001:db8:1:2:3::1".parse().unwrap()))
			.unwrap();
		assert!(
			admission
				.enter(source_key("2001:db8:1:2:4::1".parse().unwrap()))
				.is_none()
		);
		drop(first);
	}

	#[cfg(feature = "test-support")]
	fn sim_server(
		network: &driver::sim::Network,
		addr: net::SocketAddr,
		pre_handshake: Option<listen::PreHandshake>,
	) -> Server {
		let config = listen::Config {
			bind: Some(listen::Bind::Addr(addr)),
			tls: crate::tls::generated(),
			pre_handshake,
			..Default::default()
		};
		let tls = config.tls.load().unwrap();
		Server::new(Options {
			config,
			quic: Default::default(),
			member: None,
			tls,
			demux: Default::default(),
			sim: Some(network.host(addr.ip())),
		})
		.expect("sim server init")
	}

	#[cfg(feature = "test-support")]
	fn sim_client(
		network: &driver::sim::Network,
		bind: net::SocketAddr,
		fingerprints: Vec<String>,
	) -> (Client, rustls::ClientConfig) {
		let mut tls_config = crate::tls::Connect::default();
		tls_config.fingerprint = fingerprints;
		let config = connect::Config {
			bind: Some(bind),
			tls: tls_config,
			..Default::default()
		};
		let tls = config.tls.build().expect("tls config");
		let client = Client::simulated(
			&config,
			&crate::quic::Config::default(),
			tls.crypto_provider().clone(),
			network.host(bind.ip()),
		)
		.expect("sim client init");
		(client, tls)
	}

	#[cfg(feature = "test-support")]
	#[test]
	fn pre_handshake_validates_unvalidated_and_admits_validated_sources() {
		const LATENCY: Duration = Duration::from_millis(50);
		const RTT: Duration = Duration::from_millis(100);

		kio::clock::sim::run(async {
			let network = driver::sim::Network::new(1);
			let protected_addr: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
			let public_addr: net::SocketAddr = "10.0.0.1:443".parse().unwrap();
			let client_addr: net::SocketAddr = "10.0.0.2:4433".parse().unwrap();
			let public_client_addr: net::SocketAddr = "10.0.0.2:4434".parse().unwrap();

			let protected = sim_server(
				&network,
				protected_addr,
				Some(listen::PreHandshake {
					max_per_source: std::num::NonZeroUsize::new(1).unwrap(),
				}),
			);
			let public = sim_server(&network, public_addr, None);

			let path = driver::sim::Path {
				latency: LATENCY,
				link: driver::sim::Link::default(),
			};
			for (a, b) in [(client_addr, protected_addr), (public_client_addr, public_addr)] {
				network.path(a, b, |p| *p = path.clone());
				network.path(b, a, |p| *p = path.clone());
			}

			let versions = moq_net::Versions::default();
			let alpns: Vec<Vec<u8>> = versions.alpns().iter().map(|a| a.as_bytes().to_vec()).collect();

			let mut protected_tls = crate::tls::Connect::default();
			protected_tls.fingerprint = protected.certificates().fingerprints();
			let mut protected_rustls = protected_tls.build().expect("protected tls");
			protected_rustls.alpn_protocols = alpns.clone();
			let protected_cfg = driver::client::Config::new(Arc::new(protected_rustls));
			let client_ep = network
				.endpoint(client_addr, driver::endpoint::Config::default())
				.expect("client endpoint");

			// 1. An unvalidated source dialing the protected listener pays a Retry round-trip.
			let start = kio::clock::Instant::now();
			let dial1 = client_ep.connect(&protected_cfg, protected_addr, "localhost").unwrap();
			let accept1 = async {
				let (incoming, permit) = protected.accept_with_admission().await.expect("incoming");
				assert!(permit.is_some(), "protected listener issues a pre-handshake permit");
				let accepted = super::accept(incoming, versions.alpns(), protected.tls.clone()).await;
				drop(permit);
				accepted
			};
			let (_conn1, _srv1) = kio::clock::timeout(Duration::from_secs(5), async {
				tokio::try_join!(
					async { dial1.await.map_err(|e| Error::Establish(e.to_string())) },
					accept1
				)
			})
			.await
			.expect("unvalidated handshake timed out")
			.expect("unvalidated handshake failed");
			let unvalidated_elapsed = kio::clock::Instant::now() - start;

			// 2. The public listener does not require Retry, so a fresh source completes one RTT sooner.
			let mut public_tls = crate::tls::Connect::default();
			public_tls.fingerprint = public.certificates().fingerprints();
			let mut public_rustls = public_tls.build().expect("public tls");
			public_rustls.alpn_protocols = alpns;
			let public_cfg = driver::client::Config::new(Arc::new(public_rustls));
			let public_ep = network
				.endpoint(public_client_addr, driver::endpoint::Config::default())
				.expect("public client endpoint");

			let start = kio::clock::Instant::now();
			let dial_pub = public_ep.connect(&public_cfg, public_addr, "localhost").unwrap();
			let accept_pub = async {
				let (incoming, permit) = public.accept_with_admission().await.expect("public incoming");
				assert!(permit.is_none(), "public listener has no pre-handshake permit");
				super::accept(incoming, versions.alpns(), public.tls.clone()).await
			};
			let (_pub_conn, _pub_srv) = kio::clock::timeout(Duration::from_secs(5), async {
				tokio::try_join!(
					async { dial_pub.await.map_err(|e| Error::Establish(e.to_string())) },
					accept_pub
				)
			})
			.await
			.expect("public handshake timed out")
			.expect("public handshake failed");
			let public_elapsed = kio::clock::Instant::now() - start;

			assert!(
				unvalidated_elapsed.saturating_sub(public_elapsed) > RTT / 2,
				"protected listener should add a Retry RTT (unvalidated={unvalidated_elapsed:?}, public={public_elapsed:?})"
			);

			// 3. Once the server's NEW_TOKEN reaches the client's TokenMemoryCache, a subsequent
			// dial from the same validated address skips Retry.
			kio::clock::sleep(RTT).await;
			let start = kio::clock::Instant::now();
			let dial2 = client_ep.connect(&protected_cfg, protected_addr, "localhost").unwrap();
			let accept2 = async {
				let (incoming, permit) = protected.accept_with_admission().await.expect("validated incoming");
				assert!(permit.is_some());
				let accepted = super::accept(incoming, versions.alpns(), protected.tls.clone()).await;
				drop(permit);
				accepted
			};
			let (_conn2, _srv2) = kio::clock::timeout(Duration::from_secs(5), async {
				tokio::try_join!(
					async { dial2.await.map_err(|e| Error::Establish(e.to_string())) },
					accept2
				)
			})
			.await
			.expect("validated handshake timed out")
			.expect("validated handshake failed");
			let validated_elapsed = kio::clock::Instant::now() - start;

			assert!(
				unvalidated_elapsed.saturating_sub(validated_elapsed) > RTT / 2,
				"validated source should skip Retry (unvalidated={unvalidated_elapsed:?}, validated={validated_elapsed:?})"
			);

			protected.shutdown().await;
			public.shutdown().await;
		});
	}

	#[cfg(feature = "test-support")]
	#[test]
	fn pre_handshake_saturation_refuses_source_without_blocking_peers_sessions_dials_or_public_listener() {
		kio::clock::sim::run(async {
			let network = driver::sim::Network::new(2);
			let protected_addr: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
			let public_addr: net::SocketAddr = "10.0.0.1:443".parse().unwrap();
			let remote_addr: net::SocketAddr = "10.0.0.3:4443".parse().unwrap();
			let source_a: net::IpAddr = "10.0.0.2".parse().unwrap();
			let source_b: net::IpAddr = "10.0.0.4".parse().unwrap();

			let protected = sim_server(
				&network,
				protected_addr,
				Some(listen::PreHandshake {
					max_per_source: std::num::NonZeroUsize::new(1).unwrap(),
				}),
			);
			let public = sim_server(&network, public_addr, None);
			let remote = sim_server(&network, remote_addr, None);

			let versions = moq_net::Versions::default();
			let protected_url: Url = format!("moqt://{protected_addr}/.cluster/test").parse().unwrap();
			let public_url: Url = format!("moqt://{public_addr}/public").parse().unwrap();
			let remote_url: Url = format!("moqt://{remote_addr}/remote").parse().unwrap();

			// 1. Establish an existing session from source A before saturation.
			let (client_a0, tls_a0) = sim_client(
				&network,
				net::SocketAddr::new(source_a, 0),
				protected.certificates().fingerprints(),
			);
			let (existing_client, existing_server) = kio::clock::timeout(Duration::from_secs(5), async {
				let dial = client_a0.connect(&tls_a0, protected_url.clone().into(), &versions);
				let accept = async {
					let (incoming, permit) = protected.accept_with_admission().await.expect("existing incoming");
					let accepted = super::accept(incoming, versions.alpns(), protected.tls.clone()).await;
					drop(permit);
					accepted
				};
				tokio::try_join!(dial, accept)
			})
			.await
			.expect("existing session timed out")
			.expect("existing session failed");

			// 2. Saturate source A's pre-handshake budget (max_per_source = 1) by holding an admitted
			// incoming attempt before its TLS handshake completes.
			let (client_a1, tls_a1) = sim_client(
				&network,
				net::SocketAddr::new(source_a, 0),
				protected.certificates().fingerprints(),
			);
			let versions_a1 = versions.clone();
			let url_a1 = protected_url.clone();
			let _in_flight_a1 = kio::clock::sim::spawn(async move {
				let _ = client_a1.connect(&tls_a1, url_a1.into(), &versions_a1).await;
			});
			let (held_incoming, held_permit) =
				kio::clock::timeout(Duration::from_secs(5), protected.accept_with_admission())
					.await
					.expect("saturating dial timed out")
					.expect("saturating incoming");
			assert!(held_permit.is_some());

			// 3a. While source A's slot is held, another dial from source A is refused.
			let (client_a2, tls_a2) = sim_client(
				&network,
				net::SocketAddr::new(source_a, 0),
				protected.certificates().fingerprints(),
			);
			let res_a2 = kio::clock::timeout(Duration::from_secs(5), async {
				let dial = client_a2.connect(&tls_a2, protected_url.clone().into(), &versions);
				let accept = protected.accept_with_admission();
				tokio::select! {
					res = dial => res,
					admitted = accept => panic!("saturated source A must not be admitted: {}", admitted.is_some()),
				}
			})
			.await
			.expect("saturated dial timed out");
			assert!(res_a2.is_err(), "saturated source A's excess dial must be refused");

			// 3b. Still while source A's slot is held, a second peer (source B) connects independently.
			let (client_b, tls_b) = sim_client(
				&network,
				net::SocketAddr::new(source_b, 0),
				protected.certificates().fingerprints(),
			);
			kio::clock::timeout(Duration::from_secs(5), async {
				let dial = client_b.connect(&tls_b, protected_url.clone().into(), &versions);
				let accept = async {
					let (incoming, permit) = protected.accept_with_admission().await.expect("second peer incoming");
					assert_eq!(incoming.remote_address().ip(), source_b);
					assert!(permit.is_some());
					let accepted = super::accept(incoming, versions.alpns(), protected.tls.clone()).await;
					drop(permit);
					accepted
				};
				tokio::try_join!(dial, accept)
			})
			.await
			.expect("second peer dial timed out")
			.expect("independent second peer must connect");

			// 4. The public listener remains unaffected even for saturated source A.
			let (client_pub, tls_pub) = sim_client(
				&network,
				net::SocketAddr::new(source_a, 0),
				public.certificates().fingerprints(),
			);
			kio::clock::timeout(Duration::from_secs(5), async {
				let dial = client_pub.connect(&tls_pub, public_url.into(), &versions);
				let accept = async {
					let (incoming, permit) = public.accept_with_admission().await.expect("public incoming");
					assert!(permit.is_none());
					super::accept(incoming, versions.alpns(), public.tls.clone()).await
				};
				tokio::try_join!(dial, accept)
			})
			.await
			.expect("public dial timed out")
			.expect("public listener must remain independent");

			// 5. Outbound dials from the server's host remain independent.
			let (outbound, outbound_tls) = sim_client(
				&network,
				net::SocketAddr::new(protected_addr.ip(), 0),
				remote.certificates().fingerprints(),
			);
			kio::clock::timeout(Duration::from_secs(5), async {
				let dial = outbound.connect(&outbound_tls, remote_url.into(), &versions);
				let accept = async {
					let (incoming, _) = remote.accept_with_admission().await.expect("remote incoming");
					super::accept(incoming, versions.alpns(), remote.tls.clone()).await
				};
				tokio::try_join!(dial, accept)
			})
			.await
			.expect("outbound dial timed out")
			.expect("outbound dial must remain independent");

			// 6. Existing established sessions remain independent.
			let send = async {
				let mut stream = existing_client
					.session
					.open_uni(Default::default())
					.await
					.expect("open uni");
				stream.write_all(&b"still-open"[..]).await.expect("write");
				let _finished = stream.finish();
			};
			let recv = async {
				let mut stream = existing_server.session.accept_uni().await.expect("accept uni");
				let data = stream.read_to_end(64).await.expect("read");
				assert_eq!(data, b"still-open");
			};
			kio::clock::timeout(Duration::from_secs(5), async { tokio::join!(send, recv) })
				.await
				.expect("existing session traffic timed out");

			// 7. Releasing source A's held pre-handshake permit allows source A to connect again.
			drop(held_incoming);
			drop(held_permit);
			let (client_a3, tls_a3) = sim_client(
				&network,
				net::SocketAddr::new(source_a, 0),
				protected.certificates().fingerprints(),
			);
			kio::clock::timeout(Duration::from_secs(5), async {
				let dial = client_a3.connect(&tls_a3, protected_url.into(), &versions);
				let accept = async {
					let (incoming, permit) = protected.accept_with_admission().await.expect("post-release incoming");
					assert!(permit.is_some());
					let accepted = super::accept(incoming, versions.alpns(), protected.tls.clone()).await;
					drop(permit);
					accepted
				};
				tokio::try_join!(dial, accept)
			})
			.await
			.expect("post-release dial timed out")
			.expect("source A must connect once its slot is released");

			protected.shutdown().await;
			public.shutdown().await;
			remote.shutdown().await;
		});
	}

	#[tokio::test]
	async fn pinned_ipv6_connection() {
		pinned_connection("[::1]:0", None).await;
	}

	#[tokio::test]
	async fn pinned_ipv4_connection() {
		pinned_connection("127.0.0.1:0", None).await;
	}

	#[tokio::test]
	async fn pinned_ipv6_connection_with_host_override() {
		pinned_connection("[::1]:0", Some("localhost")).await;
	}

	/// The certificate fetch goes out without a process-default crypto provider installed,
	/// even when reqwest is built with rustls but no provider.
	#[tokio::test]
	async fn http_dial_needs_no_installed_provider() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = listener.local_addr().unwrap().port();
		tokio::spawn(crate::runtime::boxed(async move {
			let (mut socket, _) = listener.accept().await.unwrap();
			let mut buf = [0; 1024];
			let _ = socket.read(&mut buf).await;
			let _ = socket
				.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
				.await;
		}));

		let config = connect::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			..Default::default()
		};
		let tls = config.tls.build().expect("tls config");
		let client =
			Client::new(&config, &crate::quic::Config::default(), tls.crypto_provider().clone()).expect("client init");
		let url: Url = format!("http://127.0.0.1:{port}/").parse().unwrap();
		let versions = moq_net::Versions::default();
		let result = kio::clock::timeout(Duration::from_secs(5), client.connect(&tls, url.into(), &versions))
			.await
			.expect("dial timed out");
		assert!(
			matches!(result, Err(Error::FingerprintStatus(404))),
			"the fetch should reach the server"
		);
	}

	/// QUIC and the WebRTC media path share the listening port: a QUIC session
	/// connects while a WebRTC peer's ICE check, DTLS, and RTP reach the feed and
	/// its reply leaves from the same port, and a public STUN query is dropped.
	/// The feed lives as long as the listener, without a clone of its demux kept.
	#[tokio::test]
	async fn one_port_serves_quic_and_webrtc() {
		let demux = crate::quic::demux::Demux::default();
		let feed = demux.webrtc();
		let counters = demux.counters().clone();
		let quic = crate::quic::Config::default();
		let config = listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			tls: crate::tls::generated(),
			..Default::default()
		};
		let tls = config.tls.load().unwrap();
		let server = Server::new(Options {
			config,
			quic: quic.clone(),
			member: None,
			tls,
			demux,
			#[cfg(feature = "test-support")]
			sim: None,
		})
		.expect("server init");
		let port = server.local_addr().port();
		let addr = net::SocketAddr::from((net::Ipv4Addr::LOCALHOST, port));

		// Connected, so stray loopback traffic from parallel tests can't reach the peer.
		let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		peer.connect(addr).await.unwrap();
		let check: &[u8] = &[
			0x00, 0x01, 0x00, 0x08, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0x00, 0x06, 0x00,
			0x03, b'a', b':', b'b', 0,
		];
		let query = &check[..20];
		let query = [&[0x00, 0x01, 0x00, 0x00][..], &query[4..]].concat();
		let sent: [&[u8]; 3] = [check, &[0x16, 0xfe, 0xfd, 1], &[0x80, 0x00, 0, 1]];
		peer.send(&query).await.unwrap();
		for datagram in sent {
			peer.send(datagram).await.unwrap();
		}

		let mut tls_config = crate::tls::Connect::default();
		tls_config.fingerprint = server.certificates().fingerprints();
		let config = connect::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			tls: tls_config,
			..Default::default()
		};
		let tls = config.tls.build().expect("tls config");
		let client = Client::new(&config, &quic, tls.crypto_provider().clone()).expect("client init");
		let url: Url = format!("moqt://localhost:{port}/test").parse().unwrap();
		let versions = moq_net::Versions::default();
		let dial = client.connect(&tls, url.into(), &versions);
		let accept = async {
			let incoming = server.accept().await.expect("incoming connection");
			super::accept(incoming, versions.alpns(), server.tls.clone()).await
		};
		let webrtc = async {
			let mut received = Vec::new();
			for _ in sent {
				let datagram = feed.recv().await.expect("feed open");
				assert_eq!(datagram.remote, peer.local_addr().unwrap());
				received.push(datagram.data.to_vec());
			}
			feed.send(&kuic_sock::udp::Transmit {
				destination: peer.local_addr().unwrap(),
				ecn: None,
				contents: b"reply",
				segment_size: None,
				src_ip: None,
			})
			.await
			.unwrap();
			let mut buf = [0; 16];
			let (len, from) = peer.recv_from(&mut buf).await.unwrap();
			(received, buf[..len].to_vec(), from.port())
		};
		let (session, received) = kio::clock::timeout(Duration::from_secs(5), async {
			let (session, received) = tokio::join!(async { tokio::try_join!(dial, accept) }, webrtc);
			(session, received)
		})
		.await
		.expect("timed out");
		session.expect("QUIC beside WebRTC");

		let (received, reply, from) = received;
		assert_eq!(received, sent.map(<[u8]>::to_vec));
		assert_eq!(reply, b"reply");
		assert_eq!(from, port);
		assert_eq!(counters.get(crate::quic::demux::Discard::Stun), 1);

		server.shutdown().await;
		let end = kio::clock::timeout(Duration::from_secs(5), feed.recv()).await;
		assert!(end.expect("the feed outlived the listener").is_none());
	}

	async fn pinned_connection(bind: &str, host_name: Option<&str>) {
		let quic = crate::quic::Config::default();
		let config = listen::Config {
			bind: Some(bind.parse().unwrap()),
			tls: crate::tls::generated(),
			pre_handshake: Some(listen::PreHandshake {
				max_per_source: std::num::NonZeroUsize::new(4).unwrap(),
			}),
			..Default::default()
		};
		let tls = config.tls.load().unwrap();
		let server = Server::new(Options {
			config,
			quic: quic.clone(),
			member: None,
			tls,
			demux: Default::default(),
			#[cfg(feature = "test-support")]
			sim: None,
		})
		.expect("server init");
		let addr = server.local_addr();
		let mut tls_config = crate::tls::Connect::default();
		tls_config.fingerprint = server.certificates().fingerprints();
		assert!(!tls_config.fingerprint.is_empty());
		tls_config.host_name = host_name.map(str::to_owned);
		let config = connect::Config {
			bind: Some(bind.parse().unwrap()),
			tls: tls_config,
			..Default::default()
		};
		let tls = config.tls.build().expect("tls config");
		let client = Client::new(&config, &quic, tls.crypto_provider().clone()).expect("client init");
		let url: Url = format!("moqt://{addr}/.cluster/test").parse().unwrap();
		let versions = moq_net::Versions::default();
		let dial = client.connect(&tls, url.into(), &versions);
		let accept = async {
			let (incoming, _permit) = server.accept_with_admission().await.expect("incoming connection");
			super::accept(incoming, versions.alpns(), server.tls.clone()).await
		};
		let result = kio::clock::timeout(Duration::from_secs(5), async { tokio::try_join!(dial, accept) })
			.await
			.expect("handshake timed out");
		let (_client, _server) = result.expect("pinned connection failed");
	}

	/// Every window reaches the transport config, and unset windows get our defaults instead
	/// of kuic's.
	#[test]
	fn transport_writes_each_window() {
		let quic = crate::quic::Config {
			receive_window: Some(128 << 20),
			stream_receive_window: Some(8 << 20),
			send_window: Some(32 << 20),
			..Default::default()
		};
		let limits = transport(&quic.resolve(), "client").unwrap().limits;
		assert_eq!(limits.receive_window.unwrap().get(), 128 << 20);
		assert_eq!(limits.stream_receive_window.unwrap().get(), 8 << 20);
		assert_eq!(limits.send_window.unwrap().get(), 32 << 20);

		let limits = transport(&crate::quic::Config::default().resolve(), "client")
			.unwrap()
			.limits;
		assert_eq!(
			limits.receive_window.unwrap().get(),
			crate::quic::DEFAULT_RECEIVE_WINDOW
		);
		assert_eq!(
			limits.stream_receive_window.unwrap().get(),
			crate::quic::DEFAULT_STREAM_RECEIVE_WINDOW
		);
		assert_eq!(limits.send_window.unwrap().get(), crate::quic::DEFAULT_SEND_WINDOW);
	}

	/// Each algorithm builds the controller it is named after.
	#[test]
	fn each_algorithm_builds_its_controller() {
		use crate::quic::CongestionControl;

		let init = kongest::Init::new(kio::clock::Instant::now(), 1200, std::time::Duration::from_millis(333));
		let build = |algorithm: CongestionControl| {
			let factory: Arc<dyn kongest::Factory + Send + Sync> = algorithm.into();
			factory.build(init)
		};

		let cubic = build(CongestionControl::Cubic);
		assert!(cubic.metrics().ssthresh.is_some());
		assert!(!cubic.probes());

		let kbr = build(CongestionControl::Kbr);
		assert!(kbr.probes());
		assert!(kbr.metrics().pacing_rate.is_some());

		let bbr = build(CongestionControl::Bbr);
		assert!(bbr.probes());
		assert!(bbr.metrics().pacing_rate.is_some());

		let unlimited = build(CongestionControl::Unlimited);
		assert_eq!(unlimited.window(), u64::MAX);
		assert!(!unlimited.probes());
	}

	/// What each end of a live loopback connection reports of its congestion controller.
	struct Live {
		client: Controller,
		server: Controller,
	}

	/// Whether a connection offers moq-net a probe target, which only a controller that probes
	/// for bandwidth does, and its congestion window.
	struct Controller {
		probe: bool,
		cwnd: u64,
	}

	impl Controller {
		fn of(conn: &crate::quic::driver::connection::Connection) -> Self {
			Self {
				probe: conn.probe().is_some(),
				cwnd: conn.stats().path.cwnd,
			}
		}
	}

	/// Dials a loopback server with `quic` on both ends.
	async fn live(quic: crate::quic::Config) -> Live {
		let server_config = listen::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			tls: crate::tls::generated(),
			..Default::default()
		};

		let tls = server_config.tls.load().unwrap();
		let server = Server::new(Options {
			config: server_config,
			quic: quic.clone(),
			member: None,
			tls,
			demux: Default::default(),
			#[cfg(feature = "test-support")]
			sim: None,
		})
		.expect("server init");
		let addr = server.local_addr();

		let accepted = tokio::spawn(crate::runtime::boxed(async move {
			let incoming = server.accept().await.expect("no incoming connection");
			let conn = incoming.accept().expect("accept").await.expect("handshake");
			Controller::of(&conn)
		}));

		// tls::Connect has a private field, so it can't be built with a struct literal.
		let mut tls_config = crate::tls::Connect::default();
		tls_config.insecure = Some(true);

		let client_config = connect::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			tls: tls_config,
			..Default::default()
		};

		let tls = client_config.tls.build().expect("tls config");
		let client = Client::new(&client_config, &quic, tls.crypto_provider().clone()).expect("client init");
		// Dial the loopback IP directly so the system resolver is never involved.
		let url: Url = format!("moqt://127.0.0.1:{}", addr.port()).parse().unwrap();

		// Bound the whole connect + accept flow so a handshake regression fails fast
		// instead of stalling CI.
		kio::clock::timeout(Duration::from_secs(5), async move {
			let session = client
				.connect(&tls, url.into(), &moq_net::Versions::default())
				.await
				.expect("connect failed")
				.session;
			Live {
				client: Controller::of(session.connection()),
				server: accepted.await.expect("server task panicked"),
			}
		})
		.await
		.expect("test timed out")
	}

	/// Loopback regression test: with the knob unset, live QUIC connections must run
	/// BBRv3 on both ends, which can probe.
	#[tokio::test]
	async fn default_reaches_the_live_connection() {
		// The knob left unset, the way a binary that never mentions it runs.
		let live = live(crate::quic::Config::default()).await;
		// BBRv3 can probe, so moq-net gets a target to write.
		assert!(live.client.probe, "client controller cannot probe");
		assert!(live.server.probe, "server controller cannot probe");
	}

	/// Loopback test: a configured `cubic` runs both ends' live connections. CUBIC cannot probe,
	/// which BBRv3 can, and has a bounded window, which the unlimited controller does not.
	#[tokio::test]
	async fn cubic_reaches_the_live_connection() {
		let quic = crate::quic::Config {
			congestion_control: Some(crate::quic::CongestionControl::Cubic),
			..Default::default()
		};
		let live = live(quic).await;
		for (end, controller) in [("client", live.client), ("server", live.server)] {
			assert!(!controller.probe, "{end} is not running CUBIC");
			assert!(controller.cwnd < u64::MAX, "{end} is not running CUBIC");
		}
	}

	/// Loopback test: an application's own controller, written against kongest's public API
	/// alone, runs both ends' live connections. Its factory counts its builds, and its fixed
	/// window, which no built-in controller starts at, shows up in each end's stats.
	#[tokio::test]
	async fn custom_reaches_the_live_connection() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		const WINDOW: u64 = 123_457;

		#[derive(Clone)]
		struct Fixed;

		impl kongest::Controller for Fixed {
			fn on_sent(&mut self, _: kongest::Sent, _: &mut kongest::Packet) {}
			fn on_ack(&mut self, _: kongest::Ack<'_>, _: &mut kongest::Delivery) {}
			fn on_loss(&mut self, _: kongest::Loss<'_>, _: &kongest::Delivery) {}
			fn on_ce(&mut self, _: kongest::Ce) {}
			fn on_mtu_update(&mut self, _: u16) {}
			fn window(&self) -> u64 {
				WINDOW
			}
			fn pace(&mut self, _: kongest::Instant, _: u64) -> Option<kongest::Instant> {
				None
			}
			fn clone_box(&self) -> Box<dyn kongest::Controller> {
				Box::new(self.clone())
			}
		}

		#[derive(Default)]
		struct Counting(AtomicUsize);

		impl kongest::Factory for Counting {
			fn build(self: Arc<Self>, _: kongest::Init) -> Box<dyn kongest::Controller> {
				self.0.fetch_add(1, Ordering::Relaxed);
				Box::new(Fixed)
			}
		}

		let factory = Arc::new(Counting::default());
		let quic = crate::quic::Config {
			congestion_control: Some(crate::quic::CongestionControl::Custom(factory.clone())),
			..Default::default()
		};
		let live = live(quic).await;
		for (end, controller) in [("client", live.client), ("server", live.server)] {
			assert_eq!(controller.cwnd, WINDOW, "{end} is not running the custom controller");
		}
		let builds = factory.0.load(Ordering::Relaxed);
		assert!(builds >= 2, "at least one build per end's path, got {builds}");
	}

	/// The peers file skips this server's own entry, so every server can share it, and refuses
	/// the whole file for one entry this server could not forward to.
	#[cfg(feature = "toml")]
	#[test]
	fn peers_file_is_shared_and_refused_whole() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("peers.toml");
		let own: ServerId = "01".parse().unwrap();
		let bind: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
		let read = |body: &str| {
			std::fs::write(&path, body).unwrap();
			read_peers(&path, &own, bind)
		};

		let map = read("\"01\" = \"10.0.0.1:4443\"\n\"02\" = \"10.0.0.2:4443\"\n").unwrap();
		let expected: std::collections::HashMap<Box<[u8]>, net::SocketAddr> =
			[(Box::from(&[2u8][..]), "10.0.0.2:4443".parse().unwrap())].into();
		assert_eq!(map.peers(), &expected);

		for (body, needle) in [
			("\"0203\" = \"10.0.0.2:4443\"\n", "not 1 bytes"),
			("\"02\" = \"[2001:db8::2]:4443\"\n", "cannot forward to"),
			("\"02\" = \"0.0.0.0:4443\"\n", "cannot forward to"),
			("\"zz\" = \"10.0.0.2:4443\"\n", "Invalid character"),
		] {
			let err = read(body).expect_err(body).to_string();
			assert!(err.contains(needle), "{body}: {err}");
		}
	}
}
