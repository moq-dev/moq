use super::*;

pub(in super::super) struct PublisherConfig {
	/// The link the session runs over, when it does.
	pub link: Option<Arc<super::super::link::Rights>>,
	/// The runtime that arms the publisher's timers.
	pub runtime: crate::clock::Deadlines,
	pub session: Transport,
	/// The origin we read local broadcasts from. Traffic stats are attributed
	/// through this handle: tag it with [`origin::Consumer::with_stats`] first.
	pub origin: origin::Consumer,
	pub version: Version,
	pub probe: lite::ProbeLevel,
	/// The peer's SETUP (lite-05+), shared with the subscriber half that reads
	/// it. Carries the peer's declared origin id for split-horizon serving.
	pub peer_setup: super::super::PeerSetup,
	/// Receive-side GOAWAY signal: recorded when the peer's Goaway stream arrives.
	pub goaway: crate::goaway::Protocol,
	/// The node id this end assigned the peer, which `Session::peer_node` reports: every
	/// route the session lands is attributed to it, and it stands in for split horizon
	/// wherever the peer declares no id of its own. See `Client::with_peer_node`.
	pub peer_node: crate::NodeId,
	/// Our tokens' grants, which bound what we announce and serve, and the app's
	/// claim on answering the peer's tokens.
	pub auth: crate::auth::Link,
	/// What the default acceptor grants the peer's connection credential.
	pub peer_grant: crate::auth::Grant,
	/// The supervisor's estimate, which a PROBE stream follows.
	pub estimate: kio::ProducerPassive<crate::session::Estimate>,
	/// Whether we dialed: only then, from a `Link::Local` handle, do we report a
	/// publication outside our grant.
	pub client: bool,
	/// Counts the subscriptions the peer holds, for the session's subscriptions peak.
	pub subscriptions: crate::session::Slots,
	/// Bounds the ranges the peer's subscriptions list beyond the first of each.
	pub ranges: crate::session::Slots,
}

#[cfg(test)]
impl PublisherConfig {
	/// A server's session on the simulated clock with an origin of its own and no limits, for
	/// tests to override.
	pub(super) fn test(session: impl crate::transport::poll::Boxable, version: Version) -> Self {
		use crate::model::ProduceTest;
		Self {
			link: None,
			runtime: crate::clock::sim(),
			session: Transport::new(session),
			origin: crate::Hop::random().produce().consume(),
			version,
			probe: lite::ProbeLevel::None,
			peer_setup: super::super::PeerSetup::new(false, crate::transport::Address::Setup),
			goaway: crate::goaway::Handle::new(true).1,
			peer_node: crate::NodeId::TEST_PEER,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			estimate: kio::Producer::default().passive(),
			client: false,
			subscriptions: Default::default(),
			ranges: Default::default(),
		}
	}
}

/// Context shared by every control-stream child.
pub(super) struct Shared {
	link: Option<Arc<super::super::link::Rights>>,
	pub(super) probe: lite::ProbeLevel,
	// IDs live exactly as long as their requests, bounded by the peer's stream credit.
	pub(super) subscribe_ids: Mutex<BTreeSet<u64>>,
	/// Lite-07: those a relay may continue as its route moves.
	pub(super) handovers: Handovers,
	client: bool,
	pub(super) withdrawal: crate::session::Withdrawal,
	pub(super) session: Transport,
	// Shared with the route layer: the handle is large, and a session holds it in several places.
	pub(super) origin: Arc<origin::Consumer>,
	pub(super) self_origin: Hop,
	// The peer's SETUP, read for the origin id it declared. Used to serve the
	// peer from a source whose chain excludes them, keeping the data plane on
	// the same split-horizon rule as the announces we send them.
	pub(super) peer_setup: super::super::PeerSetup,
	// The identity assigned to the peer (a fresh per-session id, or one the caller
	// pinned with `with_peer_node`), standing in wherever the
	// peer declines to declare one. Backs both the announce filter and the serving
	// origin, so a peer that names itself nowhere on the wire is still split-horizoned.
	pub(super) peer_node: crate::NodeId,
	// The excluded origin handle, resolved once: the peer sends exactly one
	// SETUP, so its declared id never changes for the session. Boxed, so a session
	// that was asked for nothing keeps no room for it.
	serving: std::sync::OnceLock<Box<origin::Consumer>>,
	pub(super) priority: PriorityQueue,
	pub(super) version: Version,
	goaway: crate::goaway::Protocol,
	pub(super) auth: crate::auth::Link,
	peer_grant: crate::auth::Grant,
	// Control streams still serving the peer data, which a draining close waits for.
	pub(super) owed: AtomicUsize,
	// The subscriptions the peer holds, counted for the stats peak.
	pub(super) subscriptions: crate::session::Slots,
	// The ranges those list beyond the first of each, up to `session::Limits::ranges`.
	pub(super) ranges: crate::session::Slots,
	/// Holds this session's listings: one per broadcast, the newest replacing the rest.
	pub(super) lister: crate::broadcast::Owner,
	pub(super) estimate: kio::ProducerPassive<crate::session::Estimate>,
	/// The peer's latest PROBE target, which the session's sender probes up to.
	pub(super) peer_target: kio::Producer<crate::bandwidth::Rate>,
	/// How many PROBE streams the peer has opened, which numbers them: only the last is
	/// served, and only its target counts.
	pub(super) probes: kio::Shared<u64>,
	/// The AUTH streams the peer holds, up to `session::MAX_AUTH_STREAMS`.
	auths: crate::session::Slots,
	/// The ANNOUNCE_REQUEST streams the peer holds, up to `session::MAX_DISCOVERY_STREAMS`.
	discoveries: crate::session::Slots,
	/// The announce cursors those streams share.
	pub(super) feeds: origin::Feeds,
	/// Lite-05/06: the datagram tracks answered TRACKs hold for their SUBSCRIBEs.
	pub(super) held_datagrams: HeldDatagrams,
}

/// The floor of a subscription's read cursor for the wire serving it.
///
/// On lite-06 there is nothing to do: `Consumer::subscribe` resolves the cursor from the
/// subscription itself, at the oldest group its own max delay still considers fresh, floored
/// at the group it named.
///
/// Pre-06 wires are the exception: their drafts define an absent `Group Start` as the
/// latest group, so say so explicitly rather than letting the budget reach back. Lite03-05
/// carry a `Subscriber Max Age`, but there it is a staleness tolerance only, and Lite01/02
/// carry none.
///
/// `latest` is the newest group known once the track resolves, which a SUBSCRIBE can beat, as
/// one a relay serves from a copy still fetching upstream, or on lite-05 one sent alongside its
/// TRACK. It includes a largest the upstream's answer reported, whether or not the copy already
/// held a group, so a join starts at the same group warm or cold. A newer group the answer
/// brings later is not waited for.
pub(super) fn cursor_floor(version: Version, start_group: Option<u64>, latest: Option<u64>) -> u64 {
	if version.resolves_start() || start_group.is_some() {
		return 0;
	}
	latest.unwrap_or(0)
}

impl Shared {
	/// Record the target PROBE stream `stream` sent, which only a session with a sender acts
	/// on, unless a later stream replaced it.
	pub(super) fn set_peer_target(&self, stream: u64, target: crate::bandwidth::Rate) {
		let latest = self.probes.read();
		if *latest != stream {
			return;
		}
		// An error means nothing follows the target, which is then moot.
		if let Ok(mut current) = self.peer_target.write()
			&& *current != target
		{
			*current = target;
		}
	}

	/// The routes a request for `identity` at `broadcast` resolves through when it names
	/// the node `node` that claims it: this node's own when it serves the claim itself,
	/// else the claim it follows to `node`. `None` when nothing reaches that node or the
	/// way would lead back to the peer. A request naming no node resolves through any
	/// route, unless it pins an identity whose tier the router knows blocked, as when a
	/// newer epoch no route reaches outranks the rest: it is then `None` too. Waits while the
	/// session the request would leave on has yet to serve the claim, whether or not the
	/// request names a node.
	pub(super) fn poll_node_filter(
		&self,
		origin: origin::Consumer,
		broadcast: &crate::Path,
		identity: Option<&crate::Identity>,
		node: Option<crate::route::NodeName>,
		waiter: &kio::Waiter,
	) -> Poll<Option<origin::Consumer>> {
		let claim = origin.resolve(broadcast).zip(identity.cloned());
		let Some(node) = node else {
			// The node shows a peer's claim to the sessions it reaches before the session
			// serving it lands its route in the origin, each on its own task. A peer that
			// asks the moment it hears must find that route, not an origin without one.
			if let Some(claim) = claim {
				let node = origin.route_node();
				let tag = self.peer_setup.tag();
				let via = ready!(node.poll_forward(tag, None, &claim, waiter));
				// The origin filters out the peer's own and hidden routes before ranking
				// epochs. Only fall back if it can still serve the winning tier or the
				// router knows no claim of this identity.
				if via.is_none() && node.blocks_for(tag, &claim) {
					return Poll::Ready(None);
				}
			}
			return Poll::Ready(Some(origin));
		};
		// A node is named for the claim of one identity.
		let Some(claim) = claim else {
			return Poll::Ready(None);
		};
		let via = ready!(
			origin
				.route_node()
				.poll_forward(self.peer_setup.tag(), Some(node), &claim, waiter)
		);
		Poll::Ready(via.map(|via| {
			let filter = match via {
				crate::route::node::Via::Here => origin::NodeFilter::Own,
				crate::route::node::Via::Route { node, .. } => origin::NodeFilter::Route { node },
			};
			origin.with_node(filter)
		}))
	}

	/// Tells the peer the relays what `request` sends comes through, between two relays of a link.
	pub(super) fn tell<R: Request>(&self, request: &R) -> Option<Box<(super::super::Tell, WritePath)>> {
		let link = self.link.as_ref()?;
		// The request waited for the SETUP to resolve.
		let Poll::Ready(peer) = self.peer_setup.poll_node(&kio::Waiter::noop()) else {
			return None;
		};
		let (via, write) = request.via()?;
		Some(Box::new((super::super::Tell::new(link, peer, via)?, write)))
	}

	/// The origin to resolve a peer-requested broadcast from: excludes routes
	/// through the peer, so a subscription is never served data that flowed
	/// through the subscriber. The identity is the one the peer declared in its
	/// SETUP, or the one the caller assigned it when it declared none, the same
	/// order the announce filter applies. The first call waits for the peer's
	/// SETUP (sent at startup on every lite-05+ session, well before it could
	/// learn of anything to subscribe to); the result is cached, since the peer
	/// sends exactly one SETUP per session.
	pub(super) fn poll_serving_origin(&self, waiter: &kio::Waiter) -> Poll<origin::Consumer> {
		if let Some(origin) = self.serving.get() {
			return Poll::Ready(origin::Consumer::clone(origin));
		}
		// Pre-SETUP versions never declare an id, so only the assigned one applies.
		let declared = match self.version.has_setup_stream() {
			true => ready!(self.peer_setup.poll_hop(waiter)),
			false => None,
		};
		let origin = origin::Consumer::clone(&self.origin).excluding(declared.unwrap_or(self.peer_node.into()));
		// A concurrent first resolution may have won the race; either value is
		// identical, so keep whichever landed.
		Poll::Ready(origin::Consumer::clone(self.serving.get_or_init(|| Box::new(origin))))
	}
}

/// The publisher half: accepts control streams and drives each as a child state
/// machine. Resolves only on a transport error; children never end the session.
pub(in super::super) struct Publisher {
	pub(super) shared: Arc<Shared>,
	// Cloned into each control-stream child that arms timers (PROBE, announce linger).
	pub(super) runtime: crate::clock::Deadlines,
	// Each control child reaches the whole track model: the cell proves `Send + Sync` once
	// here, so the session driver's proof stays within the default recursion limit.
	children: SendCell<kio::Tasks<Control>>,
	/// Reports a publication outside our grant (dialing side only, and not on a cluster
	/// link), boxed because a server holds none and its state is most of this
	/// struct.
	enforce: Option<Box<Enforce>>,
}

impl Publisher {
	pub fn new(config: PublisherConfig) -> Self {
		// Identity stamped onto outbound announce hops. Derived from the
		// origin we're consuming so it matches the local relay identity
		// across every session, required for cross-session loop detection.
		let self_origin = crate::Hop::from(config.origin.node());
		// A cluster link serves every broadcast its origin holds, so a grant narrower than
		// that only bounds what crosses: the answer leaves the rest out.
		let enforce = (config.client && config.version.has_auth() && config.origin.link() == origin::Link::Local)
			.then(Box::<Enforce>::default);
		Self {
			enforce,
			shared: Arc::new(Shared {
				link: config.link,
				probe: config.probe,
				subscribe_ids: Default::default(),
				handovers: Default::default(),
				client: config.client,
				withdrawal: Default::default(),
				session: config.session,
				// Serving the peer is not a local reader asking to discover anything.
				origin: Arc::new(config.origin.serving()),
				self_origin,
				peer_setup: config.peer_setup,
				peer_node: config.peer_node,
				serving: std::sync::OnceLock::new(),
				priority: Default::default(),
				version: config.version,
				goaway: config.goaway,
				auth: config.auth,
				peer_grant: config.peer_grant,
				owed: AtomicUsize::new(0),
				subscriptions: config.subscriptions,
				ranges: config.ranges,
				lister: crate::broadcast::Owner::new(),
				estimate: config.estimate,
				peer_target: kio::Producer::new(crate::bandwidth::Rate::ZERO),
				probes: kio::Shared::new(0),
				auths: crate::session::Slots::new(crate::session::MAX_AUTH_STREAMS),
				discoveries: crate::session::Slots::new(crate::session::MAX_DISCOVERY_STREAMS),
				feeds: Default::default(),
				held_datagrams: Default::default(),
			}),
			runtime: config.runtime,
			children: SendCell::default(),
		}
	}
}

impl Publisher {
	/// What the session's route layer answers the peer from (lite-07). `routing` is
	/// whether this side's SETUP declared a Node ID.
	pub fn route_publish(
		&self,
		start: super::super::subscriber::route_stream::Start,
	) -> super::super::subscriber::route_stream::Publish {
		super::super::subscriber::route_stream::Publish {
			origin: self.shared.origin.clone(),
			auth: self.shared.auth.clone(),
			withdrawal: self.shared.withdrawal.clone(),
			start,
		}
	}

	/// The session's transport.
	pub fn session(&self) -> &Transport {
		&self.shared.session
	}

	/// The peer's latest PROBE target, or zero while it asks for none.
	pub fn peer_target(&self) -> kio::Consumer<crate::bandwidth::Rate> {
		self.shared.peer_target.consume()
	}

	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(enforce) = &mut self.enforce
			&& let Poll::Ready(res) = enforce.poll(&self.shared, waiter)
		{
			res?;
			self.enforce = None;
		}

		let _ = self.children.poll(waiter);

		// MAX_STREAMS credit alone lets one poll accept thousands of streams, so a peer
		// opening them at once must not hold the session's other tasks. A yield has woken
		// the task, and this always ends Pending, so the children below still run.
		let mut budget = kio::coop::Budget::new(32);
		while budget.poll_yield(waiter).is_ready() {
			match Stream::poll_accept(&self.shared.session, self.shared.version, waiter) {
				Poll::Ready(Ok(stream)) => {
					let stream = stream
						.with_log(self.shared.session.control_log())
						.with_stats(self.shared.origin.stats());
					self.children.push(Control {
						shared: self.shared.clone(),
						runtime: self.runtime.clone(),
						state: ControlState::Start { stream },
					});
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => break,
			}
		}

		// Newly accepted children start now rather than on the next wake.
		let _ = self.children.poll(waiter);
		Poll::Pending
	}

	/// Withdraw this session's announcements.
	pub fn close(&self) {
		self.shared.withdrawal.begin();
	}

	/// Whether withdrawals and finite control replies have reached the peer.
	pub fn drained(&self) -> bool {
		self.shared.withdrawal.drained() && self.shared.owed.load(Ordering::Relaxed) == 0
	}
}

#[cfg(test)]
impl Publisher {
	/// Test shim: drive one announce-interest stream to its end.
	pub(super) async fn run_announce(
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Feed,
		self_origin: Hop,
		version: Version,
		auth: Option<crate::auth::Link>,
	) -> Result<(), Error> {
		let mut run = AnnounceRun::new(crate::Path::default(), self_origin, version);
		run.auth =
			auth.map(|handle| crate::auth::Gate::new(handle, crate::Path::empty(), crate::auth::Direction::Publish));
		kio::wait(|waiter| run.poll(stream, origin, announced, waiter, || Error::ProtocolViolation))
			.await
			.map(drop)
	}
}

/// One accepted control stream, dispatched on its first varint.
pub(super) struct Control {
	pub(super) shared: Arc<Shared>,
	// Handed to the children that arm timers (PROBE, announce linger).
	pub(super) runtime: crate::clock::Deadlines,
	pub(super) state: ControlState,
}

/// The peer's AUTH stream lives as long as the session, in a slot as large as the largest
/// state. So the requests, each larger, are boxed, and an idle session keeps no room for one.
pub(super) enum ControlState {
	/// Reading the stream's type.
	Start {
		stream: Stream<Transport, Version>,
	},
	Announce(Box<AnnounceServe>),
	/// The deepest request: the cell proves `Send + Sync` here, so the proof of the tasks
	/// holding it stays within the default recursion limit.
	Subscribe(Box<SendCell<RequestServe<SubscribeServe>>>),
	Fetch(Box<RequestServe<FetchServe>>),
	TrackInfo(Box<RequestServe<TrackInfoServe>>),
	Tracks(Box<RequestServe<TracksServe>>),
	Datagrams(Box<RequestServe<DatagramServe>>),
	Probe(ProbeServe),
	Auth(Box<AuthServe>),
	/// Decoding the peer's GOAWAY, surfaced through [`crate::Session::draining`].
	Goaway {
		stream: Stream<Transport, Version>,
	},
	GoawayTrailing {
		stream: Stream<Transport, Version>,
	},
	Done,
}

impl kio::Task for Control {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			// A requester may give up before its request is even read: routine, like a
			// request cancelled later (`RequestServe::poll`).
			tracing::debug!(%err, "control stream ended");
		}
		Poll::Ready(())
	}
}

impl Control {
	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ControlState::Start { stream } => {
					// An unknown extension type is still a well-formed varint.
					let kind =
						ready!(stream.reader.poll_recv_with(waiter, |r| r.varint())).required(&self.shared.session)?;
					let version = self.shared.version;
					let kind = lite::ControlType::read(kind, version);
					// The link admitted it under a grant the session may have yet to read.
					if let Some(link) = &self.shared.link {
						link.poll(waiter);
					}
					// PROBE is lite-03+, GOAWAY lite-04+, the Track Stream lite-05+, FETCH lite-05/06
					// only, and the Auth and Tracks Streams lite-07+.
					let kind = kind.filter(|kind| match kind {
						// Lite-07 says everything about routing on a unidirectional stream.
						lite::ControlType::Announce => !version.has_routes(),
						// The link runs these itself.
						lite::ControlType::Probe | lite::ControlType::Goaway | lite::ControlType::Auth
							if version.is_link() =>
						{
							false
						}
						lite::ControlType::Session => !crate::Version::lite(version).hands_off(),
						lite::ControlType::Probe => {
							crate::Version::lite(version).hands_off()
								&& (!version.has_setup_stream() || self.shared.probe != lite::ProbeLevel::None)
						}
						lite::ControlType::Goaway => version.has_goaway(),
						lite::ControlType::Fetch => version.has_fetch(),
						lite::ControlType::Track => version.has_track_stream(),
						lite::ControlType::Auth => version.has_auth(),
						lite::ControlType::Tracks => version.has_tracks(),
						lite::ControlType::Datagrams => version.has_datagram_tracks(),
						_ => true,
					});

					let ControlState::Start { mut stream } = std::mem::replace(&mut self.state, ControlState::Done)
					else {
						unreachable!()
					};
					let Some(kind) = kind else {
						// A type this version does not know is an extension stream opened without
						// negotiating it: the draft refuses the stream and keeps the session.
						stream.abort(&Error::Stream(StreamError::NotSupported));
						return Poll::Ready(Ok(()));
					};
					self.state = match kind {
						lite::ControlType::Announce => {
							// Before moq-lite-07 no code says "too many", and the session is worth
							// more to the peer than a watch past any real use.
							let Ok(slot) = self.shared.discoveries.acquire() else {
								tracing::warn!("too many announce streams");
								stream.abort(&Error::Stream(StreamError::NotSupported));
								return Poll::Ready(Ok(()));
							};
							ControlState::Announce(Box::new(AnnounceServe::new(self.shared.clone(), stream, slot)))
						}
						lite::ControlType::Subscribe => ControlState::Subscribe(Box::new(SendCell::new(
							RequestServe::new(self.shared.clone(), stream),
						))),
						lite::ControlType::Fetch => {
							ControlState::Fetch(Box::new(RequestServe::new(self.shared.clone(), stream)))
						}
						lite::ControlType::Track => {
							ControlState::TrackInfo(Box::new(RequestServe::new(self.shared.clone(), stream)))
						}
						lite::ControlType::Tracks => {
							ControlState::Tracks(Box::new(RequestServe::new(self.shared.clone(), stream)))
						}
						lite::ControlType::Datagrams => {
							ControlState::Datagrams(Box::new(RequestServe::new(self.shared.clone(), stream)))
						}
						lite::ControlType::Probe => {
							ControlState::Probe(ProbeServe::new(self.shared.clone(), self.runtime.clone(), stream))
						}
						lite::ControlType::Auth => {
							ControlState::Auth(Box::new(AuthServe::new(self.shared.clone(), stream)?))
						}
						lite::ControlType::Goaway => ControlState::Goaway { stream },
						lite::ControlType::Session => {
							return Poll::Ready(Err(protocol_violation(&self.shared.session, Error::UnexpectedStream)));
						}
					};
				}
				ControlState::Announce(serve) => return serve.poll(waiter),
				ControlState::Subscribe(serve) => return serve.poll(waiter),
				ControlState::Fetch(serve) => return serve.poll(waiter),
				ControlState::TrackInfo(serve) => return serve.poll(waiter),
				ControlState::Tracks(serve) => return serve.poll(waiter),
				ControlState::Datagrams(serve) => return serve.poll(waiter),
				ControlState::Probe(serve) => return serve.poll(waiter),
				ControlState::Auth(serve) => return serve.poll(waiter),
				ControlState::Goaway { stream } => {
					let version = self.shared.version;
					let uri = ready!(
						stream
							.reader
							.poll_recv_with(waiter, |r| { Ok(lite::Goaway::decode(r, version)?.uri.into_owned()) })
					)
					.required(&self.shared.session)?;
					tracing::info!(uri_len = uri.len(), "received goaway");

					if !self.shared.client && !uri.is_empty() {
						return Poll::Ready(Err(protocol_violation(
							&self.shared.session,
							"client sent a GOAWAY redirect",
						)));
					}
					// moq-lite has no timeout field on the wire.
					let goaway = match uri.is_empty() {
						true => crate::goaway::Goaway::new(),
						false => crate::goaway::Goaway::redirect(uri),
					};

					self.shared
						.goaway
						.record(goaway)
						.map_err(|err| protocol_violation(&self.shared.session, err))?;
					let ControlState::Goaway { stream } = std::mem::replace(&mut self.state, ControlState::Done) else {
						unreachable!()
					};
					self.state = ControlState::GoawayTrailing { stream };
				}
				ControlState::GoawayTrailing { stream } => {
					return super::super::session::poll_trailing(&mut stream.reader, waiter)
						.map_err(|err| protocol_violation(&self.shared.session, err));
				}
				ControlState::Done => return Poll::Ready(Ok(())),
			}
		}
	}
}

/// Answers one of the peer's tokens: the app's verdict when it took the requests,
/// otherwise the grant our own origin handles allow for the connection's
/// credential. The stream lives as long as the token.
pub(super) struct AuthServe {
	shared: Arc<Shared>,
	reply: Reply,
	/// Shared with the app's [`crate::auth::Request`] / [`crate::auth::Issued`], or
	/// filled in by the default acceptor.
	serving: Option<crate::auth::Serving>,
	/// The default acceptor's grant for the connection's credential, re-sent as a
	/// new limit changes it. `None` when the app answers.
	default: Option<crate::auth::DefaultGrant>,
	/// This stream's share of the AUTH streams the peer may hold, or `None` past them, where
	/// its token is refused unread.
	slot: Option<crate::session::Slot>,
	unsupported: bool,
}

impl Shared {
	fn auth_violation(&self) -> Error {
		let err = protocol_violation(&self.session, "malformed AUTH stream");
		self.auth.close(err.clone());
		err
	}
}

impl AuthServe {
	pub(super) fn new(shared: Arc<Shared>, mut stream: Stream<Transport, Version>) -> Result<Self, Error> {
		// The Auth Stream is lite-07+ only.
		if !shared.version.has_auth() {
			return Err(Error::UnexpectedStream);
		}
		let slot = shared.auths.acquire().ok();
		if slot.is_none() {
			tracing::warn!("too many AUTH streams");
			// Undecided, so the presenter tries again later.
			let refused = crate::auth::Reply::Refuse {
				code: crate::SessionError::TooManyRequests,
				reason: "too many tokens".to_string(),
			};
			Self::write(&mut stream, refused)?;
		}
		Ok(Self {
			slot,
			shared,
			reply: Reply::Open(stream),
			serving: None,
			default: None,
			unsupported: false,
		})
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_serve(waiter));
		let err = match res {
			Ok(()) if self.unsupported => Error::Stream(StreamError::NotSupported),
			Ok(()) => Error::Stream(StreamError::Cancel),
			Err(err) => {
				tracing::debug!(%err,"auth stream ended");
				if let Some(mut reader) = self.reply.abort(&err) {
					reader.abort(&err);
				}
				err
			}
		};
		if let Some(serving) = &self.serving {
			serving.end(err.clone());
		}
		Poll::Ready(Ok(()))
	}

	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.slot.is_none() {
			ready!(self.reply.poll_finish(waiter))?;
			return self.reply.poll_acked(waiter);
		}

		let issue = match &self.serving {
			Some(serving) => serving.issue.clone(),
			None => {
				let msg = match ready!(self.reply.reader().poll_recv::<lite::Auth>(waiter)) {
					Received::Message(msg) => msg,
					Received::Reset(err, _) => return Poll::Ready(Err(err)),
					Received::Ended | Received::Truncated(_) | Received::Malformed(_) => {
						return Poll::Ready(Err(self.shared.auth_violation()));
					}
				};
				let serving = crate::auth::Serving::new(self.shared.auth.clone());
				let issue = serving.issue.clone();
				match self.shared.auth.acceptor() {
					Some(requests) => {
						requests.push(crate::auth::Request::new(msg.token, issue.clone()));
					}
					// Only the connection's own credential has a default answer; a token
					// needs someone to verify it. Tell the presenter explicitly.
					None if !msg.token.is_empty() => {
						let mut state = issue.lock();
						state.queue(crate::auth::Reply::Refuse {
							code: crate::SessionError::Unsupported,
							reason: Error::Stream(StreamError::NotSupported).to_string(),
						});
						state.finish();
						self.unsupported = true;
					}
					None => {
						self.default = Some(crate::auth::DefaultGrant::new(
							self.shared.auth.clone(),
							self.shared.peer_grant.clone(),
						));
					}
				}
				self.serving = Some(serving);
				issue
			}
		};

		loop {
			let Reply::Open(stream) = &mut self.reply else {
				return self.reply.poll_acked(waiter);
			};
			ready!(stream.writer.poll_flush(waiter))?;

			// The presenter withdrew the token, by FIN or by a cancelling reset, or its
			// stream died.
			if let Poll::Ready(res) = stream.reader.poll_recv::<NoUpdate>(waiter) {
				match res {
					Received::Ended => {}
					Received::Reset(_, ResetKind::Stream(code)) if code == StreamError::Cancel.to_code() => {}
					Received::Reset(err, _) => return Poll::Ready(Err(err)),
					Received::Truncated(_) | Received::Malformed(_) => {
						return Poll::Ready(Err(self.shared.auth_violation()));
					}
					Received::Message(never) => match never {},
				}
				// That is why the token ended, whether or not our own FIN reaches a
				// presenter that left.
				issue.lock().peer.get_or_insert(Error::Stream(StreamError::Cancel));
				ready!(self.reply.poll_finish(waiter))?;
				continue;
			}

			if let Some(default) = &mut self.default
				&& let Poll::Ready(grant) = default.poll(waiter)
			{
				issue.lock().queue(crate::auth::Reply::Grant(grant));
			}

			let mut state = match issue.poll(waiter, |issue| match issue.idle() {
				true => Poll::Pending,
				false => Poll::Ready(()),
			}) {
				Poll::Ready(state) => state,
				Poll::Pending => return Poll::Pending,
			};
			match state.next() {
				Some(reply) => {
					drop(state);
					if !Self::write(stream, reply)? {
						self.unsupported = true;
						issue.lock().refused();
					}
				}
				// The app is done with the grant, or refused the token: close our side.
				None => {
					drop(state);
					ready!(self.reply.poll_finish(waiter))?;
				}
			}
		}
	}

	fn write(stream: &mut Stream<Transport, Version>, reply: crate::auth::Reply) -> Result<bool, Error> {
		let msg = match reply {
			crate::auth::Reply::Grant(grant) => lite::AuthReply::Ok(lite::AuthOk {
				publish: grant.publish,
				subscribe: grant.subscribe,
				expires: grant.expires.map(|at| at.saturating_duration_since(kio::clock::wall())),
			}),
			crate::auth::Reply::Refuse { code, reason } => lite::AuthReply::Error(lite::AuthError {
				code: crate::lite::error::to_session_code(&code),
				reason,
			}),
		};
		// Message encoding is transactional: a refused grant leaves no bytes behind.
		if let Err(err) = stream.writer.buffer(&msg) {
			tracing::debug!(%err, "auth reply cannot be encoded; refusing the token");
			stream.writer.buffer(&lite::AuthReply::Error(lite::AuthError {
				code: crate::lite::error::to_session_code(&crate::SessionError::Unsupported),
				reason: Error::Stream(StreamError::NotSupported).to_string(),
			}))?;
			return Ok(false);
		}
		Ok(true)
	}
}

/// Logs each broadcast our grant does not cover. The announce paths withhold it until a
/// later grant covers it. See [`crate::auth::Enforce`].
#[derive(Default)]
pub(super) struct Enforce {
	check: crate::auth::Enforce,
	announced: Option<origin::Routes>,
}

impl Enforce {
	pub(super) fn poll(&mut self, shared: &Shared, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let announced = match &mut self.announced {
			Some(announced) => announced,
			None => {
				let origin = ready!(shared.poll_serving_origin(waiter));
				// Untagged: checking an announcement must not count it as egress.
				self.announced.insert(origin.untagged().routes())
			}
		};
		while let Some(path) = ready!(self.check.poll(&shared.auth, announced, waiter)) {
			tracing::error!(broadcast = %crate::path::Rooted(shared.origin.root(), &path), "publishing outside our grant");
		}
		Poll::Ready(Ok(()))
	}
}
