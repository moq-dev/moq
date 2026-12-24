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
	/// handshake timeout, and reset secret (deriving its own key from it), and has
	/// no TCP or WebSocket counterpart.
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
	/// versions, timeout, and reset secret under a label of its own, with this address
	/// and identity and none of its stream listeners, preferred addresses, or QUIC-LB encoding.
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
		// Its own reset key: neither port's tokens are valid for the other's connections.
		// Extending the public label keeps the two apart whatever an embedder set.
		let label = public.reset.label.as_deref().unwrap_or_default();
		listen.reset.label = Some(format!("cluster{label}"));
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
mod test;
