use super::poll::{Buffered, Chunks, Lease as _, RecvStream as _};
use bytes::{Buf, Bytes};
use std::collections::VecDeque;
use std::task::{Context, Poll};

#[derive(Debug, thiserror::Error)]
#[error("test")]
struct TestError;

impl super::Error for TestError {
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}
}

/// Hands back one queued chunk per poll, then blocks, or finishes once told to.
#[derive(Default)]
struct Queue {
	chunks: VecDeque<&'static [u8]>,
	fin: bool,
	stopped: Option<u32>,
}

impl Chunks for Queue {
	type Error = TestError;
	fn poll_read_chunk(&mut self, _: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		match self.chunks.pop_front() {
			Some(chunk) => {
				let n = chunk.len().min(max);
				if n < chunk.len() {
					self.chunks.push_front(&chunk[n..]);
				}
				Poll::Ready(Ok(Some(Bytes::from_static(&chunk[..n]))))
			}
			None if self.fin => Poll::Ready(Ok(None)),
			None => Poll::Pending,
		}
	}
	fn stop(&mut self, code: u32) {
		self.stopped = Some(code);
	}
}

fn buffered(chunks: &[&'static [u8]], fin: bool) -> Buffered<Queue> {
	Buffered::new(Queue {
		chunks: chunks.iter().copied().collect(),
		fin,
		stopped: None,
	})
}

/// A lease waits for `want` across chunks, and dropping it keeps every unread byte for the next.
#[test]
fn lease_waits_for_want_and_drop_keeps_unread() {
	let waiter = kio::Waiter::noop();
	let mut stream = buffered(&[b"ab", b"cd"], false);

	{
		let Poll::Ready(Ok(lease)) = stream.poll_lease(&waiter, 3) else {
			panic!("both chunks were ready")
		};
		assert_eq!(lease.remaining(), 4);
		assert_eq!(lease.chunk(), b"ab");
		assert_eq!(lease.chunks().collect::<Vec<_>>(), [b"ab", b"cd"]);
	}

	assert!(stream.poll_lease(&waiter, 5).is_pending(), "nothing more arrived");
	let Poll::Ready(Ok(lease)) = stream.poll_lease(&waiter, 1) else {
		panic!("the dropped lease's bytes are still there")
	};
	let mut lease = lease;
	assert_eq!(lease.remaining(), 4);
	lease.advance(3);
	lease.release();

	let Poll::Ready(Ok(lease)) = stream.poll_lease(&waiter, 0) else {
		panic!("want 0 never waits")
	};
	assert_eq!(lease.chunk(), b"d");
	assert!(!lease.is_fin());
}

/// Bytes within a chunk are handed out without a copy, bytes across chunks are joined, and a
/// finished stream leases what is left with its FIN.
#[test]
fn copy_to_bytes_and_fin_ends_short() {
	let waiter = kio::Waiter::noop();
	let mut stream = buffered(&[b"abc", b"de"], true);

	let Poll::Ready(Ok(mut lease)) = stream.poll_lease(&waiter, 10) else {
		panic!("a finished stream leases short")
	};
	assert!(lease.is_fin());
	assert_eq!(lease.copy_to_bytes(2), Bytes::from_static(b"ab"));
	assert_eq!(
		lease.copy_to_bytes(2),
		Bytes::from_static(b"cd"),
		"joined across chunks"
	);
	assert_eq!(lease.remaining(), 1);
	lease.release();

	assert_eq!(
		stream.read_chunk(10).now_or_never_ready(),
		Some(Bytes::from_static(b"e"))
	);
	assert_eq!(stream.read_chunk(10).now_or_never_ready(), None);
	assert_eq!(stream.read_chunk(0).now_or_never_ready(), Some(Bytes::new()));
}

/// A large chunk the transport hands over whole reaches the reader as that same
/// allocation, so a frame from the memory transport is never copied.
#[test]
fn a_large_chunk_is_leased_whole() {
	static FRAME: [u8; 1 << 20] = [7; 1 << 20];
	let waiter = kio::Waiter::noop();
	let mut stream = buffered(&[&FRAME], true);

	let Poll::Ready(Ok(mut lease)) = stream.poll_lease(&waiter, 1) else {
		panic!("the chunk was ready")
	};
	let chunk = lease.copy_to_bytes(FRAME.len());
	assert_eq!(chunk.len(), FRAME.len());
	assert_eq!(chunk.as_ptr(), FRAME.as_ptr(), "the chunk was not copied");
}

/// Stopping discards what was buffered and stops the transport.
#[test]
fn stop_discards_the_buffer() {
	let waiter = kio::Waiter::noop();
	let mut stream = buffered(&[b"abc"], false);
	assert!(stream.poll_lease(&waiter, 1).is_ready());
	stream.stop(7);
	assert_eq!(stream.get_ref().stopped, Some(7));
	assert!(stream.poll_lease(&waiter, 1).is_pending());
}

trait NowOrNever {
	fn now_or_never_ready(self) -> Option<Bytes>;
}

impl<F: Future<Output = Result<Option<Bytes>, TestError>>> NowOrNever for F {
	fn now_or_never_ready(self) -> Option<Bytes> {
		let mut cx = Context::from_waker(std::task::Waker::noop());
		match std::pin::pin!(self).poll(&mut cx) {
			Poll::Ready(res) => res.unwrap(),
			Poll::Pending => panic!("pending"),
		}
	}
}
