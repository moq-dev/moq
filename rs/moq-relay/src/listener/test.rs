use super::*;
use moq_tokio::accept::Failure;

/// The wrapper has to survive a real accept, since everything above it is
/// generic over `Address` and a mismatch only shows up at the serve call.
#[tokio::test]
async fn accepts_a_connection_and_reports_health() {
	let bound = moq_tokio::bind::tcp("127.0.0.1:0".parse().unwrap()).unwrap();
	let addr = bound.local_addr().unwrap();
	let health = Health::new("test");
	let listener = Listener::new(bound, health.clone(), None, source::Limit::pre_handshake()).unwrap();

	assert_eq!(listener.get_local_addr().unwrap().0, addr);

	let connect = tokio::spawn(crate::task::boxed(
		async move { TcpStream::connect(addr).await.unwrap() },
	));
	let (accepted, peer) = listener.accept_stream().await.unwrap();
	let client = connect.await.unwrap();

	assert_eq!(peer.0, client.local_addr().unwrap());
	assert!(accepted.stream.nodelay().unwrap());
	for &failure in Failure::ALL {
		assert_eq!(health.failures(failure), 0, "{failure} on a healthy accept");
	}
	assert_eq!(health.stalled(), None);
}

/// Request `/` over `stream`, then keep the connection open until the server closes it.
async fn exchange(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> String {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	stream
		.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
		.await
		.unwrap();
	let mut response = String::new();
	kio::clock::timeout(Duration::from_secs(10), stream.read_to_string(&mut response))
		.await
		.expect("an idle connection outlived the timeout")
		.unwrap();
	response
}

fn hello() -> axum::Router {
	axum::Router::new().route("/", axum::routing::get(|| async { "hello" }))
}

/// The public server answers and then closes an idle connection, on each socket it takes.
/// Real sockets, so this runs on the wall clock.
#[tokio::test]
async fn server_answers_and_closes_idle_connections() {
	kio::clock::host_time();
	let timeout = Some(Duration::from_millis(200));

	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let addr = listener.local_addr().unwrap();
	let serving = tokio::spawn(crate::task::boxed(
		Server::tcp(listener).with_timeout(timeout).serve(hello()),
	));
	let response = exchange(TcpStream::connect(addr).await.unwrap()).await;
	assert!(response.ends_with("hello"), "{response}");
	serving.abort();

	#[cfg(unix)]
	{
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("http.sock");
		let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let serving = tokio::spawn(crate::task::boxed(
			Server::unix(listener).with_timeout(timeout).serve(hello()),
		));
		let response = exchange(tokio::net::UnixStream::connect(&path).await.unwrap()).await;
		assert!(response.ends_with("hello"), "{response}");
		serving.abort();
	}
}

/// A route on the public TCP server sees the address its client connected from.
#[tokio::test]
async fn tcp_routes_extract_the_client_address() {
	use axum::extract::ConnectInfo;
	kio::clock::host_time();
	let app = axum::Router::new().route(
		"/",
		axum::routing::get(|ConnectInfo(remote): ConnectInfo<SocketAddr>| async move { remote.to_string() }),
	);
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let addr = listener.local_addr().unwrap();
	let timeout = Some(Duration::from_millis(200));
	let serving = tokio::spawn(crate::task::boxed(
		Server::tcp(listener).with_timeout(timeout).serve(app),
	));

	let client = TcpStream::connect(addr).await.unwrap();
	let local = client.local_addr().unwrap().to_string();
	let response = exchange(client).await;
	assert!(response.ends_with(&local), "{response}");
	serving.abort();
}

/// Request `/` over `stream`, leaving the connection open.
async fn request(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	stream
		.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
		.await
		.unwrap();
	let mut response = Vec::new();
	while !response.ends_with(b"hello") {
		response.push(stream.read_u8().await.expect("the listener closed the connection"));
	}
}

/// Wait for the listener to close `stream`, which has requested nothing.
async fn shed(mut stream: impl AsyncRead + Unpin) {
	use tokio::io::AsyncReadExt;
	let read = kio::clock::timeout(Duration::from_secs(10), stream.read_u8()).await;
	read.expect("a connection past the bound was left open")
		.expect_err("nothing was requested");
}

/// Connections yet to send a request are bounded per source, so one host's stalls leave the
/// others served, and a request frees the place while its connection stays open.
///
/// Linux alone answers on all of `127.0.0.0/8`, which is where the second source comes from.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stalled_connections_are_bounded_per_source() {
	kio::clock::host_time();

	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let addr = listener.local_addr().unwrap();
	listener.set_nonblocking(true).unwrap();
	let config = Config {
		health: Health::new("test"),
		shutdown: None,
		timeout: None,
		pre_handshake: source::Limit::pre_handshake(),
	};
	let http = server(listener, config, DefaultAcceptor::new()).unwrap();
	let serving = tokio::spawn(crate::task::boxed(http.serve(hello().into_make_service())));
	let connect = async || {
		let socket = tokio::net::TcpSocket::new_v4().unwrap();
		socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
		socket.connect(addr).await.unwrap()
	};

	let mut stalled = Vec::new();
	for _ in 0..32 {
		stalled.push(connect().await);
	}
	shed(connect().await).await;
	request(&mut TcpStream::connect(addr).await.unwrap()).await;

	// One request each frees every place, though all 32 stay connected.
	for stream in &mut stalled {
		request(stream).await;
	}
	let mut again = Vec::new();
	for _ in 0..32 {
		again.push(connect().await);
	}
	shed(connect().await).await;
	request(&mut again[31]).await;
	for stream in &mut stalled {
		request(stream).await;
	}
	serving.abort();
}

/// The public server bounds one source's stalled connections unless told its clients share an
/// address.
#[tokio::test]
async fn server_bounds_stalled_connections_per_source_by_default() {
	kio::clock::host_time();

	for limited in [true, false] {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = listener.local_addr().unwrap();
		let mut server = Server::tcp(listener);
		if !limited {
			server = server.without_source_limit();
		}
		let serving = tokio::spawn(crate::task::boxed(server.serve(hello())));

		let mut stalled = Vec::new();
		for _ in 0..32 {
			stalled.push(TcpStream::connect(addr).await.unwrap());
		}
		let mut next = TcpStream::connect(addr).await.unwrap();
		if limited {
			shed(next).await;
		} else {
			request(&mut next).await;
		}
		serving.abort();
	}
}
