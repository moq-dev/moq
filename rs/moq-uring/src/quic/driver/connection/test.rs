use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;
use crate::quic;

/// What arrived before a close stays readable for as long as a handle is left, and goes with the
/// last one rather than with the closing period.
#[test]
fn a_closed_connection_keeps_unread_data_only_for_its_handles() {
	kio::clock::host_time();
	let mut worker = match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => worker,
		Err(crate::Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	let mut server_tls = rustls::ServerConfig::builder_with_provider(moq_crypto::provider::provider())
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![cert.der().clone()],
			PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
		)
		.unwrap();
	server_tls.alpn_protocols = vec![b"test".to_vec()];
	let mut client_tls = rustls::ClientConfig::builder_with_provider(moq_crypto::provider::provider())
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	client_tls.alpn_protocols = vec![b"test".to_vec()];

	let handle = worker.handle();
	let socket = || {
		let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		handle.udp(socket, udp::Config::default()).unwrap()
	};
	let server = quic::Endpoint::new(
		quic::endpoint::Config::default().with_server(quic::server::Config::new(Arc::new(server_tls))),
		socket(),
	)
	.unwrap();
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), socket()).unwrap();
	let timer = handle.clone();
	worker
		.block_on(async move {
			let conn = client
				.connect(
					&quic::client::Config::new(Arc::new(client_tls)),
					server.local_addr(),
					"localhost",
				)
				.await
				.unwrap();
			let peer = server.accept().await.unwrap();
			let mut streams = Vec::new();
			for _ in 0..2 {
				let mut stream = conn.open_uni(Default::default()).await.unwrap();
				stream.write_all(&b"unread"[..]).await.unwrap();
				streams.push(stream);
			}
			for _ in 0..2 {
				conn.send_datagram(Bytes::from_static(b"unread"), Default::default())
					.unwrap();
			}
			let accepted = peer.accept_uni().await.unwrap();
			let id = accepted.id();
			let mut settle = crate::Timer::after(&timer, Duration::from_millis(100));
			kio::wait(|waiter| settle.poll(waiter)).await;

			conn.close(VarInt::from_u32(0), "done");
			peer.closed().await;
			assert_eq!(peer.recv_datagram().await.unwrap(), "unread");

			let shared = peer.shared.clone();
			drop(peer);
			drop(accepted);
			let mut conn = shared.conn.borrow_mut();
			let waiter = kio::Waiter::noop();
			assert!(conn.recv_stream(id).stop(VarInt::from_u32(0)).is_err());
			assert!(matches!(conn.datagrams().poll_recv(&waiter), Poll::Ready(Err(_))));
			assert!(matches!(
				conn.streams().poll_accept(&waiter, Dir::Uni),
				Poll::Ready(Err(_))
			));
		})
		.unwrap();
}
