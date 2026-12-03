//! QUIC packet protection with RFC 10069's per-path nonce, which rind-rustls leaves out.
//!
//! rustls seals a multipath packet through a provider's `quic::PacketKey::encrypt_in_place_for_path`,
//! whose default refuses, and rind-rustls keeps that default. So each of rind-rustls's three TLS
//! 1.3 suites is copied here, once, as a static, with packet keys on the same rind AEAD that also
//! seal per path; its header protection and everything else stay rind-rustls's. Drop this module
//! once rind-rustls seals per path.

use rind::aead;
use rustls::{
	CipherSuite, Error, SupportedCipherSuite, Tls13CipherSuite,
	crypto::{
		CipherSuiteCommon,
		cipher::{AeadKey, Iv},
	},
	quic,
};

/// `suite` with packet keys that also seal per path.
///
/// A TLS 1.3 suite counts as rind-rustls's when its QUIC protection is rind-rustls's own static
/// under the same suite ID, and becomes rind-rustls's suite of that ID with the per-path keys. A
/// suite that already seals per path, or protects no QUIC packet (TLS 1.2, or no QUIC protection),
/// is returned as it is. Any other suite is refused with its ID: rind's packet keys under another
/// provider's header protection would mix two providers in one connection.
pub(crate) fn suite(suite: SupportedCipherSuite) -> Result<SupportedCipherSuite, CipherSuite> {
	let Some(tls13) = suite.tls13() else {
		return Ok(suite);
	};
	let Some(quic) = tls13.quic else {
		return Ok(suite);
	};
	for per_path in &SUITES {
		if std::ptr::eq(tls13, &per_path.suite) {
			return Ok(suite);
		}
		// rind-rustls's QUIC protection is a static of its own, so its address names it, unlike the
		// suite around it, which the compiler may copy
		if std::ptr::addr_eq(quic, per_path.algorithm.rind) && tls13.common.suite == per_path.suite.common.suite {
			return Ok(SupportedCipherSuite::Tls13(&per_path.suite));
		}
	}
	Err(tls13.common.suite)
}

/// rind-rustls's suites with per-path packet keys, in its order.
static SUITES: [PerPath; 3] = [
	PerPath::new(&AES_128_GCM),
	PerPath::new(&AES_256_GCM),
	PerPath::new(&CHACHA20_POLY1305),
];

// RFC 9001 section 6.6's limits, as rind-rustls sets them: ChaCha20-Poly1305 has no
// confidentiality limit short of the 2^62 packet numbers.
static AES_128_GCM: Algorithm = Algorithm::new(
	rind_rustls::cipher_suite::TLS13_AES_128_GCM_SHA256,
	&aead::AES_128_GCM,
	1 << 23,
	1 << 52,
);
static AES_256_GCM: Algorithm = Algorithm::new(
	rind_rustls::cipher_suite::TLS13_AES_256_GCM_SHA384,
	&aead::AES_256_GCM,
	1 << 23,
	1 << 52,
);
static CHACHA20_POLY1305: Algorithm = Algorithm::new(
	rind_rustls::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
	&aead::CHACHA20_POLY1305,
	u64::MAX,
	1 << 36,
);

/// One of rind-rustls's suites, rebuilt around `algorithm`.
struct PerPath {
	algorithm: &'static Algorithm,
	suite: Tls13CipherSuite,
}

impl PerPath {
	const fn new(algorithm: &'static Algorithm) -> Self {
		let rind = algorithm.suite;
		Self {
			algorithm,
			suite: Tls13CipherSuite {
				common: CipherSuiteCommon {
					suite: rind.common.suite,
					hash_provider: rind.common.hash_provider,
					confidentiality_limit: rind.common.confidentiality_limit,
				},
				hkdf_provider: rind.hkdf_provider,
				aead_alg: rind.aead_alg,
				quic: Some(algorithm),
			},
		}
	}
}

/// A suite's QUIC protection: rind-rustls's header protection, and packet keys that seal per path.
struct Algorithm {
	/// rind-rustls's suite
	suite: &'static Tls13CipherSuite,
	/// rind-rustls's QUIC protection for that suite
	rind: &'static dyn quic::Algorithm,
	/// The AEAD rind-rustls's packet keys seal with for that suite
	aead: &'static aead::Algorithm,
	confidentiality_limit: u64,
	integrity_limit: u64,
}

impl Algorithm {
	const fn new(
		suite: SupportedCipherSuite,
		aead: &'static aead::Algorithm,
		confidentiality_limit: u64,
		integrity_limit: u64,
	) -> Self {
		let Some(suite) = suite.tls13() else {
			panic!("rind-rustls's suite is TLS 1.3");
		};
		let Some(rind) = suite.quic else {
			panic!("rind-rustls's suite protects QUIC");
		};
		Self {
			suite,
			rind,
			aead,
			confidentiality_limit,
			integrity_limit,
		}
	}
}

impl quic::Algorithm for Algorithm {
	fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn quic::PacketKey> {
		Box::new(PacketKey {
			key: aead::Key::new(self.aead, key.as_ref()).expect("rustls sizes the key by aead_key_len"),
			iv: iv.as_ref().try_into().expect("rustls's IV is a nonce long"),
			confidentiality_limit: self.confidentiality_limit,
			integrity_limit: self.integrity_limit,
		})
	}

	fn header_protection_key(&self, key: AeadKey) -> Box<dyn quic::HeaderProtectionKey> {
		self.rind.header_protection_key(key)
	}

	fn aead_key_len(&self) -> usize {
		self.aead.key_len()
	}

	fn fips(&self) -> bool {
		self.rind.fips()
	}
}

/// The nonce of the packet numbered `packet_number` on path `path` (RFC 10069 section 2.4): the IV
/// XORed with the path ID's 32 bits followed by the packet number's 64, both big-endian.
///
/// Path 0 leaves the IV's first four bytes as they are, which is RFC 9001's nonce. The path ID and
/// the packet number fill separate bytes of the 12, so no two (path, packet number) pairs share a
/// nonce under one key, and a key update brings a new key and IV.
fn nonce(iv: &[u8; NONCE_LEN], path: u32, packet_number: u64) -> aead::Nonce {
	let mut nonce = *iv;
	let (high, low) = nonce.split_at_mut(4);
	for (byte, mix) in high.iter_mut().zip(path.to_be_bytes()) {
		*byte ^= mix;
	}
	for (byte, mix) in low.iter_mut().zip(packet_number.to_be_bytes()) {
		*byte ^= mix;
	}
	aead::Nonce::assume_unique_for_key(nonce)
}

const NONCE_LEN: usize = 12;

/// rind's AEADs all tag with 16 bytes, the only length rustls's `quic::Tag` holds.
const TAG_LEN: usize = 16;

struct PacketKey {
	key: aead::Key,
	iv: [u8; NONCE_LEN],
	confidentiality_limit: u64,
	integrity_limit: u64,
}

impl PacketKey {
	// Forced into each entry point, so path 0's nonce folds to RFC 9001's and the tag is written in
	// place, as rind-rustls's key does; left a call, it seals each packet in 44 more instructions.
	#[inline(always)]
	fn seal(&self, path: u32, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<quic::Tag, Error> {
		let tag = self
			.key
			.seal_in_place_separate_tag(nonce(&self.iv, path, packet_number), header, payload)
			.map_err(|_| Error::EncryptError)?;
		Ok(quic::Tag::from(tag.as_ref()))
	}

	#[inline(always)]
	fn open<'a>(&self, path: u32, packet_number: u64, header: &[u8], payload: &'a mut [u8]) -> Result<&'a [u8], Error> {
		self.key
			.open_in_place(nonce(&self.iv, path, packet_number), header, payload)
			.map(|plain| &*plain)
			.map_err(|_| Error::DecryptError)
	}
}

impl quic::PacketKey for PacketKey {
	fn encrypt_in_place(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<quic::Tag, Error> {
		self.seal(0, packet_number, header, payload)
	}

	fn encrypt_in_place_for_path(
		&self,
		path_id: u32,
		packet_number: u64,
		header: &[u8],
		payload: &mut [u8],
	) -> Result<quic::Tag, Error> {
		self.seal(path_id, packet_number, header, payload)
	}

	fn decrypt_in_place<'a>(
		&self,
		packet_number: u64,
		header: &[u8],
		payload: &'a mut [u8],
	) -> Result<&'a [u8], Error> {
		self.open(0, packet_number, header, payload)
	}

	fn decrypt_in_place_for_path<'a>(
		&self,
		path_id: u32,
		packet_number: u64,
		header: &[u8],
		payload: &'a mut [u8],
	) -> Result<&'a [u8], Error> {
		self.open(path_id, packet_number, header, payload)
	}

	fn tag_len(&self) -> usize {
		TAG_LEN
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
	use std::collections::HashSet;

	use rustls::{
		Side,
		quic::{Keys, PacketKey as _, Version},
	};

	use super::*;

	/// Packet numbers at the edges of each encoded width, up to beyond QUIC's 2^62
	const PACKET_NUMBERS: [u64; 8] = [
		0,
		1,
		0xff,
		0x1_0000,
		0xffff_ffff,
		0x1_0000_0000,
		(1 << 62) - 1,
		u64::MAX,
	];

	/// Path IDs at the edges of RFC 10069's 32 bits
	const PATHS: [u32; 6] = [0, 1, 2, 3, 0x100, u32::MAX];

	/// rind-rustls's QUIC suites and the per-path copies [`crate::provider::per_path`] makes of them
	fn pairs() -> Vec<(quic::Suite, quic::Suite)> {
		let rind = rind_rustls::default_provider();
		let per_path = crate::provider::per_path(rind.clone()).unwrap();
		let quic = |suite: &SupportedCipherSuite| suite.tls13().and_then(Tls13CipherSuite::quic_suite);
		let pairs: Vec<_> = rind
			.cipher_suites
			.iter()
			.zip(&per_path.cipher_suites)
			.filter_map(|(rind, per_path)| Some((quic(rind)?, quic(per_path)?)))
			.collect();
		assert_eq!(pairs.len(), 3, "rind-rustls offers three TLS 1.3 suites");
		pairs
	}

	/// A key on `aead` over a fixed key, with `iv`
	fn key(aead: &'static aead::Algorithm, iv: [u8; NONCE_LEN]) -> PacketKey {
		PacketKey {
			key: aead::Key::new(aead, &[7; 32][..aead.key_len()]).unwrap(),
			iv,
			confidentiality_limit: 0,
			integrity_limit: 0,
		}
	}

	fn sealed(seal: impl FnOnce(&mut [u8]) -> Result<quic::Tag, Error>, payload: &[u8]) -> Vec<u8> {
		let mut sealed = payload.to_vec();
		let tag = seal(&mut sealed).unwrap();
		sealed.extend_from_slice(tag.as_ref());
		sealed
	}

	/// RFC 10069 section 2.4's example: IV 6b26114b9cba2b63a9e8dd4f, path 3, and packet 54321 form
	/// nonce 6b2611489cba2b63a9e8097e, which the per-path seal uses.
	#[test]
	fn rfc10069_nonce() {
		let iv = [0x6b, 0x26, 0x11, 0x4b, 0x9c, 0xba, 0x2b, 0x63, 0xa9, 0xe8, 0xdd, 0x4f];
		let expected = [0x6b, 0x26, 0x11, 0x48, 0x9c, 0xba, 0x2b, 0x63, 0xa9, 0xe8, 0x09, 0x7e];

		let key = key(&aead::AES_128_GCM, iv);
		let by_path = sealed(|p| key.encrypt_in_place_for_path(3, 54321, b"hdr", p), b"multipath");
		let by_nonce = sealed(
			|p| {
				let nonce = aead::Nonce::assume_unique_for_key(expected);
				let tag = key.key.seal_in_place_separate_tag(nonce, b"hdr", p).unwrap();
				Ok(quic::Tag::from(tag.as_ref()))
			},
			b"multipath",
		);
		assert_eq!(by_path, by_nonce);
	}

	/// The nonce matches RFC 10069's construction done another way, as 96-bit integers, and no two
	/// (path, packet number) pairs share one.
	#[test]
	fn nonce_is_the_path_then_the_packet_number() {
		let iv = [0x5a, 0x01, 0xff, 0x80, 0x00, 0x7f, 0x13, 0x37, 0xc0, 0xde, 0xfe, 0xed];
		let as_int = |bytes: [u8; NONCE_LEN]| {
			let mut wide = [0; 16];
			wide[4..].copy_from_slice(&bytes);
			u128::from_be_bytes(wide)
		};
		let key = key(&aead::CHACHA20_POLY1305, iv);
		let mut seen = HashSet::new();
		for path in PATHS {
			for packet_number in PACKET_NUMBERS {
				let expected = as_int(iv) ^ (u128::from(path) << 64 | u128::from(packet_number));
				let mut nonce = [0; NONCE_LEN];
				nonce.copy_from_slice(&expected.to_be_bytes()[4..]);
				let by_path = sealed(|p| key.encrypt_in_place_for_path(path, packet_number, b"", p), b"x");
				let by_nonce = sealed(
					|p| {
						let nonce = aead::Nonce::assume_unique_for_key(nonce);
						Ok(quic::Tag::from(
							key.key.seal_in_place_separate_tag(nonce, b"", p).unwrap().as_ref(),
						))
					},
					b"x",
				);
				assert_eq!(by_path, by_nonce, "path {path}, packet {packet_number}");
				assert!(seen.insert(nonce), "path {path}, packet {packet_number} reuses a nonce");
			}
		}
	}

	/// On path 0 each suite seals, opens, and protects headers byte for byte as rind-rustls does,
	/// through either entry point, with its limits and tag length.
	#[test]
	fn path_zero_is_rind_rustls() {
		let payloads: [&[u8]; 4] = [b"", b"a", &[0x42; 17], &[0x99; 1200]];
		for (rind, per_path) in pairs() {
			assert_eq!(per_path.suite.common.suite, rind.suite.common.suite);
			assert_eq!(per_path.quic.aead_key_len(), rind.quic.aead_key_len());
			assert_eq!(per_path.quic.fips(), rind.quic.fips());
			for (version, side, cid) in [
				(
					Version::V1,
					Side::Client,
					&[0x83, 0x94, 0xc8, 0xf0, 0x3e, 0x51, 0x57, 0x08][..],
				),
				(Version::V1, Side::Server, &[1, 2, 3, 4]),
				(Version::V2, Side::Client, &[]),
			] {
				let rind = Keys::initial(version, rind.suite, rind.quic, cid, side);
				let ours = Keys::initial(version, per_path.suite, per_path.quic, cid, side);
				let (rind, ours) = (&rind.local, &ours.local);

				assert_eq!(ours.packet.tag_len(), rind.packet.tag_len());
				assert_eq!(ours.packet.confidentiality_limit(), rind.packet.confidentiality_limit());
				assert_eq!(ours.packet.integrity_limit(), rind.packet.integrity_limit());

				for packet_number in PACKET_NUMBERS {
					for payload in payloads {
						let expected = sealed(|p| rind.packet.encrypt_in_place(packet_number, b"hdr", p), payload);
						assert_eq!(expected.len(), payload.len() + TAG_LEN);
						let plain = sealed(|p| ours.packet.encrypt_in_place(packet_number, b"hdr", p), payload);
						let zero = sealed(
							|p| ours.packet.encrypt_in_place_for_path(0, packet_number, b"hdr", p),
							payload,
						);
						assert_eq!((&plain, &zero), (&expected, &expected));

						// Each opens the other's
						let mut copy = expected.clone();
						let opened = rind.packet.decrypt_in_place(packet_number, b"hdr", &mut copy).unwrap();
						assert_eq!(opened, payload);
						let mut copy = expected.clone();
						let opened = ours.packet.decrypt_in_place(packet_number, b"hdr", &mut copy).unwrap();
						assert_eq!(opened, payload);
						let mut copy = expected.clone();
						let opened = ours
							.packet
							.decrypt_in_place_for_path(0, packet_number, b"hdr", &mut copy)
							.unwrap();
						assert_eq!(opened, payload);
					}
				}

				let sample = [0x5c; 16];
				let mask = |key: &dyn quic::HeaderProtectionKey| {
					let (mut first, mut number) = (0xc3, [1, 2, 3, 4]);
					key.encrypt_in_place(&sample, &mut first, &mut number).unwrap();
					(first, number)
				};
				assert_eq!(mask(&*ours.header), mask(&*rind.header));
			}
		}
	}

	/// Each suite's key opens what it sealed on a path only on that path and packet number, and
	/// refuses a short or altered packet without panicking.
	#[test]
	fn seals_per_path() {
		for (_, per_path) in pairs() {
			let keys = per_path.keys(&[1, 2, 3, 4], Side::Client, Version::V1);
			let peer = per_path.keys(&[1, 2, 3, 4], Side::Server, Version::V1);
			let (send, recv) = (&keys.local.packet, &peer.remote.packet);

			let packet = sealed(|p| send.encrypt_in_place_for_path(2, 9, b"hdr", p), b"hello path");
			let opens = |path: u32, packet_number: u64, header: &[u8], packet: &[u8]| {
				recv.decrypt_in_place_for_path(path, packet_number, header, &mut packet.to_vec())
					.is_ok()
			};
			assert!(opens(2, 9, b"hdr", &packet));
			assert!(!opens(1, 9, b"hdr", &packet));
			assert!(!opens(0, 9, b"hdr", &packet));
			assert!(!recv.decrypt_in_place(9, b"hdr", &mut packet.clone()).is_ok());
			assert!(!opens(2, 8, b"hdr", &packet));
			assert!(!opens(2, 9, b"hdx", &packet));
			for at in 0..packet.len() {
				let mut altered = packet.clone();
				altered[at] ^= 1;
				assert!(!opens(2, 9, b"hdr", &altered), "a flipped byte {at} opens");
			}
			for len in 0..TAG_LEN {
				assert!(!opens(2, 9, b"hdr", &packet[..len]), "{len} bytes open");
			}
			let mut copy = packet.clone();
			assert_eq!(
				recv.decrypt_in_place_for_path(2, 9, b"hdr", &mut copy).unwrap(),
				b"hello path"
			);
		}
	}

	/// The per-path suites are statics: rebuilding a provider, or rebuilding it twice, yields the
	/// same suites in the same order, so nothing is allocated or cached per call.
	#[test]
	fn per_path_is_static_and_idempotent() {
		let addresses = |provider: &rustls::crypto::CryptoProvider| {
			provider
				.cipher_suites
				.iter()
				.map(|suite| suite.tls13().map(std::ptr::from_ref))
				.collect::<Vec<_>>()
		};
		let rind = rind_rustls::default_provider();
		let first = crate::provider::per_path(rind.clone()).unwrap();
		let again = crate::provider::per_path(rind.clone()).unwrap();
		let twice = crate::provider::per_path(first.clone()).unwrap();
		assert_eq!(addresses(&again), addresses(&first));
		assert_eq!(addresses(&twice), addresses(&first));
		assert_eq!(
			first.cipher_suites, rind.cipher_suites,
			"the same suites, in rind-rustls's order"
		);
		let tls13: Vec<_> = first
			.cipher_suites
			.iter()
			.filter_map(SupportedCipherSuite::tls13)
			.collect();
		assert_eq!(tls13.len(), SUITES.len());
		for suite in tls13 {
			assert!(SUITES.iter().any(|per_path| std::ptr::eq(suite, &per_path.suite)));
		}
	}

	/// QUIC protection that is not rind-rustls's, though it delegates to it
	struct Foreign;

	impl quic::Algorithm for Foreign {
		fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn quic::PacketKey> {
			AES_128_GCM.rind.packet_key(key, iv)
		}

		fn header_protection_key(&self, key: AeadKey) -> Box<dyn quic::HeaderProtectionKey> {
			AES_128_GCM.rind.header_protection_key(key)
		}

		fn aead_key_len(&self) -> usize {
			AES_128_GCM.rind.aead_key_len()
		}
	}

	/// rind-rustls's AES-128-GCM suite with `quic` as its QUIC protection and `id` as its ID
	fn rind_with(quic: Option<&'static dyn quic::Algorithm>, id: CipherSuite) -> SupportedCipherSuite {
		let rind = AES_128_GCM.suite;
		SupportedCipherSuite::Tls13(Box::leak(Box::new(Tls13CipherSuite {
			common: CipherSuiteCommon {
				suite: id,
				hash_provider: rind.common.hash_provider,
				confidentiality_limit: rind.common.confidentiality_limit,
			},
			hkdf_provider: rind.hkdf_provider,
			aead_alg: rind.aead_alg,
			quic,
		})))
	}

	/// A suite whose QUIC protection is another provider's fails the whole provider, naming it;
	/// one that protects no QUIC packet is kept.
	#[test]
	fn per_path_refuses_other_providers() {
		static FOREIGN: Foreign = Foreign;
		let with = |suite: SupportedCipherSuite| {
			let mut provider = rind_rustls::default_provider();
			provider.cipher_suites.push(suite);
			crate::provider::per_path(provider)
		};

		let foreign = with(rind_with(Some(&FOREIGN), CipherSuite::TLS13_AES_128_GCM_SHA256));
		let err = foreign.expect_err("another provider's QUIC protection is refused");
		assert!(err.to_string().contains("TLS13_AES_128_GCM_SHA256"), "{err}");

		// rind-rustls's QUIC protection under another suite's ID is not rind-rustls's suite
		let renamed = with(rind_with(Some(AES_128_GCM.rind), CipherSuite::TLS13_AES_256_GCM_SHA384));
		assert!(renamed.is_err());

		// A copy of rind-rustls's suite becomes the per-path one
		let copy = with(rind_with(Some(AES_128_GCM.rind), CipherSuite::TLS13_AES_128_GCM_SHA256)).unwrap();
		let copy = copy.cipher_suites.last().unwrap().tls13().unwrap();
		assert!(std::ptr::eq(copy, &SUITES[0].suite));

		let quicless = rind_with(None, CipherSuite::TLS13_AES_128_GCM_SHA256);
		let kept = with(quicless).unwrap();
		assert!(std::ptr::eq(
			kept.cipher_suites.last().unwrap().tls13().unwrap(),
			quicless.tls13().unwrap()
		));
	}
}
