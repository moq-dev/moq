//! QUIC packet protection with RFC 10069's per-path nonce, which rind-rustls leaves out.
//!
//! rustls asks a provider's [`quic::PacketKey`] to seal a multipath packet through
//! `encrypt_in_place_for_path`, whose default refuses. rind-rustls keeps that default, so its
//! suites are rebuilt here with packet keys that implement it on rind's AEAD; header protection
//! stays rind-rustls's own. Drop this module once rind-rustls implements the path nonce.

use std::sync::{Mutex, PoisonError};

use rustls::{
	CipherSuite, Error, SupportedCipherSuite, Tls13CipherSuite,
	crypto::{
		CipherSuiteCommon,
		cipher::{AeadKey, Iv, Nonce},
	},
	quic,
};

/// `suite` with packet keys that also seal per path, or `suite` itself when rind has no AEAD
/// for it
///
/// Built once per process for each suite it is given, since rustls needs it `'static`: the
/// suites are statics, so the built ones are as many.
pub(crate) fn suite(suite: SupportedCipherSuite) -> SupportedCipherSuite {
	static BUILT: Mutex<Vec<(usize, SupportedCipherSuite)>> = Mutex::new(Vec::new());
	let SupportedCipherSuite::Tls13(tls13) = suite else {
		return suite;
	};
	let key = std::ptr::from_ref(tls13) as usize;
	let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(&(_, suite)) = built.iter().find(|&&(built, _)| built == key) {
		return suite;
	}
	let per_path = build(suite, tls13);
	built.push((key, per_path));
	per_path
}

fn build(suite: SupportedCipherSuite, tls13: &'static Tls13CipherSuite) -> SupportedCipherSuite {
	let Some(inner) = tls13.quic else {
		return suite;
	};
	// RFC 9001 section 6.6
	let (aead, confidentiality_limit, integrity_limit) = match tls13.common.suite {
		CipherSuite::TLS13_AES_128_GCM_SHA256 => (&rind::aead::AES_128_GCM, 1 << 23, 1 << 52),
		CipherSuite::TLS13_AES_256_GCM_SHA384 => (&rind::aead::AES_256_GCM, 1 << 23, 1 << 52),
		CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => (&rind::aead::CHACHA20_POLY1305, u64::MAX, 1 << 36),
		_ => return suite,
	};
	// Built once per suite by the cache above, so leaking gives the `'static` rustls needs
	let quic: &'static Algorithm = Box::leak(Box::new(Algorithm {
		inner,
		aead,
		confidentiality_limit,
		integrity_limit,
	}));
	SupportedCipherSuite::Tls13(Box::leak(Box::new(Tls13CipherSuite {
		common: CipherSuiteCommon {
			suite: tls13.common.suite,
			hash_provider: tls13.common.hash_provider,
			confidentiality_limit: tls13.common.confidentiality_limit,
		},
		hkdf_provider: tls13.hkdf_provider,
		aead_alg: tls13.aead_alg,
		quic: Some(quic),
	})))
}

/// A suite's QUIC protection: rind-rustls's header protection, and packet keys that seal per path
struct Algorithm {
	inner: &'static dyn quic::Algorithm,
	aead: &'static rind::aead::Algorithm,
	confidentiality_limit: u64,
	integrity_limit: u64,
}

impl quic::Algorithm for Algorithm {
	fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn quic::PacketKey> {
		Box::new(PacketKey {
			key: rind::aead::Key::new(self.aead, key.as_ref()).expect("rustls sizes the key for the suite"),
			iv,
			confidentiality_limit: self.confidentiality_limit,
			integrity_limit: self.integrity_limit,
		})
	}

	fn header_protection_key(&self, key: AeadKey) -> Box<dyn quic::HeaderProtectionKey> {
		self.inner.header_protection_key(key)
	}

	fn aead_key_len(&self) -> usize {
		self.inner.aead_key_len()
	}

	fn fips(&self) -> bool {
		self.inner.fips()
	}
}

struct PacketKey {
	key: rind::aead::Key,
	iv: Iv,
	confidentiality_limit: u64,
	integrity_limit: u64,
}

impl PacketKey {
	fn seal(&self, nonce: Nonce, header: &[u8], payload: &mut [u8]) -> Result<quic::Tag, Error> {
		let tag = self
			.key
			.seal_in_place_separate_tag(rind::aead::Nonce::assume_unique_for_key(nonce.0), header, payload)
			.map_err(|_| Error::EncryptError)?;
		Ok(quic::Tag::from(tag.as_ref()))
	}

	fn open<'a>(&self, nonce: Nonce, header: &[u8], payload: &'a mut [u8]) -> Result<&'a [u8], Error> {
		self.key
			.open_in_place(rind::aead::Nonce::assume_unique_for_key(nonce.0), header, payload)
			.map(|plain| &*plain)
			.map_err(|_| Error::DecryptError)
	}
}

impl quic::PacketKey for PacketKey {
	fn encrypt_in_place(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<quic::Tag, Error> {
		self.seal(Nonce::new(&self.iv, packet_number), header, payload)
	}

	fn encrypt_in_place_for_path(
		&self,
		path_id: u32,
		packet_number: u64,
		header: &[u8],
		payload: &mut [u8],
	) -> Result<quic::Tag, Error> {
		self.seal(Nonce::for_path(path_id, &self.iv, packet_number), header, payload)
	}

	fn decrypt_in_place<'a>(
		&self,
		packet_number: u64,
		header: &[u8],
		payload: &'a mut [u8],
	) -> Result<&'a [u8], Error> {
		self.open(Nonce::new(&self.iv, packet_number), header, payload)
	}

	fn decrypt_in_place_for_path<'a>(
		&self,
		path_id: u32,
		packet_number: u64,
		header: &[u8],
		payload: &'a mut [u8],
	) -> Result<&'a [u8], Error> {
		self.open(Nonce::for_path(path_id, &self.iv, packet_number), header, payload)
	}

	fn tag_len(&self) -> usize {
		// Every suite above tags with 16 bytes
		16
	}

	fn confidentiality_limit(&self) -> u64 {
		self.confidentiality_limit
	}

	fn integrity_limit(&self) -> u64 {
		self.integrity_limit
	}
}

#[cfg(test)]
mod tests {
	use rustls::{Side, quic::Version};

	use super::*;

	/// The QUIC suites of rind's provider, rebuilt here
	fn suites() -> Vec<quic::Suite> {
		let provider = crate::provider::provider();
		let suites: Vec<_> = provider
			.cipher_suites
			.iter()
			.filter_map(|suite| suite.tls13()?.quic_suite())
			.collect();
		assert_eq!(suites.len(), 3, "rind offers three TLS 1.3 suites");
		suites
	}

	/// RFC 10069 section 2.4's example: IV 6b26114b9cba2b63a9e8dd4f, path 3, and packet 54321 form
	/// nonce 6b2611489cba2b63a9e8097e, which is what the per-path seal must use.
	#[test]
	fn rfc10069_nonce() {
		let iv = Iv::from([0x6b, 0x26, 0x11, 0x4b, 0x9c, 0xba, 0x2b, 0x63, 0xa9, 0xe8, 0xdd, 0x4f]);
		let nonce = Nonce::for_path(3, &iv, 54321);
		assert_eq!(
			nonce.0,
			[0x6b, 0x26, 0x11, 0x48, 0x9c, 0xba, 0x2b, 0x63, 0xa9, 0xe8, 0x09, 0x7e]
		);

		let key = PacketKey {
			key: rind::aead::Key::new(&rind::aead::AES_128_GCM, &[7; 16]).unwrap(),
			iv,
			confidentiality_limit: 0,
			integrity_limit: 0,
		};
		let sealed = |seal: &dyn Fn(&mut [u8]) -> quic::Tag| {
			let mut payload = *b"multipath";
			let tag = seal(&mut payload);
			(payload, tag.as_ref().to_vec())
		};
		use quic::PacketKey as _;
		let by_path = sealed(&|p| key.encrypt_in_place_for_path(3, 54321, b"hdr", p).unwrap());
		let by_nonce = sealed(&|p| key.seal(Nonce::for_path(3, &key.iv, 54321), b"hdr", p).unwrap());
		assert_eq!(by_path, by_nonce);
	}

	/// Each suite's key opens what it sealed on a path, refuses it on another path, and seals path
	/// 0 exactly as RFC 9001 does.
	#[test]
	fn seals_per_path() {
		for suite in suites() {
			let keys = suite.keys(&[1, 2, 3, 4], Side::Client, Version::V1);
			let peer = suite.keys(&[1, 2, 3, 4], Side::Server, Version::V1);
			let (send, recv) = (&keys.local.packet, &peer.remote.packet);

			let mut packet = *b"hello path";
			let tag = send.encrypt_in_place_for_path(2, 9, b"hdr", &mut packet).unwrap();
			let mut sealed = [&packet[..], tag.as_ref()].concat();
			assert!(
				recv.decrypt_in_place_for_path(1, 9, b"hdr", &mut sealed.clone())
					.is_err()
			);
			assert!(recv.decrypt_in_place(9, b"hdr", &mut sealed.clone()).is_err());
			assert_eq!(
				recv.decrypt_in_place_for_path(2, 9, b"hdr", &mut sealed).unwrap(),
				b"hello path"
			);

			let mut zero = *b"hello path";
			let mut plain = *b"hello path";
			let zero_tag = send.encrypt_in_place_for_path(0, 9, b"hdr", &mut zero).unwrap();
			let plain_tag = send.encrypt_in_place(9, b"hdr", &mut plain).unwrap();
			assert_eq!((zero, zero_tag.as_ref()), (plain, plain_tag.as_ref()));
		}
	}

	/// Rebuilding a provider's suites for paths reuses what an earlier call built, so a process that
	/// builds a config per connection leaks nothing per call
	#[test]
	fn builds_each_suite_once() {
		let suites = |provider: rustls::crypto::CryptoProvider| {
			crate::provider::per_path(provider)
				.cipher_suites
				.iter()
				.filter_map(|suite| suite.tls13().map(std::ptr::from_ref))
				.collect::<Vec<_>>()
		};
		let first = suites(rind_rustls::default_provider());
		assert_eq!(first.len(), 3);
		assert_eq!(suites(rind_rustls::default_provider()), first);
	}
}
