//! A relay [`Connection`] over moq-net's in-memory transport, on kio's simulator.
//!
//! No traffic over sockets and no Tokio: every task runs on [`kio::clock::sim`], whose clock only
//! advances once every message in flight has landed, so a test never waits on the host. A
//! network of named relays is [`moq_relay::sim::Net`].

#[cfg(feature = "test-support")]
use moq_net::transport::memory;

#[cfg(feature = "test-support")]
use moq_relay::{Accepted, Connection, auth, cluster};

/// The version a test speaks unless it pins one: the newest the relay offers.
pub fn newest() -> moq_net::Version {
	moq_net::ALPNS[0].parse().expect("a known ALPN")
}

/// Dial a relay serving `cluster` through `auth` over a fresh in-memory link, as
/// `client` speaking `version`.
///
/// The relay's half runs as [`Connection::run`] on its own simulator task, reported
/// to the decider as QUIC. Lite 05+ answers SETUP before the verdict, so a refused session
/// may connect and then close.
#[cfg(feature = "test-support")]
pub async fn connect(
	client: moq_net::Client,
	version: moq_net::Version,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
) -> Result<moq_net::Session, moq_net::Error> {
	connect_as(client, version, cluster, auth, moq_auth::Transport::Quic, None).await
}

/// [`connect`], reported to the decider as arriving over `transport`, whose handshake
/// verified the peer as `identity`.
#[cfg(feature = "test-support")]
pub async fn connect_as(
	client: moq_net::Client,
	version: moq_net::Version,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
	transport: moq_auth::Transport,
	identity: Option<String>,
) -> Result<moq_net::Session, moq_net::Error> {
	let config = memory::Config::default();
	let (session, driver) = dial(client, version, config, cluster, auth, transport, identity).await?;
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	Ok(session)
}

/// [`connect`] over a link with `config`, returning the client's driver for the caller to run.
#[cfg(feature = "test-support")]
pub async fn connect_over(
	client: moq_net::Client,
	version: moq_net::Version,
	config: memory::Config,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
) -> Result<(moq_net::Session, moq_net::Driver), moq_net::Error> {
	dial(client, version, config, cluster, auth, moq_auth::Transport::Quic, None).await
}

#[cfg(feature = "test-support")]
async fn dial(
	client: moq_net::Client,
	version: moq_net::Version,
	mut config: memory::Config,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
	transport: moq_auth::Transport,
	identity: Option<String>,
) -> Result<(moq_net::Session, moq_net::Driver), moq_net::Error> {
	config.protocol = Some(version.alpn().to_string());
	let (client_link, relay_link) = memory::pair(config);

	let (cluster, auth) = (cluster.clone(), auth.clone());
	drop(kio::clock::sim::spawn(async move {
		let server = moq_net::Server::new().with_versions(version.into());
		let Ok(handshake) = server.handshake(moq_net::clock::Instant::now(), relay_link).await else {
			return;
		};
		let request = Accepted::new(handshake, transport);
		let request = match identity {
			Some(identity) => request.with_identity(identity),
			None => request,
		};
		Connection::accepted(request, cluster, auth).run().await;
	}));

	client
		.with_versions(version.into())
		.connect(moq_net::clock::Instant::now(), client_link)
		.await
}

/// An `Auth` granting everything under `public`, `public_publish`, and
/// `public_subscribe` to anyone, as the `[auth]` config does.
#[cfg(feature = "test-support")]
pub fn public(public: &[&str], publish: &[&str], subscribe: &[&str]) -> auth::Auth {
	let prefixes = |texts: &[&str]| texts.iter().map(|text| text.parse().expect("prefix")).collect();
	let mut config = auth::Config::default();
	config.public = prefixes(public);
	config.public_publish = prefixes(publish);
	config.public_subscribe = prefixes(subscribe);
	config
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init")
}

/// A standalone cluster with default options, driven on the simulator.
#[cfg(feature = "test-support")]
pub fn cluster() -> cluster::Cluster {
	spawn_cluster(cluster::Options::default())
}

/// Build a cluster and drive it on a simulator task, as [`crate::spawn_cluster`]
/// does on Tokio. A failed driver panics the run.
#[cfg(feature = "test-support")]
pub fn spawn_cluster(mut options: cluster::Options) -> cluster::Cluster {
	// Unbounded unless the test brings a cache, so evictions never depend on host memory.
	options.cache.get_or_insert_with(moq_relay::cache::Cache::unbounded);
	let (cluster, driver) = cluster::Cluster::new(options).expect("cluster init");
	drop(kio::clock::sim::spawn(async move {
		if let Err(err) = driver.run().await {
			panic!("cluster driver failed: {err:#}");
		}
	}));
	cluster
}

/// Record every route change `announced` delivers, and whether each is active, as it
/// arrives: a cursor read only later would coalesce a retraction and its re-announce
/// into nothing.
#[cfg(feature = "test-support")]
pub fn record(mut announced: moq_net::origin::Routes) -> std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>> {
	let updates = std::sync::Arc::<std::sync::Mutex<Vec<(String, bool)>>>::default();
	let recorded = updates.clone();
	drop(kio::clock::sim::spawn(async move {
		while let Some(event) = announced.next().await {
			let (update, active) = match event {
				moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
					announce: route,
					..
				} => (route, false),
				moq_net::origin::RouteEvent {
					kind:
						moq_net::origin::RouteKind::Start
						| moq_net::origin::RouteKind::Update
						| moq_net::origin::RouteKind::Restart,
					announce: route,
					..
				} => (route, true),
				other => panic!("unexpected route event {other:?}"),
			};
			recorded
				.lock()
				.unwrap()
				.push((update.prefix.as_str().to_string(), active));
		}
	}));
	updates
}

/// Start `cluster`'s peer dials on a simulator task, with the dial template the
/// relay defaults to, and return it.
#[cfg(feature = "test-support")]
pub async fn start(cluster: cluster::Cluster, connect: moq_tokio::connect::Config) -> cluster::Cluster {
	let started = cluster
		.clone()
		.with_connect(connect, Default::default())
		.start()
		.await
		.expect("cluster start");
	drop(kio::clock::sim::spawn(async move {
		if let Err(err) = started.run().await {
			panic!("cluster run failed: {err:#}");
		}
	}));
	cluster
}

/// Run `test` on the simulator, on a thread with room for the relay's large futures.
#[cfg(feature = "test-support")]
pub fn run<F: std::future::Future<Output = ()> + 'static>(test: fn() -> F) {
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || kio::clock::sim::run(test()))
		.expect("spawn test thread")
		.join()
		.expect("test thread panicked");
}

/// [`run`], failing unless `test` takes every recovery branch in `sites`.
#[cfg(feature = "test-support")]
pub fn run_reaching<F: std::future::Future<Output = ()> + 'static>(sites: &'static [&'static str], test: fn() -> F) {
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || {
			let mut coverage = kio::clock::sim::Assertions::new(sites.iter().copied());
			coverage.observe(|| kio::clock::sim::run(test()));
			coverage.verify();
		})
		.expect("spawn test thread")
		.join()
		.expect("test thread panicked");
}

/// Run `test` on a fixed simulator seed for a reproducible regression.
#[cfg(feature = "test-support")]
pub fn run_seeded<F: std::future::Future<Output = ()> + 'static>(seed: u64, test: fn() -> F) {
	std::thread::Builder::new()
		.stack_size(32 * 1024 * 1024)
		.spawn(move || kio::clock::sim::run_seeded(seed, test()))
		.expect("spawn test thread")
		.join()
		.expect("test thread panicked");
}
