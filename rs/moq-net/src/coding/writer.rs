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
		if self.billing.is_none() && meter.is_tracked() {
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
	/// It asks the transport nothing: this runs per frame on every subscriber stream, and the
	/// serve loop's next park, close or drop bills what was delivered by then.
	pub(crate) fn frame(&mut self, size: u64) {
		let start = self.written + (self.buffer.len() - self.flushed) as u64;
		if let Some(billing) = &mut self.billing {
			billing.delivery.frame(start, size);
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
		while self.flushed < self.buffer.len() {
			let stream = self.stream.as_mut().unwrap();
			match ready!(stream.poll_write(waiter, &self.buffer[self.flushed..])) {
				Ok(n) => {
					self.flushed += n;
					self.written += n as u64;
					self.ask();
				}
				Err(err) => {
					self.buffer.clear();
					self.flushed = 0;
					return Poll::Ready(Err(self.version.transport_error(err)));
				}
			}
		}
		self.buffer.clear();
		self.flushed = 0;
		Poll::Ready(Ok(()))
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
		ready!(self.poll_flush(waiter))?;
		let written = ready!(self.stream.as_mut().unwrap().poll_write_buf(waiter, buf))
			.map_err(|err| self.version.transport_error(err))?;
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
			.map_err(|err| self.version.transport_error(err))
	}

	/// Abort the stream with the given error.
	///
	/// Consumes the writer: a later write won't compile, and the [`Drop`] fallback can't
	/// reset a second time and overwrite the reason with a plain `Error::Stream(StreamError::Cancel)`.
	pub fn abort(mut self, err: &Error) {
		self.settle();
		if let Some(mut stream) = self.stream.take() {
			// The code comes from the negotiated protocol's registry: the same number means
			// different things on the two wires, so the version is what picks the table.
			stream.reset(self.version.encode_stream_code(&StreamError::from(err)));
		}
	}

	/// Reset the stream with `code`, for a condition no [`StreamError`] names, which the
	/// caller has already looked up in the negotiated protocol's registry.
	pub(crate) fn reset(mut self, code: u32) {
		self.settle();
		if let Some(mut stream) = self.stream.take() {
			stream.reset(code);
		}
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
			stream.finish().map_err(|err| version.transport_error(err))?;
		}
		Ok(Closing {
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
		Poll::Ready(closed.map_err(|err| self.version.transport_error(err)))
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
		self.stream = None;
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
	/// when no offset is outstanding, so they never outnumber the frames waiting plus one. A reset
	/// then bills every frame acknowledged before it.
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
			asked.push_back((stream.offset(), written));
		}
		ask && asked.len() == 1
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
		self.transmit(stream);
		loop {
			let Ack::Asking(asked) = &mut self.ack else {
				return;
			};
			// The oldest first: a transport acknowledges a prefix, so the rest wait behind a
			// pending one.
			while let Some((offset, through)) = asked.front() {
				match stream.poll_acked(waiter, offset) {
					Poll::Pending => break,
					Poll::Ready(Ok(())) => {
						self.delivery.deliver(*through);
						asked.pop_front();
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
			// A new offset alone outstanding is polled, which registers the waiter on it.
			if matches!(self.ack, Ack::Asking(_)) && !self.ask(stream, written, true) {
				return;
			}
		}
	}
}

/// A [`Writer`] whose stream has sent its FIN, waiting for the peer to acknowledge it.
///
/// Dropping it never resets the stream, so what was written still arrives.
pub struct Closing<S: crate::transport::poll::SendStream, V> {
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
		self.settle();
		Poll::Ready(closed.map_err(|err| self.version.transport_error(err)))
	}
}

impl<S: crate::transport::poll::SendStream, V> Closing<S, V> {
	fn settle(&mut self) {
		if let (Some(billing), Some(stream)) = (&mut self.billing, &self.stream) {
			billing.poll(stream, self.written, &kio::Waiter::noop());
		}
	}
}

impl<S: crate::transport::poll::SendStream, V> Drop for Closing<S, V> {
	fn drop(&mut self) {
		self.settle();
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

impl<S: crate::transport::poll::SendStream, V> Drop for Writer<S, V> {
	fn drop(&mut self) {
		if let (Some(billing), Some(stream)) = (&mut self.billing, &self.stream) {
			billing.poll(stream, self.written, &kio::Waiter::noop());
		}
		if let Some(mut stream) = self.stream.take() {
			// Unlike the Quinn default, we abort the stream on drop.
			//
			// A `Drop` impl cannot add the bound that would reach the version's registry, and
			// it does not need one: CANCELLED is 0x1 in moq-lite and in every moq-transport
			// draft we negotiate, which `both_registries_agree_about_a_cancellation` pins.
			stream.reset(StreamError::Cancel.to_code());
		}
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	use crate::lite::test_transport::{Log, SinkSend};

	#[derive(Debug, Clone, thiserror::Error)]
	#[error("stream stopped with {0}")]
	struct Stopped(u32);

	impl crate::transport::Error for Stopped {
		fn session_error(&self) -> Option<(u32, String)> {
			None
		}

		fn stream_error(&self) -> Option<u32> {
			Some(self.0)
		}
	}

	impl crate::transport::poll::SendStream for Stopped {
		type Error = Self;
		type Group = crate::transport::poll::Ungrouped;
		type Offset = ();

		fn offset(&self) -> Self::Offset {}

		fn poll_write(&mut self, _: &kio::Waiter, _: &[u8]) -> Poll<Result<usize, Self::Error>> {
			Poll::Ready(Err(self.clone()))
		}

		fn set_priority(&mut self, _: i64) {}

		fn set_group(&mut self, group: &Self::Group) {
			match *group {}
		}

		fn finish(&mut self) -> Result<(), Self::Error> {
			Err(self.clone())
		}

		fn reset(&mut self, _: u32) {}

		fn reset_at(&mut self, _: &(), _: u32) {}

		fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
			Poll::Ready(Err(self.clone()))
		}
	}

	#[kio::test]
	async fn raw_payload_stop_uses_the_negotiated_registry() {
		for (version, expected) in [
			(
				crate::Version::ietf(crate::ietf::Version::Draft22),
				Error::Stream(crate::StreamError::GoingAway),
			),
			(
				crate::Version::lite(crate::lite::Version::Lite05),
				Error::Stream(crate::StreamError::GoingAway),
			),
		] {
			let mut writer = Writer::new(Stopped(0x4), version);
			let err = writer.write_all(&mut b"payload".as_slice()).await.unwrap_err();
			assert!(
				matches!(
					(&err, &expected),
					(
						Error::Stream(crate::StreamError::Unknown(4)),
						Error::Stream(crate::StreamError::Unknown(4))
					) | (
						Error::Stream(crate::StreamError::GoingAway),
						Error::Stream(crate::StreamError::GoingAway)
					)
				),
				"{version} decoded the STOP_SENDING with the wrong registry: {err:?}"
			);
		}
	}

	#[test]
	fn set_priority_forwards_send_order() {
		let log = Log::default();
		let mut writer = Writer::new(SinkSend::new(log.clone()), crate::lite::Version::Lite05);

		for send_order in 0u8..=255 {
			writer.set_priority(send_order.into());
		}

		assert_eq!(log.priorities(), (0i64..=255).collect::<Vec<_>>());
	}

	/// A message the stream has not taken whole cannot be finished, so closing resets rather
	/// than hand the peer a truncated message.
	#[kio::test]
	async fn closing_an_unflushed_message_resets() {
		let log = Log::default();
		let budget = kio::Producer::new(0);
		let mut writer = Writer::new(
			SinkSend::stepped(log.clone(), budget.consume()),
			crate::lite::Version::Lite05,
		);
		writer.buffer_varint(5).unwrap();
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
		assert!(!writer.is_flushed());

		assert!(matches!(writer.close().await, Err(Error::Stream(StreamError::Cancel))));
		assert_eq!(log.resets(), vec![StreamError::Cancel.to_code()]);
		assert!(
			!log.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish))
		);
	}

	/// A stream that takes every write, sending and acknowledging prefixes the test moves, or that
	/// cannot see either. It counts the polls waiting on acknowledgment, which stay pending.
	#[derive(Clone, Default)]
	struct Acking(std::sync::Arc<std::sync::Mutex<AckingState>>);

	#[derive(Default)]
	struct AckingState {
		written: u64,
		sent: u64,
		acked: u64,
		unsupported: bool,
		reset: bool,
		waits: usize,
		offsets: usize,
	}

	impl Acking {
		fn unsupported() -> Self {
			let stream = Self::default();
			stream.0.lock().unwrap().unsupported = true;
			stream
		}

		fn send(&self, through: u64) {
			self.0.lock().unwrap().sent = through;
		}

		fn ack(&self, through: u64) {
			let mut state = self.0.lock().unwrap();
			state.acked = through;
			state.sent = state.sent.max(through);
		}

		/// A reset the session makes, which shortens the offset to what it still delivers.
		fn preempt(&self, delivers: u64) {
			let mut state = self.0.lock().unwrap();
			state.reset = true;
			state.written = delivers;
		}

		fn waits(&self) -> usize {
			std::mem::take(&mut self.0.lock().unwrap().waits)
		}

		/// The offsets minted since last asked, each a transport query.
		fn offsets(&self) -> usize {
			std::mem::take(&mut self.0.lock().unwrap().offsets)
		}
	}

	impl crate::transport::poll::SendStream for Acking {
		type Error = Stopped;
		type Group = crate::transport::poll::Ungrouped;
		type Offset = u64;

		fn offset(&self) -> u64 {
			let mut state = self.0.lock().unwrap();
			state.offsets += 1;
			state.written
		}

		fn poll_acked(&self, _: &kio::Waiter, offset: &u64) -> Poll<Result<(), Self::Error>> {
			let mut state = self.0.lock().unwrap();
			match () {
				// As the trait's default answers.
				_ if state.unsupported || *offset <= state.acked => Poll::Ready(Ok(())),
				_ if state.reset => Poll::Ready(Err(Stopped(0))),
				_ => {
					state.waits += 1;
					Poll::Pending
				}
			}
		}

		fn unsent(&self, offset: &u64) -> u64 {
			let state = self.0.lock().unwrap();
			match state.unsupported {
				// As the trait's default answers.
				true => 0,
				false => offset.saturating_sub(state.sent),
			}
		}

		fn poll_write(&mut self, _: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
			self.0.lock().unwrap().written += buf.len() as u64;
			Poll::Ready(Ok(buf.len()))
		}

		fn set_priority(&mut self, _: i64) {}

		fn set_group(&mut self, group: &Self::Group) {
			match *group {}
		}

		fn finish(&mut self) -> Result<(), Self::Error> {
			Ok(())
		}

		fn reset(&mut self, _: u32) {
			self.0.lock().unwrap().reset = true;
		}

		fn reset_at(&mut self, _: &u64, _: u32) {
			self.0.lock().unwrap().reset = true;
		}

		fn poll_closed(&self, _: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
			Poll::Pending
		}
	}

	/// The payload bytes and frames `registry` billed.
	fn billed(registry: &crate::stats::Registry) -> (u64, u64) {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, traffic)| (traffic.bytes, traffic.frames))
			.fold((0, 0), |(bytes, frames), (b, f)| (bytes + b, frames + f))
	}

	/// A writer over `stream` that bills to a fresh registry, past a one-byte header.
	fn billing(stream: &Acking) -> (Writer<Acking, crate::lite::Version>, crate::stats::Registry) {
		let registry = crate::stats::Registry::new(crate::stats::Config::new());
		let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite05);
		writer.bill(registry.publisher_meter(crate::Path::from_static("demo"), &crate::stats::Tier::default()));
		writer.buffer_varint(0).unwrap();
		(writer, registry)
	}

	/// A writer over `stream` billing to a session's egress on a fresh registry, past a one-byte
	/// header, with the session's readout.
	fn session_billing(
		stream: &Acking,
	) -> (
		Writer<Acking, crate::lite::Version>,
		impl Fn() -> crate::stats::Presence + use<>,
		crate::stats::Session,
	) {
		use crate::stats::{Registry, SessionInfo, Tier};
		let registry = Registry::new(crate::stats::Config::new());
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("demo")));
		// Transmitted payload pairs with a wire counter, so the session reports one.
		drop(session.wire(crate::transport::Wire::new()));
		let mut meter = session.egress(crate::Path::from_static("demo/live")).meter();
		let mut writer = Writer::new(stream.clone(), crate::lite::Version::Lite05);
		writer.bill(meter.delegate());
		writer.buffer_varint(0).unwrap();
		let readout = move || {
			let mut sessions = registry.snapshot().sessions();
			assert_eq!(sessions.len(), 1, "one tier");
			sessions.pop().unwrap().1
		};
		(writer, readout, session)
	}

	/// Buffer and flush a frame of `size`, writing only its first `written` bytes of payload.
	fn write_frame(writer: &mut Writer<Acking, crate::lite::Version>, size: u64, written: usize) {
		writer.buffer_varint(size).unwrap();
		writer.frame(size);
		writer.buffer_raw(&vec![b'x'; written]);
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
	}

	/// A frame bills once the transport acknowledges an offset past it, not as the stream takes
	/// it: each write that ends a frame asks about its own offset, so a frame acknowledged before
	/// a reset still bills, and nothing the reset discarded does. A park with nothing else to ask
	/// about asks about a frame still being written, billing its acknowledged bytes.
	#[test]
	fn egress_bills_acknowledged_payload() {
		let stream = Acking::default();
		let (mut writer, registry) = billing(&stream);
		let waiter = &kio::Waiter::noop();

		// The header, then two 100-byte frames, each behind a two-byte size, written apart.
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 100);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(
			billed(&registry),
			(0, 0),
			"the stream took it all, the transport acknowledged none"
		);
		assert_eq!(stream.waits(), 1, "the wait for the peer waits on acknowledgment too");

		// Into the second frame: the first bills, though both went out before the park.
		stream.ack(1 + 102 + 50);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(billed(&registry), (100, 1));

		// All of it: nothing is left to wait on.
		stream.waits();
		stream.ack(1 + 2 * 102);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(billed(&registry), (200, 2));
		assert_eq!(stream.waits(), 0);

		// Half of a frame, then a park, which asks about the half.
		write_frame(&mut writer, 100, 50);
		assert!(writer.poll_closed(waiter).is_pending());
		stream.ack(1 + 3 * 102);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(
			billed(&registry),
			(250, 2),
			"the acknowledged half bills, not the frame"
		);

		// A reset bills what was acknowledged by then, and nothing after.
		writer.buffer_raw(&[b'x'; 50]);
		assert!(writer.poll_flush(waiter).is_ready());
		write_frame(&mut writer, 100, 100);
		stream.ack(1 + 3 * 102 + 50);
		writer.abort(&Error::Stream(StreamError::Cancel));
		stream.ack(u64::MAX);
		assert_eq!(billed(&registry), (300, 3));
	}

	/// The groups `registry` billed.
	fn billed_groups(registry: &crate::stats::Registry) -> u64 {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, traffic)| traffic.groups)
			.sum()
	}

	/// Each group a stream carries, as an IETF fetch stream carries several, counts with its
	/// first delivered frame: never before it, and never for a group reset before one.
	#[test]
	fn egress_counts_each_group_with_its_first_delivered_frame() {
		let stream = Acking::default();
		let (mut writer, registry) = billing(&stream);
		let waiter = &kio::Waiter::noop();

		// Two frames of the first group, then one of the second.
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 100);
		writer.group();
		write_frame(&mut writer, 100, 100);

		stream.ack(1 + 50);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(billed_groups(&registry), 0, "half a frame delivers no group");
		stream.ack(1 + 2 * 102);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!((billed(&registry), billed_groups(&registry)), ((200, 2), 1));
		stream.ack(1 + 3 * 102);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!((billed(&registry), billed_groups(&registry)), ((300, 3), 2));

		// A third group reset before its frame was acknowledged counts nothing.
		writer.group();
		write_frame(&mut writer, 100, 100);
		writer.abort(&Error::Stream(StreamError::Cancel));
		stream.ack(u64::MAX);
		assert_eq!((billed(&registry), billed_groups(&registry)), ((300, 3), 2));
	}

	/// A transport that cannot see acknowledgments bills the bytes the stream took.
	#[test]
	fn egress_bills_taken_payload_without_acknowledgments() {
		let stream = Acking::unsupported();
		let (mut writer, registry) = billing(&stream);
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 60);
		writer.poll_settle(&kio::Waiter::noop());
		assert_eq!(billed(&registry), (160, 1));
	}

	/// Payload counts as transmitted once the transport sent it, to the byte, ahead of its
	/// acknowledgment: a reset keeps what went out unacknowledged as transmitted while billing
	/// none of it, and what was still queued counts neither way.
	#[test]
	fn egress_counts_transmitted_payload() {
		let stream = Acking::default();
		let (mut writer, readout, _session) = session_billing(&stream);
		let waiter = &kio::Waiter::noop();
		let counts = || {
			let presence = readout();
			(presence.sent_bytes, presence.transmitted_bytes)
		};

		// The header, then two 100-byte frames, each behind a two-byte size.
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 100);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(counts(), (0, Some(0)), "queued in the transport is not sent");

		// Into the second frame: its sent half counts, though no frame is acknowledged.
		stream.send(1 + 102 + 2 + 50);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(counts(), (0, Some(150)));

		// An acknowledgment bills what was transmitted already, and counts it once.
		stream.ack(1 + 102);
		assert!(writer.poll_closed(waiter).is_pending());
		assert_eq!(counts(), (100, Some(150)));

		// A reset: the sent part of the third frame stays transmitted, the queued rest does not.
		write_frame(&mut writer, 100, 100);
		stream.send(1 + 2 * 102 + 2 + 30);
		writer.abort(&Error::Stream(StreamError::Cancel));
		stream.ack(u64::MAX);
		assert_eq!(counts(), (100, Some(230)));
	}

	/// A reset the session makes shortens the stream's offset, which must not turn the queued
	/// rest into transmitted payload.
	#[test]
	fn egress_counts_transmitted_payload_through_a_preemption() {
		let stream = Acking::default();
		let (mut writer, readout, _session) = session_billing(&stream);
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 100);
		stream.send(1 + 102 + 2 + 30);
		stream.preempt(0);
		writer.poll_settle(&kio::Waiter::noop());
		let presence = readout();
		assert_eq!((presence.sent_bytes, presence.transmitted_bytes), (0, Some(130)));
	}

	/// A frame's header flushed apart from its payload mints no offset: only the write ending
	/// the frame does, and a write ending mid-payload, which a reset may cut.
	#[test]
	fn egress_mints_no_offset_for_a_header() {
		let stream = Acking::default();
		let (mut writer, readout, _session) = session_billing(&stream);
		let waiter = &kio::Waiter::noop();
		write_frame(&mut writer, 100, 100);
		stream.offsets();

		writer.buffer_varint(100).unwrap();
		writer.frame(100);
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(stream.offsets(), 0, "the header alone");

		writer.buffer_raw(&[b'x'; 40]);
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(stream.offsets(), 1, "the write within the payload");

		writer.buffer_raw(&[b'x'; 60]);
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(stream.offsets(), 1, "the write ending the frame");

		stream.send(1 + 2 * 102);
		writer.poll_settle(waiter);
		assert_eq!(readout().transmitted_bytes, Some(200));
	}

	/// A transport that cannot see transmissions counts the payload the stream took as sent.
	#[test]
	fn egress_counts_taken_payload_transmitted_without_visibility() {
		let stream = Acking::unsupported();
		let (mut writer, readout, _session) = session_billing(&stream);
		write_frame(&mut writer, 100, 100);
		write_frame(&mut writer, 100, 60);
		writer.poll_settle(&kio::Waiter::noop());
		let presence = readout();
		assert_eq!((presence.sent_bytes, presence.transmitted_bytes), (160, Some(160)));
	}

	/// Writes some bytes, then errors: the shape of a partial encode.
	#[derive(Debug)]
	struct Poison;

	impl<V> Encode<V> for Poison {
		fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
			w.control = Some(crate::stats::Message::Probe);
			w.slice(b"junk");
			Err(EncodeError::BoundsExceeded)
		}
	}

	/// A failed encode must leave the buffer exactly as it was: flushing its
	/// partial bytes would desynchronize the stream for every later message.
	#[test]
	fn a_failed_encode_leaves_no_partial_bytes() {
		let mut writer = Writer::new(SinkSend::new(Log::default()), crate::lite::Version::Lite05);

		writer.buffer_varint(5).unwrap();
		writer.buffer(&Poison).unwrap_err();
		writer.buffer_varint(7).unwrap();

		let log = writer.stream.as_ref().unwrap().log.clone();
		let waiter = &kio::Waiter::noop();
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(*log.writes.lock().unwrap(), vec![5, 7], "the partial encode leaked");

		// A control message's type goes with its body: a bare type would make the next
		// message, or a FIN, a torn one.
		let mut writer = Writer::new(SinkSend::new(Log::default()), crate::ietf::Version::Draft18);
		writer.buffer_varint(5).unwrap();
		writer.buffer_message(0x2, &Poison).unwrap_err();
		writer.buffer_varint(7).unwrap();

		let log = writer.stream.as_ref().unwrap().log.clone();
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(*log.writes.lock().unwrap(), vec![5, 7], "the message type leaked");
	}

	#[test]
	fn control_body_counts_successful_encodes_once_before_transport_delivery() {
		use crate::{
			lite,
			stats::{Message, Registry, Tier, Totals},
		};
		let stats = Registry::new(Default::default());
		let session = stats
			.tier(Tier::new(crate::Path::from_static("internal")))
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
		let gate = kio::Producer::new(false);
		let mut writer =
			Writer::new(SinkSend::gated(Log::default(), gate.consume()), lite::Version::Lite07).with_stats(&session);
		writer.buffer(&lite::ControlType::Probe).unwrap();
		let msg = lite::Probe {
			bitrate: Some(1_000_000),
			rtt: Some(12),
		};
		let size = msg.encode_bytes(lite::Version::Lite07).unwrap().len() as u64;
		writer.buffer(&msg).unwrap();
		writer.buffer(&Poison).unwrap_err();
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
		assert!(writer.poll_flush(&kio::Waiter::noop()).is_pending());
		assert_eq!(
			stats.snapshot().control(),
			vec![(
				Tier::new(crate::Path::from_static("internal")),
				Message::Probe,
				Totals {
					tx: size,
					tx_messages: 1,
					..Default::default()
				}
			)]
		);
		writer
			.buffer(&lite::Track {
				broadcast: crate::Path::from_static("test"),
				identity: None,
				node: None,
				track: "video".into(),
			})
			.unwrap();
		let track_info = || {
			stats
				.snapshot()
				.control()
				.into_iter()
				.find(|(_, class, _)| *class == Message::TrackInfo)
				.unwrap()
				.2
				.tx
		};
		let before = track_info();
		let properties = lite::ietf::TrackProperties::default();
		writer.buffer(&properties).unwrap();
		assert_eq!(
			track_info() - before,
			properties.encode_bytes(lite::Version::Lite07).unwrap().len() as u64,
			"negotiated track-property extensions are control bodies too"
		);

		writer
			.buffer(&lite::SubscribeStart {
				id: 0,
				start: Some(3),
				largest: lite::Edge::Unknown,
			})
			.unwrap();
		writer.buffer(&lite::AnnounceBroadcast::Synced { prefix: 0 }).unwrap();
		assert_eq!(
			stats.snapshot().control().len(),
			4,
			"classes do not collapse into the same counter"
		);
	}

	/// A flush interrupted mid-message resumes where it left off, so an
	/// abandoned wrapper future never desynchronizes the stream.
	#[test]
	fn flush_resumes_after_pending() {
		let gate = kio::Producer::new(false);
		let mut writer = Writer::new(
			SinkSend::gated(Log::default(), gate.consume()),
			crate::lite::Version::Lite05,
		);
		let log = writer.stream.as_ref().unwrap().log.clone();

		writer.buffer_varint(5).unwrap();
		let waiter = &kio::Waiter::noop();
		assert!(writer.poll_flush(waiter).is_pending());
		assert!(log.writes.lock().unwrap().is_empty());

		// The bytes survive the Pending (and a second message queued behind them).
		writer.buffer_varint(7).unwrap();
		let Ok(mut open) = gate.write() else {
			panic!("gate closed")
		};
		*open = true;
		drop(open);
		assert!(writer.poll_flush(waiter).is_ready());
		assert_eq!(
			*log.writes.lock().unwrap(),
			vec![5, 7],
			"the flush lost or reordered bytes"
		);
	}
}
