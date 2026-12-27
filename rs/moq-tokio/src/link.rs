//! [`kixel_net::link`]s over every transport here, which carry MoQ, tunnels, pushed tracks, or all
//! of them.
//!
//! A [`Client`](crate::Client) built [`with_link`](crate::Client::with_link) runs its MoQ sessions
//! over a link to every peer that takes them, and [`Client::link`](crate::Client::link) reaches one
//! for a link alone. A server whose [`Config::link`](crate::server::Config::link) is set takes links
//! on the ports it takes MoQ sessions on, handing both out of
//! [`Listener::accept_peer`](crate::Listener::accept_peer). Either side of a link alone then has
//! what a credential can be tied to (who was dialed, where, and with which certificate) before it
//! starts the link.
//!
//! The application protocol the transport negotiates, [`kixel_net::ALPN`], tells a link from a
//! session that has the connection to itself.

mod session;

pub use session::{Lease, Offset, RecvStream, SendGroup, SendStream, Session, SessionError};

use crate::{
	Transport,
	server::{Incoming, Under},
	tls::PeerIdentity,
};
use kixel_net::{
	Prefixes, datagram,
	link::{Attach, CloseCode, Control, Service},
	stream::{self, Role, Switch},
	transport::{Address, poll},
};
use moq_net::link::push;
use rustls::pki_types::CertificateDer;
use std::{num::NonZeroU64, task::Poll};
use tracing::Instrument;
use url::Url;

/// A running link, whichever transport is beneath it.
pub type Link = kixel_net::link::Link<Session>;

/// How a transport is set up to carry a link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
	/// What the peer may send on each bidirectional stream before anything reads it, in bytes.
	///
	/// More than [`kixel_net::stream::Limits::initial_window`] lets a few tunnels that nobody reads
	/// hold all of the receive window, and the transport then cuts some to free it. `None` is what
	/// that says for the default limits, so set this with limits of your own. A server cannot tell
	/// links from MoQ sessions in time, so its MoQ sessions start their streams with as much.
	pub initial_window: Option<NonZeroU64>,
}

impl Config {
	/// Let the peer send `window` bytes on each bidirectional stream before anything reads it.
	pub fn with_initial_window(mut self, window: NonZeroU64) -> Self {
		self.initial_window = Some(window);
		self
	}

	/// The same, where the peer may send `connection` bytes in all.
	pub(crate) fn window(&self, connection: Option<NonZeroU64>) -> Option<NonZeroU64> {
		let share = |connection| kixel_net::stream::Limits::default().initial_window(connection);
		self.initial_window.or_else(|| connection.map(share))
	}
}

/// What the links of a [`Client`](crate::Client) carry beside its MoQ sessions; see
/// [`Client::with_link`](crate::Client::with_link).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Services {
	/// 1:1 byte-stream tunnels, or `None` for none.
	pub tunnels: Option<Tunnels>,
	/// 1:1 datagram flows, or `None` for none. A link whose transport carries no datagrams goes
	/// without.
	pub datagrams: Option<Datagrams>,
	/// MoQ Tracks pushed to whoever listens for them, or `None` for none.
	pub push: Option<Push>,
}

impl Services {
	/// Carry `tunnels` too.
	pub fn with_tunnels(mut self, tunnels: Tunnels) -> Self {
		self.tunnels = Some(tunnels);
		self
	}

	/// Carry `datagrams` too, whose peer may dial and accept wherever that of any
	/// [`tunnels`](Self::tunnels) may: a grant does not tell the two apart, so one link refuses to
	/// start with both unless they say the same.
	pub fn with_datagrams(mut self, datagrams: Datagrams) -> Self {
		self.datagrams = Some(datagrams);
		self
	}

	/// Where the peer may dial and accept, for either service.
	fn rights(&self) -> Result<Option<(&Prefixes, &Prefixes)>, stream::Error> {
		let tunnels = self.tunnels.as_ref().map(|tunnels| (&tunnels.dial, &tunnels.accept));
		let datagrams = (self.datagrams.as_ref()).map(|datagrams| (&datagrams.dial, &datagrams.accept));
		match (tunnels, datagrams) {
			(Some(tunnels), Some(datagrams)) if tunnels != datagrams => Err(stream::Error::Invalid(
				"tunnels and datagrams that let the peer dial or accept at different paths",
			)),
			(tunnels, datagrams) => Ok(tunnels.or(datagrams)),
		}
	}

	/// Carry `push` too.
	pub fn with_push(mut self, push: Push) -> Self {
		self.push = Some(push);
		self
	}

	/// What a peer that may send `connection` bytes in all may send on each bidirectional stream
	/// before anything reads it.
	pub(crate) fn window(&self, connection: Option<NonZeroU64>) -> Option<NonZeroU64> {
		let tunnels = self.tunnels.as_ref()?;
		Some(tunnels.config.limits.initial_window(connection?))
	}

	/// Run what `moq` would over a connection, and these beside it, on a link over `session`, to the
	/// server at the URL `moq` names.
	pub(crate) fn start(&self, moq: &moq_net::Client, session: Session) -> crate::Result<moq_net::Session> {
		let service = moq_net::link::Service::from(moq.clone());
		let mut config = service.config()?;
		if let Some(url) = moq.url()
			&& poll::Session::address(&session) == Address::Setup
		{
			config.path = moq_net::setup::target(url);
		}
		if let Some(tunnels) = &self.tunnels {
			config = tunnels.attach(config);
		}
		let datagrams = (self.datagrams.as_ref()).filter(|_| poll::Session::max_datagram_size(&session) > 0);
		if let Some(datagrams) = datagrams {
			config = datagrams.attach(config);
		}
		if let Some((dial, accept)) = self.rights()? {
			let grant = config.grant.get_or_insert_default();
			grant.dial = dial.clone();
			grant.accept = accept.clone();
		}
		if let Some(push) = &self.push {
			config = push.attach(config);
			let grant = config.grant.get_or_insert_default();
			grant.push = push.push.clone();
			grant.listen = push.listen.clone();
		}

		let _runtime = crate::runtime::enter();
		let now = kio::clock::now();
		let (link, driver) = kixel_net::link::connect(session, config, now)?;
		// All of it is there before the peer is heard, whose claims are dialed through at once.
		let tunnels = self.tunnels.as_ref().map(|tunnels| tunnels.start(&link, now));
		let tunnels = tunnels.transpose()?;
		let datagrams = datagrams.map(|datagrams| datagrams.start(&link)).transpose()?;
		let push = self.push.as_ref().map(|push| push.start(&link, now)).transpose()?;
		let (moq, moq_driver) = service.start(&link, now)?;
		run(driver, None);
		crate::client::drive(moq_driver);
		if let Some(tunnels) = tunnels {
			carry(tunnels.run(), link.control());
		}
		if let Some(datagrams) = datagrams {
			carry(datagrams.run(), link.control());
		}
		if let Some(push) = push {
			carry(push.run(), link.control());
		}
		Ok(moq)
	}
}

/// The 1:1 tunnels a link carries, by the [`kixel_net::stream`] service.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Tunnels {
	/// Connects them to every other this end carries, dials, or accepts.
	pub switch: Switch,
	/// How the link shares what it knows, over the [`switch`](Self::switch)'s own node.
	pub attach: Attach,
	/// What the two ends are to each other, and how much one tunnel may hold.
	pub config: stream::Config,
	/// Where the peer of a link this end dials may dial, below its [root](Attach::with_root).
	pub dial: Prefixes,
	/// Where the peer of a link this end dials may accept, as for [`dial`](Self::dial).
	pub accept: Prefixes,
}

impl Tunnels {
	/// Carry them through `switch` as `config` says, letting the peer dial and accept nowhere.
	pub fn new(switch: Switch, config: stream::Config) -> Self {
		Self {
			attach: Attach::new(switch.node().clone()),
			switch,
			config,
			dial: Prefixes::default(),
			accept: Prefixes::default(),
		}
	}

	/// Replace how the link shares what it knows, which must be over the switch's own node.
	pub fn with_attach(mut self, attach: Attach) -> Self {
		self.attach = attach;
		self
	}

	/// Let the peer of a link this end dials dial tunnels at or below `prefixes`.
	pub fn with_dial(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.dial = prefixes.into();
		self
	}

	/// Let the peer of a link this end dials accept tunnels at or below `prefixes`.
	pub fn with_accept(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.accept = prefixes.into();
		self
	}

	/// Have a link that runs as `config` says carry them too, once [started](Self::start).
	pub fn attach(&self, config: kixel_net::link::Config) -> kixel_net::link::Config {
		config.with_service(Service::Stream, self.attach.clone())
	}

	/// Carry them over `link`, whose config they were [attached](Self::attach) to, while the driver
	/// runs.
	pub fn start<S: poll::Session>(
		&self,
		link: &kixel_net::link::Link<S>,
		now: kio::clock::Instant,
	) -> crate::Result<stream::Driver<S>> {
		let service = (link.service(Service::Stream)).ok_or(kixel_net::link::Error::NotSupported)?;
		let (_, driver) = self.switch.attach(&service, self.config.clone(), now)?;
		Ok(driver)
	}
}

/// The 1:1 datagram flows a link carries, by the [`kixel_net::datagram`] service.
///
/// Only a transport that carries datagrams takes them: [`attach`](Self::attach) them to no other.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Datagrams {
	/// Connects them to every other this end carries, dials, or accepts.
	pub switch: datagram::Switch,
	/// How the link shares what it knows, over the [`switch`](Self::switch)'s own node.
	pub attach: Attach,
	/// What the two ends are to each other, and how much one flow may hold.
	pub config: datagram::Config,
	/// Where the peer of a link this end dials may dial, below its [root](Attach::with_root).
	pub dial: Prefixes,
	/// Where the peer of a link this end dials may accept, as for [`dial`](Self::dial).
	pub accept: Prefixes,
}

impl Datagrams {
	/// Carry them through `switch` as `config` says, letting the peer dial and accept nowhere.
	pub fn new(switch: datagram::Switch, config: datagram::Config) -> Self {
		Self {
			attach: Attach::new(switch.node().clone()),
			switch,
			config,
			dial: Prefixes::default(),
			accept: Prefixes::default(),
		}
	}

	/// Replace how the link shares what it knows, which must be over the switch's own node.
	pub fn with_attach(mut self, attach: Attach) -> Self {
		self.attach = attach;
		self
	}

	/// Let the peer of a link this end dials dial flows at or below `prefixes`.
	pub fn with_dial(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.dial = prefixes.into();
		self
	}

	/// Let the peer of a link this end dials accept flows at or below `prefixes`.
	pub fn with_accept(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.accept = prefixes.into();
		self
	}

	/// Have a link that runs as `config` says carry them too, once [started](Self::start).
	pub fn attach(&self, config: kixel_net::link::Config) -> kixel_net::link::Config {
		config.with_service(Service::Datagram, self.attach.clone())
	}

	/// Carry them over `link`, whose config they were [attached](Self::attach) to, while the driver
	/// runs.
	pub fn start<S: poll::Session>(&self, link: &kixel_net::link::Link<S>) -> crate::Result<datagram::Driver<S>> {
		let service = (link.service(Service::Datagram)).ok_or(kixel_net::link::Error::NotSupported)?;
		let (_, driver) = self.switch.attach(&service, self.config.clone())?;
		Ok(driver)
	}
}

/// The tracks a link carries by the [`push`] service: whoever has one pushes it to whoever listens at
/// its path, rather than waiting to be subscribed to.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Push {
	/// Connects every track this end publishes, listens for, or passes on.
	pub switch: push::Switch,
	/// How the link shares what it knows, over the [`switch`](Self::switch)'s own node.
	pub attach: Attach,
	/// What the two ends are to each other, which decides who says who publishes.
	pub role: Role,
	/// How much the peer may have under way.
	pub limits: push::Limits,
	/// Where the peer of a link this end dials may push tracks, below its
	/// [root](Attach::with_root).
	pub push: Prefixes,
	/// Where the peer of a link this end dials may listen for tracks, as for [`push`](Self::push).
	pub listen: Prefixes,
}

impl Push {
	/// Carry them through `switch` as `role` says, within `limits`, letting the peer push and listen
	/// nowhere.
	pub fn new(switch: push::Switch, role: Role, limits: push::Limits) -> Self {
		Self {
			attach: Attach::new(switch.node().clone()),
			switch,
			role,
			limits,
			push: Prefixes::default(),
			listen: Prefixes::default(),
		}
	}

	/// Replace how the link shares what it knows, which must be over the switch's own node.
	pub fn with_attach(mut self, attach: Attach) -> Self {
		self.attach = attach;
		self
	}

	/// Let the peer of a link this end dials push tracks at or below `prefixes`.
	pub fn with_push(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.push = prefixes.into();
		self
	}

	/// Let the peer of a link this end dials listen for tracks at or below `prefixes`.
	pub fn with_listen(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.listen = prefixes.into();
		self
	}

	/// Have a link that runs as `config` says carry them too, once [started](Self::start).
	pub fn attach(&self, config: kixel_net::link::Config) -> kixel_net::link::Config {
		config.with_service(Service::MoqPush, self.attach.clone())
	}

	/// Carry them over `link`, whose config they were [attached](Self::attach) to, while the driver
	/// runs.
	pub fn start<S: poll::Boxable>(
		&self,
		link: &kixel_net::link::Link<S>,
		now: kio::clock::Instant,
	) -> crate::Result<push::Driver> {
		let (_, driver) = self.switch.attach(link, self.role.clone(), self.limits, now)?;
		Ok(driver)
	}
}

/// Run a service of a link in the background until the link closes, which a panic does.
fn carry(service: impl Future<Output = ()> + Send + 'static, link: Control) {
	crate::runtime::Spawner::current().spawn(
		async move {
			if crate::panic::isolate(service).await.is_none() {
				link.close(CloseCode::INTERNAL_ERROR, "panicked");
			}
		}
		.instrument(tracing::Span::current()),
	);
}

/// A peer reached for a link, which has yet to start.
///
/// Dropping it closes the connection.
#[must_use = "the connection closes unless a link starts on it"]
pub struct Dialed {
	pub(crate) session: Session,
	pub(crate) url: Url,
	pub(crate) transport: Transport,
	pub(crate) authority: Option<String>,
	pub(crate) chain: Option<Vec<CertificateDer<'static>>>,
	pub(crate) identity: Option<PeerIdentity>,
}

impl std::fmt::Debug for Dialed {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Dialed")
			.field("url", &crate::RedactedUrl::new(&self.url).to_string())
			.field("transport", &self.transport)
			.finish_non_exhaustive()
	}
}

impl Dialed {
	/// The network transport beneath.
	pub fn transport(&self) -> Transport {
		self.transport
	}

	/// The URL dialed, of those the peer was said to be at.
	pub fn url(&self) -> &Url {
		&self.url
	}

	/// The host the server was asked for, as it sees it in [`Request::authority`].
	pub fn authority(&self) -> Option<&str> {
		self.authority.as_deref()
	}

	/// The path the server is asked for, as it sees it in [`Request::path`].
	pub fn path(&self) -> String {
		match poll::Session::address(&self.session) {
			Address::Uri => root(self.url.path()).to_owned(),
			Address::Setup => {
				let target = moq_net::setup::target(&self.url).unwrap_or_default();
				let path = target.split_once('?').map_or(&*target, |(path, _)| path);
				root(path).to_owned()
			}
		}
	}

	/// The certificate the server proved it holds, which it sees in [`Request::certificate`].
	///
	/// `None` without TLS, and when only the plaintext fetch of an `http://` dial vouches for it.
	pub fn certificate(&self) -> Option<&CertificateDer<'static>> {
		self.chain.as_ref()?.first()
	}

	/// The server its certificate names, once the configured trust verified it.
	pub fn identity(&self) -> Option<&PeerIdentity> {
		self.identity.as_ref()
	}

	/// Run the client end of a link on the connection, as `config` says.
	///
	/// It names the path of the URL dialed unless `config` names another. Returns at once, and the
	/// first streams opened leave with the client's SETUP. The link closes once its last handle
	/// drops.
	pub fn start(self, mut config: kixel_net::link::Config) -> crate::Result<Link> {
		if config.path.is_none() && poll::Session::address(&self.session) == Address::Setup {
			config.path = moq_net::setup::target(&self.url);
		}
		let _runtime = crate::runtime::enter();
		let (link, driver) = kixel_net::link::connect(self.session, config, kio::clock::now())?;
		run(driver, None);
		Ok(link)
	}
}

/// The host a server learns `url` asked for over `transport`: the request's own where it carries
/// one, else the TLS server name, which is `name` if that overrides the URL's and never an IP.
pub(crate) fn authority(url: &Url, transport: Transport, name: Option<&str>) -> Option<String> {
	match transport {
		Transport::WebTransport | Transport::WebSocket => url.host_str().map(str::to_owned),
		Transport::Quic | Transport::Tls => match (name, url.host()?) {
			(Some(name), _) => name.parse::<std::net::IpAddr>().is_err().then(|| name.to_owned()),
			(None, url::Host::Domain(name)) => name.parse::<std::net::IpAddr>().is_err().then(|| name.to_owned()),
			(None, _) => None,
		},
		Transport::Tcp | Transport::Unix => None,
	}
}

/// The root path is no path.
fn root(path: &str) -> &str {
	if path == "/" { "" } else { path }
}

/// A client asking for a link, whose SETUP awaits an answer.
///
/// Dropping it closes the connection.
#[must_use = "the connection closes unless a link starts on it"]
pub struct Request {
	incoming: Incoming,
	under: Under,
	/// Boxed for size: it holds what the link's streams said so far.
	inner: Box<kixel_net::link::Request<Session>>,
	limits: kuic::Limits,
	/// Fires when the whole accept must be over.
	expiry: Option<kio::clock::Sleep>,
}

impl std::fmt::Debug for Request {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Request")
			.field("transport", &self.incoming.transport)
			.field("peer", self.inner.peer())
			.finish_non_exhaustive()
	}
}

impl Request {
	/// Read SETUP on `session` by the accept deadline. `window` opens once the link starts.
	pub(crate) async fn accept(
		session: Session,
		under: Under,
		window: Option<NonZeroU64>,
		incoming: Incoming,
	) -> crate::Result<Self> {
		let mut accept = kixel_net::link::Accept::new(session);
		let inner = crate::server::within(incoming.deadline, accept.request()).await?;
		let mut limits = kuic::Limits::default();
		limits.receive_window = window;
		Ok(Self {
			expiry: incoming.deadline.map(kio::clock::sleep_until),
			incoming,
			under,
			inner: Box::new(inner),
			limits,
		})
	}

	/// The network transport beneath.
	pub fn transport(&self) -> Transport {
		self.incoming.transport
	}

	/// The request URL, for WebTransport and WebSocket.
	pub fn url(&self) -> Option<&Url> {
		self.incoming.url.as_ref()
	}

	/// The host the client dialed, if it said. Nothing proves it.
	///
	/// The TLS server name over raw QUIC and `tls://`, where dialing an IP sends none.
	pub fn authority(&self) -> Option<&str> {
		self.incoming.authority.as_deref()
	}

	/// The path the client asks for, empty for the root, over any transport.
	pub fn path(&self) -> &str {
		match &self.incoming.url {
			Some(url) => root(url.path()),
			None => root(self.target().split_once('?').map_or(self.target(), |(path, _)| path)),
		}
	}

	/// The query the client asks with, encoded and without the `?`.
	///
	/// It can hold a credential, so avoid logging it.
	pub fn query(&self) -> Option<&str> {
		match &self.incoming.url {
			Some(url) => url.query(),
			None => self.target().split_once('?').map(|(_, query)| query),
		}
	}

	fn target(&self) -> &str {
		self.inner.path().unwrap_or_default()
	}

	/// The addresses, server name, and protocol the transport saw.
	pub fn link(&self) -> &crate::server::Link {
		&self.incoming.link
	}

	/// The certificate the client was served, which it sees in [`Dialed::certificate`].
	///
	/// `None` without TLS here, such as behind an HTTP server's WebSocket upgrade, or when a
	/// [resolver](crate::tls::Listen::resolver) picks certificates. A reload while the TLS
	/// handshake runs may leave it naming the newer one.
	pub fn certificate(&self) -> Option<&CertificateDer<'static>> {
		self.incoming.certificate.as_ref()
	}

	/// The client certificate the TLS handshake accepted, if any; see
	/// [`server::Request::peer_identity`](crate::server::Request::peer_identity).
	pub fn peer_identity(&self) -> Option<PeerIdentity> {
		self.incoming.identity.clone()
	}

	/// What the client's SETUP says of it, its credential included.
	pub fn peer(&self) -> &kixel_net::link::Peer {
		self.inner.peer()
	}

	/// Set the limits [`Self::ok`] applies, replacing any set before. See
	/// [`server::Request::with_quic_limits`](crate::server::Request::with_quic_limits).
	pub fn with_quic_limits(mut self, limits: kuic::Limits) -> Result<Self, kuic::LimitsError> {
		limits.validate()?;
		let window = self.limits.receive_window;
		self.limits = limits;
		self.limits.receive_window = limits.receive_window.or(window);
		Ok(self)
	}

	/// See [`server::Request::quic_limits`](crate::server::Request::quic_limits).
	pub fn quic_limits(&self) -> Option<crate::server::QuicLimits> {
		self.under.quic_limits()
	}

	/// See [`server::Request::remote_addr_handle`](crate::server::Request::remote_addr_handle).
	pub fn remote_addr_handle(&self) -> Option<crate::server::RemoteAddr> {
		self.under.remote_addr_handle()
	}

	/// See [`server::Request::qmux_pacer`](crate::server::Request::qmux_pacer).
	pub fn qmux_pacer(&self) -> Option<crate::server::QmuxPacer> {
		self.under.qmux_pacer()
	}

	/// Ready once the accept deadline passed; never, without a deadline. The request must be
	/// refused or dropped then, so that a client cannot hold its connection open behind a decision
	/// that never comes.
	#[kio::wrapper]
	pub fn poll_expired(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let _runtime = crate::runtime::enter();
		match &mut self.expiry {
			Some(expiry) => waiter.poll_future(std::pin::Pin::new(expiry)),
			None => Poll::Pending,
		}
	}

	/// Run the server end of a link on the connection, as `config` says.
	///
	/// The link closes once its last handle drops.
	pub fn ok(self, config: kixel_net::link::Config) -> crate::Result<Link> {
		let _runtime = crate::runtime::enter();
		self.under.set_limits(self.limits)?;
		let (link, driver) = self.inner.ok(config, kio::clock::now())?;
		run(driver, Some(self.incoming.active));
		Ok(link)
	}

	/// Turn the client away.
	pub fn refuse(self, refusal: kixel_net::link::Refusal) {
		self.inner.refuse(refusal);
	}
}

/// Drive a link in the background until it closes, counted by `active` until then.
fn run(driver: kixel_net::link::Driver<Session>, active: Option<kuic_sock::admission::Admitted>) {
	crate::runtime::Spawner::current().spawn(
		async move {
			let _active = active;
			// A panic drops the driver, which closes the link.
			if let Some(err) = crate::panic::isolate(driver.run()).await {
				tracing::debug!(%err, "link closed");
			}
		}
		.instrument(tracing::Span::current()),
	);
}

#[cfg(test)]
mod tests;
