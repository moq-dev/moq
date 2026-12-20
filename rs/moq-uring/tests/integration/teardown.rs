//! What survives a worker that stops the moment its work is handed over.
//!
//! Both halves of the send path stage rather than syscall: `TxBuf::send`
//! stages an SQE and `Shared::push` only enters the ring when the submission
//! queue fills, so a datagram handed to a socket can still be sitting in
//! userspace when the caller returns from `block_on`. Dropping the worker is
//! what has to close that window, and these pin it shut at both layers: a raw
//! datagram, and a QUIC close whose CONNECTION_CLOSE is the last thing a
//! one-shot client ever sends.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support::{self, worker};

use std::net::UdpSocket;
use std::time::Duration;

use moq_uring::{Config, Worker, quic, udp};

const ALPN: &str = "moq-uring-teardown";
const CLOSE_CODE: u32 = 42;
const CLOSE_REASON: &str = "done";

/// A datagram staged by the last turn before `block_on` returns still reaches
/// the wire: the worker's drop submits what is left staged and waits for the
/// completions.
#[test]
fn a_send_staged_on_the_way_out_still_goes() {
	let Some(mut worker) = worker("teardown") else { return };
	let handle = worker.handle();

	let peer = UdpSocket::bind("127.0.0.1:0").expect("bind peer");
	peer.set_read_timeout(Some(Duration::from_secs(5)))
		.expect("read timeout");
	let peer_addr = peer.local_addr().expect("peer addr");

	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("socket");

	// Nothing re-enters the ring after this: the future resolves on the same
	// turn that stages the send, and `block_on` returns without pumping.
	worker
		.block_on(async {
			let mut tx = sock.acquire().await.expect("acquire");
			tx.extend_from_slice(b"bye");
			tx.send(udp::Transmit::new(peer_addr, 3)).expect("send");
		})
		.expect("worker");
	drop(sock);
	drop(worker);

	let mut buf = [0u8; 16];
	let (len, _) = peer.recv_from(&mut buf).expect("the staged send reached the wire");
	assert_eq!(&buf[..len], b"bye");
}

fn server_config(certs: &support::Certs) -> quic::server::Config {
	quic::server::Config::new(certs.server(&[ALPN]))
}

fn dial_config() -> quic::client::Config {
	quic::client::Config::new(support::client_tls(&[ALPN]))
}

/// The one-shot client shape: dial, close, wait for the close to be published,
/// then stop the runtime outright. The peer must learn the application code
/// rather than idle out, which is what a lost CONNECTION_CLOSE would look
/// like.
#[test]
fn a_published_close_has_already_left_the_client() {
	let Some(mut client_worker) = worker("teardown") else {
		return;
	};
	let certs = support::certs().expect("certificates");

	let server_sock = UdpSocket::bind("127.0.0.1:0").expect("bind server");
	let server_addr = server_sock.local_addr().expect("server addr");

	// The server outlives the client's teardown, so its verdict is only about
	// what the client managed to send. It reports in once serving, so a setup
	// failure fails here instead of as a dial that idles out.
	let (ready, started) = std::sync::mpsc::channel();
	let server = std::thread::spawn(move || -> quic::Error {
		let mut worker = Worker::new(Config::default()).expect("server worker");
		let handle = worker.handle();
		let sock = handle.udp(server_sock, udp::Config::default()).expect("server socket");
		let endpoint = quic::Endpoint::new(
			quic::endpoint::Config::default().with_server(server_config(&certs)),
			sock,
		)
		.expect("endpoint");
		ready.send(()).expect("test alive");
		worker
			.block_on(async move {
				let conn = endpoint.accept().await.expect("accept");
				conn.closed().await
			})
			.expect("server worker")
	});
	started.recv().expect("the server thread failed to start");

	let handle = client_worker.handle();
	let sock = handle
		.udp(
			UdpSocket::bind("127.0.0.1:0").expect("bind client"),
			udp::Config::default(),
		)
		.expect("client socket");
	let endpoint = quic::Endpoint::new(quic::endpoint::Config::default(), sock).expect("client endpoint");

	client_worker
		.block_on(async move {
			let conn = endpoint
				.connect(&dial_config(), server_addr, "localhost")
				.await
				.expect("dial");
			conn.close(CLOSE_CODE.into(), CLOSE_REASON);
			conn.closed().await;
		})
		.expect("client worker");
	drop(client_worker);

	let err = server.join().expect("server thread");
	assert!(
		matches!(&err, quic::Error::App { code, reason } if *code == u64::from(CLOSE_CODE) && reason == CLOSE_REASON),
		"the server saw {err} instead of the application close"
	);
}

/// A waker counting its wakes, standing in for a task parked on a handle.
#[derive(Default)]
struct Wakes(std::sync::atomic::AtomicUsize);

impl std::task::Wake for Wakes {
	fn wake(self: std::sync::Arc<Self>) {
		self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	}
}

/// Poll `future` once, as a task that nothing will ever wake.
fn once<F: std::future::Future>(future: F) -> std::task::Poll<F::Output> {
	let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
	std::pin::pin!(future).poll(&mut cx)
}

/// Handles taken out of `block_on` outlive the worker that drove them. They
/// fail instead of pending, parked ones are woken, and data already received
/// is still read.
#[test]
fn handles_outliving_the_worker_fail() {
	use std::task::{Context, Poll, Waker};

	let Some(mut worker) = worker("teardown") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let socket = || {
		handle
			.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
			.expect("socket")
	};
	let server = quic::Endpoint::new(
		quic::endpoint::Config::default().with_server(server_config(&certs)),
		socket(),
	)
	.expect("server endpoint");
	let client = quic::Endpoint::new(quic::endpoint::Config::default(), socket()).expect("client endpoint");

	let (conn, mut send, mut recv) = worker
		.block_on(async move {
			let dialed = client
				.connect(&dial_config(), server.local_addr(), "localhost")
				.await
				.expect("dial");
			let conn = server.accept().await.expect("accept");
			let mut send = dialed.open_uni(Default::default()).await.expect("open");
			send.write_all(&b"hello"[..]).await.expect("write");
			let mut recv = conn.accept_uni().await.expect("accept stream");
			// Take part of it, so the rest is received but unread.
			let mut head = [0; 2];
			recv.read_exact(&mut head).await.expect("read");
			(conn, send, recv)
		})
		.expect("worker");

	// A task parked on the connection's end while the worker still exists.
	let wakes = std::sync::Arc::new(Wakes::default());
	let parked = Waker::from(wakes.clone());
	let mut closed = std::pin::pin!(conn.closed());
	assert!(closed.as_mut().poll(&mut Context::from_waker(&parked)).is_pending());
	drop(worker);
	assert!(
		wakes.0.load(std::sync::atomic::Ordering::SeqCst) > 0,
		"the parked close watch was never woken"
	);
	assert!(matches!(
		closed.poll(&mut Context::from_waker(Waker::noop())),
		Poll::Ready(quic::Error::Io(_))
	));

	assert!(matches!(once(conn.accept_uni()), Poll::Ready(Err(_))));
	assert!(matches!(once(conn.open_bi(Default::default())), Poll::Ready(Err(_))));
	assert!(matches!(
		conn.send_datagram(&b"late"[..], Default::default()),
		Err(quic::datagram::Error::Connection(quic::Error::Io(_)))
	));
	assert!(matches!(once(send.write_all(&b"late"[..])), Poll::Ready(Err(_))));

	let mut tail = Vec::new();
	assert!(matches!(once(recv.read(&mut tail)), Poll::Ready(Ok(Some(3)))));
	assert_eq!(tail, b"llo");
	assert!(matches!(once(recv.read(&mut tail)), Poll::Ready(Err(_))));
}

/// A dial's driver is spawned while the dial is polled, so a worker that is not
/// turning again holds it in its newly spawned queue, never polled. Dropping the
/// worker drops that driver, which has to fail the connection rather than leave
/// the handshake waiting on a loop that is gone.
#[test]
fn a_driver_that_never_ran_fails_its_handshake() {
	use std::task::{Context, Poll, Waker};

	let Some(worker) = worker("teardown") else { return };
	let handle = worker.handle();
	let client = quic::Endpoint::new(
		quic::endpoint::Config::default(),
		handle
			.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
			.expect("socket"),
	)
	.expect("client endpoint");
	// Nobody answers, and the worker never turns to look.
	let silent = UdpSocket::bind("127.0.0.1:0").expect("bind silent peer");

	let config = dial_config();
	let remote = silent.local_addr().expect("silent addr");
	let mut dial = std::pin::pin!(client.connect(&config, remote, "localhost"));
	let wakes = std::sync::Arc::new(Wakes::default());
	let parked = Waker::from(wakes.clone());
	assert!(
		dial.as_mut().poll(&mut Context::from_waker(&parked)).is_pending(),
		"the handshake cannot finish without a worker turn"
	);

	drop(worker);
	assert!(
		wakes.0.load(std::sync::atomic::Ordering::SeqCst) > 0,
		"the parked dial was never woken"
	);
	assert!(matches!(
		dial.as_mut().poll(&mut Context::from_waker(Waker::noop())),
		Poll::Ready(Err(quic::Error::Io(_)))
	));
}

/// No operation need be in flight for a future to be waiting. A checked-out
/// transmit slot, for example, can be held beyond the lifetime of the worker.
#[test]
fn shutdown_wakes_socket_and_endpoint_waiters() {
	use test_env::schedule::Signal;

	let Some(worker) = worker("teardown") else { return };
	let handle = worker.handle();
	let socket = || {
		let mut config = udp::Config::default();
		config.tx_buffers_max = 1;
		handle.udp(UdpSocket::bind("127.0.0.1:0").unwrap(), config).unwrap()
	};
	let server = quic::Endpoint::new(
		quic::endpoint::Config::default().with_server(server_config(&support::certs().unwrap())),
		socket(),
	)
	.unwrap();
	let raw = socket();
	let std::task::Poll::Ready(Ok(_held)) = raw.poll_acquire(&kio::Waiter::noop()) else {
		panic!("one slot")
	};
	let waits = [Signal::new(), Signal::new(), Signal::new()].map(|(signal, waker)| (signal, kio::Waiter::new(waker)));
	assert!(raw.poll_acquire(&waits[0].1).is_pending());
	assert!(raw.poll_recv(&waits[1].1).is_pending());
	assert!(server.poll_accept(&waits[2].1).is_pending());
	drop(worker);
	assert_eq!(waits.each_ref().map(|(signal, _)| signal.take()), [true; 3]);
	assert!(matches!(raw.poll_acquire(&waits[0].1), std::task::Poll::Ready(Err(_))));
	assert!(matches!(raw.poll_recv(&waits[1].1), std::task::Poll::Ready(Err(_))));
	assert!(matches!(
		server.poll_accept(&waits[2].1),
		std::task::Poll::Ready(Err(_))
	));
}
