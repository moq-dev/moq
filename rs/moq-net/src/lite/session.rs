use crate::driver::Transport;
use crate::origin;
use crate::transport::poll::Session as _;
use crate::{
	Error, Hop, SessionError, bandwidth,
	coding::{Closing, Reader, Recv, ResetKind, Stream, Writer},
	lite::SessionInfo,
	util::Idle,
};

use std::task::{Poll, ready};

use super::{
	DataType, PeerSetup, Publisher, PublisherConfig, Routes, Setup, Subscriber, SubscriberConfig, SubscriberDriver,
	Version,
	link::{Bridge, Linking, Rights},
};

pub(crate) struct SessionStart {
	pub recv_bandwidth: Option<bandwidth::Weak>,
	/// The peer's PROBE target, which the session's sender probes up to.
	pub peer_target: kio::Consumer<bandwidth::Rate>,
	/// The estimate PROBE reports, published by the session's supervisor.
	pub estimate: kio::Producer<crate::session::Estimate>,
	/// The session's protocol machine over the boxed transport.
	pub driver: Driver,
	/// The session-side GOAWAY halves, stored on the public [`crate::Session`].
	pub goaway: crate::goaway::Handle,
	/// The session's AUTH tokens and grants, stored on the public [`crate::Session`].
	pub auth: crate::auth::Link,
	/// The connection credential presented on `auth`, stored on the public [`crate::Session`].
	pub credential: Option<crate::auth::Credential>,
	/// The implementation the peer's SETUP advertised, stored on the public [`crate::Session`].
	pub peer_implementation: crate::setup::PeerImplementation,
	/// Counts the datagrams the subscriber could route to no datagram track, on a version
	/// with datagrams.
	pub datagrams_unrouted: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
	/// Direct single-session broadcast handle served by the subscriber driver.
	pub direct: crate::session::Direct,
	/// How many announce snapshots the subscriber has yet to land, for [`crate::Session::poll_synced`].
	pub synced: kio::Consumer<usize>,
}

/// Server: reads the peer's single SETUP message off its Setup Stream before starting
/// the session, so the caller can inspect the advertised path (and gate on it) before
/// serving. lite-05+ only.
///
/// Other uni streams racing ahead of SETUP are held for the normal session
/// classifier. QUIC stream credit bounds the held queue.
///
/// Pass the result to [`start`] as its `peer_setup` so capability gating resolves
/// without re-reading SETUP, and every held stream is handed back to the driver.
pub struct SetupAccept {
	version: Version,
	pending: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
	early: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
	setup: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
}

impl SetupAccept {
	/// Start waiting for a `version` peer's SETUP.
	pub fn new(version: Version) -> Self {
		Self {
			version,
			pending: Vec::new(),
			early: Vec::new(),
			setup: None,
		}
	}

	/// The peer's SETUP, with the streams held until it arrived.
	pub fn poll(&mut self, session: &Transport, waiter: &kio::Waiter) -> Poll<Result<AcceptedSetup, Error>> {
		let Self {
			version,
			pending,
			early,
			setup,
		} = self;
		let version = *version;

		let mut accept_error = None;
		// A peer opening streams at once must not hold the task for its whole MAX_STREAMS
		// credit. A yield has woken the task, so the rest are accepted on the next poll.
		let mut budget = kio::coop::Budget::new(32);
		while budget.poll_yield(waiter).is_ready()
			&& let Poll::Ready(stream) = session.poll_accept_uni(waiter)
		{
			match stream {
				Ok(stream) => pending.push(Reader::new(stream, version)),
				Err(err) => {
					accept_error = Some(Error::from_transport(err));
					break;
				}
			}
		}
		let mut index = 0;
		while index < pending.len() {
			let kind = match pending[index].poll_varint_peek(waiter) {
				Poll::Pending => {
					index += 1;
					continue;
				}
				Poll::Ready(Ok(kind)) => kind,
				Poll::Ready(Err(
					Error::Stream(crate::StreamError::Cancel)
					| Error::Stream(_)
					| Error::Remote(_)
					| Error::Transport(_)
					| Error::IdleTimeout
					| Error::Decode(crate::DecodeError::Short),
				)) => {
					pending.swap_remove(index);
					continue;
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			};
			let mut reader = pending.swap_remove(index);
			if kind != DataType::Setup as u64 {
				early.push(reader);
				continue;
			}
			if setup.is_some() {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			ready!(reader.poll_decode::<DataType>(waiter))?;
			reader.set_priority(crate::priority::RECV_CONTROL);
			*setup = Some(reader);
		}
		// A closed transport can still yield a complete buffered SETUP. Decode it
		// before reporting the terminal error from accepting the next stream.
		let result = setup
			.as_mut()
			.map(|reader| reader.poll_decode_sized::<Setup>(waiter))
			.unwrap_or(Poll::Pending);
		let (message, size) = match result {
			Poll::Ready(result) => result?,
			Poll::Pending => match accept_error {
				Some(err) => return Poll::Ready(Err(err)),
				None => return Poll::Pending,
			},
		};
		if session.address() == crate::transport::Address::Uri && message.path.is_some() {
			return Poll::Ready(Err(Error::ProtocolViolation));
		}
		// A stream need not have delivered even its type yet. Keep it intact for the
		// session instead of letting it block SETUP or dropping it at the handoff.
		early.append(pending);
		Poll::Ready(Ok(AcceptedSetup {
			setup: message,
			stream: setup.take().expect("decoded SETUP"),
			size,
			early: std::mem::take(early),
		}))
	}
}

/// [`SetupAccept`] as a future, for tests.
#[cfg(test)]
pub(crate) async fn accept_setup(session: &Transport, version: Version) -> Result<AcceptedSetup, Error> {
	let mut accept = SetupAccept::new(version);
	kio::wait(|waiter| accept.poll(session, waiter)).await
}

/// The peer's pre-read SETUP and the streams held until it arrived.
pub struct AcceptedSetup {
	/// Keep watching after admission, including any bytes buffered with SETUP.
	pub stream: Reader<crate::transport::boxed::RecvStream, Version>,
	/// The SETUP decoded before origin binding.
	pub setup: Setup,
	/// The SETUP's encoded size, counted once the session's stats are known.
	pub size: usize,
	/// Streams with their type still buffered for the session classifier.
	pub early: Vec<Reader<crate::transport::boxed::RecvStream, Version>>,
}

/// Only another byte proves a violation. The session can tear down before FIN arrives.
pub(super) fn poll_trailing(
	reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	waiter: &kio::Waiter,
) -> Poll<Result<(), Error>> {
	match ready!(reader.poll_has_more(waiter)) {
		Ok(true) => Poll::Ready(Err(Error::ProtocolViolation)),
		Ok(false) | Err(_) => Poll::Ready(Ok(())),
	}
}

/// Everything one moq-lite session needs to start.
pub struct Config {
	/// The runtime that arms the session's timers.
	pub runtime: crate::clock::Deadlines,

	/// Where the session's control traffic is counted, even with neither origin set.
	pub stats: crate::stats::Session,

	/// Whether we dialed the session. Only the dialing side, publishing from a
	/// `Link::Local` handle, reports a publication its grant does not cover: a
	/// server's publish origin is everything the peer may read, not what it intends
	/// to push.
	pub client: bool,

	/// The transport carrying the session. Cloned into every loop that outlives
	/// [`start`], so the connection closes when the last of them drops.
	pub session: Transport,

	/// The link whose MoQ service `session` is, which runs in the session's place everything
	/// that says who the two ends are, may do, and claim.
	pub link: Option<Linking>,

	/// The stream used to set up the session, after exchanging setup messages.
	/// NOTE: No longer used in draft-03.
	pub setup_stream: Option<Stream<Transport, Version>>,

	/// We will publish any local broadcasts from this origin, when set.
	pub publish: Option<origin::Consumer>,

	/// We will consume any remote broadcasts, inserting them into this origin, when
	/// set. Traffic stats are attributed through these origin handles: tag them with
	/// `origin::{Consumer, Producer}::with_stats` before calling [`start`].
	pub subscribe: Option<origin::Producer>,

	/// The node id this end assigned the peer, which `Session::peer_node` reports: every
	/// route the session lands is attributed to it, and it stands in for split horizon
	/// wherever the peer declares no id of its own. See `Client::with_peer_node`.
	pub peer_node: crate::NodeId,

	/// The version of the protocol to use.
	pub version: Version,

	/// The capabilities (and optional request path) we advertise in our SETUP message.
	/// Only sent on versions with a Setup Stream (lite-05+); ignored otherwise.
	/// Its `origin` is filled in here from the attached origin handles.
	pub our_setup: Setup,

	/// The peer's SETUP, when it was already read before [`start`] (e.g. a server that
	/// gated on the client's path via [`SetupAccept`]). Seeds the peer-setup slot so
	/// the Setup Stream isn't expected again. `None` reads it from the wire as usual.
	pub peer_setup: Option<AcceptedSetup>,

	/// The session's auth handle, created before [`start`] so a server can take the
	/// peer's token requests during its handshake. Supports AUTH exactly when `version`
	/// does.
	pub auth: crate::auth::Link,
	/// What the peer may make this session hold.
	pub limits: crate::session::Limits,
	/// The viewers whose sum the session sends as its PROBE target.
	pub viewers: bandwidth::Viewers,
}

/// Start a lite session.
///
/// Returns the receive-bandwidth consumer (if any) plus the driver that runs the session.
pub fn start(config: Config) -> Result<SessionStart, Error> {
	let Config {
		runtime,
		stats,
		client,
		session,
		link,
		setup_stream,
		publish,
		subscribe,
		peer_node,
		version,
		mut our_setup,
		peer_setup,
		auth,
		limits,
		viewers,
	} = config;

	let recv_bw = bandwidth::Producer::new();

	let recv_bw_consumer = match version {
		Version::Lite01 | Version::Lite02 => None,
		_ => Some(recv_bw.weak()),
	};

	let recv_bw_for_sub = match version {
		Version::Lite01 | Version::Lite02 => None,
		_ => Some(recv_bw),
	};

	// Declare our Hop ID in SETUP so the peer can serve our subscriptions from a
	// route that does not flow through us. Taken from the caller's real handles
	// before the empty-half defaulting below, since those placeholders carry
	// throwaway ids that never appear in a hop chain. The publish identity is what
	// we stamp onto forwarded announcements, so it wins when both halves are wired
	// (they share it in practice).
	if our_setup.hop.is_none() {
		our_setup.hop = publish
			.as_ref()
			.map(|origin| origin.node())
			.or_else(|| subscribe.as_ref().map(|origin| origin.node()))
			.map(Hop::from);
	}
	// Lite-07 declares a Node ID instead, and only when this session exchanges routes:
	// both halves share one forwarding origin and neither they nor the grant the
	// application admitted the peer under confine it. A server may widen its handles so
	// in-band AUTH can regrant, which leaves the grant as the only record of a scoped peer.
	// A link's own SETUP said so already.
	our_setup.node = match (&link, version.has_routes(), &publish, &subscribe) {
		(Some(link), ..) => link.link.node().map(crate::route::NodeName::new),
		(None, true, Some(publish), Some(subscribe)) => publish.node_id(subscribe).filter(|_| auth.admits_whole()),
		_ => None,
	};
	let routing = our_setup.node.is_some();

	// Without a subscribe origin, only direct requests read from the peer, on any path.
	let mut peer_grant = crate::auth::Grant::default();
	peer_grant.publish = subscribe
		.as_ref()
		.map(|origin| origin.allowed())
		.unwrap_or_else(crate::Prefixes::all);
	peer_grant.subscribe = publish.as_ref().map(|origin| origin.allowed()).unwrap_or_default();

	// Always run both loops so inbound control (Subscribe/Announce/Probe/Goaway)
	// and GROUP streams are accepted regardless of which halves the caller wired.
	// An unset half gets an empty origin: an empty publish origin announces nothing
	// (and answers the peer's announce-interest with an empty set), and an empty
	// subscribe origin issues no ANNOUNCE_PLEASE.
	let publish = publish.unwrap_or_else(|| origin::Producer::detached().consume().with_stats(stats.clone()));
	let collect = subscribe.is_none();
	let subscribe = subscribe.unwrap_or_else(|| origin::Producer::detached().with_stats(stats.clone()));
	// Budgets of its own, so what the peer publishes crowds out no other session.
	let subscribe = subscribe.with_live_edges(limits.live_edges);
	let direct_params = subscribe.direct_params();
	// Tagged before discovery takes its first snapshots, so none goes uncounted.
	let (landing, synced) = crate::model::Landing::new();
	let subscribe = subscribe.with_landing(landing);
	let subscriptions = crate::session::Slots::default().with_stats(publish.stats(), crate::stats::Cap::Subscriptions);
	let ranges = limits.ranges.map(crate::session::Slots::new).unwrap_or_default();
	let announces =
		crate::session::Slots::new(limits.announces).with_stats(subscribe.stats(), crate::stats::Cap::Announces);
	let announce_bytes = crate::session::Slots::new(limits.announce_bytes);
	let tracks = crate::session::Slots::new(limits.tracks).with_stats(subscribe.stats(), crate::stats::Cap::Tracks);

	// Publisher and Subscriber each derive their identity from their own
	// attached origin (publish.info / subscribe.info). This is what gets
	// stamped onto outbound hops and checked against incoming hops, so it
	// must be stable across every session that shares the local origin.
	// Required for cross-session cluster loop detection.
	// Shared slot for the peer's SETUP (lite-05+). The subscriber writes it when it
	// reads the peer's Setup stream; capability-gated streams (PROBE) wait on it.
	// When the caller already read it (a gated server accept), seed the slot so the
	// Setup stream isn't expected on the wire again.
	let peer_implementation = crate::setup::PeerImplementation::default();
	let peer_setup_slot = match &link {
		Some(link) => PeerSetup::tagged(client, session.address(), link.link.tag()),
		None => PeerSetup::new(client, session.address()),
	};
	let mut peer_setup_slot = peer_setup_slot
		.offer_ietf(our_setup.ietf)
		.offer_track_resync(our_setup.track_resync)
		.with_implementation(peer_implementation.clone());
	// Without AUTH, the server checks a client's credential before its SETUP, which the
	// client reads only after going live. With AUTH, the AUTH_OK to the connection's own
	// credential accepts it. Lite-03/04 have neither, and lite-01/02 answered in the
	// negotiation SETUP already read.
	if client && version.has_setup_stream() && !version.has_auth() {
		peer_setup_slot = peer_setup_slot.accepting(auth.clone());
	} else if client && version.has_auth() {
		auth.await_acceptance();
	} else if client && matches!(version, Version::Lite03 | Version::Lite04) {
		auth.silent();
	}
	// A version without a Setup Stream advertises nothing, so there is nothing to wait for.
	if !version.has_setup_stream() {
		peer_implementation.set(None);
	}
	let (early, trailing) = if let Some(accepted) = peer_setup {
		peer_setup_slot.set(accepted.setup)?;
		(accepted.early, Some(accepted.stream))
	} else {
		(Vec::new(), None)
	};
	let peer_setup = peer_setup_slot;

	// GOAWAY wiring: the public Session holds one half (send trigger, received
	// signal), the protocol tasks below hold the other. Only the server may
	// name a redirect URI.
	let (goaway_handle, goaway) = crate::goaway::Handle::new(!client);
	let goaway_handle = match routing {
		true => goaway_handle.with_relay(peer_setup.relay()),
		false => goaway_handle,
	};

	// Read out before the setup machine takes ownership below.
	let our_cost = our_setup.cost;

	// Present the connection's own credential (the empty token) right away, so
	// both sides learn their grant without waiting on the app.
	let setup_token = match version.has_auth() {
		true => Some(auth.present(bytes::Bytes::new(), true)?),
		false => None,
	};

	let (rights, keeper) = match link {
		Some(Linking { link, keeper }) => {
			let setup = setup_token.clone().ok_or(Error::Version)?;
			(
				Some(std::sync::Arc::new(Rights::new(link, auth.clone(), setup))),
				Some(keeper),
			)
		}
		None => (None, None),
	};

	let estimate = kio::Producer::default();
	let publisher = Publisher::new(PublisherConfig {
		link: rights.clone(),
		probe: our_setup.probe,
		estimate: estimate.passive(),
		runtime: runtime.clone(),
		session: session.clone(),
		origin: publish,
		version,
		peer_setup: peer_setup.clone(),
		goaway: goaway.clone(),
		peer_node,
		auth: auth.clone(),
		peer_grant,
		client,
		subscriptions,
		ranges,
	});
	let peer_target = publisher.peer_target();
	let subscriber = Subscriber::new(SubscriberConfig {
		link: rights.clone(),
		runtime: runtime.clone(),
		session: session.clone(),
		origin: subscribe,
		recv_bandwidth: recv_bw_for_sub,
		version,
		peer_setup: peer_setup.clone(),
		peer_node,
		// Local policy for what pulling from this peer costs. Set only when we
		// configured a price; otherwise the subscriber charges what the peer declared
		// for its own egress.
		cost: our_cost,
		going_away: goaway.going_away().clone(),
		auth: auth.clone(),
		announces,
		announce_bytes,
		tracks,
		viewers,
	});
	let datagrams_unrouted = version.has_datagrams().then(|| subscriber.datagrams_unrouted.clone());
	let direct = crate::session::Direct {
		queue: subscriber.direct.clone(),
		params: direct_params,
		kinds: version.has_datagram_tracks(),
		meta: version.has_meta(),
		live: Default::default(),
		collect,
	};

	// SendSetup only logs a failure, so refuse a SETUP that cannot encode (one past the
	// size bound, such as a long implementation or path) here rather than leave the peer waiting.
	if version.has_setup_stream() && rights.is_none() {
		crate::coding::Encode::encode(
			&our_setup,
			&mut crate::coding::Encoder::new(&mut Vec::new(), version.into()),
			version,
		)?;
	}

	let routes = match (&rights, keeper) {
		(Some(rights), Some(keeper)) => Routes::Link(rights.clone(), keeper),
		_ => Routes::Streams(publisher.route_publish({
			use super::subscriber::route_stream::Start;
			match (routing, &our_setup.token) {
				(true, _) => Start::Routing,
				(false, Some(_)) => Start::Granted,
				(false, None) => Start::Now,
			}
		})),
	};
	let beside = match rights {
		Some(rights) => Beside::Link(Box::new(Bridge::new(rights, peer_setup, goaway))),
		None => Beside::Streams {
			auth: Box::new(Present {
				stats: stats.clone(),
				runtime: runtime.clone(),
				version,
				handle: auth.clone(),
				tokens: kio::Tasks::new(),
				violation: Default::default(),
				started: false,
				_setup: setup_token.clone(),
			}),
			setup: version
				.has_setup_stream()
				.then(|| Box::new(SendSetup::new(session.clone(), our_setup, version, stats.clone()))),
			goaway: Drain::Idle(goaway),
			session_stream: setup_stream.map(|stream| Box::new(stream.with_stats(&stats))),
		},
	};
	let driver = Driver {
		auth: auth.clone(),
		beside,
		ended: None,
		version,
		stats,
		publisher,
		subscriber: SubscriberDriver::new(subscriber, early, trailing, client, routes),
		control: None,
		receiving: None,
	};

	Ok(SessionStart {
		recv_bandwidth: recv_bw_consumer,
		peer_target,
		estimate,
		driver,
		goaway: goaway_handle,
		auth,
		credential: setup_token,
		peer_implementation,
		datagrams_unrouted,
		direct,
		synced,
	})
}

/// The lite session driver: one poll function racing every protocol arm, in
/// place of a task set of boxed futures.
pub(crate) struct Driver {
	auth: crate::auth::Link,
	beside: Beside,
	/// How the session ended, once it did: received streams drain, then this is the result.
	ended: Option<Result<(), Error>>,
	/// The negotiated version and the stats context naming the transport, for the closing log.
	version: Version,
	stats: crate::stats::Session,
	publisher: Publisher,
	subscriber: SubscriberDriver,
	/// Skips auth, SETUP, GOAWAY and the legacy session stream while nothing they wait on
	/// changed: most polls only move the publisher's streams.
	pub(crate) control: Option<Box<Idle>>,
	/// Skips the subscriber likewise.
	pub(crate) receiving: Option<Box<Idle>>,
}

/// Who runs what a session says beside its broadcasts.
enum Beside {
	/// The session, on streams of its own.
	Streams {
		/// Presenting our tokens, one AUTH stream each. Boxed, so a session over a link keeps
		/// no room for it.
		auth: Box<Present>,
		/// Advertising our capabilities, or `None` once sent (or on a version with no
		/// Setup Stream). Boxed, so the session keeps no room for it once sent.
		setup: Option<Box<SendSetup>>,
		/// Sending our single GOAWAY if the drain trigger fires.
		goaway: Drain,
		/// The legacy session stream (pre-lite-03). Only its *error* ends the race, so
		/// the publisher and subscriber keep running while it sits idle. Boxed, so a
		/// current version keeps no room for it.
		session_stream: Option<Box<Stream<Transport, Version>>>,
	},
	/// The link beneath it. Boxed, so a session with none keeps no room for it.
	Link(Box<Bridge>),
}

impl Beside {
	/// Ready only with the error that ends the session.
	fn poll(&mut self, session: &Transport, waiter: &kio::Waiter) -> Poll<Error> {
		let Self::Streams {
			auth,
			setup,
			goaway,
			session_stream,
		} = self
		else {
			if let Self::Link(link) = self {
				link.poll(waiter);
			}
			return Poll::Pending;
		};
		// Presenting tokens ends the session only when the peer breaks the protocol.
		if let Poll::Ready(err) = auth.poll(session, waiter) {
			return Poll::Ready(err);
		}

		// The send-side machines never end the session; completion just retires them.
		if let Some(sending) = setup
			&& sending.poll(waiter).is_ready()
		{
			*setup = None;
		}
		goaway.poll(session, auth, waiter);

		match session_stream {
			Some(stream) => poll_session_stream(stream, waiter),
			None => Poll::Pending,
		}
	}
}

impl Driver {
	pub(crate) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = match &self.ended {
			Some(res) => res.clone(),
			None => {
				let res = std::task::ready!(self.poll_protocol(waiter));
				self.end(res)
			}
		};
		// Closing the transport first bounds every read, including when a control
		// stream ended the protocol while the connection itself was still live.
		// Keep control machines and their subscription entries until data drains,
		// whichever side closed it.
		std::task::ready!(self.subscriber.poll_drain(waiter));
		// A clean close, by dropping or draining here or by the peer, cuts off what is
		// still arriving with the cancelled session either way.
		self.subscriber.abort(match &res {
			Err(err) if !self.publisher.session().closing().is_local() => err,
			_ => &Error::Session(SessionError::Cancel),
		});
		Poll::Ready(res)
	}

	/// Close the transport over the protocol's result `res`, which ends the session.
	fn end(&mut self, res: Result<(), Error>) -> Result<(), Error> {
		// The machine's last act reports the outcome to the peer through the transport.
		let session = self.publisher.session();
		let (version, transport) = (self.version, self.stats.transport());
		self.subscriber.close_direct();
		self.auth.close(match &res {
			Ok(()) => Error::Stream(crate::StreamError::Cancel),
			Err(err) => err.clone(),
		});
		match &res {
			Err(err @ (Error::Transport(_) | Error::IdleTimeout)) => {
				tracing::info!(%err, %version, transport, "session terminated");
				session.abort(err, SessionError::Internal.to_code(), "");
			}
			Err(err) => {
				if session.closing().is_local() {
					tracing::info!("session closed");
				} else {
					tracing::warn!(%err, %version, transport, "session error");
				}
				session.abort(
					err,
					crate::lite::error::to_session_code(&SessionError::from(err)),
					err.to_string().as_ref(),
				);
			}
			_ => {
				tracing::info!("session closed");
				session.abort(
					&Error::Stream(crate::StreamError::Cancel),
					SessionError::Cancel.to_code(),
					"",
				);
			}
		}
		self.ended = Some(res.clone());
		res
	}

	/// Start withdrawing this session's announcements.
	pub(crate) fn close(&self) {
		self.publisher.close();
	}

	/// Whether no stream still owes the peer data, for a draining close.
	pub(crate) fn drained(&self) -> bool {
		self.publisher.drained()
	}

	fn poll_protocol(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Everything the gated halves wait on wakes them, so neither gate is ever disarmed. Work
		// one half's own arms hand each other settles within its read or wakes it again.
		let control = Idle::poll(&mut self.control, waiter, |waiter| {
			self.beside.poll(self.publisher.session(), waiter)
		});
		if let Poll::Ready(err) = control {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(res) = self.publisher.poll(waiter) {
			return Poll::Ready(res);
		}
		Idle::poll(&mut self.receiving, waiter, |waiter| self.subscriber.poll(waiter))
	}
}

impl Drop for Driver {
	fn drop(&mut self) {
		// Dropped without finishing: release anything still waiting on a token.
		self.auth.close(Error::Stream(crate::StreamError::Cancel));
	}
}

/// Opens one AUTH stream per token this side presents.
struct Present {
	stats: crate::stats::Session,
	runtime: crate::clock::Deadlines,
	version: Version,
	handle: crate::auth::Link,
	tokens: kio::Tasks<PresentToken>,
	/// Set by a token whose peer broke the protocol, which ends the session.
	violation: kio::Lock<Option<Error>>,
	/// Whether the first poll decided who answers the peer's tokens.
	started: bool,
	/// The connection's own credential, held for the life of the session.
	_setup: Option<crate::auth::Credential>,
}

impl Present {
	/// Resolve only when a token's peer broke the protocol.
	fn poll(&mut self, session: &Transport, waiter: &kio::Waiter) -> Poll<Error> {
		if !self.started {
			// Decided once, before any AUTH stream can be accepted: the app took the
			// requests before running the driver, or the session answers itself.
			let _ = self.handle.acceptor();
			self.started = true;
		}
		while let Poll::Ready(Some((id, token))) = self.handle.poll_opening(waiter) {
			self.tokens.push(PresentToken {
				stats: self.stats.clone(),
				runtime: self.runtime.clone(),
				session: session.clone(),
				version: self.version,
				handle: self.handle.clone(),
				violation: self.violation.clone(),
				id,
				open: Default::default(),
				state: PresentState::Open { token, answered: false },
			});
		}
		let _ = self.tokens.poll(waiter);
		// A token sets it from inside the poll above, so nothing needs waking.
		match self.violation.lock().take() {
			Some(err) => Poll::Ready(err),
			None => Poll::Pending,
		}
	}
}

/// One token's AUTH stream: send the token, then track the grant until either
/// side ends it.
struct PresentToken {
	stats: crate::stats::Session,
	runtime: crate::clock::Deadlines,
	session: Transport,
	version: Version,
	handle: crate::auth::Link,
	violation: kio::Lock<Option<Error>>,
	id: u64,
	/// Its place in line for the peer's stream credit while a request stream opens.
	open: crate::transport::open::Open,
	state: PresentState,
}

#[cfg_attr(
	target_pointer_width = "64",
	expect(
		clippy::large_enum_variant,
		reason = "each active token holds its AUTH stream for the grant's lifetime, so boxing would add an allocation per presentation"
	)
)]
enum PresentState {
	Open {
		token: bytes::Bytes,
		/// The peer already replied to this token, so it knows AUTH: a retry's stream lost
		/// before its reply is not the peer predating AUTH.
		answered: bool,
	},
	Run {
		stream: Stream<Transport, Version>,
		answered: bool,
	},
	/// Refused for a reason that may pass, or its stream lost: present it again once the
	/// deadline fires.
	Retry {
		deadline: crate::clock::Deadline,
		answered: bool,
	},
	Done,
}

impl kio::Task for PresentToken {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let err = ready!(self.poll_present(waiter));
			let answered = matches!(
				self.state,
				PresentState::Open { answered: true, .. }
					| PresentState::Run { answered: true, .. }
					| PresentState::Retry { answered: true, .. }
			);
			if let PresentState::Run { stream, .. } = std::mem::replace(&mut self.state, PresentState::Done) {
				stream.writer.abort(&Error::Stream(crate::StreamError::Cancel));
			}
			// The session is ending, which took the stream with it: no verdict on the token.
			// The driver's close ends every token with the real reason; ending it here would
			// first empty the union, and a broadcast judged on that wakeup would read as
			// published outside the grant.
			if self.session.poll_ending(&kio::Waiter::noop()).is_ready() {
				return Poll::Ready(());
			}
			if let Some(delay) = self.handle.retry(self.id, &err) {
				tracing::debug!(%err, ?delay, "auth token presenting again");
				self.state = PresentState::Retry {
					deadline: crate::clock::Deadline::after(&self.runtime, delay),
					answered,
				};
				continue;
			}
			tracing::debug!(%err,"auth token ended");
			self.handle.ended(self.id, err);
			return Poll::Ready(());
		}
	}
}

impl PresentToken {
	fn violation(&self) -> Poll<Error> {
		self.violation.lock().get_or_insert(Error::ProtocolViolation);
		Poll::Ready(Error::ProtocolViolation)
	}

	/// Run the stream, resolving with why the token ended.
	fn poll_present(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		let mut budget = kio::coop::Budget::new(32);
		loop {
			// Withdrawal must wake a presentation even while opening the stream
			// or flushing AUTH. Neither wait has to make progress on its own.
			if self.handle.poll_withdrawn(self.id, waiter).is_ready() {
				return Poll::Ready(Error::Stream(crate::StreamError::Cancel));
			}
			match &mut self.state {
				PresentState::Open { token, answered } => {
					// After a GOAWAY, sent or received, the peer must not see new streams.
					if !self.handle.active() {
						return Poll::Ready(Error::GoingAway);
					}
					let token = token.clone();
					let answered = *answered;
					let mut stream =
						match ready!(Stream::poll_open(&self.session, &mut self.open, self.version, waiter)) {
							Ok(stream) => stream,
							Err(err) => return Poll::Ready(err),
						};
					stream = stream.with_stats(&self.stats);
					let res = stream
						.writer
						.buffer(&super::ControlType::Auth)
						.and_then(|()| stream.writer.buffer(&super::Auth { token }));
					if let Err(err) = res {
						return Poll::Ready(err);
					}
					self.state = PresentState::Run { stream, answered };
				}
				PresentState::Run { stream, answered } => {
					if let Err(err) = ready!(stream.writer.poll_flush(waiter)) {
						return Poll::Ready(err);
					}
					let reply = match ready!(stream.reader.poll_recv::<super::AuthReply>(waiter)) {
						Recv::Message(reply) => reply,
						// The peer ended the grant without revoking it, or closed without
						// ever answering (mapped to unsupported by the caller).
						Recv::Ended if *answered => {
							self.handle.finished(self.id);
							return Poll::Ready(Error::Stream(crate::StreamError::Cancel));
						}
						Recv::Ended => return Poll::Ready(Error::Stream(crate::StreamError::NotSupported)),
						// Older peers refuse an unknown AUTH stream before any reply. Local eviction is retryable.
						Recv::Reset(_, ResetKind::Stream(_)) if !*answered && !stream.reader.evicted() => {
							return Poll::Ready(Error::Stream(crate::StreamError::NotSupported));
						}
						Recv::Reset(err, _) => return Poll::Ready(err),
						Recv::Malformed(_) | Recv::Truncated(_) => return self.violation(),
					};
					match reply {
						super::AuthReply::Ok(ok) => {
							// The expiry is the peer's number: one past the local clock's range
							// is malformed, not a reason to panic.
							let expires = match ok.expires.map(|expires| kio::clock::wall().checked_add(expires)) {
								Some(None) => return self.violation(),
								expires => expires.flatten(),
							};
							*answered = true;
							let mut grant = crate::auth::Grant::default();
							grant.publish = ok.publish;
							grant.subscribe = ok.subscribe;
							grant.expires = expires;
							self.handle.granted(self.id, grant);
							// Each grant recomputes the session's permits, so a peer streaming
							// them must not hold the session's other tasks.
							ready!(budget.poll_yield(waiter));
						}
						super::AuthReply::Error(refused) => {
							let err = match crate::SessionError::from_code(refused.code) {
								crate::SessionError::Unsupported => Error::Stream(crate::StreamError::NotSupported),
								code => {
									self.handle.refused(self.id, refused.undecided());
									Error::Session(code)
								}
							};
							tracing::warn!(%err, reason = %refused.reason, "auth token refused");
							*answered = true;
							return Poll::Ready(err);
						}
					}
				}
				PresentState::Retry { deadline, answered } => {
					ready!(deadline.poll(waiter));
					let answered = *answered;
					let token = match self.handle.reopen(self.id) {
						Ok(token) => token,
						Err(err) => return Poll::Ready(err),
					};
					self.state = PresentState::Open { token, answered };
				}
				PresentState::Done => return Poll::Ready(Error::Stream(crate::StreamError::Cancel)),
			}
		}
	}
}

/// Drain SessionInfo updates off the legacy session stream, resolving only when
/// the stream dies (a FIN counts: the peer abandoned the session).
// TODO do something useful with the updates
fn poll_session_stream(stream: &mut Stream<Transport, Version>, waiter: &kio::Waiter) -> Poll<Error> {
	// A yield only skips this arm: the rest of the driver still runs this turn.
	let mut budget = kio::coop::Budget::new(32);
	loop {
		ready!(budget.poll_yield(waiter));
		match ready!(stream.reader.poll_recv::<SessionInfo>(waiter)) {
			Recv::Message(_) => {}
			Recv::Ended => return Poll::Ready(Error::Stream(crate::StreamError::Cancel)),
			Recv::Reset(err, _) => return Poll::Ready(err),
			Recv::Malformed(_) | Recv::Truncated(_) => return Poll::Ready(Error::ProtocolViolation),
		}
	}
}

/// Advertise our capabilities on a uni Setup Stream, then FIN. Best-effort: an
/// error is logged and the machine finishes; the peer falls back to "no
/// capabilities" for us.
struct SendSetup {
	stats: crate::stats::Session,
	version: Version,
	session: Transport,
	setup: Setup,
	open: crate::transport::open::Open,
	state: SendSetupState,
}

#[kio::machine(self.state: SendSetupState)]
impl SendSetup {
	fn new(session: Transport, setup: Setup, version: Version, stats: crate::stats::Session) -> Self {
		Self {
			stats,
			version,
			session,
			setup,
			open: Default::default(),
			state: SendSetupState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match ready!(self.poll_send(waiter)) {
			Ok(()) => {}
			Err(err) => tracing::debug!(%err, "failed to send setup"),
		}
		Poll::Ready(())
	}

	fn poll_send(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Waiting for stream credit on our own session handle.
		let stream = wait!(Open => self.session.poll_open_uni(&mut self.open, waiter, Default::default()))
			.map_err(Error::from_transport)?;
		let mut writer: Writer<crate::transport::boxed::SendStream, Version> =
			Writer::new(stream, self.version).with_stats(&self.stats);
		writer.buffer(&super::DataType::Setup)?;
		writer.buffer(&self.setup)?;
		// Flushing the buffered SETUP, then FIN and wait for the acknowledgement (a
		// reset racing the FIN would discard the unacked message).
		wait!(Flush => writer.poll_flush(waiter))?;
		let mut closing: Closing<crate::transport::boxed::SendStream, Version> = writer.closing()?;
		Poll::Ready(wait!(Close => closing.poll(waiter)))
	}
}

/// Where our single GOAWAY stands. The session supervisor enforces the deadline
/// independently, including on versions with no GOAWAY message.
enum Drain {
	/// Waiting for the drain trigger.
	Idle(crate::goaway::Protocol),
	/// Boxed, so a session that is not draining keeps no room for the stream.
	Sending(Box<SendGoaway>),
	Done,
}

impl Drain {
	/// Send our GOAWAY once the drain trigger fires.
	fn poll(&mut self, session: &Transport, auth: &Present, waiter: &kio::Waiter) {
		if let Self::Idle(goaway) = self {
			let Poll::Ready(payload) = goaway.poll_triggered(waiter) else {
				return;
			};
			*self = match payload {
				Some(payload) if auth.version.has_goaway() => Self::Sending(Box::new(SendGoaway::new(
					session.clone(),
					payload,
					auth.version,
					auth.stats.clone(),
				))),
				_ => Self::Done,
			};
		}
		if let Self::Sending(goaway) = self
			&& goaway.poll(waiter).is_ready()
		{
			*self = Self::Done;
		}
	}
}

/// Send our single GOAWAY, once the drain trigger fired.
struct SendGoaway {
	stats: crate::stats::Session,
	version: Version,
	payload: crate::goaway::Goaway,
	/// Opening a stream and watching the session close each need their own handle.
	closed: Transport,
	session: Transport,
	open: crate::transport::open::Open,
	state: SendGoawayState,
}

#[kio::machine(self.state: SendGoawayState)]
impl SendGoaway {
	fn new(session: Transport, payload: crate::goaway::Goaway, version: Version, stats: crate::stats::Session) -> Self {
		Self {
			stats,
			version,
			payload,
			closed: session.clone(),
			session,
			open: Default::default(),
			state: SendGoawayState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		#[every_poll]
		if self.closed.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}

		let mut stream: Stream<Transport, Version> = match wait!(Open => Stream::poll_open(&self.session, &mut self.open, self.version, waiter))
		{
			Ok(stream) => stream,
			Err(err) => {
				tracing::warn!(%err, "failed to send goaway");
				return Poll::Ready(());
			}
		};
		stream = stream.with_stats(&self.stats);
		let msg = super::Goaway {
			uri: std::borrow::Cow::Borrowed(self.payload.uri()),
		};
		if let Err(err) = stream
			.writer
			.buffer(&super::ControlType::Goaway)
			.and_then(|()| stream.writer.buffer(&msg))
		{
			tracing::warn!(%err, "failed to send goaway");
			return Poll::Ready(());
		}

		let flushed: Result<(), Error> = wait!(Flush => stream.writer.poll_flush(waiter));
		let Stream { writer, reader } = stream;
		// Dropping the reader stops the peer's half, so it waits for the message to land too.
		let reader: Reader<crate::transport::boxed::RecvStream, Version> = reader;
		let mut closing: Closing<crate::transport::boxed::SendStream, Version> =
			match flushed.and_then(|()| writer.closing()) {
				Ok(closing) => closing,
				Err(err) => {
					tracing::warn!(%err, "failed to send goaway");
					return Poll::Ready(());
				}
			};
		let closed = wait!(Close => closing.poll(waiter));
		drop(reader);
		if let Err(err) = closed {
			tracing::warn!(%err, "failed to send goaway");
		}
		Poll::Ready(())
	}
}

#[cfg(test)]
mod tests;
