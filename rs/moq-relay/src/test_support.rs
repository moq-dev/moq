//! A programmatic relay fixture for downstream integration tests.

use anyhow::Context as _;
use std::net::SocketAddr;

use crate::{Builder, Config, Relay};

/// A bound relay with generated TLS and ephemeral QUIC and HTTP ports.
pub struct TestRelay {
	/// The assembled relay; call `run` to start serving.
	pub relay: Relay,
	/// The bound QUIC address.
	pub quic: SocketAddr,
	/// The bound HTTP address.
	pub http: SocketAddr,
	/// The SHA-256 fingerprint of the generated TLS certificate.
	pub fingerprint: String,
	/// The URL for dialing the relay over QUIC.
	pub url: url::Url,
}

/// The [`Config`] [`test_relay`] starts: ephemeral loopback ports, a generated
/// certificate, public access to every path, and an unbounded cache.
///
/// Adjust it, such as `stats.mode = Some(stats::Mode::Aggregate)`, then pass it to [`TestRelay::start`].
pub fn test_config() -> Config {
	let mut config = Config::default();
	config.drain_timeout = Some(std::time::Duration::ZERO.into());
	config.listen.config.bind = Some("127.0.0.1:0".parse().expect("valid address"));
	config.listen.config.tls.generate = vec!["localhost".into()];
	config.web.http.listen = Some(SocketAddr::from(([127, 0, 0, 1], 0)));
	config.auth.public = vec![moq_auth::Prefix::all()];
	// The default governor follows the host's free memory, so what a test's relay keeps would
	// depend on what else the machine runs.
	config.cache.headroom = Some("none".parse().expect("valid size"));
	config
}

/// Bind a public test relay on ephemeral loopback ports without TOML or port probes.
///
/// It ignores SIGINT and SIGTERM, which reach every relay in a `cargo test`
/// process, so a sibling test raising one cannot stop it; fire
/// [`Relay::shutdown_trigger`] instead. Start from [`test_config`] with
/// [`TestRelay::start`] to change the configuration.
pub async fn test_relay() -> anyhow::Result<TestRelay> {
	TestRelay::start(test_config()).await
}

impl TestRelay {
	/// Load a relay from a [`Config`], or a [`Builder`] with hooks on it. Either must keep
	/// the QUIC and HTTP listeners and the generated certificate that [`test_config`] sets.
	/// Stats it enables are read through `relay.cluster().stats`.
	pub async fn start(relay: impl Into<Builder>) -> anyhow::Result<Self> {
		let relay = relay.into().load().await?.with_signals(false);
		let quic = relay.quic_addr().context("relay has no QUIC listener")?;
		let http = relay.web_addrs().http.context("relay has no HTTP listener")?;
		let fingerprint = relay
			.web()
			.certificate_fingerprints()
			.into_iter()
			.next()
			.context("relay generated no certificate")?;
		let url = format!("https://{quic}/").parse()?;
		Ok(Self {
			relay,
			quic,
			http,
			fingerprint,
			url,
		})
	}
}

/// How a listener whose clients may send `window` bytes takes tunnel links for `cluster`, as the
/// relay's own listeners do. `None` unless [`Options::kixel`](crate::cluster::Options::kixel)
/// enables them.
#[cfg(feature = "_kixel")]
pub fn links(cluster: &crate::cluster::Cluster, window: u64) -> Option<moq_tokio::link::Config> {
	cluster.links(window)
}

/// Serve whatever a listener with [`links`] accepted, as the relay's own listeners do.
#[cfg(feature = "_kixel")]
pub fn accepted(
	peer: moq_tokio::server::Peer,
	cluster: crate::cluster::Cluster,
	auth: crate::auth::Auth,
) -> crate::Connection {
	crate::Connection::peer(peer, cluster, auth)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn fixture_binds_ephemeral_ports_and_reports_ready() {
		moq_tokio::crypto::install_default();
		let fixture = test_relay().await.expect("load test relay");
		assert_ne!(fixture.quic.port(), 0);
		assert_ne!(fixture.http.port(), 0);
		assert_eq!(fixture.relay.web_addrs().http, Some(fixture.http));
		assert_eq!(fixture.fingerprint.len(), 64);
		let ready = fixture.relay.ready();
		let trigger = fixture.relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(fixture.relay.run()));
		ready.wait().await.expect("relay ready");
		let served = reqwest::get(format!("http://{}/certificate.sha256", fixture.http))
			.await
			.expect("fetch fingerprint")
			.text()
			.await
			.expect("read fingerprint");
		assert_eq!(served.trim(), fixture.fingerprint);
		trigger.start();
		running.await.expect("run task").expect("run success");
	}

	#[tokio::test]
	async fn config_enables_stats() {
		moq_tokio::crypto::install_default();
		let off = test_relay().await.expect("load test relay");
		assert!(!off.relay.cluster().stats.is_enabled());

		let mut config = test_config();
		config.stats.mode = Some(crate::stats::Mode::Aggregate);
		let on = TestRelay::start(config).await.expect("load stats relay");
		assert!(on.relay.cluster().stats.is_enabled());
	}
}
