//! Outbound local-cluster federation on kio's simulator: local relays behind a firewall
//! dial CDN relays, which never dial back, and the two sides exchange every authorized
//! claim and the media demanded of it both ways.
//!
//! A CDN relay admits a local relay's dial at `/tenant`, rooted at `tenant-a` and linked as a
//! plain peer, so the session is confined to part of the tree and carries claims alone. The
//! local relays mark their CDN links `upstream`, scope them to the same root, and peer with
//! each other at `/peer`, which admits the whole tree. Every link speaks lite-07.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::origin;
use moq_relay::cluster::{self, Peer};
use moq_relay::shutdown;
use moq_relay::sim::Net;

use crate::memory;

mod churn;

/// Long enough that only a hang reaches it; simulated time skips straight there.
const TIMEOUT: Duration = Duration::from_secs(15);

/// Well past the reader's debounce, after which a claim with no route is withdrawn.
const SETTLE: Duration = Duration::from_secs(5);

/// How often [`publish`] appends a group.
const INTERVAL: Duration = Duration::from_millis(100);

/// The tenant every CDN grant is rooted at.
const TENANT: &str = "tenant-a";

/// A lite-07 relay named `name`, dialing `connect`, admitting dials as [`admit`] grants them.
///
/// Its stats count what it serves, so a test can read its subscriptions per broadcast with
/// [`subscriptions`].
pub(super) async fn relay(net: &Net, name: &str, connect: Vec<Peer>) -> cluster::Cluster {
	relay_with_dial(net, name, connect, Default::default()).await
}

async fn relay_with_dial(
	net: &Net,
	name: &str,
	connect: Vec<Peer>,
	mut dial: moq_tokio::connect::Config,
) -> cluster::Cluster {
	dial.version = vec!["moq-lite-07".parse().unwrap()];
	let mut options = net.options(name, &[]);
	options.config.connect = connect;
	options.stats.mode = Some(moq_relay::stats::Mode::Full);
	options.stats.node = Some(name.to_string());
	let cluster = memory::start(memory::spawn_cluster(options), dial).await;
	drop(net.relay(name, &cluster, &admit(name), &shutdown::Observer::disabled()));
	cluster
}

/// What a relay grants a dial at each path: `/peer` the whole tree, `/tenant` the tenant's
/// root, `/team` only its `team` subtree, and `/scoped` the tenant's prefix from the root,
/// each as a cluster peer; and `/viewer` the tenant's root as a client.
fn admit(name: &str) -> moq_relay::auth::Auth {
	let (auth, mut admissions) = moq_relay::auth::Auth::embedded(name);
	drop(kio::clock::sim::spawn(async move {
		let mut leases = Vec::new();
		while let Some(admission) = admissions.next().await {
			let prefixes = |prefix: &str| -> moq_auth::Prefixes { [prefix.parse().unwrap()].into_iter().collect() };
			let peer = Some(moq_auth::Link::Peer);
			let (root, prefixes, link) = match admission.request.path.as_str() {
				"/peer" => ("", moq_auth::Prefixes::all(), peer),
				"/tenant" => (TENANT, moq_auth::Prefixes::all(), peer),
				"/team" => (TENANT, prefixes("team"), peer),
				"/scoped" => ("", prefixes(TENANT), peer),
				"/viewer" => (TENANT, moq_auth::Prefixes::all(), None),
				path => panic!("unexpected dial at {path}"),
			};
			let mut grant = moq_auth::Grant::new(prefixes.clone(), prefixes);
			grant.root = Some(root.to_string());
			grant.link = link;
			let (lease, consumer) = moq_auth::lease::Producer::new(grant);
			admission.grant(consumer);
			leases.push(lease);
		}
	}));
	auth
}

/// Dial `name` at `path`.
fn at(net: &Net, name: &str, path: &str) -> Peer {
	Peer::new(format!("{}{path}", net.url(name)))
}

/// A CDN uplink: marked upstream and rooted at the tenant, admitted at `/tenant`.
pub(super) fn uplink(net: &Net, cdn: &str) -> Peer {
	at(net, cdn, "tenant").with_upstream(true).with_root(TENANT)
}

/// A local peer, admitted at `/peer`.
pub(super) fn lan(net: &Net, peer: &str) -> Peer {
	at(net, peer, "peer")
}

/// A broadcast at `path` on `origin`, writing a group every 100 ms so a reader attaching at
/// any point gets one. Dropping it ends the broadcast.
pub(super) struct Publisher {
	_route: origin::Route,
	writer: kio::clock::sim::JoinHandle<()>,
}

impl Drop for Publisher {
	fn drop(&mut self) {
		self.writer.abort();
	}
}

pub(super) fn publish(origin: &origin::Producer, path: &str) -> Publisher {
	let route = origin.route(path, Default::default()).expect("publish");
	// A superseded group stays fresh for an interval, which outlasts a round trip. Under the default
	// of zero, one whose FIN is unacknowledged as the next is appended is reset as stale.
	let info = crate::timed().with_max_age(INTERVAL);
	let track = route.broadcast().create_track("video", info).expect("create track");
	let writer = kio::clock::sim::spawn(async move {
		for sequence in 0.. {
			let timestamp = moq_net::Timestamp::from_millis(sequence * INTERVAL.as_millis() as u64).unwrap();
			let Ok(group) = track.append_group(Frame::new(timestamp, b"hello".as_ref())) else {
				break;
			};
			if group.finish().is_err() {
				break;
			}
			kio::clock::sleep(INTERVAL).await;
		}
	});
	Publisher { _route: route, writer }
}

/// A reader of `path`'s `video` track through `origin`, reading from the live edge.
struct Reader {
	track: moq_net::track::Subscriber,
	path: String,
}

impl Reader {
	async fn new(origin: &origin::Producer, path: &str) -> Self {
		let broadcast = kio::clock::timeout(TIMEOUT, origin.consume().follow(path, None).unwrap().available())
			.await
			.unwrap_or_else(|_| panic!("{path} never became available"))
			.unwrap_or_else(|err| panic!("{path} unroutable: {err}"))
			.expect("the first change is a broadcast");
		let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(Duration::from_secs(1)),
			},
		)]);
		let track = kio::clock::timeout(
			TIMEOUT,
			broadcast.track("video").expect("track handle").subscribe(subscription),
		)
		.await
		.unwrap_or_else(|_| panic!("subscribing to {path} hung"))
		.expect("subscribe");
		Self {
			track,
			path: path.to_string(),
		}
	}

	/// Read the next group's first frame.
	async fn next(&mut self) {
		let path = &self.path;
		let mut group = kio::clock::timeout(TIMEOUT, self.track.recv_group())
			.await
			.unwrap_or_else(|_| panic!("no group of {path} arrived"))
			.expect("recv group")
			.unwrap_or_else(|| panic!("{path} ended"));
		kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.unwrap_or_else(|_| panic!("no frame of {path} arrived"))
			.expect("read frame")
			.expect("group closed");
	}
}

/// Read one group of `path` through `origin`.
async fn read(origin: &origin::Producer, path: &str) {
	Reader::new(origin, path).await.next().await;
}

/// The cost of the route `origin` serves `path` by, once `ready` accepts it.
async fn cost_when(
	step: &str,
	origin: &origin::Producer,
	path: &str,
	ready: impl Fn(Option<u64>) -> bool,
) -> Option<u64> {
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let mut changes = origin.consume().routes();
			let mut cost = None;
			while let Some(event) = changes.try_next() {
				if event.announce.prefix.as_str() == path && event.announce.route.available() {
					cost = Some(event.announce.route.cost().value());
				}
			}
			if ready(cost) {
				return cost;
			}
			changes.next().await.expect("origin closed");
		}
	})
	.await
	.unwrap_or_else(|_| panic!("timed out: {step}"))
}

/// Whether `origin` shows a route at `path` after the mesh settles.
async fn routes(origin: &origin::Producer, path: &str) -> bool {
	kio::clock::sleep(SETTLE).await;
	let mut changes = origin.consume().routes();
	std::iter::from_fn(|| changes.try_next()).any(|event| event.announce.prefix.as_str() == path)
}

/// The subscriptions `cluster` currently serves `path`'s tracks to, over every session.
pub(super) fn subscriptions(cluster: &cluster::Cluster, path: &str) -> u64 {
	let mut report = moq_net::stats::Report::default();
	cluster.stats.report(&mut report, kio::clock::now());
	report
		.traffic
		.iter()
		.filter(|entry| entry.path.as_str() == path)
		.map(|entry| entry.publisher.active_subscriptions())
		.sum()
}

/// A lite-07 client dialing from `from`, as many viewers as share that host.
pub(super) fn client(net: &Net, from: &str) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.version = vec!["moq-lite-07".parse().unwrap()];
	net.client(from, config.into()).with_reconnect(false)
}

/// A session of `client` with `relay` at `/viewer`, landing the routes it learns in `origin`.
pub(super) async fn viewer(
	net: &Net,
	client: &moq_tokio::Client,
	relay: &str,
	origin: origin::Producer,
) -> moq_tokio::Connection {
	let url = url::Url::parse(&format!("{}viewer", net.url(relay))).unwrap();
	kio::clock::timeout(TIMEOUT, client.clone().with_subscriber(origin).connect(url))
		.await
		.unwrap_or_else(|_| panic!("a viewer never connected to {relay}"))
		.unwrap_or_else(|err| panic!("a viewer failed to connect to {relay}: {err}"))
}

/// One outbound session carries the tenant's broadcasts both ways, with no dial into the
/// local relay, and neither side sees what lies outside the grant or the link's root.
#[test]
fn one_outbound_session_carries_both_directions() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let local = relay(&net, "local", vec![uplink(&net, "cdn")]).await;
		// The firewall: nothing reaches the local relay from outside.
		net.dial_down("cdn", "local");

		let _local = publish(&local.origin, "tenant-a/local");
		let _cdn = publish(&cdn.origin, "tenant-a/cdn");
		let _outside_cdn = publish(&cdn.origin, "other/cdn");
		let _outside_local = publish(&local.origin, "private/local");
		read(&cdn.origin, "tenant-a/local").await;
		read(&local.origin, "tenant-a/cdn").await;
		assert!(!routes(&local.origin, "other/cdn").await, "the CDN grant leaked");
		// Rooted at the tenant on both sides, so the CDN would show it at its own root's path.
		assert!(
			!routes(&cdn.origin, "tenant-a/private/local").await,
			"the link exported outside its root"
		);
		assert_eq!(net.accepted("local"), 0, "the local relay accepted a dial");
	});
}

/// Two local relays, each with an uplink to its own CDN relay, peered with each other: CDN
/// content flows into the local network and local content out, but neither CDN relay reaches
/// the other's broadcasts through the local network.
#[test]
fn two_uplinks_never_carry_cdn_transit() {
	memory::run(|| async {
		let net = Net::new();
		let cdn1 = relay(&net, "cdn1", vec![]).await;
		let cdn2 = relay(&net, "cdn2", vec![]).await;
		let local1 = relay(&net, "local1", vec![uplink(&net, "cdn1")]).await;
		let local2 = relay(&net, "local2", vec![uplink(&net, "cdn2"), lan(&net, "local1")]).await;

		let _cdn1 = publish(&cdn1.origin, "tenant-a/cdn1");
		let _local1 = publish(&local1.origin, "tenant-a/local1");
		read(&local2.origin, "tenant-a/cdn1").await;
		read(&cdn2.origin, "tenant-a/local1").await;
		assert!(
			!routes(&cdn2.origin, "tenant-a/cdn1").await,
			"one CDN relay reached the other's broadcast through the local network"
		);
	});
}

/// Two local relays, both uplinked to one CDN relay at a high cost and peered with each
/// other: a local partition reaches the peer's broadcast through the CDN, and healing it
/// restores the cheaper local route.
#[test]
fn a_partition_heals_onto_the_local_route() {
	memory::run(|| async {
		let net = Net::new();
		let _cdn = relay(&net, "cdn", vec![]).await;
		let local1 = relay(&net, "local1", vec![uplink(&net, "cdn").with_cost(10)]).await;
		let local2 = relay(
			&net,
			"local2",
			vec![uplink(&net, "cdn").with_cost(10), lan(&net, "local1")],
		)
		.await;

		let _cam = publish(&local2.origin, "tenant-a/cam");
		// The CDN can announce first. Wait for the direct hop before cutting it.
		cost_when("the local route", &local1.origin, "tenant-a/cam", |cost| {
			cost == Some(1)
		})
		.await;
		let mut reader = Reader::new(&local1.origin, "tenant-a/cam").await;
		reader.next().await;

		net.link_down("local1", "local2");
		cost_when("the route through the CDN", &local1.origin, "tenant-a/cam", |cost| {
			cost == Some(20)
		})
		.await;
		// Both routes reach one identity, so the reader moves rather than restarting. Thirty
		// groups outlast the 1 s live window, so a restart cannot hide behind buffered groups.
		for _ in 0..30 {
			reader.next().await;
		}
		Reader::new(&local1.origin, "tenant-a/cam").await.next().await;

		net.link_up("local1", "local2");
		cost_when("the local route again", &local1.origin, "tenant-a/cam", |cost| {
			cost == Some(1)
		})
		.await;
		for _ in 0..30 {
			reader.next().await;
		}
		Reader::new(&local1.origin, "tenant-a/cam").await.next().await;
	});
}

/// The one-copy-per-broadcast recipe: a backup uplink at a lower priority than the local
/// peers. Both local relays watch a CDN broadcast, which enters over the primary uplink alone
/// even though the backup is cheaper; once the primary dies, both fail over to the backup.
#[test]
fn one_copy_crosses_the_primary_uplink_and_fails_over() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let primary = relay(&net, "primary", vec![uplink(&net, "cdn").with_cost(10)]).await;
		let backup = relay(
			&net,
			"backup",
			vec![uplink(&net, "cdn").with_cost(5).with_priority(-1), lan(&net, "primary")],
		)
		.await;

		let _live = publish(&cdn.origin, "tenant-a/live");
		// Through the primary: its uplink plus the local link, though the backup's own costs 5.
		cost_when(
			"the backup relay reads through the primary",
			&backup.origin,
			"tenant-a/live",
			|cost| cost == Some(11),
		)
		.await;
		cost_when(
			"the primary reads its own uplink",
			&primary.origin,
			"tenant-a/live",
			|cost| cost == Some(10),
		)
		.await;
		let mut at_primary = Reader::new(&primary.origin, "tenant-a/live").await;
		let mut at_backup = Reader::new(&backup.origin, "tenant-a/live").await;
		at_primary.next().await;
		at_backup.next().await;

		net.link_down("primary", "cdn");
		cost_when(
			"the backup relay fails over to its own uplink",
			&backup.origin,
			"tenant-a/live",
			|cost| cost == Some(5),
		)
		.await;
		// Readers already attached move to the backup uplink rather than restarting.
		for _ in 0..30 {
			at_backup.next().await;
			at_primary.next().await;
		}
		Reader::new(&backup.origin, "tenant-a/live").await.next().await;
		Reader::new(&primary.origin, "tenant-a/live").await.next().await;
	});
}

/// A local relay whose uplink died publishes to and consumes from the CDN through its peer.
#[test]
fn a_dead_uplink_reaches_the_cdn_through_a_peer() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let _healthy = relay(&net, "healthy", vec![uplink(&net, "cdn")]).await;
		let cut = relay(&net, "cut", vec![uplink(&net, "cdn"), lan(&net, "healthy")]).await;
		net.link_down("cut", "cdn");

		let _cut = publish(&cut.origin, "tenant-a/cut");
		let _cdn = publish(&cdn.origin, "tenant-a/cdn");
		read(&cdn.origin, "tenant-a/cut").await;
		read(&cut.origin, "tenant-a/cdn").await;
	});
}

/// A relay behind the local relay, which scopes it to the tenant, exchanges claims with the
/// CDN through two scoped links in a row.
#[test]
fn nested_scoped_federation() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let _local = relay(&net, "local", vec![uplink(&net, "cdn")]).await;
		let inner = relay(&net, "inner", vec![at(&net, "local", "scoped").with_upstream(true)]).await;

		let _inner = publish(&inner.origin, "tenant-a/inner");
		let _cdn = publish(&cdn.origin, "tenant-a/cdn");
		read(&cdn.origin, "tenant-a/inner").await;
		read(&inner.origin, "tenant-a/cdn").await;
	});
}

/// The prefixes `paths` name.
fn prefixes(paths: &[&str]) -> moq_net::Prefixes {
	paths
		.iter()
		.map(|path| path.parse::<moq_net::Prefix>().unwrap())
		.collect()
}

/// Overlapping grants at the CDN, one link's whole tenant and another's `team` subtree:
/// each carries what its grant covers, a claim outside it is refused, and the local
/// relay's own `import` and `export` bound what the link carries from its side.
#[test]
fn grants_and_link_scopes_bound_what_crosses() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let whole = relay(
			&net,
			"whole",
			vec![
				uplink(&net, "cdn")
					.with_import(prefixes(&["live"]))
					.with_export(prefixes(&["cams"])),
			],
		)
		.await;
		let team = relay(
			&net,
			"team",
			vec![at(&net, "cdn", "team").with_upstream(true).with_root(TENANT)],
		)
		.await;

		let _team = publish(&team.origin, "tenant-a/team/cam");
		let _outside = publish(&team.origin, "tenant-a/other/cam");
		let _cams = publish(&whole.origin, "tenant-a/cams/a");
		let _mics = publish(&whole.origin, "tenant-a/mics/b");
		let _live = publish(&cdn.origin, "tenant-a/live/x");
		let _vod = publish(&cdn.origin, "tenant-a/vod/y");
		let _team_cdn = publish(&cdn.origin, "tenant-a/team/cdn");

		read(&cdn.origin, "tenant-a/team/cam").await;
		read(&cdn.origin, "tenant-a/cams/a").await;
		read(&whole.origin, "tenant-a/live/x").await;
		read(&team.origin, "tenant-a/team/cdn").await;
		assert!(
			!routes(&cdn.origin, "tenant-a/other/cam").await,
			"a claim outside the team grant crossed"
		);
		assert!(
			!routes(&cdn.origin, "tenant-a/mics/b").await,
			"the link exported past its export"
		);
		assert!(
			!routes(&whole.origin, "tenant-a/vod/y").await,
			"the link imported past its import"
		);
		assert!(
			!routes(&team.origin, "tenant-a/live/x").await,
			"the team grant leaked the tenant"
		);
	});
}

/// One local relay with uplinks to two peered CDN relays: its broadcast is two claims of one
/// Instance, so a reader on one CDN relay moves to the other claim without a restart when its
/// own uplink is lost, and a withdrawal ends the broadcast everywhere: no claim comes back to
/// a relay its chain names.
#[test]
fn two_uplinks_are_two_claims_of_one_instance() {
	memory::run(|| async {
		let net = Net::new();
		let cdn1 = relay(&net, "cdn1", vec![]).await;
		let cdn2 = relay(&net, "cdn2", vec![lan(&net, "cdn1")]).await;
		let local = relay(&net, "local", vec![uplink(&net, "cdn1"), uplink(&net, "cdn2")]).await;

		let cam = publish(&local.origin, "tenant-a/cam");
		let mut following = cdn1.origin.consume().follow("tenant-a/cam", None).unwrap();
		kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("cdn1 learns the broadcast")
			.expect("resolves")
			.expect("a broadcast");
		let mut reader = Reader::new(&cdn1.origin, "tenant-a/cam").await;
		reader.next().await;
		read(&cdn2.origin, "tenant-a/cam").await;

		net.link_down("local", "cdn1");
		for _ in 0..30 {
			reader.next().await;
		}
		assert!(
			kio::clock::timeout(SETTLE, following.available()).await.is_err(),
			"losing one uplink restarted the broadcast at cdn1"
		);

		drop(cam);
		for (name, origin) in [("cdn1", &cdn1.origin), ("cdn2", &cdn2.origin), ("local", &local.origin)] {
			assert!(
				!routes(origin, "tenant-a/cam").await,
				"{name} kept a withdrawn broadcast"
			);
		}
	});
}

/// A local relay restarts as a new Instance: a CDN reader of its broadcast sees it end and
/// return as another stream, while the CDN keeps the other local relay's broadcast, whose
/// reader reads on.
#[test]
fn a_restarted_local_relay_is_a_new_instance() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let steady = relay(&net, "steady", vec![uplink(&net, "cdn")]).await;
		let old = relay(&net, "local", vec![uplink(&net, "cdn")]).await;

		let _steady = publish(&steady.origin, "tenant-a/steady");
		let cam = publish(&old.origin, "tenant-a/cam");
		let mut following = cdn.origin.consume().follow("tenant-a/cam", None).unwrap();
		let first = kio::clock::timeout(TIMEOUT, following.available())
			.await
			.expect("the CDN learns the broadcast")
			.expect("resolves")
			.expect("a broadcast");
		let mut steady_reader = Reader::new(&cdn.origin, "tenant-a/steady").await;
		steady_reader.next().await;

		drop(cam);
		old.close().await;
		net.crash("local");
		drop(old);
		let new = relay(&net, "local", vec![uplink(&net, "cdn")]).await;
		let _cam = publish(&new.origin, "tenant-a/cam");

		// The old stream may end first or be taken over at once; either way the new Instance
		// arrives as another stream.
		let second = loop {
			let next = kio::clock::timeout(TIMEOUT, following.available())
				.await
				.expect("the new broadcast arrives")
				.expect("resolves");
			if let Some(broadcast) = next {
				break broadcast;
			}
		};
		assert_ne!(
			first.info().identity,
			second.info().identity,
			"the restart continued the old stream"
		);
		read(&cdn.origin, "tenant-a/cam").await;
		steady_reader.next().await;
	});
}

/// A client keeps its CDN session while it consumes over a better local connection: the CDN
/// serves the broadcast's track once, to the local relay, and never to the client as well.
/// The same holds once the client moves onto the local connection mid-read: its direct
/// subscription at the CDN is released rather than left unused beside the local relay's.
#[test]
fn a_retained_cdn_session_leaves_no_duplicate_demand() {
	memory::run(|| async {
		let net = Net::new();
		let cdn = relay(&net, "cdn", vec![]).await;
		let local = relay(&net, "local", vec![uplink(&net, "cdn")]).await;
		let _live = publish(&cdn.origin, "tenant-a/live");
		let _cam = publish(&local.origin, "tenant-a/cam");

		// The CDN session is the fallback: ranked below the local one, though a hop shorter.
		let client = moq_relay::sim::origin();
		let fallback = client.clone().with_priority(origin::Priority::new(-1));
		let dialer = self::client(&net, "client");
		let cdn_session = viewer(&net, &dialer, "cdn", fallback).await;
		let mut reader = Reader::new(&client, "live").await;
		reader.next().await;
		kio::clock::sleep(SETTLE).await;
		assert_eq!(subscriptions(&cdn, "tenant-a/live"), 1, "the CDN serves the client");
		assert_eq!(
			subscriptions(&local, "tenant-a/live"),
			0,
			"nothing reads it locally yet"
		);

		// The local connection comes up and wins; the reader moves onto it without a restart.
		let _local_session = viewer(&net, &dialer, "local", client.clone()).await;
		for _ in 0..(SETTLE.as_millis() / 100) {
			reader.next().await;
		}
		assert!(
			cdn_session.connected(),
			"the CDN session closed instead of staying the fallback"
		);
		assert_eq!(subscriptions(&local, "tenant-a/live"), 1, "the client reads locally");
		assert_eq!(
			subscriptions(&cdn, "tenant-a/live"),
			1,
			"the CDN kept the client's direct subscription beside the local relay's"
		);

		// A second reader on the client joins the local subscription, and a local broadcast
		// never reaches the CDN as demand at all. Both stay open through the checks, so
		// demand either briefly opened would still show.
		let mut second = Reader::new(&client, "live").await;
		second.next().await;
		let mut cam = Reader::new(&client, "cam").await;
		cam.next().await;
		kio::clock::sleep(SETTLE).await;
		reader.next().await;
		second.next().await;
		cam.next().await;
		assert!(
			cdn_session.connected(),
			"the CDN session closed instead of staying the fallback"
		);
		assert_eq!(
			subscriptions(&local, "tenant-a/live"),
			1,
			"a second reader added demand at the local relay"
		);
		assert_eq!(
			subscriptions(&cdn, "tenant-a/live"),
			1,
			"a second reader reached the CDN"
		);
		assert_eq!(
			subscriptions(&cdn, "tenant-a/cam"),
			0,
			"a local read went through the CDN"
		);
	});
}
