//! TCP teardown with a caller holding a duplicate descriptor through socket statistics.
#![cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios"))]

use qmux::{Config, Session, Version, tcp, transport::Stream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn half_closed_peer_receives_fin_with_retained_stats() {
	kio::clock::host_time();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
	let (mut peer, _) = listener.accept().await.unwrap();
	let client = client.into_std().unwrap();
	let mut probe = TcpStream::from_std(client.try_clone().unwrap()).unwrap();
	let client = TcpStream::from_std(client).unwrap();
	let stats = tcp::stats(&client).unwrap();
	let transport = Stream::new(client).with_socket_stats(stats.clone());
	let config = Config::new(Version::QMux02);
	let (client, server) = tokio::join!(
		Session::connect(transport, config.clone()),
		Session::accept(Stream::new(&mut peer), config),
	);
	let (_session, driver) = client.unwrap();
	drop(server.unwrap());

	// Wait for FIN before cancelling the driver, bypassing the transport's graceful shutdown.
	peer.shutdown().await.unwrap();
	probe.read_to_end(&mut Vec::new()).await.unwrap();
	drop(probe);
	drop(driver);
	kio::clock::timeout(std::time::Duration::from_secs(5), peer.read_to_end(&mut Vec::new()))
		.await
		.expect("peer never received FIN")
		.unwrap();
	drop(stats);
}
