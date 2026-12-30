//! Cluster settings: flags, LAN discovery, and construction options.

use std::path::PathBuf;

use anyhow::Context;
use moq_net::origin;
use url::Url;

#[cfg(doc)]
use super::{Cluster, Driver};
use super::{
	api,
	key::PeerKey,
	listen,
	peer::{Peer, PeerScope, is_legacy_peer, normalize_peer, peer_url},
};

/// Configuration for relay clustering.
///
/// [`Self::connect`] / [`Self::api`] list peers to dial, and
/// [`Self::node`] is this relay's own URL (identity). A relay only dials peers
/// configured here, registered with [Cluster::connect], or found on the LAN; it never dials a URL learned from an
/// announcement.
///
/// A relay drops any route that names it, so announcements never loop whatever the
/// topology: a moq-lite-07 route names each relay it crossed, and older versions
/// carry that hop list on each broadcast.
#[serde_with::serde_as]
#[derive(usage_rs::Args, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde_with::skip_serializing_none]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Legacy: longest hop path accepted or forwarded on moq-lite-03 to 06, from 1 to 32
	/// (default 32).
	///
	/// Also bounds moq-transport's MoQ Cluster extension. A moq-lite-07 route stops at
	/// 32 nodes whatever this is, so the setting leaves with moq-lite-06. Until then, a
	/// moq-lite-07 route that crossed in from moq-lite-06 is dropped when the chain it
	/// carries, plus its publisher, is longer than this.
	#[usage(
		name = "cluster-max-hops",
		long = "cluster-max-hops",
		env = "MOQ_CLUSTER_MAX_HOPS",
		setting = "cluster.max_hops"
	)]
	pub max_hops: Option<usize>,

	/// Connect to one or more other cluster nodes. Each entry is a full URL, e.g.
	/// `https://host/?jwt=TOKEN`, or an object with `url`, `cost`, `token`,
	/// `upstream`, `priority`, `root`, `mounts`, `import`, and `export` (see the
	/// relay cluster docs' Federation section). A bare host or `host:port` is refused; pass the
	/// full URL instead. Accepts a comma-separated list on the CLI or repeat the
	/// flag; in config files use a TOML array of URLs and/or objects.
	///
	/// A `?cost=N` query param (or object `cost`) prices the link (moq-lite-06+):
	/// every announcement crossing it adds `N` to its route cost, so routing
	/// prefers cheap paths over short ones. The minimum and the price of an
	/// unpriced link is 1, which reproduces plain hop counting: use it for a
	/// same-datacenter sibling and something large for a metered backbone. A
	/// cost of 0 is refused. The param is consumed by this relay, not sent to the
	/// peer.
	#[usage(
		name = "cluster-connect",
		long = "cluster-connect",
		env = "MOQ_CLUSTER_CONNECT",
		delimiter = ',',
		setting = "cluster.connect"
	)]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub connect: Vec<Peer>,

	/// Dynamic peer-list source and its independent server trust.
	#[usage(flatten)]
	pub api: api::Config,

	#[usage(long = "cluster-connect-api", env = "MOQ_CLUSTER_CONNECT_API", hide = true)]
	#[serde(skip)]
	pub(crate) legacy_api: Option<String>,
	#[usage(
		long = "cluster-connect-api-tls-root",
		env = "MOQ_CLUSTER_CONNECT_API_TLS_ROOT",
		hide = true
	)]
	#[serde(skip)]
	pub(crate) legacy_api_root: Vec<PathBuf>,
	#[usage(skip)]
	#[serde(rename = "connect_api", skip_serializing)]
	pub(crate) removed_api: Option<serde::de::IgnoredAny>,
	#[usage(skip)]
	#[serde(rename = "connect_api_tls_root", skip_serializing)]
	pub(crate) removed_api_root: Option<serde::de::IgnoredAny>,
	#[usage(long = "cluster-id", env = "MOQ_CLUSTER_ID", hide = true)]
	#[serde(skip)]
	pub(crate) removed_id: Option<String>,
	#[usage(skip)]
	#[serde(rename = "id", skip_serializing)]
	pub(crate) removed_id_toml: Option<serde::de::IgnoredAny>,

	/// This relay's own externally-reachable URL (identity). Sent to
	/// `--cluster-api-url` as a `?node=` query param so the endpoint can return
	/// this node's peers, and advertised over mDNS when LAN discovery is on, which
	/// needs an `https`, `moqt`, `moql`, `wss`, or `tls` URL. On its own it neither
	/// opens nor accepts a connection.
	#[usage(
		name = "cluster-node",
		long = "cluster-node",
		env = "MOQ_CLUSTER_NODE",
		setting = "cluster.node"
	)]
	pub node: Option<String>,

	/// The cluster's own QUIC listener (`[cluster.listen]`), requiring a client
	/// certificate. Disabled unless `cluster.listen.bind` is set.
	#[usage(flatten)]
	#[serde(default)]
	pub listen: listen::Config,

	/// LAN discovery over mDNS (`[cluster.lan]`).
	#[usage(flatten)]
	#[serde(default)]
	pub lan: LanConfig,

	/// JWT presented on outbound cluster dials, read from this file and re-read
	/// whenever it changes, so a rotated token reaches every live peer session
	/// without a restart: in band where the session carries AUTH (moq-lite-07),
	/// otherwise on a replacement session that takes over before the old one
	/// drains. Only a token replaces the token: a file read empty, as a rewrite that
	/// truncates first is mid-write, keeps the current one. Applied to
	/// any non-LAN peer whose URL doesn't already carry a `?jwt=` and
	/// whose object entry sets no `token`. An inline `?jwt=` or object `token`
	/// provides a per-peer credential instead. LAN peers never receive it; they
	/// authenticate with their mDNS credential.
	#[usage(
		name = "cluster-token",
		long = "cluster-token",
		env = "MOQ_CLUSTER_TOKEN",
		setting = "cluster.token"
	)]
	pub token: Option<PathBuf>,

	/// Billing tier label that cluster-peer (relay-to-relay) traffic records
	/// stats under: `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`.
	/// Defaults to the unprefixed tier.
	#[usage(
		name = "cluster-tier",
		long = "cluster-tier",
		env = "MOQ_CLUSTER_TIER",
		setting = "cluster.tier"
	)]
	pub tier: Option<String>,

	/// Keep a standby for each track read from a peer: a metadata subscription on the
	/// next-best route to the same publisher, which moves the track there once its frames
	/// are later than the route it reads by more than the readers' max age (2 s for readers
	/// asking none). It recovers a peer that stops delivering without closing, which
	/// otherwise waits out the idle timeout, or forever while the session stays up.
	/// While such a track is read, another publisher at the path is also watched in turn, and
	/// once the one it reads shows no new frame for that budget while the other advances,
	/// followers here move to the other. Off by default.
	#[usage(
		name = "cluster-standby",
		long = "cluster-standby",
		env = "MOQ_CLUSTER_STANDBY",
		setting = "cluster.standby",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub standby: Option<bool>,
}

impl Config {
	/// Validate the advertised address before logging configuration or publishing it.
	pub(crate) fn lan_node(&self) -> anyhow::Result<Option<Url>> {
		let Some(node) = &self.node else { return Ok(None) };
		let url = peer_url(node).context("invalid --cluster-node")?;
		// Discovery compares the advertised spelling to pick which side dials.
		normalize_peer(&mut url.clone()).context("invalid --cluster-node")?;
		Ok(Some(url))
	}

	/// Whether this relay dials a static or API peer other than itself.
	pub(crate) fn dials_statics(&self) -> bool {
		let own = self.node.as_deref().map(PeerKey::canonicalize);
		self.connect
			.iter()
			.any(|peer| own.as_ref() != Some(&PeerKey::canonicalize(&peer.url)))
			|| self.api.url.is_some()
	}

	/// Refuse a setting that only a dialed peer or API reads, set with none to read it.
	pub(crate) fn check_dials(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.api.root.is_empty()
				|| self
					.api
					.url
					.as_deref()
					.is_some_and(|url| url::Url::parse(url).is_ok_and(|url| url.scheme() == "https")),
			"--cluster-api-root requires --cluster-api-url with an https:// URL"
		);
		anyhow::ensure!(
			self.token.is_none() || self.dials_statics(),
			"--cluster-token requires a peer to dial: --cluster-connect naming another relay, or --cluster-api-url (LAN peers never receive it)"
		);
		Ok(())
	}

	/// Released spellings this config was parsed from, each paired with what replaced it.
	pub fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.legacy_api.is_some() {
			found.flag(
				"--cluster-connect-api",
				Some("MOQ_CLUSTER_CONNECT_API"),
				"--cluster-api-url",
			);
		}
		if !self.legacy_api_root.is_empty() {
			found.flag(
				"--cluster-connect-api-tls-root",
				Some("MOQ_CLUSTER_CONNECT_API_TLS_ROOT"),
				"--cluster-api-root",
			);
		}
		if self.removed_api.is_some() {
			found.toml("[cluster] connect_api", "[cluster.api] url", None);
		}
		if self.removed_api_root.is_some() {
			found.toml("[cluster] connect_api_tls_root", "[cluster.api] root", None);
		}
		const ID: &str = "the Hop ID is random on every start and nothing pins it";
		if self.removed_id.is_some() {
			found.removed("--cluster-id", Some("MOQ_CLUSTER_ID"), ID);
		}
		if self.removed_id_toml.is_some() {
			found.toml("[cluster] id", "removed", Some(ID));
		}

		if self.connect.iter().any(|peer| is_legacy_peer(peer.url())) {
			found.changed(
				"--cluster-connect",
				Some("MOQ_CLUSTER_CONNECT"),
				"a full URL like https://host/?jwt=TOKEN",
				"a bare host or host:port is no longer accepted",
			);
		}
		found
	}
}

/// LAN discovery configuration (`[cluster.lan]`).
///
/// Advertises this process over mDNS and dials the peers that advertise back,
/// so a rack or a home lab meshes with no seed list and no shared rendezvous.
/// A LAN peer authenticates with its mDNS credential on `/.cluster/<credential>`
/// and is never handed [`Config::token`].
#[derive(usage_rs::Args, Clone, PartialEq, serde::Serialize, serde::Deserialize, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde_with::skip_serializing_none]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct LanConfig {
	/// Enable mDNS discovery. Advertises the listener fingerprint when the certificate was
	/// generated or supplied in-memory, the `--cluster-node` URL when one
	/// is configured, and needs at least one of them.
	#[usage(
		name = "cluster-lan",
		long = "cluster-lan",
		env = "MOQ_CLUSTER_LAN",
		setting = "cluster.lan.enabled",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub enabled: Option<bool>,

	/// A file holding the shared key admitting a peer to the LAN mesh, as 64
	/// hexadecimal characters (`openssl rand -hex 32`).
	///
	/// Optional. Without it, anyone who can reach the listener joins, so leave
	/// it unset only on networks you trust. With it, only peers that prove they
	/// hold the same key are discovered or accepted.
	#[usage(
		name = "cluster-lan-secret",
		long = "cluster-lan-secret",
		env = "MOQ_CLUSTER_LAN_SECRET",
		setting = "cluster.lan.secret"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	pub secret: Option<std::path::PathBuf>,

	/// DNS-SD application this relay advertises under. Peers using a different
	/// name never discover this one. Defaults to `default`, which moq-cli
	/// shares so they find each other with no configuration. An application
	/// built on the library picks its own name.
	#[usage(
		name = "cluster-lan-app",
		long = "cluster-lan-app",
		env = "MOQ_CLUSTER_LAN_APP",
		value_name = "NAME",
		setting = "cluster.lan.app"
	)]
	pub app: Option<moq_tokio::mdns::App>,

	/// Rank of the routes learned from LAN peers, from -128 to 127: higher wins
	/// before cost. Defaults to the neutral 0. A route ranks by the lowest priority
	/// on its path, so lower a backup uplink's `priority` rather than raising this.
	#[usage(
		name = "cluster-lan-priority",
		long = "cluster-lan-priority",
		env = "MOQ_CLUSTER_LAN_PRIORITY",
		value_name = "PRIORITY",
		setting = "cluster.lan.priority"
	)]
	pub priority: Option<i8>,
}

impl std::fmt::Debug for LanConfig {
	/// Hide the secret's path, which an inline key may stand in for:
	/// [`crate::Config::load`] traces the whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LanConfig")
			.field("enabled", &self.enabled)
			.field("secret", &self.secret.as_ref().map(|_| "[redacted]"))
			.field("app", &self.app)
			.field("priority", &self.priority)
			.finish()
	}
}

impl LanConfig {
	/// The rank of the routes learned from LAN peers.
	pub(crate) fn priority(&self) -> origin::Priority {
		origin::Priority::new(self.priority.unwrap_or_default())
	}

	/// What a dialed LAN peer exchanges. Without a shared secret any host may advertise itself, so
	/// none is believed about who dials, and none carries tunnels or pushed tracks.
	pub(super) fn scope(&self) -> PeerScope {
		let mut scope = PeerScope::default();
		if self.secret.is_none() {
			scope.dial = Some(moq_net::Prefixes::new());
			scope.accept = Some(moq_net::Prefixes::new());
			scope.push = Some(moq_net::Prefixes::new());
			scope.listen = Some(moq_net::Prefixes::new());
		}
		scope
	}

	/// Whether the LAN mesh is on.
	pub fn enabled(&self) -> bool {
		self.enabled.unwrap_or_default()
	}

	/// Reject a secret or app configured without the mesh that would read it.
	pub fn validate(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.secret.is_none() || self.enabled(),
			"--cluster-lan-secret requires --cluster-lan=true"
		);
		anyhow::ensure!(
			self.app.is_none() || self.enabled(),
			"--cluster-lan-app requires --cluster-lan=true"
		);
		anyhow::ensure!(
			self.priority.is_none() || self.enabled(),
			"--cluster-lan-priority requires --cluster-lan=true"
		);
		Ok(())
	}
}

/// What a LAN advertisement publishes besides the listen port.
///
/// Pass to [`Cluster::with_advertise`] after the QUIC listener is bound. The
/// fingerprint is the generated or in-memory certificate's, when there is one;
/// a loaded certificate is dialed by name via [`Config::node`] instead.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LanAdvertise {
	/// The bound QUIC listen port, advertised as the DNS-SD SRV port.
	pub port: u16,
	/// Hex SHA-256 fingerprint of a generated or in-memory certificate, to pin when dialing.
	pub fingerprint: Option<String>,
}

impl LanAdvertise {
	/// Advertise this listen port, with no fingerprint.
	pub fn new(port: u16) -> Self {
		Self {
			port,
			fingerprint: None,
		}
	}

	/// Pin this generated or in-memory certificate fingerprint when peers dial.
	pub fn with_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
		self.fingerprint = Some(fingerprint.into());
		self
	}
}

/// The per-advertisement credential [`Connection::authenticate`] checks on
/// `/.cluster/<credential>`. Shared via `Arc` so clones taken before
/// [`Cluster::start`] still see it.
pub(super) struct LanAuth {
	pub(super) credential: String,
}

/// Construction settings for a [`Cluster`]: identity, discovery, the origin cache,
/// and stats publishing.
///
/// The origin is built once from these, so cache settings cannot detach a handle
/// taken after construction, and the stats publisher joins the [`Driver`] from the
/// start. Independent services ([`Cluster::with_connect`]) attach afterwards
/// without rebuilding it.
#[derive(Default)]
#[non_exhaustive]
pub struct Options {
	/// Session limits for ordinary client sessions.
	pub client: crate::limits::Client,
	/// Session and QUIC limits for authenticated peers and outbound cluster links.
	pub peer: crate::limits::Peer,
	/// Cluster identity, peers, and discovery.
	pub config: Config,

	/// Tunnels between sessions, off by default.
	#[cfg(feature = "_kixel")]
	pub kixel: crate::kixel::Config,

	/// The same field, private until `kixel-00-wip` graduates.
	#[cfg(not(feature = "_kixel"))]
	pub(crate) kixel: crate::kixel::Config,

	/// What the relay's listeners name it as, on links too. `None` names its core alone.
	pub(crate) implementation: Option<String>,

	/// Shared group pool. `None` resolves [`crate::cache::Config::default`], as the relay
	/// binary runs: a governor targeting 10% of memory free, the standard idle window, a
	/// 1% budget for consumer pins, and 5 s of history kept behind the live edge of
	/// every track a client or in-process publisher sends. [`crate::cache::Cache::unbounded`] opts out of all
	/// of these but the idle window.
	pub cache: Option<crate::cache::Cache>,

	/// Stats publishing on the cluster's origin. Disabled by default.
	pub stats: crate::stats::Config,

	/// Collect stats as this describes, in full and aggregate modes; see
	/// [`Builder::with_stats_registry`](crate::Builder::with_stats_registry).
	pub stats_registry: moq_net::stats::Config,

	/// Observe each drained stats report synchronously. Requires `stats.mode = "full"`.
	pub stats_observer: Option<moq_stats::produce::Observer>,

	/// Holds the stats broadcasts unannounced until this resolves, or its sender drops, so
	/// a relay serving beside the one it replaces announces the node's broadcast only once
	/// that one is gone. `None` announces from the start. Counters are still drained
	/// meanwhile, and the first announced totals carry them; a bucket that empties leaves
	/// after its [`linger`](crate::stats::Config::linger) as it does once announced.
	pub stats_hold: Option<tokio::sync::oneshot::Receiver<()>>,

	/// The relay's drain, which every peer link this cluster dialed joins: once it
	/// starts, each link stops redialing and sends its peer a GOAWAY, and the drain
	/// holds it open until the peer leaves or the deadline passes. `None` closes
	/// dialed links only on [`Cluster::close`].
	pub shutdown: Option<crate::shutdown::Observer>,

	/// What peer dials go from in place of real sockets, for tests on `kio::clock::sim`;
	/// see [`moq_tokio::client::Sim`]. `None` dials over sockets.
	#[cfg(feature = "_test")]
	pub sim: Option<moq_tokio::client::Sim>,
}

impl Options {
	/// Construct from cluster config, leaving the origin cache at its defaults.
	pub fn new(config: Config) -> Self {
		Self {
			config,
			..Default::default()
		}
	}

	/// Use this resolved cache when constructing the origin.
	pub fn with_cache(mut self, cache: crate::cache::Cache) -> Self {
		self.cache = Some(cache);
		self
	}

	/// Publish stats on the cluster's origin with this config.
	pub fn with_stats(mut self, stats: crate::stats::Config) -> Self {
		self.stats = stats;
		self
	}
}
