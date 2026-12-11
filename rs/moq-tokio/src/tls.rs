//! TLS trust, certificates, and keys, split by role: [`moq_crypto::tls`], re-exported.
//!
//! [`Connect`] (`--connect-tls-*`) picks who to trust: system roots, custom roots,
//! a pinned SHA-256 fingerprint, or nothing at all. [`Listen`] (`--listen-tls-*`)
//! supplies the certificate chain to serve, loaded from disk or self-signed on
//! startup, and optionally the roots that authenticate mTLS clients.
//!
//! With the `watch` feature (on by default), certificates, keys, and custom root CAs
//! loaded from disk are hot reloaded for new handshakes; without it they are read once.
//! [`Certificates`] reads the current served set back out.

// Enumerated rather than globbed, so a new `pub` item in moq-crypto doesn't silently join this API.
#[cfg(target_os = "android")]
pub use moq_crypto::tls::init_android;
pub use moq_crypto::tls::{
	Certificates, Connect, Error, Identity, KeyLog, Listen, PeerIdentity, Result, Serve, parse_fingerprint,
};

#[cfg(test)]
#[path = "tls/test.rs"]
mod test;

/// A listener serving a self-signed certificate for `localhost`.
#[cfg(test)]
pub(crate) fn generated() -> Listen {
	let mut listen = Listen::default();
	listen.generate = vec!["localhost".into()];
	listen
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
/// `--connect-tls-fingerprint` must never be weakened by an attacker-controlled
/// plaintext fetch, and there is nothing to bootstrap when verification is
/// disabled. With CA roots (the default), `http://` is the deliberate
/// per-connection way to pin a self-signed relay, so it is allowed.
pub(crate) fn allows_http_bootstrap(connect: &Connect) -> bool {
	connect.fingerprint.is_empty() && !connect.insecure.unwrap_or_default()
}

/// Whether a dial presents an mTLS client certificate.
pub(crate) fn has_client_cert(connect: &Connect) -> bool {
	connect.identity.is_some() || connect.cert.is_some()
}

/// Whether `listen` names any certificate source or client-auth policy, which a shared
/// [`Serve`] would conflict with.
pub(crate) fn configured(listen: &Listen) -> bool {
	!listen.cert.is_empty()
		|| !listen.key.is_empty()
		|| !listen.generate.is_empty()
		|| !listen.root.is_empty()
		|| listen.require
		|| listen.identity.is_some()
}
