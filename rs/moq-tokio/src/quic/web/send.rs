//! Outgoing WebTransport streams, their finish handles, and errors.

use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
};

use bytes::{Buf, Bytes};
use futures::FutureExt;
use moq_net::transport::poll::Deadline;

use crate::quic::driver::send;
use crate::quic::web::CloseReason;

/// A stream that can be used to send bytes. See [`crate::quic::driver::send::Stream`].
///
/// A stream this side opened writes its WebTransport header ahead of its first data, so opening
/// one waits only for the peer's stream credit. Dropping it before [`finish`](Self::finish)
/// resets it with code 0, or WT_SESSION_GONE once the session closed. Only RESET_STREAM_AT
/// preserves a written header.
///
/// This wrapper is mainly needed for error codes, which is unfortunate.
/// WebTransport uses u32 error codes and they're mapped in a reserved HTTP/3 error space.
#[derive(Debug)]
pub struct Stream {
	state: State,
	close: Arc<CloseReason>,
	id: crate::quic::driver::stream::Id,
	/// Holds the waiter of an [`AsyncWrite`](tokio::io::AsyncWrite) write across polls.
	park: kio::Park,
}

/// Progress of the WebTransport stream header on an open stream.
#[derive(Debug)]
enum Header {
	/// Still writing the WebTransport stream header ahead of any payload.
	Pending {
		unwritten: Bytes,
		/// The stream's deadline, whose reset must deliver the header once it is written.
		deadline: Option<send::Deadline>,
	},
	/// Header fully written (ending at `Some(end)`), or a stream without one (`None`).
	Written(Option<send::Offset>),
}

/// Where a reset left a stream, which still answers for its acknowledgments.
#[derive(Debug, Clone, Copy)]
struct Ended {
	/// The offset just past the data written.
	offset: send::Offset,
	/// How many leading bytes the peer acknowledged, header included.
	acked: u64,
	/// How many leading bytes went out at least once, header included.
	sent: u64,
}

/// The mutable terminal state required by moq-net's poll trait.
#[derive(Debug)]
enum State {
	Open {
		stream: send::Stream,
		header: Header,
	},
	Finished {
		stream: send::Finished,
		/// The end of the WebTransport header once written, which a reset must still deliver.
		header: Option<send::Offset>,
	},
	/// Finished before its header fit, so it was reset with nothing sent.
	Unsent(Ended),
	/// Reset, with the peer's stop code if it arrived first.
	Reset {
		ended: Ended,
		stopped: Result<Option<crate::quic::driver::VarInt>, send::Error>,
	},
	/// Nonterminal placeholder while moving `Open` or `Finished` to the next state.
	Transitioning,
}

impl Stream {
	/// Wrap `stream`, writing `header` ahead of its data: a WebTransport stream this side
	/// opened, or empty for one without a header.
	pub(crate) fn new(stream: send::Stream, close: Arc<CloseReason>, header: Bytes) -> Self {
		let id = stream.id();
		let header = if header.has_remaining() {
			Header::Pending {
				unwritten: header,
				deadline: None,
			}
		} else {
			Header::Written(None)
		};
		let mut this = Self {
			id,
			state: State::Open { stream, header },
			close,
			park: Default::default(),
		};
		// Write the header now when it fits, so the peer can accept the stream before its
		// first data. Whatever does not fit waits for that data; a failure resurfaces there.
		let _ = this.poll_header(&kio::Waiter::noop());
		this
	}

	/// Write what is left of the WebTransport header, ready once none is left.
	fn poll_header(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let State::Open { stream, header } = &mut self.state else {
			return Poll::Ready(Err(Error::ClosedStream));
		};
		let Header::Pending { unwritten, deadline } = header else {
			return Poll::Ready(Ok(()));
		};
		while unwritten.has_remaining() {
			if let Err(err) = std::task::ready!(stream.poll_write_buf(waiter, unwritten)) {
				return poll_error(&self.close, waiter, err).map(Err);
			}
		}
		let offset = stream.offset();
		if let Some(mut deadline) = deadline.take() {
			deadline.offset = clamp_reset_offset(Some(offset), deadline.offset);
			stream.set_deadline(Some(deadline));
		}
		*header = Header::Written(Some(offset));
		Poll::Ready(Ok(()))
	}

	/// Write from `buf` after the header, returning the size written.
	fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>> {
		std::task::ready!(self.poll_header(waiter))?;
		match std::task::ready!(self.open()?.poll_write_buf(waiter, buf)) {
			Ok(n) => Poll::Ready(Ok(n)),
			Err(e) => poll_error(&self.close, waiter, e).map(Err),
		}
	}

	fn open(&mut self) -> Result<&mut send::Stream, Error> {
		match &mut self.state {
			State::Open { stream, .. } => Ok(stream),
			_ => Err(Error::ClosedStream),
		}
	}

	/// Abruptly reset the stream with the provided error code. See [`send::Stream::reset`].
	/// This is a u32 with WebTransport because we share the error space with HTTP/3.
	/// A raw QUIC session sends the code as is. Does nothing once already reset.
	///
	/// A WebTransport header already written still reaches the peer, so it can tell which
	/// session the reset belongs to, and so do the bytes before `offset` when given.
	fn reset_mut(&mut self, offset: Option<send::Offset>, code: u32) {
		let (ended, at) = match &self.state {
			State::Open { stream, header } => (
				Ended {
					offset: stream.offset(),
					acked: stream.acked_len(),
					sent: stream.sent_len(),
				},
				match header {
					Header::Pending { .. } => None,
					Header::Written(header) => clamp_reset_offset(*header, offset),
				},
			),
			State::Finished { stream, header } => (
				Ended {
					offset: stream.offset(),
					acked: stream.acked_len(),
					sent: stream.sent_len(),
				},
				clamp_reset_offset(*header, offset),
			),
			State::Reset { .. } | State::Unsent(_) | State::Transitioning => return,
		};
		let code = self.close.encode_stream_code(code);
		// The driver task can process a STOP_SENDING at any moment. The reset settles, under the
		// connection lock, whether the peer's stop came first, and only a `closed` future taken
		// before the reset can still read that once the stream is consumed. The reset, or the
		// lost connection that made it fail, settles it at once.
		let stopped = match std::mem::replace(&mut self.state, State::Transitioning) {
			State::Open { stream, .. } => {
				let stopped = stream.closed();
				match at {
					Some(at) => stream.reset_at(at, code),
					None => stream.reset(code),
				}
				stopped.now_or_never()
			}
			State::Finished { stream, .. } => {
				let stopped = stream.closed();
				match at {
					Some(at) => stream.reset_at(at, code),
					None => stream.reset(code),
				}
				stopped.now_or_never()
			}
			state @ (State::Reset { .. } | State::Unsent(_) | State::Transitioning) => {
				self.state = state;
				return;
			}
		};
		let stopped = stopped.expect("a reset settles its close future");
		self.state = State::Reset { ended, stopped };
	}

	/// Resolves once all data was acknowledged, the peer stopped the stream (with its code), or the
	/// session closed.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error>> {
		let result = match &self.state {
			State::Open { stream, .. } => stream.poll_closed(waiter),
			State::Finished { stream, .. } => stream.poll_closed(waiter),
			State::Reset { stopped, .. } => Poll::Ready(stopped.clone()),
			State::Unsent(_) => return Poll::Ready(Err(Error::Unsent)),
			State::Transitioning => unreachable!("transient state"),
		};
		match std::task::ready!(result) {
			Ok(None) => Poll::Ready(Ok(None)),
			Ok(Some(code)) => poll_error(&self.close, waiter, send::Error::Stopped(code)).map(|err| match err {
				Error::Stopped(code) => Ok(Some(code)),
				err => Err(err),
			}),
			Err(err) => poll_error(&self.close, waiter, err).map(Err),
		}
	}

	/// Finish sending, retaining a handle to acknowledgements and peer cancellation.
	///
	/// A stream whose WebTransport header never fit is reset instead, and the handle fails
	/// with [`Error::Unsent`].
	pub fn finish(mut self) -> Finished {
		let _ = self.finish_mut();
		Finished {
			stream: self,
			park: Default::default(),
		}
	}

	/// Reset the stream, preserving its written WebTransport header with RESET_STREAM_AT.
	pub fn reset(mut self, code: u32) {
		self.reset_mut(None, code);
	}

	/// With RESET_STREAM_AT, preserve the written header and data before `offset`.
	/// Otherwise reset immediately. See [`send::Stream::reset_at`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(mut self, offset: send::Offset, code: u32) {
		self.reset_mut(Some(offset), code);
	}

	/// Write from `buf`, returning the size written. See [`send::Stream::write`].
	pub async fn write(&mut self, buf: &mut impl Buf) -> Result<usize, Error> {
		kio::wait(|waiter| self.poll_write_buf(waiter, buf)).await
	}

	/// Write all of `buf` to the stream. See [`send::Stream::write_all`].
	pub async fn write_all(&mut self, mut buf: impl Buf) -> Result<(), Error> {
		while buf.has_remaining() {
			self.write(&mut buf).await?;
		}
		Ok(())
	}

	/// Mark the stream as finished, such that no more data can be written. See
	/// [`send::Stream::finish`]. Does nothing if it was already finished or reset.
	///
	/// A stream whose header still does not fit could never deliver its FIN, so it is reset
	/// instead, failing with [`Error::Unsent`] here and from `poll_closed`.
	fn finish_mut(&mut self) -> Result<(), Error> {
		if !matches!(self.state, State::Open { .. }) {
			return Ok(());
		}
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
		} = std::mem::replace(&mut self.state, State::Transitioning)
		else {
			unreachable!()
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
			State::Reset { .. } | State::Unsent(_) | State::Transitioning => {}
		}
	}

	/// The stream's priority. See [`send::Stream::priority`].
	pub fn priority(&self) -> i64 {
		match &self.state {
			State::Open { stream, .. } => stream.priority(),
			State::Finished { stream, .. } => stream.priority(),
			State::Reset { .. } | State::Unsent(_) | State::Transitioning => 0,
		}
	}

	/// Move the stream into a send group, or with `None` back out. See [`send::Stream::set_group`].
	pub fn set_group(&mut self, group: Option<&send::Group>) {
		match &mut self.state {
			State::Open { stream, .. } => stream.set_group(group),
			State::Finished { stream, .. } => stream.set_group(group),
			State::Reset { .. } | State::Unsent(_) | State::Transitioning => {}
		}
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
		self.id
	}
}

/// The requested reliable prefix ends at the later of `offset` and the WebTransport header.
fn clamp_reset_offset(header: Option<send::Offset>, offset: Option<send::Offset>) -> Option<send::Offset> {
	match (header, offset) {
		(Some(header), Some(offset)) if u64::from(offset) < u64::from(header) => Some(header),
		(header, offset) => offset.or(header),
	}
}

/// Decode the peer's stop code, and report a session error, or a stop for a session that is
/// gone, as the session's close reason, pending until that reason is known.
fn poll_error(close: &CloseReason, waiter: &kio::Waiter, e: send::Error) -> Poll<Error> {
	Poll::Ready(match e {
		send::Error::Stopped(code) => match close.decode_stream_code(code) {
			Some(code) => Error::Stopped(code),
			None => match close.poll_session_gone(waiter, code) {
				Some(err) => return err.map(Error::Session),
				None => Error::InvalidStopped(code),
			},
		},
		e => match Error::from(e) {
			Error::Session(e) => Error::Session(close.map(e)),
			e => e,
		},
	})
}

impl Drop for Stream {
	fn drop(&mut self) {
		// Chosen at drop, since the session may have closed since the stream opened.
		if let State::Open { stream, header } = &mut self.state {
			let written = match *header {
				Header::Pending { .. } => None,
				Header::Written(offset) => offset,
			};
			stream.set_drop_reset(written, self.close.encode_stream_code(0));
		}
	}
}

impl tokio::io::AsyncWrite for Stream {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, mut buf: &[u8]) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		let mut park = std::mem::take(&mut this.park);
		let result = park.poll(cx, |waiter| this.poll_write_buf(waiter, &mut buf));
		this.park = park;
		result.map_err(|err| match err {
			Error::ClosedStream => io::ErrorKind::BrokenPipe.into(),
			err => io::Error::other(err),
		})
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
		// Already finished or reset, so there is nothing left to shut.
		Poll::Ready(self.finish_mut().map_err(io::Error::other))
	}
}

impl moq_net::transport::poll::SendStream for Stream {
	type Error = Error;
	type Group = send::Group;
	type Offset = send::Offset;

	/// Counts the WebTransport header, which the offsets of the bytes after it include.
	fn offset(&self) -> send::Offset {
		match &self.state {
			State::Open { stream, .. } => stream.offset(),
			State::Finished { stream, .. } => stream.offset(),
			State::Reset { ended, .. } | State::Unsent(ended) => ended.offset,
			State::Transitioning => unreachable!("transient state"),
		}
	}

	/// Once reset, answers from the prefix acknowledged by then, failing for the bytes after it.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: &send::Offset) -> Poll<Result<(), Self::Error>> {
		let acked = match &self.state {
			State::Open { stream, .. } => stream.poll_acked(waiter, *offset),
			State::Finished { stream, .. } => stream.poll_acked(waiter, *offset),
			State::Reset { ended, .. } | State::Unsent(ended) => match u64::from(*offset) <= ended.acked {
				true => Poll::Ready(Ok(())),
				false => return Poll::Ready(Err(Error::ClosedStream)),
			},
			State::Transitioning => unreachable!("transient state"),
		};
		match std::task::ready!(acked) {
			Ok(()) => Poll::Ready(Ok(())),
			Err(err) => poll_error(&self.close, waiter, err).map(Err),
		}
	}

	fn observe_acks(&self, offset: &send::Offset, mut report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		match &self.state {
			State::Open { stream, .. } => stream.observe_acks(*offset, report),
			State::Finished { stream, .. } => stream.observe_acks(*offset, report),
			State::Reset { ended, .. } | State::Unsent(ended) => {
				let offset = u64::from(*offset);
				report(offset.saturating_sub(ended.sent), offset.saturating_sub(ended.acked));
			}
			State::Transitioning => unreachable!("transient state"),
		}
	}

	/// Once reset, answers from the prefix sent by then.
	fn unsent(&self, offset: &send::Offset) -> u64 {
		let sent = match &self.state {
			State::Open { stream, .. } => stream.sent_len(),
			State::Finished { stream, .. } => stream.sent_len(),
			State::Reset { ended, .. } | State::Unsent(ended) => ended.sent,
			State::Transitioning => unreachable!("transient state"),
		};
		u64::from(*offset).saturating_sub(sent)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, mut buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.poll_write_buf(waiter, &mut buf)
	}
	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		Self::poll_write_buf(self, waiter, buf)
	}
	fn poll_write_buf_fin<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
		std::task::ready!(self.poll_header(waiter))?;
		let written = match std::task::ready!(self.open()?.poll_write_fin(waiter, buf)) {
			Ok(n) => n,
			Err(e) => return poll_error(&self.close, waiter, e).map(Err),
		};
		if !buf.has_remaining() {
			self.finish_mut()?;
		}
		Poll::Ready(Ok(written))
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
	fn reset_at(&mut self, offset: &send::Offset, code: u32) {
		Self::reset_mut(self, Some(*offset), code);
	}
	/// The reset delivers a written WebTransport header, as any other does.
	fn set_deadline(&mut self, deadline: Option<Deadline<'_, send::Offset>>) -> bool {
		let mut deadline = deadline.map(|asked| {
			let mut deadline = send::Deadline::new(asked.at, self.close.encode_stream_code(asked.code));
			deadline.offset = asked.offset.copied();
			deadline
		});
		let mut keep = |header| {
			if let Some(deadline) = &mut deadline {
				deadline.offset = clamp_reset_offset(header, deadline.offset);
			}
			deadline
		};
		match &mut self.state {
			State::Open { stream, header } => {
				let deadline = match header {
					Header::Pending { deadline, .. } => {
						*deadline = keep(None);
						*deadline
					}
					Header::Written(header) => keep(*header),
				};
				stream.set_deadline(deadline);
			}
			State::Finished { stream, header } => stream.set_deadline(keep(*header)),
			State::Reset { .. } | State::Unsent(_) | State::Transitioning => {}
		}
		true
	}
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Self::poll_closed(self, waiter).map(|result| match result {
			Ok(None) => Ok(()),
			Ok(Some(code)) => Err(Error::Stopped(code)),
			Err(err) => Err(err),
		})
	}
}

impl moq_net::transport::poll::SendGroup for send::Group {
	fn set_priority(&mut self, priority: i64) {
		Self::set_priority(self, priority);
	}
}

/// A finished stream whose data keeps transmitting until acknowledged or stopped.
#[derive(Debug)]
pub struct Finished {
	stream: Stream,
	park: kio::Park,
}
impl Finished {
	/// Resolves once the peer acknowledges or stops the stream (with its code), or the session closes.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<u32>, Error>> {
		self.stream.poll_closed(waiter)
	}
	/// Reset the stream, preserving its written WebTransport header with RESET_STREAM_AT.
	pub fn reset(self, code: u32) {
		self.stream.reset(code);
	}
	/// Reset the stream as in [`Stream::reset_at`].
	pub fn reset_at(self, offset: send::Offset, code: u32) {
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
	pub fn set_group(&mut self, group: Option<&send::Group>) {
		self.stream.set_group(group);
	}
	/// Return the underlying QUIC stream ID.
	pub fn id(&self) -> crate::quic::driver::stream::Id {
		self.stream.id()
	}
}
impl Future for Finished {
	type Output = Result<Option<u32>, Error>;
	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = &mut *self;
		this.park.poll(cx, |waiter| this.stream.poll_closed(waiter))
	}
}

/// An error when writing to [`crate::quic::web::send::Stream`]. Similar to [`crate::quic::driver::send::Error`].
#[derive(Clone, thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
	/// The peer stopped accepting this stream with its application code.
	#[error("STOP_SENDING: {0}")]
	Stopped(u32),

	/// The peer stopped the stream with a code outside the WebTransport registry.
	#[error("invalid STOP_SENDING: {0}")]
	InvalidStopped(crate::quic::driver::VarInt),

	/// The session carrying the stream failed.
	#[error("session error: {0}")]
	Session(#[from] super::Error),

	/// The stream was already finished or reset.
	#[error("stream closed")]
	ClosedStream,

	/// The stream was finished before its WebTransport header fit the peer's flow control, so
	/// it was reset with nothing sent.
	#[error("finished before the stream header could be sent")]
	Unsent,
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

impl moq_net::transport::Error for Error {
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

/// The driver's send groups and scheduling options.
pub use crate::quic::driver::send::{Group, Options};
