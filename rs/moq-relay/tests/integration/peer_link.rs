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
		self.serve(link, fixed(grant), None, server).0
	}

	/// Accepts `link` from `server` on `lease`, as an embedder does: [`Cluster::scope`]
	/// and [`Admitted::serve`](cluster::Admitted::serve). Returns
	/// the session's limits and what `serve` returned.
	fn serve(
		&self,
		link: memory::Session,
		lease: auth::Lease,
		role: Option<moq_auth::Role>,
		server: moq_net::Server,
	) -> (
		moq_net::session::Limits,
		kio::clock::sim::JoinHandle<anyhow::Result<()>>,
	) {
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
			.with_publisher(link.publisher.clone())
			.with_subscriber(link.subscriber.clone())
			.with_limits(link.limits)
			.with_stats(link.stats.clone());
		let (session, driver) = client
			.connect(moq_net::clock::Instant::now(), dialing)
			.await
			.expect("dialed link");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		(link, session, limits)
	}
}

/// A lease on `grant`, which never changes.
fn fixed(grant: moq_auth::Grant) -> auth::Lease {
	auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).expect("lease")
}

/// A lease on `grant` and the producer that changes it.
fn changing(grant: moq_auth::Grant) -> (auth::Lease, moq_auth::lease::Producer) {
	let (producer, consumer) = moq_auth::lease::Producer::new(grant);
	(auth::Lease::new("/", consumer).expect("lease"), producer)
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
			let (lease, ()) = futures::future::join(auth.admit(request.clone()), async {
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

			let _token = if matches!(alpn, "moq-lite-07" | "moq-lite-08-wip") {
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
	assert_eq!(link.limits.announces, PEER_ANNOUNCES);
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
		let (_, _served) = relay.serve(accepting, fixed(grant), role, server);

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
		let (_, _served) = relay.serve(accepting, fixed(grant), role, server);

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

	fn send_datagram(
		&self,
		payload: bytes::Bytes,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), memory::Error> {
		self.0.send_datagram(payload, options)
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

/// A grant of `publish` and `subscribe`, relative to the root.
fn grant(publish: &str, subscribe: &str) -> moq_auth::Grant {
	let prefix = |prefix: &str| prefix.parse::<moq_auth::Prefix>().unwrap();
	moq_auth::Grant::new(prefix(publish), prefix(subscribe))
}

/// Waits until `seen` holds `path` as `active`, or panics after [`TIMEOUT`].
async fn recorded(seen: &Mutex<Vec<(String, bool)>>, path: &str, active: bool) {
	kio::clock::timeout(TIMEOUT, async {
		while !seen.lock().unwrap().contains(&(path.to_string(), active)) {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{path} never went active={active}: {:?}", seen.lock().unwrap()));
}

/// Whether `path`'s latest record in `seen` is active.
fn active(seen: &Mutex<Vec<(String, bool)>>, path: &str) -> bool {
	let seen = seen.lock().unwrap();
	seen.iter()
		.rev()
		.find(|(seen, _)| seen == path)
		.is_some_and(|(_, active)| *active)
}

/// An embedder's session admitted on a lease whose grant may change. The relay
/// carries `room/a/cam` and `room/b/cam`, each with one group, and the client publishes
/// what [`publish`](Self::publish) adds.
struct Live {
	_relay: Node,
	/// The routes the relay learned from the session.
	learned: Arc<Mutex<Vec<(String, bool)>>>,
	/// The routes the session learned from the relay.
	seen: Arc<Mutex<Vec<(String, bool)>>>,
	/// What the client publishes through the session.
	mine: moq_net::origin::Producer,
	/// What the client reads through the session.
	read: moq_net::origin::Consumer,
	session: moq_net::Session,
	version: moq_net::Version,
	_served: kio::clock::sim::JoinHandle<anyhow::Result<()>>,
	routes: Vec<moq_net::origin::Route>,
	_tracks: Vec<moq_net::track::Producer>,
}

impl Live {
	async fn new(version: moq_net::Version, lease: auth::Lease) -> Self {
		let relay = Node::new();
		let learned = learned(&relay);
		let mut routes = Vec::new();
		let mut tracks = Vec::new();
		for path in ["room/a/cam", "room/b/cam"] {
			let route = relay.publish(path);
			let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
			let track = route.broadcast().create_track("video", info).expect("create track");
			let group = track
				.append_group(Frame::new(moq_net::Timestamp::from_millis(0).unwrap(), path.as_bytes()))
				.expect("append group");
			group.finish().expect("finish group");
			routes.push(route);
			tracks.push(track);
		}

		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (dialing, accepting) = memory::pair(config);
		let server = moq_net::Server::new().with_versions(version.into());
		let (_, served) = relay.serve(accepting, lease, None, server);

		let mine = moq_relay::sim::origin();
		let received = moq_relay::sim::origin();
		let seen = record(received.consume().with_hidden(true).routes());
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(mine.consume())
			.with_subscriber(received.clone())
			.connect(moq_net::clock::Instant::now(), dialing)
			.await
			.expect("connect");
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		Self {
			_relay: relay,
			learned,
			seen,
			mine,
			read: received.consume(),
			session,
			version,
			_served: served,
			routes,
			_tracks: tracks,
		}
	}

	/// Publishes `room/<under>/up` from the client.
	fn publish(&mut self, under: &str) {
		let path = format!("room/{under}/up");
		let route = self.mine.route(path.as_str(), moq_net::origin::RouteOptions::default());
		self.routes.push(route.expect("create broadcast"));
	}

	/// Waits until a client that knows its grant (moq-lite-07) sees it cover
	/// publishing `room/<under>/up`, so it announces there once published. The
	/// relay applies a re-check before the client learns of it.
	async fn granted(&self, under: &str) {
		if self.version.to_string() != "moq-lite-07" {
			return;
		}
		let path = format!("room/{under}/up");
		let mut watch = self.session.auth().grant();
		kio::clock::timeout(TIMEOUT, async {
			while !watch.peek().is_some_and(|grant| grant.publish.matches(&path)) {
				watch.changed().await.expect("grant watch ended");
			}
		})
		.await
		.unwrap_or_else(|_| panic!("the client never saw a grant to publish {path}"));
	}

	/// Asserts the session reaches `room/<under>`: the relay learns `room/<under>/up`
	/// from it, and the client reads the group of `room/<under>/cam`.
	async fn reaches(&self, under: &str) {
		recorded(&self.learned, &format!("room/{under}/up"), true).await;
		let path = format!("room/{under}/cam");
		recorded(&self.seen, &path, true).await;
		let broadcast = kio::clock::timeout(TIMEOUT, self.read.request(path.as_str(), None))
			.await
			.expect("request timeout")
			.unwrap_or_else(|err| panic!("{path} refused: {err:?}"));
		let mut sub = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
		let mut group = kio::clock::timeout(TIMEOUT, sub.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("a group");
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload, path.as_bytes());
	}

	/// Asserts, a second after any change, that the session does not reach
	/// `room/<under>`: the relay holds no route from it there, the client sees none,
	/// and the client reads nothing of `room/<under>/cam` when it asks.
	async fn misses(&self, under: &str) {
		kio::clock::sleep(Duration::from_secs(1)).await;
		let up = format!("room/{under}/up");
		let cam = format!("room/{under}/cam");
		assert!(!active(&self.learned, &up), "the relay holds {up}");
		assert!(!active(&self.seen, &cam), "the client sees {cam}");
		let requested = kio::clock::timeout(TIMEOUT, self.read.request(cam.as_str(), None))
			.await
			.expect("request timeout");
		if let Ok(broadcast) = requested {
			let mut sub = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
			let got = kio::clock::timeout(TIMEOUT, sub.recv_group())
				.await
				.expect("group timeout");
			assert!(!matches!(got, Ok(Some(_))), "the client read {cam}");
		}
	}
}

/// The versions the embedder tests run: moq-lite with and without in-band AUTH, and
/// moq-transport.
fn versions() -> [moq_net::Version; 4] {
	["moq-lite-07", "moq-lite-06", "moq-lite-05", "moq-transport-22"].map(|version| version.parse().unwrap())
}

/// A re-check that widens an embedder's grant applies in place, as an in-band AUTH
/// does on the relay's own listeners: the session publishes and reads the new path
/// without reconnecting.
#[kio::test]
async fn a_widened_grant_applies_to_an_embedder_session_in_place() {
	for version in versions() {
		let (lease, producer) = changing(grant("room/a", "room/a"));
		let mut live = Live::new(version, lease).await;
		live.publish("a");
		live.reaches("a").await;
		live.misses("b").await;

		producer.update(grant("room", "room"));
		live.granted("b").await;
		live.publish("b");
		live.reaches("b").await;
		live.reaches("a").await;
	}
}

/// A re-check that narrows an embedder's grant withdraws what it no longer covers in
/// place, and keeps the rest.
#[kio::test]
async fn a_narrowed_grant_applies_to_an_embedder_session_in_place() {
	for version in versions() {
		let (lease, producer) = changing(grant("room", "room"));
		let mut live = Live::new(version, lease).await;
		live.publish("a");
		live.publish("b");
		live.reaches("a").await;
		live.reaches("b").await;

		producer.update(grant("room/a", "room/a"));
		recorded(&live.learned, "room/b/up", false).await;
		recorded(&live.seen, "room/b/cam", false).await;
		live.misses("b").await;
		live.reaches("a").await;
	}
}

/// An embedder's session reaches nothing outside its live grant, though its origins
/// open the whole root: the relay takes no announce from it there, offers it none,
/// and serves it no subscription. A client that knows its grant (moq-lite-07) never
/// announces outside it, so only the others try.
#[kio::test]
async fn an_embedder_session_reaches_nothing_outside_its_grant() {
	for version in versions() {
		let (lease, producer) = changing(grant("room/a", "room/a"));
		let mut live = Live::new(version, lease).await;
		live.publish("a");
		if version.to_string() != "moq-lite-07" {
			live.publish("b");
		}
		live.reaches("a").await;
		live.misses("b").await;

		// A re-check to a disjoint grant moves the session rather than adding to it.
		producer.update(grant("room/b", "room/b"));
		live.granted("b").await;
		live.publish("b");
		recorded(&live.learned, "room/a/up", false).await;
		live.reaches("b").await;
		live.misses("a").await;
	}
}

/// A role-less session admitted only to subscribe has a publisher origin open to the
/// whole root, yet the relay takes none of its announces until a re-check grants it
/// publishing, which then applies in place. A client that knows its grant
/// (moq-lite-07) does not announce before then, so only the others try.
#[kio::test]
async fn a_subscribe_only_embedder_session_publishes_once_granted() {
	let subscribe_only =
		|| moq_auth::Grant::new(moq_auth::Prefixes::new(), "room".parse::<moq_auth::Prefix>().unwrap());
	for version in versions() {
		let (lease, producer) = changing(subscribe_only());
		let mut live = Live::new(version, lease).await;
		let knows = version.to_string() == "moq-lite-07";
		if !knows {
			live.publish("a");
		}
		recorded(&live.seen, "room/a/cam", true).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(
			!active(&live.learned, "room/a/up"),
			"{version}: the relay took an announce"
		);

		producer.update(grant("room", "room"));
		if knows {
			live.granted("a").await;
			live.publish("a");
		}
		live.reaches("a").await;
	}
}

/// A token the client presents in band on an embedder's session widens what it
/// reaches in place, on top of the grant it was admitted on.
#[kio::test]
async fn an_in_band_token_widens_an_embedder_session_in_place() {
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let decider = kio::clock::sim::spawn(async move {
		let admitted = admissions.next().await.expect("the session asks to connect");
		assert!(!admitted.attached());
		admitted.grant(moq_auth::lease::Consumer::fixed(grant("room/a", "room/a")));
		let attached = admissions.next().await.expect("the client attaches a token");
		assert!(attached.attached());
		attached.grant(moq_auth::lease::Consumer::fixed(grant("room/b", "room/b")));
		admissions
	});
	let request = auth.request(moq_auth::Transport::Embedded, "/");
	let lease = kio::clock::timeout(TIMEOUT, auth.admit(request))
		.await
		.expect("admit timeout")
		.expect("admitted");
	let mut live = Live::new("moq-lite-07".parse().unwrap(), lease).await;
	live.publish("a");
	live.reaches("a").await;
	live.misses("b").await;

	let token = live.session.auth().add("wider").expect("add a token");
	kio::clock::timeout(TIMEOUT, token.answered())
		.await
		.expect("answer timeout")
		.expect("token granted");
	live.publish("b");
	live.reaches("b").await;
	live.reaches("a").await;
	drop(decider);
}
