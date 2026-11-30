//! The rustls cryptography provider native MoQ applications run on.
//!
//! [`provider`] returns rustls' process default, or rind's when none is installed, so an
//! application picks its backend (ring, aws-lc-rs in FIPS mode, OpenSSL, SymCrypt, ...) by
//! installing it with [`rustls::crypto::CryptoProvider::install_default`] before building any
//! config. kuic, qmux, and moq-uring read the same handle, and a QUIC dial must run on its
//! endpoint's: build TLS configs on [`provider`] or on the endpoint's own handle.
//!
//! Everything the transports protect runs on that provider: the TLS handshake, QUIC packet and
//! header protection, address-validation and stateless reset tokens, certificate fingerprints and
//! pinning, and the forwarding and mDNS proofs. A few operations stay on rind:
//!
//! - the QUIC Retry integrity tag, an AES-128-GCM tag under RFC 9001's published key, which
//!   rustls offers no way to compute on another provider;
//! - constant-time comparisons, which are not a provider primitive;
//! - self-signed certificate generation ([`crate::tls::Identity::generate`]), whose key is then
//!   loaded through the provider;
//! - the data-independent timing guard, which covers only rind's own calls.
//!
//! The provider needs TLS13_AES_128_GCM_SHA256, and a QUIC server also TLS13_AES_256_GCM_SHA384,
//! both with QUIC support.

pub use moq_crypto::provider::{Provider, Sha256, install_default, provider};

/// The SHA-256 digest of `data` on the process's provider, as certificate fingerprints use.
///
/// Panics on a provider without TLS13_AES_128_GCM_SHA256, which TLS 1.3 requires of every
/// implementation and which no endpoint can be built without.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
	sha(&provider()).hash(data)
}

/// The provider's SHA-256 primitives, under the same requirement as [`sha256`].
pub(crate) fn sha(provider: &rustls::crypto::CryptoProvider) -> Sha256 {
	Sha256::new(provider).expect("the crypto provider lacks TLS13_AES_128_GCM_SHA256, which TLS 1.3 requires")
}
