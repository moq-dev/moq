//! The sessions a [`Connection`](crate::Connection) serves, whatever transport carries them.

use anyhow::Context;

use crate::{
	auth,
	cluster::{Carries, Scoped},
	connection::Session,
	kixel::Terms,
};

/// A session accepted on any moq-net transport, its SETUP awaiting the relay's reply.
///
/// The auth decider sees the path, query, token, and role the SETUP carried, so the
/// client must send its path in-band.
pub struct Accepted {
	handshake: moq_net::server::Handshake,
	transport: moq_auth::Transport,
	identity: Option<String>,
}

impl Accepted {
	/// Wraps `handshake`, reported to the auth decider as arriving over `transport`.
	pub fn new(handshake: moq_net::server::Handshake, transport: moq_auth::Transport) -> Self {
		Self {
			handshake,
			transport,
			identity: None,
		}
	}

	/// Reports `identity`, the peer the transport's own handshake verified, to the decider
	/// as [`moq_auth::Request::identity`]. The relay's own listeners verify no such peer.
	#[cfg(feature = "test-support")]
	pub fn with_identity(mut self, identity: impl Into<String>) -> Self {
		self.identity = Some(identity.into());
		self
	}
}

/// A session whose client awaits the relay's answer: what a [`Connection`](crate::Connection)
/// needs from its request. Native requests, io_uring workers' requests, and bare handshakes
/// from embedders or tests, of either protocol.
pub(crate) trait Incoming: Sized {
	/// What the session carries, which its grant has to allow some of.
	const CARRIES: Carries;

	/// The running session's protocol driver.
	type Driver: Send + 'static;

	/// The peer's socket address, for the connection's log span.
	fn remote(&self) -> Option<std::net::SocketAddr>;

	/// The transport, for the line logged once the session is negotiated.
	fn transport(&self) -> &'static str;

	/// The tokio runtime that admits and supervises the session, when the connection's own
	/// task cannot: one on an io_uring worker, which has no tokio reactor for the auth
	/// client and stops before the drain ends. `None` does both in place.
	fn shared(&self) -> Option<&tokio::runtime::Handle> {
		None
	}

	/// What the auth decider is asked about this session.
	fn admission(&self, auth: &auth::Auth) -> moq_auth::Request;

	/// Resolve once the handshake deadline passes; never, without a deadline.
	async fn expired(&mut self);

	/// Refuse the session, closing it with `code` unless it closed already.
	async fn reject(self, code: moq_net::SessionError);

	/// What holds the connection to a capped grant once the session runs, or `None` on
	/// a transport that cannot, which refuses one.
	fn pacer(&self) -> Option<auth::Pacer> {
		None
	}

	/// Apply QUIC limits before answering, which then opens the receive window the
	/// handshake held back. A transport without kuic ignores them.
	fn with_quic_limits(self, _limits: kuic::Limits) -> anyhow::Result<Self> {
		Ok(self)
	}

	/// The identity the peer declared in its SETUP, if any: its Hop ID, or from moq-lite-07 its Node ID.
	fn declared_node(&self) -> Option<moq_net::NodeId>;

	/// Set the session up as it was admitted, or refuse it when its grant no longer holds.
	async fn prepare(self, admitted: Scoped) -> anyhow::Result<(Self, auth::Lease)>;

	/// Answer the client, on whose session `lease` decides from here. A failure of the protocol
	/// comes back as its own error, unwrapped.
	async fn ok(self, lease: auth::Lease) -> anyhow::Result<(Session, auth::Lease, Self::Driver)>;

	/// Run the session's protocol until it ends, alongside its supervision.
	fn drive(driver: Self::Driver) -> impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static;
}

/// A MoQ session's request, whose SETUP the relay answers.
pub(crate) trait Handshake: Incoming {
	fn auth(&self) -> moq_net::auth::Handle;
	fn requests(&mut self) -> moq_net::auth::Requests;
	fn role(&self) -> Option<moq_net::setup::Role>;
	fn with_stats(self, stats: moq_net::stats::Session) -> Self;
	fn with_limits(self, limits: moq_net::session::Limits) -> Self;
	fn with_publisher(self, publish: moq_net::origin::Consumer) -> Self;
	fn with_subscriber(self, subscribe: moq_net::origin::Producer) -> Self;
	/// Publish nothing, clearing any origin the server's config set.
	fn without_publisher(self) -> Self;
	/// Subscribe to nothing, clearing any origin the server's config set.
	fn without_subscriber(self) -> Self;
}

/// [`Incoming::prepare`] for every MoQ session: `admitted`'s origins, stats, and limits, and the
/// lease deciding its AUTH before the protocol driver picks a default.
pub(crate) async fn prepare<R: Handshake>(request: R, admitted: Scoped) -> anyhow::Result<(R, auth::Lease)> {
	let Scoped {
		lease,
		publisher,
		subscriber,
		stats,
		limits,
		..
	} = admitted;
	// A relay publishes what its client reads and subscribes to what it publishes.
	// Clear unadmitted directions even if the server configured default origins.
	let request = request.with_stats(stats).with_limits(limits);
	let request = match subscriber {
		Some(subscriber) => request.with_publisher(subscriber),
		None => request.without_publisher(),
	};
	let mut request = match publisher {
		Some(publisher) => request.with_subscriber(publisher),
		None => request.without_subscriber(),
	};
	// A grant that no longer holds is refused, so the session records why it ended.
	match lease.preparing(request.auth(), request.requests(), request.role()) {
		Ok(lease) => Ok((request, lease)),
		Err(err) => {
			request.reject(moq_net::SessionError::from(&err)).await;
			Err(err.into())
		}
	}
}

/// What holds a moq-tokio connection to a capped grant.
fn pacer(
	qmux: Option<moq_tokio::server::QmuxPacer>,
	quic: Option<moq_tokio::server::QuicLimits>,
) -> Option<auth::Pacer> {
	if let Some(qmux) = qmux {
		return Some(auth::Pacer::Gateway(auth::Limits {
			publish: Some(qmux.receive),
			subscribe: Some(qmux.send),
		}));
	}
	let quic = quic?;
	Some(auth::Pacer::new(move |caps| {
		if let Err(err) = quic.set(caps.limits()) {
			tracing::warn!(%err, "failed to apply bitrate caps");
		}
	}))
}

impl Incoming for moq_tokio::server::Request {
	const CARRIES: Carries = Carries::Broadcasts;

	/// Spawned by [`Request::ok`](moq_tokio::server::Request::ok) on its own task.
	type Driver = ();

	fn remote(&self) -> Option<std::net::SocketAddr> {
		self.link().remote
	}

	fn transport(&self) -> &'static str {
		moq_tokio::server::Request::transport(self).as_str()
	}

	fn admission(&self, auth: &auth::Auth) -> moq_auth::Request {
		auth::request_for(auth, self)
	}

	async fn expired(&mut self) {
		moq_tokio::server::Request::expired(self).await
	}

	async fn reject(self, code: moq_net::SessionError) {
		moq_tokio::server::Request::reject(self, code);
	}

	fn pacer(&self) -> Option<auth::Pacer> {
		pacer(self.qmux_pacer(), moq_tokio::server::Request::quic_limits(self))
	}

	fn with_quic_limits(self, mut limits: kuic::Limits) -> anyhow::Result<Self> {
		// QMux paces through the session handle, not kuic's rate fields.
		if self.qmux_pacer().is_some() {
			limits.receive_rate = None;
			limits.send_rate = None;
		}
		Ok(moq_tokio::server::Request::with_quic_limits(self, limits)?)
	}

	fn declared_node(&self) -> Option<moq_net::NodeId> {
		moq_tokio::server::Request::declared_node(self)
	}

	async fn prepare(self, admitted: Scoped) -> anyhow::Result<(Self, auth::Lease)> {
		prepare(self, admitted).await
	}

	async fn ok(self, lease: auth::Lease) -> anyhow::Result<(Session, auth::Lease, Self::Driver)> {
		match moq_tokio::server::Request::ok(self).await {
			Ok(session) => Ok((session.into(), lease, ())),
			Err(moq_tokio::Error::MoqNet(err)) => Err(err.into()),
			Err(err) => Err(err.into()),
		}
	}

	async fn drive((): Self::Driver) -> anyhow::Result<()> {
		Ok(())
	}
}

impl Handshake for moq_tokio::server::Request {
	fn auth(&self) -> moq_net::auth::Handle {
		moq_tokio::server::Request::auth(self)
	}

	fn requests(&mut self) -> moq_net::auth::Requests {
		moq_tokio::server::Request::requests(self)
	}

	fn role(&self) -> Option<moq_net::setup::Role> {
		moq_tokio::server::Request::role(self)
	}

	fn with_stats(self, stats: moq_net::stats::Session) -> Self {
		moq_tokio::server::Request::with_stats(self, stats)
	}

	fn with_limits(self, limits: moq_net::session::Limits) -> Self {
		moq_tokio::server::Request::with_limits(self, limits)
	}

	fn with_publisher(self, publish: moq_net::origin::Consumer) -> Self {
		moq_tokio::server::Request::with_publisher(self, publish)
	}

	fn with_subscriber(self, subscribe: moq_net::origin::Producer) -> Self {
		moq_tokio::server::Request::with_subscriber(self, subscribe)
	}

	fn without_publisher(self) -> Self {
		moq_tokio::server::Request::without_publisher(self)
	}

	fn without_subscriber(self) -> Self {
		moq_tokio::server::Request::without_subscriber(self)
	}
}

/// A client or another relay asking for a link that carries tunnels.
pub(crate) struct Linking {
	request: moq_tokio::link::Request,
	/// How the link runs, once it is admitted.
	terms: Option<Terms>,
}

impl From<moq_tokio::link::Request> for Linking {
	fn from(request: moq_tokio::link::Request) -> Self {
		Self { request, terms: None }
	}
}

/// Runs a link's tunnels, which hold it open.
pub(crate) struct Tunneling {
	pub link: moq_tokio::link::Link,
	pub tunnels: kixel_net::stream::Driver<moq_tokio::link::Session>,
}

/// How a link runs whose peer says `peer` of itself: another relay chose this one, so it knows what
/// the link costs, and how its routes rank.
pub(crate) fn answered(terms: &Terms, lease: &auth::Lease, peer: &kixel_net::link::Peer) -> kixel_net::link::Config {
	let config = terms.link().with_cost(peer.cost);
	match lease.granted().link {
		Some(_) => config.with_priority(peer.priority),
		None => config,
	}
}

/// Have `lease` decide on a link that just started, which closes when its grant no longer holds.
pub(crate) fn decided(lease: auth::Lease, link: &crate::connection::Link) -> anyhow::Result<auth::Lease> {
	let control = &link.control;
	lease
		.preparing(
			auth::Handle::Link(control.clone()),
			auth::Requests::Link(control.clone()),
			None,
		)
		.map_err(|err| {
			control.close(auth::code(&(&err).into()), &err.to_string());
			err.into()
		})
}

impl Incoming for Linking {
	const CARRIES: Carries = Carries::Tunnels;

	type Driver = Tunneling;

	fn remote(&self) -> Option<std::net::SocketAddr> {
		self.request.link().remote
	}

	fn transport(&self) -> &'static str {
		self.request.transport().as_str()
	}

	fn admission(&self, auth: &auth::Auth) -> moq_auth::Request {
		let request = &self.request;
		let mut out = auth::request_for_link(
			auth,
			auth::transport(request.transport()),
			request.path(),
			request.peer(),
		);
		out.query = request.query().map(str::to_owned);
		let link = request.link();
		out.remote = link.remote;
		out.local = link.local;
		out.server_name = link.server_name.clone();
		out.host = request.authority().map(str::to_owned);
		out.alpn = link.alpn.clone();
		out.tls = request.peer_identity().as_ref().and_then(auth::peer);
		out
	}

	async fn expired(&mut self) {
		self.request.expired().await
	}

	async fn reject(self, code: moq_net::SessionError) {
		self.request.refuse(auth::refusal(&code, code.to_string()));
	}

	fn pacer(&self) -> Option<auth::Pacer> {
		pacer(self.request.qmux_pacer(), self.request.quic_limits())
	}

	fn with_quic_limits(mut self, mut limits: kuic::Limits) -> anyhow::Result<Self> {
		// QMux paces through the session handle, not kuic's rate fields.
		if self.request.qmux_pacer().is_some() {
			limits.receive_rate = None;
			limits.send_rate = None;
		}
		self.request = self.request.with_quic_limits(limits)?;
		Ok(self)
	}

	fn declared_node(&self) -> Option<moq_net::NodeId> {
		self.request.peer().node
	}

	async fn prepare(mut self, admitted: Scoped) -> anyhow::Result<(Self, auth::Lease)> {
		self.terms = admitted.tunnels;
		Ok((self, admitted.lease))
	}

	async fn ok(self, lease: auth::Lease) -> anyhow::Result<(Session, auth::Lease, Self::Driver)> {
		let Self { request, terms } = self;
		let terms = terms.context("a link answered before it was admitted")?;
		let config = answered(&terms, &lease, request.peer());
		let link = request.ok(config)?;
		let (session, tunnels) = terms.carry(&link)?;
		let lease = decided(lease, &session)?;
		Ok((Session::Link(session), lease, Tunneling { link, tunnels }))
	}

	async fn drive(driver: Self::Driver) -> anyhow::Result<()> {
		let Tunneling { link, tunnels } = driver;
		tunnels.run().await;
		// A peer that runs no tunnels has no use for the link.
		drop(link);
		Ok(())
	}
}

impl Incoming for Accepted {
	const CARRIES: Carries = Carries::Broadcasts;

	/// Polled on the connection's own task, so it needs no runtime to spawn on.
	type Driver = moq_net::Driver;

	fn remote(&self) -> Option<std::net::SocketAddr> {
		None
	}

	fn transport(&self) -> &'static str {
		self.transport.as_str()
	}

	fn admission(&self, auth: &auth::Auth) -> moq_auth::Request {
		let mut request = auth::request_for_setup(auth, &self.handshake, self.transport);
		request.identity = self.identity.clone();
		request
	}

	async fn expired(&mut self) {
		self.handshake.expired().await
	}

	async fn reject(self, code: moq_net::SessionError) {
		self.handshake.close(code.into());
	}

	fn declared_node(&self) -> Option<moq_net::NodeId> {
		self.handshake.declared_node()
	}

	async fn prepare(self, admitted: Scoped) -> anyhow::Result<(Self, auth::Lease)> {
		prepare(self, admitted).await
	}

	async fn ok(self, lease: auth::Lease) -> anyhow::Result<(Session, auth::Lease, Self::Driver)> {
		let (session, driver) = self.handshake.ok().await?;
		Ok((session.into(), lease, driver))
	}

	async fn drive(driver: Self::Driver) -> anyhow::Result<()> {
		// The session's close reaches its supervisor, which reports it; the driver
		// ending is only the protocol stopping.
		moq_net::clock::run(driver).await;
		Ok(())
	}
}

impl Handshake for Accepted {
	fn auth(&self) -> moq_net::auth::Handle {
		self.handshake.auth()
	}

	fn requests(&mut self) -> moq_net::auth::Requests {
		self.handshake.requests()
	}

	fn role(&self) -> Option<moq_net::setup::Role> {
		self.handshake.role()
	}

	fn with_stats(mut self, stats: moq_net::stats::Session) -> Self {
		self.handshake = self.handshake.with_stats(stats);
		self
	}

	fn with_limits(mut self, limits: moq_net::session::Limits) -> Self {
		self.handshake = self.handshake.with_limits(limits);
		self
	}

	fn with_publisher(mut self, publish: moq_net::origin::Consumer) -> Self {
		self.handshake = self.handshake.with_publisher(publish);
		self
	}

	fn with_subscriber(mut self, subscribe: moq_net::origin::Producer) -> Self {
		self.handshake = self.handshake.with_subscriber(subscribe);
		self
	}

	fn without_publisher(mut self) -> Self {
		self.handshake = self.handshake.without_publisher();
		self
	}

	fn without_subscriber(mut self) -> Self {
		self.handshake = self.handshake.without_subscriber();
		self
	}
}
