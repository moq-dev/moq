#[tokio::test]
async fn dual_stack_stream_listeners_accept_ipv4_peers() {
	kio::clock::host_time();
	let wildcard = "[::]:0".parse().unwrap();
	let mut config = super::Config::default();
	config.listen.tcp.bind = Some(wildcard);
	config.websocket = Some(crate::websocket::Listener::bind(wildcard).await.unwrap());
	let mut listener = config.init_streams().unwrap().listen().await.unwrap();
	let client = crate::connect::Config::default()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false);
	for (scheme, addr, transport) in [
		("tcp", listener.tcp_local_addr().unwrap(), crate::Transport::Tcp),
		(
			"ws",
			listener.websocket_local_addr().unwrap(),
			crate::Transport::WebSocket,
		),
	] {
		let url: url::Url = format!("{scheme}://127.0.0.1:{}/", addr.port()).parse().unwrap();
		let dial = async { client.connect(url).await.unwrap() };
		let accept = async {
			let request = listener.accept().await.unwrap();
			assert_eq!(
				request.link().remote.unwrap().ip().to_canonical(),
				std::net::Ipv4Addr::LOCALHOST
			);
			request.ok().await.unwrap()
		};
		let (connection, _session) = tokio::join!(dial, accept);
		assert_eq!(connection.live().unwrap().transport, transport);
	}
}

#[tokio::test]
async fn tcp_tls_exposes_its_certificate_without_quic() {
	let mut config = crate::listen::Config::default();
	config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tcp.tls = Some(true);
	config.tls.generate = vec!["localhost".into()];

	let server = config.init(Default::default()).unwrap();
	assert_eq!(server.certificates().fingerprints().len(), 1);
}

#[test]
fn mtls_unsupported_names_rust_fields_and_cli_flags() {
	assert_eq!(
		crate::Error::MtlsUnsupported.to_string(),
		"mTLS needs a QUIC listener (listen.bind / --listen) or a TLS TCP listener (listen.tcp.tls / --listen-tcp-tls); the plaintext TCP and Unix listeners never ask for a client certificate"
	);
}

/// The relay can finish its drain while close_streams is awaiting an accept loop.
#[cfg(unix)]
#[tokio::test]
async fn final_close_joins_streams_after_cancelled_close_streams() {
	use futures_util::FutureExt;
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

/// Stalled stream handshakes are bounded per source, leaving other sources served, and an
/// established session no longer counts.
///
/// Linux alone answers on all of `127.0.0.0/8`, which is where the second source comes from.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stalled_stream_handshakes_are_bounded_per_source() {
	use tokio::io::AsyncReadExt;
	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

	kio::clock::host_time();
	crate::crypto::install_default();
	for scheme in ["tcp", "tls", "ws"] {
		let mut config = super::Config::default();
		// A stalled handshake holds its place for the whole test.
		config.listen.timeout = Some(None.into());
		let loopback = "127.0.0.1:0".parse().unwrap();
		config.listen.tcp.bind = Some(loopback);
		if scheme == "tls" {
			config.listen.tcp.tls = Some(true);
			config.listen.tls.generate = vec!["localhost".into()];
		}
		config.websocket = Some(crate::websocket::Listener::bind(loopback).await.unwrap());
		let mut listener = config.init_streams().unwrap().listen().await.unwrap();
		let addr = match scheme {
			"ws" => listener.websocket_local_addr(),
			_ => listener.tcp_local_addr(),
		}
		.unwrap();
		let accepting = tokio::spawn(crate::runtime::boxed(async move {
			let mut sessions = Vec::new();
			loop {
				sessions.push(listener.accept().await.unwrap().ok().await.unwrap());
			}
		}));

		let stall = async || {
			let socket = tokio::net::TcpSocket::new_v4().unwrap();
			socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
			socket.connect(addr).await.unwrap()
		};
		let mut stalled = Vec::new();
		for _ in 0..32 {
			stalled.push(stall().await);
		}
		let mut shed = stall().await;
		let read = kio::clock::timeout(TIMEOUT, shed.read(&mut [0; 1])).await;
		let read = read.expect("a connection past the bound was left open");
		assert!(matches!(read, Ok(0) | Err(_)), "{scheme}: {read:?}");

		// More sessions than one source has places, all held.
		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		let client = config.init(Default::default()).unwrap().with_reconnect(false);
		let url: url::Url = format!("{scheme}://{addr}/").parse().unwrap();
		let mut sessions = Vec::new();
		for _ in 0..33 {
			let session = kio::clock::timeout(TIMEOUT, client.connect(url.clone())).await;
			sessions.push(session.expect("the dial timed out").expect("the dial failed"));
		}
		accepting.abort();
	}
}
