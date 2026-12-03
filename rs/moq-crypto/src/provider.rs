//! The rustls cryptography provider the native transports run on.

use std::sync::{Arc, LazyLock};

use rustls::crypto::{
	CryptoProvider,
	hash::{Hash, HashAlgorithm},
	tls13::{Hkdf, HkdfExpander, OkmBlock},
};

/// A shared rustls crypto provider.
pub type Provider = Arc<CryptoProvider>;

/// Return rustls' process-default provider, first installing rind's, through [`per_path`], when
/// none is installed.
///
/// Every config the transports build reads this one handle, so a dial always runs on its
/// endpoint's provider. Install yours with [`CryptoProvider::install_default`] before anything
/// calls this, as rustls' own builders require: afterwards, rustls refuses another install.
pub fn provider() -> Provider {
	if let Some(installed) = CryptoProvider::get_default() {
		return installed.clone();
	}
	let rind = per_path(rind_rustls::default_provider()).expect("rind-rustls's own suites seal per path");
	// Another thread may install first, which leaves the default set all the same.
	let _ = rind.install_default();
	CryptoProvider::get_default()
		.expect("a default was just installed")
		.clone()
}

/// Return `provider` with QUIC packet keys that also seal per path, as multipath QUIC needs
/// (RFC 10069 section 2.4).
///
/// [`provider`] installs rind's this way; apply it to a rind-based provider you install yourself
/// for multipath to stay available. Each of rind-rustls's TLS 1.3 suites becomes a static copy whose
/// packet keys seal per path on the same AEAD, path 0 exactly as before, keeping rind-rustls's header
/// protection. Suites that protect no QUIC packet, or already seal per path, are kept.
///
/// Refuses a provider with any other TLS 1.3 suite that protects QUIC, such as ring's or
/// aws-lc-rs's: per-path keys from rind under its header protection would mix two providers in
/// one connection. Without this, multipath stays unavailable on that provider.
pub fn per_path(mut provider: CryptoProvider) -> Result<CryptoProvider, Unsupported> {
	for suite in &mut provider.cipher_suites {
		*suite = crate::multipath::suite(*suite).map_err(Unsupported)?;
	}
	Ok(provider)
}

/// [`per_path`]'s refusal: a TLS 1.3 suite whose QUIC protection is not rind-rustls's.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("{0:?} protects QUIC packets on a provider other than rind-rustls, so it cannot seal per path")]
pub struct Unsupported(rustls::CipherSuite);

/// Return a rind rustls provider, whatever the process installed.
///
/// For crypto that stays on rind. It is not the handle [`provider`] installs, so the transports
/// never build on it.
pub fn rind() -> Provider {
	static RIND: LazyLock<Provider> = LazyLock::new(|| Arc::new(rind_rustls::default_provider()));
	RIND.clone()
}

/// Install rind as rustls' process default, as [`provider`] does, for consumers such as reqwest
/// that read it.
///
/// Keeps a provider the process already installed, which it is entitled to.
pub fn install_default() {
	provider();
}

/// SHA-256, HMAC-SHA256, and HKDF-SHA256 from one of a provider's TLS 1.3 SHA-256 suites.
///
/// QUIC needs TLS13_AES_128_GCM_SHA256 for its Initial packets, so every provider a QUIC endpoint
/// can run on has one.
#[derive(Clone, Copy)]
pub struct Sha256 {
	hash: &'static dyn Hash,
	hkdf: &'static dyn Hkdf,
}

impl Sha256 {
	/// The primitives, or `None` when `provider` has no TLS 1.3 SHA-256 suite.
	pub fn new(provider: &CryptoProvider) -> Option<Self> {
		let suite = provider
			.cipher_suites
			.iter()
			.filter_map(|suite| suite.tls13())
			.find(|suite| suite.common.hash_provider.algorithm() == HashAlgorithm::SHA256)?;
		Some(Self {
			hash: suite.common.hash_provider,
			hkdf: suite.hkdf_provider,
		})
	}

	/// The SHA-256 digest of `data`.
	pub fn hash(&self, data: &[u8]) -> [u8; 32] {
		let mut out = [0; 32];
		out.copy_from_slice(self.hash.hash(data).as_ref());
		out
	}

	/// The HMAC-SHA256 of `data` under `key`.
	///
	/// A key longer than SHA-256's 64-byte block is hashed first, as RFC 2104 specifies.
	pub fn hmac(&self, key: &[u8], data: &[u8]) -> [u8; 32] {
		let key = match key.len() {
			0..=64 => OkmBlock::new(key),
			_ => OkmBlock::new(&self.hash(key)),
		};
		let mut out = [0; 32];
		out.copy_from_slice(self.hkdf.hmac_sign(&key, data).as_ref());
		out
	}

	/// HKDF-Extract of `secret` with an empty salt, ready to expand.
	pub fn extract(&self, secret: &[u8]) -> Box<dyn HkdfExpander> {
		self.hkdf.extract_from_secret(None, secret)
	}
}

impl std::fmt::Debug for Sha256 {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Sha256").finish_non_exhaustive()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rustls::CipherSuite;

	#[test]
	fn rind_is_shared() {
		assert!(Arc::ptr_eq(&rind(), &rind()));
		// The first read installs rind, and every later read and install keeps that handle.
		let first = provider();
		assert!(CryptoProvider::get_default().is_some_and(|installed| Arc::ptr_eq(installed, &first)));
		install_default();
		assert!(Arc::ptr_eq(&provider(), &first));
	}

	/// The installed provider is rind's with every QUIC suite sealing per path, while [`rind`]
	/// stays rind-rustls's own.
	#[test]
	fn provider_seals_per_path() {
		use rustls::{
			Side,
			quic::{PacketKey, Version},
		};

		let seals = |provider: &CryptoProvider| {
			let suites: Vec<_> = provider
				.cipher_suites
				.iter()
				.filter_map(|suite| suite.tls13()?.quic_suite())
				.collect();
			assert_eq!(suites.len(), 3);
			suites.iter().all(|suite| {
				let keys = suite.keys(&[1, 2, 3, 4], Side::Client, Version::V1);
				let key: &dyn PacketKey = &*keys.local.packet;
				key.encrypt_in_place_for_path(1, 0, b"", &mut []).is_ok()
			})
		};
		assert!(seals(&provider()));
		assert!(!seals(&rind()));
		assert_eq!(provider().cipher_suites, rind().cipher_suites);
	}

	/// The provider's primitives match rind's own, so keys and tokens derived from an unchanged
	/// secret stay the same.
	#[test]
	fn sha256_matches_rind() {
		use rind::{digest, hkdf, hmac};

		let sha = Sha256::new(&rind()).unwrap();
		let data = b"moq";
		assert_eq!(sha.hash(data), digest::digest(&digest::SHA256, data).as_ref());

		for key in [&[7u8; 32][..], &[9; 64], &[3; 100], &[]] {
			let expected = hmac::sign(&hmac::Key::new(&hmac::HMAC_SHA256, key), b"onetwo");
			assert_eq!(sha.hmac(key, b"onetwo"), expected.as_ref());
		}

		let secret = [5; 32];
		let prk = hkdf::Salt::new(&hkdf::HKDF_SHA256, &[]).extract(&secret).unwrap();
		let mut expected = [0; 8];
		prk.fill(&[b"label"], &mut expected).unwrap();
		let mut actual = [0; 8];
		sha.extract(&secret).expand_slice(&[b"label"], &mut actual).unwrap();
		assert_eq!(actual, expected);
	}

	#[test]
	fn sha256_needs_a_sha256_suite() {
		let mut provider = (*rind()).clone();
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != CipherSuite::TLS13_AES_128_GCM_SHA256);
		// Any other SHA-256 suite serves.
		assert!(Sha256::new(&provider).is_some());
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
		assert!(Sha256::new(&provider).is_none());
	}
}
