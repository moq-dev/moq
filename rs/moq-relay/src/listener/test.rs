use super::*;
use moq_tokio::accept::Failure;

/// The wrapper has to survive a real accept, since everything above it is
/// generic over `Address` and a mismatch only shows up at the serve call.
#[tokio::test]
async fn accepts_a_connection_and_reports_health() {
	let bound = moq_tokio::bind::tcp("127.0.0.1:0".parse().unwrap()).unwrap();
	let addr = bound.local_addr().unwrap();
	let health = Health::new("test");
	let listener = Listener::new(bound, health.clone(), None).unwrap();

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
