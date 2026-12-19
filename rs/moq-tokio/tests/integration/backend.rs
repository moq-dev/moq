//! Integration tests for the QUIC transport.

use moq_net::frame::Frame;
use std::time::Duration;

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// Inputs for [`connect_test`].
struct ConnectTest<'a> {
	/// URL scheme to dial (`moqt` for raw QUIC, `https` for WebTransport).
	scheme: &'a str,
	/// Server bind address, e.g. `[::]:0` or `127.0.0.1:0`.
	bind: &'a str,
	/// Optional client bind address when it should differ from the server.
	client_bind: Option<&'a str>,
	/// Authority the client dials: a DNS name (sends SNI) or a bare IP (no SNI).
	authority: &'a str,
	/// Appended to the dial URL, e.g. `/room?jwt=abc`.
	path: &'a str,
	/// The request path the server must observe, when the test cares.
	expect_path: Option<&'a str>,
	/// The authority the server must observe via [`moq_tokio::server::Request::authority`], when the
	/// test cares. `None` skips the check; `Some(None)` asserts no authority (a bare-IP dial that
	/// sends no SNI); `Some(Some(host))` asserts that host.
	expect_authority: Option<Option<&'a str>>,
	/// The transport knobs both ends are built with.
	quic: moq_tokio::quic::Config,
	/// The single frame the publisher writes, which the subscriber must read back.
	payload: &'a [u8],
}

/// Publish a broadcast on the server, subscribe on the client, and verify
/// the data arrives correctly using the requested URL scheme.
///
/// Dials `localhost`, so the client sends an SNI. Use [`no_sni_test`] to cover
/// the SNI-less path.
async fn backend_test(scheme: &str) {
	connect_test(ConnectTest {
		scheme,
		bind: "[::]:0",
		client_bind: None,
		authority: "localhost",
		path: "",
		expect_path: Some(""),
		expect_authority: Some(Some("localhost")),
		quic: Default::default(),
		payload: b"hello",
	})
	.await;
}

/// Dial a URL with a path and a query and assert the server sees both separately.
///
/// Raw QUIC (`moqt`/`moql`) has no request URI, so the whole request target has to
/// ride the SETUP; WebTransport carries it in the CONNECT URL instead. Either way the
/// server reports the same route and query through [`moq_tokio::server::Request`].
async fn path_test(scheme: &str) {
	connect_test(ConnectTest {
		scheme,
		bind: "[::]:0",
		client_bind: None,
		authority: "localhost",
		path: "/room?jwt=abc",
		expect_path: Some("/room"),
		expect_authority: Some(Some("localhost")),
		quic: Default::default(),
		payload: b"hello",
	})
	.await;
}

/// Dial a bare IP so the client sends no TLS SNI (RFC 6066 forbids IP literals
/// in the server name). Raw QUIC has no in-band request URL, so this exercises
/// the accept path with an empty server name, which must still establish rather
/// than reject. Binds the loopback IP directly to avoid dual-stack flakiness.
async fn no_sni_test(scheme: &str) {
	connect_test(ConnectTest {
		scheme,
		bind: "127.0.0.1:0",
		client_bind: None,
		authority: "127.0.0.1",
		path: "",
		expect_path: Some(""),
		expect_authority: Some(None),
		quic: Default::default(),
		payload: b"hello",
	})
	.await;
}

/// Publish a broadcast on the server bound to `bind`, subscribe on a client that
/// dials `authority`, and verify the data arrives over the requested scheme.
async fn connect_test(config: ConnectTest<'_>) {
	let ConnectTest {
		scheme,
		bind,
		client_bind,
		authority,
		path,
		expect_path,
		expect_authority,
		quic,
		payload,
	} = config;

	// ── publisher (server) ──────────────────────────────────────────
	let pub_origin = moq_tokio::origin::spawn();
	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("failed to create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("failed to create track");

	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			payload,
		))
		.expect("failed to append group");
	group.finish().expect("failed to finish group");

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some(bind.parse().unwrap());
	server_config.tls.generate = vec!["localhost".into()];
	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let addr = server.local_addr().expect("failed to get local addr");

	// ── subscriber (client) ─────────────────────────────────────────
	let sub_origin = moq_tokio::origin::spawn();
	let sub_consumer = sub_origin.consume();
	let mut announcements = sub_consumer.announced();

	let mut client_config = moq_tokio::connect::Config::default();
	client_config.tls.insecure = Some(true);
	// Bind the client to the same address family as the server so an IPv4 dial
	// doesn't try to egress from an IPv6 socket (and vice versa).
	client_config.bind = Some(client_bind.unwrap_or(bind).parse().expect("invalid bind address"));

	let client = client_config.init(quic.clone()).expect("failed to init client");
	let url: url::Url = format!("{scheme}://{authority}:{}{path}", addr.port()).parse().unwrap();
	let expect_query = path.split_once('?').map(|(_, query)| query.to_string());

	// ── run server and client concurrently ──────────────────────────
	let expect_path = expect_path.map(str::to_string);
	let expect_authority = expect_authority.map(|a| a.map(str::to_string));
	let server_handle = tokio::spawn(async move {
		let request = server.accept().await.expect("no incoming connection");
		// The client wired only a subscriber, so its advertised role reaches the server
		// over every transport, now that the SETUP is read before the caller authorizes
		// rather than deferred to `ok()`.
		assert_eq!(request.role(), Some(moq_net::setup::Role::Subscriber));
		if let Some(expect_path) = expect_path {
			assert_eq!(request.path(), expect_path);
		}
		assert_eq!(request.query(), expect_query.as_deref());
		// The dialed authority is readable at accept, before the session is accepted: the TLS
		// SNI on raw QUIC, the CONNECT authority on WebTransport.
		if let Some(expect_authority) = expect_authority {
			assert_eq!(request.authority(), expect_authority.as_deref());
		}
		let session = request.with_publisher(&pub_origin).ok().await?;

		let _broadcast = broadcast;
		let _track = track;

		let _ = session.closed().await;
		Ok::<_, anyhow::Error>(())
	});

	let client = client.with_subscriber(sub_origin);
	let (_client, connection) = kio::clock::timeout(TIMEOUT, connect_once(client, url))
		.await
		.expect("client connect timed out")
		.expect("client connect failed");

	let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announce timed out")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "test");
	assert!(active, "expected announce, got retraction");
	let bc = kio::clock::timeout(TIMEOUT, sub_consumer.request("test", None))
		.await
		.expect("request timed out")
		.expect("announced broadcast resolves");

	let mut track_sub = bc
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("consume_track failed");

	let mut group_sub = kio::clock::timeout(TIMEOUT, track_sub.recv_group())
		.await
		.expect("recv_group timed out")
		.expect("recv_group failed")
		.expect("track closed prematurely");

	let frame = kio::clock::timeout(TIMEOUT, group_sub.read_frame())
		.await
		.expect("read_frame timed out")
		.expect("read_frame failed")
		.expect("group closed prematurely");

	assert_eq!(&frame.payload[..], payload);

	drop(connection);
	server_handle
		.await
		.expect("server task panicked")
		.expect("server task failed");
}

/// Write a self-signed PEM cert + key for `name` to `dir`, prefixed by `stem`.
///
/// Returns the two paths, in the order the `cert` and `key` lists want them.
fn write_self_signed(dir: &std::path::Path, stem: &str, name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
	use std::io::Write;

	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
	let params = rcgen::CertificateParams::new(vec![name.to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("params");
	let cert = params.self_signed(&key).expect("cert");

	let write = |name: String, contents: String| {
		let path = dir.join(name);
		let mut file = std::fs::File::create(&path).expect("create pem file");
		file.write_all(contents.as_bytes()).expect("write pem file");
		path
	};

	(
		write(format!("{stem}.pem"), cert.pem()),
		write(
			format!("{stem}.key"),
			pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der())),
		),
	)
}

/// Serve two certificates for different names and assert the one matching the
/// client's SNI is the one presented, by pinning its fingerprint.
///
/// Pinning skips CA and hostname verification, so the handshake succeeds exactly
/// when the server picked the certificate the SNI asked for. Without SNI
/// selection every client would get the first configured certificate, so the
/// `alt.localhost` pin below would never match.
async fn sni_test() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (first_cert, first_key) = write_self_signed(dir.path(), "first", "localhost");
	let (second_cert, second_key) = write_self_signed(dir.path(), "second", "alt.localhost");

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.cert = vec![first_cert, second_cert];
	server_config.tls.key = vec![first_key, second_key];

	let server = server_config
		.init(moq_tokio::quic::Config::default())
		.expect("failed to init server");
	let server = server.listen().await.expect("failed to listen");
	let addr = server.local_addr().expect("failed to get local addr");

	// Both pairs are loaded, not just the first: index 0 alone would report one.
	let fingerprints = server.certificates().fingerprints();
	assert_eq!(fingerprints.len(), 2, "expected both certificates to be served");

	// Keep accepting and holding each session, so the client sees it accepted.
	let server_handle = tokio::spawn(async move {
		let mut server = server;
		let mut sessions = Vec::new();
		while let Ok(request) = server.accept().await {
			sessions.push(request.ok().await);
		}
	});

	let dial = |host_name: &str, fingerprint: &str| {
		let mut client_config = moq_tokio::connect::Config::default();
		client_config.tls.fingerprint = vec![fingerprint.to_string()];
		client_config.tls.host_name = Some(host_name.to_string());
		client_config.bind = Some("0.0.0.0:0".parse().unwrap());
		let client = client_config
			.init(moq_tokio::quic::Config::default())
			.expect("failed to init client");
		let url: url::Url = format!("moqt://127.0.0.1:{}", addr.port()).parse().unwrap();
		connect_once(client, url)
	};

	// The SNI names the second certificate, so that is the one to pin. Hold the
	// connection: dropping it would tear the session down mid-assertion.
	let _matched = kio::clock::timeout(TIMEOUT, dial("alt.localhost", &fingerprints[1]))
		.await
		.expect("client connect timed out")
		.expect("client connect failed");

	// The same pin with the other SNI must fail: the server serves the first
	// certificate there, whose fingerprint the client does not accept.
	let wrong = kio::clock::timeout(TIMEOUT, dial("localhost", &fingerprints[1]))
		.await
		.expect("client connect timed out");
	assert!(wrong.is_err(), "pinning the wrong certificate must fail the handshake");

	server_handle.abort();
}

/// A generated certificate joins the file-backed ones rather than replacing them.
async fn cert_sources_test() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = write_self_signed(dir.path(), "server", "localhost");

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.cert = vec![cert];
	server_config.tls.key = vec![key];
	server_config.tls.generate = vec!["generated.localhost".into()];

	let server = server_config
		.init(moq_tokio::quic::Config::default())
		.expect("failed to init server");
	let server = server.listen().await.expect("failed to listen");

	assert_eq!(
		server.certificates().fingerprints().len(),
		2,
		"expected the file-backed and generated certificates to both be served"
	);
}

/// Rotate the certificate files under a running listener and assert the served
/// set follows, without the listener being rebuilt.
#[cfg(feature = "watch")]
async fn reload_test() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = write_self_signed(dir.path(), "server", "localhost");

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.cert = vec![cert.clone()];
	server_config.tls.key = vec![key.clone()];

	let server = server_config
		.init(moq_tokio::quic::Config::default())
		.expect("failed to init server");
	let server = server.listen().await.expect("failed to listen");

	let certificates = server.certificates();
	let before = certificates.fingerprints();
	assert_eq!(before.len(), 1);

	// Rotate in place, the way cert-manager or a secret mount would. The listener registered its
	// watch before returning, so the rotation cannot land before it.
	let (new_cert, new_key) = write_self_signed(dir.path(), "rotated", "localhost");
	std::fs::rename(&new_cert, &cert).expect("rotate cert");
	std::fs::rename(&new_key, &key).expect("rotate key");

	let reloaded = kio::clock::timeout(TIMEOUT, async {
		loop {
			let now = certificates.fingerprints();
			if now != before {
				return now;
			}
			kio::clock::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("certificate reload timed out");

	assert_eq!(reloaded.len(), 1);
	drop(server);
}

/// Generate a CA, a server cert + key, and a client cert + key (all PEM, the
/// leaf certs signed by the CA) written to a tempdir. Returns the dir plus the
/// five paths so the caller can wire them into the TLS configs.
fn generate_mtls_certs() -> (tempfile::TempDir, MtlsPaths) {
	use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyUsagePurpose};
	use rind_rcgen::KeyPair;
	use std::io::Write;

	let dir = tempfile::tempdir().expect("failed to create tempdir");

	// Self-signed CA that signs both the server and client leaf certs.
	let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("ca key");
	let mut ca_params = CertificateParams::new(Vec::new())
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("ca params");
	ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	ca_params.distinguished_name.push(DnType::CommonName, "moq test CA");
	ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
	let ca_cert = ca_params.self_signed(&ca_key).expect("ca cert");
	let issuer = Issuer::from_params(&ca_params, &ca_key);

	// Server leaf with a localhost SAN so the client can verify the name.
	let server_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("server key");
	let mut server_params = CertificateParams::new(vec!["localhost".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("server params");
	server_params.distinguished_name.push(DnType::CommonName, "localhost");
	server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
	let server_cert = server_params.signed_by(&server_key, &issuer).expect("server cert");

	// Client leaf presented during the handshake for mTLS.
	let client_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("client key");
	let mut client_params = CertificateParams::new(vec!["client.example".to_string()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.expect("client params");
	client_params
		.distinguished_name
		.push(DnType::CommonName, "client.example");
	client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
	let client_cert = client_params.signed_by(&client_key, &issuer).expect("client cert");

	let write = |name: &str, contents: String| {
		let path = dir.path().join(name);
		let mut file = std::fs::File::create(&path).expect("create pem file");
		file.write_all(contents.as_bytes()).expect("write pem file");
		path
	};

	let paths = MtlsPaths {
		ca: write("ca.pem", ca_cert.pem()),
		server_cert: write("server.pem", server_cert.pem()),
		server_key: write(
			"server.key",
			pem::encode(&pem::Pem::new("PRIVATE KEY", server_key.serialized_der())),
		),
		client_cert: write("client.pem", client_cert.pem()),
		client_key: write(
			"client.key",
			pem::encode(&pem::Pem::new("PRIVATE KEY", client_key.serialized_der())),
		),
	};

	(dir, paths)
}

/// Filesystem paths to the PEM material produced by [`generate_mtls_certs`].
struct MtlsPaths {
	ca: std::path::PathBuf,
	server_cert: std::path::PathBuf,
	server_key: std::path::PathBuf,
	client_cert: std::path::PathBuf,
	client_key: std::path::PathBuf,
}

/// Connect with a client certificate signed by a CA the server trusts, and
/// assert the server observes the validated peer certificate via mTLS. With
/// `require`, a client presenting no certificate is then refused at the handshake.
async fn mtls_test(scheme: &str, require: bool) {
	let (_dir, paths) = generate_mtls_certs();

	let pub_origin = moq_tokio::origin::spawn();

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.cert = vec![paths.server_cert.clone()];
	server_config.tls.key = vec![paths.server_key.clone()];
	server_config.tls.root = vec![paths.ca.clone()];
	server_config.tls.require = require;
	// One shared tuning, handed to both roles the way a binary would.
	let mut quic = moq_tokio::quic::Config::default();
	quic.gso = Some(false);
	quic.ping_interval = Some((Duration::from_secs(1)).into());

	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let addr = server.local_addr().expect("failed to get local addr");

	let mut anonymous_config = moq_tokio::connect::Config::default();
	anonymous_config.tls.root = vec![paths.ca.clone()];
	anonymous_config.tls.system_roots = Some(false);
	anonymous_config.tls.host_name = Some("localhost".to_string());
	anonymous_config.bind = Some("0.0.0.0:0".parse().unwrap());
	let mut client_config = anonymous_config.clone();
	client_config.tls.cert = Some(paths.client_cert.clone());
	client_config.tls.key = Some(paths.client_key.clone());
	let client = client_config.init(quic.clone()).expect("failed to init client");
	// Dial the IP while verifying the certificate's localhost SAN. This covers
	// the independent TLS hostname override alongside client authentication.
	let url: url::Url = format!("{scheme}://127.0.0.1:{}", addr.port()).parse().unwrap();

	let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
	let server_handle = tokio::spawn(async move {
		let request = server.accept().await.expect("no incoming connection");
		// The peer cert must be visible before we accept the session.
		let has_cert = request.peer_identity().is_some();
		let _ = identity_tx.send(has_cert);
		let session = request.with_publisher(pub_origin.consume()).ok().await?;
		let _ = session.closed().await;
		// Nothing else reaches the application: a certless client never finished
		// its handshake.
		Ok::<_, anyhow::Error>(server)
	});

	// The mTLS cases assert on the connect result itself, so keep it a `Result`.
	let connection = kio::clock::timeout(TIMEOUT, connect_once(client, url.clone()))
		.await
		.expect("client connect timed out");

	let has_cert = kio::clock::timeout(TIMEOUT, identity_rx)
		.await
		.expect("identity inspection timed out")
		.expect("server dropped identity result");
	assert!(has_cert, "server did not observe the client certificate");
	connection.as_ref().expect("client connect failed");
	drop(connection);

	let mut server = kio::clock::timeout(TIMEOUT, server_handle)
		.await
		.expect("server task timed out")
		.expect("server task panicked")
		.expect("server task failed");

	let anonymous = anonymous_config.init(quic).expect("failed to init client");
	match require {
		true => {
			// The accept loop drives handshakes, so it runs beside the dial and must
			// never hand the application this client.
			let connected = tokio::select! {
				connected = kio::clock::timeout(TIMEOUT, connect_once(anonymous, url)) => connected,
				_ = server.accept() => panic!("a client without a certificate reached the application"),
			};
			let connected = connected.expect("anonymous connect timed out");
			assert!(connected.is_err(), "a client without a certificate was admitted");
		}
		false => {
			let serve = async {
				let request = server.accept().await.expect("no incoming connection");
				let identified = request.peer_identity().is_some();
				let origin = moq_tokio::origin::spawn();
				let session = request.with_publisher(origin.consume()).ok().await;
				(identified, session)
			};
			let (connected, served) = tokio::join!(
				kio::clock::timeout(TIMEOUT, connect_once(anonymous, url)),
				kio::clock::timeout(TIMEOUT, serve),
			);
			let _connection = connected
				.expect("anonymous connect timed out")
				.expect("an optional certificate refused a client without one");
			let (identified, session) = served.expect("anonymous accept timed out");
			session.expect("anonymous session failed");
			assert!(!identified, "an anonymous client carried an identity");
		}
	}
}

// ── QUIC backend ────────────────────────────────────────────────────

/// A client that closes before its runtime stops tells the server at once, instead of
/// leaving it to the idle timeout, which is what a process exiting on a signal does.
#[tokio::test]
async fn quic_client_close_reaches_server() {
	// An idle timeout inside TIMEOUT would hide a lost close.
	let mut quic = moq_tokio::quic::Config::default();
	quic.idle_timeout = Some((TIMEOUT * 3).into());

	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.generate = vec!["localhost".into()];
	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let url: url::Url = format!("moqt://localhost:{}", server.local_addr().unwrap().port())
		.parse()
		.unwrap();

	let (accepted, established) = tokio::sync::oneshot::channel();

	// The client gets a runtime of its own, gone as soon as the client returns: nothing
	// drives its endpoint afterwards, exactly as when a process exits.
	let client = std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("client runtime");
		runtime.block_on(async move {
			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.bind = Some("127.0.0.1:0".parse().unwrap());
			let client = config
				.init(quic)
				.expect("failed to init client")
				.with_subscriber(moq_tokio::origin::spawn());
			let (client, connection) = connect_once(client, url).await.expect("client connect failed");
			// The client handshake can finish before the server hands its session to
			// the test. Close only once the test owns the peer we intend to observe.
			established.await.expect("server accepted the session");
			drop(connection);
			client.close().await;
		});
	});

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("no incoming connection");
	let session = request.ok().await.expect("server handshake failed");
	accepted.send(()).expect("client waiting for the accepted session");
	tokio::task::spawn_blocking(move || client.join())
		.await
		.unwrap()
		.expect("client thread panicked");

	let err = kio::clock::timeout(TIMEOUT, session.closed())
		.await
		.expect("the server never heard the close");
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
	let client = std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("client runtime");
		runtime.block_on(async move {
			let mut quic = moq_tokio::quic::Config::default();
			quic.idle_timeout = Some((TIMEOUT * 3).into());
			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.version = vec![version];
			config.bind = Some("127.0.0.1:0".parse().unwrap());
			let client = config.init(quic).expect("failed to init client");
			let connecting = client.clone().with_reconnect(false).connect(url);
			connected.await.expect("server accepted the dial");

			// The relay's order: the dial drops its session, then its client closes.
			drop(connecting);
			let close = client.close();
			// The runtime runs whatever the dropped dial sends before the wait is first polled.
			let _ = closed.await;
			close.await;
		});
	});

	let conn = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("dial timeout")
		.expect("incoming")
		.accept()
		.expect("accept")
		.await
		.expect("handshake");
	accepted.send(()).expect("client waiting for the accept");
	let err = kio::clock::timeout(TIMEOUT, conn.closed())
		.await
		.expect("the peer heard no close");
	let _ = heard.send(());
	tokio::task::spawn_blocking(move || client.join())
		.await
		.unwrap()
		.expect("client thread panicked");

	match err {
		driver::connection::Error::ApplicationClosed(close) => assert_eq!(close.reason, "client shutdown"),
		other => panic!("the link ended with {other:?}, not the client's close"),
	}
}

/// A client that finishes its track and closes before its runtime stops still delivers
/// the queued group and the track's finish, retaining its token-only grant through the drain.
#[tokio::test]
async fn quic_client_close_drains_finished_track() {
	// Several congestion windows, so the token must cover data still in flight
	// after the reconnect task has stopped.
	let payload: Vec<u8> = (0..64 * 1024).map(|i| i as u8).collect();

	let quic = moq_tokio::quic::Config::default();
	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.generate = vec!["localhost".into()];
	server_config.version = vec!["moq-lite-07".parse().unwrap()];
	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let url: url::Url = format!("moqt://localhost:{}", server.local_addr().unwrap().port())
		.parse()
		.unwrap();

	// The client gets a runtime of its own, gone as soon as the client returns: nothing
	// drives its endpoint afterwards, exactly as when a process exits.
	let (closing, started) = tokio::sync::oneshot::channel();
	let expected = payload.clone();
	let client = std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("client runtime");
		runtime.block_on(async move {
			let origin = moq_tokio::origin::spawn();
			let broadcast = origin
				.route("test", moq_net::origin::RouteOptions::default())
				.expect("failed to create broadcast");
			let mut track = broadcast
				.broadcast()
				.create_track("video", timed())
				.expect("failed to create track");

			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.version = vec!["moq-lite-07".parse().unwrap()];
			config.bind = Some("127.0.0.1:0".parse().unwrap());
			let client = config
				.init(quic)
				.expect("failed to init client")
				.with_credentials(vec!["connection".parse().unwrap(), "publish".parse().unwrap()])
				.with_publisher(origin.consume());
			let (client, connection) = connect_once(client, url).await.expect("client connect failed");

			// Write only once the server's subscription is being served.
			while track.subscription().is_none() {
				track.subscription_changed().await.expect("track closed");
			}
			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
					payload,
				))
				.expect("failed to append group");
			group.finish().expect("failed to finish group");
			let _track = track.finish().expect("failed to finish track");

			let mut close = Box::pin(connection.close());
			assert!(futures::FutureExt::now_or_never(close.as_mut()).is_none());
			closing.send(()).unwrap();
			close.await.expect("the close drains");
			client.close().await;
		});
	});

	let mut request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("no incoming connection");
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announcements = consumer.announced();
	request.auth().authorize(&moq_net::auth::Grant::default());
	let mut requests = request.requests();
	let _session = request
		.with_subscriber(origin)
		.ok()
		.await
		.expect("server handshake failed");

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

	kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announce timed out")
		.expect("origin closed");
	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("test", None))
		.await
		.expect("request timed out")
		.expect("announced broadcast resolves");
	let mut track = kio::clock::timeout(TIMEOUT, broadcast.track("video").unwrap().subscribe(None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe failed");

	started.await.expect("client started closing");
	let mut group = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("recv_group timed out")
		.expect("recv_group failed")
		.expect("track ended before the group");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("read_frame timed out")
		.expect("read_frame failed")
		.expect("group ended before the frame");
	assert!(frame.payload[..] == expected[..], "the frame arrives whole");

	let end = kio::clock::timeout(TIMEOUT, track.recv_group())
		.await
		.expect("the track end timed out");
	match end {
		Ok(None) => {}
		Ok(Some(_)) => panic!("an unexpected second group"),
		Err(err) => panic!("the track ends with {err} instead of finishing"),
	}

	tokio::task::spawn_blocking(move || client.join())
		.await
		.unwrap()
		.expect("client thread panicked");
	grants.abort();
	let _ = grants.await;
}

/// A GOAWAY leaves the old session serving its subscriptions after the replacement
/// connects, and a close then drains that predecessor too rather than dropping it.
#[tokio::test]
async fn quic_client_close_drains_migrated_predecessor() {
	// Several congestion windows, so it is still in flight when the close starts.
	let payload: Vec<u8> = (0..64 * 1024).map(|i| i as u8).collect();

	let quic = moq_tokio::quic::Config::default();
	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.generate = vec!["localhost".into()];
	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let url: url::Url = format!("moqt://localhost:{}", server.local_addr().unwrap().port())
		.parse()
		.unwrap();

	// The client's runtime is gone as soon as it returns, as when a process exits.
	let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel::<()>();
	let (migrated_tx, migrated_rx) = tokio::sync::oneshot::channel::<()>();
	let expected = payload.clone();
	let client = std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("client runtime");
		runtime.block_on(async move {
			let origin = moq_tokio::origin::spawn();
			let broadcast = origin
				.route("test", moq_net::origin::RouteOptions::default())
				.expect("failed to create broadcast");
			let mut track = broadcast
				.broadcast()
				.create_track("video", timed())
				.expect("failed to create track");

			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.bind = Some("127.0.0.1:0".parse().unwrap());
			let client = config
				.init(quic)
				.expect("failed to init client")
				.with_publisher(origin.consume());
			let connection = client.connect(url).await.expect("client connect failed");

			while track.subscription().is_none() {
				track.subscription_changed().await.expect("track closed");
			}
			subscribed_tx.send(()).unwrap();

			// Once the replacement is live, only the predecessor serves the subscription.
			let monitor = connection.monitor();
			let mut seen = monitor.state();
			while seen.connects < 2 || !matches!(seen.phase, moq_tokio::connection::Phase::Connected { .. }) {
				seen = monitor.state_changed(seen.revision).await.expect("connection stopped");
			}
			migrated_tx.send(()).unwrap();

			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
					payload,
				))
				.expect("failed to append group");
			group.finish().expect("failed to finish group");
			let _track = track.finish().expect("failed to finish track");

			connection.close().await.expect("the close drains");
			client.close().await;
		});
	});

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("no incoming connection");
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announcements = consumer.announced();
	let first = request
		.with_subscriber(origin)
		.ok()
		.await
		.expect("server handshake failed");

	kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announce timed out")
		.expect("origin closed");
	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("test", None))
		.await
		.expect("request timed out")
		.expect("announced broadcast resolves");
	let mut track = kio::clock::timeout(TIMEOUT, broadcast.track("video").unwrap().subscribe(None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe failed");

	// Receiving is what sends the subscription, so read in the background.
	let received = tokio::spawn(async move {
		let mut group = track
			.recv_group()
			.await
			.expect("recv_group failed")
			.expect("track ended before the group");
		let frame = group
			.read_frame()
			.await
			.expect("read_frame failed")
			.expect("group ended before the frame");
		(frame.payload, track.recv_group().await.map(|group| group.is_some()))
	});
	kio::clock::timeout(TIMEOUT, subscribed_rx)
		.await
		.expect("the subscription never reached the client")
		.expect("client thread panicked");

	first.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");
	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("the replacement never dialed")
		.expect("no incoming connection");
	let _second = request
		.with_subscriber(moq_tokio::origin::spawn())
		.ok()
		.await
		.expect("server handshake failed");
	kio::clock::timeout(TIMEOUT, migrated_rx)
		.await
		.expect("the client never migrated")
		.expect("client thread panicked");

	let (payload, end) = kio::clock::timeout(TIMEOUT, received)
		.await
		.expect("the track timed out")
		.expect("reader panicked");
	assert!(payload[..] == expected[..], "the frame arrives whole");
	match end {
		Ok(false) => {}
		Ok(true) => panic!("an unexpected second group"),
		Err(err) => panic!("the track ends with {err} instead of finishing"),
	}

	tokio::task::spawn_blocking(move || client.join())
		.await
		.unwrap()
		.expect("client thread panicked");
}

/// A close cuts a predecessor that cannot drain off at its handover deadline,
/// rather than holding it for the full one second close window.
#[tokio::test]
async fn quic_client_close_keeps_predecessor_handover() {
	let quic = moq_tokio::quic::Config::default();
	let mut server_config = moq_tokio::listen::Config::default();
	server_config.bind = Some("127.0.0.1:0".parse().unwrap());
	server_config.tls.generate = vec!["localhost".into()];
	let server = server_config.init(quic.clone()).expect("failed to init server");
	let mut server = server.listen().await.expect("failed to listen");
	let url: url::Url = format!("moqt://localhost:{}", server.local_addr().unwrap().port())
		.parse()
		.unwrap();

	let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel::<()>();
	let client = std::thread::spawn(move || {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("client runtime");
		runtime.block_on(async move {
			let origin = moq_tokio::origin::spawn();
			let broadcast = origin
				.route("test", moq_net::origin::RouteOptions::default())
				.expect("failed to create broadcast");
			// Never finished, so the predecessor serving it cannot drain.
			let mut track = broadcast
				.broadcast()
				.create_track("video", timed())
				.expect("failed to create track");

			let mut config = moq_tokio::connect::Config::default();
			config.tls.insecure = Some(true);
			config.bind = Some("127.0.0.1:0".parse().unwrap());
			// Well under the one second close window.
			config.goaway.handover = Some((Duration::from_millis(500)).into());
			let client = config
				.init(quic)
				.expect("failed to init client")
				.with_publisher(origin.consume());
			let connection = client.connect(url).await.expect("client connect failed");

			while track.subscription().is_none() {
				track.subscription_changed().await.expect("track closed");
			}
			subscribed_tx.send(()).unwrap();

			// Close while the old session is still inside its handover window.
			let monitor = connection.monitor();
			let mut seen = monitor.state();
			while !matches!(seen.phase, moq_tokio::connection::Phase::Migrating { .. }) {
				seen = monitor.state_changed(seen.revision).await.expect("connection stopped");
			}
			let start = kio::clock::now();
			let err = connection.close().await.expect_err("the predecessor cannot drain");
			let elapsed = start.elapsed();
			client.close().await;
			(err, elapsed)
		})
	});

	let request = kio::clock::timeout(TIMEOUT, server.accept())
		.await
		.expect("accept timed out")
		.expect("no incoming connection");
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announcements = consumer.announced();
	let first = request
		.with_subscriber(origin)
		.ok()
		.await
		.expect("server handshake failed");

	kio::clock::timeout(TIMEOUT, next_update(&mut announcements))
		.await
		.expect("announce timed out")
		.expect("origin closed");
	let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("test", None))
		.await
		.expect("request timed out")
		.expect("announced broadcast resolves");
	let mut track = kio::clock::timeout(TIMEOUT, broadcast.track("video").unwrap().subscribe(None))
		.await
		.expect("subscribe timed out")
		.expect("subscribe failed");
	// Receiving is what sends the subscription, so read in the background.
	let _received = tokio::spawn(async move { track.recv_group().await.map(|group| group.is_some()) });
	kio::clock::timeout(TIMEOUT, subscribed_rx)
		.await
		.expect("the subscription never reached the client")
		.expect("client thread panicked");

	first.goaway(moq_net::goaway::Goaway::new()).expect("send goaway");

	let (err, elapsed) = tokio::task::spawn_blocking(move || client.join())
		.await
		.unwrap()
		.expect("client thread panicked");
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

#[tokio::test]
async fn quic_raw_quic() {
	backend_test("moqt").await;
}

#[tokio::test]
async fn quic_raw_quic_no_sni() {
	no_sni_test("moqt").await;
}

#[tokio::test]
async fn quic_raw_quic_path() {
	path_test("moqt").await;
}

#[tokio::test]
async fn quic_raw_quic_moql_path() {
	path_test("moql").await;
}

#[tokio::test]
async fn quic_webtransport_path() {
	path_test("https").await;
}

#[tokio::test]
async fn quic_webtransport() {
	backend_test("https").await;
}

#[tokio::test]
async fn quic_mtls() {
	mtls_test("https", false).await;
}

#[tokio::test]
async fn quic_mtls_required() {
	mtls_test("https", true).await;
}

#[tokio::test]
async fn quic_sni_certificate() {
	sni_test().await;
}

#[tokio::test]
async fn quic_cert_sources() {
	cert_sources_test().await;
}

#[cfg(feature = "watch")]
#[tokio::test]
async fn quic_cert_reload() {
	reload_test().await;
}

// ── qlog ────────────────────────────────────────────────────────────

/// Run a connect through `connect_test` with qlog capture on, and return the trace
/// files it left behind.
///
/// Both ends write into one directory, so this covers the client and server paths
/// at once. Each endpoint writes one file.
async fn qlog_test(scheme: &str) -> Vec<std::path::PathBuf> {
	let dir = tempfile::tempdir().expect("failed to create tempdir");

	let mut quic = moq_tokio::quic::Config::default();
	quic.qlog = Some(dir.path().to_path_buf());

	connect_test(ConnectTest {
		scheme,
		bind: "[::]:0",
		client_bind: None,
		authority: "localhost",
		path: "",
		expect_path: None,
		expect_authority: None,
		quic,
		payload: b"hello",
	})
	.await;

	let traces: Vec<_> = std::fs::read_dir(dir.path())
		.expect("failed to read qlog dir")
		.map(|entry| entry.expect("failed to read qlog entry").path())
		.collect();

	for trace in &traces {
		// qlog streams JSON-SEQ (RFC 7464): each record is a 0x1e separator then
		// JSON, the first being the qlog header. Checking the bytes rather than just the
		// length catches a writer that was buffered and never flushed.
		let raw = std::fs::read(trace).expect("failed to read trace");
		let header = raw.split(|&b| b == b'\n').next().unwrap_or_default();
		let header = String::from_utf8_lossy(header);

		assert!(
			header.starts_with('\u{1e}'),
			"qlog trace {} is not JSON-SEQ: {header:?}",
			trace.display()
		);
		assert!(
			header.contains("JSON-SEQ"),
			"qlog trace {} has no qlog header: {header:?}",
			trace.display()
		);
		assert!(
			raw.iter().filter(|&&b| b == 0x1e).count() > 1,
			"qlog trace {} has a header but no events",
			trace.display()
		);
	}

	traces
}

#[tokio::test]
async fn quic_qlog() {
	let traces = qlog_test("moqt").await;
	assert!(!traces.is_empty(), "expected at least one trace");
}

/// Dial once and hand back the client with its connection.
///
/// These tests want a single transport, so reconnecting is off: there is nothing
/// left to redial, and dropping the connection closes the transport because it
/// holds the last session clone.
///
/// The client comes back because it owns the transport endpoint, and the caller
/// has to outlive the connection it just got.
async fn connect_once(
	client: moq_tokio::Client,
	url: url::Url,
) -> moq_tokio::Result<(moq_tokio::Client, moq_tokio::Connection)> {
	let connection = client.clone().with_reconnect(false).connect(url).await?;
	Ok((client, connection))
}

// ── flow control ────────────────────────────────────────────────────

/// Run a connect with the stream and send windows pinned well under the payload, so
/// the frame only arrives if the receiver keeps issuing stream credit as it drains.
/// The connection window sits at the smallest that fits the largest message, which
/// holds its credit until it is complete.
///
/// The size is the point: a frame that fits inside one window would pass whether or
/// not the setting ever reached the backend.
async fn window_test(scheme: &str) {
	let mut quic = moq_tokio::quic::Config::default();
	quic.receive_window = Some(moq_net::transport::MIN_RECEIVE_WINDOW);
	quic.stream_receive_window = Some(16 * 1024);
	quic.send_window = Some(32 * 1024);

	let payload: Vec<u8> = (0..256 * 1024).map(|i| i as u8).collect();

	connect_test(ConnectTest {
		scheme,
		bind: "[::]:0",
		client_bind: None,
		authority: "localhost",
		path: "",
		expect_path: Some(""),
		expect_authority: Some(Some("localhost")),
		quic,
		payload: &payload,
	})
	.await;
}

#[tokio::test]
async fn quic_windows() {
	window_test("moqt").await;
}

/// The next route and whether it is active.
async fn next_update(announced: &mut moq_net::announce::Consumer) -> Option<(moq_net::announce::Announce, bool)> {
	match announced.next().await? {
		moq_net::announce::Event::Present(route) => Some((route, true)),
		moq_net::announce::Event::Absent(route) => Some((route, false)),
		event => panic!("unexpected announce event {event:?}"),
	}
}
