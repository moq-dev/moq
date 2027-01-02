//! A crashed relay's cluster links reset as soon as its successor hears from them, and
//! only the cluster listener answers for them.
//!
//! The relay "crashes" by dropping its runtime, which stops every task before it can
//! send a CONNECTION_CLOSE, and the successor binds the same port.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use moq_relay::Relay;
use moq_tokio::quic::driver;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

struct Fixture {
	reset_secret: PathBuf,
	cert: PathBuf,
	key: PathBuf,
	root: PathBuf,
	client: Arc<rustls::ClientConfig>,
	_dir: tempfile::TempDir,
}

impl Fixture {
	fn new() -> Self {
		moq_tokio::crypto::install_default();
		let dir = tempfile::tempdir().expect("tempdir");
		let (root, client_cert, client_key) = crate::signed_client(dir.path());
		let (cert, key) = crate::certificate(dir.path());
		let reset_secret = dir.path().join("reset.key");
		std::fs::write(&reset_secret, "5a".repeat(32)).expect("write reset secret");

		let mut roots = rustls::RootCertStore::empty();
		roots
			.add(CertificateDer::from_pem_file(&cert).expect("server cert"))
			.expect("root");
		let mut client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.expect("tls versions")
			.with_root_certificates(roots)
			.with_client_auth_cert(
				vec![CertificateDer::from_pem_file(client_cert).expect("client cert")],
				PrivateKeyDer::from_pem_file(client_key).expect("client key"),
			)
			.expect("client auth");
		client.alpn_protocols = vec![b"moq-lite-06".to_vec()];
		Self {
			reset_secret,
			cert,
			key,
			root,
			client: Arc::new(client),
			_dir: dir,
		}
	}

	/// Run a relay from a runtime of its own, returned with its cluster address.
	fn serve(&self, public: Option<SocketAddr>, cluster: SocketAddr) -> (tokio::runtime::Runtime, SocketAddr) {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.expect("relay runtime");
		let mut config = crate::relay_config();
		// The runtime then owns every socket, so dropping it is the crash.
		config.runtime.workers = moq_relay::runtime::Workers::Shared;
		if let Some(addr) = public {
			config.listen.config.bind = Some(moq_tokio::listen::Bind::Addr(addr));
			config.listen.config.tls.cert = vec![self.cert.clone()];
			config.listen.config.tls.key = vec![self.key.clone()];
		} else {
			config.listen.config.enabled = Some(false);
		}
		config.listen.config.reset.secret = Some(self.reset_secret.clone());
		config.cluster.listen.bind = Some(cluster.to_string().parse().unwrap());
		config.cluster.listen.cert = vec![self.cert.clone()];
		config.cluster.listen.key = vec![self.key.clone()];
		config.cluster.listen.root = vec![self.root.clone()];
		let cluster = runtime.block_on(async {
			kio::clock::host_time(); // QUIC over real UDP.
			let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
			assert_eq!(relay.quic_addr().is_some(), public.is_some());
			let addr = relay.cluster_addr().unwrap();
			let ready = relay.ready();
			// Stands in for an auth server: the links here end before asking for a grant.
			let admissions = relay.admissions().expect("admissions");
			tokio::spawn(async move {
				let _admissions = admissions;
				relay.run().await
			});
			ready.wait().await.expect("relay ready");
			addr
		});
		(runtime, cluster)
	}
}

/// Link to the cluster listener, crash the relay, and restart it with the listener
/// `successor` picks on the link's port. Reports how the link ended once it next sent
/// something.
fn restart(
	successor: impl FnOnce(SocketAddr, SocketAddr) -> (Option<SocketAddr>, SocketAddr),
) -> Result<driver::connection::Error, kio::clock::Elapsed> {
	let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
	let fixture = Fixture::new();
	let client = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("client runtime");

	let (relay, cluster) = fixture.serve(Some(any), any);
	let (_endpoint, link) = client.block_on(async {
		kio::clock::host_time();
		let endpoint =
			driver::endpoint::Endpoint::new(Default::default(), std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
				.expect("endpoint");
		let link = endpoint
			.connect(
				&driver::client::Config::new(fixture.client.clone()),
				cluster,
				"localhost",
			)
			.expect("connect")
			.await
			.expect("handshake");
		(endpoint, link)
	});

	drop(relay);
	let (public, cluster) = successor(cluster, any);
	let (_relay, ..) = fixture.serve(public, cluster);

	client.block_on(async {
		let mut send = link.open_uni(Default::default()).await.expect("open");
		send.write_all(&[0; 64][..]).await.expect("write");
		send.finish();
		// Far below the client's 30s idle timeout, and ample for a loopback round trip.
		kio::clock::timeout(Duration::from_secs(1), link.closed()).await
	})
}

#[test]
fn a_restarted_cluster_listener_resets_its_predecessors_links() {
	let closed = restart(|link, any| (Some(any), link));
	assert!(matches!(closed, Ok(driver::connection::Error::Reset)), "{closed:?}");
}

#[test]
fn a_headless_successor_keeps_the_cluster_reset_key() {
	let closed = restart(|link, _| (None, link));
	assert!(matches!(closed, Ok(driver::connection::Error::Reset)), "{closed:?}");
}

/// The public listener shares the secret, but its key is not the cluster listener's.
#[test]
fn the_public_listener_does_not_reset_cluster_links() {
	let closed = restart(|link, any| (Some(link), any));
	assert!(closed.is_err(), "{closed:?}");
}
