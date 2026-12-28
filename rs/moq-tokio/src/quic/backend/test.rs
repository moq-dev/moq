use super::*;
use url::Url;

#[test]
fn only_an_unavailable_family_changes_the_default_client_bind() {
	let v6 = "[::]:0".parse().unwrap();
	let v4 = "0.0.0.0:0".parse().unwrap();
	for err in [
		std::io::Error::from(std::io::ErrorKind::AddrNotAvailable),
		std::io::Error::from(std::io::ErrorKind::Unsupported),
		#[cfg(unix)]
		std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT),
		#[cfg(unix)]
		std::io::Error::from_raw_os_error(libc::EPROTONOSUPPORT),
		#[cfg(windows)]
		std::io::Error::from_raw_os_error(windows_sys::Win32::Networking::WinSock::WSAEAFNOSUPPORT),
		#[cfg(windows)]
		std::io::Error::from_raw_os_error(windows_sys::Win32::Networking::WinSock::WSAEPROTONOSUPPORT),
	] {
		let mut first = Some(err);
		let (addr, socket) = client_bind(|addr| {
			if let Some(err) = first.take() {
				assert_eq!(addr, v6);
				return Err(err);
			}
			assert_eq!(addr, v4);
			crate::bind::udp(crate::bind::Udp::new(addr))
		})
		.unwrap();
		assert_eq!(addr, v4);
		assert!(socket.local_addr().unwrap().is_ipv4());
	}
	for kind in [std::io::ErrorKind::PermissionDenied, std::io::ErrorKind::AddrInUse] {
		let err = client_bind(|addr| {
			assert_eq!(addr, v6);
			Err(kind.into())
		})
		.unwrap_err();
		assert_eq!(err.kind(), kind);
	}
}

#[cfg(feature = "test-support")]
fn sim_server(
	network: &driver::sim::Network,
	addr: net::SocketAddr,
	pre_handshake: Option<crate::server::PreHandshake>,
) -> Server {
	sim_server_with(network, addr, pre_handshake, crate::tls::serve())
}

#[cfg(feature = "test-support")]
fn sim_server_with(
	network: &driver::sim::Network,
	addr: net::SocketAddr,
	pre_handshake: Option<crate::server::PreHandshake>,
	tls: crate::tls::Serve,
) -> Server {
	let config = listen::Config {
		bind: Some(listen::Bind::Addr(addr)),
		..Default::default()
	};
	Server::new(Options {
		config,
		routing: Default::default(),
		relay: crate::server::Relay {
			pre_handshake,
			..Default::default()
		},
		quic: crate::quic::Config::default().resolve(),
		alpns: moq_net::Versions::default().alpns(),
		member: None,
		tls,
		demux: Default::default(),
		sim: Some(network.host(addr.ip())),
	})
	.expect("sim server init")
}

/// A dialer pinning the certificates a server reports.
fn pinning(fingerprints: Vec<String>) -> crate::tls::Connect {
	crate::tls::trusting(crate::tls::Trust::fingerprints(fingerprints).unwrap())
}

#[cfg(feature = "test-support")]
fn sim_client(
	network: &driver::sim::Network,
	bind: net::SocketAddr,
	fingerprints: Vec<String>,
) -> (Client, rustls::ClientConfig) {
	let policy = pinning(fingerprints);
	let config = connect::Config {
		bind: Some(bind),
		..Default::default()
	};
	let tls = policy.build().expect("tls config");
	let client = Client::simulated(
		&config,
		&policy,
		&crate::quic::Config::default(),
		tls.crypto_provider().clone(),
		network.host(bind.ip()),
	)
	.expect("sim client init");
	(client, tls)
}

#[cfg(feature = "test-support")]
#[test]
fn pre_handshake_validates_unvalidated_and_admits_validated_sources() {
	const LATENCY: Duration = Duration::from_millis(50);
	const RTT: Duration = Duration::from_millis(100);

	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(1);
		let protected_addr: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
		let public_addr: net::SocketAddr = "10.0.0.1:443".parse().unwrap();
		let client_addr: net::SocketAddr = "10.0.0.2:4433".parse().unwrap();
		let public_client_addr: net::SocketAddr = "10.0.0.2:4434".parse().unwrap();

		let protected = sim_server(
			&network,
			protected_addr,
			Some(crate::server::PreHandshake {
				max_per_source: std::num::NonZeroUsize::new(1).unwrap(),
			}),
		);
		let public = sim_server(&network, public_addr, None);

		let path = driver::sim::Path {
			latency: LATENCY,
			link: driver::sim::Link::default(),
		};
		for (a, b) in [(client_addr, protected_addr), (public_client_addr, public_addr)] {
			network.path(a, b, |p| *p = path.clone());
			network.path(b, a, |p| *p = path.clone());
		}

		let alpns = moq_net::Versions::default().alpns();
		let offered: Vec<Vec<u8>> = alpns.iter().map(|a| a.as_bytes().to_vec()).collect();

		let protected_tls = pinning(protected.certificates().fingerprints());
		let mut protected_rustls = protected_tls.build().expect("protected tls");
		protected_rustls.alpn_protocols = offered.clone();
		let protected_cfg = driver::client::Config::new(Arc::new(protected_rustls));
		let client_ep = network
			.endpoint(client_addr, driver::endpoint::Config::default())
			.expect("client endpoint");

		// 1. An unvalidated source dialing the protected listener pays a Retry round-trip.
		let start = kio::clock::Instant::now();
		let dial1 = client_ep.connect(&protected_cfg, protected_addr, "localhost").unwrap();
		let accept1 = async {
			let (incoming, permit) = protected.accept_with_admission().await.expect("incoming");
			assert!(matches!(permit, PreHandshakePermit::Source(_)));
			let accepted = super::accept(incoming, alpns.clone(), protected.tls.clone()).await;
			drop(permit);
			accepted
		};
		let (_conn1, _srv1) = kio::clock::timeout(Duration::from_secs(5), async {
			tokio::try_join!(
				async { dial1.await.map_err(|e| Error::Establish(e.to_string())) },
				accept1
			)
		})
		.await
		.expect("unvalidated handshake timed out")
		.expect("unvalidated handshake failed");
		let unvalidated_elapsed = kio::clock::Instant::now() - start;

		// 2. The public listener does not require Retry, so a fresh source completes one RTT sooner.
		let public_tls = pinning(public.certificates().fingerprints());
		let mut public_rustls = public_tls.build().expect("public tls");
		public_rustls.alpn_protocols = offered;
		let public_cfg = driver::client::Config::new(Arc::new(public_rustls));
		let public_ep = network
			.endpoint(public_client_addr, driver::endpoint::Config::default())
			.expect("public client endpoint");

		let start = kio::clock::Instant::now();
		let dial_pub = public_ep.connect(&public_cfg, public_addr, "localhost").unwrap();
		let accept_pub = async {
			let (incoming, permit) = public.accept_with_admission().await.expect("public incoming");
			assert!(matches!(permit, PreHandshakePermit::Backlog(_)));
			super::accept(incoming, alpns.clone(), public.tls.clone()).await
		};
		let (_pub_conn, _pub_srv) = kio::clock::timeout(Duration::from_secs(5), async {
			tokio::try_join!(
				async { dial_pub.await.map_err(|e| Error::Establish(e.to_string())) },
				accept_pub
			)
		})
		.await
		.expect("public handshake timed out")
		.expect("public handshake failed");
		let public_elapsed = kio::clock::Instant::now() - start;

		assert!(
			unvalidated_elapsed.saturating_sub(public_elapsed) > RTT / 2,
			"protected listener should add a Retry RTT (unvalidated={unvalidated_elapsed:?}, public={public_elapsed:?})"
		);

		// 3. Once the server's NEW_TOKEN reaches the client's TokenMemoryCache, a subsequent
		// dial from the same validated address skips Retry.
		kio::clock::sleep(RTT).await;
		let start = kio::clock::Instant::now();
		let dial2 = client_ep.connect(&protected_cfg, protected_addr, "localhost").unwrap();
		let accept2 = async {
			let (incoming, permit) = protected.accept_with_admission().await.expect("validated incoming");
			assert!(matches!(permit, PreHandshakePermit::Source(_)));
			let accepted = super::accept(incoming, alpns.clone(), protected.tls.clone()).await;
			drop(permit);
			accepted
		};
		let (_conn2, _srv2) = kio::clock::timeout(Duration::from_secs(5), async {
			tokio::try_join!(
				async { dial2.await.map_err(|e| Error::Establish(e.to_string())) },
				accept2
			)
		})
		.await
		.expect("validated handshake timed out")
		.expect("validated handshake failed");
		let validated_elapsed = kio::clock::Instant::now() - start;

		assert!(
			unvalidated_elapsed.saturating_sub(validated_elapsed) > RTT / 2,
			"validated source should skip Retry (unvalidated={unvalidated_elapsed:?}, validated={validated_elapsed:?})"
		);

		protected.shutdown().await;
		public.shutdown().await;
	});
}

#[cfg(feature = "test-support")]
#[test]
fn pre_handshake_saturation_refuses_source_without_blocking_peers_sessions_dials_or_public_listener() {
	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(2);
		let protected_addr: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
		let public_addr: net::SocketAddr = "10.0.0.1:443".parse().unwrap();
		let remote_addr: net::SocketAddr = "10.0.0.3:4443".parse().unwrap();
		let source_a: net::IpAddr = "10.0.0.2".parse().unwrap();
		let source_b: net::IpAddr = "10.0.0.4".parse().unwrap();

		let protected = sim_server(
			&network,
			protected_addr,
			Some(crate::server::PreHandshake {
				max_per_source: std::num::NonZeroUsize::new(1).unwrap(),
			}),
		);
		let public = sim_server(&network, public_addr, None);
		let remote = sim_server(&network, remote_addr, None);

		let alpns = moq_net::Versions::default().alpns();
		let protected_url: Url = format!("moqt://{protected_addr}/.cluster/test").parse().unwrap();
		let public_url: Url = format!("moqt://{public_addr}/public").parse().unwrap();
		let remote_url: Url = format!("moqt://{remote_addr}/remote").parse().unwrap();

		// 1. Establish an existing session from source A before saturation.
		let (client_a0, tls_a0) = sim_client(
			&network,
			net::SocketAddr::new(source_a, 0),
			protected.certificates().fingerprints(),
		);
		let (existing_client, existing_server) = kio::clock::timeout(Duration::from_secs(5), async {
			let dial = client_a0.connect(&tls_a0, protected_url.clone().into(), &alpns, None, Default::default());
			let accept = async {
				let (incoming, permit) = protected.accept_with_admission().await.expect("existing incoming");
				let accepted = super::accept(incoming, alpns.clone(), protected.tls.clone()).await;
				drop(permit);
				accepted
			};
			tokio::try_join!(dial, accept)
		})
		.await
		.expect("existing session timed out")
		.expect("existing session failed");

		// 2. Saturate source A's pre-handshake budget (max_per_source = 1) by holding an admitted
		// incoming attempt before its TLS handshake completes.
		let (client_a1, tls_a1) = sim_client(
			&network,
			net::SocketAddr::new(source_a, 0),
			protected.certificates().fingerprints(),
		);
		let alpns_a1 = alpns.clone();
		let url_a1 = protected_url.clone();
		let _in_flight_a1 = kio::clock::sim::spawn(async move {
			let _ = client_a1
				.connect(&tls_a1, url_a1.into(), &alpns_a1, None, Default::default())
				.await;
		});
		let (held_incoming, held_permit) =
			kio::clock::timeout(Duration::from_secs(5), protected.accept_with_admission())
				.await
				.expect("saturating dial timed out")
				.expect("saturating incoming");
		assert!(matches!(held_permit, PreHandshakePermit::Source(_)));

		// 3a. While source A's slot is held, another dial from source A is refused.
		let (client_a2, tls_a2) = sim_client(
			&network,
			net::SocketAddr::new(source_a, 0),
			protected.certificates().fingerprints(),
		);
		let res_a2 = kio::clock::timeout(Duration::from_secs(5), async {
			let dial = client_a2.connect(&tls_a2, protected_url.clone().into(), &alpns, None, Default::default());
			let accept = protected.accept_with_admission();
			tokio::select! {
				res = dial => res,
				admitted = accept => panic!("saturated source A must not be admitted: {}", admitted.is_some()),
			}
		})
		.await
		.expect("saturated dial timed out");
		assert!(res_a2.is_err(), "saturated source A's excess dial must be refused");

		// 3b. Still while source A's slot is held, a second peer (source B) connects independently.
		let (client_b, tls_b) = sim_client(
			&network,
			net::SocketAddr::new(source_b, 0),
			protected.certificates().fingerprints(),
		);
		kio::clock::timeout(Duration::from_secs(5), async {
			let dial = client_b.connect(&tls_b, protected_url.clone().into(), &alpns, None, Default::default());
			let accept = async {
				let (incoming, permit) = protected.accept_with_admission().await.expect("second peer incoming");
				assert_eq!(incoming.remote_address().ip(), source_b);
				assert!(matches!(permit, PreHandshakePermit::Source(_)));
				let accepted = super::accept(incoming, alpns.clone(), protected.tls.clone()).await;
				drop(permit);
				accepted
			};
			tokio::try_join!(dial, accept)
		})
		.await
		.expect("second peer dial timed out")
		.expect("independent second peer must connect");

		// 4. The public listener remains unaffected even for saturated source A.
		let (client_pub, tls_pub) = sim_client(
			&network,
			net::SocketAddr::new(source_a, 0),
			public.certificates().fingerprints(),
		);
		kio::clock::timeout(Duration::from_secs(5), async {
			let dial = client_pub.connect(&tls_pub, public_url.into(), &alpns, None, Default::default());
			let accept = async {
				let (incoming, permit) = public.accept_with_admission().await.expect("public incoming");
				assert!(matches!(permit, PreHandshakePermit::Backlog(_)));
				super::accept(incoming, alpns.clone(), public.tls.clone()).await
			};
			tokio::try_join!(dial, accept)
		})
		.await
		.expect("public dial timed out")
		.expect("public listener must remain independent");

		// 5. Outbound dials from the server's host remain independent.
		let (outbound, outbound_tls) = sim_client(
			&network,
			net::SocketAddr::new(protected_addr.ip(), 0),
			remote.certificates().fingerprints(),
		);
		kio::clock::timeout(Duration::from_secs(5), async {
			let dial = outbound.connect(&outbound_tls, remote_url.into(), &alpns, None, Default::default());
			let accept = async {
				let (incoming, _) = remote.accept_with_admission().await.expect("remote incoming");
				super::accept(incoming, alpns.clone(), remote.tls.clone()).await
			};
			tokio::try_join!(dial, accept)
		})
		.await
		.expect("outbound dial timed out")
		.expect("outbound dial must remain independent");

		// 6. Existing established sessions remain independent.
		let send = async {
			let mut stream = existing_client
				.session
				.open_uni(Default::default())
				.await
				.expect("open uni");
			stream.write_all(&b"still-open"[..]).await.expect("write");
			let _finished = stream.finish();
		};
		let recv = async {
			let mut stream = existing_server.session.accept_uni().await.expect("accept uni");
			let data = stream.read_to_end(64).await.expect("read");
			assert_eq!(data, b"still-open");
		};
		kio::clock::timeout(Duration::from_secs(5), async { tokio::join!(send, recv) })
			.await
			.expect("existing session traffic timed out");

		// 7. Releasing source A's held pre-handshake permit allows source A to connect again.
		drop(held_incoming);
		drop(held_permit);
		let (client_a3, tls_a3) = sim_client(
			&network,
			net::SocketAddr::new(source_a, 0),
			protected.certificates().fingerprints(),
		);
		kio::clock::timeout(Duration::from_secs(5), async {
			let dial = client_a3.connect(&tls_a3, protected_url.into(), &alpns, None, Default::default());
			let accept = async {
				let (incoming, permit) = protected.accept_with_admission().await.expect("post-release incoming");
				assert!(matches!(permit, PreHandshakePermit::Source(_)));
				let accepted = super::accept(incoming, alpns.clone(), protected.tls.clone()).await;
				drop(permit);
				accepted
			};
			tokio::try_join!(dial, accept)
		})
		.await
		.expect("post-release dial timed out")
		.expect("source A must connect once its slot is released");

		protected.shutdown().await;
		public.shutdown().await;
		remote.shutdown().await;
	});
}

/// Dial `server` from `source` in the background, over a path with `latency` each way.
///
/// Resolves to how long the handshake took, once it completes.
#[cfg(feature = "test-support")]
fn sim_dial(
	network: &driver::sim::Network,
	server: &Server,
	source: net::SocketAddr,
	latency: Duration,
) -> impl std::future::Future<Output = Result<Duration>> + use<> {
	let addr = server.local_addr();
	for (from, to) in [(source, addr), (addr, source)] {
		network.path(from, to, |path| path.latency = latency);
	}
	let (client, tls) = sim_client(network, source, server.certificates().fingerprints());
	let url: Url = format!("moqt://{addr}/public").parse().unwrap();
	let dial = kio::clock::sim::spawn(async move {
		let start = kio::clock::Instant::now();
		let alpns = moq_net::Versions::default().alpns();
		client
			.connect(&tls, url.into(), &alpns, None, Default::default())
			.await?;
		Ok(kio::clock::Instant::now() - start)
	});
	async move { dial.await.expect("dial task") }
}

/// Unproven peers fill only their own budget: past it a client pays a Retry and lands in the
/// validated one, which is bounded too.
#[cfg(feature = "test-support")]
#[test]
fn public_backlog_sends_retry_only_once_full() {
	const LATENCY: Duration = Duration::from_millis(50);
	const RTT: Duration = Duration::from_millis(100);
	const LIMIT: Duration = Duration::from_secs(5);

	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(3);
		let mut server = sim_server(&network, "10.0.0.1:443".parse().unwrap(), None);
		server.set_backlog(1);
		let alpns = moq_net::Versions::default().alpns();
		let dial = |source: &str| sim_dial(&network, &server, source.parse().unwrap(), LATENCY);
		let admit = || async {
			kio::clock::timeout(LIMIT, server.accept_with_admission())
				.await
				.expect("nothing was admitted")
				.expect("listener closed")
		};

		// 1. Under the bound, a client is admitted on its first Initial.
		let dialed = dial("10.0.0.2:1000");
		let (incoming, permit) = admit().await;
		assert!(!incoming.address_validated(), "a Retry was sent under the bound");
		let _first = super::accept(incoming, alpns.clone(), server.tls.clone())
			.await
			.expect("first handshake");
		drop(permit);
		let direct = dialed.await.expect("first dial");

		// 2. A handshake that never proves its address holds the unvalidated budget.
		let _stalled = dial("10.0.0.3:1000");
		let _unvalidated = admit().await;

		// 3. The next client is asked for its address, and then admitted.
		let dialed = dial("10.0.0.4:1000");
		let (incoming, permit) = admit().await;
		assert!(incoming.address_validated(), "admitted without proving its address");
		let _second = super::accept(incoming, alpns.clone(), server.tls.clone())
			.await
			.expect("handshake after a Retry");
		drop(permit);
		let retried = dialed.await.expect("dial after a Retry");
		assert!(
			retried.saturating_sub(direct) > RTT / 2,
			"a Retry costs a round trip (direct={direct:?}, retried={retried:?})"
		);

		// 4. A stalled validated handshake fills the other budget, so nothing more is admitted.
		let _stalled = dial("10.0.0.5:1000");
		let validated = admit().await;
		assert!(validated.0.address_validated());
		let dialed = dial("10.0.0.6:1000");
		assert!(
			kio::clock::timeout(LIMIT, server.accept_with_admission())
				.await
				.is_err(),
			"both budgets are full"
		);

		// 5. The dropped client retransmits, and lands once a handshake ends.
		drop(validated);
		let (incoming, _permit) = admit().await;
		assert_eq!(incoming.remote_address(), "10.0.0.6:1000".parse().unwrap());
		let _third = super::accept(incoming, alpns.clone(), server.tls.clone())
			.await
			.expect("handshake once a slot is free");
		dialed.await.expect("dial once a slot is free");

		server.shutdown().await;
	});
}

/// A flood of attempts over the bound yields to the rest of the accept loop before it is drained.
#[cfg(feature = "test-support")]
#[test]
fn rejected_attempts_yield_to_the_accept_loop() {
	use futures_util::FutureExt;

	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(4);
		let mut server = sim_server(&network, "10.0.0.1:443".parse().unwrap(), None);
		server.set_backlog(0);

		let tls = pinning(server.certificates().fingerprints());
		let config = driver::client::Config::new(Arc::new(tls.build().expect("tls config")));
		let client = network
			.endpoint("10.0.0.2:1000".parse().unwrap(), driver::endpoint::Config::default())
			.expect("client endpoint");
		let _dials: Vec<_> = (0..100)
			.map(|_| client.connect(&config, server.local_addr(), "localhost").unwrap())
			.collect();
		kio::clock::sleep(Duration::from_millis(500)).await;

		assert!(server.accept_with_admission().now_or_never().is_none());
		assert!(
			server.quic.wait_queued().now_or_never().is_some(),
			"one poll drained the whole flood"
		);
	});
}

#[tokio::test]
async fn pinned_ipv6_connection() {
	pinned_connection("[::1]:0", None).await;
}

#[tokio::test]
async fn pinned_ipv4_connection() {
	pinned_connection("127.0.0.1:0", None).await;
}

#[tokio::test]
async fn pinned_ipv6_connection_with_host_override() {
	pinned_connection("[::1]:0", Some("localhost")).await;
}

/// The certificate fetch goes out without a process-default crypto provider installed,
/// even when reqwest is built with rustls but no provider.
#[cfg(feature = "http-cert")]
#[tokio::test]
async fn http_dial_needs_no_installed_provider() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(crate::runtime::boxed(async move {
		let (mut socket, _) = listener.accept().await.unwrap();
		let mut buf = [0; 1024];
		let _ = socket.read(&mut buf).await;
		let _ = socket
			.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
			.await;
	}));

	let config = connect::Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		..Default::default()
	};
	let policy = crate::tls::Connect::default();
	let tls = policy.build().expect("tls config");
	let client = Client::new(
		&config,
		&policy,
		&crate::quic::Config::default(),
		tls.crypto_provider().clone(),
	)
	.expect("client init");
	let url: Url = format!("http://127.0.0.1:{port}/").parse().unwrap();
	let alpns = moq_net::Versions::default().alpns();
	let result = kio::clock::timeout(
		Duration::from_secs(5),
		client.connect(&tls, url.into(), &alpns, None, Default::default()),
	)
	.await
	.expect("dial timed out");
	assert!(
		matches!(&result, Err(Error::FingerprintStatus(404))),
		"the fetch should reach the server"
	);
	let error = match result {
		Err(error) => error,
		Ok(_) => panic!("the fetch should fail on the 404 response"),
	};
	assert_eq!(
		error.to_string(),
		"the http:// certificate fingerprint endpoint (/certificate.sha256) for local TLS pinning returned status 404; moq-relay serves this endpoint, while standalone QUIC servers use https:// or moql:// with tls.fingerprint or tls.root"
	);
}

/// A default-off build fails before dialing when HTTP certificate bootstrap is requested.
#[cfg(not(feature = "http-cert"))]
#[tokio::test]
async fn http_dial_reports_disabled_http_cert() {
	let config = connect::Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		..Default::default()
	};
	let policy = crate::tls::Connect::default();
	let tls = policy.build().expect("tls config");
	let client = Client::new(
		&config,
		&policy,
		&crate::quic::Config::default(),
		tls.crypto_provider().clone(),
	)
	.expect("client init");
	let url: Url = "http://127.0.0.1:1/".parse().unwrap();
	let alpns = moq_net::Versions::default().alpns();
	let error = match client.connect(&tls, url.into(), &alpns, None, Default::default()).await {
		Err(error) => error,
		Ok(_) => panic!("disabled HTTP certificate bootstrap must fail"),
	};
	assert!(
		matches!(&error, Error::FetchFingerprint(message) if message.contains("http-cert") && message.contains("disabled")),
		"{error}"
	);
}

#[test]
fn fingerprint_fetch_error_explains_http_bootstrap() {
	let error = Error::FetchFingerprint("connection refused".into());
	assert_eq!(
		error.to_string(),
		"failed to fetch the http:// certificate fingerprint endpoint (/certificate.sha256) for local TLS pinning: connection refused; moq-relay serves this endpoint, while standalone QUIC servers use https:// or moql:// with tls.fingerprint or tls.root"
	);
}

/// Serve `reply` to one request, and return the URL to fetch it from.
#[cfg(feature = "http-cert")]
async fn serve_once(host: &str, reply: Vec<u8>) -> Url {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(crate::runtime::boxed(async move {
		let (mut socket, _) = listener.accept().await.unwrap();
		let mut buf = [0; 1024];
		let _ = socket.read(&mut buf).await;
		let _ = socket.write_all(&reply).await;
		// Held open, so a client reading past its bound waits here instead of seeing the end.
		let _ = socket.read(&mut buf).await;
	}));
	format!("http://{host}:{port}/certificate.sha256").parse().unwrap()
}

#[cfg(feature = "http-cert")]
fn http_reply(status: &str, headers: &str, body: &str) -> Vec<u8> {
	format!(
		"HTTP/1.1 {status}\r\n{headers}content-length: {}\r\n\r\n{body}",
		body.len()
	)
	.into_bytes()
}

#[tokio::test]
#[cfg(feature = "http-cert")]
async fn fingerprint_fetch_reads_at_most_a_fingerprint() {
	crate::crypto::install_default();
	let hex = "ab".repeat(32);

	for body in [hex.clone(), format!("{hex}\n"), format!("{hex}\r\n")] {
		for host in ["127.0.0.1", "localhost"] {
			let url = serve_once(host, http_reply("200 OK", "", &body)).await;
			assert_eq!(fetch_fingerprint(url).await.unwrap(), [0xab; 32]);
		}
	}

	// Trailing whitespace would still parse, so only the bound refuses it.
	let url = serve_once("127.0.0.1", http_reply("200 OK", "", &format!("{hex}\r\n "))).await;
	let err = fetch_fingerprint(url).await.unwrap_err();
	assert!(
		matches!(&err, Error::InvalidFingerprint(message) if message.contains("longer")),
		"{err}"
	);

	// A body with no declared length that never ends is refused as it arrives.
	let reply = format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{hex}{hex}").into_bytes();
	let err = fetch_fingerprint(serve_once("127.0.0.1", reply).await)
		.await
		.unwrap_err();
	assert!(
		matches!(&err, Error::InvalidFingerprint(message) if message.contains("longer")),
		"{err}"
	);
}

#[tokio::test]
#[cfg(feature = "http-cert")]
async fn fingerprint_fetch_refuses_redirects() {
	crate::crypto::install_default();
	let hex = "ab".repeat(32);
	let target = serve_once("127.0.0.1", http_reply("200 OK", "", &hex)).await;
	// A valid fingerprint in the redirect itself is not accepted either.
	let url = serve_once(
		"127.0.0.1",
		http_reply("302 Found", &format!("location: {target}\r\n"), &hex),
	)
	.await;
	assert!(matches!(
		fetch_fingerprint(url).await,
		Err(Error::FingerprintStatus(302))
	));
}

/// The pin comes from the host being dialed, not from whatever `HTTP_PROXY` names.
#[test]
#[cfg(feature = "http-cert")]
fn fingerprint_fetch_skips_proxies() {
	// Port 0 never accepts, so a proxied fetch fails.
	let env = test_env::Env::without(&["NO_PROXY", "no_proxy", "REQUEST_METHOD"])
		.set("HTTP_PROXY", "http://127.0.0.1:0")
		.set("http_proxy", "http://127.0.0.1:0");
	if !env.isolate() {
		return;
	}
	crate::crypto::install_default();
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	runtime.block_on(async {
		let url = serve_once("127.0.0.1", http_reply("200 OK", "", &"ab".repeat(32))).await;
		assert_eq!(fetch_fingerprint(url).await.unwrap(), [0xab; 32]);
	});
}

/// QUIC and the WebRTC media path share the listening port: a QUIC session
/// connects while a WebRTC peer's ICE check, DTLS, and RTP reach the feed and
/// its reply leaves from the same port, and a public STUN query is dropped.
/// The feed lives as long as the listener, without a clone of its demux kept.
#[tokio::test]
async fn one_port_serves_quic_and_webrtc() {
	let demux = crate::quic::demux::Demux::default();
	let feed = demux.webrtc();
	let counters = demux.counters().clone();
	let quic = crate::quic::Config::default();
	let config = listen::Config {
		bind: Some("[::]:0".parse().unwrap()),
		..Default::default()
	};
	let tls = crate::tls::serve();
	let server = Server::new(Options {
		config,
		routing: Default::default(),
		relay: Default::default(),
		quic: quic.resolve(),
		alpns: moq_net::Versions::default().alpns(),
		member: None,
		tls,
		demux,
		#[cfg(feature = "test-support")]
		sim: None,
	})
	.expect("server init");
	let port = server.local_addr().port();
	let addr = net::SocketAddr::from((net::Ipv4Addr::LOCALHOST, port));

	// Connected, so stray loopback traffic from parallel tests can't reach the peer.
	let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	peer.connect(addr).await.unwrap();
	let check: &[u8] = &[
		0x00, 0x01, 0x00, 0x08, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0x00, 0x06, 0x00, 0x03,
		b'a', b':', b'b', 0,
	];
	let query = &check[..20];
	let query = [&[0x00, 0x01, 0x00, 0x00][..], &query[4..]].concat();
	let sent: [&[u8]; 3] = [check, &[0x16, 0xfe, 0xfd, 1], &[0x80, 0x00, 0, 1]];
	peer.send(&query).await.unwrap();
	for datagram in sent {
		peer.send(datagram).await.unwrap();
	}

	let policy = pinning(server.certificates().fingerprints());
	let config = connect::Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		..Default::default()
	};
	let tls = policy.build().expect("tls config");
	let client = Client::new(&config, &policy, &quic, tls.crypto_provider().clone()).expect("client init");
	let url: Url = format!("moqt://localhost:{port}/test").parse().unwrap();
	let alpns = moq_net::Versions::default().alpns();
	let dial = client.connect(&tls, url.into(), &alpns, None, Default::default());
	let accept = async {
		let incoming = server.accept().await.expect("incoming connection");
		super::accept(incoming, alpns.clone(), server.tls.clone()).await
	};
	let webrtc = async {
		let mut received = Vec::new();
		for _ in sent {
			let datagram = feed.recv().await.expect("feed open");
			assert_eq!(datagram.remote, peer.local_addr().unwrap());
			received.push(datagram.data.to_vec());
		}
		feed.send(&kuic_sock::udp::Transmit::new(peer.local_addr().unwrap(), b"reply"))
			.await
			.unwrap();
		let mut buf = [0; 16];
		let (len, from) = peer.recv_from(&mut buf).await.unwrap();
		(received, buf[..len].to_vec(), from.port())
	};
	let (session, received) = kio::clock::timeout(Duration::from_secs(5), async {
		let (session, received) = tokio::join!(async { tokio::try_join!(dial, accept) }, webrtc);
		(session, received)
	})
	.await
	.expect("timed out");
	session.expect("QUIC beside WebRTC");

	let (received, reply, from) = received;
	assert_eq!(received, sent.map(<[u8]>::to_vec));
	assert_eq!(reply, b"reply");
	assert_eq!(from, port);
	assert_eq!(counters.get(crate::quic::demux::Discard::Stun), 1);

	server.shutdown().await;
	let end = kio::clock::timeout(Duration::from_secs(5), feed.recv()).await;
	assert!(end.expect("the feed outlived the listener").is_none());
}

async fn pinned_connection(bind: &str, host_name: Option<&str>) {
	let quic = crate::quic::Config::default();
	let config = listen::Config {
		bind: Some(bind.parse().unwrap()),
		..Default::default()
	};
	let tls = crate::tls::serve();
	let server = Server::new(Options {
		config,
		routing: Default::default(),
		relay: crate::server::Relay {
			pre_handshake: Some(crate::server::PreHandshake {
				max_per_source: std::num::NonZeroUsize::new(4).unwrap(),
			}),
			..Default::default()
		},
		quic: quic.resolve(),
		alpns: moq_net::Versions::default().alpns(),
		member: None,
		tls,
		demux: Default::default(),
		#[cfg(feature = "test-support")]
		sim: None,
	})
	.expect("server init");
	let addr = server.local_addr();
	let mut policy = pinning(server.certificates().fingerprints());
	policy.host_name = host_name.map(str::to_owned);
	let config = connect::Config {
		bind: Some(bind.parse().unwrap()),
		..Default::default()
	};
	let tls = policy.build().expect("tls config");
	let client = Client::new(&config, &policy, &quic, tls.crypto_provider().clone()).expect("client init");
	let url: Url = format!("moqt://{addr}/.cluster/test").parse().unwrap();
	let alpns = moq_net::Versions::default().alpns();
	let dial = client.connect(&tls, url.into(), &alpns, None, Default::default());
	let accept = async {
		let (incoming, _permit) = server.accept_with_admission().await.expect("incoming connection");
		super::accept(incoming, alpns.clone(), server.tls.clone()).await
	};
	let result = kio::clock::timeout(Duration::from_secs(5), async { tokio::try_join!(dial, accept) })
		.await
		.expect("handshake timed out");
	let (_client, _server) = result.expect("pinned connection failed");
}

/// Every window reaches the transport config, and unset windows get our defaults instead
/// of kuic's.
#[test]
fn transport_writes_each_window() {
	let quic = crate::quic::Config {
		receive_window: Some(128 << 20),
		stream_receive_window: Some(8 << 20),
		send_window: Some(32 << 20),
		..Default::default()
	};
	let limits = transport(&quic.resolve(), "client").unwrap().limits;
	assert_eq!(limits.receive_window.unwrap().get(), 128 << 20);
	assert_eq!(limits.stream_receive_window.unwrap().get(), 8 << 20);
	assert_eq!(limits.send_window.unwrap().get(), 32 << 20);

	let limits = transport(&crate::quic::Config::default().resolve(), "client")
		.unwrap()
		.limits;
	assert_eq!(
		limits.receive_window.unwrap().get(),
		crate::quic::DEFAULT_RECEIVE_WINDOW
	);
	assert_eq!(
		limits.stream_receive_window.unwrap().get(),
		crate::quic::DEFAULT_STREAM_RECEIVE_WINDOW
	);
	assert_eq!(limits.send_window.unwrap().get(), crate::quic::DEFAULT_SEND_WINDOW);
}

/// Each algorithm builds the controller it is named after.
#[test]
fn each_algorithm_builds_its_controller() {
	use crate::quic::CongestionControl;

	let init = kongest::Init::new(kio::clock::Instant::now(), 1200, std::time::Duration::from_millis(333));
	let build = |algorithm: CongestionControl| {
		let factory: Arc<dyn kongest::Factory + Send + Sync> = algorithm.into();
		factory.build(init)
	};

	let cubic = build(CongestionControl::Cubic);
	assert!(cubic.metrics().ssthresh.is_some());
	assert!(!cubic.probes());

	let kbr = build(CongestionControl::Kbr);
	assert!(kbr.probes());
	assert!(kbr.metrics().pacing_rate.is_some());

	let bbr = build(CongestionControl::Bbr);
	assert!(bbr.probes());
	assert!(bbr.metrics().pacing_rate.is_some());

	let unlimited = build(CongestionControl::Unlimited);
	assert_eq!(unlimited.window(), u64::MAX);
	assert!(!unlimited.probes());

	for key in ["kbr", "bbr", "cubic", "unlimited"] {
		assert_eq!(build(key.parse().unwrap()).name(), key);
	}
}

/// What each end of a live loopback connection reports of its congestion controller.
struct Live {
	client: Controller,
	server: Controller,
}

/// Whether a connection offers moq-net a probe target, which only a controller that probes
/// for bandwidth does, and its congestion window.
struct Controller {
	probe: bool,
	cwnd: u64,
}

impl Controller {
	fn of(conn: &crate::quic::driver::connection::Connection) -> Self {
		Self {
			probe: conn.probe().is_some(),
			cwnd: conn.stats().path.cwnd,
		}
	}
}

/// Dials a loopback server with `quic` on both ends.
async fn live(quic: crate::quic::Config) -> Live {
	let server_config = listen::Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		..Default::default()
	};

	let tls = crate::tls::serve();
	let server = Server::new(Options {
		config: server_config,
		routing: Default::default(),
		relay: Default::default(),
		quic: quic.resolve(),
		alpns: moq_net::Versions::default().alpns(),
		member: None,
		tls,
		demux: Default::default(),
		#[cfg(feature = "test-support")]
		sim: None,
	})
	.expect("server init");
	let addr = server.local_addr();

	let accepted = tokio::spawn(crate::runtime::boxed(async move {
		let incoming = server.accept().await.expect("no incoming connection");
		let conn = incoming.accept().expect("accept").await.expect("handshake");
		Controller::of(&conn)
	}));

	let policy = crate::tls::trusting(crate::tls::Trust::Insecure);
	let client_config = connect::Config {
		bind: Some("127.0.0.1:0".parse().unwrap()),
		..Default::default()
	};

	let tls = policy.build().expect("tls config");
	let client = Client::new(&client_config, &policy, &quic, tls.crypto_provider().clone()).expect("client init");
	// Dial the loopback IP directly so the system resolver is never involved.
	let url: Url = format!("moqt://127.0.0.1:{}", addr.port()).parse().unwrap();

	// Bound the whole connect + accept flow so a handshake regression fails fast
	// instead of stalling CI.
	kio::clock::timeout(Duration::from_secs(5), async move {
		let session = client
			.connect(
				&tls,
				url.into(),
				&moq_net::Versions::default().alpns(),
				None,
				Default::default(),
			)
			.await
			.expect("connect failed")
			.session;
		Live {
			client: Controller::of(session.connection()),
			server: accepted.await.expect("server task panicked"),
		}
	})
	.await
	.expect("test timed out")
}

/// Loopback regression test: with the knob unset, live QUIC connections must run
/// BBRv3 on both ends, which can probe.
#[tokio::test]
async fn default_reaches_the_live_connection() {
	// The knob left unset, the way a binary that never mentions it runs.
	let live = live(crate::quic::Config::default()).await;
	// BBRv3 can probe, so moq-net gets a target to write.
	assert!(live.client.probe, "client controller cannot probe");
	assert!(live.server.probe, "server controller cannot probe");
}

/// Loopback test: a configured `cubic` runs both ends' live connections. CUBIC cannot probe,
/// which BBRv3 can, and has a bounded window, which the unlimited controller does not.
#[tokio::test]
async fn cubic_reaches_the_live_connection() {
	let quic = crate::quic::Config {
		congestion_control: Some(crate::quic::CongestionControl::Cubic),
		..Default::default()
	};
	let live = live(quic).await;
	for (end, controller) in [("client", live.client), ("server", live.server)] {
		assert!(!controller.probe, "{end} is not running CUBIC");
		assert!(controller.cwnd < u64::MAX, "{end} is not running CUBIC");
	}
}

/// Loopback test: an application's own controller, written against kongest's public API
/// alone, runs both ends' live connections. Its factory counts its builds, and its fixed
/// window, which no built-in controller starts at, shows up in each end's stats.
#[tokio::test]
async fn custom_reaches_the_live_connection() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	const WINDOW: u64 = 123_457;

	#[derive(Clone)]
	struct Fixed;

	impl kongest::Controller for Fixed {
		fn on_sent(&mut self, _: kongest::Sent, _: &mut kongest::Packet) {}
		fn on_ack(&mut self, _: kongest::Ack<'_>, _: &mut kongest::Delivery) {}
		fn on_loss(&mut self, _: kongest::Loss<'_>, _: &kongest::Delivery) {}
		fn on_ce(&mut self, _: kongest::Ce) {}
		fn on_mtu_update(&mut self, _: u16) {}
		fn window(&self) -> u64 {
			WINDOW
		}
		fn pace(&mut self, _: kongest::Instant, _: u64) -> Option<kongest::Instant> {
			None
		}
		fn clone_box(&self) -> Box<dyn kongest::Controller> {
			Box::new(self.clone())
		}
	}

	#[derive(Default)]
	struct Counting(AtomicUsize);

	impl kongest::Factory for Counting {
		fn build(self: Arc<Self>, _: kongest::Init) -> Box<dyn kongest::Controller> {
			self.0.fetch_add(1, Ordering::Relaxed);
			Box::new(Fixed)
		}
	}

	let factory = Arc::new(Counting::default());
	let quic = crate::quic::Config {
		congestion_control: Some(crate::quic::CongestionControl::Custom(factory.clone())),
		..Default::default()
	};
	let live = live(quic).await;
	for (end, controller) in [("client", live.client), ("server", live.server)] {
		assert_eq!(controller.cwnd, WINDOW, "{end} is not running the custom controller");
	}
	let builds = factory.0.load(Ordering::Relaxed);
	assert!(builds >= 2, "at least one build per end's path, got {builds}");
}

/// The peers file skips this server's own entry, so every server can share it, and refuses
/// the whole file for one entry this server could not forward to.
#[cfg(feature = "toml")]
#[test]
fn peers_file_is_shared_and_refused_whole() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("peers.toml");
	let own: ServerId = "01".parse().unwrap();
	let bind: net::SocketAddr = "10.0.0.1:4443".parse().unwrap();
	let read = |body: &str| {
		std::fs::write(&path, body).unwrap();
		read_peers(&path, &own, bind)
	};

	let map = read("\"01\" = \"10.0.0.1:4443\"\n\"02\" = \"10.0.0.2:4443\"\n").unwrap();
	let expected: std::collections::HashMap<Box<[u8]>, net::SocketAddr> =
		[(Box::from(&[2u8][..]), "10.0.0.2:4443".parse().unwrap())].into();
	assert_eq!(map.peers(), &expected);

	for (body, needle) in [
		("\"0203\" = \"10.0.0.2:4443\"\n", "not 1 bytes"),
		("\"02\" = \"[2001:db8::2]:4443\"\n", "cannot forward to"),
		("\"02\" = \"0.0.0.0:4443\"\n", "cannot forward to"),
		("\"zz\" = \"10.0.0.2:4443\"\n", "Invalid character"),
	] {
		let err = read(body).expect_err(body).to_string();
		assert!(err.contains(needle), "{body}: {err}");
	}
}

/// The certificate reported is the one the client was served, though it asks for its session only
/// after the server moved on to another.
#[cfg(feature = "test-support")]
#[test]
fn a_reload_before_the_request_keeps_the_certificate_served() {
	kio::clock::sim::run(async {
		let dir = tempfile::tempdir().unwrap();
		let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
		let write = |serial: u64| {
			let signing = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
			let mut params = rcgen::CertificateParams::new(["localhost".to_string()]).unwrap();
			params.serial_number = Some(serial.into());
			std::fs::write(&cert, params.self_signed(&signing).unwrap().pem()).unwrap();
			std::fs::write(&key, signing.serialize_pem()).unwrap();
		};
		write(1);
		let reload = crate::tls::ReloadTrigger::default();
		let mut listen = crate::tls::Listen::default();
		(listen.cert, listen.key) = (vec![cert.clone()], vec![key.clone()]);
		listen.reload = Some(reload.clone());

		let network = driver::sim::Network::new(1);
		let (server, addr) = ("10.0.0.1:443".parse().unwrap(), "10.0.0.2:4433".parse().unwrap());
		let listening = sim_server_with(&network, server, None, listen.load().unwrap());

		let mut tls = crate::tls::trusting(crate::tls::Trust::Insecure).build().unwrap();
		tls.alpn_protocols = vec![web::ALPN.into()];
		let endpoint = network.endpoint(addr, Default::default()).unwrap();
		let dialing = endpoint
			.connect(&driver::client::Config::new(Arc::new(tls)), server, "localhost")
			.unwrap();
		let policy = listening.tls.clone();
		let accepting = kio::clock::sim::spawn(async move {
			let (incoming, _permit) = listening.accept_with_admission().await.unwrap();
			super::accept(incoming, moq_net::Versions::default().alpns(), listening.tls.clone()).await
		});
		let conn = dialing.await.unwrap();
		let served = conn.peer_identity().unwrap().remove(0);
		kio::clock::sleep(Duration::from_secs(1)).await;

		write(2);
		reload.reload();
		assert_ne!(policy.certificate(Some("localhost")).as_ref(), Some(&served));
		let url: Url = "https://localhost/".parse().unwrap();
		let _session = web::Session::connect(conn, url).await.unwrap();
		let accepted = accepting.await.unwrap().unwrap();
		assert_eq!(accepted.certificate, Some(served));
	});
}

#[tokio::test]
async fn an_ipv4_fallback_survives_fresh_ports_and_rebinds() {
	kio::clock::host_time();
	let config = connect::Config::default();
	let mut client = Client::udp(
		&config,
		&Default::default(),
		&Default::default(),
		crate::crypto::provider(),
		|| {
			let addr = "0.0.0.0:0".parse().unwrap();
			Ok((addr, crate::bind::udp(crate::bind::Udp::new(addr))?))
		},
	)
	.unwrap();
	let mut previous = client.quic.local_addr();
	assert!(previous.is_ipv4());
	for rebind in [false, true] {
		if rebind {
			client.rebind("[::]:0".parse().unwrap()).unwrap();
			previous = client.quic.local_addr();
			assert!(previous.is_ipv4());
		}
		client.fresh_port().unwrap();
		let local = client.quic.local();
		assert!(local.addr.is_ipv4());
		assert_ne!(local.addr.port(), previous.port());
		let mut candidates =
			crate::resolve::Candidates::fixed(moq_net::loopback::ADDRS).with_local(local.addr, local.dual_stack);
		assert_eq!(candidates.next().await, Some("127.0.0.1:0".parse().unwrap()));
		assert_eq!(candidates.next().await, None);
	}
	client.close().await;
}

#[tokio::test]
async fn explicit_binds_never_choose_another_family() {
	kio::clock::host_time();
	let mut config = connect::Config {
		bind: Some("[::]:0".parse().unwrap()),
		..Default::default()
	};
	let client = Client::udp(
		&config,
		&Default::default(),
		&Default::default(),
		crate::crypto::provider(),
		|| panic!("an explicit wildcard tried the default bind"),
	)
	.unwrap();
	assert!(client.quic.local_addr().is_ipv6());
	config.bind = Some(client.quic.local_addr());
	assert!(
		Client::new(
			&config,
			&Default::default(),
			&Default::default(),
			crate::crypto::provider()
		)
		.is_err()
	);
	client.close().await;
}

/// A rebind keeps the family live connections address their peers in.
#[test]
fn a_rebind_keeps_the_address_family() {
	let v4: net::IpAddr = "10.0.0.1".parse().unwrap();
	let v6: net::IpAddr = "::".parse().unwrap();
	for (bind, current, want) in [
		("10.0.0.2:0", v4, "10.0.0.2:0"),
		("[2001:db8::1]:7", v6, "[2001:db8::1]:7"),
		("10.0.0.2:7", v6, "[::ffff:10.0.0.2]:7"),
		("0.0.0.0:7", v6, "[::]:7"),
		("[::]:7", v4, "0.0.0.0:7"),
		("[::ffff:10.0.0.2]:7", v4, "10.0.0.2:7"),
	] {
		assert_eq!(
			in_family(bind.parse().unwrap(), current).unwrap(),
			want.parse().unwrap()
		);
	}
	let bind = "[2001:db8::1]:7".parse().unwrap();
	assert!(matches!(in_family(bind, v4), Err(Error::RebindFamily(addr)) if addr == bind));
}

/// A client whose socket failed with its network still moves: its next redial leaves from the new
/// address, which only an ephemeral bind makes.
#[cfg(feature = "test-support")]
#[test]
fn a_rebind_without_a_live_endpoint_moves_the_next_redial() {
	kio::clock::sim::run(async {
		let network = driver::sim::Network::new(0);
		// Nothing is dialed, so the pin matches no server.
		let (mut client, _tls) = sim_client(&network, "10.0.0.2:0".parse().unwrap(), vec!["00".repeat(32)]);
		drop(client.quic.close(driver::VarInt::from_u32(0), "lost"));

		let fixed = client.rebind("10.0.0.9:4433".parse().unwrap());
		assert!(matches!(fixed, Err(Error::Closed)));

		client.rebind("10.0.0.9:0".parse().unwrap()).unwrap();
		client.fresh_port().unwrap();
		assert!(client.quic.is_running());
		assert_eq!(
			client.quic.local_addr().ip(),
			"10.0.0.9".parse::<net::IpAddr>().unwrap()
		);
		client.close().await;
	});
}
