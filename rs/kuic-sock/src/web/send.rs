//! Outgoing WebTransport streams, finish handles, and errors, generic over the QUIC driver.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes};

use super::Close;

/// Driver-side QUIC send stream wrapped by [`Stream`].
pub trait DriverStream: Sized + 'static {
	/// Driver-level send error.
	type Error: Clone + fmt::Debug;
	/// Driver-side handle returned by [`finish`](Self::finish).
	type Finished: DriverFinished<Error = Self::Error, Group = Self::Group, Offset = Self::Offset>;
	/// Send scheduling group handle.
	type Group: moq_net::transport::poll::SendGroup;
	/// Stream byte offset handle.
	type Offset: Copy + Into<u64> + fmt::Debug + 'static;

	/// Return the underlying QUIC stream ID.
	fn id(&self) -> kuic::stream::Id;

	/// The byte offset past all data written so far.
	fn offset(&self) -> Self::Offset;

	/// How many leading bytes the peer has acknowledged.
	fn acked_len(&self) -> u64;

	/// Poll to write bytes from `buf`.
	fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Self::Error>>;

	/// Poll until the stream is acknowledged, stopped, or its connection closes.
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>>;

	/// Poll until `offset` has been acknowledged.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Self::Offset) -> Poll<Result<(), Self::Error>>;

	/// Finish sending and return the finished handle.
	fn finish(self) -> Self::Finished;

	/// Reset the stream (optionally delivering bytes before `at`) and return the settled close
	/// status (including any `STOP_SENDING` that won the race).
	fn reset_and_settle(
		self,
		at: Option<Self::Offset>,
		code: kuic::VarInt,
	) -> Result<Option<kuic::VarInt>, Self::Error>;

	/// Set the stream's priority within its send group, or session-wide when ungrouped.
	fn set_priority(&mut self, priority: i64);

	/// Return the stream's priority.
	fn priority(&self) -> i64;

	/// Move the stream into a send group, or back out with `None`.
	fn set_group(&mut self, group: Option<&Self::Group>);

	/// Configure the reset sent if this open stream is dropped without finishing.
	fn set_drop_reset(&mut self, header: Option<Self::Offset>, code: kuic::VarInt);

	/// Extract the raw QUIC stop code if `err` is a peer `STOP_SENDING`.
	fn as_stopped(err: &Self::Error) -> Option<kuic::VarInt>;

	/// Construct a driver stop error for `code`.
	fn stopped_error(code: kuic::VarInt) -> Self::Error;
}

/// Driver-side finished QUIC send stream wrapped by [`Stream`] and [`Finished`].
pub trait DriverFinished: Sized {
	/// Driver-level send error.
	type Error: Clone + fmt::Debug;
	/// Send scheduling group handle.
	type Group;
	/// Stream byte offset handle.
	type Offset: Copy + Into<u64> + fmt::Debug;

	/// The byte offset past all data written.
	fn offset(&self) -> Self::Offset;

	/// How many leading bytes the peer has acknowledged.
	fn acked_len(&self) -> u64;

	/// Poll until the stream is acknowledged, stopped, or its connection closes.
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<kuic::VarInt>, Self::Error>>;

	/// Poll until `offset` has been acknowledged.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Self::Offset) -> Poll<Result<(), Self::Error>>;

	/// Reset the finished stream (optionally delivering bytes before `at`) and return the settled
	/// close status.
	fn reset_and_settle(
		self,
		at: Option<Self::Offset>,
		code: kuic::VarInt,
	) -> Result<Option<kuic::VarInt>, Self::Error>;

	/// Set the stream's priority within its send group.
	fn set_priority(&mut self, priority: i64);

	/// Return the stream's priority.
	fn priority(&self) -> i64;

	/// Move the stream into a send group, or back out with `None`.
	fn set_group(&mut self, group: Option<&Self::Group>);
}

/// Progress of the WebTransport stream header on an open stream.
#[derive(Debug)]
enum Header<O> {
	/// Still writing the WebTransport stream header ahead of any payload.
	Pending(Bytes),
	/// Header fully written (ending at `Some(end)`), or a stream without one (`None`).
	Written(Option<O>),
}

/// Where a reset or unsent finish left a stream, which still answers for its acknowledgements.
#[derive(Debug, Clone, Copy)]
struct Ended<O> {
	/// The offset just past the data written.
	offset: O,
	/// How many leading bytes the peer acknowledged, header included.
	acked: u64,
}

/// Send stream lifecycle: each variant carries only the handles and metadata valid in that state.
enum State<D: DriverStream> {
	Open {
		stream: D,
		header: Header<D::Offset>,
	},
	Finished {
		stream: D::Finished,
		/// The end of the WebTransport header once written, which a reset must still deliver.
		header: Option<D::Offset>,
	},
	/// Finished before its header fit, so it was reset with nothing sent.
	Unsent(Ended<D::Offset>),
	/// Reset, with the peer's stop code if it arrived first.
	Reset {
		ended: Ended<D::Offset>,
		stopped: Result<Option<kuic::VarInt>, D::Error>,
	},
}

impl<D: DriverStream + fmt::Debug> fmt::Debug for State<D>
where
	D::Finished: fmt::Debug,
{
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Open { stream, header } => f
				.debug_struct("Open")
				.field("stream", stream)
				.field("header", header)
				.finish(),
			Self::Finished { stream, header } => f
				.debug_struct("Finished")
				.field("stream", stream)
				.field("header", header)
				.finish(),
			Self::Unsent(ended) => f.debug_tuple("Unsent").field(ended).finish(),
			Self::Reset { ended, stopped } => f
				.debug_struct("Reset")
				.field("ended", ended)
				.field("stopped", stopped)
				.finish(),
		}
	}
}

/// Outgoing WebTransport stream writing its optional stream header ahead of payload data and
/// translating stream codes and session closure over driver `D`.
pub struct Stream<D: DriverStream, C: Close> {
	state: State<D>,
	close: C,
	id: kuic::stream::Id,
}

impl<D: DriverStream + fmt::Debug, C: Close + fmt::Debug> fmt::Debug for Stream<D, C>
where
	D::Finished: fmt::Debug,
{
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Stream")
			.field("state", &self.state)
			.field("close", &self.close)
			.field("id", &self.id)
			.finish()
	}
}

impl<D: DriverStream, C: Close> Stream<D, C>
where
	D::Error: Into<Error<C::Error>>,
{
	/// Wrap `stream`, writing `header` ahead of its data (empty for raw QUIC or streams without
	/// a WebTransport header).
	pub fn new(stream: D, close: C, header: Bytes) -> Self {
		let id = stream.id();
		let header = if header.has_remaining() {
			Header::Pending(header)
		} else {
			Header::Written(None)
		};
		let mut this = Self {
			state: State::Open { stream, header },
			close,
			id,
		};
		// Write the header now when it fits, so the peer can accept the stream before its first
		// data. Whatever does not fit waits for that data; a failure resurfaces there.
		let _ = this.poll_header(&kio::Waiter::noop());
		this
	}

	/// Write what is left of the WebTransport header, ready once none is left.
	fn poll_header(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error<C::Error>>> {
		let State::Open { stream, header } = &mut self.state else {
			return Poll::Ready(Err(Error::ClosedStream));
		};
		let Header::Pending(unwritten) = header else {
			return Poll::Ready(Ok(()));
		};
		while unwritten.has_remaining() {
			if let Err(err) = ready!(stream.poll_write_buf(waiter, unwritten)) {
				return poll_error::<D, C>(&self.close, waiter, err).map(Err);
			}
		}
		let offset = stream.offset();
		*header = Header::Written(Some(offset));
		Poll::Ready(Ok(()))
	}

	/// Write from `buf` after the header, returning the size written.
	pub fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error<C::Error>>> {
		ready!(self.poll_header(waiter))?;
		let State::Open { stream, .. } = &mut self.state else {
			return Poll::Ready(Err(Error::ClosedStream));
		};
		match ready!(stream.poll_write_buf(waiter, buf)) {
			Ok(n) => Poll::Ready(Ok(n)),
			Err(e) => poll_error::<D, C>(&self.close, waiter, e).map(Err),
		}
	}

	/// Abruptly reset the stream with `code`, delivering any already-written WebTransport header
	/// and bytes before `offset`. Does nothing once already reset or unsent.
	pub fn reset_mut(&mut self, offset: Option<D::Offset>, code: u32) {
		let (ended, at) = match &self.state {
			State::Open { stream, header } => (
				Ended {
					offset: stream.offset(),
					acked: stream.acked_len(),
				},
				match header {
					Header::Pending(_) => None,
					Header::Written(header) => clamp_reset_offset(*header, offset),
				},
			),
			State::Finished { stream, header } => (
				Ended {
					offset: stream.offset(),
					acked: stream.acked_len(),
				},
				clamp_reset_offset(*header, offset),
			),
			State::Reset { .. } | State::Unsent(_) => return,
		};
		let code = self.close.encode_stream_code(code);
		let stopped = match std::mem::replace(&mut self.state, State::Unsent(ended)) {
			State::Open { stream, .. } => stream.reset_and_settle(at, code),
			State::Finished { stream, .. } => stream.reset_and_settle(at, code),
			state @ (State::Reset { .. } | State::Unsent(_)) => {
				self.state = state;
				return;
			}
		};
		self.state = State::Reset { ended, stopped };
	}

	/// Resolves once all data was acknowledged, the peer stopped the stream (with its code), or
	/// the session closed.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error<C::Error>>> {
		let result = match &self.state {
			State::Open { stream, .. } => stream.poll_closed(waiter),
			State::Finished { stream, .. } => stream.poll_closed(waiter),
			State::Reset { stopped, .. } => Poll::Ready(stopped.clone()),
			State::Unsent(_) => return Poll::Ready(Err(Error::Unsent)),
		};
		match ready!(result) {
			Ok(None) => Poll::Ready(Ok(None)),
			Ok(Some(code)) => poll_error::<D, C>(&self.close, waiter, D::stopped_error(code)).map(|err| match err {
				Error::Stopped(code) => Ok(Some(code)),
				err => Err(err),
			}),
			Err(err) => poll_error::<D, C>(&self.close, waiter, err).map(Err),
		}
	}

	/// Finish sending, retaining a handle to acknowledgements and peer cancellation.
	///
	/// A stream whose WebTransport header never fit is reset instead, and the handle fails with
	/// [`Error::Unsent`].
	pub fn finish(mut self) -> Finished<D, C> {
		let _ = self.finish_mut();
		Finished {
			stream: self,
			park: Default::default(),
		}
	}

	/// Reset the stream while still delivering its WebTransport header.
	pub fn reset(mut self, code: u32) {
		self.reset_mut(None, code);
	}

	/// Reset the stream while still delivering its WebTransport header and the data before
	/// `offset`.
	pub fn reset_at(mut self, offset: D::Offset, code: u32) {
		self.reset_mut(Some(offset), code);
	}

	/// Write from `buf`, returning the size written.
	pub async fn write(&mut self, buf: &mut impl Buf) -> Result<usize, Error<C::Error>> {
		kio::wait(|waiter| self.poll_write_buf(waiter, buf)).await
	}

	/// Write all of `buf` to the stream.
	pub async fn write_all(&mut self, mut buf: impl Buf) -> Result<(), Error<C::Error>> {
		while buf.has_remaining() {
			self.write(&mut buf).await?;
		}
		Ok(())
	}

	/// Mark the stream as finished so no more data can be written. Does nothing once already
	/// finished, reset, or unsent.
	///
	/// A stream whose header still does not fit could never deliver its FIN, so it is reset
	/// instead, failing with [`Error::Unsent`] here and from `poll_closed`.
	pub fn finish_mut(&mut self) -> Result<(), Error<C::Error>> {
		let State::Open { stream, .. } = &self.state else {
			return Ok(());
		};
		let snapshot = Ended {
			offset: stream.offset(),
			acked: stream.acked_len(),
		};
		match self.poll_header(&kio::Waiter::noop()) {
			Poll::Ready(Ok(())) => {}
			Poll::Ready(Err(err)) => return Err(err),
			Poll::Pending => {
				self.reset_mut(None, 0);
				if let State::Reset { ended, .. } = self.state {
					self.state = State::Unsent(ended);
				}
				return Err(Error::Unsent);
			}
		}
		let State::Open {
			stream,
			header: Header::Written(header),
		} = std::mem::replace(&mut self.state, State::Unsent(snapshot))
		else {
			unreachable!("poll_header returned Ready(Ok(())) on an Open stream")
		};
		self.state = State::Finished {
			stream: stream.finish(),
			header,
		};
		Ok(())
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped.
	pub fn set_priority(&mut self, priority: i64) {
		match &mut self.state {
			State::Open { stream, .. } => stream.set_priority(priority),
			State::Finished { stream, .. } => stream.set_priority(priority),
			State::Reset { .. } | State::Unsent(_) => {}
		}
	}

	/// Return the stream's priority.
	pub fn priority(&self) -> i64 {
		match &self.state {
			State::Open { stream, .. } => stream.priority(),
			State::Finished { stream, .. } => stream.priority(),
			State::Reset { .. } | State::Unsent(_) => 0,
		}
	}

	/// Move the stream into a send group, or back out with `None`.
	pub fn set_group(&mut self, group: Option<&D::Group>) {
		match &mut self.state {
			State::Open { stream, .. } => stream.set_group(group),
			State::Finished { stream, .. } => stream.set_group(group),
			State::Reset { .. } | State::Unsent(_) => {}
		}
	}

	/// Return the underlying QUIC stream ID.
	pub fn id(&self) -> kuic::stream::Id {
		self.id
	}

	/// The offset just past the data written, counting the WebTransport header.
	pub fn offset(&self) -> D::Offset {
		match &self.state {
			State::Open { stream, .. } => stream.offset(),
			State::Finished { stream, .. } => stream.offset(),
			State::Reset { ended, .. } | State::Unsent(ended) => ended.offset,
		}
	}

	/// Poll until `offset` has been acknowledged by the peer.
	pub fn poll_acked(&self, waiter: &kio::Waiter, offset: &D::Offset) -> Poll<Result<(), Error<C::Error>>> {
		let acked = match &self.state {
			State::Open { stream, .. } => stream.poll_acked(waiter, *offset),
			State::Finished { stream, .. } => stream.poll_acked(waiter, *offset),
			State::Reset { ended, .. } | State::Unsent(ended) => match (*offset).into() <= ended.acked {
				true => Poll::Ready(Ok(())),
				false => return Poll::Ready(Err(Error::ClosedStream)),
			},
		};
		match ready!(acked) {
			Ok(()) => Poll::Ready(Ok(())),
			Err(err) => poll_error::<D, C>(&self.close, waiter, err).map(Err),
		}
	}
}

/// Where a reset delivers everything before: the later of `offset` and the WebTransport header.
fn clamp_reset_offset<O: Copy + Into<u64>>(header: Option<O>, offset: Option<O>) -> Option<O> {
	match (header, offset) {
		(Some(header), Some(offset)) if offset.into() < header.into() => Some(header),
		(header, offset) => offset.or(header),
	}
}

/// Decode the peer's stop code, and report a session error, or a stop for a session that is gone,
/// as the session's close reason, pending until that reason is known.
fn poll_error<D: DriverStream, C: Close>(close: &C, waiter: &kio::Waiter, e: D::Error) -> Poll<Error<C::Error>>
where
	D::Error: Into<Error<C::Error>>,
{
	Poll::Ready(match D::as_stopped(&e) {
		Some(code) => match close.decode_stream_code(code) {
			Some(code) => Error::Stopped(code),
			None => match close.poll_session_gone(waiter, code) {
				Some(err) => return err.map(Error::Session),
				None => Error::InvalidStopped(code),
			},
		},
		None => match e.into() {
			Error::Session(e) => Error::Session(close.map_error(e)),
			e => e,
		},
	})
}

impl<D: DriverStream, C: Close> Drop for Stream<D, C> {
	fn drop(&mut self) {
		// Chosen at drop, since the session may have closed since the stream opened.
		if let State::Open { stream, header } = &mut self.state {
			let written = match *header {
				Header::Pending(_) => None,
				Header::Written(offset) => offset,
			};
			stream.set_drop_reset(written, self.close.encode_stream_code(0));
		}
	}
}

impl<D: DriverStream, C: Close> moq_net::transport::poll::SendStream for Stream<D, C>
where
	D::Error: Into<Error<C::Error>>,
{
	type Error = Error<C::Error>;
	type Group = D::Group;
	type Offset = D::Offset;

	fn offset(&self) -> D::Offset {
		Self::offset(self)
	}
	fn poll_acked(&self, waiter: &kio::Waiter, offset: &D::Offset) -> Poll<Result<(), Self::Error>> {
		Self::poll_acked(self, waiter, offset)
	}
	fn poll_write(&mut self, waiter: &kio::Waiter, mut buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.poll_write_buf(waiter, &mut buf)
	}
	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		Self::poll_write_buf(self, waiter, buf)
	}
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
	fn set_group(&mut self, group: &Self::Group) {
		Self::set_group(self, Some(group));
	}
	fn finish(&mut self) -> Result<(), Self::Error> {
		Self::finish_mut(self)
	}
	fn reset(&mut self, code: u32) {
		Self::reset_mut(self, None, code);
	}
	fn reset_at(&mut self, offset: &D::Offset, code: u32) {
		Self::reset_mut(self, Some(*offset), code);
	}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Self::poll_closed(self, waiter).map(|result| match result {
			Ok(None) => Ok(()),
			Ok(Some(code)) => Err(Error::Stopped(code)),
			Err(err) => Err(err),
		})
	}
}

/// A finished stream whose data keeps transmitting until acknowledged or stopped.
pub struct Finished<D: DriverStream, C: Close> {
	stream: Stream<D, C>,
	park: kio::Park,
}

impl<D: DriverStream + fmt::Debug, C: Close + fmt::Debug> fmt::Debug for Finished<D, C>
where
	D::Finished: fmt::Debug,
{
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Finished")
			.field("stream", &self.stream)
			.field("park", &self.park)
			.finish()
	}
}

impl<D: DriverStream, C: Close> Finished<D, C>
where
	D::Error: Into<Error<C::Error>>,
{
	/// Resolves once the peer acknowledges or stops the stream (with its code), or the session
	/// closes.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error<C::Error>>> {
		self.stream.poll_closed(waiter)
	}

	/// Reset the stream while still delivering its WebTransport header.
	pub fn reset(self, code: u32) {
		self.stream.reset(code);
	}

	/// Reset the stream while still delivering the data before `offset`.
	pub fn reset_at(self, offset: D::Offset, code: u32) {
		self.stream.reset_at(offset, code);
	}

	/// Set the stream's priority within its send group.
	pub fn set_priority(&mut self, priority: i64) {
		self.stream.set_priority(priority);
	}

	/// Return the stream's priority within its send group.
	pub fn priority(&self) -> i64 {
		self.stream.priority()
	}

	/// Move the stream to a send group, or out with `None`.
	pub fn set_group(&mut self, group: Option<&D::Group>) {
		self.stream.set_group(group);
	}

	/// Return the underlying QUIC stream ID.
	pub fn id(&self) -> kuic::stream::Id {
		self.stream.id()
	}
}

impl<D: DriverStream, C: Close> Future for Finished<D, C>
where
	D::Error: Into<Error<C::Error>>,
	Self: Unpin,
{
	type Output = Result<Option<u32>, Error<C::Error>>;
	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = &mut *self;
		this.stream.poll_closed(this.park.hold(cx))
	}
}

/// An error when writing to a WebTransport send stream, parameterized by session error `S`.
#[derive(Clone, thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error<S> {
	/// The peer stopped accepting this stream with its application code.
	#[error("STOP_SENDING: {0}")]
	Stopped(u32),

	/// The peer stopped the stream with a code outside the WebTransport registry.
	#[error("invalid STOP_SENDING: {0}")]
	InvalidStopped(kuic::VarInt),

	/// The session carrying the stream failed.
	#[error("session error: {0}")]
	Session(#[from] S),

	/// The stream was already finished or reset.
	#[error("stream closed")]
	ClosedStream,

	/// The stream was finished before its WebTransport header fit the peer's flow control, so it
	/// was reset with nothing sent.
	#[error("finished before the stream header could be sent")]
	Unsent,
}

impl<S: moq_net::transport::Error> moq_net::transport::Error for Error<S> {
	fn close_kind(&self) -> moq_net::transport::CloseKind {
		match self {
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
			Error::Stopped(code) => Some(*code),
			_ => None,
		}
	}
}
