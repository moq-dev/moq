//! The sessions a [`Connection`](crate::Connection) serves, whatever transport carries them.

use crate::auth;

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

/// A session whose SETUP awaits the relay's reply: what a [`Connection`](crate::Connection)
/// needs from its request. Native requests, io_uring workers' requests, and bare handshakes
/// from embedders or tests.
pub(crate) trait Incoming: Sized {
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

	/// Resolve once the handshake deadline passes, having closed the session with the
	/// timeout code; never, without a deadline.
	async fn expired(&mut self);

	/// Refuse the session, closing it with `code`.
	async fn reject(self, code: moq_net::SessionError);

	/// What holds the connection to a capped grant once the session runs, or `None` on
	/// a transport that cannot, which refuses one.
	fn pacer(&self) -> Option<auth::Pacer> {
		None
	}

	/// Apply QUIC limits before answering SETUP, which then opens the receive window the
	/// handshake held back. A transport without kuic ignores them.
	fn with_quic_limits(self, _limits: kuic::Limits) -> anyhow::Result<Self> {
		Ok(self)
	}

	fn auth(&self) -> moq_net::auth::Handle;
	fn requests(&mut self) -> moq_net::auth::Requests;
	fn role(&self) -> Option<moq_net::setup::Role>;
	/// The identity the peer declared in its SETUP, if any: its Hop ID, or from moq-lite-07 its Node ID.
	fn declared_node(&self) -> Option<moq_net::NodeId>;
	fn with_stats(self, stats: moq_net::stats::Session) -> Self;
	fn with_limits(self, limits: moq_net::session::Limits) -> Self;
	fn with_publisher(self, publish: moq_net::origin::Consumer) -> Self;
	fn with_subscriber(self, subscribe: moq_net::origin::Producer) -> Self;
	/// Publish nothing, clearing any origin the server's config set.
	fn without_publisher(self) -> Self;
	/// Subscribe to nothing, clearing any origin the server's config set.
	fn without_subscriber(self) -> Self;

	/// Answer the SETUP. A MoQ failure comes back as a bare [`moq_net::Error`].
	async fn ok(self) -> anyhow::Result<(moq_net::Session, Self::Driver)>;

	/// Run the session's protocol until it ends, alongside its supervision.
	fn drive(driver: Self::Driver) -> impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static;
}

impl Incoming for moq_tokio::server::Request {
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
		if let Some(qmux) = self.qmux_pacer() {
			return Some(auth::Pacer::Gateway(auth::Limits {
				publish: Some(qmux.receive),
				subscribe: Some(qmux.send),
			}));
		}
		let quic = moq_tokio::server::Request::quic_limits(self)?;
		Some(auth::Pacer::new(move |caps| {
			if let Err(err) = quic.set(caps.limits()) {
				tracing::warn!(%err, "failed to apply bitrate caps");
			}
		}))
	}

	fn with_quic_limits(self, mut limits: kuic::Limits) -> anyhow::Result<Self> {
		// QMux paces through the session handle, not kuic's rate fields.
		if self.qmux_pacer().is_some() {
			limits.receive_rate = None;
			limits.send_rate = None;
		}
		Ok(moq_tokio::server::Request::with_quic_limits(self, limits)?)
	}

	fn auth(&self) -> moq_net::auth::Handle {
		moq_tokio::server::Request::auth(self)
	}

	fn requests(&mut self) -> moq_net::auth::Requests {
		moq_tokio::server::Request::requests(self)
	}

	fn role(&self) -> Option<moq_net::setup::Role> {
		moq_tokio::server::Request::role(self)
	}

	fn declared_node(&self) -> Option<moq_net::NodeId> {
		moq_tokio::server::Request::declared_node(self)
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

	async fn ok(self) -> anyhow::Result<(moq_net::Session, Self::Driver)> {
		match moq_tokio::server::Request::ok(self).await {
			Ok(session) => Ok((session, ())),
			Err(moq_tokio::Error::MoqNet(err)) => Err(err.into()),
			Err(err) => Err(err.into()),
		}
	}

	async fn drive((): Self::Driver) -> anyhow::Result<()> {
		Ok(())
	}
}

impl Incoming for Accepted {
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

	fn auth(&self) -> moq_net::auth::Handle {
		self.handshake.auth()
	}

	fn requests(&mut self) -> moq_net::auth::Requests {
		self.handshake.requests()
	}

	fn role(&self) -> Option<moq_net::setup::Role> {
		self.handshake.role()
	}

	fn declared_node(&self) -> Option<moq_net::NodeId> {
		self.handshake.declared_node()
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

	async fn ok(self) -> anyhow::Result<(moq_net::Session, Self::Driver)> {
		Ok(self.handshake.ok().await?)
	}

	async fn drive(driver: Self::Driver) -> anyhow::Result<()> {
		// The session's close reaches its supervisor, which reports it; the driver
		// ending is only the protocol stopping.
		moq_net::clock::run(driver).await;
		Ok(())
	}
}
