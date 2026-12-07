//! Accepting a MoQ session, including the paused handshake that inspects the
//! peer's SETUP before granting origins.

use std::num::NonZeroU64;
use std::task::{Poll, ready};
use std::time::Duration;

use crate::clock::{Deadlines, Instant};
use crate::driver::Transport;
use crate::origin;
use crate::transport::poll::Session as _;
use crate::{
	ALPN_18, ALPN_20, ALPN_22, ALPN_23, ALPN_LITE, ALPN_LITE_03, ALPN_LITE_04, ALPN_LITE_05, ALPN_LITE_06,
	ALPN_LITE_07, ALPN_LITE_08_WIP, Consume, Error, NEGOTIATED, Session, SessionError, Version, Versions,
	coding::{Closing, Encode, Reader, Stream, Writer},
	ietf, lite,
	setup::{self, Role},
	stats,
};

/// How long [`Server`] gives a connection to be accepted, from its arrival through admission,
/// unless [`Server::with_timeout`] says otherwise. Matches a client's connect timeout, so a
/// client whose handshake probes back off under heavy loss is not shed first.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// A MoQ server session builder.
#[derive(Clone)]
pub struct Server {
	publish: Option<origin::Consumer>,
	subscribe: Option<origin::Producer>,
	stats: stats::Session,
	versions: Versions,
	limits: crate::session::Limits,
	extensions: setup::Extensions,
	implementation: Option<String>,
	timeout: Option<Duration>,
	receive_window: Option<NonZeroU64>,
	allocator: Option<crate::bandwidth::Allocator>,
	cost: Option<u64>,
}

impl Default for Server {
	fn default() -> Self {
		Self {
			publish: None,
			subscribe: None,
			stats: Default::default(),
			versions: Default::default(),
			limits: Default::default(),
			extensions: Default::default(),
			implementation: None,
			timeout: Some(DEFAULT_TIMEOUT),
			receive_window: None,
			allocator: None,
			cost: None,
		}
	}
}

impl Server {
	/// A server that neither publishes nor subscribes until configured.
	pub fn new() -> Self {
		Default::default()
	}

	/// Publish to the connected client: the session reads from the given origin
	/// (pass an [`origin::Producer`] or [`origin::Consumer`] by reference) and forwards
	/// its announcements. Omit to publish nothing. Pre-scoped via
	/// [`origin::Producer::scope`] for token-gated relays.
	pub fn with_publisher(mut self, publish: impl Consume<origin::Consumer>) -> Self {
		self.publish = Some(publish.consume());
		self
	}

	/// Subscribe to the connected client: the session writes the broadcasts the
	/// client announces into this [`origin::Producer`]. Omit to subscribe to nothing.
	pub fn with_subscriber(mut self, subscribe: origin::Producer) -> Self {
		self.subscribe = Some(subscribe);
		self
	}

	/// Share `allocator`'s reservations with every session this server accepts.
	///
	/// The accepting mirror of [`Client::with_allocator`](crate::Client::with_allocator):
	/// each session probes for what the reservations add up to, and its
	/// [`Session::allocator`](crate::Session::allocator) reserves into the same registry.
	/// Without one, each session starts an empty registry of its own.
	pub fn with_allocator(mut self, allocator: crate::bandwidth::Allocator) -> Self {
		self.allocator = Some(allocator);
		self
	}

	/// The registry the next session probes for.
	fn allocator(&self) -> crate::bandwidth::Allocator {
		self.allocator.clone().unwrap_or_default()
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

	/// Cap what each client can make its session hold. Defaults to [`session::Limits::default`](crate::session::Limits::default).
	pub fn with_limits(mut self, limits: crate::session::Limits) -> Self {
		self.limits = limits;
		self
	}

	/// Restrict which protocol versions to accept, in preference order.
	/// Defaults to every version this crate supports.
	pub fn with_versions(mut self, versions: Versions) -> Self {
		self.versions = versions;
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

	/// Bound each accept, from the connection's arrival through SETUP, the caller's admission,
	/// and, on moq-lite 01/02, the server SETUP reply. Other versions send their SETUP from the
	/// started session's driver, outside this bound. A connection that overruns it is closed
	/// with [`Error::Timeout`]'s code. `None` waits forever. Defaults to [`DEFAULT_TIMEOUT`].
	pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
		self.timeout = timeout;
		self
	}

	/// When a connection that arrived at `arrived` must be accepted by, or `None` to wait
	/// forever, including past the clock's range.
	///
	/// A caller that runs a transport handshake before [`handshake`](Self::handshake)
	/// bounds that handshake by this instant, then hands it to [`Accept::with_deadline`].
	pub fn deadline(&self, arrived: Instant) -> Option<Instant> {
		arrived.checked_add(self.timeout?)
	}

	/// Open the connection's receive window to `window` once the caller admits the session,
	/// before SETUP is answered, so a transport can hold most of it back until then.
	///
	/// A transport that cannot change its window keeps its own. Unset, the window stays as the
	/// transport set it.
	pub fn with_receive_window(mut self, window: NonZeroU64) -> Self {
		self.receive_window = Some(window);
		self
	}

	/// Price every session this server accepts, as [`Client::with_cost`](crate::Client::with_cost)
	/// prices a dialed link: added to the route cost of every announcement the client sends,
	/// and declared in our SETUP so the client adds it to every announcement we send.
	///
	/// A price set here wins over the one the client declares. Without one, the client's
	/// price applies, then `1`. Zero is refused on moq-lite-07. Price one session after
	/// authorizing it with [`Handshake::with_cost`].
	pub fn with_cost(mut self, cost: impl Into<crate::origin::Cost>) -> Self {
		self.cost = Some(cost.into().value());
		self
	}

	/// The Implementation our SETUP carries, or `None` to omit it.
	fn implementation(&self) -> Option<String> {
		setup::implementation(self.implementation.as_deref().unwrap_or(crate::IMPLEMENTATION))
	}

	/// The configured origin pair, each tagged with the stats context so the
	/// model attributes reads (egress) and writes (ingress) for this session.
	/// One shared context across both halves keeps presence and viewer counts
	/// from double-attributing.
	fn stat_tagged_origins(&self) -> (Option<origin::Consumer>, Option<origin::Producer>) {
		let publish = self.publish.clone().map(|origin| origin.with_stats(self.stats.clone()));
		let subscribe = self
			.subscribe
			.clone()
			.map(|origin| origin.with_stats(self.stats.clone()));
		(publish, subscribe)
	}

	/// Start a lite session on an accepted transport: wire the origins, answer
	/// with our SETUP, and return the session and its driver.
	fn start_lite(
		&self,
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		client_setup: Option<lite::AcceptedSetup>,
		peer_node: crate::NodeId,
		auth: crate::auth::Link,
	) -> Result<(Session, crate::Driver), Error> {
		let (publish, subscribe) = self.stat_tagged_origins();

		// We report what the transport actually measures; a server never
		// advertises a request Path or Role. Versions without a Setup Stream have
		// nothing to advertise.
		let our_setup = if version.has_setup_stream() {
			lite::Setup {
				probe: lite::ProbeLevel::detect(&session),
				path: None,
				role: None,
				cost: self.cost,
				// Filled by `lite::start` from the attached origin handles.
				hop: None,
				node: None,
				token: None,
				ietf: self.extensions.ietf && version.has_ietf(),
				implementation: self.implementation(),
			}
		} else {
			lite::Setup::default()
		};

		// One registry, which the subscriber sends and the session hands out.
		let viewers = crate::bandwidth::Viewers::default();
		let start = lite::start(lite::Config {
			runtime: runtime.clone(),
			stats: self.stats.clone(),
			client: false,
			limits: self.limits,
			viewers: viewers.clone(),
			session: session.clone(),
			setup_stream: None,
			publish,
			subscribe,
			peer_node,
			version,
			our_setup,
			peer_setup: client_setup,
			auth,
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
				bandwidth: self.allocator(),
				viewers,
				peer_implementation: start.peer_implementation,
				datagrams_unrouted: start.datagrams_unrouted,
			},
		))
	}

	/// Pause a lite handshake with the client's SETUP, which only versions with a Setup
	/// Stream carry.
	fn lite_handshake(
		&self,
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		client_setup: Option<lite::AcceptedSetup>,
	) -> Handshake {
		let (path, role, origin, token, peer_implementation, handshake) = match client_setup {
			// Seeded back into `start` on `ok()` so PROBE gating resolves without
			// re-reading the (consumed) Setup Stream.
			Some(client_setup) => (
				client_setup.setup.path.clone(),
				client_setup.setup.role,
				// Lite-07 declares a Node ID where older versions declare a Hop ID.
				(client_setup.setup.hop)
					.or((client_setup.setup.node).and_then(|node| crate::route::node::hop(node.relay))),
				client_setup.setup.token.clone(),
				client_setup.setup.implementation.clone(),
				PausedHandshake::LiteSetup {
					session,
					version,
					client_setup,
				},
			),
			None => (
				None,
				None,
				None,
				None,
				None,
				PausedHandshake::LiteBare { session, version },
			),
		};
		Handshake {
			path,
			role,
			origin,
			token,
			peer_implementation,
			assigned_node: crate::NodeId::random(),
			timer: Timer::new(None),
			auth: crate::auth::Link::new(version.has_auth()),
			inner: Some(RequestInner {
				server: self.clone(),
				runtime,
				handshake,
			}),
		}
	}

	/// Perform the MoQ handshake as a server, returning the [`Session`] and its [`Driver`](crate::Driver).
	///
	/// Poll the returned driver with nondecreasing time, starting at `now`. The accept
	/// deadline counts from `now` too.
	///
	/// Convenience wrapper over [`handshake`](Self::handshake) that
	/// completes the handshake immediately. Use `handshake` when you need to
	/// inspect the client's advertised path before deciding what to serve.
	pub fn accept(
		&self,
		now: Instant,
		session: impl crate::transport::poll::Boxable,
	) -> impl Future<Output = Result<(Session, crate::Driver), Error>> {
		let mut accept = self.handshake(now, session);
		let mut answer = None;
		kio::wait(move |waiter| {
			let answer = match &mut answer {
				Some(answer) => answer,
				None => answer.insert(Answer::new(ready!(accept.poll(waiter))?)),
			};
			answer.poll(waiter)
		})
	}

	/// Begin the MoQ handshake, pausing once the client's request path is known so
	/// the caller can authorize/scope before serving.
	///
	/// Reads the client's SETUP (the in-band path lives there on URL-less transports),
	/// then returns a [`Handshake`]: inspect [`path`](Handshake::path), set the origins to
	/// serve, and call [`ok`](Handshake::ok) or [`close`](Handshake::close). Session start
	/// is deferred to `ok()`, so origins set on the handshake always take effect.
	///
	/// The path is surfaced for moq-lite-05 and newer, and every moq-transport
	/// draft we speak; it's empty on versions with no in-band request path (lite 01-04).
	///
	/// A SETUP that fails to parse or negotiate closes the session with the matching code,
	/// so the peer learns why instead of seeing a bare disconnect.
	///
	/// The session's clock starts at `now`, and so does the accept deadline
	/// ([`with_timeout`](Self::with_timeout)) unless [`Accept::with_deadline`] moves it. The
	/// deadline goes on to bound the caller's admission ([`Handshake::expired`]) and the SETUP
	/// reply ([`Handshake::ok`]).
	pub fn handshake(&self, now: Instant, session: impl crate::transport::poll::Boxable) -> Accept {
		Accept {
			server: self.clone(),
			timer: Timer::new(self.deadline(now)),
			// Box before any protocol code runs, so it is compiled once rather than per transport.
			handshake: Handshaking::new(Deadlines::new(now), Transport::new(session)),
			park: kio::Park::default(),
		}
	}

	/// Pause a lite-01/02 handshake once the client's SETUP picked the version; `ok()` sends
	/// the server SETUP and starts.
	fn negotiated_handshake(
		&self,
		runtime: Deadlines,
		session: Transport,
		stream: Stream<Transport, Version>,
		version: lite::Version,
		client_setup_size: usize,
	) -> Handshake {
		Handshake {
			path: None,
			role: None,
			origin: None,
			token: None,
			peer_implementation: None,
			assigned_node: crate::NodeId::random(),
			timer: Timer::new(None),
			// Lite 01/02 carry no AUTH.
			auth: crate::auth::Link::new(false),
			inner: Some(RequestInner {
				server: self.clone(),
				runtime,
				handshake: PausedHandshake::Negotiated(PausedNegotiated {
					session,
					stream,
					version,
					client_setup_size,
				}),
			}),
		}
	}

	/// Pause a moq-transport handshake with the client's SETUP (and its request path).
	/// `ok()` starts the session and hands the SETUP stream back for GOAWAY.
	fn ietf_handshake(
		&self,
		runtime: Deadlines,
		session: Transport,
		version: ietf::Version,
		peer_setup: ietf::PeerSetup,
	) -> Handshake {
		let options = &peer_setup.options;
		Handshake {
			path: options.path.clone(),
			role: None,
			// A moq-transport peer only has an identity if it negotiated the MoQ
			// Cluster extension and declared a non-zero Hop ID.
			origin: options.declared.cluster.hop.filter(|h| *h != crate::Hop::UNKNOWN),
			token: options.token.clone(),
			peer_implementation: options.implementation.clone(),
			assigned_node: crate::NodeId::random(),
			timer: Timer::new(None),
			// moq-transport carries no AUTH: a token rides the requests that name it.
			auth: crate::auth::Link::ietf(),
			inner: Some(RequestInner {
				server: self.clone(),
				runtime,
				handshake: PausedHandshake::Ietf(PausedIetf {
					session,
					version,
					peer_setup,
				}),
			}),
		}
	}
}

/// A connection being accepted, up to the pause where [`Handshake`] hands the client's SETUP to
/// the caller. Await it, or [`poll`](Self::poll) it.
///
/// A failure closes the transport with the error's code, so the peer learns why instead of
/// seeing a bare disconnect; past the deadline, that is [`Error::Timeout`]. Dropped while
/// pending, it releases what it holds and closes nothing.
#[must_use = "an accept does nothing unless awaited or polled"]
pub struct Accept {
	server: Server,
	timer: Timer,
	handshake: Handshaking,
	park: kio::Park,
}

impl Accept {
	/// Give up at `at` rather than [`Server::with_timeout`] after the accept's start, or never
	/// with `None`: for a connection whose transport handshake started the clock earlier, at
	/// the instant [`Server::deadline`] gave.
	pub fn with_deadline(mut self, at: Option<Instant>) -> Self {
		self.timer = Timer::new(at);
		self
	}

	/// The paused handshake, or the error the transport was closed with.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Handshake, Error>> {
		Self::resolve(&self.server, &mut self.timer, &mut self.handshake, waiter)
	}

	fn resolve(
		server: &Server,
		timer: &mut Timer,
		handshake: &mut Handshaking,
		waiter: &kio::Waiter,
	) -> Poll<Result<Handshake, Error>> {
		let res = ready!(handshake.poll(server, timer, waiter));
		Poll::Ready(res.map(|mut handshake| {
			// The same deadline bounds admission and the reply.
			handshake.timer = std::mem::replace(timer, Timer::new(None));
			handshake
		}))
	}
}

impl Future for Accept {
	type Output = Result<Handshake, Error>;

	fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
		let Self {
			server,
			timer,
			handshake,
			park,
		} = self.get_mut();
		Self::resolve(server, timer, handshake, park.hold(cx))
	}
}

/// A deadline's timer, armed on its first poll, that never fires without a deadline.
struct Timer {
	at: Option<Instant>,
	sleep: Option<kio::clock::Sleep>,
}

impl Timer {
	fn new(at: Option<Instant>) -> Self {
		Self { at, sleep: None }
	}

	/// Ready once the deadline has passed.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let Some(at) = self.at else {
			return Poll::Pending;
		};
		let sleep = self.sleep.get_or_insert_with(|| kio::clock::sleep_until(at));
		waiter.poll_future(std::pin::Pin::new(sleep))
	}
}

/// The server's side of a handshake, up to the pause where [`Handshake`] hands the client's
/// SETUP to the caller.
struct Handshaking {
	/// Closed on failure. Released once resolved, so it never outlives the handshake.
	refused: Option<Transport>,
	/// After a hand-off, the negotiation stream's receive half, kept open until the handshake
	/// resolves: dropping it can stop the client's half of that stream.
	held: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
	step: AcceptStep,
}

/// Where [`Handshaking`] waits. Every step but `Done` holds the session's clock and transport,
/// which move into the [`Handshake`].
enum AcceptStep {
	/// Not polled yet: the transport's ALPN picks the path.
	Start { runtime: Deadlines, session: Transport },
	/// Reading a moq-transport client's SETUP, holding the uni streams that beat it.
	Ietf {
		runtime: Deadlines,
		session: Transport,
		version: ietf::Version,
		setup: ietf::SetupAccept,
	},
	/// Reading a lite client's Setup Stream, holding the uni streams that beat it, or, with
	/// `None`, a version that has none and pauses at once.
	Lite {
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		setup: Option<lite::SetupAccept>,
	},
	/// Waiting for the bidi stream a client without a versioned ALPN negotiates on, then
	/// reading its SETUP off it. The SETUP keeps lite-01's framing whichever version it offers.
	Negotiate {
		runtime: Deadlines,
		session: Transport,
		supported: Versions,
		stream: Option<Stream<Transport, Version>>,
	},
	/// Flushing the server SETUP that hands the session off to the picked version's ALPN path.
	HandOff {
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		writer: Writer<crate::transport::boxed::SendStream, Version>,
	},
	/// Waiting for the client to acknowledge that reply, so a reset cannot discard it.
	HandOffClose {
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
		closing: Closing<crate::transport::boxed::SendStream, Version>,
	},
	/// Resolved.
	Done,
}

impl Handshaking {
	fn new(runtime: Deadlines, session: Transport) -> Self {
		Self {
			refused: Some(session.clone()),
			held: None,
			step: AcceptStep::Start { runtime, session },
		}
	}

	/// The paused handshake, or the error the transport was closed with.
	fn poll(&mut self, server: &Server, timer: &mut Timer, waiter: &kio::Waiter) -> Poll<Result<Handshake, Error>> {
		let res = match self.poll_step(server, waiter) {
			Poll::Ready(res) => res,
			// Polled second, so a SETUP that is ready wins even past the deadline.
			Poll::Pending => {
				ready!(timer.poll(waiter));
				Err(Error::Timeout)
			}
		};
		// Release everything the handshake held before closing over a failure.
		self.step = AcceptStep::Done;
		self.held = None;
		let refused = self.refused.take();
		if let (Err(err), Some(mut refused)) = (&res, refused) {
			close(&mut refused, err, None);
		}
		Poll::Ready(res)
	}

	fn take(&mut self) -> AcceptStep {
		std::mem::replace(&mut self.step, AcceptStep::Done)
	}

	fn poll_step(&mut self, server: &Server, waiter: &kio::Waiter) -> Poll<Result<Handshake, Error>> {
		loop {
			match &mut self.step {
				AcceptStep::Start { .. } => {
					let AcceptStep::Start { runtime, session } = self.take() else {
						unreachable!("matched above");
					};
					self.step = match session.protocol() {
						Some(alpn @ (ALPN_23 | ALPN_22 | ALPN_20 | ALPN_18)) => {
							let version = match alpn {
								ALPN_23 => ietf::Version::Draft23,
								ALPN_22 => ietf::Version::Draft22,
								ALPN_20 => ietf::Version::Draft20,
								_ => ietf::Version::Draft18,
							};
							server.versions.select(Version::ietf(version)).ok_or(Error::Version)?;
							AcceptStep::Ietf {
								runtime,
								session,
								version,
								setup: ietf::SetupAccept::new(version),
							}
						}
						Some(
							alpn @ (ALPN_LITE_08_WIP | ALPN_LITE_07 | ALPN_LITE_06 | ALPN_LITE_05 | ALPN_LITE_04
							| ALPN_LITE_03),
						) => {
							let version = match alpn {
								ALPN_LITE_08_WIP => lite::Version::Lite08,
								ALPN_LITE_07 => lite::Version::Lite07,
								ALPN_LITE_06 => lite::Version::Lite06,
								ALPN_LITE_05 => lite::Version::Lite05,
								ALPN_LITE_04 => lite::Version::Lite04,
								_ => lite::Version::Lite03,
							};
							Self::lite_step(server, runtime, session, version)?
						}
						// No ALPN, or `moql`: negotiate moq-lite in a bidi SETUP.
						Some(ALPN_LITE) | None => AcceptStep::Negotiate {
							runtime,
							session,
							supported: server.versions.filter(&NEGOTIATED.into()).ok_or(Error::Version)?,
							stream: None,
						},
						Some(p) => return Poll::Ready(Err(Error::UnknownAlpn(p.to_string()))),
					};
				}
				AcceptStep::Ietf { session, setup, .. } => {
					let peer_setup = ready!(setup.poll(session, waiter))?;
					let AcceptStep::Ietf {
						runtime,
						session,
						version,
						..
					} = self.take()
					else {
						unreachable!("matched above");
					};
					return Poll::Ready(Ok(server.ietf_handshake(runtime, session, version, peer_setup)));
				}
				AcceptStep::Lite { session, setup, .. } => {
					// Gate on the client's SETUP: read it before serving so the caller can
					// scope by the advertised path.
					let client_setup = match setup {
						Some(setup) => Some(ready!(setup.poll(session, waiter))?),
						None => None,
					};
					let AcceptStep::Lite {
						runtime,
						session,
						version,
						..
					} = self.take()
					else {
						unreachable!("matched above");
					};
					return Poll::Ready(Ok(server.lite_handshake(runtime, session, version, client_setup)));
				}
				AcceptStep::Negotiate {
					session,
					supported,
					stream,
					..
				} => {
					let stream = match stream {
						Some(stream) => stream,
						None => stream.insert(ready!(Stream::poll_accept(
							session,
							Version::lite(lite::Version::Lite01),
							waiter
						))?),
					};
					// Stats attach in `ok()`: a caller may still replace them on the handshake.
					let (client, client_setup_size) = ready!(stream.reader.poll_decode_sized::<setup::Client>(waiter))?;
					let version = client.select(supported)?;
					let AcceptStep::Negotiate {
						runtime,
						session,
						stream: Some(stream),
						..
					} = self.take()
					else {
						unreachable!("matched above");
					};
					if !Version::lite(version).hands_off() {
						return Poll::Ready(Ok(server.negotiated_handshake(
							runtime,
							session,
							stream,
							version,
							client_setup_size,
						)));
					}

					// Answer, close the stream, and continue as that version's ALPN would.
					let reply = setup::Server {
						version: Version::lite(version).into(),
						parameters: lite::Parameters::default().encode_bytes(version)?,
					};
					let Stream { mut writer, reader } = stream;
					self.held = Some(reader);
					writer.buffer(&reply)?;
					self.step = AcceptStep::HandOff {
						runtime,
						session,
						version,
						writer,
					};
				}
				AcceptStep::HandOff { writer, .. } => {
					ready!(writer.poll_flush(waiter))?;
					let AcceptStep::HandOff {
						runtime,
						session,
						version,
						writer,
					} = self.take()
					else {
						unreachable!("matched above");
					};
					self.step = AcceptStep::HandOffClose {
						runtime,
						session,
						version,
						closing: writer.closing()?,
					};
				}
				AcceptStep::HandOffClose { closing, .. } => {
					ready!(closing.poll(waiter))?;
					let AcceptStep::HandOffClose {
						runtime,
						session,
						version,
						..
					} = self.take()
					else {
						unreachable!("matched above");
					};
					self.step = Self::lite_step(server, runtime, session, version)?;
				}
				AcceptStep::Done => panic!("handshake polled after it resolved"),
			}
		}
	}

	/// The step that reads a lite client's SETUP, refusing a version the server doesn't speak.
	fn lite_step(
		server: &Server,
		runtime: Deadlines,
		session: Transport,
		version: lite::Version,
	) -> Result<AcceptStep, Error> {
		server.versions.select(Version::lite(version)).ok_or(Error::Version)?;
		Ok(AcceptStep::Lite {
			runtime,
			session,
			version,
			setup: version.has_setup_stream().then(|| lite::SetupAccept::new(version)),
		})
	}
}

/// A paused server-side handshake.
///
/// Returned by [`Server::handshake`] once the peer's advertised
/// [`path`](Self::path) is known but before the session is granted anything. Set
/// the origins to serve, then call [`ok`](Self::ok) to complete the handshake, or
/// [`close`](Self::close) to reject it. Modeled on the WebTransport `Request` in
/// moq-tokio.
pub struct Handshake {
	path: Option<String>,
	role: Option<Role>,
	origin: Option<crate::Hop>,
	token: Option<setup::Token>,
	peer_implementation: Option<String>,
	/// The node id this end assigns the peer: what its routes are attributed to, and the
	/// identity split horizon uses when the peer declares none on the wire; it never enters
	/// a hop chain. Fresh per request unless the caller overrides it
	/// ([`Handshake::with_peer_node`]).
	assigned_node: crate::NodeId,
	/// The session's auth handle, available before [`Handshake::ok`] so the caller can
	/// take the peer's token requests before any arrive.
	auth: crate::auth::Link,
	/// The accept deadline, which bounds admission and the reply.
	timer: Timer,
	// Taken by `ok`/`close`, or by the deadline; `Drop` rejects the handshake if none ran.
	inner: Option<RequestInner>,
}

/// The parts of a [`Handshake`] consumed by [`Handshake::ok`] / [`Handshake::close`].
struct RequestInner {
	server: Server,
	/// Supplies the clock and timers for the accepted session.
	runtime: Deadlines,
	handshake: PausedHandshake,
}

/// The handshake state captured at the pause point. Every variant defers its
/// session start to [`Handshake::ok`] so origins set on the handshake still apply.
enum PausedHandshake {
	/// moq-lite 03/04: no Setup Stream.
	LiteBare {
		session: Transport,
		version: lite::Version,
	},
	/// moq-lite 05+: the client's Setup Stream has been read. `ok()` starts the
	/// session, seeding the SETUP back so PROBE gating resolves.
	LiteSetup {
		session: Transport,
		version: lite::Version,
		client_setup: lite::AcceptedSetup,
	},
	Ietf(PausedIetf),
	Negotiated(PausedNegotiated),
}

/// moq-transport: the client's SETUP (with its request path) has been
/// read off its uni stream; `ok` starts the session, handing that stream back
/// for GOAWAY monitoring.
struct PausedIetf {
	session: Transport,
	version: ietf::Version,
	peer_setup: ietf::PeerSetup,
}

impl PausedIetf {
	/// Complete the handshake with the final server config.
	fn ok(
		self,
		server: Server,
		runtime: Deadlines,
		peer_node: crate::NodeId,
		auth: crate::auth::Link,
	) -> Result<(Session, crate::Driver), Error> {
		let Self {
			session,
			version,
			peer_setup,
		} = self;
		server.stats.control(stats::Message::Session, peer_setup.size, true);
		let (publish, subscribe) = server.stat_tagged_origins();
		let peer_implementation = setup::PeerImplementation::known(peer_setup.options.implementation);

		// The client's SETUP was read at the pause; hand the stream back
		// for GOAWAY. A server never advertises a path, hence `None`.
		let (protocol, goaway) = ietf::start(ietf::Config {
			runtime: runtime.clone(),
			stats: server.stats.clone(),
			limits: server.limits,
			session: session.clone(),

			client: false,
			publish,
			subscribe,
			peer_node,
			cost: server.cost,
			version,
			path: None,
			authority: None,
			token: None,
			peer_setup_stream: Some(peer_setup.stream),
			peer_declared: Some(peer_setup.options.declared),
			auth: auth.clone(),
			early_unis: peer_setup.early,
			extensions: server.extensions,
			implementation: server.implementation(),
			peer_implementation: peer_implementation.clone(),
		})?;
		tracing::debug!(?version, "connected");
		Ok(Session::new(
			runtime,
			session,
			version.into(),
			None,
			crate::driver::Protocol::Ietf(protocol),
			crate::session::Handles {
				peer_node,
				stats: server.stats.clone(),
				goaway,
				auth,
				credential: None,
				estimate: None,
				peer_target: None,
				bandwidth: server.allocator(),
				viewers: Default::default(),
				peer_implementation,
				datagrams_unrouted: None,
			},
		))
	}
}

/// moq-lite 01/02: the client SETUP has been read off the bidi stream but the server
/// SETUP hasn't been sent; `ok` finishes it.
struct PausedNegotiated {
	session: Transport,
	stream: Stream<Transport, Version>,
	version: lite::Version,
	/// The client SETUP's encoded size, counted under the final stats.
	client_setup_size: usize,
}

impl PausedNegotiated {
	/// Buffer the server SETUP, counting the client's under the final stats. The returned
	/// reply sends it and starts the session.
	fn reply(
		self,
		server: Server,
		runtime: Deadlines,
		peer_node: crate::NodeId,
		auth: crate::auth::Link,
	) -> Result<NegotiatedReply, Error> {
		let Self {
			session,
			stream,
			version,
			client_setup_size,
		} = self;
		let mut stream = stream.with_stats(&server.stats);
		server.stats.control(stats::Message::Session, client_setup_size, true);
		let (publish, subscribe) = server.stat_tagged_origins();

		stream.writer.buffer(&setup::Server {
			version: Version::lite(version).into(),
			parameters: lite::Parameters::default().encode_bytes(version)?,
		})?;
		Ok(NegotiatedReply(Some(NegotiatedStart {
			server,
			runtime,
			session,
			stream,
			version,
			peer_node,
			auth,
			publish,
			subscribe,
		})))
	}
}

/// A negotiated client's server SETUP on its way out. Dropped before it lands, it resets the
/// negotiation stream.
struct NegotiatedReply(Option<NegotiatedStart>);

impl NegotiatedReply {
	/// The started session, once the server SETUP has hit the stream.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(Session, crate::Driver), Error>> {
		let start = self.0.as_mut().expect("reply polled after it resolved");
		let flushed = ready!(start.stream.writer.poll_flush(waiter));
		let start = self.0.take().expect("checked above");
		Poll::Ready(flushed.and_then(|()| start.start()))
	}
}

/// What a negotiated session starts with, held while its server SETUP flushes.
struct NegotiatedStart {
	server: Server,
	runtime: Deadlines,
	session: Transport,
	stream: Stream<Transport, Version>,
	version: lite::Version,
	peer_node: crate::NodeId,
	auth: crate::auth::Link,
	publish: Option<origin::Consumer>,
	subscribe: Option<origin::Producer>,
}

impl NegotiatedStart {
	fn start(self) -> Result<(Session, crate::Driver), Error> {
		let Self {
			server,
			runtime,
			session,
			stream,
			version,
			peer_node,
			auth,
			publish,
			subscribe,
		} = self;
		let stream = stream.with_version(version);
		// Pre-lite-05: no Setup Stream, so nothing to advertise or seed.
		// One registry, which the subscriber sends and the session hands out.
		let viewers = crate::bandwidth::Viewers::default();
		let start = lite::start(lite::Config {
			runtime: runtime.clone(),
			stats: server.stats.clone(),
			client: false,
			limits: server.limits,
			viewers: viewers.clone(),
			session: session.clone(),
			setup_stream: Some(stream),
			publish,
			subscribe,
			peer_node,
			version,
			our_setup: lite::Setup::default(),
			peer_setup: None,
			auth,
		})?;

		Ok(Session::new(
			runtime,
			session,
			version.into(),
			start.recv_bandwidth,
			crate::driver::Protocol::Lite(Box::new(start.driver)),
			crate::session::Handles {
				peer_node,
				stats: server.stats.clone(),
				goaway: start.goaway,
				auth: start.auth,
				credential: start.credential,
				estimate: Some(start.estimate),
				peer_target: Some(start.peer_target),
				bandwidth: server.allocator(),
				viewers,
				peer_implementation: start.peer_implementation,
				datagrams_unrouted: start.datagrams_unrouted,
			},
		))
	}
}

impl Handshake {
	/// The request path the client advertised in its SETUP.
	///
	/// Empty when the client advertised none: either it sent an empty path, or the
	/// version carries none in-band (lite 01-04). Those mean the same thing, so the
	/// wire distinction isn't surfaced. Populated for moq-lite-05 and newer,
	/// and every moq-transport draft we speak. See the note on [`Server::handshake`].
	pub fn path(&self) -> &str {
		self.path.as_deref().unwrap_or("")
	}

	/// The single [`Role`] the client advertised in its SETUP, or `None` for a
	/// bidirectional session.
	///
	/// Only moq-lite-05 and newer carry a role, so `None` covers three cases
	/// that the wire doesn't distinguish: an older version, a client that omitted the parameter, and a
	/// client that explicitly advertised both directions. All three mean the same thing
	/// (the client may publish and subscribe), so authorize on what the token grants.
	/// See the note on [`Server::handshake`].
	pub fn role(&self) -> Option<Role> {
		self.role
	}

	/// Returns the Node ID the peer declared for itself, when the negotiated protocol
	/// carries one.
	///
	/// A moq-lite-05+ endpoint declares this when it attaches a publish or subscribe
	/// origin: its Hop ID, or from moq-lite-07 its Node ID. A moq-transport endpoint
	/// declares its Hop ID via the MoQ Cluster extension. Older versions and endpoints
	/// without one return `None`. [`origin::Producer::is_own`] tells whether it is ours.
	///
	/// This is not the id the session assigns the peer, which
	/// [`Session::peer_node`] and every route's [`origin::RouteInfo::peer_node`] report:
	/// that one comes from [`Self::with_peer_node`], or is random, and the two differ
	/// unless the caller pins the declared id. Self-declared, so treat it as a
	/// correlation hint rather than an authenticated identity: authorize on the token or
	/// client certificate.
	pub fn declared_node(&self) -> Option<crate::NodeId> {
		self.origin.and_then(|hop| crate::NodeId::new(hop.id()))
	}

	/// The implementation the client advertised in its SETUP, such as `moq-net-rs/0.3.10`.
	///
	/// `None` when it advertised none or its version carries no SETUP (moq-lite 01-04),
	/// which in practice means it predates the parameter. Peer-controlled: use it for
	/// logs and rollout counts, never to authorize.
	pub fn peer_implementation(&self) -> Option<&str> {
		self.peer_implementation.as_deref()
	}

	/// The session's auth handle, the same one [`Session::auth`] returns once accepted.
	pub fn auth(&self) -> crate::auth::Handle {
		self.auth.handle().clone()
	}

	/// Answer every token the client presents yourself, instead of the default acceptor:
	/// on its own AUTH stream, or riding one of its moq-transport SUBSCRIBE or
	/// PUBLISH_NAMESPACE requests as an `AUTHORIZATION TOKEN`.
	///
	/// Without it the session grants the client what its own origin handles allow for the
	/// connection's credential, and refuses any other token as unsupported, along with the
	/// request that carried it. A later call hands the queue to the new [`auth::Requests`],
	/// ending the earlier one.
	///
	/// The client's credit bounds how many tokens wait unanswered: each AUTH token holds its
	/// stream open, and each request token holds its request's slot, until it is answered or
	/// withdrawn. A withdrawn token leaves the queue.
	///
	/// [`auth::Requests`]: crate::auth::Requests
	pub fn requests(&mut self) -> crate::auth::Requests {
		self.auth.handle().requests()
	}

	/// The connection credential the client presented in its SETUP: moq-transport's
	/// `AUTHORIZATION TOKEN` option, or moq-lite-07's Token parameter.
	///
	/// Older moq-lite versions carry none, so they return `None`. The transport has not
	/// verified it: authorize on it the way you would a URL token.
	pub fn token(&self) -> Option<&setup::Token> {
		self.token.as_ref()
	}

	/// Publish to the connected client. Overrides any value from the [`Server`]
	/// builder; typically set after inspecting [`path`](Self::path).
	pub fn with_publisher(self, publish: impl Consume<origin::Consumer>) -> Self {
		let publish = publish.consume();
		self.configure(|server| server.publish = Some(publish))
	}

	/// Subscribe to the connected client. Overrides any value from the [`Server`] builder.
	pub fn with_subscriber(self, subscribe: origin::Producer) -> Self {
		self.configure(|server| server.subscribe = Some(subscribe))
	}

	/// Assign the Node ID this peer's routes are attributed to, overriding the fresh
	/// per-session default.
	///
	/// Only for a peer whose identity the server has actually established, such as one
	/// authenticated by mTLS or a token ([`crate::Client::with_peer_node`] is the
	/// dialing-side equivalent). An identity the peer declares on the wire still wins
	/// for split horizon. The session reports the assigned id from
	/// [`Session::peer_node`], and so does [`origin::RouteInfo::peer_node`] on every
	/// version for each route the session lands, when the subscriber origin is a
	/// [`origin::Link::Peer`] or [`origin::Link::Upstream`] handle. On the default
	/// [`origin::Link::Local`] origin the session's routes count as entering here and
	/// report `None`.
	///
	/// Two sessions given the same origin are treated as one endpoint: routes learned
	/// from either are kept off both, and content arriving on either is interchangeable
	/// with the other's. That is the point when they really are one peer reconnecting or
	/// running redundant links, and a bug otherwise. Derive it from the authenticated
	/// identity, never from something coarser like the remote address.
	pub fn with_peer_node(mut self, node: crate::NodeId) -> Self {
		self.assigned_node = node;
		self
	}

	/// Set the per-connection [`stats::Session`] context. Overrides any value from the
	/// [`Server`] builder.
	pub fn with_stats(self, stats: stats::Session) -> Self {
		self.configure(|server| server.stats = stats)
	}

	/// Set the session's limits after authorizing the peer and before answering SETUP.
	pub fn with_limits(self, limits: crate::session::Limits) -> Self {
		self.configure(|server| server.limits = limits)
	}

	/// Price this session's link; see [`Server::with_cost`]. Overrides any value from the
	/// [`Server`] builder, so a server can price a peer once it knows who it is.
	pub fn with_cost(self, cost: impl Into<crate::origin::Cost>) -> Self {
		let cost = cost.into().value();
		self.configure(|server| server.cost = Some(cost))
	}

	/// Open the receive window to `window` on [`ok`](Self::ok). Overrides any value from the
	/// [`Server`] builder; see [`Server::with_receive_window`].
	pub fn with_receive_window(self, window: NonZeroU64) -> Self {
		self.configure(|server| server.receive_window = Some(window))
	}

	/// Change the server config the session starts with, unless the deadline already refused it.
	fn configure(mut self, change: impl FnOnce(&mut Server)) -> Self {
		if let Some(inner) = &mut self.inner {
			change(&mut inner.server);
		}
		self
	}

	/// Resolve once the accept deadline passes, having refused the session with
	/// [`Error::Timeout`]; never, without a deadline.
	///
	/// Race the admission decision against it, so a peer cannot hold the connection open
	/// behind a decision that never comes. Once it resolves, [`ok`](Self::ok) fails with the
	/// timeout.
	#[kio::wrapper]
	pub fn poll_expired(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		ready!(self.timer.poll(waiter));
		if let Some(inner) = self.inner.take() {
			inner.close(Error::Timeout);
		}
		Poll::Ready(())
	}

	/// Accept the session, returning the [`Session`] and its [`Driver`](crate::Driver).
	///
	/// Opens the receive window first ([`with_receive_window`](Self::with_receive_window)).
	/// Fails with [`Error::Timeout`] once the accept deadline passes, whether admission or a
	/// moq-lite 01/02 peer that never takes the SETUP reply ran it out. Dropping a pending `ok` refuses the
	/// session the same way, so a caller's own deadline counts too.
	///
	/// Poll or spawn the returned driver to run the session.
	pub async fn ok(self) -> Result<(Session, crate::Driver), Error> {
		let mut answer = Answer::new(self);
		kio::wait(|waiter| answer.poll(waiter)).await
	}

	/// Reject the session, closing the transport with `err`'s wire code. Does nothing once
	/// the deadline refused it.
	pub fn close(mut self, err: Error) {
		if let Some(inner) = self.inner.take() {
			inner.close(err);
		}
	}
}

impl RequestInner {
	fn close(self, err: Error) {
		self.server.stats.end(&err);
		let (mut session, version) = self.handshake.transport();
		close(&mut session, &err, Some(version));
	}
}

/// [`Handshake::ok`] as a poll: starts the session, once a negotiated client has taken the
/// server SETUP. Dropped before it resolves, it refuses the session as the deadline does.
// Fields drop in order: the reply before the guard refuses, and the handshake last.
struct Answer {
	/// What starts the session, taken by the first poll; `None` when the deadline already
	/// refused it.
	start: Option<(Server, Deadlines, PausedHandshake)>,
	/// A negotiated client's server SETUP on its way out. Boxed so the bidi SETUP write of
	/// these old versions doesn't size every caller's handshake.
	reply: Option<Box<NegotiatedReply>>,
	/// The accept deadline.
	timer: Timer,
	unanswered: Unanswered,
	/// The request being answered, emptied of what the start took.
	handshake: Handshake,
}

impl Answer {
	fn new(mut handshake: Handshake) -> Self {
		let timer = std::mem::replace(&mut handshake.timer, Timer::new(None));
		let Some(RequestInner {
			server,
			runtime,
			handshake: paused,
		}) = handshake.inner.take()
		else {
			return Self {
				start: None,
				reply: None,
				timer,
				unanswered: Unanswered(None),
				handshake,
			};
		};
		let stats = server.stats.clone();
		let (session, version) = paused.transport();
		Self {
			start: Some((server, runtime, paused)),
			reply: None,
			timer,
			unanswered: Unanswered(Some((session, version, stats))),
			handshake,
		}
	}

	/// The started session, or why it failed.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(Session, crate::Driver), Error>> {
		let res = ready!(self.poll_reply(waiter));
		// Release the reply before the guard closes over a deadline.
		self.reply = None;
		self.timer = Timer::new(None);
		let Some(res) = res else {
			drop(std::mem::replace(&mut self.unanswered, Unanswered(None)));
			return Poll::Ready(Err(Error::Timeout));
		};
		match &res {
			Ok(_) => self.unanswered.answered(),
			Err(err) => self.unanswered.refuse(err),
		}
		Poll::Ready(res)
	}

	/// The reply's outcome, or `None` once the deadline passed first.
	fn poll_reply(&mut self, waiter: &kio::Waiter) -> Poll<Option<Result<(Session, crate::Driver), Error>>> {
		if let Some((server, runtime, paused)) = self.start.take() {
			// Admission ran out the deadline: refuse rather than start.
			if self.timer.poll(waiter).is_ready() {
				return Poll::Ready(None);
			}
			if let Err(err) = open_window(&server, &paused) {
				return Poll::Ready(Some(Err(err)));
			}
			let peer_node = self.handshake.assigned_node;
			let auth = self.handshake.auth.clone();
			let started = match paused {
				PausedHandshake::LiteBare { session, version } => {
					server.start_lite(runtime, session, version, None, peer_node, auth)
				}
				PausedHandshake::LiteSetup {
					session,
					version,
					client_setup,
				} => {
					server.stats.control(stats::Message::Session, client_setup.size, true);
					server.start_lite(runtime, session, version, Some(client_setup), peer_node, auth)
				}
				PausedHandshake::Ietf(paused) => paused.ok(server, runtime, peer_node, auth),
				PausedHandshake::Negotiated(paused) => match paused.reply(server, runtime, peer_node, auth) {
					Ok(reply) => {
						self.reply = Some(Box::new(reply));
						return self.poll_reply(waiter);
					}
					Err(err) => Err(err),
				},
			};
			return Poll::Ready(Some(started));
		}
		// Neither a start nor a reply: the deadline refused the request before `ok`.
		let Some(reply) = self.reply.as_mut() else {
			return Poll::Ready(None);
		};
		// The reply is polled first, so one that is ready wins even past the deadline.
		if let Poll::Ready(res) = reply.poll(waiter) {
			return Poll::Ready(Some(res));
		}
		ready!(self.timer.poll(waiter));
		Poll::Ready(None)
	}
}

/// Open the receive window the transport held back until admission, before anything answers
/// SETUP. A transport that cannot change it never held it back.
fn open_window(server: &Server, paused: &PausedHandshake) -> Result<(), Error> {
	let Some(window) = server.receive_window else {
		return Ok(());
	};
	let limits = crate::transport::Limits {
		receive_window: Some(window),
	};
	match paused.transport().0.set_limits(limits) {
		Ok(()) | Err(crate::transport::LimitsError::Unsupported) => Ok(()),
		Err(err) => Err(Error::Transport(err.to_string())),
	}
}

/// A SETUP reply the peer has not taken yet. Dropped unanswered, it refuses the session with
/// [`Error::Timeout`]: the reply waits only on the peer, so giving up on it means the peer
/// took too long.
struct Unanswered(Option<(Transport, Version, stats::Session)>);

impl Unanswered {
	fn answered(&mut self) {
		self.0 = None;
	}

	/// Close the session with `err`'s wire code, so the peer learns why it was refused.
	fn refuse(&mut self, err: &Error) {
		if let Some((mut session, version, stats)) = self.0.take() {
			close(&mut session, err, Some(version));
			stats.end(err);
		}
	}
}

impl Drop for Unanswered {
	fn drop(&mut self) {
		if let Some((mut session, version, stats)) = self.0.take() {
			close(&mut session, &Error::Timeout, Some(version));
			stats.end(&Error::Timeout);
		}
	}
}

impl PausedHandshake {
	/// The transport, and the version whose codes close it.
	fn transport(&self) -> (Transport, Version) {
		match self {
			Self::LiteBare { session, version } | Self::LiteSetup { session, version, .. } => {
				(session.clone(), (*version).into())
			}
			Self::Ietf(paused) => (paused.session.clone(), paused.version.into()),
			Self::Negotiated(paused) => (paused.session.clone(), paused.version.into()),
		}
	}
}

/// Close `session` with `err`'s wire code.
fn close(session: &mut Transport, err: &Error, version: Option<Version>) {
	let error = SessionError::from(err);
	let code = version.map_or_else(|| error.to_code(), |version| version.session_code(&error));
	session.close(code, &err.to_string());
}

impl Drop for Handshake {
	// A dropped request would otherwise leave the client hanging until its idle
	// timeout: it already sent SETUP and is waiting on a response. Reject loudly.
	fn drop(&mut self) {
		if let Some(inner) = self.inner.take() {
			tracing::warn!("Handshake dropped without ok() or close(); rejecting the session");
			inner.close(Error::Stream(crate::StreamError::Cancel));
		}
	}
}

#[cfg(test)]
mod tests;
