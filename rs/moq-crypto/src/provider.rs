//! The rustls cryptography provider the native transports run on.

use std::sync::{Arc, LazyLock};

use rustls::crypto::{
	CryptoProvider,
	hash::{Hash, HashAlgorithm},
	tls13::{Hkdf, HkdfExpander, OkmBlock},
};

/// A shared rustls crypto provider.
pub type Provider = Arc<CryptoProvider>;

/// Return the process's rustls provider, or rind's when none is installed.
///
/// Read when a config is built: installing a provider afterwards leaves that config on the one it
/// read. Install yours with [`CryptoProvider::install_default`] before building any.
pub fn provider() -> Provider {
	match CryptoProvider::get_default() {
		Some(installed) => installed.clone(),
		None => rind(),
	}
}

/// Return rind's rustls provider, whatever the process installed.
pub fn rind() -> Provider {
	static RIND: LazyLock<Provider> = LazyLock::new(|| Arc::new(rind_rustls::default_provider()));
	RIND.clone()
}

/// Install rind as rustls' process default, for consumers such as reqwest that read it.
///
/// Keeps a provider the process already installed, which it is entitled to.
pub fn install_default() {
	let _ = Arc::unwrap_or_clone(rind()).install_default();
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

	/// The HMAC-SHA256 of `parts`, concatenated, under `key`.
	///
	/// A key longer than SHA-256's 64-byte block is hashed first, as RFC 2104 specifies.
	pub fn hmac(&self, key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
		let hashed;
		let key = match key.len() {
			0..=64 => key,
			_ => {
				hashed = self.hash(key);
				&hashed[..]
			}
		};
		let mut out = [0; 32];
		match parts {
			[one] => out.copy_from_slice(self.hkdf.hmac_sign(&OkmBlock::new(key), one).as_ref()),
			// rustls signs one message, so stream several through the hash instead of copying them
			// together: H((K ^ opad) || H((K ^ ipad) || parts)).
			parts => {
				let pad = |byte: u8| {
					let mut block = [byte; 64];
					block.iter_mut().zip(key).for_each(|(pad, key)| *pad ^= key);
					block
				};
				let mut inner = self.hash.start();
				inner.update(&pad(0x36));
				parts.iter().for_each(|part| inner.update(part));
				let mut outer = self.hash.start();
				outer.update(&pad(0x5c));
				outer.update(inner.finish().as_ref());
				out.copy_from_slice(outer.finish().as_ref());
			}
		}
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
		install_default();
		// A second install keeps the first provider.
		install_default();
		// Once installed, every caller reads the same handle.
		assert!(Arc::ptr_eq(&provider(), &provider()));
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
			assert_eq!(sha.hmac(key, &[b"one", b"two"]), expected.as_ref());
			assert_eq!(sha.hmac(key, &[b"onetwo"]), expected.as_ref());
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
