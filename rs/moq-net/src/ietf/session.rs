use crate::driver::Transport;
use crate::origin;
use crate::transport::poll::Session as _;
use crate::{
	Error, Hop, SessionError, StreamError,
	coding::{Decode, DecodeError, Encode, Reader, Stream, StreamCodes as _, Writer},
	ietf::{self, FetchHeader, RequestId},
	setup,
	util::TaskSet,
};
use std::task::{Poll, ready};

use super::{
	Control, Message, Namespaces, PublishNamespaces, Publisher, PublisherConfig, RecvFill, RecvGroup, Subscriber,
	SubscriberConfig, Version, active_count, cluster, hidden, peer, request_stream::Reject, request_update, solicit,
	subscriber::is_protocol_violation,
};

type RecvStream = crate::transport::boxed::RecvStream;
type SendStream = crate::transport::boxed::SendStream;

/// Everything one moq-transport session needs to start.
pub struct Config {
	/// The runtime that arms the session's timers.
	pub runtime: crate::clock::Deadlines,

	/// Where the session's control traffic is counted, even with neither origin set.
	pub stats: crate::stats::Session,

	pub session: Transport,

	/// What the peer may make this session hold.
	pub limits: crate::session::Limits,

	/// Whether we dialed, which sets the request-id parity.
	pub client: bool,

	/// Traffic stats are attributed through these origin handles: tag them with
	/// `origin::{Consumer, Producer}::with_stats` before calling [`start`].
	pub publish: Option<origin::Consumer>,
	pub subscribe: Option<origin::Producer>,

	/// The node id this end assigned the peer, which `Session::peer_node` reports: every
	/// route the session lands is attributed to it, and it stands in for split horizon
	/// when the peer declares none. See `Client::with_peer_node`; a peer that negotiates
	/// the MoQ Cluster extension declares its own, which wins for split horizon.
	pub peer_node: crate::NodeId,

	/// What crossing this link costs. Declared in our SETUP (see
	/// [`cluster::RELAY_COST`]) for the peer to charge, and charged locally on what the
	/// peer sends us. `None` declares nothing and charges whatever the peer declared,
	/// falling back to 1; that is what a server accepting a connection passes, since it
	/// has no per-peer configuration of its own.
	///
	/// A peer that does not negotiate the MoQ Cluster extension carries no route cost, so
	/// its routes cost this link alone.
	pub cost: Option<u64>,

	pub version: Version,

	/// The request path we advertise in our SETUP (clients on URL-less
	/// transports). A server passes `None`.
	pub path: Option<String>,

	/// The URI authority we advertise in our SETUP, under the same rules as `path`.
	pub authority: Option<String>,

	/// The connection credential our SETUP's `AUTHORIZATION TOKEN` option presents. A
	/// server passes `None`.
	pub token: Option<crate::setup::Token>,

	/// The peer's SETUP stream, when it was already read before [`start`] (a server
	/// that gated on the client's path via [`SetupAccept`]). It becomes the
	/// GOAWAY channel; `None` lets the uni loop read the SETUP itself.
	pub peer_setup_stream: Option<Reader<RecvStream, crate::Version>>,

	/// What that pre-read SETUP declared, so the session does not have to parse it
	/// twice. `None` when [`Self::peer_setup_stream`] is.
	pub peer_declared: Option<peer::Peer>,

	/// The session's auth handle, created before [`start`] so a server can take the
	/// peer's token requests during its handshake. moq-transport carries no AUTH, so it
	/// only verifies the tokens requests carry.
	pub auth: crate::auth::Link,

	/// Uni streams that arrived before that pre-read SETUP (see [`PeerSetup::early`]),
	/// classified by the session before it accepts any more.
	pub early_unis: Vec<Reader<RecvStream, crate::Version>>,

	/// The extensions our SETUP offers.
	pub extensions: crate::setup::Extensions,

	/// The Implementation our SETUP advertises, or `None` to omit it.
	pub implementation: Option<String>,

	/// Where the implementation the peer's SETUP advertises is published, once the uni loop
	/// reads it. A caller that pre-read the SETUP has already filled it.
	pub peer_implementation: crate::setup::PeerImplementation,
}

pub(crate) struct Driver {
	pub(crate) withdrawal: crate::session::Withdrawal,
	// Dispatched SUBSCRIBE and FETCH serves still owing the peer data.
	owed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
	direct: crate::session::Direct,
	machine: Machine,
	/// Keeps the test executor's registrations alive between polls of the future form.
	#[cfg(test)]
	park: Box<kio::Park>,
}

impl Drop for Driver {
	fn drop(&mut self) {
		close_direct_queue(&self.direct.queue);
	}
}

impl Driver {
	/// Whether withdrawals and dispatched serves have reached the peer.
	pub(crate) fn drained(&self) -> bool {
		self.withdrawal.drained() && self.owed.load(std::sync::atomic::Ordering::Relaxed) == 0
	}

	/// Direct single-session broadcast handle served by this driver.
	pub(crate) fn direct(&self) -> crate::session::Direct {
		self.direct.clone()
	}

	/// Run the session until it ends, with the error that ended it.
	pub(crate) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.machine.poll(waiter)
	}
}

#[cfg(test)]
impl std::future::Future for Driver {
	type Output = Result<(), Error>;
	fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
		let Self { machine, park, .. } = &mut *self;
		park.poll(cx, |waiter| machine.poll(waiter))
	}
}

/// Where the session is in its life.
enum Machine {
	/// Not polled yet. The session is built on the first poll, since until then the app
	/// may still take the peer's token requests.
	Start(Box<Launch>),
	Running(Box<Running>),
	Done,
}

impl Machine {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if matches!(self, Self::Start(_)) {
			let Self::Start(launch) = std::mem::replace(self, Self::Done) else {
				unreachable!("matched above");
			};
			*self = Self::Running(Box::new(launch.run()));
		}
		#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
		let Self::Running(running) = self else {
			panic!("session driver polled after it finished");
		};
		let res = ready!(running.poll(waiter));
		let Self::Running(running) = std::mem::replace(self, Self::Done) else {
			unreachable!("matched above");
		};
		running.finish(&res);
		Poll::Ready(res)
	}
}

/// Start the session's driver, returning it with the session-side GOAWAY halves and the count
/// of announce snapshots still landing, for [`crate::Session::poll_synced`].
pub fn start(config: Config) -> Result<(Driver, crate::goaway::Handle, kio::Consumer<usize>), Error> {
	let Config {
		runtime,
		stats,
		session,
		limits,
		client,
		publish,
		subscribe,
		peer_node,
		cost,
		version,
		path,
		authority,
		token,
		peer_setup_stream,
		peer_declared,
		auth,
		early_unis,
		extensions,
		implementation,
		peer_implementation,
	} = config;

	// GOAWAY wiring: the public Session holds one half (drain trigger, received
	// signal), the protocol tasks below hold the other.
	// A moq-transport client MUST send an empty New Session URI: it cannot tell a
	// server to open connections (draft-22 section 9.2).
	let (goaway_handle, goaway) = crate::goaway::Handle::new(!client);

	// Which prefixes to SUBSCRIBE_NAMESPACE, as for moq-lite: a client asks about what
	// its origin's readers watch, a server or relay link about its whole scope. Decided
	// now, so the origin's announce consumers never read as synced before a request goes
	// out. An unset half asks nothing.
	let (landing, synced) = crate::model::Landing::new();
	let subscribe = subscribe.map(|origin| origin.with_landing(landing));
	let discovery = subscribe
		.as_ref()
		.map(|origin| crate::discovery::Discovery::new(origin, client, runtime.clone()));

	// Our own Hop ID, taken from whichever origin the caller actually supplied so
	// every session out of this process stamps the same one and cross-session loop
	// detection works. Read BEFORE the placeholders below: their ids are random and
	// identify nothing, so declaring one would compare incoming paths against an
	// identity no other session shares.
	let self_origin = self_origin(publish.as_ref(), subscribe.as_ref());

	// Default and budget the subscribe origin once here so direct single-session
	// broadcasts share the exact same cache pool, budgets, and stats without pinning
	// the origin's driver.
	let collect = subscribe.is_none();
	let subscribe = subscribe
		.unwrap_or_else(|| origin::Producer::detached().with_stats(stats.clone()))
		.with_live_edges(limits.live_edges);

	let withdrawal = crate::session::Withdrawal::default();
	let owed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

	// What the peer declared in its SETUP. Seeded now when that stream was already
	// read (the legacy handshake, or a gated server accept), and filled by the uni
	// loop otherwise.
	let mut peer_setup = peer::PeerSetup::default().with_implementation(peer_implementation);
	let setup_read = peer_declared.is_some();
	match peer_declared {
		Some(declared) => peer_setup.set(declared),
		// A client is live before the server's SETUP, which follows its check of the
		// credential.
		None if client => peer_setup = peer_setup.accepting(auth.clone()),
		None => {}
	}

	let direct_queue = kio::Queue::new();
	let direct = crate::session::Direct {
		queue: direct_queue.clone(),
		params: subscribe.direct_params(),
		kinds: false,
		meta: false,
		live: Default::default(),
		collect,
	};

	let launch = Launch {
		auth,
		runtime,
		stats,
		session,
		limits,
		client,
		publish,
		subscribe,
		self_origin,
		peer_node,
		cost,
		version,
		setup: SetupParams {
			self_origin,
			cost,
			path,
			authority,
			token,
			implementation,
			extensions,
		},
		peer_setup_stream,
		early_unis,
		goaway,
		discovery,
		withdrawal: withdrawal.clone(),
		owed: owed.clone(),
		peer_setup,
		setup_read,
		direct: direct_queue,
	};

	Ok((
		Driver {
			withdrawal,
			owed,
			direct,
			machine: Machine::Start(Box::new(launch)),
			#[cfg(test)]
			park: Default::default(),
		},
		goaway_handle,
		synced,
	))
}

/// Close and drain a direct broadcast request queue so any unserved sources close cleanly.
fn close_direct_queue(queue: &kio::Queue<crate::session::DirectRequest>) {
	queue.close();
	while let Ok(Some(_)) = queue.try_pop() {}
}

/// What [`start`] hands the session to build on its first poll.
struct Launch {
	auth: crate::auth::Link,
	runtime: crate::clock::Deadlines,
	stats: crate::stats::Session,
	session: Transport,
	limits: crate::session::Limits,
	client: bool,
	publish: Option<origin::Consumer>,
	subscribe: origin::Producer,
	self_origin: Hop,
	peer_node: crate::NodeId,
	cost: Option<u64>,
	version: Version,
	setup: SetupParams,
	peer_setup_stream: Option<Reader<RecvStream, crate::Version>>,
	early_unis: Vec<Reader<RecvStream, crate::Version>>,
	goaway: crate::goaway::Protocol,
	discovery: Option<crate::discovery::Discovery>,
	withdrawal: crate::session::Withdrawal,
	owed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
	peer_setup: peer::PeerSetup,
	setup_read: bool,
	direct: kio::Queue<crate::session::DirectRequest>,
}

impl Launch {
	fn run(self) -> Running {
		let Self {
			auth,
			runtime,
			stats,
			session,
			limits,
			client,
			publish,
			subscribe,
			self_origin,
			peer_node,
			cost,
			version,
			setup,
			peer_setup_stream,
			early_unis,
			goaway,
			discovery,
			withdrawal,
			owed,
			peer_setup,
			setup_read,
			direct,
		} = self;

		// Released on any exit, so nothing waits on a token the session will never answer.
		let auth_close = AuthClose(auth.clone());
		// Decided once, before any Auth request can be accepted: the app took the requests
		// before running the driver, or the session answers itself.
		let _ = auth.acceptor();

		// moq-transport threads concrete origins through the publisher/subscriber.
		// An unset half gets an empty origin: an empty publish origin announces
		// nothing, and an empty subscribe origin issues no SUBSCRIBE_NAMESPACE.
		let publish = publish.unwrap_or_else(|| origin::Producer::detached().consume().with_stats(stats.clone()));
		// Counted for the peak only: stream credit bounds them.
		let subscriptions =
			crate::session::Slots::default().with_stats(publish.stats(), crate::stats::Cap::Subscriptions);
		let announces =
			crate::session::Slots::new(limits.announces).with_stats(subscribe.stats(), crate::stats::Cap::Announces);

		let tracks = crate::session::Slots::new(limits.tracks).with_stats(subscribe.stats(), crate::stats::Cap::Tracks);

		let control = Control::new(client);
		// Send SETUP and retain its writer for the session's lifetime. Only a failure
		// ends the session; the other halves report how it closed.
		let send_setup = SendSetup::new(
			session.clone(),
			version,
			setup,
			goaway.clone(),
			control.clone(),
			stats.clone(),
		);

		let linked = publish.link() != origin::Link::Local;
		let publisher = Publisher::new(PublisherConfig {
			runtime: runtime.clone(),
			session: session.clone(),
			origin: publish,
			control: control.clone(),
			peer_node,
			peer_setup: peer_setup.clone(),
			version,
			auth: auth.clone(),
			withdrawal,
			owed,
			subscriptions,
		});

		// Only the dialing side reports a publication outside its grant: a
		// server's publish origin is everything the peer may read, not what it
		// intends to push. So is a cluster link's, which serves every broadcast its
		// origin holds: a grant narrower than that only bounds what crosses.
		let enforce = (client && !linked).then(|| EnforceGrant::new(auth.clone(), publisher.clone()));

		let (tasks, task_set) = TaskSet::new();
		let subscriber = Subscriber::new(SubscriberConfig {
			runtime: runtime.clone(),
			session: session.clone(),
			origin: subscribe,
			control: control.clone(),
			peer_node,
			peer_setup: peer_setup.clone(),
			self_origin,
			cost,
			version,
			tasks,
			going_away: goaway.going_away().clone(),
			auth: auth.clone(),
			announces,
			tracks,
		});

		// When the peer's SETUP was pre-read (a gated server accept), monitor GOAWAY on
		// that stream here; otherwise `Unis` does it when the SETUP arrives on the wire.
		let goaway_recv = peer_setup_stream.map(|reader| {
			ReadGoaways::new(
				reader.with_stats(&stats).with_version(version),
				version,
				client,
				goaway.clone(),
			)
		});

		let unis = Unis::new(
			session.clone(),
			subscriber.clone(),
			UniSetup {
				peer: Some(peer_setup.clone()),
				read: setup_read,
				early: early_unis,
				client,
				version,
				goaway,
			},
		);
		let publish_namespaces = PublishNamespaces::new(publisher.clone());
		let dispatch = Dispatch::new(session.clone(), publisher, subscriber.clone(), version);
		// A transport without datagrams never delivers one.
		let datagrams = (session.max_datagram_size() != 0).then(|| Datagrams {
			session: session.clone(),
			subscriber: subscriber.clone(),
			version,
			held: Vec::new(),
			caught_up: true,
		});
		// Keep the session's SUBSCRIBE_NAMESPACE requests open as discovery decides, each on
		// its own stream; with no subscribe half, ask nothing.
		let namespaces = discovery.map(|discovery| Namespaces::new(subscriber.clone(), discovery));

		Running {
			race: Race {
				namespaces,
				publish_namespaces: Some(publish_namespaces),
				setup: Some(send_setup),
				enforce,
				goaway: goaway_recv,
				datagrams,
				dispatch: Some(dispatch),
				unis,
				direct,
				direct_broadcasts: kio::Tasks::new(),
				subscriber,
				tasks: task_set,
				session,
				version,
				stats,
			},
			ended: None,
			auth,
			auth_close,
		}
	}
}

/// A running session: its halves race until one fails or the task set drains.
struct Running {
	race: Race,
	/// How the race ended, once it did: what already arrived drains, then this is the result.
	ended: Option<Result<(), Error>>,
	auth: crate::auth::Link,
	auth_close: AuthClose,
}

impl Running {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = match &self.ended {
			Some(res) => res.clone(),
			None => {
				let res = ready!(self.race.poll(waiter));
				close_direct_queue(&self.race.direct);
				close(&mut self.race, &res);
				self.auth.close(match &res {
					Ok(()) => Error::Stream(StreamError::Cancel),
					Err(err) => err.clone(),
				});
				self.ended = Some(res.clone());
				res
			}
		};
		// Whichever side closed it, read what already arrived.
		ready!(self.race.unis.poll_drain(waiter));
		let _ = self.race.direct_broadcasts.poll(waiter);
		let _ = self.race.tasks.poll(waiter);
		if let Some(datagrams) = &mut self.race.datagrams {
			let _ = datagrams.poll(waiter, false);
			if !datagrams.caught_up {
				return Poll::Pending;
			}
		}
		self.race.subscriber.datagrams_routed();
		let _ = self.race.direct_broadcasts.poll(waiter);
		let _ = self.race.tasks.poll(waiter);
		for broadcast in self.race.direct_broadcasts.iter() {
			broadcast.close_source();
		}
		// Closed cleanly by dropping or draining: readers see what the peer's clean
		// close would have shown them.
		if self.race.session.closing().is_local() {
			self.race.subscriber.abort(&Error::Session(SessionError::Cancel));
		} else if let Err(err) = &res {
			// Every track this session was receiving ends with its error.
			self.race.subscriber.abort(err);
		}
		Poll::Ready(res)
	}

	/// Drop the halves, then release the auth handle.
	fn finish(self: Box<Self>, res: &Result<(), Error>) {
		let Self {
			race, auth, auth_close, ..
		} = *self;
		drop(race);
		auth.close(match res {
			Ok(()) => Error::Stream(StreamError::Cancel),
			Err(err) => err.clone(),
		});
		drop(auth_close);
	}
}

/// The halves of a running session. Every half but the task set ends the session only by
/// failing: one that finishes cleanly drops out, and the task set draining is the one clean
/// exit. Fields drop in declaration order: the halves in the reverse of their poll order,
/// then the uni streams, the subscriber and the task set.
struct Race {
	/// Our SUBSCRIBE_NAMESPACE requests; `None` without a subscribe half.
	namespaces: Option<Namespaces>,
	/// Unsolicited PUBLISH_NAMESPACE unless the peer requires solicitation.
	publish_namespaces: Option<PublishNamespaces>,
	/// Never finishes while the session lives: it holds our SETUP stream open.
	setup: Option<SendSetup>,
	/// `None` on a server, which publishes whatever the peer may read.
	enforce: Option<EnforceGrant>,
	/// GOAWAY on a pre-read SETUP stream; `None` when `unis` reads the SETUP.
	goaway: Option<ReadGoaways<RecvStream>>,
	datagrams: Option<Datagrams>,
	dispatch: Option<Dispatch>,
	unis: Unis,
	direct: kio::Queue<crate::session::DirectRequest>,
	direct_broadcasts: kio::Tasks<super::subscriber::RunBroadcast>,
	subscriber: Subscriber,
	tasks: TaskSet,
	session: Transport,
	/// The negotiated version and the stats context naming the transport, for the closing log.
	version: Version,
	stats: crate::stats::Session,
}

impl Race {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if let Poll::Ready(res) = self.unis.poll(waiter) {
			return Poll::Ready(res);
		}
		if let Poll::Ready(err) = poll_failed(&mut self.dispatch, |dispatch| dispatch.poll(waiter).map(Err)) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.datagrams, |datagrams| datagrams.poll(waiter, true)) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.goaway, |goaway| {
			goaway.poll(waiter).map(|err| Err(control_stream_error(err)))
		}) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.enforce, |enforce| enforce.poll(waiter)) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.setup, |setup| setup.poll(waiter)) {
			return Poll::Ready(Err(err));
		}
		while let Poll::Ready(Ok(req)) = self.direct.poll_pop(waiter) {
			self.direct_broadcasts.push(super::subscriber::RunBroadcast::new(
				self.subscriber.clone(),
				req.path,
				req.source,
				req.handlers,
				None,
			));
		}
		let _ = self.direct_broadcasts.poll(waiter);
		if self.tasks.poll(waiter).is_ready() {
			return Poll::Ready(Ok(()));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.namespaces, |namespaces| namespaces.poll(waiter).map(Err)) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.publish_namespaces, |publish| publish.poll(waiter)) {
			return Poll::Ready(Err(err));
		}
		if let Poll::Ready(err) = poll_failed(&mut self.datagrams, |datagrams| datagrams.poll(waiter, false)) {
			return Poll::Ready(Err(err));
		}
		if self.datagrams.as_ref().is_none_or(|datagrams| datagrams.caught_up) {
			self.subscriber.datagrams_routed();
		}
		Poll::Pending
	}
}

/// Poll a half of the race, `Ready` only with its failure. A half that finishes, either
/// way, drops right away and is never polled again.
fn poll_failed<T>(half: &mut Option<T>, poll: impl FnOnce(&mut T) -> Poll<Result<(), Error>>) -> Poll<Error> {
	let Some(running) = half else {
		return Poll::Pending;
	};
	let res = ready!(poll(running));
	*half = None;
	match res {
		Ok(()) => Poll::Pending,
		Err(err) => Poll::Ready(err),
	}
}

/// Close the session over the driver's result, while its streams are still open.
///
/// Dropping them first would reset the control stream ahead of the close, and a strict peer
/// closes over that reset with its own PROTOCOL_VIOLATION before it reads our code.
fn close(race: &mut Race, res: &Result<(), Error>) {
	let Race {
		session,
		version,
		stats,
		..
	} = race;
	let transport = stats.transport();
	match res {
		Err(err @ (Error::Transport(_) | Error::IdleTimeout)) => {
			tracing::info!(%err, %version, transport, "session terminated");
			session.abort(err, super::error::to_session_code(&SessionError::Internal), "");
		}
		Err(err) => {
			tracing::warn!(%err, %version, transport, "session error");
			session.abort(
				err,
				super::error::to_session_code(&SessionError::from(err)),
				err.to_string().as_ref(),
			);
		}
		Ok(()) => {
			tracing::info!("session closed");
			session.abort(
				&Error::Stream(StreamError::Cancel),
				super::error::to_session_code(&SessionError::Cancel),
				"",
			);
		}
	}
}

/// What a peer's SETUP told us, beyond the stream it arrived on.
pub struct PeerSetup {
	/// The SETUP stream, which becomes the GOAWAY channel.
	pub stream: Reader<RecvStream, crate::Version>,

	/// The SETUP's encoded size, counted once the session's stats are known.
	pub size: usize,

	/// What the SETUP's parameters say.
	pub options: SetupOptions,

	/// Uni streams that arrived before the SETUP. Their type may not have arrived yet. The
	/// drafts say to buffer early data until the control streams arrive, so the session
	/// classifies these once it starts. QUIC stream credit bounds how many can pile up.
	pub early: Vec<Reader<RecvStream, crate::Version>>,
}

/// The Hop ID this session declares and detects loops against.
///
/// Both halves of a session share the process's origin identity, so either one names
/// it; the publish half is just the usual one to be set. A session with neither half
/// has no content to route, so a throwaway id is all it can offer.
fn self_origin(publish: Option<&origin::Consumer>, subscribe: Option<&origin::Producer>) -> Hop {
	publish
		.map(|origin| origin.node())
		.or_else(|| subscribe.map(|origin| origin.node()))
		.map_or_else(Hop::random, Hop::from)
}

/// Server: reads the peer's SETUP off its uni stream before starting the
/// session, resolving to that stream plus what it declared.
///
/// Waits for the peer's Setup Stream. Any other uni stream racing ahead of it (padding,
/// or group data for a subscription the peer already holds) is held in
/// [`PeerSetup::early`] for the session to classify. Pass the returned reader to
/// [`start`] as its `peer_setup_stream` so GOAWAY monitoring continues without
/// re-reading it.
pub struct SetupAccept {
	version: Version,
	// Each stream racing ahead of SETUP is held, so a peer opening them at once must not
	// hold the task for its whole MAX_STREAMS credit.
	budget: kio::coop::Budget,
	pending: std::collections::BTreeMap<u64, PendingUni>,
	ready: kio::Queue<u64>,
	next: u64,
	early: Vec<Reader<RecvStream, crate::Version>>,
	setup: Option<Reader<RecvStream, crate::Version>>,
}

// Keep each registration alive until its type arrives or SETUP hands it to the session.
struct PendingUni {
	reader: Reader<RecvStream, crate::Version>,
	wake: std::sync::Arc<crate::util::QueueWake<u64>>,
	waiter: kio::Waiter,
}

impl SetupAccept {
	/// Start waiting for a `version` peer's SETUP.
	pub fn new(version: Version) -> Self {
		Self {
			version,
			budget: kio::coop::Budget::new(32),
			pending: Default::default(),
			ready: kio::Queue::new(),
			next: 0,
			early: Vec::new(),
			setup: None,
		}
	}

	/// The peer's SETUP, with the streams that raced ahead of it.
	pub fn poll(&mut self, session: &Transport, waiter: &kio::Waiter) -> Poll<Result<PeerSetup, Error>> {
		let mut accept_error = None;
		while self.budget.poll_yield(waiter).is_ready() {
			// Spend a pass on one new or woken reader. A silent stream costs no more
			// peeks as later streams arrive. Never reuse a key for a late wake.
			let (key, mut stream) = if let Poll::Ready(Ok(key)) = self.ready.poll_pop(waiter) {
				let Some(stream) = self.pending.remove(&key) else {
					continue;
				};
				stream.wake.popped();
				(key, stream)
			} else {
				let recv = match session.poll_accept_uni(waiter) {
					Poll::Pending => break,
					Poll::Ready(Ok(recv)) => recv,
					Poll::Ready(Err(err)) => {
						accept_error = Some(self.version.transport_error(err));
						break;
					}
				};
				let key = self.next;
				self.next += 1;
				let wake = crate::util::QueueWake::new(key, self.ready.clone());
				let stream = PendingUni {
					reader: Reader::new(recv, crate::Version::ietf(self.version)),
					waiter: kio::Waiter::new(wake.clone().into()),
					wake,
				};
				(key, stream)
			};
			let kind = match stream.reader.poll_varint_peek(&stream.waiter) {
				Poll::Pending => {
					self.pending.insert(key, stream);
					continue;
				}
				Poll::Ready(Ok(kind)) => kind,
				Poll::Ready(Err(err)) if died_before_header(&err) => {
					tracing::debug!(%err, "dropping uni stream that died before its type");
					continue;
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			};

			let mut reader = stream.reader;
			if kind != setup::SETUP {
				self.early.push(reader);
				continue;
			}
			if self.setup.is_some() {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			reader.set_priority(crate::priority::RECV_CONTROL);
			self.setup = Some(reader);
		}

		let result = self
			.setup
			.as_mut()
			.map(|reader| reader.poll_decode_sized::<setup::Setup>(waiter))
			.unwrap_or(Poll::Pending);
		let (setup, size) = match result {
			Poll::Ready(result) => result?,
			Poll::Pending => match accept_error {
				Some(err) => return Poll::Ready(Err(err)),
				None => return Poll::Pending,
			},
		};
		let options = decode_peer_setup(&setup.parameters, self.version, false)?;
		if session.address() == crate::transport::Address::Uri && options.path.is_some() {
			return Poll::Ready(Err(Error::ProtocolViolation));
		}
		let stream = self.setup.take().expect("decoded SETUP");
		self.early
			.extend(std::mem::take(&mut self.pending).into_values().map(|s| s.reader));
		Poll::Ready(Ok(PeerSetup {
			stream,
			size,
			options,
			early: std::mem::take(&mut self.early),
		}))
	}
}

/// [`SetupAccept`] as a future, for tests.
#[cfg(test)]
pub(crate) async fn accept_setup(session: &Transport, version: Version) -> Result<PeerSetup, Error> {
	let mut accept = SetupAccept::new(version);
	kio::wait(|waiter| accept.poll(session, waiter)).await
}

/// What a peer's SETUP parameters say, parsed by [`decode_peer_setup`] for every caller.
pub struct SetupOptions {
	/// The request path the peer advertised, for URL-less transports.
	pub path: Option<String>,

	/// The credential the peer presented in its `AUTHORIZATION TOKEN` option.
	pub token: Option<crate::setup::Token>,

	/// The implementation the peer advertised in its `IMPLEMENTATION` option.
	pub implementation: Option<String>,

	/// The Setup Options it declared (see [`cluster`] and [`solicit`]).
	pub declared: peer::Peer,
}

/// Parse a peer's raw SETUP parameter block, refusing any option the peer's role may not
/// send. `client` is our role, so `true` means the block came from a server.
pub(crate) fn decode_peer_setup(parameters: &[u8], version: Version, client: bool) -> Result<SetupOptions, Error> {
	let (params, _) = ietf::Parameters::decode_slice(parameters, version)?;
	// Option types and varint values, but only lengths for byte options: no credential.
	tracing::debug!(?version, ?params, "peer SETUP options");
	let path = params.get_bytes(ietf::ParameterBytes::Path);
	// A server sends neither PATH nor AUTHORITY (draft-22 sections 9.1.1 and 9.1.2).
	if client && path.is_some() {
		return Err(crate::ietf::error::session::INVALID_PATH.into());
	}
	if client && params.get_bytes(ietf::ParameterBytes::Authority).is_some() {
		return Err(crate::ietf::error::session::INVALID_AUTHORITY.into());
	}
	let path = match path {
		Some(bytes) => Some(
			std::str::from_utf8(bytes)
				.map_err(|_| Error::Decode(crate::DecodeError::InvalidValue))?
				.to_owned(),
		),
		None => None,
	};

	Ok(SetupOptions {
		path,
		// A token that cannot be decoded closes the session even where nothing uses it
		// (draft-22 section 8.9).
		token: super::token::from_setup(&params, version)?,
		implementation: crate::setup::decode_implementation(params.get_bytes(ietf::ParameterBytes::Implementation))?,
		declared: peer::Peer {
			cluster: cluster::peer_from_setup(&params)?,
			solicit: solicit::from_setup(&params, version)?,
			hidden: hidden::from_setup(&params, version),
			active_count: active_count::from_setup(&params),
			flate: super::flate::from_setup(&params)?,
		},
	})
}

/// What our SETUP declares.
struct SetupParams {
	/// Our identity, as a MoQ Cluster option.
	self_origin: Hop,
	/// What this link costs to cross, as a MoQ Cluster option.
	cost: Option<u64>,
	/// The request path we advertise (clients on URL-less transports); a server passes `None`.
	path: Option<String>,
	authority: Option<String>,
	/// The client's connection credential; a server passes `None`.
	token: Option<crate::setup::Token>,
	implementation: Option<String>,
	/// The other extensions we offer.
	extensions: crate::setup::Extensions,
}

/// Sends our SETUP on a uni stream and keeps it alive: this stream is also our GOAWAY
/// channel, so a fired drain trigger encodes the GOAWAY here.
struct SendSetup {
	session: Transport,
	version: Version,
	goaway: crate::goaway::Protocol,
	control: Control,
	stats: crate::stats::Session,
	step: SetupSend,
}

/// Where [`SendSetup`] waits.
enum SetupSend {
	/// Waiting for credit to open the stream.
	Open(crate::transport::open::Open, SetupParams),
	/// Flushing the SETUP.
	Send(Writer<SendStream, crate::Version>),
	/// Holding the stream until the session closes or the drain trigger fires.
	Hold {
		writer: Writer<SendStream, crate::Version>,
		/// The trigger resolved without a GOAWAY: the session dropped without draining.
		untriggered: bool,
	},
	/// Flushing our GOAWAY.
	GoAway(Writer<SendStream, Version>),
	/// Holding the stream after our GOAWAY until the session closes.
	Linger(Writer<SendStream, Version>),
	/// Between steps.
	Done,
}

impl SendSetup {
	fn new(
		session: Transport,
		version: Version,
		params: SetupParams,
		goaway: crate::goaway::Protocol,
		control: Control,
		stats: crate::stats::Session,
	) -> Self {
		Self {
			session,
			version,
			goaway,
			control,
			stats,
			step: SetupSend::Open(Default::default(), params),
		}
	}

	/// Encode what our SETUP declares.
	fn parameters(&self, params: SetupParams) -> Result<bytes::Bytes, Error> {
		let version = self.version;
		let mut parameters = ietf::Parameters::default();
		if let Some(implementation) = params.implementation {
			parameters.set_bytes(ietf::ParameterBytes::Implementation, implementation.into_bytes());
		}
		if let Some(path) = params.path {
			parameters.set_bytes(ietf::ParameterBytes::Path, path.into_bytes());
		}
		if let Some(authority) = params.authority {
			parameters.set_bytes(ietf::ParameterBytes::Authority, authority.into_bytes());
		}
		if let Some(token) = &params.token {
			super::token::into_setup(&mut parameters, token, version)?;
		}
		cluster::peer_into_setup(&mut parameters, params.self_origin, params.cost);
		if params.extensions.solicit {
			solicit::into_setup(&mut parameters, version);
		}
		hidden::into_setup(&mut parameters, version);
		active_count::into_setup(&mut parameters);
		request_update::into_setup(&mut parameters, version);
		super::flate::into_setup(&mut parameters);
		Ok(parameters.encode_bytes(version)?)
	}

	/// `Ready` once the session closed with the stream held, or with why it broke.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.step {
				SetupSend::Open(open, _) => {
					let send = ready!(self.session.poll_open_uni(open, waiter, Default::default()))
						.map_err(|err| self.version.transport_error(err))?;
					let SetupSend::Open(_, params) = std::mem::replace(&mut self.step, SetupSend::Done) else {
						unreachable!("matched above");
					};
					let mut writer: Writer<SendStream, crate::Version> =
						Writer::new(send, crate::Version::ietf(self.version)).with_stats(&self.stats);
					let parameters = self.parameters(params)?;
					writer
						.buffer(&setup::Setup { parameters })
						.map_err(control_stream_error)?;
					self.step = SetupSend::Send(writer);
				}
				SetupSend::Send(writer) => {
					ready!(writer.poll_flush(waiter)).map_err(control_stream_error)?;
					let SetupSend::Send(writer) = std::mem::replace(&mut self.step, SetupSend::Done) else {
						unreachable!("matched above");
					};
					self.step = SetupSend::Hold {
						writer,
						untriggered: false,
					};
				}
				// Hold the writer alive until the session closes, sending a GOAWAY if the
				// drain trigger fires meanwhile. The trigger resolves `None` when the session
				// drops without draining; keep holding either way, since a FIN mid-session is
				// a protocol violation the peer closes over.
				SetupSend::Hold { writer, untriggered } => {
					if self.session.poll_closed(waiter).is_ready() {
						if let SetupSend::Hold { writer, .. } = std::mem::replace(&mut self.step, SetupSend::Done) {
							writer.closing().ok();
						}
						return Poll::Ready(Ok(()));
					}
					if writer.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					if *untriggered {
						return Poll::Pending;
					}
					let payload = match ready!(self.goaway.poll_triggered(waiter)) {
						Some(payload) => payload,
						None => {
							*untriggered = true;
							return Poll::Pending;
						}
					};
					let SetupSend::Hold { writer, .. } = std::mem::replace(&mut self.step, SetupSend::Done) else {
						unreachable!("matched above");
					};

					let timeout_ms = payload.timeout().map(|d| d.as_millis() as u64).unwrap_or(0);
					let msg = ietf::GoAway {
						new_session_uri: std::borrow::Cow::Borrowed(payload.uri()),
						timeout: timeout_ms,
						request_id: (self.version == Version::Draft18)
							.then(|| self.control.goaway())
							.transpose()?,
					};

					// Frame as [type_id varint][size u16][body], the same shape as the
					// control-stream messages this channel otherwise carries.
					let mut writer = writer.with_version(self.version);
					writer
						.buffer_message(ietf::GoAway::ID, &msg)
						.map_err(control_stream_error)?;
					self.step = SetupSend::GoAway(writer);
				}
				SetupSend::GoAway(writer) => {
					ready!(writer.poll_flush(waiter)).map_err(control_stream_error)?;
					let SetupSend::GoAway(writer) = std::mem::replace(&mut self.step, SetupSend::Done) else {
						unreachable!("matched above");
					};
					self.step = SetupSend::Linger(writer);
				}
				SetupSend::Linger(writer) => {
					if self.session.poll_closed(waiter).is_ready() {
						if let SetupSend::Linger(writer) = std::mem::replace(&mut self.step, SetupSend::Done) {
							writer.closing().ok();
						}
						return Poll::Ready(Ok(()));
					}
					if writer.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					return Poll::Pending;
				}
				SetupSend::Done => unreachable!("polled after it finished"),
			}
		}
	}
}

/// The PADDING stream type (draft-18+): bytes a peer sends to probe for bandwidth.
const PADDING: u64 = 0x132B3E28;

/// What a unidirectional stream's type names on the negotiated draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UniType {
	/// The peer's SETUP, which then carries its GOAWAY.
	Setup,
	/// A SUBGROUP_HEADER, carrying one subgroup of a subscription.
	Subgroup,
	/// A FETCH_HEADER, carrying a fetch response.
	Fetch,
	/// Data to discard (draft-18+).
	Padding,
}

impl UniType {
	/// `None` is a type the draft does not define, which MUST close the session
	/// (draft-22 section 6.4.1, and its equivalent in every draft we negotiate).
	fn classify(kind: u64) -> Option<Self> {
		// SUBGROUP_HEADER types are 0x10-0x1D and 0x30-0x3D, plus 0x40 (FIRST_OBJECT)
		// covering 0x50-0x5D and 0x70-0x7D. A reserved
		// SUBGROUP_ID_MODE (0b11) or a bit the draft lacks is invalid, which MUST close the
		// session too (draft-22 section 11.3.1).
		if ietf::GroupFlags::decode(kind).is_ok() {
			return Some(Self::Subgroup);
		}

		match kind {
			FetchHeader::TYPE => Some(Self::Fetch),
			setup::SETUP => Some(Self::Setup),
			PADDING => Some(Self::Padding),
			_ => None,
		}
	}
}

/// Setup and lifecycle state for the incoming uni stream dispatcher.
struct UniSetup {
	peer: Option<peer::PeerSetup>,
	read: bool,
	/// Streams accepted before the session started, handled before accepting more.
	early: Vec<Reader<RecvStream, crate::Version>>,
	/// Our role, which decides what the peer's SETUP and GOAWAY may carry.
	client: bool,
	version: Version,
	goaway: crate::goaway::Protocol,
}

/// Accept incoming uni streams, including SETUP and GOAWAY.
///
/// Each stream reads its own type in its own child. QUIC opens every lower-numbered
/// stream once a higher one arrives, so the next stream accepted can be one whose bytes
/// the peer has not sent yet, held back by connection flow control that the later
/// streams' unread data is using up. Waiting here for its type would deadlock the
/// connection.
struct Unis {
	session: Transport,
	uni: Uni,
	early: std::collections::VecDeque<Reader<RecvStream, crate::Version>>,
	tasks: TaskSet,
	fatal: Fatal,
	/// The stream that broke the session, held so its STOP_SENDING (sent as it drops)
	/// follows the session close instead of beating it to a strict peer.
	broken: Option<UniStep>,
	ended: Option<Error>,
}

/// The first error that breaks the session, with where its stream was.
type Fatal = kio::Lock<Option<(Error, UniStep)>>;

impl Unis {
	fn new(session: Transport, subscriber: Subscriber, setup: UniSetup) -> Self {
		Self {
			uni: Uni {
				subscriber,
				peer_setup: setup.peer,
				seen_setup: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(setup.read)),
				goaway: setup.goaway,
				client: setup.client,
				version: setup.version,
			},
			session,
			early: setup.early.into(),
			tasks: TaskSet::owned(),
			fatal: Default::default(),
			broken: None,
			ended: None,
		}
	}

	/// The error a stream broke the session with, keeping that stream.
	fn take_fatal(&mut self) -> Option<Error> {
		let (err, step) = self.fatal.lock().take()?;
		self.broken = Some(step);
		Some(err)
	}

	fn accept(&mut self, waiter: &kio::Waiter) {
		// MAX_STREAMS credit alone lets one poll accept thousands of streams, so a peer
		// opening them at once must not hold the session's other tasks. A yield has woken
		// the task, and both callers end Pending while the session lives.
		let mut budget = kio::coop::Budget::new(32);
		while self.ended.is_none() && budget.poll_yield(waiter).is_ready() {
			let reader = match self.early.pop_front() {
				Some(reader) => reader,
				None => match self.session.poll_accept_uni(waiter) {
					Poll::Ready(Ok(recv)) => Reader::new(recv, crate::Version::ietf(self.uni.version)),
					Poll::Ready(Err(err)) => {
						self.ended = Some(self.uni.version.transport_error(err));
						break;
					}
					Poll::Pending => break,
				},
			};
			self.tasks
				.push(UniServe::new(self.uni.clone(), reader, self.fatal.clone()));
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let _ = self.tasks.poll(waiter);
		if let Some(err) = self.take_fatal() {
			return Poll::Ready(Err(err));
		}
		self.accept(waiter);
		let _ = self.tasks.poll(waiter);
		if let Some(err) = self.take_fatal() {
			return Poll::Ready(Err(err));
		}
		match &self.ended {
			Some(err) => Poll::Ready(Err(err.clone())),
			None => Poll::Pending,
		}
	}

	fn poll_drain(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		self.accept(waiter);
		let drained = self.tasks.poll(waiter).is_ready();
		if self.ended.is_none() {
			return Poll::Pending;
		}
		// Every accepted child has first consumed its buffered header. A fill
		// still waiting to be promised or opened can no longer arrive.
		self.uni.subscriber.settle_control();
		if drained {
			Poll::Ready(())
		} else {
			self.tasks.poll(waiter)
		}
	}
}

/// What serving one incoming uni stream needs from its session.
#[derive(Clone)]
struct Uni {
	subscriber: Subscriber,
	peer_setup: Option<peer::PeerSetup>,
	/// Exactly one SETUP per endpoint.
	seen_setup: std::sync::Arc<std::sync::atomic::AtomicBool>,
	goaway: crate::goaway::Protocol,
	client: bool,
	version: Version,
}

/// Reads one incoming uni stream's type and serves it, reporting to `fatal` only when the
/// stream breaks the session.
struct UniServe {
	uni: Uni,
	step: UniStep,
	fatal: Fatal,
}

/// Where [`UniServe`] waits.
enum UniStep {
	/// Waiting for the stream's type.
	Peek(Reader<RecvStream, crate::Version>),
	/// Waiting for the peer's whole SETUP.
	Setup(Reader<RecvStream, crate::Version>),
	/// Monitoring the peer's SETUP stream for GOAWAY.
	GoAway(ReadGoaways<RecvStream>),
	Group(Reader<RecvStream, Version>, RecvGroup),
	Fill(Reader<RecvStream, Version>, RecvFill),
	Padding(Reader<RecvStream, crate::Version>),
	/// Between steps.
	Done,
}

impl UniServe {
	fn new(uni: Uni, reader: Reader<RecvStream, crate::Version>, fatal: Fatal) -> Self {
		let reader = reader.with_stats(uni.subscriber.stats());
		Self {
			uni,
			step: UniStep::Peek(reader),
			fatal,
		}
	}

	/// `Ready` once the stream is served, failing only when it breaks the session.
	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let version = self.uni.version;
		loop {
			match &mut self.step {
				UniStep::Peek(reader) => {
					// A stream that dies before its type varint is that stream's failure, not
					// the session's. RESET_STREAM is how a peer drops a group, and QUIC does
					// not order the reset behind the data, so one can beat the first byte even
					// of a stream the peer wrote to. Failing here would tear down the whole
					// session over a single stream the peer had already given up on. Only
					// death is tolerated: bytes that arrive and do not parse stay
					// session-fatal.
					//
					// A transport error counts as death too. A reset whose code the transport
					// cannot place in the stream registry surfaces as one: over raw QUIC a
					// moq-transport peer resets with its own codes (moxygen's CANCELLED is
					// 0x1), which the WebTransport code mapping rejects. If the connection
					// itself died, the next accept reports it.
					let kind: u64 = match ready!(reader.poll_varint_peek(waiter)) {
						Ok(kind) => kind,
						Err(err) if died_before_header(&err) => {
							tracing::debug!(%err, "dropping uni stream that died before its type");
							return Poll::Ready(Ok(()));
						}
						Err(err) => return Poll::Ready(Err(err)),
					};

					let Some(ty) = UniType::classify(kind) else {
						tracing::warn!(kind, "unknown uni stream type");
						return Poll::Ready(Err(Error::UnexpectedStream));
					};

					// Exactly one SETUP per endpoint. A second would let a peer restate its
					// declared identity mid-session, silently re-attributing every route
					// already built from the first.
					if ty == UniType::Setup && self.uni.seen_setup.swap(true, std::sync::atomic::Ordering::Relaxed) {
						return Poll::Ready(Err(Error::ProtocolViolation));
					}

					let UniStep::Peek(mut reader) = std::mem::replace(&mut self.step, UniStep::Done) else {
						unreachable!("matched above");
					};
					self.step = match ty {
						// SETUP then becomes the GOAWAY channel. It is read in the background
						// like any other stream; the one thing that does need it (the MoQ
						// Cluster negotiation) waits on `peer_setup` instead, so a slow SETUP
						// delays announcements rather than the whole session.
						//
						// The negotiation gates the announce and dispatch loops, so a SETUP we
						// cannot read must end the session rather than leave them parked on a
						// slot nothing will ever fill.
						UniType::Setup => {
							reader.set_priority(crate::priority::RECV_CONTROL);
							UniStep::Setup(reader)
						}
						UniType::Subgroup => UniStep::Group(reader.with_version(version), RecvGroup::new()),
						// A fill fetch stream carries the head of the group a draft-22
						// subscription joined part way through. One answering no fill of ours
						// is refused inside.
						UniType::Fetch => UniStep::Fill(reader.with_version(version), RecvFill::new()),
						UniType::Padding => UniStep::Padding(reader),
					};
				}
				UniStep::Setup(reader) => {
					let msg = ready!(reader.poll_decode::<setup::Setup>(waiter))?;
					if let Some(peer_setup) = &self.uni.peer_setup {
						let options = decode_peer_setup(&msg.parameters, version, self.uni.client)?;
						peer_setup.set(options.declared);
						peer_setup.set_implementation(options.implementation);
					}

					let UniStep::Setup(reader) = std::mem::replace(&mut self.step, UniStep::Done) else {
						unreachable!("matched above");
					};
					// Monitor for GOAWAY after setup completes.
					self.step = UniStep::GoAway(ReadGoaways::new(
						reader.with_version(version),
						version,
						self.uni.client,
						self.uni.goaway.clone(),
					));
				}
				UniStep::GoAway(goaways) => {
					let err = ready!(goaways.poll(waiter));
					return Poll::Ready(Err(control_stream_error(err)));
				}
				UniStep::Group(reader, recv) => {
					let res = ready!(recv.poll(waiter, &self.uni.subscriber, reader));
					return Poll::Ready(stop_on_error(reader, res));
				}
				UniStep::Fill(reader, recv) => {
					let res = ready!(recv.poll(waiter, &self.uni.subscriber, reader));
					return Poll::Ready(stop_on_error(reader, res));
				}
				// The receiver MUST discard padding. One that dies is not the session's failure.
				UniStep::Padding(reader) => {
					if let Err(err) = ready!(reader.poll_discard(waiter)) {
						tracing::debug!(%err, "padding stream ended");
					}
					return Poll::Ready(Ok(()));
				}
				UniStep::Done => unreachable!("polled after it finished"),
			}
		}
	}
}

impl kio::Task for UniServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			let step = std::mem::replace(&mut self.step, UniStep::Done);
			self.fatal.lock().get_or_insert((err, step));
		}
		Poll::Ready(())
	}
}

/// Whether reading an incoming stream's header failed because the stream died, which is
/// that stream's failure and not the session's. Bytes that arrive and do not parse are not.
fn died_before_header(err: &Error) -> bool {
	matches!(
		err,
		Error::Stream(StreamError::Cancel)
			| Error::Stream(_)
			| Error::Remote(_)
			| Error::Transport(_)
			| Error::IdleTimeout
			| Error::Decode(DecodeError::Short)
	)
}

/// Receive QUIC datagrams, each an OBJECT_DATAGRAM for one of our subscriptions.
///
/// A transport failure or a malformed datagram ends the session.
struct Datagrams {
	session: Transport,
	subscriber: Subscriber,
	version: Version,
	/// Unknown aliases held before the source machines run: at most one receive budget.
	held: Vec<bytes::Bytes>,
	/// Whether the receive pass read the queue empty rather than yielding to its budget.
	caught_up: bool,
}

impl Datagrams {
	fn poll(&mut self, waiter: &kio::Waiter, hold: bool) -> Poll<Result<(), Error>> {
		if !hold {
			for payload in std::mem::take(&mut self.held) {
				self.route(payload, false)?;
			}
		}
		let mut budget = kio::coop::Budget::new(32);
		loop {
			self.caught_up = false;
			ready!(budget.poll_yield(waiter));
			self.caught_up = true;
			let payload = match ready!(self.session.poll_recv_datagram(waiter)) {
				Ok(payload) => payload,
				Err(err) => {
					for payload in std::mem::take(&mut self.held) {
						self.route(payload, false)?;
					}
					return Poll::Ready(Err(self.version.transport_error(err)));
				}
			};
			self.route(payload, hold)?;
		}
	}

	fn route(&mut self, payload: bytes::Bytes, hold: bool) -> Result<(), Error> {
		if let Some(alias) = self.subscriber.recv_datagram(payload.clone())? {
			if hold {
				self.held.push(payload);
			} else {
				tracing::debug!(alias, "dropping a datagram for an unknown alias");
			}
		}
		Ok(())
	}
}

/// Stop a refused data stream, propagating a session-scoped error to session teardown.
pub(super) fn stop_on_error<R: crate::transport::poll::RecvStream>(
	reader: &mut Reader<R, Version>,
	res: Result<(), Error>,
) -> Result<(), Error> {
	let Err(err) = res else {
		return Ok(());
	};
	// An overflowing object ID is a protocol violation, unlike an unsupported gap or a
	// malformed object that costs only its stream.
	if matches!(err, Error::Session(_)) {
		return Err(err);
	}

	tracing::debug!(%err, "uni stream error");
	let reset = match StreamError::from(&err) {
		StreamError::Session(_) => StreamError::Internal,
		reset => reset,
	};
	reader.abort(reset);
	Ok(())
}

/// Accept incoming bidi streams, leaving each request to read its own header. Only an
/// error ends it.
struct Dispatch {
	session: Transport,
	version: Version,
	state: DispatchState,
	tasks: TaskSet,
	fatal: kio::Shared<Option<Error>>,
	/// MAX_STREAMS credit alone lets the peer keep thousands of streams ready, and the
	/// children are polled only when accepting pends. A yield pends it.
	budget: kio::coop::Budget,
	/// One pass per accepted stream, not per wake.
	charge: bool,
}

/// Where [`Dispatch`] is: requests decode differently by what the peer's SETUP negotiates.
enum DispatchState {
	/// Waiting on the peer's SETUP, with what each request will be served by.
	Setup {
		publisher: Publisher,
		subscriber: Subscriber,
	},
	/// Accepting requests, each served with what the peer's SETUP negotiated.
	Accepting(Bidi),
}

impl Dispatch {
	fn new(session: Transport, publisher: Publisher, subscriber: Subscriber, version: Version) -> Self {
		Self {
			session,
			version,
			state: DispatchState::Setup { publisher, subscriber },
			tasks: TaskSet::owned(),
			fatal: Default::default(),
			budget: kio::coop::Budget::new(32),
			charge: true,
		}
	}

	/// `Ready` only with the error that ends the session.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		loop {
			match &self.state {
				DispatchState::Setup { publisher, subscriber } => {
					// PUBLISH_NAMESPACE decodes differently once the MoQ Cluster extension is
					// negotiated, so dispatch waits for SETUP, which `Unis` reads independently.
					let peer = ready!(subscriber.poll_peer(waiter));
					let bidi = Bidi {
						publisher: publisher.clone(),
						subscriber: subscriber.clone(),
						peer,
						version: self.version,
					};
					self.state = DispatchState::Accepting(bidi);
				}
				DispatchState::Accepting(bidi) => loop {
					let accepted = 'accept: {
						let broken = self.fatal.poll(waiter, |fatal| match fatal.is_some() {
							true => Poll::Ready(()),
							false => Poll::Pending,
						});
						if let Poll::Ready(mut fatal) = broken
							&& let Some(err) = fatal.take()
						{
							break 'accept Poll::Ready(Err(err));
						}
						if std::mem::take(&mut self.charge) && self.budget.poll_yield(waiter).is_pending() {
							break 'accept Poll::Pending;
						}
						Stream::poll_accept(&self.session, self.version, waiter)
					};
					match accepted {
						// QUIC may expose an earlier stream before its bytes arrive. Reading the header
						// here could block later streams whose unread data holds flow control.
						Poll::Ready(Ok(stream)) => {
							self.charge = true;
							self.tasks
								.push(BidiServe::new(bidi.clone(), stream, self.fatal.clone()));
						}
						Poll::Ready(Err(err)) => return Poll::Ready(err),
						Poll::Pending => {
							// The children never end the loop; a `Ready` here just means they're
							// drained until the next stream.
							let _ = self.tasks.poll(waiter);
							return Poll::Pending;
						}
					}
				},
			}
		}
	}
}

/// What serving one incoming bidi request needs from its session.
#[derive(Clone)]
struct Bidi {
	publisher: Publisher,
	subscriber: Subscriber,
	peer: cluster::Peer,
	version: Version,
}

/// Reads one request's header and serves it, reporting to `fatal` only when the request
/// breaks the session.
struct BidiServe {
	bidi: Bidi,
	step: BidiStep,
	fatal: kio::Shared<Option<Error>>,
}

/// Where [`BidiServe`] waits.
enum BidiStep {
	/// Reading the request's type, then its body.
	Header {
		stream: Stream<Transport, Version>,
		id: Option<u64>,
	},
	/// Refusing a request past our GOAWAY cutoff.
	Refuse(Reject),
	/// The publisher or subscriber serving it.
	Serve(crate::util::BoxTask),
	/// Between steps.
	Done,
}

impl BidiServe {
	fn new(bidi: Bidi, stream: Stream<Transport, Version>, fatal: kio::Shared<Option<Error>>) -> Self {
		let stream = stream.with_stats(bidi.publisher.stats());
		Self {
			bidi,
			step: BidiStep::Header { stream, id: None },
			fatal,
		}
	}

	/// `Ready` once the request is served, failing only when it breaks the session.
	fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.step {
				BidiStep::Header { stream, id } => {
					// Abandoning a request before its header is not a session failure. Bytes
					// that arrive and do not parse, and dispatch errors, remain session-fatal.
					let (id, data) = match ready!(poll_header(stream, id, waiter)) {
						Ok(header) => header,
						Err(err) if died_before_header(&err) => {
							tracing::debug!(%err, "dropping bidi stream that died before its header");
							return Poll::Ready(Ok(()));
						}
						Err(err) => return Poll::Ready(Err(err)),
					};
					let BidiStep::Header { stream, .. } = std::mem::replace(&mut self.step, BidiStep::Done) else {
						unreachable!("matched above");
					};
					self.step = self.dispatch(id, data, stream)?;
				}
				BidiStep::Refuse(reject) => return reject.poll(waiter),
				BidiStep::Serve(task) => {
					ready!(task(waiter));
					return Poll::Ready(Ok(()));
				}
				BidiStep::Done => unreachable!("polled after it finished"),
			}
		}
	}

	/// Hand a request whose header arrived to whatever serves it.
	fn dispatch(
		&mut self,
		id: u64,
		data: ietf::Body,
		mut stream: Stream<Transport, Version>,
	) -> Result<BidiStep, Error> {
		let Bidi {
			publisher,
			subscriber,
			peer,
			version,
		} = &mut self.bidi;
		let version = *version;
		stream.reader = stream.reader.with_stats(publisher.stats());
		publisher
			.stats()
			.control(super::message::control(id), data.0.len() + 2, true);
		if matches!(
			id,
			ietf::Subscribe::ID
				| ietf::Fetch::ID
				| ietf::SubscribeNamespace::ID
				| ietf::SubscribeTracks::ID
				| ietf::TrackStatus::ID
				| ietf::Publish::ID
				| ietf::PublishNamespace::ID
		) {
			let request_id = RequestId::decode(&mut data.decoder(version), version)?;
			match publisher.control.accept(request_id) {
				Err(Error::GoingAway) => return Ok(BidiStep::Refuse(refuse_going_away(stream, version))),
				result => {
					result?;
				}
			}
		}
		Ok(match id {
			// Publisher handles: Subscribe, Fetch, SubscribeNamespace, SubscribeTracks, TrackStatus
			ietf::Subscribe::ID
			| ietf::Fetch::ID
			| ietf::SubscribeNamespace::ID
			| ietf::SubscribeTracks::ID
			| ietf::TrackStatus::ID => BidiStep::Serve(publisher.handle_stream(id, data, stream)?),
			// Subscriber handles: Publish, PublishNamespace
			ietf::Publish::ID | ietf::PublishNamespace::ID => {
				BidiStep::Serve(subscriber.handle_stream(id, data, stream, *peer)?)
			}
			_ => {
				tracing::warn!(id, "unexpected bidi stream type");
				return Err(Error::UnexpectedStream);
			}
		})
	}
}

impl kio::Task for BidiServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Err(err) = ready!(self.poll_serve(waiter)) {
			self.fatal.lock().get_or_insert(err);
		}
		Poll::Ready(())
	}
}

/// A request's type, then its body. `id` holds the type once it arrived.
fn poll_header(
	stream: &mut Stream<Transport, Version>,
	id: &mut Option<u64>,
	waiter: &kio::Waiter,
) -> Poll<Result<(u64, ietf::Body), Error>> {
	let id = match *id {
		Some(id) => id,
		None => *id.insert(ready!(stream.reader.poll_varint(waiter))?),
	};
	// The type arrived, so a body cut short by FIN is malformed, not the stream dying.
	let body = match ready!(stream.reader.poll_decode::<ietf::Body>(waiter)) {
		Err(Error::Decode(DecodeError::Short)) => return Poll::Ready(Err(Error::WrongSize)),
		body => body?,
	};
	Poll::Ready(Ok((id, body)))
}

/// Refuse a request past our GOAWAY cutoff.
fn refuse_going_away(stream: Stream<Transport, Version>, version: Version) -> Reject {
	let kind = super::error::request::Kind::Subscribe;
	Reject::new(
		stream,
		ietf::RequestError::refuse(&Error::GoingAway, kind, "going away", version),
	)
}

/// A control stream cannot end independently of its session, so its own failure is the
/// peer's violation. The session closing or timing out under it passes through.
pub(super) fn control_stream_error(err: Error) -> Error {
	if is_protocol_violation(&err) || matches!(err, Error::Session(_) | Error::Encode(_) | Error::IdleTimeout) {
		err
	} else {
		Error::ProtocolViolation
	}
}

/// Reads every message after SETUP on the peer's SETUP stream, which may only be GOAWAY.
/// A FIN or reset of this control stream is a protocol violation, so only an error ends it;
/// [`control_stream_error`] says which one the session closes with.
///
/// Reading continues past the first GOAWAY until the peer FINs or the session closes.
/// Dropping the reader would STOP_SENDING the peer's SETUP uni stream, which draft-22
/// section 6.4.1 forbids closing at the transport layer mid-session, so a strict peer would
/// tear the session down as a PROTOCOL_VIOLATION in the middle of the drain we are honoring.
struct ReadGoaways<R: crate::transport::poll::RecvStream> {
	reader: Reader<R, Version>,
	version: Version,
	client: bool,
	goaway: crate::goaway::Protocol,
	/// The type of the message whose body is arriving.
	id: Option<u64>,
}

impl<R: crate::transport::poll::RecvStream> ReadGoaways<R> {
	fn new(reader: Reader<R, Version>, version: Version, client: bool, goaway: crate::goaway::Protocol) -> Self {
		Self {
			reader,
			version,
			client,
			goaway,
			id: None,
		}
	}

	/// `Ready` only with the error that ends it.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		self.poll_read(waiter).map(|Err(err)| err)
	}

	fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<Result<std::convert::Infallible, Error>> {
		let version = self.version;
		// A peer may send any number of GOAWAYs, so reading them must not hold the task.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			ready!(budget.poll_yield(waiter));
			let id = match self.id {
				Some(id) => id,
				None => match ready!(self.reader.poll_varint_maybe(waiter))? {
					Some(id) => *self.id.insert(id),
					None => return Poll::Ready(Err(Error::ProtocolViolation)),
				},
			};
			// The type arrived, so a body cut short by FIN is malformed, not the stream dying.
			let body = match ready!(self.reader.poll_decode::<ietf::Body>(waiter)) {
				Err(Error::Decode(DecodeError::Short)) => return Poll::Ready(Err(Error::WrongSize)),
				body => body?,
			};
			self.id = None;
			if id != ietf::GoAway::ID {
				return Poll::Ready(Err(Error::UnexpectedMessage));
			}

			let msg: ietf::GoAway = body.message(version)?;
			if !self.client && !msg.new_session_uri.is_empty() {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			self.reader
				.stats()
				.control(crate::stats::Message::Goaway, body.0.len() + 2, true);

			// The peer's first GOAWAY stands: a repeat only hurts its own drain, so it is ignored.
			// Ours, sent first, says nothing about the peer's.
			if !self.goaway.going_away().is_set() {
				tracing::info!(msg = ?msg, "received GOAWAY");
				let timeout = (msg.timeout > 0).then(|| std::time::Duration::from_millis(msg.timeout));
				let uri = msg.new_session_uri.into_owned();
				let goaway = match uri.is_empty() {
					true => crate::goaway::Goaway::new(),
					false => crate::goaway::Goaway::redirect(uri),
				}
				.with_timeout(timeout);
				self.goaway.record(goaway)?;
			}
		}
	}
}

/// Closes the auth handle when the session driver ends without finishing, releasing
/// anything still waiting on a token.
struct AuthClose(crate::auth::Link);

impl Drop for AuthClose {
	fn drop(&mut self) {
		self.0.close(Error::Stream(StreamError::Cancel));
	}
}

/// Logs each broadcast our grant does not cover. The announce paths withhold it until a
/// later grant covers it. See [`crate::auth::Enforce`].
///
/// Judges the publisher's serving origin rather than the raw one: an origin that also
/// consumes holds what the peer sent us, which is not ours to publish back.
struct EnforceGrant {
	auth: crate::auth::Link,
	publisher: Publisher,
	/// The serving origin and its routes, once it is known.
	announced: Option<(origin::Consumer, crate::origin::Routes)>,
	check: crate::auth::Enforce,
}

impl EnforceGrant {
	fn new(auth: crate::auth::Link, publisher: Publisher) -> Self {
		Self {
			auth,
			publisher,
			announced: None,
			check: Default::default(),
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let (origin, announced) = match &mut self.announced {
			Some(announced) => announced,
			None => {
				let origin = ready!(self.publisher.poll_serving_origin(waiter));
				// Checking what we publish is not a local reader asking to discover anything, and is
				// untagged so it does not count as egress.
				let routes = origin.clone().untagged().serving().routes();
				self.announced.insert((origin, routes))
			}
		};
		while let Some(path) = ready!(self.check.poll(&self.auth, announced, waiter)) {
			tracing::error!(broadcast = %crate::path::Rooted(origin.root(), &path), "publishing outside our grant");
		}
		Poll::Ready(Ok(()))
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
