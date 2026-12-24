//! WebTransport interop: the reference tokio stack (`moq_tokio::quic::web`,
//! what browsers interop with) dials the uring server. One test hand-drives
//! streams and datagrams through the H3 framing; the other runs a whole
//! moq-lite session over it, which is exactly the browser-to-relay path.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support::{self, within, worker};
use moq_net::frame::Frame;

use std::net::UdpSocket;
use std::task::Poll;

use moq_net::origin;
use moq_net::transport::poll::SendStream as _;
use moq_uring::{quic, udp};

/// The moq version negotiated as a WebTransport subprotocol.
const PROTO: &str = "moq-lite-05";
const PAYLOAD: &[u8] = b"hello over webtransport";
const CLOSE_CODE: u32 = 42;
const CLOSE_REASON: &str = "bye";

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Build the uring server endpoint serving `h3`.
fn h3_endpoint(handle: &moq_uring::Handle, certs: &support::Certs) -> quic::Endpoint {
	let server = quic::server::Config::new(certs.server(&["h3"]));
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("socket");
	quic::Endpoint::new(quic::endpoint::Config::default().with_server(server), sock).expect("endpoint")
}

/// Advance the UDP path one flight at a time. The first server flight must
/// finish both raw QUIC and SETTINGS. The only remaining RTT is CONNECT.
#[test]
fn webtransport_startup() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let server = h3_endpoint(&handle, &certs);
	let socket = || {
		handle
			.udp(UdpSocket::bind("127.0.0.1:0").unwrap(), udp::Config::default())
			.unwrap()
	};
	let client = quic::Endpoint::new(Default::default(), socket()).unwrap();
	let dial = quic::client::Config::new(support::client_tls(&["h3"]));
	let front = socket();
	let back = socket();

	async fn forward(from: &udp::Socket, to: &udp::Socket, addr: std::net::SocketAddr) {
		loop {
			let packet = from.recv().await.unwrap();
			let mut buf = to.acquire().await.unwrap();
			buf.extend_from_slice(packet.payload());
			buf.send(udp::Transmit::new(addr, packet.stride())).unwrap();
		}
	}

	async fn flight<T>(path: impl Future<Output = ()>, until: impl Future<Output = T>) -> T {
		let mut path = std::pin::pin!(path);
		let mut until = std::pin::pin!(until);
		std::future::poll_fn(|cx| {
			assert!(path.as_mut().poll(cx).is_pending());
			until.as_mut().poll(cx)
		})
		.await
	}

	worker
		.block_on(within(&handle, "two WebTransport round trips", async {
			let mut upstream = std::pin::pin!(forward(&front, &back, server.local_addr()));
			let mut downstream = std::pin::pin!(forward(&back, &front, client.local_addr()));
			let mut dial = std::pin::pin!(client.connect(&dial, front.local_addr().unwrap(), "localhost"));
			// A paced ClientHello can draw an ACK before its tail arrives. Forward
			// until TLS has the whole hello, then hold Finished until SETTINGS.
			let connecting = flight(&mut upstream, async {
				let mut accepting = std::pin::pin!(server.accept_connecting());
				std::future::poll_fn(|cx| {
					assert!(dial.as_mut().poll(cx).is_pending());
					accepting.as_mut().poll(cx)
				})
				.await
				.unwrap()
			})
			.await;
			let peer = flight(&mut downstream, dial).await.unwrap();
			assert!(server.poll_accept(&kio::Waiter::noop()).is_pending());
			assert_eq!(connecting.server_name(), Some("localhost"));
			assert_eq!(connecting.protocol(), Some("h3"));
			let mut accept = std::pin::pin!(quic::web::Request::accept_connecting(connecting));
			assert!(futures::poll!(&mut accept).is_pending());
			let _control = flight(&mut downstream, async {
				let mut control = peer.accept_uni().await.unwrap();
				let mut bytes = Vec::new();
				loop {
					read_more(&mut control, &mut bytes).await;
					if let Ok(settings) = web_transport_proto::Settings::decode(&mut bytes.as_slice()) {
						assert_eq!(settings.supports_webtransport(), 1);
						break control;
					}
				}
			})
			.await;
			assert!(futures::poll!(&mut accept).is_pending());

			// CONNECT travels alongside Finished. No server reply can reach the
			// client until the server has already accepted the request.
			let mut bytes = Vec::new();
			let mut send = peer.open_uni(Default::default()).await.unwrap();
			let mut settings = web_transport_proto::Settings::default();
			settings.enable_webtransport(1);
			settings.encode(&mut bytes);
			write_raw(&mut send, &bytes).await;
			let (mut request, mut response) = peer.open_bi(Default::default()).await.unwrap();
			bytes.clear();
			web_transport_proto::ConnectRequest::new(url::Url::parse("https://localhost/").unwrap())
				.encode(&mut bytes)
				.unwrap();
			write_raw(&mut request, &bytes).await;
			let _session = flight(&mut upstream, async { accept.await.unwrap().ok().await.unwrap() }).await;
			assert!(server.poll_accept_connecting(&kio::Waiter::noop()).is_pending());
			flight(&mut downstream, async {
				bytes.clear();
				loop {
					read_more(&mut response, &mut bytes).await;
					if let Ok(reply) = web_transport_proto::ConnectResponse::decode(&mut bytes.as_slice()) {
						assert_eq!(reply.status, http::StatusCode::OK);
						break;
					}
				}
			})
			.await;
		}))
		.unwrap();
}

/// The tokio-side client, in its own runtime on its own thread.
fn tokio_client(
	url: String,
	body: impl FnOnce(moq_tokio::quic::web::Session) -> ClientFuture + Send + 'static,
) -> std::thread::JoinHandle<()> {
	std::thread::spawn(move || {
		// May already be installed by a sibling test; either way one exists.
		let _ = rind_rustls::default_provider().install_default();
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("tokio runtime");
		rt.block_on(async move {
			let request =
				moq_tokio::quic::web::ConnectRequest::new(url::Url::parse(&url).expect("url")).with_protocol(PROTO);
			let session = crate::support::web_connect(request, Default::default())
				.await
				.expect("connect");
			body(session).await;
		});
	})
}

type ClientFuture = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Read a tokio-side stream to its end.
async fn read_all(recv: &mut moq_tokio::quic::web::recv::Stream) -> Vec<u8> {
	let mut out = Vec::new();
	let mut buf = [0u8; 4096];
	while let Some(n) = recv.read(&mut &mut buf[..]).await.expect("read") {
		out.extend_from_slice(&buf[..n]);
	}
	out
}

/// Read a uring-side stream to its end.
async fn drain(recv: &mut quic::web::recv::Stream) -> Vec<u8> {
	let mut out = Vec::new();
	let mut buf = [0u8; 4096];
	loop {
		let n = kio::wait(|waiter| recv.poll_read(waiter, &mut buf))
			.await
			.expect("read");
		match n {
			Some(n) => out.extend_from_slice(&buf[..n]),
			None => return out,
		}
	}
}

async fn write_finish(mut send: quic::web::send::Stream, mut buf: &[u8]) {
	while !buf.is_empty() {
		let n = kio::wait(|waiter| send.poll_write(waiter, buf)).await.expect("write");
		buf = &buf[n..];
	}
	drop(send.finish());
}

/// Streams, datagrams, and the close code, hand-driven through the framing:
/// echoes in both directions, on both stream kinds, and a session close whose
/// code and reason survive the round trip through the HTTP/3 error mapping
/// and the `CloseWebTransportSession` capsule.
#[test]
fn webtransport_echo_end_to_end() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client(format!("https://{addr}/echo?token=abc"), |session| {
		Box::pin(async move {
			// Bidirectional echo.
			let (mut send, mut recv) = session.open_bi(Default::default()).await.expect("open_bi");
			send.write_all(PAYLOAD).await.expect("write");
			drop(send.finish());
			assert_eq!(read_all(&mut recv).await, PAYLOAD, "bidi echo");

			// Unidirectional, both directions.
			let mut send = session.open_uni(Default::default()).await.expect("open_uni");
			send.write_all(PAYLOAD).await.expect("write");
			drop(send.finish());
			let mut recv = session.accept_uni().await.expect("accept_uni");
			assert_eq!(read_all(&mut recv).await, PAYLOAD, "uni echo");

			// Datagram echo.
			session
				.send_datagram(PAYLOAD, Default::default())
				.expect("send datagram");
			let echoed = session.recv_datagram().await.expect("read datagram");
			assert_eq!(&echoed[..], PAYLOAD, "datagram echo");

			// The close code and reason must reach the server intact.
			session.close(CLOSE_CODE, CLOSE_REASON);
			session.closed().await;
		})
	});

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			assert_eq!(conn.protocol(), Some("h3"), "negotiated ALPN");

			let request = quic::web::Request::accept(conn).await.expect("handshake");
			assert_eq!(request.request().url.path(), "/echo");
			assert_eq!(request.request().url.query(), Some("token=abc"));
			let debug = format!("{request:?}");
			assert!(
				debug.contains("/echo") && !debug.contains("token=abc"),
				"query leaked: {debug}"
			);
			assert_eq!(request.request().protocols, [PROTO.to_string()]);
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			assert_eq!(session.protocol(), Some(PROTO), "negotiated subprotocol");

			// Bidirectional echo.
			let (send, mut recv) = kio::wait(|waiter| session.poll_accept_bi(waiter))
				.await
				.expect("accept_bi");
			let payload = drain(&mut recv).await;
			write_finish(send, &payload).await;

			// Unidirectional, both directions.
			let mut recv = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("accept_uni");
			let payload = drain(&mut recv).await;
			let send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			write_finish(send, &payload).await;

			// Datagram echo.
			let datagram = kio::wait(|waiter| session.poll_recv_datagram(waiter))
				.await
				.expect("recv datagram");
			session
				.send_datagram(datagram, Default::default())
				.expect("send datagram");

			// The peer's close arrives as a capsule; its code must come back
			// out of the H3 mapping as itself.
			let err = kio::wait(|waiter| session.poll_closed(waiter)).await;
			match err {
				quic::web::Error::Closed(code, reason) => {
					assert_eq!(code, CLOSE_CODE, "close code");
					assert_eq!(reason, CLOSE_REASON, "close reason");
				}
				other => panic!("expected an application close, got {other:?}"),
			}
		})
		.expect("worker");

	client.join().expect("client thread");
}

#[test]
fn webtransport_accepts_a_buffered_uni_after_the_peer_close() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let client = tokio_client(format!("https://{}/tail", endpoint.local_addr()), |session| {
		Box::pin(async move {
			let mut send = session.open_uni(Default::default()).await.expect("open uni");
			send.write_all(PAYLOAD).await.expect("write");
			let send = send.finish();
			assert!(send.closed().await.expect("FIN delivered").is_none());
			session.close(0, "done");
			session.closed().await;
		})
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			kio::wait(|waiter| session.poll_closed(waiter)).await;
			let mut recv = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("buffered uni precedes the close");
			assert_eq!(drain(&mut recv).await, PAYLOAD);
			assert!(kio::wait(|waiter| session.poll_accept_uni(waiter)).await.is_err());
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// A FIN closes a receive stream without reading, and a finished sender observes its ACK.
#[test]
fn a_clean_finish_closes_a_stream() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let client = tokio_client(format!("https://{}/fin", endpoint.local_addr()), |session| {
		Box::pin(async move {
			let send = session.open_uni(Default::default()).await.expect("open uni");
			drop(send.finish());
			let mut recv = session.accept_uni().await.expect("accept uni");
			assert_eq!(read_all(&mut recv).await, PAYLOAD);
			session.close(0, "done");
			session.closed().await;
		})
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			let mut recv = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("accept uni");
			let closed = within(&handle, "the FIN", kio::wait(|waiter| recv.poll_closed(waiter))).await;
			assert!(closed.is_ok(), "{closed:?}");

			let mut send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open uni");
			send.write_all(PAYLOAD).await.expect("write");
			let closed = within(&handle, "the ACK", send.finish()).await;
			assert!(closed.is_ok(), "{closed:?}");
			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// An offset past the payload resolves once the peer acknowledges it, header and all. A reset
/// drops the handle to the stream but keeps that answer, while bytes it cut before their
/// acknowledgment fail.
#[test]
fn an_offset_stays_acknowledged_through_a_reset() {
	use moq_net::transport::poll::SendStream;

	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let (read_tx, read_rx) = tokio::sync::oneshot::channel::<()>();
	let client = tokio_client(format!("https://{}/acked", endpoint.local_addr()), |session| {
		Box::pin(async move {
			let mut recv = session.accept_uni().await.expect("accept uni");
			let mut read = Vec::new();
			let mut buf = [0u8; 4096];
			while read.len() < PAYLOAD.len() {
				let n = recv.read(&mut &mut buf[..]).await.expect("read").expect("data");
				read.extend_from_slice(&buf[..n]);
			}
			assert_eq!(read, PAYLOAD);
			read_tx.send(()).expect("server waits");
			session.closed().await;
		})
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			let mut send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open uni");
			send.write_all(PAYLOAD).await.expect("write");
			let payload = SendStream::offset(&send);
			let acked = within(
				&handle,
				"the ACK",
				kio::wait(|waiter| send.poll_acked(waiter, &payload)),
			)
			.await;
			assert!(matches!(acked, Ok(())), "{acked:?}");
			// The ACK says the client's stack holds the payload, not that the client read it, and
			// the reset below discards whatever it holds unread past the header.
			within(&handle, "the client's read", read_rx)
				.await
				.expect("client read");

			// The connection is driven on this thread, so nothing acknowledges this before the reset.
			let written = SendStream::poll_write(&mut send, &kio::Waiter::noop(), b"more");
			assert!(matches!(written, Poll::Ready(Ok(4))), "{written:?}");
			let cut = SendStream::offset(&send);
			SendStream::reset(&mut send, 1);
			let acked = |offset| SendStream::poll_acked(&send, &kio::Waiter::noop(), offset);
			assert!(matches!(acked(&payload), Poll::Ready(Ok(()))), "the reset forgot it");
			assert!(matches!(acked(&cut), Poll::Ready(Err(_))), "the reset cut it");
			assert_eq!(SendStream::offset(&send), cut);

			session.close(0, "done");
			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// Out of the peer's connection window, an open still returns its stream at once and the
/// stream's header waits for room with its data, so an open waits only for stream credit.
#[test]
fn an_open_waits_only_for_stream_credit() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let payload = vec![0xa5; 64 * 1024];
	// The client reads nothing until the server opened its second stream.
	let (opened, wait) = tokio::sync::oneshot::channel::<()>();
	let url = format!("https://{}/window", endpoint.local_addr());
	let expected = payload.clone();
	let client = std::thread::spawn(move || {
		let _ = rind_rustls::default_provider().install_default();
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("tokio runtime");
		rt.block_on(async move {
			let request =
				moq_tokio::quic::web::ConnectRequest::new(url::Url::parse(&url).expect("url")).with_protocol(PROTO);
			let mut transport = moq_tokio::quic::driver::transport::Config::default();
			transport.limits.receive_window = std::num::NonZeroU64::new(16 * 1024);
			let session = crate::support::web_connect(request, transport).await.expect("connect");
			wait.await.expect("the server opened both streams");
			let mut read = Vec::new();
			for _ in 0..2 {
				let mut recv = session.accept_uni().await.expect("accept uni");
				read.push(read_all(&mut recv).await);
			}
			read.sort_by_key(Vec::len);
			assert_eq!(read, [b"second".to_vec(), expected]);
			session.close(0, "done");
			session.closed().await;
		});
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			let mut first = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open uni");
			let mut rest = bytes::Bytes::from(payload);
			while matches!(
				first.poll_write_buf(&kio::Waiter::noop(), &mut rest),
				Poll::Ready(Ok(_))
			) {}
			assert!(!rest.is_empty(), "the client's window never ran out");
			let Poll::Ready(Ok(mut second)) = session.poll_open_uni(&kio::Waiter::noop(), Default::default()) else {
				panic!("the open waited on more than stream credit");
			};
			// A stream finished before its header fits could never deliver its FIN.
			let Poll::Ready(Ok(mut empty)) = session.poll_open_uni(&kio::Waiter::noop(), Default::default()) else {
				panic!("the open waited on more than stream credit");
			};
			assert!(matches!(
				moq_net::transport::poll::SendStream::finish(&mut empty),
				Err(quic::web::send::Error::Unsent)
			));
			assert!(matches!(
				empty.poll_closed(&kio::Waiter::noop()),
				Poll::Ready(Err(quic::web::send::Error::Unsent))
			));
			drop(empty);
			opened.send(()).expect("the client waits");
			first.write_all(rest).await.expect("write");
			second.write_all(&b"second"[..]).await.expect("write");
			let (first, second) = (first.finish(), second.finish());
			kio::wait(|waiter| session.poll_closed(waiter)).await;
			drop((first, second));
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// A datagram that names no session, or another one, is dropped rather than ending the session.
#[test]
fn a_stray_datagram_is_dropped() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let client = tokio_client(format!("https://{}/stray", endpoint.local_addr()), |session| {
		Box::pin(async move {
			// Session IDs are client bidi stream IDs, so 1 is never one; an empty datagram names none.
			for stray in [&[0x01, b'x'][..], &[][..]] {
				session
					.connection()
					.send_datagram(stray, Default::default())
					.expect("send stray datagram");
			}
			session
				.send_datagram(PAYLOAD, Default::default())
				.expect("send datagram");
			let echoed = session.recv_datagram().await.expect("read datagram");
			assert_eq!(&echoed[..], PAYLOAD, "datagram echo");
			session.close(0, "done");
			session.closed().await;
		})
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			let datagram = within(
				&handle,
				"the datagram",
				kio::wait(|waiter| session.poll_recv_datagram(waiter)),
			)
			.await
			.expect("a stray datagram does not end the session");
			assert_eq!(&datagram[..], PAYLOAD);
			session
				.send_datagram(datagram, Default::default())
				.expect("send datagram");
			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// Leased bytes handed back unread hold the close watch off, rather than being discarded
/// behind a clean end; once read through a lease, the stream ends.
#[test]
fn an_unread_lease_holds_the_close_watch_off() {
	use bytes::Buf as _;
	use std::task::Poll;

	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let client = tokio_client(format!("https://{}/lease", endpoint.local_addr()), |session| {
		Box::pin(async move {
			let mut send = session.open_uni(Default::default()).await.expect("open uni");
			send.write_all(PAYLOAD).await.expect("write");
			assert!(send.finish().await.expect("FIN delivered").is_none());
			let mut recv = session.accept_uni().await.expect("accept uni");
			assert_eq!(read_all(&mut recv).await, b"read");
			session.close(0, "done");
			session.closed().await;
		})
	});
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");
			let mut recv = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("accept uni");
			// Wanting more than was sent resolves only at the FIN; the lease drops unread.
			let fin = within(
				&handle,
				"the FIN",
				kio::wait(|waiter| {
					recv.poll_lease(waiter, PAYLOAD.len() + 1)
						.map(|lease| lease.map(|lease| lease.is_fin()))
				}),
			)
			.await;
			assert!(fin.expect("lease"));
			assert!(recv.poll_closed(&kio::Waiter::noop()).is_pending());

			let waiter = kio::Waiter::noop();
			let Poll::Ready(lease) = recv.poll_lease(&waiter, PAYLOAD.len()) else {
				panic!("restored bytes are leasable");
			};
			let mut lease = lease.expect("lease");
			assert_eq!(lease.copy_to_bytes(PAYLOAD.len()), PAYLOAD);
			lease.release();
			assert!(matches!(recv.poll_closed(&kio::Waiter::noop()), Poll::Ready(Ok(()))));

			// Tell the peer the stream was read through, so it can finish.
			let send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open uni");
			write_finish(send, b"read").await;
			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");
	client.join().expect("client thread");
}

/// A whole moq-lite session over WebTransport: subprotocol negotiation, SETUP
/// on the bidirectional stream, announce, subscribe, and a group on a
/// unidirectional stream, with the tokio stack as the subscriber. This is the
/// browser-to-relay path end to end.
#[test]
fn lite_session_over_webtransport() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");

	let (pub_origin, pub_driver) = origin::Producer::new(origin::Config::default());
	let origins = std::thread::spawn(move || {
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("tokio runtime");
		rt.block_on(moq_net::clock::run(pub_driver));
	});

	let broadcast = pub_origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("data", timed())
		.expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			PAYLOAD,
		))
		.expect("append group");
	group.finish().expect("finish group");

	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client(format!("https://{addr}/"), |session| {
		Box::pin(async move {
			assert_eq!(session.protocol(), Some(PROTO), "negotiated subprotocol");
			let (sub_origin, sub_driver) = origin::Producer::new(origin::Config::default());
			let driver = tokio::spawn(moq_net::clock::run(sub_driver));

			let (moq, session_driver) = moq_net::Client::new()
				.with_subscriber(sub_origin.clone())
				.connect(moq_net::clock::Instant::now(), session)
				.await
				.expect("connect");
			tokio::spawn(moq_net::clock::run(session_driver));

			let bc = {
				let consumer = sub_origin.consume();
				consumer
					.follow("test", None)
					.unwrap()
					.available()
					.await
					.expect("broadcast resolves")
					.unwrap()
			};
			let mut track = bc
				.track("data")
				.expect("track")
				.subscribe(None)
				.await
				.expect("subscribe");
			let mut group = track
				.recv_group()
				.await
				.expect("recv group")
				.expect("track closed prematurely");
			let frame = group.read_frame().await.expect("read frame").expect("frame");
			assert_eq!(&frame.payload[..], PAYLOAD);

			moq.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			drop(sub_origin);
			driver.await.expect("subscriber origin driver");
		})
	});

	let serve_origin = pub_origin.clone();
	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			// The WebTransport equivalent of ALPN: pick the moq version.
			let protocol = request.request().protocols.iter().find(|p| *p == PROTO).cloned();
			let mut response = moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK);
			if let Some(protocol) = &protocol {
				response = response.with_protocol(protocol);
			}
			let session = request.respond(response).await.expect("respond");

			let (session, driver) = moq_net::Server::new()
				.with_publisher(&serve_origin)
				.accept(
					moq_net::clock::Instant::now(),
					moq_uring::transport::Local::new(session),
				)
				.await
				.expect("accept");
			let task_handle = handle.clone();
			handle.spawn(async move {
				let _ = task_handle.run(driver).await;
			});
			session.closed().await;
		})
		.expect("worker");

	drop(worker);
	drop(broadcast);
	drop(track);
	drop(pub_origin);
	client.join().expect("client thread");
	origins.join().expect("origin driver");
}

/// A client whose CONNECT is expected to fail, reporting how it failed.
fn tokio_client_err(url: String) -> std::thread::JoinHandle<moq_tokio::quic::web::Error> {
	std::thread::spawn(move || {
		let _ = rind_rustls::default_provider().install_default();
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("tokio runtime");
		rt.block_on(async move {
			let request =
				moq_tokio::quic::web::ConnectRequest::new(url::Url::parse(&url).expect("url")).with_protocol(PROTO);
			// The server answers by closing, so the failure has to arrive as
			// that close. Waiting out the idle timeout would "fail" too, ten
			// seconds later, which is what a peer sees when a close is
			// published to the application before it reaches the wire.
			kio::clock::timeout(
				std::time::Duration::from_secs(3),
				crate::support::web_connect(request, Default::default()),
			)
			.await
			.expect("the CONNECT must fail before the idle timeout")
			.expect_err("the CONNECT must fail")
		})
	})
}

/// A handshake the server abandons must close the connection.
///
/// Dropping the public `Connection` does not: the endpoint keeps it, its
/// routes, and its driver task until the driver sees a terminal state, and the
/// backlog stopped counting it at accept. The peer picks which subprotocols it
/// offers, so answering with one it did not is a path it controls.
#[test]
fn an_abandoned_handshake_closes_the_connection() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client_err(format!("https://{addr}/"));

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let watch = conn.clone();
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let err = request
				.respond(
					moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol("never-offered"),
				)
				.await
				.expect_err("a subprotocol the peer did not offer");
			assert!(
				matches!(err, quic::web::Error::Handshake(quic::web::HandshakeError::Protocol(_))),
				"got {err:?}"
			);

			// Nothing here closed it by hand; the guard on the dropped request
			// is what does.
			within(&handle, "the abandoned connection to close", watch.closed()).await;
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// A handshake dropped before its first poll, as when its deadline has already
/// passed, still closes the connection.
#[test]
fn an_unpolled_handshake_closes_the_connection() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client_err(format!("https://{addr}/"));

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let watch = conn.clone();
			drop(quic::web::Request::accept(conn));
			within(&handle, "the unpolled handshake's connection to close", watch.closed()).await;
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// A rejection reaches the peer as the status it was sent.
///
/// The HTTP/3 critical streams (the peer's control and QPACK streams, and
/// ours) have to outlive the response: RFC 9114 makes closing one a connection
/// error, so tearing them down would show an H3 failure instead of the 404.
#[test]
fn a_rejection_reaches_the_peer() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client_err(format!("https://{addr}/nope"));

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			within(
				&handle,
				"the rejection to be delivered",
				request.reject(http::StatusCode::NOT_FOUND),
			)
			.await
			.expect("reject");
		})
		.expect("worker");

	let err = client.join().expect("client thread");
	assert!(
		matches!(
			&err,
			moq_tokio::quic::web::Error::Handshake(moq_tokio::quic::web::HandshakeError::Status(404))
		),
		"got {err:?}"
	);
}

/// A local rejection refuses success and non-error statuses before writing any response.
#[test]
fn a_rejection_refuses_non_error_statuses() {
	use futures::FutureExt;
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();
	// 600 is a valid HTTP status, but no error.
	for status in [100, 200, 204, 302, 600] {
		let client = tokio_client_err(format!("https://{addr}/nope"));
		worker
			.block_on(async {
				let conn = endpoint.accept().await.unwrap();
				let watch = conn.clone();
				let request = quic::web::Request::accept(conn).await.unwrap();
				assert!(matches!(
					request
						.reject(http::StatusCode::from_u16(status).unwrap())
						.now_or_never(),
					Some(Err(quic::web::Error::Handshake(quic::web::HandshakeError::Status(_))))
				));
				watch.closed().await;
			})
			.unwrap();
		client.join().expect("client thread");
	}
}

/// Dropping a web-mode stream cancels it with a WebTransport code, not the
/// raw zero the inner stream would send.
///
/// moq cancels a subscription by dropping its stream, so this is the ordinary
/// path: unmapped, a browser reads it as an HTTP/3 stream error instead.
#[test]
fn a_dropped_stream_carries_a_webtransport_code() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client(format!("https://{addr}/"), |session| {
		Box::pin(async move {
			// The server writes this and then drops the stream unfinished.
			let mut recv = session.accept_uni().await.expect("accept_uni");
			let mut buf = [0u8; 4096];
			let n = recv.read(&mut &mut buf[..]).await.expect("read").expect("payload");
			assert_eq!(&buf[..n], PAYLOAD);

			// Tell it we have the payload, so the reset below cannot race it.
			let mut ack = session.open_uni(Default::default()).await.expect("open_uni");
			ack.write_all(&b"ack"[..]).await.expect("write");
			drop(ack.finish());

			let err = recv.read(&mut &mut buf[..]).await.expect_err("the server dropped it");
			assert!(
				matches!(err, moq_tokio::quic::web::recv::Error::Reset(0)),
				"got {err:?}"
			);

			// And the other direction: the server drops the read half of this
			// one, which must arrive as a WebTransport cancellation too.
			let mut send = session.open_uni(Default::default()).await.expect("open_uni");
			let err = loop {
				match send.write_all(PAYLOAD).await {
					Ok(()) => tokio::task::yield_now().await,
					Err(err) => break err,
				}
			};
			assert!(
				matches!(err, moq_tokio::quic::web::send::Error::Stopped(0)),
				"got {err:?}"
			);

			session.close(CLOSE_CODE, CLOSE_REASON);
			session.closed().await;
		})
	});

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");

			let mut send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			let mut payload = PAYLOAD;
			while !payload.is_empty() {
				let n = kio::wait(|waiter| send.poll_write(waiter, payload))
					.await
					.expect("write");
				payload = &payload[n..];
			}

			let mut ack = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("accept_uni");
			assert_eq!(drain(&mut ack).await, b"ack");
			drop(send);

			// The client's stream, whose read half we abandon.
			let mut recv = kio::wait(|waiter| session.poll_accept_uni(waiter))
				.await
				.expect("accept_uni");
			let mut buf = [0u8; 4096];
			kio::wait(|waiter| recv.poll_read(waiter, &mut buf))
				.await
				.expect("read");
			drop(recv);

			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// Write all of `buf` to a raw QUIC stream.
async fn write_raw(send: &mut quic::send::Stream, buf: &[u8]) {
	send.write_all(buf).await.expect("write");
}

/// Append whatever arrives next on a raw QUIC stream, failing on its end.
async fn read_more(recv: &mut quic::recv::Stream, out: &mut Vec<u8>) {
	let mut buf = [0u8; 4096];
	let n = recv
		.read(&mut &mut buf[..])
		.await
		.expect("read")
		.expect("the stream ended early");
	out.extend_from_slice(&buf[..n]);
}

/// A stream reset before any payload still delivers its WebTransport header,
/// so the peer attributes the reset to the session rather than dropping a
/// stream it cannot place: uring to tokio, and back.
#[test]
fn a_reset_stream_keeps_its_header() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client(format!("https://{addr}/"), |session| {
		Box::pin(async move {
			let mut recv = session.accept_uni().await.expect("accept_uni");
			let err = recv.read_chunk(usize::MAX).await.expect_err("the server reset it");
			assert!(
				matches!(err, moq_tokio::quic::web::recv::Error::Reset(7)),
				"got {err:?}"
			);

			session.open_uni(Default::default()).await.expect("open_uni").reset(8);
			session.closed().await;
		})
	});

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");

			// Reset before any payload.
			let send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			send.reset(7);

			let mut recv = within(
				&handle,
				"the client's reset stream",
				kio::wait(|waiter| session.poll_accept_uni(waiter)),
			)
			.await
			.expect("accept_uni");
			let mut buf = [0u8; 16];
			let err = kio::wait(|waiter| recv.poll_read(waiter, &mut buf))
				.await
				.expect_err("the client reset it");
			assert!(matches!(err, quic::web::recv::Error::Reset(8)), "got {err:?}");

			session.close(CLOSE_CODE, CLOSE_REASON);
			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// What can't arrive by its deadline isn't sent: a stream is reset with the deadline's code, still
/// after its WebTransport header, and a datagram is dropped.
#[test]
fn a_deadline_gives_up_what_would_be_late() {
	use moq_net::transport::poll::Deadline;
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = tokio_client(format!("https://{addr}/"), |session| {
		Box::pin(async move {
			for _ in 0..2 {
				let mut recv = session.accept_uni().await.expect("accept_uni");
				let err = recv.read_chunk(usize::MAX).await.expect_err("the server gave it up");
				assert!(
					matches!(err, moq_tokio::quic::web::recv::Error::Reset(7)),
					"got {err:?}"
				);
			}
			let datagram = session.recv_datagram().await.expect("recv_datagram");
			assert_eq!(datagram, "on time");
			session.close(CLOSE_CODE, CLOSE_REASON);
			session.closed().await;
		})
	});

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");

			// Set ahead of the header, then behind it in the same turn, before either is sent.
			for written in [false, true] {
				let mut send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
					.await
					.expect("open_uni");
				let write = |send: &mut quic::web::send::Stream| {
					let written = send.poll_write(&kio::Waiter::noop(), PAYLOAD);
					assert!(matches!(written, Poll::Ready(Ok(_))), "{written:?}");
				};
				if written {
					write(&mut send);
				}
				// Already here, so nothing arrives by then.
				assert!(send.set_deadline(Some(Deadline::new(kio::clock::now(), 7))));
				if !written {
					write(&mut send);
				}
				let closed = within(
					&handle,
					"the deadline's stop",
					kio::wait(|waiter| moq_net::transport::poll::SendStream::poll_closed(&send, waiter)),
				)
				.await;
				assert!(matches!(closed, Err(quic::web::send::Error::Stopped(7))), "{closed:?}");
			}

			let now = kio::clock::now();
			let later = now.saturating_add(std::time::Duration::from_secs(60));
			for (payload, deadline) in [("late", now), ("on time", later)] {
				session
					.send_datagram_by(payload.as_bytes(), Default::default(), deadline)
					.expect("send_datagram_by");
			}
			kio::wait(|waiter| session.poll_closed(waiter)).await;
			assert_eq!(session.stats().deadline.datagrams, 1);
			assert_eq!(session.stats().deadline.streams, 2);
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// A stream reset before its header fits the connection's credit carried nothing, so it
/// goes out as a plain reset the peer drops unseen, and the next stream arrives intact.
#[test]
fn a_stream_reset_before_its_header_fits_never_reaches_the_session() {
	use std::task::Poll;

	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let endpoint = h3_endpoint(&handle, &certs);
	let addr = endpoint.local_addr();

	let client = std::thread::spawn(move || {
		let _ = rind_rustls::default_provider().install_default();
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("tokio runtime");
		rt.block_on(async move {
			// Little enough connection credit for the server to run out of
			let mut transport = moq_tokio::quic::driver::transport::Config::default();
			transport.limits.receive_window = std::num::NonZeroU64::new(16 * 1024);
			let request =
				moq_tokio::quic::web::ConnectRequest::new(url::Url::parse(&format!("https://{addr}/")).unwrap())
					.with_protocol(PROTO);
			let session = crate::support::web_connect(request, transport).await.expect("connect");

			// Reading the filler returns the credit the last stream waits on.
			let mut filler = session.accept_uni().await.expect("accept_uni");
			read_all(&mut filler).await;

			let accept = kio::clock::timeout(std::time::Duration::from_secs(5), session.accept_uni());
			let mut recv = accept.await.expect("the last stream arrives").expect("accept_uni");
			assert_eq!(read_all(&mut recv).await, PAYLOAD);
			// Only now, so the close cannot overtake the last stream.
			session.close(CLOSE_CODE, CLOSE_REASON);
			session.closed().await;
		});
	});

	worker
		.block_on(async move {
			let conn = endpoint.accept().await.expect("accept");
			let request = quic::web::Request::accept(conn).await.expect("handshake");
			let session = request
				.respond(moq_uring::quic::web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTO))
				.await
				.expect("respond");

			// Spend all of the connection credit on a filler stream.
			let mut filler = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			let chunk = [0u8; 1024];
			while let Poll::Ready(n) = filler.poll_write(&kio::Waiter::noop(), &chunk) {
				n.expect("write");
			}
			drop(filler.finish());

			let send = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			send.reset(7);

			let last = kio::wait(|waiter| session.poll_open_uni(waiter, Default::default()))
				.await
				.expect("open_uni");
			write_finish(last, PAYLOAD).await;

			kio::wait(|waiter| session.poll_closed(waiter)).await;
		})
		.expect("worker");

	client.join().expect("client thread");
}

/// Closing a session and dropping it on the spot still delivers the close
/// capsule, with the HTTP/3 critical streams open underneath it.
///
/// Dropping the last handle must not take the server's control stream down
/// before the capsule goes out: RFC 9114 makes that a connection error, and a
/// browser reports it in place of the code and reason. No Rust client treats
/// it as fatal, so this one is hand-rolled and checks the stream directly.
#[test]
fn a_dropped_session_delivers_its_close() {
	dropped_session_delivers_close(true);
}

#[test]
fn the_last_web_session_drop_delivers_a_close_capsule() {
	dropped_session_delivers_close(false);
}

fn dropped_session_delivers_close(explicit: bool) {
	use bytes::Buf as _;

	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let server = h3_endpoint(&handle, &certs);
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("client socket");
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), sock).expect("client endpoint");
	let dial = quic::client::Config::new(support::client_tls(&["h3"]));

	worker
		.block_on(async {
			let peer = client
				.connect(&dial, server.local_addr(), "localhost")
				.await
				.expect("dial");
			let conn = server.accept().await.expect("accept");
			let watch = conn.clone();

			// The client half of the handshake: SETTINGS, then the CONNECT.
			let mut control = peer.open_uni(Default::default()).await.expect("control stream");
			let mut settings = web_transport_proto::Settings::default();
			settings.enable_webtransport(1);
			let mut bytes = Vec::new();
			settings.encode(&mut bytes);
			write_raw(&mut control, &bytes).await;

			let (mut connect_send, mut connect_recv) = peer.open_bi(Default::default()).await.expect("CONNECT stream");
			let url = url::Url::parse(&format!("https://localhost:{}/", server.local_addr().port())).expect("url");
			let mut bytes = Vec::new();
			web_transport_proto::ConnectRequest::new(url)
				.encode(&mut bytes)
				.expect("encode CONNECT");
			write_raw(&mut connect_send, &bytes).await;

			let request = within(&handle, "the CONNECT", quic::web::Request::accept(conn))
				.await
				.expect("handshake");
			let session = request.ok().await.expect("respond");
			let remaining = session.clone();
			drop(session);

			let mut response = Vec::new();
			let consumed = loop {
				read_more(&mut connect_recv, &mut response).await;
				let mut peek = response.as_slice();
				match web_transport_proto::ConnectResponse::decode(&mut peek) {
					Ok(decoded) => {
						assert_eq!(decoded.status, http::StatusCode::OK);
						break response.len() - peek.len();
					}
					Err(web_transport_proto::ConnectError::UnexpectedEnd) => {}
					Err(err) => panic!("bad CONNECT response: {err}"),
				}
			};
			let mut capsules = response.split_off(consumed);

			// The server's control stream, read past its SETTINGS so that
			// anything it reports from here on is the stream ending.
			let mut server_control = peer.accept_uni().await.expect("server control stream");
			let mut received = Vec::new();
			loop {
				read_more(&mut server_control, &mut received).await;
				if web_transport_proto::Settings::decode(&mut received.as_slice()).is_ok() {
					break;
				}
			}

			let (code, reason) = if explicit {
				remaining.close(CLOSE_CODE, CLOSE_REASON);
				(CLOSE_CODE, CLOSE_REASON)
			} else {
				(0, "dropped")
			};
			drop(remaining);

			let capsule = within(&handle, "the close capsule", async {
				loop {
					let mut peek = capsules.as_slice();
					if let Ok((frame, mut payload)) = web_transport_proto::Frame::read(&mut peek) {
						assert_eq!(frame, web_transport_proto::Frame::DATA, "only DATA carries capsules");
						let capsule = web_transport_proto::Capsule::decode(&mut payload).expect("a whole capsule");
						assert!(!payload.has_remaining(), "one capsule");
						break capsule;
					}
					read_more(&mut connect_recv, &mut capsules).await;
				}
			})
			.await;
			assert_eq!(
				capsule,
				web_transport_proto::Capsule::CloseWebTransportSession {
					code,
					reason: reason.to_string(),
				}
			);

			// Everything sent before the capsule has been processed by now,
			// including a reset of the control stream had the drop caused one.
			let mut buf = [0u8; 64];
			let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
			match std::pin::pin!(server_control.read(&mut &mut buf[..])).poll(&mut cx) {
				std::task::Poll::Pending => {}
				other => panic!("the server's control stream ended under the capsule: {other:?}"),
			}

			// The peer acts on the capsule, as a browser would.
			peer.close(0u32.into(), "");
			within(&handle, "the connection to close", watch.closed()).await;
			drop(control);
		})
		.expect("worker");
}

/// A close resets every stream the server sends on, stops every stream the peer
/// sends on, and writes its capsule only once the peer reset them, since Chrome crashes on a capsule arriving under a
/// write in flight (https://issues.chromium.org/issues/589817008). It
/// classifies the streams nobody accepted itself, so the HTTP/3 control,
/// QPACK, and CONNECT streams stay open, and so does one still mid-header.
#[test]
fn a_close_waits_for_the_peer_to_reset_its_streams() {
	const WT_SESSION_GONE: u64 = 0x170d7b68;

	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let server = h3_endpoint(&handle, &certs);
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("client socket");
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), sock).expect("client endpoint");
	let dial = quic::client::Config::new(support::client_tls(&["h3"]));

	worker
		.block_on(async {
			let peer = client
				.connect(&dial, server.local_addr(), "localhost")
				.await
				.expect("dial");
			let conn = server.accept().await.expect("accept");

			let mut control = peer.open_uni(Default::default()).await.expect("control stream");
			let mut settings = web_transport_proto::Settings::default();
			settings.enable_webtransport(1);
			let mut bytes = Vec::new();
			settings.encode(&mut bytes);
			write_raw(&mut control, &bytes).await;

			let (mut connect_send, mut connect_recv) = peer.open_bi(Default::default()).await.expect("CONNECT stream");
			let url = url::Url::parse(&format!("https://localhost:{}/", server.local_addr().port())).expect("url");
			let mut bytes = Vec::new();
			web_transport_proto::ConnectRequest::new(url)
				.encode(&mut bytes)
				.expect("encode CONNECT");
			write_raw(&mut connect_send, &bytes).await;

			let request = within(&handle, "the CONNECT", quic::web::Request::accept(conn))
				.await
				.expect("handshake");
			let session = request.ok().await.expect("respond");

			// A QPACK stream, and a bidi and a uni stream the page is still writing.
			let session_id = u64::from(connect_send.id());
			let mut qpack = peer.open_uni(Default::default()).await.expect("qpack");
			let mut header = Vec::new();
			web_transport_proto::StreamUni::QPACK_ENCODER.encode(&mut header);
			write_raw(&mut qpack, &header).await;
			let (mut bi, mut bi_recv) = peer.open_bi(Default::default()).await.expect("bi");
			let mut header = Vec::new();
			web_transport_proto::Frame::WEBTRANSPORT.encode(&mut header);
			web_transport_proto::VarInt::try_from(session_id)
				.unwrap()
				.encode(&mut header);
			write_raw(&mut bi, &header).await;
			let mut uni = peer.open_uni(Default::default()).await.expect("uni");
			let mut header = Vec::new();
			web_transport_proto::StreamUni::WEBTRANSPORT.encode(&mut header);
			web_transport_proto::VarInt::try_from(session_id)
				.unwrap()
				.encode(&mut header);
			write_raw(&mut uni, &header).await;
			// And one stalled mid-header, which may yet turn out to be QPACK:
			// it is spared, and holds neither the other streams' stops nor the
			// capsule.
			let mut stalled = peer.open_uni(Default::default()).await.expect("stalled");
			write_raw(&mut stalled, &[0x40]).await;
			// The session holds the uni stream but never accepts the bidi one,
			// which the close classifies itself. The client resets neither
			// until both are stopped, so the capsule cannot go before the bidi
			// stream arrives, and the QPACK stream is spared whoever classifies it.
			let _held = within(
				&handle,
				"the uni stream",
				kio::wait(|waiter| session.poll_accept_uni(waiter)),
			)
			.await
			.expect("accept uni");

			session.close(CLOSE_CODE, CLOSE_REASON);
			let gone = quic::VarInt::from_u64(WT_SESSION_GONE).unwrap();
			for stream in [&uni, &bi] {
				let stop = within(&handle, "the stop", stream.closed()).await.expect("stopped");
				assert_eq!(stop, Some(gone));
			}
			// The server's half of the bidi stream is reset as well, ending the read.
			let mut buf = [0u8; 64];
			let read = within(&handle, "the reset", bi_recv.read(&mut &mut buf[..])).await;
			assert!(
				matches!(read, Err(quic::recv::Error::Reset(code)) if code == gone),
				"{read:?}"
			);
			let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
			let mut response = Vec::new();
			let consumed = loop {
				read_more(&mut connect_recv, &mut response).await;
				let mut peek = response.as_slice();
				match web_transport_proto::ConnectResponse::decode(&mut peek) {
					Ok(_) => break response.len() - peek.len(),
					Err(web_transport_proto::ConnectError::UnexpectedEnd) => {}
					Err(err) => panic!("bad CONNECT response: {err}"),
				}
			};
			assert_eq!(consumed, response.len(), "the capsule arrived before the resets");
			match std::pin::pin!(connect_recv.read(&mut &mut buf[..])).poll(&mut cx) {
				std::task::Poll::Pending => {}
				other => panic!("the capsule arrived before the resets: {other:?}"),
			}

			uni.reset(gone);
			bi.reset(gone);
			let mut capsules = Vec::new();
			let capsule = within(&handle, "the close capsule", async {
				loop {
					let mut peek = capsules.as_slice();
					if let Ok((_, mut payload)) = web_transport_proto::Frame::read(&mut peek) {
						break web_transport_proto::Capsule::decode(&mut payload).expect("a whole capsule");
					}
					read_more(&mut connect_recv, &mut capsules).await;
				}
			})
			.await;
			assert_eq!(
				capsule,
				web_transport_proto::Capsule::CloseWebTransportSession {
					code: CLOSE_CODE,
					reason: CLOSE_REASON.to_string(),
				}
			);
			// Any stop of these would have been sent with the two above, long
			// before the capsule. Checked on the peer rather than by counting
			// the server's STOP_SENDING frames, which includes loss probes'
			// resends whenever an ACK runs late.
			for (what, stream) in [
				("control", &control),
				("CONNECT", &connect_send),
				("QPACK", &qpack),
				("mid-header", &stalled),
			] {
				match std::pin::pin!(stream.closed()).poll(&mut cx) {
					std::task::Poll::Pending => {}
					other => panic!("the {what} stream was stopped: {other:?}"),
				}
			}
		})
		.expect("worker");
}

/// A close capsule written in the same burst as the CONNECT headers, before
/// any answer, still closes the session with its code: the handshake must
/// hand the bytes it read past the headers to the capsule reader.
#[test]
fn a_capsule_pipelined_with_the_connect_closes_the_session() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let server = h3_endpoint(&handle, &certs);
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("client socket");
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), sock).expect("client endpoint");
	let dial = quic::client::Config::new(support::client_tls(&["h3"]));

	worker
		.block_on(async {
			let peer = client
				.connect(&dial, server.local_addr(), "localhost")
				.await
				.expect("dial");
			let conn = server.accept().await.expect("accept");

			let mut control = peer.open_uni(Default::default()).await.expect("control stream");
			let mut settings = web_transport_proto::Settings::default();
			settings.enable_webtransport(1);
			let mut bytes = Vec::new();
			settings.encode(&mut bytes);
			write_raw(&mut control, &bytes).await;

			let (mut connect_send, _connect_recv) = peer.open_bi(Default::default()).await.expect("CONNECT stream");
			let url = url::Url::parse(&format!("https://localhost:{}/", server.local_addr().port())).expect("url");
			let mut bytes = Vec::new();
			web_transport_proto::ConnectRequest::new(url)
				.encode(&mut bytes)
				.expect("encode CONNECT");
			let mut capsule = Vec::new();
			web_transport_proto::Capsule::CloseWebTransportSession {
				code: CLOSE_CODE,
				reason: CLOSE_REASON.to_string(),
			}
			.encode(&mut capsule);
			web_transport_proto::Frame::DATA.encode(&mut bytes);
			web_transport_proto::VarInt::from_u64(capsule.len() as u64)
				.expect("short capsule")
				.encode(&mut bytes);
			bytes.extend_from_slice(&capsule);
			write_raw(&mut connect_send, &bytes).await;

			let request = within(&handle, "the CONNECT", quic::web::Request::accept(conn))
				.await
				.expect("handshake");
			let session = request.ok().await.expect("respond");
			let err = within(
				&handle,
				"the pipelined close",
				kio::wait(|waiter| session.poll_closed(waiter)),
			)
			.await;
			match err {
				quic::web::Error::Closed(code, reason) => {
					assert_eq!(code, CLOSE_CODE, "close code");
					assert_eq!(reason, CLOSE_REASON, "close reason");
				}
				other => panic!("expected the pipelined close, got {other:?}"),
			}
			drop(control);
		})
		.expect("worker");
}

/// A pending HTTP/3 handshake owns the connection even before it has read
/// SETTINGS or CONNECT. Both suspension points must close on cancellation.
fn cancelling_a_pending_web_handshake(send_settings: bool) {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let server = h3_endpoint(&handle, &certs);
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("client socket");
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), sock).expect("client endpoint");
	let dial = quic::client::Config::new(support::client_tls(&["h3"]));

	worker
		.block_on(async {
			let peer = client
				.connect(&dial, server.local_addr(), "localhost")
				.await
				.expect("dial");
			let conn = server.accept().await.expect("accept");
			let watch = conn.clone();
			let mut control = None;
			if send_settings {
				let before = watch.stats().udp_rx.bytes;
				let mut stream = peer.open_uni(Default::default()).await.expect("control stream");
				let mut settings = web_transport_proto::Settings::default();
				settings.enable_webtransport(1);
				let mut bytes = Vec::new();
				settings.encode(&mut bytes);
				stream.write_all(bytes.as_slice()).await.expect("write settings");
				control = Some(stream);
				within(&handle, "peer SETTINGS to arrive", async {
					loop {
						if watch.stats().udp_rx.bytes > before {
							break;
						}
						let mut tick = moq_uring::Timer::after(&handle, std::time::Duration::from_millis(10));
						kio::wait(|waiter| tick.poll(waiter)).await;
					}
				})
				.await;
			}

			let mut handshake = Box::pin(quic::web::Request::accept(conn));
			std::future::poll_fn(|cx| {
				assert!(
					handshake.as_mut().poll(cx).is_pending(),
					"the handshake must await peer input"
				);
				std::task::Poll::Ready(())
			})
			.await;
			drop(handshake);

			let err = within(&handle, "cancelled WebTransport connection to close", watch.closed()).await;
			assert!(matches!(err, quic::Error::App { code: 0x101, .. }), "got {err:?}");
			within(&handle, "peer to receive the close", peer.closed()).await;
			drop(control);

			let sibling = within(
				&handle,
				"sibling dial",
				client.connect(&dial, server.local_addr(), "localhost"),
			)
			.await
			.expect("sibling dial");
			let accepted = within(&handle, "sibling accept", server.accept())
				.await
				.expect("sibling accept");
			assert_eq!(sibling.protocol(), Some("h3"));
			assert_eq!(accepted.protocol(), Some("h3"));
		})
		.expect("worker");
}

#[test]
fn cancelling_before_peer_settings_closes_the_connection() {
	cancelling_a_pending_web_handshake(false);
}

#[test]
fn cancelling_while_awaiting_connect_closes_the_connection() {
	cancelling_a_pending_web_handshake(true);
}

/// Stalled headers hold stream credit while ready streams and fragmented tails still arrive.
#[test]
fn partial_headers_do_not_block_ready_streams() {
	let Some(worker) = worker("web") else {
		return;
	};
	drop(worker);
	for pending in [0, 64, 256] {
		for ready in [1, 16] {
			super::web_headers::run(pending, ready, 16);
		}
	}
}

/// More streams than one poll sorts.
const MANY: usize = 96;
/// The most a poll sorts before it yields.
const SORT_BUDGET: usize = 32;
const GONE: quic::VarInt = quic::VarInt::from_u32(0x170d7b68);

/// A raw QUIC peer that drives HTTP/3 by hand, and the uring session it opened.
struct Peer {
	conn: quic::Connection,
	control: quic::send::Stream,
	connect: (quic::send::Stream, quic::recv::Stream),
	_endpoints: [quic::Endpoint; 2],
}

impl Peer {
	/// Open the session once `before` has opened the streams that precede SETTINGS, returning
	/// how many times the server's handshake yielded once everything had arrived.
	async fn connect(
		handle: &moq_uring::Handle,
		certs: &support::Certs,
		before: impl AsyncFnOnce(&quic::Connection),
	) -> (Self, quic::web::Session, usize) {
		Self::connect_within(handle, certs, None, before).await
	}

	/// [`Self::connect`] to a server whose connection receive window is `window` bytes, or the
	/// default.
	async fn connect_within(
		handle: &moq_uring::Handle,
		certs: &support::Certs,
		window: Option<std::num::NonZeroU64>,
		before: impl AsyncFnOnce(&quic::Connection),
	) -> (Self, quic::web::Session, usize) {
		let mut server = quic::server::Config::new(certs.server(&["h3"]));
		server.transport.limits.max_streams = std::num::NonZeroU64::new(4 * MANY as u64);
		if window.is_some() {
			server.transport.limits.receive_window = window;
		}
		let socket = || {
			handle
				.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
				.expect("socket")
		};
		let server = quic::Endpoint::new(quic::endpoint::Config::default().with_server(server), socket()).unwrap();
		let client = quic::Endpoint::new(Default::default(), socket()).unwrap();
		let dial = quic::client::Config::new(support::client_tls(&["h3"]));
		let conn = client.connect(&dial, server.local_addr(), "localhost").await.unwrap();
		let accepted = server.accept().await.unwrap();

		before(&conn).await;
		let mut settings = web_transport_proto::Settings::default();
		settings.enable_webtransport(1);
		let mut bytes = Vec::new();
		settings.encode(&mut bytes);
		let control = open_uni(&conn, &bytes, false).await.unwrap();
		let mut connect = conn.open_bi(Default::default()).await.unwrap();
		let url = url::Url::parse("https://localhost/").unwrap();
		let mut bytes = Vec::new();
		web_transport_proto::ConnectRequest::new(url)
			.encode(&mut bytes)
			.unwrap();
		write_raw(&mut connect.0, &bytes).await;
		settle(&conn).await;

		let mut request = Box::pin(quic::web::Request::accept(accepted));
		let (yields, request) = count_yields(|waiter| waiter.poll_future(request.as_mut()));
		let session = request.expect("handshake").ok().await.expect("respond");
		let peer = Self {
			conn,
			control,
			connect,
			_endpoints: [server, client],
		};
		(peer, session, yields)
	}

	/// Send the close capsule.
	async fn close(&mut self, code: u32, reason: &str) {
		let mut capsule = Vec::new();
		web_transport_proto::Capsule::CloseWebTransportSession {
			code,
			reason: reason.to_string(),
		}
		.encode(&mut capsule);
		let mut bytes = Vec::new();
		web_transport_proto::Frame::DATA.encode(&mut bytes);
		web_transport_proto::VarInt::from_u64(capsule.len() as u64)
			.unwrap()
			.encode(&mut bytes);
		bytes.extend_from_slice(&capsule);
		write_raw(&mut self.connect.0, &bytes).await;
	}
}

/// Open a raw unidirectional stream carrying `bytes`, finished if `fin`.
async fn open_uni(conn: &quic::Connection, bytes: &[u8], fin: bool) -> Option<quic::send::Stream> {
	let mut send = conn.open_uni(Default::default()).await.expect("open uni");
	write_raw(&mut send, bytes).await;
	if fin {
		drop(send.finish());
		return None;
	}
	Some(send)
}

/// Wait until the peer received everything sent so far, which an acknowledged stream of an
/// unknown type written last shows: loopback does not reorder.
async fn settle(conn: &quic::Connection) {
	let mut last = conn.open_uni(Default::default()).await.expect("open uni");
	write_raw(&mut last, &[0x21]).await;
	last.finish().closed().await.expect("acknowledged");
}

struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: std::sync::Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

/// Poll until ready, returning how many polls yielded first. Each must have woken its waiter,
/// since nothing else would.
fn count_yields<T>(mut poll: impl FnMut(&kio::Waiter) -> Poll<T>) -> (usize, T) {
	let mut yields = 0;
	loop {
		let woken = std::sync::Arc::new(Woken(Default::default()));
		let waiter = kio::Waiter::new(woken.clone().into());
		if let Poll::Ready(value) = poll(&waiter) {
			return (yields, value);
		}
		assert!(
			woken.0.load(std::sync::atomic::Ordering::SeqCst),
			"pending without a wake"
		);
		yields += 1;
	}
}

/// Accepts and datagram receives skip a bounded number of arrivals per poll, then still find the
/// session's own.
#[test]
fn accepts_yield_between_skipped_arrivals() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;

			// Another session's streams, those of an unknown type, and those with no header.
			for skipped in [&[0x40, 0x54, 0x04][..], &[0x21], &[]] {
				for _ in 0..MANY {
					open_uni(&peer.conn, skipped, true).await;
				}
				let _own = open_uni(&peer.conn, &[0x40, 0x54, 0x00, b'x'], false).await;
				settle(&peer.conn).await;
				let (yields, recv) = count_yields(|waiter| session.poll_accept_uni(waiter));
				assert_eq!(recv.unwrap().read_chunk(1).await.unwrap().unwrap(), &b"x"[..]);
				assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
			}

			let mut held = Vec::new();
			for header in std::iter::repeat_n(&[0x21][..], MANY).chain([&[0x40, 0x41, 0x00][..]]) {
				let (mut send, recv) = peer.conn.open_bi(Default::default()).await.unwrap();
				write_raw(&mut send, header).await;
				held.push((send, recv));
			}
			settle(&peer.conn).await;
			let (yields, stream) = count_yields(|waiter| session.poll_accept_bi(waiter));
			stream.unwrap();
			assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");

			for _ in 0..MANY {
				peer.conn.send_datagram(&[0x01][..], Default::default()).unwrap();
			}
			peer.conn.send_datagram(&b"\0ok"[..], Default::default()).unwrap();
			settle(&peer.conn).await;
			let (yields, datagram) = count_yields(|waiter| session.poll_recv_datagram(waiter));
			assert_eq!(datagram.unwrap(), &b"ok"[..]);
			assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
		})
		.expect("worker");
}

/// Ahead of SETTINGS, one poll sorts a bounded number of streams, and a WebTransport stream is
/// kept only while it still holds its credit.
#[test]
fn handshake_keeps_only_streams_holding_credit() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (peer, session, yields) = Peer::connect(&handle, &certs, async |conn| {
				for _ in 0..MANY {
					open_uni(conn, &[0x40, 0x54, 0x00], true).await;
				}
				open_uni(conn, &[0x40, 0x54, 0x00, b'x'], true).await;
			})
			.await;
			assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
			let mut recv = within(&handle, "the kept stream", session.accept_uni()).await.unwrap();
			assert_eq!(recv.read_to_end(8).await.unwrap(), b"x");
			drop(peer);
		})
		.expect("worker");
}

/// What the peer sends on the HTTP/3 critical streams never holds the connection window, however
/// much that is, nor keeps a stuck one from evicting the least urgent stream. They stay open, since
/// stopping one would end the connection.
#[test]
fn critical_streams_never_hold_the_window() {
	use bytes::Buf;

	const WINDOW: usize = 16 * 1024;
	const UNIT: usize = 12 * 1024;
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let window = std::num::NonZeroU64::new(WINDOW as u64);
			let (mut peer, session, _) = Peer::connect_within(&handle, &certs, window, async |_| {}).await;
			let mut encoder = open_uni(&peer.conn, &[0x02], false).await.unwrap();
			let mut decoder = open_uni(&peer.conn, &[0x03], false).await.unwrap();

			// Each takes several windows, so the writes end only as their credit comes back.
			let flood = vec![0; 4 * WINDOW];
			for stream in [&mut encoder, &mut decoder, &mut peer.control] {
				let mut flooded = std::pin::pin!(async {
					write_raw(stream, &flood).await;
					settle(&peer.conn).await;
				});
				let flooded = kio::wait(|waiter| {
					assert!(session.poll_accept_uni(waiter).is_pending());
					waiter.poll_future(flooded.as_mut())
				});
				within(&handle, "the flood", flooded).await;
			}
			assert_eq!(session.stats().credit.evicted, 0);

			// Two units arrive in part, and neither has room for the rest.
			let mut unit = vec![0x40, 0x54, 0x00];
			unit.resize(3 + UNIT, b'x');
			let _low = open_uni(&peer.conn, &unit[..UNIT / 2], false).await.unwrap();
			let mut low = within(&handle, "the low stream", session.accept_uni()).await.unwrap();
			low.set_priority(0);
			let reading = async {
				let mut high = session.accept_uni().await.unwrap();
				high.set_priority(1);
				let low = kio::wait(|waiter| {
					let lease = low.poll_lease(waiter, UNIT);
					lease.map(|lease| lease.map(|lease| lease.remaining()))
				});
				let high = kio::wait(|waiter| {
					let lease = high.poll_lease(waiter, UNIT);
					lease.map(|lease| lease.map(|lease| lease.remaining()))
				});
				futures::join!(low, high)
			};
			let both = async { futures::join!(open_uni(&peer.conn, &unit, false), reading) };
			let (_high, (low, high)) = within(&handle, "an eviction", both).await;
			assert!(matches!(low, Err(quic::web::recv::Error::Evicted)), "{low:?}");
			assert_eq!(high.unwrap(), UNIT);
			for stream in [&encoder, &decoder, &peer.control] {
				let closed = stream.poll_closed(&kio::Waiter::noop());
				assert!(closed.is_pending(), "a critical stream was stopped");
			}
		})
		.expect("worker");
}

/// A close sorts every arrival before it ends any stream, however many polls that takes, so none
/// of the session's is spared as mid-header.
#[test]
fn a_close_sorts_past_a_yield() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;
			let qpack = open_uni(&peer.conn, &[0x02], false).await.unwrap();
			let mut own = Vec::new();
			for _ in 0..MANY {
				own.push(open_uni(&peer.conn, &[0x40], false).await.unwrap());
			}
			settle(&peer.conn).await;
			// Accept them all mid-header, then let every header complete: first more than a
			// poll's worth that end naming another session, leaving nothing to wait for, then
			// the session's own.
			for _ in 0..MANY {
				assert!(session.poll_accept_uni(&kio::Waiter::noop()).is_pending());
			}
			for mut other in own.drain(..MANY - 8) {
				write_raw(&mut other, &[0x54, 0x04]).await;
				drop(other.finish());
			}
			for send in &mut own {
				write_raw(send, &[0x54, 0x00]).await;
			}
			settle(&peer.conn).await;

			session.close(CLOSE_CODE, CLOSE_REASON);
			for send in own {
				let stop = within(&handle, "the stop", send.closed()).await.expect("stopped");
				assert_eq!(stop, Some(GONE));
				send.reset(GONE);
			}
			for (what, stream) in [("QPACK", &qpack), ("control", &peer.control)] {
				assert!(
					stream.poll_closed(&kio::Waiter::noop()).is_pending(),
					"the {what} stream was stopped"
				);
			}
		})
		.expect("worker");
}

/// A stream ended with WT_SESSION_GONE means the peer closed the session: no further stream is
/// accepted, and without a reason within the grace the session ends, along with every wait.
#[test]
fn session_gone_ends_the_session() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;
			let send = open_uni(&peer.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
			let mut recv = within(&handle, "the stream", session.accept_uni()).await.unwrap();
			let start = kio::clock::Instant::now();
			send.reset(GONE);
			let mut read = Box::pin(recv.read_chunk(1));
			// Reading the reset is what tells the session.
			let mut tick = moq_uring::Timer::after(&handle, std::time::Duration::from_millis(200));
			kio::wait(|waiter| {
				assert!(waiter.poll_future(read.as_mut()).is_pending(), "no reason yet");
				tick.poll(waiter)
			})
			.await;

			let _later = open_uni(&peer.conn, &[0x40, 0x54, 0x00, b'x'], false).await.unwrap();
			settle(&peer.conn).await;
			assert!(session.poll_accept_uni(&kio::Waiter::noop()).is_pending());
			assert!(session.poll_accept_bi(&kio::Waiter::noop()).is_pending());

			// Parked across the end, which wakes it to drain what arrived.
			within(&handle, "the accept", session.accept_uni()).await.unwrap();
			let err = within(&handle, "the read", read).await.unwrap_err();
			assert!(
				matches!(err, quic::web::recv::Error::Session(quic::web::Error::Closed(0, _))),
				"{err:?}"
			);
			let err = within(&handle, "the session", session.closed()).await;
			assert!(matches!(err, quic::web::Error::Closed(0, _)), "{err:?}");
			assert!(start.elapsed() >= std::time::Duration::from_secs(2));
		})
		.expect("worker");
}

/// A closing peer may hold its capsule for a whole grace of its own, waiting on our streams, so
/// the reason still counts after that long.
#[test]
fn session_gone_waits_out_the_peers_grace() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (mut peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;
			let send = open_uni(&peer.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
			let mut recv = within(&handle, "the stream", session.accept_uni()).await.unwrap();
			send.reset(GONE);
			let mut read = Box::pin(recv.read_chunk(1));
			let mut hold = moq_uring::Timer::after(&handle, std::time::Duration::from_millis(1500));
			kio::wait(|waiter| {
				assert!(waiter.poll_future(read.as_mut()).is_pending(), "no reason yet");
				hold.poll(waiter)
			})
			.await;
			peer.close(CLOSE_CODE, CLOSE_REASON).await;
			let err = within(&handle, "the read", read).await.unwrap_err();
			assert!(
				matches!(&err, quic::web::recv::Error::Session(quic::web::Error::Closed(CLOSE_CODE, reason)) if reason == CLOSE_REASON),
				"{err:?}"
			);
		})
		.expect("worker");
}

/// A local close while the peer's reason is awaited owns the teardown, so the grace running out
/// does not end the connection under its capsule.
#[test]
fn session_gone_leaves_a_local_close_alone() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let (peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;
			// Never reset, so the close waits out its own grace before the capsule.
			let _open = open_uni(&peer.conn, &[0x40, 0x54, 0x00], false).await;
			let _held = within(&handle, "the stream", session.accept_uni()).await.unwrap();
			let send = open_uni(&peer.conn, &[0x40, 0x54, 0x00], false).await.unwrap();
			let mut recv = within(&handle, "the stream", session.accept_uni()).await.unwrap();
			send.reset(GONE);
			let mut read = Box::pin(recv.read_chunk(1));
			let mut hold = moq_uring::Timer::after(&handle, std::time::Duration::from_millis(1500));
			kio::wait(|waiter| {
				assert!(waiter.poll_future(read.as_mut()).is_pending(), "no reason yet");
				hold.poll(waiter)
			})
			.await;
			session.close(CLOSE_CODE, CLOSE_REASON);
			let err = within(&handle, "the close", peer.conn.closed()).await;
			let expected = web_transport_proto::error_to_http3(CLOSE_CODE);
			assert!(
				matches!(&err, quic::Error::App { code, reason } if *code == expected && reason == CLOSE_REASON),
				"{err:?}"
			);
		})
		.expect("worker");
}

/// A connection closed without a capsule, by either end, reports its own reason, not a clean end,
/// whichever of the session's tasks hears of it first.
#[test]
fn a_connection_close_keeps_its_reason() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let code = quic::VarInt::from_u64(web_transport_proto::error_to_http3(CLOSE_CODE)).unwrap();
			for _ in 0..8 {
				for ours in [false, true] {
					let (peer, session, _) = Peer::connect(&handle, &certs, async |_| {}).await;
					let conn = if ours { session.connection() } else { &peer.conn };
					conn.close(code, CLOSE_REASON);
					let err = within(&handle, "the session", session.closed()).await;
					assert!(
						matches!(&err, quic::web::Error::Closed(CLOSE_CODE, reason) if reason == CLOSE_REASON),
						"{err:?}"
					);
				}
			}
		})
		.expect("worker");
}
