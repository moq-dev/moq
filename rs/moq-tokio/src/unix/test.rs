use super::*;

/// A Unix peer has no address, so the total alone bounds the handshakes in flight.
#[tokio::test]
async fn stalled_handshakes_are_bounded() {
	use tokio::io::AsyncReadExt;

	kio::clock::host_time();
	let dir = tempfile::tempdir_in("/tmp").unwrap();
	let path = dir.path().join("relay.sock");
	let mut listener = Listener::bind(&path).await.unwrap();
	listener.pre_handshake = crate::source::Limit::new(Some(2), None, None);

	let _clients = [
		tokio::net::UnixStream::connect(&path).await.unwrap(),
		tokio::net::UnixStream::connect(&path).await.unwrap(),
	];
	let first = listener.accept_pending(None).await;
	let _second = listener.accept_pending(None).await;

	// The next is closed rather than returned, and the listener keeps accepting.
	let mut shed = tokio::net::UnixStream::connect(&path).await.unwrap();
	let mut byte = [0; 1];
	tokio::select! {
		_ = listener.accept_pending(None) => panic!("a handshake started past the bound"),
		read = shed.read(&mut byte) => assert_eq!(read.unwrap(), 0),
	}

	drop(first);
	let _client = tokio::net::UnixStream::connect(&path).await.unwrap();
	let _third = listener.accept_pending(None).await;
}
