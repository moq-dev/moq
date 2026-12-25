use std::{num::NonZeroU64, sync::Arc, task::Poll, time::Duration};

use bytes::Bytes;

use super::{
	Error, Limits, RecvStream, SendStream,
	flow::{Flow, Pool, Window},
	pipe::pipe,
};
use crate::{
	clock::Instant,
	link::ResetCode,
	transport::{
		ReceiveWindow,
		poll::{RecvStream as _, SendStream as _},
	},
};

fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

/// How much of `bytes` the pipe took.
fn write(send: &mut SendStream, bytes: &[u8]) -> Poll<Result<usize, Error>> {
	send.poll_write(&noop(), bytes)
}

fn read(recv: &mut RecvStream) -> Poll<Result<Option<Bytes>, Error>> {
	recv.poll_read_chunk(&noop(), usize::MAX)
}

/// It takes what it has room for, blocks once full, and takes more as it is read.
#[test]
fn a_pipe_holds_its_limit() {
	let (mut send, mut recv) = pipe(10);
	assert!(read(&mut recv).is_pending());
	assert_eq!(write(&mut send, b"0123456"), Poll::Ready(Ok(7)));
	assert_eq!(write(&mut send, b"789abc"), Poll::Ready(Ok(3)));
	assert!(write(&mut send, b"abc").is_pending());
	assert_eq!(
		read(&mut recv),
		Poll::Ready(Ok(Some(Bytes::from_static(b"0123456789"))))
	);
	assert_eq!(write(&mut send, b"abc"), Poll::Ready(Ok(3)));
	assert_eq!(read(&mut recv), Poll::Ready(Ok(Some(Bytes::from_static(b"abc")))));
	assert!(send.poll_closed(&noop()).is_pending());
	send.finish().unwrap();
	assert_eq!(read(&mut recv), Poll::Ready(Ok(None)));
	assert_eq!(send.poll_closed(&noop()), Poll::Ready(Ok(())));
	assert_eq!(write(&mut send, b"late"), Poll::Ready(Err(Error::Closed)));
}

/// Bytes arrive in order however they are cut, small ones copied together and large ones not.
#[test]
fn a_pipe_keeps_order_across_chunk_sizes() {
	let (mut send, mut recv) = pipe(usize::MAX);
	let mut sent = Vec::new();
	let large = Bytes::from(vec![9; 5000]);
	for (at, len) in [1, 1023, 700, 700, 1024, 3, 2].into_iter().enumerate() {
		let chunk = vec![at as u8; len];
		assert_eq!(write(&mut send, &chunk), Poll::Ready(Ok(len)));
		sent.extend(chunk);
	}
	assert_eq!(send.poll_write_buf(&noop(), &mut large.clone()), Poll::Ready(Ok(5000)));
	sent.extend(&large);
	send.finish().unwrap();
	let mut got = Vec::new();
	let mut last = Bytes::new();
	while let Poll::Ready(Ok(Some(chunk))) = read(&mut recv) {
		got.extend_from_slice(&chunk);
		last = chunk;
	}
	assert_eq!(got, sent);
	assert_eq!(last.as_ptr(), large.as_ptr(), "handed on as it came");
}

/// A reset or a stop drops what is held and hands its code across, and dropping either end
/// does the same.
#[test]
fn a_pipe_hands_codes_across() {
	let (mut send, mut recv) = pipe(10);
	assert_eq!(write(&mut send, b"held"), Poll::Ready(Ok(4)));
	assert!(recv.poll_reset(&noop()).is_pending());
	send.reset(7);
	assert_eq!(recv.poll_reset(&noop()), Poll::Ready(Error::Reset(ResetCode(7))));
	assert_eq!(read(&mut recv), Poll::Ready(Err(Error::Reset(ResetCode(7)))));

	let (mut send, mut recv) = pipe(4);
	assert_eq!(write(&mut send, b"held"), Poll::Ready(Ok(4)));
	recv.stop(8);
	let stopped = Error::Stopped(ResetCode(8));
	assert_eq!(write(&mut send, b"more"), Poll::Ready(Err(stopped)));
	assert_eq!(send.poll_closed(&noop()), Poll::Ready(Err(stopped)));
	assert_eq!(send.finish(), Err(stopped));

	let (send, mut recv) = pipe(4);
	drop(send);
	assert_eq!(read(&mut recv), Poll::Ready(Err(Error::Reset(ResetCode(0)))));
	let (send, recv) = pipe(4);
	drop(recv);
	assert_eq!(
		send.poll_closed(&noop()),
		Poll::Ready(Err(Error::Stopped(ResetCode(0))))
	);
}

/// What was finished and read whole stays so, whatever either end does after.
#[test]
fn a_finish_outlasts_what_follows() {
	let (mut send, mut recv) = pipe(10);
	assert_eq!(write(&mut send, b"all"), Poll::Ready(Ok(3)));
	send.finish().unwrap();
	assert_eq!(read(&mut recv), Poll::Ready(Ok(Some(Bytes::from_static(b"all")))));
	send.reset(1);
	assert_eq!(read(&mut recv), Poll::Ready(Ok(None)));
	recv.stop(2);
	assert_eq!(send.poll_closed(&noop()), Poll::Ready(Ok(())));
}

/// Another reader starts over with every byte, however far the last one came, and the old one's
/// stop is nothing to the writer.
#[test]
fn a_rewound_pipe_starts_over() {
	let (mut send, mut old) = pipe(10);
	let replay = send.replay();
	assert_eq!(write(&mut send, b"0123"), Poll::Ready(Ok(4)));
	assert_eq!(
		old.poll_read_chunk(&noop(), 3),
		Poll::Ready(Ok(Some(Bytes::from_static(b"012"))))
	);
	assert_eq!(write(&mut send, b"456789"), Poll::Ready(Ok(6)));
	send.finish().unwrap();
	old.stop(7);
	for _ in 0..2 {
		let mut again = replay.rewind().unwrap();
		old.stop(8);
		assert_eq!(
			read(&mut again),
			Poll::Ready(Ok(Some(Bytes::from_static(b"0123456789"))))
		);
		assert_eq!(read(&mut again), Poll::Ready(Ok(None)));
		old = again;
	}
	drop(replay);
	drop(old);
	assert_eq!(send.poll_closed(&noop()), Poll::Ready(Ok(())));
}

/// What was read counts against the limit until the writer needs the room, and then it is gone.
#[test]
fn a_pipe_keeps_no_more_than_its_limit() {
	let (mut send, mut recv) = pipe(10);
	let replay = send.replay();
	assert_eq!(write(&mut send, b"0123456"), Poll::Ready(Ok(7)));
	assert!(read(&mut recv).is_ready());
	assert_eq!(write(&mut send, b"789"), Poll::Ready(Ok(3)));
	assert!(read(&mut recv).is_ready());
	assert_eq!(
		write(&mut send, b"abcdefghijk"),
		Poll::Ready(Ok(10)),
		"the limit holds nobody back"
	);
	assert!(replay.rewind().is_none());
	assert_eq!(
		read(&mut recv),
		Poll::Ready(Ok(Some(Bytes::from_static(b"abcdefghij"))))
	);

	// One cut short is no use to anyone else.
	let (mut send, _recv) = pipe(10);
	let replay = send.replay();
	assert_eq!(write(&mut send, b"0"), Poll::Ready(Ok(1)));
	send.reset(1);
	assert!(replay.rewind().is_none());
}

/// The writer hears that the reader stopped once no other can take its place.
#[test]
fn a_stop_waits_for_the_replay() {
	let stopped = Poll::Ready(Err(Error::Stopped(ResetCode(7))));
	let (mut send, mut recv) = pipe(10);
	let replay = send.replay();
	assert_eq!(write(&mut send, b"0"), Poll::Ready(Ok(1)));
	recv.stop(7);
	assert_eq!(write(&mut send, b"1"), Poll::Ready(Ok(1)));
	drop(replay);
	assert_eq!(write(&mut send, b"2"), stopped);

	// Or once the writer needs the room.
	let (mut send, mut recv) = pipe(2);
	let _replay = send.replay();
	assert_eq!(write(&mut send, b"0"), Poll::Ready(Ok(1)));
	assert!(read(&mut recv).is_ready());
	recv.stop(7);
	assert_eq!(write(&mut send, b"12"), stopped);
}

/// A pipe's end that notes each window it is given.
struct Shaped {
	recv: RecvStream,
	windows: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
}

impl crate::transport::poll::RecvStream for Shaped {
	type Error = Error;
	type Lease<'a> = <RecvStream as crate::transport::poll::RecvStream>::Lease<'a>;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Error>> {
		self.recv.poll_lease(waiter, want)
	}
	fn set_priority(&mut self, priority: i64) {
		self.recv.set_priority(priority);
	}
	fn stop(&mut self, code: u32) {
		self.recv.stop(code);
	}
	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		self.recv.poll_reset(waiter)
	}
	fn set_window(&mut self, window: u64) -> Option<u64> {
		self.windows.borrow_mut().push(window);
		Some(window)
	}
}

/// A stream left unread while the other side is blocked has no window, so its unread bytes never
/// keep a stuck connection window stuck, and has the latest one again once it is read.
#[test]
fn a_blocked_flow_pauses_its_stream() {
	let (mut far, recv) = pipe(64);
	let (send, mut near) = pipe(4);
	let windows = std::rc::Rc::<std::cell::RefCell<Vec<u64>>>::default();
	let shaped = Shaped {
		recv,
		windows: windows.clone(),
	};
	let mut flow = Flow::new(shaped, Some(8), send, Bytes::new());
	assert!(flow.poll(&noop()).is_pending());
	assert_eq!(windows.take(), [8], "waiting for more");

	assert_eq!(write(&mut far, b"01234567"), Poll::Ready(Ok(8)));
	assert!(flow.poll(&noop()).is_pending());
	assert!(flow.poll(&noop()).is_pending());
	assert_eq!(
		windows.take(),
		[0],
		"paused once, holding what the pipe has no room for"
	);
	flow.set_window(16);
	assert!(windows.take().is_empty(), "still blocked");

	assert_eq!(read(&mut near), Poll::Ready(Ok(Some(Bytes::from_static(b"0123")))));
	assert!(flow.poll(&noop()).is_pending());
	assert_eq!(windows.take(), [16], "read again");
	assert_eq!(read(&mut near), Poll::Ready(Ok(Some(Bytes::from_static(b"4567")))));
}

const RTT: Duration = Duration::from_millis(100);

fn receive(connection: u64, stream: u64) -> ReceiveWindow {
	ReceiveWindow::new(NonZeroU64::new(connection), stream)
}

fn tunnels(tunnels: usize) -> Limits {
	Limits {
		tunnels,
		..Default::default()
	}
}

/// Read half a window at a time as fast as one arrives each round trip, until it grows no more.
fn read_fast(window: &mut Window, receive: &ReceiveWindow, now: &mut Instant, read: &mut u64) {
	loop {
		*read += window.size().div_ceil(2);
		*now = now.saturating_add(RTT / 2);
		assert!(window.due(*read));
		if window.grow(receive, Some(RTT), *now, *read).is_none() {
			return;
		}
	}
}

/// However many tunnels grow, and however far, what they may hold together stays within half of
/// the connection's window, and one that ends leaves its share to the rest.
#[test]
fn windows_share_half_the_connection() {
	let receive = receive(1 << 20, 1 << 20);
	let (pool, mut now) = (Arc::<Pool>::default(), Instant::now());
	let mut windows: Vec<(Window, u64)> = (0..64)
		.map(|_| (Window::new(&receive, &pool, &tunnels(64), now).unwrap(), 0))
		.collect();
	assert_eq!(windows.iter().map(|(window, _)| window.size()).sum::<u64>(), 1 << 18);
	for (window, read) in &mut windows {
		read_fast(window, &receive, &mut now, read);
	}
	let sizes: Vec<u64> = windows.iter().map(|(window, _)| window.size()).collect();
	assert!(sizes.iter().sum::<u64>() <= 1 << 19, "{sizes:?}");
	assert_eq!(sizes[0], 1 << 17, "the first takes half of what the rest may grow by");

	drop(windows);
	let mut window = Window::new(&receive, &pool, &tunnels(64), now).unwrap();
	read_fast(&mut window, &receive, &mut now, &mut 0);
	assert_eq!(window.size(), 1 << 17, "as if alone");
}

/// Only a window that holds its sender back grows, never past the stream's own limit.
#[test]
fn a_slow_reader_keeps_its_window() {
	let (pool, start) = (Arc::<Pool>::default(), Instant::now());
	let wide = receive(1 << 20, 1 << 13);
	let mut window = Window::new(&wide, &pool, &tunnels(256), start).unwrap();
	assert_eq!(window.size(), 1 << 10);
	assert!(!window.due(511));
	assert!(window.due(512));
	// Half a window took more than two round trips.
	let mut now = start.saturating_add(RTT * 2 + Duration::from_millis(1));
	assert_eq!(window.grow(&wide, Some(RTT), now, 512), None);
	assert_eq!(window.grow(&wide, None, now, 1024), None, "no round trip is known");
	let mut read = 1024;
	read_fast(&mut window, &wide, &mut now, &mut read);
	assert_eq!(window.size(), 1 << 13);

	assert!(Window::new(&receive(0, 1 << 13), &pool, &tunnels(256), start).is_none());
	let tiny = Window::new(&receive(4, 1 << 13), &pool, &tunnels(256), start).unwrap();
	assert_eq!(tiny.size(), 1, "never none, which would stop the stream for good");
}
