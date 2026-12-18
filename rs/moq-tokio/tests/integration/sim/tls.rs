use moq_tokio::quic::driver;
use std::sync::Arc;

pub fn tls(alpn: &str) -> (driver::server::Config, driver::client::Config) {
	let _ = rind_rustls::default_provider().install_default();
	let rcgen::CertifiedKey { cert, signing_key } = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let key = rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into());
	let alpn = vec![alpn.as_bytes().to_vec()];

	let mut server = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(vec![cert.der().clone()], key)
		.unwrap();
	server.alpn_protocols = alpn.clone();

	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	let mut client = rustls::ClientConfig::builder_with_provider(moq_tokio::crypto::provider())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	client.alpn_protocols = alpn;

	(
		driver::server::Config::new(Arc::new(server)),
		driver::client::Config::new(Arc::new(client)),
	)
}
