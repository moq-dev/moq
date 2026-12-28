use super::*;

#[test]
fn authority_matches_only_the_local_address_and_port() {
	for (local, authority, expected) in [
		("127.0.0.1:80", "127.0.0.1", true),
		("127.0.0.1:80", "LOCALHOST", true),
		("127.0.0.1:80", "localhost:", false),
		("127.0.0.1:80", "localhost:invalid", false),
		("127.0.0.1:80", "127.0.0.1:65536", false),
		("127.0.0.1:80", "user@127.0.0.1", false),
		("127.0.0.1:9101", "127.0.0.2:9101", false),
		("192.0.2.1:9101", "localhost:9101", false),
		("[::1]:80", "[::1]", true),
		("[::1]:9101", "[0:0:0:0:0:0:0:1]:9101", true),
		("[::ffff:127.0.0.1]:9101", "127.0.0.1:9101", true),
		("[::ffff:127.0.0.1]:9101", "localhost:9101", true),
		("[::ffff:192.0.2.1]:9101", "localhost:9101", false),
	] {
		assert_eq!(
			owns_authority(&authority.parse().unwrap(), local.parse().unwrap()),
			expected,
			"{local}, {authority}"
		);
	}
}

#[tokio::test]
async fn internal_http2_checks_authority_without_a_host_header() {
	let internal = Internal::new(
		Config {
			listen: Some("127.0.0.1:0".parse().unwrap()),
		},
		moq_net::stats::Registry::disabled(),
	)
	.bind()
	.unwrap();
	let addr = internal.addr().unwrap();
	let app = internal.routes();
	let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
	let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
	let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
	let connection = tokio::spawn(crate::task::boxed(connection));
	for (authority, host, origin, expected) in [
		(addr.to_string(), None, None, StatusCode::OK),
		("evil.example".into(), None, None, StatusCode::FORBIDDEN),
		(addr.to_string(), Some("evil.example"), None, StatusCode::FORBIDDEN),
		(addr.to_string(), None, Some("null"), StatusCode::FORBIDDEN),
	] {
		let mut request = http::Request::builder().uri(format!("http://{authority}/sessions"));
		if let Some(host) = host {
			request = request.header(http::header::HOST, host);
		}
		if let Some(origin) = origin {
			request = request.header(http::header::ORIGIN, origin);
		}
		let (response, _) = client.send_request(request.body(()).unwrap(), true).unwrap();
		assert_eq!(
			response.await.unwrap().status(),
			expected,
			"{authority}, host={host:?}, origin={origin:?}"
		);
	}
	connection.abort();
	assert!(connection.await.unwrap_err().is_cancelled());
	server.abort();
	assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn internal_requests_require_the_listener_authority_and_no_origin() {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	for listen in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
		let internal = Internal::new(
			Config {
				listen: Some(listen.parse().unwrap()),
			},
			moq_net::stats::Registry::disabled(),
		)
		.bind()
		.unwrap();
		let bound = internal.addr().unwrap();
		let ip = if bound.is_ipv4() { "127.0.0.1" } else { "::1" };
		let addr = net::SocketAddr::new(ip.parse().unwrap(), bound.port());
		let app = internal
			.routes()
			.merge(Router::new().route("/embedder", get(async || "embedded")));
		let server = tokio::spawn(crate::task::boxed(internal.serve(app)));
		for (method, path, headers, expected) in [
			("GET", "/sessions", format!("Host: {addr}\r\n"), 200),
			("POST", "/sessions/revalidate", format!("Host: {addr}\r\n"), 200),
			("GET", "/health", format!("Host: {addr}\r\n"), 200),
			// An embedder's routes answer on the same listener as the built-in ones.
			("GET", "/embedder", format!("Host: localhost:{}\r\n", addr.port()), 200),
			(
				"POST",
				"/sessions/revalidate",
				format!("Host: {addr}\r\nOrigin: https://evil.example\r\n"),
				403,
			),
			(
				"POST",
				"/sessions/revalidate",
				format!("Host: {addr}\r\nOrigin: null\r\n"),
				403,
			),
			(
				"GET",
				"/sessions",
				format!("Host: evil.example:{}\r\n", addr.port()),
				403,
			),
			(
				"GET",
				"/embedder",
				format!("Host: evil.example:{}\r\n", addr.port()),
				403,
			),
			("GET", "/health", format!("Host: {addr}\r\nOrigin: \r\n"), 403),
			("GET", "/sessions", "Host: 192.0.2.1:9101\r\n".into(), 403),
			("GET", "/sessions", format!("Host: {ip}\r\n"), 403),
			("GET", "/sessions", String::new(), 403),
			("GET", "/sessions", format!("Host: {addr}\r\nHost: {addr}\r\n"), 403),
			("GET", "http://evil.example/sessions", format!("Host: {addr}\r\n"), 403),
		] {
			let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
			socket
				.write_all(
					format!("{method} {path} HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n")
						.as_bytes(),
				)
				.await
				.unwrap();
			let mut response = String::new();
			socket.read_to_string(&mut response).await.unwrap();
			assert!(
				response.starts_with(&format!("HTTP/1.1 {expected} ")),
				"listen={listen}, {method} {path}, {headers:?}: {response}"
			);
		}
		server.abort();
		assert!(server.await.unwrap_err().is_cancelled());
	}
}

/// An unconfigured listener leaves `serve` pending rather than resolving, so
/// dropping it into a `select!` disables the listener instead of completing
/// an arm immediately and tearing the rest of the process down with it.
#[tokio::test(start_paused = true)]
async fn serve_stays_pending_without_a_listen_address() {
	let internal = Internal::new(Config::default(), moq_net::stats::Registry::disabled());
	let app = internal.routes();

	let elapsed = kio::clock::timeout(std::time::Duration::from_secs(60), internal.serve(app)).await;
	assert!(elapsed.is_err(), "serve resolved with no listen address configured");
}

#[tokio::test]
async fn nodes_endpoint_reads_the_attached_cluster() {
	let mut state = Internal::new(Config::default(), moq_net::stats::Registry::disabled()).state;
	let Json(detached) = serve_nodes(State(state.clone())).await;
	assert!(detached.peers.is_empty());

	let nodes = crate::nodes::Nodes::default();
	let _connection = nodes.dial(&crate::cluster::PeerKey::canonicalize("https://relay-b.example/"));
	state.nodes = Some(nodes.observer());
	let Json(snapshot) = serve_nodes(State(state)).await;
	assert_eq!(snapshot, nodes.observer().snapshot());
	assert_eq!(snapshot.peers[0].url, "https://relay-b.example/");
}
