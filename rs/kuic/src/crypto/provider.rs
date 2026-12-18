//! Reset and token cryptography on a rustls provider's primitives.

use moq_crypto::provider::Sha256;
use rustls::{
	CipherSuite,
	crypto::{
		CryptoProvider,
		cipher::{AeadKey, Iv},
		tls13::{self, HkdfExpander},
	},
	quic,
};

use crate::crypto::{self, CryptoError};

/// HMAC-SHA256 under a fixed key, such as the stateless reset key.
pub(crate) enum HmacKey {
	/// rind's key, which hashed the padded key into its inner and outer midstates when built, so
	/// each signature hashes two blocks rather than four.
	Rind(rind::hmac::Key),
	/// Another provider's HMAC, which offers no precomputed key, so it pads the key on every call.
	Provider {
		sha: Sha256,
		/// At most 64 bytes, so the provider takes it as is.
		key: Box<[u8]>,
	},
}

impl HmacKey {
	/// Sign with `key` on `provider`, which must fit SHA-256's 64-byte block.
	pub(crate) fn new(provider: &CryptoProvider, sha: Sha256, key: &[u8]) -> Self {
		debug_assert!(key.len() <= 64, "a longer key would be hashed first");
		match runs_on_rind(provider) {
			true => Self::Rind(rind::hmac::Key::new(&rind::hmac::HMAC_SHA256, key)),
			false => Self::Provider { sha, key: key.into() },
		}
	}
}

/// Whether the SHA-256 suite [`Sha256::new`] picks from `provider` is rind's, whose HKDF is a
/// rind static that any provider built from rind-rustls shares, however its suites were filtered.
fn runs_on_rind(provider: &CryptoProvider) -> bool {
	let hkdf = |provider: &CryptoProvider| {
		provider
			.cipher_suites
			.iter()
			.filter_map(|suite| suite.tls13())
			.find(|suite| suite.common.hash_provider.algorithm() == rustls::crypto::hash::HashAlgorithm::SHA256)
			.map(|suite| suite.hkdf_provider)
	};
	match (hkdf(provider), hkdf(&moq_crypto::provider::rind())) {
		(Some(ours), Some(rind)) => std::ptr::addr_eq(ours, rind),
		_ => false,
	}
}

/// HMAC-SHA256's output
const SIGNATURE_LEN: usize = 32;
// A reset token is signed into a buffer of the longest signature a key may have, and is the
// signature's prefix
const _: () = assert!(crate::RESET_TOKEN_SIZE <= SIGNATURE_LEN && SIGNATURE_LEN <= crypto::MAX_HMAC_LEN);

impl crypto::HmacKey for HmacKey {
	fn sign(&self, data: &[u8], out: &mut [u8]) {
		match self {
			Self::Rind(key) => out.copy_from_slice(rind::hmac::sign(key, data).as_ref()),
			Self::Provider { sha, key } => out.copy_from_slice(&sha.hmac(key, data)),
		}
	}

	fn signature_len(&self) -> usize {
		SIGNATURE_LEN
	}
}

/// The AEAD that seals address-validation tokens: AES-256-GCM, the suite RFC 9001 leaves to
/// the server, from the provider's TLS13_AES_256_GCM_SHA384.
pub(crate) fn token_aead(provider: &CryptoProvider) -> Option<&'static dyn quic::Algorithm> {
	provider
		.cipher_suites
		.iter()
		.find(|suite| suite.suite() == CipherSuite::TLS13_AES_256_GCM_SHA384)?
		.tls13()?
		.quic
}

/// Derives a one-time AES-256-GCM key per token from an HKDF-SHA256 master key.
pub(crate) struct TokenKey {
	prk: Box<dyn HkdfExpander>,
	aead: &'static dyn quic::Algorithm,
}

impl TokenKey {
	/// Key tokens with `master` on `provider`, or `None` when it lacks either suite.
	pub(crate) fn new(provider: &CryptoProvider, master: &[u8]) -> Option<Self> {
		Some(Self {
			prk: Sha256::new(provider)?.extract(master),
			aead: token_aead(provider)?,
		})
	}
}

impl crypto::HandshakeTokenKey for TokenKey {
	fn aead_from_hkdf(&self, random_bytes: &[u8]) -> Box<dyn crypto::AeadKey> {
		let key: AeadKey = tls13::expand::<_, 32>(&*self.prk, &[random_bytes]);
		// Each token derives its own key from a fresh random salt, so its nonce is zero: the
		// packet key's nonce is its IV with packet number 0 mixed in.
		Box::new(TokenAead(self.aead.packet_key(key, Iv::new([0; 12]))))
	}
}

struct TokenAead(Box<dyn quic::PacketKey>);

impl crypto::AeadKey for TokenAead {
	fn seal(&self, data: &mut Vec<u8>, additional_data: &[u8]) -> Result<(), CryptoError> {
		let tag = self
			.0
			.encrypt_in_place(0, additional_data, data)
			.map_err(|_| CryptoError)?;
		data.extend_from_slice(tag.as_ref());
		Ok(())
	}

	fn open<'a>(&self, data: &'a mut [u8], additional_data: &[u8]) -> Result<&'a mut [u8], CryptoError> {
		let len = self
			.0
			.decrypt_in_place(0, additional_data, data)
			.map_err(|_| CryptoError)?
			.len();
		Ok(&mut data[..len])
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::crypto::{HandshakeTokenKey, HmacKey as _};

	/// Tokens sealed on rind's own AEAD and on the provider's agree byte for byte, so a
	/// restarted server still opens what its predecessor issued.
	#[test]
	fn tokens_match_rind() {
		use rind::{aead, hkdf};

		let provider = moq_crypto::provider::rind();
		let master = [4; 64];
		let salt = [8; 16];
		let key = TokenKey::new(&provider, &master).unwrap().aead_from_hkdf(&salt);
		let mut sealed = b"token".to_vec();
		key.seal(&mut sealed, b"aad").unwrap();

		let prk = hkdf::Salt::new(&hkdf::HKDF_SHA256, &[]).extract(&master).unwrap();
		let rind = aead::Key::from(prk.expand(&[&salt], &aead::AES_256_GCM).unwrap());
		let mut expected = b"token".to_vec();
		rind.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key([0; 12]), b"aad", &mut expected)
			.unwrap();
		assert_eq!(sealed, expected);

		assert_eq!(key.open(&mut sealed, b"aad").unwrap(), b"token");
		assert!(key.open(&mut expected, b"other").is_err());
	}

	/// rind with its initial suite's HKDF wrapped, as a provider other than rind would be, that
	/// still signs as rind does.
	fn wrapped_rind() -> CryptoProvider {
		use rustls::{
			CipherSuiteCommon, Tls13CipherSuite,
			crypto::{
				hmac,
				tls13::{Hkdf, OkmBlock},
			},
		};

		struct Wrapped(&'static dyn Hkdf);

		impl Hkdf for Wrapped {
			fn extract_from_zero_ikm(&self, salt: Option<&[u8]>) -> Box<dyn HkdfExpander> {
				self.0.extract_from_zero_ikm(salt)
			}
			fn extract_from_secret(&self, salt: Option<&[u8]>, secret: &[u8]) -> Box<dyn HkdfExpander> {
				self.0.extract_from_secret(salt, secret)
			}
			fn expander_for_okm(&self, okm: &OkmBlock) -> Box<dyn HkdfExpander> {
				self.0.expander_for_okm(okm)
			}
			fn hmac_sign(&self, key: &OkmBlock, message: &[u8]) -> hmac::Tag {
				self.0.hmac_sign(key, message)
			}
		}

		let mut provider = (*moq_crypto::provider::rind()).clone();
		for suite in &mut provider.cipher_suites {
			if suite.suite() == CipherSuite::TLS13_AES_128_GCM_SHA256 {
				let rind = suite.tls13().unwrap();
				let wrapped = Tls13CipherSuite {
					common: CipherSuiteCommon {
						suite: rind.common.suite,
						hash_provider: rind.common.hash_provider,
						confidentiality_limit: rind.common.confidentiality_limit,
					},
					hkdf_provider: Box::leak(Box::new(Wrapped(rind.hkdf_provider))),
					aead_alg: rind.aead_alg,
					quic: rind.quic,
				};
				*suite = rustls::SupportedCipherSuite::Tls13(Box::leak(Box::new(wrapped)));
			}
		}
		provider
	}

	/// Whichever signer a provider gets, reset tokens match rind's HMAC byte for byte, so
	/// endpoints of two releases sharing a reset secret recognize each other's resets.
	#[test]
	fn hmac_matches_rind() {
		use rind::hmac;

		// A fresh rind-rustls provider, as `moq_crypto::provider::provider` installs, is a
		// distinct handle from `moq_crypto::provider::rind`.
		let fresh = rind_rustls::default_provider();
		let wrapped = wrapped_rind();
		let providers: [(&CryptoProvider, bool); 3] =
			[(&moq_crypto::provider::rind(), true), (&fresh, true), (&wrapped, false)];
		for key in [&[6u8; 64][..], &[1; 32], &[]] {
			let expected = hmac::Key::new(&hmac::HMAC_SHA256, key);
			for (provider, precomputed) in providers {
				let signer = HmacKey::new(provider, Sha256::new(provider).unwrap(), key);
				assert_eq!(matches!(signer, HmacKey::Rind(_)), precomputed);
				for cid in [&b"cid"[..], &[0; 20], &[]] {
					let mut out = [0; 32];
					signer.sign(cid, &mut out);
					assert_eq!(out, hmac::sign(&expected, cid).as_ref());
				}
			}
		}
	}

	#[test]
	fn token_key_needs_aes_256() {
		let mut provider = (*moq_crypto::provider::rind()).clone();
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != CipherSuite::TLS13_AES_256_GCM_SHA384);
		assert!(TokenKey::new(&provider, &[0; 64]).is_none());
	}
}
