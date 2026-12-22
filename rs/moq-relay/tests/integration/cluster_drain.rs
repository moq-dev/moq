//! A draining relay's cluster peers redial it once, which reaches a relay serving
//! beside it when one took over, and otherwise stay on the redialed session until
//! it closes and reconnect once its replacement is up.
//!
//! Three relays on kio's simulator: B drains while A and C peer with it. Each peer
//! dials B through a [`Net`], which counts the sessions B accepts, and
//! [`kio::clock::sim::idle`] proves no further dial is on its way.

use std::time::Duration;

use moq_relay::sim::Net;
use moq_relay::{cluster, shutdown};

use crate::memory;

/// How long B drains before it force-closes what is left.
const DRAIN: Duration = Duration::from_secs(30);

/// The capped backoff a peer reconnects within: long enough that only a peer that
/// stopped redialing reaches it, and simulated time skips straight there.
const RECONNECT: Duration = Duration::from_secs(120);

/// Bound `fut` by `limit` of simulated time, panicking with `step` so a hang names the
/// stage that failed.
async fn within<T>(step: &str, limit: Duration, fut: impl std::future::Future<Output = T>) -> T {
	kio::clock::timeout(limit, fut)
		.await
		.unwrap_or_else(|_| panic!("timed out: {step}"))
}

/// Resolve once `origin` has an active route for `name`, as a peer's reconnect would
/// bring at the latest.
async fn learns(step: &str, origin: &moq_net::origin::Producer, name: &str) {
	within(
		step,
		RECONNECT,
		origin.consume().follow(name, None).unwrap().available(),
	)
	.await
	.expect("resolves");
}

/// Past the healthy bar a peer's session must clear for a GOAWAY to read as a
/// restart's, which the peer redials at once.
const HEALTHY: Duration = Duration::from_secs(2);

/// A relay serving as `b`, publishing `b`, that drains over [`DRAIN`] once `trigger`
/// fires. `exited` resolves once its drain ends, as [`moq_relay::Relay::run`]
/// returns.
struct Relay {
	cluster: cluster::Cluster,
	trigger: shutdown::Trigger,
	exited: kio::clock::sim::JoinHandle<()>,
	/// Whether `b` is still this relay's listener, to take down as it exits.
	owned: std::sync::Arc<std::sync::atomic::AtomicBool>,
	_route: moq_net::origin::Route,
}

impl Relay {
	/// The relay serving `b`, which takes the host down as it exits and drops its
	/// listener.
	fn up(net: &Net) -> Self {
		Self::serve(net)
	}

	/// A relay taking over `b` from `old`, as a handoff does: new dials reach it, the
	/// sessions `old` holds stay there, and the listener is this relay's to drop.
	fn beside(net: &Net, old: &Self) -> Self {
		old.owned.store(false, std::sync::atomic::Ordering::SeqCst);
		net.down("b");
		Self::serve(net)
	}

	fn serve(net: &Net) -> Self {
		let owned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
		let cluster = memory::spawn_cluster(net.options("b", &[]));
		let route = cluster
			.origin
			.route("b", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let (trigger, observer) = shutdown::Observer::new(DRAIN);
		let _accepts = net.relay("b", &cluster, &memory::public(&[""], &[], &[]), &observer);
		let net = net.clone();
		let exits = owned.clone();
		let exited = kio::clock::sim::spawn(async move {
			observer.drained().await;
			if exits.load(std::sync::atomic::Ordering::SeqCst) {
				net.down("b");
			}
		});
		Self {
			cluster,
			trigger,
			exited,
			owned,
			_route: route,
		}
	}
}

/// A peer relay publishing `name` and dialing B.
async fn peer(net: &Net, name: &str) -> (cluster::Cluster, moq_net::origin::Route) {
	let cluster = memory::start(memory::spawn_cluster(net.options(name, &["b"])), Default::default()).await;
	let route = cluster
		.origin
		.route(name, moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	(cluster, route)
}

/// B with A and C peered to it, each over one session, past the healthy bar.
async fn mesh(net: &Net) -> (Relay, [(cluster::Cluster, moq_net::origin::Route); 2]) {
	let b = Relay::up(net);
	let (a, a_route) = peer(net, "a").await;
	let (c, c_route) = peer(net, "c").await;

	// The mesh converges: each side learns the other's broadcasts, over one session each.
	learns("A learns b", &a.origin, "b").await;
	learns("C learns b", &c.origin, "b").await;
	learns("B learns a", &b.cluster.origin, "a").await;
	learns("B learns c", &b.cluster.origin, "c").await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("b"), 2);
	kio::clock::sleep(HEALTHY).await;
	(b, [(a, a_route), (c, c_route)])
}

#[test]
fn draining_relay_keeps_its_peers_until_it_restarts() {
	memory::run_reaching(
		&["a drain closes a peer that never left"],
		draining_relay_keeps_its_peers_until_it_restarts_inner,
	);
}

async fn draining_relay_keeps_its_peers_until_it_restarts_inner() {
	let net = Net::new();
	let (b, _peers) = mesh(&net).await;

	// B drains for its whole window. Each peer redials once, which reaches B again
	// with nothing beside it, and holds that session to the end.
	b.trigger.start();
	within("B exits after its drain", DRAIN * 2, b.exited)
		.await
		.expect("relay task");
	assert_eq!(
		net.accepted("b"),
		4,
		"a peer redialed the draining relay other than once"
	);

	// Nothing answers while B is down. Then its replacement comes up.
	kio::clock::sleep(Duration::from_secs(5)).await;
	let b2 = Relay::up(&net);

	// Each peer reconnects within the capped backoff, exactly once: once the mesh
	// settles, no redial is left pending.
	learns("B' learns a", &b2.cluster.origin, "a").await;
	learns("B' learns c", &b2.cluster.origin, "c").await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("b"), 6, "a peer dialed the replacement other than once");
}

#[test]
fn a_relay_beside_the_draining_one_takes_its_peers() {
	memory::run(a_relay_beside_the_draining_one_takes_its_peers_inner);
}

/// The upgrade a handoff makes: B' takes over B's address while B drains. Each peer
/// redials once and reaches B', so B exits as soon as they leave rather than holding
/// its drain open to the deadline.
async fn a_relay_beside_the_draining_one_takes_its_peers_inner() {
	let net = Net::new();
	let (b, _peers) = mesh(&net).await;

	let b2 = Relay::beside(&net, &b);
	let started = kio::clock::now();
	b.trigger.start();
	within("B exits once its peers leave", DRAIN, b.exited)
		.await
		.expect("relay task");
	assert!(
		started.elapsed() < DRAIN / 2,
		"B held its drain open for {:?}",
		started.elapsed()
	);

	learns("B' learns a", &b2.cluster.origin, "a").await;
	learns("B' learns c", &b2.cluster.origin, "c").await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("b"), 4, "a peer dialed B' other than once");

	// B's exit left the address to B': a fresh peer still reaches it.
	let (_d, _d_route) = peer(&net, "d").await;
	learns("B' learns d", &b2.cluster.origin, "d").await;
	assert_eq!(net.accepted("b"), 5, "the fresh peer did not reach B'");
}

#[test]
fn a_partitioned_peer_rejoins_once_the_link_heals() {
	memory::run(a_partitioned_peer_rejoins_once_the_link_heals_inner);
}

/// A partition between A and B cuts their session and refuses every redial across it,
/// leaving C's alone; once it heals, A rejoins over one session. A crash then cuts every
/// session B holds, so both peers reach its replacement.
async fn a_partitioned_peer_rejoins_once_the_link_heals_inner() {
	let net = Net::new();
	let (_b, _peers) = mesh(&net).await;

	net.link_down("a", "b");
	kio::clock::sleep(RECONNECT).await;
	assert_eq!(net.accepted("b"), 2, "a dial crossed the partition");

	net.link_up("a", "b");
	kio::clock::sleep(RECONNECT).await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("b"), 3, "A rejoined other than once");

	net.crash("b");
	let b2 = Relay::up(&net);
	learns("B' learns a", &b2.cluster.origin, "a").await;
	learns("B' learns c", &b2.cluster.origin, "c").await;
	kio::clock::sim::idle().await;
	assert_eq!(net.accepted("b"), 5, "a peer reached the replacement other than once");
}
