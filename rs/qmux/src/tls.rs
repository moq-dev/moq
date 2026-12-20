use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::TlsConnector;

use crate::transport::Stream;
use crate::{Config, Driver, Error, Session, Version, alpn};

/// TLS over TCP carrying a session, the transport a [`Client`]'s or [`Server`]'s [`Driver`] runs.
pub struct Transport(Stream<tokio_rustls::TlsStream<TcpStream>>);

crate::transport::forward!(Transport);

/// What a TLS handshake the caller ran negotiated, for [`Server::accept_established`].
pub struct Established {
	alpn: Option<Vec<u8>>,
	handshake: Arc<Handshake>,
}

impl Established {
	/// Read what `connection`'s finished handshake negotiated: its ALPN, the client's
	/// certificate chain, and its SNI.
	pub fn new(connection: &rustls::ServerConnection) -> Self {
		Self {
			alpn: connection.alpn_protocol().map(<[u8]>::to_vec),
			handshake: Handshake::new(connection.peer_certificates(), connection.server_name()),
		}
	}
}

/// A QMux client over TLS that advertises `(alpn, versions)` entries.
///
/// Each entry's `versions` slice is expanded into the TLS ALPN list as
/// `{v.prefix()}{alpn}` per version (empty = every QMux draft this crate knows
/// about). The bare version ALPNs (`qmux-02`, `qmux-01`, `qmux-00`) are
/// appended as well unless [`require_protocol`](Client::require_protocol) is
/// set, in which case only the prefixed pairs are offered. The peer's chosen
/// ALPN determines the QMux wire-format version; the `alpn_protocols` field on
/// the supplied `rustls::ClientConfig` is ignored and rebuilt from the entries.
#[derive(Clone)]
pub struct Client {
	config: Arc<rustls::ClientConfig>,
	protocols: Vec<(String, Vec<Version>)>,
	require_protocol: bool,
	session: Config,
}

impl Client {
	/// Start building a TLS client with the given `rustls::ClientConfig`.
	pub fn new(config: Arc<rustls::ClientConfig>) -> Self {
		Self {
			config,
			protocols: Vec::new(),
			require_protocol: false,
			session: Config::default(),
		}
	}

	/// Advertise `alpn` under the listed QMux wire-format versions.
	///
	/// Pass `&[v]` to pin to one version, `&[v1, v2]` to enumerate, or `&[]`
	/// to expand to every QMux draft this crate knows about.
	pub fn with_protocol(mut self, alpn: &str, versions: &[Version]) -> Self {
		self.protocols.push((alpn.to_string(), versions.to_vec()));
		self
	}

	/// Advertise multiple `(alpn, versions)` entries in preference order.
	pub fn with_protocols<'a>(mut self, entries: impl IntoIterator<Item = (&'a str, &'a [Version])>) -> Self {
		self.protocols
			.extend(entries.into_iter().map(|(a, vs)| (a.to_string(), vs.to_vec())));
		self
	}

	/// Offer only the prefixed `(alpn, version)` pairs, suppressing the bare
	/// version ALPNs (`qmux-02`, `qmux-01`, `qmux-00`) offered by default.
	pub fn require_protocol(mut self) -> Self {
		self.require_protocol = true;
		self
	}

	/// Use `config` for every session setting except the wire-format version
	/// and application protocol, which the handshake negotiates.
	pub fn with_session_config(mut self, config: Config) -> Self {
		self.session = config;
		self
	}

	/// Connect to `addr` and start a client session. `server_name` is used for
	/// SNI and certificate verification.
	///
	/// The TCP connect, the TLS handshake, and the wait for the peer's transport parameters
	/// share one [`handshake_timeout`](crate::Config::handshake_timeout).
	pub async fn connect(
		&self,
		addr: impl ToSocketAddrs,
		server_name: &str,
	) -> Result<(Session, Driver<Transport>), Error> {
		let deadline = self.session.handshake_deadline()?;
		let server_name = rustls::pki_types::ServerName::try_from(server_name)
			.map_err(|_| Error::InvalidServerName)?
			.to_owned();

		let entries = self.protocols.iter().map(|(a, vs)| (a.as_str(), vs.as_slice()));
		let prefixed = alpn::build(entries, self.require_protocol);
		// Refuse a config any offered version would refuse before dialing.
		self.session.check_offered(&prefixed)?;

		let stream = crate::config::within(deadline, TcpStream::connect(&addr)).await??;
		// Adopt the socket before TLS takes ownership; the kernel's view of the TCP
		// connection is the same either side of the encryption.
		let socket_stats = crate::tcp::adopt(&stream)?;

		let mut config = (*self.config).clone();
		config.alpn_protocols = prefixed.iter().map(|s| s.as_bytes().to_vec()).collect();

		tracing::debug!(?prefixed, "TLS connecting");

		let connector = TlsConnector::from(Arc::new(config));
		let tls_stream = crate::config::within(deadline, connector.connect(server_name, stream)).await??;

		let negotiated = tls_stream.get_ref().1.alpn_protocol();
		let negotiated_str = negotiated.and_then(|a| std::str::from_utf8(a).ok());
		tracing::debug!(?negotiated_str, "TLS negotiated ALPN");

		let (version, protocol) = alpn::parse(negotiated_str)?;
		tracing::debug!(?version, ?protocol, "parsed ALPN");

		// In strict mode a bare version ALPN would silently drop the application
		// protocol we promised to enforce.
		if self.require_protocol && protocol.is_none() {
			return Err(Error::InvalidProtocol(negotiated_str.unwrap_or("<none>").to_string()));
		}

		let session_config = self
			.session
			.clone()
			.with_negotiated(version, protocol)
			.until(deadline)?;
		let handshake = Handshake::new(tls_stream.get_ref().1.peer_certificates(), None);
		let mut transport = Stream::new(tokio_rustls::TlsStream::from(tls_stream));
		if let Some(stats) = socket_stats {
			transport = transport.with_socket_stats(stats);
		}
		// `connect` awaits the peer's transport parameters so `protocol()` is resolved.
		let (session, driver) = Session::connect(Transport(transport), session_config).await?;
		Ok((session.with_tls(handshake), driver))
	}
}

/// A QMux server over TLS that accepts `(alpn, versions)` entries.
///
/// Mirrors [`Client`]: each entry's `versions` slice is expanded into the TLS ALPN list as
/// `{v.prefix()}{alpn}` per version (empty = every QMux draft this crate knows about), and
/// the bare version ALPNs (`qmux-02`, `qmux-01`, `qmux-00`) are accepted as well unless
/// [`require_protocol`](Server::require_protocol) is set. The `alpn_protocols` field on the
/// supplied `rustls::ServerConfig` is ignored and rebuilt from the entries; rustls picks
/// one of them, and the chosen ALPN determines the QMux wire-format version.
#[derive(Clone)]
pub struct Server {
	config: Arc<rustls::ServerConfig>,
	protocols: Vec<(String, Vec<Version>)>,
	require_protocol: bool,
	session: Config,
}

impl Server {
	/// Start building a TLS server with the given `rustls::ServerConfig`.
	pub fn new(config: Arc<rustls::ServerConfig>) -> Self {
		Self {
			config,
			protocols: Vec::new(),
			require_protocol: false,
			session: Config::default(),
		}
	}

	/// Accept `alpn` under the listed QMux wire-format versions.
	///
	/// Pass `&[v]` to pin to one version, `&[v1, v2]` to enumerate, or `&[]`
	/// to expand to every QMux draft this crate knows about.
	pub fn with_protocol(mut self, alpn: &str, versions: &[Version]) -> Self {
		self.protocols.push((alpn.to_string(), versions.to_vec()));
		self
	}

	/// Accept multiple `(alpn, versions)` entries in preference order.
	pub fn with_protocols<'a>(mut self, entries: impl IntoIterator<Item = (&'a str, &'a [Version])>) -> Self {
		self.protocols
			.extend(entries.into_iter().map(|(a, vs)| (a.to_string(), vs.to_vec())));
		self
	}

	/// Accept only the prefixed `(alpn, version)` pairs, refusing the bare version ALPNs
	/// (`qmux-02`, `qmux-01`, `qmux-00`) accepted by default.
	pub fn require_protocol(mut self) -> Self {
		self.require_protocol = true;
		self
	}

	/// Use `config` for every session setting except the wire-format version
	/// and application protocol, which the handshake negotiates.
	pub fn with_session_config(mut self, config: Config) -> Self {
		self.session = config;
		self
	}

	/// The ALPNs this server accepts, in preference order.
	fn alpns(&self) -> Vec<String> {
		let entries = self.protocols.iter().map(|(a, vs)| (a.as_str(), vs.as_slice()));
		alpn::build(entries, self.require_protocol)
	}

	/// Accept a TLS connection over an established TCP stream, disabling Nagle on it.
	///
	/// This awaits both the TLS handshake and the QMux handshake (the peer's
	/// transport parameters), which share the session's
	/// [`handshake_timeout`](crate::Config::handshake_timeout). Run each accept
	/// on its own task so a slow or non-cooperative peer can't stall your
	/// `listener.accept()` loop.
	///
	/// The returned session reports the client's certificate chain, when the
	/// `rustls::ServerConfig` asked for one and the client presented it, and the
	/// SNI it sent (see [`Session::peer_certificates`] and [`Session::server_name`]).
	pub async fn accept(&self, stream: TcpStream) -> Result<(Session, Driver<Transport>), Error> {
		let deadline = self.session.handshake_deadline()?;
		let alpns = self.alpns();
		// Refuse a config any accepted version would refuse before the handshake.
		self.session.check_offered(&alpns)?;
		let socket_stats = crate::tcp::adopt(&stream)?;
		let mut config = (*self.config).clone();
		config.alpn_protocols = alpns.into_iter().map(String::into_bytes).collect();
		let acceptor = TlsAcceptor::from(Arc::new(config));
		let tls_stream = crate::config::within(deadline, acceptor.accept(stream)).await??;
		let established = Established::new(tls_stream.get_ref().1);
		let stream = Stream::new(tokio_rustls::TlsStream::from(tls_stream));
		self.establish(stream, established, socket_stats, deadline, Transport)
			.await
	}

	/// Accept a session over a TLS stream whose handshake the caller already ran,
	/// such as a listener that reads the ClientHello to pick a config for its port.
	/// `established` is what that handshake negotiated, read from its rustls connection
	/// before the stream is handed over.
	///
	/// The ALPN that handshake negotiated names the wire-format version, and the
	/// session reports the client's certificate chain and SNI as an
	/// [`accept`](Self::accept)ed one does. The caller's handshake chose that ALPN, so
	/// of the protocol settings only [`require_protocol`](Self::require_protocol) applies,
	/// refusing a bare version. `socket_stats` reports on the TCP
	/// connection underneath; take it before TLS wraps the socket, as
	/// [`accept`](Self::accept) does.
	pub async fn accept_established<T>(
		&self,
		stream: T,
		established: Established,
		socket_stats: Option<crate::SharedSocketStats>,
	) -> Result<(Session, Driver<Stream<T>>), Error>
	where
		T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
	{
		let deadline = self.session.handshake_deadline()?;
		self.establish(Stream::new(stream), established, socket_stats, deadline, |stream| {
			stream
		})
		.await
	}

	/// Start a session over a finished TLS handshake, driving `stream` as `wrap` returns it and
	/// waiting for the peer's parameters until `deadline`.
	async fn establish<T, W>(
		&self,
		mut stream: Stream<T>,
		established: Established,
		socket_stats: Option<crate::SharedSocketStats>,
		deadline: Option<kio::clock::Instant>,
		wrap: impl FnOnce(Stream<T>) -> W,
	) -> Result<(Session, Driver<W>), Error>
	where
		T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
		W: crate::transport::Transport,
	{
		let negotiated = established.alpn.as_deref().and_then(|a| std::str::from_utf8(a).ok());
		tracing::debug!(?negotiated, "TLS accepted, negotiated ALPN");
		let (version, protocol) = alpn::parse(negotiated)?;
		tracing::debug!(?version, ?protocol, "parsed ALPN");
		if self.require_protocol && protocol.is_none() {
			return Err(Error::InvalidProtocol(negotiated.unwrap_or("<none>").to_string()));
		}

		let session_config = self
			.session
			.clone()
			.with_negotiated(version, protocol)
			.until(deadline)?;
		if let Some(stats) = socket_stats {
			stream = stream.with_socket_stats(stats);
		}
		// `accept` awaits the peer's transport parameters so `protocol()` is resolved.
		let (session, driver) = Session::accept(wrap(stream), session_config).await?;
		Ok((session.with_tls(established.handshake), driver))
	}
}

/// What a session's TLS handshake learned about the peer, captured before the
/// stream is handed to the session.
#[derive(Debug)]
pub(crate) struct Handshake {
	peer_certificates: Option<Vec<CertificateDer<'static>>>,
	server_name: Option<String>,
}

impl Handshake {
	pub(crate) fn new(peer_certificates: Option<&[CertificateDer<'static>]>, server_name: Option<&str>) -> Arc<Self> {
		Arc::new(Self {
			peer_certificates: peer_certificates.map(<[_]>::to_vec),
			server_name: server_name.map(str::to_owned),
		})
	}
}

impl Session {
	pub(crate) fn with_tls(mut self, handshake: Arc<Handshake>) -> Self {
		self.tls = Some(handshake);
		self
	}

	/// The certificate chain the peer presented in the TLS handshake, leaf first.
	///
	/// On a [`Client`] session, or a [`crate::ws::Client`] session dialed over `wss://`,
	/// this is the server's chain. On a [`Server`] session it is the client's, and only
	/// when the `rustls::ServerConfig` asked for one and the client sent it; its
	/// client-certificate verifier has already accepted the chain. `None` on a session
	/// not carried by TLS.
	pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
		self.tls.as_ref()?.peer_certificates.as_deref()
	}

	/// The SNI the client sent, on a session a [`Server`] accepted. `None` when the
	/// client sent none, on a [`Client`] session, or off TLS.
	pub fn server_name(&self) -> Option<&str> {
		self.tls.as_ref()?.server_name.as_deref()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A TLS client that connects but never says hello fails the accept at the session's
	/// handshake deadline, rather than holding it open.
	#[tokio::test(start_paused = true)]
	async fn a_silent_tls_client_times_out_the_handshake() {
		use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key).unwrap();
		let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
		let config = rustls::ServerConfig::builder_with_provider(moq_crypto::provider::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(vec![CertificateDer::from(cert.der().to_vec())], key)
			.unwrap();
		let server = Server::new(Arc::new(config));

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
		let (socket, _) = listener.accept().await.unwrap();
		let start = kio::clock::now();
		let accepted = server.accept(socket).await;
		assert!(
			matches!(accepted, Err(Error::HandshakeTimeout)),
			"{:?}",
			accepted.map(|_| ())
		);
		assert_eq!(kio::clock::now() - start, Config::default().handshake_timeout.unwrap());
	}
}
