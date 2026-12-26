//! How many round trips this crate's WebTransport server takes, and what stalled headers cost
//! it. `backends.rs` holds the rest.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support::{dial_config, dialer, listen, server_config, socket, within, worker};

use moq_uring::{quic, udp};

/// Advance the UDP path one flight at a time. The first server flight must
/// finish both raw QUIC and SETTINGS. The only remaining RTT is CONNECT.
#[test]
fn webtransport_startup() {
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let server = listen(&handle, server_config("h3"));
	let client = dialer(&handle);
	let dial = dial_config("h3");
	let front = socket(&handle);
	let back = socket(&handle);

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
			assert!(futures_util::poll!(&mut accept).is_pending());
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
			assert!(futures_util::poll!(&mut accept).is_pending());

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
