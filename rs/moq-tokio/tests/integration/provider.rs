//! An application picks the crypto backend by installing a rustls provider, and every primitive
//! the transports run goes through it.
//!
//! The installed provider wraps rind's and counts each primitive it is asked for, then a QUIC
//! and a `tls://` connection run with a pinned certificate: each primitive the transports use must
//! have reached the wrapper. Nothing here builds another backend, so the test compiles no C crypto.

use std::{
	fmt,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use rustls::{
	CipherSuite, Error, NamedGroup, SupportedCipherSuite, Tls13CipherSuite,
	crypto::{
		ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom,
		SupportedKxGroup,
		cipher::{AeadKey, Iv, MessageDecrypter, MessageEncrypter, Tls13AeadAlgorithm, UnsupportedOperationError},
		hash::{self, Hash},
		hmac,
		tls13::{Hkdf, HkdfExpander, OkmBlock},
	},
	pki_types::PrivateKeyDer,
	quic,
	sign::SigningKey,
};

/// How often each primitive was asked for.
#[derive(Default)]
struct Counts {
	hkdf: AtomicUsize,
	/// HMACs under a 64-byte key: an endpoint's random stateless reset key. TLS's own HMACs key
	/// with the 32-byte hash length.
	reset: AtomicUsize,
	/// Hashes of a certificate: fingerprints and their pins. TLS hashes its transcript through
	/// contexts, and alone hashes nothing longer than a hash.
	fingerprint: AtomicUsize,
	/// QUIC packet keys on TLS13_AES_128_GCM_SHA256: Initial packets and the handshake.
	quic_aes_128: AtomicUsize,
	/// QUIC packet keys on TLS13_AES_256_GCM_SHA384, which the handshake never negotiates
	/// here: address-validation tokens.
	quic_aes_256: AtomicUsize,
	/// TLS record keys, which only TLS over TCP uses.
	record: AtomicUsize,
	kx: AtomicUsize,
	random: AtomicUsize,
	key: AtomicUsize,
}

impl Counts {
	fn get(&self) -> [(&'static str, usize); 9] {
		let get = |count: &AtomicUsize| count.load(Ordering::Relaxed);
		[
			("hkdf", get(&self.hkdf)),
			("reset", get(&self.reset)),
			("fingerprint", get(&self.fingerprint)),
			("quic_aes_128", get(&self.quic_aes_128)),
			("quic_aes_256", get(&self.quic_aes_256)),
			("record", get(&self.record)),
			("kx", get(&self.kx)),
			("random", get(&self.random)),
			("key", get(&self.key)),
		]
	}

	fn reset(&self) {
		for count in [
			&self.hkdf,
			&self.reset,
			&self.fingerprint,
			&self.quic_aes_128,
			&self.quic_aes_256,
			&self.record,
			&self.kx,
			&self.random,
			&self.key,
		] {
			count.store(0, Ordering::Relaxed);
		}
	}
}

static COUNTS: Counts = Counts {
	hkdf: AtomicUsize::new(0),
	reset: AtomicUsize::new(0),
	fingerprint: AtomicUsize::new(0),
	quic_aes_128: AtomicUsize::new(0),
	quic_aes_256: AtomicUsize::new(0),
	record: AtomicUsize::new(0),
	kx: AtomicUsize::new(0),
	random: AtomicUsize::new(0),
	key: AtomicUsize::new(0),
};

fn bump(count: &AtomicUsize) {
	count.fetch_add(1, Ordering::Relaxed);
}

fn leak<T>(value: T) -> &'static T {
	Box::leak(Box::new(value))
}

struct CountingHkdf(&'static dyn Hkdf);

impl Hkdf for CountingHkdf {
	fn extract_from_zero_ikm(&self, salt: Option<&[u8]>) -> Box<dyn HkdfExpander> {
		bump(&COUNTS.hkdf);
		self.0.extract_from_zero_ikm(salt)
	}

	fn extract_from_secret(&self, salt: Option<&[u8]>, secret: &[u8]) -> Box<dyn HkdfExpander> {
		bump(&COUNTS.hkdf);
		self.0.extract_from_secret(salt, secret)
	}

	fn extract_from_kx_shared_secret(
		&self,
		salt: Option<&[u8]>,
		kx: Box<dyn ActiveKeyExchange>,
		peer_pub_key: &[u8],
	) -> Result<Box<dyn HkdfExpander>, Error> {
		bump(&COUNTS.hkdf);
		self.0.extract_from_kx_shared_secret(salt, kx, peer_pub_key)
	}

	fn expander_for_okm(&self, okm: &OkmBlock) -> Box<dyn HkdfExpander> {
		bump(&COUNTS.hkdf);
		self.0.expander_for_okm(okm)
	}

	fn hmac_sign(&self, key: &OkmBlock, message: &[u8]) -> hmac::Tag {
		if key.as_ref().len() == 64 {
			bump(&COUNTS.reset);
		}
		self.0.hmac_sign(key, message)
	}
}

struct CountingHash(&'static dyn Hash);

impl Hash for CountingHash {
	fn start(&self) -> Box<dyn hash::Context> {
		self.0.start()
	}

	fn hash(&self, data: &[u8]) -> hash::Output {
		if data.len() > 64 {
			bump(&COUNTS.fingerprint);
		}
		self.0.hash(data)
	}

	fn output_len(&self) -> usize {
		self.0.output_len()
	}

	fn algorithm(&self) -> hash::HashAlgorithm {
		self.0.algorithm()
	}
}

struct CountingQuic {
	inner: &'static dyn quic::Algorithm,
	count: &'static AtomicUsize,
}

impl quic::Algorithm for CountingQuic {
	fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn quic::PacketKey> {
		bump(self.count);
		self.inner.packet_key(key, iv)
	}

	fn header_protection_key(&self, key: AeadKey) -> Box<dyn quic::HeaderProtectionKey> {
		self.inner.header_protection_key(key)
	}

	fn aead_key_len(&self) -> usize {
		self.inner.aead_key_len()
	}
}

struct CountingRecord(&'static dyn Tls13AeadAlgorithm);

impl Tls13AeadAlgorithm for CountingRecord {
	fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
		bump(&COUNTS.record);
		self.0.encrypter(key, iv)
	}

	fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
		bump(&COUNTS.record);
		self.0.decrypter(key, iv)
	}

	fn key_len(&self) -> usize {
		self.0.key_len()
	}

	fn extract_keys(
		&self,
		key: AeadKey,
		iv: Iv,
	) -> Result<rustls::ConnectionTrafficSecrets, UnsupportedOperationError> {
		self.0.extract_keys(key, iv)
	}
}

#[derive(Debug)]
struct CountingKx(&'static dyn SupportedKxGroup);

impl SupportedKxGroup for CountingKx {
	fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
		bump(&COUNTS.kx);
		self.0.start()
	}

	fn start_and_complete(&self, peer_pub_key: &[u8]) -> Result<CompletedKeyExchange, Error> {
		bump(&COUNTS.kx);
		self.0.start_and_complete(peer_pub_key)
	}

	fn name(&self) -> NamedGroup {
		self.0.name()
	}

	fn usable_for_version(&self, version: rustls::ProtocolVersion) -> bool {
		self.0.usable_for_version(version)
	}
}

#[derive(Debug)]
struct CountingRandom(&'static dyn SecureRandom);

impl SecureRandom for CountingRandom {
	fn fill(&self, buf: &mut [u8]) -> Result<(), GetRandomFailed> {
		bump(&COUNTS.random);
		self.0.fill(buf)
	}
}

#[derive(Debug)]
struct CountingKeys(&'static dyn KeyProvider);

impl KeyProvider for CountingKeys {
	fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
		bump(&COUNTS.key);
		self.0.load_private_key(key)
	}
}

/// rind's provider with every primitive counted, offering only TLS 1.3 suites, AES-128 first so
/// the handshake never negotiates AES-256 and its QUIC keys come from tokens alone.
fn counting() -> CryptoProvider {
	let rind = rind_rustls::default_provider();
	let mut suites: Vec<&'static Tls13CipherSuite> = rind
		.cipher_suites
		.iter()
		.filter_map(SupportedCipherSuite::tls13)
		.collect();
	suites.sort_by_key(|suite| suite.common.suite != CipherSuite::TLS13_AES_128_GCM_SHA256);

	let cipher_suites = suites
		.into_iter()
		.map(|suite| {
			let quic_count = match suite.common.suite {
				CipherSuite::TLS13_AES_256_GCM_SHA384 => &COUNTS.quic_aes_256,
				_ => &COUNTS.quic_aes_128,
			};
			SupportedCipherSuite::Tls13(leak(Tls13CipherSuite {
				common: rustls::CipherSuiteCommon {
					suite: suite.common.suite,
					hash_provider: leak(CountingHash(suite.common.hash_provider)),
					confidentiality_limit: suite.common.confidentiality_limit,
				},
				hkdf_provider: leak(CountingHkdf(suite.hkdf_provider)),
				aead_alg: leak(CountingRecord(suite.aead_alg)),
				quic: suite.quic.map(|inner| {
					leak(CountingQuic {
						inner,
						count: quic_count,
					}) as &'static dyn quic::Algorithm
				}),
			}))
		})
		.collect();

	CryptoProvider {
		cipher_suites,
		kx_groups: rind
			.kx_groups
			.iter()
			.map(|group| leak(CountingKx(*group)) as &'static dyn SupportedKxGroup)
			.collect(),
		signature_verification_algorithms: rind.signature_verification_algorithms,
		secure_random: leak(CountingRandom(rind.secure_random)),
		key_provider: leak(CountingKeys(rind.key_provider)),
	}
}

impl fmt::Debug for CountingHkdf {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("CountingHkdf")
	}
}

/// Every primitive a server and its pinned clients run reaches the installed provider: the
/// handshake (key exchange, HKDF, key loading), QUIC packet protection, address-validation tokens,
/// stateless reset tokens, the fingerprint pin, and TLS records over TCP.
#[tokio::test]
async fn the_installed_provider_runs_every_primitive() {
	kio::clock::host_time(); // real sockets
	CryptoProvider::install_default(counting()).expect("another provider was installed first");

	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tcp.tls = Some(true);
	let server = config.init().expect("failed to init server");
	let fingerprints = server.certificates().fingerprints();
	let mut listener = server.listen().await.expect("failed to listen");
	let quic = listener.local_addr().expect("no quic addr");
	let tcp = listener.tcp_local_addr().expect("no tcp addr");
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			tokio::spawn(async move {
				let _session = request.ok().await;
				std::future::pending::<()>().await;
			});
		}
	});

	let mut config = moq_tokio::connect::Config::default();
	config.tls.fingerprint = fingerprints;
	let client = config.init(Default::default()).expect("failed to init client");

	// Setup alone loads the generated key and draws the endpoints' reset and token keys.
	for name in ["key", "random"] {
		let (_, count) = COUNTS
			.get()
			.into_iter()
			.find(|(candidate, _)| *candidate == name)
			.unwrap();
		assert!(count > 0, "setup: {name} never reached the installed provider");
	}

	for (url, used) in [
		(
			format!("moqt://127.0.0.1:{}/", quic.port()),
			&[
				"hkdf",
				"reset",
				"fingerprint",
				"quic_aes_128",
				"quic_aes_256",
				"kx",
				"random",
			][..],
		),
		(
			format!("tls://127.0.0.1:{}/", tcp.port()),
			&["hkdf", "fingerprint", "record", "kx", "random"][..],
		),
	] {
		COUNTS.reset();
		let connection = kio::clock::timeout(
			Duration::from_secs(10),
			client
				.clone()
				.with_reconnect(false)
				.connect(url.parse::<url::Url>().unwrap()),
		)
		.await
		.unwrap_or_else(|_| panic!("{url}: timed out"))
		.unwrap_or_else(|err| panic!("{url}: {err}"));
		// The server seals its address-validation tokens just after the handshake.
		if used.contains(&"quic_aes_256") {
			kio::clock::timeout(Duration::from_secs(10), async {
				while COUNTS.quic_aes_256.load(Ordering::Relaxed) == 0 {
					kio::clock::sleep(Duration::from_millis(10)).await;
				}
			})
			.await
			.unwrap_or_else(|_| panic!("{url}: no address-validation token was sealed"));
		}

		let counts = COUNTS.get();
		for name in used {
			let (_, count) = counts.iter().find(|(candidate, _)| candidate == name).unwrap();
			assert!(
				*count > 0,
				"{url}: {name} never reached the installed provider: {counts:?}"
			);
		}
		drop(connection);
	}
}

/// An identity created before choosing the listener and client providers must use
/// each role's own signer and fingerprint implementation.
#[test]
fn identity_uses_the_configured_provider() {
	let identity = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
	let provider = Arc::new(counting());
	let mut listen = moq_tokio::tls::Listen::default();
	listen.provider = Some(provider.clone());
	assert!(listen.configured());
	listen.identity = Some(identity.clone());
	COUNTS.reset();
	let serve = listen.load().unwrap();
	assert!(COUNTS.key.load(Ordering::Relaxed) > 0);
	assert!(COUNTS.fingerprint.load(Ordering::Relaxed) > 0);
	assert_eq!(serve.certificates().fingerprints(), [identity.fingerprint()]);

	let mut connect = moq_tokio::tls::Connect::default();
	connect.provider = Some(provider);
	connect.identity = Some(identity);
	COUNTS.reset();
	connect.build().unwrap();
	assert!(COUNTS.key.load(Ordering::Relaxed) > 0);
}
