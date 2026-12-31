//! Incoming streams: their handles, leases, and errors.

use std::{
	io,
	pin::Pin,
	task::{Context, Poll, ready},
};

use bytes::{Buf, BufMut, Bytes};
use kuic::connection::Error as ConnectionError;
use thiserror::Error;
use tokio::io::ReadBuf;

use crate::quic::driver::{
	VarInt,
	connection::{ConnectionRef, State},
	mutex::MutexGuard,
	stream,
};

/// A stream that can only be used to receive data
///
/// Dropped before its end, it is [`stop()`](Self::stop)ped with code 0.
///
/// # Cancellation
///
/// A `read` method is said to be *cancel-safe* when dropping its future before the future becomes
/// ready cannot lead to loss of stream data. This is true of methods which succeed immediately when
/// any progress is made, and is not true of methods which might need to perform multiple reads
/// internally before succeeding. Each `read` method documents whether it is cancel-safe.
///
/// # Common issues
///
/// ## Data never received on a locally-opened stream
///
/// Peers are not notified of streams until they or a later-numbered stream are used to send
/// data. If a bidirectional stream is locally opened but never used to send, then the peer may
/// never see it. Application protocols should always arrange for the endpoint which will first
/// transmit on a stream to be the endpoint responsible for opening it.
///
/// ## Data never received on a remotely-opened stream
///
/// Verify that the stream you are receiving is the same one that the server is sending on, e.g. by
/// logging the [`id`] of each. Streams are always accepted in the same order as they are created,
/// i.e. ascending order by [`stream::Id`]. For example, even if a sender first transmits on
/// bidirectional stream 1, the first stream yielded by [`Connection::accept_bi`] on the receiver
/// will be bidirectional stream 0.
///
/// [`id`]: Stream::id
/// [`Connection::accept_bi`]: crate::quic::driver::connection::Connection::accept_bi
#[derive(Debug)]
pub struct Stream {
	reader: Reader,
	/// Holds the waiter of an [`AsyncRead`](tokio::io::AsyncRead) read across polls
	park: kio::Park,
}

/// The state a [`Stream`]'s reads borrow, apart from its park
#[derive(Debug)]
struct Reader {
	conn: ConnectionRef,
	id: stream::Id,
	end: End,
	/// The code a drop before the end stops with
	drop_stop: VarInt,
}

/// How far a [`Reader`] got, which kuic forgets once it frees the stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
	Reading,
	/// Every byte up to the finish was read
	Finished,
	/// The peer reset the stream with this code, after the bytes it still delivered
	Reset(VarInt),
}

impl Stream {
	pub(crate) fn new(conn: ConnectionRef, id: stream::Id) -> Self {
		Self {
			reader: Reader {
				conn,
				id,
				end: End::Reading,
				drop_stop: VarInt::from_u32(0),
			},
			park: kio::Park::default(),
		}
	}

	/// Read data contiguously from the stream into `buf`, advancing it
	///
	/// Waits for some data, then reads as much as has arrived and `buf` can take. Yields the
	/// number of bytes read, or `None` if the stream was finished. A stream evicted to free a
	/// stuck connection window returns [`Error::Evicted`].
	///
	/// This operation is cancel-safe.
	pub async fn read(&mut self, buf: &mut impl BufMut) -> Result<Option<usize>, Error> {
		kio::wait(|waiter| self.reader.poll_read_buf(waiter, buf)).await
	}

	/// Poll a read without retaining the destination buffer.
	pub(crate) fn poll_read_buf(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut impl BufMut,
	) -> Poll<Result<Option<usize>, Error>> {
		self.reader.poll_read_buf(waiter, buf)
	}

	/// Fill `buf` with data from the stream
	///
	/// Fails with [`Error::FinishedEarly`] if the stream ends first. This operation is *not*
	/// cancel-safe.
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

	/// Read the next segment of data, at most `max` bytes
	///
	/// Yields a slice of the lease buffer without an additional copy, or `None` at EOF.
	/// A stream evicted to free a stuck connection window returns [`Error::Evicted`].
	/// Segment boundaries do not correspond to peer writes, and hence cannot be used as framing.
	///
	/// This operation is cancel-safe.
	pub async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>, Error> {
		kio::wait(|waiter| {
			let mut lease = ready!(self.poll_lease(waiter, 1))?;
			let chunk = lease
				.has_remaining()
				.then(|| lease.copy_to_bytes(max.min(lease.chunk().len())));
			lease.release();
			Poll::Ready(Ok(chunk))
		})
		.await
	}

	/// Read all remaining data
	///
	/// Fails with [`Error::TooLong`] on reading more than `limit` bytes, discarding all data
	/// read. `limit` bounds the returned buffer.
	///
	/// This operation is *not* cancel-safe.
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
		let inner = kio::wait(|waiter| self.reader.poll_take(waiter, want)).await?;
		Ok(Lease {
			reader: &mut self.reader,
			inner,
		})
	}

	/// Lease the stream's unreleased bytes once at least `want` have arrived in order, or the
	/// stream ended.
	///
	/// The lease owns the bytes and holds no lock, but they keep their connection flow control
	/// credit until read through the lease as a [`Buf`] and then [`Lease::release`]d; bytes not
	/// read are leased again next time. Stream credit returns as bytes are read through a lease,
	/// so a reader that stops reading holds at most its stream window of unread bytes, and one
	/// waiting for a message larger than the window gets room for the message.
	///
	/// When the peer has spent the connection window and no reader can make progress, the
	/// stream ranked lowest by [`Self::set_priority`] is evicted: its buffered bytes and their
	/// credit are discarded and its next lease fails with [`Error::Evicted`]. Bytes it took
	/// keep their credit until the stream is stopped. Nothing is evicted while the leased and
	/// unread bytes of every stream stay below the connection receive window, nor while a lease
	/// is out.
	pub fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Lease<'_>, Error>> {
		self.reader.poll_lease(waiter, want)
	}

	/// Rank this stream for eviction: when the connection window is stuck, the stream with the
	/// lowest priority goes first, and the newest of those that tie.
	pub fn set_priority(&mut self, priority: i64) {
		let mut conn = self.reader.conn.state.lock();
		conn.inner.recv_stream(self.reader.id).set_priority(priority);
	}

	/// Let the peer send at most `window` bytes past what the reader took, returning the
	/// connection credit the stream may hold. See `kuic`'s `RecvStream::set_window`.
	pub fn set_window(&mut self, window: u64) -> u64 {
		let mut conn = self.reader.conn.state.lock();
		conn.inner.recv_stream(self.reader.id).set_window(window)
	}

	/// Stop accepting data
	///
	/// Discards unread data and notifies the peer to stop transmitting.
	pub fn stop(mut self, error_code: VarInt) {
		self.reader.drop_stop = error_code;
	}

	/// The identity of this stream
	pub fn id(&self) -> stream::Id {
		self.reader.id
	}

	/// Stop with `code`, instead of code 0, if dropped before the end
	pub(crate) fn set_drop_stop(&mut self, code: VarInt) {
		self.reader.drop_stop = code;
	}

	/// Completes when the stream has been reset by the peer or otherwise closed
	///
	/// Yields `Some` with the reset error code as soon as the peer's reset arrives, discarding
	/// nothing: bytes the reset still delivers stay readable, and reads reach the reset after
	/// them. Yields `None` when the stream was
	/// [`finish()`](crate::quic::driver::send::Stream::finish)ed by the peer and all data has
	/// been read, after which it is no longer meaningful for the stream to be reset. Fails with
	/// [`Error::Evicted`] once the stream was evicted to free a stuck receive window, until it is
	/// stopped.
	///
	/// This operation is cancel-safe.
	pub async fn received_reset(&mut self) -> Result<Option<VarInt>, Error> {
		kio::wait(|waiter| self.poll_received_reset(waiter)).await
	}

	/// Poll form of [`Self::received_reset`]. It takes no bytes, so a lease in progress is
	/// left as it was.
	pub(crate) fn poll_received_reset(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		self.reader.poll_received_reset(waiter)
	}

	/// The code of the peer's reset once a read reached it, else `None`.
	pub(crate) fn reset_code(&self) -> Option<VarInt> {
		match self.reader.end {
			End::Reset(code) => Some(code),
			End::Reading | End::Finished => None,
		}
	}

	/// Whether a read reached the stream's end, which returned its stream credit to the peer.
	pub(crate) fn is_ended(&self) -> bool {
		self.reader.end != End::Reading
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
				let mut conn = self.reader.conn.state.lock();
				ready!(conn.inner.poll_closed(waiter));
				Poll::Ready(Err(Error::Connection(conn.lost())))
			}
			Err(err) => Poll::Ready(Err(err)),
		}
	}
}

impl Reader {
	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Lease<'_>, Error>> {
		let inner = ready!(self.poll_take(waiter, want))?;
		Poll::Ready(Ok(Lease { reader: self, inner }))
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
		let mut conn = self.conn.state.lock();
		// kuic wakes the driver for any credit the lease returned.
		let err = match ready!(conn.inner.recv_stream(self.id).poll_lease(waiter, want)) {
			Ok(lease) => return Poll::Ready(Ok(Some(lease))),
			Err(err) => err,
		};
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		Poll::Ready(Err(match err {
			kuic::recv::Error::Evicted => Error::Evicted,
			kuic::recv::Error::TooLarge => Error::TooLarge,
			// The read reached the reset, which freed the stream.
			kuic::recv::Error::Reset(code) => {
				self.end = End::Reset(code);
				Error::Reset(code)
			}
			// A smaller read still takes the bytes left before the reset.
			kuic::recv::Error::Truncated(code) => Error::Reset(code),
			err => lost(conn, err),
		}))
	}

	fn poll_read_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl BufMut) -> Poll<Result<Option<usize>, Error>> {
		if !buf.has_remaining_mut() {
			return Poll::Ready(Ok(Some(0)));
		}
		let mut lease = ready!(self.poll_lease(waiter, 1))?;
		let n = lease.remaining().min(buf.remaining_mut());
		buf.put((&mut lease).take(n));
		lease.release();
		Poll::Ready(Ok((n > 0).then_some(n)))
	}

	fn poll_received_reset(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		if self.end == End::Finished {
			return Poll::Ready(Ok(None));
		}
		if let End::Reset(code) = self.end {
			return Poll::Ready(Ok(Some(code)));
		}
		let mut conn = self.conn.state.lock();
		Poll::Ready(
			// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
			match ready!(conn.inner.recv_stream(self.id).poll_received_reset(waiter)) {
				Ok(code) => Ok(Some(code)),
				// Evicted, so its bytes are gone: nothing frees the window until it is stopped.
				Err(kuic::recv::Error::Evicted) => Err(Error::Evicted),
				Err(kuic::recv::Error::ConnectionLost) => Err(Error::Connection(conn.lost())),
				Err(_) => Ok(None),
			},
		)
	}
}

/// The connection's loss, which is the only other way a held receive stream fails.
fn lost(conn: MutexGuard<'_, State>, err: kuic::recv::Error) -> Error {
	let closed = conn.error();
	// Panicking under the lock would poison it for every handle.
	drop(conn);
	match closed {
		Some(closed) => Error::Connection(closed),
		None => panic!("a held receive stream failed to read: {err:?}"),
	}
}

/// Unreleased bytes of a [`Stream`] from [`Stream::poll_lease`], read as a [`Buf`]
///
/// It owns the bytes, so the connection carries on while it is held. Hand it back with
/// [`Self::release`] to return the credit of the bytes read; dropping it keeps their credit,
/// as for a message read only in part. Either way the bytes not read are leased again next
/// time.
#[derive(Debug)]
pub struct Lease<'a> {
	reader: &'a mut Reader,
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
		let mut conn = self.reader.conn.state.lock();
		conn.inner.recv_stream(self.reader.id).release(lease);
		if finished {
			self.reader.end = End::Finished;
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
		if let Some(lease) = self.inner.take()
			&& let Some(mut conn) = self.reader.conn.state.lock_for_drop()
		{
			conn.inner.recv_stream(self.reader.id).restore(lease);
		}
	}
}

impl tokio::io::AsyncRead for Stream {
	fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		let mut unfilled = buf.initialize_unfilled();
		let read = ready!(
			this.park
				.poll(cx, |waiter| this.reader.poll_read_buf(waiter, &mut unfilled))
		)?;
		buf.advance(read.unwrap_or(0));
		Poll::Ready(Ok(()))
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		let reader = &self.reader;
		let Some(mut conn) = reader.conn.state.lock_for_drop() else {
			return;
		};
		if reader.end != End::Reading {
			return;
		}

		// Frees the unread data, on a lost connection too. Fails harmlessly once the stream is gone.
		let _ = conn.inner.recv_stream(reader.id).stop(reader.drop_stop);
	}
}

/// Errors from reading or leasing a stream
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The peer abandoned transmitting data on this stream
	///
	/// Carries an application-defined error code. A lease that wanted more than the bytes left before the reset fails with this too, and a smaller one still takes them.
	#[error("stream reset by peer: error {0}")]
	Reset(VarInt),
	/// The connection window was stuck and this stream was discarded to free it
	///
	/// See [`Stream::poll_lease`]. The peer hears of it once the stream is stopped, so call
	/// [`Stream::stop`] with your own code: dropping the stream sends code 0.
	#[error("evicted")]
	Evicted,
	/// The stream finished before [`Stream::read_exact`] filled its buffer, after this many bytes
	#[error("stream finished early ({0} bytes read)")]
	FinishedEarly(usize),
	/// The stream is longer than [`Stream::read_to_end`]'s limit
	#[error("stream too long")]
	TooLong,
	/// A lease wanted more than the connection receive window can hold
	#[error("want exceeds the receive window")]
	TooLarge,
	/// The connection was lost
	#[error("connection lost: {0}")]
	Connection(#[from] ConnectionError),
}

impl From<Error> for io::Error {
	fn from(x: Error) -> Self {
		let kind = match x {
			Error::Reset(_) | Error::Evicted => io::ErrorKind::ConnectionReset,
			Error::FinishedEarly(_) => io::ErrorKind::UnexpectedEof,
			Error::TooLong | Error::TooLarge => io::ErrorKind::InvalidInput,
			Error::Connection(_) => io::ErrorKind::NotConnected,
		};
		Self::new(kind, x)
	}
}
