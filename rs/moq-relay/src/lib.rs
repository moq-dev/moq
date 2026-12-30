//! Embeddable MoQ relay for connecting publishers to subscribers.
//!
//! The relay is content-agnostic: it forwards live data without
//! interpreting it, so it works equally well for media, sensor telemetry,
//! or any other stream. Clustering and authentication work with no default
//! features. The standalone binary requires all four default features:
//!
//! - `web` serves HTTP, HTTPS, WebSocket, and the internal HTTP endpoints.
//! - `metrics` adds OpenMetrics text at `/metrics` to the internal listener.
//! - `toml` loads configuration files under CLI and environment overrides.
//! - `uring` enables io_uring workers on supported Linux targets.
//!
//! [`Relay::load`] assembles every piece from a [`Config`], and [`Relay::builder`] adds
//! what no flag or file can say, such as a crypto provider. Embedders clone the
//! application handles they need, mount extra routes, and call [`Relay::run`],
//! which keeps the listeners, workers, and shutdown joins. `main.rs` is a thin
//! wrapper over the two.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]
#![cfg_attr(not(test), warn(clippy::panic))]
pub mod auth;
mod builder;
pub mod cache;
/// Joining other relays into a cluster that shares one origin.
pub mod cluster;
mod config;
mod connection;
mod critical;
#[cfg(feature = "web")]
mod fetch;
pub mod handoff;
mod http_client;
mod incoming;
#[cfg(feature = "web")]
pub mod internal;
#[cfg(feature = "_kixel")]
pub mod kixel;
#[cfg(not(feature = "_kixel"))]
#[expect(dead_code, reason = "only `_kixel` exposes it")]
mod kixel;
pub mod limits;
pub mod listen;
#[cfg(feature = "web")]
pub mod listener;
mod nodes;
mod refusals;
mod relay;
pub mod runtime;
pub mod session;
pub mod shutdown;
#[cfg(feature = "_test")]
pub mod sim;
mod size;
pub mod stats;
mod task;
#[cfg(feature = "_test")]
mod test_support;
#[cfg(uring)]
pub(crate) mod uring;
/// The HTTP/HTTPS server: health, certificate fingerprint, announcements, fetch, and WebSocket sessions.
#[cfg(feature = "web")]
pub mod web;
#[cfg(feature = "web")]
mod websocket;

/// The shared default stream limit for MoQ clients and relays.
pub use moq_tokio::quic::DEFAULT_MAX_STREAMS;
/// Connection ID generation hooks for embedders that steer relay sockets.
pub use moq_tokio::quic::{CidGenerator, Cids, ConnectionId, RandomConnectionIdGenerator, Shard};

/// Default drain window for a shutdown GOAWAY: how long an accepted session may
/// keep running after being told to leave, before being force-closed with
/// [`moq_net::SessionError::GoawayTimeout`].
pub const DEFAULT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolve an optional stats tier label. An absent or empty label selects the
/// default unprefixed tier.
fn configured_tier(label: Option<String>) -> Result<moq_net::stats::Tier, moq_net::path::Error> {
	match label {
		Some(label) => Ok(moq_net::stats::Tier::new(moq_net::Path::new(&label)?)),
		None => Ok(Default::default()),
	}
}

// Enumerated rather than globbed, so the root surface is a deliberate list and a
// new `pub` item in these modules doesn't silently join it.
pub use builder::Builder;
pub use config::{Config, Parsed, spec};
pub use connection::{Connection, supervise};
#[cfg(feature = "_test")]
pub use incoming::Accepted;
pub use relay::{DrainGuard, Ready, Relay};
pub use size::Size;
#[cfg(feature = "_test")]
pub use test_support::{TestRelay, test_config, test_relay};
#[cfg(all(feature = "_test", feature = "_kixel"))]
pub use test_support::{accepted, links};

/// The relay settings registry for composing a binary's CLI and TOML merge.
pub fn settings() -> usage_rs::config::Registry {
	config::registry()
}
