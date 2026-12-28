//! Cluster peer links over sessions an embedder runs itself, on the in-memory
//! transport and kio's simulator: the dialing side takes a
//! [`Cluster::peer_link`](moq_relay::cluster::Cluster::peer_link), and the accepting
//! side admits the session under a grant naming the link, through a lease,
//! [`Cluster::scope`](moq_relay::cluster::Cluster::scope), and
//! [`Admitted::serve`](moq_relay::cluster::Admitted::serve).

use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use moq_auth::Link;
use moq_net::frame::Frame;
use moq_net::transport::{memory, poll};
use moq_relay::cluster::{self, Cluster, PeerLink};
use moq_relay::{auth, shutdown};

use crate::memory::{newest, record, spawn_cluster};

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long a drain may run, far past anything a healthy drain takes.
const DRAIN: Duration = Duration::from_secs(30);
/// The `Options::peer` announce cap, distinct from the client one.
const PEER_ANNOUNCES: usize = 77;
/// The `Options::client` announce cap.
const CLIENT_ANNOUNCES: usize = 33;

/// A relay's cluster with its drain.
struct Node {
	cluster: Cluster,
	trigger: shutdown::Trigger,
	shutdown: shutdown::Observer,
}

impl Node {
	fn new() -> Self {
		let (trigger, shutdown) = shutdown::Observer::new(DRAIN);
		let mut options = cluster::Options::default();
		options.peer.announces = PEER_ANNOUNCES;
		options.client.announces = CLIENT_ANNOUNCES;
		options.shutdown = Some(shutdown.clone());
		Self {
			cluster: spawn_cluster(options),
			trigger,
			shutdown,
		}
	}

	/// Publishes an empty broadcast at `path`.
	fn publish(&self, path: &str) -> moq_net::origin::Route {
		self.cluster
			.origin
			.route(path, moq_net::origin::RouteOptions::default())
			.expect("create broadcast")
	}

	/// Accepts `link` as a session under a grant to everything that names `granted`.
	/// Returns the session's limits.
	fn accept(&self, link: memory::Session, granted: Option<Link>) -> moq_net::session::Limits {
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		grant.link = granted;
		let server = moq_net::Server::new().with_versions(newest().into());
		self.serve(link, grant, None, server).0
	}

	/// Accepts `link` from `server` under `grant`, as an embedder does: a lease,
	/// [`Cluster::scope`], and [`Admitted::serve`](cluster::Admitted::serve). Returns
	/// the session's limits and what `serve` returned.
	fn serve(
		&self,
		link: memory::Session,
		grant: moq_auth::Grant,
		role: Option<moq_auth::Role>,
		server: moq_net::Server,
	) -> (
		moq_net::session::Limits,
		kio::clock::sim::JoinHandle<anyhow::Result<()>>,
	) {
		let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).expect("lease");
		let mut request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
		request.role = role;
		let admitted = self.cluster.scope(lease, &request).expect("scoped");
		let limits = admitted.limits();
		// The accepting side runs on its own task: from lite-05 on, the SETUP it waits
		// for is written by the dialer's driver, which runs once `connect` returns.
		let served = kio::clock::sim::spawn(async move {
			let handshake = server
				.handshake(moq_net::clock::Instant::now(), link)
				.await
				.expect("handshake");
			admitted.serve(handshake, None).await
		});
		(limits, served)
	}

	/// Dials `acceptor` over a fresh in-memory session, this side running a
	/// [`PeerLink`] of kind `dialed` and the acceptor admitting it under a grant
	/// naming `accepted`. Returns the link, its session, and the acceptor's limits.
	async fn dial(
		&self,
		dialed: Link,
		acceptor: &Node,
		accepted: Option<Link>,
	) -> (PeerLink, moq_net::Session, moq_net::session::Limits) {
		let version = newest();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (dialing, accepting) = memory::pair(config);
		let limits = acceptor.accept(accepting, accepted);

		let link = self.cluster.peer_link(dialed);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(link.publisher().clone())
			.with_subscriber(link.subscriber().clone())
			.with_limits(link.limits())
			.with_stats(link.stats().clone());
		let (session, driver) = client
			.connect(moq_net::clock::Instant::now(), dialing)
			.await
			.expect("dialed link");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		(link, session, limits)
	}
}

/// Waits until `origin` lists an active route at `path`, hidden ones included.
async fn routed(origin: &moq_net::origin::Producer, path: &str) {
	let mut routes = origin.consume().with_hidden(true).routes();
	kio::clock::timeout(TIMEOUT, async {
		loop {
			match routes.next().await.expect("origin closed") {
				moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update,
					announce,
					..
				} if announce.prefix.as_str() == path => return,
				_ => {}
			}
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{path} never reached the linked relay"));
}

/// Every route `node` learns, hidden ones included.
fn learned(node: &Node) -> Arc<Mutex<Vec<(String, bool)>>> {
	record(node.cluster.origin.consume().with_hidden(true).routes())
}

/// A session admitted before SETUP can acquire new paths in both directions.
/// Older versions receive the same change through the connection lease.
#[kio::test]
async fn embedded_live_prefixes() {
	for &version in moq_net::Version::ALL {
		for role in [None, Some(moq_auth::Role::Publisher)] {
			let alpn = version.alpn();
			let relay = Node::new();
			let client = Node::new();
			let (auth, mut admissions) = auth::Auth::embedded("relay");
			let mut request = auth.request(moq_auth::Transport::Embedded, "/tenant");
			request.role = role;
			let grant = |path: &str| {
				let prefix: moq_auth::Prefix = path.parse().unwrap();
				let mut grant = moq_auth::Grant::new(prefix.clone(), prefix);
				grant.publish.exclude_hidden = moq_auth::Prefixes::all();
				grant
			};
			let (owner, initial) = moq_auth::lease::Producer::new(grant("a"));
			let (lease, ()) = futures_util::future::join(auth.admit(request.clone()), async {
				admissions.next().await.unwrap().grant(initial);
			})
			.await;
			let admitted = relay.cluster.scope(lease.unwrap(), &request).unwrap();
			let mut config = memory::Config::default();
			config.protocol = Some(alpn.to_string());
			let (dialing, accepting) = memory::pair(config);
			drop(kio::clock::sim::spawn(async move {
				let handshake = moq_net::Server::new()
					.with_versions(version.into())
					.handshake(moq_net::clock::Instant::now(), accepting)
					.await
					.unwrap();
				admitted.serve(handshake, None).await
			}));
			let received = moq_relay::sim::origin();
			let seen = record(received.consume().with_hidden(true).routes());
			let _outside = relay.publish("b/outside");
			let _denied = relay.publish("tenant/x/denied");
			let _hidden = relay.publish("tenant/x/.hidden");
			let _read = relay.publish("tenant/a/read");
			let _write = client.publish("a/write");
			let (session, driver) = moq_net::Client::new()
				.with_versions(version.into())
				.with_publisher(client.cluster.origin.consume())
				.with_subscriber(received.clone())
				.connect(moq_net::clock::Instant::now(), dialing)
				.await
				.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			if role.is_none() {
				routed(&received, "a/read").await;
			}
			routed(&relay.cluster.origin, "tenant/a/write").await;

			let _token = if matches!(alpn, "moq-lite-07") {
				for change in ["root", "link", "hidden"] {
					let mut invalid = grant("b");
					match change {
						"root" => invalid.root = Some("other".into()),
						"link" => invalid.link = Some(Link::Peer),
						_ => invalid.publish.exclude_hidden = moq_auth::Prefixes::new(),
					}
					let token = session.auth().add(change).unwrap();
					admissions
						.next()
						.await
						.unwrap()
						.grant(moq_auth::lease::Consumer::fixed(invalid));
					assert!(token.answered().await.is_err(), "{change}");
				}
				let token = session.auth().add("extend").unwrap();
				admissions
					.next()
					.await
					.unwrap()
					.grant(moq_auth::lease::Consumer::fixed(grant("b")));
				token.answered().await.unwrap();
				Some(token)
			} else {
				owner.update(grant("b"));
				None
			};
			let _new_read = relay.publish("tenant/b/read");
			if role.is_none() {
				routed(&received, "b/read").await;
			}
			let _new_write = client.publish("b/write");
			routed(&relay.cluster.origin, "tenant/b/write").await;
			let seen = seen.lock().unwrap();
			// Older drafts can reflect a publication back to its sender.
			assert!(
				seen.iter()
					.all(|(path, _)| role.is_none()
						&& matches!(path.as_str(), "a/read" | "b/read" | "a/write" | "b/write")),
				"{version} {role:?}: {seen:?}"
			);
		}
	}
}

/// A broadcast on either relay reaches the other over the link, hidden ones too,
/// a viewer on the far relay reads its frames, and both sides run under the peer
/// limits.
#[kio::test]
async fn an_embedder_link_carries_broadcasts_both_ways() {
	let (a, b) = (Node::new(), Node::new());
	let (link, _session, accepted) = a.dial(Link::Peer, &b, Some(Link::Peer)).await;
	assert_eq!(link.limits().announces, PEER_ANNOUNCES);
	assert_eq!(accepted.announces, PEER_ANNOUNCES);

	let broadcast = a.publish("live/cam");
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.broadcast().create_track("video", info).expect("create track");
	let group = track
		.append_group(Frame::new(moq_net::Timestamp::from_millis(0).unwrap(), b"cam".as_ref()))
		.expect("append group");
	group.finish().expect("finish group");
	let _hidden_a = a.publish(".hidden/a");
	let _back = b.publish("live/back");
	let _hidden_b = b.publish(".hidden/b");

	routed(&b.cluster.origin, "live/cam").await;
	routed(&b.cluster.origin, ".hidden/a").await;
	routed(&a.cluster.origin, "live/back").await;
	routed(&a.cluster.origin, ".hidden/b").await;

	let remote = kio::clock::timeout(TIMEOUT, async {
		b.cluster
			.origin
			.consume()
			.follow("live/cam", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap()
	})
	.await
	.expect("broadcast available");
	let mut sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
	let mut got = kio::clock::timeout(TIMEOUT, sub.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.unwrap();
	let frame = got.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload, b"cam".as_ref());
}

/// A session accepted under a grant naming no link runs under the client limits.
#[kio::test]
async fn a_client_grant_gets_the_client_limits() {
	let (a, b) = (Node::new(), Node::new());
	let (_link, _session, accepted) = a.dial(Link::Peer, &b, None).await;
	assert_eq!(accepted.announces, CLIENT_ANNOUNCES);
}

/// Relay `m` learns a route on one upstream link and offers it on no other, where
/// its own routes reach every upstream. Both upstreams of `m` are dialed by `m`
/// when `dials` holds, and accepted by it otherwise.
async fn split_horizon(dials: bool) {
	let (m, one, two) = (Node::new(), Node::new(), Node::new());
	let seen = learned(&two);
	let mut links = Vec::new();
	for upstream in [&one, &two] {
		let linked = match dials {
			// `m` dials its upstreams, which accept it as a peer.
			true => m.dial(Link::Upstream, upstream, Some(Link::Peer)).await,
			// Each upstream dials `m`, which accepts it as an upstream.
			false => upstream.dial(Link::Peer, &m, Some(Link::Upstream)).await,
		};
		links.push(linked);
	}

	let _one = one.publish("live/one");
	routed(&m.cluster.origin, "live/one").await;
	let _mine = m.publish("live/mine");
	routed(&two.cluster.origin, "live/mine").await;
	let seen = seen.lock().unwrap();
	assert!(
		!seen.iter().any(|(path, _)| path == "live/one"),
		"an upstream route reached another upstream: {seen:?}"
	);
}

#[kio::test]
async fn a_dialed_upstream_link_keeps_split_horizon() {
	split_horizon(true).await;
}

#[kio::test]
async fn an_accepted_upstream_link_keeps_split_horizon() {
	split_horizon(false).await;
}

/// A dialed embedder link joins the relay's drain: it outlives the accepted
/// sessions, and closes once they have left, long before the deadline.
#[kio::test]
async fn a_dialed_link_leaves_the_drain_once_accepted_sessions_have() {
	let (relay, neighbour, client) = (Node::new(), Node::new(), Node::new());
	let (link, session, _) = relay.dial(Link::Peer, &neighbour, Some(Link::Peer)).await;
	// A session the relay accepts under a client grant, which the drain sends a
	// GOAWAY and waits for.
	let (_visitor_link, visitor, _) = client.dial(Link::Peer, &relay, None).await;
	// The relay counts the visitor once it answers its SETUP, after `dial` returns.
	let mut tally = relay.shutdown.clone();
	kio::clock::timeout(TIMEOUT, async {
		while tally.tally().open < 2 {
			tally.changed().await;
		}
	})
	.await
	.expect("the relay never counted the visitor");

	let left = Arc::new(Mutex::new(None));
	drop(kio::clock::sim::spawn({
		let left = left.clone();
		async move {
			// The client leaves a while after the GOAWAY, as one moving elsewhere does.
			let goaway = kio::wait(|waiter| visitor.draining().poll(waiter)).await;
			assert!(goaway.is_ok(), "the accepted session closed without a GOAWAY");
			kio::clock::sleep(Duration::from_secs(2)).await;
			*left.lock().unwrap() = Some(kio::clock::Instant::now());
			let _ = visitor.close().await;
		}
	}));
	let drained = kio::clock::sim::spawn({
		let session = session.clone();
		let mut shutdown = relay.shutdown.clone();
		async move {
			shutdown.started().await;
			link.drain(&session).await;
			kio::clock::Instant::now()
		}
	});

	let started = kio::clock::Instant::now();
	relay.trigger.start();
	let summary = kio::clock::timeout(TIMEOUT, relay.shutdown.drained())
		.await
		.expect("drain timeout");
	assert_eq!(summary.forced, 0, "{summary:?}");
	assert!(
		summary.elapsed < DRAIN / 2,
		"the drain ran to its deadline: {summary:?}"
	);

	let closed = drained.await.expect("link drained");
	let left = left.lock().unwrap().expect("the client left");
	assert!(closed >= left, "the link closed before the accepted session left");
	assert!(closed.saturating_duration_since(started) < DRAIN / 2);
}

/// A session admitted to publish only reads nothing, even from a [`moq_net::Server`]
/// that publishes an origin to every session by default: neither under a grant that
/// may only publish, nor as a publisher under a grant that may also read, where only
/// the cleared origin keeps the default from it.
#[kio::test]
async fn a_publisher_reads_nothing_through_a_default_origin() {
	let all = moq_auth::Prefix::all;
	for (grant, role) in [
		(moq_auth::Grant::new(all(), moq_auth::Prefixes::new()), None),
		(moq_auth::Grant::new(all(), all()), Some(moq_auth::Role::Publisher)),
	] {
		let relay = Node::new();
		let default = moq_relay::sim::origin();
		let _secret = default
			.route("secret", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");

		let version = newest();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (dialing, accepting) = memory::pair(config);
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(&default);
		let (_, _served) = relay.serve(accepting, grant, role, server);

		let mine = moq_relay::sim::origin();
		let _mine = mine
			.route("mine", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let seen = moq_relay::sim::origin();
		let learned = record(seen.consume().with_hidden(true).routes());
		let (_session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(mine.consume())
			.with_subscriber(seen.clone())
			.connect(moq_net::clock::Instant::now(), dialing)
			.await
			.expect("connect");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));

		// The session runs: what the client publishes reaches the relay.
		routed(&relay.cluster.origin, "mine").await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		let learned = learned.lock().unwrap();
		assert!(
			!learned.iter().any(|(path, _)| path == "secret"),
			"{role:?}: a publisher read the server's default origin: {learned:?}"
		);
	}
}

/// A session admitted to subscribe only publishes nothing, even to a
/// [`moq_net::Server`] that takes every session's broadcasts into an origin by
/// default: neither under a grant that may only subscribe, nor as a subscriber under
/// a grant that may also publish. In the first, the session's per-request check
/// already refuses the client's publish; in the second, only the cleared origin
/// keeps the default from it.
#[kio::test]
async fn a_subscriber_publishes_nothing_through_a_default_origin() {
	let all = moq_auth::Prefix::all;
	for (grant, role) in [
		(moq_auth::Grant::new(moq_auth::Prefixes::new(), all()), None),
		(moq_auth::Grant::new(all(), all()), Some(moq_auth::Role::Subscriber)),
	] {
		let relay = Node::new();
		let default = moq_relay::sim::origin();
		let landed = record(default.consume().with_hidden(true).routes());

		let version = newest();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (dialing, accepting) = memory::pair(config);
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(default.clone());
		let (_, _served) = relay.serve(accepting, grant, role, server);

		let mine = moq_relay::sim::origin();
		let _mine = mine
			.route("mine", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let (_session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(mine.consume())
			.connect(moq_net::clock::Instant::now(), dialing)
			.await
			.expect("connect");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));

		kio::clock::sleep(Duration::from_secs(1)).await;
		let landed = landed.lock().unwrap();
		assert!(
			!landed.iter().any(|(path, _)| path == "mine"),
			"{role:?}: a subscriber published into the server's default origin: {landed:?}"
		);
	}
}

/// The accepting half of an in-memory link whose peer never reads what this side
/// writes on the streams it accepts, as a client withholding flow control.
struct Unread(memory::Session);

/// A stream [`Unread`] accepted: every write waits forever.
struct UnreadSend(memory::SendStream);

impl poll::SendStream for UnreadSend {
	type Error = memory::Error;
	type Group = poll::Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.0.offset()
	}

	fn poll_write(&mut self, _: &kio::Waiter, _: &[u8]) -> Poll<Result<usize, memory::Error>> {
		Poll::Pending
	}

	fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}

	fn set_group(&mut self, group: &poll::Ungrouped) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), memory::Error> {
		self.0.finish()
	}

	fn reset(&mut self, code: u32) {
		self.0.reset(code);
	}

	fn reset_at(&mut self, offset: &u64, code: u32) {
		self.0.reset_at(offset, code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), memory::Error>> {
		self.0.poll_closed(waiter)
	}
}

impl poll::Session for Unread {
	type SendStream = UnreadSend;
	type RecvStream = memory::RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<memory::RecvStream, memory::Error>> {
		self.0.poll_accept_uni(waiter)
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(UnreadSend, memory::RecvStream), memory::Error>> {
		self.0
			.poll_accept_bi(waiter)
			.map_ok(|(send, recv)| (UnreadSend(send), recv))
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<UnreadSend, memory::Error>> {
		self.0.poll_open_uni(waiter, options).map_ok(UnreadSend)
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(UnreadSend, memory::RecvStream), memory::Error>> {
		self.0
			.poll_open_bi(waiter, options)
			.map_ok(|(send, recv)| (UnreadSend(send), recv))
	}

	fn send_group(&self, priority: i64) -> Option<poll::Ungrouped> {
		self.0.send_group(priority)
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), memory::Error> {
		self.0.send_datagram_buf(payload, options)
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<bytes::Bytes, memory::Error>> {
		self.0.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		self.0.max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.0.protocol()
	}

	fn address(&self) -> moq_net::transport::Address {
		self.0.address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.0.close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<memory::Error> {
		self.0.poll_closed(waiter)
	}
}

/// A moq-lite-02 client that never takes the SETUP reply ends at the drain deadline:
/// the session is counted before the reply, and the reply is abandoned then, so the
/// drain returns on time even with the server's own accept timeout far later.
#[kio::test]
async fn a_stalled_setup_reply_ends_at_the_drain_deadline() {
	let relay = Node::new();
	let version: moq_net::Version = "moq-lite-02".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialing, accepting) = memory::pair(config);
	let server = moq_net::Server::new()
		.with_versions(version.into())
		.with_timeout(Some(DRAIN * 10));
	let grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
	let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).expect("lease");
	let request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
	let admitted = relay.cluster.scope(lease, &request).expect("scoped");
	let served = kio::clock::sim::spawn(async move {
		let handshake = server
			.handshake(moq_net::clock::Instant::now(), Unread(accepting))
			.await
			.expect("handshake");
		admitted.serve(handshake, None).await
	});
	drop(kio::clock::sim::spawn(async move {
		let _ = moq_net::Client::new()
			.with_versions(version.into())
			.connect(moq_net::clock::Instant::now(), dialing)
			.await;
	}));

	// Counted while the reply is stuck.
	let mut tally = relay.shutdown.clone();
	kio::clock::timeout(TIMEOUT, async {
		while tally.tally().open < 1 {
			tally.changed().await;
		}
	})
	.await
	.expect("the session was never counted");

	let started = kio::clock::Instant::now();
	relay.trigger.start();
	kio::clock::timeout(DRAIN + Duration::from_secs(1), relay.shutdown.drained())
		.await
		.expect("a stalled SETUP reply held the drain past its deadline");
	assert!(started.elapsed() >= DRAIN, "drained before the deadline");
	let served = served.await.expect("serve task");
	assert!(served.is_err(), "a stalled reply was answered");
}

/// The transport side of the runner. Withholding a reply stalls a dial.
type Dial = tokio::sync::oneshot::Sender<anyhow::Result<memory::Session>>;

struct Runner {
	dials: tokio::sync::mpsc::UnboundedReceiver<Dial>,
	task: kio::clock::sim::JoinHandle<anyhow::Result<()>>,
}

impl Runner {
	fn new(node: &Node) -> Self {
		let (tx, dials) = tokio::sync::mpsc::unbounded_channel::<Dial>();
		let link = node.cluster.peer_link(Link::Peer);
		let task = kio::clock::sim::spawn(link.run(Default::default(), move |client| {
			let (reply, result) = tokio::sync::oneshot::channel();
			tx.send(reply).expect("dial receiver");
			async move {
				let transport = result.await??;
				let (session, driver) = client
					.with_versions(newest().into())
					.connect(kio::clock::now(), transport)
					.await?;
				drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
				Ok(session)
			}
		}));
		Self { dials, task }
	}

	async fn next(&mut self) -> Dial {
		self.dials.recv().await.expect("runner stopped dialing")
	}

	async fn stop(mut self, node: &Node) {
		node.trigger.start();
		let summary = node.shutdown.drained().await;
		assert_eq!(summary.forced, 0);
		assert!(summary.elapsed < DRAIN);
		self.task.await.expect("runner task").expect("shutdown");
		assert!(self.dials.recv().await.is_none(), "redial during shutdown");
	}
}

async fn answer(dial: Dial, peer: &Node) -> moq_net::Session {
	let mut config = memory::Config::default();
	config.protocol = Some(newest().alpn().to_string());
	let (client, server) = memory::pair(config);
	assert!(dial.send(Ok(client)).is_ok());
	let handshake = moq_net::Server::new()
		.with_versions(newest().into())
		.with_subscriber(peer.cluster.origin.clone())
		.handshake(kio::clock::now(), server)
		.await
		.unwrap();
	let (session, driver) = handshake.ok().await.unwrap();
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	session
}

#[kio::test]
async fn runner_backs_off_and_drains_the_connected_peer() {
	let (node, peer) = (Node::new(), Node::new());
	let _route = node.publish("live/start");
	let mut runner = Runner::new(&node);
	let mut dial = runner.next().await;
	let initial = moq_net::reconnect::Backoff::default().initial;
	for cap in [initial, initial * 2] {
		let start = kio::clock::now();
		assert!(dial.send(Err(anyhow::anyhow!("peer offline"))).is_ok());
		dial = runner.next().await;
		let elapsed = kio::clock::now().saturating_duration_since(start);
		assert!((cap / 4..=cap).contains(&elapsed));
	}
	let session = answer(dial, &peer).await;
	routed(&peer.cluster.origin, "live/start").await;
	// An accepted client keeps the link open until the peer sees GOAWAY.
	let accepted = node.shutdown.serve();
	node.trigger.start();
	kio::wait(|waiter| session.draining().poll(waiter))
		.await
		.expect("shutdown GOAWAY");
	assert!(futures_util::poll!(Box::pin(session.closed())).is_pending());
	drop(accepted);
	runner.stop(&node).await;
	session.closed().await;
}

#[kio::test]
async fn runner_replaces_a_draining_peer_before_retiring_it() {
	let (node, first, second) = (Node::new(), Node::new(), Node::new());
	let _route = node.publish("live/switch");
	let mut runner = Runner::new(&node);
	let old = answer(runner.next().await, &first).await;
	routed(&first.cluster.origin, "live/switch").await;
	kio::clock::sleep(moq_net::reconnect::Backoff::default().healthy).await;
	old.goaway(moq_net::goaway::Goaway::redirect("https://other.example/".to_string()))
		.unwrap();
	let next = runner.next().await;
	assert!(futures_util::poll!(Box::pin(old.closed())).is_pending());
	let replacement = answer(next, &second).await;
	routed(&second.cluster.origin, "live/switch").await;
	old.closed().await;
	runner.stop(&node).await;
	replacement.closed().await;
}

#[kio::test]
async fn runner_cancels_a_redial_and_drains_the_only_predecessor() {
	let (node, peer) = (Node::new(), Node::new());
	let mut runner = Runner::new(&node);
	let old = answer(runner.next().await, &peer).await;
	kio::clock::sleep(moq_net::reconnect::Backoff::default().healthy).await;
	old.goaway(moq_net::goaway::Goaway::new()).unwrap();
	let pending = runner.next().await;
	// Nothing replaced it, so it still serves past the handover and drains like a live session.
	kio::clock::sleep(cluster::PeerLinkConfig::default().handover * 2).await;
	let accepted = node.shutdown.serve();
	node.trigger.start();
	kio::wait(|waiter| old.draining().poll(waiter))
		.await
		.expect("predecessor GOAWAY");
	assert!(futures_util::poll!(Box::pin(old.closed())).is_pending());
	drop(accepted);
	runner.stop(&node).await;
	assert!(pending.is_closed());
	old.closed().await;
}

#[kio::test]
async fn runner_releases_the_link_while_disconnected() {
	let node = Node::new();
	let mut runner = Runner::new(&node);
	let pending = runner.next().await;
	runner.stop(&node).await;
	assert!(pending.is_closed());

	let node = Node::new();
	node.trigger.start();
	Runner::new(&node).stop(&node).await;
}

#[kio::test]
async fn runner_reconnects_after_the_serving_session_breaks() {
	let (node, peer) = (Node::new(), Node::new());
	let _route = node.publish("live/recover");
	let mut runner = Runner::new(&node);
	let session = answer(runner.next().await, &peer).await;
	routed(&peer.cluster.origin, "live/recover").await;
	let start = kio::clock::now();
	session.abort(moq_net::Error::Closed);
	let dial = runner.next().await;
	let elapsed = kio::clock::now().saturating_duration_since(start);
	let initial = moq_net::reconnect::Backoff::default().initial;
	assert!((initial / 4..=initial).contains(&elapsed));
	let replacement = Node::new();
	let _session = answer(dial, &replacement).await;
	routed(&replacement.cluster.origin, "live/recover").await;
	runner.stop(&node).await;
}

/// The dial returned a driven session, but its server has not answered SETUP.
/// Both the old and new sessions still belong to this single link.
#[kio::test]
async fn runner_stops_during_an_overlapping_handshake() {
	let (node, peer) = (Node::new(), Node::new());
	let mut runner = Runner::new(&node);
	let old = answer(runner.next().await, &peer).await;
	kio::clock::sleep(moq_net::reconnect::Backoff::default().healthy).await;
	old.goaway(moq_net::goaway::Goaway::new()).unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(newest().alpn().to_string());
	let (client, server) = memory::pair(config);
	assert!(runner.next().await.send(Ok(client)).is_ok());
	let _handshake = moq_net::Server::new()
		.with_versions(newest().into())
		.handshake(kio::clock::now(), server.clone())
		.await
		.unwrap();
	let accepted = node.shutdown.serve();
	node.trigger.start();
	// The unanswered replacement must close while the predecessor is still serving.
	kio::wait(|waiter| poll::Session::poll_closed(&server, waiter)).await;
	kio::wait(|waiter| old.draining().poll(waiter))
		.await
		.expect("predecessor GOAWAY");
	assert!(futures_util::poll!(Box::pin(old.closed())).is_pending());
	drop(accepted);
	runner.stop(&node).await;
	old.closed().await;
}

#[kio::test]
async fn runner_yields_to_shutdown_even_without_backoff() {
	let node = Node::new();
	let mut config = cluster::PeerLinkConfig::default();
	config.backoff.initial = Duration::ZERO;
	let mut first = true;
	let link = node.cluster.peer_link(Link::Peer);
	let mut run = Box::pin(link.run(config, |_| {
		assert!(std::mem::take(&mut first), "retried without yielding");
		std::future::ready(Err(anyhow::anyhow!("offline")))
	}));
	assert!(futures_util::poll!(&mut run).is_pending());
	node.trigger.start();
	run.await.unwrap();
	assert_eq!(node.shutdown.drained().await.forced, 0);
}

/// Every retry of one link names the same peer, the ID its dials carry.
#[kio::test]
async fn runner_names_its_peer_when_it_retries() {
	let logs = crate::logs::Logs::default();
	let _capture = logs.capture();
	let node = Node::new();
	let link = node.cluster.peer_link(Link::Peer);
	let mut dials = 0;
	let mut config = cluster::PeerLinkConfig::default();
	config.backoff.timeout = Some(Duration::from_secs(10));
	let run = link.run(config, |_| {
		dials += 1;
		std::future::ready(Err(anyhow::anyhow!("offline")))
	});
	run.await.unwrap_err();
	assert!(dials > 1);

	let text = logs.text();
	let peers: Vec<&str> = text
		.lines()
		.filter(|line| line.contains("retrying peer link"))
		.map(|line| line.split_once("peer=").expect("a retry without its peer").1)
		.collect();
	assert!(peers.len() > 1, "{text}");
	assert!(peers.iter().all(|peer| *peer == peers[0]), "{text}");
}

#[kio::test]
async fn runner_waits_out_a_young_peer_even_when_goaway_names_a_uri() {
	let (node, peer) = (Node::new(), Node::new());
	let mut runner = Runner::new(&node);
	let session = answer(runner.next().await, &peer).await;
	session
		.goaway(moq_net::goaway::Goaway::redirect("https://other.example/"))
		.unwrap();
	// A redial would have completed its initial backoff by now.
	kio::clock::sleep(moq_net::reconnect::Backoff::default().initial).await;
	assert!(futures_util::poll!(Box::pin(runner.next())).is_pending());
	session.abort(moq_net::Error::Closed);
	let pending = runner.next().await;
	runner.stop(&node).await;
	assert!(pending.is_closed());
}

#[kio::test]
async fn runner_yields_after_an_immediately_closed_session() {
	let (node, peer) = (Node::new(), Node::new());
	let _route = node.publish("live/close");
	let (link, session, _) = node.dial(Link::Peer, &peer, Some(Link::Peer)).await;
	routed(&peer.cluster.origin, "live/close").await;
	session.abort(moq_net::Error::Closed);
	session.closed().await;
	let mut config = cluster::PeerLinkConfig::default();
	config.backoff.initial = Duration::ZERO;
	let mut first = true;
	let mut run = Box::pin(link.run(config, |_| {
		assert!(std::mem::take(&mut first), "redialed without yielding");
		std::future::ready(Ok(session.clone()))
	}));
	assert!(futures_util::poll!(&mut run).is_pending());
	node.trigger.start();
	run.await.unwrap();
	assert_eq!(node.shutdown.drained().await.forced, 0);
}

// Older wires admit a subscription optimistically, then report refusal on its first read.
async fn refused(broadcast: &moq_net::broadcast::Consumer, name: &str) -> bool {
	let Ok(mut sub) = broadcast.track(name).unwrap().subscribe(None).await else {
		return true;
	};
	sub.recv_group().await.is_err()
}

fn read_grant(source: &str) -> moq_auth::Grant {
	moq_auth::Grant::new(moq_auth::Prefixes::new(), source.parse::<moq_auth::Prefix>().unwrap())
}

async fn viewer(
	cluster: &Cluster,
	version: moq_net::Version,
	grant: moq_auth::Grant,
) -> (moq_net::Session, moq_auth::lease::Producer) {
	let (auth, mut admissions) = auth::Auth::embedded("relay");
	let (owner, lease) = moq_auth::lease::Producer::new(grant);
	let received = moq_relay::sim::origin();
	let mut routes = received.consume().with_hidden(true).routes();
	let client = moq_net::Client::new().with_subscriber(received);
	let (session, ()) = futures_util::future::join(crate::memory::connect(client, version, cluster, &auth), async {
		admissions.next().await.unwrap().grant(lease);
	})
	.await;
	let session = session.unwrap();
	kio::wait(|waiter| routes.poll_synced(waiter)).await;
	assert!(routes.poll_next(&kio::Waiter::noop()).is_pending());
	(session, owner)
}

#[kio::test]
async fn unlisted_direct_reads_follow_each_viewers_source_grant() {
	use moq_net::{Path, broadcast, origin, track};
	for &version in moq_net::Version::ALL {
		let recording = broadcast::Info::new().produce();
		let video = recording
			.create_track(
				"video",
				track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let _audio = recording.create_track("audio", track::Info::default()).unwrap();
		let answer = origin::Unlisted::new(Path::from_static("camera/a"), &recording);
		let cluster = crate::memory::cluster();
		cluster.on_unlisted(move |request| {
			if request.path().as_str() == "replay/a" {
				request.serve_unlisted(answer.clone());
			}
		});
		let (first, narrow) = viewer(&cluster, version, read_grant("camera/a")).await;
		let (second, _keep) = viewer(&cluster, version, read_grant("camera")).await;
		let (denied, _deny) = viewer(&cluster, version, read_grant("replay")).await;
		let a = first.consume_broadcast("replay/a").unwrap();
		let b = second.consume_broadcast("replay/a").unwrap();
		let mut one = a.track("video").unwrap().subscribe(None).await.unwrap();
		let mut two = b.track("video").unwrap().subscribe(None).await.unwrap();
		let blocked = denied.consume_broadcast("replay/a").unwrap();
		assert!(refused(&blocked, "video").await, "{version}");
		if let Some(grant) = first.auth().grant().peek() {
			assert!(grant.subscribe.matches("camera/a"));
			assert!(!grant.subscribe.matches("replay/a"));
			assert!(grant.publish.is_empty());
		}
		let send = |ms, payload: &'static [u8]| {
			video
				.append_group(Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), payload))
				.unwrap()
				.finish()
				.unwrap();
		};
		send(0, b"first");
		for sub in [&mut one, &mut two] {
			let mut group = sub.recv_group().await.unwrap().unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload, b"first".as_ref());
		}
		narrow.update(read_grant("camera/b"));
		assert!(one.recv_group().await.is_err(), "{version}");
		assert!(refused(&a, "audio").await, "{version}");
		send(1, b"next");
		let mut group = two.recv_group().await.unwrap().unwrap();
		assert_eq!(group.read_frame().await.unwrap().unwrap().payload, b"next".as_ref());
		let mut routes = cluster.origin.consume().with_hidden(true).routes();
		kio::wait(|waiter| routes.poll_synced(waiter)).await;
		assert!(routes.poll_next(&kio::Waiter::noop()).is_pending());
	}
}

/// A served session keeps its cluster: with the caller's handle gone, a subscriber's
/// unlisted read still reaches the resolver and its frames.
#[kio::test]
async fn unlisted_reads_outlive_the_callers_cluster_handle() {
	use moq_net::{Path, broadcast, origin, track};
	let recording = broadcast::Info::new().produce();
	let video = recording
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let answer = origin::Unlisted::new(Path::from_static("camera/a"), &recording);
	let cluster = crate::memory::cluster();
	cluster.on_unlisted(move |request| {
		if request.path().as_str() == "replay/a" {
			request.serve_unlisted(answer.clone());
		}
	});
	let (session, _lease) = viewer(&cluster, newest(), read_grant("camera/a")).await;
	drop(cluster);
	let replay = session.consume_broadcast("replay/a").unwrap();
	let mut sub = replay.track("video").unwrap().subscribe(None).await.unwrap();
	video
		.append_group(Frame::new(moq_net::Timestamp::from_millis(0).unwrap(), b"first"))
		.unwrap()
		.finish()
		.unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload, b"first".as_ref());
}

#[kio::test]
async fn peers_never_consult_the_unlisted_resolver() {
	let cluster = crate::memory::cluster();
	cluster.on_unlisted(|_| panic!("a peer must not reach the local resolver"));
	let mut grant = read_grant("replay");
	grant.link = Some(Link::Peer);
	let (peer, _lease) = viewer(&cluster, newest(), grant).await;
	let alias = peer.consume_broadcast("replay/a").unwrap();
	assert!(refused(&alias, "video").await);
}
