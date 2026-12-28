//! A server and client over real QUIC: what the accept side learns of a dial, which certificates
//! it serves, and how a client's close reaches the server.

use std::time::Duration;

use crate::support::*;

/// One broadcast read over `scheme`, and what the server must learn of the dial.
struct ConnectTest<'a> {
	/// URL scheme to dial (`moqt` for raw QUIC, `https` for WebTransport).
	scheme: &'a str,
	/// Both ends' bind address: one family, so an IPv4 dial never leaves an IPv6 socket.
	bind: &'a str,
	/// Who the client dials: a DNS name (sends SNI) or a bare IP (no SNI).
	host: &'a str,
	/// Appended to the dial URL.
	target: &'a str,
	path: &'a str,
	query: Option<&'a str>,
	/// The dialed name the server reads at accept: the SNI on raw QUIC, the CONNECT
	/// authority on WebTransport.
	authority: Option<&'a str>,
	/// The transport knobs both ends are built with.
	quic: moq_tokio::quic::Config,
	payload: &'a [u8],
}

impl Default for ConnectTest<'_> {
	fn default() -> Self {
		Self {
			scheme: "moqt",
			bind: "[::]:0",
			host: "localhost",
			target: "",
			path: "",
			query: None,
			authority: Some("localhost"),
			quic: Default::default(),
			payload: b"hello",
		}
	}
}

impl ConnectTest<'_> {
	async fn run(self) {
		let broadcast = Broadcast::holding(self.payload);
		let (mut server, addr) = listen(listen_config(self.bind), self.quic.clone()).await;

		let mut viewer = Viewer::new();
		let mut config = client_config();
		config.bind = Some(self.bind.parse().unwrap());
		let client = config
			.init(self.quic)
			.expect("client")
			.with_subscriber(viewer.origin.clone());
		let url: url::Url = format!("{}://{}:{}{}", self.scheme, self.host, addr.port(), self.target)
			.parse()
			.unwrap();

		let publisher = async {
			let request = server.accept().await.expect("accept");
			// The client wired only a subscriber, and every transport reads the SETUP
			// before the caller authorizes.
			assert_eq!(request.role(), Some(moq_net::setup::Role::Subscriber));
			assert_eq!(request.path(), self.path);
			assert_eq!(request.query(), self.query);
			assert_eq!(request.authority(), self.authority);
			let session = request.with_publisher(&broadcast.origin).ok().await.expect("session");
			let _ = session.closed().await;
		};
		let subscriber = async {
			let (_client, connection) = connect_once(client, url).await.expect("connect");
			viewer.receive(self.payload).await;
			drop(connection);
		};
		within("the session", async { tokio::join!(publisher, subscriber) }).await;
	}
}

#[tokio::test]
async fn quic_webtransport() {
	ConnectTest {
		scheme: "https",
		..Default::default()
	}
	.run()
	.await;
}

/// The server reads the route and query apart, whichever way the transport carries them: raw
/// QUIC has no request URI, so they ride the SETUP, while WebTransport puts them in CONNECT.
#[tokio::test]
async fn quic_request_target() {
	for scheme in ["moqt", "moql", "https"] {
		ConnectTest {
			scheme,
			target: "/room?jwt=abc",
			path: "/room",
			query: Some("jwt=abc"),
			..Default::default()
		}
		.run()
		.await;
	}
}

/// A bare IP sends no SNI (RFC 6066 forbids IP literals there), and raw QUIC has no other
/// authority, which must still establish rather than reject.
#[tokio::test]
async fn quic_raw_quic_no_sni() {
	ConnectTest {
		bind: "127.0.0.1:0",
		host: "127.0.0.1",
		authority: None,
		..Default::default()
	}
	.run()
	.await;
}

/// Stream and send windows pinned well under the payload, so the frame only arrives if the
/// receiver keeps issuing stream credit as it drains. A frame inside one window would pass
/// whether or not the setting ever reached the backend. The connection window is the smallest
/// that fits the largest message, which holds its credit until it is complete.
#[tokio::test]
async fn quic_windows() {
	let mut quic = moq_tokio::quic::Config::default();
	quic.receive_window = Some(moq_net::transport::MIN_RECEIVE_WINDOW);
	quic.stream_receive_window = Some(16 * 1024);
	quic.send_window = Some(32 * 1024);
	let payload: Vec<u8> = (0..256 * 1024).map(|i| i as u8).collect();
	ConnectTest {
		quic,
		payload: &payload,
		..Default::default()
	}
	.run()
	.await;
}

/// Both ends trace into the configured directory, flushed by the time the session is over.
#[tokio::test]
async fn quic_qlog() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut quic = moq_tokio::quic::Config::default();
	quic.qlog = Some(dir.path().to_path_buf());
	ConnectTest {
		quic,
		..Default::default()
	}
	.run()
	.await;

	let mut traces = 0;
	for trace in std::fs::read_dir(dir.path()).expect("read qlog dir") {
		// JSON-SEQ (RFC 7464): each record is a 0x1e separator then JSON, the first being
		// the qlog header. Reading the bytes catches a writer that was never flushed.
		let trace = trace.unwrap().path();
		let raw = std::fs::read(&trace).expect("read trace");
		let header = String::from_utf8_lossy(raw.split(|&b| b == b'\n').next().unwrap_or_default());
		assert!(
			header.starts_with('\u{1e}') && header.contains("JSON-SEQ"),
			"{trace:?} has no qlog header: {header:?}"
		);
		assert!(
			raw.iter().filter(|&&b| b == 0x1e).count() > 1,
			"{trace:?} has a header but no events"
		);
		traces += 1;
	}
	assert!(traces > 0, "expected at least one trace");
}

// ── certificates ────────────────────────────────────────────────────

/// A listener serving `certs` from disk.
fn serving<'a>(certs: impl IntoIterator<Item = &'a Pem>) -> moq_tokio::listen::Config {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	for pem in certs {
		config.tls.cert.push(pem.cert.clone());
		config.tls.key.push(pem.key.clone());
	}
	config
}

/// The client's SNI picks the certificate. Pinning a fingerprint skips CA and hostname
/// verification, so the handshake succeeds exactly when the server chose the pinned one.
#[tokio::test]
async fn quic_sni_certificate() {
	let dir = tempfile::tempdir().expect("tempdir");
	let first = self_signed(dir.path(), "first", "localhost");
	let second = self_signed(dir.path(), "second", "alt.localhost");
	let (mut server, addr) = listen(serving([&first, &second]), Default::default()).await;

	// Both pairs are loaded, not just the first.
	let fingerprints = server.certificates().fingerprints();
	assert_eq!(fingerprints.len(), 2, "expected both certificates to be served");

	// Keep accepting and holding each session, so the client sees it accepted.
	let server = tokio::spawn(async move {
		let mut sessions = Vec::new();
		while let Ok(request) = server.accept().await {
			sessions.push(request.ok().await);
		}
	});

	let dial = |name: &str| {
		let mut config = moq_tokio::connect::Config::default();
		config.tls.fingerprint = vec![fingerprints[1].clone()];
		config.tls.host_name = Some(name.to_string());
		config.bind = Some("0.0.0.0:0".parse().unwrap());
		let client = config.init(Default::default()).expect("client");
		connect_once(client, format!("moqt://{addr}").parse().unwrap())
	};
	let _matched = dial("alt.localhost")
		.await
		.expect("the SNI names the pinned certificate");
	assert!(
		dial("localhost").await.is_err(),
		"the other name was served the pinned certificate"
	);
	server.abort();
}

/// A generated certificate joins the file-backed ones rather than replacing them.
#[tokio::test]
async fn quic_cert_sources() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut config = serving([&self_signed(dir.path(), "server", "localhost")]);
	config.tls.generate = vec!["generated.localhost".into()];
	let (server, _) = listen(config, Default::default()).await;
	assert_eq!(server.certificates().fingerprints().len(), 2);
}

/// Rotating the certificate files under a running listener changes what it serves.
#[cfg(feature = "watch")]
#[tokio::test]
async fn quic_cert_reload() {
	let dir = tempfile::tempdir().expect("tempdir");
	let served = self_signed(dir.path(), "server", "localhost");
	let (server, _) = listen(serving([&served]), Default::default()).await;
	let certificates = server.certificates();
	let before = certificates.fingerprints();
	assert_eq!(before.len(), 1);

	// Rotate in place, the way cert-manager or a secret mount would. The listener registered
	// its watch before returning, so the rotation cannot land before it.
	let rotated = self_signed(dir.path(), "rotated", "localhost");
	std::fs::rename(&rotated.cert, &served.cert).expect("rotate cert");
	std::fs::rename(&rotated.key, &served.key).expect("rotate key");

	within("the certificate reload", async {
		while certificates.fingerprints() == before {
			kio::clock::sleep(Duration::from_millis(50)).await;
		}
	})
	.await;
	assert_eq!(certificates.fingerprints().len(), 1);
}

/// Connect with a client certificate signed by a CA the server trusts, and check the server
/// sees it before accepting. A client presenting none is then refused at the handshake when
/// the certificate is required, or else accepted without an identity.
async fn mtls_test(require: bool) {
	let pki = Authority::new();
	let mut tls = moq_tokio::tls::Listen::default();
	tls.cert = vec![pki.server.cert.clone()];
	tls.key = vec![pki.server.key.clone()];
	tls.client_auth = moq_tokio::tls::ClientAuth::Roots {
		roots: vec![pki.ca.cert.clone()],
		require,
	};
	// One shared tuning, handed to both roles the way a binary would.
	let mut quic = moq_tokio::quic::Config::default();
	quic.gso = Some(false);
	quic.ping_interval = Some(Duration::from_secs(1).into());
	kio::clock::host_time(); // real sockets
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls = Some(tls.load().expect("server identity"));
	config.quic = quic.clone();
	let mut server = config.init().expect("server").listen().await.expect("listen");
	let addr = server.local_addr().expect("local addr");
	// Dial the IP while verifying the certificate's localhost name.
	let url: url::Url = format!("https://{addr}").parse().unwrap();

	let mut anonymous = moq_tokio::connect::Config::default();
	anonymous.tls.root = vec![pki.ca.cert.clone()];
	anonymous.tls.system_roots = Some(false);
	anonymous.tls.host_name = Some("localhost".to_string());
	anonymous.bind = Some("0.0.0.0:0".parse().unwrap());
	let mut identified = anonymous.clone();
	identified.tls.cert = Some(pki.client.cert.clone());
	identified.tls.key = Some(pki.client.key.clone());

	let origin = moq_tokio::origin::spawn();
	for (config, presents) in [(identified, true), (anonymous, false)] {
		let dial = connect_once(config.init(quic.clone()).expect("client"), url.clone());
		if require && !presents {
			// The accept loop drives handshakes, so it runs beside the dial and must never
			// hand the application this client.
			let connected = tokio::select! {
				connected = dial => connected,
				_ = server.accept() => panic!("a client without a certificate reached the application"),
			};
			assert!(connected.is_err(), "a client without a certificate was admitted");
			continue;
		}
		let accept = within("accept", async {
			let request = server.accept().await.expect("accept");
			let has_identity = request.peer_identity().is_some();
			let session = request.with_publisher(origin.consume()).ok().await.expect("session");
			(has_identity, session)
		});
		let (connected, (has_identity, _session)) = tokio::join!(dial, accept);
		let _connection = connected.expect("connect");
		assert_eq!(has_identity, presents);
	}
}

#[tokio::test]
async fn quic_mtls() {
	mtls_test(false).await;
}

#[tokio::test]
async fn quic_mtls_required() {
	mtls_test(true).await;
}

// ── a client's close ────────────────────────────────────────────────

/// An IPv4 loopback listener of `config`, and the raw QUIC URL that dials it.
async fn loopback(quic: moq_tokio::quic::Config, version: Option<moq_net::Version>) -> (moq_tokio::Listener, url::Url) {
	let mut config = listen_config("127.0.0.1:0");
	config.version = version.into_iter().collect();
	let (server, addr) = listen(config, quic).await;
	(server, url("moqt", addr))
}

fn loopback_client() -> moq_tokio::connect::Config {
	let mut config = client_config();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config
}

/// A client that closes before its runtime stops tells the server at once, instead of
/// leaving it to the idle timeout, which is what a process exiting on a signal does.
#[tokio::test]
async fn quic_client_close_reaches_server() {
	// An idle timeout inside TIMEOUT would hide a lost close.
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Some((TIMEOUT * 3).into());
	let (mut server, url) = loopback(quic.clone(), None).await;

	let (accepted, established) = tokio::sync::oneshot::channel();
	let client = on_own_runtime(move || async move {
		let client = loopback_client()
			.init(quic)
			.expect("client")
			.with_subscriber(moq_tokio::origin::spawn());
		let (client, connection) = connect_once(client, url).await.expect("connect");
		// The client handshake can finish before the server hands its session to
		// the test. Close only once the test owns the peer we intend to observe.
		established.await.expect("server accepted the session");
		drop(connection);
		client.close().await;
	});

	let request = within("accept", server.accept()).await.expect("accept");
	let session = request.ok().await.expect("session");
	accepted.send(()).expect("client waiting for the accepted session");
	client.join().await;

	let err = within("the close", session.closed()).await;
	assert!(!err.to_string().contains("timed out"), "{err}");
}

/// [`moq_tokio::Client::close`] closes when called, not when its wait is first polled, so
/// its close stands over a session the caller drops while that session is still in setup.
/// A relay shutting down drops its dial and queues the dial client's close in the same step,
/// and the peer must hear the shutdown, not the dropped session's cancel.
#[tokio::test]
async fn quic_client_close_stands_over_a_dropped_dial() {
	use moq_tokio::quic::driver;

	let _ = rind_rustls::default_provider().install_default();
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();

	// A bare QUIC peer that never answers the MoQ session, so the dial stays in setup and
	// the test reads the close reason the client sent.
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
	let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("cert params");
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).expect("self-signed cert");
	let mut tls = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![cert.der().clone()],
			rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
		)
		.expect("server tls");
	tls.alpn_protocols = vec![version.alpn().as_bytes().to_vec()];
	let mut transport = driver::transport::Config::default();
	// Past TIMEOUT, so only a close ends the link in time.
	transport.idle_timeout = Some(TIMEOUT * 3);
	let mut config = driver::server::Config::new(std::sync::Arc::new(tls));
	config.transport = transport;
	let server = driver::endpoint::Endpoint::new(
		driver::endpoint::Config::default().with_server(config),
		std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
	)
	.expect("server endpoint");
	let url: url::Url = format!("moql://127.0.0.1:{}/", server.local_addr().port())
		.parse()
		.unwrap();

	let (accepted, connected) = tokio::sync::oneshot::channel::<()>();
	let (heard, closed) = tokio::sync::oneshot::channel::<()>();
	let client = on_own_runtime(move || async move {
		let mut quic = moq_tokio::quic::Config::default();
		quic.idle_timeout = Some((TIMEOUT * 3).into());
		let mut config = loopback_client();
		config.version = vec![version];
		let client = config.init(quic).expect("client");
		let connecting = client.clone().with_reconnect(false).connect(url);
		connected.await.expect("server accepted the dial");

		// The relay's order: the dial drops its session, then its client closes.
		drop(connecting);
		let close = client.close();
		// The runtime runs whatever the dropped dial sends before the wait is first polled.
		let _ = closed.await;
		close.await;
	});

	let conn = within("the dial", server.accept())
		.await
		.expect("incoming")
		.accept()
		.expect("accept")
		.await
		.expect("handshake");
	accepted.send(()).expect("client waiting for the accept");
	let err = within("the close", conn.closed()).await;
	let _ = heard.send(());
	client.join().await;

	match err {
		driver::connection::Error::ApplicationClosed(close) => assert_eq!(close.reason, "client shutdown"),
		other => panic!("the link ended with {other:?}, not the client's close"),
	}
}

/// Several congestion windows, so the close starts with data still in flight.
fn large_payload() -> Vec<u8> {
	(0..64 * 1024).map(|i| i as u8).collect()
}

/// Check the subscription delivers one group of `payload` and then finishes.
async fn whole_track(mut track: moq_net::track::Subscriber, payload: &[u8]) {
	let frame = read_frame(&mut track).await;
	assert!(frame == payload, "the frame arrives whole");
	match within("the track end", track.recv_group()).await {
		Ok(None) => {}
		Ok(Some(_)) => panic!("an unexpected second group"),
		Err(err) => panic!("the track ends with {err} instead of finishing"),
	}
}

/// A client that finishes its track and closes before its runtime stops still delivers
/// the queued group and the track's finish, retaining its token-only grant through the drain.
#[tokio::test]
async fn quic_client_close_drains_finished_track() {
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let (mut server, url) = loopback(Default::default(), Some(version)).await;

	let (closing, started) = tokio::sync::oneshot::channel();
	let client = on_own_runtime(move || async move {
		let mut broadcast = Broadcast::new("test");
		let mut config = loopback_client();
		config.version = vec![version];
		let client = config
			.init(Default::default())
			.expect("client")
			.with_credentials(vec!["connection".parse().unwrap(), "publish".parse().unwrap()])
			.with_publisher(broadcast.origin.consume());
		let (client, connection) = connect_once(client, url).await.expect("connect");

		broadcast.subscribed().await;
		broadcast.write(&large_payload());
		let _track = broadcast.track.finish().expect("finish track");

		// The token must cover data still in flight after the reconnect task has stopped.
		let mut close = Box::pin(connection.close());
		assert!(futures_util::FutureExt::now_or_never(close.as_mut()).is_none());
		closing.send(()).unwrap();
		close.await.expect("the close drains");
		client.close().await;
	});

	let mut request = within("accept", server.accept()).await.expect("accept");
	let mut viewer = Viewer::new();
	request.auth().authorize(&moq_net::auth::Grant::default());
	let mut requests = request.requests();
	let _session = request
		.with_subscriber(viewer.origin.clone())
		.ok()
		.await
		.expect("session");
	let grants = tokio::spawn(async move {
		let mut issued = Vec::new();
		while let Some(request) = requests.next().await {
			let grant = if request.token().as_ref() == b"publish" {
				moq_net::auth::Grant::all()
			} else {
				moq_net::auth::Grant::default()
			};
			issued.push(request.accept(grant));
		}
	});

	let track = viewer.subscribe("test").await;
	started.await.expect("client started closing");
	whole_track(track, &large_payload()).await;
	client.join().await;
	grants.abort();
	let _ = grants.await;
}

/// Wait until a second session replaced `connection`'s first.
async fn replaced(connection: &moq_tokio::Connection) {
	let monitor = connection.monitor();
	let mut watch = monitor.watch();
	let mut seen = watch.current();
	while seen.connects < 2 || !matches!(seen.phase, moq_tokio::connection::Phase::Connected { .. }) {
		seen = watch.changed().await.expect("connection stopped");
	}
}

/// A GOAWAY leaves the old session serving its subscriptions after the replacement
/// connects, and a close then drains that predecessor too rather than dropping it.
#[tokio::test]
async fn quic_client_close_drains_migrated_predecessor() {
	let (mut server, url) = loopback(Default::default(), None).await;

	let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel::<()>();
	let (migrated_tx, migrated_rx) = tokio::sync::oneshot::channel::<()>();
	let client = on_own_runtime(move || async move {
		let mut broadcast = Broadcast::new("test");
		let client = loopback_client()
			.init(Default::default())
			.expect("client")
			.with_publisher(broadcast.origin.consume());
		let connection = client.connect(url).await.expect("connect");
		broadcast.subscribed().await;
		subscribed_tx.send(()).unwrap();

		// Once the replacement is live, only the predecessor serves the subscription.
		replaced(&connection).await;
		migrated_tx.send(()).unwrap();

		broadcast.write(&large_payload());
		let _track = broadcast.track.finish().expect("finish track");
		connection.close().await.expect("the close drains");
		client.close().await;
	});

	let mut viewer = Viewer::new();
	let request = within("accept", server.accept()).await.expect("accept");
	let first = request
		.with_subscriber(viewer.origin.clone())
		.ok()
		.await
		.expect("session");
	let track = viewer.subscribe("test").await;
	// Receiving is what sends the subscription, so read in the background.
	let received = tokio::spawn(async move { whole_track(track, &large_payload()).await });
	within("the subscription", subscribed_rx).await.expect("client");

	first.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	let request = within("the replacement", server.accept()).await.expect("accept");
	let _second = request
		.with_subscriber(moq_tokio::origin::spawn())
		.ok()
		.await
		.expect("session");
	within("the migration", migrated_rx).await.expect("client");

	within("the track", received).await.expect("reader");
	client.join().await;
}

/// A close cuts a predecessor that cannot drain off at its handover deadline,
/// rather than holding it for the full one second close window.
#[tokio::test]
async fn quic_client_close_keeps_predecessor_handover() {
	let (mut server, url) = loopback(Default::default(), None).await;

	let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel::<()>();
	let client = on_own_runtime(move || async move {
		// Never finished, so the predecessor serving it cannot drain.
		let mut broadcast = Broadcast::new("test");
		let mut config = loopback_client();
		// Well under the one second close window.
		config.goaway.handover = Some(Duration::from_millis(500).into());
		let client = config
			.init(Default::default())
			.expect("client")
			.with_publisher(broadcast.origin.consume());
		let connection = client.connect(url).await.expect("connect");
		broadcast.subscribed().await;
		subscribed_tx.send(()).unwrap();

		// The handover window opens once the replacement is live. Close inside it.
		replaced(&connection).await;
		let start = kio::clock::now();
		let err = connection.close().await.expect_err("the predecessor cannot drain");
		let elapsed = start.elapsed();
		client.close().await;
		(err, elapsed)
	});

	let mut viewer = Viewer::new();
	let request = within("accept", server.accept()).await.expect("accept");
	let first = request
		.with_subscriber(viewer.origin.clone())
		.ok()
		.await
		.expect("session");
	let mut track = viewer.subscribe("test").await;
	// Receiving is what sends the subscription, so read in the background.
	let _received = tokio::spawn(async move { track.recv_group().await.map(|group| group.is_some()) });
	within("the subscription", subscribed_rx).await.expect("client");
	first.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	let request = within("the replacement", server.accept()).await.expect("accept");
	let _second = request
		.with_subscriber(moq_tokio::origin::spawn())
		.ok()
		.await
		.expect("session");

	let (err, elapsed) = client.join().await;
	// The one second close window would have ended it with a timeout instead.
	assert!(
		!matches!(err, moq_tokio::Error::MoqNet(moq_net::Error::Timeout)),
		"the handover deadline cuts the close short: {err:?}"
	);
	// The window opened just before the status flipped, so most of it remains. Loose,
	// since this is wall-clock time, but a deadline firing at once would land near zero.
	assert!(
		elapsed >= Duration::from_millis(250),
		"the close waited out the handover window: {elapsed:?}"
	);
}
