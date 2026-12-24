//! The bounded buffer between two hops of a tunnel, or between a hop and the application.
//!
//! It behaves as a transport stream does: a full buffer blocks the writer, a finish leaves
//! what is buffered to read, and a reset or stop drops it and hands its code across.

use std::{
	collections::VecDeque,
	task::{Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};

use super::Error;
use crate::{link::ResetCode, transport::poll};

/// Chunks shorter than this are copied together, so what a pipe holds never costs many times
/// the bytes in it, however finely the peer cuts them.
const SMALL: usize = 1024;

#[derive(Clone, Copy)]
enum End {
	Finished,
	Reset(u32),
	Stopped(u32),
	/// Neither side ended it, so the writer sees a stop and the reader a reset.
	Cut(u32),
}

#[derive(Default)]
struct Buffer {
	chunks: VecDeque<Bytes>,
	/// Small chunks written since the last of `chunks`.
	tail: BytesMut,
	/// The bytes in both.
	held: usize,
	end: Option<End>,
}

impl Buffer {
	fn push(&mut self, chunk: Bytes) {
		self.held += chunk.len();
		if chunk.len() < SMALL {
			self.tail.extend_from_slice(&chunk);
			if self.tail.len() < SMALL {
				return;
			}
		}
		if !self.tail.is_empty() {
			self.chunks.push_back(self.tail.split().freeze());
		}
		if chunk.len() >= SMALL {
			self.chunks.push_back(chunk);
		}
	}

	fn pop(&mut self, max: usize) -> Option<Bytes> {
		let chunk = match self.chunks.front_mut() {
			Some(front) if front.len() > max => front.split_to(max),
			Some(_) => self.chunks.pop_front()?,
			None if self.tail.is_empty() => return None,
			None => {
				let len = self.tail.len().min(max);
				self.tail.split_to(len).freeze()
			}
		};
		self.held -= chunk.len();
		Some(chunk)
	}

	/// End with a code, unless it already ended. A finish stands once everything was read.
	fn abort(&mut self, end: End) {
		let over = match self.end {
			None => false,
			Some(End::Finished) => self.held == 0,
			Some(End::Reset(_) | End::Stopped(_) | End::Cut(_)) => true,
		};
		if !over {
			self.end = Some(end);
			self.chunks.clear();
			self.tail = BytesMut::new();
			self.held = 0;
		}
	}
}

/// Two ends of one direction, holding about `limit` bytes between them.
pub(super) fn pipe(limit: usize) -> (SendStream, RecvStream) {
	let buffer = kio::Shared::new(Buffer::default());
	let send = SendStream {
		buffer: buffer.clone(),
		limit,
		done: false,
	};
	(send, poll::Buffered::new(Chunks { buffer, stopped: false }))
}

/// The bytes one end sends into a tunnel.
///
/// A write waits once the hops ahead are full, so the far end sets the pace. Dropping it before
/// [`finish`](poll::SendStream::finish) resets the stream.
pub struct SendStream {
	buffer: kio::Shared<Buffer>,
	limit: usize,
	/// This side finished or reset it.
	done: bool,
}

impl std::fmt::Debug for SendStream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SendStream").finish_non_exhaustive()
	}
}

impl SendStream {
	pub(super) fn cutter(&self) -> Cutter {
		Cutter(self.buffer.clone())
	}
}

/// Ends a pipe for both of its ends.
pub(super) struct Cutter(kio::Shared<Buffer>);

impl Cutter {
	pub fn cut(&self, code: ResetCode) {
		self.0.lock().abort(End::Cut(code.0));
	}
}

impl poll::SendStream for SendStream {
	type Error = Error;
	type Group = poll::Ungrouped;
	/// The next hop takes the bytes, and says nothing of the far end.
	type Offset = ();

	fn offset(&self) {}

	fn poll_write(&mut self, waiter: &kio::Waiter, mut buf: &[u8]) -> Poll<Result<usize, Error>> {
		self.poll_write_buf(waiter, &mut buf)
	}

	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Error>> {
		if self.done {
			return Poll::Ready(Err(Error::Closed));
		}
		if !buf.has_remaining() {
			return Poll::Ready(Ok(0));
		}
		let limit = self.limit.max(1);
		let mut buffer = ready!(self.buffer.poll(waiter, |buffer| {
			match buffer.end.is_some() || buffer.held < limit {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		if let Some(End::Stopped(code) | End::Cut(code)) = buffer.end {
			return Poll::Ready(Err(Error::Stopped(ResetCode(code))));
		}
		let mut written = 0;
		while buffer.held < limit && buf.has_remaining() {
			let size = buf.chunk().len().min(limit - buffer.held);
			buffer.push(buf.copy_to_bytes(size));
			written += size;
		}
		Poll::Ready(Ok(written))
	}

	/// Ignored: the pipe carries one stream.
	fn set_priority(&mut self, _: i64) {}

	fn set_group(&mut self, group: &poll::Ungrouped) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Error> {
		if std::mem::replace(&mut self.done, true) {
			return Err(Error::Closed);
		}
		let mut buffer = self.buffer.lock();
		if let Some(End::Stopped(code) | End::Cut(code)) = buffer.end {
			return Err(Error::Stopped(ResetCode(code)));
		}
		buffer.end = Some(End::Finished);
		Ok(())
	}

	fn reset(&mut self, code: u32) {
		self.done = true;
		self.buffer.lock().abort(End::Reset(code));
	}

	fn reset_at(&mut self, _: &(), code: u32) {
		self.reset(code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let ended = |buffer: &Buffer| match buffer.end {
			Some(End::Finished) => buffer.held == 0,
			Some(End::Reset(_) | End::Stopped(_) | End::Cut(_)) => true,
			None => false,
		};
		let buffer = ready!(self.buffer.poll(waiter, |buffer| match ended(buffer) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(match buffer.end {
			Some(End::Stopped(code) | End::Cut(code)) => Err(Error::Stopped(ResetCode(code))),
			_ => Ok(()),
		})
	}
}

impl Drop for SendStream {
	fn drop(&mut self) {
		if !self.done {
			poll::SendStream::reset(self, 0);
		}
	}
}

/// The bytes one end receives from a tunnel. Dropping it before the end stops the stream.
pub type RecvStream = poll::Buffered<Chunks>;

/// The plain reads of a [`RecvStream`].
pub struct Chunks {
	buffer: kio::Shared<Buffer>,
	stopped: bool,
}

impl std::fmt::Debug for Chunks {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Chunks").finish_non_exhaustive()
	}
}

impl poll::Chunks for Chunks {
	type Error = Error;

	fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
		if self.stopped {
			return Poll::Ready(Err(Error::Closed));
		}
		if max == 0 {
			return Poll::Ready(Ok(Some(Bytes::new())));
		}
		let mut buffer = ready!(self.buffer.poll(waiter, |buffer| {
			match buffer.held > 0 || buffer.end.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		if let Some(chunk) = buffer.pop(max) {
			return Poll::Ready(Ok(Some(chunk)));
		}
		Poll::Ready(match buffer.end {
			Some(End::Reset(code) | End::Cut(code)) => Err(Error::Reset(ResetCode(code))),
			Some(End::Stopped(_)) => Err(Error::Closed),
			Some(End::Finished) | None => Ok(None),
		})
	}

	fn stop(&mut self, code: u32) {
		if !std::mem::replace(&mut self.stopped, true) {
			self.buffer.lock().abort(End::Stopped(code));
		}
	}

	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		if self.stopped {
			return Poll::Ready(Error::Closed);
		}
		let buffer = ready!(self.buffer.poll(waiter, |buffer| match buffer.end {
			Some(End::Reset(_) | End::Cut(_)) => Poll::Ready(()),
			_ => Poll::Pending,
		}));
		Poll::Ready(match buffer.end {
			Some(End::Reset(code) | End::Cut(code)) => Error::Reset(ResetCode(code)),
			_ => Error::Closed,
		})
	}
}

impl Drop for Chunks {
	fn drop(&mut self) {
		poll::Chunks::stop(self, 0);
	}
}
