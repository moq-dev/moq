#[tokio::test]
async fn tcp_tls_exposes_its_certificate_without_quic() {
	let mut config = crate::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tcp.tls = Some(true);
	config.tls.generate = vec!["localhost".into()];

	let server = config.init(Default::default()).unwrap();
	assert_eq!(server.certificates().fingerprints().len(), 1);
}

/// The relay can finish its drain while close_streams is awaiting an accept loop.
#[cfg(unix)]
#[tokio::test]
async fn final_close_joins_streams_after_cancelled_close_streams() {
	use futures::FutureExt;
	kio::clock::host_time();
	let dir = tempfile::tempdir_in("/tmp").unwrap();
	let path = dir.path().join("relay.sock");
	let mut config = crate::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.unix.bind = Some(path.clone());
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	assert!(listener.close_streams().now_or_never().is_none());
	listener.close().await;
	assert!(!path.exists(), "a detached accept loop still owns the socket");
}
