use super::*;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::ServerName;

#[test]
fn reload_alone_configures_listen() {
	let mut listen = Listen::default();
	assert!(!listen.configured());
	listen.reload = Some(ReloadTrigger::default());
	assert!(listen.configured());
}

/// The SHA-256 digest of `data` on the process's provider.
fn sha256(data: &[u8]) -> [u8; 32] {
	sha(&crypto::provider()).unwrap().hash(data)
}

/// A provider with no SHA-256 suite can't fingerprint, so generating an identity and
/// fingerprinting or pinning a peer refuse instead of panicking.
#[test]
fn no_sha256_refuses_fingerprints() {
	let mut provider = (*crate::provider::rind()).clone();
	provider.cipher_suites.retain(|suite| {
		suite
			.tls13()
			.is_some_and(|suite| suite.common.hash_provider.algorithm() != rustls::crypto::hash::HashAlgorithm::SHA256)
	});
	assert!(!provider.cipher_suites.is_empty());
	assert!(matches!(
		FingerprintVerifier::new(Arc::new(provider.clone()), vec![[0; 32]]),
		Err(Error::NoSha256)
	));
	provider.install_default().unwrap();

	assert!(matches!(Identity::generate(["localhost"]), Err(Error::NoSha256)));
	assert!(matches!(
		Connect {
			fingerprint: vec![hex::encode([0u8; 32])],
			..Default::default()
		}
		.build(),
		Err(Error::NoSha256)
	));
	let peer = PeerIdentity::from_chain(vec![CertificateDer::from(vec![1, 2, 3])]);
	assert_eq!(peer.fingerprint(), None);
}

/// A listener on a provider with no SHA-256 suite still serves its certificate files, and just
/// reports no fingerprint.
#[test]
fn no_sha256_still_serves_files() {
	let mut provider = (*crate::provider::rind()).clone();
	provider.cipher_suites.retain(|suite| {
		suite
			.tls13()
			.is_some_and(|suite| suite.common.hash_provider.algorithm() != rustls::crypto::hash::HashAlgorithm::SHA256)
	});
	let provider = Arc::new(provider);

	let dir = tempfile::tempdir().unwrap();
	let cert_path = dir.path().join("cert.pem");
	let key_path = dir.path().join("key.pem");
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).unwrap();
	std::fs::write(&cert_path, cert.pem()).unwrap();
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.unwrap();
	let mut config = Listen {
		provider: Some(provider.clone()),
		cert: vec![cert_path],
		key: vec![key_path],
		..Default::default()
	};
	let serve = config.load().unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	serve.config(Vec::new()).unwrap();

	let chain = vec![cert.der().clone()];
	let connect = Connect {
		provider: Some(provider),
		..Default::default()
	};
	for peer in [serve.peer(chain.clone()), connect.peer(chain).unwrap()] {
		assert_eq!(peer.fingerprint(), None);
		assert!(matches!(peer.lineage(), Err(Error::NoSha256)));
	}
	config.any_client_cert = true;
	assert!(matches!(config.load(), Err(Error::NoSha256)));
	config.any_client_cert = false;
	config.root = config.cert.clone();
	assert!(matches!(config.load(), Err(Error::NoSha256)));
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

#[test]
fn shared_identity_keeps_a_valid_snapshot_through_rotation() {
	let dir = tempfile::tempdir().unwrap();
	let cert_path = dir.path().join("cert.pem");
	let key_path = dir.path().join("key.pem");
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap()
		.self_signed(&key)
		.unwrap();
	std::fs::write(&cert_path, cert.pem()).unwrap();
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.unwrap();
	let mut config = Listen {
		cert: vec![cert_path.clone()],
		key: vec![key_path.clone()],
		..Default::default()
	};
	let trigger = ReloadTrigger::default();
	config.reload = Some(trigger.clone());
	let serving = config.load().unwrap();
	let sibling = serving.clone();
	let certificates = sibling.certificates();
	let previous = certificates.fingerprints();
	let previous_key = serving.0.certs.select(Some("localhost")).unwrap();
	let first = serving.config(Vec::new()).unwrap();
	let second = sibling.config(Vec::new()).unwrap();
	assert!(Arc::ptr_eq(&first.cert_resolver, &second.cert_resolver));
	let next_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let next_cert = rcgen::CertificateParams::new(vec!["localhost".into()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap()
		.self_signed(&next_key)
		.unwrap();
	std::fs::write(&cert_path, next_cert.pem()).unwrap();
	trigger.reload();
	assert_eq!(certificates.fingerprints(), previous);
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", next_key.serialized_der())),
	)
	.unwrap();
	trigger.reload();
	assert_ne!(certificates.fingerprints(), previous);
	assert_eq!(certificates.fingerprints(), serving.certificates().fingerprints());
	assert_eq!(
		previous_key.rustls.cert[0],
		*cert.der(),
		"an already-resolved handshake retains its snapshot"
	);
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

/// A self-signed identity written as PEM files under `dir`.
fn pem_identity(dir: &std::path::Path) -> Listen {
	let cert_path = dir.join("cert.pem");
	let key_path = dir.join("key.pem");
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap()
		.self_signed(&key)
		.unwrap();
	std::fs::write(&cert_path, cert.pem()).unwrap();
	std::fs::write(
		&key_path,
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.unwrap();
	Listen {
		cert: vec![cert_path],
		key: vec![key_path],
		..Default::default()
	}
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

/// Disabling verification cannot be combined with trust material that it would
/// otherwise ignore.
#[test]
fn disable_verify_rejects_trust_material() {
	let insecure = Connect {
		insecure: Some(true),
		..Default::default()
	};
	assert!(matches!(insecure.verification(), Ok(Verification::Disabled)));

	let with_fingerprint = Connect {
		insecure: Some(true),
		fingerprint: vec!["ab".repeat(32)],
		..Default::default()
	};
	assert!(matches!(
		with_fingerprint.verification(),
		Err(Error::DisableVerifyWithTrust)
	));

	let with_root = Connect {
		insecure: Some(true),
		root: vec!["/tmp/root.pem".into()],
		..Default::default()
	};
	assert!(matches!(with_root.verification(), Err(Error::DisableVerifyWithTrust)));

	let with_system_roots = Connect {
		insecure: Some(true),
		system_roots: Some(true),
		..Default::default()
	};
	assert!(matches!(
		with_system_roots.verification(),
		Err(Error::DisableVerifyWithTrust)
	));

	let without_system_roots = Connect {
		insecure: Some(true),
		system_roots: Some(false),
		..Default::default()
	};
	assert!(matches!(
		without_system_roots.verification(),
		Ok(Verification::Disabled)
	));
}

fn self_signed() -> CertificateDer<'static> {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	params.self_signed(&key).unwrap().into()
}

#[test]
fn peer_identity_serial_is_unpadded_lowercase_hex() {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	for (serial, expected) in [
		(vec![0], "0"),
		(vec![0x0a, 0xbc], "abc"),
		// DER adds a zero sign byte before a high bit. Keep all 20 octets of magnitude.
		(vec![0xfe; 20], "fefefefefefefefefefefefefefefefefefefefe"),
	] {
		let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
		params.serial_number = Some(serial.into());
		let cert = params.self_signed(&key).unwrap();
		assert_eq!(
			PeerIdentity::from_chain(vec![cert.into()]).serial().as_deref(),
			Some(expected)
		);
	}
	assert_eq!(PeerIdentity::from_chain(Vec::new()).serial(), None);
	assert_eq!(
		PeerIdentity::from_chain(vec![CertificateDer::from(vec![1, 2, 3])]).serial(),
		None
	);
}

#[test]
fn peer_identity_expiry_reads_not_after() {
	// notAfter at a whole second so the round-trip is exact.
	let not_after = ::time::OffsetDateTime::from_unix_timestamp(2_000_000_000).unwrap();

	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	params.not_after = not_after;
	let cert: CertificateDer<'static> = params.self_signed(&key).unwrap().into();

	let expiry = PeerIdentity::from_chain(vec![cert]).expiry().expect("expiry parsed");
	assert_eq!(
		expiry.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_secs(),
		2_000_000_000
	);
}

#[test]
fn peer_expiry_saturates_to_the_wall_range() {
	let last = kio::clock::Wall::UNIX_EPOCH.saturating_add(std::time::Duration::MAX);
	// rcgen's default notAfter is in 4096.
	for (seconds, expected) in [
		(-1, kio::clock::Wall::UNIX_EPOCH),
		(18_446_744_074, last),
		(67_090_118_400, last),
	] {
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.unwrap();
		params.not_after = ::time::OffsetDateTime::from_unix_timestamp(seconds).unwrap();
		let cert = params.self_signed(&key).unwrap().into();
		let peer = PeerIdentity::from_chain(vec![cert]);
		assert_eq!(peer.expiry(), Some(expected));
	}
}

#[test]
fn fingerprint_verifier_matches_and_rejects() {
	let provider = crypto::provider();
	let cert = self_signed();
	let fingerprint = sha256(cert.as_ref());

	let name = ServerName::try_from("localhost").unwrap();
	let now = UnixTime::now();

	let verifier = FingerprintVerifier::new(provider.clone(), vec![fingerprint]).unwrap();
	assert!(verifier.verify_server_cert(&cert, &[], &name, &[], now).is_ok());

	// A different leaf certificate must not satisfy the pin.
	let other = self_signed();
	assert!(verifier.verify_server_cert(&other, &[], &name, &[], now).is_err());
}

#[test]
fn build_installs_fingerprint_verifier() {
	let cert = self_signed();
	let fingerprint = hex::encode(sha256(cert.as_ref()));

	// A bogus hash still builds; verification happens at handshake time.
	let config = Connect {
		fingerprint: vec![fingerprint],
		..Default::default()
	};
	assert!(config.build().is_ok());
}

/// One identity covers both roles, so a peer is the same principal whether it
/// dialed or accepted. That is the property the mesh identifies peers by.
#[test]
fn identity_serves_the_fingerprint_it_presents() {
	let identity = Identity::generate(["mesh.invalid"]).unwrap();

	let certs = ServeCerts::new(crypto::provider());
	certs
		.load_certs(&Listen {
			identity: Some(identity.clone()),
			..Default::default()
		})
		.unwrap();

	let served = Certificates::new(certs.info.clone()).fingerprints();
	assert_eq!(served, vec![identity.fingerprint().to_string()]);

	// And the same certificate is what a dial would present.
	let config = Connect {
		identity: Some(identity),
		..Default::default()
	};
	assert!(config.build().is_ok());
}

/// Rotating a file-backed pair reloads every source, but the self-signed
/// certificate is not one of them: minting a fresh leaf would break anyone
/// pinning the old fingerprint even though nothing asked for a new identity.
#[test]
fn generated_certificate_survives_a_reload() {
	use std::io::Write;

	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let params = rcgen::CertificateParams::new(vec!["file.invalid".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	let cert = params.self_signed(&key).unwrap();

	let mut cert_file = tempfile::NamedTempFile::new().unwrap();
	cert_file.write_all(cert.pem().as_bytes()).unwrap();
	let mut key_file = tempfile::NamedTempFile::new().unwrap();
	key_file
		.write_all(pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())).as_bytes())
		.unwrap();

	let config = Listen {
		cert: vec![cert_file.path().to_path_buf()],
		key: vec![key_file.path().to_path_buf()],
		generate: vec!["generated.invalid".to_string()],
		..Default::default()
	};

	let certs = ServeCerts::new(crypto::provider());
	certs.load_certs(&config).unwrap();
	let before = Certificates::new(certs.info.clone()).fingerprints();

	// What a rotation of the file-backed pair does: reload every source.
	certs.load_certs(&config).unwrap();
	let after = Certificates::new(certs.info.clone()).fingerprints();

	assert_eq!(before, after);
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

/// Only one client certificate can go on the wire, so asking for two is a
/// configuration error rather than a silent preference for either.
#[test]
fn identity_rejects_a_second_client_certificate() {
	let config = Connect {
		identity: Some(Identity::generate(["mesh.invalid"]).unwrap()),
		cert: Some("/nonexistent/cert.pem".into()),
		key: Some("/nonexistent/key.pem".into()),
		..Default::default()
	};
	assert!(matches!(config.build(), Err(Error::ConflictingClientAuth)));
}

/// No client auth at all unless something asked for it.
#[test]
fn client_auth_is_off_until_configured() {
	let provider = crypto::provider();
	assert!(
		Listen::default()
			.client_auth(provider.clone(), Source::Default)
			.unwrap()
			.verifier
			.is_none()
	);
	let require = Listen {
		require: true,
		..Default::default()
	};
	assert!(matches!(
		require.client_auth(provider, Source::Default),
		Err(Error::RequireRoots)
	));
}

#[test]
fn any_client_cert_requires_proof_of_the_leaf_key() {
	let listen = Listen {
		generate: vec!["localhost".into()],
		any_client_cert: true,
		..Default::default()
	};
	let server = listen.load().unwrap().config(Vec::new()).unwrap();
	let identity = Identity::generate(["client"]).unwrap();
	let mut client = Connect {
		insecure: Some(true),
		identity: Some(identity.clone()),
		..Default::default()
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

#[test]
fn any_client_cert_rejects_rooted_policy() {
	let mut listen = Listen {
		any_client_cert: true,
		..Default::default()
	};
	assert!(listen.configured());
	listen.require = true;
	assert!(matches!(
		listen.client_auth(crypto::provider(), Source::Default),
		Err(Error::ConflictingClientRoots)
	));
	listen.require = false;
	listen.root.push("ca.pem".into());
	assert!(matches!(
		listen.client_auth(crypto::provider(), Source::Default),
		Err(Error::ConflictingClientRoots)
	));
}

/// A plain-TLS embedder receives a working config from the shared identity.
#[test]
fn served_config_handshakes() {
	let server = Listen {
		generate: vec!["localhost".into()],
		..Default::default()
	}
	.load()
	.expect("load served identity")
	.config(Vec::new())
	.expect("build TLS config");
	let client = Connect {
		insecure: Some(true),
		..Default::default()
	};
	assert!(handshake_kinds(Arc::new(client.build().unwrap()), server).is_ok());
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

/// A handshake without SNI, such as an IP-address health probe, gets the first
/// certificate without a warning, however many the listener holds.
#[tracing_test::traced_test]
#[test]
fn fallback_without_sni_is_quiet() {
	assert!(served(&serve_certs(&["a.invalid"]), None, 0));
	assert!(served(&serve_certs(&["a.invalid", "b.invalid"]), None, 0));
	logs_assert(|lines| fallback_levels(lines, &["DEBUG", "DEBUG"]));
}

/// A lone identity is the only choice, so serving it for an uncovered name is not
/// worth a warning: the client decides whether to trust it.
#[tracing_test::traced_test]
#[test]
fn fallback_to_a_lone_certificate_is_quiet() {
	assert!(served(&serve_certs(&["a.invalid"]), Some("other.invalid"), 0));
	logs_assert(|lines| fallback_levels(lines, &["DEBUG"]));
}

/// A name no identity covers on a listener holding several can mean one is
/// missing, so it still warns; a covered name selects its identity silently.
#[tracing_test::traced_test]
#[test]
fn named_miss_among_several_certificates_warns() {
	let certs = serve_certs(&["a.invalid", "b.invalid"]);
	assert!(served(&certs, Some("b.invalid"), 1));
	assert!(served(&certs, Some("other.invalid"), 0));
	logs_assert(|lines| fallback_levels(lines, &["WARN"]));
}

/// Every config built from one identity asks an external resolver per handshake,
/// so a certificate it swaps in reaches each listener without a rebuild.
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
	let serve = Listen {
		resolver: Some(resolver.clone()),
		..Default::default()
	}
	.load()
	.unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	let client = Arc::new(
		Connect {
			insecure: Some(true),
			..Default::default()
		}
		.build()
		.unwrap(),
	);
	handshake_kinds(client.clone(), serve.config(Vec::new()).unwrap()).unwrap();
	handshake_kinds(client, serve.config(Vec::new()).unwrap()).unwrap();
	assert_eq!(resolver.1.load(std::sync::atomic::Ordering::Relaxed), 2);
}

/// An external resolver retains CA verification of presented client certificates.
#[test]
fn external_resolver_retains_client_roots() {
	let (ca, server_cert, server_key, client_cert, client_key) = signed_certificates();
	let (_, _, _, other_cert, other_key) = signed_certificates();
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, ca).unwrap();
	let provider = crypto::provider();
	let key = rustls::sign::CertifiedKey::from_der(vec![server_cert], server_key, &provider).unwrap();
	#[derive(Debug)]
	struct Fixed(Arc<rustls::sign::CertifiedKey>);
	impl rustls::server::ResolvesServerCert for Fixed {
		fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
			Some(self.0.clone())
		}
	}
	let serve = Listen {
		resolver: Some(Arc::new(Fixed(Arc::new(key)))),
		root: vec![root],
		..Default::default()
	}
	.load()
	.unwrap();
	let client = |cert, key| {
		Arc::new(
			rustls::ClientConfig::builder_with_provider(provider.clone())
				.with_safe_default_protocol_versions()
				.unwrap()
				.dangerous()
				.with_custom_certificate_verifier(Arc::new(NoCertificateVerification(provider.clone())))
				.with_client_auth_cert(vec![cert], key)
				.unwrap(),
		)
	};
	let tls = serve.config(Vec::new()).unwrap();
	assert!(handshake_kinds(client(client_cert, client_key), tls.clone()).is_ok());
	assert!(handshake_kinds(client(other_cert, other_key), tls).is_err());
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
	let client = Arc::new(
		Connect {
			insecure: Some(true),
			..Default::default()
		}
		.build()
		.unwrap(),
	);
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
	let client = Arc::new(
		Connect {
			insecure: Some(true),
			..Default::default()
		}
		.build()
		.unwrap(),
	);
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

/// A resolver alone serves every listener built from the listen config, the QUIC
/// identity and the plain-TLS config alike.
#[tokio::test]
async fn listen_resolver_serves_load_and_server_config() {
	let identity = Identity::generate(["localhost"]).unwrap();
	let resolver: Arc<dyn rustls::server::ResolvesServerCert> = Arc::new(rustls::sign::SingleCertAndKey::from(
		identity.pair.sign(&crypto::provider()).unwrap(),
	));
	let listen = Listen {
		resolver: Some(resolver),
		..Default::default()
	};
	assert!(listen.configured());
	let client = Arc::new(
		Connect {
			insecure: Some(true),
			..Default::default()
		}
		.build()
		.unwrap(),
	);
	let serve = listen.load().unwrap();
	assert!(serve.certificates().fingerprints().is_empty());
	handshake_kinds(client.clone(), serve.config(Vec::new()).unwrap()).unwrap();
	handshake_kinds(client, listen.server_config(Vec::new()).unwrap()).unwrap();
}

/// The fingerprint a listener reads off an accepted session is the one the
/// peer published, which is what makes it usable as an identity.
#[test]
fn peer_identity_reports_the_published_fingerprint() {
	let identity = Identity::generate(["mesh.invalid"]).unwrap();
	let chain = vec![identity.pair.cert.clone()];
	let peer = PeerIdentity::from_chain(chain);
	assert_eq!(peer.fingerprint().as_deref(), Some(identity.fingerprint()));
}

/// A CA certificate and the issuer it signs with. rcgen gives every certificate the
/// same subject, so each CA here names itself as any leaf's issuer.
fn lineage_ca(
	parent: Option<&rcgen::Issuer<'_, rind_rcgen::KeyPair>>,
) -> (CertificateDer<'static>, rcgen::Issuer<'static, rind_rcgen::KeyPair>) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	params.serial_number = Some(1u64.into());
	params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	let cert = match parent {
		Some(parent) => params.signed_by(&key, parent).unwrap(),
		None => params.self_signed(&key).unwrap(),
	};
	(cert.into(), rcgen::Issuer::new(params, key))
}

fn lineage_leaf(issuer: &rcgen::Issuer<'_, rind_rcgen::KeyPair>) -> CertificateDer<'static> {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["client.invalid".to_string()]).unwrap();
	params.serial_number = Some(1u64.into());
	params.signed_by(&key, issuer).unwrap().into()
}

fn hashes(certs: &[&CertificateDer<'static>]) -> Vec<String> {
	certs.iter().map(|cert| hex::encode(sha256(cert.as_ref()))).collect()
}

/// Lineage lists the leaf and each presented certificate it descends from, nearest
/// first, whatever order the client sent them in.
#[test]
fn lineage_follows_signatures_not_presentation() {
	let (root, root_issuer) = lineage_ca(None);
	let (intermediate, intermediate_issuer) = lineage_ca(Some(&root_issuer));
	let (stranger, _) = lineage_ca(None);
	let leaf = lineage_leaf(&intermediate_issuer);

	let lineage = |chain: &[&CertificateDer<'static>]| {
		PeerIdentity::from_chain(chain.iter().map(|cert| (*cert).clone()).collect())
			.lineage()
			.unwrap()
	};
	assert_eq!(lineage(&[&leaf]), hashes(&[&leaf]));
	assert_eq!(lineage(&[&leaf, &intermediate]), hashes(&[&leaf, &intermediate]));
	assert_eq!(
		lineage(&[&leaf, &root, &stranger, &intermediate]),
		hashes(&[&leaf, &intermediate, &root]),
		"a public CA the leaf was not issued under is never listed, nor is order trusted"
	);
}

/// Lineage ends at the listener root the chain verified against, whether or not the
/// client sent it, and never lists a listener root the leaf was not issued under.
#[test]
fn lineage_ends_at_the_listener_root() {
	let (root, root_issuer) = lineage_ca(None);
	let (intermediate, intermediate_issuer) = lineage_ca(Some(&root_issuer));
	let (stranger, _) = lineage_ca(None);
	let leaf = lineage_leaf(&intermediate_issuer);

	let lineage = |chain: &[&CertificateDer<'static>]| {
		PeerIdentity::new(
			crypto::provider(),
			chain.iter().map(|cert| (*cert).clone()).collect(),
			&[stranger.clone(), root.clone()],
			true,
		)
		.lineage()
		.unwrap()
	};
	let full = hashes(&[&leaf, &intermediate, &root]);
	assert_eq!(lineage(&[&leaf, &intermediate]), full);
	assert_eq!(
		lineage(&[&leaf, &intermediate, &root]),
		full,
		"a sent root is listed once"
	);
}

/// [`Serve::peer`] carries the roots the listener verifies client certificates against.
#[test]
fn a_listener_peer_traces_to_its_root() {
	let (root, root_issuer) = lineage_ca(None);
	let (intermediate, intermediate_issuer) = lineage_ca(Some(&root_issuer));
	let leaf = lineage_leaf(&intermediate_issuer);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	std::fs::write(&path, pem::encode(&pem::Pem::new("CERTIFICATE", root.to_vec()))).unwrap();

	let listen = Listen {
		generate: vec!["localhost".into()],
		root: vec![path],
		..Default::default()
	};
	let serve = listen.load().unwrap();
	let peer = serve.peer(vec![leaf.clone(), intermediate.clone()]);
	assert_eq!(peer.lineage().unwrap(), hashes(&[&leaf, &intermediate, &root]));
}

/// [`Connect::peer`] carries the custom roots its builds trusted, and authenticates
/// nothing once verification is disabled.
#[test]
fn a_dialer_peer_traces_to_its_root() {
	let (root, root_issuer) = lineage_ca(None);
	let (intermediate, intermediate_issuer) = lineage_ca(Some(&root_issuer));
	let leaf = lineage_leaf(&intermediate_issuer);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	std::fs::write(&path, pem::encode(&pem::Pem::new("CERTIFICATE", root.to_vec()))).unwrap();

	let connect = Connect {
		root: vec![path],
		..Default::default()
	};
	let chain = vec![leaf.clone(), intermediate.clone()];
	let unbuilt = connect.peer(chain.clone()).unwrap();
	assert_eq!(
		unbuilt.lineage().unwrap(),
		hashes(&[&leaf, &intermediate]),
		"no root until a build trusts one"
	);
	connect.build().unwrap();
	let peer = connect.peer(chain.clone()).unwrap();
	assert_eq!(peer.lineage().unwrap(), hashes(&[&leaf, &intermediate, &root]));

	let insecure = Connect {
		insecure: Some(true),
		..Default::default()
	};
	insecure.build().unwrap();
	assert!(insecure.peer(chain).is_none());
}

/// A root rotated out stays reachable, so an identity built after the rotation
/// still ends at the root its handshake verified against.
#[test]
fn client_roots_keep_a_rotated_out_root() {
	let (old, old_issuer) = lineage_ca(None);
	let (new, _) = lineage_ca(None);
	let leaf = lineage_leaf(&old_issuer);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("root.pem");
	let provider = crypto::provider();
	let roots = TrustedRoots::default();
	let load = |root: &CertificateDer<'static>| {
		std::fs::write(&path, pem::encode(&pem::Pem::new("CERTIFICATE", root.to_vec()))).unwrap();
		Listen::build_client_verifier(std::slice::from_ref(&path), false, &provider, &roots).unwrap();
	};

	load(&old);
	load(&new);
	load(&new);
	assert_eq!(roots.current().len(), 2, "a reloaded root is held once");
	let peer = PeerIdentity::new(provider, vec![leaf.clone()], &roots.current(), true);
	assert_eq!(peer.lineage().unwrap(), hashes(&[&leaf, &old]));
}

/// A certificate valid until `not_after`, and the issuer it signs with when it is a CA.
fn dated(
	parent: Option<&rcgen::Issuer<'_, rind_rcgen::KeyPair>>,
	ca: bool,
	not_after: i64,
) -> (CertificateDer<'static>, rcgen::Issuer<'static, rind_rcgen::KeyPair>) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	params.serial_number = Some(1u64.into());
	params.not_before = ::time::OffsetDateTime::UNIX_EPOCH;
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
	if ca {
		params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	}
	let cert = match parent {
		Some(parent) => params.signed_by(&key, parent).unwrap(),
		None => params.self_signed(&key).unwrap(),
	};
	(cert.into(), rcgen::Issuer::new(params, key))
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

/// A path that already ended is ignored while another still reaches the root.
#[test]
fn a_renewed_issuer_keeps_the_chain() {
	let (root, root_issuer) = dated(None, true, 9000);
	let (scoped, scoped_issuer) = dated(Some(&root_issuer), true, 8000);
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	params.serial_number = Some(1u64.into());
	params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	params.not_before = ::time::OffsetDateTime::UNIX_EPOCH;
	let mut issue = |not_after| -> CertificateDer<'static> {
		params.not_after = ::time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
		params.signed_by(&key, &scoped_issuer).unwrap().into()
	};
	let (old, renewed) = (issue(1000), issue(7000));
	let (leaf, _) = dated(Some(&rcgen::Issuer::new(params, key)), false, 6000);

	let Verdict::Traced(trace) = traced(&[&leaf, &old, &renewed, &scoped], &[&root], 2000) else {
		panic!("the renewed path traces");
	};
	assert_eq!(trace.lineage, hashes(&[&leaf, &renewed, &scoped, &root]));
	assert_eq!(trace.expiry, wall(6000));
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

/// Certificates no configured root vouches for cost the trace nothing, however many
/// share the issuer's name or key.
#[test]
fn unrelated_certificates_do_not_affect_the_trace() {
	let (root, root_issuer) = dated(None, true, 9000);
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
	params.serial_number = Some(1u64.into());
	params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
	params.not_before = ::time::OffsetDateTime::UNIX_EPOCH;
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(8000).unwrap();
	let issuer: CertificateDer<'static> = params.signed_by(&key, &root_issuer).unwrap().into();
	// The issuer's name and key, signed by someone else.
	let (_, stranger) = dated(None, true, 9000);
	let copies: Vec<CertificateDer<'static>> = (0..128u64)
		.map(|serial| {
			params.serial_number = Some((serial + 2).into());
			params.signed_by(&key, &stranger).unwrap().into()
		})
		.collect();
	let (leaf, _) = dated(Some(&rcgen::Issuer::new(params, key)), false, 7000);

	let mut chain = vec![&leaf];
	chain.extend(&copies);
	chain.push(&issuer);
	let Verdict::Traced(trace) = traced(&chain, &[&root], 2000) else {
		panic!("unrelated certificates stopped the trace");
	};
	assert_eq!(trace.lineage, hashes(&[&leaf, &issuer, &root]));
	assert_eq!(trace.expiry, wall(7000));
}

/// A chain holding more real issuers than the limit is refused, even when path building
/// would skip them by name.
#[test]
fn lineage_refuses_too_many_issuers() {
	let (root, root_issuer) = dated(None, true, 9000);
	let (leaf, _) = dated(Some(&root_issuer), false, 7000);
	let issuers: Vec<CertificateDer<'static>> = (0..=MAX_ISSUERS)
		.map(|index| {
			let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
			let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
			params.serial_number = Some(1u64.into());
			params
				.distinguished_name
				.push(rcgen::DnType::CommonName, format!("issuer {index}"));
			params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
			params.signed_by(&key, &root_issuer).unwrap().into()
		})
		.collect();
	let mut chain = vec![&leaf];
	chain.extend(&issuers);
	assert!(matches!(traced(&chain, &[&root], 2000), Verdict::Untraced(_)));
	chain.pop();
	assert!(matches!(traced(&chain, &[&root], 2000), Verdict::Traced(_)));
}

/// Padding the chain until path building gives up is an error, never a lineage
/// missing the ancestor the padding hid.
#[test]
fn lineage_refuses_a_chain_too_complex_to_trace() {
	let (intermediate, issuer) = lineage_ca(None);
	let leaf = lineage_leaf(&issuer);
	let mut chain = vec![leaf];
	chain.extend((0..128).map(|_| lineage_ca(None).0));
	chain.push(intermediate);
	assert!(matches!(
		PeerIdentity::from_chain(chain).lineage(),
		Err(Error::Lineage(_))
	));
	assert!(matches!(
		PeerIdentity::from_chain(Vec::new()).lineage(),
		Err(Error::Empty)
	));
}

#[test]
fn build_rejects_invalid_fingerprint_hex() {
	let config = Connect {
		fingerprint: vec!["not-hex".to_string()],
		..Default::default()
	};
	assert!(matches!(config.build(), Err(Error::Fingerprint(_))));
}

#[test]
fn build_rejects_wrong_length_fingerprint() {
	// Valid hex, but only 2 bytes instead of 32.
	let config = Connect {
		fingerprint: vec!["abcd".to_string()],
		..Default::default()
	};
	assert!(matches!(config.build(), Err(Error::FingerprintLength(2))));
}

#[test]
fn build_rejects_no_roots() {
	// System roots disabled with no custom root and no alternate verifier:
	// nothing could ever verify, so reject up front.
	let config = Connect {
		system_roots: Some(false),
		..Default::default()
	};
	assert!(matches!(config.build(), Err(Error::NoRoots)));
}

#[test]
fn build_allows_no_roots_when_verification_overridden() {
	// insecure swaps in its own verifier, so an empty store is fine.
	let config = Connect {
		system_roots: Some(false),
		insecure: Some(true),
		..Default::default()
	};
	assert!(config.build().is_ok());

	// Same for fingerprint pinning.
	let cert = self_signed();
	let fingerprint = hex::encode(sha256(cert.as_ref()));
	let config = Connect {
		system_roots: Some(false),
		fingerprint: vec![fingerprint],
		..Default::default()
	};
	assert!(config.build().is_ok());
}

#[test]
fn build_rejects_fingerprint_with_roots() {
	let cert = self_signed();
	let fingerprint = hex::encode(sha256(cert.as_ref()));

	// Fingerprint pinning bypasses the CA chain, so combining it with roots
	// is rejected rather than silently ignoring one of them.
	let with_system = Connect {
		fingerprint: vec![fingerprint.clone()],
		system_roots: Some(true),
		..Default::default()
	};
	assert!(matches!(with_system.build(), Err(Error::FingerprintWithRoots)));

	// The conflict is detected before any root file is read, so the path
	// need not exist.
	let with_custom = Connect {
		fingerprint: vec![fingerprint],
		root: vec![PathBuf::from("/does-not-exist.pem")],
		..Default::default()
	};
	assert!(matches!(with_custom.build(), Err(Error::FingerprintWithRoots)));
}

fn signed_certificates() -> (
	String,
	CertificateDer<'static>,
	PrivateKeyDer<'static>,
	CertificateDer<'static>,
	PrivateKeyDer<'static>,
) {
	use rcgen::{BasicConstraints, ExtendedKeyUsagePurpose, IsCa, Issuer};

	let ca_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new())
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	let ca = ca_params.self_signed(&ca_key).unwrap();
	let issuer = Issuer::from_params(&ca_params, &ca_key);

	let server_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let server_key_der = PrivatePkcs8KeyDer::from(server_key.serialize_der());
	let mut server_params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
	let server = server_params.signed_by(&server_key, &issuer).unwrap();

	let client_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let client_key_der = PrivatePkcs8KeyDer::from(client_key.serialize_der());
	let mut client_params = rcgen::CertificateParams::new(Vec::<String>::new())
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
	let client = client_params.signed_by(&client_key, &issuer).unwrap();

	(
		ca.pem(),
		server.into(),
		server_key_der.into(),
		client.into(),
		client_key_der.into(),
	)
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
fn reloadable_roots_disable_session_resumption() {
	use std::io::Write;

	let (ca, server_cert, server_key, _, _) = signed_certificates();
	let mut root_file = tempfile::NamedTempFile::new().unwrap();
	root_file.write_all(ca.as_bytes()).unwrap();
	let roots = read_roots(&[root_file.path().to_path_buf()]).unwrap();
	let provider = crypto::provider();

	let control = rustls::ClientConfig::builder_with_provider(provider.clone())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_root_certificates(root_store(&roots).unwrap())
		.with_no_client_auth();
	let reloadable = Connect {
		root: vec![root_file.path().to_path_buf()],
		reload: Some(ReloadTrigger::default()),
		..Default::default()
	}
	.build()
	.unwrap();
	let server = rustls::ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(vec![server_cert], server_key)
		.unwrap();
	let server = Arc::new(server);

	let control = Arc::new(control);
	assert_eq!(
		handshake_kinds(control.clone(), server.clone()).unwrap().0,
		rustls::HandshakeKind::Full
	);
	assert_eq!(
		handshake_kinds(control, server.clone()).unwrap().0,
		rustls::HandshakeKind::Resumed
	);

	let reloadable = Arc::new(reloadable);
	assert_eq!(
		handshake_kinds(reloadable.clone(), server.clone()).unwrap().0,
		rustls::HandshakeKind::Full
	);
	assert_eq!(
		handshake_kinds(reloadable, server.clone()).unwrap().0,
		rustls::HandshakeKind::Full
	);

	// A client certificate from disk can change too, so it disables resumption on its own.
	let dir = tempfile::TempDir::new().unwrap();
	let (cert, key) = write_client_pair(dir.path(), "a");
	let identity = Connect {
		insecure: Some(true),
		cert: Some(cert),
		key: Some(key),
		reload: Some(ReloadTrigger::default()),
		..Default::default()
	}
	.build()
	.unwrap();
	let identity = Arc::new(identity);
	for _ in 0..2 {
		assert_eq!(
			handshake_kinds(identity.clone(), server.clone()).unwrap().0,
			rustls::HandshakeKind::Full
		);
	}
}

/// Write a fresh self-signed client certificate and its key as `cert.pem` and
/// `key.pem` in `dir`, returning both paths.
fn write_client_pair(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
	let signing = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
	params.serial_number = Some(1u64.into());
	let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
	std::fs::write(&cert, params.self_signed(&signing).unwrap().pem()).unwrap();
	std::fs::write(
		&key,
		pem::encode(&pem::Pem::new("PRIVATE KEY", signing.serialized_der())),
	)
	.unwrap();
	(cert, key)
}

#[test]
fn client_certificate_reloads_for_new_handshakes() {
	let dir = tempfile::TempDir::new().unwrap();
	let (cert, key) = write_client_pair(dir.path(), "a");
	let trigger = ReloadTrigger::default();
	let config = Connect {
		insecure: Some(true),
		cert: Some(cert.clone()),
		key: Some(key.clone()),
		reload: Some(trigger.clone()),
		..Default::default()
	}
	.build()
	.unwrap();
	let leaf = || config.client_auth_cert_resolver.resolve(&[], &[]).unwrap().cert[0].clone();
	assert_eq!(leaf(), read_certs(&cert).unwrap()[0]);

	write_client_pair(dir.path(), "b");
	let b = read_certs(&cert).unwrap().remove(0);
	trigger.reload();
	assert_eq!(leaf(), b);

	// The certificate replaced before its key: keep presenting the last valid pair.
	let other = tempfile::TempDir::new().unwrap();
	let (cert_c, _) = write_client_pair(other.path(), "c");
	std::fs::copy(cert_c, &cert).unwrap();
	trigger.reload();
	assert_eq!(leaf(), b);

	std::fs::write(&cert, "not a PEM certificate").unwrap();
	trigger.reload();
	assert_eq!(leaf(), b);

	// A well-formed PEM block whose key the provider refuses fails to load.
	let (cert, key) = write_client_pair(dir.path(), "d");
	std::fs::write(&key, pem::encode(&pem::Pem::new("PRIVATE KEY", vec![0u8; 16]))).unwrap();
	let error = load_key_pair(&crypto::provider(), &cert, &key).unwrap_err();
	assert!(matches!(error, Error::LoadKey { .. }), "{error:?}");
}

/// A listener with client roots never resumes a session: a client whose CA
/// rotated out of `root` could otherwise keep resuming a cached one.
#[test]
fn client_roots_disable_server_resumption() {
	let (ca, server_cert, server_key, client_cert, client_key) = signed_certificates();
	// A dedicated directory, not `/tmp`: the watcher matches by file name within
	// the parent, so another test's `root.pem` there can fire a reload mid-test.
	let dir = tempfile::TempDir::new().unwrap();
	let root_path = dir.path().join("root.pem");
	std::fs::write(&root_path, ca).unwrap();
	let paths = vec![root_path];
	let provider = crypto::provider();

	let build_client = |cert, key| {
		Arc::new(
			rustls::ClientConfig::builder_with_provider(provider.clone())
				.with_safe_default_protocol_versions()
				.unwrap()
				.dangerous()
				.with_custom_certificate_verifier(Arc::new(NoCertificateVerification(provider.clone())))
				.with_client_auth_cert(vec![cert], key)
				.unwrap(),
		)
	};

	// The same client against a plain rustls config resumes, so the check below
	// is not vacuous.
	let verifier = Listen::build_client_verifier(&paths, false, &provider, &TrustedRoots::default()).unwrap();
	let control = Arc::new(
		rustls::ServerConfig::builder_with_provider(provider.clone())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_client_cert_verifier(verifier)
			.with_single_cert(vec![server_cert], server_key)
			.unwrap(),
	);
	let control_client = build_client(client_cert.clone(), client_key.clone_key());
	assert_eq!(
		handshake_kinds(control_client.clone(), control.clone()).unwrap().1,
		rustls::HandshakeKind::Full
	);
	assert_eq!(
		handshake_kinds(control_client, control).unwrap().1,
		rustls::HandshakeKind::Resumed
	);

	let server = Listen {
		root: paths,
		generate: vec!["localhost".into()],
		..Default::default()
	}
	.load()
	.unwrap()
	.config(Vec::new())
	.unwrap();
	assert_eq!(server.send_tls13_tickets, 0);
	assert!(!server.session_storage.can_cache());
	let client = build_client(client_cert, client_key);
	for _ in 0..2 {
		assert_eq!(
			handshake_kinds(client.clone(), server.clone()).unwrap().1,
			rustls::HandshakeKind::Full
		);
	}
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
fn manual_rotation_reaches_both_sides_of_the_next_handshake() {
	let dir = tempfile::tempdir().unwrap();
	let path = |name: &str| dir.path().join(name);
	let rotate = || {
		let (ca, server, server_key, client, client_key) = signed_certificates();
		std::fs::write(path("root.pem"), ca).unwrap();
		for (name, cert, key) in [("server", &server, server_key), ("client", &client, client_key)] {
			std::fs::write(
				path(&format!("{name}.pem")),
				pem::encode(&pem::Pem::new("CERTIFICATE", cert.as_ref())),
			)
			.unwrap();
			std::fs::write(
				path(&format!("{name}.key")),
				pem::encode(&pem::Pem::new("PRIVATE KEY", key.secret_der())),
			)
			.unwrap();
		}
		(server, client)
	};
	let build = |trigger: &ReloadTrigger| {
		let serve = Listen {
			cert: vec![path("server.pem")],
			key: vec![path("server.key")],
			root: vec![path("root.pem")],
			require: true,
			reload: Some(trigger.clone()),
			..Default::default()
		}
		.load()
		.unwrap();
		let client = Connect {
			cert: Some(path("client.pem")),
			key: Some(path("client.key")),
			root: vec![path("root.pem")],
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

#[test]
fn manual_reload_stops_with_the_last_config() {
	let trigger = ReloadTrigger::default();
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root.pem");
	std::fs::write(&root, signed_certificates().0).unwrap();
	let connect = Connect {
		root: vec![root.clone()],
		..Default::default()
	};
	let mut connect = connect;
	connect.reload = Some(trigger.clone());
	let client = connect.build().unwrap();
	let listen = Listen {
		root: vec![root.clone()],
		..pem_identity(dir.path())
	};
	let mut listen = listen;
	listen.reload = Some(trigger.clone());
	let serve = listen.load().unwrap();
	let server = serve.config(Vec::new()).unwrap();
	let server_roots = serve.0.roots.clone();
	let owner = Arc::downgrade(&serve.0);
	drop(serve);
	drop(client);
	std::fs::write(&root, signed_certificates().0).unwrap();
	trigger.reload();
	assert_eq!(connect.trusted.current().len(), 1);
	assert_eq!(server_roots.current().len(), 2);
	drop(server);
	assert!(owner.upgrade().is_none());
	std::fs::write(&root, signed_certificates().0).unwrap();
	trigger.reload();
	assert_eq!(server_roots.current().len(), 2);
}

/// A root file holding several CAs trusts every one of them, not only the first.
#[test]
fn a_root_bundle_is_loaded_whole() {
	let (unrelated, _, _, _, _) = signed_certificates();
	let (signer, server, _, _, _) = signed_certificates();
	let dir = tempfile::TempDir::new().unwrap();
	let bundle = dir.path().join("bundle.pem");
	std::fs::write(&bundle, format!("{unrelated}{signer}")).unwrap();

	let roots = read_roots(&[bundle]).unwrap();
	assert_eq!(roots.len(), 2);
	let verifier = Connect::build_root_server_verifier(&roots, false, &crypto::provider()).unwrap();
	let name = ServerName::try_from("localhost").unwrap();
	assert!(
		verifier
			.verify_server_cert(&server, &[], &name, &[], UnixTime::now())
			.is_ok()
	);
}

/// A parser wrapping the sections, which derive `Args` rather than `Parser`.
#[derive(usage_rs::Cli)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(settings)]
struct Cli {
	#[usage(flatten)]
	connect: Connect,
	#[usage(flatten)]
	listen: Listen,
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

/// The released `--client-tls-*` spellings parse so the process can name their
/// replacements, and configure nothing.
#[test]
fn released_connect_spellings_are_reported_not_applied() {
	let tls = parse(&[
		"--client-tls-root",
		"/tmp/ca.pem",
		"--client-tls-cert",
		"/tmp/client.pem",
		"--client-tls-key",
		"/tmp/client.key",
		"--client-tls-host-name",
		"relay.example.com",
		"--client-tls-disable-verify=true",
	])
	.connect;

	assert!(tls.root.is_empty());
	assert_eq!(tls.cert, None);
	assert_eq!(tls.key, None);
	assert_eq!(tls.host_name, None);
	assert_eq!(tls.insecure, None);

	let reported = tls.deprecated().to_string();
	for line in [
		"--client-tls-root / MOQ_CLIENT_TLS_ROOT -> --connect-tls-root / MOQ_CONNECT_TLS_ROOT",
		"--client-tls-cert / MOQ_CLIENT_TLS_CERT -> --connect-tls-cert / MOQ_CONNECT_TLS_CERT",
		"--client-tls-key / MOQ_CLIENT_TLS_KEY -> --connect-tls-key / MOQ_CONNECT_TLS_KEY",
		"--client-tls-host-name / MOQ_CLIENT_TLS_HOST_NAME -> --connect-tls-host-name / MOQ_CONNECT_TLS_HOST_NAME",
		"--client-tls-disable-verify / MOQ_CLIENT_TLS_DISABLE_VERIFY -> --connect-tls-insecure / MOQ_CONNECT_TLS_INSECURE",
	] {
		assert!(reported.contains(line), "missing {line:?} from {reported}");
	}
}

/// The public builders refuse too, not just the configs that own this section.
///
/// This type derives `Args`, so a consumer can flatten it into a parser of its
/// own and call `build()` without ever going through `connect::Config`. On that
/// path an unrefused `--client-tls-root` reads as "no custom roots" and falls
/// back to the system store: the trust setting is not merely dropped, it is
/// widened to the thing it was written to replace.
#[test]
fn the_client_builder_refuses_a_released_spelling() {
	let tls = parse(&["--client-tls-root", "/tmp/ca.pem"]).connect;

	let Err(err) = tls.build() else {
		panic!("building a client config must refuse a released spelling");
	};
	assert!(matches!(err, Error::Deprecated(_)), "{err}");
	assert!(err.to_string().contains("--connect-tls-root"), "{err}");
}

/// A host name override that can never be a TLS server name is refused before any dial.
#[test]
fn the_client_builder_refuses_an_invalid_host_name() {
	let mut tls = parse(&["--connect-tls-insecure"]).connect;
	tls.host_name = Some("not a host".to_string());

	let Err(err) = tls.build() else {
		panic!("building a client config must refuse an invalid host name");
	};
	assert!(matches!(err, Error::InvalidHostName(_)), "{err}");

	for valid in ["example.com", "192.0.2.1", "::1"] {
		tls.host_name = Some(valid.to_string());
		tls.build().unwrap_or_else(|err| panic!("{valid}: {err}"));
	}
}

/// The accept side, where a dropped `--server-tls-root` takes the mTLS client
/// CAs with it and leaves the listener accepting unauthenticated peers.
/// moq-cli's `export hls` flattens this type directly, so it is a live path.
#[test]
fn the_server_builders_refuse_a_released_spelling() {
	let tls = parse(&["--server-tls-root", "/tmp/ca.pem"]).listen;

	let Err(err) = tls.load_roots() else {
		panic!("loading roots must refuse a released spelling");
	};
	assert!(matches!(err, Error::Deprecated(_)), "{err}");

	let Err(err) = tls.server_config(Vec::new()) else {
		panic!("building a server config must refuse a released spelling");
	};
	assert!(err.to_string().contains("--listen-tls-root"), "{err}");
}

/// Trust material is where silently dropping half a command line does the most
/// damage, so a canonical root next to a released one is still refused rather
/// than quietly narrowing what the process trusts.
#[test]
fn a_canonical_root_does_not_excuse_a_released_one() {
	let tls = parse(&[
		"--connect-tls-root",
		"/tmp/new.pem",
		"--client-tls-root",
		"/tmp/old.pem",
	])
	.connect;

	assert_eq!(tls.root, vec![PathBuf::from("/tmp/new.pem")]);
	assert!(tls.deprecated().to_string().contains("--client-tls-root"));

	let tls = parse(&["--connect-tls-root", "/tmp/new.pem"]).connect;
	assert!(tls.deprecated().is_empty());
}

/// The released TOML key still parses so the process can name `insecure`, but it
/// configures nothing.
#[test]
fn released_disable_verify_key_is_reported_not_applied() {
	let tls: Connect = toml::from_str("disable_verify = true").expect("parse");
	assert_eq!(tls.insecure, None);
	assert!(
		tls.deprecated().to_string().contains("disable_verify -> insecure"),
		"{}",
		tls.deprecated()
	);
}

/// The released served-identity spellings: the bare `--tls-*` flags and the
/// `--server-tls-*` pair, both carrying `MOQ_SERVER_TLS_*`.
#[test]
fn released_listen_spellings_are_reported_not_applied() {
	let tls = parse(&[
		"--tls-cert",
		"/tmp/server.pem",
		"--tls-key",
		"/tmp/server.key",
		"--server-tls-generate",
		"localhost",
	])
	.listen;

	assert!(tls.cert.is_empty());
	assert!(tls.key.is_empty());
	assert!(tls.generate.is_empty());

	let reported = tls.deprecated().to_string();
	for line in [
		"--tls-cert / MOQ_SERVER_TLS_CERT -> --listen-tls-cert / MOQ_LISTEN_TLS_CERT",
		"--tls-key / MOQ_SERVER_TLS_KEY -> --listen-tls-key / MOQ_LISTEN_TLS_KEY",
		"--tls-generate / MOQ_SERVER_TLS_GENERATE -> --listen-tls-generate / MOQ_LISTEN_TLS_GENERATE",
	] {
		assert!(reported.contains(line), "missing {line:?} from {reported}");
	}
}

/// Write a certificate for `key` that expires at `not_after`.
fn write_cert(path: &Path, key: &rind_rcgen::KeyPair, not_after: i64) {
	let mut params = rcgen::CertificateParams::new(vec!["expiry.invalid".to_string()]).unwrap();
	params.serial_number = Some(1u64.into());
	params.not_after = ::time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
	std::fs::write(path, params.self_signed(key).unwrap().pem()).unwrap();
}

/// A manually reloaded listener whose one certificate expires at `not_after`, and its key.
fn expiring(dir: &Path, not_after: i64) -> (Listen, rind_rcgen::KeyPair) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let listen = Listen {
		cert: vec![dir.join("cert.pem")],
		key: vec![dir.join("key.pem")],
		reload: Some(ReloadTrigger::default()),
		..Default::default()
	};
	write_cert(&listen.cert[0], &key, not_after);
	std::fs::write(
		&listen.key[0],
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)
	.unwrap();
	(listen, key)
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
