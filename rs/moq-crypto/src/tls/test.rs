use super::*;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::ServerName;

type Issuer = rcgen::Issuer<'static, rind_rcgen::KeyPair>;

fn keypair() -> rind_rcgen::KeyPair {
	rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap()
}

/// Certificate parameters for `names`. rcgen gives every certificate the same subject, so each
/// CA names itself as any leaf's issuer.
fn params(names: &[&str]) -> rcgen::CertificateParams {
	let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
	let mut params = rcgen::CertificateParams::new(names).unwrap();
	params.serial_number = Some(1u64.into());
	params
}

/// Parameters valid from the epoch until `not_after`, for a CA or a leaf.
fn dated_params(ca: bool, not_after: i64) -> rcgen::CertificateParams {
	let mut params = params(&[]);
	params.not_before = ::time::OffsetDateTime::UNIX_EPOCH;
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
	if ca {
		params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	}
	params
}

const YEAR_2099: i64 = 4_070_908_800;

/// A certificate valid until `not_after`, and the issuer it signs with when it is a CA.
fn dated(parent: Option<&Issuer>, ca: bool, not_after: i64) -> (CertificateDer<'static>, Issuer) {
	let (key, params) = (keypair(), dated_params(ca, not_after));
	let cert = match parent {
		Some(parent) => params.signed_by(&key, parent).unwrap(),
		None => params.self_signed(&key).unwrap(),
	};
	(cert.into(), Issuer::new(params, key))
}

/// A CA that has not ended, and the issuer it signs with.
fn authority(parent: Option<&Issuer>) -> (CertificateDer<'static>, Issuer) {
	dated(parent, true, YEAR_2099)
}

fn self_signed() -> CertificateDer<'static> {
	params(&["localhost"]).self_signed(&keypair()).unwrap().into()
}

fn pem_cert(cert: &CertificateDer<'_>) -> String {
	pem::encode(&pem::Pem::new("CERTIFICATE", cert.to_vec()))
}

fn pem_key(key: &rind_rcgen::KeyPair) -> String {
	pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der()))
}

/// Write a fresh self-signed certificate for `name` and its key as `cert.pem` and `key.pem` in
/// `dir`, returning both paths.
fn write_pair(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
	let (key, paths) = (keypair(), (dir.join("cert.pem"), dir.join("key.pem")));
	std::fs::write(&paths.0, params(&[name]).self_signed(&key).unwrap().pem()).unwrap();
	std::fs::write(&paths.1, pem_key(&key)).unwrap();
	paths
}

/// A self-signed identity written as PEM files under `dir`.
fn pem_identity(dir: &Path) -> Listen {
	let (cert, key) = write_pair(dir, "localhost");
	Listen {
		cert: vec![cert],
		key: vec![key],
		..Default::default()
	}
}

/// A CA, and a server and a client certificate it signed.
struct Signed {
	ca: String,
	server: (CertificateDer<'static>, PrivateKeyDer<'static>),
	client: (CertificateDer<'static>, PrivateKeyDer<'static>),
}

fn signed_certificates() -> Signed {
	use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
	let (ca, issuer) = authority(None);
	let issue = |names: &[&str], usage| {
		let (key, mut params) = (keypair(), params(names));
		params.extended_key_usages = vec![usage];
		let cert = params.signed_by(&key, &issuer).unwrap().into();
		(cert, PrivatePkcs8KeyDer::from(key.serialize_der()).into())
	};
	Signed {
		ca: pem_cert(&ca),
		server: issue(&["localhost"], ServerAuth),
		client: issue(&[], ClientAuth),
	}
}

/// A client that trusts any server.
fn insecure() -> Connect {
	Connect {
		trust: Trust::Insecure,
		..Default::default()
	}
}

/// Verify client certificates against the CA at `root`, admitting a client without one.
fn optional(root: PathBuf) -> ClientAuth {
	ClientAuth::Roots {
		roots: vec![root],
		require: false,
	}
}

/// Trust only the CA at `root`.
fn rooted(root: PathBuf) -> Trust {
	Trust::Roots {
		roots: vec![root],
		system: false,
	}
}

/// A client that trusts any server and presents `identity`.
fn presenting(identity: (CertificateDer<'static>, PrivateKeyDer<'static>)) -> Arc<rustls::ClientConfig> {
	let provider = crypto::provider();
	Arc::new(
		rustls::ClientConfig::builder_with_provider(provider.clone())
			.with_safe_default_protocol_versions()
			.unwrap()
			.dangerous()
			.with_custom_certificate_verifier(Arc::new(NoCertificateVerification(provider)))
			.with_client_auth_cert(vec![identity.0], identity.1)
			.unwrap(),
	)
}

/// The process's provider without its SHA-256 suites.
fn without_sha256() -> crypto::Provider {
	let mut provider = (*crate::provider::rind()).clone();
	provider.cipher_suites.retain(|suite| {
		suite
			.tls13()
			.is_some_and(|suite| suite.common.hash_provider.algorithm() != rustls::crypto::hash::HashAlgorithm::SHA256)
	});
	assert!(!provider.cipher_suites.is_empty());
	Arc::new(provider)
}

/// A provider with no SHA-256 suite can't fingerprint, so generating an identity and
/// fingerprinting or pinning a peer refuse instead of panicking.
#[test]
fn no_sha256_refuses_fingerprints() {
	let provider = without_sha256();
	assert!(matches!(
		FingerprintVerifier::new(provider.clone(), vec![[0; 32]]),
		Err(Error::NoSha256)
	));
	(*provider).clone().install_default().unwrap();

	assert!(matches!(Identity::generate(["localhost"]), Err(Error::NoSha256)));
	let pinned = Connect {
		trust: Trust::Fingerprints(vec![[0u8; 32]]),
		..Default::default()
	};
	assert!(matches!(pinned.build(), Err(Error::NoSha256)));
	let peer = PeerIdentity::from_chain(vec![CertificateDer::from(vec![1, 2, 3])]);
	assert_eq!(peer.fingerprint(), None);
}

/// A listener on a provider with no SHA-256 suite still serves its certificate files, and just
/// reports no fingerprint.
#[test]
fn no_sha256_still_serves_files() {
	let provider = without_sha256();
	let dir = tempfile::tempdir().unwrap();
	let mut config = Listen {
		provider: Some(provider.clone()),
		..pem_identity(dir.path())
	};
	let serve = config.load().unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	serve.config(Vec::new()).unwrap();

	let chain = read_certs(&config.cert[0]).unwrap();
	let connect = Connect {
		provider: Some(provider),
		..Default::default()
	};
	for peer in [serve.peer(chain.clone()), connect.peer(chain).unwrap()] {
		assert_eq!(peer.fingerprint(), None);
		assert!(matches!(peer.lineage(), Err(Error::NoSha256)));
	}
	config.client_auth = ClientAuth::Any { require: false };
	assert!(matches!(config.load(), Err(Error::NoSha256)));
	config.client_auth = optional(config.cert[0].clone());
	assert!(matches!(config.load(), Err(Error::NoSha256)));
}

/// Every handle on one identity follows a rotation together, which waits for a matching pair,
/// while a handshake that already resolved keeps its certificate. The generated certificate is
/// not a file, so the rotation leaves it: a fresh leaf would break anyone pinning the old one.
#[test]
fn shared_identity_keeps_a_valid_snapshot_through_rotation() {
	let dir = tempfile::tempdir().unwrap();
	let trigger = ReloadTrigger::default();
	let config = Listen {
		reload: Some(trigger.clone()),
		generate: vec!["generated.invalid".into()],
		..pem_identity(dir.path())
	};
	let serving = config.load().unwrap();
	let sibling = serving.clone();
	let certificates = sibling.certificates();
	let previous = certificates.fingerprints();
	let leaf = read_certs(&config.cert[0]).unwrap().remove(0);
	let resolved = serving.0.certs.select(Some("localhost")).unwrap();
	let first = serving.config(Vec::new()).unwrap();
	let second = sibling.config(Vec::new()).unwrap();
	assert!(Arc::ptr_eq(&first.cert_resolver, &second.cert_resolver));

	let staged = tempfile::tempdir().unwrap();
	let (cert, key) = write_pair(staged.path(), "localhost");
	std::fs::copy(cert, &config.cert[0]).unwrap();
	trigger.reload();
	assert_eq!(certificates.fingerprints(), previous);
	std::fs::copy(key, &config.key[0]).unwrap();
	trigger.reload();
	let [rotated, generated] = &certificates.fingerprints()[..] else {
		panic!("expected both certificates");
	};
	assert_ne!(rotated, &previous[0]);
	assert_eq!(generated, &previous[1]);
	assert_eq!(certificates.fingerprints(), serving.certificates().fingerprints());
	assert_eq!(resolved.rustls.cert[0], leaf);
}

/// Every way to ask for a verified server, and each combination that would silently ignore some
/// of what it was given.
#[test]
fn flags_convert_to_one_trust_policy() {
	type Outcome = std::result::Result<Trust, fn(&Error) -> bool>;
	let pin = sha256(self_signed().as_ref());
	let root = PathBuf::from("/does-not-exist.pem");
	let roots = |system| {
		Ok(Trust::Roots {
			roots: vec![root.clone()],
			system,
		})
	};
	let pinned = || Ok(Trust::Fingerprints(vec![pin]));
	let ignored: Outcome = Err(|err| matches!(err, Error::DisableVerifyWithTrust));
	let bypassed: Outcome = Err(|err| matches!(err, Error::FingerprintWithRoots));
	let nobody: Outcome = Err(|err| matches!(err, Error::NoRoots));

	// (insecure, pinned, rooted) for each of system roots unset, off, and on.
	let cases: [((bool, bool, bool), [Outcome; 3]); 8] = [
		((false, false, false), [Ok(Trust::System), nobody, Ok(Trust::System)]),
		((false, false, true), [roots(false), roots(false), roots(true)]),
		((false, true, false), [pinned(), pinned(), bypassed.clone()]),
		(
			(false, true, true),
			[bypassed.clone(), bypassed.clone(), bypassed.clone()],
		),
		(
			(true, false, false),
			[Ok(Trust::Insecure), Ok(Trust::Insecure), ignored.clone()],
		),
		((true, false, true), [ignored.clone(), ignored.clone(), ignored.clone()]),
		((true, true, false), [ignored.clone(), ignored.clone(), ignored.clone()]),
		((true, true, true), [ignored.clone(), ignored.clone(), ignored.clone()]),
	];
	for ((insecure, pinned, rooted), outcomes) in cases {
		for (system_roots, expected) in [None, Some(false), Some(true)].into_iter().zip(outcomes) {
			let flags = cli::Connect {
				insecure: insecure.then_some(true),
				fingerprint: pinned.then(|| hex::encode(pin)).into_iter().collect(),
				root: rooted.then(|| root.clone()).into_iter().collect(),
				system_roots,
				..Default::default()
			};
			let label = format!("{flags:?}");
			match (Connect::try_from(flags), expected) {
				(Ok(connect), Ok(trust)) => assert_eq!(connect.trust, trust, "{label}"),
				(Err(err), Err(expected)) => assert!(expected(&err), "{label}: {err}"),
				(converted, _) => panic!("{label}: {converted:?}"),
			}
		}
	}

	let malformed = |fingerprint: &str| {
		Connect::try_from(cli::Connect {
			fingerprint: vec![fingerprint.into()],
			..Default::default()
		})
	};
	assert!(matches!(malformed("not-hex"), Err(Error::Fingerprint(_))));
	assert!(matches!(malformed("abcd"), Err(Error::FingerprintLength(2))));
	assert!(matches!(
		Trust::fingerprints(["abcd"]),
		Err(Error::FingerprintLength(2))
	));
	assert_eq!(Trust::fingerprints([hex::encode(pin)]).unwrap(), pinned().ok().unwrap());
}

/// A typed policy that could never verify a peer is refused up front, not read as "trust the
/// platform" or left to fail every handshake.
#[test]
fn empty_trust_is_refused() {
	let build = |trust| {
		Connect {
			trust,
			..Default::default()
		}
		.build()
		.map(drop)
	};
	let nobody = |system| Trust::Roots {
		roots: Vec::new(),
		system,
	};
	assert!(matches!(
		build(Trust::Fingerprints(Vec::new())),
		Err(Error::NoFingerprints)
	));
	assert!(matches!(build(nobody(false)), Err(Error::NoRoots)));
	build(nobody(true)).unwrap();

	for require in [false, true] {
		let listen = Listen {
			generate: vec!["localhost".into()],
			client_auth: ClientAuth::Roots {
				roots: Vec::new(),
				require,
			},
			..Default::default()
		};
		assert!(matches!(listen.load(), Err(Error::NoClientRoots)));
	}
	let identity = Connect {
		identity: ClientIdentity::Der {
			certs: Vec::new(),
			key: Identity::generate(["localhost"]).unwrap().pair.key.clone(),
		},
		..insecure()
	};
	assert!(matches!(identity.build(), Err(Error::Empty)));
}

/// An in-memory certificate is refused with a key that isn't its own.
#[test]
fn a_client_identity_needs_its_own_key() {
	let [identity, other] = [(); 2].map(|()| Identity::generate(["localhost"]).unwrap());
	let presenting = |key: &Identity| Connect {
		identity: ClientIdentity::Der {
			certs: vec![identity.pair.cert.clone()],
			key: key.pair.key.clone(),
		},
		..insecure()
	};
	presenting(&identity).build().unwrap();
	assert!(matches!(presenting(&other).build(), Err(Error::Rustls(_))));
}

#[test]
fn config_errors_name_rust_fields_and_cli_flags() {
	let pin = hex::encode([0u8; 32]);
	let cases = [
		(
			cli::Connect {
				system_roots: Some(false),
				..Default::default()
			},
			"no trusted roots: set tls.root, enable tls.system_roots, or use tls.fingerprint / tls.insecure (--connect-tls-root, --connect-tls-system-roots, --connect-tls-fingerprint, or --connect-tls-insecure)",
		),
		(
			cli::Connect {
				fingerprint: vec![pin.clone()],
				root: vec!["/does-not-exist.pem".into()],
				..Default::default()
			},
			"tls.fingerprint cannot be combined with tls.root or tls.system_roots (--connect-tls-fingerprint with --connect-tls-root or --connect-tls-system-roots): fingerprint pinning bypasses CA verification",
		),
		(
			cli::Connect {
				insecure: Some(true),
				fingerprint: vec![pin],
				..Default::default()
			},
			"tls.insecure cannot be combined with tls.fingerprint, tls.root, or tls.system_roots (--connect-tls-insecure with --connect-tls-fingerprint, --connect-tls-root, or --connect-tls-system-roots): it accepts every certificate, so the trust material would be ignored",
		),
		(
			cli::Connect {
				cert: Some("/nonexistent/cert.pem".into()),
				..Default::default()
			},
			"both tls.cert and tls.key (--connect-tls-cert and --connect-tls-key) must be provided",
		),
		(
			cli::Connect {
				key: Some("/nonexistent/key.pem".into()),
				..Default::default()
			},
			"both tls.cert and tls.key (--connect-tls-cert and --connect-tls-key) must be provided",
		),
	];

	for (flags, expected) in cases {
		assert_eq!(Connect::try_from(flags).unwrap_err().to_string(), expected);
	}
}

#[test]
fn a_pin_matches_only_its_leaf() {
	let cert = self_signed();
	let verifier = FingerprintVerifier::new(crypto::provider(), vec![sha256(cert.as_ref())]).unwrap();
	let name = ServerName::try_from("localhost").unwrap();
	let verify = |cert: &_| verifier.verify_server_cert(cert, &[], &name, &[], UnixTime::now());
	assert!(verify(&cert).is_ok());
	assert!(verify(&self_signed()).is_err());
}

#[test]
fn peer_identity_serial_is_unpadded_lowercase_hex() {
	let key = keypair();
	for (serial, expected) in [
		(vec![0], "0"),
		(vec![0x0a, 0xbc], "abc"),
		// DER adds a zero sign byte before a high bit. Keep all 20 octets of magnitude.
		(vec![0xfe; 20], "fefefefefefefefefefefefefefefefefefefefe"),
	] {
		let mut params = params(&[]);
		params.serial_number = Some(serial.into());
		let cert = params.self_signed(&key).unwrap();
		let peer = PeerIdentity::from_chain(vec![cert.into()]);
		assert_eq!(peer.serial().as_deref(), Some(expected));
	}
	for chain in [Vec::new(), vec![CertificateDer::from(vec![1, 2, 3])]] {
		assert_eq!(PeerIdentity::from_chain(chain).serial(), None);
	}
}

/// The leaf's `notAfter`, clamped to what the wall clock holds.
#[test]
fn peer_identity_expiry_reads_not_after() {
	let last = kio::clock::Wall::UNIX_EPOCH.saturating_add(std::time::Duration::MAX);
	// rcgen's default notAfter is in 4096.
	for (seconds, expected) in [
		(2_000_000_000, wall(2_000_000_000)),
		(-1, kio::clock::Wall::UNIX_EPOCH),
		(18_446_744_074, last),
		(67_090_118_400, last),
	] {
		let mut params = params(&["localhost"]);
		params.not_after = ::time::OffsetDateTime::from_unix_timestamp(seconds).unwrap();
		let cert = params.self_signed(&keypair()).unwrap().into();
		assert_eq!(PeerIdentity::from_chain(vec![cert]).expiry(), Some(expected));
	}
}

/// One identity covers both roles, so a peer is the same principal whether it dialed or
/// accepted: the fingerprint it published. That is what the mesh identifies peers by.
#[test]
fn an_identity_is_the_same_principal_in_both_roles() {
	let identity = Identity::generate(["localhost"]).unwrap();
	let serve = Listen {
		identity: Some(identity.clone()),
		client_auth: ClientAuth::Any { require: false },
		..Default::default()
	}
	.load()
	.unwrap();
	assert_eq!(serve.certificates().fingerprints(), [identity.fingerprint()]);
	let client = Connect {
		identity: identity.clone().into(),
		..insecure()
	};
	let client = Arc::new(client.build().unwrap());
	let (client, server) = handshake(client, serve.config(Vec::new()).unwrap(), "localhost").unwrap();
	for chain in [client.peer_certificates(), server.peer_certificates()] {
		let peer = PeerIdentity::from_chain(chain.unwrap().to_vec());
		assert_eq!(peer.fingerprint().as_deref(), Some(identity.fingerprint()));
	}
}

/// Each client-auth policy admits exactly the clients it names: with no certificate, with one
/// from its CA, and with a stranger's.
#[test]
fn client_auth_follows_its_policy() {
	let (trusted, stranger) = (signed_certificates(), signed_certificates());
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, trusted.ca).unwrap();
	let clients = [
		Arc::new(insecure().build().unwrap()),
		presenting(trusted.client),
		presenting(stranger.client),
	];
	let roots = |require| ClientAuth::Roots {
		roots: vec![root.clone()],
		require,
	};
	for (client_auth, admitted) in [
		(ClientAuth::None, [true, true, true]),
		(roots(false), [true, true, false]),
		(roots(true), [false, true, false]),
		(ClientAuth::Any { require: false }, [true, true, true]),
		(ClientAuth::Any { require: true }, [false, true, true]),
	] {
		let server = Listen {
			generate: vec!["localhost".into()],
			client_auth: client_auth.clone(),
			..Default::default()
		}
		.server_config(Vec::new())
		.unwrap();
		let outcomes = clients
			.clone()
			.map(|client| handshake_kinds(client, server.clone()).is_ok());
		assert_eq!(outcomes, admitted, "{client_auth:?}");
	}
}

/// The listen flags carry over unchanged, and their roots stay optional: nothing on the command
/// line may lock out browsers, which send no certificate.
#[test]
fn listen_flags_convert_without_requiring_a_certificate() {
	let flags = cli::Listen {
		cert: vec!["cert.pem".into()],
		key: vec!["key.pem".into()],
		generate: vec!["localhost".into()],
		..Default::default()
	};
	assert!(flags.configured());
	assert!(!cli::Listen::default().configured());
	let listen = Listen::try_from(flags.clone()).unwrap();
	assert_eq!(
		(&listen.cert, &listen.key, &listen.generate),
		(&flags.cert, &flags.key, &flags.generate)
	);
	assert_eq!(listen.client_auth, ClientAuth::None);

	let listen = Listen::try_from(cli::Listen {
		root: vec!["ca.pem".into()],
		..flags
	})
	.unwrap();
	assert_eq!(listen.client_auth, optional("ca.pem".into()));
}

/// A name no certificate covers on a listener holding several can mean one is missing, so it
/// warns. A handshake without SNI, such as a health probe by IP, or a lone certificate, which
/// is the only choice, falls back without a warning. A covered name logs nothing.
#[tracing_test::traced_test]
#[test]
fn only_a_named_miss_among_several_certificates_warns() {
	let (one, two) = (serve_certs(&["a.invalid"]), serve_certs(&["a.invalid", "b.invalid"]));
	assert!(served(&one, None, 0));
	assert!(served(&two, None, 0));
	assert!(served(&one, Some("other.invalid"), 0));
	assert!(served(&two, Some("b.invalid"), 1));
	assert!(served(&two, Some("other.invalid"), 0));
	logs_assert(|lines| fallback_levels(lines, &["DEBUG", "DEBUG", "DEBUG", "WARN"]));
}

/// Every config built from one identity asks an external resolver per handshake, so a
/// certificate it swaps in reaches each listener, QUIC or plain TLS, without a rebuild.
#[test]
fn external_resolver_answers_every_handshake() {
	#[derive(Debug)]
	struct Counting(Arc<rustls::sign::CertifiedKey>, std::sync::atomic::AtomicUsize);
	impl rustls::server::ResolvesServerCert for Counting {
		fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
			self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			Some(self.0.clone())
		}
	}

	let identity = Identity::generate(["localhost"]).unwrap();
	let resolver = Arc::new(Counting(
		identity.pair.sign(&crypto::provider()).unwrap(),
		Default::default(),
	));
	let listen = Listen {
		resolver: Some(resolver.clone()),
		..Default::default()
	};
	let serve = listen.load().unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	let client = Arc::new(insecure().build().unwrap());
	for (index, server) in [
		serve.config(Vec::new()).unwrap(),
		serve.config(Vec::new()).unwrap(),
		listen.server_config(Vec::new()).unwrap(),
	]
	.into_iter()
	.enumerate()
	{
		handshake_kinds(client.clone(), server).unwrap();
		assert_eq!(resolver.1.load(std::sync::atomic::Ordering::Relaxed), index + 1);
	}
}

/// An external resolver retains CA verification of presented client certificates.
#[test]
fn external_resolver_retains_client_roots() {
	let (trusted, other) = (signed_certificates(), signed_certificates());
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, trusted.ca).unwrap();
	let (cert, key) = trusted.server;
	let key = rustls::sign::CertifiedKey::from_der(vec![cert], key, &crypto::provider()).unwrap();
	let serve = Listen {
		resolver: Some(Arc::new(rustls::sign::SingleCertAndKey::from(key))),
		client_auth: optional(root),
		..Default::default()
	}
	.load()
	.unwrap();
	let tls = serve.config(Vec::new()).unwrap();
	assert!(handshake_kinds(presenting(trusted.client), tls.clone()).is_ok());
	assert!(handshake_kinds(presenting(other.client), tls).is_err());
}

/// The SHA-256 digest of `data` on the process's provider.
fn sha256(data: &[u8]) -> [u8; 32] {
	sha(&crypto::provider()).unwrap().hash(data)
}

#[test]
fn resolved_config_keeps_reload_owner_alive() {
	let serve = Listen {
		generate: vec!["localhost".into()],
		..Default::default()
	}
	.load()
	.unwrap();
	let owner = Arc::downgrade(&serve.0);
	let config = serve.config(Vec::new()).unwrap();
	drop(serve);
	assert!(owner.upgrade().is_some(), "a TLS config must retain its reload owner");
	drop(config);
	assert!(owner.upgrade().is_none(), "the final config releases the reload owner");
}

/// Outside a runtime, file-backed certificates still load and watch.
#[cfg(feature = "watch")]
#[test]
fn loading_outside_a_runtime_watches() {
	let dir = tempfile::tempdir().unwrap();
	pem_identity(dir.path())
		.load()
		.expect("file-backed certificates watch without a runtime");
}

#[cfg(feature = "watch")]
#[test]
fn an_unwatchable_identity_refuses_startup() {
	let dir = tempfile::tempdir().unwrap();
	let missing = dir.path().join("missing/cert.pem");
	let config = Listen {
		cert: vec![missing.clone()],
		key: vec![missing.clone()],
		..Default::default()
	};
	let error = Reload::spawn(Arc::new(ServeCerts::new(crypto::provider())), config, Source::Default).unwrap_err();
	assert!(matches!(error, Error::Watch(_)));
	let initial = rustls::server::WebPkiClientVerifier::no_client_auth();
	let reload = initial.clone();
	let result = ReloadingClientVerifier::new(Source::Default, &[missing], initial, move || Ok(reload.clone()));
	assert!(matches!(result, Err(Error::Watch(_))));
}

/// The reload watcher never keeps the certificates alive: dropping the listener
/// releases them and stops the watcher, which would otherwise hold an OS directory
/// watch and the keys for the rest of the process.
#[cfg(feature = "watch")]
#[test]
fn dropping_the_reload_guard_releases_the_certificates() {
	// A dedicated directory, not `/tmp`: the watcher registers the parent, and
	// `/tmp` is shared by every other tempfile in the process (and the host), so
	// it is the first path to hit inotify's per-user cap.
	let dir = tempfile::TempDir::new().unwrap();
	let config = pem_identity(dir.path());
	let certs = Arc::new(ServeCerts::new(crypto::provider()));
	certs.load_certs(&config).unwrap();
	let weak = Arc::downgrade(&certs);

	let reload = match Reload::spawn(certs.clone(), config, Source::Default) {
		Ok(reload) => reload,
		Err(err) => {
			// The host is out of inotify watches; startup would refuse, and this
			// test cannot observe the release. CI still exercises the real path.
			eprintln!("skipping dropping_the_reload_guard_releases_the_certificates: {err}");
			return;
		}
	};
	drop(certs);
	// Stop the watcher first, so an event it reports late can't hold the certificates mid-reload.
	drop(reload);
	assert!(weak.upgrade().is_none(), "the watcher must not hold the certificates");
}

/// Dropping a listener returns while its reload is stuck reading a file, and that
/// reload keeps serving the last good pair. On macOS, FSEvents joins its callback
/// thread on drop, so a read on that thread would hang the drop with it.
#[cfg(all(target_os = "linux", feature = "watch"))]
#[test]
fn dropping_the_reload_guard_does_not_wait_for_a_blocked_read() {
	let dir = tempfile::TempDir::new().unwrap();
	let config = pem_identity(dir.path());
	let certs = Arc::new(ServeCerts::new(crypto::provider()));
	certs.load_certs(&config).unwrap();
	let before = Certificates::new(certs.info.clone()).fingerprints();

	let reload = match Reload::spawn(certs.clone(), config.clone(), Source::Default) {
		Ok(reload) => reload,
		Err(err) => {
			// The host is out of inotify watches; startup would refuse, and this
			// test cannot observe the drop. CI still exercises the real path.
			eprintln!("skipping dropping_the_reload_guard_does_not_wait_for_a_blocked_read: {err}");
			return;
		}
	};

	// Replace the certificate with a FIFO, whose open blocks the reload until a writer arrives.
	std::fs::remove_file(&config.cert[0]).unwrap();
	let status = std::process::Command::new("mkfifo")
		.arg(&config.cert[0])
		.status()
		.unwrap();
	assert!(status.success());
	// Opening the write end waits for the reload to open the read end, so once this
	// returns the reload is parked on a read only this writer can finish.
	let writer = std::fs::OpenOptions::new().write(true).open(&config.cert[0]).unwrap();

	drop(reload);

	// An empty read fails the reload, which keeps the previous pair.
	drop(writer);
	drop(certs.serial.lock().unwrap());
	assert_eq!(Certificates::new(certs.info.clone()).fingerprints(), before);
}

/// Rotating a file-backed pair on disk reaches the served certificates through the
/// real file watcher, with no reload called by hand.
#[cfg(all(target_os = "linux", feature = "watch"))]
#[tokio::test]
async fn rotating_the_files_reloads_the_served_certificate() {
	kio::clock::host_time(); // a real OS file watcher
	let dir = tempfile::TempDir::new().unwrap();
	let config = pem_identity(dir.path());
	let serve = config.load().expect("file-backed certificates load");
	let certificates = serve.certificates();
	let before = certificates.fingerprints();

	// Write the new pair beside the old one, then rename each into place, as
	// cert-manager does. The first rename leaves a mismatched pair, which keeps
	// serving the old one; the second completes the rotation.
	let staged = dir.path().join("staged");
	std::fs::create_dir(&staged).unwrap();
	let next = pem_identity(&staged);
	std::fs::rename(&next.key[0], &config.key[0]).unwrap();
	std::fs::rename(&next.cert[0], &config.cert[0]).unwrap();

	// A real OS watcher reports on its own thread, so wait on the host clock.
	let start = kio::clock::now();
	while certificates.fingerprints() == before {
		assert!(
			start.elapsed() < std::time::Duration::from_secs(30),
			"the rotation was never reloaded"
		);
		kio::clock::sleep(std::time::Duration::from_millis(10)).await;
	}
	assert_eq!(certificates.fingerprints(), serve.certificates().fingerprints());
}

#[test]
fn any_client_certificate_proves_its_leaf_key() {
	let listen = Listen {
		generate: vec!["localhost".into()],
		client_auth: ClientAuth::Any { require: false },
		..Default::default()
	};
	let server = listen.load().unwrap().config(Vec::new()).unwrap();
	let identity = Identity::generate(["client"]).unwrap();
	let mut client = Connect {
		identity: identity.clone().into(),
		..insecure()
	}
	.build()
	.unwrap();
	handshake_kinds(Arc::new(client.clone()), server.clone()).unwrap();
	// Bypass the normal key-pair check to present the same leaf with a different signer.
	let other = Identity::generate(["other"]).unwrap();
	let signer = other.pair.sign(client.crypto_provider()).unwrap();
	let mismatched = rustls::sign::CertifiedKey::new(vec![identity.pair.cert.clone()], signer.key.clone());
	client.client_auth_cert_resolver = Arc::new(IdentityResolver(Arc::new(mismatched)));
	assert!(handshake_kinds(Arc::new(client), server).is_err());
}

/// A listener serving one self-signed identity per name, in order.
fn serve_certs(names: &[&str]) -> ServeCerts {
	let provider = crypto::provider();
	let certs = ServeCerts::new(provider.clone());
	certs.set_certs(
		names
			.iter()
			.map(|name| {
				let signer = generate(&[name.to_string()]).unwrap().sign(&provider).unwrap();
				Arc::new(Certified::signed(&provider, signer))
			})
			.collect(),
	);
	certs
}

/// Whether `select` served the `index`th configured certificate.
fn served(certs: &ServeCerts, server_name: Option<&str>, index: usize) -> bool {
	let expected = certs.info.read().unwrap().certs[index].clone();
	Arc::ptr_eq(&certs.select(server_name).unwrap(), &expected)
}

/// The level of each fallback `select` logged, in order.
fn fallback_levels(lines: &[&str], expected: &[&str]) -> std::result::Result<(), String> {
	let levels: Vec<&str> = lines
		.iter()
		.filter(|line| line.contains("no SNI certificate found"))
		.filter_map(|line| line.split_whitespace().nth(1))
		.collect();
	if levels == expected {
		Ok(())
	} else {
		Err(format!("fallback levels {levels:?}, expected {expected:?}"))
	}
}

/// The deprecated constructor still serves a resolver alone and refuses any other
/// certificate source.
#[tokio::test]
#[expect(deprecated, reason = "covers the deprecated constructor")]
async fn deprecated_serve_resolver_refuses_other_sources() {
	let identity = Identity::generate(["localhost"]).unwrap();
	let resolver: Arc<dyn rustls::server::ResolvesServerCert> = Arc::new(rustls::sign::SingleCertAndKey::from(
		identity.pair.sign(&crypto::provider()).unwrap(),
	));
	let mixed = Listen {
		generate: vec!["localhost".into()],
		..Default::default()
	};
	assert!(matches!(
		Serve::resolver(resolver.clone(), &mixed),
		Err(Error::ConflictingResolver)
	));
	let serve = Serve::resolver(resolver, &Listen::default()).unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	let client = Arc::new(insecure().build().unwrap());
	handshake_kinds(client, serve.config(Vec::new()).unwrap()).unwrap();
}

/// A resolver answers the names it manages, and the loaded certificates answer
/// the rest by SNI; fingerprints cover only the loaded ones.
#[tokio::test]
async fn resolver_falls_through_to_loaded_certificates() {
	#[derive(Debug)]
	struct Managed(Arc<rustls::sign::CertifiedKey>);
	impl rustls::server::ResolvesServerCert for Managed {
		fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
			(hello.server_name() == Some("managed.test")).then(|| self.0.clone())
		}
	}

	let managed = Identity::generate(["managed.test"]).unwrap();
	let resolver: Arc<dyn rustls::server::ResolvesServerCert> =
		Arc::new(Managed(managed.pair.sign(&crypto::provider()).unwrap()));
	let fallback = Identity::generate(["localhost"]).unwrap();
	let listen = Listen {
		resolver: Some(resolver.clone()),
		identity: Some(fallback.clone()),
		..Default::default()
	};
	let serve = listen.load().unwrap();
	assert_eq!(
		serve.certificates().fingerprints(),
		vec![fallback.fingerprint().to_owned()]
	);
	let client = Arc::new(insecure().build().unwrap());
	let served = |server: Arc<rustls::ServerConfig>, name: &str| {
		let (client, _) = handshake(client.clone(), server, name).unwrap();
		client.peer_certificates().unwrap()[0].clone()
	};
	for server in [
		serve.config(Vec::new()).unwrap(),
		listen.server_config(Vec::new()).unwrap(),
	] {
		assert_eq!(&served(server.clone(), "managed.test"), &managed.pair.cert);
		assert_eq!(&served(server, "localhost"), &fallback.pair.cert);
	}

	// A generated certificate falls through the same way.
	let generated = Listen {
		resolver: Some(resolver),
		generate: vec!["localhost".into()],
		..Default::default()
	}
	.load()
	.unwrap();
	let leaf = served(generated.config(Vec::new()).unwrap(), "localhost");
	assert_eq!(
		PeerIdentity::from_chain(vec![leaf]).fingerprint(),
		generated.certificates().fingerprints().first().cloned()
	);
}

fn hashes(certs: &[&CertificateDer<'static>]) -> Vec<String> {
	certs.iter().map(|cert| hex::encode(sha256(cert.as_ref()))).collect()
}

/// Lineage lists the leaf and each certificate it descends from, nearest first, whatever order
/// the client sent them in, and ends at the listener root the chain verified against. It never
/// lists a certificate the leaf was not issued under.
#[test]
fn lineage_follows_signatures_not_presentation() {
	let (root, root_issuer) = authority(None);
	let (intermediate, issuer) = authority(Some(&root_issuer));
	let (stranger, _) = authority(None);
	let (leaf, _) = dated(Some(&issuer), false, YEAR_2099);

	let roots = [stranger.clone(), root.clone()];
	let full = [&leaf, &intermediate, &root];
	for (chain, roots, expected) in [
		(&[&leaf][..], None, &[&leaf][..]),
		(&[&leaf, &intermediate], None, &[&leaf, &intermediate]),
		(&[&leaf, &root, &stranger, &intermediate], None, &full),
		(&[&leaf, &intermediate], Some(&roots), &full),
		// A root the client also sent is listed once.
		(&[&leaf, &intermediate, &root], Some(&roots), &full),
	] {
		let chain = chain.iter().map(|cert| (*cert).clone()).collect();
		let peer = match roots {
			Some(roots) => PeerIdentity::new(crypto::provider(), chain, roots, true),
			None => PeerIdentity::from_chain(chain),
		};
		assert_eq!(peer.lineage().unwrap(), hashes(expected));
	}
}

/// [`Serve::peer`] and [`Connect::peer`] carry the roots each side verified against. A dialer
/// trusts none until it builds, and authenticates nothing with verification disabled.
#[test]
fn both_sides_trace_a_peer_to_their_root() {
	let (root, root_issuer) = authority(None);
	let (intermediate, issuer) = authority(Some(&root_issuer));
	let (leaf, _) = dated(Some(&issuer), false, YEAR_2099);
	let chain = vec![leaf.clone(), intermediate.clone()];
	let full = hashes(&[&leaf, &intermediate, &root]);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	std::fs::write(&path, pem_cert(&root)).unwrap();

	let listen = Listen {
		generate: vec!["localhost".into()],
		client_auth: optional(path.clone()),
		..Default::default()
	};
	assert_eq!(listen.load().unwrap().peer(chain.clone()).lineage().unwrap(), full);

	let connect = Connect {
		trust: rooted(path),
		..Default::default()
	};
	let lineage = || connect.peer(chain.clone()).unwrap().lineage().unwrap();
	assert_eq!(lineage(), hashes(&[&leaf, &intermediate]));
	connect.build().unwrap();
	assert_eq!(lineage(), full);

	let insecure = insecure();
	insecure.build().unwrap();
	assert!(insecure.peer(chain).is_none());
}

/// A root rotated out stays reachable, so an identity built after the rotation still ends at
/// the root its handshake verified against.
#[test]
fn client_roots_keep_a_rotated_out_root() {
	let (old, old_issuer) = authority(None);
	let (new, _) = authority(None);
	let (leaf, _) = dated(Some(&old_issuer), false, YEAR_2099);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	let provider = crypto::provider();
	let roots = TrustedRoots::default();
	for root in [&old, &new, &new] {
		std::fs::write(&path, pem_cert(root)).unwrap();
		Listen::build_client_verifier(std::slice::from_ref(&path), false, &provider, &roots).unwrap();
	}
	assert_eq!(roots.current().len(), 2, "a reloaded root is held once");
	let peer = PeerIdentity::new(provider, vec![leaf.clone()], &roots.current(), true);
	assert_eq!(peer.lineage().unwrap(), hashes(&[&leaf, &old]));
}

/// [`trace`] at `now` against listener `roots`.
fn traced(chain: &[&CertificateDer<'static>], roots: &[&CertificateDer<'static>], now: u64) -> Verdict {
	let own = |certs: &[&CertificateDer<'static>]| certs.iter().map(|cert| (*cert).clone()).collect::<Vec<_>>();
	let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(now));
	trace(&crypto::provider(), &own(chain), &own(roots), true, now)
}

/// The chain ends with whichever certificate below the root ends first. The root's own
/// dates never count, as TLS trusts it regardless.
#[test]
fn a_chain_ends_with_its_earliest_certificate() {
	for (leaf_end, issuer_end, scoped_end, expected) in [
		(3000, 4000, 5000, 3000),
		(5000, 3000, 4000, 3000),
		(5000, 4000, 3000, 3000),
	] {
		let (root, root_issuer) = dated(None, true, 1000);
		let (scoped, scoped_issuer) = dated(Some(&root_issuer), true, scoped_end);
		let (issuer, issuer_issuer) = dated(Some(&scoped_issuer), true, issuer_end);
		let (leaf, _) = dated(Some(&issuer_issuer), false, leaf_end);
		let chain = [&leaf, &issuer, &scoped];
		let Verdict::Traced(trace) = traced(&chain, &[&root], 2000) else {
			panic!("a valid chain traces");
		};
		assert_eq!(trace.lineage, hashes(&[&leaf, &issuer, &scoped, &root]));
		assert_eq!(trace.expiry, wall(expected));

		// Sending the root changes nothing.
		let Verdict::Traced(sent) = traced(&[&leaf, &issuer, &scoped, &root], &[&root], 500) else {
			panic!("a valid chain traces");
		};
		assert_eq!((sent.lineage, sent.expiry), (trace.lineage, trace.expiry));

		assert!(
			matches!(traced(&chain, &[&root], expected + 1), Verdict::Untraced(_)),
			"a chain past its end does not trace"
		);
	}
}

/// A root's dates count where it sits below another root, and not where it ends the path.
#[test]
fn a_root_below_another_counts() {
	let (root, root_issuer) = dated(None, true, 9000);
	let (issuer, issuer_issuer) = dated(Some(&root_issuer), true, 3000);
	let (leaf, _) = dated(Some(&issuer_issuer), false, 5000);
	for (chain, now, lineage, expected) in [
		(&[&leaf, &issuer][..], 2000, hashes(&[&leaf, &issuer, &root]), 3000),
		(&[&leaf, &issuer][..], 4000, hashes(&[&leaf, &issuer]), 5000),
		(&[&leaf][..], 2000, hashes(&[&leaf, &issuer]), 5000),
	] {
		let Verdict::Traced(trace) = traced(chain, &[&root, &issuer], now) else {
			panic!("a valid chain traces");
		};
		assert_eq!((trace.lineage, trace.expiry), (lineage, wall(expected)));
	}
}

/// A self-signed client certificate configured as a root still ends when it does.
#[test]
fn a_leaf_that_is_a_root_still_expires() {
	let (leaf, _) = dated(None, false, 3000);
	let Verdict::Traced(trace) = traced(&[&leaf], &[&leaf], 2000) else {
		panic!("a trusted leaf traces");
	};
	assert_eq!(trace.lineage, hashes(&[&leaf]));
	assert_eq!(trace.expiry, wall(3000));
	assert!(matches!(traced(&[&leaf], &[&leaf], 3001), Verdict::Untraced(_)));
}

/// An identity keeps the verdict it was built with, so its list and end never change.
#[test]
fn an_identity_keeps_its_verdict() {
	let (root, root_issuer) = dated(None, true, 1000);
	let (leaf, _) = dated(Some(&root_issuer), false, 4_000_000_000);
	let peer = PeerIdentity::new(
		crypto::provider(),
		vec![leaf.clone()],
		std::slice::from_ref(&root),
		true,
	);
	assert_eq!(peer.lineage().unwrap(), hashes(&[&leaf, &root]));
	assert_eq!(peer.expiry(), Some(wall(4_000_000_000)));

	// Already past its end when built.
	let (ended, _) = dated(Some(&root_issuer), false, 1000);
	let peer = PeerIdentity::new(crypto::provider(), vec![ended], &[root], true);
	assert!(matches!(peer.lineage(), Err(Error::Lineage(_))));
	assert_eq!(peer.expiry(), None);
}

fn handshake_kinds(
	client: Arc<rustls::ClientConfig>,
	server: Arc<rustls::ServerConfig>,
) -> std::result::Result<(rustls::HandshakeKind, rustls::HandshakeKind), rustls::Error> {
	let (client, server) = handshake(client, server, "localhost")?;
	Ok((client.handshake_kind().unwrap(), server.handshake_kind().unwrap()))
}

/// Drive a handshake in memory with `name` as the SNI, returning both settled ends.
fn handshake(
	client: Arc<rustls::ClientConfig>,
	server: Arc<rustls::ServerConfig>,
	name: &str,
) -> std::result::Result<(rustls::ClientConnection, rustls::ServerConnection), rustls::Error> {
	let name = ServerName::try_from(name.to_owned()).unwrap();
	let mut client = rustls::ClientConnection::new(client, name).unwrap();
	let mut server = rustls::ServerConnection::new(server).unwrap();

	for _ in 0..100 {
		let mut client_data = Vec::new();
		client.write_tls(&mut client_data).unwrap();
		if !client_data.is_empty() {
			server.read_tls(&mut client_data.as_slice()).unwrap();
			server.process_new_packets()?;
		}

		let mut server_data = Vec::new();
		server.write_tls(&mut server_data).unwrap();
		if !server_data.is_empty() {
			client.read_tls(&mut server_data.as_slice()).unwrap();
			client.process_new_packets()?;
		}

		if !client.is_handshaking() && !server.is_handshaking() && !client.wants_write() && !server.wants_write() {
			return Ok((client, server));
		}
	}

	panic!("TLS handshake did not settle");
}

#[test]
fn client_certificate_reloads_for_new_handshakes() {
	let dir = tempfile::TempDir::new().unwrap();
	let (cert, key) = write_pair(dir.path(), "a");
	let trigger = ReloadTrigger::default();
	let config = Connect {
		identity: ClientIdentity::Files {
			cert: cert.clone(),
			key: key.clone(),
		},
		reload: Some(trigger.clone()),
		..insecure()
	}
	.build()
	.unwrap();
	let leaf = || config.client_auth_cert_resolver.resolve(&[], &[]).unwrap().cert[0].clone();
	assert_eq!(leaf(), read_certs(&cert).unwrap()[0]);

	write_pair(dir.path(), "b");
	let b = read_certs(&cert).unwrap().remove(0);
	trigger.reload();
	assert_eq!(leaf(), b);

	// The certificate replaced before its key: keep presenting the last valid pair.
	let other = tempfile::TempDir::new().unwrap();
	let (cert_c, _) = write_pair(other.path(), "c");
	std::fs::copy(cert_c, &cert).unwrap();
	trigger.reload();
	assert_eq!(leaf(), b);

	std::fs::write(&cert, "not a PEM certificate").unwrap();
	trigger.reload();
	assert_eq!(leaf(), b);

	// A well-formed PEM block whose key the provider refuses fails to load.
	let (cert, key) = write_pair(dir.path(), "d");
	std::fs::write(&key, pem::encode(&pem::Pem::new("PRIVATE KEY", vec![0u8; 16]))).unwrap();
	let error = load_key_pair(&crypto::provider(), &cert, &key).unwrap_err();
	assert!(matches!(error, Error::LoadKey { .. }), "{error:?}");
}

#[test]
fn manual_callbacks_follow_their_watcher_and_trigger() {
	let trigger = ReloadTrigger::default();
	let other = ReloadTrigger::default();
	let (tx, rx) = std::sync::mpsc::channel();
	let watch = |source, name| {
		let tx = tx.clone();
		Watcher::manual(source, move || tx.send(name).unwrap())
	};
	let first = watch(&trigger, "first");
	let _second = watch(&trigger, "second");
	let _other = watch(&other, "other");
	trigger.clone().reload();
	assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["first", "second"]);
	drop(first);
	trigger.reload();
	assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["second"]);
	other.reload();
	assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["other"]);
}

#[test]
fn manual_reload_stops_with_the_last_config() {
	let trigger = ReloadTrigger::default();
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, signed_certificates().ca).unwrap();
	let connect = Connect {
		trust: rooted(root.clone()),
		reload: Some(trigger.clone()),
		..Default::default()
	};
	let client = connect.build().unwrap();
	let listen = Listen {
		client_auth: optional(root.clone()),
		reload: Some(trigger.clone()),
		..pem_identity(dir.path())
	};
	let serve = listen.load().unwrap();
	let server = serve.config(Vec::new()).unwrap();
	let server_roots = serve.0.roots.clone();
	let owner = Arc::downgrade(&serve.0);
	drop(serve);
	drop(client);
	std::fs::write(&root, signed_certificates().ca).unwrap();
	trigger.reload();
	assert_eq!(connect.trusted.current().len(), 1);
	assert_eq!(server_roots.current().len(), 2);
	drop(server);
	assert!(owner.upgrade().is_none());
	std::fs::write(&root, signed_certificates().ca).unwrap();
	trigger.reload();
	assert_eq!(server_roots.current().len(), 2);
}

/// A parser wrapping the sections, which derive `Args` rather than `Parser`.
#[derive(usage_rs::Cli)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(settings)]
struct Cli {
	#[usage(flatten)]
	connect: cli::Connect,
	#[usage(flatten)]
	listen: cli::Listen,
}

fn parse(args: &[&str]) -> Cli {
	let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
	Cli::parse_from(&argv).unwrap()
}

/// A list variable splits on commas, as `services.moq-relay.tls.certs` joins two or more
/// certificates and keys into one value.
#[test]
fn list_environment_splits_on_commas() {
	if !test_env::Env::default()
		.set("MOQ_LISTEN_TLS_CERT", "a.pem,b.pem")
		.set("MOQ_LISTEN_TLS_KEY", "a.key,b.key")
		.set("MOQ_CONNECT_TLS_ROOT", "ca.pem,ca2.pem")
		.set("MOQ_CONNECT_TLS_FINGERPRINT", "aa,bb")
		.isolate()
	{
		return;
	}
	let cli = parse(&[]);
	let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
	assert_eq!(cli.listen.cert, paths(&["a.pem", "b.pem"]));
	assert_eq!(cli.listen.key, paths(&["a.key", "b.key"]));
	assert_eq!(cli.connect.root, paths(&["ca.pem", "ca2.pem"]));
	assert_eq!(cli.connect.fingerprint, ["aa", "bb"]);
}

/// A host name override that can never be a TLS server name is refused before any dial.
#[test]
fn the_client_builder_refuses_an_invalid_host_name() {
	let flags = parse(&["--connect-tls-insecure", "--connect-tls-host-name=not a host"]).connect;
	let mut tls = Connect::try_from(flags).unwrap();

	let Err(err) = tls.build() else {
		panic!("building a client config must refuse an invalid host name");
	};
	assert!(matches!(err, Error::InvalidHostName(_)), "{err}");

	for valid in ["example.com", "192.0.2.1", "::1"] {
		tls.host_name = Some(valid.to_string());
		tls.build().unwrap_or_else(|err| panic!("{valid}: {err}"));
	}
}

/// The one served certificate's expiry in Unix seconds.
fn served_expiry(certificates: &Certificates) -> u64 {
	let [cert] = &certificates.served()[..] else {
		panic!("expected one certificate")
	};
	assert_eq!(cert.name.as_deref(), Some("expiry.invalid"));
	assert_eq!(cert.fingerprint, certificates.fingerprints().pop());
	let expiry = cert.expiry.unwrap();
	expiry.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_secs()
}

/// How many expiry warnings were logged, each naming the certificate and when it expired.
fn expiry_warnings(lines: &[&str], expected: usize) -> std::result::Result<(), String> {
	let warnings: Vec<_> = lines
		.iter()
		.filter(|line| line.contains("serving an expired TLS certificate"))
		.collect();
	let detailed = warnings
		.iter()
		.all(|line| line.contains("WARN") && line.contains("expiry.invalid") && line.contains("not_after=1000000000"));
	if warnings.len() == expected && detailed {
		Ok(())
	} else {
		Err(format!("expected {expected} expiry warnings: {warnings:?}"))
	}
}

/// An expired certificate still loads and serves, with one warning per load.
#[tracing_test::traced_test]
#[test]
fn an_expired_certificate_warns_and_serves() {
	let dir = tempfile::tempdir().unwrap();
	let (mut listen, key) = expiring(dir.path(), 1_000_000_000);
	let trigger = listen.reload.clone().unwrap();
	let serve = listen.load().unwrap();
	assert_eq!(served_expiry(&serve.certificates()), 1_000_000_000);
	assert!(serve.0.certs.select(None).is_some());
	logs_assert(|lines| expiry_warnings(lines, 1));

	trigger.reload();
	logs_assert(|lines| expiry_warnings(lines, 2));

	// The default source reads the files again once its watch is up, and still warns once.
	listen.reload = None;
	let _watched = listen.load().unwrap();
	logs_assert(|lines| expiry_warnings(lines, 3));

	write_cert(&listen.cert[0], &key, 3_200_000_000);
	trigger.reload();
	assert_eq!(served_expiry(&serve.certificates()), 3_200_000_000);
	assert_eq!(serve.certificates().reload_failures(), 0);
}

/// A bad rotation is counted and keeps the previous certificate, and a good one replaces it.
#[test]
fn a_failed_reload_is_counted_and_keeps_the_certificate() {
	let dir = tempfile::tempdir().unwrap();
	let (listen, key) = expiring(dir.path(), 2_000_000_000);
	let trigger = listen.reload.clone().unwrap();
	let serve = listen.load().unwrap();
	let certificates = serve.certificates();
	assert_eq!(certificates.reload_failures(), 0);

	std::fs::write(&listen.cert[0], "broken").unwrap();
	trigger.reload();
	trigger.reload();
	assert_eq!(certificates.reload_failures(), 2);
	assert_eq!(served_expiry(&certificates), 2_000_000_000);

	write_cert(&listen.cert[0], &key, 2_100_000_000);
	trigger.reload();
	assert_eq!(certificates.reload_failures(), 2);
	assert_eq!(served_expiry(&certificates), 2_100_000_000);
}

#[test]
fn a_fixed_handle_reports_each_certificate() {
	let dir = tempfile::tempdir().unwrap();
	let (listen, _) = expiring(dir.path(), 2_000_000_000);
	let certificates = Certificates::from_pem(&std::fs::read(&listen.cert[0]).unwrap()).unwrap();
	assert_eq!(served_expiry(&certificates), 2_000_000_000);
	assert_eq!(certificates.reload_failures(), 0);
	assert!(Certificates::default().served().is_empty());
}

/// Without a required root only the leaf's end counts, whether an issuer the peer also sent
/// has already ended or ends before the leaf. The lineage still lists it.
#[test]
fn an_unrooted_chain_ends_with_its_leaf() {
	let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(5000));
	for issuer_end in [1000, 6000] {
		let (root, root_issuer) = dated(None, true, 9500);
		let (issuer, issuer_issuer) = dated(Some(&root_issuer), true, issuer_end);
		let (leaf, _) = dated(Some(&issuer_issuer), false, 9000);
		let chain = [leaf.clone(), issuer.clone()];
		// A dialer has roots without requiring one.
		for roots in [&[][..], std::slice::from_ref(&root)] {
			let Verdict::Traced(trace) = trace(&crypto::provider(), &chain, roots, false, now) else {
				panic!("an unrooted chain traces");
			};
			assert!(trace.lineage.starts_with(&hashes(&[&leaf, &issuer])));
			assert_eq!(trace.expiry, wall(9000));
		}
	}
}

/// An issuer's other certificates never hide the one that reaches the root: neither one that
/// already ended, nor however many carry its name and key under a signer no root vouches for.
#[test]
fn a_chain_traces_through_the_issuer_that_verifies() {
	let (root, root_issuer) = dated(None, true, 9000);
	let (_, stranger) = dated(None, true, 9000);
	let key = keypair();
	let mut params = dated_params(true, 1000);
	let old = params.signed_by(&key, &root_issuer).unwrap().into();
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(8000).unwrap();
	let issuer: CertificateDer<'static> = params.signed_by(&key, &root_issuer).unwrap().into();
	let copies: Vec<CertificateDer<'static>> = (0..128u64)
		.map(|serial| {
			params.serial_number = Some((serial + 2).into());
			params.signed_by(&key, &stranger).unwrap().into()
		})
		.collect();
	let (leaf, _) = dated(Some(&Issuer::new(params, key)), false, 7000);

	for others in [std::slice::from_ref(&old), &copies] {
		let mut chain = vec![&leaf];
		chain.extend(others);
		chain.push(&issuer);
		let Verdict::Traced(trace) = traced(&chain, &[&root], 2000) else {
			panic!("the other certificates stopped the trace");
		};
		assert_eq!(trace.lineage, hashes(&[&leaf, &issuer, &root]));
		assert_eq!(trace.expiry, wall(7000));
	}
}

/// A chain too complex to trace is refused, never given a lineage missing the ancestor the
/// padding hid: more real issuers than the limit, even ones path building would skip by name,
/// or enough lookalikes that path building gives up.
#[test]
fn lineage_refuses_a_chain_too_complex_to_trace() {
	let (root, root_issuer) = dated(None, true, 9000);
	let (leaf, _) = dated(Some(&root_issuer), false, 7000);
	let issuers: Vec<CertificateDer<'static>> = (0..=MAX_ISSUERS)
		.map(|index| {
			let mut params = dated_params(true, 9000);
			let name = format!("issuer {index}");
			params.distinguished_name.push(rcgen::DnType::CommonName, name);
			params.signed_by(&keypair(), &root_issuer).unwrap().into()
		})
		.collect();
	let mut chain = vec![&leaf];
	chain.extend(&issuers);
	assert!(matches!(traced(&chain, &[&root], 2000), Verdict::Untraced(_)));
	chain.pop();
	assert!(matches!(traced(&chain, &[&root], 2000), Verdict::Traced(_)));

	let (intermediate, issuer) = authority(None);
	let mut chain = vec![dated(Some(&issuer), false, YEAR_2099).0];
	chain.extend((0..128).map(|_| authority(None).0));
	chain.push(intermediate);
	let lineage = |chain| PeerIdentity::from_chain(chain).lineage();
	assert!(matches!(lineage(chain), Err(Error::Lineage(_))));
	assert!(matches!(lineage(Vec::new()), Err(Error::Empty)));
}

/// Neither side resumes a session once what it verifies or presents can rotate: a cached one
/// would outlive a retired CA or client certificate. A plain rustls config resumes, so the
/// check is not vacuous.
#[test]
fn reloadable_identities_disable_resumption() {
	use rustls::HandshakeKind::{Full, Resumed};
	let certs = signed_certificates();
	// A dedicated directory, not `/tmp`: the watcher matches by file name within the parent,
	// so another test's `root.pem` there can fire a reload mid-test.
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, &certs.ca).unwrap();
	let roots = vec![root];
	let provider = crypto::provider();
	let kinds = |client: &Arc<rustls::ClientConfig>, server: &Arc<rustls::ServerConfig>| {
		let kind = || handshake_kinds(client.clone(), server.clone()).unwrap();
		let (first, second) = (kind(), kind());
		assert_eq!(first, (Full, Full));
		second
	};

	// A server that would resume, taking a client certificate if one is offered.
	let verifier = Listen::build_client_verifier(&roots, false, &provider, &TrustedRoots::default()).unwrap();
	let (cert, key) = certs.server;
	let resuming = rustls::ServerConfig::builder_with_provider(provider.clone())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_client_cert_verifier(verifier)
		.with_single_cert(vec![cert.clone()], key.clone_key())
		.unwrap();
	let resuming = Arc::new(resuming);
	let client = presenting(certs.client);
	assert_eq!(kinds(&client, &resuming), (Resumed, Resumed));

	let serve = Listen {
		client_auth: optional(roots[0].clone()),
		generate: vec!["localhost".into()],
		..Default::default()
	};
	let server = serve.load().unwrap().config(Vec::new()).unwrap();
	assert_eq!(server.send_tls13_tickets, 0);
	assert!(!server.session_storage.can_cache());
	assert_eq!(kinds(&client, &server), (Full, Full));

	let reload = Some(ReloadTrigger::default());
	let rooted = Connect {
		trust: rooted(roots[0].clone()),
		reload: reload.clone(),
		..Default::default()
	};
	assert_eq!(kinds(&Arc::new(rooted.build().unwrap()), &resuming), (Full, Full));
	// A client certificate from disk can change too, so it disables resumption on its own.
	let anonymous = rustls::ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(vec![cert], key)
		.unwrap();
	let anonymous = Arc::new(anonymous);
	assert_eq!(
		kinds(&Arc::new(insecure().build().unwrap()), &anonymous),
		(Resumed, Resumed)
	);
	let (cert, key) = write_pair(dir.path(), "a");
	let identity = Connect {
		identity: ClientIdentity::Files { cert, key },
		reload,
		..insecure()
	};
	assert_eq!(kinds(&Arc::new(identity.build().unwrap()), &anonymous), (Full, Full));
}

#[test]
fn manual_rotation_reaches_both_sides_of_the_next_handshake() {
	let dir = tempfile::tempdir().unwrap();
	let path = |name: &str| dir.path().join(name);
	let rotate = || {
		let certs = signed_certificates();
		std::fs::write(path("root.pem"), certs.ca).unwrap();
		for (name, (cert, key)) in [("server", &certs.server), ("client", &certs.client)] {
			std::fs::write(path(&format!("{name}.pem")), pem_cert(cert)).unwrap();
			let key = pem::encode(&pem::Pem::new("PRIVATE KEY", key.secret_der()));
			std::fs::write(path(&format!("{name}.key")), key).unwrap();
		}
		(certs.server.0, certs.client.0)
	};
	let build = |trigger: &ReloadTrigger| {
		let serve = Listen {
			cert: vec![path("server.pem")],
			key: vec![path("server.key")],
			client_auth: ClientAuth::Roots {
				roots: vec![path("root.pem")],
				require: true,
			},
			reload: Some(trigger.clone()),
			..Default::default()
		}
		.load()
		.unwrap();
		let client = Connect {
			identity: ClientIdentity::Files {
				cert: path("client.pem"),
				key: path("client.key"),
			},
			trust: rooted(path("root.pem")),
			reload: Some(trigger.clone()),
			..Default::default()
		}
		.build()
		.unwrap();
		(Arc::new(client), serve.config(Vec::new()).unwrap())
	};

	let first = rotate();
	let trigger = ReloadTrigger::default();
	let (client, server) = build(&trigger);
	let (old_client, old_server) = build(&ReloadTrigger::default());
	let peers = || {
		let (client, server) = handshake(client.clone(), server.clone(), "localhost").unwrap();
		(
			client.peer_certificates().unwrap()[0].clone(),
			server.peer_certificates().unwrap()[0].clone(),
		)
	};
	assert_eq!(peers(), first);
	let second = rotate();
	assert_eq!(peers(), first);
	trigger.reload();
	assert_eq!(peers(), second);
	assert!(handshake(client.clone(), old_server.clone(), "localhost").is_err());
	// Trust the new server while presenting the old client identity, so only
	// the server's rejection of the retired root can fail this handshake.
	let mut retired = (*client).clone();
	retired.client_auth_cert_resolver = old_client.client_auth_cert_resolver.clone();
	assert!(handshake(Arc::new(retired), server.clone(), "localhost").is_err());
	handshake(old_client, old_server, "localhost").unwrap();

	for name in ["root.pem", "server.key", "client.pem"] {
		std::fs::write(path(name), "invalid").unwrap();
	}
	trigger.reload();
	assert_eq!(peers(), second);
	let third = rotate();
	trigger.reload();
	assert_eq!(peers(), third);
}

/// A root file holding several CAs trusts every one of them, not only the first.
#[test]
fn a_root_bundle_is_loaded_whole() {
	let (unrelated, signer) = (signed_certificates().ca, signed_certificates());
	let dir = tempfile::TempDir::new().unwrap();
	let bundle = dir.path().join("bundle.pem");
	std::fs::write(&bundle, format!("{unrelated}{}", signer.ca)).unwrap();

	let roots = read_roots(&[bundle]).unwrap();
	assert_eq!(roots.len(), 2);
	let verifier = Connect::build_root_server_verifier(&roots, false, &crypto::provider()).unwrap();
	let name = ServerName::try_from("localhost").unwrap();
	let verified = verifier.verify_server_cert(&signer.server.0, &[], &name, &[], UnixTime::now());
	assert!(verified.is_ok());
}

/// Each released spelling still parses so the process can name its replacement, and configures
/// nothing.
#[test]
fn released_spellings_are_reported_not_applied() {
	let cli = parse(&[
		"--client-tls-root=/tmp/ca.pem",
		"--client-tls-cert=/tmp/client.pem",
		"--client-tls-key=/tmp/client.key",
		"--client-tls-host-name=relay.example.com",
		"--client-tls-disable-verify=true",
		"--tls-cert=/tmp/server.pem",
		"--tls-key=/tmp/server.key",
		"--server-tls-generate=localhost",
	]);
	let connect = &cli.connect;
	assert!(connect.root.is_empty());
	assert_eq!((&connect.cert, &connect.key), (&None, &None));
	assert_eq!((&connect.host_name, connect.insecure), (&None, None));
	let listen = &cli.listen;
	assert!(listen.cert.is_empty() && listen.key.is_empty() && listen.generate.is_empty());

	let toml: cli::Connect = toml::from_str("disable_verify = true").expect("parse");
	assert_eq!(toml.insecure, None);

	for (reported, lines) in [
		(
			connect.deprecated().to_string(),
			&[
				"--client-tls-root / MOQ_CLIENT_TLS_ROOT -> --connect-tls-root / MOQ_CONNECT_TLS_ROOT",
				"--client-tls-cert / MOQ_CLIENT_TLS_CERT -> --connect-tls-cert / MOQ_CONNECT_TLS_CERT",
				"--client-tls-key / MOQ_CLIENT_TLS_KEY -> --connect-tls-key / MOQ_CONNECT_TLS_KEY",
				"--client-tls-host-name / MOQ_CLIENT_TLS_HOST_NAME -> --connect-tls-host-name / MOQ_CONNECT_TLS_HOST_NAME",
				"--client-tls-disable-verify / MOQ_CLIENT_TLS_DISABLE_VERIFY -> --connect-tls-insecure / MOQ_CONNECT_TLS_INSECURE",
			][..],
		),
		(
			listen.deprecated().to_string(),
			&[
				"--tls-cert / MOQ_SERVER_TLS_CERT -> --listen-tls-cert / MOQ_LISTEN_TLS_CERT",
				"--tls-key / MOQ_SERVER_TLS_KEY -> --listen-tls-key / MOQ_LISTEN_TLS_KEY",
				"--tls-generate / MOQ_SERVER_TLS_GENERATE -> --listen-tls-generate / MOQ_LISTEN_TLS_GENERATE",
			],
		),
		(toml.deprecated().to_string(), &["disable_verify -> insecure"]),
	] {
		for line in lines {
			assert!(reported.contains(line), "missing {line:?} from {reported}");
		}
	}
}

/// Converting refuses a released spelling too, not just the configs that own this section:
/// moq-cli's `export hls`, like any consumer, flattens these types into its own parser.
/// An unrefused `--client-tls-root` would fall back to the system store, widening the trust it
/// was written to narrow, and a dropped `--server-tls-root` leaves the listener accepting
/// unauthenticated peers. A canonical root beside a released one excuses nothing.
#[test]
fn conversion_refuses_a_released_spelling() {
	let replaced = |result: Option<Error>, by: &str| {
		let err = result.expect("a released spelling is refused");
		assert!(matches!(err, Error::Deprecated(_)), "{err}");
		assert!(err.to_string().contains(by), "{err}");
	};
	let released = "--client-tls-root=/tmp/old.pem";
	let canonical = "--connect-tls-root=/tmp/new.pem";
	for args in [&[released][..], &[canonical, released]] {
		let tls = parse(args).connect;
		assert_eq!(tls.root.len(), args.len() - 1);
		replaced(Connect::try_from(tls).err(), "--connect-tls-root");
	}
	Connect::try_from(parse(&[canonical]).connect).unwrap();

	let tls = parse(&["--server-tls-root=/tmp/ca.pem"]).listen;
	replaced(Listen::try_from(tls).err(), "--listen-tls-root");
}

/// The flat settings are data: a TOML round trip compares equal, and a changed value does not.
#[test]
fn flags_round_trip_through_toml() {
	let cli = parse(&[
		"--connect-tls-root=ca.pem",
		"--connect-tls-system-roots=false",
		"--connect-tls-cert=client.pem",
		"--connect-tls-key=client.key",
		"--connect-tls-host-name=relay.example.com",
		"--listen-tls-cert=a.pem,b.pem",
		"--listen-tls-key=a.key,b.key",
		"--listen-tls-generate=localhost",
		"--listen-tls-root=clients.pem",
	]);
	let connect: cli::Connect = toml::from_str(&toml::to_string(&cli.connect).unwrap()).unwrap();
	assert_eq!(connect, cli.connect);
	let listen: cli::Listen = toml::from_str(&toml::to_string(&cli.listen).unwrap()).unwrap();
	assert_eq!(listen, cli.listen);
	assert_ne!(listen, cli::Listen::default());
}

/// Write a certificate for `key` that expires at `not_after`.
fn write_cert(path: &Path, key: &rind_rcgen::KeyPair, not_after: i64) {
	let mut params = params(&["expiry.invalid"]);
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
	std::fs::write(path, params.self_signed(key).unwrap().pem()).unwrap();
}

/// A manually reloaded listener whose one certificate expires at `not_after`, and its key.
fn expiring(dir: &Path, not_after: i64) -> (Listen, rind_rcgen::KeyPair) {
	let key = keypair();
	let listen = Listen {
		cert: vec![dir.join("cert.pem")],
		key: vec![dir.join("key.pem")],
		reload: Some(ReloadTrigger::default()),
		..Default::default()
	};
	write_cert(&listen.cert[0], &key, not_after);
	std::fs::write(&listen.key[0], pem_key(&key)).unwrap();
	(listen, key)
}
