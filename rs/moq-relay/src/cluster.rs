use std::{
	panic::RefUnwindSafe,
	sync::{
		Arc, Mutex, PoisonError,
		atomic::{AtomicU64, Ordering},
	},
};

use anyhow::Context;
use moq_net::origin;
use moq_net::{Path, stats::Tier};
use std::num::NonZeroUsize;

use crate::critical::Child;

use crate::auth;

mod admit;
/// Dynamic cluster peer-list configuration.
pub mod api;
#[cfg(target_os = "linux")]
pub(crate) mod beside;
mod config;
mod dial;
mod key;
mod lan;
mod link;
pub mod listen;
mod mesh;
mod peer;
mod remote;
mod sources;
mod start;
mod token;

pub use crate::nodes::{PeerConnection, PeerSnapshot, PeerState, Peers};
pub use admit::Admitted;
pub(crate) use admit::Scoped;
use config::LanAuth;
pub use config::{Config, LanAdvertise, LanConfig, Options};
pub use dial::Dial;
use dial::{DialCommand, DialTarget, Dialers, parse_peer_list};
pub(crate) use key::PeerKey;
pub use link::{PeerLink, PeerLinkConfig};
pub use peer::Peer;
pub use start::{Driver, Started};

/// The request path prefix a LAN mesh dial presents, marking it as a peer rather
/// than an ordinary publisher or viewer on the same listener.
pub(crate) const CLUSTER_PATH: &str = "/.cluster";

/// A relay cluster built around a single [`origin::Producer`].
///
/// Local sessions and remote cluster connections all publish into the same
/// origin. Loop prevention and route preference come from the hop list carried
/// on each announced route (see [`moq_net::origin::Route`]).
///
/// Construct with [`Cluster::new`]: its [`Options`] carry the limits, cache, and
/// stats ([`Options::with_stats`]), and [`Cluster::stats`] is the resulting
/// registry. Then attach a dial template with [`Cluster::with_connect`] and a LAN
/// advertisement with [`Cluster::with_advertise`]; neither rebuilds the origin. A
/// cluster without a dial template can serve local sessions but cannot dial
/// remote peers.
#[derive(Clone)]
pub struct Cluster {
	/// All broadcasts, local and remote. Downstream sessions read from here
	/// (filtered by their auth token) and remote dials both read and write here.
	pub origin: origin::Producer,

	/// Stats registry. One instance per relay; sessions pick a billing tier via
	/// [`stats::Registry::tier`](moq_net::stats::Registry::tier) at acceptance time
	/// (the default tier unless configured otherwise, or any label the auth API
	/// returns) so traffic classes land in separate counter sets. A disabled
	/// (no-op) registry unless [`Options::stats`] enabled collection.
	pub stats: moq_net::stats::Registry,

	pub(crate) shared: Arc<Shared>,
}

impl Cluster {
	/// The shared state to configure, copied first so no clone changes.
	pub(crate) fn shared_mut(&mut self) -> &mut Shared {
		Arc::make_mut(&mut self.shared)
	}
}

type UnlistedHandler = dyn Fn(origin::Request<origin::UnlistedClaim>) + Send + Sync + RefUnwindSafe;

/// The state a [`Cluster`] handle shares among its clones.
///
/// Held once because the handle is cloned for every connection and every task serving it,
/// and these fields are about a kilobyte.
#[derive(Clone)]
pub(crate) struct Shared {
	pub(crate) inspection: origin::Inspection,
	unlisted: Arc<Mutex<Option<Arc<UnlistedHandler>>>>,
	client_limits: moq_net::session::Limits,
	peer_limits: moq_net::session::Limits,
	peer_quic: crate::limits::Quic,
	config: Config,
	/// Dial template every peer dial is built from; see [`Cluster::peer_config`].
	/// The dial state sits behind `Arc`s because it is several KiB inline, and every
	/// clone and every future holding one would copy it, on the stack in debug builds.
	connect: Option<Arc<moq_tokio::client::Config>>,
	/// What peer dials go from in place of real sockets; see [`Options::sim`].
	#[cfg(feature = "test-support")]
	sim: Option<moq_tokio::client::Sim>,
	/// A successor cannot inherit a fixed dial port from its predecessor.
	pub(crate) handoff: bool,
	/// The listening socket every peer dial leaves from; see [`Cluster::with_dialer`].
	/// `None` binds the dial template's own.
	dialer: Option<moq_tokio::quic::Dialer>,
	/// Every dial client, shared by all clones, for [`Cluster::close`].
	dialers: Dialers,
	/// The drain each dialed link joins; see [`Options::shutdown`].
	shutdown: crate::shutdown::Observer,
	/// Bound listen port and optional generated-certificate fingerprint.
	advertise: Option<LanAdvertise>,
	/// Set by [`Cluster::start`] when LAN discovery is on, so inbound
	/// `/.cluster/<credential>` can be verified on every clone.
	lan_auth: Arc<std::sync::OnceLock<LanAuth>>,
	pub(crate) nodes: crate::nodes::Nodes,

	/// Sessions admission turned away, by reason. Shared by every listener and
	/// runtime so `/metrics` sees every refusal on the node.
	pub(crate) refusals: crate::refusals::Refusals,

	/// Hands out the `conn` id every session logs under, inbound and outbound
	/// alike, so one id space covers the whole process and an id in the `/nodes`
	/// view always points at the same session in the logs.
	connection_ids: Arc<AtomicU64>,

	/// Certificate reload: a panic stops
	/// [`Relay::run`](crate::Relay::run).
	pub(crate) critical: crate::critical::Critical,

	/// Keeps the stats publisher alive while any cluster handle lives and its
	/// driver runs. The publisher stops when the last [`moq_stats::Producer`] clone
	/// drops, and the driver holds only a `Weak` to this one; parking it here means
	/// serving and publishing end together. The driver finishes it sooner on a drain,
	/// once the accepted sessions have left.
	pub(crate) stats_producer: Arc<moq_stats::Producer>,

	/// Where the relay's own stats publisher writes, when enabled.
	stats_paths: Option<StatsPaths>,

	/// The tunnels it carries, when enabled.
	tunnels: Option<crate::kixel::Tunnels>,
}

/// Where a relay's stats live beneath each level on its origin.
#[derive(Clone, Debug)]
pub(crate) struct StatsPaths {
	/// The prefix every node's are under. Only cluster links may publish there, at any depth;
	/// client sessions cannot, whatever their grant, since the registry leaves it unmetered.
	pub prefix: Path,
	/// This node's own, which no session may publish.
	pub own: Path,
	/// Whether `own` names the node, rather than one that any unnamed relay shares.
	pub named: bool,
}

impl StatsPaths {
	pub(crate) fn check_clustered(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.named,
			"Publishing stats on a clustered relay requires --stats-node, so each node publishes its own stats"
		);
		Ok(())
	}
}

impl Cluster {
	/// The request caps for an admitted session: only a `peer` grant gets the peer policy.
	pub(crate) fn limits(&self, lease: &auth::Lease) -> moq_net::session::Limits {
		if lease.granted().link.is_some() {
			self.shared.peer_limits
		} else {
			self.shared.client_limits
		}
	}

	/// The QUIC limits an admitted session runs under once it is answered: a `peer`
	/// grant's wider ones, and the lease's bitrate caps. A receive window left unset opens
	/// to the configured one.
	pub(crate) fn quic_limits(&self, lease: &auth::Lease) -> kuic::Limits {
		let mut limits = match lease.granted().link.is_some() {
			true => self.shared.peer_quic.limits(),
			false => kuic::Limits::default(),
		};
		let caps = lease.caps().limits();
		limits.receive_rate = caps.receive_rate;
		limits.send_rate = caps.send_rate;
		limits
	}

	/// Observe configured outbound peers as the running cluster applies changes.
	/// Read [the current snapshot](Peers::snapshot) or await [changes](Peers::changed).
	/// [Closing](Self::close) the cluster clears the snapshot and ends all observers.
	///
	/// Includes static, API, programmatic and LAN dials. Accepted sessions are excluded.
	pub fn peers(&self) -> Peers {
		self.shared.nodes.observer()
	}

	/// The tunnels this relay carries, to dial and accept some of its own, or `None` unless
	/// [`Options::kixel`] enables them.
	#[cfg(feature = "_kixel")]
	pub fn tunnels(&self) -> Option<&crate::kixel::Tunnels> {
		self.shared.tunnels.as_ref()
	}

	/// Whether a listener takes links.
	#[cfg(feature = "web")]
	pub(crate) fn takes_links(&self) -> bool {
		self.shared.tunnels.is_some()
	}

	/// How a listener whose clients may send `window` bytes takes links, if it does.
	#[cfg(feature = "web")]
	pub(crate) fn links(&self, window: u64) -> Option<moq_tokio::link::Config> {
		let tunnels = self.shared.tunnels.as_ref()?;
		Some(tunnels.listen(window, self.shared.peer_quic.receive_window))
	}

	/// The origin ID used by this relay on the wire.
	pub fn id(&self) -> u64 {
		self.origin.node().get()
	}

	/// Creates a cluster with one origin, using [`Options`] for identity, cache,
	/// and stats publishing.
	///
	/// Use [`with_connect`](Self::with_connect) to enable dialing remote peers
	/// (required when `config.connect` is non-empty). That builder does not
	/// rebuild the origin.
	///
	/// Returns the cluster with its [`Driver`]: the origin's lifecycle work, the
	/// cache governor, and the stats publisher. They run only while the owner polls
	/// it. Poll it for as long as the cluster serves, whether or not
	/// [`start`](Self::start) (the mesh half) is ever called;
	/// [`Relay::run`](crate::Relay::run) does. Dropping it tears the origin down
	/// and stops publishing stats, which a drain of [`Options::shutdown`] also does once
	/// every accepted session has left. A stats publisher panic ends the driver like
	/// its other work. Needs no Tokio runtime.
	///
	/// The origin takes a fresh random Hop ID on every call.
	///
	/// Errors if the `peer.quic` receive window does not fit a QUIC varint,
	/// `config.tier` is not a valid stats tier, a LAN option is set without
	/// `--cluster-lan`, the stats config is invalid, or, with no
	/// [`Options::cache`], system memory cannot be read or watched for the default
	/// cache governor.
	pub fn new(options: Options) -> anyhow::Result<(Self, Driver)> {
		let Options {
			config,
			kixel,
			implementation,
			cache,
			client,
			peer,
			stats,
			stats_registry,
			stats_observer,
			stats_hold,
			shutdown,
			#[cfg(feature = "test-support")]
			sim,
		} = options;
		let deprecated = config.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		// Reject a repeated static identity with conflicting policy up front,
		// matching the `--cluster-api-url` validation, instead of silently
		// keeping the first entry when dials spawn.
		let statics = parse_peer_list(config.connect.clone()).context("invalid --cluster-connect peer list")?;
		if let Some(tier) = &config.tier {
			moq_auth::tier::validate(tier).context("invalid --cluster-tier")?;
		}
		let cluster_tier = crate::configured_tier(config.tier.clone()).context("invalid --cluster-tier")?;
		peer.quic.validate()?;
		config.lan.validate()?;
		config.check_dials()?;
		let stats_paths = stats.check(&config)?;
		let mut work = kio::Tasks::new();
		let mut origin_config = origin::Config::default();
		if let Some(max) = config.max_hops {
			origin_config.max_hops = NonZeroUsize::new(max)
				.filter(|max| max.get() <= 32)
				.context("--cluster-max-hops must be from 1 to 32")?;
		}
		let cache = match cache {
			Some(cache) => cache,
			None => crate::cache::Config::default().init()?,
		};
		origin_config.pool = cache.pool;
		if let Some(governor) = cache.governor {
			work.push(Child::new("cache governor", governor));
		}
		// A relay carries every peer's traffic to every other (moq-lite-07).
		origin_config.proxy = true;
		origin_config.standby = config.standby.unwrap_or_default();
		let (origin, driver) = origin::Producer::new(origin_config);
		let inspection = driver.inspection();
		work.push(Child::new("origin driver", async move {
			moq_net::clock::run(driver).await;
		}));
		// Publish through the same origin cluster peers read from.
		let (stats_producer, publisher) = stats.build(
			crate::stats::Hooks {
				registry: stats_registry,
				observer: stats_observer,
			},
			origin.clone(),
		)?;
		let stats_producer = Arc::new(stats_producer);
		let shutdown = shutdown.unwrap_or_else(crate::shutdown::Observer::disabled);
		if let Some(mut publisher) = publisher {
			let producer = Arc::downgrade(&stats_producer);
			let accepted_left = shutdown.clone().accepted_left();
			let held = stats_hold.map(|release| (publisher.hold(), release));
			work.push(Child::new("stats publisher", async move {
				let mut publishing = std::pin::pin!(async move {
					// Runs from the start even while held: the publisher is what prunes the registry.
					let mut running = std::pin::pin!(publisher.run());
					if let Some((hold, release)) = held {
						tokio::select! {
							biased;
							() = &mut running => return,
							// A dropped sender releases it as well as a send.
							_ = release => drop(hold),
						}
					}
					running.await;
				});
				tokio::select! {
					biased;
					() = &mut publishing => return,
					() = accepted_left => {}
				}
				// A neighbour's collector reads these stats over a dialed link, which the
				// drain holds while anything reads through it.
				if let Some(producer) = producer.upgrade() {
					producer.finish();
				}
				publishing.await;
			}));
		}
		let tunnels = match crate::kixel::Tunnels::new(
			&kixel,
			origin.node(),
			shutdown.clients().drain_timeout,
			implementation.as_deref(),
		)? {
			Some((tunnels, routing)) => {
				work.push(Child::new("tunnel routing", routing));
				Some(tunnels)
			}
			None => None,
		};
		let stats = stats_producer.registry().clone();
		// Reserve the configured billing tier before grants can fill the registry.
		// Even a late cluster dial must keep its configured attribution.
		stats
			.try_tier(cluster_tier)
			.context("--cluster-tier exceeds the stats tier limit")?;
		let nodes = crate::nodes::Nodes::default();
		tracing::info!(hop_id = %origin.node(), "cluster initialized");
		let refusals = crate::refusals::Refusals::new(&stats);
		let cluster = Cluster {
			origin,
			stats,
			shared: Arc::new(Shared {
				inspection,
				unlisted: Default::default(),
				client_limits: client.resolve()?,
				peer_limits: peer.resolve()?,
				peer_quic: peer.quic,
				config,
				connect: None,
				#[cfg(feature = "test-support")]
				sim,
				handoff: false,
				dialer: None,
				dialers: Dialers::new(),
				shutdown,
				advertise: None,
				lan_auth: Arc::new(std::sync::OnceLock::new()),
				nodes,
				refusals,
				connection_ids: Arc::default(),
				critical: Default::default(),
				stats_paths,
				stats_producer,
				tunnels,
			}),
		};
		for target in statics.values() {
			cluster
				.configured(target)
				.with_context(|| format!("invalid --cluster-connect peer {}", target.key))?;
		}
		Ok((cluster, Driver { work }))
	}

	/// Handle unlisted claims on subsequently admitted client sessions across
	/// all listeners. Peers never consult this handler. See [`origin::Consumer::with_unlisted`].
	pub fn on_unlisted(
		&self,
		handler: impl Fn(origin::Request<origin::UnlistedClaim>) + Send + Sync + RefUnwindSafe + 'static,
	) {
		let previous = self
			.shared
			.unlisted
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.replace(Arc::new(handler));
		drop(previous);
	}

	/// Attach the dial template every peer dial is built from, with the
	/// [`Options::peer`] QUIC limits. Static and API peers share a client. Every
	/// redial reuses the [`dialer`](Self::with_dialer)'s socket or a fixed bind
	/// port. An ephemeral bind can change after failed attempts. Without a dialer,
	/// each LAN dial takes its own ephemeral port.
	///
	/// A peer is handed only `cluster.token` or its own `token`.
	///
	/// Required when any peer is configured; [`start`](Self::start) returns an
	/// error otherwise.
	pub fn with_connect(mut self, mut client: moq_tokio::client::Config) -> Self {
		let shared = self.shared_mut();
		if let Some(dialer) = client.dialer.take() {
			shared.dialer = Some(dialer);
		}
		#[cfg(feature = "test-support")]
		if let Some(sim) = client.sim.take() {
			shared.sim = Some(sim);
		}
		shared.connect = Some(Arc::new(client));
		self
	}

	/// Dial every peer from this listening socket, so a peer sees each dial come from
	/// the address it would dial to reach this node, the one a NAT admits replies to.
	///
	/// Leave the dial template’s `bind` unset. Both [`start`](Self::start) with configured
	/// peers and [`connect`](Self::connect) reject a conflicting bind.
	pub fn with_dialer(mut self, dialer: moq_tokio::quic::Dialer) -> Self {
		self.shared_mut().dialer = Some(dialer);
		self
	}

	/// Advertise this bound listener on the LAN.
	///
	/// Required when `--cluster-lan` is on; [`start`](Self::start) returns an
	/// error otherwise. The fingerprint is set when the certificate was
	/// generated or supplied in-memory, so peers can pin it.
	pub fn with_advertise(mut self, advertise: LanAdvertise) -> Self {
		self.shared_mut().advertise = Some(advertise);
		self
	}

	/// Reserve the next `conn` id, the handle a session is logged under.
	///
	/// One counter serves inbound accepts and outbound cluster dials, so an id in
	/// the internal `/nodes` view names exactly one session in the logs. Pass it to
	/// [`Connection::with_id`](crate::Connection::with_id) for every request you
	/// accept, rather than counting separately.
	pub fn next_connection_id(&self) -> u64 {
		self.shared.connection_ids.fetch_add(1, Ordering::Relaxed)
	}

	/// Billing tier cluster-peer traffic records under (`--cluster-tier`).
	/// An absent or empty label selects the default unprefixed tier.
	fn cluster_tier(&self) -> Tier {
		crate::configured_tier(self.shared.config.tier.clone()).expect("validated by Cluster::new")
	}

	/// Returns an [`origin::Producer`] scoped to this session's subscribe permissions.
	///
	/// Passed by reference to [`moq_net::Server::with_publisher`] (or the
	/// equivalent per-request setter), which derives the read handle. On an
	/// upstream grant that handle never sees a route learned from another upstream.
	pub fn subscriber(&self, token: &auth::Granted) -> Option<origin::Producer> {
		self.mounted(token)?.scope(&token.root, &token.subscribe.path).ok()
	}

	/// Returns an [`origin::Producer`] scoped to this session's publish permissions,
	/// linked as [`origin::Link::Peer`] when the grant names a cluster peer and
	/// [`origin::Link::Upstream`] when that peer is upstream.
	/// Nothing is published beneath the grant's mounts, nor a hidden path beneath its
	/// hidden exclusions, nor, while this relay publishes stats, at any path it does. Of the stats
	/// other relays publish, only a link carries any.
	pub fn publisher(&self, token: &auth::Granted) -> Option<origin::Producer> {
		let mut origin = self.mounted(token)?;
		if let Some(stats) = &self.shared.stats_paths {
			origin = match token.link {
				Some(_) => origin.exclude_nested_exact(&stats.own).ok()?,
				None => origin.exclude_nested(&stats.prefix).ok()?,
			};
		}
		for prefix in &token.exclude_hidden {
			origin = origin.exclude_hidden(token.root.join(prefix).ok()?).ok()?;
		}
		origin.scope(&token.root, &token.publish.path).ok()
	}
}

#[cfg(test)]
impl Cluster {
	/// [`Self::new`] with its [`Driver`] spawned onto the ambient runtime, the way a
	/// test edge runs it. A failed driver panics its task.
	///
	/// With no cache given, it uses [`crate::cache::Cache::unbounded`] rather than the
	/// governed default, so a test's evictions never depend on the host's free memory.
	pub(crate) fn spawn(mut options: Options) -> anyhow::Result<Self> {
		options.cache.get_or_insert_with(crate::cache::Cache::unbounded);
		let (cluster, driver) = Self::new(options)?;
		tokio::spawn(crate::task::boxed(async move {
			if let Err(err) = driver.run().await {
				panic!("cluster driver failed: {err:#}");
			}
		}));
		Ok(cluster)
	}

	/// Start a reconnecting LAN session from discovered details. Tests wire this
	/// without multicast.
	fn dial_lan_target(&self, target: &DialTarget) -> anyhow::Result<moq_tokio::Connecting> {
		let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
		let origin = self.origin.clone().with_link(origin::Link::Peer);
		let mut client = self
			.peer_config(true, Some(target))?
			.init()?
			.with_publisher(&origin)
			.with_subscriber(origin);
		if let Some(cost) = target.cost {
			client = client.with_cost(cost);
		}
		Ok(client.connect(addrs))
	}

	fn set_lan_credential(&self, credential: impl Into<String>) {
		let _ = self.shared.lan_auth.set(LanAuth {
			credential: credential.into(),
		});
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod peer_test;

#[cfg(all(test, feature = "test-support"))]
mod links_test;

#[cfg(test)]
mod tests;
