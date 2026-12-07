//! Incoming WebTransport streams and their error type, generic over the underlying QUIC driver.

use std::future::Future;
use std::task::{Poll, ready};

use bytes::{BufMut, Bytes};

use super::Close;

/// Driver-side QUIC receive stream wrapped by [`Stream`].
pub trait DriverStream: Sized + 'static {
	/// Driver-level receive error.
	type Error: Clone;
	/// Zero-copy receive lease holding flow-control credit until released.
	type Lease<'a>: moq_net::transport::poll::Lease
	where
		Self: 'a;

	/// Return the underlying QUIC stream ID.
	fn id(&self) -> kuic::stream::Id;

	/// Lease the stream's unreleased bytes.
	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>>;

	/// Poll for a peer reset without reading payload bytes.
	fn poll_received_reset(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>>;

	/// Poll until the stream finishes, is reset, or its connection closes.
	fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>>;

	/// Poll for bytes into `buf`.
	fn poll_read_buf(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut impl BufMut,
	) -> Poll<Result<Option<usize>, Self::Error>>;

	/// Read some bytes into `buf`.
	fn read(&mut self, buf: &mut impl BufMut) -> impl Future<Output = Result<Option<usize>, Self::Error>>;

	/// Fill `buf` completely or fail with early finish.
	fn read_exact(&mut self, buf: &mut [u8]) -> impl Future<Output = Result<(), Self::Error>>;

	/// Read a chunk of up to `max` bytes.
	fn read_chunk(&mut self, max: usize) -> impl Future<Output = Result<Option<Bytes>, Self::Error>>;

	/// Read until the end of the stream or `limit`.
	fn read_to_end(&mut self, limit: usize) -> impl Future<Output = Result<Vec<u8>, Self::Error>>;

	/// Wait until the stream is reset or ends.
	fn received_reset(&mut self) -> impl Future<Output = Result<Option<kuic::VarInt>, Self::Error>>;

	/// Rank this stream for eviction.
	fn set_priority(&mut self, priority: i64);

	/// Cap the receive window and return the connection credit this stream may hold.
	fn set_window(&mut self, window: u64) -> u64;

	/// Stop receiving and send `STOP_SENDING` with `code`.
	fn stop(self, code: kuic::VarInt);

	/// Choose the `STOP_SENDING` code sent if this stream is dropped unfinished.
	fn set_drop_stop(&mut self, code: kuic::VarInt);

	/// Extract the raw QUIC reset code if `err` is a peer reset.
	fn as_reset(err: &Self::Error) -> Option<kuic::VarInt>;

	/// Construct a driver reset error for `code`.
	fn reset_error(code: kuic::VarInt) -> Self::Error;
}

/// Incoming WebTransport stream translating stream codes and session closure over driver `D`.
///
/// Dropping it before the end stops it with code 0, or `WT_SESSION_GONE` once the session closed.
#[derive(Debug)]
pub struct Stream<D: DriverStream, C: Close> {
	/// Taken when `moq-net` stops through its mutable poll trait.
	inner: Option<D>,
	close: C,
	id: kuic::stream::Id,
}

impl<D: DriverStream, C: Close> Stream<D, C>
where
	D::Error: Into<Error<C::Error>>,
{
	/// Wrap an incoming driver stream with its session's close state.
	pub fn new(stream: D, close: C) -> Self {
		Self {
			id: stream.id(),
			inner: Some(stream),
			close,
		}
	}

	/// Borrow the underlying driver stream mutably while it has not been stopped.
	pub fn inner_mut(&mut self) -> Option<&mut D> {
		self.inner.as_mut()
	}

	fn inner(&mut self) -> Result<&mut D, Error<C::Error>> {
		self.inner.as_mut().ok_or(Error::ClosedStream)
	}

	/// Lease the stream's unreleased bytes.
	pub fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<D::Lease<'_>, Error<C::Error>>> {
		let close = &self.close;
		match &mut self.inner {
			Some(inner) => match inner.poll_lease(waiter, want) {
				Poll::Ready(Ok(lease)) => Poll::Ready(Ok(lease)),
				Poll::Ready(Err(e)) => poll_error::<D, C>(close, waiter, e).map(Err),
				Poll::Pending => Poll::Pending,
			},
			None => Poll::Ready(Err(Error::ClosedStream)),
		}
	}

	/// Poll until the peer resets the stream, the receiver evicts it, or the session closes,
	/// without reading it; pending for good once every byte was read.
	pub fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error<C::Error>> {
		let close = &self.close;
		let Some(inner) = &mut self.inner else {
			return Poll::Ready(Error::ClosedStream);
		};
		match ready!(inner.poll_received_reset(waiter)) {
			Ok(None) => Poll::Pending,
			Ok(Some(code)) => poll_error::<D, C>(close, waiter, D::reset_error(code)),
			Err(err) => poll_error::<D, C>(close, waiter, err),
		}
	}

	/// Rank this stream for eviction.
	pub fn set_priority(&mut self, priority: i64) {
		if let Some(inner) = &mut self.inner {
			inner.set_priority(priority);
		}
	}

	/// Let the peer send at most `window` bytes past what the reader took, returning the
	/// connection credit the stream may hold, none once stopped.
	pub fn set_window(&mut self, window: u64) -> u64 {
		self.inner.as_mut().map_or(0, |inner| inner.set_window(window))
	}

	/// Stop receiving through `&mut self` (used by `moq-net`'s poll trait). Does nothing once
	/// stopped.
	pub fn stop_mut(&mut self, code: u32) {
		if let Some(inner) = self.inner.take() {
			inner.stop(self.close.encode_stream_code(code));
		}
	}

	/// Stop receiving and tell the peer why.
	pub fn stop(mut self, code: u32) {
		self.stop_mut(code);
	}

	/// Resolves once the stream ends after its bytes are read, the peer resets it, or the session
	/// closes.
	#[kio::wrapper]
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error<C::Error>>> {
		let close = &self.close;
		let Some(inner) = &mut self.inner else {
			return Poll::Ready(Ok(()));
		};
		match ready!(inner.poll_closed(waiter)) {
			Ok(None) => Poll::Ready(Ok(())),
			Ok(Some(code)) => poll_error::<D, C>(close, waiter, D::reset_error(code)).map(Err),
			Err(err) => poll_error::<D, C>(close, waiter, err).map(Err),
		}
	}

	/// Poll for some bytes without retaining the destination buffer.
	pub fn poll_read(
		&mut self,
		waiter: &kio::Waiter,
		mut buf: &mut [u8],
	) -> Poll<Result<Option<usize>, Error<C::Error>>> {
		let Some(inner) = &mut self.inner else {
			return Poll::Ready(Err(Error::ClosedStream));
		};
		match ready!(inner.poll_read_buf(waiter, &mut buf)) {
			Ok(n) => Poll::Ready(Ok(n)),
			Err(err) => poll_error::<D, C>(&self.close, waiter, err).map(Err),
		}
	}

	/// Read some data into `buf` and return the amount read.
	pub async fn read(&mut self, buf: &mut impl BufMut) -> Result<Option<usize>, Error<C::Error>> {
		match self.inner()?.read(buf).await {
			Ok(res) => Ok(res),
			Err(e) => Err(error::<D, C>(&self.close, e).await),
		}
	}

	/// Fill the entire buffer with data.
	pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), Error<C::Error>> {
		match self.inner()?.read_exact(buf).await {
			Ok(res) => Ok(res),
			Err(e) => Err(error::<D, C>(&self.close, e).await),
		}
	}

	/// Read a chunk of data from the stream.
	pub async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>, Error<C::Error>> {
		match self.inner()?.read_chunk(max).await {
			Ok(res) => Ok(res),
			Err(e) => Err(error::<D, C>(&self.close, e).await),
		}
	}

	/// Read until the end of the stream or the limit is hit.
	pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, Error<C::Error>> {
		match self.inner()?.read_to_end(limit).await {
			Ok(res) => Ok(res),
			Err(e) => Err(error::<D, C>(&self.close, e).await),
		}
	}

	/// Block until the stream has been reset and return the error code.
	pub async fn received_reset(&mut self) -> Result<Option<u32>, Error<C::Error>> {
		let Some(inner) = &mut self.inner else {
			return Ok(None);
		};
		match inner.received_reset().await {
			Ok(None) => Ok(None),
			Ok(Some(code)) => match error::<D, C>(&self.close, D::reset_error(code)).await {
				Error::Reset(code) => Ok(Some(code)),
				err => Err(err),
			},
			Err(err) => Err(error::<D, C>(&self.close, err).await),
		}
	}

	/// Return the underlying QUIC stream ID.
	pub fn id(&self) -> kuic::stream::Id {
		self.id
	}
}

/// Decode the peer's reset code, and report a session error, or a reset for a session that is
/// gone, as the session's close reason, pending until that reason is known.
fn poll_error<D: DriverStream, C: Close>(close: &C, waiter: &kio::Waiter, e: D::Error) -> Poll<Error<C::Error>>
where
	D::Error: Into<Error<C::Error>>,
{
	Poll::Ready(match D::as_reset(&e) {
		Some(code) => match close.decode_stream_code(code) {
			Some(code) => Error::Reset(code),
			None => match close.poll_session_gone(waiter, code) {
				Some(err) => return err.map(Error::Session),
				None => Error::InvalidReset(code),
			},
		},
		None => match e.into() {
			Error::Session(e) => Error::Session(close.map_error(e)),
			e => e,
		},
	})
}

/// [`poll_error`] as a future.
async fn error<D: DriverStream, C: Close>(close: &C, e: D::Error) -> Error<C::Error>
where
	D::Error: Into<Error<C::Error>>,
{
	kio::wait(|waiter| poll_error::<D, C>(close, waiter, e.clone())).await
}

impl<D: DriverStream, C: Close> Drop for Stream<D, C> {
	fn drop(&mut self) {
		// Chosen at drop, since the session may have closed since the stream opened. The driver's
		// raw 0 is outside the HTTP/3 range, so a WebTransport peer can't decode it.
		if let Some(inner) = &mut self.inner {
			inner.set_drop_stop(self.close.encode_stream_code(0));
		}
	}
}

impl<D: DriverStream, C: Close> moq_net::transport::poll::RecvStream for Stream<D, C>
where
	D::Error: Into<Error<C::Error>>,
{
	type Error = Error<C::Error>;
	type Lease<'a>
		= D::Lease<'a>
	where
		Self: 'a;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>> {
		Self::poll_lease(self, waiter, want)
	}
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
	fn set_window(&mut self, window: u64) -> Option<u64> {
		Some(Self::set_window(self, window))
	}
	fn stop(&mut self, code: u32) {
		Self::stop_mut(self, code);
	}
	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		Self::poll_reset(self, waiter)
	}
}

/// An error when reading from a WebTransport receive stream, parameterized by session error `S`.
#[derive(Clone, thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error<S> {
	/// The session carrying the stream failed.
	#[error("session error: {0}")]
	Session(#[from] S),

	/// The peer reset this stream with its application code.
	#[error("RESET_STREAM: {0}")]
	Reset(u32),

	/// The peer reset the stream with a code outside the WebTransport registry.
	#[error("invalid RESET_STREAM: {0}")]
	InvalidReset(kuic::VarInt),

	/// The stream was already stopped.
	#[error("stream already closed")]
	ClosedStream,

	/// The connection's receive window was stuck and this stream was discarded to free it.
	#[error("evicted")]
	Evicted,

	/// The stream finished before `read_exact` filled its buffer, after this many bytes.
	#[error("finished early")]
	FinishedEarly(usize),

	/// The stream is longer than `read_to_end`'s limit.
	#[error("too long")]
	TooLong,

	/// A lease wanted more than the connection receive window can hold.
	#[error("want exceeds the receive window")]
	TooLarge,
}

impl<S: moq_net::transport::Error> moq_net::transport::Error for Error<S> {
	fn close_kind(&self) -> moq_net::transport::CloseKind {
		match self {
			Self::Evicted => moq_net::transport::CloseKind::Evicted,
			Self::Session(e) => e.close_kind(),
			_ => moq_net::transport::CloseKind::Transport,
		}
	}

	fn session_error(&self) -> Option<(u32, String)> {
		if let Error::Session(e) = self {
			return e.session_error();
		}
		None
	}

	fn stream_error(&self) -> Option<u32> {
		match self {
			Error::Reset(code) => Some(*code),
			_ => None,
		}
	}
}
