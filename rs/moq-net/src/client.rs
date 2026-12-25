use std::task::{Poll, ready};

use crate::clock::{Deadlines, Instant};
use crate::driver::Transport;
use crate::origin;
use crate::transport::poll::Session as _;
use crate::{
	ALPN_LITE, Consume, Error, Session, Version, Versions,
	coding::{self, Encode, Stream},
	ietf, lite, setup, stats,
};

/// A MoQ client session builder.
#[derive(Default, Clone)]
pub struct Client {
	publish: Option<origin::Consumer>,
	subscribe: Option<origin::Producer>,
	stats: stats::Session,
	pub(crate) versions: Versions,
	url: Option<url::Url>,
	setup_token: Option<setup::Token>,
	/// A [`Dials`](crate::reconnect::Dials) signer made `setup_token` for this dial alone, so
	/// it is presented once, in SETUP, and never on requests.
	signed: Option<Vec<crate::auth::Token>>,
	cost: Option<u64>,
	peer_node: Option<crate::NodeId>,
	limits: crate::session::Limits,
	extensions: setup::Extensions,
	auth: Option<crate::auth::Handle>,
	allocator: Option<crate::bandwidth::Allocator>,
	viewers: Option<crate::bandwidth::Viewers>,
	implementation: Option<String>,
}

impl Client {
	/// A client that neither publishes nor subscribes until configured.
	pub fn new() -> Self {
		Default::default()
	}

	/// Publish local broadcasts to the remote: the session reads from the given
	/// origin (pass an [`origin::Producer`] or [`origin::Consumer`] by reference) and
	/// forwards its announcements. Omit to publish nothing.
	pub fn with_publisher(mut self, publish: impl Consume<origin::Consumer>) -> Self {
		self.publish = Some(publish.consume());
		self
	}

	/// Subscribe to remote broadcasts: the session writes the broadcasts the
	/// remote announces into this [`origin::Producer`]. Omit to subscribe to nothing.
	pub fn with_subscriber(mut self, subscribe: origin::Producer) -> Self {
		self.subscribe = Some(subscribe);
		self
	}

	/// Attach a per-connection [`stats::Session`] context. The session's publish
	/// (egress) and subscribe (ingress) origin handles are tagged with it, so all
	/// traffic counters are attributed through the model for this session's lifetime,
	/// and how the session ended is recorded there.
	/// Pass [`stats::Session::default`] (a no-op context) to opt out.
	pub fn with_stats(mut self, stats: stats::Session) -> Self {
		self.stats = stats;
		self
	}

	/// Cap what the server can make this session hold. Defaults to [`session::Limits::default`](crate::session::Limits::default).
	pub fn with_limits(mut self, limits: crate::session::Limits) -> Self {
		self.limits = limits;
		self
	}

	/// Share `allocator`'s reservations with every session this client dials.
	///
	/// Each session probes for what they add up to, and its
	/// [`Session::allocator`](crate::Session::allocator) reserves into the same registry,
	/// so a reservation taken on one session still counts after a reconnect. Without
	/// one, each session starts an empty registry of its own.
	pub fn with_allocator(mut self, allocator: crate::bandwidth::Allocator) -> Self {
		self.allocator = Some(allocator);
		self
	}

	/// The registry the next session probes for.
	fn allocator(&self) -> crate::bandwidth::Allocator {
		self.allocator.clone().unwrap_or_default()
	}

	/// Share `viewers` with every session this client dials.
	///
	/// Each session sends what they add up to as its PROBE target, and its
	/// [`Session::viewers`](crate::Session::viewers) watches into the same registry, so
	/// a viewer taken on one session still counts after a reconnect. Without one, each
	/// session starts an empty registry of its own.
	pub fn with_viewers(mut self, viewers: crate::bandwidth::Viewers) -> Self {
		self.viewers = Some(viewers);
		self
	}

	/// The registry the next session sends the target of.
	fn viewers(&self) -> crate::bandwidth::Viewers {
		self.viewers.clone().unwrap_or_default()
	}

	/// Restrict which protocol versions to offer, in preference order.
	/// Defaults to every version this crate supports.
	pub fn with_versions(mut self, versions: Versions) -> Self {
		self.versions = versions;
		self
	}

	/// Name the URL each session is dialed at, so the server learns the request target.
	///
	/// A transport whose request URI already reaches the server
	/// ([`Address::Uri`](crate::transport::Address::Uri)) sends nothing more. Otherwise
	/// SETUP carries the path and query (moq-lite-05 and newer, every moq-transport
	/// draft), which is how a credential in the query (`?jwt=`) arrives, and for
	/// `moqt://` the authority (moq-transport only). A `unix://` URL names its target in
	/// its `?path=` query, since its path is the socket file.
	pub fn with_url(mut self, url: url::Url) -> Self {
		self.url = Some(url);
		self
	}

	/// The URL [`with_url`](Self::with_url) set, if any.
	pub fn url(&self) -> Option<&url::Url> {
		self.url.as_ref()
	}

	/// The request target our SETUP carries. `None` on a transport that carries its own request
	/// URI, where a SETUP path is a protocol violation.
	fn setup_path(&self, address: crate::transport::Address) -> Option<String> {
		let url = self
			.url
			.as_ref()
			.filter(|_| address == crate::transport::Address::Setup)?;
		crate::setup::target(url)
	}

	/// The URI authority our SETUP carries, which a raw-QUIC `moqt://` client must send
	/// (draft-ietf-moq-transport-22, 9.1.1).
	///
	/// Built from the host and port so URL userinfo never goes on the wire. `None` for
	/// every other scheme, on a transport that carries its own request URI, and when the
	/// URL has no host.
	fn setup_authority(&self, address: crate::transport::Address) -> Option<String> {
		let url = self
			.url
			.as_ref()
			.filter(|_| address == crate::transport::Address::Setup)?;
		if url.scheme() != "moqt" {
			return None;
		}

		let host = url.host_str().filter(|host| !host.is_empty())?;
		Some(match url.port() {
			Some(port) => format!("{host}:{port}"),
			None => host.to_owned(),
		})
	}

	/// Present `token` as the connection credential in SETUP, on versions that carry one
	/// (moq-lite-07+ and every moq-transport draft we speak). The session's empty-token
	/// AUTH stream then answers with its grant.
	///
	/// Other versions send nothing, so a caller that may negotiate one also puts the
	/// token in the URL query. moq-lite carries no Token Type, so only
	/// [`Token::OUT_OF_BAND`](setup::Token::OUT_OF_BAND) reaches it; another type fails
	/// the handshake.
	pub fn with_token(mut self, token: setup::Token) -> Self {
		self.signed = None;
		self.setup_token = Some(token);
		self
	}

	/// Mark this dial as one a [`Dials`](crate::reconnect::Dials) signer made: its SETUP token,
	/// if any, is presented once, and requests carry no credential, not even the URL's own.
	pub(crate) fn signed(mut self, extras: Vec<crate::auth::Token>) -> Self {
		self.signed = Some(extras);
		self
	}

	/// Build every session on `auth`, so each presents the tokens it holds and a route
	/// naming one of its [`Credential`](crate::auth::Credential)s keeps it across a reconnect. Omit to
	/// give each session a handle of its own, which ends with it.
	///
	/// The handle backs one active session at a time, plus the ones draining after a
	/// GOAWAY: connecting another while one is still active fails with
	/// [`Error::Duplicate`].
	pub fn with_auth(mut self, auth: crate::auth::Handle) -> Self {
		self.auth = Some(auth);
		self
	}

	/// Offer the `ietf` extension on moq-lite-07, so a hop between relays carries the
	/// moq-transport state of a track a moq-transport publisher made. Off by default.
	///
	/// The private `_relay` feature enables this for moq-relay's own links.
	#[cfg(feature = "_relay")]
	pub fn with_ietf(mut self, ietf: bool) -> Self {
		self.extensions.ietf = ietf;
		self
	}

	/// Whether to offer MoQ Solicit on moq-transport, which every session does. Off acts as a
	/// moq-transport peer without it.
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(feature = "test-support")]
	pub fn with_solicit(mut self, solicit: bool) -> Self {
		self.extensions.solicit = solicit;
		self
	}

	/// Set the implementation to advertise in SETUP, as space-separated `name/version`
	/// product tokens, outermost first. Defaults to [`IMPLEMENTATION`](crate::IMPLEMENTATION);
	/// an empty string advertises nothing.
	pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self {
		self.implementation = Some(implementation.into());
		self
	}

	/// The Implementation our SETUP carries, or `None` to omit it.
	pub(crate) fn implementation(&self) -> Option<String> {
		setup::implementation(self.implementation.as_deref().unwrap_or(crate::IMPLEMENTATION))
	}

	/// Price this link, in the units the rest of the mesh uses (moq-lite-06+, and
	/// moq-transport via the MoQ Cluster extension).
	///
	/// The dialer is the side that knows what a link costs, because it chose the peer:
	/// use `1` for a sibling in the same datacenter and something large for another
	/// region across a metered backbone. Zero is refused on moq-lite-07, whose routing
	/// needs every link to cost something. So this prices both directions. We add it to
	/// the route cost of every announcement the peer sends us, and declare it in our
	/// SETUP so the peer adds it to every announcement we send, which is what a server
	/// accepting an anonymous connection needs: it cannot tell a sibling from a
	/// stranger, so it has no price of its own to apply.
	///
	/// A price the peer declares applies only where we set none. An unpriced link costs
	/// `1`, which makes the cost track the hop count and so reproduces plain
	/// shortest-path routing.
	pub fn with_cost(mut self, cost: impl Into<crate::origin::Cost>) -> Self {
		self.cost = Some(cost.into().value());
		self
	}

	/// Assign the Node ID this peer's routes are attributed to, overriding the fresh
	/// per-dial default.
	///
	/// Every dialed session assigns its peer a Node ID, a random one for that connection
	/// unless pinned here, the same way an accepted session does. It keeps a route learned
	/// from the peer off the session that learned it, and keeps a SUBSCRIBE that arrives
	/// on it from being routed back to it; an identity the peer declares on the wire still
	/// wins for that. The session reports the assigned id from [`Session::peer_node`], and
	/// so does [`origin::RouteInfo::peer_node`] on every version for each route the session
	/// lands, when the subscriber origin is a [`origin::Link::Peer`] or
	/// [`origin::Link::Upstream`] handle. On the default [`origin::Link::Local`] origin the
	/// session's routes count as entering here and report `None`.
	///
	/// Pass an id only for a peer whose identity the caller has actually
	/// established. Two dials given the same node are treated as one endpoint:
	/// routes learned from either are kept off both, and content arriving on
	/// either is interchangeable with the other's. That is the point when they
	/// really are one peer reconnecting or running redundant links, and a bug
	/// otherwise. Derive it from the authenticated identity, never from something
	/// coarser like the remote address.
	pub fn with_peer_node(mut self, node: crate::NodeId) -> Self {
		self.peer_node = Some(node);
		self
	}

	/// The node id this connection assigns the peer.
	///
	/// A caller-supplied id is stable across dials of this client. Otherwise each
	/// connection gets a fresh one, matching the per-session default an accepted
	/// session already has.
	fn assigned_node(&self) -> crate::NodeId {
		self.peer_node.unwrap_or_else(crate::NodeId::random)
	}

	/// The new session's side of its auth handle: the one from [`with_auth`](Self::with_auth),
	/// or one of its own. `requests` for moq-transport, where a request carries a token.
	fn link(&self, supported: bool, requests: bool) -> Result<crate::auth::Link, Error> {
		match &self.auth {
			Some(handle) => {
				let link = crate::auth::Link::attach(handle, supported, requests)?;
				if let Some(extras) = &self.signed {
					link.signed(extras);
				}
				Ok(link)
			}
			None if requests => Ok(crate::auth::Link::ietf()),
			None => Ok(crate::auth::Link::new(supported)),
		}
	}

	/// The origin pair a session attaches, tagged and filtered.
	///
	/// Reads through the publish (egress) consumer and writes through the
	/// subscribe (ingress) producer are attributed by the model through the
	/// stats context; one shared context, so presence and viewer counts are
	/// never double-attributed across the two halves. `peer_node` is the identity
	/// this connection attributes the peer to when the peer declares none, so
	/// subscriptions from the peer resolve to a source whose route excludes it.
	/// A declared identity still wins inside each publisher; announce filtering
	/// is per-protocol and handled there too.
	/// The publish side counts its subscriptions for `allocator`'s connection, which its
	/// reservations tell apart from other readers.
	fn origins(
		&self,
		peer_node: crate::Hop,
		allocator: &crate::bandwidth::Allocator,
		session: &Transport,
	) -> (Option<origin::Consumer>, Option<origin::Producer>) {
		if self.publish.is_none() && self.subscribe.is_none() {
			tracing::debug!("connecting without attached origins (single-session mode)");
		}
		let egress = self
			.stats
			.clone()
			.with_audience(allocator.audience())
			.with_wire(session.wire())
			.with_peer_acks(session.peer_acks());
		let publish = self.publish.clone().map(|origin| origin.with_stats(egress));
		let subscribe = self
			.subscribe
			.clone()
			.map(|origin| origin.with_stats(self.stats.clone()));
		let publish = publish.map(|origin| origin.excluding(peer_node));
		(publish, subscribe)
	}

	/// Start a lite session on an already-negotiated version: build our SETUP,
	/// wire the origins, and return the session and its driver. `setup_stream` is the
	/// negotiation stream a lite-01/02 session continues on, and `link` the one whose service
	/// `session` is.
	fn start_lite(
		&self,
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		peer_node: crate::NodeId,
		setup_stream: Option<Stream<Transport, Version>>,
		link: Option<lite::link::Linking>,
	) -> Result<(Session, crate::Driver), Error> {
		let allocator = self.allocator();
		let (publish, subscribe) = self.origins(peer_node.into(), &allocator, &session);

		// Advertise our capabilities (we report what the transport measures, and
		// probe to the peer's target only with a sender) plus the request path on
		// URI-less transports, and the direction we intend to use so the server
		// can reject a token that lacks the matching scope during the handshake
		// instead of silently carrying no media. Versions without a Setup Stream
		// have nothing to advertise.
		let our_setup = if let Some(link) = &link {
			// The link's own SETUP says the rest.
			lite::Setup {
				track_resync: true,
				ietf: link.link.node().is_some(),
				..Default::default()
			}
		} else if version.has_setup_stream() {
			lite::Setup {
				probe: lite::ProbeLevel::detect(&session),
				path: self.setup_path(session.address()),
				role: lite::Role::from_origins(self.publish.is_some(), self.subscribe.is_some()),
				cost: self.cost,
				// Filled by `lite::start` from the attached origin handles.
				hop: None,
				node: None,
				// Older versions carry the credential in the URL query instead.
				token: self.setup_token.clone().filter(|_| version.has_auth()),
				track_resync: version.has_tracks(),
				ietf: self.extensions.ietf && version.has_ietf(),
				implementation: self.implementation(),
			}
		} else {
			lite::Setup::default()
		};

		// One registry, which the subscriber sends and the session hands out.
		let viewers = self.viewers();
		let start = lite::start(lite::Config {
			runtime: runtime.clone(),
			stats: self.stats.clone(),
			client: link.as_ref().is_none_or(|link| link.link.dialed()),
			limits: self.limits,
			viewers: viewers.clone(),
			session: session.clone(),
			link,
			setup_stream: setup_stream.map(|stream| stream.with_version(version)),
			publish,
			subscribe,
			peer_node,
			version,
			our_setup,
			peer_setup: None,
			auth: self.link(version.has_auth(), false)?,
		})?;

		Ok(Session::new(
			runtime,
			session,
			version.into(),
			start.recv_bandwidth,
			crate::driver::Protocol::Lite(Box::new(start.driver)),
			crate::session::Handles {
				peer_node,
				stats: self.stats.clone(),
				goaway: start.goaway,
				auth: start.auth,
				credential: start.credential,
				estimate: Some(start.estimate),
				peer_target: Some(start.peer_target),
				bandwidth: allocator,
				viewers,
				peer_implementation: start.peer_implementation,
				datagrams_unrouted: start.datagrams_unrouted,
				direct: start.direct,
				synced: start.synced,
			},
		))
	}

	/// The origins the session reads from and writes to.
	pub(crate) fn handles(&self) -> (Option<&origin::Consumer>, Option<&origin::Producer>) {
		(self.publish.as_ref(), self.subscribe.as_ref())
	}

	/// What the client says the connection costs.
	pub(crate) fn cost(&self) -> Option<u64> {
		self.cost
	}

	/// The connection credential.
	pub(crate) fn token(&self) -> Option<&setup::Token> {
		self.setup_token.as_ref()
	}

	/// Where the session's traffic is counted.
	pub(crate) fn stats(&self) -> &stats::Session {
		&self.stats
	}

	/// What the peer can make the session hold.
	pub(crate) fn limits(&self) -> crate::session::Limits {
		self.limits
	}

	/// Start the session that is a link's MoQ service.
	pub(crate) fn start_link(
		&self,
		now: Instant,
		session: Transport,
		link: lite::link::Linking,
	) -> Result<(Session, crate::Driver), Error> {
		let runtime = Deadlines::new(now);
		let peer_node = self.assigned_node();
		self.start_lite(runtime, session, lite::Version::Kixel, peer_node, None, Some(link))
	}

	/// Perform the MoQ handshake, returning the [`Session`] and its [`Driver`](crate::Driver).
	///
	/// Poll the returned driver with nondecreasing time, starting at `now`.
	pub fn connect(
		&self,
		now: Instant,
		session: impl crate::transport::poll::Boxable,
	) -> impl Future<Output = Result<(Session, crate::Driver), Error>> {
		// Box before any protocol code runs, so it is compiled once rather than per transport.
		self.connect_boxed(now, Transport::new(session))
	}

	fn connect_boxed(
		&self,
		now: Instant,
		session: Transport,
	) -> impl Future<Output = Result<(Session, crate::Driver), Error>> {
		let mut connect = Connect::Start {
			runtime: Deadlines::new(now),
			session,
		};
		kio::wait(move |waiter| connect.poll(self, waiter))
	}

	/// Start the session the transport's ALPN picks, or begin negotiating moq-lite on a bidi
	/// SETUP when it picks none.
	fn start(&self, runtime: Deadlines, session: Transport) -> Result<Connect, Error> {
		let peer_node = self.assigned_node();

		let version = match session.protocol() {
			// No ALPN, or `moql`: negotiate moq-lite in a bidi SETUP.
			Some(ALPN_LITE) | None => {
				return Ok(Connect::Open {
					negotiation: Negotiation {
						runtime,
						session,
						peer_node,
						supported: self.versions.lite().ok_or(Error::Version)?,
					},
					open: Default::default(),
				});
			}
			Some(alpn) => Version::pinned(alpn).ok_or_else(|| Error::UnknownAlpn(alpn.to_string()))?,
		};
		if !self.versions.contains(&version) {
			return Err(Error::Version);
		}

		match version.0 {
			crate::Draft::Lite(version) => self
				.start_lite(runtime, session, version, peer_node, None, None)
				.map(|started| Connect::Started(Box::new(started))),
			crate::Draft::Ietf(draft) => {
				let allocator = self.allocator();
				let (publish, subscribe) = self.origins(peer_node.into(), &allocator, &session);

				// SETUP is exchanged by the connection driver.
				// We advertise the request path in our SETUP for URL-less transports.
				// moq-transport carries no AUTH: a token rides the requests that name it.
				let auth = self.link(false, true)?;
				// Each request also carries the session credential, for a peer that reads tokens only
				// there: SETUP's, which a token change renews, or else the URL's own, which it leaves.
				// An anonymous dial carries none until a token change brings one. A signed dial's
				// requests carry nothing, whatever its URL holds or a token change brings.
				match &self.setup_token {
					_ if self.signed.is_some() => auth.carry(None, true),
					Some(token) => auth.carry(Some(token.clone()), false),
					None => {
						let jwt = self.url.as_ref().and_then(crate::auth::jwt).map(|jwt| setup::Token {
							kind: setup::Token::OUT_OF_BAND,
							value: jwt.into_bytes(),
						});
						let pinned = jwt.is_some();
						auth.carry(jwt, pinned);
					}
				}
				let peer_implementation = setup::PeerImplementation::default();
				let (protocol, goaway, synced) = ietf::start(ietf::Config {
					runtime: runtime.clone(),
					stats: self.stats.clone(),
					limits: self.limits,
					session: session.clone(),
					client: true,
					publish,
					subscribe,
					peer_node,
					cost: self.cost,
					version: draft,
					path: self.setup_path(session.address()),
					authority: self.setup_authority(session.address()),
					token: self.setup_token.clone(),
					peer_setup_stream: None,
					peer_declared: None,
					auth: auth.clone(),
					early_unis: Vec::new(),
					extensions: self.extensions,
					implementation: self.implementation(),
					peer_implementation: peer_implementation.clone(),
				})?;

				tracing::debug!(?version, "connected");
				let direct = protocol.direct();
				Ok(Connect::Started(Box::new(Session::new(
					runtime,
					session,
					version,
					None,
					crate::driver::Protocol::Ietf(Box::new(protocol)),
					crate::session::Handles {
						peer_node,
						stats: self.stats.clone(),
						goaway,
						auth,
						credential: None,
						estimate: None,
						peer_target: None,
						bandwidth: allocator,
						viewers: self.viewers(),
						peer_implementation,
						datagrams_unrouted: None,
						direct,
						synced,
					},
				))))
			}
		}
	}
}

/// What a client without a versioned ALPN negotiates moq-lite with, held until it starts.
struct Negotiation {
	runtime: Deadlines,
	session: Transport,
	peer_node: crate::NodeId,
	/// The versions offered in the client SETUP.
	supported: Versions,
}

/// The client's side of a handshake: [`Client::connect`] as a poll. Dropped while pending, it
/// releases what its step holds, resetting a negotiation stream still open.
enum Connect {
	/// Not polled yet: the transport's ALPN picks the path.
	Start { runtime: Deadlines, session: Transport },
	/// Started without waiting on the peer. Boxed, being several times the size of the
	/// handshake steps.
	Started(Box<(Session, crate::Driver)>),
	/// Waiting its turn for credit to open the bidi stream the SETUP is negotiated on.
	Open {
		negotiation: Negotiation,
		open: crate::transport::open::Open,
	},
	/// Flushing the client SETUP, already buffered, then reading the server's.
	Exchange {
		negotiation: Negotiation,
		stream: Stream<Transport, Version>,
	},
	/// Reading the stream to its end once the server's SETUP hands the session off to a
	/// versioned ALPN path, which keeps the drop from stopping a reply the server is still
	/// waiting to have acknowledged.
	HandOff {
		negotiation: Negotiation,
		stream: Stream<Transport, Version>,
		version: lite::Version,
	},
	/// Resolved.
	Done,
}

impl Connect {
	/// The started session, or the error the handshake failed with.
	fn poll(&mut self, client: &Client, waiter: &kio::Waiter) -> Poll<Result<(Session, crate::Driver), Error>> {
		let res = ready!(self.poll_step(client, waiter));
		// A server that shares no version with us closes the session over our SETUP, and its
		// close reason can lose the race to the stream's reset, so name the likely cause here.
		if let (Err(err), Self::Exchange { negotiation, .. }) = (&res, &*self) {
			let offered: Vec<String> = negotiation.supported.iter().map(ToString::to_string).collect();
			tracing::warn!(%err, ?offered, "version negotiation failed; the server may accept none of the offered versions");
		}
		// Release what the handshake held, even on a failure.
		*self = Self::Done;
		Poll::Ready(res)
	}

	fn poll_step(&mut self, client: &Client, waiter: &kio::Waiter) -> Poll<Result<(Session, crate::Driver), Error>> {
		loop {
			match self {
				Self::Start { .. } => {
					let Self::Start { runtime, session } = std::mem::replace(self, Self::Done) else {
						unreachable!("matched above");
					};
					*self = client.start(runtime, session)?;
				}
				Self::Started(_) => {
					let Self::Started(started) = std::mem::replace(self, Self::Done) else {
						unreachable!("matched above");
					};
					return Poll::Ready(Ok(*started));
				}
				Self::Open { negotiation, open } => {
					// The SETUP keeps lite-01's framing whichever version it offers.
					let stream = ready!(Stream::poll_open(
						&negotiation.session,
						open,
						Version::lite(lite::Version::Lite01),
						waiter
					))?;
					let mut stream = stream.with_stats(&client.stats);
					let setup = setup::Client {
						versions: negotiation.supported.clone().into(),
						parameters: lite::Parameters::default().encode_bytes(lite::Version::Lite01)?,
					};
					stream.writer.buffer(&setup)?;
					let Self::Open { negotiation, .. } = std::mem::replace(self, Self::Done) else {
						unreachable!("matched above");
					};
					*self = Self::Exchange { negotiation, stream };
				}
				Self::Exchange { negotiation, stream } => {
					ready!(stream.writer.poll_flush(waiter))?;
					let server: setup::Server = ready!(stream.reader.poll_decode(waiter))?;
					let version = negotiation
						.supported
						.iter()
						.find(|v| coding::Version::from(**v) == server.version)
						.copied()
						.ok_or(Error::Version)?;
					let Version(crate::Draft::Lite(version)) = version else {
						return Poll::Ready(Err(Error::Version));
					};
					let Self::Exchange { negotiation, stream } = std::mem::replace(self, Self::Done) else {
						unreachable!("matched above");
					};
					if !Version::lite(version).hands_off() {
						let Negotiation {
							runtime,
							session,
							peer_node,
							..
						} = negotiation;
						return Poll::Ready(client.start_lite(
							runtime,
							session,
							version,
							peer_node,
							Some(stream),
							None,
						));
					}
					*self = Self::HandOff {
						negotiation,
						stream,
						version,
					};
				}
				Self::HandOff { stream, .. } => {
					// The server ends the stream after its SETUP.
					ready!(stream.reader.poll_closed(waiter))?;
					let Self::HandOff {
						negotiation,
						stream,
						version,
					} = std::mem::replace(self, Self::Done)
					else {
						unreachable!("matched above");
					};
					drop(stream);
					let Negotiation {
						runtime,
						session,
						peer_node,
						..
					} = negotiation;
					return Poll::Ready(client.start_lite(runtime, session, version, peer_node, None, None));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Self::Done => panic!("handshake polled after it resolved"),
			}
		}
	}
}

#[cfg(test)]
mod tests;
