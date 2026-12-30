//! The relay's public listener.

use serde::{Deserialize, Serialize};

/// The relay's `[listen]` section: what to listen on, and how clients keep reaching this
/// relay when others share its address.
///
/// Flattens both halves into one section, so a file writes `bind` and `lb` side by side. A
/// key neither one knows is refused, as each refuses on its own.
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(try_from = "File")]
#[non_exhaustive]
pub struct Config {
	/// The listeners, and how they are trusted.
	#[usage(flatten)]
	#[serde(flatten)]
	pub config: moq_tokio::listen::Config,

	/// Preferred addresses and QUIC-LB (`--listen-preferred-*`, `--listen-lb-*`).
	#[usage(flatten)]
	#[serde(flatten)]
	pub routing: moq_tokio::listen::Routing,
}

/// What a [`Config`] deserializes through: `deny_unknown_fields` cannot see past `flatten`,
/// so the keys neither half took land in `unknown` and are refused here.
#[derive(Deserialize)]
struct File {
	#[serde(flatten)]
	config: moq_tokio::listen::Config,
	#[serde(flatten)]
	routing: moq_tokio::listen::Routing,
	#[serde(flatten)]
	unknown: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

impl TryFrom<File> for Config {
	type Error = String;

	fn try_from(file: File) -> Result<Self, Self::Error> {
		if let Some(key) = file.unknown.keys().next() {
			return Err(format!("unknown field `{key}`"));
		}
		Ok(Self {
			config: file.config,
			routing: file.routing,
		})
	}
}

impl Config {
	/// Every released spelling this section was parsed from, each paired with what replaced it.
	pub(crate) fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = self.config.deprecated();
		found.extend(self.routing.deprecated());
		found
	}
}
