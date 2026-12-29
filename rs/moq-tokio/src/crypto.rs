//! The rustls cryptography provider native MoQ applications run on.
//!
//! Set [`crate::tls::Listen::provider`] or [`crate::tls::Connect::provider`] to choose a
//! backend per listener or dialer. Each QUIC endpoint uses the same handle as its TLS config.
//! The selected backend handles TLS, QUIC packet protection, reset and address-validation
//! tokens, certificate fingerprints and pinning, and forwarding proofs.
//!
//! A client sharing a listener's endpoint inherits its provider. Other unset providers
//! and mDNS proofs use [`provider`], the process default. MoQ installs rind
//! if none is set. To choose another default, call [`rustls::crypto::CryptoProvider::install_default`]
//! before the first use. A few operations stay on rind:
//!
//! - the QUIC Retry integrity tag, an AES-128-GCM tag under RFC 9001's published key, which
//!   rustls offers no way to compute on another provider;
//! - constant-time comparisons, which are not a provider primitive;
//! - self-signed certificate generation ([`crate::tls::Identity::generate`]), whose key is then
//!   loaded through the provider;
//! - the data-independent timing guard, which covers only rind's own calls.
//!
//! Certificate fingerprints and the mDNS proofs need a TLS 1.3 SHA-256 suite. QUIC needs
//! TLS13_AES_128_GCM_SHA256 with QUIC support, and a QUIC server also TLS13_AES_256_GCM_SHA384;
//! a client that dials no QUIC needs neither.

pub(crate) use moq_crypto::provider::Sha256;
pub use moq_crypto::provider::{Provider, install_default, provider};

/// The provider's SHA-256 primitives, which certificate fingerprints and the mDNS proofs use.
#[cfg(any(feature = "mdns", feature = "_relay", test))]
pub(crate) fn sha(provider: &rustls::crypto::CryptoProvider) -> Result<Sha256, crate::tls::Error> {
	Sha256::new(provider).ok_or(crate::tls::Error::NoSha256)
}

/// The SHA-256 digest of `data` on the process's provider.
#[cfg(test)]
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
	sha(&provider()).unwrap().hash(data)
}
