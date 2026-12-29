//! Qmux over TCP: plaintext via the `tcp://` URL scheme, TLS via `tls://`.
//!
//! Both run the QMux wire format directly over TCP with no WebSocket framing.
//! Plaintext `tcp://` has no transport encryption and no authentication, so only
//! use it on a trusted network (loopback, a private VPC interface, etc.).
//! `tls://` encrypts and verifies the server with the same TLS settings as the
//! other transports, for links that need neither QUIC nor a WebSocket, and its
//! listener verifies client certificates as the QUIC listener does.
//!
//! Plaintext TCP has no TLS handshake, so the application protocol (the moq
//! ALPN) is negotiated in-band; TLS negotiates it in its handshake. Either way
//! `qmux::Session::protocol()` is populated before connect/accept returns.

use std::net;
use url::Url;

/// Plaintext TCP has no TLS ALPN to negotiate the wire format.
const PLAINTEXT_WIRE_VERSION: qmux::Version = qmux::Version::QMux01;

/// In preference order for each application ALPN, including on a shared HTTPS port.
pub(crate) const TLS_WIRE_VERSIONS: &[qmux::Version] = &[qmux::Version::QMux02, qmux::Version::QMux01];

/// Qmux TCP listener settings, plaintext or TLS (no UDP). When `tls` is unset,
/// a configured server identity enables TLS automatically. Set it to `false` to
/// keep a listener plaintext when the server also has a TLS identity.
///
/// Flattened onto [`crate::listen::Config::tcp`]. Plaintext carries no peer
/// identity and no encryption, so bind it to loopback or a private interface; a
/// non-loopback plaintext bind logs a warning but is allowed. With
/// [`tls`](Self::tls) the listener serves the listen TLS certificate instead.
// The derived arg group is named after the struct, so it needs an explicit id to
// stay unique across the flattened sections.
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Bind a qmux TCP listener on this address. TLS follows the server identity when
	/// `--listen-tcp-tls` is unset, and `false` keeps it plaintext.
	#[usage(
		long = "listen-tcp-bind",
		name = "listen-tcp-bind",
		env = "MOQ_LISTEN_TCP_BIND",
		setting = "listen.tcp.bind"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bind: Option<net::SocketAddr>,

	/// Serve TLS on the TCP listener with the listen certificate, for `tls://`
	/// dials. When unset, this follows a configured server identity. Set it to
	/// `false` to keep the listener plaintext. TLS asks for a client certificate
	/// as the QUIC listener does: optionally under CA roots, so a peer on it
	/// authenticates with mTLS or a token.
	#[usage(
		long = "listen-tcp-tls",
		name = "listen-tcp-tls",
		env = "MOQ_LISTEN_TCP_TLS",
		setting = "listen.tcp.tls",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tls: Option<bool>,

	/// The released `--server-tcp-bind` spelling and its env var, folded in by
	/// [`Config::resolved`].
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,
}

/// The `--server-tcp-*` flag from before the accept side was named `listen`.
///
/// A separate arg rather than a Usage alias, since an alias renames the flag but
/// leaves its env var behind.
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		long = "server-tcp-bind",
		name = "server-tcp-bind",
		env = "MOQ_SERVER_TCP_BIND",
		hide = true
	)]
	bind: Option<net::SocketAddr>,
}

impl Config {
	/// The released spelling, if in use, paired with what replaced it. Reached
	/// through [`crate::listen::Config::deprecated`].
	pub(crate) fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = crate::cli::Deprecated::default();
		if self.legacy.bind.is_some() {
			found.flag(
				"--server-tcp-bind",
				Some("MOQ_SERVER_TCP_BIND"),
				"--listen-tcp-bind / MOQ_LISTEN_TCP_BIND",
			);
		}
		found
	}
}

/// Errors specific to the qmux TCP transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The TCP socket failed to bind or connect, or the host failed to resolve. Not
	/// accept: a failed `accept(2)` is the listener's own to classify and retry
	/// (see [`crate::accept`]).
	#[error(transparent)]
	Io(#[from] std::io::Error),

	/// The `tcp://` or `tls://` URL had no host.
	#[error("missing hostname")]
	MissingHostname,

	/// The `tcp://` or `tls://` URL had no port. Unlike `https`, there is no default.
	#[error("missing port")]
	MissingPort,

	/// The qmux handshake failed while dialing.
	#[error("qmux connect failed: {0}")]
	Connect(String),

	/// The qmux handshake failed while accepting.
	#[error("qmux accept failed: {0}")]
	Accept(String),

	/// DNS resolved the host to no addresses at all.
	#[error("no addresses resolved")]
	NoAddresses,

	/// Two or more addresses were raced and every attempt failed, each paired
	/// with its own error in dial order. All of them are kept: picking one to
	/// report would bury a refused port behind whichever address happened to be
	/// unroutable or to blackhole until its timeout. A host with a single address
	/// reports that error directly instead.
	#[error("all {} connection attempts failed: {}", .0.len(), crate::failover::describe(.0))]
	Failover(Vec<crate::failover::Attempt<Error>>),
}

impl Error {
	/// [`Never`](moq_net::Retry::Never) for a URL this backend can never dial, else
	/// [`Same`](moq_net::Retry::Same). See [`crate::Error::retry`].
	pub(crate) fn retry(&self) -> moq_net::Retry {
		match self {
			Self::MissingHostname | Self::MissingPort => moq_net::Retry::Never,
			_ => moq_net::Retry::Same,
		}
	}
}

impl crate::failover::Aggregate for Error {
	fn aggregate(failures: Vec<crate::failover::Attempt<Self>>) -> Self {
		Self::Failover(failures)
	}

	fn resolve(error: Option<std::io::Error>) -> Self {
		match error {
			Some(error) => Self::Io(error),
			None => Self::NoAddresses,
		}
	}
}

type Result<T> = std::result::Result<T, Error>;

/// Dial a `tcp://host:port` URL, advertising `protocols` for in-band ALPN
/// negotiation. Returns a qmux session over plain TCP.
///
/// The host is resolved alongside an IPv4-only lookup that answers without
/// waiting for its AAAA record, and the answers raced
/// Happy Eyeballs style at `pace` (see [`crate::failover`]).
///
/// The port is required; there is no default for the `tcp` scheme.
pub(crate) async fn connect(
	url: Url,
	protocols: &[&str],
	session: &qmux::Config,
	pace: crate::failover::Pace,
	arm: &crate::failover::Arm,
) -> Result<qmux::Session> {
	let host = url.host().ok_or(Error::MissingHostname)?;
	let port = url.port().ok_or(Error::MissingPort)?;

	tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting via TCP");
	let candidates = crate::resolve::Candidates::resolve(host, port, pace.resolution_delay);
	connect_addrs(candidates, protocols, session, pace.race, arm).await
}

/// Dial a `tls://host:port` URL: qmux over TLS over TCP, negotiating one of
/// `protocols` as the TLS ALPN and verifying the server with `tls`, whose ALPN qmux
/// replaces. `host_name` overrides the URL's host for SNI and verification.
///
/// Resolves and races addresses exactly like [`connect`], through the TLS and
/// qmux handshakes. The port is required.
pub(crate) async fn connect_tls(
	url: Url,
	protocols: &[&str],
	tls: &rustls::ClientConfig,
	host_name: Option<&str>,
	session: &qmux::Config,
	pace: crate::failover::Pace,
	arm: &crate::failover::Arm,
) -> crate::Result<qmux::Session> {
	let host = url.host().ok_or(Error::MissingHostname)?;
	let port = url.port().ok_or(Error::MissingPort)?;
	let name = host_name.map(str::to_string).unwrap_or_else(|| match &host {
		url::Host::Domain(name) => name.to_string(),
		url::Host::Ipv4(ip) => ip.to_string(),
		url::Host::Ipv6(ip) => ip.to_string(),
	});
	crate::tls::server_name(&name)?;
	let client = qmux::tls::Client::new(std::sync::Arc::new(tls.clone()))
		.with_protocols(protocols.iter().map(|&alpn| (alpn, TLS_WIRE_VERSIONS)))
		.require_protocol()
		.with_session_config(session.clone());

	tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting via TLS over TCP");
	let candidates = crate::resolve::Candidates::resolve(host, port, pace.resolution_delay);
	Ok(crate::failover::race(candidates, pace.race, arm.race(), |addr| {
		let client = client.clone();
		let name = name.clone();
		async move {
			client
				.connect(addr, &name)
				.await
				.map(crate::spawn_qmux)
				.map_err(|err| Error::Connect(crate::error::message(err)))
		}
	})
	.await?)
}

/// Dial `candidates` in Happy Eyeballs order, performing the qmux handshake on
/// each attempt; the first session to complete wins.
async fn connect_addrs(
	candidates: crate::resolve::Candidates,
	protocols: &[&str],
	session: &qmux::Config,
	failover_delay: std::time::Duration,
	arm: &crate::failover::Arm,
) -> Result<qmux::Session> {
	crate::failover::race(candidates, failover_delay, arm.race(), |addr| {
		let protocols: Vec<String> = protocols.iter().map(|&p| p.to_owned()).collect();
		let mut config = session.clone();
		async move {
			config.version = PLAINTEXT_WIRE_VERSION;
			config.protocol = qmux::Protocol::Negotiate(protocols);
			qmux::tcp::connect(addr, config)
				.await
				.map(crate::spawn_qmux)
				.map_err(|err| Error::Connect(crate::error::message(err)))
		}
	})
	.await
}

/// Serves `tls://` on TCP connections another listener accepted, such as a web
/// server that reads each ClientHello so HTTPS and `tls://` share its port.
///
/// From [`crate::Server::tls_acceptor`]: the listen TLS identity, offering the
/// same `qmux-02.<protocol>` and `qmux-01.<protocol>` ALPNs as the server's own `tls://` listener.
#[derive(Clone)]
pub struct TlsAcceptor {
	config: std::sync::Arc<rustls::ServerConfig>,
	/// Builds each accepted client's identity against the listener's current roots.
	tls: crate::tls::Serve,
	qmux: qmux::tls::Server,
	server: moq_net::Server,
}

impl TlsAcceptor {
	pub(crate) fn new(
		config: std::sync::Arc<rustls::ServerConfig>,
		tls: crate::tls::Serve,
		session: qmux::Config,
		server: moq_net::Server,
	) -> Self {
		let qmux = qmux::tls::Server::new(config.clone()).with_session_config(session);
		Self {
			config,
			tls,
			qmux,
			server,
		}
	}

	/// The config to finish the TLS handshake with: the listen identity and its moq ALPNs.
	pub fn config(&self) -> std::sync::Arc<rustls::ServerConfig> {
		self.config.clone()
	}

	/// Whether a ClientHello offering `alpns` asks for `tls://`: it names one of
	/// [`config`](Self::config)'s ALPNs.
	pub fn offered<'a>(&self, mut alpns: impl Iterator<Item = &'a [u8]>) -> bool {
		alpns.any(|offered| self.config.alpn_protocols.iter().any(|alpn| alpn == offered))
	}

	/// Run the qmux handshake and read SETUP on a connection whose TLS handshake
	/// finished with [`config`](Self::config).
	///
	/// The negotiated ALPN picks the qmux wire format. The request reports the
	/// socket's addresses, the SNI, the negotiated ALPN, and a client certificate
	/// the config's verifier accepted, as the server's own `tls://` listener does.
	/// The listen timeout bounds the handshake from this call, and `active` keeps
	/// the connection counted toward the drain.
	///
	/// Fails for a client that negotiated anything but MoQ.
	pub async fn accept<T>(
		&self,
		stream: tokio_rustls::server::TlsStream<T>,
		active: kuic_sock::admission::Admitted,
	) -> crate::Result<crate::server::Request>
	where
		T: tokio::io::AsyncRead + tokio::io::AsyncWrite + AsRef<tokio::net::TcpStream> + Send + Unpin + 'static,
	{
		self.peer(stream, active).await?.moq()
	}

	/// Like [`Self::accept`], handing out links beside MoQ sessions.
	#[cfg(feature = "_kixel")]
	pub async fn accept_peer<T>(
		&self,
		stream: tokio_rustls::server::TlsStream<T>,
		active: kuic_sock::admission::Admitted,
	) -> crate::Result<crate::server::Peer>
	where
		T: tokio::io::AsyncRead + tokio::io::AsyncWrite + AsRef<tokio::net::TcpStream> + Send + Unpin + 'static,
	{
		self.peer(stream, active).await
	}

	async fn peer<T>(
		&self,
		stream: tokio_rustls::server::TlsStream<T>,
		active: kuic_sock::admission::Admitted,
	) -> crate::Result<crate::server::Peer>
	where
		T: tokio::io::AsyncRead + tokio::io::AsyncWrite + AsRef<tokio::net::TcpStream> + Send + Unpin + 'static,
	{
		crate::runtime::scope(async move {
			let deadline = self.server.deadline(kio::clock::now());
			let tcp: &tokio::net::TcpStream = stream.get_ref().0.as_ref();
			let remote = tcp.peer_addr().ok();
			let local = tcp.local_addr().ok();
			let stats = qmux::tcp::adopt(tcp).map_err(Error::Io)?;
			let established = qmux::tls::Established::new(stream.get_ref().1);
			let handshake = async {
				self.qmux
					.accept_established(stream, established, stats)
					.await
					.map(crate::spawn_qmux)
					.map_err(|err| Error::Accept(crate::error::message(err)))
			};
			let session = crate::server::within(deadline, handshake).await?;
			let incoming = crate::server::Incoming::tcp(&session, Some(&self.tls), remote, local, deadline, active);
			crate::server::Peer::accept_qmux(&self.server, session, incoming).await
		})
		.await
	}
}

/// Listens for incoming qmux connections on a TCP port, plaintext or TLS.
///
/// Crate-private: embedders serve TCP through [`crate::server::Config`].
pub(crate) struct Listener {
	listener: tokio::net::TcpListener,
	protocols: Vec<String>,
	health: crate::accept::Health,
	/// The settings each accepted qmux session starts with.
	session: qmux::Config,
	/// Present when the listener serves TLS; it negotiates the ALPN itself.
	tls: Option<qmux::tls::Server>,
	/// The TLS policy behind `tls`, which builds each accepted client's identity.
	pub(crate) serve: Option<crate::tls::Serve>,
	/// The sockets whose handshakes have not finished.
	pre_handshake: crate::source::Limit,
}

impl Listener {
	/// Bind a TCP listener to the given address.
	pub async fn bind(addr: net::SocketAddr) -> Result<Self> {
		let _runtime = crate::runtime::enter();
		let listener = crate::bind::tcp(addr).map_err(|err| crate::error::bind(addr, err))?;
		Self::from_std(listener)
	}

	/// Serve a listening socket the caller bound, such as one taken over from the
	/// process this one replaces.
	pub(crate) fn from_std(listener: std::net::TcpListener) -> Result<Self> {
		listener.set_nonblocking(true)?;
		Ok(Self {
			listener: tokio::net::TcpListener::from_std(listener)?,
			protocols: Vec::new(),
			health: crate::accept::Health::new("tcp"),
			session: crate::qmux_default(),
			tls: None,
			serve: None,
			pre_handshake: crate::source::Limit::pre_handshake(),
		})
	}

	/// Serve TLS with `config`, built from `serve`, preferring `qmux-02` over `qmux-01`
	/// for each ALPN in [`with_protocols`](Self::with_protocols).
	pub(crate) fn with_tls(mut self, serve: crate::tls::Serve, config: std::sync::Arc<rustls::ServerConfig>) -> Self {
		self.tls = Some(qmux::tls::Server::new(config).with_session_config(self.session.clone()));
		self.serve = Some(serve);
		self
	}

	/// Open each accepted session with `quic`'s windows and stream count, the `[quic]`
	/// section, rather than its defaults. A session admitted with
	/// [`crate::server::Request::with_quic_limits`] then takes those.
	pub fn with_quic(mut self, quic: &crate::quic::Resolved) -> Self {
		self.session = crate::qmux_config(quic);
		self.tls = self.tls.map(|tls| tls.with_session_config(self.session.clone()));
		self
	}

	/// Report into `health` instead of the one this listener made for itself.
	///
	/// For an owner that has to hand the handle out *before* the listener exists:
	/// [`crate::Server`] binds these lazily (they bind asynchronously), but an embedder
	/// registering them with a metrics endpoint does so at startup.
	pub fn with_accept_health(mut self, health: crate::accept::Health) -> Self {
		self.health = health;
		self
	}

	/// Advertise these application protocols (moq ALPNs) for in-band negotiation,
	/// in preference order. The first server entry the client also offers wins.
	pub fn with_protocols<I, S>(mut self, protocols: I) -> Self
	where
		I: IntoIterator<Item = S>,
		S: Into<String>,
	{
		self.protocols = protocols.into_iter().map(Into::into).collect();
		self
	}

	/// The local address the listener is bound to.
	pub fn local_addr(&self) -> Result<net::SocketAddr> {
		Ok(self.listener.local_addr()?)
	}

	/// Accept the next connection, performing the TLS (when configured) and qmux
	/// handshakes.
	#[cfg(test)]
	pub(crate) async fn accept(&self) -> Result<qmux::Session> {
		crate::runtime::scope(async move { self.accept_pending().await.await.map(|(session, _)| session) }).await
	}

	/// Accept a socket and return its independently driven qmux handshake.
	pub(crate) async fn accept_pending(
		&self,
	) -> impl Future<Output = Result<(qmux::Session, net::SocketAddr)>> + use<> {
		let (stream, addr, permit) = self.accept_socket().await;
		tracing::debug!(%addr, "accepted TCP connection");
		let mut config = self.session.clone();
		config.version = PLAINTEXT_WIRE_VERSION;
		config.protocol = qmux::Protocol::Negotiate(self.protocols.clone());
		// The ALPN names the wire format too, so only the prefixed pairs are accepted.
		let tls = self.tls.clone().map(|tls| {
			tls.with_protocols(self.protocols.iter().map(|alpn| (alpn.as_str(), TLS_WIRE_VERSIONS)))
				.require_protocol()
		});
		async move {
			// Released once the handshake ends, however it does.
			let _permit = permit;
			let session = match tls {
				Some(tls) => tls.accept(stream).await.map(crate::spawn_qmux),
				None => qmux::tcp::accept(stream, config).await.map(crate::spawn_qmux),
			}
			.map_err(|err| Error::Accept(crate::error::message(err)))?;
			Ok((session, addr))
		}
	}

	/// The `accept(2)` half: keep asking until a connection comes back within the bound on
	/// unfinished handshakes, closing those past it.
	async fn accept_socket(&self) -> (tokio::net::TcpStream, net::SocketAddr, crate::source::Permit) {
		loop {
			match self.listener.accept().await {
				Ok((stream, addr)) => {
					self.health.accepted();
					match self.pre_handshake.enter(Some(addr.ip())) {
						Ok(permit) => return (stream, addr, permit),
						Err(err) => tracing::debug!(%addr, %err, "dropped a TCP connection before its handshake"),
					}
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

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::transport::poll::Session as _;
	use std::time::Duration;

	/// TLS needs a TCP listener to serve on; asking for it alone is refused.
	#[test]
	fn tls_without_a_bind_is_refused() {
		let mut listen = crate::listen::Config::default();
		listen.tcp.tls = Some(true);
		assert!(matches!(
			listen.init(Default::default()),
			Err(crate::Error::NoBackend(_))
		));
	}

	/// A configured identity makes an unset TCP TLS flag serve `tls://`.
	#[tokio::test]
	async fn tls_defaults_on_with_an_identity() {
		crate::crypto::install_default();
		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		listen.tls.generate = vec!["localhost".into()];
		tls_round_trip(listen).await;
	}

	/// An explicit false keeps a configured identity off the TCP listener.
	#[tokio::test]
	async fn tls_identity_can_be_opted_out_for_plain_tcp() {
		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		listen.tcp.tls = Some(false);
		listen.tls.generate = vec!["localhost".into()];
		plain_round_trip(listen).await;
	}

	/// A TCP listener without a server identity remains plaintext by default.
	#[tokio::test]
	async fn tcp_without_an_identity_stays_plain() {
		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		plain_round_trip(listen).await;
	}

	/// A provider that can't run QUIC still dials and serves `tls://`, and a QUIC dial names
	/// the suite it lacks.
	#[tokio::test]
	async fn tls_runs_on_a_provider_without_quic() {
		let mut provider = (*moq_crypto::provider::rind()).clone();
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
		provider.install_default().unwrap();

		// A per-client override restores QUIC even during preflight.
		let mut config = crate::client::Config::default();
		let mut tls = crate::tls::Connect::default();
		tls.provider = Some(moq_crypto::provider::rind());
		config.tls = Some(tls);
		let url = "moqt://localhost:1/".parse().unwrap();
		config.dialable(&url).unwrap();
		config.init().unwrap().dialable(&url).unwrap();

		let client = crate::connect::Config::default().init(Default::default()).unwrap();
		assert!(matches!(
			client.dialable(&"moqt://localhost:1/".parse().unwrap()),
			Err(crate::Error::Undialable {
				missing: crate::client::Missing::Quic,
				..
			})
		));
		assert!(client.dialable(&"tls://localhost:1/".parse().unwrap()).is_ok());
		// WebSocket is its only HTTP transport, so a session on it probes no QUIC.
		assert!(!client.on_fallback(&"https://localhost:1/".parse().unwrap(), crate::Transport::WebSocket));

		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		listen.tcp.tls = Some(true);
		listen.tls.generate = vec!["localhost".into()];
		tls_round_trip(listen).await;
	}

	/// A `tls://` listener with no QUIC beside it verifies client certificates
	/// as QUIC does: CA roots accept a chained certificate or a token-only client.
	/// The request reports the chain
	/// and the SNI.
	#[tokio::test]
	async fn tls_verifies_a_client_certificate() {
		use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer};
		use rind_rcgen::KeyPair;

		crate::crypto::install_default();
		let dir = tempfile::tempdir().unwrap();
		let write = |name: &str, contents: String| {
			let path = dir.path().join(name);
			std::fs::write(&path, contents).unwrap();
			path
		};

		let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut ca_params = CertificateParams::new(Vec::new())
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.unwrap();
		ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
		let ca_cert = ca_params.self_signed(&ca_key).unwrap();
		let issuer = Issuer::from_params(&ca_params, &ca_key);
		let client_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut client_params = CertificateParams::new(vec!["client.example".to_string()])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.unwrap();
		client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
		let client_cert = client_params.signed_by(&client_key, &issuer).unwrap();
		let fingerprint = hex::encode(crate::crypto::sha256(client_cert.der()));
		let ca_fingerprint = hex::encode(crate::crypto::sha256(ca_cert.der()));
		let ca = write("ca.pem", ca_cert.pem());
		let cert = (
			write("client.pem", client_cert.pem()),
			write(
				"client.key",
				pem::encode(&pem::Pem::new("PRIVATE KEY", client_key.serialized_der())),
			),
		);

		let listen = |set: &dyn Fn(&mut crate::listen::Config)| {
			let mut listen = crate::listen::Config::default();
			listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
			listen.tcp.tls = Some(true);
			listen.tls.generate = vec!["localhost".into()];
			set(&mut listen);
			listen
		};

		// CA roots: a certificate is optional, so the token path still works.
		let server = listen(&|l| l.tls.root = vec![ca.clone()]);
		let server = server.init(Default::default()).unwrap().listen().await.unwrap();
		let (server, identity, sni) = mtls_dial(server, Some(&cert), false)
			.await
			.expect("CA-rooted certificate refused");
		let identity = identity.expect("the chain is reported");
		assert_eq!(identity.name().as_deref(), Some("client.example"));
		assert_eq!(
			identity.lineage().unwrap(),
			[fingerprint.clone(), ca_fingerprint],
			"lineage ends at the listener root the client did not send"
		);
		assert_eq!(sni.as_deref(), Some("localhost"));
		let (server, identity, _) = mtls_dial(server, None, false).await.expect("token-only client refused");
		assert!(identity.is_none());

		// The dial presents what the client read when it was built, not the files now.
		let moved = (dir.path().join("moved.pem"), dir.path().join("moved.key"));
		std::fs::copy(&cert.0, &moved.0).unwrap();
		std::fs::copy(&cert.1, &moved.1).unwrap();
		let (_server, identity, _) = mtls_dial(server, Some(&moved), true)
			.await
			.expect("certificate files removed after the client was built");
		assert_eq!(identity.unwrap().name().as_deref(), Some("client.example"));
	}

	/// Dial `server` over `tls://localhost`, presenting `cert` (a PEM cert and key)
	/// if given, and deleting those files once the client is built when `remove`.
	/// Returns the server with the accepted request's identity and SNI, or `None`
	/// when the dial is refused.
	async fn mtls_dial(
		mut server: crate::Listener,
		cert: Option<&(std::path::PathBuf, std::path::PathBuf)>,
		remove: bool,
	) -> Option<(crate::Listener, Option<crate::tls::PeerIdentity>, Option<String>)> {
		// Real sockets: `localhost` resolves to both families, and where the unused one is slow
		// to refuse (Windows retries a refused SYN), the race's stagger runs out on the host clock.
		kio::clock::host_time();
		let port = server.tcp_local_addr().unwrap().port();
		let url: Url = format!("tls://localhost:{port}/room?jwt=credential").parse().unwrap();
		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		if let Some((cert, key)) = cert {
			config.tls.cert = Some(cert.clone());
			config.tls.key = Some(key.clone());
		}
		let client = config.init(Default::default()).unwrap().with_reconnect(false);
		if let (true, Some((cert, key))) = (remove, cert) {
			std::fs::remove_file(cert).unwrap();
			std::fs::remove_file(key).unwrap();
		}

		let accept = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.unwrap();
			let identity = request.peer_identity();
			let sni = request.link().server_name.clone();
			assert_eq!(request.authority(), sni.as_deref());
			let session = request.ok().await.unwrap();
			(server, identity, sni, session)
		}));
		let dialed = kio::clock::timeout(Duration::from_secs(5), client.connect(url))
			.await
			.expect("dial timed out");
		if dialed.is_err() {
			accept.abort();
			return None;
		}
		let (server, identity, sni, _session) = kio::clock::timeout(Duration::from_secs(5), accept)
			.await
			.expect("accept timed out")
			.expect("accept task panicked");
		Some((server, identity, sni))
	}

	async fn tls_round_trip(listen: crate::listen::Config) {
		kio::clock::host_time(); // real sockets
		let server = listen.init(Default::default()).unwrap();
		// The shared HTTPS listener must route both versions in the same order.
		let acceptor = server.tls_acceptor().unwrap();
		let expected: Vec<_> = moq_net::ALPNS
			.iter()
			.flat_map(|alpn| [format!("qmux-02.{alpn}"), format!("qmux-01.{alpn}")])
			.map(String::into_bytes)
			.collect();
		assert_eq!(acceptor.config().alpn_protocols, expected);
		let mut server = server.listen().await.unwrap();
		let port = server.tcp_local_addr().unwrap().port();
		// Dial the listener's own address: `localhost` also tries `[::1]:port`, which another
		// process may hold, and a refused dial waits for every address to fail.
		let url: Url = format!("tls://127.0.0.1:{port}/room?jwt=credential").parse().unwrap();
		let accept = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.unwrap();
			assert_eq!(request.transport(), crate::Transport::Tls);
			let alpn = request.link().alpn.clone();
			assert_eq!(request.path(), "/room");
			assert_eq!(request.query(), Some("jwt=credential"));
			let session = request.ok().await.unwrap();
			(server, session, alpn)
		}));

		let dial = |insecure: bool| {
			let mut config = crate::connect::Config::default();
			config.tls.insecure = Some(insecure);
			config.tls.host_name = Some("localhost".into());
			config
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url.clone())
		};
		let untrusted = kio::clock::timeout(Duration::from_secs(5), dial(false))
			.await
			.expect("untrusted dial timed out");
		assert!(untrusted.is_err(), "an untrusted certificate must be refused");
		let session = kio::clock::timeout(Duration::from_secs(5), dial(true))
			.await
			.expect("trusted dial timed out")
			.expect("trusted dial failed");
		let live = session.live().unwrap();
		assert_eq!(live.transport, crate::Transport::Tls);
		let (_server, _accepted, alpn) = kio::clock::timeout(Duration::from_secs(5), accept)
			.await
			.expect("accept timed out")
			.expect("accept task panicked");
		let expected = format!("qmux-02.{}", live.version.alpn());
		assert_eq!(alpn, Some(expected));
	}

	async fn plain_round_trip(listen: crate::listen::Config) {
		kio::clock::host_time(); // real sockets
		let server = listen.init(Default::default()).unwrap();
		assert!(server.tls_acceptor().is_none(), "plaintext TCP has no TLS acceptor");
		let mut server = server.listen().await.unwrap();
		let port = server.tcp_local_addr().unwrap().port();
		let url: Url = format!("tcp://127.0.0.1:{port}/room?jwt=credential").parse().unwrap();
		let accept = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.unwrap();
			assert_eq!(request.transport(), crate::Transport::Tcp);
			let session = request.ok().await.unwrap();
			(server, session)
		}));

		let client = crate::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.with_reconnect(false);
		let session = kio::clock::timeout(Duration::from_secs(5), client.connect(url))
			.await
			.expect("plain TCP dial timed out")
			.expect("plain TCP dial failed");
		assert_eq!(session.live().map(|live| live.transport), Some(crate::Transport::Tcp));
		let _ = kio::clock::timeout(Duration::from_secs(5), accept)
			.await
			.expect("plain TCP accept timed out")
			.expect("plain TCP accept task panicked");
	}

	/// End-to-end failover: the preferred candidate blackholes (TEST-NET-1 never
	/// answers, or is unroutable outright in a sandbox), so the race must fall
	/// through to the loopback listener within the stagger delay.
	#[tokio::test]
	async fn failover_recovers_from_blackhole_candidate() {
		kio::clock::host_time(); // a real dial that blackholes
		let listener = Listener::bind("127.0.0.1:0".parse().unwrap())
			.await
			.expect("bind listener")
			.with_protocols(["moq-test"]);
		let addr = listener.local_addr().expect("local addr");

		let accept = tokio::spawn(crate::runtime::boxed(async move {
			listener.accept().await.expect("accept")
		}));

		let blackhole: net::SocketAddr = "192.0.2.1:9".parse().unwrap();
		let candidates = crate::resolve::Candidates::fixed([blackhole, addr]);
		let session = kio::clock::timeout(
			Duration::from_secs(5),
			connect_addrs(
				candidates,
				&["moq-test"],
				&crate::qmux_default(),
				Duration::from_millis(50),
				&Default::default(),
			),
		)
		.await
		.expect("failover timed out")
		.expect("connect failed");

		assert_eq!(session.protocol(), Some("moq-test"));
		accept.await.expect("accept task panicked");
	}

	/// moq-lite holds a stream open per subscription, so each end of a session must
	/// let its peer hold far more than qmux's default of 100 open at once.
	#[tokio::test]
	async fn sessions_grant_a_thousand_open_streams() {
		use futures_util::FutureExt as _;

		let listener = Listener::bind("127.0.0.1:0".parse().unwrap())
			.await
			.expect("bind listener")
			.with_protocols(["moq-test"]);
		let addr = listener.local_addr().expect("local addr");
		let accept = tokio::spawn(crate::runtime::boxed(async move {
			listener.accept().await.expect("accept")
		}));
		let candidates = crate::resolve::Candidates::fixed([addr]);
		let client = connect_addrs(
			candidates,
			&["moq-test"],
			&crate::qmux_default(),
			Duration::ZERO,
			&Default::default(),
		)
		.await
		.expect("connect failed");
		let server = accept.await.expect("accept task panicked");

		// Both handshakes are done, so each end knows its peer's grant, and an open
		// with credit left completes without waiting.
		for (end, session) in [("client", client), ("server", server)] {
			assert_eq!(session.version(), qmux::Version::QMux01);
			let mut held = Vec::new();
			for opened in 0..1_000 {
				let bi = session.open_bi(Default::default()).now_or_never();
				let uni = session.open_uni(Default::default()).now_or_never();
				let (Some(bi), Some(uni)) = (bi, uni) else {
					panic!("{end} stalled on stream credit after opening {opened} stream pairs");
				};
				held.push((bi.expect("open bi"), uni.expect("open uni")));
			}
		}
	}

	#[tokio::test]
	async fn connect_addrs_rejects_empty() {
		let candidates = crate::resolve::Candidates::fixed([]);
		let res = connect_addrs(
			candidates,
			&["moq-test"],
			&crate::qmux_default(),
			Duration::ZERO,
			&Default::default(),
		)
		.await;
		assert!(matches!(res, Err(Error::NoAddresses)));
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
		tcp: Config,
	}

	/// The released `--server-tcp-bind` is recognized and reported, never bound.
	#[test]
	fn released_spelling_is_reported_not_applied() {
		let config = Cli::parse_from(&[
			std::ffi::OsStr::new("--server-tcp-bind"),
			std::ffi::OsStr::new("127.0.0.1:4443"),
		])
		.unwrap()
		.tcp;
		assert_eq!(config.bind, None);

		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("--server-tcp-bind / MOQ_SERVER_TCP_BIND -> --listen-tcp-bind / MOQ_LISTEN_TCP_BIND"),
			"{reported}"
		);

		let config = Cli::parse_from(&[
			std::ffi::OsStr::new("--listen-tcp-bind"),
			std::ffi::OsStr::new("127.0.0.1:1"),
		])
		.unwrap()
		.tcp;
		assert!(config.deprecated().is_empty());
		assert_eq!(config.bind, Some("127.0.0.1:1".parse().unwrap()));
	}
}
