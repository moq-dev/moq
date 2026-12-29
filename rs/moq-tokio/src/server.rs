//! Accepting peers: the [`Server`], its [`Request`]s, and the [`Config`] it is built from.
//!
//! [`Config`] pairs the accept half of an endpoint ([`crate::listen::Config`]) with the
//! QUIC settings ([`crate::quic::Config`]) a binary shares with its dial half. The dial
//! side is [`crate::client`].

use std::net;
#[cfg(any(test, unix))]
use std::path::PathBuf;

use crate::{Error, Transport};
use moq_net::Session;
use url::Url;

mod peer;
#[cfg(not(feature = "_kixel"))]
pub(crate) use peer::Peer;
#[cfg(feature = "_kixel")]
pub use peer::Peer;

pub use kuic_sock::admission::{Admission, Admitted};
pub use kuic_sock::remote::RemoteAddr;

// Only the transports that finish their handshake in a spawned future need `.boxed()`;
// the stream listeners hand back an already-built `Request`.
use futures_util::FutureExt;
// The pending handshakes of the transports `Server` accepts itself.
use futures_util::{
	future::BoxFuture,
	stream::{FuturesUnordered, StreamExt},
};

struct QuicAccept {
	server: moq_net::Server,
	local: Option<net::SocketAddr>,
	alpns: Vec<&'static str>,
	tls: crate::tls::Serve,
	deadline: Option<kio::clock::Instant>,
	active: Admitted,
	pre_handshake: crate::quic::PreHandshakePermit,
}

fn accept_quic(
	conn: crate::quic::driver::endpoint::Incoming,
	options: QuicAccept,
) -> BoxFuture<'static, Option<crate::Result<Peer>>> {
	Box::pin(crate::panic::isolate(
		async move {
			let QuicAccept {
				server,
				local,
				alpns,
				tls,
				deadline,
				active,
				pre_handshake,
			} = options;
			let Accepted {
				session,
				url,
				identity,
				certificate,
				authority,
				mut link,
			} = within(deadline, crate::quic::accept(conn, alpns, tls)).await?;
			drop(pre_handshake);
			link.local = local;
			let under = Under::Quic(session.connection().clone());
			let transport = match url {
				Some(_) => Transport::WebTransport,
				None => Transport::Quic,
			};
			let incoming = Incoming {
				transport,
				url,
				link,
				authority,
				identity,
				certificate,
				deadline,
				active,
			};
			Peer::accept(&server, session, under, incoming).await
		}
		.boxed(),
	))
}

impl crate::listen::Config {
	/// Build the [`Server`] this config describes, binding its listeners.
	pub fn init(self, quic: crate::quic::Config) -> crate::Result<Server> {
		Config {
			listen: self,
			quic,
			..Default::default()
		}
		.init()
	}

	/// Build a server with only the `tcp`/`unix` listeners, leaving the QUIC
	/// (UDP) bind to someone else.
	///
	/// For a process whose QUIC lives on other threads: a
	/// [`worker::Workers`](crate::worker::Workers) group holds the UDP port from
	/// its own pinned threads while this server keeps the stream listeners on the
	/// caller's runtime. A server with no stream listener configured accepts
	/// nothing, which is the honest outcome rather than a surprise UDP bind.
	///
	/// Distinct from clearing [`bind`](crate::listen::Config::bind), which still
	/// opens the default QUIC listener when nothing else is configured.
	pub fn init_streams(self) -> crate::Result<Server> {
		Config {
			listen: self,
			..Default::default()
		}
		.init_streams()
	}

	/// Returns the configured versions, defaulting to all if none specified.
	pub fn versions(&self) -> moq_net::Versions {
		if self.version.is_empty() {
			moq_net::Versions::default()
		} else {
			moq_net::Versions::from(self.version.clone())
		}
	}

	/// The moq-net server every listener accepts sessions with: its versions
	/// and its accept deadline.
	///
	/// [`server::Config::server`](Config::server) adds what no flag or file can set.
	///
	/// Refuses a zero timeout, as [`resolved_timeout`](Self::resolved_timeout) does.
	pub fn server(&self) -> crate::Result<moq_net::Server> {
		Ok(moq_net::Server::new()
			.with_timeout(self.resolved_timeout()?)
			.with_versions(self.versions()))
	}

	/// Whether a QUIC, TCP, or Unix bind is explicitly configured.
	pub fn has_explicit_bind(&self) -> bool {
		self.bind.is_some() || self.has_stream_listener()
	}

	/// Whether this asks for a QUIC listener: [`bind`](Self::bind) is set, or no
	/// stream listener replaces the default one.
	pub fn serves_quic(&self) -> bool {
		self.bind.is_some() || !self.has_stream_listener()
	}

	/// Whether a `tcp`/`unix` stream listener is configured.
	///
	/// When true and [`bind`](Self::bind) is unset, the server runs stream-only
	/// (no default QUIC listener).
	fn has_stream_listener(&self) -> bool {
		#[cfg(unix)]
		if self.unix.bind.is_some() {
			return true;
		}
		self.tcp.bind.is_some()
	}
}

/// Default bind address used when [`crate::listen::Config::bind`] is not set.
pub const DEFAULT_BIND: net::SocketAddr =
	net::SocketAddr::V6(net::SocketAddrV6::new(net::Ipv6Addr::UNSPECIFIED, 443, 0, 0));

/// Which listeners a [`Server`] opens, out of the ones its config describes.
///
/// Not configuration, which is why it is a constructor argument rather than a
/// field on [`crate::listen::Config`]: it says how *one process* splits its
/// listeners across threads, not what the process listens on. Keeping it out of
/// the config also keeps it off the Usage and serde surface, where it would be a
/// flag nobody can set and a field every round-trip drops.
#[derive(Debug, Default)]
pub(crate) enum Parts {
	/// Every listener the config asks for.
	#[default]
	All,

	/// The stream (`tcp`/`unix`) listeners only.
	Streams,

	/// The QUIC listener only, on one worker's socket. Folding the socket in
	/// here is what stops a worker and a stream-only server from being asked for
	/// at once.
	Worker(crate::worker::Socket),
}

impl Parts {
	/// Whether a QUIC backend should be built.
	fn quic(&self) -> bool {
		matches!(self, Self::All | Self::Worker(_))
	}

	/// Whether the `tcp`/`unix` listeners should be opened.
	fn streams(&self) -> bool {
		matches!(self, Self::All | Self::Streams)
	}

	/// This server's worker socket, when it serves one.
	/// Consuming, because only one backend may own the serving handle.
	fn worker(self) -> Option<crate::worker::Socket> {
		match self {
			Self::Worker(socket) => Some(socket),
			_ => None,
		}
	}
}

/// Everything a [`Server`] is built from.
///
/// Distinct from [`crate::listen::Config`], which is only the accept half of an endpoint:
/// this pairs that half with the [`quic::Config`](crate::quic::Config) a binary shares
/// between listening and dialing, because a `Server` needs both and neither owns the
/// other. Grouping them here is what lets a future knob land as a field rather than as
/// another constructor parameter. The mirror of [`crate::client::Config`].
///
/// Most callers want the [`crate::listen::Config::init`] shorthand instead.
#[derive(Default)]
#[non_exhaustive]
pub struct Config {
	/// The TLS policy to serve with, shared by every listener given a clone of it, in place of
	/// the flags in [`listen.tls`](crate::listen::Config::tls), which must be empty when this
	/// is set.
	///
	/// For what no flag or config file can say, such as a crypto provider, a certificate
	/// resolver, or a mandatory client certificate: build it with
	/// [`tls::Listen::load`](crate::tls::Listen::load). `None` converts `listen.tls`.
	pub tls: Option<crate::tls::Serve>,

	/// The implementation to advertise in SETUP, as space-separated `name/version`
	/// product tokens. `None` advertises [`moq_net::IMPLEMENTATION`]; empty advertises
	/// nothing.
	pub implementation: Option<String>,

	/// Decline MoQ Solicit, acting as a moq-transport peer without it. A test's door, not a
	/// setting.
	#[cfg(feature = "_test")]
	pub decline_solicit: bool,

	/// Tracks accepted transports through their handshake and session lifetime.
	pub admission: kuic_sock::admission::Admission,
	/// The accept side of the endpoint: what to listen on and how to be trusted.
	pub listen: crate::listen::Config,

	/// How clients keep reaching this server when others share its address.
	pub routing: crate::listen::Routing,

	/// What only moq-relay's own listeners set, via the private `_relay` feature.
	#[cfg(any(feature = "_relay", test))]
	pub relay: Relay,

	/// QUIC socket and transport settings, shared with [`crate::Client`].
	pub quic: crate::quic::Config,

	/// Takes [`link`](crate::link)s beside MoQ sessions, on every listener. A client that offers
	/// both protocols on one connection gets a link, which can carry its session.
	#[cfg(feature = "_kixel")]
	pub link: Option<crate::link::Config>,

	/// A standalone WebSocket listener on a separate TCP port.
	pub websocket: Option<crate::websocket::Listener>,

	/// The origin published to every accepted session.
	pub publisher: Option<moq_net::origin::Consumer>,

	/// The origin that receives every accepted session's publications.
	pub subscriber: Option<moq_net::origin::Producer>,

	/// Per-connection statistics context.
	pub stats: moq_net::stats::Session,

	/// What the QUIC socket diverts from the shared port and drops; keep a clone to
	/// take its [`webrtc`](crate::quic::demux::Demux::webrtc) feed, its
	/// [`srt`](crate::quic::demux::Demux::srt) feed once the port is bound, or read its counters.
	pub demux: crate::quic::demux::Demux,

	/// The UDP socket the caller already holds, served for QUIC in place of binding
	/// [`listen.bind`](crate::listen::Config::bind), which then only says that QUIC is
	/// served. Refused without a QUIC listener, and by a
	/// [worker group](crate::worker::Workers), which serves a socket per worker.
	///
	/// Bind it with [`bind::udp`](crate::bind::udp) for the buffers and dual-stack
	/// options a listener of ours gets.
	pub udp: Option<net::UdpSocket>,

	/// Stream listeners the caller already holds, served in place of binding the
	/// configured addresses.
	pub streams: Streams,

	/// The simulated host the QUIC endpoint binds on, at the configured bind port, in place of
	/// a UDP socket. For tests on `kio::clock::sim`; see [`crate::quic::driver::sim`].
	#[cfg(feature = "_test")]
	pub sim: Option<crate::quic::driver::sim::Host>,
}

/// The settings of moq-relay's own listeners, for [`Config::relay`].
#[cfg(any(feature = "_relay", test))]
#[derive(Clone, Debug, Default)]
pub struct Relay {
	/// Offer the `ietf` extension on moq-lite-07.
	#[cfg(feature = "_relay")]
	pub ietf: bool,

	/// Admission policy applied before a QUIC TLS handshake, or `None` for the public backlog.
	pub pre_handshake: Option<PreHandshake>,

	/// The role of this listener among those configured with the same
	/// [`reset.secret`](crate::listen::Reset::secret), or `None` for the secret's own key.
	pub reset_label: Option<String>,
}

/// Bounds work that an untrusted QUIC source can hold before TLS completes.
#[cfg(any(feature = "_relay", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreHandshake {
	/// Maximum number of simultaneous pre-handshake connections from one source IPv4 address or
	/// IPv6 /64 prefix.
	pub max_per_source: std::num::NonZeroUsize,
}

/// Stream listeners bound outside the [`Server`], for [`Config::streams`]: the
/// sockets a process took over from the one it replaces, which go on accepting
/// the connections already queued on them.
///
/// Each still needs its listener configured (`listen.tcp.bind`,
/// `listen.unix.bind`), which says how to serve it; the socket replaces only the
/// bind. A Unix socket's path belongs to whoever bound it, so a listener served
/// from one never changes its mode or unlinks it.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Streams {
	/// Served for `listen.tcp.bind`. Must be listening.
	pub tcp: Option<std::net::TcpListener>,
	/// Served for `listen.unix.bind`. Must be listening.
	#[cfg(unix)]
	pub unix: Option<std::os::unix::net::UnixListener>,
}

impl Config {
	/// Build the [`Server`] this config describes, binding the QUIC socket up front.
	///
	/// The stream (`tcp`/`unix`) listeners bind asynchronously, so they wait for
	/// [`Server::listen`].
	pub fn init(self) -> crate::Result<Server> {
		Server::build(self, Parts::All)
	}

	/// Build a server with only its TCP and Unix listeners.
	pub fn init_streams(self) -> crate::Result<Server> {
		Server::build(self, Parts::Streams)
	}

	/// The moq-net server every listener accepts sessions with:
	/// [`listen::Config::server`](crate::listen::Config::server), advertising
	/// [`implementation`](Self::implementation).
	pub fn server(&self) -> crate::Result<moq_net::Server> {
		let mut server = self.listen.server()?;
		#[cfg(feature = "_test")]
		{
			server = server.with_solicit(!self.decline_solicit);
		}
		if let Some(implementation) = &self.implementation {
			server = server.with_implementation(implementation);
		}
		#[cfg(feature = "_relay")]
		{
			server = server.with_ietf(self.relay.ietf);
		}
		Ok(server)
	}

	/// The served identity and client-auth policy: [`tls`](Self::tls) when it is set, else what
	/// the [`listen.tls`](crate::listen::Config::tls) flags load.
	///
	/// Refuses both at once.
	pub fn load_tls(&self) -> crate::Result<crate::tls::Serve> {
		match &self.tls {
			Some(_) if self.listen.tls.configured() => Err(crate::tls::Error::ConflictingServe.into()),
			Some(tls) => Ok(tls.clone()),
			None => Ok(crate::tls::Listen::try_from(self.listen.tls.clone())?.load()?),
		}
	}

	/// Copy the settings one QUIC worker owns.
	pub(crate) fn worker(&self) -> Self {
		Self {
			listen: self.listen.clone(),
			routing: self.routing.clone(),
			#[cfg(any(feature = "_relay", test))]
			relay: self.relay.clone(),
			tls: self.tls.clone(),
			implementation: self.implementation.clone(),
			#[cfg(feature = "_test")]
			decline_solicit: self.decline_solicit,
			quic: self.quic.clone(),
			#[cfg(feature = "_kixel")]
			link: self.link,
			websocket: None,
			publisher: self.publisher.clone(),
			subscriber: self.subscriber.clone(),
			stats: self.stats.clone(),
			admission: self.admission.clone(),
			demux: self.demux.clone(),
			udp: None,
			streams: Streams::default(),
			#[cfg(feature = "_test")]
			sim: self.sim.clone(),
		}
	}
}

/// Server for accepting MoQ connections.
///
/// Accepts QUIC and optionally WebSocket, plus QMux over TCP (`--listen-tcp-bind`,
/// with TLS when enabled or when a TLS identity is configured) or plaintext Unix sockets
/// (`--listen-unix-bind`). Create via
/// [`crate::listen::Config::init`] or [`Config::init`].
pub struct Server {
	admission: kuic_sock::admission::Admission,
	moq: moq_net::Server,
	/// The application protocols every listener but the stream ones offers.
	alpns: Vec<&'static str>,
	/// Pending handshakes, each isolated: one panicking (`None`) must not end the listener.
	/// Each is boxed before `isolate` wraps it, so a debug build never holds a
	/// handshake's large state twice on the accept loop's stack.
	accept: FuturesUnordered<BoxFuture<'static, Option<crate::Result<Peer>>>>,
	/// QUIC TLS and SETUP can run on separate workers. Dropping the listener cancels them.
	handshakes: tokio::task::JoinSet<Option<crate::Result<Peer>>>,
	streams: StreamListeners,
	/// The `tls://` config another listener can serve, when a listen identity is loaded.
	tls_stream: Option<TcpTls>,
	quic: Option<crate::quic::Server>,
	websocket: Option<crate::websocket::Listener>,
}

impl Server {
	/// Build a server from its config, binding the QUIC socket up front.
	#[deprecated(note = "use `server::Config::init`")]
	pub fn new(config: Config) -> crate::Result<Self> {
		config.init()
	}

	/// [`Config::init`], for a caller that opens only some of the config's listeners.
	pub(crate) fn build(mut config: Config, parts: Parts) -> crate::Result<Self> {
		// Refuse here rather than in `init`, so a caller that skipped its own check
		// can't reach a listener that quietly ignored half of what it was given.
		let mut deprecated = config.listen.deprecated();
		deprecated.extend(config.routing.deprecated());
		deprecated.extend(config.quic.deprecated());
		if !deprecated.is_empty() {
			return Err(Error::Deprecated(deprecated));
		}

		// Resolve here rather than in `init`, so a caller that builds the config by hand
		// gets the released spellings folded in too. A TCP bind with an unset TLS flag
		// follows the configured server identity, while an explicit false remains plaintext.
		let has_tls_identity = config.tls.is_some()
			|| !config.listen.tls.cert.is_empty()
			|| !config.listen.tls.key.is_empty()
			|| !config.listen.tls.generate.is_empty();
		if config.listen.tcp.bind.is_some() {
			config.listen.tcp.tls = Some(config.listen.tcp.tls.unwrap_or(has_tls_identity));
		}
		config.listen.validate()?;
		config.routing.validate()?;
		if config.listen.cids.is_some() && config.routing.lb.id.is_some() {
			return Err(Error::NoBackend(
				"listen.cids cannot be combined with --listen-lb-id, which encodes its own connection IDs",
			));
		}

		// Build a QUIC backend when `--listen` is set, or when nothing else
		// is (the default). A stream-only server (`--listen-unix-bind` with no
		// `--listen`) doesn't also open UDP/443.
		let build_quic = parts.quic() && config.listen.serves_quic();
		// Read before the member is taken out below, which consumes `parts`.
		let build_streams = parts.streams();
		let tcp_tls = build_streams && config.listen.tcp.bind.is_some() && config.listen.tcp.tls == Some(true);
		// A stream-only server would silently ignore what only QUIC reads. A caller
		// opening only the streams owns QUIC elsewhere, which reads them.
		let stream_only = parts.quic() && !build_quic;
		if stream_only {
			config.listen.validate_stream_only()?;
			config.routing.validate_stream_only()?;
			// The QUIC backend and a `tls://` listener verify client certificates; the
			// other qmux listeners (plaintext tcp/unix/websocket) never ask for one, so a
			// server with neither would ignore client authentication.
			if !tcp_tls && !config.listen.tls.root.is_empty() {
				return Err(Error::MtlsUnsupported);
			}
			if !tcp_tls && config.tls.as_ref().is_some_and(crate::tls::Serve::has_client_auth) {
				return Err(Error::MtlsUnsupported);
			}
			if !tcp_tls && config.tls.is_some() && config.listen.tcp.bind.is_none() {
				return Err(Error::NoBackend(
					"server::Config::tls needs a TLS listener (--listen or --listen-tcp-tls)",
				));
			}
		}
		let tls = match build_quic || tcp_tls || config.tls.is_some() {
			true => Some(config.load_tls()?),
			false => None,
		};
		let mut moq = config.server()?;

		let Config {
			admission,
			listen: config,
			routing,
			#[cfg(any(feature = "_relay", test))]
			relay,
			quic,
			#[cfg(feature = "_kixel")]
			link,
			tls: _,
			implementation: _,
			#[cfg(feature = "_test")]
				decline_solicit: _,
			websocket,
			publisher,
			subscriber,
			stats,
			demux,
			udp,
			streams: prebound,
			#[cfg(feature = "_test")]
			sim,
		} = config;

		let versions = config.versions();
		let protocols = Protocols {
			#[cfg(feature = "_kixel")]
			link: link.is_some(),
			moq: versions.clone(),
		};

		quic.validate()?;
		// The QUIC endpoint holds each connection's receive window back until admission, and
		// a qmux session starts at it already.
		let resolved = quic.resolve();
		let window = std::num::NonZeroU64::new(resolved.receive_window);
		#[cfg(feature = "_kixel")]
		let resolved = crate::quic::Resolved {
			initial_bidi_window: link.and_then(|link| link.window(window)),
			..resolved
		};

		if udp.is_some() && !build_quic {
			return Err(Error::NoBackend("server::Config::udp needs a QUIC listener (--listen)"));
		}
		#[cfg(feature = "_test")]
		if udp.is_some() && sim.is_some() {
			return Err(Error::NoBackend("server::Config::udp cannot serve a simulated host"));
		}
		// A worker's socket is a serving handle its group released, so the backend
		// may take it only once. A group never passes `udp` along.
		let socket = parts
			.worker()
			.or_else(|| udp.map(|socket| crate::worker::Socket::External { worker: 0, socket }));

		let quic = build_quic
			.then(|| {
				crate::quic::Server::new(crate::quic::Options {
					config: config.clone(),
					routing: routing.clone(),
					#[cfg(any(feature = "_relay", test))]
					relay: relay.clone(),
					// Every qmux session this server accepts starts at the same windows.
					quic: resolved.clone(),
					alpns: protocols.alpns(),
					socket,
					tls: tls.clone().expect("QUIC needs TLS"),
					demux: demux.clone(),
					#[cfg(feature = "_test")]
					sim: sim.clone(),
				})
			})
			.transpose()?;

		// Collect the configured stream listeners (at most one TCP, one Unix).
		let mut stream_binds = Vec::new();
		let Streams {
			tcp: mut prebound_tcp,
			#[cfg(unix)]
				unix: mut prebound_unix,
		} = prebound;
		if prebound_tcp.is_some() && !(build_streams && config.tcp.bind.is_some()) {
			return Err(Error::NoBackend("server::Config::streams.tcp needs --listen-tcp-bind"));
		}
		#[cfg(unix)]
		if prebound_unix.is_some() && !(build_streams && config.unix.bind.is_some()) {
			return Err(Error::NoBackend(
				"server::Config::streams.unix needs --listen-unix-bind",
			));
		}
		let tls_stream = tls.map(|tls| TcpTls::new(&protocols, tls)).transpose()?;
		if let Some(addr) = config.tcp.bind.filter(|_| build_streams) {
			let tls = match config.tcp.tls == Some(true) {
				true => Some(tls_stream.clone().expect("TLS stream needs an identity")),
				false => None,
			};
			stream_binds.push(StreamBind::Tcp(addr, tls, prebound_tcp.take()));
		}
		#[cfg(unix)]
		if let Some(path) = config.unix.bind.clone().filter(|_| build_streams) {
			stream_binds.push(StreamBind::Unix(path, prebound_unix.take()));
		}
		// `None` (or an all-empty allowlist) means the listener enforces nothing.
		#[cfg(unix)]
		let unix_allow = (!config.unix.allow.is_empty()).then(|| config.unix.allow.clone());
		let streams = StreamListeners::new(
			stream_binds,
			protocols.streams(),
			resolved.clone(),
			#[cfg(unix)]
			unix_allow,
		);

		moq = moq.with_stats(stats);
		if let Some(window) = window {
			moq = moq.with_receive_window(window);
		}
		if let Some(publisher) = publisher {
			moq = moq.with_publisher(publisher);
		}
		if let Some(subscriber) = subscriber {
			moq = moq.with_subscriber(subscriber);
		}

		let websocket = websocket.map(|websocket| websocket.with_quic(&resolved).with_alpns(&protocols.alpns()));
		Ok(Server {
			admission,
			accept: Default::default(),
			handshakes: Default::default(),
			moq,
			alpns: protocols.alpns(),
			streams,
			tls_stream,
			quic,
			websocket,
		})
	}

	/// Serve `tls://` on connections another listener accepts, such as an HTTPS
	/// server that shares its port with it (see [`crate::tcp::TlsAcceptor`]).
	///
	/// `None` when this server loaded no listen TLS identity, as a plaintext-only
	/// stream server does not.
	pub fn tls_acceptor(&self) -> Option<crate::tcp::TlsAcceptor> {
		let tls = self.tls_stream.as_ref()?;
		let server = self.moq.clone().with_versions(self.streams.protocols.moq.clone());
		let session = crate::qmux_config(&self.streams.quic);
		Some(crate::tcp::TlsAcceptor::new(
			tls.config.clone(),
			tls.serve.clone(),
			session,
			server,
		))
	}

	/// A live handle to the certificates this server is serving.
	///
	/// Use it to publish the SHA-256 fingerprints of a generated certificate at
	/// `/certificate.sha256`, which an `http://` client pins to reach a
	/// self-signed server. The handle tracks cert hot reloads, so hold it rather
	/// than the values it returns.
	///
	/// Empty when the server has no TLS identity, as with plaintext TCP alone.
	pub fn certificates(&self) -> crate::tls::Certificates {
		if let Some(quic) = self.quic.as_ref() {
			return quic.certificates();
		}
		self.tls_stream
			.as_ref()
			.map(|tls| tls.serve.certificates())
			.unwrap_or_default()
	}

	/// The accept-loop health of every listener this server owns that performs a real
	/// `accept(2)`: the `tcp`/`unix` stream listeners and, if one was set,
	/// [`Config::websocket`].
	///
	/// Empty on a QUIC-only server, which is the honest answer rather than a
	/// convenient one: a QUIC backend multiplexes every session over one UDP socket,
	/// so it never calls `accept` and has nothing that could fail this way. Publishing
	/// a zero for it would read as a watch that is passing when it can never fire.
	///
	/// Available before [`listen`](Self::listen), so an owner can register these with
	/// a metrics endpoint at startup even though the sockets bind there.
	pub fn accept_health(&self) -> Vec<crate::accept::Health> {
		let mut health = self.streams.health.clone();
		health.extend(self.websocket.as_ref().map(|ws| ws.accept_health()));
		health
	}

	/// Bind whatever is still unbound and hand back the [`Listener`], without
	/// accepting.
	///
	/// Same terminal bind as [`listen`](Self::listen), including ephemeral ports
	/// via [`Listener::tcp_local_addr`]. Stream accept loops stay stopped until
	/// [`Listener::accept`], so nothing is read off the socket before the caller
	/// is ready to take sessions. [`listen`](Self::listen) is this plus starting
	/// those loops immediately.
	///
	/// A bind failure is the error, not a silent `None` from a later accept. It
	/// leaves nothing bound: the partially built `Listener` drops here, closing
	/// whatever it opened. Build a fresh `Server` from the (cloneable) config to try
	/// again.
	pub async fn bind(mut self) -> crate::Result<Listener> {
		crate::runtime::scope(async move {
			self.streams.bind().await?;
			Ok(Listener { server: self })
		})
		.await
	}

	/// Start serving: bind whatever is still unbound and hand back the
	/// [`Listener`] to accept sessions from.
	///
	/// Terminal, and that is the point: it consumes the `Server`, so the builders
	/// above cannot run afterwards and every session is served the configuration
	/// this call captured. The QUIC socket is bound by [`crate::listen::Config::init`], but
	/// the stream (`tcp`/`unix`) listeners bind asynchronously, so they bind here, and
	/// their accept loops start here too. Use [`bind`](Self::bind) to learn the
	/// port without accepting yet.
	///
	/// A bind failure is the error, not a silent `None` from a later accept. It
	/// leaves nothing bound: the partially built `Listener` drops here, closing
	/// whatever it opened. Build a fresh `Server` from the (cloneable) config to try
	/// again.
	pub async fn listen(self) -> crate::Result<Listener> {
		let mut listener = self.bind().await?;
		// Accept immediately, so a dial can finish its handshake before the
		// caller polls `accept`. `bind` leaves that until the first accept.
		let server = listener
			.server
			.moq
			.clone()
			.with_versions(listener.server.streams.protocols.moq.clone());
		listener.server.streams.serve(&server, &listener.server.admission);
		Ok(listener)
	}

	/// The body of [`Listener::accept`]. Stream accept loops start here if
	/// [`Server::bind`] left them stopped; [`Server::listen`] already started them.
	fn accept_next(&mut self) -> BoxFuture<'_, crate::Result<Peer>> {
		Box::pin(async move {
			// A `bind` (rather than `listen`) leaves the stream loops stopped so an
			// embedder can read the port before it is willing to take sessions.
			// Starting them here, on the first accept, is that moment.
			let server = self.moq.clone().with_versions(self.streams.protocols.moq.clone());
			self.streams.serve(&server, &self.admission);
			loop {
				// The QUIC endpoint address, reported as a QUIC session's local side.
				let local = self.local_addr();
				let quic_tls = self.quic.as_ref().map(|quic| quic.tls.clone());

				// tokio::select! does not support cfg directives on arms, so we need to create the futures here.
				// `Some(None)` once a configured endpoint stops, which only losing its
				// driver does while we accept.
				let quic_accept = async {
					if let Some(quic) = self.quic.as_mut() {
						return Some(quic.accept_with_admission().await);
					}
					None
				};

				let ws_ref = self.websocket.as_ref();
				let ws_accept = async {
					match ws_ref {
						// The upgrade future would size every select arm's output, even
						// while polling an inline QUIC handshake on a small debug stack.
						Some(ws) => Some(Box::pin(ws.accept_pending().await)),
						None => None,
					}
				};

				let setup = Setup {
					admission: self.admission.clone(),
					server: self.moq.clone(),
				};
				let alpns = &self.alpns;

				// An absent transport resolves `None` rather than parking, so its arm is
				// disabled instead of holding the `select!` open. That is what lets `else`
				// mean "nothing is left that could accept" instead of "the one transport
				// nobody configured is still notionally pending".
				let stream_accept = self.streams.recv();

				let result = tokio::select! {
					Some(request) = stream_accept => request.map(|request| Some(Ok(request))),
					Some(result) = quic_accept => {
						// The process would keep its other listeners and silently drop
						// QUIC, so stop accepting at all and let the owner fail loudly.
						let Some((conn, pre_handshake)) = result else {
							self.shutdown().await;
							return Err(Error::Accept(Transport::Quic));
						};
						let alpns = alpns.clone();
						let tls = quic_tls.expect("an accepting QUIC endpoint has its TLS");
						let deadline = setup.deadline();
						// Closed for drain: refuse so the peer redials elsewhere at once.
						let Some(active) = setup.admission.enter() else {
							conn.refuse();
							continue;
						};
						let handshake = accept_quic(
							conn,
							QuicAccept {
								server: setup.server.clone(),
								local,
								alpns,
								tls,
								deadline,
								active,
								pre_handshake,
							},
						);
						if crate::runtime::Spawner::current().multi_thread() {
							self.handshakes.spawn(handshake);
						} else {
							// Simulated and single-thread listeners drive the handshake inline.
							self.accept.push(handshake);
						}
						continue;
					}
					Some(pending) = ws_accept => {
						// Upgrade and read the SETUP before handing the session over, so a slow
						// peer doesn't stall the accept loop (spawned like the others). A failed
						// `accept(2)` never reaches here, having been classified, counted, and
						// warned about by the listener itself.
						let local = self.websocket_local_addr();
						let deadline = setup.deadline();
						// Dropping the pending upgrade closes its socket.
						let Some(active) = setup.admission.enter() else {
							continue;
						};
						self.accept.push(crate::panic::isolate(async move {
							let (session, url, accepted) = within(deadline, pending).await?;
							let mut options = crate::websocket::Options::new(url, setup.server, active);
							options.link = Link { remote: Some(accepted.remote), local, alpn: Some(accepted.protocol), ..Default::default() };
							accept_websocket(session, options, deadline).await
						}.boxed()).boxed());
						continue;
					}
					Some(res) = self.accept.next() => Ok(res),
					Some(joined) = self.handshakes.join_next() => joined,
					// Nothing is configured that could accept: a dead listener returned above.
					// Process signals are the owner's; an accept loop that consumes a global
					// ctrl-C leaves no way to sequence shutdown around it (moq-relay drains
					// sessions first).
					else => return Err(Error::NoBackend("no listener to accept from")),
				};
				match result {
					Ok(Some(Ok(session))) => return Ok(session),
					Ok(Some(Err(err))) => tracing::debug!(%err, "failed to accept session"),
					// `isolate` logged and counted the panic. Only this handshake is lost.
					Ok(None) => {}
					// A lost accept task must not silently leave only the other listeners serving.
					Err(err) => {
						tracing::error!(%err, "an accept task died");
						self.shutdown().await;
						if err.is_panic() {
							std::panic::resume_unwind(err.into_panic());
						}
						return Err(Error::Stopped);
					}
				}
			}
		})
	}

	/// Live counters for the QUIC endpoint, or `None` on a stream-only server.
	pub fn quic_metrics(&self) -> Option<crate::quic::Metrics> {
		self.quic.as_ref().map(|server| server.quic.inner.slot.metrics.clone())
	}

	/// The address the QUIC listener bound to, useful when the config asked for
	/// port 0, or `None` on a stream-only server, which has no QUIC listener.
	pub fn local_addr(&self) -> Option<net::SocketAddr> {
		self.quic.as_ref().map(crate::quic::Server::local_addr)
	}

	/// Dial from this server's QUIC listening socket, or `None` on a stream-only server;
	/// see [`crate::quic::Dialer`].
	pub fn dialer(&self) -> Option<crate::quic::Dialer> {
		self.quic.as_ref().map(crate::quic::Server::dialer)
	}

	/// Closes the QUIC connections once this server has been handed away.
	pub(crate) fn quic_closer(&self) -> Option<crate::quic::Closer> {
		self.quic.as_ref().map(crate::quic::Server::closer)
	}

	/// The address the WebSocket listener from [`Config::websocket`] bound to, if one was set.
	pub fn websocket_local_addr(&self) -> Option<net::SocketAddr> {
		self.websocket.as_ref().and_then(|ws| ws.local_addr().ok())
	}

	/// The body of [`Listener::close`].
	async fn shutdown(&mut self) {
		self.accept.clear();
		self.handshakes.shutdown().await;
		self.streams.shutdown().await;

		if let Some(quic) = self.quic.take() {
			quic.shutdown().await;
		}
		let _ = self.websocket.take();
	}

	/// Close the QUIC connections without waiting for the socket, as a drop must.
	fn close(&mut self) {
		if let Some(quic) = self.quic.as_ref() {
			quic.close();
		}
	}
}

/// A [`Server`] that is listening: the only thing sessions can be accepted from.
///
/// Returned by [`Server::listen`], which consumes the `Server`, so the
/// configuration a session is served with is fixed before any listener runs.
pub struct Listener {
	server: Server,
}

impl Listener {
	/// Returns the next partially established session across all transports
	/// configured on the [`Server`].
	///
	/// This returns a [Request] instead of a session so the connection can be
	/// rejected early on an invalid path or missing auth. Call [Request::ok] or
	/// [Request::reject] to complete the handshake.
	///
	/// An error means nothing can arrive again: [`Error::Accept`] once a listener's
	/// endpoint stops, or [`Error::NoBackend`] when no listener is configured. Either
	/// closes every listener first, so a process never keeps serving with one
	/// transport silently gone. An accept-loop panic closes every listener before
	/// resuming the panic in this call. Everything is already bound, so a bind
	/// failure cannot arrive here. No process signal is watched: race this against
	/// your own ctrl-C future and drop the listener if you want one to stop the loop.
	///
	/// A connection that negotiated anything but MoQ is turned away.
	pub async fn accept(&mut self) -> crate::Result<Request> {
		loop {
			let peer = crate::runtime::scope(self.server.accept_next()).await?;
			if let Ok(request) = peer.moq() {
				return Ok(request);
			}
		}
	}

	/// Like [`Self::accept`], handing out links beside MoQ sessions.
	#[cfg(feature = "_kixel")]
	pub async fn accept_peer(&mut self) -> crate::Result<Peer> {
		crate::runtime::scope(self.server.accept_next()).await
	}

	/// Close every listener and connection, once each QUIC peer has been sent the
	/// close.
	///
	/// Returns once every bound socket is released, even if accepted sessions are
	/// still held, so the address can be bound again at once. A worker group
	/// member's socket stays in its group until the group is gone.
	pub async fn close(mut self) {
		crate::runtime::scope(self.server.shutdown()).await;
	}

	/// Stop accepting on the stream (`tcp`/`unix`) listeners and release their
	/// sockets, leaving QUIC and every accepted session alone.
	///
	/// For a process handing its listeners to a successor that holds the same
	/// sockets: what is queued on them is the successor's to accept. A handshake
	/// still in flight is dropped, and its client dials again. Later
	/// [`accept`](Self::accept) calls see no stream listener.
	pub async fn close_streams(&mut self) {
		crate::runtime::scope(self.server.streams.shutdown()).await;
	}

	/// The address the QUIC listener bound to, useful when the config asked for
	/// port 0, or `None` on a stream-only server, which has no QUIC listener.
	pub fn local_addr(&self) -> Option<net::SocketAddr> {
		self.server.local_addr()
	}

	/// See [`Server::dialer`].
	pub fn dialer(&self) -> Option<crate::quic::Dialer> {
		self.server.dialer()
	}

	/// The address the WebSocket listener from [`Config::websocket`] bound to, if one was set.
	pub fn websocket_local_addr(&self) -> Option<net::SocketAddr> {
		self.server.websocket_local_addr()
	}

	/// The address the TCP (qmux) listener bound to, if one was configured.
	pub fn tcp_local_addr(&self) -> Option<net::SocketAddr> {
		self.server.streams.tcp_local_addr
	}

	/// A live handle to the certificates this server is serving.
	///
	/// See [`Server::certificates`], which is also readable before listening.
	pub fn certificates(&self) -> crate::tls::Certificates {
		self.server.certificates()
	}

	/// Live counters for the QUIC endpoint, or `None` on a stream-only listener.
	pub fn quic_metrics(&self) -> Option<crate::quic::Metrics> {
		self.server.quic_metrics()
	}

	/// The accept-loop health of every listener that performs a real `accept(2)`.
	///
	/// See [`Server::accept_health`], which is also readable before listening.
	pub fn accept_health(&self) -> Vec<crate::accept::Health> {
		self.server.accept_health()
	}
}

impl Drop for Listener {
	fn drop(&mut self) {
		self.server.close();
	}
}

/// The MoQ server an accepted connection handshakes against.
#[derive(Clone)]
struct Setup {
	admission: kuic_sock::admission::Admission,
	server: moq_net::Server,
}

impl Setup {
	/// When a connection accepted now must finish accepting; see [`moq_net::Server::deadline`].
	fn deadline(&self) -> Option<kio::clock::Instant> {
		self.server.deadline(kio::clock::now())
	}
}

pub(crate) async fn accept_websocket(
	session: qmux::Session,
	options: crate::websocket::Options,
	deadline: Option<kio::clock::Instant>,
) -> crate::Result<Peer> {
	let authority = options.url.host_str().filter(|h| !h.is_empty()).map(str::to_owned);
	let incoming = Incoming {
		transport: Transport::WebSocket,
		url: Some(options.url),
		link: options.link,
		authority,
		identity: options.identity,
		certificate: None,
		deadline,
		active: options.active,
	};
	Peer::accept_qmux(&options.server, session, incoming).await
}

/// Finish a transport handshake by `deadline`, or fail with a timeout.
///
/// Nothing is established yet that could carry a close code, so an expired
/// handshake is dropped, which closes its connection.
pub(crate) async fn within<T, E>(
	deadline: Option<kio::clock::Instant>,
	handshake: impl Future<Output = Result<T, E>>,
) -> crate::Result<T>
where
	Error: From<E>,
{
	let Some(deadline) = deadline else {
		return Ok(handshake.await?);
	};
	match kio::clock::timeout_at(deadline, handshake).await {
		Ok(res) => Ok(res?),
		Err(_) => Err(moq_net::Error::Timeout.into()),
	}
}

/// The application protocols a listener offers.
#[derive(Clone, Default)]
struct Protocols {
	#[cfg(feature = "_kixel")]
	link: bool,
	moq: moq_net::Versions,
}

impl Protocols {
	/// In preference order, which the listener's decides where a transport lets it.
	fn alpns(&self) -> Vec<&'static str> {
		let mut alpns = Vec::new();
		#[cfg(feature = "_kixel")]
		if self.link {
			alpns.extend(crate::transport::LINKS);
		}
		alpns.extend(self.moq.alpns());
		alpns
	}

	/// What stream (`tcp://`/`unix://`) listeners offer.
	///
	/// A URL-less transport carries the request path in the moq-lite-05+ SETUP, so
	/// lite-05 is offered on top of the configured versions even when a custom set
	/// omits it. Older versions still work for clients that need no path.
	fn streams(&self) -> Self {
		let mut versions: Vec<moq_net::Version> = self.moq.iter().copied().collect();
		if let Ok(lite05) = "moq-lite-05".parse::<moq_net::Version>()
			&& !versions.contains(&lite05)
		{
			versions.push(lite05);
		}
		let mut streams = self.clone();
		streams.moq = versions.into();
		streams
	}
}

/// A configured stream listener (`--listen-tcp-bind` / `--listen-unix-bind`).
enum StreamBind {
	/// With its TLS when the listener serves `tls://`, and the socket to serve
	/// when the caller bound it.
	Tcp(net::SocketAddr, Option<TcpTls>, Option<std::net::TcpListener>),
	/// With the socket to serve when the caller bound it.
	#[cfg(unix)]
	Unix(PathBuf, Option<std::os::unix::net::UnixListener>),
}

/// The TLS a `--listen-tcp-tls` listener serves, reloading its certificate
/// while this lives.
#[derive(Clone)]
struct TcpTls {
	config: std::sync::Arc<rustls::ServerConfig>,
	serve: crate::tls::Serve,
}

impl TcpTls {
	// The same certificate resolver and client-certificate policy as the QUIC
	// listeners, so CA roots mean the same on `tls://`.
	fn new(protocols: &Protocols, serve: crate::tls::Serve) -> crate::Result<Self> {
		let alpn = protocols
			.streams()
			.alpns()
			.into_iter()
			.flat_map(|alpn| {
				crate::tcp::TLS_WIRE_VERSIONS
					.iter()
					.map(move |version| format!("{}{alpn}", version.prefix()).into_bytes())
			})
			.collect();
		Ok(Self {
			config: serve.config(alpn)?,
			serve,
		})
	}
}

/// A bound stream listener, before its accept loop is spawned.
enum BoundListener {
	// Boxed, as each carries a whole session config and the two differ by a TLS one.
	Tcp(Box<crate::tcp::Listener>),
	#[cfg(unix)]
	Unix(Box<crate::unix::Listener>),
}

impl StreamBind {
	/// The name this listener reports its accept health under.
	fn name(&self) -> &'static str {
		match self {
			Self::Tcp(..) => "tcp",
			#[cfg(unix)]
			Self::Unix(..) => "unix",
		}
	}
}

/// The stream (`tcp`/`unix`) listeners owned by a [`Server`].
///
/// Bound by [`Server::bind`] (they bind asynchronously). [`Server::listen`] then starts
/// each accept loop; a bind-only listener starts them on the first
/// [`Listener::accept`] instead. Each loop feeds completed [`Request`]s back over
/// a channel. The tasks own their listeners and in-flight handshakes, and are
/// stopped when the [`Listener`] closes or drops, so no socket lingers.
struct StreamListeners {
	phase: StreamPhase,
	/// One per configured listener, in the same order, and created up front rather than
	/// with the listener: an owner registering these with a metrics endpoint does so
	/// at startup, long before the first `accept` binds anything.
	health: Vec<crate::accept::Health>,
	protocols: Protocols,
	/// The `[quic]` section each accepted session starts with.
	quic: crate::quic::Resolved,
	#[cfg(unix)]
	unix_allow: Option<crate::unix::Allow>,
	/// The address the TCP listener bound, once [`Self::bind`] has run.
	tcp_local_addr: Option<net::SocketAddr>,
}

/// Where the [`StreamListeners`] are in their lifecycle.
enum StreamPhase {
	/// Configured, waiting for [`StreamListeners::bind`].
	Unbound(Vec<StreamBind>),
	/// Bound sockets whose accept loops wait for [`StreamListeners::serve`].
	Bound(Vec<BoundListener>),
	/// Accept loops feeding completed requests back over `rx`. Never empty.
	Serving {
		rx: tokio::sync::mpsc::Receiver<Peer>,
		tasks: Vec<AcceptLoop>,
	},
	/// Nothing to accept: nothing was configured, a loop died, or the listeners shut
	/// down. Holds whichever loops are left to abort.
	Stopped(Vec<AcceptLoop>),
}

type AcceptLoop = tokio::task::JoinHandle<std::convert::Infallible>;

impl StreamListeners {
	fn new(
		binds: Vec<StreamBind>,
		protocols: Protocols,
		quic: crate::quic::Resolved,
		#[cfg(unix)] unix_allow: Option<crate::unix::Allow>,
	) -> Self {
		let health = binds
			.iter()
			.map(|bind| crate::accept::Health::new(bind.name()))
			.collect();
		Self {
			phase: StreamPhase::Unbound(binds),
			health,
			protocols,
			quic,
			#[cfg(unix)]
			unix_allow,
			tcp_local_addr: None,
		}
	}

	/// Bind every configured listener without accepting.
	///
	/// Everything binds before [`Self::serve`] starts a loop, so a failure
	/// part-way drops the listeners already opened and frees their sockets there
	/// and then, rather than leaving accept loops to be aborted later.
	async fn bind(&mut self) -> crate::Result<()> {
		let StreamPhase::Unbound(binds) = &mut self.phase else {
			return Ok(());
		};
		let binds = std::mem::take(binds);

		let mut pending = Vec::with_capacity(binds.len());
		for (bind, health) in binds.into_iter().zip(self.health.iter().cloned()) {
			let alpns = self.protocols.alpns();
			match bind {
				StreamBind::Tcp(addr, tls, prebound) => {
					if tls.is_none() && !addr.ip().is_loopback() {
						tracing::warn!(%addr, "tcp listener bound to a non-loopback address; qmux is UNENCRYPTED, ensure the network is trusted");
					}
					let listener = match prebound {
						Some(listener) => crate::tcp::Listener::from_std(listener)?,
						None => crate::tcp::Listener::bind(addr).await?,
					};
					let mut listener = listener
						.with_protocols(alpns)
						.with_quic(&self.quic)
						.with_accept_health(health);
					let encrypted = tls.is_some();
					if let Some(tls) = tls {
						listener = listener.with_tls(tls.serve, tls.config);
					}
					let local = listener.local_addr()?;
					tracing::info!(addr = %local, tls = encrypted, "listening (tcp)");
					self.tcp_local_addr = Some(local);
					pending.push(BoundListener::Tcp(Box::new(listener)));
				}
				#[cfg(unix)]
				StreamBind::Unix(path, prebound) => {
					let listener = match prebound {
						// Whoever bound it decides who may connect, and may be another user.
						Some(listener) => crate::unix::Listener::from_std(listener, &path)?,
						None => {
							let listener = crate::unix::Listener::bind(&path).await?;
							// Loose socket perms let workers run as a different user. The parent
							// directory or uid/gid/pid allowlist is the access gate.
							listener.set_mode(0o666)?;
							listener
						}
					};
					let listener = listener
						.with_protocols(alpns)
						.with_quic(&self.quic)
						.with_accept_health(health);
					tracing::info!(path = %path.display(), allow = ?self.unix_allow, "listening (unix)");
					pending.push(BoundListener::Unix(Box::new(listener)));
				}
			}
		}
		self.phase = StreamPhase::Bound(pending);
		Ok(())
	}

	/// Spawn an accept loop for every listener [`Self::bind`] opened.
	///
	/// No-op when nothing is waiting: either nothing was configured, or the loops
	/// are already running. `server` is the configuration each accepted session
	/// handshakes against, fixed by the time this runs.
	fn serve(&mut self, server: &moq_net::Server, admission: &kuic_sock::admission::Admission) {
		let StreamPhase::Bound(pending) = &mut self.phase else {
			return;
		};
		let pending = std::mem::take(pending);
		if pending.is_empty() {
			self.phase = StreamPhase::Stopped(Vec::new());
			return;
		}

		let setup = Setup {
			admission: admission.clone(),
			server: server.clone(),
		};
		let (tx, rx) = tokio::sync::mpsc::channel(16);
		let tasks = pending
			.into_iter()
			.map(|listener| match listener {
				BoundListener::Tcp(listener) => spawn_tcp_loop(*listener, setup.clone(), tx.clone()),
				#[cfg(unix)]
				BoundListener::Unix(listener) => spawn_unix_loop(*listener, setup.clone(), self.unix_allow.clone(), tx.clone()),
			})
			.collect();
		self.phase = StreamPhase::Serving { rx, tasks };
	}

	/// Yield the next stream [`Request`], or `None` if no listener is running:
	/// either none was configured, or every accept loop has ended. An accept loop
	/// only ends early by panicking, which yields its error.
	async fn recv(&mut self) -> Option<Result<Peer, tokio::task::JoinError>> {
		let StreamPhase::Serving { rx, tasks } = &mut self.phase else {
			return None;
		};
		let died = futures_util::future::select_all(tasks.iter_mut());
		// The channel closes only once every loop is gone, which can be seen before
		// the dead loop's handle resolves, so wait for that handle to say why.
		let (res, index, _) = tokio::select! {
			Some(request) = rx.recv() => return Some(Ok(request)),
			died = died => died,
		};
		// Stop for good, so a later call never polls the finished handle; `shutdown`
		// still aborts the loops left.
		let mut tasks = std::mem::take(tasks);
		tasks.swap_remove(index);
		self.phase = StreamPhase::Stopped(tasks);
		match res {
			Ok(never) => match never {},
			Err(err) => Some(Err(err)),
		}
	}

	/// Stop every accept loop and wait until its listener has released the socket.
	async fn shutdown(&mut self) {
		// Drop sockets that were bound but never accepted, so the address frees
		// even when `run` never started the loops.
		let tasks = match &mut self.phase {
			StreamPhase::Serving { tasks, .. } | StreamPhase::Stopped(tasks) => std::mem::take(tasks),
			StreamPhase::Unbound(_) | StreamPhase::Bound(_) => Vec::new(),
		};
		// A final close can cancel close_streams mid-join. Keep every outstanding
		// handle on the listener so that close can finish joining them.
		self.phase = StreamPhase::Stopped(tasks);
		let StreamPhase::Stopped(tasks) = &mut self.phase else {
			unreachable!()
		};
		for task in tasks.iter() {
			task.abort();
		}
		while let Some(task) = tasks.last_mut() {
			let _ = task.await;
			tasks.pop();
		}
	}
}

impl Drop for StreamListeners {
	fn drop(&mut self) {
		// Stop the accept loops so their listeners (and bound sockets) are freed.
		if let StreamPhase::Serving { tasks, .. } | StreamPhase::Stopped(tasks) = &self.phase {
			for task in tasks {
				task.abort();
			}
		}
	}
}

fn spawn_tcp_loop(
	listener: crate::tcp::Listener,
	setup: Setup,
	tx: tokio::sync::mpsc::Sender<Peer>,
) -> tokio::task::JoinHandle<std::convert::Infallible> {
	let local = listener.local_addr().ok();
	let tls = listener.serve.clone();
	crate::runtime::spawn(async move {
		// Owned by the loop so stopping it (listener close or drop) also aborts
		// every in-flight handshake, releasing its socket.
		let mut handshakes = tokio::task::JoinSet::new();
		loop {
			let pending = tokio::select! {
				pending = listener.accept_pending() => pending,
				Some(_) = handshakes.join_next() => continue,
			};
			// Closed for drain: dropping the pending handshake closes its socket.
			let Some(active) = setup.admission.enter() else {
				continue;
			};
			let deadline = setup.deadline();
			let setup = setup.clone();
			let tx = tx.clone();
			let tls = tls.clone();
			handshakes.spawn(crate::runtime::boxed(crate::panic::isolate(async move {
				match within(deadline, pending).await {
					Ok((session, remote)) => {
						let incoming = Incoming::tcp(&session, tls.as_ref(), Some(remote), local, deadline, active);
						stream_request(session, &setup, tx, incoming).await;
					}
					// Per-connection: a failed `accept(2)` is the listener's own to
					// classify and pace, and never surfaces here.
					Err(err) => tracing::warn!(%err, "tcp qmux handshake failed"),
				}
			})));
		}
	})
}

#[cfg(unix)]
fn spawn_unix_loop(
	listener: crate::unix::Listener,
	setup: Setup,
	allow: Option<crate::unix::Allow>,
	tx: tokio::sync::mpsc::Sender<Peer>,
) -> tokio::task::JoinHandle<std::convert::Infallible> {
	crate::runtime::spawn(async move {
		// Owned by the loop, as in `spawn_tcp_loop`.
		let mut handshakes = tokio::task::JoinSet::new();
		loop {
			let pending = tokio::select! {
				pending = listener.accept_pending(allow.as_ref()) => pending,
				Some(_) = handshakes.join_next() => continue,
			};
			// Closed for drain: dropping the pending handshake closes its socket.
			let Some(active) = setup.admission.enter() else {
				continue;
			};
			let deadline = setup.deadline();
			let setup = setup.clone();
			let tx = tx.clone();
			handshakes.spawn(crate::runtime::boxed(crate::panic::isolate(async move {
				match within(deadline, pending).await {
					Ok((session, _cred)) => {
						stream_request(session, &setup, tx, Incoming::new(Transport::Unix, deadline, active)).await;
					}
					// Per-connection, as in `spawn_tcp_loop`.
					Err(err) => tracing::warn!(%err, "unix qmux handshake failed"),
				}
			})));
		}
	})
}

/// What a transport learned while accepting a connection, before moq-net reads its SETUP:
/// everything a [`Request`] reports besides the handshake itself.
pub(crate) struct Incoming {
	pub transport: Transport,
	/// The request URL, on the transports that carry one (WebTransport, WebSocket).
	/// `None` for bindings whose path rides SETUP.
	pub url: Option<Url>,
	/// The link facts the transport could see.
	pub link: Link,
	/// The authority the client dialed, when it offered one: the TLS SNI on raw QUIC and
	/// `tls://`, the CONNECT authority on WebTransport. `None` on the plaintext stream
	/// bindings.
	pub authority: Option<String>,
	/// The peer's mTLS identity, captured at the transport handshake (before
	/// the MoQ SETUP), when the backend supports it.
	pub identity: Option<crate::tls::PeerIdentity>,
	/// The certificate this side served, where the TLS policy says which.
	#[cfg_attr(not(feature = "_kixel"), expect(dead_code, reason = "only a link reports it"))]
	pub certificate: Option<rustls::pki_types::CertificateDer<'static>>,
	/// When the whole accept must finish; see [`moq_net::Server::deadline`].
	pub deadline: Option<kio::clock::Instant>,
	pub active: kuic_sock::admission::Admitted,
}

impl Incoming {
	/// A connection with no facts beyond its transport, as a Unix socket accepts.
	#[cfg(any(unix, test))]
	pub(crate) fn new(
		transport: Transport,
		deadline: Option<kio::clock::Instant>,
		active: kuic_sock::admission::Admitted,
	) -> Self {
		Self {
			transport,
			url: None,
			link: Link::default(),
			authority: None,
			identity: None,
			certificate: None,
			deadline,
			active,
		}
	}
}

/// The connection [`Request::ok`] applies [`Request::with_quic_limits`] to.
pub(crate) enum Under {
	/// A transport moq-tokio cannot widen beyond what moq-net's `set_limits` reaches.
	#[cfg(test)]
	Opaque,
	/// A raw QUIC or WebTransport connection.
	Quic(crate::quic::driver::connection::Connection),
	/// A qmux session: WebSocket, `tcp://`, `tls://`, or `unix://`.
	Qmux(qmux::Session),
}

impl Under {
	pub(crate) fn quic_limits(&self) -> Option<QuicLimits> {
		match self {
			Self::Quic(quic) => Some(QuicLimits(quic.clone())),
			_ => None,
		}
	}

	pub(crate) fn remote_addr_handle(&self) -> Option<RemoteAddr> {
		match self {
			Self::Quic(quic) => Some(quic.remote_addr_handle()),
			_ => None,
		}
	}

	pub(crate) fn qmux_pacer(&self) -> Option<QmuxPacer> {
		match self {
			Self::Qmux(session) => session.pacer().map(|pacer| QmuxPacer {
				receive: pacer.receive,
				send: pacer.send,
			}),
			_ => None,
		}
	}

	/// Apply limits that were validated as they were set.
	pub(crate) fn set_limits(&self, limits: kuic::Limits) -> crate::Result<()> {
		match self {
			#[cfg(test)]
			Self::Opaque => {}
			Self::Quic(quic) => quic.set_limits(limits).expect("limits validated as they were set"),
			Self::Qmux(qmux) => qmux
				.set_limits(limits)
				.map_err(|err| Error::QmuxLimits(crate::error::message(err)))?,
		}
		Ok(())
	}
}

impl Incoming {
	/// A TCP session's facts. On `tls://` these are the ALPN, SNI, and client
	/// certificate the verifier of `tls` already accepted.
	pub(crate) fn tcp(
		session: &qmux::Session,
		tls: Option<&crate::tls::Serve>,
		remote: Option<std::net::SocketAddr>,
		local: Option<std::net::SocketAddr>,
		deadline: Option<kio::clock::Instant>,
		active: kuic_sock::admission::Admitted,
	) -> Self {
		// QMux splits the rustls ALPN at the version prefix. Plain TCP negotiates
		// its application protocol in-band and has no ALPN.
		let alpn = tls.and_then(|_| {
			session
				.protocol()
				.map(|protocol| format!("{}{protocol}", session.version().prefix()))
		});
		let server_name = session.server_name().map(str::to_owned);
		let identity = tls
			.zip(session.peer_certificates())
			.map(|(tls, chain)| tls.peer(chain.to_vec()));
		let certificate = tls.and_then(|tls| tls.certificate(session.server_name()));
		Self {
			transport: if tls.is_some() { Transport::Tls } else { Transport::Tcp },
			url: None,
			link: Link {
				remote,
				local,
				server_name: server_name.clone(),
				alpn,
			},
			// Like raw QUIC, the SNI is the only authority a `tls://` client offers.
			authority: server_name,
			identity,
			certificate,
			deadline,
			active,
		}
	}
}

/// Read SETUP in the connection task and forward the resulting request.
async fn stream_request(
	session: qmux::Session,
	setup: &Setup,
	tx: tokio::sync::mpsc::Sender<Peer>,
	incoming: Incoming,
) {
	match Peer::accept_qmux(&setup.server, session, incoming).await {
		Ok(request) => {
			let _ = tx.send(request).await;
		}
		Err(err) => tracing::debug!(%err, "stream SETUP handshake failed"),
	}
}

/// The transport-level facts a backend captures while accepting a connection, before the
/// MoQ SETUP. Grouped so the shared accept loop builds a [`Request`] from named fields
/// rather than a wide tuple.
pub(crate) struct Accepted<S> {
	pub session: S,
	pub url: Option<Url>,
	pub identity: Option<crate::tls::PeerIdentity>,
	/// The certificate the client was served, where the TLS policy says which.
	pub certificate: Option<rustls::pki_types::CertificateDer<'static>>,
	pub authority: Option<String>,
	pub link: Link,
}

/// What the transport knows about an accepted session's link, reported to whoever
/// authorizes it. Every field is optional: a Unix socket has no IP addresses, and
/// plaintext `tcp://` negotiates no ALPN.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Link {
	/// The peer's address at accept time. See [`Request::remote_addr_handle`] for QUIC migration.
	pub remote: Option<net::SocketAddr>,
	/// The address the session arrived on.
	pub local: Option<net::SocketAddr>,
	/// The SNI the client presented, when the transport carried TLS.
	pub server_name: Option<String>,
	/// The negotiated application protocol: the TLS ALPN on raw QUIC and `tls://`, the chosen
	/// sub-protocol on WebTransport and WebSocket.
	pub alpn: Option<String>,
}

/// Changes one accepted QUIC connection's limits while its session runs, from
/// [`Request::quic_limits`]. Cloning shares the connection.
#[derive(Clone)]
pub struct QuicLimits(crate::quic::driver::connection::Connection);

impl QuicLimits {
	/// Update the connection's limits, as [`Request::with_quic_limits`] does before SETUP.
	///
	/// A `None` field keeps its current limit; lift a rate cap with `kuic::Rate::Unlimited`.
	pub fn set(&self, limits: kuic::Limits) -> Result<(), kuic::LimitsError> {
		self.0.set_limits(limits)
	}
}

impl std::fmt::Debug for QuicLimits {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("QuicLimits").finish_non_exhaustive()
	}
}

/// Live rate limits on the QMux byte stream underlying a request.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct QmuxPacer {
	/// Limit on incoming bytes, including framing.
	pub receive: moq_net::bandwidth::Limit,
	/// Limit on outgoing bytes, including framing.
	pub send: moq_net::bandwidth::Limit,
}

/// An incoming MoQ session that can be accepted or rejected.
///
/// The transport connection and the MoQ SETUP are already complete, so [`path`](Self::path),
/// [`role`](Self::role), [`url`](Self::url), and [`peer_identity`](Self::peer_identity) are
/// all populated consistently regardless of transport. [Self::with_publisher] and
/// [Self::with_subscriber] configure what is published and subscribed to on the session;
/// otherwise the Server's configuration is used by default. Call [Self::ok] to start the
/// session, or [Self::reject] to reject it (which closes the just-established session).
pub struct Request {
	/// What the transport learned while accepting the connection.
	incoming: Incoming,
	/// The paused moq-net handshake; the same type whatever the transport.
	handshake: Box<moq_net::server::Handshake>,
	/// The connection [`Request::ok`] widens to [`Request::with_quic_limits`].
	under: Under,
	/// What [`Request::ok`] applies to the connection before answering SETUP.
	quic_limits: kuic::Limits,
	/// The congestion control [`Request::ok`] switches a QUIC connection to, if any.
	congestion: Option<crate::quic::CongestionControl>,
}

impl Request {
	/// Read SETUP on `session` by the accept deadline.
	pub(crate) async fn accept<S: moq_net::transport::poll::Boxable>(
		server: &moq_net::Server,
		session: S,
		under: Under,
		incoming: Incoming,
	) -> crate::Result<Self> {
		let handshake = server
			.handshake(moq_net::clock::Instant::now(), session)
			.with_deadline(incoming.deadline)
			.await?;
		Ok(Self {
			incoming,
			handshake: Box::new(handshake),
			under,
			quic_limits: Default::default(),
			congestion: None,
		})
	}

	/// Reject the session. The transport is already accepted, so this closes the
	/// just-established MoQ session with `code` rather than answering the transport handshake.
	pub fn reject(self, code: moq_net::SessionError) {
		self.handshake.close(code.into());
	}

	/// Publish the given origin to the session.
	pub fn with_publisher(mut self, publish: impl moq_net::Consume<moq_net::origin::Consumer>) -> Self {
		*self.handshake = (*self.handshake).with_publisher(publish);
		self
	}

	/// Subscribe to the given origin from the session.
	pub fn with_subscriber(mut self, subscribe: moq_net::origin::Producer) -> Self {
		*self.handshake = (*self.handshake).with_subscriber(subscribe);
		self
	}

	/// Publish nothing to the session, clearing any origin the server config set; see
	/// [`moq_net::server::Handshake::without_publisher`].
	pub fn without_publisher(mut self) -> Self {
		*self.handshake = (*self.handshake).without_publisher();
		self
	}

	/// Subscribe to nothing from the session, clearing any origin the server config set; see
	/// [`moq_net::server::Handshake::without_subscriber`].
	pub fn without_subscriber(mut self) -> Self {
		*self.handshake = (*self.handshake).without_subscriber();
		self
	}

	/// Assign the Node ID this peer's routes are attributed to; see
	/// [`moq_net::server::Handshake::with_peer_node`]. Derive it from the authorized
	/// [fingerprint](crate::tls::PeerIdentity::fingerprint) of [`Self::peer_identity`].
	pub fn with_peer_node(mut self, node: moq_net::NodeId) -> Self {
		*self.handshake = (*self.handshake).with_peer_node(node);
		self
	}

	/// Attach a per-connection [`moq_net::stats::Session`] context to this session.
	pub fn with_stats(mut self, stats: moq_net::stats::Session) -> Self {
		*self.handshake = (*self.handshake).with_stats(stats);
		self
	}

	/// Set request caps after authorizing the peer and before answering SETUP.
	pub fn with_limits(mut self, limits: moq_net::session::Limits) -> Self {
		*self.handshake = (*self.handshake).with_limits(limits);
		self
	}

	/// Share `allocator`'s reservations with the session; see
	/// [`moq_net::server::Handshake::with_allocator`].
	pub fn with_allocator(mut self, allocator: moq_net::bandwidth::Allocator) -> Self {
		*self.handshake = (*self.handshake).with_allocator(allocator);
		self
	}

	/// A handle that changes this connection's QUIC limits while the session runs, such as
	/// bitrate caps that change after acceptance. `None` on a transport kuic does not
	/// drive (qmux streams).
	pub fn quic_limits(&self) -> Option<QuicLimits> {
		self.under.quic_limits()
	}

	/// A read-only handle to the peer's current UDP address, following migration.
	/// Take it before [`Self::ok`] consumes the request. Returns `None` for stream transports.
	pub fn remote_addr_handle(&self) -> Option<RemoteAddr> {
		self.under.remote_addr_handle()
	}

	/// A handle for live receive and send bitrate caps on QMux sessions.
	pub fn qmux_pacer(&self) -> Option<QmuxPacer> {
		self.under.qmux_pacer()
	}

	/// Set the QUIC limits [`Self::ok`] applies before answering SETUP, replacing any set
	/// before.
	///
	/// Until then a QUIC connection holds only [`moq_net::transport::SETUP_RECEIVE_WINDOW`].
	/// `ok` applies the other limits first, then has moq-net open `receive_window`, or
	/// `[quic] receive_window` when it is unset, so a `receive_rate` set here paces the opened
	/// window. A qmux session starts at the `[quic]` windows and takes the windows and stream
	/// count set here; use [Self::qmux_pacer] for its rates.
	pub fn with_quic_limits(mut self, limits: kuic::Limits) -> Result<Self, kuic::LimitsError> {
		limits.validate()?;
		self.quic_limits = limits;
		Ok(self)
	}

	/// Run this connection's congestion control with `congestion` in place of the listener's
	/// `[quic] congestion_control`, from when [`Self::ok`] accepts it, replacing any set before.
	///
	/// The connection ran the listener's controller through its handshake, so the new one starts
	/// from the RTT and MTU measured there and hears nothing of the packets sent before it. The
	/// session sees the new controller from its first message: whether it can probe for
	/// bandwidth decides the probe level its SETUP reply advertises. Paths the connection opens
	/// or migrates to later build from `congestion` too. Does nothing on a transport without
	/// congestion control of its own (qmux streams: WebSocket, `tcp://`, `tls://`, `unix://`).
	pub fn with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self {
		self.congestion = Some(congestion);
		self
	}

	/// Resolve once the accept deadline passes, having refused the session with the timeout
	/// code; never, without a deadline. See [`moq_net::server::Handshake::poll_expired`].
	///
	/// Race admission against it, so the same `listen.timeout` that bounds the transport and
	/// SETUP bounds the caller's decision too: a peer cannot hold a connection open behind a
	/// decision that never comes. Once it resolves, [`ok`](Self::ok) fails with the timeout.
	#[kio::wrapper]
	pub fn poll_expired(&mut self, waiter: &kio::Waiter) -> std::task::Poll<()> {
		// The deadline's timer may start here, which needs a tokio runtime even when an
		// embedder polls from outside one.
		let _runtime = crate::runtime::enter();
		self.handshake.poll_expired(waiter)
	}

	/// The receive window of the qmux session under this request.
	#[cfg(test)]
	pub(crate) fn qmux_window(&self) -> moq_net::transport::ReceiveWindow {
		let Under::Qmux(qmux) = &self.under else {
			panic!("a qmux session");
		};
		moq_net::transport::poll::Session::receive_window(qmux).expect("qmux reports its window")
	}

	/// Accept the session, driving it until it closes.
	///
	/// A driver panic is reported through [`Session::closed`].
	///
	/// Bounded by the accept deadline: answering SETUP can wait on a peer that withholds
	/// flow-control credit, which keep-alives would otherwise hold open.
	pub async fn ok(self) -> crate::Result<Session> {
		// The caller's limits go first; moq-net opens the receive window after them.
		let mut limits = self.quic_limits;
		let window = limits.receive_window.take();
		if let Err(err) = self.under.set_limits(limits) {
			self.handshake.close(moq_net::SessionError::Internal.into());
			return Err(err);
		}
		// Before SETUP, so moq-net reads the new controller's probing.
		if let (Under::Quic(quic), Some(congestion)) = (&self.under, self.congestion.clone()) {
			quic.set_congestion(congestion.into());
		}
		let Request {
			handshake, incoming, ..
		} = self;
		let active = incoming.active;
		let mut handshake = *handshake;
		if let Some(window) = window {
			handshake = handshake.with_receive_window(window);
		}
		let (session, driver) = crate::runtime::scope(handshake.ok()).await?;
		use tracing::Instrument;
		crate::runtime::Spawner::current().spawn(
			async move {
				crate::panic::isolate(async move {
					let _active = active;
					moq_net::clock::run(driver).await;
					Ok(())
				})
				.await
				.unwrap_or(Err(Error::Panic))
			}
			.instrument(tracing::Span::current()),
		);
		Ok(session)
	}

	/// Returns the network transport carrying this session.
	pub fn transport(&self) -> Transport {
		self.incoming.transport
	}

	/// Returns the request URL for WebTransport/WebSocket.
	///
	/// `None` for bindings without a request URI; use [`Self::path`] for their in-band path.
	pub fn url(&self) -> Option<&Url> {
		self.incoming.url.as_ref()
	}

	/// The host authority the client dialed, or `None` when the client offered none or the
	/// transport carries no host (plaintext stream bindings). On raw QUIC and
	/// `tls://` it is the TLS SNI.
	///
	/// Reported as offered: rustls sends no SNI for an IP-literal dial (RFC 6066),
	/// so the QUIC and `tls://` listeners report `None`.
	///
	/// Not the moq-net IETF SETUP `Authority` parameter. Client-asserted and not authenticated,
	/// so authorize on the token or [`Self::peer_identity`] rather than on this value.
	pub fn authority(&self) -> Option<&str> {
		self.incoming.authority.as_deref()
	}

	/// The request path the client advertised, uniform across transports.
	///
	/// Taken from the request [`url`](Self::url) for WebTransport/WebSocket, or SETUP
	/// for bindings without a request URI.
	/// The missing or root path is returned as an empty string.
	pub fn path(&self) -> &str {
		let path = if let Some(url) = &self.incoming.url {
			url.path()
		} else {
			let setup = self.handshake.path();
			setup.split_once('?').map_or(setup, |(path, _)| path)
		};
		if path == "/" { "" } else { path }
	}

	/// The encoded request query without the leading `?`, if one was advertised.
	///
	/// Query values can contain credentials. Avoid logging this value.
	pub fn query(&self) -> Option<&str> {
		if let Some(url) = &self.incoming.url {
			url.query()
		} else {
			self.handshake.path().split_once('?').map(|(_, query)| query)
		}
	}

	/// The addresses, SNI, and negotiated protocol the transport could see.
	pub fn link(&self) -> &Link {
		&self.incoming.link
	}

	/// The peer's socket address, when the transport has one.
	#[deprecated(note = "use `link().remote`")]
	pub fn remote_addr(&self) -> Option<net::SocketAddr> {
		self.link().remote
	}

	/// The address the session arrived on, when the transport has one.
	#[deprecated(note = "use `link().local`")]
	pub fn local_addr(&self) -> Option<net::SocketAddr> {
		self.link().local
	}

	/// The SNI the client presented, when the transport carried TLS.
	#[deprecated(note = "use `link().server_name`")]
	pub fn server_name(&self) -> Option<&str> {
		self.link().server_name.as_deref()
	}

	/// The negotiated application protocol.
	#[deprecated(note = "use `link().alpn`")]
	pub fn alpn(&self) -> Option<&str> {
		self.link().alpn.as_deref()
	}

	/// The single direction the client advertised in its SETUP, or `None` for a
	/// bidirectional session (it omitted the role, or the version carries none).
	/// Available on every transport. Use it to reject a token that lacks the scope for
	/// the client's intended direction.
	pub fn role(&self) -> Option<moq_net::setup::Role> {
		self.handshake.role()
	}

	/// The session's auth handle, the same one the accepted session's `auth` returns.
	pub fn auth(&self) -> moq_net::auth::Handle {
		self.handshake.auth()
	}

	/// Answer the peer's tokens yourself; see [`moq_net::server::Handshake::requests`].
	pub fn requests(&mut self) -> moq_net::auth::Requests {
		self.handshake.requests()
	}

	/// Returns the Node ID the peer declared for itself; see
	/// [`moq_net::server::Handshake::declared_node`].
	///
	/// A peer declares this when it attaches a publish or subscribe origin:
	/// its Hop ID, or from moq-lite-07 its Node ID.
	/// Older versions and peers without one return `None`. It is not the id the session
	/// assigns the peer ([`moq_net::Session::peer_node`]).
	///
	/// Self-declared, so treat it as a correlation hint rather than an
	/// authenticated identity: authorize on the token or client certificate.
	pub fn declared_node(&self) -> Option<moq_net::NodeId> {
		self.handshake.declared_node()
	}

	/// The implementation the client advertised in its SETUP, such as
	/// `moq-net-rs/0.3.10`, or `None` when it advertised none.
	///
	/// Peer-controlled: use it for logs and rollout counts, never to authorize.
	pub fn peer_implementation(&self) -> Option<&str> {
		self.handshake.peer_implementation()
	}

	/// The connection credential the client presented in its SETUP, unverified:
	/// moq-transport's `AUTHORIZATION TOKEN` option, or moq-lite-07's Token parameter.
	/// Older moq-lite versions carry none, so they return `None`.
	///
	/// Like [`query`](Self::query), it can hold a credential. Avoid logging it.
	pub fn token(&self) -> Option<&moq_net::setup::Token> {
		self.handshake.token()
	}

	/// The client certificate chain presented during the QUIC or `tls://` handshake, if any.
	///
	/// With [`crate::tls::ClientAuth::Roots`], TLS validates the chain against the configured CAs.
	/// With [`crate::tls::ClientAuth::Any`], only possession of the leaf key is proven.
	/// Check the fingerprint before granting access. Anyone can claim a name or issuer.
	pub fn peer_identity(&self) -> Option<crate::tls::PeerIdentity> {
		self.incoming.identity.clone()
	}
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;

	/// A dead loop's channel closes before its handle resolves; that close must not
	/// read as a clean stop, or `accept` would disable the stream arm and hang.
	#[tokio::test]
	async fn a_closed_channel_still_reports_the_dead_loop() {
		let mut streams = StreamListeners::new(
			Vec::new(),
			Default::default(),
			Default::default(),
			#[cfg(unix)]
			None,
		);
		let (tx, rx) = tokio::sync::mpsc::channel(1);
		drop(tx);
		// Not polled until `recv` yields on this single-threaded runtime.
		let tasks = vec![tokio::spawn(crate::runtime::boxed(async { panic!("injected") }))];
		streams.phase = StreamPhase::Serving { rx, tasks };

		let died = streams.recv().await;
		assert!(matches!(died, Some(Err(err)) if err.is_panic()));
	}

	/// A shared identity on a plaintext-only server would be dropped silently.
	#[tokio::test]
	async fn a_shared_identity_defaults_tcp_to_tls() {
		let tls = crate::tls::serve();
		let mut config = Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.tls = Some(tls);
		let server = config.init().expect("a configured identity enables TCP TLS");
		assert!(server.tls_acceptor().is_some());
	}

	/// A shared client-certificate policy still needs a TLS listener when TCP opts out.
	#[test]
	fn a_plain_tcp_listener_cannot_drop_shared_client_auth() {
		let mut listen = crate::tls::Listen::try_from(crate::tls::generated()).unwrap();
		listen.client_auth = crate::tls::ClientAuth::Any { require: true };
		let tls = listen.load().unwrap();
		let mut config = Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tcp.tls = Some(false);
		config.tls = Some(tls);
		assert!(matches!(config.init(), Err(Error::MtlsUnsupported)));
	}

	/// The windows `[quic]` configures, smaller than its defaults.
	fn small_quic() -> crate::quic::Config {
		crate::quic::Config {
			receive_window: Some(moq_net::transport::MIN_RECEIVE_WINDOW * 2),
			stream_receive_window: Some(256 * 1024),
			..Default::default()
		}
	}

	/// A `tcp://` session starts at the server's `[quic]` windows rather than the defaults,
	/// before anything admits it.
	#[tokio::test]
	async fn an_accepted_qmux_session_starts_at_the_configured_windows() {
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut listener = listen
			.init(small_quic())
			.expect("server init")
			.listen()
			.await
			.expect("listen");
		let addr = listener.tcp_local_addr().expect("tcp listener bound");

		let client = crate::connect::Config::default()
			.init(Default::default())
			.expect("client init");
		let url: Url = format!("tcp://{addr}/").parse().unwrap();
		let _connection = client.connect(url);
		let request = kio::clock::timeout(TIMEOUT, listener.accept())
			.await
			.expect("accept timeout")
			.expect("accept");

		assert_eq!(request.link().alpn, None);
		let window = request.qmux_window();
		assert_eq!(
			window.connection,
			std::num::NonZeroU64::new(moq_net::transport::MIN_RECEIVE_WINDOW * 2)
		);
		assert_eq!(window.stream, 256 * 1024);
	}

	/// A UDP socket the caller holds is served in place of the default bind, by the
	/// generator built for a lone endpoint, and refused where no QUIC listener takes it.
	#[tokio::test]
	async fn a_held_udp_socket_is_served() {
		kio::clock::host_time(); // real sockets
		crate::crypto::install_default();
		let socket = net::UdpSocket::bind("127.0.0.1:0").unwrap();
		let addr = socket.local_addr().unwrap();
		let held = || {
			let mut config = Config::default();
			config.listen.tls.generate = vec!["localhost".into()];
			config.udp = Some(socket.try_clone().unwrap());
			config
		};

		let mut config = held();
		config.listen.cids = Some(crate::quic::Cids::new(|worker, shard| {
			assert_eq!((worker, shard), (0, None));
			std::sync::Arc::new(crate::quic::RandomConnectionIdGenerator::default())
		}));
		let mut listener = config.init().expect("server init").listen().await.expect("listen");
		assert_eq!(listener.local_addr(), Some(addr), "served the held socket");
		let mut connect = crate::connect::Config::default();
		connect.tls.insecure = Some(true);
		let client = connect.init(Default::default()).expect("client init");
		let _session = client.connect(format!("https://{addr}/").parse::<Url>().unwrap());
		kio::clock::timeout(std::time::Duration::from_secs(10), listener.accept())
			.await
			.expect("the session never arrived")
			.expect("accept");

		let mut stream_only = held();
		stream_only.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		assert!(matches!(stream_only.init(), Err(Error::NoBackend(_))));
		assert!(matches!(held().init_streams(), Err(Error::NoBackend(_))));
	}

	/// Stream sockets the caller holds, as a process holds the ones it took over from its
	/// predecessor, are served in place of binding: a session dialed before the server
	/// existed is accepted off the queue. Closing the streams then leaves the caller's
	/// sockets listening and the Unix path in place, for whoever serves them next.
	#[cfg(unix)]
	#[tokio::test]
	async fn held_stream_sockets_are_served_and_left_to_their_holder() {
		kio::clock::host_time(); // real sockets
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

		let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = tcp.local_addr().unwrap();
		// Short, unique, and under /tmp: macOS caps AF_UNIX paths near 104 bytes.
		let path = PathBuf::from(format!("/tmp/moq-tokio-held-{}.sock", std::process::id()));
		let _ = std::fs::remove_file(&path);
		let unix = std::os::unix::net::UnixListener::bind(&path).unwrap();

		let client = crate::connect::Config::default()
			.init(Default::default())
			.expect("client init");
		let _queued = client.connect(format!("tcp://{addr}/").parse::<Url>().unwrap());

		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some(addr);
		listen.unix.bind = Some(path.clone());
		let mut config = Config {
			listen,
			..Default::default()
		};
		config.streams.tcp = Some(tcp.try_clone().unwrap());
		config.streams.unix = Some(unix.try_clone().unwrap());
		let mut listener = config.init().expect("server init").listen().await.expect("listen");
		assert_eq!(listener.tcp_local_addr(), Some(addr), "served the held socket");
		kio::clock::timeout(TIMEOUT, listener.accept())
			.await
			.expect("the queued session never arrived")
			.expect("accept");

		let _unix = client.connect(format!("unix://{}", path.display()).parse::<Url>().unwrap());
		kio::clock::timeout(TIMEOUT, listener.accept())
			.await
			.expect("the unix session never arrived")
			.expect("accept");

		listener.close_streams().await;
		assert!(path.exists(), "closing the streams unlinked a path it did not bind");
		std::os::unix::net::UnixStream::connect(&path).expect("the held unix socket stopped listening");
		std::net::TcpStream::connect(addr).expect("the held tcp socket stopped listening");
		assert!(
			tokio::net::TcpListener::bind(addr).await.is_err(),
			"the holder's socket was released"
		);

		drop((tcp, unix));
		let _ = std::fs::remove_file(&path);
	}

	/// A held socket with no listener configured for it would be served by nothing.
	#[test]
	fn a_held_stream_socket_needs_its_listener() {
		let mut config = Config::default();
		config.streams.tcp = Some(std::net::TcpListener::bind("127.0.0.1:0").unwrap());
		assert!(matches!(config.init_streams(), Err(Error::NoBackend(_))));
	}

	/// A millisecond track: the frames written here carry timestamps.
	#[cfg(unix)]
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// The next route and whether it is active.
	#[cfg(unix)]
	async fn next_update(announced: &mut moq_net::announce::Consumer) -> Option<(moq_net::announce::Announce, bool)> {
		match announced.next().await? {
			moq_net::announce::Event::Present(route) => Some((route, true)),
			moq_net::announce::Event::Absent(route) => Some((route, false)),
			event => panic!("unexpected announce event {event:?}"),
		}
	}

	fn moq_lite_06() -> qmux::Config {
		let mut config = qmux::Config::new(qmux::Version::QMux01);
		config.protocol = qmux::Protocol::Negotiate(vec!["moq-lite-06".into()]);
		config
	}

	fn setup(admission: kuic_sock::admission::Admission) -> Setup {
		Setup {
			admission,
			server: moq_net::Server::new().with_timeout(None),
		}
	}

	type Accepted = tokio::sync::mpsc::Sender<Peer>;
	type LoopTask = tokio::task::JoinHandle<std::convert::Infallible>;

	/// A `tcp://` accept loop on a free loopback port.
	async fn tcp_loop(admission: kuic_sock::admission::Admission, tx: Accepted) -> (net::SocketAddr, LoopTask) {
		let listener = crate::tcp::Listener::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap()
			.with_protocols(["moq-lite-06"]);
		let addr = listener.local_addr().unwrap();
		(addr, spawn_tcp_loop(listener, setup(admission), tx))
	}

	/// A `unix://` accept loop at `path`.
	#[cfg(unix)]
	async fn unix_loop(
		path: &std::path::Path,
		admission: kuic_sock::admission::Admission,
		allow: Option<crate::unix::Allow>,
		tx: Accepted,
	) -> LoopTask {
		let listener = crate::unix::Listener::bind(path)
			.await
			.unwrap()
			.with_protocols(["moq-lite-06"]);
		spawn_unix_loop(listener, setup(admission), allow, tx)
	}

	/// The second handshake must finish while the first peer is still stalled.
	/// Reading the first server bytes proves it reached the handshake before we
	/// connect the second peer; EOF would mean its handshake already failed.
	async fn second_handshake_passes_a_stalled_one<S, E: std::fmt::Debug>(
		admission: kuic_sock::admission::Admission,
		task: LoopTask,
		mut stalled: impl tokio::io::AsyncRead + Unpin,
		second: impl Future<Output = Result<S, E>>,
	) {
		use futures_util::FutureExt;
		use tokio::io::AsyncReadExt;
		stalled.read_u8().await.expect("first handshake started");
		assert!(
			admission.close().now_or_never().is_none(),
			"transport handshake must hold admission"
		);
		let mut remaining = Vec::new();
		tokio::select! {
			biased;
			_ = stalled.read_to_end(&mut remaining) => panic!("first handshake ended before second completed"),
			result = second => {
				let _session = result.expect("second handshake completes");
			}
		}
		task.abort();
		let _ = task.await;
		admission.close().await;
	}

	#[tokio::test]
	async fn tcp_stalled_handshake_does_not_block_accept() {
		let admission = kuic_sock::admission::Admission::default();
		let (tx, _rx) = tokio::sync::mpsc::channel(1);
		let (addr, task) = tcp_loop(admission.clone(), tx).await;
		let stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
		second_handshake_passes_a_stalled_one(admission, task, stalled, qmux::tcp::connect(addr, moq_lite_06())).await;
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn unix_stalled_handshake_does_not_block_accept() {
		let admission = kuic_sock::admission::Admission::default();
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("listener.sock");
		let (tx, _rx) = tokio::sync::mpsc::channel(1);
		let task = unix_loop(&path, admission.clone(), None, tx).await;
		let stalled = tokio::net::UnixStream::connect(&path).await.unwrap();
		second_handshake_passes_a_stalled_one(admission, task, stalled, qmux::unix::connect(&path, moq_lite_06()))
			.await;
	}

	/// A drain that closed admission refuses at accept instead of starting a
	/// handshake it would then cut off.
	#[tokio::test]
	async fn tcp_closed_activity_refuses_at_accept() {
		let admission = kuic_sock::admission::Admission::default();
		admission.close().await;
		let (tx, _rx) = tokio::sync::mpsc::channel(1);
		let (addr, task) = tcp_loop(admission, tx).await;
		let result = qmux::tcp::connect(addr, moq_lite_06()).await;
		assert!(result.is_err(), "a closed server must not handshake");
		task.abort();
		let _ = task.await;
	}

	/// A refused peer must be closed without exchanging even the qmux preface.
	/// Use our real kernel credentials and change only the configured allowlist.
	#[cfg(unix)]
	#[tokio::test]
	async fn unix_allowlist_precedes_negotiation() {
		use tokio::io::AsyncReadExt;
		let (peer, _other) = tokio::net::UnixStream::pair().unwrap();
		let cred = peer.peer_cred().unwrap();
		for allowed in [false, true] {
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("listener.sock");
			let (tx, _rx) = tokio::sync::mpsc::channel(1);
			let allow = crate::unix::Allow {
				uid: vec![cred.uid().wrapping_add(u32::from(!allowed))],
				..Default::default()
			};
			let task = unix_loop(&path, Default::default(), Some(allow), tx).await;
			if allowed {
				let session = crate::spawn_qmux(
					qmux::unix::connect(&path, moq_lite_06())
						.await
						.expect("allowed peer negotiates"),
				);
				assert_eq!(session.protocol(), Some("moq-lite-06"));
			} else {
				let mut peer = tokio::net::UnixStream::connect(&path).await.unwrap();
				let mut byte = [0];
				let read = peer.read(&mut byte).await;
				// Some kernels report reset instead of EOF when the socket closes.
				assert!(
					matches!(read, Ok(0))
						|| read
							.as_ref()
							.is_err_and(|err| err.kind() == std::io::ErrorKind::ConnectionReset),
					"refused peer reached qmux negotiation: {read:?}, byte={byte:?}"
				);
			}
			task.abort();
			let _ = task.await;
		}
	}

	/// Stopping the accept loop must drop a stalled handshake at once. Each
	/// handshake task holds a `tx` clone, so the channel closes only when they are
	/// all gone. Time pauses only once the socket I/O is done (a paused runtime
	/// waiting on the kernel would skip ahead to qmux's own handshake timeout), so
	/// a leaked task leaves the runtime idle and fires the 1s timeout first.
	async fn stop_aborts_a_stalled_handshake(
		task: LoopTask,
		mut stalled: impl tokio::io::AsyncRead + Unpin,
		mut accepted: tokio::sync::mpsc::Receiver<Peer>,
	) {
		use tokio::io::AsyncReadExt;
		stalled.read_u8().await.expect("handshake started");
		tokio::time::pause();
		task.abort();
		let _ = task.await;
		let closed = kio::clock::timeout(std::time::Duration::from_secs(1), accepted.recv()).await;
		assert!(matches!(closed, Ok(None)), "stalled handshake outlived its accept loop");
	}

	#[tokio::test]
	async fn tcp_stop_aborts_stalled_handshake() {
		let (tx, rx) = tokio::sync::mpsc::channel(1);
		let (addr, task) = tcp_loop(Default::default(), tx).await;
		let stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
		stop_aborts_a_stalled_handshake(task, stalled, rx).await;
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn unix_stop_aborts_stalled_handshake() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("listener.sock");
		let (tx, rx) = tokio::sync::mpsc::channel(1);
		let task = unix_loop(&path, Default::default(), None, tx).await;
		let stalled = tokio::net::UnixStream::connect(&path).await.unwrap();
		stop_aborts_a_stalled_handshake(task, stalled, rx).await;
	}

	/// A qmux session pair over an in-memory WebSocket, so a handshake can run on a
	/// paused clock.
	async fn session_pair() -> (qmux::Session, qmux::Session) {
		const ALPN: &str = "qmux-01.moq-lite-06";
		let (client, server) = tokio::io::duplex(64 * 1024);
		let (client, server) = tokio::join!(
			qmux::ws::Upgraded::new(client, ALPN).connect(),
			qmux::ws::Upgraded::new(server, ALPN).accept(),
		);
		(crate::spawn_qmux(client.unwrap()), crate::spawn_qmux(server.unwrap()))
	}

	/// HTTP connection facts and the admission guard survive the upgraded-socket handoff.
	#[tokio::test(start_paused = true)]
	async fn upgraded_websocket_preserves_request_metadata() {
		use moq_net::transport::poll::{SendOptions, SendStream as _, Session as _};
		let (client, server) = tokio::io::duplex(64 * 1024);
		let admission = kuic_sock::admission::Admission::default();
		let url = "wss://example.com/room?jwt=token".parse().unwrap();
		let mut options = crate::websocket::Options::new(url, moq_net::Server::new(), admission.enter().unwrap());
		options.link = Link {
			remote: Some("127.0.0.1:1234".parse().unwrap()),
			local: Some("127.0.0.1:443".parse().unwrap()),
			server_name: Some("example.com".into()),
			alpn: Some("qmux-01.moq-lite-06".into()),
		};
		let serve = crate::tls::serve();
		options.identity = Some(serve.peer(Vec::new()));
		let accept = tokio::spawn(crate::runtime::boxed(crate::websocket::accept_request(server, options)));
		let client = crate::spawn_qmux(
			qmux::ws::Upgraded::new(client, "qmux-01.moq-lite-06")
				.connect()
				.await
				.unwrap(),
		);
		let mut setup = client.open_uni(SendOptions::default()).await.unwrap();
		assert_eq!(setup.write(&[1, 1, 0]).await.unwrap(), 3);
		setup.finish().unwrap();
		let request = accept.await.unwrap().unwrap();
		assert_eq!(request.transport(), Transport::WebSocket);
		assert_eq!(request.path(), "/room");
		assert_eq!(request.query(), Some("jwt=token"));
		assert_eq!(request.authority(), Some("example.com"));
		let link = request.link();
		assert_eq!(link.remote, Some("127.0.0.1:1234".parse().unwrap()));
		assert_eq!(link.local, Some("127.0.0.1:443".parse().unwrap()));
		assert_eq!(link.server_name.as_deref(), Some("example.com"));
		assert_eq!(link.alpn.as_deref(), Some("qmux-01.moq-lite-06"));
		assert!(request.peer_identity().is_some());
		assert!(admission.close().now_or_never().is_none());
		drop(request);
		assert!(admission.close().now_or_never().is_some());
	}

	/// An embedder may poll the deadline from outside any tokio runtime. A SETUP that is
	/// already buffered resolves the handshake before its timer starts, so the timer
	/// first starts here and still needs a runtime.
	#[test]
	fn expired_polls_outside_a_runtime() {
		use moq_net::transport::poll::{SendOptions, SendStream as _, Session as _};
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		let admission = kuic_sock::admission::Admission::default();
		let (mut request, _client) = runtime.block_on(async {
			let (client, server) = session_pair().await;
			let mut setup = client.open_uni(SendOptions::default()).await.unwrap();
			assert_eq!(setup.write(&[1, 1, 0]).await.unwrap(), 3);
			setup.finish().unwrap();
			// Let the in-memory pumps deliver the SETUP before the handshake's first poll.
			for _ in 0..100 {
				tokio::task::yield_now().await;
			}
			let handshake = moq_net::Server::new()
				.with_timeout(Some(std::time::Duration::from_secs(60)))
				.handshake(moq_net::clock::Instant::now(), server)
				.await
				.expect("a buffered SETUP");
			let request = Request {
				incoming: Incoming::new(Transport::WebSocket, None, admission.enter().unwrap()),
				handshake: Box::new(handshake),
				under: Under::Opaque,
				quic_limits: Default::default(),
				congestion: None,
			};
			(request, client)
		});
		assert!(tokio::runtime::Handle::try_current().is_err());
		assert!(request.poll_expired(&kio::Waiter::noop()).is_pending());
	}

	#[tokio::test(start_paused = true)]
	async fn upgraded_websocket_refuses_setup_path_presence() {
		use moq_net::transport::poll::{SendOptions, SendStream as _, Session as _};
		for protocol in ["qmux-01.moq-lite-06", "qmux-01.moqt-18", "qmux-01.moqt-22"] {
			for path in ["", "/room?jwt=url-token", "/other?jwt=setup-token"] {
				let (client, server) = tokio::io::duplex(64 * 1024);
				let admission = kuic_sock::admission::Admission::default();
				let mut options = crate::websocket::Options::new(
					"wss://example.com/room?jwt=url-token".parse().unwrap(),
					moq_net::Server::new(),
					admission.enter().unwrap(),
				);
				options.link.alpn = Some(protocol.into());
				let accept = tokio::spawn(crate::runtime::boxed(crate::websocket::accept_request(server, options)));
				let client = crate::spawn_qmux(qmux::ws::Upgraded::new(client, protocol).connect().await.unwrap());
				// A single Path parameter, including the empty value: lite uses a
				// counted parameter bag; IETF uses a u16-sized SETUP option block.
				let mut bytes = if protocol.contains("moq-lite") {
					vec![1, (3 + path.len()) as u8, 1, 2, path.len() as u8]
				} else {
					vec![0xaf, 0, 0, (2 + path.len()) as u8, 1, path.len() as u8]
				};
				bytes.extend_from_slice(path.as_bytes());
				let mut setup = client.open_uni(SendOptions::default()).await.unwrap();
				assert_eq!(setup.write(&bytes).await.unwrap(), bytes.len());
				let result = accept.await.unwrap();
				assert!(matches!(
					result,
					Err(crate::Error::MoqNet(moq_net::Error::ProtocolViolation))
				));
				let error = client.closed().await;
				assert_eq!(moq_net::transport::Error::session_error(&error).unwrap().0, 3);
			}
		}
	}

	/// A scripted peer, recording the code it was closed with.
	///
	/// With `setup` it is a moq-transport peer whose bidi SETUP stream delivers those
	/// bytes and then never grants credit for the reply. Without it, it never opens
	/// anything, while a bidi stream it opens itself records what is written.
	#[derive(Clone)]
	struct Scripted {
		alpn: &'static str,
		setup: Option<bytes::Bytes>,
		written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
		closed: std::sync::Arc<std::sync::Mutex<Option<u32>>>,
	}

	impl Scripted {
		fn new(alpn: &'static str) -> Self {
			Self {
				alpn,
				setup: None,
				written: Default::default(),
				closed: Default::default(),
			}
		}
	}

	/// The scripted peer never fails, only parks, so its error is never built.
	#[derive(Debug, Clone, thiserror::Error)]
	#[error("scripted peer error")]
	struct ScriptedError;

	impl moq_net::transport::Error for ScriptedError {
		fn session_error(&self) -> Option<(u32, String)> {
			None
		}
	}

	/// Records every write, or accepts none when stalled.
	struct ScriptedSend {
		written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
		stalled: bool,
	}
	impl moq_net::transport::poll::SendStream for ScriptedSend {
		type Error = ScriptedError;
		type Group = moq_net::transport::poll::Ungrouped;
		type Offset = ();

		fn offset(&self) -> Self::Offset {}
		fn poll_write(&mut self, _: &kio::Waiter, buf: &[u8]) -> std::task::Poll<Result<usize, ScriptedError>> {
			if self.stalled {
				return std::task::Poll::Pending;
			}
			self.written.lock().unwrap().extend_from_slice(buf);
			std::task::Poll::Ready(Ok(buf.len()))
		}
		fn set_priority(&mut self, _: i64) {}
		fn set_group(&mut self, group: &Self::Group) {
			match *group {}
		}
		fn finish(&mut self) -> Result<(), ScriptedError> {
			Ok(())
		}
		fn reset(&mut self, _: u32) {}
		fn reset_at(&mut self, _: &(), _: u32) {}
		fn poll_closed(&self, _: &kio::Waiter) -> std::task::Poll<Result<(), ScriptedError>> {
			std::task::Poll::Pending
		}
	}

	/// Delivers data once, then parks.
	struct ScriptedRecv {
		data: Option<bytes::Bytes>,
	}
	impl moq_net::transport::poll::Chunks for ScriptedRecv {
		type Error = ScriptedError;
		fn poll_read_chunk(
			&mut self,
			_: &kio::Waiter,
			max: usize,
		) -> std::task::Poll<Result<Option<bytes::Bytes>, ScriptedError>> {
			let Some(data) = &mut self.data else {
				return std::task::Poll::Pending;
			};
			let chunk = data.split_to(max.min(data.len()));
			if data.is_empty() {
				self.data = None;
			}
			std::task::Poll::Ready(Ok(Some(chunk)))
		}
		fn stop(&mut self, _: u32) {}
	}

	impl moq_net::transport::poll::Session for Scripted {
		type SendStream = ScriptedSend;
		type RecvStream = moq_net::transport::poll::Buffered<ScriptedRecv>;
		type Error = ScriptedError;
		fn poll_accept_uni(&self, _: &kio::Waiter) -> std::task::Poll<Result<Self::RecvStream, ScriptedError>> {
			std::task::Poll::Pending
		}
		fn poll_accept_bi(
			&self,
			_: &kio::Waiter,
		) -> std::task::Poll<Result<moq_net::transport::poll::BiStreams<Self>, ScriptedError>> {
			let Some(setup) = self.setup.clone() else {
				return std::task::Poll::Pending;
			};
			std::task::Poll::Ready(Ok((
				ScriptedSend {
					written: Default::default(),
					stalled: true,
				},
				moq_net::transport::poll::Buffered::new(ScriptedRecv { data: Some(setup) }),
			)))
		}
		fn poll_open_uni(
			&self,
			_: &kio::Waiter,
			_: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
		) -> std::task::Poll<Result<ScriptedSend, ScriptedError>> {
			std::task::Poll::Pending
		}
		fn poll_open_bi(
			&self,
			_: &kio::Waiter,
			_: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
		) -> std::task::Poll<Result<moq_net::transport::poll::BiStreams<Self>, ScriptedError>> {
			std::task::Poll::Ready(Ok((
				ScriptedSend {
					written: self.written.clone(),
					stalled: false,
				},
				moq_net::transport::poll::Buffered::new(ScriptedRecv { data: None }),
			)))
		}
		fn send_group(&self, _: i64) -> Option<moq_net::transport::poll::Ungrouped> {
			None
		}
		fn send_datagram_buf(
			&self,
			payload: &mut dyn bytes::Buf,
			_: moq_net::transport::poll::SendOptions<'_, moq_net::transport::poll::Ungrouped>,
		) -> Result<(), ScriptedError> {
			payload.advance(payload.remaining());
			Ok(())
		}
		fn poll_recv_datagram(&self, _: &kio::Waiter) -> std::task::Poll<Result<bytes::Bytes, ScriptedError>> {
			std::task::Poll::Pending
		}
		fn max_datagram_size(&self) -> usize {
			0
		}
		fn protocol(&self) -> Option<&str> {
			Some(self.alpn)
		}
		fn address(&self) -> moq_net::transport::Address {
			moq_net::transport::Address::Uri
		}
		fn close(&self, code: u32, _: &str) {
			self.closed.lock().unwrap().get_or_insert(code);
		}
		fn poll_closed(&self, _: &kio::Waiter) -> std::task::Poll<ScriptedError> {
			std::task::Poll::Pending
		}
	}

	/// A timeout past the clock's range waits forever instead of panicking on accept.
	#[tokio::test]
	async fn unreachable_timeout_has_no_deadline() {
		let setup = Setup {
			admission: Default::default(),
			server: moq_net::Server::new().with_timeout(Some(std::time::Duration::MAX)),
		};
		assert_eq!(setup.deadline(), None);
	}

	/// A peer that never sends SETUP is refused at the deadline, and told why.
	#[tokio::test(start_paused = true)]
	async fn stalled_setup_is_closed_at_the_deadline() {
		let peer = Scripted::new("moq-lite-06");
		let timeout = std::time::Duration::from_secs(10);
		let setup = Setup {
			admission: Default::default(),
			server: moq_net::Server::new().with_timeout(Some(timeout)),
		};
		let start = kio::clock::now();
		let accept = setup.server.handshake(moq_net::clock::Instant::now(), peer.clone());
		let Err(err) = accept.with_deadline(setup.deadline()).await else {
			panic!("a peer that never sent SETUP was accepted");
		};
		assert!(matches!(err, moq_net::Error::Timeout), "{err}");
		assert_eq!(start.elapsed(), timeout);
		assert_eq!(
			*peer.closed.lock().unwrap(),
			Some(moq_net::SessionError::Timeout.to_code())
		);
	}

	/// Answering SETUP is part of the handshake: a peer that sends its SETUP but
	/// never grants credit for the reply is refused at the same
	/// deadline, rather than held open by keep-alives, and the session counts it.
	#[tokio::test(start_paused = true)]
	async fn stalled_setup_reply_is_closed_at_the_deadline() {
		// Record a real CLIENT_SETUP offering only lite-02, whose reply waits for
		// `ok()`; a newer lite version is answered during accept instead. The client
		// then waits on a reply that never comes.
		let recorder = Scripted::new("moql");
		let client = tokio::spawn(crate::runtime::boxed({
			let recorder = recorder.clone();
			async move {
				let _ = moq_net::Client::new()
					.with_versions("moq-lite-02".parse::<moq_net::Version>().unwrap().into())
					.connect(moq_net::clock::Instant::now(), recorder)
					.await;
			}
		}));
		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		client.abort();
		let bytes = std::mem::take(&mut *recorder.written.lock().unwrap());
		assert!(!bytes.is_empty(), "the client never wrote its SETUP");

		let mut peer = Scripted::new("moql");
		peer.setup = Some(bytes.into());
		let timeout = std::time::Duration::from_secs(10);
		let setup = Setup {
			admission: Default::default(),
			server: moq_net::Server::new().with_timeout(Some(timeout)),
		};
		let start = kio::clock::now();
		let incoming = Incoming::new(Transport::WebSocket, setup.deadline(), setup.admission.enter().unwrap());
		let Ok(request) = Request::accept(&setup.server, peer.clone(), Under::Opaque, incoming).await else {
			panic!("a readable SETUP was refused");
		};
		assert_eq!(start.elapsed(), std::time::Duration::ZERO);

		let registry = moq_net::stats::Registry::new(Default::default());
		let request = request.with_stats(
			registry
				.tier(Default::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room"))),
		);
		let Err(err) = request.ok().await else {
			panic!("a reply the peer never took completed");
		};
		assert!(matches!(err, Error::MoqNet(moq_net::Error::Timeout)), "{err}");
		assert_eq!(start.elapsed(), timeout);
		assert_eq!(
			*peer.closed.lock().unwrap(),
			Some(moq_net::SessionError::Timeout.to_code())
		);
		let failed = registry.snapshot().sessions()[0].1.sessions_failed;
		assert_eq!(failed.count(moq_net::stats::Failure::Application), 1, "{failed:?}");
	}

	/// The deadline bounds only the handshake: a session that finished in time
	/// stays open past it.
	#[tokio::test(start_paused = true)]
	async fn completed_setup_outlives_the_deadline() {
		use moq_net::transport::poll::Session as _;

		let (client, server) = session_pair().await;
		let timeout = std::time::Duration::from_secs(10);
		let setup = Setup {
			admission: Default::default(),
			server: moq_net::Server::new().with_timeout(Some(timeout)),
		};
		let deadline = setup.deadline();

		let transport = client.clone();
		let connect = tokio::spawn(crate::runtime::boxed(async move {
			let (session, driver) = moq_net::Client::new()
				.connect(moq_net::clock::Instant::now(), transport)
				.await
				.expect("client handshake");
			tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
			session
		}));

		let accept = setup.server.handshake(moq_net::clock::Instant::now(), server);
		let Ok(request) = accept.with_deadline(deadline).await else {
			panic!("a prompt SETUP was refused");
		};
		let (_session, driver) = request.ok().await.expect("server handshake");
		tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
		let _client = connect.await.unwrap();

		kio::clock::sleep(timeout * 2).await;
		assert!(
			client.closed().now_or_never().is_none(),
			"a completed handshake was closed at its deadline"
		);
	}

	/// A WebSocket peer that never sends its upgrade request holds up only itself.
	/// Real sockets, so this runs on the wall clock.
	#[tokio::test]
	async fn websocket_stalled_upgrade_does_not_block_accept() {
		let ws = crate::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap();
		let addr = ws.local_addr().unwrap();
		let config = Config {
			websocket: Some(ws),
			..Default::default()
		};
		let mut listener = config.init_streams().unwrap().listen().await.unwrap();

		let _stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
		let client = tokio::spawn(crate::runtime::boxed(async move {
			let session = crate::spawn_qmux(
				qmux::ws::Client::new()
					.with_protocol("moq-lite-06", &[qmux::Version::QMux01])
					.connect(&format!("ws://{addr}/"))
					.await
					.expect("upgrade"),
			);
			let (_session, driver) = moq_net::Client::new()
				.connect(moq_net::clock::Instant::now(), session)
				.await
				.expect("client handshake");
			moq_net::clock::run(driver).await
		}));

		let request = kio::clock::timeout(std::time::Duration::from_secs(5), listener.accept())
			.await
			.expect("a stalled upgrade blocked the accept loop");
		assert!(request.is_ok());
		client.abort();
	}

	#[test]
	fn version_help_lists_every_parseable_name() {
		#[derive(usage_rs::Cli)]
		#[usage(unknown_flags = "error", args_override_self = false)]
		#[usage(settings)]
		struct Cli {
			#[usage(flatten)]
			_listen: crate::listen::Config,
		}

		let help = Cli::render_help(Cli::command(), true).unwrap();
		// Every wire code this crate parses, including the opt-in `-wip` drafts.
		for name in moq_net::Version::ALL.iter().map(|version| version.as_str()) {
			assert!(help.contains(name), "missing {name} from --server-version help");
		}
	}

	/// The handles have to exist before anything binds, and cover the stream
	/// listeners rather than just the ones an owner happens to construct itself.
	///
	/// `tcp`/`unix` bind in `listen`, so a naive implementation hands out nothing at
	/// startup, which is exactly when a metrics endpoint is assembled. A stream-only
	/// node would then publish no accept counters for the only sockets on it that can
	/// fail.
	#[test]
	fn accept_health_covers_stream_listeners_before_they_bind() {
		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let server = Config {
			listen: config,
			..Default::default()
		}
		.init()
		.expect("stream-only server");

		let names: Vec<_> = server.accept_health().iter().map(|h| h.listener()).collect();
		assert_eq!(names, vec!["tcp"], "the tcp listener must report before it binds");
	}

	/// A failed `listen` must leave nothing bound.
	///
	/// The tcp listener binds before the unix one fails, so a partial bind is the
	/// case to get right: its socket has to be released on the way out, or the port
	/// stays held by a server that never serves. Binding everything before spawning
	/// anything is what makes that release immediate rather than whenever an aborted
	/// task happens to be dropped.
	#[cfg(unix)]
	#[tokio::test]
	async fn a_failed_listen_binds_nothing() {
		// A path that cannot be a socket, so the unix bind fails after the tcp one
		// has already succeeded.
		let dir = tempfile::TempDir::new().unwrap();
		let occupied = dir.path().join("not-a-socket");
		std::fs::write(&occupied, b"in the way").unwrap();

		// A concrete port, so the release is observable, reserved for the whole
		// test so no other process can take it in between. The reservation is a
		// wildcard bind that never listens, with `SO_REUSEADDR`, which Linux and
		// macOS let a loopback listener that also sets it share, as the server's
		// and the final check's both do. Two loopback listeners still collide, so
		// the final check fails while the server holds the port.
		let reserve = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).expect("reserve");
		reserve.set_reuse_address(true).expect("reuse address");
		let wildcard = std::net::SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0));
		reserve.bind(&wildcard.into()).expect("reserve port");
		let port = reserve
			.local_addr()
			.expect("reserved addr")
			.as_socket()
			.expect("an inet addr")
			.port();
		let live = std::net::TcpListener::bind(("127.0.0.1", port)).expect("the reservation admits a listener");
		std::net::TcpListener::bind(("127.0.0.1", port)).expect_err("a held port fails the final check");
		drop(live);

		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some(format!("127.0.0.1:{port}").parse().expect("parse addr"));
		config.unix.bind = Some(occupied);
		let server = Config {
			listen: config,
			..Default::default()
		}
		.init()
		.expect("stream-only server");

		assert!(server.listen().await.is_err(), "the unix bind must fail");
		std::net::TcpListener::bind(("127.0.0.1", port)).expect("the tcp port must be free again");
	}

	/// The stream listeners must hand accepted sessions to the *configured*
	/// [`moq_net::Server`]. [`Config::publisher`] sets the publisher there rather
	/// than on the request, so a session that handshakes against any other server
	/// accepts and then serves nothing.
	#[cfg(unix)]
	#[tokio::test]
	async fn unix_listener_serves_the_configured_publisher() {
		kio::clock::host_time(); // a real Unix socket

		// macOS caps AF_UNIX paths near 104 bytes and the system temp dir is long,
		// so bind under /tmp with a name unique to this process.
		let path = PathBuf::from(format!("/tmp/moq-tokio-publish-{}.sock", std::process::id()));
		let _ = std::fs::remove_file(&path);

		let origin = crate::origin::spawn();
		let broadcast = origin
			.route("test", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let track = broadcast
			.broadcast()
			.create_track("video", timed())
			.expect("create track");
		let group = track
			.append_group(moq_net::frame::Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				b"hello".as_ref(),
			))
			.expect("append group");
		group.finish().expect("finish group");

		let mut listen = crate::listen::Config::default();
		listen.unix.bind = Some(path.clone());
		// The publisher lives on the server, never on the accepted request.
		let server = Config {
			listen,
			publisher: Some(origin.consume()),
			..Default::default()
		}
		.init_streams()
		.expect("server init");
		let mut listener = server.listen().await.expect("listen");
		let serve = tokio::spawn(crate::runtime::boxed(async move {
			let session = listener.accept().await.expect("accept").ok().await.expect("handshake");
			session.closed().await
		}));

		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

		let url: Url = format!("unix://{}", path.display()).parse().expect("parse url");
		let subscriber = crate::origin::spawn();
		let consumer = subscriber.consume();
		let mut announced = consumer.announced();
		let client = crate::connect::Config::default()
			.init(Default::default())
			.expect("client init")
			.with_subscriber(subscriber);
		let session = kio::clock::timeout(TIMEOUT, client.connect(url))
			.await
			.expect("connect timeout")
			.expect("connect");

		// Without the server's publisher the session announces nothing, so this is
		// where the regression shows up.
		let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("announce timeout")
			.expect("origin closed");
		assert_eq!(update.prefix.as_str(), "test");
		assert!(active);
		let broadcast = consumer.request("test", None).await.expect("resolve");

		let mut track = broadcast
			.track("video")
			.expect("track name")
			.subscribe(None)
			.await
			.expect("subscribe");
		let mut group = kio::clock::timeout(TIMEOUT, track.recv_group())
			.await
			.expect("recv group timeout")
			.expect("recv group")
			.expect("track closed early");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("read frame timeout")
			.expect("read frame")
			.expect("group closed early");
		assert_eq!(&frame.payload[..], b"hello");

		drop(session);
		serve.abort();
		let _ = std::fs::remove_file(&path);
	}

	#[tokio::test]
	async fn a_panicked_accept_loop_ends_its_listener() {
		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut listener = Config {
			listen: config,
			..Default::default()
		}
		.init()
		.unwrap()
		.listen()
		.await
		.unwrap();
		let address = listener.tcp_local_addr().unwrap();
		let StreamPhase::Serving { tasks, .. } = &mut listener.server.streams.phase else {
			panic!("listen starts the accept loops");
		};
		tasks.push(tokio::spawn(crate::runtime::boxed(async {
			panic!("injected accept loop panic")
		})));
		assert!(
			crate::panic::isolate(listener.accept()).await.is_none(),
			"the panic resumes in accept"
		);
		assert!(
			tokio::net::TcpListener::bind(address).await.is_ok(),
			"a dead accept loop left its listener bound"
		);
	}

	/// Closing a listener must release its TCP socket before returning. Reusing it
	/// afterwards is unrepresentable: `listen` consumes the `Server` and `close`
	/// consumes the `Listener`.
	#[tokio::test]
	async fn close_releases_stream_listener_socket() {
		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let server = Config {
			listen: config,
			..Default::default()
		}
		.init()
		.expect("stream-only server");
		let listener = server.listen().await.expect("listen");
		let addr = listener.tcp_local_addr().expect("tcp listener bound");
		assert!(tokio::net::TcpListener::bind(addr).await.is_err(), "listener is bound");

		listener.close().await;
		let _rebound = tokio::net::TcpListener::bind(addr)
			.await
			.expect("close must release the listener socket");
	}

	/// Closing a listener must release its UDP socket before returning, even while
	/// an accepted session still holds its QUIC connection, so a restart can rebind
	/// the port at once.
	#[tokio::test]
	async fn close_releases_quic_socket() {
		let config = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			tls: crate::tls::generated(),
			..Default::default()
		};
		let server = config.init(Default::default()).expect("server");
		let mut listener = server.listen().await.expect("listen");
		let addr = listener.local_addr().expect("local addr");

		let origin = crate::origin::spawn();
		let mut client = crate::connect::Config::default();
		client.tls.insecure = Some(true);
		let client = client.init(Default::default()).expect("client").with_publisher(&origin);
		let url: url::Url = format!("moqt://localhost:{}", addr.port()).parse().unwrap();
		let connection = client.with_reconnect(false).connect(url);

		let request = listener.accept().await.expect("no incoming connection");
		let session = request.with_publisher(&origin).ok().await.expect("server handshake");

		listener.close().await;
		std::net::UdpSocket::bind(addr).expect("close must release the QUIC socket");
		drop((session, connection));
	}

	/// A QUIC connection holds back its receive window until the request is admitted, and
	/// `ok` opens the `[quic]` window, or the one the request names, before SETUP OK.
	#[tokio::test]
	async fn admission_opens_the_held_back_quic_window() {
		let wider = std::num::NonZeroU64::new(moq_net::transport::MIN_RECEIVE_WINDOW * 4).unwrap();
		for named in [None, Some(wider)] {
			let config = crate::listen::Config {
				bind: Some("[::]:0".parse().unwrap()),
				tls: crate::tls::generated(),
				..Default::default()
			};
			let mut listener = config
				.init(small_quic())
				.expect("server")
				.listen()
				.await
				.expect("listen");
			let addr = listener.local_addr().expect("local addr");

			let mut client = crate::connect::Config::default();
			client.tls.insecure = Some(true);
			let client = client.init(Default::default()).expect("client");
			let url: url::Url = format!("moqt://localhost:{}", addr.port()).parse().unwrap();
			let _connection = client.with_reconnect(false).connect(url);

			let mut request = listener.accept().await.expect("no incoming connection");
			let Under::Quic(quic) = &request.under else {
				panic!("a QUIC request");
			};
			let quic = quic.clone();
			assert_eq!(
				quic.receive_window().connection,
				std::num::NonZeroU64::new(moq_net::transport::SETUP_RECEIVE_WINDOW)
			);
			if let Some(window) = named {
				let mut limits = kuic::Limits::default();
				limits.receive_window = Some(window);
				request = request.with_quic_limits(limits).expect("valid limits");
			}
			let _session = request.ok().await.expect("server handshake");
			let expected = named.or(std::num::NonZeroU64::new(moq_net::transport::MIN_RECEIVE_WINDOW * 2));
			assert_eq!(quic.receive_window().connection, expected, "{named:?}");
		}
	}

	/// A QUIC endpoint that stops under a live listener fails `accept` and the
	/// `serve_*` loop built on it, instead of reading as a clean stop.
	#[tokio::test]
	async fn a_stopped_quic_endpoint_fails_accept() {
		let config = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			tls: crate::tls::generated(),
			..Default::default()
		};
		let mut listener = config
			.init(Default::default())
			.expect("server")
			.listen()
			.await
			.expect("listen");
		// What the endpoint's driver dying looks like from `accept`.
		listener.server.close();
		let err = listener
			.accept()
			.await
			.err()
			.expect("a stopped endpoint yields no session");
		assert!(matches!(err, Error::Accept(Transport::Quic)), "{err}");
	}

	/// A server with nothing to accept from fails its first accept at once rather than
	/// waiting for a session that can never come.
	#[tokio::test]
	async fn serving_nothing_is_an_error() {
		let server = Config::default().init_streams().expect("server");
		let mut listener = server.listen().await.expect("listen");
		let err = listener.accept().await.err().expect("nothing to accept from");
		assert!(matches!(err, Error::NoBackend(_)), "{err}");
	}

	/// A client CA on a stream-only server is refused unless a `tls://` listener
	/// verifies it: the plaintext stream listeners never ask for a client certificate.
	#[tokio::test]
	async fn client_auth_without_a_tls_listener_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let ca = dir.path().join("ca.pem");
		let cert = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(["ca".to_string()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap()
		.cert;
		std::fs::write(&ca, cert.pem()).unwrap();

		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.tls.root = vec![ca];

		assert!(matches!(
			config.clone().init(Default::default()),
			Err(Error::MtlsUnsupported)
		));
		// A worker group owning QUIC verifies it, so the streams alone accept it.
		config.clone().init_streams().expect("streams beside worker-owned QUIC");

		// A `tls://` listener verifies it.
		config.tcp.tls = Some(true);
		config.tls.generate = vec!["localhost".into()];
		config
			.init(Default::default())
			.expect("tls:// verifies client certificates");
	}

	/// A server with no stream listener reports nothing. QUIC multiplexes over one UDP
	/// socket and never calls `accept`, so a zero counter would be a watch that cannot fire.
	#[tokio::test]
	async fn accept_health_is_empty_without_a_stream_listener() {
		let mut config = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			..Default::default()
		};
		config.tls.generate = vec!["localhost".into()];
		let server = config.init(Default::default()).expect("quic server");
		assert!(server.accept_health().is_empty());
	}

	/// `certificates()` must stay readable with no runtime entered (no guard
	/// escapes to the caller).
	#[tokio::test]
	async fn certificates_expose_generated_fingerprints() {
		let mut config = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			..Default::default()
		};
		config.tls.generate = vec!["localhost".into()];

		let certs = config.init(Default::default()).expect("server init").certificates();
		let fingerprints = certs.fingerprints();
		assert_eq!(fingerprints.len(), 1, "one generated certificate");
		// Hex-encoded SHA-256.
		assert_eq!(fingerprints[0].len(), 64);
		assert!(fingerprints[0].chars().all(|c| c.is_ascii_hexdigit()));
	}

	/// A Unix-only server has no TLS backend, so there's nothing to pin. This
	/// must report empty rather than panic.
	#[cfg(unix)]
	#[tokio::test]
	async fn certificates_are_empty_without_a_tls_backend() {
		let dir = tempfile::tempdir().unwrap();
		let mut config = crate::listen::Config::default();
		config.unix.bind = Some(dir.path().join("certificates.sock"));

		let server = config.init(Default::default()).expect("server init");
		assert!(server.certificates().fingerprints().is_empty());
	}

	#[test]
	fn test_tls_string_or_array() {
		// Single string should deserialize into a Vec with one entry.
		let single = r#"
			cert = "cert.pem"
			key = "key.pem"
		"#;
		let config: crate::tls::cli::Listen = toml::from_str(single).unwrap();
		assert_eq!(config.cert, vec![PathBuf::from("cert.pem")]);
		assert_eq!(config.key, vec![PathBuf::from("key.pem")]);

		// TOML arrays should still work.
		let array = r#"
			cert = ["a.pem", "b.pem"]
			key = ["a.key", "b.key"]
			generate = ["localhost"]
			root = ["ca.pem"]
		"#;
		let config: crate::tls::cli::Listen = toml::from_str(array).unwrap();
		assert_eq!(config.cert, vec![PathBuf::from("a.pem"), PathBuf::from("b.pem")]);
		assert_eq!(config.key, vec![PathBuf::from("a.key"), PathBuf::from("b.key")]);
		assert_eq!(config.generate, vec!["localhost".to_string()]);
		assert_eq!(config.root, vec![PathBuf::from("ca.pem")]);
	}

	#[test]
	fn bind_string_or_listen_alias() {
		let bind: crate::listen::Config = toml::from_str(r#"bind = "[::]:443""#).unwrap();
		assert_eq!(bind.bind.as_ref().map(ToString::to_string).as_deref(), Some("[::]:443"));
		assert!(bind.deprecated().is_empty());

		let bind: crate::listen::Config = toml::from_str(r#"bind = "fly-global-services:443""#).unwrap();
		assert_eq!(
			bind.bind,
			Some(crate::listen::Bind::Host("fly-global-services".to_string(), 443))
		);

		// The released key still parses so the process can name `bind`, but it
		// configures nothing.
		let alias: crate::listen::Config = toml::from_str(r#"listen = "0.0.0.0:4443""#).unwrap();
		assert_eq!(alias.bind, None);
		assert!(
			alias.deprecated().to_string().contains("listen -> bind"),
			"{}",
			alias.deprecated()
		);
	}

	#[cfg(unix)]
	#[test]
	fn stream_listener_config_parses() {
		let config: crate::listen::Config = toml::from_str(
			r#"
bind = "[::]:443"

[unix]
bind = "/run/moq.sock"

[unix.allow]
uid = [1001, 1002]
"#,
		)
		.unwrap();
		assert_eq!(
			config.bind.as_ref().map(ToString::to_string).as_deref(),
			Some("[::]:443")
		);
		assert_eq!(config.unix.bind.as_deref(), Some(std::path::Path::new("/run/moq.sock")));
		assert_eq!(config.unix.allow.uid, vec![1001, 1002]);
		assert!(config.has_stream_listener());
		assert!(config.has_explicit_bind());
	}

	#[cfg(unix)]
	#[test]
	fn stream_only_config_has_no_quic() {
		// A unix listener with no `--listen` is stream-only.
		let mut config = crate::listen::Config::default();
		config.unix.bind = Some(PathBuf::from("/run/moq.sock"));
		assert!(config.has_stream_listener());
		assert!(config.has_explicit_bind());
		assert!(config.bind.is_none());

		// The default (nothing configured) still runs QUIC.
		assert!(!crate::listen::Config::default().has_stream_listener());
		assert!(!crate::listen::Config::default().has_explicit_bind());
	}
}
