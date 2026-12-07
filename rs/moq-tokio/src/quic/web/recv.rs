//! Incoming WebTransport streams, their leases, and errors.

use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
};

use bytes::{BufMut, Bytes};
use kuic_sock::web::recv as shared;

use crate::quic::driver::recv;
use crate::quic::web::CloseReason;

/// An error when reading from [`crate::quic::web::recv::Stream`]. Similar to [`crate::quic::driver::recv::Error`].
pub type Error = shared::Error<super::Error>;

/// The driver's receive lease, which retains flow-control credit until released.
pub use crate::quic::driver::recv::Lease;

/// A stream that can be used to receive bytes. See [`crate::quic::driver::recv::Stream`].
///
/// Dropping it before the end stops it with code 0, or WT_SESSION_GONE once the session closed.
#[derive(Debug)]
pub struct Stream(shared::Stream<recv::Stream, Arc<CloseReason>>);

impl Stream {
	pub(crate) fn new(stream: recv::Stream, close: Arc<CloseReason>) -> Self {
		Self(shared::Stream::new(stream, close))
	}

	/// Lease the stream's unreleased bytes. See [`recv::Stream::poll_lease`].
	pub fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<recv::Lease<'_>, Error>> {
		self.0.poll_lease(waiter, want)
	}

	/// Poll until the peer resets the stream, the receiver evicts it, or the session closes,
	/// without reading it; pending for good once every byte was read. See
	/// [`recv::Stream::received_reset`].
	pub fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		self.0.poll_reset(waiter)
	}

	/// Rank this stream for eviction. See [`recv::Stream::set_priority`].
	pub fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}

	/// Let the peer send at most `window` bytes past what the reader took, returning the
	/// connection credit the stream may hold, none once stopped. See
	/// [`recv::Stream::set_window`].
	pub fn set_window(&mut self, window: u64) -> u64 {
		self.0.set_window(window)
	}

	/// Stop receiving and tell the peer why.
	pub fn stop(self, code: u32) {
		self.0.stop(code);
	}

	/// Resolves once the stream ends after its bytes are read, the peer resets it, or the session closes.
	#[kio::wrapper]
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.0.poll_closed(waiter)
	}

	/// Poll for some bytes without retaining the destination buffer.
	pub fn poll_read(&mut self, waiter: &kio::Waiter, buf: &mut [u8]) -> Poll<Result<Option<usize>, Error>> {
		self.0.poll_read(waiter, buf)
	}

	/// Read some data into `buf` and return the amount read. See [`recv::Stream::read`].
	pub async fn read(&mut self, buf: &mut impl BufMut) -> Result<Option<usize>, Error> {
		self.0.read(buf).await
	}

	/// Fill the entire buffer with data. See [`recv::Stream::read_exact`].
	pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), Error> {
		self.0.read_exact(buf).await
	}

	/// Read a chunk of data from the stream. See [`recv::Stream::read_chunk`].
	pub async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>, Error> {
		self.0.read_chunk(max).await
	}

	/// Read until the end of the stream or the limit is hit. See [`recv::Stream::read_to_end`].
	pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, Error> {
		self.0.read_to_end(limit).await
	}

	/// Block until the stream has been reset and return the error code. See
	/// [`recv::Stream::received_reset`].
	///
	/// Returns the stream's reset code, or fails with its session error or
	/// [`Error::Evicted`] once the receiver evicted it to free a stuck window.
	pub async fn received_reset(&mut self) -> Result<Option<u32>, Error> {
		self.0.received_reset().await
	}

	/// Return the underlying QUIC stream ID.
	///
	/// > **Warning**
	/// >
	/// > WebTransport sessions share the QUIC connection with HTTP/3 and potentially other
	/// > sessions.
	/// > The [crate::quic::driver::stream::Id::index] might not increment by 1 like expected when using raw QUIC.
	/// > This is why the Javascript WebTransport API does not expose the Stream ID.
	pub fn id(&self) -> crate::quic::driver::stream::Id {
		self.0.id()
	}
}

impl tokio::io::AsyncRead for Stream {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut tokio::io::ReadBuf) -> Poll<io::Result<()>> {
		match self.0.inner_mut() {
			Some(inner) => Pin::new(inner).poll_read(cx, buf),
			None => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
		}
	}
}

impl moq_net::transport::poll::RecvStream for Stream {
	type Error = Error;
	type Lease<'a> = recv::Lease<'a>;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>> {
		self.0.poll_lease(waiter, want)
	}
	fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}
	fn set_window(&mut self, window: u64) -> Option<u64> {
		Some(self.0.set_window(window))
	}
	fn stop(&mut self, code: u32) {
		self.0.stop_mut(code);
	}
	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		self.0.poll_reset(waiter)
	}
}

impl shared::DriverStream for recv::Stream {
	type Error = recv::Error;
	type Lease<'a> = recv::Lease<'a>;

	fn id(&self) -> kuic::stream::Id {
		Self::id(self)
	}
	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>> {
		Self::poll_lease(self, waiter, want)
	}
	fn poll_received_reset(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>> {
		Self::poll_received_reset(self, waiter)
	}
	fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>> {
		Self::poll_closed(self, waiter)
	}
	fn poll_read_buf(
		&mut self,
		waiter: &kio::Waiter,
		buf: &mut impl BufMut,
	) -> Poll<Result<Option<usize>, Self::Error>> {
		Self::poll_read_buf(self, waiter, buf)
	}
	fn read(&mut self, buf: &mut impl BufMut) -> impl std::future::Future<Output = Result<Option<usize>, Self::Error>> {
		Self::read(self, buf)
	}
	fn read_exact(&mut self, buf: &mut [u8]) -> impl std::future::Future<Output = Result<(), Self::Error>> {
		Self::read_exact(self, buf)
	}
	fn read_chunk(&mut self, max: usize) -> impl std::future::Future<Output = Result<Option<Bytes>, Self::Error>> {
		Self::read_chunk(self, max)
	}
	fn read_to_end(&mut self, limit: usize) -> impl std::future::Future<Output = Result<Vec<u8>, Self::Error>> {
		Self::read_to_end(self, limit)
	}
	fn received_reset(&mut self) -> impl std::future::Future<Output = Result<Option<kuic::VarInt>, Self::Error>> {
		Self::received_reset(self)
	}
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
	fn set_window(&mut self, window: u64) -> u64 {
		Self::set_window(self, window)
	}
	fn stop(self, code: kuic::VarInt) {
		Self::stop(self, code);
	}
	fn set_drop_stop(&mut self, code: kuic::VarInt) {
		Self::set_drop_stop(self, code);
	}
	fn as_reset(err: &Self::Error) -> Option<kuic::VarInt> {
		match err {
			recv::Error::Reset(code) => Some(*code),
			_ => None,
		}
	}
	fn reset_error(code: kuic::VarInt) -> Self::Error {
		recv::Error::Reset(code)
	}
}

impl moq_net::transport::poll::Lease for recv::Lease<'_> {
	fn is_fin(&self) -> bool {
		Self::is_fin(self)
	}
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		Self::chunks(self)
	}
	fn release(self) {
		Self::release(self);
	}
	fn set_window(&mut self, window: u64) {
		Self::set_window(self, window);
	}
}

impl From<crate::quic::driver::recv::Error> for Error {
	fn from(value: crate::quic::driver::recv::Error) -> Self {
		use crate::quic::driver::recv::Error as DriverError;
		match value {
			DriverError::Reset(code) => match web_transport_proto::error_from_http3(code.into_inner()) {
				Some(code) => Error::Reset(code),
				None => Error::InvalidReset(code),
			},
			DriverError::Connection(e) => Error::Session(e.into()),
			DriverError::Evicted => Error::Evicted,
			DriverError::FinishedEarly(n) => Error::FinishedEarly(n),
			DriverError::TooLong => Error::TooLong,
			DriverError::TooLarge => Error::TooLarge,
		}
	}
}
