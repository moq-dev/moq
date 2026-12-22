//! The cluster's own QUIC listener, apart from the public `--listen`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A QUIC listener for cluster peers alone: every client must present a
/// certificate chaining to [`root`](Self::root), so the public listener need
/// ask no client for one.
#[serde_with::serde_as]
#[derive(usage_rs::Args, Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Maximum simultaneous pre-handshake connections accepted from one source IPv4 address or
	/// IPv6 /64 prefix.
	/// Address validation is always enabled for the cluster listener.
	#[usage(
		name = "cluster-listen-max-handshakes-per-source",
		long = "cluster-listen-max-handshakes-per-source",
		env = "MOQ_CLUSTER_LISTEN_MAX_HANDSHAKES_PER_SOURCE",
		setting = "cluster.listen.max_handshakes_per_source",
		default = "4"
	)]
	#[serde(skip_serializing_if = "is_default_max_handshakes_per_source")]
	pub max_handshakes_per_source: usize,
	/// Override the process-default rustls provider for this cluster listener.
	#[usage(skip)]
	#[serde(skip)]
	pub provider: Option<moq_tokio::crypto::Provider>,

	/// Listen for cluster peers over QUIC (UDP) on this address, apart from
	/// `--listen`. A client presenting no certificate that chains to
	/// `--cluster-listen-root` is refused at the TLS handshake. Peers reach it
	/// by naming its port in the URL they dial. It shares `--listen`'s versions,
	/// handshake timeout, and reset secret, and has no TCP or WebSocket
	/// counterpart.
	#[usage(
		name = "cluster-listen",
		long = "cluster-listen",
		env = "MOQ_CLUSTER_LISTEN",
		setting = "cluster.listen.bind"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bind: Option<moq_tokio::listen::Bind>,

	/// Certificate(s) the cluster listener serves, defaulting with the key to the listen.tls files.
	#[usage(
		name = "cluster-listen-cert",
		long = "cluster-listen-cert",
		delimiter = ',',
		env = "MOQ_CLUSTER_LISTEN_CERT",
		setting = "cluster.listen.cert"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub cert: Vec<PathBuf>,

	/// The private key for each `--cluster-listen-cert`, in the same order.
	#[usage(
		name = "cluster-listen-key",
		long = "cluster-listen-key",
		delimiter = ',',
		env = "MOQ_CLUSTER_LISTEN_KEY",
		setting = "cluster.listen.key"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "key"))]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub key: Vec<PathBuf>,

	/// PEM root CA(s) every client of the cluster listener must chain to,
	/// reloaded for new handshakes when the files change.
	#[usage(
		name = "cluster-listen-root",
		long = "cluster-listen-root",
		delimiter = ',',
		env = "MOQ_CLUSTER_LISTEN_ROOT",
		setting = "cluster.listen.root"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub root: Vec<PathBuf>,
}

fn is_default_max_handshakes_per_source(value: &usize) -> bool {
	*value == Config::default().max_handshakes_per_source
}

const DEFAULT_MAX_HANDSHAKES_PER_SOURCE: usize = 4;

impl Default for Config {
	fn default() -> Self {
		Self {
			provider: None,
			bind: None,
			cert: Vec::new(),
			key: Vec::new(),
			root: Vec::new(),
			max_handshakes_per_source: DEFAULT_MAX_HANDSHAKES_PER_SOURCE,
		}
	}
}

// Like web::Https, these settings only forward the provider to the TLS builder.
impl std::panic::UnwindSafe for Config {}
impl std::panic::RefUnwindSafe for Config {}

impl Config {
	/// Refuse a listener that would serve no identity or admit a client
	/// without a certificate, and identity settings with no listener to use them.
	pub(crate) fn check(&self) -> anyhow::Result<()> {
		if self.bind.is_none() {
			anyhow::ensure!(
				self.provider.is_none(),
				"cluster.listen.provider needs --cluster-listen"
			);
			anyhow::ensure!(
				self.cert.is_empty() && self.key.is_empty() && self.root.is_empty(),
				"--cluster-listen-cert, --cluster-listen-key, and --cluster-listen-root need --cluster-listen"
			);
			return Ok(());
		}
		anyhow::ensure!(
			!self.cert.is_empty() && self.cert.len() == self.key.len(),
			"--cluster-listen needs --cluster-listen-cert and --cluster-listen-key in pairs (both default to --listen-tls-cert and --listen-tls-key)"
		);
		anyhow::ensure!(
			!self.root.is_empty(),
			"--cluster-listen needs --cluster-listen-root: it refuses every client without a certificate"
		);
		anyhow::ensure!(
			self.max_handshakes_per_source > 0,
			"cluster.listen.max_handshakes_per_source must be greater than zero"
		);
		Ok(())
	}

	/// The cluster listener's accept side, or `None` when unset: `public`'s
	/// versions, timeout, and reset secret, with this address and identity and
	/// none of its stream listeners, preferred addresses, or QUIC-LB encoding.
	pub(crate) fn server(&self, public: &moq_tokio::listen::Config) -> Option<moq_tokio::listen::Config> {
		let bind = self.bind.clone()?;
		let mut listen = public.clone();
		listen.bind = Some(bind);
		listen.tcp = Default::default();
		#[cfg(unix)]
		{
			listen.unix = Default::default();
		}
		listen.preferred_v4 = None;
		listen.preferred_v6 = None;
		listen.lb = Default::default();
		listen.pre_handshake = Some(moq_tokio::listen::PreHandshake {
			max_per_source: std::num::NonZeroUsize::new(self.max_handshakes_per_source)
				.expect("cluster listener admission was validated"),
		});
		let mut tls = moq_tokio::tls::Listen::default();
		tls.provider = self.provider.clone();
		tls.cert = self.cert.clone();
		tls.key = self.key.clone();
		tls.root = self.root.clone();
		tls.require = true;
		listen.tls = tls;
		Some(listen)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn listen() -> Config {
		Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			cert: vec!["cluster.crt".into()],
			key: vec!["cluster.key".into()],
			root: vec!["ca.pem".into()],
			..Default::default()
		}
	}

	/// Each half-configured listener is refused, naming what it lacks.
	#[test]
	fn check_refuses_a_partial_listener() {
		listen().check().unwrap();
		Config::default().check().unwrap();
		assert!(
			Config {
				provider: Some(moq_tokio::crypto::provider()),
				..Default::default()
			}
			.check()
			.is_err()
		);

		let refuse = |config: Config, expected: &str| {
			let error = config.check().expect_err(expected).to_string();
			assert!(error.contains(expected), "{error}");
		};
		let mut config = listen();
		config.root.clear();
		refuse(config, "needs --cluster-listen-root");
		let mut config = listen();
		config.cert.clear();
		refuse(config, "needs --cluster-listen-cert");
		let mut config = listen();
		config.key.clear();
		refuse(config, "needs --cluster-listen-cert");
		let mut config = listen();
		config.bind = None;
		refuse(config, "need --cluster-listen");
		let mut config = listen();
		config.max_handshakes_per_source = 0;
		refuse(config, "must be greater than zero");
	}

	/// The listener requires a certificate and drops what belongs to the public port.
	#[test]
	fn server_requires_a_certificate_and_drops_the_public_extras() {
		let mut public = moq_tokio::listen::Config::default();
		public.bind = Some("[::]:443".parse().unwrap());
		public.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		public.tls.cert = vec!["public.crt".into()];
		public.tls.root = vec!["public-ca.pem".into()];
		public.preferred_v4 = Some("192.0.2.1:443".parse().unwrap());
		public.version = vec!["moq-lite-06".parse().unwrap()];

		assert!(Config::default().server(&public).is_none());
		let mut cluster = listen();
		let provider = moq_tokio::crypto::provider();
		cluster.provider = Some(provider.clone());
		let server = cluster.server(&public).unwrap();
		assert!(std::sync::Arc::ptr_eq(server.tls.provider.as_ref().unwrap(), &provider));
		assert_eq!(server.bind, listen().bind);
		assert_eq!(server.tcp.bind, None);
		assert_eq!(server.preferred_v4, None);
		assert_eq!(server.version, public.version, "versions follow --listen");
		assert!(server.tls.require);
		assert_eq!(server.tls.cert, listen().cert);
		assert_eq!(server.tls.root, listen().root);
		assert_eq!(
			server.pre_handshake.as_ref().unwrap().max_per_source.get(),
			DEFAULT_MAX_HANDSHAKES_PER_SOURCE
		);
	}
}
