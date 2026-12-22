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

/// Established sessions leave the handshake backlog, on both runtimes that drive handshakes: were
/// one place per budget leaked, the third client would never get in.
#[test]
fn sessions_leave_the_quic_backlog() {
	kio::clock::host_time();
	let single = tokio::runtime::Builder::new_current_thread().enable_all().build();
	let multi = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(2)
		.enable_all()
		.build();
	for runtime in [single, multi] {
		runtime.unwrap().block_on(async {
			let config = crate::listen::Config {
				bind: Some("127.0.0.1:0".parse().unwrap()),
				tls: crate::tls::generated(),
				..Default::default()
			};
			let mut server = config.init(Default::default()).unwrap();
			server.quic.as_mut().unwrap().set_backlog(1);
			let addr = server.local_addr().unwrap();
			let fingerprint = server.certificates().fingerprints();
			let mut listener = server.listen().await.unwrap();

			let mut sessions = Vec::new();
			for _ in 0..3 {
				let mut config = crate::connect::Config {
					bind: Some("127.0.0.1:0".parse().unwrap()),
					..Default::default()
				};
				config.tls.fingerprint = fingerprint.clone();
				let client = config.init(Default::default()).unwrap();
				let url: url::Url = format!("moqt://{addr}/").parse().unwrap();
				let accept = async { listener.accept().await.unwrap().ok().await.unwrap() };
				let dial = async { client.connect(url).await.unwrap() };
				sessions.push(
					kio::clock::timeout(std::time::Duration::from_secs(10), async { tokio::join!(accept, dial) })
						.await
						.expect("an established session still holds the backlog"),
				);
			}
		});
	}
}
