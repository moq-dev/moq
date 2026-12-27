use std::{
	fmt::Debug,
	task::{Poll, ready},
};

use bytes::{Buf, Bytes};

use crate::{
	Error, StreamError,
	coding::*,
	transport::{
		boxed::Shaper,
		poll::{Lease, RecvStream},
	},
};

/// A reader for decoding messages from a stream.
///
/// The `poll_*` methods are the implementation; the `async` methods are thin
/// wrappers, so the reader can be driven from another poll function without
/// pinning a future. Unconsumed bytes stay leased in the transport, which counts them
/// against its flow control until each unit is complete, so a `Pending` (or a cancelled
/// wrapper) never desynchronizes the stream and a parked reader holds no memory of its own.
pub struct Reader<S: RecvStream, V> {
	stream: Stopping<S>,
	version: V,
	/// How many bytes the last short decode needed, so the retry waits for all of them
	/// instead of waking once per chunk.
	want: usize,
	/// A contiguous copy of a message that spans transport chunks, empty between decodes.
	scratch: Vec<u8>,
	/// Bytes taken into a frame's unsealed segment, whose receive credit returns once it seals.
	unreleased: u64,
	/// The declared size of the last frame admitted. A group pauses when its next frame does
	/// not fit, up to a frame short of its window, so the stream's credit stops that short
	/// too, judging the next frame by this one.
	frame: u64,
	credit: Credit,
	pub(super) log: crate::transport::boxed::ControlLog,
	stats: crate::stats::Session,
	/// Whether the transport evicted the stream here: the error it read is this side's
	/// decision, not a code the peer reset it with.
	evicted: bool,
}

/// Whether reading a shaped stream returns its receive credit to the peer.
enum Credit {
	/// Reads return credit, up to the window last set.
	Open,
	/// The group's writer is too far ahead of its fastest reader, so what was already granted
	/// drains and nothing more is granted. Any read first looks at the gate, so a stream waiting
	/// for its next header reopens without its group's writer.
	Paused(Box<Paused>),
}

struct Paused {
	gate: crate::group::Gate,
	/// Sizes the window once the gate opens, its `current` tracking the one in effect.
	shaper: Shaper,
}

impl Credit {
	/// Hand `lease` back, returning the connection's credit for what was taken from it. While
	/// paused, the peer may send nothing more on the stream for it.
	fn release(&mut self, mut lease: impl Lease) {
		if let Self::Paused(paused) = self {
			lease.set_window(0);
			paused.shaper.current = 0;
		}
		lease.release();
	}
}

/// A receive stream that a drop stops with [`StreamError::Cancel`], the code a dropped
/// [`Writer`] resets with: a requester walking away is no fault. Left to itself, the
/// transport stops a dropped stream with 0, which the stream registries read as
/// [`StreamError::Internal`].
struct Stopping<S: RecvStream> {
	stream: S,
	/// Whether an explicit stop already chose the code.
	stopped: bool,
}

impl<S: RecvStream> Stopping<S> {
	fn stop(&mut self, code: u32) {
		self.stopped = true;
		self.stream.stop(code);
	}
}

impl<S: RecvStream> std::ops::Deref for Stopping<S> {
	type Target = S;

	fn deref(&self) -> &S {
		&self.stream
	}
}

impl<S: RecvStream> std::ops::DerefMut for Stopping<S> {
	fn deref_mut(&mut self) -> &mut S {
		&mut self.stream
	}
}

impl<S: RecvStream> Drop for Stopping<S> {
	fn drop(&mut self) {
		if self.stopped {
			return;
		}
		// A FIN already here leaves nothing to stop, though the reader never got to it, and a
		// stream already failed is left to the transport's own drop.
		let open = match self.stream.poll_lease(&kio::Waiter::noop(), 1) {
			Poll::Ready(Ok(lease)) => !lease.is_fin(),
			Poll::Ready(Err(_)) => false,
			Poll::Pending => true,
		};
		if open {
			// Drop cannot add the version bound. Both protocol registries use the same cancel code.
			self.stream.stop(StreamError::Cancel.to_code());
		}
	}
}

/// Read a transport failure as an [`Error`], noting when it was this side's eviction.
fn read_error<V: StreamCodes, E: crate::transport::Error>(
	version: &V,
	evicted: &mut bool,
	log: &crate::transport::boxed::ControlLog,
	err: E,
) -> Error {
	*evicted |= err.close_kind() == crate::transport::CloseKind::Evicted;
	version.transport_error_with(err, |err| log.report(err))
}

/// How much payload may pile up behind a parked consumer before
/// [`Reader::poll_read_frame`] wakes it, even while the transport keeps handing over
/// ready chunks.
///
/// The loop's natural boundary is `Pending`, but that is a bound on the transport, not
/// on time: a sender at line rate can keep it `Ready` for as long as it likes, and on a
/// multi-threaded runtime a consumer on another worker would sit idle behind bytes that
/// have already arrived. The value is a trade-off rather than a derived limit, big
/// enough that an ordinary burst is still one wake.
const WAKE_BUDGET: usize = 64 * 1024;

/// How a [`Reader`] read ended, told apart where the reader knows which it was, so a caller
/// never has to match an [`Error`] to tell a cut stream from malformed bytes.
#[derive(Debug)]
pub(crate) enum Recv<T> {
	/// The next message.
	Message(T),
	/// The stream finished cleanly between messages.
	Ended,
	/// The transport stopped the read.
	Reset(Error, ResetKind),
	/// The peer sent FIN inside a message.
	Truncated(Error),
	/// The bytes are not a valid message.
	Malformed(DecodeError),
}

/// Which transport scope supplied a read failure, before mapping its code.
#[derive(Debug)]
pub(crate) enum ResetKind {
	Session,
	Stream(u32),
	Transport,
}

/// Why a read gave up, before a caller picks [`Recv`] or an [`Error`].
enum Fault {
	Ended,
	Truncated,
	Reset(Error, ResetKind),
	Malformed(DecodeError),
}

impl From<Fault> for Error {
	fn from(fault: Fault) -> Self {
		match fault {
			Fault::Ended | Fault::Truncated => DecodeError::Short.into(),
			Fault::Reset(err, _) => err,
			Fault::Malformed(err) => err.into(),
		}
	}
}

/// A stream ingest may stop reading to pace a group's writer, which holds its receive
/// credit meanwhile.
pub(crate) trait Pause {
	/// How far the group's writer reads this stream ahead of its fastest reader before
	/// pausing: the stream's receive credit, capped at the live tail's ahead half (see
	/// [`crate::model::pace::window`]). A stream outside any session takes the cap.
	fn window(&mut self) -> u64 {
		crate::model::pace::AHEAD
	}

	/// Let the peer send only what the group's writer has `room` for, at least the `unsealed`
	/// rest of the segment being written, so the stream holds little once it pauses; `None`
	/// while no reader holds the writer back.
	fn shape(&mut self, _room: Option<u64>, _unsealed: u64) {}

	/// What [`Self::shape`] would set, for a lease to set as it is handed back: the stream is
	/// borrowed while one is out. Read after [`Self::window`].
	fn shaper(&mut self) -> Shaper {
		Shaper::default()
	}

	/// Note the window a lease set from [`Self::shaper`], as [`Self::shape`] would have.
	fn shaped(&mut self, _window: u64) {}

	/// Reserve the credit this stream holds while paused, returning whether it may pause, when
	/// [`Self::shaper`] is inactive. A stream outside any session always may.
	fn pause(&mut self) -> bool {
		true
	}

	/// Grant the peer nothing more, and let the transport evict the stream over unread bytes,
	/// until it is next read.
	fn park(&mut self) {}

	/// Return what [`Self::pause`] reserved, as the stream is read again.
	fn resume(&mut self) {}
}

impl Pause for crate::transport::boxed::RecvStream {
	fn window(&mut self) -> u64 {
		crate::transport::boxed::RecvStream::window(self)
	}

	fn shape(&mut self, room: Option<u64>, unsealed: u64) {
		crate::transport::boxed::RecvStream::shape(self, room, unsealed)
	}

	fn shaper(&mut self) -> Shaper {
		crate::transport::boxed::RecvStream::shaper(self)
	}

	fn shaped(&mut self, window: u64) {
		crate::transport::boxed::RecvStream::shaped(self, window)
	}

	fn pause(&mut self) -> bool {
		crate::transport::boxed::RecvStream::pause(self)
	}

	fn park(&mut self) {
		crate::transport::boxed::RecvStream::park(self)
	}

	fn resume(&mut self) {
		crate::transport::boxed::RecvStream::resume(self)
	}
}

impl<T> Pause for crate::transport::poll::Buffered<T> {}

/// The largest frame [`Reader::poll_read_frame`] copies out of a chunk holding all of it,
/// rather than caching the chunk as it arrived.
///
/// A transport hands over slices of its receive allocations: a QUIC datagram, or a whole
/// receive batch of them. A frame that arrives in one such slice and is cached as-is keeps
/// that allocation alive, the other frames' bytes included, while the cache bills only the
/// frame. This covers a QUIC datagram's stream payload (about 1.45 KB at the default
/// `max_udp_payload_size`), not a jumbo path's, so a larger frame from the in-memory
/// transport still crosses as the publisher's allocation.
const COPY_WHOLE: usize = 2 * 1024;

/// The largest [`Reader::scratch`] kept between decodes; one past this is freed.
const SCRATCH_KEEP: usize = 64 * 1024;

impl<S: RecvStream, V: StreamCodes> Reader<S, V> {
	pub fn new(stream: S, version: V) -> Self {
		Self {
			stream: Stopping { stream, stopped: false },
			version,
			want: 0,
			scratch: Vec::new(),
			unreleased: 0,
			frame: 0,
			credit: Credit::Open,
			log: Default::default(),
			stats: Default::default(),
			evicted: false,
		}
	}

	/// Whether the transport evicted this stream, so its error is this side's decision rather
	/// than the peer's reset.
	pub(crate) fn evicted(&self) -> bool {
		self.evicted
	}

	pub(crate) fn with_stats(mut self, stats: &crate::stats::Session) -> Self {
		self.stats = stats.clone();
		self
	}

	/// Where control messages read here are counted.
	pub(crate) fn stats(&self) -> &crate::stats::Session {
		&self.stats
	}

	/// Return a paused stream's credit once its group's writer may go on, waking `waiter` when
	/// it may otherwise: the peer needs credit to send whatever is read next.
	fn reopen(&mut self, waiter: &kio::Waiter) {
		let Credit::Paused(paused) = &self.credit else {
			return;
		};
		if paused.gate.poll(waiter).is_pending() {
			return;
		}
		let room = paused.gate.room().map(|room| room.saturating_sub(self.frame));
		let window = paused.shaper.window(room, 0);
		self.credit = Credit::Open;
		if let Some(window) = window {
			self.stream.set_window(window);
		}
	}

	/// Poll the stream for a lease of at least `want` bytes, which goes back through the
	/// [`Credit`] beside it once bytes are taken.
	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<(S::Lease<'_>, &mut Credit), Error>> {
		self.reopen(waiter);
		let (version, evicted) = (&self.version, &mut self.evicted);
		self.stream
			.poll_lease(waiter, want)
			.map_ok(|lease| (lease, &mut self.credit))
			.map_err(|err| read_error(version, evicted, &self.log, err))
	}

	/// Poll `decode` against the leased bytes, leasing more until it stops coming up
	/// short. `consume` releases what it read; otherwise the bytes stay for the next read.
	fn poll_with<T>(
		&mut self,
		waiter: &kio::Waiter,
		consume: bool,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<T, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with_sized(waiter, consume, decode).map_ok(|(value, _)| value)
	}

	/// [`Self::poll_with`], also returning how many bytes the value took.
	fn poll_with_sized<T>(
		&mut self,
		waiter: &kio::Waiter,
		consume: bool,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<(T, usize), Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_fault(waiter, consume, false, decode).map_err(Error::from)
	}

	/// [`Self::poll_with_sized`], keeping a reset apart from malformed bytes.
	fn poll_fault<T>(
		&mut self,
		waiter: &kio::Waiter,
		consume: bool,
		optional: bool,
		mut decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<(T, usize), Fault>>
	where
		V: Into<Form> + Copy,
	{
		self.reopen(waiter);
		let form = self.version.into();
		loop {
			let want = self.want.max(1);
			let (version, evicted) = (&self.version, &mut self.evicted);
			let mut lease = ready!(self.stream.poll_lease(waiter, want)).map_err(|err| {
				use crate::transport::Error as _;
				let kind = if err.session_error().is_some() {
					ResetKind::Session
				} else if let Some(code) = err.stream_error() {
					ResetKind::Stream(code)
				} else {
					ResetKind::Transport
				};
				Fault::Reset(read_error(version, evicted, &self.log, err), kind)
			})?;
			if optional && !lease.has_remaining() {
				lease.release();
				return Poll::Ready(Err(Fault::Ended));
			}

			// Decode against the first chunk, or a copy of as much as the last attempt needed
			// when that spans chunks. Only a message cut across chunks pays for the copy.
			let mut size = lease.chunk().len().max(want.min(lease.remaining()));
			loop {
				let chunk = lease.chunk();
				let buf: &[u8] = match chunk.len() >= size {
					true => chunk,
					false => {
						self.scratch.clear();
						for chunk in lease.chunks() {
							let take = chunk.len().min(size - self.scratch.len());
							self.scratch.extend_from_slice(&chunk[..take]);
							if self.scratch.len() == size {
								break;
							}
						}
						&self.scratch
					}
				};

				let mut r = Decoder::new(buf, form);
				let need = match decode(&mut r) {
					Ok(value) => {
						let used = buf.len() - r.remaining();
						let control = r.control.map(|class| (class, used - r.uncounted));
						self.want = 0;
						if self.scratch.capacity() > SCRATCH_KEEP {
							self.scratch = Vec::new();
						}
						if consume {
							// Counted only once the bytes are released, so a peek or a retry
							// after a short read never counts the same message twice.
							if let Some((class, size)) = control {
								self.stats.control(class, size, true);
							}
							lease.advance(used);
							self.credit.release(lease);
						}
						return Poll::Ready(Ok((value, used)));
					}
					// A short read inside a complete body is malformed, but reports what it
					// needed from the body, so always ask for at least one byte more.
					Err(DecodeError::Short) => r.need().max(buf.len() + 1),
					Err(e) => return Poll::Ready(Err(Fault::Malformed(e))),
				};

				if need <= lease.remaining() {
					size = need;
					continue;
				}
				// Stream closed while we still need more data.
				if lease.is_fin() {
					return Poll::Ready(Err(Fault::Truncated));
				}
				self.want = need;
				// The lease keeps every byte for the retry, which copies them again, so a
				// parked reader holds no more of its own than an idle one.
				if self.scratch.capacity() > SCRATCH_KEEP {
					self.scratch = Vec::new();
				}
				break;
			}
		}
	}

	/// [`Self::poll_with`], or `None` if the stream closes cleanly before any byte.
	fn poll_with_maybe<T>(
		&mut self,
		waiter: &kio::Waiter,
		consume: bool,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<Option<T>, Error>>
	where
		V: Into<Form> + Copy,
	{
		if !ready!(self.poll_has_more(waiter))? {
			return Poll::Ready(Ok(None));
		}

		self.poll_with(waiter, consume, decode).map_ok(Some)
	}

	/// The next message on the stream.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_decode<T: for<'a> Decode<'a, V> + Debug>(&mut self, waiter: &kio::Waiter) -> Poll<Result<T, Error>>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.poll_with(waiter, true, |r| T::decode(r, version))
	}

	/// [`Self::poll_decode`], also returning the bytes it consumed, for a handshake to
	/// count once the session's stats are known.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(crate) fn poll_decode_sized<T: for<'a> Decode<'a, V> + Debug>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<(T, usize), Error>>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.poll_with_sized(waiter, true, |r| T::decode(r, version))
	}

	/// The next message, or `None` if the stream closes cleanly first.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_decode_maybe<T: for<'a> Decode<'a, V> + Debug>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<T>, Error>>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.poll_with_maybe(waiter, true, |r| T::decode(r, version))
	}

	/// The next message, or how the stream ended instead.
	pub(crate) fn poll_recv<T: for<'a> Decode<'a, V> + Debug>(&mut self, waiter: &kio::Waiter) -> Poll<Recv<T>>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.poll_recv_with(waiter, |r| T::decode(r, version))
	}

	/// Receive a message whose decoder borrows fields or uses session bounds.
	pub(crate) fn poll_recv_with<T: Debug>(
		&mut self,
		waiter: &kio::Waiter,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Recv<T>>
	where
		V: Into<Form> + Copy,
	{
		Poll::Ready(match ready!(self.poll_fault(waiter, true, true, decode)) {
			Ok((message, _)) => Recv::Message(message),
			Err(Fault::Ended) => Recv::Ended,
			Err(Fault::Truncated) => Recv::Truncated(DecodeError::Short.into()),
			Err(Fault::Reset(err, kind)) => Recv::Reset(err.beyond_group(), kind),
			Err(Fault::Malformed(err)) => Recv::Malformed(err),
		})
	}

	/// The next message without consuming it, or `None` if the stream closes cleanly first.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_decode_peek_maybe<T: for<'a> Decode<'a, V> + Debug>(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<T>, Error>>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.poll_with_maybe(waiter, false, |r| T::decode(r, version))
	}

	/// The next varint on the stream.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_varint(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with(waiter, true, |r| r.varint())
	}

	/// The next varint, or `None` if the stream closes cleanly first.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_varint_maybe(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<u64>, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with_maybe(waiter, true, |r| r.varint())
	}

	/// The next varint without consuming it, or `None` if the stream closes cleanly first.
	pub fn poll_varint_peek_maybe(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<u64>, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with_maybe(waiter, false, |r| r.varint())
	}

	/// The next varint without consuming it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_varint_peek(&mut self, waiter: &kio::Waiter) -> Poll<Result<u64, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with(waiter, false, |r| r.varint())
	}

	/// Poll for the next chunk of up to `max` bytes, or `None` once the stream finished.
	/// Its credit returns as it is read, since no group holds it.
	pub fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
		self.want = 0;
		if let Credit::Paused(paused) = std::mem::replace(&mut self.credit, Credit::Open) {
			self.stream.set_window(paused.shaper.stream);
		}
		let (version, evicted) = (&self.version, &mut self.evicted);
		self.stream
			.poll_read_chunk(waiter, max)
			.map_err(|err| read_error(version, evicted, &self.log, err))
	}

	/// Poll until the stream finishes, discarding everything on it. Reading rather than
	/// stopping returns credit as each chunk arrives, so a peer probing for bandwidth gets
	/// the throughput it measures, yet a peer keeping chunks ready never holds the task.
	pub(crate) fn poll_discard(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let mut budget = kio::coop::Budget::new(32);
		loop {
			ready!(budget.poll_yield(waiter));
			if ready!(self.poll_read_chunk(waiter, usize::MAX))?.is_none() {
				return Poll::Ready(Ok(()));
			}
		}
	}

	/// Fill a frame's payload from the stream, returning `Pending` once it would block or
	/// the group's writer is paced by its fastest reader (see
	/// [`crate::frame::Producer::poll_ready`]) and the stream may pause (see [`Pause`]).
	///
	/// The payload reaches the frame as it arrives, but keeps its receive credit until the
	/// segment it lands in seals, so an incomplete frame holds at most one segment of the
	/// receive window however large it is. A paused stream whose credit is shaped still drains
	/// what the peer was already granted, giving back its share of the connection's credit as it
	/// goes and granting nothing more on the stream.
	///
	/// `Ready(Ok(()))` means the frame is full and the caller should commit it; an error
	/// means the caller should abort it. Either way the frame is untouched otherwise, so
	/// the caller keeps ownership of the commit/abort decision.
	///
	/// Consumers are woken where the loop yields rather than once per chunk. The wire
	/// hands over everything it has already buffered in one turn, and each wake pays a
	/// group lock and a clock read, so the intermediate ones mostly publish bytes the
	/// consumer is about to be handed anyway. Pairing the deferred
	/// [`frame::Producer::write_deferred`] with its wake is this function's job precisely
	/// because it owns the only `Pending` it can return; the other two exits are woken
	/// by the caller's `finish` (which stamps and publishes the frame) or `abort` (which
	/// fails the group). [`WAKE_BUDGET`] bounds the wait in between.
	pub(crate) fn poll_read_frame(
		&mut self,
		waiter: &kio::Waiter,
		frame: &mut crate::frame::Producer,
	) -> Poll<Result<(), Error>>
	where
		S: Pause,
	{
		self.want = 0;
		let mut owed = 0;

		let result = loop {
			// A writer too far ahead of the group's fastest reader stops the peer, so flow
			// control pushes back upstream. One partway into a segment reads on to its seal
			// first, so a paused stream never holds a segment's credit.
			let window = self.stream.window();
			let paced = match self.unreleased {
				0 => match frame.poll_ready(waiter, window) {
					Poll::Ready(()) => {
						self.unpause(frame.room(window, 0), frame.unsealed() as u64);
						Poll::Ready(Ok(()))
					}
					// Admission already made room for all of the frame.
					Poll::Pending => self.poll_paused(waiter, frame.group(), window, true),
				},
				_ => Poll::Ready(Ok(())),
			};
			// Read here, as a lease borrows the stream.
			let shaper = self.stream.shaper();
			let mut lease = match match paced {
				// The stream alone, so `unreleased` can count while the lease is out.
				Poll::Ready(Ok(())) => {
					let (version, evicted) = (&self.version, &mut self.evicted);
					self.stream
						.poll_lease(waiter, frame.remaining().min(1))
						.map_err(|err| read_error(version, evicted, &self.log, err))
				}
				Poll::Ready(Err(err)) => break Err(err),
				Poll::Pending => Poll::Pending,
			} {
				Poll::Pending => {
					if owed > 0 {
						frame.notify();
					}
					return Poll::Pending;
				}
				Poll::Ready(Ok(lease)) => lease,
				Poll::Ready(Err(err)) => break Err(err),
			};

			// One chunk per lease: a lease may hold the transport's lock, so the frame is
			// written, and its consumers woken, only once the lease is gone. A chunk holding
			// the rest of the frame is taken whole, so a large frame delivered in one piece
			// keeps its allocation, and one of at most [`COPY_WHOLE`] is copied out of it;
			// any other stops where the segment being written seals.
			let remaining = frame.remaining();
			let take = match lease.chunk().len() >= remaining {
				true => remaining,
				false => lease.chunk().len().min(frame.unsealed()),
			};
			let chunk = match take as u64 == frame.size && take <= COPY_WHOLE {
				true => {
					let chunk = Bytes::copy_from_slice(&lease.chunk()[..take]);
					lease.advance(take);
					chunk
				}
				false => lease.copy_to_bytes(take),
			};
			let complete = chunk.len() == remaining;
			let ended = lease.is_fin() && !lease.has_remaining();
			// The transport grants credit from what was taken when it next sends, so the window
			// is sized to the room once the chunk is in, and set as the lease goes back: a
			// shrink after it could lose the race to a grant from the old window.
			let shaped = match (chunk.is_empty(), &self.credit) {
				(true, _) => None,
				(false, Credit::Paused(_)) => Some(0),
				(false, Credit::Open) => {
					let room = frame
						.room(window, chunk.len())
						.map(|room| room.saturating_sub(self.frame));
					shaper.window(room, frame.unsealed_after(chunk.len()) as u64)
				}
			};
			if let Some(window) = shaped {
				lease.set_window(window);
			}
			// Every byte of the segment is in hand, so its credit returns, or the stream is
			// paused, so only the connection's does.
			if complete || chunk.len() == frame.unsealed() || matches!(self.credit, Credit::Paused(_)) {
				self.credit.release(lease);
				self.unreleased = 0;
			} else {
				drop(lease);
				self.unreleased += chunk.len() as u64;
			}
			if let Some(window) = shaped {
				self.stream.shaped(window);
			}

			if !chunk.is_empty() {
				owed += chunk.len();
				if let Err(err) = frame.write_deferred(chunk) {
					return Poll::Ready(Err(err));
				}
				if owed >= WAKE_BUDGET {
					frame.notify();
					owed = 0;
				}
			}
			if complete {
				break Ok(());
			}
			// A FIN mid-payload: the declared size never arrived.
			if ended {
				break Err(Error::WrongSize);
			}
		};

		Poll::Ready(result)
	}

	/// Poll until `group`'s writer may admit the frame `header` opens from this stream: until
	/// that leaves no byte its fastest reader has yet to take for the live tail to shed.
	///
	/// Pacing before the frame exists matters because admitting it trims the tail to fit
	/// its declared size, so a large frame would otherwise shed what that reader still wants.
	/// One the tail has room for anyway is admitted, so what the peer was already granted
	/// drains into the group rather than holding the connection's credit.
	/// An error means the stream failed while paused.
	pub(crate) fn poll_admit(
		&mut self,
		waiter: &kio::Waiter,
		group: &crate::recv::Group,
		header: &crate::frame::Header,
	) -> Poll<Result<(), Error>>
	where
		S: Pause,
	{
		self.frame = group.payload(header);
		let window = self.stream.window();
		if group.poll_admit(waiter, header, window).is_pending() {
			return self.poll_paused(waiter, group.writer(), window, group.fits(header));
		}
		self.unpause(group.room(window), 0);
		Poll::Ready(Ok(()))
	}

	/// The group's pace gate is open: size the stream's credit to the `room` its writer has left,
	/// at least the `unsealed` rest of its segment.
	fn unpause(&mut self, room: Option<u64>, unsealed: u64)
	where
		S: Pause,
	{
		if let Credit::Paused(paused) = std::mem::replace(&mut self.credit, Credit::Open) {
			self.stream.shaped(paused.shaper.current);
		}
		self.stream.resume();
		let room = room.map(|room| room.saturating_sub(self.frame));
		self.stream.shape(room, unsealed);
	}

	/// The pace gate `group` closes at `window` is shut and wakes `waiter`: ready to read on
	/// regardless, or once the stream fails while left unread.
	///
	/// A stream whose credit is shaped grants nothing more until the gate opens. It is still
	/// read while what it was granted `fits` the group's tail, and otherwise waits here, for the
	/// transport to evict if its connection needs the credit. Any other stream waits here if the
	/// session has room for the credit it holds meanwhile (see [`Pause`]), or else reads on, and
	/// the group sheds.
	fn poll_paused(
		&mut self,
		waiter: &kio::Waiter,
		group: &crate::group::Producer,
		window: u64,
		fits: bool,
	) -> Poll<Result<(), Error>>
	where
		S: Pause,
	{
		let shaper = self.stream.shaper();
		if shaper.active {
			if let Credit::Open = self.credit {
				let gate = group.gate(window);
				self.credit = Credit::Paused(Box::new(Paused { gate, shaper }));
			}
			if fits {
				return Poll::Ready(Ok(()));
			}
			// Set directly only on a stream left unread: it may be evicted on the spot.
			if let Credit::Paused(paused) = &mut self.credit
				&& paused.shaper.current > 0
			{
				paused.shaper.current = 0;
				self.stream.set_window(0);
			}
		} else if !self.stream.pause() {
			return Poll::Ready(Ok(()));
		}
		self.poll_reset(waiter).map(Err)
	}

	/// Poll for exactly `size` bytes.
	pub fn poll_read_exact(&mut self, waiter: &kio::Waiter, size: usize) -> Poll<Result<Bytes, Error>> {
		self.want = 0;
		let (mut lease, credit) = ready!(self.poll_lease(waiter, size))?;
		if lease.remaining() < size {
			return Poll::Ready(Err(DecodeError::Short.into()));
		}
		let bytes = lease.copy_to_bytes(size);
		credit.release(lease);
		Poll::Ready(Ok(bytes))
	}

	/// Poll until the stream is closed, erroring if there are any additional bytes.
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if ready!(self.poll_has_more(waiter))? {
			return Poll::Ready(Err(DecodeError::Short.into()));
		}

		Poll::Ready(Ok(()))
	}

	/// Discard `*remaining` bytes from the stream without copying or allocating.
	pub(crate) fn poll_skip(&mut self, waiter: &kio::Waiter, remaining: &mut u64) -> Poll<Result<(), Error>> {
		self.want = 0;
		while *remaining > 0 {
			let (mut lease, credit) = ready!(self.poll_lease(waiter, 1))?;
			let available = lease.remaining() as u64;
			if available == 0 {
				return Poll::Ready(Err(DecodeError::Short.into()));
			}
			let take = (*remaining).min(available) as usize;
			lease.advance(take);
			credit.release(lease);
			*remaining -= take as u64;
		}
		Poll::Ready(Ok(()))
	}

	/// Poll for whether data is available on the stream: `false` once it finishes.
	pub(crate) fn poll_has_more(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, Error>> {
		let (lease, _) = ready!(self.poll_lease(waiter, 1))?;
		if lease.has_remaining() {
			return Poll::Ready(Ok(true));
		}
		lease.release();
		Poll::Ready(Ok(false))
	}

	/// Poll until the stream fails without reading it: reset, evicted, or its session closed.
	/// For a stream left unread until a control message says how to read it, so a failure
	/// still ends it. See [`RecvStream::poll_reset`].
	pub(crate) fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		let err = ready!(self.stream.poll_reset(waiter));
		Poll::Ready(read_error(&self.version, &mut self.evicted, &self.log, err))
	}

	/// Leave the stream unread for now, granting the peer nothing more and letting the transport
	/// evict it first under pressure. The next read takes it up again.
	pub(crate) fn park(&mut self)
	where
		S: Pause,
	{
		self.stream.park();
	}

	/// Rank the stream for eviction under receive pressure. See [`RecvStream::set_priority`].
	pub fn set_priority(&mut self, priority: i64) {
		self.stream.set_priority(priority);
	}

	/// Abort the stream with the given error.
	pub fn abort(&mut self, err: impl Into<StreamError>) {
		// STOP_SENDING is a stream operation, so it carries a stream code from the
		// negotiated protocol's registry. A session code, or the other protocol's, would be
		// read against the wrong table and mean something else.
		self.stream.stop(self.version.encode_stream_code(&err.into()));
	}

	/// Send STOP_SENDING with `code`, for a condition no [`StreamError`] names, which the
	/// caller has already looked up in the negotiated protocol's registry.
	pub(crate) fn stop(&mut self, code: u32) {
		self.stream.stop(code);
	}

	/// Cast the reader to a different version, used during version negotiation.
	pub fn with_version<V2>(self, version: V2) -> Reader<S, V2> {
		Reader {
			stream: self.stream,
			version,
			want: self.want,
			scratch: self.scratch,
			unreleased: self.unreleased,
			frame: self.frame,
			credit: self.credit,
			log: self.log,
			stats: self.stats,
			evicted: self.evicted,
		}
	}
}

#[cfg(test)]
mod tests;
