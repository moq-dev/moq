//! Relay-side stats configuration.
//!
//! The counter collection lives in [`moq_net::stats::Registry`] and the
//! publishing task in [`moq_stats::Producer`]; this module just holds the
//! relay-specific config knobs.

use std::time::Duration;

use anyhow::Context;
use moq_net::Path;
use moq_net::origin;
use serde::{Deserialize, Serialize};

/// Configuration for the relay's stats publishing.
///
/// Set `enabled = true` to attach a [`moq_stats::Producer`] to every session
/// the relay accepts (and every cluster dial). The producer publishes a single
/// `<prefix>/node/<node>` broadcast (or `<prefix>/node` when [`Self::node`] is
/// unset) on the cluster origin, under a fresh identity each run. The broadcast
/// carries a `totals.json` track of per-tier totals, one `<bucket>/bucket.<epoch>.json`
/// track per [`Self::depth`] bucket with its per-path traffic and per-label
/// sessions, and presence and prefix tracks on request, each a compressed JSON
/// track; see `moq_stats` for the wire format and per-field semantics.
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Master switch for stats publishing. Defaults to false.
	#[usage(
		long = "stats-enabled",
		env = "MOQ_STATS_ENABLED",
		setting = "stats.enabled",
		bool_value
	)]
	pub enabled: bool,

	/// Private node-wide media counters only; never announce a stats broadcast.
	/// Mutually exclusive with stats publishing and requires loopback ops in the relay CLI.
	#[usage(
		long = "stats-private-media",
		env = "MOQ_STATS_PRIVATE_MEDIA",
		setting = "stats.private_media",
		bool_value
	)]
	pub private_media: bool,

	/// Top-level path under which stats broadcasts are published. Defaults
	/// to `.stats`. Future stats categories (e.g. host-level node stats)
	/// will share the same prefix.
	#[usage(
		long = "stats-prefix",
		env = "MOQ_STATS_PREFIX",
		default = ".stats",
		setting = "stats.prefix"
	)]
	pub prefix: String,

	/// How often a snapshot is published, e.g. "1s" or "500ms". Defaults to 1
	/// second.
	#[usage(long = "stats-interval", env = "MOQ_STATS_INTERVAL", setting = "stats.interval")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub interval: Option<moq_tokio::cli::Duration>,

	/// Node identifier appended to the advertised stats path to disambiguate
	/// broadcasts when multiple relays share a cluster origin. Without this,
	/// peer relays would publish to the same `<prefix>/node` path and the
	/// origin's single-source delivery would drop all but one.
	///
	/// May be multi-segment (e.g. `sjc/1`, `sjc/2`) when a region has multiple
	/// hosts; the segments nest under a shared region key on the advertised
	/// path. Required when stats are enabled on a clustered relay, and on a
	/// relay that only accepts peer dials, since its dialers see every peer's
	/// broadcast; otherwise it may be unset.
	#[usage(long = "stats-node", env = "MOQ_STATS_NODE", setting = "stats.node")]
	pub node: Option<String>,

	/// Number of leading broadcast-path segments to bucket stats by, one
	/// `<bucket>/bucket.<epoch>.json` track per bucket on the node's broadcast. Defaults
	/// to 0: a single `bucket.<epoch>.json` track for the whole node. Set to 1 to
	/// publish a per-first-segment track (e.g. per tenant), so a consumer
	/// subscribes to just that bucket rather than slurping every node's full
	/// stats.
	#[usage(
		long = "stats-depth",
		env = "MOQ_STATS_DEPTH",
		default = "0",
		setting = "stats.depth"
	)]
	pub depth: usize,

	/// How long a bucket's stats track stays listed after the bucket's last
	/// session and traffic leave, e.g. "5m" or "30s". Defaults to 5 minutes. A
	/// bucket that returns within it keeps its track and counters; one that
	/// returns after it is a new track instance counted from zero. Only applies
	/// at `depth` 1 or more. See [`moq_stats::produce::Config::linger`].
	#[usage(long = "stats-linger", env = "MOQ_STATS_LINGER", setting = "stats.linger")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub linger: Option<moq_tokio::cli::Duration>,

	/// Also publish each root's own stats inside that root. Defaults to false.
	///
	/// A session scoped to a root reads that root's view at `<prefix>/node/<node>`
	/// under the root, with a grant on the root alone: the traffic on the root's
	/// paths and the sessions scoped to it or beneath it, and nothing of any other
	/// root. The relay publishes it at [`moq_stats::root_prefix`] and mounts it there
	/// read-only, so no session can publish at `<root>/<prefix>` and reading it counts
	/// as no root's traffic. Requires `enabled`.
	#[usage(long = "stats-roots", env = "MOQ_STATS_ROOTS", setting = "stats.roots", bool_value)]
	pub roots: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			enabled: false,
			private_media: false,
			prefix: ".stats".into(),
			interval: None,
			node: None,
			depth: 0,
			linger: None,
			roots: false,
		}
	}
}

impl Config {
	/// The publish interval; `None` keeps the producer's default.
	pub(crate) fn interval(&self) -> Option<Duration> {
		self.interval.map(Into::into)
	}

	/// The linger after command-line overrides; `None` keeps the producer's default.
	pub fn linger(&self) -> Option<Duration> {
		self.linger.map(Into::into)
	}

	/// Refuse stats on a clustered relay without a node name: every node would
	/// publish the same `<prefix>/node` broadcast and the origin keeps only one.
	/// Run by both `Config::resolve` and [`Cluster::new`](crate::cluster::Cluster::new),
	/// which embedders call directly.
	pub(crate) fn check(&self, cluster: &crate::cluster::Config) -> anyhow::Result<()> {
		anyhow::ensure!(
			!(self.private_media && (self.enabled || self.roots)),
			"--stats-private-media cannot publish stats or root views"
		);
		if !self.enabled {
			anyhow::ensure!(!self.roots, "--stats-roots requires --stats-enabled");
			return Ok(());
		}
		// Stats exclude their own reads by prefix, and a prefix refuses `*`.
		self.prefix.parse::<moq_net::Prefix>().context("invalid stats.prefix")?;
		// A malformed node was set, so it gets its own error rather than the missing-flag one.
		let node = self
			.node
			.as_deref()
			.map(Path::new)
			.transpose()
			.context("invalid stats.node")?;
		let lan = cluster.lan.enabled;
		let clustered = !cluster.connect.is_empty() || cluster.api.url.is_some() || cluster.node.is_some() || lan;
		// An empty name is the root path, which publishes the shared unnamed broadcast.
		anyhow::ensure!(
			!clustered || node.is_some_and(|node| !node.is_empty()),
			"--stats-enabled on a clustered relay requires --stats-node, so each node publishes its own stats"
		);
		Ok(())
	}

	/// The prefix stats publish under, reserved for the relay's own publisher, and
	/// whether each root's view is mounted under the root too; `None` when
	/// publishing is disabled.
	pub(crate) fn reserved(&self) -> anyhow::Result<Option<crate::cluster::StatsPaths>> {
		if !self.enabled {
			return Ok(None);
		}
		Ok(Some(crate::cluster::StatsPaths {
			prefix: Path::new(&self.prefix).context("invalid stats.prefix")?,
			roots: self.roots,
		}))
	}

	/// Build a [`moq_stats::Producer`] and its [`moq_stats::Publisher`] from this
	/// config, publishing on `origin`.
	///
	/// Returns a [disabled](moq_stats::Producer::disabled) producer and no publisher when
	/// [`Self::enabled`] is false, so [`Cluster::new`](crate::cluster::Cluster::new) can build
	/// one unconditionally, keep the producer, and run any publisher on its driver. Fails on an
	/// interval under 1 ms or an empty prefix.
	pub(crate) fn build(
		&self,
		origin: origin::Producer,
	) -> anyhow::Result<(moq_stats::Producer, Option<moq_stats::Publisher>)> {
		if !self.enabled {
			return Ok((moq_stats::Producer::disabled(), None));
		}
		let prefix: moq_net::Prefix = self.prefix.parse().context("invalid stats.prefix")?;
		let interval = self.interval();
		// Checked here too, so the error names the config key.
		anyhow::ensure!(
			interval.is_none_or(|interval| interval >= Duration::from_millis(1)),
			"stats.interval must be at least 1ms"
		);
		let node = self
			.node
			.as_deref()
			.map(Path::new)
			.transpose()
			.context("invalid stats.node")?;
		let depth = self.depth;
		let linger = self.linger();
		let roots = self.roots;
		tracing::info!(%prefix, ?interval, node = ?node, depth, ?linger, roots, "stats publishing enabled");
		let mut config = moq_stats::produce::Config::new(origin)
			.with_prefix(prefix)
			.with_node(node)
			.with_depth(depth)
			.with_roots(roots);
		if let Some(interval) = interval {
			config = config.with_interval(interval);
		}
		if let Some(linger) = linger {
			config = config.with_linger(linger);
		}
		let (producer, publisher) = moq_stats::Producer::new(config)?;
		Ok((producer, Some(publisher)))
	}
}
