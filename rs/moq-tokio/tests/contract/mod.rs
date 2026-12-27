//! What every transport behind [`Session`] promises, as one suite.
//!
//! Each case takes a connected pair, waits on kio alone, and so runs on any backend and
//! runtime. A backend names a `run` function that connects pairs, then takes the lists it
//! must pass: [`session_contract!`] for every backend and [`quic_contract!`] for those over
//! kuic. [`web`] adds what a WebTransport server owes a peer driving HTTP/3 by hand.
//!
//! `moq-tokio` runs it over QUIC, WebTransport, and WebSocket, and `moq-uring` includes this
//! file to run it over its own QUIC and WebTransport. A case that needs a backend's internals
//! belongs with that backend.

use std::{num::NonZeroU64, task::Poll, time::Duration};

use bytes::{Buf, Bytes};
use kio::Waiter;
use moq_net::transport::{
	CloseKind, Error as _,
	poll::{Boxable, Lease as _, RecvStream, SendOptions, SendStream, Session},
};

#[macro_use]
pub mod web;

/// The subprotocol every pair negotiates.
pub const PROTOCOL: &str = "moq-lite-07";
/// Past any wait that should end, under the handshake and idle timeouts that would end it anyway.
const TIMEOUT: Duration = Duration::from_secs(8);
const CODE: u32 = 42;
const REASON: &str = "bye";

/// The flow-control limits both ends of a pair advertise; `None` leaves a backend's own.
#[derive(Clone, Copy, Default)]
pub struct Limits {
	pub window: Option<u64>,
	pub stream_window: Option<u64>,
	pub streams: Option<u64>,
}

impl Limits {
	/// Set these on a backend's own limits.
	pub fn apply(self, limits: &mut kuic::Limits) {
		limits.receive_window = self.window.and_then(NonZeroU64::new).or(limits.receive_window);
		limits.stream_receive_window = self
			.stream_window
			.and_then(NonZeroU64::new)
			.or(limits.stream_receive_window);
		limits.max_streams = self.streams.and_then(NonZeroU64::new).or(limits.max_streams);
	}

	const fn window(window: u64, stream_window: Option<u64>) -> Self {
		Self {
			window: Some(window),
			stream_window,
			streams: None,
		}
	}
}

/// Connection credit little enough for a case to spend.
pub const TIGHT: Limits = Limits::window(16 * 1024, None);
/// A stream window far under the connection's, which a lease must grow past.
pub const NARROW: Limits = Limits::window(WINDOW as u64, Some(STREAM_WINDOW as u64));
/// Short of the connection's window, so one stream cannot keep a second from arriving.
pub const CONTENDED: Limits = Limits::window(WINDOW as u64, Some(WINDOW as u64 / 4 * 3));
/// Few enough streams for a case to spend, past those a session holds itself.
pub const FEW: Limits = Limits {
	window: None,
	stream_window: None,
	streams: Some(4),
};

/// The least every backend takes.
const WINDOW: usize = 1024 * 1024;
const STREAM_WINDOW: usize = 4096;

/// Generate one test per case, running it with each end as the sender.
macro_rules! cases {
	($run:path: $($case:ident $(($limits:ident))?),* $(,)?) => {
		$(#[test]
		fn $case() {
			let [.., limits] = [crate::contract::Limits::default(), $(crate::contract::$limits)?];
			$run(limits, crate::contract::$case, crate::contract::$case);
		})*
	};
}

/// The cases every backend passes.
macro_rules! session_contract {
	($run:path) => {
		cases!($run:
			streams_and_datagrams_echo,
			a_close_reaches_both_ends_with_its_code,
			buffered_streams_precede_the_close,
			an_offset_stays_acknowledged_through_a_reset,
			an_offset_stays_acknowledged_through_a_stop,
			a_read_reset_stays_reset,
			a_reset_delivers_its_code,
			a_dropped_writer_resets,
			a_finished_writer_survives_its_drop,
			a_stopped_writer_learns_the_code,
			a_dropped_reader_stops_the_writer,
			a_peer_stop_reaches_the_accepted_stream,
			the_last_handle_closes_the_session,
			a_released_stream_returns_its_slot(FEW),
			leases_spend_the_connection_window(NARROW),
			a_stuck_window_evicts_the_lower_priority(CONTENDED),
			writes_stop_at_the_window(NARROW),
			a_lease_pauses_its_stream(NARROW),
			a_held_lease_does_not_stall_the_session,
			a_full_datagram_queue_says_when_it_has_room,
		);
	};
}

/// The cases only sessions over kuic pass, which can watch a stream's end without reading it.
macro_rules! quic_contract {
	($run:path) => {
		cases!($run:
			the_close_watch_ends_with_the_stream,
			an_unread_lease_holds_the_close_watch_off,
			an_open_waits_only_for_stream_credit(TIGHT),
			a_stream_reset_before_its_header_fits_is_never_seen(TIGHT),
			a_stream_keeps_its_connection_open,
			a_written_chunk_is_not_copied,
			tiny_frames_do_not_pin_receive_buffers,
			a_failed_lease_keeps_reliable_bytes,
		);
	};
}

/// A receive stream whose end can be watched for without reading, as both kuic drivers' can.
pub trait Watch: RecvStream {
	fn poll_closed(&mut self, waiter: &Waiter) -> Poll<Result<(), Self::Error>>;
}

/// Await `future`, panicking if `what` takes longer than any wait here should.
pub async fn within<F: Future>(what: &str, future: F) -> F::Output {
	kio::clock::timeout(TIMEOUT, future)
		.await
		.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// Poll once, with nobody to wake.
fn now<T>(poll: impl FnOnce(&Waiter) -> Poll<T>) -> Poll<T> {
	poll(&Waiter::noop())
}

pub async fn open_uni<S: Session>(session: &S) -> S::SendStream {
	within("a stream to open", session.open_uni(Default::default()))
		.await
		.unwrap()
}

pub async fn accept_uni<S: Session>(session: &S) -> S::RecvStream {
	within("a stream", session.accept_uni()).await.unwrap()
}

async fn accept_bi<S: Session>(session: &S) -> (S::SendStream, S::RecvStream) {
	within("a stream", session.accept_bi()).await.unwrap()
}

async fn write<S: SendStream>(send: &mut S, data: &[u8]) -> Result<(), S::Error> {
	let mut data = Bytes::copy_from_slice(data);
	while data.has_remaining() {
		within("room to write", send.write_buf(&mut data)).await?;
	}
	Ok(())
}

/// Write `data`, then wait for the peer to acknowledge all of it and the FIN.
async fn send_all<S: SendStream>(mut send: S, data: &[u8]) {
	write(&mut send, data).await.unwrap();
	send.finish().unwrap();
	within("the FIN's acknowledgment", send.closed()).await.unwrap();
}

/// Read through the FIN.
pub async fn read_all<R: RecvStream>(recv: &mut R) -> Result<Vec<u8>, R::Error> {
	let mut read = Vec::new();
	while let Some(chunk) = within("stream data", recv.read_chunk(usize::MAX)).await? {
		read.extend_from_slice(&chunk);
	}
	Ok(read)
}

/// Read `len` bytes, leaving the stream open.
async fn read_exact<R: RecvStream>(recv: &mut R, len: usize) -> Vec<u8> {
	let mut read = Vec::new();
	while read.len() < len {
		let chunk = within("stream data", recv.read_chunk(len - read.len())).await;
		read.extend_from_slice(&chunk.unwrap().expect("the stream ended early"));
	}
	read
}

/// Lease at least `want` bytes and put them back, returning how many there were and whether the
/// FIN follows them.
async fn leased<R: RecvStream>(recv: &mut R, want: usize) -> Result<(usize, bool), R::Error> {
	within(
		"a lease",
		kio::wait(|waiter| {
			recv.poll_lease(waiter, want)
				.map_ok(|lease| (lease.remaining(), lease.is_fin()))
		}),
	)
	.await
}

/// Take the first `len` leased bytes, returning their credit.
async fn take<R: RecvStream>(recv: &mut R, len: usize) -> Bytes {
	within(
		"a lease",
		kio::wait(|waiter| {
			recv.poll_lease(waiter, len).map_ok(|mut lease| {
				let bytes = lease.copy_to_bytes(len);
				lease.release();
				bytes
			})
		}),
	)
	.await
	.unwrap()
}

/// Both stream kinds, either end's streams, and datagrams carry their bytes whole, and both ends
/// know the subprotocol.
pub async fn streams_and_datagrams_echo<T: Session, R: Session>(tx: T, rx: R) {
	assert_eq!(tx.protocol(), Some(PROTOCOL));
	assert_eq!(rx.protocol(), Some(PROTOCOL));

	let payload: Vec<u8> = (0..512 * 1024).map(|i| (i * 31 % 251) as u8).collect();
	let (send, mut recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	let echo = async {
		let (mut send, mut recv) = accept_bi(&rx).await;
		while let Some(chunk) = within("stream data", recv.read_chunk(usize::MAX)).await.unwrap() {
			write(&mut send, &chunk).await.unwrap();
		}
		send.finish().unwrap();
		within("the FIN's acknowledgment", send.closed()).await.unwrap();
	};
	let ((), (), read) = futures_util::future::join3(send_all(send, &payload), echo, read_all(&mut recv)).await;
	assert!(read.unwrap() == payload, "the echo differs");

	let there = async { send_all(open_uni(&tx).await, b"there").await };
	let (read, ()) =
		futures_util::future::join(async { read_all(&mut accept_uni(&rx).await).await.unwrap() }, there).await;
	assert_eq!(read, b"there");
	let back = async { send_all(open_uni(&rx).await, b"back").await };
	let (read, ()) =
		futures_util::future::join(async { read_all(&mut accept_uni(&tx).await).await.unwrap() }, back).await;
	assert_eq!(read, b"back");

	assert!(tx.max_datagram_size() >= 1024, "{}", tx.max_datagram_size());
	tx.send_datagram_buf(&mut Bytes::from_static(b"datagram"), Default::default())
		.unwrap();
	let datagram = within("a datagram", rx.recv_datagram()).await.unwrap();
	assert_eq!(datagram, &b"datagram"[..]);
}

/// The peer reads the code and reason a close was given, and the closer's own wait ends too.
pub async fn a_close_reaches_both_ends_with_its_code<T: Session, R: Session>(tx: T, rx: R) {
	tx.close(CODE, REASON);
	let (_, err) = futures_util::future::join(
		within("our close", tx.closed()),
		within("the peer's close", rx.closed()),
	)
	.await;
	assert_eq!(err.session_error(), Some((CODE, REASON.to_string())), "{err:?}");
	assert!(within("an accept", rx.accept_uni()).await.is_err());
	assert!(within("an open", tx.open_uni(Default::default())).await.is_err());
}

/// Streams that arrived before the close are still accepted and read after it.
pub async fn buffered_streams_precede_the_close<T: Session, R: Session>(tx: T, rx: R) {
	send_all(open_uni(&tx).await, b"uni").await;
	let (send, _recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	send_all(send, b"bi").await;
	tx.close(0, "done");
	within("the close", rx.closed()).await;

	assert_eq!(read_all(&mut accept_uni(&rx).await).await.unwrap(), b"uni");
	assert_eq!(read_all(&mut accept_bi(&rx).await.1).await.unwrap(), b"bi");
	assert!(within("an accept", rx.accept_uni()).await.is_err());
	assert!(within("an accept", rx.accept_bi()).await.is_err());
}

/// An offset resolves once the peer acknowledges it, with no FIN or further write. A reset keeps
/// that answer, whether it cut an open stream or followed an acknowledged FIN, while bytes it cut
/// before their acknowledgment fail.
pub async fn an_offset_stays_acknowledged_through_a_reset<T: Session, R: Session>(tx: T, rx: R) {
	if !tx.peer_acks() {
		return;
	}
	for finish in [false, true] {
		let mut send = open_uni(&tx).await;
		write(&mut send, b"payload").await.unwrap();
		let payload = send.offset();
		let (acked, mut recv) = futures_util::future::join(
			within("the ACK", kio::wait(|waiter| send.poll_acked(waiter, &payload))),
			async {
				let mut recv = accept_uni(&rx).await;
				assert_eq!(read_exact(&mut recv, 7).await, b"payload");
				recv
			},
		)
		.await;
		acked.unwrap();

		let mut cut = None;
		if finish {
			send.finish().unwrap();
			let (closed, end) =
				futures_util::future::join(within("the FIN's ACK", send.closed()), read_all(&mut recv)).await;
			closed.unwrap();
			assert!(end.unwrap().is_empty());
		} else {
			// Nothing runs the connection between here and the reset, so this is never acknowledged.
			assert!(matches!(
				now(|waiter| send.poll_write(waiter, b"more")),
				Poll::Ready(Ok(4))
			));
			cut = Some(send.offset());
		}

		let end = send.offset();
		send.reset(1);
		let acked = |offset: &_| now(|waiter| send.poll_acked(waiter, offset));
		assert!(matches!(acked(&payload), Poll::Ready(Ok(()))), "the reset forgot it");
		if let Some(cut) = &cut {
			assert!(matches!(acked(cut), Poll::Ready(Err(_))), "the reset cut it");
		}
		// Neither the position nor what went out below it moves with the reset.
		assert!(matches!(acked(&send.offset()), Poll::Ready(result) if result.is_ok() == finish));
		assert!(send.unsent(&end) <= 4);
		assert_eq!(send.unsent(&payload), 0);
		let (report, reported) = std::sync::mpsc::channel();
		send.observe_acks(
			&payload,
			Box::new(move |unsent, unacked| report.send((unsent, unacked)).unwrap()),
		);
		assert_eq!(reported.try_recv().ok(), Some((0, 0)));
	}
}

/// A peer that stops a stream after acknowledging its payload leaves that payload acknowledged.
pub async fn an_offset_stays_acknowledged_through_a_stop<T: Session, R: Session>(tx: T, rx: R) {
	if !tx.peer_acks() {
		return;
	}
	let mut send = open_uni(&tx).await;
	write(&mut send, b"payload").await.unwrap();
	let payload = send.offset();
	let mut recv = accept_uni(&rx).await;
	within("the ACK", kio::wait(|waiter| send.poll_acked(waiter, &payload)))
		.await
		.unwrap();
	recv.stop(3);
	let stopped = within("the stop", send.closed()).await.unwrap_err();
	assert_eq!(stopped.stream_error(), Some(3), "{stopped:?}");
	let acked = now(|waiter| send.poll_acked(waiter, &payload));
	assert!(matches!(acked, Poll::Ready(Ok(()))), "the stop forgot it: {acked:?}");
}

/// A read that met the peer's reset meets it again, never a clean end.
pub async fn a_read_reset_stays_reset<T: Session, R: Session>(tx: T, rx: R) {
	let mut send = open_uni(&tx).await;
	write(&mut send, b"partial").await.unwrap();
	let mut recv = accept_uni(&rx).await;
	send.reset(7);
	for _ in 0..3 {
		let err = read_all(&mut recv).await.unwrap_err();
		assert_eq!(err.stream_error(), Some(7), "{err:?}");
	}
	assert!(leased(&mut recv, 1).await.is_err());
}

/// A stream reset before any payload still reaches the peer with its code, on either kind.
pub async fn a_reset_delivers_its_code<T: Session, R: Session>(tx: T, rx: R) {
	open_uni(&tx).await.reset(7);
	let (mut send, _recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	send.reset(8);
	let uni = read_all(&mut accept_uni(&rx).await).await.unwrap_err();
	let bi = read_all(&mut accept_bi(&rx).await.1).await.unwrap_err();
	assert_eq!((uni.stream_error(), bi.stream_error()), (Some(7), Some(8)));
}

/// A stream dropped before `finish` is reset with code 0, so the peer cannot take truncated data
/// for the whole stream. That holds for the half of a stream the peer opened too.
pub async fn a_dropped_writer_resets<T: Session, R: Session>(tx: T, rx: R) {
	let mut uni = open_uni(&tx).await;
	write(&mut uni, b"truncated").await.unwrap();
	drop(uni);
	let err = read_all(&mut accept_uni(&rx).await).await.unwrap_err();
	assert_eq!(err.stream_error(), Some(0), "{err:?}");

	let (mut send, mut recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	write(&mut send, b"request").await.unwrap();
	drop(accept_bi(&rx).await);
	let err = read_all(&mut recv).await.unwrap_err();
	assert_eq!(err.stream_error(), Some(0), "{err:?}");
}

/// A stream finished before it drops still delivers its data and FIN.
pub async fn a_finished_writer_survives_its_drop<T: Session, R: Session>(tx: T, rx: R) {
	let mut send = open_uni(&tx).await;
	write(&mut send, b"complete").await.unwrap();
	send.finish().unwrap();
	drop(send);
	assert_eq!(read_all(&mut accept_uni(&rx).await).await.unwrap(), b"complete");
}

/// A stop reaches the writer's close watch with its code, and its next write.
pub async fn a_stopped_writer_learns_the_code<T: Session, R: Session>(tx: T, rx: R) {
	let mut send = open_uni(&tx).await;
	write(&mut send, b"unread").await.unwrap();
	accept_uni(&rx).await.stop(5);
	let err = within("the stop", send.closed()).await.unwrap_err();
	assert_eq!(err.stream_error(), Some(5), "{err:?}");
	let err = write(&mut send, b"more").await.unwrap_err();
	assert_eq!(err.stream_error(), Some(5), "{err:?}");
}

/// A reader dropped before the end stops its stream with code 0, on either kind.
pub async fn a_dropped_reader_stops_the_writer<T: Session, R: Session>(tx: T, rx: R) {
	let mut uni = open_uni(&tx).await;
	write(&mut uni, b"unread").await.unwrap();
	let mut recv = accept_uni(&rx).await;
	read_exact(&mut recv, 1).await;
	drop(recv);

	let (mut bi, _recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	write(&mut bi, b"unread").await.unwrap();
	let (_send, recv) = accept_bi(&rx).await;
	drop(recv);
	for send in [&uni, &bi] {
		let err = within("the stop", send.closed()).await.unwrap_err();
		assert_eq!(err.stream_error(), Some(0), "{err:?}");
	}
}

/// A stop that may have landed before the application took the stream is still reported.
pub async fn a_peer_stop_reaches_the_accepted_stream<T: Session, R: Session>(tx: T, rx: R) {
	let (mut send, mut recv) = within("a stream to open", tx.open_bi(Default::default()))
		.await
		.unwrap();
	// Nothing runs the connection in between, so the byte and the stop leave together.
	assert!(matches!(
		now(|waiter| send.poll_write(waiter, b"x")),
		Poll::Ready(Ok(1))
	));
	recv.stop(CODE);
	let (accepted, _recv) = accept_bi(&rx).await;
	let err = within("the stop", accepted.closed()).await.unwrap_err();
	assert_eq!(err.stream_error(), Some(CODE), "{err:?}");
}

/// A session outlives any one of its clones, then closes cleanly once the last is gone.
pub async fn the_last_handle_closes_the_session<T: Session + Clone, R: Session>(tx: T, rx: R) {
	let remaining = tx.clone();
	drop(tx);
	send_all(open_uni(&remaining).await, b"alive").await;
	assert_eq!(read_all(&mut accept_uni(&rx).await).await.unwrap(), b"alive");
	drop(remaining);
	let err = within("the close", rx.closed()).await;
	// moq-tokio ends a WebTransport session as plain HTTP/3 here, which names no code.
	assert!(matches!(err.session_error(), None | Some((0, _))), "{err:?}");
}

/// A raw QUIC stream outlives every clone of its session and keeps the connection open.
pub async fn a_stream_keeps_its_connection_open<T: Session + Clone, R: Session>(tx: T, rx: R) {
	// WebTransport's own streams go with the session.
	if !tx.reliable_reset() {
		return;
	}
	let mut send = open_uni(&tx).await;
	drop(tx);
	write(&mut send, b"alive").await.unwrap();
	assert_eq!(read_exact(&mut accept_uni(&rx).await, 5).await, b"alive");
	assert!(now(|waiter| rx.poll_closed(waiter)).is_pending());
	drop(send);
	within("the close", rx.closed()).await;
}

/// How a reader lets go of a stream, returning the slot it held to the peer.
#[derive(Clone, Copy, Debug)]
enum Release {
	Fin,
	FinWithData,
	Reset,
	Stop,
	Drop,
}

/// Out of stream credit an open waits, and every way of letting go of an accepted stream lets it
/// go on.
pub async fn a_released_stream_returns_its_slot<T: Session, R: Session>(tx: T, rx: R) {
	let mut held = Vec::new();
	while let Poll::Ready(send) = now(|waiter| tx.poll_open_uni(waiter, Default::default())) {
		held.push(send.unwrap());
		assert!(held.len() <= 4, "opened past the peer's limit");
	}
	assert!(!held.is_empty());
	for release in [
		Release::Fin,
		Release::FinWithData,
		Release::Reset,
		Release::Stop,
		Release::Drop,
	] {
		// The oldest, since a stream that arrives opens those before it too.
		let mut send = held.remove(0);
		write(&mut send, b"abc").await.unwrap();
		let mut recv = accept_uni(&rx).await;
		match release {
			Release::Fin => {
				assert_eq!(read_exact(&mut recv, 3).await, b"abc");
				send.finish().unwrap();
				assert!(read_all(&mut recv).await.unwrap().is_empty());
			}
			Release::FinWithData => {
				send.finish().unwrap();
				assert_eq!(leased(&mut recv, 4).await.unwrap(), (3, true));
				assert_eq!(take(&mut recv, 3).await, &b"abc"[..]);
				assert!(read_all(&mut recv).await.unwrap().is_empty());
				// The end stays readable.
				assert_eq!(leased(&mut recv, 1).await.unwrap(), (0, true));
			}
			Release::Reset => {
				send.reset(7);
				assert_eq!(read_all(&mut recv).await.unwrap_err().stream_error(), Some(7));
			}
			Release::Stop => recv.stop(0),
			Release::Drop => drop(recv),
		}
		// The writer lets go too, or a stop would leave it waiting to reset.
		drop(send);
		held.push(
			within(
				&format!("{release:?} to return the slot"),
				tx.open_uni(Default::default()),
			)
			.await
			.unwrap(),
		);
	}
}

/// Leases keep the connection window spent until consumed, while a reader waiting for more than
/// a stream window far smaller than it gets room for what it waits on.
pub async fn leases_spend_the_connection_window<T: Session, R: Session>(tx: T, rx: R) {
	// Far below what a backend waits for before it grants more.
	const STEP: usize = STREAM_WINDOW / 4;
	const TOTAL: usize = WINDOW + 4 * STEP;
	let writer = async { send_all(open_uni(&tx).await, &vec![7; TOTAL]).await };
	let reader = async {
		let mut recv = accept_uni(&rx).await;
		let (full, fin) = leased(&mut recv, STREAM_WINDOW * 4).await.unwrap();
		assert!(full <= WINDOW && !fin, "{full}");
		// The rest arrives only as what is held goes back.
		for left in (STEP..TOTAL).step_by(STEP).rev() {
			take(&mut recv, STEP).await;
			assert!(leased(&mut recv, left.min(STREAM_WINDOW * 4)).await.unwrap().0 <= WINDOW);
		}
		// Only the FIN ends a wait for more than was sent.
		assert_eq!(leased(&mut recv, STEP + 1).await.unwrap(), (STEP, true));
		take(&mut recv, STEP).await;
		assert!(read_all(&mut recv).await.unwrap().is_empty());
	};
	futures_util::future::join(writer, reader).await;
}

/// Two readers each wait for more than the window can give both: the lower-priority stream is
/// evicted, and the other gets the window to itself.
pub async fn a_stuck_window_evicts_the_lower_priority<T: Session, R: Session>(tx: T, rx: R) {
	let mut sends = [open_uni(&tx).await, open_uni(&tx).await];
	let mut readers = Vec::new();
	for (id, send) in sends.iter_mut().enumerate() {
		write(send, &[id as u8]).await.unwrap();
		let mut recv = accept_uni(&rx).await;
		assert_eq!(read_exact(&mut recv, 1).await, [id as u8]);
		readers.push(recv);
	}
	let [mut low, mut high] = readers.try_into().ok().unwrap();
	low.set_priority(-1);
	high.set_priority(1);

	let [low_send, high_send] = &mut sends;
	let (stopped, (), low, high) = futures_util::future::join4(
		async {
			// The peer hears of it as a stop, or as the end of its session.
			write(low_send, &vec![7; WINDOW]).await?;
			low_send.closed().await
		},
		async { write(high_send, &vec![7; WINDOW]).await.unwrap() },
		async {
			let evicted = leased(&mut low, WINDOW).await.unwrap_err();
			drop(low);
			evicted
		},
		leased(&mut high, WINDOW),
	)
	.await;
	assert_eq!(low.close_kind(), CloseKind::Evicted, "{low:?}");
	assert_eq!(high.unwrap().0, WINDOW);
	let stopped = stopped.unwrap_err();
	assert_eq!(stopped.stream_error(), Some(0), "{stopped:?}");
}

/// A write takes no more from its buffer than the peer's window admits, and the rest goes once
/// the peer reads.
pub async fn writes_stop_at_the_window<T: Session, R: Session>(tx: T, rx: R) {
	let payload: Bytes = (0..3 * STREAM_WINDOW).map(|i| (i * 31 % 251) as u8).collect();
	let mut send = open_uni(&tx).await;
	let mut rest = payload.clone();
	while let Poll::Ready(n) = now(|waiter| send.poll_write_buf(waiter, &mut rest)) {
		n.unwrap();
	}
	let taken = payload.len() - rest.len();
	assert!(taken > 0 && taken <= STREAM_WINDOW, "took {taken}");
	let (read, ()) = futures_util::future::join(async { read_all(&mut accept_uni(&rx).await).await.unwrap() }, async {
		send_all(send, &rest).await;
	})
	.await;
	assert_eq!(read, payload);
}

/// A lease that zeroes its stream's window pauses the stream: the peer sends only what it was
/// already granted, and the rest once the window opens again.
pub async fn a_lease_pauses_its_stream<T: Session, R: Session>(tx: T, rx: R) {
	let payload: Bytes = (0..8 * STREAM_WINDOW).map(|i| (i * 31 % 251) as u8).collect();
	let mut read = Vec::new();
	let writer = send_all(open_uni(&tx).await, &payload);
	let reader = async {
		let mut recv = accept_uni(&rx).await;
		let mut pause = |waiter: &Waiter, read: &mut Vec<u8>| {
			recv.poll_lease(waiter, 1).map_ok(|mut lease| {
				let len = lease.remaining();
				read.extend_from_slice(&lease.copy_to_bytes(len));
				lease.set_window(0);
				lease.release();
			})
		};
		within("a lease", kio::wait(|waiter| pause(waiter, &mut read)))
			.await
			.unwrap();
		for _ in 0..4 {
			// Whatever a grant let through arrives around another stream's round trip.
			let (other, ()) =
				futures_util::future::join(async { read_all(&mut accept_uni(&rx).await).await.unwrap() }, async {
					send_all(open_uni(&tx).await, b"other").await
				})
				.await;
			assert_eq!(other, b"other");
			while let Poll::Ready(more) = now(|waiter| pause(waiter, &mut read)) {
				more.unwrap();
			}
		}
		assert!(read.len() <= STREAM_WINDOW, "a paused stream sent {}", read.len());
		assert!(recv.set_window(STREAM_WINDOW as u64).is_some());
		read.extend(read_all(&mut recv).await.unwrap());
	};
	futures_util::future::join(writer, reader).await;
	assert_eq!(read, payload);
}

/// A lease borrows nothing from the session, so its other streams keep moving while one is held.
pub async fn a_held_lease_does_not_stall_the_session<T: Session, R: Session>(tx: T, rx: R) {
	let mut first = open_uni(&tx).await;
	write(&mut first, b"held").await.unwrap();
	let mut held = accept_uni(&rx).await;
	leased(&mut held, 4).await.unwrap();
	let Poll::Ready(Ok(lease)) = held.poll_lease(&Waiter::noop(), 4) else {
		panic!("restored bytes are leasable");
	};
	let other = async { read_all(&mut accept_uni(&rx).await).await.unwrap() };
	let (read, ()) = futures_util::future::join(other, async { send_all(open_uni(&tx).await, b"other").await }).await;
	assert_eq!(read, b"other");
	assert_eq!(lease.chunk(), b"held");
	lease.release();
}

/// An empty FIN ends the close watch without a read, and payload first has to be read.
pub async fn the_close_watch_ends_with_the_stream<T: Session, R: Session<RecvStream: Watch>>(tx: T, rx: R) {
	send_all(open_uni(&tx).await, b"").await;
	let mut recv = accept_uni(&rx).await;
	within("the FIN", kio::wait(|waiter| recv.poll_closed(waiter)))
		.await
		.unwrap();
	assert!(read_all(&mut recv).await.unwrap().is_empty());

	let payload = vec![0xa5; 64 * 1024 + 1];
	let send = async { send_all(open_uni(&tx).await, &payload).await };
	let ((), mut recv) = futures_util::future::join(send, async {
		let mut recv = accept_uni(&rx).await;
		assert!(read_exact(&mut recv, payload.len()).await == payload);
		recv
	})
	.await;
	// The FIN is acknowledged, so it has arrived.
	assert!(matches!(now(|waiter| recv.poll_closed(waiter)), Poll::Ready(Ok(()))));

	// A reset that a read met is no clean end either.
	open_uni(&tx).await.reset(7);
	let mut recv = accept_uni(&rx).await;
	read_all(&mut recv).await.unwrap_err();
	let closed = now(|waiter| recv.poll_closed(waiter));
	assert!(
		matches!(closed, Poll::Ready(Err(ref err)) if err.stream_error() == Some(7)),
		"{closed:?}"
	);
}

/// Leased bytes handed back unread hold the close watch off, rather than being discarded behind a
/// clean end; once read through a lease, the stream ends.
pub async fn an_unread_lease_holds_the_close_watch_off<T: Session, R: Session<RecvStream: Watch>>(tx: T, rx: R) {
	send_all(open_uni(&tx).await, b"leased").await;
	let mut recv = accept_uni(&rx).await;
	assert_eq!(leased(&mut recv, 7).await.unwrap(), (6, true));
	assert!(now(|waiter| recv.poll_closed(waiter)).is_pending());
	assert_eq!(take(&mut recv, 6).await, &b"leased"[..]);
	assert!(matches!(now(|waiter| recv.poll_closed(waiter)), Poll::Ready(Ok(()))));
}

/// Out of the peer's connection window, an open still returns its stream at once and whatever
/// header it needs waits for room with its data, so an open waits only for stream credit.
pub async fn an_open_waits_only_for_stream_credit<T: Session, R: Session>(tx: T, rx: R) {
	let payload = Bytes::from(vec![0xa5; 64 * 1024]);
	let mut rest = payload.clone();
	let mut first = open_uni(&tx).await;
	while let Poll::Ready(n) = now(|waiter| first.poll_write_buf(waiter, &mut rest)) {
		n.unwrap();
	}
	assert!(!rest.is_empty(), "the window never ran out");
	let open = || match now(|waiter| tx.poll_open_uni(waiter, Default::default())) {
		Poll::Ready(send) => send.unwrap(),
		Poll::Pending => panic!("the open waited on more than stream credit"),
	};
	let (second, mut empty) = (open(), open());
	// A stream whose header has yet to fit could never deliver a FIN, so it says so.
	if !tx.reliable_reset() {
		assert!(empty.finish().is_err());
		assert!(matches!(now(|waiter| empty.poll_closed(waiter)), Poll::Ready(Err(_))));
	}
	drop(empty);

	let (read, (), ()) = futures_util::future::join3(
		async {
			let mut read = Vec::new();
			while read.len() < 2 {
				// The dropped stream was reset, whether or not the peer sees it.
				if let Ok(bytes) = read_all(&mut accept_uni(&rx).await).await {
					read.push(bytes);
				}
			}
			read.sort_by_key(Vec::len);
			read
		},
		send_all(first, &rest),
		send_all(second, b"second"),
	)
	.await;
	assert!(read == [b"second".to_vec(), payload.to_vec()]);
}

/// A stream reset before its header fits the connection's credit carried nothing, so a session
/// that frames its streams never shows it to the peer, and the next stream arrives intact.
pub async fn a_stream_reset_before_its_header_fits_is_never_seen<T: Session, R: Session>(tx: T, rx: R) {
	// Raw QUIC has no header to wait for, so the peer learns of the reset itself.
	if tx.reliable_reset() {
		return;
	}
	let mut filler = open_uni(&tx).await;
	while let Poll::Ready(n) = now(|waiter| filler.poll_write(waiter, &[0; 1024])) {
		n.unwrap();
	}
	filler.finish().unwrap();
	open_uni(&tx).await.reset(7);
	let last = open_uni(&tx).await;
	let (read, ()) = futures_util::future::join(
		async {
			read_all(&mut accept_uni(&rx).await).await.unwrap();
			read_all(&mut accept_uni(&rx).await).await.unwrap()
		},
		send_all(last, b"last"),
	)
	.await;
	assert_eq!(read, b"last");
}

/// A whole chunk is sent by reference, not as a copy, however large it is.
pub async fn a_written_chunk_is_not_copied<T: Session, R: Session>(tx: T, rx: R) {
	let payload = Bytes::from(vec![7; 1000]);
	let mut rest = payload.clone();
	let mut send = open_uni(&tx).await;
	assert!(matches!(
		now(|waiter| send.poll_write_buf(waiter, &mut rest)),
		Poll::Ready(Ok(1000))
	));
	drop(rest);
	assert!(!payload.is_unique(), "the chunk was copied");
	send.finish().unwrap();
	assert_eq!(read_all(&mut accept_uni(&rx).await).await.unwrap(), payload);
}

/// A tiny datagram, and a tiny stream frame taken from a lease, each reach the application in an
/// allocation of their own rather than as a slice of the receive buffer they arrived in, which
/// their credit does not pay for.
pub async fn tiny_frames_do_not_pin_receive_buffers<T: Session, R: Session>(tx: T, rx: R) {
	let owned = |bytes: Bytes| {
		let len = bytes.len();
		bytes.try_into_mut().is_ok_and(|bytes| bytes.capacity() == len)
	};
	let mut send = open_uni(&tx).await;
	write(&mut send, b"x").await.unwrap();
	let mut recv = accept_uni(&rx).await;
	assert!(owned(take(&mut recv, 1).await));

	tx.send_datagram_buf(&mut Bytes::from_static(b"x"), Default::default())
		.unwrap();
	let datagram = within("the datagram", rx.recv_datagram()).await.unwrap();
	// A WebTransport datagram shares its allocation with the session ID it arrived behind.
	assert!(owned(datagram) || !tx.reliable_reset());
}

/// A lease wanting more than a reset stream has left fails with the reset, but leaves its
/// reliable bytes for a smaller one. Both ends agree on whether resets keep such a prefix.
pub async fn a_failed_lease_keeps_reliable_bytes<T: Session, R: Session>(tx: T, rx: R) {
	assert_eq!(tx.reliable_reset(), rx.reliable_reset());
	// A browser's API may drop the prefix, so WebTransport never claims it.
	if !tx.reliable_reset() {
		return;
	}
	let mut send = open_uni(&tx).await;
	write(&mut send, b"reliable").await.unwrap();
	let offset = send.offset();
	send.reset_at(&offset, 7);
	let mut recv = accept_uni(&rx).await;
	let err = leased(&mut recv, 16).await.unwrap_err();
	assert_eq!(err.stream_error(), Some(7), "{err:?}");
	assert_eq!(take(&mut recv, 8).await, &b"reliable"[..]);
	assert_eq!(read_all(&mut recv).await.unwrap_err().stream_error(), Some(7));
}

/// A send group that queued a few datagrams is told to wait, though no other group is, until some
/// left or the session ends.
pub async fn a_full_datagram_queue_says_when_it_has_room<T: Session, R: Session>(tx: T, rx: R) {
	let payload = Bytes::from_static(&[7; 1000]);
	let (busy, quiet) = (tx.send_group(0), tx.send_group(0));
	let to = |group| SendOptions { group, priority: 0 };
	let ready = |waiter: &Waiter, group| tx.poll_datagram_ready(waiter, to(group));
	// Nothing leaves meanwhile: whoever sends it shares this thread.
	let fill = || {
		let mut sent = 0;
		while let Poll::Ready(res) = now(|waiter| ready(waiter, busy.as_ref())) {
			res.unwrap();
			tx.send_datagram_buf(&mut payload.clone(), to(busy.as_ref())).unwrap();
			sent += payload.len();
			assert!(sent < 512 * 1024, "as much room as without waiting");
		}
		assert!(sent > 0);
		now(|waiter| ready(waiter, quiet.as_ref()))
			.map(Result::unwrap)
			.is_ready()
	};

	assert!(fill(), "one group filled another's queue");
	within("room", kio::wait(|waiter| ready(waiter, busy.as_ref())))
		.await
		.unwrap();
	assert_eq!(within("a datagram", rx.recv_datagram()).await.unwrap(), payload);

	fill();
	// WebTransport closes only once its capsule is delivered, and may have room until then.
	let sends = async {
		while kio::wait(|waiter| ready(waiter, busy.as_ref())).await.is_ok() {
			let _ = tx.send_datagram_buf(&mut payload.clone(), to(busy.as_ref()));
		}
	};
	let close = async { tx.close(CODE, REASON) };
	futures_util::future::join(within("the close", sends), close).await;
}

/// Await `future`, with `drivers` running underneath whether or not they end first.
async fn drive<F: Future>(future: F, drivers: impl Future) -> F::Output {
	let never = async {
		drivers.await;
		std::future::pending().await
	};
	futures_util::future::select(std::pin::pin!(future), std::pin::pin!(never))
		.await
		.factor_first()
		.0
}

/// A whole MoQ session: `tx` announces and publishes, and `rx` subscribes and reads.
pub async fn a_moq_session_delivers<T: Boxable, R: Boxable>(tx: T, rx: R) {
	use moq_net::{clock, frame::Frame, origin, track};

	let (publisher, publisher_driver) = origin::Producer::new(origin::Config::default());
	let (subscriber, subscriber_driver) = origin::Producer::new(origin::Config::default());
	let route = publisher.route("room", origin::RouteOptions::default()).unwrap();
	let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = route.broadcast().create_track("data", info).unwrap();
	let time = moq_net::Timestamp::from_millis(1).unwrap();
	let group = track.append_group(Frame::new(time, &b"hello"[..])).unwrap();
	group.finish().unwrap();

	let server = moq_net::Server::new().with_publisher(&publisher);
	let client = moq_net::Client::new().with_subscriber(subscriber.clone());
	let start = clock::Instant::now();
	// Each end runs its own driver from the start, since the handshake may wait on the peer's.
	let publish = async {
		let (session, driver) = server.accept(start, tx).await.unwrap();
		drive(session.closed(), clock::run(driver)).await
	};
	let subscribe = async {
		let (session, driver) = client.connect(start, rx).await.unwrap();
		let read = async {
			let consumer = subscriber.consume();
			let broadcast = consumer.follow("room", None).unwrap().available().await.unwrap();
			let mut track = broadcast.unwrap().track("data").unwrap().subscribe(None).await.unwrap();
			let mut group = track.recv_group().await.unwrap().unwrap();
			let frame = group.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload, &b"hello"[..]);
			session.abort(moq_net::SessionError::App(7).into());
			session.closed().await
		};
		drive(read, clock::run(driver)).await
	};
	let session = async {
		let (closed, _) = futures_util::future::join(publish, subscribe).await;
		assert!(
			matches!(closed, moq_net::Error::Session(moq_net::SessionError::App(7))),
			"{closed:?}"
		);
	};
	let origins =
		async { futures_util::future::join(clock::run(publisher_driver), clock::run(subscriber_driver)).await };
	drive(within("the session", session), origins).await;
}
