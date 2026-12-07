//! Outgoing WebTransport streams, their finish handles, and errors.

use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
};

use bytes::{Buf, Bytes};
use futures::FutureExt;
use kuic_sock::web::send as shared;

use crate::quic::driver::send;
use crate::quic::web::CloseReason;

/// An error when writing to [`crate::quic::web::send::Stream`]. Similar to [`crate::quic::driver::send::Error`].
pub type Error = shared::Error<super::Error>;

/// The driver's send groups and scheduling options.
pub use crate::quic::driver::send::{Group, Options};

/// A stream that can be used to send bytes. See [`crate::quic::driver::send::Stream`].
///
/// A stream this side opened writes its WebTransport header ahead of its first data, so opening
/// one waits only for the peer's stream credit. Dropping it before [`finish`](Self::finish)
/// resets it with code 0, or WT_SESSION_GONE once the session closed, still delivering the header
/// once written.
///
/// This wrapper is mainly needed for error codes, which is unfortunate.
/// WebTransport uses u32 error codes and they're mapped in a reserved HTTP/3 error space.
#[derive(Debug)]
pub struct Stream {
	inner: shared::Stream<send::Stream, Arc<CloseReason>>,
	/// Holds the waiter of an [`AsyncWrite`](tokio::io::AsyncWrite) write across polls.
	park: kio::Park,
}

impl Stream {
	/// Wrap `stream`, writing `header` ahead of its data: a WebTransport stream this side
	/// opened, or empty for one without a header.
	pub(crate) fn new(stream: send::Stream, close: Arc<CloseReason>, header: Bytes) -> Self {
		Self {
			inner: shared::Stream::new(stream, close, header),
			park: Default::default(),
		}
	}

	/// Resolves once all data was acknowledged, the peer stopped the stream (with its code), or the
	/// session closed.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error>> {
		self.inner.poll_closed(waiter)
	}

	/// Finish sending, retaining a handle to acknowledgements and peer cancellation.
	///
	/// A stream whose WebTransport header never fit is reset instead, and the handle fails
	/// with [`Error::Unsent`].
	pub fn finish(self) -> Finished {
		Finished(self.inner.finish())
	}

	/// Reset the stream while still delivering its WebTransport header.
	pub fn reset(self, code: u32) {
		self.inner.reset(code);
	}

	/// Reset the stream while still delivering its WebTransport header and the data before
	/// `offset`. See [`send::Stream::reset_at`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(self, offset: send::Offset, code: u32) {
		self.inner.reset_at(offset, code);
	}

	/// Write from `buf`, returning the size written. See [`send::Stream::write`].
	pub async fn write(&mut self, buf: &mut impl Buf) -> Result<usize, Error> {
		self.inner.write(buf).await
	}

	/// Write all of `buf` to the stream. See [`send::Stream::write_all`].
	pub async fn write_all(&mut self, buf: impl Buf) -> Result<(), Error> {
		self.inner.write_all(buf).await
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped.
	pub fn set_priority(&mut self, priority: i64) {
		self.inner.set_priority(priority);
	}

	/// The stream's priority. See [`send::Stream::priority`].
	pub fn priority(&self) -> i64 {
		self.inner.priority()
	}

	/// Move the stream into a send group, or with `None` back out. See [`send::Stream::set_group`].
	pub fn set_group(&mut self, group: Option<&send::Group>) {
		self.inner.set_group(group);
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
		self.inner.id()
	}
}

impl tokio::io::AsyncWrite for Stream {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, mut buf: &[u8]) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		let waiter = this.park.hold(cx).clone();
		this.inner.poll_write_buf(&waiter, &mut buf).map_err(|err| match err {
			Error::ClosedStream => io::ErrorKind::BrokenPipe.into(),
			err => io::Error::other(err),
		})
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
		// Already finished or reset, so there is nothing left to shut.
		Poll::Ready(self.inner.finish_mut().map_err(io::Error::other))
	}
}

impl moq_net::transport::poll::SendStream for Stream {
	type Error = Error;
	type Group = send::Group;
	type Offset = send::Offset;

	fn offset(&self) -> send::Offset {
		self.inner.offset()
	}
	fn poll_acked(&self, waiter: &kio::Waiter, offset: &send::Offset) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_acked(waiter, offset)
	}
	fn poll_write(&mut self, waiter: &kio::Waiter, mut buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.inner.poll_write_buf(waiter, &mut buf)
	}
	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		self.inner.poll_write_buf(waiter, buf)
	}
	fn set_priority(&mut self, priority: i64) {
		self.inner.set_priority(priority);
	}
	fn set_group(&mut self, group: &Self::Group) {
		self.inner.set_group(Some(group));
	}
	fn finish(&mut self) -> Result<(), Self::Error> {
		self.inner.finish_mut()
	}
	fn reset(&mut self, code: u32) {
		self.inner.reset_mut(None, code);
	}
	fn reset_at(&mut self, offset: &send::Offset, code: u32) {
		self.inner.reset_mut(Some(*offset), code);
	}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		moq_net::transport::poll::SendStream::poll_closed(&self.inner, waiter)
	}
}

impl moq_net::transport::poll::SendGroup for send::Group {
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
}

impl shared::DriverStream for send::Stream {
	type Error = send::Error;
	type Finished = send::Finished;
	type Group = send::Group;
	type Offset = send::Offset;

	fn id(&self) -> kuic::stream::Id {
		Self::id(self)
	}
	fn offset(&self) -> Self::Offset {
		Self::offset(self)
	}
	fn acked_len(&self) -> u64 {
		Self::acked_len(self)
	}
	fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Self::Error>> {
		Self::poll_write_buf(self, waiter, buf)
	}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>> {
		Self::poll_closed(self, waiter)
	}
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Self::Offset) -> Poll<Result<(), Self::Error>> {
		Self::poll_acked(self, waiter, offset)
	}
	fn finish(self) -> Self::Finished {
		Self::finish(self)
	}
	fn reset_and_settle(
		self,
		at: Option<Self::Offset>,
		code: kuic::VarInt,
	) -> Result<Option<kuic::VarInt>, Self::Error> {
		// The driver task can process a STOP_SENDING at any moment. The reset settles, under the
		// connection lock, whether the peer's stop came first, and only a `closed` future taken
		// before the reset can still read that once the stream is consumed. The reset, or the
		// lost connection that made it fail, settles it at once.
		let stopped = self.closed();
		match at {
			Some(at) => self.reset_at(at, code),
			None => self.reset(code),
		}
		stopped.now_or_never().expect("a reset settles its close future")
	}
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
	fn priority(&self) -> i64 {
		Self::priority(self)
	}
	fn set_group(&mut self, group: Option<&Self::Group>) {
		Self::set_group(self, group);
	}
	fn set_drop_reset(&mut self, header: Option<Self::Offset>, code: kuic::VarInt) {
		Self::set_drop_reset(self, header, code);
	}
	fn as_stopped(err: &Self::Error) -> Option<kuic::VarInt> {
		match err {
			send::Error::Stopped(code) => Some(*code),
			_ => None,
		}
	}
	fn stopped_error(code: kuic::VarInt) -> Self::Error {
		send::Error::Stopped(code)
	}
}

impl shared::DriverFinished for send::Finished {
	type Error = send::Error;
	type Group = send::Group;
	type Offset = send::Offset;

	fn offset(&self) -> Self::Offset {
		Self::offset(self)
	}
	fn acked_len(&self) -> u64 {
		Self::acked_len(self)
	}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>> {
		Self::poll_closed(self, waiter)
	}
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Self::Offset) -> Poll<Result<(), Self::Error>> {
		Self::poll_acked(self, waiter, offset)
	}
	fn reset_and_settle(
		self,
		at: Option<Self::Offset>,
		code: kuic::VarInt,
	) -> Result<Option<kuic::VarInt>, Self::Error> {
		let stopped = self.closed();
		match at {
			Some(at) => self.reset_at(at, code),
			None => self.reset(code),
		}
		stopped.now_or_never().expect("a reset settles its close future")
	}
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
	fn priority(&self) -> i64 {
		Self::priority(self)
	}
	fn set_group(&mut self, group: Option<&Self::Group>) {
		Self::set_group(self, group);
	}
}

/// A finished stream whose data keeps transmitting until acknowledged or stopped.
#[derive(Debug)]
pub struct Finished(shared::Finished<send::Stream, Arc<CloseReason>>);

impl Finished {
	/// Resolves once the peer acknowledges or stops the stream (with its code), or the session closes.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error>> {
		self.0.poll_closed(waiter)
	}
	/// Reset the stream while still delivering its WebTransport header.
	pub fn reset(self, code: u32) {
		self.0.reset(code);
	}
	/// Reset the stream while still delivering the data before `offset`. See [`Stream::reset_at`].
	pub fn reset_at(self, offset: send::Offset, code: u32) {
		self.0.reset_at(offset, code);
	}
	/// Set the stream's priority within its send group.
	pub fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}
	/// Return the stream's priority within its send group.
	pub fn priority(&self) -> i64 {
		self.0.priority()
	}
	/// Move the stream to a send group, or out with `None`.
	pub fn set_group(&mut self, group: Option<&send::Group>) {
		self.0.set_group(group);
	}
	/// Return the underlying QUIC stream ID.
	pub fn id(&self) -> crate::quic::driver::stream::Id {
		self.0.id()
	}
}

impl Future for Finished {
	type Output = Result<Option<u32>, Error>;
	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		Pin::new(&mut self.0).poll(cx)
	}
}

impl From<crate::quic::driver::send::Error> for Error {
	fn from(e: crate::quic::driver::send::Error) -> Self {
		match e {
			crate::quic::driver::send::Error::Stopped(code) => {
				match web_transport_proto::error_from_http3(code.into_inner()) {
					Some(code) => Error::Stopped(code),
					None => Error::InvalidStopped(code),
				}
			}
			crate::quic::driver::send::Error::Connection(e) => Error::Session(e.into()),
		}
	}
}
