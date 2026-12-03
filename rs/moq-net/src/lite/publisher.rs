use crate::driver::Transport;
use crate::transport::poll::Session as _;

use crate::model::record::Report;
use crate::model::track::{Hole, SourceStart};
use crate::{SessionError, datagram, frame, group, origin, track};
use rangemap::RangeMap;
use std::{
	borrow::Cow,
	collections::{HashMap, VecDeque},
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

use super::Version;

#[cfg(test)]
mod accounting_model;
pub(super) mod routed;

pub(super) struct PublisherConfig {
	/// The runtime that arms the publisher's timers.
	pub runtime: crate::clock::Deadlines,
	pub session: Transport,
	/// The origin we read local broadcasts from. Traffic stats are attributed
	/// through this handle: tag it with [`origin::Consumer::with_stats`] first.
	pub origin: origin::Consumer,
	pub version: Version,
	/// The peer's SETUP (lite-05+), shared with the subscriber half that reads
	/// it. Carries the peer's declared origin id for split-horizon serving.
	pub peer_setup: super::PeerSetup,
	/// Receive-side GOAWAY signal: recorded when the peer's Goaway stream arrives.
	pub goaway: crate::goaway::Protocol,
	/// The origin (hop) id assigned to the peer, used whenever the peer doesn't
	/// declare one itself. See `Client::with_peer_node`.
	pub peer_node: Option<Hop>,
	/// Our tokens' grants, which bound what we announce and serve, and the app's
	/// claim on answering the peer's tokens.
	pub auth: crate::auth::Link,
	/// What the default acceptor grants the peer's connection credential.
	pub peer_grant: crate::auth::Grant,
	/// The supervisor's estimate, which a PROBE stream follows.
	pub estimate: kio::ProducerPassive<crate::session::Estimate>,
	/// Whether we dialed: only then does a publication outside our grant abort.
	pub client: bool,
	/// Counts the subscriptions the peer holds, for the session's subscriptions peak.
	pub subscriptions: crate::session::Slots,
}

/// Context shared by every control-stream child.
struct Shared {
	client: bool,
	withdrawal: crate::session::Withdrawal,
	session: Transport,
	origin: origin::Consumer,
	self_origin: Hop,
	// The peer's SETUP, read for the origin id it declared. Used to serve the
	// peer from a source whose chain excludes them, keeping the data plane on
	// the same split-horizon rule as the announces we send them.
	peer_setup: super::PeerSetup,
	// The identity assigned to the peer (a fresh per-session id, or one the caller
	// pinned with `with_peer_node`), standing in wherever the
	// peer declines to declare one. Backs both the announce filter and the serving
	// origin, so a peer that names itself nowhere on the wire is still split-horizoned.
	peer_node: Option<Hop>,
	// The excluded origin handle, resolved once: the peer sends exactly one
	// SETUP, so its declared id never changes for the session.
	serving: std::sync::OnceLock<origin::Consumer>,
	priority: PriorityQueue,
	version: Version,
	goaway: crate::goaway::Protocol,
	auth: crate::auth::Link,
	peer_grant: crate::auth::Grant,
	// Control streams still serving the peer data, which a draining close waits for.
	owed: AtomicUsize,
	// The subscriptions the peer holds, counted for the stats peak.
	subscriptions: crate::session::Slots,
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
/// carry a `Subscriber Max Age`, but there it is a staleness tolerance only; Lite01/02 additionally get
/// an unbounded budget so nothing is dropped under them (they carry no max age, which decodes
/// as none), which must not read as a request to replay the whole cache on join.
///
/// `latest` is the newest group known once the track resolves, which a SUBSCRIBE can beat, as
/// one a relay serves from a copy still fetching upstream, or on lite-05 one sent alongside its
/// TRACK. It includes a largest the upstream's answer reported, whether or not the copy already
/// held a group, so a join starts at the same group warm or cold. A newer group the answer
/// brings later is not waited for. Lite01/02 keep the newest group on arrival, or a zero floor.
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

	/// Watches whether the session still lets us serve `broadcast` to the peer: our
	/// grant, and the ceiling on what the peer may subscribe to.
	fn gate(&self, broadcast: &crate::Path) -> crate::auth::Gate {
		crate::auth::Gate::new(self.auth.clone(), broadcast.clone(), crate::auth::Direction::Publish)
	}

	/// The routes a request for `identity` at `broadcast` resolves through when it names
	/// the node `node` that claims it: this node's own when it serves the claim itself,
	/// else the claim it follows to `node`. `None` when nothing reaches that node or the
	/// way would lead back to the peer. A request naming no node resolves through any
	/// route. Waits while the session the request would leave on has yet to serve the claim,
	/// whether or not the request names a node.
	fn poll_node_filter(
		&self,
		origin: origin::Consumer,
		broadcast: &crate::Path,
		identity: Option<&crate::Identity>,
		node: Option<crate::route::NodeId>,
		waiter: &kio::Waiter,
	) -> Poll<Option<origin::Consumer>> {
		let claim = origin.resolve(broadcast).zip(identity.cloned());
		let Some(node) = node else {
			// The node shows a peer's claim to the sessions it reaches before the session
			// serving it lands its route in the origin, each on its own task. A peer that
			// asks the moment it hears must find that route, not an origin without one.
			if let Some(claim) = claim {
				let _ = ready!(
					origin
						.route_node()
						.poll_forward(self.peer_setup.tag(), None, &claim, waiter)
				);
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
			origin.with_node(match via {
				crate::route::node::Via::Here => origin::NodeFilter::Own,
				crate::route::node::Via::Route { node } => origin::NodeFilter::Route { node },
			})
		}))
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
			return Poll::Ready(origin.clone());
		}
		// Pre-SETUP versions never declare an id, so only the assigned one applies.
		let declared = match self.version.has_setup_stream() {
			true => ready!(self.peer_setup.poll_hop(waiter)),
			false => None,
		};
		let origin = match declared.or(self.peer_node) {
			Some(peer) => self.origin.clone().excluding(peer),
			None => self.origin.clone(),
		};
		// A concurrent first resolution may have won the race; either value is
		// identical, so keep whichever landed.
		Poll::Ready(self.serving.get_or_init(|| origin).clone())
	}
}

/// The publisher half: accepts control streams and drives each as a child state
/// machine. Resolves only on a transport error; children never end the session.
pub(super) struct Publisher {
	shared: Arc<Shared>,
	// Cloned into each control-stream child that arms timers (PROBE, announce linger).
	runtime: crate::clock::Deadlines,
	// A dedicated accept handle: the poll interface takes `&mut self`, and the
	// shared context stays behind the Arc for the per-stream children.
	accept: Transport,
	// Each control child reaches the whole track model: the cell proves `Send + Sync` once
	// here, so the session driver's proof stays within the default recursion limit.
	children: SendCell<kio::Tasks<Control>>,
	/// Aborts the session on a publication outside our grant (dialing side only), boxed
	/// because a server holds none and its state is most of this struct.
	enforce: Option<Box<Enforce>>,
}

impl Publisher {
	pub fn new(config: PublisherConfig) -> Self {
		// Identity stamped onto outbound announce hops. Derived from the
		// origin we're consuming so it matches the local relay identity
		// across every session, required for cross-session loop detection.
		let self_origin = crate::Hop::from(config.origin.node());
		let accept = config.session.clone();
		let enforce = (config.client && config.version.has_auth()).then(Box::<Enforce>::default);
		Self {
			enforce,
			shared: Arc::new(Shared {
				client: config.client,
				withdrawal: Default::default(),
				session: config.session,
				// Serving the peer is not a local reader asking to discover anything.
				origin: config.origin.serving(),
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
				lister: crate::broadcast::Owner::new(),
				estimate: config.estimate,
				peer_target: kio::Producer::new(crate::bandwidth::Rate::ZERO),
				peer_targets: Default::default(),
				probe_streams: AtomicU64::new(0),
				held_datagrams: Default::default(),
			}),
			runtime: config.runtime,
			accept,
			children: SendCell::default(),
		}
	}
}

impl Publisher {
	/// What the session's route layer answers the peer from (lite-07). `routing` is
	/// whether this side's SETUP declared a Node ID.
	pub fn route_publish(&self, routing: bool) -> super::subscriber::route_stream::Publish {
		super::subscriber::route_stream::Publish {
			origin: self.shared.origin.clone(),
			auth: self.shared.auth.clone(),
			withdrawal: self.shared.withdrawal.clone(),
			routing,
		}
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
			match Stream::poll_accept(&self.accept, self.shared.version, waiter) {
				Poll::Ready(Ok(stream)) => {
					let stream = stream.with_stats(self.shared.origin.stats());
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
	/// Test shim: drive one announce-interest stream like the old `run_announce`.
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
		kio::wait(|waiter| run.poll(stream, origin, announced, waiter)).await
	}
}

/// One accepted control stream, dispatched on its first varint.
struct Control {
	shared: Arc<Shared>,
	// Handed to the children that arm timers (PROBE, announce linger).
	runtime: crate::clock::Deadlines,
	state: ControlState,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
)]
enum ControlState {
	/// Reading the stream's type.
	Start {
		stream: Stream<Transport, Version>,
	},
	Announce(AnnounceServe),
	Subscribe(RequestServe<SubscribeServe>),
	Fetch(RequestServe<FetchServe>),
	TrackInfo(RequestServe<TrackInfoServe>),
	Tracks(RequestServe<TracksServe>),
	Datagrams(RequestServe<DatagramServe>),
	Probe(ProbeServe),
	Auth(AuthServe),
	/// Decoding the peer's GOAWAY, surfaced through [`crate::Session::draining`].
	Goaway {
		stream: Stream<Transport, Version>,
	},
	Done,
}

impl kio::Task for Control {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			let err = lite::error::control(&mut self.shared.session.clone(), err);
			// A requester may give up before its request is even read: routine, like a
			// request cancelled later (`RequestServe::poll`).
			match is_cancel(&err) {
				true => tracing::debug!(%err, "control stream cancelled"),
				false => tracing::warn!(%err, "control stream error"),
			}
		}
		Poll::Ready(())
	}
}

impl Control {
	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				ControlState::Start { stream } => {
					let kind = match ready!(stream.reader.poll_decode::<lite::ControlType>(waiter)) {
						Ok(kind) => Some(kind),
						// The only way a type decodes invalid is an unknown value.
						Err(Error::Decode(crate::DecodeError::InvalidValue)) => None,
						Err(err) => return Poll::Ready(Err(err)),
					};
					let version = self.shared.version;
					// PROBE is lite-03+, GOAWAY lite-04+, the Track Stream lite-05+, FETCH lite-05/06 only,
					// and the Auth and Tracks Streams lite-07+.
					let kind = kind.filter(|kind| match kind {
						// Lite-07 says everything about routing on a unidirectional stream.
						lite::ControlType::Announce => !version.has_routes(),
						lite::ControlType::Probe => !matches!(version, Version::Lite01 | Version::Lite02),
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
						stream.writer.abort(&Error::Unsupported);
						return Poll::Ready(Ok(()));
					};
					self.state = match kind {
						lite::ControlType::Announce => {
							ControlState::Announce(AnnounceServe::new(self.shared.clone(), stream))
						}
						lite::ControlType::Subscribe => {
							ControlState::Subscribe(RequestServe::new(self.shared.clone(), stream))
						}
						lite::ControlType::Fetch => ControlState::Fetch(RequestServe::new(self.shared.clone(), stream)),
						lite::ControlType::Track => {
							ControlState::TrackInfo(RequestServe::new(self.shared.clone(), stream))
						}
						lite::ControlType::Tracks => {
							ControlState::Tracks(RequestServe::new(self.shared.clone(), stream))
						}
						lite::ControlType::Datagrams => {
							ControlState::Datagrams(RequestServe::new(self.shared.clone(), stream))
						}
						lite::ControlType::Probe => {
							ControlState::Probe(ProbeServe::new(self.shared.clone(), self.runtime.clone(), stream))
						}
						lite::ControlType::Auth => ControlState::Auth(AuthServe::new(self.shared.clone(), stream)?),
						lite::ControlType::Goaway => ControlState::Goaway { stream },
						lite::ControlType::Session => return Poll::Ready(Err(Error::UnexpectedStream)),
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
							.poll_decode_with(waiter, |r| { Ok(lite::Goaway::decode(r, version)?.uri.into_owned()) })
					)?;
					tracing::info!(uri_len = uri.len(), "received goaway");

					if !self.shared.client && !uri.is_empty() {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					let goaway = crate::goaway::Goaway {
						uri: uri.clone(),
						// moq-lite has no timeout field on the wire.
						timeout: None,
					};

					self.shared.goaway.record(goaway)?;
					return Poll::Ready(Ok(()));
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
		let res = ready!(self.poll_serve(waiter)).map_err(crate::auth::protocol_error);
		let err = match res {
			Ok(()) if self.unsupported => Error::Unsupported,
			Ok(()) => Error::Stream(StreamError::Cancel),
			Err(err) => {
				match &err {
					Error::Stream(StreamError::Cancel)
					| Error::Unsupported
					| Error::Stream(_)
					| Error::Session(_)
					| Error::Transport(_)
					| Error::IdleTimeout => {
						tracing::debug!(%err, "auth stream ended")
					}
					err => tracing::warn!(%err, "auth stream error"),
				}
				if let Some(stream) = self.stream.take() {
					stream.writer.abort(&err);
				}
				err
			}
		};
		if let Some(serving) = &self.serving {
			serving.end(err.clone());
		}
		if matches!(err, Error::ProtocolViolation) {
			self.shared.auth.close(err.clone());
			return Poll::Ready(Err(err));
		}
		Poll::Ready(Ok(()))
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let stream = self.stream.as_mut().expect("stream present");

		let issue = match &self.serving {
			Some(serving) => serving.issue.clone(),
			None => {
				let msg = ready!(stream.reader.poll_decode::<lite::Auth>(waiter))?;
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
							reason: Error::Unsupported.to_string(),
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
			if let Poll::Ready(res) = stream.reader.poll_read_chunk(waiter, 1).map(|res| {
				res.and_then(|chunk| match chunk {
					None => Ok(()),
					Some(_) => Err(Error::ProtocolViolation),
				})
			}) {
				match res {
					Ok(()) | Err(Error::Stream(crate::StreamError::Cancel)) => {}
					Err(err) => return Poll::Ready(Err(err)),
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
			crate::auth::Reply::Grant(grant) => {
				let now = kio::clock::wall();
				lite::AuthReply::Ok(lite::AuthOk {
					publish: grant.publish,
					subscribe: grant.subscribe,
					expires: grant.expires.map(|at| at.saturating_duration_since(now)),
				})
			}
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
				reason: Error::Unsupported.to_string(),
			}))?;
			return Ok(false);
		}
		Ok(true)
	}
}

/// Aborts the session when our origin announces a broadcast our grant does not
/// cover, instead of leaving it to wait for a subscription that never comes. See
/// [`crate::auth::Enforce`].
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
				self.announced.insert(origin.routes())
			}
		};
		let Some(path) = ready!(self.check.poll(&shared.auth, announced, waiter)) else {
			return Poll::Ready(Ok(()));
		};
		tracing::error!(
			broadcast = %crate::path::Rooted(shared.origin.root(), &path),
			"publishing outside our grant; closing the session"
		);
		let err = Error::Stream(StreamError::Unauthorized);
		shared.session.clone().close(
			crate::lite::error::to_session_code(&SessionError::from(&err)),
			&crate::auth::unauthorized_reason(&path),
		);
		Poll::Ready(Err(err))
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
		match res {
			Ok(()) => tracing::debug!("probe stream closed"),
			Err(err) => {
				self.stream.take().expect("stream present").writer.abort(&err);
				match err {
					// The session or the peer ended it cleanly: not an error for the control stream.
					Error::Stream(StreamError::Cancel) | Error::Session(crate::SessionError::Cancel) => {
						tracing::debug!(%err, "probe stream cancelled")
					}
					err => {
						tracing::warn!(%err, "probe stream error");
						return Poll::Ready(Err(err));
					}
				}
			}
		}
		Poll::Ready(Ok(()))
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
				match stream.reader.poll_decode_maybe::<lite::Probe>(waiter) {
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
			stream.reader.poll_decode::<lite::AnnounceRequest>(waiter)
		})?;
		let prefix: crate::Path = interest.prefix.clone();
		// The identity whose routes we filter out. Lite-04/05 carry it per
		// announce stream; lite-06+ reads the session-wide SETUP Hop
		// parameter, the same identity the subscribe path excludes. A peer that
		// declares nothing falls back to the identity the session assigned it.
		let assigned: Hop = self.shared.peer_node.unwrap_or(Hop::UNKNOWN);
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
			let res = ready!(run.poll(stream, origin, announced, waiter));
			if let Err(err) = res {
				Self::abort(&mut self.stream, origin.root(), err);
			}
			Poll::Ready(())
		});
		Poll::Ready(Ok(()))
	}

	/// End the stream on an error, quietly when the session is only closing.
	fn abort(stream: &mut Option<Stream<Transport, Version>>, prefix: &crate::Path, err: Error) {
		match &err {
			Error::Stream(StreamError::Cancel)
			| Error::Session(crate::SessionError::Cancel)
			| Error::Transport(_)
			| Error::IdleTimeout => {
				tracing::debug!(%prefix, "announcing cancelled");
			}
			err => {
				tracing::warn!(%err, %prefix, "announcing error");
			}
		}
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

			if let Poll::Ready(res) = stream.reader.poll_closed(waiter) {
				return Poll::Ready(res);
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

/// Whether an error means the stream was walked away from, rather than a fault worth a warning.
fn is_cancel(err: &Error) -> bool {
	// TODO better classify WebTransport errors.
	matches!(
		err,
		Error::Stream(StreamError::Cancel)
			| Error::Session(crate::SessionError::Cancel)
			| Error::Transport(_)
			| Error::IdleTimeout
	)
}

/// One kind of request stream (TRACK, SUBSCRIBE, FETCH), served by [`RequestServe`].
trait Request: Sized {
	/// Names the request in logs.
	const KIND: &'static str;
	/// Whether we answer the requester's FIN with our own. Otherwise we reset: the reply
	/// would end short, and a FIN there would read as a whole one.
	const GRACEFUL: bool;
	/// Whether the request counts toward the session's subscriptions peak while it is open.
	/// Its stream's credit, not a count, bounds how many the peer holds.
	const SUBSCRIPTION: bool = false;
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
	fn node(msg: &Self::Message) -> Option<crate::route::NodeId>;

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

	/// Write the reply: `Continue` after each unit of work, so the requester is checked
	/// between them even while work stays ready, and `Break` once all of it is buffered.
	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>>;
}

/// The update of a request that takes none: any byte after the request is a violation.
#[derive(Debug)]
enum NoUpdate {}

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
			let policy = lite::Policy::top(live.iter().map(|(_, range)| range.policy()));
			self.priority = policy.priority;
			self.order = policy.order;
		}
		Ok(self.with_ranges(ranges))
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
	// A subscription's place in the session's subscriptions peak.
	_subscription: Option<crate::session::Slot>,
	// Holds the session busy while a subscription or fetch is open.
	_working: Option<crate::session::Working>,
	// What resolves each update, seeded once the request decodes.
	history: Option<<R::Update as Resolve<R::Message>>::State>,
	// The updates that arrived before the reply started, folded into one.
	update: Option<Resolved<R>>,
	/// Ends the request, even mid-reply, once the session stops allowing its broadcast.
	gate: Option<crate::auth::Gate>,
	// Log context, filled in after the decode. Relative to the origin's root, so a path
	// too long under it is refused by the lookup, on this stream alone.
	broadcast: crate::Path,
	// Moved out of the message as the request starts; until then, read from the message.
	// See `RequestServe::track`.
	track: Cow<'static, str>,
	// A reply that always has another group ready still lets the session's other tasks run.
	budget: kio::coop::Budget,
	// The requester's update failed to decode: the peer's fault, unlike a failed reply.
	malformed: bool,
	// The requester cleanly FINed its send direction (accepted on lite-07 SUBSCRIBE: no further
	// updates, deliver the requested ranges and FIN once accounted for).
	peer_fin: bool,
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
			_subscription: None,
			_working,
			history: None,
			update: None,
			gate: None,
			broadcast: Default::default(),
			track: Default::default(),
			budget: kio::coop::Budget::new(32),
			malformed: false,
			peer_fin: false,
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
			// The peer's own malformed bytes are a control violation, even after request setup.
			Err(err) if matches!(self.state, RequestState::Decode) || self.malformed => Poll::Ready(Err(err)),
			Err(err) => {
				match &err {
					err if is_cancel(err) => {
						tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), "{} cancelled", R::KIND)
					}
					Error::Stream(StreamError::Unauthorized) => {
						tracing::info!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), "{} unauthorized", R::KIND)
					}
					Error::Stream(StreamError::Old) => {
						tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), "{} expired", R::KIND)
					}
					err => {
						tracing::warn!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %self.track(), %err, "{} error", R::KIND)
					}
				}
				self.stream.take().expect("stream present").writer.abort(&err);
				Poll::Ready(Ok(()))
			}
		}
	}

	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Some(gate) = &mut self.gate
			&& gate.poll_denied(waiter).is_ready()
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
					let msg = ready!(stream.reader.poll_decode_with(waiter, |r| R::decode(r, version)))?;
					self.history = Some(R::Update::state(&msg, version));
					let (broadcast, track) = R::target(&msg);
					self.broadcast = broadcast.clone();
					if R::SUBSCRIPTION {
						self._subscription = Some(self.shared.subscriptions.hold());
					}
					tracing::debug!(broadcast = %crate::path::Rooted(self.shared.origin.root(), &self.broadcast), track = %track, request = ?msg, "{} started", R::KIND);
					// Checked before anything is resolved, so a broadcast the session does not
					// allow is never served, not just cut off later.
					let mut gate = self.shared.gate(R::target(&msg).0);
					let denied = gate.poll_denied(waiter).is_ready();
					self.gate = Some(gate);
					self.state = RequestState::Resolve { msg, requesting: None };
					if denied {
						return Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)));
					}
				}
				RequestState::Resolve { msg, requesting } => {
					if requesting.is_none() {
						// The peer requested this exact path, so it has already seen an
						// announcement for it. The immediate lookup resolves it at once, is
						// served on demand by the route covering it (an `origin::Claim`), or
						// errors when there is none.
						let origin = ready!(self.shared.poll_serving_origin(waiter));
						let path = R::target(msg).0.clone();
						let filtered =
							self.shared
								.poll_node_filter(origin, &path, R::identity(msg), R::node(msg), waiter);
						let Some(origin) = ready!(filtered) else {
							return Poll::Ready(Err(Error::Unroutable));
						};
						*requesting = Some(origin.lookup(path, R::identity(msg)).into_inner());
					}
					let broadcast = ready!(requesting.as_ref().expect("requesting").poll_ok(waiter))?;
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
					self.state = RequestState::Serve(request);
				}
				RequestState::Serve(request) => {
					let step = request.poll(&self.shared, &mut stream.writer, waiter);
					// Parked, perhaps right after writing a frame: an acknowledgement then wakes
					// this to bill it.
					if step.is_pending() {
						stream.writer.poll_settle(waiter);
					}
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
					let closed = ready!(self.poll_closed(waiter));
					// Let go of the request now, not when the serve is dropped.
					self.state = RequestState::Finish {
						finished: true,
						stale: None,
					};
					// A FIN or a reset both end the requester's interest; only a stray byte
					// is a fault.
					if let Err(err) = closed
						&& !is_cancel(&err)
					{
						return Poll::Ready(Err(err));
					}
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
					// A transport ACK does not say the application read the tail, and a
					// receiver may drop unread bytes on close: the subscriber FINs once its
					// tail accounting settles, so wait for that unless it already FINed.
					if R::GRACEFUL && self.shared.version.waits_for_subscriber_fin() && !self.peer_fin {
						ready!(self.poll_closed(waiter))?;
					}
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
		let res = ready!(stream.reader.poll_decode_maybe::<R::Update>(waiter)).and_then(|update| {
			let Some(update) = update else { return Ok(None) };
			let history = self.history.as_mut().expect("seeded by the request");
			Ok(Some(update.resolve(history)?))
		});
		if let Err(err) = &res {
			self.malformed = matches!(err, Error::Decode(_));
		}
		Poll::Ready(res)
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

	fn node(msg: &Self::Message) -> Option<crate::route::NodeId> {
		msg.node
	}

	fn start(
		shared: &Shared,
		_: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let legacy = Legacy::new(shared.version, &broadcast, track);
		match broadcast.track(track) {
			Ok(track) => Ok(Self::Track(track.info().into_inner(), legacy, None)),
			Err(err) => Ok(Self::Datagrams(Legacy::datagrams(legacy, err)?)),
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
				Poll::Ready(Err(err)) => *self = Self::Datagrams(Legacy::datagrams(legacy.take(), err)?),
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

	fn node(msg: &Self::Message) -> Option<crate::route::NodeId> {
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
		let event = match ready!(self.tracks.poll_next(waiter))? {
			Some(crate::broadcast::TracksEvent::Added { name, info }) => lite::TracksEvent::Added {
				name: name.to_string().into(),
				info: match info {
					crate::broadcast::Listed::Track(info) => {
						lite::Listed::Track(lite::TrackInfo::serve(&info, shared.version))
					}
					crate::broadcast::Listed::Datagrams(info) => lite::Listed::Datagrams(info.into()),
				},
			},
			Some(crate::broadcast::TracksEvent::Removed { kind, name }) => lite::TracksEvent::Removed {
				kind,
				name: name.to_string().into(),
			},
			Some(crate::broadcast::TracksEvent::Finished { kind, name }) => lite::TracksEvent::Finished {
				kind,
				name: name.to_string().into(),
			},
			Some(crate::broadcast::TracksEvent::Synced) => lite::TracksEvent::Synced,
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
		priority: i8,
		/// Set once the track's info is known.
		send: Option<DatagramSend>,
	},
	/// The track finished: draining the in-flight group streams before the FIN.
	Drain {
		children: kio::Tasks<GroupServe>,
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
	const SUBSCRIPTION: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Subscribe<'static>;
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

	fn node(msg: &Self::Message) -> Option<crate::route::NodeId> {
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
		let track = match msg.meta {
			true => broadcast.track_meta(track),
			false => broadcast.track(track),
		};
		let track = match track {
			Ok(track) => track,
			Err(err) => return Ok(Self::datagrams(Legacy::datagrams(legacy, err)?, &msg, None)),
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
				consumer,
				priority,
				send,
				..
			} => {
				*priority = update.priority;
				consumer.set_priority(update.priority);
				if let Some(send) = send {
					send.steer(update.priority);
				}
			}
			// The track is over: nothing left to steer.
			Self::Drain { .. } => {}
		}
	}

	fn accepts_fin(version: Version) -> bool {
		version.keeps_subscribe_open()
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
						Poll::Ready(track) => track,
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
						Err(err) => {
							*self = Self::datagrams(Legacy::datagrams(legacy, err)?, &msg, update);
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
					let ranges = match shared.version.has_ranges() {
						true => Arc::new((0..).zip(msg.ranges.iter().map(Steering::of)).collect()),
						false => Default::default(),
					};
					let steer = Steer {
						priority: msg.priority,
						order: msg.order,
						ranges,
						inflight: Default::default(),
					};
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

					let latest = match shared.version {
						Version::Lite01 | Version::Lite02 => latest,
						_ => latest
							.max(track.latest_key())
							.max(track.peek_largest().map(|largest| largest.group)),
					};
					// A legacy start serves from the first group at or after it, so the cursor
					// never hands out the one before it: dropped here, it would stay consumed
					// when an update lowers the floor to reach it.
					let floor = cursor_floor(shared.version, bounds.groups().start(), latest).max(bounds.frames.floor);
					let mut run = TrackRun::new(sub, track, bounds, floor, steer_tx);
					run.datagrams = LegacyDatagrams::join(legacy, msg.id, msg.priority, timescale);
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
					priority,
					send,
				} => {
					if send.is_none() {
						let info = ready!(consumer.poll_info(waiter))?;
						let stats = consumer.delegate();
						*send = Some(DatagramSend::new(shared, *id, info, *priority, stats));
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
	/// a relayed broadcast's stays, and `Some(None)` once a handler refused it.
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
			let Ok(consumer) = this.broadcast.datagrams(&this.name) else {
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

	/// The datagram track to serve instead when the stream track's lookup failed with `err`,
	/// or `err` itself.
	fn datagrams(legacy: Option<Box<Self>>, err: Error) -> Result<datagram::Consumer, Error> {
		let Some(mut legacy) = legacy else {
			return Err(err);
		};
		if !matches!(err, Error::Stream(StreamError::NotFound)) {
			return Err(err);
		}
		let asked = match legacy.datagrams.take() {
			Some(asked) => asked,
			None => legacy.broadcast.datagrams(&legacy.name).ok(),
		};
		Ok(legacy.adopt(asked.ok_or(err)?))
	}
}

/// Lite-05/06: the datagram tracks this session's answered TRACKs hold, read from each
/// answer on. The requester reads TRACK_INFO as the publisher accepting the name, but the
/// datagrams flow on the SUBSCRIBE it sends alongside, a separate stream that can arrive
/// later. That SUBSCRIBE reads from a clone of the hold, keeping its position, rather than
/// from its own arrival, which would lose what was written in between. The requester keeps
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
	priority: i8,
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
		send: DatagramSend,
	},
	/// None will come, such as a name whose track ended or a key the wire cannot carry. The
	/// track is released, so its demand goes, while the end of the keys sent stays for the
	/// subscription's own.
	Ended { end: u64 },
}

impl LegacyDatagrams {
	/// The datagram track of the name `legacy` serves, for subscription `id` at `priority`
	/// of a stream track with `timescale`, or `None` when the version has no fallback or
	/// no datagram track is live. A relay holds one for each old-version stream track it
	/// subscribes to, so this asks no handler: a request would subscribe to the name again.
	/// The request's own ask joins only once answered, the track then being live.
	fn join(legacy: Option<Box<Legacy>>, id: u64, priority: i8, timescale: Option<crate::Timescale>) -> Option<Self> {
		let legacy = legacy?;
		let demand = legacy.broadcast.has_local_datagrams();
		let mut consumer = legacy.live()?;
		if demand {
			consumer.set_priority(priority);
		}
		Some(Self {
			demand,
			id,
			priority,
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

	/// Move the datagrams to the subscriber's new `priority`.
	fn steer(&mut self, priority: i8) {
		self.priority = priority;
		match &mut self.phase {
			DatagramPhase::Waiting(consumer) if self.demand => consumer.set_priority(priority),
			DatagramPhase::Sending { consumer, send } => {
				if self.demand {
					consumer.set_priority(priority);
				}
				send.steer(priority);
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
				send: DatagramSend::new(shared, self.id, info, self.priority, stats),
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
	fn new(shared: &Shared, id: u64, info: datagram::Info, priority: i8, stats: crate::stats::Scope) -> Self {
		let session = shared.session.clone();
		let group = session.send_group(crate::priority::group(priority, info.priority));
		Self {
			session,
			id,
			version: shared.version,
			stamp: Stamp {
				timescale: shared.version.wire_timescale(info.timescale),
			},
			publisher: info.priority,
			group,
			stats,
			end: 0,
		}
	}

	/// Move the subscription to the subscriber's new `priority`.
	fn steer(&mut self, priority: i8) {
		if let Some(group) = &mut self.group {
			group.set_priority(crate::priority::group(priority, self.publisher));
		}
	}

	/// Send one datagram over a QUIC datagram, newest first within the subscription. It is
	/// dropped, as a datagram may be anywhere, if its body doesn't fit the transport's
	/// datagram size or the transport has no room for it now.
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
		let options = SendOptions {
			group: self.group.as_ref(),
			priority: crate::priority::in_group(sequence, 0, Order::Descending),
		};
		if self.session.send_datagram(body, options).is_ok() {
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
	priority: i8,
	/// Set once DATAGRAMS_INFO is buffered.
	send: Option<DatagramSend>,
}

impl Request for DatagramServe {
	const KIND: &'static str = "datagrams";
	const GRACEFUL: bool = true;
	const SUBSCRIPTION: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Datagrams<'static>;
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

	fn node(msg: &Self::Message) -> Option<crate::route::NodeId> {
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
			priority: msg.priority,
			send: None,
		})
	}

	fn update(&mut self, update: lite::DatagramsUpdate) {
		self.priority = update.priority;
		self.consumer.set_priority(update.priority);
		if let Some(send) = &mut self.send {
			send.steer(update.priority);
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
			writer.buffer(&lite::DatagramsInfo::from(info))?;
			let stats = self.consumer.delegate();
			self.send = Some(DatagramSend::new(shared, self.id, info, self.priority, stats));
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

	/// Serve `msg` from the name's datagram track, at the priority of its latest `update`.
	fn datagrams(mut consumer: datagram::Consumer, msg: &lite::Subscribe<'static>, update: Option<LiveUpdate>) -> Self {
		let priority = update.map_or(msg.priority, |update| update.priority);
		consumer.set_priority(priority);
		Self::Datagrams {
			consumer,
			id: msg.id,
			priority,
			send: None,
		}
	}
}

/// Answers a FETCH stream: a single cached group, streamed in order.
#[allow(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
enum FetchServe {
	/// Waiting for the fetched group.
	Fetch {
		msg: lite::Fetch<'static>,
		fetching: track::Fetching,
	},
	/// Streaming the group's frames in order, their times counted from the group's start on
	/// lite-07, as the FETCH names it, and from 0 before.
	Serve {
		group: group::Consumer,
		stamp: Option<Stamp>,
		clock: lite::Clock,
		frame: Option<frame::Consumer>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<Objects>,
		batch_pos: usize,
		/// The `ietf` extension's object records, when negotiated and the track carries them.
		records: Option<lite::ietf::Records>,
	},
}

/// A batch of frames read for egress, each with what the wire needs beside it.
type Objects = arrayvec::ArrayVec<frame::Object, 8>;

impl Request for FetchServe {
	const KIND: &'static str = "fetch";
	// The response carries no header, so a run cut short would read as whole.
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

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeId> {
		msg.node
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
					// Before the group: a fetched group polled while this waited would be lost.
					let ietf = ready!(shared.peer_setup.poll_ietf(waiter));
					let group = ready!(kio::Task::poll(fetching, waiter))?.with_range(msg.start_frame..);

					// The response carries no header, so a short run is indistinguishable
					// from one that started elsewhere: only serve a range we can cover
					// exactly. `fetch_group` already positions the consumer, so this is a
					// belt-and-braces check on a promise the wire can't restate.
					if group.index() != msg.start_frame {
						return Poll::Ready(Err(Error::Lagged));
					}
					// The end is a serving cap only: the cached group runs to the end of
					// the group so it stays usable for anyone else (see
					// `group::Fetch::frame_start`). Only the end, so the start stays where
					// the check above found it.
					let mut group = group.with_end(msg.end_frame.and_then(|end| end.checked_add(1)));

					// Matches the timescale TRACK_INFO declared for the track.
					let stamp = Stamp::new(shared.version, group.timescale());
					// And its compression, which a lite-07 peer receives as stored.
					if shared.version.has_compression() {
						group = group.compressed();
					}
					writer.bill(group.delegate());
					let capped = msg.end_frame.is_some();
					// Only a track a moq-transport publisher made carries records.
					let records = (ietf && group.ietf().is_some()).then(|| lite::ietf::Records::new(capped));

					let clock = lite::Clock::new(shared.version, group.start, msg.start_frame);
					*self = Self::Serve {
						group,
						stamp,
						clock,
						frame: None,
						chunk: None,
						batch: Box::default(),
						batch_pos: 0,
						records,
					};
				}
				Self::Serve {
					group,
					stamp,
					clock,
					frame,
					chunk,
					batch,
					batch_pos,
					records,
				} => loop {
					// Parked on the transport, the group's budget still applies, as it does to
					// a subscription's Group Stream: flow control must not pin a stale reply.
					let Poll::Ready(flushed) = writer.poll_flush(waiter) else {
						return poll_given_up(group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					};
					flushed?;
					if let Some(records) = records {
						ready!(records.poll_state(writer, group, waiter))?;
					}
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
						let index = group.index() - batch.len() as u64 + *batch_pos as u64;
						let batched = &mut batch[*batch_pos];
						if let Some(records) = records {
							records.frame(writer, index, batched.fields.as_deref())?;
						}
						buffer_frame_info(
							writer,
							shared.version,
							batched.frame.timestamp,
							Body::Payload {
								size: batched.frame.payload.len() as u64,
								inflated: batched.inflated,
							},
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
							Poll::Ready(Ok(_)) => {
								// A finished group's end closes the response, which the FIN follows.
								match records {
									Some(records) => records.end(writer, group)?,
									None => {
										buffer_group_end(writer, shared.version, false, group, clock)?;
									}
								}
								return Poll::Ready(Ok(ControlFlow::Break(())));
							}
							Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
							Poll::Pending => {}
						}
						match ready!(group.poll_next_frame(waiter))? {
							Some(next) => {
								if let Some(records) = records {
									records.frame(writer, group.index() - 1, next.fields.as_deref())?;
								}
								buffer_frame_info(
									writer,
									shared.version,
									next.timestamp,
									Body::Payload {
										size: next.size,
										inflated: next.inflated,
									},
									*stamp,
									clock,
								)?;
								*frame = Some(next);
								return Poll::Ready(Ok(ControlFlow::Continue(())));
							}
							None => {
								// A finished group's end closes the response, which the FIN follows.
								match records {
									Some(records) => records.end(writer, group)?,
									None => {
										buffer_group_end(writer, shared.version, false, group, clock)?;
									}
								}
								return Poll::Ready(Ok(ControlFlow::Break(())));
							}
						}
					}
				},
			}
		}
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::frame::Frame;
	use crate::{Timestamp, broadcast};

	fn track_producer(name: impl Into<Arc<str>>) -> track::Producer {
		track::Producer::new(Arc::new(broadcast::Info::default()), name, crate::track::Info::timed())
	}

	/// A pre-06 wire is served from the live edge when it names no start: those drafts
	/// define an absent `Group Start` as the latest group, and Lite01/02 additionally get
	/// an unbounded budget (so nothing is dropped under them) that must not read as a
	/// request to replay the whole cache.
	#[test]
	fn a_pre06_wire_is_pinned_to_the_live_edge() {
		use futures::FutureExt;

		let producer = track_producer("test");
		for second in 0..3 {
			let mut group = producer.append_next().unwrap();
			group
				.write_frame(Frame::new(
					Timestamp::from_millis(second * 1000).unwrap(),
					b"x".to_vec(),
				))
				.unwrap();
			group.finish().unwrap();
		}

		// What run_subscribe hands the model for a Lite01/02 peer, which sends no budget at all.
		let served = || producer.subscribe(track::Subscription::default().with_max(None));
		let drain = |subscriber: &mut track::Subscriber| {
			let mut keys = Vec::new();
			while let Some(Ok(Some(group))) = subscriber.recv_group().now_or_never() {
				keys.push(group.start);
			}
			keys
		};

		let mut unpinned = served();
		assert_eq!(
			drain(&mut unpinned),
			vec![2, 1, 0],
			"the unbounded budget alone resolves to the whole cache"
		);

		let legacy = served();
		let mut legacy = legacy.with_range(cursor_floor(Version::Lite01, None, producer.latest_key())..);
		assert_eq!(drain(&mut legacy), vec![2]);

		// Lite03-05 declare a budget, but their drafts define it as a staleness tolerance
		// and an absent start as the latest group, so they are pinned all the same.
		let tolerant = producer.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(5)));
		let mut tolerant = tolerant.with_range(cursor_floor(Version::Lite05, None, producer.latest_key())..);
		assert_eq!(drain(&mut tolerant), vec![2]);

		// On lite-06 the declared budget is what resolves the start, so it stands.
		let declared = producer.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(5)));
		let mut declared = declared.with_range(cursor_floor(Version::Lite06, None, producer.latest_key())..);
		assert_eq!(drain(&mut declared), vec![2, 1, 0]);
	}

	/// An unfloored join adopts the first served group: the cursor rises to it, so a
	/// group created below it is not served. An explicit floor does not; see
	/// [`explicit_floor_delivers_a_late_lower_group`].
	#[kio::test]
	async fn start_floor_suppresses_late_lower_arrivals() {
		use futures::FutureExt;

		let mut producer = track_producer("test");
		let mut subscriber = producer.subscribe(None);

		let write = |producer: &mut track::Producer, key: u64| {
			let mut group = producer.create_empty(crate::group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(group.key_time(), b"x".to_vec())).unwrap();
			group.finish().unwrap();
		};

		// Group 7 arrives first: run_track resolves the start there and raises
		// the floor.
		write(&mut producer, 7);
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Group(group) => {
				assert_eq!(group.start, 7);
				subscriber.set_range(group.start..);
			}
			_ => panic!("expected the first group"),
		}

		// Group 5 lands late: below the resolved start, it must not be served.
		write(&mut producer, 5);
		assert!(
			recv_next(&mut subscriber, false).now_or_never().is_none(),
			"a group below the resolved start must be suppressed"
		);
	}

	/// The explicit-floor twin of [`start_floor_suppresses_late_lower_arrivals`].
	/// The subscription named group 0, so group 5 is still inside the floor when
	/// it is created after group 7.
	#[kio::test]
	async fn explicit_floor_delivers_a_late_lower_group() {
		let mut producer = track_producer("test");
		let mut subscriber = producer.subscribe(
			track::Subscription::default()
				.with_start(0)
				.with_max(std::time::Duration::from_secs(60)),
		);

		let write = |producer: &mut track::Producer, key: u64| {
			let mut group = producer.create_empty(crate::group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(group.key_time(), b"x".to_vec())).unwrap();
			group.finish().unwrap();
		};

		write(&mut producer, 7);
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Group(group) => assert_eq!(group.start, 7),
			_ => panic!("expected the first group"),
		}

		write(&mut producer, 5);
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Group(group) => assert_eq!(group.start, 5),
			_ => panic!("expected the late group above the floor"),
		}
	}

	#[kio::test]
	async fn recv_next_reports_future_boundary_before_finished() {
		let mut producer = track_producer("test");
		let mut subscriber = producer.subscribe(None);

		// The last group is 6 (exclusive 7), but only group 5 has been produced so far.
		producer
			.create_empty(group::Info { start: 5 })
			.unwrap()
			.finish()
			.unwrap();
		producer.finish_at(track::Position::group(7)).unwrap();

		// Group 5 is delivered first.
		match recv_next(&mut subscriber, true).await.unwrap() {
			Recv::Group(group) => assert_eq!(group.start, 5),
			_ => panic!("expected group 5"),
		}

		// With no more groups ready yet, the declared boundary surfaces even though the
		// track isn't finished (group 6 is still outstanding).
		match recv_next(&mut subscriber, true).await.unwrap() {
			Recv::Boundary(Boundary::End(7)) => {}
			_ => panic!("expected the future boundary"),
		}

		// The caller stops requesting the boundary once sent. The trailing group arrives,
		// then the track finishes.
		producer
			.create_empty(group::Info { start: 6 })
			.unwrap()
			.finish()
			.unwrap();
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Group(group) => assert_eq!(group.start, 6),
			_ => panic!("expected group 6"),
		}
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Finished => {}
			_ => panic!("expected finished once the boundary is reached"),
		}
	}

	/// Without SUBSCRIBE_ABORT on the wire, a cutoff is never sent as a clean boundary, which
	/// the subscriber would keep as the track's end: a local cutoff, reached at once, resets,
	/// and a range capped below it stays open.
	#[kio::test]
	async fn recv_next_resets_at_a_cutoff_without_subscribe_abort() {
		use futures::FutureExt;

		for (abort, capped) in [(false, false), (true, false), (false, true)] {
			let mut producer = track_producer("test");
			let subscriber = producer.subscribe(None);
			// A range that stops short of the cutoff is owed no error, nor told of it.
			let mut subscriber = match capped {
				true => subscriber.with_range(..3),
				false => subscriber,
			};
			producer.abort_at(track::Position::group(7), Error::App(7)).unwrap();
			let next = |subscriber: &mut track::Subscriber| {
				kio::wait(|waiter| poll_recv_next(subscriber, Admit::All, true, abort, waiter)).now_or_never()
			};
			match next(&mut subscriber) {
				Some(Ok(Recv::Boundary(Boundary::Abort(7, StreamError::App(7))))) if abort => {}
				None if capped => {}
				Some(Err(Error::App(7))) if !abort && !capped => {}
				other => panic!(
					"abort={abort} capped={capped}: unexpected {:?}",
					other.map(|res| res.map(|recv| matches!(recv, Recv::Finished)))
				),
			}
		}
	}

	/// A relay can ingest back-to-back groups micro-reordered (the upstream leg
	/// sends newest-first). The older group is cached and in demand, so serving
	/// must still deliver it; a key cursor would skip it permanently.
	#[kio::test]
	async fn recv_next_serves_late_arrival_after_newer_group() {
		use futures::FutureExt;

		let mut producer = track_producer("test");
		let mut subscriber = producer.subscribe(track::Subscription::default().with_max(Duration::from_secs(5)));

		producer
			.create_empty(group::Info { start: 2 })
			.unwrap()
			.finish()
			.unwrap();
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Group(group) => assert_eq!(group.start, 2),
			_ => panic!("expected group 2"),
		}

		// Group 1 lands after group 2 was already served.
		producer
			.create_empty(group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		match recv_next(&mut subscriber, false).now_or_never() {
			Some(Ok(Recv::Group(group))) => assert_eq!(group.start, 1),
			Some(_) => panic!("expected the late-arriving group"),
			None => panic!("the late-arriving group was skipped"),
		}

		// Staleness is the max delay window's job, not arrival order's: the track
		// still finishes normally afterward.
		producer.finish_at(track::Position::group(3)).unwrap();
		match recv_next(&mut subscriber, false).await.unwrap() {
			Recv::Finished => {}
			_ => panic!("expected finished"),
		}
	}
}

/// The announce loop: forwarding route announcements, metadata restarts, and
/// retractions onto the wire.
#[cfg(test)]
mod announce_test {
	use super::*;
	use crate::coding::{Decode, Reader};
	use crate::lite::test_transport::*;
	use crate::model::ProduceTest;
	use std::sync::Mutex;

	type TestPublisher = Publisher;

	const VERSION: Version = Version::Lite06;

	#[test]
	fn initial_replay_keeps_the_last_event_and_its_order() {
		let update = |prefix: &'static str, cost| crate::announce::Announce {
			prefix: crate::Path::try_from(prefix).unwrap(),
			route: origin::RouteInfo::new().with_cost(cost),
		};
		let events = [
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce: update("a", 1),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce: update("b", 2),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::Update,
				announce: update("a", 3),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce: update("c", 4),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::End,
				announce: update("b", 2),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::Restart,
				announce: update("c", 5),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::End,
				announce: update("c", 5),
			},
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce: update("b", 6),
			},
		];
		let initial: Vec<_> = super::super::replay::initial(events)
			.into_iter()
			.map(|update| (update.prefix, update.route.cost))
			.collect();
		assert_eq!(
			initial,
			vec![
				(crate::Path::from_static("a"), origin::Cost::new(3)),
				(crate::Path::from_static("b"), origin::Cost::new(6))
			]
		);
	}

	/// A lite-07 prefix too long to lie beneath the handle's root names nothing there,
	/// so the answer announces nothing rather than what the root holds.
	#[test]
	fn a_lite07_prefix_past_the_root_announces_nothing() {
		let origin = Hop::new(1).unwrap().produce();
		let root = "r".repeat(100);
		let _route = origin.announce(format!("{root}/x"), origin::RouteInfo::new()).unwrap();
		let consumer = origin.consume().scope(root.as_str(), &crate::Prefixes::all()).unwrap();
		let prefix = crate::Path::new(&"p".repeat(crate::Path::MAX_BYTES - 50)).unwrap();
		let mut answer = super::routed::Answer::alone(consumer);
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		answer.request(false, Vec::new(), vec![(prefix, true)]).unwrap();
		assert_eq!(
			sent(&mut answer),
			[
				lite::AnnounceBroadcast::Ok,
				lite::AnnounceBroadcast::Synced { prefix: 0 }
			]
		);
	}

	/// A lite-07 peer sends one edit at a time, names only prefixes its edits leave in
	/// effect, and asks for no prefix at or below another: each is a protocol violation.
	#[test]
	fn a_lite07_request_naming_no_prefix_or_nested_is_a_violation() {
		let path = |path: &str| crate::Path::new(path).unwrap();
		let origin = Hop::new(1).unwrap().produce();
		let answer = || super::routed::Answer::alone(origin.consume());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};

		// One edit at a time: a second before the first is answered, whole or its first
		// part, is refused, so a peer that never reads its answers leaves one edit here.
		let mut first = answer();
		first.request(false, Vec::new(), vec![(path("a"), false)]).unwrap();
		for more in [false, true] {
			let refused = first.request(more, Vec::new(), vec![(path("z"), false)]);
			assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
		}
		let oks = |answers: &[lite::AnnounceBroadcast]| {
			let oks = answers.iter().filter(|msg| **msg == lite::AnnounceBroadcast::Ok);
			oks.count()
		};
		assert_eq!(oks(&sent(&mut first)), 1);
		first.request(false, vec![0], vec![(path("b"), false)]).unwrap();
		assert_eq!(oks(&sent(&mut first)), 1);

		// A prefix that is not in effect, one asked for twice, and one below another.
		for (remove, add) in [
			(vec![0], Vec::new()),
			(Vec::new(), vec![path("b")]),
			(Vec::new(), vec![path("b/c")]),
			(Vec::new(), vec![path("")]),
			(Vec::new(), vec![path("x"), path("x/y")]),
		] {
			let add: Vec<_> = add.into_iter().map(|path| (path, false)).collect();
			let refused = first.request(false, remove.clone(), add.clone());
			assert!(matches!(refused, Err(Error::ProtocolViolation)), "{remove:?} {add:?}");
		}

		// A set past one message.
		let mut wide = answer();
		let long = "p".repeat(crate::Path::MAX_BYTES - 8);
		let add: Vec<_> = (0..80).map(|i| (path(&format!("{i:02}/{long}")), false)).collect();
		let refused = wide.request(false, Vec::new(), add.clone());
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");

		// An edit in parts takes effect, and is answered, only at its last.
		let mut parts = answer();
		parts.request(true, Vec::new(), vec![(path("a"), false)]).unwrap();
		assert!(parts.continuing());
		assert!(sent(&mut parts).is_empty());
		parts.request(false, Vec::new(), vec![(path("b"), false)]).unwrap();
		assert!(!parts.continuing());
		assert_eq!(sent(&mut parts)[0], lite::AnnounceBroadcast::Ok);
		// Its parts remove only what the set held before it, so not a prefix one adds.
		parts.request(true, vec![0], vec![(path("c"), false)]).unwrap();
		let refused = parts.request(false, vec![2], Vec::new());
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");

		// Parts fail as soon as their Adds alone pass the limit, or they remove more
		// prefixes than the set holds, before the last arrives.
		let mut wide = answer();
		wide.request(true, Vec::new(), add[..10].to_vec()).unwrap();
		let refused = wide.request(true, Vec::new(), add[10..].to_vec());
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
		let mut few = answer();
		let refused = few.request(true, vec![0, 1], Vec::new());
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
	}

	/// A lite-07 prefix wider than the grant is answered region by region: a claim above a
	/// region is presented at the region, and nothing outside the grant is told. A grant
	/// change is answered before the ANNOUNCE_OK of the next edit, even one that changes
	/// nothing, mounts beneath a newly granted region included; a narrowing loses what it
	/// no longer shows.
	#[kio::test]
	async fn a_lite07_prefix_wider_than_the_grant_is_answered_region_by_region() {
		let path = |path: &str| crate::Path::new(path).unwrap();
		let subtrees = |paths: &[&str]| -> crate::Prefixes {
			paths
				.iter()
				.map(|path| crate::Prefix::try_from(*path).unwrap())
				.collect()
		};
		let origin = Hop::new(1).unwrap().produce();
		let _above = origin.announce("a", origin::RouteInfo::new()).unwrap();
		let _ax = origin.announce("a/b/x", origin::RouteInfo::new()).unwrap();
		let _cy = origin.announce("c/y", origin::RouteInfo::new()).unwrap();
		let _outside = origin.announce("d/z", origin::RouteInfo::new()).unwrap();
		let _cam = origin.announce("src/cam", origin::RouteInfo::new()).unwrap();
		let consumer = (origin.mount("e/m", "src").unwrap())
			.scope("", &crate::Prefixes::all())
			.unwrap()
			.consume();
		let auth = crate::auth::Link::new(false);
		let limit = |paths: &[&str]| crate::auth::Grant {
			publish: crate::Prefixes::new(),
			subscribe: subtrees(paths),
			expires: None,
		};
		auth.handle().authorize(&limit(&["a/b"]));
		let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		// The paths the peer is told, each with how far above it its claim is.
		let mut decoder = lite::AnnounceDecoder::default();
		let mut started = |msgs: &[lite::AnnounceBroadcast]| -> Vec<(String, u64)> {
			let mut told = Vec::new();
			for msg in msgs {
				match msg {
					lite::AnnounceBroadcast::Start { suffix, claim, .. } => {
						let path = decoder.start(Some(suffix.clone())).unwrap().unwrap();
						told.push((path.to_string(), claim.item.above));
					}
					lite::AnnounceBroadcast::End { id, .. } => {
						decoder.end(*id).unwrap();
					}
					_ => {}
				}
			}
			told.sort();
			told
		};

		answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
		let first = sent(&mut answer);
		assert_eq!(first[0], lite::AnnounceBroadcast::Ok);
		let told = started(&first);
		// `a` covers the region from one segment above it; `c/y` and `d/z` lie outside.
		assert_eq!(told, [("a/b".to_string(), 1), ("a/b/x".to_string(), 0)], "{first:?}");
		assert_eq!(first.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 0 }));

		// The grant widens to `c` and the mount point `e`, unread until the next edit: the
		// edit changes nothing, and its ANNOUNCE_OK follows both.
		auth.handle().authorize(&limit(&["a/b", "c", "e"]));
		answer.request(false, Vec::new(), Vec::new()).unwrap();
		let widened = sent(&mut answer);
		let ok = widened.iter().position(|msg| *msg == lite::AnnounceBroadcast::Ok);
		assert_eq!(ok, Some(widened.len() - 1), "{widened:?}");
		let told = started(&widened);
		assert_eq!(
			told,
			[("c/y".to_string(), 0), ("e/m/cam".to_string(), 0)],
			"{widened:?}"
		);

		// Narrowed back, what it no longer shows is lost.
		auth.handle().authorize(&limit(&["a/b"]));
		answer.poll_permit(&waiter).unwrap();
		let narrowed = sent(&mut answer);
		let lost = narrowed
			.iter()
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { lost: true, .. }));
		assert_eq!(lost.count(), 2, "{narrowed:?}");

		// Widened to everything, the root replaces the region as what is read: `a/b/x` is
		// told again by the wider read rather than ended, and only the claim above the
		// region moves, lost where it was presented and told at its own path.
		auth.handle().authorize(&limit(&[""]));
		answer.poll_permit(&waiter).unwrap();
		let whole = sent(&mut answer);
		let ends: Vec<_> = (whole.iter())
			.filter_map(|msg| match msg {
				lite::AnnounceBroadcast::End { lost, .. } => Some(*lost),
				_ => None,
			})
			.collect();
		assert_eq!(ends, [true], "{whole:?}");
		let told = started(&whole);
		assert!(told.contains(&("a".to_string(), 0)), "{whole:?}");
		assert!(!told.iter().any(|(path, _)| path == "a/b/x"), "{whole:?}");
	}

	/// Grant changes queued before the answer drains each move the reads they queued, in
	/// order: one that keeps a region keeps its mount and claim, though a later one
	/// replaces that mount, and the claim every grant shows is never ended.
	#[kio::test]
	async fn lite07_grant_changes_queued_back_to_back_apply_in_order() {
		let path = |path: &str| crate::Path::new(path).unwrap();
		let origin = Hop::new(1).unwrap().produce();
		let _cam = origin.announce("src/m", origin::RouteInfo::new()).unwrap();
		let consumer = (origin.mount("a", "src").unwrap())
			.scope("", &crate::Prefixes::all())
			.unwrap()
			.consume();
		let auth = crate::auth::Link::new(false);
		let limit = |prefixes: &[&str]| crate::auth::Grant {
			publish: crate::Prefixes::new(),
			subscribe: prefixes
				.iter()
				.map(|prefix| crate::Prefix::try_from(*prefix).unwrap())
				.collect(),
			expires: None,
		};
		auth.handle().authorize(&limit(&["a", "x"]));
		let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};

		answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
		let first = sent(&mut answer);
		let starts = first
			.iter()
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
		assert_eq!(starts.count(), 1, "{first:?}");

		// `a` alone keeps the region `a`; `a/m` then reads `a/m` in place of `a`.
		auth.handle().authorize(&limit(&["a"]));
		answer.poll_permit(&waiter).unwrap();
		auth.handle().authorize(&limit(&["a/m"]));
		answer.poll_permit(&waiter).unwrap();
		let changed = sent(&mut answer);
		let ends = changed
			.iter()
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { .. }));
		assert_eq!(ends.count(), 0, "{changed:?}");
	}

	/// A grant that narrows before a prefix's SYNCED replaces the mount its initial set
	/// waits on with one beneath the narrower region, and SYNCED waits for that one too.
	#[kio::test]
	async fn a_lite07_mount_replaced_before_synced_still_holds_it() {
		let path = |path: &str| crate::Path::new(path).unwrap();
		let origin = Hop::new(1).unwrap().produce();
		let _cam = origin.announce("src/m/cam", origin::RouteInfo::new()).unwrap();
		let consumer = (origin.mount("a", "src").unwrap())
			.scope("", &crate::Prefixes::all())
			.unwrap()
			.consume();
		let auth = crate::auth::Link::new(false);
		let limit = |prefix: &str| crate::auth::Grant {
			publish: crate::Prefixes::new(),
			subscribe: crate::Prefix::try_from(prefix).unwrap().into(),
			expires: None,
		};
		auth.handle().authorize(&limit("a"));
		let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();

		answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
		// Narrowed before the mount at `a` sent its initial set: `a/m` is read in its place.
		auth.handle().authorize(&limit("a/m"));
		answer.poll_permit(&waiter).unwrap();
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		let msgs = wire.take_announces();
		let start = msgs
			.iter()
			.position(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
		let synced = msgs
			.iter()
			.position(|msg| *msg == lite::AnnounceBroadcast::Synced { prefix: 0 });
		assert!(start.is_some() && start < synced, "{msgs:?}");
	}

	/// A claim at a path above the scope is shown where it is presented: `a` under `a/x`, at
	/// the region one segment beneath it. One within the region is shown at its own path,
	/// and nothing is shown to a handle scoped to `a/y`, which shares no path with the grant.
	#[kio::test]
	async fn a_lite07_claim_above_what_the_scope_matches_is_shown() {
		let path = |path: &str| crate::Path::new(path).unwrap();
		let origin = Hop::new(1).unwrap().produce();
		let _a = origin.announce("a", origin::RouteInfo::new()).unwrap();
		let _deep = origin.announce("a/x/y", origin::RouteInfo::new()).unwrap();
		let _b = origin.announce("b", origin::RouteInfo::new()).unwrap();
		let auth = crate::auth::Link::new(false);
		auth.handle().authorize(&crate::auth::Grant {
			publish: crate::Prefixes::new(),
			subscribe: crate::Prefix::try_from("a/x").unwrap().into(),
			expires: None,
		});
		let waiter = kio::Waiter::noop();
		let disjoint = (origin.consume())
			.scope("", &crate::Prefix::try_from("a/y").unwrap().into())
			.unwrap();
		let shown = [("a/x".to_string(), 1), ("a/x/y".to_string(), 0)];
		for (consumer, asked, expected) in [
			(origin.consume(), "", &shown[..]),
			(origin.consume(), "a", &shown[..]),
			(disjoint, "", &[][..]),
		] {
			let log = Log::default();
			let mut wire = Wire {
				writes: log.writes.clone(),
				cursor: 0,
				version: Version::Lite07,
			};
			let mut writer = Writer::new(
				crate::transport::boxed::SendStream::new(SinkSend::new(log)),
				Version::Lite07,
			);
			let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
			answer.request(false, Vec::new(), vec![(path(asked), true)]).unwrap();
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			let msgs = wire.take_announces();
			let mut decoder = lite::AnnounceDecoder::default();
			let mut told: Vec<(String, u64)> = (msgs.iter())
				.filter_map(|msg| match msg {
					lite::AnnounceBroadcast::Start { suffix, claim, .. } => {
						let path = decoder.start(Some(suffix.clone())).unwrap().unwrap();
						Some((path.to_string(), claim.item.above))
					}
					_ => None,
				})
				.collect();
			told.sort();
			assert_eq!(told, expected, "{asked:?}: {msgs:?}");
			assert_eq!(msgs.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 0 }));
		}
	}

	/// A lite-07 edit removing a prefix and adding it again, as a peer changing its
	/// Hidden opt-in does, tells what a mount beneath it presents again under the new
	/// Prefix ID: both ends dropped the claim with the prefix, so nothing ends.
	#[kio::test]
	async fn a_lite07_prefix_asked_again_keeps_its_mount() {
		let origin = Hop::new(1).unwrap().produce();
		let _cam = origin
			.announce("tenant-a/public/cam", origin::RouteInfo::new())
			.unwrap();
		let consumer = (origin.mount("tenant-b/shared", "tenant-a/public").unwrap())
			.scope("tenant-b", &crate::Prefixes::all())
			.unwrap()
			.consume();
		let mut answer = super::routed::Answer::alone(consumer);
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		let shared = crate::Path::from_static("shared");
		answer
			.request(false, Vec::new(), vec![(shared.clone(), false)])
			.unwrap();
		kio::clock::sim::yield_now().await;
		let first = sent(&mut answer);
		let told = |msgs: &[lite::AnnounceBroadcast]| {
			let starts = msgs
				.iter()
				.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
			let ends = msgs
				.iter()
				.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { .. }));
			(starts.count(), ends.count())
		};
		assert_eq!(told(&first), (1, 0), "{first:?}");

		answer.request(false, vec![0], vec![(shared, true)]).unwrap();
		kio::clock::sim::yield_now().await;
		let again = sent(&mut answer);
		assert_eq!(again[0], lite::AnnounceBroadcast::Ok);
		assert_eq!(told(&again), (1, 0), "{again:?}");

		// Widened past the mount point, the claim is told once more, at the wider prefix.
		answer
			.request(false, vec![1], vec![(crate::Path::empty(), true)])
			.unwrap();
		kio::clock::sim::yield_now().await;
		let wider = sent(&mut answer);
		assert_eq!(wider[0], lite::AnnounceBroadcast::Ok);
		assert_eq!(told(&wider), (1, 0), "{wider:?}");
		assert_eq!(wider.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 2 }));
	}

	/// A lite-07 edit drops every claim within a prefix it removes at both ends, so a
	/// narrowing to a mount point and a widening back each tell the mount's claim again
	/// between the ANNOUNCE_OK and the SYNCED, and never end it.
	#[kio::test]
	async fn a_lite07_mount_claim_is_told_again_after_a_narrowing_and_a_widening() {
		let origin = Hop::new(1).unwrap().produce();
		let _cam = origin
			.announce("tenant-a/public/cam", origin::RouteInfo::new())
			.unwrap();
		let consumer = (origin.mount("tenant-b/shared", "tenant-a/public").unwrap())
			.scope("tenant-b", &crate::Prefixes::all())
			.unwrap()
			.consume();
		let mut answer = super::routed::Answer::alone(consumer);
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		answer
			.request(false, Vec::new(), vec![(crate::Path::empty(), true)])
			.unwrap();
		kio::clock::sim::yield_now().await;
		let mut first = sent(&mut answer);
		kio::clock::sim::yield_now().await;
		first.extend(sent(&mut answer));
		let shared = crate::Path::from_static("shared");
		let told = |msgs: &[lite::AnnounceBroadcast]| {
			(msgs.iter())
				.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }))
				.count()
		};
		assert_eq!(told(&first), 1, "{first:?}");

		// Narrowed to the mount point, then widened back to the root.
		for (remove, add, prefix) in [(0, shared.clone(), 1), (1, crate::Path::empty(), 2)] {
			answer.request(false, vec![remove], vec![(add, true)]).unwrap();
			kio::clock::sim::yield_now().await;
			let sent = sent(&mut answer);
			assert_eq!(sent.first(), Some(&lite::AnnounceBroadcast::Ok), "{sent:?}");
			assert_eq!(
				sent.last(),
				Some(&lite::AnnounceBroadcast::Synced { prefix }),
				"{sent:?}"
			);
			assert_eq!((told(&sent), sent.len()), (1, 3), "{sent:?}");
		}
	}

	/// A lite-07 claim covering the requested prefix from above is presented there with
	/// how far above it is, and a narrowing tells it again at the narrower prefix, one
	/// further above.
	#[kio::test]
	async fn a_lite07_narrowing_tells_a_covering_claim_further_above() {
		let origin = Hop::new(1).unwrap().produce();
		let _a = origin.announce("a", origin::RouteInfo::new()).unwrap();
		let mut answer = super::routed::Answer::alone(origin.consume());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		answer
			.request(false, Vec::new(), vec![(crate::Path::from_static("a/b"), false)])
			.unwrap();
		kio::clock::sim::yield_now().await;
		let mut first = sent(&mut answer);
		kio::clock::sim::yield_now().await;
		first.extend(sent(&mut answer));
		let above = |msgs: &[lite::AnnounceBroadcast]| -> Vec<u64> {
			(msgs.iter())
				.filter_map(|msg| match msg {
					lite::AnnounceBroadcast::Start { claim, .. } => Some(claim.item.above),
					_ => None,
				})
				.collect()
		};
		assert_eq!(above(&first), [1], "{first:?}");

		answer
			.request(false, vec![0], vec![(crate::Path::from_static("a/b/c"), false)])
			.unwrap();
		kio::clock::sim::yield_now().await;
		let sent = sent(&mut answer);
		assert_eq!(sent.first(), Some(&lite::AnnounceBroadcast::Ok), "{sent:?}");
		assert_eq!(above(&sent), [2], "{sent:?}");
		assert_eq!(
			sent.last(),
			Some(&lite::AnnounceBroadcast::Synced { prefix: 1 }),
			"{sent:?}"
		);
	}

	/// A lite-07 stream to a peer that exchanges no routes tells each claim it shows as
	/// the claim starts and ends, with no route or floor: a claim hidden from the peer
	/// is never told, and one its publisher withdrew ends as withdrawn, not lost.
	#[kio::test]
	async fn a_lite07_claim_is_told_only_while_shown() {
		let origin = Hop::new(1).unwrap().produce();
		let _stats = origin.announce(".stats/node", origin::RouteInfo::new()).unwrap();
		let mut answer = super::routed::Answer::alone(origin.consume());
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let waiter = kio::Waiter::noop();
		let mut sent = |answer: &mut super::routed::Answer| {
			answer.drain(&mut writer).unwrap();
			assert!(writer.poll_flush(&waiter).is_ready());
			wire.take_announces()
		};
		answer
			.request(false, Vec::new(), vec![(crate::Path::empty(), false)])
			.unwrap();
		assert_eq!(
			sent(&mut answer),
			[
				lite::AnnounceBroadcast::Ok,
				lite::AnnounceBroadcast::Synced { prefix: 0 }
			],
			"nothing shown"
		);

		let shown = origin.announce("x", origin::RouteInfo::new()).unwrap();
		// The origin feeds its node from a task.
		kio::clock::sim::yield_now().await;
		let announces = sent(&mut answer);
		assert!(
			matches!(announces.as_slice(), [lite::AnnounceBroadcast::Start { .. }]),
			"{announces:?}"
		);

		drop(shown);
		kio::clock::sim::yield_now().await;
		assert_eq!(sent(&mut answer), [lite::AnnounceBroadcast::End { id: 0, lost: false }]);

		let _again = origin.announce("y", origin::RouteInfo::new()).unwrap();
		kio::clock::sim::yield_now().await;
		let announces = sent(&mut answer);
		assert!(
			matches!(announces.as_slice(), [lite::AnnounceBroadcast::Start { .. }]),
			"{announces:?}"
		);
	}

	/// The hops stamped on every harness route.
	fn pub_hops() -> Hops {
		Hops::try_from(vec![Hop::new(9).unwrap()]).unwrap()
	}

	/// A cursor over the captured announce-stream bytes, decoding messages
	/// incrementally so each test step asserts exactly what it caused.
	struct Wire {
		writes: Arc<Mutex<Vec<u8>>>,
		cursor: usize,
		version: Version,
	}

	impl Wire {
		fn pending(&self) -> Vec<u8> {
			self.writes.lock().unwrap()[self.cursor..].to_vec()
		}

		/// Decode the AnnounceOk that opens the stream.
		fn take_ok(&mut self) -> lite::AnnounceOk {
			let buf = self.pending();
			let mut slice = &buf[..];
			let ok = crate::coding::decode_buf(&mut slice, self.version, |r, v| lite::AnnounceOk::decode(r, v))
				.expect("announce ok");
			self.cursor += buf.len() - slice.len();
			ok
		}

		/// Decode every announce message written since the last call.
		fn take_announces(&mut self) -> Vec<lite::AnnounceBroadcast> {
			let buf = self.pending();
			let mut slice = &buf[..];
			let mut msgs = Vec::new();
			while !slice.is_empty() {
				msgs.push(
					crate::coding::decode_buf(&mut slice, self.version, |r, v| lite::AnnounceBroadcast::decode(r, v))
						.expect("announce message"),
				);
			}
			self.cursor += buf.len();
			msgs
		}

		/// Assert nothing hit the wire since the last decode.
		fn assert_quiet(&self) {
			let pending = self.pending();
			assert!(pending.is_empty(), "unexpected wire bytes: {pending:?}");
		}
	}

	struct Harness {
		/// Held for the whole test: dropping the origin producer retracts every
		/// route under it, which would end the announce loop.
		origin: origin::Producer,
		/// The initial announcement; drop to retract, update to restart.
		announcement: crate::model::AnnounceProducer,
		wire: Wire,
		task: kio::clock::sim::JoinHandle<Result<(), Error>>,
	}

	impl Harness {
		/// Assert the loop is quiet *and* still alive. A panicked announce task
		/// also writes nothing, so silence alone would pass for the wrong reason
		/// (`kio::clock::sim::spawn` parks the panic in the handle until it's joined).
		fn assert_idle(&self) {
			self.wire.assert_quiet();
			assert!(!self.task.is_finished(), "the announce loop ended unexpectedly");
		}
	}

	async fn settle() {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}

	/// Announce one route with cost 7 and run the announce loop against it.
	async fn harness() -> Harness {
		harness_on(VERSION).await
	}

	/// [`harness`] on another version.
	async fn harness_on(version: Version) -> Harness {
		harness_with(version, None).await
	}

	/// A relay answers with what it holds now: an upstream still delivering its own
	/// initial set never delays the ANNOUNCE_OK, so a peer syncs with this relay.
	#[kio::test]
	async fn a_silent_upstream_never_delays_the_answer() {
		let origin = Hop::new(1).unwrap().produce();
		let _route = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
		// An upstream that never answers its announce request.
		let _silent = origin.clone().with_link(crate::origin::Link::Upstream).snapshot("");

		let log = Log::default();
		let writes = log.writes.clone();
		let consumer = origin.consume();
		assert!(!consumer.routes().is_synced(), "the relay itself is still syncing");
		let mut stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), VERSION),
			reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), VERSION),
		};
		let _task = kio::clock::sim::spawn(async move {
			let mut announced = consumer.routes();
			let self_origin = crate::Hop::from(consumer.node());
			TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, VERSION, None).await
		});
		settle().await;

		let mut wire = Wire {
			writes,
			cursor: 0,
			version: VERSION,
		};
		assert_eq!(wire.take_ok().active, 1, "answered with the current view");
		assert_eq!(wire.take_announces().len(), 1);
	}

	/// [`harness_on`], announcing under `auth`'s grant.
	async fn harness_with(version: Version, auth: Option<crate::auth::Link>) -> Harness {
		let origin = Hop::new(1).unwrap().produce();
		let announcement = origin
			.announce(
				"cam",
				crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7),
			)
			.unwrap();

		let log = Log::default();
		let writes = log.writes.clone();
		let consumer = origin.consume();
		let mut stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), version),
			reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), version),
		};
		let task = kio::clock::sim::spawn(async move {
			let mut announced = consumer.routes();
			let self_origin = crate::Hop::from(consumer.node());
			TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, version, auth).await
		});
		settle().await;

		let mut wire = Wire {
			writes,
			cursor: 0,
			version,
		};
		assert_eq!(
			wire.take_ok().active,
			if version.has_synced() { 0 } else { 1 },
			"initial count on old versions"
		);
		let mut initial = wire.take_announces();
		if version.has_synced() {
			assert_eq!(initial.pop(), Some(lite::AnnounceBroadcast::Synced { prefix: 0 }));
		}
		match initial.as_slice() {
			[lite::AnnounceBroadcast::Active { suffix, hops, cost, .. }] => {
				assert_eq!(suffix.rest.as_str(), "cam");
				assert_eq!(hops, &pub_hops());
				assert_eq!(*cost, crate::origin::Cost::new(7));
			}
			other => panic!("expected the initial announce, got {other:?}"),
		}

		Harness {
			origin,
			announcement,
			wire,
			task,
		}
	}

	/// A live announce goes out as an Active with a fresh id; its retraction
	/// references the id.
	#[kio::test]
	async fn announce_and_retract() {
		let mut h = harness().await;

		let late = h
			.origin
			.announce("mic", crate::origin::RouteInfo::new().with_hops(pub_hops()))
			.unwrap();
		settle().await;
		match h.wire.take_announces().as_slice() {
			[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "mic"),
			other => panic!("expected an announce, got {other:?}"),
		}

		drop(late);
		settle().await;
		match h.wire.take_announces().as_slice() {
			// "cam" took id 0 in the initial burst, so "mic" is id 1.
			[lite::AnnounceBroadcast::EndedId { id: 1 }] => {}
			other => panic!("expected the retraction, got {other:?}"),
		}
		h.assert_idle();
	}

	/// A metadata update restarts the advertisement in place, keeping its id.
	#[kio::test]
	async fn update_restarts_in_place() {
		let mut h = harness().await;

		h.announcement
			.update(crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(3))
			.unwrap();
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		match h.wire.take_announces().as_slice() {
			[lite::AnnounceBroadcast::Update { id: 0, hops, cost }] => {
				assert_eq!(hops, &pub_hops());
				assert_eq!(*cost, crate::origin::Cost::new(3));
			}
			other => panic!("expected a restart, got {other:?}"),
		}
		h.assert_idle();
	}

	/// An identical update never reaches the wire: the origin coalesces it away.
	#[kio::test]
	async fn identical_update_is_quiet() {
		let h = harness().await;
		h.announcement
			.update(crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7))
			.unwrap();
		settle().await;
		h.assert_idle();
	}

	/// A new best route the wire cannot tell apart (another session, same chain and
	/// cost) under another identity is another source, in either direction: an end and
	/// a fresh start.
	#[kio::test]
	async fn source_flip_restarts() {
		let mut h = harness_on(Version::Lite06).await;
		let route = crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7);
		let newer = h.origin.announce("cam", route.clone()).unwrap();
		// A restart waits out the update hold like an update.
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		let restarted = |msgs: Vec<lite::AnnounceBroadcast>| match msgs.as_slice() {
			[
				lite::AnnounceBroadcast::EndedId { .. },
				lite::AnnounceBroadcast::Active { suffix, .. },
			] => {
				assert_eq!(suffix.rest.as_str(), "cam")
			}
			other => panic!("expected a restart, got {other:?}"),
		};
		restarted(h.wire.take_announces());

		drop(newer);
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		restarted(h.wire.take_announces());
		h.assert_idle();
	}

	/// Costs past the wire ceiling clamp to the same value, so moving between them
	/// sends nothing.
	#[kio::test]
	async fn clamped_cost_change_is_quiet() {
		let mut h = harness().await;
		let route = |cost| crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(cost);
		h.announcement.update(route(u64::MAX)).unwrap();
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		assert_eq!(h.wire.take_announces().len(), 1, "expected the clamped restart");

		h.announcement.update(route(u64::MAX - 1)).unwrap();
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		h.assert_idle();
	}

	/// A route whose chain contains the excluded peer is invisible to that peer's
	/// announce stream (control-plane split horizon via the cursor).
	#[kio::test]
	async fn excluded_routes_are_filtered() {
		let peer = Hop::new(42).unwrap();
		let origin = Hop::new(1).unwrap().produce();

		let tainted = Hops::try_from(vec![peer]).unwrap();
		let _tainted = origin
			.announce("echoed", crate::origin::RouteInfo::new().with_hops(tainted))
			.unwrap();
		let _clean = origin
			.announce("local", crate::origin::RouteInfo::new().with_hops(pub_hops()))
			.unwrap();

		let log = Log::default();
		let writes = log.writes.clone();
		let consumer = origin.consume().excluding(peer);
		let mut stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), VERSION),
			reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), VERSION),
		};
		let task = kio::clock::sim::spawn(async move {
			let mut announced = consumer.routes();
			let self_origin = crate::Hop::from(consumer.node());
			TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, VERSION, None).await
		});
		settle().await;

		let mut wire = Wire {
			writes,
			cursor: 0,
			version: VERSION,
		};
		assert_eq!(wire.take_ok().active, 1, "only the clean route is announced");
		match wire.take_announces().as_slice() {
			[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "local"),
			other => panic!("expected the clean announce, got {other:?}"),
		}
		task.abort();
	}

	/// A route announced after the initial burst goes out as ANNOUNCE_START.
	#[kio::test]
	async fn late_route_emits_announce_start() {
		let mut h = harness().await;
		let _late = h
			.origin
			.announce("mic", crate::origin::RouteInfo::new().with_hops(pub_hops()))
			.unwrap();
		settle().await;
		match h.wire.take_announces().as_slice() {
			[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "mic"),
			other => panic!("expected ANNOUNCE_START, got {other:?}"),
		}
		h.assert_idle();
	}

	/// A cost past the wire ceiling is clamped rather than rejected.
	#[kio::test]
	async fn cost_clamps_to_the_wire_ceiling() {
		let mut h = harness().await;
		h.announcement
			.update(
				crate::origin::RouteInfo::new()
					.with_hops(pub_hops())
					.with_cost(u64::MAX),
			)
			.unwrap();
		kio::clock::sleep(crate::origin::Config::default().update_hold).await;
		settle().await;
		match h.wire.take_announces().as_slice() {
			[lite::AnnounceBroadcast::Update { cost, .. }] => {
				assert_eq!(*cost, crate::origin::Cost::MAX);
			}
			other => panic!("expected a clamped restart, got {other:?}"),
		}
	}
}

/// Buffer the per-frame timing prefix when the track advertises a timescale: a timestamp
/// delta, which lite-07's frame 0 omits. With `None` the field is omitted entirely, saving
/// the bytes on tracks where timing isn't meaningful (catalogs, control channels, IETF
/// transport).
///
/// `clock` carries the running baseline: the group's start on lite-07, else 0. The
/// model layer (`group::Producer::create_frame`) already converted a timed frame into
/// the track timescale, so its raw value goes straight onto the wire. Mirrors the
/// decode in the subscriber's `run_group`.
#[allow(
	clippy::too_many_arguments,
	reason = "one FRAME header's fields, each from its own source"
)]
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
		writer.frame(size);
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
		let timescale = self.timescale.ok_or(Error::TimestampMismatch)?;
		timestamp
			.convert(timescale)
			.map(|time| time.value())
			.map_err(|_| Error::BoundsExceeded(crate::coding::BoundsExceeded))
	}
}

/// What [`recv_next`] pulled from the one subscriber: the next group to serve, the track
/// declaring its exclusive final key, or the track finishing (the live edge having
/// reached that boundary).
#[allow(
	clippy::large_enum_variant,
	reason = "returned and matched at once, never stored, so boxing would only add an allocation per group"
)]
enum Recv {
	Group(group::Consumer),
	Boundary(Boundary),
	Finished,
}

/// The track's bound as the subscription forwards it.
#[derive(Debug)]
enum Boundary {
	/// SUBSCRIBE_END: the track's clean end, for good.
	End(u64),
	/// SUBSCRIBE_ABORT: where the publisher was cut off.
	Abort(u64, StreamError),
}

impl Boundary {
	/// The exclusive final group.
	fn group_mut(&mut self) -> &mut u64 {
		match self {
			Self::End(group) | Self::Abort(group, _) => group,
		}
	}

	fn response(self) -> lite::SubscribeResponse {
		match self {
			Self::End(group) => lite::SubscribeResponse::End(lite::SubscribeEnd { group }),
			Self::Abort(group, error) => lite::SubscribeResponse::Abort(lite::SubscribeAbort { group, error }),
		}
	}
}

/// The group boundary SUBSCRIBE_END carries. Lite cannot name a frame, so a mid-group end
/// rounds up past its group, whose own stream FIN says where it stops.
fn final_key(end: track::Position) -> u64 {
	end.final_key().unwrap_or(u64::MAX)
}

/// Where a finished read stopped: its clean end, or the cutoff it reached, which bounds what
/// the subscription is owed the same way.
fn finished_at(track: &mut track::Subscriber) -> Option<track::Position> {
	match track.poll_finished(&kio::Waiter::noop()) {
		Poll::Ready(Ok(fin)) => Some(fin),
		Poll::Ready(Err(_)) => track.cutoff().map(|(at, _)| at),
		Poll::Pending => None,
	}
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
///
/// When `abort` is set, a cutoff goes out as SUBSCRIBE_ABORT, and reaching it finishes like a
/// clean end. Otherwise reaching it is the error, which resets.
fn poll_recv_next(
	track: &mut track::Subscriber,
	admit: Admit,
	emit_boundary: bool,
	abort: bool,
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
			Poll::Ready(Err(_)) if abort && track.reached_cutoff() => groups_finished = true,
			Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			Poll::Pending => {}
		}
		// No live data ready: report the boundary (if declared) before signalling Finished, so a
		// future boundary reaches the subscriber while the trailing groups are still in flight.
		if emit_boundary && let Poll::Ready(res) = track.poll_finished(waiter) {
			let boundary = match (res, track.cutoff()) {
				(Ok(end), _) => Some(Boundary::End(final_key(end))),
				(Err(_), Some((at, err))) if abort => Some(Boundary::Abort(final_key(at), StreamError::from(&err))),
				// Without SUBSCRIBE_ABORT on the wire, a cutoff is only the reset reaching it. No
				// end goes out, which the subscriber would keep as the track's, nor a bare FIN, which
				// it takes as a violation: a range capped below it stays open until it is widened to
				// reach the reset, or cancelled.
				(Err(_), Some(_)) => return Poll::Pending,
				(Err(err), None) => return Poll::Ready(Err(err)),
			};
			if let Some(boundary) = boundary {
				return Poll::Ready(Ok(Recv::Boundary(boundary)));
			}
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
	kio::wait(|waiter| poll_recv_next(track, Admit::All, emit_boundary, true, waiter)).await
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
	group.start >= frames.floor && group.fetches_from(frames.start(group.start))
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
	/// The lowest group a legacy wire's start serves: its start names the first group at or
	/// after it, where the model's time start includes the group containing it.
	floor: u64,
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
	/// Each range ending partway through a group, by its index in `ranges`, with that group
	/// and the frame it stops before. [`Frames::stops`] keeps those no other range covers.
	stops: std::collections::BTreeMap<u64, (u64, u64)>,
}

impl Bounds {
	/// Read `ranges` as they arrived. Group IDs are group starts, so an absolute anchor and a
	/// time anchor both name a start. Lite-07 carries times, both ends inclusive, and a start
	/// partway through a group as an absolute one.
	///
	/// A `legacy` wire (one without ranges) means its start as the first group starting at
	/// or after it, never one before it that contains it, so the frames narrow to that
	/// floor (see [`Frames::floor`]); and its range with no start takes the start
	/// [`Self::legacy`] gives.
	fn new(ranges: &[lite::Range], legacy: Option<crate::track::Start>) -> Self {
		use crate::track::{Range, Start};

		let mut bounds = Self {
			ranges: Vec::with_capacity(ranges.len()),
			frames: Frames::default(),
			positions: Default::default(),
			placed: Default::default(),
			stops: Default::default(),
		};
		for range in ranges {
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
				Some(Start::Live { max: Some(max), .. }) => Some(max),
				_ => None,
			};
			let start = match range.start {
				None => legacy.unwrap_or(Start::Oldest),
				Some(lite::Anchor::Absolute(_)) if legacy_max.is_some() => Start::Live {
					min: Some(Duration::ZERO),
					max: legacy_max,
				},
				Some(lite::Anchor::Absolute(position)) => Start::Time(position.group),
				Some(lite::Anchor::Time(time)) => Start::Time(time),
				Some(lite::Anchor::Live { min, max }) => Start::Live { min, max },
				// Placed already, so its lag places nothing: it starts where it was placed and
				// expires as a live join under its max age.
				Some(lite::Anchor::Joined { max, .. }) => Start::Live {
					min: Some(Duration::ZERO),
					max,
				},
			};
			if legacy.is_some()
				&& let Some(lite::Anchor::Absolute(start)) = range.start
			{
				bounds.frames.floor = bounds.frames.floor.max(start.group);
			}
			let position = match range.start {
				Some(lite::Anchor::Absolute(start) | lite::Anchor::Joined { at: start, .. }) if start.frame != 0 => {
					Some((start.group, start.frame))
				}
				_ => None,
			};
			let joined = match range.start {
				Some(lite::Anchor::Joined { at, .. }) => Some(at.group),
				// Lite-07 Position matches the exact group (never falling back to an earlier group
				// whose span contains it), so place it directly. Pre-lite-07 named starts without a
				// max age are history floors, not exact placements.
				Some(lite::Anchor::Absolute(at)) if legacy.is_none() || legacy_max.is_some() => Some(at.group),
				_ => None,
			};
			let mut stop = None;
			let end = match range.end {
				None => None,
				Some(lite::Anchor::Absolute(end)) => match end.frame {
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
	/// `Subscriber Max Age` bounds the whole subscription; `None` on lite-07, which carries
	/// one on each live start instead.
	///
	/// An absent start takes every group still within that max age, or every group with none,
	/// as lite01/02 never carry one. Lite-06 resolves it there. Before lite-06 an absent start
	/// is the latest group, which [`TrackRun::start`] places as the floor once the source's feed
	/// says where it starts, so a group arriving ahead of an older one doesn't drop it, as a
	/// live join placed at the first arrival would. A named start with a max age is a live join
	/// placed there; without one, a history floor bounded by the publisher's max age.
	fn legacy(version: Version, max_delay: Option<Duration>) -> Option<crate::track::Start> {
		use crate::track::Start;
		if version.has_ranges() {
			return None;
		}
		Some(max_delay.map_or(Start::Oldest, Start::within))
	}

	/// Whether a subscription to these ranges over `version` is answered once they are
	/// covered, even with no group to resolve its start: lite-07 with every range bounded.
	fn ends(&self, version: Version) -> bool {
		version.has_ranges() && self.ranges.iter().all(|range| range.end.is_some())
	}

	/// The model's preferences for these ranges. A read of history the track reached adds no
	/// demand: the publisher's own fetches answer it.
	fn groups(&self) -> crate::track::Subscription {
		crate::track::Subscription {
			placed: self.placed.clone(),
			history: true,
			..crate::track::Subscription::default().with_ranges(self.ranges.iter().copied())
		}
	}

	/// These ranges by the Range IDs `ids` give them, in order.
	fn requested(&self, ids: impl IntoIterator<Item = u64>) -> Requested {
		let mut requested = Requested::default();
		for ((index, range), id) in (0..).zip(&self.ranges).zip(ids) {
			requested.insert(id, *range, self.placed.get(&index).copied());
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
	/// The ranges with no end, empty ones included.
	open: usize,
}

impl Requested {
	#[cfg(test)]
	fn new(ranges: impl IntoIterator<Item = (u64, crate::track::Range)>) -> Self {
		let mut requested = Self::default();
		for (id, range) in ranges {
			requested.insert(id, range, None);
		}
		requested
	}

	/// Hold `range` under Range ID `id`, a live join `placed` at that group.
	fn insert(&mut self, id: u64, range: crate::track::Range, placed: Option<u64>) {
		self.remove(id);
		if let Some(group) = placed {
			self.placed.insert(id, group);
		}
		self.count(&range, placed, 1);
		self.ranges.insert(id, range);
	}

	fn remove(&mut self, id: u64) {
		if let Some(range) = self.ranges.remove(&id) {
			let placed = self.placed.remove(&id);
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
		if range.end.is_none() {
			shift(&mut self.open);
		}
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
		self.open == 0
	}

	/// One past the highest Range ID held.
	#[cfg(test)]
	fn next(&self) -> u64 {
		self.ranges.last_key_value().map_or(0, |(id, _)| id + 1)
	}
}

/// The part of each group's rank a SUBSCRIBE_UPDATE can move.
#[derive(Clone, Debug, Default)]
struct Steer {
	/// The subscription's as a whole: what a group no live range wants goes out at, and the
	/// order the cursor hands groups out in.
	priority: i8,
	order: Order,
	/// Lite-07: each live range's own priority, order, and budget, by Range ID.
	ranges: Arc<std::collections::BTreeMap<u64, Steering>>,
	/// Lite-07: the Range IDs covering each group in flight when an update last edited the
	/// ranges, by group key, so a group already streaming goes out at the ranges wanting it now.
	inflight: Arc<std::collections::BTreeMap<u64, Vec<u64>>>,
}

/// Which groups a run's cursor hands out.
#[derive(Clone, Copy)]
enum Admit {
	/// None: a group waits for credit it can make room for, so the backlog waits in the cache.
	None,
	/// Any, in the subscription's order.
	All,
	/// Any, the group ranked highest by the policy it would go out at now first: one that gave
	/// way may wait among them, or the ranges rank at more than one policy.
	Best,
	/// Behind a group waiting for credit it cannot make room for, ranked here: the group ranked
	/// highest by the policy it would go out at now, if it outranks that one; see
	/// [`TrackRun::poll_track`].
	Above((i8, i64)),
}

/// The Range IDs of `track`'s ranges covering the group at `key`, for the policy it goes out
/// at; none when no range carries a policy of its own in `steer`, so the subscription's applies.
fn covering(steer: &Steer, track: &mut track::Subscriber, key: u64) -> Vec<u64> {
	match steer.ranges.is_empty() {
		true => Vec::new(),
		false => track.covering(key).into_iter().map(|(id, _)| id).collect(),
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

// Compared on every pass of every group stream, so an unchanged map is told by its pointer.
impl PartialEq for Steer {
	fn eq(&self, other: &Self) -> bool {
		self.priority == other.priority
			&& self.order == other.order
			&& (Arc::ptr_eq(&self.ranges, &other.ranges) || self.ranges == other.ranges)
			&& (Arc::ptr_eq(&self.inflight, &other.inflight) || self.inflight == other.inflight)
	}
}

impl Eq for Steer {}

impl Steer {
	/// The subscription's priority and order as a whole.
	fn whole(&self) -> lite::Policy {
		lite::Policy {
			priority: self.priority,
			order: self.order,
		}
	}

	/// Whether its ranges rank groups at more than one policy, so the next group in the
	/// subscription's order may not be its best.
	fn mixed(&self) -> bool {
		let mut policies = self.ranges.values().map(|steering| steering.policy);
		policies
			.next()
			.is_some_and(|first| policies.any(|policy| policy != first))
	}

	/// The policy and budget of the live range with Range ID `id`, `None` when it carries
	/// none of its own: before lite-07, or once retired.
	fn steering(&self, id: u64) -> Option<Steering> {
		self.ranges.get(&id).copied()
	}

	/// The policy a group goes out at, `covers` being the Range IDs covering it, each at its
	/// current budget, and `aged` the widest budget it is known to have aged past: the highest
	/// priority among the ranges still wanting it, at that priority's order, newest first
	/// breaking a tie. The subscription's as a whole when no range with a policy wants it.
	///
	/// Also returns the budget whose aging may lower that policy, `None` once none can: a
	/// range ranked below it wanting the group for longer.
	fn serving(&self, covers: &[u64], aged: Option<Duration>) -> (lite::Policy, Option<Duration>) {
		let wanting = || {
			(covers.iter())
				.filter_map(|id| self.steering(*id))
				.filter(move |steering| aged.is_none_or(|aged| steering.budget > aged))
				.map(|steering| (steering.policy, steering.budget))
		};
		let rank = |policy: &lite::Policy| (policy.priority, policy.order == Order::Descending);
		let Some(top) = wanting().map(|(policy, _)| policy).max_by_key(rank) else {
			return (self.whole(), None);
		};
		let lasts = (wanting().filter(|(policy, _)| *policy == top))
			.map(|(_, budget)| budget)
			.max()
			.expect("the top policy wants it");
		let outlasted = wanting().any(|(policy, budget)| policy != top && budget > lasts);
		(top, outlasted.then_some(lasts))
	}
}

/// The policy `group` goes out at now, as `steer` and how far the group `aged` past the
/// budgets of `covers` set it, registering `waiter` for the aging that would lower it.
fn poll_policy(
	steer: &Steer,
	covers: &[u64],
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

	/// Test shim: drive one group stream like the old `serve_group`, surfacing the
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
#[allow(
	clippy::large_enum_variant,
	reason = "one per subscription, held in its run loop, so boxing would only add an allocation"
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
		held_end: Option<lite::SubscribeResponse>,
	},
	/// Reported: delivery starts at this group.
	Started(u64),
}

/// A lite-07 subscription's answers, one per range.
struct Ranges {
	/// Each live range's answer, by Range ID.
	states: std::collections::BTreeMap<u64, RangeState>,
	/// How many of `states` still wait, so a pass with none waiting costs nothing.
	waiting: usize,
	delivery: Delivery,
	/// The narrowest max age the subscription asked as each drop it holds was given up, for
	/// delivery to resolve or for the first SUBSCRIBE_START, `Duration::MAX` with none held. An
	/// unjudged `OLD` among them names no wider, since a widening since never judged it.
	held_narrowest: Duration,
}

/// One lite-07 range's answer.
#[derive(Clone, Copy, Debug)]
enum RangeState {
	/// No SUBSCRIBE_START yet: the range as it was asked.
	Waiting(Unstarted),
	/// Answered by its SUBSCRIBE_START, or by SUBSCRIBE_END at group 0 on a track that ended
	/// before its first group.
	Started,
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
				states: Default::default(),
				waiting: 0,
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
			Self::Ranges(ranges) => ranges.waiting,
			_ => 0,
		}
	}

	/// The resolved start, if any.
	#[cfg(any(test, feature = "fuzz"))]
	fn resolved(&self) -> Option<u64> {
		self.from()
	}

	/// The groups held back for the start.
	#[cfg(any(test, feature = "fuzz"))]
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
		self.states.insert(id, RangeState::Waiting(asked));
		self.waiting += 1;
	}

	/// Forget range `id`: one retired before its start resolved is owed no SUBSCRIBE_START.
	fn retire(&mut self, id: u64) {
		if let Some(RangeState::Waiting(_)) = self.states.remove(&id) {
			self.waiting -= 1;
		}
	}

	/// Mark range `id` answered.
	fn answer(&mut self, id: u64) {
		if let Some(state) = self.states.get_mut(&id) {
			if matches!(state, RangeState::Waiting(_)) {
				self.waiting -= 1;
			}
			*state = RangeState::Started;
		}
	}

	/// The ranges still waiting, by Range ID, each as it was asked.
	fn waiting(&self) -> impl Iterator<Item = (u64, Unstarted)> + '_ {
		self.states.iter().filter_map(|(id, state)| match state {
			RangeState::Waiting(asked) => Some((*id, *asked)),
			RangeState::Started => None,
		})
	}

	/// The Range IDs still waiting, lowest first.
	fn waiting_ids(&self) -> Vec<u64> {
		match self.waiting {
			0 => Vec::new(),
			_ => self.waiting().map(|(id, _)| id).collect(),
		}
	}

	/// How range `id` was asked, while it waits.
	fn asked(&self, id: u64) -> Option<Unstarted> {
		match self.states.get(&id) {
			Some(RangeState::Waiting(asked)) => Some(*asked),
			_ => None,
		}
	}
}

/// A subscription's run loop: one subscriber cursor serving groups and SUBSCRIBE_UPDATE
/// messages, with a machine per group it serves, one at a time
/// waiting for stream credit.
struct TrackRun {
	ctx: Subscription,
	track: track::Subscriber,
	// The read cursor's floor and cap, assigned together on every move.
	floor: u64,
	cap: Bound<u64>,
	/// Broadcasts SUBSCRIBE_UPDATE priorities to the in-flight group machines.
	steer_tx: kio::Producer<Steer>,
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
	// A SUBSCRIBE_UPDATE this track cannot serve, such as a time anchor on a track the
	// peer was told is untimed, which ends the subscription.
	refused: Option<Error>,
	// Where delivery starts, which SUBSCRIBE_START reports.
	answer: Answer,
	/// Before lite-07: the history an update named, told already, to go out as drops one per
	/// step; see [`Self::name_history`].
	history: VecDeque<(Range<u64>, Hole)>,
	/// Before lite-07: where delivery first started, once a lowered start owes the drops below
	/// it; see [`Self::owed`].
	first_start: Option<u64>,
	/// Before lite-07: the keys [`Self::name_owed`] has walked, untold or not, contiguous.
	scanned: Range<u64>,
	end_sent: bool,
	// Lite-07 with every range bounded: once every group in its ranges is given up, it is
	// answered without a group to resolve its start, rather than left unanswered.
	bounded: bool,
	/// The one group waiting for stream credit. The rest of the backlog waits in the cache,
	/// which bills, ages, and evicts it, and the cursor's budget skips whatever went stale
	/// meanwhile: a machine per parked group would hold state for as long as the peer
	/// withholds credit. One that cannot make room gives way to a group that outranks it
	/// (see [`Self::stuck`]).
	opening: Option<GroupServe>,
	/// The group waiting for credit moved where it ranks, which the track side ranks against the
	/// cache before it may take credit.
	rerank: bool,
	/// A group that waited for credit gave way since the cursor last had nothing left to hand
	/// out, so the place refills by rank rather than in the subscription's order: see
	/// [`Self::give_way`].
	gave_way: bool,
	/// The groups with a stream, serving or awaiting the acknowledgement of their FIN.
	children: kio::Tasks<GroupServe>,
	/// The track side's last poll, if it parked; see [`Self::poll_step`].
	idle: Option<Box<Idle>>,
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
	fn new(range: &crate::track::Range, placed: bool) -> Self {
		use crate::track::Start;
		Self {
			joins: matches!(range.start, Start::Live { .. }) && !placed,
			live: (matches!(range.start, Start::Live { .. }) && !placed) || range.end.is_none(),
			oldest: range.start == Start::Oldest,
			time: range.time(),
		}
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
		steer_tx: kio::Producer<Steer>,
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
				ranges.ask(id, Unstarted::new(range, placed));
			}
		}
		Self {
			initial,
			unpinned,
			peer_fin: false,
			bounded,
			requested: bounds.requested(0..),
			frames: bounds.frames,
			positions: bounds.positions,
			stops: bounds.stops,
			refused: None,
			ctx,
			track,
			floor,
			cap,
			steer_tx,
			groups,
			answer,
			history: VecDeque::new(),
			first_start: None,
			scanned: 0..0,
			end_sent: false,
			opening: None,
			rerank: false,
			gave_way: false,
			children: kio::Tasks::new(),
			idle: None,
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
			datagrams.steer(upd.priority);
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
		let mut ranges = self.steer_tx.read().ranges.clone();
		if let lite::Applied::Edit {
			retired,
			added,
			retuned,
		} = &upd.ranges
			&& !(retired.is_empty() && added.is_empty() && retuned.is_empty())
		{
			let ranges = Arc::make_mut(&mut ranges);
			for id in retired {
				ranges.remove(id);
			}
			ranges.extend(
				added
					.iter()
					.chain(retuned)
					.map(|(id, range)| (*id, Steering::of(range))),
			);
		}
		// Read first: the edit moves them.
		let requested = self.requested.start();
		let widest = (!self.ctx.version.has_ranges()).then(|| self.track.subscription().widest());
		let edited = match upd.ranges {
			lite::Applied::Edit {
				retired,
				added,
				retuned,
			} => self.edit(retired, added, retuned),
			lite::Applied::Replace(ranges) => {
				let legacy = Bounds::legacy(self.ctx.version, upd.max_delay);
				self.replace_ranges(ranges, legacy)
			}
		};
		// A group already in flight goes out at the ranges wanting it now, which an edit may
		// retire, re-add under a new Range ID, or join.
		let inflight = match edited && !ranges.is_empty() {
			true => {
				let keys: Vec<u64> = (self.children.iter().chain(&self.opening))
					.map(|serve| serve.key)
					.collect();
				let mut covering = |key| (self.track.covering(key).into_iter().map(|(id, _)| id)).collect();
				Arc::new(keys.into_iter().map(|key| (key, covering(key))).collect())
			}
			false => self.steer_tx.read().inflight.clone(),
		};
		let steer = Steer {
			priority: upd.priority,
			order: upd.order,
			ranges,
			inflight,
		};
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
	/// widest it was: name the history below the first group the budget reaches, and below where
	/// delivery started, as one stale drop. The budget places delivery afresh, so the change judges
	/// that history again, which a rescan would name gap by gap and group by group, though the
	/// subscriber is owed none of it: a lite-06 track keyed by timestamp holds a gap per group,
	/// thousands a minute. Only the history this copy vouches for, from where a join with no budget
	/// would start: a relay's copy below where its own feed starts may still receive the groups a
	/// wider budget re-offers upstream, and the upstream's drops of the rest. Each group re-offered
	/// lowers the start as it is served, owing the gaps between them (see [`Self::lower_from`]).
	fn name_history(&mut self, before: Duration) {
		let budget = self.track.subscription().widest();
		// History an earlier change named that has yet to go out is judged again under this
		// update, whatever it changed, which may serve some of it or end before it: only the wire
		// settles a key for good.
		let pending = !self.history.is_empty();
		for (range, _) in std::mem::take(&mut self.history) {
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
		if vouched >= placed {
			return;
		}
		// The scan leaves what it reached below the start untold, so it is named with the rest
		// and the drop is one run per stretch untold. The wire is told, so these keys stay
		// settled, as every drop leaves them.
		let record = self.track.record_mut();
		let history = record.untold(vouched..placed);
		for gap in history.iter() {
			record.tell(gap.clone(), Report::Final);
		}
		let hole = Hole::stale(budget);
		self.history
			.extend(history.into_iter().map(|range| (range, hole.clone())));
	}

	/// Before lite-07, for a subscription naming no start: where delivery starts, below which no
	/// drop is owed. A budget change places its live join afresh, reaching back to the oldest
	/// group held, so the scan judges the whole history again, or after a change that landed
	/// before the SUBSCRIBE_START, everything the start left untold below it; a relay's front
	/// also learns of history below its copy's feed start from upstream. Those drops stay untold
	/// until a start lowered to them owes them, one per gap and stale group otherwise.
	fn drop_floor(&self) -> Option<u64> {
		match &self.answer {
			Answer::Single(Single::Started(from))
				if self.ctx.version.resolves_start() && self.requested.start().is_none() =>
			{
				Some(*from)
			}
			_ => None,
		}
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
	/// the ranges it names whatever else is live. Returns whether the ranges moved.
	///
	/// A range left live keeps where it resolved: the model keeps each by its Range ID, so it
	/// never places a live join again by a newer live edge, nor looks a time start up again in
	/// newer groups. A retuned range is the same range to the model at its new policy (and a
	/// join at its new max), resolved and placed where it was.
	fn edit(&mut self, retired: Vec<u64>, added: Vec<(u64, lite::Range)>, retuned: Vec<(u64, lite::Range)>) -> bool {
		let (mut positions, mut stopping) = (Vec::new(), Vec::new());
		let mut placed = std::collections::BTreeMap::new();
		let added: Vec<(u64, crate::track::Range)> = added
			.into_iter()
			.map(|(id, range)| {
				let bounds = Bounds::new(std::slice::from_ref(&range), None);
				positions.extend(bounds.positions.values().map(|position| (id, *position)));
				stopping.extend(bounds.stops.values().map(|stop| (id, *stop)));
				placed.extend(bounds.placed.values().map(|group| (id, *group)));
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
				let asked = Bounds::new(std::slice::from_ref(&range), None).ranges[0];
				let mut range = pins.remove(&id).or_else(|| self.requested.ranges.get(&id).copied())?;
				range.priority = asked.priority;
				range.order = asked.order;
				if let (crate::track::Start::Live { max, .. }, crate::track::Start::Live { max: retuned, .. }) =
					(&mut range.start, asked.start)
				{
					*max = retuned;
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
		};
		// A refusal leaves the model's ranges as they were, so this side keeps them too.
		if let Err(err) = self.track.edit(edit) {
			self.refused = Some(err);
			return false;
		}
		for id in &retired {
			self.requested.remove(*id);
			if let Some(ranges) = self.answer.ranges() {
				ranges.retire(*id);
			}
		}
		for (id, range) in pins.into_iter().chain(retuned) {
			self.requested.insert(id, range, placed.get(&id).copied());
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
			self.requested.insert(id, range, placed.get(&id).copied());
			self.unpinned.insert(id, due(&range, is_placed));
			if let Some(ranges) = self.answer.ranges() {
				ranges.ask(id, Unstarted::new(&range, is_placed));
			}
		}
		self.positions.extend(positions);
		self.stops.extend(stopping);
		if had || !self.positions.is_empty() {
			self.frames.first = first_frames(self.positions.values(), self.requested.ranges.values());
		}
		if stopped || !self.stops.is_empty() {
			self.frames.stops = stops(self.stops.values(), self.requested.ranges.values());
			self.ctx.outcomes.set_stops(&self.frames.stops);
		}
		moved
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
	fn replace_ranges(&mut self, ranges: Vec<(u64, lite::Range)>, legacy: Option<crate::track::Start>) -> bool {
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
		self.requested = bounds.requested(ids);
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
		let ids = ranges.waiting_ids();
		if ids.is_empty() {
			return Ok(false);
		}
		let asked: Vec<Unstarted> = ids.iter().map(|id| ranges.asked(*id).expect("waiting")).collect();
		let largest = self.settled_largest(finished, waiter);
		let per_range = self.per_range(waiter);
		// A received copy is never the source, so skip the serving-copy lookup there.
		let own = !per_range && self.track.reads_source(waiter);
		let resolved = self.track.resolved_keys(ids.iter().copied());
		let mut answers = Vec::new();
		let mut lowest = from;
		for ((id, asked), resolved) in ids.into_iter().zip(asked).zip(resolved) {
			if asked.live && largest == lite::Edge::Unknown {
				continue;
			}
			let start = match resolved {
				Some(resolved) => {
					// A live join placed behind where delivery started, further from the live edge
					// than the first ranges, starts at the history this hop vouches for from where it
					// was placed, even past groups its max expired, which delivery names as old, so a
					// wider max reads them later. So it does even once pinned there: the subscriber
					// reads its answer as the join's start, so its groups from there are owed, and
					// delivery now starts there too.
					// So does a range naming a group on a copy that places it as its upstream
					// answered. One reaching back there starts where the copy's feed does, once the
					// copy knows. Any other range starts no earlier than delivery, except on the
					// track's own publisher, whose groups are the source's answer: there it starts
					// where the source does (see [`track::Subscriber::source_start`]), so a relay's
					// fill reaching back past the live join is served the history the source still
					// keeps, and one in which no group will start has none.
					let source = match own && !asked.joins {
						true => Some((self.track).source_start(
							resolved.start,
							asked.reach(&resolved),
							resolved.end,
							waiter,
						)),
						false => None,
					};
					let start = match (asked.joins, source) {
						(true, _) => Some(self.track.join_start(resolved.start, Duration::MAX)),
						(false, Some(SourceStart::Empty)) => None,
						(false, Some(SourceStart::Named(at))) => Some(at),
						// Never below the floor, as a delivery an earlier range lowered would put it.
						(false, Some(SourceStart::At { floor, first })) => {
							let start = floor.max(from);
							Some(first.map_or(start, |first| first.min(start)))
						}
						(false, _) if per_range && resolved.floored => Some(resolved.start),
						(false, _) if per_range => match self.track.poll_start(waiter) {
							Poll::Ready(source) => Some(resolved.start.max(source.unwrap_or(from))),
							Poll::Pending if finished => Some(resolved.start.max(from)),
							Poll::Pending => continue,
						},
						(false, _) => Some(resolved.start.max(from)),
					};
					let start = start.filter(|start| resolved.end.is_none_or(|end| end > *start));
					if let Some(start) = start {
						lowest = lowest.min(start);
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
		if lowest < from {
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
		if self.opening.as_mut().is_some_and(|opening| opening.poll_rank(waiter)) {
			self.rerank = true;
			Idle::disarm(&mut self.idle);
		}
		let polled = match self.rerank {
			true => None,
			false => (self.opening.as_mut())
				.map(|opening| opening.poll_open(&mut self.ctx.session, self.ctx.group.as_ref(), waiter)),
		};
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
		// A retired machine releases its group, and the track side waits on the machines
		// to finish or cover the subscription, neither of which the track notifies.
		if self.children.len() < running {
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
		for span in whole {
			self.mark_served(span);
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
		// One per step, each once the last one flushed: a start lowered over a long history owes a
		// drop per run, which the subscriber's credit paces rather than a backlog buffered at once.
		if let Some((range, hole)) = self.history.pop_front() {
			self.buffer_hole(range, hole, writer)?;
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
		let polled = self.poll_track(writer, idle.waiter());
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
		if self.poll_forward_drop(true, writer, waiter)? || self.report_started(false, writer, waiter)? {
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
		let admit = match (&self.opening, self.stuck()) {
			// Free credit goes to the best group too where ranges rank at more than one policy.
			(None, _) if self.gave_way || self.ctx.steer_seen.mixed() => Admit::Best,
			(None, _) => Admit::All,
			(Some(_), None) => Admit::None,
			(Some(_), Some(waiting)) => Admit::Above(waiting),
		};
		let abort = self.ctx.version.has_abort();
		let polled = poll_recv_next(&mut self.track, admit, emit_boundary, abort, waiter);
		// With nothing left to hand out, no group that gave way waits unread.
		if polled.is_pending() && matches!(admit, Admit::Best) {
			self.gave_way = false;
		}
		// Ranked anew, the group still waiting may take credit once the cursor found no group to
		// take its place. Not before: a drop or start answered above returns ahead of the cursor,
		// and a boundary or a group passed over below leaves the next contender unlooked at.
		let reranked = std::mem::take(&mut self.rerank);
		if reranked && polled.is_pending() {
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		if let Poll::Ready(res) = polled {
			match res? {
				Recv::Group(group) => {
					// Never a second stream for a key this subscription already accounted
					// for (served or dropped, stale or not): a group re-created after its DROP,
					// or handed out again by a route the front switched to, stays dropped, since
					// the subscriber settled it for good.
					let key = group.start;
					if self.answer.emits_range() && self.track.record_mut().told(key) {
						self.rerank = reranked;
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
						self.rerank = reranked;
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
				Recv::Boundary(mut boundary) => {
					// The track declared its exclusive final key. Forward it now,
					// even if trailing groups (below it) are still in flight, then
					// keep serving them until the live edge reaches the boundary.
					self.end_sent = true;
					self.rerank = reranked;
					// Lite-05/06 carry the name's datagrams on this subscription, keyed in the
					// groups' space: the end covers the highest datagram sent, everything above
					// the stream's own end is dropped, and no later datagram is sent. Keys below
					// that end stay open, since the stream's groups may be in flight.
					if let Some(datagrams) = self.datagrams.take() {
						let (combined, span) = datagrams.settle(*boundary.group_mut());
						*boundary.group_mut() = combined;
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
					let end = boundary.response();
					match &mut self.answer {
						Answer::Single(Single::Waiting { held_end, .. }) => *held_end = Some(end),
						_ => writer.buffer(&end)?,
					}
				}
				Recv::Finished => {
					// A group waiting for credit is still in flight too. One whose open this pass
					// skipped to re-rank it gets that open now, since nothing is left to outrank it.
					if !self.children.is_empty() || self.opening.is_some() {
						return match reranked {
							true => Poll::Ready(Ok(ControlFlow::Continue(()))),
							false => Poll::Pending,
						};
					}
					// A verdict the read reached on its way to the end, such as a skip a copy it let
					// go of declared, goes out first: it is already answered, so no upstream wait
					// holds it back, and the drops below name not found only what is left.
					if self.poll_forward_drop(false, writer, waiter)? {
						return Poll::Ready(Ok(ControlFlow::Continue(())));
					}
					// A relay's copy places a range only as its upstream would, so one its upstream
					// has yet to answer may start below every group held: nothing it owes is final
					// until then.
					if self.awaits_upstream(waiter) {
						return Poll::Pending;
					}
					// Lite-07 sends no FIN to say nothing was served, so a track that ended
					// before any group resolved the start still says where delivery starts,
					// and the drops below then account for every group. One that ended before
					// its first group is answered by its SUBSCRIBE_END at 0 alone.
					let mut answered = false;
					if self.ctx.version.keeps_subscribe_open()
						&& self.answer.is_unresolved()
						&& let Some(fin) = finished_at(&mut self.track)
					{
						match final_key(fin) {
							0 => self.answer_empty(),
							fin => {
								self.resolve_held(fin, writer)?;
								answered = true;
							}
						}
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
							writer.buffer(&end)?;
						}
						return Poll::Ready(Ok(ControlFlow::Break(())));
					}
					// Lite-07 leaves the stream open past SUBSCRIBE_END until the subscriber FINs:
					// once the subscriber has FINed (either upfront in one-shot mode or now), close
					// cleanly after any remaining drops flush.
					if !dropped {
						if self.peer_fin {
							return Poll::Ready(Ok(ControlFlow::Break(())));
						}
						return Poll::Pending;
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
		// A bounded subscription none of whose groups can be served has no group to resolve
		// its start: answer it now, with the drops held for that start, so the subscriber
		// learns every group's fate without a FIN.
		if self.unservable() {
			self.resolve_held(self.floor, writer)?;
			// No group can resolve a range still waiting either.
			self.report_started(true, writer, waiter)?;
			return Poll::Ready(Ok(ControlFlow::Continue(())));
		}
		// One-shot bounded SUBSCRIBE (subscriber already FINed): close cleanly once every
		// range is answered, every group stream has drained, and every group is accounted for.
		if self.peer_fin
			&& self.bounded
			&& self.opening.is_none()
			&& self.children.is_empty()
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
		let ids = ranges.waiting_ids();
		if self.track.resolved_keys(ids).iter().all(Option::is_some) {
			return false;
		}
		// Pending while a range waits on the copy to place it, which the copy's answer wakes.
		self.track.poll_start(waiter).is_pending()
	}

	/// Lite-07, on a track that ended before its first group: its SUBSCRIBE_END at group 0
	/// answers every range, so none waits for a start, and nothing given up is owed.
	fn answer_empty(&mut self) {
		let Some(ranges) = self.answer.ranges() else {
			return;
		};
		for id in ranges.waiting_ids() {
			ranges.answer(id);
		}
		ranges.delivery = Delivery::Answered { from: 0 };
	}

	/// Whether a bounded subscription still unanswered has given up every group its ranges
	/// name.
	fn unservable(&mut self) -> bool {
		let Answer::Ranges(Ranges {
			delivery: Delivery::Unresolved { served: None, skipped },
			..
		}) = &self.answer
		else {
			return false;
		};
		self.bounded && self.opening.is_none() && self.track.covered(self.floor, skipped)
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

	/// Lite-05+ names a key as soon as this cursor gives it up; whether one was taken.
	/// Before SUBSCRIBE_START there is no owed range yet, so the eventual start accounts
	/// for it instead, including ranges skipped while finding the first servable group.
	/// Without `probe`, only collects runs a read already gave up; see
	/// [`track::Subscriber::poll_queued_drop`].
	fn poll_forward_drop(
		&mut self,
		probe: bool,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Result<bool, Error> {
		if !self.answer.emits_range() {
			return Ok(false);
		}
		let polled = match probe {
			true => self.track.poll_drop(waiter),
			false => self.track.poll_queued_drop(waiter),
		};
		let Poll::Ready((mut range, hole)) = polled else {
			return Ok(false);
		};
		// Below where delivery starts, only a final run reaching up to it is named, as
		// [`Self::name_skipped`] names it at the join: one learned after the start resolved still
		// tells the subscriber the start's group has nothing before it. The rest stays untold until
		// a start lowered to it owes it, a stale one too, which a wider budget may still serve.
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
				self.forward_range(range, hole, writer)?;
			}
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
		ranges.answer(start.id);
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
		self.release_held();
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
		let Some(fin) = finished_at(&mut self.track) else {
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
	fn starts(&mut self, start: u64) -> Vec<(u64, Option<u64>)> {
		let Some(ranges) = self.answer.ranges() else {
			return Vec::new();
		};
		let asked: Vec<(u64, Unstarted)> = ranges.waiting().filter(|(id, _)| *id < self.initial).collect();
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
		// A range reaching back to the oldest group, on a copy placing each range as its
		// upstream answered it, starts where the copy's feed does, which it may not know yet.
		let per_range = self.per_range(&kio::Waiter::noop());
		let reaches = per_range && self.track.poll_start(&kio::Waiter::noop()).is_pending();
		let own = !per_range && self.track.reads_source(&kio::Waiter::noop());
		let mut starts = Vec::new();
		for ((id, asked), resolved) in asked.into_iter().zip(resolved) {
			let (from, end) = match resolved {
				// A live join starts at the history this hop vouches for from where it was placed,
				// whatever its max, which may be below where delivery starts: a relay serves first
				// the groups it holds, before those the join is owed arrive.
				Some(resolved) => match asked.joins {
					true => (self.track.join_start(resolved.start, Duration::MAX), resolved.end),
					false if reaches && !resolved.floored => continue,
					// On the track's own publisher, at the keys the source names from where it
					// starts, as a range an update adds starts (see [`Self::report_started`]).
					false
						if own
							&& let SourceStart::Named(at) = (self.track).source_start(
								resolved.start,
								asked.reach(&resolved),
								resolved.end,
								&kio::Waiter::noop(),
							) =>
					{
						(at, resolved.end)
					}
					// Never below a time start's time, which would name a group as containing it.
					false
						if resolved.end.is_some_and(|end| end <= start)
							&& self.track.reads_source(&kio::Waiter::noop()) =>
					{
						(asked.reach(&resolved), resolved.end)
					}
					false => (resolved.start.max(start), resolved.end),
				},
				// A time start still waiting at or below the floor, as an update before the start
				// leaves one: whichever group contains it is out of range, so the range starts
				// where delivery does, the answer placing it would give.
				None => match waiting.find(|(key, _)| *key == id).and_then(|(_, waits)| waits) {
					Some((time, end)) if time <= self.floor => (start, end),
					_ => continue,
				},
			};
			starts.push((id, end.is_none_or(|end| end > from).then_some(from)));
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
	/// `none` when no range starts anywhere, never above a group lite-07 already served while
	/// delivery was unresolved, as [`Self::start`] does.
	fn resolve_held(
		&mut self,
		none: u64,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) -> Result<(), Error> {
		let start = match self.ctx.version.has_ranges() {
			true => self.starts(self.floor).into_iter().filter_map(|(_, start)| start).min(),
			false => None,
		};
		let served = match &self.answer {
			Answer::Ranges(Ranges {
				delivery: Delivery::Unresolved { served, .. },
				..
			}) => *served,
			_ => None,
		};
		let start = start.unwrap_or(none);
		self.resolve(served.map_or(start, |served| served.min(start)), writer)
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
		let Some(ranges) = self.answer.ranges() else {
			return Ok(false);
		};
		let oldest: Vec<u64> = ranges
			.waiting()
			.filter(|(_, asked)| asked.oldest)
			.map(|(id, _)| id)
			.collect();
		if oldest.is_empty() {
			return Ok(false);
		}
		// A track that ended before its first group is answered by its end alone.
		if self.largest(waiter) != lite::Edge::Empty || self.track.poll_finished(&kio::Waiter::noop()).is_ready() {
			return Ok(false);
		}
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
				self.name_skipped(start, &skipped, writer)?;
				// An end declared while this start was held follows it.
				if let Some(end) = held_end {
					writer.buffer(&end)?;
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
		for (id, at) in self.starts(start) {
			let asked = self
				.answer
				.ranges()
				.and_then(|ranges| ranges.asked(id))
				.expect("waiting");
			if asked.live && largest == lite::Edge::Unknown {
				continue;
			}
			// A live join placed below where delivery starts moves delivery down to it.
			lowest = at.map_or(lowest, |at| lowest.min(at));
			self.buffer_start(lite::SubscribeStart { id, start: at, largest }, writer)?;
		}
		if let Some(ranges) = self.answer.ranges() {
			ranges.delivery.lower(lowest);
		}
		// A range an update added before this start is answered with it, before the drops
		// below, which a subscriber reads only once a range has started.
		self.report_started(false, writer, &kio::Waiter::noop())?;
		let from = self.answer.from().expect("resolved above");
		self.name_skipped(from, &skipped, writer)?;
		// Sent now unless still withheld for the first START, which releases them then.
		let withheld = self
			.answer
			.ranges()
			.is_some_and(|ranges| matches!(&ranges.delivery, Delivery::Withheld { held, .. } if !held.is_empty()));
		if !withheld {
			self.release_held();
		}
		Ok(())
	}

	/// The held drops went out, so the bound they were held under caps no later one: it is
	/// below `Duration::MAX` only while some drop is held.
	fn release_held(&mut self) {
		if let Some(ranges) = self.answer.ranges() {
			ranges.held_narrowest = Duration::MAX;
		}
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
	fn name_skipped(
		&mut self,
		start: u64,
		skipped: &RangeMap<u64, Hole>,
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
		// On lite-07, a subscription can also name disjoint history ranges below `reach` whose
		// groups were already given up before delivery resolved: forward their drops too so the
		// subscriber settles those ranges with the same verdict as a direct reader.
		let mut send = rangemap::RangeSet::new();
		send.insert(reach..u64::MAX);
		if self.ctx.version.has_ranges() {
			for range in self.requested.ranges.values() {
				let track::Start::Time(from) = range.start else {
					continue;
				};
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

	/// The rank of the group waiting for stream credit, if it cannot make room among this
	/// subscription's streams: it ranks below every one it could take over, none included, so a
	/// group that outranks it takes its place, while one that outranks a stream would take that
	/// stream over now. With none of its own, it waits on other subscriptions' credit, which a
	/// higher-ranked group may preempt where it may not. A finished stream waiting for its
	/// acknowledgement can't be taken over, so it isn't ranked.
	fn stuck(&self) -> Option<(i8, i64)> {
		let waiting = self.opening.as_ref()?.rank();
		let mut held = (self.children.iter())
			.filter(|serve| serve.serving())
			.map(GroupServe::rank);
		held.all(|held| held > waiting).then_some(waiting)
	}

	/// The Range IDs covering the group at `key`; see [`covering`].
	fn covering(&mut self, key: u64) -> Vec<u64> {
		covering(&self.ctx.steer_seen, &mut self.track, key)
	}

	/// Take the group waiting for stream credit out of line, for one that outranks it, and give
	/// it back to the cache unread: congestion never gives up a group a range still wants. The
	/// cursor hands it out again while it is cached and wanted, and its budget and the cache
	/// account for it as for any group never handed out. At most one group per subscription
	/// waits for credit.
	fn give_way(&mut self) {
		let Some(waiting) = self.opening.take() else {
			return;
		};
		let key = waiting.key;
		tracing::debug!(subscribe = self.ctx.id, track = %self.ctx.track_name, key, "giving way to a higher-ranked group");
		waiting.give_way();
		if self.answer.emits_range() {
			debug_assert!(!self.track.record().folded(key), "a held group stays above the fold");
			self.track.record_mut().untell(key..key + 1);
		}
		self.track.give_back(key);
		self.gave_way = true;
	}

	/// Open a group machine streaming `group` from `frame_start`, which waits for stream
	/// credit before the cursor hands out another.
	fn open(&mut self, group: group::Consumer, frame_start: u64) {
		let key = group.start;
		let end = self.frames.end(key);

		// Use the latest steer for new groups so SUBSCRIBE_UPDATE applies to them too.
		self.ctx.steer_current();
		let covers = self.covering(key);
		let (policy, _) = self.ctx.steer_seen.serving(&covers, None);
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
		self.opening = Some(GroupServe::new(ctx, key, frame_start, end, rank, group).covered_by(covers));
	}
}

/// A bounded lite-07 subscription's run loop still waiting on SUBSCRIBE_START, for the
/// `publisher` bench: a wake that finds nothing new ends in the coverage check, and a drop
/// gives up one more of its ranges.
#[cfg(any(test, feature = "fuzz"))]
pub struct CoverageBench {
	run: TrackRun,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	track: track::Producer,
	/// The drops not given up yet, the next one last.
	drops: Vec<(Range<u64>, Hole)>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "fuzz"))]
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
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"bench",
			track::Info::default(),
		);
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
			run: TrackRun::new(ctx, subscriber, bounds, 0, steer),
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
			Poll::Ready(res) => panic!("the subscription ended: {res:?}"),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// A lite-07 subscription's run loop taking a stream of SUBSCRIBE_UPDATEs, for the
/// `publisher` bench: each edit retires the oldest ranges and adds as many new ones, so the
/// live set keeps its size and an update's cost shows up as a slope over it.
#[cfg(any(test, feature = "fuzz"))]
pub struct UpdateBench {
	run: TrackRun,
	live: lite::LiveRanges,
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	/// The oldest live Range ID.
	oldest: u64,
	priority: u8,
	_track: track::Producer,
	_routed: Option<track::Routed>,
	_peer: crate::transport::memory::Session,
}

#[cfg(any(test, feature = "fuzz"))]
impl UpdateBench {
	/// Subscribe to `ranges` one-group time ranges on a track whose groups start at their keys,
	/// so every range resolves without a group held and nothing is served.
	pub fn new(ranges: u64) -> Self {
		Self::with(ranges, false)
	}

	/// [`Self::new`] on a relay's front: the subscription reads a logical track straight from
	/// one route's copy, so each update reaches the copy too.
	pub fn routed(ranges: u64) -> Self {
		Self::with(ranges, true)
	}

	fn with(ranges: u64, routed: bool) -> Self {
		let version = Version::Lite07;
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = Transport::new(local);
		let Poll::Ready(Ok(stream)) =
			session.poll_open_uni(&mut Default::default(), &kio::Waiter::noop(), SendOptions::default())
		else {
			panic!("a memory stream opens at once");
		};
		let wire: Vec<_> = (0..ranges).map(Self::range).collect();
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
			routed.copy.starts_at_keys();
			routed
		});
		let subscriber = match &routed {
			Some(routed) => {
				let pending = routed.logical.consume().subscribe(bounds.groups());
				let Poll::Ready(Ok(subscriber)) = pending.poll_ok(&kio::Waiter::noop()) else {
					panic!("an accepted logical track answers at once");
				};
				subscriber
			}
			None => track.subscribe(bounds.groups()),
		};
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
		let mut this = Self {
			run: TrackRun::new(ctx, subscriber, bounds, 0, steer),
			live: lite::LiveRanges::new(version, &wire),
			writer: Writer::new(stream, version),
			oldest: 0,
			priority: 0,
			_track: track,
			_routed: routed,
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
	let delta = clock.end_delta(end).ok_or(Error::TimestampMismatch)?;
	writer.buffer_varint(0)?;
	writer.buffer_varint(delta)?;
	Ok(Some(end))
}

/// Serves one group on its own unidirectional stream: the header, then every
/// frame, applying queue and SUBSCRIBE_UPDATE priority changes as they land.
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
	/// Lite-07: the Range IDs of the live ranges covering the group when it opened.
	covers: Vec<u64>,
	/// The widest budget among `covers` the group is known to have aged past.
	aged: Option<Duration>,
	/// The priority and order the stream is ranked at; see [`Steer::serving`].
	policy: lite::Policy,
	state: GroupState,
	// A long cached group drains a slice per poll, so its siblings still run.
	budget: kio::coop::Budget,
	/// Bills the group's payload as each stream delivers it.
	meter: crate::stats::Meter,
}

#[cfg_attr(
	target_pointer_width = "64",
	expect(
		clippy::large_enum_variant,
		reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk"
	)
)]
enum GroupState {
	/// Waiting for stream credit on the subscription's session handle.
	Open,
	/// Streaming frames: the write buffer drains first, then the pending chunk,
	/// then the pending frame, then the next frame.
	Serve {
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		frame: Option<frame::Consumer>,
		chunk: Option<crate::frame::Payload>,
		batch: Box<Objects>,
		batch_pos: usize,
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

	#[allow(
		clippy::too_many_arguments,
		reason = "one group stream's header fields and how it is ranked, each from its own source"
	)]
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
			covers: Vec::new(),
			aged: None,
			policy,
			key,
			frame_start,
			end,
			stops,
			state: GroupState::Open,
			budget: kio::coop::Budget::new(32),
			meter,
		}
	}

	/// This, ranked by the policies of `covers`, the live ranges covering its group.
	/// Take a new steer into `ctx`, and with it the Range IDs `covers` the group at `key` if an
	/// update edited them. Polled until pending, so the next update wakes the group too.
	fn poll_steer(ctx: &mut GroupContext, covers: &mut Vec<u64>, key: u64, waiter: &kio::Waiter) {
		loop {
			let seen = &ctx.steer_seen;
			let Poll::Ready(Ok(value)) = ctx.steer.poll(waiter, |value| match **value != *seen {
				true => Poll::Ready((**value).clone()),
				false => Poll::Pending,
			}) else {
				return;
			};
			if let Some(now) = value.inflight.get(&key) {
				covers.clone_from(now);
			}
			ctx.steer_seen = value;
		}
	}

	fn covered_by(mut self, covers: Vec<u64>) -> Self {
		self.policy = self.ctx.steer_seen.serving(&covers, None).0;
		self.covers = covers;
		self
	}

	/// Give up its place in line for stream credit, never having opened a stream, so its group
	/// goes back to the cache.
	fn give_way(self) {
		debug_assert!(
			matches!(self.state, GroupState::Open),
			"only a group waiting for credit gives way"
		);
	}

	/// Where it ranks against the subscription's other groups: by priority, then by its key
	/// in that priority's order.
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
		Self::poll_steer(&mut self.ctx, &mut self.covers, self.key, waiter);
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
				priority: handle.send_order().into(),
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
		let mut writer = Writer::new(stream, self.ctx.version);
		writer.bill(self.meter.clone());

		let msg = lite::Group {
			subscribe: self.ctx.id,
			key: self.key,
			frame_start: self.frame_start,
		};
		let header = writer.buffer(&lite::DataType::Group).and_then(|()| writer.buffer(&msg));
		let records = match header {
			Ok(()) => (self.ctx.object_records).then(|| lite::ietf::Records::new(self.end.is_some())),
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
			frame: None,
			chunk: None,
			batch: Box::default(),
			batch_pos: 0,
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
		if res.is_pending()
			&& let GroupState::Serve { writer, .. } = &mut self.state
		{
			writer.poll_settle(waiter);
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
				Self::poll_steer(&mut self.ctx, &mut self.covers, self.key, waiter);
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
				if self.ctx.version.has_ranges()
					&& let Poll::Ready(end) = poll_stop(&self.stops, self.key, self.end, waiter)
				{
					self.end = end;
				}
			}

			match &mut self.state {
				GroupState::Open => unreachable!("the subscription opens a group before scheduling it"),
				GroupState::Serve {
					writer,
					frame,
					chunk,
					batch,
					batch_pos,
					records,
					ending,
				} => {
					let outcome = 'serve: {
						// The stream closing first cancels the group, or fails it with the reason
						// it was reset for.
						if let Poll::Ready(closed) = writer.poll_closed(waiter) {
							break 'serve Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel)));
						}
						loop {
							ready!(self.budget.poll_yield(waiter));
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
							if let Some(records) = records {
								match records.poll_state(writer, &mut self.group, waiter) {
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
							} else if let Some(pending) = frame {
								match pending.poll_read_chunk(waiter) {
									Poll::Ready(Ok(Some(next))) => *chunk = Some(next.into()),
									Poll::Ready(Ok(None)) => *frame = None,
									Poll::Ready(Err(err)) => break 'serve Err(err),
									Poll::Pending => return Poll::Pending,
								}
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
										Some(mut records) => match records.end(writer, &self.group) {
											Ok(()) => continue,
											Err(err) => break 'serve Err(err),
										},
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
										Some(mut records) => match records.end(writer, &self.group) {
											Ok(()) => continue,
											Err(err) => break 'serve Err(err),
										},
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
								Ok(()) => self.state = GroupState::Closed { writer, ended },
								// The writer drops here: the Drop reset stands in for the
								// abort, exactly like the old `finish()?`.
								Err(err) => {
									self.settle_reset(&mut writer, ended);
									return Poll::Ready(Err(err));
								}
							}
						}
						Err(err) => {
							self.settle_reset(&mut writer, ended);
							writer.abort(&err);
							return Poll::Ready(Err(err));
						}
					}
				}
				GroupState::Closed { writer, .. } => {
					let res = match writer.poll_closed(waiter) {
						Poll::Ready(res) => res,
						// Those bytes still hold the connection until acknowledged, so a group
						// gone stale meanwhile releases them like one still serving, even after a
						// lite-07 GROUP_END: stale bytes would fill the send window and stall the
						// streams behind them.
						Poll::Pending if self.group.poll_expired(waiter) => {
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

impl kio::Task for GroupServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			self.settle_failed(&err);
		}
		Poll::Ready(())
	}
}

/// Lite-07: whether a Group Stream on `writer`, failing now, still accounts for its group.
/// A reset of this side's delivers the header once the transport took it ([held](Writer::held)),
/// which does. Only a [reliable reset](GroupContext::reliable_reset) holds it: a plain one lets
/// the peer discard a header it has not read. A STOP_SENDING owes a drop only when it evicted
/// the stream before the peer acknowledged the header, since the subscriber may never have read
/// which group it carried; any other the subscriber sent knowing the group, or wanting none of it.
fn accounts(version: Version, writer: &mut Writer<crate::transport::boxed::SendStream, Version>) -> bool {
	if !version.has_reliable_reset() {
		return false;
	}
	match writer.poll_closed(&kio::Waiter::noop()) {
		Poll::Ready(Err(err)) if !writer.preempted() => {
			StreamError::from(&err) != StreamError::Evicted || writer.held_acked()
		}
		_ => writer.held(),
	}
}

impl GroupServe {
	/// Leave the machine failed, `Accounted` when the stream on `writer`, failing now, still
	/// accounts for its group.
	fn settle_reset(&mut self, writer: &mut Writer<crate::transport::boxed::SendStream, Version>, ended: Option<u64>) {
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
				let steer = self.ctx.steer.read();
				let narrowest = steer.ranges.values().map(|range| range.budget).min();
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
mod serve_group_test {
	use super::*;
	use crate::frame::Frame;
	use crate::lite::test_transport::*;
	use crate::{Timestamp, broadcast};
	use futures::FutureExt;

	/// The wire's bounds map to the model's whole groups with an exclusive end: a frame
	/// bound widens to its group, which `position_group` cuts when serving.
	#[test]
	fn bounds_convert_to_whole_groups() {
		let group = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
		let bounds = |start, end| {
			Bounds::new(
				&[lite::Range {
					start,
					end,
					..lite::Range::OPEN
				}],
				None,
			)
		};

		let whole = bounds(None, group(6, 0));
		assert_eq!(whole.groups().end(), Some(6));
		assert_eq!(whole.frames, Frames::default());

		// Through frame 2 of group 5.
		let capped = bounds(None, group(5, 3));
		assert_eq!(capped.groups().end(), Some(6));
		assert_eq!(capped.frames.end(5), Some(3));

		let started = bounds(group(5, 3), None);
		assert_eq!((started.groups().start(), started.groups().end()), (Some(5), None));
		assert_eq!(started.frames.start(5), 3);

		// Empty partway through group 5 covers no group, rather than all of it.
		let empty = bounds(group(5, 3), group(5, 3));
		assert_eq!(empty.ranges, [crate::track::Range::EMPTY]);
		assert_eq!(empty.frames, Frames::default());

		// An exclusive end at group 0 holds nothing, and one at group 1 holds group 0.
		assert_eq!(bounds(None, group(0, 0)).ranges, [crate::track::Range::EMPTY]);
		let first = bounds(group(0, 0), group(1, 0));
		assert_eq!(
			first.ranges,
			[crate::track::Range {
				start: crate::track::Start::Time(0),
				end: Some(0),
				..Default::default()
			}]
		);

		// A group ID is a start, so a time anchor names one too, timed or not.
		let time = [lite::Range {
			start: Some(lite::Anchor::Time(1_000)),
			end: None,
			..lite::Range::OPEN
		}];
		assert_eq!(
			Bounds::new(&time, None).ranges[0].start,
			crate::track::Start::Time(1_000)
		);
	}

	/// A placed live join starts at its position, frames included, with no lag to place it by,
	/// and stays a live join under its max age.
	#[test]
	fn a_joined_start_is_a_placed_live_join() {
		let max = Some(Duration::from_secs(1));
		let joined = |frame| {
			Bounds::new(
				&[lite::Range {
					start: Some(lite::Anchor::Joined {
						at: track::Position { group: 5, frame },
						max,
					}),
					end: None,
					..lite::Range::OPEN
				}],
				None,
			)
		};
		let placed = joined(3);
		let groups = placed.groups();
		assert_eq!(
			groups.ranges,
			[crate::track::Range::from(crate::track::Start::Live {
				min: Some(Duration::ZERO),
				max
			})]
		);
		assert_eq!(groups.placed, [(0, 5)].into());
		assert_eq!(groups.start(), Some(5));
		assert_eq!(placed.frames.start(5), 3);
		assert_eq!(placed.requested(0..).start(), Some(5));
		// Frame 0 is the whole group.
		assert_eq!(joined(0).frames, Frames::default());
	}

	/// A wire without ranges means its start as the first group at or after it, so the
	/// frames floor there; lite-07 names the group containing it, with no floor.
	#[test]
	fn a_legacy_start_floors_at_its_group() {
		let start = [lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position { group: 5, frame: 0 })),
			end: None,
			..lite::Range::OPEN
		}];
		let legacy = Bounds::new(&start, Some(crate::track::Start::Oldest));
		assert_eq!(legacy.ranges[0].start, crate::track::Start::Time(5));
		assert_eq!(legacy.frames.floor, 5);
		assert_eq!(Bounds::new(&start, None).frames.floor, 0);

		// Sparse starts 4 and 7 with a legacy start of 5 serve 7, never 4 which contains 5.
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let four = track.append_empty(Timestamp::from_millis(4).unwrap()).unwrap();
		let seven = track.append_empty(Timestamp::from_millis(7).unwrap()).unwrap();
		assert!(position_group(four.consume(), &legacy.frames, true).is_none());
		assert!(position_group(seven.consume(), &legacy.frames, true).is_some());
	}

	/// Before lite-07, one max age bounds a named start too, so the start is a live join placed
	/// there, exactly as lite-07's Joined anchor says it.
	#[test]
	fn a_legacy_start_with_a_max_age_is_a_placed_join() {
		let at = track::Position { group: 5, frame: 0 };
		let max = Duration::from_secs(2);
		let legacy = Bounds::new(
			&[lite::Range {
				start: Some(lite::Anchor::Absolute(at)),
				end: None,
				..lite::Range::OPEN
			}],
			Some(crate::track::Start::within(max)),
		);
		let joined = Bounds::new(
			&[lite::Range {
				start: Some(lite::Anchor::Joined { at, max: Some(max) }),
				end: None,
				..lite::Range::OPEN
			}],
			None,
		);
		assert_eq!(legacy.ranges, joined.ranges);
		assert_eq!(legacy.placed, joined.placed);
		assert_eq!(legacy.frames.floor, 5);
	}

	/// A range inside one group keeps both of its bounds there.
	#[test]
	fn frames_bound_one_group_at_both_ends() {
		let group = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
		let inside = Bounds::new(
			&[lite::Range {
				start: group(5, 2),
				end: group(5, 4),
				..lite::Range::OPEN
			}],
			None,
		);
		assert_eq!((inside.frames.start(5), inside.frames.end(5)), (2, Some(4)));
		assert_eq!((inside.frames.start(4), inside.frames.end(6)), (0, None));
	}

	/// The sweep in `first_frames` keeps exactly the positions a scan of every range per
	/// position keeps: those no more than one range may cover.
	#[test]
	fn first_frames_matches_a_scan_of_every_range() {
		use rand::{RngExt, SeedableRng};
		let mut rng = rand::rngs::StdRng::seed_from_u64(0x6672616d6573);
		for _ in 0..2000 {
			let anchor = |rng: &mut rand::rngs::StdRng| match rng.random_range(0..3) {
				0 => None,
				_ => Some(rng.random_range(0..8)),
			};
			let ranges: Vec<track::Range> = (0..rng.random_range(0..6))
				.map(|_| track::Range {
					start: anchor(&mut rng).map_or(crate::track::Start::Oldest, crate::track::Start::Time),
					end: rng.random_bool(0.6).then(|| anchor(&mut rng)).flatten(),
					..Default::default()
				})
				.collect();
			let positions: Vec<(u64, u64)> = (0..rng.random_range(0..4))
				.map(|_| (rng.random_range(0..8), rng.random_range(1..4)))
				.collect();
			let scanned: Vec<(u64, u64)> = (positions.iter().copied())
				.filter(|(group, _)| {
					let covers = |range: &&track::Range| match (range.start, range.end) {
						(crate::track::Start::Time(start), _) if start > *group => false,
						(_, Some(end)) if end < *group => false,
						_ => true,
					};
					ranges.iter().filter(covers).nth(1).is_none()
				})
				.collect();
			assert_eq!(first_frames(&positions, &ranges), scanned, "{ranges:?} {positions:?}");
		}
	}

	/// Each lite-07 range starting partway through a group serves that group from its frame,
	/// unless another range may cover it too, which asks for it whole.
	#[test]
	fn frame_starts_apply_per_group() {
		let at = |group, frame| Some(lite::Anchor::Absolute(track::Position { group, frame }));
		let time = |time| Some(lite::Anchor::Time(time));
		let disjoint = Bounds::new(
			&[
				lite::Range {
					start: at(7, 4),
					end: time(8),
					..lite::Range::OPEN
				},
				lite::Range {
					start: at(9, 2),
					end: None,
					..lite::Range::OPEN
				},
			],
			None,
		);
		assert_eq!((disjoint.frames.start(7), disjoint.frames.start(9)), (4, 2));
		assert_eq!(disjoint.frames.start(8), 0);

		// A range ending before the group it starts partway through covers nothing, so another
		// range covering that group asks for it whole.
		let empty = Bounds::new(
			&[
				lite::Range {
					start: at(7, 4),
					end: time(6),
					..lite::Range::OPEN
				},
				lite::Range {
					start: None,
					end: None,
					..lite::Range::OPEN
				},
			],
			None,
		);
		assert_eq!(empty.frames.start(7), 0);

		let overlapping = Bounds::new(
			&[
				lite::Range {
					start: at(7, 4),
					end: None,
					..lite::Range::OPEN
				},
				lite::Range {
					start: at(9, 2),
					end: None,
					..lite::Range::OPEN
				},
			],
			None,
		);
		assert_eq!((overlapping.frames.start(7), overlapping.frames.start(9)), (4, 0));
	}

	/// A group whose head the publisher no longer holds is skipped, not served short:
	/// only a subscriber that asked for a partial group may receive one.
	#[test]
	fn position_group_skips_a_missing_head() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 3 }).unwrap();
		group.start_at(5).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"tail".to_vec()))
			.unwrap();
		let starting = |frame| Frames {
			first: vec![(3, frame)],
			..Frames::default()
		};

		// Asked for whole groups, so the missing frames 0..5 make this unservable.
		assert!(position_group(group.consume(), &Frames::default(), true).is_none());

		// Asked for exactly where it starts: servable, and positioned there.
		let consumer = position_group(group.consume(), &starting(5), true).unwrap();
		assert_eq!(consumer.index(), 5);

		// Asked for an earlier frame than the group holds: still a hole, still skipped.
		assert!(position_group(group.consume(), &starting(2), true).is_none());

		// The offset belongs to the start group only; a later group is served whole.
		let mut other = track.create_empty(group::Info { start: 4 }).unwrap();
		other
			.write_frame(Frame::new(other.key_time(), b"whole".to_vec()))
			.unwrap();
		let consumer = position_group(other.consume(), &starting(5), true).unwrap();
		assert_eq!(consumer.index(), 0);
	}

	/// The end bound caps the end group and leaves the others whole.
	#[test]
	fn position_group_caps_the_end_group() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 7 }).unwrap();
		for i in 0..4u8 {
			group.write_frame(Frame::new(group.key_time(), vec![i])).unwrap();
		}
		let group = group.finish().unwrap();
		let ending = |group, frame| Frames {
			stops: vec![(group, frame)],
			..Frames::default()
		};

		let mut consumer = position_group(group.consume(), &ending(7, 2), true).unwrap();
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			0
		);
		assert_eq!(
			consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
			1
		);
		assert!(
			consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
			"capped"
		);

		// A cap naming another group leaves this one uncapped.
		let mut consumer = position_group(group.consume(), &ending(8, 2), true).unwrap();
		for i in 0..4u8 {
			assert_eq!(
				consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
				i
			);
		}
	}

	/// A scale-less track's frames carry no time: 0 as milliseconds on lite-05/06, which cannot
	/// encode a scale-less track, whatever their key (one at 2^61 would overflow a zigzag delta),
	/// and nothing on lite-07, where each frame takes its group's start. A timed track carries
	/// its own timestamps on every version from lite-05, and nothing before lite-05 carries one.
	#[test]
	fn a_scale_less_track_goes_out_untimed() {
		let stamped = Timestamp::from_millis(36_000_000).unwrap();
		for version in [Version::Lite06, Version::Lite07] {
			let stamp = Stamp::new(version, Some(crate::Timescale::MILLI)).unwrap();
			assert_eq!(stamp.wire(stamped).unwrap(), stamped.value(), "{version}");
		}
		let stamp = Stamp::new(Version::Lite06, None).unwrap();
		assert_eq!(stamp.wire(Timestamp::unscaled(1 << 61)).unwrap(), 0);
		let mut clock = lite::Clock::new(Version::Lite06, 1 << 61, 0);
		assert_eq!(clock.encode_delta(0).unwrap(), Some(0));
		assert_eq!(stamp.timescale, Some(crate::Timescale::MILLI));
		assert!(Stamp::new(Version::Lite07, None).is_none());
		assert!(Stamp::new(Version::Lite04, Some(crate::Timescale::MILLI)).is_none());
	}

	#[kio::test]
	async fn resets_with_the_abort_code() {
		let log = Log::default();
		let session = SinkSession::new(log.clone());

		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
			.unwrap();

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group.consume()));

		// Drain the frame, leaving the task parked awaiting the next one.
		assert!(futures::poll!(serve.as_mut()).is_pending());

		// The group is dropped from the cache mid-stream: a truncated group, not a cancel.
		group.handle().abort(Error::Stream(StreamError::Old)).unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
	}

	/// A subscription group keeps checking the max delay while a transport write is
	/// flow-control blocked, so a stalled send cannot pin the stream indefinitely.
	#[kio::test]
	async fn blocked_transport_write_expires_with_the_group() {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_uni(gate.consume());
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		old.finish().unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"transport write is blocked"
		);

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
	}

	/// A lite-07 subscription on `session` stamping in milliseconds, for serving one group.
	fn lite07_subscription(session: SinkSession) -> Subscription {
		let steer = kio::Producer::new(Steer::default());
		Subscription {
			session: crate::driver::Transport::new(session),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite07,
			stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		}
	}

	/// What the first send stream wrote, and whether it then FINed.
	fn first_stream(log: &Log) -> (Vec<u8>, bool) {
		let mut bytes = Vec::new();
		let mut fin = false;
		for (id, sent) in log.trail() {
			match (id, sent) {
				(0, Sent::Write(write)) => bytes.extend(write),
				(0, Sent::Finish) => fin = true,
				_ => {}
			}
		}
		(bytes, fin)
	}

	/// Lite-07 ends a finished group's stream with GROUP_END, a zero `Payload Length` then the
	/// End, before the FIN; a closed group's ends with the FIN alone.
	#[kio::test]
	async fn lite07_ends_a_finished_group_with_group_end() {
		for finished in [true, false] {
			let log = Log::default();
			let subscription = lite07_subscription(SinkSession::new(log.clone()));
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
				.unwrap();
			match finished {
				true => group.finish_at(5).unwrap(),
				false => group.finish().unwrap(),
			};
			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			subscription
				.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
				.await
				.unwrap();

			let (bytes, fin) = first_stream(&log);
			assert!(fin, "finished={finished}: no FIN");
			// Frame 0: its length plus one and the payload, with no delta since it sits at the
			// group's start; then GROUP_END, its End 5 past that frame.
			let tail: &[u8] = match finished {
				true => &[2, b'x', 0, 5],
				false => &[2, b'x'],
			};
			assert!(bytes.ends_with(tail), "finished={finished}: {bytes:?}");
			assert!(log.resets().is_empty(), "finished={finished}");
		}
	}

	/// A metadata subscription's Group Stream carries each frame's header alone: its plain
	/// size plus one and its timestamp delta, with no payload, so an empty frame's 1 stays
	/// apart from GROUP_END's 0. A compressed frame names its declared plain size and is
	/// served from its stored slice, never inflated.
	#[kio::test]
	async fn lite07_meta_serves_each_frame_header_alone() {
		for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
			let log = Log::default();
			let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
			subscription.meta = true;
			let pool = crate::cache::Pool::unbounded();
			let track = track::Producer::new(
				Arc::new(broadcast::Info {
					pool: pool.clone(),
					..Default::default()
				}),
				"test",
				crate::track::Info::timed().with_compression(compression),
			);
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			let big = vec![b'a'; 300];
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), big.clone()))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"".as_slice()))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"hello".as_slice()))
				.unwrap();
			group.finish_at(3).unwrap();
			let used = pool.used();
			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			subscription
				.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
				.await
				.unwrap();
			assert_eq!(pool.used(), used, "{compression:?}: a header read inflated nothing");

			let (bytes, fin) = first_stream(&log);
			assert!(fin, "{compression:?}: no FIN");
			// 301 as a two-byte varint with no delta for frame 0, then 1ms unsigned for the empty
			// frame (length 1) and "hello" (length 6), then GROUP_END, its End 1 past the frame
			// at 2.
			let tail: &[u8] = &[0x81, 0x2d, 1, 1, 6, 1, 0, 1];
			assert!(bytes.ends_with(tail), "{compression:?}: {bytes:?}");
			let info = crate::track::Info::timed().with_compression(compression);
			assert_eq!(
				ingest_meta_group(&bytes, info),
				(0, vec![300, 0, 5], vec![0, 1, 2], Some(3)),
				"{compression:?}: the ingest reads it back"
			);
			assert!(
				!bytes.windows(5).any(|w| w == b"hello"),
				"{compression:?}: a payload went out"
			);
		}
	}

	/// A metadata Group Stream's frames, read without payloads: each plain size and timestamp,
	/// and the End its GROUP_END names.
	fn read_meta_group(bytes: &[u8]) -> (u64, Vec<u64>, Vec<u64>, Option<u64>) {
		use crate::coding::Decode;
		let version = Version::Lite07;
		let mut r = crate::coding::Decoder::new(bytes, version.into());
		assert_eq!(r.varint().unwrap(), 0, "a group stream");
		let header = lite::Group::decode(&mut r, version).unwrap();
		let mut clock = lite::group::Clock::new(version, header.key, header.frame_start);
		let (mut sizes, mut times, mut end) = (Vec::new(), Vec::new(), None);
		while !r.is_empty() {
			match r.varint().unwrap() {
				0 => end = Some(clock.end(r.varint().unwrap()).unwrap()),
				length => {
					times.push(match clock.implicit() {
						true => clock.decode_implicit(),
						false => clock.decode_delta(r.varint().unwrap()).unwrap(),
					});
					sizes.push(length - 1);
				}
			}
		}
		(header.key, sizes, times, end)
	}

	/// A metadata Group Stream read through the subscriber's ingest into a metadata copy of a
	/// track with `info`: the group's key, each frame's declared size and timestamp, and the End
	/// its GROUP_END names.
	fn ingest_meta_group(bytes: &[u8], info: crate::track::Info) -> (u64, Vec<u64>, Vec<u64>, Option<u64>) {
		use crate::coding::Decode;

		/// The rest of the stream in one read, then its FIN.
		struct Once(Option<bytes::Bytes>);
		impl crate::transport::poll::Chunks for Once {
			type Error = Error;
			fn poll_read_chunk(
				&mut self,
				_: &kio::Waiter,
				_: usize,
			) -> std::task::Poll<Result<Option<bytes::Bytes>, Self::Error>> {
				std::task::Poll::Ready(Ok(self.0.take()))
			}
			fn stop(&mut self, _: u32) {}
		}

		let version = Version::Lite07;
		let mut r = crate::coding::Decoder::new(bytes, version.into());
		assert_eq!(r.varint().unwrap(), 0, "a group stream");
		let header = lite::Group::decode(&mut r, version).unwrap();
		let rest = bytes::Bytes::copy_from_slice(r.rest());
		let mut reader = crate::coding::Reader::new(crate::transport::poll::Buffered::new(Once(Some(rest))), version);
		let track = track::Producer::new_meta(Arc::new(broadcast::Info::default()), "test", info.clone());
		let producer = track.create_empty(group::Info { start: header.key }).unwrap();
		let mut consumer = producer.consume();
		let mut group = crate::recv::Group::new(producer);
		let framing = lite::Framing::new(&info, version);
		let mut ingest = lite::FrameIngest::new(
			framing,
			false,
			header.frame_start,
			lite::Clock::new(version, header.key, header.frame_start),
		);
		let waiter = kio::Waiter::noop();
		// The whole stream is ready, so only the ingest's own yields leave it pending.
		let end = (0..bytes.len() + 64)
			.find_map(|_| match ingest.poll(&mut reader, &mut group, &waiter) {
				std::task::Poll::Ready(end) => Some(end.unwrap()),
				std::task::Poll::Pending => None,
			})
			.expect("the ingest stalled on a complete stream");
		match end {
			Some(end) => group.finish_at(end).unwrap(),
			None => group.finish().unwrap(),
		}
		let (mut sizes, mut times) = (Vec::new(), Vec::new());
		while let std::task::Poll::Ready(Ok(Some(object))) = consumer.poll_read_object(&waiter) {
			assert!(object.frame.payload.is_empty(), "a metadata frame holds no payload");
			sizes.push(object.inflated.expect("a metadata frame declares its size"));
			times.push(object.frame.timestamp.as_millis().unwrap() as u64);
		}
		(header.key, sizes, times, end)
	}

	/// Metadata ingest waits on its group's fastest reader as payload ingest does, so a long
	/// group of headers pauses its stream instead of shedding a header that reader has yet to
	/// take.
	#[test]
	fn metadata_ingest_waits_for_its_reader() {
		/// The rest of the stream in one read, and never its FIN.
		struct Open(Option<bytes::Bytes>);
		impl crate::transport::poll::Chunks for Open {
			type Error = Error;
			fn poll_read_chunk(
				&mut self,
				_: &kio::Waiter,
				_: usize,
			) -> std::task::Poll<Result<Option<bytes::Bytes>, Self::Error>> {
				match self.0.take() {
					Some(chunk) => std::task::Poll::Ready(Ok(Some(chunk))),
					None => std::task::Poll::Pending,
				}
			}
			fn stop(&mut self, _: u32) {}
		}

		let version = Version::Lite07;
		let info = crate::track::Info::default();
		// Empty untimed frames, each `Payload Length` 1: far more headers than the pace window
		// holds, which the cache would shed from the front unpaced.
		let headers = 400_000;
		let stream = bytes::Bytes::from(vec![1u8; headers]);
		let mut reader = crate::coding::Reader::new(crate::transport::poll::Buffered::new(Open(Some(stream))), version);
		let track = track::Producer::new_meta(Arc::new(broadcast::Info::default()), "test", info.clone());
		let producer = track.create_empty(group::Info { start: 0 }).unwrap();
		let mut idle = producer.consume();
		let mut group = crate::recv::Group::new(producer);
		let mut ingest = lite::FrameIngest::new(
			lite::Framing::new(&info, version),
			false,
			0,
			lite::Clock::new(version, 0, 0),
		);
		let waiter = kio::Waiter::noop();
		// Polled until a poll writes nothing more: the ingest's own yields always progress.
		let mut written = 0;
		loop {
			assert!(ingest.poll(&mut reader, &mut group, &waiter).is_pending());
			let count = group.frame_count();
			if count == written {
				break;
			}
			written = count;
		}
		assert!(
			written > 0 && written < headers,
			"{written} of {headers} headers written"
		);
		let std::task::Poll::Ready(Ok(Some(first))) = idle.poll_read_object(&waiter) else {
			panic!("the reader's next header was shed");
		};
		assert_eq!(first.inflated, Some(0));
	}

	/// Metadata subscriptions across the Rust/JS boundary: each reads the other's metadata Group
	/// Stream through its own ingest, each frame's header alone, compressed or not: JS a Rust
	/// publisher's, and Rust a JS publisher's answer to a Rust-encoded metadata SUBSCRIBE.
	#[kio::test]
	#[ignore = "requires Bun; run by just test interop"]
	async fn lite07_meta_interop() {
		#[derive(serde::Deserialize)]
		struct Read {
			key: String,
			sizes: Vec<u64>,
			times: Vec<String>,
			end: Option<String>,
		}
		for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
			let log = Log::default();
			let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
			subscription.meta = true;
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed().with_compression(compression),
			);
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), vec![b'a'; 300]))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"".as_slice()))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"hello".as_slice()))
				.unwrap();
			group.finish_at(3).unwrap();
			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			subscription
				.serve_group(0, 0, handle, track.consume().peek_group(0).unwrap())
				.await
				.unwrap();
			let (bytes, _) = first_stream(&log);
			let input = serde_json::json!({ "mode": "read", "bytes": bytes });
			let read: Read = serde_json::from_slice(&crate::test_interop::bun("meta", input)).unwrap();
			assert_eq!(read.key, "0");
			assert_eq!(read.sizes, [300, 0, 5], "{compression:?}");
			assert_eq!(read.times, ["0", "1", "2"], "{compression:?}");
			assert_eq!(read.end.as_deref(), Some("3"), "{compression:?}");

			let subscribe = lite::Subscribe {
				id: 0,
				broadcast: crate::Path::from_static("room"),
				identity: None,
				node: None,
				track: "video".into(),
				priority: 0,
				max_delay: None,
				ranges: vec![lite::Range::OPEN],
				order: crate::track::Order::Descending,
				meta: true,
			};
			let bytes = subscribe.encode_bytes(Version::Lite07).unwrap();
			let info = crate::track::Info::timed().with_compression(compression);
			let compression = match compression {
				crate::track::Compression::None => serde_json::Value::Null,
				crate::track::Compression::Deflate => "deflate".into(),
			};
			let input = serde_json::json!({ "mode": "serve", "bytes": bytes.to_vec(), "compression": compression });
			let served: Vec<u8> = serde_json::from_slice(&crate::test_interop::bun("meta", input)).unwrap();
			assert_eq!(
				ingest_meta_group(&served, info),
				(0, vec![300, 0, 5], vec![0, 1, 2], Some(3)),
				"{compression}"
			);
		}
	}

	/// One case of `fixtures/stamps.json`, which `js/net` replays too.
	#[derive(serde::Deserialize)]
	#[serde(deny_unknown_fields)]
	struct StampCase {
		name: String,
		version: crate::Version,
		start: u64,
		payloads: Vec<String>,
		hex: String,
	}

	/// Lite-05/06 stamp a scale-less frame at 0, never a clock or its key: the Group Stream
	/// matches the shared fixture byte for byte.
	#[kio::test]
	async fn a_scale_less_group_stream_matches_the_shared_fixture() {
		let cases: Vec<StampCase> =
			serde_json::from_str(include_str!("../../fixtures/stamps.json")).expect("a malformed fixture");
		assert!(!cases.is_empty(), "the fixture is empty");
		for case in cases {
			let crate::Version(crate::Draft::Lite(version)) = case.version else {
				panic!("{}: not a moq-lite version", case.name);
			};
			let log = Log::default();
			let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
			subscription.version = version;
			subscription.stamp = Stamp::new(version, None);
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::default(),
			);
			let mut group = track.create_empty(group::Info { start: case.start }).unwrap();
			for payload in &case.payloads {
				group
					.write_frame(Frame::new(Timestamp::unscaled(case.start), payload.as_bytes()))
					.unwrap();
			}
			group.finish().unwrap();
			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			subscription
				.serve_group(case.start, 0, handle, track.consume().peek_group(case.start).unwrap())
				.await
				.unwrap();

			let (bytes, fin) = first_stream(&log);
			assert!(fin, "{}: no FIN", case.name);
			let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
			assert_eq!(hex, case.hex, "{}", case.name);
		}
	}

	/// A lite-07 group expiring while its stream is open, here behind a blocked transport
	/// write, resets the stream with OLD, sends none of the frames written since, and fails so
	/// its subscription names it in a stale drop.
	#[kio::test]
	async fn lite07_resets_a_group_that_expires_on_its_stream() {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_uni(gate.consume());
		let log = session.log.clone();
		let subscription = lite07_subscription(session);
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");
		let outcomes = subscription.outcomes.clone();

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"transport write is blocked"
		);

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();
		// The group goes on, but its stream sends no more of it.
		old.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"more".as_slice()))
			.unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(log.resets(), [StreamError::Old.to_code()]);
		let (bytes, fin) = first_stream(&log);
		assert!(!fin, "FIN");
		// Nothing past the GROUP header the transport took before blocking.
		assert!(!bytes.windows(4).any(|w| w == b"more"), "{bytes:?}");
		assert!(
			outcomes.dropped.lock().unwrap().is_empty(),
			"serve_group settles nothing"
		);
	}

	/// Egress counts only payload the transport took: a group reset while its frames wait in
	/// the read-ahead batch bills none of them, and one served whole bills every byte.
	#[kio::test]
	async fn egress_bills_only_payload_the_transport_took() {
		const FRAME: usize = 1000;
		const FRAMES: usize = 4;
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let billed = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
				.map(|(_, _, traffic)| (traffic.bytes, traffic.frames, traffic.groups))
				.fold((0, 0, 0), |(bytes, frames, groups), (b, f, g)| {
					(bytes + b, frames + f, groups + g)
				})
		};
		// The payload bytes among `writes`: everything but the frames' headers.
		let payload = |writes: &[u8]| writes.iter().filter(|byte| **byte == b'x').count() as u64;

		for (budget, sent_frames) in [(2, 0), (usize::MAX, FRAMES)] {
			let budget = kio::Producer::new(budget);
			let session = SinkSession::stepped_uni(budget.consume());
			let log = session.log.clone();
			let steer = kio::Producer::new(Steer::default());
			let subscription = Subscription {
				session: crate::driver::Transport::new(session.clone()),
				id: 0,
				track_name: "test".into(),
				priority: PriorityQueue::default(),
				publisher: 0,
				group: None,
				steer: steer.consume(),
				steer_seen: Steer::default(),
				version: Version::Lite06,
				stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
				outcomes: Default::default(),
				object_records: false,
				meta: false,
			};
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let mut subscriber = track.subscribe(None);
			let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
			for _ in 0..FRAMES {
				group
					.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
					.unwrap();
			}
			group.finish().unwrap();
			let before = billed();
			let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
			let consumer = subscriber
				.recv_group()
				.await
				.unwrap()
				.expect("the group")
				.with_meter(meter);

			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			let serve = subscription.serve_group(0, 0, handle, consumer);
			if sent_frames == FRAMES {
				serve.await.unwrap();
			} else {
				let mut serve = Box::pin(serve);
				assert!(
					futures::poll!(serve.as_mut()).is_pending(),
					"the transport took 2 writes"
				);
				drop(serve);
				assert!(!log.resets().is_empty(), "the unserved group resets");
			}
			let (bytes, frames, groups) = billed();
			let sent = payload(&log.writes.lock().unwrap());
			assert_eq!(sent, (sent_frames * FRAME) as u64, "budget {:?}", *budget.read());
			// The group counts with its first delivered frame: a reset before any counts none.
			let sent_groups = u64::from(sent_frames > 0);
			assert_eq!(
				(bytes - before.0, frames - before.1, groups - before.2),
				(sent, sent_frames as u64, sent_groups)
			);
		}
	}

	/// A metadata subscription's headers deliver no frame: serving one bills no frames or bytes.
	#[kio::test]
	async fn meta_egress_bills_no_frames() {
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let billed = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
				.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
				.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
		};
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.meta = true;
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; 1000]))
			.unwrap();
		group.write_frame(Frame::new(Timestamp::ZERO, b"".as_slice())).unwrap();
		group.finish().unwrap();
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
		let consumer = track.consume().peek_group(0).unwrap().with_meter(meter);
		let before = billed();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription.serve_group(0, 0, handle, consumer).await.unwrap();
		assert_eq!(billed(), before);
	}

	/// A metadata subscription to a live group sends each frame's header on open, uses the
	/// declared plain size for compressed frames, and bills nothing.
	#[kio::test]
	async fn lite07_meta_serves_a_live_group_header_by_header() {
		for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
			let registry = crate::stats::Registry::new(crate::stats::Config::new());
			let billed = || {
				registry
					.snapshot()
					.traffic()
					.into_iter()
					.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
					.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
					.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
			};
			let log = Log::default();
			let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
			subscription.meta = true;
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed().with_compression(compression),
			);
			let group = track.create_empty(group::Info { start: 0 }).unwrap();
			let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
			let consumer = track.consume().peek_group(0).unwrap().with_meter(meter);
			let before = billed();
			let handle = subscription.priority.insert(Priority::new(0, 0, 0));
			let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, consumer));
			assert!(futures::poll!(serve.as_mut()).is_pending(), "{compression:?}");

			let mut group = group;
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), vec![b'a'; 300]))
				.unwrap();
			let mut open = group
				.create_frame(crate::frame::Info {
					size: 10,
					timestamp: Timestamp::from_millis(1).unwrap(),
				})
				.unwrap();
			open.write(b"hello".as_slice()).unwrap();
			assert!(futures::poll!(serve.as_mut()).is_pending(), "{compression:?}");
			let (bytes, _) = first_stream(&log);
			assert_eq!(read_meta_group(&bytes).1, vec![300, 10], "{compression:?}");

			open.write(b"world".as_slice()).unwrap();
			let group = open.finish().unwrap();
			group.finish_at(2).unwrap();
			serve.await.unwrap();
			let (bytes, fin) = first_stream(&log);
			assert!(fin, "{compression:?}: no FIN");
			assert_eq!(
				read_meta_group(&bytes),
				(0, vec![300, 10], vec![0, 1], Some(2)),
				"{compression:?}"
			);
			assert!(
				!bytes.windows(5).any(|w| w == b"hello" || w == b"world"),
				"{compression:?}: a payload went out"
			);
			assert_eq!(billed(), before, "{compression:?}");
		}
	}

	/// The delay budget can give up on a stalled payload while its header is ready to serve.
	#[kio::test]
	async fn lite07_meta_serves_an_open_deflate_header_before_judging_the_stall() {
		let log = Log::default();
		let mut subscription = lite07_subscription(SinkSession::new(log.clone()));
		subscription.meta = true;
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_compression(crate::track::Compression::Deflate),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"head".as_slice()))
			.unwrap();
		let group = subscriber.recv_group().await.unwrap().unwrap().compressed();
		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(futures::poll!(serve.as_mut()).is_pending());
		assert_eq!(read_meta_group(&first_stream(&log).0).1, vec![4]);

		let open = old
			.create_frame(crate::frame::Info {
				timestamp: Timestamp::from_millis(1).unwrap(),
				size: 1,
			})
			.unwrap();

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(read_meta_group(&first_stream(&log).0).1, vec![4, 1]);
		drop(open);
	}

	/// A group left open after its last frame bills that frame once the transport acknowledges
	/// it. Nothing else happens on the stream, and an acknowledgement never wakes `poll_closed`
	/// (as on QUIC), so the serve loop must be waiting on delivery while it waits for a frame.
	#[kio::test]
	async fn an_idle_group_bills_its_last_frame_when_acknowledged() {
		const FRAME: usize = 1000;
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let billed = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
				.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
				.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
		};
		let session = SinkSession::default();
		let log = session.log.clone();
		log.ack(0);
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::ZERO, vec![b'x'; FRAME]))
			.unwrap();
		let meter = registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default());
		let consumer = subscriber
			.recv_group()
			.await
			.unwrap()
			.expect("the group")
			.with_meter(meter);

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = Box::pin(subscription.serve_group(0, 0, handle, consumer));
		let woken = Arc::new(Woken::default());
		let waker = std::task::Waker::from(woken.clone());
		let mut cx = std::task::Context::from_waker(&waker);
		assert!(serve.as_mut().poll(&mut cx).is_pending(), "the group stays open");
		assert!(
			log.writes.lock().unwrap().iter().filter(|byte| **byte == b'x').count() == FRAME,
			"the transport took the frame"
		);
		assert_eq!(billed(), (0, 0), "nothing is acknowledged yet");

		woken.0.store(false, Ordering::Relaxed);
		log.ack(u64::MAX);
		assert!(
			woken.0.load(Ordering::Relaxed),
			"the acknowledgement wakes the serve loop"
		);
		assert!(serve.as_mut().poll(&mut cx).is_pending(), "the group stays open");
		assert_eq!(billed(), (FRAME as u64, 1));
		drop(group);
	}

	/// A waker that records being woken.
	#[derive(Default)]
	struct Woken(std::sync::atomic::AtomicBool);

	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}

	/// A group parked at its tail when the budget gives up resets with `Old`. A FIN would
	/// tell the next hop the frames it already has are the whole group.
	#[kio::test]
	async fn a_group_parked_at_its_tail_expires_with_old() {
		let log = Log::default();
		let session = SinkSession::new(log.clone());
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"parked waiting for the next frame"
		);

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
		old.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	}

	/// The final payload remains guarded after its frame has advanced the group cursor.
	#[kio::test]
	async fn blocked_final_transport_chunk_expires_with_the_group() {
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_uni(gate.consume());
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let old = track.append_next().unwrap();
		let mut frame = old
			.create_frame(frame::Info {
				timestamp: Timestamp::ZERO,
				size: 2,
			})
			.unwrap();
		frame.write(b"a".as_slice()).unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"waiting for the final byte"
		);

		let Ok(mut open) = gate.write() else {
			panic!("transport gate closed");
		};
		*open = false;
		drop(open);
		frame.write(b"b".as_slice()).unwrap();
		frame.finish().unwrap().finish().unwrap();
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"the final byte is transport-blocked"
		);

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
		assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
	}

	/// A subscription group keeps checking the max delay while transport stream credit is
	/// exhausted, so returning credit is reserved for content that is still live.
	#[kio::test]
	async fn blocked_transport_open_expires_with_the_group() {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		old.finish().unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"stream credit is exhausted"
		);

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(serve.await, Err(Error::Stream(StreamError::Old))));
	}

	/// Step `run` until it has nothing ready, yielding between steps so a long drain stays
	/// under the simulator's per-poll limit.
	async fn settle_run(run: &mut TrackRun, writer: &mut Writer<crate::transport::boxed::SendStream, Version>) {
		while run.poll_step(writer, &kio::Waiter::noop()).is_ready() {
			kio::clock::sim::yield_now().await;
		}
	}

	/// A peer withholding stream credit makes each subscription hold one group machine, however
	/// many tracks it subscribes to and groups they publish: the backlog waits in the cache.
	/// Granting credit then serves every group still worth sending.
	#[kio::test]
	async fn withheld_credit_holds_one_group_machine_per_subscription() {
		for (tracks, groups) in [(1, 1), (1, 64), (16, 1), (16, 64)] {
			let gate = kio::Producer::new(false);
			let session = SinkSession::gated_open_uni(gate.consume());
			let mut runs: Vec<_> = (0..tracks)
				.map(|_| {
					let track = track::Producer::new(
						Arc::new(broadcast::Info::default()),
						"test",
						crate::track::Info::timed(),
					);
					// Nothing goes stale, so only the credit bounds what is held.
					let subscriber =
						track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
					let (run, writer, _) = lite_run(Version::Lite07, session.clone(), subscriber);
					(track, run, writer)
				})
				.collect();

			for key in 0..groups {
				for (track, run, writer) in &mut runs {
					write_group(track, key, key);
					settle_run(run, writer).await;
				}
				let held: usize = runs.iter().map(|(_, run, _)| run.machines()).sum();
				assert_eq!(held, tracks, "{tracks} tracks after {} groups each", key + 1);
			}

			*gate.write().ok().unwrap() = true;
			for (_, run, writer) in &mut runs {
				settle_run(run, writer).await;
				assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), groups);
				assert_eq!(run.machines(), 0, "every group was served");
			}
		}
	}

	/// A group waiting for stream credit that the cache evicts leaves at once, named with
	/// SUBSCRIBE_DROP, rather than spending the credit on a reset once it arrives. The next
	/// group takes its place.
	#[kio::test]
	async fn an_evicted_group_waiting_for_credit_leaves_at_once() {
		let version = Version::Lite07;
		let gate = kio::Producer::new(false);
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);

		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.machines(), 1, "group 0 waits for credit");

		group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.machines(), 0, "the evicted group leaves without credit");
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);

		write_group(&mut track, 1, 1);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.machines(), 1, "group 1 takes its place");

		*gate.write().ok().unwrap() = true;
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			1,
			"the credit goes to group 1 alone"
		);
	}

	/// After a stall, the credit goes to the live edge: the group parked when credit ran out
	/// expires, and the cursor skips the backlog the budget gave up on while it waited.
	#[kio::test]
	async fn credit_after_a_stall_serves_the_live_edge() {
		let version = Version::Lite07;
		let gate = kio::Producer::new(false);
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
		for key in 0..10 {
			write_group(&mut track, key, key * 1000);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert!(run.machines() <= 1);
			kio::clock::sim::advance(Duration::from_secs(1)).await;
		}

		*gate.write().ok().unwrap() = true;
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			1,
			"one stream, for the newest group"
		);
		let drops = drops(&mut writer, &log, version).await;
		assert_eq!(drops.first(), Some(&(0, 0)), "the parked group expired");
		assert!(
			drops.iter().all(|&(_, end)| end < 9),
			"the newest group is not dropped: {drops:?}"
		);
	}

	/// A stream parked on the transport resets once the cache evicts the part of its group
	/// it has not read: the rest can never be sent, so the buffered bytes are released
	/// rather than held until the peer grants flow control.
	#[kio::test]
	async fn blocked_transport_write_resets_once_the_group_is_evicted() {
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_uni(gate.consume());
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut producer = track.append_next().unwrap();
		producer
			.write_frame(Frame::new(Timestamp::ZERO, b"head".as_slice()))
			.unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(
			futures::poll!(serve.as_mut()).is_pending(),
			"transport write is blocked"
		);

		producer.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
		assert!(matches!(
			futures::poll!(serve.as_mut()),
			Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
		));
		assert_eq!(log.resets(), vec![crate::StreamError::Evicted.to_code()]);
	}

	/// A group that completes cleanly must not reset at all. The completion path
	/// releases the stream via `poll_close`; leaving the writer to drop after
	/// `finish()` would fire the Drop fallback and tack a spurious Cancel reset
	/// onto a stream the peer already acknowledged.
	#[kio::test]
	async fn completed_group_does_not_reset() {
		let log = Log::default();
		let session = SinkSession::new(log.clone());

		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"hello".as_slice()))
			.unwrap();
		let consumer = group.consume();
		group.finish().unwrap();

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		subscription.serve_group(0, 0, handle, consumer).await.unwrap();

		assert_eq!(log.resets(), Vec::<u32>::new(), "clean completion must not reset");

		// The group held rank 0 (most urgent); the transport sends higher values
		// first, so every send order set on the stream must be the maximum.
		let priorities = log.priorities();
		assert!(!priorities.is_empty(), "the group stream must set a priority");
		assert!(
			priorities.iter().all(|&p| p == 255),
			"rank 0 must reach the transport as send order 255: {priorities:?}",
		);
	}

	/// A FIN holds the group's bytes until the peer acknowledges it, so a group that
	/// goes stale while waiting still expires instead of pinning them.
	#[kio::test]
	async fn unacknowledged_fin_expires_with_the_group() {
		let session = SinkSession::new(Log::default()).with_unacked_fin();
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut subscriber = track.subscribe(None);
		let mut old = track.append_next().unwrap();
		old.write_frame(Frame::new(old.key_time(), b"old".as_slice())).unwrap();
		old.finish().unwrap();
		let group = subscriber.recv_group().await.unwrap().expect("old group");

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, group));
		assert!(futures::poll!(serve.as_mut()).is_pending(), "the FIN is unacknowledged");
		assert!(log.resets().is_empty());

		kio::clock::sim::advance(Duration::from_secs(1)).await;
		let mut edge = track.append_next().unwrap();
		edge.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"edge".as_slice()))
			.unwrap();
		edge.finish().unwrap();

		assert!(matches!(
			futures::poll!(serve.as_mut()),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		));
		assert_eq!(log.resets(), vec![crate::StreamError::Old.to_code()]);
	}

	/// The transport keeps scheduling a finished stream's retransmissions until the
	/// FIN is acknowledged, so queue and SUBSCRIBE_UPDATE reorders still reach it.
	#[kio::test]
	async fn unacknowledged_fin_follows_priority_changes() {
		let session = SinkSession::new(Log::default()).with_unacked_fin();
		let log = session.log.clone();
		let steer = kio::Producer::new(Steer::default());
		let subscription = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version: Version::Lite06,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"hello".as_slice()))
			.unwrap();
		let consumer = group.consume();
		group.finish().unwrap();

		let handle = subscription.priority.insert(Priority::new(0, 0, 0));
		let queue = subscription.priority.clone();
		let mut serve = std::pin::pin!(subscription.serve_group(0, 0, handle, consumer));
		assert!(futures::poll!(serve.as_mut()).is_pending(), "the FIN is unacknowledged");
		assert_eq!(log.priorities().last(), Some(&255));

		// A newer group of the same subscription goes first.
		let _newer = queue.insert(Priority::new(0, 0, 1));
		assert!(futures::poll!(serve.as_mut()).is_pending());
		assert_eq!(log.priorities().last(), Some(&254));

		// A SUBSCRIBE_UPDATE raising this track reranks it above the newer group.
		steer.write().ok().expect("the group watches the priority").priority = 1;
		assert!(futures::poll!(serve.as_mut()).is_pending());
		assert_eq!(log.priorities().last(), Some(&255));
		assert!(log.resets().is_empty());
	}

	/// A lite-07 subscription's run loop, from group 0, and the log of its subscribe stream.
	fn lite07_run(
		session: SinkSession,
		track: track::Subscriber,
	) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
		lite_run(Version::Lite07, session, track)
	}

	/// A subscription's run loop on `version`, from group 0, and the log of its subscribe stream.
	/// Forward the parts of `range` a cursor would, which its record lets out over what it
	/// already reported.
	fn forward(
		run: &mut TrackRun,
		range: Range<u64>,
		hole: &Hole,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
	) {
		while let Some(gap) = run.track.record_mut().report(range.clone(), hole, false) {
			run.forward_range(gap, hole.clone(), writer).unwrap();
		}
	}

	/// Each Group Stream's Group Start on `log`'s session, in order.
	fn group_headers(log: &Log, version: Version) -> Vec<u64> {
		let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
		for (id, sent) in log.trail() {
			if let Sent::Write(bytes) = sent {
				streams.entry(id).or_default().extend(bytes);
			}
		}
		let mut headers: Vec<_> = streams
			.values()
			.map(|bytes| {
				crate::coding::decode_buf(&mut bytes.as_slice(), version, |r, v| {
					assert_eq!(lite::DataType::decode(r, v)?, lite::DataType::Group);
					let group = lite::Group::decode(r, v)?;
					Ok(group.key)
				})
				.unwrap()
			})
			.collect();
		headers.sort();
		headers
	}

	fn lite_run(
		version: Version,
		session: SinkSession,
		track: track::Subscriber,
	) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
		let log = Log::default();
		let writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log.clone())),
			version,
		);
		let steer = kio::Producer::new(Steer::default());
		let ctx = Subscription {
			session: crate::driver::Transport::new(session.clone()),
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group: None,
			steer: steer.consume(),
			steer_seen: Steer::default(),
			version,
			stamp: Stamp::new(Version::Lite06, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let start_range = if version.has_ranges() {
			lite::Range {
				start: Some(lite::Anchor::Time(0)),
				end: None,
				..lite::Range::OPEN
			}
		} else {
			lite::Range::span(Some(0), 0, None, None)
		};
		let bounds = Bounds::new(&[start_range], None);
		(TrackRun::new(ctx, track, bounds, 0, steer), writer, log)
	}

	/// [`lite07_run`] with the SUBSCRIBE asking for `ranges` on `track`.
	fn lite07_run_ranges(
		track: &track::Producer,
		ranges: &[lite::Range],
	) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
		let bounds = Bounds::new(ranges, None);
		// The ranges as the SUBSCRIBE asked them: on lite-07 only a live join's own max expires a group.
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let (mut run, writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		asked(&mut run, &bounds.ranges);
		(run, writer, log)
	}

	/// Make `run` answer a SUBSCRIBE that carried `ranges`, as [`TrackRun::new`] does.
	fn asked(run: &mut TrackRun, ranges: &[crate::track::Range]) {
		run.initial = ranges.len() as u64;
		run.requested = Requested::new((0..).zip(ranges.iter().copied()));
		run.answer = Answer::new(run.ctx.version);
		if let Some(answer) = run.answer.ranges() {
			for (id, range) in (0..).zip(ranges) {
				answer.ask(id, Unstarted::new(range, false));
			}
		}
		run.unpinned = Unpinned::default();
		for (id, range) in (0..).zip(ranges) {
			run.unpinned.insert(id, due(range, false));
		}
	}

	/// [`lite_run`] with the SUBSCRIBE naming group `start`.
	fn lite_run_from(
		version: Version,
		track: track::Subscriber,
		start: u64,
	) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
		let (run, writer, log) = lite_run(version, SinkSession::new(Log::default()), track);
		let bounds = Bounds::new(&[lite::Range::span(Some(start), 0, None, None)], None);
		(
			TrackRun::new(run.ctx, run.track, bounds, start, run.steer_tx),
			writer,
			log,
		)
	}

	#[kio::test]
	async fn wanted_updates_ignore_stale_groups_and_recheck_the_ratio() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"refresh",
			track::Info::default().with_refresh(crate::track::Refresh::default().with_ratio(1)),
		);
		let subscriber = track.subscribe(None);
		let (mut run, _, _) = lite_run(Version::Lite07, SinkSession::new(Log::default()), subscriber);
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
			.unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"more"[..]))
			.unwrap();
		group.finish().unwrap();
		let update = |wanted_group| lite::SubscribeUpdate {
			wanted_group,
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			order: Order::Descending,
		};
		run.replace(update(Some(0)));
		assert_eq!(track.demand().wanted_start(), Some(0), "stale request is not a join");
		run.replace(update(Some(1)));
		assert_eq!(track.demand().wanted_start(), Some(1));
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
			.unwrap();
		group.finish().unwrap();
		run.replace(update(Some(1)));
		assert_eq!(
			track.demand().wanted_start(),
			Some(1),
			"answered request stays answered"
		);
		run.replace(update(Some(2)));
		assert_eq!(track.demand().wanted_start(), Some(1), "new hop judges its own ratio");
	}

	fn write_group(track: &mut track::Producer, key: u64, millis: u64) {
		let mut group = track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}

	/// A datagram sender for subscription 0 on `session`, stamping in milliseconds.
	fn datagram_send(version: Version, session: SinkSession) -> DatagramSend {
		let session = crate::driver::Transport::new(session);
		let group = session.send_group(crate::priority::group(3, 0));
		DatagramSend {
			session,
			id: 0,
			version,
			stamp: Stamp::new(version, Some(crate::Timescale::MILLI)).unwrap(),
			publisher: 0,
			group,
			stats: crate::stats::Scope::default(),
			end: 0,
		}
	}

	/// The encoded body must fit both the wire cap and the transport's smaller limit.
	#[kio::test]
	async fn datagrams_fit_the_wire_and_transport_limits() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for transport in [900usize, 1200, 1400] {
				for size in [899usize, 900, 901, 1199, 1200, 1201] {
					let session = SinkSession::new(Log::default()).with_datagrams(transport);
					let log = session.log.clone();
					// Three one-byte fields: lite-07's type, subscribe, and timestamp, or the
					// older subscribe, sequence, and timestamp.
					let header = 3;
					datagram_send(version, session)
						.send(
							crate::datagram::Datagram::new(Timestamp::ZERO, vec![0; size - header]),
							None,
						)
						.unwrap();
					assert_eq!(
						log.datagrams.lock().unwrap().len(),
						usize::from(size <= transport.min(1200)),
						"{version}: body {size}, transport {transport}"
					);
				}
			}
		}
	}

	/// A datagram a lite-05/06 hop delivered under a sequence goes out under it again, so two
	/// payloads at one tick stay distinct; any other takes its unrescaled timestamp key, so
	/// microsecond datagrams never collide on one millisecond.
	#[kio::test]
	async fn legacy_sequences_survive_a_hop_and_derive_from_the_unrescaled_key() {
		for version in [Version::Lite05, Version::Lite06] {
			let session = SinkSession::new(Log::default()).with_datagrams(1200);
			let log = session.log.clone();
			let mut send = datagram_send(version, session);
			let tick = Timestamp::new(7, crate::Timescale::MILLI).unwrap();
			for (payload, wire) in [("a", Some(1)), ("b", Some(2))] {
				send.send(crate::datagram::Datagram::new(tick, payload), wire).unwrap();
			}
			let micros = Timestamp::new(1_234_567, crate::Timescale::MICRO).unwrap();
			send.send(crate::datagram::Datagram::new(micros, "c"), None).unwrap();

			let sent: Vec<_> = log
				.datagrams
				.lock()
				.unwrap()
				.iter()
				.map(|body| lite::Datagram::decode(body.clone(), version).unwrap())
				.map(|body| (body.sequence, body.timestamp))
				.collect();
			assert_eq!(
				sent,
				[(Some(1), 7), (Some(2), 7), (Some(1_234_567), 1_234)],
				"{version}"
			);
			// The end declares the highest sequence, and drops everything below it.
			let (end, span) = DatagramEnd(send.end).settle(0);
			assert_eq!(end, 1_234_568);
			assert_eq!(span, Some(0..1_234_568));
		}
	}

	/// A datagram track that ends before its stream track keeps the keys it sent for the
	/// stream's end, so a client that took a datagram never sees an end at or below it.
	#[kio::test]
	async fn legacy_datagram_keys_outlive_their_track() {
		let mut producer = datagram::Info::default()
			.with_timescale(crate::Timescale::MILLI)
			.produce("events");
		let session = SinkSession::new(Log::default()).with_datagrams(1200);
		let mut legacy = LegacyDatagrams {
			demand: false,
			id: 0,
			priority: 0,
			timescale: Some(crate::Timescale::MILLI),
			phase: DatagramPhase::Sending {
				consumer: producer.consume(),
				send: datagram_send(Version::Lite06, session),
			},
		};
		producer
			.write(crate::datagram::Datagram::new(
				Timestamp::new(20, crate::Timescale::MILLI).unwrap(),
				"d",
			))
			.unwrap();
		let waiter = kio::Waiter::noop();
		assert_eq!(legacy.poll_next(&waiter), Poll::Ready(true));
		producer.finish();
		assert_eq!(legacy.poll_next(&waiter), Poll::Ready(false));
		assert!(
			matches!(legacy.phase, DatagramPhase::Ended { end: 21 }),
			"the ended track's demand is released"
		);
		assert_eq!(legacy.poll_next(&waiter), Poll::Ready(false));
		// The stream ends at 5 while key 20 went out: the end covers it, and drops what's above 5.
		assert_eq!(legacy.settle(5), (21, Some(5..21)));
	}

	/// SUBSCRIBE_END covers the highest datagram key, and drops everything above the stream's own
	/// end, but never a key below it, which the stream's groups may still be in flight at.
	#[test]
	fn datagram_end_settles_above_the_streams_end() {
		assert_eq!(DatagramEnd(0).settle(4), (4, None));
		assert_eq!(DatagramEnd(13).settle(4), (13, Some(4..13)));
		// A key below the stream's end opens nothing above it.
		assert_eq!(DatagramEnd(3).settle(4), (4, None));
		// A stream end past every datagram key stays the end, with nothing to drop.
		assert_eq!(DatagramEnd(13).settle(20), (20, None));
	}

	/// A datagram goes in its subscription's send group, newest first.
	#[kio::test]
	async fn datagrams_rank_within_their_subscription() {
		let session = SinkSession::new(Log::default()).with_groups().with_datagrams(1200);
		let log = session.log.clone();
		let mut send = datagram_send(Version::Lite07, session);
		for key in [4, 9] {
			send.send(
				crate::datagram::Datagram::new(Timestamp::new(key, crate::Timescale::MILLI).unwrap(), "d"),
				None,
			)
			.unwrap();
		}
		assert_eq!(
			log.datagram_ranks(),
			[4, 9].map(|key| (Some(0), crate::priority::in_group(key, 0, Order::Descending)))
		);

		// Without send groups, the rank goes alone.
		let session = SinkSession::new(Log::default()).with_datagrams(1200);
		let log = session.log.clone();
		datagram_send(Version::Lite07, session)
			.send(
				crate::datagram::Datagram::new(Timestamp::new(4, crate::Timescale::MILLI).unwrap(), "d"),
				None,
			)
			.unwrap();
		assert_eq!(
			log.datagram_ranks(),
			[(None, crate::priority::in_group(4, 0, Order::Descending))]
		);
	}

	/// On a transport with send groups, a subscription opens one at its priority and its
	/// group streams join it, ranked newest first by key alone: the session-wide queue
	/// takes no part. A SUBSCRIBE_UPDATE moves the group once, and an order flip re-stamps
	/// the open streams.
	#[kio::test]
	async fn grouped_streams_rank_within_their_subscription() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		// Old groups stay worth sending, so both are in flight at once.
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let log = session.log.clone();
		let (mut run, mut writer, _) = lite_run(Version::Lite06, session.clone(), subscriber);
		run.ctx.group = crate::transport::poll::Session::send_group(&run.ctx.session, 3);

		write_group(&mut track, 0, 0);
		write_group(&mut track, 1, 1);
		{
			let mut poll = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			assert!(futures::poll!(poll.as_mut()).is_pending());
		}
		assert_eq!(log.groups(), [(0, 3)]);
		assert_eq!(
			log.joins(),
			[(0, 0), (1, 0)],
			"each stream joins the subscription's group"
		);
		assert_eq!(log.orders(), [(0, 3), (1, 1)], "newer groups first");
		assert!(log.priorities().is_empty(), "the session queue ranks no stream");

		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: Order::Ascending,
			priority: 7,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		{
			let mut poll = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			assert!(futures::poll!(poll.as_mut()).is_pending());
		}
		assert_eq!(
			log.groups(),
			[(0, 3), (0, crate::priority::group(7, 0))],
			"one move for the subscription"
		);
		let mut flipped = log.orders()[2..].to_vec();
		flipped.sort();
		// Stream 0 carries group 1, which went first.
		assert_eq!(flipped, [(0, -1), (1, 1)], "older groups first");
	}

	/// A group with more frames ready than one poll's budget drains over several polls,
	/// so a sibling (the transport's driver, say) runs in between.
	#[kio::test]
	async fn a_long_group_drains_within_the_budget() {
		/// `GroupServe`'s passes per poll; each writes at most one frame.
		const BUDGET: usize = 32;
		const FRAMES: usize = 4_000;
		const PAYLOAD: usize = 100;

		type Task = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)));
		let log = Log::default();
		let (mut run, mut writer, _) = lite07_run(SinkSession::new(log.clone()).with_unacked_fin(), subscriber);

		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		for millis in 0..FRAMES as u64 {
			group
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), vec![0u8; PAYLOAD]))
				.unwrap();
		}
		group.finish().unwrap();

		let mut tasks: kio::Tasks<Task> = kio::Tasks::new();
		let turns = Arc::new(AtomicU64::new(0));
		let counted = turns.clone();
		tasks.push(Box::new(move |waiter: &kio::Waiter| {
			counted.fetch_add(1, Ordering::Relaxed);
			waiter.waker().wake_by_ref();
			Poll::Pending
		}));
		tasks.push(Box::new(move |waiter: &kio::Waiter| {
			run.poll(&mut writer, waiter).map(|res| res.expect("serve"))
		}));

		// A frame's header takes well under a payload more, and a poll may also flush what
		// the last one buffered.
		let most = 2 * (BUDGET + 1) * 2 * PAYLOAD;
		let mut polls = 0;
		kio::wait(|owner| {
			if log.writes.lock().unwrap().len() >= FRAMES * PAYLOAD {
				return Poll::Ready(());
			}
			let before = log.writes.lock().unwrap().len();
			assert!(tasks.poll(owner).is_pending(), "the serve never ends");
			polls += 1;
			let wrote = log.writes.lock().unwrap().len() - before;
			assert!(wrote <= most, "one poll wrote {wrote} bytes");
			assert_eq!(turns.load(Ordering::Relaxed), polls, "the sibling missed a turn");
			assert!(polls <= FRAMES as u64, "the serve stalled");
			Poll::Pending
		})
		.await;
	}

	/// SUBSCRIBE_START tells the subscriber where each range's start landed, which a live join
	/// or time start leaves it no way to work out from the groups it receives.
	#[kio::test]
	async fn lite07_start_names_each_resolved_range_start() {
		use crate::track::Range;

		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..5 {
			write_group(&mut track, key * 1000, key * 1000);
		}
		let ranges = track::Subscription::default()
			.with_ranges([
				// A live join a second behind the newest frame, at 4 s.
				Range::from(crate::track::Start::Live {
					min: Some(Duration::from_secs(1)),
					max: Some(std::time::Duration::ZERO),
				}),
				Range {
					start: crate::track::Start::Time(1500),
					end: Some(1999),
					..Default::default()
				},
				// Empty, so it starts nowhere.
				Range::EMPTY,
				// Empty only once its join resolves to group 3000.
				Range {
					start: crate::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(std::time::Duration::ZERO),
					},
					end: Some(1999),
					..Default::default()
				},
			])
			.with_max(Duration::from_secs(3600))
			.ranges;
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(ranges.clone()));
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		asked(&mut run, &ranges);
		let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));
		assert!(futures::poll!(run.as_mut()).is_pending());

		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut sent = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
			buf = &buf[size..];
			sent.push(msg);
		}
		assert_eq!(starts(&sent), [(0, Some(3000)), (1, Some(1000)), (2, None), (3, None)]);
	}

	/// A time range ending before the first group held, or a relay's probe of one time, starts
	/// at its time, never below it: a start at or before the time names the group containing it.
	/// So it does whether nothing accounts for the keys below that group or the producer
	/// skipped them, and whether the SUBSCRIBE carried the range or an update added it.
	#[kio::test]
	async fn lite07_a_time_range_ending_before_every_group_starts_at_its_time() {
		use crate::track::Range;

		let time = |end| lite::Range {
			start: Some(lite::Anchor::Time(5)),
			end: Some(lite::Anchor::Time(end)),
			..lite::Range::OPEN
		};
		for skipped in [false, true] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			for key in [10, 11] {
				match skipped {
					true => {
						let frame = Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice());
						track.append_group(frame).unwrap().finish().unwrap();
					}
					false => write_group(&mut track, key, key),
				}
			}
			let ranges = track::Subscription::default()
				.with_ranges([
					Range {
						start: crate::track::Start::Time(5),
						end: Some(8),
						..Default::default()
					},
					Range {
						start: crate::track::Start::Time(5),
						end: Some(5),
						..Default::default()
					},
				])
				.with_max(Duration::from_secs(3600))
				.ranges;
			let subscriber = track.subscribe(track::Subscription::default().with_ranges(ranges.clone()));
			let _finished = track.finish().unwrap();
			let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
			asked(&mut run, &ranges);
			let _ = futures::poll!(std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter))));
			assert_eq!(
				starts(&responses(&mut writer, &log).await),
				[(0, Some(5)), (1, Some(5))],
				"carried, skipped {skipped}"
			);
			let live = [(0, time(8)), (1, time(5))];
			run.update(lite07_add(&run, &live, 2, &[time(8), time(5)]));
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let added: Vec<_> = (starts(&responses(&mut writer, &log).await).into_iter())
				.filter(|(id, _)| *id >= 2)
				.collect();
			assert_eq!(added, [(2, Some(5)), (3, Some(5))], "added, skipped {skipped}");
		}
	}

	/// Every response a run loop's subscribe stream carried, once flushed.
	async fn responses(
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		log: &Log,
	) -> Vec<lite::SubscribeResponse> {
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut responses = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
			buf = &buf[size..];
			responses.push(msg);
		}
		responses
	}

	/// Where each SUBSCRIBE_START in `responses` says its range starts, by Range ID.
	fn starts(responses: &[lite::SubscribeResponse]) -> Vec<(u64, Option<u64>)> {
		(responses.iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Start(start) => Some((start.id, start.start)),
				_ => None,
			})
			.collect()
	}

	/// A lite-07 update that keeps the ranges of `live` and adds `added`, each taking the next
	/// Range ID from `next`: every other range `run` holds is retired.
	fn lite07_add(run: &TrackRun, live: &[(u64, lite::Range)], next: u64, added: &[lite::Range]) -> LiveUpdate {
		let kept: Vec<u64> = live.iter().map(|(id, _)| *id).collect();
		lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: Some(Duration::from_secs(3600)),
			ranges: lite::Applied::Edit {
				retired: run
					.requested
					.ranges
					.keys()
					.filter(|id| !kept.contains(id))
					.copied()
					.collect(),
				added: (next..).zip(added.iter().copied()).collect(),
				retuned: Vec::new(),
			},
			order: Order::Descending,
		}
	}

	/// An update to `version` that keeps the one range the subscription holds, `range`.
	fn kept_range(version: Version, range: lite::Range) -> lite::Applied {
		match version.has_ranges() {
			true => lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: Vec::new(),
			},
			false => lite::Applied::Replace(vec![(0, range)]),
		}
	}

	/// A lite-07 update that adds or retires a range starting partway through a group moves
	/// that group's frame start with it, and another range covering the group serves it whole.
	#[kio::test]
	async fn lite07_an_edit_moves_frame_starts_with_its_ranges() {
		let track = track::Producer::new(Arc::new(broadcast::Info::default()), "test", track::Info::default());
		let (mut run, _, _) = lite07_run(SinkSession::new(Log::default()), track.subscribe(None));
		let edit = |retired: &[u64], added: &[(u64, lite::Range)]| lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: Some(Duration::from_secs(3600)),
			ranges: lite::Applied::Edit {
				retired: retired.to_vec(),
				added: added.to_vec(),
				retuned: Vec::new(),
			},
			order: Order::Descending,
		};
		let resume = lite::Range::span(Some(5), 2, None, None);
		run.update(edit(&[0], &[(1, resume)]));
		assert_eq!(run.frames.start(5), 2, "an added position");
		run.update(edit(&[], &[(2, lite::Range::span(Some(3), 0, None, None))]));
		assert_eq!(run.frames.start(5), 0, "another range covers the group");
		run.update(edit(&[2], &[]));
		assert_eq!(run.frames.start(5), 2, "the covering range retired");
		run.update(edit(&[], &[(1, lite::Range::span(Some(5), 0, None, None))]));
		assert_eq!(run.frames.start(5), 0, "replaced by a whole group");
		run.update(edit(&[], &[(1, resume)]));
		run.update(edit(&[1], &[(3, lite::Range::span(Some(4), 0, None, None))]));
		assert_eq!(run.frames.start(5), 0, "the position retired");
	}

	/// A live join added behind the SUBSCRIBE's start reports where it was placed, even when a
	/// later update lands before its SUBSCRIBE_START goes out: the update leaves it a live
	/// join, never pinned to a time start, which would turn its groups into history.
	#[kio::test]
	async fn lite07_a_join_updated_before_its_report_keeps_its_start() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..5 {
			write_group(&mut track, key * 1000, key * 1000);
		}
		let first = lite::Range::span(Some(4000), 0, None, None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(4000..),
		);
		let (mut run, mut writer, log) = lite_run_from(Version::Lite07, subscriber, 4000);

		// A live join two seconds behind the newest frame, at 4 s: group 2000, before delivery.
		let back = lite::Range {
			start: Some(lite::Anchor::Live {
				min: Some(Duration::from_secs(2)),
				max: None,
			}),
			end: None,
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, first)], 1, &[back]));
		// Before any SUBSCRIBE_START, another update leaves the join live.
		run.update(lite07_add(
			&run,
			&[(0, first), (1, back)],
			2,
			&[lite::Range::span(Some(9000), 0, None, None)],
		));
		assert_eq!(
			run.track.subscription().ranges[1].start,
			crate::track::Start::Live {
				min: Some(Duration::from_secs(2)),
				max: None
			},
			"still a live join"
		);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let started: Vec<_> = starts(&responses(&mut writer, &log).await)
			.into_iter()
			.filter(|(id, _)| *id == 1)
			.map(|(_, start)| start)
			.collect();
		assert_eq!(started, [Some(2000)]);
	}

	/// An added live join reaching back past groups its max already expired starts where it
	/// was placed, and names the expired groups in SUBSCRIBE_OLD under its max, so a reader
	/// that widens the max asks for them again.
	#[kio::test]
	async fn lite07_an_added_join_names_the_groups_its_max_expired() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..5 {
			write_group(&mut track, key * 1000, key * 1000);
		}
		let first = lite::Range::span(Some(0), 0, Some(0), None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(0..1),
		);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		// Placed at group 0, four seconds behind the 4 s edge, but groups 0 and 1 can present
		// nothing within 1.5 s of it.
		let back = lite::Range {
			start: Some(lite::Anchor::Live {
				min: Some(Duration::from_secs(4)),
				max: Some(Duration::from_millis(1500)),
			}),
			end: None,
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, first)], 1, &[back]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let responses = responses(&mut writer, &log).await;
		let started: Vec<_> = starts(&responses).into_iter().filter(|(id, _)| *id == 1).collect();
		assert_eq!(started, [(1, Some(0))]);
		let old: Vec<_> = (responses.iter())
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Old(old) => Some((old.groups.clone(), old.max_age)),
				_ => None,
			})
			.collect();
		assert_eq!(old, [(1000..1001, Duration::from_millis(1500))], "{responses:?}");
	}

	/// A range an update adds learns where it starts from SUBSCRIBE_START, after
	/// SUBSCRIBE_START, and keeps that start however many later updates leave it live.
	#[kio::test]
	async fn lite07_an_added_range_reports_its_start_and_keeps_it() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..5 {
			write_group(&mut track, key * 1000, key * 1000);
		}
		// Bounded below the groups the added range reaches, so its start is its own.
		let first = lite::Range::span(Some(0), 0, Some(0), None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(0..1),
		);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		// A live join two seconds behind the newest frame, at 4 s: group 2000.
		let back = lite::Range {
			start: Some(lite::Anchor::Live {
				min: Some(Duration::from_secs(2)),
				max: None,
			}),
			end: None,
			..lite::Range::OPEN
		};
		let join = |update: LiveUpdate| update;
		let live = [(0, first)];
		run.update(join(lite07_add(&run, &live, 1, &[back])));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let started = starts(&responses(&mut writer, &log).await);
		assert_eq!(started, [(0, Some(0)), (1, Some(2000))]);

		// Newer groups arrive, and another update leaves the range live: it still starts at 2 s.
		for key in 5..8 {
			write_group(&mut track, key * 1000, key * 1000);
		}
		let live = [(0, first), (1, back)];
		run.update(join(lite07_add(
			&run,
			&live,
			2,
			&[lite::Range::span(Some(9000), 0, None, None)],
		)));
		let resolved = run.track.resolved_range(1).map(|r| (r.start, r.end));
		assert_eq!(resolved, Some((2000, None)), "the update kept where it started");
		// The model keeps it a live join, placed by its Range ID rather than pinned to a time
		// start, so its groups stay live ones that expire past its max age.
		assert_eq!(
			run.track.subscription().ranges[1],
			track::Range {
				start: crate::track::Start::Live {
					min: Some(Duration::from_secs(2)),
					max: None
				},
				end: None,
				..Default::default()
			}
		);
	}

	/// A time start serves the group it resolved to once an update leaves it live, though that
	/// group starts below the time.
	#[kio::test]
	async fn lite07_a_time_start_serves_the_group_it_resolved_to() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		write_group(&mut track, 4000, 4000);
		write_group(&mut track, 6000, 6000);
		let served = lite::Range::span(Some(6000), 0, Some(6000), None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(6000..6001),
		);
		let session = Log::default();
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}
		// 4.5 s falls in the group at 4 s.
		let time = lite::Range {
			start: Some(lite::Anchor::Time(4500)),
			end: None,
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, served)], 1, &[time]));
		let live = [(0, served), (1, time)];
		run.update(lite07_add(
			&run,
			&live,
			2,
			&[lite::Range::span(Some(9000), 0, None, None)],
		));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let served: Vec<u64> = group_headers(&session, Version::Lite07);
		assert!(served.contains(&4000), "served {served:?}");
	}

	/// On the track's own publisher, a range an update adds below where delivery started starts
	/// at the first group it holds there, and serves them: a relay's fill reaching back past its
	/// live join asks for history only the source may still hold, so answering it with no start
	/// would have the relay give up groups the publisher has. One inside a group's span has
	/// none to deliver, wherever delivery starts.
	#[kio::test]
	async fn lite07_an_added_range_below_delivery_starts_where_the_source_holds_it() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		// Each group is held whole, so its span is known.
		for start in [0, 1000, 2000, 3000] {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
				.unwrap();
			group.finish_at(start + 1000).unwrap();
		}
		let live = lite::Range::span(Some(3000), 0, None, None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(3000..),
		);
		let session = Log::default();
		let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let bounds = Bounds::new(&[live], None);
		// A lite-07 cursor's floor is 0: SUBSCRIBE_START says where delivery starts.
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		// A range inside group 1000's span, where no other group starts, has none to deliver.
		let inside = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
			end: Some(lite::Anchor::Absolute(track::Position::group(1200))),
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, live)], 1, &[inside]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		// The groups below the live join, as a relay's fill asks for them.
		let fill = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(0))),
			end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, live), (1, inside)], 2, &[fill]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let started: Vec<_> = starts(&responses(&mut writer, &log).await)
			.into_iter()
			.filter(|(id, _)| *id != 0)
			.collect();
		assert_eq!(started, [(1, None), (2, Some(0))]);
		assert_eq!(group_headers(&session, Version::Lite07), [0, 1000, 2000, 3000]);

		// Now that delivery starts at 0, the range inside group 1000's span still has none.
		run.update(lite07_add(&run, &[(0, live), (1, inside), (2, fill)], 3, &[inside]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let started = starts(&responses(&mut writer, &log).await);
		assert_eq!(started.last(), Some(&(3, None)), "{started:?}");

		// One starting inside that span and reaching past it starts at the span's end.
		let across = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
			end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
			..lite::Range::OPEN
		};
		run.update(lite07_add(
			&run,
			&[(0, live), (1, inside), (2, fill), (3, inside)],
			4,
			&[across],
		));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let started = starts(&responses(&mut writer, &log).await);
		assert_eq!(started.last(), Some(&(4, Some(2000))), "{started:?}");
	}

	/// On a source with a fill handler, a range an update adds below delivery starts at its own
	/// start, so a group its cache let go there is asked of the handler, not skipped past.
	#[kio::test]
	async fn lite07_an_added_range_below_delivery_asks_the_source_fill_handler() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let requests = track.requests();
		for key in [1000, 2000, 3000] {
			write_group(&mut track, key, key);
		}
		// The cache let group 1000 go, which the handler restores from the source's store.
		track.evict(1000);
		let live = lite::Range::span(Some(3000), 0, None, None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(3000..),
		);
		let session = Log::default();
		let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let bounds = Bounds::new(&[live], None);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		let fill = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(1000))),
			end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, live)], 1, &[fill]));
		let waiter = kio::Waiter::noop();
		// The keys between the groups the source holds name none it ever produced.
		let restore = (0..100)
			.find_map(|_| {
				let _ = run.poll_step(&mut writer, &waiter);
				let Poll::Ready(Ok(fill)) = requests.poll_requested_fill(&waiter) else {
					return None;
				};
				let keys = fill.start().group..fill.end();
				if keys.contains(&1000) {
					return Some(fill);
				}
				fill.drop_groups(keys);
				None
			})
			.expect("the handler is asked for the group the source lacks");
		let mut group = restore.accept(1000, None).unwrap().expect("not yet held");
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		drop(restore);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let started: Vec<_> = starts(&responses(&mut writer, &log).await)
			.into_iter()
			.filter(|(id, _)| *id != 0)
			.collect();
		assert_eq!(started, [(1, Some(1000))]);
		let mut served = group_headers(&session, Version::Lite07);
		served.sort();
		assert_eq!(served, [1000, 2000, 3000]);
	}

	/// On a source with a fill handler, a range an update adds starting inside a group's span
	/// starts at that span's end, since no group starts in it for the handler to restore.
	#[kio::test]
	async fn lite07_an_added_range_inside_a_span_skips_it_on_a_fill_handler_source() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let requests = track.requests();
		// Each group is held whole, so its span is known.
		for start in [1000, 2000, 3000] {
			let mut group = track.create_empty(group::Info { start }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
				.unwrap();
			group.finish_at(start + 1000).unwrap();
		}
		let live = lite::Range::span(Some(3000), 0, None, None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(3000..),
		);
		let session = Log::default();
		let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let bounds = Bounds::new(&[live], None);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		// Starts inside group 1000's span [1000, 2000) and reaches past it.
		let fill = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(1100))),
			end: Some(lite::Anchor::Absolute(track::Position::group(3000))),
			..lite::Range::OPEN
		};
		// A range below every group, which lowers delivery to 0.
		let below = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(0))),
			end: Some(lite::Anchor::Absolute(track::Position::group(500))),
			..lite::Range::OPEN
		};
		let waiter = kio::Waiter::noop();
		let mut settle = |run: &mut TrackRun| {
			for _ in 0..100 {
				let _ = run.poll_step(&mut writer, &waiter);
				if let Poll::Ready(Ok(fill)) = requests.poll_requested_fill(&waiter) {
					fill.drop_groups(fill.start().group..fill.end());
				}
			}
		};
		run.update(lite07_add(&run, &[(0, live)], 1, &[fill]));
		settle(&mut run);
		run.update(lite07_add(&run, &[(0, live), (1, fill)], 2, &[below]));
		settle(&mut run);
		// The span's end still bounds it from below once delivery starts under it.
		run.update(lite07_add(&run, &[(0, live), (1, fill), (2, below)], 3, &[fill]));
		settle(&mut run);
		let started: Vec<_> = starts(&responses(&mut writer, &log).await)
			.into_iter()
			.filter(|(id, _)| *id != 0)
			.collect();
		assert_eq!(started, [(1, Some(2000)), (2, Some(0)), (3, Some(2000))]);
	}

	/// An update the model refuses, here a time start whose lookup the track's history
	/// handler refuses, ends the subscription with the refusal once the run reads under it,
	/// rather than serving under terms the model never took.
	#[kio::test]
	async fn lite07_a_refused_update_ends_the_subscription() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let requests = track.requests();
		write_group(&mut track, 9000, 9000);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(9000..9001),
		);
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		// Swap range 0 for a time before every group held, which the handler looks up.
		let later = lite::Range {
			start: Some(lite::Anchor::Time(7000)),
			end: Some(lite::Anchor::Time(100_000)),
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[], 1, &[later]));
		let waiter = kio::Waiter::noop();
		let lookup = (0..100)
			.find_map(|_| {
				let _ = run.poll_step(&mut writer, &waiter);
				match requests.poll_requested_fill(&waiter) {
					Poll::Ready(Ok(lookup)) => Some(lookup),
					_ => None,
				}
			})
			.expect("the time start asks the handler for its group");
		lookup.refuse_groups(7000..7001, Error::Timeout);
		drop(lookup);
		let result = (0..100)
			.find_map(|_| match run.poll_step(&mut writer, &waiter) {
				Poll::Ready(Err(err)) => Some(err),
				_ => None,
			})
			.expect("the refusal ends the subscription");
		assert!(matches!(result, Error::Timeout), "ended with {result:?}");
	}

	/// Where an added time start `time` resolves among `groups` (starts, in milliseconds),
	/// before and after a group starting at `newer` arrives and another update leaves it live,
	/// with whether it names that group. The run serves group `first` first.
	async fn time_start_across_an_update(groups: &[u64], first: u64, time: u64, newer: u64) -> [(u64, bool); 2] {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for &key in groups {
			write_group(&mut track, key, key);
		}
		let served = lite::Range::span(Some(first), 0, Some(first), None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(first..first + 1),
		);
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}
		let time = lite::Range {
			start: Some(lite::Anchor::Time(time)),
			end: None,
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[(0, served)], 1, &[time]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let before = run.track.resolved_range(1).expect("resolved");

		write_group(&mut track, newer, newer);
		let live = [(0, served), (1, time)];
		run.update(lite07_add(
			&run,
			&live,
			2,
			&[lite::Range::span(Some(99), 0, None, None)],
		));
		let after = run.track.resolved_range(1).expect("resolved");
		[(before.start, before.floored), (after.start, after.floored)]
	}

	/// A time start resolves once too: a newer group starting before its time doesn't move it
	/// once an update leaves the range live, group 0 included. One older than every group held
	/// still reaches back to the oldest, rather than becoming a floor at group 0.
	#[kio::test]
	async fn lite07_an_added_time_start_keeps_its_start() {
		let five = [0, 1000, 2000, 3000, 4000];
		// 4.5 s falls in the group at 4 s, the newest starting at or before it, until a group
		// starts at 4.2 s.
		assert_eq!(
			time_start_across_an_update(&five, 0, 4500, 4200).await,
			[(4000, true), (4000, true)]
		);
		// 1 s falls in the group at 0 until a group starts at 0.5 s.
		assert_eq!(
			time_start_across_an_update(&[0], 0, 1000, 500).await,
			[(0, true), (0, true)]
		);
		// 0.1 s is older than the group at 5 s, the oldest held.
		assert_eq!(
			time_start_across_an_update(&[5000], 5000, 100, 6000).await,
			[(0, false), (0, false)]
		);
	}

	/// A time start above every group held resolves to the latest group, which contains it,
	/// and serves it once an update leaves it live, before any group is served.
	#[kio::test]
	async fn lite07_a_time_start_in_the_latest_group_is_served() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		write_group(&mut track, 4000, 4000);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(0..),
		);
		let session = Log::default();
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let time = lite::Range {
			start: Some(lite::Anchor::Time(4500)),
			end: None,
			..lite::Range::OPEN
		};
		run.update(lite07_add(&run, &[], 1, &[time]));
		assert_eq!(run.track.resolved_range(1).map(|r| r.start), Some(4000));
		run.update(lite07_add(
			&run,
			&[(1, time)],
			2,
			&[lite::Range::span(Some(9000), 0, None, None)],
		));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let served: Vec<u64> = group_headers(&session, Version::Lite07);
		assert!(served.contains(&4000), "served {served:?}");
	}

	/// The gaps a lite-07 subscription's hopping ranges left behind were never served, so a
	/// range added back over them gets their groups rather than waiting on keys the wire
	/// never hears of.
	#[kio::test]
	async fn lite07_a_range_added_back_gets_the_gaps_left_behind() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..8 {
			write_group(&mut track, key, key);
		}
		let single = |key| lite::Range::span(Some(key), 0, Some(key), None);
		let bounds = Bounds::new(&[single(0)], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let session = Log::default();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		asked(&mut run, &bounds.ranges);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		for (id, key) in [(1, 2), (2, 4), (3, 6)] {
			run.update(lite07_add(&run, &[], id, &[single(key)]));
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		}
		assert_eq!(group_headers(&session, Version::Lite07), [0, 2, 4, 6]);

		run.update(lite07_add(
			&run,
			&[],
			4,
			&[lite::Range::span(Some(0), 0, Some(7), None)],
		));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let mut served = group_headers(&session, Version::Lite07);
		served.dedup();
		assert_eq!(served, (0..8).collect::<Vec<_>>(), "every key of the range is served");
		let holes: Vec<_> = (responses(&mut writer, &log).await.into_iter())
			.filter(|msg| matches!(msg, lite::SubscribeResponse::Drop(_)))
			.collect();
		assert!(holes.is_empty(), "nothing was given up: {holes:?}");
	}

	/// A range retired before SUBSCRIBE_START reported it gets none, and one still waiting
	/// once the track ends is reported with no start.
	#[kio::test]
	async fn lite07_a_retired_range_reports_no_start() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		write_group(&mut track, 0, 0);
		let first = lite::Range::span(Some(0), 0, None, None);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_max(Duration::from_secs(3600))
				.with_range(0..),
		);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		let added = lite::Range::span(Some(4), 0, None, None);
		// Added and retired before the run reported it.
		run.update(lite07_add(&run, &[(0, first)], 1, &[added]));
		run.update(lite07_add(&run, &[(0, first)], 2, &[]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some());
		assert_eq!(
			starts(&responses(&mut writer, &log).await),
			[(0, Some(0))],
			"a retired range was reported"
		);
	}

	/// An update before SUBSCRIBE_START that leaves only a start a lite-07 copy can't place yet
	/// answers it once the copy places it, never from the cursor's floor: the group the copy's
	/// upstream places it in may start below every group held.
	#[kio::test]
	async fn lite07_an_unplaced_start_waits_for_its_copy() {
		// Open, and through group 1000, which the copy already holds.
		for end in [None, Some(lite::Anchor::Time(1000))] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.received();
			track.anchored();
			write_group(&mut track, 1000, 1000);
			let kept = lite::Range {
				end,
				..lite::Range::span(Some(500), 0, None, None)
			};
			let (mut run, mut writer, log) =
				lite07_run_ranges(&track, &[lite::Range::span(Some(100), 0, None, None), kept]);
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
			assert!(
				run.answer.resolved().is_none(),
				"time 100 waits on the copy to place it"
			);

			run.update(lite07_add(&run, &[(1, kept)], 2, &[]));
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(starts(&responses(&mut writer, &log).await), [], "ending at {end:?}");

			track.time_starts([(500, Some(1000))]);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			// The retired range is owed no answer.
			let starts = starts(&responses(&mut writer, &log).await);
			assert_eq!(starts, [(1, Some(1000))], "ending at {end:?}");
		}
	}

	/// As [`lite07_an_unplaced_start_waits_for_its_copy`], on a relay's front
	/// whose copy already resolved a later range: that range names the group it resolved to,
	/// whatever the unplaced one still waits on.
	#[kio::test]
	async fn lite07_a_routed_range_past_an_unplaced_start_reports_its_start() {
		let mut routed = track::Routed::new("test", crate::track::Info::timed());
		routed.copy.received();
		routed.copy.anchored();
		write_group(&mut routed.copy, 1000, 1000);
		let initial = [
			lite::Range::span(Some(100), 0, None, None),
			lite::Range::span(Some(500), 0, None, None),
			lite::Range::span(Some(1000), 0, None, None),
		];
		let bounds = Bounds::new(&initial, None);
		let subscriber = routed
			.logical
			.consume()
			.subscribe(
				track::Subscription::default()
					.with_ranges(bounds.ranges.iter().copied())
					.with_max(Duration::from_secs(3600)),
			)
			.now_or_never()
			.expect("an accepted logical track answers at once")
			.unwrap();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		asked(&mut run, &bounds.ranges);
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		assert!(
			run.answer.resolved().is_none(),
			"time 100 waits on the copy to place it"
		);

		let live = [(1, initial[1]), (2, initial[2])];
		run.update(lite07_add(&run, &live, 3, &[]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// A range an update adds afterwards is told where it starts too.
		run.update(lite07_add(&run, &live, 3, &[initial[2]]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answers = starts(&responses(&mut writer, &log).await);
		assert_eq!(answers, [(2, Some(1000)), (3, Some(1000))]);

		// The unplaced one is answered once its copy places it.
		routed.copy.time_starts([(500, Some(1000))]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			starts(&responses(&mut writer, &log).await),
			[(2, Some(1000)), (3, Some(1000)), (1, Some(1000))]
		);
	}

	/// A relay's front that switched routes forwards the skips the replaced copy's publisher
	/// declared, never naming them not found once the track ends: every copy of the identity
	/// holds one content, so no route will produce those groups.
	#[kio::test]
	async fn lite07_a_front_forwards_a_replaced_copys_skips() {
		let mut routed = track::Routed::new("test", crate::track::Info::timed());
		routed.copy.received();
		routed.copy.anchored();
		write_group(&mut routed.copy, 0, 0);
		routed.copy.skip_groups(1..3);
		write_group(&mut routed.copy, 3, 3);
		let bounds = Bounds::new(&[lite::Range::span(None, 0, None, None)], None);
		let subscriber = routed
			.logical
			.consume()
			.subscribe(
				track::Subscription::default()
					.with_ranges(bounds.ranges.iter().copied())
					.with_max(Duration::from_secs(3600)),
			)
			.now_or_never()
			.expect("an accepted logical track answers at once")
			.unwrap();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		asked(&mut run, &bounds.ranges);

		// Switched before the run reports anything, so only the replaced copy knew the skip.
		let mut b = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		b.received();
		b.anchored();
		write_group(&mut b, 3, 3);
		write_group(&mut b, 4, 4);
		routed.switch(&b);
		b.finish_at(track::Position::group(5)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let holes = holes(&mut writer, &log).await;
		assert!(holes.contains(&("skip", 1..3)), "{holes:?}");
		assert!(
			!(holes.iter()).any(|(kind, run)| *kind == "drop" && run.start < 3 && run.end > 1),
			"{holes:?}"
		);
	}

	/// A relay's fresh copy is readable before its upstream answers, but says nothing of the live
	/// edge until then: a range from the oldest group is answered Empty only once the upstream
	/// says the track holds nothing, never from the empty cache alone.
	#[kio::test]
	async fn lite07_a_fresh_copy_answers_empty_only_once_its_upstream_does() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.await_edge();
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(responses(&mut writer, &log).await.is_empty());

		track.answer_edge();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		assert!(
			matches!(
				answered.as_slice(),
				[lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(0),
					largest: lite::Edge::Empty,
				})]
			),
			"{answered:?}"
		);
	}

	/// History stale under the track's own freshness bound is named below an oldest range's
	/// start, as a final run is: no budget a subscriber asks reaches past that bound, so a relay
	/// copy reading from the oldest group would otherwise wait on it forever.
	#[kio::test]
	async fn lite07_names_history_stale_under_the_bound_below_the_start() {
		let info = broadcast::Info {
			cache_duration: Some(Duration::from_secs(30)),
			..Default::default()
		};
		let track = track::Producer::new(Arc::new(info), "test", crate::track::Info::timed());
		let at = |millis| Timestamp::from_millis(millis).unwrap();
		let mut old = track.append_empty(at(10)).unwrap();
		old.write_frame(Frame::new(at(10), b"x".as_slice())).unwrap();
		old.finish().unwrap();
		let mut open = track.append_empty(at(1_000)).unwrap();
		for n in 0..60 {
			open.write_frame(Frame::new(at(1_000 + n * 1_000), b"x".as_slice()))
				.unwrap();
			kio::clock::sleep(Duration::from_secs(1)).await;
		}
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.answer.from(), Some(1_000));
		let named = holes(&mut writer, &log).await;
		assert_eq!(named.first().map(|(_, run)| run.start), Some(0), "{named:?}");
		assert_eq!(named.last().map(|(_, run)| run.end), Some(1_000), "{named:?}");
	}

	#[kio::test]
	async fn lite07_drops_history_expired_under_publisher_max_age() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_max_age(Duration::ZERO),
		);
		write_group(&mut track, 5, 5);
		write_group(&mut track, 6, 6);
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::OPEN]);
		settle_run(&mut run, &mut writer).await;
		assert_eq!(holes(&mut writer, &log).await, [("drop", 5..6)]);
	}

	/// A copy whose feed start resolved before its upstream said where the live edge is resolves
	/// delivery with no range answered: a range following the edge waits for it. A skip given
	/// up meanwhile waits for that START too, since a subscriber reads none before the first.
	#[kio::test]
	async fn lite07_withholds_drops_until_a_range_is_answered() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.await_edge();
		track.set_live(None, None, Some(0)).unwrap();
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
		track.skip_groups(0..2);
		write_group(&mut track, 2, 2);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.answer.resolved(), Some(2), "delivery resolved");
		assert!(responses(&mut writer, &log).await.is_empty());

		track.answer_edge();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		assert!(
			matches!(
				answered.as_slice(),
				[
					lite::SubscribeResponse::Start(lite::SubscribeStart {
						id: 0,
						start: Some(_),
						largest: lite::Edge::Largest(_),
					}),
					lite::SubscribeResponse::Skip(skip),
				] if skip.groups == (0..2)
			),
			"{answered:?}"
		);
	}

	/// A copy whose source has yet to say where its feed starts serves each group as it lands,
	/// rather than hold the first one and the cursor behind it until the source answers.
	#[kio::test]
	async fn lite07_serves_groups_before_the_source_says_where_its_feed_starts() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.request_start(None).unwrap();
		let session = Log::default();
		let bounds = Bounds::new(&[lite::Range::OPEN], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		asked(&mut run, &bounds.ranges);
		write_group(&mut track, 5, 5);
		write_group(&mut track, 6, 6);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, Version::Lite07), [5, 6]);
		assert_eq!(starts(&responses(&mut writer, &log).await), []);

		track.start_resolved(5).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(5))]);
	}

	/// A time start a relay's copy has yet to place, added beside a range starting later, is
	/// served from the group its upstream places it in, though that group starts below the time.
	#[kio::test]
	async fn lite07_an_unplaced_time_start_serves_the_group_below_its_time() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.request_start(Some(0)).unwrap();
		track.time_starts([(2000, Some(2000))]);
		write_group(&mut track, 1000, 1000);
		write_group(&mut track, 2000, 2000);
		let time = |at| lite::Range {
			start: Some(lite::Anchor::Time(at)),
			..lite::Range::OPEN
		};
		let session = Log::default();
		let bounds = Bounds::new(&[time(2000)], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		asked(&mut run, &bounds.ranges);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		run.update(lite07_add(&run, &[(0, time(2000))], 1, &[time(5000)]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let live = [(0, time(2000)), (1, time(5000))];
		run.update(lite07_add(&run, &live, 2, &[time(1500)]));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		track.time_starts([(2000, Some(2000)), (1500, Some(1000))]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, Version::Lite07), [1000, 2000]);
	}

	/// A range following the live edge on a copy whose track declared its end before this hop
	/// learned the edge is still answered once the track finishes, and the drop withheld for
	/// that first answer goes out after it.
	#[kio::test]
	async fn lite07_a_finished_track_answers_a_live_range_and_its_withheld_drops() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.await_edge();
		track.request_start(Some(0)).unwrap();
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::OPEN]);
		write_group(&mut track, 0, 0);
		track.give_up(1..2, crate::track::Hole::superseded());
		track.start_resolved(0).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [], "the edge is unknown");

		track.finish_at(track::Position::group(2)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		assert_eq!(starts(&answered), [(0, Some(0))], "{answered:?}");
		assert!(
			answered
				.iter()
				.any(|msg| matches!(msg, lite::SubscribeResponse::Drop(drop) if drop.groups == (1..2))),
			"{answered:?}"
		);
	}

	/// An unjudged OLD drop held, while delivery is unresolved or for the first SUBSCRIBE_START,
	/// names no wider a max age than the narrowest the subscription asked when it was given up:
	/// a widening since never judged it.
	#[kio::test]
	async fn lite07_a_held_unjudged_drop_keeps_the_narrowest_max_age() {
		for (resolved, asked, retuned) in [
			(true, Some(100), 1000),
			(false, Some(100), 1000),
			(true, None, 100),
			(false, None, 100),
		] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.received();
			track.await_edge();
			track.request_start(Some(0)).unwrap();
			let live = |max: Option<u64>| lite::Range {
				start: Some(lite::Anchor::Live {
					min: Some(Duration::ZERO),
					max: max.map(Duration::from_millis),
				}),
				..lite::Range::OPEN
			};
			let (mut run, mut writer, log) = lite07_run_ranges(&track, &[live(asked)]);
			write_group(&mut track, 0, 0);
			track.give_up(1..2, crate::track::Hole::superseded());
			// Resolved, the drop waits for the first START, which the unknown edge holds back;
			// unresolved, it waits for delivery to resolve.
			if resolved {
				track.start_resolved(0).unwrap();
			}
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(starts(&responses(&mut writer, &log).await), [], "no range is answered");

			run.update(lite::SubscribeUpdate {
				wanted_group: None,
				priority: 0,
				max_delay: None,
				ranges: lite::Applied::Edit {
					retired: Vec::new(),
					added: Vec::new(),
					retuned: vec![(0, live(Some(retuned)))],
				},
				order: Order::Descending,
			});
			if !resolved {
				track.start_resolved(0).unwrap();
			}
			track.finish_at(track::Position::group(2)).unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let answered = responses(&mut writer, &log).await;
			let drop = answered.iter().find_map(|msg| match msg {
				lite::SubscribeResponse::Old(old) if old.groups == (1..2) => Some(Some(old.max_age)),
				lite::SubscribeResponse::Drop(drop) if drop.groups == (1..2) => Some(None),
				_ => None,
			});
			assert_eq!(
				drop,
				Some(asked.map(Duration::from_millis)),
				"resolved {resolved}: {answered:?}"
			);
		}
	}

	/// A track that ends before its first group answers every range with its SUBSCRIBE_END at
	/// group 0, so none is left waiting on a start no group will resolve.
	#[kio::test]
	async fn lite07_an_empty_finished_track_leaves_no_range_waiting() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let (mut run, mut writer, log) = lite07_run_ranges(
			&track,
			&[lite::Range {
				start: Some(lite::Anchor::Time(1000)),
				..lite::Range::OPEN
			}],
		);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		track.finish_shared().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		assert!(
			matches!(answered.as_slice(), [lite::SubscribeResponse::End(end)] if end.group == 0),
			"{answered:?}"
		);
		assert_eq!(run.answer.waiting(), 0, "a range still waits");
		assert!(!run.answer.is_unresolved(), "delivery still unresolved");
	}

	/// A lite-07 run loop for a SUBSCRIBE of `ranges` on `track` over `session`, each range at
	/// its own policy, as the publisher starts one.
	fn lite07_policy_run(
		session: SinkSession,
		track: &track::Producer,
		ranges: &[lite::Range],
	) -> (TrackRun, Writer<crate::transport::boxed::SendStream, Version>, Log) {
		let bounds = Bounds::new(ranges, None);
		let subscriber = track.subscribe(bounds.groups());
		let whole = lite::Policy::top(ranges.iter().map(lite::Range::policy));
		let steer = Steer {
			priority: whole.priority,
			order: whole.order,
			ranges: Arc::new((0..).zip(ranges.iter().map(Steering::of)).collect()),
			inflight: Default::default(),
		};
		let steer_tx = kio::Producer::new(steer.clone());
		let transport = crate::driver::Transport::new(session);
		let group = transport.send_group(crate::priority::group(whole.priority, 0));
		let ctx = Subscription {
			session: transport,
			id: 0,
			track_name: "test".into(),
			priority: PriorityQueue::default(),
			publisher: 0,
			group,
			steer: steer_tx.consume(),
			steer_seen: steer,
			version: Version::Lite07,
			stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
			outcomes: Default::default(),
			object_records: false,
			meta: false,
		};
		let log = Log::default();
		let writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log.clone())),
			Version::Lite07,
		);
		(TrackRun::new(ctx, subscriber, bounds, 0, steer_tx), writer, log)
	}

	/// A live join at `priority` and `order` whose groups go stale `max` behind the edge,
	/// reaching back past every group.
	fn live_at(max: Duration, priority: i8, order: Order) -> lite::Range {
		lite::Range {
			start: Some(lite::Anchor::Live {
				min: None,
				max: Some(max),
			}),
			end: None,
			priority,
			order,
		}
	}

	/// A history range from time 0 at `priority` and `order`.
	fn history_at(priority: i8, order: Order) -> lite::Range {
		lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: None,
			priority,
			order,
		}
	}

	/// A group goes out at the highest priority among the ranges still wanting it, at that
	/// priority's order with newest first breaking a tie, and falls to the next once it ages
	/// past the budget of every range at the top.
	#[test]
	fn lite07_a_group_goes_out_at_the_top_range_still_wanting_it() {
		let policy = |priority, order| lite::Policy { priority, order };
		let (short, long) = (Duration::from_secs(1), Duration::from_secs(2));
		let steering = |priority, order, budget| Steering {
			policy: policy(priority, order),
			budget,
		};
		let steer = Steer {
			priority: 9,
			order: Order::Ascending,
			ranges: Arc::new(
				[
					(0, steering(5, Order::Ascending, long)),
					(1, steering(5, Order::Descending, short)),
					(2, steering(1, Order::Ascending, Duration::MAX)),
					(3, steering(1, Order::Ascending, short)),
				]
				.into(),
			),
			inflight: Default::default(),
		};

		let covers = [0, 1, 2];
		assert_eq!(
			steer.serving(&covers, None),
			(policy(5, Order::Descending), Some(short)),
			"newest first breaks a tie"
		);
		assert_eq!(
			steer.serving(&covers, Some(short)),
			(policy(5, Order::Ascending), Some(long)),
			"the order of the range left at the top"
		);
		assert_eq!(
			steer.serving(&covers, Some(long)),
			(policy(1, Order::Ascending), None),
			"history keeps the group at its own priority"
		);
		assert_eq!(
			steer.serving(&[0, 3], None),
			(policy(5, Order::Ascending), None),
			"a range ranked below that ages first lowers nothing"
		);
		assert_eq!(
			steer.serving(&[7], None),
			(policy(9, Order::Ascending), None),
			"a retired range leaves the subscription's"
		);
		let mut retuned = steer.clone();
		Arc::make_mut(&mut retuned.ranges).insert(0, steering(5, Order::Ascending, short));
		assert_eq!(
			retuned.serving(&[0, 2], Some(short)),
			(policy(1, Order::Ascending), None),
			"a retuned max age moves a group already aged past it"
		);
		assert_eq!(steer.serving(&[], None), (policy(9, Order::Ascending), None));
	}

	/// An in-flight group a live join and a history range both want goes out at the live
	/// join's priority, then moves to the history range's send group once it ages past the
	/// join's max age, while a newer group the join still wants stays at its priority.
	#[kio::test]
	async fn lite07_a_group_falls_to_the_history_range_once_it_ages_past_the_live_join() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let log = session.log.clone();
		let ranges = [
			live_at(Duration::from_secs(1), 5, Order::Descending),
			history_at(1, Order::Ascending),
		];
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
		let (live, history) = (crate::priority::group(5, 0), crate::priority::group(1, 0));

		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(log.groups(), [(0, live)]);
		assert_eq!(log.joins(), [(0, 0)], "the live join's group");

		// Group 0 reaches to group 1, a second and a half behind the edge; group 1 reaches the edge.
		write_group(&mut track, 1, 500);
		write_group(&mut track, 2, 2000);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(log.groups(), [(0, live), (1, history)]);
		let mut joins = log.joins();
		joins.sort();
		assert_eq!(joins, [(0, 0), (0, 1), (1, 0), (2, 0)], "only group 0 aged");
		assert_eq!(
			log.orders().into_iter().rfind(|(stream, _)| *stream == 0),
			Some((0, crate::priority::in_group(0, 0, Order::Ascending))),
			"the history range's order"
		);
	}

	/// Behind a group waiting for credit it cannot make room for, a group only an oldest-first
	/// history range wants, ranked below the waiting one, waits in the cache rather than being
	/// given up, however a newest-first range above it ranks the subscription as a whole.
	#[kio::test]
	async fn lite07_history_ranked_below_a_waiting_group_waits_in_the_cache() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume());
		let urgent = lite::Range {
			end: Some(lite::Anchor::Time(0)),
			..history_at(5, Order::Descending)
		};
		let ranges = [urgent, history_at(1, Order::Ascending)];
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		write_group(&mut track, 0, 0);
		// Left open, so its stream keeps serving.
		let mut open = Vec::new();
		let mut write_open = |track: &mut track::Producer, key: u64| {
			let group = track
				.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
				.unwrap();
			open.push(group);
		};
		write_open(&mut track, 1000);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 2);

		*gate.write().ok().unwrap() = false;
		write_open(&mut track, 2000);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert!(run.opening.is_some(), "group 2000 waits for credit");
		write_open(&mut track, 3000);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");

		*gate.write().ok().unwrap() = true;
		for group in open {
			group.finish().unwrap();
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			4,
			"every group went out"
		);
	}

	/// A group, left open so its stream keeps serving, written at `key` and `key` milliseconds.
	fn write_open(track: &mut track::Producer, key: u64) -> group::Producer {
		track
			.create_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
			.unwrap()
	}

	/// A range from group `start`, at `priority` and `order`.
	fn from_group(start: u64, priority: i8, order: Order) -> lite::Range {
		lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(start))),
			end: None,
			priority,
			order,
		}
	}

	/// Under congestion, a backlog group a history range still wants is never handed out to be
	/// given up: a live join that superseded it no longer ranks it, so it ranks by the history
	/// range, below the group waiting for credit, and waits in the cache.
	#[kio::test]
	async fn lite07_a_backlog_group_history_wants_waits_rather_than_being_shed() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume());
		// An urgent range on group 0 alone, whose stream outranks the live edge, a live join at
		// no max age, and a history range from the start.
		let urgent = lite::Range {
			end: Some(lite::Anchor::Absolute(track::Position::group(1))),
			..from_group(0, 9, Order::Descending)
		};
		let live = lite::Range {
			start: Some(lite::Anchor::Live {
				min: None,
				max: Some(Duration::ZERO),
			}),
			end: None,
			priority: 5,
			order: Order::Descending,
		};
		let ranges = [urgent, live, from_group(0, 0, Order::Ascending)];
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 0)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

		// Both land before the run looks: the newest goes first and waits for credit.
		*gate.write().ok().unwrap() = false;
		open.push(write_open(&mut track, 1));
		open.push(write_open(&mut track, 2));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2));
		assert_eq!(drops(&mut writer, &log, version).await, [], "group 1 is not given up");

		*gate.write().ok().unwrap() = true;
		for group in open {
			group.finish().unwrap();
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			3,
			"every group went out"
		);
	}

	/// A subscription whose ranges rank at more than one policy spends free credit on its
	/// best group first, not the next in its order: an urgent live group opens before the
	/// older history the same oldest-first order would take first.
	#[kio::test]
	async fn lite07_mixed_ranges_open_the_best_group_first() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let urgent = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::group(5))),
			end: None,
			priority: 9,
			order: Order::Ascending,
		};
		let ranges = [urgent, from_group(0, 1, Order::Ascending)];
		let open = [write_open(&mut track, 0), write_open(&mut track, 5)];
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let groups: std::collections::HashMap<usize, i64> = log.groups().into_iter().collect();
		let opened: Vec<i64> = (log.joins().into_iter()).map(|(_, group)| groups[&group]).collect();
		let at = |priority: i8| crate::priority::group(priority, 0);
		assert_eq!(opened, [at(9), at(1)], "by rank");
		drop(open);
	}

	/// A group waiting for credit that ages out of its live join into a lower history rank is
	/// ranked anew against the groups waiting in the cache before it may take credit, so one that
	/// now outranks it takes its place without a track event first, credit freeing as it ages or
	/// not, an upstream drop forwarded on that pass or not, and the first contender missing its
	/// head, so the cursor passes it for the next.
	#[kio::test]
	async fn lite07_a_waiting_group_aging_down_lets_a_cached_one_take_its_place() {
		let cases = [
			(false, false, false),
			(true, false, false),
			(true, true, false),
			(true, false, true),
		];
		for (credit, upstream_drop, headless) in cases {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let gate = kio::Producer::new(false);
			let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
			let log = session.log.clone();
			let live = lite::Range {
				start: Some(lite::Anchor::Live {
					min: None,
					max: Some(Duration::from_secs(1)),
				}),
				end: Some(lite::Anchor::Absolute(track::Position::group(6))),
				priority: 9,
				order: Order::Descending,
			};
			let ranges = [live, from_group(0, 1, Order::Ascending)];
			let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
			let waiter = kio::Waiter::noop();

			let mut open = vec![write_open(&mut track, 5)];
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(5));
			// Only the history range wants group 1, below the live group waiting.
			match headless {
				// Its head is gone, so group 2 behind it is the cached contender.
				true => {
					let mut group = track.create_empty(group::Info { start: 1 }).unwrap();
					group.start_at(1).unwrap();
					group
						.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
						.unwrap();
					open.push(group);
					open.push(write_open(&mut track, 2));
				}
				false => open.push(write_open(&mut track, 1)),
			}
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			assert_eq!(
				run.opening.as_ref().map(|serve| serve.key),
				Some(5),
				"group 1 ranks below"
			);

			// Group 6, past the live join's end, supersedes group 5, which ages past the join's
			// max into the history range, where the older group 1 goes first.
			open.push(write_open(&mut track, 6));
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			assert_eq!(
				run.opening.as_ref().map(|serve| serve.key),
				Some(5),
				"group 6 ranks below"
			);
			kio::clock::sim::advance(Duration::from_secs(2)).await;
			*gate.write().ok().unwrap() = credit;
			if upstream_drop {
				track.give_up(3..4, crate::track::Hole::superseded());
			}
			while run.poll_step(&mut writer, &waiter).is_ready() {}
			let first = log.orders().first().map(|(_, order)| *order);
			let contender = if headless { 2 } else { 1 };
			match credit {
				true => assert_eq!(
					first,
					Some(crate::priority::in_group(contender, 0, Order::Ascending)),
					"group {contender} opened first"
				),
				false => assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(1), "group 5 gave way"),
			}
			drop(open);
		}
	}

	/// Under congestion, history ranked below the group waiting for credit never holds back a
	/// group behind it that outranks that one: it takes the waiting one's place, which waits
	/// on, not given up, since its range still wants it.
	#[kio::test]
	async fn lite07_history_below_a_waiting_group_holds_back_no_group_that_outranks_it() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume());
		// Oldest first from group 30 at a high priority, and from the start at a low one: the
		// cursor hands groups out oldest first.
		let ranges = [from_group(30, 9, Order::Ascending), from_group(0, 1, Order::Ascending)];
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 35)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

		*gate.write().ok().unwrap() = false;
		open.push(write_open(&mut track, 40));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(40),
			"group 40 waits for credit"
		);

		// Group 10 is next oldest first, below group 40; group 30 outranks group 40.
		open.push(write_open(&mut track, 10));
		open.push(write_open(&mut track, 30));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(30),
			"group 30 goes next"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");

		*gate.write().ok().unwrap() = true;
		for group in open {
			group.finish().unwrap();
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			4,
			"every group went out"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
	}

	/// With no stream of its own serving, as when another subscription holds the session's
	/// credit, a group waiting for credit still gives way to one that outranks it.
	#[kio::test]
	async fn lite07_a_waiting_group_gives_way_with_no_stream_of_its_own_serving() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let ranges = [from_group(30, 9, Order::Ascending), from_group(0, 1, Order::Ascending)];
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 10)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(10));
		open.push(write_open(&mut track, 30));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(30),
			"group 30 goes next"
		);

		*gate.write().ok().unwrap() = true;
		for group in open {
			group.finish().unwrap();
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			2,
			"every group went out"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
	}

	/// A group that gave way waits in the cache like any group never handed out: once the cache
	/// evicts it, it takes no credit, so what waits for credit stays bounded by the cache.
	#[kio::test]
	async fn lite07_a_group_that_gave_way_then_evicted_takes_no_credit() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
		let waiter = kio::Waiter::noop();

		let first = write_open(&mut track, 1);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let second = write_open(&mut track, 2);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2), "group 1 gave way");

		first
			.finish()
			.unwrap()
			.handle()
			.abort(Error::Stream(StreamError::Evicted))
			.unwrap();
		*gate.write().ok().unwrap() = true;
		second.finish().unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			1,
			"only group 2 went out"
		);
		let _ = drops(&mut writer, &log, version).await;
	}

	/// A group that gave way and whose received copy then fails while a re-offer is held for it
	/// is not given up: it goes out from the re-offer, as a group never handed out would.
	#[kio::test]
	async fn lite07_a_group_that_gave_way_goes_out_from_its_reoffer() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume());
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
		let waiter = kio::Waiter::noop();
		let at = |millis| Timestamp::from_millis(millis).unwrap();

		let Ok(track::Received::Group(mut first)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
			panic!("the first copy opens");
		};
		first.write_frame(Frame::new(at(1), b"x".as_slice())).unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let second = write_open(&mut track, 2);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(2), "group 1 gave way");

		let Ok(track::Received::Held(hold)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
			panic!("the re-offer waits on the copy still arriving");
		};
		first.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [], "group 1 is not given up");

		let Ok(track::Received::Group(mut again)) = track.create_group_at(group::Info { start: 1 }, 0, 0..0) else {
			panic!("the re-offer takes the group");
		};
		drop(hold);
		again.write_frame(Frame::new(at(1), b"x".as_slice())).unwrap();
		again.finish().unwrap();
		*gate.write().ok().unwrap() = true;
		second.finish().unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			2,
			"both groups went out"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
	}

	/// Once a group gave way, each slot credit returns goes to the best group unread, whether it
	/// gave way or never went out: a priority-5 group arriving late during the stall goes
	/// before the newer priority-1 group a priority-9 one displaced. A relay's copy, since a
	/// track's own publisher finds a group it skipped below its newest one not found.
	#[kio::test]
	async fn lite07_a_slot_goes_to_the_best_unread_group_once_one_gave_way() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let only = |key: u64, priority: i8| lite::Range {
			end: Some(lite::Anchor::Absolute(track::Position::group(key + 1))),
			..from_group(key, priority, Order::Descending)
		};
		// Newest first, the subscription's order would take group 2 before group 1.
		let ranges = [only(1, 5), only(2, 1), only(3, 9)];
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &ranges);
		let waiter = kio::Waiter::noop();

		let mut open = Vec::new();
		for key in [2, 3] {
			open.push(write_open(&mut track, key));
			while run.poll_step(&mut writer, &waiter).is_ready() {}
		}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(3), "group 2 gave way");
		open.push(write_open(&mut track, 1));
		while run.poll_step(&mut writer, &waiter).is_ready() {}

		*gate.write().ok().unwrap() = true;
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		// Each stream joins its priority's send group as it opens.
		let groups: std::collections::HashMap<usize, i64> = log.groups().into_iter().collect();
		let opened: Vec<i64> = (log.joins().into_iter()).map(|(_, group)| groups[&group]).collect();
		let at = |priority: i8| crate::priority::group(priority, 0);
		assert_eq!(opened, [at(9), at(5), at(1)], "by rank");
		drop(open);
	}

	/// Once a group gave way, the place refills by rank: the group a retune raised takes the
	/// credit a stream returns, ahead of one it used to rank below.
	#[kio::test]
	async fn lite07_a_retune_ranks_groups_that_gave_way_before_the_slot_refills() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let lone = lite::Range {
			end: Some(lite::Anchor::Absolute(track::Position::group(2))),
			..from_group(1, 1, Order::Descending)
		};
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[lone, from_group(2, 1, Order::Descending)]);
		let waiter = kio::Waiter::noop();

		let mut open = Vec::new();
		for key in [1, 2, 3] {
			open.push(write_open(&mut track, key));
			while run.poll_step(&mut writer, &waiter).is_ready() {}
		}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(3),
			"groups 1 and 2 gave way"
		);

		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 9,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(
					0,
					lone.with_policy(lite::Policy {
						priority: 9,
						order: Order::Descending,
					}),
				)],
			},
			order: Order::Descending,
		});
		*gate.write().ok().unwrap() = true;
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let streams: Vec<i64> = (log.orders().into_iter())
			.filter(|(stream, _)| *stream == 1)
			.map(|(_, order)| order)
			.collect();
		assert_eq!(
			streams.first(),
			Some(&crate::priority::in_group(1, 0, Order::Descending)),
			"group 1 goes after group 3"
		);
		drop(open);
	}

	/// A group that gave way and then ages past its budget is named, as one never handed out
	/// would be.
	#[kio::test]
	async fn lite07_a_group_that_gave_way_aging_out_is_named() {
		let version = Version::Lite07;
		let gate = kio::Producer::new(false);
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 0)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		kio::clock::sim::advance(Duration::from_millis(500)).await;
		open.push(write_open(&mut track, 500));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(500),
			"group 0 gave way"
		);

		// Group 500 landing above lets the clock convict group 0. An update that admits nothing
		// wakes the track side to look.
		kio::clock::sim::advance(Duration::from_secs(3)).await;
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: Vec::new(),
			},
			order: Order::Descending,
		});
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)], "group 0 aged out");
		drop(open);
	}

	/// A group that gave way, refused while the group that took its place waits for credit, wakes
	/// the run when it ages out, so its OLD drop goes out without anything else happening first.
	#[kio::test]
	async fn lite07_a_refused_group_aging_out_wakes_the_run() {
		let version = Version::Lite07;
		let gate = kio::Producer::new(false);
		let pool = crate::cache::Pool::unbounded();
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info {
				pool: pool.clone(),
				..Default::default()
			}),
			"test",
			crate::track::Info::timed(),
		);
		// Driven, so a wall-clock deadline is collected.
		pool.poll(kio::clock::now(), &kio::Waiter::noop());
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::gated_open_uni(gate.consume()), subscriber);
		let woken = Arc::new(Woken::default());
		let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));

		let mut open = vec![write_open(&mut track, 0)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		kio::clock::sim::advance(Duration::from_millis(500)).await;
		open.push(write_open(&mut track, 500));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(500),
			"group 0 gave way"
		);

		woken.0.store(false, Ordering::Relaxed);
		kio::clock::sim::advance(Duration::from_secs(3)).await;
		pool.poll(kio::clock::now(), &kio::Waiter::noop());
		assert!(woken.0.load(Ordering::Relaxed), "group 0 aging out wakes the run");
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)], "group 0 aged out");
		drop(open);
	}

	/// Under congestion, a newest-first history group that gives way to a newer one waits for
	/// credit rather than being given up: no budget expired it, so no OLD drop may claim one did.
	#[kio::test]
	async fn lite07_a_newest_first_group_giving_way_waits_rather_than_being_given_up() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume());
		let (mut run, mut writer, log) = lite07_policy_run(session, &track, &[from_group(0, 0, Order::Descending)]);
		let waiter = kio::Waiter::noop();

		let mut open = vec![write_open(&mut track, 5)];
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1);

		// Group 3 ranks below the stream holding the credit, and group 4 outranks it.
		*gate.write().ok().unwrap() = false;
		open.push(write_open(&mut track, 3));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(3));
		open.push(write_open(&mut track, 4));
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.opening.as_ref().map(|serve| serve.key),
			Some(4),
			"group 4 goes next"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "group 3 is not given up");

		*gate.write().ok().unwrap() = true;
		for group in open {
			group.finish().unwrap();
		}
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			3,
			"every group went out"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [], "nothing is given up");
	}

	/// A retune raising an oldest-first range moves its open streams before the group waiting
	/// for credit ranks against them, so the waiting one, newer, never preempts an older one the
	/// same range sends first.
	#[kio::test]
	async fn lite07_a_retune_moves_open_streams_before_the_waiting_group_ranks() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let range = history_at(2, Order::Ascending);
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
		let waiter = kio::Waiter::noop();
		// Left open, so its stream keeps serving.
		let mut open = Vec::new();
		for key in [0, 1000] {
			if key == 1000 {
				*gate.write().ok().unwrap() = false;
			}
			let group = track
				.append_group(Frame::new(Timestamp::from_millis(key).unwrap(), b"x".as_slice()))
				.unwrap();
			open.push(group);
			while run.poll_step(&mut writer, &waiter).is_ready() {}
		}
		assert!(run.opening.is_some(), "group 1000 waits for credit");

		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 7,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(
					0,
					range.with_policy(lite::Policy {
						priority: 7,
						order: Order::Ascending,
					}),
				)],
			},
			order: Order::Ascending,
		});
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(log.resets(), Vec::<u32>::new(), "group 0 still goes first");
		assert!(run.opening.is_some(), "group 1000 still waits");
	}

	/// The last group, waiting for credit, still opens when a retune re-ranks it as the track
	/// ends and credit frees: the cursor finding nothing left lets the open run.
	#[kio::test]
	async fn lite07_a_reranked_last_group_opens_once_the_track_ends() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let gate = kio::Producer::new(false);
		let session = SinkSession::gated_open_uni(gate.consume()).with_groups();
		let log = session.log.clone();
		let range = history_at(2, Order::Descending);
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
		let waiter = kio::Waiter::noop();
		let open = write_open(&mut track, 0);
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), Some(0));

		let retuned = range.with_policy(lite::Policy {
			priority: 7,
			order: Order::Descending,
		});
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 7,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(0, retuned)],
			},
			order: Order::Descending,
		});
		track.finish_at(track::Position::group(1)).unwrap();
		*gate.write().ok().unwrap() = true;
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert_eq!(run.opening.as_ref().map(|serve| serve.key), None, "group 0 opened");
		assert_eq!(log.orders().len(), 1, "its stream opened");
		drop(open);
	}

	/// An update retuning a range's priority moves the in-flight groups it ranks.
	#[kio::test]
	async fn lite07_a_retuned_range_moves_its_in_flight_groups() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let log = session.log.clone();
		let range = history_at(2, Order::Descending);
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(log.joins(), [(0, 0)]);

		let retuned = range.with_policy(lite::Policy {
			priority: 7,
			order: Order::Descending,
		});
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 7,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(0, retuned)],
			},
			order: Order::Descending,
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			log.groups(),
			[(0, crate::priority::group(2, 0)), (1, crate::priority::group(7, 0))]
		);
		assert_eq!(log.joins(), [(0, 0), (0, 1)]);
	}

	/// A range an update adds over a group already in flight moves it, and so does one that
	/// re-adds a retired range's span under a new Range ID: a group goes out at the ranges
	/// wanting it now, not those that covered it when it opened.
	#[kio::test]
	async fn lite07_an_edit_moves_the_in_flight_groups_it_covers() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let log = session.log.clone();
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[history_at(2, Order::Descending)]);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(log.joins(), [(0, 0)]);

		let mut edit = |retired: Vec<u64>, added: Vec<(u64, lite::Range)>| {
			run.update(lite::SubscribeUpdate {
				wanted_group: None,
				priority: 1,
				max_delay: None,
				ranges: lite::Applied::Edit {
					retired,
					added,
					retuned: Vec::new(),
				},
				order: Order::Descending,
			});
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		};
		edit(Vec::new(), vec![(1, history_at(7, Order::Descending))]);
		assert_eq!(log.joins(), [(0, 0), (0, 1)], "an added range moves it");
		// Retire both and re-add the lower one's span: the group falls back to it, rather than
		// to the subscription's as a whole.
		edit(vec![0, 1], vec![(2, history_at(4, Order::Descending))]);
		assert_eq!(
			log.groups(),
			[
				(0, crate::priority::group(2, 0)),
				(1, crate::priority::group(7, 0)),
				(2, crate::priority::group(4, 0))
			]
		);
		assert_eq!(log.joins(), [(0, 0), (0, 1), (0, 2)], "a re-added span moves it");
	}

	/// A retune changes only a resolved time range's policy: the range keeps the group it
	/// resolved to rather than looking its time up again.
	#[kio::test]
	async fn lite07_a_retune_keeps_a_time_range_where_it_resolved() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let session = SinkSession::new(Log::default()).with_groups().with_unacked_fin();
		let range = lite::Range {
			start: Some(lite::Anchor::Time(4500)),
			..history_at(2, Order::Descending)
		};
		let (mut run, mut writer, _) = lite07_policy_run(session, &track, &[range]);
		write_group(&mut track, 4000, 4000);
		write_group(&mut track, 5000, 5000);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		let retuned = range.with_policy(lite::Policy {
			priority: 7,
			order: Order::Ascending,
		});
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 7,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(0, retuned)],
			},
			order: Order::Ascending,
		});
		let kept = run.requested.ranges[&0];
		assert_eq!(kept.start, crate::track::Start::Time(4000), "where it resolved");
		assert_eq!((kept.priority, kept.order), (7, Order::Ascending));
	}

	/// A copy fed over a wire before lite-07, whose answers say nothing of the live edge, learns
	/// it from its first live group: until one lands, a range from the oldest group is not
	/// answered Empty. Its answer says where the feed starts, and a group's header can land
	/// after that and before the group's first frame, which alone shows the edge: that frame
	/// wakes the run to answer.
	#[kio::test]
	async fn lite07_a_copy_from_an_older_wire_learns_its_edge_from_its_first_group() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.edge_from_groups();
		track.request_start(None).unwrap();
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(None, 0, None, None)]);
		let waiter = kio::Waiter::noop();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert!(responses(&mut writer, &log).await.is_empty());

		track.start_resolved(5).unwrap();
		let mut group = track.create_empty(group::Info { start: 5 }).unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		assert!(
			responses(&mut writer, &log).await.is_empty(),
			"a frameless header shows no edge"
		);

		group
			.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &waiter).is_ready() {}
		let answered = responses(&mut writer, &log).await;
		assert!(
			matches!(
				answered.as_slice(),
				[lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(5),
					largest: lite::Edge::Largest(_),
				})]
			),
			"{answered:?}"
		);
	}

	/// A relay's copy that finished holding only groups past a range's time answers that range
	/// only once its upstream placed the time, never empty for want of the history it doesn't
	/// hold: the subscriber reads an empty answer as no group at or before the time.
	#[kio::test]
	async fn lite07_a_finished_copy_answers_a_time_only_once_placed() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.request_start(Some(0)).unwrap();
		let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(Some(1000), 0, None, None)]);
		write_group(&mut track, 5000, 5000);
		write_group(&mut track, 6000, 6000);
		track.finish_shared().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), []);

		track.time_starts([(1000, Some(1000))]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [(0, Some(1000))]);
	}

	/// A relay's copy that placed one range from its upstream's answer, which also asked for
	/// the oldest group held: that range starts where the copy's feed does, so it is answered
	/// only once the copy knows, never at the floor delivery started from.
	#[kio::test]
	async fn lite07_a_range_reaching_back_waits_for_the_copys_start() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.request_start(Some(0)).unwrap();
		track.time_starts([(5000, Some(5000))]);
		write_group(&mut track, 5000, 5000);
		write_group(&mut track, 6000, 6000);
		let (mut run, mut writer, log) = lite07_run_ranges(
			&track,
			&[
				lite::Range::span(None, 0, Some(5500), None),
				lite::Range::span(Some(5000), 0, Some(6000), None),
			],
		);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [(1, Some(5000))]);

		track.start_resolved(5000).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			starts(&responses(&mut writer, &log).await),
			[(1, Some(5000)), (0, Some(5000))]
		);
	}

	/// An update before any SUBSCRIBE_START retires the range the SUBSCRIBE carried and adds
	/// two on a relay's copy, whose upstream placed one of them: that one is answered at once,
	/// where it was placed, without waiting on the other.
	#[kio::test]
	async fn lite07_a_range_added_before_the_start_is_answered_once_placed() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.request_start(Some(0)).unwrap();
		track.time_starts([(5000, Some(5000))]);
		write_group(&mut track, 5000, 5000);
		write_group(&mut track, 6000, 6000);
		let (mut run, mut writer, log) = lite07_run_ranges(
			&track,
			&[lite::Range {
				start: Some(lite::Anchor::Time(3000)),
				end: Some(lite::Anchor::Time(4000)),
				..lite::Range::OPEN
			}],
		);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), []);

		let added = [
			lite::Range {
				start: Some(lite::Anchor::Time(1000)),
				end: Some(lite::Anchor::Time(2000)),
				..lite::Range::OPEN
			},
			lite::Range {
				start: Some(lite::Anchor::Time(5000)),
				end: Some(lite::Anchor::Time(6000)),
				..lite::Range::OPEN
			},
		];
		run.update(lite07_add(&run, &[], 1, &added));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [(2, Some(5000))]);
	}

	/// On a relay's copy whose upstream placed one range and still places an older one, the
	/// placed range is answered and served at once. The older one is answered once placed,
	/// where it starts, below the range answered first.
	#[kio::test]
	async fn lite07_a_placed_range_goes_out_before_an_older_unplaced_one() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		track.anchored();
		track.request_start(Some(0)).unwrap();
		track.time_starts([(5000, Some(5000))]);
		write_group(&mut track, 5000, 5000);
		write_group(&mut track, 6000, 6000);
		let (mut run, mut writer, log) = lite07_run_ranges(
			&track,
			&[
				lite::Range::span(Some(1000), 0, Some(2000), None),
				lite::Range::span(Some(5000), 0, Some(6000), None),
			],
		);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(starts(&responses(&mut writer, &log).await), [(1, Some(5000))]);

		track.time_starts([(1000, Some(1000)), (5000, Some(5000))]);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			starts(&responses(&mut writer, &log).await),
			[(1, Some(5000)), (0, Some(1000))]
		);
	}

	/// A gap the publisher never declared might have existed, so the end names it with a
	/// DROP rather than a SKIP: here the reader passed it, so it is stale.
	#[kio::test]
	async fn lite07_end_drops_an_undeclared_gap() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));

		write_group(&mut track, 0, 0);
		assert!(futures::poll!(run.as_mut()).is_pending());
		write_group(&mut track, 2, 2);
		let _track = track.finish().unwrap();
		assert!(futures::poll!(run.as_mut()).is_pending(), "the stream stays open");

		// SUBSCRIBE_START for range 0 starting at group 0 (encoded 1), with a Largest (2) of
		// group 0 frame 0 ended, an OLD (5) for groups [1, 2) judged under the reader's max age
		// of zero, which the end gives up on at once, and SUBSCRIBE_END at 3.
		assert_eq!(
			*log.writes.lock().unwrap(),
			[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 1, 2, 0, 1, 1, 3]
		);
	}

	/// A key the publisher declared it will never produce goes out as SUBSCRIBE_SKIP, with no
	/// stream, even below a group whose stream opens.
	#[kio::test]
	async fn lite07_sends_a_declared_skip() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let session = Log::default();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		track.skip_groups(1..3);
		write_group(&mut track, 3, 3);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, Version::Lite07), [0, 3]);
		assert_eq!(holes(&mut writer, &log).await, [("skip", 1..3)]);
	}

	/// Appending skips the starts between groups, but a whole group's GROUP_END names those in
	/// its span first, so the SKIP names only the pause from its end to the next start, and
	/// contiguous groups send none, even when each finishes as the next is appended.
	#[kio::test]
	async fn lite07_skips_only_past_a_whole_groups_end() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let session = Log::default();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		let open = |start: u64| {
			let mut group = track.append_empty(Timestamp::from_millis(start).unwrap()).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), b"x".as_slice()))
				.unwrap();
			group
		};
		// Each group finishes as the next is appended, before the publisher runs again.
		let group = open(0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		group.finish_at(4).unwrap();
		let group = open(4);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		group.finish_at(6).unwrap();
		let group = open(10);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		group.finish_at(12).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(group_headers(&session, Version::Lite07), [0, 4, 10]);
		assert_eq!(holes(&mut writer, &log).await, [("skip", 6..10)]);
	}

	/// A drop of a group held whole names its span, which no other group starts inside, so the
	/// subscriber accounts for those starts too.
	#[kio::test]
	async fn lite07_a_whole_groups_drop_names_its_span() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		track.received();
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let mut group = track.create_empty(group::Info { start: 3 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(3).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish_at(6).unwrap();
		forward(&mut run, 3..4, &Hole::Drop, &mut writer);
		assert_eq!(holes(&mut writer, &log).await, [("drop", 3..6)]);
		// A skip names only the starts it covers.
		forward(&mut run, 1..3, &Hole::Skip, &mut writer);
		assert_eq!(holes(&mut writer, &log).await, [("drop", 3..6), ("skip", 1..3)]);
	}

	/// A whole group's span holds no other start, so the end of the track names none of them,
	/// while the gap past its end that nothing declared is dropped as any other.
	#[kio::test]
	async fn lite07_a_whole_groups_span_is_not_dropped_at_the_end() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));

		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		group.finish_at(4).unwrap();
		assert!(futures::poll!(run.as_mut()).is_pending());
		write_group(&mut track, 6, 6);
		let _track = track.finish().unwrap();
		assert!(futures::poll!(run.as_mut()).is_pending(), "the stream stays open");

		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut holes = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
			buf = &buf[size..];
			match msg {
				lite::SubscribeResponse::Drop(drop) => holes.push(("drop", drop.groups)),
				lite::SubscribeResponse::Old(old) => holes.push(("old", old.groups)),
				_ => {}
			}
		}
		// Superseded, judged under the subscription's live-join max age.
		assert_eq!(holes, vec![("old", 4..6)]);
	}

	/// A reset that may have cut a GROUP_END after the header arrived names the starts it told
	/// again, as a skip.
	#[kio::test]
	async fn lite07_a_cut_group_end_is_named_again() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		let mut group = track.append_empty(Timestamp::from_millis(0).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		group.finish_at(3).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// The GROUP_END told 1 and 2, so nothing else names them.
		assert_eq!(holes(&mut writer, &log).await, []);

		// Group 0's stream reset after its GROUP_END, unacknowledged.
		run.ctx.outcomes.cut.lock().unwrap().push(1..3);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(holes(&mut writer, &log).await, [("skip", 1..3)]);
	}

	#[kio::test]
	async fn lite07_a_queued_old_keeps_its_max_age() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let short = Duration::from_millis(100);
		let long = Duration::from_secs(1);
		let range = |max| live_at(max, 0, Order::Descending);
		let (mut run, mut writer, log) = lite07_policy_run(SinkSession::new(Log::default()), &track, &[range(short)]);
		write_group(&mut track, 0, 0);
		settle_run(&mut run, &mut writer).await;
		assert!(run.answer.from().is_some());

		let group = track.create_empty(group::Info { start: 3 }).unwrap();
		run.open(group.consume(), 0);
		let mut failed = run.opening.take().unwrap();
		failed.settle_failed(&StreamError::Old.into());
		run.ctx.outcomes.cut.lock().unwrap().push(1..3);
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		run.update(lite::SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			order: Order::Descending,
			max_delay: None,
			ranges: lite::Applied::Edit {
				retired: Vec::new(),
				added: Vec::new(),
				retuned: vec![(0, range(long))],
			},
		});
		settle_run(&mut run, &mut writer).await;
		let named = responses(&mut writer, &log)
			.await
			.into_iter()
			.find_map(|response| match response {
				lite::SubscribeResponse::Old(old) if old.groups == (3..4) => Some(old.max_age),
				_ => None,
			});
		assert_eq!(named, Some(short));
	}

	/// A whole group whose stream fails before its GROUP_END names its span in its drop, which
	/// tells the rest of the span too, so the end of the track names none of it again.
	#[kio::test]
	async fn lite07_a_failed_whole_groups_span_is_not_dropped_again_at_the_end() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// Group 0's stream failed while its span reached 4.
		run.ctx
			.outcomes
			.dropped
			.lock()
			.unwrap()
			.push((0..4, GroupDrop::Verdict(Hole::Drop)));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		write_group(&mut track, 6, 6);
		let _track = track.finish().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(holes(&mut writer, &log).await, [("drop", 0..4), ("old", 4..6)]);
	}

	/// A relay forwards no SKIP over a DROP it already forwarded for the same groups: every
	/// drop is final on the wire, though the track itself records the skip.
	#[kio::test]
	async fn no_skip_goes_out_over_a_forwarded_drop() {
		for version in [Version::Lite07, Version::Lite06] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.received();
			let subscriber = track.subscribe(None);
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert!(run.answer.resolved().is_some(), "{version}: started");
			track.give_up(1..3, Hole::Drop);
			write_group(&mut track, 3, 3);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			track.skip_groups(0..4);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

			let writes = log.writes.lock().unwrap().clone();
			let mut buf = writes.as_slice();
			let mut holes = Vec::new();
			while !buf.is_empty() {
				let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
				buf = &buf[size..];
				match msg {
					lite::SubscribeResponse::Skip(skip) => holes.push(("skip", skip.groups)),
					lite::SubscribeResponse::Drop(drop) => holes.push(("drop", drop.groups)),
					lite::SubscribeResponse::Old(old) => holes.push(("old", old.groups)),
					_ => {}
				}
			}
			assert_eq!(holes, [("drop", 1..3)], "{version}");
		}
	}

	/// A huge declared skip goes out at a cost independent of its length, as one SUBSCRIBE_SKIP,
	/// and the end settles over it.
	#[kio::test]
	async fn lite07_skips_a_huge_run_at_once() {
		const FAR: u64 = 1 << 61;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let session = Log::default();
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		track.skip_groups(1..FAR);
		track.skip_groups(FAR + 1..FAR + 5);
		write_group(&mut track, FAR, 1);
		let _track = track.finish().unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let (mut skips, mut drops) = (Vec::new(), 0);
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, Version::Lite07).unwrap();
			buf = &buf[size..];
			match msg {
				lite::SubscribeResponse::Skip(skip) => skips.push((skip.groups.start, skip.groups.end)),
				lite::SubscribeResponse::Drop(_) | lite::SubscribeResponse::Old(_) => drops += 1,
				_ => {}
			}
		}
		assert_eq!((skips, drops), (vec![(1, FAR), (FAR + 1, FAR + 5)], 0));
		assert_eq!(group_headers(&session, Version::Lite07), [0, FAR]);
	}

	/// A relay that holds only the first group of a backlog answers with the largest its
	/// source reported, so a live joiner downstream starts at the newest group rather than
	/// the oldest one the budget serves.
	#[kio::test]
	async fn lite07_start_reports_the_sources_largest() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		// The source answered with group 4 as its largest; only group 0 has landed.
		track.report_largest(track::Position::group(4), false);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

		let writes = log.writes.lock().unwrap().clone();
		let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, Version::Lite07).unwrap();
		let lite::SubscribeResponse::Start(start) = msg else {
			panic!("expected SUBSCRIBE_START, got {msg:?}");
		};
		assert_eq!(
			(start.start, start.largest),
			(
				Some(0),
				lite::Edge::Largest(lite::Largest {
					position: track::Position::group(4),
					ended: false,
				})
			)
		);
	}

	/// SUBSCRIBE_START says whether its largest group ended: one closed or finished here, or one
	/// the source said ended. Open and skipped groups both report Largest Ended = 0.
	#[kio::test]
	async fn lite07_start_says_whether_the_largest_ended() {
		for (case, ended) in [
			("open", false),
			("closed", true),
			("reported", true),
			("skipped", false),
		] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			write_group(&mut track, 0, 0);
			let position = track::Position::group(4);
			let mut group = track.create_empty(group::Info { start: position.group }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
				.unwrap();
			match case {
				"closed" => drop(group.finish().unwrap()),
				"reported" => track.report_largest(position, true),
				"skipped" => group.skip(),
				_ => {}
			}
			let (mut run, mut writer, log) = lite07_run_ranges(&track, &[lite::Range::span(Some(0), 0, None, None)]);
			while run.answer.resolved().is_none() {
				assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
			}
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();

			let writes = log.writes.lock().unwrap().clone();
			let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, Version::Lite07).unwrap();
			let lite::SubscribeResponse::Start(start) = msg else {
				panic!("expected SUBSCRIBE_START, got {msg:?}");
			};
			assert_eq!(start.start, Some(0), "{case}");
			assert_eq!(
				start.largest,
				lite::Edge::Largest(lite::Largest { position, ended }),
				"{case}"
			);
		}
	}

	/// The SUBSCRIBE_DROP and SUBSCRIBE_OLD ranges a run loop's subscribe stream carried, once
	/// flushed, each as its first and last group.
	async fn drops(
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		log: &Log,
		version: Version,
	) -> Vec<(u64, u64)> {
		// The serve flushes what the run loop buffered before its FIN.
		kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
		let writes = log.writes.lock().unwrap().clone();
		let mut buf = writes.as_slice();
		let mut drops = Vec::new();
		while !buf.is_empty() {
			let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
			buf = &buf[size..];
			if let lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups })
			| lite::SubscribeResponse::Old(lite::SubscribeOld { groups, .. }) = msg
			{
				drops.push((groups.start, groups.end - 1));
			}
		}
		drops
	}

	/// The lite-07 SUBSCRIBE_SKIP, SUBSCRIBE_DROP, and SUBSCRIBE_OLD messages a run loop's
	/// subscribe stream carried, in order, once flushed.
	async fn holes(
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		log: &Log,
	) -> Vec<(&'static str, Range<u64>)> {
		responses(writer, log)
			.await
			.into_iter()
			.filter_map(|msg| match msg {
				lite::SubscribeResponse::Skip(skip) => Some(("skip", skip.groups)),
				lite::SubscribeResponse::Drop(drop) => Some(("drop", drop.groups)),
				lite::SubscribeResponse::Old(old) => Some(("old", old.groups)),
				_ => None,
			})
			.collect()
	}

	/// A stale (OLD) drop is final on every version: a final drop of the same group does not go
	/// out over it, and a group handed out after it, as when a front switches to a route that
	/// delivers what the old route reported stale, is not served.
	#[kio::test]
	async fn a_stale_drop_is_final() {
		for version in [Version::Lite06, Version::Lite07] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(None);
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert!(run.answer.resolved().is_some(), "{version}: started");
			let stale = Hole::stale(Duration::from_secs(1));
			forward(&mut run, 1..3, &stale, &mut writer);
			forward(&mut run, 1..2, &Hole::Drop, &mut writer);
			write_group(&mut track, 2, 2);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

			assert_eq!(drops(&mut writer, &log, version).await, [(1, 2)], "{version}");
			assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1, "{version}");
		}
	}

	/// An update reopens no drop: a stale group already named in SUBSCRIBE_DROP stays dropped
	/// whether the update widens the max age past it or keeps the budget, and so does a group
	/// whose stream expired. Nothing is sent again for either.
	#[kio::test]
	async fn an_update_reopens_no_drop() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for widen in [true, false] {
				let mut track = track::Producer::new(
					Arc::new(broadcast::Info::default()),
					"test",
					crate::track::Info::timed(),
				);
				let budget = Duration::from_millis(1500);
				let subscriber = track.subscribe(track::Subscription::default().with_max(budget));
				let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
				write_group(&mut track, 0, 0);
				while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
				// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge.
				for (key, millis) in [(1, 1000), (2, 2000), (3, 3000), (4, 6000)] {
					write_group(&mut track, key, millis);
				}
				while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
				// Group 3's stream expired, as a blocked transport would leave it.
				run.ctx
					.outcomes
					.dropped
					.lock()
					.unwrap()
					.push((3..4, GroupDrop::Verdict(Hole::Drop)));
				while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
				let case = format!("{version:?}, widen={widen}");
				assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 3, "{case}");
				assert_eq!(drops(&mut writer, &log, version).await, [(1, 2), (3, 3)], "{case}");

				run.update(lite::SubscribeUpdate {
					wanted_group: None,
					priority: 0,
					max_delay: Some(if widen { Duration::from_secs(10) } else { budget }),
					ranges: kept_range(version, lite::Range::span(None, 0, None, None)),
					order: Order::Descending,
				});
				while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
				assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 3, "{case}: no stream");
				assert_eq!(
					drops(&mut writer, &log, version).await,
					[(1, 2), (3, 3)],
					"{case}: no drop again"
				);
			}
		}
	}

	/// A group whose stream wrote its FIN, and on lite-07 its GROUP_END, but goes stale before
	/// the acknowledgement resets with OLD, so its bytes stop holding the send window. Before
	/// lite-07 a stale drop names it; lite-07's reset delivers the header instead, so a
	/// subscriber that read the stream whole first is never told otherwise, unless the
	/// transport resets plainly, which may lose the header, so a drop names the group again.
	/// It is never served again: the reset is final even when a later update widens the budget.
	#[kio::test]
	async fn a_stale_unacknowledged_fin_is_never_served_again() {
		for (version, plain) in [
			(Version::Lite06, false),
			(Version::Lite07, false),
			(Version::Lite07, true),
		] {
			let budget = Duration::from_millis(1500);
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(track::Subscription::default().with_max(budget));
			let session = Log::default();
			let sink = SinkSession::new(session.clone()).with_unacked_fin();
			let sink = if plain { sink.with_plain_reset() } else { sink };
			let (mut run, mut writer, log) = lite_run(version, sink, subscriber);
			let update = |max_delay| lite::SubscribeUpdate {
				wanted_group: None,
				priority: 0,
				max_delay: Some(max_delay),
				ranges: kept_range(version, lite::Range::span(None, 0, None, None)),
				order: Order::Descending,
			};

			// Group 0 goes out whole: every frame and the FIN, which the peer has yet to
			// acknowledge.
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(run.ctx.outcomes.opened.load(Ordering::Relaxed), 1, "{version}");

			// A group 1s in, and one at 6s leaves group 0 past the budget while its FIN is still
			// unacknowledged.
			write_group(&mut track, 1000, 1000);
			write_group(&mut track, 6000, 6000);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let reliable = version.has_reliable_reset() && !plain;
			let dropped: &[(u64, u64)] = match reliable {
				true => &[],
				false => &[(0, 0)],
			};
			assert_eq!(drops(&mut writer, &log, version).await, dropped, "{version}");
			assert_eq!(
				group_resets(&session, version),
				[(0, reliable, StreamError::Old)],
				"{version}"
			);

			let opened = run.ctx.outcomes.opened.load(Ordering::Relaxed);
			run.update(update(Duration::from_secs(10)));
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(
				run.ctx.outcomes.opened.load(Ordering::Relaxed),
				opened,
				"{version}: group 0 is not served again"
			);
			assert_eq!(drops(&mut writer, &log, version).await, dropped, "{version}");
		}
	}

	/// Lite-05 and later name every key below the end that the subscription never
	/// got once the track ends: one skipped between groups, and one past the last.
	#[kio::test]
	async fn the_end_drops_the_keys_never_served() {
		for version in [Version::Lite05, Version::Lite06] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(None);
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			{
				let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
				track.finish_at(track::Position::group(4)).unwrap();
				write_group(&mut track, 0, 0);
				assert!(futures::poll!(run.as_mut()).is_pending());
				write_group(&mut track, 2, 2);
				// The last producer going ends the track with group 3 never produced.
				drop(track);
				run.await.unwrap();
			}
			assert_eq!(drops(&mut writer, &log, version).await, [(1, 1), (3, 3)], "{version:?}");
		}
	}

	/// A lite-07 cutoff bounds what the subscription is owed as an end does: the keys below it
	/// never served, past the newest group included, are dropped once it is reached.
	#[kio::test]
	async fn a_cutoff_drops_the_keys_never_served() {
		let version = Version::Lite07;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		write_group(&mut track, 2, 2);
		track.abort_at(track::Position::group(4), Error::App(7)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		// Delivery starts at the newest group, so those below it are named too.
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 1), (3, 3)]);
	}

	/// An upstream DROP is forwarded while the track is still live, and the end sweep
	/// does not name it again.
	#[kio::test]
	async fn an_explicit_drop_is_forwarded_early_once() {
		for version in [Version::Lite05, Version::Lite06] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(None);
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			write_group(&mut track, 0, 0);
			while run.answer.resolved().is_none() {
				assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
			}

			track.drop_groups(1..2);
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
			assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)], "{version:?}");

			track.finish_at(track::Position::group(2)).unwrap();
			drop(track);
			let Poll::Ready(result) = run.poll(&mut writer, &kio::Waiter::noop()) else {
				panic!("run did not finish");
			};
			result.unwrap();
			assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)], "{version:?}");
		}
	}

	/// A group the publisher cuts is dropped once, while the track is live, and the end
	/// sweep does not name it again.
	#[kio::test]
	async fn a_cut_is_dropped_early_once() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some());

		let group = track.create_empty(group::Info { start: 1 }).unwrap();
		group.handle().abort(Error::App(1)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

		write_group(&mut track, 2, 2);
		track.finish_at(track::Position::group(3)).unwrap();
		drop(track);
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
	}

	/// A group stream the subscriber stopped is named in SUBSCRIBE_DROP: a stream stopped before
	/// its header was read leaves the subscriber no other way to learn which group it carried.
	#[kio::test]
	async fn a_stopped_group_stream_is_dropped() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(None);
			let evicted = version.encode_stream_code(&crate::StreamError::Evicted);
			let session = SinkSession::new(Log::default()).with_stopped_unis(evicted);
			let (mut run, mut writer, log) = lite_run(version, session, subscriber);
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
			let writes = log.writes.lock().unwrap().clone();
			let mut buf = writes.as_slice();
			let mut dropped = Vec::new();
			while !buf.is_empty() {
				let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
				buf = &buf[size..];
				if let lite::SubscribeResponse::Drop(drop) = msg {
					dropped.push((drop.groups.start, drop.groups.end));
				}
			}
			assert_eq!(dropped, [(0, 1)], "{version:?}");
		}
	}

	/// Lite-07 names a stopped group stream in SUBSCRIBE_DROP only when the stop evicted it
	/// before the peer acknowledged its GROUP header: otherwise the subscriber read which group
	/// the stream carried, and stopped it knowing, as a duplicate or wanting none of it.
	#[kio::test]
	async fn lite07_names_only_an_eviction_before_the_header_is_acknowledged() {
		let version = Version::Lite07;
		for (stop, acked, named) in [
			(crate::StreamError::Evicted, false, true),
			(crate::StreamError::Evicted, true, false),
			// What a subscriber stops a duplicate with.
			(crate::StreamError::from(&Error::Duplicate), false, false),
			(crate::StreamError::Cancel, false, false),
		] {
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let session = SinkSession::new(Log::default());
			let streams = session.log.clone();
			if !acked {
				streams.ack(0);
			}
			let (mut run, mut writer, log) = lite07_run(session, track.subscribe(None));
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
				.unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(group_headers(&streams, version), [0], "the header went out");

			streams.stop_sends(version.encode_stream_code(&stop));
			// The next frame wakes the stream to the stop.
			group
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"y".as_slice()))
				.unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let dropped: &[(u64, u64)] = match named {
				true => &[(0, 0)],
				false => &[],
			};
			assert_eq!(
				drops(&mut writer, &log, version).await,
				dropped,
				"{stop:?} acked: {acked}"
			);
			assert_eq!(
				group_resets(&streams, version).len(),
				1,
				"{stop:?}: the stop is answered"
			);
		}
	}

	/// A lite-07 group stream that fails after its header, whatever this side gives it up for,
	/// resets still delivering that header, which accounts for the group: no drop names it. One
	/// that fails before the transport took the header resets plainly, and a drop names it, as
	/// does one whose transport resets plainly, since its peer may discard the unread header.
	#[kio::test]
	async fn lite07_a_reset_after_the_header_delivers_it_and_names_nothing() {
		let version = Version::Lite07;
		for (written, plain) in [(true, false), (false, false), (true, true)] {
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			// A stream whose writes park keeps its header buffered.
			let gate = kio::Producer::new(written);
			let session = SinkSession::gated_uni(gate.consume());
			let session = if plain { session.with_plain_reset() } else { session };
			let streams = session.log.clone();
			let (mut run, mut writer, log) = lite07_run(session, track.subscribe(None));
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"x".as_slice()))
				.unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

			group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			match (written, plain) {
				(true, false) => {
					assert_eq!(group_resets(&streams, version), [(0, true, StreamError::Evicted)]);
					assert_eq!(drops(&mut writer, &log, version).await, []);
				}
				// A plain reset may lose the header the peer has not read, so a drop names it.
				(true, true) => {
					assert_eq!(group_resets(&streams, version), [(0, false, StreamError::Evicted)]);
					assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);
				}
				(false, _) => {
					assert!(group_resets(&streams, version).is_empty(), "no header went out");
					assert_eq!(streams.resets(), [StreamError::Evicted.to_code()]);
					assert_eq!(drops(&mut writer, &log, version).await, [(0, 0)]);
				}
			}
		}
	}

	/// A wide upstream DROP is held and forwarded as a range, never one entry per key,
	/// and a wider one later forwards only what is new.
	#[kio::test]
	async fn a_wide_drop_is_forwarded_as_a_range() {
		const WIDE: u64 = 1 << 40;
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		track.drop_groups(2..WIDE);
		assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		assert_eq!(drops(&mut writer, &log, version).await, [(2, WIDE - 1)]);

		track.drop_groups(1..WIDE + 2);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			drops(&mut writer, &log, version).await,
			[(2, WIDE - 1), (1, 1), (WIDE, WIDE + 1)]
		);
	}

	/// A lite-05/06 subscription joined at a 100 ms budget over a long history of gaps, as a lite-06
	/// track keyed by timestamp carries one per group: groups every 20 ms from 0 to 980, with the
	/// keys between them dropped, served plain or through a relay's front.
	struct GappedJoin {
		run: TrackRun,
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		log: Log,
		/// Where delivery started.
		start: u64,
		/// How many drops the join named.
		named: usize,
		_track: (Option<track::Producer>, Option<track::Routed>),
	}

	impl GappedJoin {
		/// Join, checking it names only the gaps from the group below its start up, and that an
		/// update keeping its start names none of the rest: they lie past a group its budget
		/// skipped, which the subscriber is not owed.
		async fn new(version: Version, routed: bool) -> Self {
			Self::fed(version, routed, None).await
		}

		/// [`Self::new`], a relay's front reading a received copy whose own feed starts at `feed`
		/// when given, holding the history below it from an earlier feed.
		async fn fed(version: Version, routed: bool, feed: Option<u64>) -> Self {
			let mut plain = None;
			let mut front = None;
			let track = match routed {
				false => plain.insert(track::Producer::new(
					Arc::new(broadcast::Info::default()),
					"test",
					crate::track::Info::timed(),
				)),
				true => {
					&mut front
						.insert(track::Routed::new("test", crate::track::Info::timed()))
						.copy
				}
			};
			if feed.is_some() {
				track.received();
			}
			for key in (0..1000).step_by(20) {
				write_group(track, key, key);
				track.drop_groups(key + 1..key + 20);
			}
			if let Some(feed) = feed {
				track.start_resolved(feed).unwrap();
			}
			let subscription = track::Subscription::default().with_max(Duration::from_millis(100));
			let subscriber = match &front {
				None => plain.as_ref().unwrap().subscribe(subscription),
				Some(front) => front
					.logical
					.consume()
					.subscribe(subscription)
					.now_or_never()
					.expect("an accepted logical track answers at once")
					.unwrap(),
			};
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			let start = run.answer.resolved().expect("resolved");
			let joined = drops(&mut writer, &log, version).await;
			let below: Vec<_> = (joined.iter().copied()).filter(|(first, _)| *first < start).collect();
			assert_eq!(
				below,
				[(start - 19, start - 1)],
				"{version:?} routed {routed}: start {start}"
			);

			let mut this = Self {
				run,
				writer,
				log,
				start,
				named: joined.len(),
				_track: (plain, front),
			};
			this.update(None, 100);
			assert_eq!(
				this.drops().await,
				[],
				"{version:?} routed {routed}: an update keeping the start"
			);
			this
		}

		/// Restate the subscription from `start` within `max` milliseconds, then serve until idle,
		/// returning how many steps that took.
		fn update(&mut self, start: Option<u64>, max: u64) -> usize {
			self.update_to(start, None, max)
		}

		/// [`Self::update`], up to the last group `end` when given.
		fn update_to(&mut self, start: Option<u64>, end: Option<u64>, max: u64) -> usize {
			self.restate(start, end, max);
			let mut steps = 0;
			while self.run.poll_step(&mut self.writer, &kio::Waiter::noop()).is_ready() {
				steps += 1;
			}
			steps
		}

		/// Restate the subscription as [`Self::update_to`] does, without serving.
		fn restate(&mut self, start: Option<u64>, end: Option<u64>, max: u64) {
			self.run.replace(lite::SubscribeUpdate {
				wanted_group: None,
				order: crate::track::Order::Descending,
				priority: 1,
				max_delay: Some(Duration::from_millis(max)),
				ranges: vec![lite::Range::span(start, 0, end, None)],
			});
		}

		/// Every drop named since the join, as its first and last group.
		async fn drops(&mut self) -> Vec<(u64, u64)> {
			let version = self.run.ctx.version;
			drops(&mut self.writer, &self.log, version).await.split_off(self.named)
		}
	}

	/// A join over a long history of gaps names none of it past the group below its start. One
	/// lowering its start asks for them, so they are named then, on a relay's front too, whose
	/// copies reported them once already.
	#[kio::test]
	async fn a_join_names_no_gap_past_a_skipped_group() {
		for (version, routed) in [Version::Lite05, Version::Lite06]
			.into_iter()
			.flat_map(|v| [(v, false), (v, true)])
		{
			let mut join = GappedJoin::new(version, routed).await;
			let steps = join.update(Some(1), 100);
			let lowered = join.drops().await;
			// Each goes out in a step of its own, once the last one flushed.
			assert!(
				steps >= lowered.len(),
				"{version:?} routed {routed}: {steps} steps for {} drops",
				lowered.len()
			);
			for key in (0..join.start - 20).step_by(20) {
				assert!(
					lowered.contains(&(key + 1, key + 19)),
					"{version:?} routed {routed}: gap {key} after a lowered start"
				);
			}
		}
	}

	/// A drop learned after the start resolved, reaching up to it, is named as the join names
	/// that run: the start's group has nothing before it there. One further below is not, nor a
	/// stale one, which a wider budget may still serve.
	#[kio::test]
	async fn a_drop_reaching_the_start_after_it_resolved_is_named() {
		for stale in [false, true] {
			a_drop_reaching_the_start(stale).await;
		}
	}

	async fn a_drop_reaching_the_start(stale: bool) {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in (0..1000).step_by(20) {
			write_group(&mut track, key, key);
			if key != 860 && key != 820 {
				track.drop_groups(key + 1..key + 20);
			}
		}
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_millis(100)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.answer.resolved(), Some(880));
		// Restated with no start, as a player asks.
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 1,
			max_delay: Some(Duration::from_millis(100)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let named = drops(&mut writer, &log, version).await.len();
		track.drop_groups(821..840);
		match stale {
			true => {
				track.give_up(861..880, Hole::stale(Duration::from_millis(100)));
			}
			false => track.drop_groups(861..880),
		}
		track.drop_groups(1001..1020);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let late = drops(&mut writer, &log, version).await.split_off(named);
		let expected: &[(u64, u64)] = match stale {
			true => &[(1001, 1019)],
			false => &[(861, 879), (1001, 1019)],
		};
		assert_eq!(late, expected, "stale {stale}");
	}

	/// A start lowered by an update that also ends the subscription owes only the drops up to
	/// that end, not every one held below where delivery started.
	#[kio::test]
	async fn a_lowered_start_names_only_the_drops_within_its_end() {
		for (version, routed) in [Version::Lite05, Version::Lite06]
			.into_iter()
			.flat_map(|v| [(v, false), (v, true)])
		{
			let mut join = GappedJoin::new(version, routed).await;
			join.update_to(Some(1), Some(100), 100);
			let lowered = join.drops().await;
			assert!(
				lowered.iter().all(|(first, _)| *first <= 100),
				"{version:?} routed {routed}: {lowered:?}"
			);
			assert!(lowered.contains(&(21, 39)), "{version:?} routed {routed}: {lowered:?}");
		}
	}

	/// A group a wider budget re-offers lowers the start, owing the gaps above it. An update ending
	/// the subscription at that group cuts them out, and one restoring the end owes them again,
	/// though it moves no start: what is owed follows the ranges, as nothing stores it.
	#[kio::test]
	async fn a_restored_end_owes_what_a_narrower_one_cut_out() {
		let mut join = GappedJoin::new(Version::Lite06, false).await;
		let start = join.start;
		join.restate(None, None, 200);
		while join.run.owed().is_empty() {
			assert!(
				join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready(),
				"a re-offered group"
			);
		}
		let served = join.run.owed().start;
		assert_eq!(join.run.owed(), served..start);
		join.restate(None, Some(served), 200);
		assert_eq!(join.run.owed(), served..served + 1);
		join.restate(None, None, 200);
		assert_eq!(join.run.owed(), served..start);
	}

	/// A start raised past what the walk of a lowered start's debts went over, then lowered back
	/// while delivery's start stays put, owes again what the raise left untold below it: the walk
	/// starts over rather than resuming past it.
	#[kio::test]
	async fn a_start_raised_and_lowered_again_owes_what_the_raise_left_untold() {
		for routed in [false, true] {
			let mut join = GappedJoin::new(Version::Lite06, routed).await;
			let start = join.start;
			join.update(Some(1), 100);
			join.update(Some(start / 2), 100);
			join.update(Some(1), 100);
			let record = join.run.track.record();
			for key in (1..start).filter(|key| key % 20 != 0) {
				assert!(record.told(key), "routed {routed}: start {start}: key {key}");
			}
		}
	}

	/// Random updates lowering, raising, narrowing, and restoring a lite-06 subscription's start and
	/// end, served a random number of steps between them, name exactly what a brute-force model
	/// owes: every drop goes out within the ranges asked for when it does, and once served, every
	/// key the ranges ask for between where delivery starts and where it first started is told.
	#[kio::test]
	async fn what_a_lowered_start_owes_matches_a_model() {
		use rand::{RngExt, SeedableRng};
		// Within the ranges asked for. A group served before they moved off it goes out as a drop
		// once its stream is cut, which is no verdict on history.
		let within = |low: u64, high: u64, start: Option<u64>, end: Option<u64>| {
			(low == high && low.is_multiple_of(20)) || (start.unwrap_or(0) <= low && end.is_none_or(|end| high <= end))
		};
		for routed in [false, true] {
			let mut rng = rand::rngs::StdRng::seed_from_u64(0x6f776564);
			for round in 0..40 {
				let mut join = GappedJoin::new(Version::Lite06, routed).await;
				let first = join.start;
				let mut seen = join.drops().await.len();
				let (mut start, mut end): (Option<u64>, Option<u64>) = (None, None);
				let mut trace = Vec::new();
				for _ in 0..8 {
					let floor = start.unwrap_or(0);
					match rng.random_range(0..4) {
						0 => start = Some(rng.random_range(0..floor.max(1))),
						1 => start = Some(rng.random_range(floor..first)),
						2 => end = Some(rng.random_range(start.unwrap_or(0)..first)),
						_ => end = None,
					}
					if end.is_some_and(|end| end < start.unwrap_or(0)) {
						end = start;
					}
					trace.push((start, end));
					join.restate(start, end, 100);
					let steps = rng.random_range(0..40);
					for _ in 0..steps {
						// Each step its own poll, as the session's would be.
						kio::clock::sim::yield_now().await;
						let ready = join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready();
						let named = join.drops().await;
						for &(low, high) in &named[seen..] {
							assert!(
								within(low, high, start, end),
								"routed {routed} round {round}: ({low}, {high}) outside {trace:?}"
							);
						}
						seen = named.len();
						if !ready {
							break;
						}
					}
				}
				while join.run.poll_step(&mut join.writer, &kio::Waiter::noop()).is_ready() {
					kio::clock::sim::yield_now().await;
				}
				let named = join.drops().await;
				for &(low, high) in &named[seen..] {
					assert!(
						within(low, high, start, end),
						"routed {routed} round {round}: ({low}, {high}) outside {trace:?}"
					);
				}
				let from = join.run.answer.resolved().expect("started");
				let owed = from.max(start.unwrap_or(0))..first.min(end.map_or(u64::MAX, |end| end + 1));
				let record = join.run.track.record();
				for key in owed.filter(|key| key % 20 != 0) {
					assert!(
						record.told(key),
						"routed {routed} round {round}: key {key} untold after {trace:?}"
					);
				}
			}
		}
	}

	/// A stale verdict a relay's copy received below where delivery starts, which settles the
	/// reader, is named once a group a wider budget re-offers lowers the start past it: the
	/// reader's scan takes it in again, as nothing else would while the track stays live.
	#[kio::test]
	async fn a_lowered_start_names_a_stale_verdict_it_passes() {
		let mut join = GappedJoin::fed(Version::Lite06, false, Some(0)).await;
		let start = join.start;
		let key = start - 70;
		let track = join._track.0.as_mut().expect("a plain track");
		track.give_up(key..key + 1, Hole::stale(Duration::from_millis(200)));
		join.update(None, 100);
		assert_eq!(join.drops().await, [], "withheld below where delivery starts");
		join.update(None, 200);
		let widened = join.drops().await;
		assert!(widened.contains(&(key, key)), "start {start}: {widened:?}");
	}

	/// A start lowered by an update that also raises the end judges the drops it owes within the
	/// new end: a stale verdict judged within the old one no longer settles the reader, so it
	/// stays untold rather than settling a key the new end leaves fetchable.
	#[kio::test]
	async fn a_lowered_start_judges_its_drops_within_the_raised_end() {
		let mut join = GappedJoin::fed(Version::Lite06, false, Some(0)).await;
		let start = join.start;
		let (old, new) = (start + 40, start + 80);
		join.update_to(None, Some(old), 100);
		assert_eq!(join.drops().await, [], "an update capping the subscription");
		let key = start - 70;
		let track = join._track.0.as_mut().expect("a plain track");
		track.give_up(
			key..key + 1,
			Hole::stale(Duration::from_millis(200)).capped(Some(old + 1)),
		);
		join.update_to(Some(1), Some(new), 100);
		let lowered = join.drops().await;
		assert!(lowered.contains(&(21, 39)), "start {start}: {lowered:?}");
		assert!(!lowered.contains(&(key, key)), "start {start}: {lowered:?}");
	}

	/// A wider budget places its join on the groups a copy holds, judged against the reader's
	/// cap rather than the newest group, and nowhere of its own on a copy whose upstream answers
	/// joins: the groups owed there may not have arrived yet.
	#[test]
	fn a_fresh_start_judges_within_the_cap_and_defers_to_an_answering_upstream() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in (0..1000).step_by(20) {
			write_group(&mut track, key, key);
		}
		let reader = track.subscribe(track::Subscription::default());
		let budget = Duration::from_millis(200);
		assert_eq!(reader.fresh_start(0, budget, None), 780);
		assert_eq!(reader.fresh_start(0, budget, Some(500)), 280);
		track.answers_joins();
		assert_eq!(reader.fresh_start(0, budget, None), 0);
	}

	/// A wider budget serves the cached groups it newly covers below the start, and names the gaps
	/// between them and the history below them as one stale drop, not a drop per gap and group: a
	/// lite-06 track keyed by timestamp holds thousands a minute. On lite-05 the start pins the
	/// floor, so it serves none. A start lowered after that names nothing left untold.
	#[kio::test]
	async fn a_widened_budget_names_the_history_once() {
		for (version, routed) in [Version::Lite05, Version::Lite06]
			.into_iter()
			.flat_map(|v| [(v, false), (v, true)])
		{
			let mut join = GappedJoin::new(version, routed).await;
			let start = join.start;
			let steps = join.update(None, 200);
			let mut widened = join.drops().await;
			widened.sort();
			let covered: Vec<_> = match version.resolves_start() {
				true => std::iter::once((0, start - 101))
					.chain((start - 100..start - 20).step_by(20).map(|key| (key + 1, key + 19)))
					.collect(),
				false => Vec::new(),
			};
			assert_eq!(widened, covered, "{version:?} routed {routed}: a widened budget");
			// Each group re-offered costs its serve and the gap below it, never a step per run of
			// the history.
			assert!(
				steps <= 3 * covered.len() + 2,
				"{version:?} routed {routed}: {steps} steps to widen"
			);

			join.update(Some(1), 200);
			let lowered = join.drops().await;
			for key in (0..start - 20).step_by(20) {
				assert!(
					(lowered.iter()).any(|(first, last)| *first <= key + 1 && key + 19 <= *last),
					"{version:?} routed {routed}: gap {key} after a lowered start"
				);
			}
		}
	}

	/// A relay's copy whose own feed starts above history it holds from an earlier feed vouches
	/// for none of that history, so a wider budget names what the copy vouches for once and none
	/// of the rest: the scan holds it below where delivery starts.
	#[kio::test]
	async fn a_widened_budget_names_no_history_below_a_copys_feed() {
		let mut join = GappedJoin::fed(Version::Lite06, true, Some(500)).await;
		let start = join.start;
		join.update(None, 200);
		let mut widened = join.drops().await;
		widened.sort();
		let covered: Vec<_> = std::iter::once((500, start - 101))
			.chain((start - 100..start - 20).step_by(20).map(|key| (key + 1, key + 19)))
			.collect();
		assert_eq!(widened, covered);
	}

	/// After a route switch, a relay's new copy whose upstream started its feed below where delivery
	/// starts, and has yet to deliver the groups between, names none of them stale on a wider
	/// budget: upstream may still deliver them.
	#[kio::test]
	async fn a_widened_budget_names_no_history_a_new_route_still_owes() {
		let mut join = GappedJoin::new(Version::Lite06, true).await;
		let start = join.start;
		let feed = start - 100;
		let mut copy = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		copy.received();
		copy.start_resolved(feed).unwrap();
		write_group(&mut copy, start + 100, start + 100);
		join._track.1.as_ref().expect("a front").switch(&copy);
		join.update(None, 200);
		let widened = join.drops().await;
		assert!(
			widened.iter().all(|&(first, last)| last < feed || first >= start),
			"feed {feed}, start {start}: {widened:?}"
		);
	}

	/// Two budget changes read before any of the history the first named goes out are judged as
	/// the last: the groups the wider one serves are not named stale by the narrower one first.
	#[kio::test]
	async fn back_to_back_widenings_name_the_history_of_the_last() {
		let mut join = GappedJoin::new(Version::Lite06, false).await;
		let start = join.start;
		join.restate(None, None, 150);
		join.update(None, 200);
		let mut widened = join.drops().await;
		widened.sort();
		let covered: Vec<_> = std::iter::once((0, start - 101))
			.chain((start - 100..start - 20).step_by(20).map(|key| (key + 1, key + 19)))
			.collect();
		assert_eq!(widened, covered);
	}

	/// History a widening named that has yet to go out is judged again by an update keeping the
	/// budget: one starting above it or ending below it names none of it outside the request.
	#[kio::test]
	async fn an_update_keeping_the_budget_judges_queued_history_again() {
		for routed in [false, true] {
			for (first, last) in [(None, Some(60)), (Some(60), None)] {
				let mut join = GappedJoin::new(Version::Lite06, routed).await;
				let start = join.start;
				let (first, last) = (first.map(|back| start - back), last.map(|back| start - back));
				join.restate(None, None, 200);
				join.update_to(first, last, 200);
				let named = join.drops().await;
				assert!(
					named
						.iter()
						.all(|&(low, high)| first.is_none_or(|first| low >= first)
							&& last.is_none_or(|last| high <= last)),
					"routed {routed}, {first:?}..={last:?}: {named:?}"
				);
			}
		}
	}

	/// A budget changed while the start waits on the source places delivery afresh, so the scan
	/// judges the history again once the start resolves: it names only the gaps from where delivery
	/// starts, as a join under that budget would, not a drop per gap and group below.
	#[kio::test]
	async fn a_budget_changed_before_the_start_names_no_history() {
		for version in [Version::Lite05, Version::Lite06] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.request_start(Some(0)).unwrap();
			for key in (0..1000).step_by(20) {
				write_group(&mut track, key, key);
				track.drop_groups(key + 1..key + 20);
			}
			let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_millis(100)));
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(
				run.answer.resolved(),
				None,
				"{version:?}: the start waits on the source"
			);
			run.replace(lite::SubscribeUpdate {
				wanted_group: None,
				order: crate::track::Order::Descending,
				priority: 1,
				max_delay: Some(Duration::from_millis(200)),
				ranges: vec![lite::Range::span(None, 0, None, None)],
			});
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			track.start_at(0).unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			// Lite-06 serves the groups the wider budget re-offers below the start, which starts
			// delivery at the lowest and owes the gaps above it; lite-05's start pins the floor.
			let start = run.answer.resolved().expect("resolved");
			let mut named = drops(&mut writer, &log, version).await;
			named.sort();
			let below = (!version.resolves_start()).then_some((start - 19, start - 1));
			let owed: Vec<_> = (below.into_iter())
				.chain((start..1000).step_by(20).map(|key| (key + 1, key + 19)))
				.collect();
			assert_eq!(named, owed, "{version:?}: start {start}");
		}
	}

	/// An upstream drop below the floor is forwarded once an update lowers the floor to it,
	/// not only at the end.
	#[kio::test]
	async fn a_lowered_start_forwards_a_drop_held_below_it() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscription = track::Subscription::default()
			.with_start(5)
			.with_max(Duration::from_secs(60));
		let subscriber = track.subscribe(subscription);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 5, 5);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(run.answer.resolved(), Some(5));

		track.drop_groups(2..3);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, []);

		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(60)),
			ranges: vec![lite::Range::span(Some(0), 0, None, None)],
		});
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(2, 2)]);
	}

	/// A group the publisher cuts and then re-creates is served, not dropped.
	#[kio::test]
	async fn a_recreated_cut_is_not_dropped() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		// Recorded as a drop on the track, as a relay does for an upstream SUBSCRIBE_DROP,
		// before this run looks.
		track.drop_groups(1..2);
		write_group(&mut track, 1, 1);
		track.finish_at(track::Position::group(2)).unwrap();
		drop(track);
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		assert_eq!(drops(&mut writer, &log, version).await, []);
	}

	/// A cut this run already dropped stays dropped: the subscriber accounted for it, so a
	/// group the publisher re-creates under it afterwards is not served.
	#[kio::test]
	async fn a_cut_dropped_then_recreated_is_not_served() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some());

		let group = track.create_empty(group::Info { start: 1 }).unwrap();
		group.handle().abort(Error::App(1)).unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

		write_group(&mut track, 1, 1);
		write_group(&mut track, 2, 2);
		track.finish_at(track::Position::group(3)).unwrap();
		drop(track);
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			2,
			"groups 0 and 2 only"
		);
	}

	/// A late group the cursor skips as stale is dropped at once, even when it is the only
	/// unread group and nothing else wakes the run.
	#[kio::test]
	async fn a_late_stale_group_is_dropped_early() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		// A received copy, whose groups may land out of order.
		track.received();
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		write_group(&mut track, 2, 2);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some());
		assert_eq!(drops(&mut writer, &log, version).await, []);

		// Its successor arrived a full budget ago, so group 1 is stale on the wall clock.
		kio::clock::sim::advance(Duration::from_secs(2)).await;
		write_group(&mut track, 1, 1);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			2,
			"group 1 is not served"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
	}

	/// A placed live join is served from where it was placed, not from where its lag would
	/// place it, and its groups go stale under its max age as a live join's do: a late group
	/// a history start would serve is dropped.
	#[kio::test]
	async fn lite07_a_joined_start_is_served_from_its_position_and_expires() {
		let version = Version::Lite07;
		let max = Some(Duration::from_secs(1));
		// Placed at group 1000; a join with no lag would start at the latest, 3000. A time start
		// there is history instead, whose groups never go stale.
		let joined = lite::Anchor::Joined {
			at: track::Position::group(1000),
			max,
		};
		for (start, served) in [
			(joined, vec![1000, 3000]),
			(lite::Anchor::Time(1000), vec![1000, 2000, 3000]),
		] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			// A received copy, whose groups may land out of order.
			track.received();
			for key in [0, 1000, 3000] {
				write_group(&mut track, key, key);
			}
			let bounds = Bounds::new(
				&[lite::Range {
					start: Some(start),
					end: None,
					..lite::Range::OPEN
				}],
				None,
			);
			let subscriber = track.subscribe(bounds.groups());
			let session = Log::default();
			let (run, mut writer, log) = lite07_run(SinkSession::new(session.clone()), subscriber);
			let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(run.answer.resolved(), Some(1000), "{start:?}");
			assert_eq!(drops(&mut writer, &log, version).await, [], "{start:?}");

			// Group 2000's successor arrived a full max age ago, so it lands stale for a live join.
			kio::clock::sim::advance(Duration::from_secs(2)).await;
			write_group(&mut track, 2000, 2000);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			assert_eq!(group_headers(&session, version), served, "{start:?}");
		}
	}

	/// A group skipped for a missing head after SUBSCRIBE_START is dropped at once, not
	/// left for the end sweep.
	#[kio::test]
	async fn a_missing_head_is_dropped_early() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(run.answer.resolved().is_some());

		let mut headless = track.create_empty(group::Info { start: 1 }).unwrap();
		headless.start_at(1).unwrap();
		headless
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"x".as_slice()))
			.unwrap();
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);

		// Given up and re-created whole after its DROP, it stays dropped.
		headless.handle().abort(Error::App(1)).unwrap();
		write_group(&mut track, 1, 1);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			1,
			"only group 0 is served"
		);
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1)]);
	}

	/// A group missing its head on a track whose handler serves history is fetched from
	/// that handler and served whole, as the source would: a cache only makes things
	/// faster. Refused, its stream, already open, resets after its header, which names it.
	#[kio::test]
	async fn a_missing_head_is_fetched() {
		for refuse in [false, true] {
			let version = Version::Lite07;
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let dynamic = track.requests();
			let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)));
			let session = SinkSession::new(Log::default());
			let streams = session.log.clone();
			let (mut run, mut writer, log) = lite_run(version, session, subscriber);
			write_group(&mut track, 0, 0);
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

			let mut headless = track.create_empty(group::Info { start: 1 }).unwrap();
			headless.start_at(1).unwrap();
			headless
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"tail".as_slice()))
				.unwrap();
			headless.finish().unwrap();
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

			let fill = dynamic.requested_fill_group().now_or_never().expect("a fill").unwrap();
			assert_eq!((fill.key(), fill.frame_start()), (1, 0), "asks for the head");
			match refuse {
				false => {
					let mut whole = fill.accept(crate::track::Info::timed()).unwrap().unwrap();
					for payload in [b"head", b"tail"] {
						whole
							.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), payload.as_slice()))
							.unwrap();
					}
					whole.finish().unwrap();
				}
				true => drop(fill),
			}
			drop(dynamic);
			for _ in 0..8 {
				while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
				kio::clock::sim::advance(Duration::from_millis(1)).await;
			}

			let stream = group_stream(&streams, version, 1);
			match refuse {
				false => {
					let (frame_start, frames) = stream.expect("group 1 is served");
					assert_eq!(frame_start, 0, "served from its first frame");
					let head = frames.windows(4).position(|w| w == b"head").expect("the head");
					let tail = frames.windows(4).position(|w| w == b"tail").expect("the tail");
					assert!(head < tail);
					assert_eq!(drops(&mut writer, &log, version).await, []);
				}
				true => {
					assert_eq!(drops(&mut writer, &log, version).await, []);
					let resets = group_resets(&streams, version);
					assert_eq!(
						resets.iter().map(|(key, held, _)| (*key, *held)).collect::<Vec<_>>(),
						[(1, true)]
					);
				}
			}
		}
	}

	/// A relay whose route copy holds only the later frames of a group fetches the rest from
	/// that route and serves the group whole, as the publisher would.
	#[kio::test]
	async fn a_relay_fetches_a_missing_head_from_its_route() {
		use crate::model::ProduceTest;
		let version = Version::Lite07;
		let relay = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let route = relay.forward("room", crate::origin::RouteInfo::new()).unwrap();
		let pending = relay.consume().request("room", None);
		let upstream = broadcast::Info::new().produce();
		let mut dynamic = upstream.requests();
		let request = loop {
			if let Poll::Ready(Some(request)) = route.poll_requested(&kio::Waiter::noop()) {
				break request;
			}
			kio::clock::sim::advance(Duration::from_millis(1)).await;
		};
		request.serve(&upstream);
		let resolved = pending.await.unwrap();

		let track = resolved.track("test").unwrap();
		let subscribing = kio::clock::sim::spawn(async move {
			track
				.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)))
				.await
		});
		let copy = dynamic
			.requested_track()
			.await
			.unwrap()
			.accept(crate::track::Info::timed());
		let fetches = copy.requests();
		let mut headless = copy.create_empty(group::Info { start: 0 }).unwrap();
		headless.start_at(1).unwrap();
		headless
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"tail".as_slice()))
			.unwrap();
		headless.finish().unwrap();
		let subscriber = subscribing.await.unwrap().unwrap();

		let session = SinkSession::new(Log::default());
		let streams = session.log.clone();
		let (mut run, mut writer, log) = lite_run(version, session, subscriber);
		let serving = kio::clock::sim::spawn(async move {
			let fill = fetches.requested_fill_group().await.unwrap();
			assert_eq!((fill.key(), fill.frame_start()), (0, 0), "asks for the head");
			let mut whole = fill.accept(crate::track::Info::timed()).unwrap().unwrap();
			for payload in [b"head", b"tail"] {
				whole
					.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), payload.as_slice()))
					.unwrap();
			}
			whole.finish().unwrap();
			fetches
		});
		for _ in 0..16 {
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			kio::clock::sim::advance(Duration::from_millis(1)).await;
		}
		let _fetches = kio::clock::timeout(Duration::from_secs(1), serving)
			.await
			.expect("the relay asks its route for the head")
			.unwrap();
		for _ in 0..16 {
			while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
			kio::clock::sim::advance(Duration::from_millis(1)).await;
		}

		let (frame_start, frames) = group_stream(&streams, version, 0).expect("group 0 is served");
		assert_eq!(frame_start, 0, "served from its first frame");
		let head = frames.windows(4).position(|w| w == b"head").expect("the head");
		let tail = frames.windows(4).position(|w| w == b"tail").expect("the tail");
		assert!(head < tail);
		assert_eq!(drops(&mut writer, &log, version).await, []);
	}

	/// A lite-07 range ending at a Position stops its group there with the stream left open: an
	/// update moving the end sends the rest on the same stream, one moving it lower stops a
	/// stream already past it, and a group finishing at or before the end ends as usual.
	#[kio::test]
	async fn lite07_a_position_end_parks_the_group_until_an_update_moves_it() {
		let at = |frame: Option<u64>| lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: frame.map(|frame| lite::Anchor::Absolute(track::Position::new(0, frame))),
			..lite::Range::OPEN
		};
		// The group stream's bytes, whether it FINed, and whether it was reset.
		let stream = |log: &Log| {
			let (mut bytes, mut fin, mut reset) = (Vec::new(), false, false);
			for (_, sent) in log.trail() {
				match sent {
					Sent::Write(write) => bytes.extend(write),
					Sent::Finish => fin = true,
					Sent::Reset(_) | Sent::ResetAt { .. } => reset = true,
				}
			}
			(bytes, fin, reset)
		};
		let sent = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);

		for initially in [Some(2), None] {
			let track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
				.unwrap();
			let bounds = Bounds::new(&[at(initially)], None);
			let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
			let streams = Log::default();
			let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
			let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
			let drive = |run: &mut TrackRun, writer: &mut Writer<_, _>| {
				while run.poll_step(writer, &kio::Waiter::noop()).is_ready() {}
			};
			drive(&mut run, &mut writer);
			if initially.is_none() {
				assert!(sent(&stream(&streams).0, b"aaaa"));
				// Stopped before frame 2 while the stream is already open.
				run.update(lite07_add(&run, &[], 1, &[at(Some(2))]));
			}
			group
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(2).unwrap(), b"cccc".as_slice()))
				.unwrap();
			drive(&mut run, &mut writer);
			let (bytes, fin, reset) = stream(&streams);
			assert!(sent(&bytes, b"aaaa") && sent(&bytes, b"bbbb"), "{initially:?}");
			assert!(!sent(&bytes, b"cccc"), "{initially:?}: nothing past the end");
			assert!(
				fin && !reset,
				"{initially:?}: clean FIN at Position end without parking"
			);
			assert_eq!(group_headers(&streams, Version::Lite07), [0], "one stream");
		}

		// A group finishing at the end closes cleanly with GROUP_END as usual.
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
			.unwrap();
		let bounds = Bounds::new(&[at(Some(2))], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(stream(&streams).1, "clean FIN as soon as frame 2's boundary is reached");

		// A completed Position-end slice is already closed cleanly, so a later group never
		// expires it with OLD.
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed().with_max_age(Duration::ZERO),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(0).unwrap(), b"aaaa".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), b"bbbb".as_slice()))
			.unwrap();
		let mut ranges = vec![at(Some(1))];
		ranges.push(lite::Range {
			start: Some(lite::Anchor::Time(1)),
			end: None,
			..lite::Range::OPEN
		});
		let bounds = Bounds::new(&ranges, None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let (bytes, fin, reset) = stream(&streams);
		assert!(sent(&bytes, b"aaaa") && !sent(&bytes, b"bbbb") && fin && !reset);
		write_group(&mut track, 1, 1);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert!(
			!streams
				.resets()
				.contains(&Version::Lite07.encode_stream_code(&StreamError::Old)),
			"closed slice must not expire as OLD"
		);
	}

	/// A lite-07 stream bounded by a Position end closes with clean FIN without promising or
	/// emitting END_OF_GROUP (it delivers a slice, not the whole group).
	#[kio::test]
	async fn lite07_a_position_end_keeps_the_end_of_group_record() {
		let at = |frame: Option<u64>| lite::Range {
			start: Some(lite::Anchor::Time(0)),
			end: frame.map(|frame| lite::Anchor::Absolute(track::Position::new(0, frame))),
			..lite::Range::OPEN
		};
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: true,
				first_id: 0,
				extensions: false,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		for (millis, payload) in [(0, b"aaaa"), (1, b"bbbb"), (2, b"cccc")] {
			group
				.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), payload.as_slice()))
				.unwrap();
		}
		let bounds = Bounds::new(&[at(Some(2))], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (mut run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		run.ctx.object_records = true;
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}

		let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
		let state = bytes[0];
		assert_eq!(
			state & 0x8,
			0,
			"Position-bounded slice must not promise END_OF_GROUP: {bytes:?}"
		);
		assert!(bytes.windows(4).any(|w| w == b"aaaa"));
		assert!(bytes.windows(4).any(|w| w == b"bbbb"));
		assert!(!bytes.windows(4).any(|w| w == b"cccc"));
		assert!(streams.resets().is_empty());
	}

	/// A finished group of N frames requested with exclusive End at Position(G, N) still emits
	/// GROUP_END (because the group finished at End, not past it), whereas one with more
	/// frames past End closes with bare FIN without GROUP_END.
	#[kio::test]
	async fn lite07_position_end_at_exact_finish_emits_group_end() {
		let decode_records = |mut buf: &[u8]| -> (Vec<Vec<u8>>, Option<u64>) {
			let mut frames = Vec::new();
			let mut group_end = None;
			while !buf.is_empty() {
				let size = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
				if size == 0 {
					let delta = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
					group_end = Some(delta);
				} else {
					// Every FRAME but frame 0, at the group's start, carries a delta.
					if !frames.is_empty() {
						let _ = crate::coding::decode_buf(&mut buf, Version::Lite07, |r, _| r.varint()).unwrap();
					}
					let size = size as usize - 1;
					frames.push(buf[..size].to_vec());
					buf = &buf[size..];
				}
			}
			(frames, group_end)
		};

		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::default(),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), b"aaaa".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), b"bbbb".as_slice()))
			.unwrap();
		group.finish_at(1000).unwrap();

		// End at exact frame count (2): delivers both frames AND GROUP_END(1000).
		let exact = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::new(0, 0))),
			end: Some(lite::Anchor::Absolute(track::Position::new(0, 2))),
			..lite::Range::OPEN
		};
		let bounds = Bounds::new(&[exact], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
		let (frames, group_end) = decode_records(&bytes);
		assert_eq!(frames, vec![b"aaaa".to_vec(), b"bbbb".to_vec()]);
		assert_eq!(
			group_end,
			Some(1000),
			"group finishing at exact Position End must emit GROUP_END"
		);
		assert!(streams.resets().is_empty());

		// End before frame count (1): delivers only frame 0 and closes with bare FIN (no GROUP_END).
		let partial = lite::Range {
			start: Some(lite::Anchor::Absolute(track::Position::new(0, 0))),
			end: Some(lite::Anchor::Absolute(track::Position::new(0, 1))),
			..lite::Range::OPEN
		};
		let bounds = Bounds::new(&[partial], None);
		let subscriber = track.subscribe(track::Subscription::default().with_ranges(bounds.ranges.iter().copied()));
		let streams = Log::default();
		let (run, mut writer, _log) = lite07_run(SinkSession::new(streams.clone()), subscriber);
		let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		let (_, bytes) = group_stream(&streams, Version::Lite07, 0).expect("group 0 is served");
		let (frames, group_end) = decode_records(&bytes);
		assert_eq!(frames, vec![b"aaaa".to_vec()]);
		assert_eq!(
			group_end, None,
			"group truncated before its end must close with bare FIN without GROUP_END"
		);
		assert!(streams.resets().is_empty());
	}

	/// Each reset group stream's key, whether the reset still delivers exactly its GROUP
	/// header, and its error, for the streams that wrote one.
	fn group_resets(log: &Log, version: Version) -> Vec<(u64, bool, StreamError)> {
		let mut streams = std::collections::BTreeMap::<_, (Vec<u8>, Option<(Option<u64>, u32)>)>::new();
		for (id, sent) in log.trail() {
			let stream = streams.entry(id).or_default();
			match sent {
				Sent::Write(bytes) => stream.0.extend(bytes),
				Sent::Reset(code) => stream.1 = Some((None, code)),
				Sent::ResetAt { offset, code } => stream.1 = Some((Some(offset), code)),
				Sent::Finish => {}
			}
		}
		streams
			.into_values()
			.filter_map(|(bytes, reset)| {
				let (at, code) = reset?;
				let mut buf = bytes.as_slice();
				let group = crate::coding::decode_buf(&mut buf, version, |r, v| {
					lite::DataType::decode(r, v)?;
					lite::Group::decode(r, v)
				})
				.ok()?;
				let header = (bytes.len() - buf.len()) as u64;
				Some((group.key, at == Some(header), StreamError::from_code(code)))
			})
			.collect()
	}

	/// Group `key`'s Group Stream on `log`'s session, as its Frame Start and the bytes after
	/// its GROUP.
	fn group_stream(log: &Log, version: Version, key: u64) -> Option<(u64, Vec<u8>)> {
		let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
		for (id, sent) in log.trail() {
			if let Sent::Write(bytes) = sent {
				streams.entry(id).or_default().extend(bytes);
			}
		}
		streams.into_values().find_map(|bytes| {
			let mut buf = bytes.as_slice();
			let group = crate::coding::decode_buf(&mut buf, version, |r, v| {
				lite::DataType::decode(r, v)?;
				lite::Group::decode(r, v)
			})
			.unwrap();
			(group.key == key).then(|| (group.frame_start, buf.to_vec()))
		})
	}

	/// A long-budget reader warms the relay without changing a live reader's resolved start.
	#[kio::test]
	async fn cold_and_warm_relays_resolve_the_same_start() {
		fn drive<D: crate::clock::Driver + Send + Unpin + 'static>(mut driver: D) {
			drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| {
				crate::clock::Driver::poll(&mut driver, now, waiter)
			})));
		}

		fn origin(hop: u64) -> origin::Producer {
			let (origin, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(hop).unwrap()));
			drive(driver);
			origin
		}

		async fn connect(
			version: Version,
			publisher: &origin::Producer,
			subscriber: &origin::Producer,
		) -> (crate::Session, crate::Session) {
			let version = crate::Version::lite(version);
			let config = crate::transport::memory::Config {
				protocol: Some(version.alpn().into()),
				..Default::default()
			};
			let (client_transport, server_transport) = crate::transport::memory::pair(config);
			let client = crate::Client::new()
				.with_versions(version.into())
				.with_subscriber(subscriber.clone());
			let server = crate::Server::new()
				.with_versions(version.into())
				.with_publisher(publisher);
			futures::join!(
				async {
					let (session, driver) = client.connect(kio::clock::now(), client_transport).await.unwrap();
					drive(driver);
					session
				},
				async {
					let (session, driver) = server.accept(kio::clock::now(), server_transport).await.unwrap();
					drive(driver);
					session
				}
			)
		}

		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let mut starts = Vec::new();
			for warm in [false, true] {
				let publisher = origin(1);
				let broadcast = publisher.route("room", crate::origin::RouteOptions::hidden()).unwrap();
				let mut track = broadcast
					.broadcast()
					.create_track("test", crate::track::Info::timed())
					.unwrap();
				track.start_at(0).unwrap();
				broadcast.announce().unwrap();
				// A relay forwards what it learned from its upstream (moq-lite-07).
				let mut config = origin::Config::new(std::num::NonZeroU64::new(2).unwrap());
				config.proxy = true;
				let (relay, driver) = origin::Producer::new(config);
				drive(driver);
				let _upstream = connect(version, &publisher, &relay).await;
				let remote = relay
					.consume()
					.follow("room", None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap();
				let mut keeper = match warm {
					true => Some(
						remote
							.track("test")
							.unwrap()
							.subscribe(track::Subscription::default().with_max(Duration::from_secs(60)))
							.await
							.unwrap(),
					),
					false => None,
				};
				for key in [0, 10, 20] {
					write_group(&mut track, key, key);
					if let Some(keeper) = &mut keeper {
						assert_eq!(keeper.recv_group().await.unwrap().unwrap().start, key);
					}
				}
				kio::clock::sim::advance(Duration::from_secs(1)).await;
				let subscriber = origin(3);
				let _downstream = connect(version, &relay, &subscriber).await;
				let remote = subscriber
					.consume()
					.follow("room", None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap();
				let mut live = remote
					.track("test")
					.unwrap()
					.subscribe(track::Subscription::default())
					.await
					.unwrap();
				assert_eq!(live.recv_group().await.unwrap().unwrap().start, 20);
				starts.push(kio::wait(|waiter| live.poll_start(waiter)).await);
			}
			assert_eq!(
				starts,
				[Some(20), Some(20)],
				"{version}: cold and warm relay starts differ"
			);
		}
	}

	/// A relay's retained stale groups must not change the start it answers downstream.
	#[kio::test]
	async fn the_start_names_past_the_stale_groups_it_skips() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let mut starts = Vec::new();
			for warm in [false, true] {
				let mut track = track::Producer::new(
					Arc::new(broadcast::Info::default()),
					"test",
					crate::track::Info::timed(),
				);
				track.start_at(if warm { 0 } else { 2 }).unwrap();
				for key in (if warm { 0 } else { 2 })..3 {
					write_group(&mut track, key, key * 10);
				}
				kio::clock::sim::advance(Duration::from_secs(1)).await;
				let subscriber = track.subscribe(track::Subscription::default());
				let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
				assert!(
					kio::wait(|waiter| run.poll(&mut writer, waiter))
						.now_or_never()
						.is_none()
				);
				kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
				let writes = log.writes.lock().unwrap().clone();
				let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, version).unwrap();
				let lite::SubscribeResponse::Start(start) = msg else {
					panic!("expected SUBSCRIBE_START, got {msg:?}");
				};
				starts.push(start.start);
			}
			assert_eq!(starts, [Some(2); 2], "{version}: cold and warm relay starts differ");
		}
	}

	/// Upstream drops received before the start exclude the entire range, even on lite-07.
	#[kio::test]
	async fn the_start_names_past_the_upstream_dropped_range() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.start_at(0).unwrap();
			let subscriber = track.subscribe(track::Subscription::default());
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			track.drop_groups(0..1_000_000);
			write_group(&mut track, 1_000_000, 0);
			assert!(
				kio::wait(|waiter| run.poll(&mut writer, waiter))
					.now_or_never()
					.is_none()
			);
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
			let writes = log.writes.lock().unwrap().clone();
			let (msg, _) = lite::SubscribeResponse::decode_slice(&writes, version).unwrap();
			let lite::SubscribeResponse::Start(start) = msg else {
				panic!("expected SUBSCRIBE_START, got {msg:?}");
			};
			assert_eq!(start.start, Some(1_000_000), "{version}: named a dropped group");
		}
	}

	/// A range given up before the start resolves, but above it, is still named promptly.
	#[kio::test]
	async fn a_range_skipped_above_the_start_is_dropped() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.start_at(0).unwrap();
			let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::ZERO));
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			// The newer group beats the older ones, so the start resolves at the source's 0.
			track.drop_groups(2..4);
			write_group(&mut track, 5, 0);
			assert!(
				kio::wait(|waiter| run.poll(&mut writer, waiter))
					.now_or_never()
					.is_none()
			);
			assert_eq!(run.answer.resolved(), Some(0), "{version}");
			assert_eq!(drops(&mut writer, &log, version).await, [(2, 3)], "{version}");
		}
	}

	/// A time start past the newest group's start lands in that group, the group containing
	/// it until a newer one exists, and a group given up while the start was held is still
	/// named: the subscriber owes itself every group from the start.
	#[kio::test]
	async fn a_time_start_past_the_newest_group_starts_there() {
		// Asked on the SUBSCRIBE, or by an update pipelined behind one before it is answered.
		for pipelined in [false, true] {
			let version = Version::Lite07;
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			track.start_at(0).unwrap();
			write_group(&mut track, 5, 0);
			track.drop_groups(11..12);
			let first = if pipelined { 0 } else { 10 };
			let subscriber = track.subscribe(track::Subscription::default().with_start(first));
			let (run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			// Lite-07 resolves the start on its own, so the cursor's floor stays at 0.
			let bounds = Bounds::new(
				&[lite::Range {
					start: Some(lite::Anchor::Time(first)),
					end: None,
					..lite::Range::OPEN
				}],
				None,
			);
			let mut run = TrackRun::new(run.ctx, run.track, bounds, 0, run.steer_tx);
			if pipelined {
				run.replace(lite::SubscribeUpdate {
					wanted_group: None,
					order: crate::track::Order::Ascending,
					priority: 0,
					max_delay: None,
					ranges: vec![lite::Range {
						start: Some(lite::Anchor::Time(10)),
						end: None,
						..lite::Range::OPEN
					}],
				});
			}
			assert!(
				kio::wait(|waiter| run.poll(&mut writer, waiter))
					.now_or_never()
					.is_none()
			);
			assert_eq!(run.answer.resolved(), Some(5), "pipelined: {pipelined}");
			assert_eq!(
				drops(&mut writer, &log, version).await,
				[(11, 11)],
				"pipelined: {pipelined}"
			);
		}
	}

	/// A bounded lite-07 subscription is answered once its source gives up every range, even
	/// with no group to resolve its start, and not while one range is still open. The stream
	/// stays open for an update.
	#[kio::test]
	async fn giving_up_every_range_before_the_start_answers_it() {
		// Disjoint ranges, the last given up with the group before it, which its time start may
		// reach back to; then one range given up a group at a time with alternating errors.
		for (mut bench, last) in [(CoverageBench::new(3, 2), 3..5), (CoverageBench::adjacent(4), 4..5)] {
			bench.wake();
			bench.wake();
			assert!(bench.run.answer.resolved().is_none(), "a range is still open");
			bench.track.drop_groups(last);
			loop {
				match bench.run.poll_step(&mut bench.writer, &kio::Waiter::noop()) {
					Poll::Ready(Ok(ControlFlow::Continue(()))) => continue,
					Poll::Pending => break,
					other => panic!("the subscription stays open, got {other:?}"),
				}
			}
			assert_eq!(bench.run.answer.resolved(), Some(0), "answered from the floor");
			assert!(bench.run.answer.skipped().is_none(), "every held drop went out");
		}
	}

	/// A SUBSCRIBE_UPDATE that lowers the start below SUBSCRIBE_START asks for those groups
	/// too, so the drops at the end count from there.
	#[kio::test]
	async fn the_end_drops_below_a_lowered_start() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscription = track::Subscription::default()
			.with_start(5)
			.with_max(Duration::from_secs(60));
		let subscriber = track.subscribe(subscription);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 2, 2);
		write_group(&mut track, 5, 5);
		track.finish_at(track::Position::group(7)).unwrap();
		// Serve group 5, which resolves SUBSCRIBE_START.
		while run.answer.resolved().is_none() {
			let step = run.poll_step(&mut writer, &kio::Waiter::noop());
			assert!(step.is_ready(), "the start never resolved");
		}
		assert_eq!(run.answer.resolved(), Some(5));

		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(60)),
			ranges: vec![lite::Range::span(Some(0), 0, None, None)],
		});
		{
			let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			assert!(futures::poll!(run.as_mut()).is_pending());
			drop(track);
			run.await.unwrap();
		}
		// Group 2 arrived before the subscription, but it is cached, so the lowered start
		// serves it and the drops name only what is missing around it.
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 1), (3, 4), (6, 6)]);
	}

	/// A lowered start with no max age is a history floor, so a group it reaches that arrives
	/// long after its successor is served whole, and the drops at the end name only the groups
	/// the feed gave up.
	#[kio::test]
	async fn a_lowered_start_serves_a_late_group_whole() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscription = track::Subscription::default()
			.with_start(5)
			.with_max(Duration::from_secs(1));
		let subscriber = track.subscribe(subscription);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 5, 5);
		while run.answer.resolved().is_none() {
			let step = run.poll_step(&mut writer, &kio::Waiter::noop());
			assert!(step.is_ready(), "the start never resolved");
		}

		kio::clock::sim::advance(Duration::from_secs(2)).await;
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: None,
			ranges: vec![lite::Range::span(Some(0), 0, None, None)],
		});
		{
			let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			// Group 5 arrived a full max age before group 4, which a live join would judge
			// stale on the wall clock, but the lowered start is history.
			write_group(&mut track, 4, 4);
			write_group(&mut track, 2, 2);
			assert!(futures::poll!(run.as_mut()).is_pending());
			track.finish_at(track::Position::group(6)).unwrap();
			drop(track);
			run.await.unwrap();
		}
		// The feed gave up on 0, 1 and 3, so they are misses named as the cursor judges them.
		assert_eq!(drops(&mut writer, &log, version).await, [(0, 1), (3, 3)]);
	}

	/// After a raised start, lowering it again restarts the gaps below the raised floor, not
	/// only those below the lowest start ever asked for.
	#[kio::test]
	async fn the_end_drops_below_a_start_raised_then_lowered() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscription = track::Subscription::default()
			.with_start(0)
			.with_max(Duration::from_secs(1));
		let subscriber = track.subscribe(subscription);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.answer.resolved().is_none() {
			let step = run.poll_step(&mut writer, &kio::Waiter::noop());
			assert!(step.is_ready(), "the start never resolved");
		}

		let update = |start_group| lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(1)),
			ranges: vec![lite::Range::span(Some(start_group), 0, None, None)],
		};
		run.replace(update(5));
		{
			let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			write_group(&mut track, 5, 5);
			assert!(futures::poll!(run.as_mut()).is_pending());
		}

		kio::clock::sim::advance(Duration::from_millis(900)).await;
		run.replace(update(2));
		kio::clock::sim::advance(Duration::from_millis(200)).await;
		track.finish_at(track::Position::group(6)).unwrap();
		drop(track);
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		// The feed gives up on 2..5 once its grace passes, a miss nothing fills. Group 1 lies
		// below the floor the ranges name, so the end sweep owes it nothing.
		assert_eq!(drops(&mut writer, &log, version).await, [(2, 4)]);
	}

	/// A raised floor sends no early drop: a later update may lower it again, and the
	/// subscriber cannot take back a drop for the groups that reopens.
	#[kio::test]
	async fn a_raised_floor_is_not_dropped_early() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscription = track::Subscription::default()
			.with_start(0)
			.with_max(Duration::from_secs(10));
		let subscriber = track.subscribe(subscription);
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		write_group(&mut track, 0, 0);
		while run.answer.resolved().is_none() {
			assert!(run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready());
		}

		let update = |start_group| lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Ascending,
			priority: 0,
			max_delay: Some(Duration::from_secs(10)),
			ranges: vec![lite::Range::span(Some(start_group), 0, None, None)],
		};
		run.replace(update(5));
		while run.poll_step(&mut writer, &kio::Waiter::noop()).is_ready() {}
		assert_eq!(drops(&mut writer, &log, version).await, []);

		run.replace(update(0));
		for key in 1..5 {
			write_group(&mut track, key, key);
		}
		track.finish_at(track::Position::group(5)).unwrap();
		drop(track);
		kio::wait(|waiter| run.poll(&mut writer, waiter)).await.unwrap();
		assert_eq!(drops(&mut writer, &log, version).await, []);
	}

	/// Pre-06 an absent Group Start is the latest group, so an update that drops a named
	/// floor re-pins the cursor there: a group created below it afterwards is not served.
	#[kio::test]
	async fn a_pre06_update_dropping_the_floor_repins_to_the_latest_group() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_start(0)
				.with_max(Duration::from_secs(60)),
		);
		let (mut run, mut writer, _log) = lite_run(Version::Lite05, SinkSession::new(Log::default()), subscriber);
		let mut settle = |run: &mut TrackRun| {
			let res = kio::wait(|waiter| run.poll(&mut writer, waiter)).now_or_never();
			assert!(res.is_none(), "the run ended");
			run.ctx.outcomes.opened.load(Ordering::Relaxed)
		};

		write_group(&mut track, 7, 7);
		assert_eq!(settle(&mut run), 1);

		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(60)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		write_group(&mut track, 5, 5);
		assert_eq!(settle(&mut run), 1, "served a group below the latest");

		write_group(&mut track, 8, 8);
		assert_eq!(settle(&mut run), 2);
	}

	/// Lite-05/06 make SUBSCRIBE_START the first message, and a SUBSCRIBE_END ahead of it
	/// says no group was served. A copy whose end lands before its first group, as a relay's can
	/// when its source answered both, holds the end until that group resolves the start.
	#[kio::test]
	async fn a_pre07_end_declared_before_the_first_group_follows_the_start() {
		for version in [Version::Lite05, Version::Lite06] {
			let mut track = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"test",
				crate::track::Info::timed(),
			);
			let subscriber = track.subscribe(
				track::Subscription::default()
					.with_start(0)
					.with_max(Duration::from_secs(60)),
			);
			let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
			let step = |run: &mut TrackRun, writer: &mut Writer<_, _>| {
				while let Poll::Ready(flow) = run.poll_step(writer, &kio::Waiter::noop()) {
					if flow.unwrap().is_break() {
						break;
					}
				}
			};
			let sent = |log: &Log| {
				let writes = log.writes.lock().unwrap().clone();
				let mut buf = writes.as_slice();
				let mut sent = Vec::new();
				while !buf.is_empty() {
					let (msg, size) = lite::SubscribeResponse::decode_slice(buf, version).unwrap();
					buf = &buf[size..];
					sent.push(match msg {
						lite::SubscribeResponse::Start(start) => format!("start {:?}", start.start),
						lite::SubscribeResponse::End(finish) => format!("finish {}", finish.group),
						other => format!("{other:?}"),
					});
				}
				sent
			};

			track.finish_at(track::Position::group(273)).unwrap();
			step(&mut run, &mut writer);
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
			assert_eq!(
				sent(&log),
				Vec::<String>::new(),
				"{version:?}: the end waits for the start"
			);

			write_group(&mut track, 272, 272);
			step(&mut run, &mut writer);
			kio::wait(|waiter| writer.poll_flush(waiter)).await.unwrap();
			// Drops for the starts skipped below the group may go between.
			let sent = sent(&log);
			assert_eq!(
				(sent.first().map(String::as_str), sent.last().map(String::as_str)),
				(Some("start Some(272)"), Some("finish 273")),
				"{version:?}: {sent:?}"
			);
		}
	}

	/// On an empty track the re-pin has no latest group to name, so the first group the
	/// track produces is served, even below the dropped floor.
	#[kio::test]
	async fn a_pre06_update_dropping_the_floor_on_an_empty_track_serves_the_next_group() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(
			track::Subscription::default()
				.with_start(5)
				.with_max(Duration::from_secs(60)),
		);
		let (mut run, mut writer, _log) = lite_run(Version::Lite05, SinkSession::new(Log::default()), subscriber);
		run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(60)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});

		write_group(&mut track, 0, 0);
		let res = kio::wait(|waiter| run.poll(&mut writer, waiter)).now_or_never();
		assert!(res.is_none(), "the run ended");
		assert_eq!(
			run.ctx.outcomes.opened.load(Ordering::Relaxed),
			1,
			"group 0 was not served"
		);
	}

	/// A never-arrived gap remains owed after the publisher's grace: only the subscriber
	/// may age it out, and the end sweep must still name it before the FIN.
	#[kio::test]
	async fn the_end_drops_a_never_arrived_gap_past_the_grace() {
		let version = Version::Lite06;
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(track::Subscription::default().with_max(Duration::from_secs(1)));
		let (mut run, mut writer, log) = lite_run(version, SinkSession::new(Log::default()), subscriber);
		{
			let mut run = std::pin::pin!(kio::wait(|waiter| run.poll(&mut writer, waiter)));
			write_group(&mut track, 0, 0);
			assert!(futures::poll!(run.as_mut()).is_pending());
			write_group(&mut track, 2, 2);
			assert!(futures::poll!(run.as_mut()).is_pending());

			kio::clock::sim::advance(Duration::from_secs(2)).await;
			write_group(&mut track, 4, 4);
			assert!(futures::poll!(run.as_mut()).is_pending());
			track.finish_at(track::Position::group(5)).unwrap();
			drop(track);
			run.await.unwrap();
		}
		assert_eq!(drops(&mut writer, &log, version).await, [(1, 1), (3, 3)]);
	}

	/// A lite-07 run over a relay's track, whose upstream subscription still waits on the
	/// source's SUBSCRIBE_START, on a subscribe stream the test can push updates onto.
	struct RelayRun {
		run: TrackRun,
		writer: Writer<crate::transport::boxed::SendStream, Version>,
		session: ScriptedSession,
		outcomes: Arc<GroupOutcomes>,
	}

	impl RelayRun {
		/// Subscribe to `track` from `start_group`.
		fn new(track: &mut track::Producer, start_group: u64) -> Self {
			track.request_start(Some(0)).unwrap();
			let subscription = track::Subscription::default()
				.with_start(start_group)
				.with_max(Duration::from_secs(30));
			let subscriber = track.subscribe(subscription);

			let session = ScriptedSession::new(Vec::new());
			let writer = Writer::new(
				crate::transport::boxed::SendStream::new(SinkSend::new(session.log.clone())),
				Version::Lite07,
			);
			let steer = kio::Producer::new(Steer::default());
			let outcomes = Arc::<GroupOutcomes>::default();
			let ctx = Subscription {
				session: crate::driver::Transport::new(session.clone()),
				id: 0,
				track_name: "test".into(),
				priority: PriorityQueue::default(),
				publisher: 0,
				group: None,
				steer: steer.consume(),
				steer_seen: Steer::default(),
				version: Version::Lite07,
				stamp: Stamp::new(Version::Lite07, Some(crate::Timescale::MILLI)),
				outcomes: outcomes.clone(),
				object_records: false,
				meta: false,
			};
			let bounds = Bounds::new(&[lite::Range::span(Some(start_group), 0, None, None)], None);
			Self {
				run: TrackRun::new(ctx, subscriber, bounds, 0, steer),
				writer,
				session,
				outcomes,
			}
		}

		/// Drive the run until it parks, which it must.
		fn settle(&mut self) {
			let Self { run, writer, .. } = self;
			let res = kio::wait(|waiter| run.poll(writer, waiter)).now_or_never();
			assert!(res.is_none(), "the run ended");
		}

		/// How many group streams the run opened.
		fn opened(&self) -> u64 {
			self.outcomes.opened.load(Ordering::Relaxed)
		}

		/// Whether the first thing the subscribe stream, the first opened, wrote was
		/// SUBSCRIBE_START at `group`. Lite-07 serves groups before it, on streams of their own.
		fn started_at(&self, group: u64) -> bool {
			use crate::coding::Decode;
			let writes: Vec<u8> = (self.session.log.trail().into_iter())
				.filter_map(|(id, sent)| match (id, sent) {
					(0, Sent::Write(bytes)) => Some(bytes),
					_ => None,
				})
				.flatten()
				.collect();
			matches!(
				lite::SubscribeResponse::decode_slice(&writes, Version::Lite07),
				Ok((lite::SubscribeResponse::Start(start), _)) if start.start == Some(group)
			)
		}
	}

	/// Widening the floor serves a cached group below the old one, even though it arrived
	/// before the groups already served, and serves those only once.
	#[kio::test]
	async fn a_widening_update_serves_a_cached_group_below_the_old_floor() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		for key in 0..3 {
			write_group(&mut track, key, key);
		}
		let mut relay = RelayRun::new(&mut track, 1);
		relay.settle();
		track.start_at(0).unwrap();
		relay.settle();
		assert_eq!(relay.opened(), 2, "groups 1 and 2 are at or above the floor");

		relay.run.replace(lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(30)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
		});
		relay.settle();
		assert_eq!(relay.opened(), 3, "group 0 is cached and now in range");
	}

	/// A SUBSCRIBE_UPDATE landing while the first group waits on the source's start keeps
	/// the floor it raised: resolving the start from the held group must not lower it.
	#[kio::test]
	async fn held_first_group_keeps_an_updated_floor() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut relay = RelayRun::new(&mut track, 0);

		write_group(&mut track, 5, 5);
		relay.settle();

		// The subscriber moves its start past the held group before the source resolves.
		let update = lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(Some(7), 0, None, None)],
		};
		relay.run.replace(update);
		relay.settle();

		track.start_at(0).unwrap();
		relay.settle();
		assert_eq!(relay.opened(), 1, "the held group is served");

		// A late group 4 is below the group the updated time start landed in.
		write_group(&mut track, 4, 4);
		relay.settle();
		assert_eq!(relay.opened(), 1, "served a group below the floor");
	}

	/// A source whose feed starts below the subscriber's time start serves the group
	/// containing it, so a newer group arriving first must not resolve the start past it:
	/// with no group held placing the time yet, the start is where the source's feed starts.
	#[kio::test]
	async fn held_first_group_resolves_to_the_floor_under_the_source() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut relay = RelayRun::new(&mut track, 5);

		write_group(&mut track, 6, 6);
		relay.settle();
		track.start_at(2).unwrap();
		relay.settle();
		assert_eq!(relay.opened(), 1, "the held group is served");

		write_group(&mut track, 5, 5);
		relay.settle();
		assert_eq!(relay.opened(), 2, "dropped the group containing the start");
		assert!(relay.started_at(2));
	}

	/// A group skipped for a missing head before the start resolves is never served, so
	/// SUBSCRIBE_START must not name it, even where the source's feed starts.
	#[kio::test]
	async fn held_first_group_starts_past_a_skipped_head() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut relay = RelayRun::new(&mut track, 5);

		// Group 5's first frame is gone.
		let mut headless = track.create_empty(group::Info { start: 5 }).unwrap();
		headless.start_at(1).unwrap();
		headless
			.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
			.unwrap();
		headless.finish().unwrap();
		write_group(&mut track, 6, 6);
		relay.settle();

		track.start_at(5).unwrap();
		relay.settle();
		assert_eq!(relay.opened(), 1, "the held group is served");
		assert!(relay.started_at(6), "named the skipped group");
	}

	/// Adjacent ranges skipped with different errors before the start resolves are all
	/// passed over, so SUBSCRIBE_START names neither.
	#[kio::test]
	async fn held_first_group_starts_past_adjacent_skips() {
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let mut relay = RelayRun::new(&mut track, 4);

		track.give_up(4..5, crate::track::Hole::superseded());
		// Group 5's first frame is gone.
		let mut headless = track.create_empty(group::Info { start: 5 }).unwrap();
		headless.start_at(1).unwrap();
		headless
			.write_frame(Frame::new(Timestamp::from_millis(5).unwrap(), b"x".as_slice()))
			.unwrap();
		headless.finish().unwrap();
		write_group(&mut track, 6, 6);
		relay.settle();

		track.start_at(4).unwrap();
		relay.settle();
		assert_eq!(relay.opened(), 1, "the held group is served");
		assert!(relay.started_at(6), "named a skipped group");
	}

	/// A track that ends without a group still finishes the subscription, with no stream
	/// owed, and the stream stays open.
	#[kio::test]
	async fn lite07_empty_track_finishes_without_a_start() {
		let track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		let _track = track.finish().unwrap();

		let (mut run, mut writer, log) = lite07_run(SinkSession::new(Log::default()), subscriber);
		assert!(
			kio::wait(|waiter| run.poll(&mut writer, waiter))
				.now_or_never()
				.is_none()
		);
		assert_eq!(*log.writes.lock().unwrap(), [1, 1, 0]);
	}

	/// A declared end is sent before stream credit, and a group that expires first is dropped.
	#[kio::test]
	async fn lite07_end_precedes_blocked_streams_and_reports_expiry() {
		let gate = kio::Producer::new(false);
		let mut track = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		let subscriber = track.subscribe(None);
		write_group(&mut track, 0, 0);

		let (mut run, mut writer, log) = lite07_run(SinkSession::gated_open_uni(gate.consume()), subscriber);
		let mut run = std::pin::pin!(kio::wait(move |waiter| run.poll(&mut writer, waiter)));
		assert!(futures::poll!(run.as_mut()).is_pending());

		// Group 1 lands a second later, expiring group 0 before it ever opened.
		kio::clock::sim::advance(Duration::from_secs(1)).await;
		write_group(&mut track, 1, 1000);
		let _track = track.finish().unwrap();
		assert!(futures::poll!(run.as_mut()).is_pending(), "group 1 is still opening");
		assert_eq!(
			*log.writes.lock().unwrap(),
			// The OLD (5) names groups [0, 1), judged under the reader's max age of zero.
			[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 0, 1, 0, 1, 1, 2],
			"the expired group is dropped and the end precedes stream credit"
		);

		let Ok(mut open) = gate.write() else {
			panic!("transport gate closed");
		};
		*open = true;
		drop(open);
		assert!(futures::poll!(run.as_mut()).is_pending(), "the stream stays open");
		assert_eq!(
			*log.writes.lock().unwrap(),
			[4, 6, 0, 1, 2, 0, 0, 1, 5, 3, 0, 1, 0, 1, 1, 2]
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::frame::Frame;
	use crate::lite::test_transport::{Close, ScriptedSession, Sent, SinkSend, SinkSession};
	use crate::model::ProduceTest;
	use crate::{broadcast, coding::Encode};
	use futures::FutureExt;

	/// A peer that declares no origin in its SETUP is split-horizoned by the identity
	/// the caller assigned it, on the data plane and not just the announce filter.
	/// Otherwise it can subscribe its way back to content that already flowed through
	/// it, which is the loop the announce filter exists to prevent.
	#[kio::test]
	async fn serving_origin_falls_back_to_the_assigned_identity() {
		let assigned = crate::Hop::new(777).unwrap();
		let upstream = crate::Hop::new(778).unwrap();
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

		let mut echoed_hops = Hops::new();
		echoed_hops.push(crate::Hop::UNKNOWN).unwrap();
		let _echoed = origin
			.forward(
				"echoed",
				crate::origin::RouteInfo::new()
					.with_hops(echoed_hops)
					.with_via(assigned),
			)
			.unwrap();

		let mut local_hops = Hops::new();
		local_hops.push(upstream).unwrap();
		let _local = origin
			.forward("local", crate::origin::RouteInfo::new().with_hops(local_hops))
			.unwrap();

		// A SETUP that declares no origin of its own, so only the assigned one applies.
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);

		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(SinkSession::new(Default::default())),
			origin: origin.consume(),
			version: Version::Lite06,
			peer_setup,
			goaway,
			peer_node: Some(assigned),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});

		let serving = kio::wait(|waiter| publisher.shared.poll_serving_origin(waiter)).await;
		use futures::FutureExt;
		assert!(
			serving.request("echoed/x", None).now_or_never().unwrap().is_err(),
			"served the peer its own route"
		);
		assert!(
			serving.request("local/x", None).now_or_never().is_none(),
			"withheld an independent route"
		);
	}

	/// Lite01/02 send the initial active set as ANNOUNCE_INIT. It must apply the
	/// same per-peer route selection as the live loop: a broadcast whose only
	/// route flows through the excluded hop (here the peer's assigned identity,
	/// `Client::with_peer_node`) is filtered from the initial set too.
	#[kio::test]
	async fn announce_init_applies_route_selection() {
		let assigned = crate::Hop::new(777).unwrap();
		let clean_publisher = crate::Hop::new(778).unwrap();
		let self_origin = crate::Hop::new(1).unwrap();
		let origin = crate::origin::Config::from(self_origin).produce();

		let mut tainted_hops = Hops::new();
		tainted_hops.push(crate::Hop::UNKNOWN).unwrap();
		let _tainted = origin
			.announce(
				"echoed",
				crate::origin::RouteInfo::new()
					.with_hops(tainted_hops)
					.with_via(assigned),
			)
			.unwrap();

		let mut clean_hops = Hops::new();
		clean_hops.push(clean_publisher).unwrap();
		let _clean = origin
			.announce("local", crate::origin::RouteInfo::new().with_hops(clean_hops))
			.unwrap();

		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume());
		let log = session.log.clone();
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
			.await
			.unwrap();

		let consumer = origin.consume().excluding(assigned);
		let mut announced = consumer.routes();
		let mut run = std::pin::pin!(Publisher::run_announce(
			&mut stream,
			&consumer,
			&mut announced,
			self_origin,
			Version::Lite01,
			None,
		));
		assert!(futures::poll!(run.as_mut()).is_pending());

		let writes = log.writes.lock().unwrap();
		assert!(
			writes.windows(b"local".len()).any(|w| w == b"local"),
			"clean broadcast in ANNOUNCE_INIT"
		);
		assert!(
			!writes.windows(b"echoed".len()).any(|w| w == b"echoed"),
			"echoed broadcast filtered from ANNOUNCE_INIT"
		);
	}

	/// An initial set past ANNOUNCE_INIT's one-segment cap fails the announce loudly,
	/// rather than sending a message the peer refuses or silently dropping broadcasts.
	#[kio::test]
	async fn announce_init_past_the_cap_fails() {
		let self_origin = crate::Hop::new(1).unwrap();
		let origin = crate::origin::Config::from(self_origin).produce();
		let max = <lite::AnnounceInit as lite::Message>::MAX_SIZE;
		// Each suffix costs its length plus a varint prefix, so these overflow the cap.
		let name = "x".repeat(500);
		let _broadcasts: Vec<_> = (0..max / 500 + 1)
			.map(|i| {
				origin
					.announce(format!("{name}{i}"), crate::origin::RouteInfo::new())
					.unwrap()
			})
			.collect();

		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume());
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite02)
			.await
			.unwrap();
		let consumer = origin.consume();
		let mut announced = consumer.routes();
		let err = Publisher::run_announce(
			&mut stream,
			&consumer,
			&mut announced,
			self_origin,
			Version::Lite02,
			None,
		)
		.await
		.expect_err("an initial set past the cap");
		assert!(matches!(err, Error::Encode(crate::EncodeError::TooLarge)), "{err:?}");
	}

	/// A broadcast sent in ANNOUNCE_INIT is live like any other, so its end reaches
	/// the peer instead of being treated as never advertised.
	#[kio::test]
	async fn announce_init_broadcast_ends() {
		let self_origin = crate::Hop::new(1).unwrap();
		let origin = crate::origin::Config::from(self_origin).produce();
		let cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();

		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume());
		let log = session.log.clone();
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
			.await
			.unwrap();
		let consumer = origin.consume();
		let mut announced = consumer.routes();
		let mut run = std::pin::pin!(Publisher::run_announce(
			&mut stream,
			&consumer,
			&mut announced,
			self_origin,
			Version::Lite01,
			None,
		));
		assert!(futures::poll!(run.as_mut()).is_pending());
		drop(cam);
		kio::clock::timeout(std::time::Duration::from_secs(10), async {
			while log.writes.lock().unwrap().windows(3).filter(|w| *w == b"cam").count() < 2 {
				assert!(futures::poll!(run.as_mut()).is_pending());
				kio::clock::sim::yield_now().await;
			}
		})
		.await
		.expect("the initial broadcast's end was never sent");
	}

	/// A close that lands before the initial burst still sends it, then ends every
	/// broadcast, so the peer never sees a FIN in place of ANNOUNCE_INIT.
	#[kio::test]
	async fn withdraw_before_init_sends_the_initial_burst() {
		let self_origin = crate::Hop::new(1).unwrap();
		let origin = crate::origin::Config::from(self_origin).produce();
		let _cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();

		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume());
		let log = session.log.clone();
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
			.await
			.unwrap();
		let consumer = origin.consume();
		let mut announced = consumer.routes();

		let mut run = AnnounceRun::new(crate::Path::default(), self_origin, Version::Lite01);
		run.withdraw(&mut stream, &consumer, &mut announced).unwrap();
		let _ = kio::wait(|waiter| Poll::Ready(run.poll(&mut stream, &consumer, &mut announced, waiter))).await;

		let writes = log.writes.lock().unwrap();
		assert_eq!(
			writes.windows(b"cam".len()).filter(|w| *w == b"cam").count(),
			2,
			"ANNOUNCE_INIT carries the broadcast, then its end follows"
		);
	}

	/// Decode the PROBE messages the publisher wrote. The publisher only replies on
	/// a stream the subscriber opened, so there is no leading ControlType here.
	fn decode_probes(bytes: &[u8], version: Version) -> Vec<lite::Probe> {
		use crate::coding::Decode as _;
		let mut slice = bytes;
		let mut out = Vec::new();
		while bytes::Buf::remaining(&slice) > 0 {
			out.push(crate::coding::decode_buf(&mut slice, version, |r, v| lite::Probe::decode(r, v)).unwrap());
		}
		out
	}

	/// A peer opening control streams at once gets a budget of them accepted per poll,
	/// leaving the rest for later so the session's other tasks run in between.
	#[kio::test]
	async fn a_flood_of_control_streams_yields() {
		use crate::transport::poll::Session as _;

		let (local, peer) = crate::transport::memory::pair(Default::default());
		let (_, goaway) = crate::goaway::Handle::new(true);
		let mut publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(local.clone()),
			origin: Hop::random().produce().consume(),
			version: Version::Lite07,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		// Held open and empty, so each accepted stream waits on its type.
		let mut opened = Vec::new();
		for _ in 0..1024 {
			opened.push(peer.open_bi(Default::default()).await.unwrap());
		}

		assert!(publisher.poll(&kio::Waiter::noop()).is_pending());
		assert!(
			local.poll_accept_bi(&kio::Waiter::noop()).is_ready(),
			"one poll accepted every stream"
		);
	}

	/// Build the poll-based PROBE server around a stream opened by the test peer,
	/// following `estimate` as it would the supervisor's.
	fn probe_server(
		session: Transport,
		stream: Stream<Transport, Version>,
		version: Version,
		estimate: &kio::Producer<crate::session::Estimate>,
	) -> ProbeServe {
		let origin = Hop::random().produce();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session,
			origin: origin.consume(),
			version,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: estimate.passive(),
		});
		ProbeServe::new(publisher.shared.clone(), publisher.runtime.clone(), stream)
	}

	/// A subscriber that drops its PROBE stream and opens another can see the new
	/// stream's target land before the old stream's buffered targets and end, in any
	/// order: once the old stream ends, the new stream's target stands.
	#[kio::test]
	async fn a_superseded_probe_stream_keeps_its_successors_target() {
		use crate::bandwidth::Rate;
		let version = Version::Lite06;
		let session = ScriptedSession::new(Vec::new());
		let transport = crate::driver::Transport::new(session.clone());
		let stream = Stream::open(&transport, version).await.unwrap();
		let estimate = kio::Producer::default();
		let old = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
		let stream = Stream::open(&transport, version).await.unwrap();
		let new = ProbeServe::new(old.shared.clone(), crate::clock::sim(), stream);
		let shared = old.shared.clone();
		let target = shared.peer_target.consume();

		shared.set_peer_target(old.id, Rate::from_bps(1_000_000));
		shared.set_peer_target(new.id, Rate::from_bps(2_000_000));
		// The old stream's buffered target lands late, winning while it is open.
		shared.set_peer_target(old.id, Rate::from_bps(3_000_000));
		assert_eq!(*target.read(), Rate::from_bps(3_000_000));
		shared.clear_peer_target(old.id);
		assert_eq!(*target.read(), Rate::from_bps(2_000_000));
		// A stream that never sent a target ends without touching the others'.
		shared.clear_peer_target(old.id + new.id + 1);
		assert_eq!(*target.read(), Rate::from_bps(2_000_000));

		shared.clear_peer_target(new.id);
		assert_eq!(*target.read(), Rate::ZERO);
	}

	#[kio::test]
	async fn malformed_complete_goaway_closes_the_session() {
		use kio::Task;
		for version in [Version::Lite04, Version::Lite05, Version::Lite06, Version::Lite07] {
			// A complete two-byte body with an empty URI and one unread byte.
			let session = ScriptedSession::new(vec![2, 0, 0]);
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
			let stream = probe.stream.expect("probe stream");
			let mut control = Control {
				shared: probe.shared,
				runtime: crate::clock::sim(),
				state: ControlState::Goaway { stream },
			};
			assert!(control.poll(&kio::Waiter::noop()).is_ready());
			assert_eq!(
				log.closes().first().map(|(code, _)| *code),
				Some(SessionError::ProtocolViolation.to_code()),
				"{version}"
			);
		}
	}

	#[kio::test]
	async fn unknown_control_types_reset_only_their_stream() {
		use kio::Task;
		// An unassigned type everywhere, then types a version predates: PROBE before lite-03,
		// GOAWAY before lite-04, FETCH and TRACK before lite-05, AUTH, TRACKS, and DATAGRAMS
		// before lite-07.
		let cases = [
			(Version::Lite06, 10),
			(Version::Lite07, 10),
			(Version::Lite02, lite::ControlType::Probe as u8),
			(Version::Lite03, lite::ControlType::Goaway as u8),
			(Version::Lite04, lite::ControlType::Fetch as u8),
			(Version::Lite07, lite::ControlType::Fetch as u8),
			(Version::Lite04, lite::ControlType::Track as u8),
			(Version::Lite06, lite::ControlType::Auth as u8),
			(Version::Lite06, lite::ControlType::Tracks as u8),
			(Version::Lite06, lite::ControlType::Datagrams as u8),
		];
		for (version, kind) in cases {
			let session = ScriptedSession::new(vec![kind]);
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
			let stream = probe.stream.expect("probe stream");
			let mut control = Control {
				shared: probe.shared,
				runtime: crate::clock::sim(),
				state: ControlState::Start { stream },
			};
			assert!(control.poll(&kio::Waiter::noop()).is_ready());
			assert!(log.closes().is_empty(), "{version} type {kind}: session closed");
			assert!(!log.resets().is_empty(), "{version} type {kind}: stream not refused");
		}
	}

	/// A PROBE stream served against a transport reporting `stats`.
	struct Probing {
		estimate: kio::Producer<crate::session::Estimate>,
		log: crate::lite::test_transport::Log,
		server: ProbeServe,
		version: Version,
		_gate: kio::Producer<bool>,
	}

	impl Probing {
		async fn new(stats: crate::lite::test_transport::SinkStats, version: Version) -> Self {
			let gate = kio::Producer::new(true);
			let session = SinkSession::gated_bi(gate.consume()).with_stats(stats);
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			// The supervisor's construction-time snapshot.
			let estimate = kio::Producer::new(crate::session::Estimate::read(&session));
			let server = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
			Self {
				estimate,
				log,
				server,
				version,
				_gate: gate,
			}
		}

		/// Publish a new estimate, as the supervisor does when a sample moves.
		fn set(&self, send_rate: Option<u64>, rtt: Option<Duration>) {
			let Ok(mut estimate) = self.estimate.write() else {
				panic!("the estimate outlives the stream");
			};
			*estimate = crate::session::Estimate {
				send_rate: send_rate.map(crate::bandwidth::Rate::from_bps),
				rtt,
			};
		}

		/// Run until everything parks at `after` from now, returning every report so far.
		async fn reports(&mut self, after: Duration) -> Vec<lite::Probe> {
			let server = &mut self.server;
			let run = kio::wait(|waiter| server.poll_probe(waiter));
			assert!(kio::clock::timeout(after, run).await.is_err(), "the stream never ends");
			decode_probes(&self.log.writes.lock().unwrap(), self.version)
		}
	}

	/// Drive the PROBE state machine against a transport reporting `stats`, and
	/// return whatever it wrote before parking.
	async fn probe_writes(stats: crate::lite::test_transport::SinkStats) -> Vec<lite::Probe> {
		probe_writes_version(stats, Version::Lite05).await
	}

	/// As above, on a specific negotiated version.
	async fn probe_writes_version(stats: crate::lite::test_transport::SinkStats, version: Version) -> Vec<lite::Probe> {
		Probing::new(stats, version)
			.await
			.reports(Duration::from_millis(150))
			.await
	}

	/// A transport that exposes an RTT but no send-rate estimate must still report.
	///
	/// The two PROBE fields are independent, each using 0 for unknown, so discarding
	/// the whole message for want of a bitrate leaves a subscriber with no RTT at
	/// all. That is what pins a qmux viewer to its fallback jitter buffer.
	#[kio::test]
	async fn reports_rtt_without_a_bitrate() {
		let stats = crate::lite::test_transport::SinkStats::default().with_rtt(std::time::Duration::from_millis(40));
		let probes = probe_writes(stats).await;

		assert_eq!(probes.len(), 1, "expected exactly one report");
		assert_eq!(probes[0].rtt, Some(40));
		assert_eq!(probes[0].bitrate, None, "unknown bitrate, not a measured zero");
	}

	/// The mirror case: a send rate with no RTT still reports.
	#[kio::test]
	async fn reports_bitrate_without_an_rtt() {
		let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
		let probes = probe_writes(stats).await;

		assert_eq!(probes.len(), 1);
		assert_eq!(probes[0].bitrate, Some(1_000_000));
		assert_eq!(probes[0].rtt, None);
	}

	/// A transport measuring neither has nothing to say, and must not emit a report
	/// claiming two zeroes.
	#[kio::test]
	async fn reports_nothing_when_nothing_is_measurable() {
		let probes = probe_writes(crate::lite::test_transport::SinkStats::default()).await;
		assert!(probes.is_empty(), "expected no report, got {probes:?}");
	}

	/// Lite03's PROBE carries no RTT field, so an RTT-only report has nothing to
	/// say there. Sending one anyway would serialize as a bare "bitrate unknown"
	/// and, worse, fire again on every RTT movement.
	#[kio::test]
	async fn lite03_sends_nothing_for_an_rtt_only_report() {
		let stats = crate::lite::test_transport::SinkStats::default().with_rtt(std::time::Duration::from_millis(40));
		let probes = probe_writes_version(stats, Version::Lite03).await;
		assert!(probes.is_empty(), "expected no report on lite-03, got {probes:?}");
	}

	/// Lite03 still reports the half it can carry.
	#[kio::test]
	async fn lite03_reports_the_bitrate() {
		let stats = crate::lite::test_transport::SinkStats::default()
			.with_send_rate(1_000_000)
			.with_rtt(std::time::Duration::from_millis(40));
		let probes = probe_writes_version(stats, Version::Lite03).await;

		assert_eq!(probes.len(), 1);
		assert_eq!(probes[0].bitrate, Some(1_000_000));
		assert_eq!(probes[0].rtt, None, "lite-03 carries no RTT field");
	}

	/// A bitrate that becomes unknown is worth one report: the peer is still
	/// holding the last value we sent. But only one, however long the stream runs.
	#[kio::test]
	async fn a_bitrate_going_unknown_is_retracted_once() {
		let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
		let mut probing = Probing::new(stats, Version::Lite05).await;
		assert_eq!(probing.reports(Duration::from_millis(150)).await.len(), 1);

		// The transport stops measuring. Everything after this is unknown.
		probing.set(None, None);

		// Well past PROBE_MAX_AGE, so a stale-report timer would have fired repeatedly.
		let probes = probing.reports(Duration::from_secs(33)).await;
		assert_eq!(
			probes.len(),
			2,
			"the measurement then one retraction, not a repeating 'unknown': {probes:?}"
		);
		assert_eq!(probes[0].bitrate, Some(1_000_000));
		assert_eq!(probes[1].bitrate, None);
	}

	/// An estimate that never moves is refreshed once per PROBE_MAX_AGE, and costs
	/// nothing in between.
	#[kio::test]
	async fn an_unchanged_estimate_refreshes_at_max_age() {
		let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
		let mut probing = Probing::new(stats, Version::Lite05).await;
		assert_eq!(probing.reports(Duration::from_millis(9_900)).await.len(), 1);
		assert_eq!(probing.reports(Duration::from_millis(200)).await.len(), 2);
		assert_eq!(probing.reports(Duration::from_millis(9_800)).await.len(), 2);
		assert_eq!(probing.reports(Duration::from_millis(200)).await.len(), 3);
	}

	/// A move past PROBE_MAX_DELTA is reported as soon as the estimate changes.
	#[kio::test]
	async fn a_large_move_reports_at_once() {
		let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
		let mut probing = Probing::new(stats, Version::Lite05).await;
		assert_eq!(probing.reports(Duration::from_secs(1)).await.len(), 1);

		probing.set(Some(2_000_000), None);
		let probes = probing.reports(Duration::from_millis(1)).await;
		assert_eq!(probes.len(), 2);
		assert_eq!(probes[1].bitrate, Some(2_000_000));
	}

	/// A smaller move waits for the threshold to decay to it, even though the
	/// estimate does not change again.
	#[kio::test]
	async fn a_small_move_waits_for_the_threshold() {
		let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
		let mut probing = Probing::new(stats, Version::Lite05).await;
		assert_eq!(probing.reports(Duration::from_secs(1)).await.len(), 1);

		// 10% clears the threshold once it decays to 0.1: 10s - 0.4 * 9.9s = 6.04s
		// after the first report.
		probing.set(Some(1_100_000), None);
		assert_eq!(probing.reports(Duration::from_millis(4_990)).await.len(), 1);
		let probes = probing.reports(Duration::from_millis(100)).await;
		assert_eq!(probes.len(), 2);
		assert_eq!(probes[1].bitrate, Some(1_100_000));
	}

	/// Where a request waits when its requester leaves.
	#[derive(Clone, Copy, Debug)]
	enum Wait {
		/// On a route that would serve the broadcast on demand, but never does.
		Broadcast,
		/// On a broadcast whose track is requested but never answered.
		Track,
	}

	/// Drive `serve` until it ends, or everything parks: whether it ended.
	async fn drive<R: Request>(serve: &mut RequestServe<R>) -> bool {
		kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| serve.poll(waiter)))
			.await
			.is_ok()
	}

	/// Serve an `R` request whose broadcast or track never resolves, then have the
	/// requester close its send side.
	async fn leave_request<R: Request>(version: Version, request: &impl Encode<Version>, wait: Wait, close: Close) {
		let case = format!("{} over {version:?}, waiting on the {wait:?}, {close:?}", R::KIND);
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		// Held, never answered.
		let mut claim = None;
		let mut held = None;
		match wait {
			Wait::Broadcast => claim = Some(origin.forward("room", crate::origin::RouteInfo::new()).unwrap()),
			Wait::Track => {
				let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
				let dynamic = broadcast.broadcast().requests();
				broadcast.announce().unwrap();
				held = Some((broadcast, dynamic));
			}
		}

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});

		let mut script = Vec::new();
		request
			.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
			.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<R>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await, "{case}: nothing to answer with");

		// The lookup reached the track, which stays wanted while the requester waits.
		let track = held.as_mut().map(|(_, dynamic)| {
			let track = dynamic
				.requested_track()
				.now_or_never()
				.expect("track requested")
				.unwrap();
			assert!(track.demand().wanted(), "{case}: nobody wants the track");
			track
		});

		// The lookup reached the claim, whose request stays wanted while the requester waits.
		let request = claim.as_ref().map(|claim| {
			let request = claim
				.requested()
				.now_or_never()
				.expect("broadcast requested")
				.expect("claim open");
			assert!(
				request.poll_unwanted(&kio::Waiter::noop()).is_pending(),
				"{case}: nobody wants the broadcast"
			);
			request
		});

		session.close(close);
		assert!(drive(&mut serve).await, "{case}: still serving");
		drop(serve);
		if let Some(request) = request {
			let unwanted = kio::clock::timeout(Duration::from_millis(1), request.unwanted());
			assert!(unwanted.await.is_ok(), "{case}: the broadcast is still wanted");
		}
		if let Some(track) = track {
			let mut demand = track.demand();
			let unused = kio::clock::timeout(
				Duration::from_millis(1),
				kio::wait(|waiter| crate::util::poll_unwanted(&mut demand, waiter)),
			);
			assert!(unused.await.is_ok(), "{case}: the track is still wanted");
		}

		// A subscription cut short is still a whole one, so it ends with our FIN. Any
		// other reply would read as whole if it ended short, so it resets.
		let graceful = R::GRACEFUL && matches!(close, Close::Fin);
		assert_eq!(
			session.log.resets().is_empty(),
			graceful,
			"{case}: {:?}",
			session.log.resets()
		);
	}

	/// A requester that closes its send direction, by FIN or reset, has terminated the
	/// transaction (moq-lite: closing the send direction ends the stream), however the
	/// answer is waiting. The lookup ends then, rather than pinning an upstream request
	/// nobody will read.
	#[kio::test]
	async fn a_request_ends_when_the_requester_leaves() {
		let broadcast = crate::Path::from_static("room");
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for wait in [Wait::Broadcast, Wait::Track] {
				for close in [Close::Fin, Close::Reset] {
					let track = lite::Track {
						identity: None,
						node: None,
						broadcast: broadcast.clone(),
						track: "video".into(),
					};
					leave_request::<TrackInfoServe>(version, &track, wait, close).await;

					let subscribe = lite::Subscribe {
						order: crate::track::Order::Descending,
						identity: None,
						node: None,
						id: 0,
						broadcast: broadcast.clone(),
						track: "video".into(),
						priority: 0,
						max_delay: Some(Duration::ZERO),
						ranges: vec![lite::Range::span(None, 0, None, None)],
						meta: false,
					};
					// On lite-07, a clean subscriber FIN on SUBSCRIBE means "no further updates;
					// deliver what was requested", so only Reset cancels a waiting SUBSCRIBE.
					if !(version.keeps_subscribe_open() && matches!(close, Close::Fin)) {
						leave_request::<SubscribeServe>(version, &subscribe, wait, close).await;
					}

					if version.has_fetch() {
						let fetch = lite::Fetch {
							identity: None,
							node: None,
							broadcast: broadcast.clone(),
							track: "video".into(),
							priority: 0,
							group: 0,
							start_frame: 0,
							end_frame: None,
						};
						leave_request::<FetchServe>(version, &fetch, wait, close).await;
					}
				}
			}
		}
	}

	/// A broadcast that overflows `Path::MAX_BYTES` under a deep root is refused on its own
	/// stream, never by closing the session.
	#[kio::test]
	async fn a_broadcast_too_long_under_the_root_is_refused_per_request() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let root = "r".repeat(crate::Path::MAX_BYTES - 2);
			let scoped = origin.consume().scope(root.as_str(), &crate::Prefixes::all()).unwrap();

			let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
			peer_setup.set(crate::lite::Setup::default()).unwrap();
			let (_, goaway) = crate::goaway::Handle::new(true);
			let publisher = Publisher::new(PublisherConfig {
				estimate: kio::Producer::default().passive(),
				runtime: crate::clock::sim(),
				session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
				origin: scoped,
				version,
				peer_setup,
				goaway,
				peer_node: None,
				subscriptions: Default::default(),
				auth: crate::auth::Link::new(false),
				peer_grant: Default::default(),
				client: false,
			});

			let mut script = Vec::new();
			lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 0,
				broadcast: crate::Path::from_static("room"),
				track: "video".into(),
				priority: 0,
				max_delay: Some(Duration::ZERO),
				ranges: vec![lite::Range::span(None, 0, None, None)],
				meta: false,
			}
			.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
			.unwrap();
			let session = ScriptedSession::new(script);
			let (send, recv) = kio::wait(|waiter| {
				<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
			})
			.await
			.unwrap();
			let stream = Stream::<Transport, Version> {
				writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
				reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
			};
			let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
			let served = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| serve.poll(waiter)))
				.await
				.expect("the request was left waiting");
			assert!(served.is_ok(), "{version:?}: the session closed: {served:?}");
			assert!(
				!session.log.resets().is_empty(),
				"{version:?}: the request was not refused"
			);
		}
	}

	/// TRACK_INFO goes out ahead of every group stream, the most urgent included: a subscriber
	/// that sent its SUBSCRIBE alongside holds the groups that beat it unread.
	#[kio::test]
	async fn track_info_outranks_the_track_groups() {
		let version = Version::Lite07;
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let _track = broadcast
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		broadcast.announce().unwrap();
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			estimate: kio::Producer::default().passive(),
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			subscriptions: Default::default(),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
		});

		let mut script = Vec::new();
		lite::Track {
			identity: None,
			node: None,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<TrackInfoServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await, "the TRACK stream is held");

		let top = i64::from(PriorityHandle::send_order_of(0));
		assert_eq!(session.log.priorities(), [crate::coding::TRACK_INFO_SEND_ORDER]);
		assert!(crate::coding::TRACK_INFO_SEND_ORDER > top);
	}

	/// A lite-05/06 publisher serving `origin`, with the log of the datagrams it sends.
	fn legacy_publisher(
		version: Version,
		origin: &crate::origin::Producer,
	) -> (Publisher, Arc<Mutex<Vec<bytes::Bytes>>>) {
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let sink = SinkSession::new(crate::lite::test_transport::Log::default()).with_datagrams(1200);
		let log = sink.log.datagrams.clone();
		let publisher = Publisher::new(PublisherConfig {
			estimate: kio::Producer::default().passive(),
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(sink),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			subscriptions: Default::default(),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
		});
		(publisher, log)
	}

	/// Serve `msg` as the first message of a request stream on `publisher`.
	async fn legacy_request<R: Request>(
		publisher: &Publisher,
		version: Version,
		msg: &impl Encode<Version>,
	) -> RequestServe<R> {
		let mut script = Vec::new();
		msg.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
			.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		RequestServe::new(publisher.shared.clone(), stream)
	}

	fn legacy_track() -> lite::Track<'static> {
		lite::Track {
			identity: None,
			node: None,
			broadcast: crate::Path::from_static("room"),
			track: "events".into(),
		}
	}

	fn legacy_subscribe(priority: i8) -> lite::Subscribe<'static> {
		lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "events".into(),
			priority,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			meta: false,
		}
	}

	/// Lite-05/06: a requester reads TRACK_INFO as the name being accepted, and its SUBSCRIBE,
	/// on a stream of its own, can arrive after a datagram written meanwhile. That SUBSCRIBE
	/// still sends it, whether the datagram track answered the TRACK or rides beside a stream
	/// track of the same name.
	#[kio::test]
	async fn a_subscribe_sends_the_datagrams_written_since_its_track_info() {
		for version in [Version::Lite05, Version::Lite06] {
			for stream in [false, true] {
				let case = format!("{version:?}, stream track {stream}");
				let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
				let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
				let mut datagrams = broadcast
					.broadcast()
					.create_datagrams("events", datagram::Info::default())
					.unwrap();
				let _track = stream.then(|| {
					broadcast
						.broadcast()
						.create_track("events", crate::track::Info::timed())
						.unwrap()
				});
				broadcast.announce().unwrap();
				let (publisher, log) = legacy_publisher(version, &origin);

				let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
				assert!(!drive(&mut track_info).await, "{case}: the TRACK stream is held");

				datagrams
					.write(crate::datagram::Datagram::new(
						crate::Timestamp::unscaled(0),
						b"between".as_slice(),
					))
					.unwrap();

				let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(-5)).await;
				assert!(!drive(&mut subscribe).await, "{case}: the subscription is live");
				assert_eq!(log.lock().unwrap().len(), 1, "{case}");
				// Beside a stream track, only the SUBSCRIBE asks for the datagrams.
				if stream {
					assert_eq!(
						datagrams.priority(),
						Some(-5),
						"{case}: the SUBSCRIBE's priority stands"
					);
				}
			}
		}
	}

	/// Lite-05/06: a SUBSCRIBE sent alongside its TRACK can arrive first and wait on a
	/// relayed stream track's info. Once the TRACK is answered and a datagram written, the
	/// waiting SUBSCRIBE still sends that datagram.
	#[kio::test]
	async fn a_waiting_subscribe_sends_the_datagrams_written_since_its_track_info() {
		for version in [Version::Lite05, Version::Lite06] {
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let _relayed = crate::model::broadcast::SourceGuard::new(broadcast.broadcast().clone(), false);
			let mut datagrams = broadcast
				.broadcast()
				.create_datagrams("events", datagram::Info::default())
				.unwrap();
			let reserved = broadcast.broadcast().reserve_track("events").unwrap();
			broadcast.announce().unwrap();
			let (publisher, log) = legacy_publisher(version, &origin);

			let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
			assert!(!drive(&mut subscribe).await, "{version:?}: waits on the track's info");
			let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut track_info).await, "{version:?}: waits on the track's info");

			let _track = reserved.accept(crate::track::Info::timed());
			assert!(!drive(&mut track_info).await, "{version:?}: the TRACK stream is held");
			datagrams
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(0),
					b"between".as_slice(),
				))
				.unwrap();
			assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
			assert_eq!(log.lock().unwrap().len(), 1, "{version:?}");
		}
	}

	/// Lite-05/06: with two TRACKs of one name open, a SUBSCRIBE reads from the older answer,
	/// so a datagram written between the two still reaches the SUBSCRIBE of the first.
	#[kio::test]
	async fn a_subscribe_reads_from_the_oldest_hold() {
		for version in [Version::Lite05, Version::Lite06] {
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let mut datagrams = broadcast
				.broadcast()
				.create_datagrams("events", datagram::Info::default())
				.unwrap();
			broadcast.announce().unwrap();
			let (publisher, log) = legacy_publisher(version, &origin);

			let mut older = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut older).await, "{version:?}: the older TRACK stream is held");
			datagrams
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(0),
					b"between".as_slice(),
				))
				.unwrap();
			let mut newer = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut newer).await, "{version:?}: the newer TRACK stream is held");

			let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
			assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
			assert_eq!(log.lock().unwrap().len(), 1, "{version:?}");
		}
	}

	/// Lite-05/06: a hold reads the datagram track that answered its TRACK. Once that track
	/// is replaced, a SUBSCRIBE reads the replacement, even while the older TRACK stays open.
	#[kio::test]
	async fn a_subscribe_reads_the_current_datagram_track_past_an_older_hold() {
		for version in [Version::Lite05, Version::Lite06] {
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let mut first = broadcast
				.broadcast()
				.create_datagrams("events", datagram::Info::default())
				.unwrap();
			broadcast.announce().unwrap();
			let (publisher, log) = legacy_publisher(version, &origin);

			let mut older = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut older).await, "{version:?}: the older TRACK stream is held");
			first
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(0),
					b"first".as_slice(),
				))
				.unwrap();
			first.finish();

			let mut current = broadcast
				.broadcast()
				.create_datagrams("events", datagram::Info::default())
				.unwrap();
			let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut track_info).await, "{version:?}: the TRACK stream is held");
			current
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(0),
					b"current".as_slice(),
				))
				.unwrap();

			let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
			assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
			let sent = log.lock().unwrap().clone();
			assert_eq!(sent.len(), 1, "{version:?}");
			assert!(sent[0].ends_with(b"current"), "{version:?}: {sent:?}");
		}
	}

	/// An answered TRACK stream holds its track until the requester closes its side, by
	/// FIN or reset, and the hold owes nothing a draining close would wait for. A requester
	/// that leaves while the reply is still blocked on flow control lets the track go too.
	#[kio::test]
	async fn an_answered_track_stream_holds_the_track_until_the_requester_closes() {
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			for close in [Close::Fin, Close::Reset] {
				for blocked in [false, true] {
					let case = format!("{version:?}, {close:?}, blocked {blocked}");
					let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
					let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
					let track = broadcast
						.broadcast()
						.create_track("video", crate::track::Info::timed())
						.unwrap();
					broadcast.announce().unwrap();

					let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
					peer_setup.set(crate::lite::Setup::default()).unwrap();
					let (_, goaway) = crate::goaway::Handle::new(true);
					let publisher = Publisher::new(PublisherConfig {
						estimate: kio::Producer::default().passive(),
						runtime: crate::clock::sim(),
						session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
						origin: origin.consume(),
						version,
						peer_setup,
						goaway,
						peer_node: None,
						subscriptions: Default::default(),
						auth: crate::auth::Link::new(false),
						peer_grant: Default::default(),
						client: false,
					});

					let mut script = Vec::new();
					lite::Track {
						identity: None,
						node: None,
						broadcast: crate::Path::from_static("room"),
						track: "video".into(),
					}
					.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
					.unwrap();
					let session = ScriptedSession::new(script);
					let (_, recv) = kio::wait(|waiter| {
						<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(
							&session,
							waiter,
							Default::default(),
						)
					})
					.await
					.unwrap();
					// A closed gate is a reply blocked on flow control, never reopened.
					let gate = kio::Producer::new(!blocked);
					let stream = Stream::<Transport, Version> {
						writer: Writer::new(
							crate::transport::boxed::SendStream::new(SinkSend::gated(
								session.log.clone(),
								gate.consume(),
							)),
							version,
						),
						reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
					};
					let mut serve = RequestServe::<TrackInfoServe>::new(publisher.shared.clone(), stream);

					assert!(!drive(&mut serve).await, "{case}: ended before the requester closed");
					assert!(
						matches!(serve.state, RequestState::Hold { finished, .. } if finished != blocked),
						"{case}: TRACK_INFO was not answered as expected"
					);
					assert!(track.demand().wanted(), "{case}: the track was let go");
					assert_eq!(
						publisher.shared.owed.load(Ordering::Relaxed),
						usize::from(blocked),
						"{case}: only an undelivered reply owes"
					);

					session.close(close);
					assert!(drive(&mut serve).await, "{case}: still holding");
					let mut demand = track.demand();
					kio::clock::timeout(
						Duration::from_millis(1),
						kio::wait(|waiter| crate::util::poll_unwanted(&mut demand, waiter)),
					)
					.await
					.unwrap_or_else(|_| panic!("{case}: the track is still wanted"));
					// The incomplete reply is cancelled; a delivered one is not.
					assert_eq!(
						session.log.resets().is_empty(),
						!blocked,
						"{case}: {:?}",
						session.log.resets()
					);
				}
			}
		}
	}

	/// A pre-06 SUBSCRIBE that beats its track resolving starts at the newest group known once
	/// it resolves: one cached, or one the answer reported but has yet to deliver. An answer
	/// with nothing known serves every later group. Named starts, lite-01, lite-06, and joins
	/// whose newest group was known on arrival keep their floors.
	#[kio::test]
	async fn a_pending_subscribe_joins_the_newest_group_once_resolved() {
		use crate::lite::test_transport::{Log, Sent};

		enum Answer {
			/// Groups 0 and 3 written before the SUBSCRIBE arrives, 7 after.
			Resolved,
			/// Groups 0 and 3 written and group 9 reported before the SUBSCRIBE arrives, 7 and 9 after.
			Warm,
			/// The answer holds groups 0, 3, and 7.
			Cached,
			/// The answer holds group 3 and reports group 9 as its largest.
			Reported,
			/// The answer holds nothing; groups 0, 3, and 7 follow it.
			Empty,
		}

		fn write(track: &mut track::Producer, keys: &[u64]) {
			for &key in keys {
				let mut group = track.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
					.unwrap();
				group.finish().unwrap();
			}
		}

		for version in [
			Version::Lite01,
			Version::Lite03,
			Version::Lite04,
			Version::Lite05,
			Version::Lite06,
		] {
			for answer in [
				Answer::Resolved,
				Answer::Warm,
				Answer::Cached,
				Answer::Reported,
				Answer::Empty,
			] {
				for start in [None, Some(0)] {
					let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
					let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
					let mut dynamic = broadcast.broadcast().requests();
					broadcast.announce().unwrap();
					let copy = broadcast.broadcast().consume().track("video").unwrap();
					let held = copy.info().into_inner();
					assert!(held.poll_ok(&kio::Waiter::noop()).is_pending());
					let request = dynamic.requested_track().await.unwrap();
					let mut staged = Some(request.stage(track::Info::timed()));
					staged.as_ref().unwrap().received();
					let mut track = None;
					if let Answer::Resolved | Answer::Warm = answer {
						let mut resolved = staged.take().unwrap().commit();
						write(&mut resolved, &[0, 3]);
						if let Answer::Warm = answer {
							resolved.report_largest(track::Position::group(9), false);
						}
						track = Some(resolved);
					}

					let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
					let _ = peer_setup.set(crate::lite::Setup::default());
					let (_, goaway) = crate::goaway::Handle::new(true);
					let log = Log::default();
					let publisher = Publisher::new(PublisherConfig {
						runtime: crate::clock::sim(),
						session: crate::driver::Transport::new(SinkSession::new(log.clone())),
						origin: origin.consume(),
						version,
						peer_setup,
						goaway,
						peer_node: None,
						auth: crate::auth::Link::new(false),
						peer_grant: Default::default(),
						client: false,
						subscriptions: Default::default(),
						estimate: kio::Producer::default().passive(),
					});
					let msg = lite::Subscribe {
						order: crate::track::Order::Ascending,
						identity: None,
						node: None,
						id: 0,
						broadcast: crate::Path::from_static("room"),
						track: "video".into(),
						priority: 0,
						// Lite01/02 carry no max age.
						max_delay: (version != Version::Lite01).then_some(Duration::from_secs(60)),
						ranges: vec![lite::Range::span(start, 0, None, None)],
						meta: false,
					};
					let mut serve =
						SubscribeServe::start(&publisher.shared, msg, "video", broadcast.broadcast().consume())
							.unwrap();
					let mut writer = Writer::new(
						crate::transport::boxed::SendStream::new(SinkSend::new(Log::default())),
						version,
					);
					// Serve for a moment: a live subscription never ends on its own.
					let mut drive = async || {
						let outcome = kio::clock::timeout(
							Duration::from_millis(1),
							kio::wait(|waiter| {
								loop {
									match ready!(serve.poll(&publisher.shared, &mut writer, waiter))? {
										ControlFlow::Continue(()) => {}
										ControlFlow::Break(()) => return Poll::Ready(Ok::<_, Error>(())),
									}
								}
							}),
						)
						.await;
						assert!(outcome.is_err(), "the live subscription ended");
					};
					drive().await;

					let mut track = match answer {
						Answer::Resolved | Answer::Warm => track.take().unwrap(),
						Answer::Cached => {
							let mut staged = staged.take().unwrap();
							write(&mut staged, &[0, 3, 7]);
							staged.commit()
						}
						Answer::Reported => {
							let mut staged = staged.take().unwrap();
							write(&mut staged, &[3]);
							staged.report_largest(track::Position::group(9), false);
							staged.commit()
						}
						Answer::Empty => staged.take().unwrap().commit(),
					};
					drive().await;
					match answer {
						Answer::Resolved => write(&mut track, &[7]),
						Answer::Reported | Answer::Warm => write(&mut track, &[7, 9]),
						Answer::Empty => write(&mut track, &[0, 3, 7]),
						Answer::Cached => {}
					}
					drive().await;

					let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
					for (id, sent) in log.trail() {
						if let Sent::Write(bytes) = sent {
							streams.entry(id).or_default().extend(bytes);
						}
					}
					let mut keys = streams
						.values()
						.map(|bytes| {
							crate::coding::decode_buf(&mut bytes.as_slice(), version, |r, v| {
								assert_eq!(lite::DataType::decode(r, v)?, lite::DataType::Group);
								Ok(lite::Group::decode(r, v)?.key)
							})
							.unwrap()
						})
						.collect::<Vec<_>>();
					keys.sort();
					let all: &[u64] = match answer {
						Answer::Reported => &[3, 7, 9],
						Answer::Warm => &[0, 3, 7, 9],
						_ => &[0, 3, 7],
					};
					let expected: &[u64] = if start.is_some() || version.resolves_start() {
						all
					} else {
						match answer {
							Answer::Resolved => &[3, 7],
							Answer::Warm if version == Version::Lite01 => &[3, 7, 9],
							_ if version == Version::Lite01 => all,
							Answer::Warm => &[9],
							Answer::Cached => &[7],
							Answer::Reported => &[9],
							Answer::Empty => &[0, 3, 7],
						}
					};
					assert_eq!(keys, expected, "{version}, start={start:?}");
					track.abort(Error::Stream(StreamError::Cancel)).unwrap();
				}
			}
		}
	}

	/// SUBSCRIBE_UPDATE is not a close: an update arriving while the subscription
	/// resolves keeps it waiting, and the latest applies once it starts. Its wanted group
	/// is state each update restates: past the largest it joins, and once that group
	/// exists the same value asks for nothing more.
	#[kio::test]
	async fn a_subscribe_update_is_not_a_close() {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let version = Version::Lite07;
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});

		let mut script = Vec::new();
		lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 1,
			max_delay: Some(Duration::ZERO),
			// A relay asks from its cached group, so the SUBSCRIBE is not a live-edge join.
			ranges: vec![lite::Range::span(Some(1), 0, None, None).with_policy(lite::Policy {
				priority: 1,
				order: crate::track::Order::Descending,
			})],
			meta: false,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await);

		// The ranges stay where the SUBSCRIBE placed them, so each update only retunes its one.
		let update = |wanted_group, priority| lite::SubscribeUpdate {
			wanted_group,
			order: crate::track::Order::Descending,
			priority,
			max_delay: Some(Duration::ZERO),
			ranges: lite::RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: vec![(
					0,
					lite::Retune {
						policy: lite::Policy {
							priority,
							order: crate::track::Order::Descending,
						},
						max: None,
					},
				)],
			},
		};
		session.push(&update(Some(2), 3).encode_bytes(version).unwrap());
		session.push(&update(Some(2), 7).encode_bytes(version).unwrap());
		assert!(!drive(&mut serve).await, "an update ended the subscription");

		// Resolve the track with a group over the ratio: the run starts at the latest
		// priority, and its restated wanted group joins.
		let request = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap();
		let track =
			request.accept(crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(1)));
		let mut group = track.create_empty(group::Info { start: 1 }).unwrap();
		for frame in [&b"key"[..], b"abc", b"d"] {
			group.write_frame(Frame::new(group.key_time(), frame)).unwrap();
		}
		group.finish().unwrap();
		assert!(!drive(&mut serve).await, "the subscription ended");
		let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
			panic!("the subscription is not running");
		};
		assert_eq!(run.steer_tx.read().priority, 7, "the update was lost");
		assert_eq!(track.demand().wanted_start(), Some(2), "the refresh request was lost");

		// The asked-for group arrives, over the ratio too. A restated wanted group is now
		// stale, so it is not another join.
		let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
		for frame in [&b"key"[..], b"abc", b"d"] {
			group.write_frame(Frame::new(group.key_time(), frame)).unwrap();
		}
		group.finish().unwrap();
		session.push(&update(Some(2), 5).encode_bytes(version).unwrap());
		assert!(!drive(&mut serve).await, "the subscription ended");
		let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
			panic!("the subscription is not running");
		};
		assert_eq!(run.steer_tx.read().priority, 5, "the update was lost");
		assert_eq!(track.demand().wanted_start(), Some(2), "a stale wanted group joined");
	}

	/// A lite-07 SUBSCRIBE to `room/video`, served until it runs.
	struct Running {
		serve: RequestServe<SubscribeServe>,
		session: ScriptedSession,
		track: track::Producer,
		_broadcast: crate::origin::Route,
		_origin: crate::origin::Producer,
	}

	/// The SUBSCRIBE [`running`] sends, which an update restates to change nothing.
	fn running_update() -> lite::SubscribeUpdate {
		lite::SubscribeUpdate {
			wanted_group: None,
			order: crate::track::Order::Descending,
			priority: 0,
			max_delay: Some(Duration::from_secs(3600)),
			ranges: lite::RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: Vec::new(),
			},
		}
	}

	/// An update that gives the running subscription's one range `priority`.
	fn retuned(priority: i8) -> lite::SubscribeUpdate {
		lite::SubscribeUpdate {
			ranges: lite::RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: vec![(
					0,
					lite::Retune {
						policy: lite::Policy {
							priority,
							order: crate::track::Order::Descending,
						},
						max: None,
					},
				)],
			},
			..running_update()
		}
	}

	async fn running() -> Running {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let version = Version::Lite07;
		let publisher = Publisher::new(PublisherConfig {
			estimate: kio::Producer::default().passive(),
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			subscriptions: Default::default(),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
		});

		let mut script = Vec::new();
		lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: Some(Duration::from_secs(3600)),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			meta: false,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await);
		let track = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap()
			.accept(crate::track::Info::timed());
		assert!(!drive(&mut serve).await, "the subscription ended");
		assert!(
			matches!(serve.state, RequestState::Serve(SubscribeServe::Run(_))),
			"the subscription is not running"
		);
		Running {
			serve,
			session,
			track,
			_broadcast: broadcast,
			_origin: origin,
		}
	}

	/// The steer of a running subscription.
	fn steer(serve: &RequestServe<SubscribeServe>) -> &kio::Producer<Steer> {
		let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
			panic!("the subscription is not running");
		};
		&run.steer_tx
	}

	/// A subscription that always has another group ready yields within its budget, so a
	/// sibling (the transport's driver, say) runs between its polls. Without it, one poll
	/// served every group the producer kept appending and starved the rest of the runtime
	/// (a go publisher's 2.5 ms audio groups timed its session out).
	#[kio::test]
	async fn a_busy_subscription_yields_to_its_siblings() {
		/// `RequestServe`'s passes per poll; each serves at most one group.
		const BUDGET: u64 = 32;
		const GROUPS: u64 = 2_000;
		const BATCH: u64 = 1_000;

		type Task = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;

		let Running {
			mut serve,
			session,
			track,
			_broadcast,
			_origin,
		} = running().await;
		let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
			unreachable!()
		};
		let outcomes = run.ctx.outcomes.clone();

		let mut tasks: kio::Tasks<Task> = kio::Tasks::new();

		// The producer appends a batch of ready groups on each of its turns.
		// Keep the track open after the producer task finishes its last batch.
		let producer = track.clone();
		let mut appended = 0;
		tasks.push(Box::new(move |waiter: &kio::Waiter| {
			for _ in 0..BATCH.min(GROUPS - appended) {
				let mut group = producer.create_empty(group::Info { start: appended }).unwrap();
				group
					.write_frame(Frame::new(
						crate::Timestamp::from_millis(appended).unwrap(),
						b"x".as_slice(),
					))
					.unwrap();
				group.finish().unwrap();
				appended += 1;
			}
			if appended == GROUPS {
				return Poll::Ready(());
			}
			waiter.waker().wake_by_ref();
			Poll::Pending
		}));

		// Stands in for the transport's driver: it only needs a turn.
		let turns = Arc::new(AtomicU64::new(0));
		let counted = turns.clone();
		tasks.push(Box::new(move |waiter: &kio::Waiter| {
			counted.fetch_add(1, Ordering::Relaxed);
			waiter.waker().wake_by_ref();
			Poll::Pending
		}));

		tasks.push(Box::new(move |waiter: &kio::Waiter| {
			serve.poll(waiter).map(|res| res.expect("serve"))
		}));

		let mut polls = 0;
		kio::wait(|owner| {
			if outcomes.opened.load(Ordering::Relaxed) >= GROUPS {
				return Poll::Ready(());
			}
			let before = outcomes.opened.load(Ordering::Relaxed);
			assert!(tasks.poll(owner).is_pending(), "the serve never ends");
			polls += 1;
			let served = outcomes.opened.load(Ordering::Relaxed) - before;
			assert!(served <= BUDGET, "one poll served {served} groups");
			assert_eq!(turns.load(Ordering::Relaxed), polls, "the sibling missed a turn");
			assert!(polls <= 2 * GROUPS, "the serve stalled");
			Poll::Pending
		})
		.await;
		assert!(
			session.log.resets().is_empty(),
			"a group was reset: {:?}",
			session.log.resets()
		);
	}

	/// A requester streaming SUBSCRIBE_UPDATEs gets at most a budget of them applied per
	/// poll, so its siblings run between them, yet every update still applies in order.
	#[kio::test]
	async fn a_flood_of_updates_yields_to_its_siblings() {
		/// `RequestServe`'s passes per poll; each applies at most one update.
		const BUDGET: usize = 32;
		const UPDATES: usize = 10_000;

		let Running {
			mut serve,
			session,
			_broadcast,
			_origin,
			track: _track,
		} = running().await;
		// Each differs from the one before, so none is skipped as a repeat, and only the
		// last carries `i8::MAX`, so seeing it means every update has applied.
		let priority = |i: usize| if i == UPDATES - 1 { i8::MAX } else { (i % 100) as i8 + 1 };
		let mut bytes = Vec::new();
		for i in 0..UPDATES {
			retuned(priority(i))
				.encode(
					&mut crate::coding::Encoder::new(&mut bytes, Version::Lite07.into()),
					Version::Lite07,
				)
				.unwrap();
		}
		session.push(&bytes);

		let mut polls = 0;
		kio::wait(|waiter| {
			assert!(serve.poll(waiter).is_pending(), "the subscription ended");
			polls += 1;
			if steer(&serve).read().priority == priority(UPDATES - 1) {
				return Poll::Ready(());
			}
			assert!(polls <= UPDATES, "the updates stalled");
			Poll::Pending
		})
		.await;
		assert!(polls * BUDGET >= UPDATES, "{UPDATES} updates applied in {polls} polls");
	}

	/// An update that restates the subscription wakes none of its groups.
	#[kio::test]
	async fn a_repeated_update_wakes_no_group() {
		#[derive(Default)]
		struct Count(std::sync::atomic::AtomicUsize);
		impl std::task::Wake for Count {
			fn wake(self: Arc<Self>) {
				self.0.fetch_add(1, Ordering::Relaxed);
			}
		}

		let Running {
			mut serve,
			session,
			_broadcast,
			_origin,
			track: _track,
		} = running().await;
		let steered = steer(&serve).consume();
		let wakes = Arc::new(Count::default());
		let waiter = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
		assert!(steered.poll(&waiter, |_| Poll::<()>::Pending).is_pending());

		for _ in 0..100 {
			session.push(&running_update().encode_bytes(Version::Lite07).unwrap());
		}
		assert!(!drive(&mut serve).await, "the subscription ended");
		assert_eq!(wakes.0.load(Ordering::Relaxed), 0, "a repeated update woke the groups");

		session.push(&retuned(1).encode_bytes(Version::Lite07).unwrap());
		assert!(!drive(&mut serve).await, "the subscription ended");
		assert_eq!(
			wakes.0.load(Ordering::Relaxed),
			1,
			"a new priority did not reach the groups"
		);
	}

	/// When a lite-07 subscriber's FIN lands relative to its bounded SUBSCRIBE.
	#[derive(Clone, Copy, Debug)]
	enum Fin {
		/// In the SUBSCRIBE's own packet.
		WithSubscribe,
		/// While the track resolves.
		Resolving,
		/// Once the subscription runs.
		Running,
	}

	/// What the publisher sends for a bounded SUBSCRIBE of group 3 whose FIN lands `fin`: the
	/// subscribe stream's bytes, then each group stream's, by stream.
	async fn bounded_subscribe(fin: Fin) -> Vec<(usize, Sent)> {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let version = Version::Lite07;
		let groups = ScriptedSession::new(Vec::new()).with_groups();
		let publisher = Publisher::new(PublisherConfig {
			estimate: kio::Producer::default().passive(),
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(groups.clone()),
			origin: origin.consume(),
			version,
			peer_setup,
			goaway,
			peer_node: None,
			subscriptions: Default::default(),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
		});

		let position = |group| Some(lite::Anchor::Absolute(track::Position { group, frame: 0 }));
		let mut script = Vec::new();
		lite::Subscribe {
			order: crate::track::Order::Ascending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: None,
			ranges: vec![lite::Range {
				start: position(3),
				end: position(4),
				priority: 0,
				order: crate::track::Order::Ascending,
			}],
			meta: false,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = ScriptedSession::new(script);
		if let Fin::WithSubscribe = fin {
			session.close(Close::Fin);
		}
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await, "{fin:?}: ended before its track resolved");
		if let Fin::Resolving = fin {
			session.close(Close::Fin);
			assert!(!drive(&mut serve).await, "{fin:?}: ended before its track resolved");
		}
		let track = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap()
			.accept(crate::track::Info::timed());
		for key in [0, 3, 5] {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
				.unwrap();
			group.finish().unwrap();
		}
		if let Fin::Running = fin {
			assert!(!drive(&mut serve).await, "{fin:?}: ended before its FIN");
			session.close(Close::Fin);
		}
		assert!(drive(&mut serve).await, "{fin:?}: still serving");

		let mut sent = session.log.trail();
		sent.extend(groups.log.trail().into_iter().map(|(id, sent)| (id + 1, sent)));
		sent
	}

	/// A lite-07 bounded SUBSCRIBE answers alike whenever its FIN lands: the one engine serving
	/// every SUBSCRIBE sends the same START, group, and end, whether the FIN shares the
	/// SUBSCRIBE's packet or follows it while the track resolves or once it runs.
	#[kio::test]
	async fn a_subscriber_fin_answers_alike_whenever_it_lands() {
		let with = bounded_subscribe(Fin::WithSubscribe).await;
		assert!(
			with.iter().any(|(id, sent)| *id > 0 && matches!(sent, Sent::Write(_))),
			"no group went out: {with:?}"
		);
		for fin in [Fin::Resolving, Fin::Running] {
			assert_eq!(bounded_subscribe(fin).await, with, "{fin:?}");
		}
	}

	/// A cold relay fills a bounded request from the group's head, so its cache does not
	/// store an undecodable tail merely because that was the downstream reader's floor.
	#[kio::test]
	async fn a_cold_bounded_fetch_requests_the_prefix() {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed())
			.unwrap();
		let dynamic = track.requests();
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version: Version::Lite07,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		let run = FetchServe::start(
			&publisher.shared,
			lite::Fetch {
				identity: None,
				node: None,
				broadcast: crate::Path::new("room").unwrap(),
				track: Default::default(),
				priority: 0,
				group: 0,
				start_frame: 2,
				end_frame: Some(3),
			},
			"video",
			broadcast.broadcast().consume(),
		)
		.unwrap();
		let request = dynamic.requested_fill_group().await.unwrap();
		assert_eq!(request.frame_start(), 0, "a cold relay keeps the prefix");
		drop(run);
	}

	/// A FETCH served from cache never stalls, so it bills what was delivered each time its
	/// loop yields rather than only at its end, when it would bill a whole transfer at once.
	#[kio::test]
	async fn a_fetch_that_never_stalls_bills_as_it_yields() {
		const VERSION: Version = Version::Lite06;
		const FRAMES: usize = 1024;
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let billed = || {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
				.map(|(_, _, traffic)| traffic.frames)
				.sum::<u64>()
		};
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed())
			.unwrap();
		broadcast.announce().unwrap();
		let mut group = track.append_empty(crate::Timestamp::from_millis(0).unwrap()).unwrap();
		for _ in 0..FRAMES {
			group
				.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".to_vec()))
				.unwrap();
		}
		group.finish().unwrap();

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let session = registry
			.tier(crate::stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("viewer")));
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume().with_stats(session),
			version: VERSION,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		let mut script = Vec::new();
		lite::Fetch {
			identity: None,
			node: None,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			group: 0,
			start_frame: 0,
			end_frame: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
		.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), VERSION),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), VERSION),
		};
		let mut serve = RequestServe::<FetchServe>::new(publisher.shared.clone(), stream);

		// The most frames billed while the fetch was parked, before its end.
		let mut parked = 0;
		let served = kio::clock::timeout(
			Duration::from_millis(1),
			kio::wait(|waiter| {
				let step = serve.poll(waiter);
				if step.is_pending() {
					parked = parked.max(billed());
				}
				step
			}),
		)
		.await;
		assert!(served.is_ok(), "the fetch never finished");
		assert_eq!(billed(), FRAMES as u64, "the whole group, once served");
		assert!(parked > 0, "nothing billed before the end");
	}

	/// A FETCH whose group the publisher's max age gives up on partway resets as too old: a FIN
	/// would tell the requester the prefix it got is the whole group. One sent whole whose
	/// FIN the requester has yet to acknowledge resets too, so stale bytes stop holding the
	/// connection.
	#[kio::test]
	async fn an_expired_fetch_resets_rather_than_finishing() {
		for whole in [false, true] {
			expired_fetch_resets(whole).await;
		}
	}

	async fn expired_fetch_resets(whole: bool) {
		const VERSION: Version = Version::Lite07;
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed().with_max_age(Duration::from_millis(500)))
			.unwrap();
		broadcast.announce().unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(open.key_time(), b"a".to_vec())).unwrap();
		if whole {
			open.finish().unwrap();
		}

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: origin.consume(),
			version: VERSION,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		let mut script = Vec::new();
		lite::Fetch {
			identity: None,
			node: None,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			group: 0,
			start_frame: 0,
			end_frame: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, VERSION.into()), VERSION)
		.unwrap();
		let session = match whole {
			true => ScriptedSession::new(script).with_unacked_fin(),
			false => ScriptedSession::new(script),
		};
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), VERSION),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), VERSION),
		};
		let mut serve = RequestServe::<FetchServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await, "whole={whole}: the response is held");
		assert!(session.log.resets().is_empty(), "whole={whole}");

		// The track runs a full second past the group's successor.
		for ms in [1000, 2000] {
			let mut group = track.append_next().unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::from_millis(ms).unwrap(), b"x".to_vec()))
				.unwrap();
			group.finish().unwrap();
		}
		assert!(drive(&mut serve).await, "whole={whole}: the max age ends the response");
		assert_eq!(
			session.log.resets(),
			vec![crate::StreamError::Old.to_code()],
			"whole={whole}"
		);
	}

	#[kio::test]
	async fn report_consumes_probe_targets_until_fin() {
		for version in [
			Version::Lite03,
			Version::Lite04,
			Version::Lite05,
			Version::Lite06,
			Version::Lite07,
		] {
			let target = lite::Probe {
				bitrate: Some(4_000_000),
				rtt: Some(20),
			};
			let session = ScriptedSession::new(target.encode_bytes(version).unwrap().to_vec())
				.with_stats(crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000));
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let mut serve = probe_server(
				crate::driver::Transport::new(session.clone()),
				stream,
				version,
				&estimate,
			);
			assert!(
				serve.poll_probe(&kio::Waiter::noop()).is_pending(),
				"{version}: target ended Report"
			);
			assert!(log.resets().is_empty(), "{version}: valid target was reset");
			assert_eq!(
				decode_probes(&log.writes.lock().unwrap(), version)[0].bitrate,
				Some(1_000_000),
				"{version}: Report used the target as its estimate"
			);
			session.close(Close::Fin);
			assert!(
				matches!(serve.poll_probe(&kio::Waiter::noop()), Poll::Ready(Ok(()))),
				"{version}: buffered target hid FIN"
			);
		}
	}

	#[kio::test]
	async fn draining_probe_targets_yields() {
		const TARGETS: usize = 100;
		let version = Version::Lite07;
		let target = lite::Probe {
			bitrate: Some(4_000_000),
			rtt: Some(20),
		};
		let script = target.encode_bytes(version).unwrap().repeat(TARGETS);
		let session = ScriptedSession::new(script)
			.with_stats(crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000));
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		session.close(Close::Fin);
		let estimate = kio::Producer::default();
		let mut serve = probe_server(
			crate::driver::Transport::new(session.clone()),
			stream,
			version,
			&estimate,
		);
		// Without a budget the first poll drains every target and reaches the FIN.
		assert!(
			serve.poll_probe(&kio::Waiter::noop()).is_pending(),
			"one poll drained every buffered target"
		);
		assert!(
			(0..TARGETS).any(|_| serve.poll_probe(&kio::Waiter::noop()).is_ready()),
			"the FIN was never reached"
		);
	}

	#[kio::test]
	async fn malformed_subscribe_update_closes_after_request_setup() {
		use kio::Task;
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let origin = crate::origin::Config::default().produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let _dynamic = broadcast.broadcast().requests();
			broadcast.announce().unwrap();
			let request = lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 0,
				broadcast: crate::Path::from_static("room"),
				track: "video".into(),
				priority: 0,
				max_delay: Some(Duration::ZERO),
				ranges: vec![lite::Range::span(None, 0, None, None)],
				meta: false,
			};
			let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(
				crate::driver::Transport::new(session.clone()),
				stream,
				version,
				&estimate,
			);
			probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
			let mut shared = probe.shared;
			Arc::get_mut(&mut shared).expect("one owner").origin = origin.consume();
			let mut control = Control {
				shared: shared.clone(),
				runtime: crate::clock::sim(),
				state: ControlState::Subscribe(RequestServe::new(shared, probe.stream.unwrap())),
			};
			assert!(
				control.poll(&kio::Waiter::noop()).is_pending(),
				"{version}: request did not wait for its track"
			);
			session.push(&[0]);
			assert!(
				control.poll(&kio::Waiter::noop()).is_ready(),
				"{version}: malformed update did not end control"
			);
			assert!(
				log.closes()
					.iter()
					.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
				"{version}: late decode error was swallowed"
			);
		}
	}

	/// A second listing of a broadcast on one session replaces the first, so a peer cannot
	/// multiply the listed set's memory and fanout by listing it again.
	#[kio::test]
	async fn a_newer_listing_of_a_broadcast_replaces_the_older() {
		use kio::Task;
		let version = Version::Lite07;
		let origin = crate::origin::Config::default().produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		let request = lite::Tracks {
			broadcast: crate::Path::from_static("room"),
			identity: None,
			node: None,
		};
		let request = request.encode_bytes(version).unwrap().to_vec();
		let session = ScriptedSession::per_stream(vec![request.clone(), request]);
		let log = session.log.clone();
		let older = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let newer = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(
			crate::driver::Transport::new(session.clone()),
			older,
			version,
			&estimate,
		);
		probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
		let mut shared = probe.shared;
		Arc::get_mut(&mut shared).expect("one owner").origin = origin.consume();
		let control = |stream| Control {
			shared: shared.clone(),
			runtime: crate::clock::sim(),
			state: ControlState::Tracks(RequestServe::new(shared.clone(), stream)),
		};

		// Whether the control is still serving after the runtime settles.
		async fn serving(control: &mut Control) -> bool {
			kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter)))
				.await
				.is_err()
		}

		let mut older = control(probe.stream.unwrap());
		assert!(serving(&mut older).await, "the listing ended early");
		let mut newer = control(newer);
		assert!(serving(&mut newer).await, "the newer listing ended early");
		assert!(!serving(&mut older).await, "the older listing outlived its replacement");
		assert_eq!(log.resets(), vec![crate::StreamError::Cancel.to_code()]);
		assert!(log.closes().is_empty(), "a repeated listing closed the session");
		assert!(serving(&mut newer).await, "the newer listing ended");
	}

	#[kio::test]
	async fn a_producer_decode_error_stays_on_its_request() {
		use kio::Task;
		for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
			let origin = crate::origin::Config::default().produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let mut dynamic = broadcast.broadcast().requests();
			broadcast.announce().unwrap();
			let request = lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 0,
				broadcast: crate::Path::from_static("room"),
				track: "video".into(),
				priority: 0,
				max_delay: Some(Duration::ZERO),
				ranges: vec![lite::Range::span(None, 0, None, None)],
				meta: false,
			};
			let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(
				crate::driver::Transport::new(session.clone()),
				stream,
				version,
				&estimate,
			);
			probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
			let mut shared = probe.shared;
			Arc::get_mut(&mut shared).expect("one owner").origin = origin.consume();
			let mut control = Control {
				shared: shared.clone(),
				runtime: crate::clock::sim(),
				state: ControlState::Subscribe(RequestServe::new(shared, probe.stream.unwrap())),
			};
			let pending = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter))).await;
			assert!(pending.is_err(), "{version}: request did not wait for its track");
			// The local producer fails with the same error type a malformed peer message
			// would; it is still not the peer's fault.
			let track = dynamic
				.requested_track()
				.now_or_never()
				.expect("track requested")
				.unwrap();
			track.reject(Error::Decode(crate::DecodeError::InvalidValue));
			let ended = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter))).await;
			assert!(ended.is_ok(), "{version}: the request did not end");
			assert!(
				log.closes().is_empty(),
				"{version}: a producer error closed the session"
			);
			assert!(!log.resets().is_empty(), "{version}: the request was not refused");
		}
	}

	/// The lite-07 Group Stream a subscriber gets for one finished group of a track `info`
	/// describes, on a session that negotiated the `ietf` extension or not.
	async fn served_group(info: crate::track::Info, ietf: bool) -> Vec<u8> {
		use kio::Task;
		let version = Version::Lite07;
		let origin = crate::origin::Config::default().produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		let track = broadcast.broadcast().create_track("video", info).unwrap();
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		for (millis, payload) in [(0, &b"key"[..]), (33, b"delta")] {
			group
				.write_frame(Frame::new(crate::Timestamp::from_millis(millis).unwrap(), payload))
				.unwrap();
		}
		group.finish().unwrap();

		let request = lite::Subscribe {
			order: crate::track::Order::Ascending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(Some(0), 0, None, None)],
			meta: false,
		};
		let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(
			crate::driver::Transport::new(session.clone()),
			stream,
			version,
			&estimate,
		);
		let mut shared = probe.shared;
		{
			let shared = Arc::get_mut(&mut shared).expect("one owner");
			shared.origin = origin.consume();
			shared.peer_setup = lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_ietf(ietf);
			shared
				.peer_setup
				.set(lite::Setup {
					ietf,
					..Default::default()
				})
				.unwrap();
		}
		let mut control = Control {
			shared: shared.clone(),
			runtime: crate::clock::sim(),
			state: ControlState::Subscribe(RequestServe::new(shared, probe.stream.unwrap())),
		};
		let serving = kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| control.poll(waiter))).await;
		assert!(serving.is_err(), "the subscription ended");

		// Stream 0 is the request's own; the group's opened after it.
		let mut bytes = Vec::new();
		for (stream, sent) in log.trail() {
			if let (1, crate::lite::test_transport::Sent::Write(chunk)) = (stream, sent) {
				bytes.extend(chunk);
			}
		}
		assert!(!bytes.is_empty(), "no group stream");
		bytes
	}

	/// The `ietf` extension costs a moq-lite track nothing: its Group Stream is the same bytes
	/// on a session that negotiated it, while a moq-transport track's carries its records.
	#[kio::test]
	async fn a_moq_lite_group_is_the_same_bytes_with_the_ietf_extension() {
		let plain = crate::track::Info::timed();
		assert_eq!(
			served_group(plain.clone(), true).await,
			served_group(plain, false).await
		);

		let mut relayed = crate::track::Info::timed();
		relayed.properties = Some(Arc::new(crate::model::object::TrackProperties {
			version: crate::ietf::Version::Draft22,
			values: Vec::new(),
		}));
		let without = served_group(relayed.clone(), false).await;
		let with = served_group(relayed, true).await;
		// A Group State, then an empty record before each of the two frames.
		assert_eq!(with.len(), without.len() + 1 + 2 * 2);
	}

	#[kio::test]
	async fn goaway_roles_limits_and_transport_termination() {
		use kio::Task;
		for version in [Version::Lite04, Version::Lite05, Version::Lite06, Version::Lite07] {
			for uri in ["https://other.example/".to_owned(), "a".repeat(8193)] {
				let msg = lite::Goaway {
					uri: std::borrow::Cow::Owned(uri),
				};
				let session = ScriptedSession::new(msg.encode_bytes(version).unwrap().to_vec());
				let log = session.log.clone();
				let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
					.await
					.unwrap();
				let estimate = kio::Producer::default();
				let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
				let mut control = Control {
					shared: probe.shared,
					runtime: crate::clock::sim(),
					state: ControlState::Goaway {
						stream: probe.stream.unwrap(),
					},
				};
				assert!(control.poll(&kio::Waiter::noop()).is_ready());
				assert!(
					log.closes()
						.iter()
						.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
					"{version}"
				);
			}
			for end in [Close::Fin, Close::Reset] {
				let session = ScriptedSession::new(Vec::new());
				session.close(end);
				let log = session.log.clone();
				let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
					.await
					.unwrap();
				let estimate = kio::Producer::default();
				let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
				let mut control = Control {
					shared: probe.shared,
					runtime: crate::clock::sim(),
					state: ControlState::Goaway {
						stream: probe.stream.unwrap(),
					},
				};
				assert!(control.poll(&kio::Waiter::noop()).is_ready());
				assert!(log.closes().is_empty(), "{version}: {end:?} became a violation");
			}
		}
	}

	/// A publisher on a session with send groups.
	fn grouped_publisher(origin: origin::Consumer) -> (Publisher, crate::lite::test_transport::Log) {
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let session = ScriptedSession::new(Vec::new()).with_groups();
		let log = session.log.clone();
		let publisher = Publisher::new(PublisherConfig {
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(session),
			origin,
			version: Version::Lite07,
			peer_setup,
			goaway,
			peer_node: None,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		(publisher, log)
	}

	/// Subscribe to `broadcast`'s `track` at the subscriber `priority`, resolving the track
	/// with `info`, until the subscription runs.
	async fn subscribe_at(
		publisher: &Publisher,
		dynamic: &mut broadcast::Requests,
		broadcast: &'static str,
		track: &'static str,
		priority: i8,
		info: track::Info,
	) -> (RequestServe<SubscribeServe>, track::Producer) {
		let version = Version::Lite07;
		let msg = lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::new(broadcast).unwrap(),
			track: track.into(),
			priority,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None).with_policy(lite::Policy {
				priority,
				order: crate::track::Order::Descending,
			})],
			meta: false,
		};
		let mut script = Vec::new();
		msg.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
			.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
		assert!(!drive(&mut serve).await);
		let track = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap()
			.accept(info);
		assert!(!drive(&mut serve).await, "the subscription ended");
		assert!(
			matches!(serve.state, RequestState::Serve(SubscribeServe::Run(_))),
			"the subscription is not running"
		);
		(serve, track)
	}

	/// A subscription's send group ranks by the peer's subscriber priority first, and the
	/// publisher's track priority breaks a tie between two at one subscriber priority.
	#[kio::test]
	async fn send_group_ranks_by_the_subscriber_then_the_publisher() {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("a", crate::origin::RouteOptions::hidden()).unwrap();
		let mut dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();
		let (publisher, log) = grouped_publisher(origin.consume());

		let video = track::Info::timed().with_priority(60);
		let audio = track::Info::timed().with_priority(80);
		let _video = subscribe_at(&publisher, &mut dynamic, "a", "video", 0, video).await;
		let _audio = subscribe_at(&publisher, &mut dynamic, "a", "audio", 0, audio).await;
		let _urgent = subscribe_at(&publisher, &mut dynamic, "a", "chat", 1, track::Info::timed()).await;

		let groups = log.groups();
		assert_eq!(groups.len(), 3);
		assert!(groups[1].1 > groups[0].1, "the publisher's priority breaks the tie");
		assert!(groups[2].1 > groups[1].1, "the subscriber's priority dominates");
	}
}
