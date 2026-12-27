use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;
use crate::quic;

/// A worker to run a test on, or `None` where the kernel has no io_uring.
fn worker() -> Option<crate::Worker> {
	match crate::Worker::new(crate::Config::default()) {
		Ok(worker) => Some(worker),
		Err(crate::Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring test: {reason}");
			None
		}
		Err(err) => panic!("worker setup failed: {err}"),
	}
}

/// A client's TLS settings, and those of the server it trusts.
fn tls() -> (rustls::ClientConfig, rustls::ServerConfig) {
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
	(client_tls, server_tls)
}

/// What arrived before a close stays readable for as long as a handle is left, and goes with the
/// last one rather than with the closing period.
#[test]
fn a_closed_connection_keeps_unread_data_only_for_its_handles() {
	kio::clock::host_time();
	let Some(mut worker) = worker() else { return };
	let (client_tls, server_tls) = tls();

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

/// Capture this thread's logs as `filter` says.
fn capture(filter: tracing_subscriber::filter::Targets) -> (Logs, tracing::subscriber::DefaultGuard) {
	use tracing_subscriber::layer::SubscriberExt;

	// With one subscriber registered, tracing asks the thread that first reaches a callsite whether
	// it is on, which another test's thread would answer for this one.
	let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());
	let logs = Logs::default();
	let writer = logs.clone();
	let layer = tracing_subscriber::fmt::layer()
		.with_ansi(false)
		.with_writer(move || writer.clone());
	let subscriber = tracing_subscriber::registry().with(filter).with(layer);
	(logs, tracing::subscriber::set_default(subscriber))
}

#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

impl Logs {
	fn text(&self) -> String {
		String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
	}
}

impl std::io::Write for Logs {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().write(buf)
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// What kuic logs while it takes a packet in names the connection, by the ID both ends know it by.
#[test]
fn packets_received_are_logged_under_their_connection() {
	kio::clock::host_time();
	let Some(mut worker) = worker() else { return };
	let (client_tls, server_tls) = tls();
	let filter = tracing_subscriber::filter::Targets::new()
		.with_target("moq_uring", tracing::Level::INFO)
		.with_target("kuic::connection", tracing::Level::TRACE);
	let (logs, _guard) = capture(filter);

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
	let cid = worker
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
			let mut stream = conn.open_uni(Default::default()).await.unwrap();
			stream.write_all(&b"hello"[..]).await.unwrap();
			peer.accept_uni().await.unwrap();
			let cid = conn.shared.conn.borrow().orig_dst_cid();
			assert_eq!(peer.shared.conn.borrow().orig_dst_cid(), cid);
			cid
		})
		.unwrap();

	let logs = logs.text();
	let received: Vec<&str> = logs.lines().filter(|line| line.contains("got stream frame")).collect();
	assert!(!received.is_empty(), "{logs}");
	let named = format!("drive{{cid={cid}}}:");
	assert!(received.iter().all(|line| line.contains(&named)), "{logs}");
}

/// What kuic warns about while the driver runs names the connection at the default level.
#[test]
fn driver_warnings_are_logged_under_their_connection() {
	/// Accept the trace header, then fail every event, each of which kuic warns about.
	#[derive(Default)]
	struct FullDisk {
		header_written: bool,
	}

	impl std::io::Write for FullDisk {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			if self.header_written {
				return Err(std::io::ErrorKind::StorageFull.into());
			}
			self.header_written = buf.ends_with(b"\n");
			Ok(buf.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	kio::clock::host_time();
	let Some(mut worker) = worker() else { return };
	let (client_tls, _) = tls();
	let (logs, _guard) = capture(tracing_subscriber::filter::Targets::new().with_default(tracing::Level::INFO));

	let handle = worker.handle();
	let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let remote = socket.local_addr().unwrap();
	let socket = Rc::new(handle.udp(socket, udp::Config::default()).unwrap());

	// Straight to kuic, as our own qlog sink never fails a write.
	let mut config = kuic::client::Config::new(Arc::new(client_tls));
	let mut qlog = kuic::transport::qlog::Config::default();
	qlog.writer = Some(Box::new(FullDisk::default()));
	config.transport.qlog = qlog.into_stream();
	let mut endpoint = kuic::endpoint::Endpoint::new(Default::default(), true).unwrap();
	let dial = kuic::endpoint::Dial {
		config: &config,
		remote,
		server_name: "localhost",
	};
	let (key, conn) = endpoint.connect(kio::clock::now(), dial).unwrap();
	let cid = conn.orig_dst_cid();
	let (_shared, driver) = launch(&socket.owner(), socket.clone(), Weak::new(), key, conn);
	worker
		.block_on(async move {
			let mut driver = std::pin::pin!(driver);
			kio::wait(|waiter| {
				assert!(waiter.poll_future(driver.as_mut()).is_pending());
				Poll::Ready(())
			})
			.await;
		})
		.unwrap();

	let logs = logs.text();
	let named = format!("drive{{cid={cid}}}:");
	assert!(
		logs.lines()
			.any(|line| line.contains(&named) && line.contains("could not emit qlog event")),
		"{logs}"
	);
}
