//! The server a client's TLS dial verified, read back from its [`moq_tokio::Connection`].

use crate::support::*;

/// The CA's SHA-256 fingerprint the way a server reports its own certificate, independently
/// of lineage.
fn fingerprint(pem: &Pem) -> String {
	let mut served = moq_tokio::tls::Listen::default();
	served.cert = vec![pem.cert.clone()];
	served.key = vec![pem.key.clone()];
	served.load().unwrap().certificates().fingerprints().remove(0)
}

/// Accept and serve every session `server` hands over until the test ends.
fn serve(mut server: moq_tokio::Listener) {
	tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			tokio::spawn(async move {
				if let Ok(session) = request.ok().await {
					let _ = session.closed().await;
				}
			});
		}
	});
}

/// Dial `url` once, without reconnecting.
async fn dial(client: &moq_tokio::Client, url: String) -> moq_tokio::Connection {
	let connection = client
		.clone()
		.with_reconnect(false)
		.connect(url.parse::<url::Url>().unwrap());
	within(&url, connection)
		.await
		.unwrap_or_else(|err| panic!("{url}: {err}"))
}

/// Every TLS transport reports the server certificate its handshake verified against a
/// private CA, tracing it to that CA even though the server never sent it.
#[tokio::test]
async fn a_verified_dial_reports_the_server() {
	kio::clock::host_time(); // real sockets
	let pki = Authority::new();

	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tcp.tls = Some(true);
	listen.tls.cert = vec![pki.server.cert.clone()];
	listen.tls.key = vec![pki.server.key.clone()];
	let server = listen.init(Default::default()).unwrap();
	let leaf = server.certificates().fingerprints().remove(0);
	let server = server.listen().await.unwrap();
	let quic = server.local_addr().unwrap().port();
	let tcp = server.tcp_local_addr().unwrap().port();
	serve(server);

	let mut connect = moq_tokio::connect::Config::default();
	connect.tls.root = vec![pki.ca.cert.clone()];
	connect.tls.system_roots = Some(false);
	// Dial the IP while verifying the leaf's `localhost` name.
	connect.tls.host_name = Some("localhost".to_string());
	let client = connect.init(Default::default()).unwrap();

	for url in [
		format!("moqt://127.0.0.1:{quic}/"),
		format!("https://127.0.0.1:{quic}/"),
		format!("tls://127.0.0.1:{tcp}/"),
	] {
		let connection = dial(&client, url.clone()).await;
		let identity = connection
			.live()
			.unwrap()
			.peer_identity
			.unwrap_or_else(|| panic!("{url}: no server identity"));
		assert_eq!(identity.fingerprint().as_ref(), Some(&leaf), "{url}");
		assert_eq!(identity.name().as_deref(), Some("localhost"), "{url}");
		assert_eq!(
			identity.lineage().unwrap(),
			vec![leaf.clone(), fingerprint(&pki.ca)],
			"{url}"
		);
	}
}

/// A dial whose configured trust authenticated nothing reports no server, even though
/// its handshake saw a certificate.
#[tokio::test]
async fn an_unauthenticated_dial_reports_no_server() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	kio::clock::host_time(); // real sockets
	let pki = Authority::new();

	// The `http://` dial below fetches its pin over TCP on the QUIC listener's port number, so
	// hold a TCP port first and bind QUIC on the same number, retrying if UDP has it taken.
	let (http, server) = 'bound: {
		for _ in 0..16 {
			let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let mut listen = moq_tokio::listen::Config::default();
			listen.bind = Some(moq_tokio::listen::Bind::Addr(http.local_addr().unwrap()));
			listen.tls.cert = vec![pki.server.cert.clone()];
			listen.tls.key = vec![pki.server.key.clone()];
			if let Ok(server) = listen.init(Default::default()) {
				break 'bound (http, server);
			}
		}
		panic!("no port free on both TCP and UDP");
	};
	let fingerprint = server.certificates().fingerprints().remove(0);
	let server = server.listen().await.unwrap();
	let quic = server.local_addr().unwrap().port();
	serve(server);

	// Verification disabled.
	let mut insecure = moq_tokio::connect::Config::default();
	insecure.tls.insecure = Some(true);
	let insecure = insecure.init(Default::default()).unwrap();
	let connection = dial(&insecure, format!("moqt://127.0.0.1:{quic}/")).await;
	let live = connection.live().unwrap();
	assert!(live.peer_identity.is_none(), "insecure verified a server");

	// An `http://` dial pins the fingerprint a plaintext fetch returned.
	tokio::spawn(async move {
		while let Ok((mut stream, _)) = http.accept().await {
			let mut buf = [0; 1024];
			let _ = stream.read(&mut buf).await;
			let response = format!(
				"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{fingerprint}",
				fingerprint.len()
			);
			let _ = stream.write_all(response.as_bytes()).await;
		}
	});
	let mut bootstrap = moq_tokio::connect::Config::default();
	// Keep the fallback off this fake HTTP server, so QUIC carries the session.
	bootstrap.websocket.enabled = Some(false);
	let bootstrap = bootstrap.init(Default::default()).unwrap();
	let connection = dial(&bootstrap, format!("http://127.0.0.1:{quic}/")).await;
	let live = connection.live().unwrap();
	assert_eq!(live.transport, moq_tokio::Transport::WebTransport);
	assert!(
		live.peer_identity.is_none(),
		"a fingerprint fetched over plaintext verified a server"
	);

	// Plaintext transports carry no certificate at all.
	let ws = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
		.await
		.unwrap();
	let ws_port = ws.local_addr().unwrap().port();
	let mut plain = moq_tokio::server::Config::default();
	plain.websocket = Some(ws);
	plain.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	let plain = plain.init_streams().unwrap().listen().await.unwrap();
	let tcp = plain.tcp_local_addr().unwrap().port();
	serve(plain);
	let client = moq_tokio::connect::Config::default().init(Default::default()).unwrap();
	for url in [format!("tcp://127.0.0.1:{tcp}/"), format!("ws://127.0.0.1:{ws_port}/")] {
		let connection = dial(&client, url.clone()).await;
		let live = connection.live().unwrap_or_else(|| panic!("{url}"));
		assert!(live.peer_identity.is_none(), "{url}: plaintext verified a server");
	}
}

/// One listener admits anonymous clients and reports only a presented client's leaf.
#[tokio::test]
async fn any_client_cert_reports_the_dialers_fingerprint() {
	kio::clock::host_time(); // real sockets
	let mut listen = moq_tokio::listen::Config::default();
	listen.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tcp.tls = Some(true);
	let mut tls = moq_tokio::tls::Listen::default();
	tls.generate = vec!["localhost".into()];
	tls.client_auth = moq_tokio::tls::ClientAuth::Any { require: false };
	let mut config = moq_tokio::server::Config::default();
	config.listen = listen;
	config.tls = Some(tls.load().unwrap());
	let mut server = config.init().unwrap().listen().await.unwrap();
	let quic = server.local_addr().unwrap().port();
	let tcp = server.tcp_local_addr().unwrap().port();

	for identity in [Some(moq_tokio::tls::Identity::generate(["client"]).unwrap()), None] {
		let expected = identity.as_ref().map(|id| id.fingerprint().to_owned());
		let mut tls = moq_tokio::tls::Connect::default();
		tls.trust = moq_tokio::tls::Trust::Insecure;
		tls.identity = identity.map(Into::into).unwrap_or_default();
		let mut config = moq_tokio::client::Config::default();
		config.tls = Some(tls);
		let client = config.init().unwrap();
		for url in [
			format!("moqt://127.0.0.1:{quic}/"),
			format!("https://127.0.0.1:{quic}/"),
			format!("tls://127.0.0.1:{tcp}/"),
		] {
			let accept = async {
				let request = server.accept().await.unwrap();
				assert_eq!(
					request.peer_identity().map(|peer| peer.fingerprint().unwrap()),
					expected,
					"{url}"
				);
				request.ok().await.unwrap()
			};
			let (_session, _connection) = tokio::join!(accept, dial(&client, url.clone()));
		}
	}
}
