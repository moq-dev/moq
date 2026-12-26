//! The bounded buffer between two hops of a tunnel, or between a hop and the application.
//!
//! It behaves as a transport stream does: a full buffer blocks the writer, a finish leaves
//! what is buffered to read, and a reset or stop drops it and hands its code across.

use std::{
	collections::VecDeque,
	task::{Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};

use super::{Error, switch::Load};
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

/// Bytes in order, small chunks copied together.
#[derive(Default)]
struct Store {
	chunks: VecDeque<Bytes>,
	/// Small chunks written since the last of `chunks`.
	tail: BytesMut,
	/// The bytes in both.
	held: usize,
}

impl Store {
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
}

/// What was read already, kept in case another reader has to start over.
#[derive(Default)]
struct Kept {
	read: Store,
	/// The reader stopped, which the writer hears of only once nobody else may read.
	stopped: Option<u32>,
}

#[derive(Default)]
struct Buffer {
	unread: Store,
	/// While a [`Replay`] may still rewind it.
	kept: Option<Kept>,
	/// Counts the readers it was rewound for. Only the last one may stop it.
	reader: u64,
	/// Until it ends.
	load: Option<Load>,
	end: Option<End>,
}

impl Buffer {
	fn pop(&mut self, max: usize) -> Option<Bytes> {
		let chunk = self.unread.pop(max)?;
		if let Some(kept) = &mut self.kept {
			kept.read.push(chunk.clone());
		}
		Some(chunk)
	}

	/// Keep what was read no longer, which leaves the reader it has the last.
	fn release(&mut self) {
		if let Some(Kept {
			stopped: Some(code), ..
		}) = self.kept.take()
		{
			self.abort(End::Stopped(code));
		}
	}

	fn set_load(&mut self, load: Load) {
		if self.end.is_none() {
			self.load = Some(load);
		}
	}

	fn finish(&mut self, end: End) {
		self.end = Some(end);
		self.load = None;
	}

	/// End with a code, unless it already ended. A finish stands once everything was read.
	fn abort(&mut self, end: End) {
		let over = match self.end {
			None => false,
			Some(End::Finished) => self.unread.held == 0,
			Some(End::Reset(_) | End::Stopped(_) | End::Cut(_)) => true,
		};
		if !over {
			self.finish(end);
			self.unread = Store::default();
			self.kept = None;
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
	let chunks = Chunks {
		buffer,
		reader: 0,
		stopped: false,
	};
	(send, poll::Buffered::new(chunks))
}

/// Keeps what is read of a pipe, so that another reader can have it all again. Dropping it leaves
/// the pipe to the reader it has.
///
/// What it keeps counts against the pipe's limit. Once the writer needs the room, it is let go.
pub(super) struct Replay(kio::Shared<Buffer>);

impl Replay {
	/// The pipe from its start for a new reader, unless some of it is gone or the writer gave up.
	/// The old reader has no more say in it.
	pub fn rewind(&self) -> Option<RecvStream> {
		let mut buffer = self.0.lock();
		let mut again = buffer.kept.take()?.read;
		while let Some(chunk) = buffer.unread.pop(usize::MAX) {
			again.push(chunk);
		}
		buffer.unread = again;
		buffer.kept = Some(Kept::default());
		buffer.reader += 1;
		Some(poll::Buffered::new(Chunks {
			buffer: self.0.clone(),
			reader: buffer.reader,
			stopped: false,
		}))
	}

	/// Count the bytes as on their way under `load`, as [`SendStream::set_load`] does.
	pub fn set_load(&self, load: Load) {
		self.0.lock().set_load(load);
	}
}

impl Drop for Replay {
	fn drop(&mut self) {
		self.0.lock().release();
	}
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

	/// Keep what is read from here on for another reader.
	pub(super) fn replay(&self) -> Replay {
		self.buffer.lock().kept = Some(Kept::default());
		Replay(self.buffer.clone())
	}

	/// Count the bytes as on their way under `load`, until they end.
	pub(super) fn set_load(&self, load: Load) {
		self.buffer.lock().set_load(load);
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
			match buffer.end.is_some() || buffer.unread.held < limit {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		let kept = buffer.kept.as_ref().map_or(0, |kept| kept.read.held);
		if kept > 0 && buffer.unread.held.saturating_add(buf.remaining()) > limit.saturating_sub(kept) {
			buffer.release();
		}
		if let Some(End::Stopped(code) | End::Cut(code)) = buffer.end {
			return Poll::Ready(Err(Error::Stopped(ResetCode(code))));
		}
		let mut written = 0;
		while buffer.unread.held < limit && buf.has_remaining() {
			let size = buf.chunk().len().min(limit - buffer.unread.held);
			buffer.unread.push(buf.copy_to_bytes(size));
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
		buffer.finish(End::Finished);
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
			Some(End::Finished) => buffer.unread.held == 0,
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
	/// Which of the pipe's readers it is.
	reader: u64,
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
			match buffer.unread.held > 0 || buffer.end.is_some() {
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
		if std::mem::replace(&mut self.stopped, true) {
			return;
		}
		let mut buffer = self.buffer.lock();
		if buffer.reader != self.reader {
			return;
		}
		match &mut buffer.kept {
			// Someone else may read it yet.
			Some(kept) => kept.stopped = Some(code),
			None => buffer.abort(End::Stopped(code)),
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
