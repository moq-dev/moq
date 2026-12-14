#[tokio::test]
async fn tcp_tls_exposes_its_certificate_without_quic() {
	let mut config = crate::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tcp.tls = Some(true);
	config.tls.generate = vec!["localhost".into()];

	let server = config.init(Default::default()).unwrap();
	assert_eq!(server.certificates().fingerprints().len(), 1);
}
