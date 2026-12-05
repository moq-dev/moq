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
	stream: S,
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
	stats: crate::stats::Session,
	/// Whether the transport evicted the stream here: the error it read is this side's
	/// decision, not a code the peer reset it with.
	evicted: bool,
}

/// Read a transport failure as an [`Error`], noting when it was this side's eviction.
fn read_error<V: StreamCodes, E: crate::transport::Error>(version: &V, evicted: &mut bool, err: E) -> Error {
	*evicted |= err.close_kind() == crate::transport::CloseKind::Evicted;
	version.transport_error(err)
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
pub(crate) enum Recv<T> {
	/// The next message.
	Message(T),
	/// The stream finished cleanly between messages.
	Ended,
	/// The stream was reset, or finished inside a message: the reason it gave.
	Reset(Error),
	/// The bytes are not a valid message.
	Malformed(DecodeError),
}

/// Why a read gave up, before a caller picks [`Recv`] or an [`Error`].
enum Fault {
	Reset(Error),
	Malformed(DecodeError),
}

impl From<Fault> for Error {
	fn from(fault: Fault) -> Self {
		match fault {
			Fault::Reset(err) => err,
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

	/// Reserve the credit this stream holds while paused, returning whether it may pause. A
	/// stream outside any session always may.
	fn pause(&mut self) -> bool {
		true
	}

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
			stream,
			version,
			want: 0,
			scratch: Vec::new(),
			unreleased: 0,
			frame: 0,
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

	/// Poll the stream for a lease of at least `want` bytes.
	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<S::Lease<'_>, Error>> {
		let (version, evicted) = (&self.version, &mut self.evicted);
		self.stream
			.poll_lease(waiter, want)
			.map_err(|err| read_error(version, evicted, err))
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
		self.poll_fault(waiter, consume, decode).map_err(Error::from)
	}

	/// [`Self::poll_with_sized`], keeping a reset apart from malformed bytes.
	fn poll_fault<T>(
		&mut self,
		waiter: &kio::Waiter,
		consume: bool,
		mut decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<(T, usize), Fault>>
	where
		V: Into<Form> + Copy,
	{
		let form = self.version.into();
		loop {
			let want = self.want.max(1);
			let (version, evicted) = (&self.version, &mut self.evicted);
			let mut lease = ready!(self.stream.poll_lease(waiter, want))
				.map_err(|err| Fault::Reset(read_error(version, evicted, err)))?;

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
							lease.release();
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
					return Poll::Ready(Err(Fault::Reset(DecodeError::Short.into())));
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

	/// [`Self::poll_decode`] with `decode` in place of the type's own decoder, for a
	/// message whose bounds come from the session.
	pub(crate) fn poll_decode_with<T: Debug>(
		&mut self,
		waiter: &kio::Waiter,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<T, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with(waiter, true, decode)
	}

	/// [`Self::poll_decode_maybe`] with `decode` in place of the type's own decoder, for a
	/// message read in place, whose borrowed fields `decode` resolves before the bytes go.
	pub(crate) fn poll_decode_maybe_with<T: Debug>(
		&mut self,
		waiter: &kio::Waiter,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Result<Option<T>, Error>>
	where
		V: Into<Form> + Copy,
	{
		self.poll_with_maybe(waiter, true, decode)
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
		match ready!(self.poll_has_more(waiter)) {
			Err(err) => return Poll::Ready(Recv::Reset(err)),
			Ok(false) => return Poll::Ready(Recv::Ended),
			Ok(true) => {}
		}
		let version = self.version;
		Poll::Ready(match ready!(self.poll_fault(waiter, true, |r| T::decode(r, version))) {
			Ok((message, _)) => Recv::Message(message),
			Err(Fault::Reset(err)) => Recv::Reset(err),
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
	/// Its credit returns as it is read.
	pub fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
		self.want = 0;
		let (version, evicted) = (&self.version, &mut self.evicted);
		self.stream
			.poll_read_chunk(waiter, max)
			.map_err(|err| read_error(version, evicted, err))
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
	/// receive window however large it is.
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
			// A writer too far ahead of the group's fastest reader leaves the rest in the
			// stream, so flow control pushes back upstream. One partway into a segment reads
			// on to its seal first, so a paused stream never holds a segment's credit.
			let window = self.stream.window();
			let paced = match self.unreleased {
				0 => {
					let paced = frame.poll_ready(waiter, window);
					self.poll_pace(waiter, paced, || frame.room(window, 0), frame.unsealed() as u64)
				}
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
						.map_err(|err| read_error(version, evicted, err))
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
			let shaped = match chunk.is_empty() {
				true => None,
				false => {
					let room = frame
						.room(window, chunk.len())
						.map(|room| room.saturating_sub(self.frame));
					shaper.window(room, frame.unsealed_after(chunk.len()) as u64)
				}
			};
			if let Some(window) = shaped {
				lease.set_window(window);
			}
			if complete || chunk.len() == frame.unsealed() {
				// Every byte of the segment is in hand, so its credit returns.
				lease.release();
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
				break Err(Error::Stream(StreamError::WrongSize));
			}
		};

		Poll::Ready(result)
	}

	/// Poll until `group`'s writer may admit the frame `header` opens from this stream: until
	/// that leaves no byte its fastest reader has yet to take for the live tail to shed.
	///
	/// Pacing before the frame exists matters because admitting it trims the tail to fit
	/// its declared size, so a large frame would otherwise shed what that reader still wants.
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
		let paced = group.poll_admit(waiter, header, window);
		self.poll_pace(waiter, paced, || group.room(window), 0)
	}

	/// Wait out `paced`, the group's pace gate, if the session has room for the credit this
	/// stream holds while paused (see [`Pause`]); otherwise read on, and the group sheds.
	/// Once open, the stream's credit is sized to the `room` the writer has left, at least
	/// the `unsealed` rest of its segment.
	///
	/// A paused stream is not read, so it is watched for a reset instead, which fails the
	/// wait rather than leaving it to the group's reader to notice.
	fn poll_pace(
		&mut self,
		waiter: &kio::Waiter,
		paced: Poll<()>,
		room: impl FnOnce() -> Option<u64>,
		unsealed: u64,
	) -> Poll<Result<(), Error>>
	where
		S: Pause,
	{
		match paced {
			Poll::Ready(()) => {
				self.stream.resume();
				let room = room().map(|room| room.saturating_sub(self.frame));
				self.stream.shape(room, unsealed);
				Poll::Ready(Ok(()))
			}
			Poll::Pending if self.stream.pause() => {
				let err = ready!(self.stream.poll_reset(waiter));
				Poll::Ready(Err(read_error(&self.version, &mut self.evicted, err)))
			}
			Poll::Pending => Poll::Ready(Ok(())),
		}
	}

	/// Poll for exactly `size` bytes.
	pub fn poll_read_exact(&mut self, waiter: &kio::Waiter, size: usize) -> Poll<Result<Bytes, Error>> {
		self.want = 0;
		let mut lease = ready!(self.poll_lease(waiter, size))?;
		if lease.remaining() < size {
			return Poll::Ready(Err(DecodeError::Short.into()));
		}
		let bytes = lease.copy_to_bytes(size);
		lease.release();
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
			let mut lease = ready!(self.poll_lease(waiter, 1))?;
			let available = lease.remaining() as u64;
			if available == 0 {
				return Poll::Ready(Err(DecodeError::Short.into()));
			}
			let take = (*remaining).min(available) as usize;
			lease.advance(take);
			lease.release();
			*remaining -= take as u64;
		}
		Poll::Ready(Ok(()))
	}

	/// Poll for whether data is available on the stream: `false` once it finishes.
	pub(crate) fn poll_has_more(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, Error>> {
		let lease = ready!(self.poll_lease(waiter, 1))?;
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
		Poll::Ready(read_error(&self.version, &mut self.evicted, err))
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
			stats: self.stats,
			evicted: self.evicted,
		}
	}
}

#[cfg(test)]
mod tests {
	use crate::frame::Frame;
	use std::{collections::VecDeque, sync::Arc};

	use futures::FutureExt;

	use super::*;
	use crate::StreamError;
	use crate::transport::poll::{Buffered, Chunks};

	/// Records the STOP_SENDING code so a test can assert which registry it came from.
	#[derive(Default)]
	struct StopLog {
		stops: Vec<u32>,
	}

	impl Chunks for StopLog {
		type Error = crate::lite::test_transport::SinkError;

		fn poll_read_chunk(&mut self, _: &kio::Waiter, _: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
			Poll::Ready(Ok(None))
		}

		fn stop(&mut self, code: u32) {
			self.stops.push(code);
		}
	}

	fn stop_log<V: StreamCodes>(version: V) -> Reader<Buffered<StopLog>, V> {
		Reader::new(Buffered::new(StopLog::default()), version)
	}

	/// A control message counts once, when it is consumed: never on a peek, a retry after
	/// a short read, or a failed decode, and in full when it spans chunks.
	#[test]
	fn control_counts_consumed_messages_once() {
		use crate::{
			lite,
			stats::{Message, Registry, Tier, Totals},
		};
		let registry = Registry::new(Default::default());
		let session = registry
			.tier(Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
		let version = lite::Version::Lite07;
		let msg = lite::Probe {
			bitrate: Some(123),
			rtt: Some(4),
		};
		let bytes: &'static [u8] = msg.encode_bytes(version).unwrap().to_vec().leak();
		let size = bytes.len() as u64;
		let (head, tail) = bytes.split_at(2);
		let counted = || registry.snapshot().control();
		let probes = |n: u64| {
			vec![(
				Tier::default(),
				Message::Probe,
				Totals {
					rx: size * n,
					rx_messages: n,
					..Default::default()
				},
			)]
		};

		let mut reader = queue(&[bytes, head], version).with_stats(&session);
		let waiter = &kio::Waiter::noop();
		assert!(matches!(
			reader.poll_decode_peek_maybe::<lite::Probe>(waiter),
			Poll::Ready(Ok(Some(_)))
		));
		assert!(counted().is_empty());
		assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Ok(_))));
		assert_eq!(counted(), probes(1));

		// The second probe arrives in two chunks, so the reader parks and retries.
		assert!(reader.poll_decode::<lite::Probe>(waiter).is_pending());
		assert!(reader.poll_decode::<lite::Probe>(waiter).is_pending());
		assert_eq!(counted(), probes(1));
		reader.stream.get_mut().chunks.push_back(tail);
		assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Ok(_))));
		assert_eq!(counted(), probes(2));

		// A wrapped message counts its type too, as the sender's one encode does.
		let reply = lite::AuthReply::Error(lite::AuthError {
			code: 1,
			reason: "no".into(),
		});
		let reply: &'static [u8] = reply.encode_bytes(version).unwrap().to_vec().leak();
		reader.stream.get_mut().chunks.push_back(reply);
		assert!(matches!(
			reader.poll_decode::<lite::AuthReply>(waiter),
			Poll::Ready(Ok(_))
		));
		let auth = (
			Tier::default(),
			Message::Auth,
			Totals {
				rx: reply.len() as u64,
				rx_messages: 1,
				..Default::default()
			},
		);
		assert_eq!(counted(), [vec![auth.clone()], probes(2)].concat());

		// A body cut short inside its declared size is malformed, and never counted.
		reader.stream.get_mut().chunks.push_back(&[1, 0x80]);
		assert!(matches!(reader.poll_decode::<lite::Probe>(waiter), Poll::Ready(Err(_))));
		assert_eq!(counted(), [vec![auth], probes(2)].concat());
	}

	/// A read tells a message, a clean end, a stream cut inside a message, and malformed
	/// bytes apart, without a caller matching the error.
	#[test]
	fn a_read_tells_a_cut_stream_from_malformed_bytes() {
		use crate::lite;
		let version = lite::Version::Lite07;
		let waiter = &kio::Waiter::noop();
		let probe = lite::Probe {
			bitrate: Some(123),
			rtt: Some(4),
		};
		let bytes: &'static [u8] = probe.encode_bytes(version).unwrap().to_vec().leak();

		let mut reader = queue(&[bytes], version);
		reader.stream.get_mut().fin = true;
		assert!(matches!(
			reader.poll_recv::<lite::Probe>(waiter),
			Poll::Ready(Recv::Message(_))
		));
		assert!(matches!(
			reader.poll_recv::<lite::Probe>(waiter),
			Poll::Ready(Recv::Ended)
		));

		// The stream finishes inside the message: a cut, not a violation.
		let mut reader = queue(&[&bytes[..2]], version);
		reader.stream.get_mut().fin = true;
		assert!(matches!(
			reader.poll_recv::<lite::Probe>(waiter),
			Poll::Ready(Recv::Reset(_))
		));

		// A body cut short inside its declared size is malformed.
		let mut reader = queue(&[&[1, 0x80]], version);
		assert!(matches!(
			reader.poll_recv::<lite::Probe>(waiter),
			Poll::Ready(Recv::Malformed(_))
		));
	}

	/// STOP_SENDING refuses a stream, so it must carry a stream code. Reusing the session
	/// table here would have the peer decode it against the wrong registry: `Cancel` would
	/// arrive as INTERNAL_ERROR, and `Unauthorized` as DELIVERY_TIMEOUT.
	#[test]
	fn abort_stops_with_a_stream_code() {
		const VERSION: crate::lite::Version = crate::lite::Version::Lite05;

		for (err, expected) in [
			(Error::Stream(StreamError::Cancel), StreamError::Cancel.to_code()),
			(Error::Lagged, StreamError::TooFarBehind.to_code()),
			(
				Error::Stream(StreamError::Unauthorized),
				StreamError::Unauthorized.to_code(),
			),
		] {
			let mut reader = stop_log(VERSION);
			reader.abort(&err);
			assert_eq!(
				reader.stream.get_ref().stops,
				vec![expected],
				"{err:?} used the wrong registry"
			);
		}

		// The two registries disagree about 0 and 1, which is what makes the mix-up silent.
		assert_ne!(StreamError::Cancel.to_code(), crate::SessionError::Cancel.to_code());
	}

	/// And the registry follows the negotiated protocol, not just the stream direction. A
	/// group dropped for being old is a moq-lite code with no moq-transport value, so
	/// the same abort has to leave a different number on each wire.
	#[test]
	fn abort_stops_with_the_negotiated_protocols_code() {
		let mut lite = stop_log(crate::lite::Version::Lite05);
		lite.abort(&Error::Stream(StreamError::Old));

		let mut ietf = stop_log(crate::ietf::Version::Draft22);
		ietf.abort(&Error::Stream(StreamError::Old));

		assert_eq!(lite.stream.get_ref().stops, vec![StreamError::Old.to_code()]);
		assert_eq!(ietf.stream.get_ref().stops, vec![crate::ietf::error::INTERNAL_ERROR]);
		assert_ne!(lite.stream.get_ref().stops, ietf.stream.get_ref().stops);
	}

	/// Counts wakes delivered to a parked consumer.
	#[derive(Default)]
	struct CountWaker(std::sync::atomic::AtomicUsize);

	impl std::task::Wake for CountWaker {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		}
	}

	impl CountWaker {
		fn count(&self) -> usize {
			self.0.load(std::sync::atomic::Ordering::SeqCst)
		}
	}

	/// A group with one open frame, plus a consumer parked on its payload.
	fn parked_frame(
		size: usize,
	) -> (
		crate::frame::Producer,
		crate::frame::Consumer,
		kio::Waiter,
		Arc<CountWaker>,
	) {
		let group = crate::group::Info { start: 0 }.produce();
		let mut consumer = group.consume();
		let frame = group
			.create_frame(crate::frame::Info {
				size: size as u64,
				timestamp: crate::Timestamp::ZERO,
			})
			.unwrap();

		let payload = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		let wakes = Arc::new(CountWaker::default());
		let waiter = kio::Waiter::new(wakes.clone().into());

		(frame, payload, waiter, wakes)
	}

	/// Hands back one queued chunk per poll, then blocks: a stream whose socket has
	/// delivered a burst and has nothing more for this turn. Finishes once `fin` is set and
	/// the queue is empty, and reports a reset once `reset` is set.
	#[derive(Default)]
	struct Queue {
		chunks: VecDeque<&'static [u8]>,
		fin: bool,
		reset: bool,
	}

	impl Chunks for Queue {
		type Error = crate::lite::test_transport::SinkError;

		fn poll_read_chunk(&mut self, _: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
			let Some(chunk) = self.chunks.pop_front() else {
				return match self.fin {
					true => Poll::Ready(Ok(None)),
					false => Poll::Pending,
				};
			};

			// The caller sizes the read, so a chunk larger than it spans two reads.
			let n = chunk.len().min(max);
			if n < chunk.len() {
				self.chunks.push_front(&chunk[n..]);
			}

			Poll::Ready(Ok(Some(Bytes::from_static(&chunk[..n]))))
		}

		fn stop(&mut self, _code: u32) {}

		fn poll_reset(&mut self, _: &kio::Waiter) -> Poll<Self::Error> {
			match self.reset {
				true => Poll::Ready(Default::default()),
				false => Poll::Pending,
			}
		}
	}

	fn queue<V: StreamCodes>(chunks: &[&'static [u8]], version: V) -> Reader<Buffered<Queue>, V> {
		Reader::new(
			Buffered::new(Queue {
				chunks: chunks.iter().copied().collect(),
				..Default::default()
			}),
			version,
		)
	}

	/// How many bytes the reader still has leased.
	fn leased<V: StreamCodes>(reader: &mut Reader<Buffered<Queue>, V>) -> usize {
		let waiter = &kio::Waiter::noop();
		match reader.stream.poll_lease(waiter, 0) {
			Poll::Ready(Ok(lease)) => lease.remaining(),
			_ => panic!("a lease of nothing never waits"),
		}
	}

	/// A peer's EVICTED reset and the transport evicting the stream here read as the same
	/// error, but only the local eviction marks the reader, so its group is not taken for
	/// the peer's.
	#[test]
	fn only_a_local_eviction_marks_the_reader() {
		#[derive(Debug, thiserror::Error)]
		#[error("closed")]
		struct Closed {
			kind: crate::transport::CloseKind,
			stream: Option<u32>,
		}

		impl crate::transport::Error for Closed {
			fn session_error(&self) -> Option<(u32, String)> {
				None
			}
			fn stream_error(&self) -> Option<u32> {
				self.stream
			}
			fn close_kind(&self) -> crate::transport::CloseKind {
				self.kind
			}
		}

		let version = crate::lite::Version::Lite05;
		let mut evicted = false;
		let peer = Closed {
			kind: crate::transport::CloseKind::Transport,
			stream: Some(crate::StreamError::Evicted.to_code()),
		};
		let err = read_error(&version, &mut evicted, peer);
		assert!(matches!(err, Error::Stream(crate::StreamError::Evicted)), "{err:?}");
		assert!(!evicted, "a peer's reset is not this side's eviction");

		let local = Closed {
			kind: crate::transport::CloseKind::Evicted,
			stream: None,
		};
		let err = read_error(&version, &mut evicted, local);
		assert!(matches!(err, Error::Stream(crate::StreamError::Evicted)), "{err:?}");
		assert!(evicted);
	}

	/// A message cut across chunks decodes from a copy, waiting for exactly what its
	/// prefix declared, and consumes only itself.
	#[test]
	fn a_message_across_chunks_waits_for_its_body() {
		// A size-prefixed goaway: size 3, then a 2 byte URI.
		let mut reader = queue(&[b"\x03", b"\x02a"], crate::lite::Version::Lite05);
		let waiter = &kio::Waiter::noop();
		let version = crate::lite::Version::Lite05;
		let mut goaway = |r: &mut Decoder<'_>| Ok(crate::lite::Goaway::decode(r, version)?.uri.into_owned());
		assert!(reader.poll_decode_with(waiter, &mut goaway).is_pending());
		assert_eq!(reader.want, 4, "the prefix declared the whole message");

		reader.stream.get_mut().chunks.push_back(b"bnext");
		assert!(matches!(
			reader.poll_decode_with(waiter, &mut goaway),
			Poll::Ready(Ok(uri)) if uri == "ab"
		));
		assert_eq!(leased(&mut reader), 4, "what follows the message stays leased");
		assert!(reader.scratch.is_empty() || reader.scratch.capacity() <= SCRATCH_KEEP);
	}

	/// A copy that spans chunks is freed when the reader parks for more: the lease still
	/// holds those bytes, so keeping the copy would double what a peer can make it hold.
	#[test]
	fn a_parked_decode_frees_its_copy() {
		const LEN: usize = 70_000;
		let mut head = Vec::new();
		Encoder::new(&mut head, crate::lite::Version::Lite05.into())
			.varint(LEN as u64)
			.unwrap();
		head.extend_from_slice(&[0; 10]);
		let head: &'static [u8] = head.leak();
		let body: &'static [u8] = vec![0; LEN - 10].leak();

		// Two length-prefixed fields: the first spans both chunks, the second never arrives.
		let mut reader = queue(&[head, body], crate::lite::Version::Lite05);
		let waiter = &kio::Waiter::noop();
		let res = reader.poll_with(waiter, true, |r| {
			r.bytes()?;
			r.bytes()?;
			Ok(())
		});
		assert!(res.is_pending());
		const { assert!(SCRATCH_KEEP < LEN) };
		assert!(reader.scratch.capacity() <= SCRATCH_KEEP);
		assert_eq!(
			leased(&mut reader),
			head.len() + body.len(),
			"the lease keeps the bytes"
		);
	}

	fn refuses_frame<T: for<'a> Decode<'a, V> + Debug, V: StreamCodes + Into<Form> + Copy>(
		prefix: &'static [u8],
		version: V,
		oversized: bool,
	) {
		refuses_frame_with(prefix, version, oversized, |r| T::decode(r, version).map(|_| ()));
	}

	/// [`refuses_frame`] for a message that borrows, which `decode` reads and drops.
	fn refuses_frame_with<V: StreamCodes + Into<Form> + Copy>(
		prefix: &'static [u8],
		version: V,
		oversized: bool,
		decode: impl FnMut(&mut Decoder<'_>) -> Result<(), DecodeError>,
	) {
		let mut reader = queue(&[prefix, b"following bytes"], version);
		let waiter = &kio::Waiter::noop();
		let result = reader.poll_decode_with(waiter, decode);
		if oversized {
			assert!(
				matches!(
					result,
					Poll::Ready(Err(Error::Decode(DecodeError::MessageTooLarge { .. })))
				),
				"{result:?}"
			);
		} else {
			assert!(
				matches!(result, Poll::Ready(Err(Error::Decode(DecodeError::InvalidValue)))),
				"{result:?}"
			);
		}
		assert_eq!(reader.stream.get_ref().chunks.len(), 1, "read past the complete frame");
		assert_eq!(leased(&mut reader), prefix.len());
	}

	#[test]
	fn malformed_complete_frames_are_refused() {
		use crate::{Version, ietf, lite, setup};
		refuses_frame::<lite::Setup, _>(&[0], lite::Version::Lite05, false);
		refuses_frame_with(&[0], lite::Version::Lite05, false, |r| {
			lite::Goaway::decode(r, lite::Version::Lite05).map(|_| ())
		});
		refuses_frame_with(&[0, 0], ietf::Version::Draft22, false, |r| {
			ietf::GoAway::decode(r, ietf::Version::Draft22).map(|_| ())
		});
		for version in [lite::Version::Lite01, lite::Version::Lite02] {
			refuses_frame::<setup::Client, _>(&[0x20, 0, 0], Version::lite(version), false);
			refuses_frame::<setup::Server, _>(&[0x21, 0, 0], Version::lite(version), false);
		}
	}

	#[test]
	fn oversized_setup_is_refused_at_the_prefix() {
		use crate::lite;
		for version in [lite::Version::Lite05, lite::Version::Lite06] {
			let mut prefix = Vec::new();
			Encoder::new(&mut prefix, version.into()).varint(65536).unwrap();
			refuses_frame::<lite::Setup, _>(prefix.leak(), version, true);
		}
	}

	#[test]
	fn setup_at_the_limit_waits_for_its_body() {
		use crate::{Version, lite, setup};
		for version in [lite::Version::Lite01, lite::Version::Lite02] {
			let mut prefix = vec![0x20];
			Encoder::new(&mut prefix, version.into()).varint(65535).unwrap();
			assert!(matches!(
				setup::Client::decode_slice(&prefix, Version::lite(version)),
				Err(DecodeError::Short)
			));
			prefix[0] = 0x21;
			assert!(matches!(
				setup::Server::decode_slice(&prefix, Version::lite(version)),
				Err(DecodeError::Short)
			));
		}
		for version in [lite::Version::Lite05, lite::Version::Lite06] {
			let mut prefix = Vec::new();
			Encoder::new(&mut prefix, version.into()).varint(65535).unwrap();
			assert!(matches!(
				lite::Setup::decode_slice(&prefix, version),
				Err(DecodeError::Short)
			));
		}
	}

	#[test]
	fn fragmented_setup_waits_for_its_body() {
		let mut reader = queue(&[b"\x01"], crate::lite::Version::Lite05);
		let waiter = &kio::Waiter::noop();
		assert!(reader.poll_decode::<crate::lite::Setup>(waiter).is_pending());
		reader.stream.get_mut().chunks.push_back(b"\x00");
		assert!(matches!(
			reader.poll_decode::<crate::lite::Setup>(waiter),
			Poll::Ready(Ok(_))
		));
		assert_eq!(leased(&mut reader), 0);
	}

	/// A FIN before the declared payload arrived is a wrong size, not a complete frame.
	#[test]
	fn a_fin_mid_frame_is_a_wrong_size() {
		let (mut frame, _payload, _waiter, _wakes) = parked_frame(9);
		let mut reader = queue(&[b"foo"], crate::lite::Version::Lite05);
		reader.stream.get_mut().fin = true;
		let waiter = &kio::Waiter::noop();
		assert!(matches!(
			reader.poll_read_frame(waiter, &mut frame),
			Poll::Ready(Err(Error::Stream(StreamError::WrongSize)))
		));
	}

	/// A group 17 MB past an idle reader, so its writer is paced.
	fn paced_group() -> (crate::group::Producer, crate::group::Consumer) {
		let mut group = crate::group::Info { start: 0 }.produce();
		let idle = group.consume();
		let payload = Bytes::from(vec![0u8; 1 << 20]);
		for _ in 0..17 {
			group
				.write_frame(Frame::new(crate::Timestamp::ZERO, payload.clone()))
				.unwrap();
		}
		(group, idle)
	}

	/// A paused stream is not read, so it is watched for a reset instead: one ends the wait
	/// at once, whether a frame waits to be admitted or to fill, rather than once the
	/// group's reader moves.
	#[test]
	fn a_reset_ends_a_paused_stream() {
		let noop = &kio::Waiter::noop();

		let (group, _idle) = paced_group();
		let group = crate::recv::Group::new(group);
		let header = crate::frame::Header::from(crate::frame::Info {
			size: 1,
			timestamp: crate::Timestamp::ZERO,
		});
		use crate::transport::{
			memory,
			poll::{SendStream as _, Session as _},
		};
		let (publisher, relay) = memory::pair(memory::Config {
			max_concurrent_uni_streams: Some(1),
			..Default::default()
		});
		let Poll::Ready(Ok(mut send)) = publisher.poll_open_uni(noop, Default::default()) else {
			panic!("first stream has credit");
		};
		assert!(matches!(send.poll_write(noop, b"x"), Poll::Ready(Ok(1))));
		let Poll::Ready(Ok(stream)) = relay.poll_accept_uni(noop) else {
			panic!("group stream available");
		};
		let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
		assert!(reader.poll_admit(noop, &group, &header).is_pending(), "paused to admit");
		send.reset_at(&send.offset(), StreamError::Cancel.to_code());
		let Poll::Ready(Err(err)) = reader.poll_admit(noop, &group, &header) else {
			panic!("reset must reach the paused group");
		};
		assert!(publisher.poll_open_uni(noop, Default::default()).is_pending());
		reader.abort(&err);
		assert!(matches!(
			publisher.poll_open_uni(noop, Default::default()),
			Poll::Ready(Ok(_))
		));

		let (group, _idle) = paced_group();
		let mut frame = group
			.create_frame(crate::frame::Info {
				size: 1,
				timestamp: crate::Timestamp::ZERO,
			})
			.unwrap();
		let mut reader = queue(&[b"x"], crate::lite::Version::Lite05);
		assert!(reader.poll_read_frame(noop, &mut frame).is_pending(), "paused to fill");
		reader.stream.get_mut().reset = true;
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Err(_))));
	}

	/// A frame that arrives whole in a larger chunk, as in a datagram it shares with other
	/// frames, is copied out of it when it is at most [`COPY_WHOLE`], so caching it does not
	/// keep the rest of the receive allocation alive. A larger one is cached as the chunk.
	#[test]
	fn a_small_whole_frame_is_copied_out_of_its_chunk() {
		let datagram: &'static [u8] = vec![7u8; 2 * COPY_WHOLE + 2].leak();
		for size in [1, COPY_WHOLE, COPY_WHOLE + 1] {
			let (mut frame, mut payload, waiter, _wakes) = parked_frame(size);
			let mut reader = queue(&[datagram], crate::lite::Version::Lite05);
			let noop = &kio::Waiter::noop();
			assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
			let _group = frame.finish().unwrap();
			let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) else {
				panic!("the committed frame has no payload");
			};
			assert_eq!(chunk, datagram[..size], "size={size}");
			assert_eq!(
				chunk.as_ptr() == datagram.as_ptr(),
				size > COPY_WHOLE,
				"size={size}: copied {}",
				size <= COPY_WHOLE
			);
			assert_eq!(
				leased(&mut reader),
				datagram.len() - size,
				"size={size}: the rest stays leased"
			);
		}
	}

	/// A consumer parked on the group cannot run until this task yields, so a burst of
	/// chunks owes exactly one wake: at the boundary, from whoever wrote them. Every
	/// other exit hands the wake to the caller's `finish` or `abort`.
	#[test]
	fn frame_payload_wakes_once_per_poll_turn() {
		let (mut frame, mut payload, waiter, wakes) = parked_frame(9);
		assert!(payload.poll_read_chunk(&waiter).is_pending());

		let mut reader = queue(&[b"foo", b"bar"], crate::lite::Version::Lite05);
		let noop = &kio::Waiter::noop();

		assert!(reader.poll_read_frame(noop, &mut frame).is_pending());
		assert_eq!(wakes.count(), 1, "two chunks in one turn owe one wake");

		let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) else {
			panic!("the boundary wake did not publish both chunks");
		};
		assert_eq!(chunk, Bytes::from_static(b"foobar"));

		// A turn that reads nothing must not touch the group at all.
		assert!(payload.poll_read_chunk(&waiter).is_pending());
		assert!(reader.poll_read_frame(noop, &mut frame).is_pending());
		assert_eq!(wakes.count(), 1, "an empty poll turn woke a consumer");

		// The tail completes the frame, so the loop returns without a wake of its own.
		// The commit is what publishes it, and the commit is the caller's to make.
		reader.stream.get_mut().chunks.push_back(b"baz");
		assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
		assert_eq!(wakes.count(), 1, "a full frame woke before it was committed");

		let _group = frame.finish().unwrap();
		assert_eq!(wakes.count(), 2);
	}

	/// Stands in for an egress consumer on another worker: it catches up and re-parks
	/// before handing over each chunk, so every wake the drain loop issues while the
	/// burst is in flight lands on a parked waiter and is counted.
	struct Burst {
		chunks: Queue,
		payload: crate::frame::Consumer,
		waiter: kio::Waiter,
	}

	impl Chunks for Burst {
		type Error = crate::lite::test_transport::SinkError;

		fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
			// Start each turn with none of the last turn's registrations left.
			self.waiter = kio::Waiter::new(self.waiter.waker().clone());
			while self.payload.poll_read_chunk(&self.waiter).is_ready() {}
			self.chunks.poll_read_chunk(waiter, max)
		}

		fn stop(&mut self, _code: u32) {}
	}

	/// A sender at line rate can keep the drain loop `Ready` for as long as it likes, so
	/// the loop's own boundary is not a bound on how long a parked consumer waits.
	/// [`WAKE_BUDGET`] is.
	#[test]
	fn a_burst_past_the_budget_wakes_before_the_boundary() {
		const CHUNK: &[u8] = &[0u8; 8 * 1024];
		let chunks = 2 * WAKE_BUDGET / CHUNK.len();

		// One byte short, so the loop can never reach its `Ok(())` exit.
		let (mut frame, mut payload, waiter, wakes) = parked_frame(chunks * CHUNK.len() + 1);
		assert!(payload.poll_read_chunk(&waiter).is_pending());

		let mut reader = Reader::new(
			Buffered::new(Burst {
				chunks: Queue {
					chunks: std::iter::repeat_n(CHUNK, chunks).collect(),
					..Default::default()
				},
				payload,
				waiter,
			}),
			crate::lite::Version::Lite05,
		);
		let noop = &kio::Waiter::noop();
		assert!(reader.poll_read_frame(noop, &mut frame).is_pending());

		// Two budgets' worth, and the boundary is owed nothing by the time it arrives.
		assert_eq!(wakes.count(), 2, "the burst was withheld past its budget");
	}

	/// A leasing stream that keeps the credit of every byte read until a release, the way
	/// a QUIC connection window does, counting what is held and what came back.
	#[derive(Default)]
	struct Credited {
		chunks: VecDeque<Bytes>,
		held: usize,
		released: usize,
		/// The pacing window, or the cap when zero.
		window: u64,
		/// The credit held at each pause.
		paused: Vec<usize>,
		/// The window the peer is granted under, as the transport holds it, `None` for the full
		/// credit.
		in_force: Option<u64>,
		/// Every window set, in order.
		windows: Vec<u64>,
		/// The window in force as each release returned its credit.
		released_under: Vec<Option<u64>>,
	}

	impl Credited {
		fn set_window(&mut self, window: u64) {
			self.in_force = Some(window);
			self.windows.push(window);
		}
	}

	struct CreditedLease<'a> {
		stream: &'a mut Credited,
		window: Option<u64>,
	}

	impl Drop for CreditedLease<'_> {
		fn drop(&mut self) {
			if let Some(window) = self.window.take() {
				self.stream.set_window(window);
			}
		}
	}

	impl Pause for Credited {
		fn window(&mut self) -> u64 {
			match self.window {
				0 => crate::model::pace::AHEAD,
				window => window,
			}
		}

		/// Shapes to the room itself, an allowance of none, so a test reads the window.
		fn shaper(&mut self) -> Shaper {
			const STREAM: u64 = u64::MAX / 2;
			Shaper {
				active: true,
				stream: STREAM,
				allowance: 0,
				current: self.in_force.unwrap_or(STREAM),
			}
		}

		fn shape(&mut self, room: Option<u64>, unsealed: u64) {
			if let Some(window) = self.shaper().window(room, unsealed) {
				self.set_window(window);
			}
		}

		fn pause(&mut self) -> bool {
			self.paused.push(self.held);
			true
		}
	}

	impl RecvStream for Credited {
		type Error = crate::lite::test_transport::SinkError;
		type Lease<'a> = CreditedLease<'a>;

		fn poll_lease(&mut self, _: &kio::Waiter, want: usize) -> Poll<Result<CreditedLease<'_>, Self::Error>> {
			match self.chunks.iter().map(Bytes::len).sum::<usize>() >= want {
				true => Poll::Ready(Ok(CreditedLease {
					stream: self,
					window: None,
				})),
				false => Poll::Pending,
			}
		}

		fn set_priority(&mut self, _: i64) {}

		fn stop(&mut self, _: u32) {}
	}

	impl Buf for CreditedLease<'_> {
		fn remaining(&self) -> usize {
			self.stream.chunks.iter().map(Bytes::len).sum()
		}

		fn chunk(&self) -> &[u8] {
			self.stream.chunks.front().map_or(&[], |chunk| &chunk[..])
		}

		fn advance(&mut self, n: usize) {
			let front = self.stream.chunks.front_mut().expect("advanced past the lease");
			front.advance(n);
			if front.is_empty() {
				self.stream.chunks.pop_front();
			}
			self.stream.held += n;
		}
	}

	impl Lease for CreditedLease<'_> {
		fn chunks(&self) -> impl Iterator<Item = &[u8]> {
			self.stream.chunks.iter().map(|chunk| &chunk[..])
		}

		fn is_fin(&self) -> bool {
			false
		}

		fn release(mut self) {
			if let Some(window) = self.window.take() {
				self.stream.set_window(window);
			}
			self.stream.released += std::mem::take(&mut self.stream.held);
			self.stream.released_under.push(self.stream.in_force);
		}

		fn set_window(&mut self, window: u64) {
			self.window = Some(window);
		}
	}

	/// A frame returns its receive credit as each segment seals, so however large it is,
	/// it never holds more than one segment of the window, even when a chunk straddles
	/// the boundary.
	#[test]
	fn a_frame_returns_credit_per_segment() {
		use crate::frame::SEGMENT;
		const SIZE: usize = 2 * SEGMENT + SEGMENT / 2;
		const CHUNK: usize = 100_000;

		let (mut frame, mut payload, waiter, _wakes) = parked_frame(SIZE);
		let data = Bytes::from((0..SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>());
		let mut reader = Reader::new(Credited::default(), crate::lite::Version::Lite05);
		let noop = &kio::Waiter::noop();

		let mut sent = 0;
		let done = loop {
			let next = (sent + CHUNK).min(SIZE);
			reader.stream.chunks.push_back(data.slice(sent..next));
			sent = next;
			let res = reader.poll_read_frame(noop, &mut frame);
			let stream = &reader.stream;
			if res.is_ready() {
				break res;
			}
			assert_eq!(stream.released, sent / SEGMENT * SEGMENT, "credit returned off a seal");
			assert!(stream.held < SEGMENT, "{} bytes held past a segment", stream.held);
		};
		assert!(matches!(done, Poll::Ready(Ok(()))));
		assert_eq!(reader.stream.released, SIZE);

		let _group = frame.finish().unwrap();
		let mut read = Vec::new();
		while let Poll::Ready(Ok(Some(chunk))) = payload.poll_read_chunk(&waiter) {
			read.extend_from_slice(&chunk);
		}
		assert_eq!(read, data);
	}

	/// A stream paced partway through a segment reads on to its seal before pausing, so a
	/// paused stream never holds the credit of a segment it has yet to seal, and its credit
	/// stays sized to at least the rest of that segment meanwhile.
	#[test]
	fn a_stream_reads_on_to_the_seal_before_pausing() {
		use crate::frame::SEGMENT;
		const CHUNK: usize = 100_000;

		// An idle reader behind one committed frame, so the writer is paced past the window.
		let mut group = crate::group::Info { start: 0 }.produce();
		let _idle = group.consume();
		group
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"x")))
			.unwrap();
		let mut frame = group
			.create_frame(crate::frame::Info {
				size: 2 * SEGMENT as u64,
				timestamp: crate::Timestamp::ZERO,
			})
			.unwrap();

		let stream = Credited {
			window: SEGMENT as u64 / 2,
			..Default::default()
		};
		let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
		// One chunk straddles the seal.
		for _ in 0..SEGMENT / CHUNK + 1 {
			reader.stream.chunks.push_back(Bytes::from(vec![0u8; CHUNK]));
		}
		let noop = &kio::Waiter::noop();
		assert!(
			reader.poll_read_frame(noop, &mut frame).is_pending(),
			"paced at the seal"
		);

		let stream = &reader.stream;
		assert_eq!(stream.released, SEGMENT, "read on past the window to the seal");
		assert_eq!(stream.paused, [0], "paused holding nothing taken");
		assert_eq!(
			stream.windows.last(),
			Some(&(SEGMENT as u64)),
			"no room left, but the next segment to seal"
		);
	}

	/// While a reader holds the group back, ingest sizes the stream's credit to the room the
	/// group has left, a frame short, since it pauses once the next frame does not fit.
	#[test]
	fn credit_is_shaped_a_frame_short_of_the_room() {
		const FRAME: usize = 1000;
		const WINDOW: u64 = 100_000;

		let group = crate::group::Info { start: 0 }.produce();
		let _idle = group.consume();
		let mut group = crate::recv::Group::new(group);
		let info = crate::frame::Info {
			size: FRAME as u64,
			timestamp: crate::Timestamp::ZERO,
		};
		let stream = Credited {
			window: WINDOW,
			..Default::default()
		};
		let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
		let noop = &kio::Waiter::noop();
		let mut room = None;
		for _ in 0..3 {
			assert!(matches!(
				reader.poll_admit(noop, &group, &info.into()),
				Poll::Ready(Ok(()))
			));
			let mut frame = group.create_object(info.into()).unwrap();
			reader.stream.chunks.push_back(Bytes::from(vec![0u8; FRAME]));
			assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
			room = frame.room(WINDOW, 0);
			group.restore(frame.finish().unwrap());
		}

		let room = room.expect("a reader holds it back");
		assert!(room <= WINDOW - 3 * FRAME as u64, "the frames took room");
		assert_eq!(
			reader.stream.windows.last(),
			Some(&(room - FRAME as u64)),
			"a frame short, nothing more to seal between frames"
		);
	}

	/// The window shrinks as the lease goes back, in the same step as the credit returns: a
	/// shrink after the hand back could lose the race to a grant the transport builds from the
	/// old window, and credit granted cannot be taken back, so the stream would hold more than
	/// its allowance once it pauses.
	#[test]
	fn the_window_shrinks_as_the_credit_returns() {
		const FRAME: usize = 1000;
		const WINDOW: u64 = 100_000;

		let group = crate::group::Info { start: 0 }.produce();
		let _idle = group.consume();
		let mut group = crate::recv::Group::new(group);
		let info = crate::frame::Info {
			size: FRAME as u64,
			timestamp: crate::Timestamp::ZERO,
		};
		let stream = Credited {
			window: WINDOW,
			..Default::default()
		};
		let mut reader = Reader::new(stream, crate::lite::Version::Lite05);
		let noop = &kio::Waiter::noop();
		for _ in 0..3 {
			assert!(matches!(
				reader.poll_admit(noop, &group, &info.into()),
				Poll::Ready(Ok(()))
			));
			let mut frame = group.create_object(info.into()).unwrap();
			reader.stream.chunks.push_back(Bytes::from(vec![0u8; FRAME]));
			assert!(matches!(reader.poll_read_frame(noop, &mut frame), Poll::Ready(Ok(()))));
			let room = frame.room(WINDOW, 0).expect("a reader holds it back");
			group.restore(frame.finish().unwrap());

			assert_eq!(
				reader.stream.released_under.last(),
				Some(&Some(room - FRAME as u64)),
				"the credit returned under the window the chunk left room for"
			);
		}
	}
}
