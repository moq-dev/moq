use std::{
	io::{self, IoSliceMut},
	net::{Ipv4Addr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Waker},
};

use rcgen::CertifiedKey;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

const SESSION: VarInt = VarInt::from_u32(0);

/// The accept state of a session on `conn` that no handshake preceded.
fn session_accept(conn: crate::quic::driver::connection::Connection) -> SessionAccept {
	SessionAccept::new(conn, SESSION, Arc::new(CloseReason::new(false)), Sorter::default())
}

#[derive(Debug, Default)]
struct Gate {
	blocked: AtomicBool,
	attempted: tokio::sync::Notify,
	wakers: Mutex<Vec<Waker>>,
}

#[derive(Debug)]
struct Socket {
	inner: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket>,
	gate: Arc<Gate>,
}

impl crate::quic::driver::endpoint::AsyncUdpSocket for Socket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [kuic_sock::udp::RecvMeta],
	) -> Poll<io::Result<usize>> {
		self.inner.poll_recv(cx, bufs, meta)
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		if self.gate.blocked.load(Ordering::SeqCst) {
			self.gate.attempted.notify_one();
			return Err(io::ErrorKind::WouldBlock.into());
		}
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		let mut wakers = self.gate.wakers.lock().unwrap();
		if self.gate.blocked.load(Ordering::SeqCst) {
			if !wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
				wakers.push(cx.waker().clone());
			}
			return Poll::Pending;
		}
		drop(wakers);
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}
}

/// A connected client and server QUIC connection, plus the endpoints that drive them.
async fn pair() -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
) {
	let (client, server, endpoints, _) = gated_pair().await;
	(client, server, endpoints)
}

#[tokio::test]
#[tracing_test::traced_test]
async fn connect_credentials_stay_out_of_traces() {
	let (client, server, _endpoints) = pair().await;
	let url: url::Url = "https://localhost/room?jwt=url-credential".parse().unwrap();
	let mut request = ConnectRequest::new(url);
	request
		.headers
		.append(http::header::AUTHORIZATION, "Bearer header-credential".parse().unwrap());
	request
		.headers
		.append(http::header::COOKIE, "session=cookie-credential".parse().unwrap());
	let accept = async {
		let request = crate::quic::web::Connecting::accept(&server).await.unwrap();
		assert_eq!(request.headers[http::header::COOKIE], "session=cookie-credential");
		request.respond(http::StatusCode::OK).await.unwrap()
	};
	let (client, server) = tokio::join!(Connected::open(&client, request), accept);
	assert_eq!(client.unwrap().request.url, server.request.url);
	assert!(logs_contain("sending CONNECT request"));
	assert!(logs_contain("received CONNECT request"));
	for secret in ["url-credential", "header-credential", "cookie-credential"] {
		assert!(!logs_contain(secret));
	}
}

async fn gated_pair() -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
	Arc<Gate>,
) {
	gated_pair_with_transport(Default::default(), Default::default()).await
}

async fn gated_pair_with_transport(
	server_transport: crate::quic::driver::transport::Config,
	client_transport: crate::quic::driver::transport::Config,
) -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
	Arc<Gate>,
) {
	let (mut server_config, mut client_config) = configs();
	server_config.transport = server_transport;
	client_config.transport = client_transport;
	let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let gate = Arc::new(Gate::default());
	let socket = Socket {
		inner: crate::quic::driver::wrap_udp_socket(udp).unwrap(),
		gate: gate.clone(),
	};
	let socket: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket> = Box::new(socket);
	let server = crate::quic::driver::endpoint::Endpoint::new(
		crate::quic::driver::endpoint::Config::default().with_server(server_config),
		socket,
	)
	.unwrap();
	let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let client = crate::quic::driver::endpoint::Endpoint::new(Default::default(), udp).unwrap();
	let (client_conn, server_conn) = establish(&client, &client_config, &server).await;
	(client_conn, server_conn, [client, server], gate)
}

/// Connect `client` to `server`, returning each end's connection.
async fn establish(
	client: &crate::quic::driver::endpoint::Endpoint,
	config: &crate::quic::driver::client::Config,
	server: &crate::quic::driver::endpoint::Endpoint,
) -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
) {
	let connecting = client.connect(config, server.local_addr(), "localhost").unwrap();
	let accept = async { server.accept().await.unwrap().accept().unwrap().await.unwrap() };
	tokio::join!(async { connecting.await.unwrap() }, accept)
}

/// A server's configuration, and that of a client trusting its certificate.
fn configs() -> (crate::quic::driver::server::Config, crate::quic::driver::client::Config) {
	crate::crypto::install_default();

	let CertifiedKey { cert, signing_key } = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

	let server = crate::quic::driver::server::Config::with_single_cert(vec![cert.der().clone()], key).unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	let client = crate::quic::driver::client::Config::with_root_certificates(Arc::new(roots)).unwrap();
	(server, client)
}

/// Rejecting a CONNECT cannot accidentally advertise success or an interim response.
#[tokio::test]
async fn a_rejection_refuses_non_error_statuses() {
	use futures::FutureExt;
	// 600 is a valid HTTP status, but no error.
	for status in [100, 200, 204, 302, 600] {
		let (client, server, _endpoints) = pair().await;
		let (client, ()) = tokio::join!(
			Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
			async {
				let request = crate::quic::web::Request::accept(server).await.unwrap();
				let code = http::StatusCode::from_u16(status).unwrap();
				assert!(matches!(request.reject(code).now_or_never(),
					Some(Err(crate::quic::web::Error::Handshake(crate::quic::web::HandshakeError::Status(actual)))) if actual == status));
			},
		);
		assert!(client.is_err());
	}
}

/// A rejection carries its headers, so a server can tell the client when to retry.
#[tokio::test]
async fn a_rejection_carries_its_headers() {
	let (client, server, _endpoints) = pair().await;
	let reject = async {
		let request = crate::quic::web::Request::accept(server).await.unwrap();
		let mut response = ConnectResponse::new(http::StatusCode::SERVICE_UNAVAILABLE);
		response.headers.insert(http::header::RETRY_AFTER, "5".parse().unwrap());
		request.reject(response).await.unwrap();
	};
	// The client's own handshake stops at the status, so read the raw response.
	let connect = async {
		let _settings = Settings::connect(&client).await.unwrap();
		let (mut send, mut recv) = client.open_bi(Default::default()).await.unwrap();
		let url = url::Url::parse("https://localhost/").unwrap();
		ConnectRequest::new(url).to_proto().write(&mut send).await.unwrap();
		web_transport_proto::ConnectResponse::read(&mut recv).await.unwrap()
	};
	let ((), response) = tokio::join!(reject, connect);
	assert_eq!(response.status, http::StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(response.headers[http::header::RETRY_AFTER], "5");
}

/// A rejection cancelled while it waits for the client's acknowledgement still closes.
#[tokio::test]
async fn a_cancelled_rejection_still_closes() {
	let (client, server, _endpoints, gate) = gated_pair().await;
	// The caller may hold the connection past the rejection, so no last-handle close can help.
	let conn = server.clone();
	let reject = async {
		let request = crate::quic::web::Request::accept(server).await.unwrap();
		// The response cannot leave, so the rejection waits out its grace period.
		gate.blocked.store(true, Ordering::SeqCst);
		let mut reject = Box::pin(request.reject(http::StatusCode::SERVICE_UNAVAILABLE));
		assert!(futures::poll!(&mut reject).is_pending());
		drop(reject);
		let reason = conn.close_reason();
		assert!(
			matches!(
				reason,
				Some(crate::quic::driver::connection::Error::LocallyClosed { .. })
			),
			"cancelling the rejection left it open: {reason:?}"
		);
		gate.blocked.store(false, Ordering::SeqCst);
		for waker in std::mem::take(&mut *gate.wakers.lock().unwrap()) {
			waker.wake();
		}
	};
	// The close discards the unsent response, so the client's handshake just ends.
	let (client, ()) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		reject,
	);
	assert!(client.is_err());
}

/// An empty FIN needs no read; payload remains readable before the close watch ends.
#[tokio::test]
async fn clean_fin_ends_close_watch() {
	for framed in [false, true] {
		for payload in [Bytes::new(), Bytes::from(vec![0xa5; 64 * 1024 + 1])] {
			let (client, server, _endpoints) = pair().await;
			let (client, server) = if framed {
				let (client, server) = tokio::join!(
					Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
					async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
				);
				(client.unwrap(), server.unwrap())
			} else {
				(Session::raw(client), Session::raw(server))
			};
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(payload.clone()).await.unwrap();
			let finished = send.finish();
			let mut recv = server.accept_uni().await.unwrap();
			if !payload.is_empty() {
				assert_eq!(recv.read_to_end(payload.len()).await.unwrap(), payload);
			}
			// The FIN is acknowledged, so checking close needs no timing assumption.
			assert!(finished.await.unwrap().is_none());
			assert!(matches!(recv.poll_closed(&Waiter::noop()), Poll::Ready(Ok(()))));
			assert!(recv.read_chunk(1).await.unwrap().is_none());
		}
	}
}

/// Both a WebTransport session over `client`/`server`, or both raw QUIC.
async fn sessions(
	framed: bool,
	client: crate::quic::driver::connection::Connection,
	server: crate::quic::driver::connection::Connection,
) -> (Session, Session) {
	if !framed {
		return (Session::raw(client), Session::raw(server));
	}
	let (client, server) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
	);
	(client.unwrap(), server.unwrap())
}

/// Reproduce the interval in run_recv after publishing the peer's reason but before closing QUIC.
#[tokio::test]
async fn session_is_closed_when_a_reset_reports_the_peer_close() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	let mut send = server.conn.open_uni(Default::default()).await.unwrap();
	send.write_all(server.web().unwrap().header_uni.clone()).await.unwrap();
	let mut recv = client.accept_uni().await.unwrap();
	send.reset(crate::quic::driver::VarInt::from_u64(super::super::error::WT_SESSION_GONE).unwrap());

	assert!(client.close.set(Recorded::Peer(Error::Closed(21, "version".into()))));
	assert!(matches!(
		recv.closed().await,
		Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"
	));
	assert!(matches!(
		client.poll_closed(&Waiter::noop()),
		Poll::Ready(Error::Closed(21, reason)) if reason == "version"
	));
}

/// Both ends advertise RESET_STREAM_AT, so a raw QUIC reset keeps its prefix for the peer's
/// reader, which lets a lite-07 publisher account for a reset group by its header alone.
/// WebTransport never claims it, since a browser's API may drop that prefix anyway.
#[tokio::test]
async fn only_raw_quic_resets_are_reliable() {
	use moq_net::transport::poll::Session as _;

	for framed in [false, true] {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		assert_eq!(client.reliable_reset(), !framed, "framed: {framed}");
		assert_eq!(server.reliable_reset(), !framed, "framed: {framed}");
	}
}

/// Out of connection flow control, an open still returns its stream at once and the
/// stream's header waits for room with its data, so an open waits only for stream credit.
#[tokio::test]
async fn an_open_waits_only_for_stream_credit() {
	use moq_net::transport::poll::SendStream as _;

	for framed in [false, true] {
		let mut server_transport = crate::quic::driver::transport::Config::default();
		server_transport.limits.receive_window = std::num::NonZeroU64::new(16 * 1024);
		let (client, server, _endpoints, _gate) = gated_pair_with_transport(server_transport, Default::default()).await;
		let (client, server) = sessions(framed, client, server).await;

		// The server reads nothing yet, so the connection's window stays spent.
		let payload = Bytes::from(vec![0xa5; 64 * 1024]);
		let mut rest = payload.clone();
		let mut first = client.open_uni(Default::default()).await.unwrap();
		while matches!(first.poll_write_buf(&Waiter::noop(), &mut rest), Poll::Ready(Ok(_))) {}
		assert!(rest.has_remaining(), "framed: {framed}");
		let Poll::Ready(Ok(mut second)) = client.poll_open_uni(&Waiter::noop(), Default::default()) else {
			panic!("framed: {framed}: the open waited on more than stream credit");
		};
		// A stream finished before its header fits could never deliver its FIN.
		let Poll::Ready(Ok(mut empty)) = client.poll_open_uni(&Waiter::noop(), Default::default()) else {
			panic!("framed: {framed}: the open waited on more than stream credit");
		};
		if framed {
			assert!(matches!(
				moq_net::transport::poll::SendStream::finish(&mut empty),
				Err(crate::quic::web::send::Error::Unsent)
			));
			assert!(matches!(
				empty.poll_closed(&Waiter::noop()),
				Poll::Ready(Err(crate::quic::web::send::Error::Unsent))
			));
		}
		drop(empty);

		let send = async {
			first.write_all(rest).await.unwrap();
			second.write_all(&b"second"[..]).await.unwrap();
			(first.finish(), second.finish())
		};
		let recv = async {
			let mut read = Vec::new();
			for _ in 0..2 {
				let mut recv = server.accept_uni().await.unwrap();
				read.push(recv.read_to_end(payload.len()).await.unwrap());
			}
			read.sort_by_key(Vec::len);
			read
		};
		let (finished, read) = tokio::join!(send, recv);
		assert_eq!(read, [b"second".to_vec(), payload.to_vec()], "framed: {framed}");
		drop(finished);
	}
}

/// An offset past the payload resolves once the peer acknowledges it, header and all, and the
/// acknowledgment alone wakes a waiter on a stream still open, with no FIN or further write.
/// A reset drops the handle to the stream but keeps that answer, whether it cut an open
/// stream or followed an acknowledged FIN, while bytes it cut before their acknowledgment
/// fail.
#[tokio::test]
async fn an_offset_stays_acknowledged_through_a_reset() {
	use moq_net::transport::poll::SendStream;

	for (framed, finish) in [false, true]
		.into_iter()
		.flat_map(|framed| [(framed, false), (framed, true)])
	{
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"payload"[..]).await.unwrap();
		let payload = SendStream::offset(&send);
		let recv = async {
			let mut recv = server.accept_uni().await.unwrap();
			let mut read = Vec::new();
			while read.len() < 7 {
				read.extend_from_slice(&recv.read_chunk(usize::MAX).await.unwrap().unwrap());
			}
			(recv, read)
		};
		let (acked, (recv, read)) = tokio::join!(kio::wait(|waiter| send.poll_acked(waiter, &payload)), recv);
		assert_eq!(read, b"payload", "framed: {framed}");
		assert!(matches!(acked, Ok(())), "framed: {framed}: {acked:?}");

		// The driver runs on this thread, so nothing acknowledges this before the reset.
		let cut = match finish {
			true => {
				SendStream::finish(&mut send).unwrap();
				let (closed, ()) = tokio::join!(kio::wait(|waiter| SendStream::poll_closed(&send, waiter)), async {
					let mut recv = recv;
					assert!(recv.read_chunk(usize::MAX).await.unwrap().is_none(), "framed: {framed}");
				});
				closed.unwrap();
				None
			}
			false => {
				let written = SendStream::poll_write(&mut send, &Waiter::noop(), b"more");
				assert!(matches!(written, Poll::Ready(Ok(4))), "framed: {framed}");
				Some(SendStream::offset(&send))
			}
		};
		let end = SendStream::offset(&send);

		SendStream::reset(&mut send, 1);
		let written = cut.unwrap_or(payload);
		let (tx, rx) = std::sync::mpsc::channel();
		SendStream::observe_acks(
			&send,
			&written,
			Box::new(move |unsent, unacked| {
				tx.send((unsent, unacked)).unwrap();
			}),
		);
		assert_eq!(
			rx.try_recv().unwrap(),
			(SendStream::unsent(&send, &written), if finish { 0 } else { 4 })
		);
		let acked = |offset| SendStream::poll_acked(&send, &Waiter::noop(), offset);
		assert!(
			matches!(acked(&payload), Poll::Ready(Ok(()))),
			"framed: {framed}, finished: {finish}: the reset forgot it"
		);
		assert_eq!(SendStream::offset(&send), end, "framed: {framed}, finished: {finish}");
		if let Some(cut) = cut {
			assert!(
				matches!(acked(&cut), Poll::Ready(Err(_))),
				"framed: {framed}: the reset cut it"
			);
		}
	}
}

/// A peer that stops the stream after acknowledging its payload leaves that payload
/// acknowledged: the stop fails only the bytes it had not.
#[tokio::test]
async fn an_offset_stays_acknowledged_through_a_stop() {
	use moq_net::transport::poll::SendStream;

	for framed in [false, true] {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"payload"[..]).await.unwrap();
		let payload = SendStream::offset(&send);
		let recv = async {
			let mut recv = server.accept_uni().await.unwrap();
			let mut read = Vec::new();
			while read.len() < 7 {
				read.extend_from_slice(&recv.read_chunk(usize::MAX).await.unwrap().unwrap());
			}
			recv
		};
		let (acked, recv) = tokio::join!(kio::wait(|waiter| send.poll_acked(waiter, &payload)), recv);
		assert!(matches!(acked, Ok(())), "framed: {framed}: {acked:?}");

		recv.stop(3);
		let stopped = kio::wait(|waiter| SendStream::poll_closed(&send, waiter)).await;
		assert!(
			matches!(stopped, Err(crate::quic::web::send::Error::Stopped(3))),
			"framed: {framed}: {stopped:?}"
		);
		let acked = SendStream::poll_acked(&send, &Waiter::noop(), &payload);
		assert!(
			matches!(acked, Poll::Ready(Ok(()))),
			"framed: {framed}: the stop forgot it: {acked:?}"
		);
	}
}

/// Once a read met the peer's reset, the close watch keeps reporting it rather than a clean end.
#[tokio::test]
async fn a_read_reset_stays_reset_for_the_close_watch() {
	for framed in [false, true] {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"partial"[..]).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		send.reset(7);
		loop {
			match recv.read_chunk(usize::MAX).await {
				Ok(Some(_)) => continue,
				Err(crate::quic::web::recv::Error::Reset(7)) => break,
				other => panic!("expected the reset, got {other:?}"),
			}
		}
		for _ in 0..2 {
			assert!(matches!(
				recv.closed().await,
				Err(crate::quic::web::recv::Error::Reset(7))
			));
		}
	}
}

/// Leased bytes handed back unread hold the close watch off, rather than being discarded
/// behind a clean end; once read through a lease, the stream ends.
#[tokio::test]
async fn an_unread_lease_holds_the_close_watch_off() {
	for framed in [false, true] {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"leased"[..]).await.unwrap();
		let finished = send.finish();
		let mut recv = server.accept_uni().await.unwrap();
		// The FIN is acknowledged, so it has arrived and only the lease holds the end off.
		assert!(finished.await.unwrap().is_none());

		let waiter = Waiter::noop();
		let Poll::Ready(lease) = recv.poll_lease(&waiter, 6) else {
			panic!("acknowledged bytes are leasable");
		};
		let lease = lease.unwrap();
		assert!(lease.is_fin());
		drop(lease);
		assert!(recv.poll_closed(&Waiter::noop()).is_pending());

		let Poll::Ready(lease) = recv.poll_lease(&waiter, 6) else {
			panic!("restored bytes are leasable");
		};
		let mut lease = lease.unwrap();
		assert_eq!(lease.copy_to_bytes(6), &b"leased"[..]);
		lease.release();
		assert!(matches!(recv.poll_closed(&Waiter::noop()), Poll::Ready(Ok(()))));
	}
}

/// A datagram that names no session, or another one, is dropped rather than ending the session.
#[tokio::test]
async fn a_stray_datagram_is_dropped() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	// Session IDs are client bidi stream IDs, so 1 is never one; an empty datagram names none.
	for stray in [&[0x01, b'x'][..], &[][..]] {
		client.connection().send_datagram(stray, Default::default()).unwrap();
	}
	client.send_datagram(&b"ok"[..], Default::default()).unwrap();
	let datagram = kio::clock::timeout(Duration::from_secs(10), server.recv_datagram())
		.await
		.expect("no datagram arrived")
		.unwrap();
	assert_eq!(datagram, &b"ok"[..]);
}

/// Accepted headers buffered before the connection closed precede its terminal error.
#[tokio::test]
async fn buffered_stream_headers_precede_the_close() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());
	let mut uni = client.open_uni(Default::default()).await.unwrap();
	uni.write_all(&b"uni"[..]).await.unwrap();
	assert!(uni.finish().await.unwrap().is_none());
	let (mut bi, _recv) = client.open_bi(Default::default()).await.unwrap();
	bi.write_all(&b"bi"[..]).await.unwrap();
	assert!(bi.finish().await.unwrap().is_none());
	client.close(0, "done");
	server.closed().await;
	let mut uni = server.accept_uni().await.unwrap();
	assert_eq!(uni.read_to_end(3).await.unwrap(), b"uni");
	let (_send, mut bi) = server.accept_bi().await.unwrap();
	assert_eq!(bi.read_to_end(2).await.unwrap(), b"bi");
	assert!(server.accept_uni().await.is_err());
	assert!(server.accept_bi().await.is_err());
}

/// A close resets every stream the server sends on, stops every stream the peer sends on,
/// and sends its capsule only once the peer reset them, since Chrome crashes on a capsule
/// arriving under a write in flight (https://issues.chromium.org/issues/589817008). It classifies the streams nobody accepted
/// yet itself, stopping the session's and sparing a QPACK stream and one still mid-header.
#[tokio::test]
async fn close_waits_for_the_peer_to_reset_its_streams() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());
	// The connection's own streams, whose stop and reset the test sees directly: a session
	// stream ended with WT_SESSION_GONE waits for the capsule's reason instead. The server
	// accepts and holds one, as moq-net does, and none of the rest before the close.
	let web = client.web().unwrap();
	let (mut held, mut held_recv) = client.conn.open_bi(Default::default()).await.unwrap();
	held.write_all(web.header_bi.clone()).await.unwrap();
	let (mut held_writer, _held_reader) = server.accept_bi().await.unwrap();
	let mut uni = client.conn.open_uni(Default::default()).await.unwrap();
	uni.write_all(web.header_uni.clone()).await.unwrap();
	let (mut bi, mut bi_recv) = client.conn.open_bi(Default::default()).await.unwrap();
	bi.write_all(web.header_bi.clone()).await.unwrap();
	let mut qpack = client.conn.open_uni(Default::default()).await.unwrap();
	let mut header = Vec::new();
	StreamUni::QPACK_ENCODER.encode(&mut header);
	qpack.write_all(&header[..]).await.unwrap();
	// And one stalled mid-header, which may yet turn out to be QPACK: it is spared, and
	// holds neither the other streams' stops nor the capsule.
	let mut stalled = client.conn.open_uni(Default::default()).await.unwrap();
	stalled.write_all(&[0x40][..]).await.unwrap();
	for stream in [&uni, &bi, &qpack, &stalled] {
		kio::wait(|waiter| stream.poll_acked(waiter, stream.offset()))
			.await
			.unwrap();
	}

	// An accept parked as a session's reader keeps one, as moq-net does.
	let parked = server.clone();
	let _accepting = tokio::spawn(crate::runtime::boxed(async move {
		let mut held = Vec::new();
		while let Ok(recv) = parked.accept_uni().await {
			held.push(recv);
		}
	}));
	tokio::task::yield_now().await;
	server.close(2, "unauthorized");
	assert!(server.poll_closed(&Waiter::noop()).is_pending());
	let gone = crate::quic::driver::VarInt::from_u64(super::super::error::WT_SESSION_GONE).unwrap();
	assert_eq!(uni.closed().await.unwrap(), Some(gone));
	assert_eq!(bi.closed().await.unwrap(), Some(gone));
	assert_eq!(held.closed().await.unwrap(), Some(gone));
	// The server's halves of the bidirectional streams are reset as well, ending the reads.
	assert_eq!(bi_recv.received_reset().await.unwrap(), Some(gone));
	assert_eq!(held_recv.received_reset().await.unwrap(), Some(gone));
	// Its writer learns the session closed instead of writing on.
	assert!(held_writer.write(&mut &b"late"[..]).await.is_err());
	assert!(client.close.get().is_none(), "the capsule arrived before the resets");
	// Any stop of these would have arrived with the three above. Checked on the peer rather
	// than by counting the server's STOP_SENDING frames, which includes loss probes' resends
	// whenever an ACK runs late.
	{
		use futures::FutureExt;
		let connect = web.connect_send.lock().unwrap();
		let connect = connect.as_ref().expect("CONNECT stream");
		for (what, stream) in [
			("control", web.settings.control()),
			("CONNECT", connect),
			("QPACK", &qpack),
			("mid-header", &stalled),
		] {
			assert!(
				stream.closed().now_or_never().is_none(),
				"the {what} stream was stopped"
			);
		}
	}

	uni.reset(gone);
	bi.reset(gone);
	held.reset(gone);
	let err = client.closed().await;
	assert!(
		matches!(err, Error::Closed(2, ref reason) if reason == "unauthorized"),
		"{err:?}"
	);
}

/// A socket that stays stalled cannot hold a close open: the connection closes at the
/// deadline and the close task lets go of the HTTP/3 streams. The peer then sees a plain
/// connection close instead of the capsule.
#[tokio::test]
async fn close_ends_at_the_deadline_on_a_stalled_socket() {
	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	let (client_conn, server_conn, _endpoints, gate) = gated_pair().await;
	let (_client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let server = server.unwrap();
	let conn = server.conn.clone();
	let Mode::Web(web) = &server.mode else {
		panic!("an HTTP/3 session");
	};
	let settings = Arc::downgrade(web);
	gate.blocked.store(true, Ordering::SeqCst);
	server.close(2, "unauthorized");
	drop(server);
	gate.attempted.notified().await;
	kio::clock::timeout(Duration::from_secs(10), conn.closed())
		.await
		.expect("the close outlived its deadline");
	tokio::task::yield_now().await;
	assert_eq!(
		settings.strong_count(),
		0,
		"close task retained the HTTP/3 streams past the deadline"
	);
}

/// A peer that stops granting flow-control credit cannot hold a close open: the capsule write
/// gives up at the deadline and the connection closes. The credit withheld is the CONNECT
/// stream's, since a kuic peer evicts unread streams to free a stuck connection window.
#[tokio::test]
async fn close_ends_when_the_peer_withholds_credit() {
	use futures::FutureExt;

	let mut client_transport = crate::quic::driver::transport::Config::default();
	client_transport.limits.stream_receive_window = std::num::NonZeroU64::new(1024);
	let (client, server_conn, _endpoints, _gate) =
		gated_pair_with_transport(Default::default(), client_transport).await;
	// A raw peer that completes the handshake and then reads nothing, not even the CONNECT
	// stream, so the server's writes spend that stream's window for good.
	let (connected, server) = tokio::join!(
		async {
			let settings = Settings::connect(&client).await.unwrap();
			let connected = Connected::open(&client, url::Url::parse("https://localhost/").unwrap())
				.await
				.unwrap();
			(settings, connected)
		},
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let server = server.unwrap();
	let conn = server.conn.clone();
	{
		let web = server.web().unwrap();
		let mut connect = web.connect_send.lock().unwrap();
		let connect = connect.as_mut().unwrap();
		// Filler the peer never reads, until the window is spent.
		let mut rest = Bytes::from(vec![0x21; 4 * 1024]);
		while rest.has_remaining()
			&& let Some(Ok(_)) = connect.write(&mut rest).now_or_never()
		{}
		assert!(rest.has_remaining(), "the window never ran out");
	}

	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	let start = kio::clock::now();
	server.close(2, "unauthorized");
	drop(server);
	kio::clock::timeout(Duration::from_secs(10), conn.closed())
		.await
		.expect("the close outlived its deadline");
	// The write gave up at the deadline rather than failing outright.
	assert!(start.elapsed() >= Duration::from_millis(100), "{:?}", start.elapsed());
	drop(connected);
}

/// A CONNECT stream cut off by the connection's close is ordinary teardown, not a warning.
#[tokio::test]
#[tracing_test::traced_test]
async fn capsule_read_ends_quietly_with_connection() {
	use moq_net::transport::Error as _;

	let (client, server, _endpoints) = pair().await;

	// A zero-length reserved frame, so the server sees the stream without a capsule.
	let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(&[0x21, 0x00][..]).await.unwrap();
	let (_send, recv) = server.accept_bi().await.unwrap();

	let code = web_transport_proto::error_to_http3(42).try_into().unwrap();
	client.close(code, "done");
	let close = Arc::new(CloseReason::new(false));
	Session::run_recv(server, recv, close.clone()).await;
	assert_eq!(close.get().unwrap().session_error(), Some((42, "done".into())));
	assert!(!logs_contain("failed to read capsule"), "an ordinary close warned");
}

/// Run the server's CONNECT reader over a stream the client writes `prefix` to and then ends
/// with `end`, returning the recorded close and the HTTP/3 code the client's connection got.
async fn connect_stream_end(prefix: &[u8], end: impl FnOnce(crate::quic::driver::send::Stream)) -> (Error, u64) {
	let (client, server, _endpoints) = pair().await;
	let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(prefix).await.unwrap();
	let (_send, recv) = server.accept_bi().await.unwrap();
	end(send);

	let close = Arc::new(CloseReason::new(false));
	Session::run_recv(server, recv, close.clone()).await;
	let crate::quic::driver::connection::Error::ApplicationClosed(closed) = client.closed().await else {
		panic!("the server closed without an application code");
	};
	(close.get().unwrap(), closed.error_code.into_inner())
}

/// A CONNECT stream that ends mid-capsule is malformed: H3_MESSAGE_ERROR, not a clean close.
#[tokio::test]
#[tracing_test::traced_test]
async fn capsule_read_truncated_is_a_message_error() {
	// A DATA frame that promises 5 bytes and carries 1.
	let (err, code) = connect_stream_end(&[0x00, 0x05, 0x01], |send| drop(send.finish())).await;
	assert!(matches!(err, Error::Http3 { code: 0x010e, .. }), "{err:?}");
	assert_eq!(code, 0x010e);
	assert!(
		logs_contain("failed to read capsule"),
		"a truncated capsule was not reported"
	);
}

/// A complete capsule settles the session as soon as it arrives, with the CONNECT stream still
/// open: a close capsule needs its 4-byte code, and one without it is an H3_MESSAGE_ERROR.
#[tokio::test]
async fn complete_capsule_settles_an_open_connect_stream() {
	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	for length in 0..=4 {
		// One DATA frame carrying a CloseWebTransportSession capsule with `length` payload bytes.
		let mut wire = vec![0x00, 3 + length, 0x68, 0x43, length];
		wire.extend_from_slice(&[0, 0, 0, 7][..length.into()]);

		let mut open = None;
		let (err, code) = kio::clock::timeout(
			Duration::from_secs(10),
			connect_stream_end(&wire, |send| open = Some(send)),
		)
		.await
		.unwrap_or_else(|_| panic!("length {length}: timed out"));

		if length < 4 {
			assert!(matches!(err, Error::Http3 { code: 0x010e, .. }), "{length}: {err:?}");
			assert_eq!(code, 0x010e);
		} else {
			assert!(
				matches!(err, Error::Closed(7, ref reason) if reason.is_empty()),
				"{err:?}"
			);
			assert_eq!(code, web_transport_proto::error_to_http3(7));
		}
	}
}

/// A CONNECT stream finished without a capsule closes the session cleanly with code 0.
#[tokio::test]
async fn connect_fin_without_capsule_closes_cleanly() {
	let (err, code) = connect_stream_end(&[0x21, 0x00], |send| drop(send.finish())).await;
	assert!(
		matches!(err, Error::Closed(0, ref reason) if reason.is_empty()),
		"{err:?}"
	);
	assert_eq!(code, web_transport_proto::error_to_http3(0));
}

/// The peer's CONNECT reset keeps its code rather than being blamed on framing.
#[tokio::test]
async fn connect_reset_keeps_the_peer_code() {
	let reset = |code: u64| connect_stream_end(&[0x21, 0x00], move |send| send.reset(code.try_into().unwrap()));

	// H3_REQUEST_CANCELLED is a clean cancel, echoed as code 0 like a FIN.
	let (err, code) = reset(0x010c).await;
	assert!(
		matches!(err, Error::Closed(0, ref reason) if reason.is_empty()),
		"{err:?}"
	);
	assert_eq!(code, web_transport_proto::error_to_http3(0));

	// A WebTransport code decodes and is echoed.
	let wt7 = web_transport_proto::error_to_http3(7);
	let (err, code) = reset(wt7).await;
	assert!(
		matches!(err, Error::Closed(7, ref reason) if reason.is_empty()),
		"{err:?}"
	);
	assert_eq!(code, wt7);

	// Any other HTTP/3 code passes through as is.
	let (err, code) = reset(0x0102).await;
	assert!(
		matches!(err, Error::Http3 { code: 0x0102, ref reason } if reason.is_empty()),
		"{err:?}"
	);
	assert_eq!(code, 0x0102);
}

#[tokio::test]
async fn webtransport_accepts_a_buffered_uni_after_the_peer_close() {
	let (client, server, _endpoints) = pair().await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	// WebTransport stream type, session ID 0, then the application payload.
	send.write_all(&[0x40, 0x54, 0x00, b'l', b'a', b's', b't'][..])
		.await
		.unwrap();
	let send = send.finish();
	assert!(send.closed().await.unwrap().is_none());
	client.close(0u32.into(), "done");
	server.closed().await;
	let mut accept = session_accept(server);
	let mut recv = kio::wait(|waiter| accept.poll_accept_uni(waiter))
		.await
		.expect("buffered uni precedes the close");
	assert_eq!(recv.read_to_end(64).await.unwrap(), b"last");
	assert!(kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.is_err());
}

/// A stream reset before any payload still delivers its header, so the peer attributes the
/// reset to the session instead of dropping a stream it cannot place.
#[tokio::test]
async fn reset_delivers_header() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());

	client.open_uni(Default::default()).await.unwrap().reset(7);
	let (send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.reset(8);

	let read = async {
		let mut uni = server.accept_uni().await.unwrap();
		let (_send, mut bi) = server.accept_bi().await.unwrap();
		(
			uni.read_chunk(usize::MAX).await.unwrap_err(),
			bi.read_chunk(usize::MAX).await.unwrap_err(),
		)
	};
	// Without the header the server never surfaces the streams, so bound the wait.
	let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
	assert!(matches!(uni, crate::quic::web::recv::Error::Reset(7)), "{uni:?}");
	assert!(matches!(bi, crate::quic::web::recv::Error::Reset(8)), "{bi:?}");
}

/// A stream given up at its deadline still delivers its header, set before the header was written
/// or after, and the writer sees it stopped with the deadline's code.
#[cfg(feature = "test-support")]
#[test]
fn a_deadline_reset_delivers_the_header() {
	use moq_net::transport::poll::{Deadline, SendStream as _};
	for written in [false, true] {
		kio::clock::sim::run(async move {
			let (client, server, _endpoints) = sim_sessions().await;
			let mut send = client.open_uni(Default::default()).await.unwrap();
			if written {
				send.write_all(&b"on time"[..]).await.unwrap();
				kio::clock::sleep(Duration::from_millis(1)).await;
			}
			// Half the path's delay from now, so nothing sent from here on arrives by then.
			let at = kio::clock::now().saturating_add(Duration::from_millis(5));
			assert!(send.set_deadline(Some(Deadline::new(at, 7))));
			send.write_all(&b"late"[..]).await.unwrap();

			let mut recv = server.accept_uni().await.unwrap();
			let mut read = Vec::new();
			let err = loop {
				match recv.read_chunk(usize::MAX).await {
					Ok(chunk) => read.extend_from_slice(&chunk.expect("the stream never finished")),
					Err(err) => break err,
				}
			};
			assert!(matches!(err, crate::quic::web::recv::Error::Reset(7)), "{err:?}");
			assert_eq!(read, if written { &b"on time"[..] } else { &b""[..] });
			let closed = kio::wait(|waiter| moq_net::transport::poll::SendStream::poll_closed(&send, waiter)).await;
			assert!(
				matches!(closed, Err(crate::quic::web::send::Error::Stopped(7))),
				"{closed:?}"
			);
		});
	}
}

/// A datagram that can't arrive by its deadline is dropped unsent, and one that can still goes.
#[cfg(feature = "test-support")]
#[test]
fn a_late_datagram_is_not_sent() {
	kio::clock::sim::run(async {
		let (client, server, _endpoints) = sim_sessions().await;
		for (payload, budget) in [("late", 5), ("on time", 50)] {
			let deadline = kio::clock::now().saturating_add(Duration::from_millis(budget));
			client
				.send_datagram_by(Bytes::from_static(payload.as_bytes()), Default::default(), deadline)
				.unwrap();
		}
		let received = kio::wait(|waiter| server.poll_recv_datagram(waiter)).await.unwrap();
		assert_eq!(received, "on time");
		assert_eq!(client.connection().stats().deadline.datagrams, 1);
	});
}

/// A stream dropped before `finish` is reset with WebTransport code 0, still after its
/// header, so the peer neither reads the truncated data as complete nor loses the reset.
#[tokio::test]
async fn drop_resets_after_header() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());

	let mut uni = client.open_uni(Default::default()).await.unwrap();
	uni.write_all(&b"truncated"[..]).await.unwrap();
	drop(uni);
	let (mut send, mut client_bi) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(&b"request"[..]).await.unwrap();
	drop(send.finish());

	let read = async {
		let mut uni = server.accept_uni().await.unwrap();
		// The accepted half carries no header of its own, but still needs the code mapped.
		let (send, mut bi) = server.accept_bi().await.unwrap();
		assert_eq!(bi.read_to_end(usize::MAX).await.unwrap(), b"request");
		drop(send);
		let uni = loop {
			match uni.read_chunk(usize::MAX).await {
				Ok(Some(_)) => {}
				res => break res,
			}
		};
		(uni, client_bi.read_chunk(usize::MAX).await)
	};
	// Without the header the server never surfaces the stream, so bound the wait.
	let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
	assert!(matches!(uni, Err(crate::quic::web::recv::Error::Reset(0))), "{uni:?}");
	assert!(matches!(bi, Err(crate::quic::web::recv::Error::Reset(0))), "{bi:?}");
}

/// A stream dropped before its end is stopped with WebTransport code 0, not the driver's raw
/// 0, which falls outside the HTTP/3 range and reaches the writer as an invalid stop.
#[tokio::test]
async fn drop_stops_with_mapped_code() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());

	let mut uni = client.open_uni(Default::default()).await.unwrap();
	uni.write_all(&b"unread"[..]).await.unwrap();
	let (mut bi, _client_recv) = client.open_bi(Default::default()).await.unwrap();
	bi.write_all(&b"unread"[..]).await.unwrap();

	let mut recv = server.accept_uni().await.unwrap();
	recv.read_chunk(usize::MAX).await.unwrap();
	drop(recv);
	let (_server_send, mut recv) = server.accept_bi().await.unwrap();
	recv.read_chunk(usize::MAX).await.unwrap();
	drop(recv);

	let stopped = |mut send: SendStream| async move {
		// Ready writes can monopolize the runtime the driver needs to receive STOP_SENDING.
		assert_eq!(send.closed().await.unwrap(), Some(0));
		send.write(&mut &b"more"[..]).await.unwrap_err()
	};
	let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), async {
		tokio::join!(stopped(uni), stopped(bi))
	})
	.await
	.unwrap();
	assert!(matches!(uni, crate::quic::web::send::Error::Stopped(0)), "{uni:?}");
	assert!(matches!(bi, crate::quic::web::send::Error::Stopped(0)), "{bi:?}");
}

/// Streams released after a close are reset and stopped with WT_SESSION_GONE, so the peer
/// reads the close's code and reason from them, whether the reset or the capsule lands first.
#[tokio::test]
async fn streams_after_close_carry_the_close_reason() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());

	let mut send = server.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"setup"[..]).await.unwrap();
	let mut client_send = client.open_uni(Default::default()).await.unwrap();
	client_send.write_all(&b"setup"[..]).await.unwrap();
	let mut recv = client.accept_uni().await.unwrap();
	let mut server_recv = server.accept_uni().await.unwrap();
	server_recv.read_chunk(usize::MAX).await.unwrap();

	server.close(21, "version");
	drop((send, server_recv));

	let read = async {
		let read = loop {
			match recv.read_chunk(usize::MAX).await {
				Ok(Some(_)) => {}
				res => break res,
			}
		};
		let write = loop {
			if let Err(err) = client_send.write(&mut &b"more"[..]).await {
				break err;
			}
		};
		(read, write)
	};
	let (read, write) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
	assert!(
		matches!(&read, Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"),
		"{read:?}"
	);
	assert!(
		matches!(&write, crate::quic::web::send::Error::Session(Error::Closed(21, reason)) if reason == "version"),
		"{write:?}"
	);
}

/// A stream that names another session is dropped, and the session's own stream after it
/// still arrives.
#[tokio::test]
async fn uni_other_session() {
	let (client, server, _endpoints) = pair().await;

	for header in [[0x40, 0x54, 0x04], [0x40, 0x54, 0x00]] {
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&header[..]).await.unwrap();
		send.write_all(&header[2..]).await.unwrap();
		send.finish();
	}

	let mut accept = session_accept(server);
	let mut recv = kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.unwrap();
	assert_eq!(recv.read_to_end(64).await.unwrap(), [0x00]);
}

/// Run the HTTP/3 handshake on both ends once `before` has opened the client's streams that
/// precede its control stream.
async fn handshake_after(
	before: impl AsyncFnOnce(&crate::quic::driver::connection::Connection) -> Vec<crate::quic::driver::send::Stream>,
) -> (
	Session,
	Session,
	Vec<crate::quic::driver::send::Stream>,
	[crate::quic::driver::endpoint::Endpoint; 2],
) {
	let (client_conn, server_conn, endpoints) = pair().await;
	let early = before(&client_conn).await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	(client.unwrap(), server.unwrap(), early, endpoints)
}

/// A QPACK stream, or one of an unknown type, ahead of the control stream neither fails nor
/// stalls the handshake, and the QPACK stream stays open.
#[tokio::test]
async fn handshake_takes_qpack_and_unknown_streams_first() {
	let (client, server, _early, _endpoints) = handshake_after(async |conn| {
		let mut streams = Vec::new();
		// A QPACK encoder stream, then a reserved (grease) type.
		for header in [&[0x02][..], &[0x21]] {
			let mut send = conn.open_uni(Default::default()).await.unwrap();
			send.write_all(header).await.unwrap();
			streams.push(send);
		}
		streams
	})
	.await;

	let mut send = client.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"after"[..]).await.unwrap();
	drop(send.finish());
	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(recv.read_to_end(64).await.unwrap(), b"after");

	// Closing either would end the peer's HTTP/3 connection, so the session holds them.
	let accept = server.web().expect("an HTTP/3 session").accept.lock().unwrap();
	assert_eq!(
		accept.sorter.critical().count(),
		2,
		"the control or QPACK stream was dropped"
	);
}

/// A stream that stalls partway through its header does not hold off the control stream
/// behind it, and still reaches the session once the rest arrives.
#[tokio::test]
async fn handshake_passes_a_stalled_header() {
	let (_client, server, mut early, _endpoints) = handshake_after(async |conn| {
		let mut send = conn.open_uni(Default::default()).await.unwrap();
		// The first byte of the two-byte WebTransport stream type.
		send.write_all(&[0x40][..]).await.unwrap();
		vec![send]
	})
	.await;

	let mut send = early.remove(0);
	send.write_all(&[0x54, 0x00, b'l', b'a', b't', b'e'][..]).await.unwrap();
	send.finish();
	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(recv.read_to_end(64).await.unwrap(), b"late");
}

/// A WebTransport stream an eager client opens before its control stream reaches the session.
#[tokio::test]
async fn handshake_keeps_an_early_webtransport_stream() {
	let (_client, server, _early, _endpoints) = handshake_after(async |conn| {
		let mut send = conn.open_uni(Default::default()).await.unwrap();
		send.write_all(&[0x40, 0x54, 0x00, b'e', b'a', b'r', b'l', b'y'][..])
			.await
			.unwrap();
		// A finished stream delivers its data and FIN without its handle.
		send.finish();
		Vec::new()
	})
	.await;

	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(recv.read_to_end(64).await.unwrap(), b"early");
}

/// A peer that closes before sending its control stream fails the handshake rather than
/// leaving it waiting.
#[tokio::test]
async fn handshake_ends_with_the_connection() {
	let (client, server, _endpoints) = pair().await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	send.write_all(&[0x02][..]).await.unwrap();
	client.close(0u32.into(), "done");
	assert!(crate::quic::web::Request::accept(server).await.is_err());
}

/// More streams than one poll sorts.
const MANY: usize = 3 * web::SORT_BUDGET as usize;

const GONE: crate::quic::driver::VarInt =
	crate::quic::driver::VarInt::from_u32(super::super::error::WT_SESSION_GONE as u32);

/// Open a unidirectional stream carrying `bytes`, finished if `fin`.
async fn open_uni(
	conn: &crate::quic::driver::connection::Connection,
	bytes: &[u8],
	fin: bool,
) -> Option<crate::quic::driver::send::Stream> {
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(bytes).await.unwrap();
	if fin {
		send.finish();
		return None;
	}
	Some(send)
}

/// Wait until the peer received everything written to `send`.
async fn acked(send: &crate::quic::driver::send::Stream) {
	kio::wait(|waiter| send.poll_acked(waiter, send.offset()))
		.await
		.unwrap();
}

/// Counts its wakes.
#[derive(Default)]
struct Wakes(std::sync::atomic::AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}

/// Poll until ready, returning how many polls yielded first. Each must have woken its waiter,
/// since nothing else would.
fn count_yields<T>(mut poll: impl FnMut(&Waiter) -> Poll<T>) -> (usize, T) {
	let mut yields = 0;
	loop {
		let wakes = Arc::new(Wakes::default());
		let waiter = Waiter::new(wakes.clone().into());
		if let Poll::Ready(value) = poll(&waiter) {
			return (yields, value);
		}
		assert!(wakes.0.load(Ordering::SeqCst) > 0, "pending without a wake");
		yields += 1;
	}
}

/// An accept skips a bounded number of streams per poll, then still finds the session's own.
#[tokio::test]
async fn accept_uni_yields_between_skipped_streams() {
	// Another session's streams, those of an unknown type, and those with no header at all.
	for skipped in [&[0x40, 0x54, 0x04][..], &[0x21], &[]] {
		let (client, server, _endpoints) = pair().await;
		for _ in 0..MANY {
			open_uni(&client, skipped, true).await;
		}
		let own = open_uni(&client, &[0x40, 0x54, 0x00, b'x'], false).await.unwrap();
		acked(&own).await;

		let mut accept = session_accept(server);
		let (yields, recv) = count_yields(|waiter| accept.poll_accept_uni(waiter));
		assert_eq!(recv.unwrap().read_chunk(1).await.unwrap().unwrap(), &b"x"[..]);
		assert!(yields >= MANY / web::SORT_BUDGET as usize, "{yields} yields");
	}
}

/// A receive skips a bounded number of datagrams per poll, then still finds the session's own.
#[tokio::test]
async fn recv_datagram_yields_between_skipped_datagrams() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	for _ in 0..MANY {
		client
			.connection()
			.send_datagram(&[0x01][..], Default::default())
			.unwrap();
	}
	client.send_datagram(&b"ok"[..], Default::default()).unwrap();
	// A stream written after them arrives after them: loopback does not reorder.
	let mut last = client.open_uni(Default::default()).await.unwrap();
	last.write_all(&b"last"[..]).await.unwrap();
	let _last = server.accept_uni().await.unwrap();

	let (yields, datagram) = count_yields(|waiter| server.poll_recv_datagram(waiter));
	assert_eq!(datagram.unwrap(), &b"ok"[..]);
	assert!(yields >= MANY / web::SORT_BUDGET as usize, "{yields} yields");
}

/// Ahead of SETTINGS, only streams that still hold their credit are kept, and one poll sorts a
/// bounded number.
#[tokio::test]
async fn handshake_keeps_only_streams_holding_credit() {
	let (client, server, _endpoints) = pair().await;
	// Ended with their headers, or before them, so their credit is back with the client.
	for header in [&[0x40, 0x54, 0x00][..], &[0x02], &[0x03], &[0x21], &[]] {
		for _ in 0..MANY / 5 {
			open_uni(&client, header, true).await;
		}
	}
	// One with bytes left to read, and one still mid-header.
	open_uni(&client, &[0x40, 0x54, 0x00, b'x'], true).await;
	let _partial = open_uni(&client, &[0x40], false).await;
	let mut control = Vec::new();
	let mut settings = web_transport_proto::Settings::default();
	settings.enable_webtransport(1);
	settings.encode(&mut control);
	let control = open_uni(&client, &control, false).await.unwrap();
	acked(&control).await;

	let (yields, result) = {
		let mut handshake = std::pin::pin!(Settings::connect(&server));
		count_yields(|waiter| waiter.poll_future(handshake.as_mut()))
	};
	assert!(yields >= MANY / web::SORT_BUDGET as usize, "{yields} yields");
	let (_settings, sorter) = result.unwrap();
	// The control stream, and the one still mid-header. The QPACK ones ended.
	assert_eq!(sorter.critical().count(), 2);
	let mut accept = SessionAccept::new(server, SESSION, Arc::new(CloseReason::new(false)), sorter);
	let mut kept = kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.unwrap();
	assert_eq!(kept.read_to_end(8).await.unwrap(), b"x");
	assert!(accept.poll_accept_uni(&Waiter::noop()).is_pending());
}

/// What the peer sends on the HTTP/3 critical streams never holds the connection window, however
/// much that is, nor keeps a stuck one from evicting the least urgent stream. They stay open, since
/// stopping one would end the connection.
#[tokio::test]
async fn critical_streams_never_hold_the_window() {
	use bytes::Buf;
	use futures::FutureExt;

	const WINDOW: usize = 16 * 1024;
	const UNIT: usize = 12 * 1024;
	let mut transport = crate::quic::driver::transport::Config::default();
	transport.limits.receive_window = std::num::NonZeroU64::new(WINDOW as u64);
	let (client, server, _endpoints, _gate) = gated_pair_with_transport(transport, Default::default()).await;

	// SETTINGS and then a reserved frame, as browsers send, and QPACK instructions.
	let mut control = Vec::new();
	let mut settings = web_transport_proto::Settings::default();
	settings.enable_webtransport(1);
	settings.encode(&mut control);
	control.extend_from_slice(&[0x21, 0x02, b'h', b'i']);
	let mut critical = [
		open_uni(&client, &[0x02, 0x20], false).await.unwrap(),
		open_uni(&client, &[0x03, 0x40], false).await.unwrap(),
		open_uni(&client, &control, false).await.unwrap(),
	];
	let (_settings, sorter) = Settings::connect(&server).await.unwrap();
	let mut accept = SessionAccept::new(server.clone(), SESSION, Arc::new(CloseReason::new(false)), sorter);

	// Each takes several windows, so the writes end only as their credit comes back.
	let flood = vec![0; 4 * WINDOW];
	for stream in &mut critical {
		let mut flooded = std::pin::pin!(async {
			stream.write_all(&flood[..]).await.unwrap();
			acked(stream).await;
		});
		kio::wait(|waiter| {
			assert!(accept.poll_accept_uni(waiter).is_pending());
			waiter.poll_future(flooded.as_mut())
		})
		.await;
	}
	assert_eq!(server.stats().credit.evicted, 0);

	// Two units arrive in part, and neither has room for the rest.
	let mut unit = vec![0x40, 0x54, 0x00];
	unit.resize(3 + UNIT, b'x');
	let _low = open_uni(&client, &unit[..UNIT / 2], false).await.unwrap();
	let mut low = kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.unwrap();
	low.set_priority(0);
	let mut send = client.open_uni(Default::default()).await.unwrap();
	let sending = async {
		send.write_all(&unit[..]).await.unwrap();
		send
	};
	let reading = async {
		let mut high = kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.unwrap();
		high.set_priority(1);
		let low = kio::wait(|waiter| {
			low.poll_lease(waiter, UNIT)
				.map(|lease| lease.map(|lease| lease.remaining()))
		});
		let high = kio::wait(|waiter| {
			high.poll_lease(waiter, UNIT)
				.map(|lease| lease.map(|lease| lease.remaining()))
		});
		tokio::join!(low, high)
	};
	let (_send, (low, high)) = tokio::join!(sending, reading);
	assert!(matches!(low, Err(crate::quic::web::recv::Error::Evicted)), "{low:?}");
	assert_eq!(high.unwrap(), UNIT);
	for stream in &critical {
		assert!(
			stream.closed().now_or_never().is_none(),
			"a critical stream was stopped"
		);
	}
}

/// A close sorts every arrival before it ends any stream, however many polls that takes, so none
/// of the session's is spared as mid-header.
#[tokio::test]
async fn close_sorts_past_a_yield() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	let qpack = open_uni(&client.conn, &[0x02], false).await.unwrap();
	let mut own = Vec::new();
	for _ in 0..MANY {
		own.push(open_uni(&client.conn, &[0x40], false).await.unwrap());
	}
	acked(own.last().unwrap()).await;
	// Accept them all mid-header, then let every header complete: first more than a poll's worth
	// that end naming another session, leaving nothing to wait for, then the session's own.
	let mut accept = std::pin::pin!(server.accept_uni());
	while server.web().unwrap().accept.lock().unwrap().sorter.critical().count() <= own.len() {
		assert!(futures::poll!(accept.as_mut()).is_pending());
	}
	for mut other in own.drain(..MANY - 8) {
		other.write_all(&[0x54, 0x04][..]).await.unwrap();
		other.finish();
	}
	for send in &mut own {
		send.write_all(&[0x54, 0x00][..]).await.unwrap();
	}
	for send in &own {
		acked(send).await;
	}

	server.close(2, "bye");
	for send in own {
		assert_eq!(send.closed().await.unwrap(), Some(GONE));
		send.reset(GONE);
	}
	{
		use futures::FutureExt;
		assert!(qpack.closed().now_or_never().is_none(), "the QPACK stream was stopped");
	}
	let err = client.closed().await;
	assert!(
		matches!(err, Error::Closed(2, ref reason) if reason == "bye"),
		"{err:?}"
	);
}

/// A client and server session over the simulator, 20 ms apart.
#[cfg(feature = "test-support")]
async fn sim_sessions() -> (Session, Session, [crate::quic::driver::endpoint::Endpoint; 2]) {
	use crate::quic::driver::{endpoint, sim};
	let network = sim::Network::new(1);
	let (client_addr, server_addr) = ("10.0.0.2:4433".parse().unwrap(), "10.0.0.1:443".parse().unwrap());
	for (from, to) in [(client_addr, server_addr), (server_addr, client_addr)] {
		network.path(from, to, |path| path.latency = Duration::from_millis(10));
	}
	let (server_config, client_config) = configs();
	let server = network
		.endpoint(server_addr, endpoint::Config::default().with_server(server_config))
		.unwrap();
	let client = network.endpoint(client_addr, Default::default()).unwrap();
	let (client_conn, server_conn) = establish(&client, &client_config, &server).await;
	let (client_session, server_session) = sessions(true, client_conn, server_conn).await;
	(client_session, server_session, [client, server])
}

/// A stream ended with WT_SESSION_GONE means the peer closed the session: no further stream is
/// accepted, and without a reason within the grace the session ends, along with every wait.
#[cfg(feature = "test-support")]
#[test]
fn session_gone_ends_the_session() {
	// The code reaches the reader as a reset, and the writer as a stop.
	for stop in [false, true] {
		kio::clock::sim::run(async move {
			let (client, server, _endpoints) = sim_sessions().await;
			let (mut send, recv) = client.conn.open_bi(Default::default()).await.unwrap();
			send.write_all(client.web().unwrap().header_bi.clone()).await.unwrap();
			let (server_send, mut server_recv) = server.accept_bi().await.unwrap();
			let start = kio::clock::Instant::now();
			match stop {
				true => recv.stop(GONE),
				false => send.reset(GONE),
			}
			let ended = async {
				match stop {
					true => server_send.closed().await.map(drop).map_err(|err| format!("{err:?}")),
					false => server_recv.closed().await.map_err(|err| format!("{err:?}")),
				}
			};
			let later = async {
				kio::clock::sleep(Duration::from_millis(100)).await;
				open_uni(&client.conn, &[0x40, 0x54, 0x00, b'x'], true).await;
				let (mut send, _recv) = client.conn.open_bi(Default::default()).await.unwrap();
				send.write_all(client.web().unwrap().header_bi.clone()).await.unwrap();
				kio::clock::sleep(Duration::from_millis(100)).await;
				assert!(server.poll_accept_uni(&Waiter::noop()).is_pending());
				assert!(server.poll_accept_bi(&Waiter::noop()).is_pending());
				// Parked across the end, which wakes it to drain what arrived.
				server.accept_uni().await.unwrap();
				server.closed().await
			};
			let (ended, closed) = kio::clock::timeout(Duration::from_secs(10), async { tokio::join!(ended, later) })
				.await
				.expect("the session outlived its grace");
			assert!(ended.unwrap_err().contains("Session(Closed(0"));
			assert!(matches!(closed, Error::Closed(0, _)), "{closed:?}");
			let elapsed = start.elapsed();
			assert!(
				elapsed >= web::gone_grace(Duration::ZERO) && elapsed < Duration::from_secs(3),
				"{elapsed:?}"
			);
		});
	}
}

/// A closing peer may hold its capsule for a whole grace of its own, waiting on our streams, so
/// the reason still counts after that long.
#[cfg(feature = "test-support")]
#[test]
fn session_gone_waits_out_the_peers_grace() {
	kio::clock::sim::run(async {
		let (client, server, _endpoints) = sim_sessions().await;
		let send = open_uni(&client.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		send.reset(GONE);
		let capsule = async {
			kio::clock::sleep(Duration::from_millis(1500)).await;
			client.close(21, "version");
		};
		let (err, ()) = tokio::join!(recv.closed(), capsule);
		assert!(
			matches!(&err, Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"),
			"{err:?}"
		);
	});
}

/// A local close while the peer's reason is awaited owns the teardown: the grace running out
/// ends neither it nor the CONNECT stream under its capsule.
#[cfg(feature = "test-support")]
#[test]
fn session_gone_leaves_a_local_close_alone() {
	kio::clock::sim::run(async {
		let (client, server, _endpoints) = sim_sessions().await;
		// Never reset, so the close waits out its own grace before the capsule.
		let _open = open_uni(&client.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
		let _held = server.accept_uni().await.unwrap();
		let send = open_uni(&client.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		send.reset(GONE);
		let mut read = std::pin::pin!(recv.closed());
		// The grace starts within this poll loop, one way from the reset.
		let close = kio::clock::sleep(web::gone_grace(Duration::ZERO) - Duration::from_millis(40));
		assert!(
			kio::clock::timeout(Duration::from_millis(15), read.as_mut())
				.await
				.is_err()
		);
		close.await;
		server.close(21, "version");
		kio::clock::sleep(Duration::from_millis(80)).await;
		{
			use futures::FutureExt;
			assert!(client.close.get().is_none(), "the capsule is still held");
			let connect = client.web().unwrap().connect_send.lock().unwrap();
			let connect = connect.as_ref().expect("CONNECT stream");
			assert!(
				connect.closed().now_or_never().is_none(),
				"the CONNECT stream was stopped"
			);
		}
		let err = client.closed().await;
		assert!(
			matches!(err, Error::Closed(21, ref reason) if reason == "version"),
			"{err:?}"
		);
	});
}
