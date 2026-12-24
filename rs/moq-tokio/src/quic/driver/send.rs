//! Outgoing streams: their handles, scheduling, and errors.

use std::{
	future::Future,
	io,
	pin::Pin,
	sync::{Arc, OnceLock},
	task::{Context, Poll, ready},
};

use bytes::Buf;
use kuic::connection::Error as ConnectionError;
use thiserror::Error;

use crate::quic::driver::{
	Instant, VarInt,
	connection::{ConnectionInner, ConnectionRef},
	stream,
};

/// A stream that can only be used to send data
///
/// [`finish()`](Self::finish) it to end it cleanly, which hands back a [`Finished`] that can
/// no longer be written. Dropped unfinished, it is [`reset()`](Self::reset), with code 0 unless
/// the peer stopped it, so the peer can't mistake a truncated stream for a complete one.
///
/// # Cancellation
///
/// A `write` method is said to be *cancel-safe* when dropping its future before the future becomes
/// ready will always result in no data being written to the stream. This is true of methods which
/// succeed immediately when any progress is made, and is not true of methods which might need to
/// perform multiple writes internally before succeeding. Each `write` method documents whether it is
/// cancel-safe.
#[derive(Debug)]
pub struct Stream {
	half: Half,
	/// Holds the waiter of an [`AsyncWrite`](tokio::io::AsyncWrite) write across polls
	park: kio::Park,
}

/// A stream [`Stream::finish`]ed, which keeps (re)transmitting its data until the peer
/// acknowledges all of it or the connection closes
///
/// Dropping it leaves the stream to finish, unless the peer stopped it, in which case it is
/// reset with the peer's code.
#[derive(Debug)]
pub struct Finished {
	half: Half,
	park: kio::Park,
}

/// What [`Stream`] and [`Finished`] share.
#[derive(Debug)]
struct Half {
	stream: Arc<StreamRef>,
	state: HalfState,
}

#[derive(Debug)]
enum HalfState {
	/// Still open: a drop resets at the offset with the code.
	Open(Option<Offset>, VarInt),
	/// Finished, by [`Stream::finish`] or an [`AsyncWrite`](tokio::io::AsyncWrite) shutdown.
	Finished,
	Reset,
}

/// The stream's ID, shared by its [`Half`] and the `closed` futures, which may outlive it
///
/// kuic forgets how a stream ended once its ID is released, so the last of them to drop
/// releases it.
#[derive(Debug)]
struct StreamRef {
	conn: ConnectionRef,
	id: stream::Id,
	/// What a local reset settled for `closed`: the peer's code if its stop arrived first, or
	/// `None`. kuic still records a stop that arrives after the reset, which no longer counts.
	reset: OnceLock<Option<VarInt>>,
}

impl Stream {
	pub(crate) fn new(conn: ConnectionRef, id: stream::Id) -> Self {
		Self {
			half: Half {
				stream: Arc::new(StreamRef {
					conn,
					id,
					reset: OnceLock::new(),
				}),
				state: HalfState::Open(None, VarInt::from_u32(0)),
			},
			park: kio::Park::default(),
		}
	}

	/// Write from `buf` into this stream, returning how many bytes were written
	///
	/// Unless this method errors, it waits until some of `buf` can be written into this stream,
	/// and then writes as much as it can without waiting again, advancing `buf` past it. Due to
	/// congestion and flow control, this may be less than `buf.remaining()`. A [`Bytes`](bytes::Bytes)
	/// source is taken without copying, small chunks aside.
	///
	/// # Cancel safety
	///
	/// This method is cancellation safe. If this does not resolve, no bytes were written.
	pub async fn write(&mut self, buf: &mut impl Buf) -> Result<usize, Error> {
		kio::wait(|waiter| self.half.poll_write(waiter, buf, false)).await
	}

	/// Poll a write without retaining or copying the caller's buffer.
	pub(crate) fn poll_write_buf(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>> {
		self.half.poll_write(waiter, buf, false)
	}

	/// Write all of `buf` into this stream
	///
	/// # Cancel safety
	///
	/// This method is *not* cancellation safe. Even if this does not resolve, some prefix of `buf`
	/// may have been written when previously polled.
	pub async fn write_all(&mut self, mut buf: impl Buf) -> Result<(), Error> {
		while buf.has_remaining() {
			self.write(&mut buf).await?;
		}
		Ok(())
	}

	/// Queue FIN under the same connection guard as the last byte.
	pub(crate) fn poll_write_fin(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>> {
		self.half.poll_write(waiter, buf, true)
	}

	pub(crate) async fn finish_with(mut self, mut buf: impl Buf) -> Result<Finished, Error> {
		loop {
			kio::wait(|waiter| self.poll_write_fin(waiter, &mut buf)).await?;
			if !buf.has_remaining() {
				return Ok(self.finish());
			}
		}
	}

	/// Notify the peer that no more data will ever be written to this stream
	///
	/// [`Finished::closed()`] waits for the peer to receive all of it, or learns that it
	/// stopped the stream first.
	pub fn finish(mut self) -> Finished {
		if matches!(self.half.state, HalfState::Open(..)) {
			self.half.finish();
		}
		Finished {
			half: self.half,
			park: kio::Park::default(),
		}
	}

	/// Close the send stream immediately
	///
	/// Locally buffered data is dropped, and previously transmitted data will no longer be
	/// retransmitted if lost.
	pub fn reset(mut self, error_code: VarInt) {
		self.half.reset(None, error_code);
	}

	/// Reset immediately, keeping the bytes before `offset` only with RESET_STREAM_AT.
	///
	/// See [`kuic::send::Stream::reset_at`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(mut self, offset: Offset, error_code: VarInt) {
		self.half.reset(Some(offset), error_code);
	}

	/// Set when the stream is given up, or with `None` never, which is how it starts
	///
	/// See [`kuic::send::Stream::set_deadline`]. Does nothing once the stream was reset.
	///
	/// # Panics
	/// - when [`Deadline::offset`] came from another stream
	pub fn set_deadline(&mut self, deadline: Option<Deadline>) {
		self.half.set_deadline(deadline);
	}

	/// The offset just past the data written so far
	pub fn offset(&self) -> Offset {
		self.half.offset()
	}

	/// Reset at `offset` with `code`, instead of at 0 with code 0, if dropped before `finish`
	pub(crate) fn set_drop_reset(&mut self, offset: Option<Offset>, code: VarInt) {
		if let Some(offset) = &offset {
			self.half.own(offset);
		}
		self.half.state = HalfState::Open(offset, code);
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped
	///
	/// Every send stream has an initial priority of 0. Locally buffered data from streams with
	/// higher priority will be transmitted before data from streams with lower priority. Changing
	/// the priority of a stream with pending data may only take effect after that data has been
	/// transmitted. Using many different priority levels per connection may have a negative
	/// impact on performance.
	pub fn set_priority(&mut self, priority: i64) {
		self.half.set_priority(priority);
	}

	/// The priority of the send stream
	pub fn priority(&self) -> i64 {
		self.half.priority()
	}

	/// How many leading bytes the peer acknowledged
	pub(crate) fn acked_len(&self) -> u64 {
		self.half.acked_len()
	}

	pub(crate) fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.half.observe_acks(offset, report)
	}

	/// How many leading bytes went out at least once. See [`kuic::send::Stream::sent_len`].
	pub(crate) fn sent_len(&self) -> u64 {
		self.half.sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`
	///
	/// Fails with the peer's stop code once it stopped the stream before acknowledging them, or the
	/// connection's loss.
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub(crate) fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		self.half.poll_acked(waiter, offset)
	}

	/// Move the stream into a send group, or with `None` back to the ungrouped streams, which
	/// go before every group
	///
	/// # Panics
	/// - when `group` belongs to another connection
	pub fn set_group(&mut self, group: Option<&Group>) {
		self.half.set_group(group);
	}

	/// Completes when the peer stops the stream, or the stream ends otherwise
	///
	/// See [`Finished::closed()`]. A stream reset or dropped before the peer stopped it
	/// resolves with `None`.
	pub fn closed(&self) -> impl Future<Output = Result<Option<VarInt>, Error>> + Send + Sync + 'static {
		self.half.closed()
	}

	/// Wait for the stream to end, retaining the peer's stop code; see [`Finished::closed`].
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		self.half.stream.poll_closed(waiter)
	}

	/// The identity of this stream
	pub fn id(&self) -> stream::Id {
		self.half.stream.id
	}
}

impl Finished {
	/// Abandon the stream's data the peer has not acknowledged yet. See [`Stream::reset()`].
	pub fn reset(mut self, error_code: VarInt) {
		self.half.reset(None, error_code);
	}

	/// Abandon the stream's data past `offset`. See [`Stream::reset_at()`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(mut self, offset: Offset, error_code: VarInt) {
		self.half.reset(Some(offset), error_code);
	}

	/// Set the priority its data is retransmitted at. See [`Stream::set_priority()`].
	pub fn set_priority(&mut self, priority: i64) {
		self.half.set_priority(priority);
	}

	/// The priority of the send stream
	pub fn priority(&self) -> i64 {
		self.half.priority()
	}

	/// Set when the rest of its data is given up. See [`Stream::set_deadline()`].
	///
	/// # Panics
	/// - when [`Deadline::offset`] came from another stream
	pub fn set_deadline(&mut self, deadline: Option<Deadline>) {
		self.half.set_deadline(deadline);
	}

	/// The offset just past the data written. See [`Stream::offset()`].
	pub(crate) fn offset(&self) -> Offset {
		self.half.offset()
	}

	/// How many leading bytes the peer acknowledged. See [`Stream::acked_len()`].
	pub(crate) fn acked_len(&self) -> u64 {
		self.half.acked_len()
	}

	pub(crate) fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.half.observe_acks(offset, report)
	}

	/// How many leading bytes went out at least once. See [`Stream::sent_len()`].
	pub(crate) fn sent_len(&self) -> u64 {
		self.half.sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`. See [`Stream::poll_acked()`].
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub(crate) fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		self.half.poll_acked(waiter, offset)
	}

	/// Move the stream into a send group. See [`Stream::set_group()`].
	///
	/// # Panics
	/// - when `group` belongs to another connection
	pub fn set_group(&mut self, group: Option<&Group>) {
		self.half.set_group(group);
	}

	/// Completes when the peer stops the stream or acknowledges all of its data
	///
	/// Yields `Some` with the stop error code if the peer stops the stream. Yields `None` once
	/// the peer acknowledges receipt of all stream data (although not necessarily the processing
	/// of it), or once the stream is reset, after which the peer closing it is no longer
	/// meaningful. A peer's stop code still wins over a local reset if it arrived first, but not
	/// if it arrives after.
	///
	/// For a variety of reasons, the peer may not send acknowledgements immediately upon receiving
	/// data. As such, relying on `closed` to know when the peer has read a stream to completion
	/// may introduce more latency than using an application-level response of some sort.
	pub fn closed(&self) -> impl Future<Output = Result<Option<VarInt>, Error>> + Send + Sync + 'static {
		self.half.closed()
	}

	/// Wait for the stream to end, retaining the peer's stop code; see [`Finished::closed`].
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		self.half.stream.poll_closed(waiter)
	}

	/// The identity of this stream
	pub fn id(&self) -> stream::Id {
		self.half.stream.id
	}
}

impl Future for Finished {
	type Output = Result<Option<VarInt>, Error>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		this.park.poll(cx, |waiter| this.half.stream.poll_closed(waiter))
	}
}

impl Half {
	/// Check `offset` before taking the lock: kuic makes the same check, but panicking
	/// there poisons the lock, so every handle's drop panics again and aborts the process.
	fn own(&self, offset: &Offset) {
		assert!(
			offset.conn == self.stream.conn.stable_id() && offset.id == self.stream.id,
			"offset used on another stream"
		);
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf, fin: bool) -> Poll<Result<usize, Error>> {
		assert!(
			matches!(self.state, HalfState::Open(..)),
			"wrote to a stream after shutting it down"
		);
		let mut conn = self.stream.conn.state.lock();
		if let Some(x) = conn.error() {
			return Poll::Ready(Err(Error::Connection(x)));
		}
		let mut stream = conn.inner.send_stream(self.stream.id);
		let err = match ready!(stream.poll_write(waiter, buf)) {
			Ok(written) => {
				if fin && !buf.has_remaining() {
					// No STOP_SENDING can intervene between the write and FIN.
					let _ = stream.finish();
					self.state = HalfState::Finished;
				}
				return Poll::Ready(Ok(written));
			}
			// An open stream fails only once the peer stopped it or the connection was lost.
			Err(kuic::send::Error::Stopped(code)) => return Poll::Ready(Err(Error::Stopped(code))),
			Err(err) => err,
		};
		let lost = conn.error();
		// Panicking under the lock would poison it for every handle.
		drop(conn);
		match lost {
			Some(lost) => Poll::Ready(Err(Error::Connection(lost))),
			None => unreachable!("an open stream failed to write: {err:?}"),
		}
	}

	fn finish(&mut self) {
		let mut conn = self.stream.conn.state.lock();
		// A STOP_SENDING may have beaten us here, which `closed` reports.
		let _ = conn.inner.send_stream(self.stream.id).finish();
		self.state = HalfState::Finished;
	}

	fn reset(&mut self, offset: Option<Offset>, code: VarInt) {
		if let Some(offset) = &offset {
			self.own(offset);
		}
		self.state = HalfState::Reset;
		let mut conn = self.stream.conn.state.lock();
		let mut stream = conn.inner.send_stream(self.stream.id);
		let stopped = stream.stopped().ok().flatten();
		let reset = match offset {
			Some(offset) => stream.reset_at(offset.inner, code),
			None => stream.reset(code),
		};
		// Fails harmlessly once the connection is gone.
		if reset.is_ok() {
			let _ = self.stream.reset.set(stopped);
		}
	}

	fn set_deadline(&mut self, deadline: Option<Deadline>) {
		let deadline = deadline.map(|deadline| {
			if let Some(offset) = &deadline.offset {
				self.own(offset);
			}
			deadline.to_quic()
		});
		let mut conn = self.stream.conn.state.lock();
		// Fails harmlessly once the stream was reset, with nothing left to give up.
		let _ = conn.inner.send_stream(self.stream.id).set_deadline(deadline);
	}

	fn set_priority(&mut self, priority: i64) {
		let mut conn = self.stream.conn.state.lock();
		let _ = conn.inner.send_stream(self.stream.id).set_priority(priority);
	}

	fn priority(&self) -> i64 {
		let mut conn = self.stream.conn.state.lock();
		conn.inner.send_stream(self.stream.id).priority().unwrap_or_default()
	}

	fn offset(&self) -> Offset {
		let mut conn = self.stream.conn.state.lock();
		Offset {
			inner: conn.inner.send_stream(self.stream.id).offset(),
			conn: self.stream.conn.stable_id(),
			id: self.stream.id,
		}
	}

	fn observe_acks(&self, offset: Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		self.own(&offset);
		let mut conn = self.stream.conn.state.lock();
		conn.inner
			.send_stream(self.stream.id)
			.observe_acks(offset.inner, report);
	}

	/// How many leading bytes the peer acknowledged, each counted once.
	fn acked_len(&self) -> u64 {
		let mut conn = self.stream.conn.state.lock();
		conn.inner.send_stream(self.stream.id).acked_len()
	}

	/// How many leading bytes went out at least once.
	fn sent_len(&self) -> u64 {
		let mut conn = self.stream.conn.state.lock();
		conn.inner.send_stream(self.stream.id).sent_len()
	}

	/// Wait for the peer to acknowledge every byte before `offset`.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		self.own(&offset);
		let mut conn = self.stream.conn.state.lock();
		let mut stream = conn.inner.send_stream(self.stream.id);
		let err = match ready!(stream.poll_acked(waiter, offset.inner)) {
			Ok(()) => return Poll::Ready(Ok(())),
			// A stop fails the wait even for bytes the peer already acknowledged, which still count.
			Err(_) if stream.acked_len() >= u64::from(offset) => return Poll::Ready(Ok(())),
			Err(kuic::send::Error::Stopped(code)) => return Poll::Ready(Err(Error::Stopped(code))),
			Err(err) => err,
		};
		// A held stream is never released, and a reset consumes its handle, so only the peer's
		// stop or the connection's loss leaves its bytes unacknowledged.
		let lost = conn.error();
		// Panicking under the lock would poison it for every handle.
		drop(conn);
		match lost {
			Some(lost) => Poll::Ready(Err(Error::Connection(lost))),
			None => unreachable!("a held stream's acknowledgment failed while the connection lives: {err:?}"),
		}
	}

	fn set_group(&mut self, group: Option<&Group>) {
		let group = group.map(|group| group.id_on(&self.stream.conn.0));
		let mut conn = self.stream.conn.state.lock();
		let _ = conn.inner.send_stream(self.stream.id).set_group(group);
	}

	fn closed(&self) -> impl Future<Output = Result<Option<VarInt>, Error>> + Send + Sync + 'static {
		// Holding the stream keeps its ID, and so how it ended, until this future drops.
		let stream = self.stream.clone();
		kio::wait(move |waiter| stream.poll_closed(waiter))
	}
}

impl StreamRef {
	/// Wait for the peer to stop the stream, or for it to end otherwise
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		let mut conn = self.conn.state.lock();
		if let Some(&stopped) = self.reset.get() {
			return Poll::Ready(Ok(stopped));
		}
		let err = match ready!(conn.inner.send_stream(self.id).poll_stopped(waiter)) {
			Ok(stopped) => return Poll::Ready(Ok(stopped)),
			Err(err) => err,
		};
		// Only a released ID fails otherwise, which this stream holds until it drops.
		let lost = conn.error();
		drop(conn);
		match lost {
			Some(lost) => Poll::Ready(Err(Error::Connection(lost))),
			None => unreachable!("a held send stream failed to end: {err:?}"),
		}
	}
}

impl Drop for StreamRef {
	fn drop(&mut self) {
		if let Some(mut conn) = self.conn.state.lock_for_drop() {
			conn.inner.send_stream(self.id).release();
		}
	}
}

impl Drop for Half {
	fn drop(&mut self) {
		let Some(mut conn) = self.stream.conn.state.lock_for_drop() else {
			return;
		};
		if conn.is_lost() {
			return;
		}
		let mut stream = conn.inner.send_stream(self.stream.id);
		let stopped = stream.stopped().ok().flatten();
		let reset = match (&self.state, stopped) {
			(HalfState::Reset, _) => None,
			// Echo the code, as RFC 9000 section 3.5 asks, even after `finish`: the peer reads
			// nothing more, so retransmitting the rest is wasted.
			(_, Some(code)) => Some(stream.reset(code)),
			(HalfState::Finished, None) => None,
			(HalfState::Open(offset, code), None) => Some(match offset {
				Some(offset) => stream.reset_at(offset.inner, *code),
				None => stream.reset(*code),
			}),
		};
		if reset.is_some_and(|reset| reset.is_ok()) {
			let _ = self.stream.reset.set(stopped);
		}
		// `stream` releases the ID once this and every `closed` future dropped it, after the
		// lock here is let go.
	}
}

impl tokio::io::AsyncWrite for Stream {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, mut buf: &[u8]) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		this.park.poll(cx, |waiter| {
			if !matches!(this.half.state, HalfState::Open(..)) {
				return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
			}
			this.half.poll_write(waiter, &mut buf, false).map_err(Into::into)
		})
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		if matches!(this.half.state, HalfState::Open(..)) {
			this.half.finish();
		}
		Poll::Ready(Ok(()))
	}
}

/// A position in a [`Stream`]'s data, minted by [`Stream::offset()`] and good only on that
/// stream, so it is never past the data written
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offset {
	inner: kuic::send::Offset,
	/// The connection's [`ConnectionRef::stable_id`], checked before taking its lock.
	conn: usize,
	id: stream::Id,
}

impl From<Offset> for u64 {
	fn from(offset: Offset) -> Self {
		offset.inner.into()
	}
}

/// When an outgoing stream is given up, and the reset that does so; see [`Stream::set_deadline`]
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Deadline {
	/// When data stops being worth anything to the peer: what would arrive later is not sent
	pub at: Instant,
	/// The code of the reset, which the writer also sees the stream stopped with
	pub code: VarInt,
	/// The end of the prefix the reset still delivers, as [`Stream::reset_at`] does, or `None` to
	/// keep nothing
	pub offset: Option<Offset>,
}

impl Deadline {
	/// Give the stream up once its data can't arrive by `at`, resetting it with `code`
	pub fn new(at: Instant, code: VarInt) -> Self {
		Self { at, code, offset: None }
	}

	fn to_quic(self) -> kuic::send::Deadline {
		let mut deadline = kuic::send::Deadline::new(self.at, self.code);
		deadline.offset = self.offset.map(|offset| offset.inner);
		deadline
	}
}

/// How an outgoing stream or datagram is scheduled: its [`Group`] and priority
#[derive(Debug, Default, Clone, Copy)]
pub struct Options<'a> {
	/// The group it joins, or `None` to go before every group
	pub group: Option<&'a Group>,
	/// Its priority within the group, or among the ungrouped streams and datagrams
	pub priority: i64,
}

impl<'a> Options<'a> {
	/// The options as `conn` knows them.
	///
	/// # Panics
	/// - when the group belongs to another connection
	pub(crate) fn to_quic(self, conn: &ConnectionInner) -> kuic::send::Options<'a> {
		kuic::send::Options {
			group: self.group.map(|group| group.id_on(conn)),
			priority: self.priority,
		}
	}
}

/// A send group on a [`Connection`](crate::quic::driver::connection::Connection)
///
/// Streams that [join](Stream::set_group) a group share bytes with the connection's other
/// groups: a higher priority group preempts every lower one, and groups of equal priority get an
/// equal share of bytes however many streams each has queued. A stream's own priority orders it
/// only against the group's other streams, and a datagram sent in the group is ordered among
/// them by its priority. Streams and datagrams outside any group go before every group. See
/// [`kuic::send::Groups`].
///
/// Clones share one group, released once the last clone is dropped and its streams finish
/// and its datagrams are sent. A group does not keep its connection open.
#[derive(Debug, Clone)]
pub struct Group(Arc<GroupInner>);

#[derive(Debug)]
struct GroupInner {
	conn: Arc<ConnectionInner>,
	group: Option<kuic::send::Group>,
}

impl Group {
	pub(crate) fn new(conn: Arc<ConnectionInner>, priority: i64) -> Self {
		let group = conn.state.lock().inner.send_groups().open(priority);
		Self(Arc::new(GroupInner {
			conn,
			group: Some(group),
		}))
	}

	/// Change the group's priority, moving any data it has queued along with it
	pub fn set_priority(&self, priority: i64) {
		let mut conn = self.0.conn.state.lock();
		conn.inner.send_groups().set_priority(self.id(), priority);
	}

	/// The group's priority
	pub fn priority(&self) -> i64 {
		let mut conn = self.0.conn.state.lock();
		conn.inner.send_groups().priority(self.id())
	}

	/// The group as the connection knows it, which refuses it on any other connection.
	fn id(&self) -> &kuic::send::Group {
		self.0.group.as_ref().expect("only taken on drop")
	}

	/// The group as `conn` knows it.
	///
	/// Call it before taking `conn`'s lock: kuic makes the same check, but panicking
	/// there poisons the lock, so every handle's drop panics again and aborts the process.
	///
	/// # Panics
	/// - when the group belongs to another connection
	pub(crate) fn id_on(&self, conn: &ConnectionInner) -> &kuic::send::Group {
		assert!(
			std::ptr::eq(&*self.0.conn, conn),
			"send group used on another connection"
		);
		self.id()
	}
}

impl Drop for GroupInner {
	fn drop(&mut self) {
		if let Some(group) = self.group.take()
			&& let Some(mut conn) = self.conn.state.lock_for_drop()
		{
			conn.inner.send_groups().close(group);
		}
	}
}

/// Errors from sending on a stream
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The peer is no longer accepting data on this stream
	///
	/// Carries an application-defined error code.
	#[error("sending stopped by peer: error {0}")]
	Stopped(VarInt),
	/// The connection was lost
	#[error("connection lost: {0}")]
	Connection(#[from] ConnectionError),
}

impl From<Error> for io::Error {
	fn from(x: Error) -> Self {
		let kind = match x {
			Error::Stopped(_) => io::ErrorKind::ConnectionReset,
			Error::Connection(_) => io::ErrorKind::NotConnected,
		};
		Self::new(kind, x)
	}
}
