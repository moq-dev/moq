//! MoQ as a service of a Kixel link ([`kixel_net::link`]), beside whatever else the link
//! carries.
//!
//! The link says who its two ends are, what each may do, and what each claims, so the session
//! opens no streams for any of it. Build a [`Service`], run the link by its
//! [config](Service::config), and [start](Service::start) it there:
//!
//! ```
//! # fn run<S: moq_net::transport::poll::Boxable>(
//! #     transport: S,
//! #     origin: moq_net::origin::Producer,
//! #     now: moq_net::clock::Instant,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use kixel_net::link;
//!
//! let moq = moq_net::link::Service::new()
//!     .with_publisher(&origin)
//!     .with_subscriber(origin.clone());
//! // Add what else the link carries, what it costs, and who this end is.
//! let config = moq.config()?.with_cost(10);
//! let (link, driver) = link::connect(transport, config, now)?;
//! let (session, session_driver) = moq.start(&link, now)?;
//! # Ok(())
//! # }
//! ```

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use kixel_net::{link, route};

use crate::{
	Client, Consume, Driver, Path, Session,
	auth::Grant,
	bandwidth,
	clock::Instant,
	lite::link::{Linked, Linking},
	origin, session, stats, transport,
};

#[cfg(feature = "_kixel")]
pub mod push;

/// Why a link cannot carry a [`Service`].
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The two origin handles name paths differently: they belong to different origins, or
	/// start at different roots.
	#[error("the origin handles differ in origin or root")]
	Split,

	/// An origin handle is limited to exact paths, which no grant can say.
	#[error("an origin handle is limited to exact paths")]
	Exact,

	/// The link, or its MoQ service, is not there to run on.
	#[error(transparent)]
	Link(#[from] link::Error),

	/// The session could not start.
	#[error(transparent)]
	Session(#[from] crate::Error),
}

/// Runs MoQ on Kixel links, as [`Client`] and [`Server`](crate::Server) do on connections.
///
/// Either end of a link builds one. The end that dials may start [from](Self::from) the [`Client`]
/// that would run a session of its own there.
#[derive(Clone, Default)]
pub struct Service {
	client: Client,
}

impl From<Client> for Service {
	/// Run over a link what `client` would over a connection: its origins, limits, cost, and
	/// credential.
	fn from(client: Client) -> Self {
		Self { client }
	}
}

impl Service {
	/// A service that neither publishes nor subscribes until configured.
	pub fn new() -> Self {
		Self::default()
	}

	/// As [`Client::with_publisher`].
	pub fn with_publisher(mut self, publish: impl Consume<origin::Consumer>) -> Self {
		self.client = self.client.with_publisher(publish);
		self
	}

	/// As [`Client::with_subscriber`].
	pub fn with_subscriber(mut self, subscribe: origin::Producer) -> Self {
		self.client = self.client.with_subscriber(subscribe);
		self
	}

	/// As [`Client::with_stats`].
	pub fn with_stats(mut self, stats: stats::Session) -> Self {
		self.client = self.client.with_stats(stats);
		self
	}

	/// As [`Client::with_limits`].
	pub fn with_limits(mut self, limits: session::Limits) -> Self {
		self.client = self.client.with_limits(limits);
		self
	}

	/// As [`Client::with_allocator`].
	pub fn with_allocator(mut self, allocator: bandwidth::Allocator) -> Self {
		self.client = self.client.with_allocator(allocator);
		self
	}

	/// As [`Client::with_viewers`].
	pub fn with_viewers(mut self, viewers: bandwidth::Viewers) -> Self {
		self.client = self.client.with_viewers(viewers);
		self
	}

	/// As [`Client::with_auth`]. The link's grants decide what the peer may do, over any
	/// [`authorize`](crate::auth::Handle::authorize) on the handle.
	pub fn with_auth(mut self, auth: crate::auth::Handle) -> Self {
		self.client = self.client.with_auth(auth);
		self
	}

	/// As [`Client::with_peer_node`].
	pub fn with_peer_node(mut self, node: crate::NodeId) -> Self {
		self.client = self.client.with_peer_node(node);
		self
	}

	/// As [`Client::with_implementation`], in at most 1,024 bytes.
	pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self {
		self.client = self.client.with_implementation(implementation);
		self
	}

	/// The most the origin handles let the peer do. Never grant it more over the link: it
	/// would be told of broadcasts it cannot reach.
	pub fn grant(&self) -> Grant {
		let (publish, subscribe) = self.client.handles();
		let mut grant = Grant::default();
		// Without an origin to subscribe into, only broadcasts consumed by name are read.
		grant.publish = subscribe.map_or_else(crate::Prefixes::all, origin::Producer::allowed);
		grant.subscribe = publish.map(origin::Consumer::allowed).unwrap_or_default();
		grant
	}

	/// How to run the link: carrying MoQ alone, forwarding as the origin's node where it
	/// forwards, ranked as its [priority](origin::Producer::with_priority), within the
	/// [limits](Self::with_limits) set here, and [granting](Self::grant) the peer all the origin
	/// handles let it do. It names this end's [implementation](Self::with_implementation). One
	/// [from](Self::from) a [`Client`] costs what that says, and presents its token.
	///
	/// Narrow the grant to what the peer's credential earns, or clear it to decide later. Make one
	/// for each link, as its [stats](Self::with_stats) follow what that link holds.
	pub fn config(&self) -> Result<link::Config, Error> {
		let (publish, subscribe) = self.client.handles();
		if let (Some(publish), Some(subscribe)) = (publish, subscribe)
			&& (!subscribe.feeds(publish) || subscribe.root() != publish.root())
		{
			return Err(Error::Split);
		}
		let reader = match (publish, subscribe) {
			(Some(publish), _) => publish.clone(),
			(None, Some(subscribe)) => subscribe.consume(),
			// Nothing is claimed either way, and broadcasts are consumed by name.
			(None, None) => origin::Producer::detached().consume(),
		};
		let forwards = reader.proxy();
		let marked = publish.is_some_and(origin::Consumer::upstream)
			|| subscribe.is_some_and(|origin| origin.link() == origin::Link::Upstream);
		let mut attach = link::Attach::new(reader.route_node())
			.with_root(reader.root().clone())
			// An origin that never forwards marks every link, so nothing it learns on one
			// reaches another.
			.with_upstream(marked || !forwards)
			.with_routes(subscribe.is_none_or(origin::Producer::plain))
			.with_local(subscribe.is_none_or(|origin| origin.link() == origin::Link::Local))
			.with_view_local(publish.is_some_and(origin::Consumer::local_view))
			// The session asks as the origin's readers come to want something.
			.with_watch([])
			.with_hidden(true)
			.with_stats(Arc::new(Counted::new(self.client.stats())));
		if let Some(publish) = publish {
			attach = publish.attach(attach).ok_or(Error::Exact)?;
		}
		if let Some(subscribe) = subscribe {
			attach = subscribe.attach(attach).ok_or(Error::Exact)?;
		}

		let session = self.client.limits();
		let mut limits = link::Limits::default();
		limits.claims = session.announces;
		limits.claim_bytes = session.announce_bytes;
		let mut config = link::Config::new()
			.with_grant(self.grant())
			.with_limits(limits)
			.with_service(link::Service::Moq, attach);
		config.implementation = self.client.implementation();
		config.node = forwards.then(|| reader.node());
		config.priority = subscribe.map_or(0, |origin| origin.priority().value());
		if let Some(cost) = self.client.cost() {
			config.cost = cost;
		}
		if let Some(token) = self.client.token() {
			// As in moq-lite's SETUP, there is nowhere to say what type a token is.
			if token.kind != crate::setup::Token::OUT_OF_BAND {
				return Err(crate::Error::from(crate::SessionError::Unsupported).into());
			}
			config.credential = Some(link::Credential::new(token.value.clone())?);
		}
		Ok(config)
	}

	/// Start the service on `link`, run by its [`config`](Self::config). A link runs it once.
	///
	/// Poll the returned driver with nondecreasing time, starting at `now`, beside the link's own.
	/// The session's end closes the link, and the link's the session.
	pub fn start<S: transport::poll::Boxable>(
		&self,
		link: &link::Link<S>,
		now: Instant,
	) -> Result<(Session, Driver), Error> {
		let service = (link.service(link::Service::Moq)).ok_or(link::Error::NotSupported)?;
		let keeper = service.keep()?;
		let transport = crate::driver::Transport::new(service.transport()).with_work(link.work().clone());
		let linking = Linking {
			link: Arc::new(Linked {
				link: link.clone(),
				service,
			}),
			keeper: Box::new(keeper),
		};
		let (mut session, driver) = self.client.start_link(now, transport, linking)?;
		session.on(link.control());
		Ok((session, driver))
	}
}

/// Counts one link on the stats of its session, which reconnects may share.
struct Counted {
	stats: stats::Session,
	/// What the link holds against [`session::Limits::announces`].
	claims: Arc<AtomicUsize>,
}

impl Counted {
	fn new(stats: &stats::Session) -> Self {
		let claims = Arc::default();
		stats.track_held(stats::Cap::Announces, &claims);
		Self {
			stats: stats.clone(),
			claims,
		}
	}
}

impl route::Stats for Counted {
	fn announce(&self, path: &Path) -> Option<Box<dyn Send + Sync>> {
		route::Stats::announce(&self.stats, path)
	}

	fn claims(&self, held: usize) {
		// Before the peak, so a tier change between the two carries it to the new row.
		let was = self.claims.swap(held, Ordering::AcqRel);
		if held > was {
			self.stats.hold(stats::Cap::Announces, held as u64);
		}
	}

	fn withdrawal_dead(&self, received: bool) {
		route::Stats::withdrawal_dead(&self.stats, received);
	}

	fn route_closed(&self, reason: route::Close) {
		route::Stats::route_closed(&self.stats, reason);
	}

	fn refuse_path(&self, count: u64) {
		route::Stats::refuse_path(&self.stats, count);
	}

	fn refuse_looped(&self, count: u64) {
		route::Stats::refuse_looped(&self.stats, count);
	}

	fn refuse_scoped(&self, count: u64) {
		route::Stats::refuse_scoped(&self.stats, count);
	}

	fn route_changed(&self, rewritten: u64) {
		route::Stats::route_changed(&self.stats, rewritten);
	}
}
