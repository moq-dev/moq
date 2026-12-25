//! A draining relay drains the cluster links it dialed, as it does those it accepted:
//! each peer hears its GOAWAY and ranks its routes as draining, and the
//! relay closes each link once its accepted sessions have left and nothing reads
//! through it.
//!
//! Three real relays on loopback: C dials A, and L dials both. L drains, so A and C
//! each hear L's GOAWAY themselves and rank what they learned there as draining, with no
//! relay sending a DRAIN. A reader at A reads L's
//! broadcast, so a link stays up while it reads, and L exits once it stops.

use moq_net::frame::Frame;
use std::time::Duration;

use moq_net::origin::{Cost, RouteKind};
use moq_net::stats::{Registry, Routes, Withdrawal};
use moq_relay::{Relay, shutdown};

use crate::timed;

/// Only a hang reaches it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// One relay running on the test runtime.
struct Node {
	port: u16,
	stats: Registry,
	origin: moq_net::origin::Producer,
	cluster: moq_relay::cluster::Cluster,
	/// An embedder's clone, which must not keep the stats broadcast going.
	_producer: moq_stats::Producer,
	trigger: shutdown::Trigger,
	shutdown: shutdown::Observer,
	running: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Node {
	/// A relay `name` draining over `drain`, dialing each port in `peers` as a cluster
	/// peer and admitting every session as one.
	async fn start(name: &str, peers: &[u16], drain: Duration) -> Self {
		let mut config = crate::relay_config();
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.drain_timeout = Some(drain.into());
		// Counted, but published only once.
		config.stats.mode = Some(moq_relay::stats::Mode::Full);
		config.stats.node = Some(name.into());
		config.stats.interval = Some(Duration::from_secs(3600).into());
		config.connect.tls.insecure = Some(true);
		config.connect.websocket.enabled = Some(false);
		// Only lite-07 carries the route layer, which a relay offers only when asked.
		let lite07: moq_net::Version = "moq-lite-07".parse().unwrap();
		config.listen.version = vec![lite07];
		config.connect.version = vec![lite07];
		config.cluster.connect = peers
			.iter()
			.map(|port| moq_relay::cluster::Peer::new(format!("https://127.0.0.1:{port}/")))
			.collect();
		let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
		// A peer grant, as a deployment's auth gives its relays: only a peer exchanges routes.
		let mut admissions = relay.admissions().expect("embedded auth");
		tokio::spawn(async move {
			let mut leases = Vec::new();
			while let Some(admission) = admissions.next().await {
				let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
				grant.link = Some(moq_auth::Link::Peer);
				let (lease, consumer) = moq_auth::lease::Producer::new(grant);
				admission.grant(consumer);
				leases.push(lease);
			}
		});
		let port = relay.quic_addr().expect("bound UDP").port();
		let stats = relay.cluster().stats.clone();
		let origin = relay.cluster().origin.clone();
		let cluster = relay.cluster().clone();
		let producer = relay.stats().clone();
		let trigger = relay.shutdown_trigger().clone();
		let shutdown = relay.shutdown().clone();
		let ready = relay.ready();
		let running = tokio::spawn(relay.run());
		ready.wait().await.expect("relay ready");
		Self {
			port,
			stats,
			origin,
			cluster,
			_producer: producer,
			trigger,
			shutdown,
			running,
		}
	}

	/// The route-layer counters of every session, summed over tiers.
	fn routes(&self) -> Routes {
		let mut routes = Routes::default();
		for (_, presence) in self.stats.snapshot().sessions() {
			routes.add(presence.routes);
		}
		routes
	}

	/// Sessions open now, accepted and dialed.
	fn active(&self) -> u64 {
		self.stats
			.snapshot()
			.sessions()
			.iter()
			.map(|(_, presence)| presence.active())
			.sum()
	}

	/// Publish the broadcast `name` from this relay.
	fn publish(&self, name: &str) -> moq_net::origin::Route {
		self.origin
			.route(name, moq_net::origin::RouteOptions::default())
			.expect("create broadcast")
	}

	/// Resolve once this relay's route for `name` comes straight from its publisher: one
	/// unpriced link, costing 1, where a route through another neighbour costs 2. The
	/// relay forwards that route to its other neighbours as it takes it.
	async fn direct(&self, name: &str) {
		let mut routes = self.origin.consume().routes();
		kio::clock::timeout(TIMEOUT, async {
			loop {
				let event = routes.next().await.expect("origin open");
				let live = matches!(event.kind, RouteKind::Start | RouteKind::Update | RouteKind::Restart);
				let route = &event.announce;
				if live && route.prefix.as_str() == name && route.route.cost() == Cost::new(1) {
					return;
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("timed out taking a direct route to {name}"));
	}

	/// Resolve once this relay has an active route for `name`.
	async fn learns(&self, name: &str) {
		kio::clock::timeout(TIMEOUT, self.origin.consume().follow(name, None).unwrap().available())
			.await
			.unwrap_or_else(|_| panic!("timed out learning {name}"))
			.expect("resolves");
	}

	/// Resolve once this relay's route for `name` ranks as draining.
	async fn drains(&self, name: &str) {
		let mut routes = self.origin.consume().routes();
		kio::clock::timeout(TIMEOUT, async {
			loop {
				let event = routes.next().await.expect("origin open");
				if event.announce.prefix.as_str() == name && event.announce.route.draining() {
					return;
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("timed out ranking {name} as draining"));
	}

	/// Drain and wait for the relay to exit.
	async fn stop(self) {
		self.trigger.start();
		kio::clock::timeout(TIMEOUT, self.running)
			.await
			.expect("relay exits")
			.expect("relay task")
			.expect("relay run");
	}
}

/// A and C linked, then L dialing both and draining over `drain`, with a reader at A
/// reading L's broadcast `l` through L's links.
struct Mesh {
	a: Node,
	c: Node,
	l: Node,
	_broadcasts: [moq_net::origin::Route; 3],
	track: moq_net::track::Producer,
	reader: moq_net::track::Subscriber,
}

impl Mesh {
	async fn start(drain: Duration) -> Self {
		kio::clock::host_time(); // real relays on real sockets
		moq_tokio::crypto::install_default();

		// A and C first, until each learns the other's broadcast over the one link between
		// them: their route exchange is then up, so each forwards L's routes to the other as
		// it learns them.
		let a = Node::start("a", &[], Duration::ZERO).await;
		let c = Node::start("c", &[a.port], Duration::ZERO).await;
		let broadcast_a = a.publish("a");
		let broadcast_c = c.publish("c");
		a.learns("c").await;
		c.learns("a").await;

		// Then L, dialing both, until each neighbour takes L's route straight from L and so
		// has forwarded it to the other.
		let l = Node::start("l", &[a.port, c.port], drain).await;
		let broadcast_l = l.publish("l");
		let track = broadcast_l.broadcast().create_track("video", timed()).unwrap();
		kio::clock::timeout(TIMEOUT, async {
			while l.active() < 2 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("L dials both");
		a.direct("l").await;
		c.direct("l").await;

		let remote = kio::clock::timeout(TIMEOUT, a.origin.consume().follow("l", None).unwrap().available())
			.await
			.expect("A learns l")
			.expect("resolves")
			.expect("announced");
		let reader = remote.track("video").unwrap().subscribe(None).await.unwrap();
		let mut mesh = Self {
			a,
			c,
			l,
			_broadcasts: [broadcast_a, broadcast_c, broadcast_l],
			track,
			reader,
		};
		mesh.reads().await;
		mesh
	}

	/// Write a group at L and wait for the reader at A to receive it.
	async fn reads(&mut self) {
		let sequence = self.track.largest().map_or(0, |largest| largest.group + 1);
		let group = self
			.track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(sequence).unwrap(),
				b"l".as_ref(),
			))
			.unwrap();
		group.finish().unwrap();
		loop {
			let group = kio::clock::timeout(TIMEOUT, self.reader.recv_group())
				.await
				.expect("the reader at A starved")
				.expect("the read failed")
				.expect("the track ended");
			if group.start >= sequence {
				return;
			}
		}
	}

	/// Resolve once A and C each rank L's broadcast as draining: every link to L heard its
	/// GOAWAY, and neither offers the other a way around it.
	async fn told(&self) {
		tokio::join!(self.a.drains("l"), self.c.drains("l"));
	}
}

/// L holds a link while the reader at A reads through it, and exits once it stops,
/// long before its deadline, with nothing force-closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draining_relay_closes_its_dialed_links_once_nothing_reads_them() {
	// Far past every wait below, so only links closing on their own let L exit in time.
	const DRAIN: Duration = Duration::from_secs(600);
	let mut mesh = Mesh::start(DRAIN).await;

	let started = kio::clock::now();
	mesh.l.trigger.start();
	mesh.told().await;

	// The reader still reads, so L still serves it.
	mesh.reads().await;
	assert!(!mesh.l.running.is_finished(), "L exited under a reader");

	// The drain travels with the routes alone.
	for node in [&mesh.a, &mesh.c, &mesh.l] {
		assert_eq!(node.routes().sent.count(Withdrawal::Drain), 0, "a relay sent a DRAIN");
	}

	let Mesh { a, c, l, reader, .. } = mesh;
	drop(reader);
	let observer = l.shutdown.clone();
	l.stop().await;
	assert!(started.elapsed() < DRAIN, "L held its links to the deadline");
	assert_eq!(
		observer.drained().await.forced,
		0,
		"a link closed on its own counted as forced"
	);

	c.stop().await;
	a.stop().await;
}

/// A link a reader still reads through at the deadline is closed by it, and counted as
/// forced like any session that never left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dialed_link_still_read_at_the_deadline_is_forced() {
	const DRAIN: Duration = Duration::from_millis(100);
	let mesh = Mesh::start(DRAIN).await;

	let started = kio::clock::now();
	let observer = mesh.l.shutdown.clone();
	let Mesh { a, c, l, reader, .. } = mesh;
	l.stop().await;
	assert!(started.elapsed() >= DRAIN, "L left before its drain deadline");
	assert!(
		observer.drained().await.forced > 0,
		"the read link was not counted as forced"
	);

	drop(reader);
	c.stop().await;
	a.stop().await;
}

/// A publisher's session to the relay at `port`, publishing the broadcast `name`.
async fn publisher(port: u16, name: &str) -> (moq_tokio::Connection, moq_net::origin::Route) {
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.insecure = Some(true);
	config.websocket.enabled = Some(false);
	config.version = vec!["moq-lite-07".parse().unwrap()];
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route(name, moq_net::origin::RouteOptions::default()).unwrap();
	let url: url::Url = format!("https://127.0.0.1:{port}/").parse().unwrap();
	let connection = config
		.init(Default::default())
		.unwrap()
		.with_publisher(origin.consume())
		// Redials the draining relay once and keeps serving there, as a publisher
		// whose replacement relay has yet to come up.
		.with_restart(moq_tokio::Restart::Handoff)
		.connect(url);
	let connection = kio::clock::timeout(TIMEOUT, connection)
		.await
		.expect("publisher connect timed out")
		.expect("publisher connect failed");
	(connection, broadcast)
}

/// A link nothing reads through still announces the broadcast of a publisher that is yet
/// to leave the draining relay, so a neighbour whose only route is that link keeps it,
/// and the relay exits once the publisher leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dialed_link_announces_until_the_relays_publishers_leave() {
	const DRAIN: Duration = Duration::from_secs(600);
	let Mesh { a, c, l, reader, .. } = Mesh::start(DRAIN).await;
	drop(reader);

	let (publisher, _broadcast) = publisher(l.port, "p").await;
	a.learns("p").await;
	let mut routes = a.origin.consume().routes();

	let started = kio::clock::now();
	l.trigger.start();
	// Both neighbours have heard GOAWAY. A new announcement must still cross
	// L's idle links, without a withdrawal of p before it.
	tokio::join!(a.drains("p"), c.drains("p"));
	let _marker = l.publish("after-drain");
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let event = routes.next().await.expect("origin open");
			let gone = matches!(event.kind, RouteKind::End | RouteKind::Offline);
			assert!(
				!(gone && event.announce.prefix.as_str() == "p"),
				"A lost p under its publisher"
			);
			if !gone && event.announce.prefix.as_str() == "after-drain" {
				break;
			}
		}
	})
	.await
	.expect("A never heard the post-GOAWAY announcement");
	assert!(!l.running.is_finished(), "L exited under a publisher");

	publisher.close().await.expect("publisher closes");
	let observer = l.shutdown.clone();
	l.stop().await;
	assert!(started.elapsed() < DRAIN, "L held its links to the deadline");
	assert_eq!(
		observer.drained().await.forced,
		0,
		"a link closed on its own counted as forced"
	);

	c.stop().await;
	a.stop().await;
}

/// Drain L, which publishes a client's broadcast over the link it dialed to A, while a
/// collector at A reads L's stats over that link. The stats last until the client leaves,
/// then end with its final counters, which frees the link for L to exit. The client closes
/// cleanly, or `crashes`.
async fn stats_end_with_the_accepted_sessions(a: &Node, l: Node, drain: Duration, crashes: bool) {
	// Only its first frame is published on the interval, which outlasts the test.
	let mut stats = a.origin.consume().follow(".stats/node/l", None).unwrap();
	let stats = kio::clock::timeout(TIMEOUT, stats.available())
		.await
		.expect("A never learned L's stats")
		.expect("resolves")
		.expect("announced");
	let mut totals = moq_stats::consume::Consumer::new(stats).totals().unwrap();
	kio::clock::timeout(TIMEOUT, totals.next())
		.await
		.expect("no first frame")
		.expect("the read failed")
		.expect("the stats ended");

	let (publisher, _broadcast) = publisher(l.port, "p").await;
	a.learns("p").await;

	let started = kio::clock::now();
	l.trigger.start();
	a.drains("p").await;
	assert!(
		futures::FutureExt::now_or_never(totals.next()).is_none(),
		"stats moved under a publisher"
	);

	match crashes {
		true => publisher.abort(moq_net::Error::Session(moq_net::SessionError::Internal)),
		false => publisher.close().await.expect("publisher closes"),
	}
	let last = kio::clock::timeout(TIMEOUT, async {
		let last = totals.next().await.expect("the read failed");
		assert!(totals.next().await.unwrap().is_none(), "more than one final frame");
		last
	})
	.await
	.expect("the stats never ended")
	.expect("no final frame");
	let mut sessions = moq_net::stats::Presence::default();
	for totals in last.values() {
		sessions.add(totals.sessions);
	}
	// The link and the publisher, which has left.
	assert_eq!((sessions.sessions_started, sessions.sessions_ended), (2, 1), "{last:?}");
	let failed = sessions.sessions_failed;
	let failed = failed.idle_timeout + failed.transport + failed.application + failed.expired;
	assert_eq!(failed, u64::from(crashes), "{last:?}");

	let observer = l.shutdown.clone();
	l.stop().await;
	assert!(started.elapsed() < drain, "L held its link to the deadline");
	assert_eq!(observer.drained().await.forced, 0, "the stats held the link");
}

/// A neighbour's stats collector holds no link the relay dialed past its accepted sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stats_collector_frees_a_dialed_link() {
	const DRAIN: Duration = Duration::from_secs(600);
	kio::clock::host_time(); // real relays on real sockets
	moq_tokio::crypto::install_default();

	let a = Node::start("a", &[], Duration::ZERO).await;
	let l = Node::start("l", &[a.port], DRAIN).await;
	stats_end_with_the_accepted_sessions(&a, l, DRAIN, true).await;
	a.stop().await;
}

/// Nor one its embedder dialed, here over the in-memory transport.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stats_collector_frees_an_embedder_dialed_link() {
	use moq_auth::Link;
	use moq_net::transport::memory;

	const DRAIN: Duration = Duration::from_secs(600);
	kio::clock::host_time(); // real relays on real sockets
	moq_tokio::crypto::install_default();

	let a = Node::start("a", &[], Duration::ZERO).await;
	let l = Node::start("l", &[], DRAIN).await;

	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialing, accepting) = memory::pair(config);

	let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
	grant.link = Some(Link::Peer);
	let lease = moq_relay::auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
	let request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
	let admitted = a.cluster.scope(lease, &request).unwrap();
	let served = tokio::spawn(async move {
		let handshake = moq_net::Server::new()
			.with_versions(version.into())
			.handshake(moq_net::clock::Instant::now(), accepting)
			.await
			.unwrap();
		admitted.serve(handshake, None).await
	});

	let mut dialing = Some(dialing);
	let link = l.cluster.peer_link(Link::Peer);
	let link = tokio::spawn(link.run(Default::default(), move |client| {
		let dialing = dialing.take();
		async move {
			let dialing = dialing.ok_or_else(|| anyhow::anyhow!("the link redialed"))?;
			let (session, driver) = client
				.with_versions(version.into())
				.connect(moq_net::clock::Instant::now(), dialing)
				.await?;
			tokio::spawn(moq_net::clock::run(driver));
			Ok(session)
		}
	}));

	stats_end_with_the_accepted_sessions(&a, l, DRAIN, false).await;
	link.await.expect("link task").expect("link drained");
	let _ = served.await.expect("served");
	a.stop().await;
}
