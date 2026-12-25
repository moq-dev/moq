use crate::driver::Transport;
use crate::path::Rejoin as _;
use crate::transport::open::{Admit, Cursor};
use crate::transport::{Metrics as _, poll::Session as _};

#[cfg(test)]
use crate::SessionError;
use crate::model::record::Report;
use crate::model::track::{Hole, SourceStart};
use crate::model::via::Via;
use crate::{datagram, frame, group, origin, track};
use rangemap::RangeMap;
use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
	ops::{Bound, ControlFlow, Range},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use crate::{
	Error, Hop, Hops, StreamError,
	coding::{Decode, DecodeError, Decoder, Encode, Stream, StreamCodes as _, Writer},
	lite,
	priority::{Priority, PriorityHandle, PriorityQueue},
	track::Order,
	transport::poll::{GroupOf, SendGroup as _, SendOptions},
	util::{Idle, SendCell},
};

use super::{Version, error::protocol_violation};
use crate::coding::{Recv as Received, ResetKind};

#[cfg(test)]
pub(super) mod accounting_model;
pub(super) mod routed;
#[cfg(feature = "_fuzz")]
pub use routed::{GrantBench, RequestBench};

pub(super) struct PublisherConfig {
	/// The link the session runs over, when it does.
	pub link: Option<Arc<super::link::Rights>>,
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
	pub peer_setup: super::PeerSetup,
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

/// Context shared by every control-stream child.
struct Shared {
	link: Option<Arc<super::link::Rights>>,
	probe: lite::ProbeLevel,
	// IDs live exactly as long as their requests, bounded by the peer's stream credit.
	subscribe_ids: Mutex<BTreeSet<u64>>,
	client: bool,
	withdrawal: crate::session::Withdrawal,
	session: Transport,
	// Shared with the route layer: the handle is large, and a session holds it in several places.
	origin: Arc<origin::Consumer>,
	self_origin: Hop,
	// The peer's SETUP, read for the origin id it declared. Used to serve the
	// peer from a source whose chain excludes them, keeping the data plane on
	// the same split-horizon rule as the announces we send them.
	peer_setup: super::PeerSetup,
	// The identity assigned to the peer (a fresh per-session id, or one the caller
	// pinned with `with_peer_node`), standing in wherever the
	// peer declines to declare one. Backs both the announce filter and the serving
	// origin, so a peer that names itself nowhere on the wire is still split-horizoned.
	peer_node: crate::NodeId,
	// The excluded origin handle, resolved once: the peer sends exactly one
	// SETUP, so its declared id never changes for the session. Boxed, so a session
	// that was asked for nothing keeps no room for it.
	serving: std::sync::OnceLock<Box<origin::Consumer>>,
	priority: PriorityQueue,
	version: Version,
	goaway: crate::goaway::Protocol,
	auth: crate::auth::Link,
	peer_grant: crate::auth::Grant,
	// Control streams still serving the peer data, which a draining close waits for.
	owed: AtomicUsize,
	// The subscriptions the peer holds, counted for the stats peak.
	subscriptions: crate::session::Slots,
	// The ranges those list beyond the first of each, up to `session::Limits::ranges`.
	ranges: crate::session::Slots,
	/// Holds this session's listings: one per broadcast, the newest replacing the rest.
	lister: crate::broadcast::Owner,
	estimate: kio::ProducerPassive<crate::session::Estimate>,
	/// The peer's latest PROBE target, which the session's sender probes up to.
	peer_target: kio::Producer<crate::bandwidth::Rate>,
	/// Each open PROBE stream's latest target, which `peer_target` follows.
	peer_targets: Mutex<PeerTargets>,
	/// Numbers each PROBE stream for `peer_targets`.
	probe_streams: AtomicU64,
	/// Lite-05/06: the datagram tracks answered TRACKs hold for their SUBSCRIBEs.
	held_datagrams: HeldDatagrams,
}

/// The latest target each open PROBE stream sent, so the peer's target is the newest
/// one written by a stream still open. A superseded stream's late targets and end then
/// settle on its replacement's target whatever order they arrive in, with no need to
/// know which stream the peer opened first.
#[derive(Default)]
struct PeerTargets {
	/// By stream: when its target was written, counted by `writes`, and the target.
	streams: HashMap<u64, (u64, crate::bandwidth::Rate)>,
	writes: u64,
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
fn cursor_floor(version: Version, start_group: Option<u64>, latest: Option<u64>) -> u64 {
	if version.resolves_start() || start_group.is_some() {
		return 0;
	}
	latest.unwrap_or(0)
}

impl Shared {
	/// Record the PROBE target stream `stream` sent, which only a session with a sender
	/// acts on. The latest write wins while several streams are open.
	fn set_peer_target(&self, stream: u64, target: crate::bandwidth::Rate) {
		let mut targets = self.peer_targets.lock().unwrap();
		targets.writes += 1;
		let order = targets.writes;
		targets.streams.insert(stream, (order, target));
		self.write_peer_target(target);
	}

	/// Lapse the target stream `stream` sent as it ends, falling back to the newest one
	/// another open stream sent, or zero.
	fn clear_peer_target(&self, stream: u64) {
		let mut targets = self.peer_targets.lock().unwrap();
		if targets.streams.remove(&stream).is_none() {
			return;
		}
		let newest = targets
			.streams
			.values()
			.max_by_key(|(order, _)| *order)
			.map_or(crate::bandwidth::Rate::ZERO, |(_, target)| *target);
		self.write_peer_target(newest);
	}

	fn write_peer_target(&self, target: crate::bandwidth::Rate) {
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
	fn poll_node_filter(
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
	fn tell<R: Request>(&self, request: &R) -> Option<Box<(super::Tell, WritePath)>> {
		let link = self.link.as_ref()?;
		// The request waited for the SETUP to resolve.
		let Poll::Ready(peer) = self.peer_setup.poll_node(&kio::Waiter::noop()) else {
			return None;
		};
		let (via, write) = request.via()?;
		Some(Box::new((super::Tell::new(link, peer, via)?, write)))
	}

	/// The origin to resolve a peer-requested broadcast from: excludes routes
	/// through the peer, so a subscription is never served data that flowed
	/// through the subscriber. The identity is the one the peer declared in its
	/// SETUP, or the one the caller assigned it when it declared none, the same
	/// order the announce filter applies. The first call waits for the peer's
	/// SETUP (sent at startup on every lite-05+ session, well before it could
	/// learn of anything to subscribe to); the result is cached, since the peer
	/// sends exactly one SETUP per session.
	fn poll_serving_origin(&self, waiter: &kio::Waiter) -> Poll<origin::Consumer> {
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
pub(super) struct Publisher {
	shared: Arc<Shared>,
	// Cloned into each control-stream child that arms timers (PROBE, announce linger).
	runtime: crate::clock::Deadlines,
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
				peer_targets: Default::default(),
				probe_streams: AtomicU64::new(0),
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
		start: super::subscriber::route_stream::Start,
	) -> super::subscriber::route_stream::Publish {
		super::subscriber::route_stream::Publish {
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
	async fn run_announce(
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
		self_origin: Hop,
		version: Version,
		auth: Option<crate::auth::Link>,
	) -> Result<(), Error> {
		let mut run = AnnounceRun::new(crate::Path::default(), self_origin, version);
		run.auth =
			auth.map(|handle| crate::auth::Gate::new(handle, crate::Path::empty(), crate::auth::Direction::Publish));
		kio::wait(|waiter| run.poll(stream, origin, announced, waiter, || Error::ProtocolViolation)).await
	}
}

/// One accepted control stream, dispatched on its first varint.
struct Control {
	shared: Arc<Shared>,
	// Handed to the children that arm timers (PROBE, announce linger).
	runtime: crate::clock::Deadlines,
	state: ControlState,
}

/// The peer's AUTH stream lives as long as the session, in a slot as large as the largest
/// state. So the requests, each larger, are boxed, and an idle session keeps no room for one.
enum ControlState {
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
	Auth(AuthServe),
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
	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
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

					let ControlState::Start { stream } = std::mem::replace(&mut self.state, ControlState::Done) else {
						unreachable!()
					};
					let Some(kind) = kind else {
						// A type this version does not know is an extension stream opened without
						// negotiating it: the draft refuses the stream and keeps the session.
						stream.writer.abort(&Error::Stream(StreamError::NotSupported));
						return Poll::Ready(Ok(()));
					};
					self.state = match kind {
						lite::ControlType::Announce => {
							ControlState::Announce(Box::new(AnnounceServe::new(self.shared.clone(), stream)))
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
						lite::ControlType::Auth => ControlState::Auth(AuthServe::new(self.shared.clone(), stream)?),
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
					return super::session::poll_trailing(&mut stream.reader, waiter)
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
struct AuthServe {
	shared: Arc<Shared>,
	stream: Option<Stream<Transport, Version>>,
	/// Shared with the app's [`crate::auth::Request`] / [`crate::auth::Issued`], or
	/// filled in by the default acceptor.
	serving: Option<crate::auth::Serving>,
	/// The default acceptor's grant for the connection's credential, re-sent as a
	/// new limit changes it. `None` when the app answers.
	default: Option<crate::auth::DefaultGrant>,
	/// Our side is finished: FIN sent, waiting for the acknowledgement.
	finished: bool,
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
	fn new(shared: Arc<Shared>, stream: Stream<Transport, Version>) -> Result<Self, Error> {
		// The Auth Stream is lite-07+ only.
		if !shared.version.has_auth() {
			return Err(Error::UnexpectedStream);
		}
		Ok(Self {
			shared,
			stream: Some(stream),
			serving: None,
			default: None,
			finished: false,
			unsupported: false,
		})
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_serve(waiter));
		let err = match res {
			Ok(()) if self.unsupported => Error::Stream(StreamError::NotSupported),
			Ok(()) => Error::Stream(StreamError::Cancel),
			Err(err) => {
				tracing::debug!(%err,"auth stream ended");
				if let Some(stream) = self.stream.take() {
					stream.writer.abort(&err);
				}
				err
			}
		};
		if let Some(serving) = &self.serving {
			serving.end(err.clone());
		}
		Poll::Ready(Ok(()))
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let stream = self.stream.as_mut().expect("stream present");

		let issue = match &self.serving {
			Some(serving) => serving.issue.clone(),
			None => {
				let msg = match ready!(stream.reader.poll_recv::<lite::Auth>(waiter)) {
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
			ready!(stream.writer.poll_flush(waiter))?;
			if self.finished {
				return stream.writer.poll_closed(waiter);
			}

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
				stream.writer.finish()?;
				self.finished = true;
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
					stream.writer.finish()?;
					self.finished = true;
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
				code: crate::lite::error::to_session_code(&code).into(),
				reason,
			}),
		};
		// Message encoding is transactional: a refused grant leaves no bytes behind.
		if let Err(err) = stream.writer.buffer(&msg) {
			tracing::debug!(%err, "auth reply cannot be encoded; refusing the token");
			stream.writer.buffer(&lite::AuthReply::Error(lite::AuthError {
				code: crate::lite::error::to_session_code(&crate::SessionError::Unsupported).into(),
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
struct Enforce {
	check: crate::auth::Enforce,
	announced: Option<origin::Routes>,
}

impl Enforce {
	fn poll(&mut self, shared: &Shared, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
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

/// Serves one PROBE stream: bandwidth estimates until the peer closes its side.
///
/// Reports when the supervisor's estimate moves enough to matter, or once the
/// last report ages out, rather than on a timer: an idle session costs nothing.
struct ProbeServe {
	shared: Arc<Shared>,
	runtime: crate::clock::Deadlines,
	stream: Option<Stream<Transport, Version>>,
	/// The supervisor's estimate. Holding it is what keeps the supervisor sampling.
	estimate: kio::Consumer<crate::session::Estimate>,
	/// The estimate last weighed, so only a new one wakes this stream.
	seen: Option<crate::session::Estimate>,
	last_sent: Option<(lite::Probe, crate::clock::Instant)>,
	/// When the unsent change becomes worth reporting by age alone.
	due: crate::clock::Deadline,
	/// A peer streaming targets still lets the session's other tasks run.
	budget: kio::coop::Budget,
	/// This stream's key in the session's `peer_targets`.
	id: u64,
}

impl ProbeServe {
	/// The shortest age the bitrate threshold decays from.
	const PROBE_INTERVAL: Duration = Duration::from_millis(100);
	const PROBE_MAX_AGE: Duration = Duration::from_secs(10);
	const PROBE_MAX_DELTA: f64 = 0.25;
	const PROBE_RTT_DELTA: f64 = 0.25;

	/// Whether a metric moved enough to be worth another report. Gaining or
	/// losing a value always counts; both unknown never does.
	fn moved(prev: Option<u64>, next: Option<u64>, threshold: f64) -> bool {
		match (prev, next) {
			(None, None) => false,
			(Some(prev), Some(next)) => {
				if prev == 0 {
					return next != 0;
				}
				(next as f64 - prev as f64).abs() / prev as f64 >= threshold
			}
			_ => true,
		}
	}

	/// How old the last report must be before this bitrate change is worth
	/// another. The threshold decays linearly from [`Self::PROBE_MAX_DELTA`] at
	/// [`Self::PROBE_INTERVAL`] to zero at [`Self::PROBE_MAX_AGE`]: a stale estimate
	/// is worth refreshing for a smaller move.
	fn bitrate_due(prev: Option<u64>, next: Option<u64>) -> Duration {
		let (Some(prev), Some(next)) = (prev, next) else {
			return match prev == next {
				true => Self::PROBE_MAX_AGE,
				false => Duration::ZERO,
			};
		};
		if prev == 0 {
			return match next {
				0 => Self::PROBE_MAX_AGE,
				_ => Duration::ZERO,
			};
		}
		let delta = (next as f64 - prev as f64).abs() / prev as f64;
		if delta >= Self::PROBE_MAX_DELTA {
			return Duration::ZERO;
		}
		let range = Self::PROBE_MAX_AGE - Self::PROBE_INTERVAL;
		Self::PROBE_MAX_AGE - range.mul_f64(delta / Self::PROBE_MAX_DELTA)
	}

	fn new(shared: Arc<Shared>, runtime: crate::clock::Deadlines, stream: Stream<Transport, Version>) -> Self {
		Self {
			id: shared.probe_streams.fetch_add(1, Ordering::Relaxed) + 1,
			estimate: shared.estimate.consume(),
			seen: None,
			shared,
			stream: Some(stream),
			last_sent: None,
			due: crate::clock::Deadline::new(&runtime),
			runtime,
			budget: kio::coop::Budget::new(32),
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_probe(waiter));
		// The stream carried the target, so it lapses with it, back to another open
		// stream's target if a replacement already sent one.
		self.shared.clear_peer_target(self.id);
		if let Err(err) = &res {
			self.stream.take().expect("stream present").writer.abort(err);
		}
		Poll::Ready(res)
	}

	fn poll_probe(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let stream = self.stream.as_mut().expect("stream present");

		loop {
			// Deliver the previous estimate before weighing the next one.
			ready!(stream.writer.poll_flush(waiter))?;

			// The peer's target, recorded for the session's sender. Without one the
			// session ignores it, as a Report-level publisher must, but it is still
			// consumed so buffered bytes cannot hide the peer's FIN or a malformed
			// complete message.
			loop {
				match stream
					.reader
					.poll_recv::<lite::Probe>(waiter)
					.map(|msg| msg.optional(&self.shared.session))
				{
					Poll::Ready(Ok(Some(probe))) => {
						let target = probe.bitrate.map(crate::bandwidth::Rate::from_bps);
						self.shared
							.set_peer_target(self.id, target.unwrap_or(crate::bandwidth::Rate::ZERO));
						ready!(self.budget.poll_yield(waiter))
					}
					Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => break,
				}
			}

			let estimate = match self.seen {
				// The first report reads the transport: the supervisor only samples
				// for this stream from the next poll on.
				None => {
					// Mark the current value seen, so only the supervisor's next change wakes us.
					self.seen = Some(*self.estimate.read());
					crate::session::Estimate::read(&self.shared.session)
				}
				Some(seen) => {
					let changed = match self.estimate.poll(waiter, |current| match **current != seen {
						true => Poll::Ready(**current),
						false => Poll::Pending,
					}) {
						Poll::Ready(Ok(current)) => Some(current),
						// The session is ending; age alone can still refresh a report.
						Poll::Ready(Err(_)) | Poll::Pending => None,
					};
					match changed {
						Some(current) => {
							self.seen = Some(current);
							current
						}
						None => {
							ready!(self.due.poll(waiter));
							*self.estimate.read()
						}
					}
				}
			};

			// The two fields are independent on the wire, each using 0 for unknown,
			// so a transport that exposes only one still has something to report.
			// Anything this version can't carry is dropped here rather than by the
			// encoder, so it reads as unknown to every check below.
			let report = lite::Probe {
				bitrate: estimate.send_rate.map(crate::bandwidth::Rate::as_bps),
				rtt: self
					.shared
					.version
					.has_probe_rtt()
					.then(|| estimate.rtt.map(|d| d.as_millis() as u64))
					.flatten(),
			};

			// Nothing left to report. Say so once if it retracts a value the peer is
			// still holding, then stay quiet rather than repeating "unknown" every
			// time the max age comes around.
			let unknown = report.bitrate.is_none() && report.rtt.is_none();
			if unknown
				&& !self
					.last_sent
					.as_ref()
					.is_some_and(|(prev, _)| prev.bitrate.is_some() || prev.rtt.is_some())
			{
				self.due.set(None);
				continue;
			}

			let now = self.runtime.now();
			let due = match &self.last_sent {
				None => Some(now),
				Some((prev, at)) => {
					let wait = match Self::moved(prev.rtt, report.rtt, Self::PROBE_RTT_DELTA) {
						true => Duration::ZERO,
						false => Self::bitrate_due(prev.bitrate, report.bitrate),
					};
					at.checked_add(wait)
				}
			};

			if due.is_some_and(|due| due <= now) {
				stream.writer.buffer(&report)?;
				self.last_sent = Some((report, now));
				// A retraction is final until something is measured again.
				self.due.set(match unknown {
					true => None,
					false => now.checked_add(Self::PROBE_MAX_AGE),
				});
			} else {
				self.due.set(due);
			}
		}
	}
}

/// Serves one announce-interest stream: the initial set, then updates as routes,
/// demand, and the origin change.
struct AnnounceServe {
	_withdrawing: crate::session::Withdrawing,
	shared: Arc<Shared>,
	stream: Option<Stream<Transport, Version>>,
	state: AnnounceState,
}

#[kio::machine(self.state: AnnounceState)]
impl AnnounceServe {
	fn new(shared: Arc<Shared>, stream: Stream<Transport, Version>) -> Self {
		Self {
			_withdrawing: shared.withdrawal.register(),
			shared,
			stream: Some(stream),
			state: AnnounceState::Start,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// Reading the ANNOUNCE_REQUEST.
		let interest = wait!(Decode => {
			let stream = self.stream.as_mut().expect("stream present");
			stream.reader.poll_recv::<lite::AnnounceRequest>(waiter).map(|msg| msg.announce().required(&self.shared.session))
		})?;
		let prefix: crate::Path = interest.prefix.clone();
		// The identity whose routes we filter out. Lite-04/05 carry it per
		// announce stream; lite-06+ reads the session-wide SETUP Hop
		// parameter, the same identity the subscribe path excludes. A peer that
		// declares nothing falls back to the identity the session assigned it.
		let assigned: Hop = self.shared.peer_node.into();
		let exclude_hop: Option<Hop> = match self.shared.version.has_exclude_hop() {
			true => Some(match interest.exclude_hop {
				Hop::UNKNOWN => assigned,
				hop => hop,
			}),
			// Waits on the peer's SETUP below (lite-05, whose wire carries no
			// per-stream exclude_hop).
			false if self.shared.version.has_setup_stream() => None,
			false => Some(assigned),
		};
		let exclude_hop = wait!(ExcludeHop => match exclude_hop {
			Some(hop) => Poll::Ready(*hop),
			None => self.shared.peer_setup.poll_hop(waiter).map(|hop| hop.unwrap_or(*assigned)),
		});
		let (origin, announced, run): (origin::Consumer, origin::Routes, AnnounceRun) = self.start(prefix, exclude_hop);

		// Streaming announce updates.
		wait!(Run => {
			let stream = self.stream.as_mut().expect("stream present");
			let withdrawing = self.shared.withdrawal.poll(waiter).is_ready();
			if withdrawing {
				run.withdraw(stream, origin, announced)?;
			}
			let res = ready!(run.poll(stream, origin, announced, waiter, || protocol_violation(&self.shared.session,"unexpected bytes after ANNOUNCE_REQUEST")));
			if let Err(err) = res {
				Self::abort(&mut self.stream, origin.root(), err);
			}
			Poll::Ready(())
		});
		Poll::Ready(Ok(()))
	}

	/// End the stream on an error, quietly when the session is only closing.
	fn abort(stream: &mut Option<Stream<Transport, Version>>, prefix: &crate::Path, err: Error) {
		tracing::debug!(%err, %prefix, "announce stream ended");
		stream.take().expect("stream present").writer.abort(&err);
	}

	fn start(&self, prefix: crate::Path, exclude_hop: Hop) -> (origin::Consumer, origin::Routes, AnnounceRun) {
		// If the requested prefix is outside our scope (an empty origin, or a token
		// that doesn't grant it), we simply have nothing to announce. Respond with an
		// empty set and keep the stream open (the subscriber treats a FIN here as a
		// fatal stream close), rather than erroring, which would reset the stream.
		// The wire prefix decodes as a literal path, scoped as its whole subtree; a prefix
		// no grant can spell (holding a `*`) reaches nothing.
		// The cursor is rooted at the prefix so every update arrives named as its
		// wire suffix, a route covering the prefix included: that one presents at
		// the root, as the empty suffix.
		let origin = self
			.shared
			.origin
			.scope(&prefix, &crate::Prefixes::all())
			.unwrap_or_else(|_| self.shared.origin.empty());
		// Register the split-horizon peer on the announce cursor too. The origin
		// model uses this exposure to park a reflected copy before it can replace
		// the source we are currently advertising to that peer.
		let origin = origin.excluding(exclude_hop);
		// Lite03 and later carry the hop path, so only routes with room for our hop
		// under the origin's cap are advertised; Lite01/02 hide the depth entirely.
		let origin = match self.shared.version {
			Version::Lite01 | Version::Lite02 => origin,
			_ => origin.forwardable(),
		};
		let announced = origin.routes();
		let mut run = AnnounceRun::new(prefix, self.shared.self_origin, self.shared.version);
		run.auth = Some(crate::auth::Gate::new(
			self.shared.auth.clone(),
			run.prefix.clone(),
			crate::auth::Direction::Publish,
		));
		(origin, announced, run)
	}
}

/// The announce loop's state, minus the handles it borrows per poll so the test
/// shim can supply its own.
struct AnnounceRun {
	// The requested prefix. Updates arrive named relative to it, but the grant
	// matches paths relative to the origin's root.
	prefix: crate::Path,
	self_origin: Hop,
	version: Version,
	// Lite06+: announce ids. Every `active` we send implicitly assigns the next
	// per-stream ordinal, and `ended` references the id instead of repeating the
	// path. Only announces that actually hit the wire get an id (filtered ones
	// were never seen by the peer). Lite07 also picks compression bases here.
	encoder: lite::AnnounceEncoder,
	// The routes the peer currently holds, keyed by the suffix under the requested
	// prefix.
	live: HashMap<crate::Path, Advertised>,
	phase: AnnouncePhase,
	initial: Option<usize>,
	replay: bool,
	// Our grant and the ceiling on the peer: only what both let us publish is
	// announced, and a shrink withdraws what they no longer cover.
	auth: Option<crate::auth::Gate>,
	epoch: u64,
	// What we may announce right now.
	permit: crate::auth::Permit,
}

/// What the peer holds for one advertised suffix.
struct Advertised {
	/// The announce id, on versions that assign them.
	id: Option<u64>,
	/// The chain and cost last put on the wire. The origin also reports changes the
	/// wire cannot carry (the route's source, servability), which must not restart.
	hops: Hops,
	cost: crate::origin::Cost,
}

enum AnnouncePhase {
	/// The version-specific initial burst has not been sent yet.
	Init,
	Running,
	Withdrawing,
	/// The origin ended: FIN sent, waiting for the acknowledgement.
	Closing,
}

impl AnnounceRun {
	fn new(prefix: crate::Path, self_origin: Hop, version: Version) -> Self {
		Self {
			prefix,
			self_origin,
			version,
			encoder: lite::AnnounceEncoder::new(version),
			live: HashMap::new(),
			phase: AnnouncePhase::Init,
			initial: None,
			replay: false,
			auth: None,
			epoch: 0,
			permit: Default::default(),
		}
	}

	fn sent(&mut self, stream: &mut Stream<Transport, Version>) -> Result<(), Error> {
		if let Some(remaining) = &mut self.initial {
			*remaining = remaining.saturating_sub(1);
			if *remaining == 0 {
				stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
				self.initial = None;
			}
		}
		Ok(())
	}

	/// Whether we may announce `suffix` (relative to the requested prefix).
	fn permitted(&self, suffix: &crate::Path) -> bool {
		self.permit.matches(self.prefix.rejoin(suffix).as_str())
	}

	/// Apply a change to what we may announce: withdraw what it no longer covers and,
	/// when it grew, re-read the origin to announce what it now does.
	fn regrant(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		permit: crate::auth::Permit,
	) -> Result<(), Error> {
		let grew = !self.permit.covers(&permit);
		self.permit = permit;
		if self.version.has_synced() {
			self.replay = true;
			return Ok(());
		}

		let revoked: Vec<_> = self
			.live
			.keys()
			.filter(|suffix| !self.permitted(suffix))
			.cloned()
			.collect();
		for suffix in revoked {
			let absolute = origin.root().rejoin(&suffix);
			tracing::debug!(route = %absolute, "announce no longer authorized");
			self.retract(stream, suffix, &absolute)?;
		}
		if !grew {
			return Ok(());
		}

		// A route withheld earlier left no trace on the cursor, so read the origin's current
		// state from a fresh one and start what the grant now covers. The cursor itself stays:
		// whatever it has pending for the routes the peer holds (an update, a restart, an end
		// still waiting out its hold) arrives through the loop as usual.
		let mut snapshot = origin.routes();
		let mut current: HashMap<crate::Path, crate::origin::RouteInfo> = HashMap::new();
		while let Some(event) = snapshot.try_next() {
			match event {
				origin::RouteEvent {
					kind: origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart,
					announce: update,
				} => {
					current.insert(update.prefix, update.route);
				}
				origin::RouteEvent {
					kind: origin::RouteKind::End | origin::RouteKind::Offline,
					announce: update,
				} => {
					current.remove(&update.prefix);
				}
			}
		}

		for (suffix, route) in current {
			if self.live.contains_key(&suffix) || !self.permitted(&suffix) {
				continue;
			}
			let absolute = origin.root().rejoin(&suffix);
			if let Some((hops, cost)) = self.outgoing(&route, &absolute) {
				self.advertise(stream, suffix, hops, cost, &absolute)?;
			}
		}
		Ok(())
	}

	/// Put `suffix` on the wire with this chain and cost: start it, restart it in place
	/// when its metadata changed, or leave it alone when the peer already holds it.
	fn advertise(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		match self.live.get_mut(&suffix) {
			// The peer would decode what it already holds.
			Some(advertised) if advertised.hops == hops && advertised.cost == cost => {}
			// A metadata update on a live advertisement: restart it in
			// place (lite-05 restarts via a duplicate ANNOUNCE).
			Some(advertised) if lite::update_supported(self.version) => {
				tracing::debug!(route = %absolute, "reannounce");
				advertised.hops = hops.clone();
				advertised.cost = cost;
				match advertised.id {
					Some(id) => stream
						.writer
						.buffer(&lite::AnnounceBroadcast::Update { id, hops, cost })?,
					// lite-05: a duplicate ANNOUNCE, which assigns no id.
					None => stream.writer.buffer(&lite::AnnounceBroadcast::Active {
						suffix: lite::PathRef::literal(suffix),
						hops,
						cost,
					})?,
				}
				self.sent(stream)?;
			}
			// Pre-restart versions have no way to update a live
			// advertisement; the peer keeps the original chain.
			Some(_) => {}
			None => {
				tracing::debug!(route = %absolute, "announce");
				self.start(stream, suffix, hops, cost)?;
			}
		}
		Ok(())
	}

	/// The chain and cost to put on the wire for `route`, or `None` when it must
	/// not be forwarded.
	fn outgoing(
		&self,
		route: &crate::origin::RouteInfo,
		absolute: &crate::Path,
	) -> Option<(Hops, crate::origin::Cost)> {
		let mut hops = route.hops.clone();

		// A route that already passed through us is a reflection. The origin
		// filters these on receive, so this is defensive.
		if self.self_origin != Hop::UNKNOWN && hops.contains(&self.self_origin) {
			tracing::debug!(route = %absolute, "dropping reflected route");
			return None;
		}

		// Lite05+ moves the self-stamp to the receiver, which appends our id (reported
		// once via AnnounceOk) on receipt. Older versions stamp it here, dropping if the
		// chain is full.
		if !self.version.has_announce_ok() && hops.push(self.self_origin).is_err() {
			tracing::warn!(route = %absolute, "dropping announce; hop chain at MAX_HOPS (possible loop)");
			return None;
		}

		// Pre-lite-06 wires carry no cost at all, leaving hop count as the
		// effective metric exactly as before.
		let cost = match self.version.has_route_cost() {
			true => route.cost,
			false => crate::origin::Cost::UNKNOWN,
		};
		Some((hops, cost))
	}

	/// Start advertising `suffix`, recording its announce id.
	fn start(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
	) -> Result<(), Error> {
		let (id, wire) = self.encoder.start(suffix.clone());
		self.live.insert(
			suffix,
			Advertised {
				id,
				hops: hops.clone(),
				cost,
			},
		);
		stream.writer.buffer(&lite::AnnounceBroadcast::Active {
			suffix: wire,
			hops,
			cost,
		})?;
		self.sent(stream)?;
		Ok(())
	}

	/// Replace the peer's advertisement for `suffix` with another identity or epoch: an
	/// end and a fresh start, so the peer mints another identity for it.
	fn restart(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		hops: Hops,
		cost: crate::origin::Cost,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		tracing::debug!(route = %absolute, "restart");
		self.retract(stream, suffix.clone(), absolute)?;
		self.start(stream, suffix, hops, cost)?;
		Ok(())
	}

	/// Retract the peer's advertisement for `suffix`, if it holds one.
	fn retract(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		suffix: crate::Path,
		absolute: &crate::Path,
	) -> Result<(), Error> {
		let Some(advertised) = self.live.remove(&suffix) else {
			// Filtered on the way out; the peer never saw it.
			return Ok(());
		};
		crate::util::shrink(&mut self.live);
		tracing::debug!(route = %absolute, "unannounce");
		match advertised.id {
			Some(id) => {
				self.encoder.end(id);
				stream.writer.buffer(&lite::AnnounceBroadcast::EndedId { id })?
			}
			// An ended announce doesn't need hops; the receiver matches on path only.
			None => stream.writer.buffer(&lite::AnnounceBroadcast::Ended {
				suffix,
				hops: Hops::new(),
			})?,
		}
		self.sent(stream)?;
		Ok(())
	}

	/// Buffer ANNOUNCE_INIT (Lite01/02) or ANNOUNCE_OK and its initial actives (Lite05+).
	fn init(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
	) -> Result<(), Error> {
		if !matches!(self.version, Version::Lite01 | Version::Lite02) && !self.version.has_announce_ok() {
			return Ok(());
		}
		if self.version.has_synced() {
			stream.writer.buffer(&lite::AnnounceOk {
				origin: self.self_origin,
				active: 0,
			})?;
			self.initial = Some(announced.pending_len());
			return Ok(());
		}
		let initial: Vec<_> = super::replay::initial(std::iter::from_fn(|| announced.try_next()))
			.into_iter()
			.filter_map(|update| {
				let suffix = update.prefix;
				if !self.permitted(&suffix) {
					return None;
				}
				let absolute = origin.root().rejoin(&suffix);
				let (hops, cost) = self.outgoing(&update.route, &absolute)?;
				tracing::debug!(route = %absolute, "announce");
				Some((suffix, hops, cost))
			})
			.collect();
		match self.version {
			Version::Lite01 | Version::Lite02 => {
				let suffixes = initial.iter().map(|(suffix, ..)| suffix.clone()).collect();
				stream.writer.buffer(&lite::AnnounceInit { suffixes })?;
				// The peer holds these now, so a later retraction or narrower grant ends them.
				for (suffix, hops, cost) in initial {
					self.live.insert(suffix, Advertised { id: None, hops, cost });
				}
			}
			_ => {
				stream.writer.buffer(&lite::AnnounceOk {
					origin: self.self_origin,
					active: initial.len() as u64,
				})?;
				for (suffix, hops, cost) in initial {
					self.start(stream, suffix, hops, cost)?;
				}
			}
		}
		Ok(())
	}

	/// Retract every live announcement and FIN once flushed. An unanswered request
	/// still gets its initial burst first, since the peer expects that before a FIN.
	fn withdraw(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
	) -> Result<(), Error> {
		match self.phase {
			AnnouncePhase::Withdrawing | AnnouncePhase::Closing => return Ok(()),
			AnnouncePhase::Init => self.init(stream, origin, announced)?,
			AnnouncePhase::Running => {}
		}
		for suffix in self.live.keys().cloned().collect::<Vec<_>>() {
			self.retract(stream, suffix.clone(), &origin.root().rejoin(&suffix))?;
		}
		if self.initial.take().is_some() {
			stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
		}
		self.phase = AnnouncePhase::Withdrawing;
		Ok(())
	}

	/// Stream updates as they arrive. Closure wins the race so a dead peer can't
	/// stall on a busy announce feed.
	fn poll(
		&mut self,
		stream: &mut Stream<Transport, Version>,
		origin: &origin::Consumer,
		announced: &mut origin::Routes,
		waiter: &kio::Waiter,
		violation: impl FnOnce() -> Error,
	) -> Poll<Result<(), Error>> {
		if matches!(self.phase, AnnouncePhase::Init) {
			// Start from the grant the setup token earns, so the initial set never
			// advertises something it would withdraw, or abort over, a moment later.
			if let Some(auth) = &self.auth {
				ready!(auth.poll_setup_answered(waiter));
				if let Poll::Ready(permit) = auth.poll_permit(&mut self.epoch, waiter) {
					self.permit = permit;
				}
			}
			self.init(stream, origin, announced)?;
			self.phase = AnnouncePhase::Running;
		}

		loop {
			// Deliver the buffered updates before selecting more work.
			ready!(stream.writer.poll_flush(waiter))?;

			if matches!(self.phase, AnnouncePhase::Withdrawing) {
				stream.writer.finish()?;
				self.phase = AnnouncePhase::Closing;
			}

			if matches!(self.phase, AnnouncePhase::Closing) {
				return stream.writer.poll_closed(waiter);
			}

			if self.replay {
				let revoked = self
					.live
					.keys()
					.filter(|suffix| !self.permitted(suffix))
					.cloned()
					.collect();
				announced.replay(self.live.keys(), &revoked);
				self.replay = false;
			}

			// A grant change applies before the next update, so a route it no longer
			// covers is withdrawn rather than re-sent.
			if let Some(auth) = &self.auth
				&& let Poll::Ready(permit) = auth.poll_permit(&mut self.epoch, waiter)
				&& self.permit != permit
			{
				self.regrant(stream, origin, permit)?;
				continue;
			}

			if let Poll::Ready(res) = stream.reader.poll_recv::<NoUpdate>(waiter) {
				return Poll::Ready(match res {
					Received::Ended => Ok(()),
					Received::Reset(err, _) => Err(err),
					Received::Malformed(_) | Received::Truncated(_) => Err(violation()),
					Received::Message(never) => match never {},
				});
			}
			if self.initial == Some(0) {
				stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
				self.initial = None;
				continue;
			}
			let Poll::Ready(next) = announced.poll_next(waiter) else {
				if self.initial.take().is_some() {
					stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
					continue;
				}
				return Poll::Pending;
			};

			let (update, active, restart) = match next {
				Some(origin::RouteEvent {
					kind: origin::RouteKind::Start | origin::RouteKind::Update,
					announce: update,
				}) => (update, true, false),
				Some(origin::RouteEvent {
					kind: origin::RouteKind::Restart,
					announce: update,
				}) => (update, true, true),
				Some(origin::RouteEvent {
					kind: origin::RouteKind::End | origin::RouteKind::Offline,
					announce: update,
				}) => (update, false, false),
				None => {
					if self.initial.take().is_some() {
						stream.writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 })?;
						continue;
					}
					// The buffer is empty (flushed at the loop top), so FIN now and
					// wait for the acknowledgement.
					stream.writer.finish()?;
					self.phase = AnnouncePhase::Closing;
					continue;
				}
			};

			let absolute = origin.root().rejoin(&update.prefix);
			let suffix = update.prefix;

			if !active || !self.permitted(&suffix) {
				self.retract(stream, suffix, &absolute)?;
				continue;
			}

			match self.outgoing(&update.route, &absolute) {
				Some((hops, cost)) if restart && self.live.contains_key(&suffix) => {
					self.restart(stream, suffix, hops, cost, &absolute)?;
				}
				Some((hops, cost)) => self.advertise(stream, suffix, hops, cost, &absolute)?,
				// The chain must not be forwarded (reflected, or full): retract
				// whatever the peer holds.
				None => self.retract(stream, suffix, &absolute)?,
			}
		}
	}
}

/// One kind of request stream (TRACK, SUBSCRIBE, FETCH), served by [`RequestServe`].
trait Request: Sized {
	/// Names the request in logs.
	const KIND: &'static str;
	/// Whether we answer the requester's FIN with our own. Otherwise we reset: the reply
	/// would end short, and a FIN there would read as a whole one.
	const GRACEFUL: bool;
	/// The active ID shared by SUBSCRIBE and DATAGRAMS, also counted in the subscriptions peak.
	fn subscribe_id(_msg: &Self::Message) -> Option<u64> {
		None
	}
	/// Whether the request carries track data (a subscription or a fetch), which keeps
	/// the session from reading as idle while it is open.
	const DATA: bool = false;
	/// Whether the request stays open past its reply, keeping what serving it took, until
	/// the requester closes its side.
	const HOLDS: bool;
	/// The message that opens the stream, owned so it outlives the bytes it came from.
	type Message: std::fmt::Debug;

	/// The group a finished reply carried, kept until the peer acknowledges it so the stream
	/// resets if the group expires first.
	fn stale(self) -> Option<group::Consumer> {
		None
	}
	/// What the requester may send after the request, as it travels; [`NoUpdate`] for nothing.
	type Update: Resolve<Self::Message>;

	/// Decode the message that opens the stream.
	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError>;

	/// The broadcast and track the request names.
	fn target(msg: &Self::Message) -> (&crate::Path, &str);

	/// Move the track name out of the message as the request starts, so the log context
	/// keeps the one copy.
	fn take_track(msg: &mut Self::Message) -> Cow<'static, str>;

	/// The identity the request pins, if any.
	fn identity(msg: &Self::Message) -> Option<&crate::Identity>;

	/// The origin node the request names (lite-07), or 0 to let this side select, and
	/// how many leading segments of its broadcast make up the prefix of the route it
	/// follows.
	fn node(msg: &Self::Message) -> Option<crate::route::NodeName>;

	/// Start answering, once the broadcast resolves. `track` is the name [`Request::take_track`]
	/// moved out of `msg`, which no longer holds it.
	fn start(
		shared: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error>;

	/// Apply an update from the requester.
	fn update(&mut self, update: Resolved<Self>);

	/// Whether a clean FIN from the requester on `version` means "no further updates; deliver
	/// what was requested and close cleanly once accounted for" rather than cancelling.
	fn accepts_fin(_version: Version) -> bool {
		false
	}

	/// Note that the requester cleanly FINed its send direction (no further updates will come).
	fn peer_fin(&mut self) {}

	/// Follows the relays what it sends comes through, with how to write them, as it starts.
	/// `None` for a reply that never says.
	fn via(&self) -> Option<(Via, WritePath)> {
		None
	}

	/// Whether updates wait to apply, the request still asking for what it did before them.
	fn deferring(&self) -> bool {
		false
	}

	/// Write the reply: `Continue` after each unit of work, so the requester is checked
	/// between them even while work stays ready, and `Break` once all of it is buffered.
	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>>;
}

/// Writes a path as its stream's own message.
type WritePath = fn(&mut Writer<crate::transport::boxed::SendStream, Version>, lite::RelayPath) -> Result<(), Error>;

/// The update of a request that takes none: any byte after the request is a violation.
#[derive(Debug)]
pub(super) enum NoUpdate {}

impl<'a> Decode<'a, Version> for NoUpdate {
	fn decode(_: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		Err(DecodeError::ExpectedEnd)
	}
}

/// An update as it travels, resolved against what the stream carried before it.
trait Resolve<M>: for<'a> Decode<'a, Version> + std::fmt::Debug {
	/// What the stream carried so far, seeded by the request.
	type State;
	/// The update [`Request::update`] applies.
	type Resolved: std::fmt::Debug;

	fn state(msg: &M, version: Version) -> Self::State;
	fn resolve(self, state: &mut Self::State) -> Result<Self::Resolved, DecodeError>;

	/// The ranges the stream lists beyond its first, counted against the session's.
	fn extra_ranges(_state: &Self::State) -> usize {
		0
	}

	/// `earlier` followed by `later`, for updates that wait on the reply to start: by default
	/// the later replaces the earlier.
	fn then(earlier: Self::Resolved, later: Self::Resolved) -> Self::Resolved {
		let _ = earlier;
		later
	}
}

/// The update a request applies.
type Resolved<R> = <<R as Request>::Update as Resolve<<R as Request>::Message>>::Resolved;

impl<M> Resolve<M> for NoUpdate {
	type State = ();
	type Resolved = Self;

	fn state(_: &M, _: Version) {}

	fn resolve(self, _: &mut ()) -> Result<Self, DecodeError> {
		match self {}
	}
}

impl Resolve<lite::Datagrams<'static>> for lite::DatagramsUpdate {
	type State = ();
	type Resolved = Self;

	fn state(_: &lite::Datagrams<'static>, _: Version) {}

	fn resolve(self, _: &mut ()) -> Result<Self, DecodeError> {
		Ok(self)
	}
}

/// Each lite-07 update edits the live ranges, which only the stream's history names.
impl Resolve<lite::Subscribe<'static>> for lite::SubscribeUpdate {
	type State = lite::LiveRanges;
	type Resolved = LiveUpdate;

	fn state(msg: &lite::Subscribe<'static>, version: Version) -> lite::LiveRanges {
		lite::LiveRanges::new(version, &msg.ranges)
	}

	fn resolve(mut self, live: &mut lite::LiveRanges) -> Result<LiveUpdate, DecodeError> {
		let edit = std::mem::replace(&mut self.ranges, lite::RangeEdit::Replace(Vec::new()));
		let ranges = live.apply(edit)?;
		// Lite-07 carries a priority and order per range, which rank each group by the ranges
		// wanting it (see [`Steer::serving`]). The subscription's as a whole still ranks a group
		// no range wants, orders the cursor, and asks upstream.
		if live.reports_starts() {
			let policy = live.top();
			self.priority = policy.priority;
			self.order = policy.order;
		}
		Ok(self.with_ranges(ranges))
	}

	fn extra_ranges(live: &lite::LiveRanges) -> usize {
		live.extra()
	}

	fn then(earlier: LiveUpdate, later: LiveUpdate) -> LiveUpdate {
		then(earlier, later)
	}
}

/// A SUBSCRIBE_UPDATE resolved by Range ID.
type LiveUpdate = lite::SubscribeUpdate<lite::Applied>;

/// `earlier` followed by `later`: the later's preferences, and both edits as one.
fn then(earlier: LiveUpdate, mut later: LiveUpdate) -> LiveUpdate {
	let ranges = std::mem::replace(&mut later.ranges, lite::Applied::Replace(Vec::new()));
	later.with_ranges(earlier.ranges.then(ranges))
}

/// Serves one request stream: decode the request, resolve its broadcast, drive the
/// kind's reply, then FIN.
///
/// It owns the reader for the whole wait, so however the reply is waiting, the requester
/// closing its send direction (FIN or reset) ends it. An abandoned request then releases
/// its upstream lookup instead of pinning it for an answer nobody reads. Updates are not a
/// close: they reach the reply, held until it starts.
struct RequestServe<R: Request> {
	shared: Arc<Shared>,
	// Taken to abort.
	stream: Option<Stream<Transport, Version>>,
	state: RequestState<R::Message, R>,
	// Counted in `Shared::owed` until the reply is delivered, so a draining close waits for it.
	owing: bool,
	// Retained through Drain, even after the request message is gone.
	subscription: Option<Subscribed>,
	// Holds the session busy while a subscription or fetch is open.
	_working: Option<crate::session::Working>,
	// What resolves each update, seeded once the request decodes.
	history: Option<<R::Update as Resolve<R::Message>>::State>,
	// The updates that arrived before the reply started, folded into one.
	update: Option<Resolved<R>>,
	/// Ends the request, even mid-reply, once the session stops allowing its broadcast.
	gate: Option<crate::origin::Admission>,
	// Log context, filled in after the decode. Relative to the origin's root, so a path
	// too long under it is refused by the lookup, on this stream alone.
	broadcast: crate::Path,
	// Moved out of the message as the request starts; until then, read from the message.
	// See `RequestServe::track`.
	track: Cow<'static, str>,
	// A reply that always has another group ready still lets the session's other tasks run.
	budget: kio::coop::Budget,
	// The requester cleanly FINed its send direction (accepted on lite-07 SUBSCRIBE: no further
	// updates, deliver the requested ranges and FIN once accounted for).
	peer_fin: bool,
	// Over a link between two relays: what the peer is told of the relays before this one.
	tell: Option<Box<(super::Tell, WritePath)>>,
}

/// What a subscription holds of its session, released on drop.
struct Subscribed {
	id: u64,
	_slot: crate::session::Slot,
	/// Its ranges beyond the first.
	ranges: crate::session::Slot,
}

enum RequestState<M, R> {
	Decode,
	/// Resolving the split-horizon origin (waits on the peer's SETUP), then the
	/// broadcast (may wait on a dynamic handler).
	Resolve {
		msg: M,
		requesting: Option<origin::Lookup>,
	},
	Serve(R),
	/// FIN the reply, and keep the request until the requester closes its side.
	Hold {
		// Held for what serving it took (TRACK: the query).
		_request: R,
		finished: bool,
		acked: bool,
	},
	/// FIN and wait for the acknowledgement.
	Finish {
		finished: bool,
		/// The group a reply carried, which resets the stream if it expires first.
		stale: Option<group::Consumer>,
	},
}

impl<R: Request> RequestServe<R> {
	fn new(shared: Arc<Shared>, stream: Stream<Transport, Version>) -> Self {
		shared.owed.fetch_add(1, Ordering::Relaxed);
		let _working = R::DATA.then(|| shared.session.work().start());
		Self {
			shared,
			stream: Some(stream),
			state: RequestState::Decode,
			owing: true,
			subscription: None,
			_working,
			history: None,
			update: None,
			gate: None,
			broadcast: Default::default(),
			track: Default::default(),
			budget: kio::coop::Budget::new(32),
			peer_fin: false,
			tell: None,
		}
	}

	/// The track name, for logs: one copy, held by the message until the request starts.
	fn track(&self) -> &str {
		match &self.state {
			RequestState::Resolve { msg, .. } => R::target(msg).1,
			_ => &self.track,
		}
	}

	/// The reply no longer owes the peer anything a draining close should wait for.
	fn settle(&mut self) {
		if std::mem::take(&mut self.owing) {
			self.shared.owed.fetch_sub(1, Ordering::Relaxed);
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		match ready!(self.poll_serve(waiter)) {
			Ok(()) => {
				tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), "{} complete", R::KIND);
				Poll::Ready(Ok(()))
			}
			Err(err) if matches!(self.state, RequestState::Decode) => Poll::Ready(Err(err)),
			Err(err) => {
				tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), %err, "{} ended", R::KIND);
				self.stream.take().expect("stream present").writer.abort(&err);
				Poll::Ready(Ok(()))
			}
		}
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(gate) = &mut self.gate
			&& !gate.pending()
			&& gate.auth.poll_denied(waiter).is_ready()
		{
			return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
		}
		loop {
			if self.budget.poll_yield(waiter).is_pending() {
				// A reply that never stalls only parks here, so bill what was delivered: unsettled
				// frames would otherwise pile up for the whole transfer.
				if let Some(stream) = &mut self.stream {
					stream.writer.poll_settle(waiter);
				}
				return Poll::Pending;
			}
			// Once answered, the requester's FIN is the normal end, not a cancel. On lite-07
			// SUBSCRIBE, a clean requester FIN means no further updates will follow: keep
			// delivering the requested ranges until accounted for, while watching writer close
			// so STOP_SENDING still cancels promptly.
			if matches!(self.state, RequestState::Resolve { .. } | RequestState::Serve(_)) {
				if !self.peer_fin {
					if let Poll::Ready(next) = self.poll_requester(waiter) {
						// One update per pass, so the budget above charges each; reading again
						// before serving keeps the reader's waker registered.
						if let Some(update) = next? {
							self.apply(update);
							continue;
						}
						if R::accepts_fin(self.shared.version) {
							self.peer_fin = true;
							if let RequestState::Serve(request) = &mut self.state {
								request.peer_fin();
							}
							continue;
						}
						if !R::GRACEFUL {
							return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
						}
						// Drop the reply mid-flight: anything half-sent is cancelled rather than
						// completed for nobody. A request that never started moves its name into
						// the log context, as `start` would.
						self.gate = None;
						if let RequestState::Resolve { mut msg, .. } = std::mem::replace(
							&mut self.state,
							RequestState::Finish {
								finished: false,
								stale: None,
							},
						) {
							self.track = R::take_track(&mut msg);
						}
					}
				} else if let Poll::Ready(closed) =
					self.stream.as_mut().expect("stream present").writer.poll_closed(waiter)
				{
					return Poll::Ready(Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel))));
				}
			}

			let stream = self.stream.as_mut().expect("stream present");
			match &mut self.state {
				RequestState::Decode => {
					let version = self.shared.version;
					let msg = ready!(stream.reader.poll_recv_with(waiter, |r| R::decode(r, version)))
						.required(&self.shared.session)?;
					self.history = Some(R::Update::state(&msg, version));
					let (broadcast, track) = R::target(&msg);
					self.broadcast = broadcast.clone();
					if let Some(id) = R::subscribe_id(&msg) {
						if !self.shared.subscribe_ids.lock().unwrap().insert(id) {
							return Poll::Ready(Err(protocol_violation(
								&self.shared.session,
								"duplicate subscription ID",
							)));
						}
						self.subscription = Some(Subscribed {
							id,
							_slot: self.shared.subscriptions.hold(),
							ranges: self.shared.ranges.empty(),
						});
					}
					tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %track, request = ?msg, "{} started", R::KIND);
					self.state = RequestState::Resolve { msg, requesting: None };
					// Decoded, so a refusal is answered on the stream.
					self.count_ranges()?;
				}
				RequestState::Resolve { msg, requesting } => {
					if self.gate.is_none() {
						// A claim can reach the reader before its route lands. Wait for that
						// route and exclude the ingress peer before deciding this is a miss.
						let origin = ready!(self.shared.poll_serving_origin(waiter));
						let path = R::target(msg).0;
						let identity = R::identity(msg);
						let node = R::node(msg);
						let Some(origin) = ready!(self.shared.poll_node_filter(origin, path, identity, node, waiter))
						else {
							return Poll::Ready(Err(Error::Stream(StreamError::Unroutable)));
						};
						let mut admission = if node.is_some() {
							crate::origin::Admission::table(crate::auth::Gate::new(
								self.shared.auth.clone(),
								path.clone(),
								crate::auth::Direction::Publish,
							))
						} else {
							origin.request_gate(&self.shared.auth, path, identity)
						};
						if !admission.pending() {
							if admission.auth.poll_denied(waiter).is_ready() {
								return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
							}
							*requesting = Some(origin.lookup(path.clone(), identity).into_inner());
						}
						self.gate = Some(admission);
					}
					let broadcast = if let Some(lookup) = requesting {
						ready!(lookup.poll_ok(waiter))?
					} else {
						let admission = self.gate.as_mut().expect("resolved origin");
						ready!(admission.poll_select(waiter))?;
						if admission.auth.poll_denied(waiter).is_ready() {
							return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
						}
						admission.selected().expect("unlisted selection")
					};
					// Any placeholder but `Decode`, so a failed start is answered on the stream.
					let RequestState::Resolve { mut msg, .. } = std::mem::replace(
						&mut self.state,
						RequestState::Finish {
							finished: false,
							stale: None,
						},
					) else {
						unreachable!()
					};
					self.track = R::take_track(&mut msg);
					let mut request = R::start(&self.shared, msg, &self.track, broadcast)?;
					if let Some(update) = self.update.take() {
						request.update(update);
					}
					if self.peer_fin {
						request.peer_fin();
					}
					self.tell = self.shared.tell(&request);
					self.state = RequestState::Serve(request);
				}
				RequestState::Serve(request) => {
					// Before the reply, which nothing may ever feed. One at a time, so a peer that
					// stalled hears where the track comes from now.
					if let Some((tell, write)) = self.tell.as_deref_mut() {
						while stream.writer.poll_flush(waiter)?.is_ready()
							&& let Poll::Ready(path) = tell.poll(waiter)
						{
							write(&mut stream.writer, path)?;
						}
					}
					let step = request.poll(&self.shared, &mut stream.writer, waiter);
					// Parked, perhaps right after writing a frame: an acknowledgement then wakes
					// this to bill it.
					if step.is_pending() {
						stream.writer.poll_settle(waiter);
					}
					// Any update that waited may have applied.
					self.count_ranges()?;
					if ready!(step)?.is_break() {
						let RequestState::Serve(request) = std::mem::replace(
							&mut self.state,
							RequestState::Finish {
								finished: false,
								stale: None,
							},
						) else {
							unreachable!()
						};
						if R::HOLDS {
							self.state = RequestState::Hold {
								_request: request,
								finished: false,
								acked: false,
							};
						} else {
							self.state = RequestState::Finish {
								finished: false,
								stale: request.stale(),
							};
						}
					}
				}
				RequestState::Hold { finished, acked, .. } => {
					if !*finished {
						// A reply blocked on flow control may never unblock, so a requester
						// leaving before it is out cancels it and lets go of the request.
						if stream.writer.poll_flush(waiter)?.is_pending() {
							let closed = ready!(self.poll_closed(waiter));
							self.state = RequestState::Finish {
								finished: false,
								stale: None,
							};
							closed?;
							return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
						}
						stream.writer.finish()?;
						*finished = true;
					}
					// The reply is the peer's once acknowledged; the hold itself owes nothing.
					let delivered = *acked || stream.writer.poll_close(waiter).is_ready();
					*acked = delivered;
					if delivered {
						self.settle();
					}
					// A FIN or reset both release the hold. A stray byte closes the
					// session in poll_requester before we let go of the request.
					let _ = ready!(self.poll_closed(waiter));
					self.gate = None;
					self.state = RequestState::Finish {
						finished: true,
						stale: None,
					};
					if delivered {
						return Poll::Ready(Ok(()));
					}
				}
				RequestState::Finish { finished, .. } => {
					// Those bytes hold the connection until acknowledged, so a reply gone stale
					// while it waits is reset rather than left to stall the streams behind it.
					if !*finished {
						let Poll::Ready(flushed) = stream.writer.poll_flush(waiter) else {
							return self.poll_stale(waiter);
						};
						flushed?;
						stream.writer.finish()?;
						*finished = true;
					}
					// Only transport teardown remains once the subscriber has settled its tail.
					// A transport ACK does not say the application read the tail, and a
					// receiver may drop unread bytes on close: the subscriber FINs once its
					// tail accounting settles, so wait for that unless it already FINed.
					if R::GRACEFUL && self.shared.version.waits_for_subscriber_fin() && !self.peer_fin {
						ready!(self.poll_closed(waiter))?;
					}
					self.gate = None;
					let stream = self.stream.as_mut().expect("stream present");
					return match stream.writer.poll_close(waiter) {
						Poll::Ready(closed) => Poll::Ready(closed),
						Poll::Pending => self.poll_stale(waiter),
					};
				}
			}
		}
	}

	/// Read the requester's next message while we answer: an update, or `None` once it FINs
	/// its send direction.
	fn poll_requester(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Resolved<R>>, Error>> {
		let stream = self.stream.as_mut().expect("stream present");
		let update = ready!(stream.reader.poll_recv::<R::Update>(waiter)).optional(&self.shared.session)?;
		let Some(update) = update else {
			return Poll::Ready(Ok(None));
		};
		let history = self.history.as_mut().expect("seeded by the request");
		let update = update
			.resolve(history)
			.map_err(|err| protocol_violation(&self.shared.session, err))?;
		self.count_ranges()?;
		Poll::Ready(Ok(Some(update)))
	}

	/// Count the ranges the subscription now lists, refusing it alone when they take the
	/// session past its limit. Ranges it retired stay counted until the update applies.
	fn count_ranges(&mut self) -> Result<(), Error> {
		let (Some(subscription), Some(history)) = (&mut self.subscription, &self.history) else {
			return Ok(());
		};
		let listed = R::Update::extra_ranges(history);
		let held = subscription.ranges.count();
		let deferring = match &self.state {
			RequestState::Resolve { .. } => true,
			RequestState::Serve(request) => request.deferring(),
			_ => false,
		};
		if listed == held || (deferring && listed < held) {
			return Ok(());
		}
		subscription
			.ranges
			.resize(&self.shared.ranges, listed)
			// `TOO_MANY_REQUESTS` is a session code alone.
			.map_err(|_| Error::Stream(StreamError::NotSupported))
	}

	/// Ready with `Old` once a finishing reply's group goes stale while its bytes wait.
	fn poll_stale(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let RequestState::Finish { stale: Some(group), .. } = &mut self.state else {
			return Poll::Pending;
		};
		match group.poll_expired(waiter) {
			true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			false => Poll::Pending,
		}
	}

	/// Ready once the requester closes its send direction, `Ok` for a FIN. Updates until then
	/// still reach the reply, each charged to the budget.
	fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		while let Some(update) = ready!(self.poll_requester(waiter))? {
			self.apply(update);
			ready!(self.budget.poll_yield(waiter));
		}
		Poll::Ready(Ok(()))
	}

	/// Each update reaches the reply, or waits for it to start.
	fn apply(&mut self, update: Resolved<R>) {
		match &mut self.state {
			RequestState::Serve(request) => request.update(update),
			_ => {
				self.update = Some(match self.update.take() {
					Some(earlier) => <R::Update as Resolve<R::Message>>::then(earlier, update),
					None => update,
				})
			}
		}
	}
}

impl<R: Request> Drop for RequestServe<R> {
	fn drop(&mut self) {
		if let Some(subscription) = &self.subscription {
			self.shared.subscribe_ids.lock().unwrap().remove(&subscription.id);
		}
		self.settle();
	}
}

/// Answers a TRACK stream with the track's TRACK_INFO.
///
/// The open stream is interest in the track: the query that answered it stays until the
/// requester closes its side, so demand holds while the requester moves on to SUBSCRIBE.
enum TrackInfoServe {
	/// The stream track's query, its Lite-05/06 fallback, and once answered, the name's
	/// datagram track held for the SUBSCRIBE alongside.
	Track(track::Resolving, Option<Box<Legacy>>, Option<DatagramHold>),
	/// Lite-05/06: a name no stream track has, answered for its datagram track.
	Datagrams(datagram::Consumer),
	/// Answered from the datagram track, which stays asked for while held for the SUBSCRIBE
	/// alongside.
	Held(
		#[expect(dead_code, reason = "held for its drop")] datagram::Consumer,
		#[expect(dead_code, reason = "held for its drop")] DatagramHold,
	),
}

impl Request for TrackInfoServe {
	const KIND: &'static str = "track info";
	const GRACEFUL: bool = false;
	const HOLDS: bool = true;
	type Message = lite::Track<'static>;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Track::decode(r, version).map(lite::Track::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(
		shared: &Shared,
		_: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let legacy = Legacy::new(shared.version, &broadcast, track);
		match broadcast.lookup(track, false) {
			Ok(track) => Ok(Self::Track(track.info().into_inner(), legacy, None)),
			Err(unserved) => Ok(Self::Datagrams(Legacy::datagrams(legacy, unserved.into())?)),
		}
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
		if let Self::Track(querying, legacy, _) = self {
			match querying.poll_ok(waiter) {
				Poll::Ready(Err(err)) => {
					let refusal = querying.refusal().unwrap_or_else(|| err.into());
					*self = Self::Datagrams(Legacy::datagrams(legacy.take(), refusal)?);
				}
				Poll::Ready(Ok(_)) => {}
				Poll::Pending => {
					if let Poll::Ready(consumer) = Legacy::poll_datagrams(legacy, waiter) {
						*self = Self::Datagrams(consumer);
					}
				}
			}
		}
		let (querying, legacy, held) = match self {
			Self::Track(querying, legacy, held) => (querying, legacy, held),
			Self::Datagrams(consumer) => {
				let info = ready!(consumer.poll_info(waiter))?;
				writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
				writer.buffer(&lite::TrackInfo {
					refresh: crate::track::Refresh::default(),
					priority: info.priority,
					max_age: None,
					timescale: info.timescale,
					compression: crate::track::Compression::None,
				})?;
				// As a stream track's answer does, though only lite-05/06 get here, which
				// never negotiate the extension.
				if ietf {
					writer.buffer(&lite::ietf::TrackProperties(Default::default()))?;
				}
				let hold = shared.held_datagrams.hold(consumer);
				*self = Self::Held(consumer.clone(), hold);
				return Poll::Ready(Ok(ControlFlow::Break(())));
			}
			Self::Held(..) => unreachable!("answered once"),
		};
		let info = ready!(querying.poll_ok(waiter))?;
		crate::ietf::flate::egress(&info, shared.version.has_compression())?;
		// The datagrams beside the stream track, read from this answer on. A pending ask goes,
		// rather than held as long as the requester keeps the stream open.
		*held = legacy
			.take()
			.and_then(|legacy| legacy.live())
			.map(|consumer| shared.held_datagrams.hold(&consumer));

		// Ahead of the track's groups, which a subscriber holds unread until it lands.
		writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
		// TRACK_INFO only flows on Lite05+ (the encode errors otherwise).
		writer.buffer(&lite::TrackInfo::serve(&info, shared.version))?;
		if ietf {
			writer.buffer(&lite::ietf::TrackProperties(info.properties.clone()))?;
		}
		Poll::Ready(Ok(ControlFlow::Break(())))
	}
}

/// Answers a TRACKS stream: the broadcast's listed tracks, SYNCED, then each change,
/// until the broadcast ends or a newer listing of it on the session replaces this one.
///
/// Each listing queues the broadcast's whole listed set, so the session lists each
/// broadcast once: duplicates would multiply that memory and every change's fanout. A
/// newer listing replaces the older rather than being refused, since a subscriber that
/// stops listing and lists again can open the new stream before we see the old one close.
struct TracksServe {
	tracks: crate::broadcast::Tracks,
}

impl Request for TracksServe {
	const KIND: &'static str = "tracks";
	const GRACEFUL: bool = false;
	const HOLDS: bool = false;
	type Message = lite::Tracks;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Tracks::decode(r, version)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, "")
	}

	fn take_track(_: &mut Self::Message) -> Cow<'static, str> {
		Cow::Borrowed("")
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(shared: &Shared, _: Self::Message, _: &str, broadcast: crate::broadcast::Consumer) -> Result<Self, Error> {
		Ok(Self {
			tracks: broadcast.tracks_as(shared.lister)?,
		})
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		// Pull an event only once the last is out, so a stalled requester's changes collapse
		// in the listing's queue rather than pile up here.
		ready!(writer.poll_flush(waiter))?;
		let next = if ready!(shared.peer_setup.poll_track_resync(waiter)) {
			self.tracks.poll_next_update(waiter)
		} else {
			self.tracks
				.poll_next(waiter)
				.map(|result| result.map(|event| event.map(crate::broadcast::TracksUpdate::Event)))
		};
		let event = match ready!(next)? {
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Added { name, info })) => {
				lite::TracksEvent::Added {
					name: name.to_string().into(),
					info: match info {
						crate::broadcast::Listed::Track(info) => {
							lite::Listed::Track(lite::TrackInfo::serve(&info, shared.version))
						}
						crate::broadcast::Listed::Datagrams(info) => lite::Listed::Datagrams(info.into()),
					},
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Removed { kind, name })) => {
				lite::TracksEvent::Removed {
					kind,
					name: name.to_string().into(),
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Finished { kind, name })) => {
				lite::TracksEvent::Finished {
					kind,
					name: name.to_string().into(),
				}
			}
			Some(crate::broadcast::TracksUpdate::Event(crate::broadcast::TracksEvent::Synced)) => {
				lite::TracksEvent::Synced
			}
			Some(crate::broadcast::TracksUpdate::Incomplete) => lite::TracksEvent::Incomplete,
			None => return Poll::Ready(Ok(ControlFlow::Break(()))),
		};
		writer.buffer(&event)?;
		Poll::Ready(Ok(ControlFlow::Continue(())))
	}
}

/// Answers a SUBSCRIBE stream: streams the track's groups
/// until the track ends.
enum SubscribeServe {
	/// Waiting for the model subscription to be confirmed.
	Confirm {
		/// Boxed: the request is far larger than the other states' handles.
		msg: Box<lite::Subscribe<'static>>,
		bounds: Bounds,
		subscribing: track::Subscribing,
		/// The newest group when the SUBSCRIBE arrived; see [`cursor_floor`].
		latest: Option<u64>,
		update: Option<LiveUpdate>,
		legacy: Option<Box<Legacy>>,
		/// Whether the subscriber already FINed its send direction (one-shot SUBSCRIBE).
		peer_fin: bool,
	},
	/// Streaming groups. Boxed: by far the largest state, and the enum is moved on every
	/// transition.
	Run(Box<TrackRun>),
	/// Lite-05/06: a name no stream track has, served from its datagram track as group
	/// datagrams keyed by its sequence.
	Datagrams {
		consumer: datagram::Consumer,
		id: u64,
		terms: DatagramTerms,
		/// Set once the track's info is known.
		send: Option<DatagramSend>,
	},
	/// The track finished: draining the in-flight group streams before the FIN.
	Drain {
		children: SendCell<kio::Tasks<Box<GroupServe>>>,
		/// The subscription's demand lasts until its groups drain. A relay cancels its
		/// upstream subscription once nobody subscribes, and the publisher then resets
		/// every group still on the wire. `None` only in passing between states.
		_track: Option<Box<track::Subscriber>>,
	},
}

impl Request for SubscribeServe {
	const KIND: &'static str = "subscribed";
	// Ending a subscription early is still a valid end.
	const GRACEFUL: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Subscribe<'static>;

	fn subscribe_id(msg: &Self::Message) -> Option<u64> {
		Some(msg.id)
	}

	type Update = lite::SubscribeUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Subscribe::decode(r, version).map(lite::Subscribe::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(
		shared: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let legacy =
			Legacy::new(shared.version, &broadcast, track).map(|legacy| legacy.adopting(&shared.held_datagrams));
		// A metadata subscription reads the copy apart for it where the broadcast keeps one,
		// so payload crosses no hop for it.
		let track = match broadcast.lookup(track, msg.meta) {
			Ok(track) => track,
			Err(unserved) => return Ok(Self::datagrams(Legacy::datagrams(legacy, unserved.into())?, &msg, None)),
		};
		let latest = track.latest_key();
		let bounds = Bounds::new(&msg.ranges, Bounds::legacy(shared.version, msg.max_delay));
		Ok(Self::subscribe(msg, bounds, &track, latest, None, legacy))
	}

	fn update(&mut self, update: LiveUpdate) {
		match self {
			Self::Confirm { update: pending, .. } => {
				*pending = Some(match pending.take() {
					Some(earlier) => then(earlier, update),
					None => update,
				})
			}
			Self::Run(run) => run.update(update),
			Self::Datagrams {
				consumer, terms, send, ..
			} => {
				*terms = DatagramTerms::new(update.priority, update.max_delay);
				consumer.set_priority(terms.priority);
				if let Some(send) = send {
					send.steer(*terms);
				}
			}
			// The track is over: nothing left to steer.
			Self::Drain { .. } => {}
		}
	}

	fn via(&self) -> Option<(Via, WritePath)> {
		let Self::Confirm { subscribing, .. } = self else {
			return None;
		};
		Some((subscribing.via(), |writer, path| {
			writer.buffer(&lite::SubscribeResponse::Path(path))
		}))
	}

	fn accepts_fin(version: Version) -> bool {
		version.keeps_subscribe_open()
	}

	fn deferring(&self) -> bool {
		matches!(self, Self::Confirm { .. })
	}

	fn peer_fin(&mut self) {
		match self {
			Self::Confirm { peer_fin, .. } => *peer_fin = true,
			Self::Run(run) => run.set_peer_fin(),
			Self::Datagrams { .. } | Self::Drain { .. } => {}
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		loop {
			match self {
				Self::Confirm {
					subscribing, legacy, ..
				} => {
					let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
					let track = match subscribing.poll_ok(waiter) {
						Poll::Ready(track) => track.map_err(|err| subscribing.refusal().unwrap_or_else(|| err.into())),
						Poll::Pending => {
							let consumer = ready!(Legacy::poll_datagrams(legacy, waiter));
							let Self::Confirm { msg, update, .. } = std::mem::replace(
								self,
								Self::Drain {
									children: Default::default(),
									_track: None,
								},
							) else {
								unreachable!()
							};
							*self = Self::datagrams(consumer, &msg, update);
							continue;
						}
					};
					let Self::Confirm {
						msg,
						bounds,
						latest,
						update,
						legacy,
						peer_fin,
						..
					} = std::mem::replace(
						self,
						Self::Drain {
							children: Default::default(),
							_track: None,
						},
					)
					else {
						unreachable!()
					};
					let mut track = match track {
						Ok(track) => track,
						Err(refusal) => {
							*self = Self::datagrams(Legacy::datagrams(legacy, refusal)?, &msg, update);
							continue;
						}
					};
					crate::ietf::flate::egress(track.info(), shared.version.has_compression())?;

					// `None` omits the per-frame timestamp prefix: any track before Lite05,
					// whose frames still carry timestamps in the model, just not on this wire.
					// Lite07 stamps a scale-less track's frames with their group's start.
					let stamp = Stamp::new(shared.version, track.info().timescale);

					// Lite05+ accepts implicitly: no SUBSCRIBE_OK, the immutable properties
					// live in TRACK_INFO, and the resolved range arrives as
					// SUBSCRIBE_START/END from the run loop. Older drafts still acknowledge
					// with SUBSCRIBE_OK here.
					if !shared.version.has_track_stream() {
						let info = lite::SubscribeOk {
							priority: msg.priority,
							max_delay: Duration::ZERO,
							start_group: None,
							end_group: None,
						};
						writer.buffer(&lite::SubscribeResponse::Ok(info))?;
					}

					// Track-level subscriber priority and group order. SUBSCRIBE_UPDATE
					// messages broadcast new values to the run loop (so future groups inherit
					// them) and the in-flight group machines (so they update via
					// PriorityHandle::steer). Lite-07 ranges carry their own, by Range ID.
					let terms = DatagramTerms::new(msg.priority, msg.max_delay);
					let steerings = Steerings::new(shared.version, &msg.ranges);
					let steer = steerings.steer(msg.priority, msg.order);
					let steer_tx = kio::Producer::new(steer.clone());

					let session = shared.session.clone();
					let publisher = track.info().priority;
					let timescale = track.info().timescale;
					let group = session.send_group(crate::priority::group(msg.priority, publisher));
					let sub = Subscription {
						session,
						id: msg.id,
						track_name: Arc::from(track.name()),
						priority: shared.priority.clone(),
						publisher,
						group,
						steer: steer_tx.consume(),
						steer_seen: steer.clone(),
						version: shared.version,
						stamp,
						outcomes: Default::default(),
						object_records: ietf && track.info().ietf().is_some(),
						meta: msg.meta,
					};

					let latest = latest
						.max(track.latest_key())
						.max(track.peek_largest().map(|largest| largest.group));
					let floor = cursor_floor(shared.version, bounds.groups().start(), latest);
					let mut run = TrackRun::new(sub, track, bounds, floor, (steer_tx, steerings));
					run.datagrams = LegacyDatagrams::join(legacy, msg.id, terms, timescale);
					if let Some(update) = update {
						run.update(update);
					}
					if peer_fin {
						run.set_peer_fin();
					}
					*self = Self::Run(Box::new(run));
				}
				Self::Run(run) => {
					// One datagram a step, beside the groups.
					let sent = match &mut run.datagrams {
						Some(datagrams) => match datagrams.poll_send(shared, waiter) {
							Poll::Ready(sent) => sent,
							Poll::Pending => false,
						},
						None => false,
					};
					// The live edge reached the boundary, so SUBSCRIBE_END was already sent (or
					// the version predates the track stream). Drain the in-flight group
					// machines, then FIN. Lite-07 never gets here: the subscriber's FIN ends it.
					match run.poll_step(writer, waiter) {
						Poll::Ready(Ok(ControlFlow::Continue(()))) => {
							return Poll::Ready(Ok(ControlFlow::Continue(())));
						}
						Poll::Ready(Ok(ControlFlow::Break(()))) => {}
						Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
						Poll::Pending if sent => return Poll::Ready(Ok(ControlFlow::Continue(()))),
						Poll::Pending => return Poll::Pending,
					}
					let Self::Run(run) = std::mem::replace(
						self,
						Self::Drain {
							children: Default::default(),
							_track: None,
						},
					) else {
						unreachable!()
					};
					let TrackRun { children, track, .. } = *run;
					*self = Self::Drain {
						children,
						_track: Some(Box::new(track)),
					};
				}
				Self::Drain { children, .. } => {
					ready!(children.poll(waiter));
					return Poll::Ready(Ok(ControlFlow::Break(())));
				}
				Self::Datagrams {
					consumer,
					id,
					terms,
					send,
				} => {
					if send.is_none() {
						let info = ready!(consumer.poll_info(waiter))?;
						let stats = consumer.delegate();
						*send = Some(DatagramSend::new(shared, *id, info, *terms, stats));
					}
					let send = send.as_mut().expect("set above");
					return match ready!(consumer.poll_recv_wire(waiter))? {
						Some((datagram, wire)) => {
							send.send(datagram, wire)?;
							Poll::Ready(Ok(ControlFlow::Continue(())))
						}
						None => {
							// A lite-05/06 subscriber reads a FIN as the end only after
							// SUBSCRIBE_END declared it, as a stream track's does. No stream
							// track holds groups below it, so every key is dropped, and the
							// subscriber settles without its tail grace.
							let (end, span) = DatagramEnd(send.end).settle(0);
							if let Some(span) = span {
								writer.buffer(&lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: span }))?;
							}
							writer.buffer(&lite::SubscribeResponse::End(lite::SubscribeEnd { group: end }))?;
							Poll::Ready(Ok(ControlFlow::Break(())))
						}
					};
				}
			}
		}
	}
}

/// Lite-05/06 carry a name's stream track and datagram track on one subscription: a name
/// with a stream track carries its datagram track beside it (see [`LegacyDatagrams`]), and
/// one with none is served from its datagram track alone.
///
/// Once the stream track's lookup is pending, the request asks for the datagram track too,
/// since a handler may leave a name it doesn't serve unanswered: a local datagram track
/// answers the name without waiting for the stream track's lookup, which resolves later
/// through an origin, so the request keeps this until one of them answers. A datagram track
/// waits for the stream track's answer instead while a producer serves the stream track. A
/// relayed broadcast's is asked for only once its stream track is not found (see
/// [`crate::broadcast::Consumer::has_local_datagrams`]). Of a name whose two kinds are both
/// asked for on demand, the first answered serves it.
struct Legacy {
	broadcast: crate::broadcast::Consumer,
	name: String,
	/// The name's datagram track, asked for beside the stream track: `None` until asked, as
	/// a relayed broadcast's stays, and `Some(None)` once a handler refused it. Held as a
	/// lookup, so it counts no subscription until a SUBSCRIBE sets its priority.
	datagrams: Option<Option<datagram::Consumer>>,
	/// A SUBSCRIBE's: the holds its datagram track is read from (see [`HeldDatagrams`]).
	held: Option<HeldDatagrams>,
}

impl Legacy {
	/// The fallback for a request on `version`, or `None` when the stream track's answer stands.
	fn new(version: Version, broadcast: &crate::broadcast::Consumer, name: &str) -> Option<Box<Self>> {
		(version.has_datagrams() && !version.has_datagram_tracks()).then(|| {
			Box::new(Self {
				broadcast: broadcast.clone(),
				name: name.to_string(),
				datagrams: None,
				held: None,
			})
		})
	}

	/// Serve a SUBSCRIBE: the datagram track it picks is read from the position of a hold of
	/// that same track, if any. Checked as it picks, since a pipelined SUBSCRIBE can wait on
	/// its stream track while the TRACK beside it is answered.
	fn adopting(mut self: Box<Self>, held: &HeldDatagrams) -> Box<Self> {
		self.held = Some(held.clone());
		self
	}

	/// `consumer`, or a hold's clone of the same track, read from that hold's answer on.
	fn adopt(&self, consumer: datagram::Consumer) -> datagram::Consumer {
		self.held
			.as_ref()
			.and_then(|held| held.find(&consumer))
			.unwrap_or(consumer)
	}

	/// The name's live datagram track, asking no handler: the request's own ask once
	/// answered, or one published or already asked for. An unanswered ask is dropped,
	/// which withdraws it.
	fn live(mut self) -> Option<datagram::Consumer> {
		let answered = self
			.datagrams
			.take()
			.flatten()
			.filter(|asked| matches!(asked.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(_))));
		let consumer = answered.or_else(|| self.broadcast.datagrams_live(&self.name))?;
		Some(self.adopt(consumer))
	}

	/// The datagram track to serve before the stream track answers: one a local handler or
	/// producer answered while no producer serves the stream track. Pending otherwise,
	/// waking with the stream track's lookup, which the caller polls first.
	fn poll_datagrams(legacy: &mut Option<Box<Self>>, waiter: &kio::Waiter) -> Poll<datagram::Consumer> {
		let Some(this) = legacy else {
			return Poll::Pending;
		};
		if this.datagrams.is_none() {
			// A relayed broadcast is left unasked, for the stream track's not-found to ask.
			if !this.broadcast.has_local_datagrams() {
				return Poll::Pending;
			}
			// So is a name nothing can answer yet, such as before a handler exists: only a
			// handler's refusal is final.
			let Ok(consumer) = this.broadcast.datagrams_lookup(&this.name) else {
				return Poll::Pending;
			};
			this.datagrams = Some(Some(consumer));
		}
		let asked = this.datagrams.as_mut().expect("asked above");
		let Some(consumer) = asked else {
			return Poll::Pending;
		};
		match ready!(consumer.poll_info(waiter)) {
			Ok(_) if this.broadcast.publishes_track(&this.name) => Poll::Pending,
			Ok(_) => {
				let consumer = asked.take().expect("checked above");
				Poll::Ready(this.adopt(consumer))
			}
			Err(_) => {
				*asked = None;
				Poll::Pending
			}
		}
	}

	/// The datagram track to serve instead when the stream track's lookup was refused as
	/// `refusal` says: only a name with no stream track has one. The refusal's error otherwise.
	fn datagrams(legacy: Option<Box<Self>>, refusal: track::Refusal) -> Result<datagram::Consumer, Error> {
		let Some(mut legacy) = legacy.filter(|_| refusal.is_absent()) else {
			return Err(refusal.error().clone());
		};
		let asked = match legacy.datagrams.take() {
			Some(asked) => asked,
			None => legacy.broadcast.datagrams_lookup(&legacy.name).ok(),
		};
		Ok(legacy.adopt(asked.ok_or_else(|| refusal.error().clone())?))
	}
}

/// Lite-05/06: the datagram tracks this session's answered TRACKs hold, read from each
/// answer on. The requester reads TRACK_INFO as the publisher accepting the name, but the
/// datagrams flow on the SUBSCRIBE it sends alongside, a separate stream that can arrive
/// later. That SUBSCRIBE reads from a clone of the hold, keeping its position, rather than
/// from its own arrival, which would lose what was written in between, up to the track's
/// 20 ms datagram age: a SUBSCRIBE arriving later skips what expired. The requester keeps
/// its TRACK open until the SUBSCRIBE has a response, so the hold outlasts its arrival.
///
/// A hold is matched by the track it reads, not by name, so one left on a track a route
/// change replaced never stands in for the current one. It is a passive observer: it keeps
/// a position without adding demand, which the SUBSCRIBE adds when it reads the track.
#[derive(Clone, Default)]
struct HeldDatagrams(Arc<Mutex<HeldState>>);

#[derive(Default)]
struct HeldState {
	next: u64,
	/// Oldest first, by key.
	holds: Vec<(u64, datagram::Consumer)>,
}

impl HeldDatagrams {
	/// Hold `consumer`'s track from its position until the returned hold drops.
	fn hold(&self, consumer: &datagram::Consumer) -> DatagramHold {
		let consumer = consumer.observe();
		let mut state = self.0.lock().unwrap();
		let key = state.next;
		state.next += 1;
		state.holds.push((key, consumer));
		DatagramHold {
			held: self.clone(),
			key,
		}
	}

	/// A clone of the oldest hold reading the same track as `consumer`, if any. Several
	/// TRACKs of one track may be open, and the SUBSCRIBE could follow any of them, so it
	/// reads from the earliest answer: a replay only duplicates, a later one would lose.
	fn find(&self, consumer: &datagram::Consumer) -> Option<datagram::Consumer> {
		let state = self.0.lock().unwrap();
		let (_, held) = state.holds.iter().find(|(_, held)| held.is_clone(consumer))?;
		Some(held.clone())
	}
}

/// One answered TRACK's entry in [`HeldDatagrams`].
struct DatagramHold {
	held: HeldDatagrams,
	key: u64,
}

impl Drop for DatagramHold {
	fn drop(&mut self) {
		let mut state = self.held.0.lock().unwrap();
		let index = state.holds.iter().position(|(key, _)| *key == self.key);
		let consumer = index.map(|index| state.holds.remove(index));
		// Dropped outside the lock.
		drop(state);
		drop(consumer);
	}
}

/// Lite-05/06: a name's datagram track carried on the subscription of its stream track, as
/// one subscription carries both kinds there. A subscriber keeps the kind it asked for.
struct LegacyDatagrams {
	demand: bool,
	id: u64,
	terms: DatagramTerms,
	/// The stream track's timescale, which TRACK_INFO declared for the subscription and so
	/// stamps its datagrams too.
	timescale: Option<crate::Timescale>,
	phase: DatagramPhase,
}

enum DatagramPhase {
	/// The track's info is not known yet.
	Waiting(datagram::Consumer),
	Sending {
		consumer: datagram::Consumer,
		send: Box<DatagramSend>,
	},
	/// None will come, such as a name whose track ended or a key the wire cannot carry. The
	/// track is released, so its demand goes, while the end of the keys sent stays for the
	/// subscription's own.
	Ended { end: u64 },
}

impl LegacyDatagrams {
	/// The datagram track of the name `legacy` serves, for subscription `id` on `terms`
	/// of a stream track with `timescale`, or `None` when the version has no fallback or
	/// no datagram track is live. A relay holds one for each old-version stream track it
	/// subscribes to, so this asks no handler: a request would subscribe to the name again.
	/// The request's own ask joins only once answered, the track then being live.
	fn join(
		legacy: Option<Box<Legacy>>,
		id: u64,
		terms: DatagramTerms,
		timescale: Option<crate::Timescale>,
	) -> Option<Self> {
		let legacy = legacy?;
		let demand = legacy.broadcast.has_local_datagrams();
		let mut consumer = legacy.live()?;
		if demand {
			consumer.set_priority(terms.priority);
		}
		Some(Self {
			demand,
			id,
			terms,
			timescale,
			phase: DatagramPhase::Waiting(consumer),
		})
	}

	/// SUBSCRIBE_END's exclusive end given the stream track's own, and the span above the
	/// stream's end to drop first; see [`DatagramEnd::settle`].
	fn settle(&self, stream_end: u64) -> (u64, Option<Range<u64>>) {
		let sent = match &self.phase {
			DatagramPhase::Waiting(_) => 0,
			DatagramPhase::Sending { send, .. } => send.end,
			DatagramPhase::Ended { end } => *end,
		};
		DatagramEnd(sent).settle(stream_end)
	}

	/// Move the datagrams to the subscriber's new `terms`.
	fn steer(&mut self, terms: DatagramTerms) {
		self.terms = terms;
		match &mut self.phase {
			DatagramPhase::Waiting(consumer) if self.demand => consumer.set_priority(terms.priority),
			DatagramPhase::Sending { consumer, send } => {
				if self.demand {
					consumer.set_priority(terms.priority);
				}
				send.steer(terms);
			}
			_ => {}
		}
	}

	/// Send the next datagram: `true` once one went, `false` once none will come. The
	/// subscription goes on either way.
	fn poll_send(&mut self, shared: &Shared, waiter: &kio::Waiter) -> Poll<bool> {
		if let DatagramPhase::Waiting(consumer) = &mut self.phase {
			let info = ready!(consumer.poll_info(waiter));
			let DatagramPhase::Waiting(mut consumer) =
				std::mem::replace(&mut self.phase, DatagramPhase::Ended { end: 0 })
			else {
				return Poll::Ready(false);
			};
			let Ok(info) = info else {
				return Poll::Ready(false);
			};
			let info = info.with_timescale(self.timescale);
			let stats = consumer.delegate();
			self.phase = DatagramPhase::Sending {
				consumer,
				send: Box::new(DatagramSend::new(shared, self.id, info, self.terms, stats)),
			};
		}
		self.poll_next(waiter)
	}

	/// [`Self::poll_send`] once the sender is set.
	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<bool> {
		let DatagramPhase::Sending { consumer, send } = &mut self.phase else {
			return Poll::Ready(false);
		};
		let sent = match ready!(consumer.poll_recv_wire(waiter)) {
			Ok(Some((datagram, wire))) => send.send(datagram, wire).is_ok(),
			Ok(None) | Err(_) => false,
		};
		if !sent {
			let end = send.end;
			self.phase = DatagramPhase::Ended { end };
		}
		Poll::Ready(sent)
	}
}

/// What a subscriber asks of the datagrams it is sent, which an update may change.
#[derive(Clone, Copy)]
struct DatagramTerms {
	priority: i8,
	/// How long a datagram may queue here before it is dropped, or `None` for as long as it
	/// takes.
	max_delay: Option<Duration>,
}

impl DatagramTerms {
	/// The terms of a subscription whose groups may lag `max_delay` behind the newest. Zero asks
	/// for the latest group alone, which says nothing of a datagram: a group is never late until
	/// another follows it.
	fn new(priority: i8, max_delay: Option<Duration>) -> Self {
		Self {
			priority,
			max_delay: max_delay.filter(|max| !max.is_zero()),
		}
	}
}

/// Sends a datagram track's datagrams to one subscription, best-effort.
struct DatagramSend {
	session: Transport,
	id: u64,
	version: Version,
	/// How datagrams are stamped: every version with datagrams stamps them, a scale-less
	/// lite-07 track's with its producer's bare value.
	stamp: Stamp,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	publisher: i8,
	/// The subscription's send group, or `None` on a transport without groups.
	group: Option<GroupOf<Transport>>,
	/// See [`DatagramTerms::max_delay`].
	max_delay: Option<Duration>,
	/// How long the path itself takes, and when to measure it again, since a path may change.
	/// Not for every datagram: the transport snapshots all it measures.
	forward: Option<(Duration, crate::clock::Instant)>,
	/// Counts each datagram the transport takes, under the session's current tier.
	stats: crate::stats::Scope,
	/// Lite-05/06: one past the highest sequence the transport took, which SUBSCRIBE_END must
	/// cover.
	end: u64,
}

/// One past the highest sequence a lite-05/06 subscription carried a datagram under, so its end
/// can declare it.
///
/// A datagram's sequence is its timestamp key, in the groups' space and sparse beside a stream
/// track's groups. A released client counts it as a group and rejects an end at or below it, so
/// the end rises above every datagram sent. It drops everything above the stream's own end too:
/// the stream owes nothing there, and a subscriber waits out its tail grace for every key below
/// SUBSCRIBE_END it was neither sent nor told was dropped. A drop over a key a datagram already
/// took is a no-op for the subscriber.
struct DatagramEnd(u64);

impl DatagramEnd {
	/// SUBSCRIBE_END's exclusive end given the stream track's own, `floor`, and the span
	/// `floor..end` to drop. Keys below `floor` are the stream track's, which may still be in
	/// flight, so none is dropped there.
	fn settle(&self, floor: u64) -> (u64, Option<Range<u64>>) {
		let end = self.0.max(floor);
		(end, (end > floor).then_some(floor..end))
	}
}

impl DatagramSend {
	fn new(shared: &Shared, id: u64, info: datagram::Info, terms: DatagramTerms, stats: crate::stats::Scope) -> Self {
		let session = shared.session.clone();
		let group = session.send_group(crate::priority::group(terms.priority, info.priority));
		Self {
			session,
			id,
			version: shared.version,
			stamp: Stamp {
				timescale: shared.version.wire_timescale(info.timescale),
			},
			publisher: info.priority,
			group,
			max_delay: terms.max_delay,
			forward: None,
			stats,
			end: 0,
		}
	}

	/// Move the subscription to the subscriber's new `terms`, from its next datagram on.
	fn steer(&mut self, terms: DatagramTerms) {
		self.max_delay = terms.max_delay;
		if let Some(group) = &mut self.group {
			group.set_priority(crate::priority::group(terms.priority, self.publisher));
		}
	}

	/// When a datagram sent now is late at the subscriber: past its queueing allowance, on top
	/// of the time the path itself takes, which no datagram beats.
	fn deadline(&mut self) -> Option<crate::clock::Instant> {
		let max_delay = self.max_delay?;
		let now = kio::clock::now();
		let (forward, _) = match self.forward {
			Some(forward) if now < forward.1 => forward,
			_ => *self.forward.insert((
				self.session.metrics().min_rtt().unwrap_or_default() / 2,
				now.saturating_add(Duration::from_secs(1)),
			)),
		};
		now.checked_add(max_delay.checked_add(forward)?)
	}

	/// Send one datagram over a QUIC datagram, newest first within the subscription. It is
	/// dropped, as a datagram may be anywhere, if its body doesn't fit the transport's
	/// datagram size, the transport has no room for it now, or it queues there until late.
	///
	/// Fails on a key the version's varints cannot carry (2^62 and up before lite-07):
	/// every datagram its source produces later is at least as far, so the subscription can
	/// deliver no more. One the network reordered below it is lost, as any datagram may be.
	fn send(&mut self, datagram: crate::datagram::Datagram, wire: Option<u64>) -> Result<(), Error> {
		// The key before any rescaling, so datagrams a microsecond apart keep distinct
		// sequences on a version that carries one.
		let sequence = wire.unwrap_or(datagram.timestamp.value());
		let Ok(timestamp) = self.stamp.wire(datagram.timestamp) else {
			return Ok(());
		};
		let size = datagram.payload.len();
		let body = lite::Datagram {
			subscribe: self.id,
			sequence: Some(sequence),
			timestamp,
			payload: datagram.payload,
		};
		let body = body.encode_bytes(self.version)?;
		let max = self.session.max_datagram_size().min(lite::Datagram::MAX_SIZE);
		if body.len() > max {
			tracing::debug!(sequence, size = body.len(), max, "dropping oversized datagram");
			return Ok(());
		}
		let deadline = self.deadline();
		let options = SendOptions {
			group: self.group.as_ref(),
			priority: crate::priority::in_group(sequence, 0, Order::Descending),
		};
		let sent = match deadline {
			Some(deadline) => self.session.send_datagram_by(body, options, deadline),
			None => self.session.send_datagram(body, options),
		};
		if sent.is_ok() {
			self.stats.meter().datagram(size as u64);
			if !self.version.has_datagram_tracks() {
				self.end = self.end.max(sequence.saturating_add(1));
			}
		}
		Ok(())
	}
}

/// Answers a Datagrams stream (lite-07): DATAGRAMS_INFO, then the datagram track's
/// datagrams from now until it ends.
struct DatagramServe {
	consumer: datagram::Consumer,
	id: u64,
	/// Without a max delay, which a DATAGRAMS request has no field for.
	terms: DatagramTerms,
	/// Set once DATAGRAMS_INFO is buffered.
	send: Option<DatagramSend>,
}

impl Request for DatagramServe {
	const KIND: &'static str = "datagrams";
	const GRACEFUL: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Datagrams<'static>;

	fn subscribe_id(msg: &Self::Message) -> Option<u64> {
		Some(msg.id)
	}

	type Update = lite::DatagramsUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Datagrams::decode(r, version).map(lite::Datagrams::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(
		_: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let mut consumer = broadcast.datagrams(track)?;
		consumer.set_priority(msg.priority);
		Ok(Self {
			consumer,
			id: msg.id,
			terms: DatagramTerms::new(msg.priority, None),
			send: None,
		})
	}

	fn via(&self) -> Option<(Via, WritePath)> {
		Some((self.consumer.via(), |writer, path| {
			writer.buffer(&lite::DatagramsResponse::Path(path))
		}))
	}

	fn update(&mut self, update: lite::DatagramsUpdate) {
		self.terms = DatagramTerms::new(update.priority, None);
		self.consumer.set_priority(update.priority);
		if let Some(send) = &mut self.send {
			send.steer(self.terms);
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		if self.send.is_none() {
			let info = ready!(self.consumer.poll_info(waiter))?;
			// Ahead of the datagrams, which a subscriber drops until it lands.
			writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
			writer.buffer(&lite::DatagramsResponse::Info(info.into()))?;
			let stats = self.consumer.delegate();
			self.send = Some(DatagramSend::new(shared, self.id, info, self.terms, stats));
		}
		ready!(writer.poll_flush(waiter))?;
		let send = self.send.as_mut().expect("set above");
		match ready!(self.consumer.poll_recv_wire(waiter))? {
			Some((datagram, wire)) => {
				send.send(datagram, wire)?;
				Poll::Ready(Ok(ControlFlow::Continue(())))
			}
			None => Poll::Ready(Ok(ControlFlow::Break(()))),
		}
	}
}

impl SubscribeServe {
	/// Open the model subscription for `msg`'s `bounds`.
	///
	/// One subscriber for the whole subscription, so a track opens exactly one (no duplicate
	/// demand).
	fn subscribe(
		msg: lite::Subscribe<'static>,
		bounds: Bounds,
		track: &track::Consumer,
		latest: Option<u64>,
		update: Option<LiveUpdate>,
		legacy: Option<Box<Legacy>>,
	) -> Self {
		let subscribing = track.subscribe(bounds.groups()).into_inner();
		Self::Confirm {
			msg: Box::new(msg),
			bounds,
			subscribing,
			latest,
			update,
			legacy,
			peer_fin: false,
		}
	}

	/// Serve `msg` from the name's datagram track, on the terms of its latest `update`.
	fn datagrams(mut consumer: datagram::Consumer, msg: &lite::Subscribe<'static>, update: Option<LiveUpdate>) -> Self {
		let terms = match update {
			Some(update) => DatagramTerms::new(update.priority, update.max_delay),
			None => DatagramTerms::new(msg.priority, msg.max_delay),
		};
		consumer.set_priority(terms.priority);
		Self::Datagrams {
			consumer,
			id: msg.id,
			terms,
			send: None,
		}
	}
}

/// Answers a lite-05/06 FETCH stream: one group, or a slice of its frames, streamed in
/// order and closed with a bare FIN.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
)]
enum FetchServe {
	/// Waiting for the fetched group, from the cache or upstream.
	Fetch {
		msg: lite::Fetch<'static>,
		fetching: track::Fetching,
	},
	/// Streaming the group's frames in order, their times counted from 0.
	Serve {
		group: group::Consumer,
		/// Where the reply ranks against the session's group streams, held until it ends.
		rank: FetchRank,
		stamp: Option<Stamp>,
		clock: lite::Clock,
		frame: Option<frame::Consumer>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<Objects>,
		batch_pos: usize,
	},
}

impl Request for FetchServe {
	const KIND: &'static str = "fetch";
	// The response carries no header, so a run cut short would read as whole. Released
	// clients keep their side open until the reply ends, so a FIN reads as leaving.
	const GRACEFUL: bool = false;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Fetch<'static>;
	type Update = NoUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Fetch::decode(r, version).map(lite::Fetch::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(_: &Self::Message) -> Option<&crate::Identity> {
		None
	}

	fn node(_: &Self::Message) -> Option<crate::route::NodeName> {
		None
	}

	fn start(
		_: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let fetching = broadcast
			.track(track)?
			.fetch_range(
				msg.group,
				track::FetchOptions {
					options: group::Fetch {
						priority: msg.priority,
						frame_start: msg.start_frame,
					},
					end: msg.end_frame.and_then(|end| end.checked_add(1)),
				},
			)
			.into_inner();
		Ok(Self::Fetch { msg, fetching })
	}

	fn update(&mut self, update: NoUpdate) {
		match update {}
	}

	fn stale(self) -> Option<group::Consumer> {
		match self {
			Self::Fetch { .. } => None,
			Self::Serve { group, .. } => Some(group),
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		loop {
			match self {
				Self::Fetch { msg, fetching } => {
					// A cache hit or a fill from upstream may hand back a cursor at frame 0, so
					// position it before checking it starts where the request does.
					let group = ready!(kio::Task::poll(fetching, waiter))?.with_range(msg.start_frame..);
					// The response carries no header, so a run starting elsewhere would read as
					// the one requested: serve only a range this cursor covers exactly.
					if group.index() != msg.start_frame {
						return Poll::Ready(Err(Error::Lagged));
					}
					// The end caps only what this reply serves; the cached group stays whole for
					// anyone else.
					let mut group = group.with_end(msg.end_frame.and_then(|end| end.checked_add(1)));
					writer.bill(group.delegate());
					let rank = FetchRank::new(shared, writer, msg);
					// Matches the timescale TRACK_INFO declared for the track.
					let stamp = Stamp::new(shared.version, group.timescale());
					let clock = lite::Clock::new(shared.version, group.start, msg.start_frame);
					*self = Self::Serve {
						group,
						rank,
						stamp,
						clock,
						frame: None,
						chunk: None,
						batch: Box::default(),
						batch_pos: 0,
					};
				}
				Self::Serve {
					group,
					rank,
					stamp,
					clock,
					frame,
					chunk,
					batch,
					batch_pos,
				} => loop {
					rank.poll(writer, waiter);
					// Parked on the transport, the group's budget still applies, as it does to a
					// subscription's Group Stream: flow control must not pin a stale reply.
					let Poll::Ready(flushed) = writer.poll_flush(waiter) else {
						return poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					};
					flushed?;
					if let Some(pending) = chunk {
						let Poll::Ready(written) = writer.poll_write(waiter, pending) else {
							return poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
						};
						written?;
						if !bytes::Buf::has_remaining(pending) {
							*chunk = None;
						}
					} else if let Some(pending) = frame {
						match ready!(pending.poll_read_chunk(waiter))? {
							Some(next) => *chunk = Some(next.into()),
							None => *frame = None,
						}
					} else if *batch_pos < batch.len() {
						let batched = &mut batch[*batch_pos];
						if let Some(fields) = &batched.fields {
							crate::ietf::flate::egress_object(&fields.properties, group.ietf(), false)?;
						}
						buffer_frame_info(
							writer,
							shared.version,
							batched.frame.timestamp,
							Body::new(false, batched.frame.payload.len() as u64, batched.inflated),
							*stamp,
							clock,
						)?;
						let payload = std::mem::take(&mut batched.frame.payload);
						if !payload.is_empty() {
							*chunk = Some(payload);
						}
						*batch_pos += 1;
						group.keep_alive();
					} else {
						match group.poll_read_objects(waiter, batch) {
							Poll::Ready(Ok(count)) if count > 0 => {
								*batch_pos = 0;
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							// The group, or the slice the request names, ended: the FIN follows.
							Poll::Ready(Ok(_)) => return Poll::Ready(Ok(ControlFlow::Break(()))),
							Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
							Poll::Pending if !group.saw_partial() => return Poll::Pending,
							Poll::Pending => {}
						}
						// A frame still arriving streams in chunks rather than waiting whole.
						match ready!(group.poll_next_frame(waiter))? {
							Some(next) => {
								if let Some(fields) = &next.fields {
									crate::ietf::flate::egress_object(&fields.properties, group.ietf(), false)?;
								}
								buffer_frame_info(
									writer,
									shared.version,
									next.timestamp,
									Body::new(false, next.size, next.inflated),
									*stamp,
									clock,
								)?;
								*frame = Some(next);
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							None => return Poll::Ready(Ok(ControlFlow::Break(()))),
						}
					}
				},
			}
		}
	}
}

/// Where a FETCH reply ranks: the accepted stream starts at control priority, which would
/// let a history fetch starve live media, so it moves beside the session's group streams.
enum FetchRank {
	/// In a send group at the request's priority, as a subscription's groups are.
	Group { _group: GroupOf<Transport> },
	/// In the session-wide queue, on a transport without send groups.
	Queue(PriorityHandle),
}

impl FetchRank {
	fn new(
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		msg: &lite::Fetch<'static>,
	) -> Self {
		// A FETCH carries no publisher priority or subscription; it ranks as subscription 0's
		// group would, which only matters against a tie.
		match shared.session.send_group(crate::priority::group(msg.priority, 0)) {
			Some(group) => {
				writer.set_group(&group);
				writer.set_priority(crate::priority::in_group(msg.group, msg.start_frame, Order::Descending));
				Self::Group { _group: group }
			}
			None => {
				let mut handle = shared
					.priority
					.insert(Priority::new(msg.priority, 0, msg.group).with_start(msg.start_frame));
				writer.set_priority(handle.send_order().into());
				Self::Queue(handle)
			}
		}
	}

	/// Follow the queue as other streams join or leave it.
	fn poll(&mut self, writer: &mut Writer<crate::transport::boxed::SendStream, Version>, waiter: &kio::Waiter) {
		if let Self::Queue(handle) = self {
			while let Poll::Ready(rank) = handle.poll_next(waiter) {
				writer.set_priority(PriorityHandle::send_order_of(rank).into());
			}
		}
	}
}

/// A batch of frames read for egress, each with what the wire needs beside it.
type Objects = arrayvec::ArrayVec<frame::Object, 8>;

/// A timed track on a default broadcast, the shape most tests here serve.
#[cfg(test)]
fn track_producer(name: impl Into<Arc<str>>) -> track::Producer {
	track::Producer::new(Arc::new(crate::broadcast::Info::default()), name, track::Info::timed())
}

#[cfg(test)]
mod test;

/// The announce loop: forwarding route announcements, metadata restarts, and
/// retractions onto the wire.
#[cfg(test)]
mod announce_test;

/// Buffer the per-frame timing prefix when the track advertises a timescale: a timestamp
/// delta, which lite-07's frame 0 omits. With `None` the field is omitted entirely, saving
/// the bytes on tracks where timing isn't meaningful (catalogs, control channels, IETF
/// transport).
///
/// `clock` carries the running baseline: the group's start on lite-07, else 0. The
/// model layer (`group::Producer::create_frame`) already converted a timed frame into
/// the track timescale, so its raw value goes straight onto the wire. Mirrors the
/// decode in the subscriber's `run_group`.
fn buffer_frame_info<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	version: Version,
	timestamp: crate::Timestamp,
	body: Body,
	stamp: Option<Stamp>,
	clock: &mut lite::Clock,
) -> Result<(), Error> {
	let (size, inflated, payload) = match body {
		Body::Payload { size, inflated } => (size, inflated, true),
		Body::Meta { size } => (size, None, false),
	};
	// Lite-07 leads with the size plus one, leaving 0 for GROUP_END.
	let length_first = version.has_length_first();
	if length_first {
		let length = size
			.checked_add(1)
			.ok_or(Error::BoundsExceeded(crate::coding::BoundsExceeded))?;
		writer.buffer_varint(length)?;
	}
	if let Some(stamp) = stamp
		&& let Some(delta) = clock.encode_delta(stamp.wire(timestamp)?)?
	{
		writer.buffer_varint(delta)?;
	}
	// Only a compressed group read in its stored form has one, and only on lite-07.
	if let Some(inflated) = inflated {
		writer.buffer_varint(inflated)?;
	}
	if !length_first {
		writer.buffer_varint(size)?;
	}
	// A metadata header delivers no frame: only a payload counts toward the delivered frames.
	if payload {
		writer.frame(size, Some(timestamp));
	}
	Ok(())
}

/// What follows a FRAME's header on a Group Stream.
#[derive(Clone, Copy, Debug)]
enum Body {
	/// The payload of `size` bytes, after its `Inflated Size` when the group goes out
	/// compressed (lite-07).
	Payload { size: u64, inflated: Option<u64> },
	/// Nothing: a metadata subscription's FRAME is its header alone, its `Payload Length`
	/// naming the frame's plain size, so a compressed frame is never inflated to send it.
	Meta { size: u64 },
}

impl Body {
	/// What follows the header of a frame of `size` stored bytes, `inflated` once plain.
	fn new(meta: bool, size: u64, inflated: Option<u64>) -> Self {
		match meta {
			true => Self::Meta {
				size: inflated.unwrap_or(size),
			},
			false => Self::Payload { size, inflated },
		}
	}
}

/// How a lite hop stamps a track's frames and a datagram track's datagrams.
#[derive(Clone, Copy, Debug)]
struct Stamp {
	/// The wire timescale TRACK_INFO declared (see [`Version::wire_timescale`]), or `None` on
	/// a scale-less lite-07 track, whose timestamps go out as bare numbers.
	timescale: Option<crate::Timescale>,
}

impl Stamp {
	/// How `version` stamps a track's frames with `timescale`, or `None` when they carry no
	/// timestamps: before lite-05, and on a scale-less lite-07 track, whose frames each take
	/// their group's start. Lite-05/06 declare milliseconds for a scale-less track.
	fn new(version: Version, timescale: Option<crate::Timescale>) -> Option<Self> {
		match version.has_track_stream() {
			true => version.wire_timescale(timescale).map(|timescale| Self {
				timescale: Some(timescale),
			}),
			false => None,
		}
	}

	/// A frame or datagram's `timestamp` as its raw wire value. A scale-less track's carries no
	/// time: on lite-05/06, which declare it milliseconds, it goes out as 0, since a wide key
	/// would overflow a zigzag delta and receivers drop it; a lite-07 datagram's goes out bare.
	fn wire(self, timestamp: crate::Timestamp) -> Result<u64, Error> {
		if timestamp.scale().is_none() {
			return Ok(match self.timescale {
				Some(_) => 0,
				None => timestamp.value(),
			});
		}
		// A timed timestamp on a track declared scale-less: the model never writes one.
		let timescale = self.timescale.ok_or(Error::Stream(StreamError::TimestampMismatch))?;
		timestamp
			.convert(timescale)
			.map(|time| time.value())
			.map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))
	}
}

/// What [`recv_next`] pulled from the one subscriber: the next group to serve, the track
/// declaring its exclusive final key, or the track finishing (the live edge having
/// reached that boundary).
enum Recv {
	Group(group::Consumer),
	Boundary(lite::SubscribeEnd),
	Finished,
}

/// The group boundary SUBSCRIBE_END carries. Lite cannot name a frame, so a mid-group end
/// rounds up past its group, whose own stream FIN says where it stops.
fn final_key(end: track::Position) -> u64 {
	end.final_key().unwrap_or(u64::MAX)
}

/// Poll a single [`track::Subscriber`] for the next group (cap-aware, as an arrival read).
///
/// Groups are served as an arrival read (`poll_recv_group`) serves them, not by a key cursor:
/// of the groups held unread, the first in the subscription's Group Order, and never past a
/// lower one that lands late. On a relay, a burst can be ingested micro-reordered by the
/// upstream leg, and a key cursor would then permanently skip the older group even though it
/// is cached and in demand. Staleness is governed by max age and the subscriber's max delay,
/// not arrival raciness.
///
/// The cursor hands out groups as `admit` says, leaving the rest in the cache; unless it
/// admits all, it then never reports [`Recv::Finished`].
///
/// When `emit_boundary` is set, a declared-but-not-yet-reached final key surfaces as
/// [`Recv::Boundary`] in an idle moment (after groups), so the caller can send
/// SUBSCRIBE_END as soon as the ending is known rather than waiting for the live edge to reach
/// it. The caller clears `emit_boundary` after the first boundary so it fires once.
fn poll_recv_next(
	track: &mut track::Subscriber,
	admit: Admit,
	emit_boundary: bool,
	waiter: &kio::Waiter,
) -> Poll<Result<Recv, Error>> {
	{
		let mut groups_finished = false;
		let next = match admit {
			Admit::All => track.poll_recv_group(waiter),
			Admit::Best => track.poll_recv_group_above(None, waiter),
			Admit::Above(waiting) => track.poll_recv_group_above(Some(waiting), waiter),
			Admit::None => Poll::Pending,
		};
		match next {
			Poll::Ready(Ok(Some(group))) => return Poll::Ready(Ok(Recv::Group(group))),
			Poll::Ready(Ok(None)) => groups_finished = true,
			Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			Poll::Pending => {}
		}
		// No live data ready: report the boundary (if declared) before signalling Finished, so a
		// future boundary reaches the subscriber while the trailing groups are still in flight.
		if emit_boundary && let Poll::Ready(res) = track.poll_finished(waiter) {
			return Poll::Ready(res.map(|end| Recv::Boundary(lite::SubscribeEnd { group: final_key(end) })));
		}
		if groups_finished {
			return Poll::Ready(Ok(Recv::Finished));
		}
		Poll::Pending
	}
}

/// The async form of [`poll_recv_next`], for callers with nothing else to poll.
#[cfg(test)]
async fn recv_next(track: &mut track::Subscriber, emit_boundary: bool) -> Result<Recv, Error> {
	kio::wait(|waiter| poll_recv_next(track, Admit::All, emit_boundary, waiter)).await
}

/// Bound `group` to what this subscription asked for, or `None` when it cannot be served
/// at all. Its read stops at the frame a range ends partway through it when `capped`, as
/// lite-06 does; a lite-07 stream stops there itself, its read left free to see the group end.
///
/// Frame bounds qualify the start and end group only; everything in between is served
/// whole. A copy missing frames asked for reads them from upstream, as a cache only makes
/// things faster. `None` means nothing upstream can supply them and the subscriber never
/// asked for a partial group, so it must be skipped: a group is the unit of decodability,
/// and only the subscriber knows whether a partial one is any use to it.
fn position_group(group: group::Consumer, frames: &Frames, capped: bool) -> Option<group::Consumer> {
	if !servable(&group, frames) {
		return None;
	}
	let expected = frames.start(group.start);
	let end = frames.end(group.start).filter(|_| capped);
	Some(group.with_end(end).fetching_from(expected))
}

/// Whether [`position_group`] can serve `group` at all.
fn servable(group: &group::Consumer, frames: &Frames) -> bool {
	group.fetches_from(frames.start(group.start))
}

/// The frame bounds of a subscription, which the model leaves to the publisher: it reads
/// whole groups.
///
/// A frame bound qualifies the group its range starts or ends at, so everything in between
/// is served whole.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Frames {
	/// Each group a range starts partway through, and the first frame it serves of it.
	first: Vec<(u64, u64)>,
	/// Each group a range ends partway through, and the frame it stops before, by group.
	stops: Vec<(u64, u64)>,
}

impl Frames {
	/// The first frame to serve of `group`: 0 unless the range starts partway through it.
	fn start(&self, group: u64) -> u64 {
		(self.first.iter())
			.find(|(at, _)| *at == group)
			.map_or(0, |(_, first)| *first)
	}

	/// The frame to stop `group` before, or `None` for all of it.
	fn end(&self, group: u64) -> Option<u64> {
		end_of(&self.stops, group)
	}
}

/// A subscription's requested ranges, in the model's whole groups, with the frame bounds
/// the model leaves to [`position_group`].
#[derive(Debug)]
struct Bounds {
	ranges: Vec<crate::track::Range>,
	frames: Frames,
	/// Lite-07: each range starting partway through a group, by its index in `ranges`, with
	/// that group and the first frame of it. [`Frames::first`] keeps those no other range
	/// covers.
	positions: std::collections::BTreeMap<u64, (u64, u64)>,
	/// Lite-07: the group each live join already placed starts at, by its index in `ranges`
	/// (see [`lite::Anchor::Joined`]).
	placed: std::collections::BTreeMap<u64, u64>,
	/// The max age of each live join that starts at the latest group yet keeps the later ones
	/// too, by its index in `ranges`, which holds it as [`Start::LATEST`] until it is placed; see
	/// [`TrackRun::keep_joined`].
	///
	/// [`Start::LATEST`]: crate::track::Start::LATEST
	joining: std::collections::BTreeMap<u64, Option<Duration>>,
	/// Each range ending partway through a group, by its index in `ranges`, with that group
	/// and the frame it stops before. [`Frames::stops`] keeps those no other range covers.
	stops: std::collections::BTreeMap<u64, (u64, u64)>,
	/// The ranges with no end, by their index in `ranges`. One there may still be empty, which
	/// follows the live edge all the same but which the model holds as [`Range::EMPTY`].
	///
	/// [`Range::EMPTY`]: crate::track::Range::EMPTY
	open: BTreeSet<u64>,
}

/// The reserved group key: no group ever has it, so a range placed there covers none. The model
/// holds only keys a group can have.
const RESERVED: u64 = u64::MAX;

impl Bounds {
	/// Read `ranges` as they arrived. Group IDs are group starts, so an absolute anchor and a
	/// time anchor both name a start. Lite-07 carries times, both ends inclusive, and a start
	/// partway through a group as an absolute one.
	///
	/// A `legacy` wire (one without ranges) carries only absolute anchors, and its range with
	/// no start takes the one [`Self::legacy`] gives.
	///
	/// A range placed at the [`RESERVED`] key is empty, and one stopping partway through it stops
	/// before it.
	fn new(ranges: &[lite::Range], legacy: Option<lite::Anchor>) -> Self {
		use crate::track::{Range, Start};

		let mut bounds = Self {
			ranges: Vec::with_capacity(ranges.len()),
			frames: Frames::default(),
			positions: Default::default(),
			placed: Default::default(),
			joining: Default::default(),
			stops: Default::default(),
			open: Default::default(),
		};
		for range in ranges {
			if range.end.is_none() {
				bounds.open.insert(bounds.ranges.len() as u64);
			}
			// Empty partway through a group, which whole groups can't say: keep its place,
			// covering no group and narrowing no frame of one.
			if let (
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }),
				Some(lite::Anchor::Absolute(end)),
			) = (range.start, range.end)
				&& end <= start
			{
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			// Before lite-07, one max age bounds the whole subscription, a named start included:
			// that start is a live join placed there, as lite-07 says with a Joined anchor.
			let legacy_max = match legacy {
				Some(lite::Anchor::Live { max: Some(max), .. }) => Some(max),
				_ => None,
			};
			let mut joining = None;
			let start = match range.start.or(legacy) {
				None => Start::Oldest,
				Some(lite::Anchor::Absolute(_)) if legacy_max.is_some() => Start::live(legacy_max),
				Some(lite::Anchor::Absolute(position)) => Start::Time(position.group),
				Some(lite::Anchor::Time(time)) => Start::Time(time),
				// Lite01/02, and TEMPORARY MIGRATION: a deployed 0.22.0..0.22.4 lite-07 peer, whose
				// `Min Age` of 0 asks no group from before it joined. On the next bump after 0.23,
				// delete the lite-07 case, with `lite::Anchor::Live::latest`.
				Some(lite::Anchor::Live { latest: true, max }) if max != Some(Duration::ZERO) => {
					joining = Some(max);
					Start::LATEST
				}
				// One placed already starts where it was, and expires under its max age.
				Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => Start::live(max),
			};
			let position = match range.start {
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }) if start.frame != 0 => {
					Some((start.group, start.frame))
				}
				_ => None,
			};
			// A position matches the exact group, never falling back to an earlier group whose span
			// contains it, so place it directly: a legacy start names the first group at or after
			// it alike.
			let joined = match range.start {
				Some(lite::Anchor::Joined { at, .. } | lite::Anchor::Absolute(at)) => Some(at.group),
				_ => None,
			};
			if joined == Some(RESERVED) || start == Start::Time(RESERVED) {
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			let mut stop = None;
			let end = match range.end {
				None => None,
				Some(lite::Anchor::Absolute(end)) => match end.frame {
					_ if end.group == RESERVED => Some(RESERVED - 1),
					0 => match end.group.checked_sub(1) {
						Some(group) => Some(group),
						// An exclusive end at group 0 holds nothing, whatever the start.
						None => {
							bounds.ranges.push(Range::EMPTY);
							continue;
						}
					},
					// A mid-group end includes its group, up to the frame before it.
					frame => {
						stop = Some((end.group, frame));
						Some(end.group)
					}
				},
				Some(lite::Anchor::Time(end)) => Some(end),
				// Only a start may join live, which decoding enforces.
				Some(lite::Anchor::Live { .. } | lite::Anchor::Joined { .. }) => {
					bounds.ranges.push(Range::EMPTY);
					continue;
				}
			};
			let range = Range {
				start,
				end,
				priority: range.priority,
				order: range.order,
			};
			if range.is_empty() || matches!((joined, end), (Some(group), Some(end)) if end < group) {
				bounds.ranges.push(Range::EMPTY);
				continue;
			}
			// One ending before the group it starts partway through covers nothing, so it starts
			// no group partway, and an empty one stops none.
			if let Some((group, frame)) = position {
				bounds.positions.insert(bounds.ranges.len() as u64, (group, frame));
			}
			if let Some(group) = joined {
				bounds.placed.insert(bounds.ranges.len() as u64, group);
			}
			if let Some(max) = joining {
				bounds.joining.insert(bounds.ranges.len() as u64, max);
			}
			if let Some(stop) = stop {
				bounds.stops.insert(bounds.ranges.len() as u64, stop);
			}
			bounds.ranges.push(range);
		}
		bounds.frames.first = first_frames(bounds.positions.values(), &bounds.ranges);
		bounds.frames.stops = stops(bounds.stops.values(), &bounds.ranges);
		bounds
	}

	/// The start a range with none takes on a `version` before lite-07, where one
	/// `Subscriber Max Age` bounds the whole subscription, `None` for the oldest group, as on
	/// lite-07, which carries one on each live start instead.
	///
	/// Lite01/02 carry no max age, so theirs joins at the latest group, and its groups expire
	/// only at the publisher's max age: a range from the oldest group would have a relay's route
	/// replay everything it retains. Later wires take every group still within their max age, or
	/// every group with none. Lite-06 resolves it there. On lite03-05 an absent start is the
	/// latest group, which [`TrackRun::start`] places as the floor once the source's feed says
	/// where it starts, so a group arriving ahead of an older one doesn't drop it, as a live
	/// join placed at the first arrival would. A named start with a max age is a live join
	/// placed there; without one, a history floor bounded by the publisher's max age.
	fn legacy(version: Version, max_delay: Option<Duration>) -> Option<lite::Anchor> {
		match version {
			Version::Lite01 | Version::Lite02 => Some(lite::Anchor::Live {
				latest: true,
				max: None,
			}),
			_ if version.has_ranges() => None,
			_ => max_delay.map(|max| lite::Anchor::live(Some(max))),
		}
	}

	/// Whether a subscription to these ranges over `version` is answered once they are
	/// covered, even with no group to resolve its start: lite-07 with every range bounded.
	fn ends(&self, version: Version) -> bool {
		version.has_ranges() && self.open.is_empty()
	}

	/// The model's preferences for these ranges. A read of history the track reached adds no
	/// demand: the publisher's own fetches answer it. An empty range with no end asks for the live
	/// edge its answer names.
	fn groups(&self) -> crate::track::Subscription {
		crate::track::Subscription {
			placed: self.placed.clone(),
			history: true,
			feed: self.hollow(),
			..crate::track::Subscription::default().with_ranges(self.ranges.iter().copied())
		}
	}

	/// Whether some range follows the live edge while covering no group.
	fn hollow(&self) -> bool {
		(0..)
			.zip(&self.ranges)
			.any(|(index, range)| range.is_empty() && self.open.contains(&index))
	}

	/// These ranges by the Range IDs `ids` give them, in order.
	fn requested(&self, ids: impl IntoIterator<Item = u64>) -> Requested {
		let mut requested = Requested::default();
		for ((index, range), id) in (0..).zip(&self.ranges).zip(ids) {
			let open = self.open.contains(&index);
			requested.insert(id, *range, self.placed.get(&index).copied(), open);
		}
		requested
	}
}

/// The frame starts of `positions` that apply among `ranges`: a group delivers once across
/// the ranges, so a frame start applies only to a group no other range may cover, since
/// another range's would ask for it from frame 0. A peer may send thousands of ranges, so this
/// sorts the ranges' times once rather than scanning them per position, and costs nothing
/// while no range starts partway through a group.
fn first_frames<'a>(
	positions: impl IntoIterator<Item = &'a (u64, u64)>,
	ranges: impl IntoIterator<Item = &'a crate::track::Range>,
) -> Vec<(u64, u64)> {
	let mut positions: Vec<_> = positions.into_iter().copied().collect();
	if positions.is_empty() {
		return positions;
	}
	// A range may cover a group unless it starts past it or ends before it, by time. One that
	// starts past where it ends covers none, so with it left out, no range does both and the
	// ranges covering a group are the rest less those two counts.
	let (mut count, mut starts, mut ends) = (0, Vec::new(), Vec::new());
	for range in ranges {
		if range.is_empty() {
			continue;
		}
		count += 1;
		starts.extend(range.time());
		ends.extend(range.end);
	}
	starts.sort_unstable();
	ends.sort_unstable();
	positions.retain(|(group, _)| {
		let past = starts.len() - starts.partition_point(|start| start <= group);
		let before = ends.partition_point(|end| end < group);
		count - past - before <= 1
	});
	positions
}

/// The frame `group` stops before among `stops`, sorted by group, or `None` for all of it.
fn end_of(stops: &[(u64, u64)], group: u64) -> Option<u64> {
	let index = stops.binary_search_by_key(&group, |(at, _)| *at).ok()?;
	Some(stops[index].1)
}

/// The frame ends of `stops` that apply among `ranges`, sorted by group: as for
/// [`first_frames`], only a group no other range may cover stops partway through.
fn stops<'a>(
	stops: impl IntoIterator<Item = &'a (u64, u64)>,
	ranges: impl IntoIterator<Item = &'a crate::track::Range>,
) -> Vec<(u64, u64)> {
	let mut stops = first_frames(stops, ranges);
	stops.sort_unstable();
	stops
}

/// A subscription's requested ranges in the model's whole groups, by Range ID, with the
/// bounds the read cursor takes from them counted, so an edit moves them in what it costs.
#[derive(Debug, Default)]
struct Requested {
	ranges: std::collections::BTreeMap<u64, crate::track::Range>,
	/// The group each live join already placed starts at, by Range ID.
	placed: std::collections::BTreeMap<u64, u64>,
	/// The time starts of the non-empty ranges, and how many of them start otherwise.
	starts: std::collections::BTreeMap<u64, usize>,
	unnamed: usize,
	/// The time ends of the non-empty ranges, and how many of them end otherwise.
	ends: std::collections::BTreeMap<u64, usize>,
	unbounded: usize,
	/// The Range IDs of the ranges with no end; see [`Bounds::open`].
	open: BTreeSet<u64>,
	/// Those of them covering no group; see [`Bounds::hollow`].
	hollow: BTreeSet<u64>,
}

impl Requested {
	#[cfg(test)]
	fn new(ranges: impl IntoIterator<Item = (u64, crate::track::Range)>) -> Self {
		let mut requested = Self::default();
		for (id, range) in ranges {
			requested.insert(id, range, None, range.end.is_none());
		}
		requested
	}

	/// Hold `range` under Range ID `id`, a live join `placed` at that group, asked with no end
	/// when `open`.
	fn insert(&mut self, id: u64, range: crate::track::Range, placed: Option<u64>, open: bool) {
		self.remove(id);
		if open {
			self.open.insert(id);
			if range.is_empty() {
				self.hollow.insert(id);
			}
		}
		if let Some(group) = placed {
			self.placed.insert(id, group);
		}
		self.count(&range, placed, 1);
		self.ranges.insert(id, range);
	}

	fn remove(&mut self, id: u64) {
		if let Some(range) = self.ranges.remove(&id) {
			let placed = self.placed.remove(&id);
			self.open.remove(&id);
			self.hollow.remove(&id);
			self.count(&range, placed, -1);
		}
	}

	fn count(&mut self, range: &crate::track::Range, placed: Option<u64>, delta: isize) {
		let tally = |counts: &mut std::collections::BTreeMap<u64, usize>, key: u64| {
			let count = counts.entry(key).or_default();
			*count = count.checked_add_signed(delta).expect("a counted range");
			if *count == 0 {
				counts.remove(&key);
			}
		};
		let shift = |count: &mut usize| *count = count.checked_add_signed(delta).expect("a counted range");
		if range.is_empty() {
			return;
		}
		match placed.or(range.time()) {
			Some(start) => tally(&mut self.starts, start),
			None => shift(&mut self.unnamed),
		}
		match range.end {
			Some(last) => tally(&mut self.ends, last),
			None => shift(&mut self.unbounded),
		}
	}

	/// The lowest group the ranges name, `None` unless each names its start; see
	/// [`crate::track::Subscription::start`].
	fn start(&self) -> Option<u64> {
		match self.unnamed {
			0 => self.starts.first_key_value().map(|(start, _)| *start),
			_ => None,
		}
	}

	/// The exclusive end past every range, `None` when one is open or counts back; see
	/// [`crate::track::Subscription::end`].
	fn end(&self) -> Option<u64> {
		match self.unbounded {
			0 => self
				.ends
				.last_key_value()
				.map_or(Some(0), |(last, _)| last.checked_add(1)),
			_ => None,
		}
	}

	/// Whether every range has an end; see [`Bounds::ends`].
	fn bounded(&self) -> bool {
		self.open.is_empty()
	}

	/// One past the highest Range ID held.
	#[cfg(test)]
	fn next(&self) -> u64 {
		self.ranges.last_key_value().map_or(0, |(id, _)| id + 1)
	}
}

/// The part of each group's rank a SUBSCRIBE_UPDATE can move.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Steer {
	/// The subscription's as a whole: what a group no live range wants goes out at, and the
	/// order the cursor hands groups out in.
	priority: i8,
	order: Order,
	/// Lite-07: whether the live ranges rank groups at more than one policy, so the next group
	/// in the subscription's order may not be its best.
	mixed: bool,
	/// Lite-07: the narrowest budget among the live ranges.
	narrowest: Option<Duration>,
}

/// A stream owns its membership, so reopening a group always starts from the current window.
/// Only the widest budget at each policy can win, and only if it outlasts all better ones.
#[derive(Default)]
struct Membership {
	ranges: BTreeMap<u64, Steering>,
	policies: BTreeMap<lite::Policy, BTreeMap<Duration, usize>>,
	frontier: Arc<[Steering]>,
}

impl Membership {
	fn set(&mut self, id: u64, next: Option<Steering>) {
		if let Some(old) = self.ranges.remove(&id) {
			let budgets = self.policies.get_mut(&old.policy).expect("counted policy");
			let count = budgets.get_mut(&old.budget).expect("counted budget");
			*count -= 1;
			if *count == 0 {
				budgets.remove(&old.budget);
			}
			if budgets.is_empty() {
				self.policies.remove(&old.policy);
			}
		}
		if let Some(steering) = next {
			self.ranges.insert(id, steering);
			*self
				.policies
				.entry(steering.policy)
				.or_default()
				.entry(steering.budget)
				.or_default() += 1;
		}
	}

	fn publish(&mut self) {
		let mut best = Vec::<Steering>::new();
		for (&policy, budgets) in self.policies.iter().rev() {
			let (&budget, _) = budgets.last_key_value().expect("counted policy");
			if best.last().is_none_or(|top| top.budget < budget) {
				best.push(Steering { policy, budget });
				if budget == Duration::MAX {
					break;
				}
			}
		}
		self.frontier = best.into();
	}
}

/// Lite-07: each live range's [`Steering`] by Range ID, with their policies and budgets
/// counted, so an update costs the ranges it names rather than every live one.
#[derive(Debug, Default)]
struct Steerings {
	ranges: std::collections::BTreeMap<u64, Steering>,
	policies: std::collections::BTreeMap<(std::cmp::Reverse<i8>, std::cmp::Reverse<Order>), usize>,
	budgets: std::collections::BTreeMap<Duration, usize>,
}

impl Steerings {
	/// The ranges of a lite-07 SUBSCRIBE, by Range ID from 0; none on an earlier wire, which
	/// carries one policy for the whole subscription.
	fn new(version: Version, ranges: &[lite::Range]) -> Self {
		let mut this = Self::default();
		if version.has_ranges() {
			for (id, range) in (0..).zip(ranges) {
				this.insert(id, Steering::of(range));
			}
		}
		this
	}

	fn insert(&mut self, id: u64, steering: Steering) {
		if let Some(replaced) = self.ranges.insert(id, steering) {
			self.uncount(replaced);
		}
		*self.policies.entry(steering.policy.rank()).or_default() += 1;
		*self.budgets.entry(steering.budget).or_default() += 1;
	}

	fn remove(&mut self, id: u64) {
		if let Some(removed) = self.ranges.remove(&id) {
			self.uncount(removed);
		}
	}

	fn uncount(&mut self, steering: Steering) {
		fn uncount<K: Ord>(counts: &mut std::collections::BTreeMap<K, usize>, key: K) {
			if let std::collections::btree_map::Entry::Occupied(mut held) = counts.entry(key) {
				*held.get_mut() -= 1;
				if *held.get() == 0 {
					held.remove();
				}
			}
		}
		uncount(&mut self.policies, steering.policy.rank());
		uncount(&mut self.budgets, steering.budget);
	}

	/// The steer of a subscription at `priority` and `order` as a whole, over these ranges.
	fn steer(&self, priority: i8, order: Order) -> Steer {
		Steer {
			priority,
			order,
			mixed: self.policies.len() > 1,
			narrowest: self.budgets.first_key_value().map(|(budget, _)| *budget),
		}
	}
}

/// What one lite-07 range ranks its groups by: its policy, until a group ages past its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Steering {
	policy: lite::Policy,
	budget: Duration,
}

impl Steering {
	/// `range` as it now reads, a retune included.
	fn of(range: &lite::Range) -> Self {
		let max = match range.start {
			Some(lite::Anchor::Live { max, .. } | lite::Anchor::Joined { max, .. }) => max,
			_ => None,
		};
		Self {
			policy: range.policy(),
			budget: max.unwrap_or(Duration::MAX),
		}
	}
}

impl Steer {
	/// The subscription's priority and order as a whole.
	fn whole(&self) -> lite::Policy {
		lite::Policy {
			priority: self.priority,
			order: self.order,
		}
	}

	/// The policy a group goes out at, `covers` being the ranges covering it, each at its
	/// current budget, and `aged` the widest budget it is known to have aged past: the highest
	/// priority among the ranges still wanting it, at that priority's order, newest first
	/// breaking a tie. The subscription's as a whole when no range with a policy wants it.
	///
	/// Also returns the budget whose aging may lower that policy, `None` once none can: a
	/// range ranked below it wanting the group for longer.
	fn serving(&self, covers: &[Steering], aged: Option<Duration>) -> (lite::Policy, Option<Duration>) {
		let first = covers.partition_point(|entry| aged.is_some_and(|age| entry.budget <= age));
		match covers.get(first) {
			Some(top) => (top.policy, (first + 1 < covers.len()).then_some(top.budget)),
			None => (self.whole(), None),
		}
	}
}

/// The policy `group` goes out at now, as `steer` and how far the group `aged` past the
/// budgets of `covers` set it, registering `waiter` for the aging that would lower it.
fn poll_policy(
	steer: &Steer,
	covers: &[Steering],
	aged: &mut Option<Duration>,
	group: &group::Consumer,
	waiter: &kio::Waiter,
) -> lite::Policy {
	loop {
		let (policy, lasts) = steer.serving(covers, *aged);
		match lasts {
			Some(budget) if group.poll_aged(budget, waiter) => *aged = Some(budget),
			_ => return policy,
		}
	}
}

/// A lite-07 subscription's send groups, one per subscriber priority its groups go out at,
/// each made as a group first goes out at it: a group's priority falls as it ages past the
/// ranges ranked above, so the subscription's streams rank in more than one.
struct SendGroups {
	session: Transport,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	publisher: i8,
	groups: Mutex<std::collections::BTreeMap<i8, GroupOf<Transport>>>,
}

impl SendGroups {
	/// The groups of `session`, `group` among them at the subscriber `priority`.
	fn new(session: Transport, publisher: i8, priority: i8, group: GroupOf<Transport>) -> Self {
		Self {
			session,
			publisher,
			groups: Mutex::new([(priority, group)].into()),
		}
	}

	/// The send group at the subscriber `priority`.
	fn at(&self, priority: i8) -> Option<GroupOf<Transport>> {
		let mut groups = self.groups.lock().unwrap();
		if let Some(group) = groups.get(&priority) {
			return Some(group.clone());
		}
		let group = self
			.session
			.send_group(crate::priority::group(priority, self.publisher))?;
		groups.insert(priority, group.clone());
		Some(group)
	}
}

/// The subscription owns the transport handles used to open its group streams.
struct Subscription {
	session: Transport,
	id: u64,
	track_name: Arc<str>,
	priority: PriorityQueue,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	publisher: i8,
	/// The subscription's send group, ranking it against the session's others, or `None`
	/// on a transport without groups, where `priority` ranks every group stream instead.
	group: Option<GroupOf<Transport>>,
	steer: kio::Consumer<Steer>,
	/// Last steer observed by this clone, so a change only fires once.
	steer_seen: Steer,
	version: Version,
	/// How frames are stamped, or `None` when they carry no timestamp.
	stamp: Option<Stamp>,
	/// Outcomes shared by the subscription and every group it serves.
	outcomes: Arc<GroupOutcomes>,
	/// Whether the session negotiated the `ietf` extension and a moq-transport publisher made
	/// the track, so its group streams carry object records.
	object_records: bool,
	/// Whether the subscriber asked for each frame's header alone (lite-07 `Meta`).
	meta: bool,
}

/// Each group keeps its own steering cursor, without a session or send-group owner.
struct GroupContext {
	id: u64,
	steer: kio::Consumer<Steer>,
	/// Last steer observed by this clone, so a change only fires once.
	steer_seen: Steer,
	version: Version,
	/// How frames are stamped, or `None` when they carry no timestamp.
	stamp: Option<Stamp>,
	/// Outcomes shared by the subscription and every group it serves.
	outcomes: Arc<GroupOutcomes>,
	/// Whether the session negotiated the `ietf` extension and a moq-transport publisher made
	/// the track, so its group streams carry object records.
	object_records: bool,
	/// Lite-07 over a transport whose resets still deliver a GROUP header
	/// ([reliable_reset](crate::transport::poll::Session::reliable_reset)), so a reset group
	/// stream accounts for its group and no SUBSCRIBE_DROP names it.
	reliable_reset: bool,
	/// Lite-07 over a transport with send groups: the subscription's, by priority, which a
	/// stream moves between as its group's priority falls. `None` keeps the stream in the
	/// group it opened in.
	groups: Option<Arc<SendGroups>>,
	/// Whether each FRAME goes out as its header alone (lite-07 `Meta`).
	meta: bool,
}

impl GroupContext {
	/// Remember an encode failure the group stream could not carry.
	///
	/// The first one wins. The run loop resets the subscribe stream with it.
	fn note_unencodable(&self, err: &Error) {
		let mut slot = self.outcomes.unencodable.lock().unwrap();
		if slot.is_none() {
			*slot = Some(err.clone());
		}
	}
}

/// Group outcomes the subscription must report even if no header reached the peer.
#[derive(Default)]
struct GroupOutcomes {
	#[cfg(test)]
	opened: std::sync::atomic::AtomicU64,
	unencodable: Mutex<Option<Error>>,
	/// Groups whose stream failed, with why, for the control stream to name: each one's span
	/// (see [`span`]).
	dropped: Mutex<Vec<(Range<u64>, GroupDrop)>>,
	/// The spans of the groups whose GROUP_END went out, which their stream accounts for.
	whole: Mutex<Vec<Range<u64>>>,
	/// Lite-07: the starts strictly inside a whole group's span whose GROUP_END a reset may
	/// have cut after its header arrived, which the control stream names again.
	cut: Mutex<Vec<Range<u64>>>,
	/// Lite-07: the groups whose stream, still accounting for the group, failed before any
	/// GROUP_END told the starts inside its span, by key, each with where it ends once known.
	unended: Mutex<Vec<(u64, group::EndWatch)>>,
	/// Lite-07: the frame each group a range ends partway through stops before, by group
	/// ([`Frames::stops`]), which a group already streaming follows as an update moves it.
	stops: kio::Producer<Vec<(u64, u64)>>,
}

enum GroupDrop {
	Verdict(Hole),
	/// A stream reset OLD without a verdict, with the narrowest Max Age at the reset.
	Unjudged(Duration),
}

impl GroupOutcomes {
	/// Record that the GROUP_END of the group at `key`, ending at `end`, went out.
	fn whole(&self, key: u64, end: u64) {
		self.whole.lock().unwrap().push(span(key, Some(end)));
	}

	/// Publish the frame ends `stops` to the groups streaming, waking them only when they move.
	fn set_stops(&self, stops: &[(u64, u64)]) {
		if self.stops.read().as_slice() != stops
			&& let Ok(mut held) = self.stops.write()
		{
			*held = stops.to_vec();
		}
	}
}

/// The starts a group at `key` accounts for: through its `end` once it finished whole, since no
/// other group starts inside a whole group's span, and otherwise its own.
fn span(key: u64, end: Option<u64>) -> Range<u64> {
	let next = key.saturating_add(1);
	key..end.map_or(next, |end| end.max(next))
}

impl Subscription {
	fn group_context(&self) -> GroupContext {
		GroupContext {
			id: self.id,
			steer: self.steer.clone(),
			steer_seen: self.steer_seen.clone(),
			version: self.version,
			stamp: self.stamp,
			outcomes: self.outcomes.clone(),
			object_records: self.object_records,
			reliable_reset: self.version.has_reliable_reset() && self.session.reliable_reset(),
			groups: None,
			meta: self.meta,
		}
	}

	/// Read the latest SUBSCRIBE_UPDATE steer, marking it seen.
	fn steer_current(&mut self) -> &Steer {
		self.steer_seen = self.steer.read().clone();
		&self.steer_seen
	}

	/// Take the encode failure, if a group recorded one.
	fn take_unencodable(&self) -> Option<Error> {
		self.outcomes.unencodable.lock().unwrap().take()
	}

	/// Test shim: open and serve one group stream to its end, surfacing the
	/// error the machine otherwise swallows after aborting the stream.
	#[cfg(test)]
	async fn serve_group(
		mut self,
		key: u64,
		frame_start: u64,
		priority: PriorityHandle,
		group: group::Consumer,
	) -> Result<(), Error> {
		let mut serve = Box::new(GroupServe::new(
			self.group_context(),
			key,
			frame_start,
			None,
			Rank::Queue(priority),
			group,
		));
		kio::wait(|waiter| serve.poll_open(&mut self.session, self.group.as_ref(), waiter)).await?;
		kio::wait(move |waiter| serve.poll_serve(waiter)).await
	}
}

/// What the Subscribe Stream has said of where delivery starts.
enum Answer {
	/// Lite-03/04 send no SUBSCRIBE_START, and so no drops either.
	Legacy,
	/// Lite-05/06: one SUBSCRIBE_START answers the whole subscription, as its first message.
	Single(Single),
	/// Lite-07: each range is answered on its own.
	Ranges(Ranges),
}

/// A lite-05/06 subscription's one SUBSCRIBE_START.
#[cfg_attr(
	not(target_arch = "wasm32"),
	expect(
		clippy::large_enum_variant,
		reason = "one per subscription, held in its run loop, so boxing would only add an allocation"
	)
)]
enum Single {
	/// Not yet reported.
	Waiting {
		/// The first servable group, held until the source resolves where its feed starts: the
		/// START is the first message, and names where delivery starts for good.
		first: Option<group::Consumer>,
		/// Groups given up meanwhile, with why, named once the start is.
		skipped: RangeMap<u64, Hole>,
		/// The track's end, declared meanwhile. A SUBSCRIBE_END ahead of the START says no group
		/// was served, so it waits for the start, or goes out alone once none can arrive.
		held_end: Option<lite::SubscribeEnd>,
	},
	/// Reported: delivery starts at this group.
	Started(u64),
}

/// A lite-07 subscription's answers, one per range.
struct Ranges {
	/// Only unanswered IDs are needed: retirement and an answer both forget the range.
	waiting: BTreeMap<u64, Unstarted>,
	/// Placed ranges waiting for the live edge or the start of the whole feed.
	edge: BTreeSet<u64>,
	feed: BTreeSet<u64>,
	/// New or changed placements to answer on the next pass.
	due: BTreeSet<u64>,
	/// How many of those waiting start at the oldest group, so a pass with none costs nothing.
	oldest: usize,
	delivery: Delivery,
	/// The end sweep owes history below live delivery, clipped to the active window.
	earliest: Option<u64>,
	/// The narrowest max age the subscription asked since every drop given up was last read,
	/// `Duration::MAX` once they are. A drop is held for delivery to resolve or for the first
	/// SUBSCRIBE_START, and read only once the live join it falls to is placed, so an unjudged
	/// `OLD` names no wider: a widening meanwhile never judged it.
	held_narrowest: Duration,
}

/// Where a lite-07 subscription's delivery starts, and what holds the drops a subscriber
/// reads only after the first SUBSCRIBE_START.
enum Delivery {
	/// Not known yet. Groups are served meanwhile, so a range waiting on its start never holds
	/// back another's groups, nor keeps the cursor from judging what went stale.
	Unresolved {
		/// The lowest group served so far, which delivery starts at or below.
		served: Option<u64>,
		/// Groups given up meanwhile, with why, named once delivery resolves.
		skipped: RangeMap<u64, Hole>,
	},
	/// Delivery starts at `from`, but no range is answered yet, as one following an edge this
	/// hop does not know leaves it: the drops given up since, sent after the first START.
	Withheld { from: u64, held: RangeMap<u64, Hole> },
	/// A range is answered, so drops go out as they are given up.
	Answered { from: u64 },
}

impl Answer {
	fn new(version: Version) -> Self {
		match (version.has_track_stream(), version.has_ranges()) {
			// Lite03 and Lite04 declare no end, so neither side could settle on a drop.
			(false, _) => Self::Legacy,
			(true, false) => Self::Single(Single::Waiting {
				first: None,
				skipped: RangeMap::new(),
				held_end: None,
			}),
			(true, true) => Self::Ranges(Ranges {
				waiting: BTreeMap::new(),
				edge: BTreeSet::new(),
				feed: BTreeSet::new(),
				due: BTreeSet::new(),
				oldest: 0,
				earliest: None,
				delivery: Delivery::Unresolved {
					served: None,
					skipped: RangeMap::new(),
				},
				held_narrowest: Duration::MAX,
			}),
		}
	}

	/// Whether the Subscribe Stream reports the range (SUBSCRIBE_START, DROP, FINISH).
	fn emits_range(&self) -> bool {
		!matches!(self, Self::Legacy)
	}

	/// Where delivery starts, once resolved.
	fn from(&self) -> Option<u64> {
		match self {
			Self::Legacy | Self::Single(Single::Waiting { .. }) => None,
			Self::Single(Single::Started(from)) => Some(*from),
			Self::Ranges(ranges) => ranges.delivery.from(),
		}
	}

	/// Whether nothing says yet where delivery starts.
	fn is_unresolved(&self) -> bool {
		match self {
			Self::Legacy => false,
			Self::Single(single) => matches!(single, Single::Waiting { .. }),
			Self::Ranges(ranges) => matches!(ranges.delivery, Delivery::Unresolved { .. }),
		}
	}

	/// The lite-07 ranges, `None` before lite-07.
	fn ranges(&mut self) -> Option<&mut Ranges> {
		match self {
			Self::Ranges(ranges) => Some(ranges),
			_ => None,
		}
	}

	/// How many lite-07 ranges still wait for their SUBSCRIBE_START.
	fn waiting(&self) -> usize {
		match self {
			Self::Ranges(ranges) => ranges.waiting.len(),
			_ => 0,
		}
	}

	/// The resolved start, if any.
	#[cfg(any(test, feature = "_fuzz"))]
	fn resolved(&self) -> Option<u64> {
		self.from()
	}

	/// The groups held back for the start.
	#[cfg(any(test, feature = "_fuzz"))]
	fn skipped(&self) -> Option<&RangeMap<u64, Hole>> {
		match self {
			Self::Single(Single::Waiting { skipped, .. })
			| Self::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped, .. },
				..
			}) => Some(skipped),
			_ => None,
		}
	}
}

impl Delivery {
	fn from(&self) -> Option<u64> {
		match self {
			Self::Unresolved { .. } => None,
			Self::Withheld { from, .. } | Self::Answered { from } => Some(*from),
		}
	}

	/// Lower where delivery starts to `start`, once resolved.
	fn lower(&mut self, start: u64) {
		if let Self::Withheld { from, .. } | Self::Answered { from } = self {
			*from = (*from).min(start);
		}
	}
}

impl Ranges {
	/// Ask range `id` as `asked`, waiting for its SUBSCRIBE_START.
	fn ask(&mut self, id: u64, asked: Unstarted) {
		self.retire(id);
		self.waiting.insert(id, asked);
		self.oldest += usize::from(asked.oldest);
	}

	/// A retired or answered range is owed no further SUBSCRIBE_START.
	fn retire(&mut self, id: u64) {
		if let Some(asked) = self.waiting.remove(&id) {
			self.oldest -= usize::from(asked.oldest);
			self.edge.remove(&id);
			self.feed.remove(&id);
			self.due.remove(&id);
		}
	}

	/// The ranges still waiting, by Range ID, each as it was asked.
	fn waiting(&self) -> impl Iterator<Item = (u64, Unstarted)> + '_ {
		self.waiting.iter().map(|(&id, &asked)| (id, asked))
	}

	fn asked(&self, id: u64) -> Option<Unstarted> {
		self.waiting.get(&id).copied()
	}

	/// Recheck only IDs the window placed since the last pass. Its first snapshot and a
	/// rebuild invalidate all placements, including those held for the edge or feed.
	fn refresh(&mut self, track: &mut track::Subscriber) {
		match track.take_changes() {
			Some(ids) => self
				.due
				.extend(ids.into_iter().filter(|id| self.waiting.contains_key(id))),
			None => self.due.extend(self.waiting.keys().copied()),
		}
	}
}

/// How many runs given up that go nowhere on the wire, held for the start or withheld below it,
/// one step of [`TrackRun::poll_forward_drop`] takes before yielding.
const QUIET_RUNS: usize = 32;

/// A subscription's run loop: one subscriber cursor serving groups and SUBSCRIBE_UPDATE
/// messages, with a machine per group it serves, one at a time
/// waiting for stream credit.
struct TrackRun {
	ctx: Subscription,
	// The read cursor's floor and cap, assigned together on every move.
	floor: u64,
	cap: Bound<u64>,
	/// Broadcasts SUBSCRIBE_UPDATE priorities to the in-flight group machines.
	steer_tx: kio::Producer<Steer>,
	/// Lite-07: the live ranges' policies and budgets, which `steer_tx` sums up.
	steerings: Steerings,
	/// Provisional membership to revisit once a join resolves, on an edit or as it is placed.
	unplaced: BTreeMap<u64, Option<std::ops::RangeInclusive<u64>>>,
	/// The track's [`track::Subscriber::placements`] when `unplaced` was last revisited.
	placements: u64,
	/// Lite-07 over a transport with send groups: the subscription's, by priority.
	groups: Option<Arc<SendGroups>>,
	// The frame bounds of the requested ranges, which the model leaves to `position_group`.
	frames: Frames,
	/// Lite-07: each live range starting partway through a group, by Range ID, with that
	/// group and its first frame, so an edit recomputes [`Frames::first`] from what is live.
	positions: std::collections::BTreeMap<u64, (u64, u64)>,
	/// Lite-07: each live range ending partway through a group, by Range ID, with that group
	/// and the frame it stops before, so an edit recomputes [`Frames::stops`] from what is live.
	stops: std::collections::BTreeMap<u64, (u64, u64)>,
	/// The requested ranges in the model's whole groups, by Range ID, and what the read
	/// cursor needs of them, kept current per edit.
	requested: Requested,
	/// The live joins still to keep where they start, by Range ID: see [`Bounds::joining`].
	joining: std::collections::BTreeMap<u64, Option<Duration>>,
	// A SUBSCRIBE_UPDATE this track cannot serve, such as a time anchor on a track the
	// peer was told is untimed, which ends the subscription.
	refused: Option<Error>,
	// Where delivery starts, which SUBSCRIBE_START reports.
	answer: Answer,
	/// Before lite-07: the history an update named, told as withdrawable until it goes out as
	/// drops one per step; see [`Self::name_history`].
	history: VecDeque<Range<u64>>,
	/// Before lite-07: where delivery first started, once a lowered start owes the drops below
	/// it; see [`Self::owed`].
	first_start: Option<u64>,
	/// Before lite-07: the keys [`Self::name_owed`] has walked, untold or not, contiguous.
	scanned: Range<u64>,
	end_sent: bool,
	/// Lite-07: the groups whose stream failed before its GROUP_END, still open when it did, by
	/// key, until they end; see [`Self::skip_unended`].
	unended: Vec<(u64, group::EndWatch)>,
	/// Lite-07: placed Range IDs still to check against cached whole spans (see [`Self::skip_spanned`]).
	spanned_pending: std::collections::BTreeSet<u64>,
	/// Lite-07: placed Range IDs whose containing whole span is currently covered without a frame
	/// stop, rechecked only after a range edit.
	spanned_covered: std::collections::BTreeSet<u64>,
	// Lite-07 with every range bounded: once every group in its ranges is given up, it is
	// answered without a group to resolve its start, rather than left unanswered.
	bounded: bool,
	/// The one group waiting for stream credit. The rest of the backlog waits in the cache,
	/// which bills, ages, and evicts it, and the cursor's budget skips whatever went stale
	/// meanwhile: a machine per parked group would hold state for as long as the peer
	/// withholds credit. One that cannot make room gives way to a group that outranks it
	/// (see [`Self::stuck`]).
	opening: Option<Box<GroupServe>>,
	/// Admission and re-ranking for the one place, independent of its stream and cache.
	cursor: Cursor,
	/// Refill by rank until the cache drains after a group gives way.
	gave_way: bool,
	/// The groups with a stream, serving or awaiting the acknowledgement of their FIN.
	children: SendCell<kio::Tasks<Box<GroupServe>>>,
	/// Drop the writers first so their final ACK polls precede the viewer's closing lag sample.
	track: track::Subscriber,
	/// The track side's last poll, if it parked; see [`Self::poll_step`].
	idle: Option<Box<Idle>>,
	/// Whether [`Self::poll_track`] parked waiting for [`Self::children`] to drain.
	waited_on_children: bool,
	/// Lite-05/06: the name's datagram track, which the subscription carries too.
	datagrams: Option<LegacyDatagrams>,
	/// How many ranges the SUBSCRIBE carried, which the first SUBSCRIBE_START answers once
	/// they resolve.
	initial: u64,
	/// Lite-07: the ranges whose start or end may still resolve; see [`Self::pin`].
	unpinned: Unpinned,
	/// Lite-07: whether the subscriber cleanly FINed its send direction (no further updates;
	/// close the Subscribe Stream cleanly once every requested range is accounted for).
	peer_fin: bool,
}

/// A lite-07 range still waiting for its SUBSCRIBE_START, as it was asked.
#[derive(Clone, Copy, Debug)]
struct Unstarted {
	/// It starts with a live join not yet placed, which starts at the history this hop vouches
	/// for from where it is placed, whatever its max: delivery names the groups the max expired
	/// as old. A placed join starts where it was placed, as a time start does.
	joins: bool,
	/// It follows the live edge, starting with a live join or ending at none, so its answer
	/// waits until this hop knows the largest position.
	live: bool,
	/// It starts at the oldest group, which places it at group 0 on a track with none yet.
	oldest: bool,
	/// The time it starts from, for a time start.
	time: Option<u64>,
}

impl Unstarted {
	/// `range`, a live join already `placed` or not, asked with no end when `open`.
	fn new(range: &crate::track::Range, placed: bool, open: bool) -> Self {
		use crate::track::Start;
		Self {
			joins: matches!(range.start, Start::Live { .. }) && !placed,
			live: (matches!(range.start, Start::Live { .. }) && !placed) || open,
			oldest: range.start == Start::Oldest,
			time: range.time(),
		}
	}

	/// A bounded time lookup has its own placement, independent of live delivery.
	fn history(&self) -> bool {
		self.time.is_some() && !self.live
	}

	/// Where its misses are told from once resolved to `resolved`: a time start reaching back
	/// past every group held, whichever group contains it being unknown, from that time, as a
	/// reader's window there tells them (see `Span::reads`).
	fn reach(&self, resolved: &track::Resolved) -> u64 {
		match (self.time, resolved.floored) {
			(Some(time), false) => time.max(resolved.start),
			_ => resolved.start,
		}
	}

	/// Where it starts once resolved to `resolved` on `track`, which `placer` places, with
	/// delivery starting as `delivery` says: `None` for no group there. The one rule for a range
	/// the SUBSCRIBE carried and one an update added, so both get the same answer from the same
	/// state. Pending while it waits on where the copy's feed starts, unless `finished`.
	///
	/// A live join starts at the history this hop vouches for from where it was placed, even
	/// past groups its max expired, which delivery names as old, so a wider max reads them
	/// later; that may be below where delivery starts, since a relay serves first the groups it
	/// holds, before those the join is owed arrive, and delivery then starts there too. On the
	/// track's own publisher, whose groups are the source's answer, any other range starts where
	/// the source does (see [`track::Subscriber::source_start`]), so a relay's fill reaching back
	/// past its live join is served the history the source still keeps, and one in which no group
	/// will start has none. Elsewhere, a time lookup or a range a copy placed as its upstream answered starts
	/// where it was placed; one reaching back there starts where the copy's feed does, once the
	/// copy knows; and any other starts no earlier than delivery.
	fn start(
		&self,
		track: &mut track::Subscriber,
		placer: Placer,
		resolved: &track::Resolved,
		delivery: DeliveryStart,
		finished: bool,
		waiter: &kio::Waiter,
	) -> Poll<Option<u64>> {
		let from = delivery.at();
		let start = match placer {
			_ if self.joins => Some(track.join_start(resolved.start, Duration::MAX)),
			Placer::Source => match track.source_start(resolved.start, self.reach(resolved), resolved.end, waiter) {
				SourceStart::Empty => None,
				SourceStart::Named(at) => Some(at),
				// A bounded range in a pause starts at the preceding End even when it also
				// includes a later group.
				SourceStart::At { floor, .. } if self.history() => Some(floor.max(self.reach(resolved))),
				// Never below the floor, as a delivery an earlier range lowered would put it, nor
				// below a delivery resolving with it in view, which passed every group below it
				// that it can't serve. Below one that started before it was asked, at what the
				// handler restores or the first group held there.
				SourceStart::At { floor, first } => {
					let start = floor.max(from);
					Some(match delivery {
						DeliveryStart::Resolving(_) => start,
						DeliveryStart::Started(_) => first.map_or(start, |first| first.min(start)),
					})
				}
			},
			_ if resolved.floored && (self.history() || matches!(placer, Placer::Upstream(_))) => Some(resolved.start),
			Placer::Upstream(feed) => match feed {
				Poll::Ready(source) => Some(resolved.start.max(source.unwrap_or(from))),
				Poll::Pending if finished => Some(resolved.start.max(from)),
				Poll::Pending => return Poll::Pending,
			},
			Placer::Held => Some(resolved.start.max(from)),
		};
		Poll::Ready(start.filter(|start| resolved.end.is_none_or(|end| end > *start)))
	}
}

/// Where delivery starts, as a lite-07 range being answered sees it (see [`Unstarted::start`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryStart {
	/// At this key, resolving now with the range in view: it starts no lower than every group
	/// held below it that delivery can't serve, given up or stale, which it passed over.
	Resolving(u64),
	/// At this key, since before the range was asked, which may still reach below it.
	Started(u64),
}

impl DeliveryStart {
	fn at(self) -> u64 {
		match self {
			Self::Resolving(at) | Self::Started(at) => at,
		}
	}
}

/// What places a lite-07 range on the copy a run reads, which decides where it starts (see
/// [`Unstarted::start`]).
#[derive(Clone, Copy, Debug)]
enum Placer {
	/// The track's own publisher's copy, which holds every group it produced and still keeps.
	Source,
	/// A relay's copy placing each range only where its upstream would (see
	/// [`TrackRun::per_range`]), with where its feed starts, polled once per batch of answers
	/// (see [`track::Subscriber::poll_start`]).
	Upstream(Poll<Option<u64>>),
	/// Any other copy, placing ranges from whatever groups it holds.
	Held,
}

/// Lite-07 ranges whose start or end may still resolve, by Range ID, each due
/// once the latest group reaches the lowest start that could resolve it; see [`TrackRun::pin`].
#[derive(Debug, Default)]
struct Unpinned {
	due: std::collections::BTreeMap<u64, u64>,
	by_due: std::collections::BTreeSet<(u64, u64)>,
}

impl Unpinned {
	/// Hold range `id` until `due`, or let it go for `None`.
	fn insert(&mut self, id: u64, due: Option<u64>) {
		self.remove(id);
		if let Some(due) = due {
			self.due.insert(id, due);
			self.by_due.insert((due, id));
		}
	}

	fn remove(&mut self, id: u64) {
		if let Some(due) = self.due.remove(&id) {
			self.by_due.remove(&(due, id));
		}
	}

	/// The ranges due once the latest group starts at `latest`.
	fn due(&self, latest: u64) -> Vec<u64> {
		self.by_due.range(..=(latest, u64::MAX)).map(|(_, id)| *id).collect()
	}
}

/// The lowest latest group start that could resolve `range`'s start, unless `started`, then
/// its end. `None` once neither can move.
///
/// A start may resolve once any group is there, even a time start above every group, which
/// the latest group may contain. An end settles once a group starts past it. A live join is
/// never pinned: as a time start its groups would turn from live ones that expire past its max
/// age into history, and the model already keeps it placed by its Range ID.
fn due(range: &crate::track::Range, started: bool) -> Option<u64> {
	if range.is_empty() || matches!(range.start, crate::track::Start::Live { .. }) {
		return None;
	}
	if !started && range.start != crate::track::Start::Oldest {
		return Some(0);
	}
	range.end.map(|last| last.saturating_add(1))
}

impl TrackRun {
	fn new(
		ctx: Subscription,
		track: track::Subscriber,
		bounds: Bounds,
		floor: u64,
		(steer_tx, steerings): (kio::Producer<Steer>, Steerings),
	) -> Self {
		// Apply the initial cap from the original Subscribe. Subsequent updates
		// flow through the SUBSCRIBE_UPDATE arm below.
		let groups = bounds.groups();
		let cap = groups.end().map_or(Bound::Unbounded, Bound::Excluded);
		// The FIN of a covered subscription is the wire's to send, below.
		let track = track.with_range((Bound::Included(floor), cap)).parked();

		let mut answer = Answer::new(ctx.version);
		let bounded = bounds.ends(ctx.version);
		let initial = bounds.ranges.len() as u64;
		ctx.outcomes.set_stops(&bounds.frames.stops);

		let groups = match (&ctx.group, ctx.version.has_ranges()) {
			(Some(group), true) => Some(Arc::new(SendGroups::new(
				ctx.session.clone(),
				ctx.publisher,
				steer_tx.read().priority,
				group.clone(),
			))),
			_ => None,
		};
		let mut unpinned = Unpinned::default();
		if let Some(ranges) = answer.ranges() {
			for (id, range) in (0..).zip(&bounds.ranges) {
				let placed = bounds.placed.contains_key(&id);
				unpinned.insert(id, due(range, placed));
				ranges.ask(id, Unstarted::new(range, placed, bounds.open.contains(&id)));
			}
		}
		let requested = bounds.requested(0..);
		let spanned_pending = requested.placed.keys().copied().collect();
		Self {
			initial,
			unpinned,
			peer_fin: false,
			bounded,
			requested,
			joining: bounds.joining,
			frames: bounds.frames,
			positions: bounds.positions,
			stops: bounds.stops,
			refused: None,
			ctx,
			track,
			floor,
			cap,
			steer_tx,
			steerings,
			unplaced: Default::default(),
			placements: 0,
			groups,
			answer,
			history: VecDeque::new(),
			first_start: None,
			scanned: 0..0,
			end_sent: false,
			unended: Vec::new(),
			spanned_pending,
			spanned_covered: Default::default(),
			opening: None,
			cursor: Cursor::default(),
			gave_way: false,
			children: SendCell::default(),
			idle: None,
			waited_on_children: false,
			datagrams: None,
		}
	}

	/// Note that the subscriber cleanly FINed its send direction (no further updates will come).
	fn set_peer_fin(&mut self) {
		self.peer_fin = true;
		Idle::disarm(&mut self.idle);
	}

	/// Group machines held: the one waiting for stream credit, and those with a stream.
	#[cfg(test)]
	fn machines(&self) -> usize {
		self.children.len() + usize::from(self.opening.is_some())
	}

	/// Apply a SUBSCRIBE_UPDATE.
	///
	/// Before lite-07 an end is a serving cap, not a subscription terminator: groups past
	/// the cap are held in the producer's cache until the subscriber raises the cap (or
	/// unsets it), then served in order. Only a peer FIN ends the subscription. This is
	/// what lets relays pause an upstream subscription across consumer churn without
	/// tearing it down. Lite-07 keeps every subscription open until the subscriber FINs.
	fn update(&mut self, upd: LiveUpdate) {
		if let Some(datagrams) = &mut self.datagrams {
			datagrams.steer(DatagramTerms::new(upd.priority, upd.max_delay));
		}
		// The update moves the cursor and the bounds the track side judges against, which
		// notifies nothing it parked on.
		Idle::disarm(&mut self.idle);
		// Every update restates the wanted group. Past our largest it is a join, which
		// repeats the pending ask; at or below it the group already exists.
		if upd
			.wanted_group
			.is_some_and(|wanted| self.track.peek_largest().is_none_or(|largest| wanted > largest.group))
		{
			self.track.ask(crate::model::track::Ask::Refresh);
		}
		// The steer wakes every in-flight group, so an update that keeps it wakes none.
		if let lite::Applied::Edit {
			retired,
			added,
			retuned,
		} = &upd.ranges
		{
			let asked = self.steerings.budgets.first_key_value().map(|(budget, _)| *budget);
			if let (Some(asked), Some(ranges)) = (asked, self.answer.ranges()) {
				ranges.held_narrowest = ranges.held_narrowest.min(asked);
			}
			for id in retired {
				self.steerings.remove(*id);
			}
			for (id, range) in added.iter().chain(retuned) {
				self.steerings.insert(*id, Steering::of(range));
			}
		}
		// Read first: the edit moves them.
		let requested = self.requested.start();
		let widest = (!self.ctx.version.has_ranges()).then(|| self.track.subscription().widest());
		let moved = match upd.ranges {
			lite::Applied::Edit {
				retired,
				added,
				retuned,
			} => self.edit(retired, added, retuned),
			lite::Applied::Replace(ranges) => {
				debug_assert!(
					self.steerings.ranges.is_empty(),
					"only lite-07 ranges steer by Range ID"
				);
				let legacy = Bounds::legacy(self.ctx.version, upd.max_delay);
				self.replace_ranges(ranges, legacy).then(Vec::new)
			}
		};
		let edited = moved.is_some();
		// A group already in flight goes out at the ranges wanting it now, which an edit may
		// retire, re-add under a new Range ID, retune, or join.
		if let Some(named) = moved
			&& self.ctx.version.has_ranges()
		{
			self.recover(named);
		}
		let steer = self.steerings.steer(upd.priority, upd.order);
		if *self.steer_tx.read() != steer {
			let priority = steer.priority;
			if let Ok(mut value) = self.steer_tx.write() {
				*value = steer;
			}
			// One move for the whole subscription; its streams keep their order within it.
			// Lite-07 streams instead move between the groups of their own priorities.
			if self.groups.is_none()
				&& let Some(group) = &mut self.ctx.group
			{
				group.set_priority(crate::priority::group(priority, self.ctx.publisher));
			}
		}
		if !edited {
			return;
		}
		let range = (self.floor, self.cap);
		self.cap = self.requested.end().map_or(Bound::Unbounded, Bound::Excluded);
		// Lite-07 reads every range's groups through the model's window, which places each
		// range where its own start lands, so the cursor's floor stays where the SUBSCRIBE put
		// it: a floor taken from a time start not placed yet would cut off the group holding it.
		let lowered = match self.ctx.version.has_ranges() {
			true => None,
			false => self.lower_floor(requested),
		};
		// Moving the cursor wakes its readers, so an update that keeps the range moves nothing.
		// It moves before the drops a lowered start owes are judged, within the new end: a stale
		// verdict judged within the old one would settle a key the new end leaves fetchable.
		if (self.floor, self.cap) != range {
			self.move_cursor();
		}
		if let Some(start) = lowered {
			self.lower_from(start);
		}
		// An update starts the walk of what is owed over: moving the cursor may leave keys the walk
		// passed untold again (a run given up below where the ranges start, see `name_skipped`).
		// The walk seeks past what is told, so going over it again costs nothing there.
		self.scanned = 0..0;
		if let Some(widest) = widest {
			self.name_history(widest);
		}
		self.bounded = self.ctx.version.has_ranges() && self.requested.bounded();
	}

	/// Before lite-07: move the read cursor's floor to where the ranges now start, `requested`
	/// the start they named before the update, returning that floor for [`Self::lower_from`]
	/// once the cursor moved.
	fn lower_floor(&mut self, requested: Option<u64>) -> Option<u64> {
		let floored = requested.is_some_and(|group| group > 0);
		let start = self.requested.start();
		// An explicit start moves the read cursor. Lite-06+ encodes an absent
		// start as no floor, so a subscription that had one above group 0 has to
		// drop back to 0: the cursor only rises on its own, and a finished group
		// below the old floor (a quiet catalog) is never served otherwise. A
		// cursor that was already at 0 stays where the first served group put it.
		// No fresh SUBSCRIBE_START follows: the subscriber clears its permanent-miss
		// floor on the same update, so both sides have to change together.
		// Pre-06 an absent start means the latest group: see the re-pin below.
		let lowered = match start {
			Some(start) => Some(start),
			None if floored && self.ctx.version.resolves_start() => Some(0),
			None => None,
		};
		// `position_cursor` pins an unfloored SUBSCRIBE to the latest group, so a pre-06
		// update that drops a named floor re-pins there too. On an empty track the next
		// group is the latest, whatever its key.
		let floor = match lowered {
			None if requested.is_some() && !self.ctx.version.resolves_start() => {
				Some(self.track.latest_key().unwrap_or(0))
			}
			floor => floor,
		};
		// Before SUBSCRIBE_START nothing is owed yet; the start accounts for it. A lowered
		// floor owes the groups it newly asks for, so the end sweep covers them. A raised one
		// sends no early drop: the subscriber already stops owing below its floor, and a later
		// update may lower it again to reopen those groups.
		if let Some(start) = floor {
			self.floor = start;
		}
		floor
	}

	/// Before lite-07, after an update that names no start and changes the budget, `before` the
	/// widest it was: name the history just below the first group the budget reaches, and below
	/// where delivery started, as one drop. The budget places delivery afresh, so a reader filling
	/// below the new start (a relay whose reader reaches lower) learns nothing there exists, as the
	/// join's [`Self::name_skipped`] tells it below the first start. Only the verdicts reaching up
	/// to that group unbroken that no later budget change can reverse: drops and skips, never a cached
	/// group or a stale run, which a wider budget or a capped read may still serve, nor a key this
	/// copy let go of, which upstream may still deliver. Naming every gap and group would cost a
	/// drop each, and a lite-06 track keyed by timestamp holds a gap per group, thousands a minute;
	/// they stay untold until a start lowered to them owes them (see [`Self::lower_from`]). Only
	/// the history this copy vouches for, from where a join with no budget would start: a relay's
	/// copy below where its own feed starts may still receive the groups a wider budget re-offers
	/// upstream, and the upstream's drops of the rest.
	fn name_history(&mut self, before: Duration) {
		let budget = self.track.subscription().widest();
		// History an earlier change named that has yet to go out is judged again under this
		// update, whatever it changed, which may serve some of it or end before it: only the wire
		// settles a key for good.
		let pending = !self.history.is_empty();
		for range in std::mem::take(&mut self.history) {
			self.track.record_mut().untell(range);
		}
		if budget == before && !pending {
			return;
		}
		let Some(from) = self.drop_floor() else {
			return;
		};
		// The groups the budget re-offers lower the start as they are served; below the first of
		// them nothing is owed. Nor at or past the first key a relay's copy has yet to account
		// for, which its upstream may still deliver (`join_start` stops there).
		let placed = (self.track.fresh_start(self.floor, budget, self.requested.end()))
			.min(self.track.join_start(self.floor, budget))
			.min(from);
		let vouched = self.track.join_start(self.floor, Duration::MAX);
		let Some(reach) = self.final_reach(vouched..placed) else {
			return;
		};
		// Withdrawable until it goes out: a fold under cache debt settles only what is final, so
		// an update before then can still take it back.
		let record = self.track.record_mut();
		let history = record.untold(reach..placed);
		for gap in history.iter() {
			record.tell(gap.clone(), Report::Stale(budget));
		}
		self.history.extend(history);
	}

	/// The lowest key of `keys` from which up to its end every key is a verdict no budget change
	/// reverses (a drop or a skip, not a stale run), `None` when the key just below its end is
	/// not. Found by a binary search that walks each verdict at most once: a probe that reaches
	/// the lowest key known to reach the end lowers it, and one that breaks rules out every key
	/// up to the break. So a long history costs the verdicts walked, never one lookup per gap.
	/// A front whose serving route has yet to answer knows no verdict, so nothing is final there.
	fn final_reach(&self, keys: Range<u64>) -> Option<u64> {
		let last = keys.end.checked_sub(1).filter(|last| *last >= keys.start)?;
		// Where a walk up from `from` over adjacent final verdicts stops: `to` or past it once it
		// reaches it, else the first key none covers.
		let walk = |from: u64, to: u64| {
			let mut at = from;
			while at < to {
				match self.track.next_settled_drop(at..to, &kio::Waiter::noop()) {
					Poll::Ready(Some((range, hole))) if range.start == at && hole.stale_budget().is_none() => {
						at = range.end;
					}
					_ => break,
				}
			}
			at
		};
		if walk(last, keys.end) < keys.end {
			return None;
		}
		let (mut low, mut reach) = (keys.start, last);
		while low < reach {
			let mid = low + (reach - low) / 2;
			match walk(mid, reach) {
				stop if stop >= reach => reach = mid,
				stop => low = stop + 1,
			}
		}
		Some(reach)
	}

	/// Before lite-07, for a subscription naming no start: where delivery starts, below which no
	/// drop is owed. A budget change places its live join afresh, reaching back to the oldest
	/// group held, so the scan judges the whole history again, or after a change that landed
	/// before the SUBSCRIBE_START, everything the start left untold below it; a relay's front
	/// also learns of history below its copy's feed start from upstream. Those drops stay untold
	/// until a start lowered to them owes them, one per gap and stale group otherwise.
	fn drop_floor(&self) -> Option<u64> {
		match &self.answer {
			Answer::Single(Single::Started(from)) if self.live_join() => Some(*from),
			_ => None,
		}
	}

	/// Before lite-07, whether this is a live join, naming no start, whose start lite-06+
	/// resolves: delivery starts where its budget reads, and no drop is owed below.
	fn live_join(&self) -> bool {
		matches!(self.answer, Answer::Single(_))
			&& self.ctx.version.resolves_start()
			&& self.requested.start().is_none()
	}

	/// Before lite-07: start delivery no higher than `group`, owing the drops the track holds
	/// below the old start from there up that settle the reader, within the ranges, which the
	/// scan left untold (see [`Self::owed`]).
	fn lower_from(&mut self, group: u64) {
		let Answer::Single(Single::Started(from)) = &mut self.answer else {
			return;
		};
		if group < *from {
			self.first_start.get_or_insert(*from);
			*from = group;
		}
	}

	/// Before lite-07: the keys a lowered start owes the drops of now, which nothing stores: below
	/// where delivery first started, from where it starts now, within the ranges' start and end.
	/// An update moving either bound moves what is owed with it.
	fn owed(&self) -> Range<u64> {
		let (Some(first), Answer::Single(Single::Started(from))) = (self.first_start, &self.answer) else {
			return 0..0;
		};
		(*from).max(self.floor)..first.min(self.requested.end().unwrap_or(u64::MAX))
	}

	/// Before lite-07: send the next drop a lowered start owes, returning whether a step went to it.
	/// Walks [`Self::owed`] from where it left off, seeking past what the wire was told through the
	/// subscription's record, so history told already costs nothing. A walk below where the last
	/// one began starts over there, rejoining it once it reaches it.
	fn name_owed(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		let owed = self.owed();
		if owed.is_empty() {
			return Ok(false);
		}
		let scanned = self.scanned.clone();
		let resumed = (scanned.start..=scanned.end).contains(&owed.start);
		let from = if resumed { scanned.end } else { owed.start };
		let gap = self.track.record().first_untold(from..owed.end);
		// A front whose serving route has yet to answer knows no verdict there yet: the walk
		// waits on it rather than passing the gap by.
		let named = match gap.clone().map(|gap| self.track.next_settled_drop(gap, waiter)) {
			Some(Poll::Pending) => return Ok(false),
			Some(Poll::Ready(named)) => named,
			None => None,
		};
		let walked = match (&gap, &named) {
			// Nothing untold is left, so no step goes here until the window moves.
			(None, _) => owed.end.max(from),
			(Some(gap), None) => gap.end,
			(_, Some((range, Hole::Skip))) => range.end,
			(_, Some((range, Hole::Drop | Hole::Old { .. }))) => self.track.span_end(range.end),
		};
		let start = if resumed { scanned.start } else { owed.start };
		let rejoined = start <= scanned.start && scanned.start <= walked;
		self.scanned = start..if rejoined { walked.max(scanned.end) } else { walked };
		if let Some((range, hole)) = named {
			let range = range.start..walked;
			let record = self.track.record_mut();
			let untold: Vec<_> = record.untold(range).iter().cloned().collect();
			for gap in untold {
				self.track.record_mut().tell(gap.clone(), Report::Final);
				self.buffer_hole(gap, hole.clone(), writer)?;
			}
		}
		Ok(gap.is_some())
	}

	/// Lite-07: retire the ranges with Range IDs `retired`, add `added`, and give each range in
	/// `retuned` its new priority and order, and a live join its new max age, passing the edit straight to the model, so it costs
	/// the ranges it names whatever else is live. Returns the Range IDs it moved in the model,
	/// sorted, if any.
	///
	/// A range left live keeps where it resolved: the model keeps each by its Range ID, so it
	/// never places a live join again by a newer live edge, nor looks a time start up again in
	/// newer groups. A retuned range is the same range to the model at its new policy (and a
	/// join at its new max), resolved and placed where it was.
	fn edit(
		&mut self,
		retired: Vec<u64>,
		added: Vec<(u64, lite::Range)>,
		retuned: Vec<(u64, lite::Range)>,
	) -> Option<Vec<u64>> {
		let (mut positions, mut stopping) = (Vec::new(), Vec::new());
		let mut placed = std::collections::BTreeMap::new();
		let mut joining = Vec::new();
		let mut open = BTreeSet::new();
		let hollow = &self.requested.hollow;
		let mut feed = retired.iter().filter(|id| hollow.contains(id)).count() < hollow.len();
		let added: Vec<(u64, crate::track::Range)> = added
			.into_iter()
			.map(|(id, range)| {
				let bounds = Bounds::new(std::slice::from_ref(&range), None);
				positions.extend(bounds.positions.values().map(|position| (id, *position)));
				stopping.extend(bounds.stops.values().map(|stop| (id, *stop)));
				placed.extend(bounds.placed.values().map(|group| (id, *group)));
				joining.extend(bounds.joining.values().map(|max| (id, *max)));
				if range.end.is_none() {
					open.insert(id);
				}
				feed |= bounds.hollow();
				(id, bounds.ranges[0])
			})
			.collect();
		for id in &retired {
			self.unpinned.remove(*id);
		}
		let mut pins: std::collections::BTreeMap<u64, crate::track::Range> = self.pin().into_iter().collect();
		// A retune changes only a range's policy and a live join's max: it keeps the range as it
		// resolved, pinned in this same edit or before, so a time start is never looked up again.
		let retuned: Vec<(u64, crate::track::Range)> = (retuned.into_iter())
			.filter_map(|(id, range)| {
				let bounds = Bounds::new(std::slice::from_ref(&range), None);
				let asked = bounds.ranges[0];
				let mut range = pins.remove(&id).or_else(|| self.requested.ranges.get(&id).copied())?;
				range.priority = asked.priority;
				range.order = asked.order;
				if let (crate::track::Start::Live { max, .. }, crate::track::Start::Live { max: retuned, .. }) =
					(&mut range.start, asked.start)
				{
					*max = retuned;
				}
				// One kept where it joined takes its new max there, and any other once it is.
				if let Some(&max) = bounds.joining.get(&0) {
					match self.requested.placed.contains_key(&id) {
						true => range.start = crate::track::Start::live(max),
						false => joining.push((id, max)),
					}
				}
				Some((id, range))
			})
			.collect();
		let pins: Vec<(u64, crate::track::Range)> = pins.into_iter().collect();
		for id in pins.iter().chain(&retuned).map(|(id, _)| id) {
			if let Some(&group) = self.requested.placed.get(id) {
				placed.insert(*id, group);
			}
		}
		let moved = !retired.is_empty() || !added.is_empty() || !pins.is_empty() || !retuned.is_empty();
		// A pinned or retuned range is replaced in place, keeping its Range ID.
		let replaced = || pins.iter().chain(&retuned);
		let edit = crate::track::Edit {
			retire: retired.iter().copied().chain(replaced().map(|(id, _)| *id)).collect(),
			add: replaced().chain(&added).copied().collect(),
			placed: placed.clone(),
			feed,
		};
		let mut named: Vec<u64> = (edit.retire.iter().copied())
			.chain(edit.add.iter().map(|(id, _)| *id))
			.collect();
		named.sort_unstable();
		named.dedup();
		// A refusal leaves the model's ranges as they were, so this side keeps them too.
		if let Err(err) = self.track.edit(edit) {
			self.refused = Some(err);
			return None;
		}
		for id in retired.iter().chain(retuned.iter().map(|(id, _)| id)) {
			self.joining.remove(id);
		}
		self.joining.extend(joining);
		for id in &retired {
			self.requested.remove(*id);
			self.spanned_pending.remove(id);
			self.spanned_covered.remove(id);
			if let Some(ranges) = self.answer.ranges() {
				ranges.retire(*id);
			}
		}
		for (id, range) in pins.into_iter().chain(retuned) {
			let open = self.requested.open.contains(&id);
			self.requested.insert(id, range, placed.get(&id).copied(), open);
		}
		// Retired and replaced ranges take their frame bounds with them.
		let had = !self.positions.is_empty();
		let stopped = !self.stops.is_empty();
		for id in retired.iter().chain(added.iter().map(|(id, _)| id)) {
			self.positions.remove(id);
			self.stops.remove(id);
		}
		for (id, range) in added {
			let is_placed = placed.contains_key(&id);
			let is_open = open.contains(&id);
			self.requested.insert(id, range, placed.get(&id).copied(), is_open);
			if is_placed {
				self.spanned_pending.insert(id);
			}
			self.unpinned.insert(id, due(&range, is_placed));
			if let Some(ranges) = self.answer.ranges() {
				ranges.ask(id, Unstarted::new(&range, is_placed, is_open));
			}
		}
		self.spanned_pending.extend(std::mem::take(&mut self.spanned_covered));
		self.positions.extend(positions);
		self.stops.extend(stopping);
		if had || !self.positions.is_empty() {
			self.frames.first = first_frames(self.positions.values(), self.requested.ranges.values());
		}
		if stopped || !self.stops.is_empty() {
			self.frames.stops = stops(self.stops.values(), self.requested.ranges.values());
			self.ctx.outcomes.set_stops(&self.frames.stops);
		}
		moved.then_some(named)
	}

	/// Keep each live join in [`Self::joining`] at the latest group from there on, under its own
	/// max age, once the model places it: asked under that max to begin with, it would reach back
	/// past the group it joined at.
	fn keep_joined(&mut self) {
		let ids: Vec<u64> = self.joining.keys().copied().collect();
		let mut edit = crate::track::Edit {
			feed: !self.requested.hollow.is_empty(),
			..Default::default()
		};
		for (id, resolved) in ids.iter().zip(self.track.resolved_keys(ids.iter().copied())) {
			let (Some(resolved), Some(range)) = (resolved, self.requested.ranges.get(id)) else {
				continue;
			};
			let start = crate::track::Start::live(self.joining[id]);
			edit.retire.push(*id);
			edit.add.push((*id, crate::track::Range { start, ..*range }));
			edit.placed.insert(*id, resolved.start);
		}
		if edit.retire.is_empty() {
			return;
		}
		if let Err(err) = self.track.edit(edit.clone()) {
			self.refused = Some(err);
			return;
		}
		for (id, range) in edit.add {
			self.joining.remove(&id);
			let open = self.requested.open.contains(&id);
			(self.requested).insert(id, range, edit.placed.get(&id).copied(), open);
			self.spanned_pending.insert(id);
		}
		self.recover(edit.retire);
	}

	/// Recheck unresolved joins once per edit or placement. Only changed placements and named
	/// ranges reach the streams, even when many joins still await an answer.
	fn recover(&mut self, named: Vec<u64>) {
		if self.children.is_empty() && self.opening.is_none() {
			self.unplaced.clear();
			return;
		}
		let mut changes = Vec::new();
		let pending = std::mem::take(&mut self.unplaced);
		let ids = named
			.iter()
			.copied()
			.chain(pending.keys().copied().filter(|id| named.binary_search(id).is_err()));
		self.placements = self.track.coverage(ids, |id, groups, unplaced| {
			if unplaced {
				self.unplaced.insert(id, groups.clone());
				if named.binary_search(&id).is_err() && pending.get(&id) == Some(&groups) {
					return;
				}
			}
			changes.push((id, groups, self.steerings.ranges.get(&id).copied()));
		});
		for serve in self.children.iter().chain(&self.opening) {
			let mut members = serve.members.lock();
			let mut changed = false;
			for (id, groups, steering) in &changes {
				let next = steering.filter(|_| groups.as_ref().is_some_and(|groups| groups.contains(&serve.key)));
				if members.ranges.get(id).copied() != next {
					members.set(*id, next);
					changed = true;
				}
			}
			if changed {
				members.publish();
			}
		}
	}

	/// Each live range whose start or end resolved since the last update, with them replaced
	/// by the groups they resolved to: a range resolves once, so an update that leaves it live
	/// never looks a time start up again in newer groups, here or on a relay's copies, and its
	/// start names the group it resolved to for the read cursor's floor. A live join stays as
	/// asked (see [`due`]). A start reaching back to the oldest group held
	/// stays as it was, since an absolute start would turn it into a floor the subscriber never
	/// named.
	///
	/// Only the ranges still waiting on a start, or on an end a group passed, are asked (see
	/// [`due`]), once for the batch, and each is let go once its anchors settle: this costs
	/// the ranges still waiting rather than every range.
	fn pin(&mut self) -> Vec<(u64, crate::track::Range)> {
		use crate::track::Range;
		let Some(latest) = self.track.latest_key() else {
			return Vec::new();
		};
		let mut pins = Vec::new();
		let asked = self.unpinned.due(latest);
		let resolved = self.track.resolved_keys(asked.iter().copied());
		for (id, resolved) in asked.into_iter().zip(resolved) {
			let Some(range) = self.requested.ranges.get(&id).copied() else {
				self.unpinned.remove(id);
				continue;
			};
			let Some(resolved) = resolved else {
				continue;
			};
			let start = match resolved.floored {
				true => crate::track::Start::Time(resolved.start),
				false => range.start,
			};
			// An end resolves once it settles; until then it stays as given. One settled at
			// group 0 holds nothing.
			let pinned = match (range.end, resolved.end) {
				(Some(_), Some(end)) => match end.checked_sub(1) {
					Some(last) => Range {
						start,
						end: Some(last),
						..range
					},
					None => Range::EMPTY,
				},
				(end, _) => Range { start, end, ..range },
			};
			// The start settled; the end is due again once it may settle.
			let next = match resolved.end {
				Some(_) => None,
				None => due(&pinned, true),
			};
			self.unpinned.insert(id, next);
			if pinned != range {
				pins.push((id, pinned));
			}
		}
		pins
	}

	/// Before lite-07: restate every range, as an update there does. Returns whether it applied.
	fn replace_ranges(&mut self, ranges: Vec<(u64, lite::Range)>, legacy: Option<lite::Anchor>) -> bool {
		let (ids, ranges): (Vec<u64>, Vec<lite::Range>) = ranges.into_iter().unzip();
		let bounds = Bounds::new(&ranges, legacy);
		let model = bounds.groups();
		// Restated whole, so an absent start is placed afresh within the new max age rather
		// than retuned where the old one joined. A refusal leaves the model's ranges as they
		// were, so this side keeps them too.
		if let Err(err) = self.track.restate(model) {
			self.refused = Some(err);
			return false;
		}
		self.positions = (bounds.positions.iter())
			.map(|(index, position)| (ids[*index as usize], *position))
			.collect();
		self.stops = (bounds.stops.iter())
			.map(|(index, stop)| (ids[*index as usize], *stop))
			.collect();
		self.joining = (bounds.joining.iter())
			.map(|(index, max)| (ids[*index as usize], *max))
			.collect();
		self.requested = bounds.requested(ids);
		self.spanned_pending = self.requested.placed.keys().copied().collect();
		self.spanned_covered.clear();
		self.frames = bounds.frames;
		self.ctx.outcomes.set_stops(&self.frames.stops);
		true
	}

	/// Answer each range still waiting for its SUBSCRIBE_START once it resolves, or with no
	/// start once nothing can resolve it (`finished`). One that follows the live edge also
	/// waits until this hop knows the largest position, unless the track finished, after which
	/// nothing more tells it. Returns whether any was buffered. Waits for delivery to resolve,
	/// which [`Self::resolve`] does.
	fn report_started(
		&mut self,
		finished: bool,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		let Some(from) = self.answer.from() else {
			return Ok(false);
		};
		let Some(ranges) = self.answer.ranges() else {
			return Ok(false);
		};
		if ranges.waiting.is_empty() {
			return Ok(false);
		}
		let largest = self.settled_largest(finished, waiter);
		let ranges = self.answer.ranges().expect("lite-07");
		if finished {
			ranges.due.extend(ranges.waiting.keys().copied());
		} else {
			ranges.refresh(&mut self.track);
		}
		if largest != lite::Edge::Unknown {
			ranges.due.append(&mut ranges.edge);
		}
		// Placed only once some range may be answered: polling an upstream copy's feed can walk
		// every group it holds.
		if ranges.due.is_empty() && ranges.feed.is_empty() {
			return Ok(false);
		}
		let placer = self.placer(waiter);
		let ranges = self.answer.ranges().expect("lite-07");
		if !ranges.feed.is_empty() && !matches!(placer, Placer::Upstream(Poll::Pending)) {
			ranges.due.append(&mut ranges.feed);
		}
		if ranges.due.is_empty() {
			return Ok(false);
		}
		let ids = std::mem::take(&mut ranges.due);
		let resolved = self.track.resolved_keys(ids.iter().copied());
		let mut answers = Vec::new();
		let mut lowest = from;
		let mut rescan = false;
		for (id, resolved) in ids.into_iter().zip(resolved) {
			let asked = ranges.waiting[&id];
			ranges.edge.remove(&id);
			ranges.feed.remove(&id);
			if asked.live && largest == lite::Edge::Unknown {
				if resolved.is_some() {
					ranges.edge.insert(id);
				}
				continue;
			}
			let start = match resolved {
				Some(resolved) => {
					let delivery = DeliveryStart::Started(from);
					let Poll::Ready(start) =
						asked.start(&mut self.track, placer, &resolved, delivery, finished, waiter)
					else {
						ranges.feed.insert(id);
						continue;
					};
					if let Some(start) = start {
						rescan |= start < from;
						if !asked.history() {
							lowest = lowest.min(start);
						}
					}
					start
				}
				None if finished => None,
				None => continue,
			};
			answers.push(lite::SubscribeStart { id, start, largest });
		}
		let reported = !answers.is_empty();
		for start in answers {
			self.buffer_start(start, writer)?;
		}
		if let Some(ranges) = self.answer.ranges() {
			ranges.delivery.lower(lowest);
		}
		if rescan {
			self.track.rescan_drops();
		}
		Ok(reported)
	}

	/// Apply `update`, replacing every range with fresh Range IDs, as an update before
	/// lite-07 does.
	#[cfg(test)]
	fn replace(&mut self, update: lite::SubscribeUpdate<Vec<lite::Range>>) {
		let next = self.requested.next().max(self.initial);
		let added = (next..).zip(update.ranges.iter().copied()).collect();
		let ranges = match self.ctx.version.has_ranges() {
			true => lite::Applied::Edit {
				retired: self.requested.ranges.keys().copied().collect(),
				added,
				retuned: Vec::new(),
			},
			false => lite::Applied::Replace(added),
		};
		self.update(update.with_ranges(ranges));
	}

	/// Apply [`Self::floor`] and [`Self::cap`] to the read cursor.
	fn move_cursor(&mut self) {
		self.track.set_range((Bound::Included(self.floor), self.cap));
	}

	/// Raise the read cursor's floor to `start`, keeping any higher floor already set.
	fn raise_floor(&mut self, start: u64) {
		if start > self.floor {
			self.floor = start;
			self.move_cursor();
		}
	}

	/// Serve until the live edge reaches the track's boundary.
	#[cfg(test)]
	fn poll(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		while ready!(self.poll_step(writer, waiter))?.is_continue() {}
		writer.poll_flush(waiter)
	}

	/// Serve one ready group (`Continue`), or `Break` once the live edge
	/// reaches the track's boundary before lite-07, which then keeps the stream open for
	/// updates. Returning per item lets the caller watch the requester while work stays ready.
	fn poll_step(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		// Deliver the buffered range messages before selecting more work.
		ready!(writer.poll_flush(waiter))?;

		// Drive the in-flight group machines first, so a retune moves their streams before the
		// group waiting for credit ranks against them; completions just retire.
		let mut running = self.children.len();
		let _ = self.children.poll(waiter);
		// The group waiting for stream credit joins the others once it has one, or fails
		// without one, and the cursor fills its place.
		// One that moved where it ranks, aging out of a range, is ranked anew against the cache
		// before it may take credit.
		self.rerank(waiter);
		let polled = self
			.opening
			.as_mut()
			.filter(|_| self.cursor.can_open())
			.map(|opening| opening.poll_open(&mut self.ctx.session, self.ctx.group.as_ref(), waiter));
		if let Some(Poll::Ready(res)) = polled {
			// The track side takes groups again.
			Idle::disarm(&mut self.idle);
			let mut opening = self.opening.take().expect("polled above");
			self.track.hold(None);
			match res {
				Ok(()) => {
					self.children.push(opening);
					running += 1;
					let _ = self.children.poll(waiter);
				}
				Err(err) => opening.settle_failed(&err),
			}
		}
		// A retired machine releases its group; wake the track side when a waiting open's
		// rank may now preempt or when the track side parked waiting on children to drain.
		if self.children.len() < running && (self.opening.is_some() || self.waited_on_children) {
			Idle::disarm(&mut self.idle);
		}
		// A group whose header does not fit this peer's varint wrote nothing. The
		// reset is on a stream the subscriber never tied to this subscription, so
		// forward it here or the reader waits forever.
		if let Some(err) = self.ctx.take_unencodable().or_else(|| self.refused.take()) {
			return Poll::Ready(Err(err));
		}

		// The starts inside a whole group's span went out with its GROUP_END, so the end of the
		// track names none of them.
		let whole = std::mem::take(&mut *self.ctx.outcomes.whole.lock().unwrap());
		if !whole.is_empty() {
			for span in whole {
				self.mark_served(span);
			}
			if self.peer_fin && self.bounded {
				Idle::disarm(&mut self.idle);
			}
		}
		// A reset may have cut a GROUP_END after its header arrived, so the starts it told go
		// out again as a skip, even one dropped before the group finished: its readers ended
		// already, and the producer did declare it empty.
		let cut = std::mem::take(&mut *self.ctx.outcomes.cut.lock().unwrap());
		if !cut.is_empty() && self.answer.emits_range() {
			for inner in cut {
				self.track.record_mut().tell(inner.clone(), Report::Final);
				self.buffer_hole(inner, Hole::Skip, writer)?;
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if self.skip_unended(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// One per step, each once the last one flushed: a start lowered over a long history owes a
		// drop per run, which the subscriber's credit paces rather than a backlog buffered at once.
		if let Some(range) = self.history.pop_front() {
			self.buffer_hole(range.clone(), Hole::Drop, writer)?;
			// Final only once sent: until then a fold under cache debt must not settle it, or an
			// update judging it again could not take it back.
			self.track.record_mut().tell(range, Report::Final);
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if self.name_owed(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		let dropped = std::mem::take(&mut *self.ctx.outcomes.dropped.lock().unwrap());
		if !dropped.is_empty() {
			// Each was served, so its record says so already, and the drop is final: nothing
			// is served or dropped over it again. The rest of its span is told with it, so the
			// end of the track names none of those starts again.
			for (span, failed) in dropped {
				if self.answer.emits_range() {
					let record = self.track.record_mut();
					for gap in record.untold(span.clone()).iter() {
						record.tell(gap.clone(), Report::Final);
					}
				}
				let hole = match failed {
					GroupDrop::Verdict(hole) => hole,
					GroupDrop::Unjudged(budget) => {
						if let Answer::Ranges(Ranges {
							delivery: Delivery::Unresolved { .. } | Delivery::Withheld { .. },
							held_narrowest,
							..
						}) = &mut self.answer
						{
							*held_narrowest = (*held_narrowest).min(budget);
							Hole::superseded()
						} else {
							Hole::stale(budget)
						}
					}
				};
				self.buffer_hole(span, hole, writer)?;
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Most wakes are a group machine's frame or the writer's credit. Nothing the track
		// side parked on fired then, so it would park again: skip it rather than lock the
		// shared track state every subscriber of the track reads through.
		if Idle::parked(&self.idle, (), waiter) {
			return Poll::Pending;
		}
		let mut idle = Idle::start(&mut self.idle, waiter);
		let polled = idle.with_waiter(|waiter| self.poll_track(writer, waiter));
		idle.finish(&mut self.idle, (), polled.is_pending());
		polled
	}

	/// The track side of [`Self::poll_step`]: forward drops, resolve the start, and take the
	/// next group or boundary. Every wait here parks on the track subscriber.
	fn poll_track(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		self.waited_on_children = false;
		// Before any group is read, so none is judged by its max as the latest group alone.
		if !self.joining.is_empty() {
			self.keep_joined();
		}
		// A range placed since the groups in flight were ranked moves them at once, not on the
		// next edit: a live join waiting on its upstream's answer covered every group up to its
		// end meanwhile, and a stream backpressure stretches would keep its urgent rank.
		if !self.unplaced.is_empty() && self.track.placements() != self.placements {
			self.recover(Vec::new());
		}
		let forwarded = self.poll_forward_drop(true, writer, waiter)?;
		// Here too, as a group waiting for stream credit holds back the read that reports it.
		if let Some(err) = self.track.exceeded() {
			return Poll::Ready(Err(err));
		}
		if self.skip_spanned(writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// Before the report reads them, so one placed any later in this step shows below.
		let placed = (self.answer.waiting() > 0).then(|| self.track.placements());
		if self.report_started(false, writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if forwarded && self.answer.is_unresolved() {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Delivery resolves once the source says where its feed starts, or on lite-07 once one of
		// the SUBSCRIBE's ranges is placed. Lite-05/06 hold their first group until then; lite-07
		// serves its groups meanwhile, so a range waiting on its start holds back no other's.
		let unresolved = match &self.answer {
			Answer::Single(Single::Waiting { first: Some(_), .. }) => Some(true),
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: Some(_), .. },
				..
			}) => Some(false),
			_ => None,
		};
		if let Some(holding) = unresolved {
			// A pre-06 join that named no group is at the latest group: only a start the source
			// declared reaches below its first, not a fill of history this hop owes some reader.
			let polled = match self.requested.start().is_none() && !self.ctx.version.resolves_start() {
				true => self.track.poll_declared_start(waiter),
				false => self.track.poll_start(waiter),
			};
			let source = match polled {
				Poll::Ready(source) => Some(source),
				// Delivery starts at the floor, at or below where any range still unplaced starts,
				// so its answer later is never raised past its own start.
				Poll::Pending if self.places_any(waiter) => Some(Some(self.floor)),
				Poll::Pending => None,
			};
			match source {
				Some(source) => {
					self.start(source, writer)?;
					return Poll::Ready(Ok(ControlFlow::Continue(())));
				}
				None if holding => return Poll::Pending,
				None => {}
			}
		}
		if matches!(
			self.answer,
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: None, .. },
				..
			})
		) && self.resolve_empty(writer, waiter)?
		{
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// One cursor drives the whole subscription: poll the cap-aware arrival read.
		self.ctx.steer_current();
		let emit_boundary = self.answer.emits_range() && !self.end_sent;
		// A group waiting for credit it cannot make room for must not hold back one that could:
		// the group ranked highest by the policy it would go out at now takes its place if it
		// outranks it, and the waiting one goes back to the cache unread. Nothing ranked lower
		// is handed out, so none holds back one ranked higher: the backlog waits in the cache,
		// which ages and evicts it. Behind a group that can make room, it waits there too.
		let admit = self.stuck();
		let polled = poll_recv_next(&mut self.track, admit, emit_boundary, waiter);
		// A boundary or a skipped group leaves the next contender unexamined. Complete
		// the pass only on an empty read or when we actually take the new group.
		if polled.is_pending() {
			if admit == Admit::Best {
				self.gave_way = false;
			}
			let reranked = self.cursor.take_rerank();
			if reranked || forwarded {
				return Poll::Ready(Ok(ControlFlow::Continue(())));
			}
		}
		if let Poll::Ready(res) = polled {
			let recv = match res {
				Ok(recv) => recv,
				// A finished track owed history it could not recover: the groups in flight are whole,
				// so they drain as they do at a clean end, and the same error is read again after.
				Err(err) if self.track.lost_history(&err) && (!self.children.is_empty() || self.opening.is_some()) => {
					self.waited_on_children = !self.children.is_empty();
					return Poll::Pending;
				}
				Err(err) => return Poll::Ready(Err(err)),
			};
			match recv {
				Recv::Group(group) => {
					// Never a second stream for a key this subscription already accounted
					// for (served or dropped, stale or not): a group re-created after its DROP,
					// or handed out again by a route the front switched to, stays dropped, since
					// the subscriber settled it for good.
					let key = group.start;
					if self.answer.emits_range() && self.track.record_mut().told(key) {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					let Some(group) = position_group(group, &self.frames, !self.ctx.version.has_ranges()) else {
						// Its head is gone with nothing upstream to fetch it from, and this
						// subscriber didn't ask for a partial group. Skip it rather than open
						// a stream that can only be reset; the next servable group resolves
						// the start.
						tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "skipping group with a missing head");
						let hole = Hole::Drop;
						match self.answer.is_unresolved() {
							true => self.hold_hole(key..key + 1, hole),
							false => {
								self.drop_range(key..key + 1, &hole, writer)?;
							}
						}
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					};
					match &mut self.answer {
						Answer::Single(Single::Waiting { first, .. }) => {
							debug_assert!(first.is_none(), "a held group is resolved before the next");
							*first = Some(group);
						}
						Answer::Ranges(Ranges {
							delivery: Delivery::Unresolved { served, .. },
							..
						}) => {
							*served = Some(served.map_or(key, |served| served.min(key)));
							self.serve(group);
						}
						// A group a wider budget re-offers below the start starts delivery there.
						_ => {
							if self.drop_floor().is_some() {
								self.lower_from(key);
							}
							self.serve(group);
						}
					}
				}
				Recv::Boundary(mut end) => {
					// The track declared its exclusive final key. Forward it now,
					// even if trailing groups (below it) are still in flight, then
					// keep serving them until the live edge reaches the boundary.
					self.end_sent = true;
					// Lite-05/06 carry the name's datagrams on this subscription, keyed in the
					// groups' space: the end covers the highest datagram sent, everything above
					// the stream's own end is dropped, and no later datagram is sent. Keys below
					// that end stay open, since the stream's groups may be in flight.
					if let Some(datagrams) = self.datagrams.take() {
						let (combined, span) = datagrams.settle(end.group);
						end.group = combined;
						if let Some(span) = span {
							let hole = Hole::Drop;
							match self.answer.is_unresolved() {
								true => self.hold_hole(span, hole),
								false => {
									self.drop_range(span, &hole, writer)?;
								}
							}
						}
					}
					match &mut self.answer {
						Answer::Single(Single::Waiting { held_end, .. }) => *held_end = Some(end),
						_ => writer.buffer(&lite::SubscribeResponse::End(end))?,
					}
				}
				Recv::Finished => {
					let reranked = self.cursor.take_rerank();
					// A group waiting for credit is still in flight too. One whose open this pass
					// skipped to re-rank it gets that open now, since nothing is left to outrank it.
					if !self.children.is_empty() || self.opening.is_some() {
						if reranked || forwarded {
							return Poll::Ready(Ok(ControlFlow::Continue(())));
						}
						self.waited_on_children = !self.children.is_empty();
						return Poll::Pending;
					}
					// A verdict the read reached on its way to the end, such as a skip a copy it let
					// go of declared, goes out first: it is already answered, so no upstream wait
					// holds it back, and the drops below name not found only what is left.
					if self.poll_forward_drop(false, writer, waiter)? {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					// An empty track's SUBSCRIBE_END at 0 answers every range on its own.
					// A relay waiting for an upstream START here would never see one.
					let end = if self.ctx.version.keeps_subscribe_open() {
						self.track.poll_finished(&kio::Waiter::noop()).map_ok(final_key)
					} else {
						Poll::Pending
					};
					if self.answer.is_unresolved()
						&& let Poll::Ready(Ok(0)) = end
					{
						self.answer_empty();
					}
					// A relay's copy places a range only as its upstream would, so one its upstream
					// has yet to answer may start below every group held: nothing it owes is final
					// until then.
					if !matches!(end, Poll::Ready(Ok(0))) && self.awaits_upstream(waiter) {
						return match forwarded {
							true => Poll::Ready(Ok(ControlFlow::Continue(()))),
							false => Poll::Pending,
						};
					}
					// Lite-07 sends no FIN to say nothing was served, so name the start
					// before accounting for all unserved groups below a nonempty end.
					let mut answered = false;
					if self.answer.is_unresolved()
						&& let Poll::Ready(Ok(fin)) = end
					{
						self.resolve_held(self.floor, Some(fin), writer)?;
						answered = true;
					}
					// Nothing arrives to resolve a range still waiting on the live feed.
					let started = self.report_started(true, writer, waiter)?;
					let dropped = self.drop_unserved(writer)? || answered || started;
					if !self.ctx.version.keeps_subscribe_open() {
						// No group arrived to resolve the start, so the end goes out alone: nothing
						// was served.
						if let Answer::Single(Single::Waiting { held_end, .. }) = &mut self.answer
							&& let Some(end) = held_end.take()
						{
							writer.buffer(&lite::SubscribeResponse::End(end))?;
						}
						return Poll::Ready(Ok(ControlFlow::Break(())));
					}
					// Lite-07 leaves the stream open past SUBSCRIBE_END until the subscriber FINs:
					// once the subscriber has FINed (either upfront in one-shot mode or now), close
					// cleanly after any remaining drops flush.
					if !dropped {
						let watching_unended =
							!self.unended.is_empty() || !self.ctx.outcomes.unended.lock().unwrap().is_empty();
						if self.peer_fin && !watching_unended {
							return Poll::Ready(Ok(ControlFlow::Break(())));
						}
						return match forwarded {
							true => Poll::Ready(Ok(ControlFlow::Continue(()))),
							false => Poll::Pending,
						};
					}
				}
			}
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}

		// Receiving can queue a stale skip after the poll above found nothing, without a wake.
		// Its probe just judged the live edge, so this only collects what it queued.
		if self.poll_forward_drop(false, writer, waiter)? {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// Nor does it wake for a range it placed itself, such as a time start a route change raised
		// over groups already accounted for: answer that one now.
		if placed.is_some_and(|placed| placed != self.track.placements()) {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// A subscription none of whose groups can be served has no group to resolve
		// its start: answer it now, with the drops held for that start, so the subscriber
		// learns every group's fate without a FIN.
		if self.unservable() {
			self.resolve_held(self.floor, Some(self.floor), writer)?;
			// No group can resolve a range still waiting either, though one with no end still
			// waits to learn the live edge.
			self.report_started(self.bounded, writer, waiter)?;
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// An open track may have only drops. Once the feed and edge are known, name
		// them after a proven start, without waiting for a group that may never come.
		let held = match &self.answer {
			Answer::Single(Single::Waiting {
				first: None, skipped, ..
			})
			| Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served: None, skipped },
				..
			}) => !skipped.is_empty(),
			_ => false,
		};
		if held
			&& let Poll::Ready(source) = self.track.poll_start(waiter)
			&& self.largest(waiter) != lite::Edge::Unknown
		{
			// A copy placing each range upstream can vouch for history below its feed.
			let floor = if self.per_range(waiter) {
				self.floor
			} else {
				source.unwrap_or(self.floor)
			};
			if self.resolve_held(floor, None, writer)? {
				return Poll::Ready(Ok(ControlFlow::Continue(())));
			}
		}
		// One-shot bounded SUBSCRIBE (subscriber already FINed): close cleanly once every
		// range is answered, every group stream has drained, and every group is accounted for.
		if self.peer_fin && self.bounded {
			if !self.children.is_empty() {
				self.waited_on_children = true;
			} else if self.opening.is_none()
				&& self.answer.waiting() == 0
				&& matches!(
					self.answer,
					Answer::Ranges(Ranges {
						delivery: Delivery::Answered { .. },
						..
					})
				) && self.track.told_covered(self.floor)
			{
				return Poll::Ready(Ok(ControlFlow::Break(())));
			}
		}
		Poll::Pending
	}

	/// Lite-07: whether a range still waiting has yet to be placed by this relay copy's
	/// upstream, which answers every range once the track ends. Registers `waiter` for the
	/// copy's placements.
	fn awaits_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		if !self.per_range(waiter) {
			return false;
		}
		let Some(ranges) = self.answer.ranges() else {
			return false;
		};
		if ranges.waiting.is_empty() || self.track.poll_start(waiter).is_ready() {
			return false;
		}
		// Register before checking: the read may have placed another range since report_started.
		if ranges.delivery.from().is_some() {
			ranges.refresh(&mut self.track);
			if !ranges.due.is_empty() {
				waiter.waker().wake_by_ref();
				return true;
			}
			return ranges.waiting.len() > ranges.edge.len() + ranges.feed.len();
		}
		self.track
			.resolved_keys(ranges.waiting.keys().copied())
			.iter()
			.any(Option::is_none)
	}

	/// Lite-07, on a track that ended before its first group: its SUBSCRIBE_END at group 0
	/// answers every range, so none waits for a start, and nothing given up is owed.
	fn answer_empty(&mut self) {
		let Some(ranges) = self.answer.ranges() else {
			return;
		};
		ranges.waiting.clear();
		ranges.edge.clear();
		ranges.feed.clear();
		ranges.due.clear();
		ranges.oldest = 0;
		ranges.delivery = Delivery::Answered { from: 0 };
	}

	/// Whether a subscription still unanswered has given up every group its ranges name: a
	/// bounded one, or one whose ranges are all empty.
	fn unservable(&mut self) -> bool {
		let Answer::Ranges(Ranges {
			delivery: Delivery::Unresolved { served: None, skipped },
			..
		}) = &self.answer
		else {
			return false;
		};
		(self.bounded || self.requested.end() == Some(0))
			&& self.opening.is_none()
			&& self.track.covered(self.floor, skipped)
	}

	/// Hold `groups` given up as `hole` until delivery resolves, which names them then.
	fn hold_hole(&mut self, groups: Range<u64>, hole: Hole) {
		let asked = self.track.subscription().narrowest();
		match &mut self.answer {
			Answer::Single(Single::Waiting { skipped, .. }) => skipped.insert(groups, hole),
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped, .. },
				held_narrowest,
				..
			}) => {
				*held_narrowest = (*held_narrowest).min(asked);
				skipped.insert(groups, hole);
			}
			_ => unreachable!("held only while delivery is unresolved"),
		}
	}

	/// Lite-05+ names a key as soon as this cursor gives it up; whether the step went to it.
	/// Before SUBSCRIBE_START there is no owed range yet, so the eventual start accounts
	/// for it instead, including ranges skipped while finding the first servable group.
	/// Without `probe`, only collects runs a read already gave up; see
	/// [`track::Subscriber::poll_queued_drop`].
	///
	/// Only a run that goes out on the wire takes the step, which the subscriber's credit paces.
	/// Runs held for the start or withheld below it cost the wire nothing, so they are taken in
	/// bulk and leave the step to the group read once none is left, unless [`QUIET_RUNS`] of
	/// them used it up: a lite-05/06 live join reads from group 0, and over a key-sparse track
	/// (a lite-07 publisher's timestamp keys) every group and every gap below the join is a run
	/// of its own, which one step each would hold the first group behind, resolving the start
	/// below history the read has yet to pass, and then starve the live groups.
	fn poll_forward_drop(
		&mut self,
		probe: bool,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() {
			return Ok(false);
		}
		if probe && self.name_track_start(writer)? {
			return Ok(true);
		}
		let mut taken = false;
		for _ in 0..QUIET_RUNS {
			// The live edge is judged once a step; the rest are what that judgement gave up.
			let judged = probe && !taken;
			let polled = match judged {
				true => self.track.poll_drop(waiter),
				false => self.track.poll_queued_drop(waiter),
			};
			let Poll::Ready((mut range, hole)) = polled else {
				// Every drop so far went out, so what bound them caps no later one.
				if let Answer::Ranges(ranges) = &mut self.answer
					&& judged && matches!(ranges.delivery, Delivery::Answered { .. })
				{
					ranges.held_narrowest = Duration::MAX;
				}
				return Ok(false);
			};
			taken = true;
			// Below where delivery starts, only a final run reaching up to it is named, as
			// [`Self::name_skipped`] names it at the join: one learned after the start resolved
			// still tells the subscriber the start's group has nothing before it. The rest stays
			// untold until a start lowered to it owes it, a stale one too, which a wider budget
			// may still serve.
			if let Some(floor) = self.drop_floor()
				&& range.start < floor
				&& (range.end < floor || hole.stale_budget().is_some())
			{
				self.track.untell(range.start..range.end.min(floor));
				range.start = floor.min(range.end);
			}
			// A later update cannot attach a verdict to a group given up without a finite Max Age.
			let hole = if self.ctx.version.has_ranges()
				&& matches!(hole, Hole::Old { max_age: None, .. })
				&& crate::track::max_of(self.track.subscription().narrowest()).is_none()
			{
				Hole::Drop
			} else {
				hole
			};
			match self.answer.is_unresolved() {
				_ if range.is_empty() => {}
				true => self.hold_hole(range, hole),
				false => {
					if self.forward_range(range, hole, writer)? {
						return Ok(true);
					}
				}
			}
		}
		Ok(taken)
	}

	/// Lite-07: skip the starts inside the span of each group whose stream failed before its
	/// GROUP_END but still accounts for it, once the group finishes whole: no other group starts
	/// inside its span, and the cache's hole walk passes over it, so nothing else would name them.
	/// Only the starts nothing named yet. Returns whether any was buffered.
	fn skip_unended(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		self.unended.append(&mut self.ctx.outcomes.unended.lock().unwrap());
		let mut skipped = false;
		let mut settled = false;
		let mut i = 0;
		while let Some((key, watch)) = self.unended.get(i) {
			let Poll::Ready(end) = watch.poll_end(waiter) else {
				i += 1;
				continue;
			};
			let key = *key;
			self.unended.swap_remove(i);
			settled = true;
			if let Some(end) = end
				&& key + 1 < end
			{
				skipped |= self.drop_range(key + 1..end, &Hole::Skip, writer)?;
			}
		}
		if settled {
			Idle::disarm(&mut self.idle);
		}
		Ok(skipped)
	}

	/// Lite-07: skip the starts a range placed at a position names strictly inside the span of a
	/// group held whole that no whole range covers. No GROUP_END on this subscription tells them,
	/// and the cache's hole walk passes over the span, so nothing else would: the range's
	/// SUBSCRIBE_START, and a one-shot SUBSCRIBE's close, would wait for the track to end.
	/// Registers `waiter` on an open candidate group's outcome so finishing it whole wakes this
	/// poll without a track-level write. Returns whether any was buffered.
	fn skip_spanned(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || self.spanned_pending.is_empty() {
			return Ok(false);
		}
		let pending = std::mem::take(&mut self.spanned_pending);
		let mut skipped = false;
		for id in pending {
			let Some(&at) = self.requested.placed.get(&id) else {
				continue;
			};
			let Some(span) = self.track.poll_whole_around(at, waiter) else {
				self.spanned_pending.insert(id);
				continue;
			};
			// A range covering the group whole tells these starts with its GROUP_END;
			// a frame-limited slice ends with bare FIN and no GROUP_END.
			if self.track.holds_group(span.start) && end_of(&self.frames.stops, span.start).is_none() {
				self.spanned_covered.insert(id);
				continue;
			}
			let last = self.requested.ranges.get(&id).and_then(|range| range.end);
			let end = last.map_or(span.end, |last| span.end.min(last.saturating_add(1)));
			skipped |= self.drop_range(at..end, &Hole::Skip, writer)?;
		}
		Ok(skipped)
	}

	/// On lite-07, once delivery resolved at `from`, name what the wire has yet to hear of
	/// `[0, from)` when the track skipped all of it, as [`Self::name_skipped`] does at the join.
	/// A relay learns that skip from its upstream's subscribe stream, which can land after the
	/// first group's own stream resolved the join, and the cursor never yields it, since a join
	/// placed there starts its window at `from`. The skip is final, so naming it late contradicts
	/// nothing. Returns whether any was buffered.
	fn name_track_start(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		let Some(from) = self
			.answer
			.from()
			.filter(|from| *from > 0 && self.ctx.version.has_skip())
		else {
			return Ok(false);
		};
		// The record first, which is local: once named, nothing below `from` is left untold, and only
		// then the track's runs, under its lock.
		if self.track.record().first_untold(0..from).is_none() || self.track.skipped_below(from) != from {
			return Ok(false);
		}
		while let Some(gap) = self.track.record().first_untold(0..from) {
			self.forward_range(gap, Hole::Skip, writer)?;
		}
		Ok(true)
	}

	/// Record `groups` as served, for [`Self::drop_unserved`]: a group's own start, or the
	/// span a whole group's GROUP_END accounted for.
	fn mark_served(&mut self, groups: Range<u64>) {
		if self.answer.emits_range() {
			self.track.record_mut().tell(groups, Report::Final);
		}
	}

	/// Forward a verdict the cursor reached on `range`, which its record already took in, so
	/// nothing went out over it. A drop takes in the rest of a whole group's span it reaches
	/// into. Returns whether any was buffered.
	fn forward_range(
		&mut self,
		range: Range<u64>,
		hole: Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || range.is_empty() {
			return Ok(false);
		}
		let range = match hole == Hole::Skip {
			true => range,
			false => range.start..self.track.span_end(range.end),
		};
		self.track.record_mut().tell(range.clone(), Report::Final);
		self.buffer_hole(range, hole, writer)?;
		Ok(true)
	}

	/// Give up, as `hole` says, whatever part of `range` this subscription has not been
	/// served or given up yet. Returns whether any was buffered.
	fn drop_range(
		&mut self,
		range: Range<u64>,
		hole: &Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() || range.is_empty() {
			return Ok(false);
		}
		let gaps = self.track.record_mut().untold(range);
		for gap in gaps.iter() {
			self.track.record_mut().tell(gap.clone(), Report::Final);
			self.buffer_hole(gap.clone(), hole.clone(), writer)?;
		}
		Ok(!gaps.is_empty())
	}

	/// The message naming `groups` given up as `hole` (see [`lite::SubscribeResponse::given_up`]).
	/// An `OLD` drop with no verdict of its own names the narrowest `Max Age` its live ranges
	/// ask, and asked as each held drop was given up (see [`Ranges::held_narrowest`]), so only a reader no
	/// wider settles on it.
	fn hole(&self, groups: std::ops::Range<u64>, hole: &Hole) -> lite::SubscribeResponse {
		let unjudged = if matches!(hole, Hole::Old { max_age: None, .. }) {
			let held = match &self.answer {
				Answer::Ranges(ranges) => ranges.held_narrowest,
				_ => Duration::MAX,
			};
			crate::track::max_of(self.track.subscription().narrowest().min(held))
		} else {
			None
		};
		lite::SubscribeResponse::given_up(groups, hole, unjudged, self.ctx.version)
	}

	/// Send `groups` given up as `hole`, or hold it until a lite-07 subscription's first
	/// SUBSCRIBE_START.
	fn buffer_hole(
		&mut self,
		groups: Range<u64>,
		hole: Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		match &mut self.answer {
			// A group served before delivery resolved, whose stream failed: the start names it.
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { skipped: held, .. } | Delivery::Withheld { held, .. },
				held_narrowest,
				..
			}) => {
				let asked = self.track.subscription().narrowest();
				*held_narrowest = (*held_narrowest).min(asked);
				held.insert(groups, hole);
			}
			_ => writer.buffer(&self.hole(groups, &hole))?,
		}
		Ok(())
	}

	/// Send a lite-07 range's SUBSCRIBE_START, then whatever was withheld for the first one.
	fn buffer_start(
		&mut self,
		start: lite::SubscribeStart,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		writer.buffer(&lite::SubscribeResponse::Start(start.clone()))?;
		let Some(ranges) = self.answer.ranges() else {
			return Ok(());
		};
		if let Some(at) = start.start {
			ranges.earliest = Some(ranges.earliest.map_or(at, |first| first.min(at)));
		}
		ranges.retire(start.id);
		let held = match &mut ranges.delivery {
			Delivery::Withheld { from, held } => {
				let held = std::mem::take(held);
				ranges.delivery = Delivery::Answered { from: *from };
				held
			}
			_ => return Ok(()),
		};
		// Empty while delivery resolves, whose own held drops go out after its starts.
		if held.is_empty() {
			return Ok(());
		}
		for (groups, hole) in held {
			writer.buffer(&self.hole(groups, &hole))?;
		}
		Ok(())
	}

	/// Name every key from the start to the end that this subscription never got. The
	/// track has ended, so none of them will be served now: groups the cursor passed over
	/// (stale, or missing their head), and gaps the publisher never declared skipped.
	///
	/// Returns whether any drop was buffered.
	fn drop_unserved(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		let Some(start) = self.answer.from() else {
			// Without a SUBSCRIBE_START the subscriber owes itself no group (see
			// `SubStream::owed`), so there is nothing to drop.
			return Ok(false);
		};
		let Poll::Ready(Ok(fin)) = self.track.poll_finished(&kio::Waiter::noop()) else {
			// A track closed without a final key sent no SUBSCRIBE_END, so the subscriber
			// owes itself no range either.
			return Ok(false);
		};
		// A cap below the end bounds what the subscriber is owed, as on its side.
		let fin = final_key(fin);
		// Only the groups the ranges name: one between disjoint ranges is not owed, and
		// naming it would keep a later update widening over it from delivering it.
		let end = self.track.subscription().end().map_or(fin, |end| end.min(fin));
		// A key the publisher declared skipped went out as a skip already; one it never
		// declared might have existed, so it is not found.
		let hole = Hole::Drop;
		let mut dropped = false;
		let start = self
			.answer
			.ranges()
			.and_then(|ranges| ranges.earliest)
			.map_or(start, |first| start.min(first));
		for run in self.track.runs_in_range(start, end) {
			dropped |= self.drop_range(run, &hole, writer)?;
		}
		Ok(dropped)
	}
}

impl TrackRun {
	/// Where each of the SUBSCRIBE's ranges still waiting for its answer starts once delivery
	/// starts at `start`, by Range ID: `None` for one with no group there, and absent for one
	/// still waiting to resolve, whose answer [`Self::report_started`] sends once it does.
	fn starts(&mut self, start: u64, ids: impl std::ops::RangeBounds<u64>) -> Vec<(u64, Option<u64>)> {
		let Some(ranges) = self.answer.ranges() else {
			return Vec::new();
		};
		let asked: Vec<_> = ranges.waiting.range(ids).map(|(&id, &asked)| (id, asked)).collect();
		let ids: Vec<u64> = asked.iter().map(|(id, _)| *id).collect();
		let resolved = self.track.resolved_keys(ids.iter().copied());
		let unresolved: Vec<u64> = (ids.iter().zip(&resolved))
			.filter(|(_, resolved)| resolved.is_none())
			.map(|(id, _)| *id)
			.collect();
		let mut waiting = unresolved
			.iter()
			.copied()
			.zip(self.track.waiting_keys(unresolved.iter().copied()));
		let waiter = kio::Waiter::noop();
		let placer = self.placer(&waiter);
		let mut starts = Vec::new();
		for ((id, asked), resolved) in asked.into_iter().zip(resolved) {
			let at = match resolved {
				// As a range an update adds starts (see [`Self::report_started`]).
				Some(resolved) => {
					let delivery = DeliveryStart::Resolving(start);
					match asked.start(&mut self.track, placer, &resolved, delivery, false, &waiter) {
						Poll::Ready(at) => at,
						Poll::Pending => continue,
					}
				}
				// A time start still waiting at or below the floor, as an update before the start
				// leaves one: whichever group contains it is out of range, so the range starts
				// where delivery does, the answer placing it would give.
				None => match waiting.find(|(key, _)| *key == id).and_then(|(_, waits)| waits) {
					Some((time, end)) if time <= self.floor => end.is_none_or(|end| end > start).then_some(start),
					_ => continue,
				},
			};
			starts.push((id, at));
		}
		starts
	}

	/// Lite-07: whether the track is a relay's copy that places each range only where its
	/// upstream would, from that upstream's answer for it or groups proving it, so a range it
	/// placed waits on no other. A copy that places ranges from whatever groups it holds, or a
	/// local track, waits for where its whole feed starts.
	fn per_range(&mut self, waiter: &kio::Waiter) -> bool {
		self.ctx.version.has_ranges() && self.track.places_as_upstream(waiter)
	}

	/// What places a range on the copy this run reads. Polls where a copy placing ranges as its
	/// upstream does (see [`Self::per_range`]) starts its feed, registering `waiter`.
	fn placer(&mut self, waiter: &kio::Waiter) -> Placer {
		match self.per_range(waiter) {
			true => Placer::Upstream(self.track.poll_start(waiter)),
			false if self.track.reads_source(waiter) => Placer::Source,
			false => Placer::Held,
		}
	}

	/// While the source has yet to say where its whole feed starts: whether a range still
	/// unanswered, one the SUBSCRIBE carried or an update added since, names a group the
	/// copy placed as its upstream answered (see [`Self::per_range`]), so [`Self::resolve`]
	/// answers it now rather than wait on a live join or older history upstream still places.
	/// Registers `waiter` for the copy's placements and the feed going live.
	fn places_any(&mut self, waiter: &kio::Waiter) -> bool {
		if !self.per_range(waiter) {
			return false;
		}
		let known = self.largest(waiter) != lite::Edge::Unknown;
		let Some(ranges) = self.answer.ranges() else {
			return false;
		};
		let asked: Vec<(u64, Unstarted)> = ranges.waiting().collect();
		let resolved = self.track.resolved_keys(asked.iter().map(|(id, _)| *id));
		(asked.iter().zip(resolved))
			.any(|((_, asked), resolved)| resolved.is_some_and(|resolved| resolved.floored) && (known || !asked.live))
	}

	/// What this hop knows of the track's largest position: only what its live feed says, so a
	/// relay's copy that its route has yet to answer with the edge knows nothing, whatever its
	/// cache holds (see [`track::Subscriber::knows_edge`]).
	/// A relay can hold just the first group of a backlog its source already answered past, so
	/// the source's largest says where the live feed is. Registers `waiter` for the feed going
	/// live.
	fn largest(&mut self, waiter: &kio::Waiter) -> lite::Edge {
		let Poll::Ready(live) = self.track.poll_live(waiter) else {
			return lite::Edge::Unknown;
		};
		if !self.track.knows_edge(waiter) {
			return lite::Edge::Unknown;
		}
		match live.max(self.track.peek_largest()) {
			Some(position) => lite::Edge::Largest(lite::Largest {
				position,
				ended: self.track.largest_finished(position),
			}),
			None => lite::Edge::Empty,
		}
	}

	/// [`Self::largest`], or once `finished` with the edge unknown, what this hop holds: nothing
	/// more arrives to tell it, so a range following the edge is answered with what it has.
	fn settled_largest(&mut self, finished: bool, waiter: &kio::Waiter) -> lite::Edge {
		match self.largest(waiter) {
			lite::Edge::Unknown if finished => match self.track.peek_largest() {
				Some(position) => lite::Edge::Largest(lite::Largest {
					position,
					ended: self.track.largest_finished(position),
				}),
				None => lite::Edge::Unknown,
			},
			edge => edge,
		}
	}

	/// Resolve delivery from the first group out, `source` being where the source's feed
	/// starts, raised to this cursor's floor; see [`track::Subscriber::delivery_start`]. Lite-05/06
	/// serve their held first group then; lite-07 already served its groups, and resolves from
	/// the lowest.
	///
	/// A relay caches groups in upstream arrival order, and a newer group's stream can
	/// beat an older one, so the first group here need not be the oldest the source
	/// serves.
	fn start(
		&mut self,
		source: Option<u64>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		// Before lite-07 a live join with a bounded budget owes nothing that budget does not still
		// read: it starts at the lowest group this read holds unread, never at where a relay's
		// copy started its feed, which may be long ago and would owe every drop above, two per
		// group on a key-sparse track (a lite-07 publisher's timestamp keys). A group arriving
		// below later still lowers the start as it is served (see [`Self::lower_from`]). An
		// unbounded join reads all the copy vouches for, so the feed start stands and the copy
		// fills what it evicted.
		let bounded = self.track.subscription().widest() != Duration::MAX;
		let source = source.filter(|_| !(bounded && self.live_join()));
		let (first, held, skipped) = match &mut self.answer {
			Answer::Single(Single::Waiting { first, skipped, .. }) => {
				let group = first.take().expect("a held group");
				(group.start, Some(group), &*skipped)
			}
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved {
					served: Some(served),
					skipped,
				},
				..
			}) => (*served, None, &*skipped),
			_ => unreachable!("a start resolves once, from a group"),
		};
		// A group given up, or held and not servable, cannot be where the feed starts.
		let start = self.track.delivery_start(track::Opening {
			first,
			source,
			given_up: skipped,
			serves: &|held| servable(held, &self.frames),
		});
		self.resolve(start, writer)?;
		let Some(group) = held else {
			return Ok(());
		};
		// SUBSCRIBE_START names where delivery starts. Groups already skipped between
		// the requested floor and this group are not served. A later group at or above an
		// explicit floor, still inside the subscriber's max age, is delivered, so the cursor
		// stays at that floor.
		//
		// A pre-06 subscription that named no group is the exception: those drafts define an
		// absent Group Start as the latest group, and the resolved start becomes the
		// floor. Lite-06 encodes a floor of group 0 as 0, which decodes as no named floor;
		// that 0 is group 0, so it is not pinned. Raised, not assigned: an update that
		// landed while the group was held may already have raised it past.
		if self.requested.start().is_none() && !self.ctx.version.resolves_start() {
			self.raise_floor(start);
		}
		self.serve(group);
		Ok(())
	}

	/// Resolve a start no group resolved: the lowest range start the cursor resolves, or
	/// the explicit pre-07 floor. Without either, wait unless the caller supplies a fallback.
	/// As in [`Self::start`], never start above a group lite-07 already served.
	fn resolve_held(
		&mut self,
		floor: u64,
		fallback: Option<u64>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<bool, Error> {
		// An update may have replaced every initial range before the first answer.
		let start = match self.ctx.version.has_ranges() {
			true => {
				let starts = self.starts(floor, ..);
				// An unplaced range could start below every one answered now.
				let partial = fallback.is_none() && starts.len() < self.answer.waiting();
				let first = starts.into_iter().filter_map(|(_, start)| start).min();
				first.map(|start| if partial { floor } else { start })
			}
			false => self.requested.start().map(|start| start.max(floor)),
		};
		let Some(start) = start.or(fallback) else {
			return Ok(false);
		};
		let served = match &self.answer {
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served, .. },
				..
			}) => *served,
			_ => None,
		};
		self.resolve(served.map_or(start, |served| served.min(start)), writer)?;
		Ok(true)
	}

	/// Lite-07, on a track known to have no group yet: answer each range starting at the oldest
	/// group at once, since every group the track produces is owed, so the subscriber learns
	/// the track is empty rather than wait on a group. A time start above the floor, or a live
	/// join, waits for a group to place it: a join on an empty track starts at the first group
	/// produced, which a lower one produced later does not precede. One at or below the floor
	/// starts where delivery does (see [`Self::starts`]). Returns whether any was answered.
	fn resolve_empty(
		&mut self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if self.answer.ranges().is_none_or(|ranges| ranges.oldest == 0) {
			return Ok(false);
		}
		// A track that ended before its first group is answered by its end alone.
		if self.largest(waiter) != lite::Edge::Empty || self.track.poll_finished(&kio::Waiter::noop()).is_ready() {
			return Ok(false);
		}
		let Some(ranges) = self.answer.ranges() else {
			return Ok(false);
		};
		let oldest: Vec<u64> = (ranges.waiting())
			.filter(|(_, asked)| asked.oldest)
			.map(|(id, _)| id)
			.collect();
		self.resolve(0, writer)?;
		for id in oldest {
			// Answered with delivery, or retired by nothing since: still waiting, it starts here.
			if self.answer.ranges().is_some_and(|ranges| ranges.asked(id).is_some()) {
				self.buffer_start(
					lite::SubscribeStart {
						id,
						start: Some(0),
						largest: lite::Edge::Empty,
					},
					writer,
				)?;
			}
		}
		Ok(true)
	}

	/// Resolve delivery at `start`, then name the groups given up above it while it was held
	/// back. Before lite-07 the one SUBSCRIBE_START answers the subscription. On lite-07 each
	/// range resolved there is answered now; one still waiting, or one following the live edge
	/// before this hop knows where it is, is answered later (see [`Self::report_started`]), and
	/// the drops given up meanwhile wait for the first answer. The only way out of an unresolved
	/// delivery, so no start leaves its held drops unsent.
	fn resolve(
		&mut self,
		start: u64,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		let skipped = match &mut self.answer {
			Answer::Single(single) => {
				let Single::Waiting {
					first,
					skipped,
					held_end,
				} = std::mem::replace(single, Single::Started(start))
				else {
					unreachable!("resolved once");
				};
				debug_assert!(first.is_none(), "a held group is taken before it resolves");
				// Only groups: the subscriber derives the start frame from its own request
				// (see `lite::SubscribeStart`).
				writer.buffer(&lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(start),
					largest: lite::Edge::Unknown,
				}))?;
				self.name_skipped(start, skipped, writer)?;
				// An end declared while this start was held follows it.
				if let Some(end) = held_end {
					writer.buffer(&lite::SubscribeResponse::End(end))?;
				}
				return Ok(());
			}
			Answer::Ranges(ranges) => {
				let held = Delivery::Withheld {
					from: start,
					held: RangeMap::new(),
				};
				match std::mem::replace(&mut ranges.delivery, held) {
					Delivery::Unresolved { skipped, .. } => skipped,
					_ => unreachable!("resolved once"),
				}
			}
			Answer::Legacy => unreachable!("lite-03/04 report no start"),
		};
		let largest = self.largest(&kio::Waiter::noop());
		let mut lowest = start;
		for (id, at) in self.starts(start, ..self.initial) {
			let asked = self
				.answer
				.ranges()
				.and_then(|ranges| ranges.asked(id))
				.expect("waiting");
			if asked.live && largest == lite::Edge::Unknown {
				continue;
			}
			// A range answered below where delivery starts, a live join placed there or one placed
			// as the source or upstream does, moves delivery down to it.
			if !asked.history() {
				lowest = at.map_or(lowest, |at| lowest.min(at));
			}
			self.buffer_start(lite::SubscribeStart { id, start: at, largest }, writer)?;
		}
		if let Some(ranges) = self.answer.ranges() {
			ranges.delivery.lower(lowest);
		}
		// A range an update added before this start is answered with it, before the drops
		// below, which a subscriber reads only once a range has started.
		self.report_started(false, writer, &kio::Waiter::noop())?;
		let from = self.answer.from().expect("resolved above");
		self.name_skipped(from, skipped, writer)?;
		Ok(())
	}

	/// Name the runs in `skipped`, given up before delivery resolved at `start`, as they would
	/// have been after it: the subscriber owes itself everything from the start, so a run given
	/// up above it is named, while below it nothing is owed. The final runs reaching up to it
	/// unbroken are named all the same, so a reader filling below the start (a relay whose reader
	/// reaches lower) learns nothing there exists. The rest, past a stale run, a group still held,
	/// or a key nothing gave up, stay untold: naming them would send every gap in the track's
	/// history, as a lite-06 track keyed by timestamp holds one per group. An update that asks
	/// below the start names them then, and a wider budget may still serve a stale one. On
	/// lite-07, whose ranges bound what a stale verdict was judged within, a run stale under the
	/// track's own freshness bound is final all the same, since no budget reaches past that bound:
	/// a relay reading from the oldest group would otherwise wait on it forever. Earlier drafts
	/// name a drop with no range, which a capped read could still serve, so they stop there.
	///
	/// On lite-07, a skip run from 0 ending where those runs reach is named with them though
	/// this subscription never scanned it: a live join placed at a track's first group starts its
	/// window there, below which the append skipped everything, and a reader tells the track's
	/// first packet only from that skip. Earlier drafts carry a skip as a drop, which proves
	/// nothing.
	fn name_skipped(
		&mut self,
		start: u64,
		mut skipped: RangeMap<u64, Hole>,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		let bound = self
			.ctx
			.version
			.has_ranges()
			.then(|| self.track.max_age_bound())
			.flatten();
		let final_stale = |budget: Duration| bound.is_some_and(|bound| budget >= bound);
		let mut reach = start;
		for (range, hole) in skipped.iter().rev() {
			if range.start >= reach {
				continue;
			}
			if range.end < reach || hole.stale_budget().is_some_and(|budget| !final_stale(budget)) {
				break;
			}
			reach = range.start;
		}
		if self.ctx.version.has_skip() && reach > 0 && self.track.skipped_below(reach) == reach {
			skipped.insert(0..reach, Hole::Skip);
			reach = 0;
		}
		// On lite-07, a subscription can also name disjoint history ranges below `reach` whose
		// groups were already given up before delivery resolved: forward their drops too so the
		// subscriber settles those ranges with the same verdict as a direct reader.
		let mut send = rangemap::RangeSet::new();
		send.insert(reach..u64::MAX);
		if self.ctx.version.has_ranges() && !skipped.is_empty() {
			// Before pinning, a bounded time range still names the requested time,
			// but its answer owes skips from the preceding End.
			let resolved = self.track.resolved_keys(self.requested.ranges.keys().copied());
			for (range, placed) in self.requested.ranges.values().zip(resolved) {
				let track::Start::Time(from) = range.start else {
					continue;
				};
				let from = placed
					.filter(|p| range.end.is_some() && p.floored)
					.map_or(from, |p| p.start);
				let to = range.end.map_or(u64::MAX, |end| end.saturating_add(1));
				if from < to {
					send.insert(from..to);
				}
			}
		}
		// Below reach they stay untold: a start lowered to them owes them (see
		// [`Self::lower_from`]), and otherwise only a rescan names them again.
		for (range, hole) in skipped.iter() {
			for below in send.gaps(range) {
				self.track.untell(below);
			}
			for part in send.overlapping(range) {
				let part = part.start.max(range.start)..part.end.min(range.end);
				self.forward_range(part, hole.clone(), writer)?;
			}
		}
		Ok(())
	}

	/// Open a group machine for `group`, which waits for stream credit. The cursor hands it
	/// out past a group already waiting only if it outranks that one, which gives way.
	fn serve(&mut self, group: group::Consumer) {
		let key = group.start;
		let frame_start = group.index();
		self.mark_served(key..key + 1);
		tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "serving group");
		self.give_way();
		self.open(group, frame_start);
	}

	/// Refresh the waiting rank before the open, even on a pass that would otherwise park.
	fn rerank(&mut self, waiter: &kio::Waiter) {
		if self.opening.as_mut().is_some_and(|opening| opening.poll_rank(waiter)) {
			self.cursor.rerank();
			Idle::disarm(&mut self.idle);
		}
	}

	/// What the cursor may read given whether the waiting group is stuck. A finished
	/// stream awaiting acknowledgement cannot be taken over, so it has no vote.
	fn stuck(&self) -> Admit {
		let held = self
			.children
			.iter()
			.filter(|serve| serve.serving())
			.map(|serve| serve.rank());
		self.cursor.admit(
			self.opening.as_ref().map(|serve| (serve.key, serve.rank())),
			held,
			self.gave_way || self.ctx.steer_seen.mixed,
		)
	}

	/// The live ranges covering the group at `key`, for the policy it goes out at; none when
	/// no range carries a policy of its own, so the subscription's applies.
	fn covering(&mut self, key: u64) -> Membership {
		let mut members = Membership::default();
		if !self.steerings.ranges.is_empty() {
			self.track
				.coverage(self.steerings.ranges.keys().copied(), |id, groups, unplaced| {
					if unplaced {
						// Older streams still need the transition from their earlier coverage.
						self.unplaced.entry(id).or_insert_with(|| groups.clone());
					}
					if groups.is_some_and(|groups| groups.contains(&key)) {
						members.set(id, self.steerings.ranges.get(&id).copied());
					}
				});
			members.publish();
		}
		members
	}

	/// Take the group waiting for stream credit out of line, for one that outranks it, and give
	/// it back to the cache unread: congestion never gives up a group a range still wants. The
	/// cursor hands it out again while it is cached and wanted, and its budget and the cache
	/// account for it as for any group never handed out. At most one group per subscription
	/// waits for credit.
	fn give_way(&mut self) {
		let Some(waiting) = self.cursor.take(&mut self.opening) else {
			return;
		};
		let key = waiting.key;
		tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "giving way to a higher-ranked group");
		self.gave_way = true;
		if self.answer.emits_range() {
			debug_assert!(!self.track.record().folded(key), "a held group stays above the fold");
			self.track.record_mut().untell(key..key + 1);
		}
		self.track.give_back(key);
		// Keep the reader counted until the cursor has taken back its pacing obligation.
		waiting.give_way();
	}

	/// Open a group machine streaming `group` from `frame_start`, which waits for stream
	/// credit before the cursor hands out another.
	fn open(&mut self, group: group::Consumer, frame_start: u64) {
		let key = group.start;
		let end = self.frames.end(key);

		// Use the latest steer for new groups so SUBSCRIBE_UPDATE applies to them too.
		self.ctx.steer_current();
		let covers = self.covering(key);
		let (policy, _) = self.ctx.steer_seen.serving(&covers.frontier, None);
		let rank = match &self.ctx.group {
			Some(_) => Rank::Group,
			// The subscribe id scopes the group tie-break: one queue serves every
			// subscription on the session, and only groups of the same one may be
			// ranked against each other by key, in that subscription's order.
			None => Rank::Queue(
				self.ctx.priority.insert(
					Priority::new(policy.priority, self.ctx.id, key)
						.with_publisher(self.ctx.publisher)
						.with_order(policy.order),
				),
			),
		};
		let mut ctx = self.ctx.group_context();
		ctx.groups = self.groups.clone();
		debug_assert!(self.opening.is_none(), "one group waits for stream credit at a time");
		// Held out of the record's fold, so giving way can take back its served mark.
		self.track.hold(Some(key));
		let serve = Box::new(GroupServe::new(ctx, key, frame_start, end, rank, group));
		self.opening = Some(serve.covered_by(covers));
	}
}

/// A bounded lite-07 subscription's run loop still waiting on SUBSCRIBE_START, for the
/// `publisher` bench: a wake that finds nothing new ends in the coverage check, and a drop
/// gives up one more of its ranges.
#[cfg(any(test, feature = "_fuzz"))]
pub struct CoverageBench {
	run: TrackRun,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	track: track::Producer,
	/// The drops not given up yet, the next one last.
	drops: Vec<(Range<u64>, Hole)>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "_fuzz"))]
impl CoverageBench {
	/// Subscribe to `ranges` one-group ranges, then give up the first `skipped` of them, one
	/// wake each. A range is left open, so the start never resolves and nothing is covered.
	pub fn new(ranges: u64, skipped: u64) -> Self {
		assert!(skipped < ranges, "a range must stay open");
		let mut this = Self::spread(ranges, skipped);
		this.give_up(skipped);
		this.check(skipped);
		this
	}

	/// Subscribe to `ranges` one-group ranges, ready to give up the first `drops` of them
	/// with [`Self::give_up`].
	///
	/// Each range starts at a time no group held places, so it may reach back to the group
	/// before it: giving a range up gives that group up too, which starts the range.
	pub fn spread(ranges: u64, drops: u64) -> Self {
		// Every other group, so no two ranges merge into one run.
		let wire = (0..ranges).map(|range| 2 * range..2 * range + 1);
		// Alternating drops and skips keep adjacent ones separate entries in the skipped record.
		let drops = (0..drops.min(ranges))
			.map(|range| {
				let hole = match range % 2 {
					0 => Hole::Drop,
					_ => Hole::Skip,
				};
				((2 * range).saturating_sub(1)..2 * range + 1, hole)
			})
			.collect();
		Self::build(wire, drops)
	}

	/// Give up the next `count` drops, each followed by every wake it causes.
	pub fn give_up(&mut self, count: u64) {
		for _ in 0..count {
			let (groups, hole) = self.drops.pop().expect("a drop left to give up");
			self.track.give_up(groups, hole);
			while self.step().is_ready() {}
		}
	}

	/// Subscribe to one range of `skipped + 1` groups, then give up all but the last, one
	/// wake each. Alternating drops and skips keep each group its own entry in the skipped
	/// record.
	pub fn adjacent(skipped: u64) -> Self {
		let drops = (0..skipped)
			.map(|group| {
				let hole = match group % 2 {
					0 => Hole::Drop,
					_ => Hole::Skip,
				};
				(group..group + 1, hole)
			})
			.collect();
		let mut this = Self::build(std::iter::once(0..skipped + 1), drops);
		this.give_up(skipped);
		this.check(skipped);
		this
	}

	fn build(wire: impl Iterator<Item = Range<u64>>, drops: Vec<(Range<u64>, Hole)>) -> Self {
		let version = Version::Lite07;
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark opens an in-memory stream synchronously")]
		let Poll::Ready(Ok(stream)) =
			session.poll_open_uni(&mut Default::default(), &kio::Waiter::noop(), SendOptions::default())
		else {
			panic!("a memory stream opens at once");
		};
		let group = |group| Some(lite::Anchor::Absolute(track::Position::group(group)));
		let wire: Vec<_> = wire
			.map(|range| lite::Range {
				start: group(range.start),
				end: group(range.end),
				..lite::Range::OPEN
			})
			.collect();
		let bounds = Bounds::new(&wire, None);
		let mut track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"bench",
			track::Info::default(),
		);
		// Keep the feed start pending so partial coverage still exercises held drops.
		track.request_start(Some(0)).unwrap();
		let subscriber = track.subscribe(bounds.groups());
		let steer = kio::Producer::new(Steer::default());
		let ctx = Subscription {
			session,
			id: 0,
			track_name: "bench".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version,
			stamp: None,
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let mut drops = drops;
		drops.reverse();
		let mut this = Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, (steer, Steerings::default())),
			writer: Writer::new(stream, version),
			track,
			drops,
			_peer: peer,
		};
		while this.step().is_ready() {}
		this
	}

	/// Each of the `skipped` drops is held as its own entry, and no start resolved.
	fn check(&self, skipped: u64) {
		assert!(self.run.answer.resolved().is_none(), "no group resolves a start");
		assert_eq!(
			self.run.answer.skipped().expect("unresolved").iter().count() as u64,
			skipped,
			"each drop is its own entry"
		);
	}

	/// One wake with nothing new to serve.
	pub fn wake(&mut self) {
		assert!(self.step().is_pending(), "the open range keeps the subscription parked");
	}

	fn step(&mut self) -> Poll<()> {
		match self.run.poll_step(&mut self.writer, &kio::Waiter::noop()) {
			Poll::Ready(Ok(ControlFlow::Continue(()))) => Poll::Ready(()),
			#[expect(clippy::panic, reason = "the benchmark keeps a subscription range open")]
			Poll::Ready(res) => panic!("the subscription ended: {res:?}"),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// A lite-07 subscription's run loop taking a stream of SUBSCRIBE_UPDATEs, for the
/// `publisher` bench: each edit retires the oldest ranges and adds as many new ones, so the
/// live set keeps its size and an update's cost shows up as a slope over it.
#[cfg(any(test, feature = "_fuzz"))]
pub struct UpdateBench {
	run: TrackRun,
	live: lite::LiveRanges,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	/// The oldest live Range ID.
	oldest: u64,
	priority: u8,
	/// The next Range ID [`Self::retune`] moves.
	retuning: u64,
	track: track::Producer,
	/// Groups left open, so their streams stay in flight.
	_inflight: Vec<crate::group::Producer>,
	routed: Option<track::Routed>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "_fuzz"))]
#[expect(
	deprecated,
	reason = "benches end groups without a declared end until 0.23 removes the call"
)]
impl UpdateBench {
	/// Subscribe to `ranges` one-group time ranges on a track whose groups start at their keys,
	/// so every range resolves without a group held and nothing is served.
	pub fn new(ranges: u64) -> Self {
		Self::with(ranges, false, false)
	}

	/// [`Self::new`] on a relay's front: the subscription reads a logical track straight from
	/// one route's copy, so each update reaches the copy too.
	pub fn routed(ranges: u64) -> Self {
		Self::with(ranges, true, false)
	}

	/// Stream groups across disjoint one-group ranges or ranges all covering every group.
	pub fn inflight(ranges: u64, groups: u64, overlap: bool) -> Self {
		let mut this = Self::with(ranges, false, overlap);
		for id in 0..groups {
			let key = crate::Timestamp::from_millis(2 * id).expect("a small time");
			let group = (this.track)
				.append_group(crate::frame::Frame::new(key, bytes::Bytes::from_static(b"x")))
				.expect("a new group");
			this._inflight.push(group);
		}
		this.settle();
		assert_eq!(this.run.children.len() as u64, groups, "every group streams");
		this
	}

	/// [`Self::routed`] with a history range and a live join the route's copy waits on its
	/// upstream to place, which never answers: the join stays unplaced while groups arrive.
	pub fn unplaced() -> Self {
		let history = lite::Range {
			start: Some(lite::Anchor::Time(0)),
			priority: 2,
			..lite::Range::OPEN
		};
		let join = lite::Range {
			start: Some(lite::Anchor::live(Some(Duration::from_secs(10)))),
			priority: 7,
			..lite::Range::OPEN
		};
		let mut this = Self::with_wire(vec![history, join], true, |copy| {
			copy.received();
			copy.anchored();
			copy.await_edge();
		});
		this.arrive();
		assert!(!this.run.unplaced.is_empty(), "the join waits on its upstream");
		this
	}

	/// A group arriving on the route's copy, served whole.
	pub fn arrive(&mut self) {
		let copy = &mut self.routed.as_mut().expect("a routed bench").copy;
		let key = copy.latest_key().map_or(0, |key| key + 1);
		let millis = crate::Timestamp::from_millis(key).expect("a small time");
		let group = copy
			.append_group(crate::frame::Frame::new(millis, bytes::Bytes::from_static(b"x")))
			.expect("a new group");
		group.finish().expect("an open group");
		self.settle();
	}

	fn with(ranges: u64, routed: bool, overlap: bool) -> Self {
		let wire: Vec<_> = (0..ranges)
			.map(|id| {
				if overlap {
					lite::Range {
						start: Some(lite::Anchor::Time(0)),
						..lite::Range::OPEN
					}
				} else {
					Self::range(id)
				}
			})
			.collect();
		Self::with_wire(wire, routed, |copy| copy.starts_at_keys())
	}

	/// A subscription to `wire`, on a relay's front whose route's copy `copy` prepares when
	/// `routed`.
	fn with_wire(wire: Vec<lite::Range>, routed: bool, copy: impl FnOnce(&track::Producer)) -> Self {
		let version = Version::Lite07;
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark opens an in-memory stream synchronously")]
		let Poll::Ready(Ok(stream)) =
			session.poll_open_uni(&mut Default::default(), &kio::Waiter::noop(), SendOptions::default())
		else {
			panic!("a memory stream opens at once");
		};
		let bounds = Bounds::new(&wire, None);
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"bench",
			track::Info::default()
				.with_timescale(crate::Timescale::MILLI)
				.with_max_age(None),
		);
		track.starts_at_keys();
		let routed = routed.then(|| {
			let routed = track::Routed::new("bench", track.info().clone());
			copy(&routed.copy);
			routed
		});
		let subscriber = match &routed {
			Some(routed) => {
				let pending = routed.logical.consume().subscribe(bounds.groups());
				#[expect(clippy::panic, reason = "the benchmark has already accepted this logical track")]
				let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop()) else {
					panic!("an accepted logical track answers at once");
				};
				subscriber
			}
			None => track.subscribe(bounds.groups()),
		};
		// Each range ranks its groups by its own policy, as a lite-07 SUBSCRIBE sets it.
		let steerings = Steerings::new(version, &wire);
		let steer = steerings.steer(0, Order::default());
		let steer_tx = kio::Producer::new(steer.clone());
		let ctx = Subscription {
			session,
			id: 0,
			track_name: "bench".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer_tx.consume(),
			steer_seen: steer,
			version,
			stamp: None,
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let mut this = Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, (steer_tx, steerings)),
			live: lite::LiveRanges::new(version, &wire),
			writer: Writer::new(stream, version),
			oldest: 0,
			priority: 0,
			retuning: 0,
			track,
			_inflight: Vec::new(),
			routed,
			_peer: peer,
		};
		this.settle();
		this
	}

	/// The one-group range Range ID `id` asks for, each a group of its own while the live
	/// set stays under 8K ranges, small enough that 8K of them fit one SUBSCRIBE.
	fn range(id: u64) -> lite::Range {
		let time = Some(lite::Anchor::Time(2 * id % (1 << 14)));
		lite::Range {
			start: time,
			end: time,
			..lite::Range::OPEN
		}
	}

	/// Retire the `edited` oldest ranges and add as many new ones, then serve until parked.
	pub fn edit(&mut self, edited: u64) {
		let remove = (self.oldest..self.oldest + edited).collect();
		self.oldest += edited;
		let next = self.live.next();
		let add = (next..next + edited).map(Self::range).collect();
		self.apply(
			lite::RangeEdit::Edit {
				remove,
				add,
				retune: Vec::new(),
			},
			0,
		);
	}

	/// Give one live range, the next in turn, a new priority.
	pub fn retune(&mut self) {
		let id = self.oldest + self.retuning;
		self.retuning = (self.retuning + 1) % (self.live.next() - self.oldest);
		self.priority ^= 1;
		let retune = lite::Retune {
			policy: lite::Policy {
				priority: self.priority as i8,
				order: Order::Ascending,
			},
			max: None,
		};
		self.apply(
			lite::RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: vec![(id, retune)],
			},
			0,
		);
	}

	/// Move only the priority, leaving every range live.
	pub fn steer(&mut self) {
		self.priority ^= 1;
		self.apply(self.live.unchanged(), self.priority);
	}

	fn apply(&mut self, ranges: lite::RangeEdit, priority: u8) {
		let update = lite::SubscribeUpdate {
			wanted_group: None,
			priority: priority as i8,
			max_delay: Some(Duration::from_secs(3600)),
			ranges,
			order: Order::Ascending,
		};
		let update = <lite::SubscribeUpdate as Resolve<lite::Subscribe<'static>>>::resolve(update, &mut self.live)
			.expect("a valid edit");
		self.run.update(update);
		self.settle();
	}

	fn settle(&mut self) {
		loop {
			match self.run.poll_step(&mut self.writer, &kio::Waiter::noop()) {
				Poll::Ready(Ok(ControlFlow::Continue(()))) => continue,
				#[expect(clippy::panic, reason = "the benchmark edits a live subscription")]
				Poll::Ready(res) => panic!("the subscription ended: {res:?}"),
				Poll::Pending => return,
			}
		}
	}
}

/// Where a group stream is ranked.
enum Rank {
	/// In the subscription's send group, by its key in the subscription's order.
	Group,
	/// In the session-wide queue, on a transport without send groups.
	Queue(PriorityHandle),
}

/// Why to stop writing `group` while the transport parks it: the subscription's budget gave
/// it up, or the frames this cursor has yet to read are gone with no route to continue them.
/// A clean finish is no reason.
///
/// Waking on every frame written to a parked group costs what a reader parked at the live
/// edge already pays: each of its pending reads judges the budget too.
fn poll_given_up(group: &mut group::Consumer, waiter: &kio::Waiter) -> Option<Error> {
	if group.poll_expired(waiter) {
		return Some(Error::Stream(StreamError::Old));
	}
	match group.poll_finished(waiter) {
		Poll::Ready(Err(err)) => Some(err),
		_ => None,
	}
}

/// The frame group `key` stops before among `stops` once it moved from `end`, registering
/// `waiter` until it does.
fn poll_stop(
	stops: &kio::Consumer<Vec<(u64, u64)>>,
	key: u64,
	end: Option<u64>,
	waiter: &kio::Waiter,
) -> Poll<Option<u64>> {
	match stops.poll(waiter, |stops| match end_of(stops, key) {
		moved if moved != end => Poll::Ready(moved),
		_ => Poll::Pending,
	}) {
		Poll::Ready(Ok(end)) => Poll::Ready(end),
		_ => Poll::Pending,
	}
}

/// Whether a lite-07 stream of `group` reached its Position End before its next frame,
/// `unsent` frames of the batch read behind the cursor. A group already settled at or
/// before `next` still proceeds so `buffer_group_end` emits GROUP_END.
fn stopped(version: Version, end: Option<u64>, group: &group::Consumer, unsent: usize) -> bool {
	let Some(end) = end.filter(|_| version.has_ranges()) else {
		return false;
	};
	let next = group.index() - unsent as u64;
	next >= end && group.settled_frames().is_none_or(|frames| frames as u64 > next)
}

/// Buffer GROUP_END once a lite-07 stream without the `ietf` extension's object records read
/// `group` to the end of a finished group: a `Payload Length` of 0, then the group's
/// exclusive end, counted from the highest timestamp `clock` carried. Returns the end when it
/// did, so the FIN follows it; otherwise the FIN alone says the group closed.
fn buffer_group_end<W: crate::transport::poll::SendStream>(
	writer: &mut Writer<W, Version>,
	version: Version,
	records: bool,
	group: &group::Consumer,
	clock: &lite::Clock,
) -> Result<Option<u64>, Error> {
	if !version.has_group_end() || records {
		return Ok(None);
	}
	let Some(end) = group.end().filter(|_| group.index() >= group.frame_count() as u64) else {
		return Ok(None);
	};
	// A stream from frame 0 ends after one frame at least: a group starts at its first frame.
	if group.index() == 0 {
		return Ok(None);
	}
	// A group never ends below a frame of its own (see `group::Producer::finish_at`).
	let delta = clock
		.end_delta(end)
		.ok_or(Error::Stream(StreamError::TimestampMismatch))?;
	writer.buffer_varint(0)?;
	writer.buffer_varint(delta)?;
	Ok(Some(end))
}

/// Serves one group on its own unidirectional stream: the header, then every
/// frame, applying queue and SUBSCRIBE_UPDATE priority changes as they land.
///
/// Boxed once it is built, holding its frame batch in the same allocation: it moves from
/// waiting for credit to serving, and into and out of its task slot, for every group.
struct GroupServe {
	ctx: GroupContext,
	rank: Rank,
	/// Its place in line for the peer's stream credit while it waits to open.
	open: crate::transport::open::Open,
	group: group::Consumer,
	key: u64,
	frame_start: u64,
	/// The frame a range ending partway through the group stops it before, if any. Lite-06
	/// keeps the one it opened with and FINs there, so its FIN cannot end the group. Lite-07
	/// follows [`GroupOutcomes::stops`] and parks there with the stream open, for an update
	/// that moves the end to send the rest on it.
	end: Option<u64>,
	/// Lite-07: the subscription's frame ends, followed while the stream serves.
	stops: kio::Consumer<Vec<(u64, u64)>>,
	/// The times the stream carried, which each FRAME's delta and GROUP_END count from.
	clock: lite::Clock,
	/// Lite-07: the live ranges covering the group, as it opened or an update last moved them.
	members: kio::Shared<Membership>,
	covers: Arc<[Steering]>,
	/// The widest budget among `covers` the group is known to have aged past.
	aged: Option<Duration>,
	/// The priority and order the stream is ranked at; see [`Steer::serving`].
	policy: lite::Policy,
	state: GroupState,
	/// The frame streamed chunk by chunk, before the next batch.
	frame: Option<frame::Consumer>,
	/// The frames read at once, written from `batch_pos` on.
	batch: Objects,
	batch_pos: usize,
	// A long cached group drains a slice per poll, so its siblings still run.
	budget: kio::coop::Budget,
	/// Bills the group's payload as each stream delivers it.
	meter: crate::stats::Meter,
	/// How long its stream takes to reach the subscriber, by the session's fastest round trip:
	/// a successor starts the group's age that much later there than here.
	forward: Duration,
}

enum GroupState {
	/// Waiting for stream credit on the subscription's session handle.
	Open,
	/// Streaming frames: the write buffer drains first, then the pending chunk,
	/// then the pending frame, then the next frame.
	Serve {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		chunk: Option<crate::frame::Payload>,
		/// The `ietf` extension's object records, when negotiated and the track carries them.
		records: Option<lite::ietf::Records>,
		ending: Ending,
	},
	/// Every frame is written and the FIN sent: wait for the acknowledgement so a late
	/// cancel or expiry can still reset the stream.
	Closed {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		/// The End its GROUP_END told, if any.
		ended: Option<u64>,
	},
	/// Finished, or failed in a way the control stream names in a drop.
	Done,
	/// Lite-07: failed, but the stream still accounts for its group (see `accounts`), so no
	/// drop names it.
	Accounted,
}

/// How a serving Group Stream ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
	/// With the group: a FIN once its frames run out, after a GROUP_END on lite-07 if it
	/// finished whole.
	Group,
	/// Lite-07: the GROUP_END is buffered for this End, so the FIN follows once it flushes.
	Whole(u64),
}

impl GroupServe {
	/// Whether it holds a stream still sending, which a higher-ranked group may take over.
	fn serving(&self) -> bool {
		matches!(self.state, GroupState::Serve { .. })
	}
	fn new(
		ctx: GroupContext,
		key: u64,
		frame_start: u64,
		end: Option<u64>,
		rank: Rank,
		group: group::Consumer,
	) -> Self {
		// A lite-07 peer receives a compressed group as stored, others inflated.
		let mut group = match ctx.version.has_compression() {
			true => group.compressed(),
			false => group,
		};
		let meter = group.delegate();
		let clock = lite::Clock::new(ctx.version, key, frame_start);
		let stops = ctx.outcomes.stops.consume();
		let policy = ctx.steer_seen.whole();
		Self {
			ctx,
			rank,
			open: Default::default(),
			group,
			clock,
			members: Default::default(),
			covers: Default::default(),
			aged: None,
			policy,
			key,
			frame_start,
			end,
			stops,
			state: GroupState::Open,
			frame: None,
			batch: Objects::new(),
			batch_pos: 0,
			budget: kio::coop::Budget::new(32),
			meter,
			forward: Duration::ZERO,
		}
	}

	/// When the subscriber gives the group up, so the transport stops sending what would arrive
	/// later, as the group's cursor last judged it.
	fn deadline(&self) -> Option<crate::clock::Instant> {
		self.group.lapses()?.checked_add(self.forward)
	}

	/// Follow both the subscription and this stream's own policy frontier.
	fn poll_steer(
		ctx: &mut GroupContext,
		members: &kio::Shared<Membership>,
		covers: &mut Arc<[Steering]>,
		waiter: &kio::Waiter,
	) {
		while let Poll::Ready(current) = members.poll(waiter, |value| {
			if Arc::ptr_eq(&value.frontier, covers) {
				Poll::Pending
			} else {
				Poll::Ready(())
			}
		}) {
			*covers = current.frontier.clone();
		}
		loop {
			let seen = &ctx.steer_seen;
			let Poll::Ready(Ok(value)) = ctx.steer.poll(waiter, |value| match **value != *seen {
				true => Poll::Ready((**value).clone()),
				false => Poll::Pending,
			}) else {
				return;
			};
			ctx.steer_seen = value;
		}
	}

	/// This, ranked by the policies of `covers`, the live ranges covering its group.
	fn covered_by(mut self: Box<Self>, members: Membership) -> Box<Self> {
		self.policy = self.ctx.steer_seen.serving(&members.frontier, None).0;
		self.covers = members.frontier.clone();
		*self.members.lock() = members;
		self
	}

	/// Give up its place in line for stream credit, never having opened a stream, so its group
	/// goes back to the cache.
	fn give_way(self: Box<Self>) {
		debug_assert!(
			matches!(self.state, GroupState::Open),
			"only a group waiting for credit gives way"
		);
	}

	/// Where its stream ranks against the subscription's others: by priority, then by its key
	/// in that priority's order. Which cached group may take its place is the track's to rank:
	/// see [`track::Subscriber::poll_recv_group_above`].
	fn rank(&self) -> (i8, i64) {
		(
			self.policy.priority,
			crate::priority::in_group(self.key, self.frame_start, self.policy.order),
		)
	}

	/// Count opened streams for the scheduling tests.
	fn settle_open(&mut self, _opened: bool) {
		#[cfg(test)]
		if _opened {
			self.ctx.outcomes.opened.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Take in the policy the group goes out at now, as a retune or its aging moves it,
	/// returning whether that moved where it ranks.
	fn poll_rank(&mut self, waiter: &kio::Waiter) -> bool {
		let ranked = self.rank();
		Self::poll_steer(&mut self.ctx, &self.members, &mut self.covers, waiter);
		let policy = poll_policy(&self.ctx.steer_seen, &self.covers, &mut self.aged, &self.group, waiter);
		if let Rank::Queue(handle) = &mut self.rank
			&& policy != self.policy
		{
			handle.steer(policy.priority, policy.order);
		}
		self.policy = policy;
		self.rank() != ranked
	}

	/// Wait for stream credit, then write the group header, leaving the machine serving.
	/// Gives up once the group can no longer be sent, so a parked group never spends the
	/// credit it was waiting for on a reset.
	fn poll_open(
		&mut self,
		session: &mut Transport,
		group: Option<&GroupOf<Transport>>,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		if !matches!(self.state, GroupState::Open) {
			return Poll::Ready(Ok(()));
		}
		if let Some(err) = poll_given_up(&mut self.group, waiter) {
			self.settle_open(false);
			self.state = GroupState::Done;
			return Poll::Ready(Err(err));
		}
		// A retune while it waits moves where it ranks, which may let it preempt a stream.
		self.poll_rank(waiter);
		let policy = self.policy;
		// A lite-07 stream opens in the send group of its own priority.
		let joined = match (&self.rank, &self.ctx.groups) {
			(Rank::Group, Some(groups)) => groups.at(policy.priority),
			_ => None,
		};
		let options = match &mut self.rank {
			Rank::Group => SendOptions {
				group: joined.as_ref().or(group),
				priority: crate::priority::in_group(self.key, self.frame_start, policy.order),
			},
			Rank::Queue(handle) => SendOptions {
				group: None,
				priority: PriorityHandle::send_order_of(handle.watch(waiter)).into(),
			},
		};
		// A higher-priority open waiting for credit can reset this stream: the reader fell too
		// far behind the publisher's streams. Like any reset, it accounts for the group or the
		// control stream drops it (see `accounts`).
		let preempt = self.ctx.version.encode_stream_code(&StreamError::TooFarBehind);
		let stream = match ready!(session.poll_open_group(&mut self.open, waiter, options, preempt)) {
			Ok(stream) => stream,
			Err(err) => {
				self.settle_open(false);
				self.state = GroupState::Done;
				return Poll::Ready(Err(Error::from_transport(err)));
			}
		};
		self.settle_open(true);
		self.forward = session.metrics().min_rtt().unwrap_or_default() / 2;
		let mut writer = Writer::new(stream, self.ctx.version);
		writer.bill(self.meter.clone());

		let msg = lite::Group {
			subscribe: self.ctx.id,
			key: self.key,
			frame_start: self.frame_start,
		};
		let header = writer.buffer(&lite::DataType::Group).and_then(|()| writer.buffer(&msg));
		let records = match header {
			Ok(()) => self.ctx.object_records.then(lite::ietf::Records::default),
			Err(err) => {
				// The header wrote nothing, so the group-stream reset has nothing to pin
				// it to this subscription. The run loop reads the slot and resets the
				// subscribe stream instead.
				self.ctx.note_unencodable(&err);
				self.state = GroupState::Done;
				writer.abort(&err);
				return Poll::Ready(Err(err));
			}
		};
		self.state = GroupState::Serve {
			writer,
			chunk: None,
			records,
			ending: Ending::Group,
		};
		Poll::Ready(Ok(()))
	}

	/// Serve the group, aborting the stream with the real reason (Old, Lagged,
	/// Evicted, ...) on failure so the subscriber can tell a truncated group from
	/// a routine cancel. Without this the Writer's Drop fallback would report
	/// every failure as Cancel.
	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = self.poll_serving(waiter);
		// Parked, perhaps right after writing a frame: an acknowledgement then wakes this to
		// bill it, rather than the next frame or the stream's end.
		let deadline = self.deadline();
		if res.is_pending()
			&& let GroupState::Serve { writer, .. } = &mut self.state
		{
			writer.poll_settle(waiter);
			writer.expire_at(deadline);
		}
		res
	}

	fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			// Queue and SUBSCRIBE_UPDATE priority changes apply on every pass, whatever
			// the stream is blocked on, including a FIN awaiting its acknowledgement
			// (the transport still schedules its retransmissions). The rank is re-read
			// as a send order when handled, since the two conventions are inverted.
			if let GroupState::Serve { writer, .. } | GroupState::Closed { writer, .. } = &mut self.state {
				if let Rank::Queue(handle) = &mut self.rank {
					while let Poll::Ready(rank) = handle.poll_next(waiter) {
						writer.set_priority(PriorityHandle::send_order_of(rank).into());
					}
				}
				// A dropped producer just disables this arm, like the queue arm above.
				Self::poll_steer(&mut self.ctx, &self.members, &mut self.covers, waiter);
				// Before lite-07 the run loop moves the send group itself, and a stream only
				// follows the order. A lite-07 group's policy also falls as it ages past the
				// ranges ranked above, moving it to the send group of its new priority.
				let policy = poll_policy(&self.ctx.steer_seen, &self.covers, &mut self.aged, &self.group, waiter);
				if policy != self.policy {
					let priority = match &mut self.rank {
						Rank::Group => {
							if policy.priority != self.policy.priority
								&& let Some(group) =
									self.ctx.groups.as_ref().and_then(|groups| groups.at(policy.priority))
							{
								writer.set_group(&group);
							}
							crate::priority::in_group(self.key, self.frame_start, policy.order)
						}
						Rank::Queue(handle) => {
							PriorityHandle::send_order_of(handle.steer(policy.priority, policy.order)).into()
						}
					};
					writer.set_priority(priority);
					self.policy = policy;
				}
				// Lite-07: an update moved where a range ends partway through this group.
				if matches!(self.state, GroupState::Serve { .. })
					&& self.ctx.version.has_ranges()
					&& let Poll::Ready(end) = poll_stop(&self.stops, self.key, self.end, waiter)
				{
					self.end = end;
				}
			}

			match &mut self.state {
				GroupState::Open => unreachable!("the subscription opens a group before scheduling it"),
				GroupState::Serve {
					writer,
					chunk,
					records,
					ending,
				} => {
					let (frame, batch, batch_pos) = (&mut self.frame, &mut self.batch, &mut self.batch_pos);
					let outcome = 'serve: {
						// The stream closing first cancels the group, or fails it with the reason
						// it was reset for.
						if let Poll::Ready(closed) = writer.poll_closed(waiter) {
							break 'serve Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel)));
						}
						loop {
							ready!(self.budget.poll_yield(waiter));
							// Take an available first chunk before flushing its header. When the
							// payload stalls, the header must still reach the peer.
							if chunk.is_none()
								&& let Some(pending) = frame
							{
								match pending.poll_read_chunk(waiter) {
									Poll::Ready(Ok(Some(next))) => *chunk = Some(next.into()),
									Poll::Ready(Ok(None)) => *frame = None,
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => {}
								}
							}
							if chunk.is_none() {
								match writer.poll_flush(waiter) {
									// The first flush is the header alone: nothing else is buffered before it.
									Poll::Ready(Ok(())) if !writer.held() && self.ctx.reliable_reset => writer.hold(),
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							}
							if let Some(records) = records {
								match records.poll_state(writer, &mut self.group, self.end.is_some(), waiter) {
									Poll::Ready(Ok(())) => {}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => return Poll::Pending,
								}
							}
							if let Some(pending) = chunk {
								match writer.poll_write(waiter, pending) {
									Poll::Ready(Ok(_)) => {
										if !bytes::Buf::has_remaining(pending) {
											*chunk = None;
										}
									}
									Poll::Ready(Err(err)) => break 'serve Err(err),
									// Parking on the transport is the one stall the group cursor cannot
									// see, and the only place a served group applies the drift budget:
									// flow control must not pin a stream that has gone stale, or one
									// whose unread rest the cache evicted.
									Poll::Pending => {
										if let Some(err) = poll_given_up(&mut self.group, waiter) {
											break 'serve Err(err);
										}
										return Poll::Pending;
									}
								}
							} else if frame.is_some() {
								return Poll::Pending;
							} else if matches!(*ending, Ending::Whole(_)) {
								// Everything flushed after the GROUP_END.
								break 'serve Ok(());
							} else if stopped(
								self.ctx.version,
								self.end,
								&self.group,
								batch.len().saturating_sub(*batch_pos),
							) {
								// Reached a lite-07 Position End: finish cleanly with bare FIN
								// (no GROUP_END, since this is a slice rather than the whole group).
								break 'serve Ok(());
							} else if *batch_pos < batch.len() {
								let index = self.group.index() - batch.len() as u64 + *batch_pos as u64;
								let batched = &mut batch[*batch_pos];
								if let Some(fields) = &batched.fields
									&& let Err(err) = crate::ietf::flate::egress_object(
										&fields.properties,
										self.group.ietf(),
										self.ctx.version.has_compression(),
									) {
									break 'serve Err(err);
								}
								let buffered = records
									.as_mut()
									.map_or(Ok(()), |records| {
										records.frame(writer, index, batched.fields.as_deref())
									})
									.and_then(|()| {
										buffer_frame_info(
											writer,
											self.ctx.version,
											batched.frame.timestamp,
											Body::new(false, batched.frame.payload.len() as u64, batched.inflated),
											self.ctx.stamp,
											&mut self.clock,
										)
									});
								if let Err(err) = buffered {
									break 'serve Err(err);
								}
								let payload = std::mem::take(&mut batched.frame.payload);
								if !payload.is_empty() {
									*chunk = Some(payload);
								}
								*batch_pos += 1;
								self.group.keep_alive();
							} else {
								// A header may be ready while the payload cursor is blocked on a
								// DEFLATE slice. Only let a payload read judge that stall.
								let batched = if self.ctx.meta {
									Poll::Pending
								} else {
									self.group.poll_read_objects(waiter, batch)
								};
								match batched {
									Poll::Ready(Ok(count)) if count > 0 => {
										*batch_pos = 0;
										continue;
									}
									// Taken, so the next pass finishes once the record flushed.
									Poll::Ready(Ok(_)) => match records.take() {
										Some(mut records) => {
											match records.end(writer, &self.group, &mut self.clock, self.ctx.meta) {
												Ok(()) => continue,
												Err(err) => break 'serve Err(err),
											}
										}
										None => {
											match buffer_group_end(
												writer,
												self.ctx.version,
												self.ctx.object_records,
												&self.group,
												&self.clock,
											) {
												Ok(Some(end)) => {
													self.ctx.outcomes.whole(self.key, end);
													*ending = Ending::Whole(end);
													continue;
												}
												Ok(None) => break 'serve Ok(()),
												Err(err) => break 'serve Err(err),
											}
										}
									},
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending if !self.ctx.meta && !self.group.saw_partial() => {
										return Poll::Pending;
									}
									Poll::Pending => {}
								}

								let next = if self.ctx.meta {
									self.group
										.poll_next_header(waiter)
										.map_ok(|header| header.map(|header| (header, None)))
								} else {
									self.group
										.poll_next_frame(waiter)
										.map_ok(|frame| frame.map(|frame| (frame.header(), Some(frame))))
								};
								match next {
									Poll::Ready(Ok(Some((header, payload)))) => {
										let index = self.group.index() - 1;
										if let Some(fields) = &header.fields
											&& let Err(err) = crate::ietf::flate::egress_object(
												&fields.properties,
												self.group.ietf(),
												self.ctx.version.has_compression(),
											) {
											break 'serve Err(err);
										}
										let buffered = records
											.as_mut()
											.map_or(Ok(()), |records| {
												records.frame(writer, index, header.fields.as_deref())
											})
											.and_then(|()| {
												buffer_frame_info(
													writer,
													self.ctx.version,
													header.info.timestamp,
													Body::new(self.ctx.meta, header.info.size, header.inflated),
													self.ctx.stamp,
													&mut self.clock,
												)
											});
										if let Err(err) = buffered {
											break 'serve Err(err);
										}
										*frame = payload;
									}
									Poll::Ready(Ok(None)) => match records.take() {
										Some(mut records) => {
											match records.end(writer, &self.group, &mut self.clock, self.ctx.meta) {
												Ok(()) => continue,
												Err(err) => break 'serve Err(err),
											}
										}
										None => {
											match buffer_group_end(
												writer,
												self.ctx.version,
												self.ctx.object_records,
												&self.group,
												&self.clock,
											) {
												Ok(Some(end)) => {
													self.ctx.outcomes.whole(self.key, end);
													*ending = Ending::Whole(end);
													continue;
												}
												Ok(None) => break 'serve Ok(()),
												Err(err) => break 'serve Err(err),
											}
										}
									},
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => return Poll::Pending,
								}
							}
						}
					};

					// Let go of what it read but never wrote, while the stream may live on.
					*frame = None;
					batch.clear();
					let GroupState::Serve { mut writer, ending, .. } =
						std::mem::replace(&mut self.state, GroupState::Done)
					else {
						unreachable!()
					};
					let ended = match ending {
						Ending::Whole(end) => Some(end),
						Ending::Group => None,
					};
					match outcome {
						Ok(()) => {
							// The buffer drained before the final frame resolved, so the
							// FIN follows the last byte.
							match writer.finish() {
								Ok(()) => {
									// If the transport already acknowledged the FIN, retire without
									// another steering pass.
									if let Poll::Ready(res) = writer.poll_closed(waiter) {
										if res.is_err() {
											self.settle_reset(&mut writer, ended);
										}
										writer.release();
										return Poll::Ready(res.map(|()| {
											tracing::debug!(key = self.key, "finished group");
										}));
									}
									self.state = GroupState::Closed { writer, ended };
								}
								// The writer drops here: the Drop reset stands in for the abort.
								Err(err) => {
									self.settle_reset(&mut writer, ended);
									return Poll::Ready(Err(err));
								}
							}
						}
						Err(err) => {
							self.settle_reset(&mut writer, ended);
							// Failed before any GROUP_END told the starts inside the group's span,
							// which are named once it ends, watched without holding the group. A FIN
							// without one ends the stream short of the group on purpose.
							if ended.is_none() && matches!(self.state, GroupState::Accounted) {
								let watch = self.group.end_watch();
								self.ctx.outcomes.unended.lock().unwrap().push((self.key, watch));
							}
							writer.abort(&err);
							return Poll::Ready(Err(err));
						}
					}
				}
				GroupState::Closed { writer, .. } => {
					let closed = writer.poll_closed(waiter);
					let expired = closed.is_pending() && self.group.poll_expired(waiter);
					let deadline = self.group.lapses().and_then(|at| at.checked_add(self.forward));
					let res = match closed {
						Poll::Ready(res) => res,
						// A transport that takes the deadline frees stale bytes itself, and only
						// what it would have to send again: what is in flight may yet arrive.
						Poll::Pending if writer.expire_at(deadline) => return Poll::Pending,
						// Free stale bytes from the send window, including any GROUP_END.
						// A bare FIN holds no bytes, and resetting it can turn clean EOF into loss.
						Poll::Pending if expired && !writer.acknowledged() => {
							let GroupState::Closed { mut writer, ended } =
								std::mem::replace(&mut self.state, GroupState::Done)
							else {
								unreachable!()
							};
							self.settle_reset(&mut writer, ended);
							writer.abort(&Error::Stream(StreamError::Old));
							return Poll::Ready(Err(Error::Stream(StreamError::Old)));
						}
						Poll::Pending => return Poll::Pending,
					};
					// The peer acknowledged everything or ended the stream, so the Drop fallback must not
					// reset it and discard bytes still retransmitting.
					let GroupState::Closed { mut writer, ended } = std::mem::replace(&mut self.state, GroupState::Done)
					else {
						unreachable!()
					};
					if res.is_err() {
						self.settle_reset(&mut writer, ended);
					}
					writer.release();
					return Poll::Ready(res.map(|()| {
						tracing::debug!(key = self.key, "finished group");
					}));
				}
				GroupState::Done | GroupState::Accounted => return Poll::Ready(Ok(())),
			}
		}
	}
}

impl kio::Task for Box<GroupServe> {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			self.settle_failed(&err);
		}
		Poll::Ready(())
	}
}

/// Lite-07: whether a Group Stream on `writer`, failing now, still accounts for its group.
/// A reset of this side's, its transport's at the group's deadline included, delivers the header once the transport took it ([held](Writer::held)),
/// which does. Only a [reliable reset](GroupContext::reliable_reset) holds it: a plain one lets
/// the peer discard a header it has not read. A STOP_SENDING owes a drop only when it evicted
/// the stream before the peer acknowledged the header, since the subscriber may never have read
/// which group it carried; any other the subscriber sent knowing the group, or wanting none of it.
fn accounts(version: Version, writer: &mut Writer<crate::transport::boxed::SendStream, Version>) -> bool {
	if !version.has_reliable_reset() {
		return false;
	}
	match writer.poll_closed(&kio::Waiter::noop()) {
		Poll::Ready(Err(err)) if !writer.preempted() && !writer.given_up() => {
			StreamError::from(&err) != StreamError::Evicted || writer.held_acked()
		}
		_ => writer.held(),
	}
}

impl GroupServe {
	/// Leave the machine failed, `Accounted` when the stream on `writer`, failing now, still
	/// accounts for its group.
	fn settle_reset(&mut self, writer: &mut Writer<crate::transport::boxed::SendStream, Version>, ended: Option<u64>) {
		if writer.given_up() {
			// The transport went first, so judge the group too: a drop names the budget it is under.
			self.group.poll_expired(&kio::Waiter::noop());
		}
		self.state = match accounts(self.ctx.version, writer) {
			true => GroupState::Accounted,
			false => GroupState::Done,
		};
		// The header arrives, but the reset may cut the GROUP_END after it, so the starts it
		// told are named again. A drop of a group whose header never arrived names its span.
		if matches!(self.state, GroupState::Accounted)
			&& let Some(end) = ended
			&& self.key + 1 < end
		{
			self.ctx.outcomes.cut.lock().unwrap().push(self.key + 1..end);
		}
	}

	/// Account for a group that failed with `err`: one that never got a stream, or whose
	/// header a reset may lose, is named on the control stream, superseded when it went stale,
	/// skipped when its producer skipped it, and otherwise dropped for this subscription alone.
	fn settle_failed(&mut self, err: &Error) {
		self.settle(match StreamError::from(err) {
			StreamError::Old => Hole::superseded(),
			StreamError::Skip => Hole::Skip,
			_ => Hole::Drop,
		});
	}

	/// Name the group in a drop as `failed` says, unless it went stale, which names the budget
	/// it was judged under.
	fn settle(&mut self, failed: Hole) {
		if !self.ctx.version.has_track_stream() || matches!(self.state, GroupState::Accounted) {
			return;
		}
		let span = span(self.key, self.group.end());
		let failed = match self.group.expired_under() {
			Some(budget) => GroupDrop::Verdict(Hole::stale(budget)),
			None if failed == Hole::superseded() && self.ctx.version.has_skip() => {
				let narrowest = self.ctx.steer.read().narrowest;
				match narrowest.and_then(crate::track::max_of) {
					Some(budget) => GroupDrop::Unjudged(budget),
					None => GroupDrop::Verdict(Hole::Drop),
				}
			}
			None => GroupDrop::Verdict(failed),
		};
		self.ctx.outcomes.dropped.lock().unwrap().push((span, failed));
	}
}

/// A group that fails mid-stream must reset with its own error code. The subscriber uses
/// that code to tell a truncated group (Old, Lagged, Evicted) from a routine cancel, so a
/// blanket `Error::Stream(StreamError::Cancel)` from the writer's drop fallback loses the reason.
#[cfg(test)]
mod serve_group_test;

#[cfg(test)]
mod tests;
