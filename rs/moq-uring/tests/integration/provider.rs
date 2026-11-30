//! A dial runs on its endpoint's crypto provider, so a connection never splits across two.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support;

use std::net::UdpSocket;
use std::sync::Arc;

use moq_uring::{Config, Error, Worker, quic, udp};
use rustls::pki_types::{CertificateDer, pem::PemObject};

const ALPN: &str = "moq-uring-test";

fn worker() -> Option<Worker> {
	match Worker::new(Config::default()) {
		Ok(worker) => Some(worker),
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring provider test: {reason}");
			None
		}
		Err(err) => panic!("worker setup failed: {err}"),
	}
}

/// A dial trusting `certs` whose TLS runs on `provider`.
fn dial_on(certs: &support::Certs, provider: Arc<rustls::crypto::CryptoProvider>) -> quic::client::Config {
	let mut roots = rustls::RootCertStore::empty();
	roots
		.add(CertificateDer::from_pem_file(&certs.cert).expect("cert"))
		.expect("root");
	let mut tls = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.expect("tls 1.3")
		.with_root_certificates(roots)
		.with_no_client_auth();
	tls.alpn_protocols = vec![ALPN.as_bytes().to_vec()];
	quic::client::Config::new(Arc::new(tls))
}

/// A shared endpoint runs on the process's provider and refuses a dial on another handle, even
/// one with the same algorithms, while a one-shot dial's endpoint takes the dial's own.
#[test]
fn a_dial_runs_on_its_endpoints_provider() {
	let Some(mut worker) = worker() else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let socket = || {
		handle
			.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
			.expect("socket")
	};

	let server = quic::Endpoint::new(
		quic::endpoint::Config::default().with_server(quic::server::Config::new(certs.server(&[ALPN]))),
		socket(),
	)
	.expect("server");
	let shared = quic::Endpoint::new(quic::endpoint::Config::default(), socket()).expect("endpoint");
	assert!(Arc::ptr_eq(&shared.provider(), &moq_tokio::crypto::provider()));
	let other = Arc::new(rind_rustls::default_provider());
	let one_shot = socket();

	worker
		.block_on(async move {
			let addr = server.local_addr();
			assert!(
				shared
					.connect(&dial_on(&certs, other.clone()), addr, "localhost")
					.await
					.is_err(),
				"a dial on another provider was let through"
			);

			let _same = shared
				.connect(&dial_on(&certs, shared.provider()), addr, "localhost")
				.await
				.expect("a dial on the endpoint's provider");
			server.accept().await.expect("accept the shared dial");

			let _own = quic::client::connect(one_shot, &dial_on(&certs, other), addr, "localhost")
				.await
				.expect("a one-shot dial on its own provider");
			server.accept().await.expect("accept the one-shot dial");
		})
		.expect("worker");
}
