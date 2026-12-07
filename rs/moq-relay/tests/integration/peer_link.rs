//! Cluster peer links over sessions an embedder runs itself, on the in-memory
//! transport and kio's simulator: the dialing side takes a
//! [`Cluster::peer_link`](moq_relay::cluster::Cluster::peer_link), and the accepting
//! side admits the session under a grant naming the link, through a lease,
//! [`Cluster::scope`](moq_relay::cluster::Cluster::scope), and
//! [`supervise`](moq_relay::supervise).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_auth::Link;
use moq_net::frame::Frame;
use moq_net::transport::memory;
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

	/// Accepts `link` as a session under a grant to everything that names `granted`,
	/// as an embedder does: a lease, [`Cluster::scope`], a drain count taken before
	/// the SETUP reply, and [`moq_relay::supervise`]. Returns the session's limits.
	fn accept(&self, link: memory::Session, granted: Option<Link>) -> moq_net::session::Limits {
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		grant.link = granted;
		let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).expect("lease");
		let request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
		let admitted = self.cluster.scope(lease, &request).expect("scoped");
		let limits = admitted.limits;
		let shutdown = self.shutdown.clone();
		// The accepting side runs on its own task: from lite-05 on, the SETUP it waits
		// for is written by the dialer's driver, which runs once `connect` returns.
		drop(kio::clock::sim::spawn(async move {
			let server = moq_net::Server::new().with_versions(newest().into());
			let handshake = server
				.handshake(moq_net::clock::Instant::now(), link)
				.await
				.expect("handshake");
			let serving = shutdown.serve();
			let mut handshake = handshake.with_stats(admitted.stats).with_limits(admitted.limits);
			if let Some(subscriber) = admitted.subscriber {
				handshake = handshake.with_publisher(subscriber);
			}
			if let Some(publisher) = admitted.publisher {
				handshake = handshake.with_subscriber(publisher);
			}
			let (session, driver) = handshake.ok().await.expect("accepted link");
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			let _ = moq_relay::supervise(session, admitted.lease, serving, None).await;
		}));
		limits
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
