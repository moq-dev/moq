//! TLS trust, certificates, and keys, split by role: [`moq_crypto::tls`], re-exported.
//!
//! [`Connect`] picks who to [`Trust`]: system roots, custom roots, a pinned SHA-256
//! fingerprint, or anyone at all. [`Connect::leaf_pins`] can further restrict any trust policy
//! to a set of leaf fingerprints while retaining chain and hostname verification. [`Listen`] supplies the certificate chain to serve, loaded
//! from disk or self-signed on startup, and its [`ClientAuth`] optionally authenticates mTLS
//! clients. [`cli`] holds the flat `--connect-tls-*` and `--listen-tls-*` settings that
//! convert into them, as [`connect::Config`](crate::connect::Config) and
//! [`listen::Config`](crate::listen::Config) carry them.
//!
//! With the `watch` feature (on by default), certificates, keys, and custom root CAs
//! loaded from disk are hot reloaded for new handshakes; without it they are read once.
//! [`Certificates`] reads the current served set back out.

// Enumerated rather than globbed, so a new `pub` item in moq-crypto doesn't silently join this API.
#[cfg(target_os = "android")]
pub use moq_crypto::tls::init_android;
pub use moq_crypto::tls::{
	Certificate, Certificates, ClientAuth, ClientIdentity, Connect, Error, Identity, KeyLog, LeafPins, Listen,
	PeerIdentity, ReloadTrigger, Result, Serve, Trust, cli, parse_fingerprint,
};

#[cfg(test)]
#[path = "tls/test.rs"]
mod test;

/// The flags of a listener serving a self-signed certificate for `localhost`.
#[cfg(test)]
pub(crate) fn generated() -> cli::Listen {
	let mut listen = cli::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen
}

/// The policy [`generated`] loads.
#[cfg(test)]
pub(crate) fn serve() -> Serve {
	Listen::try_from(generated()).unwrap().load().unwrap()
}

/// A dialer trusting `trust`.
#[cfg(test)]
pub(crate) fn trusting(trust: Trust) -> Connect {
	let mut connect = Connect::default();
	connect.trust = trust;
	connect
}

/// Refuse a TLS server name no handshake can use, so a dial fails before it connects rather than on every retry.
pub(crate) fn server_name(name: &str) -> Result<()> {
	match rustls::pki_types::ServerName::try_from(name) {
		Ok(_) => Ok(()),
		Err(_) => Err(Error::InvalidHostName(name.to_string())),
	}
}

/// Whether an insecure `http://` certificate-fingerprint bootstrap may be honored for a
/// connection.
///
/// Only when no stronger verification is configured: an explicit
/// [`Trust::Fingerprints`] must never be weakened by an attacker-controlled
/// plaintext fetch, and there is nothing to bootstrap when verification is
/// disabled. With CA roots (the default), `http://` is the deliberate
/// per-connection way to pin a self-signed relay, so it is allowed.
pub(crate) fn allows_http_bootstrap(connect: &Connect) -> bool {
	connect.leaf_pins.is_none() && !matches!(connect.trust, Trust::Fingerprints(_) | Trust::Insecure)
}

/// Whether a dial presents an mTLS client certificate.
pub(crate) fn has_client_cert(connect: &Connect) -> bool {
	!matches!(connect.identity, ClientIdentity::None)
}
