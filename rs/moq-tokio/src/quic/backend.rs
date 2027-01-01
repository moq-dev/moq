//! The QUIC backend, used for both WebTransport (`https://`) and raw QUIC (`moqt://`, `moql://`).

use super::{driver, web};
use crate::RedactedUrl;
use crate::connect;
use crate::listen;
use crate::quic::Resolved;
use crate::quic::ServerId;
use futures_util::future::BoxFuture;
#[cfg(feature = "http-cert")]
use moq_crypto::tls::FingerprintVerifier;
#[cfg(feature = "http-cert")]
use moq_net::loopback;
use std::io;
use std::net;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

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

/// The longest body a fingerprint fetch reads: SHA-256 as hex, and a line ending.
#[cfg(feature = "http-cert")]
const MAX_FINGERPRINT: usize = 64 + "\r\n".len();

/// Fetch the certificate fingerprint served at `url`, from that host alone and reading at
/// most [`MAX_FINGERPRINT`] bytes.
#[cfg(feature = "http-cert")]
async fn fetch_fingerprint(url: url::Url) -> Result<[u8; 32]> {
	let fetch = |err: reqwest::Error| Error::FetchFingerprint(crate::error::message(err));
	let mut response = reqwest::Client::builder()
		.connect_timeout(Duration::from_secs(10))
		.timeout(Duration::from_secs(10))
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		// A few compressed bytes could inflate past the bound before it is checked.
		.no_gzip()
		.no_brotli()
		.no_zstd()
		.no_deflate()
		.resolve_to_addrs(loopback::NAME, &loopback::ADDRS)
		.build()
		.map_err(fetch)?
		.get(url)
		.send()
		.await
		.map_err(fetch)?;
	// Not `error_for_status`, which passes a redirect.
	if !response.status().is_success() {
		return Err(Error::FingerprintStatus(response.status().as_u16()));
	}

	let mut body = Vec::new();
	while let Some(chunk) = response
		.chunk()
		.await
		.map_err(|err| Error::ReadFingerprint(crate::error::message(err)))?
	{
		if body.len() + chunk.len() > MAX_FINGERPRINT {
			return Err(Error::InvalidFingerprint(format!(
				"longer than {MAX_FINGERPRINT} bytes"
			)));
		}
		body.extend_from_slice(&chunk);
	}
	let body = std::str::from_utf8(&body).map_err(|err| Error::InvalidFingerprint(err.to_string()))?;
	crate::tls::parse_fingerprint(body).map_err(|err| Error::InvalidFingerprint(err.to_string()))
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
	#[cfg(feature = "_test")]
	#[error("{0} can't be resolved from a simulated host; dial an IP literal or pinned addresses")]
	SimResolve(String),

	/// A client was asked to rebind once it closed, or to a fixed port with no socket left to move.
	#[error("the client is closed")]
	Closed,

	/// A client dialing from a server's listening socket, which it cannot move, was asked to rebind.
	#[error("a client dialing from a server's listening socket cannot rebind it")]
	RebindDialer,

	/// A client bound to IPv4 was asked to rebind to this IPv6 address, which reaches none of its peers.
	#[error("a client bound to IPv4 cannot rebind to {0}; build a client for it")]
	RebindFamily(net::SocketAddr),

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
	#[error(
		"failed to fetch the http:// certificate fingerprint endpoint (/certificate.sha256) for local TLS pinning: {0}; moq-relay serves this endpoint, while standalone QUIC servers use https:// or moql:// with tls.fingerprint or tls.root"
	)]
	FetchFingerprint(String),

	/// The server returned a non-success status for the fingerprint request.
	#[error(
		"the http:// certificate fingerprint endpoint (/certificate.sha256) for local TLS pinning returned status {0}; moq-relay serves this endpoint, while standalone QUIC servers use https:// or moql:// with tls.fingerprint or tls.root"
	)]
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

	/// A shared custom generator was supplied for a reuseport listener.
	#[error("invalid connection ID generator")]
	CidGenerator(#[source] crate::quic::CidsError),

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
	/// Whether the server listens on a simulated host, where only QUIC reaches the network.
	#[cfg(feature = "_test")]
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
	#[cfg(feature = "_test")]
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

/// Bind the default client socket, retaining the family selected by the host for
/// fresh ports and reconnects. Explicit binds go through [`Bind::open`] instead.
fn client_udp() -> io::Result<(net::SocketAddr, net::UdpSocket)> {
	client_bind(|addr| crate::bind::udp(crate::bind::Udp::new(addr)))
}

fn client_bind(
	mut open: impl FnMut(net::SocketAddr) -> io::Result<net::UdpSocket>,
) -> io::Result<(net::SocketAddr, net::UdpSocket)> {
	let v6 = net::SocketAddr::from((net::Ipv6Addr::UNSPECIFIED, 0));
	match open(v6) {
		Ok(socket) => Ok((v6, socket)),
		Err(err) if unavailable_family(&err) => {
			tracing::debug!(%err, "IPv6 unavailable, binding the client socket on IPv4");
			let v4 = net::SocketAddr::from((net::Ipv4Addr::UNSPECIFIED, 0));
			Ok((v4, open(v4)?))
		}
		Err(err) => Err(err),
	}
}

fn unavailable_family(err: &io::Error) -> bool {
	#[cfg(unix)]
	const UNSUPPORTED: &[i32] = &[libc::EAFNOSUPPORT, libc::EPROTONOSUPPORT];
	#[cfg(windows)]
	const UNSUPPORTED: &[i32] = &[
		windows_sys::Win32::Networking::WinSock::WSAEAFNOSUPPORT,
		windows_sys::Win32::Networking::WinSock::WSAEPROTONOSUPPORT,
	];
	#[cfg(not(any(unix, windows)))]
	const UNSUPPORTED: &[i32] = &[];

	matches!(err.kind(), io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported)
		|| err.raw_os_error().is_some_and(|code| UNSUPPORTED.contains(&code))
}

#[derive(Clone)]
enum Socket {
	/// A UDP socket at this address
	Udp(net::SocketAddr),
	/// This port, or an ephemeral one for 0, on a simulated host
	#[cfg(feature = "_test")]
	Sim(driver::sim::Host, u16),
	/// A server's endpoint, which the client shares and never replaces or closes
	Server(Dialer),
}

impl Bind {
	/// Whether each endpoint takes an ephemeral port, which a fresh one can replace.
	fn ephemeral(&self) -> bool {
		match &self.socket {
			Socket::Udp(addr) => addr.port() == 0,
			#[cfg(feature = "_test")]
			Socket::Sim(_, port) => *port == 0,
			Socket::Server(_) => false,
		}
	}

	/// A new socket, and the seed a simulated host gives the endpoint on it
	fn open(&self) -> Result<(driver::endpoint::Socket, Option<[u8; 32]>)> {
		match &self.socket {
			Socket::Udp(addr) => {
				let socket = crate::bind::udp(crate::bind::Udp::new(*addr))
					.map_err(|err| Error::BindSocket(crate::error::bind(*addr, err)))?;
				Ok((socket.into(), None))
			}
			#[cfg(feature = "_test")]
			Socket::Sim(host, port) => {
				let (socket, seed) = host.bind(*port).map_err(Error::BindSocket)?;
				Ok((socket.into(), Some(seed)))
			}
			Socket::Server(_) => Err(Error::RebindDialer),
		}
	}

	/// A new endpoint, or the server's
	fn endpoint(&self) -> Result<driver::endpoint::Endpoint> {
		if let Socket::Server(dialer) = &self.socket {
			return Ok(dialer.endpoint.clone());
		}
		let (socket, seed) = self.open()?;
		self.start(socket, seed)
	}

	fn start(&self, socket: driver::endpoint::Socket, seed: Option<[u8; 32]>) -> Result<driver::endpoint::Endpoint> {
		let mut config = driver::endpoint::Config::default();
		config.provider = Some(self.provider.clone());
		config.rng_seed = seed;
		driver::endpoint::Endpoint::new(config, socket).map_err(endpoint_error)
	}

	/// This bind at `addr` instead, in the family it already has
	fn at(&self, addr: net::SocketAddr) -> Result<Self> {
		let socket = match &self.socket {
			Socket::Udp(current) => Socket::Udp(in_family(addr, current.ip())?),
			#[cfg(feature = "_test")]
			Socket::Sim(host, _) => {
				let addr = in_family(addr, host.ip())?;
				let host = match addr.ip().is_unspecified() {
					true => host.clone(),
					false => host.at(addr.ip()),
				};
				Socket::Sim(host, addr.port())
			}
			Socket::Server(_) => return Err(Error::RebindDialer),
		};
		Ok(Self {
			socket,
			provider: self.provider.clone(),
		})
	}
}

/// `addr` in the address family of `current`
///
/// Live connections hold their peers' addresses in the family their socket started with, IPv4 ones
/// as IPv4-mapped on a dual-stack socket, and a socket of the other family cannot send to those.
fn in_family(addr: net::SocketAddr, current: net::IpAddr) -> Result<net::SocketAddr> {
	if addr.is_ipv4() == current.is_ipv4() {
		return Ok(addr);
	}
	let ip = match addr.ip() {
		net::IpAddr::V4(net::Ipv4Addr::UNSPECIFIED) => net::Ipv6Addr::UNSPECIFIED.into(),
		net::IpAddr::V6(net::Ipv6Addr::UNSPECIFIED) => net::Ipv4Addr::UNSPECIFIED.into(),
		net::IpAddr::V4(ip) => ip.to_ipv6_mapped().into(),
		net::IpAddr::V6(ip) => ip.to_ipv4_mapped().ok_or(Error::RebindFamily(addr))?.into(),
	};
	Ok(net::SocketAddr::new(ip, addr.port()))
}

struct Endpoints {
	closed: bool,
	/// Where the next endpoint binds, which a rebind moves for every clone.
	bind: Bind,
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
		let endpoints = self.endpoints.lock().unwrap();
		endpoints.closed || matches!(&endpoints.bind.socket, Socket::Server(dialer) if !dialer.is_running())
	}

	/// Whether each endpoint binds on a simulated host rather than a UDP socket.
	pub(crate) fn is_simulated(&self) -> bool {
		match &self.endpoints.lock().unwrap().bind.socket {
			Socket::Udp(_) => false,
			#[cfg(feature = "_test")]
			Socket::Sim(..) => true,
			#[cfg(feature = "_test")]
			Socket::Server(dialer) => dialer.simulated,
			#[cfg(not(feature = "_test"))]
			Socket::Server(_) => false,
		}
	}

	pub fn new(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
	) -> Result<Self> {
		Self::udp(config, tls, quic, provider, client_udp)
	}

	fn udp(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
		default: impl FnOnce() -> std::io::Result<(net::SocketAddr, net::UdpSocket)>,
	) -> Result<Self> {
		// Only the first, implicit bind chooses a family. Keep its wildcard (port zero)
		// for fresh ports and translate every later rebind into that same family.
		if let Some(addr) = config.bind {
			return Self::bound(
				config,
				tls,
				quic,
				Bind {
					socket: Socket::Udp(addr),
					provider,
				},
			);
		}
		let (addr, socket) = default().map_err(Error::BindSocket)?;
		let bind = Bind {
			socket: Socket::Udp(addr),
			provider,
		};
		let endpoint = bind.start(socket.into(), None)?;
		Self::started(config, tls, quic, bind, endpoint)
	}

	/// [`Self::new`], dialing from `dialer`'s endpoint instead of binding a socket.
	pub fn shared(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
		dialer: Dialer,
	) -> Result<Self> {
		Self::bound(
			config,
			tls,
			quic,
			Bind {
				socket: Socket::Server(dialer),
				provider,
			},
		)
	}

	/// [`Self::new`], binding each endpoint on `host` at the configured port.
	#[cfg(feature = "_test")]
	pub fn simulated(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		provider: crate::crypto::Provider,
		host: driver::sim::Host,
	) -> Result<Self> {
		Self::bound(
			config,
			tls,
			quic,
			Bind {
				socket: Socket::Sim(host, config.resolve().bind.port()),
				provider,
			},
		)
	}

	fn bound(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		bind: Bind,
	) -> Result<Self> {
		let endpoint = bind.endpoint()?;
		Self::started(config, tls, quic, bind, endpoint)
	}

	fn started(
		config: &connect::Config,
		tls: &crate::tls::Connect,
		quic: &crate::quic::Config,
		bind: Bind,
		endpoint: driver::endpoint::Endpoint,
	) -> Result<Self> {
		let resolved = config.resolve();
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
			bind,
			all: owned,
			dialed: Vec::new(),
		}));

		Ok(Self {
			quic,
			endpoints,
			owner: None,
			transport,
			http_bootstrap: crate::tls::allows_http_bootstrap(tls),
			host_name: tls.host_name.clone(),
			failover_delay: resolved.race,
			resolution_delay: resolved.resolution_delay,
			keylog,
		})
	}

	/// Give only this clone a fresh ephemeral socket; fixed bind ports and a server's
	/// socket never move.
	pub fn fresh_port(&mut self) -> Result<()> {
		let mut endpoints = self.endpoints.lock().unwrap();
		if endpoints.closed || !endpoints.bind.ephemeral() {
			return Ok(());
		}
		// Bind before dropping the old endpoint so the kernel cannot reuse its port.
		let quic = endpoints.bind.endpoint()?;
		endpoints.all.retain(|endpoint| endpoint.upgrade().is_some());
		endpoints.all.push(quic.downgrade());
		tracing::info!(old = %self.quic.local_addr(), new = %quic.local_addr(), "redialing from a fresh UDP port");
		self.quic = quic;
		Ok(())
	}

	/// Move every live endpoint, and where later ones bind, to `addr`; see
	/// [`crate::Client::rebind`]
	pub fn rebind(&self, addr: net::SocketAddr) -> Result<()> {
		let mut endpoints = self.endpoints.lock().unwrap();
		if endpoints.closed {
			return Err(Error::Closed);
		}
		let bind = endpoints.bind.at(addr)?;
		// Skipping stopped endpoints before binding, so none takes a port nothing reads. Every
		// socket is ready before any endpoint moves, so a failure moves none.
		let ready = endpoints
			.all
			.iter()
			.filter_map(driver::endpoint::WeakEndpoint::upgrade)
			.filter(driver::endpoint::Endpoint::is_running)
			.map(|endpoint| {
				let (socket, _) = bind.open()?;
				endpoint.prepare_rebind(socket).map_err(Error::BindSocket)
			})
			.collect::<Result<Vec<_>>>()?;
		let moved = ready
			.into_iter()
			.map(driver::endpoint::Rebind::commit)
			.filter(|moved| *moved)
			.count();
		if moved == 0 {
			// A socket that failed with its network took its endpoint along, and the next redial
			// replaces both from here. One on a fixed port is never replaced.
			if !bind.ephemeral() {
				return Err(Error::Closed);
			}
			// Nothing was bound above, so check the address before that redial needs it.
			drop(bind.open()?);
		}
		endpoints.bind = bind;
		tracing::info!(%addr, endpoints = moved, "moved to a new UDP socket");
		Ok(())
	}

	/// Close every connection now, including endpoints replaced by reconnect loops; the
	/// returned future waits until each has sent its close. On a server's endpoint, only the
	/// connections this client dialed close.
	pub fn close(self) -> impl Future<Output = ()> + Send + 'static {
		let code = driver::VarInt::from_u32(0);
		let reason = "client shutdown";
		let closes: Vec<futures_util::future::BoxFuture<'static, ()>> = {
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
			futures_util::future::join_all(closes).await;
		}
	}

	/// Keep `connecting` for [`Self::close`] when the endpoint is a server's, which close
	/// leaves open. A dial that raced a close is closed at once.
	fn dialed(&self, connecting: &driver::connection::Connecting) {
		if !matches!(self.endpoints.lock().unwrap().bind.socket, Socket::Server(_)) {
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

	/// Reach `addr`, offering `alpns` and starting each bidirectional stream with `initial_window`.
	pub async fn connect(
		&self,
		tls: &rustls::ClientConfig,
		addr: crate::connect::Addr,
		alpns: &[&str],
		initial_window: Option<std::num::NonZeroU64>,
		arm: crate::failover::Arm,
	) -> Result<crate::client::Reached<web::Session>> {
		let mut url = addr.url().clone();
		let mut config = tls.clone();
		// Whether the configured trust verifies the server, rather than a pin fetched over plaintext.
		#[cfg(feature = "http-cert")]
		let mut trusted = true;
		#[cfg(not(feature = "http-cert"))]
		let trusted = true;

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
		let local = self.quic.local();
		let candidates = match addr.addresses() {
			Some(addrs) => crate::resolve::Candidates::fixed(addrs.iter().copied()),
			// A simulation has its own numeric addresses and no host resolver or NAT64.
			#[cfg(feature = "_test")]
			None if self.is_simulated() => {
				let ip = match target {
					url::Host::Ipv4(ip) => ip.into(),
					url::Host::Ipv6(ip) => ip.into(),
					url::Host::Domain(domain) => domain.parse().map_err(|_| Error::SimResolve(domain.to_owned()))?,
				};
				crate::resolve::Candidates::fixed([net::SocketAddr::new(ip, port)])
			}
			None => crate::resolve::Candidates::resolve(target, port, self.resolution_delay),
		}
		.with_local(local.addr, local.dual_stack);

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

				#[cfg(feature = "http-cert")]
				{
					// Even a plaintext fetch builds reqwest's TLS stack, which panics without a
					// process default when another crate in the graph builds it as `rustls-no-provider`.
					crate::crypto::install_default();

					let fingerprint = fetch_fingerprint(fingerprint).await?;

					let verifier = FingerprintVerifier::new(config.crypto_provider().clone(), vec![fingerprint])?;
					config.dangerous().set_certificate_verifier(Arc::new(verifier));
					trusted = false;
				}
				#[cfg(not(feature = "http-cert"))]
				{
					return Err(Error::FetchFingerprint(
						"the `http-cert` feature is disabled; enable it to use http:// certificate fingerprint bootstrap"
							.into(),
					));
				}
			} else {
				tracing::warn!(
					"ignoring insecure http:// fingerprint bootstrap; using the configured TLS verification"
				);
			}

			url.set_scheme("https").expect("failed to set scheme");
		}

		config.alpn_protocols = match url.scheme() {
			"https" => vec![web::ALPN.as_bytes().to_vec()],
			"moqt" | "moql" => alpns.iter().map(|alpn| alpn.as_bytes().to_vec()).collect(),
			_ => return Err(Error::InvalidScheme),
		};
		if let Some(keylog) = &self.keylog {
			config.key_log = keylog.clone();
		}

		let mut config = driver::client::Config::new(Arc::new(config));
		config.transport = self.transport.clone();
		config.transport.limits.initial_bidi_window = initial_window;

		tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting");

		// Race only the QUIC handshake: the winner alone performs the WebTransport
		// CONNECT below, so the server sees a single request no matter how many
		// addresses were dialed.
		let connection = crate::failover::race(candidates, self.failover_delay, arm.race(), |addr| {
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
				for protocol in alpns {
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
	/// Whether it listens on a simulated host.
	#[cfg(feature = "_test")]
	simulated: bool,
	/// Builds each accepted client's identity against the listener's current roots.
	pub(crate) tls: crate::tls::Serve,
	/// Reloads the QUIC-LB peers for as long as the server runs.
	_peers: Option<crate::util::Watcher>,
	pre_handshake: PreHandshake,
}

/// How a listener bounds the handshakes its peers have in flight.
enum PreHandshake {
	/// The cluster listener: every address is validated, then bounded per source.
	PerSource(crate::source::Limit),
	/// A public listener, where many users may share one address.
	Backlog(Backlog),
}

/// How many handshakes a public listener holds in each [`Backlog`] budget.
const BACKLOG: usize = 1024;

/// A public listener's handshake budgets, split so that spoofed addresses, which never prove
/// themselves, cannot crowd out the clients that do.
struct Backlog {
	unvalidated: Arc<Semaphore>,
	validated: Arc<Semaphore>,
}

impl Backlog {
	fn new(size: usize) -> Self {
		Self {
			unvalidated: Arc::new(Semaphore::new(size)),
			validated: Arc::new(Semaphore::new(size)),
		}
	}

	/// Admit `incoming`, or ask it to prove its address once too many unproven ones are pending.
	fn enter(
		&self,
		incoming: driver::endpoint::Incoming,
	) -> Option<(driver::endpoint::Incoming, OwnedSemaphorePermit)> {
		let validated = incoming.address_validated();
		let budget = if validated { &self.validated } else { &self.unvalidated };
		if let Ok(permit) = budget.clone().try_acquire_owned() {
			return Some((incoming, permit));
		}
		let remote = incoming.remote_address();
		if validated {
			tracing::debug!(%remote, "dropping a handshake over the backlog");
			// Dropped rather than refused: a real peer retransmits and lands once a handshake ends.
			incoming.ignore();
		} else {
			tracing::debug!(%remote, "sending a Retry over the backlog");
			incoming.validate_address();
		}
		None
	}
}

/// A handshake's place in its listener's bound, held until the handshake ends.
#[expect(dead_code, reason = "held only to release its place on drop")]
pub(crate) enum PreHandshakePermit {
	Source(crate::source::Permit),
	Backlog(OwnedSemaphorePermit),
}

pub(crate) struct Options {
	pub config: listen::Config,
	pub routing: listen::Routing,
	#[cfg(any(feature = "_relay", test))]
	pub relay: crate::server::Relay,
	pub quic: Resolved,
	/// The application protocols offered, most preferred first.
	pub alpns: Vec<&'static str>,
	/// The bound socket to serve, or `None` to bind the configured address.
	pub socket: Option<crate::worker::Socket>,
	pub tls: crate::tls::Serve,
	pub demux: super::demux::Demux,
	/// Bind on this simulated host instead of a UDP socket.
	#[cfg(feature = "_test")]
	pub sim: Option<driver::sim::Host>,
}

impl Server {
	pub fn new(options: Options) -> Result<Self> {
		let Options {
			config,
			routing,
			#[cfg(any(feature = "_relay", test))]
			relay,
			quic,
			alpns,
			socket,
			tls: served,
			demux,
			#[cfg(feature = "_test")]
			sim,
		} = options;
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
		let mut alpns: Vec<Vec<u8>> = alpns.iter().map(|alpn| alpn.as_bytes().to_vec()).collect();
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
		server.preferred_address_v4 = routing.preferred_v4;
		server.preferred_address_v6 = routing.preferred_v6;

		// A supplied socket replaces the configured address, which is then not looked up.
		let listen = match (&socket, &config.bind) {
			(None, Some(bind)) => bind.resolve().map_err(Error::ResolveBind)?,
			_ => crate::server::DEFAULT_BIND,
		};
		let load_balancer = routing.load_balancer();

		let mut endpoint_config = driver::endpoint::Config::default().with_server(server);
		// The demux, and the shard steering filter, tell QUIC from the WebRTC media
		// path by the fixed bit, so peers must never be invited to clear it.
		endpoint_config.grease_quic_bit = false;
		// It also keys the default connection ID generator. The ones below validate a
		// predecessor's IDs without it.
		if let Some(secret) = &config.reset.secret {
			let secret = crate::secret::Secret::read(secret).map_err(Error::ResetSecret)?;
			#[cfg(any(feature = "_relay", test))]
			let secret = match &relay.reset_label {
				Some(label) => secret.derive(&provider, label)?,
				None => secret,
			};
			endpoint_config.reset_secret = Some(*secret.as_bytes());
		}

		let mut forward = None;
		if let Some(cids) = &config.cids {
			// `listen` refuses one alongside a QUIC-LB server ID.
			let (worker, shard) = socket
				.as_ref()
				.map_or((0, None), |socket| (socket.worker(), socket.shard()));
			endpoint_config.cid_generator = Some(cids.build(worker, shard).map_err(Error::CidGenerator)?);
		} else if let Some(shard) = socket.as_ref().and_then(crate::worker::Socket::shard) {
			if load_balancer.is_some() {
				return Err(Error::ShardWithQuicLb);
			}
			tracing::debug!(
				index = shard.index(),
				count = shard.count(),
				"encoding the shard in connection IDs"
			);
			let mut cids = kuic::RandomConnectionIdGenerator::default();
			cids.set_shard(shard.index(), shard.count(), shard.handoff());
			endpoint_config.cid_generator = Some(Arc::new(cids));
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
			endpoint_config.cid_generator = Some(Arc::new(driver::forward::ServerIdGenerator::new(
				&server_id.0,
				nonce_len,
			)));
		}

		// A group socket was released only after every member bound and the
		// steering filter covered the final array.
		#[cfg(feature = "_test")]
		let simulated = match &sim {
			Some(host) => {
				let (socket, seed) = host.bind(listen.port()).map_err(Error::BindSocket)?;
				endpoint_config.rng_seed = Some(seed);
				Some(driver::endpoint::Socket::from(socket))
			}
			None => None,
		};
		#[cfg(not(feature = "_test"))]
		let simulated = None;
		#[cfg(feature = "_test")]
		let on_sim = simulated.is_some();
		let socket: driver::endpoint::Socket = match (simulated, socket) {
			(Some(socket), _) => socket,
			(None, Some(socket)) => socket.into_inner().into(),
			(None, None) => crate::bind::udp(crate::bind::Udp::new(listen))
				.map_err(|err| Error::BindSocket(crate::error::bind(listen, err)))?
				.into(),
		};
		let (forward, peers) = forward
			.map(|Forwarding { forward, watcher }| (forward, watcher))
			.unzip();
		let listener = kuic_sock::demux::Listener::new(&demux);
		let quic = driver::endpoint::Endpoint::start(endpoint_config, socket, forward, |socket| {
			super::demux::wrap(listener.clone(), socket)
		})
		.map_err(endpoint_error)?;
		super::demux::attach(&listener, &quic);
		#[cfg(any(feature = "_relay", test))]
		let per_source = relay
			.pre_handshake
			.map(|policy| crate::source::Limit::new(None, Some(policy.max_per_source.get()), None));
		#[cfg(not(any(feature = "_relay", test)))]
		let per_source = None;
		let pre_handshake = match per_source {
			Some(limit) => PreHandshake::PerSource(limit),
			None => PreHandshake::Backlog(Backlog::new(BACKLOG)),
		};

		Ok(Self {
			quic,
			#[cfg(feature = "_test")]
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
			#[cfg(feature = "_test")]
			simulated: self.simulated,
		}
	}

	/// Bound a public listener to `size` handshakes per budget, for tests that fill it.
	#[cfg(test)]
	pub(crate) fn set_backlog(&mut self, size: usize) {
		self.pre_handshake = PreHandshake::Backlog(Backlog::new(size));
	}

	#[cfg(test)]
	pub fn accept(&self) -> impl std::future::Future<Output = Option<driver::endpoint::Incoming>> + '_ {
		self.quic.accept()
	}

	/// The next connection attempt within the listener's handshake bound, and its place in it.
	///
	/// Attempts over the bound are answered or dropped here, before they hold any state.
	pub(crate) async fn accept_with_admission(&self) -> Option<(driver::endpoint::Incoming, PreHandshakePermit)> {
		// A flood keeps attempts ready, so yield between batches of rejected ones: the caller also
		// has finished handshakes and other listeners to serve.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			kio::wait(|waiter| budget.poll_yield(waiter)).await;
			let incoming = self.quic.accept().await?;
			let limit = match &self.pre_handshake {
				PreHandshake::PerSource(limit) => limit,
				PreHandshake::Backlog(backlog) => match backlog.enter(incoming) {
					Some((incoming, permit)) => return Some((incoming, PreHandshakePermit::Backlog(permit))),
					None => continue,
				},
			};
			let Some(incoming) = incoming.validate_address() else {
				continue;
			};
			let Ok(permit) = limit.enter(Some(incoming.remote_address().ip())) else {
				incoming.refuse();
				continue;
			};
			return Some((incoming, PreHandshakePermit::Source(permit)));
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

		// The handshake picked it on the ClientHello that just arrived. A client may hold back its
		// CONNECT past any number of reloads.
		let certificate = tls.certificate(link.server_name.as_deref());

		match alpn.as_str() {
			web::ALPN => {
				// Start HTTP/3 before the handshake completes, so our SETTINGS go out as 0.5-RTT
				// data. Wait for the CONNECT request, then capture its URL and mTLS identity before
				// the response consumes it.
				let conn = conn.into_half_rtt();
				tracing::Span::current().record("id", conn.stable_id());
				// The certificate chain is judged once, as the handshake completes.
				let identity = async {
					conn.established().await.ok()?;
					conn.peer_identity().map(|chain| tls.peer(chain))
				};
				let (request, identity) =
					futures_util::future::join(web::Request::accept(conn.clone()), identity).await;
				let request = request.map_err(|err| Error::RecvRequest(crate::error::message(err)))?;
				tracing::debug!(%host, ip = %remote, %alpn, "accepted");
				let url = Some(request.request().url.clone());
				// The authority the client put in its CONNECT URL.
				let authority = request
					.request()
					.url
					.host_str()
					.filter(|h| !h.is_empty())
					.map(str::to_owned);

				let mut response = web::ConnectResponse::new(http::StatusCode::OK);
				let mut link = link;
				// The server's preference decides, as it does for raw QUIC's ALPN.
				let offered = &request.request().protocols;
				if let Some(protocol) = alpns.iter().find(|alpn| offered.iter().any(|p| p == *alpn)) {
					response = response.with_protocol(*protocol);
					link.alpn = Some(protocol.to_string());
				}
				let session = request
					.respond(response)
					.await
					.map_err(|err| Error::Server(crate::error::message(err)))?;
				Ok(crate::server::Accepted {
					session,
					url,
					identity,
					certificate,
					authority,
					link,
				})
			}
			// Recognize any ALPN this server actually offered, not the global default set. rustls
			// only negotiates an ALPN the server offered, so this also covers versions omitted from
			// `moq_net::ALPNS` but enabled in this server's configuration.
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
					certificate,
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

		let socket = crate::bind::udp(crate::bind::Udp::new(config.bind))
			.map_err(|err| Error::BindForward(crate::error::bind(config.bind, err)))?;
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
mod test;
