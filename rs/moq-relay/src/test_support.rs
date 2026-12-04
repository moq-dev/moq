//! A programmatic relay fixture for downstream integration tests.

use anyhow::Context as _;
use std::net::SocketAddr;

use crate::{Config, Relay};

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
/// certificate, and public access to every path.
///
/// It also accepts the work-in-progress moq-lite-07, for a client that opts in.
/// Adjust it, such as `stats.enabled = true`, then pass it to [`TestRelay::start`].
pub fn test_config() -> Config {
	let mut config = Config::default();
	config.drain_timeout = Some(std::time::Duration::ZERO.into());
	config.listen.bind = Some("127.0.0.1:0".parse().expect("valid address"));
	config.listen.version = std::iter::once("moq-lite-07-wip".parse().expect("valid version"))
		.chain(moq_net::Versions::default().iter().copied())
		.collect();
	config.listen.tls.generate = vec!["localhost".into()];
	config.web.http.listen = Some(SocketAddr::from(([127, 0, 0, 1], 0)));
	config.auth.public = vec![moq_auth::Prefix::all()];
	config
}

/// Bind a public test relay on ephemeral loopback ports without TOML or port probes.
///
/// It also accepts the work-in-progress moq-lite-07, for a client that opts in.
/// It ignores SIGINT and SIGTERM, which reach every relay in a `cargo test`
/// process, so a sibling test raising one cannot stop it; fire
/// [`Relay::shutdown_trigger`] instead. Start from [`test_config`] with
/// [`TestRelay::start`] to change the configuration.
pub async fn test_relay() -> anyhow::Result<TestRelay> {
	TestRelay::start(test_config()).await
}

impl TestRelay {
	/// Load a relay from `config`, which must keep the QUIC and HTTP listeners and the
	/// generated certificate that [`test_config`] sets. Stats it enables are read through
	/// [`Relay::stats`].
	pub async fn start(config: Config) -> anyhow::Result<Self> {
		let relay = Relay::load(config).await?.with_signals(false);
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
		let running = tokio::spawn(fixture.relay.run());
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
		assert!(!off.relay.stats().registry().is_enabled());

		let mut config = test_config();
		config.stats.enabled = true;
		let on = TestRelay::start(config).await.expect("load stats relay");
		assert!(on.relay.stats().registry().is_enabled());
	}
}
