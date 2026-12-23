//! A server restarted with the same `listen.reset.secret` resets its predecessor's
//! connections, so a peer learns at once that they are gone instead of waiting out
//! its idle timeout.
//!
//! The predecessor "crashes" by dropping its runtime, which stops every task before
//! it can send a CONNECTION_CLOSE, and the successor binds the same port.

use std::{path::PathBuf, sync::Arc, time::Duration};

use moq_tokio::{listen::Reset, quic::driver};

const RESET_SECRET: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

struct Fixture {
	cert: rustls::pki_types::CertificateDer<'static>,
	cert_path: PathBuf,
	key_path: PathBuf,
	reset_secret: PathBuf,
	_dir: tempfile::TempDir,
}

impl Fixture {
	fn new() -> Self {
		let dir = tempfile::tempdir().expect("tempdir");
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
		let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.expect("params")
			.self_signed(&key)
			.expect("cert");
		let write = |name: &str, contents: &[u8]| {
			let path = dir.path().join(name);
			std::fs::write(&path, contents).expect("write fixture file");
			path
		};
		Self {
			cert: cert.der().clone(),
			cert_path: write("server.pem", cert.pem().as_bytes()),
			key_path: write(
				"server.key",
				pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())).as_bytes(),
			),
			reset_secret: write("reset.key", format!("{RESET_SECRET}\n").as_bytes()),
			_dir: dir,
		}
	}

	/// The shared secret under `label`.
	fn reset(&self, label: Option<&str>) -> Reset {
		let mut reset = Reset::default();
		reset.secret = Some(self.reset_secret.clone());
		reset.label = label.map(str::to_owned);
		reset
	}

	/// Serve on `port` (0 for any) from a runtime of its own, returned with the bound port.
	fn serve(&self, port: u16, reset: Reset) -> (tokio::runtime::Runtime, u16) {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.expect("server runtime");

		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(format!("127.0.0.1:{port}").parse().unwrap());
		config.listen.tls.cert = vec![self.cert_path.clone()];
		config.listen.tls.key = vec![self.key_path.clone()];
		config.listen.reset = reset;

		let port = runtime.block_on(async move {
			let mut listener = config
				.init()
				.expect("failed to init server")
				.listen()
				.await
				.expect("failed to listen");
			let port = listener.local_addr().expect("no quic addr").port();
			tokio::spawn(async move {
				while let Ok(request) = listener.accept().await {
					tokio::spawn(async move {
						let _session = request.ok().await;
						std::future::pending::<()>().await;
					});
				}
			});
			port
		});
		(runtime, port)
	}
}

/// Connect, crash the server and restart it on the same port, serving with the first
/// and then the second of `resets`, then report how the client's connection ended once
/// it next sent something.
fn restart(resets: impl FnOnce(&Fixture) -> [Reset; 2]) -> Result<driver::connection::Error, kio::clock::Elapsed> {
	let _ = rind_rustls::default_provider().install_default();
	let fixture = Fixture::new();
	let client = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("client runtime");

	let [before, after] = resets(&fixture);
	let (server, port) = fixture.serve(0, before);
	let (_endpoint, conn) = client.block_on(async {
		let mut roots = rustls::RootCertStore::empty();
		roots.add(fixture.cert.clone()).expect("root");
		let mut tls = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		tls.alpn_protocols = vec![b"moq-lite-06".to_vec()];

		let endpoint =
			driver::endpoint::Endpoint::new(Default::default(), std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
				.expect("endpoint");
		let conn = endpoint
			.connect(
				&driver::client::Config::new(Arc::new(tls)),
				([127, 0, 0, 1], port).into(),
				"localhost",
			)
			.expect("connect")
			.await
			.expect("handshake");
		(endpoint, conn)
	});

	drop(server);
	let (_server, _) = fixture.serve(port, after);

	client.block_on(async {
		let mut send = conn.open_uni(Default::default()).await.expect("open");
		send.write_all(&[0; 64][..]).await.expect("write");
		send.finish();
		// Far below the client's 30s idle timeout, and ample for a loopback round
		// trip; the keyless arm waits all of it.
		kio::clock::timeout(Duration::from_secs(1), conn.closed()).await
	})
}

#[test]
fn a_restarted_server_resets_its_predecessors_connections() {
	for label in [None, Some("cluster")] {
		let closed = restart(|fixture| [fixture.reset(label), fixture.reset(label)]);
		assert!(
			matches!(closed, Ok(driver::connection::Error::Reset)),
			"{label:?}: {closed:?}"
		);
	}
}

/// Listeners of two roles share the secret but not the key.
#[test]
fn a_label_keys_its_own_connections() {
	let closed = restart(|fixture| [fixture.reset(Some("cluster")), fixture.reset(None)]);
	assert!(closed.is_err(), "{closed:?}");
}

/// The secret each role derives, computed outside this crate: changing one would leave
/// the connections open across an upgrade unanswered.
#[test]
fn a_role_derives_a_fixed_secret() {
	let fixture = Fixture::new();
	for (label, expected) in [
		(None, RESET_SECRET),
		(
			Some("cluster"),
			"1ce7c3a5a04c7b48a716f8f450d08f8b754aa448972fb37ef08a640f0ca5e76e",
		),
	] {
		let secret = fixture.reset(label).read(&moq_tokio::crypto::provider());
		assert_eq!(hex::encode(secret.unwrap().unwrap().as_bytes()), expected, "{label:?}");
	}
}

/// The control: a random key per process drops the old connection IDs as invalid,
/// so no reset comes and the client is left to wait out its idle timeout.
#[test]
fn a_restarted_server_without_the_key_leaves_peers_waiting() {
	let closed = restart(|_| Default::default());
	assert!(closed.is_err(), "{closed:?}");
}
