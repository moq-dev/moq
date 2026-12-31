//! Incoming streams: their handles, leases, and errors.
//!
//! A read comes straight out of kuic's reassembly buffer, which wakes the driver's transmit
//! wait itself when a read owes the peer credit, and the handles wait through kuic's poll
//! forms, which wake them.

use std::task::{Poll, ready};

use bytes::{Buf, BufMut, Bytes};

use super::Shared;
use crate::quic::{Error as ConnectionError, VarInt, stream};

/// A stream that can only be used to receive data.
///
/// Dropped before its end, it is [`stop()`](Self::stop)ped with code 0.
pub struct Stream {
	shared: Shared,
	id: stream::Id,
	end: End,
	/// The code a drop before the end stops with
	drop_stop: VarInt,
}

/// How far a [`Stream`] got, which kuic forgets once it frees the stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
	Reading,
	/// Every byte up to the finish was read
	Finished,
	/// The peer reset the stream with this code, after the bytes it still delivered
	Reset(VarInt),
}

impl Stream {
	pub(crate) fn new(shared: Shared, id: stream::Id) -> Self {
		shared.hold();
		Self {
			shared,
			id,
			end: End::Reading,
			drop_stop: VarInt::from_u32(0),
		}
	}

	/// Read data contiguously from the stream into `buf`, advancing it.
	///
	/// Waits for some data, then reads as much as has arrived and `buf` can take. Yields the
	/// number of bytes read, or `None` if the stream was finished. A stream evicted to free a
	/// stuck connection window returns [`Error::Evicted`].
	///
	/// Cancel-safe.
	pub async fn read(&mut self, buf: &mut impl BufMut) -> Result<Option<usize>, Error> {
		kio::wait(|waiter| self.poll_read_buf(waiter, buf)).await
	}

	/// [`Self::read`], as a poll.
	pub(crate) fn poll_read_buf(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut impl BufMut,
	) -> Poll<Result<Option<usize>, Error>> {
		if !buf.has_remaining_mut() {
			return Poll::Ready(Ok(Some(0)));
		}
		let mut lease = ready!(self.poll_lease(waiter, 1))?;
		let n = lease.remaining().min(buf.remaining_mut());
		buf.put((&mut lease).take(n));
		lease.release();
		Poll::Ready(Ok((n > 0).then_some(n)))
	}

	/// Fill `buf` with data from the stream.
	///
	/// Fails with [`Error::FinishedEarly`] if the stream ends first. Not cancel-safe.
	pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), Error> {
		let len = buf.len();
		let mut rest = &mut buf[..];
		while !rest.is_empty() {
			if self.read(&mut rest).await?.is_none() {
				return Err(Error::FinishedEarly(len - rest.len()));
			}
		}
		Ok(())
	}

	/// Read the next segment of data, at most `max` bytes.
	///
	/// Yields a slice of the lease buffer without an additional copy, or `None` at EOF.
	/// A stream evicted to free a stuck connection window returns [`Error::Evicted`].
	/// Segment boundaries do not correspond to peer writes, and hence cannot be used as framing.
	///
	/// Cancel-safe.
	#[kio::wrapper]
	pub fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
		let mut lease = ready!(self.poll_lease(waiter, 1))?;
		let chunk = lease
			.has_remaining()
			.then(|| lease.copy_to_bytes(max.min(lease.chunk().len())));
		lease.release();
		Poll::Ready(Ok(chunk))
	}

	/// Read all remaining data.
	///
	/// Fails with [`Error::TooLong`] on reading more than `limit` bytes, discarding all data
	/// read. `limit` bounds the returned buffer.
	///
	/// Not cancel-safe.
	pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, Error> {
		let mut read = Vec::new();
		while let Some(chunk) = self.read_chunk(usize::MAX).await? {
			if chunk.len() > limit - read.len() {
				return Err(Error::TooLong);
			}
			read.extend_from_slice(&chunk);
		}
		Ok(read)
	}

	/// Lease the stream's unreleased bytes once at least `want` have arrived in order, or the
	/// stream ended. See [`Self::poll_lease()`].
	pub async fn lease(&mut self, want: usize) -> Result<Lease<'_>, Error> {
		let inner = kio::wait(|waiter| self.poll_take(waiter, want)).await?;
		Ok(Lease { stream: self, inner })
	}

	/// Lease the stream's unreleased bytes once at least `want` have arrived in order, or the
	/// stream ended.
	///
	/// The lease owns the bytes and borrows no connection state, but they keep their connection
	/// flow control credit until read through the lease as a [`Buf`] and then
	/// [`Lease::release`]d; bytes not read are leased again next time. Stream credit still
	/// advances, so a stream window smaller than a message keeps the message flowing.
	///
	/// When the peer has spent the connection window and no reader can make progress, the
	/// stream ranked lowest by [`Self::set_priority`] is evicted: its buffered bytes and their
	/// credit are discarded and its next lease fails with [`Error::Evicted`]. Bytes it took
	/// keep their credit until the stream is stopped. Nothing is evicted while the leased and
	/// unread bytes of every stream stay below the connection receive window, nor while a lease
	/// is out.
	pub fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Lease<'_>, Error>> {
		let inner = ready!(self.poll_take(waiter, want))?;
		Poll::Ready(Ok(Lease { stream: self, inner }))
	}

	/// Take the connection's lease, which [`Lease`] wraps once this returns: the borrow of `self`
	/// it holds cannot start inside a poll that may return `Pending`.
	fn poll_take(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Option<kuic::recv::Lease>, Error>> {
		if self.end == End::Finished {
			return Poll::Ready(Ok(None));
		}
		// kuic freed the stream once a read reached its reset.
		if let End::Reset(code) = self.end {
			return Poll::Ready(Err(Error::Reset(code)));
		}
		let result = self
			.shared
			.conn
			.borrow_mut()
			.recv_stream(self.id)
			.poll_lease(waiter, want);
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		let err = match ready!(result) {
			Ok(lease) => return Poll::Ready(Ok(Some(lease))),
			Err(kuic::recv::Error::Evicted) => Error::Evicted,
			Err(kuic::recv::Error::TooLarge) => Error::TooLarge,
			// The read reached the reset, which freed the stream.
			Err(kuic::recv::Error::Reset(code)) => {
				self.end = End::Reset(code);
				Error::Reset(code)
			}
			// A smaller read still takes the bytes left before the reset.
			Err(kuic::recv::Error::Truncated(code)) => Error::Reset(code),
			Err(err) => self.lost(err),
		};
		Poll::Ready(Err(err))
	}

	/// Rank this stream for eviction: when the connection window is stuck, the stream with the
	/// lowest priority goes first, and the newest of those that tie.
	pub fn set_priority(&mut self, priority: i64) {
		self.shared
			.conn
			.borrow_mut()
			.recv_stream(self.id)
			.set_priority(priority);
	}

	/// Let the peer send at most `window` bytes past what the reader took, returning the
	/// connection credit the stream may hold. See `kuic`'s `RecvStream::set_window`.
	pub fn set_window(&mut self, window: u64) -> u64 {
		self.shared.conn.borrow_mut().recv_stream(self.id).set_window(window)
	}

	/// Stop accepting data.
	///
	/// Discards unread data and notifies the peer to stop transmitting.
	pub fn stop(mut self, error_code: VarInt) {
		self.drop_stop = error_code;
	}

	/// The identity of this stream.
	pub fn id(&self) -> stream::Id {
		self.id
	}

	/// Stop with `code`, instead of code 0, if dropped before the end.
	pub(crate) fn set_drop_stop(&mut self, code: VarInt) {
		self.drop_stop = code;
	}

	/// Resolves once the stream has been reset by the peer or otherwise closed.
	///
	/// Yields `Some` with the reset error code as soon as the peer's reset arrives, discarding
	/// nothing: bytes the reset still delivers stay readable, and reads reach the reset after
	/// them. Yields `None` once every byte the peer finished it with has been read, after which
	/// it is no longer meaningful for the stream to be reset. Fails with [`Error::Evicted`] once
	/// the stream was evicted to free a stuck receive window, until it is stopped. It takes no
	/// bytes, so a lease in progress is left as it was.
	///
	/// Cancel-safe.
	#[kio::wrapper]
	pub fn poll_received_reset(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		if self.end == End::Finished {
			return Poll::Ready(Ok(None));
		}
		if let End::Reset(code) = self.end {
			return Poll::Ready(Ok(Some(code)));
		}
		let reset = self
			.shared
			.conn
			.borrow_mut()
			.recv_stream(self.id)
			.poll_received_reset(waiter);
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		match ready!(reset) {
			Ok(code) => Poll::Ready(Ok(Some(code))),
			// Evicted, so its bytes are gone: nothing frees the window until it is stopped.
			Err(kuic::recv::Error::Evicted) => Poll::Ready(Err(Error::Evicted)),
			Err(kuic::recv::Error::ConnectionLost) => Poll::Ready(Err(Error::Connection(self.shared.lost()))),
			Err(_) => Poll::Ready(Ok(None)),
		}
	}

	/// The code of the peer's reset once a read reached it, else `None`.
	pub(crate) fn reset_code(&self) -> Option<VarInt> {
		match self.end {
			End::Reset(code) => Some(code),
			End::Reading | End::Finished => None,
		}
	}

	/// Whether a read reached the stream's end, which returned its stream credit to the peer.
	pub(crate) fn is_ended(&self) -> bool {
		self.end != End::Reading
	}

	/// Resolves once every byte up to the stream's end was read: `None` at a finish, including
	/// an empty stream's, or `Some` with the reset's code once the bytes it still delivers were.
	///
	/// It takes no bytes, so it stays pending while the reader has bytes left to take; taking them
	/// is up to the caller, through this handle, which polls this again. Meanwhile it fails once
	/// the connection is lost or the stream evicted.
	pub(crate) fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		let lease = match ready!(self.poll_lease(waiter, 1)) {
			Ok(lease) => lease,
			// Nothing was left before the reset, so the read reached it.
			Err(Error::Reset(code)) => return Poll::Ready(Ok(Some(code))),
			Err(err) => return Poll::Ready(Err(err)),
		};
		// Only a finish hands out an empty lease.
		if !lease.has_remaining() {
			lease.release();
			return Poll::Ready(Ok(None));
		}
		drop(lease);
		// Only the connection's loss or an eviction ends the stream without a read: a reset keeps
		// the leased bytes, so reads through this handle still reach it. Before a reset, this
		// registers for all three; after one, for the loss alone.
		match ready!(self.poll_received_reset(waiter)) {
			Ok(None) => Poll::Pending,
			Ok(Some(_)) => {
				ready!(self.shared.conn.borrow_mut().poll_closed(waiter));
				Poll::Ready(Err(Error::Connection(self.shared.lost())))
			}
			Err(err) => Poll::Ready(Err(err)),
		}
	}

	/// The connection's loss, which is the only other way a held receive stream fails.
	fn lost(&self, err: kuic::recv::Error) -> Error {
		match self.shared.closed() {
			Some(closed) => Error::Connection(closed),
			None => panic!("a held receive stream failed to read: {err:?}"),
		}
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		if self.end == End::Reading {
			// Frees the unread data, on a lost connection too. Fails harmlessly once the stream is gone.
			let _ = self.shared.conn.borrow_mut().recv_stream(self.id).stop(self.drop_stop);
		}
		self.shared.release();
	}
}

impl std::fmt::Debug for Stream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Stream").field("id", &self.id).finish()
	}
}

/// Unreleased bytes of a [`Stream`] from [`Stream::poll_lease`], read as a [`Buf`].
///
/// It owns the bytes, so the connection carries on while it is held. Hand it back with
/// [`Self::release`] to return the credit of the bytes read; dropping it keeps their credit,
/// as for a message read only in part. Either way the bytes not read are leased again next
/// time.
pub struct Lease<'a> {
	stream: &'a mut Stream,
	/// Taken only to hand it back.
	inner: Option<kuic::recv::Lease>,
}

impl Lease<'_> {
	/// Whether the peer finished the stream right after the leased bytes.
	pub fn is_fin(&self) -> bool {
		self.inner.as_ref().is_none_or(kuic::recv::Lease::is_fin)
	}

	/// The bytes not yet read, in order, one contiguous chunk at a time.
	pub fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.inner.iter().flat_map(kuic::recv::Lease::chunks)
	}

	/// Let the peer send at most `window` bytes past what the reader took, applied as the lease
	/// is handed back, in the same step as its credit returns. See `kuic`'s
	/// `recv::Lease::set_window`.
	pub fn set_window(&mut self, window: u64) {
		if let Some(lease) = &mut self.inner {
			lease.set_window(window)
		}
	}

	/// Return the credit of every byte read so far, by this lease or an earlier one.
	pub fn release(mut self) {
		let Some(lease) = self.inner.take() else { return };
		let finished = lease.is_fin() && !lease.has_remaining();
		let stream = &*self.stream;
		stream.shared.conn.borrow_mut().recv_stream(stream.id).release(lease);
		if finished {
			self.stream.end = End::Finished;
		}
	}
}

/// Reading moves past bytes for good, but they keep their credit until [`Lease::release`].
impl Buf for Lease<'_> {
	fn remaining(&self) -> usize {
		self.inner.as_ref().map_or(0, Buf::remaining)
	}

	fn chunk(&self) -> &[u8] {
		self.inner.as_ref().map_or(&[], Buf::chunk)
	}

	fn advance(&mut self, n: usize) {
		if let Some(lease) = &mut self.inner {
			lease.advance(n)
		} else {
			assert_eq!(n, 0);
		}
	}

	fn copy_to_bytes(&mut self, n: usize) -> Bytes {
		if let Some(lease) = &mut self.inner {
			lease.copy_to_bytes(n)
		} else {
			assert_eq!(n, 0);
			Bytes::new()
		}
	}
}

impl Drop for Lease<'_> {
	fn drop(&mut self) {
		if let Some(lease) = self.inner.take() {
			let stream = &*self.stream;
			stream.shared.conn.borrow_mut().recv_stream(stream.id).restore(lease);
		}
	}
}

impl std::fmt::Debug for Lease<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Lease")
			.field("stream", &self.stream.id)
			.finish_non_exhaustive()
	}
}

/// Errors from reading or leasing a stream.
#[derive(Debug, thiserror::Error, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The peer abandoned transmitting data on this stream, with its application error code.
	///
	/// A lease that wanted more than the bytes left before the reset fails with this too, and a smaller one still takes them.
	#[error("stream reset by peer: error {0}")]
	Reset(VarInt),
	/// The connection window was stuck and this stream was discarded to free it.
	///
	/// See [`Stream::poll_lease`]. The peer hears of it once the stream is stopped, so call
	/// [`Stream::stop`] with your own code: dropping the stream sends code 0.
	#[error("evicted")]
	Evicted,
	/// The stream finished before [`Stream::read_exact`] filled its buffer, after this many bytes.
	#[error("stream finished early ({0} bytes read)")]
	FinishedEarly(usize),
	/// The stream is longer than [`Stream::read_to_end`]'s limit.
	#[error("stream too long")]
	TooLong,
	/// A lease wanted more than the connection receive window can hold.
	#[error("want exceeds the receive window")]
	TooLarge,
	/// The connection was lost.
	#[error("connection lost: {0}")]
	Connection(#[from] ConnectionError),
}

impl From<Error> for std::io::Error {
	fn from(x: Error) -> Self {
		let kind = match x {
			Error::Reset(_) | Error::Evicted => std::io::ErrorKind::ConnectionReset,
			Error::FinishedEarly(_) => std::io::ErrorKind::UnexpectedEof,
			Error::TooLong | Error::TooLarge => std::io::ErrorKind::InvalidInput,
			Error::Connection(_) => std::io::ErrorKind::NotConnected,
		};
		Self::new(kind, x)
	}
}

/// Preserve a stream failure when a connection-level operation, such as framing, reports it.
impl From<Error> for ConnectionError {
	fn from(err: Error) -> Self {
		match err {
			Error::Reset(code) => Self::Reset(code.into_inner()),
			Error::Evicted => Self::Evicted,
			Error::TooLarge => Self::TooLarge,
			Error::Connection(err) => err,
			err => Self::Quic(err.to_string()),
		}
	}
}
