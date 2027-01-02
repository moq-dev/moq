//! Session tests over an in-memory byte stream, on paused tokio time.

use std::pin::Pin;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use kixel_net::transport::poll::{RecvStream as _, SendOptions, SendStream as _, Session as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::watch;

use super::*;
use crate::driver::CLOSE_TIMEOUT;
use crate::transport::Stream;
use crate::{Protocol, Version};

/// Room in each direction of the in-memory pipe.
const PIPE: usize = 64 * 1024;

fn config(version: Version) -> Config {
	Config::new(version)
}

/// Spawn the session's driver, as every caller does.
fn spawn<T: Transport + Send + 'static>((session, driver): (Session, Driver<T>)) -> Session {
	tokio::spawn(driver);
	session
}

/// Start a client and a server over `client`/`server`, waiting for both handshakes.
async fn establish(
	client: DuplexStream,
	server: DuplexStream,
	client_config: Config,
	server_config: Config,
) -> (Session, Session) {
	let client = Session::connect(Stream::new(client), client_config);
	let server = Session::accept(Stream::new(server), server_config);
	let (client, server) = tokio::join!(client, server);
	(
		spawn(client.expect("client handshake")),
		spawn(server.expect("server handshake")),
	)
}

async fn pair(client_config: Config, server_config: Config) -> (Session, Session) {
	let (client, server) = tokio::io::duplex(PIPE);
	establish(client, server, client_config, server_config).await
}

/// What a [`link`] does with the bytes in one direction.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Flow {
	/// Pass them on.
	Open,
	/// Stop reading, so the sender's writes back up.
	Stall,
	/// Discard bytes and EOF, so each end sees only silence.
	Drop,
}

/// Two pipes joined by a relay whose flow each direction a test can change.
fn link() -> (DuplexStream, DuplexStream, watch::Sender<Flow>, watch::Sender<Flow>) {
	let (client, client_relay) = tokio::io::duplex(PIPE);
	let (server_relay, server) = tokio::io::duplex(PIPE);
	let (up, up_rx) = watch::channel(Flow::Open);
	let (down, down_rx) = watch::channel(Flow::Open);
	let (client_read, client_write) = tokio::io::split(client_relay);
	let (server_read, server_write) = tokio::io::split(server_relay);
	tokio::spawn(relay(client_read, server_write, up_rx));
	tokio::spawn(relay(server_read, client_write, down_rx));
	(client, server, up, down)
}

async fn relay(
	mut from: tokio::io::ReadHalf<DuplexStream>,
	mut to: tokio::io::WriteHalf<DuplexStream>,
	mut flow: watch::Receiver<Flow>,
) {
	let mut buf = vec![0; 4096];
	loop {
		let mode = *flow.borrow_and_update();
		if mode == Flow::Stall {
			if flow.changed().await.is_err() {
				return;
			}
			continue;
		}
		let n = tokio::select! {
			n = from.read(&mut buf) => n,
			_ = flow.changed() => continue,
		};
		let Ok(n @ 1..) = n else {
			// Independent probe schedules let one peer time out before the other.
			// Keep its EOF behind the same outage as its records.
			if mode == Flow::Drop {
				let _ = flow.changed().await;
			}
			let _ = to.shutdown().await;
			return;
		};
		if mode == Flow::Open && to.write_all(&buf[..n]).await.is_err() {
			return;
		}
	}
}

fn payload(len: usize, seed: usize) -> Bytes {
	(0..len).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

async fn write_all(send: &mut SendStream, mut data: Bytes) {
	while !data.is_empty() {
		send.write_buf(&mut data).await.expect("write");
	}
}

async fn read_all(recv: &mut RecvStream) -> Result<Bytes, Error> {
	let mut buf = BytesMut::new();
	while let Some(chunk) = recv.read_chunk(usize::MAX).await? {
		buf.extend_from_slice(&chunk);
	}
	Ok(buf.freeze())
}

/// Every wire version carries the same session, bar what an earlier draft lacks: draft-00 has
/// no records and so no datagrams, and only qmux-02 negotiates RESET_STREAM_AT, so only its
/// resets keep their prefix for the peer's reader. Behaviour above the wire is tested once, on
/// the latest version.
#[tokio::test(start_paused = true)]
async fn every_version_carries_a_session() {
	for &version in Version::ALL {
		let mut client = config(version);
		client.protocol = Protocol::Negotiate(vec!["moq-lite-04".into(), "moq-lite-03".into()]);
		let mut server = config(version);
		server.protocol = Protocol::Negotiate(vec!["moq-lite-03".into()]);
		let (client, server) = pair(client, server).await;
		for session in [&client, &server] {
			assert_eq!(session.version(), version);
			assert_eq!(session.protocol(), Some("moq-lite-03"), "{version:?}");
			assert_eq!(session.reliable_reset(), version == Version::QMux02, "{version:?}");
			assert_eq!(session.max_datagram_size() > 0, version.uses_records(), "{version:?}");
		}

		// More than one record or read holds, in both directions, each ended by its FIN.
		let (request, reply) = (payload(100_000, 1), payload(100_000, 2));
		let (mut send, mut recv) = client.open_bi(SendOptions::default()).await.unwrap();
		write_all(&mut send, request.clone()).await;
		send.finish().unwrap();
		let (mut answer, mut asked) = server.accept_bi().await.unwrap();
		assert_eq!(read_all(&mut asked).await.unwrap(), request, "{version:?}");
		write_all(&mut answer, reply.clone()).await;
		answer.finish().unwrap();
		assert_eq!(read_all(&mut recv).await.unwrap(), reply, "{version:?}");
		send.closed().await.unwrap();
		answer.closed().await.unwrap();

		// A reset reaches a stream nobody is reading, and a stop its writer.
		let mut send = client.open_uni(SendOptions::default()).await.unwrap();
		write_all(&mut send, payload(16, 0)).await;
		let mut recv = server.accept_uni().await.unwrap();
		let mut reset = std::pin::pin!(kio::wait(|waiter| recv.poll_reset(waiter)));
		assert!(
			futures_poll_once(&mut reset).await.is_none(),
			"{version:?}: no reset yet"
		);
		send.reset(7);
		assert!(matches!(reset.await, Error::StreamReset(7)), "{version:?}");
		let mut send = client.open_uni(SendOptions::default()).await.unwrap();
		write_all(&mut send, payload(16, 0)).await;
		server.accept_uni().await.unwrap().stop(9);
		assert!(matches!(send.closed().await, Err(Error::StreamStop(9))), "{version:?}");

		let datagram = client.send_datagram_buf(&mut Bytes::from_static(b"hello"), SendOptions::default());
		if version.uses_records() {
			datagram.unwrap();
			assert_eq!(server.recv_datagram().await.unwrap(), "hello", "{version:?}");
		} else {
			assert!(matches!(datagram, Err(Error::DatagramsUnsupported)), "{version:?}");
		}

		// The close arrives with its code and reason though its handle drops straight after,
		// and the closing side reports it once the close is out.
		client.close(42, "bye");
		let watcher = client.clone();
		drop(client);
		for err in [server.closed().await, watcher.closed().await] {
			assert!(
				matches!(&err, Error::ApplicationClosed { code: 42, reason } if reason == "bye"),
				"{version:?}: got {err:?}"
			);
		}
	}
}

/// A transfer many times the receive windows completes only if reading returns credit:
/// MAX_STREAM_DATA for the stream and MAX_DATA for the connection.
#[tokio::test(start_paused = true)]
async fn reading_returns_flow_control_credit() {
	let mut small = config(Version::QMux02);
	small.limits.receive_window = std::num::NonZeroU64::new(kixel_net::transport::MIN_RECEIVE_WINDOW);
	small.limits.stream_receive_window = std::num::NonZeroU64::new(16 * 1024);
	let (client, server) = pair(config(Version::QMux02), small).await;

	let data = payload(4 << 20, 3);
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	let writer = {
		let data = data.clone();
		tokio::spawn(async move {
			write_all(&mut send, data).await;
			send.finish().unwrap();
			send.closed().await
		})
	};

	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(read_all(&mut recv).await.unwrap(), data);
	writer.await.unwrap().expect("the FIN was delivered");
}

/// A writer the peer gives no more credit counts one stall, timed while the peer holds it back,
/// with nothing else on the wire but pings, and ended by the credit reading returns. The
/// reader, which never ran out of credit, counts none, and counts its window held by a reader
/// that has not looked for the same time.
#[tokio::test(start_paused = true)]
async fn a_writer_out_of_credit_counts_one_stall() {
	let window = kixel_net::transport::MIN_RECEIVE_WINDOW;
	let mut small = config(Version::QMux02);
	small.limits.receive_window = std::num::NonZeroU64::new(window);
	small.limits.stream_receive_window = std::num::NonZeroU64::new(window);
	let (client, server) = pair(config(Version::QMux02), small).await;
	let (sent, received) = (client.wire().unwrap(), server.wire().unwrap());

	assert!(!sent.counts_bytes() && !received.counts_bytes());

	// One byte past the credit.
	let data = payload(window as usize + 1, 7);
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	let writer = tokio::spawn(async move {
		write_all(&mut send, data).await;
		send
	});
	let mut recv = server.accept_uni().await.unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(sent.credit_stalls(), 1);
	let held = sent.credit_stalled();
	assert!(held >= Duration::from_secs(4), "accrued {held:?} by the pings");

	read_exact(&mut recv, window as usize).await.unwrap();
	read_exact(&mut recv, 1).await.unwrap();
	let _send = writer.await.unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(sent.credit_stalls(), 1);
	let stalled = sent.credit_stalled();
	assert!(
		(Duration::from_secs(5)..Duration::from_secs(6)).contains(&stalled),
		"stalled {stalled:?}, until the read at 5s"
	);
	assert_eq!(
		(received.credit_stalls(), received.credit_stalled()),
		(0, Duration::ZERO)
	);
	// The reader looked only at 5s, so until then the receiver's window was held by it.
	let held = received.credit_held_readers();
	assert!(
		(Duration::from_secs(5)..Duration::from_secs(6)).contains(&held),
		"held {held:?}, until the read at 5s"
	);
	assert_eq!(received.credit_held_evicted(), Duration::ZERO);
	assert_eq!(sent.credit_held_readers(), Duration::ZERO);
}

/// Lease `want` bytes, returning how many were leased and handing them back unread, so they
/// keep their credit.
async fn lease(recv: &mut RecvStream, want: usize) -> Result<usize, Error> {
	kio::wait(|waiter| recv.poll_lease(waiter, want).map_ok(|lease| lease.remaining())).await
}

/// Lease `want` bytes, then read and release them, returning their credit.
async fn read_exact(recv: &mut RecvStream, want: usize) -> Result<Bytes, Error> {
	kio::wait(|waiter| {
		recv.poll_lease(waiter, want).map_ok(|mut lease| {
			let read = lease.copy_to_bytes(want);
			poll::Lease::release(lease);
			read
		})
	})
	.await
}

/// What `send` answers about the bytes below `offset`, without waiting.
fn acked(send: &SendStream, offset: &kuic::send::Offset) -> Poll<Result<(), Error>> {
	send.poll_acked(&kio::Waiter::noop(), offset)
}

/// A stream's bytes count as sent once the transport takes them, which a stalled link holds
/// back. A reset discards what the link still holds, so only the prefix that went out stays sent,
/// and egress never bills the rest.
#[tokio::test(start_paused = true)]
async fn bytes_count_as_sent_once_the_link_takes_them() {
	let (client, server, up, _down) = link();
	let (client, server) = establish(client, server, config(Version::QMux02), config(Version::QMux02)).await;

	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	let first = payload(1000, 5);
	write_all(&mut send, first.clone()).await;
	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(read_exact(&mut recv, first.len()).await.unwrap(), first);
	let went_out = send.offset();
	assert!(
		matches!(acked(&send, &went_out), Poll::Ready(Ok(()))),
		"the link took it"
	);

	up.send(Flow::Stall).unwrap();
	// More than the pipe holds, within the peer's stream window.
	write_all(&mut send, payload(2 * PIPE, 6)).await;
	let held = send.offset();
	assert!(acked(&send, &held).is_pending(), "the link holds the rest");

	// The unsent and undelivered bytes below `held`, as an observer across the reset sees them.
	let reports = Arc::new(Mutex::new(Vec::new()));
	let seen = reports.clone();
	send.observe_acks(
		&held,
		Box::new(move |unsent, unacked| seen.lock().unwrap().push((unsent, unacked))),
	);
	let unsent = send.unsent(&held);
	send.reset(1);
	assert!(
		matches!(acked(&send, &went_out), Poll::Ready(Ok(()))),
		"what went out stays sent"
	);
	assert!(
		matches!(acked(&send, &held), Poll::Ready(Err(_))),
		"the reset discarded the rest"
	);
	let written = u64::from(held);
	let (first_unsent, unacked) = reports.lock().unwrap()[0];
	assert_eq!(first_unsent, unsent);
	assert!(
		(unsent..=written - u64::from(went_out)).contains(&unacked),
		"at least what went out is delivered"
	);

	// The records assembled before the reset still go out, and nothing after them.
	up.send(Flow::Open).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(reports.lock().unwrap().last(), Some(&(unsent, unsent)));
}

/// A byte stream whose flush a test holds, as a TLS or WebSocket buffer holds what it was
/// handed until the socket takes it.
struct Gated {
	inner: Stream<DuplexStream>,
	gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
	closed: std::sync::atomic::AtomicBool,
	flush: Mutex<Option<std::task::Waker>>,
}

impl Gate {
	fn set(&self, closed: bool) {
		self.closed.store(closed, std::sync::atomic::Ordering::Release);
		if let Some(waker) = self.flush.lock().unwrap().take() {
			waker.wake();
		}
	}
}

impl Transport for Gated {
	fn bind(&mut self, config: &Config) {
		self.inner.bind(config);
	}

	fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		self.inner.poll_recv(waiter)
	}

	fn poll_ready(&mut self, _waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		Poll::Ready(Ok(()))
	}

	fn send(&mut self, record: Bytes) -> Result<(), Error> {
		self.inner.send(record)
	}

	fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.gate.closed.load(std::sync::atomic::Ordering::Acquire) {
			*self.gate.flush.lock().unwrap() = Some(waiter.waker().clone());
			return Poll::Pending;
		}
		self.inner.poll_flush(waiter)
	}

	fn poll_close(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.inner.poll_close(waiter)
	}
}

#[tokio::test(start_paused = true)]
async fn shorter_ping_deadline_wakes_a_flush_blocked_driver() {
	use kixel_net::transport::Liveness;

	let mut config = config(Version::QMux02);
	config.rtt_interval = None;
	config.idle_timeout = None;
	config.limits.ping_interval = Some(Duration::from_secs(30));
	let gate = Arc::new(Gate::default());
	let (client, server) = tokio::io::duplex(PIPE);
	let (client, server) = tokio::join!(
		Session::connect(
			Gated {
				inner: Stream::new(client),
				gate: gate.clone(),
			},
			config.clone(),
		),
		Session::accept(Stream::new(server), config)
	);
	let client = spawn(client.unwrap());
	let _server = spawn(server.unwrap());
	gate.set(true);
	client
		.send_datagram_buf(&mut Bytes::from_static(b"blocked"), SendOptions::default())
		.unwrap();
	tokio::task::yield_now().await;
	assert!(
		gate.flush.lock().unwrap().take().is_some(),
		"the driver is still flushing"
	);
	// Spend the transmit waiter. The next step only flushes and cannot take more records.
	client
		.send_datagram_buf(&mut Bytes::from_static(b"queued"), SendOptions::default())
		.unwrap();
	tokio::task::yield_now().await;
	assert!(
		gate.flush.lock().unwrap().is_some(),
		"the driver parked without transmit room"
	);

	let mut limits = kuic::Limits::default();
	limits.ping_interval = Some(Duration::from_secs(1));
	client.set_limits(limits).unwrap();
	let stale = kio::clock::timeout(
		Duration::from_secs(3),
		kio::wait(|waiter| client.poll_liveness(waiter, Liveness::Live)),
	)
	.await
	.expect("the shortened deadline wakes the blocked driver");
	assert_eq!(stale, Liveness::Stale);
}

/// What the transport only buffered is not yet sent: a stream's bytes and its finish count as
/// acknowledged once a flush pushed them out, not when the transport took them.
#[tokio::test(start_paused = true)]
async fn bytes_count_as_sent_once_flushed() {
	let gate = Arc::new(Gate::default());
	let (client, server) = tokio::io::duplex(PIPE);
	let client = Session::connect(
		Gated {
			inner: Stream::new(client),
			gate: gate.clone(),
		},
		config(Version::QMux02),
	);
	let server = Session::accept(Stream::new(server), config(Version::QMux02));
	let (client, server) = tokio::join!(client, server);
	let client = spawn(client.expect("client handshake"));
	let _server = spawn(server.expect("server handshake"));

	gate.set(true);
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, payload(100, 1)).await;
	send.finish().unwrap();
	let end = send.offset();
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(acked(&send, &end).is_pending(), "only buffered");
	let mut closed = std::pin::pin!(send.closed());
	assert!(futures_poll_once(&mut closed).await.is_none(), "FIN only buffered");

	gate.set(false);
	kio::clock::timeout(Duration::from_secs(1), closed)
		.await
		.expect("the flush acknowledged the FIN")
		.unwrap();
	assert!(matches!(acked(&send, &end), Poll::Ready(Ok(()))), "flushed");
}

/// Leased bytes keep their credit, so incomplete messages fill the receive window rather than
/// memory outside it. Once no reader can make progress, the lowest priority holder is evicted,
/// and the credit it held lets the others carry on.
#[tokio::test(start_paused = true)]
async fn partial_messages_evict_the_lowest_priority_stream() {
	const HALF: usize = 512 * 1024;
	let window = 2 * HALF as u64;
	let mut server = config(Version::QMux02);
	server.limits.receive_window = std::num::NonZeroU64::new(window);
	server.limits.stream_receive_window = std::num::NonZeroU64::new(window);
	let (client, server) = pair(config(Version::QMux02), server).await;
	assert_eq!(
		poll::Session::receive_window(&server),
		Some(net::ReceiveWindow::new(std::num::NonZeroU64::new(window), window))
	);

	let mut sends = Vec::new();
	for seed in 0..3 {
		let mut send = client.open_uni(SendOptions::default()).await.unwrap();
		write_all(&mut send, payload(1, seed)).await;
		sends.push(send);
	}
	let mut kept = server.accept_uni().await.unwrap();
	let mut evicted = server.accept_uni().await.unwrap();
	let mut waiting = server.accept_uni().await.unwrap();
	kept.set_priority(1);
	waiting.set_priority(2);

	// Two incomplete messages fill the window, and a third waits for credit.
	let (mut keep, mut evict, mut wait) = (sends.remove(0), sends.remove(0), sends.remove(0));
	write_all(&mut keep, payload(HALF - 1, 0)).await;
	write_all(&mut evict, payload(HALF - 2, 1)).await;
	let writer = tokio::spawn(async move {
		write_all(&mut wait, payload(HALF - 1, 2)).await;
		wait
	});

	// Every reader wants more than it holds, so the window is stuck.
	let kept = tokio::spawn(async move {
		let leased = lease(&mut kept, HALF + 1).await;
		(kept, leased)
	});
	let waiting = tokio::spawn(async move {
		let read = read_exact(&mut waiting, HALF).await;
		(waiting, read)
	});
	let err = lease(&mut evicted, HALF).await.expect_err("evicted");
	assert!(matches!(err, Error::Evicted), "{err}");
	assert_eq!(net::Error::close_kind(&err), net::CloseKind::Evicted);
	assert_eq!(net::Metrics::streams_evicted(&poll::Session::metrics(&server)), Some(1));
	drop(evicted);

	// The evicted stream's credit lets the waiting one through, and reading it returns
	// the credit the kept stream needs to finish its message.
	let (_waiting, read) = waiting.await.unwrap();
	assert_eq!(read.unwrap().len(), HALF);
	let _wait = writer.await.unwrap();
	write_all(&mut keep, payload(1, 0)).await;
	let (_kept, leased) = kept.await.unwrap();
	assert_eq!(leased.unwrap(), HALF + 1);
	drop(evict);
}

/// A running session widens its windows, and refuses a rate cap in kuic limits, while an
/// explicit "no cap" is fine.
#[tokio::test(start_paused = true)]
async fn set_limits_widens_and_refuses_a_rate_cap() {
	let (_client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;
	let mut limits = kuic::Limits::default();
	limits.receive_window = std::num::NonZeroU64::new(16 << 20);
	limits.receive_rate = Some(kuic::Rate::Unlimited);
	limits.send_rate = Some(kuic::Rate::Unlimited);
	server.set_limits(limits).expect("unlimited rates");
	let window = || poll::Session::receive_window(&server).unwrap().connection;
	assert_eq!(window(), std::num::NonZeroU64::new(16 << 20));

	// moq-net opens a session's window through the transport trait.
	let mut wider = net::Limits::default();
	wider.receive_window = std::num::NonZeroU64::new(32 << 20);
	poll::Session::set_limits(&server, wider).expect("widened");
	assert_eq!(window(), wider.receive_window);

	limits.send_rate = Some(kuic::Rate::BytesPerSecond(std::num::NonZeroU64::new(1000).unwrap()));
	assert!(matches!(server.set_limits(limits), Err(Error::InvalidConfig(_))));
	limits.send_rate = None;
	limits.receive_window = std::num::NonZeroU64::new(1024);
	assert!(matches!(
		server.set_limits(limits),
		Err(Error::ReceiveWindowTooSmall(_))
	));
}

/// An oversized request after a reset leaves a partial lease readable. Once its
/// tail is taken, observing the reset returns the stream slot even for a large request.
#[tokio::test(start_paused = true)]
async fn a_reset_seen_by_a_lease_frees_the_drained_stream() {
	let mut server = config(Version::QMux02);
	server.limits.max_streams = std::num::NonZeroU64::new(1);
	let (client, server) = pair(config(Version::QMux02), server).await;

	let mut first = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut first, Bytes::from_static(b"hello")).await;
	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(lease(&mut recv, 5).await.unwrap(), 5);
	assert_eq!(read_exact(&mut recv, 2).await.unwrap(), "he");
	first.reset(3);
	assert!(matches!(lease(&mut recv, 4).await, Err(Error::StreamReset(3))));
	assert_eq!(read_exact(&mut recv, 3).await.unwrap(), "llo");
	assert!(matches!(lease(&mut recv, 4).await, Err(Error::StreamReset(3))));

	kio::clock::timeout(Duration::from_secs(1), client.open_uni(SendOptions::default()))
		.await
		.expect("credit returned on the reset")
		.unwrap();
	drop(recv);
}

#[tokio::test(start_paused = true)]
async fn resets_and_stops_carry_their_codes() {
	let (client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;

	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"partial")).await;
	send.reset(7);
	let mut recv = server.accept_uni().await.unwrap();
	assert!(matches!(read_all(&mut recv).await, Err(Error::StreamReset(7))));
	// The reset sticks: it never turns into a clean end
	assert!(matches!(recv.read_chunk(usize::MAX).await, Err(Error::StreamReset(7))));

	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"unwanted")).await;
	let mut recv = server.accept_uni().await.unwrap();
	recv.stop(9);
	assert!(matches!(send.closed().await, Err(Error::StreamStop(9))));
	assert!(matches!(send.write(b"more").await, Err(Error::StreamStop(9))));

	// A stop that fails `finish` still reads as a stop, not a clean end
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"refused")).await;
	let mut recv = server.accept_uni().await.unwrap();
	recv.stop(11);
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(matches!(send.finish(), Err(Error::StreamStop(11))));
	assert!(matches!(send.closed().await, Err(Error::StreamStop(11))));
}

/// A stream the peer stopped answers with a reset, as RFC 9000 section 3.5 requires, even when
/// a `finish` came after the stop: otherwise the peer never learns its final size, and never
/// returns its stream credit.
#[tokio::test(start_paused = true)]
async fn a_stopped_stream_resets_even_after_finish() {
	let mut server = config(Version::QMux02);
	server.limits.max_streams = std::num::NonZeroU64::new(1);
	let (client, server) = pair(config(Version::QMux02), server).await;

	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"refused")).await;
	let mut recv = server.accept_uni().await.unwrap();
	recv.stop(11);
	drop(recv);
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(matches!(send.finish(), Err(Error::StreamStop(11))));
	assert!(
		matches!(send.write(b"more").await, Err(Error::StreamStop(11))),
		"still reads as the stop"
	);
	drop(send);

	let opening = client.open_uni(SendOptions::default());
	kio::clock::timeout(Duration::from_secs(1), opening)
		.await
		.expect("credit returned once the stopped stream is reset")
		.unwrap();
}

/// A send stream dropped before `finish` resets with code 0, so its reader learns it ended.
#[tokio::test(start_paused = true)]
async fn dropping_an_unfinished_send_resets_it() {
	let (client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;

	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"partial")).await;
	drop(send);
	let mut recv = server.accept_uni().await.unwrap();
	let read = kio::clock::timeout(Duration::from_secs(5), read_all(&mut recv)).await;
	assert!(matches!(read, Ok(Err(Error::StreamReset(0)))), "{read:?}");
}

#[tokio::test(start_paused = true)]
async fn the_peer_limits_concurrent_streams() {
	let mut server = config(Version::QMux02);
	server.limits.max_streams = std::num::NonZeroU64::new(1);
	let (client, server) = pair(config(Version::QMux02), server).await;

	let mut first = client.open_uni(SendOptions::default()).await.unwrap();
	let mut opening = std::pin::pin!(client.open_uni(SendOptions::default()));
	assert!(
		futures_poll_once(&mut opening).await.is_none(),
		"no credit for a second stream"
	);

	first.finish().unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	read_all(&mut recv).await.unwrap();
	drop(recv);
	opening.await.expect("credit returned once the first stream is done");
}

/// Poll `future` once, after letting every other task run.
async fn futures_poll_once<F: std::future::Future + Unpin>(future: &mut F) -> Option<F::Output> {
	kio::clock::sleep(Duration::from_millis(10)).await;
	std::future::poll_fn(|cx| {
		Poll::Ready(match Pin::new(&mut *future).poll(cx) {
			Poll::Ready(output) => Some(output),
			Poll::Pending => None,
		})
	})
	.await
}

/// A sender that never runs out of output still sends its WebSocket Pings, so
/// a peer that pings nothing and sends nothing back does not let it time out.
#[tokio::test(start_paused = true)]
async fn websocket_ping_runs_during_continuous_output() {
	use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

	use crate::transport::{Ping, WsTransport};

	// The sender's direction drains at 4 KiB per millisecond, far below what it queues
	let (a, a_relay) = tokio::io::duplex(PIPE);
	let (b_relay, b) = tokio::io::duplex(PIPE);
	let (mut a_read, mut a_write) = tokio::io::split(a_relay);
	let (mut b_read, mut b_write) = tokio::io::split(b_relay);
	tokio::spawn(async move {
		let mut buf = vec![0; 4096];
		while let Ok(n @ 1..) = a_read.read(&mut buf).await {
			if b_write.write_all(&buf[..n]).await.is_err() {
				return;
			}
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	});
	tokio::spawn(async move { tokio::io::copy(&mut b_read, &mut a_write).await });

	let a = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
	let b = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
	// No QX_PING from either side, so only the WebSocket Pings keep the sender alive
	let mut config = config(Version::QMux02);
	config.rtt_interval = None;
	config.idle_timeout = None;
	let a = WsTransport::new(a, Address::Uri).with_ping(Ping {
		interval: Duration::from_millis(10),
		timeout: Some(Duration::from_millis(500)),
	});
	let b = WsTransport::new(b, Address::Uri);
	let sender = spawn(Session::new(a, Side::Client, config.clone()).unwrap());
	let _receiver = spawn(Session::new(b, Side::Server, config).unwrap());
	while sender.max_datagram_size() == 0 {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}

	// Far past the 500ms deadline, queueing more each tick than one batch carries
	let datagrams: Vec<_> = (0..100).map(|seed| payload(1000, seed)).collect();
	for _ in 0..800 {
		for datagram in &datagrams {
			sender
				.send_datagram_buf(&mut datagram.clone(), SendOptions::default())
				.expect("the sender's keep-alive kept it open");
		}
		tokio::time::advance(Duration::from_millis(1)).await;
	}
}

/// An unfinished read hands over what already arrived, then ends with the close instead of
/// hanging.
#[tokio::test(start_paused = true)]
async fn a_close_ends_an_unfinished_read_after_its_data() {
	let (client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"tail")).await;
	let mut recv = server.accept_uni().await.unwrap();

	client.close(42, "bye");
	assert!(matches!(
		server.closed().await,
		Error::ApplicationClosed { code: 42, .. }
	));

	let mut data = BytesMut::new();
	let err = loop {
		match recv.read_chunk(usize::MAX).await {
			Ok(Some(chunk)) => data.extend_from_slice(&chunk),
			Ok(None) => panic!("an unfinished stream never finishes"),
			Err(err) => break err,
		}
	};
	assert_eq!(&data[..], b"tail");
	assert!(matches!(err, Error::ApplicationClosed { code: 42, .. }), "got {err:?}");
	drop(send);
}

/// Waits parked on the closing side end with its close instead of hanging.
#[tokio::test(start_paused = true)]
async fn a_local_close_ends_parked_waits() {
	let (_client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;
	let (_send, mut recv) = server.open_bi(SendOptions::default()).await.unwrap();
	let mut accepting = std::pin::pin!(server.accept_uni());
	let mut reading = std::pin::pin!(recv.read_chunk(usize::MAX));
	assert!(futures_poll_once(&mut accepting).await.is_none());
	assert!(futures_poll_once(&mut reading).await.is_none());

	server.close(42, "bye");
	assert!(matches!(
		accepting.await,
		Err(Error::ApplicationClosed { code: 42, .. })
	));
	let read = reading.await;
	assert!(
		matches!(read, Err(Error::ApplicationClosed { code: 42, .. })),
		"got {read:?}"
	);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_handle_closes_the_session() {
	let (client, server) = pair(config(Version::QMux01), config(Version::QMux01)).await;
	drop(client);
	let err = server.closed().await;
	assert!(matches!(err, Error::ApplicationClosed { code: 0, .. }), "got {err:?}");
}

/// A close stuck behind a peer that stopped reading gives up after [`CLOSE_TIMEOUT`]
/// rather than holding the transport open.
#[tokio::test(start_paused = true)]
async fn a_close_behind_a_stalled_peer_is_bounded() {
	let (client, server, up, _down) = link();
	let (client, _server) = establish(client, server, config(Version::QMux02), config(Version::QMux02)).await;

	up.send(Flow::Stall).unwrap();
	// Fill the pipe so the writer is mid-write when the close comes.
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	let _ = kio::clock::timeout(Duration::from_millis(100), send.write(&payload(1 << 20, 0))).await;
	kio::clock::sleep(Duration::from_millis(100)).await;

	let start = kio::clock::now();
	client.close(5, "stalled");
	let err = client.closed().await;
	assert!(matches!(err, Error::ApplicationClosed { code: 5, .. }), "got {err:?}");
	assert!(
		start.elapsed() <= CLOSE_TIMEOUT + Duration::from_millis(10),
		"took {:?}",
		start.elapsed()
	);
}

#[tokio::test(start_paused = true)]
async fn a_silent_peer_times_out() {
	let (client, server, up, down) = link();
	let (client, server) = establish(client, server, config(Version::QMux02), config(Version::QMux02)).await;

	up.send(Flow::Drop).unwrap();
	down.send(Flow::Drop).unwrap();
	let start = kio::clock::now();
	assert!(matches!(client.closed().await, Error::IdleTimeout));
	assert!(matches!(server.closed().await, Error::IdleTimeout));
	assert!(start.elapsed() >= Duration::from_secs(30) - Duration::from_secs(1));
}

/// Pings keep a quiet but present peer alive past the idle timeout.
#[tokio::test(start_paused = true)]
async fn an_idle_session_stays_up() {
	let (client, _server) = pair(config(Version::QMux01), config(Version::QMux01)).await;
	let closed = kio::clock::timeout(Duration::from_secs(120), client.closed()).await;
	assert!(closed.is_err(), "closed with {closed:?}");
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_never_sends_parameters_times_out_the_handshake() {
	let (client, _silent) = tokio::io::duplex(PIPE);
	let config = config(Version::QMux02);
	let start = kio::clock::now();
	let err = Session::connect(Stream::new(client), config).await.unwrap_err();
	assert!(matches!(err, Error::HandshakeTimeout), "got {err:?}");
	assert!(start.elapsed() >= Duration::from_secs(10));
}

/// A record over `max_record_size` closes the connection with a CONNECTION_CLOSE the
/// peer can read, rather than dropping the transport.
#[tokio::test(start_paused = true)]
async fn an_oversized_record_is_a_frame_encoding_error() {
	for max_record_size in [16382, 32768] {
		let (client, mut raw) = tokio::io::duplex(PIPE);
		let mut config = config(Version::QMux02);
		config.max_record_size = max_record_size;
		let session = spawn(Session::new(Stream::new(client), Side::Client, config).unwrap());
		// A full-sized padding record proves that the configured limit, including
		// one larger than the default, is the reader's actual boundary.
		let mut record = BytesMut::new();
		VarInt::from_u64(max_record_size).unwrap().encode(&mut record);
		record.resize(record.len() + max_record_size as usize, 0);
		VarInt::from_u64(max_record_size + 1).unwrap().encode(&mut record);
		raw.write_all(&record).await.unwrap();
		let err = session.closed().await;
		assert!(matches!(err, Error::FrameEncoding), "got {err:?}");
		let mut sent = Vec::new();
		raw.read_to_end(&mut sent).await.unwrap();
		assert!(
			sent.windows(2).any(|w| w == [0x1c, 0x07]),
			"no CONNECTION_CLOSE in {sent:02x?}"
		);
	}
}

/// A WebSocket message over the record limit, which the socket refuses before buffering it,
/// also closes the connection with a CONNECTION_CLOSE the peer can read.
#[tokio::test(start_paused = true)]
async fn an_oversized_websocket_message_is_a_frame_encoding_error() {
	use futures_util::{SinkExt, StreamExt};
	use tokio_tungstenite::{
		WebSocketStream,
		tungstenite::{Message, protocol::Role},
	};

	use crate::transport::WsTransport;

	let config = config(Version::QMux02);
	let (client, raw) = tokio::io::duplex(PIPE);
	let ws = WebSocketStream::from_raw_socket(client, Role::Client, Some(crate::ws::capped(&config))).await;
	let session = spawn(Session::new(WsTransport::new(ws, Address::Uri), Side::Client, config.clone()).unwrap());
	let mut raw = WebSocketStream::from_raw_socket(raw, Role::Server, None).await;
	let limit = usize::try_from(config.max_record_size)
		.unwrap()
		.max(crate::MAX_FRAME_SIZE);
	raw.send(Message::Binary(vec![0; limit + 1].into())).await.unwrap();

	let err = session.closed().await;
	assert!(matches!(err, Error::FrameEncoding), "got {err:?}");
	let mut closed = false;
	while let Some(Ok(message)) = raw.next().await {
		if let Message::Binary(data) = message {
			closed |= data.windows(2).any(|w| w == [0x1c, 0x07]);
		}
	}
	assert!(closed, "no CONNECTION_CLOSE");
}

/// A socket whose counts a test sets, and which tallies how often they are read.
#[derive(Default)]
struct CountedSocket {
	counts: Mutex<crate::SocketBytes>,
	reads: std::sync::atomic::AtomicU64,
}

impl CountedSocket {
	fn set(&self, sent: u64, received: u64) {
		*self.counts.lock().unwrap() = crate::SocketBytes { sent, received };
	}

	fn reads(&self) -> u64 {
		self.reads.load(std::sync::atomic::Ordering::Relaxed)
	}
}

impl crate::SocketStats for CountedSocket {
	fn bytes(&self) -> Option<crate::SocketBytes> {
		self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		Some(*self.counts.lock().unwrap())
	}
}

/// The wire counters are the socket's, not the records' bytes: read at most once per
/// `WIRE_INTERVAL` however many records move, again when the interval ends on a burst's last
/// bytes with nothing else to wake the driver, and once more when the session ends.
#[tokio::test(start_paused = true)]
async fn the_wire_counters_follow_the_socket() {
	let socket = Arc::new(CountedSocket::default());
	socket.set(100, 200);
	// Nothing but traffic may step the driver, so only it reads the socket.
	let mut quiet = config(Version::QMux02);
	quiet.rtt_interval = None;
	quiet.idle_timeout = None;
	let (client, server) = tokio::io::duplex(PIPE);
	let client = Session::connect(
		Stream::new(client).with_socket_stats(socket.clone() as crate::SharedSocketStats),
		quiet.clone(),
	);
	let server = Session::accept(Stream::new(server), quiet);
	let (client, server) = tokio::join!(client, server);
	let (client, driver) = client.expect("client handshake");
	let driver = tokio::spawn(driver);
	let server = spawn(server.expect("server handshake"));
	let wire = client.wire().unwrap();
	assert_eq!(
		(wire.sent_bytes(), wire.received_bytes()),
		(100, 200),
		"the handshake read"
	);
	assert!(wire.counts_bytes());
	let reads = socket.reads();

	// A burst of records inside one interval reads nothing, and shows the earlier count.
	socket.set(300, 400);
	for seed in 0..20 {
		let mut send = client.open_uni(SendOptions::default()).await.unwrap();
		write_all(&mut send, payload(100, seed)).await;
		send.finish().unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		read_all(&mut recv).await.unwrap();
	}
	assert_eq!(socket.reads(), reads, "a read per record");
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (100, 200));

	// The interval ends with nothing to wake the driver but the read it owes.
	kio::clock::sleep(crate::driver::WIRE_INTERVAL + Duration::from_millis(1)).await;
	assert_eq!(socket.reads(), reads + 1);
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (300, 400));

	// An idle connection owes none.
	kio::clock::sleep(crate::driver::WIRE_INTERVAL * 4).await;
	assert_eq!(socket.reads(), reads + 1);

	// Ending the session keeps the last count, even from inside an interval.
	socket.set(500, 600);
	client.close(0, "done");
	driver.await.unwrap();
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (500, 600));
}

/// A byte stream that only reaches its socket when flushed, as TLS and WebSocket buffers do,
/// and the socket that counts what it flushed.
struct Buffered {
	inner: Stream<DuplexStream>,
	queued: u64,
	socket: Arc<CountedSocket>,
}

impl Transport for Buffered {
	fn bind(&mut self, config: &Config) {
		self.inner.bind(config);
	}

	fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		self.inner.poll_recv(waiter)
	}

	fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.inner.poll_ready(waiter)
	}

	fn send(&mut self, record: Bytes) -> Result<(), Error> {
		self.queued += record.len() as u64;
		self.inner.send(record)
	}

	fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let flushed = self.inner.poll_flush(waiter);
		if flushed.is_ready() {
			let sent = self.socket.counts.lock().unwrap().sent;
			self.socket.set(sent + std::mem::take(&mut self.queued), 0);
		}
		flushed
	}

	fn poll_close(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.inner.poll_close(waiter)
	}

	fn socket_stats(&self) -> Option<crate::SharedSocketStats> {
		Some(self.socket.clone())
	}
}

/// A burst after an idle interval is counted once the transport flushed it, not at the step
/// that only handed it to the transport's buffer, with nothing later to correct the count.
#[tokio::test(start_paused = true)]
async fn the_wire_counters_wait_for_the_flush() {
	let socket = Arc::new(CountedSocket::default());
	let mut quiet = config(Version::QMux02);
	quiet.rtt_interval = None;
	quiet.idle_timeout = None;
	let (client, server) = tokio::io::duplex(PIPE);
	let client = Session::connect(
		Buffered {
			inner: Stream::new(client),
			queued: 0,
			socket: socket.clone(),
		},
		quiet.clone(),
	);
	let server = Session::accept(Stream::new(server), quiet);
	let (client, server) = tokio::join!(client, server);
	let client = spawn(client.expect("client handshake"));
	let server = spawn(server.expect("server handshake"));

	kio::clock::sleep(crate::driver::WIRE_INTERVAL * 2).await;
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, payload(100, 1)).await;
	send.finish().unwrap();
	read_all(&mut server.accept_uni().await.unwrap()).await.unwrap();

	let flushed = socket.counts.lock().unwrap().sent;
	assert!(flushed >= 100, "flushed {flushed}");
	assert_eq!(client.wire().unwrap().sent_bytes(), flushed);
}

/// A session over a byte stream with no kernel behind it counts nothing, rather than an
/// estimate from its records.
#[tokio::test(start_paused = true)]
async fn a_session_without_a_socket_counts_no_wire_bytes() {
	let (client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, payload(100_000, 1)).await;
	send.finish().unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	read_all(&mut recv).await.unwrap();
	send.closed().await.unwrap();

	let wire = client.wire().unwrap();
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn socket_rtt_window_ages_out_the_kernel_seed() {
	use std::sync::atomic::{AtomicU64, Ordering};

	struct Socket(AtomicU64);
	impl crate::SocketStats for Socket {
		fn rtt(&self) -> Option<Duration> {
			Some(Duration::from_millis(self.0.load(Ordering::Relaxed)))
		}

		fn min_rtt(&self) -> Option<Duration> {
			Some(Duration::from_millis(30))
		}
	}

	let socket = Arc::new(Socket(AtomicU64::new(40)));
	let (client, _peer) = tokio::io::duplex(PIPE);
	let (client, driver) = Session::new(
		Stream::new(client).with_socket_stats(socket.clone()),
		Side::Client,
		config(Version::QMux02),
	)
	.unwrap();
	assert_eq!(client.min_rtt(), Some(Duration::from_millis(30)));
	socket.0.store(280, Ordering::Relaxed);
	tokio::time::advance(Duration::from_secs(20)).await;
	let metrics = client.metrics();
	assert_eq!(net::Metrics::rtt(&metrics), Some(Duration::from_millis(280)));
	assert_eq!(net::Metrics::min_rtt(&metrics), Some(Duration::from_millis(30)));
	socket.0.store(90, Ordering::Relaxed);
	tokio::time::advance(Duration::from_secs(40)).await;
	assert_eq!(client.min_rtt(), Some(Duration::from_millis(90)));

	socket.0.store(110, Ordering::Relaxed);
	drop(driver);
	tokio::time::advance(Duration::from_secs(60)).await;
	assert_eq!(client.min_rtt(), Some(Duration::from_millis(90)));
}

#[tokio::test(start_paused = true)]
async fn driver_samples_socket_rtt_before_metrics_is_called() {
	use std::sync::atomic::{AtomicU64, Ordering};

	struct Socket(AtomicU64);
	impl crate::SocketStats for Socket {
		fn rtt(&self) -> Option<Duration> {
			Some(Duration::from_millis(self.0.load(Ordering::Relaxed)))
		}

		fn min_rtt(&self) -> Option<Duration> {
			Some(Duration::from_millis(30))
		}
	}

	let socket = Arc::new(Socket(AtomicU64::new(40)));
	let mut quiet = config(Version::QMux02);
	quiet.rtt_interval = None;
	quiet.idle_timeout = None;
	let (client, server) = tokio::io::duplex(PIPE);
	let client = Session::connect(
		Stream::new(client).with_socket_stats(socket.clone() as crate::SharedSocketStats),
		quiet.clone(),
	);
	let server = Session::accept(Stream::new(server), quiet);
	let (client, server) = tokio::join!(client, server);
	let client = spawn(client.expect("client handshake"));
	let server = spawn(server.expect("server handshake"));

	// Move traffic at t=20s while RTT is 50ms, without calling metrics()/min_rtt() yet.
	socket.0.store(50, Ordering::Relaxed);
	tokio::time::advance(Duration::from_secs(20)).await;
	let mut send = client.open_uni(SendOptions::default()).await.unwrap();
	write_all(&mut send, payload(64, 1)).await;
	send.finish().unwrap();
	read_all(&mut server.accept_uni().await.unwrap()).await.unwrap();
	kio::clock::sleep(crate::driver::WIRE_INTERVAL + Duration::from_millis(1)).await;

	// Advance to t=65s (the t=0 30ms seed aged out, while the t=20s 50ms sample is still within 60s).
	socket.0.store(90, Ordering::Relaxed);
	tokio::time::advance(Duration::from_secs(45)).await;
	assert_eq!(client.min_rtt(), Some(Duration::from_millis(50)));
}

/// Socket statistics that report a fixed round trip and note when they are dropped, as
/// `TcpStats` closes its duplicate descriptor.
struct Dropped {
	dropped: Arc<std::sync::atomic::AtomicBool>,
}

impl crate::SocketStats for Dropped {
	fn rtt(&self) -> Option<Duration> {
		Some(Duration::from_millis(42))
	}
}

impl Drop for Dropped {
	fn drop(&mut self) {
		self.dropped.store(true, std::sync::atomic::Ordering::Release);
	}
}

/// A session handle kept past its driver holds no socket statistics, which would keep the
/// connection's descriptor open, yet still reports what they last measured.
#[tokio::test(start_paused = true)]
async fn a_finished_driver_releases_the_socket_stats() {
	for finish in ["close", "drop"] {
		let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let stats = Arc::new(Dropped {
			dropped: dropped.clone(),
		}) as crate::SharedSocketStats;
		let (client, server) = tokio::io::duplex(PIPE);
		let client = Session::connect(Stream::new(client).with_socket_stats(stats), config(Version::QMux02));
		let server = Session::accept(Stream::new(server), config(Version::QMux02));
		let (client, server) = tokio::join!(client, server);
		let (client, driver) = client.expect("client handshake");
		let _server = spawn(server.expect("server handshake"));
		assert!(!client.wire().unwrap().counts_bytes());
		let clone = client.clone();

		match finish {
			"close" => {
				let driver = tokio::spawn(driver);
				client.close(0, "done");
				driver.await.unwrap();
			}
			_ => drop(driver),
		}
		assert!(
			dropped.load(std::sync::atomic::Ordering::Acquire),
			"{finish}: still held"
		);
		assert_eq!(
			kixel_net::transport::Metrics::rtt(&clone.metrics()),
			Some(Duration::from_millis(42)),
			"{finish}"
		);
	}
}

/// A local close keeps reading the peer until it finishes, since closing a TCP socket with
/// unread data can reset it and discard our CONNECTION_CLOSE.
#[tokio::test(start_paused = true)]
async fn an_application_close_drains_the_peer() {
	let (client, mut raw) = tokio::io::duplex(64);
	let config = config(Version::QMux02);
	let session = spawn(Session::new(Stream::new(client), Side::Client, config).unwrap());
	session.close(42, "bye");

	let mut sent = Vec::new();
	raw.read_to_end(&mut sent).await.unwrap();
	// More than the pipe holds, so it completes only if the session is still reading.
	raw.write_all(&[0; 1024]).await.expect("session drains the peer");
	raw.shutdown().await.unwrap();
	let err = session.closed().await;
	assert!(matches!(err, Error::ApplicationClosed { code: 42, .. }), "got {err:?}");
}

/// Start a client session over a WebSocket in a small pipe, and hand back the peer's end.
async fn websocket_client() -> (Session, tokio_tungstenite::WebSocketStream<DuplexStream>) {
	use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

	let config = config(Version::QMux02);
	let (client, raw) = tokio::io::duplex(4096);
	let ws = WebSocketStream::from_raw_socket(client, Role::Client, Some(crate::ws::capped(&config))).await;
	let transport = crate::transport::WsTransport::new(ws, Address::Uri);
	let session = spawn(Session::new(transport, Side::Client, config).unwrap());
	(session, WebSocketStream::from_raw_socket(raw, Role::Server, None).await)
}

/// A local close over a WebSocket keeps reading the peer until its Close, as over a byte stream.
#[tokio::test(start_paused = true)]
async fn an_application_close_drains_the_websocket_peer() {
	use futures_util::{SinkExt, StreamExt};
	use tokio_tungstenite::tungstenite::Message;

	let (session, mut raw) = websocket_client().await;
	session.close(42, "bye");
	// Let the driver write its close, so only the drain is left to read the peer.
	kio::clock::sleep(Duration::from_millis(1)).await;

	// More than the pipe holds, so it completes only if the session is still reading.
	let start = kio::clock::now();
	for _ in 0..16 {
		raw.send(Message::Binary(vec![0; 1024].into()))
			.await
			.expect("session drains the peer");
	}
	let mut closed = false;
	while let Some(message) = raw.next().await {
		if let Message::Binary(data) = message.expect("clean close") {
			closed |= data.windows(3).any(|w| w == b"bye");
		}
	}
	assert!(closed, "no APPLICATION_CLOSE");
	let err = session.closed().await;
	assert!(matches!(err, Error::ApplicationClosed { code: 42, .. }), "got {err:?}");
	assert!(
		start.elapsed() < CLOSE_TIMEOUT,
		"the peer's Close did not end the drain"
	);
}

/// A WebSocket peer that never answers our Close is cut off at [`CLOSE_TIMEOUT`].
#[tokio::test(start_paused = true)]
async fn a_websocket_peer_that_never_finishes_is_bounded() {
	let (session, _raw) = websocket_client().await;
	let start = kio::clock::now();
	session.close(42, "bye");
	let err = session.closed().await;
	assert!(matches!(err, Error::ApplicationClosed { code: 42, .. }), "got {err:?}");
	let elapsed = start.elapsed();
	assert!(elapsed >= CLOSE_TIMEOUT, "gave up early after {elapsed:?}");
	assert!(elapsed <= CLOSE_TIMEOUT + Duration::from_millis(10), "took {elapsed:?}");
}

#[tokio::test(start_paused = true)]
async fn consumed_fin_returns_the_stream_slot() {
	for together in [true, false] {
		let mut cfg = config(Version::QMux02);
		cfg.limits.max_streams = std::num::NonZeroU64::new(1);
		let (client, server) = pair(config(Version::QMux02), cfg).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		write_all(&mut send, Bytes::from_static(b"abc")).await;
		let mut recv = server.accept_uni().await.unwrap();
		if together {
			send.finish().unwrap();
			kio::wait(|waiter| {
				recv.poll_lease(waiter, 4).map_ok(|mut lease| {
					assert!(poll::Lease::is_fin(&lease));
					assert_eq!(lease.copy_to_bytes(3), &b"abc"[..]);
					poll::Lease::release(lease);
				})
			})
			.await
			.unwrap();
		} else {
			assert_eq!(recv.read_chunk(3).await.unwrap().unwrap(), &b"abc"[..]);
			send.finish().unwrap();
		}
		assert!(recv.read_chunk(1).await.unwrap().is_none());
		assert_eq!(lease(&mut recv, 1).await.unwrap(), 0);
		let next = client.open_uni(Default::default()).await.unwrap();
		drop((recv, next));
	}
}

#[tokio::test(start_paused = true)]
async fn fin_lease_survives_a_later_reset() {
	let (client, server) = pair(config(Version::QMux02), config(Version::QMux02)).await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"abc")).await;
	send.finish().unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	kio::wait(|waiter| {
		recv.poll_lease(waiter, 4).map_ok(|mut lease| {
			assert!(poll::Lease::is_fin(&lease));
			// RESET_STREAM on the first client unidirectional stream, code 7, final size 3.
			let mut state = server.inner.lock();
			state
				.conn
				.handle_record(Bytes::from_static(&[0x04, 2, 7, 3]), kio::clock::now());
			assert!(!state.conn.is_closed());
			drop(state);
			assert_eq!(lease.copy_to_bytes(1), &b"a"[..]);
			poll::Lease::release(lease);
		})
	})
	.await
	.unwrap();
	assert!(recv.poll_reset(&kio::Waiter::noop()).is_pending());
	assert_eq!(read_all(&mut recv).await.unwrap(), "bc");
	assert!(recv.poll_reset(&kio::Waiter::noop()).is_pending());
}

#[tokio::test(start_paused = true)]
async fn oversized_lease_keeps_the_reset_code_and_reliable_bytes() {
	let cfg = config(Version::QMux02);
	let (client, server) = pair(cfg.clone(), cfg).await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	write_all(&mut send, Bytes::from_static(b"abc")).await;
	let mut recv = server.accept_uni().await.unwrap();
	send.reset_at(&send.offset(), 7);
	assert!(matches!(lease(&mut recv, 4).await, Err(Error::StreamReset(7))));
	assert_eq!(recv.read_chunk(3).await.unwrap().unwrap(), "abc");
	assert!(matches!(recv.read_chunk(1).await, Err(Error::StreamReset(7))));
}

/// A paused group only watches for reset. Its unread reliable prefix holds
/// connection credit until the caller abandons the group.
#[tokio::test(start_paused = true)]
async fn abandoning_a_paused_group_returns_its_reliable_prefix_credit() {
	let window = kixel_net::transport::MIN_RECEIVE_WINDOW;
	let mut cfg = config(Version::QMux02);
	cfg.limits.receive_window = std::num::NonZeroU64::new(window);
	cfg.limits.stream_receive_window = std::num::NonZeroU64::new(window);
	let (client, server) = pair(config(Version::QMux02), cfg).await;
	let mut group = client.open_uni(Default::default()).await.unwrap();
	write_all(&mut group, Bytes::from_static(b"group")).await;
	let mut paused = server.accept_uni().await.unwrap();
	assert_eq!(lease(&mut paused, 5).await.unwrap(), 5);
	{
		let reset = kio::wait(|waiter| paused.poll_reset(waiter));
		tokio::pin!(reset);
		assert!(futures_poll_once(&mut reset).await.is_none());
		group.reset_at(&group.offset(), 7);
		let err = kio::clock::timeout(Duration::from_secs(1), reset)
			.await
			.expect("paused reader notified");
		assert!(matches!(err, Error::StreamReset(7)));
	}
	let mut next = client.open_uni(Default::default()).await.unwrap();
	let writing = write_all(&mut next, payload(window as usize, 7));
	tokio::pin!(writing);
	assert!(futures_poll_once(&mut writing).await.is_none());
	drop(paused);
	kio::clock::timeout(Duration::from_secs(1), writing)
		.await
		.expect("next group regained credit");
	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(lease(&mut recv, window as usize).await.unwrap(), window as usize);
}
