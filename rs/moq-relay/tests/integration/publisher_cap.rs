//! An auth server capping a tenant's concurrent publishers through
//! [`Request::publishing`], against sessions free to publish or only watch.
//!
//! Sessions run in memory on kio's simulator, through the same admission and supervision as a
//! listener's. Whatever a test waits out has settled before the clock moves.

use std::collections::HashSet;
use std::task::Poll;
use std::time::Duration;

use moq_auth::client::{Failure, Server};
use moq_auth::{Client, Event, Grant, Prefixes, Refusal, Request};
use moq_net::{Version, origin};
use moq_relay::{auth, cluster, sim};

use crate::memory;

/// Long enough for every task to settle, on a clock that only moves once they have.
const SETTLE: Duration = Duration::from_millis(1);

const LITE: &str = "moq-lite-07";
const VERSIONS: [&str; 3] = [LITE, "moq-lite-05", "moq-transport-23"];

/// What the server does to a session publishing past the cap.
#[derive(Clone, Copy, PartialEq)]
enum Over {
	Refuse,
	/// Take its publish grant away, leaving it to watch.
	Narrow,
}

#[derive(Default)]
struct Seen {
	log: Vec<Request>,
	/// The sessions holding a place.
	publishing: HashSet<String>,
	/// Whether re-checks wait instead of being answered.
	held: bool,
}

/// One tenant's auth server, holding at most `cap` publishing sessions.
#[derive(Clone)]
struct Tenant {
	cap: usize,
	over: Over,
	link: Option<moq_auth::Link>,
	/// How often it asks for re-checks, past any test's end unless one sets it.
	cadence: Option<Duration>,
	seen: kio::Shared<Seen>,
}

impl Tenant {
	fn new(cap: usize, over: Over) -> Self {
		Self {
			cap,
			over,
			link: None,
			cadence: Some(Duration::from_secs(1 << 18)),
			seen: Default::default(),
		}
	}

	fn grant(&self, publish: Prefixes) -> Grant {
		let mut grant = Grant::new(publish, Prefixes::all());
		grant.link = self.link;
		grant.revalidate = self.cadence;
		grant.expires = self.cadence.map(|_| kio::clock::wall() + Duration::from_secs(1 << 20));
		grant
	}

	/// The `publishing` of every re-check of `id` so far.
	fn asked(&self, id: &str) -> Vec<Option<bool>> {
		let seen = self.seen.read();
		let asked = seen.log.iter().filter(|request| request.id == id);
		asked
			.filter(|request| matches!(request.event, Event::Revalidate { .. }))
			.map(|request| request.publishing)
			.collect()
	}

	/// How the server heard `id` end, once it does.
	async fn end(&self, id: &str) -> Request {
		let is_end = |request: &&Request| request.id == id && matches!(request.event, Event::End { .. });
		let seen = self
			.seen
			.wait(|seen| match seen.log.iter().any(|request| is_end(&request)) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
		seen.await.log.iter().find(is_end).cloned().unwrap()
	}

	fn hold(&self, held: bool) {
		self.seen.lock().held = held;
	}

	fn publishers(&self) -> usize {
		self.seen.read().publishing.len()
	}
}

impl Server for Tenant {
	async fn request(&self, request: &Request) -> Result<Grant, Failure> {
		self.seen.lock().log.push(request.clone());
		if !matches!(request.event, Event::Revalidate { .. }) {
			return Ok(self.grant(Prefixes::all()));
		}
		let mut seen = self
			.seen
			.wait(|seen| if seen.held { Poll::Pending } else { Poll::Ready(()) })
			.await;
		seen.publishing.remove(&request.id);
		// Judged on what the other sessions hold whichever way this one went, so a session
		// narrowed for being over the cap stays narrowed after it stops for that.
		let full = seen.publishing.len() >= self.cap;
		if request.publishing == Some(true) && !full {
			seen.publishing.insert(request.id.clone());
		}
		match full {
			false => Ok(self.grant(Prefixes::all())),
			true if self.over == Over::Narrow => Ok(self.grant(Prefixes::new())),
			true if request.publishing == Some(true) => Err(Refusal::default().into()),
			true => Ok(self.grant(Prefixes::all())),
		}
	}

	async fn end(&self, request: &Request) -> moq_auth::Result<()> {
		let mut seen = self.seen.lock();
		seen.publishing.remove(&request.id);
		seen.log.push(request.clone());
		Ok(())
	}
}

struct Relay {
	cluster: cluster::Cluster,
	auth: auth::Auth,
	version: Version,
}

impl Relay {
	/// A relay asking `tenant` about every session.
	fn new(version: &str, tenant: &Tenant) -> Self {
		let (auth, mut admissions) = auth::Auth::embedded("relay");
		let client = Client::with_transport(tenant.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(admission) = admissions.next().await {
				let lease = client.connect(admission.request.clone()).await.unwrap();
				admission.grant(lease);
			}
		}));
		Self {
			cluster: memory::cluster(),
			auth,
			version: version.parse().unwrap(),
		}
	}

	/// Connect a client free to publish and to watch, known by the id `tenant` last admitted.
	async fn connect(&self, tenant: &Tenant) -> Peer {
		let peer = Peer::connect(self).await;
		let id = tenant
			.seen
			.read()
			.log
			.iter()
			.rev()
			.find(|request| request.event == Event::Connect)
			.unwrap()
			.id
			.clone();
		Peer { id, ..peer }
	}

	/// Whether the relay serves a broadcast at `path`.
	async fn serves(&self, path: &str) -> bool {
		settle().await;
		self.cluster.origin.consume().request(path, None).await.is_ok()
	}
}

struct Peer {
	id: String,
	session: moq_net::Session,
	published: origin::Producer,
	watched: origin::Producer,
}

impl Peer {
	async fn connect(relay: &Relay) -> Self {
		let (published, watched) = (sim::origin(), sim::origin());
		let client = moq_net::Client::new()
			.with_publisher(published.consume())
			.with_subscriber(watched.clone());
		let session = memory::connect(client, relay.version, &relay.cluster, &relay.auth).await;
		settle().await;
		Self {
			id: String::new(),
			session: session.expect("admitted"),
			published,
			watched,
		}
	}

	async fn publish(&self, path: &str) -> origin::Route {
		let route = self.published.route(path, Default::default()).unwrap();
		settle().await;
		route
	}

	async fn watch(&self, path: &str) {
		let broadcast = self.watched.consume().request(path, None).await;
		broadcast.expect("a watcher reaches what the relay serves");
	}

	fn is_open(&self) -> bool {
		self.session.poll_closed(&kio::Waiter::noop()).is_pending()
	}
}

async fn settle() {
	kio::clock::sleep(SETTLE).await;
}

/// The decider hears of a session's first broadcast and its last, and of none in between.
#[kio::test]
async fn only_the_first_and_last_broadcast_recheck() {
	for version in VERSIONS {
		let tenant = Tenant::new(1, Over::Refuse);
		let relay = Relay::new(version, &tenant);
		let publisher = relay.connect(&tenant).await;
		assert_eq!(tenant.asked(&publisher.id), [], "{version}: idle");

		let first = publisher.publish("one").await;
		assert_eq!(tenant.asked(&publisher.id), [Some(true)], "{version}");
		let second = publisher.publish("two").await;
		drop(first);
		settle().await;
		assert!(relay.serves("two").await, "{version}");
		assert_eq!(tenant.asked(&publisher.id), [Some(true)], "{version}: still publishing");

		drop(second);
		settle().await;
		assert_eq!(tenant.asked(&publisher.id), [Some(true), Some(false)], "{version}");
		assert_eq!(tenant.publishers(), 0, "{version}");
		assert!(publisher.is_open(), "{version}");
	}
}

/// A session that may publish but only watches never counts, however full the tenant is.
#[kio::test]
async fn watching_never_asks() {
	for version in VERSIONS {
		let tenant = Tenant::new(1, Over::Refuse);
		let relay = Relay::new(version, &tenant);
		let publisher = relay.connect(&tenant).await;
		let _live = publisher.publish("live").await;

		let viewer = relay.connect(&tenant).await;
		viewer.watch("live").await;
		kio::clock::sleep(Duration::from_secs(60)).await;
		assert_eq!(tenant.asked(&viewer.id), [], "{version}");
		assert_eq!(tenant.publishers(), 1, "{version}");

		viewer.session.abort(moq_net::SessionError::Cancel.into());
		assert_eq!(tenant.end(&viewer.id).await.publishing, None, "{version}");
	}
}

/// A session publishing past the cap is refused, and the place frees once its holder stops.
#[kio::test]
async fn a_publisher_past_the_cap_is_refused() {
	for version in VERSIONS {
		let tenant = Tenant::new(1, Over::Refuse);
		let relay = Relay::new(version, &tenant);
		let (first, second, third) = (
			relay.connect(&tenant).await,
			relay.connect(&tenant).await,
			relay.connect(&tenant).await,
		);
		let live = first.publish("one").await;

		let _refused = second.publish("two").await;
		assert!(!second.is_open(), "{version}: published past the cap");
		let end = tenant.end(&second.id).await;
		let Event::End { reason, .. } = end.event else {
			unreachable!()
		};
		assert_eq!(reason, moq_auth::lease::Reason::Refused, "{version}");
		assert!(first.is_open() && third.is_open(), "{version}: only the one over ends");

		drop(live);
		settle().await;
		let _live = third.publish("three").await;
		assert!(relay.serves("three").await, "{version}: the place was freed");
		assert!(third.is_open(), "{version}");
	}
}

/// A session narrowed at the cap keeps watching without publishing, and asks no more until the
/// place frees: withdrawing what it announced is itself a change, but the answer stands.
#[kio::test]
async fn a_publisher_past_the_cap_is_narrowed() {
	let mut tenant = Tenant::new(1, Over::Narrow);
	tenant.cadence = Some(Duration::from_secs(60));
	let relay = Relay::new(LITE, &tenant);
	let (first, second) = (relay.connect(&tenant).await, relay.connect(&tenant).await);
	let live = first.publish("one").await;

	let _waiting = second.publish("two").await;
	assert!(!relay.serves("two").await, "published past the cap");
	second.watch("one").await;
	kio::clock::sleep(Duration::from_secs(30)).await;
	assert_eq!(tenant.asked(&second.id), [Some(true), Some(false)]);
	assert_eq!(tenant.publishers(), 1);

	drop(live);
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert!(relay.serves("two").await, "the next cadence grants the freed place");
	assert_eq!(tenant.asked(&second.id).last(), Some(&Some(true)));
	assert!(first.is_open() && second.is_open());
}

/// A session that closes while publishing says so on its end, which frees its place.
#[kio::test]
async fn closing_while_publishing_frees_the_place() {
	for version in VERSIONS {
		let tenant = Tenant::new(1, Over::Refuse);
		let relay = Relay::new(version, &tenant);
		let publisher = relay.connect(&tenant).await;
		let _live = publisher.publish("one").await;
		assert_eq!(tenant.publishers(), 1, "{version}");

		publisher.session.abort(moq_net::SessionError::Cancel.into());
		assert_eq!(tenant.end(&publisher.id).await.publishing, Some(true), "{version}");
		assert_eq!(
			tenant.asked(&publisher.id),
			[Some(true)],
			"{version}: nothing races the end"
		);
		assert_eq!(tenant.publishers(), 0, "{version}");
	}
}

/// However often a session starts and stops, it has one re-check in flight, and one more once
/// that is answered if it ended up elsewhere.
#[kio::test]
async fn flapping_has_one_recheck_in_flight() {
	for version in VERSIONS {
		for stays in [true, false] {
			let tenant = Tenant::new(1, Over::Refuse);
			let relay = Relay::new(version, &tenant);
			let hostile = relay.connect(&tenant).await;
			tenant.hold(true);
			for flap in 0..100 {
				drop(hostile.publish(&format!("flap{flap}")).await);
				settle().await;
			}
			let live = hostile.publish("live").await;
			let live = stays.then_some(live);
			settle().await;
			assert_eq!(tenant.asked(&hostile.id), [Some(true)], "{version}");

			tenant.hold(false);
			kio::clock::sleep(Duration::from_secs(60)).await;
			let expected: &[_] = match stays {
				true => &[Some(true)],
				false => &[Some(true), Some(false)],
			};
			assert_eq!(tenant.asked(&hostile.id), expected, "{version}");
			assert_eq!(tenant.publishers(), usize::from(stays), "{version}");
			assert!(hostile.is_open(), "{version}");
			drop(live);
		}
	}
}

/// A cluster link forwards what other sessions publish, so it is never asked about.
#[kio::test]
async fn a_cluster_link_is_not_a_publisher() {
	for link in [moq_auth::Link::Peer, moq_auth::Link::Upstream] {
		let mut tenant = Tenant::new(0, Over::Refuse);
		tenant.link = Some(link);
		let relay = Relay::new(LITE, &tenant);
		let peer = relay.connect(&tenant).await;
		let _live = peer.publish("live").await;
		assert!(relay.serves("live").await);
		assert_eq!(tenant.asked(&peer.id), [], "{link:?}");
		assert!(peer.is_open());
	}
}

/// A server whose grants never ask for re-checks gets none, only the state on the `end`.
#[kio::test]
async fn a_grant_without_a_cadence_is_left_alone() {
	let mut tenant = Tenant::new(0, Over::Refuse);
	tenant.cadence = None;
	let relay = Relay::new(LITE, &tenant);
	let publisher = relay.connect(&tenant).await;
	let _live = publisher.publish("live").await;
	assert!(relay.serves("live").await);
	assert_eq!(tenant.asked(&publisher.id), []);
	assert!(publisher.is_open());
	publisher.session.abort(moq_net::SessionError::Cancel.into());
	assert_eq!(tenant.end(&publisher.id).await.publishing, Some(true));
}

/// An embedder deciding in process reads the same state from the lease it holds.
#[kio::test]
async fn an_embedder_hears_it_from_the_lease() {
	let (auth, mut admissions) = auth::Auth::embedded("relay");
	let all = Prefixes::all;
	let (owner, consumer) = moq_auth::lease::Producer::new(Grant::new(all(), all()));
	let relay = Relay {
		cluster: memory::cluster(),
		auth,
		version: LITE.parse().unwrap(),
	};
	let admit = async { admissions.next().await.unwrap().grant(consumer) };
	let (publisher, ()) = futures_util::join!(Peer::connect(&relay), admit);

	let live = publisher.publish("live").await;
	assert!(owner.publishing_changed().await);
	drop(live);
	assert!(!owner.publishing_changed().await);

	let _live = publisher.publish("again").await;
	assert!(owner.publishing_changed().await);
	owner.revoke(moq_auth::lease::Reason::Refused);
	settle().await;
	assert!(!publisher.is_open());
}

/// An endpoint answering its own SETUP, as `moq --listen` does, reports what it accepts too.
#[kio::test]
async fn an_endpoint_that_scopes_its_own_sessions_asks_too() {
	let tenant = Tenant::new(1, Over::Refuse);
	let relay = Relay::new(LITE, &tenant);
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(relay.version.alpn().to_string());
	let (client_link, relay_link) = moq_net::transport::memory::pair(config);
	let (cluster, auth, version) = (relay.cluster.clone(), relay.auth.clone(), relay.version);
	drop(kio::clock::sim::spawn(async move {
		let server = moq_net::Server::new().with_versions(version.into());
		let handshake = server.handshake(moq_net::clock::Instant::now(), relay_link);
		let handshake = handshake.await.unwrap();
		let request = Request::new("relay", moq_auth::Transport::Quic, "/");
		let stats = moq_net::stats::Registry::disabled()
			.tier(Default::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::empty()));
		let mut lease = auth.admit(request).await.unwrap().with_stats(stats.clone());
		let serves = moq_net::auth::Grant::default()
			.with_publish(Prefixes::all())
			.with_subscribe(Prefixes::all());
		let (publish, subscribe) = cluster.scope_within(&mut lease, &handshake.auth(), serves);
		let handshake = handshake
			.with_stats(stats)
			.with_publisher(publish.unwrap())
			.with_subscriber(subscribe.unwrap());
		let (session, driver) = handshake.ok().await.unwrap();
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		let serving = moq_relay::shutdown::Observer::disabled().serve();
		let _ = moq_relay::supervise(session, lease, serving, None).await;
	}));

	let published = sim::origin();
	let client = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(published.consume());
	let connected = client.connect(moq_net::clock::Instant::now(), client_link).await;
	let (session, driver) = connected.unwrap();
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	settle().await;
	let id = tenant.seen.read().log[0].id.clone();
	assert_eq!(tenant.asked(&id), []);

	let _live = published.route("live", Default::default()).unwrap();
	assert!(relay.serves("live").await);
	assert_eq!(tenant.asked(&id), [Some(true)]);
	session.abort(moq_net::SessionError::Cancel.into());
	assert_eq!(tenant.end(&id).await.publishing, Some(true));
}
