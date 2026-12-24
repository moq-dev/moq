//! [`kixel_net::link`]s over every transport here, for the services that run beside MoQ.
//!
//! [`Client::link`](crate::Client::link) reaches a peer, and a server whose
//! [`Config::link`](crate::server::Config::link) is set takes links on the ports it takes MoQ
//! sessions on, handing both out of [`Listener::accept_peer`](crate::Listener::accept_peer).
//! Either side then has what a credential can be tied to (who was dialed, where, and with which
//! certificate) before it starts the link.
//!
//! A link and a MoQ session are separate connections: the application protocol the transport
//! negotiates, [`kixel_net::ALPN`], tells them apart.

mod session;

pub use session::{Lease, Offset, RecvStream, SendGroup, SendStream, Session, SessionError};

use crate::{
	Transport,
	server::{Incoming, Under},
	tls::PeerIdentity,
};
use kixel_net::transport::{Address, poll};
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

/// The only application protocol a link's transport offers.
pub(crate) const ALPNS: &[&str] = &[kixel_net::ALPN];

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
