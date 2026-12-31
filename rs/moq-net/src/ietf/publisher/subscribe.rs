use super::*;

/// A broadcast whose route table is watched for changes in what we advertise: the
/// namespace becoming (un)advertisable, or its path or cost moving.
pub(super) struct Watched {
	/// The route last announced for this namespace, as the origin delivered it.
	pub(in crate::ietf::publisher) route: crate::origin::RouteInfo,
	/// The advertisement last buffered for this namespace, or [`Advert::None`] while
	/// filtered. A different selection needs another message once this one is answered.
	pub(in crate::ietf::publisher) sent: Advert,
	/// The peer should hold this namespace but does not: it refused the request, or we
	/// could not get a stream to make it on. Nothing about that clears on its own, so the
	/// loop comes back to it on a timer.
	pub(in crate::ietf::publisher) deferred: bool,
	/// What the peer's refusal said about coming back, which outranks that timer.
	pub(in crate::ietf::publisher) refused: Refused,
	/// How long to stay away the next time the peer ends this advertisement while idle.
	pub(in crate::ietf::publisher) lapse: Duration,
	/// How long to stay away the next time the peer refuses this namespace with a retry
	/// interval of 0.
	pub(in crate::ietf::publisher) reoffer: Duration,
}

/// What a refusal said about re-offering the namespace.
///
/// A peer answers a request it declines with a retry interval ({{moqt}} REQUEST_ERROR),
/// and ignoring it is how a permanent refusal (unauthorized, uninterested) turns into a
/// request every few seconds for the life of the session. An interval of 0 asks not to be
/// offered the namespace again, but a peer has nothing else to say when it only cannot take
/// it now, so that one reads as a long wait of our own rather than forever
/// ([`Watched::declined`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Refused {
	/// Never refused, or refused on a draft whose error carries no interval, so our own
	/// backoff is the only guidance there is.
	#[default]
	No,
	/// Refused with a minimum wait before re-offering.
	Until(crate::clock::Instant),
	/// Refused with an interval past the clock's range: there is no coming back to wait for.
	Never,
}

impl Refused {
	/// Whether a fresh offer may go out now.
	///
	/// The single gate, consulted on every reconciliation rather than only on the retry
	/// sweep: a route change re-prices an advertisement but does not excuse us from a
	/// wait the peer asked for, nor make a refused namespace a different one.
	pub(in crate::ietf::publisher) fn offerable(&self, now: crate::clock::Instant) -> bool {
		match self {
			Self::No => true,
			Self::Until(at) => now >= *at,
			Self::Never => false,
		}
	}

	/// When a fresh offer may go out, or `None` if never.
	pub(in crate::ietf::publisher) fn offerable_at(&self, now: crate::clock::Instant) -> Option<crate::clock::Instant> {
		match self {
			Self::No => Some(now),
			Self::Until(at) => Some(*at),
			Self::Never => None,
		}
	}

	/// Whether the loop should keep coming back at all. Only a refusal past the clock's
	/// range ends it; a wait still has to arm the timer that counts it out.
	pub(in crate::ietf::publisher) fn pending(&self) -> bool {
		*self != Self::Never
	}
}

impl Watched {
	pub(in crate::ietf::publisher) fn new(route: crate::origin::RouteInfo) -> Self {
		Self {
			route,
			sent: Advert::None,
			deferred: false,
			refused: Refused::No,
			lapse: RETRY_BASE,
			reoffer: REOFFER_BASE,
		}
	}

	/// The peer ended an advertisement it had accepted. The wait doubles each time, so a
	/// peer that ends every one it accepts sees them on a backoff rather than in a loop.
	pub(in crate::ietf::publisher) fn lapsed(&mut self, now: crate::clock::Instant) -> Refused {
		let wait = self.lapse;
		self.lapse = (wait * 2).min(RETRY_MAX);
		Refused::Until(now.saturating_add(wait))
	}

	/// The peer refused the namespace, naming a retry interval in milliseconds.
	///
	/// 0 asks not to be offered it again. That is also all a relay can say when another
	/// session still holds the name, as the old one does for a moment when a publisher moves
	/// between sessions, and it sends nothing when the name frees up. Read as forever, the
	/// name is then published by nobody for the rest of the session. So the offer comes
	/// back, on a wait that doubles up to [`REOFFER_MAX`]: a peer that could not take the
	/// name yet is asked again soon, one that never wants it once a minute. An interval past
	/// the clock's range has no coming back.
	pub(in crate::ietf::publisher) fn declined(&mut self, retry_interval: u64, now: crate::clock::Instant) -> Refused {
		match retry_interval {
			0 => {
				let wait = self.reoffer;
				self.reoffer = (wait * 2).min(REOFFER_MAX);
				Refused::Until(now.saturating_add(wait))
			}
			ms => now
				.checked_add(Duration::from_millis(ms))
				.map_or(Refused::Never, Refused::Until),
		}
	}
}

/// What to advertise to this peer for one broadcast.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Advert {
	/// Nothing: every route loops through the peer or us, or none is announced.
	#[default]
	None,
	/// The namespace, with its hop path and accumulated cost when MoQ Cluster is negotiated.
	Some(ietf::AdvertParams),
}

impl Advert {
	/// Whether the peer should hold this namespace at all.
	pub(in crate::ietf::publisher) fn wanted(&self) -> bool {
		!matches!(self, Self::None)
	}

	/// Whether replacing `held` with this would change the original publisher, the first
	/// HOP_PATH entry. moq-cluster-01 receivers close the session over an update that does,
	/// so the namespace is withdrawn and advertised again instead.
	pub(in crate::ietf::publisher) fn reroots(&self, held: &Self) -> bool {
		let first = |advert: &Self| match advert {
			Self::Some(ietf::AdvertParams { cluster: Some(cluster) }) => cluster.hops.hops().iter().next().copied(),
			_ => None,
		};
		matches!((first(self), first(held)), (Some(next), Some(held)) if next != held)
	}

	/// The parameters to put on the wire, as the message structs carry them.
	pub(in crate::ietf::publisher) fn params(&self) -> ietf::AdvertParams {
		match self {
			Self::Some(params) => params.clone(),
			Self::None => Default::default(),
		}
	}
}

/// How long to wait for a stream to advertise one namespace on.
///
/// Only reached when the peer has granted no more, which on this path means it is holding
/// every advertisement we already sent. Long enough that a merely slow peer is not given
/// up on, short enough that the loop resumes and can retire something.
pub(super) const ADVERTISE_TIMEOUT: Duration = Duration::from_secs(5);

/// First wait before re-offering a namespace we could not get up.
pub(super) const RETRY_BASE: Duration = Duration::from_millis(100);

/// Ceiling on that wait. The loop retries for the life of the session, so it must settle
/// into a slow poll rather than a spin.
pub(super) const RETRY_MAX: Duration = Duration::from_secs(5);

/// First wait before offering again a namespace the peer refused with a retry interval of 0.
/// The peer asked not to be asked, so this is far slower than [`RETRY_BASE`], yet short
/// enough that a name another session was letting go of is taken up within the handover.
pub(super) const REOFFER_BASE: Duration = Duration::from_secs(5);

/// Ceiling on that wait: a peer that never wants the namespace hears of it once a minute.
pub(super) const REOFFER_MAX: Duration = Duration::from_secs(60);

/// Spread a retry over half its window, so every namespace on a busy relay does not come
/// back at the same instant.
pub(super) fn jitter(delay: Duration) -> Duration {
	use rand::RngExt;
	delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0)
}

/// Where one announce loop's advertisements go.
pub(super) enum Target {
	/// Inline NAMESPACE entries on the SUBSCRIBE_NAMESPACE stream that asked for them.
	// Boxed, so the request-per-advertisement loop doesn't carry a stream's worth of padding.
	Inline(Box<Stream<Transport, Version>>),
	/// Each advertisement on its own unsolicited PUBLISH_NAMESPACE request.
	Requests,
}

impl Target {
	/// The SUBSCRIBE_NAMESPACE stream this loop answers, if any.
	pub(in crate::ietf::publisher) fn stream(&mut self) -> Option<&mut Stream<Transport, Version>> {
		match self {
			Self::Inline(stream) => Some(stream.as_mut()),
			Self::Requests => None,
		}
	}

	pub(in crate::ietf::publisher) fn poll_event(
		&mut self,
		finished: &mut bool,
		version: Version,
		waiter: &kio::Waiter,
	) -> Poll<NamespaceEvent> {
		use super::request_stream::{NamespaceUpdate, Next};

		let Some(stream) = self.stream() else {
			return Poll::Pending;
		};
		// A peer may send any number of GOAWAYs, so skipping them must not hold the task.
		let mut budget = kio::coop::Budget::new(32);
		while !*finished {
			match stream.reader.poll_decode_maybe::<Next<NamespaceUpdate>>(waiter) {
				Poll::Ready(Ok(Some(Next::Message(update)))) => return Poll::Ready(NamespaceEvent::Request(update)),
				// A yield still falls through to the writer's terminal check below.
				Poll::Ready(Ok(Some(Next::GoAway))) if budget.poll_yield(waiter).is_pending() => break,
				Poll::Ready(Ok(Some(Next::GoAway))) => {}
				Poll::Ready(Ok(None)) if !super::request_stream::fin_cancels(version) => *finished = true,
				Poll::Ready(Ok(None)) => return Poll::Ready(NamespaceEvent::Closed(Ok(()))),
				Poll::Ready(Err(err)) => return Poll::Ready(NamespaceEvent::Closed(Err(err))),
				Poll::Pending => break,
			}
		}
		stream.writer.poll_closed(waiter).map(NamespaceEvent::Closed)
	}
}

/// One announce loop's state: where its advertisements go, and what the peer holds.
pub(super) struct Namespaces {
	/// What the peer declared in its SETUP, which decides what an advertisement carries.
	pub(in crate::ietf::publisher) peer: cluster::Peer,
	pub(in crate::ietf::publisher) target: Target,
	/// Every announced broadcast under this loop's prefix.
	pub(in crate::ietf::publisher) watched: HashMap<crate::Path, Watched>,
	/// The open PUBLISH_NAMESPACE request carrying each advertised namespace. Empty when
	/// the entries ride a SUBSCRIBE_NAMESPACE stream inline.
	pub(in crate::ietf::publisher) requests: HashMap<crate::Path, NamespaceRequest>,
	/// Requests with an update to send, in the order they asked for a request ID. Each
	/// waits for credit beside the loop's other work and computes its update when it gets
	/// one, so a later change supersedes an earlier one that is still waiting.
	pub(in crate::ietf::publisher) updates: VecDeque<crate::Path>,
	/// Advertisements and updates in flight, each answered on its own stream, by when each
	/// gives up. Sent in order with one timeout, so the front is the earliest; an entry
	/// whose request moved on is skipped when it reaches the front.
	pub(in crate::ietf::publisher) inflight: VecDeque<(crate::clock::Instant, crate::Path)>,
	/// Requests whose stream woke the loop, so a wake polls those rather than every
	/// update in flight.
	pub(in crate::ietf::publisher) woken: Arc<Woken>,
	/// What we may advertise: our grant and the ceiling on the peer.
	pub(in crate::ietf::publisher) permit: crate::auth::Permit,
	/// The dispatcher-owned gate for a solicited namespace request.
	pub(in crate::ietf::publisher) gate: Option<crate::auth::Gate>,
	/// The auth epoch last applied to `permit`.
	pub(in crate::ietf::publisher) epoch: u64,
	/// Whether this discovery cursor includes hidden namespaces.
	pub(in crate::ietf::publisher) hidden: bool,
}

impl Namespaces {
	pub(in crate::ietf::publisher) fn new(peer: cluster::Peer, target: Target) -> Self {
		Self {
			peer,
			target,
			watched: HashMap::new(),
			requests: HashMap::new(),
			updates: VecDeque::new(),
			inflight: VecDeque::new(),
			woken: Default::default(),
			permit: Default::default(),
			gate: None,
			epoch: 0,
			hidden: false,
		}
	}

	/// What the peer negotiated for an advertisement's parameters.
	pub(in crate::ietf::publisher) fn negotiated(&self) -> ietf::Negotiated {
		ietf::Negotiated {
			cluster: self.peer.negotiated(),
		}
	}

	/// Whether we may advertise `path`. An unknown grant allows everything.
	pub(in crate::ietf::publisher) fn permitted(&self, path: &crate::Path) -> bool {
		self.permit.matches(path.as_str())
	}
}

/// How a subscription's serve loop ended, short of the peer cancelling it.
#[derive(Debug)]
pub(super) enum Served {
	/// The track and any fill finished, or serving ended with this error.
	Track(Result<(), Error>),
	/// An update could not be applied, its parameters unsupported (draft-18 section 10.9.1).
	/// The update was already answered, and PUBLISH_DONE says UPDATE_FAILED.
	UpdateFailed(Error),
	/// FORWARD=0 paused the subscription, which stays established. True when an update set
	/// it and is not answered yet, false when a SUBSCRIBE started paused.
	Paused(bool),
}

/// What reading a subscriber's next message on its request stream found.
pub(super) enum UpdateRead {
	/// A REQUEST_UPDATE, already decoded.
	Update(super::request_stream::Update),
	/// The subscriber cancelled.
	Cancelled,
	/// Reading failed, such as on a malformed message or a Request ID we never granted. A
	/// protocol violation already closed the session.
	Failed(Error),
}

/// How an admitted subscription came out of serving.
pub(super) enum Subscribed {
	/// It never started, refused with this reason and error before SUBSCRIBE_OK, and the
	/// Retry Interval an upstream refusal asked for.
	Refused(String, Error, Option<Duration>),
	/// The subscriber withdrew it, or the session closed, before SUBSCRIBE_OK.
	Withdrawn,
	/// It was served, and opened this many group streams.
	Served(Served, u64),
}

impl Served {
	/// The PUBLISH_DONE status and reason this end reports on `version`.
	// scan:allow(error-branch, wire): map subscription outcomes to PUBLISH_DONE wire status
	pub(in crate::ietf::publisher) fn status(&self, version: Version) -> (ietf::PublishDoneStatus, &'static str) {
		match self {
			Self::Track(Ok(())) => (ietf::PublishDoneStatus::TrackEnded, "track ended"),
			Self::Track(Err(
				Error::Session(crate::SessionError::Unauthorized) | Error::Stream(StreamError::Unauthorized),
			)) => (ietf::PublishDoneStatus::Unauthorized, "not granted"),
			// Draft-23 registers EXPIRED_AUTH_TOKEN for this. Before it PUBLISH_DONE registers
			// no token expiry, and its EXPIRED means the subscription's own lifetime ran out,
			// so an expired token is reported as no longer granted.
			Self::Track(Err(err)) if super::error::token_expired(err) => {
				(ietf::PublishDoneStatus::token_expired(version), "token expired")
			}
			// The code its group streams reset with, so a relay passes a malformed upstream on
			// rather than hiding it behind INTERNAL_ERROR.
			Self::Track(Err(err)) if crate::StreamError::from(err) == crate::StreamError::MalformedTrack => {
				(ietf::PublishDoneStatus::MalformedTrack, "malformed track")
			}
			Self::Track(Err(_)) => (ietf::PublishDoneStatus::InternalError, "internal error"),
			Self::UpdateFailed(_) => (ietf::PublishDoneStatus::UpdateFailed, "update failed"),
			// Pausing ends no subscription, so nothing reports it.
			Self::Paused(_) => (ietf::PublishDoneStatus::InternalError, "paused"),
		}
	}
}

/// What woke an announce-forwarding loop.
pub(super) enum NamespaceEvent {
	/// The session or stream ended, with the result to surface.
	Closed(Result<(), Error>),
	/// A requester changes the namespace prefix.
	Request(super::request_stream::NamespaceUpdate),
	/// An origin-level route (un)announce: whether it is active and whether it
	/// restarts, `None` once the announce stream ends.
	Update(Option<(crate::announce::Announce, bool, bool)>),
	/// The retry sleep fired: re-offer whatever the peer should be holding and isn't.
	Retry,
	/// Our grant or the ceiling changed: re-check every namespace against it.
	Regrant(crate::auth::Permit),
	/// The queued update at the front got this request ID.
	Renew(RequestId),
	/// What came back for an advertisement or update in flight.
	Answered(crate::Path, Result<Answer, Error>),
}

/// What came back for a PUBLISH_NAMESPACE or an update in flight.
pub(super) enum Answer {
	/// The peer's REQUEST_OK or REQUEST_ERROR.
	Message(super::request_stream::Framed),
	/// The peer ended the request instead, which cancels it.
	Ended,
	/// Nothing before its deadline.
	Late,
}

/// The requests whose stream woke an announce loop since it last looked.
#[derive(Default)]
pub(super) struct Woken {
	pub(in crate::ietf::publisher) suffixes: std::sync::Mutex<Vec<crate::Path>>,
	/// The loop, woken in turn.
	pub(in crate::ietf::publisher) owner: std::sync::Mutex<Option<std::task::Waker>>,
}

impl Woken {
	/// A waker that marks `suffix` woken.
	pub(in crate::ietf::publisher) fn waker(self: &Arc<Self>, suffix: crate::Path) -> std::task::Waker {
		std::task::Waker::from(Arc::new(RequestWaker {
			woken: self.clone(),
			suffix,
		}))
	}
}

pub(super) struct RequestWaker {
	pub(in crate::ietf::publisher) woken: Arc<Woken>,
	pub(in crate::ietf::publisher) suffix: crate::Path,
}

impl std::task::Wake for RequestWaker {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref()
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.woken.suffixes.lock().unwrap().push(self.suffix.clone());
		if let Some(owner) = &*self.woken.owner.lock().unwrap() {
			owner.wake_by_ref();
		}
	}
}

pub(in crate::ietf) struct PublisherConfig {
	/// The runtime that arms the advertise, retry, and linger timers.
	pub runtime: crate::clock::Deadlines,
	pub session: Transport,
	/// The origin we read local broadcasts from. Traffic stats are attributed
	/// through this handle: tag it with [`origin::Consumer::with_stats`] first.
	pub origin: origin::Consumer,
	pub control: Control,
	/// The identity assigned to the peer (a fresh per-session id, or one the caller
	/// pinned with `with_peer_node`), used when the peer declares none itself.
	pub peer_node: crate::NodeId,
	/// What the peer declares in its SETUP, filled when that stream is read.
	pub peer_setup: peer::PeerSetup,
	pub version: Version,
	/// Our grant, which bounds what we advertise and serve.
	pub auth: crate::auth::Link,
	/// Shared with the driver, which drains once every advertisement is withdrawn.
	pub withdrawal: crate::session::Withdrawal,
	/// Shared with the driver, which drains once no dispatched serve owes the peer data.
	pub owed: Arc<AtomicUsize>,
	/// Counts the subscriptions the peer holds, for the session's subscriptions peak.
	pub subscriptions: crate::session::Slots,
}

#[cfg(test)]
impl PublisherConfig {
	/// An accepted session on the simulated clock, whose peer declared nothing and whose
	/// grant is unrestricted. Override a field to test it.
	pub fn test(session: Transport, origin: origin::Consumer, version: Version) -> Self {
		Self {
			runtime: crate::clock::sim(),
			session,
			origin,
			control: Control::new(false),
			peer_node: crate::NodeId::TEST_PEER,
			peer_setup: peer::PeerSetup::declared(peer::Peer::default()),
			version,
			auth: crate::auth::Link::ietf(),
			withdrawal: Default::default(),
			owed: Default::default(),
			subscriptions: Default::default(),
		}
	}
}

#[derive(Clone)]
pub(in crate::ietf) struct Publisher {
	pub(in crate::ietf::publisher) withdrawal: crate::session::Withdrawal,
	// Arms the advertise, retry, and linger timers.
	pub(in crate::ietf::publisher) runtime: crate::clock::Deadlines,
	pub(in crate::ietf::publisher) session: Transport,
	// Traffic stats are attributed through this tagged origin handle.
	pub(in crate::ietf::publisher) origin: origin::Consumer,
	pub(in crate::ietf) control: Control,
	// Our own Hop ID, stamped onto every advertisement we forward. Taken from the
	// origin we consume so it matches the local relay identity across every session,
	// which is what makes cross-session loop detection work.
	pub(in crate::ietf::publisher) self_origin: crate::Hop,
	// The identity assigned to the peer (a fresh per-session id, or one the caller
	// pinned with `with_peer_node`), used when the peer declares
	// none itself. A peer that negotiates the MoQ Cluster extension declares its own,
	// which wins unless it withheld it as the reserved 0.
	pub(in crate::ietf::publisher) peer_node: crate::NodeId,
	// What the peer declared in its SETUP, filled when that stream is read.
	pub(in crate::ietf::publisher) peer_setup: peer::PeerSetup,
	// Shared across request handlers; None marks a dispatched subscription still resolving.
	pub(in crate::ietf::publisher) joins: kio::Shared<HashMap<RequestId, Option<Joined<GroupOf<Transport>>>>>,
	pub(in crate::ietf::publisher) version: Version,
	// Our grant: only what it lets us publish is advertised and served, and a
	// shrink withdraws what it no longer covers.
	pub(in crate::ietf::publisher) auth: crate::auth::Link,
	// Dispatched finite serves, including those not yet polled.
	pub(in crate::ietf::publisher) owed: Arc<AtomicUsize>,
	// Subscriptions the peer holds, PUBLISHes for its listings included, counted for the peak.
	pub(in crate::ietf::publisher) subscriptions: crate::session::Slots,
	// The SUBSCRIBE_NAMESPACEs the peer holds, up to `session::MAX_DISCOVERY_STREAMS`.
	pub(in crate::ietf::publisher) discoveries: crate::session::Slots,
	// The announce cursors those share.
	pub(in crate::ietf) feeds: origin::Feeds,
	// Ranks every subscription's group streams against each other for the transport.
	pub(in crate::ietf::publisher) priority: PriorityQueue,
}

/// Authorization selected by dispatch: a standalone path or a live parent subscription.
pub(super) enum FetchGate {
	Standalone(origin::Admission),
	Joining { id: RequestId, auth: crate::auth::Link },
}

/// A dispatched SUBSCRIBE or FETCH serve, counted until dropped.
pub(super) struct Serve {
	pub(in crate::ietf) owed: Arc<AtomicUsize>,
	pub(in crate::ietf::publisher) _working: crate::session::Working,
}

impl Drop for Serve {
	fn drop(&mut self) {
		self.owed.fetch_sub(1, Ordering::Relaxed);
	}
}

/// The snapshot a joining FETCH inherits from its subscription.
#[derive(Clone)]
#[expect(
	clippy::large_enum_variant,
	reason = "one per live subscription, and the small variants refuse at once; an allow, since the size gap varies by feature set"
)]
pub(super) enum Joined<G> {
	/// This subscription's filter is not supported by the joining FETCH handler.
	Unsupported,
	/// No objects existed when the subscription started.
	Empty,
	/// The prefix ending immediately after the saved Largest Object.
	Group {
		end: Location,
		cache: track::Consumer,
		/// Keep the advertised head readable even if the producer drops before PUBLISH_DONE.
		head: Option<group::Consumer>,
		/// The subscription's original selection, including its source grant.
		namespace: crate::auth::Publication,
		/// The subscription's ranking, which the fetch joins.
		ranking: Ranking<G>,
	},
}

/// One subscription's entry in [`Publisher::joins`], removed when the subscription ends, or
/// for a track that ended cleanly, once its [`Retain`] lets go.
///
/// A fetch that arrives afterwards then finds nothing and is refused, rather than being
/// answered from a group that is no longer the edge of anything.
pub(super) struct Join<G> {
	pub(in crate::ietf::publisher) joins: kio::Shared<HashMap<RequestId, Option<Joined<G>>>>,
	pub(in crate::ietf::publisher) request_id: RequestId,
}

impl<G> Join<G> {
	/// Whether a joining FETCH would be answered from this entry rather than refused.
	pub(in crate::ietf::publisher) fn answers(&self) -> bool {
		matches!(
			self.joins.read().get(&self.request_id),
			Some(Some(Joined::Group { .. }))
		)
	}
}

/// A cleanly finished draft-18 subscription's join, kept past PUBLISH_DONE.
///
/// The subscriber sends its joining FETCH once SUBSCRIBE_OK arrives, so on a track that ends
/// within about an RTT of it the FETCH reaches us after PUBLISH_DONE, and would lose the
/// Largest group's head. The entry holds the track's cache, which a peer controls, so it is
/// bounded by the request: kept until the subscriber closes its side (ours holds it open until
/// the FETCH's head lands or its settle grace ends), and no longer than what authorized the
/// subscription, since a late FETCH reads the cache on that authority. The open request still takes its stream
/// credit and subscription slot meanwhile.
pub(super) struct Retain {
	pub(in crate::ietf::publisher) _join: Join<GroupOf<Transport>>,
	pub(in crate::ietf::publisher) gate: crate::auth::Gate,
	pub(in crate::ietf::publisher) _slot: crate::auth::Hold,
}

impl Retain {
	/// Ready once what authorized the subscription no longer covers it.
	pub(in crate::ietf::publisher) fn poll_lapsed(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.gate.poll_denied(waiter)
	}
}

impl<G> Drop for Join<G> {
	fn drop(&mut self) {
		self.joins.lock().remove(&self.request_id);
	}
}

/// Serves a SUBSCRIBE on its bidi stream, from the checks on its first poll to the last
/// message the request carries.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
pub(super) enum SubscribeServe {
	/// The request holds its stream: from its checks to the subscription's end.
	Open {
		request: SubscribeRequest,
		state: SubscribeState,
	},
	/// Deliver a buffered REQUEST_ERROR without holding the selection or join.
	Refuse(super::request_stream::Reject),
	/// A withdrawn request keeps its stream credit until verification stops.
	Release {
		publisher: Publisher,
		credit: kio::Producer<()>,
		_stream: Stream<Transport, Version>,
	},
	/// Ending the subscription with PUBLISH_DONE, which closes the request.
	PublishDone {
		publisher: Publisher,
		credit: kio::Producer<()>,
		done: WritePublishDone,
	},
	Done,
}

/// What a SUBSCRIBE holds whichever step it is at, until PUBLISH_DONE takes its stream.
pub(super) struct SubscribeRequest {
	pub(in crate::ietf::publisher) publisher: Publisher,
	pub(in crate::ietf::publisher) stream: Stream<Transport, Version>,
	/// Its serving parameters follow the updates applied while paused.
	pub(in crate::ietf::publisher) msg: ietf::Subscribe<'static>,
	pub(in crate::ietf::publisher) gate: origin::Admission,
	/// Registered at dispatch, before either request task can be polled.
	pub(in crate::ietf::publisher) join: Option<Join<GroupOf<Transport>>>,
	/// Held for the life of the subscription, and by the verification of a token it waits
	/// on, even past a cancel. The request keeps its stream, and so its stream credit or
	/// request window slot, until both let go, so a peer cancelling and resubscribing cannot
	/// leave more verifications in flight than its credit admits.
	pub(in crate::ietf::publisher) credit: kio::Producer<()>,
	pub(in crate::ietf::publisher) request_finished: bool,
	pub(in crate::ietf::publisher) messages: super::request_stream::Messages,
	/// The group stream count once SUBSCRIBE_OK is buffered, which decides how a request
	/// whose authority ends is told.
	pub(in crate::ietf::publisher) acked: Option<Arc<AtomicU64>>,
	/// Set once the track ran to its end, which is all that leaves a join worth keeping.
	pub(in crate::ietf::publisher) track_ended: bool,
}

/// A cleanly finished subscription's join, with the subscription slot it keeps holding
/// past PUBLISH_DONE; see [`Retain`].
pub(super) type Kept = (Join<GroupOf<Transport>>, crate::auth::Hold);

/// How a subscription ends with PUBLISH_DONE: what `served` reports, after `streams` group
/// streams, keeping the join when `kept`.
pub(super) struct Finished {
	pub(in crate::ietf::publisher) served: Served,
	pub(in crate::ietf::publisher) streams: u64,
	pub(in crate::ietf::publisher) kept: Option<Kept>,
}

/// Where a step of an open SUBSCRIBE leaves it.
pub(super) enum Next {
	Step(SubscribeState),
	End(SubscribeEnd),
}

pub(super) enum SubscribeEnd {
	Refuse,
	Release,
	PublishDone(Finished),
}

pub(super) enum SubscribeState {
	/// Not polled yet: the request's checks run on its first poll.
	Start,
	/// Verifying the request's AUTHORIZATION TOKEN, a session token whose grant joins the
	/// scope, holding the subscription's slot with the credit.
	Verify {
		verdict: crate::auth::RequestVerdict,
		slot: crate::auth::Hold,
	},
	Select {
		slot: crate::auth::Hold,
		verified: Option<Result<crate::auth::Grant, crate::auth::Refusal>>,
	},
	/// Admitted, serving under its authority.
	Serve {
		serving: Box<Serving>,
		slot: crate::auth::Hold,
	},
	/// Over, or between two steps.
	Done,
}

impl SubscribeServe {
	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, SubscribeServe::Done) {
				SubscribeServe::Open { mut request, mut state } => match request.poll(waiter, &mut state) {
					Poll::Ready(Ok(SubscribeEnd::PublishDone(finished))) => {
						tracing::debug!(id = %request.msg.request_id, streams = finished.streams, "subscribe finished");
						request.publish_done(finished)
					}
					Poll::Ready(Ok(SubscribeEnd::Refuse)) => {
						tracing::debug!(id = %request.msg.request_id, "subscribe refused");
						SubscribeServe::Refuse(super::request_stream::Reject::buffered(request.stream, Ok(())))
					}
					Poll::Ready(Ok(SubscribeEnd::Release)) => {
						tracing::debug!(id = %request.msg.request_id, "subscribe withdrawn");
						SubscribeServe::Release {
							publisher: request.publisher,
							credit: request.credit,
							_stream: request.stream,
						}
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = SubscribeServe::Open { request, state };
						return Poll::Pending;
					}
				},
				SubscribeServe::Refuse(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = SubscribeServe::Refuse(reject);
					}
					return res;
				}
				SubscribeServe::Release {
					publisher,
					credit,
					_stream,
				} => {
					if publisher.poll_released(waiter, &credit).is_pending() {
						*self = SubscribeServe::Release {
							publisher,
							credit,
							_stream,
						};
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				SubscribeServe::PublishDone {
					publisher,
					credit,
					mut done,
				} => {
					let res = done.poll(waiter, &publisher, &credit);
					if res.is_pending() {
						*self = SubscribeServe::PublishDone {
							publisher,
							credit,
							done,
						};
					}
					return res;
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				SubscribeServe::Done => panic!("polled after it resolved"),
			};
		}
	}
}

impl SubscribeRequest {
	/// Stop holding the admission as soon as only stream teardown remains.
	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		state: &mut SubscribeState,
	) -> Poll<Result<SubscribeEnd, Error>> {
		loop {
			let next = match state {
				SubscribeState::Start => self.start()?,
				SubscribeState::Verify { verdict, .. } => {
					let fin_cancels = super::request_stream::fin_cancels(self.publisher.version);
					// The subscriber cancelling or the session closing withdraws the token.
					let verified = ready!(self.publisher.poll_until_withdrawn(
						&mut self.stream,
						fin_cancels,
						waiter,
						|waiter| verdict.poll_grant(waiter)
					));
					let SubscribeState::Verify { verdict, slot } = std::mem::replace(state, SubscribeState::Done)
					else {
						unreachable!("matched above");
					};
					drop(verdict);
					let Some(verified) = verified else {
						return Poll::Ready(Ok(SubscribeEnd::Release));
					};
					Next::Step(SubscribeState::Select {
						slot,
						verified: Some(verified),
					})
				}
				SubscribeState::Select { .. } => {
					let selected = ready!(self.publisher.poll_until_withdrawn(
						&mut self.stream,
						super::request_stream::fin_cancels(self.publisher.version),
						waiter,
						|waiter| self.gate.poll_select(waiter),
					));
					let SubscribeState::Select { slot, verified } = std::mem::replace(state, SubscribeState::Done)
					else {
						unreachable!()
					};
					let Some(selected) = selected else {
						return Poll::Ready(Ok(SubscribeEnd::Release));
					};
					let allowed = selected
						.map_err(crate::auth::Refusal::from)
						.and_then(|()| match verified {
							Some(answer) => self.gate.auth.admit(answer),
							None if self.gate.auth.allows() => Ok(()),
							None => Err(Error::Stream(StreamError::Unauthorized).into()),
						});
					match allowed {
						Ok(()) => Next::Step(self.admitted(slot)),
						Err(refusal) => self.refuse(&refusal.error, &refusal.reason, None)?,
					}
				}
				SubscribeState::Serve { serving, .. } => {
					// Polled first, so the request never acts on authority that already ended.
					let subscribed = match self.poll_ended(waiter) {
						Poll::Ready(refusal) => Err(refusal),
						Poll::Pending => Ok(ready!(serving.poll(waiter, self))),
					};
					let SubscribeState::Serve { serving, slot } = std::mem::replace(state, SubscribeState::Done) else {
						unreachable!("matched above");
					};
					// Dropping the serve releases what it holds upstream; only then is the peer told.
					drop(serving);
					self.served(subscribed, slot)?
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				SubscribeState::Done => panic!("polled after it resolved"),
			};
			match next {
				Next::Step(next) => *state = next,
				Next::End(end) => return Poll::Ready(Ok(end)),
			}
		}
	}

	/// End the subscription with PUBLISH_DONE, which takes the request's stream.
	pub(in crate::ietf::publisher) fn publish_done(self, finished: Finished) -> SubscribeServe {
		let Finished { served, streams, kept } = finished;
		let gate = self.gate.auth;
		let retain = kept.map(|(join, slot)| Retain {
			_join: join,
			gate,
			_slot: slot,
		});
		SubscribeServe::PublishDone {
			done: WritePublishDone::new(self.stream, self.publisher.version, served, streams, retain),
			publisher: self.publisher,
			credit: self.credit,
		}
	}
}

impl SubscribeRequest {
	/// Check the request before admitting it, refusing what it cannot have.
	pub(in crate::ietf::publisher) fn start(&mut self) -> Result<Next, Error> {
		let publisher = &self.publisher;
		let msg = &self.msg;
		if let Some(error) = super::namespace::refusal(&msg.track_namespace, publisher.version) {
			self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
			return Ok(Next::End(SubscribeEnd::Refuse));
		}
		// Logged beside the root rather than joined, so a namespace too long under it is
		// refused by the lookup, on this request alone.
		tracing::debug!(id = %msg.request_id, broadcast = %self.broadcast(), track = %msg.track_name, "subscribe started");

		// Serve only what our grant lets us publish, and stop once it no
		// longer does. Checked before resolving, so a denied request never reaches the
		// origin. Our own authorization of the peer (the scope) admits a request without a
		// token. An AUTHORIZATION TOKEN on the request goes to the application to verify, and
		// its grant joins the scope for every request (MoQ request-token as a session
		// credential); it only adds to the scope, so a request the scope already covers goes on
		// while it verifies. What the peer granted us bounds what we send either way, and never
		// stands in for our authorization of it.
		let gate = &self.gate.auth;
		let token = match &msg.authorization_token {
			Some(token)
				if publisher
					.auth
					.within_grant(crate::auth::Direction::Publish, msg.track_namespace.as_str())
					&& gate.token_decides() =>
			{
				Some(token.0.clone())
			}
			_ => None,
		};
		if token.is_none() && !self.gate.pending() && !gate.allows() {
			return self.refuse(&Error::Stream(StreamError::Unauthorized), "not granted", None);
		}
		// Legal requests we can't honor are refused one at a time, never by closing the
		// session. Serving a Range Filter unfiltered would deliver objects the subscriber
		// excluded.
		if msg.range_filters {
			self.stream.writer.buffer_message(
				ietf::RequestError::ID,
				&ietf::RequestError {
					error_code: request::INVALID_FILTER,
					reason_phrase: "Range Filters exceed MAX_FILTER_RANGES=0".into(),
					retry_interval: 0,
				},
			)?;
			return Ok(Next::End(SubscribeEnd::Refuse));
		}
		let slot: crate::auth::Hold = Arc::new((publisher.subscriptions.hold(), self.credit.consume()));
		// Every subscription is gated so it ends once what the peer granted us stops covering
		// it, or the scope does.
		Ok(
			match token.and_then(|token| gate.present(token, Some(slot.clone()), self.gate.pending())) {
				Some(verdict) => Next::Step(SubscribeState::Verify { verdict, slot }),
				None if self.gate.pending() => Next::Step(SubscribeState::Select { slot, verified: None }),
				None if gate.allows() => Next::Step(self.admitted(slot)),
				None => self.refuse(&Error::Stream(StreamError::Unauthorized), "not granted", None)?,
			},
		)
	}

	/// The broadcast the request names, for its logs.
	pub(in crate::ietf::publisher) fn broadcast(&self) -> crate::path::Rooted<'_> {
		crate::path::Rooted(self.publisher.origin.root(), &self.msg.track_namespace)
	}

	/// Serve the admitted request, which holds `slot` while it does.
	pub(in crate::ietf::publisher) fn admitted(&mut self, slot: crate::auth::Hold) -> SubscribeState {
		SubscribeState::Serve {
			serving: Box::new(Serving::new(&self.publisher, &self.msg)),
			slot,
		}
	}

	/// Refuse the request with `err`, delivering its REQUEST_ERROR next, as
	/// [`subscribe_refusal`] words it.
	pub(in crate::ietf::publisher) fn refuse(
		&mut self,
		err: &Error,
		reason: &str,
		retry: Option<Duration>,
	) -> Result<Next, Error> {
		let error = subscribe_refusal(err, reason, self.publisher.version, retry);
		self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		Ok(Next::End(SubscribeEnd::Refuse))
	}

	/// Ready once the subscription's authority ends: the gate on what the peer granted us and
	/// on the scope.
	pub(in crate::ietf::publisher) fn poll_ended(&mut self, waiter: &kio::Waiter) -> Poll<crate::auth::Refusal> {
		if self.gate.auth.poll_denied(waiter).is_ready() {
			tracing::info!(broadcast = %self.broadcast(), track = %self.msg.track_name, "subscription no longer authorized");
			return Poll::Ready(Error::Stream(StreamError::Unauthorized).into());
		}
		Poll::Pending
	}

	/// How the request ends once serving stopped, or why its authority ended first. `slot`
	/// is the subscription's, which only a kept join holds on to.
	pub(in crate::ietf::publisher) fn served(
		&mut self,
		subscribed: std::result::Result<Result<Subscribed, Error>, crate::auth::Refusal>,
		slot: crate::auth::Hold,
	) -> Result<Next, Error> {
		// A track that ended cleanly keeps what a joining FETCH needs (see [`Retain`]); any
		// other end drops the join, refusing a joining FETCH that has not answered yet.
		let kept = match (&subscribed, self.join.take()) {
			(Ok(Ok(Subscribed::Served(Served::Track(Ok(())), _))), Some(join))
				if self.track_ended && join.answers() =>
			{
				Some((join, slot))
			}
			_ => {
				// The subscription's demand is gone; only its credit may still wait on a
				// verification.
				drop(slot);
				None
			}
		};

		Ok(match subscribed {
			Ok(Ok(Subscribed::Served(served, streams))) => {
				Next::End(SubscribeEnd::PublishDone(Finished { served, streams, kept }))
			}
			Ok(Ok(Subscribed::Refused(reason, err, retry))) => self.refuse(track_failure(&err), &reason, retry)?,
			// Nobody is left to answer.
			Ok(Ok(Subscribed::Withdrawn)) => Next::End(SubscribeEnd::Release),
			Ok(Err(err)) => return Err(err),
			Err(refusal) => match &self.acked {
				Some(opened) => Next::End(SubscribeEnd::PublishDone(Finished {
					served: Served::Track(Err(refusal.error)),
					streams: opened.load(Ordering::Relaxed),
					kept,
				})),
				None => self.refuse(&refusal.error, &refusal.reason, None)?,
			},
		})
	}

	/// Mark the subscription for joining FETCHes from the boundary `serve` serves from, as its
	/// filter places it: the prefix ending right after `largest`, which `serve` then never
	/// serves itself. Older drafts save it on every resume, from the filter updates left.
	///
	/// The end is exclusive, and End Object 0 reads the whole group, which is that prefix
	/// when `largest` is the last Object ID a group can hold.
	pub(in crate::ietf::publisher) fn save_join(&self, largest: Option<Location>, serve: &mut TrackServe) {
		let Some(join) = &self.join else {
			return;
		};
		let joined = match (serve.filter, largest) {
			(Filter::NextObject, Some(largest)) => {
				serve.joined = Some(largest);
				// A lookup by name can resolve to nothing once the producer drops.
				let cache = serve.track.serving_copy();
				Joined::Group {
					end: Location {
						group: largest.group,
						object: largest.object.checked_add(1).unwrap_or(0),
					},
					head: cache.peek_group(largest.group),
					cache,
					namespace: self.gate.auth.publication(),
					ranking: serve.ranking.clone(),
				}
			}
			(Filter::NextObject, None) => Joined::Empty,
			_ => Joined::Unsupported,
		};
		join.joins.lock().insert(self.msg.request_id, Some(joined));
	}
}

/// Why subscribing to a track failed, with the Retry Interval an upstream refusal asked for.
pub(super) type Failed = track::Refusal;

/// An admitted SUBSCRIBE's serve, which ends however its authority does: dropping it
/// releases everything it holds upstream.
pub(super) struct Serving {
	pub(in crate::ietf::publisher) step: ServingStep,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one per subscription, boxed in its request; an allow, since the size gap varies by target"
)]
pub(super) enum ServingStep {
	/// Resolving the broadcast.
	Resolve(Resolve),
	/// Broadcast resolved; each phase carries the handles valid in that phase.
	Resolved(Resolved),
	Done,
}

/// A resolved broadcast and the subscription lifecycle running against it.
pub(super) struct Resolved {
	pub(in crate::ietf::publisher) broadcast: crate::broadcast::Consumer,
	pub(in crate::ietf::publisher) step: ResolvedStep,
}

#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one per subscription, boxed in its request; an allow, since the size gap varies by target"
)]
pub(super) enum ResolvedStep {
	/// Subscribing to the track (initial SUBSCRIBE or resuming after pause).
	Subscribe {
		track: Result<track::Consumer, crate::broadcast::Unserved>,
		subscribe: SubscribeTrack,
		datagrams: Option<crate::datagram::Consumer>,
		/// Why subscribing to the track failed.
		stream_error: Option<Failed>,
		resuming: bool,
	},
	/// Waiting on the peer's SETUP for whether SUBSCRIBE_OK's properties may compress.
	Properties {
		track: TrackServe,
		/// A fill reads the group cache through its own consumer, independent of the
		/// subscription's cursor.
		cache: track::Consumer,
		edge: LiveEdge,
	},
	/// Flushing SUBSCRIBE_OK, then starting the fill it promised, if any.
	SubscribeOk { track: TrackServe, fill: Option<Fill> },
	/// Forwarding. A resumed subscription holds the track it resubscribed to.
	Forward {
		track: TrackServe,
		run: RunSubscription,
		_track: Option<track::Consumer>,
	},
	/// Flushing the REQUEST_OK answering the update that paused the subscription.
	Pausing,
	/// Paused, answering updates until one resumes it.
	Paused(WaitResume),
	/// Flushing the error that fails the resuming update.
	ResumeFailed(Error),
	/// Flushing the REQUEST_OK answering the resuming update.
	Resumed { track: TrackServe, cache: track::Consumer },
	/// Sending the END_OF_TRACK a subscription that ran to the track's end still owes:
	/// PUBLISH_DONE carries no end location, so the marker is what tells the subscriber
	/// where the track ended. One cancelled while the marker waits for stream credit
	/// abandons it.
	EndOfTrack {
		track: TrackServe,
		served: Served,
		marker: EndOfTrack,
	},
}

impl Serving {
	pub(in crate::ietf::publisher) fn new(publisher: &Publisher, msg: &ietf::Subscribe<'_>) -> Self {
		let fin_cancels = super::request_stream::fin_cancels(publisher.version);
		Self {
			// We just received a subscribe for this exact namespace, so the peer must have
			// already seen the announcement. The immediate lookup resolves it at once, or
			// falls back to the route covering it (an `origin::Route`), if any.
			step: ServingStep::Resolve(Resolve::new(
				publisher.session.clone(),
				msg.track_namespace.clone(),
				fin_cancels,
			)),
		}
	}

	/// Stats (subscriptions, viewer refcount, groups/frames/bytes) are counted in the model,
	/// through the tagged `origin::Consumer` the broadcast resolves from.
	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		request: &mut SubscribeRequest,
	) -> Poll<Result<Subscribed, Error>> {
		// An upstream's refusal goes on with the Retry Interval it asked for, unless the
		// rendezvous answers in its place.
		let refused = |err: Error, rendezvous, resolved, retry| match rendezvous_error(&err, rendezvous, resolved) {
			Some(timeout) => Subscribed::Refused(err.to_string(), timeout, None),
			None => Subscribed::Refused(err.to_string(), err, retry),
		};
		let version = request.publisher.version;
		loop {
			let stream = &mut request.stream;
			match &mut self.step {
				ServingStep::Resolve(resolve) => {
					let broadcast =
						match ready!(resolve.poll(waiter, &request.publisher, stream, request.gate.selected())) {
							Ok(Some(broadcast)) => broadcast,
							// The reason is the origin's, not ours: a dynamic router refusing on
							// authorization or a drain says so, and only an unroutable path means the
							// broadcast is not here.
							Err(err) => return Poll::Ready(Ok(refused(err, request.msg.rendezvous, false, None))),
							Ok(None) => return Poll::Ready(Ok(Subscribed::Withdrawn)),
						};
					let datagrams = serving_datagrams(request, &broadcast);
					let track = broadcast.lookup(&request.msg.track_name, false);
					self.step = ServingStep::Resolved(Resolved {
						broadcast,
						step: ResolvedStep::Subscribe {
							track,
							subscribe: SubscribeTrack::new(),
							datagrams,
							stream_error: None,
							resuming: false,
						},
					});
				}
				ServingStep::Resolved(resolved) => match &mut resolved.step {
					ResolvedStep::Subscribe {
						track,
						subscribe,
						datagrams,
						stream_error,
						resuming,
					} => {
						let resuming = *resuming;
						let mut selected = if stream_error.is_some() {
							None
						} else {
							let result = match track {
								Ok(track) => subscribe
									.poll(waiter, &request.publisher, stream, track, &request.msg)
									.map(|res| res.map(|res| res.map(|(serve, edge)| (serve, edge, track.clone())))),
								Err(unserved) => Poll::Ready(Some(Err((*unserved).into()))),
							};
							match result {
								Poll::Ready(Some(Ok(found))) => Some(found),
								Poll::Ready(Some(Err(err))) => {
									// A relayed name's datagram track is asked for only once its stream
									// track is not found at a source that keeps the kinds apart, as a
									// lite-05/06 publisher does. A source that carries both kinds on one
									// subscription already refused both, and any other refusal stands.
									let broadcast = &resolved.broadcast;
									if !broadcast.has_local_datagrams() {
										*datagrams = None;
										if err.is_absent()
											&& broadcast.distinguishes_kinds()
											&& request.publisher.session.max_datagram_size() > 0
											&& let Ok(mut asked) = broadcast.datagrams(&request.msg.track_name)
										{
											asked.set_priority(super::priority::from_wire(
												request.msg.subscriber_priority,
											));
											*datagrams = Some(asked);
										}
									}
									*stream_error = Some(err);
									None
								}
								Poll::Ready(None) => {
									return Poll::Ready(Ok(if resuming {
										Subscribed::Served(Served::Track(Ok(())), request.opened())
									} else {
										Subscribed::Withdrawn
									}));
								}
								Poll::Pending => None,
							}
						};
						let broadcast = &resolved.broadcast;
						// A local name's datagram track answers once no producer serves its stream
						// track; a relayed one's only after the stream track was not found.
						let datagram_only = match broadcast.has_local_datagrams() {
							true => !broadcast.publishes_track(&request.msg.track_name),
							// Only a not-found stream track left a reader to answer with.
							false => stream_error.is_some(),
						};
						if !datagram_only && stream_error.is_some() {
							*datagrams = None;
						}
						if selected.is_none()
							&& datagram_only && let Some(dg) = datagrams.as_ref()
						{
							let fin_cancels = super::request_stream::fin_cancels(version);
							let info = request
								.publisher
								.poll_until_withdrawn(stream, fin_cancels, waiter, |waiter| dg.poll_info(waiter));
							match info {
								Poll::Ready(None) => {
									return Poll::Ready(Ok(if resuming {
										Subscribed::Served(Served::Track(Ok(())), request.opened())
									} else {
										Subscribed::Withdrawn
									}));
								}
								Poll::Ready(Some(Ok(info))) => {
									let producer = datagram_answer(&request.msg.track_name, &info);
									let cache = producer.consume();
									let mut serve = TrackServe::new(
										request.publisher.session.clone(),
										producer.subscribe(serving_subscription(request.msg.subscriber_priority)),
										request.msg.request_id,
										version,
										ServeRange::default(),
									);
									// Placed for the join alone: a datagram track has no Largest group.
									serve.filter = request.msg.filter;
									serve.datagram_track = Some(producer);
									selected = Some((serve, LiveEdge::default(), cache));
								}
								Poll::Ready(Some(Err(_))) => *datagrams = None,
								Poll::Pending => {}
							}
						}
						let Some((mut serve, edge, cache)) = selected else {
							if datagrams.is_none()
								&& let Some(refusal) = stream_error
							{
								let (err, retry) = (refusal.error().clone(), refusal.retry());
								if resuming {
									resolved.step = Self::resume_failed(request, err, retry)?;
									continue;
								}
								return Poll::Ready(Ok(refused(err, request.msg.rendezvous, true, retry)));
							}
							return Poll::Pending;
						};
						let datagrams = datagrams
							.take()
							.or_else(|| broadcast.datagrams_live(&request.msg.track_name));
						// A source that keeps the kinds apart carries a datagram beside a stream track
						// of its name only as another track, which this draft keys the same way, so
						// the stream track alone answers a name that has one.
						if let Some(datagrams) = datagrams
							&& (serve.datagram_track.is_some() || !broadcast.distinguishes_kinds())
						{
							// A datagram-only answer's reader is this subscription's own demand.
							let demand = broadcast.has_local_datagrams() || serve.datagram_track.is_some();
							serve = serve.with_datagrams(datagrams, demand);
						}
						if resuming {
							serve.opened = request.acked.clone().expect("acked before serving");
							Publisher::buffer_request_ok(&mut stream.writer, edge.largest)?;
							request.save_join(edge.largest, &mut serve);
							resolved.step = ResolvedStep::Resumed { track: serve, cache };
						} else {
							resolved.step = ResolvedStep::Properties {
								track: serve,
								cache,
								edge,
							};
						}
					}
					ResolvedStep::Properties { .. } => {
						let flate = ready!(request.publisher.peer_setup.poll_get(waiter)).flate;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step:
								ResolvedStep::Properties {
									track: mut serve,
									cache,
									edge,
								},
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						let properties =
							match track_properties(serve.track.info(), request.msg.properties_wanted, version, flate) {
								Ok(properties) => properties,
								Err(err) => return Poll::Ready(Ok(Subscribed::Refused(err.to_string(), err, None))),
							};
						request.save_join(edge.largest, &mut serve);

						// The fill (when one was requested) runs alongside on its own fetch stream;
						// its failures reset that stream and never touch the subscription. Every
						// subscription a resume makes counts toward the same PUBLISH_DONE.
						let fill = request
							.msg
							.fill
							.filter(|_| request.msg.forward && Filter::is_draft20(version))
							.map(|fill| Fill {
								run: RunFill::new(
									fill_range(fill, request.msg.filter, edge),
									cache,
									serve.ranking.request_id,
								),
								ranking: serve.ranking.clone(),
								opened: serve.opened.clone(),
							});

						// Buffered whole before its first wait, so however the subscription is
						// dropped from here, the request can still end on the wire.
						request.acked = Some(serve.opened.clone());
						let stream = &mut request.stream;
						stream.writer.buffer_message(
							ietf::SubscribeOk::ID,
							&ietf::SubscribeOk {
								track_alias: request.msg.request_id.0,
								// The subscription floor and FETCH/FILL cap use this same snapshot.
								largest: edge.largest,
								properties,
							},
						)?;
						self.step = ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::SubscribeOk { track: serve, fill },
						});
					}
					ResolvedStep::SubscribeOk { .. } => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::SubscribeOk { track, fill },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						match request.msg.forward {
							true => {
								self.step = ServingStep::Resolved(Resolved {
									broadcast,
									step: ResolvedStep::Forward {
										track,
										run: RunSubscription::new(fill),
										_track: None,
									},
								});
							}
							// Unstarted, the fill would still hold the track it serves from.
							false => {
								drop(fill);
								if let Some(subscribed) =
									self.forwarded(broadcast, track, request, Some(Served::Paused(false)))?
								{
									return Poll::Ready(Ok(subscribed));
								}
							}
						}
					}
					ResolvedStep::Forward { track, run, .. } => {
						let served = ready!(run.poll(
							waiter,
							&request.publisher,
							stream,
							track,
							&mut request.request_finished,
							&mut request.messages,
						));
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Forward { track, .. },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						if let Some(subscribed) = self.forwarded(broadcast, track, request, served)? {
							return Poll::Ready(Ok(subscribed));
						}
					}
					ResolvedStep::Pausing => {
						ready!(stream.writer.poll_flush(waiter))?;
						resolved.step = ResolvedStep::Paused(WaitResume::new());
					}
					ResolvedStep::Paused(paused) => {
						let resumed = ready!(paused.poll(
							waiter,
							&request.publisher,
							stream,
							&mut request.request_finished,
							&mut request.messages,
							&mut request.msg,
						));
						if let Err(served) = resumed {
							self.step = ServingStep::Done;
							let served = served.unwrap_or(Served::Track(Ok(())));
							return Poll::Ready(Ok(Subscribed::Served(served, request.opened())));
						}
						let broadcast = &resolved.broadcast;
						let datagrams = serving_datagrams(request, broadcast);
						let track = broadcast.lookup(&request.msg.track_name, false);
						resolved.step = ResolvedStep::Subscribe {
							track,
							subscribe: SubscribeTrack::new(),
							datagrams,
							stream_error: None,
							resuming: true,
						};
					}
					ResolvedStep::ResumeFailed(_) => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							step: ResolvedStep::ResumeFailed(err),
							..
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						return Poll::Ready(Ok(Subscribed::Served(Served::UpdateFailed(err), request.opened())));
					}
					ResolvedStep::Resumed { .. } => {
						ready!(stream.writer.poll_flush(waiter))?;
						let ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Resumed { track, cache },
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						self.step = ServingStep::Resolved(Resolved {
							broadcast,
							step: ResolvedStep::Forward {
								track,
								run: RunSubscription::new(None),
								_track: Some(cache),
							},
						});
					}
					ResolvedStep::EndOfTrack { track, marker, .. } => {
						let written = match marker.poll(waiter, track) {
							Poll::Ready(res) => res,
							Poll::Pending => {
								ready!(request.publisher.poll_ended_cancel(
									stream,
									&mut request.request_finished,
									&mut request.messages,
									waiter,
								));
								Err(Error::Stream(StreamError::Cancel))
							}
						};
						// A failure only costs the subscriber the early boundary.
						if let Err(err) = written {
							tracing::debug!(%err, id = %track.request_id, "end of track failed");
						}
						let ServingStep::Resolved(Resolved {
							step: ResolvedStep::EndOfTrack { track, served, .. },
							..
						}) = std::mem::replace(&mut self.step, ServingStep::Done)
						else {
							unreachable!("matched above");
						};
						return Poll::Ready(Ok(Self::ended(track, served)));
					}
				},
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				ServingStep::Done => panic!("polled after it resolved"),
			}
		}
	}

	/// Go on from forwarding, which ended as `served` says (`None` when cancelled): pause, or
	/// end the subscription.
	pub(in crate::ietf::publisher) fn forwarded(
		&mut self,
		broadcast: crate::broadcast::Consumer,
		mut serve: TrackServe,
		request: &mut SubscribeRequest,
		served: Option<Served>,
	) -> Result<Option<Subscribed>, Error> {
		// A pause drops the subscription, and its demand with it; a resume subscribes again
		// as a new SUBSCRIBE would, so nothing carries across but the request.
		if let Some(Served::Paused(answer)) = served {
			// What an update changed while forwarding outlives the pause.
			let applied = serve.track.subscription();
			let msg = &mut request.msg;
			msg.subscriber_priority = super::priority::to_wire(applied.policy().priority);
			msg.filter = serve.filter;
			serve.close_groups();
			request.publisher.pause_join(request.join.as_ref());
			drop(serve);
			let step = match answer {
				true => {
					let stream = &mut request.stream;
					Publisher::buffer_request_ok(&mut stream.writer, None)?;
					ResolvedStep::Pausing
				}
				false => ResolvedStep::Paused(WaitResume::new()),
			};
			self.step = ServingStep::Resolved(Resolved { broadcast, step });
			return Ok(None);
		}

		let completed = served.is_some();
		let served = served.unwrap_or(Served::Track(Ok(())));
		if completed && matches!(served, Served::Track(Ok(()))) {
			request.track_ended = true;
			if let Some(end) = serve.end() {
				self.step = ServingStep::Resolved(Resolved {
					broadcast,
					step: ResolvedStep::EndOfTrack {
						track: serve,
						served,
						marker: EndOfTrack::new(end),
					},
				});
				return Ok(None);
			}
		}
		Ok(Some(Self::ended(serve, served)))
	}

	/// Fail the update resuming the subscription with `err`, flushing its answer next. Its
	/// Retry Interval is `retry` when an upstream refusal asked for one.
	pub(in crate::ietf::publisher) fn resume_failed(
		request: &mut SubscribeRequest,
		err: Error,
		retry: Option<Duration>,
	) -> Result<ResolvedStep, Error> {
		let error = subscribe_refusal(track_failure(&err), "resume failed", request.publisher.version, retry);
		let stream = &mut request.stream;
		stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		Ok(ResolvedStep::ResumeFailed(err))
	}

	/// The subscription ended as `served` says.
	pub(in crate::ietf::publisher) fn ended(mut serve: TrackServe, served: Served) -> Subscribed {
		// PUBLISH_DONE must follow the close of every data stream. A subscription that
		// completed has drained its groups; one that ended early resets the rest here. The
		// fill stream closed when its [`RunSubscription`] dropped it.
		serve.close_groups();
		Subscribed::Served(served, serve.opened())
	}
}

impl SubscribeRequest {
	/// The group streams the subscription opened, counted since SUBSCRIBE_OK.
	pub(in crate::ietf::publisher) fn opened(&self) -> u64 {
		self.acked
			.as_ref()
			.expect("acked before serving")
			.load(Ordering::Relaxed)
	}
}

/// Subscribes to a track as a SUBSCRIBE asks, resolving its filter at the live edge, as a
/// SUBSCRIBE does and each resume of one does again. `None` once the subscriber withdraws
/// the request, since the producer may never answer.
pub(super) struct SubscribeTrack {
	state: SubscribeTrackState,
}

#[kio::machine(self.state: SubscribeTrackState)]
impl SubscribeTrack {
	pub(in crate::ietf::publisher) fn new() -> Self {
		Self {
			state: SubscribeTrackState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		track: &track::Consumer,
		msg: &ietf::Subscribe<'_>,
	) -> Poll<Option<Result<(TrackServe, LiveEdge), Failed>>> {
		let setup = wait!(Setup => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| publisher.peer_setup.poll_get(waiter),
		));
		let flate: bool = match setup {
			Some(declared) => declared.flate,
			None => return Poll::Ready(None),
		};
		// A live SUBSCRIBE's NEW_GROUP_REQUEST asks nothing more: subscribing is itself a join,
		// which the track's refresh ratio judges.
		let mut subscription: Subscription =
			serving_subscription(msg.subscriber_priority).ordered(msg.group_order.to_order());
		// A range that resolves without the live edge has a fixed start, which is no join:
		// bound the subscription before subscribing so the ratio never judges it. From the
		// start of its group, so a relay's copy holds the group's head for its other readers,
		// as a live join would; the resolved range trims below.
		let fixed: ServeRange = match filter_range(msg.filter, LiveEdge::default()) {
			Ok(fixed) => fixed,
			Err(err) => return Poll::Ready(Some(Err(err.into()))),
		};
		match fixed.start {
			Some(start) => ServeRange {
				start: Some(Location { object: 0, ..start }),
				..fixed
			}
			.apply(&mut subscription),
			// Every other filter starts at the live edge, which resolves below.
			None => LiveJoin::Latest.apply(&mut subscription),
		}

		// Subscribe before resolving the filter: on a routed broadcast the live edge only
		// becomes readable once the subscription's demand attaches a route, so the edge snapshot
		// has to come after. The resolved range is applied to the preference right below, before
		// anything is served.
		let subscribing: track::Subscribing = track.subscribe(subscription.clone()).into_inner();
		let answer = wait!(Subscribe => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| subscribing.poll_ok(waiter),
		));
		let mut subscribed: track::Subscriber = match answer {
			// A peer reads the end of the subscription as the track's.
			Some(Ok(found)) => found.parked(),
			Some(Err(err)) => return Poll::Ready(Some(Err(subscribing.refusal().unwrap_or_else(|| err.into())))),
			None => return Poll::Ready(None),
		};

		// A relay's copy that went idle cannot say where its live edge is until its route
		// answers again; answering from its cache would advertise a stale one.
		let live = wait!(Live => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| subscribed.poll_live(waiter),
		));
		if live.is_none() {
			return Poll::Ready(None);
		}
		let objects = wait!(Objects => publisher.poll_until_withdrawn(
			stream,
			super::request_stream::fin_cancels(publisher.version),
			waiter,
			|waiter| match fixed.start {
				// Resolved without the edge, so a stalled newest group holds none of it up.
				Some(_) => Poll::Ready(()),
				None => poll_first_object(track, waiter),
			},
		));
		if objects.is_none() {
			return Poll::Ready(None);
		}

		// The filter and any fill are relative to the live edge, so snapshot it once: the fill
		// ends exactly where a Next Object subscription begins, which is what lets the draft's
		// current-group join (Next Object plus a StartGroup=1 fill) cover the group with no gap
		// and no overlap.
		let edge = live_edge(track);
		// Refused above, before subscribing, as anything else that counts groups back.
		let Ok(mut range) = filter_range(msg.filter, edge) else {
			return Poll::Ready(Some(Err(Error::Stream(StreamError::NotSupported).into())));
		};
		let fill = msg
			.fill
			.filter(|_| msg.forward && Filter::is_draft20(publisher.version))
			.map(|fill| fill_range(fill, msg.filter, edge));
		if let Some(next) = range.fill_tail(fill, edge) {
			range.start = Some(next);
		}
		let knows_edge = subscribed.knows_edge(&kio::Waiter::noop());
		let join = range.request(&mut subscription, msg.filter, edge, knows_edge, None);
		let _ = subscribed.update(subscription);
		// Serve the track while reading updates; only abrupt closure cancels on draft-22. A
		// fill or joining FETCH ranks in the same subscription as the group it carries.
		let mut serve = TrackServe::new(
			publisher.session.clone(),
			subscribed,
			msg.request_id,
			publisher.version,
			range,
		)
		.compression(flate)
		.ranked(publisher.priority.clone());
		serve.filter = msg.filter;
		serve.join = join;
		// A fixed start is no join, so its NEW_GROUP_REQUEST asks as an update's would.
		if fixed.start.is_some()
			&& let Some(value) = msg.new_group
		{
			serve.request_new_group(value);
		}
		Poll::Ready(Some(Ok((serve, edge))))
	}
}

/// Serves a subscription's track while answering its updates, until the track and its fills
/// finish, the request ends, or an update pauses it. `None` once the subscriber cancels or
/// the session closes.
///
/// After SUBSCRIBE_OK the peer may send a REQUEST_UPDATE carrying a fresh session token. It
/// verifies in the background while the update is answered at once: a token only adds to the
/// scope, and the caller's guard ends the request once the scope no longer covers it.
pub(super) struct RunSubscription {
	/// The fill the SUBSCRIBE asked for, until it finishes.
	pub(in crate::ietf::publisher) fill: Option<Fill>,
	/// The fills updates asked for.
	pub(in crate::ietf::publisher) fills: crate::util::TaskSet,
	pub(in crate::ietf::publisher) fills_done: bool,
	/// An update asking for a fill, held until the fills and the group being opened finish.
	pub(in crate::ietf::publisher) waiting: Option<super::request_stream::Update>,
	/// Each turn may apply a REQUEST_UPDATE, so a peer streaming them must not hold the
	/// session's other tasks.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
	state: RunState,
}

pub(super) enum RunState {
	/// Starting a turn.
	Next,
	/// Waiting for what the turn resolves to.
	Turn,
	/// Flushing an update's answer, then starting its fill, or ending as given. Boxed: it
	/// dwarfs the other states.
	Answer(Box<std::result::Result<Option<SubscriptionFill>, Served>>),
}

impl RunSubscription {
	pub(in crate::ietf::publisher) fn new(fill: Option<Fill>) -> Self {
		Self {
			fill,
			fills: crate::util::TaskSet::owned(),
			fills_done: true,
			waiting: None,
			budget: kio::coop::Budget::new(32),
			state: RunState::Next,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		serve: &mut TrackServe,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
	) -> Poll<Option<Served>> {
		// What one turn of the loop resolved to.
		enum Turn {
			// The track and any fill finished, or the stream failed.
			Served(Result<(), Error>),
			// The peer cancelled, or the session ended.
			Cancelled,
			// A REQUEST_UPDATE, already decoded.
			Update(super::request_stream::Update),
		}

		loop {
			match &mut self.state {
				RunState::Next => {
					ready!(self.budget.poll_yield(waiter));
					self.state = RunState::Turn;
				}
				RunState::Turn => {
					let turn = 'turn: {
						if publisher.session.poll_closed(waiter).is_ready() {
							break 'turn Turn::Cancelled;
						}
						if stream.writer.poll_closed(waiter).is_ready() {
							break 'turn Turn::Cancelled;
						}
						if let Some(fill) = &mut self.fill
							&& fill.poll(waiter, publisher).is_ready()
						{
							self.fill = None;
						}
						if !self.fills_done && self.fills.poll(waiter).is_ready() {
							self.fills_done = true;
						}
						if self.fill.is_none()
							&& self.fills_done && serve.tail.is_none()
							&& serve.opening.is_none()
							&& let Some(update) = self.waiting.take()
						{
							break 'turn Turn::Update(update);
						}
						if self.waiting.is_none() {
							match publisher.poll_update(stream, finished, messages, waiter) {
								Poll::Ready(UpdateRead::Update(update)) => break 'turn Turn::Update(update),
								Poll::Ready(UpdateRead::Cancelled) => break 'turn Turn::Cancelled,
								Poll::Ready(UpdateRead::Failed(err)) => break 'turn Turn::Served(Err(err)),
								Poll::Pending => {}
							}
						}

						let served = serve.poll(waiter);
						if self.fill.is_none()
							&& self.fills_done && serve.tail.is_none()
							&& serve.opening.is_none()
							&& let Some(update) = self.waiting.take()
						{
							break 'turn Turn::Update(update);
						}
						match served {
							Poll::Ready(res) if self.fill.is_none() && self.fills_done && self.waiting.is_none() => {
								Turn::Served(res)
							}
							_ => return Poll::Pending,
						}
					};
					self.state = RunState::Next;

					match turn {
						Turn::Served(res) => return Poll::Ready(Some(Served::Track(res))),
						Turn::Cancelled => return Poll::Ready(None),
						Turn::Update(update)
							if update.fill.is_some()
								&& (self.fill.is_some()
									|| !self.fills_done || serve.tail.is_some()
									|| serve.opening.is_some()) =>
						{
							self.waiting = Some(update);
						}
						Turn::Update(update) => {
							let applied = match publisher.apply_subscription_update(&mut stream.writer, serve, update) {
								Ok(applied) => applied,
								Err(err) => return Poll::Ready(Some(Served::Track(Err(err)))),
							};
							match (applied.answered, applied.then) {
								(true, then) => self.state = RunState::Answer(Box::new(then)),
								(false, Err(served)) => return Poll::Ready(Some(served)),
								(false, Ok(fill)) => self.start_fill(publisher, fill),
							}
						}
					}
				}
				RunState::Answer(_) => {
					let flushed = ready!(stream.writer.poll_flush(waiter));
					let RunState::Answer(then) = std::mem::replace(&mut self.state, RunState::Next) else {
						unreachable!("matched above");
					};
					if let Err(err) = flushed {
						return Poll::Ready(Some(Served::Track(Err(err))));
					}
					match *then {
						Err(served) => return Poll::Ready(Some(served)),
						Ok(fill) => self.start_fill(publisher, fill),
					}
				}
			}
		}
	}

	/// Start the fill an update asked for, if any, alongside the others.
	pub(in crate::ietf::publisher) fn start_fill(&mut self, publisher: &Publisher, fill: Option<SubscriptionFill>) {
		let Some(fill) = fill else {
			return;
		};
		let publisher = publisher.clone();
		let mut fill = Fill {
			run: RunFill::new(fill.fill, fill.track, fill.request_id),
			ranking: fill.ranking,
			opened: fill.opened,
		};
		self.fills
			.push(move |waiter: &kio::Waiter| fill.poll(waiter, &publisher));
		self.fills_done = false;
	}
}

/// Holds a paused SUBSCRIBE, answering its updates, until one resumes it, or returns how the
/// request ended (`None` when cancelled).
///
/// A paused subscription holds nothing upstream. Its priority, max age and authority can
/// change while it waits; serving parameters are applied on resume.
pub(super) struct WaitResume {
	/// Each update is answered, so a peer streaming them must not hold the session's other
	/// tasks.
	pub(in crate::ietf::publisher) budget: kio::coop::Budget,
	state: PausedState,
}

pub(super) enum PausedState {
	/// Starting a turn.
	Next,
	/// Waiting for the next update.
	Turn,
	/// Flushing an update's answer, then waiting on, or ending as given.
	Answer(Option<Served>),
}

impl WaitResume {
	pub(in crate::ietf::publisher) fn new() -> Self {
		Self {
			budget: kio::coop::Budget::new(32),
			state: PausedState::Next,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		msg: &mut ietf::Subscribe<'_>,
	) -> Poll<std::result::Result<(), Option<Served>>> {
		let failed = |err| Poll::Ready(Err(Some(Served::Track(Err(err)))));
		loop {
			match &mut self.state {
				PausedState::Next => {
					ready!(self.budget.poll_yield(waiter));
					self.state = PausedState::Turn;
					continue;
				}
				PausedState::Answer(_) => {
					let flushed = ready!(stream.writer.poll_flush(waiter));
					let PausedState::Answer(then) = std::mem::replace(&mut self.state, PausedState::Next) else {
						unreachable!("matched above");
					};
					if let Err(err) = flushed {
						return failed(err);
					}
					if let Some(served) = then {
						return Poll::Ready(Err(Some(served)));
					}
					continue;
				}
				PausedState::Turn => {}
			}
			let read = 'read: {
				if publisher.session.poll_closed(waiter).is_ready() {
					break 'read UpdateRead::Cancelled;
				}
				if stream.writer.poll_closed(waiter).is_ready() {
					break 'read UpdateRead::Cancelled;
				}
				ready!(publisher.poll_update(stream, finished, messages, waiter))
			};
			self.state = PausedState::Next;

			let update = match read {
				UpdateRead::Update(update) => update,
				UpdateRead::Cancelled => return Poll::Ready(Err(None)),
				UpdateRead::Failed(err) => return failed(err),
			};
			let paused = "REQUEST_UPDATE parameters not supported while paused";
			let refused = match update.refused {
				Some(err) => Some((err, paused)),
				None if update.filter.is_some() || update.fill.is_some() || update.new_group.is_some() => {
					Some((Error::Stream(StreamError::NotSupported), paused))
				}
				None => None,
			};
			if let Some((err, reason)) = refused {
				if let Err(err) = publisher.buffer_subscribe_error(&mut stream.writer, &err, reason) {
					return failed(err);
				}
				self.state = PausedState::Answer(Some(Served::UpdateFailed(Error::Stream(StreamError::NotSupported))));
				continue;
			}
			if let Some(priority) = update.priority {
				msg.subscriber_priority = priority;
			}
			// A session token only adds to the scope, so the update is answered without its verdict.
			if let Some(token) = update.authorization_token {
				publisher.auth.verify_background(token.0);
			}
			if update.forward == Some(true) {
				return Poll::Ready(Ok(()));
			}
			if let Err(err) = Publisher::buffer_request_ok(&mut stream.writer, None) {
				return failed(err);
			}
			self.state = PausedState::Answer(None);
		}
	}
}

/// An update [`Publisher::apply_subscription_update`] applied.
pub(super) struct Applied {
	/// Its answer is buffered, to flush before going on.
	pub(in crate::ietf::publisher) answered: bool,
	/// How the request goes on: a fill to start, or how it ends.
	pub(in crate::ietf::publisher) then: std::result::Result<Option<SubscriptionFill>, Served>,
}

/// Ends a subscription on the wire with the PUBLISH_DONE its end reports, resolving to how
/// serving ended. The stream closes only once no verification holds the request's credit,
/// and once a [`Retain`] lets go of its join.
pub(super) struct WritePublishDone {
	/// How serving ended.
	pub(in crate::ietf::publisher) res: Option<Result<(), Error>>,
	/// Let go once the request closes or its authorization lapses, even while a peer holding
	/// back flow control parks PUBLISH_DONE.
	pub(in crate::ietf::publisher) retain: Option<Retain>,
	state: PublishDoneState,
}

pub(super) enum PublishDoneState {
	/// Flushing PUBLISH_DONE, unless it failed to buffer.
	Flush {
		stream: Stream<Transport, Version>,
		buffered: bool,
	},
	/// Waiting for the kept join and the request's credit to let go.
	Release(Stream<Transport, Version>),
	/// PUBLISH_DONE is the last thing on this stream, so it needs the acknowledgement too.
	/// `None` when the stream failed to finish.
	Close {
		_reader: crate::coding::Reader<crate::transport::boxed::RecvStream, Version>,
		closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
	},
	Done,
}

impl WritePublishDone {
	pub(in crate::ietf::publisher) fn new(
		mut stream: Stream<Transport, Version>,
		version: Version,
		served: Served,
		streams: u64,
		retain: Option<Retain>,
	) -> Self {
		let (status, reason) = served.status(version);
		let res = match served {
			Served::Track(res) => res,
			Served::UpdateFailed(err) => Err(err),
			Served::Paused(_) => Ok(()),
		};
		let done = ietf::PublishDone {
			status_code: status.code(),
			stream_count: streams,
			reason_phrase: reason.into(),
		};
		let buffered = stream.writer.buffer_message(ietf::PublishDone::ID, &done).is_ok();
		Self {
			res: Some(res),
			retain,
			state: PublishDoneState::Flush { stream, buffered },
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		credit: &kio::Producer<()>,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.state {
				PublishDoneState::Flush { stream, buffered } => {
					if let Some(kept) = &mut self.retain
						&& (stream.reader.poll_discard(waiter).is_ready() || kept.poll_lapsed(waiter).is_ready())
					{
						self.retain = None;
					}
					if *buffered {
						let _ = ready!(stream.writer.poll_flush(waiter));
					}
					let PublishDoneState::Flush { stream, .. } =
						std::mem::replace(&mut self.state, PublishDoneState::Done)
					else {
						unreachable!("matched above");
					};
					self.state = PublishDoneState::Release(stream);
				}
				PublishDoneState::Release(stream) => {
					if let Some(retain) = &mut self.retain {
						ready!(publisher.poll_retain_join(waiter, stream, retain));
						self.retain = None;
					}
					// The peer learns the subscription ended at once, but the stream holds its
					// credit until the application lets go of every token it took for it.
					ready!(publisher.poll_released(waiter, credit));
					let PublishDoneState::Release(stream) = std::mem::replace(&mut self.state, PublishDoneState::Done)
					else {
						unreachable!("matched above");
					};
					let Stream { writer, reader } = stream;
					self.state = PublishDoneState::Close {
						_reader: reader,
						closing: writer.closing().ok(),
					};
				}
				PublishDoneState::Close { closing, .. } => {
					if let Some(closing) = closing {
						let _ = ready!(closing.poll(waiter));
					}
					self.state = PublishDoneState::Done;
					return Poll::Ready(self.res.take().expect("resolves once"));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				PublishDoneState::Done => panic!("polled after it resolved"),
			}
		}
	}
}

/// Serves the largest group's head on its own draft-22 fetch stream.
///
/// A fill is a promise once requested. An empty range opens no stream, but a range we
/// cannot serve still opens one and resets it right after the FETCH_HEADER, the
/// draft's fill-failure signal. Nothing here touches the subscription either way.
///
/// Counts its stream into `opened` once it opens, like a group stream, so
/// PUBLISH_DONE's Stream Count includes it however the subscription ends. It ranks in
/// its subscription's `ranking` as the group it fills.
pub(super) struct RunFill {
	pub(in crate::ietf::publisher) fill: FillServe,
	pub(in crate::ietf::publisher) track: track::Consumer,
	pub(in crate::ietf::publisher) request_id: RequestId,
	pub(in crate::ietf::publisher) open: crate::transport::open::Open,
	state: RunFillState,
}

/// The fetch stream a fill writes, ranked as the group it fills.
pub(super) type FillStream = Writer<Ranked<crate::transport::boxed::SendStream>, Version>;

#[kio::machine(self.state: RunFillState)]
impl RunFill {
	pub(in crate::ietf::publisher) fn new(fill: FillServe, track: track::Consumer, request_id: RequestId) -> Self {
		Self {
			fill,
			track,
			request_id,
			open: Default::default(),
			state: RunFillState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		ranking: &Ranking<GroupOf<Transport>>,
		opened: &AtomicU64,
	) -> Poll<()> {
		let priority: i8 = *ranking.priority.read();
		let mut rank: Option<Rank<GroupOf<Transport>>> = match self.fill {
			FillServe::Empty => return Poll::Ready(()),
			FillServe::Range { start, .. } => Some(ranking.rank(start)),
			// Only the refusal goes out on its stream, so it competes with nothing.
			FillServe::Unsupported => None,
		};
		let opening = wait!(Open => publisher.session.poll_open_uni(
			&mut self.open,
			waiter,
			rank.as_mut().map(Rank::options).unwrap_or_default(),
		));
		let stream = match opening {
			Ok(stream) => stream,
			Err(err) => {
				tracing::debug!(err = %publisher.version.transport_error(err), fill = %self.request_id, "fill stream failed to open");
				return Poll::Ready(());
			}
		};
		opened.fetch_add(1, Ordering::Relaxed);
		let mut writer: FillStream = Writer::new(Ranked::new(stream, rank), publisher.version);

		if let Err(err) = writer.buffer_varint(FetchHeader::TYPE) {
			return self.fail(writer, err);
		}
		let typed = wait!(Type => writer.poll_flush(waiter));
		if let Err(err) = typed.and_then(|()| {
			writer.buffer(&FetchHeader {
				request_id: self.request_id,
			})
		}) {
			return self.fail(writer, err);
		}
		let headed = wait!(Header => writer.poll_flush(waiter));
		if let Err(err) = headed {
			return self.fail(writer, err);
		}

		// Resolved already: the subscription this fills described the track.
		let resolving: track::Resolving = self.track.info().into_inner();
		let resolved = wait!(Info => resolving.poll_ok(waiter));
		let publisher_priority: u8 = match resolved {
			Ok(info) => super::priority::to_wire(info.priority),
			Err(err) => return self.fail(writer, err),
		};
		let FillServe::Range { start, last, until } = self.fill else {
			return self.fail(writer, Error::Stream(StreamError::NotSupported));
		};
		let start: Location = start;
		let last: u64 = last;
		let until: Option<u64> = until;
		let setup = wait!(Setup => publisher.peer_setup.poll_get(waiter));
		let flate: bool = setup.flate;
		// The last group is found first, as a range FETCH's is, and the ones below it read
		// as the stream reaches them.
		let asked: FetchRange = FetchRange {
			start,
			end: Location {
				group: last,
				object: until.unwrap_or(0),
			},
		};
		// A fill capped inside its last group, as at Largest Object, or within one group reads
		// that group whole, while a wider whole-group fill ends where a range does: with the
		// last group it reaches.
		let found_last = match start.group == last || until.is_some() {
			true => Ok(FindLast::whole(&self.track, last, priority, flate)),
			false => FindLast::new(&self.track, asked, priority, flate, None),
		};
		let mut find: Result<FindLast, Error> = found_last;
		let found = wait!(Fetch => match find {
			Ok(find) => find.poll(waiter, &self.track),
			Err(err) => Poll::Ready(Err(err.clone())),
		});
		let (last, compressed): (u64, Option<group::Consumer>) = match found {
			Ok((_, key, group)) => (key, Some(group)),
			// Its last group is lost, which costs a wider fill only that group.
			Err(err) if start.group < asked.end.group => {
				tracing::debug!(%err, fill = %self.request_id, "fill is missing its last group");
				(asked.end.group, None)
			}
			Err(err) => return self.fail(writer, err),
		};
		// Keys past the last group reached were never produced, so it is read whole.
		let until = until.filter(|_| last == asked.end.group);
		let range: FetchRange = FetchRange {
			start,
			end: Location {
				group: last,
				object: until.unwrap_or(0),
			},
		};
		let slice = GroupSlice {
			skip: range.skip(last),
			until,
		};
		// A whole group read to its end is known to end there (draft-23 section 3.2.2).
		let tail = (ietf::FetchObject::has_group_end(publisher.version) && until.is_none())
			.then_some(ietf::FetchObject::EndOfGroup { track: false });
		let started = compressed
			.map(|group| FetchGroupWrite::new(group, last, slice, publisher.version, publisher_priority))
			.transpose()
			.and_then(|write| {
				let write = write.map(|write| write.ending(tail));
				let groups = start.group..FetchRangeWrite::below_end(range, write.as_ref());
				let below = RangeSource::new(&self.track, groups, priority, flate, Missing::Mark)?;
				let feed = find.ok().map(|mut find| {
					find.narrow(last, priority);
					find
				});
				Ok(FetchRangeWrite::new(
					&self.track,
					range,
					below,
					write,
					feed,
					publisher.version,
					publisher_priority,
				))
			});
		let mut write: FetchRangeWrite = match started {
			Ok(write) => write,
			Err(err) => return self.fail(writer, err),
		};
		let done = wait!(Write => write.poll(waiter, writer));
		if let Err(err) = done {
			return self.fail(writer, err);
		}
		// Keeps the stream, and its rank, until the acknowledgement, resetting it as a cancelled
		// group stream's is.
		let mut closing: CancelUnacked<Ranked<crate::transport::boxed::SendStream>, Version> = match writer.closing() {
			Ok(closing) => CancelUnacked::new(closing),
			Err(err) => {
				tracing::debug!(%err, fill = %self.request_id, "fill stream close failed");
				return Poll::Ready(());
			}
		};
		// Or until the group expires with bytes unacknowledged: stale bytes must not hold the
		// connection, but a bare FIN holds none, and resetting it can turn clean EOF into loss.
		let closed = wait!(Settle => match closing.poll(waiter) {
			Poll::Pending if write.poll_stale(waiter) && !closing.acknowledged() => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			closed => closed,
		});
		match closed {
			Ok(()) => tracing::debug!(fill = %self.request_id, "fill complete"),
			Err(err) => {
				tracing::debug!(%err, fill = %self.request_id, "fill failed, resetting its stream");
				closing.abort(&err);
			}
		}
		Poll::Ready(())
	}

	/// Reset the fill's `stream` with `err`, the draft's fill-failure signal.
	pub(in crate::ietf::publisher) fn fail(&self, stream: FillStream, err: Error) -> Poll<()> {
		tracing::debug!(%err, fill = %self.request_id, "fill failed, resetting its stream");
		stream.abort(&err);
		Poll::Ready(())
	}
}

/// A [`RunFill`] with the subscription state it ranks and counts in, so it runs on its own.
pub(super) struct Fill {
	pub(in crate::ietf::publisher) run: RunFill,
	pub(in crate::ietf::publisher) ranking: Ranking<GroupOf<Transport>>,
	pub(in crate::ietf::publisher) opened: Arc<AtomicU64>,
}

impl Fill {
	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter, publisher: &Publisher) -> Poll<()> {
		self.run.poll(waiter, publisher, &self.ranking, &self.opened)
	}
}

/// Deliver the refusal `buffered` on `stream`, all a refused request carries, logging a
/// failure as `failed`. A counted request stays in `serve` until it ends.
pub(super) fn deliver_refusal(
	stream: Stream<Transport, Version>,
	buffered: Result<(), Error>,
	mut serve: Option<Serve>,
	failed: &'static str,
) -> crate::util::BoxTask {
	let mut reject = super::request_stream::Reject::buffered(stream, buffered);
	Box::new(move |waiter: &kio::Waiter| {
		if let Err(err) = ready!(reject.poll(waiter)) {
			tracing::debug!(%err, "{failed}");
		}
		drop(serve.take());
		Poll::Ready(())
	})
}

impl Publisher {
	pub fn new(config: PublisherConfig) -> Self {
		Self {
			withdrawal: config.withdrawal,
			runtime: config.runtime,
			session: config.session,
			self_origin: crate::Hop::from(config.origin.node()),
			// Serving the peer is not a local reader asking to discover anything.
			origin: config.origin.serving(),
			control: config.control,
			peer_node: config.peer_node,
			peer_setup: config.peer_setup,
			joins: Default::default(),
			version: config.version,
			auth: config.auth,
			owed: config.owed,
			subscriptions: config.subscriptions,
			discoveries: crate::session::Slots::new(crate::session::MAX_DISCOVERY_STREAMS),
			feeds: Default::default(),
			priority: Default::default(),
		}
	}

	/// Mark a paused subscription for joining FETCHes: draft-18 section 5.1 refuses one
	/// unless the subscription forwards.
	pub(in crate::ietf::publisher) fn pause_join(&self, join: Option<&Join<GroupOf<Transport>>>) {
		if let Some(join) = join {
			join.joins.lock().insert(join.request_id, Some(Joined::Empty));
		}
	}

	/// What the peer declared in its SETUP.
	///
	/// Resolves only once the peer's SETUP arrives, because the extension changes the
	/// NAMESPACE encoding: nothing can be advertised until we know whether the peer speaks it.
	#[kio::wrapper]
	pub(in crate::ietf::publisher) fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<cluster::Peer> {
		self.peer_setup.poll_get(waiter).map(|peer| peer.cluster)
	}

	/// Whether the peer requires advertisements to be solicited, from the same SETUP.
	///
	/// Blocks on it for the same reason [`Self::peer`] does: this decides whether the
	/// first advertisement is sent unasked, so it cannot be guessed and corrected later.
	pub(in crate::ietf::publisher) fn poll_requires_solicitation(&self, waiter: &kio::Waiter) -> Poll<bool> {
		self.peer_setup
			.poll_get(waiter)
			.map(|peer| peer.solicit.unwrap_or(false))
	}

	/// The origin to serve this peer's subscriptions from: sources whose hop chain flows
	/// through the peer are excluded, so a subscription is never handed data that already
	/// flowed through the subscriber.
	///
	/// The same exclusion the announce path applies (see [`Self::select`]), which is what
	/// keeps advertised paths truthful and prevents subscription cycles of any length.
	pub(in crate::ietf) fn poll_serving_origin(&self, waiter: &kio::Waiter) -> Poll<origin::Consumer> {
		self.poll_peer(waiter).map(|peer| self.excluding(&peer))
	}

	/// Resolve a request's broadcast while the peer still wants the answer, a FIN withdrawing it
	/// where `fin_cancels`.
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn resolve(
		&self,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		path: &crate::Path,
	) -> Result<Option<crate::broadcast::Consumer>, Error> {
		let mut resolve = Resolve::new(self.session.clone(), path.clone(), fin_cancels);
		kio::wait(|waiter| resolve.poll(waiter, self, stream, None)).await
	}

	/// Our origin handle with [`Self::exclude`] applied, the view both the data plane
	/// and the announce loops read this peer's routes through.
	pub(in crate::ietf::publisher) fn excluding(&self, peer: &cluster::Peer) -> origin::Consumer {
		self.origin.clone().excluding(self.exclude(peer))
	}

	/// `origin` as advertised to this peer: never its own routes back (split horizon),
	/// and under MoQ Cluster only the routes with room for our hop under the origin's
	/// cap, so selection falls back to a shorter route instead of withdrawing.
	pub(in crate::ietf::publisher) fn advertising(
		&self,
		origin: origin::Consumer,
		peer: &cluster::Peer,
	) -> origin::Consumer {
		let origin = origin.excluding(self.exclude(peer));
		match peer.negotiated() {
			true => origin.forwardable(),
			false => origin,
		}
	}

	/// The routes at or beneath `prefix` to advertise to this peer, the `hidden` ones only if
	/// asked, sharing one cursor with every stream of the session watching the same.
	///
	/// A prefix outside our scope (empty origin, or a token that doesn't grant it) just means
	/// we have nothing to announce: an empty set rather than an error, which would look fatal
	/// to the peer. The wire prefix decodes as a literal path, scoped as its whole subtree; a
	/// prefix no grant can spell (holding a `*`) reaches nothing.
	///
	/// The cursor is rooted at the prefix so every update arrives named as its wire suffix, a
	/// route covering the prefix included: that one presents at the root, as the empty suffix.
	/// It excludes the split-horizon peer too: the origin model uses this exposure to park a
	/// reflected copy before it can replace the source we are currently advertising to that
	/// peer.
	pub(in crate::ietf::publisher) fn announced(
		&self,
		prefix: &crate::Path,
		peer: &cluster::Peer,
		hidden: bool,
	) -> origin::Feed {
		let origin = self
			.origin
			.scope(prefix, &crate::Prefixes::all())
			.unwrap_or_else(|_| self.origin.empty());
		// The peer declares itself once a session, so its cluster settings don't vary here.
		let key = origin::FeedKey {
			prefix: prefix.clone(),
			exclude: self.exclude(peer),
			hidden,
		};
		self.feeds.open(key, &self.advertising(origin, peer).discovery(hidden))
	}

	/// The Hop ID whose paths must not be advertised (or served) back to this peer.
	///
	/// A peer that declared an identity supplies its own; otherwise fall back to the one
	/// we assigned it (a fresh per-session id, or one pinned with `Client::with_peer_node`
	/// or `Request::with_peer_node`), since moq-transport carries no identity
	/// of its own. A peer that declared the reserved 0 declared no identity, so it takes
	/// the fallback like any other anonymous peer.
	pub(in crate::ietf::publisher) fn exclude(&self, peer: &cluster::Peer) -> crate::Hop {
		peer.identity().unwrap_or(self.peer_node.into())
	}

	/// Pick what to advertise to this peer for one route.
	///
	/// The origin's announce cursor already filters routes through the peer
	/// (control-plane split horizon); this only shapes what the wire can carry.
	pub(in crate::ietf::publisher) fn select(&self, route: &crate::origin::RouteInfo, peer: &cluster::Peer) -> Advert {
		// A route that already passed through us is a reflection. The origin
		// filters these on receive, so this is defensive.
		if self.self_origin != crate::Hop::UNKNOWN && route.hops.contains(&self.self_origin) {
			return Advert::None;
		}

		if !peer.negotiated() {
			return Advert::Some(ietf::AdvertParams { cluster: None });
		}

		let cost = route.cost.value();
		// Our own Hop ID is always the last entry, so the peer reconstructs the full
		// path. A chain with no room left is a loop in all but name.
		match cluster::Advert::forward(&route.hops, cost, self.self_origin) {
			Ok(advert) => Advert::Some(ietf::AdvertParams { cluster: Some(advert) }),
			Err(_) => Advert::None,
		}
	}

	/// The task serving an incoming bidi stream dispatched by the session.
	pub(in crate::ietf) fn handle_stream(
		&self,
		id: u64,
		body: ietf::Body,
		stream: Stream<Transport, Version>,
	) -> Result<crate::util::BoxTask, Error> {
		let this = self.clone();
		let mut data = body.decoder(this.version);
		// Count at dispatch so close cannot pass a request waiting for its first poll.
		let serve = matches!(id, ietf::Subscribe::ID | ietf::Fetch::ID).then(|| {
			self.owed.fetch_add(1, Ordering::Relaxed);
			Serve {
				owed: self.owed.clone(),
				_working: self.session.work().start(),
			}
		});
		let task: crate::util::BoxTask = match id {
			ietf::Subscribe::ID => {
				let msg = match ietf::Subscribe::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Subscribe, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(msg = ?msg, "received subscribe");
				let gate = this.origin.request_gate(&this.auth, &msg.track_namespace, None);
				let id = msg.request_id;
				let mut task = this.serve_subscribe_stream(stream, msg.into_owned(), gate);
				let mut serve = serve;
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%id, %err, "subscribe stream error");
					}
					drop(serve.take());
					Poll::Ready(())
				})
			}
			ietf::Fetch::ID => {
				let msg = match ietf::Fetch::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::Fetch, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(msg = ?msg, "received fetch");
				let gate = this.fetch_gate(&msg);
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut task = FetchServe::new(this, stream, msg, gate);
				let mut serve = serve;
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%err, "fetch stream error");
					}
					drop(serve.take());
					Poll::Ready(())
				})
			}
			ietf::SubscribeNamespace::ID => {
				let msg = match ietf::SubscribeNamespace::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						let kind = request::Kind::SubscribeNamespace;
						return Ok(this.reject_token(stream, kind, err, serve));
					}
					decoded => decoded?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(msg = ?msg, "received subscribe_namespace");
				let Ok(slot) = this.discoveries.acquire() else {
					let error = ietf::RequestError {
						error_code: request::EXCESSIVE_LOAD,
						reason_phrase: "too many namespace subscriptions".into(),
						retry_interval: request::retry_interval(&Error::TooManyRequests, request::EXCESSIVE_LOAD),
					};
					let mut stream = stream;
					let buffered = stream.writer.buffer_message(ietf::RequestError::ID, &error);
					return Ok(deliver_refusal(
						stream,
						buffered,
						serve,
						"subscribe_namespace refusal failed",
					));
				};
				let mut slot = Some(slot);
				let gate = crate::auth::Gate::new(
					this.auth.clone(),
					msg.namespace.clone(),
					crate::auth::Direction::Publish,
				);
				let session = this.session.clone();
				let mut task = NamespaceServe::new(this, stream, msg, gate);
				Box::new(move |waiter: &kio::Waiter| {
					match ready!(task.poll(waiter)) {
						// Such as a malformed answer to an advertisement this request solicited.
						Err(err) if super::subscriber::is_protocol_violation(&err) => session.close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							&err.to_string(),
						),
						Err(err) => tracing::debug!(%err, "subscribe_namespace stream error"),
						Ok(()) => {}
					}
					drop(slot.take());
					Poll::Ready(())
				})
			}
			ietf::SubscribeTracks::ID => {
				let msg = match ietf::SubscribeTracks::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						let kind = request::Kind::SubscribeNamespace;
						return Ok(this.reject_token(stream, kind, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(msg = ?msg, "received subscribe_tracks");
				// We list no tracks by PUBLISH, so each listing is refused on its own and the
				// session stays up. Decoded first, so a refusal still admits its Request ID.
				let error =
					super::namespace::refusal(&msg.prefix, this.version).unwrap_or_else(|| ietf::RequestError {
						error_code: request::NOT_SUPPORTED,
						reason_phrase: "SUBSCRIBE_TRACKS is not supported".into(),
						retry_interval: 0,
					});
				let mut stream = stream;
				let buffered = stream.writer.buffer_message(ietf::RequestError::ID, &error);
				deliver_refusal(stream, buffered, serve, "subscribe_tracks refusal failed")
			}
			ietf::TrackStatus::ID => {
				let msg = match ietf::TrackStatus::decode_msg(&mut data, this.version) {
					Err(err) if super::token::refuses_request(&err) => {
						// Junk after the fields is fatal, which a token refusal must not hide.
						if !data.is_empty() {
							return Err(Error::WrongSize);
						}
						return Ok(this.reject_token(stream, request::Kind::TrackStatus, err, serve));
					}
					msg => msg?,
				};
				if !data.is_empty() {
					return Err(Error::WrongSize);
				}
				tracing::debug!(msg = ?msg, "received track_status");
				let gate = this.origin.request_gate(&this.auth, &msg.track_namespace, None);
				// Owned, since the task outlives the body it was read from.
				let msg = msg.into_owned();
				let mut task = TrackStatusServe::new(this, stream, msg, gate);
				Box::new(move |waiter: &kio::Waiter| {
					if let Err(err) = ready!(task.poll(waiter)) {
						tracing::debug!(%err, "track_status stream error");
					}
					Poll::Ready(())
				})
			}
			_ => {
				tracing::warn!(id, "unexpected bidi stream type for publisher");
				return Err(Error::UnexpectedStream);
			}
		};
		Ok(task)
	}

	/// Refuse a request whose AUTHORIZATION TOKEN repeats (section 8.9), which unlike any
	/// other decode error leaves the session open.
	pub(in crate::ietf::publisher) fn reject_token(
		&self,
		mut stream: Stream<Transport, Version>,
		kind: request::Kind,
		err: DecodeError,
		serve: Option<Serve>,
	) -> crate::util::BoxTask {
		let reason = super::token::reason(&err);
		let buffered =
			super::request_stream::buffer_error(&mut stream.writer, kind, &Error::Decode(err), reason, self.version);
		deliver_refusal(stream, buffered, serve, "token refusal failed")
	}

	/// Handle a SUBSCRIBE on its bidi stream.
	#[cfg(test)]
	pub(in crate::ietf::publisher) fn run_subscribe_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Subscribe<'static>,
	) -> impl std::future::Future<Output = Result<(), Error>> {
		let gate = self.origin.request_gate(&self.auth, &msg.track_namespace, None);
		let mut serve = self.serve_subscribe_stream(stream, msg, gate);
		kio::wait(move |waiter| serve.poll(waiter))
	}

	/// Serve a SUBSCRIBE on its bidi stream.
	pub(in crate::ietf::publisher) fn serve_subscribe_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Subscribe<'static>,
		gate: origin::Admission,
	) -> SubscribeServe {
		// Register during dispatch, before either request task can be polled.
		let join = (!Filter::is_draft20(self.version)).then(|| self.register_join(msg.request_id));
		let messages = super::request_stream::Messages::new(self.session.clone());
		SubscribeServe::Open {
			request: SubscribeRequest {
				publisher: self,
				stream,
				msg,
				gate,
				join,
				credit: Default::default(),
				request_finished: false,
				messages,
				acked: None,
				track_ended: false,
			},
			state: SubscribeState::Start,
		}
	}

	/// Ready once the requester withdraws the request on `stream` or `session` closes, without
	/// reading anything it sent meanwhile.
	pub(in crate::ietf::publisher) fn poll_withdrawn(
		&self,
		session: &mut Transport,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		if session.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		super::request_stream::poll_withdrawn(stream, fin_cancels, waiter)
	}

	/// Poll `step` of a request's setup, or `None` once [`Self::poll_withdrawn`] is ready.
	pub(in crate::ietf::publisher) fn poll_until_withdrawn<T>(
		&self,
		stream: &mut Stream<Transport, Version>,
		fin_cancels: bool,
		waiter: &kio::Waiter,
		step: impl FnOnce(&kio::Waiter) -> Poll<T>,
	) -> Poll<Option<T>> {
		if self.session.poll_closed(waiter).is_ready()
			|| super::request_stream::poll_withdrawn(stream, fin_cancels, waiter).is_ready()
		{
			return Poll::Ready(None);
		}
		step(waiter).map(Some)
	}

	/// Ready once no token verification holds `credit`'s request any more, or the session
	/// closes.
	#[kio::wrapper]
	pub(in crate::ietf::publisher) fn poll_released(
		&self,
		waiter: &kio::Waiter,
		credit: &kio::Producer<()>,
	) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || credit.poll_wanted_changed(waiter, true).is_ready() {
			return Poll::Ready(());
		}
		Poll::Pending
	}

	/// Ready once the subscriber closes a finished subscription's request, the session closes,
	/// or what authorized the subscription stops covering it, ending the join `retain` keeps.
	pub(in crate::ietf::publisher) fn poll_retain_join(
		&self,
		waiter: &kio::Waiter,
		stream: &mut Stream<Transport, Version>,
		retain: &mut Retain,
	) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || stream.writer.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		// An update that crossed PUBLISH_DONE is skipped, since nothing answers it now; the
		// subscriber's FIN or a reset ends the request.
		if stream.reader.poll_discard(waiter).is_ready() {
			return Poll::Ready(());
		}
		retain.poll_lapsed(waiter)
	}

	/// Ready once the requester cancels a subscription whose run ended, or the session closes.
	///
	/// An update that crossed the run's end is dropped unanswered: the PUBLISH_DONE that
	/// follows answers it, as it answers one that crossed PUBLISH_DONE itself (see
	/// [`Self::poll_retain_join`]). Ending the session over it would cost every other
	/// subscription a benign race.
	pub(in crate::ietf::publisher) fn poll_ended_cancel(
		&self,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		if self.session.poll_closed(waiter).is_ready() || stream.writer.poll_closed(waiter).is_ready() {
			return Poll::Ready(());
		}
		let mut budget = kio::coop::Budget::new(32);
		loop {
			ready!(budget.poll_yield(waiter));
			match ready!(self.poll_update(stream, finished, messages, waiter)) {
				UpdateRead::Update(update) => {
					tracing::debug!(id = %update.request_id, "update crossed the end of track");
				}
				UpdateRead::Cancelled | UpdateRead::Failed(_) => return Poll::Ready(()),
			}
		}
	}

	/// Await [`RunSubscription`] with no fill.
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn run_subscription(
		&self,
		stream: &mut Stream<Transport, Version>,
		serve: &mut TrackServe,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
	) -> Option<Served> {
		let mut run = RunSubscription::new(None);
		kio::wait(|waiter| run.poll(waiter, self, stream, serve, finished, messages)).await
	}

	/// Read the requester's next REQUEST_UPDATE on its request stream, admitting its
	/// Request ID. Pending once the requester finished sending where a FIN does not cancel.
	///
	/// A malformed update, such as one whose AUTHORIZATION TOKEN names an alias, closes the
	/// session rather than only ending this subscription, as the same token on the request
	/// itself would.
	pub(in crate::ietf::publisher) fn poll_update(
		&self,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<UpdateRead> {
		use super::request_stream::{Next, Update};
		// A peer may send any number of GOAWAYs, so skipping them must not hold the task.
		let mut budget = kio::coop::Budget::new(32);
		while !*finished {
			match ready!(stream.reader.poll_decode_maybe::<Next<Update>>(waiter)) {
				Ok(Some(Next::Message(mut update))) => {
					if let Err(err) = self.control.accept(update.request_id) {
						if matches!(err, Error::GoingAway) {
							update.refused = Some(err);
							return Poll::Ready(UpdateRead::Update(update));
						}
						self.session.clone().close(
							super::error::to_session_code(&crate::SessionError::from(&err)),
							"invalid request ID",
						);
						return Poll::Ready(UpdateRead::Failed(err));
					}
					return Poll::Ready(UpdateRead::Update(update));
				}
				Ok(Some(Next::GoAway)) => ready!(budget.poll_yield(waiter)),
				Ok(None) if !super::request_stream::fin_cancels(self.version) => *finished = true,
				Ok(None) => return Poll::Ready(UpdateRead::Cancelled),
				Err(err) => return Poll::Ready(UpdateRead::Failed(messages.failed(err))),
			}
		}
		Poll::Pending
	}

	/// Apply one REQUEST_UPDATE on an in-flight subscription: refuse unsupported parameters,
	/// apply the serving parameters, verify its token in the background, and buffer its answer.
	/// Each answer restores the peer's MAX_REQUEST_UPDATES credit.
	///
	/// An error, or an [`Applied`] that goes on with a [`Served`], is how the request ends.
	pub(in crate::ietf::publisher) fn apply_subscription_update(
		&self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		serve: &mut TrackServe,
		update: super::request_stream::Update,
	) -> Result<Applied, Error> {
		// A token is a session token whatever admitted the request: where tokens decide, it is
		// verified and its grant joins the scope, renewing every request at once.
		let refused = match update.refused.clone() {
			Some(Error::Decode(err)) => Some((super::token::reason(&err), Error::Decode(err))),
			Some(Error::GoingAway) => Some(("going away", Error::GoingAway)),
			Some(err) => Some(("REQUEST_UPDATE parameters not supported", err)),
			// A SUBSCRIBE serves the range it asked for. A subscription we initiated with
			// PUBLISH decodes those parameters itself.
			None if update.fill.is_some() && !Filter::is_draft20(self.version) => Some((
				"REQUEST_UPDATE parameters not supported",
				Error::Stream(StreamError::NotSupported),
			)),
			// The draft forbids it on a track that did not advertise DYNAMIC_GROUPS.
			None if update.new_group.is_some() && !serve.dynamic => Some((
				"NEW_GROUP_REQUEST on a track without DYNAMIC_GROUPS",
				Error::Stream(StreamError::NotSupported),
			)),
			// A paused subscription opens no groups, so one is asked for only as it resumes.
			None if update.new_group.is_some() && update.forward == Some(false) => Some((
				"NEW_GROUP_REQUEST while pausing",
				Error::Stream(StreamError::NotSupported),
			)),
			None => None,
		};
		if let Some((reason, err)) = refused {
			self.buffer_subscribe_error(writer, &err, reason)?;
			// The update failed, which ends the subscription.
			return Ok(Applied {
				answered: true,
				then: Err(Served::UpdateFailed(Error::Stream(StreamError::NotSupported))),
			});
		}
		let fill = if update.filter.is_some() || update.fill.is_some() {
			serve.update_range(&update)?
		} else {
			None
		};
		let largest = fill.as_ref().and_then(|fill| fill.largest);
		if let Some(priority) = update.priority {
			serve.set_priority(super::priority::from_wire(priority))?;
		}
		if let Some(value) = update.new_group {
			serve.request_new_group(value);
		}
		// A session token only adds to the scope, so the update is answered without its verdict.
		if let Some(token) = update.authorization_token {
			self.auth.verify_background(token.0);
		}
		// The caller stops forwarding, then answers.
		if update.forward == Some(false) {
			return Ok(Applied {
				answered: false,
				then: Err(Served::Paused(true)),
			});
		}
		Self::buffer_request_ok(writer, largest)?;
		Ok(Applied {
			answered: true,
			then: Ok(fill),
		})
	}

	/// Buffer the REQUEST_OK answering a REQUEST_UPDATE, carrying the `largest` Location a
	/// resumed subscription now starts from.
	pub(in crate::ietf::publisher) fn buffer_request_ok(
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		largest: Option<Location>,
	) -> Result<(), Error> {
		writer.buffer_message(ietf::RequestOk::ID, &ietf::RequestOk { largest, active: None })
	}

	/// Buffer a subscribe error on the bidi stream writer.
	pub(in crate::ietf::publisher) fn buffer_subscribe_error(
		&self,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		err: &Error,
		reason: &str,
	) -> Result<(), Error> {
		super::request_stream::buffer_error(writer, request::Kind::Subscribe, err, reason, self.version)
	}

	/// Buffer one fetch object's header and properties in the negotiated layout.
	pub(in crate::ietf::publisher) fn buffer_fetch_object(
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		header: FetchObjectInfo<'_>,
	) -> Result<(), Error> {
		let FetchObjectInfo {
			key,
			object,
			prior,
			priority,
			inflated,
			group_gap,
			tie,
			version,
			fields,
			source,
		} = header;
		let properties = match fields {
			Some(fields) => super::object::write_with_tie(&fields.properties, source, version, tie)?,
			None => super::object::own_properties(group_gap, tie.flatten(), version)?,
		};
		let properties = super::object::compression(properties, version, inflated)?;
		let properties = (!properties.is_empty()).then_some(properties);

		let header = match prior {
			// The first object must carry its absolute Group and Object IDs. Include the
			// priority too: "same as the prior object" has no prior to refer to. It is the
			// track's, as a subgroup header's Publisher Priority is.
			FetchPrior::None => ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: Some(key),
				object: Some(object),
				priority: Some(priority),
				properties,
			},
			// Same group and priority; the Object ID is the prior one plus one, or across a
			// gap plus the step, which is at least two and which draft-23 writes less two.
			FetchPrior::Same(step) => ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: None,
				object: step.map(|step| step - ietf::FetchObject::object_delta_bias(version)),
				priority: None,
				properties,
			},
		};

		stream.buffer(&header)
	}

	/// Register a pending subscription until the returned guard drops.
	pub(in crate::ietf::publisher) fn register_join(&self, request_id: RequestId) -> Join<GroupOf<Transport>> {
		self.joins.lock().insert(request_id, None);
		Join {
			joins: self.joins.clone(),
			request_id,
		}
	}

	/// Answer a FETCH: a standalone or filtered range of the named track, or a joining
	/// FETCH's groups up to where its subscription starts.
	///
	/// Its highest group is read before replying: FETCH_OK names where the response ends,
	/// which a range running past the track only learns by reading it, and a refusal can
	/// still replace it until then.
	pub(in crate::ietf::publisher) fn fetch_gate(&self, msg: &ietf::Fetch<'_>) -> FetchGate {
		match &msg.fetch_type {
			FetchType::Standalone { namespace, .. } | FetchType::Filtered { namespace, .. } => {
				FetchGate::Standalone(self.origin.request_gate(&self.auth, namespace, None))
			}
			FetchType::RelativeJoining {
				subscriber_request_id, ..
			}
			| FetchType::AbsoluteJoining {
				subscriber_request_id, ..
			} => FetchGate::Joining {
				id: *subscriber_request_id,
				auth: self.auth.clone(),
			},
		}
	}

	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn run_fetch_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
	) -> Result<(), Error> {
		let gate = self.fetch_gate(&msg);
		self.serve_fetch_stream(stream, msg, gate).await
	}

	/// Await [`FetchServe`].
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn serve_fetch_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	) -> Result<(), Error> {
		let mut serve = FetchServe::new(self, stream, msg, admission);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Answer a TRACK_STATUS with what a SUBSCRIBE_OK for the track would carry, without
	/// subscribing.
	///
	/// The track resolves as it would for a SUBSCRIBE, so a relay asks its upstream for a
	/// track it does not hold yet and the answer waits on that. The Largest Location is
	/// whatever the cache holds now: nothing waits for a fresher one.
	#[cfg(test)]
	pub(in crate::ietf::publisher) fn run_track_status_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
	) -> impl std::future::Future<Output = Result<(), Error>> {
		let gate = self.origin.request_gate(&self.auth, &msg.track_namespace, None);
		self.serve_track_status_stream(stream, msg, gate)
	}

	/// Await [`TrackStatusServe`].
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn serve_track_status_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
		gate: origin::Admission,
	) -> Result<(), Error> {
		let mut serve = TrackStatusServe::new(self, stream, msg, gate);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Bring the peer's view of one namespace in line with the current selection.
	///
	/// A loop writing inline (answering a SUBSCRIBE_NAMESPACE) re-sends
	/// NAMESPACE on that stream, which the receiver treats as a replacement, and
	/// retracts with NAMESPACE_DONE. Otherwise each advertisement rides its own
	/// PUBLISH_NAMESPACE request: an update is a REQUEST_UPDATE **on the stream that
	/// already carries it**, since a second stream would leave two claiming one
	/// namespace, and a withdrawal cancels the request.
	///
	/// Inline messages are only buffered, for the loop to flush before its next event. An
	/// advertisement that needs a stream of its own is returned, for the loop to open one
	/// and finish it with [`Self::advertised`].
	pub(in crate::ietf::publisher) fn sync_namespace(
		&self,
		ns: &mut Namespaces,
		suffix: &crate::Path,
		path: &crate::Path,
	) -> Result<Option<Advertise>, Error> {
		let Some((advert, auth)) = self.offer(ns, suffix, path) else {
			return Ok(None);
		};
		let negotiated = ns.negotiated();
		let Some(watch) = ns.watched.get(suffix) else {
			return Ok(None);
		};
		let refused = watch.refused;
		let wanted = advert.wanted();
		let held = watch.sent.wanted();
		let request = ns.requests.get(suffix);
		let held_auth = request.as_ref().and_then(|request| request.auth.clone());
		let unchanged = advert == watch.sent && auth == held_auth;
		// moq-transport renames a request's auth with REQUEST_UPDATE, but cannot name one on
		// a request that had none, nor drop one: those withdraw the request and make it
		// again.
		// Nor can an update name another original publisher: a moq-cluster-01 receiver
		// closes the session over one, so that withdraws and advertises again too.
		let reroots = advert.reroots(&watch.sent);
		let restart = (held_auth != auth && (held_auth.is_none() || auth.is_none())) || reroots;

		// Keep one opening advertisement per namespace. Its answer reconciles the latest
		// route, so route churn cannot accumulate replacement streams behind a stalled write.
		if wanted && request.is_some_and(|request| !request.accepted) {
			return Ok(None);
		}

		// An update already waiting or in flight carries whatever is current once it goes
		// out, and its answer brings the loop back here for anything after that.
		if wanted
			&& !restart
			&& let Some(request) = ns.requests.get_mut(suffix)
			&& !unchanged
		{
			if !request.queued && request.pending.is_none() {
				request.queued = true;
				ns.updates.push_back(suffix.clone());
			}
			return Ok(None);
		}

		if unchanged {
			// Nothing to send. A namespace that is no longer advertisable is no longer
			// pending either, and leaving that set would keep the retry timer armed
			// forever for a wire message that can never happen.
			if !wanted {
				ns.watched.get_mut(suffix).expect("watched").deferred = false;
			}
			return Ok(None);
		}

		// A fresh offer waits for what the refusal asked for, whatever brought us back.
		// Only withdrawing and re-announcing clears it, since that builds a fresh entry.
		// Still pending: a grant that narrowed in the meantime cleared `deferred`, and the
		// retry timer is all that brings the namespace back once the wait is over.
		if wanted && !held && !refused.offerable(self.runtime.now()) {
			ns.watched.get_mut(suffix).expect("watched").deferred = refused.pending();
			return Ok(None);
		}

		let absolute = self.origin.root().rejoin(path);
		// Only a PUBLISH_NAMESPACE request or an update to one can be refused; everything
		// else below either rides a stream the peer already accepted or says nothing at all.
		let refused = watch.refused;
		let advertise = |advert: Advert| Advertise {
			suffix: suffix.clone(),
			path: path.clone(),
			advert,
			auth,
			wanted,
		};
		let sent = match &mut ns.target {
			Target::Requests => {
				match (advert.wanted(), ns.requests.get_mut(suffix)) {
					(false, _) => {
						if held {
							tracing::debug!(broadcast = %absolute, "namespace_done");
						}
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
					}
					(true, Some(_)) => {
						tracing::debug!(broadcast = %absolute, "publish_namespace restart");
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
						return Ok(Some(advertise(advert)));
					}
					(true, None) => {
						tracing::debug!(broadcast = %absolute, "publish_namespace");
						return Ok(Some(advertise(advert)));
					}
				}
				Self::requested(ns, suffix, advert)
			}
			Target::Inline(stream) => {
				match (advert.wanted(), held) {
					(true, _) => {
						if reroots {
							tracing::debug!(broadcast = %absolute, "namespace_done (publisher changed)");
							stream.writer.buffer_message(
								ietf::NamespaceDone::ID,
								&ietf::NamespaceDone { suffix: suffix.clone() },
							)?;
						}
						tracing::debug!(broadcast = %absolute, "namespace");
						stream.writer.buffer_message(
							ietf::Namespace::ID,
							&ietf::Namespace {
								suffix: suffix.clone(),
								params: negotiated.extended().then(|| advert.params()),
							},
						)?;
					}
					(false, true) => {
						tracing::debug!(broadcast = %absolute, "namespace_done");
						stream
							.writer
							.buffer_message(ietf::NamespaceDone::ID, &ietf::NamespaceDone { suffix: suffix.clone() })?;
					}
					// Never advertised and still not advertisable: nothing to say.
					(false, false) => {}
				}
				advert
			}
		};
		Self::record(ns, suffix, wanted, refused, sent);
		Ok(None)
	}

	/// Finish [`Self::sync_namespace`]'s advertisement once its stream opened, or gave up.
	pub(in crate::ietf::publisher) fn advertised(
		&self,
		ns: &mut Namespaces,
		advertise: Advertise,
		stream: Option<Stream<Transport, Version>>,
	) -> Result<(), Error> {
		let Advertise {
			suffix,
			path,
			advert,
			auth,
			wanted,
		} = advertise;
		let refused = self.advertise_namespace(ns, &path, suffix.clone(), advert.params(), auth, stream)?;
		let sent = Self::requested(ns, &suffix, advert);
		Self::record(ns, &suffix, wanted, refused, sent);
		Ok(())
	}

	/// What the peer holds once a PUBLISH_NAMESPACE request was made, withdrawn, or refused.
	pub(in crate::ietf::publisher) fn requested(ns: &mut Namespaces, suffix: &crate::Path, advert: Advert) -> Advert {
		// Drive the first write too, and keep reading once idle for the peer's end or an
		// unexpected message.
		if ns.requests.contains_key(suffix) {
			ns.woken.suffixes.lock().unwrap().push(suffix.clone());
		}
		// The peer can reject a fresh PUBLISH_NAMESPACE or an update, which leaves
		// no request behind. Record each buffered advertisement now, so withdrawal
		// cancels it even before its first message leaves.
		match ns.requests.contains_key(suffix) {
			true => advert,
			false => Advert::None,
		}
	}

	/// Record what was `sent` for one namespace the peer should hold if `wanted`.
	pub(in crate::ietf::publisher) fn record(
		ns: &mut Namespaces,
		suffix: &crate::Path,
		wanted: bool,
		refused: Refused,
		sent: Advert,
	) {
		// A refusal past the clock's range outranks the retry timer; anything else the peer
		// should hold and does not comes back on one.
		let watch = ns.watched.get_mut(suffix).expect("watched");
		watch.refused = refused;
		watch.deferred = wanted && !sent.wanted() && refused.pending();
		watch.sent = sent;
	}

	/// Buffer a PUBLISH_NAMESPACE on `stream`, the one [`Opening`] got for it, and register
	/// that with the announce loop, so a withdrawal never waits for send credit or the
	/// peer's answer.
	pub(in crate::ietf::publisher) fn advertise_namespace(
		&self,
		ns: &mut Namespaces,
		path: &crate::Path,
		suffix: crate::Path,
		params: ietf::AdvertParams,
		auth: Option<crate::auth::Credential>,
		stream: Option<Stream<Transport, Version>>,
	) -> Result<Refused, Error> {
		let Some(mut request) = stream else {
			tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), path), "no stream for the advertisement");
			return Ok(Refused::No);
		};
		let request_id = self.control.next_request_id();
		if let Err(err) = request.writer.buffer_message(
			ietf::PublishNamespace::ID,
			&ietf::PublishNamespace {
				request_id,
				track_namespace: path.clone(),
				params,
				authorization_token: auth.as_ref().and_then(|auth| self.request_token(auth)),
			},
		) {
			tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), path), %err, "advertisement failed");
			return Ok(ns.watched.get_mut(&suffix).expect("watched").lapsed(self.runtime.now()));
		}
		ns.requests.insert(
			suffix.clone(),
			NamespaceRequest {
				messages: super::request_stream::Messages::new(self.session.clone()),
				answer: None,
				path: path.clone(),
				stream: request,
				auth,
				accepted: false,
				queued: false,
				pending: Some(NamespacePending::Writing { _auth: None }),
				waker: ns.woken.waker(suffix),
				park: kio::Park::default(),
			},
		);
		Ok(Refused::No)
	}

	/// What the peer should hold for one namespace: the advertisement, and the auth its
	/// PUBLISH_NAMESPACE request carries. `None` when the namespace is not watched.
	///
	/// Nothing our grant does not cover reaches the wire, and a shrink withdraws it. Only a
	/// request carries an auth, and only one this session's handle issued: any other route
	/// is advertised under the session's scope.
	pub(in crate::ietf::publisher) fn offer(
		&self,
		ns: &Namespaces,
		suffix: &crate::Path,
		path: &crate::Path,
	) -> Option<(Advert, Option<crate::auth::Credential>)> {
		let watch = ns.watched.get(suffix)?;
		let advert = match ns.permitted(path) {
			true => self.select(&watch.route, &ns.peer),
			false => Advert::None,
		};
		let auth = match (&ns.target, advert.wanted()) {
			(Target::Requests, true) => watch
				.route
				.auth
				.as_ref()
				.filter(|auth| self.auth.token(auth).is_some())
				.cloned(),
			_ => None,
		};
		Some((advert, auth))
	}

	/// The `AUTHORIZATION TOKEN` a request names `auth` with, by value.
	pub(in crate::ietf::publisher) fn request_token(
		&self,
		auth: &crate::auth::Credential,
	) -> Option<super::token::RequestToken> {
		let token = self.auth.token(auth)?;
		Some(super::token::RequestToken(crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: token.to_vec(),
		}))
	}

	/// Drop queued updates that no longer have anything to send, so the next one to take
	/// a request ID is one that will use it: drafts before 17 require the next ID.
	///
	/// Returns the namespaces whose update would now name another original publisher,
	/// which no update may carry: the caller syncs them, withdrawing and advertising again.
	pub(in crate::ietf::publisher) fn prune_updates(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
	) -> Vec<crate::Path> {
		let mut rerooted = Vec::new();
		while let Some(suffix) = ns.updates.front() {
			let mut reroots = false;
			let wants = ns.requests.get(suffix).is_some_and(|request| {
				request.queued
					&& request.pending.is_none()
					&& ns.watched.get(suffix).is_some_and(|watch| {
						self.offer(ns, suffix, &prefix.rejoin(suffix))
							.is_some_and(|(advert, auth)| {
								reroots = advert.reroots(&watch.sent);
								!reroots && advert.wanted() && (advert != watch.sent || auth != request.auth)
							})
					})
			});
			if wants {
				break;
			}
			let suffix = ns.updates.pop_front().expect("checked non-empty");
			if let Some(request) = ns.requests.get_mut(&suffix) {
				request.queued = false;
			}
			if reroots {
				rerooted.push(suffix);
			}
		}
		rerooted
	}

	/// Send the update waiting at the front of the queue with `request_id`: REQUEST_UPDATE
	/// on the request that carries the namespace, with only what changed since the peer's
	/// copy. Its answer arrives through [`Self::poll_answer`] while the loop carries on.
	///
	/// One update is outstanding per request, which satisfies any MAX_REQUEST_UPDATES the
	/// peer set without reading it. It never names another original publisher:
	/// [`Self::prune_updates`] sends that through [`Self::sync_namespace`] instead.
	pub(in crate::ietf::publisher) fn send_update(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
		request_id: RequestId,
	) -> Result<(), Error> {
		let suffix = ns.updates.pop_front().expect("allocated for a queued update");
		let Some((advert, auth)) = self.offer(ns, &suffix, &prefix.rejoin(&suffix)) else {
			return Ok(());
		};
		let (Some(request), Some(watch)) = (ns.requests.get_mut(&suffix), ns.watched.get_mut(&suffix)) else {
			return Ok(());
		};
		request.queued = false;
		let mut update = match (advert.params().cluster, watch.sent.params().cluster) {
			(Some(next), Some(held)) => ietf::PublishNamespaceUpdate::between(request_id, &held, &next),
			_ => ietf::PublishNamespaceUpdate {
				request_id,
				hops: None,
				cost: None,
				authorization_token: None,
			},
		};
		if auth != request.auth {
			update.authorization_token = auth.as_ref().and_then(|auth| self.request_token(auth));
		}
		tracing::debug!(broadcast = %crate::path::Rooted(self.origin.root(), &request.path), "publish_namespace update");
		let written = request
			.stream
			.writer
			.buffer_message(ietf::PublishNamespaceUpdate::ID, &update);
		if let Err(err) = written {
			// An unencodable update ends only this advertisement; the retry re-offers it
			// fresh, carrying the complete parameters.
			tracing::debug!(%err, "publish_namespace update not sent");
			self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
			if let Some(watch) = ns.watched.get_mut(&suffix) {
				watch.refused = Refused::No;
				watch.deferred = Refused::No.pending();
				watch.sent = Advert::None;
			}
			return Ok(());
		}

		// Keep one buffered update until the peer answers it.
		request.pending = Some(NamespacePending::Writing {
			_auth: std::mem::replace(&mut request.auth, auth),
		});
		watch.sent = advert;
		// Marked woken, so the loop's next pass reads the answer it may already have.
		ns.woken.suffixes.lock().unwrap().push(suffix);
		Ok(())
	}

	/// Flush writes and read answers, polling only the requests that woke.
	pub(in crate::ietf::publisher) fn poll_answer(
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		inflight: &mut VecDeque<(crate::clock::Instant, crate::Path)>,
		woken: &Arc<Woken>,
		now: crate::clock::Instant,
		waiter: &kio::Waiter,
	) -> Poll<(crate::Path, Result<Answer, Error>)> {
		// Registered before the take, so a wake landing between them is not lost.
		*woken.owner.lock().unwrap() = Some(waiter.waker().clone());
		let mut suffixes = std::mem::take(&mut *woken.suffixes.lock().unwrap());
		while let Some(suffix) = suffixes.pop() {
			let Some(request) = requests.get_mut(&suffix) else {
				continue;
			};
			// Parked on the request, so its registrations outlive this pass while it waits.
			let cx = std::task::Context::from_waker(&request.waker);
			let answer = request.park.poll(&cx, |waiter| {
				let written = request.stream.writer.poll_flush(waiter);
				if matches!(&written, Poll::Ready(Ok(())))
					&& matches!(request.pending, Some(NamespacePending::Writing { .. }))
				{
					let deadline = now.saturating_add(ADVERTISE_TIMEOUT);
					request.pending = Some(NamespacePending::Answer(deadline));
					inflight.push_back((deadline, suffix.clone()));
				}
				match written {
					Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
					Poll::Ready(Ok(())) if request.answer.is_some() => Poll::Ready(Ok(request.answer.take())),
					_ => loop {
						let answer = request.messages.poll_next(&mut request.stream.reader, waiter);
						match answer {
							Poll::Ready(Ok(Some(_))) if request.answer.is_some() => {
								break Poll::Ready(Err(request.messages.failed(Error::UnexpectedMessage)));
							}
							Poll::Ready(Ok(Some(framed)))
								if written.is_pending() && framed.0 == ietf::RequestOk::ID =>
							{
								// An early OK must not admit another update or replacement behind
								// this blocked write. Keep one, while still reading peer terminals.
								request.answer = Some(framed);
							}
							answer => break answer,
						}
					},
				}
			});
			if let Poll::Ready(answer) = answer {
				// The rest stay woken for the next pass, and so does this one, whose park let go.
				woken.suffixes.lock().unwrap().append(&mut suffixes);
				let answer = answer.and_then(|answer| {
					if answer.is_some() && request.pending.is_none() {
						return Err(request.messages.failed(Error::UnexpectedMessage));
					}
					Ok(answer.map_or(Answer::Ended, Answer::Message))
				});
				woken.suffixes.lock().unwrap().push(suffix.clone());
				return Poll::Ready((suffix, answer));
			}
		}
		while let Some((deadline, suffix)) = inflight.front() {
			let current = matches!(
				requests.get(suffix).and_then(|request| request.pending.as_ref()),
				Some(NamespacePending::Answer(at)) if at == deadline
			);
			if current && now < *deadline {
				break;
			}
			let (_, suffix) = inflight.pop_front().expect("just peeked");
			if current {
				return Poll::Ready((suffix, Ok(Answer::Late)));
			}
		}
		Poll::Pending
	}

	/// Apply an advertisement or update's answer: an OK keeps the namespace, and a
	/// REQUEST_ERROR closed the stream and withdrew the advertisement (moq-transport Section
	/// 9.5.1), so the request is dropped and the retry re-offers it fresh. An unanswered
	/// update is dropped the same way, since a peer that ignored it cannot be assumed to hold
	/// either version, and so is one the peer cancelled instead of answering. An idle
	/// advertisement the peer ends waits out its own growing backoff before coming back.
	///
	/// Returns the advertisement an OK leaves to make, as [`Self::sync_namespace`] does.
	pub(in crate::ietf::publisher) fn answered(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
		suffix: crate::Path,
		answer: Result<Answer, Error>,
	) -> Result<Option<Advertise>, Error> {
		let Some(request) = ns.requests.get_mut(&suffix) else {
			return Ok(None);
		};
		let initial = !request.accepted;
		let idle = request.pending.take().is_none();
		let absolute = self.origin.root().rejoin(&request.path);

		// A reset stream ends only this request, like a FIN; a malformed answer is the peer's
		// violation and still ends the loop.
		let answer = match answer {
			Err(err) if !super::subscriber::is_protocol_violation(&err) => {
				tracing::debug!(broadcast = %absolute, %err, "advertisement stream ended");
				Answer::Ended
			}
			answer => answer?,
		};
		let refused = match answer {
			Answer::Late => {
				tracing::debug!(broadcast = %absolute, "no answer to the advertisement");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				Refused::No
			}
			Answer::Ended if idle || initial => {
				tracing::debug!(broadcast = %absolute, "advertisement ended");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				let now = self.runtime.now();
				ns.watched
					.get_mut(&suffix)
					.map_or(Refused::No, |watch| watch.lapsed(now))
			}
			Answer::Ended => {
				tracing::debug!(broadcast = %absolute, "update cancelled");
				// The peer closed its side; closing ours completes the withdrawal.
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
				Refused::No
			}
			Answer::Message(super::request_stream::Framed(type_id, body)) => {
				match type_id {
					ietf::RequestOk::ID => {
						let msg: ietf::RequestOk = body
							.message(self.version)
							.map_err(|err| request.messages.failed(err.into()))?;
						tracing::debug!(msg = ?msg, "publish_namespace ok");
						request.accepted = true;
						// Taken: the next refusal starts its wait over.
						if let Some(watch) = ns.watched.get_mut(&suffix) {
							watch.reoffer = REOFFER_BASE;
						}
						// Whatever changed while it was in flight goes out next.
						return self.sync_namespace(ns, &suffix, &prefix.rejoin(&suffix));
					}
					ietf::RequestError::ID => {
						let msg: ietf::RequestError = body
							.message(self.version)
							.map_err(|err| request.messages.failed(err.into()))?;
						tracing::warn!(msg = ?msg, "publish_namespace error");
						// The peer closed its side; closing ours completes the withdrawal.
						self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix.clone())?;
						let now = self.runtime.now();
						ns.watched
							.get_mut(&suffix)
							.map_or(Refused::No, |watch| watch.declined(msg.retry_interval, now))
					}
					_ => return Err(request.messages.failed(Error::UnexpectedMessage)),
				}
			}
		};

		if let Some(watch) = ns.watched.get_mut(&suffix) {
			watch.refused = refused;
			watch.deferred = refused.pending();
			watch.sent = Advert::None;
		}
		Ok(None)
	}

	pub(in crate::ietf) fn stats(&self) -> &crate::stats::Session {
		self.origin.stats()
	}

	/// Withdraw an advertised namespace: NAMESPACE_DONE inline, buffered for the loop to
	/// flush, or end the request that carried it.
	pub(in crate::ietf::publisher) fn withdraw_namespace(
		&self,
		target: &mut Target,
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		suffix: crate::Path,
	) -> Result<(), Error> {
		match target {
			Target::Requests => {
				if let Some(request) = requests.remove(&suffix) {
					end_request(request.stream);
				}
			}
			Target::Inline(stream) => {
				stream
					.writer
					.buffer_message(ietf::NamespaceDone::ID, &ietf::NamespaceDone { suffix })?;
			}
		}
		Ok(())
	}

	/// Close out every open PUBLISH_NAMESPACE request. A no-op for a loop whose entries
	/// ride the SUBSCRIBE_NAMESPACE stream itself, which retracts them by ending.
	pub(in crate::ietf::publisher) fn withdraw_requests(
		&self,
		target: &mut Target,
		requests: &mut HashMap<crate::Path, NamespaceRequest>,
		watched: &mut HashMap<crate::Path, Watched>,
	) {
		let suffixes: Vec<crate::Path> = match target {
			Target::Requests => requests.keys().cloned().collect(),
			Target::Inline(_) => watched
				.iter()
				.filter(|(_, watch)| watch.sent.wanted())
				.map(|(suffix, _)| suffix.clone())
				.collect(),
		};
		for suffix in suffixes {
			let _ = self.withdraw_namespace(target, requests, suffix.clone());
			if let Some(watch) = watched.get_mut(&suffix) {
				watch.sent = Advert::None;
			}
		}
	}

	/// [`PublishNamespaces`] as a future, for tests.
	#[cfg(test)]
	pub async fn run_publish_namespaces(self) -> Result<(), Error> {
		let mut run = PublishNamespaces::new(self);
		kio::wait(|waiter| run.poll(waiter)).await
	}

	/// Handle a SUBSCRIBE_NAMESPACE on its bidi stream.
	///
	/// All the announce state is local to this task (mirroring `lite::Publisher`'s
	/// announce handling): whatever this subscription advertised is withdrawn
	/// when its stream ends. Every match is a NAMESPACE on this stream, whatever the
	/// peer's SETUP said.
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn run_subscribe_namespace_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
	) -> Result<(), Error> {
		let gate = crate::auth::Gate::new(
			self.auth.clone(),
			msg.namespace.clone(),
			crate::auth::Direction::Publish,
		);
		self.serve_subscribe_namespace_stream(stream, msg, gate).await
	}

	/// Await [`NamespaceServe`].
	#[cfg(test)]
	pub(in crate::ietf::publisher) async fn serve_subscribe_namespace_stream(
		self,
		stream: Stream<Transport, Version>,
		msg: ietf::SubscribeNamespace,
		gate: crate::auth::Gate,
	) -> Result<(), Error> {
		let mut serve = NamespaceServe::new(self, stream, msg, gate);
		kio::wait(|waiter| serve.poll(waiter)).await
	}

	/// Our publish permit as it stands now, with the auth epoch it was read at.
	pub(in crate::ietf::publisher) fn permit_now(
		&self,
		gate: Option<&crate::auth::Gate>,
	) -> (crate::auth::Permit, u64) {
		let mut epoch = 0;
		let permit = match gate {
			Some(gate) => gate.poll_permit(&mut epoch, &kio::Waiter::noop()),
			None => self
				.auth
				.poll_permit(crate::auth::Direction::Publish, &mut epoch, &kio::Waiter::noop()),
		};
		match permit {
			Poll::Ready(permit) => (permit, epoch),
			Poll::Pending => (Default::default(), 0),
		}
	}

	/// The routes an announce cursor holds right now, without waiting for more.
	///
	/// A route announced and retracted within the snapshot is left out, and a repeat
	/// keeps its latest metadata, so each path appears once.
	pub(in crate::ietf::publisher) fn snapshot(announced: &mut crate::origin::Feed) -> Vec<crate::announce::Announce> {
		let mut initial = std::collections::BTreeMap::new();
		while let Some(event) = announced.try_next() {
			match event {
				crate::origin::RouteEvent {
					kind:
						crate::origin::RouteKind::Start
						| crate::origin::RouteKind::Update
						| crate::origin::RouteKind::Restart,
					announce: update,
				} => {
					initial.insert(update.prefix.clone(), update);
				}
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
					announce: update,
				} => {
					initial.remove(&update.prefix);
				}
			}
		}
		initial.into_values().collect()
	}

	/// Answer an admitted namespace update: move to the prefix it names, if that is new,
	/// then acknowledge it, buffered for the loop to flush. Returns whether the prefix moved.
	pub(in crate::ietf::publisher) fn rescope(
		&self,
		ns: &mut Namespaces,
		prefix: &mut crate::Path,
		announced: &mut crate::origin::Feed,
		next: Option<crate::Path>,
	) -> Result<bool, Error> {
		let moved = match next.filter(|next| next != prefix) {
			Some(next) => {
				// DONE still names the old prefix. After OK every suffix is relative to the
				// new prefix, so replay the new cursor only after acknowledging.
				let held: Vec<_> = ns
					.watched
					.iter()
					.filter(|(_, watch)| watch.sent.wanted())
					.map(|(suffix, _)| suffix.clone())
					.collect();
				for suffix in held {
					self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix)?;
				}
				ns.watched.clear();
				*prefix = next;
				*announced = self.announced(prefix, &ns.peer, ns.hidden);
				true
			}
			None => false,
		};
		let stream = ns.target.stream().expect("update has a stream");
		stream.writer.buffer_message(
			ietf::RequestOk::ID,
			&ietf::RequestOk {
				largest: None,
				active: None,
			},
		)?;
		Ok(moved)
	}

	/// Reconcile what the peer holds with one route (un)announce. Returns the advertisement
	/// left to make, as [`Self::sync_namespace`] does.
	pub(in crate::ietf::publisher) fn apply_update(
		&self,
		ns: &mut Namespaces,
		prefix: &crate::Path,
		update: crate::announce::Announce,
		active: bool,
	) -> Result<Option<Advertise>, Error> {
		let suffix = update.prefix;
		let path = prefix.rejoin(&suffix);

		if active {
			// A repeat for a live suffix is a metadata update: keep the
			// peer's refusal state and re-run the selection.
			match ns.watched.get_mut(&suffix) {
				Some(watch) => watch.route = update.route,
				None => {
					ns.watched.insert(suffix.clone(), Watched::new(update.route));
				}
			}
			self.sync_namespace(ns, &suffix, &path)
		} else {
			// Only close out namespaces the peer actually saw.
			let held = ns.watched.remove(&suffix).is_some_and(|watch| watch.sent.wanted());
			if held {
				tracing::debug!(route = %crate::path::Rooted(self.origin.root(), &path), "namespace_done");
				self.withdraw_namespace(&mut ns.target, &mut ns.requests, suffix)?;
			}
			Ok(None)
		}
	}
}

/// The track's end, shared by a subscription's group writers so the one serving the end's
/// group can carry the END_OF_TRACK inline.
#[derive(Default)]
pub(super) struct Terminal {
	pub(in crate::ietf::publisher) end: OnceLock<track::Position>,
	/// A group stream carrying the marker was acknowledged, so no standalone one is needed.
	pub(in crate::ietf::publisher) sent: AtomicBool,
}

pub(super) struct SubscriptionFill {
	pub(in crate::ietf::publisher) fill: FillServe,
	pub(in crate::ietf::publisher) largest: Option<Location>,
	pub(in crate::ietf::publisher) request_id: RequestId,
	pub(in crate::ietf::publisher) track: track::Consumer,
	pub(in crate::ietf::publisher) ranking: Ranking<GroupOf<Transport>>,
	pub(in crate::ietf::publisher) opened: Arc<AtomicU64>,
}

/// The current group's tail, even when its head was filled rather than arrived live.
pub(super) struct FillTail {
	pub(in crate::ietf::publisher) start: Location,
	pub(in crate::ietf::publisher) fetch: track::Fetching,
}

/// The stream serving a subscription's highest group, as it was opened.
pub(super) struct LiveGroup {
	pub(in crate::ietf::publisher) key: u64,
	pub(in crate::ietf::publisher) slice: GroupSlice,
	pub(in crate::ietf::publisher) fate: Arc<OnceLock<Fate>>,
}

/// How a group's stream ended, unset while it still owes objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fate {
	/// A narrowing gave it up before its FIN.
	Retired,
	/// It sent every object it covers, then its FIN.
	Finished,
}

/// The stream carrying on from the last fill, in the group just below the floor it raised.
pub(super) struct Filled {
	pub(in crate::ietf::publisher) start: Location,
	pub(in crate::ietf::publisher) fate: Arc<OnceLock<Fate>>,
}

/// Resolve a request's broadcast while the peer still wants the answer, `None` once the
/// requester withdraws or the session closes.
pub(super) struct Resolve {
	pub(in crate::ietf::publisher) session: Transport,
	pub(in crate::ietf::publisher) fin_cancels: bool,
	pub(in crate::ietf::publisher) path: crate::Path,
	state: ResolveState,
}

#[kio::machine(self.state: ResolveState)]
impl Resolve {
	pub(in crate::ietf::publisher) fn new(session: Transport, path: crate::Path, fin_cancels: bool) -> Self {
		Self {
			session,
			path,
			fin_cancels,
			state: ResolveState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		selected: Option<crate::broadcast::Consumer>,
	) -> Poll<Result<Option<crate::broadcast::Consumer>, Error>> {
		if let Some(broadcast) = selected {
			return Poll::Ready(Ok(Some(broadcast)));
		}
		let origin = wait!(Origin => match publisher.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter) {
			Poll::Ready(()) => Poll::Ready(None),
			Poll::Pending => publisher.poll_serving_origin(waiter).map(Some),
		});
		let Some(origin) = origin else {
			return Poll::Ready(Ok(None));
		};
		// The immediate lookup: answering a peer never starts discovery of its own.
		let requesting: kio::Pending<crate::model::origin::Lookup> = origin.lookup(self.path.clone(), None);
		let found = wait!(Lookup => match publisher.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter) {
			Poll::Ready(()) => Poll::Ready(None),
			Poll::Pending => requesting.poll_ok(waiter).map(Some),
		});
		Poll::Ready(found.transpose())
	}
}

/// Admit a request for what we publish that may carry a session token, keeping its stream
/// credit while a token it waits on verifies. One the scope already covers goes on at once (see
/// [`crate::auth::Gate::present`]).
pub(super) struct Admit {
	pub(in crate::ietf::publisher) session: Transport,
	pub(in crate::ietf::publisher) fin_cancels: bool,
	/// Held by the verification, so the request keeps its stream credit until it ends.
	pub(in crate::ietf::publisher) credit: kio::Producer<()>,
	state: AdmitState,
}

pub(super) enum AdmitState {
	/// No token to wait on, or its verdict admitted.
	Admitted,
	Verifying(crate::auth::RequestVerdict),
	/// Withdrawn while verifying: the stream is owed until the acceptor lets go of it.
	Releasing,
}

impl Admit {
	pub(in crate::ietf::publisher) fn new(
		publisher: &Publisher,
		gate: &origin::Admission,
		token: Option<super::token::RequestToken>,
		fin_cancels: bool,
	) -> Self {
		let credit = kio::Producer::<()>::default();
		let hold: crate::auth::Hold = Arc::new(credit.consume());
		let state = match token.and_then(|token| gate.auth.present(token.0, Some(hold), gate.pending())) {
			Some(verdict) => AdmitState::Verifying(verdict),
			None => AdmitState::Admitted,
		};
		Self {
			session: publisher.session.clone(),
			fin_cancels,
			credit,
			state,
		}
	}

	/// Ready with whether to serve the request, false once the requester withdrew it, or
	/// with the refusal to answer it with.
	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		gate: &mut origin::Admission,
	) -> Poll<std::result::Result<bool, crate::auth::Refusal>> {
		if let AdmitState::Verifying(verdict) = &self.state {
			if publisher
				.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter)
				.is_ready()
			{
				self.state = AdmitState::Releasing;
			} else {
				let answer = ready!(verdict.poll_grant(waiter));
				ready!(gate.poll_select(waiter))?;
				self.state = AdmitState::Admitted;
				gate.auth.admit(answer)?;
			}
		}
		match self.state {
			AdmitState::Admitted => {
				if gate.pending()
					&& publisher
						.poll_withdrawn(&mut self.session, stream, self.fin_cancels, waiter)
						.is_ready()
				{
					return Poll::Ready(Ok(false));
				}
				ready!(gate.poll_select(waiter))?;
				Poll::Ready(Ok(true))
			}
			AdmitState::Verifying(_) => unreachable!("answered above"),
			AdmitState::Releasing => {
				ready!(publisher.poll_released(waiter, &self.credit));
				Poll::Ready(Ok(false))
			}
		}
	}
}

/// Pending until the gate settles the tokens that might admit the request, then why it no
/// longer allows it, if it doesn't.
pub(super) fn poll_gate_refusal(gate: &mut crate::auth::Gate, waiter: &kio::Waiter) -> Poll<Option<Error>> {
	ready!(gate.poll_ready(waiter));
	Poll::Ready(match gate.poll_refused(waiter) {
		Poll::Ready(err) => Some(err),
		Poll::Pending => None,
	})
}

/// A request stream's answer, finished and waiting for the peer to acknowledge it, while the
/// requester's side stays open.
pub(super) struct Answered {
	pub(in crate::ietf::publisher) _reader: crate::coding::Reader<crate::transport::boxed::RecvStream, Version>,
	pub(in crate::ietf::publisher) closing: crate::coding::Closing<crate::transport::boxed::SendStream, Version>,
}

impl Answered {
	/// Finish `stream`'s answer, or `None` once that failed: a peer dropping the stream first
	/// is a normal end.
	pub(in crate::ietf::publisher) fn new(stream: Stream<Transport, Version>) -> Option<Self> {
		let Stream { reader, writer } = stream;
		let closing = writer.closing().ok()?;
		Some(Self {
			_reader: reader,
			closing,
		})
	}
}

/// [`PrepareFetch`] owning the track it reads until it is ready.
pub(super) struct FetchPreparing {
	pub(in crate::ietf::publisher) track: track::Consumer,
	pub(in crate::ietf::publisher) prepare: PrepareFetch,
}

/// The track [`FetchPreparing`] read, with what it found or the refusal and its reason.
pub(super) type Prepared = (track::Consumer, Result<PreparedFetch, (Error, String)>);

impl FetchPreparing {
	pub(in crate::ietf::publisher) fn new(
		track: track::Consumer,
		range: FetchRange,
		largest_filter: Option<Filter>,
		joined: bool,
		priority: i8,
		compression: bool,
	) -> Self {
		let prepare = PrepareFetch::new(&track, range, largest_filter, joined, priority, compression);
		Self { track, prepare }
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Prepared> {
		let prepared = ready!(self.prepare.poll(waiter, &self.track));
		Poll::Ready((self.track.clone(), prepared))
	}
}

/// What a joining FETCH inherits from the subscription it names.
pub(super) type JoinedFetch = (
	Location,
	track::Consumer,
	crate::auth::Publication,
	Ranking<GroupOf<Transport>>,
);

/// A joining FETCH's subscription, or the refusal to answer the FETCH with.
pub(super) type JoinAnswer = Result<JoinedFetch, JoinRefusal>;

/// Why a joining FETCH is refused.
pub(super) enum JoinRefusal {
	/// It names no subscription, on draft 18: INVALID_JOINING_REQUEST_ID, a code no
	/// [`Error`] names. Later drafts say DOES_NOT_EXIST instead.
	InvalidJoiningRequestId,
	/// Any other refusal, with its reason.
	Error(Error, &'static str),
}

/// Resolve the subscription a joining FETCH names to its saved start, or the refusal to
/// answer the FETCH with.
///
/// Request streams can arrive out of order, so this waits on the subscription's
/// registration, while bounding the lifetime of a request whose subscription never arrives
/// or resolves.
pub(super) struct Joining {
	/// The subscription registered and is still resolving.
	pub(in crate::ietf::publisher) pending: bool,
	pub(in crate::ietf::publisher) deadline: crate::clock::Deadline,
}

impl Joining {
	pub(in crate::ietf::publisher) fn new(runtime: &crate::clock::Deadlines) -> Self {
		Self {
			pending: false,
			deadline: crate::clock::Deadline::after(runtime, Duration::from_secs(10)),
		}
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		publisher: &Publisher,
		stream: &mut Stream<Transport, Version>,
		finished: &mut bool,
		messages: &mut super::request_stream::Messages,
		subscribe_id: RequestId,
	) -> Poll<Result<JoinAnswer, Error>> {
		let joined = 'joined: {
			// The request reader is what the subscriber resets; a FIN does not cancel a FETCH
			// (see `FetchOpen::poll`).
			if super::request_stream::poll_cancel(stream, finished, messages, false, waiter).is_ready() {
				break 'joined Err(Error::Stream(StreamError::Cancel));
			}
			let pending = &mut self.pending;
			let joins = publisher.joins.poll(waiter, |joins| match joins.get(&subscribe_id) {
				Some(Some(_)) => Poll::Ready(()),
				Some(None) => {
					*pending = true;
					Poll::Pending
				}
				None if *pending => Poll::Ready(()),
				None => Poll::Pending,
			});
			if let Poll::Ready(joins) = joins {
				break 'joined Ok(joins.get(&subscribe_id).cloned().flatten());
			}
			if self.deadline.poll(waiter).is_ready() {
				break 'joined if self.pending { Err(Error::Timeout) } else { Ok(None) };
			}
			return Poll::Pending;
		};
		let refusal = match joined {
			Err(Error::Timeout) => JoinRefusal::Error(Error::Timeout, "subscription not ready"),
			Err(err) => return Poll::Ready(Err(err)),
			Ok(Some(Joined::Group {
				end,
				cache,
				namespace,
				ranking,
				..
			})) => return Poll::Ready(Ok(Ok((end, cache, namespace, ranking)))),
			Ok(None) => match publisher.version {
				Version::Draft18 => JoinRefusal::InvalidJoiningRequestId,
				_ => JoinRefusal::Error(Error::Stream(StreamError::NotFound), "no such subscription"),
			},
			Ok(Some(Joined::Unsupported)) => {
				JoinRefusal::Error(Error::Stream(StreamError::NotSupported), "joining filter not supported")
			}
			Ok(Some(Joined::Empty)) => JoinRefusal::Error(Error::InvalidRange, "no objects at subscription start"),
		};
		Poll::Ready(Ok(Err(refusal)))
	}
}

/// A standalone FETCH's range, until its track resolves.
pub(super) struct FetchRequest {
	pub(in crate::ietf::publisher) namespace: crate::Path,
	pub(in crate::ietf::publisher) track: std::borrow::Cow<'static, str>,
	pub(in crate::ietf::publisher) start: Location,
	pub(in crate::ietf::publisher) end: Location,
	/// Draft-22's filter, resolved against the Largest Object once the track is read.
	pub(in crate::ietf::publisher) largest_filter: Option<Filter>,
}

/// What an admitted FETCH stays held to while its groups load and its response is written.
///
/// A joining one is refused if its subscription ends before FETCH_OK. After that the head is
/// already held and the requester can still cancel, so it finishes on its own authority: the
/// gate.
pub(super) struct Admitted {
	pub(in crate::ietf::publisher) gate: crate::auth::Gate,
	/// The subscription a joining FETCH is refused without, until FETCH_OK.
	pub(in crate::ietf::publisher) subscription: Option<RequestId>,
	pub(in crate::ietf::publisher) ranking: Ranking<GroupOf<Transport>>,
}

impl Admitted {
	pub(in crate::ietf::publisher) fn new(
		gate: crate::auth::Gate,
		subscription: Option<RequestId>,
		ranking: Ranking<GroupOf<Transport>>,
	) -> Self {
		Self {
			gate,
			subscription,
			ranking,
		}
	}

	/// Whether a joining FETCH's subscription ended.
	pub(in crate::ietf::publisher) fn unsubscribed(&self, publisher: &Publisher, waiter: &kio::Waiter) -> bool {
		self.subscription.is_some_and(|id| {
			publisher
				.joins
				.poll(waiter, |joins| match joins.contains_key(&id) {
					true => Poll::Pending,
					false => Poll::Ready(()),
				})
				.is_ready()
		})
	}
}
