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
//! Certificate fingerprints and the mDNS proofs need a TLS 1.3 SHA-256 suite. QUIC needs
//! TLS13_AES_128_GCM_SHA256 with QUIC support, and a QUIC server also TLS13_AES_256_GCM_SHA384;
//! a client that dials no QUIC needs neither.

pub(crate) use moq_crypto::provider::Sha256;
pub use moq_crypto::provider::{Provider, install_default, provider};

/// The provider's SHA-256 primitives, which certificate fingerprints and the mDNS proofs use.
pub(crate) fn sha(provider: &rustls::crypto::CryptoProvider) -> Result<Sha256, crate::tls::Error> {
	Sha256::new(provider).ok_or(crate::tls::Error::NoSha256)
}

/// Whether `provider` can run QUIC: its Initial packets need TLS13_AES_128_GCM_SHA256 with QUIC
/// support.
pub(crate) fn runs_quic(provider: &rustls::crypto::CryptoProvider) -> bool {
	provider.cipher_suites.iter().any(|suite| {
		suite.suite() == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
			&& suite.tls13().is_some_and(|suite| suite.quic.is_some())
	})
}

/// The SHA-256 digest of `data` on the process's provider.
#[cfg(test)]
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
	sha(&provider()).unwrap().hash(data)
}
