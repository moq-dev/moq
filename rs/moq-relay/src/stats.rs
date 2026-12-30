//! Traffic and session counters for the internal `/metrics` endpoint.

use serde::{Deserialize, Serialize};

/// How the relay collects traffic and session counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, usage_rs::ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Mode {
	/// Disable traffic collection.
	Off,
	/// Count all traffic together under the default tier, including hidden paths.
	Aggregate,
}

/// Standalone collection settings. Embedders can supply a registry with
/// [`Builder::with_stats`](crate::Builder::with_stats) instead.
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Collect aggregate totals for /metrics or turn collection off.
	/// Defaults to aggregate when internal.listen is set and off otherwise.
	#[usage(long = "stats-mode", env = "MOQ_STATS_MODE", setting = "stats.mode", value_enum)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mode: Option<Mode>,
}
