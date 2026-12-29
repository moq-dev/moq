use std::time::Duration;

use futures_util::StreamExt;

use super::*;

type WsResult = Result<Message, tungstenite::Error>;

/// A WebSocket whose peer is a channel. Holding the sender keeps it open but silent; dropping
/// it ends the stream. Sent messages are kept for inspection.
struct Mock {
	rx: futures_channel::mpsc::UnboundedReceiver<WsResult>,
	sent: Vec<Message>,
	/// The socket has no room, so writes and flushes wait.
	full: bool,
	/// The peer sent a Close, after which tungstenite refuses writes.
	closed: bool,
	/// Our side finished closing, which must happen only once.
	shutdown: bool,
}

impl Stream for Mock {
	type Item = WsResult;

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<WsResult>> {
		let next = self.rx.poll_next_unpin(cx);
		if let Poll::Ready(Some(Ok(Message::Close(_)))) = &next {
			self.closed = true;
		}
		next
	}
}

impl Sink<Message> for Mock {
	type Error = tungstenite::Error;

	fn poll_ready(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
		match self.full {
			true => Poll::Pending,
			false => Poll::Ready(Ok(())),
		}
	}

	fn start_send(mut self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
		if self.closed {
			return Err(tungstenite::Error::Protocol(
				tungstenite::error::ProtocolError::SendAfterClosing,
			));
		}
		self.sent.push(message);
		Ok(())
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
		match self.full {
			true => Poll::Pending,
			false => Poll::Ready(Ok(())),
		}
	}

	fn poll_close(mut self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
		assert!(!self.shutdown, "closed twice");
		self.shutdown = true;
		Poll::Ready(Ok(()))
	}
}

fn transport(
	ping: Option<Ping>,
	max_record_size: u64,
) -> (futures_channel::mpsc::UnboundedSender<WsResult>, WsTransport<Mock>) {
	let (tx, rx) = futures_channel::mpsc::unbounded();
	let mut transport = WsTransport::new(
		Mock {
			rx,
			sent: Vec::new(),
			full: false,
			closed: false,
			shutdown: false,
		},
		kixel_net::transport::Address::Uri,
	);
	if let Some(ping) = ping {
		transport = transport.with_ping(ping);
	}
	transport.bind(&Config {
		max_record_size,
		..Config::default()
	});
	(tx, transport)
}

async fn recv(transport: &mut WsTransport<Mock>) -> Result<Bytes, Error> {
	kio::wait(|waiter| transport.poll_recv(waiter)).await
}

fn try_recv(transport: &mut WsTransport<Mock>) -> Poll<Result<Bytes, Error>> {
	transport.poll_recv(&kio::Waiter::noop())
}

const PING: Ping = Ping {
	interval: Duration::from_millis(10),
	timeout: Some(Duration::from_millis(50)),
};

/// A silent peer is gone once the ping timeout passes.
#[tokio::test(start_paused = true)]
async fn times_out_a_silent_peer() {
	let (_peer, mut transport) = transport(Some(PING), 16382);
	let result = kio::clock::timeout(Duration::from_secs(1), recv(&mut transport))
		.await
		.expect("the ping deadline should fire on a silent peer");
	assert!(matches!(result, Err(Error::Closed)), "got {result:?}");
}

/// Every message the peer sends, control included, restarts its deadline.
#[tokio::test(start_paused = true)]
async fn any_message_keeps_the_peer_alive() {
	let (peer, mut transport) = transport(Some(PING), 16382);
	for _ in 0..4 {
		kio::clock::sleep(Duration::from_millis(40)).await;
		peer.unbounded_send(Ok(Message::Pong(Bytes::new()))).unwrap();
		let pending = kio::clock::timeout(Duration::from_millis(1), recv(&mut transport)).await;
		assert!(pending.is_err(), "a live peer timed out");
	}
}

fn pings(transport: &WsTransport<Mock>) -> usize {
	transport
		.ws
		.sent
		.iter()
		.filter(|message| matches!(message, Message::Ping(_)))
		.count()
}

/// Poll the receive side, then flush, as each driver step does.
fn step(transport: &mut WsTransport<Mock>) -> Poll<Result<(), Error>> {
	assert!(try_recv(transport).is_pending());
	transport.poll_flush(&kio::Waiter::noop())
}

/// It pings once per interval, the first one interval after start.
#[tokio::test(start_paused = true)]
async fn pings_each_interval() {
	let (_peer, mut transport) = transport(Some(PING), 16382);
	assert!(step(&mut transport).is_ready());
	assert_eq!(pings(&transport), 0, "pinged on connect");
	kio::clock::sleep(Duration::from_millis(25)).await;
	assert!(step(&mut transport).is_ready());
	assert_eq!(pings(&transport), 1, "one Ping per missed tick, not a burst");
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(step(&mut transport).is_ready());
	assert_eq!(pings(&transport), 2);
}

/// Without an idle timeout it still pings, and a silent peer never closes it.
#[tokio::test(start_paused = true)]
async fn pings_without_a_deadline() {
	let ping = Ping { timeout: None, ..PING };
	let (_peer, mut transport) = transport(Some(ping), 16382);
	kio::clock::sleep(Duration::from_millis(105)).await;
	assert!(
		step(&mut transport).is_ready(),
		"closed a silent peer with no idle timeout"
	);
	assert_eq!(pings(&transport), 1);
}

/// A Ping that comes due while the socket is full goes out with the flush that finds room.
/// The socket keeps one write waker, the driver's, so the Ping must wait on that waker rather
/// than the receive side's, which nothing wakes until the next tick.
#[tokio::test(start_paused = true)]
async fn a_ping_due_on_a_full_socket_goes_out_once_it_drains() {
	let (_peer, mut transport) = transport(Some(PING), 16382);
	transport.ws.full = true;
	kio::clock::sleep(Duration::from_millis(15)).await;
	assert!(step(&mut transport).is_pending(), "the flush waits for room");
	assert_eq!(pings(&transport), 0);

	transport.ws.full = false;
	assert!(transport.poll_ready(&kio::Waiter::noop()).is_ready());
	assert!(transport.poll_flush(&kio::Waiter::noop()).is_ready());
	assert_eq!(pings(&transport), 1);
}

/// A peer's Close read on the step a Ping comes due still flushes cleanly, sending the Close
/// reply tungstenite queued rather than failing on a Ping it refuses.
#[tokio::test(start_paused = true)]
async fn a_close_drops_a_due_ping() {
	let (peer, mut transport) = transport(Some(PING), 16382);
	kio::clock::sleep(Duration::from_millis(15)).await;
	peer.unbounded_send(Ok(Message::Close(None))).unwrap();
	assert!(matches!(try_recv(&mut transport), Poll::Ready(Err(Error::Closed))));
	assert!(matches!(
		transport.poll_flush(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
	assert_eq!(pings(&transport), 0);
}

/// Closing sends our Close once, then discards what the peer still sends until it finishes:
/// its own Close, the end of the stream, or an error.
#[tokio::test]
async fn closing_drains_the_peer_until_it_finishes() {
	for finish in [
		Some(Ok(Message::Close(None))),
		Some(Err(tungstenite::Error::AlreadyClosed)),
		None,
	] {
		let label = format!("{finish:?}");
		let (peer, mut transport) = transport(None, 16382);
		let mut close = std::pin::pin!(kio::wait(|waiter| transport.poll_close(waiter)));
		for _ in 0..3 {
			assert!(futures_util::poll!(&mut close).is_pending(), "{label}: closed early");
			peer.unbounded_send(Ok(Message::Binary(Bytes::from_static(b"late"))))
				.unwrap();
		}
		assert!(futures_util::poll!(&mut close).is_pending(), "{label}: closed early");
		match finish {
			Some(message) => peer.unbounded_send(message).unwrap(),
			None => drop(peer),
		}
		close.await.expect("graceful close");
	}
}

/// A peer whose Close was already read has nothing left to drain, so closing does not wait for
/// it to drop the socket.
#[tokio::test]
async fn closing_after_the_peers_close_does_not_wait() {
	let (peer, mut transport) = transport(None, 16382);
	peer.unbounded_send(Ok(Message::Close(None))).unwrap();
	assert!(matches!(recv(&mut transport).await, Err(Error::Closed)));
	assert!(matches!(
		transport.poll_close(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
}

/// Without a ping, a silent but open peer just leaves `recv` pending.
#[tokio::test(start_paused = true)]
async fn no_ping_never_times_out() {
	let (_peer, mut transport) = transport(None, 16382);
	let pending = kio::clock::timeout(Duration::from_secs(60), recv(&mut transport)).await;
	assert!(pending.is_err(), "recv must not resolve without activity");
}

#[tokio::test]
async fn skips_empty_messages() {
	let (peer, mut transport) = transport(None, 16382);
	peer.unbounded_send(Ok(Message::Binary(Bytes::new()))).unwrap();
	peer.unbounded_send(Ok(Message::Binary(Bytes::from_static(b"one"))))
		.unwrap();
	assert_eq!(recv(&mut transport).await.unwrap(), &b"one"[..]);
}

#[tokio::test]
async fn refuses_a_message_past_one_record() {
	let (peer, mut transport) = transport(None, 16382);
	peer.unbounded_send(Ok(Message::Binary(Bytes::from(vec![0; 16383]))))
		.unwrap();
	assert!(matches!(recv(&mut transport).await, Err(Error::FrameTooLarge)));
}

#[tokio::test]
async fn refuses_a_text_message() {
	let (peer, mut transport) = transport(None, 16382);
	peer.unbounded_send(Ok(Message::Text("hello".into()))).unwrap();
	assert!(matches!(recv(&mut transport).await, Err(Error::ProtocolViolation)));
}

/// Marks its flag when dropped, so a test sees whether anything still holds the bytes it owns.
struct Owner(Vec<u8>, std::sync::Arc<std::sync::atomic::AtomicBool>);

impl AsRef<[u8]> for Owner {
	fn as_ref(&self) -> &[u8] {
		&self.0
	}
}

impl Drop for Owner {
	fn drop(&mut self) {
		self.1.store(true, std::sync::atomic::Ordering::Relaxed);
	}
}

/// A message sliced out of the socket's large read buffer, the way tungstenite hands one out,
/// leaves that buffer free once the socket lets go: the record pins only what the session counts.
#[tokio::test]
async fn a_record_pins_none_of_the_sockets_buffer() {
	for size in [1, READ_BUFFER, 3 * READ_BUFFER] {
		let (peer, mut transport) = transport(None, 4 * READ_BUFFER as u64);
		let freed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let socket = Bytes::from_owner(Owner((0..8 * READ_BUFFER).map(|i| i as u8).collect(), freed.clone()));
		peer.unbounded_send(Ok(Message::Binary(socket.slice(5..5 + size))))
			.unwrap();
		let expected = socket.slice(5..5 + size);
		drop(socket);

		let record = recv(&mut transport).await.unwrap();
		assert_eq!(record, expected, "{size} bytes");
		drop(expected);
		assert!(
			freed.load(std::sync::atomic::Ordering::Relaxed),
			"a {size}-byte record pins the socket's buffer"
		);
	}
}

/// Only draft-00, which has no QX_PING and negotiates no idle timeout, runs WebSocket Pings, on
/// the session's PING interval against its idle timeout, if any
#[test]
fn only_draft00_pings() {
	let secs = Duration::from_secs;
	let config = |version| Config {
		version,
		idle_timeout: Some(secs(30)),
		..Config::default()
	};
	for version in [crate::Version::QMux01, crate::Version::QMux02] {
		assert!(Ping::for_session(&config(version)).is_none(), "{version:?}");
	}
	let ping = Ping::for_session(&config(crate::Version::QMux00)).expect("draft-00 pings");
	assert_eq!((ping.interval, ping.timeout), (secs(9), Some(secs(30))));
	let mut quiet = Config {
		idle_timeout: None,
		..config(crate::Version::QMux00)
	};
	assert!(Ping::for_session(&quiet).is_none());
	// An explicit interval still pings, with no deadline to close on.
	quiet.limits.ping_interval = Some(secs(5));
	let ping = Ping::for_session(&quiet).expect("an explicit interval pings");
	assert_eq!((ping.interval, ping.timeout), (secs(5), None));
}
