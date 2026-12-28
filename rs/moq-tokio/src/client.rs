//! Dialing peers: the [`Client`] and the [`Config`] it is built from.
//!
//! [`Config`] pairs the dial half of an endpoint ([`crate::connect::Config`]) with the
//! QUIC settings ([`crate::quic::Config`]) a binary shares with its accept half. The
//! accept side is [`crate::server`].

use crate::failover::Record;
use crate::transport::{Carries, LINKS};
use crate::{Addrs, Connecting, Error, Restart};
use rustls::pki_types::CertificateDer;
use std::future::Future;
use url::Url;

/// Everything a [`Client`] is built from.
///
/// Distinct from [`crate::connect::Config`], which is only the dial half of an endpoint:
/// this pairs that half with the [`quic::Config`](crate::quic::Config) a binary shares
/// between dialing and listening, because a `Client` needs both and neither owns the
/// other. Grouping them here is what lets a future knob land as a field rather than as
/// another constructor parameter.
///
/// Most callers want the [`crate::connect::Config::init`] shorthand instead.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// The dial template: how to reach a peer and be trusted, whichever peer it is.
	pub connect: crate::connect::Config,

	/// The TLS policy to dial with, in place of the flags in
	/// [`connect.tls`](crate::connect::Config::tls), which must be empty when this is set.
	///
	/// For what no flag or config file can say, such as a crypto provider or an in-memory
	/// client certificate. `None` converts `connect.tls`.
	pub tls: Option<crate::tls::Connect>,

	/// The implementation to advertise in SETUP, as space-separated `name/version`
	/// product tokens. `None` advertises [`moq_net::IMPLEMENTATION`]; empty advertises
	/// nothing.
	pub implementation: Option<String>,

	/// How long a session must stay up to count as healthy. Defaults to 1s; zero is refused.
	///
	/// A healthy session establishes the connection even when its peer never answered the
	/// credential, as on moq-lite 03/04. A healthy session's end resets the delay and the
	/// timeout in the reconnect policy's backoff. One that ends sooner is a failed
	/// attempt, so a peer that accepts and then drops every session still escalates the delay
	/// and exhausts the timeout.
	pub healthy: Option<std::time::Duration>,

	/// Decline MoQ Solicit, acting as a moq-transport peer without it. A test's door, not a
	/// setting.
	#[cfg(feature = "test-support")]
	pub decline_solicit: bool,

	/// QUIC socket and transport settings, shared with [`crate::Server`].
	pub quic: crate::quic::Config,

	/// Dial QUIC from this server's listening socket instead of binding one, so peers see
	/// the address they reach the server at; see [`crate::quic::Dialer`]. `None` binds
	/// [`connect.bind`](crate::connect::Config::bind), which must be unset otherwise. The client inherits
	/// the listener's TLS provider unless explicitly set to the same handle.
	pub dialer: Option<crate::quic::Dialer>,

	/// What the client dials from in place of real sockets, for tests on `kio::clock::sim`.
	/// `None` dials over sockets.
	#[cfg(feature = "test-support")]
	pub sim: Option<Sim>,
}

impl From<crate::connect::Config> for Config {
	fn from(connect: crate::connect::Config) -> Self {
		Self {
			connect,
			..Default::default()
		}
	}
}

/// What a [`Client`] dials from in place of real sockets, for tests on `kio::clock::sim`.
#[cfg(feature = "test-support")]
#[derive(Clone, Debug)]
pub enum Sim {
	/// The simulated host the QUIC endpoint binds on, at the configured bind port, in place of
	/// a UDP socket; see [`crate::quic::driver::sim`]. Only QUIC dials reach the network.
	Host(crate::quic::driver::sim::Host),
	/// Where every dial goes instead of the network, whatever a URL's scheme. The client opens
	/// no sockets, so nothing it builds runs off the simulator's thread; see [`crate::sim`].
	Network(crate::sim::Network),
}

/// What each connection a [`Client`] opens presents to its peer, set with
/// [`Client::with_credentials`]. Each kind replaces the others.
#[derive(Clone)]
#[non_exhaustive]
pub enum Credentials {
	/// Text tokens, as [`Target::tokens`](crate::connect::Target::tokens) holds them. The
	/// first is the connection credential, riding SETUP; each other rides its own AUTH
	/// stream. Change a live connection's with [`Connection::tokens`](crate::Connection::tokens).
	Tokens(Vec<moq_net::auth::Token>),
	/// Ask for the tokens of every dial as it starts, for a credential that must be fresh
	/// when it is presented. See [`Dials`](crate::connection::Dials).
	///
	/// They serve one connection: the first this client or a clone of it connects takes them,
	/// and a later one ends at once with [`Failure::Taken`](moq_net::reconnect::Failure::Taken).
	Dials(crate::connection::Dials),
	/// One SETUP token that text tokens cannot hold: one that is not text, or that needs
	/// its own Token Type, such as a CBOR token. See [`moq_net::Client::with_token`].
	Setup(moq_net::setup::Token),
}

impl Default for Credentials {
	fn default() -> Self {
		Self::Tokens(Vec::new())
	}
}

impl From<Vec<moq_net::auth::Token>> for Credentials {
	fn from(tokens: Vec<moq_net::auth::Token>) -> Self {
		Self::Tokens(tokens)
	}
}

impl From<crate::connection::Dials> for Credentials {
	fn from(dials: crate::connection::Dials) -> Self {
		Self::Dials(dials)
	}
}

impl From<moq_net::setup::Token> for Credentials {
	fn from(token: moq_net::setup::Token) -> Self {
		Self::Setup(token)
	}
}

enum Transports {
	Sockets {
		quic: bool,
		websocket: bool,
	},
	#[cfg(feature = "test-support")]
	Host {
		quic: bool,
	},
	#[cfg(any(test, feature = "test-support"))]
	Network,
}

impl Transports {
	fn dialable(self, url: &Url, client_cert: bool) -> crate::Result<()> {
		let scheme = url.scheme();
		// A configured certificate is never silently dropped. `http://` trusts a fingerprint
		// fetched over plaintext and falls back to `ws://`, and `ws://`, `tcp://`, and
		// `unix://` carry no TLS, so none can present it to an authenticated server.
		if client_cert && matches!(scheme, "http" | "ws" | "tcp" | "unix") {
			return Err(Error::ClientCertScheme(scheme.to_string()));
		}
		let (quic, websocket) = match self {
			Self::Sockets { quic, websocket } => (quic, websocket),
			#[cfg(any(test, feature = "test-support"))]
			Self::Network => return Ok(()),
			#[cfg(feature = "test-support")]
			Self::Host { quic } => {
				if !simulated_scheme(scheme) {
					return Err(Error::SimScheme(scheme.to_string()));
				}
				return match quic {
					true => Ok(()),
					false => Err(Error::Undialable {
						scheme: scheme.to_string(),
						missing: Missing::Quic,
					}),
				};
			}
		};
		let missing = match scheme {
			"tcp" | "tls" => None,
			"unix" if cfg!(unix) => None,
			"ws" | "wss" => (!websocket).then_some(Missing::WebSocket),
			"http" | "https" => (!quic && !websocket).then_some(Missing::QuicOrWebSocket),
			"moqt" | "moql" => (!quic).then_some(Missing::Quic),
			_ => Some(Missing::Transport),
		};
		match missing {
			None => Ok(()),
			Some(missing) => Err(Error::Undialable {
				scheme: scheme.to_string(),
				missing,
			}),
		}
	}
}

impl Config {
	/// The TLS policy every dial runs under: [`tls`](Self::tls) when it is set, else what the
	/// [`connect.tls`](crate::connect::Config::tls) flags convert to.
	///
	/// Refuses both at once, and flags that contradict each other.
	pub fn resolve_tls(&self) -> crate::Result<crate::tls::Connect> {
		match &self.tls {
			Some(_) if self.connect.tls.configured() => Err(crate::tls::Error::ConflictingConnect.into()),
			Some(tls) => Ok(tls.clone()),
			None => Ok(self.connect.tls.clone().try_into()?),
		}
	}

	// A dialer replaces the socket these would pick, so neither may be quietly ignored.
	fn checked_provider(&self, tls: &crate::tls::Connect) -> crate::Result<Option<crate::crypto::Provider>> {
		if let Some(dialer) = &self.dialer {
			if self.connect.bind.is_some() {
				return Err(Error::DialerConflict("connect.bind"));
			}
			#[cfg(feature = "test-support")]
			if self.sim.is_some() {
				return Err(Error::DialerConflict("sim"));
			}
			return Ok(Some(dialer.provider(tls.provider.as_ref())?));
		}
		Ok(tls.provider.clone())
	}

	/// Check whether the configured transports can carry this URL without opening sockets
	/// or loading certificates. [Initialization](Self::init) can still fail.
	pub fn dialable(&self, url: &Url) -> crate::Result<()> {
		let tls = self.resolve_tls()?;
		let provider = self.checked_provider(&tls)?.unwrap_or_else(crate::crypto::provider);
		let quic = kuic::crypto::runs_quic(&provider);
		if !quic && self.dialer.is_some() {
			return Err(missing_quic_suite());
		}
		let quic = quic && self.dialer.as_ref().is_none_or(crate::quic::Dialer::is_running);
		let client_cert = crate::tls::has_client_cert(&tls);
		#[cfg(feature = "test-support")]
		{
			if matches!(self.sim, Some(Sim::Host(_)))
				|| self.dialer.as_ref().is_some_and(crate::quic::Dialer::is_simulated)
			{
				return Transports::Host { quic }.dialable(url, client_cert);
			}
			if matches!(self.sim, Some(Sim::Network(_))) {
				return Transports::Network.dialable(url, client_cert);
			}
		}
		Transports::Sockets {
			quic,
			websocket: self.connect.websocket.resolve().enabled,
		}
		.dialable(url, client_cert)
	}

	/// Build the [`Client`] this config describes, binding the QUIC socket up front.
	pub fn init(self) -> crate::Result<Client> {
		// Refuse here, where every client is built, so a caller that skipped its own check
		// can't reach a dial that quietly ignored half of what it was given.
		let mut deprecated = self.connect.deprecated();
		deprecated.extend(self.quic.deprecated());
		if !deprecated.is_empty() {
			return Err(Error::Deprecated(deprecated));
		}

		let mut trust = self.resolve_tls()?;
		trust.provider = self.checked_provider(&trust)?;
		let Config {
			connect: config,
			tls: _,
			implementation,
			healthy,
			#[cfg(feature = "test-support")]
			decline_solicit,
			quic,
			dialer,
			#[cfg(feature = "test-support")]
			sim,
		} = self;

		quic.validate()?;
		config.backoff.warn_zero();
		// A zero bar would count every session as healthy and reset the timeout forever under
		// a peer that drops each one on sight.
		if healthy.is_some_and(|healthy| healthy.is_zero()) {
			return Err(Error::BackoffHealthy);
		}
		if config.resolve().timeout.is_some_and(|timeout| timeout.is_zero()) {
			return Err(Error::ZeroBound("connect.timeout"));
		}

		// Only the rustls-backed transports use this. The plaintext qmux
		// transports must not require a rustls crypto provider.
		let tls = trust.build()?;

		let qmux = crate::qmux_config(&quic.resolve());
		// A provider that can't run QUIC still dials the stream transports.
		let provider = tls.crypto_provider().clone();
		let runs_quic = kuic::crypto::runs_quic(&provider);
		let quic = match (runs_quic, dialer) {
			(true, Some(dialer)) => Some(crate::quic::Client::shared(&config, &trust, &quic, provider, dialer)?),
			// A dialer serves only QUIC, so it is never quietly left unused.
			(false, Some(_)) => return Err(missing_quic_suite()),
			(runs_quic, None) => match runs_quic {
				// Every dial goes through the network, so a bound socket would only run its
				// driver on a real runtime beside the simulator.
				#[cfg(feature = "test-support")]
				_ if matches!(sim, Some(Sim::Network(_))) => None,
				#[cfg(not(feature = "test-support"))]
				true => Some(crate::quic::Client::new(&config, &trust, &quic, provider)?),
				#[cfg(feature = "test-support")]
				true => Some(match sim.clone() {
					Some(Sim::Host(host)) => crate::quic::Client::simulated(&config, &trust, &quic, provider, host)?,
					_ => crate::quic::Client::new(&config, &trust, &quic, provider)?,
				}),
				// A simulated host reaches its network only over QUIC.
				#[cfg(feature = "test-support")]
				false if matches!(sim, Some(Sim::Host(_))) => return Err(missing_quic_suite()),
				false => None,
			},
		};

		let versions = config.versions();
		// Read before the struct literal below moves fields out of `config`.
		let resolved = config.resolve();
		let pace = crate::failover::Pace {
			race: resolved.race,
			resolution_delay: resolved.resolution_delay,
		};
		let client_cert = crate::tls::has_client_cert(&trust);
		let mut policy = moq_net::reconnect::Config::default();
		policy.mode = moq_net::reconnect::Mode::Redial {
			backoff: config.backoff.resolve(),
			goaway: config.goaway.resolve(),
			restart: moq_net::reconnect::Restart::default(),
		};
		let redial = policy.mode;
		if let Some(healthy) = healthy {
			policy.healthy = healthy;
		}
		policy.timeout = resolved.timeout;
		policy.pinned = matches!(trust.trust, crate::tls::Trust::Fingerprints(_));

		let mut moq = moq_net::Client::new().with_versions(versions.clone());
		#[cfg(feature = "_relay")]
		{
			moq = moq.with_ietf(config.ietf);
		}
		#[cfg(feature = "test-support")]
		{
			moq = moq.with_solicit(!decline_solicit);
		}
		if let Some(implementation) = implementation {
			moq = moq.with_implementation(implementation);
		}

		Ok(Client {
			moq,
			peer_node: None,
			allocator: None,
			versions,
			link: None,
			credentials: Credentials::default(),
			policy,
			redial,
			target_switch: moq_net::reconnect::TargetSwitch::Keep,
			client_cert,
			pace,
			websocket: config.websocket,
			tls_host_name: trust.host_name.clone(),
			tls,
			trust,
			quic,
			qmux,
			#[cfg(test)]
			dialer: None,
			#[cfg(test)]
			prober: None,
			#[cfg(feature = "test-support")]
			network: match sim {
				Some(Sim::Network(network)) => Some(network),
				_ => None,
			},
		})
	}
}

/// Client for establishing MoQ connections over QUIC, WebTransport, or WebSocket.
///
/// Create via [`crate::connect::Config::init`] or [`Config::init`].
#[derive(Clone)]
pub struct Client {
	pub(crate) moq: moq_net::Client,
	/// The node from [`Client::with_peer_node`], or `None` for a fresh one per [`Connection`](crate::Connection).
	pub(crate) peer_node: Option<moq_net::NodeId>,
	/// From [`Client::with_allocator`], or `None` for one per [`Connection`](crate::Connection)
	/// over its own estimate.
	pub(crate) allocator: Option<moq_net::bandwidth::Allocator>,
	/// The single resolved set of protocol versions, used for credentials and moq ALPNs across
	/// every transport (passed into the QUIC backend's `connect` and used directly for
	/// raw TCP/UDS qmux and WebSocket). Resolved once in [`Config::init`] so the ALPN list
	/// can't diverge between transports.
	pub(crate) versions: moq_net::Versions,
	/// What the links that sessions run over carry beside them, from [`Client::with_link`].
	link: Option<Services>,
	/// What each new connection presents, from [`Client::with_credentials`].
	pub(crate) credentials: Credentials,
	/// The connect deadline, backoff, and GOAWAY handling each [`Connection`](crate::Connection) runs under.
	pub(crate) policy: moq_net::reconnect::Config,
	/// The configured redial policy restored by [`Client::with_reconnect(true)`].
	redial: moq_net::reconnect::Mode,
	/// How live connections react to caller-provided target updates.
	pub(crate) target_switch: moq_net::reconnect::TargetSwitch,
	/// Whether dials present an mTLS client certificate, refusing schemes that can't.
	client_cert: bool,
	/// The resolved Happy Eyeballs timings, used by the `tcp://`, `tls://`, and
	/// WebSocket dials here; the QUIC backend captures its own copy from the config.
	pace: crate::failover::Pace,
	websocket: crate::websocket::Config,
	/// The TLS server name override used by the `tls://` and WebSocket dials.
	tls_host_name: Option<String>,
	/// Only the TLS-based dials read this; the plaintext qmux transports have none.
	tls: rustls::ClientConfig,
	/// What `tls` was built from, which names the server each TLS dial verified.
	trust: crate::tls::Connect,
	/// `None` when the TLS config's provider can't run QUIC, so only the stream transports dial.
	pub(crate) quic: Option<crate::quic::Client>,
	/// The settings each qmux dial starts from: the `[quic]` windows and stream count, so a
	/// qmux session takes the same per-session numbers as a QUIC one.
	qmux: qmux::Config,
	/// Replaces the transport dial in tests, so the reconnect loop can run over
	/// in-memory sessions on a paused clock.
	#[cfg(test)]
	pub(crate) dialer: Option<std::sync::Arc<Dialer>>,
	/// Replaces the QUIC transport a probe reaches in tests.
	#[cfg(test)]
	pub(crate) prober: Option<std::sync::Arc<Prober>>,
	/// Where every dial goes instead of the network; see [`Sim::Network`].
	#[cfg(feature = "test-support")]
	network: Option<crate::sim::Network>,
}

/// A test stand-in for [`Client::dial`], handed the address, the MoQ client a real dial
/// would handshake with, and the record of what fails.
#[cfg(test)]
pub(crate) type Dialer = dyn Fn(
		crate::connect::Addr,
		moq_net::Client,
		Record,
	) -> std::pin::Pin<Box<dyn Future<Output = crate::Result<Dialed>> + Send>>
	+ Send
	+ Sync;

/// A test stand-in for the QUIC transport [`Client::probe`] reaches, handed the address.
#[cfg(test)]
pub(crate) type Prober = dyn Fn(crate::connect::Addr) -> std::pin::Pin<Box<dyn Future<Output = crate::Result<qmux::Session>> + Send>>
	+ Send
	+ Sync;

impl Client {
	/// Build a client from its config, binding the QUIC socket up front.
	#[deprecated(note = "use `client::Config::init`")]
	pub fn new(config: Config) -> crate::Result<Self> {
		config.init()
	}

	/// Publish the given origin to every session this client opens.
	pub fn with_publisher(mut self, publish: impl moq_net::Consume<moq_net::origin::Consumer>) -> Self {
		self.moq = self.moq.with_publisher(publish);
		self
	}

	/// Subscribe to the peer's broadcasts, ingesting them into the given origin.
	pub fn with_subscriber(mut self, subscribe: moq_net::origin::Producer) -> Self {
		self.moq = self.moq.with_subscriber(subscribe);
		self
	}

	/// Bound what this peer can make a session hold beyond flow control.
	pub fn with_limits(mut self, limits: moq_net::session::Limits) -> Self {
		self.moq = self.moq.with_limits(limits);
		self
	}

	/// Attach a per-connection [`moq_net::stats::Session`] context to all sessions
	/// opened by this client.
	pub fn with_stats(mut self, stats: moq_net::stats::Session) -> Self {
		self.moq = self.moq.with_stats(stats);
		self
	}

	/// Share `allocator`'s reservations with every session this client dials, across every
	/// [`Connection`](crate::Connection): see [`moq_net::Client::with_allocator`].
	///
	/// [`Connection::allocator`](crate::Connection::allocator) is then this one, so a publisher
	/// that also listens can reserve on one allocator for both. Without it, each connection
	/// divides its own estimate.
	pub fn with_allocator(mut self, allocator: moq_net::bandwidth::Allocator) -> Self {
		self.allocator = Some(allocator);
		self
	}

	/// Share `viewers` with every session this client dials.
	pub(crate) fn with_viewers(mut self, viewers: moq_net::bandwidth::Viewers) -> Self {
		self.moq = self.moq.with_viewers(viewers);
		self
	}

	/// Price the links this client dials; see [`moq_net::Client::with_cost`].
	pub fn with_cost(mut self, cost: impl Into<moq_net::origin::Cost>) -> Self {
		self.moq = self.moq.with_cost(cost);
		self
	}

	/// Pin the Node ID a dialed peer's routes are attributed to, for a peer whose
	/// identity the caller has established; see [`moq_net::Client::with_peer_node`].
	/// Without one, each [`Connection`](crate::Connection) draws its own and keeps it across reconnects.
	pub fn with_peer_node(mut self, node: moq_net::NodeId) -> Self {
		self.peer_node = Some(node);
		self.moq = self.moq.with_peer_node(node);
		self
	}

	/// Choose what each new [`Connection`](crate::Connection) presents to its peer, replacing
	/// whatever was chosen before; see [`Credentials`]. Defaults to no tokens.
	pub fn with_credentials(mut self, credentials: impl Into<Credentials>) -> Self {
		self.credentials = credentials.into();
		self
	}

	/// Run congestion control on every QUIC connection this client dials with `congestion`, in
	/// place of the `[quic] congestion_control` it was built with.
	///
	/// Each clone keeps its own choice. Every dial of this client starts on it from its first
	/// packet: each Happy Eyeballs attempt, each redial, and each dial a GOAWAY sends it on.
	/// Does nothing to qmux dials (WebSocket, `tcp://`, `tls://`, `unix://`), which have no
	/// congestion control of their own.
	pub fn with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self {
		if let Some(quic) = &mut self.quic {
			quic.transport.congestion = congestion.into();
		}
		self
	}

	/// Override whether this client redials after a session drop.
	///
	/// Defaults to true. Each clone can choose its own reconnect policy.
	pub fn with_reconnect(mut self, reconnect: bool) -> Self {
		if reconnect {
			self.policy.mode = self.redial;
		} else {
			self.policy.mode = moq_net::reconnect::Mode::Once;
		}
		self
	}

	/// Choose how a live connection reacts when [`Connection::set_addrs`](crate::Connection::set_addrs)
	/// replaces its addresses. Defaults to [`TargetSwitch::Keep`](moq_net::reconnect::TargetSwitch::Keep),
	/// which moves it only once its own address is gone.
	pub fn with_target_switch(mut self, switch: moq_net::reconnect::TargetSwitch) -> Self {
		self.target_switch = switch;
		self
	}

	/// Choose what a GOAWAY naming no URI does. Defaults to [`Restart::Redial`].
	pub fn with_restart(mut self, restart: Restart) -> Self {
		if let moq_net::reconnect::Mode::Redial { backoff, goaway, .. } = self.redial {
			self.redial = moq_net::reconnect::Mode::Redial {
				backoff,
				goaway,
				restart,
			};
			if matches!(self.policy.mode, moq_net::reconnect::Mode::Redial { .. }) {
				self.policy.mode = self.redial;
			}
		}
		self
	}

	/// Run each session over a [`link`](crate::link) that carries `services` beside it, to every peer
	/// that takes links.
	///
	/// Any other gets the session alone, by the newest version both ends speak. What the origins and
	/// tokens given here allow holds over either.
	#[cfg(feature = "_kixel")]
	pub fn with_link(mut self, services: crate::link::Services) -> Self {
		self.link = Some(services);
		self
	}

	/// Open a connection to the given peer; await the [`Connecting`] for the [`Connection`](crate::Connection)
	/// once the first session is established, or its error.
	///
	/// A background task dials, completes the MoQ handshake, and (by default) redials with
	/// exponential backoff whenever an established session drops. Wait for the loop to stop
	/// with [`Connection::closed`](crate::Connection::closed); drop the last clone to stop it. Disable the redialing
	/// with [`Self::with_reconnect`] for a one-shot dial.
	///
	/// Takes a [`Url`] for the usual case of a peer at a known address. Pass
	/// [`Addrs`] instead when the same peer has several candidate addresses and
	/// only some of them route from here; each attempt walks them in order and
	/// keeps the first that connects.
	pub fn connect(&self, addrs: impl Into<Addrs>) -> Connecting {
		Connecting::new(self.clone(), addrs.into())
	}

	/// Reach a peer for a [`link`](crate::link), which starts once the caller says who it is.
	///
	/// Tries `addrs` in order, each within the connect timeout, and keeps the first that answers.
	/// One dial: nothing redials a link that closes, or takes it elsewhere when the peer leaves.
	/// The tokens, origins, and statistics of [`Self::connect`] are MoQ's and have no part in it.
	#[cfg(feature = "_kixel")]
	pub async fn link(
		&self,
		addrs: impl Into<Addrs>,
		config: crate::link::Config,
	) -> crate::Result<crate::link::Dialed> {
		let addrs = addrs.into();
		let offer = Offer {
			alpns: LINKS,
			link: true,
			// QUIC and QMux are set up with the same.
			initial_window: config.window(self.qmux.limits.receive_window),
		};
		crate::runtime::scope(async move {
			let mut failed = None;
			for addr in addrs.as_slice() {
				match self.reach_link(offer, addr).await {
					Ok(dialed) => return Ok(dialed),
					Err(err) => {
						tracing::debug!(%err, peer = %crate::connect::Endpoint(addr.url()), "failed to reach a peer for a link");
						failed = Some(err);
					}
				}
			}
			Err(failed.unwrap_or(Error::ConnectFailed))
		})
		.await
	}

	/// Reach one address for a link within the connect timeout.
	#[cfg(feature = "_kixel")]
	async fn reach_link(&self, offer: Offer<'_>, addr: &crate::connect::Addr) -> crate::Result<crate::link::Dialed> {
		self.dialable(addr.url())?;
		let record = Record::default();
		// Boxed for the same reason as `dial`'s.
		let reach = Box::pin(self.reach(offer, addr.clone(), &record));
		let (transport, reached) = match self.policy.timeout {
			None => reach.await?,
			Some(timeout) => match kio::clock::timeout(timeout, reach).await {
				Ok(reached) => reached?,
				Err(_) => {
					return Err(match record.take() {
						failures if failures.is_empty() => Error::ConnectTimeout(timeout),
						failures => Error::ConnectTimeoutFailures { timeout, failures },
					});
				}
			},
		};
		let url = addr.url().clone();
		tracing::info!(peer = %crate::connect::Endpoint(&url), %transport, "reached a peer for a link");
		Ok(crate::link::Dialed {
			session: reached.session.into(),
			authority: crate::link::authority(&url, transport, self.tls_host_name.as_deref()),
			identity: self.identity(reached.chain.clone()),
			chain: reached.chain,
			transport,
			url,
		})
	}

	/// Whether this client can ever dial `url`, decided from its scheme and the transports
	/// and certificate it was built with, not from a failed dial.
	///
	/// [`Self::connect`] fails an attempt with the same error, which never succeeds on retry.
	/// Check a configured peer here to refuse it up front rather than redial it forever.
	pub fn dialable(&self, url: &Url) -> crate::Result<()> {
		let quic = self.quic.as_ref().is_some_and(|quic| !quic.is_closed());
		#[cfg(feature = "test-support")]
		if self.quic.as_ref().is_some_and(crate::quic::Client::is_simulated) {
			return Transports::Host { quic }.dialable(url, self.client_cert);
		}
		#[cfg(test)]
		if self.dialer.is_some() {
			return Transports::Network.dialable(url, self.client_cert);
		}
		#[cfg(feature = "test-support")]
		if self.network.is_some() {
			return Transports::Network.dialable(url, self.client_cert);
		}
		Transports::Sockets {
			quic,
			websocket: self.websocket.resolve().enabled,
		}
		.dialable(url, self.client_cert)
	}

	/// The QUIC endpoint, or why there is none.
	fn quic(&self) -> crate::Result<&crate::quic::Client> {
		self.quic.as_ref().ok_or_else(missing_quic_suite)
	}

	pub(crate) fn fresh_port(&mut self) -> crate::Result<()> {
		if let Some(quic) = &mut self.quic {
			quic.fresh_port()?;
		}
		Ok(())
	}

	/// Move every QUIC connection this client dialed to a new UDP socket on `bind`, keeping each
	/// session live, and dial from there from now on.
	///
	/// Call this when the device changes networks, which `moq-tokio` does not watch for. Each
	/// connection tells its server at once that it moved. Without the call, a client on the default
	/// wildcard bind follows the change only once it next sends, so one that just receives stalls
	/// for up to a [`ping_interval`](crate::quic::Config::ping_interval), and a client bound to an
	/// address the device lost stays there until it times out, and redials from there too.
	///
	/// `bind` is as in [`connect::Config::bind`](crate::connect::Config::bind): port 0 takes a free
	/// port, and `[::]:0` leaves the source address to the OS. A client bound to IPv6, as by
	/// default, takes an IPv4 address too, but one bound to IPv4 refuses a concrete IPv6 address,
	/// which reaches none of its peers. A connection is lost if `bind` can't reach its server.
	///
	/// Clones share their dials, so this moves theirs too. Prefer port 0: the old socket still holds
	/// its port, and a clone redialing after a failure may run on a socket of its own, which needs
	/// another. WebSocket, TCP, and UDS sessions never move.
	///
	/// Fails if `bind` can't be bound, the client is closed or has no QUIC, or it dials from a
	/// server's listener ([`Dialer`](crate::quic::Dialer)). Every connection then keeps the socket
	/// it has.
	pub fn rebind(&self, bind: std::net::SocketAddr) -> crate::Result<()> {
		Ok(self.quic()?.rebind(bind)?)
	}

	/// Close every QUIC connection this client dialed now; await the returned future to wait
	/// until each peer has been sent the close.
	///
	/// The close is issued by this call, not on the future's first poll, so it is each
	/// connection's first close even when a dropped session's own close would otherwise run
	/// before the future is polled.
	///
	/// Clones share their dials, so this closes theirs too, including fresh sockets
	/// opened after failed dials. A [`Dialer`](crate::quic::Dialer) leaves the server's
	/// listener and connections from other clients open. Dropping the connections
	/// only queues the close, which nothing sends once the runtime stops: a process
	/// that exits without this leaves each peer waiting out its idle timeout.
	///
	/// This closes at once, discarding stream data the peer has not acknowledged yet.
	/// Call [`Connection::close`](crate::Connection::close) on each connection first to deliver it.
	///
	/// Only QUIC is closed. WebSocket, TCP, and UDS sessions end when their
	/// [`Connection`](crate::Connection) is dropped (the kernel closes the socket on exit).
	pub fn close(self) -> impl Future<Output = ()> + Send + 'static {
		let quic = self.quic.map(crate::quic::Client::close);
		async move {
			if let Some(quic) = quic {
				quic.await;
			}
		}
	}

	/// Dial one attempt of a [`Connection`](crate::Connection)'s policy and complete the MoQ handshake,
	/// presenting the URL and credential the attempt carries.
	///
	/// The scheme picks the transport, and `https://` races QUIC against the
	/// WebSocket fallback so a blocked UDP path still connects. The session's
	/// protocol driver is spawned on the current tokio runtime, else the fallback; the session
	/// closes once the last returned handle drops. The policy bounds the attempt: dropping
	/// it cancels whichever arm is still pending, leaving what already failed in `record`.
	pub(crate) async fn dial(
		&self,
		attempt: moq_net::reconnect::Attempt<crate::connect::Addr>,
		record: &Record,
	) -> crate::Result<Dialed> {
		let (addr, moq) = self.attempt(&attempt);
		// The walk already skips such an address; failing here names the cause rather than
		// whichever backend tripped first, and lets `Error::retry` answer that it never works.
		self.dialable(addr.url())?;
		#[cfg(test)]
		if let Some(dialer) = &self.dialer {
			return dialer(addr, moq, record.clone()).await;
		}
		#[cfg(feature = "test-support")]
		if let Some(network) = &self.network {
			let link = network.dial(addr.url().clone(), self.versions.clone()).await?;
			let (session, driver) = moq.connect(moq_net::clock::Instant::now(), link).await?;
			crate::runtime::Spawner::current().spawn(moq_net::clock::run(driver));
			// What the link stands in for: a session the relay labels as QUIC.
			return Ok(Dialed::new(session, crate::Transport::Quic, None));
		}

		// Each compiled backend adds state to this dispatch future. Keep it off the
		// caller's stack so all-feature builds remain safe on standard 2 MiB threads.
		let dialed = Box::pin(self.connect_inner(&moq, addr, record)).await?;
		let version = dialed.session.version().to_string();
		#[cfg(feature = "_kixel")]
		let version = dialed.session.link().map_or(version, |_| kixel_net::ALPN.to_owned());
		tracing::info!(%version, transport = %dialed.info.transport, "connected");
		Ok(dialed)
	}

	/// The address an attempt dials, and the MoQ client presenting the attempt's URL and credential.
	fn attempt(
		&self,
		attempt: &moq_net::reconnect::Attempt<crate::connect::Addr>,
	) -> (crate::connect::Addr, moq_net::Client) {
		let moq = attempt.client(&self.moq);
		let url = moq.url().expect("an attempt sets the URL").clone();
		(attempt.target().with_url(url), moq)
	}

	/// Whether a session dialed at `url` over `transport` sits on the WebSocket fallback of
	/// a race QUIC could win, so it should probe QUIC.
	pub(crate) fn on_fallback(&self, url: &Url, transport: crate::Transport) -> bool {
		// Without a QUIC endpoint, WebSocket is the only transport, so nothing would upgrade it.
		self.quic.is_some() && transport == crate::Transport::WebSocket && matches!(url.scheme(), "http" | "https")
	}

	/// Reach one probe of a [`Connection`](crate::Connection)'s policy over QUIC alone, with no WebSocket
	/// fallback to race, returning the MoQ handshake to finish over it.
	///
	/// The handshake waits for the policy to move off the fallback, since the tokens back
	/// one session at a time.
	pub(crate) async fn probe(
		&self,
		attempt: moq_net::reconnect::Attempt<crate::connect::Addr>,
	) -> crate::Result<std::pin::Pin<Box<crate::connection::Handshake>>> {
		let (addr, moq) = self.attempt(&attempt);
		let transport = quic_transport(addr.url());
		#[cfg(test)]
		if let Some(prober) = &self.prober {
			let session = prober(addr).await?;
			return Ok(Box::pin(async move {
				Ok(Dialed::new(
					connect_session(None, &moq, session).await?,
					transport,
					None,
				))
			}));
		}
		// A probe that fails is retried quietly, so nothing reports what it tried.
		let arm = crate::failover::Arm::default();
		let alpns = self.alpns();
		let offer = self.offer(&alpns);
		let reached = (self.quic()?)
			.connect(&self.tls, addr, offer.alpns, offer.initial_window, arm)
			.await?;
		let identity = self.identity(reached.chain);
		let link = self.link.clone();
		Ok(Box::pin(async move {
			let session = connect_session(link.as_ref(), &moq, reached.session).await?;
			Ok(Dialed::new(session, transport, identity).with_watch(reached.watch))
		}))
	}

	/// Dial `addr` with `moq`, which already carries the attempt's URL: each session's transport
	/// says whether its own request URI carries the target or the SETUP has to.
	async fn connect_inner(
		&self,
		moq: &moq_net::Client,
		addr: crate::connect::Addr,
		record: &Record,
	) -> crate::Result<Dialed> {
		let alpns = self.alpns();
		let reached = self.reach(self.offer(&alpns), addr, record).await?;
		self.handshake(moq, reached).await
	}

	/// The application protocols a session can run over, a link's first.
	fn alpns(&self) -> Vec<&'static str> {
		let links = self.link.iter().flat_map(|_| LINKS.iter().copied());
		links.chain(self.versions.alpns()).collect()
	}

	/// What a dial for a session offers, of the `alpns` it can run over.
	fn offer<'a>(&self, alpns: &'a [&'a str]) -> Offer<'a> {
		Offer {
			alpns,
			#[cfg(feature = "_kixel")]
			link: false,
			// QUIC and QMux are set up with the same receive window.
			#[cfg(feature = "_kixel")]
			initial_window: (self.link.as_ref()).and_then(|link| link.window(self.qmux.limits.receive_window)),
			#[cfg(not(feature = "_kixel"))]
			initial_window: None,
		}
	}

	/// Run `moq` over what [`Self::reach`] brought up.
	async fn handshake(
		&self,
		moq: &moq_net::Client,
		(transport, reached): (crate::Transport, Reached<Carrier>),
	) -> crate::Result<Dialed> {
		let identity = self.identity(reached.chain);
		// Over the transport itself, not the enum, which would branch on every poll.
		let session = match reached.session {
			Carrier::Quic(session) => connect_session(self.link.as_ref(), moq, session).await?,
			Carrier::Qmux(session) => connect_session(self.link.as_ref(), moq, session).await?,
		};
		Ok(Dialed::new(session, transport, identity).with_watch(reached.watch))
	}

	/// Bring up a transport to `addr`, over whichever its scheme names. `https://` races QUIC
	/// against the WebSocket fallback, and the loser is cancelled as soon as the winner is up.
	async fn reach(
		&self,
		offer: Offer<'_>,
		addr: crate::connect::Addr,
		record: &Record,
	) -> crate::Result<(crate::Transport, Reached<Carrier>)> {
		let Offer {
			alpns, initial_window, ..
		} = offer;
		let url = addr.url().clone();
		let mut qmux = self.qmux.clone();
		qmux.limits.initial_bidi_window = initial_window;

		// Plain TCP (qmux, no TLS). Explicit opt-in scheme; never raced against
		// QUIC, which can't speak it. Use only on a trusted network.
		if url.scheme() == "tcp" {
			let arm = record.arm(crate::Transport::Tcp);
			let session = crate::tcp::connect(url, alpns, &qmux, self.pace, &arm).await?;
			return Ok((crate::Transport::Tcp, offer.taken(session.into())?.map(Carrier::Qmux)));
		}

		// Qmux over TLS over TCP, for links that need neither QUIC nor a WebSocket.
		if url.scheme() == "tls" {
			let session = crate::tcp::connect_tls(
				url,
				alpns,
				&self.tls,
				self.tls_host_name.as_deref(),
				&qmux,
				self.pace,
				&record.arm(crate::Transport::Tls),
			)
			.await?;
			return Ok((crate::Transport::Tls, offer.taken(session.into())?.map(Carrier::Qmux)));
		}

		// Unix domain socket (qmux, no TLS). Same-host only; the server can
		// authenticate us by uid/gid via SO_PEERCRED.
		#[cfg(unix)]
		if url.scheme() == "unix" {
			let session = crate::unix::connect(url, alpns, &qmux).await?;
			return Ok((crate::Transport::Unix, offer.taken(session.into())?.map(Carrier::Qmux)));
		}

		let dial = self.websocket_dial(alpns, &qmux);

		// A WebSocket URL names its transport. No QUIC backend can dial it, so there is
		// nothing to race and the fallback's answer is the connect's verdict. Without a QUIC
		// endpoint the same holds for an HTTP URL, which skips QUIC's head start.
		if matches!(url.scheme(), "ws" | "wss") || (self.quic.is_none() && matches!(url.scheme(), "http" | "https")) {
			let arm = record.arm(crate::Transport::WebSocket);
			let reached = dial.connect(addr, &arm).await?;
			return Ok((crate::Transport::WebSocket, offer.taken(reached)?.map(Carrier::Qmux)));
		}

		// QUIC first, so its failures lead the report.
		let transport = quic_transport(&url);
		let quic_arm = record.arm(transport);
		let quic_addr = addr.clone();
		let quic = async {
			self.quic()?
				.connect(&self.tls, quic_addr, alpns, initial_window, quic_arm.clone())
				.await
				.map_err(Error::from)
		};

		// A simulated host has no TCP for the fallback to race.
		if self.quic.as_ref().is_some_and(crate::quic::Client::is_simulated) {
			return Ok((transport, offer.taken(quic.await?)?.map(Carrier::Quic)));
		}

		let arms = Arms {
			quic: quic_arm.clone(),
			websocket: record.arm(crate::Transport::WebSocket),
		};
		race(dial, addr, offer, &arms, quic).await
	}

	fn websocket_dial<'a>(&'a self, alpns: &'a [&'a str], session: &'a qmux::Config) -> crate::websocket::Dial<'a> {
		crate::websocket::Dial {
			config: &self.websocket,
			tls: &self.tls,
			host_name: self.tls_host_name.as_deref(),
			alpns,
			session,
			pace: self.pace,
		}
	}

	/// The server a TLS dial reached, from the `chain` its handshake verified.
	fn identity(&self, chain: Option<Vec<CertificateDer<'static>>>) -> Option<crate::tls::PeerIdentity> {
		self.trust.peer(chain?)
	}
}

/// Why a client whose provider can't run QUIC has no QUIC endpoint.
fn missing_quic_suite() -> Error {
	let missing = crate::quic::driver::ConfigError::MissingSuite(rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
	crate::quic::Error::Config(missing).into()
}

/// What a [`Client`] lacks to dial a scheme, in [`Error::Undialable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Missing {
	/// No transport carries the scheme: dial `https://`, `http://`, `moqt://`, `moql://`,
	/// `wss://`, `ws://`, `tls://`, `tcp://`, or, on Unix, `unix://`.
	Transport,
	/// Only QUIC carries it, and this client has no QUIC endpoint: its crypto provider can't
	/// run QUIC, or [`Client::close`] closed it.
	Quic,
	/// Only WebSocket carries it, and `connect.websocket.enabled` turned WebSocket off.
	WebSocket,
	/// QUIC or WebSocket carries it, and this client has neither.
	QuicOrWebSocket,
}

impl std::fmt::Display for Missing {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Transport => "no transport carries it",
			Self::Quic => "it needs QUIC, and this client has no QUIC endpoint",
			Self::WebSocket => "it needs WebSocket, which connect.websocket.enabled turned off",
			Self::QuicOrWebSocket => "it needs QUIC or WebSocket, and this client has neither",
		})
	}
}

/// What a QUIC dial to `url` runs on: WebTransport for `https://` (and the `http://`
/// bootstrap), raw QUIC for `moqt://` and `moql://`.
fn quic_transport(url: &Url) -> crate::Transport {
	match url.scheme() {
		"moqt" | "moql" => crate::Transport::Quic,
		_ => crate::Transport::WebTransport,
	}
}

/// A session [`Client::dial`] brought up.
pub(crate) struct Dialed {
	pub session: moq_net::Session,
	pub info: DialInfo,
}

/// Properties that must switch together when the serving session changes.
#[derive(Clone)]
pub(crate) struct DialInfo {
	pub watch: Option<crate::quic::driver::connection::Watch>,
	/// What the session runs on.
	pub transport: crate::Transport,
	/// The server its TLS handshake verified against the configured trust.
	pub identity: Option<crate::tls::PeerIdentity>,
}

impl Dialed {
	pub(crate) fn new(
		session: moq_net::Session,
		transport: crate::Transport,
		identity: Option<crate::tls::PeerIdentity>,
	) -> Self {
		Self {
			session,
			info: DialInfo {
				transport,
				identity,
				watch: None,
			},
		}
	}

	fn with_watch(mut self, watch: Option<crate::quic::driver::connection::Watch>) -> Self {
		self.info.watch = watch;
		self
	}
}

/// Race the QUIC dial against the WebSocket fallback, cancelling the loser as soon as the winner
/// is up. One that brings up a peer that does not take `offer` loses.
async fn race(
	dial: crate::websocket::Dial<'_>,
	addr: crate::connect::Addr,
	offer: Offer<'_>,
	arms: &Arms,
	quic: impl Future<Output = crate::Result<Reached<crate::quic::web::Session>>>,
) -> crate::Result<(crate::Transport, Reached<Carrier>)> {
	let url = addr.url().clone();
	let answered = std::sync::atomic::AtomicBool::new(false);
	let quic = async {
		let reached = quic.await?;
		answered.store(true, std::sync::atomic::Ordering::Relaxed);
		offer.taken(reached)
	};
	let websocket = async {
		let res = dial.fallback(addr, &arms.websocket).await;
		res.map(|res| offer.taken(res?))
	};
	let won = race_transport_connect(&url, arms, quic, websocket).await;
	if answered.into_inner() {
		// QUIC gets through, so the next dial gives it its head start whatever this one asked for.
		crate::websocket::forget(&url);
	}
	Ok(match won? {
		TransportRace::Quic(quic) => (quic_transport(&url), quic.map(Carrier::Quic)),
		TransportRace::WebSocket(websocket) => (crate::Transport::WebSocket, websocket.map(Carrier::Qmux)),
	})
}

/// What a dial offers the peer.
#[derive(Clone, Copy)]
struct Offer<'a> {
	/// The application protocols, most preferred first.
	alpns: &'a [&'a str],
	/// Only a [`link`](crate::link) will do, so the peer has to pick one of them. A MoQ session may
	/// settle its version in its SETUP instead.
	#[cfg(feature = "_kixel")]
	link: bool,
	/// What each bidirectional stream may receive before anything reads it.
	initial_window: Option<std::num::NonZeroU64>,
}

impl Offer<'_> {
	/// `reached`, unless the peer connected without a protocol it had to pick, as a WebTransport
	/// or QMux server that knows none of them does.
	fn taken<S: moq_net::transport::poll::Session>(&self, reached: Reached<S>) -> crate::Result<Reached<S>> {
		#[cfg(feature = "_kixel")]
		if self.link && !(reached.session.protocol()).is_some_and(|picked| self.alpns.contains(&picked)) {
			return Err(Error::NoLinks);
		}
		Ok(reached)
	}
}

/// The two sessions a dial can bring up.
enum Carrier {
	Quic(crate::quic::web::Session),
	Qmux(qmux::Session),
}

#[cfg(feature = "_kixel")]
impl From<Carrier> for crate::link::Session {
	fn from(carrier: Carrier) -> Self {
		match carrier {
			Carrier::Quic(session) => session.into(),
			Carrier::Qmux(session) => session.into(),
		}
	}
}

/// A transport a dial brought up, and the server certificate chain its TLS handshake
/// verified against the configured trust.
pub(crate) struct Reached<S> {
	pub session: S,
	pub watch: Option<crate::quic::driver::connection::Watch>,
	/// `None` off TLS, or when something other than the configured trust, such as an
	/// `http://` fingerprint fetched over plaintext, verified the chain.
	pub chain: Option<Vec<CertificateDer<'static>>>,
}

impl<S> Reached<S> {
	fn map<T>(self, session: impl FnOnce(S) -> T) -> Reached<T> {
		Reached {
			session: session(self.session),
			watch: self.watch,
			chain: self.chain,
		}
	}
}

impl From<qmux::Session> for Reached<qmux::Session> {
	fn from(session: qmux::Session) -> Self {
		let chain = session.peer_certificates().map(<[_]>::to_vec);
		Self {
			session,
			chain,
			watch: None,
		}
	}
}

/// The arm that won a [`race_transport_connect`]; the other was dropped, cancelling it.
enum TransportRace<Q, W> {
	Quic(Q),
	WebSocket(W),
}

/// Where each side of a [`race_transport_connect`] keeps its failures.
#[derive(Default)]
struct Arms {
	quic: crate::failover::Arm,
	websocket: crate::failover::Arm,
}

/// Race the QUIC dial to `url` against the WebSocket fallback, returning whichever
/// transport comes up first.
///
/// An arm that fails waits in `arms` for the other, so a deadline that ends the race early
/// can still report it.
async fn race_transport_connect<Q, W, QT, WT>(
	url: &Url,
	arms: &Arms,
	quic: Q,
	websocket: W,
) -> crate::Result<TransportRace<QT, WT>>
where
	Q: Future<Output = crate::Result<QT>>,
	W: Future<Output = Option<crate::Result<WT>>>,
{
	let quic = async {
		quic.await
			.inspect(|_| crate::websocket::forget(url))
			.inspect_err(|err| tracing::warn!(%err, "QUIC connection failed"))
	};
	let websocket = async {
		let res = websocket.await?;
		Some(res.inspect_err(|err| tracing::warn!(%err, "WebSocket connection failed")))
	};
	tokio::pin!(quic);
	tokio::pin!(websocket);

	// Until one arm finishes, either may win; once one loses, the other decides.
	let refused = tokio::select! {
		res = &mut quic => {
			match res {
				Ok(session) => return Ok(TransportRace::Quic(session)),
				Err(err) => arms.quic.hold(err),
			}
			return match websocket.await {
				Some(Ok(session)) => Ok(TransportRace::WebSocket(session)),
				Some(Err(err)) => Err(race_error(arms.quic.release(), err)),
				None => Err(arms.quic.release()),
			};
		}
		res = &mut websocket => match res {
			Some(Ok(session)) => return Ok(TransportRace::WebSocket(session)),
			Some(Err(err)) => {
				arms.websocket.hold(err);
				true
			}
			None => false,
		},
	};

	let quic_err = match quic.await {
		Ok(session) => return Ok(TransportRace::Quic(session)),
		Err(err) => err,
	};
	Err(match refused {
		true => race_error(quic_err, arms.websocket.release()),
		false => quic_err,
	})
}

/// Whether a client on a simulated host can dial `scheme`: only QUIC's, without the `http://`
/// bootstrap's fetch over TCP.
#[cfg(feature = "test-support")]
fn simulated_scheme(scheme: &str) -> bool {
	matches!(scheme, "https" | "moqt" | "moql")
}

/// The error for a race both arms lost.
///
/// Auth is terminal only when both arms refused. A WebTransport-only endpoint
/// answers the fallback with 403 while QUIC is still in flight, and reconnect
/// treats is_auth() as terminal, so a mixed pair reports the retryable error.
fn race_error(quic: Error, websocket: Error) -> Error {
	match (quic.is_auth(), websocket.is_auth()) {
		(false, false) => Error::TransportRace {
			quic: std::sync::Arc::new(quic),
			websocket: std::sync::Arc::new(websocket),
		},
		(true, false) => websocket,
		_ => quic,
	}
}

/// What the links that sessions run over carry beside them.
#[cfg(feature = "_kixel")]
type Services = crate::link::Services;
/// Uninhabited without `_kixel`, rather than `cfg`-ing everything that passes it on.
#[cfg(not(feature = "_kixel"))]
#[derive(Clone)]
enum Services {}

async fn connect_session<S>(
	#[cfg_attr(
		not(feature = "_kixel"),
		expect(unused_variables, reason = "nothing runs over a link")
	)]
	link: Option<&Services>,
	client: &moq_net::Client,
	transport: S,
) -> crate::Result<moq_net::Session>
where
	S: Carries,
{
	#[cfg(feature = "_kixel")]
	if let Some(link) = link
		&& moq_net::transport::poll::Session::protocol(&transport) == Some(kixel_net::ALPN)
	{
		return link.start(client, transport.into());
	}
	let (session, driver) = client.connect(moq_net::clock::Instant::now(), transport).await?;
	drive(driver);
	Ok(session)
}

/// Run a session's protocol in the background until it ends.
pub(crate) fn drive(driver: moq_net::Driver) {
	use tracing::Instrument;
	crate::runtime::Spawner::current()
		.spawn(crate::panic::isolate(moq_net::clock::run(driver)).instrument(tracing::Span::current()));
}

#[cfg(test)]
mod links;
#[cfg(test)]
mod timeout;

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::frame::Frame;

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// `none` turns the connect deadline off; a zero one, which used to, is refused.
	#[tokio::test]
	async fn a_zero_connect_timeout_is_refused() {
		let config = crate::connect::Config {
			timeout: Some(std::time::Duration::ZERO.into()),
			..Default::default()
		};
		assert!(matches!(
			config.init(Default::default()),
			Err(Error::ZeroBound("connect.timeout"))
		));
	}

	/// A typed policy replaces the flags, so setting both is refused instead of dropping one.
	#[test]
	fn a_typed_policy_refuses_configured_flags() {
		let url: Url = "moqt://relay.invalid/".parse().unwrap();
		let mut config = Config {
			tls: Some(crate::tls::trusting(crate::tls::Trust::Insecure)),
			..Default::default()
		};
		assert_eq!(config.resolve_tls().unwrap().trust, crate::tls::Trust::Insecure);
		config.connect.tls.root = vec!["ca.pem".into()];
		for refused in [
			config.resolve_tls().map(drop),
			config.dialable(&url),
			config.clone().init().map(drop),
		] {
			assert!(
				matches!(&refused, Err(Error::Tls(err)) if matches!(**err, crate::tls::Error::ConflictingConnect)),
				"{refused:?}"
			);
		}
		config.tls = None;
		let rooted = crate::tls::Trust::Roots {
			roots: vec!["ca.pem".into()],
			system: false,
		};
		assert_eq!(config.resolve_tls().unwrap().trust, rooted);
	}

	/// A client certificate refuses every scheme that can't present it, before dialing.
	#[tokio::test]
	async fn client_cert_refuses_schemes_that_cannot_present_it() {
		let mut tls = crate::tls::Connect::default();
		tls.identity = crate::tls::Identity::generate(["client"]).unwrap().into();
		let config = Config {
			tls: Some(tls),
			..Default::default()
		};
		let mut client = config.init().unwrap().with_reconnect(false);
		let dialed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let record = dialed.clone();
		client.dialer = Some(std::sync::Arc::new(move |addr: crate::connect::Addr, _, _| {
			record.lock().unwrap().push(addr.url().scheme().to_string());
			Box::pin(async { Err(Error::ConnectFailed) })
		}));

		for scheme in ["http", "ws", "tcp", "unix", "https", "wss", "moqt", "moql", "tls"] {
			let url: Url = format!("{scheme}://relay.invalid:443/").parse().unwrap();
			let Err(err) = client.connect(url).await else {
				panic!("{scheme} connected");
			};
			let refused = matches!(err, Error::ClientCertScheme(_));
			assert_eq!(
				refused,
				matches!(scheme, "http" | "ws" | "tcp" | "unix"),
				"{scheme}: {err}"
			);
			let retry = if refused {
				moq_net::Retry::Never
			} else {
				moq_net::Retry::Same
			};
			assert_eq!(err.retry(), retry, "{scheme}: {err}");
		}
		assert_eq!(*dialed.lock().unwrap(), ["https", "wss", "moqt", "moql", "tls"]);
	}

	/// A URL none of the client's transports dials fails before any backend runs, naming the
	/// scheme and what the client lacks, and never works.
	#[tokio::test]
	async fn an_undialable_url_never_works() {
		let mut config = Config::default();
		config.connect.websocket.enabled = Some(false);
		let client = config.clone().init().unwrap().with_reconnect(false);
		for (url, missing) in [
			("wss://relay.invalid/", Missing::WebSocket),
			("ws://relay.invalid/", Missing::WebSocket),
			("ftp://relay.invalid/", Missing::Transport),
			("iroh://relay.invalid/", Missing::Transport),
		] {
			let url: Url = url.parse().unwrap();
			let scheme = url.scheme().to_string();
			let want = Error::Undialable {
				scheme: scheme.clone(),
				missing,
			};
			for result in [config.dialable(&url), client.dialable(&url)] {
				assert_eq!(result.map_err(|err| err.to_string()), Err(want.to_string()));
			}
			let Err(err) = client.connect(url.clone()).await else {
				panic!("{url} connected");
			};
			assert!(
				matches!(&err, Error::Undialable { scheme: s, missing: m } if *s == scheme && *m == missing),
				"{url}: {err}"
			);
			assert!(err.to_string().contains(&format!("{scheme}://")), "{err}");
			assert_eq!(err.retry(), moq_net::Retry::Never, "{url}: {err}");
		}
		// Every scheme a transport carries stays dialable.
		let config = Config::default();
		let client = config.clone().init().unwrap();
		for scheme in ["http", "https", "moqt", "moql", "ws", "wss", "tcp", "tls"] {
			let url: Url = format!("{scheme}://relay.invalid/").parse().unwrap();
			assert!(config.dialable(&url).is_ok(), "{url}");
			assert!(client.dialable(&url).is_ok(), "{url}");
		}
		#[cfg(unix)]
		assert!(client.dialable(&"unix:///tmp/moq.sock".parse().unwrap()).is_ok());
	}

	/// A client with neither QUIC nor WebSocket names both for an HTTP URL.
	#[tokio::test]
	async fn a_closed_quic_endpoint_without_websocket_dials_no_http() {
		let mut config = crate::connect::Config::default();
		config.websocket.enabled = Some(false);
		let client = config.init(Default::default()).unwrap();
		client.clone().close().await;
		for (url, missing) in [
			("https://relay.invalid/", Missing::QuicOrWebSocket),
			("moqt://relay.invalid/", Missing::Quic),
		] {
			let err = client.dialable(&url.parse().unwrap()).unwrap_err();
			assert!(
				matches!(err, Error::Undialable { missing: m, .. } if m == missing),
				"{url}: {err}"
			);
		}
	}

	#[tokio::test]
	async fn fixed_target_preserves_request_and_refuses_redirect() {
		check_fixed_redirect(false, true).await;
	}

	#[tokio::test]
	async fn one_shot_fixed_target_refuses_redirect() {
		check_fixed_redirect(true, true).await;
	}

	#[tokio::test]
	async fn unused_fixed_fallback_does_not_restrict_connected_target() {
		check_fixed_redirect(true, false).await;
	}

	async fn check_fixed_redirect(once: bool, pinned: bool) {
		let mut listen = crate::listen::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			..Default::default()
		};
		listen.tls.generate = vec!["relay.invalid".into()];
		let server = listen.init(Default::default()).unwrap();
		let mut server = server.listen().await.unwrap();
		let peer = server.local_addr().unwrap();
		let origin = crate::origin::spawn();
		let server_origin = origin.clone();
		let accepted = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.unwrap();
			assert_eq!(request.path(), "/room");
			assert_eq!(request.query(), Some("jwt=secret"));
			let session = request.with_publisher(&server_origin).ok().await.unwrap();
			(server, session)
		}));
		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		let client = config
			.init(Default::default())
			.unwrap()
			.with_reconnect(!once)
			.with_publisher(&origin);
		let url: url::Url = format!("https://relay.invalid:{}/room?jwt=secret", peer.port())
			.parse()
			.unwrap();
		let target = crate::connect::Addr::pinned(url.clone(), [peer]).unwrap();
		let targets = if pinned {
			crate::connect::Addrs::new(target)
		} else {
			let mut direct = url.clone();
			direct.set_ip_host(peer.ip()).unwrap();
			crate::connect::Addrs::new(direct).or(target)
		};
		let connection = client.connect(targets);
		let connection = connection.await.unwrap();
		let (_server, server_session) = accepted.await.unwrap();
		let mut redirect = url;
		if !pinned {
			redirect.set_ip_host(peer.ip()).unwrap();
		}
		server_session
			.goaway(moq_net::goaway::Goaway::redirect(redirect.to_string()))
			.unwrap();
		let result = connection.closed().await;
		if pinned {
			assert!(matches!(result, Err(crate::Error::PinnedRedirect)));
			assert_eq!(result.unwrap_err().retry(), moq_net::Retry::Never);
		} else {
			assert!(result.is_ok());
		}
	}

	/// A SETUP token reaches the peer's SETUP with its type and bytes intact, on every
	/// connection, until text tokens replace it.
	#[tokio::test]
	async fn a_token_keeps_its_type_and_bytes() {
		kio::clock::host_time(); // real TCP sockets
		let version: moq_net::Version = "moq-transport-18".parse().unwrap();
		let token = moq_net::setup::Token {
			kind: 16,
			value: vec![0xd8, 0x3d, 0xd2, 0x00, 0xff],
		};

		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.version = vec![version];
		let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
		let addr = listener.tcp_local_addr().unwrap();

		let config = crate::connect::Config {
			version: vec![version],
			..Default::default()
		};
		let client = config
			.init(Default::default())
			.unwrap()
			.with_reconnect(false)
			.with_credentials(token.clone());
		let url: Url = format!("tcp://{addr}/").parse().unwrap();

		for round in 0..2 {
			let connection = client.connect(url.clone());
			let request = listener.accept().await.unwrap();
			assert_eq!(request.token(), Some(&token), "round {round}");
			let _session = request.ok().await.unwrap();
			let _connection = connection.await.unwrap();
		}

		// Text tokens replace it, the first taking its place in SETUP.
		let client = client.with_credentials(vec!["text".parse::<moq_net::auth::Token>().unwrap()]);
		let connection = client.connect(url);
		let request = listener.accept().await.unwrap();
		let text = moq_net::setup::Token {
			kind: moq_net::setup::Token::OUT_OF_BAND,
			value: b"text".to_vec(),
		};
		assert_eq!(request.token(), Some(&text));
		let _session = request.ok().await.unwrap();
		let _connection = connection.await.unwrap();
	}

	/// A parser wrapping the config, since it derives `Args` (a flattened `Parser`
	/// registers an implicit group named after the struct, which collides once two
	/// role configs are flattened together).
	#[derive(usage_rs::Cli)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(settings)]
	struct Cli {
		#[usage(flatten)]
		dial: crate::connect::Peer,
	}

	impl Cli {
		fn dial_from<I, T>(args: I) -> crate::connect::Peer
		where
			I: IntoIterator<Item = T>,
			T: Into<std::ffi::OsString> + Clone,
		{
			let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
			let args: Vec<_> = args.iter().map(std::ffi::OsString::as_os_str).collect();
			Cli::try_parse_from(&args).expect("valid test arguments").dial
		}

		fn config_from<I, T>(args: I) -> crate::connect::Config
		where
			I: IntoIterator<Item = T>,
			T: Into<std::ffi::OsString> + Clone,
		{
			Self::dial_from(args).config
		}
	}

	/// A value loaded from TOML survives re-applying CLI args that omit its flag,
	/// one row per value shape.
	#[test]
	fn test_toml_survives_update_from() {
		let default = format!("{:?}", crate::connect::Peer::default());
		for toml in [
			"tls.insecure = true",
			r#"resolution_delay = "10ms""#,
			r#"tls.fingerprint = ["abcd1234", "ef567890"]"#,
			r#"version = ["moq-lite-02"]"#,
			r#"url = "https://relay.example.com/anon""#,
			r#"bind = "127.0.0.1:1234""#,
			r#"tls.host_name = "example.host""#,
		] {
			let dial: crate::connect::Peer = toml::from_str(toml).unwrap();
			let loaded = format!("{dial:?}");
			assert_ne!(loaded, default, "{toml} must set a value");

			let mut cli = Cli { dial };
			cli.update_from(&[]);
			assert_eq!(format!("{:?}", cli.dial), loaded, "{toml}");
		}
	}

	#[test]
	fn test_cli_disable_verify_flag() {
		let config = Cli::config_from(["test", "--connect-tls-insecure"]);
		assert_eq!(config.tls.insecure, Some(true));
	}

	#[test]
	fn test_cli_disable_verify_explicit_false() {
		let config = Cli::config_from(["test", "--connect-tls-insecure=false"]);
		assert_eq!(config.tls.insecure, Some(false));
	}

	/// A released spelling parses into a hidden field and is never read as a
	/// setting: the canonical field stays unset, and the config reports the
	/// migration instead. Honoring it silently is what this replaced, since a
	/// warning leaves the process running on trust settings it dropped.
	#[test]
	fn deprecated_tls_flags_are_reported_not_applied() {
		let config = Cli::config_from(["test", "--tls-disable-verify=true", "--tls-fingerprint", "abcd1234"]);
		assert_eq!(config.tls.insecure, None);
		assert!(config.tls.fingerprint.is_empty());

		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("--tls-disable-verify -> --connect-tls-insecure"),
			"{reported}"
		);
		assert!(
			reported.contains("--tls-fingerprint -> --connect-tls-fingerprint"),
			"{reported}"
		);
	}

	/// The message has to name the environment variable too. A deployment
	/// configured through the environment never typed the flag, so a line naming
	/// only the flag reads as unrelated to why it stopped booting.
	#[test]
	fn the_migration_names_both_spellings() {
		let config = Cli::config_from(["test", "--client-connect", "https://relay.example.com/anon"]);
		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("--client-connect / MOQ_CLIENT_CONNECT -> --connect / MOQ_CONNECT"),
			"{reported}"
		);
	}

	/// A removed CLI policy points embedders at the per-clone API.
	#[test]
	fn removed_reconnect_names_the_native_policy() {
		let config = Cli::config_from(["test", "--client-reconnect=false"]);
		let reported = config.deprecated().to_string();
		assert!(reported.contains("Client::with_reconnect(bool)"), "{reported}");
		assert!(reported.contains("native API only"), "{reported}");
	}

	/// Building a client is the backstop: a caller that skipped its own check must
	/// not reach a dial that ignored half of what it was given.
	#[test]
	fn building_a_client_refuses_a_released_spelling() {
		let config = Cli::config_from(["test", "--client-connect", "https://relay.example.com/anon"]);
		let Err(err) = crate::client::Config {
			connect: config,
			..Default::default()
		}
		.init() else {
			panic!("building a client must refuse a released spelling");
		};
		assert!(matches!(err, Error::Deprecated(_)), "{err}");
		assert!(err.to_string().contains("--connect / MOQ_CONNECT"), "{err}");
	}

	/// Tokens repeat, keep their order, and are refused when empty.
	#[test]
	fn test_connect_tokens() {
		let dial = Cli::dial_from(["test", "--connect-token", "first", "--connect-token", "second"]);
		let tokens: Vec<&str> = dial.target.tokens.iter().map(moq_net::auth::Token::as_str).collect();
		assert_eq!(tokens, ["first", "second"]);

		let dial: crate::connect::Peer = toml::from_str(r#"tokens = ["first"]"#).unwrap();
		assert_eq!(dial.target.tokens.len(), 1);
		assert!(toml::from_str::<crate::connect::Peer>(r#"tokens = [""]"#).is_err());
	}

	/// A `[connect]` section holds the target and the template side by side, round-trips,
	/// and still refuses a key neither half knows. The template alone refuses the target's keys.
	#[test]
	fn a_dial_section_flattens_target_and_template() {
		let text = r#"
url = "https://relay.example/anon"
tokens = ["first"]
race = "1s"
tls.insecure = true
"#;
		let dial: crate::connect::Peer = toml::from_str(text).expect("parse");
		assert_eq!(
			dial.target.url.as_ref().map(Url::as_str),
			Some("https://relay.example/anon")
		);
		assert_eq!(dial.target.tokens.len(), 1);
		assert_eq!(dial.config.resolve().race, std::time::Duration::from_secs(1));
		assert_eq!(dial.config.tls.insecure, Some(true));

		let round: crate::connect::Peer = toml::from_str(&toml::to_string(&dial).unwrap()).expect("round trip");
		assert_eq!(format!("{round:?}"), format!("{dial:?}"));

		for unknown in ["typo = 1", "tls.typo = true"] {
			assert!(
				toml::from_str::<crate::connect::Peer>(unknown).is_err(),
				"{unknown} should be refused"
			);
		}
		assert!(toml::from_str::<crate::connect::Config>(r#"url = "https://relay.example/""#).is_err());
	}

	#[test]
	fn test_cli_resolution_delay() {
		let config = Cli::config_from(["test", "--connect-resolution-delay", "0s"]);
		assert_eq!(config.resolution_delay, Some(std::time::Duration::ZERO.into()));
		assert_eq!(config.resolve().resolution_delay, std::time::Duration::ZERO);
	}

	#[test]
	fn test_toml_fingerprint_accepts_single_string() {
		let toml = r#"
			tls.fingerprint = "abcd1234"
		"#;

		let config: crate::connect::Config = toml::from_str(toml).unwrap();
		assert_eq!(config.tls.fingerprint, vec!["abcd1234"]);
	}

	#[test]
	fn test_cli_version_help_lists_every_parseable_name() {
		let help = Cli::render_help(Cli::command(), true).expect("long help");
		// Every wire code this crate parses, including the opt-in `-wip` drafts.
		for name in moq_net::Version::ALL.iter().map(|version| version.as_str()) {
			assert!(help.contains(name), "missing {name} from --connect-version help");
		}
	}

	/// A removed TOML policy still parses so it can name the per-clone native API.
	#[test]
	fn test_toml_reconnect_is_reported_as_native_policy() {
		let config: crate::connect::Config = toml::from_str("reconnect = false").unwrap();

		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("reconnect -> Client::with_reconnect(bool)"),
			"{reported}"
		);
		assert!(reported.contains("native API only"), "{reported}");
	}

	/// An explicit canonical bind remains distinguishable from an omitted bind.
	#[test]
	fn test_cli_bind_prefers_canonical() {
		let config = Cli::config_from(["test"]);
		assert_eq!(config.bind, None, "unset means the default");
		assert_eq!(config.resolve().bind, "[::]:0".parse().unwrap());

		let config = Cli::config_from(["test", "--connect-bind", "[::]:0"]);
		assert_eq!(
			config.bind,
			Some("[::]:0".parse().unwrap()),
			"an explicit bind is kept even when it is the default"
		);
	}

	/// Several versions offered at once, which the canonical flag takes by repeating.
	#[test]
	fn test_version_list() {
		let config = Cli::config_from([
			"test",
			"--connect-version",
			"moq-lite-03",
			"--connect-version",
			"moq-lite-02",
		]);
		assert_eq!(
			config.version,
			vec![
				"moq-lite-03".parse::<moq_net::Version>().unwrap(),
				"moq-lite-02".parse::<moq_net::Version>().unwrap()
			]
		);
	}

	#[test]
	fn test_cli_no_version_defaults_to_all() {
		let config = Cli::config_from(["test"]);
		assert!(config.version.is_empty());
		// versions() helper returns all when none specified
		assert_eq!(config.versions().alpns().len(), moq_net::ALPNS.len());
	}

	#[tokio::test]
	async fn race_transport_connect_keeps_websocket_after_quic_auth_error() {
		let quic = async { Err::<usize, _>(crate::ConnectError::Unauthorized.into()) };
		let websocket = async {
			// This only needs to complete later than the immediately ready QUIC auth error.
			tokio::task::yield_now().await;
			Some(Ok(1usize))
		};

		let value = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(value, super::TransportRace::WebSocket(1)));
	}

	#[tokio::test]
	async fn race_transport_connect_keeps_quic_after_websocket_forbidden() {
		let quic = async {
			tokio::task::yield_now().await;
			Ok(3usize)
		};
		let websocket = async { Some(Err::<usize, _>(crate::ConnectError::Forbidden.into())) };

		let value = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(value, super::TransportRace::Quic(3)));
	}

	/// A WebTransport-only endpoint answers the WebSocket fallback with 403 while the
	/// QUIC dial is still in flight. One transport being refused is not the connect's
	/// verdict: QUIC finishes the race and the session comes up.
	///
	/// Inline rather than in `tests/` so each arm dials its own ephemeral port: the
	/// public connect sends the fallback to the QUIC port, which nothing reserves over
	/// TCP as well.
	#[tokio::test]
	async fn websocket_forbidden_does_not_end_a_quic_connect() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};

		let listener = tokio::net::TcpListener::bind("[::]:0").await.unwrap();
		let ws_port = listener.local_addr().unwrap().port();
		let forbid = tokio::spawn(crate::runtime::boxed(async move {
			let (mut stream, _) = listener.accept().await?;
			let mut buf = [0; 1024];
			let _ = stream.read(&mut buf).await?;
			stream
				.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
				.await?;
			Ok::<_, std::io::Error>(())
		}));

		let mut listen = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			..Default::default()
		};
		listen.tls.generate = vec!["localhost".into()];
		let mut server = listen.init(Default::default()).unwrap().listen().await.unwrap();
		let quic_port = server.local_addr().unwrap().port();
		let origin = crate::origin::spawn();
		let accepted = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.expect("no incoming connection");
			request
				.with_publisher(&origin)
				.ok()
				.await
				.map(|session| (server, session))
		}));

		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		// No head start, so the fallback dials while QUIC waits on the 403.
		config.websocket.delay = Some((std::time::Duration::ZERO).into());
		let client = config.init(Default::default()).unwrap();

		// The same race `connect_inner` runs, except the fallback dials its own port,
		// as plain ws:// so the listener above can answer without TLS.
		let quic = client.quic().unwrap().clone();
		let (tls, versions) = (client.tls.clone(), client.versions.clone());
		let quic_addr: crate::connect::Addr = Url::parse(&format!("https://localhost:{quic_port}")).unwrap().into();
		let ws_addr: crate::connect::Addr = Url::parse(&format!("http://localhost:{ws_port}")).unwrap().into();
		// Hold QUIC until the fallback has been refused, so the 403 is always exercised.
		let quic = Box::pin(async move {
			forbid.await.unwrap().expect("fallback listener failed");
			quic.connect(&tls, quic_addr, &versions.alpns(), None, Default::default())
				.await
				.map_err(Error::from)
		});

		let alpns = client.versions.alpns();
		let dial = client.websocket_dial(&alpns, &client.qmux);
		let dialed = kio::clock::timeout(std::time::Duration::from_secs(10), async {
			let reached = race(dial, ws_addr, client.offer(&alpns), &Arms::default(), quic).await?;
			client.handshake(&client.moq, reached).await
		})
		.await
		.expect("client connect timed out")
		.expect("a fallback refused on auth must not end a connect whose QUIC arm succeeds");

		assert_eq!(dialed.info.transport, crate::Transport::WebTransport);
		drop(dialed);
		let (_server, _session) = accepted.await.unwrap().expect("server handshake failed");
	}

	/// QUIC wins while the fallback handshake is held until QUIC connects.
	/// Each transport owns its ephemeral port; this exercises the same race as
	/// connect_inner without depending on which real handshake runs faster.
	#[tracing_test::traced_test]
	#[tokio::test]
	async fn broadcast_race_quic_wins() {
		let pub_origin = crate::origin::spawn();
		let broadcast = pub_origin
			.route("test", moq_net::origin::RouteOptions::default())
			.expect("failed to create broadcast");
		let track = broadcast
			.broadcast()
			.create_track("video", timed())
			.expect("failed to create track");
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
				b"hello".as_ref(),
			))
			.expect("failed to append group");
		group.finish().expect("failed to finish group");

		let ws_listener = crate::websocket::Listener::bind("[::]:0".parse().unwrap())
			.await
			.expect("failed to bind WebSocket listener");
		let ws_port = ws_listener.local_addr().expect("failed to get ws addr").port();
		let (connected, quic_connected) = tokio::sync::oneshot::channel();
		let websocket_handle = tokio::spawn(crate::runtime::boxed(async move {
			quic_connected.await.expect("QUIC connected");
			ws_listener.accept().await
		}));

		let mut server_config = crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			..Default::default()
		};
		server_config.tls.generate = vec!["localhost".into()];
		let server = server_config.init(Default::default()).expect("failed to init server");
		let mut server = server.listen().await.expect("failed to listen");
		let quic_port = server.local_addr().expect("failed to get QUIC addr").port();

		let sub_origin = crate::origin::spawn();
		let sub_consumer = sub_origin.consume();
		let mut announcements = sub_consumer.announced();
		let mut client_config = crate::connect::Config::default();
		client_config.tls.insecure = Some(true);
		// Dial both arms immediately; the fallback handshake is gated by QUIC.
		client_config.websocket.delay = Some((std::time::Duration::ZERO).into());

		let client = client_config.init(Default::default()).expect("failed to init client");
		let quic_addr: crate::connect::Addr = Url::parse(&format!("https://localhost:{quic_port}")).unwrap().into();
		let ws_addr: crate::connect::Addr = Url::parse(&format!("http://localhost:{ws_port}")).unwrap().into();

		// Keep this aligned with the newest default Lite version, as in tests/integration/broadcast.rs.
		let expected_version: moq_net::Version = "moq-lite-07".parse().expect("invalid version");

		let server_handle = tokio::spawn(crate::runtime::boxed(async move {
			let request = server.accept().await.expect("no incoming connection");
			assert_eq!(
				request.transport(),
				crate::Transport::WebTransport,
				"expected the QUIC listener",
			);
			let session = request.with_publisher(&pub_origin).ok().await?;
			assert_eq!(session.version(), expected_version, "server negotiated stale version");
			let _broadcast = broadcast;
			let _track = track;
			let _ = session.closed().await;
			Ok::<_, anyhow::Error>(())
		}));

		let client = client.with_subscriber(sub_origin);
		let dialer = client.clone();
		let quic = Box::pin(async move {
			let quic = dialer.quic().unwrap();
			let session = quic
				.connect(
					&dialer.tls,
					quic_addr,
					&dialer.versions.alpns(),
					None,
					Default::default(),
				)
				.await?;
			connected.send(()).expect("fallback listener alive");
			Ok::<_, crate::Error>(session)
		});
		let alpns = client.versions.alpns();
		let dial = client.websocket_dial(&alpns, &client.qmux);
		let reached = race(dial, ws_addr, client.offer(&alpns), &Arms::default(), quic)
			.await
			.expect("client connect failed");
		let cc = client
			.handshake(&client.moq, reached)
			.await
			.expect("client handshake failed");

		assert_eq!(
			cc.session.version(),
			expected_version,
			"client negotiated stale version"
		);
		websocket_handle.abort();
		let _ = websocket_handle.await;

		let update = match announcements.next().await.expect("origin closed") {
			moq_net::announce::Event::Present(update) => update,
			event => panic!("expected announcement, got {event:?}"),
		};
		assert_eq!(update.prefix.as_str(), "test");
		let broadcast = sub_consumer.request("test", None).await.expect("broadcast resolves");
		let mut track = broadcast
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.expect("subscribe");
		let mut group = track.recv_group().await.expect("receive group").expect("track open");
		let frame = group.read_frame().await.expect("read frame").expect("group open");
		assert_eq!(&frame.payload[..], b"hello");

		drop(cc);
		server_handle
			.await
			.expect("server task panicked")
			.expect("server task failed");
	}

	#[tokio::test]
	async fn race_transport_connect_reports_auth_when_both_refuse() {
		let quic = async { Err::<usize, _>(crate::ConnectError::Unauthorized.into()) };
		let websocket = async { Some(Err::<usize, _>(crate::ConnectError::Forbidden.into())) };

		let Err(err) = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket).await else {
			panic!("the race must fail");
		};
		assert!(err.is_auth(), "unexpected error: {err}");
	}

	#[tokio::test]
	async fn race_transport_connect_reports_quic_error_when_websocket_forbidden() {
		let quic = async {
			tokio::task::yield_now().await;
			Err::<usize, _>(Error::ConnectFailed)
		};
		let websocket = async { Some(Err::<usize, _>(crate::ConnectError::Forbidden.into())) };

		let Err(err) = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket).await else {
			panic!("the race must fail");
		};
		assert!(matches!(err, Error::ConnectFailed), "unexpected error: {err}");
		assert!(!err.is_auth(), "mixed auth/non-auth must stay retryable: {err}");
	}

	#[tokio::test]
	async fn race_transport_connect_keeps_websocket_after_quic_non_auth_error() {
		let quic = async { Err::<usize, _>(Error::ConnectFailed) };
		let websocket = async { Some(Ok(7usize)) };

		let value = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(value, super::TransportRace::WebSocket(7)));
	}

	/// The URL a race unit test dials. Each test runs in its own process under nextest,
	/// so the process-wide [`crate::websocket::won`] memo starts empty.
	fn race_url() -> Url {
		Url::parse("https://race.invalid/").unwrap()
	}

	/// QUIC winning a race clears WebSocket's earlier win, so the next dial gives QUIC
	/// its head start again.
	#[tokio::test(start_paused = true)]
	async fn quic_winning_restores_its_head_start() {
		crate::websocket::remember(&race_url());
		let quic = async { Ok("quic") };
		let (websocket, _dropped) = loser::<Option<crate::Result<&str>>>();

		let won = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(won, super::TransportRace::Quic("quic")));
		assert!(
			!crate::websocket::won(&race_url()),
			"QUIC won, yet the next dial still skips its head start"
		);
	}

	/// A race arm that never finishes, and reports through `dropped` once it is dropped.
	fn loser<T>() -> (
		impl Future<Output = T>,
		tokio::sync::oneshot::Receiver<std::convert::Infallible>,
	) {
		let (alive, dropped) = tokio::sync::oneshot::channel();
		let arm = async move {
			let _alive = alive;
			std::future::pending().await
		};
		(arm, dropped)
	}

	/// WebSocket winning cancels the QUIC dial before the race returns, so no QUIC
	/// session can come up behind the one WebSocket serves.
	#[tokio::test(start_paused = true)]
	async fn websocket_winning_cancels_the_quic_dial() {
		let (quic, mut dropped) = loser::<crate::Result<&str>>();
		let websocket = async { Some(Ok("websocket")) };

		let won = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(won, super::TransportRace::WebSocket("websocket")));
		assert_eq!(
			dropped.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Closed),
			"the QUIC dial outlived WebSocket's win"
		);
	}

	/// QUIC winning cancels the WebSocket dial before the race returns.
	#[tokio::test(start_paused = true)]
	async fn quic_winning_cancels_the_websocket_dial() {
		let quic = async { Ok("quic") };
		let (websocket, mut dropped) = loser::<Option<crate::Result<&str>>>();

		let won = super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket)
			.await
			.unwrap();
		assert!(matches!(won, super::TransportRace::Quic("quic")));
		assert_eq!(
			dropped.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Closed),
			"the WebSocket dial outlived QUIC's win"
		);
	}

	#[tokio::test]
	async fn race_transport_connect_returns_when_quic_transport_connects() {
		let quic = async { Ok("quic") };
		let websocket = std::future::pending::<Option<crate::Result<&str>>>();

		let value = kio::clock::timeout(
			std::time::Duration::from_secs(1),
			super::race_transport_connect(&race_url(), &Arms::default(), quic, websocket),
		)
		.await
		.expect("race waited for WebSocket after QUIC transport connected")
		.unwrap();
		assert!(matches!(value, super::TransportRace::Quic("quic")));
	}

	/// A peer that completes the TCP handshake and then never speaks: both arms give up
	/// on their own handshake timeouts, but an attempt must still end at the connect
	/// timeout when that is shorter. Without the connect timeout this test hangs.
	///
	/// That is what wedged a publisher against a livelocked relay: [`Connection`](crate::Connection) only
	/// re-arms its backoff (and checks its give-up timeout) *between* attempts, so an
	/// attempt that never returns stalls the retry loop for good.
	#[tokio::test]
	async fn connect_times_out_against_a_peer_that_never_speaks() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();

		// Shorter than qmux's handshake timeout, which would otherwise end the attempt first.
		let timeout = std::time::Duration::from_secs(5);
		let mut config = crate::connect::Config {
			timeout: Some((timeout).into()),
			..Default::default()
		};
		config.websocket.delay = Some((std::time::Duration::ZERO).into());
		// Connecting once: this is about one attempt's deadline, which a reconnecting
		// connection would redial past.
		let client = config.init(Default::default()).unwrap().with_reconnect(false);

		// Nothing is listening on UDP, which QUIC can't tell from loss, so both arms are
		// still pending at the deadline and the timeout has no failure to carry.
		let url: Url = format!("https://127.0.0.1:{}/", addr.port()).parse().unwrap();

		let mut connecting = client.connect(url).into_future();
		let _silent = tokio::select! {
			res = &mut connecting => match res {
				Err(err) => panic!("connect failed before the silent peer accepted it: {err}"),
				Ok(_) => panic!("connected before the silent peer accepted it"),
			},
			res = listener.accept() => res.unwrap().0,
		};

		// Freeze only after TCP connected, then advance directly to the deadline. The
		// accepted socket stays in scope and silent until the attempt returns.
		tokio::time::pause();
		tokio::time::advance(timeout).await;

		let err = connecting.await.expect_err("connected to a peer that never spoke");
		assert!(matches!(err, Error::ConnectTimeout(_)), "unexpected error: {err}");
	}
}
