use std::{
	fmt::Debug,
	task::{Poll, ready},
};

use crate::{Error, StreamError, coding::*, ietf};

/// A wrapper around a [crate::transport::poll::SendStream] that will reset on Drop.
///
/// The `poll_*` methods are the implementation; the `async` methods are thin
/// wrappers, so the writer can be driven from another poll function without
/// pinning a future. Messages are encoded into an internal buffer with
/// [`Self::buffer`] and drained by [`Self::poll_flush`], so a `Pending` (or a
/// cancelled wrapper) resumes mid-message instead of desynchronizing the stream.
pub struct Writer<S: crate::transport::poll::SendStream, V> {
	stream: Option<S>,
	buffer: Vec<u8>,
	/// How much of `buffer` has already hit the stream.
	flushed: usize,
	version: V,
	pub(super) log: crate::transport::boxed::ControlLog,
	stats: crate::stats::Session,
	/// Bytes the stream took through this writer.
	written: u64,
	/// The payload this stream carries, billed as the transport delivers it. See [`Self::bill`].
	billing: Option<Box<Billing<S::Offset>>>,
}

impl<S: crate::transport::poll::SendStream, V: StreamCodes> Writer<S, V> {
	/// Create a new writer for the given stream and version.
	pub fn new(stream: S, version: V) -> Self {
		Self {
			stream: Some(stream),
			buffer: Default::default(),
			flushed: 0,
			version,
			log: Default::default(),
			stats: Default::default(),
			written: 0,
			billing: None,
		}
	}

	/// Bill the frames announced through [`Self::frame`] to `meter`, each byte once the
	/// transport delivered it, and the stream's first group with its first delivered frame.
	/// A stream carrying several groups bills all of them to the first meter: a stream serves one
	/// track, so they count alike. Mark each later group with [`Self::group`].
	pub(crate) fn bill(&mut self, meter: crate::stats::Meter) {
		if self.billing.is_none() && meter.bills_payload() {
			self.billing = Some(Box::new(Billing::new(meter)));
		}
	}

	/// The next frame announced through [`Self::frame`] starts another group, which counts once
	/// that frame is delivered.
	pub(crate) fn group(&mut self) {
		if let Some(billing) = &mut self.billing {
			billing.delivery.group();
		}
	}

	/// The next `size` bytes written after what is buffered are one frame's payload.
	///
	/// It bills nothing: this runs per frame on every subscriber stream, and the serve loop's
	/// next park, close or drop bills what was delivered by then.
	pub(crate) fn frame(&mut self, size: u64, timestamp: Option<crate::Timestamp>) {
		let start = self.written + (self.buffer.len() - self.flushed) as u64;
		if let (Some(billing), Some(stream)) = (&mut self.billing, &self.stream) {
			// Only a tiny frame asks the transport anything, since it may lock to answer.
			let queued = billing.delivery.fits(start + size) && billing.queued(stream);
			billing.delivery.frame(start, size, timestamp, queued);
		}
	}

	/// Mint an offset to ask the transport about once a write ends a frame, so a reset still
	/// bills each frame acknowledged before it.
	fn ask(&mut self) {
		if let (Some(billing), Some(stream)) = (&mut self.billing, &self.stream) {
			billing.ask(stream, self.written, false);
			billing.mark(stream, self.written);
		}
	}

	/// Bill the payload the transport has delivered so far.
	fn settle(&mut self) {
		self.poll_settle(&kio::Waiter::noop());
	}

	/// [`Self::settle`], then wake `waiter` once more of what the stream took is delivered, so
	/// a stream idle after its last frame still bills that frame as it lands. A serve loop
	/// calls this whenever it parks, since a write it just made may be waiting on delivery.
	pub(crate) fn poll_settle(&mut self, waiter: &kio::Waiter) {
		if let (Some(billing), Some(stream)) = (&mut self.billing, &self.stream) {
			billing.poll(stream, self.written, waiter);
		}
	}

	pub(crate) fn with_stats(mut self, stats: &crate::stats::Session) -> Self {
		self.stats = stats.clone();
		self
	}

	/// Encode the given message into the write buffer, to be sent by
	/// [`Self::poll_flush`]. An encode error leaves the buffer untouched.
	pub fn buffer<T: Encode<V> + Debug>(&mut self, msg: &T) -> Result<(), Error>
	where
		V: Into<Form> + Copy,
	{
		let version = self.version;
		self.buffer_with(|w| msg.encode(w, version))
	}

	/// Encode a varint into the write buffer, to be sent by [`Self::poll_flush`].
	pub fn buffer_varint(&mut self, value: u64) -> Result<(), Error>
	where
		V: Into<Form> + Copy,
	{
		self.buffer_with(|w| w.varint(value))
	}

	/// Run `encode` into the write buffer, dropping its partial bytes if it fails.
	fn buffer_with(&mut self, encode: impl FnOnce(&mut Encoder<'_>) -> Result<(), EncodeError>) -> Result<(), Error>
	where
		V: Into<Form> + Copy,
	{
		let start = self.buffer.len();
		let mut w = Encoder::new(&mut self.buffer, self.version.into());
		if let Err(err) = encode(&mut w) {
			// Drop the partial encode: flushing it would corrupt the stream.
			self.buffer.truncate(start);
			return Err(err.into());
		}
		if let Some(class) = w.control {
			self.stats.control(class, self.buffer.len() - start, false);
		}
		Ok(())
	}

	/// Append raw pre-encoded bytes to the write buffer, to be sent by
	/// [`Self::poll_flush`].
	pub fn buffer_raw(&mut self, bytes: &[u8]) {
		self.buffer.extend_from_slice(bytes);
	}

	/// Poll until the write buffer has fully hit the stream.
	///
	/// A failed stream never takes another byte, so a write error drops the buffer too.
	pub fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.buffer.is_empty() {
			return Poll::Ready(Ok(()));
		}
		self.poll_buffer(waiter, false)
	}

	/// Flush the last buffered message and queue FIN with its last byte.
	pub(crate) fn poll_flush_and_finish(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.poll_buffer(waiter, true)
	}

	fn poll_buffer(&mut self, waiter: &kio::Waiter, fin: bool) -> Poll<Result<(), Error>> {
		loop {
			let stream = self.stream.as_mut().unwrap();
			let mut rest = &self.buffer[self.flushed..];
			let n = if fin {
				ready!(stream.poll_write_buf_fin(waiter, &mut rest))
			} else {
				ready!(stream.poll_write(waiter, rest))
			};
			self.advance_buffer(n)?;
			if self.buffer.is_empty() {
				return Poll::Ready(Ok(()));
			}
		}
	}

	/// Account for the entire write, returning only bytes past the buffered prefix.
	fn advance_buffer(&mut self, result: Result<usize, S::Error>) -> Result<usize, Error> {
		let n = result.map_err(|err| {
			self.buffer.clear();
			self.flushed = 0;
			self.version.transport_error_with(err, |err| self.log.report(err))
		})?;
		let prefix = n.min(self.buffer.len() - self.flushed);
		self.flushed += prefix;
		if self.flushed == self.buffer.len() {
			self.buffer.clear();
			self.flushed = 0;
		}
		self.written += n as u64;
		self.ask();
		Ok(n - prefix)
	}

	/// Encode the given message to the stream.
	///
	/// Cancelling this future never desynchronizes the stream: the message is
	/// already buffered and a later flush completes it. That also means a
	/// cancelled `encode` must not be retried with the same message, or two
	/// copies go on the wire; resume with [`Self::poll_flush`] (or any later
	/// write) instead.
	#[cfg(test)]
	pub async fn encode<T: Encode<V> + Debug>(&mut self, msg: &T) -> Result<(), Error>
	where
		V: Into<Form> + Copy,
	{
		self.buffer(msg)?;
		kio::wait(|waiter| self.poll_flush(waiter)).await
	}

	/// Encode a varint to the stream, with the same cancellation rules as [`Self::encode`].
	#[cfg(test)]
	pub async fn varint(&mut self, value: u64) -> Result<(), Error>
	where
		V: Into<Form> + Copy,
	{
		self.buffer_varint(value)?;
		kio::wait(|waiter| self.poll_flush(waiter)).await
	}

	/// Poll a write of `buf`, flushing any buffered message bytes first so the
	/// stream never reorders around the buffer.
	pub fn poll_write<Buf: bytes::Buf>(&mut self, waiter: &kio::Waiter, buf: &mut Buf) -> Poll<Result<usize, Error>> {
		while !self.buffer.is_empty() {
			let mut chained = bytes::Buf::chain(&self.buffer[self.flushed..], &mut *buf);
			let result = ready!(self.stream.as_mut().unwrap().poll_write_buf(waiter, &mut chained));
			let payload = self.advance_buffer(result)?;
			if payload > 0 || (self.buffer.is_empty() && !buf.has_remaining()) {
				return Poll::Ready(Ok(payload));
			}
		}
		let written = ready!(self.stream.as_mut().unwrap().poll_write_buf(waiter, buf))
			.map_err(|err| self.version.transport_error_with(err, |err| self.log.report(err)))?;
		self.written += written as u64;
		self.ask();
		Poll::Ready(Ok(written))
	}

	/// Write the entire `Buf` to the stream.
	///
	/// NOTE: This can avoid performing a copy when using `Bytes`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_write_all<Buf: bytes::Buf>(&mut self, waiter: &kio::Waiter, buf: &mut Buf) -> Poll<Result<(), Error>> {
		while buf.has_remaining() {
			ready!(self.poll_write(waiter, buf))?;
		}
		Poll::Ready(Ok(()))
	}

	/// How many bytes the stream took through this writer.
	pub fn written(&self) -> u64 {
		self.written
	}

	/// Whether every buffered byte has hit the stream, so a FIN would not cut a message short.
	pub fn is_flushed(&self) -> bool {
		self.buffer.is_empty()
	}

	/// Mark the stream as finished.
	///
	/// Only valid once the buffer has flushed; the callers that finish
	/// immediately after an `encode` are safe because `encode` flushes fully.
	pub fn finish(&mut self) -> Result<(), Error> {
		debug_assert!(self.buffer.is_empty(), "finish with unflushed bytes");
		self.stream
			.as_mut()
			.unwrap()
			.finish()
			.map_err(|err| self.version.transport_error_with(err, |err| self.log.report(err)))
	}

	/// Finish the stream and release it from this writer once the FIN is queued.
	///
	/// Use this when the writer is about to be dropped and no caller will poll for the
	/// peer's acknowledgement. Releasing the stream preserves its queued FIN instead of
	/// letting [`Drop`] replace it with a cancel reset.
	pub(crate) fn finish_and_release(&mut self) -> Result<(), Error> {
		self.finish()?;
		self.release();
		Ok(())
	}

	/// Abort the stream with the given error.
	///
	/// Consumes the writer: a later write won't compile, and the [`Drop`] fallback can't
	/// reset a second time and overwrite the reason with a plain `Error::Stream(StreamError::Cancel)`.
	pub fn abort(self, err: &Error) {
		let code = self.version.encode_stream_code(&StreamError::from(err));
		self.reset(code);
	}

	/// [`Self::abort`] in place, for a writer its owner keeps: nothing more may be written. A no-op
	/// on a stream [closed](Self::poll_close) or stopped already.
	#[cfg(feature = "_kixel")]
	pub(crate) fn stop(&mut self, err: &Error) {
		let code = self.version.encode_stream_code(&StreamError::from(err));
		self.reset_stream(code);
	}

	/// Reset the stream with `code`, for a condition no [`StreamError`] names, which the
	/// caller has already looked up in the negotiated protocol's registry.
	pub(crate) fn reset(mut self, code: u32) {
		self.reset_stream(code);
	}

	/// Finish the stream and wait for the peer to acknowledge everything written.
	///
	/// [`Self::finish`] alone is not enough to deliver a final message. A stream that has sent
	/// its FIN is still retransmitting unacknowledged data, and a RESET_STREAM from that state
	/// discards it, so the [`Drop`] fallback below can throw away bytes the peer never read.
	/// Consuming the writer is what removes that fallback, and waiting for the acknowledgement
	/// is what makes the bytes safe.
	///
	/// A message still partly buffered resets the stream with `Error::Stream(StreamError::Cancel)` instead: a FIN
	/// would hand the peer a truncated message, and flushing the rest could wait forever on
	/// credit the peer withholds.
	#[cfg(test)]
	pub async fn close(self) -> Result<(), Error>
	where
		V: Clone,
	{
		let mut closing = self.closing()?;
		kio::wait(|waiter| closing.poll(waiter)).await
	}

	/// Finish the stream, returning the wait for the peer's acknowledgement: [`Self::close`]
	/// for a caller that polls.
	pub fn closing(mut self) -> Result<Closing<S, V>, Error>
	where
		V: Clone,
	{
		if !self.is_flushed() {
			self.abort(&Error::Stream(StreamError::Cancel));
			return Err(Error::Stream(StreamError::Cancel));
		}
		self.settle();
		let version = self.version.clone();
		let mut stream = self.stream.take();
		if let Some(stream) = &mut stream {
			stream
				.finish()
				.map_err(|err| version.transport_error_with(err, |err| self.log.report(err)))?;
		}
		Ok(Closing {
			log: std::mem::take(&mut self.log),
			stream,
			version,
			written: self.written,
			billing: self.billing.take(),
		})
	}

	/// Resolves once the stream is closed, or the [Self::finish] is acknowledged by the peer.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.poll_settle(waiter);
		let closed = ready!(self.stream.as_mut().unwrap().poll_closed(waiter));
		self.settle();
		Poll::Ready(closed.map_err(|err| self.version.transport_error_with(err, |err| self.log.report(err))))
	}

	/// Poll-friendly [`Self::close`] for a finished writer: once the peer acknowledges
	/// (or the stream dies), the stream is released so the [`Drop`] fallback cannot
	/// reset an acknowledged stream with a spurious Cancel.
	pub fn poll_close(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = ready!(self.poll_closed(waiter));
		self.release();
		Poll::Ready(res)
	}

	/// Let go of a stream [`Self::poll_closed`] found closed, so the [`Drop`] fallback cannot
	/// reset it.
	pub(crate) fn release(&mut self) {
		self.take_stream();
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped.
	///
	/// Streams with HIGHER values are transmitted first. This is the transport trait's
	/// convention (matching W3C `sendOrder` and quinn's scheduler) and the model's
	/// [`Range::priority`](crate::track::Range), where higher values preempt
	/// lower ones. The lite priority queue's rank is the opposite (0 = most urgent); rank
	/// holders convert via `PriorityHandle::send_order`.
	pub fn set_priority(&mut self, priority: i64) {
		self.stream.as_mut().unwrap().set_priority(priority);
	}

	/// Move the stream into `group`, a send group of its session.
	pub fn set_group(&mut self, group: &S::Group) {
		self.stream.as_mut().unwrap().set_group(group);
	}

	/// Cast the writer to a different version, used during version negotiation.
	pub fn with_version<O>(mut self, version: O) -> Writer<S, O> {
		Writer {
			// We need to use an Option so Drop doesn't reset the stream.
			stream: self.stream.take(),
			buffer: std::mem::take(&mut self.buffer),
			flushed: self.flushed,
			version,
			log: std::mem::take(&mut self.log),
			stats: self.stats.clone(),
			written: self.written,
			billing: self.billing.take(),
		}
	}
}

#[cfg(feature = "async")]
impl<V> Writer<crate::transport::boxed::SendStream, V> {
	/// From now on, every reset of the stream, a preemption or a drop included, still delivers
	/// the bytes it took so far. Call it once they are flushed.
	pub(crate) fn hold(&mut self) {
		debug_assert!(self.buffer.is_empty(), "held with unflushed bytes");
		self.stream.as_mut().unwrap().hold();
	}

	/// Whether [`Self::hold`] marked the bytes every later reset still delivers.
	pub(crate) fn held(&self) -> bool {
		self.stream.as_ref().is_some_and(|stream| stream.held())
	}

	/// Whether the peer acknowledged every byte [held](Self::hold), false when nothing is.
	pub(crate) fn held_acked(&self) -> bool {
		self.stream.as_ref().is_some_and(|stream| stream.held_acked())
	}

	/// Whether the session reset the stream to make room for a higher-ranked one.
	pub(crate) fn preempted(&self) -> bool {
		self.stream.as_ref().is_some_and(|stream| stream.preempted())
	}
}

/// A stream's payload billed as the transport acknowledges it, or a reliable link takes it,
/// through offsets the writer asks [`poll_acked`](crate::transport::poll::SendStream::poll_acked)
/// about.
struct Billing<O> {
	delivery: crate::stats::Delivery,
	ack: Ack<O>,
	/// An offset minted at the end of the newest write no ask covers while payload waited, with
	/// the bytes the stream had taken then. [`Self::transmit`] asks about it or the newest ask,
	/// never the stream's current offset, which a reset the session makes (a preemption) or a
	/// lost connection shortens.
	mark: Option<(O, u64)>,
}

/// What a [`Billing`] learned from the transport about acknowledgments.
enum Ack<O> {
	/// Asking: the offsets minted and not yet acknowledged, oldest first, each with the bytes the
	/// stream had taken through the writer when it was minted.
	///
	/// An offset is minted once a write ends a frame, or at a park for the payload taken so far
	/// when no offset is outstanding. Frames queued together share the newest one's, as they share
	/// their record in [`Delivery`](crate::stats::Delivery), so the offsets never outnumber those
	/// records plus one. A reset bills the prefix delivered between two offsets from
	/// [`observe_acks`](crate::transport::poll::SendStream::observe_acks).
	Asking(std::collections::VecDeque<(O, u64)>),
	/// The transport will acknowledge no more, as after a reset, so nothing more bills.
	Ended,
}

impl<O> Billing<O> {
	fn new(meter: crate::stats::Meter) -> Self {
		Self {
			delivery: crate::stats::Delivery::new(meter),
			ack: Ack::Asking(Default::default()),
			mark: None,
		}
	}

	/// Keep an offset at `written` for [`Self::transmit`] once `stream` took that much, while
	/// payload it took waits to count as transmitted. An ask minted there already serves, and a
	/// write ending outside every frame's payload, like a frame's header, adds nothing to count,
	/// so only a write ending within a frame's payload mints one here.
	fn mark<S: crate::transport::poll::SendStream<Offset = O>>(&mut self, stream: &S, written: u64) {
		if matches!(&self.ack, Ack::Asking(asked) if asked.back().is_some_and(|&(_, at)| at == written)) {
			self.mark = None;
		} else if self.delivery.within(written) && self.delivery.untransmitted(written) {
			self.mark = Some((stream.offset(), written));
		}
	}

	/// Mint an offset at `written` if a frame ended since the newest one, or with `idle`, if
	/// none is outstanding and payload waits. Returns whether it is the only one outstanding.
	fn ask<S: crate::transport::poll::SendStream<Offset = O>>(&mut self, stream: &S, written: u64, idle: bool) -> bool {
		let Ack::Asking(asked) = &mut self.ack else {
			return false;
		};
		let ask = match asked.back() {
			Some(&(_, after)) => self.delivery.ends_between(after, written),
			None => match idle {
				true => self.delivery.waiting(written),
				false => self.delivery.ends_between(self.delivery.through(), written),
			},
		};
		if ask {
			asked.pop_back_if(|(_, after)| self.delivery.shared(*after, written));
			asked.push_back((stream.offset(), written));
		}
		ask && asked.len() == 1
	}

	/// Whether the newest frame `stream` took has yet to go out, so another may share its packet.
	fn queued<S: crate::transport::poll::SendStream<Offset = O>>(&self, stream: &S) -> bool {
		match &self.ack {
			Ack::Asking(asked) => asked.back().is_some_and(|(offset, _)| stream.unsent(offset) > 0),
			// No more is acknowledged, so there is no timing left to keep.
			Ack::Ended => true,
		}
	}

	/// Count what `stream` put on the wire of the bytes it took through the newest mark as
	/// transmitted. Checked before an acknowledgment can fail, since a reset keeps what went out.
	///
	/// The transport is asked nothing while no payload waits on it, since it may lock to answer.
	fn transmit<S: crate::transport::poll::SendStream<Offset = O>>(&mut self, stream: &S) {
		let asked = match &self.ack {
			Ack::Asking(asked) => asked.back(),
			Ack::Ended => None,
		};
		let newest = match (self.mark.as_ref(), asked) {
			(Some(mark), Some(asked)) => Some(if mark.1 >= asked.1 { mark } else { asked }),
			(mark, asked) => mark.or(asked),
		};
		if let Some((offset, through)) = newest
			&& self.delivery.untransmitted(*through)
		{
			let unsent = stream.unsent(offset);
			self.delivery.transmit(through.saturating_sub(unsent));
		}
	}

	/// Bill what `stream` acknowledged of its `written` bytes, and register `waiter` for the
	/// oldest offset still waiting. Payload it transmitted counts as such meanwhile.
	///
	/// The transport is asked nothing while no frame waits, since it may lock to answer.
	fn poll<S: crate::transport::poll::SendStream<Offset = O>>(
		&mut self,
		stream: &S,
		written: u64,
		waiter: &kio::Waiter,
	) {
		self.delivery.written(written);
		self.transmit(stream);
		loop {
			let Ack::Asking(asked) = &mut self.ack else {
				return;
			};
			// The oldest first: a transport acknowledges a prefix, so the rest wait behind a
			// pending one.
			let mut acknowledged = None;
			while let Some((offset, through)) = asked.front() {
				match stream.poll_acked(waiter, offset) {
					Poll::Pending => break,
					Poll::Ready(Ok(())) => {
						acknowledged = Some(*through);
						asked.pop_front();
						crate::stats::release(asked);
					}
					Poll::Ready(Err(_)) => {
						// Keep the newest ask for what a reset still delivers afterwards.
						if let Some(newest) = asked.pop_back()
							&& self.mark.as_ref().is_none_or(|mark| mark.1 < newest.1)
						{
							self.mark = Some(newest);
						}
						self.ack = Ack::Ended;
						break;
					}
				}
			}
			// A burst acknowledges one prefix. Settle all its frames and advance
			// the viewer once, without taking its lock for every offset.
			if let Some(through) = acknowledged {
				self.delivery.deliver(through);
			}
			// A new offset alone outstanding is polled, which registers the waiter on it.
			if matches!(self.ack, Ack::Asking(_)) && !self.ask(stream, written, true) {
				return;
			}
		}
	}
}

impl<O: 'static> Billing<O> {
	/// Bill what `stream` delivered as its writer lets go of it, and then what of the bytes it
	/// already sent still arrives.
	///
	/// A reset, a STOP after FIN or a lost session can leave an acknowledged prefix between two
	/// offsets, so observe the prefix itself.
	fn finish<S: crate::transport::poll::SendStream<Offset = O>>(mut self, stream: &S, written: u64) {
		self.poll(stream, written, &kio::Waiter::noop());
		let Self {
			mut delivery,
			ack,
			mark,
		} = self;
		let asked = match ack {
			Ack::Asking(mut asks) => asks.pop_back(),
			Ack::Ended => None,
		};
		if let Some((offset, through)) = [asked, mark].into_iter().flatten().max_by_key(|x| x.1)
			&& delivery.waiting(through)
		{
			stream.observe_acks(
				&offset,
				Box::new(move |unsent, unacked| {
					delivery.after_reset(through.saturating_sub(unsent), through.saturating_sub(unacked));
				}),
			);
		}
	}
}

/// A [`Writer`] whose stream has sent its FIN, waiting for the peer to acknowledge it.
///
/// Dropping it never resets the stream, so what was written still arrives.
pub struct Closing<S: crate::transport::poll::SendStream, V> {
	log: crate::transport::boxed::ControlLog,
	stream: Option<S>,
	version: V,
	written: u64,
	billing: Option<Box<Billing<S::Offset>>>,
}

impl<S: crate::transport::poll::SendStream, V: StreamCodes> Closing<S, V> {
	/// Resolves once the peer acknowledges everything written, or the stream dies.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Some(stream) = &self.stream else {
			return Poll::Ready(Ok(()));
		};
		if let Some(billing) = &mut self.billing {
			billing.poll(stream, self.written, waiter);
		}
		let closed = ready!(stream.poll_closed(waiter));
		if let Some(billing) = self.billing.take() {
			billing.finish(stream, self.written);
		}
		Poll::Ready(closed.map_err(|err| self.version.transport_error_with(err, |err| self.log.report(err))))
	}
}

impl<S: crate::transport::poll::SendStream, V> Drop for Closing<S, V> {
	fn drop(&mut self) {
		if let (Some(billing), Some(stream)) = (self.billing.take(), &self.stream) {
			billing.finish(stream, self.written);
		}
	}
}

impl<S: crate::transport::poll::SendStream> Writer<S, ietf::Version> {
	/// Encode `msg` into the write buffer as `[id][size][body]`, to be sent by
	/// [`Self::poll_flush`]. The type and body go in together or not at all, so a failed encode
	/// never leaves a bare type for the next write to complete. `id` is explicit for the drafts
	/// that send one body under several types.
	pub fn buffer_message<T: Encode<ietf::Version>>(&mut self, id: u64, msg: &T) -> Result<(), Error> {
		let start = self.buffer.len();
		self.buffer_varint(id)?;
		// The body is buffered on its own so control stats count it without its type selector.
		let version = self.version;
		if let Err(err) = self.buffer_with(|w| msg.encode(w, version)) {
			self.buffer.truncate(start);
			return Err(err);
		}
		Ok(())
	}

	/// Encode an IETF `Message` to the stream as `[type_id][size][body]`, with the same
	/// all-or-nothing buffering as [`Self::buffer_message`] and cancellation rules as [`Self::encode`].
	#[cfg(test)]
	pub async fn encode_message<'m, T: ietf::Message<'m>>(&mut self, msg: &T) -> Result<(), Error> {
		self.buffer_message(T::ID, msg)?;
		kio::wait(|waiter| self.poll_flush(waiter)).await
	}
}

impl<S: crate::transport::poll::SendStream, V> Writer<S, V> {
	/// Whether all bytes of the finished stream are acknowledged, independent of its FIN.
	pub(crate) fn acknowledged(&self) -> bool {
		debug_assert!(self.buffer.is_empty());
		let stream = self.stream.as_ref().unwrap();
		let offset = stream.offset();
		matches!(stream.poll_acked(&kio::Waiter::noop(), &offset), Poll::Ready(Ok(())))
	}

	/// Let go of the stream, billing what it delivered.
	fn take_stream(&mut self) -> Option<S> {
		let stream = self.stream.take()?;
		if let Some(billing) = self.billing.take() {
			billing.finish(&stream, self.written);
		}
		Some(stream)
	}

	fn reset_stream(&mut self, code: u32) {
		if let Some(mut stream) = self.take_stream() {
			stream.reset(code);
		}
	}
}

impl<S: crate::transport::poll::SendStream, V> Drop for Writer<S, V> {
	fn drop(&mut self) {
		// Drop cannot add the version bound. Both protocol registries use the same cancel code.
		self.reset_stream(StreamError::Cancel.to_code());
	}
}
#[cfg(test)]
mod tests;
