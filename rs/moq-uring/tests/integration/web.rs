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

/// Bytes the peer leaves on the HTTP/3 streams nobody reads neither keep a stuck window from
/// evicting the least urgent stream nor get those streams stopped, which would end the connection.
#[test]
fn unread_critical_streams_let_a_stuck_window_evict() {
	use bytes::Buf;

	const UNIT: usize = 12 * 1024;
	let Some(mut worker) = worker("web") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	worker
		.block_on(async {
			let window = std::num::NonZeroU64::new(16 * 1024);
			let (mut peer, session, _) = Peer::connect_within(&handle, &certs, window, async |_| {}).await;
			// A reserved frame, as browsers send, and a QPACK encoder's instructions.
			write_raw(&mut peer.control, &[0x21, 0x02, b'h', b'i']).await;
			let qpack = open_uni(&peer.conn, &[0x02, 0x20], false).await.unwrap();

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
			for stream in [&peer.control, &qpack] {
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
