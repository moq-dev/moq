//! Over raw QUIC, a stream code reaches the peer as the protocol's own value, not
//! mapped into the HTTP/3 WebTransport code space, so other raw QUIC MoQ stacks
//! read it.
//!
//! The peer here is a plain QUIC client. A moq-lite server cancels a GROUP stream for a
//! subscription it never made with STOP_SENDING, and the client reads that code off the
//! wire. moq-transport codes take the same raw session.

use std::{sync::Arc, time::Duration};

use moq_tokio::quic::driver;

/// moq-lite sends CANCEL (0x1) for a group it has no subscription for.
const CANCEL: u32 = 0x1;

struct Server {
	port: u16,
	cert: rustls::pki_types::CertificateDer<'static>,
	_dir: tempfile::TempDir,
}

async fn serve() -> Server {
	use std::io::Write;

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
	let write = |name: &str, contents: String| {
		let path = dir.path().join(name);
		std::fs::File::create(&path)
			.and_then(|mut file| file.write_all(contents.as_bytes()))
			.expect("write pem file");
		path
	};

	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.cert = vec![write("server.pem", cert.pem())];
	config.listen.tls.key = vec![write(
		"server.key",
		pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
	)];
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

	Server {
		port,
		cert: cert.der().clone(),
		_dir: dir,
	}
}

/// Dial the server over raw QUIC with `alpn`, send an empty SETUP and a GROUP for an
/// unknown subscription, and return the code the server stopped the GROUP with.
async fn refused_code(server: &Server, alpn: &str) -> Option<driver::VarInt> {
	let _ = rind_rustls::default_provider().install_default();

	let mut roots = rustls::RootCertStore::empty();
	roots.add(server.cert.clone()).expect("root");
	let mut tls = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	tls.alpn_protocols = vec![alpn.as_bytes().to_vec()];

	let endpoint =
		driver::endpoint::Endpoint::new(Default::default(), std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
			.expect("endpoint");
	let conn = endpoint
		.connect(
			&driver::client::Config::new(Arc::new(tls)),
			([127, 0, 0, 1], server.port).into(),
			"localhost",
		)
		.expect("connect")
		.await
		.expect("handshake");

	// SETUP type, then a one-byte message holding zero parameters.
	let mut setup = conn.open_uni(Default::default()).await.expect("open");
	setup.write_all(&[0x01, 0x01, 0x00][..]).await.expect("write");
	setup.finish();

	// GROUP type, then a three-byte header: subscribe 7, sequence 0, frame start 0.
	let mut send = conn.open_uni(Default::default()).await.expect("open");
	send.write_all(&[0x00, 0x03, 0x07, 0x00, 0x00][..])
		.await
		.expect("write");

	kio::clock::timeout(Duration::from_secs(10), send.closed())
		.await
		.expect("the stream was not stopped")
		.expect("stopped")
}

#[tokio::test]
async fn a_refused_stream_code_is_not_mapped() {
	let server = serve().await;
	assert_eq!(refused_code(&server, "moq-lite-06").await, Some(CANCEL.into()));
}
