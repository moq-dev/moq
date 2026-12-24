//! Outgoing streams and datagrams: their handles, scheduling, and errors.
//!
//! Single-threaded sans-IO means a write goes straight into kuic's send queue (no staging
//! copy), which wakes the driver's transmit wait itself, and the handles wait through
//! kuic's poll forms, which wake them.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, ready};

use bytes::Buf;

use super::Shared;
use crate::quic::{Error as ConnectionError, VarInt, stream};

/// A stream that can only be used to send data.
///
/// [`finish()`](Self::finish) it to end it cleanly, which hands back a [`Finished`] that can no
/// longer be written. Dropped unfinished, it is [`reset()`](Self::reset), with code 0 unless the
/// peer stopped it, so the peer can't mistake a truncated stream for a complete one.
pub struct Stream(Half);

/// A stream [`Stream::finish`]ed, which keeps (re)transmitting its data until the peer
/// acknowledges all of it or the connection closes.
///
/// Dropping it leaves the stream to finish, unless the peer stopped it, in which case it is
/// reset with the peer's code.
pub struct Finished(Half);

/// A position in a [`Stream`]'s data, minted by [`Stream::offset()`] and good only on that
/// stream, so it is never past the data written.
pub use kuic::send::Offset;

/// When an outgoing stream is given up, and the reset that does so; see [`Stream::set_deadline`].
pub use kuic::send::Deadline;

/// What [`Stream`] and [`Finished`] share.
struct Half {
	shared: Shared,
	id: stream::Id,
	/// Retains the waiter registrations of the polls across calls.
	park: kio::Park,
	state: HalfState,
}

enum HalfState {
	/// Still open: a drop resets at the offset with the code.
	Open(Option<Offset>, VarInt),
	Finished,
	Reset,
}

impl Stream {
	pub(crate) fn new(shared: Shared, id: stream::Id) -> Self {
		shared.hold();
		Self(Half {
			shared,
			id,
			park: kio::Park::default(),
			state: HalfState::Open(None, VarInt::from_u32(0)),
		})
	}

	/// Write from `buf` into this stream, returning how many bytes were written.
	///
	/// Waits until some of `buf` can be written, then writes as much as it can without waiting
	/// again, advancing `buf` past it. Due to congestion and flow control, this may be less than
	/// `buf.remaining()`. A [`Bytes`](bytes::Bytes) source is taken without copying, small chunks aside.
	///
	/// Cancel-safe: if this does not resolve, no bytes were written.
	pub async fn write(&mut self, buf: &mut impl Buf) -> Result<usize, Error> {
		kio::wait(|waiter| self.poll_write_buf(waiter, buf)).await
	}

	/// Write all of `buf` into this stream.
	///
	/// Not cancel-safe: some prefix of `buf` may have been written when previously polled.
	pub async fn write_all(&mut self, mut buf: impl Buf) -> Result<(), Error> {
		while buf.has_remaining() {
			self.write(&mut buf).await?;
		}
		Ok(())
	}

	/// [`Self::write`], as a poll.
	pub(crate) fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>> {
		self.poll_write(waiter, buf, false)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf, fin: bool) -> Poll<Result<usize, Error>> {
		let id = self.0.id;
		let shared = &self.0.shared;
		if let Some(err) = shared.closed() {
			return Poll::Ready(Err(Error::Connection(err)));
		}
		// kuic wakes us once the stream is writable again, or stopped.
		let mut conn = shared.conn.borrow_mut();
		let mut stream = conn.send_stream(id);
		let err = match ready!(stream.poll_write(waiter, buf)) {
			Ok(written) => {
				if fin && !buf.has_remaining() {
					// No STOP_SENDING can intervene between the write and FIN.
					let _ = stream.finish();
					self.0.state = HalfState::Finished;
				}
				return Poll::Ready(Ok(written));
			}
			// An open stream fails only once the peer stopped it or the connection was lost.
			Err(kuic::send::Error::Stopped(code)) => return Poll::Ready(Err(Error::Stopped(code))),
			Err(err) => err,
		};
		drop(conn);
		match shared.closed() {
			Some(closed) => Poll::Ready(Err(Error::Connection(closed))),
			None => unreachable!("an open stream failed to write: {err:?}"),
		}
	}

	/// Queue FIN under the same connection guard as the last byte.
	pub(crate) fn poll_write_fin(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>> {
		self.poll_write(waiter, buf, true)
	}

	pub(crate) async fn finish_with(mut self, mut buf: impl Buf) -> Result<Finished, Error> {
		loop {
			kio::wait(|waiter| self.poll_write_fin(waiter, &mut buf)).await?;
			if !buf.has_remaining() {
				return Ok(self.finish());
			}
		}
	}

	/// Notify the peer that no more data will ever be written to this stream.
	///
	/// [`Finished::closed()`] waits for the peer to receive all of it, or learns that it stopped
	/// the stream first.
	pub fn finish(mut self) -> Finished {
		if matches!(self.0.state, HalfState::Open(..)) {
			self.0.finish();
		}
		Finished(self.0)
	}

	/// Close the send stream immediately.
	///
	/// Locally buffered data is dropped, and previously transmitted data will no longer be
	/// retransmitted if lost.
	pub fn reset(mut self, error_code: VarInt) {
		self.0.reset(None, error_code);
	}

	/// Reset immediately, keeping the bytes before `offset` only with RESET_STREAM_AT.
	///
	/// See [`kuic::send::Stream::reset_at`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(mut self, offset: Offset, error_code: VarInt) {
		self.0.reset(Some(offset), error_code);
	}

	/// Set when the stream is given up, or with `None` never, which is how it starts.
	///
	/// See [`kuic::send::Stream::set_deadline`]. Does nothing once the stream was reset.
	///
	/// # Panics
	/// - when [`Deadline::offset`] came from another stream
	pub fn set_deadline(&mut self, deadline: Option<Deadline>) {
		self.0.set_deadline(deadline);
	}

	/// The offset just past the data written so far.
	pub fn offset(&self) -> Offset {
		self.0.offset()
	}

	/// Reset at `offset` with `code`, instead of at 0 with code 0, if dropped before `finish`.
	pub(crate) fn set_drop_reset(&mut self, offset: Option<Offset>, code: VarInt) {
		self.0.state = HalfState::Open(offset, code);
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped.
	///
	/// Higher goes first.
	pub fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}

	/// The priority of the send stream.
	pub fn priority(&self) -> i64 {
		self.0.priority()
	}

	/// How many leading bytes the peer acknowledged.
	pub(crate) fn acked_len(&self) -> u64 {
		self.0.acked_len()
	}

	pub(crate) fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.0.observe_acks(offset, report)
	}

	/// How many leading bytes went out at least once. See [`kuic::send::Stream::sent_len`].
	pub(crate) fn sent_len(&self) -> u64 {
		self.0.sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`.
	///
	/// Fails with the peer's stop code once it stopped the stream before acknowledging them, or the
	/// connection's loss.
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub(crate) fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		self.0.poll_acked(waiter, offset)
	}

	/// Move the stream into a send group, or with `None` back to the ungrouped streams, which
	/// go before every group.
	///
	/// # Panics
	/// - when `group` belongs to another connection
	pub fn set_group(&mut self, group: Option<&Group>) {
		self.0.set_group(group);
	}

	/// Resolves once the peer stops the stream, with its stop code. See [`Finished::poll_closed`].
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		poll_closed(&self.0.shared, self.0.id, waiter)
	}

	/// The identity of this stream.
	pub fn id(&self) -> stream::Id {
		self.0.id
	}
}

impl Finished {
	/// Abandon the stream's data the peer has not acknowledged yet. See [`Stream::reset()`].
	pub fn reset(mut self, error_code: VarInt) {
		self.0.reset(None, error_code);
	}

	/// Abandon the stream's data past `offset`. See [`Stream::reset_at()`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(mut self, offset: Offset, error_code: VarInt) {
		self.0.reset(Some(offset), error_code);
	}

	/// Set the priority its data is retransmitted at. See [`Stream::set_priority()`].
	pub fn set_priority(&mut self, priority: i64) {
		self.0.set_priority(priority);
	}

	/// The priority of the send stream.
	pub fn priority(&self) -> i64 {
		self.0.priority()
	}

	/// Set when the rest of its data is given up. See [`Stream::set_deadline()`].
	///
	/// # Panics
	/// - when [`Deadline::offset`] came from another stream
	pub fn set_deadline(&mut self, deadline: Option<Deadline>) {
		self.0.set_deadline(deadline);
	}

	/// The offset just past the data written. See [`Stream::offset()`].
	pub(crate) fn offset(&self) -> Offset {
		self.0.offset()
	}

	/// How many leading bytes the peer acknowledged. See [`Stream::acked_len()`].
	pub(crate) fn acked_len(&self) -> u64 {
		self.0.acked_len()
	}

	pub(crate) fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.0.observe_acks(offset, report)
	}

	/// How many leading bytes went out at least once. See [`Stream::sent_len()`].
	pub(crate) fn sent_len(&self) -> u64 {
		self.0.sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`. See [`Stream::poll_acked()`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub(crate) fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		self.0.poll_acked(waiter, offset)
	}

	/// Move the stream into a send group. See [`Stream::set_group()`].
	///
	/// # Panics
	/// - when `group` belongs to another connection
	pub fn set_group(&mut self, group: Option<&Group>) {
		self.0.set_group(group);
	}

	/// Resolves once the peer stops the stream or acknowledges all of its data.
	///
	/// Yields `Some` with the stop error code if the peer stops the stream, and `None` once the
	/// peer acknowledges receipt of all stream data (although not necessarily the processing of
	/// it). Fails only when the connection ends first, since then the caller cannot read success
	/// as "every byte arrived".
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		poll_closed(&self.0.shared, self.0.id, waiter)
	}

	/// The identity of this stream.
	pub fn id(&self) -> stream::Id {
		self.0.id
	}
}

impl Future for Finished {
	type Output = Result<Option<VarInt>, Error>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		this.0
			.park
			.poll(cx, |waiter| poll_closed(&this.0.shared, this.0.id, waiter))
	}
}

impl Half {
	fn finish(&mut self) {
		// A STOP_SENDING may have beaten us here, which `closed` reports.
		let _ = self.shared.conn.borrow_mut().send_stream(self.id).finish();
		self.state = HalfState::Finished;
	}

	fn reset(&mut self, offset: Option<Offset>, code: VarInt) {
		self.state = HalfState::Reset;
		let mut conn = self.shared.conn.borrow_mut();
		let mut stream = conn.send_stream(self.id);
		// Fails harmlessly once the connection is gone.
		let _ = match offset {
			Some(offset) => stream.reset_at(offset, code),
			None => stream.reset(code),
		};
	}

	fn set_deadline(&mut self, deadline: Option<Deadline>) {
		// Fails harmlessly once the stream was reset, with nothing left to give up.
		let _ = self
			.shared
			.conn
			.borrow_mut()
			.send_stream(self.id)
			.set_deadline(deadline);
	}

	fn set_priority(&mut self, priority: i64) {
		let _ = self
			.shared
			.conn
			.borrow_mut()
			.send_stream(self.id)
			.set_priority(priority);
	}

	fn priority(&self) -> i64 {
		self.shared
			.conn
			.borrow_mut()
			.send_stream(self.id)
			.priority()
			.unwrap_or_default()
	}

	fn offset(&self) -> Offset {
		self.shared.conn.borrow_mut().send_stream(self.id).offset()
	}

	fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.shared
			.conn
			.borrow_mut()
			.send_stream(self.id)
			.observe_acks(offset, report);
	}

	/// How many leading bytes the peer acknowledged, each counted once.
	fn acked_len(&self) -> u64 {
		self.shared.conn.borrow_mut().send_stream(self.id).acked_len()
	}

	/// How many leading bytes went out at least once.
	fn sent_len(&self) -> u64 {
		self.shared.conn.borrow_mut().send_stream(self.id).sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		let mut conn = self.shared.conn.borrow_mut();
		let mut stream = conn.send_stream(self.id);
		let err = match ready!(stream.poll_acked(waiter, offset)) {
			Ok(()) => return Poll::Ready(Ok(())),
			// A stop fails the wait even for bytes the peer already acknowledged, which still count.
			Err(_) if stream.acked_len() >= u64::from(offset) => return Poll::Ready(Ok(())),
			Err(kuic::send::Error::Stopped(code)) => return Poll::Ready(Err(Error::Stopped(code))),
			Err(err) => err,
		};
		drop(conn);
		// A held stream is never released, and a reset consumes its handle, so only the peer's
		// stop or the connection's loss leaves its bytes unacknowledged.
		match self.shared.closed() {
			Some(closed) => Poll::Ready(Err(Error::Connection(closed))),
			None => unreachable!("a held stream's acknowledgment failed while the connection lives: {err:?}"),
		}
	}

	fn set_group(&mut self, group: Option<&Group>) {
		let group = group.map(Group::id);
		let _ = self.shared.conn.borrow_mut().send_stream(self.id).set_group(group);
	}
}

/// Wait for send stream `id` to end: kuic keeps how it ended until its handle releases it.
fn poll_closed(shared: &Shared, id: stream::Id, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
	let stopped = shared.conn.borrow_mut().send_stream(id).poll_stopped(waiter);
	let err = match ready!(stopped) {
		Ok(stopped) => return Poll::Ready(Ok(stopped)),
		Err(err) => err,
	};
	// Only a released ID has no end, and the handle releases it only on drop.
	match shared.closed() {
		Some(closed) => Poll::Ready(Err(Error::Connection(closed))),
		None => unreachable!("a held send stream has no end: {err:?}"),
	}
}

impl Drop for Half {
	fn drop(&mut self) {
		let mut conn = self.shared.conn.borrow_mut();
		let mut stream = conn.send_stream(self.id);
		let stopped = stream.stopped().ok().flatten();
		// A reset fails harmlessly once the connection is gone.
		let _ = match (&self.state, stopped) {
			(HalfState::Reset, _) => Ok(()),
			// Echo the code, as RFC 9000 section 3.5 asks, even after `finish`: the peer reads
			// nothing more, so retransmitting the rest is wasted.
			(_, Some(code)) => stream.reset(code),
			(HalfState::Finished, None) => Ok(()),
			(HalfState::Open(offset, code), None) => match offset {
				Some(offset) => stream.reset_at(*offset, *code),
				None => stream.reset(*code),
			},
		};
		stream.release();
		drop(conn);
		self.shared.release();
	}
}

impl std::fmt::Debug for Stream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Stream").field("id", &self.0.id).finish()
	}
}

impl std::fmt::Debug for Finished {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Finished").field("id", &self.0.id).finish()
	}
}

/// How an outgoing stream or datagram is scheduled: its [`Group`] and priority.
#[derive(Debug, Default, Clone, Copy)]
pub struct Options<'a> {
	/// The group it joins, or `None` to go before every group
	pub group: Option<&'a Group>,
	/// Its priority within the group, or among the ungrouped streams and datagrams
	pub priority: i64,
}

impl<'a> Options<'a> {
	/// The options as the connection knows them.
	pub(crate) fn to_quic(self) -> kuic::send::Options<'a> {
		kuic::send::Options {
			group: self.group.map(Group::id),
			priority: self.priority,
		}
	}
}

/// A send group on a [`Connection`](super::Connection).
///
/// Streams that [join](Stream::set_group) a group share bytes with the connection's other
/// groups: a higher priority group preempts every lower one, and groups of equal priority get an
/// equal share of bytes however many streams each has queued. A stream's own priority orders it
/// only against the group's other streams, and a datagram sent in the group is ordered among
/// them by its priority. Streams and datagrams outside any group go before every group. See
/// [`kuic::send::Groups`].
///
/// Clones share one group, released once the last clone is dropped and its streams finish
/// and its datagrams are sent.
#[derive(Clone)]
pub struct Group(Rc<GroupInner>);

struct GroupInner {
	shared: Shared,
	group: Option<kuic::send::Group>,
}

impl Group {
	pub(crate) fn new(shared: Shared, priority: i64) -> Self {
		let group = shared.conn.borrow_mut().send_groups().open(priority);
		Self(Rc::new(GroupInner {
			shared,
			group: Some(group),
		}))
	}

	/// Change the group's priority, moving any data it has queued along with it.
	pub fn set_priority(&self, priority: i64) {
		self.0
			.shared
			.conn
			.borrow_mut()
			.send_groups()
			.set_priority(self.id(), priority);
	}

	/// The group's priority.
	pub fn priority(&self) -> i64 {
		self.0.shared.conn.borrow_mut().send_groups().priority(self.id())
	}

	/// The group as the connection knows it, which refuses it on any other connection.
	fn id(&self) -> &kuic::send::Group {
		self.0.group.as_ref().expect("only taken on drop")
	}
}

impl Drop for GroupInner {
	fn drop(&mut self) {
		if let Some(group) = self.group.take() {
			self.shared.conn.borrow_mut().send_groups().close(group);
		}
	}
}

impl std::fmt::Debug for Group {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Group").finish_non_exhaustive()
	}
}

/// Errors from sending on a stream.
#[derive(Debug, thiserror::Error, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The peer is no longer accepting data on this stream, with its application error code.
	#[error("sending stopped by peer: error {0}")]
	Stopped(VarInt),
	/// The connection was lost.
	#[error("connection lost: {0}")]
	Connection(#[from] ConnectionError),
}

impl From<Error> for std::io::Error {
	fn from(x: Error) -> Self {
		let kind = match x {
			Error::Stopped(_) => std::io::ErrorKind::ConnectionReset,
			Error::Connection(_) => std::io::ErrorKind::NotConnected,
		};
		Self::new(kind, x)
	}
}

/// Preserve a stream failure when a connection-level operation, such as framing, reports it.
impl From<Error> for ConnectionError {
	fn from(err: Error) -> Self {
		match err {
			Error::Stopped(code) => Self::Stop(code.into_inner()),
			Error::Connection(err) => err,
		}
	}
}
