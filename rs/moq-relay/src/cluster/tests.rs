use std::{collections::HashMap, task::Poll, time::Duration};

use futures_util::FutureExt as _;
use moq_net::frame::Frame;
use url::Url;

use super::*;
use super::{
	dial::{ClientClose, DialCommands, DialMap, DialSource, DialersPhase, PeerTarget, lan_addresses},
	mesh::Mesh,
	peer::{PeerScope, is_legacy_peer, peer_url},
	remote::Redial,
	sources::{connect_api_url, lan_discovery},
	start::Work,
	token::{ClusterToken, ClusterTokens, Credential},
};
use crate::Config as RelayConfig;

#[tokio::test]
async fn scoped_sessions_drain_by_grant() {
	let (stop, external) = crate::shutdown::Observer::new(Duration::ZERO);
	let (finish, peers) = crate::shutdown::Observer::new(Duration::ZERO);
	let options = Options {
		shutdown: Some(peers.with_external(&external)),
		..Default::default()
	};
	let (cluster, _driver) = Cluster::new(options).unwrap();
	let scope = |link| {
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		grant.link = link;
		let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
		let request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
		cluster.scope(lease, &request).unwrap().shutdown
	};
	let client = scope(None);
	let peer = scope(Some(moq_auth::Link::Peer));
	stop.start();
	assert!(client.deadline().is_some());
	assert!(peer.deadline().is_none());
	finish.start();
	assert!(peer.deadline().is_some());
}

#[test]
fn programmatic_peers_require_named_stats() {
	for node in [None, Some(""), Some("west")] {
		let mut options = Options::default();
		options.stats.mode = Some(crate::stats::Mode::Full);
		options.stats.node = node.map(str::to_owned);
		let (cluster, _driver) = Cluster::new(options).unwrap();
		let cluster = cluster.with_connect(Default::default());
		let dial = cluster.connect(Peer::new("https://peer.example"));
		assert_eq!(dial.is_ok(), node == Some("west"), "{node:?}");
	}
}

#[tokio::test]
async fn shutdown_preserves_registration_errors() {
	let (stop, shutdown) = crate::shutdown::Observer::new(Duration::ZERO);
	let mut options = Options {
		shutdown: Some(shutdown),
		..Default::default()
	};
	let (bare, _driver) = Cluster::new(Options {
		shutdown: options.shutdown.clone(),
		..Default::default()
	})
	.unwrap();
	let cluster = bare.clone().with_connect(Default::default());
	options.stats.mode = Some(crate::stats::Mode::Full);
	let (stats, _stats_driver) = Cluster::new(options).unwrap();
	let stats = stats.with_connect(Default::default());
	let mut client = moq_tokio::client::Config::default();
	client.connect.bind = Some("127.0.0.1:4443".parse().unwrap());
	let mut handoff = bare.clone().with_connect(client);
	handoff.shared_mut().handoff = true;

	let peer = Peer::new("https://peer.example");
	let check = || {
		for (cluster, peer, message) in [
			(
				&cluster,
				Peer::new("https://["),
				"invalid cluster peer URL: invalid IPv6 address",
			),
			(&bare, peer.clone(), "dial template"),
			(&stats, peer.clone(), "--stats-node"),
			(&handoff, peer.clone(), "handoff.socket"),
		] {
			let err = cluster.connect(peer).unwrap_err();
			assert!(matches!(err, ConnectError::Failed(_)), "{err}");
			assert!(err.to_string().contains(message), "{err}");
		}
	};
	stop.start();
	check();
	cluster.close().await;
	stats.close().await;
	check();
}

#[tokio::test]
async fn shutdown_precedes_dialability_on_a_closed_listener() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tls.generate = vec!["localhost".into()];
	let server = listen.init(Default::default()).unwrap().listen().await.unwrap();
	let (stop, shutdown) = crate::shutdown::Observer::new(Duration::ZERO);
	let (cluster, _driver) = Cluster::new(Options {
		shutdown: Some(shutdown),
		..Default::default()
	})
	.unwrap();
	let cluster = cluster
		.with_connect(Default::default())
		.with_dialer(server.dialer().unwrap());
	let register = || cluster.connect(Peer::new("moqt://peer.example"));
	drop(register().unwrap());
	drop(server);
	assert!(matches!(register(), Err(ConnectError::Failed(_))));
	stop.start();
	assert!(matches!(register(), Err(ConnectError::Draining)));
	let propagate = || -> anyhow::Result<()> {
		let _dial = register()?;
		Ok(())
	};
	assert_eq!(propagate().unwrap_err().to_string(), "cluster draining");
	cluster.close().await;
	assert!(matches!(register(), Err(ConnectError::Closed)));
	assert_eq!(propagate().unwrap_err().to_string(), "cluster closed");
}

#[test]
fn register_peer_without_runtime() {
	let (cluster, _driver) = Cluster::new(Options::default()).unwrap();
	let traces = tempfile::tempdir().unwrap();
	let mut client = moq_tokio::client::Config::default();
	client.quic.qlog = Some(traces.path().to_owned());
	let cluster = cluster.with_connect(client);
	let dial = cluster.connect(Peer::new("https://peer.example?jwt=secret")).unwrap();
	assert!(traces.path().read_dir().unwrap().next().is_none());
	assert_eq!(format!("{dial:?}"), r#"Dial(PeerKey("https://peer.example/"))"#);
}

/// Exercise policy takeover without polling a network attempt.
#[tokio::test]
async fn peer_handles_restore_policy_and_respect_other_sources() {
	moq_tokio::crypto::install_default();
	let config = Config {
		node: Some("https://self.example".into()),
		connect: vec![Peer::new("https://static.example").with_cost(2)],
		..Default::default()
	};
	let cluster = Cluster::spawn(Options::new(config)).unwrap();
	let peer = Peer::new("https://peer.example").with_cost(3);
	assert!(matches!(cluster.connect(peer.clone()), Err(ConnectError::Failed(_))));
	let cluster = cluster.with_connect(Default::default());
	let _own = cluster.connect(Peer::new("https://SELF.example:443/")).unwrap();
	let static_peer = cluster
		.connect(Peer::new("https://static.example").with_cost(1))
		.unwrap();
	let old = cluster.connect(peer.clone()).unwrap();
	let latest = cluster.connect(peer.clone().with_cost(4)).unwrap();
	let started = cluster.clone().start().await.unwrap();
	let mut mesh = started.cluster.mesh(started.work.unwrap()).unwrap();
	let waiter = kio::Waiter::noop();
	let key = PeerKey::canonicalize(peer.url());
	let active_cost = |mesh: &Mesh, key: &PeerKey| {
		let entry = &mesh.dialed.entries[key];
		entry.sources.get(entry.active).unwrap().cost
	};
	assert!(mesh.poll_handles(&waiter).is_pending());
	assert_eq!(mesh.dialed.tasks.len(), 2);
	assert_eq!(active_cost(&mesh, &key), Some(4));
	let seeded = PeerKey::canonicalize("https://static.example");
	assert_eq!(active_cost(&mesh, &seeded), Some(2));
	drop(static_peer);
	drop(latest);
	assert!(mesh.poll_handles(&waiter).is_pending());
	assert_eq!(active_cost(&mesh, &key), Some(3));
	assert_eq!(active_cost(&mesh, &seeded), Some(2));
	mesh.apply(DialCommand::Found(Box::new(
		DialTarget::from_peer(&peer.clone().with_cost(5)).unwrap(),
	)));
	assert_eq!(active_cost(&mesh, &key), Some(3));
	drop(old);
	assert!(mesh.poll_handles(&waiter).is_pending());
	assert_eq!(active_cost(&mesh, &key), Some(5));
	mesh.apply(DialCommand::Lost(key));
	assert_eq!(mesh.dialed.tasks.len(), 1);
	cluster.close().await;
	assert!(matches!(cluster.connect(peer), Err(ConnectError::Closed)));
	assert!(matches!(
		cluster.connect(Peer::new("https://self.example")),
		Err(ConnectError::Closed)
	));
	assert!(mesh.poll_handles(&waiter).is_ready());
}

/// An ordinary CLI client or handoff predecessor can already own the fixed port.
#[tokio::test]
async fn idle_mesh_leaves_a_fixed_bind_to_its_owner() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let owner = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let mut connect = moq_tokio::connect::Config::default();
	connect.bind = Some(owner.local_addr().unwrap());
	let mut cluster = Cluster::spawn(Options::new(Config::default()))
		.unwrap()
		.with_connect(connect.into());
	let started = cluster.clone().start().await.unwrap();
	let peer = Peer::new("https://peer.example");
	let err = cluster.connect(peer.clone()).unwrap_err();
	assert!(matches!(err, ConnectError::Failed(_)));
	assert!(
		err.to_string().contains(&owner.local_addr().unwrap().to_string()),
		"{err}"
	);
	drop(owner);
	cluster.shared_mut().handoff = true;
	assert!(matches!(cluster.connect(peer.clone()), Err(ConnectError::Failed(_))));
	cluster.shared_mut().handoff = false;
	assert!(matches!(
		cluster.connect(Peer::new("ftp://peer.example")),
		Err(ConnectError::Failed(_))
	));
	let _first = cluster.connect(peer.clone()).unwrap();
	let _second = cluster.connect(peer).unwrap();
	drop(started);
	cluster.close().await;
}

#[tokio::test]
async fn session_limits_follow_the_admitted_grant() {
	let mut options = Options::default();
	options.client.announces = 2;
	options.peer.announces = 20;
	let cluster = Cluster::spawn(options).unwrap();
	for (link, expected) in [
		(None, 2),
		(Some(moq_auth::Link::Peer), 20),
		(Some(moq_auth::Link::Upstream), 20),
	] {
		let mut grant = moq_auth::Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
		grant.link = link;
		let (_producer, consumer) = moq_auth::lease::Producer::new(grant);
		// A cluster-looking path alone never selects the peer policy.
		let lease = auth::Lease::new("/.cluster/untrusted", consumer).unwrap();
		let limits = cluster.limits(&lease);
		assert_eq!(limits.announces, expected);
	}
}

/// A verified certificate is a fact for the auth server: only a `peer` grant
/// discovers hidden routes without asking, on both scoping paths.
#[tokio::test]
async fn only_a_peer_grant_discovers_hidden_routes() {
	let cluster = new_cluster(Config::default()).expect("cluster");
	let _hidden = cluster
		.origin
		.route(".stats/node", moq_net::origin::RouteOptions::default());
	let _visible = cluster.origin.route("room", moq_net::origin::RouteOptions::default());
	let mut request = moq_auth::Request::new("test", moq_auth::Transport::Quic, "/");
	request.tls = Some({
		let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
		peer.chain = vec!["ab".repeat(32)];
		peer.issuer = "CN=cluster".into();
		peer
	});
	for peer in [false, true] {
		for session in [false, true] {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = peer.then_some(moq_auth::Link::Peer);
			let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
			let admitted = match session {
				true => cluster.scope_session(lease, &request),
				false => cluster.scope_fixed(lease, &request),
			}
			.expect("admitted");
			let mut announced = admitted.subscriber.expect("subscribe grant").routes();
			let mut seen = Vec::new();
			while let Some(route) = try_next_announced(&mut announced) {
				seen.push(route.prefix.to_string());
			}
			let expected: &[&str] = if peer { &[".stats/node", "room"] } else { &["room"] };
			assert_eq!(seen, expected, "peer={peer}, session={session}");
		}
	}
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// The next route and whether it is active.
async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
	match announced.next().await? {
		moq_net::origin::RouteEvent {
			kind:
				moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update | moq_net::origin::RouteKind::Restart,
			announce: route,
			..
		} => Some((route, true)),
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
			announce: route,
			..
		} => Some((route, false)),
		other => panic!("unexpected route event {other:?}"),
	}
}

/// The next announcement without blocking.
fn try_next_announced(announced: &mut moq_net::origin::Routes) -> Option<moq_net::announce::Announce> {
	match announced.try_next()? {
		moq_net::origin::RouteEvent {
			kind: moq_net::origin::RouteKind::Start,
			announce: route,
			..
		} => Some(route),
		other => panic!("expected an announcement: got {other:?}"),
	}
}

fn new_cluster(config: Config) -> anyhow::Result<Cluster> {
	Cluster::spawn(Options::new(config))
}

/// A grant's mount reaches the target for subscribe and refuses publish, both
/// named from the session's root.
#[tokio::test]
async fn session_handles_apply_grant_mounts() {
	let cluster = new_cluster(Config::default()).expect("cluster");
	let everything = || moq_net::Prefixes::all();
	let mut grant = moq_auth::Grant::new(everything(), everything());
	grant.mounts.insert(".svc".into(), ".svc/pid".into());
	let token = auth::Granted::new("/pid", &grant).unwrap();

	let _worker = cluster
		.origin
		.route(".svc/pid/foo", moq_net::origin::RouteOptions::default())
		.expect("publish at the fleet path");
	let subscriber = cluster.subscriber(&token).expect("subscribe grant").consume();
	let broadcast = subscriber
		.request(".svc/foo", None)
		.await
		.expect("resolves through the mount");
	assert_eq!(broadcast.info().path.as_str(), ".svc/foo");

	let publisher = cluster.publisher(&token).expect("publish grant");
	assert!(
		publisher
			.route(".svc/foo", moq_net::origin::RouteOptions::hidden())
			.is_err()
	);
	let _cam = publisher
		.route("cam", moq_net::origin::RouteOptions::hidden())
		.expect("publish outside the mount");

	// Mounts the origin refuses admit nothing rather than half a grant: one beneath another, a
	// chain, and a wildcard. Mounts apply in key order, so the chain's target sorts last.
	let invalid: [&[(&str, &str)]; 3] = [
		&[(".svc", ".svc/pid"), (".svc/x", ".other")],
		&[(".a", "pid/.z"), (".z", "secret")],
		&[("*", ".svc/pid")],
	];
	for mounts in invalid {
		grant.mounts = mounts
			.iter()
			.map(|(at, target)| ((*at).into(), (*target).into()))
			.collect();
		let token = auth::Granted::new("/pid", &grant).unwrap();
		assert!(cluster.subscriber(&token).is_none(), "{mounts:?}");
		assert!(cluster.publisher(&token).is_none(), "{mounts:?}");
	}
}

/// A grant's hidden exclusion, named from the session's root, keeps the publisher off
/// the hidden paths beneath it, while its plain paths, and hidden ones elsewhere, publish.
#[tokio::test]
async fn session_handles_apply_grant_hidden_exclusions() {
	let cluster = new_cluster(Config::default()).expect("cluster");
	let everything = || moq_net::Prefixes::all();
	let mut grant = moq_auth::Grant::new(everything(), everything());
	grant.publish.exclude_hidden = "robot/d".parse::<moq_net::Prefix>().unwrap().into();
	let token = auth::Granted::new("/pid", &grant).unwrap();
	let publisher = cluster.publisher(&token).expect("publish grant");
	let options = moq_net::origin::RouteOptions::hidden;
	assert!(publisher.route("robot/d/cam/.server", options()).is_err());
	let _cam = publisher.route("robot/d/cam", options()).expect("a plain path beneath");
	let _role = publisher
		.route("robot/.server/d", options())
		.expect("a hidden path elsewhere");
}

fn with_stats() -> Options {
	Options::default().with_stats(crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		..Default::default()
	})
}

#[test]
fn cluster_tier_is_reserved_before_the_first_dial() {
	let options = |max_tiers| {
		let mut options = with_stats();
		options.config.tier = Some("peer".into());
		options.stats_registry.max_tiers = max_tiers;
		options
	};
	assert!(Cluster::new(options(0)).is_err());
	let (cluster, _driver) = Cluster::new(options(1)).unwrap();
	assert!(cluster.stats.try_tier(Tier::new(Path::from_static("client"))).is_none());
	assert!(cluster.stats.try_tier(cluster.cluster_tier()).is_some());
}

#[test]
fn invalid_stats_config_errors() {
	let options = Options::default().with_stats(crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		interval: Some(Duration::ZERO.into()),
		..Default::default()
	});
	let err = Cluster::new(options).err().expect("a zero interval is refused");
	assert!(format!("{err}").contains("stats.interval"), "got: {err}");
}

#[kio::test]
async fn stats_end_with_the_driver() {
	let (cluster, driver) = Cluster::new(with_stats()).unwrap();
	let _whole = cluster.stats.level(Path::empty());
	let consumer = cluster.origin.consume();
	let path = Path::from_static(".stats/node");
	let announced = async {
		consumer
			.follow(&path, None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap()
	};
	let futures_util::future::Either::Right((broadcast, driver)) =
		futures_util::future::select(Box::pin(driver.run()), Box::pin(announced)).await
	else {
		panic!("the driver stopped before publishing stats");
	};
	assert!(!broadcast.is_closed());
	drop(driver);
	assert!(broadcast.is_closed(), "dropping the driver stopped the publisher");
	drop(cluster);
}

/// A relay serving beside its predecessor drains its registry from the start, so a row that
/// ended is pruned, and announces the node's stats only once released.
#[kio::test]
async fn held_stats_drain_before_they_are_announced() {
	let (release, hold) = tokio::sync::oneshot::channel();
	let mut options = with_stats();
	options.stats_hold = Some(hold);
	let (cluster, driver) = Cluster::new(options).unwrap();
	let _whole = cluster.stats.level(Path::empty());
	let check = async {
		let ingress = cluster.origin.clone().with_stats(
			cluster
				.stats
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::empty())),
		);
		drop(ingress.route("room", moq_net::origin::RouteOptions::default()).unwrap());
		kio::clock::sleep(Duration::from_secs(3)).await;
		let mut report = moq_net::stats::Report::default();
		cluster.stats.report(&mut report, kio::clock::now());
		assert!(report.traffic.is_empty(), "nothing drained the registry while held");

		let path = Path::from_static(".stats/node");
		let consumer = cluster.origin.consume();
		let mut node = consumer.follow(&path, None).unwrap();
		assert!(
			futures_util::FutureExt::now_or_never(node.available()).is_none(),
			"announced while held"
		);
		release.send(()).unwrap();
		node.available().await.unwrap().unwrap();
	};
	let futures_util::future::Either::Right(_) =
		futures_util::future::select(Box::pin(driver.run()), Box::pin(check)).await
	else {
		panic!("the driver stopped before publishing stats");
	};
}

/// A client's grant of everything can neither route nor claim anything beneath the stats prefix,
/// however deep and wherever the session is rooted. A link carries other nodes' stats and
/// whatever is beside them, but never this node's.
#[test]
fn nobody_publishes_over_this_nodes_stats() {
	let mut options = with_stats();
	options.stats.node = Some("me/1".into());
	let (cluster, _driver) = Cluster::new(options).unwrap();
	let options = || moq_net::origin::RouteOptions::default();
	for link in [None, Some(moq_auth::Link::Peer), Some(moq_auth::Link::Upstream)] {
		for root in ["", "a", "a/b", "a/.stats", "a/.stats/node", ".stats/node/me"] {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			(grant.root, grant.link) = (Some(root.into()), link);
			let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
			let publisher = cluster.publisher(lease.granted()).expect("publish grant");
			let root = Path::new(root).unwrap();
			for (path, linked, client) in [
				("a/b/live", true, true),
				("a/b/.statsish/node/me/1", true, true),
				(".stats/node/me/1", false, false),
				("a/.stats/node/me/1", false, false),
				("a/b/.stats/node/me/1", false, false),
				("a/b/c/.stats/node/me/1", false, false),
				(".stats/node/me", true, false),
				(".stats/node/other", true, false),
				("a/b/.stats/node/other", true, false),
				("a/.stats/node/me/12", true, false),
				("a/b/.stats/fn/run", true, false),
				("a/b/.stats", true, false),
			] {
				let Some(path) = Path::new(path).unwrap().strip_prefix(&root) else {
					continue;
				};
				let expected = if link.is_some() { linked } else { client };
				assert_eq!(
					publisher.route(&path, options()).is_ok(),
					expected,
					"route {path} beneath {root:?}, link={link:?}"
				);
				assert_eq!(
					publisher.claim(&path, options()).is_ok(),
					expected,
					"claim {path} beneath {root:?}, link={link:?}"
				);
			}
		}
	}
}

/// What a client may read, it may read the stats of, wherever its grant names it from: only what
/// is counted there, and nothing beside or above it. Reading them generates no traffic row.
#[tokio::test(start_paused = true)]
async fn a_grant_reads_the_stats_of_what_it_reads() {
	// The root, a mount in it, what the grant may read, and where that finds the stats of `a/room`.
	for (root, mount, reads, at) in [
		("a/room", None, "", ".stats/node/me"),
		("a", None, "room", "room/.stats/node/me"),
		("", None, "a/room", "a/room/.stats/node/me"),
		("", None, "a/room/.stats", "a/room/.stats/node/me"),
		("pid", Some(("svc", "a/room")), "svc", "svc/.stats/node/me"),
		("pid", Some(("svc", "a")), "svc/room", "svc/room/.stats/node/me"),
	] {
		let mut options = with_stats();
		options.stats.node = Some("me".into());
		let read = options.stats_registry.track_excluded_egress(
			format!("{}/{}", root, at).trim_start_matches('/').parse().unwrap(),
			Tier::default(),
		);
		let cluster = Cluster::spawn(options).expect("cluster");
		let source = cluster
			.stats
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static("source")));
		let ingress = cluster.origin.clone().with_stats(source);
		let _live = ["a/room/cam", "a/other", "b"].map(|path| ingress.route(path, Default::default()).unwrap());

		let mut grant = moq_auth::Grant::new(moq_net::Prefixes::new(), reads.parse::<moq_net::Prefix>().unwrap());
		grant.root = Some(root.into());
		grant
			.mounts
			.extend(mount.map(|(at, target)| (at.into(), target.into())));
		let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
		let request = moq_auth::Request::new("test", moq_auth::Transport::Quic, "/");
		let admitted = cluster.scope_session(lease, &request).unwrap();
		let consumer = cluster.subscriber(admitted.lease.granted()).unwrap().consume();
		let consumer = consumer.with_stats(admitted.stats.clone());
		let case = format!("{root:?} {mount:?} {reads:?}");
		let mut follow = consumer.follow(at, None).unwrap();
		let live = kio::clock::timeout(Duration::from_secs(5), follow.available());
		let live = live.await.unwrap_or_else(|_| panic!("{case}: no stats"));
		let mut bucket = moq_stats::Consumer::new(live.unwrap().unwrap())
			.bucket(Path::empty())
			.unwrap();
		let paths = loop {
			let frame = bucket.next().await.unwrap().unwrap();
			if let Some(tier) = frame.tiers.get("") {
				break tier.paths.keys().map(ToString::to_string).collect::<Vec<_>>();
			}
		};
		assert_eq!(paths, ["cam"], "{case}");
		assert!(read.bytes() > 0, "{case}");
		for path in [".stats/node/me", "a/.stats/node/me", "b/.stats/node/me"] {
			if path != at {
				assert!(consumer.request(path, None).await.is_err(), "{case} reads {path}");
			}
		}
		let mut report = moq_net::stats::Report::default();
		cluster.stats.report(&mut report, moq_net::clock::Instant::now());
		assert!(
			report.traffic.iter().all(|row| !row.path.as_str().contains(".stats")),
			"{case}: {:?}",
			report.traffic
		);
		// Nothing else is published, not even for the whole node.
		let mut routes = cluster.origin.consume().with_hidden(true).routes();
		let views = std::iter::from_fn(|| routes.try_next())
			.map(|route| route.announce.prefix.to_string())
			.filter(|path| path.contains(".stats"))
			.collect::<Vec<_>>();
		let mut expected = vec!["a/room/.stats/node/me".to_string()];
		if !root.is_empty() && root != "a/room" {
			expected.push(format!("{root}/.stats/node/me"));
		}
		expected.sort();
		assert_eq!(views, expected, "{case}");
		drop((bucket, follow, consumer, admitted));
		kio::clock::sleep(Duration::from_secs(400)).await;
		let mut routes = cluster.origin.consume().with_hidden(true).routes();
		assert!(
			std::iter::from_fn(|| routes.try_next()).all(|route| !route.announce.prefix.as_str().contains(".stats")),
			"{case}: a view outlived its session"
		);
	}
}

/// Stats end with the last accepted session of the final drain: an external drain
/// ahead of it ends nothing, nor does the final one while either still has a session.
#[tokio::test(start_paused = true)]
async fn stats_end_once_the_final_drain_has_no_accepted_session() {
	use futures_util::FutureExt;

	let (trigger, external) = crate::shutdown::Observer::new(Duration::from_secs(600));
	let (final_trigger, peers) = crate::shutdown::Observer::new(Duration::from_secs(600));
	let peers = peers.with_external(&external);
	let options = Options {
		stats: crate::stats::Config {
			mode: Some(crate::stats::Mode::Full),
			node: Some("test".to_string()),
			..Default::default()
		},
		shutdown: Some(peers.clone()),
		..Default::default()
	};
	let cluster = Cluster::spawn(options).expect("cluster");
	let _whole = cluster.stats.level(Path::empty());
	let mut follow = cluster.origin.consume().follow(".stats/node/test", None).unwrap();
	let stats = moq_stats::Consumer::new(follow.available().await.unwrap().expect("announced"));
	let mut totals = stats.totals().unwrap();
	let mut ended = async || {
		// Several intervals, so stats still running have ticked.
		kio::clock::sleep(Duration::from_secs(5)).await;
		std::iter::from_fn(|| totals.next().now_or_never()).any(|frame| frame.unwrap().is_none())
	};

	let _link = peers.serve_link();
	trigger.start();
	assert!(!ended().await, "the external drain alone ended the stats");
	let client = external.serve();
	let peer = peers.serve();
	final_trigger.start();
	assert!(!ended().await);
	drop(peer);
	assert!(!ended().await, "a client was still accepted");
	drop(client);
	assert!(ended().await, "the stats outlived the accepted sessions");
}

/// Each wait is drawn across the whole range below a ceiling that doubles to the
/// cap, so peers that failed together spread out instead of redialing in step.
#[test]
fn redial_waits_spread_below_a_doubling_capped_ceiling() {
	use rand::SeedableRng;
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x7265_6469_616c);
	let ceilings = [1, 2, 4, 8, 16, 30, 30].map(std::time::Duration::from_secs);
	let mut redials: Vec<Redial> = (0..1000).map(|_| Redial::default()).collect();
	for ceiling in ceilings {
		let waits: Vec<_> = redials.iter_mut().map(|redial| redial.next(false, &mut rng)).collect();
		assert!(waits.iter().all(|wait| *wait <= ceiling), "a wait passed {ceiling:?}");
		// Uniform over the range: every tenth of it is hit, so none is a lockstep.
		for tenth in 0..10 {
			let (low, high) = (ceiling * tenth / 10, ceiling * (tenth + 1) / 10);
			assert!(
				waits.iter().any(|wait| (low..high).contains(wait)),
				"no wait in {low:?}..{high:?} below {ceiling:?}"
			);
		}
	}

	// A peer that was reachable starts over, so a flap after a long outage does not wait it out.
	for redial in &mut redials {
		assert_eq!(redial.ceiling, Redial::CAP);
		assert!(redial.next(true, &mut rng) <= Redial::FIRST);
		assert_eq!(redial.ceiling, Redial::FIRST * 2);
	}
}

/// `[cluster]` settings reach the origin and tier every session shares, within their bounds.
#[tokio::test]
async fn cluster_settings_reach_the_shared_origin() {
	let origin = |config| new_cluster(config).unwrap().origin.config().clone();
	let default = origin(Config::default());
	assert!(!default.standby);
	assert_eq!(default.max_hops.get(), 32);
	let set = Config {
		standby: Some(true),
		max_hops: Some(6),
		..Default::default()
	};
	assert!(origin(set.clone()).standby);
	assert_eq!(origin(set).max_hops.get(), 6);

	let tier = |tier: Option<&str>| {
		new_cluster(Config {
			tier: tier.map(str::to_owned),
			..Default::default()
		})
	};
	assert_eq!(tier(None).unwrap().cluster_tier(), Tier::default());
	let sjc = Tier::new(moq_net::Path::from_static("region/sjc"));
	assert_eq!(tier(Some("region/sjc")).unwrap().cluster_tier(), sjc);

	let quoted = tier(Some("region\""))
		.err()
		.expect("a tier a metrics label would escape");
	assert!(format!("{quoted:#}").contains("--cluster-tier"), "{quoted:#}");
	for cap in [0, 33, usize::MAX] {
		let config = Config {
			max_hops: Some(cap),
			..Default::default()
		};
		let err = new_cluster(config).err().unwrap();
		assert!(err.to_string().contains("--cluster-max-hops"), "{err}");
	}
}

/// What a source says of a peer: its cost, its token, and whether it narrows the peer's rights.
type Said = (u64, Option<u8>, bool);

/// The peers a [`DialOp`] picks from, each under two spellings. The last is this relay itself.
const PEERS: [[&str; 2]; 3] = [
	["https://a.example/", "https://user:pw@A.example:443//"],
	["https://b.example:4443/", "https://b.example:4443/#frag"],
	["https://self.example/", "https://SELF.example:443/"],
];

/// Every source, in the order a peer falls back through them.
const SOURCES: [DialSource; 4] = [
	DialSource::Static,
	DialSource::Api,
	DialSource::Handle,
	DialSource::Mdns,
];

#[derive(Clone, Debug)]
enum DialOp {
	Upsert(usize, usize, usize, Said),
	Release(usize, usize),
	Reconcile(usize, std::collections::BTreeMap<usize, Said>),
	/// The peer's dial task ends by itself, as one no transport carries does.
	GiveUp(usize),
}

fn dial_ops() -> impl proptest::strategy::Strategy<Value = Vec<DialOp>> {
	use proptest::prelude::*;
	let said = || (1..3u64, proptest::option::of(0..2u8), any::<bool>());
	let (peer, source) = (|| 0..PEERS.len(), || 0..SOURCES.len());
	let op = prop_oneof![
		4 => (source(), peer(), 0..2usize, said()).prop_map(|(source, peer, at, said)| DialOp::Upsert(source, peer, at, said)),
		3 => (source(), peer()).prop_map(|(source, peer)| DialOp::Release(source, peer)),
		2 => (source(), proptest::collection::btree_map(peer(), said(), 0..3))
			.prop_map(|(source, desired)| DialOp::Reconcile(source, desired)),
		1 => peer().prop_map(DialOp::GiveUp),
	];
	proptest::collection::vec(op, 1..40)
}

fn said_target(peer: usize, spelling: usize, (cost, token, narrow): Said) -> DialTarget {
	let mut peer = Peer::new(PEERS[peer][spelling]).with_cost(cost);
	if let Some(token) = token {
		peer = peer.with_token(token.to_string());
	}
	if narrow {
		peer = peer.with_import(moq_net::Prefixes::new());
	}
	DialTarget::from_peer(&peer).unwrap()
}

/// What one peer's dial should be.
#[derive(Clone)]
struct Expected {
	said: [Option<Said>; 4],
	active: usize,
	/// Whether its dial still runs, and whether the last operation started it.
	running: bool,
	fresh: bool,
}

impl Expected {
	fn follow(&mut self, from: Said, to: Said) {
		let (rights, token_only) = (from.2 == to.2, from.0 == to.0 && from.2 == to.2);
		if from != to && !(rights && (self.running || token_only)) {
			(self.running, self.fresh) = (true, true);
		}
	}
}

#[derive(Default)]
struct DialModel([Option<Expected>; PEERS.len()]);

impl DialModel {
	fn upsert(&mut self, source: usize, peer: usize, to: Said) {
		if peer == PEERS.len() - 1 {
			return;
		}
		let Some(entry) = &mut self.0[peer] else {
			let mut said = [None; 4];
			said[source] = Some(to);
			self.0[peer] = Some(Expected {
				said,
				active: source,
				running: true,
				fresh: true,
			});
			return;
		};
		let from = entry.said[source].replace(to);
		if entry.active == source {
			entry.follow(from.unwrap(), to);
		}
	}

	fn release(&mut self, source: usize, peer: usize) {
		let Some(entry) = &mut self.0[peer] else { return };
		let Some(from) = entry.said[source].take() else { return };
		if entry.active != source {
			return;
		}
		match entry.said.iter().position(Option::is_some) {
			Some(next) => {
				entry.active = next;
				entry.follow(from, entry.said[next].unwrap());
			}
			None => self.0[peer] = None,
		}
	}
}

/// The dials running, by id, with what each follows.
type Dials = std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<usize, PeerTarget>>>;

/// A dial task, which stops following its target once dropped.
struct Dialing(usize, Dials);

impl Drop for Dialing {
	fn drop(&mut self) {
		self.1.borrow_mut().remove(&self.0);
	}
}

proptest::proptest! {
	#![proptest_config(proptest::prelude::ProptestConfig { failure_persistence: None, ..Default::default() })]

	/// One dial per peer, whatever sources want it and however each spells it, and none to this
	/// relay. The source that opened the dial decides it until it lets go, then the first left in
	/// [`SOURCES`]. A running dial follows any change but one to the peer's rights, which replaces
	/// it; one that gave up is dialed again for more than a new token. The last release cancels it,
	/// and so does dropping the map.
	#[test]
	fn dials_follow_their_sources(ops in dial_ops()) {
		let dials = Dials::default();
		let started = std::cell::Cell::new(0);
		let mut dial = |target| {
			let id = started.replace(started.get() + 1);
			dials.borrow_mut().insert(id, target);
			Dialing(id, dials.clone())
		};
		let mut map = DialMap::new(Some(key(PEERS[PEERS.len() - 1][0])));
		let mut model = DialModel::default();
		let running = || -> HashMap<PeerKey, usize> {
			let dials = dials.borrow();
			let running: HashMap<_, _> = dials.iter().map(|(id, target)| (target.borrow().key.clone(), *id)).collect();
			assert_eq!(running.len(), dials.len(), "two dials to one peer");
			running
		};
		for op in ops {
			let before = running();
			model.0.iter_mut().flatten().for_each(|entry| entry.fresh = false);
			match &op {
				&DialOp::Upsert(source, peer, spelling, said) => {
					map.upsert(said_target(peer, spelling, said), SOURCES[source], &mut dial);
					model.upsert(source, peer, said);
				}
				&DialOp::Release(source, peer) => {
					map.release(&key(PEERS[peer][1]), SOURCES[source], &mut dial);
					model.release(source, peer);
				}
				DialOp::Reconcile(source, desired) => {
					let targets = desired.iter().map(|(&peer, &said)| said_target(peer, 0, said));
					let targets = targets.map(|target| (target.key.clone(), target)).collect();
					map.reconcile(SOURCES[*source], &targets, &mut dial);
					for (&peer, &said) in desired {
						model.upsert(*source, peer, said);
					}
					for peer in (0..PEERS.len()).filter(|peer| !desired.contains_key(peer)) {
						model.release(*source, peer);
					}
				}
				&DialOp::GiveUp(peer) => {
					if let Some(entry) = map.entries.get(&key(PEERS[peer][0])) {
						drop(map.tasks.remove(entry.task));
						model.0[peer].as_mut().unwrap().running = false;
					}
				}
			}
			let after = running();
			for (peer, expected) in model.0.iter().enumerate() {
				let key = key(PEERS[peer][0]);
				assert_eq!(map.contains(&key), expected.is_some(), "{op:?}: {key}");
				let Some(expected) = expected else {
					assert!(!after.contains_key(&key), "{op:?}: {key} is still dialed");
					continue;
				};
				let entry = &map.entries[&key];
				let target = said_target(peer, 0, expected.said[expected.active].unwrap());
				assert_eq!((entry.active, &*entry.target.borrow()), (SOURCES[expected.active], &target), "{op:?}");
				assert_eq!(after.contains_key(&key), expected.running, "{op:?}: {key}");
				if let Some(id) = after.get(&key) {
					assert_eq!(*dials.borrow()[id].borrow(), target, "{op:?}: the dial follows its target");
					assert_eq!(before.get(&key) != Some(id), expected.fresh, "{op:?}: {key} was redialed");
				}
			}
		}
		drop(map);
		assert!(dials.borrow().is_empty(), "dropping the map cancels its dials");
	}
}

fn key(peer: &str) -> PeerKey {
	PeerKey::canonicalize(peer)
}

/// A token source that holds no token and never changes.
fn no_token() -> ClusterTokens {
	tokio::sync::watch::Sender::new(None).subscribe()
}

/// `target`, which never changes.
fn fixed(target: &DialTarget) -> PeerTarget {
	tokio::sync::watch::Sender::new(target.clone()).subscribe()
}

/// `upstream` is object-only policy, so it round-trips and is a different configuration.
#[test]
fn a_peer_object_carries_upstream() {
	let spelled = r#"{"url":"https://core.example/","upstream":true}"#;
	let object: Peer = serde_json::from_str(spelled).unwrap();
	assert_eq!(object, Peer::new("https://core.example/").with_upstream(true));
	assert_eq!(serde_json::to_string(&object).unwrap(), spelled);
	let (upstream, plain) = (
		DialTarget::from_peer(&object).unwrap(),
		DialTarget::from_peer(&Peer::new("https://core.example/")).unwrap(),
	);
	assert!(upstream.upstream);
	assert_eq!(upstream.key, plain.key);
	assert_ne!(upstream, plain);
}

/// A list of peers as `api.url` serves it.
fn peer_list(json: &str) -> anyhow::Result<HashMap<PeerKey, DialTarget>> {
	parse_peer_list(serde_json::from_str(json)?)
}

/// Every spelling of a peer is one dial: a bare host, URL parameters or an object's fields, and
/// whatever a request never sends. The dial URL keeps other parameters, never the credential.
#[test]
fn peer_spellings_share_one_dial() {
	for (spellings, url, cost, token) in [
		(
			&[
				r#""peer.example""#,
				r#""https://peer.example/#frag""#,
				r#""https://user:pw@PEER.example:443//""#,
			][..],
			"https://peer.example/",
			None,
			None,
		),
		(
			&[
				r#""https://peer.example/?cost=2""#,
				r#"{"url":"https://peer.example/","cost":2}"#,
			],
			"https://peer.example/",
			Some(2),
			None,
		),
		(
			&[
				r#""https://peer.example/?jwt=secret""#,
				r#"{"url":"https://peer.example/","token":"secret"}"#,
				r#"{"url":"https://peer.example/?jwt=","token":"secret"}"#,
			],
			"https://peer.example/",
			None,
			Some("secret"),
		),
		(
			&[
				r#""https://peer.example/a?x=1&jwt=own&cost=1""#,
				r#""https://peer.example//a/?x=1&jwt=own&cost=1""#,
			],
			"https://peer.example/a?x=1",
			Some(1),
			Some("own"),
		),
		(&[r#""localhost:4443""#], "https://localhost:4443/", None, None),
		(
			&[r#""moqt://PEER.example:4443/""#, r#""moqt://peer.example:4443""#],
			"moqt://peer.example:4443",
			None,
			None,
		),
	] {
		let list = format!("[{}]", spellings.join(","));
		let peers: Vec<Peer> = serde_json::from_str(&list).unwrap();
		let desired = parse_peer_list(peers.clone()).unwrap_or_else(|err| panic!("{list}: {err:#}"));
		let [target] = desired.values().collect::<Vec<_>>()[..] else {
			panic!("{list}: {desired:?}");
		};
		assert_eq!(
			target.url.as_str().trim_end_matches('/'),
			url.trim_end_matches('/'),
			"{list}"
		);
		assert_eq!((target.cost, target.token.as_deref()), (cost, token), "{list}");
		for (peer, spelling) in peers.iter().zip(spellings) {
			assert_eq!(serde_json::to_string(peer).unwrap(), *spelling);
		}
		if spellings.iter().all(|spelling| spelling.contains("://")) {
			let config = Config {
				connect: peers,
				..Default::default()
			};
			let _ = Cluster::new(Options::new(config)).unwrap_or_else(|err| panic!("{list}: {err:#}"));
		}
	}
}

/// The publish task ends once every clone of its producer drops, so it stops when the
/// last `moq_stats::Producer` clone drops. The cluster must therefore hold the
/// producer itself: a relay that keeps serving while silently publishing
/// nothing is exactly the class of failure this rules out.
///
/// Asserts the broadcast is still live AFTER a few publish intervals, not
/// merely that one appeared: the task publishes once before it can notice its
/// producer is gone, so a first announcement races through either way and
/// proves nothing.
#[tokio::test(start_paused = true)]
async fn stats_publishing_lasts_with_the_cluster() {
	let config = crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		node: Some("test".to_string()),
		..Default::default()
	};

	let cluster = Cluster::spawn(Options::default().with_stats(config)).expect("cluster");
	let _whole = cluster.stats.level(Path::empty());

	let path = moq_net::Path::from_static(".stats/node/test");
	let consumer = cluster.origin.consume();
	let broadcast = kio::clock::timeout(
		std::time::Duration::from_secs(5),
		consumer.follow(&path, None).unwrap().available(),
	)
	.await
	.expect("stats broadcast announced within 5s")
	.expect("stats broadcast resolves")
	.unwrap();
	assert!(broadcast.info().identity.is_some(), "stats announce under an identity");

	// Several publish intervals (1s each by default) later, the task is still
	// running and its broadcast still announced: a request refuses a front whose
	// route retracted.
	kio::clock::sleep(std::time::Duration::from_millis(2500)).await;
	let still_live = consumer.request(&path, None).await;
	assert!(
		still_live.is_ok(),
		"stats broadcast unannounced after the producer handle was dropped: \
		 the publish task stopped while the cluster kept serving"
	);
	drop(broadcast);
}

#[test]
fn stats_build_without_a_runtime() {
	let (cluster, driver) = Cluster::new(with_stats()).unwrap();
	assert!(cluster.stats.is_enabled());
	drop((cluster, driver));
}

/// A list naming a peer this relay cannot take as said is refused whole, without its credentials,
/// from `api.url` and from `cluster.connect` alike.
#[test]
fn peer_lists_are_refused_whole() {
	for (list, needle) in [
		(
			r#"["https://peer.example/?cost=1", "https://peer.example/?cost=2"]"#,
			"conflicting configurations",
		),
		(r#"["https://ok.example/", "https://peer.example/?cost=0"]"#, "cost"),
		(r#"[{"url":"https://peer.example/","cost":0}]"#, "cost"),
		(r#"["https://peer.example/?cost=cheap"]"#, "cost"),
		// Setting both has no order a migration could rely on.
		(r#"[{"url":"https://peer.example/?cost=1","cost":1}]"#, "cost"),
		(
			r#"[{"url":"https://peer.example/?jwt=top-secret","token":"top-secret"}]"#,
			"",
		),
		(r#"["https://peer.example:bad/?jwt=top-secret"]"#, ""),
		// An unknown field names itself, the removed `egress` included.
		(r#"[{"url":"https://peer.example/","cosst":1}]"#, "cosst"),
		(r#"[{"url":"https://peer.example/","egress":2}]"#, "egress"),
	] {
		let err = format!("{:#}", peer_list(list).expect_err(list));
		assert!(err.contains(needle) && !err.contains("top-secret"), "{list}: {err}");
		if let Ok(connect) = serde_json::from_str::<Vec<Peer>>(list) {
			// Rejected before reconciliation, so it cannot tear down the last good dial set.
			let commands = DialCommands::default();
			Cluster::apply_peer_list(connect.clone(), &commands);
			assert!(commands.is_empty(), "{list} reached the dial map");
			let config = Config {
				connect,
				..Default::default()
			};
			assert!(Cluster::new(Options::new(config)).is_err(), "{list} started");
		}
	}
	let commands = DialCommands::default();
	Cluster::apply_peer_list(vec![Peer::new("https://peer.example/?cost=1")], &commands);
	assert_eq!(commands.len(), 1, "a valid list is queued");
}

/// A peer's priority and scope round-trip through the object form, reach the dial
/// target, and change the dial, not just its credential.
#[test]
fn peer_object_priority_and_scope() {
	let json = r#"{"url":"https://cdn.example/","upstream":true,"priority":-1,"root":"tenant-a","mounts":{"shared":"global/shared"},"import":["live"],"export":["cams"],"dial":["svc"],"accept":["rpc"],"push":["logs"],"listen":["jobs"]}"#;
	let object: Peer = serde_json::from_str(json).expect("parse scoped peer");
	let prefixes =
		|prefix: &str| -> moq_net::Prefixes { [prefix.parse::<moq_net::Prefix>().unwrap()].into_iter().collect() };
	let built = Peer::new("https://cdn.example/")
		.with_upstream(true)
		.with_priority(-1)
		.with_root("tenant-a")
		.with_mount("shared", "global/shared")
		.with_import(prefixes("live"))
		.with_export(prefixes("cams"))
		.with_dial(prefixes("svc"))
		.with_accept(prefixes("rpc"))
		.with_push(prefixes("logs"))
		.with_listen(prefixes("jobs"));
	assert_eq!(object, built);
	assert_eq!(
		(object.dial(), object.accept()),
		(Some(&prefixes("svc")), Some(&prefixes("rpc")))
	);
	assert_eq!(
		(object.push(), object.listen()),
		(Some(&prefixes("logs")), Some(&prefixes("jobs")))
	);
	assert_eq!(serde_json::to_string(&object).unwrap(), json);

	let scoped = DialTarget::from_peer(&object).unwrap();
	assert_eq!(scoped.priority, origin::Priority::new(-1));
	let granted = scoped.granted().unwrap();
	assert_eq!(granted.root, Path::new("tenant-a").unwrap());
	assert_eq!(granted.link, Some(moq_auth::Link::Upstream));
	let plain = DialTarget::from_peer(&Peer::new("https://cdn.example/").with_upstream(true)).unwrap();
	assert!(!scoped.same_dial(&plain), "a scope change redials");
	assert!(
		!DialTarget::from_peer(&Peer::new("https://cdn.example/").with_priority(1))
			.unwrap()
			.same_dial(&DialTarget::from_peer(&Peer::new("https://cdn.example/")).unwrap()),
		"a priority change redials"
	);
}

/// A scope that names an invalid path, or exchanges nothing, is refused when the list
/// parses; one only the origin refuses, such as overlapping mounts, when the cluster is built.
#[test]
fn peer_scope_refusals() {
	let parse = |json: &str| DialTarget::from_peer(&serde_json::from_str::<Peer>(json).unwrap());
	let err = parse(r#"{"url":"https://cdn.example/","root":"a//b"}"#).unwrap_err();
	assert!(format!("{err:#}").contains("empty segment"), "{err:#}");
	let err = parse(r#"{"url":"https://cdn.example/","import":[],"export":[]}"#).unwrap_err();
	assert!(format!("{err:#}").contains("nothing"), "{err:#}");
	parse(r#"{"url":"https://cdn.example/","import":[]}"#).expect("an export-only link");

	let tunnels = r#"{"url":"https://cdn.example/","import":[],"export":[],"accept":["svc"]}"#;
	parse(tunnels).expect("a link for tunnels alone");
	// A list from `api.url` may be shared with relays that do carry them, but this relay's own
	// configuration is not.
	for (kixel, taken) in [(false, false), (true, true)] {
		let mut options = Options::new(Config {
			connect: vec![serde_json::from_str(tunnels).unwrap()],
			..Default::default()
		});
		options.kixel.enabled = Some(kixel);
		let err = Cluster::new(options).err().map(|err| format!("{err:#}"));
		assert_eq!(err.is_none(), taken, "{err:?}");
		assert!(err.is_none_or(|err| err.contains("--kixel")));
	}

	let config = Config {
		connect: vec![
			Peer::new("https://cdn.example/")
				.with_mount("a", "b")
				.with_mount("a/c", "d"),
		],
		..Default::default()
	};
	let err = Cluster::new(Options::new(config))
		.err()
		.expect("overlapping mounts are refused");
	assert!(format!("{err:#}").contains("cdn.example"), "{err:#}");
}

/// `Config::load` traces the whole resolved config, so `Peer` redacts its
/// credential from `Debug` instead of printing it into logs.
#[test]
fn peer_debug_redacts_token() {
	for peer in [
		Peer::new("https://peer.example/").with_cost(2).with_token("secret"),
		Peer::new("https://user:secret@peer.example/?jwt=secret#secret"),
		Peer::new("https://peer.example:bad/?jwt=secret"),
	] {
		let debug = format!("{peer:?}");
		assert!(!debug.contains("secret"), "Debug must not leak the credential: {debug}");
		if peer_url(peer.url()).is_ok() {
			assert!(
				debug.contains("https://peer.example/"),
				"Debug keeps the address: {debug}"
			);
		}
	}
}

fn test_mesh() -> (Mesh, DialCommands) {
	let commands = DialCommands::default();
	let cluster = new_cluster(Config::default()).expect("cluster");
	let mesh = Mesh {
		peers: cluster.shared.dialers.peers.consume().into(),
		cluster,
		token: tokio::sync::watch::Sender::new(None).subscribe(),
		dialed: DialMap::new(None),
		sources: kio::Tasks::new(),
		commands: commands.clone(),
	};
	(mesh, commands)
}

/// Replace the file synchronously as the initial read queues its peers, before
/// the source can wait for changes. No second write can rescue a missed rename.
#[tokio::test]
async fn connect_api_file_renamed_during_initial_load() {
	struct Replace(std::path::PathBuf);

	impl std::task::Wake for Replace {
		fn wake(self: Arc<Self>) {
			std::fs::rename(self.0.with_extension("next"), &self.0).unwrap();
		}
	}

	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("peers.json");
	std::fs::write(&path, r#"["https://old.example/"]"#).unwrap();
	std::fs::write(path.with_extension("next"), r#"["https://new.example/"]"#).unwrap();

	let (mut mesh, commands) = test_mesh();
	let replace = kio::Waiter::new(Arc::new(Replace(path.clone())).into());
	assert!(commands.poll_pop(&replace).is_pending());
	let source = Cluster::run_connect_api(path.to_str().unwrap().into(), None, commands.clone(), None);
	tokio::select! {
		() = source => panic!("peer-list watcher stopped"),
		() = async {
			mesh.apply(commands.pop().await.unwrap());
			assert!(mesh.dialed.contains(&key("https://old.example/")));
			mesh.apply(commands.pop().await.unwrap());
			assert!(mesh.dialed.contains(&key("https://new.example/")));
			assert!(!mesh.dialed.contains(&key("https://old.example/")));
		} => {}
	}
}

/// A peer source feeds the dial set through the mesh's queue, on the mesh's own
/// poll, and a source failing ends the mesh with its error.
#[tokio::test]
async fn mesh_dials_what_a_source_queues_and_fails_with_it() {
	let (mut mesh, commands) = test_mesh();
	let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
	mesh.sources.push(Child::new("test source", async move {
		Cluster::apply_peer_list(vec![Peer::new("https://peer.example/")], &commands);
		let _ = stopped.await;
		anyhow::bail!("source stopped")
	}));

	let waiter = kio::Waiter::noop();
	assert!(mesh.poll(&waiter).is_pending());
	assert!(
		mesh.dialed.contains(&key("https://peer.example/")),
		"the queued peer is dialed"
	);
	assert_eq!(mesh.dialed.tasks.len(), 1);

	drop(stop);
	let Poll::Ready(Err(err)) = mesh.poll(&waiter) else {
		panic!("a failed source must end the mesh");
	};
	assert_eq!(err.to_string(), "source stopped");
}

/// `/nodes` lists a peer from the moment it is configured, keeps its connect
/// history when a new cost or credential replaces its dial, and forgets it only
/// once the peer leaves the dial set.
#[tokio::test]
async fn mesh_keeps_peer_history_until_the_peer_is_removed() {
	let (mut mesh, commands) = test_mesh();
	let api = |peer: &str| {
		let target = DialTarget::parse(peer).unwrap();
		DialCommand::Api(HashMap::from([(target.key.clone(), target)]))
	};
	let mut peers = mesh.cluster.peers();
	let logs = crate::connection::logs::Logs::default();
	let _capture = logs.capture();
	mesh.apply(api("https://peer.example/?cost=1"));
	let snapshot = peers.changed().await.unwrap();
	assert_eq!(snapshot.peers.len(), 1, "listed before its first attempt");
	assert!(snapshot.peers[0].last_connected.is_none());

	// Stand in for the dial task's own session, which these unpolled tasks never open.
	let session = mesh.cluster.shared.nodes.dial(&key("https://peer.example/"));
	session.observe(
		0,
		&moq_tokio::connection::Observation::connected(moq_tokio::Transport::Quic, moq_net::Version::ALL[0]),
	);
	drop(session);

	mesh.apply(api("https://peer.example/?cost=2"));
	assert_eq!(mesh.dialed.tasks.len(), 1, "the cost change replaced the dial");
	assert!(
		peers.changed().await.unwrap().peers[0].last_connected.is_some(),
		"a replaced dial keeps its history"
	);

	Cluster::apply_peer_list(
		vec![
			Peer::new("https://new.example"),
			Peer::new("https://peer.example//.cluster/private"),
		],
		&commands,
	);
	assert!(commands.is_empty());
	assert!(peers.changed().now_or_never().is_none());
	assert_eq!(peers.snapshot().peers[0].url, "https://peer.example/");
	assert!(logs.text().contains("invalid cluster.api.url peer list"));
	assert!(!logs.text().contains("private"));
	mesh.apply(DialCommand::Api(HashMap::new()));
	assert!(
		peers.changed().await.unwrap().peers.is_empty(),
		"a removed peer takes its history"
	);
}

/// Once the relay drains, no source change replaces, releases, or adds a dial, so
/// each link's own task finishes its drain.
#[tokio::test]
async fn mesh_freezes_its_dials_once_the_relay_drains() {
	let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
	let mut options = Options::new(Config::default());
	options.shutdown = Some(shutdown);
	let cluster = Cluster::spawn(options).expect("cluster");
	let mut mesh = Mesh {
		peers: cluster.shared.dialers.peers.consume().into(),
		cluster,
		token: tokio::sync::watch::Sender::new(None).subscribe(),
		dialed: DialMap::new(None),
		sources: kio::Tasks::new(),
		commands: DialCommands::default(),
	};
	let api = |peers: &[&str]| {
		DialCommand::Api(
			peers
				.iter()
				.map(|peer| {
					let target = DialTarget::parse(peer).unwrap();
					(target.key.clone(), target)
				})
				.collect(),
		)
	};
	mesh.apply(api(&["https://a.example/?cost=1", "https://b.example/"]));
	let task = mesh.dialed.entries[&key("https://a.example/")].task;

	trigger.start();
	mesh.apply(api(&["https://a.example/?cost=2", "https://c.example/"]));
	assert_eq!(
		mesh.dialed.entries[&key("https://a.example/")].task,
		task,
		"a changed target must not replace a draining dial"
	);
	assert!(
		mesh.dialed.contains(&key("https://b.example/")),
		"a removed peer must keep draining"
	);
	assert!(
		!mesh.dialed.contains(&key("https://c.example/")),
		"a draining relay dials nothing new"
	);
	assert_eq!(mesh.dialed.tasks.len(), 2);
}

/// A dial task's panic ends the mesh with it, rather than unwinding the task
/// polling the mesh.
#[tokio::test]
async fn mesh_reports_a_dial_panic() {
	// With every source finished and no dial left, there is nothing to run.
	let (mut idle, _commands) = test_mesh();
	idle.sources.push(Child::new("test source", async { Ok(()) }));
	assert!(matches!(idle.poll(&kio::Waiter::noop()), Poll::Ready(Ok(()))));

	let (mut mesh, _commands) = test_mesh();
	mesh.dialed
		.tasks
		.insert(Child::new("cluster dial", async { panic!("injected") }));

	let Poll::Ready(Err(err)) = mesh.poll(&kio::Waiter::noop()) else {
		panic!("a dial panic must end the mesh");
	};
	assert_eq!(err.to_string(), "cluster dial panicked: injected");
}

/// A cluster given no cache governs its pool toward a memory target, as the relay
/// binary does, so an embedder's publishers cannot grow it without bound; the
/// unbounded pool is an explicit opt-out.
#[tokio::test(start_paused = true)]
async fn default_cache_is_governed() {
	/// The origin pool's byte target once the driver has run its first turns.
	async fn capacity(options: Options) -> Option<u64> {
		let (cluster, driver) = Cluster::new(options).expect("cluster");
		tokio::spawn(driver.run());
		for _ in 0..16 {
			tokio::task::yield_now().await;
		}
		cluster.origin.config().pool.capacity()
	}

	assert!(
		capacity(Options::default()).await.is_some(),
		"the default pool is unbounded"
	);
	assert_eq!(
		capacity(Options::default().with_cache(crate::cache::Cache::unbounded())).await,
		None
	);
}

/// Cache settings land on the one origin serving and stats share. A handle
/// cloned at construction stays on that origin.
#[tokio::test(start_paused = true)]
async fn constructed_origin_keeps_cache_and_handles() {
	let duration = Duration::from_secs(5);
	let cache = crate::cache::Config {
		duration: Some(duration.into()),
		..Default::default()
	};
	let cache = cache.init().expect("cache");
	let pool = cache.pool.clone();

	let cluster = Cluster::spawn(
		Options::new(Config::default())
			.with_cache(cache)
			.with_stats(crate::stats::Config {
				mode: Some(crate::stats::Mode::Full),
				node: Some("test".to_string()),
				..Default::default()
			}),
	)
	.expect("cluster");

	let origin = cluster.origin.clone();
	assert_eq!(origin.config().pool.expiry(), Some(duration));
	#[expect(deprecated, reason = "The relay must leave the legacy freshness ceiling unset")]
	let ceiling = origin.config().cache_duration;
	assert_eq!(ceiling, None);

	let broadcast = origin
		.route("cam", moq_net::origin::RouteOptions::default())
		.expect("create");
	let age = Duration::from_secs(60);
	let info = timed().with_max_age(age);
	let track = broadcast.broadcast().create_track("data", info.clone()).expect("track");
	let upstream = track.requests();
	let mut subscriber =
		track.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]));
	let first = || Frame::new(moq_net::Timestamp::ZERO, b"hello");
	track.append_group(first()).unwrap().finish().unwrap();
	let mut reader = subscriber.recv_group().await.unwrap().unwrap();
	assert_eq!(track.info().max_age, Some(age));
	assert!(pool.used() > 0, "writes charge the constructed cache pool");
	track
		.append_group(Frame::new(moq_net::Timestamp::from_millis(1).unwrap(), b"next"))
		.unwrap()
		.finish()
		.unwrap();
	// Date the last access, then sweep past the idle window while the group is fresh.
	let now = moq_net::clock::Instant::now();
	pool.poll(now, &kio::Waiter::noop());
	pool.poll(now.saturating_add(duration * 2), &kio::Waiter::noop());
	let mut read = Box::pin(reader.read_frame());
	let initial = (&mut read).now_or_never();
	assert!(initial.is_none(), "expected a flight, got {initial:?}");
	let fill = upstream.requested_fill().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(fill.start().group, 0);
	let mut refill = fill.accept(0, info).unwrap().unwrap();
	refill.write_frame(first()).unwrap();
	refill.finish().unwrap();
	assert_eq!(&read.await.unwrap().unwrap().payload[..], b"hello");

	let _whole = cluster.stats.level(Path::empty());
	let consumer = cluster.origin.consume();
	kio::clock::timeout(Duration::from_secs(2), consumer.request("cam", None))
		.await
		.expect("broadcast resolves")
		.expect("broadcast present");

	let stats_path = moq_net::Path::from_static(".stats/node/test");
	kio::clock::timeout(
		Duration::from_secs(5),
		consumer.follow(&stats_path, None).unwrap().available(),
	)
	.await
	.expect("stats announced")
	.expect("stats present")
	.unwrap();
}

/// A bare `--cluster-connect` host still parses so the process can name what
/// replaced it, but it configures nothing and must stop a run.
#[test]
fn released_cluster_spellings_are_reported_not_applied() {
	let config = Config {
		connect: vec![Peer::new("root.example.com:4443")],
		..Default::default()
	};
	let reported = config.deprecated().to_string();
	assert!(
		reported.contains("a full URL like https://host/?jwt=TOKEN"),
		"{reported}"
	);
	assert!(new_cluster(config).is_err());
	for (peer, legacy) in [
		("cdn.example.com", true),
		("localhost:4443", true),
		("https://cdn.example.com/?jwt=abc", false),
	] {
		assert_eq!(is_legacy_peer(peer), legacy, "{peer}");
	}
}

/// A `cluster.connect` list shared by every node names this one too; the mesh
/// dials the others and never itself.
#[tokio::test]
async fn static_peers_skip_this_relays_own_node() {
	let config = Config {
		connect: vec![
			Peer::new("https://a.example/"),
			Peer::new("https://b.example:443//?jwt=x"),
		],
		node: Some("https://B.example".to_string()),
		..Default::default()
	};
	let cluster = new_cluster(config).expect("cluster");
	let mesh = cluster
		.mesh(Work {
			shared_client: None,
			node: Some("https://B.example".to_string()),
			token: ClusterToken::default(),
			rotation: None,
			http: None,
			discovery: None,
		})
		.expect("mesh");
	assert!(mesh.dialed.contains(&key("https://a.example/")));
	assert!(!mesh.dialed.contains(&key("https://b.example/")));
	assert_eq!(mesh.dialed.tasks.len(), 1);
}

/// A path-capable client version that the listener does not offer cannot
/// negotiate, so start-up must refuse it rather than retry forever.
#[test]
fn lan_versions_must_overlap_on_a_path_capable_version() {
	let lite04: moq_net::Version = "moq-lite-04".parse().unwrap();
	let lite05: moq_net::Version = "moq-lite-05".parse().unwrap();

	let mut client = moq_tokio::connect::Config::default();
	client.version = vec![lite04, lite05];
	let mut server = moq_tokio::listen::Config::default();
	server.version = vec![lite04];
	let err = Cluster::validate_lan_versions(&client, &server)
		.expect_err("lite-05 client vs lite-04 listener")
		.to_string();
	assert!(
		err.contains("--connect-version") || err.contains("--listen-version"),
		"{err}"
	);

	server.version = vec![lite05];
	Cluster::validate_lan_versions(&client, &server).expect("shared lite-05");
}

/// A LAN mesh starts only with something to advertise and a client to dial with, which it says. It
/// never demands a secret, and refuses settings only the mesh would read.
#[tokio::test]
async fn lan_startup_names_what_is_missing() {
	for (node, advertise, connect, needle) in [
		(None, false, false, "with_advertise"),
		(None, true, true, "--cluster-node"),
		(Some("https://us-west.example.com"), true, false, "with_connect"),
	] {
		let config = Config {
			node: node.map(str::to_owned),
			lan: LanConfig {
				enabled: Some(true),
				..Default::default()
			},
			..Default::default()
		};
		let mut cluster = new_cluster(config).unwrap();
		if advertise {
			cluster = cluster.with_advertise(LanAdvertise::new(4443));
		}
		if connect {
			cluster = cluster.with_connect(Default::default());
		}
		let err = cluster.start().await.expect_err(needle).to_string();
		assert!(err.contains(needle) && !err.contains("--cluster-lan-secret"), "{err}");
	}

	type Set = fn(&mut LanConfig);
	let unread: [(Set, &str); 3] = [
		(|lan| lan.secret = Some("cluster.key".into()), "--cluster-lan=true"),
		(|lan| lan.app = Some("custom".parse().unwrap()), "--cluster-lan-app"),
		(|lan| lan.priority = Some(1), "--cluster-lan-priority"),
	];
	for (set, needle) in unread {
		let mut lan = LanConfig::default();
		set(&mut lan);
		let err = lan.validate().unwrap_err().to_string();
		assert!(err.contains(needle), "{err}");
	}

	let standalone = new_cluster(Config::default()).unwrap();
	assert_eq!(
		standalone.verify_lan_credential("anything"),
		None,
		"no mesh, no neighbours"
	);
}

#[test]
fn lan_credential_rotation_keeps_the_advertised_identity() {
	let id = "https://relay.example.com/anon?jwt=secret&cost=2";
	for credential in ["first", "second"] {
		let mut urls = [Url::parse(id).unwrap()];
		let (key, cost) = lan_addresses(id, &mut urls, credential).unwrap();
		assert_eq!(key.to_string(), "https://relay.example.com/anon");
		assert_eq!(cost, Some(2));
		assert_eq!(urls[0].path(), format!("/.cluster/{credential}"));
		assert!(urls[0].query().is_none());
	}
}

/// A LAN peer is dialed only where TLS verifies it. A pinned fingerprint admits nothing
/// else, and the dial's `insecure` is no input here.
#[test]
fn lan_peers_need_a_verified_scheme() {
	for (scheme, verified) in LAN_SCHEME_CASES {
		for fingerprint in [None, Some("ab".repeat(32))] {
			let node = Url::parse(&format!("{scheme}://relay.example.com/")).unwrap();
			let peer = moq_tokio::mdns::Peer::for_test(node, fingerprint.clone(), "proof");
			let target = DialTarget::from_lan_peer(&peer, &LanConfig::default());
			assert_eq!(target.is_ok(), verified, "{scheme}, fingerprint {fingerprint:?}");
			if let Ok(target) = target {
				assert_eq!(target.url.scheme(), scheme);
				assert_eq!(target.fingerprint, fingerprint);
			}
		}
	}
}

const LAN_SCHEME_CASES: [(&str, bool); 10] = [
	("https", true),
	("moqt", true),
	("moql", true),
	("wss", true),
	("tls", true),
	("http", false),
	("ws", false),
	("tcp", false),
	("unix", false),
	("ftp", false),
];

/// A node URL every LAN peer would skip fails startup, even beside a fingerprint to pin.
#[tokio::test]
async fn lan_discovery_refuses_an_unverified_node_scheme() {
	for (scheme, _) in LAN_SCHEME_CASES.into_iter().filter(|(_, verified)| !verified) {
		for fingerprint in [None, Some("ab".repeat(32))] {
			let mut advertise = LanAdvertise::new(4443);
			advertise.fingerprint = fingerprint;
			let node = Url::parse(&format!("{scheme}://relay.example.com/")).unwrap();
			let Err(err) = lan_discovery(&advertise, Some(node), None, Default::default()).await else {
				panic!("advertised {scheme}://");
			};
			let err = format!("{err:#}");
			assert!(err.contains("--cluster-node") && err.contains(scheme), "{err}");
		}
	}
}

#[test]
fn lan_credential_is_the_path_segment_after_the_marker() {
	assert_eq!(Cluster::lan_credential("/.cluster/abc"), Some("abc"));
	assert_eq!(Cluster::lan_credential("/.cluster"), None);
	assert_eq!(Cluster::lan_credential("/.cluster/"), None);
	assert_eq!(Cluster::lan_credential("/.clusterish/abc"), None);
	assert_eq!(Cluster::lan_credential("/room"), None);
	assert!(Cluster::is_lan_path("/.cluster"));
	assert!(Cluster::is_lan_path("/.cluster/abc"));
	assert!(!Cluster::is_lan_path("/.clusterish/abc"));
	assert!(!Cluster::is_lan_path("/room"));
}

/// A removed cluster ID still parses, from the flag, the variable, or the file, so
/// the process can say why it stops instead of refusing an unknown setting.
#[test]
fn a_removed_cluster_id_is_reported() {
	let flagged = Config {
		removed_id: Some("7".into()),
		..Default::default()
	};
	let reported = flagged.deprecated().to_string();
	assert!(
		reported.contains("--cluster-id / MOQ_CLUSTER_ID -> removed"),
		"{reported}"
	);
	assert!(new_cluster(flagged).is_err());

	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("cluster-id.toml");
	std::fs::write(&path, "[cluster]\nid = 7\n").unwrap();
	let args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
	let Err(err) = RelayConfig::parse(args) else {
		panic!("a removed cluster ID loaded");
	};
	assert!(format!("{err:#}").contains("[cluster] id -> removed"), "{err:#}");
}

#[tokio::test]
async fn remote_plaintext_api_refuses_startup() {
	moq_tokio::crypto::install_default();
	for url in ["http://api.example.com/", "http://192.0.2.1/", "http://[2001:db8::1]/"] {
		let mut config = Config::default();
		config.api.url = Some(url.into());
		let result = new_cluster(config)
			.unwrap()
			.with_connect(Default::default())
			.start()
			.await;
		let Err(err) = result else { panic!("accepted {url}") };
		assert!(err.to_string().contains("loopback"), "{err}");
	}
}

#[test]
fn cluster_api_supports_loopback_http_and_local_files() {
	for source in [
		"http://localhost/",
		"http://127.0.0.2/",
		"http://[::1]/",
		"https://api.example.com/",
	] {
		assert!(connect_api_url(source).unwrap().is_some(), "{source}");
	}
	for source in ["peers.json", "/etc/moq/peers.json", "file:///etc/moq/peers.json"] {
		assert!(connect_api_url(source).unwrap().is_none(), "{source}");
	}
	assert!(connect_api_url("http://localhost.example.com/").is_err());
}

#[tokio::test]
async fn cluster_api_rejects_redirect_bodies() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	moq_tokio::crypto::install_default();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
	let server = async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		let mut data = [0; 4096];
		assert!(stream.read(&mut data).await.unwrap() > 0);
		// No Location header: refusing to follow alone does not reject this body.
		stream
			.write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
			.await
			.unwrap();
	};
	let tls = moq_tokio::tls::Connect::default().build().unwrap();
	let client = crate::http_client::build(&url, &tls, &[]).unwrap();
	let (peers, ()) = tokio::join!(Cluster::fetch_peer_list(&client, url), server);
	assert!(peers.unwrap_err().to_string().contains("302"));
}

/// Two in-process origins share broadcasts both ways over one
/// fingerprint-pinned `/.cluster/<credential>` session. Wires accept to dial
/// directly, so the test needs no multicast and stays CI-safe. It does not
/// exercise `run_mdns`, `Peer::urls()` order, or `discovery.should_dial`;
/// the names "node" and "fingerprint" are the two origins, not two
/// advertising modes.
#[tokio::test]
async fn lan_cluster_path_carries_broadcasts_both_ways() {
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	moq_tokio::crypto::install_default();

	let node = new_cluster(Config::default()).expect("node cluster");
	let fingerprint = new_cluster(Config::default()).expect("fingerprint cluster");

	let _from_node = node
		.origin
		.route("from-node", moq_net::origin::RouteOptions::default())
		.expect("create");

	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tls.generate = vec!["moq-cluster-lan".to_string()];
	let server = listen.init(Default::default()).expect("bind");
	let port = server.local_addr().expect("local addr").port();
	let fp = server
		.certificates()
		.fingerprints()
		.into_iter()
		.next()
		.expect("generated fingerprint");
	let listener = server.listen().await.expect("listen");

	node.set_lan_credential("listener-proof");
	let accept = node.clone();
	// The id the acceptor's session assigns the dialer, pinned so the route it lands
	// can be matched against it.
	let accepted_node = moq_net::NodeId::random();
	tokio::spawn(crate::task::boxed(async move {
		let mut listener = listener;
		while let Ok(request) = listener.accept().await {
			let request = request.with_peer_node(accepted_node);
			let conn = crate::Connection::new(request, accept.clone(), crate::auth::Auth::refuse("test"));
			tokio::spawn(crate::task::boxed(async move {
				conn.run().await;
			}));
		}
	}));

	let connect = moq_tokio::connect::Config::default();
	let fingerprint = fingerprint
		.with_connect(connect.into())
		.with_advertise(LanAdvertise::new(port).with_fingerprint(fp.clone()));
	let url: Url = format!("moqt://127.0.0.1:{port}{CLUSTER_PATH}/listener-proof")
		.parse()
		.expect("url");
	let target = DialTarget {
		key: PeerKey::canonicalize(&format!("moqt://127.0.0.1:{port}/")),
		url: url.clone(),
		urls: vec![url],
		cost: None,
		fingerprint: Some(fp),
		lan: true,
		upstream: false,
		priority: Default::default(),
		scope: PeerScope::default(),
		token: None,
	};
	let dial = fingerprint.dial_lan_target(&target).expect("dial");

	let mut announced = fingerprint.origin.consume().routes();
	let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
		.await
		.expect("timed out waiting for from-node")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "from-node");
	// The dialer marks what the peer forwards as entering through the session, by
	// the id the connection assigned the peer rather than the node `node` declares.
	let entered = update
		.route
		.peer_node()
		.expect("a peer's route counted as entering here");
	assert_eq!(entered, dial.peer_node());
	assert_ne!(entered, node.origin.node());

	let _from_fp = fingerprint
		.origin
		.route("from-fingerprint", moq_net::origin::RouteOptions::default())
		.expect("create");
	let mut announced = node.origin.consume().routes();
	loop {
		let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("timed out waiting for from-fingerprint")
			.expect("origin closed");
		if update.prefix.as_str() == "from-fingerprint" {
			// The acceptor marks a LAN peer the same way, by the id its session assigned
			// the peer rather than the node the dialer declares.
			let entered = update
				.route
				.peer_node()
				.expect("a peer's route counted as entering here");
			assert_eq!(entered, accepted_node);
			assert_ne!(entered, fingerprint.origin.node());
			break;
		}
	}

	// Each relay's local view holds only what it ingested itself.
	let mut local = node.origin.consume().local().routes();
	let update = try_next_announced(&mut local).expect("from-node is local");
	assert_eq!(update.prefix.as_str(), "from-node");
	assert_eq!(update.route.peer_node(), None);
	assert!(
		try_next_announced(&mut local).is_none(),
		"a peer's broadcast is not local"
	);
}

/// A dial presents its peer's own token over the shared one, and follows
/// either as it changes; a LAN dial never presents the shared one.
#[tokio::test]
async fn a_credential_follows_its_sources() {
	let names = |tokens: Vec<moq_net::auth::Token>| {
		tokens
			.iter()
			.map(|token| token.as_str().to_string())
			.collect::<Vec<_>>()
	};
	let shared = tokio::sync::watch::Sender::new(Some("first".to_string()));
	let target = DialTarget::parse("https://peer.example/").unwrap();
	let own = tokio::sync::watch::Sender::new(target.clone());
	let mut credential = Credential::new(own.subscribe(), &shared.subscribe());
	assert_eq!(names(credential.current()), ["first"]);

	shared.send_replace(Some("second".to_string()));
	credential.changed().await;
	assert_eq!(names(credential.current()), ["second"]);

	own.send_modify(|target| target.token = Some("own".to_string()));
	credential.changed().await;
	assert_eq!(names(credential.current()), ["own"], "a peer's own token wins");

	let mut lan = target.clone();
	lan.lan = true;
	let mut credential = Credential::new(fixed(&lan), &shared.subscribe());
	assert!(credential.current().is_empty(), "a LAN dial presents no token");
}

/// A rewritten token file reaches the dials, and an unreadable one keeps the
/// last token rather than stranding them.
#[tokio::test]
async fn a_rotated_token_file_reaches_the_dials() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("token");
	std::fs::write(&path, "first\n").unwrap();
	let token = ClusterToken(Some(path.clone()));
	let files = moq_tokio::watch::Files::new(std::slice::from_ref(&path)).expect("watch");
	let (rotated, mut current) = tokio::sync::watch::channel(token.read().unwrap());
	let watch = tokio::spawn(crate::task::boxed(Cluster::run_token_rotation(
		token,
		files,
		rotated,
		crate::shutdown::Observer::disabled(),
	)));

	std::fs::write(&path, "second").unwrap();
	current
		.wait_for(|token| token.as_deref() == Some("second"))
		.await
		.unwrap();

	std::fs::remove_file(&path).unwrap();
	std::fs::write(&path, "third").unwrap();
	current
		.wait_for(|token| token.as_deref() == Some("third"))
		.await
		.unwrap();
	watch.abort();
}

/// What the peer's decider saw for one credential: whether it was presented in
/// band on a live session, and the token, from SETUP or the dialed `?jwt=`.
#[cfg(feature = "_test")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Presented {
	attached: bool,
	token: String,
}

/// Dial a relay at `b` over `version` with the peer token `old`, change it to `new`,
/// and report every credential `b`'s decider saw, how many sessions `b` accepted,
/// and whether the first session's lease ended, all on the simulator's clock. The
/// decider refuses the first `refuse` sessions dialed after the change.
#[cfg(feature = "_test")]
async fn rotate_over(version: &'static str, new: Option<&'static str>, refuse: usize) -> (Vec<Presented>, usize, bool) {
	use std::time::Duration;

	let spawn = |options: Options| {
		let (cluster, driver) = Cluster::new(options).expect("cluster");
		drop(kio::clock::sim::spawn(
			async move { driver.run().await.expect("driver") },
		));
		cluster
	};
	let net = crate::sim::Net::new();
	let b = spawn(net.options("b", &[]));
	let (auth, mut admissions) = crate::auth::Auth::embedded("b");
	let seen = Arc::new(Mutex::new(Vec::new()));
	let leases = Arc::new(Mutex::new(Vec::new()));
	drop(kio::clock::sim::spawn({
		let (seen, leases) = (seen.clone(), leases.clone());
		async move {
			while let Some(admission) = admissions.next().await {
				let request = &admission.request;
				let token = match &request.token {
					Some(token) => String::from_utf8(token.value.clone()).unwrap(),
					None => url::form_urlencoded::parse(request.query.as_deref().unwrap_or_default().as_bytes())
						.find(|(key, _)| key == "jwt")
						.map(|(_, value)| value.into_owned())
						.unwrap_or_default(),
				};
				let mut seen = seen.lock().unwrap();
				let fresh = !admission.attached() && !seen.is_empty();
				seen.push(Presented {
					attached: admission.attached(),
					token,
				});
				let refused = seen.iter().skip(1).filter(|seen| !seen.attached).count();
				drop(seen);
				if fresh && refused <= refuse {
					admission.refuse(crate::auth::Error::Refused(Default::default()));
					continue;
				}
				let all = moq_net::Prefixes::all();
				let mut grant = moq_auth::Grant::new(all.clone(), all);
				grant.link = Some(moq_auth::Link::Peer);
				let (producer, consumer) = moq_auth::lease::Producer::new(grant);
				leases.lock().unwrap().push(producer);
				admission.grant(consumer);
			}
		}
	}));
	let _accepted = net.relay("b", &b, &auth, &crate::shutdown::Observer::disabled());

	let mut connect = moq_tokio::connect::Config::default();
	connect.version = vec![version.parse().unwrap()];
	let a = spawn(net.options("a", &[])).with_connect(connect.into());
	let peer = Peer::new(net.url("b"));
	let mut handle = a.connect(peer.clone().with_token("old")).unwrap();
	let started = a.clone().start().await.unwrap();
	drop(kio::clock::sim::spawn(async move { started.run().await.unwrap() }));
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(net.accepted("b"), 1, "{handle:?}");
	let updated = match new {
		Some(token) => peer.with_token(token),
		None => peer,
	};
	handle = a.connect(updated).unwrap();
	kio::clock::sleep(Duration::from_secs(60)).await;

	let first = leases.lock().unwrap().remove(0);
	let ended = first.closed().now_or_never().is_some();
	let seen = seen.lock().unwrap().clone();
	drop(handle);
	(seen, net.accepted("b"), ended)
}

/// A new peer token reaches the peer's decider over every wire, once per attempt: in band on
/// lite-07, whose session lives on, and otherwise on a session that takes over before the old one
/// drains. One the peer refuses is tried again, and removing the token takes a session without one.
#[cfg(feature = "_test")]
#[test]
fn a_rotated_peer_token_reaches_the_peer() {
	type Row = (
		&'static str,
		Option<&'static str>,
		usize,
		&'static [(bool, &'static str)],
		usize,
	);
	const ROWS: [Row; 5] = [
		("moq-lite-07", Some("new"), 0, &[(false, "old"), (true, "new")], 1),
		("moq-lite-07", None, 0, &[(false, "old"), (false, "")], 2),
		("moq-lite-06", Some("new"), 0, &[(false, "old"), (false, "new")], 2),
		(
			"moq-lite-06",
			Some("new"),
			1,
			&[(false, "old"), (false, "new"), (false, "new")],
			3,
		),
		("moq-transport-22", Some("new"), 0, &[(false, "old"), (false, "new")], 2),
	];
	std::thread::scope(|scope| {
		for (version, new, refuse, expected, accepted) in ROWS {
			scope.spawn(move || {
				let row = format!("{version} to {new:?}, refused {refuse}");
				let (seen, sessions, ended) = run_sim(move || rotate_over(version, new, refuse));
				let mut seen: Vec<_> = seen.iter().map(|seen| (seen.attached, seen.token.as_str())).collect();
				if version == "moq-transport-22" {
					// Its requests carry the token too.
					seen.retain(|(attached, _)| !attached);
				}
				assert_eq!(seen, expected, "{row}");
				assert_eq!(sessions, accepted, "{row}");
				assert_eq!(ended, accepted > 1, "{row}: the first session");
			});
		}
	});
}

/// Run `test` on the simulator, on a thread with room for the relay's large futures.
#[cfg(feature = "_test")]
fn run_sim<T: Send + 'static, F: std::future::Future<Output = T> + 'static>(
	test: impl FnOnce() -> F + Send + 'static,
) -> T {
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || kio::clock::sim::run(test()))
		.expect("spawn test thread")
		.join()
		.expect("test thread panicked")
}

/// A rewrite that truncates before it writes, as `echo $JWT > token` does, is
/// read empty in between: that read keeps the current token, so no dial drops it.
#[test]
fn a_truncated_token_file_keeps_the_token() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("token");
	let token = ClusterToken(Some(path.clone()));
	let (rotated, mut current) = tokio::sync::watch::channel(Some("first".to_string()));
	current.mark_unchanged();

	for empty in ["", " \n"] {
		std::fs::write(&path, empty).unwrap();
		Cluster::reload_token(&token, &rotated);
		assert!(!current.has_changed().unwrap(), "an empty read changed the token");
		assert_eq!(current.borrow().as_deref(), Some("first"));
	}

	std::fs::write(&path, "second\n").unwrap();
	Cluster::reload_token(&token, &rotated);
	assert_eq!(current.borrow_and_update().as_deref(), Some("second"));
}

/// A static list naming only this relay runs standalone, rather than as a mesh
/// that finishes at once and stops watching for critical failures.
#[tokio::test]
async fn a_static_list_of_only_this_relay_runs_standalone() {
	let config = Config {
		connect: vec![Peer::new("https://self.example/")],
		node: Some("https://SELF.example".to_string()),
		..Default::default()
	};
	let started = new_cluster(config).unwrap().start().await.expect("start");
	assert!(started.standalone());
}

/// A static peer no transport of the dial template carries fails startup, naming the
/// peer and its scheme, rather than being redialed forever.
#[tokio::test]
async fn an_undialable_static_peer_fails_startup() {
	moq_tokio::crypto::install_default();
	for (peer, websocket) in [
		("ftp://peer.example/", None),
		("iroh://peer.example/", None),
		("wss://peer.example/", Some(false)),
	] {
		let config = Config {
			connect: vec![Peer::new("https://ok.example/"), Peer::new(peer)],
			..Default::default()
		};
		let mut connect = moq_tokio::connect::Config::default();
		connect.websocket.enabled = websocket;
		let cluster = new_cluster(config).expect("cluster").with_connect(connect.into());
		let Err(err) = cluster.start().await else {
			panic!("{peer} started");
		};
		let err = format!("{err:#}");
		let scheme = peer.split("://").next().unwrap();
		assert!(err.contains("peer.example"), "{peer}: {err}");
		assert!(err.contains(&format!("{scheme}://")), "{peer}: {err}");
	}
}

/// A peer from `api.url` or the LAN that no transport carries is skipped after one
/// attempt rather than redialed forever.
#[tokio::test(start_paused = true)]
async fn an_undialable_late_peer_is_not_redialed() {
	moq_tokio::crypto::install_default();
	let cluster = new_cluster(Config::default())
		.expect("cluster")
		.with_connect(Default::default());
	let logs = crate::connection::logs::Logs::default();
	let _capture = logs.capture();
	let mut target = DialTarget::parse("ftp://peer.example/").unwrap();
	target.lan = true;
	target.url.set_path("/.cluster/private");
	let credential = Credential::new(fixed(&target), &no_token());
	let dial = cluster.shared.nodes.dial(&target.key);
	kio::clock::timeout(
		Duration::from_secs(3600),
		cluster.clone().run_remote(target, credential, &dial),
	)
	.await
	.expect("an undialable peer is still being redialed")
	.expect("skipped");
	let text = logs.text();
	let line = text.lines().find(|line| line.contains("can't be dialed"));
	let span = line.and_then(|line| line.split_once("conn{id=")?.1.split_once('}'));
	assert!(
		span.is_some_and(|(fields, _)| fields.ends_with(" peer=ftp://peer.example/")),
		"{text}"
	);
	assert!(!text.contains("private"), "{text}");
}

/// A start that fails binds no dial socket, so a corrected start on the same
/// fixed `[connect]` port succeeds. One that never runs registers nothing, so
/// dropping it releases its client rather than leaving it to `close`.
#[tokio::test]
async fn a_failed_start_leaves_the_dial_bind_free() {
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let token = dir.path().join("token");
	let config = Config {
		connect: vec![Peer::new("moql://127.0.0.1:9/")],
		token: Some(token.clone()),
		..Default::default()
	};
	let mut connect = moq_tokio::connect::Config::default();
	// Borrow a free port from the OS, then hand it to the dial template.
	connect.bind = Some(
		std::net::UdpSocket::bind("127.0.0.1:0")
			.expect("probe socket")
			.local_addr()
			.expect("probe addr"),
	);
	let cluster = new_cluster(config).expect("cluster").with_connect(connect.into());

	let err = cluster.clone().start().await.expect_err("the token file is missing");
	assert!(format!("{err:#}").contains("cluster token"), "{err:#}");
	std::fs::write(&token, "secret").expect("write token");
	let _started = cluster.clone().start().await.expect("a corrected start binds the port");
	let registered = match &*cluster.shared.dialers.lock() {
		DialersPhase::Open(state) => state.clients.len() + usize::from(state.shared_client.is_some()),
		DialersPhase::Closing(_) => panic!("closed"),
	};
	assert_eq!(registered, 0, "a start registers its client only once it runs");
}

/// A QUIC endpoint that accepts the ALPNs of `connect` and speaks no MoQ, so a
/// test sees the transport close of the dial itself. `idle` outlasts any wait.
fn bare_quic_server(
	connect: &moq_tokio::connect::Config,
	idle: std::time::Duration,
) -> moq_tokio::quic::driver::endpoint::Endpoint {
	use moq_tokio::quic::driver;
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
	let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("cert params")
		.self_signed(&key)
		.expect("self-signed cert");
	let mut tls = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![cert.der().clone()],
			rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
		)
		.expect("server tls");
	tls.alpn_protocols = connect
		.versions()
		.alpns()
		.iter()
		.map(|alpn| alpn.as_bytes().to_vec())
		.collect();
	let mut transport = driver::transport::Config::default();
	transport.idle_timeout = Some(idle);
	let mut server_config = driver::server::Config::new(Arc::new(tls));
	server_config.transport = transport;
	driver::endpoint::Endpoint::new(
		driver::endpoint::Config::default().with_server(server_config),
		std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
	)
	.expect("server")
}

/// Cancelling `run` aborts the dials a peer list started, which run outside
/// the tasks of `run` itself, so none keeps redialing with nothing left to close it.
#[tokio::test]
async fn cancelling_run_stops_its_dynamic_dials() {
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
	moq_tokio::crypto::install_default();

	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.insecure = Some(true);
	let server = bare_quic_server(&connect, IDLE);
	let port = server.local_addr().port();
	let dir = tempfile::tempdir().expect("tempdir");
	let peers = dir.path().join("peers.json");
	std::fs::write(&peers, format!(r#"["moql://127.0.0.1:{port}/"]"#)).expect("write peers");

	let config = Config {
		api: api::Config {
			url: Some(peers.display().to_string()),
			..Default::default()
		},
		..Default::default()
	};
	let mut client = moq_tokio::client::Config::from(connect);
	client.quic.idle_timeout = Some((IDLE).into());
	let cluster = new_cluster(config).expect("cluster").with_connect(client);
	let started = cluster.clone().start().await.expect("start");
	let running = tokio::spawn(crate::task::boxed(started.run()));

	let _conn = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("dial timeout")
		.expect("incoming")
		.accept()
		.expect("accept")
		.await
		.expect("handshake");
	running.abort();
	let _ = running.await;
	// Each dial holds a stop receiver until its task ends.
	kio::clock::timeout(TIMEOUT, cluster.shared.dialers.stop.closed())
		.await
		.expect("a peer-list dial outlived its cancelled run");
}

/// A critical failure ends `run`, which closes the dials on the way out: the
/// caller consumed the cluster, so nothing else could. The dialing runtime stops
/// right after, as a process exit would, and the peer's idle timeout is far past
/// the wait, so only the close explains the link ending.
#[tokio::test]
async fn a_critical_failure_closes_the_dials() {
	use moq_tokio::quic::driver;
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
	moq_tokio::crypto::install_default();

	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.insecure = Some(true);
	let server = bare_quic_server(&connect, IDLE);
	let port = server.local_addr().port();

	let config = Config {
		connect: vec![Peer::new(format!("moql://127.0.0.1:{port}/"))],
		..Default::default()
	};
	let mut client = moq_tokio::client::Config::from(connect);
	client.quic.idle_timeout = Some((IDLE).into());
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.expect("dialer runtime");
	let (cluster, running) = runtime
		.spawn(async move {
			let cluster = new_cluster(config).expect("cluster").with_connect(client);
			let started = cluster.clone().start().await.expect("start");
			(cluster, tokio::spawn(crate::task::boxed(started.run())))
		})
		.await
		.expect("dialer task");

	let conn = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("dial timeout")
		.expect("incoming")
		.accept()
		.expect("accept")
		.await
		.expect("handshake");
	cluster
		.shared
		.critical
		.fail(anyhow::anyhow!("injected critical failure"));
	let result = kio::clock::timeout(TIMEOUT, running)
		.await
		.expect("run returns on a critical failure")
		.expect("run task");
	assert!(result.is_err(), "a critical failure fails run");
	runtime.shutdown_background();

	let err = kio::clock::timeout(TIMEOUT, conn.closed())
		.await
		.expect("the peer heard no close before its idle timeout");
	match err {
		driver::connection::Error::ApplicationClosed(close) => assert_eq!(close.reason, "client shutdown"),
		other => panic!("the link ended with {other:?}, not the shutdown close"),
	}
}

/// A client whose close fails is logged with the peer it dialed.
#[tokio::test]
async fn a_failed_client_close_names_its_peer() {
	let logs = crate::connection::logs::Logs::default();
	let _capture = logs.capture();
	let dialers = Dialers::new();
	match &mut *dialers.lock() {
		DialersPhase::Open(state) => state.closing.push(ClientClose {
			peer: PeerKey::canonicalize("https://user:pass@peer.example/?jwt=secret"),
			close: Child::new("broken close", async { panic!("injected") }),
		}),
		DialersPhase::Closing(_) => panic!("closed"),
	}
	dialers.poll_closing(&kio::Waiter::noop());
	let text = logs.text();
	assert!(text.contains("peer=https://peer.example/"), "{text}");
	assert!(!text.contains("secret") && !text.contains("pass"), "{text}");
}

/// A second close awaits the shutdown the first started, and still finishes it
/// when the first caller gives up, so no caller returns while links are open.
#[tokio::test]
async fn concurrent_closes_share_one_shutdown() {
	let dialers = Dialers::new();
	// Stands in for a dropped guard's close, which holds the shutdown open.
	let (background, closed) = tokio::sync::oneshot::channel::<()>();
	match &mut *dialers.lock() {
		DialersPhase::Open(state) => state.closing.push(ClientClose {
			peer: PeerKey::canonicalize("peer.example"),
			close: Child::new("held close", async move {
				let _ = closed.await;
			}),
		}),
		DialersPhase::Closing(_) => panic!("closed"),
	}
	let first = tokio::spawn(crate::task::boxed({
		let dialers = dialers.clone();
		async move { dialers.close().await }
	}));
	while matches!(*dialers.lock(), DialersPhase::Open(_)) {
		tokio::task::yield_now().await;
	}

	let mut second = std::pin::pin!(dialers.close());
	assert!(
		futures_util::poll!(second.as_mut()).is_pending(),
		"a second close returned before the shutdown finished"
	);
	first.abort();
	let _ = first.await;
	drop(background);
	kio::clock::timeout(std::time::Duration::from_secs(5), second)
		.await
		.expect("the second close finishes the shutdown");
}

/// A LAN dial owns its client, so closing the cluster closes that too: the peer
/// drops the dialer's routes at once, though the dialing runtime stops right
/// after, as a process exit would. Both idle timeouts are far past the wait.
#[tokio::test]
async fn closing_a_cluster_closes_its_lan_dials() {
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
	const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
	moq_tokio::crypto::install_default();
	let mut client = moq_tokio::client::Config::default();
	client.quic.idle_timeout = Some((IDLE).into());

	let node = new_cluster(Config::default()).expect("node cluster");
	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tls.generate = vec!["moq-cluster-lan".to_string()];
	let server = listen.init(client.quic.clone()).expect("bind");
	let port = server.local_addr().expect("local addr").port();
	let fp = server
		.certificates()
		.fingerprints()
		.into_iter()
		.next()
		.expect("generated fingerprint");
	let listener = server.listen().await.expect("listen");
	node.set_lan_credential("listener-proof");
	let accept = node.clone();
	tokio::spawn(crate::task::boxed(async move {
		let mut listener = listener;
		while let Ok(request) = listener.accept().await {
			let conn = crate::Connection::new(request, accept.clone(), crate::auth::Auth::refuse("test"));
			tokio::spawn(crate::task::boxed(conn.run()));
		}
	}));

	let url: Url = format!("moqt://127.0.0.1:{port}{CLUSTER_PATH}/listener-proof")
		.parse()
		.expect("url");
	let target = DialTarget {
		key: PeerKey::canonicalize(&format!("moqt://127.0.0.1:{port}/")),
		url: url.clone(),
		urls: vec![url],
		cost: None,
		fingerprint: Some(fp),
		lan: true,
		upstream: false,
		priority: Default::default(),
		scope: PeerScope::default(),
		token: None,
	};
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.expect("dialer runtime");
	let (dialer, broadcast) = runtime
		.spawn(async move {
			let dialer = new_cluster(Config::default())
				.expect("dialer cluster")
				.with_connect(client);
			let broadcast = dialer
				.origin
				.route("from-dialer", moq_net::origin::RouteOptions::default())
				.expect("create");
			let dial = dialer.shared.nodes.dial(&target.key);
			let credential = Credential::new(fixed(&target), &no_token());
			tokio::spawn(crate::task::boxed(dialer.clone().supervise_remote(credential, dial)));
			(dialer, broadcast)
		})
		.await
		.expect("dialer task");

	let mut announced = node.origin.consume().routes();
	loop {
		let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("timed out waiting for from-dialer")
			.expect("origin closed");
		if update.prefix.as_str() == "from-dialer" && active {
			break;
		}
	}

	runtime.spawn(async move { dialer.close().await }).await.expect("close");
	runtime.shutdown_background();
	// Held throughout: dropping it would unannounce over a live link instead.
	let _broadcast = broadcast;

	loop {
		let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("the peer kept the dialer's route past the close")
			.expect("origin closed");
		if update.prefix.as_str() == "from-dialer" && !active {
			break;
		}
	}
}

/// An upstream grant's session is a peer that never reads another upstream's
/// routes: two accepted cores never transit through this relay.
#[tokio::test]
async fn upstream_grant_hides_other_upstreams() {
	let cluster = new_cluster(Config::default()).expect("cluster");
	let all = moq_net::Prefixes::all();

	let client = auth::Granted::new("/", &moq_auth::Grant::new(all.clone(), all.clone())).unwrap();
	let mut grant = moq_auth::Grant::new(all.clone(), all);
	grant.link = Some(moq_auth::Link::Peer);
	let peer = auth::Granted::new("/", &grant).unwrap();
	grant.link = Some(moq_auth::Link::Upstream);
	let core = auth::Granted::new("/", &grant).unwrap();

	let _ingest = cluster
		.publisher(&client)
		.expect("client")
		.route("ingest", Default::default());
	let _mesh = cluster
		.publisher(&peer)
		.expect("peer")
		.route("mesh", Default::default());
	let _core = cluster
		.publisher(&core)
		.expect("core")
		.route("core", Default::default());

	let mut everyone = cluster.subscriber(&client).expect("client").consume().routes();
	let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut everyone))
		.map(|announce| announce.prefix.to_string())
		.collect::<Vec<_>>();
	prefixes.sort();
	assert_eq!(prefixes, ["core", "ingest", "mesh"]);
	// Only the client's route entered the cluster here.
	let mut local = cluster.origin.consume().local().routes();
	assert_eq!(
		try_next_announced(&mut local).expect("ingest").prefix.as_str(),
		"ingest"
	);
	assert!(try_next_announced(&mut local).is_none());

	let mut toward_core = cluster.subscriber(&core).expect("core").consume().routes();
	let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut toward_core))
		.map(|announce| announce.prefix.to_string())
		.collect::<Vec<_>>();
	prefixes.sort();
	assert_eq!(prefixes, ["ingest", "mesh"]);
}

/// A link from `peer_link` reads hidden routes and marks the routes it learns as
/// a peer's, so an upstream link is never offered another upstream's.
#[tokio::test]
async fn a_peer_link_runs_as_a_peer_grant() {
	let mut options = Options::new(Config::default());
	options.peer.announces = 7;
	let cluster = Cluster::spawn(options).expect("cluster");
	let all = moq_net::Prefixes::all();
	let client = auth::Granted::new("/", &moq_auth::Grant::new(all.clone(), all)).unwrap();

	let _hidden = cluster
		.publisher(&client)
		.expect("client")
		.route(".hidden", Default::default());
	let peer = cluster.peer_link(moq_auth::Link::Peer);
	let _mesh = peer.subscriber.route("mesh", Default::default());
	let core = cluster.peer_link(moq_auth::Link::Upstream);
	let _core = core.subscriber.route("core", Default::default());
	let other = cluster.peer_link(moq_auth::Link::Upstream);
	assert_eq!(other.limits.announces, 7, "the peer limits");

	let prefixes = |link: PeerLink| {
		let mut routes = link.publisher().routes();
		let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut routes))
			.map(|announce| announce.prefix.to_string())
			.collect::<Vec<_>>();
		prefixes.sort();
		prefixes
	};
	assert_eq!(prefixes(peer), [".hidden", "core", "mesh"]);
	assert_eq!(prefixes(other), [".hidden", "mesh"]);
}
