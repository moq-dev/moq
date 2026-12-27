use std::{
	sync::atomic::{AtomicUsize, Ordering},
	task::{Wake, Waker},
};

use super::*;
use poll::{RecvStream as _, SendStream as _, Session as _};

/// Counts its wakes.
#[derive(Default)]
struct Count(AtomicUsize);

impl Wake for Count {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::Relaxed);
	}
}

fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

fn ready<T>(poll: Poll<T>) -> T {
	match poll {
		Poll::Ready(value) => value,
		Poll::Pending => panic!("pending"),
	}
}

fn buffer(stream_buffer: usize) -> Config {
	Config {
		stream_buffer,
		..Default::default()
	}
}

fn uni(a: &Session, b: &Session) -> (SendStream, RecvStream) {
	let send = ready(a.poll_open_uni(&noop(), Default::default())).unwrap();
	let recv = ready(b.poll_accept_uni(&noop())).unwrap();
	(send, recv)
}

fn write(send: &mut SendStream, chunk: &Bytes) -> Poll<Result<usize, Error>> {
	send.poll_write_buf(&noop(), &mut chunk.clone())
}

/// Below the lease buffering, so each read sees the channel itself.
fn read(recv: &mut RecvStream, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
	poll::Chunks::poll_read_chunk(recv.get_mut(), &noop(), max)
}

fn text(chunk: Poll<Result<Option<Bytes>, Error>>) -> Bytes {
	ready(chunk).unwrap().unwrap()
}

#[test]
fn bounds() {
	fn boxable<S: poll::Boxable>() {}
	boxable::<Session>();
}

#[test]
fn closer_cuts_without_holding_open() {
	// A closer closes the session for both sides.
	let (a, b) = pair(Config::default());
	let closer = a.closer();
	closer.close(7, "cut");
	assert!(closer.is_closed());
	assert!(matches!(ready(b.poll_closed(&noop())), Error::Session { code: 7, .. }));

	// A side dropped closes the session even while a closer is held.
	let (a, b) = pair(Config::default());
	let closer = b.closer();
	drop(b);
	assert!(closer.is_closed());
	assert!(a.poll_closed(&noop()).is_ready());
}

#[test]
fn one_write_is_one_read() {
	let (a, b) = pair(Config::default());
	let (mut send, mut recv) = uni(&a, &b);

	let first = Bytes::from(vec![1u8; 4096]);
	let second = Bytes::from_static(b"second");
	assert_eq!(ready(write(&mut send, &first)).unwrap(), first.len());
	assert_eq!(ready(write(&mut send, &second)).unwrap(), second.len());

	// Each write is read back as one message, backed by the written allocation.
	let chunk = text(read(&mut recv, usize::MAX));
	assert_eq!(chunk.as_ptr(), first.as_ptr());
	assert_eq!(chunk.len(), first.len());

	// A smaller read splits the message, still without a copy.
	assert_eq!(text(read(&mut recv, 2)).as_ptr(), second.as_ptr());
	assert_eq!(text(read(&mut recv, usize::MAX)), "cond");

	send.finish().unwrap();
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);
}

#[test]
fn full_channel_pends_writer_until_read() {
	let (a, b) = pair(buffer(8));
	let (mut send, mut recv) = uni(&a, &b);
	let (mut other, mut other_recv) = uni(&a, &b);

	// A write is never split, so one larger than the buffer still lands whole.
	let large = Bytes::from_static(b"0123456789");
	assert_eq!(ready(write(&mut send, &large)).unwrap(), 10);

	let count = Arc::new(Count::default());
	let waiter = kio::Waiter::new(Waker::from(count.clone()));
	let mut next = Bytes::from_static(b"x");
	assert!(send.poll_write_buf(&waiter, &mut next).is_pending());
	assert_eq!(next, "x");

	// Only that stream is full.
	assert_eq!(ready(write(&mut other, &Bytes::from_static(b"y"))).unwrap(), 1);
	assert_eq!(text(read(&mut other_recv, usize::MAX)), "y");

	// A partial read leaves the channel full; reading the rest wakes the writer.
	assert_eq!(text(read(&mut recv, 2)), "01");
	assert!(write(&mut send, &next).is_pending());
	assert_eq!(text(read(&mut recv, usize::MAX)), "23456789");
	assert!(count.0.load(Ordering::Relaxed) > 0);
	assert_eq!(ready(send.poll_write_buf(&noop(), &mut next)).unwrap(), 1);
}

#[test]
fn zero_buffer_holds_one_message() {
	let (a, b) = pair(buffer(0));
	let (mut send, mut recv) = uni(&a, &b);

	assert_eq!(ready(write(&mut send, &Bytes::from_static(b"one"))).unwrap(), 3);
	assert!(write(&mut send, &Bytes::from_static(b"two")).is_pending());
	assert_eq!(text(read(&mut recv, usize::MAX)), "one");
	assert_eq!(ready(write(&mut send, &Bytes::from_static(b"two"))).unwrap(), 3);
}

#[test]
fn uni_credit_pends_opens_until_a_stream_is_done() {
	let (a, b) = pair(Config {
		max_concurrent_uni_streams: Some(2),
		..Default::default()
	});
	let open = |a: &Session, waiter: &kio::Waiter| a.poll_open_uni(waiter, Default::default());

	// Streams the peer has not accepted yet hold credit too.
	let mut finished = ready(open(&a, &noop())).unwrap();
	let _reset = ready(open(&a, &noop())).unwrap();
	let count = Arc::new(Count::default());
	let waiter = kio::Waiter::new(Waker::from(count.clone()));
	assert!(open(&a, &waiter).is_pending());
	assert_eq!(count.0.load(Ordering::Relaxed), 0, "being blocked wakes nobody");

	// Credit is per direction.
	let _back = ready(open(&b, &noop())).unwrap();

	// Reading to the end returns the credit, and wakes the parked open.
	ready(write(&mut finished, &Bytes::from_static(b"x"))).unwrap();
	finished.finish().unwrap();
	let mut recv = ready(b.poll_accept_uni(&noop())).unwrap();
	assert_eq!(text(read(&mut recv, usize::MAX)), "x");
	assert!(open(&a, &waiter).is_pending(), "an unread FIN keeps the credit");
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);
	assert!(count.0.load(Ordering::Relaxed) > 0);
	let _third = ready(open(&a, &noop())).unwrap();
	assert!(open(&a, &noop()).is_pending());

	// So does dropping a stream, accepted or not.
	drop(recv);
	assert!(open(&a, &noop()).is_pending(), "the credit was returned once");
	drop(ready(b.poll_accept_uni(&noop())).unwrap());
	let _fourth = ready(open(&a, &noop())).unwrap();

	// A parked open fails once the session closes.
	b.close(1, "bye");
	assert!(matches!(ready(open(&a, &noop())), Err(Error::Session { code: 1, .. })));
}

/// A bidi stream holds its opener's credit until the peer is done with both halves.
#[test]
fn bi_credit_returns_once_the_peer_is_done_with_both_halves() {
	let (a, b) = pair(Config {
		max_concurrent_bi_streams: Some(1),
		..Default::default()
	});
	let open = |a: &Session, waiter: &kio::Waiter| a.poll_open_bi(waiter, Default::default());

	let (mut send, _recv) = ready(open(&a, &noop())).unwrap();
	let count = Arc::new(Count::default());
	let waiter = kio::Waiter::new(Waker::from(count.clone()));
	assert!(open(&a, &waiter).is_pending());

	// The peer reading our half to the end leaves its own half open.
	send.finish().unwrap();
	let (mut peer_send, mut peer_recv) = ready(b.poll_accept_bi(&noop())).unwrap();
	assert_eq!(ready(read(&mut peer_recv, usize::MAX)).unwrap(), None);
	assert!(open(&a, &waiter).is_pending(), "the peer still writes");

	peer_send.finish().unwrap();
	assert!(count.0.load(Ordering::Relaxed) > 0);
	let _second = ready(open(&a, &noop())).unwrap();
}

#[test]
fn reset_drops_queued_messages() {
	let (a, b) = pair(buffer(8));
	let (mut send, mut recv) = uni(&a, &b);

	ready(write(&mut send, &Bytes::from_static(b"01234567"))).unwrap();
	send.reset(7);
	assert!(ready(send.poll_closed(&noop())).is_ok());
	assert!(matches!(ready(read(&mut recv, usize::MAX)), Err(Error::Reset(7))));
	assert!(matches!(
		ready(write(&mut send, &Bytes::from_static(b"x"))),
		Err(Error::Closed)
	));
}

/// A reliable reset leaves its prefix readable even after the reset is observed. A stop drops it.
#[test]
fn reset_at_delivers_the_prefix() {
	let (a, b) = pair(buffer(64));
	let (mut send, mut recv) = uni(&a, &b);

	ready(write(&mut send, &Bytes::from_static(b"head"))).unwrap();
	ready(write(&mut send, &Bytes::from_static(b"er-body"))).unwrap();
	let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
	let observed = reports.clone();
	send.observe_acks(
		&send.offset(),
		Box::new(move |unsent, unacked| {
			observed.lock().unwrap().push((unsent, unacked));
		}),
	);
	send.reset_at(&6, 7);
	let at = 6;
	assert!(send.poll_acked(&noop(), &at).is_pending(), "the prefix is still owed");
	assert!(matches!(
		poll::RecvStream::poll_reset(&mut recv, &noop()),
		Poll::Ready(Error::Reset(7))
	));
	assert_eq!(ready(read(&mut recv, 4)).unwrap().unwrap(), "head");
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap().unwrap(), "er");
	assert!(ready(send.poll_acked(&noop(), &at)).is_ok());
	assert_eq!(*reports.lock().unwrap(), [(0, 11), (0, 7), (0, 5)]);
	assert_eq!(Arc::strong_count(&reports), 1);
	assert!(matches!(ready(read(&mut recv, usize::MAX)), Err(Error::Reset(7))));

	let (mut send, mut recv) = uni(&a, &b);
	ready(write(&mut send, &Bytes::from_static(b"header"))).unwrap();
	poll::RecvStream::stop(&mut recv, 3);
	send.reset_at(&6, 7);
	assert!(matches!(ready(send.poll_acked(&noop(), &6)), Err(Error::Stopped(3))));
}

/// The next chunk `recv` reads, once it lands.
async fn landed(recv: &mut RecvStream) -> Option<Bytes> {
	kio::wait(|waiter| poll::Chunks::poll_read_chunk(recv.get_mut(), waiter, usize::MAX))
		.await
		.unwrap()
}

#[test]
fn latency_delays_each_message_and_the_finish() {
	kio::clock::sim::run(async {
		const LATENCY: Duration = Duration::from_millis(10);
		let (a, b) = pair(Config {
			latency: LATENCY,
			..Default::default()
		});
		let (mut send, mut recv) = uni(&a, &b);
		let start = kio::clock::now();

		ready(write(&mut send, &Bytes::from_static(b"one"))).unwrap();
		// Polling again while it is in flight must not wake the reader, or a task
		// re-polling its stream would spin without simulated time moving.
		let count = Arc::new(Count::default());
		let waiter = kio::Waiter::new(Waker::from(count.clone()));
		for _ in 0..2 {
			let chunk = poll::Chunks::poll_read_chunk(recv.get_mut(), &waiter, usize::MAX);
			assert!(chunk.is_pending(), "a message landed at once");
		}
		assert_eq!(count.0.load(Ordering::Relaxed), 0, "a re-poll woke the reader");
		kio::clock::sleep(LATENCY / 2).await;
		ready(write(&mut send, &Bytes::from_static(b"two"))).unwrap();
		send.finish().unwrap();

		// Each lands its latency after it was sent, in order, and the finish last.
		assert_eq!(landed(&mut recv).await.unwrap(), "one");
		assert_eq!(start.elapsed(), LATENCY);
		assert_eq!(landed(&mut recv).await.unwrap(), "two");
		assert_eq!(start.elapsed(), LATENCY + LATENCY / 2);
		assert_eq!(landed(&mut recv).await, None);
		assert_eq!(start.elapsed(), LATENCY + LATENCY / 2);
	});
}

#[test]
fn a_finish_is_acknowledged_once_the_reader_takes_it() {
	kio::clock::sim::run(async {
		const LATENCY: Duration = Duration::from_millis(10);
		let (a, b) = pair(Config {
			latency: LATENCY,
			..Default::default()
		});
		let (mut send, mut recv) = uni(&a, &b);
		ready(write(&mut send, &Bytes::from_static(b"one"))).unwrap();
		assert_eq!(landed(&mut recv).await.unwrap(), "one");

		// Every message is taken, but the finish is still in flight: a writer that
		// closed the session now would beat its finish to the reader.
		send.finish().unwrap();
		assert!(send.poll_closed(&noop()).is_pending());
		let start = kio::clock::now();
		assert_eq!(landed(&mut recv).await, None);
		assert_eq!(start.elapsed(), LATENCY);
		assert!(ready(send.poll_closed(&noop())).is_ok());

		// A reader that stops before the finish lands leaves the writer finished.
		let (mut send, recv) = uni(&a, &b);
		send.finish().unwrap();
		assert!(send.poll_closed(&noop()).is_pending());
		drop(recv);
		assert!(ready(send.poll_closed(&noop())).is_ok());
	});
}

#[test]
fn a_reliable_reset_does_not_postpone_its_prefix() {
	kio::clock::sim::run(async {
		let (a, b) = pair(Config {
			latency: Duration::from_millis(10),
			..Default::default()
		});
		let (mut send, mut recv) = uni(&a, &b);
		let start = kio::clock::now();
		ready(write(&mut send, &Bytes::from_static(b"head-body"))).unwrap();
		kio::clock::sleep(Duration::from_millis(5)).await;
		send.reset_at(&4, 7);

		// Polling both deadlines together must park until the first arrival.
		let count = Arc::new(Count::default());
		let waiter = kio::Waiter::new(Waker::from(count.clone()));
		assert!(poll::Chunks::poll_read_chunk(recv.get_mut(), &waiter, usize::MAX).is_pending());
		assert!(recv.poll_reset(&waiter).is_pending());
		assert_eq!(count.0.load(Ordering::Relaxed), 0);
		assert_eq!(landed(&mut recv).await.unwrap(), "head");
		assert_eq!(start.elapsed(), Duration::from_millis(10));
		assert!(matches!(kio::wait(|w| recv.poll_reset(w)).await, Error::Reset(7)));
		assert_eq!(start.elapsed(), Duration::from_millis(15));
	});
}

#[test]
fn a_reset_delays_delivery_and_credit() {
	kio::clock::sim::run(async {
		let (a, b) = pair(Config {
			latency: Duration::from_millis(10),
			max_concurrent_uni_streams: Some(1),
			..Default::default()
		});
		let (mut send, mut recv) = uni(&a, &b);
		let start = kio::clock::now();
		ready(write(&mut send, &Bytes::from_static(b"dropped"))).unwrap();

		// A reader parked on a message in flight wakes for the reset that drops it.
		let count = Arc::new(Count::default());
		let waiter = kio::Waiter::new(Waker::from(count.clone()));
		assert!(poll::Chunks::poll_read_chunk(recv.get_mut(), &waiter, usize::MAX).is_pending());
		kio::clock::sleep(Duration::from_millis(5)).await;
		send.reset(2);
		assert!(count.0.load(Ordering::Relaxed) > 0, "the reset did not wake the reader");
		assert!(read(&mut recv, usize::MAX).is_pending());
		assert!(recv.poll_reset(&noop()).is_pending());
		assert!(a.poll_open_uni(&noop(), Default::default()).is_pending());
		let reset = kio::wait(|waiter| recv.poll_reset(waiter)).await;
		assert!(matches!(reset, Error::Reset(2)));
		assert_eq!(start.elapsed(), Duration::from_millis(15));
		assert!(a.poll_open_uni(&noop(), Default::default()).is_pending());
		assert!(matches!(ready(read(&mut recv, usize::MAX)), Err(Error::Reset(2))));
		assert!(ready(a.poll_open_uni(&noop(), Default::default())).is_ok());
	});
}

#[test]
fn finish_closes_once_drained() {
	let (a, b) = pair(Config::default());
	let (mut send, mut recv) = uni(&a, &b);

	ready(write(&mut send, &Bytes::from_static(b"done"))).unwrap();
	send.finish().unwrap();
	assert!(matches!(send.finish(), Err(Error::Closed)));

	// The writer's close waits for the reader to take every message.
	assert!(send.poll_closed(&noop()).is_pending());
	assert_eq!(text(read(&mut recv, usize::MAX)), "done");
	assert!(ready(send.poll_closed(&noop())).is_ok());
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);

	// Zero latency acknowledges a finish at once: a later reset is ignored, and the reader still
	// gets everything.
	let (mut send, mut recv) = uni(&a, &b);
	ready(write(&mut send, &Bytes::from_static(b"kept"))).unwrap();
	send.finish().unwrap();
	send.reset(2);
	assert_eq!(text(read(&mut recv, usize::MAX)), "kept");
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);

	// A reader that stops after taking everything leaves the writer finished.
	drop(recv);
	assert!(ready(send.poll_closed(&noop())).is_ok());

	// A reader that stops with messages unread fails the writer, finished or not.
	let (mut send, recv) = uni(&a, &b);
	ready(write(&mut send, &Bytes::from_static(b"unread"))).unwrap();
	send.finish().unwrap();
	drop(recv);
	assert!(matches!(ready(send.poll_closed(&noop())), Err(Error::Stopped(0))));
}

#[test]
fn reset_replaces_a_fin_until_its_acknowledgement() {
	kio::clock::sim::run(async {
		let latency = Duration::from_millis(10);
		let (a, b) = pair(Config {
			latency,
			..Default::default()
		});
		let (mut send, mut recv) = uni(&a, &b);
		send.finish().unwrap();
		assert!(send.poll_closed(&noop()).is_pending());
		send.reset(2);
		assert!(matches!(kio::wait(|w| recv.poll_reset(w)).await, Error::Reset(2)));

		let (mut send, mut recv) = uni(&a, &b);
		ready(write(&mut send, &Bytes::from_static(b"head-body"))).unwrap();
		send.finish().unwrap();
		send.reset_at(&4, 7);
		send.reset(2);
		assert_eq!(landed(&mut recv).await.unwrap(), "head");
		assert!(matches!(kio::wait(|w| recv.poll_reset(w)).await, Error::Reset(7)));

		// Landing is not enough: until the acknowledgement is back a reset drops even what landed.
		// From then on the reader keeps it, however late it reads.
		let ms = Duration::from_millis(1);
		for (wait, acked) in [
			(latency, false),
			(latency * 2 - ms, false),
			(latency * 2, true),
			(latency * 3, true),
		] {
			let (mut send, mut recv) = uni(&a, &b);
			ready(write(&mut send, &Bytes::from_static(b"body"))).unwrap();
			send.finish().unwrap();
			kio::clock::sleep(wait).await;
			send.reset(2);
			if acked {
				assert_eq!(landed(&mut recv).await.unwrap(), "body", "after {wait:?}");
				assert_eq!(landed(&mut recv).await, None);
			} else {
				let end = kio::wait(|w| poll::Chunks::poll_read_chunk(recv.get_mut(), w, usize::MAX)).await;
				assert!(matches!(end, Err(Error::Reset(2))), "after {wait:?}: {end:?}");
			}
		}

		// A reader that took the finish keeps it, though its acknowledgement is not back.
		let (mut send, mut recv) = uni(&a, &b);
		send.finish().unwrap();
		assert_eq!(landed(&mut recv).await, None);
		send.reset(2);
		assert!(ready(send.poll_closed(&noop())).is_ok());
		assert_eq!(landed(&mut recv).await, None);
	});
}

/// An offset is acknowledged once the reader took every byte before it, and still is after a
/// reset; the rest fails once a reset or stop means the reader never will take it.
#[test]
fn an_offset_is_acknowledged_once_the_reader_takes_it() {
	let acked = |send: &SendStream, offset: u64| send.poll_acked(&noop(), &offset);
	let (a, b) = pair(Config::default());
	let (mut send, mut recv) = uni(&a, &b);
	assert!(matches!(acked(&send, send.offset()), Poll::Ready(Ok(()))));

	ready(write(&mut send, &Bytes::from_static(b"one"))).unwrap();
	let one = send.offset();
	ready(write(&mut send, &Bytes::from_static(b"two"))).unwrap();
	let two = send.offset();
	assert_eq!((one, two), (3, 6));
	assert!(acked(&send, one).is_pending());

	// A waiter parked on the offset wakes once the reader takes the bytes.
	let count = Arc::new(Count::default());
	let waiter = kio::Waiter::new(Waker::from(count.clone()));
	assert!(send.poll_acked(&waiter, &one).is_pending());
	assert_eq!(text(read(&mut recv, 4)), "one");
	assert!(count.0.load(Ordering::Relaxed) > 0, "the read did not wake the writer");
	assert!(matches!(acked(&send, one), Poll::Ready(Ok(()))));
	assert!(acked(&send, two).is_pending());

	send.reset(1);
	assert!(matches!(acked(&send, one), Poll::Ready(Ok(()))));
	assert!(matches!(acked(&send, two), Poll::Ready(Err(Error::Closed))));

	let (mut send, mut recv) = uni(&a, &b);
	ready(write(&mut send, &Bytes::from_static(b"one"))).unwrap();
	recv.stop(3);
	assert!(matches!(
		acked(&send, send.offset()),
		Poll::Ready(Err(Error::Stopped(3)))
	));
}

#[test]
fn stop_fails_the_writer() {
	let (a, b) = pair(Config::default());
	let (mut send, mut recv) = uni(&a, &b);

	ready(write(&mut send, &Bytes::from_static(b"01234567"))).unwrap();
	assert!(send.poll_closed(&noop()).is_pending());

	recv.stop(3);
	assert!(matches!(ready(send.poll_closed(&noop())), Err(Error::Stopped(3))));
	assert!(matches!(
		ready(write(&mut send, &Bytes::from_static(b"x"))),
		Err(Error::Stopped(3))
	));
	assert!(matches!(send.finish(), Err(Error::Stopped(3))));
	assert!(matches!(ready(read(&mut recv, usize::MAX)), Err(Error::Closed)));
}

#[test]
fn drops_reset_and_stop() {
	let (a, b) = pair(Config::default());

	let (send, mut recv) = uni(&a, &b);
	drop(send);
	assert!(matches!(ready(read(&mut recv, usize::MAX)), Err(Error::Reset(0))));

	let (send, recv) = uni(&a, &b);
	drop(recv);
	assert!(matches!(ready(send.poll_closed(&noop())), Err(Error::Stopped(0))));
}

#[test]
fn bidi_streams_pair_up() {
	let (a, b) = pair(Config::default());
	let (mut a_send, mut a_recv) = ready(a.poll_open_bi(&noop(), Default::default())).unwrap();
	let (mut b_send, mut b_recv) = ready(b.poll_accept_bi(&noop())).unwrap();

	ready(write(&mut a_send, &Bytes::from_static(b"ping"))).unwrap();
	assert_eq!(text(read(&mut b_recv, usize::MAX)), "ping");
	ready(write(&mut b_send, &Bytes::from_static(b"pong"))).unwrap();
	assert_eq!(text(read(&mut a_recv, usize::MAX)), "pong");
}

#[test]
fn close_drains_queued_messages() {
	let (a, b) = pair(Config {
		protocol: Some("moq".into()),
		..Default::default()
	});
	assert_eq!(b.protocol(), Some("moq"));
	let (mut send, mut recv) = uni(&a, &b);
	let (mut unfinished, mut unfinished_recv) = uni(&a, &b);
	let late = ready(a.poll_open_uni(&noop(), Default::default())).unwrap();

	ready(write(&mut send, &Bytes::from_static(b"last"))).unwrap();
	send.finish().unwrap();
	ready(write(&mut unfinished, &Bytes::from_static(b"part"))).unwrap();
	assert!(b.poll_closed(&noop()).is_pending());

	a.close(4, "bye");
	let closed = |err: Error| matches!(err, Error::Session { code: 4, ref reason } if reason == "bye");
	assert!(closed(ready(b.poll_closed(&noop()))));
	assert!(closed(
		ready(a.poll_open_uni(&noop(), Default::default())).err().unwrap()
	));
	assert!(closed(
		ready(write(&mut unfinished, &Bytes::from_static(b"x"))).unwrap_err()
	));
	// Dropping a stream after the close leaves it as it was, so it still drains.
	drop(send);
	drop(unfinished);

	assert_eq!(text(read(&mut recv, usize::MAX)), "last");
	assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);
	assert_eq!(text(read(&mut unfinished_recv, usize::MAX)), "part");
	assert!(closed(ready(read(&mut unfinished_recv, usize::MAX)).unwrap_err()));

	// A stream opened before the close is still accepted.
	drop(late);
	ready(b.poll_accept_uni(&noop())).unwrap();
	assert!(closed(ready(b.poll_accept_uni(&noop())).err().unwrap()));
}

/// Only a parked read or write waits on the close: one that returns at once leaves no
/// registration behind, as every frame of a session pays for one.
#[test]
fn only_parked_streams_wait_on_the_close() {
	let (a, b) = pair(buffer(0));
	let (mut send, mut recv) = uni(&a, &b);
	let counted = || {
		let count = Arc::new(Count::default());
		(kio::Waiter::new(Waker::from(count.clone())), count)
	};

	let (ready_write, ready_write_count) = counted();
	assert_eq!(
		ready(send.poll_write_buf(&ready_write, &mut Bytes::from_static(b"one"))).unwrap(),
		3
	);
	let (ready_read, ready_read_count) = counted();
	let chunk = ready(poll::Chunks::poll_read_chunk(recv.get_mut(), &ready_read, usize::MAX));
	assert_eq!(chunk.unwrap().unwrap(), "one");

	// The channel is empty, so the read parks; refill it so the write parks too.
	let (parked_read, parked_read_count) = counted();
	assert!(poll::Chunks::poll_read_chunk(recv.get_mut(), &parked_read, usize::MAX).is_pending());
	let (mut other, _other_recv) = uni(&a, &b);
	ready(write(&mut other, &Bytes::from_static(b"two"))).unwrap();
	let (parked_write, parked_write_count) = counted();
	assert!(
		other
			.poll_write_buf(&parked_write, &mut Bytes::from_static(b"x"))
			.is_pending()
	);

	a.close(4, "bye");
	assert_eq!(ready_write_count.0.load(Ordering::Relaxed), 0);
	assert_eq!(ready_read_count.0.load(Ordering::Relaxed), 0);
	assert!(parked_read_count.0.load(Ordering::Relaxed) > 0);
	assert!(parked_write_count.0.load(Ordering::Relaxed) > 0);

	let closed = |err: Error| matches!(err, Error::Session { code: 4, .. });
	assert!(closed(ready(read(&mut recv, usize::MAX)).unwrap_err()));
	assert!(closed(ready(write(&mut other, &Bytes::from_static(b"x"))).unwrap_err()));
}

#[test]
fn dropping_a_side_closes() {
	let (a, b) = pair(Config::default());
	let clone = a.clone();
	drop(a);
	assert!(b.poll_closed(&noop()).is_pending());
	drop(clone);
	assert!(matches!(ready(b.poll_closed(&noop())), Error::Session { code: 0, .. }));
}

#[test]
fn datagrams() {
	let (a, b) = pair(Config::default());
	a.send_datagram_buf(
		&mut bytes::Bytes::from(vec![0; MAX_DATAGRAM_SIZE + 1]),
		Default::default(),
	)
	.unwrap();
	for _ in 0..DATAGRAM_QUEUE {
		a.send_datagram_buf(&mut bytes::Bytes::from("one"), Default::default())
			.unwrap();
	}
	// The peer's queue is full, so this one is lost, like the oversized one.
	a.send_datagram_buf(&mut bytes::Bytes::from("two"), Default::default())
		.unwrap();
	for _ in 0..DATAGRAM_QUEUE {
		assert_eq!(ready(b.poll_recv_datagram(&noop())).unwrap(), "one");
	}
	assert!(b.poll_recv_datagram(&noop()).is_pending());
}

#[test]
fn chained_write_keeps_payload_allocation_and_obeys_credit() {
	for capacity in [0, 64] {
		let (a, b) = pair(buffer(capacity));
		let (mut send, mut recv) = uni(&a, &b);
		let payload = Bytes::from(vec![7; 4096]);
		let mut data = (&b"h"[..]).chain(payload.clone());
		let n = ready(send.poll_write_buf_fin(&noop(), &mut data)).unwrap();
		if capacity == 0 {
			assert_eq!(n, 1);
			assert!(send.poll_write_buf_fin(&noop(), &mut data).is_pending());
		} else {
			assert_eq!(n, payload.len() + 1);
		}
		assert_eq!(text(read(&mut recv, usize::MAX)), "h");
		if capacity == 0 {
			assert_eq!(
				ready(send.poll_write_buf_fin(&noop(), &mut data)).unwrap(),
				payload.len()
			);
		}
		assert_eq!(text(read(&mut recv, usize::MAX)).as_ptr(), payload.as_ptr());
		assert_eq!(ready(read(&mut recv, usize::MAX)).unwrap(), None);
	}
}

#[test]
fn datagram_queues_the_original_payload_until_read() {
	let (a, b) = pair(Config::default());
	let payload = Bytes::from_static(b"payload");
	let mut data = (&b"header"[..]).chain(payload.clone());
	Arc::new(a).send_datagram_buf(&mut data, Default::default()).unwrap();
	assert!(!data.has_remaining());
	let queued = ready(b.side.incoming().datagrams.poll_pop(&noop())).unwrap();
	assert_eq!(queued.payload.as_ptr(), payload.as_ptr());
	assert_eq!(queued.into_bytes(), &b"headerpayload"[..]);
}
