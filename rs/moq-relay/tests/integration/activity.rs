//! A passive observer of real QUIC sessions sharing one admission root.

use std::time::Duration;

use futures_util::FutureExt;
use moq_auth::{Grant, Prefixes, Role, lease};
use moq_net::{Path, origin, track};
use moq_relay::{Config, Relay, auth::Admissions, session::activity};

use crate::{client, timed};

#[test]
fn registry_handles_remain_unwind_safe() {
	fn check<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	check::<moq_relay::session::Registry>();
	check::<moq_relay::session::Registration>();
	check::<activity::Handle>();
}

async fn until(handle: &mut activity::Handle, done: impl Fn(&activity::Snapshot) -> bool) -> activity::Snapshot {
	loop {
		let snapshot = handle.snapshot();
		if done(&snapshot) {
			return snapshot;
		}
		assert!(handle.changed().await, "origin closed");
	}
}

struct Client {
	id: activity::Id,
	origin: origin::Producer,
	lease: lease::Producer,
	connection: moq_tokio::Connection,
}

impl Client {
	async fn connect(
		url: &url::Url,
		admissions: &mut Admissions,
		handle: &mut activity::Handle,
		role: Role,
		link: Option<moq_auth::Link>,
	) -> Self {
		let before = handle.snapshot();
		let origin = moq_tokio::origin::spawn();
		let dial = match role {
			Role::Publisher => client().with_publisher(&origin),
			Role::Subscriber => client().with_subscriber(origin.clone()),
			_ => unreachable!(),
		};
		let mut grant = Grant::new(Prefixes::all(), Prefixes::all());
		grant.root = Some("room".into());
		grant.link = link;
		let (lease, consumer) = lease::Producer::new(grant);
		let (connection, ()) = tokio::join!(dial.connect(url.clone()), async {
			let admission = admissions.next().await.unwrap();
			assert_eq!(admission.request.role, Some(role));
			assert_eq!(handle.snapshot().connections.len(), before.connections.len());
			admission.grant(consumer);
		});
		let connection = connection.unwrap();
		let snapshot = until(handle, |s| s.connections.len() > before.connections.len()).await;
		let row = snapshot
			.connections
			.iter()
			.find(|row| !before.connections.iter().any(|old| old.id == row.id))
			.unwrap();
		assert_eq!(row.role, Some(role));
		assert_eq!(row.link, link);
		assert_eq!(row.root.as_str(), "room");
		Self {
			id: row.id,
			origin,
			lease,
			connection,
		}
	}

	fn row<'a>(&self, snapshot: &'a activity::Snapshot) -> &'a activity::Connection {
		snapshot.connections.iter().find(|row| row.id == self.id).unwrap()
	}

	async fn listen(&self, path: &str) -> track::Subscriber {
		let broadcast = self
			.origin
			.consume()
			.follow(path, None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		broadcast.track("audio").unwrap().subscribe(None).await.unwrap()
	}

	fn publish(&self, path: &str, cost: u64) -> (origin::Route, track::Producer) {
		let route = self
			.origin
			.route(path, origin::RouteOptions::default().with_cost(cost))
			.unwrap();
		let audio = route.broadcast().create_track("audio", timed()).unwrap();
		(route, audio)
	}
}

fn reading(snapshot: &activity::Snapshot, id: activity::Id, path: &str) -> bool {
	snapshot
		.connections
		.iter()
		.any(|row| row.id == id && matches!(row.streams.as_slice(), [stream] if stream.path.as_str() == path))
}

#[tokio::test]
async fn four_clients_swap_reads_and_replace_a_source() {
	kio::clock::host_time();
	kio::clock::timeout(Duration::from_secs(15), Box::pin(scenario(true)))
		.await
		.expect("QUIC activity");
}

#[tokio::test]
async fn activity_without_metering() {
	kio::clock::host_time();
	kio::clock::timeout(Duration::from_secs(15), Box::pin(scenario(false)))
		.await
		.expect("unmetered QUIC activity");
}

async fn scenario(metered: bool) {
	moq_tokio::crypto::install_default();
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	// On this test's one thread, so a stats sample polled once is still unanswered.
	config.runtime.workers = moq_relay::runtime::Workers::Shared;
	let mut relay = Relay::builder(config);
	if metered {
		let config = moq_net::stats::Config::new().with_tracks(true);
		relay = relay.with_stats(moq_net::stats::Registry::new(config));
	}
	let mut relay = relay.load().await.unwrap().with_signals(false);
	let url = format!("moql://{}/alias", relay.quic_addr().unwrap()).parse().unwrap();
	let mut handle = relay.activity();
	let mut slow = handle.clone();
	let mut admissions = relay.admissions().unwrap();
	let shutdown = relay.shutdown_trigger().clone();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();

	let a = Client::connect(&url, &mut admissions, &mut handle, Role::Publisher, None).await;
	let b = Client::connect(&url, &mut admissions, &mut handle, Role::Publisher, None).await;
	let x = Client::connect(&url, &mut admissions, &mut handle, Role::Subscriber, None).await;
	let y = Client::connect(&url, &mut admissions, &mut handle, Role::Subscriber, None).await;
	let before = handle.snapshot();
	assert_eq!(before.connections.len(), 4);
	assert!(
		before
			.connections
			.iter()
			.all(|c| c.streams.is_empty() && before.publications(c.id).count() == 0)
	);

	let (first, audio) = a.publish("one", 0);
	let (_second, _audio) = b.publish("two", 0);
	let published = until(&mut handle, |s| {
		s.publications(a.id).count() == 1 && s.publications(b.id).count() == 1
	})
	.await;
	let original = published.publications(a.id).next().unwrap();
	assert_eq!(original.prefix.as_str(), "room/one");
	assert_eq!(original.identity, first.identity());
	let path = Path::new("room/one").unwrap();
	assert_eq!(handle.routes(&path).selected.as_ref(), Some(original));
	assert!(audio.subscription().is_none());
	assert!(slow.changed().await);
	assert_eq!(slow.snapshot().connections.len(), 4);
	assert!(slow.changed().now_or_never().is_none());

	// A datagram reader contributes demand even without a stream subscription.
	let _packets = first
		.broadcast()
		.create_datagrams("packets", moq_net::datagram::Info::default())
		.unwrap();
	let remote = x
		.origin
		.consume()
		.follow("one", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut packets = remote.datagrams("packets").unwrap();
	packets.set_priority(3);
	packets.info().await.unwrap();
	let packets_snapshot = until(&mut handle, |s| reading(s, x.id, "room/one")).await;
	let reader = x.row(&packets_snapshot);
	assert_eq!(reader.streams[0].incarnation.as_ref(), Some(&original.incarnation));
	drop((packets, remote));
	until(&mut handle, |s| s.connections.iter().all(|c| c.streams.is_empty())).await;

	let (one, two) = tokio::join!(x.listen("one"), y.listen("two"));
	until(&mut handle, |s| {
		reading(s, x.id, "room/one") && reading(s, y.id, "room/two")
	})
	.await;
	let sample = handle.stats(x.id).await.unwrap();
	assert!(sample.bytes_sent.unwrap() > 0);
	assert!(handle.stats(x.id).await.unwrap().at > sample.at);

	let scoped = handle.snapshot_prefix(&path);
	assert!(reading(&scoped, y.id, "room/two"));
	assert_eq!(scoped.routes, std::slice::from_ref(original));
	let (swapped_x, swapped_y) = tokio::join!(x.listen("two"), y.listen("one"));
	drop((one, two));
	until(&mut handle, |s| {
		reading(s, x.id, "room/two") && reading(s, y.id, "room/one")
	})
	.await;
	x.lease.update({
		let mut grant = Grant::new(Prefixes::new(), "two".parse::<moq_auth::Prefix>().unwrap());
		grant.root = Some("room".into());
		grant
	});
	until(&mut handle, |s| {
		s.connections
			.iter()
			.any(|c| c.id == x.id && !c.grant.subscribe.matches("one") && c.grant.subscribe.matches("two"))
	})
	.await;

	let scoped = handle.snapshot_prefix(&path);
	let narrowed = x.row(&scoped);
	assert!(!narrowed.grant.subscribe.matches("one"));
	assert!(narrowed.grant.subscribe.matches("two"));
	assert!(reading(&scoped, x.id, "room/two"));

	let (standby, spare_audio) = b.publish("one", 100);
	until(&mut handle, |s| s.publications(b.id).count() == 2).await;
	let candidates = handle.routes(&path);
	assert_eq!(candidates.selected.as_ref(), Some(original));
	let [spare] = candidates.standby.as_slice() else {
		panic!("one standby")
	};
	assert_eq!(spare.connection, Some(b.id));
	assert_eq!(spare.identity, standby.identity());
	assert_ne!(spare.incarnation, original.incarnation);
	assert_ne!(spare.id, original.id);
	// Reprice without withdrawing. The old reader stays on the original stream.
	let mut follow = y.origin.consume().follow("one", None).unwrap();
	assert_eq!(
		follow.available().await.unwrap().unwrap().info().identity.as_ref(),
		Some(&original.identity)
	);
	first.set_cost(200).unwrap();
	let winner = follow.available().await.unwrap().unwrap();
	assert_eq!(winner.info().identity.as_ref(), Some(&spare.identity));
	assert_eq!(handle.routes(&path).selected.as_ref(), Some(spare));
	let scoped = handle.snapshot_prefix(&path);
	let held = &y.row(&scoped).streams;
	assert_eq!(held.len(), 1);
	assert_eq!(held[0].incarnation.as_ref(), Some(&original.incarnation));
	assert!(spare_audio.subscription().is_none());

	let fresh = winner.track("audio").unwrap().subscribe(None).await.unwrap();
	let both = until(&mut handle, |s| y.row(s).streams.len() == 2).await;
	let active = &y.row(&both).streams;
	assert!(active.contains(&held[0]));
	assert!(
		active
			.iter()
			.any(|stream| stream.path == path && stream.incarnation.as_ref() == Some(&spare.incarnation))
	);
	#[expect(deprecated, reason = "the legacy view deduplicates paths across incarnations")]
	let paths = &y.row(&both).subscriptions;
	assert_eq!(paths, std::slice::from_ref(&path));
	drop(fresh);
	until(&mut handle, |s| &y.row(s).streams == held).await;
	drop((follow, winner));
	first.withdraw();
	let replaced = until(&mut handle, |s| {
		s.publications(a.id).count() == 0 && s.publications(b.id).any(|r| r.id == spare.id)
	})
	.await;
	assert_eq!(replaced.connections.len(), 4);
	assert_eq!(handle.snapshot_prefix(&path).routes, std::slice::from_ref(spare));
	assert_eq!(handle.routes(&path).selected.as_ref(), Some(spare));

	let peer = Client::connect(
		&url,
		&mut admissions,
		&mut handle,
		Role::Publisher,
		Some(moq_auth::Link::Peer),
	)
	.await;
	let (_remote, remote_audio) = peer.publish("remote", 0);
	let linked = until(&mut handle, |s| s.publications(peer.id).count() == 1).await;
	let route = linked.publications(peer.id).next().unwrap();
	assert_eq!(route.link, origin::Link::Peer);
	assert!(route.node.is_some());
	assert_eq!(handle.routes(&route.prefix).selected.as_ref(), Some(route));
	assert_eq!(route.prefix.as_str(), "room/remote");
	assert!(handle.stats(peer.id).await.is_none());
	assert!(remote_audio.subscription().is_none());

	drop((swapped_x, swapped_y));
	// Park one sample, then let the connection disappear before polling it again.
	let observer = handle.clone();
	let mut pending = std::pin::pin!(observer.stats(x.id));
	assert!(futures_util::poll!(&mut pending).is_pending());
	x.connection.close().await.unwrap();
	until(&mut handle, |s| s.connections.iter().all(|c| c.id != x.id)).await;
	assert!(pending.await.is_none());
	assert!(
		handle
			.snapshot_prefix(&path)
			.connections
			.iter()
			.all(|row| row.id != x.id)
	);
	assert!(handle.stats(x.id).await.is_none());
	let new = Client::connect(&url, &mut admissions, &mut handle, Role::Subscriber, None).await;
	assert_ne!(x.id, new.id);
	drop((new, peer, y, a, b));
	until(&mut handle, |s| s.connections.is_empty()).await;
	shutdown.start();
	running.await.unwrap().unwrap();
	handle.snapshot();
	assert!(!handle.changed().await);
}

/// A custom listener can negotiate and start a session before handing it to
/// supervise, with neither a stats context nor a distinct node per connection.
#[tokio::test]
async fn directly_supervised_publishers_sharing_a_node() {
	let _clock = crate::manual();
	moq_tokio::crypto::install_default();
	let mut config = Config::default();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	let mut relay = Relay::load(config).await.unwrap().with_signals(false);
	let mut handle = relay.activity();
	let mut admissions = relay.admissions().unwrap();
	let node = moq_net::NodeId::random();
	let mut live = Vec::new();
	for path in ["one", "two"] {
		let request = relay.auth().request(moq_auth::Transport::Tcp, "/room");
		let (grant, consumer) = lease::Producer::new(Grant::new(Prefixes::all(), Prefixes::all()));
		let (lease, ()) = tokio::join!(relay.auth().admit(request.clone()), async {
			admissions.next().await.unwrap().grant(consumer);
		});
		let lease = lease.unwrap();
		let registration = relay.sessions().register(request);
		let serving = relay.shutdown().serve();
		let source = moq_tokio::origin::spawn();
		let route = source.route(path, origin::RouteOptions::default()).unwrap();
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(crate::memory::newest().alpn().to_string());
		let (client, server) = moq_net::transport::memory::pair(config);
		let now = moq_net::clock::Instant::now();
		let dial = moq_net::Client::new().with_publisher(&source);
		let accept = moq_net::Server::new().with_subscriber(relay.cluster().publisher(lease.granted()).unwrap());
		let dialing = async {
			let (client, driver) = dial.connect(now, client).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			client
		};
		let (client, server) = tokio::join!(dialing, async {
			accept
				.handshake(now, server)
				.await
				.unwrap()
				.with_peer_node(node)
				.ok()
				.await
		});
		let (server, driver) = server.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		let before = until(&mut handle, |s| s.routes.iter().any(|r| r.identity == route.identity())).await;
		let task = tokio::spawn(moq_relay::supervise(server, lease, serving, Some(registration)));
		let snapshot = handle.snapshot();
		let connection = snapshot
			.connections
			.iter()
			.find(|c| !before.connections.iter().any(|old| old.id == c.id))
			.unwrap();
		let publication = snapshot.publications(connection.id).next().unwrap();
		assert!(connection.grant.publish.matches(path));
		assert_eq!(publication.node, Some(node));
		assert_eq!(publication.identity, route.identity());
		live.push((client, source, route, grant, task, connection.id));
	}
	let snapshot = handle.snapshot();
	for (_, _, route, _, _, id) in &live {
		let mut publications = snapshot.publications(*id);
		assert_eq!(publications.next().unwrap().identity, route.identity());
		assert!(publications.next().is_none());
	}
}
