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

/// How the relay collects traffic and session counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, usage_rs::ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Mode {
	/// Disable traffic collection.
	Off,
	/// Collect node totals for internal /metrics under the default tier, without publishing.
	Aggregate,
	/// Publish detailed stats and expose per-tier totals on /metrics.
	Full,
}

/// Configuration for the relay's stats collection.
///
/// Set `mode = "full"` or `enabled = true` to attach a [`moq_stats::Producer`] to every session
/// the relay accepts (and every cluster dial). For every root a session is scoped to and
/// every prefix its grant lets it read, called a level, the producer publishes a
/// `<level>/<prefix>/node/<node>` broadcast (or `<level>/<prefix>/node` when [`Self::node`]
/// is unset) on the cluster origin while such a session lives: a grant to read a path reads its
/// stats, and no others'. It covers the traffic on the paths at or beneath the level, named
/// relative to it, and the sessions scoped to it or beneath it. It carries a `totals.json`
/// track of per-tier totals, one `<bucket>/bucket.<epoch>.json`
/// track per [`Self::depth`] bucket with its per-path traffic and per-label
/// sessions, and presence and prefix tracks, each a compressed JSON track built only while
/// someone reads it; see `moq_stats` for the wire format and per-field semantics.
///
/// No broadcast covers the whole node, even for a session that may read all of it. Read its
/// totals from `/metrics`, or hold [`Registry::level`](moq_net::stats::Registry::level) for the
/// empty path on [`Cluster::stats`](crate::cluster::Cluster::stats).
///
/// No session publishes over this node's stats, and only a cluster link publishes other stats
/// or anything else beneath `<prefix>` at any depth.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Select off, aggregate (internal /metrics only), or full (also publish stats).
	/// Defaults to full when stats-enabled is true, else aggregate when internal-listen
	/// is set, so /metrics counts traffic, and off otherwise. Only mode=off opts out.
	/// [`Relay::load`](crate::Relay::load) applies this default; an embedder pairing
	/// [`Cluster::new`](crate::cluster::Cluster::new) with its own internal listener
	/// sets the mode itself.
	#[usage(long = "stats-mode", env = "MOQ_STATS_MODE", setting = "stats.mode", value_enum)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mode: Option<Mode>,

	/// Enable full publishing. Conflicts with explicit off or aggregate mode.
	#[deprecated(note = "use stats.mode = Mode::Full instead")]
	#[usage(
		long = "stats-enabled",
		env = "MOQ_STATS_ENABLED",
		setting = "stats.enabled",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub enabled: Option<bool>,

	/// Stats broadcast prefix, beneath each level and excluded from media totals at any depth in
	/// both collection modes. Defaults to `.stats`. Future stats categories (e.g. host-level node stats)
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
	/// path. Required when publishing stats on a clustered relay, and on a
	/// relay that only accepts peer dials, since its dialers see every peer's
	/// broadcast; otherwise it may be unset.
	#[usage(long = "stats-node", env = "MOQ_STATS_NODE", setting = "stats.node")]
	pub node: Option<String>,

	/// Number of leading broadcast-path segments to bucket stats by, one
	/// `<bucket>/bucket.<epoch>.json` track per bucket on each level's broadcast. Defaults
	/// to 0: a single `bucket.<epoch>.json` track for the whole level. Segments count from
	/// the start of the full path, so a level at least this deep has one bucket. With 2, the
	/// `acme` level has a track per second segment (e.g. per room), so a consumer
	/// subscribes to just that bucket rather than slurping the whole level's.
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
	/// returns after it is a new track instance counted from zero. Applies to
	/// buckets at `depth` 1 or more, and to a level's broadcast being read once its
	/// last session leaves. See [`moq_stats::produce::Config::linger`].
	#[usage(long = "stats-linger", env = "MOQ_STATS_LINGER", setting = "stats.linger")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub linger: Option<moq_tokio::cli::Duration>,

	/// Most distinct named tiers (from grants and `cluster.tier`) in full mode, at least 1.
	/// Defaults to 64.
	///
	/// A tier keeps its slot until the relay restarts, even once unused. Past the limit,
	/// a session or HTTP request whose grant names a new tier is refused as forbidden, and
	/// a live session whose grant moves to one is closed. The default tier takes no slot.
	/// Unset keeps the limit of an embedder's registry.
	#[usage(long = "stats-max-tiers", env = "MOQ_STATS_MAX_TIERS", setting = "stats.max_tiers")]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_tiers: Option<usize>,

	/// Most paths counted apart directly beneath any one prefix in full mode, with 33 times as
	/// many beneath any one level in all. Defaults to 256.
	///
	/// Past either, a new path is counted on its prefix's own entry, so totals stay exact however
	/// many paths peers name. Nothing is rolled up past a level a session holds. Zero counts by
	/// level alone. Unset keeps the limit of an embedder's registry.
	#[usage(
		long = "stats-max-entries-per-prefix",
		env = "MOQ_STATS_MAX_ENTRIES_PER_PREFIX",
		setting = "stats.max_entries_per_prefix"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub max_entries_per_prefix: Option<usize>,
}

/// What an embedder's stats collect and observe, beside what its [`Config`] says.
#[derive(Default)]
pub(crate) struct Hooks {
	pub registry: moq_net::stats::Config,
	pub observer: Option<moq_stats::produce::Observer>,
}

#[expect(
	deprecated,
	reason = "the legacy stats.enabled field remains as a compatibility input"
)]
impl Default for Config {
	fn default() -> Self {
		Self {
			mode: None,
			enabled: None,
			prefix: ".stats".into(),
			interval: None,
			node: None,
			depth: 0,
			linger: None,
			max_tiers: None,
			max_entries_per_prefix: None,
		}
	}
}

#[expect(
	deprecated,
	reason = "the legacy stats.enabled field remains as a compatibility input"
)]
impl Config {
	fn enabled(&self) -> bool {
		self.enabled.unwrap_or_default()
	}

	fn mode(&self) -> Mode {
		self.mode.unwrap_or(if self.enabled() { Mode::Full } else { Mode::Off })
	}

	/// Collect aggregate totals when an internal listener will serve `/metrics` and
	/// neither `mode` nor `enabled` chose otherwise, so its counters are not all zero.
	#[cfg(all(feature = "web", feature = "metrics"))]
	pub(crate) fn default_mode(&mut self, internal: bool) {
		if internal && self.mode.is_none() && !self.enabled() {
			self.mode = Some(Mode::Aggregate);
		}
	}

	/// The publish interval; `None` keeps the producer's default.
	pub(crate) fn interval(&self) -> Option<Duration> {
		self.interval.map(Into::into)
	}

	/// The linger after command-line overrides; `None` keeps the producer's default.
	pub fn linger(&self) -> Option<Duration> {
		self.linger.map(Into::into)
	}

	/// Refuse stats on a clustered relay without a node name: every node would
	/// publish the same `<level>/<prefix>/node` broadcasts and the origin keeps only one.
	/// Run by both `Config::resolve` and [`Cluster::new`](crate::cluster::Cluster::new),
	/// which embedders call directly.
	pub(crate) fn check(&self, cluster: &crate::cluster::Config) -> anyhow::Result<Option<crate::cluster::StatsPaths>> {
		anyhow::ensure!(self.max_tiers != Some(0), "stats.max_tiers must be at least 1");
		if self.mode() != Mode::Off {
			self.prefix()?;
		}
		if self.mode() != Mode::Full {
			anyhow::ensure!(
				!self.enabled(),
				"--stats-enabled conflicts with --stats-mode=off or aggregate"
			);
			return Ok(None);
		}
		// A malformed node was set, so it gets its own error rather than the missing-flag one.
		let node = self
			.node
			.as_deref()
			.map(Path::new)
			.transpose()
			.context("invalid stats.node")?;
		let named = node.as_ref().is_some_and(|node| !node.is_empty());
		let prefix = Path::new(&self.prefix).context("invalid stats.prefix")?;
		let own = prefix
			.join(&Path::from_static("node"))
			.and_then(|own| own.join(&node.unwrap_or_default()))
			.context("stats.node is too long")?;
		let paths = crate::cluster::StatsPaths { prefix, own, named };
		if cluster.dials_statics() || cluster.node.is_some() || cluster.lan.enabled() {
			paths.check_clustered()?;
		}
		Ok(Some(paths))
	}

	/// Refuse a hook this mode never calls. Run beside [`check`](Self::check).
	pub(crate) fn check_hooks(&self, hooks: &Hooks) -> anyhow::Result<()> {
		anyhow::ensure!(
			hooks.observer.is_none() || self.mode() == Mode::Full,
			"a stats observer requires stats.mode=full"
		);
		Ok(())
	}

	fn prefix(&self) -> anyhow::Result<moq_net::Prefix> {
		let prefix: moq_net::Prefix = self.prefix.parse().context("invalid stats.prefix")?;
		anyhow::ensure!(!prefix.is_empty(), "stats.prefix must not be empty");
		Ok(prefix)
	}

	/// Build a [`moq_stats::Producer`] and its [`moq_stats::Publisher`] from this
	/// config, publishing on `origin`.
	///
	/// Only full mode creates a publisher, so [`Cluster::new`](crate::cluster::Cluster::new) can build
	/// one unconditionally, keep the producer, and run any publisher on its driver. Fails on an
	/// interval under 1 ms or an empty prefix.
	pub(crate) fn build(
		self,
		hooks: Hooks,
		origin: origin::Producer,
	) -> anyhow::Result<(moq_stats::Producer, Option<moq_stats::Publisher>)> {
		self.check_hooks(&hooks)?;
		let Hooks { mut registry, observer } = hooks;
		if self.mode() == Mode::Off {
			return Ok((moq_stats::Producer::disabled(), None));
		}
		if let Some(max) = self.max_tiers {
			registry.max_tiers = max;
		}
		if let Some(max) = self.max_entries_per_prefix {
			registry.max_entries_per_prefix = max;
		}
		let prefix = self.prefix()?;
		if self.mode() == Mode::Aggregate {
			// Other nodes may publish stats even when this node only collects them.
			let config = registry.with_exclude_nested(prefix);
			return Ok((
				moq_stats::Producer::from_registry(moq_net::stats::Registry::aggregate(config)),
				None,
			));
		}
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
		tracing::info!(%prefix, ?interval, node = ?node, depth, ?linger, "stats publishing enabled");
		let mut config = moq_stats::produce::Config::new(origin)
			.with_registry(registry)
			.with_prefix(prefix)
			.with_node(node)
			.with_depth(depth);
		if let Some(observer) = observer {
			config = config.with_observer(observer);
		}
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
